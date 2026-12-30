//! Manage a staged systemd image using the real CLI, without touching the host.
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    process::{Command, Output},
};

use anyhow::Result;
use yaml_serde::Value;

use super::{EXE, install, systemd_image};
use crate::{TIMEOUT, fixture};

const CONFIG: &str = "etc/smsbridge.yaml";
// Host casing and an explicit default port must survive URL validation.
const WEBHOOK: &str =
    "https://EXAMPLE.invalid:443/private-webhook?token=private-token&b=2#fragment";
const FIRST: &str = "+12025550101";
const SECOND: &str = "+12025550102";
const THIRD: &str = "+12025550103";

fn installed_image() -> Result<tempfile::TempDir> {
    let dir = systemd_image()?;
    assert!(install(EXE, dir.path())?.status.success());
    Ok(dir)
}

fn settings(root: &Path) -> Result<Value> {
    let path = root.join(CONFIG);
    assert_eq!(path.metadata()?.mode() & 0o7777, 0o600);
    Ok(yaml_serde::from_slice(&fs::read(path)?)?)
}

fn device(root: &Path, args: &[&str]) -> Command {
    let mut cmd = fixture::command();
    cmd.env("DESTDIR", root).arg("device").args(args);
    cmd
}

fn add(root: &Path, name: &str, port: &str, receiver: &str) -> Command {
    let mut cmd = device(root, &["add", name, "--port", port, "--receiver", receiver]);
    cmd.env("SMSBRIDGE_WEBHOOK_URL", WEBHOOK);
    cmd
}

fn check(output: Output, success: bool) -> Result<String> {
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    for secret in ["private-webhook", "private-token", FIRST, SECOND, THIRD] {
        assert!(!stdout.contains(secret) && !stderr.contains(secret));
    }
    assert_eq!(output.status.success(), success, "{stderr}");
    Ok(if success { stdout } else { stderr })
}

// Listings and preflight failures must not attempt writes, even temporary ones.
fn read_only(cmd: Command, success: bool) -> Result<String> {
    check(storage_audit::spawn(cmd, None)?.wait(TIMEOUT)?, success)
}

#[test]
fn registration_respects_port_precedence_and_keeps_credentials_intact() -> Result<()> {
    let image = installed_image()?;
    let root = image.path();
    // Explicit flags take precedence over the environment. Neither port
    // needs to exist on the machine provisioning the offline image.
    let west_port = "/dev/serial/by-id/usb-test-if02-port0";
    let east_port = "/dev/ttyUSB7";
    let output = add(root, "west", west_port, SECOND)
        .env("SMSBRIDGE_SERIAL_PORT", east_port)
        .env("SMSBRIDGE_RECEIVER", FIRST)
        .output()?;
    check(output, true)?;
    // Exercise a second registration with environment defaults and a piped URL.
    let output = device(root, &["add", "east"])
        .env("SMSBRIDGE_SERIAL_PORT", east_port)
        .env("SMSBRIDGE_RECEIVER", FIRST)
        .stdin(fixture::stdin(&format!("{WEBHOOK}\n"))?)
        .output()?;
    check(output, true)?;

    assert!(!root.join("etc/smsbridge.env").exists());
    assert!(!root.join("etc/smsbridge").exists());
    let config = settings(root)?;
    let devices = config["devices"]
        .as_mapping()
        .expect("missing devices mapping");
    assert_eq!(devices.len(), 2);
    for (name, port, receiver) in [("east", east_port, FIRST), ("west", west_port, SECOND)] {
        let entry = &devices[name];
        assert_eq!(entry["port"].as_str(), Some(port));
        assert_eq!(entry["receiver"].as_str(), Some(receiver));
        assert_eq!(entry["webhook_url"].as_str(), Some(WEBHOOK));
    }
    Ok(())
}

#[test]
fn rejects_unsafe_and_conflicting_registrations_before_writing() -> Result<()> {
    let image = installed_image()?;
    let root = image.path();
    check(add(root, "east", "/dev/ttyUSB2", FIRST).output()?, true)?;
    let original = fs::read(root.join(CONFIG))?;
    for (name, port, receiver) in [
        ("east", "/dev/ttyUSB6", SECOND),
        ("west", "/dev/ttyUSB2", SECOND),
        ("west", "/dev/ttyUSB6", FIRST),
        ("../escape", "/dev/ttyUSB6", SECOND),
        ("west", "relative", SECOND),
        ("west", "/dev/ttyUSB6", "line1\nSMSBRIDGE_BAUD_RATE=300"),
    ] {
        read_only(add(root, name, port, receiver), false)?;
    }
    for url in [
        "file:///private-webhook",
        "https://example.invalid/private-webhook\nBAD=1",
    ] {
        let mut cmd = add(root, "west", "/dev/ttyUSB6", SECOND);
        cmd.env("SMSBRIDGE_WEBHOOK_URL", url);
        read_only(cmd, false)?;
    }
    read_only(device(root, &["remove", "../smsbridge"]), false)?;
    assert_eq!(fs::read(root.join(CONFIG))?, original);
    Ok(())
}

