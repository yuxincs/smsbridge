//! Each JSON script drives the real executable. Only a completed run can
//! produce a snapshot, even when INSTA_UPDATE=always is set.
mod commands;
mod device;
mod events;
mod fixture;
#[cfg(target_os = "linux")]
mod terminal;
mod transcript;
#[cfg(target_os = "linux")]
mod usb;
mod webhook;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::{Command, ExitCode, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use libtest_mimic::{Arguments, Completion, Trial};
use serde::Deserialize;

use commands::Registry;
use device::{Modem, Sms};
use events::Worker;
use webhook::Webhook;

const TIMEOUT: Duration = Duration::from_secs(10);
const TEST_DATA_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/testdata");

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Platform {
    #[default]
    Any,
    Linux,
    NonLinux,
    Usb,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Script {
    platform: Platform,
    modem: Option<device::Fixture>,
    webhook: Option<webhook::Fixture>,
    receivers: BTreeMap<String, String>,
    heartbeat: bool,
    manual_storage: bool,
    multipart_timeout_secs: Option<u32>,
    events: Vec<Event>,
}

impl Script {
    // Both fixture setup and hand-scripted interactions use the same real I/O.
    fn prepare(&mut self) -> Result<()> {
        if let Some(modem) = self.modem.take() {
            if let Some(receiver) = modem.receiver {
                ensure!(
                    self.receivers.insert("modem".into(), receiver).is_none(),
                    "two receivers for modem"
                );
            }
            let mut setup = vec![Event::Connect("modem".into()), Event::Start];
            if let Some(inbox) = modem.inbox {
                setup.push(Event::Scan(inbox));
            }
            setup.append(&mut self.events);
            self.events = setup;
        }
        if let Some(hook) = self.webhook.take() {
            self.events
                .extend(hook.responses.into_iter().map(Event::Webhook));
        }
        ensure!(!self.events.is_empty(), "empty event script");
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Cli(Vec<String>),
    Admin(Vec<String>),
    Tty(Vec<String>),
    Run(String),
    Input(String),
    Connect(String),
    Disconnect(String),
    Device(String),
    Start,
    Stop,
    Restart,
    Scan(Vec<Sms>),
    Notify(Sms),
    Read(Sms),
    Drain,
    At { command: String, reply: Vec<String> },
    Expect(String),
    Send(Vec<String>),
    Webhook(webhook::Reply),
    HoldWebhook,
    Respond(webhook::Reply),
    Quiet,
}

struct Runner<'a> {
    script: &'a Script,
    pending: &'a [Event],
    steps: Vec<String>,
    staged: Option<tempfile::TempDir>,
    usb: Option<&'a Path>,
    registry: Registry,
    hook: Webhook,
    selected: &'a str,
    // Unplugging hardware does not stop its bridge process.
    modems: BTreeMap<&'a str, Modem>,
    workers: BTreeMap<&'a str, Worker>,
    #[cfg(target_os = "linux")]
    next_index: usize,
}

fn command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_smsbridge"));
    cmd.env_clear()
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn scenario(name: &str) -> Result<Completion> {
    let input = Path::new(TEST_DATA_DIR).join(format!("{name}.input.json"));
    let bytes = fs::read(&input).with_context(|| input.display().to_string())?;
    let script: Script =
        serde_json::from_slice(&bytes).with_context(|| input.display().to_string())?;
    let transcript = match script.platform {
        #[cfg(target_os = "linux")]
        Platform::NonLinux => return Ok(Completion::ignored_with("only runs outside Linux")),
        #[cfg(target_os = "linux")]
        Platform::Usb => {
            let Some(transcript) = usb::run(&input)? else {
                return Ok(Completion::ignored_with(
                    "requires systemctl as a mount point and unprivileged Linux user and mount namespaces",
                ));
            };
            transcript
        }
        #[cfg(not(target_os = "linux"))]
        Platform::Linux | Platform::Usb => return Ok(Completion::ignored_with("requires Linux")),
        _ => events::run(script, None)?,
    };
    insta::with_settings!({
        snapshot_path => TEST_DATA_DIR,
        prepend_module_to_snapshot => false,
        input_file => &input,
    }, {
        insta::assert_snapshot!(format!("{name}.output"), transcript);
    });
    Ok(Completion::Completed)
}

fn main() -> Result<ExitCode> {
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--isolated-usb")
    {
        usb::isolated()?;
        return Ok(ExitCode::SUCCESS);
    }
    let args = Arguments::from_args();
    // Discover both sides so an orphaned output or a typo fails loudly.
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(TEST_DATA_DIR)? {
        let file = entry?.file_name();
        let file = file.to_str().context("non-UTF-8 scenario filename")?;
        if file.ends_with(".json") || file.ends_with(".snap") {
            let name = file
                .strip_suffix(".input.json")
                .or_else(|| file.strip_suffix(".output.snap"))
                .with_context(|| format!("unexpected fixture name: {file}"))?;
            ensure!(!name.is_empty(), "empty scenario name");
            names.insert(name.to_owned());
        }
    }
    ensure!(!names.is_empty(), "no golden tests in {TEST_DATA_DIR}");
    let tests = names
        .into_iter()
        .map(|name| {
            Trial::ignorable_test(name.clone(), move || {
                scenario(&name).map_err(|e| format!("{e:#}").into())
            })
        })
        .collect();
    Ok(libtest_mimic::run(&args, tests).exit_code())
}
