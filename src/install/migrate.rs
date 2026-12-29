//! Import earlier systemd EnvironmentFiles once, before replacing the units.
//! Never delete originals or consult them again once smsbridge.toml exists.
use std::{fs, io, os::unix::fs::MetadataExt, path::Path};

use anyhow::{Context, Result, bail, ensure};
use rustix::process::geteuid;
use toml_edit::{DocumentMut, Item, Table, value};

use super::private_config;
use crate::registry::{Registry, check_name, device_table};

const TEMPLATE: &str = include_str!("smsbridge.toml.example");

pub(super) fn initial(root: &Path) -> Result<String> {
    let mut doc = TEMPLATE
        .parse::<DocumentMut>()
        .ok()
        .context("invalid configuration template")?;
    let old = root.join("etc/smsbridge.env");
    if private_config(&old)?.is_some() {
        let table = read(&old)?;
        // The old installer created an unconfigured standalone template.
        if table
            .get("webhook_url")
            .and_then(Item::as_str)
            .is_some_and(|v| !v.is_empty())
        {
            doc["standalone"] = Item::Table(table);
        }
    }
    let dir = root.join("etc/smsbridge");
    match dir.symlink_metadata() {
        Ok(info) => {
            ensure!(
                info.is_dir() && info.uid() == geteuid().as_raw() && info.mode() & 0o022 == 0,
                "unsafe legacy configuration directory"
            );
            let devices = device_table(&mut doc)?;
            for file in dir.read_dir()? {
                let path = file?.path();
                if path.extension().is_none_or(|ext| ext != "env") {
                    continue;
                }
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .context("invalid legacy device name")?;
                check_name(name)?;
                ensure!(
                    private_config(&path)?.is_some(),
                    "missing legacy configuration"
                );
                devices.insert(name, Item::Table(read(&path)?));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let text = doc.to_string();
    let registry = Registry::parse(&text).context("cannot import legacy configuration")?;
    if registry.standalone.is_some() || !registry.devices.is_empty() {
        eprintln!(
            "Importing earlier settings into smsbridge.toml. The original .env files will be left in place and ignored."
        );
    }
    Ok(text)
}

fn read(path: &Path) -> Result<Table> {
    let text = fs::read_to_string(path).context("reading legacy configuration")?;
    let mut table = Table::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        let (key, raw) = line.split_once('=').context("invalid legacy assignment")?;
        let literal = unquote(raw.trim()).context("unsupported legacy value, use a single line")?;
        let number = || {
            literal
                .parse::<u32>()
                .context("invalid legacy numeric setting")
                .map(|n| value(i64::from(n)))
        };
        match key.trim() {
            "SMSBRIDGE_SERIAL_PORT" => table["port"] = value(literal),
            "SMSBRIDGE_RECEIVER" => table["receiver"] = value(literal),
            "SMSBRIDGE_WEBHOOK_URL" => table["webhook_url"] = value(literal),
            "SMSBRIDGE_BAUD_RATE" => table["baud_rate"] = number()?,
            "SMSBRIDGE_MULTIPART_TIMEOUT_SECS" => table["multipart_timeout_secs"] = number()?,
            "SMSBRIDGE_HEALTH_INTERVAL_SECS" => table["health_interval_secs"] = number()?,
            "SMSBRIDGE_DATABASE" => {}
            _ => bail!("unsupported legacy setting, migrate to /etc/smsbridge.toml manually"),
        }
    }
    Ok(table)
}

// Only accept the old single-line format. Reject incomplete quoting or line
// continuations rather than guessing the value of a credential.
fn unquote(raw: &str) -> Option<String> {
    if let Some(single) = raw.strip_prefix('\'') {
        let content = single.strip_suffix('\'')?;
        return (!content.contains('\'')).then(|| content.to_owned());
    }
    let quoted = raw.starts_with('"');
    let content = if quoted {
        raw.strip_prefix('"')?.strip_suffix('"')?
    } else {
        raw
    };
    let mut chars = content.chars();
    let mut result = String::new();
    while let Some(ch) = chars.next() {
        if quoted && ch == '"' {
            return None;
        }
        if ch == '\\' {
            let next = chars.next()?;
            if quoted && !matches!(next, '"' | '\\' | '$' | '\x60') {
                result.push('\\');
            }
            result.push(next);
        } else {
            result.push(ch);
        }
    }
    Some(result)
}
