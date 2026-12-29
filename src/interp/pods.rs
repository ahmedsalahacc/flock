//! Starting pods and waiting for them, for every kind of pod.

use super::*;

impl Interpreter {
    /// Start `f(args)` as a pod and return its future. `waits[i]`: argument
    /// `i` is a future whose value the function takes; the pod waits for it
    /// (the caller doesn't).
    pub(super) fn spawn(
        &mut self,
        kind: PodKind,
        f: Value,
        args: Vec<Value>,
        waits: Vec<bool>,
        span: Span,
    ) -> R<Value> {
        let id = self.rt.next_pod.fetch_add(1, Ordering::Relaxed);
        let what = match &f {
            Value::Func(c) => c.def.name.clone().unwrap_or_else(|| "a lambda".to_string()),
            Value::Builtin(b) => b.to_string(),
            _ => "?".to_string(),
        };
        // `flock bench`: run this call the bench's way when the function can.
        let mut kind = kind;
        if let Some(b) = self.rt.bench() {
            match b.mode {
                BenchMode::AsWritten => {}
                BenchMode::Inline => {
                    let cell = Arc::new(FutureCell::new(id, kind, span, what));
                    return self.run_inline(cell, f, args, &waits, span);
                }
                BenchMode::Pod(PodKind::Gpu) => match &f {
                    // Only named functions: a lambda's `global` is 0, the
                    // first named function's slot.
                    Value::Func(c)
                        if c.def.name.is_some() && self.gpu_fns.contains_key(&c.def.global) =>
                    {
                        kind = PodKind::Gpu
                    }
                    _ => b.fallback(
                        &what,
                        b.gpu_reasons.get(&what).cloned().unwrap_or_else(|| {
                            "it isn't a named function that can run on the GPU".into()
                        }),
                    ),
                },
                BenchMode::Pod(PodKind::Isolated) => {
                    // Future arguments are sent once they're ready.
                    let now: Vec<Value> = args
                        .iter()
                        .zip(&waits)
                        .filter(|(_, w)| !**w)
                        .map(|(v, _)| v.clone())
                        .collect();
                    let sendable = crate::wire::encode_values(&now)
                        .and_then(|_| crate::wire::encode_values(std::slice::from_ref(&f)));
                    match sendable {
                        Ok(_) => kind = PodKind::Isolated,
                        Err(e) => b.fallback(&what, e.message("the call's values are")),
                    }
                }
                BenchMode::Pod(k) => kind = k,
            }
        }
        let cell = Arc::new(FutureCell::new(id, kind, span, what.clone()));
        let mut worker = Interpreter {
            rt: self.rt.clone(),
            globals: self.globals.clone(),
            frames: vec![Vec::new()],
            type_names: self.type_names.clone(),
            gpu_fns: self.gpu_fns.clone(),
            variants: self.variants.clone(),
            option: self.option.clone(),
            thread_id: id,
            depth: 1,
            vm_on: self.vm_on,
            vm: vm::Vm::default(),
        };
        let parent = self.thread_id;
        self.rt.trace(|| {
            format!(
                "pod[{}] #{id} started by thread {parent}: `{what}` (line {})",
                kind.name(),
                crate::modules::line_text(span)
            )
        });
        // Free the threads of pods that have already finished.
        self.rt.reap();
        let guard = CompleteOnDrop {
            cell: cell.clone(),
            span,
        };
        // An isolated pod gets everything it needs as bytes, encoded here so
        // a value that can't be sent (a future) is reported right away. With
        // future arguments, the arguments are encoded once they're ready, and
        // the globals too: which ones it needs depends on the arguments.
        let request = if kind == PodKind::Isolated {
            let (repl, sources) = self.rt.program();
            let mut req = crate::wire::Request {
                pod_id: id,
                trace: self.rt.trace,
                repl,
                sources,
                globals: Default::default(),
                callee: Default::default(),
                args: Default::default(),
                span,
                program_args: crate::interp::stdlib::program_args(),
                reached: Default::default(),
            };
            req.set_callee(&f).map_err(|m| rt(m, span))?;
            if !waits.contains(&true) {
                req.set_args(&args, &self.globals)
                    .map_err(|m| rt(m, span))?;
            }
            Some(req)
        } else {
            None
        };
        // A GPU pod runs the function's compiled kernels.
        let gpu_fn = if kind == PodKind::Gpu {
            let Value::Func(c) = &f else {
                return Err(rt("pod[gpu] needs a function", span));
            };
            Some(
                self.gpu_fns
                    .get(&c.def.global)
                    .cloned()
                    .ok_or_else(|| rt("this function wasn't compiled for the GPU", span))?,
            )
        } else {
            None
        };
        let what_for_bench = what.clone();
        let live = self.rt.start_pod(self.thread_id == 0);
        let handle = std::thread::Builder::new()
            .name(format!("flock-pod-{id}"))
            .stack_size(POD_STACK_SIZE)
            .spawn(move || {
                let _live = live;
                let start = Instant::now();
                // `flock bench` times the pod from when its arguments are ready.
                let mut running_since = start;
                let r = catch_unwind(AssertUnwindSafe(|| {
                    // Wait for future arguments; a pod[gpu] result stays on
                    // the GPU when it goes to another pod[gpu].
                    let mut ready = Vec::with_capacity(args.len());
                    for (v, wait) in args.into_iter().zip(&waits) {
                        ready.push(match (v, wait) {
                            (Value::Future(cell), true) => {
                                let arg = wait_argument(&cell, gpu_fn.is_some(), span);
                                // Like `await`: stop tracking it, so its result
                                // is freed once nothing else uses it.
                                worker.rt.forget(cell.id);
                                match arg {
                                    Ok(a) => a,
                                    Err(e) => return Err(e),
                                }
                            }
                            (v, _) => crate::gpu::device::GpuArg::Value(v),
                        });
                    }
                    running_since = Instant::now();
                    match (request, &gpu_fn) {
                        (Some(mut req), _) => {
                            if waits.contains(&true) {
                                let values: Vec<Value> = ready.into_iter().map(cpu_value).collect();
                                req.set_args(&values, &worker.globals)
                                    .map_err(|m| FlockError::runtime(m, span))?;
                            }
                            run_isolated(&worker.rt, req, id)
                        }
                        (None, Some(gf)) => {
                            let (r, moved) = crate::gpu::device::run(gf, &ready)
                                .map_err(|m| FlockError::runtime(m, span))?;
                            worker.rt.trace(|| {
                                format!(
                                    "pod #{id} submitted to the GPU: {} array(s) uploaded, {} already on the GPU, {} result(s) of earlier pod[gpu]s used on the GPU",
                                    moved.uploaded, moved.reused, moved.chained
                                )
                            });
                            guard.cell.complete_on_gpu(Arc::new(r));
                            Ok(Value::Unit) // ignored: the cell has its result
                        }
                        (None, None) => {
                            let values = ready.into_iter().map(cpu_value).collect();
                            match worker.call_value(f, values, span) {
                                Ok(v) => Ok(v),
                                Err(c) => Err(worker.top_level(c)),
                            }
                        }
                    }
                }));
                let r = r.unwrap_or_else(|_| {
                    Err(FlockError::runtime("internal error: the pod crashed", span))
                });
                if let Some(b) = worker.rt.bench() {
                    b.record(&what_for_bench, 1, running_since.elapsed());
                }
                worker.rt.trace(|| {
                    let how = if r.is_ok() { "finished" } else { "failed" };
                    format!(
                        "pod #{id} {how} after {:.1} ms",
                        start.elapsed().as_secs_f64() * 1000.0
                    )
                });
                guard.cell.complete_if_empty(r);
            })
            .map_err(|e| rt(format!("could not start a thread for the pod: {e}"), span))?;
        self.rt.pods().push(PodEntry {
            cell: cell.clone(),
            handle: Some(handle),
        });
        Ok(Value::Future(cell))
    }

