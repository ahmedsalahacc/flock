//! The bytes exchanged with an isolated pod's process.
//!
//! The parent starts `flock __worker`, writes a [`Request`] to its stdin
//! (prefixed with its length as a little-endian `u64`), keeps stdin open
//! while the pod runs (if the parent dies, the worker sees end-of-input and
//! stops), and reads frames from its stdout:
//!
//! - `S`: the call starts now;
//! - `O` + text: one line printed by `show` inside the pod;
//! - `R` + result: the call's value or error (always the last frame).
//!
//! The worker then waits for the next request. If the process ends without
//! an `R` frame, it crashed or exited.
//!
//! Values are sent by *content*, except code: a named function is sent as
//! its global slot and a lambda as its number plus its captured values.
//! Both sides check the same source, so the numbers mean the same thing.
//!
//! An array of ints, floats or f32s is sent as one block of numbers. Any
//! other array (also an empty one, and every array under
//! `FLOCK_ARRAYS=boxed`) is sent value by value.
//!
//! A length read from a message is checked against the bytes that are
//! there before any memory is set aside for it. Lengths are 32-bit, so no
//! part of a message can be over 4 GB: that's an error when it's written.
//!
//! Only the top-level constants the call can use are sent (see `reach.rs`).

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::Arc;

use crate::array::{Array, View};
use crate::ast::Defs;
use crate::error::{ErrorKind, FlockError, Span};
use crate::reach::Reached;
use crate::value::{Closure, StructValue, Value};

const MAGIC: &[u8; 5] = b"FLKW3";

// ---------- low-level encoding ----------

/// The most bytes in one part of a message (tests set a smaller one).
#[cfg(not(test))]
fn max_size() -> u64 {
    u32::MAX.into()
}
#[cfg(test)]
use tests::max_size;

/// Why something can't be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CantSend {
    /// It's a future, or holds one.
    Future,
    /// It's a mailbox, or holds one.
    Mailbox,
    /// The same with a `Shared`.
    Shared,
    /// It takes more than 4 GB.
    TooBig,
}

impl CantSend {
    /// The error's text; `what` is too big, as in "the arguments ... are".
    pub fn message(self, what: &str) -> String {
        match self {
            CantSend::Future => {
                "a future can't be sent to or from an isolated pod (await it first)".into()
            }
            CantSend::Mailbox => {
                "a mailbox can't be sent to or from an isolated pod (only `pod[thread]` can use one)"
                    .into()
            }
            CantSend::Shared => {
                "a `Shared` can't be sent to or from an isolated pod (only `pod[thread]` can use one)"
                    .into()
            }
            CantSend::TooBig => format!("{what} too big to send: more than 4 GB"),
        }
    }
}

const ARGS_ARE: &str = "the arguments of this isolated pod are";
const CALLEE_IS: &str = "the function this isolated pod runs, with the values it captured, is";
const GLOBALS_ARE: &str = "the top-level constants this isolated pod uses are";

type EResult = Result<(), CantSend>;

#[derive(Default)]
pub struct Enc {
    pub buf: Vec<u8>,
    /// What the functions written so far can use.
    reached: Reached,
}

impl Enc {
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_bits().to_le_bytes());
    }
    pub fn str(&mut self, s: &str) -> EResult {
        self.length(s.len(), 1)?;
        self.buf.extend_from_slice(s.as_bytes());
        Ok(())
    }
    /// Fails if `more` bytes don't fit in this part of the message.
    fn fits(&self, more: u64) -> EResult {
        if (self.buf.len() as u64).saturating_add(more) > max_size() {
            return Err(CantSend::TooBig);
        }
        Ok(())
    }
    /// The number of items that follow, of `size` bytes or more each. Checked
    /// before they're written, so a length never wraps around.
    fn length(&mut self, n: usize, size: usize) -> EResult {
        self.fits((n as u64).saturating_mul(size as u64).saturating_add(4))?;
        self.u32(n as u32);
        Ok(())
    }
    pub fn span(&mut self, s: Span) {
        self.u32(s.line as u32);
        self.u32(s.col as u32);
        self.u32(s.len as u32);
    }
    /// Many numbers as one block after their count, each turned into its
    /// `N` bytes.
    fn block<T: Copy, const N: usize>(
        &mut self,
        xs: &[T],
        bytes: impl Fn(T) -> [u8; N],
    ) -> EResult {
        self.length(xs.len(), N)?;
        self.buf.reserve(xs.len() * N);
        self.buf.extend(xs.iter().flat_map(|x| bytes(*x)));
        Ok(())
    }
}

pub struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
}

type DResult<T> = Result<T, String>;

impl<'a> Dec<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Dec { buf, pos: 0 }
    }
    /// How many bytes haven't been read yet.
    fn left(&self) -> usize {
        self.buf.len() - self.pos
    }
    fn take(&mut self, n: usize) -> DResult<&'a [u8]> {
        if n > self.left() {
            return Err("message ended early".into());
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    pub fn u8(&mut self) -> DResult<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> DResult<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }
    pub fn u64(&mut self) -> DResult<u64> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }
    pub fn i64(&mut self) -> DResult<i64> {
        Ok(i64::from_le_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }
    pub fn f64(&mut self) -> DResult<f64> {
        Ok(f64::from_bits(self.u64()?))
    }
    pub fn str(&mut self) -> DResult<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| "invalid text".to_string())
    }
    pub fn span(&mut self) -> DResult<Span> {
        let line = self.u32()? as usize;
        let col = self.u32()? as usize;
        let len = self.u32()? as usize;
        Ok(Span::new(line, col, len))
    }
    /// How many items follow. Each takes at least a byte, so a count of
    /// more than what's left is wrong: an error here, before anything is
    /// allocated for them.
    fn count(&mut self) -> DResult<usize> {
        let n = self.u32()? as usize;
        if n > self.left() {
            return Err("message ended early".into());
        }
        Ok(n)
    }
    /// A block of numbers written by `Enc::block`.
    fn block<T, const N: usize>(&mut self, number: impl Fn([u8; N]) -> T) -> DResult<Vec<T>> {
        let n = self.u32()? as usize;
        let size = n.checked_mul(N).ok_or("message ended early")?;
        let (numbers, _) = self.take(size)?.as_chunks::<N>();
        Ok(numbers.iter().map(|x| number(*x)).collect())
    }
}

