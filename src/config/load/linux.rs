//! Read the systemd input, installed file, or registration prompts.
use std::{
    fs::{self, File},
    io::{self, IsTerminal},
    path::Path,
};

use anyhow::{Context, Result, ensure};

use super::{ConfigFile, PORT, RECEIVER, WEBHOOK, optional_setting, parse_webhook, yaml};
use crate::config::{Config, Credentials, valid_value};

pub fn service(name: Option<&str>) -> Result<Config> {
    // systemd opens the root-only file for us. Drop its descriptor before the
    // worker opens a serial port or makes any network requests.
    let input = File::from(rustix::io::dup(io::stdin())?);
    rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
    let source = io::read_to_string(input).context("reading smsbridge.yaml")?;
    yaml::service(&source, name)
}

pub fn file(path: &Path) -> Result<ConfigFile> {
    ConfigFile::parse(fs::read_to_string(path).context("reading smsbridge.yaml")?)
}

// A supplied flag takes precedence even when the environment value is invalid.
pub fn registration_port(port: Option<String>) -> Result<Option<String>> {
    configured(port, PORT)
}

pub fn credentials(receiver: Option<String>) -> Result<Credentials> {
    let receiver = input(receiver, RECEIVER, "Receiver")?;
    let webhook_url = input(None, WEBHOOK, "Webhook URL")?;
    let uses_http = parse_webhook(&webhook_url)?.scheme() == "http";
    Ok(Credentials {
        receiver,
        webhook_url,
        uses_http,
    })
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
        let url = io::read_to_string(io::stdin()).context("reading webhook URL")?;
        url.strip_suffix("\r\n")
            .or_else(|| url.strip_suffix('\n'))
            .unwrap_or(&url)
            .to_owned()
    };
    ensure!(valid_value(&value), "missing or invalid {key}");
    Ok(value)
}
