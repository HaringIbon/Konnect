//! `check_netlist_rules`: a schematic's netlist against rules taken from the
//! datasheets, and the cause of ERC's "power pin not driven".
//!
//! ERC knows pin types, not which supply a pin needs, what a strap must read
//! or how strong a chip's own pull is. The caller writes those down once, in
//! a rule file beside the design, and every later edit is checked against it.
//!
//! The netlist is KiCad's own export, so sheets, instances and power symbols
//! are resolved as KiCad resolves them. Parts marked DNP are not fitted and
//! never satisfy a rule.

use crate::mcp::protocol::CallToolResult;
use crate::tools::{get_path, invalid_arg, opt_str, ToolContext};
use anyhow::{bail, Context};
use konnect_sexp::parser::parse_sexp;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

// ─── Netlist ─────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct Part {
    value: String,
    dnp: bool,
    /// Pin number → its net.
    pins: BTreeMap<String, String>,
    /// Pin name → the numbers carrying it.
    names: BTreeMap<String, Vec<String>>,
}

#[derive(Debug)]
struct Node {
    part: String,
    pin: String,
    pin_type: String,
}

#[derive(Debug, Default)]
pub(crate) struct Netlist {
    parts: BTreeMap<String, Part>,
    nets: BTreeMap<String, Vec<Node>>,
}

impl Netlist {
    pub(crate) fn parse(source: &str) -> anyhow::Result<Self> {
        let root = parse_sexp(source).context("parse the exported netlist")?;
        let mut out = Netlist::default();
        let components = root
            .find("components")
            .context("the netlist has no (components …)")?;
        for comp in components.find_all("comp") {
            let Some(reference) = comp.find_str("ref") else {
                continue;
            };
            let dnp = comp
                .find_all("property")
                .iter()
                .any(|p| p.find_str("name") == Some("dnp"));
            let value = comp.find_str("value").unwrap_or("").to_string();
            out.parts.insert(
                reference.to_string(),
                Part {
                    value,
                    dnp,
                    ..Part::default()
                },
            );
        }
        // Pin names come from the library part: a node's `pinfunction` has a
        // number added to it ("VSS_57") where a name repeats.
        let mut library: BTreeMap<(&str, &str), Vec<(&str, &str)>> = BTreeMap::new();
        for part in root.find("libparts").map(|n| n.find_all("libpart")).unwrap_or_default() {
            let (Some(lib), Some(name)) = (part.find_str("lib"), part.find_str("part")) else {
                continue;
            };
            let pins = part.find("pins").map(|n| n.find_all("pin")).unwrap_or_default();
            let pins = pins.iter().filter_map(|p| Some((p.find_str("num")?, p.find_str("name")?)));
            library.insert((lib, name), pins.filter(|(_, name)| !name.is_empty()).collect());
        }
        for comp in components.find_all("comp") {
            let key = comp.find("libsource").and_then(|s| Some((s.find_str("lib")?, s.find_str("part")?)));
            let part = comp.find_str("ref").and_then(|r| out.parts.get_mut(r));
            if let (Some(pins), Some(part)) = (key.and_then(|k| library.get(&k)), part) {
                for (number, name) in pins {
                    part.names.entry(name.to_string()).or_default().push(number.to_string());
                }
            }
        }
        let nets = root.find("nets").context("the netlist has no (nets …)")?;
        for net in nets.find_all("net") {
            let Some(name) = net.find_str("name") else {
                continue;
            };
            let nodes = out.nets.entry(name.to_string()).or_default();
            for node in net.find_all("node") {
                let (Some(part), Some(pin)) = (node.find_str("ref"), node.find_str("pin")) else {
                    continue;
                };
                // KiCad appends "+no_connect" to a flagged pin's type.
                let kind = node.find_str("pintype").unwrap_or("");
                nodes.push(Node {
                    part: part.to_string(),
                    pin: pin.to_string(),
                    pin_type: kind.split('+').next().unwrap_or("").to_string(),
                });
                let entry = out.parts.entry(part.to_string()).or_default();
                if let Some(other) = entry.pins.insert(pin.to_string(), name.to_string()) {
                    // Keeping either would let a rule pass on half the truth.
                    bail!("{part} pin {pin} is on two nets, {other} and {name}");
                }
            }
        }
        Ok(out)
    }

    /// KiCad's name for the net a rule calls `name`: the full name, or the
    /// part after the last `/` when only one net ends that way.
    fn net(&self, name: &str) -> Result<String, String> {
        if self.nets.contains_key(name) {
            return Ok(name.to_string());
        }
        let found: Vec<&String> = self
            .nets
            .keys()
            .filter(|n| n.rsplit('/').next() == Some(name))
            .collect();
        match found[..] {
            [one] => Ok(one.clone()),
            [] => Err(format!("no net '{name}'")),
            _ => Err(format!("'{name}' names several nets: {found:?}")),
        }
    }

    /// The `(part, pin number)`s of `PART.PIN`, where PIN is a number or a
    /// name. A name on several pins means all of them.
    fn pins(&self, text: &str) -> Result<Vec<(String, String)>, String> {
        let (reference, pin) = text
            .split_once('.')
            .ok_or_else(|| format!("'{text}' is not PART.PIN"))?;
        let part = self
            .parts
            .get(reference)
            .ok_or_else(|| format!("no part '{reference}'"))?;
        if part.pins.contains_key(pin) {
            return Ok(vec![(reference.to_string(), pin.to_string())]);
        }
        // A symbol may name a pin's functions together: "DRAM_ZN/ZQ".
        let alternates: Vec<String> = part
            .names
            .iter()
            .filter(|(name, _)| name.split('/').any(|n| n == pin))
            .flat_map(|(_, numbers)| numbers.clone())
            .collect();
        match part.names.get(pin).or((!alternates.is_empty()).then_some(&alternates)) {
            // A pin of a unit that is not placed is on no net.
            Some(numbers) => match numbers.iter().find(|n| !part.pins.contains_key(*n)) {
                Some(absent) => Err(format!("pin {absent} ({pin}) of {reference} is not on the schematic")),
                None => Ok(numbers.iter().map(|n| (reference.to_string(), n.clone())).collect()),
            },
            None => Err(format!("{reference} has no pin '{pin}'")),
        }
    }

    /// The one net of an endpoint: `PART.PIN` when the part exists, else a net.
    fn endpoint(&self, text: &str) -> Result<String, String> {
        let is_pin = text
            .split_once('.')
            .is_some_and(|(part, _)| self.parts.contains_key(part));
        if !is_pin {
            return self.net(text);
        }
        let nets: BTreeSet<&String> = self
            .pins(text)?
            .iter()
            .map(|(part, pin)| &self.parts[part].pins[pin])
            .collect();
        match nets.len() {
            1 => Ok(nets.first().map(|n| n.to_string()).unwrap_or_default()),
            _ => Err(format!("the pins of '{text}' are on several nets: {nets:?}")),
        }
    }

    /// Fitted parts joining exactly these two nets, with two connected pins.
    fn between<'a>(&'a self, a: &'a str, b: &'a str) -> impl Iterator<Item = (&'a String, &'a Part)> {
        let joins = move |part: &Part| {
            let mut nets = part.pins.values();
            let (first, second) = (nets.next(), nets.next());
            part.pins.len() == 2
                && ((first.is_some_and(|n| n == a) && second.is_some_and(|n| n == b))
                    || (first.is_some_and(|n| n == b) && second.is_some_and(|n| n == a)))
        };
        self.parts.iter().filter(move |(_, p)| !p.dnp && joins(p))
    }
}

// ─── Values ──────────────────────────────────────────────────────────────────

/// The letters a reference starts with: `C12A` and `C_IN` give `C`.
fn letters(reference: &str) -> &str {
    let end = reference.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(reference.len());
    &reference[..end]
}

/// What a part's value measures, from its reference's letters. `RN`, `RT`,
/// `RV`, `CN` and the like are other things and are not read.
fn unit_of(reference: &str) -> Option<char> {
    match letters(reference) {
        "R" => Some('R'),
        "C" => Some('F'),
        "L" => Some('H'),
        _ => None,
    }
}

