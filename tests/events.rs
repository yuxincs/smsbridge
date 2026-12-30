//! Execute and record every script event in order, including CLI replies.
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use tempfile::TempDir;

use crate::{
    Event::{self, *},
    Runner, Script, TIMEOUT,
    commands::Mode,
    transcript::{self, Step},
    webhook::{self, Reply},
};

pub struct Worker {
    child: storage_audit::Child,
    cwd: TempDir,
    receiver: Option<String>,
    pub service: Option<String>,
    held: Option<webhook::Pending>,
}

pub fn run(mut script: Script, usb: Option<&Path>) -> Result<String> {
    script.prepare()?;
    let mut runner = Runner {
        script: &script,
        #[cfg(target_os = "linux")]
        prompt: None,
        staged: None,
        usb,
        registry: Default::default(),
        hook: webhook::Webhook::new()?,
        selected: "",
        modems: BTreeMap::new(),
        workers: BTreeMap::new(),
        #[cfg(target_os = "linux")]
        next_index: 0,
    };

    let pdus = transcript::pdu_labels(&script.events);
    let mut steps = Vec::new();
    for event in &script.events {
        let mut out = Step::new(&pdus);
        runner
            .step(event, &mut out)
            .with_context(|| format!("event {}", steps.len() + 1))?;
        out.finish(&mut steps);
    }
    #[cfg(target_os = "linux")]
    ensure!(runner.prompt.is_none(), "script ended at a CLI prompt");
    for (name, modem) in &mut runner.modems {
        if modem.has_deliveries() {
            let mut out = Step::new(&pdus);
            modem
                .drain(out.device("delete", name))
                .with_context(|| format!("final verification on {name}"))?;
            out.finish(&mut steps);
        }
        if !runner.workers.contains_key(name) {
            modem.quiet()?;
        }
    }
    while let Some(&name) = runner.workers.keys().next() {
        runner.stop(name)?;
    }
    runner.hook.quiet()?;
    Ok(steps.join("\n\n"))
}

impl<'a> Runner<'a> {
    fn step(&mut self, event: &'a Event, out: &mut Step<'_>) -> Result<()> {
        let name = self.selected;
        match event {
            Connect(name) => self.connect(name, out)?,
            Disconnect(name) => self.disconnect(name, out)?,
            #[cfg(target_os = "linux")]
            Input(text) => self.input(text, out)?,
            #[cfg(not(target_os = "linux"))]
            Input(_text) => bail!("no CLI prompt waiting for input"),
            #[cfg(target_os = "linux")]
            _ if self.prompt.is_some() => bail!("expected CLI input"),
            Device(name) => {
                ensure!(
                    self.modems.contains_key(name.as_str())
                        || self.workers.contains_key(name.as_str()),
                    "unknown modem"
                );
                self.selected = name;
                out.device("device", name);
            }
            Cli(args) => self.cli(Mode::Cli, args, out)?,
            Admin(args) => self.cli(Mode::Admin, args, out)?,
            Tty(args) => self.cli(Mode::Tty, args, out)?,
            Run(unit) => {
                self.start(Some(unit), out)?;
                out.title = format!(
                    "cli [{}]  smsbridge run {}",
                    self.selected,
                    transcript::word(unit)
                );
            }
            Start => self.start(None, out.device("start", name))?,
            Stop => {
                let code = self.stop(name)?;
                out.title = format!("stop [{name}]  (exit {code})");
            }
            Restart => {
                let service = self.workers.get(name).and_then(|w| w.service.clone());
                self.stop(name)?;
                self.start(service.as_deref(), out.device("restart", name))?;
            }
            Webhook(reply) => {
                self.receive(out.device("webhook", name))?;
                self.respond(reply, out)?;
            }
            HoldWebhook => self.receive(out.device("hold_webhook", name))?,
            Respond(reply) => self.respond(reply, out.device("respond", name))?,
            Quiet => {
                self.modem()?.quiet()?;
                self.hook.quiet()?;
                out.device("quiet", name);
            }
            Scan(messages) => self.modem()?.scan(messages, out.device("scan", name))?,
            Notify(sms) => self.modem()?.notify(sms, out.device("notify", name))?,
            Read(sms) => self.modem()?.read(sms, out.device("read", name))?,
            Drain => self.modem()?.drain(out.device("delete", name))?,
            At { command, reply } => self.modem()?.at(command, reply, out.device("at", name))?,
            Expect(command) => self
                .modem()?
                .expect_command(command, out.device("expect", name))?,
            Send(lines) => self.modem()?.send(lines, out.device("send", name))?,
        }
        Ok(())
    }

