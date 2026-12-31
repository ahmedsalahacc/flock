//! Waiting for a pod or a message, and noticing when that would never end.
//!
//! Without mailboxes no program can hang by itself (see `pool.rs`). With
//! them it can: two pods wait for each other's message, or a sender failed
//! before it closed the mailbox.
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
//! *A circle of pods.* A future can get anywhere through a mailbox, also to
//! the pod that it's the result of. A pod that waits for itself, directly or
//! through others, is found when the last one starts to wait, while other
//! pods still run ([`check_circle`]).

use std::sync::{Arc, OnceLock};

use super::pool::blocking;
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
    /// Who waits: the main program, or this pod.
    pod: Option<Arc<FutureCell>>,
    span: Span,
}

/// The program is stuck: tells all of `entries`.
pub(super) fn end_all(mut sorted: Vec<&Entry>) {
    sorted.sort_by_key(|e| e.pod.as_ref().map_or(0, |p| p.id));
    let mut waits: Vec<String> = sorted
        .iter()
        .take(MAX_LINES)
        .map(|e| {
            let who = match &e.pod {
                Some(pod) => pod_name(pod),
                None => "the main program".into(),
            };
            match e.wait {
                Wait::AllPods(_) => format!("{who} {}", e.wait.describe()),
                _ => format!("{who} {} (line {})", e.wait.describe(), line_text(e.span)),
            }
        })
        .collect();
    if sorted.len() > MAX_LINES {
        waits.push(format!("and {} more", sorted.len() - MAX_LINES));
    }
    let stuck = Arc::new(Stuck {
        waits,
        span: sorted.iter().find(|e| e.pod.is_some()).map(|e| e.span),
    });
    // First all the verdicts: many can sleep at the same mailbox, and each
    // `wake` wakes all of those.
    for e in &sorted {
        let _ = e.verdict.set(stuck.clone());
    }
    for e in &sorted {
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
        blocking(|| {
            let pool = &self.rt.pool;
            pool.wait_starts(Entry {
                wait,
                verdict: verdict.clone(),
                pod: self.pod.cloned(),
                span: self.span,
            });
            sleep(&verdict);
            pool.wait_ends(&verdict);
        });
        match verdict.get() {
            None => Ok(()),
            Some(stuck) => Err(self.stuck_error(stuck)),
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

/// While the pod `me` awaits `target`: written in its future, for the others.
pub(super) struct Awaits<'a>(&'a FutureCell);

impl<'a> Awaits<'a> {
    pub(super) fn new(me: &'a FutureCell, target: &Arc<FutureCell>) -> Awaits<'a> {
        me.set_awaits(Some(target.clone()));
        Awaits(me)
    }
}

impl Drop for Awaits<'_> {
    fn drop(&mut self) {
        self.0.set_awaits(None);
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
