//! Swap groups from the intent, resolved against the board (Pass 29): which
//! pads are in play, which nets may move where, what is refused and why,
//! which electrical limits were checked, and the complete alternative
//! configurations of `peripheral` and `esd_channels` groups.

use super::st_pin_data::PinData;
use super::{is_free, PadKey};
use crate::tools::design_intent::{DesignIntent, SwapGroup};
use crate::tools::routability::BoardModel;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// At most this many alternative configurations per peripheral or ESD group.
const MAX_CONFIGS: usize = 256;

/// Review E-H1: at most this many (channel order, flip) pairs are visited
/// while resolving one `esd_channels` group, whatever its size.
const MAX_ESD_VISITS: usize = 200_000;

/// The next lexicographic permutation in place; false (and unchanged) at
/// the last one.
fn next_permutation(p: &mut [usize]) -> bool {
    let Some(i) = p.windows(2).rposition(|w| w[0] < w[1]) else { return false };
    let j = p.iter().rposition(|&x| x > p[i]).expect("p[i + 1] > p[i]");
    p.swap(i, j);
    p[i + 1..].reverse();
    true
}

/// The nRF52840 pins Nordic recommends for "Standard drive, low frequency I/O
/// only" (`nordic-nrf52840-ops-v0-5`, §4.1 Table 2, QIAA pin assignments):
/// no UART, SPI or other fast signal on them.
pub(crate) const NRF52840_LOW_FREQUENCY: &[&str] = &[
    "P0.02", "P0.03", "P0.09", "P0.10", "P0.28", "P0.29", "P0.30", "P0.31", "P1.01", "P1.02", "P1.03", "P1.04", "P1.05", "P1.06", "P1.07", "P1.10", "P1.11", "P1.12", "P1.13", "P1.14", "P1.15",
];

/// A signal level at which a non-FT pin is safe (V).
const LOW_VOLTAGE_MAX: f64 = 3.6;

/// One complete alternative for the pads of a group: pad number → the net
/// it carries (`None`: free).
pub(crate) type Config = BTreeMap<String, Option<String>>;

/// What group resolution needs beside the intent and the board.
pub(crate) struct ResolveInput<'a> {
    pub project_dir: &'a Path,
    /// Pin names per pad (schematic, board `unconnected-(…)` names).
    pub names: &'a BTreeMap<PadKey, String>,
    /// Pads that have a schematic pin, when the schematic was read: a pad
    /// without one (a mounting or non-plated hole) is never a target.
    pub sch_pins: Option<&'a BTreeSet<PadKey>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Domain {
    pub group: SwapGroup,
    /// Pads in play, with the net each carries now (`None`: free).
    pub current: Config,
    /// Nets that may move inside the group.
    pub movable: BTreeSet<String>,
    /// Per net, the pads it may sit on when not all of `current` (electrical
    /// limits: 5 V tolerance, low-frequency-only pins). Its current pad is
    /// always allowed.
    pub allowed: BTreeMap<String, BTreeSet<String>>,
    /// Pads or nets left out, each `{pad, net, reason}`.
    pub refused: Vec<Value>,
    /// `peripheral` / `esd_channels`: every allowed configuration of
    /// `current`'s pads (the current one included).
    pub configs: Vec<Config>,
    /// `peripheral`: the ST pins and the signal each net needs.
    pub st: Option<PinData>,
    /// Net → signal (`peripheral`).
    pub signals: BTreeMap<String, String>,
    /// Which electrical limits were checked, and which were not.
    pub limits: Value,
    /// `esd_channels`: channel index pairs that carry the two halves of a
    /// differential pair (they flip and move together).
    pub linked_channels: Vec<(usize, usize)>,
    /// Groups that could not be resolved at all say why here.
    pub error: Option<String>,
}

impl Domain {
    pub(crate) fn key(&self, pad: &str) -> PadKey {
        (self.group.part.clone(), pad.to_string())
    }

