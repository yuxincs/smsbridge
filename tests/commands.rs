//! Run real CLI commands in a staged image or an isolated Linux namespace.
use std::{
    collections::BTreeMap,
    io::{Write, pipe},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};

#[cfg(target_os = "linux")]
use crate::{
    Event::*,
    terminal::{self, Terminal},
};
use crate::{
    Runner, TIMEOUT,
    transcript::{self, Step},
};
#[cfg(target_os = "linux")]
use rustix::event::{PollFd, PollFlags};
#[cfg(target_os = "linux")]
use std::fs;

const HIDDEN: &str = "<redacted>";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Cli,
    Admin,
    Tty,
}

#[derive(PartialEq, serde::Deserialize)]
pub struct Registration {
    pub port: String,
    pub receiver: String,
    pub webhook_url: String,
}

#[derive(Default)]
pub struct Registry {
    pub devices: BTreeMap<String, Registration>,
    pub ports: BTreeMap<String, String>,
    private: Vec<String>,
    public_names: Vec<String>,
    #[cfg(target_os = "linux")]
    before: Option<Vec<u8>>,
}

impl Registry {
    // Match only complete paths in the final column of "device list".
    fn normalize(&self, line: &str) -> String {
        let path = line.rsplit(' ').next().unwrap_or(line);
        match self.ports.get(path) {
            Some(label) => format!("{}{label}", &line[..line.len() - path.len()]),
            None => line.to_owned(),
        }
    }

    fn redact(&mut self, value: &str) -> &'static str {
        self.private.push(value.to_owned());
        HIDDEN
    }

    #[cfg(target_os = "linux")]
    fn check_config(&mut self, path: &Path, out: &mut Step<'_>, can_change: bool) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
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
        ensure!(
            can_change,
            "reinstall or unsuccessful command changed the configuration"
        );
        #[derive(serde::Deserialize)]
        struct Config {
            devices: BTreeMap<String, Registration>,
        }
        let config: Config = toml_edit::de::from_str(str::from_utf8(&bytes)?)
            .ok()
            .context("invalid generated configuration")?;
        let mut heading = "config  mode=0600".to_owned();
        if config.devices.is_empty() {
            heading.push_str("  (no devices)");
        }
        out.lines.push(heading);
        for (name, device) in &config.devices {
            ensure!(
                !device.receiver.is_empty()
                    && !device.webhook_url.is_empty()
                    && !device.port.is_empty(),
                "incomplete registration"
            );
            // The transcript hides credentials, so verify them before redaction.
            if let Some(previous) = self.devices.get(name) {
                ensure!(previous == device, "existing registration was modified");
            }
            let port = transcript::word(&self.normalize(&device.port));
            out.lines.push(format!(
                "  {name}  port={port}  receiver={HIDDEN}  webhook_url={HIDDEN}"
            ));
        }
        self.devices = config.devices;
        self.before = Some(bytes);
        Ok(())
    }
}

