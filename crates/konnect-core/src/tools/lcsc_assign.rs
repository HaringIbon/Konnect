//! Assign JLCPCB/LCSC part numbers to schematic symbols and check the ones
//! already assigned, against the local JLCPCB database.
//!
//! Passive values are normalised to the spelling LCSC descriptions use
//! (`100n` → `100nF`, `4k7` → `4.7kΩ`), and ratings written in the value
//! (`100n 16V X7R 10%`) become filters. Everything else is matched by
//! manufacturer part number (an `MPN` field, else the value). What could not
//! be checked is listed per group, so the caller knows what to verify.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use konnect_schematic_editor as cse;
use serde_json::{json, Value};

use super::integration::{
    query_alternative_candidates, rank_alternatives, resolve_db_path, row_to_part_json,
    AlternativeCandidate, AlternativePolicy,
};
use super::lcsc_packages;
use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tool;
use crate::tools::{get_path, ToolContext, ToolDef};

/// Field names that already hold an LCSC number; the first present wins.
/// One list for this tool, `model_fit` and the export's check (review E-L3:
/// three lists had drifted apart). The JLCPCB BOM export reads `LCSC`, so a
/// number found under another name is copied into `LCSC` when written.
pub(crate) const LCSC_FIELDS: [&str; 6] = ["LCSC", "LCSC Part #", "LCSC Part", "LCSC#", "JLCPCB Part #", "JLC"];
/// The symbol field that records a person's confirmation of an LCSC number
/// the tool could not fully check (review E-M4): `C123 | by: … | why: …`.
pub(crate) const CONFIRM_FIELD: &str = "LCSC_Confirmed";
/// Boards at most (review E-L5: `references × boards` must not overflow).
const MAX_BOARDS: u64 = 1_000_000;
const MPN_FIELDS: [&str; 4] = ["MPN", "Manufacturer_Part_Number", "MFR_Part", "Part Number"];

pub fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "assign_lcsc_parts",
        "Give every in-BOM, non-DNP schematic symbol an LCSC part number from the local JLCPCB \
         database, and check the numbers already there (exists, stock for the order, package \
         against the footprint). Passive values are normalised (100n → 100nF, 4k7 → 4.7kΩ); \
         ratings in the value (16V, X7R, 1%) are enforced; other parts match by MPN field or \
         value. Ranks Basic before Extended, then price and stock. Each line lists what was \
         compared (checked) and what could not be (unchecked: e.g. no LCSC package known for the \
         footprint, or no MPN to identify the part); a line with anything unchecked has status \
         'unchecked' and ready_to_order is false until a person checks it and records that with \
         confirm. Dry run by default; with dry_run=false the numbers (and confirmations) are \
         written to each symbol's LCSC (and LCSC_Confirmed) field in one atomic write per sheet.",
        json!({
            "type": "object",
            "properties": {
                "schematic": { "type": "string", "description": "Path to the .kicad_sch file" },
                "boards": { "type": "integer", "minimum": 1, "maximum": 1000000, "default": 5, "description": "Boards to be assembled; stock must cover quantity × boards" },
                "parts": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Explicit choices, reference → LCSC number (e.g. {\"J1\": \"C165948\"}); checked, not searched. Each reference gets its own choice, also inside one BOM line" },
                "confirm": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "reference": { "type": "string", "description": "The symbol reference, e.g. J1" },
                            "lcsc": { "type": "string", "description": "The LCSC number confirmed (must be the reference's number)" },
                            "by": { "type": "string", "description": "Who checked it" },
                            "why": { "type": "string", "description": "What was checked, e.g. 'datasheet: HRO TYPE-C-31-M-12, footprint pads match'" }
                        },
                        "required": ["reference", "lcsc", "by", "why"],
                        "additionalProperties": false
                    },
                    "description": "A person's confirmation per reference of a number the tool could not fully check (unchecked package or identity) or whose package/value/MPN comparison disagrees. Recorded in the symbol's LCSC_Confirmed field (dry_run=false); it clears only that number, and export_manufacturing_package honours it"
                },
                "prefer_basic": { "type": "boolean", "default": true },
                "overwrite": { "type": "boolean", "default": false, "description": "Replace LCSC numbers that are already present and pass their checks" },
                "dry_run": { "type": "boolean", "default": true },
                "db_path": { "type": "string" }
            },
            "required": ["schematic"]
        }),
        |args, ctx| async move { handle_assign(args, ctx).await }
    )]
}

// ─── Values ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Capacitor,
    Resistor,
    Inductor,
    Other,
}

fn kind_of(reference: &str) -> Kind {
    let prefix: String = reference.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    match prefix.as_str() {
        "C" => Kind::Capacitor,
        "R" | "RN" => Kind::Resistor,
        "L" => Kind::Inductor,
        _ => Kind::Other,
    }
}

fn multiplier(c: char) -> Option<f64> {
    Some(match c {
        'p' => 1e-12,
        'n' => 1e-9,
        'u' | 'µ' | 'μ' => 1e-6,
        'm' => 1e-3,
        'k' | 'K' => 1e3,
        'M' => 1e6,
        'G' => 1e9,
        'R' | 'r' => 1.0,
        _ => return None,
    })
}

/// Parse an engineering value such as `100n`, `0.1uF`, `4k7`, `2R2`, `10K`,
/// `1M`, `100`, `10mH`, `4.7µF` into base units. The unit letter is
/// optional; `kind` decides what a trailing `F`/`H`/`Ω` may be.
fn parse_value(token: &str, kind: Kind) -> Option<f64> {
    let mut t = token.trim().to_string();
    for unit in ["ohms", "ohm", "Ohm", "Ω", "Ω"] {
        if let Some(stripped) = t.strip_suffix(unit) {
            t = stripped.to_string();
        }
    }
    let unit = match kind {
        Kind::Capacitor => Some('F'),
        Kind::Inductor => Some('H'),
        _ => None,
    };
    if let Some(u) = unit {
        if let Some(stripped) = t.strip_suffix(u) {
            t = stripped.to_string();
        }
    }
    if t.is_empty() {
        return None;
    }
    let chars: Vec<char> = t.chars().collect();
    let letter_positions: Vec<usize> = chars
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.is_ascii_digit() && **c != '.')
        .map(|(i, _)| i)
        .collect();
    match letter_positions.as_slice() {
        [] => t.parse::<f64>().ok(),
        [i] => {
            let m = multiplier(chars[*i])?;
            // `R` and the mutiplier letters stand for the decimal point.
            let head: String = chars[..*i].iter().collect();
            let tail: String = chars[*i + 1..].iter().collect();
            if head.is_empty() && tail.is_empty() {
                return None;
            }
            if !tail.is_empty() && head.contains('.') {
                return None;
            }
            let number = if tail.is_empty() {
                head.parse::<f64>().ok()?
            } else {
                format!("{}.{}", if head.is_empty() { "0" } else { &head }, tail).parse::<f64>().ok()?
            };
            Some(number * m)
        }
        _ => None,
    }
}

fn trim_number(x: f64) -> String {
    let s = format!("{:.3}", (x * 1000.0).round() / 1000.0);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_string()
}

/// The spellings LCSC descriptions use for a value, best first: the
/// engineering-prefix form (`100nF`, `4.7kΩ`) and, for capacitors and
/// inductors, the next smaller prefix (`1000pF` as well as `1nF`).
fn lcsc_spellings(value: f64, kind: Kind) -> Vec<String> {
    let (prefixes, unit): (&[(&str, f64)], &str) = match kind {
        Kind::Capacitor => (&[("p", 1e-12), ("n", 1e-9), ("u", 1e-6), ("m", 1e-3)], "F"),
        Kind::Inductor => (&[("n", 1e-9), ("u", 1e-6), ("m", 1e-3), ("", 1.0)], "H"),
        Kind::Resistor => (&[("m", 1e-3), ("", 1.0), ("k", 1e3), ("M", 1e6), ("G", 1e9)], "Ω"),
        Kind::Other => return Vec::new(),
    };
    if value == 0.0 {
        return vec![format!("0{unit}")];
    }
    let mut best = None;
    for (index, (_, scale)) in prefixes.iter().enumerate() {
        let mantissa = value / scale;
        if (0.9995..999.5).contains(&mantissa) {
            best = Some(index);
        }
    }
    let Some(best) = best else { return Vec::new() };
    let spell = |index: usize| {
        let (prefix, scale) = prefixes[index];
        format!("{}{prefix}{unit}", trim_number(value / scale))
    };
    let mut out = vec![spell(best)];
    if kind != Kind::Resistor && best > 0 && value / prefixes[best - 1].1 < 1e5 {
        out.push(spell(best - 1));
    }
    out
}

/// Ratings written into a value after the value itself.
#[derive(Debug, Default, Clone, PartialEq)]
struct Ratings {
    min_voltage: Option<f64>,
    dielectric: Option<String>,
    max_tolerance_pct: Option<f64>,
    min_power_w: Option<f64>,
}

