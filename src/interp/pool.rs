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
//!
//! # Why nothing can hang
//!
//! 1. *A pod in the queue gets a thread.* While the queue isn't empty,
//!    either `max` threads are running (not [`blocking`]), or one is being
//!    woken or started: `staff` is called wherever that could stop being
//!    true, when a pod is added and when a thread stops running pods.
//!    Every wait in a pod is inside `blocking`: for a pod, a slot, the GPU,
//!    a file, input, a process, the clock. Running threads take pods until
//!    the queue is empty. If a thread can't be started and none is running,
//!    the pods in the queue fail with that error.
//! 2. *A pod can start, and go on.* If it isn't in the queue, it waits for
//!    its arguments, and the last one that is done puts it there. Once it
//!    runs, its thread goes on or waits for a pod. What's left is a
//!    circle: pods that wait for each other. A pod can only wait for a
//!    future it was given or made itself. One it was given was made before
//!    the pod was, and no pod can get hold of its own future, so waiting
//!    pods can't form a circle.
//! 3. *Running a pod on another's stack adds no wait.* A paused pod
//!    continues only when the one above it on the same stack is done. The
//!    one above is always the one it awaits, or an argument that one waits
//!    for, so it would have waited for that anyway. This is why `await` never picks up any other pod: with
//!    `a` paused under `b`, and `b` waiting for `a`, both would hang.
//!
//! (3) needs futures to be the only way to wait for a pod. Mailboxes (Phase
//! 9) would be another one.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

use super::pods::Pod;
use crate::value::FutureCell;

/// Native stack of each pool thread: the same as the main interpreter
/// thread, so the same recursion depth works inline and in a pod.
pub const POD_STACK_SIZE: usize = crate::STACK_SIZE;

/// A thread that has used more stack than this ends when its pod is done,
/// which gives the memory back.
const KEEP_STACK: usize = 4 << 20;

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

    /// Queues the pod if it's time: its arguments are ready, and it hasn't
    /// been queued or run yet.
    fn queue_if_ready(self: &Arc<Task>) {
        let pool = match &mut *self.pod() {
            Some(pod) if !pod.queued && pod.next_wait().is_none() => {
                pod.queued = true;
                pod.pool().0.clone()
            }
            _ => return,
        };
        let mut state = pool.state();
        state.queue.push_back(self.clone());
        pool.staff(state);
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
}

#[derive(Default)]
struct State {
    /// Pods to run, the oldest first. One that an `await` took is left in
    /// here as an empty task.
    queue: VecDeque<Arc<Task>>,
    /// About how many tasks in `queue` are empty.
    taken: usize,
    /// Threads that run or look for a pod, and aren't in `blocking`. Also
    /// the main program's while it runs a pod (see `run_here`).
    running: usize,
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
            self.0.state().running += 1;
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
        state.running -= 1;
        p.staff(state);
        Back(p)
    });
    wait()
}

/// A new pod: `cell` is its future. It's queued now, or when the last of its
/// future arguments is ready, so it holds no thread while it waits for them.
pub(super) fn add(pod: Pod, cell: &FutureCell) {
    let waits_for: Vec<_> = pod.waits_for().cloned().collect();
    let task = Arc::new(Task(Mutex::new(Some(pod))));
    cell.set_task(task.clone());
    for argument in waits_for {
        argument.tell_pod(&task);
    }
    task.queue_if_ready();
}

