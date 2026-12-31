//! Waiting for a pod or a message, and noticing when that would never end.
//!
//! Without mailboxes and `Shared` values no program can hang by itself (see
//! `pool.rs`). With them it can: two pods wait for each other's message, or a
//! sender failed before it closed the mailbox.
//!
//! *Everything waits.* Each wait that only another pod or the main program
//! can end goes through [`Waiter::wait`], which writes it down in the pool.
//! `State::busy` counts the threads that run Flock code of this program and
//! aren't in there: one that sleeps, reads a file or waits for the GPU goes
//! on by itself, so it counts as busy. When that count reaches 0 and no pod
//! is in the queue, nothing can change any more, except that a thread may
//! have been woken a moment ago: then what it waited for has happened. If
//! that's not so for any of them, the program is stuck, and all the waits
//! end with an error. So this is exact: a program that can go on is never
//! stopped.
//!
//! *A circle of pods.* A future can get anywhere through a mailbox or a
//! `Shared`, also to the pod that it's the result of. A pod that waits for itself, directly or
//! through others, is found when the last one starts to wait, while other
//! pods still run ([`check_circle`]).

use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use super::Runtime;
use crate::error::{FlockError, Span};
use crate::mailbox::Mailbox;
use crate::modules::line_text;
use crate::value::{FutureCell, Signal};

/// What a thread waits for.
pub(super) enum Wait {
    /// A message in this mailbox.
    Message(Arc<Mailbox>),
    /// Room in this mailbox.
    Room(Arc<Mailbox>),
    Pod(Arc<FutureCell>),
    AnyPod(Vec<Arc<FutureCell>>, Arc<Signal>),
    /// The end of the program: every pod has to finish.
    AllPods(Arc<Runtime>),
}

impl Wait {
    /// Has it happened?
    pub(super) fn is_over(&self) -> bool {
        match self {
            Wait::Message(m) => m.has_message(),
            Wait::Room(m) => m.has_room(),
            Wait::Pod(cell) => cell.is_done(),
            Wait::AnyPod(cells, _) => cells.iter().any(|c| c.is_done()),
            Wait::AllPods(rt) => rt.live_pods() == 0,
        }
    }

    /// Wakes the thread, to look at its [`Verdict`].
    pub(super) fn wake(&self) {
        match self {
            Wait::Message(m) | Wait::Room(m) => m.wake_all(),
            Wait::Pod(cell) => cell.wake_all(),
            Wait::AnyPod(_, signal) => signal.give(),
            Wait::AllPods(rt) => rt.wake_all(),
        }
    }

    fn describe(&self) -> String {
        match self {
            Wait::Message(_) => "waits for a message".into(),
            Wait::Room(_) => "waits for room in a full mailbox".into(),
            Wait::Pod(cell) => format!("waits for {}", pod_name(cell)),
            Wait::AnyPod(..) => "waits for one of several pods".into(),
            Wait::AllPods(_) => "has ended".into(),
        }
    }
}

fn pod_name(cell: &FutureCell) -> String {
    format!("pod #{} (`{}`)", cell.id, cell.what)
}

/// Set when the program is stuck: what everyone waited for.
pub(super) type Verdict = OnceLock<Arc<Stuck>>;

#[derive(Debug)]
pub(super) struct Stuck {
    /// Who waits for what, a line each.
    waits: Vec<String>,
    /// Where the first pod waits.
    span: Option<Span>,
}

/// The most lines about who waits for what.
const MAX_LINES: usize = 8;

/// One wait, in the pool's list.
pub(super) struct Entry {
    pub(super) wait: Wait,
    pub(super) verdict: Arc<Verdict>,
    who: Who,
    span: Span,
    /// The `await`s under this one on the same stack (each runs the pod it
    /// awaits itself), the last ones, and how many more there are.
    under: Vec<Await>,
    more: usize,
}

/// Who waits.
#[derive(Clone)]
enum Who {
    Main,
    /// The function that an isolated pod's process runs.
    IsolatedPod,
    Pod(Arc<FutureCell>),
}

impl Who {
    /// The main program first, then the pods as they were started.
    fn order(&self) -> u64 {
        match self {
            Who::Main | Who::IsolatedPod => 0,
            Who::Pod(cell) => cell.id,
        }
    }

    fn name(&self) -> String {
        match self {
            Who::Main => "the main program".into(),
            Who::IsolatedPod => "the isolated pod".into(),
            Who::Pod(cell) => pod_name(cell),
        }
    }
}

/// An `await` that isn't over.
#[derive(Clone)]
struct Await {
    who: Who,
    target: Arc<FutureCell>,
    span: Span,
}

thread_local! {
    /// The `await`s on this thread's stack, in a program with mailboxes or `Shared` values.
    static AWAITS: RefCell<Vec<Await>> = const { RefCell::new(Vec::new()) };
}

/// The program is stuck: tells all of `entries`.
pub(super) fn end_all(entries: Vec<&Entry>) {
    // Who waits for what, and where. (Nowhere: the end of the program.)
    let mut waits: Vec<(&Who, String, Option<Span>)> = Vec::new();
    let mut more = 0;
    for e in &entries {
        let span = (!matches!(e.wait, Wait::AllPods(_))).then_some(e.span);
        waits.push((&e.who, e.wait.describe(), span));
        more += e.more;
        for a in &e.under {
            let what = format!("waits for {}", pod_name(&a.target));
            waits.push((&a.who, what, Some(a.span)));
        }
    }
    waits.sort_by_key(|(who, ..)| who.order());
    let mut lines: Vec<String> = waits
        .iter()
        .take(MAX_LINES)
        .map(|(who, what, span)| match span {
            Some(span) => format!("{} {what} (line {})", who.name(), line_text(*span)),
            None => format!("{} {what}", who.name()),
        })
        .collect();
    more += waits.len() - lines.len();
    if more > 0 {
        lines.push(format!("and {more} more"));
    }
    let first_pod = waits.iter().find(|(who, ..)| matches!(who, Who::Pod(_)));
    let stuck = Arc::new(Stuck {
        waits: lines,
        span: first_pod.and_then(|(_, _, span)| *span),
    });
    // First all the verdicts: many can sleep at the same mailbox, and each
    // `wake` wakes all of those.
    for e in &entries {
        let _ = e.verdict.set(stuck.clone());
    }
    for e in &entries {
        e.wait.wake();
    }
}