#[test]
fn rejects_invalid_or_unsafe_configuration_without_writing_or_exposing_secrets() -> Result<()> {
    let empty = tempfile::tempdir()?;
    read_only(add(empty.path(), "east", "/dev/ttyUSB2", FIRST), false)?;
    let image = installed_image()?;
    let root = image.path();
    let path = root.join(CONFIG);
    let reject = || -> Result<()> {
        read_only(device(root, &["list"]), false)?;
        read_only(add(root, "west", "/dev/ttyUSB6", SECOND), false)?;
        read_only(device(root, &["remove", "east"]), false)?;
        Ok(())
    };

    check(add(root, "east", "/dev/ttyUSB2", FIRST).output()?, true)?;
    let other = root.join("other.yaml");
    fs::rename(&path, &other)?;
    symlink(&other, &path)?;
    reject()?;
    assert!(path.is_symlink());
    fs::remove_file(&path)?;
    fs::rename(&other, &path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    reject()?;

    // Both syntax and type errors can include secrets in parser diagnostics.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let registered = fs::read_to_string(&path)?;
    for invalid in [
        // Administration validates the whole file, even when editing another device.
        format!(
            "{registered}\nstandalone:\n  port: /dev/ttyUSB4\n  webhook_url: file:///private-token\n"
        ),
        format!("devices:\n  east:\n    webhook_url: '{WEBHOOK}' invalid\n"),
        format!(
            "devices:\n  east:\n    port: /dev/ttyUSB2\n    receiver: '{FIRST}'\n    webhook_url: '{WEBHOOK}'\n    baud_rate: 'private-token'\n"
        ),
        format!("devices:\n  east: {{webhook_url: '{WEBHOOK}'}}\n  east: {{}}\n"),
        format!("devices: {{}}\ndevices: {{east: {{webhook_url: '{WEBHOOK}'}}}}\n"),
        format!("devices: {{}}\nunknown_field: '{WEBHOOK}'\n"),
    ] {
        fs::write(&path, &invalid)?;
        reject()?;
        assert_eq!(fs::read_to_string(&path)?, invalid);
    }
    Ok(())
}

#[test]
fn concurrent_registrations_preserve_distinct_devices_and_reject_a_duplicate_port() -> Result<()> {
    let image = installed_image()?;
    let root = image.path();
    let first = add(root, "east", "/dev/ttyUSB2", FIRST).spawn()?;
    let independent = add(root, "north", "/dev/ttyUSB4", THIRD).spawn()?;
    let second = add(root, "west", "/dev/ttyUSB2", SECOND).spawn()?;
    let a = first.wait_with_output()?;
    let b = second.wait_with_output()?;
    let east = a.status.success();
    check(a, east)?;
    check(b, !east)?;
    check(independent.wait_with_output()?, true)?;
    let listing = read_only(device(root, &["list"]), true)?;
    assert_eq!(listing.matches("/dev/ttyUSB2").count(), 1);
    assert_eq!(listing.contains("east"), east);
    assert_eq!(listing.contains("west"), !east);
    assert!(listing.contains("north") && listing.contains("/dev/ttyUSB4"));
    Ok(())
}

#[test]
fn edits_preserve_manual_settings_and_comments() -> Result<()> {
    let image = installed_image()?;
    let root = image.path();
    let path = root.join(CONFIG);
    let manual = format!(
        r#"# Standalone modem
standalone:
  port: '/dev/ttyUSB5'
  webhook_url: 'https://example.invalid/private-webhook'

devices:
  manual:
    port: '/dev/ttyUSB4'
    receiver: '{FIRST}'
    webhook_url: '{WEBHOOK}'
    baud_rate: 9600
    multipart_timeout_secs: 45
    health_interval_secs: 0 # No heartbeat for this SIM
"#
    );
    fs::write(&path, manual)?;
    let listing = read_only(device(root, &["list"]), true)?;
    assert!(listing.contains("manual") && listing.contains("/dev/ttyUSB4"));
    read_only(add(root, "west", "/dev/ttyUSB6", FIRST), false)?;

    for mut cmd in [
        add(root, "west", "/dev/ttyUSB6", SECOND),
        device(root, &["remove", "west"]),
    ] {
        check(cmd.output()?, true)?;
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("# Standalone modem"));
        assert!(text.contains("# No heartbeat for this SIM"));
        let config = settings(root)?;
        assert_eq!(config["standalone"]["port"].as_str(), Some("/dev/ttyUSB5"));
        assert_eq!(
            config["standalone"]["webhook_url"].as_str(),
            Some("https://example.invalid/private-webhook")
        );
        let entry = &config["devices"]["manual"];
        assert_eq!(entry["port"].as_str(), Some("/dev/ttyUSB4"));
        assert_eq!(entry["receiver"].as_str(), Some(FIRST));
        assert_eq!(entry["webhook_url"].as_str(), Some(WEBHOOK));
        assert_eq!(entry["baud_rate"].as_u64(), Some(9600));
        assert_eq!(entry["multipart_timeout_secs"].as_u64(), Some(45));
        assert_eq!(entry["health_interval_secs"].as_u64(), Some(0));
    }
    Ok(())
}

#[test]
fn yaml_edits_keep_names_and_receivers_as_strings() -> Result<()> {
    let image = installed_image()?;
    let root = image.path();
    let path = root.join(CONFIG);
    let comment = "# Set up the modems below";
    fs::write(&path, format!("{comment}\n"))?;
    for (name, receiver) in [
        ("123", "00123"),
        ("true", "false"),
        ("north", r#"SIM: "台北" #1 \ test"#),
    ] {
        check(add(root, name, "/dev/ttyUSB2", receiver).output()?, true)?;
        let config = settings(root)?;
        let entry = &config["devices"][name];
        assert_eq!(entry["receiver"].as_str(), Some(receiver));
        assert_eq!(entry["webhook_url"].as_str(), Some(WEBHOOK));
        read_only(device(root, &["list"]), true)?;
        check(device(root, &["remove", name]).output()?, true)?;
        assert!(settings(root)?["devices"].as_mapping().unwrap().is_empty());
        assert!(fs::read_to_string(&path)?.contains(comment));
    }
    Ok(())
}
