//! Build a clean environment for each execution of the real bridge.
use std::process::Command;

use anyhow::Result;

pub fn spawn(
    tty: Option<String>,
    configure: impl FnOnce(&mut Command),
) -> Result<storage_audit::Child> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_smsbridge"));
    cmd.env_clear();
    if let Some(port) = &tty {
        cmd.env("SMSBRIDGE_SERIAL_PORT", port);
    }
    configure(&mut cmd);
    storage_audit::spawn(cmd, tty)
}
