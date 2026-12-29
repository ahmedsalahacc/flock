//! The threads that run pods: a queue and a few threads, instead of a
//! thread for each pod.
//!
//! - Starting a pod puts it in the queue. Pool threads take pods from the
//!   front and run them, about as many at once as there are cores.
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
//!    wherever that could stop being true, when a pod is added and when a
//!    thread gives up its place. A thread with a place gives it up when its
//!    pod waits, or takes the next pod when it ends. If its pod does
//!    neither, because it computes for long or without end, the watching
//!    thread takes the place away. So the front of the queue always moves,
//!    until `MAX_LONG` threads compute without a place; from then on, pods
//!    wait until one of those ends. If a thread can't be started and none
//!    is running, the pods in the queue fail with that error.
//!    Every wait in a pod is inside `blocking`: for a pod, the GPU, a file,
//!    input, a process, the clock.
//! 2. *A pod that has started can go on.* It computes, or waits for a pod,
//!    which by (1) starts too. What's left is a
//!    circle: pods that wait for each other. A pod can only wait for a
//!    future it was given or made itself. One it was given was made before
//!    the pod was, and no pod can get hold of its own future, so waiting
//!    pods can't form a circle.
//! 3. *Running a pod on another's stack adds no wait.* A paused pod
//!    continues only when the one above it on the same stack is done. The
//!    one above is always the one it awaits, so it would have waited for
//!    that anyway. This is why `await` never picks up any other pod: with
//!    `a` paused under `b`, and `b` waiting for `a`, both would hang.
//!
//! (3) needs futures to be the only way to wait for a pod. Mailboxes (Phase
//! 9) would be another one.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use super::pods::Pod;

/// Native stack of each pool thread: the same as the main interpreter
/// thread, so the same recursion depth works inline and in a pod.
pub const POD_STACK_SIZE: usize = crate::STACK_SIZE;

/// A thread that has used more stack than this ends when its pod is done,
/// which gives the memory back.
const KEEP_STACK: usize = 4 << 20;

/// When nothing has left the queue for this long, the pods that run now
/// don't count any more, and others start.
const PATIENCE: Duration = Duration::from_millis(10);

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

/// A pod that may still be waiting for a thread: whoever takes it out runs
/// it. Held by the queue and by the pod's future.
pub struct Task(Mutex<Option<Pod>>);

impl Task {
    fn take(&self) -> Option<Pod> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// The pool it's queued in, if it still has its pod.
    fn pool(&self) -> Option<Arc<Shared>> {
        let pod = self.0.lock().unwrap_or_else(|e| e.into_inner());
        pod.as_ref().map(|p| p.pool().0.clone())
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
    closed: bool,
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

/// For `await`: if nobody has started this pod yet, runs it on this thread's
/// stack. Only ever the pod that is awaited (see the top of this file).
/// Otherwise, or without enough stack left, it does nothing: a pool thread
/// runs the pod, and the caller waits for it.
pub(crate) fn run_here(task: &Task) {
    if !room_on_stack() {
        return;
    }
    if THREAD.with(|t| t.pool.borrow().is_some()) {
        if let Some(pod) = task.take() {
            pod.pool().0.state().forget(task);
            pod.run();
        }
        return;
    }
    // The main program's thread. While it runs a pod it's one of the `max`
    // threads that do; if as many are at work already, it leaves the pod to
    // them. (With one more than there are cores, they'd slow each other
    // down.)
    let Some(pool) = task.pool() else { return };
    let mut state = pool.state();
    if state.computing() >= pool.max {
        return;
    }
    let Some(pod) = task.take() else { return };
    state.forget(task);
    state.take_place();
    drop(state);
    THREAD.with(|t| *t.pool.borrow_mut() = Some(pool.clone()));
    pod.run();
    THREAD.with(|t| *t.pool.borrow_mut() = None);
    let mut state = pool.state();
    state.give_up_place();
    pool.staff(state);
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
            state: Mutex::default(),
            wake: Condvar::new(),
            closing: Condvar::new(),
        }))
    }

    /// Queues a pod. `share` gets its task, for its future, before any
    /// thread can run it.
    pub(super) fn add(&self, pod: Pod, share: impl FnOnce(Arc<Task>)) {
        let task = Arc::new(Task(Mutex::new(Some(pod))));
        share(task.clone());
        let mut state = self.0.state();
        state.queue.push_back(task);
        self.0.staff(state);
    }

    /// How many threads it has started so far.
    pub fn threads_started(&self) -> usize {
        self.0.state().started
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
            self.queue
                .retain(|t| t.0.lock().unwrap_or_else(|e| e.into_inner()).is_some());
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
    /// for each pod added and each place given up. If there's none, a thread
    /// has to watch how long that lasts.
    fn staff<'a>(self: &'a Arc<Self>, mut state: MutexGuard<'a, State>) {
        if state.queue.is_empty() {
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
        if state.running + state.long > 0 {
            return; // others will get to it when their pods end
        }
        // Every thread waits, maybe for one of these pods.
        let stuck = std::mem::take(&mut state.queue);
        state.taken = 0;
        drop(state);
        for pod in stuck.iter().filter_map(|t| t.take()) {
            pod.fail(format!("could not start a thread for the pod: {error}"));
        }
    }

    fn start_thread(self: &Arc<Self>, state: &mut State, watches: bool) -> std::io::Result<()> {
        let pool = self.clone();
        std::thread::Builder::new()
            .name("flock-pods".into())
            .stack_size(POD_STACK_SIZE)
            .spawn(move || pool.work(watches))?;
        state.started += 1;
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
    fn work(self: Arc<Self>, mut watches: bool) {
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
        while state.running <= self.max && !THREAD.with(|t| t.deep.get()) {
            let Some(task) = state.queue.pop_front() else {
                break;
            };
            state.left += 1;
            drop(state);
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
        state
    }
}
