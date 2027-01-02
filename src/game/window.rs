//! The window: opened and drawn on the main thread, because macOS allows it
//! nowhere else. The program runs on its own thread, as it does without a
//! window. They meet in `Shared`.

use std::process::ExitCode;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::WindowId;

use super::paint::View;
use super::render::Canvas;
use super::scene::Scene;
use crate::interp::pool::blocking;

/// Between two updates: `STEP` in `std/game.flk`.
const STEP: f64 = 1.0 / 60.0;
/// How many updates in a row make up for lost time. Beyond that the game runs
/// slower.
const MOST_UPDATES: u32 = 5;

// ---------- between the threads ----------

/// What the main thread is asked to do.
#[derive(Debug)]
enum Ask {
    Open,
    Draw,
    Close,
    /// The program has ended.
    End,
    /// For tests: `f` gets the GPU's device that draws the window.
    Device(fn(&wgpu::Device)),
}

/// How to ask it: before the first window there's no event loop yet.
enum Line {
    Before(Sender<Ask>),
    Loop(EventLoopProxy<Ask>),
}

static LINE: Mutex<Option<Line>> = Mutex::new(None);

/// `false`: there's nobody to ask, in a test for example.
fn ask(what: Ask) -> bool {
    match &*LINE.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(Line::Before(tx)) => tx.send(what).is_ok(),
        Some(Line::Loop(proxy)) => proxy.send_event(what).is_ok(),
        None => false,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    None,
    Opening,
    Open,
}

struct Shared {
    phase: Phase,
    title: String,
    size: [u32; 2],
    /// Why there's no window, or why it can't be drawn.
    failed: Option<String>,
    /// The player wants to close it.
    closing: bool,
    keys: Keys,
    mouse: [f64; 2],
    scroll: f64,
    /// The next picture, until the main thread takes it.
    scene: Option<Scene>,
    /// The last picture is on the screen: time for the next.
    shown: bool,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    phase: Phase::None,
    title: String::new(),
    size: [1, 1],
    failed: None,
    closing: false,
    keys: Keys::NONE,
    mouse: [0.0; 2],
    scroll: 0.0,
    scene: None,
    shown: false,
});
static CHANGED: Condvar = Condvar::new();

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The keys, by their number in `KEYS` (`std/game.flk`).
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Keys {
    pub held: Vec<i64>,
    pub pressed: Vec<i64>,
    pub released: Vec<i64>,
}

impl Keys {
    const NONE: Keys = Keys {
        held: Vec::new(),
        pressed: Vec::new(),
        released: Vec::new(),
    };

    fn change(&mut self, key: i64, down: bool) {
        let was = self.held.contains(&key);
        if down && !was {
            self.held.push(key);
            self.pressed.push(key);
        } else if !down && was {
            self.held.retain(|k| *k != key);
            self.released.push(key);
        }
    }

    /// The window isn't in front any more, so it doesn't hear of keys.
    fn release_all(&mut self) {
        self.released.append(&mut self.held);
    }

    /// What happened since the last time.
    fn take(&mut self) -> Keys {
        let now = self.clone();
        self.pressed.clear();
        self.released.clear();
        now
    }
}

// ---------- the program's side ----------

/// When updates are due.
struct Clock {
    last: Instant,
    /// Time that no update has used yet, in seconds.
    left: f64,
}

static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);

/// How many updates are due, and the time left over. Screens that show about
/// 60 pictures a second get one update for each, and never two and then none,
/// which can be seen. Two things see to that: half an update is kept in
/// reserve, as pictures come a little early or late; and the time left over is
/// pulled towards that half, as few screens have exactly 60 (59.94 is common).
/// The game is at most 1% slower or faster than the clock for it.
fn due(left: f64, passed: f64) -> (u32, f64) {
    let time = left + passed;
    let updates = (time / STEP).floor();
    if updates > f64::from(MOST_UPDATES) {
        return (MOST_UPDATES, STEP / 2.0);
    }
    let mut left = time - updates * STEP;
    if (passed / STEP - 1.0).abs() < 0.15 {
        left += (STEP / 2.0 - left) * 0.02;
    }
    (updates as u32, left)
}

/// Opens the window.
pub fn open(scene: Scene, title: &str) -> Result<(), String> {
    {
        let mut s = shared();
        if s.phase != Phase::None {
            return Err("there is a window already".into());
        }
        *s = Shared {
            phase: Phase::Opening,
            title: title.into(),
            size: [scene.width, scene.height],
            failed: None,
            closing: false,
            keys: Keys::NONE,
            mouse: [0.0; 2],
            scroll: 0.0,
            scene: None,
            shown: false,
        };
    }
    let failed = match ask(Ask::Open) {
        true => blocking(|| {
            let wait = CHANGED.wait_while(shared(), |s| {
                s.phase == Phase::Opening && s.failed.is_none()
            });
            wait.unwrap_or_else(|e| e.into_inner()).failed.clone()
        }),
        false => Some("only `flock run` and `flock repl` can open one".into()),
    };
    *CLOCK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    match failed {
        None => Ok(()),
        Some(e) => {
            close();
            Err(format!("can't open a window: {e}"))
        }
    }
}

