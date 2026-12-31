//! `Mailbox[T]`: a queue with a fixed number of places, for messages between
//! pods that run at the same time (`std.mailbox`).

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};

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

impl State {
    fn has_message(&self) -> bool {
        self.closed || !self.messages.is_empty()
    }

    fn has_room(&self, size: usize) -> bool {
        self.closed || self.messages.len() < size
    }
}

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

    /// For a wait for a message: is it over?
    pub fn has_message(&self) -> bool {
        self.state().has_message()
    }

    /// For a wait for room: is it over?
    pub fn has_room(&self) -> bool {
        self.state().has_room(self.size)
    }

    /// Waits until there's a message or the mailbox is closed, or `stop`
    /// after a [`Mailbox::wake_all`].
    pub fn sleep_until_message(&self, stop: impl Fn() -> bool) {
        let asleep = |s: &mut State| !s.has_message() && !stop();
        let mut state = self.state();
        state.readers += 1;
        let state = self.arrived.wait_while(state, asleep);
        state.unwrap_or_else(|e| e.into_inner()).readers -= 1;
    }

    /// The same until there's room or the mailbox is closed.
    pub fn sleep_until_room(&self, stop: impl Fn() -> bool) {
        let asleep = |s: &mut State| !s.has_room(self.size) && !stop();
        let mut state = self.state();
        state.senders += 1;
        let state = self.room.wait_while(state, asleep);
        state.unwrap_or_else(|e| e.into_inner()).senders -= 1;
    }

    pub fn wake_all(&self) {
        // With the lock, nobody is between looking and falling asleep.
        let _state = self.state();
        self.arrived.notify_all();
        self.room.notify_all();
    }

    /// Puts a message in, if there's room now. Otherwise it comes back.
    pub fn try_send(&self, message: Value) -> Result<(), (CantSend, Value)> {
        let mut state = self.state();
        if state.closed {
            return Err((CantSend::Closed, message));
        }
        if state.messages.len() >= self.size {
            return Err((CantSend::Full, message));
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

    /// Takes the oldest message out if there's one now. Also says whether the
    /// mailbox is closed.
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
