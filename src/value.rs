//! Runtime values.
//!
//! Values behave as if copied: arrays and strings are shared behind `Arc`
//! and copied only when someone mutates them (copy-on-write). This is the
//! same rule pods will use: a pod always gets a snapshot.

use crate::array::{Array, View};
use crate::gpu::device::Resident;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::ast::{FnDef, PodKind, StructLayout};
use crate::error::{FlockError, Span};
use crate::interp::pool::Task;
use crate::mailbox::Mailbox;
use crate::shared::Shared;

/// A string value: shared text, plus whether it's all ASCII, so `len(s)`
/// and `s[i]` are O(1) for ASCII text instead of walking the characters.
#[derive(Clone)]
pub struct FStr {
    text: Arc<str>,
    ascii: bool,
}

impl FStr {
    pub fn new(text: Arc<str>) -> FStr {
        let ascii = text.is_ascii();
        FStr { text, ascii }
    }

    /// The number of characters.
    pub fn char_len(&self) -> usize {
        if self.ascii {
            self.text.len()
        } else {
            self.text.chars().count()
        }
    }

    /// Character `i`, if there is one.
    pub fn char_at(&self, i: usize) -> Option<char> {
        if self.ascii {
            self.text.as_bytes().get(i).map(|b| *b as char)
        } else {
            self.text.chars().nth(i)
        }
    }

    pub fn is_ascii(&self) -> bool {
        self.ascii
    }
}

impl PartialEq for FStr {
    fn eq(&self, other: &FStr) -> bool {
        self.text == other.text
    }
}

impl PartialOrd for FStr {
    fn partial_cmp(&self, other: &FStr) -> Option<std::cmp::Ordering> {
        self.text.partial_cmp(&other.text)
    }
}

impl std::ops::Deref for FStr {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

impl std::fmt::Display for FStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::fmt::Debug for FStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", &*self.text)
    }
}

#[derive(Clone)]
pub enum Value {
    Int(i64),
    Float(f64),
    F32(f32),
    Bool(bool),
    Str(FStr),
    Array(Array),
    /// `(1, "one")`.
    Tuple(Arc<Vec<Value>>),
    /// `{"a": 1}`: keys in sorted order.
    Map(imbl::OrdMap<Key, Value>),
    /// `set([1, 2])`: values in sorted order.
    Set(imbl::OrdSet<Key>),
    /// `start..end`, end excluded. Lazy, so `0..1_000_000_000` costs nothing.
    Range(i64, i64),
    Struct(Arc<StructValue>),
    /// A value of an enum: `Circle(1.0)`, `None`, `Rect { width: 4.0, ... }`.
    Enum(Arc<EnumValue>),
    Func(Arc<Closure>),
    /// The result of a `pod[...]` call, filled in when the pod finishes.
    Future(Arc<FutureCell>),
    /// A copy is the same mailbox.
    Mailbox(Arc<Mailbox>),
    /// The same: a copy is the same `Shared`.
    Shared(Arc<Shared>),
    Builtin(crate::builtins::Builtin),
    /// The result of something that produces no value, like `show(...)`.
    Unit,
    /// A top-level constant whose `let` hasn't run yet.
    Uninit,
    /// Inside an isolated pod: a top-level constant that couldn't be sent
    /// (it holds a future, a mailbox or a `Shared`).
    Unsent,
    /// Inside an isolated pod: a top-level constant that wasn't sent,
    /// because nothing the pod runs uses it (see `reach.rs`).
    NotUsed,
}

/// A function value: a named `fn` or a lambda plus the values it captured.
pub struct Closure {
    pub def: Arc<FnDef>,
    /// Snapshot of the variables a lambda uses from where it was created,
    /// as (slot in the lambda's frame, value). Empty for top-level `fn`s.
    pub captured: Vec<(u32, Value)>,
}

/// Where a pod's result will appear. Shared between the pod's thread
/// (which fills it in once) and everyone holding the future.
pub struct FutureCell {
    pub id: u64,
    pub kind: PodKind,
    /// The `pod[...]` expression, for error notes and tracing.
    pub span: Span,
    /// The name of the function the pod runs (or "a lambda").
    pub what: String,
    result: Mutex<Option<Result<Value, FlockError>>>,
    /// A `pod[gpu]` that has submitted its work: the result is on the GPU,
    /// read back the first time someone needs it on the CPU.
    on_gpu: Mutex<Option<Arc<Resident>>>,
    ready: Condvar,
    awaited: AtomicBool,
    /// Has the pod used a mailbox or a `Shared`? See `Runtime::start_pod`.
    talked: AtomicBool,
    /// The pod, until it runs; then this stays, but is empty. (Freeing it when
    /// the pod is done, on another thread than the one that made it, costs
    /// 2 µs for each pod.)
    task: Mutex<Option<Arc<Task>>>,
    /// The pod this one awaits now, in a program with mailboxes.
    awaits: Mutex<Option<Arc<FutureCell>>>,
    /// Who wants to know when the pod is done.
    waiters: Mutex<Vec<Waiter>>,
}

/// Told once when a pod is done.
enum Waiter {
    /// An `await_any`.
    Thread(Arc<Signal>),
    /// A pod that has the future as an argument.
    Pod(Arc<Task>),
}

/// Wakes one thread, once.
#[derive(Default)]
pub struct Signal {
    given: Mutex<bool>,
    changed: Condvar,
}

impl Signal {
    pub fn give(&self) {
        *self.given.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.changed.notify_one();
    }

    fn sleep_until_given(&self) {
        let given = self.given.lock().unwrap_or_else(|e| e.into_inner());
        drop(self.changed.wait_while(given, |given| !*given));
    }
}