/// The words of a value: `10uF 25V/X7R` → `10uF`, `25V`, `X7R`.
fn words(text: &str) -> impl Iterator<Item = &str> {
    let parts = text.split([' ', '/', ',', ';', '_', '(', ')', '±']);
    // "+/-5%" leaves a lone "+", and "-5%", which is five.
    parts.map(|w| w.trim_start_matches(['+', '-'])).filter(|w| !w.is_empty())
}

/// Words that may follow a value without changing it: ratings, dielectrics,
/// materials and package sizes. Any other (`DNP`, `NM`, a second number, a
/// note) may, so the value is then not read.
fn is_harmless(word: &str) -> bool {
    let upper = word.to_ascii_uppercase();
    let number = |s: &str| s.parse::<f64>().is_ok();
    let package = upper.trim_start_matches(['R', 'C', 'L']);
    let sizes = ["0201", "0402", "0603", "0805", "1206", "1210", "1806", "1812", "2010", "2220", "2512", "01005"];
    let names = ["X5R", "X6S", "X7R", "X7S", "X7T", "X8R", "Y5V", "C0G", "COG", "NP0", "NPO", "MLCC", "CERAMIC", "TANTALUM", "POLYMER", "ELECTROLYTIC", "FILM", "THIN", "THICK", "METAL"];
    let rating = ["%", "KV", "V", "VDC", "MW", "W", "MA", "A", "PPM"].iter().any(|unit| upper.strip_suffix(unit).is_some_and(number));
    rating || sizes.contains(&package) || names.contains(&upper.as_str())
}

/// `text` with a leading decimal comma as a point: `4,7k` → `4.7k`. `None`
/// for `1,000`, which may mean one or a thousand.
fn with_decimal_point(text: &str) -> Option<String> {
    let whole = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let Some(rest) = text[whole..].strip_prefix(',').filter(|_| whole > 0) else {
        return Some(text.to_string());
    };
    match rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len()) {
        0 => Some(text.to_string()),
        3 => None,
        _ => Some(format!("{}.{rest}", &text[..whole])),
    }
}

/// `4.7k`, `4k7`, `4,7k`, `2R2`, `240 1%`, `10uF 6.3V`, `100 nF`: the value
/// in ohm, farad or henry. `None` for anything not read with certainty, among
/// them a capacitor with neither prefix nor unit (`104`, `0.1`) and a value
/// that says the part is not fitted (`10k DNP`).
fn parse_value(text: &str, unit: char) -> Option<f64> {
    // A power rating written as a fraction would read as a second number.
    if words(text).filter(|w| w.trim_end_matches(['V', 'v']).len() < w.len()).count() > 1 {
        return None; // "10uF 10V 6.3V"
    }
    let whole = ["1/20W", "1/16W", "1/10W", "1/8W", "1/5W", "1/4W", "1/3W", "1/2W"].iter().fold(text.replace(" %", "%"), |t, w| t.replace(w, "1W"));
    let decimal = with_decimal_point(whole.trim())?;
    let mut rest = words(&decimal);
    let bare = rest.next().is_some_and(|w| w.parse::<f64>().is_ok());
    // After a bare number the next word may be its unit ("100 nF"), which the
    // reading below checks.
    if rest.enumerate().any(|(i, w)| !(is_harmless(w) || (bare && i == 0 && w.starts_with(|c: char| !c.is_ascii_digit())))) {
        return None;
    }
    let text = text.trim().replace(['µ', 'μ'], "u").replace(['Ω', '\u{2126}'], "R");
    let text = with_decimal_point(&text)?;
    let digits = |s: &str| s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let (number, rest) = text.split_at(digits(&text));
    let whole: f64 = number.parse().ok()?;
    // "100 nF", but not "240 1%": the word after the space must be a unit.
    let spaced = rest.trim_start();
    let rest = if spaced.starts_with(|c: char| c.is_ascii_alphabetic()) { spaced } else { rest };

    let scale = |c: char| -> Option<f64> {
        Some(match c {
            'p' => 1e-12,
            'n' => 1e-9,
            'u' => 1e-6,
            'm' => 1e-3,
            'k' | 'K' => 1e3,
            'M' => 1e6,
            'G' => 1e9,
            _ => return None,
        })
    };
    let ends = |s: &str| s.is_empty() || s.starts_with([' ', '/', ',', ';', '_', '(', '±', '+']);
    let after_unit = |s: &str| -> bool {
        let lower = s.to_ascii_lowercase();
        let names: &[&str] = match unit {
            'R' => &["ohms", "ohm", "r"],
            'F' => &["f"],
            _ => &["h"],
        };
        ends(s) || names.iter().any(|n| lower.strip_prefix(n).is_some_and(ends))
    };

    if ends(rest) {
        return (unit == 'R').then_some(whole);
    }
    let first = rest.chars().next()?;
    let tail = &rest[first.len_utf8()..];
    let factor = match scale(first) {
        Some(factor) => factor,
        None if first.eq_ignore_ascii_case(&unit) || (unit == 'R' && after_unit(rest)) => 1.0,
        None => return None,
    };
    // 4k7, 2R2, 2u2: the letter stands for the decimal point.
    let end = digits(tail);
    if end > 0 && !number.contains('.') && !tail[..end].contains('.') {
        return after_unit(&tail[end..])
            .then(|| format!("{number}.{}", &tail[..end]).parse::<f64>().ok())
            .flatten()
            .map(|v| v * factor);
    }
    (after_unit(tail) || after_unit(rest)).then_some(whole * factor)
}

/// A number directly before `suffix` in one of the words: the tolerance in
/// `240 1%`, the rating in `10uF 6.3V`.
fn stated(text: &str, suffix: char) -> Option<f64> {
    words(&text.replace(" %", "%")).find_map(|w| {
        let number = w.strip_suffix([suffix, suffix.to_ascii_lowercase()])?;
        match number.strip_suffix(['k', 'K']) {
            Some(thousands) => Some(1e3 * thousands.parse::<f64>().ok()?),
            None => number.parse().ok(),
        }
    })
}

enum Fit {
    Yes,
    No,
    /// It may fit: what is missing or cannot be read.
    Unsure(String),
}

/// Whether a part's value is the one a rule asks for: equal as numbers, with
/// at least as tight a tolerance and as high a voltage as the rule states,
/// and every other word of it present. Values that are not numbers must be
/// the same text.
fn value_fits(reference: &str, value: &str, wanted: &str) -> Fit {
    let read = |text| unit_of(reference).and_then(|unit| parse_value(text, unit));
    match (read(value), read(wanted)) {
        (Some(a), Some(b)) if (a - b).abs() <= 1e-6 * b.abs() => {}
        (Some(_), Some(_)) => return Fit::No,
        _ if value.trim().eq_ignore_ascii_case(wanted.trim()) => return Fit::Yes,
        _ if unit_of(reference).is_some() => return Fit::Unsure("cannot be compared with it".into()),
        _ => return Fit::No,
    }
    let mut unstated = Vec::new();
    for (suffix, enough) in [('%', (|have, limit| have <= limit) as fn(f64, f64) -> bool), ('V', |have, limit| have >= limit)] {
        if let Some(limit) = stated(wanted, suffix) {
            match stated(value, suffix) {
                Some(have) if !enough(have, limit) => return Fit::No,
                Some(_) => {}
                None => unstated.push(format!("{limit}{suffix}")),
            }
        }
    }
    // What is left after the value itself: its first word, or two ("100 nF").
    let is_rating = |w: &str| stated(w, '%').is_some() || stated(w, 'V').is_some();
    let is_unit = |w: &str| w.chars().all(|c| c.is_ascii_alphabetic() || matches!(c, 'µ' | 'μ' | 'Ω')) && w.len() <= 5;
    let wanted = with_decimal_point(wanted.trim()).unwrap_or_default();
    let bare_number = words(&wanted).next().is_some_and(|w| w.parse::<f64>().is_ok());
    let wanted = wanted.replace(" %", "%");
    for (i, word) in words(&wanted).enumerate().skip(1) {
        if is_rating(word) || (i == 1 && bare_number && is_unit(word)) {
            continue;
        }
        if !words(value).any(|w| w.eq_ignore_ascii_case(word)) {
            unstated.push(word.to_string());
        }
    }
    if unstated.is_empty() {
        Fit::Yes
    } else {
        Fit::Unsure(format!("does not state {}", unstated.join(" ")))
    }
}

