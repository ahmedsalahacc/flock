//! The threads that run pods: a queue and a few threads, instead of a
//! thread for each pod.
//!
//! - Starting a pod puts it in the queue. Pool threads take pods from the
//!   front and run them, about as many at once as there are cores. A pod
//!   that takes futures as arguments isn't queued until they're ready.
//! - `await` of a pod nobody has started yet runs it right there, on the
//!   waiting thread's stack (`run_here`).
//! - A thread that has to wait for anything else says so ([`blocking`]), and
//!   the pool lets another thread run in its place.
//! - Pods that compute for a long time don't keep others from starting:
//!   when nothing has left the queue for a moment (`PATIENCE`), other
//!   threads take the places of those that run, again and again while that
//!   lasts (`Shared::watch`).
//!
//! # Why nothing can hang
//!
//! 1. *A pod in the queue gets a thread.* While the queue isn't empty,
//!    either `max` threads have a place (they run, and aren't in
//!    `blocking`), or one is being woken or started: `staff` is called
//!    wherever that could stop being true: when a pod is added, when the
//!    thread that was woken takes one, and when a thread gives up its place. A thread with a place gives it up when its
//!    pod waits, or takes the next pod when it ends. If its pod does
//!    neither, because it computes for long or without end, the watching
//!    thread takes the place away. So the front of the queue always moves,
//!    until `MAX_LONG` threads compute without a place; from then on, pods
//!    wait until one of those ends. If a thread can't be started and none
//!    is running, the pods in the queue fail with that error.
//!    Every wait in a pod is inside `blocking`: for a pod, the GPU, a file,
//!    input, a process, the clock.
//! 2. *A pod can start, and go on.* If it isn't in the queue, it waits for
//!    its arguments, and the last one that is done puts it there. Once it
//!    runs, it computes, or waits for a pod. What's left is a
//!    circle: pods that wait for each other. A pod can only wait for a
//!    future it was given or made itself. One it was given was made before
//!    the pod was, and no pod can get hold of its own future, so waiting
//!    pods can't form a circle.
//! 3. *Running a pod on another's stack adds no wait.* A paused pod
//!    continues only when the one above it on the same stack is done. The
//!    one above is always the one it awaits, or an argument that one waits
//!    for, so it would have waited for that anyway. This is why `await` never
//!    picks up any other pod: with `a` paused under `b`, and `b` waiting for
//!    `a`, both would hang.
//!
//! With messages between pods, (3) still holds, but (2) doesn't: a program can
//! make a circle itself, and gets an error then (see `waiting.rs`). The pool
//! must not add one. The main program waits while `MAX_LIVE_PODS` are
//! unfinished, but those could all wait for something that it does later. So
//! once there's a mailbox or a `Shared`, it goes on in such a case: see
//! `Runtime::start_pod`.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::pods::Pod;
use super::waiting::{self, Entry};
use crate::value::FutureCell;

/// Native stack of each pool thread: the same as the main interpreter
/// thread, so the same recursion depth works inline and in a pod.
pub const POD_STACK_SIZE: usize = crate::STACK_SIZE;

/// A thread that has used more stack than this ends when its pod is done,
/// which gives the memory back.
const KEEP_STACK: usize = 4 << 20;

/// When nothing has left the queue for this long, the pods that run now
/// don't count any more, and others start.
const PATIENCE: Duration = Duration::from_millis(10);

/// How long an `await` looks whether a pod that runs elsewhere is done before
/// it sleeps: about what sleeping and waking up take.
const SOON: Duration = Duration::from_micros(20);

/// The same while `await`s still run pods that they took from the queue.
/// Those pods end, so it's no hurry, but the front of the queue has to move
/// too.
const PATIENCE_INLINE: u32 = 10; // times `PATIENCE`

/// How many threads with nothing to do are kept, for programs whose pods
/// wait a lot. An idle thread costs little, and wgpu never frees what it
/// keeps for each thread that has used the GPU (#81).
const KEEP_IDLE: usize = 64;

/// The most threads that compute without a place (see `PATIENCE`).
const MAX_LONG: usize = 1000;

/// The most threads there are at once: each pod that waits holds one. With
/// about 16,000, Linux gives no more memory mappings, and the next thread
/// takes the whole process down (issue #99). Other systems may stop earlier,
/// with an error.
const MAX_THREADS: usize = 10_000;

