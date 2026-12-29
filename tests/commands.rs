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
use tempfile::TempDir;

#[cfg(target_os = "linux")]
use crate::terminal::Terminal;
use crate::{
    TIMEOUT,
    transcript::{self, Step},
};

const HIDDEN: &str = "<redacted>";

#[derive(PartialEq, serde::Deserialize)]
pub struct Registration {
    pub port: String,
    pub receiver: String,
    pub webhook_url: String,
}

pub enum Launch {
    Exited(i32),
    #[cfg(target_os = "linux")]
    Interactive {
        discover: bool,
    },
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
        let (root, image) = match usb {
            Some(root) => (root, None),
            None => {
                let image = crate::fixture::systemd_image()?;
                (image.path().to_owned(), Some(image))
            }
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

    fn prepare(
        &mut self,
        args: &[String],
        port: Option<&str>,
        out: &mut Step<'_>,
    ) -> Result<Command> {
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
            if let Some((flag @ ("--receiver" | "--webhook"), value)) = arg.split_once('=') {
                self.private.push(value.to_owned());
                shown[index] = format!("{flag}={HIDDEN}");
            }
            cmd.arg(if arg == "$PORT" {
                port.context("connect a modem first")?
            } else {
                arg
            });
        }
        out.title = "cli".into();
        out.cli(&shown);
        Ok(cmd)
    }

    pub fn start(
        &mut self,
        args: &[String],
        port: Option<&str>,
        url: &str,
        input_follows: bool,
        out: &mut Step<'_>,
    ) -> Result<Launch> {
        ensure!(!self.pending(), "previous CLI command needs input");
        let mut cmd = self.prepare(args, port, out)?;
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let add = match args.as_slice() {
            ["device", "add", name, ..] if !name.starts_with('-') => Some(*name),
            _ => None,
        };
        if let Some(name) = add {
            // Some deployments use the public instance name as the receiver.
            self.public_names.push(name.to_owned());
        }
        let register = add.is_some_and(|name| !self.registrations.contains_key(name))
            && !args.iter().any(|s| {
                matches!(*s, "--help" | "-h" | "--webhook") || s.starts_with("--webhook=")
            });
        let has_port = args
            .iter()
            .any(|s| *s == "--port" || s.starts_with("--port="));
        let discover = register && !has_port && self.usb().is_some();
        if input_follows || discover {
            ensure!(add.is_some(), "only device add prompts for input");
            #[cfg(target_os = "linux")]
            {
                self.terminal = Some(Terminal::spawn(cmd)?);
                return Ok(Launch::Interactive { discover });
            }
            #[cfg(not(target_os = "linux"))]
            anyhow::bail!("interactive device management requires Linux");
        }

        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        if add.is_some() {
            let (reader, mut writer) = pipe()?;
            writeln!(writer, "{url}")?;
            drop(writer);
            cmd.stdin(reader);
        }

        // Only commands that can change the staged image bypass the write audit.
        let output = match args.as_slice() {
            #[cfg(target_os = "linux")]
            ["--install"] => {
                let output = crate::terminal::run(cmd)?;
                if let Some(before) = &self.before {
                    ensure!(
                        &fs::read(self.config())? == before,
                        "reinstall changed the configuration"
                    );
                }
                output
            }
            #[cfg(target_os = "linux")]
            ["device", "remove", name] if self.registrations.contains_key(*name) => {
                crate::terminal::run(cmd)?
            }
            #[cfg(target_os = "linux")]
            _ if register && has_port => crate::terminal::run(cmd)?,
            _ => storage_audit::spawn(cmd, None)?.wait(TIMEOUT)?,
        };
        let lines = |bytes| -> Result<Vec<String>> {
            Ok(String::from_utf8(bytes)?
                .lines()
                .map(str::to_owned)
                .collect())
        };
        let exit = output.status.code().context("command killed by signal")?;
        self.record(
            out,
            lines(output.stdout)?,
            lines(output.stderr)?,
            Some(exit),
        )?;
        Ok(Launch::Exited(exit))
    }

    #[cfg(target_os = "linux")]
    pub fn prompt(&mut self, out: &mut Step<'_>) -> Result<Option<i32>> {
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
        self.record(out, screen.stdout, screen.stderr, screen.exit_code)?;
        Ok(screen.exit_code)
    }

    pub fn input(&mut self, input: &str, url: &str, out: &mut Step<'_>) -> Result<Option<i32>> {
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
            let shown = if self.hidden || input == "$WEBHOOK_URL" {
                HIDDEN
            } else {
                input
            };
            out.title = format!("input  {}", transcript::quoted(shown));
            terminal.input(line)?;
            self.prompt(out)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (input, url, out);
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
        out: &mut Step<'_>,
        stdout: Vec<String>,
        stderr: Vec<String>,
        exit: Option<i32>,
    ) -> Result<()> {
        for (stream, lines) in [("stderr", stderr), ("stdout", stdout)] {
            for text in lines {
                self.check_output(&text)?;
                let value = transcript::line(&self.normalize(&text));
                out.lines.push(format!("{stream} | {value}"));
            }
        }
        if let Some(code) = exit {
            out.title.push_str(&format!("  (exit {code})"));
            #[cfg(target_os = "linux")]
            self.configuration(out, code)?;
            #[cfg(not(target_os = "linux"))]
            ensure!(
                self.root.read_dir()?.next().is_none(),
                "CLI wrote to the staged image"
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn configuration(&mut self, out: &mut Step<'_>, code: i32) -> Result<()> {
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
        let empty = if config.devices.is_empty() {
            "  (no devices)"
        } else {
            ""
        };
        out.lines.push(format!("config  mode=0600{empty}"));
        for (name, device) in &config.devices {
            ensure!(
                !device.receiver.is_empty()
                    && !device.webhook_url.is_empty()
                    && !device.port.is_empty(),
                "incomplete registration"
            );
            // The transcript hides credentials, so verify them before redaction.
            if let Some(previous) = self.registrations.get(name) {
                ensure!(previous == device, "existing registration was modified");
            }
            let port = transcript::word(&self.normalize(&device.port));
            out.lines.push(format!(
                "  {name}  port={port}  receiver={HIDDEN}  webhook_url={HIDDEN}"
            ));
        }
        self.registrations = config.devices;
        self.before = Some(bytes);
        Ok(())
    }
}
