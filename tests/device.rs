//! Simulate one modem on a pseudo-terminal and record its serial traffic.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{self, BufRead, BufReader, Write},
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serialport::{SerialPort, TTYPort};

use crate::{TIMEOUT, transcript::Step};

const STORES: &str = r#"+CPMS: ("SM"),("SM"),("SM")"#;

#[derive(Clone, Debug, Deserialize)]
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

    fn read_reply(&self) -> Result<[String; 3]> {
        Ok([
            format!("+CMGR: 1,,{}", self.len()?),
            self.pdu.clone(),
            "OK".into(),
        ])
    }
}

pub struct Modem {
    port: String,
    master: BufReader<TTYPort>,
    // Keep the slave open between processes to prevent a PTY hangup.
    _peer: TTYPort,
    inbox: HashMap<u32, Sms>,
    awaiting_reply: bool,
}

impl Modem {
    pub fn connect() -> Result<Self> {
        // On macOS, TTYPort::pair uses ptsname, which shares a static buffer.
        // Only PTY allocation needs to be serialized across the test threads.
        static PAIR: Mutex<()> = Mutex::new(());
        let (mut master, peer) = {
            let _guard = PAIR.lock().unwrap();
            TTYPort::pair()?
        };
        master.set_timeout(TIMEOUT)?;
        Ok(Self {
            port: peer.name().context("unnamed PTY")?,
            master: BufReader::new(master),
            _peer: peer,
            inbox: HashMap::new(),
            awaiting_reply: false,
        })
    }

    pub fn port(&self) -> &str {
        &self.port
    }

    pub fn initialize(&mut self, manual_storage: bool, out: &mut Step<'_>) -> Result<()> {
        for command in ["AT", "AT+CMGF=0", r#"AT+CSCS="IRA""#, "AT+CNMI=2,1,0,0,0"] {
            self.at(command, &["OK".into()], out)?;
        }
        if !manual_storage {
            self.at(
                "AT+CPMS?",
                &[
                    r#"+CPMS: "SM",0,20,"SM",0,20,"SM",0,20"#.into(),
                    "OK".into(),
                ],
                out,
            )?;
            self.at("AT+CPMS=?", &[STORES.into(), "OK".into()], out)?;
        }
        Ok(())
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

    fn command(&mut self) -> Result<String> {
        self.check_reply()?;
        let mut line = String::new();
        self.master
            .read_line(&mut line)
            .context("waiting for modem command")?;
        let command = line
            .strip_suffix("\r\n")
            .context("incomplete modem command")?;
        Ok(command.to_owned())
    }

    pub fn expect_command(&mut self, expected: &str, out: &mut Step<'_>) -> Result<()> {
        let actual = self.command()?;
        ensure!(
            actual == expected,
            "unexpected modem command, expected {expected}"
        );
        out.command(&actual);
        self.awaiting_reply = true;
        Ok(())
    }

    pub fn check_reply(&self) -> Result<()> {
        ensure!(!self.awaiting_reply, "missing reply to modem command");
        Ok(())
    }

    pub fn send(&mut self, lines: &[String], out: &mut Step<'_>) -> Result<()> {
        ensure!(!lines.is_empty(), "empty modem response");
        self.master
            .get_mut()
            .write_all(format!("\r\n{}\r\n", lines.join("\r\n")).as_bytes())?;
        out.reply(lines);
        self.awaiting_reply = false;
        Ok(())
    }

    pub fn at(&mut self, command: &str, reply: &[String], out: &mut Step<'_>) -> Result<()> {
        self.expect_command(command, out)?;
        self.send(reply, out)
    }

    pub fn scan(&mut self, messages: &[Sms], out: &mut Step<'_>) -> Result<()> {
        let mut reply = Vec::new();
        for sms in messages {
            reply.push(format!("+CMGL: {},1,,{}", sms.slot, sms.len()?));
            reply.push(sms.pdu.clone());
        }
        reply.push("OK".into());
        self.at("AT+CMGL=4", &reply, out)?;
        for sms in messages {
            self.read(sms, out)?;
        }
        Ok(())
    }

    pub fn notify(&mut self, sms: &Sms, out: &mut Step<'_>) -> Result<()> {
        self.check_reply()?;
        let lines = [format!(r#"+CMTI: "SM",{}"#, sms.slot)];
        self.send(&lines, out)?;
        self.read(sms, out)
    }

    pub fn read(&mut self, sms: &Sms, out: &mut Step<'_>) -> Result<()> {
        self.at(&format!("AT+CMGR={}", sms.slot), &sms.read_reply()?, out)?;
        self.inbox.insert(sms.slot, sms.clone());
        Ok(())
    }

    pub fn delete(&mut self, slots: &[u32], out: &mut Step<'_>) -> Result<()> {
        // Verify each read/delete pair in wire order. Only the relative order
        // between complete pairs is unspecified for a multipart delivery.
        let mut remaining: BTreeSet<u32> = slots.iter().copied().collect();
        ensure!(
            !remaining.is_empty() && slots.len() == remaining.len(),
            "expected distinct slots"
        );
        let mut pairs = BTreeMap::new();
        while !remaining.is_empty() {
            let cmd = self.command()?;
            let n: u32 = cmd
                .strip_prefix("AT+CMGR=")
                .context("expected verification read")?
                .parse()?;
            ensure!(
                cmd == format!("AT+CMGR={n}") && remaining.remove(&n),
                "unexpected verification read"
            );
            let sms = self.inbox.remove(&n).context("no recorded SMS for slot")?;
            let mut pair = out.block();
            pair.command(&cmd);
            self.send(&sms.read_reply()?, &mut pair)?;
            self.at(&format!("AT+CMGD={n}"), &["OK".into()], &mut pair)?;
            pairs.insert(n, pair.lines);
        }
        out.lines.extend(pairs.into_values().flatten());
        Ok(())
    }

    pub fn quiet(&mut self) -> Result<()> {
        self.master
            .get_mut()
            .set_timeout(Duration::from_millis(350))?;
        match self.master.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e.into()),
            Ok(_) => bail!("unexpected modem activity"),
        }
        self.master.get_mut().set_timeout(TIMEOUT)?;
        Ok(())
    }
}