/// Closes the window, if there is one.
pub fn close() {
    if std::mem::replace(&mut shared().phase, Phase::None) != Phase::None {
        ask(Ask::Close);
    }
}

/// The next picture.
pub fn show(scene: Scene) -> Result<(), String> {
    {
        let mut s = shared();
        if let Some(e) = &s.failed {
            return Err(format!("can't draw the window: {e}"));
        }
        s.scene = Some(scene);
        s.shown = false;
    }
    ask(Ask::Draw);
    Ok(())
}

pub struct Input {
    /// 0: the window was closed.
    pub updates: u32,
    pub keys: Keys,
    pub mouse: [f64; 2],
    pub scroll: f64,
}

/// Waits until at least one update is due and the last picture is on the
/// screen.
pub fn next_input() -> Input {
    blocking(|| {
        // A hidden window shows nothing. Then the game goes on without it.
        const HIDDEN: Duration = Duration::from_millis(50);
        let wait = CHANGED.wait_timeout_while(shared(), HIDDEN, |s| {
            !s.shown && !s.closing && s.failed.is_none()
        });
        drop(wait);
        let mut clock = CLOCK.lock().unwrap_or_else(|e| e.into_inner());
        let clock = clock.get_or_insert_with(|| Clock {
            last: Instant::now(),
            left: STEP * 1.5, // the first one at once
        });
        let updates = loop {
            let passed = clock.last.elapsed().as_secs_f64();
            let (updates, left) = due(clock.left, passed);
            if updates > 0 || shared().closing {
                clock.last = Instant::now();
                clock.left = left;
                break updates;
            }
            // Until an update is due, or nearly: see `due`.
            let missing = STEP - clock.left - passed;
            std::thread::sleep(Duration::from_secs_f64(missing.max(0.0002)));
        };
        let mut s = shared();
        Input {
            updates: if s.closing { 0 } else { updates },
            keys: s.keys.take(),
            mouse: s.mouse,
            scroll: std::mem::take(&mut s.scroll),
        }
    })
}

/// For tests: a key goes down or up.
#[doc(hidden)]
pub fn press(key: i64, down: bool) {
    shared().keys.change(key, down);
}

/// For tests: the player closes the window.
#[doc(hidden)]
pub fn click_close() {
    shared().closing = true;
}

/// For tests: `f` gets the device that draws the window, on the main thread.
#[doc(hidden)]
pub fn with_device(f: fn(&wgpu::Device)) {
    ask(Ask::Device(f));
}

// ---------- the main thread's side ----------

/// Runs the program on a thread of its own with this much stack, and the
/// windows it asks for on this one: `main` calls it.
pub fn run_program(stack: usize, program: fn() -> ExitCode) -> ExitCode {
    /// Says so, however the program ends.
    struct End;
    impl Drop for End {
        fn drop(&mut self) {
            ask(Ask::End);
        }
    }
    let (tx, rx) = channel();
    *LINE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Line::Before(tx));
    let program = std::thread::Builder::new()
        .stack_size(stack)
        .spawn(move || {
            let _end = End;
            program()
        })
        .expect("start interpreter thread");
    serve(&rx);
    program.join().unwrap_or(ExitCode::FAILURE)
}

/// Until the program ends.
fn serve(rx: &Receiver<Ask>) {
    let mut failed = None;
    while let Ok(what) = rx.recv() {
        match what {
            Ask::End => return,
            Ask::Draw | Ask::Close | Ask::Device(_) => {}
            Ask::Open => {
                // A process can only make one event loop, and only try once.
                if failed.is_none() {
                    match EventLoop::with_user_event().build() {
                        Ok(events) => {
                            let proxy = events.create_proxy();
                            let _ = proxy.send_event(Ask::Open);
                            *LINE.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(Line::Loop(proxy));
                            if let Err(e) = events.run_app(&mut App::default()) {
                                fail(e.to_string());
                            }
                            return;
                        }
                        Err(e) => {
                            // Without the place in winit's source.
                            let why = e.to_string();
                            let why = why.rsplit(".rs:").next().unwrap_or_default();
                            let why = why.trim_start_matches(|c: char| c.is_ascii_digit());
                            let why = why.trim_start_matches(": ").trim_end_matches('.');
                            failed = Some(format!("there's no screen ({why})"));
                        }
                    }
                }
                fail(failed.clone().unwrap_or_default());
            }
        }
    }
}