/// Room to reserve for `n` items: a `Value` in memory is much bigger than
/// the byte or so it can take in a message, so not all of it up front.
fn room(n: usize) -> usize {
    n.min(1 << 16)
}

// ---------- values ----------

const T_UNIT: u8 = 0;
const T_INT: u8 = 1;
const T_FLOAT: u8 = 2;
const T_BOOL: u8 = 3;
const T_STR: u8 = 4;
const T_ARRAY: u8 = 5;
const T_RANGE: u8 = 6;
const T_STRUCT: u8 = 7;
const T_FN: u8 = 8;
const T_LAMBDA: u8 = 9;
const T_BUILTIN: u8 = 10;
const T_UNINIT: u8 = 11;
const T_UNSENT: u8 = 12;
const T_F32: u8 = 13;
const T_ENUM: u8 = 14;
const T_TUPLE: u8 = 15;
const T_MAP: u8 = 16;
const T_SET: u8 = 17;
const T_INTS: u8 = 18;
const T_FLOATS: u8 = 19;
const T_F32S: u8 = 20;
const T_NOT_USED: u8 = 21;

/// Encode a value. Fails for futures, which only make sense in the
/// process that started the pod. Nested values go through a work list, not
/// recursion, so a list millions of links long can be sent.
pub fn encode_value(e: &mut Enc, v: &Value) -> EResult {
    enum Item<'a> {
        Value(&'a Value),
        /// The slot of a lambda's captured value, written before it.
        Slot(u32),
    }
    let mut work = vec![Item::Value(v)];
    while let Some(item) = work.pop() {
        let v = match item {
            Item::Slot(slot) => {
                e.u32(slot);
                continue;
            }
            Item::Value(v) => v,
        };
        match v {
            Value::Unit => e.u8(T_UNIT),
            Value::Int(n) => {
                e.u8(T_INT);
                e.i64(*n);
            }
            Value::Float(x) => {
                e.u8(T_FLOAT);
                e.f64(*x);
            }
            Value::F32(x) => {
                e.u8(T_F32);
                e.u32(x.to_bits());
            }
            Value::Bool(b) => {
                e.u8(T_BOOL);
                e.u8(*b as u8);
            }
            Value::Str(s) => {
                e.u8(T_STR);
                e.str(s)?;
            }
            Value::Array(items) => {
                e.u8(match items.view() {
                    View::Values(_) => T_ARRAY,
                    View::Int(_) => T_INTS,
                    View::Float(_) => T_FLOATS,
                    View::F32(_) => T_F32S,
                });
                match items.view() {
                    View::Values(items) => {
                        e.length(items.len(), 1)?;
                        work.extend(items.iter().rev().map(Item::Value));
                    }
                    View::Int(xs) => e.block(xs, i64::to_le_bytes)?,
                    View::Float(xs) => e.block(xs, f64::to_le_bytes)?,
                    View::F32(xs) => e.block(xs, f32::to_le_bytes)?,
                }
            }
            Value::Map(m) => {
                e.u8(T_MAP);
                e.length(m.len(), 2)?;
                for (k, v) in m.iter().rev() {
                    work.push(Item::Value(v));
                    work.push(Item::Value(&k.0));
                }
            }
            Value::Set(set) => {
                e.u8(T_SET);
                e.length(set.len(), 1)?;
                work.extend(set.iter().rev().map(|k| Item::Value(&k.0)));
            }
            Value::Tuple(items) => {
                e.u8(T_TUPLE);
                e.length(items.len(), 1)?;
                work.extend(items.iter().rev().map(Item::Value));
            }
            Value::Range(a, b) => {
                e.u8(T_RANGE);
                e.i64(*a);
                e.i64(*b);
            }
            Value::Struct(s) => {
                e.u8(T_STRUCT);
                e.u32(s.layout.id);
                e.length(s.fields.len(), 1)?;
                work.extend(s.fields.iter().rev().map(Item::Value));
            }
            Value::Enum(v) => {
                e.u8(T_ENUM);
                e.u32(v.layout.enum_id);
                e.u32(v.layout.index);
                work.extend(v.fields.iter().rev().map(Item::Value));
            }
            Value::Func(c) => {
                e.reached.add_fn(&c.def);
                if c.def.name.is_some() {
                    e.u8(T_FN);
                    e.u32(c.def.global);
                } else {
                    e.u8(T_LAMBDA);
                    e.u32(c.def.lambda_id);
                    e.length(c.captured.len(), 5)?;
                    for (slot, v) in c.captured.iter().rev() {
                        work.push(Item::Value(v));
                        work.push(Item::Slot(*slot));
                    }
                }
            }
            Value::Builtin(name) => {
                e.u8(T_BUILTIN);
                e.str(name.name())?;
            }
            Value::Uninit => e.u8(T_UNINIT),
            Value::Unsent => e.u8(T_UNSENT),
            Value::NotUsed => e.u8(T_NOT_USED),
            Value::Future(_) => return Err(CantSend::Future),
            Value::Mailbox(_) => return Err(CantSend::Mailbox),
            Value::Shared(_) => return Err(CantSend::Shared),
        }
    }
    // Small values add up without a length of their own.
    e.fits(0)
}

