//! Check startup behavior by launching the real binary.
pub mod fixture;
#[cfg(target_os = "linux")]
mod install;

use std::{ffi::OsStr, io::Read, os::unix::ffi::OsStrExt, process::Command, time::Duration};

use anyhow::{Context, Result, ensure};
use serialport::{SerialPort, TTYPort};

use fixture::command;

const TIMEOUT: Duration = Duration::from_secs(5);

// If a bad setting slips through, the daemon retries the port forever.
fn rejected(cmd: Command) -> Result<String> {
    let output = storage_audit::spawn(cmd, None)?.wait(TIMEOUT)?;
    ensure!(!output.status.success(), "expected command to fail");
    ensure!(output.stdout.is_empty(), "unexpected stdout");
    let stderr = String::from_utf8(output.stderr)?;
    ensure!(
        !stderr.contains("private-token"),
        "private token leaked to stderr"
    );
    Ok(stderr)
}

#[test]
fn refuses_unsafe_configuration_before_opening_the_modem() -> Result<()> {
    for (key, value) in [
        ("SMSBRIDGE_WEBHOOK_URL", ""),
        ("SMSBRIDGE_WEBHOOK_URL", "file:///sms"),
        ("SMSBRIDGE_MULTIPART_TIMEOUT_SECS", "0"),
        ("SMSBRIDGE_BAUD_RATE", "not-a-number"),
        ("SMSBRIDGE_SERIAL_PORT", ""),
        ("SMSBRIDGE_RECEIVER", ""),
        ("SMSBRIDGE_RECEIVER", "   "),
    ] {
        startup_error(key, value)?;
    }
    Ok(())
}

#[test]
fn foreground_requires_an_explicit_serial_port() -> Result<()> {
    let mut cmd = command();
    cmd.env(
        "SMSBRIDGE_WEBHOOK_URL",
        "https://example.invalid/private-token",
    );
    assert!(rejected(cmd)?.contains("SMSBRIDGE_SERIAL_PORT"));
    Ok(())
}

#[test]
fn rejects_non_utf8_webhook_without_printing_its_value() -> Result<()> {
    let url = OsStr::from_bytes(b"https://private-host.invalid/private-token?key=secret-query\xff");
    let stderr = startup_error("SMSBRIDGE_WEBHOOK_URL", url)?;
    for secret in ["private-host", "secret-query"] {
        assert!(!stderr.contains(secret), "webhook details leaked to stderr");
    }
    assert!(stderr.contains("SMSBRIDGE_WEBHOOK_URL"));
    assert!(stderr.contains("UTF-8"));
    Ok(())
}

#[test]
fn rejects_invalid_receiver_without_printing_it() -> Result<()> {
    let stderr = startup_error("SMSBRIDGE_RECEIVER", OsStr::from_bytes(b"+12025550101\xff"))?;
    assert!(stderr.contains("SMSBRIDGE_RECEIVER"));
    assert!(!stderr.contains("12025550101"));
    Ok(())
}

fn startup_error(key: &str, value: impl AsRef<OsStr>) -> Result<String> {
    let dir = tempfile::tempdir()?;
    let mut cmd = command();
    cmd.current_dir(dir.path())
        .env("SMSBRIDGE_WEBHOOK_URL", "http://127.0.0.1:1/private-token")
        .env("SMSBRIDGE_SERIAL_PORT", dir.path().join("no-such-port"))
        .env(key, value);
    let stderr = rejected(cmd).with_context(|| format!("checking {key}"))?;
    assert!(dir.path().read_dir()?.next().is_none());
    Ok(stderr)
}

#[cfg(target_os = "linux")]
#[test]
fn detects_a_denied_write_to_redirected_stderr() -> Result<()> {
    // A startup error writes to fd 2. The kernel rejects the write, so an
    // empty file alone cannot tell us whether the audit is working.
    let log = tempfile::NamedTempFile::new()?;
    let read_only = std::fs::File::open(log.path())?;
    let mut cmd = command();
    cmd.env("SMSBRIDGE_WEBHOOK_URL", "").stderr(read_only);
    let error = storage_audit::spawn(cmd, None)?
        .wait(TIMEOUT)
        .expect_err("missed write attempt");
    assert_eq!(
        error.root_cause().to_string(),
        "forbidden filesystem operation: write"
    );
    assert_eq!(log.as_file().metadata()?.len(), 0);
    Ok(())
}

// Stop at the first AT command, before the modem has sent any replies.
fn startup_log(cmd: Command, modem: &mut TTYPort, tty: String) -> Result<String> {
    modem.set_timeout(TIMEOUT)?;
    let mut child = storage_audit::spawn(cmd, Some(tty))?;
    let mut first = [0; 4];
    let ready = modem.read_exact(&mut first);
    child.terminate()?;
    let output = child.wait(TIMEOUT)?;
    ready?;
    assert!(output.stdout.is_empty(), "unexpected startup output");
    assert_eq!(&first, b"AT\r\n");
    Ok(String::from_utf8(output.stderr)?)
}