    /// `flock bench` inline mode: run a pod call as a plain call, now.
    pub(super) fn run_inline(
        &mut self,
        cell: Arc<FutureCell>,
        f: Value,
        args: Vec<Value>,
        waits: &[bool],
        span: Span,
    ) -> R<Value> {
        let start = Instant::now();
        let mut values = Vec::with_capacity(args.len());
        let mut failed = None;
        for (v, wait) in args.into_iter().zip(waits) {
            match v {
                Value::Future(c) if *wait => match c.wait() {
                    Ok(v) => values.push(v),
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                },
                v => values.push(v),
            }
        }
        let r = match failed {
            Some(e) => Err(e),
            None => match self.call_value(f, values, span) {
                Ok(v) => Ok(v),
                Err(Ctrl::Err(e)) => Err(*e),
                Err(c) => Err(self.top_level(c)),
            },
        };
        if let Some(b) = self.rt.bench() {
            b.record(&cell.what, 1, start.elapsed());
        }
        cell.complete_if_empty(r);
        Ok(Value::Future(cell))
    }

    /// `await f else v`, where the pod failed or crashed with `e`: `v` is
    /// used instead.
    pub(super) fn using_fallback(&self, cell: &FutureCell, e: Ctrl) -> R<()> {
        let Ctrl::Err(e) = e else { return Err(e) };
        let id = cell.id;
        self.rt
            .trace(|| format!("pod #{id} failed ({}); using the `else` value", e.message));
        Ok(())
    }

