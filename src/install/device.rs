//! Manage named modems in the shared configuration and their systemd units.
use std::{
    fs::File,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

use super::{
    BINARY_PATH, CONFIG_PATH, TEMPLATE_PATH, Target, discovery, installed_config, regular_file,
    stage, systemctl, target,
};
use crate::{
    cli::Device,
    config::{
        Config, Registry, check_name, check_port,
        load::{self, ConfigFile},
    },
};

pub fn run(command: Device) -> Result<()> {
    let target = target()?;
    let etc = target.root.join("etc");
    let path = target.root.join(CONFIG_PATH);
    let template = target.root.join(TEMPLATE_PATH);
    ensure!(
        etc.symlink_metadata().is_ok_and(|m| m.is_dir())
            && regular_file(&template)?.is_some()
            && super::executable(&target.root.join(BINARY_PATH)),
        "run smsbridge --install first"
    );

    // The configuration inode changes on each atomic replacement. Lock the
    // unit template instead, leaving it unlocked during interactive prompts.
    let lock = File::open(template)?;
    match command {
        Device::List => {
            lock.lock_shared()?;
            target.list(required_config(&path)?.registry())
        }
        Device::Add {
            name,
            port,
            receiver,
        } => {
            check_name(&name)?;
            let Some(port) = target.select_port(load_for_add(&path, &name)?.registry(), port)?
            else {
                return Ok(());
            };
            check_port(&port.path)?;
            let credentials = load::credentials(receiver)?;
            if credentials.uses_http {
                eprintln!("Warning! {}", crate::HTTP_WARNING);
            }

            lock.lock()?;
            // Other registrations or a USB reconnect may have happened while
            // the operator was choosing a modem and entering credentials.
            port.verify()?;
            let file = load_for_add(&path, &name)?;
            let requested = target.resolve(&port.path);
            for (unit, config) in target.assignments(file.registry())? {
                let existing = target.resolve(&config.port);
                ensure!(
                    existing != requested && !port.is_sibling(&existing),
                    "serial port already assigned to {unit}"
                );
                ensure!(
                    config.receiver.as_ref() != Some(&credentials.receiver),
                    "receiver already assigned to {unit}"
                );
            }
            let edited = file.add(&name, &port.path, &credentials)?;
            save(&path, &edited)?;

            let unit = device_unit(&name);
            if let Some(ctl) = target.systemctl {
                enable(ctl, &unit).with_context(|| {
                    format!("configuration saved, check {unit} and retry with systemctl enable and start")
                })?;
                println!("Enabled and started {unit}.");
            } else {
                println!("Staged {name}. Enable {unit} after boot.");
            }
            Ok(())
        }
        Device::Remove { name } => {
            check_name(&name)?;
            lock.lock()?;
            let edited = required_config(&path)?.remove(&name)?;
            if let Some(ctl) = target.systemctl {
                let unit = device_unit(&name);
                disable(ctl, &unit)
                    .context("could not disable the service, configuration retained")?;
            }
            save(&path, &edited)?;
            println!("Removed {name}.");
            Ok(())
        }
    }
}

fn device_unit(name: &str) -> String {
    format!("smsbridge@{name}.service")
}

fn required_config(path: &Path) -> Result<ConfigFile> {
    installed_config(path)?.context("missing smsbridge.yaml, run smsbridge --install first")
}

fn load_for_add(path: &Path, name: &str) -> Result<ConfigFile> {
    let file = required_config(path)?;
    ensure!(
        !file.registry().devices.contains_key(name),
        "device already registered"
    );
    Ok(file)
}

fn save(path: &Path, document: &str) -> Result<()> {
    stage(path, document.as_bytes(), 0o600)?
        .persist(path)
        .context("updating smsbridge.yaml")?;
    Ok(())
}

impl Target {
    fn list(&self, entries: &Registry) -> Result<()> {
        if entries.devices.is_empty() {
            println!("No devices registered.");
            return Ok(());
        }
        let width = entries
            .devices
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0)
            .max(4);
        println!("{:width$}  {:12}  PORT", "NAME", "SERVICE");
        for (name, config) in &entries.devices {
            let state = match self.systemctl {
                Some(ctl) => ServiceState::read(ctl, &device_unit(name))?.activity,
                None => "offline".to_owned(),
            };
            println!("{name:width$}  {state:12}  {}", config.port);
        }
        Ok(())
    }

    fn select_port(
        &self,
        entries: &Registry,
        port: Option<String>,
    ) -> Result<Option<discovery::Selection>> {
        if let Some(path) = load::registration_port(port)? {
            return Ok(Some(discovery::Selection::explicit(path)));
        }
        ensure!(
            self.systemctl.is_some(),
            "offline setup requires --port or SMSBRIDGE_SERIAL_PORT"
        );
        ensure!(
            io::stdin().is_terminal(),
            "non-interactive setup requires --port or SMSBRIDGE_SERIAL_PORT"
        );
        let used = self
            .assignments(entries)?
            .map(|(_, config)| self.resolve(&config.port))
            .collect();
        discovery::choose(&used)
    }

    // Resolve stable USB aliases only on the machine running the modem.
    fn resolve(&self, port: &str) -> PathBuf {
        if self.systemctl.is_some()
            && let Ok(real) = Path::new(port).canonicalize()
        {
            return real;
        }
        PathBuf::from(port)
    }

    // Named registrations always reserve their port. The optional standalone
    // section does so only while its service is enabled or running.
    fn assignments<'a>(
        &self,
        entries: &'a Registry,
    ) -> Result<impl Iterator<Item = (String, &'a Config)>> {
        const STANDALONE: &str = "smsbridge.service";
        let standalone = match (self.systemctl, &entries.standalone) {
            (Some(ctl), Some(config)) => {
                let state = ServiceState::read(ctl, STANDALONE)?;
                (state.enabled || !state.stopped()).then(|| (STANDALONE.to_owned(), config))
            }
            _ => None,
        };
        let named = entries
            .devices
            .iter()
            .map(|(name, config)| (device_unit(name), config));
        Ok(named.chain(standalone))
    }
}

// Check both the current process and the boot setting. On some systemd
// versions 'disable --now' succeeds even when the unit refuses to stop.
struct ServiceState {
    activity: String,
    enabled: bool,
}

impl ServiceState {
    fn read(ctl: &str, unit: &str) -> Result<Self> {
        let data = systemctl(ctl, &["show", "--property=ActiveState,UnitFileState", unit])?;
        let property = |key| {
            data.lines()
                .find_map(|line| line.strip_prefix(key))
                .context("systemd did not report the service state")
        };
        Ok(Self {
            activity: property("ActiveState=")?.to_owned(),
            enabled: matches!(property("UnitFileState=")?, "enabled" | "enabled-runtime"),
        })
    }

    fn stopped(&self) -> bool {
        matches!(self.activity.as_str(), "inactive" | "failed")
    }
}

fn enable(ctl: &str, unit: &str) -> Result<()> {
    systemctl(ctl, &["enable", unit])?;
    systemctl(ctl, &["start", unit])?;
    let state = ServiceState::read(ctl, unit)?;
    ensure!(
        state.enabled && state.activity == "active",
        "service did not start or enable"
    );
    Ok(())
}

fn disable(ctl: &str, unit: &str) -> Result<()> {
    systemctl(ctl, &["stop", unit])?;
    systemctl(ctl, &["disable", unit])?;
    let state = ServiceState::read(ctl, unit)?;
    ensure!(
        state.stopped() && !state.enabled,
        "service is still running or enabled"
    );
    Ok(())
}