/// A pod that may still be waiting for a thread: whoever takes it out runs
/// it. Held by the queue and by the pod's future.
pub struct Task(Mutex<Option<Pod>>);

impl Task {
    fn take(&self) -> Option<Pod> {
        self.pod().take()
    }

    fn pod(&self) -> MutexGuard<'_, Option<Pod>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues the pod if its arguments are ready. If not, asks the first one
    /// that isn't to come back here when it's done. (Only that one: once an
    /// argument has failed, those after it don't matter, and may take long.)
    fn move_on(self: &Arc<Task>) {
        loop {
            let (argument, pool) = match &mut *self.pod() {
                Some(pod) if !pod.queued && !pod.asked && pod.claims == 0 => {
                    let argument = pod.next_wait().cloned();
                    pod.queued = argument.is_none();
                    pod.asked = argument.is_some();
                    (argument, pod.pool().0.clone())
                }
                _ => return,
            };
            let Some(argument) = argument else {
                let mut state = pool.state();
                state.queue.push_back(self.clone());
                pool.staff(state);
                return;
            };
            if argument.tell_pod(self) {
                return;
            }
            self.set(|pod| pod.asked = false); // it's done just now
        }
    }

    /// The future it waits for before it can start.
    pub(crate) fn waits_for(&self) -> Option<Arc<FutureCell>> {
        self.pod().as_ref()?.next_wait().cloned()
    }

    /// Changes the pod's state, if it hasn't run yet.
    fn set(&self, change: impl FnOnce(&mut Pod)) {
        if let Some(pod) = &mut *self.pod() {
            change(pod);
        }
    }
}

/// The pool, shared by everything that starts pods. When it's dropped, its
/// threads end.
pub struct Pool(Arc<Shared>);

struct Shared {
    /// How many threads run pods at once (more can be waiting).
    max: usize,
    state: Mutex<State>,
    wake: Condvar,
    /// Ends the watching thread's wait when the pool is closed.
    closing: Condvar,
    /// Has the program made a mailbox or a `Shared`? Without one it can't get
    /// stuck. (A future can get anywhere through a `Shared` too.)
    pods_talk: AtomicBool,
}

#[derive(Default)]
struct State {
    /// Pods to run, the oldest first. One that an `await` took is left in
    /// here as an empty task.
    queue: VecDeque<Arc<Task>>,
    /// About how many tasks in `queue` are empty.
    taken: usize,
    /// Threads that have a place: they run or look for a pod, and aren't in
    /// `blocking`. Also the main program's while it runs a pod (see
    /// `run_here`).
    running: usize,
    /// Goes up when the watching thread takes all places away. A thread that
    /// got its place before that doesn't have it any more.
    round: u64,
    /// Threads that lost their place that way, and still run the same pod.
    long: usize,
    /// How many tasks were taken from the front of the queue so far.
    left: u64,
    /// How many pods an `await` took out of their tasks.
    inline: u64,
    /// Is a thread watching the queue, or asked to?
    watching: bool,
    /// An idle thread should start watching.
    watch_wanted: bool,
    /// Threads with nothing to do.
    idle: usize,
    /// Idle threads that were told to run (counted in `running` already),
    /// and haven't woken up yet.
    called: usize,
    /// The same for new threads.
    starting: usize,
    /// How many threads were started so far.
    started: usize,
    /// How many of them haven't ended.
    alive: usize,
    /// How many there can be: `MAX_THREADS`.
    most: usize,
    /// Why no thread could be started the last time, until one ends.
    full: Option<String>,
    /// The threads that run this program and don't wait for a pod or a
    /// message: the main one, and pool threads from the moment they take a
    /// pod until they look for work and find none. See `waiting.rs`.
    busy: usize,
    /// The waits for a pod or a message now, numbered as they start.
    waits: BTreeMap<u64, Entry>,
    next_wait: u64,
    closed: bool,
    /// No thread could be started: the queue is being emptied.
    giving_up: bool,
    /// For a test: act as if the system can't start a thread.
    #[cfg(test)]
    no_threads: bool,
}

/// What a thread knows about itself.
struct ThisThread {
    /// The address of its first local variable, about, if it has a stack of
    /// `POD_STACK_SIZE`.
    stack: Cell<Option<usize>>,
    /// For a pool thread, its pool.
    pool: RefCell<Option<Arc<Shared>>>,
    /// The round in which it got its place (see `State`).
    round: Cell<u64>,
    /// Is it inside `blocking`?
    blocked: Cell<bool>,
    /// Did it use a lot of stack?
    deep: Cell<bool>,
}

