//! What happens to the queue, told to whoever listens. An event says what and
//! when, and for a task which one and its new state. A listener asks for the
//! rest, so no command line, variable or log text can leak through here.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::{State, now_ms};

/// How many events wait for a listener before it is dropped, and how many are
/// kept for one that was waiting for rtq.
const BUFFER: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Added,
    Started,
    /// Succeeded or failed, which `state` tells apart.
    Finished,
    Cancelled,
    Interrupted,
    Late,
    /// Waiting tasks changed places.
    Reordered,
    /// A finished task was deleted to stay within `keep_logs_gb`.
    Deleted,
    SettingsChanged,
    RtqStarted,
    RtqStopping,
    RtqRestarting,
    /// rtq will stop or restart once the running task has ended.
    StopPending,
    /// The pending stop or restart was taken back.
    StopWithdrawn,
    /// Nothing runs and nothing waits.
    QueueEmpty,
    /// The listener was too slow and hears no more: it should read everything
    /// again, and listen again.
    Missed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub event: Kind,
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<State>,
}

impl Event {
    pub fn new(event: Kind) -> Event {
        Event {
            event,
            at_ms: now_ms(),
            id: None,
            state: None,
        }
    }

    pub fn task(event: Kind, id: u64, state: State) -> Event {
        Event {
            id: Some(id),
            state: Some(state),
            ..Event::new(event)
        }
    }

    /// What it says in rtq's log; `None` for those that say nothing rtq did.
    pub(crate) fn said(&self) -> Option<String> {
        let id = self.id.unwrap_or_default();
        Some(match self.event {
            Kind::Added => format!("task {id} added"),
            Kind::Started => format!("task {id} started"),
            Kind::Finished => {
                let how = self.state.map_or("", State::label);
                format!("task {id} finished: {how}")
            }
            Kind::Cancelled => format!("task {id} cancelled"),
            Kind::Interrupted => format!("task {id} interrupted: rtq ended while it ran"),
            Kind::Late => format!("task {id} is late"),
            _ => return None,
        })
    }
}

struct Listener {
    send: SyncSender<Event>,
    missed: Arc<AtomicBool>,
}

/// How many subscriptions are still being read, so that the last events can be
/// passed on before the process ends.
#[derive(Default)]
struct Open {
    count: Mutex<usize>,
    closed: Condvar,
}

impl Open {
    fn count(&self) -> MutexGuard<'_, usize> {
        self.count.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Default)]
struct Heard {
    listeners: Vec<Listener>,
    /// The latest events, oldest first. A listener that was waiting for rtq
    /// connects a moment after it starts, when things have already happened.
    recent: VecDeque<Event>,
}

/// Hands each event to every listener, without ever waiting for one.
#[derive(Default)]
pub struct Events {
    heard: Mutex<Heard>,
    open: Arc<Open>,
}

impl Events {
    fn heard(&self) -> MutexGuard<'_, Heard> {
        self.heard.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn send(&self, event: Event) {
        let mut heard = self.heard();
        if heard.recent.len() == BUFFER {
            heard.recent.pop_front();
        }
        heard.recent.push_back(event);
        heard.listeners.retain(|listener| {
            let sent = listener.send.try_send(event);
            if sent.is_err() {
                listener.missed.store(true, Ordering::SeqCst);
            }
            sent.is_ok()
        });
    }

    /// Listens from now on. `since_ms` is when the listener began to wait for
    /// an rtq that was not running: what has happened since is sent first.
    pub fn subscribe(&self, since_ms: Option<u64>) -> Subscription {
        let (send, receive) = sync_channel(BUFFER);
        let missed = Arc::new(AtomicBool::new(false));
        let mut heard = self.heard();
        if let Some(since) = since_ms {
            for event in heard.recent.iter().filter(|e| e.at_ms >= since) {
                let _ = send.try_send(*event);
            }
        }
        heard.listeners.push(Listener {
            send,
            missed: missed.clone(),
        });
        *self.open.count() += 1;
        Subscription {
            receive,
            missed,
            open: self.open.clone(),
        }
    }

