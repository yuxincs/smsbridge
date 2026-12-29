//! Simulate one modem on a pseudo-terminal and record its serial traffic.
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, BufReader, Write},
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serialport::{SerialPort, TTYPort};

use crate::{Runner, TIMEOUT, transcript::Step};

const STORAGE: &str = r#"+CPMS: "SM",0,20,"SM",0,20,"SM",0,20"#;
const STORES: &str = r#"+CPMS: ("SM"),("SM"),("SM")"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    pub receiver: Option<String>,
    pub inbox: Option<Vec<Sms>>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sms {
    slot: u32,
    pub pdu: String,
}

impl Sms {
    fn len(&self) -> Result<usize> {
        // CMGL and CMGR lengths exclude the SMSC address and its length byte.
        ensure!(
            self.pdu.len().is_multiple_of(2) && self.pdu.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid PDU hex"
        );
        let smsc = usize::from_str_radix(self.pdu.get(..2).context("missing SMSC length")?, 16)?;
        (self.pdu.len() / 2)
            .checked_sub(1 + smsc)
            .context("short SMSC field")
    }
}

// A slot can be reused while its previous occupant has a POST in flight.
#[derive(Default, PartialEq)]
enum Delivery {
    #[default]
    Stored,
    InFlight,
    Confirmed,
}

#[derive(Default)]
struct Slot {
    // A raw AT override may supply a reply without a well-formed PDU.
    sms: Option<Sms>,
    delivery: Delivery,
}

pub struct Modem {
    pub port: String,
    #[cfg(target_os = "linux")]
    pub index: usize,
    master: BufReader<TTYPort>,
    // Keep the slave open between processes to prevent a PTY hangup.
    _peer: TTYPort,
    pub tty: String,
    inbox: BTreeMap<u32, Slot>,
    pending: Option<String>,
    verified: Option<u32>,
}

impl<'a> Runner<'a> {
    pub fn connect(&mut self, name: &'a str, out: &mut Step<'_>) -> Result<()> {
        ensure!(
            (1..=21).contains(&name.len())
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)),
            "invalid modem name"
        );
        ensure!(!self.modems.contains_key(name), "modem already connected");
        // macOS ptsname shares a static buffer between PTY allocations.
        static PAIR: Mutex<()> = Mutex::new(());
        let (mut master, peer) = {
            let _guard = PAIR.lock().unwrap();
            TTYPort::pair()?
        };
        master.set_timeout(TIMEOUT)?;
        let tty = peer.name().context("unnamed PTY")?;
        #[cfg(target_os = "linux")]
        let index = self.next_index;
        let (port, display) = match self.usb {
            #[cfg(target_os = "linux")]
            Some(root) => {
                self.next_index += 1;
                let path = crate::usb::attach(root, name, index, &tty)?;
                (path.clone(), path)
            }
            _ => {
                let label = format!("$PORT({name})");
                self.registry.ports.insert(tty.clone(), label.clone());
                (tty.clone(), label)
            }
        };
        self.modems.insert(
            name,
            Modem {
                port,
                tty,
                master: BufReader::new(master),
                _peer: peer,
                #[cfg(target_os = "linux")]
                index,
                inbox: BTreeMap::new(),
                pending: None,
                verified: None,
            },
        );
        self.selected = name;
        out.title = format!("connect [{name}]  {display}");
        Ok(())
    }

    pub fn disconnect(&mut self, name: &str, out: &mut Step<'_>) -> Result<()> {
        let mut modem = self.modems.remove(name).context("modem is not connected")?;
        modem.check_reply()?;
        modem.quiet()?;
        #[cfg(target_os = "linux")]
        if let Some(root) = self.usb {
            crate::usb::detach(root, name, modem.index)?;
        }
        out.device("disconnect", name);
        Ok(())
    }

    pub fn modem(&mut self) -> Result<&mut Modem> {
        ensure!(
            self.workers.contains_key(self.selected),
            "start the selected modem first"
        );
        self.modems
            .get_mut(self.selected)
            .context("modem disconnected")
    }
}

