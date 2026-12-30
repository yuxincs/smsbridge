//! Decode and edit YAML in memory. No environment or filesystem access here.
use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use yaml_edit::{Mapping, ScalarValue, YamlFile};
use yaml_serde::Value;

use super::Settings;
use crate::config::{Config, Credentials, Registry, check_name, check_port, valid_value};

// A service validates only its own section. An invalid sibling must not
// prevent an otherwise healthy modem from starting.
pub(super) fn service(source: &str, name: Option<&str>) -> Result<Config> {
    let doc = parse_document(source)?;
    match name {
        Some(name) => {
            check_name(name)?;
            let item = doc
                .get("devices")
                .and_then(|d| d.get(name))
                .context("device is not registered")?;
            section(item, true)
        }
        None => section(
            doc.get("standalone")
                .context("missing standalone mapping")?,
            false,
        ),
    }
}

/// Administration validates every section. Retain the source for lossless
/// edits and keep the read-only registry independent of the document.
pub struct ConfigFile {
    registry: Registry,
    source: String,
    document: yaml_serde::Mapping,
}

impl ConfigFile {
    pub(super) fn parse(source: String) -> Result<Self> {
        let document = parse_document(&source)?;
        let standalone = document
            .get("standalone")
            .map(|s| section(s, false))
            .transpose()?;
        let mut devices = BTreeMap::new();
        if let Some(entries) = document.get("devices") {
            let mut ports = HashSet::new();
            let mut receivers = HashSet::new();
            for (key, item) in entries.as_mapping().context("expected a devices mapping")? {
                let name = key.as_str().context("device names must be strings")?;
                check_name(name)?;
                let config = section(item, true)?;
                ensure!(ports.insert(config.port.clone()), "duplicate serial port");
                ensure!(
                    receivers.insert(config.receiver.clone()),
                    "duplicate receiver"
                );
                devices.insert(name.to_owned(), config);
            }
        }
        Ok(Self {
            registry: Registry {
                devices,
                standalone,
            },
            source,
            document,
        })
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn add(self, name: &str, port: &str, credentials: &Credentials) -> Result<String> {
        let fields = [
            ("port", port),
            ("receiver", credentials.receiver.as_str()),
            ("webhook_url", credentials.webhook_url.as_str()),
        ];
        self.edit_device(name, Some(&fields))
    }

    pub fn remove(self, name: &str) -> Result<String> {
        ensure!(
            self.registry.devices.contains_key(name),
            "device is not registered"
        );
        self.edit_device(name, None)
    }

    // Apply the same edit to the original YAML and its parsed value. Re-reading
    // the result before saving catches unintended changes to any other setting.
    fn edit_device(self, name: &str, fields: Option<&[(&str, &str)]>) -> Result<String> {
        let file: YamlFile = self
            .source
            .parse()
            .map_err(|_| anyhow!("cannot edit smsbridge.yaml"))?;
        let document = file.ensure_document();
        let mut expected = self.document;
        let devices = expected
            .entry("devices".into())
            .or_insert_with(|| Value::Mapping(Default::default()))
            .as_mapping_mut()
            .context("expected a devices mapping")?;

        // Use a block mapping for the first device, even if the file starts
        // with only comments or the template's empty devices: {} mapping.
        if devices.is_empty() {
            document.set("devices", Mapping::new_pending_block());
        }
        let editable = document
            .get_mapping("devices")
            .context("cannot edit devices")?;
        if let Some(fields) = fields {
            let entry = Mapping::new();
            let mut values = yaml_serde::Mapping::new();
            for &(key, value) in fields {
                entry.set(key, ScalarValue::double_quoted(value));
                values.insert(key.into(), value.into());
            }
            editable.set(name, entry);
            devices.insert(name.into(), Value::Mapping(values));
        } else {
            editable.remove(name).context("cannot remove device")?;
            devices.remove(name);
        }

        let edited = file.to_string();
        ensure!(
            parse_document(&edited)? == expected,
            "could not safely update smsbridge.yaml"
        );
        Ok(edited)
    }
}

fn parse_document(text: &str) -> Result<yaml_serde::Mapping> {
    // Parser diagnostics can include credentials. Report only the line number.
    let doc: yaml_serde::Mapping = yaml_serde::from_str(text).map_err(|err| {
        let line = err.location().map_or(1, |loc| loc.line());
        anyhow!("invalid smsbridge.yaml near line {line}")
    })?;
    ensure!(
        doc.keys()
            .all(|key| matches!(key.as_str(), Some("devices" | "standalone"))),
        "expected only devices or standalone in smsbridge.yaml"
    );
    Ok(doc)
}

fn section(item: &Value, named: bool) -> Result<Config> {
    let fields = item.as_mapping().context("expected a modem mapping")?;
    ensure!(
        fields.contains_key("port"),
        "missing port in smsbridge.yaml"
    );
    let settings = Settings::deserialize(item)
        .map_err(|_| anyhow!("invalid modem settings in smsbridge.yaml"))?;
    if named {
        ensure!(settings.receiver.is_some(), "named devices need a receiver");
    }
    if let Some(receiver) = &settings.receiver {
        ensure!(valid_value(receiver), "invalid receiver");
    }
    ensure!(valid_value(&settings.webhook_url), "invalid webhook URL");
    let config = settings.validate()?;
    check_port(&config.port)?;
    Ok(config)
}