thread_local! {
    static THREAD: ThisThread = const {
        ThisThread {
            stack: Cell::new(None),
            pool: RefCell::new(None),
            round: Cell::new(0),
            blocked: Cell::new(false),
            deep: Cell::new(false),
        }
    };
}

/// An address near the top of the stack.
#[inline(never)]
fn stack_address() -> usize {
    let here = 0u8;
    std::hint::black_box(&here) as *const u8 as usize
}

/// Call this first on a thread with a stack of [`crate::STACK_SIZE`] that
/// runs Flock code: `await` can then run pods on it.
pub fn has_big_stack() {
    THREAD.with(|t| t.stack.set(Some(stack_address())));
}

/// Is there enough stack left to run a pod on this one?
fn room_on_stack() -> bool {
    note_deep_stack().is_some_and(|used| used < crate::INLINE_STACK)
}

/// How much of its stack this thread uses now, if known. Remembers if it's
/// a lot.
#[cold]
pub(super) fn note_deep_stack() -> Option<usize> {
    THREAD.with(|t| {
        let used = t.stack.get()?.abs_diff(stack_address());
        if used > KEEP_STACK {
            t.deep.set(true);
        }
        Some(used)
    })
}

/// Runs `wait`, which waits for something (another pod, a file, input, a
/// process, the GPU, the clock). On a pool thread, another one can run pods
/// meanwhile. Elsewhere it just runs it.
pub fn blocking<T>(wait: impl FnOnce() -> T) -> T {
    /// Back to running, also after a panic.
    struct Back(Arc<Shared>);
    impl Drop for Back {
        fn drop(&mut self) {
            THREAD.with(|t| t.blocked.set(false));
            self.0.state().take_place();
        }
    }
    let pool = THREAD.with(|t| {
        if t.blocked.get() {
            return None;
        }
        t.pool.borrow().clone()
    });
    let _back = pool.map(|p| {
        THREAD.with(|t| t.blocked.set(true));
        let mut state = p.state();
        state.give_up_place();
        p.staff(state);
        Back(p)
    });
    wait()
}

/// A new pod: `cell` is its future. It's queued now, or when the last of its
/// future arguments is ready, so it holds no thread while it waits for them.
pub(super) fn add(pod: Pod, cell: &FutureCell) {
    let task = Arc::new(Task(Mutex::new(Some(pod))));
    cell.set_task(task.clone());
    task.move_on();
}

/// The future that the pod in `task` asked is done.
pub(crate) fn argument_done(task: &Arc<Task>) {
    task.set(|pod| pod.asked = false);
    task.move_on();
}

/// For `await`: if nobody has started this pod yet, runs it on this thread's
/// stack, after the pods whose futures it takes as arguments, if they
/// haven't started either. Never any other pod (see the top of this file):
/// waiting for a pod is waiting for its arguments too.
///
/// If one of them runs somewhere else, or without enough stack left, this
/// returns early: pool threads run the rest, and the caller waits.
pub(super) fn run_here(cell: &FutureCell) {
    if !room_on_stack() {
        return;
    }
    /// The pods on the way: each waits for the next one, its argument. A
    /// list, not recursion: a chain can be long. While they're in here,
    /// they aren't queued when that argument is done: this thread goes on
    /// with them, and waking another one for that would take longer.
    struct Path(Vec<(Arc<Task>, Arc<FutureCell>)>);
    impl Drop for Path {
        fn drop(&mut self) {
            for (task, _) in &self.0 {
                task.set(|pod| pod.claims -= 1);
                task.move_on();
            }
        }
    }
    let mut path = Path(Vec::new());
    loop {
        let next = path.0.last().map_or(cell, |(_, argument)| argument);
        if next.is_done() {
            // Back to the pod that waits for it.
            match path.0.pop() {
                Some((task, _)) => task.set(|pod| pod.claims -= 1),
                None => return,
            }
            continue;
        }
        let Some(task) = next.task() else { return }; // done just now
                                                      // `None` if it's running somewhere else.
        let waits_for = task.pod().as_mut().map(|pod| {
            let argument = pod.next_wait().cloned();
            pod.claims += argument.is_some() as u32;
            argument
        });
        match waits_for {
            Some(Some(argument)) => path.0.push((task, argument)),
            Some(None) => {
                if !run_task(&task) {
                    task.move_on();
                    return;
                }
            }
            // Often it's tiny: this thread can then go on with the others
            // sooner than it could sleep and wake. The task isn't locked
            // meanwhile.
            None if done_soon(next) => {}
            None => return,
        }
    }
}