fn parse_ratings(tokens: &[&str]) -> (Ratings, Vec<String>) {
    let mut ratings = Ratings::default();
    let mut unknown = Vec::new();
    for token in tokens {
        let upper = token.to_ascii_uppercase();
        if let Some(v) = upper.strip_suffix('V').and_then(|n| n.parse::<f64>().ok()) {
            ratings.min_voltage = Some(v);
        } else if ["X7R", "X5R", "C0G", "NP0", "X7S", "X6S", "Y5V", "X8R"].contains(&upper.as_str()) {
            ratings.dielectric = Some(if upper == "NP0" { "C0G".into() } else { upper });
        } else if let Some(p) = upper.trim_start_matches('±').strip_suffix('%').and_then(|n| n.parse::<f64>().ok()) {
            ratings.max_tolerance_pct = Some(p);
        } else if let Some(w) = upper.strip_suffix("MW").and_then(|n| n.parse::<f64>().ok()) {
            ratings.min_power_w = Some(w / 1000.0);
        } else if let Some(w) = upper.strip_suffix('W').and_then(|n| {
            n.split_once('/')
                .and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?))
                .or_else(|| n.parse::<f64>().ok())
        }) {
            ratings.min_power_w = Some(w);
        } else {
            unknown.push(token.to_string());
        }
    }
    (ratings, unknown)
}

/// Numbers in a description followed by `suffix` (`50V`, `100mW`, `±10%`).
fn numbers_before(description: &str, suffix: &str) -> Vec<f64> {
    let mut out = Vec::new();
    for word in description.split(|c: char| c.is_whitespace() || c == ',') {
        let word = word.trim_start_matches('±');
        if let Some(n) = word.strip_suffix(suffix) {
            if let Ok(v) = n.parse::<f64>() {
                out.push(v);
            }
        }
    }
    out
}

/// Whether a part's description satisfies the ratings. `None` means the
/// description does not state the rating, so it was not checked.
fn rating_failures(description: &str, ratings: &Ratings) -> Vec<String> {
    let mut failures = Vec::new();
    if let Some(min) = ratings.min_voltage {
        let volts = numbers_before(description, "V");
        if !volts.iter().any(|v| *v >= min) {
            failures.push(format!("voltage < {min} V or not stated"));
        }
    }
    if let Some(d) = &ratings.dielectric {
        let has = description.to_ascii_uppercase().contains(d.as_str())
            || (d == "C0G" && description.to_ascii_uppercase().contains("NP0"));
        if !has {
            failures.push(format!("dielectric not {d}"));
        }
    }
    if let Some(max) = ratings.max_tolerance_pct {
        let tol = numbers_before(description, "%");
        if !tol.iter().any(|t| *t <= max) {
            failures.push(format!("tolerance > {max}% or not stated"));
        }
    }
    if let Some(min) = ratings.min_power_w {
        let mw = numbers_before(description, "mW");
        let w = numbers_before(description, "W");
        if !mw.iter().any(|p| p / 1000.0 >= min) && !w.iter().any(|p| *p >= min) {
            failures.push(format!("power < {min} W or not stated"));
        }
    }
    failures
}

// ─── Schematic ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Line {
    references: Vec<String>,
    value: String,
    footprint: String,
    mpn: Option<String>,
    lcsc: Option<(String, String)>,
    /// The `LCSC_Confirmed` record (`C123 | by: … | why: …`), from the
    /// symbols or from this call's `confirm`.
    confirmed: Option<String>,
}

/// A person's confirmation of one LCSC number (review E-M4).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Confirmation {
    pub lcsc: String,
    pub by: String,
    pub why: String,
}

impl Confirmation {
    pub(crate) fn field_text(&self) -> String {
        format!("{} | by: {} | why: {}", self.lcsc, self.by, self.why)
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (lcsc, rest) = text.split_once(" | by: ")?;
        let (by, why) = rest.split_once(" | why: ")?;
        let c = Confirmation { lcsc: lcsc.trim().to_string(), by: by.trim().to_string(), why: why.trim().to_string() };
        (!c.lcsc.is_empty() && !c.by.is_empty() && !c.why.is_empty()).then_some(c)
    }
}

/// One BOM line per (value, footprint, MPN, existing LCSC, confirmation);
/// multi-unit symbols count once.
fn bom_lines(sheets: &[(PathBuf, cse::Schematic)]) -> (Vec<Line>, Vec<String>, BTreeMap<String, PathBuf>) {
    let mut lines: BTreeMap<(String, String, String, String, String), Line> = BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut skipped = Vec::new();
    let mut file_of = BTreeMap::new();
    for (file, symbol) in sheets.iter().flat_map(|(f, sch)| sch.symbols.iter().map(move |s| (f, s))) {
        let Some(reference) = symbol.reference() else { continue };
        if reference.starts_with('#') || !seen.insert(reference.to_string()) {
            continue;
        }
        file_of.insert(reference.to_string(), file.clone());
        if !symbol.in_bom || symbol.dnp {
            skipped.push(reference.to_string());
            continue;
        }
        let value = symbol.value_str().unwrap_or("").trim().to_string();
        let footprint = symbol.footprint().unwrap_or("").trim().to_string();
        let mpn = MPN_FIELDS
            .iter()
            .find_map(|f| symbol.property(f).map(str::trim).filter(|v| !v.is_empty() && *v != "~"))
            .map(str::to_string);
        let lcsc = LCSC_FIELDS.iter().find_map(|f| {
            symbol
                .property(f)
                .map(str::trim)
                .filter(|v| !v.is_empty() && *v != "~")
                .map(|v| (f.to_string(), v.to_string()))
        });
        let confirmed = symbol.property(CONFIRM_FIELD).map(str::trim).filter(|v| !v.is_empty() && *v != "~").map(str::to_string);
        let key = (
            value.clone(),
            footprint.clone(),
            mpn.clone().unwrap_or_default(),
            lcsc.as_ref().map(|l| l.1.clone()).unwrap_or_default(),
            confirmed.clone().unwrap_or_default(),
        );
        lines
            .entry(key)
            .or_insert_with(|| Line { references: Vec::new(), value, footprint, mpn, lcsc, confirmed })
            .references
            .push(reference.to_string());
    }
    let mut lines: Vec<Line> = lines.into_values().collect();
    for line in &mut lines {
        line.references.sort_by_key(|r| natural(r));
    }
    lines.sort_by(|a, b| natural(&a.references[0]).cmp(&natural(&b.references[0])));
    (lines, skipped, file_of)
}

/// The root sheet and every sub-sheet file below it. A file placed more than
/// once holds per-instance references this tool does not rewrite, so it is
/// returned separately and left alone.
type Sheets = Vec<(PathBuf, cse::Schematic)>;

fn load_hierarchy(root: &Path) -> anyhow::Result<(Sheets, Vec<String>)> {
    let mut loaded: Sheets = Vec::new();
    let mut uses: BTreeMap<PathBuf, usize> = BTreeMap::new();
    let mut queue = vec![root.to_path_buf()];
    while let Some(path) = queue.pop() {
        let count = uses.entry(path.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            continue;
        }
        let sch = cse::Schematic::load(&path)?;
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        for sheet in sch.sheets.iter() {
            queue.push(dir.join(sheet.file()));
        }
        loaded.push((path, sch));
    }
    let multi: Vec<String> = uses.iter().filter(|(_, n)| **n > 1).map(|(p, _)| p.display().to_string()).collect();
    loaded.retain(|(p, _)| uses.get(p) == Some(&1));
    Ok((loaded, multi))
}

fn natural(reference: &str) -> (String, u64) {
    let prefix: String = reference.chars().take_while(|c| !c.is_ascii_digit()).collect();
    let number = reference[prefix.len()..].parse().unwrap_or(0);
    (prefix, number)
}

// ─── Database ──────────────────────────────────────────────────────────────

fn part_by_lcsc(db: &Path, lcsc: &str) -> anyhow::Result<Option<Value>> {
    let conn = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = conn.prepare(
        "SELECT LCSC, MFR_Part, Package, Manufacturer, Library_Type, Description, Datasheet, Price, Stock \
         FROM components WHERE LCSC = ?1 COLLATE NOCASE",
    )?;
    let mut rows = statement.query([lcsc])?;
    Ok(match rows.next()? {
        Some(row) => Some(row_to_part_json(row)?),
        None => None,
    })
}

