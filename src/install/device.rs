//! Manage named modems in the shared configuration and their systemd units.
use std::{
    fs::{self, File},
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use toml_edit::{DocumentMut, Item, Table, value};

use super::{
    CONFIG_PATH, Target, discovery, private_config, regular_file, stage, systemctl, target,
};
use crate::{
    cli::Device,
    config::{optional_setting, parse_webhook},
    registry::{Registry, check_name, check_port, device_table, valid_value},
};

const PORT: &str = "SMSBRIDGE_SERIAL_PORT";
const RECEIVER: &str = "SMSBRIDGE_RECEIVER";
const WEBHOOK: &str = "SMSBRIDGE_WEBHOOK_URL";

pub fn run(command: Device) -> Result<()> {
    let target = target()?;
    let etc = target.root.join("etc");
    let path = target.root.join(CONFIG_PATH);
    let template = etc.join("systemd/system/smsbridge@.service");
    ensure!(
        etc.symlink_metadata().is_ok_and(|m| m.is_dir())
            && regular_file(&template)?.is_some()
            && super::executable(&target.root.join("usr/local/bin/smsbridge")),
        "run smsbridge --install first"
    );

    // The configuration inode changes on each atomic replacement. Lock the
    // unit template instead, leaving it unlocked during interactive prompts.
    let lock = File::open(template)?;
    match command {
        Device::List => {
            lock.lock_shared()?;
            list(&target, &load(&path)?)
        }
        Device::Add {
            name,
            port,
            receiver,
        } => {
            check_name(&name)?;
            let entries = load(&path)?;
            ensure!(
                !entries.devices.contains_key(&name),
                "device already registered"
            );
            let port = match configured(port, PORT)? {
                Some(path) => discovery::Selection::explicit(path),
                None => {
                    ensure!(
                        target.systemctl.is_some(),
                        "offline setup requires --port or SMSBRIDGE_SERIAL_PORT"
                    );
                    ensure!(
                        io::stdin().is_terminal(),
                        "non-interactive setup requires --port or SMSBRIDGE_SERIAL_PORT"
                    );
                    let used = assignments(&target, &entries)?
                        .into_iter()
                        .map(|a| a.port)
                        .collect();
                    let Some(choice) = discovery::choose(&used)? else {
                        return Ok(());
                    };
                    choice
                }
            };
            check_port(&port.path)?;
            let receiver = input(receiver, RECEIVER, "Receiver")?;
            let webhook = input(None, WEBHOOK, "Webhook URL")?;
            if parse_webhook(&webhook)?.scheme() == "http" {
                eprintln!("Warning! {}", crate::HTTP_WARNING);
            }

            lock.lock()?;
            // Other registrations or a USB reconnect may have happened while
            // the operator was choosing a modem and entering credentials.
            port.verify()?;
            let mut entries = load(&path)?;
            ensure!(
                !entries.devices.contains_key(&name),
                "device already registered"
            );
            let requested = resolve(&target, &port.path);
            for existing in assignments(&target, &entries)? {
                ensure!(
                    existing.port != requested && !port.is_sibling(&existing.port),
                    "serial port already assigned to {}",
                    existing.unit
                );
                ensure!(
                    existing.receiver.as_deref() != Some(&receiver),
                    "receiver already assigned to {}",
                    existing.unit
                );
            }
            let mut entry = Table::new();
            entry["port"] = value(port.path);
            entry["receiver"] = value(receiver);
            entry["webhook_url"] = value(webhook);
            device_table(&mut entries.document)?.insert(&name, Item::Table(entry));
            save(&path, entries.document)?;

            let unit = format!("smsbridge@{name}.service");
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
            let mut entries = load(&path)?;
            ensure!(
                entries.devices.contains_key(&name),
                "device is not registered"
            );
            if let Some(ctl) = target.systemctl {
                let unit = format!("smsbridge@{name}.service");
                disable(ctl, &unit)
                    .context("could not disable the service, configuration retained")?;
            }
            device_table(&mut entries.document)?.remove(&name);
            save(&path, entries.document)?;
            println!("Removed {name}.");
            Ok(())
        }
    }
}

fn load(path: &Path) -> Result<Registry> {
    ensure!(
        private_config(path)?.is_some(),
        "missing smsbridge.toml, run smsbridge --install first"
    );
    Registry::parse(&fs::read_to_string(path).context("reading smsbridge.toml")?)
}

fn save(path: &Path, document: DocumentMut) -> Result<()> {
    stage(path, document.to_string().as_bytes(), 0o600)?
        .persist(path)
        .context("updating smsbridge.toml")?;
    Ok(())
}

fn configured(argument: Option<String>, key: &str) -> Result<Option<String>> {
    match argument {
        Some(value) => Ok(Some(value)),
        None => optional_setting(key),
    }
}

fn input(argument: Option<String>, key: &str, prompt: &str) -> Result<String> {
    let value = if let Some(value) = configured(argument, key)? {
        value
    } else if io::stdin().is_terminal() {
        rpassword::prompt_password(format!("{prompt} (hidden) > "))?
    } else {
        ensure!(key == WEBHOOK, "missing {key}");
        let mut url = String::new();
        io::stdin()
            .read_to_string(&mut url)
            .context("reading webhook URL")?;
        url.strip_suffix("\r\n")
            .or_else(|| url.strip_suffix('\n'))
            .unwrap_or(&url)
            .to_owned()
    };
    ensure!(valid_value(&value), "missing or invalid {key}");
    Ok(value)
}

fn list(target: &Target, entries: &Registry) -> Result<()> {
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
        let state = match target.systemctl {
            Some(ctl) => ServiceState::read(ctl, &format!("smsbridge@{name}.service"))?.activity,
            None => "offline".to_owned(),
        };
        println!("{name:width$}  {state:12}  {}", config.port);
    }
    Ok(())
}

struct Assignment {
    unit: String,
    port: PathBuf,
    receiver: Option<String>,
}

fn resolve(target: &Target, port: &str) -> PathBuf {
    // Resolve stable USB aliases only on the machine running the modem.
    if target.systemctl.is_some()
        && let Ok(real) = Path::new(port).canonicalize()
    {
        return real;
    }
    PathBuf::from(port)
}

fn assignments(target: &Target, registry: &Registry) -> Result<Vec<Assignment>> {
    let mut entries = Vec::new();
    let mut add = |unit, config: &crate::config::Config| {
        entries.push(Assignment {
            unit,
            port: resolve(target, &config.port),
            receiver: config.receiver.clone(),
        });
    };
    for (name, config) in &registry.devices {
        add(format!("smsbridge@{name}.service"), config);
    }
    if let (Some(ctl), Some(config)) = (target.systemctl, &registry.standalone) {
        let state = ServiceState::read(ctl, "smsbridge.service")?;
        if state.enabled || !state.stopped() {
            add("smsbridge.service".to_owned(), config);
        }
    }
    Ok(entries)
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
