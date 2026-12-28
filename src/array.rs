//! The array value, `[T]`.
//!
//! An array of ints, floats or f32s stores the plain numbers (8, 8 and 4
//! bytes each); any other array stores `Value`s (32 bytes each). How the
//! elements are stored is private to this module: the rest of the runtime
//! reads elements as `Value`s, or asks for a [`View`] to work on the
//! numbers directly.
//!
//! **The rule:** the storage follows the elements. An array whose elements
//! are all ints is stored as ints, and so on. The checker guarantees that
//! an `[int]` holds only ints, so the first element decides. An empty array
//! has no element to go by: it's stored as `Value`s until the first `push`.
//!
//! An array behaves as if copied: cloning one shares its elements, and
//! changing one copies them first unless this is the only reference.
//!
//! `FLOCK_ARRAYS=boxed` stores every array as `Value`s. The tests run every
//! program both ways: the output must be the same.

use std::cmp::Ordering;
use std::ops::Range;
use std::sync::{Arc, OnceLock, Weak};

use crate::value::Value;

#[derive(Clone)]
pub struct Array(Store);

#[derive(Clone)]
enum Store {
    Values(Arc<Vec<Value>>),
    Int(Arc<Vec<i64>>),
    Float(Arc<Vec<f64>>),
    F32(Arc<Vec<f32>>),
}

