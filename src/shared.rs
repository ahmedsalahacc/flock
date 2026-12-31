//! `Shared[T]`: one value that several pods change (`std.shared`).

use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

use crate::interp::pool::blocking;
use crate::value::Value;

pub struct Shared {
    /// Held during an update, which can take long. An update can't wait for
    /// a pod, a message or another `Shared`, so it always ends.
    turn: Mutex<()>,
    /// Only held for a moment, so reading never waits for an update: until
    /// that's done, the old value is still here. It stays if the update
    /// fails.
    value: Mutex<Value>,
}

impl Shared {
    pub fn new(value: Value) -> Shared {
        Shared {
            turn: Mutex::new(()),
            value: Mutex::new(value),
        }
    }

    /// Waits until no other update runs. The next one can start when the
    /// guard is dropped.
    pub fn turn(&self) -> MutexGuard<'_, ()> {
        match self.turn.try_lock() {
            Ok(turn) => turn,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                blocking(|| self.turn.lock().unwrap_or_else(PoisonError::into_inner))
            }
        }
    }

    pub fn read(&self) -> Value {
        self.value().clone()
    }

    pub fn set(&self, new: Value) {
        let old = std::mem::replace(&mut *self.value(), new);
        drop(old); // without the lock: it can be large
    }

    fn value(&self) -> MutexGuard<'_, Value> {
        self.value.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the value out, when nobody else has this `Shared` any more.
    pub fn take(&mut self) -> Value {
        let value = self.value.get_mut().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(value, Value::Unit)
    }
}

// The value can hold a `Shared`, and so on: freed in a loop.
impl Drop for Shared {
    fn drop(&mut self) {
        crate::value::drop_fields(&mut vec![self.take()]);
    }
}
