//! `Mailbox[T]`: a queue with a fixed number of places, for messages between
//! pods that run at the same time (`std.mailbox`).

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};

use crate::interp::pool::blocking;
use crate::value::Value;

pub struct Mailbox {
    /// How many messages fit.
    size: usize,
    state: Mutex<State>,
    /// A message was sent, or the mailbox was closed.
    arrived: Condvar,
    /// A message was taken, or the mailbox was closed.
    room: Condvar,
}

#[derive(Default)]
struct State {
    messages: VecDeque<Value>,
    closed: bool,
    /// How many threads wait for a message, and for room. Nobody is woken
    /// when there's nobody: that costs a system call for each message, and on
    /// some systems it wakes others (issue #112).
    readers: usize,
    senders: usize,
}

/// The mailbox was closed: nothing can be sent any more.
#[derive(Debug, PartialEq, Eq)]
pub struct Closed;

/// Why a message can't be sent now.
#[derive(Debug, PartialEq, Eq)]
pub enum CantSend {
    Full,
    Closed,
}

impl Mailbox {
    /// `size` is at least 1.
    pub fn new(size: usize) -> Mailbox {
        Mailbox {
            size,
            state: Mutex::default(),
            arrived: Condvar::new(),
            room: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Puts a message in, once there's room.
    pub fn send(&self, message: Value) -> Result<(), Closed> {
        let full = |s: &State| !s.closed && s.messages.len() >= self.size;
        let mut state = self.state();
        if full(&state) {
            // Not with the lock: `blocking` may have to start a thread.
            drop(state);
            state = blocking(|| {
                let mut state = self.state();
                state.senders += 1;
                let mut state = self
                    .room
                    .wait_while(state, |s| full(s))
                    .unwrap_or_else(|e| e.into_inner());
                state.senders -= 1;
                state
            });
        }
        if state.closed {
            return Err(Closed);
        }
        state.messages.push_back(message);
        let someone_waits = state.readers > 0;
        drop(state);
        // One message, one reader. If another reader takes it first, the one
        // that was woken waits again.
        if someone_waits {
            self.arrived.notify_one();
        }
        Ok(())
    }

    /// Takes the oldest message out, once there is one. `None`: the mailbox
    /// is closed and empty.
    pub fn recv(&self) -> Option<Value> {
        let nothing = |s: &State| !s.closed && s.messages.is_empty();
        let mut state = self.state();
        if nothing(&state) {
            drop(state);
            state = blocking(|| {
                let mut state = self.state();
                state.readers += 1;
                let mut state = self
                    .arrived
                    .wait_while(state, |s| nothing(s))
                    .unwrap_or_else(|e| e.into_inner());
                state.readers -= 1;
                state
            });
        }
        let message = state.messages.pop_front();
        let someone_waits = state.senders > 0;
        drop(state);
        if message.is_some() && someone_waits {
            self.room.notify_one();
        }
        message
    }

    /// `send` without waiting.
    pub fn try_send(&self, message: Value) -> Result<(), CantSend> {
        let mut state = self.state();
        if state.closed {
            return Err(CantSend::Closed);
        }
        if state.messages.len() >= self.size {
            return Err(CantSend::Full);
        }
        state.messages.push_back(message);
        let someone_waits = state.readers > 0;
        drop(state);
        if someone_waits {
            self.arrived.notify_one();
        }
        Ok(())
    }

    /// `recv` without waiting: the oldest message if there's one, and whether
    /// the mailbox is closed.
    pub fn try_recv(&self) -> (Option<Value>, bool) {
        let mut state = self.state();
        let message = state.messages.pop_front();
        let closed = state.closed;
        let someone_waits = state.senders > 0;
        drop(state);
        if message.is_some() && someone_waits {
            self.room.notify_one();
        }
        (message, closed)
    }

    /// Nothing more can be sent. What's inside can still be read.
    pub fn close(&self) {
        self.state().closed = true;
        self.arrived.notify_all();
        self.room.notify_all();
    }

    /// Takes all messages out, when nobody else has the mailbox any more.
    pub fn take_messages(&mut self) -> Vec<Value> {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.messages).into()
    }
}

// A message can hold a mailbox with messages, and so on: freed in a loop.
impl Drop for Mailbox {
    fn drop(&mut self) {
        crate::value::drop_fields(&mut self.take_messages());
    }
}
