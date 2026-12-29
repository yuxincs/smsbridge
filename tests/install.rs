//! The installer intentionally writes files. Stage them away from the host system.
#[path = "devices.rs"]
mod devices;

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    process::{Command, Output, Stdio},
    time::Duration,
};

use anyhow::Result;

const EXE: &str = env!("CARGO_BIN_EXE_smsbridge");
const SECRET: &str = "https://example.invalid/private-webhook";

fn systemd_image() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let manager = dir.path().join("usr/lib/systemd/systemd");
    fs::create_dir_all(manager.parent().unwrap())?;
    // The installer may inspect a target image, but must never run its binaries.
    fs::write(&manager, "#!/bin/sh\nexit 1\n")?;
    fs::set_permissions(manager, fs::Permissions::from_mode(0o755))?;
    Ok(dir)
}

fn install(executable: &Path, root: &Path) -> Result<Output> {
    let output = Command::new(executable)
        .arg("--install")
        .env_clear()
        .env("DESTDIR", root)
        .env("SMSBRIDGE_WEBHOOK_URL", SECRET)
        .env("SMSBRIDGE_BAUD_RATE", "invalid-during-normal-startup")
        .output()?;
    for stream in [&output.stdout, &output.stderr] {
        assert!(!std::str::from_utf8(stream)?.contains(SECRET));
    }
    Ok(output)
}

#[test]
fn refuses_images_without_their_own_systemd_before_writing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let manager = dir.path().join("usr/lib/systemd/systemd");
    let check = || -> Result<()> {
        let mut child = super::trace::spawn(None, |cmd| {
            cmd.arg("--install")
                .env("DESTDIR", dir.path())
                .stderr(Stdio::piped());
        })?;
        let output = child.wait(Duration::from_secs(5))?;
        assert!(!output.status.success());
        assert!(String::from_utf8(output.stderr)?.contains("only systemd is currently supported"));
        Ok(())
    };

    check()?;
    fs::create_dir_all(manager.parent().unwrap())?;
    fs::write(&manager, b"")?;
    check()?;
    fs::remove_file(&manager)?;
    // An absolute symlink must not let the host satisfy the image's check.
    symlink(EXE, &manager)?;
    check()
}

#[test]
fn installs_two_units_using_one_private_config_and_preserves_it_on_upgrade() -> Result<()> {
    let dir = systemd_image()?;
    let root = dir.path();
    let binary = root.join("usr/local/bin/smsbridge");
    let service = root.join("etc/systemd/system/smsbridge.service");
    let template = root.join("etc/systemd/system/smsbridge@.service");
    let config = root.join("etc/smsbridge.toml");

    let output = install(Path::new(EXE), root)?;
    assert!(output.status.success(), "{output:?}");
    for (path, mode) in [
        (&binary, 0o755),
        (&service, 0o644),
        (&template, 0o644),
        (&config, 0o600),
    ] {
        assert_eq!(path.metadata()?.mode() & 0o7777, mode);
    }
    let single = fs::read_to_string(&service)?;
    let instance = fs::read_to_string(&template)?;
    assert!(single.contains("ExecStart=/usr/local/bin/smsbridge run\n"));
    assert!(single.contains("User=smsbridge\n"));
    assert!(instance.contains("User=smsbridge-%i\n"));
    assert!(instance.contains("ExecStart=/usr/local/bin/smsbridge run %i\n"));
    for unit in [single, instance] {
        assert!(unit.contains("StandardInput=file:/etc/smsbridge.toml\n"));
        assert!(!unit.contains("Environment"));
        assert!(unit.contains("DynamicUser=yes\n"));
        assert!(unit.contains("ProtectSystem=strict\n"));
        assert!(!unit.contains(SECRET));
    }
    assert_eq!(
        fs::read(&config)?,
        include_bytes!("../src/install/smsbridge.toml.example")
    );
    assert!(!root.join("etc/smsbridge.env").exists());
    assert!(!root.join("etc/smsbridge").exists());

    let settings =
        format!("[standalone]\nport = '/dev/ttyUSB5'\nwebhook_url = '{SECRET}?a=1&b=2'\n");
    fs::write(&config, &settings)?;
    let before = config.metadata()?.ino();
    let output = install(&binary, root)?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(config.metadata()?.ino(), before);
    assert_eq!(fs::read_to_string(config)?, settings);
    Ok(())
}