/// Waits a moment for a pod that runs on another thread, without sleeping.
fn done_soon(cell: &FutureCell) -> bool {
    let start = Instant::now();
    while !cell.is_done() {
        if start.elapsed() > SOON {
            return false;
        }
        std::hint::spin_loop();
    }
    true
}

/// Runs the pod in `task` on this thread, or says that it can't.
fn run_task(task: &Task) -> bool {
    let on_pool_thread = THREAD.with(|t| t.pool.borrow().is_some());
    let pool = match &*task.pod() {
        Some(pod) => pod.pool().0.clone(),
        None => return false,
    };
    let mut state = pool.state();
    // The main program's thread is one of the `max` that run pods while it
    // runs one. If as many are at work already, it leaves the pod to them.
    // (With one more than there are cores, they'd slow each other down.)
    if !on_pool_thread && state.computing() >= pool.max {
        return false;
    }
    let Some(pod) = task.take() else { return false };
    if pod.queued {
        state.forget(task);
    }
    if on_pool_thread {
        drop(state);
        pod.run();
        return true;
    }
    state.take_place();
    drop(state);
    THREAD.with(|t| *t.pool.borrow_mut() = Some(pool.clone()));
    pod.run();
    THREAD.with(|t| *t.pool.borrow_mut() = None);
    let mut state = pool.state();
    state.give_up_place();
    pool.staff(state);
    true
}

/// `FLOCK_POD_THREADS`, or the number of cores.
fn default_max() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("FLOCK_POD_THREADS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
    })
}

impl Default for Pool {
    fn default() -> Pool {
        Pool::new(default_max())
    }
}

impl Pool {
    pub fn new(max: usize) -> Pool {
        Pool(Arc::new(Shared {
            max,
            state: Mutex::new(State {
                busy: 1, // the main program
                most: MAX_THREADS,
                ..State::default()
            }),
            wake: Condvar::new(),
            closing: Condvar::new(),
            pods_talk: AtomicBool::new(false),
        }))
    }

    /// How many threads it has started so far.
    pub fn threads_started(&self) -> usize {
        self.0.state().started
    }

    pub(super) fn set_pods_talk(&self) {
        self.0.pods_talk.store(true, Ordering::Relaxed);
    }

    pub(super) fn pods_talk(&self) -> bool {
        self.0.pods_talk.load(Ordering::Relaxed)
    }

    /// How many pods were taken from the queue so far. `None` if everything
    /// waits, except for the main program, which asks this.
    pub(super) fn others_go_on(&self) -> Option<u64> {
        let state = self.0.state();
        let on_its_way = |w: &Entry| w.verdict.get().is_some() || w.wait.is_over();
        let all_wait = state.busy <= 1
            && state.called + state.starting == 0
            && !state.waits.values().rev().any(on_its_way)
            && !state.queue.iter().any(|t| t.pod().is_some());
        (!all_wait).then_some(state.left)
    }

    /// `sleep` waits for a pod or a message: `blocking`, and `entry` says
    /// what for (see `waiting.rs`).
    pub(super) fn wait(&self, entry: Entry, sleep: impl FnOnce()) {
        let pool = &self.0;
        let has_place = THREAD.with(|t| !t.blocked.get() && t.pool.borrow().is_some());
        let mut state = pool.state();
        let number = state.next_wait;
        state.next_wait += 1;
        state.waits.insert(number, entry);
        state.busy -= 1;
        let nothing_runs = state.busy == 0;
        if has_place {
            THREAD.with(|t| t.blocked.set(true));
            state.give_up_place();
            pool.staff(state);
            if nothing_runs {
                drop(pool.look_if_stuck(pool.state()));
            }
        } else {
            drop(pool.look_if_stuck(state));
        }
        sleep();
        let mut state = pool.state();
        state.waits.remove(&number);
        state.busy += 1;
        if has_place {
            THREAD.with(|t| t.blocked.set(false));
            state.take_place();
        }
    }

    /// How many tasks are in the queue.
    #[cfg(test)]
    pub(super) fn queued(&self) -> usize {
        self.0.state().queue.len()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.0.state().closed = true;
        self.0.wake.notify_all();
        self.0.closing.notify_all();
    }
}

