//! Explicit Linux installation. The service never enters this code.
use std::{
    env,
    fs::{self, File, Permissions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use rustix::process::geteuid;
use tempfile::NamedTempFile;

use crate::SYSTEMD_ONLY;

const SERVICE: &[u8] = include_bytes!("smsbridge.service");
const TEMPLATE: &[u8] = include_bytes!("smsbridge.env.example");

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|file| file.is_file() && file.mode() & 0o111 != 0)
}

pub fn run() -> Result<()> {
    // Stage an offline image without contacting the host's systemd.
    if let Some(dir) = env::var_os("DESTDIR") {
        let root = PathBuf::from(dir);
        ensure!(root.is_absolute(), "DESTDIR must be an absolute path");
        let root = root.canonicalize().context("opening DESTDIR")?;
        ensure!(
            root.parent().is_some(),
            "DESTDIR must be a staging directory"
        );
        // An offline image has no runtime state in /run. Check its own manager.
        ensure!(
            ["usr/lib/systemd/systemd", "lib/systemd/systemd"]
                .iter()
                .filter_map(|path| root.join(path).canonicalize().ok())
                .any(|path| path.starts_with(&root) && executable(&path)),
            "{SYSTEMD_ONLY} (no systemd executable found in DESTDIR)"
        );
        return install(&root);
    }

    // This is the same runtime check as sd_booted(3). A systemctl binary
    // can also be installed on a host using a different init system.
    ensure!(
        Path::new("/run/systemd/system").is_dir(),
        "{SYSTEMD_ONLY} (no running systemd manager detected)"
    );
    let systemctl = ["/usr/bin/systemctl", "/bin/systemctl"]
        .into_iter()
        .find(|path| executable(Path::new(path)))
        .with_context(|| format!("{SYSTEMD_ONLY} (systemctl missing or not executable)"))?;
    ensure!(geteuid().is_root(), "run --install as root with sudo");
    install(Path::new("/"))?;
    let status = Command::new(systemctl)
        .env_clear()
        .arg("daemon-reload")
        .status()
        .context("running systemctl daemon-reload")?;
    ensure!(
        status.success(),
        "systemctl daemon-reload failed ({status})"
    );
    println!(
        "Installed smsbridge.service. Review SMSBRIDGE_WEBHOOK_URL and the modem port with sudoedit /etc/smsbridge.env."
    );
    println!("Run sudo systemctl enable --now smsbridge.service to enable and start it.");
    println!(
        "For a running service, apply upgrades with sudo systemctl restart smsbridge.service."
    );
    Ok(())
}

fn install(root: &Path) -> Result<()> {
    let config = root.join("etc/smsbridge.env");
    let unit = root.join("etc/systemd/system/smsbridge.service");
    let binary = root.join("usr/local/bin/smsbridge");
    let existing = regular_file(&config)?;
    if let Some(info) = &existing {
        ensure!(
            info.uid() == geteuid().as_raw() && info.mode() & 0o077 == 0,
            "{} must be owned by the installing user and private (chmod 600)",
            config.display()
        );
    }
    regular_file(&unit)?;
    regular_file(&binary)?;

    // Finish writing both files before replacing either one. Rename also works
    // when the installed executable is running or is the installer itself.
    let executable = File::open("/proc/self/exe").context("opening the running executable")?;
    let new_binary = stage(&binary, executable, 0o755)?;
    let new_unit = stage(&unit, SERVICE, 0o644)?;
    if existing.is_none() {
        stage(&config, TEMPLATE, 0o600)?
            .persist_noclobber(&config)
            .context("creating smsbridge.env")?;
    }
    new_binary
        .persist(&binary)
        .context("installing smsbridge")?;
    new_unit
        .persist(&unit)
        .context("installing smsbridge.service")?;
    Ok(())
}

fn regular_file(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => {
            ensure!(
                info.is_file(),
                "refusing to replace a non-regular file at {}",
                path.display()
            );
            Ok(Some(info))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("checking {}", path.display())),
    }
}

fn stage(path: &Path, mut contents: impl Read, mode: u32) -> Result<NamedTempFile> {
    let dir = path.parent().unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let mut file =
        NamedTempFile::new_in(dir).with_context(|| format!("staging {}", path.display()))?;
    io::copy(&mut contents, &mut file).with_context(|| format!("copying {}", path.display()))?;
    file.as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    Ok(file)
}
