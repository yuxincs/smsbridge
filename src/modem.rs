//! One owner serializes modem commands. Unsolicited indications can arrive at
//! any time, including between a +CMGR header and the message it describes.

use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read, Write},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use log::{info, warn};
use serial_codec::urc::{
    CpmsStatus, CpmsSupport, MessageHeader, MessageIndication, MessageStatus, SmsMode,
};

const POLL: Duration = Duration::from_millis(200);
const SCAN_INTERVAL: Duration = Duration::from_secs(60);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LINE: usize = 1024;

pub type Slot = (&'static str, u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Retain,
    Delete,
}

pub trait Inbox {
    /// Only return Delete for a confirmed delivery of this exact PDU.
    fn ingest(&self, slot: Slot, pdu: &str) -> Result<Action>;
    /// These slots need a fresh read. A slot number alone cannot authorize deletion.
    fn take_confirmed(&self) -> Vec<Slot>;
    /// The modem acknowledged the deletion.
    fn deleted(&self, slot: Slot);
}

// Only these A7670 message stores may be interpolated into an AT command.
fn storage(name: &str) -> Option<&'static str> {
    match name {
        "SM" => Some("SM"),
        "ME" => Some("ME"),
        _ => None,
    }
}

/// Check capabilities without changing modem settings or accessing stored messages.
#[cfg(target_os = "linux")]
pub fn probe(port: &str) -> Result<bool> {
    use serial_codec::{
        args::{parse_values, strip_prefix},
        urc::{CnmiSupport, Cpin},
    };

    let serial = serialport::new(port, 115200)
        .exclusive(true)
        .timeout(POLL)
        .open()?;
    let stop = AtomicBool::new(false);
    let mut modem = Modem::new(serial, &stop);
    let mut query = |cmd: &str| modem.command_with_timeout(cmd, Duration::from_secs(1));
    if query("AT")?.is_none() {
        return Ok(false);
    }
    let pin = query("AT+CPIN?")?
        .iter()
        .flatten()
        .find_map(|s| Cpin::parse(s));
    if pin != Some(Cpin::Ready) {
        return Ok(false);
    }
    let formats = query("AT+CMGF=?")?
        .iter()
        .flatten()
        .find_map(|s| parse_values(strip_prefix(s, "+CMGF")?));
    if !formats.is_some_and(|modes| modes.contains(&0)) {
        return Ok(false);
    }

    // Received messages must be readable in the incoming store.
    let stores = query("AT+CPMS=?")?
        .iter()
        .flatten()
        .find_map(|s| CpmsSupport::parse(s));
    if !stores.is_some_and(|s| {
        s.mem1
            .iter()
            .any(|mem| storage(mem).is_some() && (s.mem3.is_empty() || s.mem3.contains(mem)))
    }) {
        return Ok(false);
    }

    // Match AT+CNMI=2,1,0,0,0 used by listen().
    let notifications = query("AT+CNMI=?")?
        .iter()
        .flatten()
        .find_map(|s| CnmiSupport::parse(s));
    Ok(notifications.is_some_and(|n| {
        n.mode.contains(&2)
            && n.mt.contains(&1)
            && n.bm.contains(&0)
            && n.ds.contains(&0)
            && n.bfr.contains(&0)
    }))
}

pub fn run(port: &str, baud: u32, stop: &AtomicBool, ready: &AtomicBool, inbox: &impl Inbox) {
    let mut delay = Duration::from_secs(1);
    ready.store(false, Ordering::Relaxed);
    while !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        let result = serialport::new(port, baud)
            .timeout(POLL)
            .open()
            .context("opening serial port")
            .and_then(|serial| Modem::new(serial, stop).listen(ready, inbox));
        ready.store(false, Ordering::Relaxed);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if start.elapsed() >= SCAN_INTERVAL {
            delay = Duration::from_secs(1);
        }
        if let Err(err) = result {
            warn!("modem unavailable ({err:#}), reconnecting in {delay:?}");
        }
        let retry = Instant::now() + delay;
        while !stop.load(Ordering::Relaxed) && Instant::now() < retry {
            thread::sleep(POLL);
        }
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

struct Modem<'a, T> {
    serial: BufReader<T>,
    partial: Vec<u8>,
    pending: VecDeque<Slot>,
    selected: Option<&'static str>,
    stop: &'a AtomicBool,
}

impl<'a, T: Read + Write> Modem<'a, T> {
    fn new(serial: T, stop: &'a AtomicBool) -> Self {
        Self {
            serial: BufReader::new(serial),
            partial: Vec::new(),
            pending: VecDeque::new(),
            selected: None,
            stop,
        }
    }

