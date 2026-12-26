//! A real smsbridge process connected to the slave side of a pseudo-terminal.
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use serde::Deserialize;
use serialport::{SerialPort, TTYPort};

use crate::{Script, TIMEOUT};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sms {
    slot: u32,
    pdu: String,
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

pub struct Bridge {
    child: Child,
    cwd: tempfile::TempDir,
    modem: BufReader<TTYPort>,
    // Keep a peer open while the process starts to avoid a PTY hangup.
    _peer: TTYPort,
    inbox: HashMap<u32, Sms>,
}

impl Bridge {
    pub fn start(script: &Script, url: &str) -> Result<Self> {
        let cwd = tempfile::tempdir()?;
        fs::set_permissions(cwd.path(), fs::Permissions::from_mode(0o500))?;
        // On macOS, TTYPort::pair uses ptsname, which shares a static buffer.
        // Only PTY allocation needs to be serialized across the test threads.
        static PAIR: Mutex<()> = Mutex::new(());
        let (mut master, peer) = {
            let _guard = PAIR.lock().unwrap();
            TTYPort::pair()?
        };
        master.set_timeout(TIMEOUT)?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_smsbridge"));
        cmd.current_dir(cwd.path())
            .env_clear()
            .env("TMPDIR", cwd.path())
            .env("SMSBRIDGE_SERIAL_PORT", peer.name().context("unnamed PTY")?)
            // The old database setting should never enable writes.
            .env("SMSBRIDGE_DATABASE", cwd.path().join("legacy.sqlite3"))
            .env(
                "SMSBRIDGE_HEALTH_INTERVAL_SECS",
                if script.heartbeat { "300" } else { "0" },
            )
            .env("SMSBRIDGE_WEBHOOK_URL", url)
            .stderr(Stdio::null());
        if let Some(timeout) = script.multipart_timeout_secs {
            cmd.env("SMSBRIDGE_MULTIPART_TIMEOUT_SECS", timeout.to_string());
        }
        // macOS PTYs don't implement the hardware baud rate ioctl.
        #[cfg(target_os = "macos")]
        cmd.env("SMSBRIDGE_BAUD_RATE", "0");

        let mut bridge = Self {
            child: cmd.spawn()?,
            cwd,
            modem: BufReader::new(master),
            _peer: peer,
            inbox: HashMap::new(),
        };
        for command in ["AT", "AT+CMGF=0", r#"AT+CSCS="IRA""#, "AT+CNMI=2,1,0,0,0"] {
            bridge.expect(command)?;
            bridge.send("OK")?;
        }
        if !script.manual_storage {
            bridge.expect("AT+CPMS?")?;
            bridge.send("+CPMS: \"SM\",0,20,\"SM\",0,20,\"SM\",0,20\r\nOK")?;
            bridge.expect("AT+CPMS=?")?;
            bridge.send("+CPMS: (\"SM\"),(\"SM\"),(\"SM\")\r\nOK")?;
        }
        Ok(bridge)
    }

    fn command(&mut self) -> Result<String> {
        let mut line = String::new();
        self.modem.read_line(&mut line)?;
        Ok(line.trim().to_owned())
    }

    pub fn expect(&mut self, command: &str) -> Result<()> {
        let actual = self
            .command()
            .with_context(|| format!("waiting for {command}"))?;
        ensure!(actual == command, "expected {command}, received {actual:?}");
        Ok(())
    }

    pub fn send(&mut self, lines: &str) -> Result<()> {
        self.modem
            .get_mut()
            .write_all(format!("\r\n{lines}\r\n").as_bytes())?;
        Ok(())
    }

    pub fn scan(&mut self, messages: &[Sms]) -> Result<()> {
        self.expect("AT+CMGL=4")?;
        let mut reply = String::new();
        for sms in messages {
            reply.push_str(&format!(
                "+CMGL: {},1,,{}\r\n{}\r\n",
                sms.slot,
                sms.len()?,
                sms.pdu
            ));
        }
        reply.push_str("OK");
        self.send(&reply)?;
        for sms in messages {
            self.read(sms)?;
        }
        Ok(())
    }

    pub fn notify(&mut self, sms: &Sms) -> Result<()> {
        self.send(&format!("+CMTI: \"SM\",{}", sms.slot))?;
        self.read(sms)
    }

    fn answer_read(&mut self, sms: &Sms) -> Result<()> {
        self.send(&format!("+CMGR: 1,,{}\r\n{}\r\nOK", sms.len()?, sms.pdu))
    }

    pub fn read(&mut self, sms: &Sms) -> Result<()> {
        self.expect(&format!("AT+CMGR={}", sms.slot))?;
        self.answer_read(sms)?;
        self.inbox.insert(sms.slot, sms.clone());
        Ok(())
    }

    pub fn delete(&mut self, slots: &[u32]) -> Result<()> {
        // A multipart delivery may free its slots in any order. Each must
        // still be re-read and deleted exactly once.
        let mut remaining: BTreeSet<u32> = slots.iter().copied().collect();
        ensure!(
            !remaining.is_empty() && slots.len() == remaining.len(),
            "expected distinct slots"
        );
        while !remaining.is_empty() {
            let cmd = self.command()?;
            let n: u32 = cmd
                .strip_prefix("AT+CMGR=")
                .with_context(|| format!("expected verification read, received {cmd:?}"))?
                .parse()?;
            ensure!(remaining.remove(&n), "unexpected verification of slot {n}");
            let sms = self
                .inbox
                .remove(&n)
                .with_context(|| format!("no recorded SMS for slot {n}"))?;
            self.answer_read(&sms)?;
            self.expect(&format!("AT+CMGD={n}"))?;
            self.send("OK")?;
        }
        Ok(())
    }

    pub fn quiet(&mut self) -> Result<()> {
        self.modem
            .get_mut()
            .set_timeout(Duration::from_millis(350))?;
        match self.modem.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => return Err(e.into()),
            Ok(bytes) => bail!(
                "unexpected modem command: {:?}",
                String::from_utf8_lossy(bytes)
            ),
        }
        self.modem.get_mut().set_timeout(TIMEOUT)?;
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        kill(Pid::from_raw(self.child.id() as i32), Signal::SIGTERM)?;
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "bridge exited with {status}");
                break;
            }
            ensure!(
                start.elapsed() < TIMEOUT,
                "bridge did not stop after SIGTERM"
            );
            thread::sleep(Duration::from_millis(20));
        }
        ensure!(
            self.cwd.path().read_dir()?.next().is_none(),
            "bridge wrote files"
        );
        Ok(())
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Clean up even when a script assertion fails.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