/// Decode a value written by `encode_value`. Like encoding, it keeps the
/// values still being filled in on a stack instead of recursing.
pub fn decode_value(d: &mut Dec, defs: &Defs) -> DResult<Value> {
    /// A value whose parts are still being read: what it is, the parts read
    /// so far, and how many are left.
    enum Kind {
        Array,
        Tuple,
        Map,
        Set,
        Struct(Arc<crate::ast::StructLayout>),
        Enum(Arc<crate::ast::VariantLayout>),
        Lambda(Arc<crate::ast::FnDef>, Vec<u32>),
    }
    struct Open {
        kind: Kind,
        parts: Vec<Value>,
        left: usize,
    }
    /// What a tag starts: a finished value, or one with parts to read.
    enum Next {
        Done(Value),
        Open(Open),
    }
    fn close(o: Open) -> Value {
        match o.kind {
            Kind::Array => Value::array(o.parts),
            Kind::Tuple => Value::Tuple(Arc::new(o.parts)),
            Kind::Map => {
                let mut parts = o.parts.into_iter();
                let mut m = imbl::OrdMap::new();
                while let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                    m.insert(crate::value::Key(k), v);
                }
                Value::Map(m)
            }
            Kind::Set => Value::Set(o.parts.into_iter().map(crate::value::Key).collect()),
            Kind::Struct(layout) => Value::Struct(Arc::new(StructValue {
                layout,
                fields: o.parts,
            })),
            Kind::Enum(layout) => Value::Enum(Arc::new(crate::value::EnumValue {
                layout,
                fields: o.parts,
            })),
            Kind::Lambda(def, slots) => Value::Func(Arc::new(Closure {
                def,
                captured: slots.into_iter().zip(o.parts).collect(),
            })),
        }
    }
    fn numbers<T>(items: Vec<T>) -> Value
    where
        Array: From<Vec<T>>,
    {
        Value::Array(Array::from(items))
    }
    let mut stack: Vec<Open> = Vec::new();
    loop {
        // A lambda's captured value comes after its slot.
        if let Some(Open {
            kind: Kind::Lambda(_, slots),
            ..
        }) = stack.last_mut()
        {
            slots.push(d.u32()?);
        }
        let open = |kind, n: usize| Open {
            kind,
            parts: Vec::with_capacity(room(n)),
            left: n,
        };
        let opened = match d.u8()? {
            T_UNIT => Next::Done(Value::Unit),
            T_INT => Next::Done(Value::Int(d.i64()?)),
            T_FLOAT => Next::Done(Value::Float(d.f64()?)),
            T_BOOL => Next::Done(Value::Bool(d.u8()? != 0)),
            T_F32 => Next::Done(Value::F32(f32::from_bits(d.u32()?))),
            T_STR => Next::Done(Value::str(&d.str()?)),
            T_ARRAY => Next::Open(open(Kind::Array, d.count()?)),
            T_INTS => Next::Done(numbers(d.block(i64::from_le_bytes)?)),
            T_FLOATS => Next::Done(numbers(d.block(f64::from_le_bytes)?)),
            T_F32S => Next::Done(numbers(d.block(f32::from_le_bytes)?)),
            T_TUPLE => Next::Open(open(Kind::Tuple, d.count()?)),
            T_MAP => Next::Open(open(Kind::Map, 2 * d.count()?)),
            T_SET => Next::Open(open(Kind::Set, d.count()?)),
            T_RANGE => Next::Done(Value::Range(d.i64()?, d.i64()?)),
            T_STRUCT => {
                let id = d.u32()?;
                let layout = defs.layouts.get(&id).ok_or("unknown struct")?.clone();
                Next::Open(open(Kind::Struct(layout), d.count()?))
            }
            T_ENUM => {
                let key = (d.u32()?, d.u32()?);
                let layout = defs
                    .variants
                    .get(&key)
                    .ok_or("unknown enum variant")?
                    .clone();
                let n = layout.arity as usize;
                Next::Open(open(Kind::Enum(layout), n))
            }
            T_FN => {
                let slot = d.u32()?;
                let def = defs.fns.get(&slot).ok_or("unknown function")?.clone();
                Next::Done(Value::Func(Arc::new(Closure {
                    def,
                    captured: Vec::new(),
                })))
            }
            T_LAMBDA => {
                let id = d.u32()?;
                let def = defs.lambdas.get(&id).ok_or("unknown lambda")?.clone();
                Next::Open(open(Kind::Lambda(def, Vec::new()), d.count()?))
            }
            T_BUILTIN => {
                let name = d.str()?;
                let b = crate::builtins::Builtin::from_name(&name).ok_or("unknown built-in")?;
                Next::Done(Value::Builtin(b))
            }
            T_UNINIT => Next::Done(Value::Uninit),
            T_UNSENT => Next::Done(Value::Unsent),
            T_NOT_USED => Next::Done(Value::NotUsed),
            other => return Err(format!("unknown value tag {other}")),
        };
        let mut done = match opened {
            Next::Done(v) => v,
            Next::Open(o) if o.left > 0 => {
                stack.push(o);
                continue;
            }
            Next::Open(o) => close(o),
        };
        // Hand the finished value to the one it's part of, closing every
        // value that is now complete.
        loop {
            let Some(top) = stack.last_mut() else {
                return Ok(done);
            };
            top.parts.push(done);
            top.left -= 1;
            if top.left > 0 {
                break;
            }
            done = close(stack.pop().expect("top"));
        }
    }
}

