//! Explicit Linux administration. The bridge never enters this code.
pub mod device;
mod discovery;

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

const BINARY_PATH: &str = "usr/local/bin/smsbridge";
const CONFIG_PATH: &str = "etc/smsbridge.toml";
const TEMPLATE_PATH: &str = "etc/systemd/system/smsbridge@.service";
const CONFIG_TEMPLATE: &[u8] = include_bytes!("smsbridge.toml.example");

fn service(user: &str, instance: &str) -> String {
    format!(
        include_str!("smsbridge.service.in"),
        user = user,
        instance = instance
    )
}

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|file| file.is_file() && file.mode() & 0o111 != 0)
}

struct Target {
    root: PathBuf,
    // An offline image must never invoke the host's service manager.
    systemctl: Option<&'static str>,
}

fn target() -> Result<Target> {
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
        return Ok(Target {
            root,
            systemctl: None,
        });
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
    ensure!(geteuid().is_root(), "run this command as root with sudo");
    Ok(Target {
        root: PathBuf::from("/"),
        systemctl: Some(systemctl),
    })
}

// Pass only fixed operations and checked unit names. Do not forward the
// caller's environment or echo diagnostics that might include settings.
fn systemctl(executable: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(executable)
        .env_clear()
        .arg("--no-pager")
        .args(args)
        .output()
        .context("running systemctl")?;
    ensure!(
        output.status.success(),
        "systemctl {} failed ({})",
        args[0],
        output.status
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

pub fn run() -> Result<()> {
    let target = target()?;
    install(&target.root)?;
    let Some(ctl) = target.systemctl else {
        return Ok(());
    };
    systemctl(ctl, &["daemon-reload"])?;
    println!("Installed smsbridge.service and smsbridge@.service.");
    println!("Configuration is in /etc/smsbridge.toml.");
    println!("Run sudo smsbridge device add NAME for each modem.");
    println!("Restart running services to apply upgrades.");
    Ok(())
}

fn install(root: &Path) -> Result<()> {
    let config = root.join(CONFIG_PATH);
    if let Some(etc) = config.parent().and_then(|dir| dir.symlink_metadata().ok()) {
        ensure!(etc.is_dir(), "unsafe /etc directory");
    }
    let unit = root.join("etc/systemd/system/smsbridge.service");
    let template = root.join(TEMPLATE_PATH);
    let binary = root.join(BINARY_PATH);
    let has_config = private_config(&config)?.is_some();
    regular_file(&unit)?;
    regular_file(&template)?;
    regular_file(&binary)?;

    if has_config {
        crate::registry::Registry::parse(&fs::read_to_string(&config)?)?;
    }

    // Finish staging all files before replacing any of them. Rename also works
    // when the installed executable is running or is the installer itself.
    let executable = File::open("/proc/self/exe").context("opening the running executable")?;
    let new_binary = stage(&binary, executable, 0o755)?;
    let single = service("smsbridge", "");
    let instance = service("smsbridge-%i", " %i");
    let new_unit = stage(&unit, single.as_bytes(), 0o644)?;
    let new_template = stage(&template, instance.as_bytes(), 0o644)?;
    if !has_config {
        stage(&config, CONFIG_TEMPLATE, 0o600)?
            .persist_noclobber(&config)
            .context("creating smsbridge.toml")?;
    }
    new_binary
        .persist(&binary)
        .context("installing smsbridge")?;
    new_unit
        .persist(&unit)
        .context("installing smsbridge.service")?;
    new_template
        .persist(&template)
        .context("installing smsbridge@.service")?;
    Ok(())
}

fn private_config(config: &Path) -> Result<Option<fs::Metadata>> {
    let existing = regular_file(config)?;
    if let Some(info) = &existing {
        ensure!(
            info.uid() == geteuid().as_raw() && info.mode() & 0o077 == 0,
            "{} must be owned by the installing user and private (chmod 600)",
            config.display()
        );
    }
    Ok(existing)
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