// ─── Rules ───────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    /// `GND` when not given.
    grounds: Option<Vec<String>>,
    #[serde(default)]
    pins: Vec<PinRule>,
    #[serde(default)]
    same_net: Vec<SameNetRule>,
    #[serde(default)]
    parts_between: Vec<BetweenRule>,
    #[serde(default)]
    only_parts: Vec<OnlyPartsRule>,
    #[serde(default)]
    rails: BTreeMap<String, RailRule>,
    #[serde(default)]
    reset_states: Vec<ResetRule>,
}

/// Every pin meant by `pin` is on `net`, or on none.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinRule {
    pin: String,
    net: Option<String>,
    #[serde(default)]
    unconnected: bool,
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SameNetRule {
    pins: Vec<String>,
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BetweenRule {
    from: String,
    to: String,
    value: String,
    /// At least this many.
    #[serde(default = "one")]
    count: usize,
    source: Option<String>,
}

fn one() -> usize {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OnlyPartsRule {
    net: String,
    parts: BTreeSet<String>,
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RailRule {
    max_uf: Option<f64>,
    min_uf: Option<f64>,
    source: Option<String>,
}

/// A chip's pins during reset, and how strong its own pulls are at worst.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetRule {
    part: String,
    /// Pin number or name → state, instead of or over the table.
    #[serde(default)]
    pins: BTreeMap<String, String>,
    /// A CSV, relative to the rule file.
    table: Option<PathBuf>,
    number_column: Option<String>,
    state_column: Option<String>,
    /// Nets a pull-up may go to.
    supplies: Vec<String>,
    /// The smallest resistance the chip's pull can have.
    pull_up_ohm: f64,
    pull_down_ohm: f64,
    /// Input levels as a share of the supply.
    #[serde(default = "high_min")]
    high_min: f64,
    #[serde(default = "low_max")]
    low_max: f64,
    source: Option<String>,
}

fn high_min() -> f64 {
    0.7
}
fn low_max() -> f64 {
    0.3
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ResetState {
    PullUp,
    PullDown,
    High,
    Low,
    /// Drives, but the table does not say which way.
    Output,
    /// An input without a pull.
    Floating,
}

impl ResetState {
    /// `None` for a wording not understood; the pin is then unverified.
    fn parse(text: &str) -> Option<Self> {
        let text: String = text.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
        let words: Vec<&str> = text.split_whitespace().collect();
        let has = |word: &str| words.contains(&word);
        let has_two = |a: &str, b: &str| words.windows(2).any(|w| w[0] == a && w[1] == b);
        if ["no", "not", "without", "disabled", "off", "or", "if"].iter().any(|w| has(w)) {
            return None; // "Output low, no pull-up", "high or low"
        }
        let floats = has_two("high", "z") || has_two("hi", "z") || has("highz") || has("hiz") || has("tristate") || has_two("tri", "state");
        let up = has("pu") || has("pullup") || has_two("pull", "up");
        let down = has("pd") || has("pulldown") || has_two("pull", "down");
        match (up, down, floats) {
            (true, true, _) => None,
            _ if (has("output") || has("out")) && !floats => Some(match (has("high"), has("low")) {
                (true, false) => Self::High,
                (false, true) => Self::Low,
                _ => Self::Output,
            }),
            (true, ..) => Some(Self::PullUp),
            (_, true, _) => Some(Self::PullDown),
            _ if floats || (has("input") && !has("high") && !has("low")) => Some(Self::Floating),
            _ => None,
        }
    }
}

// ─── Checking ────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Report {
    passed: usize,
    failed: Vec<Value>,
    unverified: Vec<Value>,
    /// Pins with a reset state that something not understood as a pull
    /// touches: no verdict, but not passed over in silence either.
    not_judged: Vec<String>,
}

impl Report {
    fn entry(rule: &str, detail: String, source: &Option<String>) -> Value {
        let mut entry = json!({ "rule": rule, "detail": detail });
        if let Some(source) = source {
            entry["source"] = json!(source);
        }
        entry
    }
    fn judge(&mut self, ok: bool, rule: &str, source: &Option<String>, detail: impl FnOnce() -> String) {
        if ok {
            self.passed += 1;
        } else {
            self.failed.push(Self::entry(rule, detail(), source));
        }
    }
    fn fail(&mut self, rule: &str, source: &Option<String>, detail: String) {
        self.failed.push(Self::entry(rule, detail, source));
    }
    fn unsure(&mut self, rule: &str, source: &Option<String>, detail: String) {
        self.unverified.push(Self::entry(rule, detail, source));
    }
}

/// Capacitance from `net` to the grounds: microfarad, capacitors counted, and
/// what may be a capacitor there but was not counted: a value not read, more
/// than two pins, or a reference such as `CX1` whose value has no unit.
fn rail_capacitance(netlist: &Netlist, net: &str, grounds: &BTreeSet<String>) -> (f64, usize, Vec<String>) {
    let (mut total, mut count, mut unread) = (0.0, 0, Vec::new());
    if grounds.contains(net) {
        return (total, count, unread);
    }
    let on_net: BTreeSet<&String> = netlist.nets.get(net).into_iter().flatten().map(|n| &n.part).collect();
    for reference in on_net {
        let part = &netlist.parts[reference];
        if part.dnp || !part.pins.values().any(|n| grounds.contains(n)) {
            continue;
        }
        let farad = parse_value(&part.value, 'F');
        let says_farad = farad.is_some() && words(&part.value).take(2).any(|w| w.ends_with(['F', 'f']));
        let is_capacitor = unit_of(reference) == Some('F') || says_farad;
        if !is_capacitor && !(letters(reference).starts_with('C') && farad.is_some()) {
            continue;
        }
        match farad {
            Some(farad) if is_capacitor && part.pins.len() == 2 => {
                total += farad * 1e6;
                count += 1;
            }
            _ => unread.push(format!("{reference} ({})", part.value)),
        }
    }
    (total, count, unread)
}

fn check_pins(netlist: &Netlist, rules: &Rules, report: &mut Report) {
    for rule in &rules.pins {
        let label = format!("pins: {}", rule.pin);
        let wanted = match (&rule.net, rule.unconnected) {
            (Some(net), false) => match netlist.net(net) {
                Ok(net) => Some(net),
                Err(e) => {
                    report.fail(&label, &rule.source, e);
                    continue;
                }
            },
            (None, true) => None,
            _ => {
                report.fail(&label, &rule.source, "give either 'net' or 'unconnected': true".into());
                continue;
            }
        };
        let pins = match netlist.pins(&rule.pin) {
            Ok(pins) => pins,
            Err(e) => {
                report.fail(&label, &rule.source, e);
                continue;
            }
        };
        let wrong: Vec<String> = pins
            .iter()
            .filter_map(|(part, pin)| {
                let net = &netlist.parts[part].pins[pin];
                let ok = match &wanted {
                    Some(wanted) => net == wanted,
                    None => netlist.nets[net].len() == 1,
                };
                (!ok).then(|| format!("{part}.{pin} is on {net}"))
            })
            .collect();
        report.judge(wrong.is_empty(), &label, &rule.source, || {
            format!("expected {}; {}", wanted.as_deref().unwrap_or("no connection"), wrong.join(", "))
        });
    }
    for rule in &rules.same_net {
        let label = format!("same_net: {}", rule.pins.join(" "));
        let nets: Result<Vec<String>, String> = rule.pins.iter().map(|p| netlist.endpoint(p)).collect();
        match nets {
            Err(e) => report.fail(&label, &rule.source, e),
            Ok(nets) if nets.len() < 2 => report.fail(&label, &rule.source, "needs at least two pins".into()),
            Ok(nets) => report.judge(nets.iter().all(|n| *n == nets[0]), &label, &rule.source, || {
                let list: Vec<String> = rule.pins.iter().zip(&nets).map(|(p, n)| format!("{p} is on {n}")).collect();
                list.join(", ")
            }),
        }
    }
    for rule in &rules.only_parts {
        let label = format!("only_parts: {}", rule.net);
        match netlist.endpoint(&rule.net) {
            Err(e) => report.fail(&label, &rule.source, e),
            Ok(net) => {
                let have: BTreeSet<String> = netlist.nets[&net].iter().map(|n| n.part.clone()).collect();
                let unfitted: Vec<&String> = rule.parts.iter().filter(|p| netlist.parts.get(*p).is_some_and(|p| p.dnp)).collect();
                report.judge(have == rule.parts && unfitted.is_empty(), &label, &rule.source, || {
                    let note = if unfitted.is_empty() { String::new() } else { format!("; marked DNP: {unfitted:?}") };
                    format!("expected {:?}, the net has {have:?}{note}", rule.parts)
                });
            }
        }
    }
}

fn check_between(netlist: &Netlist, rules: &Rules, report: &mut Report) {
    for rule in &rules.parts_between {
        let label = format!("parts_between: {} and {}", rule.from, rule.to);
        let (from, to) = match (netlist.endpoint(&rule.from), netlist.endpoint(&rule.to)) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) | (_, Err(e)) => {
                report.fail(&label, &rule.source, e);
                continue;
            }
        };
        if from == to {
            report.fail(&label, &rule.source, format!("both ends are on {from}"));
            continue;
        }
        if rule.count == 0 {
            report.fail(&label, &rule.source, "count must be 1 or more".into());
            continue;
        }
        let parts: Vec<_> = netlist.between(&from, &to).collect();
        let (mut fitting, mut unstated) = (0, Vec::new());
        for (reference, part) in &parts {
            match value_fits(reference, &part.value, &rule.value) {
                Fit::Yes => fitting += 1,
                Fit::No => {}
                Fit::Unsure(why) => unstated.push(format!("{reference} ({}) {why}", part.value)),
            }
        }
        if fitting < rule.count && fitting + unstated.len() >= rule.count {
            report.unsure(&label, &rule.source, format!("expected {} x {}: {}", rule.count, rule.value, unstated.join(", ")));
            continue;
        }
        report.judge(fitting >= rule.count, &label, &rule.source, || {
            let list: Vec<String> = parts.iter().map(|(r, p)| format!("{r} ({})", p.value)).collect();
            let found = if list.is_empty() { "nothing".to_string() } else { list.join(", ") };
            format!("expected {} x {}, found {fitting}; between them: {found}", rule.count, rule.value)
        });
    }
}

