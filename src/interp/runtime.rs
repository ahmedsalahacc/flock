//! What the main program and all its pods share: where output goes, which
//! pods are running, the program's source and `flock bench`'s times.

use std::sync::MutexGuard;
use std::time::Duration;

use super::*;

/// State shared by the main interpreter and every pod it starts.
pub struct Runtime {
    /// Where `show` writes. Locked per line, so lines from pods never mix.
    pub(super) out: Mutex<Box<dyn Write + Send>>,
    pub(super) next_pod: AtomicU64,
    /// Runs the pods. Shared with other runtimes in an isolated pod's
    /// process, which has a new runtime for each call.
    pub(crate) pool: Arc<Pool>,
    /// Failed pods that nobody has awaited (yet).
    pub(super) failed: Mutex<Vec<Arc<FutureCell>>>,
    /// `flock run --trace`: log when pods start, finish and are awaited.
    pub(super) trace: bool,
    pub(super) start: Instant,
    /// The program's source(s), to send to isolated pods.
    pub(super) program: Mutex<SentProgram>,
    /// The processes that run isolated pods.
    pub(super) workers: Workers,
    /// Functions, lambdas and structs by number, to rebuild values that
    /// come back from isolated pods.
    pub(super) defs: Mutex<Arc<Defs>>,
    /// `flock bench`: run every pod call one way, and time it.
    pub(super) bench: OnceLock<Bench>,
    /// Pods that haven't finished, and the most there have been at once.
    pub(super) live: Mutex<Live>,
    pub(super) live_changed: std::sync::Condvar,
    pub(super) peak_live: AtomicU64,
    /// `flock test`: `exit()` fails the test instead of ending the run.
    pub(super) testing: std::sync::atomic::AtomicBool,
    /// Does this run in an isolated pod's process?
    in_worker: std::sync::atomic::AtomicBool,
}

/// The most pods the main program keeps unfinished: starting another waits
/// for one to finish. A loop like `w = pod[gpu] step(w)` can start pods much
/// faster than they run. Any of them can turn out to wait for something, and
/// then takes a thread, or a process if it's isolated: that's why the limit
/// is low.
///
/// It doesn't run one of them itself meanwhile: it would be stuck under a
/// pod that never ends, or that waits for something the main program does
/// next (write a file, `exit`).
///
/// Once the program has made a mailbox or a `Shared`, they may all be waiting
/// for something that the main program does next. So pods that have used one
/// don't count, and it goes on when all the others wait, or nothing has
/// happened for `PATIENCE`.
pub const MAX_LIVE_PODS: usize = 256;

/// See [`Runtime::start_pod`].
const FREE_ENOUGH: usize = MAX_LIVE_PODS / 2;

/// With this many unfinished pods, a pod that starts another waits a moment
/// for some to finish. Never longer: they may all be waiting for something
/// that this pod does next.
const MANY_PODS: usize = 10_000;

/// How long that moment is, at most.
const A_MOMENT: Duration = Duration::from_millis(20);

/// How long the main program waits for other pods when none of them starts or
/// finishes, in a program whose pods can talk. They may compute for long, or
/// wait for the main program in a way that can't be seen: a loop that sleeps
/// until a file is there, say.
const PATIENCE: Duration = Duration::from_secs(1);

/// Pods that haven't finished.
pub(super) struct Live {
    count: usize,
    /// How many of them have used a mailbox or a `Shared`.
    talking: usize,
    /// How many have finished so far.
    finished: u64,
    /// How many are many now: `MANY_PODS`, or more after waiting for them
    /// didn't help. Otherwise a pod that starts 100,000 pods which all have
    /// to wait would lose a moment with each.
    many: usize,
    /// The same for the main program, from `MAX_LIVE_PODS` on, when pods can
    /// talk.
    many_for_main: usize,
    /// The same, for the pods that haven't talked.
    many_quiet: usize,
    /// Has the program made a mailbox or a `Shared`? Then pods may be waiting
    /// for something that the main program does later.
    pods_talk: bool,
}

impl Default for Live {
    fn default() -> Live {
        Live {
            count: 0,
            talking: 0,
            finished: 0,
            many: MANY_PODS,
            many_for_main: MAX_LIVE_PODS,
            many_quiet: MAX_LIVE_PODS,
            pods_talk: false,
        }
    }
}

impl Live {
    /// The pods that haven't used a mailbox or a `Shared`.
    fn quiet(&self) -> usize {
        self.count - self.talking
    }

    /// There's one fewer that counts. Does the main program have to know?
    fn one_less_quiet(&mut self) -> bool {
        let n = self.quiet();
        let tell = n == self.many_quiet - 1 || n == self.many_quiet / 2;
        if n == FREE_ENOUGH {
            self.many_quiet = MAX_LIVE_PODS;
        }
        tell
    }
}