#[test]
fn imports_previous_settings_once_without_altering_the_originals() -> Result<()> {
    let dir = systemd_image()?;
    let root = dir.path();
    let legacy = root.join("etc/smsbridge.env");
    let device = root.join("etc/smsbridge/office.env");
    let path = root.join("etc/smsbridge.toml");
    fs::create_dir_all(device.parent().unwrap())?;
    let single = format!(
        "SMSBRIDGE_SERIAL_PORT=/dev/ttyUSB5\nSMSBRIDGE_WEBHOOK_URL={SECRET}\nSMSBRIDGE_HEALTH_INTERVAL_SECS=0\n"
    );
    let named = format!(
        "# office\nSMSBRIDGE_SERIAL_PORT=/dev/ttyUSB7\nSMSBRIDGE_RECEIVER='office'\n\
         SMSBRIDGE_WEBHOOK_URL=\"{SECRET}?a=$value&b=2#frag\"\n\
         SMSBRIDGE_BAUD_RATE=9600\nSMSBRIDGE_MULTIPART_TIMEOUT_SECS=40\n"
    );
    for (path, data) in [(&legacy, &single), (&device, &named)] {
        fs::write(path, data)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    assert!(install(Path::new(EXE), root)?.status.success());
    let before = fs::read_to_string(&path)?;
    let doc = before.parse::<toml_edit::DocumentMut>()?;
    assert_eq!(doc["standalone"]["port"].as_str(), Some("/dev/ttyUSB5"));
    assert_eq!(doc["standalone"]["webhook_url"].as_str(), Some(SECRET));
    assert_eq!(
        doc["standalone"]["health_interval_secs"].as_integer(),
        Some(0)
    );
    let entry = &doc["devices"]["office"];
    assert_eq!(
        entry["webhook_url"].as_str(),
        Some(format!("{SECRET}?a=$value&b=2#frag").as_str())
    );
    assert_eq!(entry["port"].as_str(), Some("/dev/ttyUSB7"));
    assert_eq!(entry["receiver"].as_str(), Some("office"));
    assert_eq!(entry["baud_rate"].as_integer(), Some(9600));
    assert_eq!(entry["multipart_timeout_secs"].as_integer(), Some(40));
    assert_eq!(fs::read_to_string(&legacy)?, single);
    assert_eq!(fs::read_to_string(&device)?, named);
    fs::write(device, "SMSBRIDGE_WEBHOOK_URL=invalid\n")?;
    assert!(install(Path::new(EXE), root)?.status.success());
    assert_eq!(fs::read_to_string(path)?, before);
    Ok(())
}

#[test]
fn incomplete_migration_never_replaces_the_previous_installation() -> Result<()> {
    let dir = systemd_image()?;
    let root = dir.path();
    let config = root.join("etc/smsbridge.toml");
    let unit = root.join("etc/systemd/system/smsbridge@.service");
    let legacy = root.join("etc/smsbridge/old.env");
    fs::create_dir_all(legacy.parent().unwrap())?;
    fs::create_dir_all(unit.parent().unwrap())?;
    fs::write(&unit, "original")?;
    let standalone = root.join("etc/smsbridge.env");
    fs::write(&standalone, format!("SMSBRIDGE_WEBHOOK_URL={SECRET}\n"))?;
    fs::set_permissions(&standalone, fs::Permissions::from_mode(0o600))?;
    let output = install(Path::new(EXE), root)?;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("missing port"));
    assert!(!config.exists());
    assert_eq!(fs::read_to_string(&unit)?, "original");
    fs::remove_file(standalone)?;

    fs::write(&legacy, format!("SMSBRIDGE_WEBHOOK_URL=\"{SECRET}\n"))?;
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o600))?;
    assert!(!install(Path::new(EXE), root)?.status.success());
    assert!(!config.exists());
    assert_eq!(fs::read_to_string(&unit)?, "original");
    fs::remove_file(&legacy)?;
    symlink(&unit, &legacy)?;
    assert!(!install(Path::new(EXE), root)?.status.success());
    assert!(!config.exists());
    assert_eq!(fs::read_to_string(unit)?, "original");
    Ok(())
}

#[test]
fn rejects_symlinks_and_non_private_configuration_before_installing() -> Result<()> {
    let dir = systemd_image()?;
    let root = dir.path();
    let config = root.join("etc/smsbridge.toml");
    fs::create_dir(root.join("etc"))?;
    let other = root.join("other");
    fs::write(&other, "untouched")?;
    let template = root.join("etc/systemd/system/smsbridge@.service");
    fs::create_dir_all(template.parent().unwrap())?;
    symlink(&other, &template)?;
    assert!(!install(Path::new(EXE), root)?.status.success());
    assert_eq!(fs::read_to_string(&other)?, "untouched");
    assert!(!config.exists());
    fs::remove_file(&template)?;
    symlink(&other, &config)?;
    assert!(!install(Path::new(EXE), root)?.status.success());
    assert!(config.is_symlink());
    assert_eq!(fs::read_to_string(other)?, "untouched");
    fs::remove_file(&config)?;
    fs::write(&config, SECRET)?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644))?;
    assert!(!install(Path::new(EXE), root)?.status.success());
    assert_eq!(fs::read_to_string(config)?, SECRET);
    assert!(!root.join("usr/local/bin/smsbridge").exists());
    assert!(!root.join("etc/systemd/system/smsbridge.service").exists());
    Ok(())
}
