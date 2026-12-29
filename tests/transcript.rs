//! Write one numbered step directly from observed CLI, serial and HTTP traffic.
use std::collections::HashMap;

use serde_json::Value;

pub struct Step<'a> {
    pub title: String,
    pub lines: Vec<String>,
    pdus: &'a HashMap<&'a str, String>,
}

impl<'a> Step<'a> {
    pub fn new(pdus: &'a HashMap<&'a str, String>) -> Self {
        Self {
            title: String::new(),
            lines: Vec::new(),
            pdus,
        }
    }

    pub fn device(&mut self, action: &str, name: &str) -> &mut Self {
        self.title = format!("{action} [{name}]");
        self
    }

    pub fn command(&mut self, command: &str) {
        self.lines.push(format!("> {}", line(command)));
    }

    pub fn reply(&mut self, lines: &[String]) {
        for text in lines {
            let value = self
                .pdus
                .get(text.as_str())
                .cloned()
                .unwrap_or_else(|| line(text));
            self.lines.push(format!("< {value}"));
        }
    }

    pub fn webhook(&mut self, path: &str, key: Option<&str>, payload: &Value) {
        self.title.push_str(&format!("  POST {}", word(path)));
        if let Some(key) = key {
            self.lines.push(format!("Idempotency-Key: {}", line(key)));
        }
        self.lines
            .extend(format!("{payload:#}").lines().map(str::to_owned));
    }

    pub fn cli(&mut self, args: &[String]) {
        self.title.push_str("  smsbridge");
        for arg in args {
            self.title.push(' ');
            self.title.push_str(&word(arg));
        }
    }

    pub fn finish(self, number: usize) -> String {
        let mut text = format!("{number:02}. {}", self.title);
        for line in self.lines {
            text.push_str("\n    ");
            text.push_str(&line);
        }
        text
    }

    // Buffer only the lines whose display order or indentation depends on
    // the enclosing operation, such as verification pairs and USB probes.
    pub fn block(&self) -> Self {
        Self::new(self.pdus)
    }

    pub fn nested(&mut self, heading: String, block: Self) {
        self.lines.push(heading);
        self.lines
            .extend(block.lines.into_iter().map(|line| format!("  {line}")));
    }
}

// Number by input order so swapped replies still produce a snapshot diff.
// Look up the exact spelling, even when two lines encode the same bytes.
pub fn pdu_labels(lines: Vec<&str>) -> HashMap<&str, String> {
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

// Preserve argument boundaries, empty lines and trailing prompt spaces.
pub fn word(s: &str) -> String {
    if s.contains(char::is_whitespace) {
        quoted(s)
    } else {
        line(s)
    }
}

pub fn quoted(s: &str) -> String {
    serde_json::to_string(s).expect("strings are JSON serializable")
}

pub fn line(s: &str) -> String {
    if s.is_empty()
        || s.starts_with("$PDU(")
        || s.starts_with('"')
        || s.ends_with(char::is_whitespace)
        || s.contains(char::is_control)
    {
        quoted(s)
    } else {
        s.to_owned()
    }
}
