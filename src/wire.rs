//! The bytes exchanged with an isolated pod's process.
//!
//! The parent starts `flock __worker`, writes one [`Request`] to its stdin
//! (prefixed with its length as a little-endian `u64`), keeps stdin open
//! while the pod runs (if the parent dies, the worker sees end-of-input and
//! stops), and reads frames from its stdout:
//!
//! - `O` + text: one line printed by `show` inside the pod;
//! - `R` + result: the call's value or error (always the last frame).
//!
//! If the process ends without an `R` frame, it crashed or exited.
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
//! there before any memory is set aside for it.

use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::sync::Arc;

use crate::array::{Array, View};
use crate::ast::Defs;
use crate::error::{ErrorKind, FlockError, Span};
use crate::value::{Closure, StructValue, Value};

const MAGIC: &[u8; 5] = b"FLKW1";

// ---------- low-level encoding ----------

#[derive(Default)]
pub struct Enc {
    pub buf: Vec<u8>,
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
    pub fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
    }
    pub fn span(&mut self, s: Span) {
        self.u32(s.line as u32);
        self.u32(s.col as u32);
        self.u32(s.len as u32);
    }
    /// Many numbers as one block, each turned into its `N` bytes.
    fn block<T: Copy, const N: usize>(&mut self, xs: &[T], bytes: impl Fn(T) -> [u8; N]) {
        self.buf.reserve(xs.len() * N);
        self.buf.extend(xs.iter().flat_map(|x| bytes(*x)));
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
    /// A block of numbers written by `Enc::block`, after its length.
    fn block<T, const N: usize>(&mut self, number: impl Fn([u8; N]) -> T) -> DResult<Vec<T>> {
        let n = self.u32()? as usize;
        let size = n.checked_mul(N).ok_or("message ended early")?;
        Ok(self
            .take(size)?
            .chunks_exact(N)
            .map(|x| number(x.try_into().expect("N bytes")))
            .collect())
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

/// Encode a value. Fails for futures, which only make sense in the
/// process that started the pod. Nested values go through a work list, not
/// recursion, so a list millions of links long can be sent.
pub fn encode_value(e: &mut Enc, v: &Value) -> Result<(), String> {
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
                e.str(s);
            }
            Value::Array(items) => {
                e.u8(match items.view() {
                    View::Values(_) => T_ARRAY,
                    View::Int(_) => T_INTS,
                    View::Float(_) => T_FLOATS,
                    View::F32(_) => T_F32S,
                });
                e.u32(items.len() as u32);
                match items.view() {
                    View::Values(items) => work.extend(items.iter().rev().map(Item::Value)),
                    View::Int(xs) => e.block(xs, i64::to_le_bytes),
                    View::Float(xs) => e.block(xs, f64::to_le_bytes),
                    View::F32(xs) => e.block(xs, f32::to_le_bytes),
                }
            }
            Value::Map(m) => {
                e.u8(T_MAP);
                e.u32(m.len() as u32);
                for (k, v) in m.iter().rev() {
                    work.push(Item::Value(v));
                    work.push(Item::Value(&k.0));
                }
            }
            Value::Set(set) => {
                e.u8(T_SET);
                e.u32(set.len() as u32);
                work.extend(set.iter().rev().map(|k| Item::Value(&k.0)));
            }
            Value::Tuple(items) => {
                e.u8(T_TUPLE);
                e.u32(items.len() as u32);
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
                e.u32(s.fields.len() as u32);
                work.extend(s.fields.iter().rev().map(Item::Value));
            }
            Value::Enum(v) => {
                e.u8(T_ENUM);
                e.u32(v.layout.enum_id);
                e.u32(v.layout.index);
                work.extend(v.fields.iter().rev().map(Item::Value));
            }
            Value::Func(c) => {
                if c.def.name.is_some() {
                    e.u8(T_FN);
                    e.u32(c.def.global);
                } else {
                    e.u8(T_LAMBDA);
                    e.u32(c.def.lambda_id);
                    e.u32(c.captured.len() as u32);
                    for (slot, v) in c.captured.iter().rev() {
                        work.push(Item::Value(v));
                        work.push(Item::Slot(*slot));
                    }
                }
            }
            Value::Builtin(name) => {
                e.u8(T_BUILTIN);
                e.str(name);
            }
            Value::Uninit => e.u8(T_UNINIT),
            Value::Unsent => e.u8(T_UNSENT),
            Value::Future(_) => {
                return Err(
                    "a future can't be sent to or from an isolated pod (await it first)".into(),
                )
            }
        }
    }
    Ok(())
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
                let b = crate::check::BUILTINS
                    .iter()
                    .find(|b| **b == name)
                    .ok_or("unknown built-in")?;
                Next::Done(Value::Builtin(b))
            }
            T_UNINIT => Next::Done(Value::Uninit),
            T_UNSENT => Next::Done(Value::Unsent),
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