/// What a future holds once its pod is done.
pub enum Ready {
    /// A value on the CPU (or the pod's error).
    Value(Result<Value, FlockError>),
    /// A `pod[gpu]` result that's still on the GPU.
    Gpu(Arc<Resident>),
}

impl FutureCell {
    pub fn new(id: u64, kind: PodKind, span: Span, what: String) -> FutureCell {
        FutureCell {
            id,
            kind,
            span,
            what,
            result: Mutex::new(None),
            on_gpu: Mutex::new(None),
            ready: Condvar::new(),
            awaited: AtomicBool::new(false),
            talked: AtomicBool::new(false),
            task: Mutex::new(None),
            awaits: Mutex::default(),
            waiters: Mutex::default(),
        }
    }

    pub fn has_talked(&self) -> bool {
        self.talked.load(Ordering::Relaxed)
    }

    pub fn set_talked(&self) {
        self.talked.store(true, Ordering::Relaxed);
    }

    /// The pod exists now.
    pub fn set_task(&self, task: Arc<Task>) {
        *self.task.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
    }

    pub fn task(&self) -> Option<Arc<Task>> {
        self.task.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Tells `task`, which has this future as an argument, when it's done.
    /// False if it's done already.
    pub fn tell_pod(&self, task: &Arc<Task>) -> bool {
        self.add_waiter(|| Waiter::Pod(task.clone()))
    }

    /// How many are waiting to be told.
    #[cfg(test)]
    pub fn waiters(&self) -> usize {
        self.waiters.lock().unwrap().len()
    }

    /// Someone passes on what this pod returns, or its error.
    pub fn set_awaited(&self) {
        self.awaited.store(true, Ordering::Relaxed);
    }

    /// False if the pod is done already. No signal gets lost: the result is
    /// stored before `done` looks at the waiters.
    fn add_waiter(&self, waiter: impl FnOnce() -> Waiter) -> bool {
        let mut waiters = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_done() {
            return false;
        }
        waiters.push(waiter());
        true
    }

    /// The result is there: tells everyone who waits for it.
    fn done(&self) {
        self.ready.notify_all();
        let waiters = std::mem::take(&mut *self.waiters.lock().unwrap_or_else(|e| e.into_inner()));
        for waiter in waiters {
            match waiter {
                Waiter::Thread(signal) => signal.give(),
                // Only queues it, so a long chain of pods doesn't nest.
                Waiter::Pod(task) => crate::interp::pool::argument_done(&task),
            }
        }
    }

    /// Waits until one of `cells` is done, or someone gives `signal`.
    pub fn sleep_until_any(cells: &[Arc<FutureCell>], signal: &Arc<Signal>) {
        let all_wait = cells
            .iter()
            .all(|c| c.add_waiter(|| Waiter::Thread(signal.clone())));
        if all_wait {
            signal.sleep_until_given();
        }
        // The others may take long, and be waited for many times.
        for c in cells {
            c.waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|w| !matches!(w, Waiter::Thread(s) if Arc::ptr_eq(s, signal)));
        }
    }

