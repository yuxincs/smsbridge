//! Check startup behavior by launching the real binary.
use std::{
    ffi::OsStr,
    io::Read,
    os::unix::ffi::OsStrExt,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serialport::{SerialPort, TTYPort};

#[test]
fn refuses_unsafe_configuration_before_opening_the_modem() -> Result<()> {
    for (key, value) in [
        ("SMSBRIDGE_WEBHOOK_URL", ""),
        ("SMSBRIDGE_WEBHOOK_URL", "file:///sms"),
        ("SMSBRIDGE_MULTIPART_TIMEOUT_SECS", "0"),
        ("SMSBRIDGE_BAUD_RATE", "not-a-number"),
    ] {
        let stderr = startup_error(key, value)?;
        assert!(!stderr.contains("private-token"));
    }
    Ok(())
}

#[test]
fn rejects_non_utf8_webhook_without_printing_its_value() -> Result<()> {
    let url = OsStr::from_bytes(b"https://private-host.invalid/private-token?key=secret-query\xff");
    let stderr = startup_error("SMSBRIDGE_WEBHOOK_URL", url)?;
    for secret in ["private-host", "private-token", "secret-query"] {
        assert!(!stderr.contains(secret), "webhook details leaked to stderr");
    }
    assert!(stderr.contains("SMSBRIDGE_WEBHOOK_URL"));
    assert!(stderr.contains("UTF-8"));
    Ok(())
}

fn startup_error(key: &str, value: impl AsRef<OsStr>) -> Result<String> {
    let dir = tempfile::tempdir()?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_smsbridge"))
        .current_dir(dir.path())
        .env_clear()
        .env("SMSBRIDGE_WEBHOOK_URL", "http://127.0.0.1:1/private-token")
        .env("SMSBRIDGE_SERIAL_PORT", dir.path().join("no-such-port"))
        .env(key, value)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // If a bad setting slips through, the daemon retries the port forever.
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() >= Duration::from_secs(5) {
            let _ = child.kill();
            child.wait()?;
            bail!("bridge did not reject {key} at startup");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output()?;
    assert!(!output.status.success(), "{key} was accepted");
    assert!(output.stdout.is_empty(), "unexpected stdout for {key}");
    assert!(dir.path().read_dir()?.next().is_none());
    Ok(String::from_utf8(output.stderr)?)
}

#[test]
fn warns_once_at_startup_only_for_http_without_exposing_the_url() -> Result<()> {
    for (scheme, expected) in [("http", 1), ("https", 0)] {
        let (mut modem, peer) = TTYPort::pair()?;
        modem.set_timeout(Duration::from_secs(5))?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_smsbridge"));
        cmd.env_clear()
            .env("SMSBRIDGE_SERIAL_PORT", peer.name().context("unnamed PTY")?)
            .env(
                "SMSBRIDGE_WEBHOOK_URL",
                format!("{scheme}://127.0.0.1:1/private-path?token=private-query"),
            )
            .stderr(Stdio::piped());
        #[cfg(target_os = "macos")]
        cmd.env("SMSBRIDGE_BAUD_RATE", "0");

        // The warning must precede the first modem command, even if the modem never replies.
        let mut child = cmd.spawn()?;
        let mut command = [0; 4];
        let ready = modem.read_exact(&mut command);
        let _ = child.kill();
        let output = child.wait_with_output()?;
        ready?;
        assert_eq!(&command, b"AT\r\n");

        let stderr = String::from_utf8(output.stderr)?;
        let warnings = stderr
            .lines()
            .filter(|line| line.contains("WARN") && line.contains("HTTP webhook"));
        assert_eq!(warnings.count(), expected, "{scheme} startup warnings");
        for secret in ["127.0.0.1", "private-path", "private-query"] {
            assert!(!stderr.contains(secret), "webhook details leaked to stderr");
        }
    }
    Ok(())
}