    /// Whether `net` may sit on `pad` (its electrical limits).
    pub(crate) fn admits(&self, net: &str, pad: &str) -> bool {
        self.allowed.get(net).is_none_or(|pads| pads.contains(pad))
    }

    /// Whether a whole configuration respects the limits.
    pub(crate) fn admits_config(&self, config: &Config) -> bool {
        config.iter().all(|(pad, net)| net.as_ref().is_none_or(|n| self.admits(n, pad)))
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
            "limits": self.limits,
            "error": self.error,
        })
    }
}

/// Why a net never moves (Pass 29 spec: plane, power, crystal, USB, debug,
/// boot and reset), or `None`. `in_esd_channel`: a whole ESD channel may
/// carry a USB, pair or reset net (the MCU and connector pins do not move),
/// but never a plane or supply.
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
    // Re-review R-M2: ST's own pin-function names too (`PA15(JTDI)`,
    // `PB3(JTDO/TRACESWO)`, `PB4(NJTRST)`, `DEBUG_TRACECLK`, `TRACED0-3`;
    // `st-open-pin-data-stm32h563vgtx`).
    if has(&["SWDIO", "SWCLK", "SWO", "SWD", "SWDCLK", "JTAG", "TMS", "TCK", "TDI", "TDO", "TRST", "JTDI", "JTDO", "JTMS", "JTCK", "NJTRST", "JTRST"])
        || tokens.iter().any(|t| t.starts_with("TRACE"))
    {
        return Some("a debug (SWD/JTAG/trace) net".into());
    }
    if tokens.iter().any(|t| t.starts_with("BOOT")) {
        return Some("a boot-mode net".into());
    }
    // Review Low 6: RST, NRST, RESET, … are reset nets wherever they sit.
    if has(&["NRST", "RST", "NRESET", "RESET", "RESETN", "RSTN", "NRSTN"]) {
        return Some("a reset net".into());
    }
    if tokens.iter().any(|t| t.starts_with("XTAL") || t.starts_with("OSC") || *t == "XIN" || *t == "XOUT" || *t == "HSE" || *t == "LSE") {
        return Some("a crystal or oscillator net".into());
    }
    None
}

/// The ST debug signal on `pin` (SYS_*/DEBUG_* JTAG, SWD, trace) whose
/// function name the net's name contains, e.g. `/SWO` on `DEBUG_JTDO-SWO`.
fn debug_use(net: &str, pin: &super::st_pin_data::StPin) -> Option<String> {
    let upper = net.to_ascii_uppercase();
    let net_tokens: Vec<&str> = upper.split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| t.len() >= 3).collect();
    pin.signals.iter().find(|s| {
        (s.starts_with("SYS_") || s.starts_with("DEBUG_")) && {
            let words: Vec<&str> = s.split(|c: char| !c.is_ascii_alphanumeric()).skip(1).filter(|w| w.len() >= 3).collect();
            words.iter().any(|w| net_tokens.iter().any(|t| t.contains(w) || w.contains(t)))
                && ["JT", "SW", "TRACE", "TRGIO"].iter().any(|k| s.contains(k))
        }
    }).cloned()
}

/// The current net of `part`.`pad` on the board, `None` when free.
fn pad_net(model: &BoardModel, part: &str, pad: &str) -> Option<Option<String>> {
    model
        .pads
        .iter()
        .find(|p| p.reference == part && p.number == pad)
        .map(|p| p.net.clone().filter(|n| !is_free(Some(n))))
}

fn project_path(project_dir: &Path, f: &str) -> PathBuf {
    let p = Path::new(f);
    if p.is_absolute() { p.to_path_buf() } else { project_dir.join(p) }
}

