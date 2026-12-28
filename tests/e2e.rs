//! Each scenario runs a fresh bridge process for each simulated modem.
mod device;
mod trace;
mod webhook;

use std::{collections::BTreeSet, fs, path::Path, process::ExitCode, time::Duration};

use anyhow::{Context, Result, ensure};
use libtest_mimic::{Arguments, Trial};
use serde::Deserialize;
use serde_json::Value;

use device::{Bridge, Sms};
use webhook::Webhook;

const TIMEOUT: Duration = Duration::from_secs(10);
const TEST_DATA_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/testdata");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
    #[serde(default)]
    receivers: Vec<String>,
    #[serde(default)]
    heartbeat: bool,
    #[serde(default)]
    manual_storage: bool,
    multipart_timeout_secs: Option<u32>,
    steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Device(usize),
    Scan(Vec<Sms>),
    Notify(Sms),
    Read(Sms),
    Delete(Vec<u32>),
    At { command: String, reply: Vec<String> },
    Send(Vec<String>),
    Webhook(u16),
    HoldWebhook,
    Respond(u16),
    Quiet,
    Restart,
}

fn run(script: Script) -> Result<Vec<Value>> {
    ensure!(!script.steps.is_empty(), "empty device script");
    let mut hook = Webhook::new()?;
    let url = hook.url();
    let start = |index| {
        Bridge::start(
            &script,
            &url,
            script.receivers.get(index).map(String::as_str),
        )
    };
    let count = script.receivers.len().max(1);
    let mut devices = (0..count).map(start).collect::<Result<Vec<_>>>()?;
    let mut selected = 0;
    for (index, step) in script.steps.iter().enumerate() {
        let bridge = &mut devices[selected];
        let result = (|| match step {
            Step::Device(number) => {
                ensure!((1..=count).contains(number), "unknown modem {number}");
                selected = number - 1;
                Ok(())
            }
            Step::Scan(messages) => bridge.scan(messages),
            Step::Notify(sms) => bridge.notify(sms),
            Step::Read(sms) => bridge.read(sms),
            Step::Delete(slots) => bridge.delete(slots),
            Step::At { command, reply } => {
                bridge.expect(command)?;
                bridge.send(&reply.join("\r\n"))
            }
            Step::Send(lines) => bridge.send(&lines.join("\r\n")),
            Step::Webhook(status) => {
                hook.receive()?;
                hook.respond(*status)
            }
            Step::HoldWebhook => hook.receive(),
            Step::Respond(status) => hook.respond(*status),
            Step::Quiet => {
                bridge.quiet()?;
                hook.quiet()
            }
            Step::Restart => {
                hook.check_complete()?;
                bridge.stop()?;
                *bridge = start(selected)?;
                Ok(())
            }
        })();
        result.with_context(|| format!("step {}: {step:?}", index + 1))?;
    }
    hook.check_complete()?;
    for bridge in &mut devices {
        bridge.quiet()?;
        bridge.stop()?;
    }
    hook.quiet()?;
    Ok(hook.events)
}

fn scenario(name: &str) -> Result<()> {
    let input = Path::new(TEST_DATA_DIR).join(format!("{name}.input.json"));
    let script =
        serde_json::from_slice(&fs::read(&input).with_context(|| input.display().to_string())?)
            .with_context(|| input.display().to_string())?;

    // Only a completed device script can produce a snapshot for review.
    let deliveries = run(script)?;
    insta::with_settings!({
        snapshot_path => TEST_DATA_DIR,
        prepend_module_to_snapshot => false,
        input_file => &input,
    }, {
        insta::assert_json_snapshot!(format!("{name}.output"), deliveries);
    });
    Ok(())
}

fn main() -> Result<ExitCode> {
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
            Trial::test(name.clone(), move || {
                scenario(&name).map_err(|e| format!("{e:#}").into())
            })
        })
        .collect();
    Ok(libtest_mimic::run(&args, tests).exit_code())
}