fn fail(why: String) {
    shared().failed = Some(why);
    CHANGED.notify_all();
}

#[derive(Default)]
struct App {
    canvas: Option<Canvas>,
    /// The last picture, to draw it again when the window changes.
    scene: Option<Scene>,
}

impl App {
    fn open(&mut self, events: &ActiveEventLoop) -> Result<(), String> {
        let (title, [width, height]) = {
            let s = shared();
            (s.title.clone(), s.size)
        };
        // No larger than the screen, with room for its bars.
        let mut size = LogicalSize::new(f64::from(width), f64::from(height));
        let screen = events
            .primary_monitor()
            .or_else(|| events.available_monitors().next());
        if let Some(screen) = screen {
            let room: LogicalSize<f64> = screen.size().to_logical(screen.scale_factor());
            if room.width > 0.0 && room.height > 0.0 {
                let fit = (room.width * 0.9 / size.width).min(room.height * 0.85 / size.height);
                if fit < 1.0 {
                    size = LogicalSize::new(size.width * fit, size.height * fit);
                }
            }
        }
        let attributes = winit::window::Window::default_attributes()
            .with_title(title)
            .with_inner_size(size);
        let window = events
            .create_window(attributes)
            .map_err(|e| e.to_string())?;
        self.canvas = Some(Canvas::new(
            events.owned_display_handle(),
            Arc::new(window),
        )?);
        Ok(())
    }

    fn draw(&mut self) {
        let (Some(canvas), Some(scene)) = (&mut self.canvas, &self.scene) else {
            return;
        };
        if let Err(e) = canvas.draw(scene) {
            return fail(e);
        }
        shared().shown = true;
        CHANGED.notify_all();
    }

    /// Where the scene is in the window.
    fn view(&self) -> Option<View> {
        let size = shared().size;
        Some(View::fit(size, self.canvas.as_ref()?.size()))
    }
}

impl ApplicationHandler<Ask> for App {
    fn resumed(&mut self, _: &ActiveEventLoop) {}

