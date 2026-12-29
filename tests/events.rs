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
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::{
    TIMEOUT,
    commands::Commands,
    device::{Modem, Sms},
    trace,
    webhook::Webhook,
};

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    #[default]
    Any,
    Linux,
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
    pub fn modem_lines(&self) -> Vec<&str> {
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

pub fn run(script: &Script, usb: Option<PathBuf>) -> Result<Vec<Value>> {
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
    let mut transcript = Vec::new();
    for (i, event) in script.events.iter().enumerate() {
        let input_follows = matches!(script.events.get(i + 1), Some(Event::Input(_)));
        let entry = runner
            .step(event, input_follows)
            .with_context(|| format!("event {}", i + 1))?;
        transcript.push(entry);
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
    Ok(transcript)
}

impl Runner<'_> {
    fn step(&mut self, event: &Event, input_follows: bool) -> Result<Value> {
        if self.commands.pending() {
            ensure!(
                matches!(
                    event,
                    Event::Input(_) | Event::Connect(_) | Event::Disconnect(_)
                ),
                "expected CLI input"
            );
        }
        match event {
            Event::Connect(name) => return self.connect(name),
            Event::Disconnect(name) => return self.disconnect(name),
            Event::Device(name) => {
                ensure!(
                    self.devices.contains_key(name) || self.workers.contains_key(name),
                    "unknown modem"
                );
                self.selected.clone_from(name);
                return Ok(json!({"event":"device","device":name}));
            }
            Event::Cli(args) => return self.cli(args, input_follows),
            Event::Input(text) => {
                let mut result = self.commands.input(text, &self.hook.url())?;
                self.complete_cli(&mut result)?;
                return Ok(result);
            }
            _ => {}
        }
        let name = self.selected.clone();
        ensure!(!name.is_empty(), "connect a modem first");
        if matches!(event, Event::Start) {
            return Ok(json!({"event":"start","device":name,"exchanges":self.start(None)?}));
        }
        let worker = self
            .workers
            .get(&name)
            .context("start the selected modem first")?;
        let mut result = match event {
            Event::Stop => {
                let mut stopped = self.stop(&name)?;
                stopped["event"] = json!("stop");
                stopped
            }
            Event::Restart => {
                let service = worker.service.clone();
                self.stop(&name)?;
                json!({"event":"restart","exchanges":self.start(service)?})
            }
            Event::Webhook(status) => {
                let request = self.hook.receive(&name, worker.receiver.as_deref())?;
                self.hook.respond(&name, *status)?;
                json!({"event":"webhook","status":status,"request":request})
            }
            Event::HoldWebhook => {
                let request = self.hook.receive(&name, worker.receiver.as_deref())?;
                json!({"event":"hold_webhook","request":request})
            }
            Event::Respond(status) => {
                self.hook.respond(&name, *status)?;
                json!({"event":"respond","status":status})
            }
            Event::Quiet => {
                self.devices
                    .get_mut(&name)
                    .context("modem disconnected")?
                    .modem
                    .quiet()?;
                self.hook.quiet()?;
                json!({"event":"quiet"})
            }
            _ => {
                let modem = &mut self
                    .devices
                    .get_mut(&name)
                    .context("modem disconnected")?
                    .modem;
                let kind = match event {
                    Event::Scan(messages) => {
                        modem.scan(messages)?;
                        "scan"
                    }
                    Event::Notify(sms) => {
                        modem.notify(sms)?;
                        "notify"
                    }
                    Event::Read(sms) => {
                        modem.read(sms)?;
                        "read"
                    }
                    Event::Delete(slots) => {
                        modem.delete(slots)?;
                        "delete"
                    }
                    Event::At { command, reply } => {
                        let actual = modem.expect_command(command)?;
                        modem.send(reply)?;
                        return Ok(
                            json!({"event":"at","device":name,"command":actual,"reply":reply}),
                        );
                    }
                    Event::Expect(command) => {
                        let actual = modem.expect_command(command)?;
                        return Ok(json!({"event":"expect","device":name,"command":actual}));
                    }
                    Event::Send(lines) => {
                        modem.send(lines)?;
                        return Ok(json!({"event":"send","device":name,"lines":lines}));
                    }
                    _ => unreachable!(),
                };
                json!({"event":kind,"exchanges":modem.take_exchanges()})
            }
        };
        result["device"] = json!(name);
        Ok(result)
    }

    fn connect(&mut self, name: &str) -> Result<Value> {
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
        Ok(json!({"event":"connect","device":name,"port":display}))
    }

    fn disconnect(&mut self, name: &str) -> Result<Value> {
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
        Ok(json!({"event":"disconnect","device":name}))
    }

    fn start(&mut self, service: Option<String>) -> Result<Vec<Value>> {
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
        conn.modem.initialize(self.script.manual_storage)?;
        Ok(conn.modem.take_exchanges())
    }

    fn stop(&mut self, name: &str) -> Result<Value> {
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
        Ok(json!({"exit_code":output.status.code()}))
    }

    fn cli(&mut self, args: &[String], input_follows: bool) -> Result<Value> {
        ensure!(!args.is_empty(), "use start to launch a foreground bridge");
        if let [command, name] = args
            && command == "run"
        {
            ensure!(
                cfg!(target_os = "linux"),
                "registered services require Linux"
            );
            let start = self.start(Some(name.clone()))?;
            return Ok(json!({"event":"cli","args":args,"device":self.selected,"exchanges":start}));
        }
        let discover = self.commands.usb().is_some()
            && matches!(args, [device,add,name,..] if device=="device" && add=="add" && !name.starts_with('-') && !self.commands.registrations.contains_key(name))
            && !args
                .iter()
                .any(|s| s == "--port" || s.starts_with("--port=") || s == "--help" || s == "-h");
        let port = self.devices.get(&self.selected).map(|c| c.port.as_str());
        let mut entry =
            self.commands
                .start(args, port, &self.hook.url(), input_follows || discover)?;
        #[cfg(target_os = "linux")]
        if self.commands.pending() {
            if discover {
                let mut probes = Vec::new();
                let mut devices = self.devices.iter_mut().collect::<Vec<_>>();
                devices.sort_by_key(|(_, connection)| connection.index);
                for (name, connection) in devices {
                    if !self
                        .commands
                        .registrations
                        .values()
                        .any(|device| device.port == connection.port)
                    {
                        connection.modem.probe()?;
                        probes.push(
                            json!({"device":name, "exchanges":connection.modem.take_exchanges()}),
                        );
                    }
                }
                entry["probes"] = json!(probes);
            }
            self.commands.prompt(&mut entry)?;
        }
        self.complete_cli(&mut entry)?;
        Ok(entry)
    }

    fn complete_cli(&mut self, entry: &mut Value) -> Result<()> {
        if let Some(root) = self.commands.usb()
            && entry["exit_code"] == 0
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
                    entry["stopped"][&unit] = self.stop(&name)?;
                }
            }
            for unit in active {
                let start = self.start(Some(unit.clone()))?;
                entry["started"][&unit] = json!({"device":self.selected, "exchanges":start});
            }
        }
        Ok(())
    }
}
