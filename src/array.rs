//! The array value, `[T]`.
//!
//! How the elements are stored is private to this module, so it can change
//! (plain numbers for `[int]`, `[float]` and `[f32]` are next) without
//! touching the interpreter, the built-ins, the GPU or the wire format.
//!
//! An array behaves as if copied: cloning one shares its elements, and
//! changing one copies them first unless this is the only reference.

use std::ops::Range;
use std::sync::{Arc, Weak};

use crate::value::Value;

#[derive(Clone)]
pub struct Array(Arc<Vec<Value>>);

impl Array {
    pub fn new(items: Vec<Value>) -> Array {
        Array(Arc::new(items))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Element `i`. Panics if it's out of bounds: check the index first.
    pub fn get(&self, i: usize) -> Value {
        self.0[i].clone()
    }

    pub fn first(&self) -> Option<Value> {
        self.0.first().cloned()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = Value> + ExactSizeIterator + '_ {
        self.0.iter().cloned()
    }

    /// The elements in place, for code that walks nested values without
    /// recursion (`==`, printing, encoding) or needs to avoid cloning them.
    pub fn values(&self) -> &[Value] {
        &self.0
    }

    /// The elements as a `Vec`, without copying them if this is the only
    /// reference to the array.
    pub fn into_vec(self) -> Vec<Value> {
        Arc::unwrap_or_clone(self.0)
    }

    /// The elements if this is the only reference to the array.
    pub fn into_unique(self) -> Option<Vec<Value>> {
        Arc::into_inner(self.0)
    }

    /// Element `i`, ready to change (copy-on-write). Panics if it's out of
    /// bounds: check the index first.
    pub fn get_mut(&mut self, i: usize) -> &mut Value {
        &mut Arc::make_mut(&mut self.0)[i]
    }

    /// Adds `v` at the end: in place if this is the only reference,
    /// otherwise onto a copy.
    pub fn push(&mut self, v: Value) {
        Arc::make_mut(&mut self.0).push(v);
    }

    /// Adds all of `other`'s elements at the end, like `push`.
    pub fn extend(&mut self, other: &Array) {
        Arc::make_mut(&mut self.0).extend_from_slice(&other.0);
    }

    /// A new array with the elements in `range`. Panics if it's out of
    /// bounds.
    pub fn slice(&self, range: Range<usize>) -> Array {
        Array::new(self.0[range].to_vec())
    }

    pub fn contains(&self, x: &Value) -> bool {
        self.0.iter().any(|v| v.equals(x))
    }

    /// Are these the same array in memory, not just equal ones?
    pub fn same(&self, other: &Array) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Identifies this array in memory for as long as it's alive.
    pub fn id(&self) -> *const () {
        Arc::as_ptr(&self.0) as *const ()
    }

    pub fn downgrade(&self) -> WeakArray {
        WeakArray(Arc::downgrade(&self.0))
    }
}

impl FromIterator<Value> for Array {
    fn from_iter<I: IntoIterator<Item = Value>>(items: I) -> Array {
        Array::new(items.into_iter().collect())
    }
}

/// Remembers an array without keeping it alive.
pub struct WeakArray(Weak<Vec<Value>>);

impl WeakArray {
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// Does this remember that very array? (While this `WeakArray` exists,
    /// no other array can get the same address.)
    pub fn is(&self, a: &Array) -> bool {
        std::ptr::eq(self.0.as_ptr(), Arc::as_ptr(&a.0))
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
        *set.get_mut(0) = Value::Int(9);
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
        *a.get_mut(0) = Value::Int(9);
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
}