fn parts_by_mpn(db: &Path, mpn: &str) -> anyhow::Result<Vec<AlternativeCandidate>> {
    let conn = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = conn.prepare(
        "SELECT LCSC, MFR_Part, Package, Manufacturer, Library_Type, Description, Datasheet, Price, Stock \
         FROM components WHERE MFR_Part = ?1 COLLATE NOCASE",
    )?;
    let rows = statement
        .query_map([mpn], |row| {
            Ok(AlternativeCandidate {
                part: row_to_part_json(row)?,
                lcsc_id: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                library_type: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                price: row.get::<_, Option<f64>>(7)?.unwrap_or(0.0),
                stock_count: row.get::<_, Option<i64>>(8)?.unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

// ─── Decisions ─────────────────────────────────────────────────────────────

struct Settings {
    db: PathBuf,
    boards: u64,
    prefer_basic: bool,
    overwrite: bool,
}

fn need(line: &Line, settings: &Settings) -> u64 {
    (line.references.len() as u64).saturating_mul(settings.boards).max(1)
}

/// Upper case, letters and digits only: `TPS7A20-33` and `tps7a2033` agree.
fn normalise_mpn(text: &str) -> String {
    text.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

/// How a symbol's part number compares with a part's MPN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MpnMatch {
    /// The same part number, character for character (punctuation and case
    /// aside; a lower-case `x` in the symbol's text, ST's `STM32F072C8Tx`,
    /// stands for any one character).
    Full,
    /// One is the start of the other, this many characters (at least 4).
    /// That is a family, not a part: `TPS7A20` starts `TPS7A2033PDBVR` and
    /// `TPS7A2018PDBVR` alike (review 2c-M1), so it identifies nothing.
    Prefix(usize),
    No,
}

fn mpn_match(symbol: &str, part: &str) -> MpnMatch {
    let wild: Vec<Option<char>> = symbol.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| if c == 'x' { None } else { Some(c.to_ascii_uppercase()) }).collect();
    let part: Vec<char> = normalise_mpn(part).chars().collect();
    let n = wild.len().min(part.len());
    if n < 4 || !wild[..n].iter().zip(&part[..n]).all(|(w, p)| w.is_none_or(|w| w == *p)) {
        MpnMatch::No
    } else if wild.len() == part.len() {
        MpnMatch::Full
    } else {
        MpnMatch::Prefix(n)
    }
}

/// What checking one LCSC number found (review E-M4).
#[derive(Debug, Default)]
struct NumberCheck {
    part: Option<Value>,
    /// Not a number, not in the database, too little stock: never cleared.
    hard: Vec<String>,
    /// A comparison that disagrees (package, value, MPN): a person may
    /// confirm the number anyway.
    mismatch: Vec<String>,
    /// What could not be compared, and what was compared instead.
    unchecked: Vec<String>,
    /// What was compared and agreed.
    checked: Vec<String>,
}

/// Check one chosen LCSC number: exists, stock, package against the
/// footprint, and the part's identity (MPN field, a part-number value, or a
/// passive's value in the description). What cannot be compared is said
/// per item, with what was compared (review E-M4: an unknown package used
/// to pass without a word).
fn check_number(lcsc: &str, line: &Line, settings: &Settings) -> anyhow::Result<NumberCheck> {
    let mut c = NumberCheck::default();
    if lcsc.len() < 2 || !lcsc.starts_with(['C', 'c']) || !lcsc[1..].chars().all(|c| c.is_ascii_digit()) {
        c.hard.push(format!("'{lcsc}' is not an LCSC number (C followed by digits)"));
        return Ok(c);
    }
    let Some(part) = part_by_lcsc(&settings.db, lcsc)? else {
        c.hard.push(format!("{lcsc} is not in the JLCPCB database"));
        return Ok(c);
    };
    let stock = part["stock"].as_i64().unwrap_or(0);
    if (stock.max(0) as u64) < need(line, settings) {
        c.hard.push(format!("stock {stock} < {} needed", need(line, settings)));
    }
    let package = part["package"].as_str().unwrap_or("").to_string();
    let part_mpn = part["mpn"].as_str().unwrap_or("").to_string();
    let description = part["description"].as_str().unwrap_or("").to_string();
    match lcsc_packages::lcsc_packages(&line.footprint) {
        Some(m) if m.packages.iter().any(|p| p.eq_ignore_ascii_case(&package)) => {
            c.checked.push(format!("package: the part's '{package}' is one LCSC uses for footprint '{}'", line.footprint));
        }
        Some(m) => c.mismatch.push(format!("package '{package}' does not match footprint '{}' (LCSC packages for it: {})", line.footprint, m.packages.join(", "))),
        None => c.unchecked.push(format!("package: no LCSC package is known for footprint '{}', so the part's package '{package}' was not compared with it", line.footprint)),
    }
    let kind = kind_of(&line.references[0]);
    let head = line.value.split_whitespace().next().unwrap_or("");
    let value_mpn = (kind == Kind::Other && !line.value.is_empty() && !line.value.contains(' ')).then_some(line.value.as_str());
    let family = |what: &str, text: &str, n: usize| {
        format!(
            "identity: the {what} '{text}' and the part's MPN '{part_mpn}' agree only in their first {n} characters; that names a family, not this part ({description}), so the part was not identified against the symbol"
        )
    };
    if let Some(mpn) = &line.mpn {
        match mpn_match(mpn, &part_mpn) {
            MpnMatch::Full => c.checked.push(format!("identity: the MPN field '{mpn}' is the part's MPN '{part_mpn}'")),
            MpnMatch::Prefix(n) => c.unchecked.push(family("MPN field", mpn, n)),
            MpnMatch::No => c.mismatch.push(format!("identity: the MPN field '{mpn}' is not the part's MPN '{part_mpn}' ({description})")),
        }
    } else if let Some(base) = (kind != Kind::Other).then(|| parse_value(head, kind)).flatten() {
        let spellings = lcsc_spellings(base, kind);
        if spellings.iter().any(|sp| description.contains(sp.as_str())) {
            c.checked.push(format!("identity: the value '{}' ({}) is in the part's description '{description}'", line.value, spellings.join(" or ")));
        } else {
            c.mismatch.push(format!("identity: the value '{}' ({}) is not in the part's description '{description}'", line.value, spellings.join(" or ")));
        }
    } else {
        match value_mpn.map(|v| (v, mpn_match(v, &part_mpn))) {
            Some((v, MpnMatch::Full)) => c.checked.push(format!("identity: the value '{v}' is the part's MPN '{part_mpn}'")),
            Some((v, MpnMatch::Prefix(n))) => c.unchecked.push(family("value", v, n)),
            _ => c.unchecked.push(format!(
                "identity: no MPN field, and the value '{}' is not the part's MPN '{part_mpn}', so the part ({}, '{description}') was not identified against the symbol",
                line.value,
                part["manufacturer"].as_str().unwrap_or("?")
            )),
        }
    }
    c.part = Some(part);
    Ok(c)
}

/// The status of a checked number, and what a confirmation cleared.
/// `explicit`: the caller or the database chose it (`rejected` on failure),
/// else an existing field (`problem`). `fresh`: the tool would write it
/// (`assign`), else it is already there (`ok`).
fn classify(c: &NumberCheck, lcsc: &str, confirmation: Option<&Confirmation>, explicit: bool, fresh: bool) -> (&'static str, Value) {
    let confirmed = confirmation.filter(|k| k.lcsc.eq_ignore_ascii_case(lcsc));
    let mut note = Value::Null;
    if let Some(k) = confirmation.filter(|k| !k.lcsc.eq_ignore_ascii_case(lcsc)) {
        note = json!({"not_applied": format!("the recorded confirmation is for {}, not {lcsc}", k.lcsc), "by": k.by, "why": k.why});
    }
    let failed = if explicit { "rejected" } else { "problem" };
    if !c.hard.is_empty() || (confirmed.is_none() && !c.mismatch.is_empty()) {
        return (failed, note);
    }
    if confirmed.is_none() && !c.unchecked.is_empty() {
        return ("unchecked", note);
    }
    if let Some(k) = confirmed {
        note = json!({"lcsc": k.lcsc, "by": k.by, "why": k.why, "cleared": c.mismatch.iter().chain(&c.unchecked).collect::<Vec<_>>()});
    }
    (if fresh { "assign" } else { "ok" }, note)
}

fn search(line: &Line, settings: &Settings) -> anyhow::Result<(Vec<AlternativeCandidate>, Value)> {
    let kind = kind_of(&line.references[0]);
    let policy = AlternativePolicy {
        min_stock_count: need(line, settings).max(100),
        prefer_basic: settings.prefer_basic,
        max_price: None,
        limit: 3,
    };
    let package_match = lcsc_packages::lcsc_packages(&line.footprint);
    let packages = package_match.as_ref().map(|m| m.packages.clone());

    // A part number names the part, whatever kind it is.
    let mpn = line.mpn.clone().or_else(|| {
        (kind == Kind::Other && !line.value.is_empty() && !line.value.contains(' ')).then(|| line.value.clone())
    });
    if let Some(mpn) = mpn {
        let mut found = parts_by_mpn(&settings.db, &mpn)?;
        let total = found.len();
        if let Some(packages) = &packages {
            found.retain(|c| packages.iter().any(|p| c.part["package"].as_str().is_some_and(|q| q.eq_ignore_ascii_case(p))));
        }
        let (ranked, counts) = rank_alternatives(found, &policy);
        return Ok((
            ranked,
            json!({ "method": "mpn", "mpn": mpn, "matched": total, "after_package_filter": counts.matched,
                    "below_stock": counts.below_min_stock,
                    "package_filter": packages }),
        ));
    }

    let mut tokens = line.value.split_whitespace();
    let head = tokens.next().unwrap_or("");
    let rest: Vec<&str> = tokens.collect();
    let Some(base) = parse_value(head, kind) else {
        return Ok((Vec::new(), json!({ "method": "none", "reason": format!("value '{}' is neither a passive value nor a part number; set an MPN field or pass parts", line.value) })));
    };
    let Some(packages) = packages else {
        return Ok((Vec::new(), json!({ "method": "none", "reason": format!("no LCSC package known for footprint '{}'", line.footprint) })));
    };
    let (ratings, unknown) = parse_ratings(&rest);
    let spellings = lcsc_spellings(base, kind);
    let mut candidates: Vec<AlternativeCandidate> = Vec::new();
    for spelling in &spellings {
        for c in query_alternative_candidates(&settings.db, spelling, &packages)? {
            if !candidates.iter().any(|k| k.lcsc_id == c.lcsc_id) {
                candidates.push(c);
            }
        }
    }
    // Keep only parts of the right kind: the value also appears in, say,
    // a capacitor-array or LED description.
    let kind_word = match kind {
        Kind::Resistor => Some("resistor"),
        Kind::Inductor => Some("induct"),
        _ => None,
    };
    let matched = candidates.len();
    candidates.retain(|c| {
        let d = c.part["description"].as_str().unwrap_or("").to_ascii_lowercase();
        kind_word.is_none_or(|w| d.contains(w) || matches!(kind, Kind::Inductor) && d.contains("inductor"))
    });
    let of_kind = candidates.len();
    candidates.retain(|c| rating_failures(c.part["description"].as_str().unwrap_or(""), &ratings).is_empty());
    let rated = candidates.len();
    let (ranked, counts) = rank_alternatives(candidates, &policy);
    let mut unchecked = Vec::new();
    match kind {
        Kind::Capacitor => {
            if ratings.min_voltage.is_none() {
                unchecked.push("voltage rating (write it in the value, e.g. '100n 16V')");
            }
            if ratings.dielectric.is_none() {
                unchecked.push("dielectric (and its DC-bias derating)");
            }
        }
        Kind::Resistor => {
            if ratings.min_power_w.is_none() {
                unchecked.push("power rating (write it in the value, e.g. '10k 1/10W')");
            }
        }
        Kind::Inductor => unchecked.push("saturation and rated current"),
        Kind::Other => {}
    }
    Ok((
        ranked,
        json!({
            "method": "value",
            "spellings": spellings,
            "packages": packages,
            "ratings": { "min_voltage": ratings.min_voltage, "dielectric": ratings.dielectric,
                         "max_tolerance_pct": ratings.max_tolerance_pct, "min_power_w": ratings.min_power_w },
            "ignored_value_words": unknown,
            "matched": matched, "of_kind": of_kind, "meeting_ratings": rated,
            "below_stock": counts.below_min_stock,
            "unchecked": unchecked,
        }),
    ))
}

fn decide(line: &Line, overrides: &BTreeMap<String, String>, settings: &Settings) -> anyhow::Result<Value> {
    let base = json!({ "references": line.references, "value": line.value, "footprint": line.footprint,
                       "quantity": line.references.len(), "needed": need(line, settings) });
    let with = |mut v: Value, extra: Value| {
        for (k, x) in extra.as_object().unwrap() {
            if !x.is_null() {
                v[k] = x.clone();
            }
        }
        v
    };
    let confirmation = line.confirmed.as_deref().and_then(Confirmation::parse);
    // Review E-M3: every reference of the line must carry the same explicit
    // choice (or none). The handler splits lines first, so this guards a
    // direct call: one reference's choice is never applied to another.
    let choices: std::collections::BTreeSet<Option<&String>> = line.references.iter().map(|r| overrides.get(r)).collect();
    if choices.len() > 1 {
        let listed: Vec<String> = line.references.iter().map(|r| format!("{r}: {}", overrides.get(r).map_or("none", String::as_str))).collect();
        return Ok(with(base, json!({ "status": "rejected", "source": "parts argument",
            "problems": [format!("the explicit choices differ inside one BOM line ({}); each reference must be decided on its own", listed.join(", "))] })));
    }
    let fields = |c: &NumberCheck| json!({ "checked": c.checked, "unchecked": c.unchecked,
        "problems": c.hard.iter().chain(&c.mismatch).collect::<Vec<_>>() });
    // An explicit choice for the line's references.
    if let Some(choice) = choices.into_iter().next().flatten() {
        let c = check_number(choice, line, settings)?;
        // Already written in the LCSC field: nothing to assign.
        let already = line.lcsc.as_ref().is_some_and(|(field, existing)| field == "LCSC" && existing.eq_ignore_ascii_case(choice));
        let (status, confirmed) = classify(&c, choice, confirmation.as_ref(), true, !already);
        let write = (!already && matches!(status, "assign" | "unchecked")).then(|| choice.clone());
        return Ok(with(with(base, json!({ "status": status, "source": "parts argument", "lcsc": choice, "part": c.part,
            "write": write, "confirmed": confirmed })), fields(&c)));
    }
    if let Some((field, existing)) = &line.lcsc {
        let c = check_number(existing, line, settings)?;
        // Review E-L3: the export reads only `LCSC`; a number under another
        // field name is copied there when written.
        let copy = field != "LCSC";
        let (status, confirmed) = classify(&c, existing, confirmation.as_ref(), false, copy);
        let source = if copy { format!("existing {field} field (copied to LCSC: the JLCPCB BOM export reads that field)") } else { format!("existing {field} field") };
        let write = (copy && matches!(status, "assign" | "unchecked")).then(|| existing.clone());
        match status {
            "problem" => {
                let (ranked, search) = search(line, settings)?;
                let suggestion = ranked.first().map(|c| c.part.clone());
                return Ok(with(with(base, json!({ "status": "problem", "source": source,
                    "lcsc": existing, "part": c.part, "suggestion": suggestion, "search": search, "confirmed": confirmed })), fields(&c)));
            }
            _ if status == "unchecked" || !settings.overwrite || copy => {
                return Ok(with(with(base, json!({ "status": status, "source": source, "lcsc": existing, "part": c.part, "write": write, "confirmed": confirmed })), fields(&c)));
            }
            _ => {}
        }
    }
    let (ranked, search) = search(line, settings)?;
    match ranked.split_first() {
        Some((best, others)) => {
            // The database's pick is checked like any other number, so its
            // line says what was compared too.
            let c = check_number(&best.lcsc_id, line, settings)?;
            let (status, confirmed) = classify(&c, &best.lcsc_id, confirmation.as_ref(), true, true);
            let write = matches!(status, "assign" | "unchecked").then(|| best.lcsc_id.clone());
            Ok(with(with(base, json!({
                "status": status, "source": "database", "lcsc": best.lcsc_id, "part": best.part,
                "alternatives": others.iter().map(|c| json!({"lcsc": c.lcsc_id, "library_type": c.library_type, "stock": c.stock_count, "price": c.price})).collect::<Vec<_>>(),
                "search": search, "write": write, "confirmed": confirmed })), fields(&c)))
        }
        None => Ok(with(base, json!({ "status": "unresolved", "search": search }))),
    }
}

/// Review E-M3: split each BOM line so every part holds one explicit choice
/// (or none) and one new confirmation (or none); a confirmation from this
/// call replaces the recorded one for its references.
fn split_lines(lines: Vec<Line>, overrides: &BTreeMap<String, String>, confirm: &BTreeMap<String, Confirmation>) -> Vec<(Line, bool)> {
    let mut out = Vec::new();
    for line in lines {
        let mut parts: BTreeMap<(Option<String>, Option<String>), Vec<String>> = BTreeMap::new();
        for r in &line.references {
            parts.entry((overrides.get(r).cloned(), confirm.get(r).map(Confirmation::field_text))).or_default().push(r.clone());
        }
        for ((_, new_confirmation), references) in parts {
            let mut part = line.clone();
            part.references = references;
            let fresh = new_confirmation.is_some();
            if let Some(text) = new_confirmation {
                part.confirmed = Some(text);
            }
            out.push((part, fresh));
        }
    }
    out.sort_by(|a, b| natural(&a.0.references[0]).cmp(&natural(&b.0.references[0])));
    out
}

/// The `confirm` argument, `[{reference, lcsc, by, why}]`: reference →
/// confirmation, each field present, one entry per reference.
fn parse_confirm(args: &Value) -> Result<BTreeMap<String, Confirmation>, String> {
    let mut out = BTreeMap::new();
    match args.get("confirm") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for v in items {
                let Some(reference) = v["reference"].as_str().map(str::trim).filter(|r| !r.is_empty()) else {
                    return Err("each entry needs a reference".into());
                };
                if out.contains_key(reference) {
                    return Err(format!("{reference} is confirmed twice"));
                }
                let field = |k: &str| v[k].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                let (Some(lcsc), Some(by), Some(why)) = (field("lcsc"), field("by"), field("why")) else {
                    return Err(format!("{reference}: lcsc, by and why are all required"));
                };
                if !lcsc.starts_with(['C', 'c']) || lcsc.len() < 2 || !lcsc[1..].chars().all(|c| c.is_ascii_digit()) {
                    return Err(format!("{reference}: '{lcsc}' is not an LCSC number"));
                }
                if by.contains('|') {
                    return Err(format!("{reference}: 'by' may not contain '|'"));
                }
                out.insert(reference.to_string(), Confirmation { lcsc: lcsc.to_ascii_uppercase(), by, why });
            }
        }
        Some(_) => return Err("must be an array of {reference, lcsc, by, why}".into()),
    }
    Ok(out)
}

/// The sourcing state of every in-BOM, non-DNP symbol of a schematic, as
/// assign_lcsc_parts decides it with no arguments (review E-M4: the export
/// uses this instead of a format check). `boards` sets the stock needed.
pub(crate) struct Sourcing {
    /// Reference → its line's decision (`status`, `lcsc`, `checked`,
    /// `unchecked`, `problems`, `confirmed`).
    pub by_reference: BTreeMap<String, Value>,
    /// Sheet files placed more than once: their symbols were not looked at.
    pub sheets_not_scanned: Vec<String>,
}

pub(crate) fn sourcing(schematic: &Path, db: &Path, boards: u64) -> anyhow::Result<Sourcing> {
    let settings = Settings { db: db.to_path_buf(), boards: boards.clamp(1, MAX_BOARDS), prefer_basic: true, overwrite: false };
    let (sheets, multi) = load_hierarchy(schematic)?;
    let (lines, _, _) = bom_lines(&sheets);
    let mut by_reference = BTreeMap::new();
    for line in &lines {
        let d = decide(line, &BTreeMap::new(), &settings)?;
        for r in &line.references {
            by_reference.insert(r.clone(), d.clone());
        }
    }
    Ok(Sourcing { by_reference, sheets_not_scanned: multi })
}

async fn handle_assign(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let mut db_args = args.clone();
    if let Some(p) = args["db_path"].as_str() {
        db_args["output_path"] = json!(p);
    }
    let db = resolve_db_path(&db_args, ctx);
    if !db.exists() {
        return Ok(CallToolResult::error("JLCPCB database not found. Run download_jlcpcb_database first."));
    }
    let overrides: BTreeMap<String, String> = match args.get("parts") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(Value::Object(map)) => map
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.trim().to_string())))
            .collect(),
        Some(_) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::InvalidArgument { field: "parts".into(), reason: "must be an object".into() },
                "parts must map references to LCSC numbers",
            ))
        }
    };
    let confirm = match parse_confirm(args) {
        Ok(c) => c,
        Err(reason) => {
            return Ok(CallToolResult::error_kind(ToolErrorKind::InvalidArgument { field: "confirm".into(), reason: reason.clone() }, format!("confirm: {reason}")));
        }
    };
    let boards = args["boards"].as_u64().unwrap_or(5);
    if !(1..=MAX_BOARDS).contains(&boards) {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument { field: "boards".into(), reason: format!("must be between 1 and {MAX_BOARDS}") },
            format!("boards must be between 1 and {MAX_BOARDS}"),
        ));
    }
    let settings = Settings {
        db,
        boards,
        prefer_basic: args["prefer_basic"].as_bool().unwrap_or(true),
        overwrite: args["overwrite"].as_bool().unwrap_or(false),
    };
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);

    let path = sch_path.clone();
    let (decisions, skipped, multi, file_of, scanned) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let (sheets, multi) = load_hierarchy(&path)?;
        let scanned: Vec<String> = sheets.iter().map(|(p, _)| p.display().to_string()).collect();
        let (lines, skipped, file_of) = bom_lines(&sheets);
        let decisions = split_lines(lines, &overrides, &confirm)
            .iter()
            .map(|(line, fresh)| {
                let mut d = decide(line, &overrides, &settings)?;
                // A confirmation from this call is recorded when written.
                if *fresh {
                    d["record_confirmation"] = json!(line.confirmed);
                }
                Ok(d)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok((decisions, skipped, multi, file_of, scanned))
    })
    .await??;

    let count = |status: &str| decisions.iter().filter(|d| d["status"] == status).count();
    let extended: std::collections::BTreeSet<String> = decisions
        .iter()
        .filter(|d| matches!(d["status"].as_str(), Some("assign" | "ok" | "unchecked")))
        .filter(|d| d["part"]["library_type"] == "Extended")
        .filter_map(|d| d["lcsc"].as_str().map(str::to_string))
        .collect();
    // Review E-M4: what is written is said per line (`write`, and
    // `record_confirmation`), unchecked explicit and database choices
    // included (the line says they are unchecked; ready_to_order stays
    // false until confirmed).
    let edits: Vec<Value> = decisions
        .iter()
        .flat_map(|d| {
            let mut fields = serde_json::Map::new();
            if let Some(lcsc) = d["write"].as_str() {
                fields.insert("LCSC".into(), json!(lcsc));
            }
            if let Some(text) = d["record_confirmation"].as_str() {
                fields.insert(CONFIRM_FIELD.into(), json!(text));
            }
            let refs = if fields.is_empty() { Vec::new() } else { d["references"].as_array().cloned().unwrap_or_default() };
            refs.into_iter().map(move |r| json!({ "reference": r, "fields": fields.clone() }))
        })
        .collect();
    let mut body = json!({
        "dry_run": dry_run,
        "schematic": sch_path,
        "summary": {
            "lines": decisions.len(), "assign": count("assign"), "ok": count("ok"),
            "problem": count("problem"), "rejected": count("rejected"), "unresolved": count("unresolved"),
            "unchecked": count("unchecked"), "extended_parts": extended.len(),
        },
        "extended_parts": extended,
        "extended_note": "JLCPCB charges a one-off loading fee per unique Extended part; Basic and Preferred parts have none. Prefer a Basic equivalent where the design allows.",
        "lines": decisions,
        "not_in_bom": skipped,
        "sheets_scanned": scanned,
        "sheets_not_scanned": multi,
        "sheets_note": "A sheet file placed more than once keeps per-instance references; assign those parts by hand.",
        // Review E-M4, E-L4: nothing unchecked, and every sheet looked at.
        "ready_to_order": count("problem") + count("rejected") + count("unresolved") + count("unchecked") == 0 && multi.is_empty(),
        "ready_note": "ready_to_order needs every line assign or ok (an unchecked line becomes ok once a person confirms its number with confirm) and every sheet scanned",
    });
    if !dry_run && !edits.is_empty() {
        // One atomic write per sheet file.
        let mut by_file: BTreeMap<PathBuf, Vec<Value>> = BTreeMap::new();
        for edit in edits {
            let reference = edit["reference"].as_str().unwrap_or("");
            let file = file_of.get(reference).cloned().unwrap_or_else(|| sch_path.clone());
            by_file.entry(file).or_default().push(edit);
        }
        let mut written = Vec::new();
        for (file, edits) in by_file {
            let count = edits.len();
            let result = super::sch_batch::handle_batch_edit(
                &json!({ "schematic": file, "create_missing": true, "edits": edits }),
                ctx,
            )
            .await?;
            if result.is_error {
                // Earlier sheets were written; say which before failing.
                return Ok(CallToolResult::error(format!(
                    "assign_lcsc_parts wrote {} and then failed on {}: {:?}",
                    serde_json::to_string(&written).unwrap_or_default(),
                    file.display(),
                    result.content.first()
                )));
            }
            written.push(json!({ "file": file, "symbols": count }));
        }
        body["written"] = json!(written);
    }
    Ok(CallToolResult::json(&body))
}

