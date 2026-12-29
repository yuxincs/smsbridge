//! One owner of the serial port and one independent webhook worker.
mod cli;
mod config;
mod delivery;
#[cfg(target_os = "linux")]
mod install;
mod modem;
mod queue;
#[cfg(target_os = "linux")]
mod registry;
mod sms;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{env, thread};

use anyhow::Result;
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};

use config::Config;
use queue::Queue;

const HTTP_WARNING: &str =
    "HTTP webhook sends SMS data without TLS. Use HTTPS or a trusted encrypted tunnel.";
const SYSTEMD_ONLY: &str = "only systemd is currently supported";

// Also terminate the other loop if a thread fails or unwinds.
struct StopOnExit<'a>(&'a AtomicBool);
impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn main() -> Result<()> {
    if env::args_os().len() == 1 {
        run(Config::read()?)
    } else {
        cli::run()
    }
}

fn run(config: Config) -> Result<()> {
    env_logger::Builder::new()
        .filter_module("smsbridge", log::LevelFilter::Info)
        .init();
    if config.webhook.scheme() == "http" {
        log::warn!("{HTTP_WARNING}");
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
