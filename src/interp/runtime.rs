//! What the main program and all its pods share: where output goes, which
//! pods are running, the program's source and `flock bench`'s times.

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
    pub(super) live: Mutex<usize>,
    pub(super) live_changed: std::sync::Condvar,
    pub(super) peak_live: AtomicU64,
    /// `flock test`: `exit()` fails the test instead of ending the run.
    pub(super) testing: std::sync::atomic::AtomicBool,
}

/// With this many pods that haven't finished, the main program doesn't add
/// another one before it has run one of those itself, or waited for one. A
/// loop like `w = pod[gpu] step(w)` can start pods much faster than they
/// run. Any of them can turn out to wait for something, and then takes a
/// thread, or a process if it's isolated: that's why the limit is low.
pub const MAX_PODS: usize = 256;

/// The same for a pod that starts pods. Much higher, because it's normal
/// that many pods wait for the ones they started.
pub const MAX_PODS_FROM_PODS: usize = 10_000;

/// See [`Runtime::make_room`].
const FREE_ENOUGH: usize = MAX_PODS / 2;

/// Counts a pod as live until it has finished.
pub(super) struct LivePod(pub(super) Arc<Runtime>);

impl Drop for LivePod {
    fn drop(&mut self) {
        let mut live = self.0.live();
        *live -= 1;
        // The main program waits for one of these, or looks for itself.
        if matches!(*live, 0 | FREE_ENOUGH) || *live == MAX_PODS - 1 {
            self.0.live_changed.notify_all();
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
            live: Mutex::new(0),
            live_changed: std::sync::Condvar::new(),
            peak_live: AtomicU64::new(0),
            testing: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// `flock test` is running this program's tests.
    pub fn set_testing(&self) {
        self.testing.store(true, Ordering::Relaxed);
    }

    fn live(&self) -> std::sync::MutexGuard<'_, usize> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Counts a new pod.
    pub(super) fn start_pod(self: &Arc<Self>) -> LivePod {
        let mut live = self.live();
        *live += 1;
        self.peak_live.fetch_max(*live as u64, Ordering::Relaxed);
        LivePod(self.clone())
    }

    /// The main program is about to start a pod: runs others here while
    /// there are [`MAX_PODS`].
    ///
    /// Any pod will do, and it can't hang: running a pod on the stack of
    /// another one is a problem if it waits for the one below, but no pod
    /// can wait for the main program, which has no future.
    pub(super) fn make_room(&self) {
        while *self.live() >= MAX_PODS {
            if self.pool.run_oldest() {
                continue;
            }
            // None is in the queue: they all run, or wait for something.
            // Any free place will do, but tiny pods finish faster than the
            // main program wakes up: give them a moment to free several.
            const MOMENT: std::time::Duration = std::time::Duration::from_micros(200);
            let live = self
                .live_changed
                .wait_while(self.live(), |n| *n >= MAX_PODS)
                .unwrap_or_else(|e| e.into_inner());
            drop(
                self.live_changed
                    .wait_timeout_while(live, MOMENT, |n| *n > FREE_ENOUGH)
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
    }

    pub(super) fn too_many_for_a_pod(&self) -> bool {
        *self.live() >= MAX_PODS_FROM_PODS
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

    pub(super) fn failed(&self) -> std::sync::MutexGuard<'_, Vec<Arc<FutureCell>>> {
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
    pub fn wait_for_pods(&self) {
        let mut live = self.live();
        while *live > 0 {
            live = self
                .live_changed
                .wait(live)
                .unwrap_or_else(|e| e.into_inner());
        }
        drop(live);
        let mut failed = std::mem::take(&mut *self.failed());
        failed.sort_by_key(|cell| cell.id);
        for cell in failed {
            if !cell.was_awaited() {
                Self::warn_unawaited(&cell);
            }
        }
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