    pub(super) fn await_future(&mut self, cell: &FutureCell, span: Span) -> R<Value> {
        let start = Instant::now();
        // `flock bench`: once a pod[gpu] has submitted its work (its own
        // thread times that), waiting for the GPU and reading back is GPU time.
        let r = match self.rt.bench() {
            Some(b) if cell.kind == PodKind::Gpu => {
                let _ = cell.wait_ready();
                let gpu_wait = Instant::now();
                let r = cell.wait();
                b.record(&cell.what, 0, gpu_wait.elapsed());
                r
            }
            _ => cell.wait(),
        };
        self.rt.forget(cell.id);
        let me = self.thread_id;
        self.rt.trace(|| {
            format!(
                "thread {me} awaited pod #{} (line {}): waited {:.1} ms",
                cell.id,
                crate::modules::line_text(span),
                start.elapsed().as_secs_f64() * 1000.0
            )
        });
        r.map_err(|mut e| {
            e.notes.push(format!(
                "this happened inside `pod[{}]` #{} (`{}`), started at line {} and awaited at line {}",
                cell.kind.name(),
                cell.id,
                cell.what,
                crate::modules::line_text(cell.span),
                crate::modules::line_text(span)
            ));
            Ctrl::Err(Box::new(e))
        })
    }
}

/// A pod's future argument, once ready. For a pod[gpu], an earlier
/// pod[gpu]'s result stays on the GPU; otherwise it's read back.
pub(super) fn wait_argument(
    cell: &FutureCell,
    to_gpu: bool,
    span: Span,
) -> Result<crate::gpu::device::GpuArg, FlockError> {
    use crate::gpu::device::GpuArg;
    let r = match cell.wait_ready() {
        crate::value::Ready::Gpu(g) if to_gpu => return Ok(GpuArg::Gpu(g)),
        crate::value::Ready::Gpu(_) => cell.wait(),
        crate::value::Ready::Value(r) => r,
    };
    r.map(GpuArg::Value).map_err(|mut e| {
        e.notes.push(format!(
            "this happened inside `pod[{}]` #{} (`{}`, line {}), whose result this pod (line {}) was waiting for",
            cell.kind.name(),
            cell.id,
            cell.what,
            crate::modules::line_text(cell.span),
            crate::modules::line_text(span)
        ));
        e
    })
}

