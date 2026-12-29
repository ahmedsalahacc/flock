//! The processes that run isolated pods (`flock __worker`, see `worker.rs`).
//!
//! Starting one takes a millisecond, and then it has to check the whole
//! program, so a process is used again for the next call. It keeps the
//! program and the constants it was sent, nothing else. Each runs one call
//! at a time: with none free, a new one is started.

use std::io::{BufReader, ErrorKind};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

use super::*;
use crate::wire::{self, Call, Kept, Request};

/// After a call whose arguments and result take more than this, the worker
/// ends, so that it doesn't hold on to the memory while it waits.
const BIG: usize = 64 << 20;

/// Can these workers wait for a call, with constants of these sizes? At most
/// one per core, and together at most `BIG` of constants. One can always,
/// also with more: a program that uses a big constant would otherwise send
/// it with each call.
fn fits_limits(kept: impl ExactSizeIterator<Item = usize>, cores: usize) -> bool {
    let n = kept.len();
    n <= 1 || (n <= cores && kept.sum::<usize>() <= BIG)
}

/// The program as isolated pods get it.
#[derive(Clone, Default)]
pub struct SentProgram {
    repl: bool,
    /// One for a file, every entry that ran for the REPL.
    pub sources: Vec<Source>,
}

#[derive(Clone)]
pub struct Source {
    /// Never used twice in a process.
    id: u64,
    /// A REPL entry that failed while running: its names can't be used, but
    /// a value it made can still be in a variable.
    failed: bool,
    pub(super) text: Arc<str>,
}

impl SentProgram {
    pub fn new(repl: bool) -> SentProgram {
        SentProgram {
            repl,
            sources: Vec::new(),
        }
    }
}

impl Source {
    pub fn new(failed: bool, text: &str) -> Source {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Source {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            failed,
            text: text.into(),
        }
    }
}

/// The processes waiting for a call, the one used last at the end.
#[derive(Default)]
pub struct Workers {
    idle: Mutex<Vec<Worker>>,
}

/// How a call given to a worker ended.
enum Ran {
    /// With a result, or an error of the call itself. `true`: the worker
    /// can be used again.
    Done(Result<Value, FlockError>, bool),
    /// The process ended (or sent nonsense) before the call started.
    NotStarted,
    /// The same, while the call was running.
    Died,
}

impl Workers {
    /// Runs an isolated pod's call and returns its result, passing its
    /// output on. If the process ends without a result (it crashed, called
    /// `exit`, or was killed), that's an error for whoever awaits the pod,
    /// not a crash of this program.
    pub fn run(
        &self,
        rt: &Runtime,
        program: &SentProgram,
        globals: &[Value],
        call: Call,
    ) -> Result<Value, FlockError> {
        let span = call.span;
        let fail = |msg: String| FlockError::runtime(msg, span);
        let mut call = Some(call);
        loop {
            let (mut worker, used_before) = match self.take(program) {
                Some(w) => (w, true),
                None => (Worker::start().map_err(fail)?, false),
            };
            match worker.run(rt, program, globals, &mut call) {
                Ran::Done(result, usable) => {
                    if usable {
                        self.put_back(worker, &rt.program());
                    }
                    return result;
                }
                // It ended while it was waiting for a call, which can happen
                // at any time (someone killed it). Nothing of this call has
                // run, so another process can.
                Ran::NotStarted if used_before => {
                    rt.trace(|| format!("process {} had ended", worker.pid));
                }
                Ran::NotStarted | Ran::Died => {
                    let how = match worker.wait() {
                        Ok(s) => match s.code() {
                            Some(c) => format!("it exited with code {c}"),
                            None => "it was stopped by the operating system".to_string(),
                        },
                        Err(e) => format!("its status is unknown ({e})"),
                    };
                    return Err(fail(format!(
                        "the isolated pod's process ended without a result: {how}"
                    )));
                }
            }
        }
    }

    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<Worker>> {
        self.idle.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The worker used last, of those that fit the program.
    fn take(&self, program: &SentProgram) -> Option<Worker> {
        let mut idle = self.idle();
        let i = idle.iter().rposition(|w| w.fits(program))?;
        Some(idle.remove(i))
    }

    /// Keeps `worker` for a later call, at most one per core. `now` is the
    /// program as it is now: an entry may have failed during the call.
    fn put_back(&self, worker: Worker, now: &SentProgram) {
        static CORES: OnceLock<usize> = OnceLock::new();
        let cores =
            *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
        if !worker.fits(now) {
            return;
        }
        let mut ended = Vec::new();
        let mut idle = self.idle();
        idle.push(worker);
        while !fits_limits(idle.iter().map(|w| w.kept.bytes), cores) {
            ended.push(idle.remove(0));
        }
        drop(idle); // before the ones in `ended` end
    }

    /// Ends the idle workers that don't fit the program any more.
    pub(super) fn end_outdated(&self, program: &SentProgram) {
        let ended: Vec<Worker> = self.idle().extract_if(.., |w| !w.fits(program)).collect();
        drop(ended);
    }

    /// Ends every idle worker.
    pub(super) fn end_idle(&self) {
        let ended = std::mem::take(&mut *self.idle());
        drop(ended);
    }
}

struct Worker {
    /// `None` once it's left to end by itself.
    process: Option<Child>,
    pid: u32,
    /// Open as long as the process is needed: it stops when this closes,
    /// also when this program is killed.
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    /// The ids of the program's sources it has.
    sources: Vec<u64>,
    kept: Kept,
}

impl Worker {
    fn start() -> Result<Worker, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("can't find the flock program to start an isolated pod: {e}"))?;
        let mut process = Command::new(exe)
            .arg("__worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("could not start a process for the isolated pod: {e}"))?;
        Ok(Worker {
            stdin: process.stdin.take(),
            stdout: BufReader::new(process.stdout.take().expect("piped")),
            pid: process.id(),
            process: Some(process),
            sources: Vec::new(),
            kept: Kept::default(),
        })
    }