    fn listen(&mut self, ready: &AtomicBool, inbox: &impl Inbox) -> Result<()> {
        for cmd in ["AT", "AT+CMGF=0", "AT+CSCS=\"IRA\"", "AT+CNMI=2,1,0,0,0"] {
            self.required(cmd)?;
        }
        // mem1 selects the storage used by CMGL, CMGR and CMGD. mem3 is
        // where incoming messages normally arrive. They need not match.
        let usage = self
            .required("AT+CPMS?")?
            .iter()
            .find_map(|s| CpmsStatus::parse(s))
            .context("missing SMS storage settings")?;
        let memory = |n: usize| usage.storages.get(n)?.mem.as_deref().and_then(storage);
        let current = memory(0).context("invalid SMS read storage")?;
        self.selected = Some(current);
        let incoming = if usage.storages.len() < 3 {
            current
        } else {
            memory(2).context("invalid incoming SMS storage")?
        };
        let mut other = self.other_store(&usage, incoming)?;
        let mut next_scan = Instant::now();
        while !self.stop.load(Ordering::Relaxed) {
            if Instant::now() >= next_scan {
                if let Some(mem) = other.take()
                    && !self.scan(mem)?
                {
                    warn!("cannot scan alternate {mem} storage, will retry on next scan");
                    other = Some(mem);
                }
                ensure!(
                    self.scan(incoming)?,
                    "cannot scan incoming {incoming} storage"
                );
                if !ready.swap(true, Ordering::Relaxed) {
                    info!("modem initialized in PDU mode");
                }
                next_scan = Instant::now() + SCAN_INTERVAL;
            }
            if let Some(slot) = self.next_slot(inbox) {
                if !self.process(slot, inbox)? && slot.0 != incoming {
                    other = Some(slot.0);
                }
            } else {
                self.read_line()?;
            }
        }
        Ok(())
    }