/// Counts a pod as live until it has finished.
pub(super) struct LivePod {
    pub(super) rt: Arc<Runtime>,
    cell: Arc<FutureCell>,
}

impl Drop for LivePod {
    fn drop(&mut self) {
        let mut live = self.rt.live();
        live.count -= 1;
        live.finished += 1;
        let mut tell = false;
        if self.cell.has_talked() {
            live.talking -= 1;
        } else {
            tell = live.one_less_quiet();
        }
        if live.count == MANY_PODS / 2 {
            live.many = MANY_PODS;
        }
        if live.count == FREE_ENOUGH {
            live.many_for_main = MAX_LIVE_PODS;
        }
        // Someone may wait for one of these, and then looks for itself.
        let n = live.count;
        if tell || n == 0 || n == live.many / 2 || n == live.many_for_main / 2 {
            self.rt.live_changed.notify_all();
        }
    }
}

/// How `flock bench` runs every `pod[...]` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchMode {
    /// As written (just timed).
    AsWritten,
    /// As a plain call, on the caller's thread.
    Inline,
    /// As this kind of pod (falling back to the call's own kind when the
    /// function can't run that way).
    Pod(PodKind),
}

/// Times per function for `flock bench`.
pub struct Bench {
    pub mode: BenchMode,
    /// Why some functions can't run on the GPU, by name.
    pub gpu_reasons: HashMap<String, String>,
    /// By function name: (calls, total time, reason it ran its own way).
    pub stats: Mutex<std::collections::BTreeMap<String, BenchStat>>,
}

#[derive(Debug, Default, Clone)]
pub struct BenchStat {
    pub calls: u64,
    pub time: std::time::Duration,
    /// Set when the function couldn't run the bench's way.
    pub fallback: Option<String>,
}

impl Bench {
    pub(super) fn record(&self, what: &str, calls: u64, time: std::time::Duration) {
        let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let e = s.entry(what.to_string()).or_default();
        e.calls += calls;
        e.time += time;
    }

    pub(super) fn fallback(&self, what: &str, why: String) {
        let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        s.entry(what.to_string())
            .or_default()
            .fallback
            .get_or_insert(why);
    }
}

impl Runtime {
    pub fn new(out: Box<dyn Write + Send>, trace: bool) -> Arc<Runtime> {
        Runtime::with_pool(out, trace, Arc::default())
    }