#[test]
fn warns_once_at_startup_only_for_http_without_exposing_the_url() -> Result<()> {
    for (scheme, expected) in [("http", 1), ("https", 0)] {
        let (mut modem, peer) = TTYPort::pair()?;
        let tty = peer.name().context("unnamed PTY")?;
        let mut cmd = command();
        cmd.env("SMSBRIDGE_SERIAL_PORT", &tty)
            .env(
                "SMSBRIDGE_WEBHOOK_URL",
                format!("{scheme}://127.0.0.1:1/private-path?token=private-query"),
            )
            .env("SMSBRIDGE_RECEIVER", "+12025550101");
        #[cfg(target_os = "macos")]
        cmd.env("SMSBRIDGE_BAUD_RATE", "0");

        let stderr = startup_log(cmd, &mut modem, tty)?;
        let warnings = stderr
            .lines()
            .filter(|line| line.contains("WARN") && line.contains("HTTP webhook"));
        assert_eq!(warnings.count(), expected, "{scheme} startup warnings");
        for secret in ["127.0.0.1", "private-path", "private-query", "12025550101"] {
            assert!(!stderr.contains(secret), "webhook details leaked to stderr");
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn services_read_their_own_section_without_writes_or_secret_output() -> Result<()> {
    use std::fs;

    let (mut first, office_peer) = TTYPort::pair()?;
    let (mut second, home_peer) = TTYPort::pair()?;
    let office = office_peer.name().context("unnamed PTY")?;
    let home = home_peer.name().context("unnamed PTY")?;
    let settings = format!(
        r#"
devices:
  office:
    port: "{office}"
    receiver: "+12025550101"
    webhook_url: "http://127.0.0.1:1/private-webhook"
  broken:
    port: "/dev/ttyUSB4"
    receiver: "private-token"
    webhook_url: "file:///private-token"
standalone:
  port: "{home}"
  webhook_url: "https://example.invalid/another-webhook"
"#
    );
    // The invalid URL must reject only the modem that uses it.
    service_error(&["run", "broken"], &settings)?;

    let file = tempfile::NamedTempFile::new()?;
    fs::write(file.path(), settings)?;
    for (args, master, tty, warn) in [
        (&["run", "office"][..], &mut first, office, true),
        (&["run"][..], &mut second, home, false),
    ] {
        let mut cmd = command();
        cmd.args(args)
            .env("SMSBRIDGE_WEBHOOK_URL", "file:///private-env")
            .env("SMSBRIDGE_BAUD_RATE", "not-a-number")
            .stdin(fs::File::open(file.path())?);
        let stderr = startup_log(cmd, master, tty)?;
        assert_eq!(stderr.contains("HTTP webhook"), warn);
        for secret in ["12025550101", "private-", "another-webhook"] {
            assert!(
                !stderr.contains(secret),
                "service configuration leaked to stderr"
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn service_rejects_invalid_or_missing_sections_without_environment_fallback() -> Result<()> {
    let standalone = "standalone:\n  webhook_url: 'https://example.invalid/private-token'";
    assert!(service_error(&["run"], standalone)?.contains("missing port"));

    let args = &["run", "office"];
    service_error(args, standalone)?;
    for entry in [
        "[private-token]",
        "webhook_url: 'https://example.invalid/private-token'",
        "receiver: private-token\n    webhook_url: 'https://example.invalid'",
        "port: /dev/ttyUSB4\n    webhook_url: 'https://private-token'",
        "webhook_url: 'private-token' invalid",
        "port: /dev/ttyUSB4\n    webhook_url: 42\n    receiver: private-token",
        "port: /dev/ttyUSB4\n    webhook_url: 'https://example.invalid/private-token'\n    receiver: +12025550101",
    ] {
        service_error(args, &format!("devices:\n  office:\n    {entry}"))?;
    }

    let valid = "devices:
  office:
    port: /dev/ttyUSB4
    receiver: private-token
    webhook_url: 'https://example.invalid'";
    for extra in [
        "    receiver: duplicate",
        "    invalid_setting: 1",
        "---\ndevices: {}",
    ] {
        service_error(args, &format!("{valid}\n{extra}"))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn service_error(args: &[&str], data: &str) -> Result<String> {
    let mut cmd = command();
    cmd.args(args)
        .env("SMSBRIDGE_SERIAL_PORT", "/dev/ttyUSB9")
        .env("SMSBRIDGE_WEBHOOK_URL", "https://example.invalid")
        .stdin(fixture::stdin(data)?);
    rejected(cmd)
}
