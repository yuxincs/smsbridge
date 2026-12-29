//! Parse management commands independently of the normal bridge environment.
use anyhow::{Result, bail};
use clap::Parser;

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

    #[cfg(target_os = "linux")]
    #[command(subcommand)]
    command: Option<Command>,
}

#[cfg(target_os = "linux")]
#[derive(clap::Subcommand)]
enum Command {
    /// Read smsbridge.toml from standard input and forward SMS for one modem.
    Run {
        /// Registered modem name. Omit to use the [standalone] section.
        name: Option<String>,
    },
}

pub fn run() -> Result<()> {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) if !error.use_stderr() => return Ok(error.print()?),
        // Parser errors can echo unrecognized arguments, including secrets.
        Err(_) => bail!("unexpected arguments, see --help"),
    };
    #[cfg(target_os = "linux")]
    match args.command {
        Some(Command::Run { name }) => crate::run(crate::registry::from_stdin(name.as_deref())?),
        None if args.install => crate::install::run(),
        None => bail!("unexpected arguments, see --help"),
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        bail!(crate::SYSTEMD_ONLY)
    }
}
