//! Volatile work queue. Until a webhook succeeds, the modem keeps the originals.
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use crate::sms::{self, Group, Segment};

pub type Slot = (&'static str, u32);

pub enum Action {
    Retain,
    Delete,
}

type Fingerprint = [u8; 32];

// A normal inbox is much smaller. Bound outstanding work even if slots
// keep getting replaced during an extended network outage.
const MAX_PENDING: usize = 2048;

pub struct Delivery {
    pub body: String,
    pub key: String,
    retry_delay: Duration,
    due: Instant,
    sources: Vec<Fingerprint>,
}

struct Batch {
    first_seen: Instant,
    parts: BTreeMap<u8, Segment>,
    sources: Vec<Fingerprint>,
}

impl Batch {
    fn new(now: Instant) -> Self {
        Self {
            first_seen: now,
            parts: BTreeMap::new(),
            sources: Vec::new(),
        }
    }

    fn delivery(mut self, group: &Group, now: Instant, receiver: Option<&str>) -> Delivery {
        // A restart may change the scan order or even the storage indexes.
        // Use the same key whenever the same set of raw PDUs is replayed.
        self.sources.sort_unstable();
        let mut hash = Sha256::new();
        // Two SIMs may receive byte-identical PDUs. Keep the original key
        // for single-modem installations without a configured receiver.
        if let Some(receiver) = receiver {
            hash.update(b"smsbridge/receiver\0");
            hash.update(receiver.as_bytes());
            hash.update([0]);
        }
        for digest in &self.sources {
            hash.update(digest);
        }
        Delivery {
            body: group.payload(&self.parts, receiver).to_string(),
            key: format!("{:x}", hash.finalize()),
            retry_delay: Duration::from_secs(5),
            due: now,
            sources: self.sources,
        }
    }
}

#[derive(Default)]
struct State {
    receiver: Option<String>,
    // An entry remains pending through assembly, HTTP requests and retries.
    pending: HashSet<Fingerprint>,
    slots: HashMap<Slot, Fingerprint>,
    verify: Vec<Slot>,
    groups: HashMap<Group, Batch>,
    outbox: VecDeque<Delivery>,
}

impl State {
    fn ingest(&mut self, slot: Slot, pdu: &str, now: Instant) -> Result<Action> {
        let digest: Fingerprint = Sha256::digest(pdu.to_ascii_uppercase().as_bytes()).into();
        // Only the same PDU in the same slot is eligible for a delayed delete.
        // The modem has just re-read it. Never trust the slot number alone.
        let pending = self.pending.contains(&digest);
        if !pending && self.slots.get(&slot) == Some(&digest) {
            return Ok(Action::Delete);
        }

        ensure!(
            self.slots.contains_key(&slot) || self.slots.len() < MAX_PENDING,
            "too many occupied modem slots"
        );
        if !pending {
            ensure!(self.pending.len() < MAX_PENDING, "SMS queue full");
            let (group, part) = sms::decode(pdu).context("decode incoming PDU")?;
            self.stage(group, part, digest, now);
            self.pending.insert(digest);
        }
        self.slots.insert(slot, digest);
        Ok(Action::Retain)
    }

    fn stage(&mut self, group: Group, part: Segment, digest: Fingerprint, now: Instant) {
        let mut batch = self
            .groups
            .remove(&group)
            .unwrap_or_else(|| Batch::new(now));
        if let Some(old) = batch.parts.get(&part.seq)
            && !old.same_data(&part)
        {
            log::warn!("multipart reference reused, forwarding earlier available parts");
            self.outbox
                .push_back(batch.delivery(&group, now, self.receiver.as_deref()));
            batch = Batch::new(now);
        }
        // Preserve the first timestamp for duplicate parts, but confirm every
        // original PDU after the webhook succeeds.
        batch.parts.entry(part.seq).or_insert(part);
        batch.sources.push(digest);
        if batch.parts.len() == usize::from(group.total) {
            self.outbox
                .push_back(batch.delivery(&group, now, self.receiver.as_deref()));
        } else {
            self.groups.insert(group, batch);
        }
    }
}

pub struct Queue {
    state: Mutex<State>,
    changed: Condvar,
    timeout: Duration,
}

impl Queue {
    pub fn new(timeout: Duration, receiver: Option<String>) -> Self {
        Self {
            state: Mutex::new(State {
                receiver,
                ..State::default()
            }),
            changed: Condvar::new(),
            timeout,
        }
    }

    /// Only a fresh read of the exact PDU confirmed by the webhook may be deleted.
    pub fn ingest(&self, slot: Slot, pdu: &str) -> Result<Action> {
        let action = self
            .state
            .lock()
            .unwrap()
            .ingest(slot, pdu, Instant::now())?;
        self.wake();
        Ok(action)
    }

    pub fn take_confirmed(&self) -> Vec<Slot> {
        std::mem::take(&mut self.state.lock().unwrap().verify)
    }

    pub fn deleted(&self, slot: Slot) {
        let mut state = self.state.lock().unwrap();
        state.slots.remove(&slot);
        // A periodic scan may have verified and deleted the message before
        // the modem loop had to consume its explicit verification request.
        state.verify.retain(|&candidate| candidate != slot);
    }

    pub fn wake(&self) {
        self.changed.notify_one();
    }

    pub fn wait(&self, stop: &AtomicBool) {
        // Recheck the condition under the lock in case a message arrived
        // between polling the queue and waiting on the condition variable.
        let _guard = self
            .changed
            .wait_timeout_while(self.state.lock().unwrap(), Duration::from_secs(1), |s| {
                !stop.load(Ordering::Relaxed) && !s.outbox.iter().any(|d| d.due <= Instant::now())
            })
            .unwrap();
    }

    pub fn next(&self) -> Option<Delivery> {
        let now = Instant::now();
        let state = &mut *self.state.lock().unwrap();
        for (group, batch) in state
            .groups
            .extract_if(|_, batch| now.duration_since(batch.first_seen) >= self.timeout)
        {
            log::warn!("multipart SMS timed out, forwarding available parts");
            state
                .outbox
                .push_back(batch.delivery(&group, now, state.receiver.as_deref()));
        }
        let i = state.outbox.iter().position(|d| d.due <= now)?;
        state.outbox.remove(i)
    }

    pub fn delivered(&self, item: Delivery) {
        let state = &mut *self.state.lock().unwrap();
        for digest in &item.sources {
            state.pending.remove(digest);
        }
        for (&slot, digest) in &state.slots {
            if item.sources.binary_search(digest).is_ok() {
                state.verify.push(slot);
            }
        }
    }

    pub fn retry(&self, mut item: Delivery) -> Duration {
        let delay = item.retry_delay;
        item.due = Instant::now() + delay;
        item.retry_delay = (delay * 2).min(Duration::from_secs(300));
        self.state.lock().unwrap().outbox.push_back(item);
        delay
    }
}
