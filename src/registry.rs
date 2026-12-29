//! One private TOML file for the standalone service and all named modems.
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io,
    path::Path,
};

use anyhow::{Context, Result, anyhow, ensure};
use toml_edit::{DocumentMut, Item, Table};

use crate::config::{Config, Settings};

pub struct Registry {
    pub document: DocumentMut,
    pub devices: BTreeMap<String, Config>,
    pub standalone: Option<Config>,
}

impl Registry {
    // Keep the original document so edits preserve comments and optional settings.
    pub fn parse(text: &str) -> Result<Self> {
        let document = parse_document(text)?;
        let standalone = document
            .get("standalone")
            .map(|s| section(s, false))
            .transpose()?;
        let mut devices = BTreeMap::new();
        if let Some(entries) = document.get("devices") {
            let mut ports = HashSet::new();
            let mut receivers = HashSet::new();
            for (name, item) in entries.as_table().context("expected a devices table")? {
                check_name(name)?;
                let config = section(item, true)?;
                ensure!(ports.insert(config.port.clone()), "duplicate serial port");
                ensure!(
                    receivers.insert(config.receiver.clone()),
                    "duplicate receiver"
                );
                devices.insert(name.to_owned(), config);
            }
        }
        Ok(Self {
            document,
            devices,
            standalone,
        })
    }
}

fn parse_document(text: &str) -> Result<DocumentMut> {
    // A TOML diagnostic can contain the entire line, including credentials.
    let doc = text.parse::<DocumentMut>().map_err(|err| {
        let line = err.span().map_or(1, |span| {
            1 + text.as_bytes()[..span.start]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
        });
        anyhow!("invalid smsbridge.toml near line {line}")
    })?;
    ensure!(
        doc.iter()
            .all(|(key, _)| matches!(key, "devices" | "standalone")),
        "expected only [devices.NAME] or [standalone] sections"
    );
    Ok(doc)
}

fn section(item: &Item, named: bool) -> Result<Config> {
    let table = item.as_table().context("expected a modem table")?;
    ensure!(table.contains_key("port"), "missing port in smsbridge.toml");
    let settings: Settings = toml_edit::de::from_document(DocumentMut::from(table.clone()))
        .map_err(|_| anyhow!("invalid modem settings in smsbridge.toml"))?;
    if named {
        ensure!(settings.receiver.is_some(), "named devices need a receiver");
    }
    if let Some(receiver) = &settings.receiver {
        ensure!(valid_value(receiver), "invalid receiver");
    }
    ensure!(valid_value(&settings.webhook_url), "invalid webhook URL");
    let config = settings.validate()?;
    check_port(&config.port)?;
    Ok(config)
}

pub fn from_stdin(name: Option<&str>) -> Result<Config> {
    // systemd opens the root-only file for us. Drop its descriptor before the
    // worker opens a serial port or makes any network requests.
    let input = File::from(rustix::io::dup(io::stdin())?);
    rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
    let doc = parse_document(&io::read_to_string(input).context("reading smsbridge.toml")?)?;
    match name {
        Some(name) => {
            check_name(name)?;
            let item = doc
                .get("devices")
                .and_then(|d| d.get(name))
                .context("device is not registered")?;
            section(item, true)
        }
        None => section(
            doc.get("standalone")
                .context("missing [standalone] section")?,
            false,
        ),
    }
}

pub fn device_table(doc: &mut DocumentMut) -> Result<&mut Table> {
    doc.entry("devices")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .context("expected a devices table")
}

pub fn valid_value(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

// The name is also part of a systemd instance and dynamic user.
// Leave room for the "smsbridge-" prefix in a 31-byte username.
pub fn check_name(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 21
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
        "use 1-21 letters, digits, hyphens or underscores, starting with a letter or digit"
    );
    Ok(())
}

pub fn check_port(port: &str) -> Result<()> {
    let path = Path::new(port);
    ensure!(
        valid_value(port)
            && path.starts_with("/dev")
            && path != Path::new("/dev")
            && !port.split('/').any(|c| c == ".."),
        "specify an absolute serial port under /dev"
    );
    Ok(())
}