    fn user_event(&mut self, events: &ActiveEventLoop, what: Ask) {
        match what {
            Ask::Open => match self.open(events) {
                Ok(()) => {
                    shared().phase = Phase::Open;
                    CHANGED.notify_all();
                }
                Err(e) => {
                    self.canvas = None;
                    fail(e);
                }
            },
            Ask::Draw => {
                if let Some(scene) = shared().scene.take() {
                    self.scene = Some(scene);
                }
                if let Some(canvas) = &self.canvas {
                    canvas.window().request_redraw();
                }
            }
            Ask::Close => {
                self.canvas = None;
                self.scene = None;
            }
            Ask::End => {
                self.canvas = None;
                events.exit();
            }
            Ask::Device(f) => {
                if let Some(canvas) = &self.canvas {
                    canvas.with_device(f);
                }
            }
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, window: WindowId, event: WindowEvent) {
        if self
            .canvas
            .as_ref()
            .is_none_or(|c| c.window().id() != window)
        {
            return; // one that was closed
        }
        match event {
            WindowEvent::CloseRequested => {
                shared().closing = true;
                CHANGED.notify_all();
            }
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(canvas) = &self.canvas {
                    canvas.window().request_redraw();
                }
            }
            WindowEvent::Focused(false) => shared().keys.release_all(),
            WindowEvent::KeyboardInput { event, .. } if !event.repeat => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    if let Some(key) = key_number(code) {
                        let down = event.state == ElementState::Pressed;
                        shared().keys.change(key, down);
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let key = match button {
                    MouseButton::Left => MOUSE,
                    MouseButton::Right => MOUSE + 1,
                    MouseButton::Middle => MOUSE + 2,
                    _ => return,
                };
                shared().keys.change(key, state == ElementState::Pressed);
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(view) = self.view() {
                    shared().mouse = view.back([position.x, position.y]);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                shared().scroll += match delta {
                    MouseScrollDelta::LineDelta(_, lines) => f64::from(lines),
                    // A touchpad: about as many pixels as a line is high.
                    MouseScrollDelta::PixelDelta(p) => p.y / 20.0,
                };
            }
            _ => {}
        }
    }
}

/// The first mouse button's place in `KEYS`.
const MOUSE: i64 = 48;
pub const KEY_COUNT: i64 = MOUSE + 3;

/// A key's place in `KEYS` (`std/game.flk`).
fn key_number(code: KeyCode) -> Option<i64> {
    use KeyCode::*;
    const ORDER: [KeyCode; MOUSE as usize] = [
        ArrowLeft,
        ArrowRight,
        ArrowUp,
        ArrowDown,
        Space,
        Enter,
        Escape,
        Tab,
        Backspace,
        ShiftLeft,
        ControlLeft,
        AltLeft,
        KeyA,
        KeyB,
        KeyC,
        KeyD,
        KeyE,
        KeyF,
        KeyG,
        KeyH,
        KeyI,
        KeyJ,
        KeyK,
        KeyL,
        KeyM,
        KeyN,
        KeyO,
        KeyP,
        KeyQ,
        KeyR,
        KeyS,
        KeyT,
        KeyU,
        KeyV,
        KeyW,
        KeyX,
        KeyY,
        KeyZ,
        Digit0,
        Digit1,
        Digit2,
        Digit3,
        Digit4,
        Digit5,
        Digit6,
        Digit7,
        Digit8,
        Digit9,
    ];
    let code = match code {
        ShiftRight => ShiftLeft,
        ControlRight => ControlLeft,
        AltRight => AltLeft,
        NumpadEnter => Enter,
        Numpad0 => Digit0,
        Numpad1 => Digit1,
        Numpad2 => Digit2,
        Numpad3 => Digit3,
        Numpad4 => Digit4,
        Numpad5 => Digit5,
        Numpad6 => Digit6,
        Numpad7 => Digit7,
        Numpad8 => Digit8,
        Numpad9 => Digit9,
        other => other,
    };
    ORDER.iter().position(|k| *k == code).map(|i| i as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many updates run in a second with this time between pictures.
    fn updates(passed: f64) -> (u32, u32) {
        let (mut left, mut all, mut most) = (0.0, 0, 0);
        for _ in 0..(10.0 / passed) as u32 {
            let (n, l) = due(left, passed);
            left = l;
            all += n;
            most = most.max(n);
        }
        (all / 10, most)
    }

    #[test]
    fn updates_follow_the_clock() {
        for hz in [30.0, 50.0, 59.0, 61.0, 75.0, 120.0, 144.0, 240.0] {
            let (all, _) = updates(1.0 / hz);
            assert!(all.abs_diff(60) <= 1, "{hz}: {all}");
        }
        // Too slow for 60: the game slows down, and doesn't try to catch up.
        assert_eq!(due(0.0, 2.0), (MOST_UPDATES, STEP / 2.0));
        assert_eq!(updates(0.2), (25, MOST_UPDATES));
    }

    #[test]
    fn exactly_one_update_for_each_picture_at_60() {
        for hz in [59.6, 59.94, 60.0, 60.4] {
            let mut left = STEP / 2.0;
            for i in 0..20_000 {
                // Real pictures come a little early or late.
                let wobble = [0.0, 0.002, -0.002, 0.0015, -0.0015][i % 5];
                let (n, l) = due(left, 1.0 / hz + wobble);
                assert_eq!(n, 1, "{hz}: {i}");
                left = l;
            }
        }
    }

    #[test]
    fn keys_are_pressed_and_released_once() {
        let mut keys = Keys::NONE;
        keys.change(1, true);
        keys.change(1, true); // again without letting go
        keys.change(2, true);
        keys.change(2, false); // pressed and let go between two updates
        let first = keys.take();
        assert_eq!((first.held, first.pressed), (vec![1], vec![1, 2]));
        assert_eq!(first.released, [2]);
        let next = keys.take();
        assert_eq!((next.held, next.pressed), (vec![1], vec![]));
        keys.release_all();
        assert_eq!(keys.take().released, [1]);
        keys.change(1, false); // comes late
        assert_eq!(keys.take(), Keys::NONE);
    }

    #[test]
    fn keys_are_in_the_order_of_std_game() {
        let source = include_str!("../../std/game.flk");
        let list = source.split("let KEYS = [").nth(1).unwrap();
        let names: Vec<&str> = list
            .split(']')
            .next()
            .unwrap()
            .split(',')
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .collect();
        assert_eq!(names.len(), KEY_COUNT as usize);
        let at = |code| names[key_number(code).unwrap() as usize];
        assert_eq!(at(KeyCode::ArrowDown), "Down");
        assert_eq!(at(KeyCode::AltRight), "Alt");
        assert_eq!(at(KeyCode::KeyA), "A");
        assert_eq!(at(KeyCode::KeyZ), "Z");
        assert_eq!(at(KeyCode::Digit0), "Num0");
        assert_eq!(at(KeyCode::Numpad9), "Num9");
        assert_eq!(names[MOUSE as usize], "MouseLeft");
        assert_eq!(key_number(KeyCode::F12), None);
    }
}
