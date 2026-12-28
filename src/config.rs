use std::{env, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;

pub struct Config {
    pub webhook: Url,
    pub port: String,
    pub receiver: Option<String>,
    pub baud: u32,
    pub multipart_timeout: Duration,
    pub health_interval: Duration,
}

impl Config {
    pub fn read() -> Result<Self> {
        // env::var's NotUnicode error includes the secret URL in its error chain.
        let webhook = env::var_os("SMSBRIDGE_WEBHOOK_URL")
            .context("set SMSBRIDGE_WEBHOOK_URL to the destination URL")?;
        let webhook = webhook
            .to_str()
            .context("SMSBRIDGE_WEBHOOK_URL must be valid UTF-8")?;
        let webhook = Url::parse(webhook).context("invalid SMSBRIDGE_WEBHOOK_URL")?;
        ensure!(
            matches!(webhook.scheme(), "https" | "http") && webhook.host().is_some(),
            "SMSBRIDGE_WEBHOOK_URL must be an HTTP(S) URL"
        );
        let baud = number("SMSBRIDGE_BAUD_RATE", "115200")?;
        // macOS pseudo-terminals use zero to skip the hardware speed ioctl.
        ensure!(
            baud > 0 || cfg!(target_os = "macos"),
            "baud rate must be positive"
        );
        let timeout = number("SMSBRIDGE_MULTIPART_TIMEOUT_SECS", "300")?;
        ensure!(timeout > 0, "multipart timeout must be positive");
        let interval = number("SMSBRIDGE_HEALTH_INTERVAL_SECS", "300")?;
        Ok(Self {
            webhook,
            port: setting("SMSBRIDGE_SERIAL_PORT", "/dev/ttyUSB2")?,
            receiver: optional_setting("SMSBRIDGE_RECEIVER")?,
            baud,
            multipart_timeout: Duration::from_secs(timeout.into()),
            health_interval: Duration::from_secs(interval.into()),
        })
    }
}

fn number(name: &str, default: &str) -> Result<u32> {
    setting(name, default)?
        .parse()
        .with_context(|| format!("invalid number for {name}"))
}

fn setting(name: &str, default: &str) -> Result<String> {
    Ok(optional_setting(name)?.unwrap_or_else(|| default.to_owned()))
}

fn optional_setting(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        _ => bail!("invalid value for {name}"),
    }
}