fn read_pin_data(group: &SwapGroup, project_dir: &Path) -> Result<PinData, String> {
    let files = group.pin_data.as_ref().ok_or("pin_data is required")?;
    let path = |f: &str| project_path(project_dir, f);
    let mcu = std::fs::read_to_string(path(&files.mcu)).map_err(|e| format!("pin_data.mcu {}: {e}", path(&files.mcu).display()))?;
    let gpio = match &files.gpio {
        Some(g) => Some(std::fs::read_to_string(path(g)).map_err(|e| format!("pin_data.gpio {}: {e}", path(g).display()))?),
        None => None,
    };
    let data = PinData::parse(&mcu, gpio.as_deref())?;
    match &files.datasheet {
        Some(d) => {
            let text = std::fs::read_to_string(path(d)).map_err(|e| format!("pin_data.datasheet {}: {e}", path(d).display()))?;
            data.with_datasheet(&text).map_err(|e| format!("pin_data.datasheet: {e}"))
        }
        None => Ok(data),
    }
}

/// Resolve every group of the intent against the board.
pub(crate) fn resolve(intent: &DesignIntent, model: &BoardModel, input: &ResolveInput) -> Vec<Domain> {
    intent.swap_groups.iter().map(|g| resolve_one(g, intent, model, input)).collect()
}

fn empty(group: &SwapGroup) -> Domain {
    Domain {
        group: group.clone(),
        current: BTreeMap::new(),
        movable: BTreeSet::new(),
        allowed: BTreeMap::new(),
        refused: Vec::new(),
        configs: Vec::new(),
        st: None,
        signals: BTreeMap::new(),
        limits: Value::Null,
        linked_channels: Vec::new(),
        error: None,
    }
}

pub(crate) fn resolve_one(group: &SwapGroup, intent: &DesignIntent, model: &BoardModel, input: &ResolveInput) -> Domain {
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
        "gpio" | "connector" => resolve_pads(&mut d, intent, model, input),
        "peripheral" => resolve_peripheral(&mut d, intent, model, input),
        _ => resolve_esd(&mut d, intent, model),
    }
    d.limits = limits(&d);
    d
}

/// Which electrical limits this group checks (review M4: say what is not).
fn limits(d: &Domain) -> Value {
    let mcu = matches!(d.group.kind.as_str(), "gpio" | "peripheral");
    let io = match (mcu, d.st.as_ref().is_some_and(|st| st.pins.iter().any(|p| p.io_structure.is_some()))) {
        (false, _) => "n/a".to_string(),
        (true, true) => format!(
            "checked: a net on a 5 V-tolerant (FT) pin moves only to FT pins{} (pin_data.datasheet)",
            if d.group.signal_level_v.is_some_and(|v| v <= LOW_VOLTAGE_MAX) { "; waived: signal_level_v says the signal is at most 3.6 V" } else { " unless signal_level_v says the signal is at most 3.6 V" }
        ),
        (true, false) => "NOT checked: no pin_data.datasheet, so 5 V tolerance (FT/FTf against TTa/TC pins) is not known; check the part's pin table".into(),
    };
    let speed = match (mcu, d.group.device.as_deref()) {
        (false, _) => "n/a".to_string(),
        (true, Some("nRF52840")) => "checked: nRF52840 low-frequency-only pins (PS §4.1 Table 2) take only slow_nets".into(),
        (true, _) => "NOT checked: drive strength and speed class (e.g. low-frequency-only or 3 mA pins); list only pads every net of the group may use".into(),
    };
    let boot = if mcu {
        "NOT checked: boot-strap GPIOs (e.g. BOOT1 on PB2 in STM32F1/F2/F4, sampled at reset) are protected only by their net's name (BOOT*): ST's open pin data lists PB2 as plain GPIO (st-open-pin-data-stm32f401cbu); list such a pin only if its use allows it"
    } else {
        "n/a"
    };
    let mut out = json!({"io_structure": io, "pin_speed": speed, "boot_strap": boot});
    if d.group.kind == "esd_channels" {
        out["pairs"] = json!(if d.linked_channels.is_empty() {
            "no differential pair on these channels".to_string()
        } else {
            "both channels of a differential pair flip and move together; the pair's length and skew limits are not re-checked".to_string()
        });
    }
    out
}

