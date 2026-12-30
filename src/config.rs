//! Source-independent settings for the forwarding worker and device commands.
pub mod load;

use std::time::Duration;

#[cfg(target_os = "linux")]
use anyhow::{Result, ensure};
use reqwest::Url;

pub const DEFAULT_BAUD: u32 = 115_200;

pub struct Config {
    pub webhook: Url,
    pub port: String,
    pub receiver: Option<String>,
    pub baud: u32,
    pub multipart_timeout: Duration,
    pub health_interval: Duration,
}

/// Only administration needs the full set of validated modems.
#[cfg(target_os = "linux")]
pub struct Registry {
    pub devices: std::collections::BTreeMap<String, Config>,
    pub standalone: Option<Config>,
}

/// Keep the operator's original URL spelling when storing a registration.
#[cfg(target_os = "linux")]
pub struct Credentials {
    pub receiver: String,
    webhook_url: String,
    pub uses_http: bool,
}

#[cfg(target_os = "linux")]
pub fn valid_value(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

// The name is also part of a systemd instance and dynamic user.
// Leave room for the "smsbridge-" prefix in a 31-byte username.
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
pub fn check_port(port: &str) -> Result<()> {
    use std::path::Path;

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