impl Runner<'_> {
    fn root(&self) -> Result<&Path> {
        self.usb
            .or_else(|| self.staged.as_ref().map(|dir| dir.path()))
            .context("no installation image")
    }

    pub fn config(&self) -> Result<PathBuf> {
        Ok(self.root()?.join("etc/smsbridge.toml"))
    }

    pub fn check_output(&self, text: &str) -> Result<()> {
        let protected = [self.hook.url.as_str(), "127.0.0.1", "private-token"];
        let private = self
            .registry
            .private
            .iter()
            .filter(|s| !self.registry.public_names.contains(s) && !s.is_empty());
        ensure!(
            !private
                .map(String::as_str)
                .chain(protected)
                .any(|s| text.contains(s)),
            "private data in process output"
        );
        Ok(())
    }

    pub fn cli(&mut self, mode: Mode, args: &[String], out: &mut Step<'_>) -> Result<()> {
        ensure!(!args.is_empty(), "use start to launch a foreground bridge");
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let args = args.as_slice();
        let mut cmd = self.prepare(args, out)?;
        let add = match args {
            ["device", "add", name, ..] if !name.starts_with('-') => Some(*name),
            _ => None,
        };
        if let Some(name) = add {
            // Public instance names may double as receiver labels.
            self.registry.public_names.push(name.to_owned());
            if mode != Mode::Tty {
                let (reader, mut writer) = pipe()?;
                writeln!(writer, "{}", self.hook.url)?;
                cmd.stdin(reader);
            }
        }

        // Only explicit administration in a disposable Linux image can bypass the audit.
        let install = args == ["--install"];
        let output = match mode {
            Mode::Cli => storage_audit::spawn(cmd, None)?.wait(TIMEOUT)?,
            #[cfg(target_os = "linux")]
            Mode::Admin => {
                let remove = matches!(args, ["device", "remove", name] if !name.starts_with('-'));
                ensure!(
                    install || add.is_some() || remove,
                    "invalid administration command"
                );
                terminal::run(cmd)?
            }
            #[cfg(target_os = "linux")]
            Mode::Tty => {
                ensure!(add.is_some(), "only device add can use a terminal");
                return self.dialogue(Terminal::spawn(cmd)?, out);
            }
            #[cfg(not(target_os = "linux"))]
            _ => anyhow::bail!("device management requires Linux"),
        };
        let code = output.status.code().context("command killed by signal")?;
        self.streams(
            out,
            str::from_utf8(&output.stdout)?,
            str::from_utf8(&output.stderr)?,
        )?;
        ensure!(
            mode != Mode::Admin || code == 0,
            "administration command failed"
        );
        self.exited(out, code, install)
    }

    fn prepare(&mut self, args: &[&str], out: &mut Step<'_>) -> Result<Command> {
        if self.usb.is_none() && self.staged.is_none() {
            self.staged = Some(crate::fixture::systemd_image()?);
        }
        let root = self.root()?;
        let mut cmd = crate::command(root);
        if self.usb.is_none() {
            cmd.env("DESTDIR", root);
        }
        out.title = "cli  smsbridge".into();
        let mut hidden = false;
        let port = self.modems.get(self.selected).map(|m| m.port.as_str());
        for &arg in args {
            ensure!(
                arg != "$WEBHOOK_URL" && !arg.contains("://"),
                "keep URLs out of command arguments"
            );
            cmd.arg(if arg == "$PORT" {
                port.context("connect a modem first")?
            } else {
                arg
            });
            let shown = match arg.split_once('=') {
                Some((flag @ ("--receiver" | "--webhook"), value)) => {
                    format!("{flag}={}", self.registry.redact(value))
                }
                _ if hidden => self.registry.redact(arg).into(),
                _ => transcript::word(arg),
            };
            hidden = matches!(arg, "--receiver" | "--webhook");
            out.title.push_str(&format!(" {shown}"));
        }
        Ok(cmd)
    }

    #[cfg(target_os = "linux")]
    fn dialogue(&mut self, mut tty: Terminal, out: &mut Step<'_>) -> Result<()> {
        loop {
            // Service only probes actually initiated by the CLI. A command may
            // instead prompt immediately, exit early or skip an occupied port.
            let mut ports: Vec<_> = self.modems.iter_mut().collect();
            ports.sort_by_key(|(_, modem)| modem.index);
            let screen = tty.read(|streams, deadline| {
                let mut fds: Vec<_> = ports
                    .iter()
                    .map(|(_, m)| PollFd::from_borrowed_fd(m.probe_fd(), PollFlags::IN))
                    .collect();
                fds.extend(streams);
                terminal::wait(&mut fds, deadline)?;
                if let Some(index) = fds[..ports.len()]
                    .iter()
                    .position(|fd| !fd.revents().is_empty())
                {
                    ensure!(
                        fds[index].revents().contains(PollFlags::IN),
                        "modem probe failed"
                    );
                    let (name, modem) = &mut ports[index];
                    let mut traffic = out.block();
                    modem.probe(&mut traffic)?;
                    out.nested(format!("probe [{name}]"), traffic);
                }
                Ok(())
            })?;
            let stderr = &screen.stderr;
            if out.lines.is_empty() && stderr.lines().any(|s| s == "Checking USB modems…") {
                out.lines.push("probes  (none)".into());
            }
            self.streams(out, &screen.stdout, stderr)?;
            if let Some(code) = screen.exit_code {
                return self.exited(out, code, false);
            }
            let input = loop {
                let next = self
                    .pending
                    .split_off_first()
                    .context("script ended at a CLI prompt")?;
                out.finish(&mut self.steps);
                match next {
                    Input(text) => break text.as_str(),
                    Connect(name) => self.connect(name, out)?,
                    Disconnect(name) => self.disconnect(name, out)?,
                    _ => anyhow::bail!("expected CLI input"),
                }
            };
            let choice = stderr
                .lines()
                .last()
                .unwrap_or_default()
                .starts_with("Choose a modem [");
            let (line, shown) = match input {
                "$WEBHOOK_URL" => (self.hook.url.as_str(), HIDDEN),
                _ if choice => (input, input),
                _ => (input, self.registry.redact(input)),
            };
            out.title = format!("input  {}", transcript::quoted(shown));
            tty.input(line)?;
        }
    }

    fn streams(&self, out: &mut Step<'_>, stdout: &str, stderr: &str) -> Result<()> {
        for (stream, content) in [("stderr", stderr), ("stdout", stdout)] {
            self.check_output(content)?;
            for text in content.lines() {
                let value = transcript::line(&self.registry.normalize(text));
                out.lines.push(format!("{stream} | {value}"));
            }
        }
        Ok(())
    }

    fn exited(&mut self, out: &mut Step<'_>, code: i32, install: bool) -> Result<()> {
        out.title.push_str(&format!("  (exit {code})"));
        #[cfg(target_os = "linux")]
        {
            let reinstall = install && self.registry.before.is_some();
            self.registry
                .check_config(&self.config()?, out, code == 0 && !reinstall)?;
            if let Some(root) = self.usb {
                self.services(root, code, out)?;
            }
        }
        #[cfg(not(target_os = "linux"))]
        ensure!(
            (!install || code != 0) && self.root()?.read_dir()?.next().is_none(),
            "unsupported installation or unexpected write to the staged image"
        );
        Ok(())
    }
}
