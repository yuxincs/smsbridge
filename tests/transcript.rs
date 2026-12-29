//! Display completed events in script order. Only modem replies may use PDU labels.
use std::collections::HashMap;

use serde_json::{Map, Value};

pub fn render(events: Vec<Value>, modem_lines: Vec<&str>) -> String {
    let pdus = pdu_labels(modem_lines);
    events
        .into_iter()
        .enumerate()
        .map(|(i, event)| format_event(i + 1, event, &pdus))
        .collect::<Vec<_>>()
        .join("\n\n")
}

// Number by input order so swapped replies still produce a snapshot diff.
// Look up the exact spelling, even when two lines encode the same bytes.
fn pdu_labels(lines: Vec<&str>) -> HashMap<&str, String> {
    let mut numbers = HashMap::new();
    let mut labels = HashMap::new();
    for line in lines {
        if line.len() < 48
            || !line.len().is_multiple_of(2)
            || !line.bytes().all(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        let upper = line.to_ascii_uppercase();
        let suffix = if line == upper {
            ""
        } else if line == line.to_ascii_lowercase() {
            ", lowercase"
        } else {
            continue;
        };
        let next = numbers.len() + 1;
        let id = numbers.entry(upper).or_insert(next);
        labels.insert(line, format!("$PDU({id}{suffix})"));
    }
    labels
}

fn format_event(index: usize, event: Value, pdus: &HashMap<&str, String>) -> String {
    let Value::Object(mut fields) = event else {
        panic!("expected event object")
    };
    let mut title = format!("{index:02}. {}", string(&fields.remove("event").unwrap()));
    let mut body = Vec::new();

    if let Some(device) = fields.remove("device") {
        title.push_str(&format!(" [{}]", string(&device)));
    }
    if let Some(port) = fields.remove("port") {
        title.push_str(&format!("  {}", string(&port)));
    }
    if let Some(args) = fields.remove("args") {
        title.push_str("  smsbridge");
        for arg in array(&args) {
            title.push(' ');
            title.push_str(&word(arg));
        }
    }
    if let Some(input) = fields.remove("value") {
        title.push_str(&format!("  {input}"));
    }
    if let Some(code) = fields.remove("exit_code") {
        title.push_str(&format!("  (exit {code})"));
    }

    if let Some(request) = fields.remove("request") {
        assert_eq!(request["destination"], "webhook");
        title.push_str(&format!("  POST {}", word(&request["path"])));
        if let Some(key) = request.get("idempotency_key") {
            body.push(format!("    Idempotency-Key: {}", line(key)));
        }
        let json = serde_json::to_string_pretty(&request["payload"]).unwrap();
        body.extend(json.lines().map(|line| format!("    {line}")));
    }
    if let Some(status) = fields.remove("status") {
        title.push_str(&format!("  -> HTTP {status}"));
    }

    if let Some(command) = fields.remove("command") {
        body.push(format!("    > {}", line(&command)));
    }
    for key in ["reply", "lines"] {
        if let Some(lines) = fields.remove(key) {
            replies(&mut body, "    ", &lines, pdus);
        }
    }
    if let Some(traffic) = fields.remove("exchanges") {
        exchanges(&mut body, "    ", &traffic, pdus);
    }
    cli_output(&mut body, &mut fields, pdus);

    // A newly recorded field must never silently disappear from the golden test.
    assert!(
        fields.is_empty(),
        "unrendered event fields: {:?}",
        fields.keys()
    );
    body.insert(0, title);
    body.join("\n")
}

fn cli_output(
    body: &mut Vec<String>,
    fields: &mut Map<String, Value>,
    pdus: &HashMap<&str, String>,
) {
    if let Some(probes) = fields.remove("probes") {
        if array(&probes).is_empty() {
            body.push("    probes  (none)".into());
        }
        for probe in array(&probes) {
            body.push(format!("    probe [{}]", string(&probe["device"])));
            exchanges(body, "      ", &probe["exchanges"], pdus);
        }
    }
    for stream in ["stderr", "stdout"] {
        if let Some(lines) = fields.remove(stream) {
            for value in array(&lines) {
                body.push(format!("    {stream} | {}", line(value)));
            }
        }
    }
    if let Some(config) = fields.remove("config") {
        let devices = config["devices"].as_object().unwrap();
        let empty = if devices.is_empty() {
            "  (no devices)"
        } else {
            ""
        };
        body.push(format!(
            "    config  mode={}{empty}",
            string(&config["mode"])
        ));
        for (name, settings) in devices {
            let mut row = format!("      {name}");
            for (key, value) in settings.as_object().unwrap() {
                row.push_str(&format!("  {key}={}", word(value)));
            }
            body.push(row);
        }
    }
    if let Some(started) = fields.remove("started") {
        for (unit, service) in started.as_object().unwrap() {
            body.push(format!(
                "    started {unit} [{}]",
                string(&service["device"])
            ));
            exchanges(body, "      ", &service["exchanges"], pdus);
        }
    }
    if let Some(stopped) = fields.remove("stopped") {
        for (unit, service) in stopped.as_object().unwrap() {
            body.push(format!(
                "    stopped {unit}  (exit {})",
                service["exit_code"]
            ));
        }
    }
}

fn exchanges(out: &mut Vec<String>, indent: &str, traffic: &Value, pdus: &HashMap<&str, String>) {
    for exchange in array(traffic) {
        if let Some(command) = exchange.get("command") {
            out.push(format!("{indent}> {}", line(command)));
            replies(out, indent, &exchange["reply"], pdus);
        } else {
            replies(out, indent, &exchange["send"], pdus);
        }
    }
}

fn replies(out: &mut Vec<String>, indent: &str, lines: &Value, pdus: &HashMap<&str, String>) {
    for value in array(lines) {
        let text = pdus
            .get(string(value))
            .cloned()
            .unwrap_or_else(|| line(value));
        out.push(format!("{indent}< {text}"));
    }
}

fn string(value: &Value) -> &str {
    value.as_str().expect("expected transcript string")
}

fn array(value: &Value) -> &[Value] {
    value.as_array().expect("expected transcript array")
}

// Show exact argument boundaries and trailing prompt spaces without adding
// escapes to ordinary AT commands, such as AT+CSCS="IRA".
fn word(value: &Value) -> String {
    if string(value).contains(char::is_whitespace) {
        value.to_string()
    } else {
        line(value)
    }
}

fn line(value: &Value) -> String {
    let s = string(value);
    if s.is_empty()
        || s.starts_with("$PDU(")
        || s.starts_with('"')
        || s.ends_with(char::is_whitespace)
        || s.contains(char::is_control)
    {
        value.to_string()
    } else {
        s.to_owned()
    }
}