impl State {
    /// The threads that have a place, without those that haven't woken up.
    fn computing(&self) -> usize {
        self.running - self.called - self.starting
    }

    /// This thread runs pods now, or goes on after a wait.
    fn take_place(&mut self) {
        self.running += 1;
        THREAD.with(|t| t.round.set(self.round));
    }

    /// This thread waits, or stops. (It may have lost its place already.)
    fn give_up_place(&mut self) {
        if THREAD.with(|t| t.round.get()) == self.round {
            self.running -= 1;
        } else {
            self.long -= 1;
        }
    }

    /// This thread's pod is done. If it took long, it needs a new place.
    fn renew_place(&mut self) {
        if THREAD.with(|t| t.round.get()) != self.round {
            self.long -= 1;
            self.take_place();
        }
    }

    /// An `await` took the pod out of `task`.
    fn forget(&mut self, task: &Task) {
        self.inline += 1;
        if self.queue.back().is_some_and(|t| std::ptr::eq(&**t, task)) {
            self.queue.pop_back();
            return;
        }
        self.taken += 1;
        if self.taken > 64 && self.taken * 2 > self.queue.len() {
            self.queue.retain(|t| t.pod().is_some());
            self.taken = 0;
        }
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes sure that the queue is being worked on: calls or starts a
    /// thread if there's a free place. One is enough, because it's called
    /// for each pod added, each pod taken from the queue and each place given
    /// up. If one is on its way already, that's enough too: it calls the next
    /// one when it takes its pod. So a few tiny pods, which this thread may
    /// run itself before the others wake up, don't wake a thread each. If
    /// there's no free place, a thread has to watch how long that lasts.
    fn staff<'a>(self: &'a Arc<Self>, mut state: MutexGuard<'a, State>) {
        if state.queue.is_empty() || state.giving_up {
            return;
        }
        if state.running >= self.max {
            if !state.watching {
                state.watching = true;
                if state.idle > state.called {
                    state.watch_wanted = true;
                    self.wake.notify_one();
                } else if self.start_thread(&mut state, true).is_err() {
                    state.watching = false; // the next call tries again
                }
            }
            return;
        }
        if state.called + state.starting > 0 {
            return;
        }
        state.running += 1;
        if state.idle > state.called + state.watch_wanted as usize {
            state.called += 1;
            drop(state);
            self.wake.notify_one();
            return;
        }
        let Err(error) = self.start_thread(&mut state, false) else {
            state.starting += 1;
            return;
        };
        state.running -= 1;
        state.full = Some(error.to_string());
        if state.alive == 0 {
            drop(self.fail_queue(state));
        }
        // Otherwise others will get to it when their pods end. If they all
        // wait for one of these pods, `look_if_stuck` finds that.
    }