/// Pads refused before anything else: not a pin (a hole), or waived.
fn not_a_target(d: &Domain, pad: &str, input: &ResolveInput) -> Option<String> {
    if pad.trim().is_empty() {
        return Some("a pad with no number (a non-plated hole) is not a pin".into());
    }
    if let Some(pins) = input.sch_pins {
        if !pins.contains(&d.key(pad)) {
            return Some("no schematic pin has this pad number (a mounting or non-plated hole)".into());
        }
    }
    None
}

fn waived(d: &Domain, pad: &str) -> bool {
    d.group.allow_pads.iter().any(|a| a.pad == pad)
}

fn resolve_pads(d: &mut Domain, intent: &DesignIntent, model: &BoardModel, input: &ResolveInput) {
    let part = d.group.part.clone();
    // Optional ST data on a gpio group keeps debug/oscillator pins out and
    // gives the I/O structure.
    if d.group.pin_data.is_some() {
        match read_pin_data(&d.group, input.project_dir) {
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
        if let Some(reason) = not_a_target(d, &pad, input) {
            d.refused.push(json!({"pad": format!("{part}.{pad}"), "reason": reason}));
            continue;
        }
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
        if !waived(d, &pad) {
            if let Some(reason) = d.st.as_ref().and_then(|st| st.by_position(&pad)).and_then(|p| p.protected_reason()) {
                d.refused.push(json!({"pad": name, "net": net, "reason": format!("{reason}; allow_pads waives it with a source")}));
                continue;
            }
        }
        // Re-review R-M2: a net on a pin that carries an ST debug function
        // whose name the net echoes (net /SWO on DEBUG_JTDO-SWO) stays put,
        // unless allow_pads waives the pad.
        if let (Some(n), Some(pin), false) = (&net, d.st.as_ref().and_then(|st| st.by_position(&pad)), waived(d, &pad)) {
            if let Some(signal) = debug_use(n, pin) {
                d.refused.push(json!({"pad": name, "net": n, "reason": format!("{n} sits on {} whose debug function {signal} (ST open pin data) its name echoes: never moved", pin.port_pin)}));
                continue;
            }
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
    apply_electrical_limits(d, input);
    if d.movable.is_empty() {
        d.error = Some("no movable net on the group's pads".into());
    } else if d.current.len() < 2 {
        d.error = Some("fewer than two pads left in play".into());
    }
}

/// Review M4: per net, the pads its electrical limits allow.
/// - 5 V tolerance: a net on an FT pin moves only to FT pins unless the
///   group's `signal_level_v` is at most 3.6 V (ST datasheet pin table).
/// - nRF52840: low-frequency-only pins take only `slow_nets`.
fn apply_electrical_limits(d: &mut Domain, input: &ResolveInput) {
    let pads: Vec<String> = d.current.keys().cloned().collect();
    let low_voltage = d.group.signal_level_v.is_some_and(|v| v <= LOW_VOLTAGE_MAX);
    let nets: Vec<(String, String)> = d.current.iter().filter_map(|(p, n)| n.clone().map(|n| (n, p.clone()))).collect();
    for (net, home) in nets {
        let mut ok: BTreeSet<String> = BTreeSet::new();
        let mut why: BTreeMap<String, String> = BTreeMap::new();
        for pad in &pads {
            if *pad == home {
                ok.insert(pad.clone());
                continue;
            }
            if let Some(st) = d.st.as_ref().filter(|st| st.pins.iter().any(|p| p.io_structure.is_some())) {
                // Re-review Low: a current pin whose structure the datasheet
                // text did not give is taken as 5 V tolerant (never skipped).
                let from = st.by_position(&home).and_then(|p| p.five_volt_tolerant()).or(Some(true));
                let to = st.by_position(pad).and_then(|p| p.five_volt_tolerant());
                if from == Some(true) && to != Some(true) && !low_voltage {
                    why.insert(pad.clone(), format!("{} is not 5 V tolerant ({}) and {net} sits on a 5 V-tolerant pin; set signal_level_v if the signal is 3.3 V", st.by_position(pad).map_or("?".to_string(), |p| p.port_pin.clone()), st.by_position(pad).and_then(|p| p.io_structure.clone()).unwrap_or_else(|| "structure not in the datasheet".into())));
                    continue;
                }
            }
            if d.group.device.as_deref() == Some("nRF52840") && !d.group.slow_nets.contains(&net) {
                match input.names.get(&d.key(pad)) {
                    Some(name) if NRF52840_LOW_FREQUENCY.contains(&name.as_str()) => {
                        why.insert(pad.clone(), format!("{name} is a low-frequency-only pin (nRF52840 PS §4.1) and {net} is not in slow_nets"));
                        continue;
                    }
                    None => {
                        why.insert(pad.clone(), "the pin name is unknown, so the nRF52840 pin rules cannot be checked".into());
                        continue;
                    }
                    _ => {}
                }
            }
            ok.insert(pad.clone());
        }
        if ok.len() < pads.len() {
            let shown: Vec<String> = why.iter().take(3).map(|(p, w)| format!("{}.{p}: {w}", d.group.part)).collect();
            d.refused.push(json!({"net": net, "pads_refused": why.len(), "reason": shown.join("; ")}));
            d.allowed.insert(net, ok);
        }
    }
}

fn resolve_peripheral(d: &mut Domain, intent: &DesignIntent, model: &BoardModel, input: &ResolveInput) {
    let part = d.group.part.clone();
    let st = match read_pin_data(&d.group, input.project_dir) {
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
        // Review Low 3: the net's pin must carry the signal declared for it.
        match st.by_position(pads[0]) {
            Some(pin) if pin.has_signal(signal) => {}
            Some(pin) => {
                d.error = Some(format!("{net} sits on {part}.{} ({}), which does not carry {signal} in ST's pin data; fix the schematic or the group", pads[0], pin.port_pin));
                return;
            }
            None => {
                d.error = Some(format!("ST's pin data has no pin at position {} for {net}", pads[0]));
                return;
            }
        }
        if !d.group.pads.contains(pads[0]) {
            d.error = Some(format!("{net} sits on {part}.{}, which the group's pads do not list", pads[0]));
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
    // Candidate pads per net and instance: listed, a pin, not protected
    // (unless waived), free or holding one of the group's nets.
    let mut configs: Vec<Config> = Vec::new();
    for instance in &allowed {
        let mut options: Vec<Vec<String>> = Vec::new();
        for (net, function, _) in &need {
            let signal = format!("{instance}_{function}");
            let pads: Vec<String> = st
                .pins
                .iter()
                .filter(|p| p.has_signal(&signal) && (p.protected_reason().is_none() || waived(d, &p.position)))
                .map(|p| p.position.clone())
                .filter(|pad| d.group.pads.contains(pad) && not_a_target(d, pad, input).is_none())
                .filter(|pad| match pad_net(model, &part, pad) {
                    Some(None) => true,
                    Some(Some(n)) => own.contains(&n),
                    None => false,
                })
                .collect();
            if pads.is_empty() {
                d.refused.push(json!({"net": net, "instance": instance, "reason": format!("no listed free pad of {part} carries {signal}")}));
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
    d.st = Some(st);
    apply_electrical_limits(d, input);
    let before = configs.len();
    configs.retain(|c| d.admits_config(c));
    if configs.len() < before {
        d.refused.push(json!({"configurations_refused": before - configs.len(), "reason": "they put a net on a pin its electrical limits exclude (see the per-net entries)"}));
    }
    d.configs = configs;
    if d.configs.len() < 2 {
        d.error = Some("ST's pin data offers no other listed pad for these signals on the allowed instances (within the electrical limits)".into());
    }
}

/// Channels that carry the two halves of a differential pair: the intent's
/// `pair`, else the name pairs (`_P`/`_N`, `+`/`-`, `_DP`/`_DM`).
fn linked_channels(nets: &[Vec<Option<String>>], intent: &DesignIntent, model: &BoardModel) -> Vec<(usize, usize)> {
    let name_pairs = crate::tools::route_verdict::name_pairs(&model.nets);
    let partners = |a: &str, b: &str| {
        intent.nets.get(a).and_then(|n| n.pair.as_deref()) == Some(b) || name_pairs.iter().any(|p| p.contains(a) && p.contains(b))
    };
    let mut out = Vec::new();
    for i in 0..nets.len() {
        for j in i + 1..nets.len() {
            let linked = nets[i].iter().flatten().any(|a| nets[j].iter().flatten().any(|b| partners(a, b)));
            if linked {
                out.push((i, j));
            }
        }
    }
    out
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
    d.linked_channels = linked_channels(&nets, intent, model);
    // Permutations of channels, each optionally reversed. D3 (user): both
    // channels of a differential pair flip and move together.
    //
    // Review E-H1: the orders are walked one at a time (lexicographic, the
    // order the old up-front list had, so the same alternatives come first,
    // the current assignment among them), never listed up front, and the
    // walk stops when MAX_CONFIGS alternatives are stored or after
    // MAX_ESD_VISITS (order, flip) pairs. Before, all k! orders were built
    // first and all k! x 2^k pairs visited: 8 channels hung the server.
    let k = channels.len();
    let flips: usize = if d.group.reversible { 1 << k.min(usize::BITS as usize - 1) } else { 1 };
    let mut half_pair = 0usize;
    let mut visits = 0usize;
    let mut stopped = false;
    let mut perm: Vec<usize> = (0..k).collect();
    'orders: loop {
        // perm[slot] = source channel; flip bit per source channel.
        let moved = |c: usize| perm.iter().position(|&s| s == c) != Some(c);
        for mask in 0..flips {
            if d.configs.len() >= MAX_CONFIGS || visits >= MAX_ESD_VISITS {
                stopped = true;
                break 'orders;
            }
            visits += 1;
            let flipped = |c: usize| mask & (1 << c) != 0;
            // Re-review Low: on 4 or more channels the pair also stays on
            // adjacent channels (the listed order).
            let slot_of = |c: usize| perm.iter().position(|&s| s == c).unwrap_or(c);
            let apart = |i: usize, j: usize| k >= 4 && slot_of(i).abs_diff(slot_of(j)) != 1;
            if d.linked_channels.iter().any(|&(i, j)| flipped(i) != flipped(j) || moved(i) != moved(j) || apart(i, j)) {
                half_pair += 1;
                continue;
            }
            let mut c: Config = BTreeMap::new();
            for (slot, &source) in perm.iter().enumerate() {
                let mut row = nets[source].clone();
                if flipped(source) {
                    row.reverse();
                }
                for (pad, net) in channels[slot].iter().zip(row) {
                    c.insert(pad.clone(), net);
                }
            }
            if !d.configs.contains(&c) {
                d.configs.push(c);
            }
        }
        if !next_permutation(&mut perm) {
            break;
        }
    }
    if stopped {
        d.refused.push(json!({
            "search_stopped": {"visited": visits, "configurations_kept": d.configs.len(), "max_configurations": MAX_CONFIGS, "max_visits": MAX_ESD_VISITS},
            "reason": "the channel orders were searched one at a time and the search stopped at the limit: further alternatives may exist and are not offered (and refusal counts are of the orders searched)",
        }));
    }
    if half_pair > 0 {
        d.refused.push(json!({"configurations_refused": half_pair, "reason": "they flip or move one channel of a differential pair without the other, or (4+ channels) put its two channels apart (D3: both halves move together and stay adjacent)"}));
    }
}