    /// Waits until the pod is done, or `stop` after a [`FutureCell::wake_all`].
    pub fn sleep_until_done(&self, stop: impl Fn() -> bool) {
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        while slot.is_none() && !self.is_on_gpu() && !stop() {
            slot = self.ready.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn wake_all(&self) {
        // With the lock, nobody is between looking and falling asleep.
        let _slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        self.ready.notify_all();
    }

    fn is_on_gpu(&self) -> bool {
        self.on_gpu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn set_awaits(&self, other: Option<Arc<FutureCell>>) {
        *self.awaits.lock().unwrap_or_else(|e| e.into_inner()) = other;
    }

    /// The pod this one waits for: with an `await`, or to start.
    pub fn waits_for(&self) -> Option<Arc<FutureCell>> {
        let awaits = self.awaits.lock().unwrap_or_else(|e| e.into_inner());
        if awaits.is_some() {
            return awaits.clone();
        }
        drop(awaits);
        self.task()?.waits_for()
    }

    /// Called by the pod when it finishes. Only the first result counts.
    pub fn complete_if_empty(&self, r: Result<Value, FlockError>) {
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        let on_gpu = self
            .on_gpu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if slot.is_none() && !on_gpu {
            *slot = Some(r);
        }
        drop(slot);
        self.done();
    }

    /// Called by a `pod[gpu]` once its work is submitted.
    pub fn complete_on_gpu(&self, r: Arc<Resident>) {
        let slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *self.on_gpu.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        }
        drop(slot);
        self.done();
    }

    /// Has the pod finished (its result, or its GPU work, is in)?
    pub fn is_done(&self) -> bool {
        // In this order: while the result is read back from the GPU,
        // `result` stays locked.
        self.on_gpu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
            || self
                .result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
    }

    /// For an `await` that doesn't have to wait: the result, if it's there.
    pub fn value_now(&self) -> Option<Result<Value, FlockError>> {
        let r = self.result.try_lock().ok()?.clone();
        if r.is_some() {
            self.awaited.store(true, Ordering::Relaxed);
        }
        r
    }

    /// Waits up to `limit` for the pod to finish; true if it has.
    pub fn wait_done_for(&self, limit: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + limit;
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if slot.is_some()
                || self
                    .on_gpu
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
            {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            slot = self
                .ready
                .wait_timeout(slot, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Block until the pod is done; a `pod[gpu]` result stays on the GPU.
    pub fn wait_ready(&self) -> Ready {
        self.awaited.store(true, Ordering::Relaxed);
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(r) = &*slot {
                return Ready::Value(r.clone());
            }
            if let Some(g) = &*self.on_gpu.lock().unwrap_or_else(|e| e.into_inner()) {
                return Ready::Gpu(g.clone());
            }
            slot = self.ready.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Block until the pod has finished, then return (a copy of) its result,
    /// reading a `pod[gpu]` result back from the GPU the first time.
    pub fn wait(&self) -> Result<Value, FlockError> {
        self.awaited.store(true, Ordering::Relaxed);
        let mut slot = self.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(r) = &*slot {
                return r.clone();
            }
            let gpu = self
                .on_gpu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(g) = gpu {
                // Holding `slot`, so it's read back once even with many waiters.
                let r = g.download().map_err(|m| FlockError::runtime(m, self.span));
                *slot = Some(r.clone());
                return r;
            }
            slot = self.ready.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn was_awaited(&self) -> bool {
        self.awaited.load(Ordering::Relaxed)
    }

    /// Did the pod fail? Doesn't wait, also not for a result that is being
    /// read back from the GPU.
    pub fn has_failed(&self) -> bool {
        // Not both locks at once: see `complete_if_empty`.
        let on_gpu = self.on_gpu.lock().is_ok_and(|g| g.is_some());
        !on_gpu && self.error().is_some()
    }

    /// The error, if the pod finished with one.
    pub fn error(&self) -> Option<FlockError> {
        match &*self.result.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(Err(e)) => Some(e.clone()),
            _ => None,
        }
    }
}

/// An enum value: which variant, and the data it holds (in declaration order).
#[derive(Clone)]
pub struct EnumValue {
    pub layout: Arc<crate::ast::VariantLayout>,
    pub fields: Vec<Value>,
}

/// A struct value. Fields are stored in declaration order.
#[derive(Clone)]
pub struct StructValue {
    pub layout: Arc<StructLayout>,
    pub fields: Vec<Value>,
}

/// A map key or set element: an int, string, bool, or a tuple of those
/// (the checker allows nothing else). Ordered so maps and sets iterate the
/// same way on every run and in every pod.
#[derive(Clone)]
pub struct Key(pub Value);

impl Key {
    /// Where each kind of key sorts: ints, then strings, then bools, then
    /// tuples.
    fn rank(&self) -> u8 {
        match &self.0 {
            Value::Int(_) => 0,
            Value::Str(_) => 1,
            Value::Bool(_) => 2,
            Value::Tuple(_) => 3,
            _ => 4,
        }
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (&self.0, &other.0) {
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::Str(a), Value::Str(b)) => a.text.cmp(&b.text),
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            (Value::Tuple(a), Value::Tuple(b)) => {
                for (x, y) in a.iter().zip(b.iter()) {
                    match Key(x.clone()).cmp(&Key(y.clone())) {
                        Ordering::Equal => {}
                        o => return o,
                    }
                }
                a.len().cmp(&b.len())
            }
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for Key {}

// Recursive values (`enum List { Nil, Cons(int, List) }`) can be millions of
// links deep. Rust's default drop would free them recursively and run out of
// native stack, so enum and struct values free their children in a loop.
impl Drop for EnumValue {
    fn drop(&mut self) {
        drop_fields(&mut self.fields);
    }
}

impl Drop for StructValue {
    fn drop(&mut self) {
        drop_fields(&mut self.fields);
    }
}

/// Frees `fields` without recursion: a child enum, struct or array that
/// nothing else holds has its own fields moved onto a work list before it is
/// freed, so every value is freed at the same stack depth. Maps are freed
/// by `drop_map`, which limits how deep their freeing can nest.
pub(crate) fn drop_fields(fields: &mut Vec<Value>) {
    if !fields.iter().any(holds_values) {
        return;
    }
    let mut work = std::mem::take(fields);
    while let Some(v) = work.pop() {
        match v {
            Value::Enum(e) => {
                if let Some(mut e) = Arc::into_inner(e) {
                    work.append(&mut e.fields);
                }
            }
            Value::Struct(s) => {
                if let Some(mut s) = Arc::into_inner(s) {
                    work.append(&mut s.fields);
                }
            }
            Value::Array(a) => {
                if let Some(mut items) = a.into_nested() {
                    work.append(&mut items);
                }
            }
            Value::Tuple(a) => {
                if let Some(mut items) = Arc::into_inner(a) {
                    work.append(&mut items);
                }
            }
            Value::Func(c) => {
                if let Some(mut c) = Arc::into_inner(c) {
                    work.extend(std::mem::take(&mut c.captured).into_iter().map(|(_, v)| v));
                }
            }
            Value::Mailbox(m) => {
                if let Some(mut m) = Arc::into_inner(m) {
                    work.append(&mut m.take_messages());
                }
            }
            Value::Shared(s) => {
                if let Some(mut s) = Arc::into_inner(s) {
                    work.push(s.take());
                }
            }
            // A set holds only keys (ints, strings, bools, tuples of
            // those), which can't link onwards.
            Value::Map(m) => drop_map(m),
            _ => {}
        }
    }
}

/// How many maps can be in the middle of being freed, one inside another,
/// before the next one waits on `WAITING_MAPS`.
const MAP_DEPTH_LIMIT: u32 = 32;

thread_local! {
    static MAP_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static WAITING_MAPS: std::cell::RefCell<Vec<imbl::OrdMap<Key, Value>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Frees a map with the tree's own drop, which only touches the nodes
/// nothing else holds: a map another variable still holds costs one
/// reference-count step, and one made by `insert` frees only its new path.
/// (Taking the values out instead would copy every one of them.)
///
/// Freeing a value inside the map can free another map, and so on down a
/// chain (`Node({0: Node({0: ...})})`). Past `MAP_DEPTH_LIMIT` maps deep,
/// a map waits on a list instead, and the outermost call frees the list in
/// a loop, so the stack stays shallow however long the chain is.
fn drop_map(m: imbl::OrdMap<Key, Value>) {
    let Ok(depth) = MAP_DEPTH.try_with(|d| d.get()) else {
        return drop(m); // the thread is shutting down
    };
    if depth >= MAP_DEPTH_LIMIT {
        WAITING_MAPS.with(|w| w.borrow_mut().push(m));
        return;
    }
    MAP_DEPTH.with(|d| d.set(depth + 1));
    drop(m);
    if depth == 0 {
        // Each waiting map is freed one level down, so maps inside it can
        // wait on the list again.
        while let Some(m) = WAITING_MAPS.with(|w| w.borrow_mut().pop()) {
            drop(m);
        }
    }
    MAP_DEPTH.with(|d| d.set(depth));
}

/// Can freeing this value free other values inside it?
fn holds_values(v: &Value) -> bool {
    matches!(
        v,
        Value::Enum(_)
            | Value::Struct(_)
            | Value::Array(_)
            | Value::Tuple(_)
            | Value::Func(_)
            | Value::Map(_)
            | Value::Mailbox(_)
            | Value::Shared(_)
    )
}

// A lambda's captured values can link to more lambdas or enums (a chain of
// `() => p`), so they are freed with the same loop.
impl Drop for Closure {
    fn drop(&mut self) {
        if self.captured.iter().any(|(_, v)| holds_values(v)) {
            let mut values: Vec<Value> = std::mem::take(&mut self.captured)
                .into_iter()
                .map(|(_, v)| v)
                .collect();
            drop_fields(&mut values);
        }
    }
}

impl Value {
    /// The name `type_of` returns: a built-in type or the struct's name.
    pub fn type_name(&self) -> String {
        match self {
            Value::Struct(s) => s.layout.name.clone(),
            Value::Enum(e) => e.layout.enum_name.clone(),
            other => other.kind_name().to_string(),
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Value::Struct(_) => "struct",
            Value::Enum(_) => "enum",
            Value::Tuple(_) => "tuple",
            Value::Map(_) => "map",
            Value::Set(_) => "set",
            Value::F32(_) => "f32",
            Value::Future(_) => "future",
            Value::Mailbox(_) => "mailbox",
            Value::Shared(_) => "shared value",
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Bool(_) => "bool",
            Value::Str(_) => "str",
            Value::Array(_) => "array",
            Value::Range(..) => "range",
            Value::Func(_) | Value::Builtin(_) => "function",
            Value::Unit => "unit",
            Value::Uninit => "uninitialized",
            Value::Unsent => "unsent",
            Value::NotUsed => "not used",
        }
    }

    /// The checker guarantees conditions are bools.
    pub fn as_bool(&self) -> bool {
        matches!(self, Value::Bool(true))
    }

    pub fn str(s: &str) -> Value {
        Value::Str(FStr::new(Arc::from(s)))
    }

    pub fn array(items: Vec<Value>) -> Value {
        Value::Array(Array::new(items))
    }

    /// Deep equality. `1 == 1.0` is true. Nested values are compared with
    /// a work list, not recursion, so a list millions of links long can't
    /// overflow the native stack.
    pub fn equals(&self, other: &Value) -> bool {
        use Value::*;
        /// The elements of an array, struct or enum, or a map's values.
        enum Items<'a> {
            Slice(std::slice::Iter<'a, Value>),
            Map(imbl::ordmap::Iter<'a, Key, Value, imbl::shared_ptr::DefaultSharedPtr>),
        }
        impl<'a> Iterator for Items<'a> {
            type Item = &'a Value;
            fn next(&mut self) -> Option<&'a Value> {
                match self {
                    Items::Slice(it) => it.next(),
                    Items::Map(it) => it.next().map(|(_, v)| v),
                }
            }
        }
        /// What comparing two values' own parts found.
        // Large since imbl 7 (its map iterator is bigger), but it only lives
        // for one step of the work list: boxing `Parts` would allocate on
        // every nested comparison instead.
        #[allow(clippy::large_enum_variant)]
        enum Head<'a> {
            Differ,
            Same,
            /// Same shape: compare these elements next.
            Parts(Items<'a>, Items<'a>),
        }
        // Compares two values' own parts (lengths, variants, numbers...).
        // For arrays, structs, enums and maps whose shape matches, returns
        // their elements (a map's values) to compare next.
        fn head<'a>(x: &'a Value, y: &'a Value) -> Head<'a> {
            let same = match (x, y) {
                (Int(a), Int(b)) => a == b,
                (Float(a), Float(b)) => a == b,
                (F32(a), F32(b)) => a == b,
                (Int(a), Float(b)) | (Float(b), Int(a)) => (*a as f64) == *b,
                (Bool(a), Bool(b)) => a == b,
                (Str(a), Str(b)) => a == b,
                (Array(a), Array(b)) => match (a.view(), b.view()) {
                    (View::Int(a), View::Int(b)) => a == b,
                    (View::Float(a), View::Float(b)) => a == b,
                    (View::F32(a), View::F32(b)) => a == b,
                    (View::Values(a), View::Values(b)) => {
                        return if a.len() == b.len() {
                            Head::Parts(Items::Slice(a.iter()), Items::Slice(b.iter()))
                        } else {
                            Head::Differ
                        };
                    }
                    // Stored differently, so one side holds only numbers:
                    // its elements compare without nesting.
                    _ => a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.equals(&y)),
                },
                (Tuple(a), Tuple(b)) => {
                    return if a.len() == b.len() {
                        Head::Parts(Items::Slice(a.iter()), Items::Slice(b.iter()))
                    } else {
                        Head::Differ
                    };
                }
                (Range(a, b), Range(c, d)) => a == c && b == d,
                (Range(s, e), Array(items)) | (Array(items), Range(s, e)) => {
                    // Elements that are numbers compare without nesting.
                    e.checked_sub(*s)
                        .is_some_and(|n| n.max(0) as usize == items.len())
                        && items
                            .iter()
                            .enumerate()
                            .all(|(i, v)| v.equals(&Int(s + i as i64)))
                }
                // Keys here; the values go to the work list like elements.
                (Map(a), Map(b)) => {
                    return if a.len() == b.len() && a.keys().eq(b.keys()) {
                        Head::Parts(Items::Map(a.iter()), Items::Map(b.iter()))
                    } else {
                        Head::Differ
                    };
                }
                (Set(a), Set(b)) => a == b,
                (Struct(a), Struct(b)) => {
                    return if Arc::ptr_eq(&a.layout, &b.layout) {
                        Head::Parts(Items::Slice(a.fields.iter()), Items::Slice(b.fields.iter()))
                    } else {
                        Head::Differ
                    };
                }
                (Enum(a), Enum(b)) => {
                    return if a.layout.enum_id == b.layout.enum_id
                        && a.layout.index == b.layout.index
                    {
                        Head::Parts(Items::Slice(a.fields.iter()), Items::Slice(b.fields.iter()))
                    } else {
                        Head::Differ
                    };
                }
                (Func(a), Func(b)) => Arc::ptr_eq(a, b),
                (Future(a), Future(b)) => Arc::ptr_eq(a, b),
                (Mailbox(a), Mailbox(b)) => Arc::ptr_eq(a, b),
                (Shared(a), Shared(b)) => Arc::ptr_eq(a, b),
                (Builtin(a), Builtin(b)) => a == b,
                (Unit, Unit) => true,
                _ => false,
            };
            if same {
                Head::Same
            } else {
                Head::Differ
            }
        }
        // A stack of element iterators, not recursion, so a list millions
        // of links deep can't overflow the native stack. Elements are
        // compared in order, and the first difference stops the comparison.
        let mut stack = match head(self, other) {
            Head::Differ => return false,
            Head::Same => return true,
            Head::Parts(xs, ys) => vec![(xs, ys)],
        };
        while let Some((xs, ys)) = stack.last_mut() {
            let (Some(x), Some(y)) = (xs.next(), ys.next()) else {
                stack.pop();
                continue;
            };
            match head(x, y) {
                Head::Differ => return false,
                Head::Same => {}
                Head::Parts(xs, ys) => stack.push((xs, ys)),
            }
        }
        true
    }

    /// How the value looks inside an array or the REPL: strings quoted.
    pub fn repr(&self) -> String {
        let mut out = String::new();
        self.write_text(&mut out, true);
        out
    }

    /// Appends the value's text to `out`; `quoted` puts quotes around a
    /// string. Values inside arrays, structs and enums are always quoted.
    /// Uses a work list, not recursion, so very deep values can be printed.
    fn write_text(&self, out: &mut String, quoted: bool) {
        use std::fmt::Write;
        enum Part<'a> {
            Value(&'a Value),
            Text(&'a str),
        }
        let mut work = Vec::new();
        // The top value: a string is quoted only if asked.
        match self {
            Value::Str(s) if !quoted => {
                out.push_str(s);
                return;
            }
            v => work.push(Part::Value(v)),
        }
        // Pushes `open`, the items separated by ", ", then `close`, in
        // reverse so they come off the work list in order.
        fn seq<'a>(
            work: &mut Vec<Part<'a>>,
            open: &'a str,
            items: Vec<(Option<&'a str>, &'a Value)>,
            close: &'a str,
        ) {
            work.push(Part::Text(close));
            for (i, (label, v)) in items.into_iter().enumerate().rev() {
                work.push(Part::Value(v));
                if let Some(l) = label {
                    work.push(Part::Text(": "));
                    work.push(Part::Text(l));
                }
                if i > 0 {
                    work.push(Part::Text(", "));
                }
            }
            work.push(Part::Text(open));
        }
        while let Some(part) = work.pop() {
            let v = match part {
                Part::Text(t) => {
                    out.push_str(t);
                    continue;
                }
                Part::Value(v) => v,
            };
            match v {
                Value::Int(n) => {
                    let _ = write!(out, "{n}");
                }
                Value::Float(x) => out.push_str(&fmt_float(*x)),
                Value::F32(x) => out.push_str(&fmt_f32(*x)),
                Value::Bool(b) => {
                    let _ = write!(out, "{b}");
                }
                Value::Str(s) => {
                    let _ = write!(out, "{:?}", &**s);
                }
                Value::Array(items) => match items.view() {
                    View::Values(items) => seq(
                        &mut work,
                        "[",
                        items.iter().map(|v| (None, v)).collect(),
                        "]",
                    ),
                    // Numbers have nothing inside: written right here.
                    _ => {
                        out.push('[');
                        for (i, v) in items.iter().enumerate() {
                            if i > 0 {
                                out.push_str(", ");
                            }
                            match v {
                                Value::Int(n) => {
                                    let _ = write!(out, "{n}");
                                }
                                Value::Float(x) => out.push_str(&fmt_float(x)),
                                Value::F32(x) => out.push_str(&fmt_f32(x)),
                                _ => unreachable!("only numbers aren't stored as values"),
                            }
                        }
                        out.push(']');
                    }
                },
                Value::Tuple(items) => seq(
                    &mut work,
                    "(",
                    items.iter().map(|v| (None, v)).collect(),
                    ")",
                ),
                Value::Map(m) if m.is_empty() => out.push_str("{:}"),
                Value::Map(m) => {
                    // `{k: v, ...}`, pushed in reverse.
                    work.push(Part::Text("}"));
                    let n = m.len();
                    for (i, (k, v)) in m.iter().rev().enumerate() {
                        work.push(Part::Value(v));
                        work.push(Part::Text(": "));
                        work.push(Part::Value(&k.0));
                        if i + 1 < n {
                            work.push(Part::Text(", "));
                        }
                    }
                    work.push(Part::Text("{"));
                }
                Value::Set(s) => seq(
                    &mut work,
                    "{",
                    s.iter().map(|k| (None, &k.0)).collect(),
                    "}",
                ),
                Value::Range(a, b) => {
                    let _ = write!(out, "{a}..{b}");
                }
                Value::Struct(s) => {
                    out.push_str(&s.layout.name);
                    if s.fields.is_empty() {
                        out.push_str(" {}");
                    } else {
                        let items = s
                            .layout
                            .fields
                            .iter()
                            .zip(s.fields.iter())
                            .map(|(n, v)| (Some(n.as_str()), v))
                            .collect();
                        seq(&mut work, " { ", items, " }");
                    }
                }
                Value::Enum(e) => {
                    out.push_str(&e.layout.name);
                    match &e.layout.field_names {
                        _ if e.fields.is_empty() => {}
                        Some(names) => {
                            let items = names
                                .iter()
                                .zip(e.fields.iter())
                                .map(|(n, v)| (Some(n.as_str()), v))
                                .collect();
                            seq(&mut work, " { ", items, " }");
                        }
                        None => {
                            let items = e.fields.iter().map(|v| (None, v)).collect();
                            seq(&mut work, "(", items, ")");
                        }
                    }
                }
                Value::Func(c) => match &c.def.name {
                    Some(n) => {
                        let _ = write!(out, "<fn {n}>");
                    }
                    None => out.push_str("<lambda>"),
                },
                Value::Builtin(n) => {
                    let _ = write!(out, "<builtin {n}>");
                }
                Value::Future(c) => {
                    let _ = write!(out, "<future of pod #{}>", c.id);
                }
                Value::Mailbox(_) => out.push_str("<mailbox>"),
                Value::Shared(_) => out.push_str("<shared>"),
                Value::Unit => out.push_str("()"),
                Value::Uninit => out.push_str("<uninitialized>"),
                Value::Unsent | Value::NotUsed => out.push_str("<not sent to this pod>"),
            }
        }
    }
}

/// Outside this range (and not 0) a float is written with an exponent.
const PLAIN_MAX: f64 = 1e16;
const PLAIN_MIN: f64 = 1e-5;

fn needs_exponent(a: f64) -> bool {
    a != 0.0 && !(PLAIN_MIN..PLAIN_MAX).contains(&a)
}

/// How `show` writes an f32: the shortest text that reads back as the same
/// f32, with an exponent when it's very large or very small (`1e20`).
pub fn fmt_f32(x: f32) -> String {
    // The limits are compared as f32s: the f32 nearest 1e-5 is a little
    // below the f64 1e-5, so as an f64 it would get an exponent.
    let a = x.abs();
    if !x.is_finite() {
        format!("{x}")
    } else if a != 0.0 && !(PLAIN_MIN as f32..PLAIN_MAX as f32).contains(&a) {
        format!("{x:e}")
    } else if x.fract() == 0.0 {
        // The shortest text, then `.0`: 1e10 is 10000000000.0, not
        // 10000000000 (an int?), and 123456789 is 123456790.0, not the
        // f32's exact 123456792.0.
        with_point(format!("{x}"))
    } else {
        format!("{x}")
    }
}

/// How `show` writes a float: the shortest text that reads back as the same
/// number, `3.0` rather than `3`, and with an exponent when it's very large
/// or very small (`1e308`, `1.5e-7`) instead of hundreds of digits.
pub fn fmt_float(x: f64) -> String {
    if !x.is_finite() {
        format!("{x}")
    } else if needs_exponent(x.abs()) {
        format!("{x:e}")
    } else if x.fract() == 0.0 {
        format!("{x:.1}") // 3.0, not 3
    } else {
        format!("{x}")
    }
}

/// A way to write a number: the `:...` in `"{x:.2}"`, or `std.string`'s
/// `fixed`, `sci` and `full`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NumFormat {
    /// As `show` writes it.
    Default,
    /// `.2`: this many decimals, never an exponent.
    Fixed(usize),
    /// `e`, or `.2e` for this many decimals: always an exponent.
    Exp(Option<usize>),
    /// `full`: every digit, never an exponent.
    Full,
}

impl NumFormat {
    /// The most decimals a format can ask for.
    pub const MAX_DIGITS: usize = 300;

    /// Reads a number format: `.2`, `e`, `.2e` or `full` (None if it isn't one).
    fn parse(spec: &str) -> Option<NumFormat> {
        let digits = |d: &str| -> Option<usize> {
            if d.is_empty() || !d.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            d.parse().ok().filter(|&n| n <= Self::MAX_DIGITS)
        };
        match spec {
            "" => Some(NumFormat::Default),
            "e" => Some(NumFormat::Exp(None)),
            "full" => Some(NumFormat::Full),
            _ => match spec.strip_prefix('.') {
                Some(rest) => match rest.strip_suffix('e') {
                    Some(d) => digits(d).map(|n| NumFormat::Exp(Some(n))),
                    None => digits(rest).map(NumFormat::Fixed),
                },
                None => None,
            },
        }
    }
}

/// Where a value goes in a field wider than it: the `<`, `>` or `^` in
/// `"{x:>8}"`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Align {
    Left,
    Right,
    Center,
}

/// The whole `:...` in `"{x:>10.2}"`: an optional fill character and
/// alignment, an optional width, then an optional number format.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub fill: char,
    /// None: numbers go right, everything else left.
    pub align: Option<Align>,
    /// The fewest characters to write (0: no padding).
    pub width: usize,
    pub number: NumFormat,
}

impl Format {
    /// The widest field a format can ask for.
    pub const MAX_WIDTH: usize = 10_000;

    /// Reads the text after the `:` in `"{x:>10.2}"`.
    pub fn parse(spec: &str) -> Result<Format, String> {
        if spec.is_empty() {
            return Err("`{x:}` needs a format after the `:`, like `{x:>8}` or `{x:.2}`".into());
        }
        let align_of = |c: char| match c {
            '<' => Some(Align::Left),
            '>' => Some(Align::Right),
            '^' => Some(Align::Center),
            _ => None,
        };
        let mut chars = spec.chars();
        let (first, second) = (chars.next(), chars.next());
        // `0>5` (a fill, then the alignment) or `>5` (the alignment alone).
        let (fill, align, rest) = match (first, second) {
            (Some(f), Some(a)) if align_of(a).is_some() => {
                (f, align_of(a), &spec[f.len_utf8() + a.len_utf8()..])
            }
            (Some(a), _) if align_of(a).is_some() => (' ', align_of(a), &spec[a.len_utf8()..]),
            _ => (' ', None, spec),
        };
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let (width_text, number_text) = rest.split_at(digits);
        if width_text.starts_with('0') {
            return Err(format!(
                "a width can't start with `0` in `:{spec}`: to pad with zeros, write a fill and an alignment, like `0>5`"
            ));
        }
        if align.is_some() && width_text.is_empty() {
            return Err(format!(
                "`:{spec}` has an alignment but no width: write the width after it, like `>8`"
            ));
        }
        let width = if width_text.is_empty() {
            0
        } else {
            match width_text.parse::<usize>() {
                Ok(w) if w <= Self::MAX_WIDTH => w,
                _ => {
                    return Err(format!(
                        "the width in `:{spec}` is too large (at most {})",
                        Self::MAX_WIDTH
                    ))
                }
            }
        };
        let number = NumFormat::parse(number_text).ok_or_else(|| {
            format!(
                "unknown format `:{spec}`: write an alignment and width like `>8`, `<8`, `^8` or `0>5` (a fill, then the alignment), then a number format: `.2` (2 decimals), `e` (an exponent), `.2e` (both) or `full` (every digit), with at most {} decimals",
                NumFormat::MAX_DIGITS
            )
        })?;
        Ok(Format {
            fill,
            align,
            width,
            number,
        })
    }

    /// Writes `v` in this format (None if it has a number format and `v`
    /// isn't a number).
    pub fn apply(&self, v: &Value) -> Option<String> {
        let text = match self.number {
            NumFormat::Default => v.to_string(),
            n => format_number(v, n)?,
        };
        let numeric = matches!(v, Value::Int(_) | Value::Float(_) | Value::F32(_));
        let align = self
            .align
            .unwrap_or(if numeric { Align::Right } else { Align::Left });
        Some(pad(&text, self.width, self.fill, align))
    }
}

/// `s` padded with `fill` to `width` characters (not bytes), or `s` itself
/// when it is already that wide. A centered value's odd extra character goes
/// on the right.
pub fn pad(s: &str, width: usize, fill: char, align: Align) -> String {
    let n = s.chars().count();
    if n >= width {
        return s.to_string();
    }
    let extra = width - n;
    let (left, right) = match align {
        Align::Left => (0, extra),
        Align::Right => (extra, 0),
        Align::Center => (extra / 2, extra - extra / 2),
    };
    let mut out = String::with_capacity(s.len() + extra * fill.len_utf8());
    out.extend(std::iter::repeat_n(fill, left));
    out.push_str(s);
    out.extend(std::iter::repeat_n(fill, right));
    out
}

/// Writes an int, float or f32 the way `format` says (None for any other
/// value). Infinity and NaN are written as `show` writes them.
pub fn format_number(v: &Value, format: NumFormat) -> Option<String> {
    use NumFormat::*;
    Some(match (v, format) {
        (Value::Int(n), Default | Full) => n.to_string(),
        (Value::Int(n), Fixed(0)) => n.to_string(),
        (Value::Int(n), Fixed(d)) => format!("{n}.{}", "0".repeat(d)),
        (Value::Int(n), Exp(None)) => format!("{n:e}"),
        (Value::Int(n), Exp(Some(d))) => format!("{n:.d$e}"),
        (Value::Float(x), Default) => fmt_float(*x),
        (Value::F32(x), Default) => fmt_f32(*x),
        (Value::Float(x), _) if !x.is_finite() => fmt_float(*x),
        (Value::F32(x), _) if !x.is_finite() => fmt_f32(*x),
        (Value::Float(x), Fixed(d)) => format!("{x:.d$}"),
        (Value::F32(x), Fixed(d)) => format!("{x:.d$}"),
        (Value::Float(x), Exp(None)) => format!("{x:e}"),
        (Value::F32(x), Exp(None)) => format!("{x:e}"),
        (Value::Float(x), Exp(Some(d))) => format!("{x:.d$e}"),
        (Value::F32(x), Exp(Some(d))) => format!("{x:.d$e}"),
        (Value::Float(x), Full) => with_point(format!("{x}")),
        (Value::F32(x), Full) => with_point(format!("{x}")),
        _ => return None,
    })
}

/// `3` → `3.0`: a float always shows it's a float.
fn with_point(s: String) -> String {
    if s.contains('.') {
        s
    } else {
        s + ".0"
    }
}

/// How `show` prints a value: strings without quotes.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        self.write_text(&mut out, false);
        f.write_str(&out)
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.repr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A future that takes long can be in many `await_any` calls: none leaves
    // anything behind in it.
    #[test]
    fn wait_any_cleans_up() {
        let new = |id| {
            let span = Span::new(1, 1, 1);
            Arc::new(FutureCell::new(id, PodKind::Thread, span, "f".into()))
        };
        let wait_any = |cells: &[Arc<FutureCell>]| {
            FutureCell::sleep_until_any(cells, &Arc::default());
            cells.iter().position(|c| c.is_done())
        };
        let long = new(0);
        for i in 0..100 {
            let cells = [long.clone(), new(1), new(2)];
            std::thread::scope(|s| {
                s.spawn(|| cells[1 + i % 2].complete_if_empty(Ok(Value::Unit)));
                assert_eq!(wait_any(&cells), Some(1 + i % 2));
            });
        }
        assert_eq!(long.waiters.lock().unwrap().len(), 0);
        // The first of those that are done.
        let done = [long, new(1), new(2)];
        done[2].complete_if_empty(Ok(Value::Unit));
        done[1].complete_if_empty(Ok(Value::Unit));
        assert_eq!(wait_any(&done), Some(1));
    }

    // Finishing a pod takes both of its locks. Whoever asks takes them in
    // the other order, so must not hold the first while taking the second.
    #[test]
    fn asking_a_future_while_it_finishes_doesnt_hang() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let cell = FutureCell::new(1, PodKind::Thread, Span::new(1, 1, 1), "f".into());
            std::thread::scope(|s| {
                s.spawn(|| (0..300_000).for_each(|_| cell.complete_if_empty(Ok(Value::Unit))));
                s.spawn(|| {
                    (0..300_000).for_each(|_| assert!(!cell.is_done() || !cell.has_failed()))
                });
            });
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(std::time::Duration::from_secs(20)).is_ok());
    }

    #[test]
    fn format_spec_parts() {
        let f = Format::parse("0>10.2").unwrap();
        assert_eq!(
            (f.fill, f.align, f.width, f.number),
            ('0', Some(Align::Right), 10, NumFormat::Fixed(2))
        );
        let f = Format::parse("8").unwrap();
        assert_eq!((f.fill, f.align, f.width), (' ', None, 8));
        // A fill that looks like an alignment, or a multi-byte one.
        assert_eq!(Format::parse(">>3").unwrap().fill, '>');
        assert_eq!(Format::parse("é^3").unwrap().fill, 'é');
        // The number formats on their own still work.
        assert_eq!(
            Format::parse(".2e").unwrap().number,
            NumFormat::Exp(Some(2))
        );
        assert_eq!(Format::parse("full").unwrap().width, 0);
        for bad in ["", ">", "05", "0>", ">8x", ".2f", ">10001"] {
            assert!(Format::parse(bad).is_err(), "{bad:?} should be an error");
        }
    }

    #[test]
    fn pad_counts_characters() {
        assert_eq!(pad("né", 4, ' ', Align::Right), "  né");
        assert_eq!(pad("ab", 5, '*', Align::Center), " ab  ".replace(' ', "*"));
        assert_eq!(pad("hello", 3, ' ', Align::Left), "hello");
    }

    /// `Node({0: t})`, `n` links deep.
    fn map_chain(n: usize, end: i64) -> Value {
        let layout = |index: u32, name: &str| {
            Arc::new(crate::ast::VariantLayout {
                enum_id: 0,
                enum_name: "Trie".into(),
                index,
                name: name.into(),
                field_names: None,
                arity: 1,
            })
        };
        let (leaf, node) = (layout(0, "Leaf"), layout(1, "Node"));
        let mut t = Value::Enum(Arc::new(EnumValue {
            layout: leaf,
            fields: vec![Value::Int(end)],
        }));
        for _ in 0..n {
            let mut m = imbl::OrdMap::new();
            m.insert(Key(Value::Int(0)), t);
            t = Value::Enum(Arc::new(EnumValue {
                layout: node.clone(),
                fields: vec![Value::Map(m)],
            }));
        }
        t
    }

    /// Runs `f` on a thread with a small stack, so recursion that grows
    /// with the depth of a value crashes at a depth a test can afford.
    fn on_small_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn freeing_a_map_chain_needs_no_deep_stack() {
        on_small_stack(|| drop(map_chain(100_000, 0)));
    }

    // Each mailbox is in a `Shared`, which is a message in the next one.
    #[test]
    fn freeing_a_chain_of_mailboxes_and_shared_values_needs_no_deep_stack() {
        on_small_stack(|| {
            let mut v = Value::Int(0);
            for _ in 0..200_000 {
                let m = Mailbox::new(1);
                assert!(m.try_send(v).is_ok());
                let s = Shared::new(Value::Mailbox(Arc::new(m)));
                v = Value::Shared(Arc::new(s));
            }
            drop(v);
        });
    }

    // Freeing a struct leaves a map something else still holds whole. (The
    // speed of that is `tests/perf/free_shared_map.flk`.)
    #[test]
    fn freeing_a_shared_map_leaves_it_whole() {
        let inner = map_chain(3, 7);
        let mut m = imbl::OrdMap::new();
        for i in 0..1000 {
            m.insert(Key(Value::Int(i)), inner.clone());
        }
        let Value::Enum(e) = &inner else {
            unreachable!()
        };
        assert_eq!(Arc::strong_count(e), 1001);
        let holder = Value::Struct(Arc::new(StructValue {
            layout: Arc::new(crate::ast::StructLayout {
                id: 0,
                name: "State".into(),
                fields: vec!["m".into()],
            }),
            fields: vec![Value::Map(m.clone())],
        }));
        drop(holder);
        assert_eq!(m.len(), 1000);
        assert_eq!(Arc::strong_count(e), 1001);
        assert!(m.values().all(|v| v.equals(&inner)));
    }

    #[test]
    fn comparing_map_chains_needs_no_deep_stack() {
        on_small_stack(|| {
            let (a, b, c) = (
                map_chain(50_000, 1),
                map_chain(50_000, 1),
                map_chain(50_000, 2),
            );
            assert!(a.equals(&b));
            assert!(!a.equals(&c));
            // Freed here too, which needs the drop fix.
        });
    }
}
