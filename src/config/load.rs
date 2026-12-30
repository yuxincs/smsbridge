//! Read foreground settings from the environment. Installed services and
//! foreground runs use the same defaults and validation.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod yaml;

use std::{env, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;

use super::{Config, DEFAULT_BAUD};
#[cfg(target_os = "linux")]
pub use linux::{credentials, file, registration_port, service};
#[cfg(target_os = "linux")]
pub use yaml::ConfigFile;

const PORT: &str = "SMSBRIDGE_SERIAL_PORT";
const RECEIVER: &str = "SMSBRIDGE_RECEIVER";
const WEBHOOK: &str = "SMSBRIDGE_WEBHOOK_URL";

pub fn environment() -> Result<Config> {
    // env::var's NotUnicode error includes the secret URL in its error chain.
    let webhook_url = env::var_os(WEBHOOK)
        .context("set SMSBRIDGE_WEBHOOK_URL to the destination URL")?
        .into_string()
        .map_err(|_| anyhow::anyhow!("SMSBRIDGE_WEBHOOK_URL must be valid UTF-8"))?;
    Settings {
        webhook_url,
        port: optional_setting(PORT)?
            .context("set SMSBRIDGE_SERIAL_PORT to the modem's AT port")?,
        receiver: optional_setting(RECEIVER)?,
        baud_rate: number("SMSBRIDGE_BAUD_RATE")?,
        multipart_timeout_secs: number("SMSBRIDGE_MULTIPART_TIMEOUT_SECS")?,
        health_interval_secs: number("SMSBRIDGE_HEALTH_INTERVAL_SECS")?,
    }
    .validate()
}

fn number(name: &str) -> Result<Option<u32>> {
    optional_setting(name)?
        .map(|s| {
            s.parse()
                .with_context(|| format!("invalid number for {name}"))
        })
        .transpose()
}

fn optional_setting(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        _ => bail!("invalid value for {name}"),
    }
}

#[cfg_attr(
    target_os = "linux",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
struct Settings {
    webhook_url: String,
    port: String,
    receiver: Option<String>,
    baud_rate: Option<u32>,
    multipart_timeout_secs: Option<u32>,
    health_interval_secs: Option<u32>,
}

impl Settings {
    fn validate(self) -> Result<Config> {
        let webhook = parse_webhook(&self.webhook_url)?;
        let baud = self.baud_rate.unwrap_or(DEFAULT_BAUD);
        // macOS pseudo-terminals use zero to skip the hardware speed ioctl.
        ensure!(
            baud > 0 || cfg!(target_os = "macos"),
            "baud rate must be positive"
        );
        let timeout = self.multipart_timeout_secs.unwrap_or(300);
        ensure!(timeout > 0, "multipart timeout must be positive");
        Ok(Config {
            webhook,
            port: self.port,
            receiver: self.receiver,
            baud,
            multipart_timeout: Duration::from_secs(timeout.into()),
            health_interval: Duration::from_secs(self.health_interval_secs.unwrap_or(300).into()),
        })
    }
}

fn parse_webhook(webhook: &str) -> Result<Url> {
    let webhook = Url::parse(webhook).context("invalid SMSBRIDGE_WEBHOOK_URL")?;
    ensure!(
        matches!(webhook.scheme(), "https" | "http") && webhook.host().is_some(),
        "SMSBRIDGE_WEBHOOK_URL must be an HTTP(S) URL"
    );
    Ok(webhook)
}