    /// Does it have the same sources, as far as both go? It can have more: a
    /// REPL entry added after this call was made.
    fn fits(&self, program: &SentProgram) -> bool {
        let ids = program.sources.iter().map(|s| s.id);
        self.sources.iter().zip(ids).all(|(a, b)| *a == b)
    }

    /// Sends the call and what the worker doesn't have yet, and waits for
    /// the result. `call` is taken out once it has started: from then on it
    /// must not run again, and doesn't need memory here.
    fn run(
        &mut self,
        rt: &Runtime,
        program: &SentProgram,
        globals: &[Value],
        call: &mut Option<Call>,
    ) -> Ran {
        let c = call.as_ref().expect("not started yet");
        let span = c.span;
        let fail = |msg: String| Err(FlockError::runtime(msg, span));
        let mut size = c.size();
        let new = match c.globals(globals, &self.kept) {
            Ok(new) => new,
            Err(m) => return Ran::Done(fail(m), true), // nothing was sent
        };
        rt.trace(|| {
            format!(
                "pod #{} runs in process {}; it is sent {} bytes of values",
                c.pod_id,
                self.pid,
                size + new.bytes.len()
            )
        });
        let mut req = Request::new(c, &new.bytes);
        req.trace = rt.trace;
        req.repl = program.repl;
        if self.sources.is_empty() {
            req.program_args = stdlib::program_args();
        }
        let missing = program.sources.iter().skip(self.sources.len());
        req.sources = missing
            .clone()
            .map(|s| (s.failed, (&*s.text).into()))
            .collect();
        match req.write_to(self.stdin.as_mut().expect("open")) {
            Ok(()) => {}
            // Too big to send; nothing was.
            Err(e) if e.kind() == ErrorKind::InvalidInput => {
                return Ran::Done(fail(e.to_string()), true)
            }
            Err(_) => return Ran::NotStarted,
        }
        drop(req);
        self.sources.extend(missing.map(|s| s.id));
        self.kept.add(new);

        while let Ok(Some((tag, payload))) = wire::read_frame(&mut self.stdout) {
            match tag {
                wire::F_STARTED => *call = None,
                wire::F_OUTPUT => {
                    let _ = rt.show_line(&String::from_utf8_lossy(&payload));
                }
                wire::F_PARTIAL => {
                    let _ = rt.write_text(&String::from_utf8_lossy(&payload));
                }
                wire::F_RESULT => {
                    size += payload.len();
                    let result = wire::decode_result(&payload, &rt.defs());
                    // A result without a start: it gave up on the request.
                    let usable = call.is_none() && result.is_ok() && size <= BIG;
                    let result = result.unwrap_or_else(|m| {
                        fail(format!("couldn't read the isolated pod's result: {m}"))
                    });
                    return Ran::Done(result, usable);
                }
                _ => break,
            }
        }
        match call {
            Some(_) => Ran::NotStarted,
            None => Ran::Died,
        }
    }

    /// Lets the process end, and waits for it.
    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.stdin = None;
        self.process.as_mut().expect("not ended").wait()
    }
}

/// Closing its stdin ends the process. The system keeps an ended process
/// until its parent has asked how it ended: that takes a moment, so nobody
/// waits for it here.
impl Drop for Worker {
    fn drop(&mut self) {
        self.stdin = None;
        let Some(mut process) = self.process.take() else {
            return;
        };
        if matches!(process.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = std::thread::Builder::new()
            .stack_size(64 << 10)
            .spawn(move || process.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // QA on #84: the limit was for each worker, so 20 of them kept 60 MB
    // each.
    #[test]
    fn waiting_workers_keep_a_limited_amount_together() {
        let fits = |kept: &[usize]| fits_limits(kept.iter().copied(), 4);
        assert!(fits(&[0; 4]));
        assert!(!fits(&[0; 5]));
        assert!(fits(&[BIG / 4; 4]));
        assert!(!fits(&[60 << 20, 60 << 20]));
        assert!(!fits(&[0, BIG + 1]));
        assert!(fits(&[BIG * 10]));
    }
}
