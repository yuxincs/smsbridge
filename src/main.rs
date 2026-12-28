//! One owner of the serial port and one independent webhook worker.
mod config;
mod delivery;
#[cfg(target_os = "linux")]
mod install;
mod modem;
mod queue;
mod sms;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{env, thread};

use anyhow::{Result, bail, ensure};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};

use config::Config;
use queue::Queue;

const SYSTEMD_ONLY: &str = "only systemd is currently supported";

const HELP: &str = "\
Usage: smsbridge [--help | --version | --install]

Forward incoming modem SMS to a JSON webhook. Configure with environment variables.

--install  Install the binary, systemd units and initial /etc/smsbridge.env on Linux.
           Run as root on a systemd host. Does not enable or start the service.
           Use smsbridge@NAME.service with /etc/smsbridge/NAME.env per modem.
           For offline installs, set DESTDIR to the root of a systemd image.

SMSBRIDGE_WEBHOOK_URL            Required HTTP(S) endpoint
SMSBRIDGE_SERIAL_PORT            Serial device (default /dev/ttyUSB2)
SMSBRIDGE_RECEIVER               Receiving phone number or label for this modem
SMSBRIDGE_BAUD_RATE              Baud rate (default 115200)
SMSBRIDGE_MULTIPART_TIMEOUT_SECS Seconds to wait for missing segments (default 300)
SMSBRIDGE_HEALTH_INTERVAL_SECS   Heartbeat interval (default 300, 0 disables)";

// Also terminate the other loop if a thread fails or unwinds.
struct StopOnExit<'a>(&'a AtomicBool);
impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let Some(arg) = args.next() else {
        return run();
    };
    ensure!(args.next().is_none(), "unexpected arguments, see --help");
    match arg.to_str() {
        Some("--help" | "-h") => println!("{HELP}"),
        Some("--version" | "-V") => println!("smsbridge {}", env!("CARGO_PKG_VERSION")),
        #[cfg(target_os = "linux")]
        Some("--install") => return install::run(),
        #[cfg(not(target_os = "linux"))]
        Some("--install") => bail!(SYSTEMD_ONLY),
        _ => bail!("unexpected argument, see --help"),
    }
    Ok(())
}

fn run() -> Result<()> {
    let config = Config::read()?;
    env_logger::Builder::new()
        .filter_module("smsbridge", log::LevelFilter::Info)
        .init();
    if config.webhook.scheme() == "http" {
        log::warn!(
            "HTTP webhook sends SMS data without TLS. Use HTTPS or a trusted encrypted tunnel."
        );
    }

    let stop = Arc::new(AtomicBool::new(false));
    flag::register(SIGINT, stop.clone())?;
    flag::register(SIGTERM, stop.clone())?;
    let ready = AtomicBool::new(false);
    let queue = Queue::new(config.multipart_timeout, config.receiver.clone());

    thread::scope(|scope| {
        let sender = scope.spawn(|| {
            let _shutdown = StopOnExit(&stop);
            delivery::run(&config, &queue, &stop, &ready)
        });
        let _shutdown = StopOnExit(&stop);
        modem::run(&config.port, config.baud, &stop, &ready, &queue);
        stop.store(true, Ordering::Relaxed);
        queue.wake();
        sender.join().expect("webhook worker panicked")
    })
}