fn check_rails(netlist: &Netlist, rules: &Rules, grounds: &BTreeSet<String>, report: &mut Report) {
    for (name, rule) in &rules.rails {
        let label = format!("rails: {name}");
        let net = match netlist.net(name) {
            Ok(net) => net,
            Err(e) => {
                report.fail(&label, &rule.source, e);
                continue;
            }
        };
        if rule.max_uf.is_none() && rule.min_uf.is_none() {
            report.fail(&label, &rule.source, "give max_uf, min_uf or both".into());
            continue;
        }
        let (total, _, unread) = rail_capacitance(netlist, &net, grounds);
        // Float dust from adding microfarads must not fail an exact limit.
        let over = rule.max_uf.is_some_and(|max| total > max * (1.0 + 1e-9));
        let under = rule.min_uf.is_some_and(|min| total < min * (1.0 - 1e-9));
        let detail = format!("{total:.3} uF nominal, limits {:?} to {:?} uF", rule.min_uf, rule.max_uf);
        // An unread value can only add: it cannot undo "over", and leaves
        // everything else open.
        if over || (under && unread.is_empty()) {
            report.fail(&label, &rule.source, detail);
        } else if (under || rule.max_uf.is_some()) && !unread.is_empty() {
            report.unsure(&label, &rule.source, format!("{detail}, without {}", unread.join(", ")));
        } else {
            report.passed += 1;
        }
    }
}

/// Resistance of the fitted resistors from `net` to any of `others`, taken
/// together; the resistors whose value could not be read.
fn pull_to(netlist: &Netlist, net: &str, others: &BTreeSet<String>) -> (Option<f64>, Vec<String>) {
    let (mut conductance, mut unread) = (0.0, Vec::new());
    for other in others.iter().filter(|o| *o != net) {
        for (reference, part) in netlist.between(net, other) {
            if unit_of(reference) != Some('R') {
                // RN, RP, RT: some kind of resistor, but not one to work with.
                if letters(reference).starts_with('R') {
                    unread.push(format!("{reference} ({})", part.value));
                }
                continue;
            }
            match parse_value(&part.value, 'R') {
                Some(ohm) => conductance += 1.0 / ohm.max(1e-3),
                None => unread.push(format!("{reference} ({})", part.value)),
            }
        }
    }
    ((conductance > 0.0).then(|| 1.0 / conductance), unread)
}

/// Parts that may pull `net` in a way [`pull_to`] cannot weigh: resistor
/// arrays, and resistors to a supply the rule does not list.
fn other_pulls(netlist: &Netlist, net: &str, supplies: &BTreeSet<String>, grounds: &BTreeSet<String>) -> Vec<String> {
    let known = |n: &String| supplies.contains(n) || grounds.contains(n);
    // A net with power pins, a decoupling capacitor or a supply's name is a
    // supply; any other is taken for a signal in series.
    let is_supply = |n: &String| {
        let (uf, _, unread) = rail_capacitance(netlist, n, grounds);
        let name = n.rsplit('/').next().unwrap_or(n);
        name.starts_with('+') || ["VCC", "VDD", "VBUS", "VBAT", "VIN", "VSYS"].iter().any(|v| name.starts_with(v)) || uf >= 0.09 || !unread.is_empty() || netlist.nets[n].iter().any(|node| node.pin_type.starts_with("power_"))
    };
    let on_net: BTreeSet<&String> = netlist.nets[net].iter().map(|n| &n.part).collect();
    on_net
        .into_iter()
        .filter_map(|reference| {
            let part = &netlist.parts[reference];
            if part.dnp || !letters(reference).starts_with('R') {
                return None;
            }
            let others: Vec<&String> = part.pins.values().filter(|n| *n != net).collect();
            if part.pins.len() > 2 {
                return others.iter().any(|n| known(n) || is_supply(n)).then(|| format!("{reference} has {} pins", part.pins.len()));
            }
            let other = others.first().filter(|n| !known(n) && is_supply(n))?;
            Some(format!("{reference} goes to {other}, which is not among the supplies"))
        })
        .collect()
}

fn reset_table(rule: &ResetRule, dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut states = BTreeMap::new();
    if let Some(table) = &rule.table {
        let path = dir.join(table);
        let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let mut reader = csv::ReaderBuilder::new()
            .trim(csv::Trim::All)
            .from_reader(text.trim_start_matches('\u{feff}').as_bytes());
        let headers = reader.headers().map_err(|e| e.to_string())?.clone();
        let column = |key: &str, name: &Option<String>| {
            let name = name.as_deref().ok_or_else(|| format!("'table' needs {key}"))?;
            headers
                .iter()
                .position(|h| h.eq_ignore_ascii_case(name))
                .ok_or_else(|| format!("{} has no column '{name}'", path.display()))
        };
        let number = column("number_column", &rule.number_column)?;
        let state = column("state_column", &rule.state_column)?;
        for record in reader.records() {
            let record = record.map_err(|e| e.to_string())?;
            let (Some(number), Some(state)) = (record.get(number), record.get(state)) else {
                continue;
            };
            // An empty cell is a pin with no reset state: supplies, grounds.
            if !state.is_empty() {
                states.insert(number.to_string(), state.to_string());
            }
        }
    }
    Ok(states)
}

