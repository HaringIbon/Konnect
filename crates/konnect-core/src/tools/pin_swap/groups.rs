//! Swap groups from the intent, resolved against the board (Pass 29): which
//! pads are in play, which nets may move, what is refused and why, and the
//! complete alternative configurations of `peripheral` and `esd_channels`
//! groups.

use super::st_pin_data::PinData;
use super::{is_free, PadKey};
use crate::tools::design_intent::{DesignIntent, SwapGroup};
use crate::tools::routability::BoardModel;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// At most this many alternative configurations per peripheral or ESD group.
const MAX_CONFIGS: usize = 256;

/// One complete alternative for the pads of a group: pad number → the net
/// it carries (`None`: free).
pub(crate) type Config = BTreeMap<String, Option<String>>;

#[derive(Debug, Clone)]
pub(crate) struct Domain {
    pub group: SwapGroup,
    /// Pads in play, with the net each carries now (`None`: free).
    pub current: Config,
    /// Nets that may move inside the group.
    pub movable: BTreeSet<String>,
    /// Pads or nets left out, each `{pad, net, reason}`.
    pub refused: Vec<Value>,
    /// `peripheral` / `esd_channels`: every allowed configuration of
    /// `current`'s pads (the current one included).
    pub configs: Vec<Config>,
    /// `peripheral`: the ST pins and the signal each net needs.
    pub st: Option<PinData>,
    /// Net → signal (`peripheral`).
    pub signals: BTreeMap<String, String>,
    /// Groups that could not be resolved at all say why here.
    pub error: Option<String>,
}

impl Domain {
    pub(crate) fn key(&self, pad: &str) -> PadKey {
        (self.group.part.clone(), pad.to_string())
    }

    pub(crate) fn json_summary(&self) -> Value {
        json!({
            "id": self.group.id,
            "kind": self.group.kind,
            "part": self.group.part,
            "pads_in_play": self.current.len(),
            "free_pads": self.current.values().filter(|n| n.is_none()).count(),
            "movable_nets": self.movable,
            "alternatives": if self.configs.is_empty() { Value::Null } else { json!(self.configs.len()) },
            "error": self.error,
        })
    }
}

/// Why a net never moves (Pass 29 spec: plane, power, crystal, USB, debug,
/// boot pins), or `None`. `in_esd_channel`: a whole ESD channel may carry a
/// USB or reset net (the MCU and connector pins do not move), but never a
/// plane or supply.
pub(crate) fn protected_net(net: &str, intent: &DesignIntent, model: &BoardModel, in_esd_channel: bool) -> Option<String> {
    if model.plane.nets.is_plane(net) {
        return Some("a plane net (plane_status)".into());
    }
    if let Some(role) = intent.nets.get(net).map(|n| n.role.as_str()) {
        if role == "plane" || role == "power" {
            return Some(format!("intent role '{role}'"));
        }
        if !in_esd_channel && (role == "diff_pair" || role == "clock") {
            return Some(format!("intent role '{role}'"));
        }
    }
    if crate::tools::pcb_routing::supply_like(net) {
        return Some("a supply or ground net".into());
    }
    if in_esd_channel {
        return None;
    }
    let upper = net.to_ascii_uppercase();
    let tokens: Vec<&str> = upper.split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| !t.is_empty()).collect();
    let has = |words: &[&str]| tokens.iter().any(|t| words.contains(t));
    if upper.contains("USB") || has(&["DP", "DM", "VBUS", "CC1", "CC2"]) {
        return Some("a USB net".into());
    }
    if has(&["SWDIO", "SWCLK", "SWO", "SWD", "SWDCLK", "JTAG", "TMS", "TCK", "TDI", "TDO", "TRST"]) {
        return Some("a debug (SWD/JTAG) net".into());
    }
    if tokens.iter().any(|t| t.starts_with("BOOT")) {
        return Some("a boot-mode net".into());
    }
    if has(&["NRST", "RESET", "NRESET", "RESETN"]) {
        return Some("a reset net".into());
    }
    if tokens.iter().any(|t| t.starts_with("XTAL") || t.starts_with("OSC") || *t == "XIN" || *t == "XOUT" || *t == "HSE" || *t == "LSE") {
        return Some("a crystal or oscillator net".into());
    }
    None
}

/// The current net of `part`.`pad` on the board, `None` when free.
fn pad_net(model: &BoardModel, part: &str, pad: &str) -> Option<Option<String>> {
    model
        .pads
        .iter()
        .find(|p| p.reference == part && p.number == pad)
        .map(|p| p.net.clone().filter(|n| !is_free(Some(n))))
}

