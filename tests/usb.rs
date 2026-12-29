//! Populate a disposable Linux USB tree. The runner owns its mount points.
use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};

use crate::{Runner, events, transcript::Step};

fn alias(name: &str) -> String {
    format!("dev/serial/by-id/usb-smsbridge-{name}-if00-port0")
}

pub fn attach(root: &Path, name: &str, index: usize, port: &str) -> Result<String> {
    ensure!(
        root.is_absolute() && root.parent().is_some(),
        "invalid fixture root"
    );
    let tty = format!("ttyUSB{index}");
    let device = root.join("sys/devices").join(&tty);
    let interface = device.join("if00");
    let serial = interface.join(&tty);
    let class = root.join("sys/class/tty").join(&tty);
    fs::create_dir_all(&class)?;
    fs::create_dir_all(serial.join("usb-serial"))?;
    symlink("usb-serial", serial.join("subsystem"))?;
    symlink(&serial, class.join("device"))?;

    // serialport follows device/subsystem, then reads the interface and
    // its parent USB device. Each modem gets a distinct physical location.
    fs::write(device.join("busnum"), (index + 1).to_string())?;
    fs::write(device.join("devpath"), "1")?;
    fs::write(device.join("idVendor"), "1e0e")?;
    fs::write(device.join("idProduct"), "9011")?;
    fs::write(device.join("serial"), name)?;
    fs::write(interface.join("bInterfaceNumber"), "00")?;
    fs::write(interface.join("interface"), "AT Port")?;

    let id = alias(name);
    fs::create_dir_all(root.join("dev/serial/by-id"))?;
    symlink(port, root.join("dev").join(&tty))?;
    symlink(format!("../../{tty}"), root.join(&id))?;
    Ok(format!("/{id}"))
}

pub fn detach(root: &Path, name: &str, index: usize) -> Result<()> {
    ensure!(
        root.is_absolute() && root.parent().is_some(),
        "invalid fixture root"
    );
    let tty = format!("ttyUSB{index}");
    let link = root.join(alias(name));
    ensure!(
        fs::read_link(&link)? == Path::new(&format!("../../{tty}")),
        "mismatched USB fixture"
    );
    fs::remove_file(link)?;
    fs::remove_file(root.join("dev").join(&tty))?;
    fs::remove_dir_all(root.join("sys/class/tty").join(&tty))?;
    fs::remove_dir_all(root.join("sys/devices").join(&tty))?;
    Ok(())
}

impl Runner<'_> {
    // Replay only the changes requested by systemctl, in invocation order.
    pub fn services(&mut self, root: &Path, code: i32, out: &mut Step<'_>) -> Result<()> {
        let jobs = root.join("run/jobs");
        if !jobs.try_exists()? {
            return Ok(());
        }
        ensure!(code == 0, "failed command changed service state");
        for job in fs::read_to_string(&jobs)?.lines() {
            match job.split_once(' ') {
                Some(("start", unit)) => {
                    let mut traffic = out.block();
                    self.start(Some(unit), &mut traffic)?;
                    out.nested(format!("started {unit} [{}]", self.selected), traffic);
                }
                Some(("stop", unit)) => {
                    let (&name, _) = self
                        .workers
                        .iter()
                        .find(|(_, w)| w.service.as_deref() == Some(unit))
                        .context("service not running")?;
                    let code = self.stop(name)?;
                    out.lines.push(format!("stopped {unit}  (exit {code})"));
                }
                _ => anyhow::bail!("invalid systemctl job"),
            }
        }
        fs::remove_file(jobs)?;
        Ok(())
    }
}

// Re-exec just one scenario in private user and mount namespaces. The parent
// remains responsible for comparing/accepting the snapshot and for cleanup.
pub fn run(input: &Path) -> Result<Option<String>> {
    if !Path::new("/usr/bin/systemctl").is_file() {
        return Ok(None);
    }
    let root = tempfile::tempdir()?;
    let ctl = root.path().join("systemctl");
    fs::write(&ctl, include_str!("systemctl.sh"))?;
    fs::set_permissions(&ctl, fs::Permissions::from_mode(0o700))?;
    let mut command = Command::new("unshare");
    command
        .env("LC_ALL", "C")
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
            "--",
            "sh",
            "-ec",
            include_str!("namespace.sh"),
            "smsbridge-test",
        ])
        .arg(root.path())
        .arg(env::current_exe()?)
        .arg(input)
        .stdin(Stdio::null());
    let output = match command.output() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    if diagnostic.starts_with("unshare:")
        && (diagnostic.contains("Operation not permitted")
            || diagnostic.contains("Permission denied"))
    {
        return Ok(None);
    }
    ensure!(output.status.success(), "USB scenario failed: {diagnostic}");
    Ok(Some(String::from_utf8(output.stdout)?))
}

pub fn isolated() -> Result<()> {
    let mut args = env::args_os().skip(2);
    let root = PathBuf::from(args.next().context("missing USB fixture root")?).canonicalize()?;
    let input = args.next().context("missing USB scenario")?;
    ensure!(root.parent().is_some(), "invalid USB fixture root");
    // Refuse to invoke host administration if the namespace is incomplete.
    for (source, target) in [
        ("etc", "/etc"),
        ("usr/local/bin", "/usr/local/bin"),
        ("run", "/run"),
        ("dev", "/dev"),
        ("sys/class/tty", "/sys/class/tty"),
        ("systemctl", "/usr/bin/systemctl"),
    ] {
        let src = root.join(source).symlink_metadata()?;
        let dst = fs::metadata(target)?;
        ensure!(
            src.ino() == dst.ino() && src.dev() == dst.dev(),
            "missing private mount for {target}"
        );
    }
    let script = serde_json::from_slice(&fs::read(input)?)?;
    let transcript = events::run(script, Some(&root))?;
    io::stdout().write_all(transcript.as_bytes())?;
    Ok(())
}
