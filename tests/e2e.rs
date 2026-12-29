//! Each JSON script drives the real executable. Only a completed run can
//! produce a snapshot, even when INSTA_UPDATE=always is set.
mod commands;
mod device;
mod events;
#[cfg(target_os = "linux")]
mod terminal;
mod trace;
#[cfg(target_os = "linux")]
mod usb;
mod webhook;

use std::{collections::BTreeSet, fs, path::Path, process::ExitCode, time::Duration};

use anyhow::{Context, Result, ensure};
use libtest_mimic::{Arguments, Completion, Trial};

use serde_json::{Value, json};

use events::{Platform, Script};

const TIMEOUT: Duration = Duration::from_secs(10);
const TEST_DATA_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/testdata");

fn scenario(name: &str) -> Result<Completion> {
    let input = Path::new(TEST_DATA_DIR).join(format!("{name}.input.json"));
    let bytes = fs::read(&input).with_context(|| input.display().to_string())?;
    let script: Script =
        serde_json::from_slice(&bytes).with_context(|| input.display().to_string())?;
    let transcript = match script.platform {
        Platform::Any => events::run(script, None)?,
        #[cfg(target_os = "linux")]
        Platform::Linux => events::run(script, None)?,
        #[cfg(target_os = "linux")]
        Platform::Usb => {
            let Some(events) = usb::run(&input)? else {
                return Ok(Completion::ignored_with(
                    "requires systemctl as a mount point and unprivileged Linux user and mount namespaces",
                ));
            };
            events
        }
        #[cfg(not(target_os = "linux"))]
        Platform::Linux | Platform::Usb => return Ok(Completion::ignored_with("requires Linux")),
    };
    let transcript = format_json(&Value::Array(transcript), 0);
    insta::with_settings!({
        snapshot_path => TEST_DATA_DIR,
        prepend_module_to_snapshot => false,
        input_file => &input,
    }, {
        insta::assert_snapshot!(format!("{name}.output"), transcript);
    });
    Ok(Completion::Completed)
}

// Keep each short command/reply pair together. Long replies and payloads
// expand so that changing one field produces a small, readable snapshot diff.
fn format_json(value: &Value, depth: usize) -> String {
    let (open, parts, close) = match value {
        Value::Array(items) => (
            "[",
            items
                .iter()
                .map(|v| format_json(v, depth + 1))
                .collect::<Vec<_>>(),
            "]",
        ),
        Value::Object(fields) => (
            "{",
            fields
                .iter()
                .map(|(k, v)| format!("{}: {}", json!(k), format_json(v, depth + 1)))
                .collect(),
            "}",
        ),
        _ => return value.to_string(),
    };
    let line = format!("{open}{}{close}", parts.join(", "));
    if depth > 0 && !line.contains('\n') && depth * 2 + line.chars().count() <= 100 {
        return line;
    }
    let indent = "  ".repeat(depth);
    let body = parts.join(&format!(",\n{indent}  "));
    format!("{open}\n{indent}  {body}\n{indent}{close}")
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