fn read_pin_data(group: &SwapGroup, project_dir: &Path) -> Result<PinData, String> {
    let files = group.pin_data.as_ref().ok_or("pin_data is required")?;
    let path = |f: &str| {
        let p = Path::new(f);
        if p.is_absolute() { p.to_path_buf() } else { project_dir.join(p) }
    };
    let mcu = std::fs::read_to_string(path(&files.mcu)).map_err(|e| format!("pin_data.mcu {}: {e}", path(&files.mcu).display()))?;
    let gpio = match &files.gpio {
        Some(g) => Some(std::fs::read_to_string(path(g)).map_err(|e| format!("pin_data.gpio {}: {e}", path(g).display()))?),
        None => None,
    };
    PinData::parse(&mcu, gpio.as_deref())
}

/// Resolve every group of the intent against the board.
pub(crate) fn resolve(intent: &DesignIntent, model: &BoardModel, project_dir: &Path) -> Vec<Domain> {
    intent.swap_groups.iter().map(|g| resolve_one(g, intent, model, project_dir)).collect()
}

fn empty(group: &SwapGroup) -> Domain {
    Domain {
        group: group.clone(),
        current: BTreeMap::new(),
        movable: BTreeSet::new(),
        refused: Vec::new(),
        configs: Vec::new(),
        st: None,
        signals: BTreeMap::new(),
        error: None,
    }
}

pub(crate) fn resolve_one(group: &SwapGroup, intent: &DesignIntent, model: &BoardModel, project_dir: &Path) -> Domain {
    let mut d = empty(group);
    if let Err(e) = group.validate() {
        d.error = Some(e);
        return d;
    }
    if !model.pads.iter().any(|p| p.reference == group.part) {
        d.error = Some(format!("the board has no part {}", group.part));
        return d;
    }
    match group.kind.as_str() {
        "gpio" | "connector" => resolve_pads(&mut d, intent, model, project_dir),
        "peripheral" => resolve_peripheral(&mut d, intent, model, project_dir),
        _ => resolve_esd(&mut d, intent, model),
    }
    d
}

fn resolve_pads(d: &mut Domain, intent: &DesignIntent, model: &BoardModel, project_dir: &Path) {
    let part = d.group.part.clone();
    // Optional ST data on a gpio group keeps debug/oscillator pins out.
    if d.group.pin_data.is_some() {
        match read_pin_data(&d.group, project_dir) {
            Ok(st) => d.st = Some(st),
            Err(e) => {
                d.error = Some(e);
                return;
            }
        }
    }
    let mut count: BTreeMap<String, usize> = BTreeMap::new();
    let mut nets: BTreeMap<String, Option<String>> = BTreeMap::new();
    for pad in d.group.pads.clone() {
        match pad_net(model, &part, &pad) {
            None => d.refused.push(json!({"pad": format!("{part}.{pad}"), "reason": "no such pad on the board"})),
            Some(net) => {
                if let Some(n) = &net {
                    *count.entry(n.clone()).or_default() += 1;
                }
                nets.insert(pad, net);
            }
        }
    }
    for (pad, net) in nets {
        let name = format!("{part}.{pad}");
        if let Some(reason) = d.st.as_ref().and_then(|st| st.by_position(&pad)).and_then(|p| p.protected_reason()) {
            d.refused.push(json!({"pad": name, "net": net, "reason": reason}));
            continue;
        }
        match net {
            None => {
                d.current.insert(pad, None);
            }
            Some(n) => {
                if let Some(reason) = protected_net(&n, intent, model, false) {
                    d.refused.push(json!({"pad": name, "net": n, "reason": format!("{reason}: never moved")}));
                } else if count[&n] > 1 {
                    d.refused.push(json!({"pad": name, "net": n, "reason": "the net is on several pads of the group (they are one node)"}));
                } else {
                    d.movable.insert(n.clone());
                    d.current.insert(pad, Some(n));
                }
            }
        }
    }
    if d.movable.is_empty() {
        d.error = Some("no movable net on the group's pads".into());
    } else if d.current.len() < 2 {
        d.error = Some("fewer than two pads left in play".into());
    }
}