#[cfg(test)]
#[path = "review_e_lcsc_tests.rs"]
mod review_e_lcsc_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_parse_in_every_common_spelling() {
        let cases = [
            ("100n", Kind::Capacitor, 100e-9),
            ("100nF", Kind::Capacitor, 100e-9),
            ("0.1u", Kind::Capacitor, 100e-9),
            ("0.1µF", Kind::Capacitor, 100e-9),
            ("4u7", Kind::Capacitor, 4.7e-6),
            ("10p", Kind::Capacitor, 10e-12),
            ("4k7", Kind::Resistor, 4700.0),
            ("4.7k", Kind::Resistor, 4700.0),
            ("10K", Kind::Resistor, 10_000.0),
            ("5.1kΩ", Kind::Resistor, 5100.0),
            ("2R2", Kind::Resistor, 2.2),
            ("0R", Kind::Resistor, 0.0),
            ("100", Kind::Resistor, 100.0),
            ("1M", Kind::Resistor, 1e6),
            ("10uH", Kind::Inductor, 10e-6),
        ];
        for (text, kind, want) in cases {
            let got = parse_value(text, kind).unwrap_or_else(|| panic!("{text}"));
            assert!((got - want).abs() <= want.abs() * 1e-9, "{text}: {got} vs {want}");
        }
        for bad in ["", "STM32F072", "4k7k", "1.2k3", "k"] {
            assert!(parse_value(bad, Kind::Resistor).is_none(), "{bad}");
        }
    }

    #[test]
    fn spellings_match_lcsc_descriptions() {
        assert_eq!(lcsc_spellings(100e-9, Kind::Capacitor), ["100nF"]);
        assert_eq!(lcsc_spellings(4.7e-6, Kind::Capacitor), ["4.7uF", "4700nF"]);
        assert_eq!(lcsc_spellings(1e-9, Kind::Capacitor), ["1nF", "1000pF"]);
        assert_eq!(lcsc_spellings(10e-12, Kind::Capacitor), ["10pF"]);
        assert_eq!(lcsc_spellings(4700.0, Kind::Resistor), ["4.7kΩ"]);
        assert_eq!(lcsc_spellings(5100.0, Kind::Resistor), ["5.1kΩ"]);
        assert_eq!(lcsc_spellings(0.0, Kind::Resistor), ["0Ω"]);
        assert_eq!(lcsc_spellings(1e6, Kind::Resistor), ["1MΩ"]);
    }

    #[test]
    fn ratings_filter_on_the_description() {
        let (r, unknown) = parse_ratings(&["16V", "X7R", "10%", "foo"]);
        assert_eq!(unknown, ["foo"]);
        assert!(rating_failures("100nF 50V X7R ±10%", &r).is_empty());
        assert_eq!(rating_failures("100nF 10V X5R ±10%", &r).len(), 2);
        assert_eq!(rating_failures("100nF X7R ±20%", &r).len(), 2, "unstated voltage fails closed");
        let (p, _) = parse_ratings(&["1/4W"]);
        assert_eq!(p.min_power_w, Some(0.25));
        assert!(rating_failures("-55℃~+155℃ 250mW 10kΩ", &p).is_empty());
        assert!(!rating_failures("-55℃~+155℃ 100mW 10kΩ", &p).is_empty());
    }

    fn seed(dir: &Path) -> PathBuf {
        let db = dir.join("jlc.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE components (LCSC TEXT, MFR_Part TEXT, Package TEXT, Manufacturer TEXT, Library_Type TEXT, Description TEXT, Datasheet TEXT, Price REAL, Stock INTEGER, Category TEXT);
             INSERT INTO components VALUES
              ('C14663','CC0603KRX7R9BB104','0603','YAGEO','Basic','100nF 50V X7R ±10%','',0.001,34000000,''),
              ('C30926','0603B104K500NT','0603','FH','Extended','100nF 50V X7R ±10%','',0.0009,5000000,''),
              ('C1591','CL10B104KO8NNNC','0603','SAMSUNG','Basic','100nF 16V X7R ±10%','',0.0008,9000000,''),
              ('C25804','0603WAF1002T5E','0603','UNI-ROYAL','Basic','-55℃~+155℃ 100mW 10kΩ 75V Thick Film Resistor ±1% ±100ppm/℃','',0.0005,42000000,''),
              ('C99999','CAP-ARRAY-10K','0603','X','Basic','10kΩ capacitor array ±1%','',0.0001,90000000,''),
              ('C81720','STM32F072CBT6','LQFP-48(7x7)','ST','Extended','ARM MCU','',3.2,4000,''),
              ('C165948','TYPE-C-31-M-12','SMD','HRO','Extended','USB-C 16P','',0.2,200000,''),
              ('C12345','LOWSTOCK','0603','X','Basic','100nF 50V X7R ±10%','',0.0001,3,'');",
        )
        .unwrap();
        db
    }

    fn line(refs: &[&str], value: &str, footprint: &str) -> Line {
        Line { references: refs.iter().map(|s| s.to_string()).collect(), value: value.into(), footprint: footprint.into(), mpn: None, lcsc: None, confirmed: None }
    }

    #[test]
    fn decisions_against_a_seeded_database() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings { db: seed(dir.path()), boards: 5, prefer_basic: true, overwrite: false };
        let none = BTreeMap::new();
        let d = |l: &Line, o: &BTreeMap<String, String>| decide(l, o, &settings).unwrap();

        // 100n → 100nF; Basic beats the cheaper Extended; 16V part is cheapest Basic.
        let caps = d(&line(&["C1", "C2"], "100n", "Capacitor_SMD:C_0603_1608Metric"), &none);
        assert_eq!(caps["status"], "assign");
        assert_eq!(caps["lcsc"], "C1591");
        // A 25 V requirement excludes the 16 V part.
        let rated = d(&line(&["C3"], "100n 25V", "Capacitor_SMD:C_0603_1608Metric"), &none);
        assert_eq!(rated["lcsc"], "C14663");
        // Resistor: the capacitor-array row with the same value is not a resistor.
        let res = d(&line(&["R1"], "10k", "Resistor_SMD:R_0603_1608Metric"), &none);
        assert_eq!(res["lcsc"], "C25804");
        // MPN by value, package checked through the footprint.
        let mcu = d(&line(&["U1"], "STM32F072CBT6", "Package_QFP:LQFP-48_7x7mm_P0.5mm"), &none);
        assert_eq!(mcu["lcsc"], "C81720");
        // Stock for 5 boards × 1 = 5 > 3: the existing number is a problem.
        let mut low = line(&["C9"], "100n", "Capacitor_SMD:C_0603_1608Metric");
        low.lcsc = Some(("LCSC".into(), "C12345".into()));
        let low = d(&low, &none);
        assert_eq!(low["status"], "problem");
        assert_eq!(low["suggestion"]["lcsc"], "C1591");
        // An explicit choice is checked, not searched; a wrong package is rejected.
        let mut o = BTreeMap::new();
        o.insert("C4".to_string(), "C25804".to_string());
        let wrong = d(&line(&["C4"], "100n", "Capacitor_SMD:C_0402_1005Metric"), &o);
        assert_eq!(wrong["status"], "rejected");
        // Unknown footprint and not a part number: unresolved with a reason.
        let j = d(&line(&["J1"], "USB_C_Receptacle", "Connector_USB:USB_C_Receptacle_HRO_TYPE-C-31-M-12"), &none);
        assert_eq!(j["status"], "unresolved");
        let mut o = BTreeMap::new();
        o.insert("J1".to_string(), "C165948".to_string());
        // Review E-M4: neither its package (footprint unknown to the table)
        // nor its identity (no MPN, the value is not a part number) can be
        // compared: unchecked, saying what was compared, still written.
        let j = d(&line(&["J1"], "USB_C_Receptacle", "Connector_USB:USB_C_Receptacle_HRO_TYPE-C-31-M-12"), &o);
        assert_eq!(j["status"], "unchecked");
        assert_eq!(j["write"], "C165948");
        let unchecked = j["unchecked"].to_string();
        assert!(unchecked.contains("package: no LCSC package is known") && unchecked.contains("'SMD'") && unchecked.contains("identity: no MPN field"), "{unchecked}");
        // A person's confirmation of that number clears it.
        let mut confirmed = line(&["J1"], "USB_C_Receptacle", "Connector_USB:USB_C_Receptacle_HRO_TYPE-C-31-M-12");
        confirmed.confirmed = Some("C165948 | by: tester | why: datasheet checked".into());
        let j = d(&confirmed, &o);
        assert_eq!(j["status"], "assign");
        assert_eq!(j["confirmed"]["by"], "tester");
        let mut written = confirmed.clone();
        written.lcsc = Some(("LCSC".into(), "C165948".into()));
        assert_eq!(d(&written, &o)["status"], "ok", "an explicit choice already written is not re-assigned");
        assert!(d(&written, &o)["write"].is_null());
    }
}