// ---------- errors ----------

pub fn encode_error(e: &mut Enc, err: &FlockError) -> EResult {
    e.u8(match err.kind {
        ErrorKind::Syntax => 0,
        ErrorKind::Check => 1,
        // For the program outside, a stuck isolated pod is one that failed.
        ErrorKind::Runtime | ErrorKind::Stuck => 2,
    });
    e.str(&err.message)?;
    e.span(err.span);
    e.length(err.notes.len(), 4)?;
    for n in &err.notes {
        e.str(n)?;
    }
    e.fits(0)
}

pub fn decode_error(d: &mut Dec) -> DResult<FlockError> {
    let kind = match d.u8()? {
        0 => ErrorKind::Syntax,
        1 => ErrorKind::Check,
        _ => ErrorKind::Runtime,
    };
    let message = d.str()?;
    let span = d.span()?;
    let n = d.count()?;
    let mut notes = Vec::with_capacity(room(n));
    for _ in 0..n {
        notes.push(d.str()?);
    }
    Ok(FlockError {
        kind,
        message,
        span,
        notes,
    })
}

// ---------- request ----------

/// One call of an isolated pod: the function and its arguments, encoded.
pub struct Call {
    pub pod_id: u64,
    pub span: Span,
    callee: Vec<u8>,
    args: Vec<u8>,
    /// What the function and the arguments can use.
    reached: Reached,
}

impl Call {
    /// Encodes the function; `set_args` adds the arguments.
    pub fn new(pod_id: u64, span: Span, f: &Value) -> Result<Call, String> {
        let mut e = Enc::default();
        encode_value(&mut e, f).map_err(|c| c.message(CALLEE_IS))?;
        Ok(Call {
            pod_id,
            span,
            callee: e.buf,
            args: Vec::new(),
            reached: e.reached,
        })
    }

    pub fn set_args(&mut self, args: &[Value]) -> Result<(), String> {
        let mut e = Enc {
            reached: std::mem::take(&mut self.reached),
            ..Enc::default()
        };
        write_values(&mut e, args).map_err(|c| c.message(ARGS_ARE))?;
        self.args = e.buf;
        self.reached = e.reached;
        Ok(())
    }

    /// Encodes the globals the call can use, without those in `kept`.
    pub fn globals(&self, globals: &[Value], kept: &Kept) -> Result<NewGlobals, String> {
        encode_globals(globals, self.reached.clone(), kept).map_err(|c| c.message(GLOBALS_ARE))
    }

    /// The size of the encoded function and arguments.
    pub fn size(&self) -> usize {
        self.callee.len() + self.args.len()
    }
}

/// The globals a worker process already has. A top-level `let` never changes
/// once it has its value, so it's sent to each worker once.
#[derive(Default)]
pub struct Kept {
    /// By slot: the slots that the functions in its value name.
    slots: HashMap<u32, Vec<u32>>,
    /// The size of their values in the messages.
    pub bytes: usize,
}

/// Globals to send to a worker, from [`Call::globals`].
pub struct NewGlobals {
    pub bytes: Vec<u8>,
    keep: Vec<(u32, Vec<u32>)>,
    /// Slots without a value (yet): sent again next time.
    forget: Vec<u32>,
}

impl Kept {
    /// The worker has been sent these.
    pub fn add(&mut self, new: NewGlobals) {
        self.bytes += new.bytes.len();
        self.slots.extend(new.keep);
        for slot in new.forget {
            self.slots.remove(&slot);
        }
    }
}

/// Everything a worker process needs to run one call.
///
/// The values are already encoded; the worker reads them where they are in
/// the message, without copying them out.
pub struct Request<'a> {
    pub pod_id: u64,
    pub trace: bool,
    pub repl: bool,
    /// What the worker doesn't have yet of the program, as the parent
    /// checked it: one source for a file, every entry for the REPL. `true`:
    /// an entry that failed while running, so its names can't be used.
    pub sources: Vec<(bool, Cow<'a, str>)>,
    /// The top-level constants the call can use and the worker doesn't have
    /// yet, with their slots (functions are rebuilt from the source).
    pub globals: Cow<'a, [u8]>,
    pub callee: Cow<'a, [u8]>,
    pub args: Cow<'a, [u8]>,
    pub span: Span,
    /// `env.args()`: the words after the file in `flock run`. Only in a
    /// worker's first request.
    pub program_args: Vec<String>,
}