    fn receive(&mut self, out: &mut Step<'_>) -> Result<()> {
        let worker = self
            .workers
            .get_mut(self.selected)
            .context("start the selected modem first")?;
        ensure!(
            worker.held.is_none(),
            "this modem already has a held request"
        );
        let request = self.hook.receive(worker.receiver.as_deref(), out)?;
        if request.sms {
            self.modems
                .get_mut(self.selected)
                .context("modem disconnected")?
                .sending();
        }
        worker.held = Some(request);
        Ok(())
    }

    fn respond(&mut self, reply: &Reply, out: &mut Step<'_>) -> Result<()> {
        let (status, slots) = match reply {
            Reply::Status(code) => (*code, None),
            Reply::Batch { status, slots } => (*status, Some(slots.as_slice())),
        };
        let request = self
            .workers
            .get_mut(self.selected)
            .and_then(|worker| worker.held.take())
            .context("no webhook waiting for a response")?;
        if request.sms {
            self.modem()?
                .acknowledge((200..300).contains(&status), slots)?;
        } else {
            ensure!(slots.is_none(), "a heartbeat cannot acknowledge SMS slots");
        }
        request.respond(status, out)
    }

    pub fn start(&mut self, service: Option<&str>, out: &mut Step<'_>) -> Result<()> {
        let cwd = tempfile::tempdir()?;
        fs::set_permissions(cwd.path(), fs::Permissions::from_mode(0o500))?;
        let mut cmd = crate::fixture::command();
        cmd.current_dir(cwd.path())
            .env("TMPDIR", cwd.path())
            .env("SMSBRIDGE_DATABASE", cwd.path().join("legacy.sqlite3"));
        let receiver = if let Some(unit) = service {
            // Service names need not match hardware names. Use the saved port.
            let device = self.registry.devices.get(unit).context("unknown service")?;
            ensure!(
                device.webhook_url == self.hook.url,
                "service must target this scenario's loopback webhook"
            );
            self.selected = self
                .modems
                .iter()
                .find(|(_, m)| m.port == device.port)
                .context("registered port is not connected")?
                .0;
            cmd.args(["run", unit]).stdin(File::open(self.config()?)?);
            Some(&device.receiver)
        } else {
            let receiver = self.script.receivers.get(self.selected);
            cmd.env("SMSBRIDGE_WEBHOOK_URL", &self.hook.url).env(
                "SMSBRIDGE_HEALTH_INTERVAL_SECS",
                if self.script.heartbeat { "300" } else { "0" },
            );
            if let Some(value) = receiver {
                cmd.env("SMSBRIDGE_RECEIVER", value);
            }
            if let Some(seconds) = self.script.multipart_timeout_secs {
                cmd.env("SMSBRIDGE_MULTIPART_TIMEOUT_SECS", seconds.to_string());
            }
            #[cfg(target_os = "macos")]
            cmd.env("SMSBRIDGE_BAUD_RATE", "0");
            receiver
        };
        let name = self.selected;
        ensure!(!self.workers.contains_key(name), "bridge already running");
        let modem = self
            .modems
            .get_mut(name)
            .context("connect the modem before starting the bridge")?;
        if service.is_none() {
            cmd.env("SMSBRIDGE_SERIAL_PORT", &modem.tty);
        }
        self.workers.insert(
            name,
            Worker {
                child: storage_audit::spawn(cmd, Some(modem.tty.clone()))?,
                cwd,
                receiver: receiver.cloned(),
                service: service.map(str::to_owned),
                held: None,
            },
        );
        modem.initialize(self.script.manual_storage, out)
    }

    pub fn stop(&mut self, name: &str) -> Result<i32> {
        let mut worker = self.workers.remove(name).context("bridge not running")?;
        ensure!(worker.held.is_none(), "missing response for held webhook");
        if let Some(modem) = self.modems.get_mut(name) {
            ensure!(
                !modem.has_deliveries(),
                "expected verification before stopping the bridge"
            );
            modem.check_reply()?;
            modem.quiet()?;
        }
        worker.child.terminate()?;
        let output = worker.child.wait(TIMEOUT)?;
        ensure!(
            output.status.success() && output.stdout.is_empty(),
            "bridge failed or produced unexpected stdout"
        );
        let log = str::from_utf8(&output.stderr)?;
        self.check_output(log)?;
        self.hook.check_output(log)?;
        if let Some(receiver) = worker.receiver {
            ensure!(!log.contains(&receiver), "receiver leaked in bridge output");
        }
        ensure!(
            worker.cwd.path().read_dir()?.next().is_none(),
            "bridge wrote files"
        );
        output.status.code().context("bridge killed by signal")
    }
}
