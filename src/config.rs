use std::{env, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;

pub const DEFAULT_BAUD: u32 = 115_200;
pub const PORT: &str = "SMSBRIDGE_SERIAL_PORT";
pub const RECEIVER: &str = "SMSBRIDGE_RECEIVER";
pub const WEBHOOK: &str = "SMSBRIDGE_WEBHOOK_URL";

pub struct Config {
    pub webhook: Url,
    pub port: String,
    pub receiver: Option<String>,
    pub baud: u32,
    pub multipart_timeout: Duration,
    pub health_interval: Duration,
}

// Command-line runs and installed services share validation and defaults.
#[cfg_attr(
    target_os = "linux",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Settings {
    pub webhook_url: String,
    pub port: String,
    pub receiver: Option<String>,
    pub baud_rate: Option<u32>,
    pub multipart_timeout_secs: Option<u32>,
    pub health_interval_secs: Option<u32>,
}

impl Config {
    pub fn read() -> Result<Self> {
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
}

impl Settings {
    pub fn validate(self) -> Result<Config> {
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

pub fn parse_webhook(webhook: &str) -> Result<Url> {
    let webhook = Url::parse(webhook).context("invalid SMSBRIDGE_WEBHOOK_URL")?;
    ensure!(
        matches!(webhook.scheme(), "https" | "http") && webhook.host().is_some(),
        "SMSBRIDGE_WEBHOOK_URL must be an HTTP(S) URL"
    );
    Ok(webhook)
}

fn number(name: &str) -> Result<Option<u32>> {
    optional_setting(name)?
        .map(|s| {
            s.parse()
                .with_context(|| format!("invalid number for {name}"))
        })
        .transpose()
}

pub fn optional_setting(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        _ => bail!("invalid value for {name}"),
    }
}