impl<'a> Request<'a> {
    pub fn new(call: &'a Call, globals: &'a [u8]) -> Request<'a> {
        Request {
            pod_id: call.pod_id,
            trace: false,
            repl: false,
            sources: Vec::new(),
            globals: globals.into(),
            callee: call.callee.as_slice().into(),
            args: call.args.as_slice().into(),
            span: call.span,
            program_args: Vec::new(),
        }
    }

    /// Writes the request, after its length. The encoded values go straight
    /// to `w`, not through another copy of the whole message. A request
    /// that's too big is an `InvalidInput` error, before anything is written.
    pub fn write_to(&self, w: &mut dyn Write) -> io::Result<()> {
        let too_big = |c: CantSend| {
            let m = c.message("the program of this isolated pod, with its arguments, is");
            io::Error::new(io::ErrorKind::InvalidInput, m)
        };
        let values = [&self.globals, &self.callee, &self.args];
        let mut e = Enc::default();
        e.buf.extend_from_slice(MAGIC);
        e.u64(self.pod_id);
        e.u8(self.trace as u8);
        e.u8(self.repl as u8);
        e.length(self.sources.len(), 4).map_err(too_big)?;
        for (failed, s) in &self.sources {
            e.u8(*failed as u8);
            e.str(s).map_err(too_big)?;
        }
        e.span(self.span);
        e.length(self.program_args.len(), 4).map_err(too_big)?;
        for a in &self.program_args {
            e.str(a).map_err(too_big)?;
        }
        for part in values {
            // `Call` has checked these.
            e.u32(u32::try_from(part.len()).map_err(|_| too_big(CantSend::TooBig))?);
        }
        let len = e.buf.len() + values.iter().map(|part| part.len()).sum::<usize>();
        // Joins the small writes; a big one goes straight through.
        let mut w = io::BufWriter::new(w);
        w.write_all(&(len as u64).to_le_bytes())?;
        w.write_all(&e.buf)?;
        for part in values {
            w.write_all(part)?;
        }
        w.flush()
    }

    /// Reads a request, without its length.
    pub fn decode(buf: &'a [u8]) -> DResult<Request<'a>> {
        let mut d = Dec::new(buf);
        if d.take(MAGIC.len())? != MAGIC {
            return Err("not a flock worker request".into());
        }
        let pod_id = d.u64()?;
        let trace = d.u8()? != 0;
        let repl = d.u8()? != 0;
        let strings = |d: &mut Dec| -> DResult<Vec<String>> {
            let n = d.count()?;
            let mut out = Vec::with_capacity(room(n));
            for _ in 0..n {
                out.push(d.str()?);
            }
            Ok(out)
        };
        let n = d.count()?;
        let mut sources = Vec::with_capacity(room(n));
        for _ in 0..n {
            sources.push((d.u8()? != 0, d.str()?.into()));
        }
        let span = d.span()?;
        let program_args = strings(&mut d)?;
        let [globals, callee, args] = [d.u32()?, d.u32()?, d.u32()?].map(|n| n as usize);
        Ok(Request {
            pod_id,
            trace,
            repl,
            sources,
            globals: d.take(globals)?.into(),
            callee: d.take(callee)?.into(),
            args: d.take(args)?.into(),
            span,
            program_args,
        })
    }
}

fn write_values(e: &mut Enc, values: &[Value]) -> EResult {
    e.length(values.len(), 1)?;
    values.iter().try_for_each(|v| encode_value(e, v))
}

/// Encode a list of values (arguments).
pub fn encode_values(values: &[Value]) -> Result<Vec<u8>, CantSend> {
    let mut e = Enc::default();
    write_values(&mut e, values)?;
    Ok(e.buf)
}

/// Encode the globals `reached`, and those reached from their values, but
/// not those in `kept`: how many, then each one's slot and value. One that
/// can't be sent (it holds a future, a mailbox or a `Shared`) becomes `Unsent`.
fn encode_globals(
    globals: &[Value],
    mut reached: Reached,
    kept: &Kept,
) -> Result<NewGlobals, CantSend> {
    let mut buf = 0u32.to_le_bytes().to_vec(); // the count, set below
    let mut count = 0u32;
    let mut keep = Vec::new();
    let mut forget = Vec::new();
    while let Some(slot) = reached.next_slot() {
        // A lambda can outlive its constants: in the REPL, a variable may
        // still hold one from an entry that failed.
        let Some(v) = globals.get(slot as usize) else {
            continue;
        };
        let has_value = !matches!(v, Value::Uninit | Value::Unsent | Value::NotUsed);
        // The worker has it, but maybe not everything it can use: that may
        // have had no value yet. (A call can also be older than the last one
        // the worker ran, from before this one had its value.)
        if let (true, Some(uses)) = (has_value, kept.slots.get(&slot)) {
            reached.add_slots(uses);
            continue;
        }
        // A function's own slot: the worker has it from the source.
        if let Value::Func(c) = v {
            if c.def.name.is_some() && c.def.global == slot {
                reached.add_fn(&c.def);
                continue;
            }
        }
        let mut e = Enc {
            buf,
            reached: Reached::default(),
        };
        e.u32(slot);
        let start = e.buf.len();
        match encode_value(&mut e, v) {
            Ok(()) => {
                let uses = e.reached.into_slots();
                reached.add_slots(&uses);
                if has_value {
                    keep.push((slot, uses));
                } else {
                    forget.push(slot);
                }
            }
            Err(CantSend::Future | CantSend::Mailbox | CantSend::Shared) => {
                e.buf.truncate(start); // what was written before the failure
                e.u8(T_UNSENT);
            }
            Err(c) => return Err(c),
        }
        buf = e.buf;
        count += 1;
    }
    buf[..4].copy_from_slice(&count.to_le_bytes());
    Ok(NewGlobals {
        bytes: buf,
        keep,
        forget,
    })
}

/// The slots and values written by `encode_globals`.
pub fn decode_globals(buf: &[u8], defs: &Defs) -> DResult<Vec<(u32, Value)>> {
    let mut d = Dec::new(buf);
    let n = d.count()?;
    let mut out = Vec::with_capacity(room(n));
    for _ in 0..n {
        out.push((d.u32()?, decode_value(&mut d, defs)?));
    }
    Ok(out)
}

pub fn decode_values(buf: &[u8], defs: &Defs) -> DResult<Vec<Value>> {
    let mut d = Dec::new(buf);
    let n = d.count()?;
    let mut out = Vec::with_capacity(room(n));
    for _ in 0..n {
        out.push(decode_value(&mut d, defs)?);
    }
    Ok(out)
}