    /// Ends every subscription, giving them `patience` to pass on what they
    /// still hold.
    pub fn close(&self, patience: Duration) {
        self.heard().listeners.clear();
        let count = self.open.count();
        let _ = self
            .open
            .closed
            .wait_timeout_while(count, patience, |count| *count > 0);
    }
}

/// What a listener gets next.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Event(Event),
    /// Nothing happened in the time waited.
    Idle,
    Closed,
}

pub struct Subscription {
    receive: Receiver<Event>,
    missed: Arc<AtomicBool>,
    open: Arc<Open>,
}

impl Subscription {
    pub fn next(&self, wait: Duration) -> Next {
        match self.receive.recv_timeout(wait) {
            Ok(event) => Next::Event(event),
            Err(RecvTimeoutError::Timeout) => Next::Idle,
            // Said once, after what was held.
            Err(RecvTimeoutError::Disconnected) if self.missed.swap(false, Ordering::SeqCst) => {
                Next::Event(Event::new(Kind::Missed))
            }
            Err(RecvTimeoutError::Disconnected) => Next::Closed,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        *self.open.count() -= 1;
        self.open.closed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    const NOW: Duration = Duration::ZERO;

    #[test]
    fn a_slow_listener_is_told_it_missed_events_and_holds_nobody_up() {
        let events = Events::default();
        let slow = events.subscribe(None);
        for id in 0..=BUFFER as u64 {
            events.send(Event::task(Kind::Added, id, State::Queued));
        }
        for id in 0..BUFFER as u64 {
            assert!(matches!(slow.next(NOW), Next::Event(e) if e.id == Some(id)));
        }
        assert!(matches!(slow.next(NOW), Next::Event(e) if e.event == Kind::Missed));
        assert_eq!(slow.next(NOW), Next::Closed);
    }

    #[test]
    fn only_a_listener_that_was_waiting_hears_what_came_before_it() {
        let events = Events::default();
        let started = Event {
            at_ms: 10,
            ..Event::new(Kind::RtqStarted)
        };
        events.send(started);
        assert_eq!(events.subscribe(Some(10)).next(NOW), Next::Event(started));
        assert_eq!(events.subscribe(Some(11)).next(NOW), Next::Idle);
        assert_eq!(events.subscribe(None).next(NOW), Next::Idle);
    }

    #[test]
    fn a_listener_that_was_waiting_hears_only_the_latest_events() {
        let events = Events::default();
        for id in 0..=BUFFER as u64 {
            events.send(Event::task(Kind::Added, id, State::Queued));
        }
        let waited = events.subscribe(Some(0));
        for id in 1..=BUFFER as u64 {
            assert!(matches!(waited.next(NOW), Next::Event(e) if e.id == Some(id)));
        }
        assert_eq!(waited.next(NOW), Next::Idle);
    }

    #[test]
    fn closing_waits_until_the_last_subscription_is_dropped_and_no_longer() {
        let patience = Duration::from_secs(10);
        let events = Events::default();
        let subscription = events.subscribe(None);
        let read = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                assert_eq!(subscription.next(patience), Next::Closed);
                // Still being passed on, which closing has to wait for.
                std::thread::sleep(Duration::from_millis(100));
                read.store(true, Ordering::SeqCst);
                drop(subscription);
            });
            let began = Instant::now();
            events.close(patience);
            assert!(read.load(Ordering::SeqCst));
            assert!(began.elapsed() < patience);
        });
    }

    #[test]
    fn an_event_is_one_short_line() {
        let event = Event {
            at_ms: 5,
            ..Event::task(Kind::Finished, 7, State::Failed)
        };
        assert_eq!(
            serde_json::to_string(&event).unwrap(),
            r#"{"event":"finished","at_ms":5,"id":7,"state":"failed"}"#
        );
    }
}
