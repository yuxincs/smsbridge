//! Interactive Linux USB modem selection. Never run the forwarding loop here.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, Write},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serialport::{Location, SerialPortType, UsbPortInfo};

use crate::{modem, registry::valid_value};

type Node = (u64, u64);

pub(super) struct Selection {
    pub path: String,
    node: Option<Node>,
    siblings: Vec<PathBuf>,
}

impl Selection {
    pub fn explicit(path: String) -> Self {
        Self {
            path,
            node: None,
            siblings: Vec::new(),
        }
    }

    pub fn is_sibling(&self, port: &Path) -> bool {
        self.siblings.iter().any(|p| p == port)
    }

    pub fn verify(&self) -> Result<()> {
        if let Some(node) = self.node {
            ensure!(
                identity(&self.path) == Some(node)
                    && identified_modems()?.iter().flatten().any(|port| {
                        port.node == node && port.by_id.as_ref() == Some(&self.path)
                    }),
                "selected modem changed or disconnected, run device add again"
            );
        }
        Ok(())
    }
}

fn identity(port: &str) -> Option<Node> {
    let info = fs::metadata(port).ok()?;
    info.file_type()
        .is_char_device()
        .then(|| (info.rdev(), info.ino()))
}

struct Interface {
    port: String,
    node: Node,
    by_id: Option<String>,
    usb: UsbPortInfo,
    label: String,
}

impl Interface {
    fn is_at(&self) -> bool {
        self.label
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|s| matches!(s, "at" | "atport"))
    }

    fn probe(&self) -> Option<(&str, Node)> {
        let path = self.by_id.as_deref()?;
        let other_role = [
            "diag", "nmea", "gnss", "gps", "debug", "trace", "ppp", "adb",
        ]
        .iter()
        .any(|role| self.label.contains(role));
        if other_role || identity(path) != Some(self.node) || !modem::probe(path).ok()? {
            return None;
        }
        (identity(path) == Some(self.node)).then_some((path, self.node))
    }
}

// Choose one deterministic alias per device node, even if udev created several.
fn by_id_paths() -> Result<HashMap<Node, String>> {
    let mut paths = HashMap::<Node, String>::new();
    let entries = match fs::read_dir("/dev/serial/by-id") {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(paths),
        Err(err) => return Err(err).context("reading /dev/serial/by-id, use --port"),
    };
    for entry in entries {
        let path = entry?.path();
        let Some(path) = path.to_str().filter(|p| valid_value(p)) else {
            continue;
        };
        if let Some(node) = identity(path) {
            paths
                .entry(node)
                .and_modify(|old| {
                    if path < old.as_str() {
                        path.clone_into(old);
                    }
                })
                .or_insert_with(|| path.to_owned());
        }
    }
    Ok(paths)
}

fn identified_modems() -> Result<Vec<Vec<Interface>>> {
    let mut aliases = by_id_paths()?;
    if aliases.is_empty() {
        return Ok(Vec::new());
    }
    fs::read_dir("/sys/class/tty").context("USB discovery requires sysfs, use --port")?;
    let mut groups = BTreeMap::<Location, Vec<Interface>>::new();
    for port in serialport::available_ports()? {
        let SerialPortType::UsbPort(usb) = port.port_type else {
            continue;
        };
        let Some(location) = usb.location.clone() else {
            continue;
        };
        let Some(tty) = port.port_name.strip_prefix("/dev/") else {
            continue;
        };
        if !tty.starts_with("ttyUSB") && !tty.starts_with("ttyACM") {
            continue;
        }
        let Some(node) = identity(&port.port_name) else {
            continue;
        };
        // USB serial places a port directory between the TTY and interface.
        // CDC ACM links directly to the interface.
        let device = Path::new("/sys/class/tty").join(tty).join("device");
        let label = fs::read_to_string(device.join("interface"))
            .or_else(|_| fs::read_to_string(device.join("../interface")))
            .unwrap_or_default()
            .to_ascii_lowercase();
        groups.entry(location).or_default().push(Interface {
            port: port.port_name,
            node,
            // Keep unaliased siblings for interface numbering and conflict checks.
            by_id: aliases.remove(&node),
            usb,
            label,
        });
    }
    // A shared serial may leave just one by-id link, whose target can change
    // when the devices reconnect. Count all modems before filtering any out.
    let mut counts = HashMap::new();
    for ports in groups.values() {
        if let Some(id) = &ports[0].usb.serial_number {
            *counts.entry(id.clone()).or_insert(0) += 1;
        }
    }
    Ok(groups
        .into_values()
        .filter(|ports| {
            ports[0]
                .usb
                .serial_number
                .as_ref()
                .is_some_and(|id| !id.is_empty() && counts.get(id) == Some(&1))
        })
        .collect())
}

fn at_port(ports: &mut [Interface]) -> Option<(&str, Node)> {
    ports.sort_by_key(|p| p.usb.interface);
    // Prefer descriptors over numbering. Never send AT commands to unrelated
    // USB serial adapters, diagnostic ports or positioning interfaces.
    if ports.iter().any(Interface::is_at) {
        return ports
            .iter()
            .filter(|p| p.is_at())
            .find_map(Interface::probe);
    }
    let info = &ports.first()?.usb;
    // Typical layouts without interface labels. The A76xx AT channel is
    // the second serial function, independent of Linux's ttyUSB numbering.
    let index = match (info.vid, info.pid) {
        (0x1e0e, 0x9011) => 1,
        (0x1e0e, 0x9001) | (0x2c7c, 0x0125) => 2,
        _ => return None,
    };
    let candidate = ports.get(if ports.len() == 1 { 0 } else { index })?;
    candidate.probe()
}

pub(super) fn choose(used: &HashSet<PathBuf>) -> Result<Option<Selection>> {
    eprintln!("Checking USB modems…");
    let mut choices = Vec::new();
    for mut ports in identified_modems()? {
        let siblings: Vec<_> = ports
            .iter()
            .filter_map(|p| fs::canonicalize(&p.port).ok())
            .collect();
        if siblings.iter().any(|p| used.contains(p)) {
            continue;
        }
        if let Some((path, node)) = at_port(&mut ports) {
            choices.push(Selection {
                path: path.to_owned(),
                node: Some(node),
                siblings,
            });
        }
    }
    choices.sort_by(|a, b| a.path.cmp(&b.path));
    for (i, choice) in choices.iter().enumerate() {
        eprintln!("  {}. {}", i + 1, choice.path);
    }
    ensure!(
        !choices.is_empty(),
        "no eligible USB modems with a unique /dev/serial/by-id/ path, check the SIM or supply --port"
    );
    loop {
        eprint!(
            "Choose a modem [1-{}] or press Enter to cancel > ",
            choices.len()
        );
        io::stderr().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        let input = input.trim();
        if input.is_empty() || input.eq_ignore_ascii_case("q") {
            return Ok(None);
        }
        if let Ok(index) = input.parse::<usize>()
            && (1..=choices.len()).contains(&index)
        {
            return Ok(Some(choices.swap_remove(index - 1)));
        }
        eprintln!("Choose one of the listed numbers.");
    }
}