    // Recover retained SMS in the alternate store on reconnect. When CPMS?
    // already reports its usage, avoid selecting an empty store. Otherwise
    // ask which read stores exist, falling back to just the configured one.
    fn other_store(&mut self, usage: &CpmsStatus, incoming: &str) -> Result<Option<&'static str>> {
        for entry in &usage.storages {
            if let Some(mem) = entry.mem.as_deref().and_then(storage)
                && mem != incoming
            {
                return Ok((entry.used > 0).then_some(mem));
            }
        }
        let Some(lines) = self.command("AT+CPMS=?")? else {
            return Ok(None);
        };
        Ok(lines
            .iter()
            .find_map(|s| CpmsSupport::parse(s))
            .and_then(|support| {
                support
                    .mem1
                    .iter()
                    .filter_map(|s| storage(s))
                    .find(|&mem| mem != incoming)
            }))
    }

    fn next_slot(&mut self, inbox: &impl Inbox) -> Option<Slot> {
        // Check confirmations even when idle. Prioritize freeing up storage,
        // but always use the same CMGR path as a new notification.
        for slot in inbox.take_confirmed().into_iter().rev() {
            self.pending.retain(|&s| s != slot);
            self.pending.push_front(slot);
        }
        self.pending.pop_front()
    }

    fn enqueue(&mut self, slot: Slot) {
        // Bounded even under a flood of URCs. The next scan recovers any
        // notification we missed.
        if self.pending.len() < 2048 && !self.pending.contains(&slot) {
            self.pending.push_back(slot);
        }
    }

    fn read_line(&mut self) -> Result<Option<String>> {
        // Read at most one chunk per poll so even slowly trickling input
        // respects command deadlines and shutdown. Keep partial lines intact.
        let chunk = match self.serial.fill_buf() {
            Ok([]) => bail!("serial port disconnected"),
            Ok(chunk) => chunk,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        let len = chunk
            .iter()
            .position(|b| *b == b'\n')
            .map_or(chunk.len(), |i| i + 1);
        ensure!(
            self.partial.len() + len <= MAX_LINE,
            "overlong modem response"
        );
        self.partial.extend_from_slice(&chunk[..len]);
        self.serial.consume(len);
        if !self.partial.ends_with(b"\n") {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&self.partial).trim().to_owned();
        self.partial.clear();
        if let Some(indication) = MessageIndication::parse_cmti(&line) {
            if let Some(mem) = storage(&indication.mem) {
                self.enqueue((mem, indication.index));
            }
            return Ok(None);
        }
        if matches!(line.as_str(), "RDY" | "NORMAL POWER DOWN") {
            bail!("modem was reset");
        }
        Ok((!line.is_empty()).then_some(line))
    }

    // An explicit rejection ends the reply and leaves the channel usable
    // (e.g. a stale +CMTI). A timeout must reconnect to avoid misattributing
    // a delayed OK to the next command.
    fn command(&mut self, cmd: &str) -> Result<Option<Vec<String>>> {
        self.command_with_timeout(cmd, COMMAND_TIMEOUT)
    }

    fn command_with_timeout(
        &mut self,
        cmd: &str,
        timeout: Duration,
    ) -> Result<Option<Vec<String>>> {
        ensure!(!self.stop.load(Ordering::Relaxed), "stopping");
        self.serial
            .get_mut()
            .write_all(format!("{cmd}\r\n").as_bytes())?;
        let deadline = Instant::now() + timeout;
        let mut lines = Vec::new();
        while Instant::now() < deadline {
            ensure!(!self.stop.load(Ordering::Relaxed), "stopping");
            let Some(line) = self.read_line()? else {
                continue;
            };
            if line == "OK" {
                return Ok(Some(lines));
            }
            if line == "ERROR" || line.starts_with("+CMS ERROR:") || line.starts_with("+CME ERROR:")
            {
                return Ok(None);
            }
            if line != cmd {
                ensure!(lines.len() < 4096, "excessive modem response");
                lines.push(line);
            }
        }
        bail!("timeout waiting for {cmd}")
    }

    fn required(&mut self, cmd: &str) -> Result<Vec<String>> {
        self.command(cmd)?
            .with_context(|| format!("modem rejected {cmd}"))
    }

    fn select(&mut self, mem: &'static str) -> Result<bool> {
        if self.selected != Some(mem) {
            // Only change mem1. Never alter the write or receive destination.
            ensure!(storage(mem).is_some(), "invalid storage");
            if self.command(&format!("AT+CPMS=\"{mem}\""))?.is_none() {
                return Ok(false);
            }
            self.selected = Some(mem);
        }
        Ok(true)
    }

    fn scan(&mut self, mem: &'static str) -> Result<bool> {
        if !self.select(mem)? {
            return Ok(false);
        }
        let Some(lines) = self.command("AT+CMGL=4")? else {
            return Ok(false);
        };
        for line in lines {
            if let Some(header) = MessageHeader::parse_cmgl(&line)
                && received(&header)
                && let Some(index) = header.index
            {
                self.enqueue((mem, index));
            }
        }
        Ok(true)
    }

    // False requests a later recovery scan. Retained SMS will instead be
    // revisited when delivery finishes, avoiding repeated CPMS changes.
    fn process(&mut self, slot: Slot, inbox: &impl Inbox) -> Result<bool> {
        let (mem, index) = slot;
        ensure!(self.select(mem)?, "cannot select {mem} storage");
        let Some(lines) = self.command(&format!("AT+CMGR={index}"))? else {
            warn!("cannot read {mem} slot {index}");
            return Ok(false);
        };
        let Some(pdu) = received_pdu(&lines) else {
            warn!("ignoring incomplete or non-delivery PDU at {mem} slot {index}");
            return Ok(false);
        };
        match inbox.ingest(slot, &pdu) {
            Ok(Action::Retain) => return Ok(true),
            // A new +CMTI arrived for this very slot during CMGR. Re-read
            // it before acting, in case the modem already reused the index.
            Ok(Action::Delete) if self.pending.contains(&slot) => return Ok(true),
            Ok(Action::Delete) => (),
            Err(err) => {
                warn!("keeping {mem} slot {index} on modem after ingest failure ({err:#})");
                return Ok(false);
            }
        }
        if self.command(&format!("AT+CMGD={index}"))?.is_none() {
            warn!("failed to delete {mem} slot {index}, will retry on scan");
            return Ok(false);
        }
        inbox.deleted(slot);
        Ok(true)
    }
}

fn received(header: &MessageHeader) -> bool {
    header.mode == SmsMode::Pdu
        && matches!(
            header.stat,
            MessageStatus::ReceivedUnread | MessageStatus::ReceivedRead
        )
}

fn received_pdu(lines: &[String]) -> Option<String> {
    let mut lines = lines.iter();
    let header = lines.find_map(|s| MessageHeader::parse_cmgr(s))?;
    if !received(&header) {
        return None;
    }
    let pdu: String = lines.map(String::as_str).collect();
    if !pdu.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    // CMGR gives the TPDU length, excluding the SMSC length octet and address.
    let offset = 2 * (1 + usize::from(u8::from_str_radix(pdu.get(..2)?, 16).ok()?));
    let tpdu = pdu.get(offset..)?;
    if tpdu.len() != usize::try_from(header.length?).ok()?.checked_mul(2)? {
        return None;
    }
    // TP-MTI 00 is SMS-DELIVER. Preserve submissions and delivery reports.
    (u8::from_str_radix(tpdu.get(..2)?, 16).ok()? & 3 == 0).then_some(pdu)
}