// ---------- frames ----------

pub const F_OUTPUT: u8 = b'O';
/// Output that isn't a whole line yet (`io.print("a")`): written as it is.
pub const F_PARTIAL: u8 = b'P';
pub const F_RESULT: u8 = b'R';
/// The call is about to run. Without it, a worker that ended hasn't run any
/// of it, so the call can be given to another one.
pub const F_STARTED: u8 = b'S';

pub fn write_frame(w: &mut dyn Write, tag: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() as u64 > max_size() {
        let m = CantSend::TooBig.message("this output of an isolated pod is");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, m));
    }
    let mut head = [0u8; 5];
    head[0] = tag;
    head[1..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    w.write_all(&head)?;
    w.write_all(payload)?;
    w.flush()
}

/// Reads the `n` bytes of a message, or fails if there are fewer. A wrong
/// `n` doesn't set aside memory for bytes that never come.
pub fn read_message(r: &mut dyn Read, n: u64) -> io::Result<Vec<u8>> {
    let mut message = Vec::with_capacity(n.min(1 << 20) as usize);
    r.take(n).read_to_end(&mut message)?;
    if message.len() as u64 != n {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(message)
}

/// Read one frame; `None` at end of stream.
pub fn read_frame(r: &mut dyn Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(head[1..].try_into().expect("4 bytes"));
    Ok(Some((head[0], read_message(r, n.into())?)))
}

/// A result that can't be sent becomes an error that says why.
/// (`span`: the call.)
pub fn encode_result(r: &Result<Value, FlockError>, span: Span) -> Vec<u8> {
    let mut e = Enc::default();
    let (sent, what) = match r {
        Ok(v) => {
            e.u8(1);
            (encode_value(&mut e, v), "this isolated pod's result is")
        }
        Err(err) => {
            e.u8(0);
            (
                encode_error(&mut e, err),
                "this isolated pod's error message is",
            )
        }
    };
    if let Err(c) = sent {
        e.buf.clear(); // what was written before the failure
        e.u8(0);
        let err = FlockError::runtime(c.message(what), span);
        encode_error(&mut e, &err).expect("a short message fits");
    }
    e.buf
}

pub fn decode_result(buf: &[u8], defs: &Defs) -> DResult<Result<Value, FlockError>> {
    let mut d = Dec::new(buf);
    Ok(if d.u8()? == 1 {
        Ok(decode_value(&mut d, defs)?)
    } else {
        Err(decode_error(&mut d)?)
    })
}

/// Sends output, in several frames if it's too large for one.
fn write_output(w: &mut dyn Write, tag: u8, mut text: &[u8]) -> io::Result<()> {
    let max = usize::try_from(max_size()).unwrap_or(usize::MAX);
    while text.len() > max {
        let (piece, rest) = text.split_at(max);
        write_frame(w, F_PARTIAL, piece)?;
        text = rest;
    }
    write_frame(w, tag, text)
}

/// A `Write` that sends each complete line as an `O` frame. Used as the
/// worker's output, so `show` inside an isolated pod reaches the parent.
pub struct LineFramer<W: Write + Send> {
    pub out: Arc<std::sync::Mutex<W>>,
    pending: Vec<u8>,
}

impl<W: Write + Send> LineFramer<W> {
    pub fn new(out: Arc<std::sync::Mutex<W>>) -> Self {
        LineFramer {
            out,
            pending: Vec::new(),
        }
    }
}

impl<W: Write + Send> Write for LineFramer<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(data);
        while let Some(i) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=i).collect();
            let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
            write_output(&mut *out, F_OUTPUT, &line[..line.len() - 1])?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
            write_output(&mut *out, F_PARTIAL, &line)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// The most bytes in one part of a message in this test.
        static MAX: Cell<u64> = const { Cell::new(u32::MAX as u64) };
    }

    pub fn max_size() -> u64 {
        MAX.get()
    }

    #[test]
    fn plain_values_round_trip() {
        let v = Value::array(vec![
            Value::Int(-7),
            Value::Float(2.5),
            Value::F32(0.1),
            Value::Bool(true),
            Value::str("héllo"),
            Value::Range(3, 9),
            Value::array(vec![]),
            Value::Unit,
        ]);
        let mut e = Enc::default();
        encode_value(&mut e, &v).unwrap();
        let back = decode_value(&mut Dec::new(&e.buf), &Defs::default()).unwrap();
        assert!(back.equals(&v));
    }

    #[test]
    fn long_output_is_sent_in_pieces() {
        MAX.set(4);
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut w = LineFramer::new(sent.clone());
        w.write_all(b"0123456789\nabcde").unwrap();
        w.flush().unwrap();
        let sent = sent.lock().unwrap().clone();
        let mut r = &sent[..];
        let mut frames = Vec::new();
        while let Some((tag, text)) = read_frame(&mut r).unwrap() {
            frames.push((tag as char, String::from_utf8(text).unwrap()));
        }
        let frames: Vec<_> = frames.iter().map(|(t, s)| (*t, &s[..])).collect();
        assert_eq!(
            frames,
            [
                ('P', "0123"),
                ('P', "4567"),
                ('O', "89"),
                ('P', "abcd"),
                ('P', "e")
            ]
        );
    }

    #[test]
    fn errors_round_trip() {
        let mut err = FlockError::runtime("division by zero", Span::new(3, 9, 1));
        err.notes.push("inside a pod".into());
        let mut e = Enc::default();
        encode_error(&mut e, &err).unwrap();
        let back = decode_error(&mut Dec::new(&e.buf)).unwrap();
        assert_eq!(back.message, err.message);
        assert_eq!(back.span, err.span);
        assert_eq!(back.notes, err.notes);
    }

    #[test]
    fn frames_and_requests() {
        let mut buf = Vec::new();
        write_frame(&mut buf, F_OUTPUT, b"line").unwrap();
        write_frame(&mut buf, F_RESULT, b"").unwrap();
        let mut r = &buf[..];
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Some((F_OUTPUT, b"line".to_vec()))
        );
        assert_eq!(read_frame(&mut r).unwrap(), Some((F_RESULT, vec![])));
        assert_eq!(read_frame(&mut r).unwrap(), None);

        let req = Request {
            pod_id: 4,
            trace: true,
            repl: false,
            sources: vec![(false, "show(1)".into()), (true, "1 % 0".into())],
            globals: vec![1, 2].into(),
            callee: vec![3].into(),
            args: vec![].into(),
            span: Span::new(2, 5, 3),
            program_args: vec!["a".into(), "b c".into()],
        };
        let mut sent = Vec::new();
        req.write_to(&mut sent).unwrap();
        let (len, message) = sent.split_at(8);
        assert_eq!(len, (message.len() as u64).to_le_bytes());
        let back = Request::decode(message).unwrap();
        assert_eq!(back.pod_id, 4);
        assert_eq!(back.program_args, req.program_args);
        assert_eq!(back.sources, req.sources);
        assert_eq!(*back.globals, [1, 2]);
        assert_eq!(*back.callee, [3]);
        assert!(back.args.is_empty());
        assert_eq!(back.span, Span::new(2, 5, 3));
    }

    fn encoded(v: &Value) -> Vec<u8> {
        let mut e = Enc::default();
        encode_value(&mut e, v).unwrap();
        e.buf
    }

    fn decoded(bytes: &[u8]) -> DResult<Value> {
        decode_value(&mut Dec::new(bytes), &Defs::default())
    }

    fn ints(xs: &[i64]) -> Value {
        Value::Array(Array::from(xs.to_vec()))
    }

    // One tag for the array, not one per element (which took 9 bytes for
    // an int or a float and 5 for an f32).
    #[test]
    fn numbers_are_sent_as_one_block() {
        let f32s: Vec<f32> = (0..1000).map(|i| i as f32).collect();
        let floats: Vec<f64> = (0..1000).map(f64::from).collect();
        for (array, size) in [
            (ints(&(0..1000).collect::<Vec<_>>()), 8),
            (Value::Array(floats.into()), 8),
            (Value::Array(f32s.into()), 4),
        ] {
            let len = encoded(&array).len();
            assert_eq!(len, 5 + 1000 * size);
            // The same for arrays inside other values.
            let nested = Value::Tuple(Arc::new(vec![Value::array(vec![array.clone(); 3])]));
            assert_eq!(encoded(&nested).len(), 5 + 5 + 3 * len);
        }
    }

    // Every bit arrives, and the array is stored as plain numbers again.
    #[test]
    fn blocks_round_trip_exactly() {
        let xs = [0, 1, -1, 256, i64::MIN, i64::MAX];
        let Ok(Value::Array(a)) = decoded(&encoded(&ints(&xs))) else {
            panic!("an array")
        };
        assert!(matches!(a.view(), View::Int(ys) if ys == xs));

        // A NaN with extra bits set, both zeros, and the extremes.
        let bits = [0x7ff8_0000_dead_beef, 0xfff8_0000_0000_0001, 1 << 63, 0, 1];
        let xs = bits.into_iter().map(f64::from_bits);
        let xs: Vec<f64> = xs.chain([f64::INFINITY, -f64::INFINITY, 1.5]).collect();
        let Ok(Value::Array(a)) = decoded(&encoded(&Value::Array(xs.clone().into()))) else {
            panic!("an array")
        };
        let View::Float(ys) = a.view() else {
            panic!("floats")
        };
        let bits = |xs: &[f64]| xs.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(ys), bits(&xs));

        let bits = [0x7fc0_beef, 0xffc0_0001, 1 << 31, 0, 1];
        let xs = bits.into_iter().map(f32::from_bits);
        let xs: Vec<f32> = xs.chain([f32::INFINITY, -f32::INFINITY, 0.1]).collect();
        let Ok(Value::Array(a)) = decoded(&encoded(&Value::Array(xs.clone().into()))) else {
            panic!("an array")
        };
        let View::F32(ys) = a.view() else {
            panic!("f32s")
        };
        let bits = |xs: &[f32]| xs.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(ys), bits(&xs));
    }

    /// Arrays of every kind, nested and empty ones, next to other values.
    fn mixed() -> Value {
        Value::array(vec![
            ints(&[1, 2, 3]),
            Value::array(vec![ints(&[4]), ints(&[]), ints(&[5, 6])]),
            Value::Tuple(Arc::new(vec![
                Value::Array(vec![0.5, -0.0].into()),
                Value::Array(vec![0.5f32].into()),
            ])),
            Value::array(vec![Value::str("a"), Value::str("b")]),
            Value::array(vec![]),
            Value::Bool(true),
        ])
    }

    #[test]
    fn nested_and_empty_arrays_round_trip() {
        let back = decoded(&encoded(&mixed())).unwrap();
        assert_eq!(back.repr(), mixed().repr());
        assert!(back.equals(&mixed()));
        assert_eq!(encoded(&ints(&[])), [T_ARRAY, 0, 0, 0, 0]);
    }

    #[test]
    fn a_message_cut_short_is_an_error() {
        let bytes = encoded(&mixed());
        for n in 0..bytes.len() {
            assert!(decoded(&bytes[..n]).is_err(), "cut to {n} bytes");
        }
    }

    // What fails halfway leaves nothing behind.
    #[test]
    fn a_value_that_cant_be_sent_is_unsent() {
        let cell = crate::value::FutureCell::new(
            1,
            crate::ast::PodKind::Thread,
            Span::new(1, 1, 1),
            "f".into(),
        );
        let future = Value::Future(Arc::new(cell));
        let half = Value::Tuple(Arc::new(vec![ints(&[1, 2]), future]));
        let values = [Value::Int(1), half.clone(), Value::Int(2)];
        assert_eq!(encode_values(&values), Err(CantSend::Future));
        let sent = encode_globals(&values, Reached::of_slots(0..3), &Kept::default()).unwrap();
        assert_eq!(sent.keep.len(), 2); // `Unsent` isn't kept
        let back = decode_globals(&sent.bytes, &Defs::default()).unwrap();
        assert!(matches!(
            back[..],
            [(0, Value::Int(1)), (1, Value::Unsent), (2, Value::Int(2))]
        ));
        let result = decode_result(
            &encode_result(&Ok(half), Span::new(1, 1, 1)),
            &Defs::default(),
        );
        assert!(result.unwrap().is_err());
    }

    // #73: lengths are 32-bit. One that doesn't fit was cut off, and the
    // other side said "message ended early".
    #[test]
    fn a_length_that_doesnt_fit_is_an_error() {
        let ok = Enc::default().length(u32::MAX as usize - 4, 1);
        assert_eq!(ok, Ok(()));
        for (n, size) in [
            (u32::MAX as usize - 3, 1),
            (1 << 32, 1),
            (1 << 29, 8), // 4 GB of ints
            (1 << 30, 4),
            (usize::MAX, 8),
        ] {
            let mut e = Enc::default();
            assert_eq!(e.length(n, size), Err(CantSend::TooBig), "{n} x {size}");
            assert!(e.buf.is_empty());
        }
    }

    // #73, for every part of a message, with a limit of 100 bytes instead
    // of 4 GB.
    #[test]
    fn a_part_that_is_too_big_is_an_error() {
        MAX.set(100);
        let f32s = Value::Array(vec![0.5f32; 30].into());
        let text = Value::str(&"x".repeat(101));
        // No single length is over 100 here.
        let many = Value::array(vec![Value::Bool(true); 60]);
        for big in [ints(&[1; 20]), f32s, text, many] {
            assert_eq!(
                encode_values(std::slice::from_ref(&big)),
                Err(CantSend::TooBig)
            );
            let sent = encode_result(&Ok(big), Span::new(7, 3, 1));
            let Ok(Err(e)) = decode_result(&sent, &Defs::default()) else {
                panic!("an error")
            };
            assert_eq!(
                e.message,
                "this isolated pod's result is too big to send: more than 4 GB"
            );
            assert_eq!((e.span.line, e.span.col), (7, 3), "where the call is");
        }
        let error = FlockError::runtime("x".repeat(101), Span::new(1, 1, 1));
        let sent = encode_result(&Err(error), Span::new(7, 3, 1));
        let Ok(Err(e)) = decode_result(&sent, &Defs::default()) else {
            panic!("an error")
        };
        assert!(
            e.message.contains("error message is too big"),
            "{}",
            e.message
        );

        let mut frame = Vec::new();
        assert!(write_frame(&mut frame, F_RESULT, &[0; 100]).is_ok());
        let e = write_frame(&mut frame, F_RESULT, &[0; 101]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(frame.len(), 5 + 100);
    }

    #[test]
    fn a_request_that_is_too_big_says_which_part() {
        MAX.set(100);
        let source = "let XS = [1]\n() => XS\n";
        let mut program = crate::parser::parse(crate::lexer::lex(source).unwrap()).unwrap();
        crate::check::Checker::new(true)
            .check_program(&mut program)
            .unwrap();
        let mut defs = Defs::default();
        defs.add_program(&program);
        let def = defs.lambdas.values().next().unwrap().clone();
        let slot = def.globals_used()[0];
        let lambda = |captured| {
            Value::Func(Arc::new(Closure {
                def: def.clone(),
                captured,
            }))
        };
        let mut globals = vec![Value::Unit; slot as usize + 1];
        let big = || ints(&[1; 20]);

        let call = |f: &Value| Call::new(1, Span::new(1, 1, 1), f);
        assert_eq!(
            call(&lambda(vec![(0, big())])).err().unwrap(),
            "the function this isolated pod runs, with the values it captured, is too big to send: more than 4 GB"
        );
        let mut call = call(&lambda(vec![])).unwrap();
        assert_eq!(
            call.set_args(&[big()]).unwrap_err(),
            "the arguments of this isolated pod are too big to send: more than 4 GB"
        );
        let mut call = Call::new(1, Span::new(1, 1, 1), &lambda(vec![])).unwrap();
        call.set_args(&[]).unwrap();
        assert!(call.globals(&globals, &Kept::default()).is_ok());
        globals[slot as usize] = big();
        assert_eq!(
            call.globals(&globals, &Kept::default()).err().unwrap(),
            "the top-level constants this isolated pod uses are too big to send: more than 4 GB"
        );

        let mut req = Request::new(&call, &[]);
        req.sources = vec![(false, "x".repeat(101).into())];
        let mut sent = Vec::new();
        let e = req.write_to(&mut sent).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(sent.is_empty());
    }
}
