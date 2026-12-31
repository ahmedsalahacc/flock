//! `flock __worker`: a process that runs isolated pods, one after another,
//! for the program that started it (see `interp/workers.rs` and `wire.rs`).

use std::io::Read;
use std::process::ExitCode;
use std::sync::{mpsc, Arc, Mutex};

use crate::ast::Defs;
use crate::check::Checker;
use crate::error::{FlockError, Span};
use crate::interp::{stdlib, Interpreter, Pool, Runtime, SentProgram, Source};
use crate::value::Value;
use crate::{modules, wire};

/// The program as far as this process has it. Kept from call to call, with
/// the constants it was sent (in `interp`).
struct Worker {
    checker: Checker,
    interp: Interpreter,
    program: SentProgram,
    defs: Arc<Defs>,
}

impl Worker {
    fn new(repl: bool) -> Worker {
        Worker {
            checker: Checker::new(repl),
            interp: Interpreter::new(Runtime::new(Box::new(std::io::sink()), false)),
            program: SentProgram::new(repl),
            defs: Default::default(),
        }
    }

    /// Check what the parent added to its program, in the same order, so
    /// that every function, lambda and struct has the same number.
    fn add_sources(&mut self, sources: &[(bool, std::borrow::Cow<str>)]) -> Result<(), FlockError> {
        if sources.is_empty() {
            return Ok(());
        }
        let mut programs = Vec::new();
        for (failed, text) in sources {
            let before = failed.then(|| self.checker.clone());
            let (mut program, _) = modules::load(text)?;
            self.checker.check_program(&mut program)?;
            let variants = self.checker.variant_layouts();
            Arc::make_mut(&mut self.defs).add_checked(&program, &self.checker, &variants);
            self.interp.set_variants(&variants);
            if let Some(before) = before {
                self.checker.forget_names(before);
            }
            self.program.sources.push(Source::new(*failed, text));
            programs.push(program);
        }
        self.interp.set_gpu_fns(self.checker.gpu_fns());
        self.interp.prepare_worker(
            &programs,
            self.checker.global_count,
            self.checker.top_slots(),
            self.checker.type_names(),
        );
        Ok(())
    }
}

/// Reads [`wire::Request`]s from stdin until it closes; for each, runs the
/// call and writes the output lines and the result as frames to stdout.
pub fn run_worker() -> ExitCode {
    stdlib::set_in_worker();
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let send = |tag: u8, payload: &[u8]| {
        let mut out = stdout.lock().unwrap_or_else(|e| e.into_inner());
        let _ = wire::write_frame(&mut *out, tag, payload);
    };
    // Something is wrong with the messages, not with the call: this process
    // can't be used any more.
    let give_up = |e: FlockError| {
        send(
            wire::F_RESULT,
            &wire::encode_result(&Err(e), Span::new(1, 1, 1)),
        );
        ExitCode::FAILURE
    };
    let fail = |msg: String| FlockError::runtime(msg, Span::new(1, 1, 1));

    let requests = read_requests();
    let pool = Arc::new(Pool::default());
    let mut worker: Option<Worker> = None;
    loop {
        let Ok(Some(input)) = requests.recv() else {
            return give_up(fail("the isolated pod couldn't read its request".into()));
        };
        let req = match wire::Request::decode(&input) {
            Ok(r) => r,
            Err(m) => return give_up(fail(format!("bad isolated pod request: {m}"))),
        };
        // Nothing of an earlier call is left in a new `Runtime`: its pods,
        // the numbers it gave them, the start of `clock()`.
        let out = wire::LineFramer::new(stdout.clone());
        let rt = Runtime::with_pool(Box::new(out), req.trace, pool.clone());
        rt.set_in_worker();
        let w = worker.get_or_insert_with(|| {
            stdlib::set_args(req.program_args.clone());
            Worker::new(req.repl)
        });
        if let Err(e) = w.add_sources(&req.sources) {
            return give_up(e);
        }
        // Isolated pods started inside this one need the program too.
        rt.set_program(w.program.clone(), w.defs.clone());
        let decoded = wire::decode_globals(&req.globals, &w.defs).and_then(|g| {
            let callee = wire::decode_value(&mut wire::Dec::new(&req.callee), &w.defs)?;
            let args = wire::decode_values(&req.args, &w.defs)?;
            Ok((g, callee, args))
        });
        // Don't keep the message in memory while the pod runs.
        let (pod_id, span) = (req.pod_id, req.span);
        drop(req);
        drop(input);
        let (globals, callee, args) = match decoded {
            Ok(d) => d,
            Err(m) => return give_up(fail(format!("bad isolated pod request: {m}"))),
        };
        send(wire::F_STARTED, &[]);
        let result = w
            .interp
            .call_as_pod(rt.clone(), pod_id, globals, callee, args, span);
        rt.flush();
        // The pod isn't finished until the pods it started are. They can
        // leave a line without its end too (`io.print`).
        let end = rt.wait_for_pods();
        let result = result.and_then(|v| end.map(|()| v));
        rt.flush();
        send_result(&send, result, span);
        // Waiting for the next call, hold on to nothing of this one.
        rt.end_workers();
        crate::gpu::device::free_unused_uploads();
    }
}

fn send_result(send: &impl Fn(u8, &[u8]), result: Result<Value, FlockError>, span: Span) {
    let message = wire::encode_result(&result, span);
    drop(result);
    send(wire::F_RESULT, &message);
}

/// Reads the messages (each after its length) on a thread of its own, also
/// while a call runs. When stdin closes, the parent has ended or doesn't
/// need this process any more: it stops at once, instead of running on with
/// nobody to read the result. `None`: a message that was cut short.
fn read_requests() -> mpsc::Receiver<Option<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            let mut len = [0u8; 8];
            if stdin.read_exact(&mut len).is_err() {
                std::process::exit(1);
            }
            let message = wire::read_message(&mut stdin, u64::from_le_bytes(len)).ok();
            let cut_short = message.is_none();
            if tx.send(message).is_err() || cut_short {
                return;
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    // Issue #96: a request with a constant that the program doesn't have was
    // a panic (index out of bounds).
    #[test]
    fn a_constant_the_worker_does_not_have_is_an_error() {
        let mut w = Worker::new(false);
        let source = "let n = 1\nfn f() -> int { return n }\n";
        w.add_sources(&[(false, source.into())]).unwrap();
        let mut globals = wire::Enc::default();
        globals.u32(1); // how many
        globals.u32(99); // the slot
        wire::encode_value(&mut globals, &Value::Int(5)).unwrap();
        let globals = wire::decode_globals(&globals.buf, &w.defs).unwrap();
        let rt = Runtime::new(Box::new(std::io::sink()), false);
        let r = w
            .interp
            .call_as_pod(rt, 1, globals, Value::Unit, Vec::new(), Span::new(1, 1, 1));
        let Err(e) = r else { panic!("an error") };
        assert_eq!(
            e.message,
            "bad isolated pod request: there is no constant 99"
        );
    }
}
