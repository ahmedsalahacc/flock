//! `Mailbox[T]`: a queue with a fixed number of places, for messages between
//! pods that run at the same time (`std.mailbox`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::value::Value;

pub struct Mailbox {
    /// How many messages fit.
    size: usize,
    state: Mutex<State>,
    /// A message was sent, or the mailbox was closed.
    arrived: Condvar,
    /// A message was taken, or the mailbox was closed.
    room: Condvar,
    /// How many messages there are, or `CLOSED`: to look without the lock.
    count: AtomicUsize,
    /// Before a reader or a sender sleeps (see `Spin`).
    reader_spin: Spin,
    sender_spin: Spin,
}

/// In `Mailbox::count`, when it's closed.
const CLOSED: usize = usize::MAX;

/// How long a thread looks again and again before it sleeps: about what
/// sleeping and waking up take.
const SOON: Duration = Duration::from_micros(20);

/// The most waits in a row that go to sleep at once.
const MOST_SKIPPED: u32 = 1024;

/// Two pods that hand over one message at a time each wait for the other at
/// every message, but only for a moment. So a waiting thread keeps looking for
/// up to `SOON` before it sleeps. That's a waste when the other one takes
/// longer, or needs this thread's core. So after each time it didn't help,
/// twice as many waits go to sleep at once, up to `MOST_SKIPPED`.
#[derive(Default)]
struct Spin {
    /// How many waits still sleep at once.
    skip: AtomicU32,
    /// How many that was the last time.
    last: AtomicU32,
}

impl Spin {
    /// Is `over` true soon?
    fn until(&self, over: impl Fn() -> bool) -> bool {
        // Threads can change these at the same time. Then one number is lost,
        // which doesn't matter.
        let skip = self.skip.load(Ordering::Relaxed);
        if skip > 0 {
            self.skip.store(skip - 1, Ordering::Relaxed);
            return false;
        }
        let last = self.last.load(Ordering::Relaxed);
        let next = (last * 2).clamp(1, MOST_SKIPPED);
        // Already now: of many that start to wait, only one looks.
        self.skip.store(next, Ordering::Relaxed);
        let start = Instant::now();
        while start.elapsed() < SOON {
            for _ in 0..16 {
                if over() {
                    self.skip.store(0, Ordering::Relaxed);
                    self.last.store(0, Ordering::Relaxed);
                    return true;
                }
                std::hint::spin_loop();
            }
        }
        self.last.store(next, Ordering::Relaxed);
        false
    }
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
            count: AtomicUsize::new(0),
            reader_spin: Spin::default(),
            sender_spin: Spin::default(),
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

    /// Is there a message, or is the mailbox closed, within a moment? (Another
    /// reader can still take it first.)
    pub fn message_soon(&self) -> bool {
        self.reader_spin
            .until(|| self.count.load(Ordering::Relaxed) > 0)
    }

    /// The same for room.
    pub fn room_soon(&self) -> bool {
        self.sender_spin.until(|| {
            let count = self.count.load(Ordering::Relaxed);
            count < self.size || count == CLOSED
        })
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
        self.count.store(state.messages.len(), Ordering::Relaxed);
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
        if !closed {
            self.count.store(state.messages.len(), Ordering::Relaxed);
        }
        let someone_waits = state.senders > 0;
        drop(state);
        if message.is_some() && someone_waits {
            self.room.notify_one();
        }
        (message, closed)
    }

    /// Nothing more can be sent. What's inside can still be read.
    pub fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        self.count.store(CLOSED, Ordering::Relaxed);
        drop(state);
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

#[cfg(test)]
mod tests {
    use super::*;

    // Looking each time would cost `SOON` at every message when the other side
    // is slow, or has to run on the same core.
    #[test]
    fn waits_that_take_long_mostly_sleep_at_once() {
        let spin = Spin::default();
        let mut looked = 0;
        for _ in 0..10_000 {
            let tried = std::cell::Cell::new(false);
            assert!(!spin.until(|| {
                tried.set(true);
                false
            }));
            looked += tried.get() as u32;
        }
        // 10 times while the number of waits left out doubles, then 1 in 1025.
        assert!((10..25).contains(&looked), "{looked}");
        // Once it helps, every wait looks again.
        while !spin.until(|| true) {}
        assert!(spin.until(|| true));
    }
}