impl Modem {
    pub fn initialize(&mut self, manual_storage: bool, out: &mut Step<'_>) -> Result<()> {
        for command in ["AT", "AT+CMGF=0", r#"AT+CSCS="IRA""#, "AT+CNMI=2,1,0,0,0"] {
            self.at(command, &["OK".into()], out)?;
        }
        if !manual_storage {
            self.at("AT+CPMS?", &[STORAGE.into(), "OK".into()], out)?;
            self.at("AT+CPMS=?", &[STORES.into(), "OK".into()], out)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn probe_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::{AsRawFd, BorrowedFd};
        // SAFETY: The master owns the fd for the lifetime of this borrow.
        unsafe { BorrowedFd::borrow_raw(self.master.get_ref().as_raw_fd()) }
    }

    #[cfg(target_os = "linux")]
    pub fn probe(&mut self, out: &mut Step<'_>) -> Result<()> {
        self.at("AT", &["OK".into()], out)?;
        for (command, response) in [
            ("AT+CPIN?", "+CPIN: READY"),
            ("AT+CMGF=?", "+CMGF: (0,1)"),
            ("AT+CPMS=?", STORES),
            ("AT+CNMI=?", "+CNMI: (0-2),(0,1,2,3),(0,2),(0-2),(0,1)"),
        ] {
            self.at(command, &[response.into(), "OK".into()], out)?;
        }
        Ok(())
    }

    fn command(&mut self, out: &mut Step<'_>) -> Result<String> {
        self.check_reply()?;
        let mut line = String::new();
        self.master
            .read_line(&mut line)
            .context("waiting for modem command")?;
        let command = line
            .strip_suffix("\r\n")
            .context("incomplete modem command")?;
        out.command(command);
        self.pending = Some(command.to_owned());
        Ok(command.to_owned())
    }

    pub fn expect_command(&mut self, expected: &str, out: &mut Step<'_>) -> Result<()> {
        let actual = self.command(out)?;
        ensure!(
            actual == expected,
            "unexpected modem command, expected {expected}"
        );
        Ok(())
    }

    pub fn check_reply(&self) -> Result<()> {
        ensure!(self.pending.is_none(), "missing reply to modem command");
        Ok(())
    }

    pub fn send(&mut self, lines: &[String], out: &mut Step<'_>) -> Result<()> {
        ensure!(!lines.is_empty(), "empty modem response");
        let verified = self.verified.take();
        if let Some(cmd) = self.pending.take() {
            let ok = lines.last().is_some_and(|s| s == "OK");
            if let Some(number) = cmd.strip_prefix("AT+CMGR=")
                && ok
            {
                self.quiet_for(Duration::ZERO)?;
                self.inbox.entry(number.parse()?).or_default();
            }
            if let Some(number) = cmd.strip_prefix("AT+CMGD=") {
                let slot = number.parse()?;
                ensure!(
                    verified == Some(slot),
                    "delete before acknowledgement and verification"
                );
                if ok {
                    self.inbox.remove(&slot);
                }
            }
        }
        self.master
            .get_mut()
            .write_all(format!("\r\n{}\r\n", lines.join("\r\n")).as_bytes())?;
        out.reply(lines);
        Ok(())
    }

    pub fn at(&mut self, command: &str, reply: &[String], out: &mut Step<'_>) -> Result<()> {
        self.expect_command(command, out)?;
        self.send(reply, out)
    }

    fn store(&mut self, sms: &Sms) {
        let slot = self.inbox.entry(sms.slot).or_default();
        if let Some(old) = &slot.sms
            && !old.pdu.eq_ignore_ascii_case(&sms.pdu)
        {
            slot.delivery = Delivery::Stored;
            self.verified = None;
        }
        slot.sms = Some(sms.clone());
    }

    // Answer the slot the binary actually requested. The script doesn't
    // prescribe read order, but missing or duplicate reads are errors.
    fn read_slot(&mut self, out: &mut Step<'_>) -> Result<u32> {
        let cmd = self.command(out)?;
        let id = cmd
            .strip_prefix("AT+CMGR=")
            .context("expected a slot read")?
            .parse()?;
        ensure!(cmd == format!("AT+CMGR={id}"), "malformed slot read");
        let slot = self.inbox.get(&id).context("unknown SMS slot")?;
        let sms = slot.sms.as_ref().context("missing SMS for slot")?;
        // Only a fresh read from this slot can authorize deletion. A raw
        // reply ending in OK may contain a changed PDU or a notification.
        let verified = (slot.delivery == Delivery::Confirmed).then_some(id);
        let lines = [
            format!("+CMGR: 1,,{}", sms.len()?),
            sms.pdu.clone(),
            "OK".into(),
        ];
        self.send(&lines, out)?;
        self.verified = verified;
        Ok(id)
    }

    pub fn scan(&mut self, messages: &[Sms], out: &mut Step<'_>) -> Result<()> {
        ensure!(
            !self.has_deliveries(),
            "expected verification before a new scan"
        );
        self.inbox.clear();
        let mut reply = Vec::new();
        for sms in messages {
            self.store(sms);
            reply.push(format!("+CMGL: {},1,,{}", sms.slot, sms.len()?));
            reply.push(sms.pdu.clone());
        }
        ensure!(self.inbox.len() == messages.len(), "duplicate inbox slot");
        reply.push("OK".into());
        self.at("AT+CMGL=4", &reply, out)?;
        let mut read = BTreeSet::new();
        for _ in messages {
            ensure!(read.insert(self.read_slot(out)?), "duplicate slot read");
        }
        Ok(())
    }

    pub fn notify(&mut self, sms: &Sms, out: &mut Step<'_>) -> Result<()> {
        self.check_reply()?;
        self.send(&[format!(r#"+CMTI: "SM",{}"#, sms.slot)], out)?;
        self.read(sms, out)
    }

    pub fn read(&mut self, sms: &Sms, out: &mut Step<'_>) -> Result<()> {
        self.store(sms);
        ensure!(self.read_slot(out)? == sms.slot, "unexpected slot read");
        Ok(())
    }

    pub fn sending(&mut self) {
        for slot in self.inbox.values_mut() {
            if slot.delivery == Delivery::Stored {
                slot.delivery = Delivery::InFlight;
            }
        }
    }

    pub fn acknowledge(&mut self, success: bool, batch: Option<&[u32]>) -> Result<()> {
        if !self.has_deliveries() {
            self.quiet_for(Duration::ZERO)?;
        }
        let mut matched = 0;
        for (id, slot) in &mut self.inbox {
            if slot.delivery == Delivery::InFlight {
                let included = batch.is_none_or(|slots| slots.contains(id));
                matched += usize::from(included);
                slot.delivery = if success && included {
                    Delivery::Confirmed
                } else {
                    Delivery::Stored
                };
            }
        }
        if let Some(slots) = batch {
            ensure!(
                !slots.is_empty() && matched == slots.len(),
                "unknown or duplicate webhook slot"
            );
        }
        Ok(())
    }

    pub fn has_deliveries(&self) -> bool {
        self.inbox
            .values()
            .any(|s| s.delivery == Delivery::Confirmed)
    }

    pub fn drain(&mut self, out: &mut Step<'_>) -> Result<()> {
        ensure!(self.has_deliveries(), "nothing acknowledged for deletion");
        // Validate on the wire before sorting completed pairs for display.
        let mut pairs = BTreeMap::new();
        while self.has_deliveries() {
            let mut pair = out.block();
            let n = self.read_slot(&mut pair)?;
            ensure!(self.verified == Some(n), "unexpected verification read");
            self.at(&format!("AT+CMGD={n}"), &["OK".into()], &mut pair)?;
            pairs.insert(n, pair.lines);
        }
        out.lines.extend(pairs.into_values().flatten());
        Ok(())
    }

    pub fn quiet(&mut self) -> Result<()> {
        self.quiet_for(Duration::from_millis(350))
    }

    // Check the buffered reader and the PTY itself. FIONREAD on a macOS
    // PTY master reports data waiting at the slave, in the opposite direction.
    fn quiet_for(&mut self, timeout: Duration) -> Result<()> {
        self.master.get_mut().set_timeout(timeout)?;
        match self.master.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e.into()),
            Ok(_) => bail!("unexpected modem activity"),
        }
        self.master.get_mut().set_timeout(TIMEOUT)?;
        Ok(())
    }
}
