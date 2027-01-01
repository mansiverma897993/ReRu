// SPDX-License-Identifier: AGPL-3.0-only
use crate::clients::{Blocking, DisconnectProbe};
use crate::streams::StreamId;
use crate::Store;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub enum Interest {
    List,
    SortedSet,
    Stream(StreamId),
    Group(Arc<[u8]>),
}

#[derive(Default)]
pub struct Queues(Mutex<State>);

#[derive(Default)]
struct State {
    next_ticket: u64,
    by_key: HashMap<Vec<u8>, VecDeque<(u64, Interest)>>,
}

pub struct Waiter<'a> {
    store: &'a Store,
    probe: Option<&'a DisconnectProbe<'a>>,
    registration: Option<Registration<'a>>,
}

struct Registration<'a> {
    ticket: u64,
    keys: &'a [Vec<u8>],
    demotions: u64,
    _blocked: Option<Blocking<'a>>,
}

impl<'a> Waiter<'a> {
    pub fn new(store: &'a Store, probe: Option<&'a DisconnectProbe<'a>>) -> Self {
        Self {
            store,
            probe,
            registration: None,
        }
    }

    pub fn waiting(&self) -> bool {
        self.registration.is_some()
    }

    /// Whether a write must be refused: the server is a replica, or became one
    /// while this client waited. Check under the command gate.
    pub fn read_only(&self) -> bool {
        self.store.read_only()
            || self
                .registration
                .as_ref()
                .is_some_and(|registration| registration.demotions != self.store.role.demotions())
    }

    // Check again under the gate, in case cancellation won the race to it.
    pub fn cancelled(&self, deadline: Option<Instant>) -> bool {
        self.waiting()
            && (self.probe.is_some_and(DisconnectProbe::unblocked)
                || deadline.is_some_and(|end| Instant::now() >= end))
    }

    /// Under the command gate, reserve the key for its oldest eligible waiter.
    /// Commands executed by EXEC have no probe and do not take a queue turn.
    pub fn has_turn(&self, key: &[u8], eligible: impl Fn(&Interest) -> bool) -> bool {
        if self.probe.is_none() {
            return true;
        }
        let state = self.store.waiters.0.lock().unwrap();
        let Some(queue) = state.by_key.get(key) else {
            return true;
        };
        let ticket = self
            .registration
            .as_ref()
            .map(|registration| registration.ticket);
        !queue
            .iter()
            .take_while(|(older, _)| ticket.is_none_or(|mine| *older < mine))
            .any(|(_, interest)| eligible(interest))
    }

    /// Register once, before releasing the command gate and waiting for data.
    pub fn park(&mut self, keys: &'a [Vec<u8>], mut interest: impl FnMut(usize) -> Interest) {
        if self.waiting() {
            return;
        }
        let mut state = self.store.waiters.0.lock().unwrap();
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        for (index, key) in keys.iter().enumerate() {
            state
                .by_key
                .entry(key.clone())
                .or_default()
                .push_back((ticket, interest(index)));
        }
        self.registration = Some(Registration {
            ticket,
            keys,
            demotions: self.store.role.demotions(),
            _blocked: self.probe.map(DisconnectProbe::begin_block),
        });
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let Some(registration) = self.registration.take() else {
            return;
        };
        let mut state = self.store.waiters.0.lock().unwrap();
        for key in registration.keys {
            if let Some(queue) = state.by_key.get_mut(key) {
                let index = queue.partition_point(|(ticket, _)| *ticket < registration.ticket);
                // A request may name the same stream more than once with
                // different starting IDs, so remove all entries for it.
                while queue
                    .get(index)
                    .is_some_and(|(ticket, _)| *ticket == registration.ticket)
                {
                    queue.remove(index);
                }
                if queue.is_empty() {
                    state.by_key.remove(key);
                }
            }
        }
        drop(state);
        drop(registration);
        // Other waiters may become eligible even when no key was changed.
        self.store.changed.notify_all();
    }
}
