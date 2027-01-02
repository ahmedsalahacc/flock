//! A game as its player sees it, on Linux: keys, the mouse, a larger window
//! and the close button, all through the X server. Needs a screen; without
//! one: `xvfb-run cargo test`.
#![cfg(all(target_os = "linux", feature = "game"))]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

const GAME: &str = "import std.game
import std.game.{Input, Key}
import std.vec.{vec2}

// Keeps what it hears, and draws red on the left and blue on the right.
fn update(log: [str], input: Input, dt: float) -> [str] {
  var all = log
  for k in input.pressed { all = push(all, \"down {k}\") }
  for k in input.released { all = push(all, \"up {k}\") }
  if input.was_pressed(game.MouseLeft) {
    all = push(all, \"at {input.mouse.x:.0} {input.mouse.y:.0}\")
  }
  if input.scroll != 0.0 { all = push(all, \"scroll {input.scroll:.0}\") }
  return all
}
fn draw(log: [str]) -> [game.Shape] {
  return [
    game.Rect(vec2(0.0, 0.0), vec2(200.0, 300.0), game.RED),
    game.Rect(vec2(200.0, 0.0), vec2(200.0, 300.0), game.BLUE),
  ]
}
for line in game.run(game.window(\"Flock keys\", 400, 300), [], update, draw) { show(line) }
";

struct Player {
    x: RustConnection,
    root: Window,
    window: Window,
}

impl Player {
    fn find(x: RustConnection, screen: usize) -> Player {
        let root = x.setup().roots[screen].root;
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end {
            for window in x.query_tree(root).unwrap().reply().unwrap().children {
                let name = x.get_property(false, window, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 64);
                let name = name.unwrap().reply();
                if name.is_ok_and(|n| n.value == b"Flock keys") {
                    return Player { x, root, window };
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no window after 20 seconds");
    }

    /// Long enough for some updates.
    fn wait(&self) {
        self.x.flush().unwrap();
        std::thread::sleep(Duration::from_millis(150));
    }

    /// `kind`: a key or a button goes down or up, or the mouse moves.
    fn fake(&self, kind: u8, detail: u8, [x, y]: [i16; 2]) {
        let sent = self.x.xtest_fake_input(kind, detail, 0, self.root, x, y, 0);
        sent.unwrap().check().unwrap();
        self.wait();
    }

    fn press(&self, down: u8, up: u8, detail: u8) {
        self.fake(down, detail, [0; 2]);
        self.fake(up, detail, [0; 2]);
    }

    fn resize(&self, width: u32, height: u32) {
        let size = ConfigureWindowAux::new()
            .x(0)
            .y(0)
            .width(width)
            .height(height);
        self.x
            .configure_window(self.window, &size)
            .unwrap()
            .check()
            .unwrap();
        self.wait();
        self.wait();
    }

    /// Red, green and blue.
    fn pixel(&self, x: i16, y: i16) -> [u8; 3] {
        let image = self
            .x
            .get_image(ImageFormat::Z_PIXMAP, self.window, x, y, 1, 1, !0)
            .unwrap()
            .reply()
            .unwrap();
        [image.data[2], image.data[1], image.data[0]]
    }

    /// As the button in the title bar does.
    fn close(&self) {
        let atom = |name: &[u8]| {
            let atom = self.x.intern_atom(false, name).unwrap();
            atom.reply().unwrap().atom
        };
        let data = [atom(b"WM_DELETE_WINDOW"), 0, 0, 0, 0];
        let event = ClientMessageEvent::new(32, self.window, atom(b"WM_PROTOCOLS"), data);
        self.x
            .send_event(false, self.window, EventMask::NO_EVENT, event)
            .unwrap()
            .check()
            .unwrap();
        self.wait();
    }
}

#[test]
fn a_player_uses_the_window() {
    let (x, screen) = match x11rb::connect(None) {
        Ok(found) => found,
        Err(e) => {
            assert!(std::env::var_os("CI").is_none(), "no screen on CI: {e}");
            eprintln!("note: no screen here, skipping: {e}");
            return;
        }
    };
    let file = format!("{}/keys.flk", env!("CARGO_TARGET_TMPDIR"));
    std::fs::write(&file, GAME).unwrap();
    let recording = format!("{}/keys.rec", env!("CARGO_TARGET_TMPDIR"));
    let mut flock = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", "--record", &recording, &file])
        .env_remove("WAYLAND_DISPLAY")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let p = Player::find(x, screen);
    p.x.set_input_focus(InputFocus::PARENT, p.window, x11rb::CURRENT_TIME)
        .unwrap();
    p.resize(400, 300);
    std::thread::sleep(Duration::from_millis(500));
    // Keys by where they are: 25 is W, 111 the arrow up, 65 space.
    for key in [25, 111, 65] {
        p.press(KEY_PRESS_EVENT, KEY_RELEASE_EVENT, key);
    }
    // The mouse: the left button is 1, the wheel up is 4.
    p.fake(MOTION_NOTIFY_EVENT, 0, [100, 50]);
    p.press(BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, 1);
    p.press(BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, 4);
    let (red, blue, black) = ([230, 57, 70], [50, 120, 230], [0, 0, 0]);
    assert_eq!((p.pixel(50, 150), p.pixel(350, 150)), (red, blue));
    // Twice as large, with bars 100 wide at the sides.
    p.resize(1000, 600);
    assert_eq!((p.pixel(50, 300), p.pixel(950, 300)), (black, black));
    assert_eq!((p.pixel(150, 300), p.pixel(850, 300)), (red, blue));
    // The same place in the game as before.
    p.fake(MOTION_NOTIFY_EVENT, 0, [300, 100]);
    p.press(BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, 1);
    p.close();
    let mut lines: Vec<String> = BufReader::new(flock.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap)
        .collect();
    assert!(flock.wait().unwrap().success());
    // The same game again, without the player.
    let again = Command::new(env!("CARGO_BIN_EXE_flock"))
        .args(["run", "--replay", &recording, &file])
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    assert!(again.status.success());
    let again = String::from_utf8(again.stdout).unwrap();
    assert_eq!(again.lines().collect::<Vec<_>>(), lines);
    // winit counts a wheel that isn't a real one twice.
    lines.dedup();
    let want = "down W/up W/down Up/up Up/down Space/up Space/\
                down MouseLeft/at 100 50/up MouseLeft/scroll 1/\
                down MouseLeft/at 100 50/up MouseLeft";
    assert_eq!(lines.join("/"), want);
}
