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
        self.not_in_update("start a pod", span)?;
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
        let parent = self.thread_id;
        self.rt.trace(|| {
            format!(
                "pod[{}] #{id} started by thread {parent}: `{what}` (line {})",
                kind.name(),
                crate::modules::line_text(span)
            )
        });
        self.rt.report_lost_failures();
        let done = CompleteOnDrop {
            cell: cell.clone(),
            span,
        };
        // An isolated pod gets its values as bytes, encoded here so one that
        // can't be sent (a future) is reported right away. With future
        // arguments, the arguments are encoded once they're ready.
        let run = match kind {
            PodKind::Thread => How::Thread,
            PodKind::Isolated => {
                let mut call = crate::wire::Call::new(id, span, &f).map_err(|m| rt(m, span))?;
                if !waits.contains(&true) {
                    call.set_args(&args).map_err(|m| rt(m, span))?;
                }
                How::Isolated(Box::new((call, self.rt.program())))
            }
            // A GPU pod runs the function's compiled kernels.
            PodKind::Gpu => {
                let Value::Func(c) = &f else {
                    return Err(rt("pod[gpu] needs a function", span));
                };
                How::Gpu(
                    self.gpu_fns
                        .get(&c.def.global)
                        .cloned()
                        .ok_or_else(|| rt("this function wasn't compiled for the GPU", span))?,
                )
            }
        };
        let live = self.rt.start_pod(&cell, self.thread_id == 0);
        let pod = Pod {
            interp: Interpreter {
                rt: self.rt.clone(),
                globals: self.globals.clone(),
                frames: vec![Vec::new()],
                type_names: self.type_names.clone(),
                gpu_fns: self.gpu_fns.clone(),
                variants: self.variants.clone(),
                option: self.option.clone(),
                thread_id: id,
                me: Some(cell.clone()),
                updating: None,
                // Its own, also when it runs on the stack of another pod.
                depth: 1,
                vm_on: self.vm_on,
                vm: vm::Vm::default(),
            },
            f,
            args,
            waits,
            run,
            what,
            done,
            started: Instant::now(),
            live,
            queued: false,
            asked: false,
            claims: 0,
        };
        pool::add(pod, &cell);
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
                Value::Future(c) if *wait => match wait_value(&c, &self.waiter(span)) {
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
        // Stuck: the whole program ends. In an update of a `Shared`: `await`
        // isn't allowed there, and `else` must not hide that.
        if e.kind == ErrorKind::Stuck || self.updating.is_some() {
            return Err(Ctrl::Err(e));
        }
        let id = cell.id;
        self.rt
            .trace(|| format!("pod #{id} failed ({}); using the `else` value", e.message));
        Ok(())
    }

    /// `what` isn't allowed in an update of a `Shared` (see `updating`).
    pub(super) fn not_in_update(&self, what: &str, span: Span) -> R<()> {
        let Some(update) = self.updating else {
            return Ok(());
        };
        // Not a line inside `pods.await_all`, say: that's not the user's code.
        let at = if crate::modules::in_std(span) {
            update
        } else {
            span
        };
        Err(rt(in_update_message(what), at))
    }

    /// For a wait at `span` in this pod, or in the main program.
    pub(super) fn waiter(&self, span: Span) -> Waiter<'_> {
        Waiter {
            rt: &self.rt,
            pod: self.me.as_ref(),
            span,
        }
    }

    pub(super) fn await_future(&mut self, cell: &Arc<FutureCell>, span: Span) -> R<Value> {
        self.not_in_update("`await` a pod", span)?;
        let start = Instant::now();
        // With mailboxes, a pod can get hold of its own future.
        let waiter = self.waiter(span);
        let mut _awaits = None;
        if !cell.is_done() && self.rt.pool.pods_talk() {
            _awaits = Some(Awaits::new(&waiter, cell));
            if let Some(me) = &self.me {
                if let Err(e) = check_circle(me, cell, span) {
                    cell.set_awaited(); // the error is about this pod
                    return Err(e.into());
                }
            }
        }
        // `flock bench`: once a pod[gpu] has submitted its work (which is
        // timed there), waiting for the GPU and reading back is GPU time.
        let r = match self.rt.bench() {
            Some(b) if cell.kind == PodKind::Gpu => {
                let _ = wait_ready(cell, &waiter);
                let gpu_wait = Instant::now();
                let r = wait_value(cell, &waiter);
                b.record(&cell.what, 0, gpu_wait.elapsed());
                r
            }
            _ => wait_value(cell, &waiter),
        };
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

/// The error for something that an update of a `Shared` can't do.
pub(crate) fn in_update_message(what: &str) -> String {
    format!("an update of a `Shared` can't {what}: other pods wait until the update ends. Do this before or after it")
}

/// Everything a pod needs to run, until it does.
pub struct Pod {
    interp: Interpreter,
    f: Value,
    args: Vec<Value>,
    /// See [`Interpreter::spawn`].
    waits: Vec<bool>,
    run: How,
    what: String,
    done: CompleteOnDrop,
    started: Instant,
    live: LivePod,
    /// Has the pool got it? Not before its arguments are ready.
    pub(super) queued: bool,
    /// Has it asked an argument to tell when it's done?
    pub(super) asked: bool,
    /// How many `await`s run its arguments now, and then the pod itself.
    pub(super) claims: u32,
}

/// Where a pod runs, with what it takes there.
enum How {
    Thread,
    Isolated(Box<(crate::wire::Call, SentProgram)>),
    Gpu(Arc<crate::gpu::GpuFn>),
}

impl Pod {
    pub(super) fn pool(&self) -> &Pool {
        &self.interp.rt.pool
    }

    /// The futures it waits for before it runs.
    pub(super) fn waits_for(&self) -> impl Iterator<Item = &Arc<FutureCell>> {
        self.args
            .iter()
            .zip(&self.waits)
            .filter_map(|(v, wait)| match v {
                Value::Future(cell) if *wait => Some(cell),
                _ => None,
            })
    }

    /// What it has to wait for next: `None` if it can run. That's also so
    /// once an argument has failed, if those before it are done: the pod
    /// fails with that error, without waiting for the rest.
    pub(super) fn next_wait(&self) -> Option<&Arc<FutureCell>> {
        for cell in self.waits_for() {
            if !cell.is_done() {
                return Some(cell);
            }
            if cell.has_failed() {
                // This pod will pass the error on. Said now, before the
                // failed pod is listed as one that nobody awaited: a long
                // chain would keep all its errors.
                cell.set_awaited();
                return None;
            }
        }
        None
    }

    /// It can't run: whoever awaits it gets this error.
    pub(super) fn fail(self, message: String) {
        let e = FlockError::runtime(message, self.done.span);
        self.finish(Err(e));
    }

    /// Runs the pod on this thread and completes its future.
    pub(super) fn run(mut self) {
        // `flock bench` times the pod from when its arguments are ready.
        let mut running_since = Instant::now();
        let r = catch_unwind(AssertUnwindSafe(|| self.call(&mut running_since)));
        let r = r.unwrap_or_else(|_| {
            Err(FlockError::runtime(
                "internal error: the pod crashed",
                self.done.span,
            ))
        });
        if let Some(b) = self.interp.rt.bench() {
            b.record(&self.what, 1, running_since.elapsed());
        }
        self.finish(r);
    }

    fn finish(self, r: Result<Value, FlockError>) {
        let Pod {
            interp,
            f,
            args,
            run,
            done,
            started,
            live,
            ..
        } = self;
        // Whoever awaits the pod can count on its memory being free.
        drop((interp, f, args, run));
        let rt = &live.rt;
        rt.trace(|| {
            let how = if r.is_ok() { "finished" } else { "failed" };
            format!(
                "pod #{} {how} after {:.1} ms",
                done.cell.id,
                started.elapsed().as_secs_f64() * 1000.0
            )
        });
        let failed = matches!(&r, Err(e) if e.kind != ErrorKind::Stuck);
        done.cell.complete_if_empty(r);
        let cell = done.cell.clone();
        drop(done);
        if failed && !cell.was_awaited() {
            rt.failed().push(cell);
        }
        // Only now: the program can end once no pod is live.
        drop(live);
    }

    fn call(&mut self, running_since: &mut Instant) -> Result<Value, FlockError> {
        let span = self.done.span;
        // Its future arguments are ready; a pod[gpu] result stays on the GPU
        // when it goes to another pod[gpu].
        let to_gpu = matches!(self.run, How::Gpu(_));
        let mut args = Vec::with_capacity(self.args.len());
        for (v, wait) in std::mem::take(&mut self.args).into_iter().zip(&self.waits) {
            args.push(match (v, wait) {
                (Value::Future(cell), true) => {
                    let waiter = Waiter {
                        rt: &self.interp.rt,
                        pod: Some(&self.done.cell),
                        span,
                    };
                    wait_argument(&cell, to_gpu, &waiter)?
                }
                (v, _) => crate::gpu::device::GpuArg::Value(v),
            });
        }
        *running_since = Instant::now();
        let rt = self.interp.rt.clone();
        let error = |m| FlockError::runtime(m, span);
        match std::mem::replace(&mut self.run, How::Thread) {
            How::Thread => {
                let args = args.into_iter().map(cpu_value).collect();
                let f = std::mem::replace(&mut self.f, Value::Unit);
                match self.interp.call_value(f, args, span) {
                    Ok(v) => Ok(v),
                    Err(c) => Err(self.interp.top_level(c)),
                }
            }
            How::Isolated(isolated) => {
                let (mut call, program) = *isolated;
                if self.waits.contains(&true) {
                    let args: Vec<Value> = args.into_iter().map(cpu_value).collect();
                    call.set_args(&args).map_err(error)?;
                }
                pool::blocking(|| rt.workers.run(&rt, &program, &self.interp.globals, call))
            }
            How::Gpu(gf) => {
                let (r, moved) = crate::gpu::device::run(&gf, &args).map_err(error)?;
                rt.trace(|| {
                    format!(
                        "pod #{} submitted to the GPU: {} array(s) uploaded, {} already on the GPU, {} result(s) of earlier pod[gpu]s used on the GPU",
                        self.done.cell.id, moved.uploaded, moved.reused, moved.chained
                    )
                });
                self.done.cell.complete_on_gpu(Arc::new(r));
                Ok(Value::Unit) // ignored: the cell has its result
            }
        }
    }
}

/// Waits for a pod, running it here if nobody has started it. A pod[gpu]'s
/// result stays on the GPU.
fn wait_ready(cell: &Arc<FutureCell>, waiter: &Waiter) -> crate::value::Ready {
    if !cell.is_done() {
        pool::run_here(cell);
    }
    if !cell.is_done() {
        // Said before the pod is done: it looks when it fails.
        cell.set_awaited();
        if let Err(e) = waiter.wait_for(cell) {
            return crate::value::Ready::Value(Err(e));
        }
    }
    match cell.value_now() {
        Some(r) => crate::value::Ready::Value(r),
        // On the GPU, or being read back from it.
        None => pool::blocking(|| cell.wait_ready()),
    }
}

/// The same, for the value: a pod[gpu]'s result is read back.
fn wait_value(cell: &Arc<FutureCell>, waiter: &Waiter) -> Result<Value, FlockError> {
    match wait_ready(cell, waiter) {
        crate::value::Ready::Value(r) => r,
        crate::value::Ready::Gpu(_) => pool::blocking(|| cell.wait()),
    }
}

/// A pod's future argument, once ready. For a pod[gpu], an earlier
/// pod[gpu]'s result stays on the GPU; otherwise it's read back.
pub(super) fn wait_argument(
    cell: &Arc<FutureCell>,
    to_gpu: bool,
    waiter: &Waiter,
) -> Result<crate::gpu::device::GpuArg, FlockError> {
    use crate::gpu::device::GpuArg;
    let r = match wait_ready(cell, waiter) {
        crate::value::Ready::Gpu(g) if to_gpu => return Ok(GpuArg::Gpu(g)),
        crate::value::Ready::Gpu(_) => wait_value(cell, waiter),
        crate::value::Ready::Value(r) => r,
    };
    r.map(GpuArg::Value).map_err(|mut e| {
        e.notes.push(format!(
            "this happened inside `pod[{}]` #{} (`{}`, line {}), whose result this pod (line {}) was waiting for",
            cell.kind.name(),
            cell.id,
            cell.what,
            crate::modules::line_text(cell.span),
            crate::modules::line_text(waiter.span)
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
