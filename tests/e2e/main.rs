//! Each pair in tests/scenarios runs the compiled bridge in a fresh process.
mod device;
mod webhook;

use std::{collections::BTreeSet, env, fs, path::Path, process::ExitCode, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use libtest_mimic::{Arguments, Trial};
use serde::Deserialize;
use serde_json::Value;
use similar::TextDiff;

use device::{Bridge, Sms};
use webhook::Webhook;

const TIMEOUT: Duration = Duration::from_secs(10);
const SCENARIOS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/scenarios");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Script {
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
    let mut bridge = Bridge::start(&script, &hook.url())?;
    for (index, step) in script.steps.iter().enumerate() {
        let result = (|| match step {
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
                bridge = Bridge::start(&script, &hook.url())?;
                Ok(())
            }
        })();
        result.with_context(|| format!("step {}: {step:?}", index + 1))?;
    }
    hook.check_complete()?;
    bridge.quiet()?;
    hook.quiet()?;
    bridge.stop()?;
    hook.quiet()?;
    Ok(hook.events)
}

fn scenario(name: &str, update: bool) -> Result<()> {
    let root = Path::new(SCENARIOS);
    let input = root.join(format!("{name}.input.json"));
    let output = root.join(format!("{name}.output.json"));
    let script =
        serde_json::from_slice(&fs::read(&input).with_context(|| input.display().to_string())?)
            .with_context(|| input.display().to_string())?;
    let expected: Option<Vec<Value>> = match fs::read(&output) {
        Ok(data) => {
            Some(serde_json::from_slice(&data).with_context(|| output.display().to_string())?)
        }
        Err(e) if update && e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| output.display().to_string()),
    };

    // Only the script drives the mock. Expected deliveries never drive the process.
    let actual = run(script)?;
    if expected.as_ref() == Some(&actual) {
        return Ok(());
    }
    let actual = serde_json::to_string_pretty(&actual)? + "\n";
    if update {
        return fs::write(&output, actual).with_context(|| output.display().to_string());
    }
    let expected = serde_json::to_string_pretty(&expected)? + "\n";
    bail!(
        "{}",
        TextDiff::from_lines(&expected, &actual)
            .unified_diff()
            .header(&format!("{name}.output.json"), "actual deliveries")
    )
}

fn main() -> Result<ExitCode> {
    let args = Arguments::from_args();
    let update = env::var_os("SMSBRIDGE_UPDATE_GOLDENS").is_some_and(|v| v == "1");
    // Discover both sides so an orphaned output or a typo fails loudly.
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(SCENARIOS)? {
        let file = entry?.file_name();
        let file = file.to_str().context("non-UTF-8 scenario filename")?;
        if file.ends_with(".json") {
            let name = file
                .strip_suffix(".input.json")
                .or_else(|| file.strip_suffix(".output.json"))
                .with_context(|| format!("unexpected fixture name: {file}"))?;
            ensure!(!name.is_empty(), "empty scenario name");
            names.insert(name.to_owned());
        }
    }
    ensure!(!names.is_empty(), "no golden tests in {SCENARIOS}");
    let tests = names
        .into_iter()
        .map(|name| {
            Trial::test(name.clone(), move || {
                scenario(&name, update).map_err(|e| format!("{e:#}").into())
            })
        })
        .collect();
    Ok(libtest_mimic::run(&args, tests).exit_code())
}