/// An array's elements as they're stored.
pub enum View<'a> {
    Values(&'a [Value]),
    Int(&'a [i64]),
    Float(&'a [f64]),
    F32(&'a [f32]),
}

/// Runs the same code on whichever `Vec` the storage holds.
macro_rules! each {
    ($store:expr, $v:ident => $body:expr) => {
        match $store {
            Store::Values($v) => $body,
            Store::Int($v) => $body,
            Store::Float($v) => $body,
            Store::F32($v) => $body,
        }
    };
}

/// Is `FLOCK_ARRAYS=boxed` set?
fn boxed() -> bool {
    static BOXED: OnceLock<bool> = OnceLock::new();
    *BOXED.get_or_init(|| std::env::var("FLOCK_ARRAYS").is_ok_and(|v| v == "boxed"))
}

impl Array {
    pub fn new(items: Vec<Value>) -> Array {
        match items.first() {
            Some(Value::Int(_) | Value::Float(_) | Value::F32(_)) if !boxed() => {
                items.into_iter().collect()
            }
            _ => Array::of_values(items),
        }
    }

    fn of_values(items: Vec<Value>) -> Array {
        Array(Store::Values(Arc::new(items)))
    }

    /// `n` copies of `v`.
    pub fn repeat(v: Value, n: usize) -> Array {
        match v {
            Value::Int(x) if n > 0 && !boxed() => Array(Store::Int(Arc::new(vec![x; n]))),
            Value::Float(x) if n > 0 && !boxed() => Array(Store::Float(Arc::new(vec![x; n]))),
            Value::F32(x) if n > 0 && !boxed() => Array(Store::F32(Arc::new(vec![x; n]))),
            v => Array::of_values(vec![v; n]),
        }
    }

    pub fn len(&self) -> usize {
        each!(&self.0, v => v.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn view(&self) -> View<'_> {
        match &self.0 {
            Store::Values(v) => View::Values(v),
            Store::Int(v) => View::Int(v),
            Store::Float(v) => View::Float(v),
            Store::F32(v) => View::F32(v),
        }
    }

    /// Element `i`. Panics if it's out of bounds: check the index first.
    pub fn get(&self, i: usize) -> Value {
        match &self.0 {
            Store::Values(v) => v[i].clone(),
            Store::Int(v) => Value::Int(v[i]),
            Store::Float(v) => Value::Float(v[i]),
            Store::F32(v) => Value::F32(v[i]),
        }
    }

    pub fn first(&self) -> Option<Value> {
        (!self.is_empty()).then(|| self.get(0))
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = Value> + ExactSizeIterator + '_ {
        (0..self.len()).map(|i| self.get(i))
    }

    /// The elements as a `Vec` of values, without copying them if they're
    /// stored that way and this is the only reference to the array.
    pub fn into_vec(self) -> Vec<Value> {
        match self.0 {
            Store::Values(v) => Arc::unwrap_or_clone(v),
            _ => self.iter().collect(),
        }
    }

    /// The elements, if this is the only reference to the array and they
    /// can hold other values (numbers can't). For freeing nested values.
    pub fn into_nested(self) -> Option<Vec<Value>> {
        match self.0 {
            Store::Values(v) => Arc::into_inner(v),
            _ => None,
        }
    }

    /// Element `i` in place, ready to change (copy-on-write), or `None` if
    /// the array stores plain numbers: there's no `Value` to point at, so
    /// change those with [`Array::set`]. Panics if it's out of bounds:
    /// check the index first.
    pub fn value_mut(&mut self, i: usize) -> Option<&mut Value> {
        match &mut self.0 {
            Store::Values(v) => Some(&mut Arc::make_mut(v)[i]),
            _ => None,
        }
    }

    /// Changes element `i` (copy-on-write). Panics if it's out of bounds:
    /// check the index first.
    pub fn set(&mut self, i: usize, x: Value) {
        match (&mut self.0, x) {
            (Store::Int(v), Value::Int(x)) => Arc::make_mut(v)[i] = x,
            (Store::Float(v), Value::Float(x)) => Arc::make_mut(v)[i] = x,
            (Store::F32(v), Value::F32(x)) => Arc::make_mut(v)[i] = x,
            (_, x) => self.values_mut()[i] = x,
        }
    }

    /// Adds `x` at the end: in place if this is the only reference,
    /// otherwise onto a copy.
    pub fn push(&mut self, x: Value) {
        if self.is_empty() {
            // The first element picks the storage.
            *self = Array::repeat(x, 1);
            return;
        }
        match (&mut self.0, x) {
            (Store::Int(v), Value::Int(x)) => Arc::make_mut(v).push(x),
            (Store::Float(v), Value::Float(x)) => Arc::make_mut(v).push(x),
            (Store::F32(v), Value::F32(x)) => Arc::make_mut(v).push(x),
            (_, x) => self.values_mut().push(x),
        }
    }

    /// Adds all of `other`'s elements at the end, like `push`.
    pub fn extend(&mut self, other: &Array) {
        if self.is_empty() {
            *self = other.clone();
            return;
        }
        /// In place if possible, else into a new `Vec` with room for both
        /// (copying `v` first and growing it after would copy it twice).
        fn join<T: Clone>(v: &mut Arc<Vec<T>>, w: &[T]) {
            match Arc::get_mut(v) {
                Some(v) => v.extend_from_slice(w),
                None => {
                    let mut both = Vec::with_capacity(v.len() + w.len());
                    both.extend_from_slice(v);
                    both.extend_from_slice(w);
                    *v = Arc::new(both);
                }
            }
        }
        match (&mut self.0, &other.0) {
            (Store::Int(v), Store::Int(w)) => join(v, w),
            (Store::Float(v), Store::Float(w)) => join(v, w),
            (Store::F32(v), Store::F32(w)) => join(v, w),
            (Store::Values(v), Store::Values(w)) => join(v, w),
            _ => other.iter().for_each(|x| self.push(x)),
        }
    }

    /// The elements as `Value`s, ready to change. An array of numbers is
    /// switched to storing `Value`s first: only for an element of another
    /// type, which the checker rules out.
    fn values_mut(&mut self) -> &mut Vec<Value> {
        if !matches!(self.0, Store::Values(_)) {
            self.0 = Store::Values(Arc::new(self.iter().collect()));
        }
        match &mut self.0 {
            Store::Values(v) => Arc::make_mut(v),
            _ => unreachable!("just switched"),
        }
    }

    /// A new array with the elements in `range`. Panics if it's out of
    /// bounds.
    pub fn slice(&self, range: Range<usize>) -> Array {
        Array(match &self.0 {
            _ if range.is_empty() => Store::Values(Arc::default()),
            Store::Values(v) => Store::Values(Arc::new(v[range].to_vec())),
            Store::Int(v) => Store::Int(Arc::new(v[range].to_vec())),
            Store::Float(v) => Store::Float(Arc::new(v[range].to_vec())),
            Store::F32(v) => Store::F32(Arc::new(v[range].to_vec())),
        })
    }

    /// The elements in arrays of `n` (the last one may be shorter). Panics
    /// if `n` is 0.
    pub fn chunks(&self, n: usize) -> Array {
        fn split<T: Clone>(v: &[T], n: usize, store: fn(Arc<Vec<T>>) -> Store) -> Vec<Value> {
            v.chunks(n)
                .map(|c| Value::Array(Array(store(Arc::new(c.to_vec())))))
                .collect()
        }
        Array::of_values(match &self.0 {
            Store::Values(v) => split(v, n, Store::Values),
            Store::Int(v) => split(v, n, Store::Int),
            Store::Float(v) => split(v, n, Store::Float),
            Store::F32(v) => split(v, n, Store::F32),
        })
    }

    /// The elements of the arrays in this one, in one array.
    pub fn flattened(&self) -> Array {
        /// Joins the parts into one `Vec` of the right size, or `None` if
        /// `slice` can't read one of them.
        fn join<'a, T: Clone + 'a>(
            parts: &[&'a Array],
            slice: impl Fn(&'a Store) -> Option<&'a [T]>,
        ) -> Option<Arc<Vec<T>>> {
            let mut out = Vec::with_capacity(parts.iter().map(|a| a.len()).sum());
            for a in parts {
                out.extend_from_slice(slice(&a.0)?);
            }
            Some(Arc::new(out))
        }
        let Store::Values(arrays) = &self.0 else {
            return self.clone(); // no arrays inside
        };
        // Empty arrays store `Value`s whatever their type, so leave them out.
        let parts: Vec<&Array> = arrays
            .iter()
            .filter_map(|v| match v {
                Value::Array(a) if !a.is_empty() => Some(a),
                _ => None,
            })
            .collect();
        let Some(first) = parts.first() else {
            return Array::of_values(Vec::new());
        };
        // All the parts have the same type, so the first one's storage.
        let joined = match &first.0 {
            Store::Values(_) => join(&parts, |s| match s {
                Store::Values(v) => Some(&v[..]),
                _ => None,
            })
            .map(Store::Values),
            Store::Int(_) => join(&parts, |s| match s {
                Store::Int(v) => Some(&v[..]),
                _ => None,
            })
            .map(Store::Int),
            Store::Float(_) => join(&parts, |s| match s {
                Store::Float(v) => Some(&v[..]),
                _ => None,
            })
            .map(Store::Float),
            Store::F32(_) => join(&parts, |s| match s {
                Store::F32(v) => Some(&v[..]),
                _ => None,
            })
            .map(Store::F32),
        };
        match joined {
            Some(s) => Array(s),
            // Parts of different types: see `Array::values_mut`.
            None => parts.iter().flat_map(|a| a.iter()).collect(),
        }
    }

    /// The elements from last to first.
    pub fn reversed(&self) -> Array {
        fn rev<T: Clone>(v: &[T]) -> Arc<Vec<T>> {
            Arc::new(v.iter().rev().cloned().collect())
        }
        Array(match &self.0 {
            Store::Values(v) => Store::Values(rev(v)),
            Store::Int(v) => Store::Int(rev(v)),
            Store::Float(v) => Store::Float(rev(v)),
            Store::F32(v) => Store::F32(rev(v)),
        })
    }

    /// The elements in order. `compare` orders `Value`s; numbers sort
    /// without it, in the same order: -inf first, -0.0 before 0.0, NaN last.
    pub fn sorted(&self, compare: impl FnMut(&Value, &Value) -> Ordering) -> Array {
        /// Moves the NaNs to the end, then sorts what's before them.
        fn floats<T: Copy>(
            v: &[T],
            is_nan: impl Fn(&T) -> bool,
            compare: impl FnMut(&T, &T) -> Ordering,
        ) -> Arc<Vec<T>> {
            let mut out = Vec::with_capacity(v.len());
            out.extend(v.iter().filter(|x| !is_nan(x)));
            out.sort_unstable_by(compare);
            out.extend(v.iter().filter(|x| is_nan(x)));
            Arc::new(out)
        }
        Array(match &self.0 {
            Store::Values(v) => {
                let mut v = v.to_vec();
                v.sort_by(compare);
                Store::Values(Arc::new(v))
            }
            Store::Int(v) => {
                let mut v = v.to_vec();
                v.sort_unstable();
                Store::Int(Arc::new(v))
            }
            Store::Float(v) => Store::Float(floats(v, |x| x.is_nan(), f64::total_cmp)),
            Store::F32(v) => Store::F32(floats(v, |x| x.is_nan(), f32::total_cmp)),
        })
    }

    pub fn contains(&self, x: &Value) -> bool {
        match (&self.0, x) {
            (Store::Values(v), x) => v.iter().any(|y| y.equals(x)),
            (Store::Int(v), Value::Int(x)) => v.contains(x),
            (Store::Float(v), Value::Float(x)) => v.contains(x),
            (Store::F32(v), Value::F32(x)) => v.contains(x),
            (_, x) => self.iter().any(|y| y.equals(x)),
        }
    }

    /// Are these the same array in memory, not just equal ones?
    pub fn same(&self, other: &Array) -> bool {
        self.id() == other.id()
    }

    /// Identifies this array in memory for as long as it's alive.
    pub fn id(&self) -> *const () {
        each!(&self.0, v => Arc::as_ptr(v) as *const ())
    }

    pub fn downgrade(&self) -> WeakArray {
        match &self.0 {
            Store::Values(v) => WeakArray::Values(Arc::downgrade(v)),
            Store::Int(v) => WeakArray::Int(Arc::downgrade(v)),
            Store::Float(v) => WeakArray::Float(Arc::downgrade(v)),
            Store::F32(v) => WeakArray::F32(Arc::downgrade(v)),
        }
    }
}

impl FromIterator<Value> for Array {
    fn from_iter<I: IntoIterator<Item = Value>>(items: I) -> Array {
        let items = items.into_iter();
        let mut out = Builder::new(items.size_hint().0);
        items.for_each(|x| out.push(x));
        out.finish()
    }
}

/// `Array::from(numbers)`: keeps the `Vec` as the array's storage.
macro_rules! from_numbers {
    ($number:ty, $kind:ident) => {
        impl From<Vec<$number>> for Array {
            fn from(items: Vec<$number>) -> Array {
                if items.is_empty() || boxed() {
                    return Array::of_values(items.into_iter().map(Value::$kind).collect());
                }
                Array(Store::$kind(Arc::new(items)))
            }
        }
    };
}
from_numbers!(i64, Int);
from_numbers!(f64, Float);
from_numbers!(f32, F32);

/// Builds an array one element at a time. Same result as pushing onto an
/// empty array, but it can reserve the room up front.
pub struct Builder {
    len: usize,
    items: Buf,
}

enum Buf {
    Empty,
    Values(Vec<Value>),
    Int(Vec<i64>),
    Float(Vec<f64>),
    F32(Vec<f32>),
}

impl Builder {
    /// For an array of about `len` elements.
    pub fn new(len: usize) -> Builder {
        Builder {
            len,
            items: Buf::Empty,
        }
    }

    pub fn push(&mut self, x: Value) {
        /// A `Vec` with room for `n` elements, holding `x`.
        fn start<T>(n: usize, x: T) -> Vec<T> {
            let mut v = Vec::with_capacity(n.max(1));
            v.push(x);
            v
        }
        match (&mut self.items, x) {
            (Buf::Int(v), Value::Int(x)) => v.push(x),
            (Buf::Float(v), Value::Float(x)) => v.push(x),
            (Buf::F32(v), Value::F32(x)) => v.push(x),
            (Buf::Values(v), x) => v.push(x),
            (Buf::Empty, x) => {
                self.items = match x {
                    Value::Int(x) if !boxed() => Buf::Int(start(self.len, x)),
                    Value::Float(x) if !boxed() => Buf::Float(start(self.len, x)),
                    Value::F32(x) if !boxed() => Buf::F32(start(self.len, x)),
                    x => Buf::Values(start(self.len, x)),
                }
            }
            // An element of another type: see `Array::values_mut`.
            (_, x) => {
                let so_far = std::mem::replace(&mut self.items, Buf::Empty);
                let mut v = Builder {
                    len: 0,
                    items: so_far,
                }
                .finish()
                .into_vec();
                v.push(x);
                self.items = Buf::Values(v);
            }
        }
    }

    pub fn finish(self) -> Array {
        Array(match self.items {
            Buf::Empty => Store::Values(Arc::default()),
            Buf::Values(v) => Store::Values(Arc::new(v)),
            Buf::Int(v) => Store::Int(Arc::new(v)),
            Buf::Float(v) => Store::Float(Arc::new(v)),
            Buf::F32(v) => Store::F32(Arc::new(v)),
        })
    }
}

/// Remembers an array without keeping it alive.
pub enum WeakArray {
    Values(Weak<Vec<Value>>),
    Int(Weak<Vec<i64>>),
    Float(Weak<Vec<f64>>),
    F32(Weak<Vec<f32>>),
}

impl WeakArray {
    pub fn is_alive(&self) -> bool {
        match self {
            WeakArray::Values(w) => w.strong_count() > 0,
            WeakArray::Int(w) => w.strong_count() > 0,
            WeakArray::Float(w) => w.strong_count() > 0,
            WeakArray::F32(w) => w.strong_count() > 0,
        }
    }

    /// Does this remember that very array? (While this `WeakArray` exists,
    /// no other array can get the same address.)
    pub fn is(&self, a: &Array) -> bool {
        let id = match self {
            WeakArray::Values(w) => w.as_ptr() as *const (),
            WeakArray::Int(w) => w.as_ptr() as *const (),
            WeakArray::Float(w) => w.as_ptr() as *const (),
            WeakArray::F32(w) => w.as_ptr() as *const (),
        };
        id == a.id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ints(xs: &[i64]) -> Array {
        xs.iter().copied().map(Value::Int).collect()
    }

    fn text(a: &Array) -> String {
        Value::Array(a.clone()).repr()
    }

    #[test]
    fn changing_a_shared_array_copies_it() {
        let a = ints(&[1, 2]);
        let mut pushed = a.clone();
        assert!(pushed.same(&a));
        pushed.push(Value::Int(3));
        let mut set = a.clone();
        set.set(0, Value::Int(9));
        let mut twice = a.clone();
        twice.extend(&a);
        assert_eq!(text(&a), "[1, 2]");
        assert_eq!(text(&pushed), "[1, 2, 3]");
        assert_eq!(text(&set), "[9, 2]");
        assert_eq!(text(&twice), "[1, 2, 1, 2]");
        assert!(!pushed.same(&a) && !set.same(&a));
    }

    #[test]
    fn changing_the_only_reference_is_in_place() {
        let mut a = ints(&[1, 2]);
        let id = a.id();
        a.push(Value::Int(3));
        a.set(0, Value::Int(9));
        assert_eq!(a.id(), id);
        assert_eq!(text(&a), "[9, 2, 3]");
    }

    #[test]
    fn a_weak_array_knows_its_array() {
        let a = ints(&[1]);
        let w = a.downgrade();
        assert!(w.is(&a) && w.is_alive());
        assert!(!w.is(&ints(&[1])));
        drop(a);
        assert!(!w.is_alive());
    }

    fn kind(a: &Array) -> &'static str {
        match a.view() {
            View::Values(_) => "values",
            View::Int(_) => "int",
            View::Float(_) => "float",
            View::F32(_) => "f32",
        }
    }

    #[test]
    fn the_elements_pick_the_storage() {
        let s = || Value::str("a");
        for (x, want) in [
            (Value::Int(1), "int"),
            (Value::Float(1.5), "float"),
            (Value::F32(1.5), "f32"),
            (Value::Bool(true), "values"),
            (s(), "values"),
            (Value::Array(ints(&[1])), "values"),
        ] {
            let mut pushed = Array::new(vec![]);
            assert_eq!(kind(&pushed), "values");
            pushed.push(x.clone());
            pushed.push(x.clone());
            let mut extended = Array::new(vec![]);
            extended.extend(&pushed);
            for a in [
                &pushed,
                &extended,
                &Array::new(vec![x.clone(), x.clone()]),
                &Array::repeat(x.clone(), 2),
                &[x.clone(), x.clone()].into_iter().collect(),
                &pushed.slice(0..2),
            ] {
                assert_eq!(kind(a), want);
                assert!(Value::Array(a.clone()).equals(&Value::Array(pushed.clone())));
            }
            assert_eq!(kind(&pushed.slice(1..1)), "values");
            assert_eq!(kind(&Array::repeat(x, 0)), "values");
        }
    }

    // The checker rules this out; if it ever happens, nothing is lost.
    #[test]
    fn an_element_of_another_type_switches_the_storage() {
        let mut pushed = ints(&[1, 2]);
        pushed.push(Value::Float(0.5));
        let mut set = ints(&[1, 2]);
        set.set(1, Value::str("x"));
        let mut extended = ints(&[1]);
        extended.extend(&Array::new(vec![Value::F32(0.5)]));
        let built: Array = [Value::Int(1), Value::Bool(true)].into_iter().collect();
        for (a, want) in [
            (&pushed, "[1, 2, 0.5]"),
            (&set, "[1, \"x\"]"),
            (&extended, "[1, 0.5]"),
            (&built, "[1, true]"),
        ] {
            assert_eq!(text(a), want);
            assert_eq!(kind(a), "values");
        }
    }

    // An array of numbers and one of values (`FLOCK_ARRAYS=boxed`, or an
    // empty one) compare by their elements.
    #[test]
    fn arrays_stored_differently_compare_by_element() {
        let eq = |a: &Array, b: &Array| {
            let (a, b) = (Value::Array(a.clone()), Value::Array(b.clone()));
            assert_eq!(a.equals(&b), b.equals(&a));
            a.equals(&b)
        };
        let boxed = Array::of_values(vec![Value::Int(1), Value::Int(2)]);
        assert!(eq(&ints(&[1, 2]), &boxed));
        assert!(!eq(&ints(&[1, 3]), &boxed));
        assert!(!eq(&ints(&[1]), &boxed));
        assert!(!eq(&ints(&[1]), &Array::new(vec![])));
        let floats: Array = [1.0, 2.0].into_iter().map(Value::Float).collect();
        assert!(eq(&ints(&[1, 2]), &floats));
        let nan: Array = [f64::NAN].into_iter().map(Value::Float).collect();
        assert!(!eq(&nan, &nan));
    }

    #[test]
    fn a_number_takes_its_own_size() {
        assert_eq!(std::mem::size_of::<Array>(), 16);
        assert_eq!(std::mem::size_of::<Value>(), 32);
    }

    // Sorting plain numbers must order them as sorting `Value`s does.
    #[test]
    fn numbers_sort_like_values() {
        let compare = crate::interp::stdlib::compare;
        let f = [2.5, f64::NAN, -0.0, 0.0, -f64::NAN, f64::INFINITY, -1.0];
        let f = f.into_iter().chain([f64::NEG_INFINITY, 0.0, -0.0, 1e-320]);
        let floats: Vec<Value> = f.clone().map(Value::Float).collect();
        let f32s: Vec<Value> = f.map(|x| Value::F32(x as f32)).collect();
        let ints = [3, i64::MIN, (1 << 53) + 1, 1 << 53, -1, i64::MAX, 3];
        for values in [floats, f32s, ints.map(Value::Int).to_vec()] {
            let typed: Array = values.iter().cloned().collect();
            assert_ne!(kind(&typed), "values");
            let boxed = Array::of_values(values);
            assert_eq!(text(&typed.sorted(compare)), text(&boxed.sorted(compare)));
            assert_eq!(text(&typed.reversed()), text(&boxed.reversed()));
        }
    }
}