fn check_resets(netlist: &Netlist, rules: &Rules, grounds: &BTreeSet<String>, dir: &Path, report: &mut Report) {
    for rule in &rules.reset_states {
        let label = format!("reset_states: {}", rule.part);
        let supplies: Result<BTreeSet<String>, String> = rule.supplies.iter().map(|s| netlist.net(s)).collect();
        let (supplies, states) = match (supplies, reset_table(rule, dir)) {
            (Ok(supplies), Ok(states)) => (supplies, states),
            (Err(e), _) | (_, Err(e)) => {
                report.fail(&label, &rule.source, e);
                continue;
            }
        };
        if (states.is_empty() && rule.pins.is_empty()) || !(rule.pull_up_ohm > 0.0 && rule.pull_down_ohm > 0.0) {
            report.fail(&label, &rule.source, "needs pin states, and pull resistances above 0".into());
            continue;
        }
        // By pin number, so that a state given by name replaces the table's.
        let mut by_pin: BTreeMap<(String, String), &String> = BTreeMap::new();
        if !(0.0 < rule.low_max && rule.low_max < rule.high_min && rule.high_min < 1.0) {
            report.fail(&label, &rule.source, "low_max and high_min are shares of the supply: 0 < low_max < high_min < 1".into());
            continue;
        }
        for (pin, text) in states.iter().chain(&rule.pins) {
            match netlist.pins(&format!("{}.{pin}", rule.part)) {
                Ok(pins) => by_pin.extend(pins.into_iter().map(|p| (p, text))),
                Err(e) => report.fail(&label, &rule.source, e),
            }
        }
        {
            for ((part, number), text) in by_pin {
                let net = &netlist.parts[&part].pins[&number];
                let state = ResetState::parse(text);
                let (is_high, is_low) = (supplies.contains(net), grounds.contains(net));
                if is_high || is_low {
                    // Tied, not pulled: only an output can object.
                    let at = format!("{part}.{number} is tied to {net}, in reset '{text}'");
                    match state {
                        Some(ResetState::High) if is_low => report.fail(&label, &rule.source, at),
                        Some(ResetState::Low) if is_high => report.fail(&label, &rule.source, at),
                        Some(ResetState::Output) | None => report.unsure(&label, &rule.source, at),
                        _ => {}
                    }
                    continue;
                }
                let (up, mut unread) = pull_to(netlist, net, &supplies);
                let (down, unread_down) = pull_to(netlist, net, grounds);
                unread.extend(unread_down);
                unread.extend(other_pulls(netlist, net, &supplies, grounds));
                if up.is_none() && down.is_none() && unread.is_empty() {
                    let through: Vec<&str> = netlist.nets[net]
                        .iter()
                        .filter(|n| n.part != part && matches!(letters(&n.part), "R" | "L" | "FB" | "D" | "LED"))
                        .filter(|n| !netlist.parts[&n.part].dnp)
                        .map(|n| n.part.as_str())
                        .collect();
                    if !through.is_empty() {
                        report.not_judged.push(format!("{part}.{number} on {net}, in reset '{text}': what {} lead to is not followed", through.join(", ")));
                    }
                    continue; // nothing pulls it from outside
                }
                let at = format!("{part}.{number} on {net}, in reset '{text}'");
                if !unread.is_empty() {
                    report.unsure(&label, &rule.source, format!("{at}: cannot weigh {}", unread.join(", ")));
                    continue;
                }
                let Some(state) = state else {
                    report.unsure(&label, &rule.source, format!("{at}: the state is not understood"));
                    continue;
                };
                match (state, up, down) {
                    (_, Some(up), Some(down)) => report.unsure(
                        &label,
                        &rule.source,
                        format!("{at}: pulled both up ({up:.0} ohm) and down ({down:.0} ohm)"),
                    ),
                    (ResetState::PullDown, Some(up), None) => {
                        let level = rule.pull_down_ohm / (rule.pull_down_ohm + up);
                        report.judge(level >= rule.high_min, &label, &rule.source, || {
                            format!("{at}: the {up:.0} ohm pull-up reaches only {level:.2} of the supply; {:.2} is needed", rule.high_min)
                        });
                    }
                    (ResetState::PullUp, None, Some(down)) => {
                        let level = down / (down + rule.pull_up_ohm);
                        report.judge(level <= rule.low_max, &label, &rule.source, || {
                            format!("{at}: the {down:.0} ohm pull-down leaves {level:.2} of the supply; {:.2} is the most", rule.low_max)
                        });
                    }
                    (ResetState::High, None, Some(down)) => {
                        report.fail(&label, &rule.source, format!("{at}: the {down:.0} ohm pull-down fights the output"))
                    }
                    (ResetState::Low, Some(up), None) => {
                        report.fail(&label, &rule.source, format!("{at}: the {up:.0} ohm pull-up fights the output"))
                    }
                    (ResetState::Output, _, _) => report.unsure(
                        &label,
                        &rule.source,
                        format!("{at}: it drives, the table does not say which way, and a resistor pulls it"),
                    ),
                    _ => report.passed += 1,
                }
            }
        }
    }
}

fn check(netlist: &Netlist, rules: &Rules, dir: &Path) -> Result<Value, CallToolResult> {
    // Only these two kinds need a ground, and without one they would pass on
    // nothing. The others work on a design that has none by that name.
    let needs_ground = !rules.rails.is_empty() || !rules.reset_states.is_empty();
    let grounds: BTreeSet<String> = match &rules.grounds {
        Some(names) => names.iter().map(|g| netlist.net(g)).collect(),
        None => match netlist.net("GND") {
            Ok(ground) => Ok(BTreeSet::from([ground])),
            Err(_) if !needs_ground => Ok(BTreeSet::new()),
            Err(e) => Err(format!("{e}; name the ground nets")),
        },
    }
    .map_err(|e| invalid_arg("rules.grounds", &e))?;
    if needs_ground && grounds.is_empty() {
        return Err(invalid_arg("rules.grounds", "names no net; rails and reset_states need one"));
    }
    let mut report = Report::default();
    check_pins(netlist, rules, &mut report);
    check_between(netlist, rules, &mut report);
    check_rails(netlist, rules, &grounds, &mut report);
    check_resets(netlist, rules, &grounds, dir, &mut report);

    let mut rails: Vec<Value> = Vec::new();
    for net in netlist.nets.keys().filter(|n| !grounds.contains(*n)) {
        let (total, count, unread) = rail_capacitance(netlist, net, &grounds);
        // One capacitor is a filter on a signal more often than a rail,
        // unless a power pin says otherwise.
        let is_rail = netlist.nets[net].iter().any(|n| n.pin_type.starts_with("power_"));
        if count + unread.len() >= if is_rail { 1 } else { 2 } {
            let mut rail = json!({ "net": net, "nominal_uf": (total * 1e6).round() / 1e6, "capacitors": count });
            if !unread.is_empty() {
                rail["unreadable"] = json!(unread);
            }
            rails.push(rail);
        }
    }
    let status = match (report.failed.len(), report.unverified.len(), report.passed) {
        (1.., _, _) => "fail",
        (0, 1.., _) => "unverified",
        (0, 0, 1..) => "pass",
        _ => "nothing_checked",
    };
    Ok(json!({
        "status": status,
        "passed": report.passed,
        "failed": report.failed,
        "unverified": report.unverified,
        "not_judged": report.not_judged,
        "rail_capacitance": rails,
    }))
}

/// KiCad's netlist of `schematic`, which must be the root sheet.
pub(crate) async fn export(ctx: &ToolContext, schematic: &Path) -> anyhow::Result<Netlist> {
    let temp = tempfile::Builder::new().suffix(".net").tempfile()?;
    super::cli::export_netlist(&ctx.config.kicad_cli, schematic, temp.path(), "kicadsexpr").await?;
    Netlist::parse(&std::fs::read_to_string(temp.path())?)
}

