use std::{env, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;

const HELP: &str = "\
Usage: smsbridge [--help | --version]

Forward incoming modem SMS to a JSON webhook. Configure with environment variables.

SMSBRIDGE_WEBHOOK_URL            Required HTTP(S) endpoint
SMSBRIDGE_SERIAL_PORT            Serial device (default /dev/ttyUSB2)
SMSBRIDGE_BAUD_RATE              Baud rate (default 115200)
SMSBRIDGE_MULTIPART_TIMEOUT_SECS Seconds to wait for missing segments (default 300)
SMSBRIDGE_HEALTH_INTERVAL_SECS   Heartbeat interval (default 300, 0 disables)";

pub struct Config {
    pub webhook: Url,
    pub port: String,
    pub baud: u32,
    pub multipart_timeout: Duration,
    pub health_interval: Duration,
}

impl Config {
    pub fn read() -> Result<Option<Self>> {
        let mut args = env::args_os().skip(1);
        if let Some(arg) = args.next() {
            ensure!(args.next().is_none(), "unexpected arguments, see --help");
            if arg == "--help" || arg == "-h" {
                println!("{HELP}");
            } else if arg == "--version" || arg == "-V" {
                println!("smsbridge {}", env!("CARGO_PKG_VERSION"));
            } else {
                bail!("unexpected argument, see --help");
            }
            return Ok(None);
        }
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
        Ok(Some(Self {
            webhook,
            port: setting("SMSBRIDGE_SERIAL_PORT", "/dev/ttyUSB2")?,
            baud,
            multipart_timeout: Duration::from_secs(timeout.into()),
            health_interval: Duration::from_secs(interval.into()),
        }))
    }
}

fn number(name: &str, default: &str) -> Result<u32> {
    setting(name, default)?
        .parse()
        .with_context(|| format!("invalid number for {name}"))
}

fn setting(name: &str, default: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.to_owned()),
        _ => bail!("invalid value for {name}"),
    }
}
