//! The installer intentionally writes files. Stage them away from the host system.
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
fn installs_the_bundle_and_preserves_private_settings_on_upgrade() -> Result<()> {
    let dir = systemd_image()?;
    let root = dir.path();
    let binary = root.join("usr/local/bin/smsbridge");
    let service = root.join("etc/systemd/system/smsbridge.service");
    let env = root.join("etc/smsbridge.env");

    let output = install(Path::new(EXE), root)?;
    assert!(output.status.success(), "{output:?}");
    for (path, mode) in [(&binary, 0o755), (&service, 0o644), (&env, 0o600)] {
        assert_eq!(path.metadata()?.mode() & 0o7777, mode);
    }
    assert_eq!(
        fs::read(&service)?,
        include_bytes!("../src/install/smsbridge.service")
    );
    assert_eq!(
        fs::read(&env)?,
        include_bytes!("../src/install/smsbridge.env.example")
    );

    let settings = format!("SMSBRIDGE_WEBHOOK_URL={SECRET}?a=1&b=2\n");
    fs::write(&env, &settings)?;
    let before = env.metadata()?.ino();
    let output = install(&binary, root)?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(env.metadata()?.ino(), before);
    assert_eq!(fs::read_to_string(env)?, settings);
    Ok(())
}

#[test]
fn rejects_symlinks_and_non_private_configuration_before_installing() -> Result<()> {
    let dir = systemd_image()?;
    let root = dir.path();
    let env = root.join("etc/smsbridge.env");
    fs::create_dir(root.join("etc"))?;
    let other = root.join("other");
    fs::write(&other, "untouched")?;
    symlink(&other, &env)?;
    assert!(!install(Path::new(EXE), root)?.status.success());
    assert!(env.is_symlink());
    assert_eq!(fs::read_to_string(other)?, "untouched");
    fs::remove_file(&env)?;
    fs::write(&env, SECRET)?;
    fs::set_permissions(&env, fs::Permissions::from_mode(0o644))?;
    assert!(!install(Path::new(EXE), root)?.status.success());
    assert_eq!(fs::read_to_string(env)?, SECRET);
    assert!(!root.join("usr/local/bin/smsbridge").exists());
    assert!(!root.join("etc/systemd/system/smsbridge.service").exists());
    Ok(())
}
