//! Volatile work queue. Until a webhook succeeds, the modem keeps the originals.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use crate::{
    modem::{Action, Inbox, Slot},
    sms::{self, Segment},
};

type Fingerprint = [u8; 32];

// A normal inbox is much smaller. Bound outstanding work even if slots
// keep getting replaced during an extended network outage.
const MAX_PENDING: usize = 2048;

pub struct Delivery {
    pub body: String,
    pub key: String,
    pub attempts: u32,
    due: Instant,
    sources: Vec<Fingerprint>,
}

#[derive(Hash, Eq, PartialEq)]
struct Group {
    sender: String,
    reference: u16,
    wide: bool,
    total: u8,
}

struct Batch {
    first_seen: Instant,
    parts: Vec<Segment>,
    sources: Vec<Fingerprint>,
}

impl Batch {
    fn new(now: Instant) -> Self {
        Self {
            first_seen: now,
            parts: Vec::new(),
            sources: Vec::new(),
        }
    }

    fn delivery(mut self, now: Instant, receiver: Option<&str>) -> Result<Delivery> {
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
        Ok(Delivery {
            body: sms::payload(&self.parts, receiver)?.to_string(),
            key: format!("{:x}", hash.finalize()),
            attempts: 0,
            due: now,
            sources: self.sources,
        })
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
        if self.slots.get(&slot) == Some(&digest) && !self.pending.contains(&digest) {
            return Ok(Action::Delete);
        }

        ensure!(
            self.slots.contains_key(&slot) || self.slots.len() < MAX_PENDING,
            "too many occupied modem slots"
        );
        if !self.pending.contains(&digest) {
            ensure!(self.pending.len() < MAX_PENDING, "SMS queue full");
            let part = sms::decode(pdu).context("decode incoming PDU")?;
            self.stage(part, digest, now)?;
            self.pending.insert(digest);
        }
        self.slots.insert(slot, digest);
        Ok(Action::Retain)
    }

    fn stage(&mut self, part: Segment, digest: Fingerprint, now: Instant) -> Result<()> {
        let Some(c) = part.concat else {
            let single = Batch {
                first_seen: now,
                parts: vec![part],
                sources: vec![digest],
            };
            self.outbox
                .push_back(single.delivery(now, self.receiver.as_deref())?);
            return Ok(());
        };
        let group = Group {
            sender: part.sender.clone(),
            reference: c.reference,
            wide: c.ref_16bit,
            total: c.total,
        };
        let mut batch = self
            .groups
            .remove(&group)
            .unwrap_or_else(|| Batch::new(now));
        if let Some(old) = batch.parts.iter().find(|p| p.concat == Some(c)) {
            if old.same_data(&part) {
                // Duplicate segment with a different timestamp. Confirm both
                // originals once, without extending the assembly timeout.
                batch.sources.push(digest);
                self.groups.insert(group, batch);
                return Ok(());
            }
            log::warn!("multipart reference reused, forwarding earlier available parts");
            self.outbox
                .push_back(batch.delivery(now, self.receiver.as_deref())?);
            batch = Batch::new(now);
        }
        batch.parts.push(part);
        batch.sources.push(digest);
        if batch.parts.len() == usize::from(c.total) {
            self.outbox
                .push_back(batch.delivery(now, self.receiver.as_deref())?);
        } else {
            self.groups.insert(group, batch);
        }
        Ok(())
    }
}

pub struct Queue {
    state: Mutex<State>,
    changed: Condvar,
    timeout: Duration,
}

impl Inbox for Queue {
    fn ingest(&self, slot: Slot, pdu: &str) -> Result<Action> {
        let action = self
            .state
            .lock()
            .unwrap()
            .ingest(slot, pdu, Instant::now())?;
        self.wake();
        Ok(action)
    }

    fn take_confirmed(&self) -> Vec<Slot> {
        std::mem::take(&mut self.state.lock().unwrap().verify)
    }

    fn deleted(&self, slot: Slot) {
        let mut state = self.state.lock().unwrap();
        state.slots.remove(&slot);
        // A periodic scan may have verified and deleted the message before
        // the modem loop had to consume its explicit verification request.
        state.verify.retain(|&candidate| candidate != slot);
    }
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

    pub fn next(&self, now: Instant) -> Result<Option<Delivery>> {
        let mut state = self.state.lock().unwrap();
        let State {
            groups,
            outbox,
            receiver,
            ..
        } = &mut *state;
        for (_, batch) in
            groups.extract_if(|_, batch| now.duration_since(batch.first_seen) >= self.timeout)
        {
            log::warn!("multipart SMS timed out, forwarding available parts");
            outbox.push_back(batch.delivery(now, receiver.as_deref())?);
        }
        Ok(outbox
            .iter()
            .position(|d| d.due <= now)
            .and_then(|i| outbox.remove(i)))
    }

    pub fn delivered(&self, item: Delivery) {
        let mut state = self.state.lock().unwrap();
        let State {
            slots,
            pending,
            verify,
            ..
        } = &mut *state;
        for digest in &item.sources {
            pending.remove(digest);
        }
        for (&slot, digest) in slots.iter() {
            if item.sources.binary_search(digest).is_ok() {
                verify.push(slot);
            }
        }
    }

    pub fn retry(&self, mut item: Delivery, due: Instant) {
        item.attempts = item.attempts.saturating_add(1);
        item.due = due;
        self.state.lock().unwrap().outbox.push_back(item);
    }
}
