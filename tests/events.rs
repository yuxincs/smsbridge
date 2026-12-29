//! Execute one event at a time. Each wait has an explicit peer and a deadline.
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Stdio,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tempfile::TempDir;

use crate::{
    TIMEOUT,
    commands::Commands,
    device::{Modem, Sms},
    trace,
    transcript::{self, Step},
    webhook::Webhook,
};

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    #[default]
    Any,
    Linux,
    NonLinux,
    Usb,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    #[serde(default)]
    pub platform: Platform,
    #[serde(default)]
    receivers: BTreeMap<String, String>,
    #[serde(default)]
    heartbeat: bool,
    #[serde(default)]
    manual_storage: bool,
    multipart_timeout_secs: Option<u32>,
    events: Vec<Event>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Cli(Vec<String>),
    Input(String),
    Connect(String),
    Disconnect(String),
    Device(String),
    Start,
    Stop,
    Restart,
    Scan(Vec<Sms>),
    Notify(Sms),
    Read(Sms),
    Delete(Vec<u32>),
    At { command: String, reply: Vec<String> },
    Expect(String),
    Send(Vec<String>),
    Webhook(u16),
    HoldWebhook,
    Respond(u16),
    Quiet,
}

impl Script {
    fn modem_lines(&self) -> Vec<&str> {
        let mut lines = Vec::new();
        for event in &self.events {
            match event {
                Event::Scan(messages) => lines.extend(messages.iter().map(|sms| sms.pdu.as_str())),
                Event::Read(sms) | Event::Notify(sms) => lines.push(sms.pdu.as_str()),
                Event::At { reply, .. } | Event::Send(reply) => {
                    lines.extend(reply.iter().map(String::as_str));
                }
                _ => {}
            }
        }
        lines
    }
}

struct Connection {
    modem: Modem,
    port: String,
    #[cfg(target_os = "linux")]
    index: usize,
}

struct Worker {
    child: storage_audit::Child,
    cwd: TempDir,
    receiver: Option<String>,
    service: Option<String>,
}

struct Runner<'a> {
    script: &'a Script,
    hook: Webhook,
    commands: Commands,
    selected: String,
    devices: BTreeMap<String, Connection>,
    workers: BTreeMap<String, Worker>,
    #[cfg(target_os = "linux")]
    next_index: usize,
}

pub fn run(script: &Script, usb: Option<PathBuf>) -> Result<String> {
    ensure!(!script.events.is_empty(), "empty event script");
    let hook = Webhook::new()?;
    let mut runner = Runner {
        script,
        commands: Commands::new(usb, &hook.url())?,
        hook,
        selected: String::new(),
        devices: BTreeMap::new(),
        workers: BTreeMap::new(),
        #[cfg(target_os = "linux")]
        next_index: 0,
    };
    let pdus = transcript::pdu_labels(script.modem_lines());
    let mut steps = Vec::new();
    for (i, event) in script.events.iter().enumerate() {
        let input_follows = matches!(script.events.get(i + 1), Some(Event::Input(_)));
        let mut out = Step::new(&pdus);
        runner
            .step(event, input_follows, &mut out)
            .with_context(|| format!("event {}", i + 1))?;
        steps.push(out.finish(i + 1));
    }
    ensure!(!runner.commands.pending(), "script ended at a CLI prompt");
    runner.hook.check_complete()?;
    for (name, connection) in &mut runner.devices {
        if !runner.workers.contains_key(name) {
            connection.modem.quiet()?;
        }
    }
    let names = runner.workers.keys().cloned().collect::<Vec<_>>();
    for name in names {
        runner.stop(&name)?;
    }
    runner.hook.quiet()?;
    Ok(steps.join("\n\n"))
}