    pub fn with_pool(out: Box<dyn Write + Send>, trace: bool, pool: Arc<Pool>) -> Arc<Runtime> {
        Arc::new(Runtime {
            out: Mutex::new(out),
            next_pod: AtomicU64::new(1),
            pool,
            failed: Mutex::default(),
            trace,
            start: Instant::now(),
            program: Mutex::default(),
            workers: Workers::default(),
            defs: Mutex::new(Arc::new(Defs::default())),
            bench: OnceLock::new(),
            live: Mutex::default(),
            live_changed: std::sync::Condvar::new(),
            peak_live: AtomicU64::new(0),
            testing: std::sync::atomic::AtomicBool::new(false),
            in_worker: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// This runs an isolated pod's call.
    pub fn set_in_worker(&self) {
        self.in_worker.store(true, Ordering::Relaxed);
    }

    pub(super) fn in_worker(&self) -> bool {
        self.in_worker.load(Ordering::Relaxed)
    }

    /// `flock test` is running this program's tests.
    pub fn set_testing(&self) {
        self.testing.store(true, Ordering::Relaxed);
    }

    fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Counts a new pod. First waits for others to finish if there are too
    /// many: the main program while there are [`MAX_LIVE_PODS`], a pod for a
    /// moment while there are [`MANY_PODS`].
    pub(super) fn start_pod(self: &Arc<Self>, cell: &Arc<FutureCell>, from_main: bool) -> LivePod {
        let mut live = self.live();
        if from_main {
            live = self.wait_for_quiet_pods(live);
            // The others may be waiting for the main program: only a moment.
            if live.pods_talk && live.count >= live.many_for_main {
                live = self
                    .live_changed
                    .wait_timeout_while(live, A_MOMENT, |l| l.count > l.many_for_main / 2)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                if live.count >= live.many_for_main {
                    live.many_for_main *= 2;
                }
            }
        } else if live.count >= live.many {
            drop(live);
            live = pool::blocking(|| {
                self.live_changed
                    .wait_timeout_while(self.live(), A_MOMENT, |l| l.count > l.many / 2)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            });
            if live.count >= live.many {
                live.many *= 2;
            }
        }
        live.count += 1;
        self.peak_live
            .fetch_max(live.count as u64, Ordering::Relaxed);
        LivePod {
            rt: self.clone(),
            cell: cell.clone(),
        }
    }

    /// The main program waits while there are too many pods that haven't used
    /// a mailbox or a `Shared`.
    fn wait_for_quiet_pods<'a>(&'a self, mut live: MutexGuard<'a, Live>) -> MutexGuard<'a, Live> {
        // Any free slot will do, but tiny pods finish faster than the main
        // program wakes up: give them a moment to free several.
        const SHORT: Duration = Duration::from_micros(200);
        // How often to look whether the others go on.
        const LOOK: Duration = Duration::from_millis(2);
        let mut last = None; // what had happened, and when
        while live.quiet() >= live.many_quiet {
            if live.pods_talk {
                let finished = live.finished;
                drop(live); // the pool's lock comes first
                let taken = self.pool.others_go_on();
                live = self.live();
                let now = taken.map(|taken| (taken, finished));
                let since = match last {
                    Some((what, since)) if what == now => since,
                    _ => Instant::now(),
                };
                last = Some((now, since));
                if now.is_none() || since.elapsed() > PATIENCE {
                    // Not again for the next one.
                    if live.quiet() >= live.many_quiet {
                        live.many_quiet *= 2;
                        live.many_for_main = live.many_for_main.max(live.many_quiet);
                    }
                    break;
                }
            }
            let (many, talk) = (live.many_quiet, live.pods_talk);
            let too_many = |l: &mut Live| l.quiet() >= many && l.pods_talk == talk;
            live = match talk {
                true => {
                    let waited = self.live_changed.wait_timeout_while(live, LOOK, too_many);
                    waited.unwrap_or_else(|e| e.into_inner()).0
                }
                false => {
                    let waited = self.live_changed.wait_while(live, too_many);
                    waited.unwrap_or_else(|e| e.into_inner())
                }
            };
            if live.quiet() < many {
                let not_enough = |l: &mut Live| l.quiet() > many / 2 && l.pods_talk == talk;
                let waited = self
                    .live_changed
                    .wait_timeout_while(live, SHORT, not_enough);
                live = waited.unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        live
    }

    /// `cell`'s pod uses a mailbox or a `Shared` for the first time.
    #[cold]
    pub(super) fn pod_talks(&self, cell: &FutureCell) {
        let mut live = self.live();
        cell.set_talked();
        live.talking += 1;
        if live.one_less_quiet() {
            self.live_changed.notify_all();
        }
    }

    /// The program makes a mailbox. Not with `flock bench`'s plain calls: a
    /// reader would wait for a sender that hasn't started.
    pub(super) fn mailbox_made(&self, span: Span) -> R<()> {
        if self.bench().is_some_and(|b| b.mode == BenchMode::Inline) {
            return Err(rt(
                "a program with a mailbox needs pods that run at the same time, not plain calls",
                span,
            ));
        }
        self.pods_can_talk();
        Ok(())
    }

    /// From now on pods can wait for something that the main program does
    /// later. It may be waiting for them to finish already.
    pub(super) fn pods_can_talk(&self) {
        self.pool.set_pods_talk();
        let mut live = self.live();
        if !live.pods_talk {
            live.pods_talk = true;
            self.live_changed.notify_all();
        }
    }

    /// How many pods haven't finished.
    pub(super) fn live_pods(&self) -> usize {
        self.live().count
    }

    pub(super) fn wake_all(&self) {
        let _live = self.live();
        self.live_changed.notify_all();
    }

    /// The most pods that were running at once.
    pub fn peak_live_pods(&self) -> u64 {
        self.peak_live.load(Ordering::Relaxed)
    }

    /// Turn on `flock bench` mode (before running anything).
    pub fn enable_bench(&self, bench: Bench) {
        let _ = self.bench.set(bench);
    }

    pub fn bench(&self) -> Option<&Bench> {
        self.bench.get()
    }

    /// Record a checked source (and all definitions so far) so isolated
    /// pods can be given the same program.
    pub fn add_source(&self, source: &str, defs: Arc<Defs>) {
        let mut program = self.program();
        program.sources.push(Source::new(false, source));
        self.set_program(program, defs);
    }

    /// The last source, a REPL entry, failed while running: its names can't
    /// be used any more. It gets a new id, so that no worker that has it
    /// with its names is used again.
    pub fn last_source_failed(&self) {
        {
            let mut p = self.program.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = p.sources.last_mut() {
                *s = Source::new(true, &s.text);
            }
        }
        self.workers.end_outdated(&self.program());
    }

    pub fn set_program(&self, program: SentProgram, defs: Arc<Defs>) {
        *self.program.lock().unwrap_or_else(|e| e.into_inner()) = program;
        *self.defs.lock().unwrap_or_else(|e| e.into_inner()) = defs;
    }

    pub(super) fn program(&self) -> SentProgram {
        self.program
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Ends the processes that wait for an isolated pod to run.
    pub fn end_workers(&self) {
        self.workers.end_idle();
    }

    pub(super) fn defs(&self) -> Arc<Defs> {
        self.defs.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// `io.print`: program output without a newline.
    pub(super) fn write_text(&self, text: &str) -> std::io::Result<()> {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        write!(out, "{text}")
    }

    /// Write one line of program output.
    pub(super) fn show_line(&self, line: &str) -> std::io::Result<()> {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        writeln!(out, "{line}")
    }

    /// Flush program output (before the process exits).
    pub fn flush(&self) {
        let _ = self.out.lock().unwrap_or_else(|e| e.into_inner()).flush();
    }

    /// Never panics, even if stderr can't be written.
    pub(super) fn trace(&self, msg: impl FnOnce() -> String) {
        if self.trace {
            let ms = self.start.elapsed().as_secs_f64() * 1000.0;
            let _ = writeln!(std::io::stderr(), "[trace {ms:8.1} ms] {}", msg());
        }
    }

    pub(super) fn warn_unawaited(cell: &FutureCell) {
        if let Some(e) = cell.error() {
            let _ = writeln!(
                std::io::stderr(),
                "warning: pod[{}] #{} (`{}`, started at line {}) failed and was never awaited: {} (at line {}, column {})",
                cell.kind.name(),
                cell.id,
                cell.what,
                crate::modules::line_text(cell.span),
                e.message,
                crate::modules::line_text(e.span),
                e.span.col
            );
        }
    }

    pub(super) fn failed(&self) -> MutexGuard<'_, Vec<Arc<FutureCell>>> {
        self.failed.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reports the failed pods that nobody can await any more (no future
    /// left). Others are kept for later, until they're awaited.
    pub fn report_lost_failures(&self) {
        self.failed().retain(|cell| {
            let lost = is_lost(cell);
            if lost {
                Self::warn_unawaited(cell);
            }
            !lost && !cell.was_awaited()
        });
    }

    /// Wait for every pod that hasn't finished (including pods started by
    /// pods). Only after all of them have finished are errors from pods that
    /// nobody awaited reported as warnings, so a pod that is awaited late by
    /// another pod isn't reported by mistake.
    ///
    /// The error: they'd never finish, because all of them wait for messages.
    pub fn wait_for_pods(self: &Arc<Self>) -> Result<(), FlockError> {
        let end = Waiter {
            rt: self,
            pod: None,
            span: Span {
                line: 0,
                col: 0,
                len: 0,
            },
        };
        let mut result = Ok(());
        while self.live_pods() > 0 {
            let r = end.wait(Wait::AllPods(self.clone()), |stuck| {
                let asleep = |live: &mut Live| live.count > 0 && stuck.get().is_none();
                drop(self.live_changed.wait_while(self.live(), asleep));
            });
            // They all get an error now, so they end.
            result = result.and(r);
        }
        let mut failed = std::mem::take(&mut *self.failed());
        failed.sort_by_key(|cell| cell.id);
        for cell in failed {
            if !cell.was_awaited() {
                Self::warn_unawaited(&cell);
            }
        }
        result
    }
}

/// Can nobody await this pod any more, and nobody has? (`cell` is in
/// `Runtime::failed`.)
fn is_lost(cell: &Arc<FutureCell>) -> bool {
    // In this order: another pod may be awaiting it right now, and then drop
    // its future. Once nobody else has it, `was_awaited` can't change.
    let nobody_has_it = Arc::strong_count(cell) == 1;
    std::sync::atomic::fence(Ordering::Acquire);
    nobody_has_it && !cell.was_awaited()
}

#[cfg(test)]
mod tests {
    use super::*;

    // A pod that failed got a "never awaited" warning when another pod
    // awaited it, and dropped its future, just while this looked.
    #[test]
    fn a_pod_that_is_being_awaited_isnt_lost() {
        let (tx, rx) = std::sync::mpsc::channel::<Arc<FutureCell>>();
        let awaits = std::thread::spawn(move || {
            for cell in rx {
                assert!(cell.value_now().is_some());
            }
        });
        for i in 0..200_000 {
            let span = Span::new(1, 1, 1);
            let cell = Arc::new(FutureCell::new(i, PodKind::Thread, span, "f".into()));
            cell.complete_if_empty(Err(FlockError::runtime("failed", span)));
            tx.send(cell.clone()).unwrap();
            while !cell.was_awaited() {
                assert!(!is_lost(&cell), "after {i} pods");
            }
            assert!(!is_lost(&cell));
        }
        drop(tx);
        awaits.join().unwrap();
    }
}