fn resolve_peripheral(d: &mut Domain, intent: &DesignIntent, model: &BoardModel, project_dir: &Path) {
    let part = d.group.part.clone();
    let st = match read_pin_data(&d.group, project_dir) {
        Ok(st) => st,
        Err(e) => {
            d.error = Some(e);
            return;
        }
    };
    // Each net's current pad on the part, and its (instance, function).
    let mut need: Vec<(String, String, String)> = Vec::new();
    let mut instances: BTreeSet<String> = BTreeSet::new();
    for (net, signal) in &d.group.signals {
        let pads: Vec<&String> = model.pads.iter().filter(|p| p.reference == part && p.net.as_deref() == Some(net.as_str())).map(|p| &p.number).collect();
        if pads.len() != 1 {
            d.error = Some(format!("net {net} is on {} pads of {part}; a peripheral group needs exactly one", pads.len()));
            return;
        }
        if let Some(reason) = protected_net(net, intent, model, false) {
            d.error = Some(format!("net {net} is {reason}: never moved"));
            return;
        }
        let (instance, function) = signal.split_once('_').unwrap_or((signal, ""));
        instances.insert(instance.to_string());
        d.current.insert(pads[0].clone(), Some(net.clone()));
        d.movable.insert(net.clone());
        d.signals.insert(net.clone(), signal.clone());
        need.push((net.clone(), function.to_string(), pads[0].clone()));
    }
    if instances.len() > 1 {
        d.error = Some(format!("the signals name several instances ({}); a peripheral group moves one instance", instances.into_iter().collect::<Vec<_>>().join(", ")));
        return;
    }
    let allowed: Vec<String> = if d.group.instances.is_empty() { instances.into_iter().collect() } else { d.group.instances.clone() };
    let own: BTreeSet<&String> = d.movable.iter().collect();
    // Candidate pads per net and instance.
    let mut configs: Vec<Config> = Vec::new();
    for instance in &allowed {
        let mut options: Vec<Vec<String>> = Vec::new();
        for (net, function, _) in &need {
            let signal = format!("{instance}_{function}");
            let pads: Vec<String> = st
                .pins
                .iter()
                .filter(|p| p.has_signal(&signal) && p.protected_reason().is_none())
                .map(|p| p.position.clone())
                .filter(|pad| d.group.pads.is_empty() || d.group.pads.contains(pad))
                .filter(|pad| match pad_net(model, &part, pad) {
                    Some(None) => true,
                    Some(Some(n)) => own.contains(&n),
                    None => false,
                })
                .collect();
            if pads.is_empty() {
                d.refused.push(json!({"net": net, "instance": instance, "reason": format!("no free pad of {part} carries {signal}")}));
            }
            options.push(pads);
        }
        if options.iter().any(Vec::is_empty) {
            continue;
        }
        // Cartesian product with distinct pads.
        let mut partial: Vec<Vec<String>> = vec![Vec::new()];
        for opts in &options {
            let mut next = Vec::new();
            for p in &partial {
                for o in opts {
                    if !p.contains(o) && next.len() < MAX_CONFIGS {
                        let mut q = p.clone();
                        q.push(o.clone());
                        next.push(q);
                    }
                }
            }
            partial = next;
        }
        for choice in partial {
            let mut c: Config = BTreeMap::new();
            for pad in d.current.keys() {
                c.insert(pad.clone(), None);
            }
            for ((net, _, _), pad) in need.iter().zip(&choice) {
                c.insert(pad.clone(), Some(net.clone()));
            }
            if configs.len() < MAX_CONFIGS {
                configs.push(c);
            }
        }
    }
    // Every config names the same pads (missing ones are free).
    let all: BTreeSet<String> = configs.iter().flat_map(|c| c.keys().cloned()).collect();
    for pad in &all {
        d.current.entry(pad.clone()).or_insert(None);
    }
    for c in &mut configs {
        for pad in &all {
            c.entry(pad.clone()).or_insert(None);
        }
    }
    d.configs = configs;
    d.st = Some(st);
    if d.configs.len() < 2 {
        d.error = Some("ST's pin data offers no other pad for these signals on the allowed instances".into());
    }
}

fn resolve_esd(d: &mut Domain, intent: &DesignIntent, model: &BoardModel) {
    let part = d.group.part.clone();
    let channels = d.group.channels.clone();
    let mut nets: Vec<Vec<Option<String>>> = Vec::new();
    for ch in &channels {
        let mut row = Vec::new();
        for pad in ch {
            match pad_net(model, &part, pad) {
                None => {
                    d.error = Some(format!("{part} has no pad {pad}"));
                    return;
                }
                Some(net) => {
                    if let Some(n) = &net {
                        if let Some(reason) = protected_net(n, intent, model, true) {
                            d.error = Some(format!("{part}.{pad} carries {n}, {reason}: an ESD channel pad never carries a plane or supply"));
                            return;
                        }
                        d.movable.insert(n.clone());
                    }
                    d.current.insert(pad.clone(), net.clone());
                    row.push(net);
                }
            }
        }
        nets.push(row);
    }
    // Permutations of channels, each optionally reversed.
    let k = channels.len();
    let mut perms: Vec<Vec<usize>> = vec![Vec::new()];
    for _ in 0..k {
        let mut next = Vec::new();
        for p in &perms {
            for i in 0..k {
                if !p.contains(&i) {
                    let mut q = p.clone();
                    q.push(i);
                    next.push(q);
                }
            }
        }
        perms = next;
    }
    let flips: usize = if d.group.reversible { 1 << k } else { 1 };
    for perm in perms {
        for mask in 0..flips {
            let mut c: Config = BTreeMap::new();
            for (slot, &source) in perm.iter().enumerate() {
                let mut row = nets[source].clone();
                if mask & (1 << slot) != 0 {
                    row.reverse();
                }
                for (pad, net) in channels[slot].iter().zip(row) {
                    c.insert(pad.clone(), net);
                }
            }
            if d.configs.len() < MAX_CONFIGS && !d.configs.contains(&c) {
                d.configs.push(c);
            }
        }
    }
}