/// One of the futures that the pod in `task` takes as arguments is done.
pub(crate) fn argument_done(task: &Arc<Task>) {
    task.queue_if_ready();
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
    // Each is an argument of the one before. A list, not recursion: a chain
    // can be long.
    let mut arguments: Vec<Arc<FutureCell>> = Vec::new();
    loop {
        let next = arguments.last().map_or(cell, |c| c);
        if next.is_done() {
            if arguments.pop().is_none() {
                return;
            }
            continue;
        }
        let Some(task) = next.task() else { return }; // done just now
        let argument = match &*task.pod() {
            Some(pod) => pod.next_wait().cloned(),
            None => return, // it's running
        };
        match argument {
            Some(c) => arguments.push(c),
            None => {
                if !run_task(&task) {
                    return;
                }
            }
        }
    }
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
    if !on_pool_thread && state.running - state.called - state.starting >= pool.max {
        return false;
    }
    let Some(pod) = task.take() else { return false };
    if pod.queued {
        state.forget(task);
    }
    if on_pool_thread {
        drop(state);
        pod.run();
    } else {
        pool.run_on_main(state, pod);
    }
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
            state: Mutex::default(),
            wake: Condvar::new(),
        }))
    }

    /// The main program runs the oldest pod in the queue on its stack (see
    /// `Runtime::make_room`). False if there's none, or no room for it.
    pub(super) fn run_oldest(&self) -> bool {
        if !room_on_stack() {
            return false;
        }
        let mut state = self.0.state();
        while let Some(task) = state.queue.pop_front() {
            if let Some(pod) = task.take() {
                self.0.run_on_main(state, pod);
                return true;
            }
            state.taken = state.taken.saturating_sub(1);
        }
        false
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
    }
}

impl State {
    /// An `await` took the pod out of `task`.
    fn forget(&mut self, task: &Task) {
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

    /// Runs a pod on the main program's thread, which is one of the pool's
    /// meanwhile.
    fn run_on_main<'a>(self: &'a Arc<Self>, mut state: MutexGuard<'a, State>, pod: Pod) {
        state.running += 1;
        drop(state);
        THREAD.with(|t| *t.pool.borrow_mut() = Some(self.clone()));
        pod.run();
        THREAD.with(|t| *t.pool.borrow_mut() = None);
        let mut state = self.state();
        state.running -= 1;
        self.staff(state);
    }

    /// Makes sure that the queue is being worked on: calls or starts a
    /// thread if fewer than `max` are running. One is enough, because it's
    /// called for each pod added and each thread that stops running.
    fn staff<'a>(self: &'a Arc<Self>, mut state: MutexGuard<'a, State>) {
        if state.queue.is_empty() || state.running >= self.max || state.giving_up {
            return;
        }
        state.running += 1;
        if state.idle > state.called {
            state.called += 1;
            drop(state);
            self.wake.notify_one();
            return;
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
        let thread = thread.spawn(move || pool.work());
        let error = match thread {
            Ok(_) => {
                state.started += 1;
                state.starting += 1;
                return;
            }
            Err(e) => e,
        };
        state.running -= 1;
        if state.running > 0 {
            return; // the others will get to it
        }
        // Every thread waits, maybe for one of these pods. A pod that fails
        // can put others in the queue (it's their argument), which comes
        // back here: the loop does those too, without nesting.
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
    }

    /// What a pool thread does (it's counted in `running` from the start).
    fn work(self: Arc<Self>) {
        has_big_stack();
        THREAD.with(|t| *t.pool.borrow_mut() = Some(self.clone()));
        let mut state = self.state();
        state.starting -= 1;
        loop {
            // After a wait there can be more than `max`: some stop here.
            if state.running <= self.max {
                if let Some(task) = state.queue.pop_front() {
                    drop(state);
                    match task.take() {
                        Some(pod) => {
                            drop(task);
                            pod.run();
                            state = self.state();
                        }
                        None => {
                            state = self.state();
                            state.taken = state.taken.saturating_sub(1);
                        }
                    }
                    if THREAD.with(|t| t.deep.get()) {
                        state.running -= 1;
                        self.staff(state);
                        return;
                    }
                    continue;
                }
            }
            state.running -= 1;
            // Keep some more than `max`, for programs that wait a lot.
            if state.closed || state.idle >= self.max * 4 {
                return;
            }
            state.idle += 1;
            while state.called == 0 {
                if state.closed {
                    return;
                }
                state = self.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.called -= 1;
            state.idle -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::interp::tests::run_program_with;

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
        rt.wait_for_pods();
        assert_eq!(rt.pool.threads_started(), 0);
    }
}
