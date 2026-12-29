//! Disposable installation root for both test binaries.
use anyhow::Result;
use tempfile::TempDir;

pub fn systemd_image() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    #[cfg(target_os = "linux")]
    {
        use std::{fs, os::unix::fs::PermissionsExt};

        let manager = dir.path().join("usr/lib/systemd/systemd");
        fs::create_dir_all(manager.parent().unwrap())?;
        // The installer may inspect a target image, but must never run its binaries.
        fs::write(&manager, "#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(manager, fs::Permissions::from_mode(0o755))?;
    }
    Ok(dir)
}