pub(crate) async fn handle_check_netlist_rules(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    if let Some(refusal) = super::sch_export::refuse_child_sheet(&schematic) {
        return Ok(refusal);
    }
    let (rules, dir) = match (opt_str(args, "rules_file"), &args["rules"]) {
        (Some(_), Value::Object(_)) => {
            return Ok(invalid_arg("rules", "give 'rules' or 'rules_file', not both"));
        }
        (Some(path), _) => {
            let text = match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(e) => return Ok(invalid_arg("rules_file", &format!("cannot read {path}: {e}"))),
            };
            let dir = Path::new(path).parent().unwrap_or(Path::new("")).to_path_buf();
            match serde_json::from_str::<Rules>(&text) {
                Ok(rules) => (rules, dir),
                Err(e) => return Ok(invalid_arg("rules_file", &format!("{path}: {e}"))),
            }
        }
        (None, rules) => {
            let given = if rules.is_null() { json!({}) } else { rules.clone() };
            let dir = schematic.parent().unwrap_or(Path::new("")).to_path_buf();
            match serde_json::from_value::<Rules>(given) {
                Ok(rules) => (rules, dir),
                Err(e) => return Ok(invalid_arg("rules", &e.to_string())),
            }
        }
    };
    let netlist = export(ctx, &schematic).await?;
    Ok(match check(&netlist, &rules, &dir) {
        Ok(reply) => CallToolResult::json(&reply),
        Err(refusal) => refusal,
    })
}

// ─── ERC ─────────────────────────────────────────────────────────────────────

/// ERC's rule for a power input no power output reaches.
pub(crate) const NOT_DRIVEN: &str = "power_pin_not_driven";
/// ERC's rule for two pin types that may not meet.
pub(crate) const PIN_CONFLICT: &str = "pin_to_pin";

/// `Symbol U1 Pin 3 [VIN, Power input, Line]` → U1, 3. The words around them
/// are KiCad's and may be translated, so anything else is not guessed at.
fn erc_pin(description: &str) -> Option<(&str, &str)> {
    let mut words = description.strip_prefix("Symbol ")?.split(' ');
    let reference = words.next()?;
    (words.next()? == "Pin").then_some(())?;
    Some((reference, words.next()?))
}