#[cfg(test)]
mod fix2c_tests {
    //! Review fixes 2c: E-M3 (one choice per reference), E-M4 (unchecked
    //! said per part, identity compared, confirmations), E-L3, E-L4, E-L5.
    use super::*;

    fn seed(dir: &Path) -> PathBuf {
        let db = dir.join("jlc.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE components (LCSC TEXT, MFR_Part TEXT, Package TEXT, Manufacturer TEXT, Library_Type TEXT, Description TEXT, Datasheet TEXT, Price REAL, Stock INTEGER, Category TEXT);
             INSERT INTO components VALUES
              ('C14663','CC0603KRX7R9BB104','0603','YAGEO','Basic','100nF 50V X7R ±10%','',0.001,34000000,''),
              ('C1591','CL10B104KO8NNNC','0603','SAMSUNG','Basic','100nF 16V X7R ±10%','',0.0008,9000000,''),
              ('C25804','0603WAF1002T5E','0603','UNI-ROYAL','Basic','-55℃~+155℃ 100mW 10kΩ 75V Thick Film Resistor ±1% ±100ppm/℃','',0.0005,42000000,''),
              ('C81720','STM32F072CBT6','LQFP-48(7x7)','ST','Extended','ARM MCU','',3.2,4000,''),
              ('C2040','RP2040','LQFP-48(7x7)','Raspberry Pi','Extended','RP2040 MCU','',0.7,90000,''),
              ('C165948','TYPE-C-31-M-12','SMD','HRO','Extended','USB-C 16P','',0.2,200000,'');",
        )
        .unwrap();
        db
    }