impl Runner<'_> {
    fn step(&mut self, event: &Event, input_follows: bool, out: &mut Step<'_>) -> Result<()> {
        if self.commands.pending() {
            ensure!(
                matches!(
                    event,
                    Event::Input(_) | Event::Connect(_) | Event::Disconnect(_)
                ),
                "expected CLI input"
            );
        }
        let name = self.selected.clone();
        let worker = || {
            self.workers
                .get(&name)
                .context("start the selected modem first")
        };
        match event {
            Event::Connect(name) => {
                let port = self.connect(name)?;
                out.title = format!("connect [{name}]  {port}");
            }
            Event::Disconnect(name) => {
                self.disconnect(name)?;
                out.device("disconnect", name);
            }
            Event::Device(name) => {
                ensure!(
                    self.devices.contains_key(name) || self.workers.contains_key(name),
                    "unknown modem"
                );
                self.selected.clone_from(name);
                out.device("device", name);
            }
            Event::Cli(args) => self.cli(args, input_follows, out)?,
            Event::Input(text) => {
                let exit = self.commands.input(text, &self.hook.url(), out)?;
                self.complete_cli(exit, out)?;
            }
            Event::Start => self.start(None, out.device("start", &name))?,
            Event::Stop => {
                let code = self.stop(&name)?;
                out.title = format!("stop [{name}]  (exit {code})");
            }
            Event::Restart => {
                let service = worker()?.service.clone();
                self.stop(&name)?;
                self.start(service, out.device("restart", &name))?;
            }
            Event::Webhook(status) => {
                self.hook.receive(
                    &name,
                    worker()?.receiver.as_deref(),
                    out.device("webhook", &name),
                )?;
                self.hook.respond(&name, *status)?;
                out.title.push_str(&format!("  -> HTTP {status}"));
            }
            Event::HoldWebhook => {
                self.hook.receive(
                    &name,
                    worker()?.receiver.as_deref(),
                    out.device("hold_webhook", &name),
                )?;
            }
            Event::Respond(status) => {
                self.hook.respond(&name, *status)?;
                out.title = format!("respond [{name}]  -> HTTP {status}");
            }
            Event::Quiet => {
                self.modem()?.quiet()?;
                self.hook.quiet()?;
                out.device("quiet", &name);
            }
            Event::Scan(messages) => self.modem()?.scan(messages, out.device("scan", &name))?,
            Event::Notify(sms) => self.modem()?.notify(sms, out.device("notify", &name))?,
            Event::Read(sms) => self.modem()?.read(sms, out.device("read", &name))?,
            Event::Delete(slots) => self.modem()?.delete(slots, out.device("delete", &name))?,
            Event::At { command, reply } => {
                self.modem()?.at(command, reply, out.device("at", &name))?
            }
            Event::Expect(command) => self
                .modem()?
                .expect_command(command, out.device("expect", &name))?,
            Event::Send(lines) => self.modem()?.send(lines, out.device("send", &name))?,
        }
        Ok(())
    }

    fn modem(&mut self) -> Result<&mut Modem> {
        ensure!(
            self.workers.contains_key(&self.selected),
            "start the selected modem first"
        );
        let connection = self
            .devices
            .get_mut(&self.selected)
            .context("modem disconnected")?;
        Ok(&mut connection.modem)
    }

    fn connect(&mut self, name: &str) -> Result<String> {
        ensure!(
            !name.is_empty()
                && name.len() <= 21
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
            "invalid modem name"
        );
        ensure!(!self.devices.contains_key(name), "modem already connected");
        let modem = Modem::connect()?;
        #[cfg(target_os = "linux")]
        let index = self.next_index;
        #[cfg(target_os = "linux")]
        let port = if let Some(root) = self.commands.usb() {
            self.next_index += 1;
            crate::usb::attach(root, name, index, modem.port())?
        } else {
            modem.port().to_owned()
        };
        #[cfg(not(target_os = "linux"))]
        let port = modem.port().to_owned();
        let display = if port == modem.port() {
            let label = format!("$PORT({name})");
            self.commands.remember_port(&port, &label);
            label
        } else {
            port.clone()
        };
        self.devices.insert(
            name.to_owned(),
            Connection {
                modem,
                port,
                #[cfg(target_os = "linux")]
                index,
            },
        );
        self.selected = name.to_owned();
        Ok(display)
    }

    fn disconnect(&mut self, name: &str) -> Result<()> {
        let mut connection = self
            .devices
            .remove(name)
            .context("modem is not connected")?;
        connection.modem.check_reply()?;
        connection.modem.quiet()?;
        #[cfg(target_os = "linux")]
        if let Some(root) = self.commands.usb() {
            crate::usb::detach(root, name, connection.index)?;
        }
        Ok(())
    }

    fn start(&mut self, service: Option<String>, out: &mut Step<'_>) -> Result<()> {
        // Resolve a unit by the port actually saved by device add. Fixture
        // names identify hardware and need not match the systemd instance.
        let (receiver, registration) = if let Some(instance) = &service {
            let device = self
                .commands
                .registrations
                .get(instance)
                .context("unknown service")?;
            ensure!(
                device.webhook_url == self.hook.url(),
                "service must target this scenario's loopback webhook"
            );
            self.selected = self
                .devices
                .iter()
                .find(|(_, conn)| conn.port == device.port)
                .context("registered port is not connected")?
                .0
                .clone();
            (
                Some(device.receiver.clone()),
                Some((instance, File::open(self.commands.config())?)),
            )
        } else {
            (self.script.receivers.get(&self.selected).cloned(), None)
        };
        let name = &self.selected;
        ensure!(!self.workers.contains_key(name), "bridge already running");
        let conn = self
            .devices
            .get_mut(name)
            .context("connect the modem before starting the bridge")?;
        let cwd = tempfile::tempdir()?;
        fs::set_permissions(cwd.path(), fs::Permissions::from_mode(0o500))?;
        let child = trace::spawn(Some(conn.modem.port().into()), |cmd| {
            cmd.current_dir(cwd.path())
                .env("TMPDIR", cwd.path())
                .env("SMSBRIDGE_DATABASE", cwd.path().join("legacy.sqlite3"))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some((instance, input)) = registration {
                cmd.env_remove("SMSBRIDGE_SERIAL_PORT")
                    .args(["run", instance])
                    .stdin(input);
            } else {
                cmd.env("SMSBRIDGE_WEBHOOK_URL", self.hook.url()).env(
                    "SMSBRIDGE_HEALTH_INTERVAL_SECS",
                    if self.script.heartbeat { "300" } else { "0" },
                );
                if let Some(value) = &receiver {
                    cmd.env("SMSBRIDGE_RECEIVER", value);
                }
                if let Some(seconds) = self.script.multipart_timeout_secs {
                    cmd.env("SMSBRIDGE_MULTIPART_TIMEOUT_SECS", seconds.to_string());
                }
                #[cfg(target_os = "macos")]
                cmd.env("SMSBRIDGE_BAUD_RATE", "0");
            }
        })?;
        self.workers.insert(
            name.to_owned(),
            Worker {
                child,
                cwd,
                receiver,
                service,
            },
        );
        conn.modem.initialize(self.script.manual_storage, out)
    }

    fn stop(&mut self, name: &str) -> Result<i32> {
        self.hook.check_device(name)?;
        let mut worker = self.workers.remove(name).context("bridge not running")?;
        if let Some(conn) = self.devices.get_mut(name) {
            conn.modem.check_reply()?;
            conn.modem.quiet()?;
        }
        worker.child.terminate()?;
        let output = worker.child.wait(TIMEOUT)?;
        ensure!(
            output.status.success() && output.stdout.is_empty(),
            "bridge failed or produced unexpected stdout"
        );
        let log = String::from_utf8(output.stderr)?;
        self.commands.check_output(&log)?;
        self.hook.check_output(&log)?;
        if let Some(receiver) = worker.receiver {
            ensure!(!log.contains(&receiver), "receiver leaked in bridge output");
        }
        ensure!(
            worker.cwd.path().read_dir()?.next().is_none(),
            "bridge wrote files"
        );
        output.status.code().context("bridge killed by signal")
    }

    fn cli(&mut self, args: &[String], input_follows: bool, out: &mut Step<'_>) -> Result<()> {
        ensure!(!args.is_empty(), "use start to launch a foreground bridge");
        if let [command, name] = args
            && command == "run"
            && !name.starts_with('-')
        {
            ensure!(
                cfg!(target_os = "linux"),
                "registered services require Linux"
            );
            self.start(Some(name.clone()), out)?;
            out.device("cli", &self.selected).cli(args);
            return Ok(());
        }
        let discover = self.commands.usb().is_some()
            && matches!(args, [device,add,name,..] if device=="device" && add=="add" && !name.starts_with('-') && !self.commands.registrations.contains_key(name))
            && !args
                .iter()
                .any(|s| s == "--port" || s.starts_with("--port=") || s == "--help" || s == "-h");
        let port = self.devices.get(&self.selected).map(|c| c.port.as_str());
        let exit =
            self.commands
                .start(args, port, &self.hook.url(), input_follows || discover, out)?;
        #[cfg(target_os = "linux")]
        let exit = if self.commands.pending() {
            if discover {
                self.probe(out)?;
            }
            self.commands.prompt(out)?
        } else {
            exit
        };
        self.complete_cli(exit, out)
    }

    #[cfg(target_os = "linux")]
    fn probe(&mut self, out: &mut Step<'_>) -> Result<()> {
        let mut devices = self
            .devices
            .iter_mut()
            .filter(|(_, conn)| {
                !self
                    .commands
                    .registrations
                    .values()
                    .any(|d| d.port == conn.port)
            })
            .collect::<Vec<_>>();
        devices.sort_by_key(|(_, conn)| conn.index);
        if devices.is_empty() {
            out.lines.push("probes  (none)".into());
        }
        for (name, conn) in devices {
            let mut traffic = out.block();
            conn.modem.probe(&mut traffic)?;
            out.nested(format!("probe [{name}]"), traffic);
        }
        Ok(())
    }

    fn complete_cli(&mut self, exit: Option<i32>, out: &mut Step<'_>) -> Result<()> {
        if let Some(root) = self.commands.usb()
            && exit == Some(0)
        {
            // systemctl records unit state in the isolated /run. Execute the
            // service processes here so the storage audit follows them.
            let mut active = std::collections::BTreeSet::new();
            for file in fs::read_dir(root.join("run"))? {
                let name = file?.file_name();
                if let Some(unit) = name
                    .to_string_lossy()
                    .strip_prefix("smsbridge@")
                    .and_then(|name| name.strip_suffix(".service.active"))
                {
                    active.insert(unit.to_owned());
                }
            }
            let running = self
                .workers
                .iter()
                .filter_map(|(name, worker)| Some((name.clone(), worker.service.clone()?)))
                .collect::<Vec<_>>();
            for (name, unit) in running {
                if !active.remove(&unit) {
                    let code = self.stop(&name)?;
                    out.lines.push(format!("stopped {unit}  (exit {code})"));
                }
            }
            for unit in active {
                let mut traffic = out.block();
                self.start(Some(unit.clone()), &mut traffic)?;
                out.nested(format!("started {unit} [{}]", self.selected), traffic);
            }
        }
        Ok(())
    }
}