/// Why ERC reports this, when it is the symbol's pin type rather than the
/// wiring: a regulator whose power output is drawn as a logic output leaves
/// its rail "not driven", and conflicts with the power flag put on it.
pub(crate) fn pin_type_cause(netlist: &Netlist, rule: &str, items: &[&str]) -> Option<String> {
    let pins: Vec<(&str, &str)> = items.iter().filter_map(|i| erc_pin(i)).collect();
    let nodes_of = |(part, pin): &(&str, &str)| {
        let net = netlist.parts.get(*part)?.pins.get(*pin)?;
        Some((net, netlist.nets.get(net)?))
    };
    let has_flag = pins.iter().any(|(part, _)| part.starts_with("#FLG"));
    let (net, nodes) = match rule {
        NOT_DRIVEN => pins.iter().find_map(nodes_of)?,
        // The flag is not in the netlist; the other pin is.
        PIN_CONFLICT if has_flag => pins.iter().filter(|p| !p.0.starts_with('#')).find_map(nodes_of)?,
        _ => return None,
    };
    if nodes.iter().any(|n| n.pin_type == "power_out") {
        return None;
    }
    let outputs: Vec<String> = nodes
        .iter()
        .filter(|n| n.pin_type == "output")
        .map(|n| format!("{}.{}", n.part, n.pin))
        .collect();
    let supplies = nodes.iter().any(|n| n.pin_type == "power_in");
    (!outputs.is_empty() && supplies).then(|| {
        format!(
            "{net} supplies power inputs, no pin on it is marked as a power output, and {} is marked as a logic output. \
             If that pin is a power output, set its type to power_out in the symbol; a power flag does not help, \
             because ERC then reports the flag against the output.",
            outputs.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `parts`: (reference, value, dnp). `nets`: (name, [(part, pin, name, type)]).
    type Pin = (&'static str, &'static str, &'static str, &'static str);
    fn netlist(parts: &[(&str, &str, bool)], nets: &[(&str, &[Pin])]) -> Netlist {
        let comps: String = parts
            .iter()
            .map(|(r, v, dnp)| {
                let dnp = if *dnp { "(property (name \"dnp\"))" } else { "" };
                format!("(comp (ref \"{r}\") (value \"{v}\") (libsource (lib \"L\") (part \"{r}\")) {dnp})")
            })
            .collect();
        let pins_of = |part: &str| -> String {
            let pins = nets.iter().flat_map(|(_, nodes)| nodes.iter()).filter(|n| n.0 == part);
            pins.map(|(_, p, f, _)| format!("(pin (num \"{p}\") (name \"{f}\"))")).collect()
        };
        let library: String = parts
            .iter()
            .map(|(r, ..)| format!("(libpart (lib \"L\") (part \"{r}\") (pins {}))", pins_of(r)))
            .collect();
        let nets: String = nets
            .iter()
            .map(|(name, nodes)| {
                let nodes: String = nodes
                    .iter()
                    .map(|(r, p, f, t)| format!("(node (ref \"{r}\") (pin \"{p}\") (pinfunction \"{f}_{p}\") (pintype \"{t}\"))"))
                    .collect();
                format!("(net (code \"1\") (name \"{name}\") {nodes})")
            })
            .collect();
        Netlist::parse(&format!("(export (components {comps}) (libparts {library}) (nets {nets}))")).unwrap()
    }

    fn two(r: &'static str, p: &'static str) -> Pin {
        (r, p, "", "passive")
    }

    /// U1: 1 and 2 VDD, 3 BOOT, 4 GND, 5 NC, 6 LED. R1 pulls BOOT up; R2 is
    /// a pull-down that is not fitted.
    fn design(r1: &'static str) -> Netlist {
        netlist(
            &[
                ("U1", "CPU", false),
                ("R1", r1, false),
                ("R2", "1k", true),
                ("C1", "10uF 6.3V", false),
                ("C2", "4u7", false),
                ("C3", "100 nF", false),
                ("C4", "22uF", true),
            ],
            &[
                ("+1V8", &[("U1", "1", "VDD", "power_in"), ("U1", "2", "VDD", "power_in"), two("R1", "1"), two("C1", "1"), two("C2", "1"), two("C3", "2"), two("C4", "1")]),
                ("/cpu/BOOT", &[("U1", "3", "GPIO3/BOOT", "input"), two("R1", "2"), two("R2", "1")]),
                ("GND", &[("U1", "4", "VSS", "power_in"), two("R2", "2"), two("C1", "2"), two("C2", "2"), two("C3", "1"), two("C4", "2")]),
                ("unconnected-(U1-NC-Pad5)", &[("U1", "5", "NC", "no_connect")]),
            ],
        )
    }

    fn run(netlist: &Netlist, rules: Value) -> Value {
        check(netlist, &serde_json::from_value(rules).unwrap(), Path::new("")).unwrap()
    }

    #[test]
    fn values_are_read_as_people_write_them() {
        for (text, unit, value) in [
            ("10k", 'R', 1e4),
            ("4k7", 'R', 4.7e3),
            ("2R2", 'R', 2.2),
            ("0R", 'R', 0.0),
            ("240 1%", 'R', 240.0),
            ("4.7 kohm", 'R', 4.7e3),
            ("33Ω", 'R', 33.0),
            ("1M", 'R', 1e6),
            ("10m", 'R', 1e-2),
            ("6.04k 1%", 'R', 6040.0),
            ("10uF 6.3V", 'F', 1e-5),
            ("100nF/16V", 'F', 1e-7),
            ("0.1u", 'F', 1e-7),
            ("2u2", 'F', 2.2e-6),
            ("4µ7F", 'F', 4.7e-6),
            ("100 nF", 'F', 1e-7),
            ("33pF", 'F', 3.3e-11),
            ("0.47uH", 'H', 4.7e-7),
            ("4,7k", 'R', 4.7e3),
            ("0,1uF 16V", 'F', 1e-7),
            ("10uF,25V", 'F', 1e-5),
            ("10k +/-5% 0402 1/16W", 'R', 1e4),
            ("22uF 6.3V X5R 0805", 'F', 2.2e-5),
        ] {
            let read = parse_value(text, unit).unwrap_or(f64::NAN);
            assert!((read - value).abs() <= 1e-9 * value.abs(), "{text}: {read}");
        }
        for (text, unit) in [("104", 'F'), ("DNP", 'R'), ("", 'R'), ("10V", 'F'), ("10uH", 'F'), ("10kF", 'R'), ("BLM18", 'H'), ("1,000", 'R'), ("10k DNP", 'R'), ("10k NM", 'R'), ("10k-DNP", 'R'), ("0402 100k", 'R'), ("10-20k", 'R'), ("10k 20k", 'R'), ("10uF 10V 6.3V", 'F'), ("10k see note", 'R')] {
            assert_eq!(parse_value(text, unit), None, "{text}");
        }
    }

    #[test]
    fn a_design_that_follows_its_rules_passes() {
        let reply = run(
            &design("10k 1%"),
            json!({
                "pins": [
                    { "pin": "U1.VDD", "net": "+1V8" },
                    { "pin": "U1.5", "unconnected": true }
                ],
                "same_net": [{ "pins": ["U1.BOOT", "R1.2"] }],
                "parts_between": [{ "from": "U1.3", "to": "+1V8", "value": "10k 1%" }, { "from": "BOOT", "to": "+1V8", "value": "10000" }],
                "only_parts": [{ "net": "unconnected-(U1-NC-Pad5)", "parts": ["U1"] }],
                "rails": { "+1V8": { "min_uf": 14.8, "max_uf": 14.8 } }
            }),
        );
        assert_eq!(reply["status"], "pass", "{reply}");
        assert_eq!(reply["passed"], 7);
        // The 22 uF that is not fitted does not count.
        assert_eq!(reply["rail_capacitance"], json!([{ "net": "+1V8", "nominal_uf": 14.8, "capacitors": 3 }]));
    }

    #[test]
    fn every_broken_rule_fails_with_what_is_there() {
        let rules = json!({
            "pins": [
                { "pin": "U1.VSS", "net": "+1V8", "source": "table 3" },
                { "pin": "U1.3", "unconnected": true },
                { "pin": "U1.99", "net": "GND" },
                { "pin": "U1.1", "net": "+3V3" }
            ],
            "same_net": [{ "pins": ["U1.1", "U1.4"] }],
            "parts_between": [
                { "from": "BOOT", "to": "GND", "value": "1k" },
                { "from": "BOOT", "to": "+1V8", "value": "10k 1%" },
                { "from": "+1V8", "to": "GND", "value": "10uF", "count": 2 }
            ],
            "only_parts": [{ "net": "BOOT", "parts": ["U1"] }],
            "rails": { "+1V8": { "max_uf": 14.7 } }
        });
        let reply = run(&design("10k"), rules);
        assert_eq!(reply["status"], "fail");
        assert_eq!(reply["passed"], 0, "{reply}");
        let failed = reply["failed"].as_array().unwrap();
        // "10k" is the right number but states no tolerance.
        assert_eq!(failed.len(), 9);
        assert!(reply["unverified"][0]["detail"].as_str().unwrap().contains("does not state 1%"));
        assert_eq!(failed[0]["source"], "table 3");
        assert!(failed[0]["detail"].as_str().unwrap().contains("U1.4 is on GND"));
    }

    /// The server closes loosely described objects, so the schema must admit
    /// every rule the parser takes.
    #[test]
    fn the_schema_admits_every_kind_of_rule() {
        let tool = crate::tools::design_review::tools().into_iter().find(|t| t.name == "check_netlist_rules").unwrap();
        let rules = json!({
            "grounds": ["GND"],
            "pins": [{ "pin": "U1.1", "net": "A", "source": "s" }, { "pin": "U1.2", "unconnected": true }],
            "same_net": [{ "pins": ["U1.1", "U2.1"], "source": "s" }],
            "parts_between": [{ "from": "A", "to": "B", "value": "1k", "count": 2, "source": "s" }],
            "only_parts": [{ "net": "A", "parts": ["U1"], "source": "s" }],
            "rails": { "+5V": { "max_uf": 1, "min_uf": 0, "source": "s" } },
            "reset_states": [{ "part": "U1", "pins": { "1": "PU" }, "table": "t.csv", "number_column": "n", "state_column": "s", "supplies": ["A"],
                "pull_up_ohm": 1, "pull_down_ohm": 1, "high_min": 0.7, "low_max": 0.3, "source": "s" }]
        });
        assert!(serde_json::from_value::<Rules>(rules.clone()).is_ok());
        let args = json!({ "schematic": "s.kicad_sch", "rules": rules });
        let errors: Vec<String> = tool.input_validator.iter_errors(&args).map(|e| e.to_string()).collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn nothing_checked_is_not_a_pass_and_a_misspelt_rule_is_refused() {
        assert_eq!(run(&design("10k"), json!({}))["status"], "nothing_checked");
        // No net called GND: fine without rules that need one, else refused.
        let groundless = netlist(&[("U1", "X", false)], &[("VSS", &[("U1", "1", "G", "power_in")])]);
        assert_eq!(run(&groundless, json!({}))["status"], "nothing_checked");
        let rails = json!({ "rails": { "VSS": { "max_uf": 1 } } });
        assert!(check(&groundless, &serde_json::from_value(rails).unwrap(), Path::new("")).is_err());
        assert!(serde_json::from_value::<Rules>(json!({ "pin": [] })).is_err());
        assert!(serde_json::from_value::<Rules>(json!({ "pins": [{ "pin": "U1.1", "nett": "GND" }] })).is_err());
    }

    fn reset(r1: &'static str, state: &str) -> Value {
        run(
            &design(r1),
            json!({ "reset_states": [{ "part": "U1", "pins": { "BOOT": state }, "supplies": ["+1V8"], "pull_up_ohm": 12000, "pull_down_ohm": 13000 }] }),
        )
    }

    #[test]
    fn a_pull_up_is_weighed_against_the_chips_own_pull() {
        // 13k / (13k + 10k) = 0.57; with 4.7k it is 0.73.
        assert_eq!(reset("10k", "Input with PD")["status"], "fail");
        assert_eq!(reset("4.7k", "Input with PD")["status"], "pass");
        assert_eq!(reset("10k", "Output low in reset")["status"], "fail");
        assert_eq!(reset("10k", "Output high")["status"], "pass");
        assert_eq!(reset("10k", "Input")["status"], "pass");
        for (value, state) in [("10k", "Output"), ("10k", "see note 4"), ("strap", "Input with PD")] {
            assert_eq!(reset(value, state)["status"], "unverified", "{value} {state}");
        }
    }

    #[test]
    fn a_reset_state_is_only_read_when_its_wording_is_clear() {
        for (text, state) in [
            ("Input with PU", Some(ResetState::PullUp)),
            ("Input, pull-down", Some(ResetState::PullDown)),
            ("Output high in reset", Some(ResetState::High)),
            ("Output low with PU", Some(ResetState::Low)),
            ("Output high-Z", Some(ResetState::Floating)),
            ("Input", Some(ResetState::Floating)),
            ("Output", Some(ResetState::Output)),
            ("Output low, no pull-up", None),
            ("Input without pull-up", None),
            ("high in reset", None),
            ("Output high or low", None),
            ("", None),
        ] {
            assert_eq!(ResetState::parse(text), state, "{text}");
        }
    }

    /// What pulls a pin but cannot be weighed leaves it open; it is never
    /// taken for "nothing there".
    #[test]
    fn pulls_that_cannot_be_weighed_are_not_overlooked() {
        let check_state = |r: &'static str, other: &'static str, state: &str| {
            let n = netlist(
                &[("U1", "CPU", false), ("U2", "X", false), (r, "10k", false)],
                &[
                    ("+3V3", &[("U1", "1", "VDD", "power_in")]),
                    ("+5V", &[("U2", "1", "VDD", "power_in")]),
                    ("GND", &[("U1", "2", "VSS", "power_in")]),
                    ("SIG", &[("U1", "3", "IO", "output"), two(r, "1")]),
                    (other, &[two(r, "2")]),
                ],
            );
            run(&n, json!({ "reset_states": [{ "part": "U1", "pins": { "IO": state }, "supplies": ["+3V3"], "pull_up_ohm": 1e4, "pull_down_ohm": 1e4 }] }))["status"].clone()
        };
        // `other` repeats a net name on purpose: the parser joins them.
        assert_eq!(check_state("R1", "+5V", "Output low"), "unverified");
        assert_eq!(check_state("RN1", "+3V3", "Output low"), "unverified");
        assert_eq!(check_state("R1A", "+3V3", "Output low"), "fail");
        assert_eq!(check_state("R1", "NEXT", "Output low"), "nothing_checked", "a series resistor pulls nothing");
        assert_eq!(check_state("R1", "+12V_AUX", "Output low"), "unverified", "a supply by its name");
        // A percentage where a share belongs would pass anything.
        let shares = json!({ "reset_states": [{ "part": "U1", "pins": { "BOOT": "Input with PU" }, "supplies": ["+1V8"], "pull_up_ohm": 1e4, "pull_down_ohm": 1e4, "low_max": 30, "high_min": 70 }] });
        assert_eq!(run(&design("10k"), shares)["status"], "fail");
        // Tied to the wrong rail.
        let tied = netlist(&[("U1", "CPU", false)], &[("+3V3", &[("U1", "1", "A", "output")]), ("GND", &[("U1", "2", "B", "output")])]);
        let rule = |pins: Value| json!({ "reset_states": [{ "part": "U1", "pins": pins, "supplies": ["+3V3"], "pull_up_ohm": 1, "pull_down_ohm": 1 }] });
        assert_eq!(run(&tied, rule(json!({ "A": "Output low", "B": "Output high" })))["failed"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_state_given_by_name_replaces_the_tables() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.csv"), "n,s\n3,Input with PD\n").unwrap();
        let rules: Rules = serde_json::from_value(json!({ "reset_states": [{ "part": "U1", "table": "p.csv", "number_column": "n", "state_column": "s",
            "pins": { "BOOT": "Output high" }, "supplies": ["+1V8"], "pull_up_ohm": 12000, "pull_down_ohm": 13000 }] })).unwrap();
        let reply = check(&design("10k"), &rules, dir.path()).unwrap();
        assert_eq!((&reply["status"], &reply["passed"]), (&json!("pass"), &json!(1)), "{reply}");
    }

    #[test]
    fn the_rest_of_a_wanted_value_counts_too() {
        let status = |fitted: &'static str, wanted: &str| {
            let n = netlist(&[("C1", fitted, false)], &[("A", &[two("C1", "1")]), ("GND", &[two("C1", "2")])]);
            run(&n, json!({ "parts_between": [{ "from": "A", "to": "GND", "value": wanted }] }))["status"].clone()
        };
        assert_eq!(status("10uF 6.3V", "10uF 25V"), "fail");
        assert_eq!(status("10uF 50V", "10uF 25V"), "pass");
        assert_eq!(status("10uF", "10uF 25V"), "unverified");
        assert_eq!(status("10uF Y5V", "10uF X7R"), "unverified");
        assert_eq!(status("10uF 25V X7R", "10 uF X7R"), "pass");
        assert_eq!(status("10uF DNP", "10uF"), "unverified");
        assert_eq!(status("104", "100nF"), "unverified");
        assert_eq!(status("10uF +/-20%", "10uF 10%"), "fail");
        assert_eq!(status("10uF +/-5%", "10uF ±10%"), "pass");
        assert_eq!(status("10uF 5 %", "10uF 10%"), "pass");
        assert_eq!(status("1uF 1kV", "1uF 50V"), "pass");
    }

    #[test]
    fn every_capacitor_on_a_limited_rail_is_counted_or_named() {
        let status = |r: &'static str, value: &'static str, third: Option<Pin>| {
            let mut ground = vec![two("C1", "2"), two(r, "2")];
            ground.extend(third);
            let n = netlist(&[("C1", "4.7uF", false), (r, value, false)], &[("V", &[two("C1", "1"), two(r, "1")]), ("GND", &ground)]);
            run(&n, json!({ "rails": { "V": { "max_uf": 10 } } }))["status"].clone()
        };
        assert_eq!(status("CIN1", "22uF", None), "fail");
        assert_eq!(status("C2A", "22uF", None), "fail");
        assert_eq!(status("CIN1", "22u", None), "unverified");
        assert_eq!(status("C2", "1uF", Some(two("C2", "3"))), "unverified");
        assert_eq!(status("U7", "LDO", None), "pass");
    }

    #[test]
    fn a_part_not_fitted_does_not_satisfy_only_parts() {
        let reply = run(&design("10k"), json!({ "only_parts": [{ "net": "BOOT", "parts": ["U1", "R1", "R2"] }], "parts_between": [{ "from": "BOOT", "to": "+1V8", "value": "10k", "count": 0 }] }));
        assert_eq!(reply["failed"].as_array().unwrap().len(), 2, "{reply}");
    }

    #[test]
    fn a_reset_table_is_read_beside_the_rules_and_a_missing_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.csv"), "ball,state\n3,Input with PD\n1,\n").unwrap();
        let rules = |table: &str| -> Rules {
            serde_json::from_value(json!({ "reset_states": [{ "part": "U1", "table": table, "number_column": "ball", "state_column": "state",
                "supplies": ["+1V8"], "pull_up_ohm": 12000, "pull_down_ohm": 13000 }] }))
            .unwrap()
        };
        let read = check(&design("10k"), &rules("p.csv"), dir.path()).unwrap();
        assert!(read["failed"][0]["detail"].as_str().unwrap().contains("0.57"), "{read}");
        let missing = check(&design("10k"), &rules("q.csv"), dir.path()).unwrap();
        assert!(missing["failed"][0]["detail"].as_str().unwrap().contains("cannot read"), "{missing}");
    }

    #[test]
    fn an_unreadable_capacitor_leaves_the_limit_open_unless_already_broken() {
        let rail = |rule: Value| {
            let n = netlist(
                &[("C1", "10uF", false), ("C2", "bulk", false)],
                &[("+5V", &[two("C1", "1"), two("C2", "1")]), ("GND", &[two("C1", "2"), two("C2", "2")])],
            );
            run(&n, json!({ "rails": { "+5V": rule } }))["status"].clone()
        };
        assert_eq!(rail(json!({ "max_uf": 20 })), "unverified");
        assert_eq!(rail(json!({ "max_uf": 5 })), "fail");
        assert_eq!(rail(json!({ "min_uf": 20 })), "unverified");
        assert_eq!(rail(json!({ "min_uf": 10 })), "pass");
    }

    #[test]
    fn a_rail_driven_by_a_logic_output_is_explained() {
        let design = |kind: &'static str| {
            netlist(
                &[("U1", "TPS2561", false), ("U2", "HUB", false)],
                &[("VBUS1", &[("U1", "9", "OUT1", kind), ("U2", "3", "VIN", "power_in")])],
            )
        };
        let undriven = ["Symbol U2 Pin 3 [VIN, Power input, Line]"];
        let flagged = ["Symbol #FLG01 Pin 1 [, Power output, Line]", "Symbol U1 Pin 9 [OUT1, Output, Line]"];
        let cause = pin_type_cause(&design("output"), NOT_DRIVEN, &undriven).unwrap();
        assert!(cause.contains("U1.9") && cause.contains("power_out"), "{cause}");
        assert!(pin_type_cause(&design("output"), PIN_CONFLICT, &flagged).is_some());
        // Other wiring, another conflict, or words that are not KiCad's.
        assert_eq!(pin_type_cause(&design("passive"), NOT_DRIVEN, &undriven), None);
        assert_eq!(pin_type_cause(&design("output"), PIN_CONFLICT, &undriven), None);
        assert_eq!(pin_type_cause(&design("output"), NOT_DRIVEN, &["Symbole U2 broche 3"]), None);
    }
}
