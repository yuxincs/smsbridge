//! Run CLI commands in a staged image or a private Linux mount namespace.
use std::{
    collections::BTreeMap,
    io::{Write, pipe},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(target_os = "linux")]
use std::fs;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::TIMEOUT;
#[cfg(target_os = "linux")]
use crate::terminal::Terminal;

const HIDDEN: &str = "<redacted>";

#[derive(serde::Deserialize)]
pub struct Registration {
    pub port: String,
    pub receiver: String,
    pub webhook_url: String,
}

pub struct Commands {
    pub registrations: BTreeMap<String, Registration>,
    ports: BTreeMap<String, String>,
    image: Option<TempDir>,
    root: PathBuf,
    private: Vec<String>,
    public_names: Vec<String>,
    #[cfg(target_os = "linux")]
    terminal: Option<Terminal>,
    #[cfg(target_os = "linux")]
    hidden: bool,
    #[cfg(target_os = "linux")]
    before: Option<Vec<u8>>,
}

impl Commands {
    pub fn new(usb: Option<PathBuf>, url: &str) -> Result<Self> {
        let image = if usb.is_none() {
            let image = tempfile::tempdir()?;
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::PermissionsExt;
                let stub = image.path().join("usr/lib/systemd/systemd");
                fs::create_dir_all(stub.parent().unwrap())?;
                fs::write(&stub, "#!/bin/sh\nexit 1\n")?;
                fs::set_permissions(stub, fs::Permissions::from_mode(0o755))?;
            }
            Some(image)
        } else {
            None
        };
        let root = match &image {
            Some(dir) => dir.path().to_owned(),
            None => usb.context("missing USB root")?,
        };
        Ok(Self {
            registrations: BTreeMap::new(),
            ports: BTreeMap::new(),
            image,
            root,
            private: vec![url.into(), "127.0.0.1".into(), "private-token".into()],
            public_names: Vec::new(),
            #[cfg(target_os = "linux")]
            terminal: None,
            #[cfg(target_os = "linux")]
            hidden: false,
            #[cfg(target_os = "linux")]
            before: None,
        })
    }

    pub fn usb(&self) -> Option<&Path> {
        self.image.is_none().then_some(&self.root)
    }

    pub fn config(&self) -> PathBuf {
        self.root.join("etc/smsbridge.toml")
    }

    pub fn remember_port(&mut self, path: &str, label: &str) {
        self.ports.insert(path.into(), label.into());
    }

    // The CLI prints the serial port in the last column of "device list".
    // Match complete paths so /dev/pts/1 cannot corrupt /dev/pts/10.
    fn normalize(&self, line: &str) -> String {
        let path = line.rsplit(' ').next().unwrap_or(line);
        if let Some(label) = self.ports.get(path) {
            return format!("{}{label}", &line[..line.len() - path.len()]);
        }
        line.to_owned()
    }

    pub fn pending(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.terminal.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    pub fn start(
        &mut self,
        args: &[String],
        port: Option<&str>,
        url: &str,
        interactive: bool,
    ) -> Result<Value> {
        ensure!(!self.pending(), "previous CLI command needs input");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_smsbridge"));
        cmd.env_clear().current_dir(&self.root);
        if let Some(dir) = &self.image {
            cmd.env("DESTDIR", dir.path());
        }
        let mut shown = args.to_vec();
        for (index, arg) in args.iter().enumerate() {
            ensure!(
                arg != "$WEBHOOK_URL" && !arg.contains("://"),
                "keep URLs out of command arguments"
            );
            if index > 0 && matches!(args[index - 1].as_str(), "--receiver" | "--webhook") {
                self.private.push(arg.clone());
                shown[index] = HIDDEN.to_owned();
            }
            if let Some(receiver) = arg.strip_prefix("--receiver=") {
                self.private.push(receiver.to_owned());
                shown[index] = format!("--receiver={HIDDEN}");
            }
            if let Some(token) = arg.strip_prefix("--webhook=") {
                self.private.push(token.to_owned());
                shown[index] = format!("--webhook={HIDDEN}");
            }
            cmd.arg(if arg == "$PORT" {
                port.context("connect a modem first")?
            } else {
                arg
            });
        }
        let mut event = json!({"event":"cli","args":shown});
        let add = matches!(args, [device, add, ..] if device == "device" && add == "add");
        if let [device, subcommand, name, ..] = args
            && device == "device"
            && subcommand == "add"
            && !name.starts_with('-')
        {
            // Some deployments use the public instance name as the receiver.
            self.public_names.push(name.clone());
        }
        if interactive {
            ensure!(add, "only device add prompts for input");
            #[cfg(target_os = "linux")]
            {
                self.terminal = Some(Terminal::spawn(cmd)?);
                return Ok(event);
            }
            #[cfg(not(target_os = "linux"))]
            anyhow::bail!("interactive device management requires Linux");
        }

        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        if add {
            let (reader, mut writer) = pipe()?;
            writeln!(writer, "{url}")?;
            drop(writer);
            cmd.stdin(reader);
        }
        // Exempt the commands which need to modify the test image. Help
        // and malformed options also exercise the storage audit.
        let audited = |cmd| storage_audit::spawn(cmd, None)?.wait(TIMEOUT);
        #[cfg(target_os = "linux")]
        let output = if matches!(args, [flag] if flag == "--install")
            || matches!(args, [device, remove, _] if device == "device" && remove == "remove")
            || (add
                && args.get(2).is_some_and(|name| !name.starts_with('-'))
                && !args
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--webhook")))
        {
            crate::terminal::run(cmd)?
        } else {
            audited(cmd)?
        };
        #[cfg(not(target_os = "linux"))]
        let output = audited(cmd)?;
        let lines = |bytes| -> Result<Vec<String>> {
            Ok(String::from_utf8(bytes)?
                .lines()
                .map(str::to_owned)
                .collect())
        };
        self.record(
            &mut event,
            lines(output.stdout)?,
            lines(output.stderr)?,
            Some(output.status.code().context("command killed by signal")?),
        )?;
        Ok(event)
    }

    #[cfg(target_os = "linux")]
    pub fn prompt(&mut self, event: &mut Value) -> Result<()> {
        let screen = self
            .terminal
            .as_mut()
            .context("no active terminal")?
            .read()?;
        self.hidden = screen
            .stderr
            .last()
            .is_none_or(|s| !s.starts_with("Choose a modem ["));
        if screen.exit_code.is_some() {
            self.terminal = None;
        }
        self.record(event, screen.stdout, screen.stderr, screen.exit_code)
    }

    pub fn input(&mut self, input: &str, url: &str) -> Result<Value> {
        #[cfg(target_os = "linux")]
        {
            let terminal = self
                .terminal
                .as_mut()
                .context("no CLI prompt waiting for input")?;
            let line = if input == "$WEBHOOK_URL" { url } else { input };
            if self.hidden {
                self.private.push(line.to_owned());
            }
            let mut event = json!({"event":"input","value": if self.hidden || input == "$WEBHOOK_URL" { HIDDEN } else { input }});
            terminal.input(line)?;
            self.prompt(&mut event)?;
            Ok(event)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (input, url);
            anyhow::bail!("interactive device management requires Linux");
        }
    }

    pub fn check_output(&self, text: &str) -> Result<()> {
        ensure!(
            !self
                .private
                .iter()
                .any(|s| !s.is_empty() && !self.public_names.contains(s) && text.contains(s)),
            "private data in process output"
        );
        Ok(())
    }

    fn record(
        &mut self,
        event: &mut Value,
        stdout: Vec<String>,
        stderr: Vec<String>,
        exit: Option<i32>,
    ) -> Result<()> {
        for (key, lines) in [("stdout", stdout), ("stderr", stderr)] {
            for line in &lines {
                self.check_output(line)?;
            }
            if !lines.is_empty() {
                event[key] = json!(
                    lines
                        .iter()
                        .map(|line| self.normalize(line))
                        .collect::<Vec<_>>()
                );
            }
        }
        if let Some(code) = exit {
            event["exit_code"] = json!(code);
            #[cfg(target_os = "linux")]
            self.configuration(event, code)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn configuration(&mut self, event: &mut Value, code: i32) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let path = self.config();
        if !path.try_exists()? {
            ensure!(self.before.is_none(), "configuration was lost");
            return Ok(());
        }
        let stat = path.symlink_metadata()?;
        ensure!(
            stat.is_file()
                && stat.mode() & 0o7777 == 0o600
                && stat.uid() == rustix::process::geteuid().as_raw(),
            "configuration must be a private regular file"
        );
        let bytes = fs::read(path)?;
        if self.before.as_ref() == Some(&bytes) {
            return Ok(());
        }
        ensure!(code == 0, "unsuccessful command changed the configuration");
        #[derive(serde::Deserialize)]
        struct Config {
            devices: BTreeMap<String, Registration>,
        }
        let config: Config = toml_edit::de::from_str(str::from_utf8(&bytes)?)
            .ok()
            .context("invalid generated configuration")?;
        let mut entries = json!({});
        for (name, device) in &config.devices {
            ensure!(
                !device.receiver.is_empty()
                    && !device.webhook_url.is_empty()
                    && !device.port.is_empty(),
                "incomplete registration"
            );
            entries[name] = json!({
                "port": self.normalize(&device.port),
                "receiver": HIDDEN,
                "webhook_url": HIDDEN,
            });
        }
        self.registrations = config.devices;
        event["config"] = json!({"mode":"0600","devices":entries});
        self.before = Some(bytes);
        Ok(())
    }
}