/// Who waits, and where.
pub(crate) struct Waiter<'a> {
    pub(super) rt: &'a Arc<Runtime>,
    /// The future of the pod that waits; `None` for the main program.
    pub(super) pod: Option<&'a Arc<FutureCell>>,
    pub(super) span: Span,
}

impl Waiter<'_> {
    /// `sleep` waits until `wait` is over or the verdict is set. It must not
    /// keep a lock.
    pub(super) fn wait(&self, wait: Wait, sleep: impl FnOnce(&Verdict)) -> Result<(), FlockError> {
        let verdict = Arc::new(Verdict::new());
        let (under, more) = AWAITS.with_borrow(|awaits| {
            // The last one is this wait itself, if it's an `await`.
            let itself = matches!(wait, Wait::Pod(_)) as usize;
            let under = &awaits[..awaits.len().saturating_sub(itself)];
            let more = under.len().saturating_sub(MAX_LINES);
            (under[more..].to_vec(), more)
        });
        let entry = Entry {
            wait,
            verdict: verdict.clone(),
            who: self.who(),
            span: self.span,
            under,
            more,
        };
        self.rt.pool.wait(entry, || sleep(&verdict));
        match verdict.get() {
            None => Ok(()),
            Some(stuck) => Err(self.stuck_error(stuck)),
        }
    }

    fn who(&self) -> Who {
        match self.pod {
            Some(cell) => Who::Pod(cell.clone()),
            None if self.rt.in_worker() => Who::IsolatedPod,
            None => Who::Main,
        }
    }

    fn stuck_error(&self, stuck: &Stuck) -> FlockError {
        // The end of the program has no place of its own.
        let at_end = self.span.line == 0;
        let span = stuck.span.filter(|_| at_end).unwrap_or(self.span);
        let mut e = FlockError::stuck(
            "the program is stuck: everything is waiting, and nothing is left to wake it",
            span,
        );
        e.notes.extend(stuck.waits.iter().cloned());
        // Often the reason: a sender failed before it closed the mailbox.
        for cell in self.rt.failed().iter().take(3) {
            if let Some(why) = cell.error() {
                e.notes.push(format!(
                    "{} has failed: {} (line {})",
                    pod_name(cell),
                    why.message,
                    line_text(why.span)
                ));
            }
        }
        e
    }

    /// Waits for `cell`'s pod to be done.
    pub(super) fn wait_for(&self, cell: &Arc<FutureCell>) -> Result<(), FlockError> {
        self.wait(Wait::Pod(cell.clone()), |stuck| {
            cell.sleep_until_done(|| stuck.get().is_some())
        })
    }
}

/// How many pods [`check_circle`] follows. A longer circle is still found
/// once everything else waits.
const MAX_CIRCLE: usize = 1000;

/// While an `await` runs, in a program with mailboxes or `Shared` values: others can see what it
/// waits for.
pub(super) struct Awaits<'a>(Option<&'a FutureCell>);

impl<'a> Awaits<'a> {
    pub(super) fn new(waiter: &Waiter<'a>, target: &Arc<FutureCell>) -> Awaits<'a> {
        let me = waiter.pod.map(|cell| &**cell);
        if let Some(me) = me {
            me.set_awaits(Some(target.clone()));
        }
        AWAITS.with_borrow_mut(|awaits| {
            awaits.push(Await {
                who: waiter.who(),
                target: target.clone(),
                span: waiter.span,
            })
        });
        Awaits(me)
    }
}

impl Drop for Awaits<'_> {
    fn drop(&mut self) {
        if let Some(me) = self.0 {
            me.set_awaits(None);
        }
        // Freed after the borrow: it can be the last use of a future.
        let last = AWAITS.with_borrow_mut(|awaits| awaits.pop());
        drop(last);
    }
}

/// Does `target` wait for `me`, which is about to wait for `target`? (`me`
/// has said so already. When two pods close a circle at the same moment, at
/// least one of them sees it.)
pub(super) fn check_circle(
    me: &Arc<FutureCell>,
    target: &Arc<FutureCell>,
    span: Span,
) -> Result<(), FlockError> {
    let mut path = vec![target.clone()];
    while path.len() <= MAX_CIRCLE {
        let last = path.last().expect("not empty");
        if Arc::ptr_eq(last, me) {
            let mut e =
                FlockError::runtime("this pod waits for itself, so it would never end", span);
            if path.len() > 1 {
                let mut names = vec![pod_name(me)];
                names.extend(path.iter().map(|c| pod_name(c)));
                if names.len() > MAX_LINES {
                    let more = names.len() - MAX_LINES;
                    names.splice(MAX_LINES - 1..names.len() - 1, [format!("{more} more")]);
                }
                e.notes
                    .push(format!("each waits for the next: {}", names.join(" -> ")));
            }
            return Err(e);
        }
        if last.is_done() {
            return Ok(());
        }
        match last.waits_for() {
            Some(next) => path.push(next),
            None => return Ok(()),
        }
    }
    Ok(())
}
