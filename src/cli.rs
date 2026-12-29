//! Parse management commands independently of the normal bridge environment.
use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

const ENVIRONMENT: &str = "\
Bridge environment:
  SMSBRIDGE_WEBHOOK_URL            Required HTTP(S) endpoint
  SMSBRIDGE_SERIAL_PORT            Required serial device for AT commands
  SMSBRIDGE_RECEIVER               Receiving phone number or label for this modem
  SMSBRIDGE_BAUD_RATE              Baud rate (default 115200)
  SMSBRIDGE_MULTIPART_TIMEOUT_SECS Seconds to wait for missing segments (default 300)
  SMSBRIDGE_HEALTH_INTERVAL_SECS   Heartbeat interval (default 300, 0 disables)";

#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true, after_help = ENVIRONMENT)]
#[command(
    about = "Forward incoming SMS to a JSON webhook. Run without arguments to start the bridge."
)]
struct Args {
    /// Install the Linux systemd units, binary and initial /etc/smsbridge.toml.
    ///
    /// Run as root on a systemd host. Installation leaves services stopped or
    /// running as they were. Set DESTDIR to stage an offline systemd image.
    #[arg(long)]
    install: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Read smsbridge.toml from standard input and forward SMS for one modem.
    #[cfg(target_os = "linux")]
    Run {
        /// Registered modem name. Omit to use the [standalone] section.
        name: Option<String>,
    },
    /// Manage registered modems and their systemd services.
    #[command(subcommand)]
    Device(Device),
}

#[derive(Subcommand)]
pub enum Device {
    /// Register, enable and start one modem.
    ///
    /// With no port, choose an eligible modem by its /dev/serial/by-id/ path.
    /// Offline and non-interactive setup require a port. For scripts, set
    /// SMSBRIDGE_WEBHOOK_URL or pipe the URL on standard input. Registration
    /// starts processing existing SMS immediately.
    Add {
        /// Short instance name, for example modem1.
        name: String,
        /// Skip discovery with this AT port or SMSBRIDGE_SERIAL_PORT.
        #[arg(long)]
        port: Option<String>,
        /// Unique SIM phone number or label, or set SMSBRIDGE_RECEIVER.
        #[arg(long)]
        receiver: Option<String>,
    },
    /// Show registered device names, serial ports and service states.
    List,
    /// Stop and disable a modem and delete its configuration.
    Remove { name: String },
}

pub fn run() -> Result<()> {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) if !error.use_stderr() => return Ok(error.print()?),
        // Parser errors can echo unrecognized arguments, including secrets.
        Err(_) => bail!("unexpected arguments, see --help or device --help"),
    };
    #[cfg(target_os = "linux")]
    match args.command {
        Some(Command::Run { name }) => crate::run(crate::registry::from_stdin(name.as_deref())?),
        Some(Command::Device(command)) => crate::install::device::run(command),
        None if args.install => crate::install::run(),
        None => bail!("unexpected arguments, see --help"),
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        bail!(crate::SYSTEMD_ONLY)
    }
}