pub fn encode_error(e: &mut Enc, err: &FlockError) {
    e.u8(match err.kind {
        ErrorKind::Syntax => 0,
        ErrorKind::Check => 1,
        ErrorKind::Runtime => 2,
    });
    e.str(&err.message);
    e.span(err.span);
    e.u32(err.notes.len() as u32);
    for n in &err.notes {
        e.str(n);
    }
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

/// Everything a worker process needs to run one call.
///
/// The values are already encoded; the worker reads them where they are in
/// the message, without copying them out.
pub struct Request<'a> {
    pub pod_id: u64,
    pub trace: bool,
    /// The program, as the parent checked it: one source for a file, every
    /// accepted entry for the REPL.
    pub repl: bool,
    pub sources: Vec<String>,
    /// Global slots (functions are skipped and rebuilt from the source).
    pub globals: Cow<'a, [u8]>,
    pub callee: Cow<'a, [u8]>,
    pub args: Cow<'a, [u8]>,
    pub span: Span,
    /// `env.args()`: the words after the file in `flock run`.
    pub program_args: Vec<String>,
}

impl<'a> Request<'a> {
    /// Writes the request, after its length. The encoded values go straight
    /// to `w`, not through another copy of the whole message.
    pub fn write_to(&self, w: &mut dyn Write) -> io::Result<()> {
        let values = [&self.globals, &self.callee, &self.args];
        let mut e = Enc::default();
        e.buf.extend_from_slice(MAGIC);
        e.u64(self.pod_id);
        e.u8(self.trace as u8);
        e.u8(self.repl as u8);
        e.u32(self.sources.len() as u32);
        for s in &self.sources {
            e.str(s);
        }
        e.span(self.span);
        e.u32(self.program_args.len() as u32);
        for a in &self.program_args {
            e.str(a);
        }
        for part in values {
            e.u32(part.len() as u32);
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
        let sources = strings(&mut d)?;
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

/// Encode a list of values (globals or arguments). For globals, values
/// that can't be sent (futures) become `Unsent` instead of failing.
pub fn encode_values(values: &[Value], lenient: bool) -> Result<Vec<u8>, String> {
    let mut e = Enc::default();
    e.u32(values.len() as u32);
    for v in values {
        let start = e.buf.len();
        match encode_value(&mut e, v) {
            Ok(()) => {}
            Err(_) if lenient => {
                e.buf.truncate(start); // what was written before the failure
                e.u8(T_UNSENT);
            }
            Err(m) => return Err(m),
        }
    }
    Ok(e.buf)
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

pub fn write_frame(w: &mut dyn Write, tag: u8, payload: &[u8]) -> io::Result<()> {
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

pub fn encode_result(r: &Result<Value, FlockError>) -> Vec<u8> {
    let mut e = Enc::default();
    match r {
        Ok(v) => {
            e.u8(1);
            if let Err(m) = encode_value(&mut e, v) {
                e.buf.clear(); // what was written before the failure
                e.u8(0);
                encode_error(&mut e, &FlockError::runtime(m, Span::new(1, 1, 1)));
            }
        }
        Err(err) => {
            e.u8(0);
            encode_error(&mut e, err);
        }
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
            write_frame(&mut *out, F_OUTPUT, &line[..line.len() - 1])?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
            write_frame(&mut *out, F_PARTIAL, &line)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn errors_round_trip() {
        let mut err = FlockError::runtime("division by zero", Span::new(3, 9, 1));
        err.notes.push("inside a pod".into());
        let mut e = Enc::default();
        encode_error(&mut e, &err);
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
            sources: vec!["show(1)".into()],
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
        assert!(encode_values(&values, false).is_err());
        let sent = encode_values(&values, true).unwrap();
        let back = decode_values(&sent, &Defs::default()).unwrap();
        assert!(matches!(
            back[..],
            [Value::Int(1), Value::Unsent, Value::Int(2)]
        ));
        let result = decode_result(&encode_result(&Ok(half)), &Defs::default());
        assert!(result.unwrap().is_err());
    }
}
