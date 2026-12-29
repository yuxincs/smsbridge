//! Check startup behavior by launching the real binary.
#[cfg(target_os = "linux")]
mod fixture;
#[cfg(target_os = "linux")]
mod install;
mod trace;

use std::{ffi::OsStr, io::Read, os::unix::ffi::OsStrExt, process::Stdio, time::Duration};

use anyhow::{Context, Result};
use serialport::{SerialPort, TTYPort};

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
        let stderr = startup_error(key, value)?;
        assert!(!stderr.contains("private-token"));
    }
    Ok(())
}

#[test]
fn foreground_requires_an_explicit_serial_port() -> Result<()> {
    let mut child = trace::spawn(None, |cmd| {
        cmd.env(
            "SMSBRIDGE_WEBHOOK_URL",
            "https://example.invalid/private-token",
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    })?;
    let output = child.wait(Duration::from_secs(5))?;
    assert!(!output.status.success() && output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("SMSBRIDGE_SERIAL_PORT"));
    assert!(!stderr.contains("private-token"));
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

#[test]
fn rejects_invalid_receiver_without_printing_it() -> Result<()> {
    let stderr = startup_error("SMSBRIDGE_RECEIVER", OsStr::from_bytes(b"+12025550101\xff"))?;
    assert!(stderr.contains("SMSBRIDGE_RECEIVER"));
    assert!(!stderr.contains("12025550101"));
    Ok(())
}

fn startup_error(key: &str, value: impl AsRef<OsStr>) -> Result<String> {
    let dir = tempfile::tempdir()?;
    let mut child = trace::spawn(None, |cmd| {
        cmd.current_dir(dir.path())
            .env("SMSBRIDGE_WEBHOOK_URL", "http://127.0.0.1:1/private-token")
            .env("SMSBRIDGE_SERIAL_PORT", dir.path().join("no-such-port"))
            .env(key, value)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    })?;
    // If a bad setting slips through, the daemon retries the port forever.
    let output = child.wait(Duration::from_secs(5))?;
    assert!(!output.status.success(), "{key} was accepted");
    assert!(output.stdout.is_empty(), "unexpected stdout for {key}");
    assert!(dir.path().read_dir()?.next().is_none());
    Ok(String::from_utf8(output.stderr)?)
}

#[cfg(target_os = "linux")]
#[test]
fn detects_a_denied_write_to_redirected_stderr() -> Result<()> {
    // A startup error writes to fd 2. The kernel rejects the write, so an
    // empty file alone cannot tell us whether the audit is working.
    let log = tempfile::NamedTempFile::new()?;
    let read_only = std::fs::File::open(log.path())?;
    let mut child = trace::spawn(None, |cmd| {
        cmd.env("SMSBRIDGE_WEBHOOK_URL", "").stderr(read_only);
    })?;
    let error = child
        .wait(Duration::from_secs(5))
        .expect_err("missed write attempt");
    assert_eq!(
        error.root_cause().to_string(),
        "forbidden filesystem operation: write"
    );
    assert_eq!(log.as_file().metadata()?.len(), 0);
    Ok(())
}

#[test]
fn warns_once_at_startup_only_for_http_without_exposing_the_url() -> Result<()> {
    for (scheme, expected) in [("http", 1), ("https", 0)] {
        let (mut modem, peer) = TTYPort::pair()?;
        modem.set_timeout(Duration::from_secs(5))?;
        let tty = peer.name().context("unnamed PTY")?;
        let mut child = trace::spawn(Some(tty), |cmd| {
            cmd.env(
                "SMSBRIDGE_WEBHOOK_URL",
                format!("{scheme}://127.0.0.1:1/private-path?token=private-query"),
            )
            .env("SMSBRIDGE_RECEIVER", "+12025550101")
            .stderr(Stdio::piped());
            #[cfg(target_os = "macos")]
            cmd.env("SMSBRIDGE_BAUD_RATE", "0");
        })?;

        // The warning must precede the first modem command, even if the modem never replies.
        let mut command = [0; 4];
        let ready = modem.read_exact(&mut command);
        child.terminate()?;
        let output = child.wait(Duration::from_secs(5))?;
        ready?;
        assert_eq!(&command, b"AT\r\n");

        let stderr = String::from_utf8(output.stderr)?;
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

#[test]
fn shows_help_and_rejects_invalid_management_commands_without_writing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (args, success, expected) in [
        (&["--help"][..], true, "--install"),
        (&["device", "--help"][..], true, "remove"),
        (&["device", "add", "--help"][..], true, "--receiver"),
        (&["--install", "extra"][..], false, "unexpected arguments"),
        (
            &["device", "add", "office", "--webhook", "private-url"][..],
            false,
            "unexpected arguments",
        ),
        #[cfg(not(target_os = "linux"))]
        (
            &["device", "list"][..],
            false,
            "only systemd is currently supported",
        ),
        #[cfg(not(target_os = "linux"))]
        (
            &["--install"][..],
            false,
            "only systemd is currently supported",
        ),
    ] {
        let mut child = trace::spawn(None, |cmd| {
            cmd.args(args)
                .env("DESTDIR", dir.path())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        })?;
        let output = child.wait(Duration::from_secs(5))?;
        assert_eq!(output.status.success(), success);
        let message = if success {
            output.stdout
        } else {
            output.stderr
        };
        let message = String::from_utf8(message)?;
        assert!(message.contains(expected), "{args:?}: {message}");
        assert!(!message.contains("private-url"));
    }
    assert!(dir.path().read_dir()?.next().is_none());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn services_read_their_own_section_without_writes_or_secret_output() -> Result<()> {
    use std::{fs::File, io::Write};

    let (mut first, office_peer) = TTYPort::pair()?;
    let (mut second, home_peer) = TTYPort::pair()?;
    let office = office_peer.name().context("unnamed PTY")?;
    let home = home_peer.name().context("unnamed PTY")?;
    let mut file = tempfile::NamedTempFile::new()?;
    writeln!(
        file,
        r#"
[devices.office]
port = "{office}"
receiver = "private-number"
webhook_url = "http://127.0.0.1:1/private-webhook"
[standalone]
port = "{home}"
webhook_url = "https://example.invalid/another-webhook"
"#
    )?;
    for (args, master, tty, warn) in [
        (&["run", "office"][..], &mut first, office, true),
        (&["run"][..], &mut second, home, false),
    ] {
        master.set_timeout(Duration::from_secs(5))?;
        let input = File::open(file.path())?;
        let mut child = trace::spawn(Some(tty), |cmd| {
            cmd.env_clear()
                .args(args)
                .stdin(input)
                .stderr(Stdio::piped());
        })?;
        let mut command = [0; 4];
        let ready = master.read_exact(&mut command);
        child.terminate()?;
        let output = child.wait(Duration::from_secs(5))?;
        ready?;
        assert_eq!(&command, b"AT\r\n");
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(stderr.contains("HTTP webhook"), warn);
        assert!(!stderr.contains("private-") && !stderr.contains("another-webhook"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn service_rejects_invalid_or_missing_sections_without_environment_fallback() -> Result<()> {
    let standalone = "[standalone]\nwebhook_url = 'https://example.invalid/private-token'";
    assert!(service_error(&["run"], standalone)?.contains("missing port"));

    for data in [
        standalone,
        "[devices.office]\nwebhook_url = 'https://example.invalid/private-token'",
        "[devices.office]\nreceiver = 'private-token'\nwebhook_url = 'https://example.invalid'",
        "[devices.office]\nport = '/dev/ttyUSB4'\nwebhook_url = 'https://private-token'",
        "[devices.office]\nwebhook_url = 'private-token' invalid",
        "[devices.office]\nport = '/dev/ttyUSB4'\nwebhook_url = 42\nreceiver = 'private-token'",
    ] {
        service_error(&["run", "office"], data)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn service_error(args: &[&str], data: &str) -> Result<String> {
    use std::io::{Write, pipe};

    let (reader, mut writer) = pipe()?;
    writer.write_all(data.as_bytes())?;
    drop(writer);
    let mut child = trace::spawn(None, |cmd| {
        cmd.args(args)
            .env("SMSBRIDGE_SERIAL_PORT", "/dev/ttyUSB9")
            .env("SMSBRIDGE_WEBHOOK_URL", "https://example.invalid")
            .stdin(reader)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    })?;
    let output = child.wait(Duration::from_secs(5))?;
    assert!(!output.status.success() && output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(!stderr.contains("private-token"));
    Ok(stderr)
}
