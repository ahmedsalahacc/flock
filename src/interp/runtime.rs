//! What the main program and all its pods share: where output goes, which
//! pods are running, the program's source and `flock bench`'s times.

use super::*;

/// Native stack reserved for each pod thread: the same as the main
/// interpreter thread, so the same recursion depth works inline and in a pod.
pub const POD_STACK_SIZE: usize = crate::STACK_SIZE;

/// A started pod, as tracked by the runtime.
pub(super) struct PodEntry {
    pub(super) cell: Arc<FutureCell>,
    /// `None` once the thread has been joined.
    pub(super) handle: Option<JoinHandle<()>>,
}

/// State shared by the main interpreter and every pod it starts.
pub struct Runtime {
    /// Where `show` writes. Locked per line, so lines from pods never mix.
    pub(super) out: Mutex<Box<dyn Write + Send>>,
    pub(super) next_pod: AtomicU64,
    /// Pods whose thread hasn't been joined yet, plus failed pods that
    /// nobody has awaited (yet). Awaited pods are removed right away.
    pub(super) pods: Mutex<Vec<PodEntry>>,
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
    /// Pods whose thread is running (or waiting for its arguments), and
    /// the most there have been at once.
    pub(super) live: Mutex<usize>,
    pub(super) live_changed: std::sync::Condvar,
    pub(super) peak_live: AtomicU64,
    /// `flock test`: `exit()` fails the test instead of ending the run.
    pub(super) testing: std::sync::atomic::AtomicBool,
}

/// The most pods the main program keeps running at once: starting another
/// waits for one to finish. A loop like `w = pod[gpu] step(w)` can queue
/// work much faster than it runs; this keeps it from using up threads and
/// memory. Pods started by pods don't wait (a pod waiting for a slot that
/// its own children hold would never finish).
pub const MAX_LIVE_PODS: usize = 256;

/// Counts a pod as live until its thread ends.
pub(super) struct LivePod(Arc<Runtime>);

impl Drop for LivePod {
    fn drop(&mut self) {
        let mut live = self.0.live.lock().unwrap_or_else(|e| e.into_inner());
        *live -= 1;
        self.0.live_changed.notify_all();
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
        Arc::new(Runtime {
            out: Mutex::new(out),
            next_pod: AtomicU64::new(1),
            pods: Mutex::new(Vec::new()),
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

    /// A slot for a new pod; the main program waits while
    /// [`MAX_LIVE_PODS`] are running.
    pub(super) fn start_pod(self: &Arc<Self>, from_main: bool) -> LivePod {
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        while from_main && *live >= MAX_LIVE_PODS {
            live = self
                .live_changed
                .wait(live)
                .unwrap_or_else(|e| e.into_inner());
        }
        *live += 1;
        self.peak_live.fetch_max(*live as u64, Ordering::Relaxed);
        LivePod(self.clone())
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

    pub(super) fn pods(&self) -> std::sync::MutexGuard<'_, Vec<PodEntry>> {
        self.pods.lock().unwrap_or_else(|e| e.into_inner())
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

    /// A pod was awaited: join its thread and stop tracking it.
    pub(super) fn forget(&self, id: u64) {
        let entry = {
            let mut pods = self.pods();
            pods.iter()
                .position(|p| p.cell.id == id)
                .map(|i| pods.swap_remove(i))
        };
        if let Some(PodEntry {
            handle: Some(h), ..
        }) = entry
        {
            let _ = h.join(); // the thread is already finishing
        }
    }

    /// Join the threads of pods that have finished, so their resources are
    /// freed. A failed pod that nobody can await any more (no future left)
    /// is reported right away; other failed pods are kept for later.
    pub fn reap(&self) {
        let mut pods = self.pods();
        let mut i = 0;
        while i < pods.len() {
            let finished = pods[i].handle.as_ref().is_none_or(|h| h.is_finished());
            if !finished {
                i += 1;
                continue;
            }
            if let Some(h) = pods[i].handle.take() {
                let _ = h.join();
            }
            let cell = &pods[i].cell;
            let keep = !cell.was_awaited() && cell.error().is_some();
            if keep && Arc::strong_count(cell) == 1 {
                Self::warn_unawaited(cell);
                pods.swap_remove(i);
            } else if keep {
                i += 1;
            } else {
                pods.swap_remove(i);
            }
        }
    }

    /// Wait for every pod that is still running (including pods started by
    /// pods). Only after all of them have finished are errors from pods that
    /// nobody awaited reported as warnings, so a pod that is awaited late by
    /// another pod isn't reported by mistake.
    pub fn wait_for_pods(&self) {
        loop {
            let handles: Vec<JoinHandle<()>> = self
                .pods()
                .iter_mut()
                .filter_map(|p| p.handle.take())
                .collect();
            if handles.is_empty() {
                break;
            }
            for h in handles {
                let _ = h.join();
            }
        }
        let mut pods = std::mem::take(&mut *self.pods());
        pods.sort_by_key(|p| p.cell.id);
        for p in pods {
            if !p.cell.was_awaited() {
                Self::warn_unawaited(&p.cell);
            }
        }
    }
}