    /// No thread can be started for the pods in the queue, and none will get
    /// to them: they fail.
    fn fail_queue<'a>(&'a self, mut state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let error = state.full.clone().unwrap_or_default();
        // A pod that fails can put others in the queue (it's their
        // argument), which comes back here: the loop does those too, without
        // nesting.
        state.giving_up = true;
        while let Some(task) = state.queue.pop_front() {
            drop(state);
            if let Some(pod) = task.take() {
                pod.fail(format!("could not start a thread for the pod: {error}"));
            }
            state = self.state();
        }
        state.taken = 0;
        state.giving_up = false;
        state
    }

    /// Called when `busy` went down. At 0, nothing more happens by itself:
    /// see `waiting.rs`.
    fn look_if_stuck<'a>(&'a self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        if state.busy > 0 || state.giving_up || state.called + state.starting > 0 {
            return state;
        }
        // Has one been woken that hasn't got here yet? If so it's nearly always
        // one that started to wait a moment ago, so those come first: there
        // can be thousands of others.
        let goes_on = |w: &Entry| w.verdict.get().is_some() || w.wait.is_over();
        if state.waits.values().rev().any(goes_on) {
            return state;
        }
        if state.queue.iter().any(|t| t.pod().is_some()) {
            // A thread will take it, unless there can't be another one and
            // those there are all wait.
            return match state.full {
                Some(_) => {
                    let state = self.fail_queue(state);
                    // That may have helped the others, or not.
                    self.look_if_stuck(state)
                }
                None => state,
            };
        }
        if self.pods_talk.load(Ordering::Relaxed) {
            waiting::end_all(state.waits.values().collect());
        }
        state
    }

    fn start_thread(self: &Arc<Self>, state: &mut State, watches: bool) -> std::io::Result<()> {
        if state.alive >= state.most {
            return Err(std::io::Error::other(format!(
                "{} pods are waiting at the same time, and each one holds a thread",
                state.most
            )));
        }
        let pool = self.clone();
        let thread = std::thread::Builder::new()
            .name("flock-pods".into())
            .stack_size(POD_STACK_SIZE);
        #[cfg(test)]
        let thread = match state.no_threads {
            true => thread.stack_size(usize::MAX / 4),
            false => thread,
        };
        thread.spawn(move || {
            pool.work(watches);
            // There may be work for one more thread now.
            let mut state = pool.state();
            state.alive -= 1;
            if state.full.take().is_some() {
                pool.staff(state);
                state = pool.state();
            }
            drop(pool.look_if_stuck(state));
        })?;
        state.started += 1;
        state.alive += 1;
        Ok(())
    }

    /// Watches the queue until it's empty. If nothing leaves it for a
    /// moment, though all places are taken, the pods that have them compute
    /// for long. Other threads then get their places: as many pods can
    /// start again as there are places.
    ///
    /// Only one thread does this, and only while pods are in the queue. It
    /// looks once more before it stops, so a program that fills and empties
    /// the queue all the time doesn't wake it each time.
    fn watch<'a>(self: &'a Arc<Self>, mut state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let mut was_empty = false;
        let mut waited = 0;
        while !state.closed {
            let (left, inline) = (state.left, state.inline);
            state = self
                .closing
                .wait_timeout_while(state, PATIENCE, |s| !s.closed)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if state.queue.is_empty() {
                if was_empty {
                    break;
                }
                was_empty = true;
                continue;
            }
            was_empty = false;
            if state.left != left || state.long >= MAX_LONG {
                waited = 0;
                continue;
            }
            waited += 1;
            if state.inline != inline && waited < PATIENCE_INLINE {
                continue;
            }
            waited = 0;
            // The threads being woken or started keep their places.
            let computing = state.computing();
            state.long += computing;
            state.running -= computing;
            state.round += 1;
            for _ in 0..self.max.min(state.queue.len()) {
                self.staff(state);
                state = self.state();
            }
        }
        state.watching = false;
        state
    }

    /// What a pool thread does. A new one watches the queue first, or has a
    /// place already.
    fn work(self: &Arc<Self>, mut watches: bool) {
        has_big_stack();
        THREAD.with(|t| *t.pool.borrow_mut() = Some(self.clone()));
        let mut state = self.state();
        if !watches {
            state.starting -= 1;
        }
        loop {
            if watches {
                state = self.watch(state);
            } else {
                // Its place was taken when it was called or started.
                THREAD.with(|t| t.round.set(state.round));
                state = self.run_pods(state);
                state.give_up_place();
                if THREAD.with(|t| t.deep.get()) {
                    self.staff(state);
                    return;
                }
            }
            if state.closed || state.idle >= KEEP_IDLE.max(self.max) {
                return;
            }
            state.idle += 1;
            while state.called == 0 && !state.watch_wanted {
                if state.closed {
                    return;
                }
                state = self.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.idle -= 1;
            watches = state.called == 0;
            if watches {
                state.watch_wanted = false;
            } else {
                state.called -= 1;
            }
        }
    }

    /// Runs pods until there are none, or too many threads run them (which
    /// happens after a wait), or a pod has used a lot of stack.
    fn run_pods<'a>(
        self: &'a Arc<Self>,
        mut state: MutexGuard<'a, State>,
    ) -> MutexGuard<'a, State> {
        let mut busy = false;
        while state.running <= self.max && !THREAD.with(|t| t.deep.get()) {
            let Some(task) = state.queue.pop_front() else {
                break;
            };
            state.busy += !busy as usize;
            busy = true;
            state.left += 1;
            self.staff(state); // the next pod may need a thread
            match task.take() {
                Some(pod) => {
                    drop(task);
                    pod.run();
                    state = self.state();
                    state.renew_place();
                }
                None => {
                    state = self.state();
                    state.taken = state.taken.saturating_sub(1);
                    state.renew_place();
                }
            }
        }
        state.busy -= busy as usize;
        // Also when it found no pod: until now it was on its way to one. (Not
        // if it ends now: then another one can start.)
        match THREAD.with(|t| t.deep.get()) {
            true => state,
            false => self.look_if_stuck(state),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::PodKind;
    use crate::error::Span;
    use crate::interp::tests::run_program_with;
    use crate::value::Value;

    // Issue #94: an `await` went to sleep at once when a pod it needs ran on
    // another thread, also when that one was about to end.
    #[test]
    fn await_looks_a_moment_before_it_sleeps() {
        const ROUNDS: usize = 50;
        let done_in_time = || {
            let mut n = 0;
            for _ in 0..ROUNDS {
                let new = FutureCell::new(1, PodKind::Thread, Span::new(1, 1, 1), "f".into());
                let cell = Arc::new(new);
                // An empty task: the pod runs.
                cell.set_task(Arc::new(Task(Mutex::new(None))));
                let (ready, go) = (AtomicBool::new(false), AtomicBool::new(false));
                std::thread::scope(|s| {
                    s.spawn(|| {
                        ready.store(true, Ordering::SeqCst);
                        while !go.load(Ordering::SeqCst) {
                            std::hint::spin_loop();
                        }
                        let start = Instant::now();
                        while start.elapsed() < SOON / 8 {}
                        cell.complete_if_empty(Ok(Value::Unit));
                    });
                    while !ready.load(Ordering::SeqCst) {
                        std::thread::yield_now();
                    }
                    go.store(true, Ordering::SeqCst);
                    run_here(&cell);
                    n += cell.is_done() as usize;
                });
            }
            n
        };
        // When other tests keep the machine busy, the two threads don't always
        // run at once, so it gets many tries. Without the look, about one
        // round in a hundred is in time.
        let most_are = move || {
            has_big_stack();
            (0..400).any(|_| done_in_time() > ROUNDS / 2)
        };
        let thread = std::thread::Builder::new().stack_size(POD_STACK_SIZE);
        assert!(thread.spawn(most_are).unwrap().join().unwrap());
    }

    // The pods fail, also those that wait for them as arguments, without
    // nesting and without hanging.
    #[test]
    fn pods_fail_when_no_thread_can_be_started() {
        let rt = run_program_with(
            "fn inc(x: int) -> int { return x + 1 }
var f = pod[thread] inc(0)
for i in 0..20000 { f = pod[thread] inc(f) }
show(await f else 0 - 1, await pod[thread] inc(1) else 0 - 2)
",
            |rt| rt.pool.0.state().no_threads = true,
        );
        rt.wait_for_pods().unwrap();
        assert_eq!(rt.pool.threads_started(), 0);
    }

    // Issue #113: when the main program had woken a reader and then waited
    // before that one ran, everything seemed to wait, and the readers that
    // had no thread yet failed.
    #[test]
    fn pods_wait_for_a_thread_while_others_go_on() {
        for _ in 0..20 {
            let mut s = crate::Session::new(Box::new(std::io::sink()), false, false);
            s.interp.runtime().pool.0.state().most = 20;
            s.run(
                "import std.mailbox
import std.time
fn read(box: Mailbox[int]) -> int { return match box.recv() { Some(n) => n, None => 0 } }
let box: Mailbox[int] = mailbox.new(1)
let readers = map(0..100, (i) => pod[thread] read(box))
time.sleep(0.02)
for i in 0..100 { box.send(1) }
assert(fold(readers, 0, (n, r) => n + await r) == 100)
",
            )
            .unwrap();
            assert!(s.pod_threads_started() <= 25);
        }
    }

    // Issue #94: each new pod woke a thread, although one was on its way.
    #[test]
    fn threads_are_called_one_at_a_time() {
        let pool = super::Pool::new(8);
        let task = || std::sync::Arc::new(super::Task(std::sync::Mutex::new(None)));
        let add = || {
            let mut state = pool.0.state();
            state.queue.push_back(task());
            pool.0.staff(state);
        };
        pool.0.state().idle = 5; // nobody wakes up in this test
        (0..3).for_each(|_| add());
        let counts = || {
            let state = pool.0.state();
            (state.called, state.running)
        };
        assert_eq!(counts(), (1, 1));

        // Each one that wakes up takes a pod and calls the next one, so all
        // three pods run at once.
        for (called, running) in [(1, 2), (1, 3), (0, 3)] {
            let mut state = pool.0.state();
            state.called -= 1;
            state.idle -= 1;
            state.queue.pop_front();
            pool.0.staff(state);
            assert_eq!(counts(), (called, running));
        }
    }
}
