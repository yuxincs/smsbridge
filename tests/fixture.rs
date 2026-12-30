//! Common command and installation fixtures for both test binaries.
use std::{
    io::{self, Write},
    process::{Command, Stdio},
};

use anyhow::Result;
use tempfile::TempDir;

pub fn command() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_smsbridge"));
    cmd.env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

// Short test inputs fit in a pipe. Closing the writer lets the child read to EOF.
pub fn stdin(data: &str) -> io::Result<io::PipeReader> {
    let (reader, mut writer) = io::pipe()?;
    writer.write_all(data.as_bytes())?;
    Ok(reader)
}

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