    fn settings(dir: &Path) -> Settings {
        Settings { db: seed(dir), boards: 1, prefer_basic: true, overwrite: false }
    }

    fn line(refs: &[&str], value: &str, footprint: &str) -> Line {
        Line { references: refs.iter().map(|s| s.to_string()).collect(), value: value.into(), footprint: footprint.into(), mpn: None, lcsc: None, confirmed: None }
    }

    const C0603: &str = "Capacitor_SMD:C_0603_1608Metric";

    /// E-M3: each reference of one BOM line keeps its own explicit choice,
    /// and one reference's choice never reaches another.
    #[test]
    fn each_reference_keeps_its_own_explicit_choice() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(dir.path());
        let both: BTreeMap<String, String> = [("C1".into(), "C14663".into()), ("C2".into(), "C1591".into())].into();
        let parts = split_lines(vec![line(&["C1", "C2", "C3"], "100n", C0603)], &both, &BTreeMap::new());
        assert_eq!(parts.len(), 3);
        let got: Vec<(Vec<String>, String)> = parts.iter().map(|(l, _)| { let d = decide(l, &both, &s).unwrap(); (l.references.clone(), d["lcsc"].as_str().unwrap().to_string()) }).collect();
        assert_eq!(got[0], (vec!["C1".to_string()], "C14663".to_string()));
        assert_eq!(got[1], (vec!["C2".to_string()], "C1591".to_string()));
        // C3 has no choice: decided on its own (the database's Basic pick).
        assert_eq!(got[2].0, vec!["C3".to_string()]);
        // Only C1 chosen: C2 does not get C1's number.
        let one: BTreeMap<String, String> = [("C1".into(), "C14663".into())].into();
        let parts = split_lines(vec![line(&["C1", "C2"], "100n", C0603)], &one, &BTreeMap::new());
        let c2 = parts.iter().find(|(l, _)| l.references == ["C2"]).unwrap();
        assert_eq!(decide(&c2.0, &one, &s).unwrap()["source"], "database");
    }

    /// E-M4: a wrong number whose package happens to match is caught by its
    /// value or MPN; a match is said.
    #[test]
    fn the_part_is_identified_by_value_or_mpn() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(dir.path());
        let pick = |l: &Line, n: &str| decide(l, &[(l.references[0].clone(), n.to_string())].into(), &s).unwrap();
        // A 10 kΩ resistor's number on a 100 nF capacitor in 0603.
        let d = pick(&line(&["C1"], "100n", C0603), "C25804");
        assert_eq!(d["status"], "rejected", "{d:#}");
        assert!(d["problems"].to_string().contains("the value '100n' (100nF) is not in the part's description"), "{d:#}");
        let d = pick(&line(&["C1"], "100n", C0603), "C14663");
        assert_eq!(d["status"], "assign");
        assert!(d["checked"].to_string().contains("package: the part's '0603'") && d["checked"].to_string().contains("identity: the value '100n'"), "{d:#}");
        // An existing number with a typo is a problem, not ok.
        let mut typo = line(&["C2"], "100n", C0603);
        typo.lcsc = Some(("LCSC".into(), "C25804".into()));
        assert_eq!(decide(&typo, &BTreeMap::new(), &s).unwrap()["status"], "problem");
        // MPN field: another part's number is refused; a suffix or ST's x is fine.
        let mut mcu = line(&["U1"], "MCU", "Package_QFP:LQFP-48_7x7mm_P0.5mm");
        mcu.mpn = Some("STM32F072CBT6".into());
        assert_eq!(pick(&mcu, "C2040")["status"], "rejected");
        assert_eq!(pick(&mcu, "C81720")["status"], "assign");
        let st = line(&["U1"], "STM32F072CBTx", "Package_QFP:LQFP-48_7x7mm_P0.5mm");
        assert_eq!(pick(&st, "C81720")["status"], "assign");
        assert_eq!(pick(&st, "C2040")["status"], "unchecked", "a value that is not the part's MPN does not identify it");
        // Review 2c-M1: a prefix is a family, not the part.
        assert_eq!(mpn_match("LAN8742A", "LAN8742A-CZ-TR"), MpnMatch::Prefix(8));
        assert_eq!(mpn_match("TPS7A2033PDBVR", "TPS7A20"), MpnMatch::Prefix(7));
        assert_eq!(mpn_match("lan8742a-cz-tr", "LAN8742A-CZ-TR"), MpnMatch::Full);
        assert_eq!(mpn_match("STM32F072CBTx", "STM32F072CBT6"), MpnMatch::Full);
        assert_eq!(mpn_match("AB", "AB"), MpnMatch::No);
        assert_eq!(mpn_match("RP2040", "STM32"), MpnMatch::No);
        let mut family = line(&["U1"], "MCU", "Package_QFP:LQFP-48_7x7mm_P0.5mm");
        family.mpn = Some("STM32F072".into());
        let picked = pick(&family, "C81720");
        assert_eq!(picked["status"], "unchecked", "{picked}");
        assert!(picked.to_string().contains("first 9 characters"), "{picked}");
    }

    /// E-M4: the reviewer's case (a capacitor's number on a USB-C line):
    /// unchecked, with what was compared; a confirmation clears only its
    /// own number, and never a hard failure.
    #[test]
    fn unchecked_parts_say_what_was_compared_and_confirmations_clear_only_their_number() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(dir.path());
        let usb = || line(&["J1"], "USB_C", "Connector_USB:USB_C_Receptacle_HRO_TYPE-C-31-M-12");
        let o: BTreeMap<String, String> = [("J1".into(), "C14663".into())].into();
        let d = decide(&usb(), &o, &s).unwrap();
        assert_eq!(d["status"], "unchecked");
        assert!(d["unchecked"].to_string().contains("the part's package '0603' was not compared"), "{d:#}");
        assert!(d["unchecked"].to_string().contains("YAGEO, '100nF 50V X7R ±10%'"), "{d:#}");
        let mut other = usb();
        other.confirmed = Some("C165948 | by: tester | why: datasheet".into());
        let d = decide(&other, &o, &s).unwrap();
        assert_eq!(d["status"], "unchecked", "a confirmation of another number does not apply");
        assert!(d["confirmed"]["not_applied"].as_str().unwrap().contains("C165948, not C14663"));
        let mut gone = usb();
        gone.confirmed = Some("C999 | by: tester | why: trust me".into());
        assert_eq!(decide(&gone, &[("J1".into(), "C999".into())].into(), &s).unwrap()["status"], "rejected", "not in the database: never cleared");
        assert_eq!(Confirmation::parse("C1 | by: a b | why: c | d"), Some(Confirmation { lcsc: "C1".into(), by: "a b".into(), why: "c | d".into() }));
        assert_eq!(Confirmation::parse("C1 | by:  | why: c"), None);
        let c = Confirmation { lcsc: "C5".into(), by: "x".into(), why: "y".into() };
        assert_eq!(Confirmation::parse(&c.field_text()), Some(c));
        assert!(parse_confirm(&json!({"confirm": [{"reference": "J1", "lcsc": "C1", "by": "x"}]})).is_err());
        assert!(parse_confirm(&json!({"confirm": [{"reference": "J1", "lcsc": "1", "by": "x", "why": "y"}]})).is_err());
        assert!(parse_confirm(&json!({"confirm": [{"lcsc": "C1", "by": "x", "why": "y"}]})).is_err());
        assert!(parse_confirm(&json!({"confirm": [{"reference": "J1", "lcsc": "C1", "by": "x", "why": "y"}, {"reference": "J1", "lcsc": "C2", "by": "x", "why": "y"}]})).is_err());
        assert!(parse_confirm(&json!({"confirm": [{"reference": "J1", "lcsc": "c7", "by": "x", "why": "y"}]})).unwrap()["J1"].lcsc == "C7");
    }

    fn symbol(reference: &str, value: &str, footprint: &str, fields: &[(&str, &str)], n: usize) -> String {
        // Laid out as KiCad writes it, one item per line.
        let extra: String = fields.iter().map(|(k, v)| format!("\t\t(property \"{k}\" \"{v}\"\n\t\t\t(at 0 0 0)\n\t\t\t(hide yes)\n\t\t\t(effects\n\t\t\t\t(font\n\t\t\t\t\t(size 1.27 1.27)\n\t\t\t\t)\n\t\t\t)\n\t\t)\n")).collect();
        format!(
            "\t(symbol\n\t\t(lib_id \"Device:R\")\n\t\t(at {} 50 0)\n\t\t(unit 1)\n\t\t(exclude_from_sim no)\n\t\t(in_bom yes)\n\t\t(on_board yes)\n\t\t(uuid \"aaaaaaaa-bbbb-cccc-dddd-{n:012}\")\n\t\t(property \"Reference\" \"{reference}\"\n\t\t\t(at 0 0 0)\n\t\t\t(effects\n\t\t\t\t(font\n\t\t\t\t\t(size 1.27 1.27)\n\t\t\t\t)\n\t\t\t)\n\t\t)\n\t\t(property \"Value\" \"{value}\"\n\t\t\t(at 0 0 0)\n\t\t\t(effects\n\t\t\t\t(font\n\t\t\t\t\t(size 1.27 1.27)\n\t\t\t\t)\n\t\t\t)\n\t\t)\n\t\t(property \"Footprint\" \"{footprint}\"\n\t\t\t(at 0 0 0)\n\t\t\t(hide yes)\n\t\t\t(effects\n\t\t\t\t(font\n\t\t\t\t\t(size 1.27 1.27)\n\t\t\t\t)\n\t\t\t)\n\t\t)\n{extra}\t\t(instances\n\t\t\t(project \"\"\n\t\t\t\t(path \"/\"\n\t\t\t\t\t(reference \"{reference}\")\n\t\t\t\t\t(unit 1)\n\t\t\t\t)\n\t\t\t)\n\t\t)\n\t)\n",
            20 * n
        )
    }

    fn schematic(symbols: &[String]) -> String {
        format!("(kicad_sch (version 20240108) (generator \"test\") (uuid \"12345678-1234-1234-1234-123456789abc\") (paper \"A4\") (lib_symbols (symbol \"Device:R\" (in_bom yes) (on_board yes) (property \"Reference\" \"R\" (at 0 0 0) (effects (font (size 1.27 1.27)))) (property \"Value\" \"R\" (at 0 0 0) (effects (font (size 1.27 1.27)))) (symbol \"Device:R_0_1\" (pin passive line (at 0 3.81 270) (length 1.27) (name \"~\" (effects (font (size 1.27 1.27)))) (number \"1\" (effects (font (size 1.27 1.27))))))))\n{})\n", symbols.join(""))
    }

    async fn call(h: &crate::mcp::handler::McpHandler, args: Value) -> Value {
        let r = h.handle_message(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "assign_lcsc_parts", "arguments": args}})).await.unwrap().result.unwrap();
        assert_ne!(r["isError"], true, "{r}");
        serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    /// Through the tool: an unchecked part keeps ready_to_order false; a
    /// confirmation is written to the symbol and cleared by it afterwards,
    /// also for the export's shared check; a number in another field name is
    /// copied to LCSC (E-L3); boards is bounded (E-L5).
    #[tokio::test]
    async fn through_the_tool_a_confirmation_is_recorded_and_honoured() {
        let dir = tempfile::tempdir().unwrap();
        let db = seed(dir.path());
        let sch = dir.path().join("t.kicad_sch");
        std::fs::write(&sch, schematic(&[
            symbol("C1", "100n", C0603, &[("LCSC Part #", "C14663")], 1),
            symbol("J1", "USB_C", "Connector_USB:USB_C_Receptacle_HRO_TYPE-C-31-M-12", &[], 2),
        ])).unwrap();
        let h = crate::mcp::handler::McpHandler::new(crate::tools::ServerConfig {
            kicad_cli: String::new(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None,
            jlcpcb_db_path: Some(db.clone()), auto_load_toolsets: false, eager_toolsets: true,
        }).await.unwrap();
        let a = call(&h, json!({"schematic": sch, "parts": {"J1": "C165948"}})).await;
        assert_eq!(a["ready_to_order"], false, "{a:#}");
        assert_eq!(a["summary"]["unchecked"], 1);
        let c1 = a["lines"].as_array().unwrap().iter().find(|l| l["references"][0] == "C1").unwrap();
        assert_eq!(c1["status"], "assign", "a number under 'LCSC Part #' is copied to LCSC: {c1:#}");
        assert_eq!(c1["write"], "C14663");
        // Confirm J1 and write.
        let w = call(&h, json!({"schematic": sch, "parts": {"J1": "C165948"}, "dry_run": false,
            "confirm": [{"reference": "J1", "lcsc": "C165948", "by": "tester", "why": "HRO TYPE-C-31-M-12 datasheet, pads match"}]})).await;
        assert_eq!(w["ready_to_order"], true, "{w:#}");
        let text = std::fs::read_to_string(&sch).unwrap();
        assert!(text.contains("C165948 | by: tester | why: HRO TYPE-C-31-M-12 datasheet, pads match"), "the confirmation is recorded in the symbol: {w:#} {text}");
        // Afterwards, with no arguments, J1 is ok by its recorded confirmation.
        let again = call(&h, json!({"schematic": sch})).await;
        assert_eq!(again["ready_to_order"], true, "{again:#}");
        let j1 = again["lines"].as_array().unwrap().iter().find(|l| l["references"][0] == "J1").unwrap();
        assert_eq!(j1["status"], "ok");
        assert_eq!(j1["confirmed"]["by"], "tester");
        // The export's check reads the same.
        let src = sourcing(&sch, &db, 1).unwrap();
        assert_eq!(src.by_reference["J1"]["status"], "ok");
        assert_eq!(src.by_reference["C1"]["status"], "ok");
        // E-L5: boards is bounded (the schema, and the handler itself).
        let r = h.handle_message(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "assign_lcsc_parts", "arguments": {"schematic": sch, "boards": u64::MAX}}})).await.unwrap().result.unwrap();
        assert_eq!(r["isError"], true, "{r}");
        let ctx = ToolContext::new(
            crate::tools::ServerConfig { kicad_cli: String::new(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None,
                jlcpcb_db_path: Some(db.clone()), auto_load_toolsets: false, eager_toolsets: false },
            std::sync::Arc::new(crate::router::ToolRouter::new()),
        );
        let direct = handle_assign(&json!({"schematic": sch, "boards": MAX_BOARDS + 1}), &ctx).await.unwrap();
        assert!(direct.is_error, "{direct:?}");
        assert!(!handle_assign(&json!({"schematic": sch, "boards": MAX_BOARDS}), &ctx).await.unwrap().is_error);
    }

    /// E-L4: a sheet placed more than once is not looked at, so the
    /// schematic is not ready to order.
    #[tokio::test]
    async fn an_unscanned_sheet_keeps_ready_to_order_false() {
        let dir = tempfile::tempdir().unwrap();
        let db = seed(dir.path());
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        // A root that holds only two placements of one sheet: nothing else
        // could make it not ready.
        let sheet = |n: u32| format!(
            "\t(sheet\n\t\t(at {x} 68.58)\n\t\t(size 40.64 5.08)\n\t\t(fields_autoplaced yes)\n\t\t(stroke\n\t\t\t(width 0.1524)\n\t\t\t(type solid)\n\t\t)\n\t\t(fill\n\t\t\t(color 0 0 0 0.0000)\n\t\t)\n\t\t(uuid \"28f12a69-adb8-432e-b16f-23450e62f64{n}\")\n\t\t(property \"Sheetname\" \"CH{n}\"\n\t\t\t(at {x} 67.8684 0)\n\t\t\t(effects\n\t\t\t\t(font\n\t\t\t\t\t(size 1.27 1.27)\n\t\t\t\t)\n\t\t\t\t(justify left bottom)\n\t\t\t)\n\t\t)\n\t\t(property \"Sheetfile\" \"channel_strip.kicad_sch\"\n\t\t\t(at {x} 74.2446 0)\n\t\t\t(effects\n\t\t\t\t(font\n\t\t\t\t\t(size 1.27 1.27)\n\t\t\t\t)\n\t\t\t\t(justify left top)\n\t\t\t)\n\t\t)\n\t\t(instances\n\t\t\t(project \"m\"\n\t\t\t\t(path \"/203cc2bf-f6fc-43f5-9a16-6804dfef98e8\"\n\t\t\t\t\t(page \"{n}\")\n\t\t\t\t)\n\t\t\t)\n\t\t)\n\t)\n",
            x = 20 * n
        );
        let sch = dir.path().join("mixer.kicad_sch");
        std::fs::write(&sch, format!("(kicad_sch\n\t(version 20250114)\n\t(generator \"eeschema\")\n\t(uuid \"203cc2bf-f6fc-43f5-9a16-6804dfef98e8\")\n\t(paper \"A4\")\n\t(lib_symbols)\n{}{})\n", sheet(2), sheet(3))).unwrap();
        std::fs::copy(fixtures.join("multichannel_channel_strip.kicad_sch"), dir.path().join("channel_strip.kicad_sch")).unwrap();
        let ctx = ToolContext::new(
            crate::tools::ServerConfig { kicad_cli: String::new(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None,
                jlcpcb_db_path: Some(db.clone()), auto_load_toolsets: false, eager_toolsets: false },
            std::sync::Arc::new(crate::router::ToolRouter::new()),
        );
        let r = handle_assign(&json!({"schematic": sch}), &ctx).await.unwrap();
        let text = match r.content.first() { Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(), other => panic!("{other:?}") };
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body["ready_to_order"], false, "{body:#}");
        assert_eq!(body["lines"].as_array().map(Vec::len), Some(0), "only the sheet keeps it from ready: {body:#}");
        assert!(text.contains("channel_strip.kicad_sch"), "{body:#}");
        assert_eq!(sourcing(&sch, &db, 1).unwrap().sheets_not_scanned.len(), 1);
    }
}