/// An argument as a CPU value (thread and isolated pods never get GPU ones).
pub(super) fn cpu_value(a: crate::gpu::device::GpuArg) -> Value {
    match a {
        crate::gpu::device::GpuArg::Value(v) => v,
        crate::gpu::device::GpuArg::Gpu(_) => unreachable!("waited for on the CPU"),
    }
}

/// Makes sure a pod's future is always completed, even if the pod's thread
/// panics somewhere unexpected, so `await` can never hang.
pub(super) struct CompleteOnDrop {
    pub(super) cell: Arc<FutureCell>,
    pub(super) span: Span,
}

impl Drop for CompleteOnDrop {
    fn drop(&mut self) {
        self.cell.complete_if_empty(Err(FlockError::runtime(
            "internal error: the pod crashed",
            self.span,
        )));
    }
}

/// What `await` waits for.
pub(super) fn future(v: Value, span: Span) -> R<Arc<FutureCell>> {
    match v {
        Value::Future(cell) => Ok(cell),
        other => Err(rt(
            format!("`await` needs a future, found a {}", other.type_name()),
            span,
        )),
    }
}

/// Run an isolated pod: start `flock __worker`, send it the request, pass
/// its output lines through, and return its result. If the process ends
/// without a result (it crashed, called `exit`, or was killed), that's an
/// error for whoever awaits the pod, not a crash of this program.
pub(super) fn run_isolated(
    rt: &Runtime,
    req: crate::wire::Request,
    id: u64,
) -> Result<Value, FlockError> {
    use crate::wire::{decode_result, read_frame, F_OUTPUT, F_PARTIAL, F_RESULT};
    use std::process::{Command, Stdio};
    let span = req.span;
    let fail = |msg: String| FlockError::runtime(msg, span);

    let exe = std::env::current_exe().map_err(|e| {
        fail(format!(
            "can't find the flock program to start an isolated pod: {e}"
        ))
    })?;
    let mut child = Command::new(exe)
        .arg("__worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| {
            fail(format!(
                "could not start a process for the isolated pod: {e}"
            ))
        })?;
    rt.trace(|| {
        format!(
            "pod #{id} runs in process {}; it is sent {} bytes of values",
            child.id(),
            req.values_size()
        )
    });

    // The request is length-prefixed. The pipe then stays open while the pod
    // runs: if this process dies, the OS closes it, and the worker stops.
    let mut stdin = child.stdin.take().expect("piped");
    let written = req.write_to(&mut stdin);
    drop(req); // not kept in memory while the pod runs
    if let Err(e) = &written {
        // Too big to send. (Any other failure: the process has ended.)
        if e.kind() == std::io::ErrorKind::InvalidInput {
            drop(stdin);
            drop(child.stdout.take());
            let _ = child.wait();
            return Err(fail(e.to_string()));
        }
    }
    let mut stdout = child.stdout.take().expect("piped");

    let mut result = None;
    if written.is_ok() {
        while let Ok(Some((tag, payload))) = read_frame(&mut stdout) {
            match tag {
                F_OUTPUT => {
                    let _ = rt.show_line(&String::from_utf8_lossy(&payload));
                }
                F_PARTIAL => {
                    let _ = rt.write_text(&String::from_utf8_lossy(&payload));
                }
                F_RESULT => {
                    result = Some(decode_result(&payload, &rt.defs()).map_err(|m| {
                        fail(format!("couldn't read the isolated pod's result: {m}"))
                    })?);
                    break;
                }
                _ => break,
            }
        }
    }
    drop(stdin); // tells the worker we're done with it
    let status = child.wait();
    match result {
        Some(r) => r,
        None => {
            let how = match status {
                Ok(s) => match s.code() {
                    Some(c) => format!("it exited with code {c}"),
                    None => "it was stopped by the operating system".to_string(),
                },
                Err(e) => format!("its status is unknown ({e})"),
            };
            Err(fail(format!(
                "the isolated pod's process ended without a result: {how}"
            )))
        }
    }
}
