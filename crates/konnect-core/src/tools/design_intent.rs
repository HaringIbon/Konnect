//! Design intent: what the design must do, stored per project in
//! `<project>.intent.json`, turned into KiCad rules, and checked on the board.
//!
//! DRC can only say "no rule broken". Intent says what was meant: this pair
//! is 90 Ω and matched within 1 mm, this rail carries 0.5 A and may drop
//! 100 mV, this capacitor sits within 2 mm of that pin. The calculators in
//! `eecalc` turn intent into numbers; `apply_design_intent` writes them into
//! net classes and `.kicad_dru` rules so KiCad's own DRC enforces what it
//! can; `check_design_intent` measures the rest on the board.
//!
//! All five tools are for the AI's own decisions: results are compact JSON
//! with the method, assumptions and limits behind every number.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::board_source::{self, BoardRead, BoardSource};
use crate::tools::eecalc::{self, LineGeometry};
use crate::tools::copper_path::CopperField;
use crate::tools::fanout::{copper_pads, outlines_meet, point_in_polygon, polygon_distance, sample_arc, BoardOutline, CopperPad};
use crate::tools::layer_stack::{width_bounds, LayerStack, LayerWidth};
use crate::tools::{ToolContext, ToolDef};
use anyhow::{bail, Context};
use konnect_sexp::SexpNode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::path::{Path, PathBuf};

pub const INTENT_SCHEMA: u32 = 1;
const RULE_PREFIX: &str = "intent: ";
const ROLES: &[&str] = &["signal", "diff_pair", "power", "clock", "sensitive", "plane"];
const STANDARDS: &[&str] = &["usb2_fs", "usb2_hs", "ethernet_100base_tx", "ethernet_1000base_t", "rmii"];
const TIE_KINDS: &[&str] = &["crystal", "core_regulator_cap", "decoupling"];
/// Layout skew budget as a fraction of the 10–90 % rise time. Johnson (EDN
/// 2004-01-22, "Common Mode Analysis of Skew"): a skew of 20 % of tr makes a
/// common-mode component of 10 %; Johnson (EDN 2002-04-18, "Your Layout is
/// Skewed"): an unspecified driver already has ≥ 10 % — so the layout gets the
/// other half.
pub(crate) const EDGE_SKEW_FRACTION: f64 = 0.1;
/// Default allowed temperature rise for current widths, °C (KiCad's calculator default).
const DEFAULT_RISE_C: f64 = 10.0;

/// Published defaults for an interface: (value, source) per field.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StandardDefaults {
    pub pair: bool,
    pub impedance_ohm: Option<(f64, &'static str)>,
    pub tolerance_pct: Option<(f64, &'static str)>,
    pub max_skew_mm: Option<(f64, &'static str)>,
    pub max_length_mm: Option<(f64, &'static str)>,
    pub rise_time_ns: Option<(f64, &'static str)>,
}

const TI_USB2: &str = "TI SPRAAR7J (2023) Table A-1: USB2.0 pair 81–99 Ω, skew within any USB2.0 pair ≤ 50 mil [docdb ti-spraar7j]";
const TI_PHY: &str = "TI SNLA387 (2021) Ethernet PHY PCB Design Layout Checklist: MDI < 2 in, 100 Ω ±10 %, matched within 50 mil (10/100M) or 20 mil (1G) [docdb ti-snla387-ethernet-phy-layout]";

pub(crate) fn standard_defaults(name: &str) -> Option<StandardDefaults> {
    // TI's 50 mil is a high-speed (480 Mb/s) layout number. A full-speed
    // pair (4 ns edges) gets its skew from the edge-rate rule instead, which
    // is tens of millimetres: applying 1.27 mm there fails good layouts.
    let usb = |rise: (f64, &'static str), skew: Option<(f64, &'static str)>| StandardDefaults {
        pair: true,
        impedance_ohm: Some((90.0, TI_USB2)),
        tolerance_pct: Some((10.0, TI_USB2)),
        max_skew_mm: skew,
        max_length_mm: None,
        rise_time_ns: Some(rise),
    };
    Some(match name {
        "usb2_hs" => usb((0.5, "USB 2.0 spec §7.1.2.2: high-speed rise time ≥ 500 ps (not re-read: usb.org blocked from this host)"), Some((1.27, TI_USB2))),
        "usb2_fs" => usb((4.0, "USB 2.0 full-speed rise time 4–20 ns, as tabulated in STM32H563 DS14258 USB FS characteristics [docdb st-ds14258-stm32h563]"), None),
        "ethernet_100base_tx" => StandardDefaults {
            pair: true,
            impedance_ohm: Some((100.0, TI_PHY)),
            tolerance_pct: Some((10.0, TI_PHY)),
            max_skew_mm: Some((1.27, TI_PHY)),
            max_length_mm: Some((50.8, TI_PHY)),
            rise_time_ns: Some((3.0, "LAN8742A datasheet 100BASE-TX TRF 3.0–5.0 ns [docdb microchip-lan8742a-ds]")),
        },
        "ethernet_1000base_t" => StandardDefaults {
            pair: true,
            impedance_ohm: Some((100.0, TI_PHY)),
            tolerance_pct: Some((10.0, TI_PHY)),
            max_skew_mm: Some((0.508, TI_PHY)),
            max_length_mm: Some((50.8, TI_PHY)),
            rise_time_ns: None,
        },
        "rmii" => StandardDefaults {
            pair: false,
            impedance_ohm: None,
            tolerance_pct: None,
            max_skew_mm: None,
            max_length_mm: Some((152.4, "RMII/MII traces < 6 in: TI SNLA079D §5.2 and SNLA387; LAN8742 routing checklist (REF_CLK < 6.0 in, matched 0.10 in) [docdb ti-snla079d-phyter-layout, microchip-lan8742-routing-checklist]")),
            rise_time_ns: None,
        },
        _ => return None,
    })
}

// ─── Schema ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DesignIntent {
    #[serde(default = "schema_version")]
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stackup: Option<Stackup>,
    /// Copper layers planned as reference planes (e.g. `In1.Cu`), so the
    /// impedance rules can be made before the plane pours are drawn. Layers
    /// holding a pour of a `plane` net count as well.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plane_layers: Vec<String>,
    #[serde(default)]
    pub nets: BTreeMap<String, NetIntent>,
    #[serde(default)]
    pub ties: Vec<Tie>,
    /// Longest connecting trace from an SMD pad on a plane net to its via to
    /// the plane, mm, for every plane net without its own
    /// `max_plane_stub_mm`. Default: [`plane_stub_limit`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_plane_stub_mm: Option<f64>,
    /// SMD pads or plane nets that deliberately do not drop straight to their
    /// plane (AGND/DGND separation, star ground, a datasheet's own layout).
    /// The `plane_connection` check reports them as `excepted`, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plane_exceptions: Vec<PlaneException>,
    /// Pins whose nets may be reassigned to improve routability (Pass 29):
    /// `suggest_pin_swaps` and `apply_pin_swaps` move nets only inside these
    /// groups, each declared with its source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub swap_groups: Vec<SwapGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Review R3-M2: the planning clearance. `"dru"` (default): the larger
    /// of the class clearance and the `.kicad_dru`'s board-wide spacing
    /// floor; `"class"`: the class clearance (the DRC and fab gates are the
    /// backstop).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clearance_floor: Option<String>,
}

/// The kinds of [`SwapGroup`].
pub(crate) const SWAP_KINDS: &[&str] = &["gpio", "connector", "peripheral", "esd_channels"];

/// Review E-H1: the most channels an `esd_channels` group may have. Eight
/// covers 8-line TVS arrays; the search over their orders is bounded in
/// `pin_swap::groups::resolve_esd` whatever the count.
pub(crate) const MAX_ESD_CHANNELS: usize = 8;

/// A set of interchangeable pins of one part (Pass 29), declared with its
/// source, as Altium's swap groups are declared on the part
/// (`altium-pin-pair-part-swapping`):
/// - `gpio` / `connector`: every net on one of `pads` may move to any other
///   of `pads`; a listed pad with no net (a no-connect, KiCad's
///   `unconnected-(…)`) is a free target. Unlisted pads never change.
/// - `peripheral`: the nets in `signals` (net → the MCU signal it needs, e.g.
///   `USART1_TX`) move together to pads that carry those signals in ST's open
///   pin data (`pin_data`), all on one instance from `instances` (default:
///   the instance the signals name).
/// - `esd_channels`: the channels (pads that move together, e.g. `["1","6"]`
///   for a USBLC6-2 I/O line) may be permuted; `reversible` lets the two
///   ends of a channel trade places (one node inside the part).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SwapGroup {
    pub id: String,
    pub kind: String,
    pub part: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pads: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub signals: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instances: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_data: Option<PinDataFiles>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reversible: bool,
    /// The logic level of the group's nets, volts (Pass 29 review, M4): a
    /// net leaves a 5 V-tolerant (FT) pin for one that is not only when this
    /// says the signal is at most 3.6 V.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_level_v: Option<f64>,
    /// A device whose pin rules Konnect knows: `nRF52840` (low-frequency-only
    /// pins, nRF52840 PS §4.1 Table 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Nets slow enough for low-frequency-only pins (LEDs, resets, IRQs);
    /// every other net of the group stays off them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slow_nets: Vec<String>,
    /// Pads whose protection (oscillator, debug, USB function) is waived, each
    /// with its source, e.g. PF0/PF1 with no crystal fitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_pads: Vec<AllowedPad>,
    pub source: String,
}

/// A protected pin the user declared usable, with why.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AllowedPad {
    pub pad: String,
    pub source: String,
}

/// Devices whose pin rules Konnect models.
pub(crate) const SWAP_DEVICES: &[&str] = &["nRF52840"];

/// ST open pin data files for a `peripheral` group, relative to the project
/// directory or absolute: the MCU XML (`mcu/<RefName>.xml`: pin names and
/// signals) and the GPIO IP XML (`mcu/IP/GPIO-…_Modes.xml`: alternate-function
/// numbers; optional, without it no AF number is reported).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PinDataFiles {
    pub mcu: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpio: Option<String>,
    /// The datasheet's text (e.g. the doc DB's `text/st-ds9826-stm32f072xb.txt`):
    /// its pin table gives each pin's I/O structure (FT, FTf, TTa, …), which
    /// the open pin data lacks. Without it, 5 V tolerance is not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datasheet: Option<String>,
}

impl SwapGroup {
    /// Schema-level validation (no board needed).
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("an id is required".into());
        }
        if self.source.trim().is_empty() {
            return Err("a source is required (datasheet section, pin data file, or the user's decision)".into());
        }
        if !SWAP_KINDS.contains(&self.kind.as_str()) {
            return Err(format!("kind must be one of {SWAP_KINDS:?}"));
        }
        self.validate_common()?;
        if self.part.trim().is_empty() || self.part.contains('.') {
            return Err(format!("part '{}' must be a reference such as U1", self.part));
        }
        let distinct = |v: &[String]| v.iter().collect::<BTreeSet<_>>().len() == v.len();
        match self.kind.as_str() {
            "gpio" | "connector" => {
                if self.pads.len() < 2 || !distinct(&self.pads) {
                    return Err("pads must list at least two distinct pad numbers".into());
                }
            }
            "peripheral" => {
                // Review M4 / D1: target pads are listed, never inferred.
                if self.pads.is_empty() || !distinct(&self.pads) {
                    return Err("pads must list the pads the signals may move to (their current pads included); free MCU pins are never inferred (an intent written before the Pass 29 review: add pads with set_design_intent)".into());
                }
                if self.signals.is_empty() {
                    return Err("signals must map each net to the MCU signal it needs, e.g. {\"/TX\": \"USART1_TX\"}".into());
                }
                if self.pin_data.as_ref().is_none_or(|p| p.mcu.trim().is_empty()) {
                    return Err("pin_data.mcu (ST open pin data MCU XML) is required".into());
                }
                if let Some(bad) = self.signals.values().find(|s| !s.contains('_')) {
                    return Err(format!("signal '{bad}' must be INSTANCE_FUNCTION, e.g. USART1_TX"));
                }
            }
            _ => {
                if self.channels.len() < 2 || self.channels.iter().any(|c| c.is_empty() || c.len() != self.channels[0].len()) {
                    return Err("channels must list at least two channels of the same number of pads".into());
                }
                // Review E-H1: the channel orders grow as k! (times 2^k when
                // reversible); past this many channels the alternatives
                // cannot be searched in a bounded time, so the group is
                // refused (a saved one is disabled when it is resolved).
                if self.channels.len() > MAX_ESD_CHANNELS {
                    return Err(format!(
                        "an esd_channels group may have at most {MAX_ESD_CHANNELS} channels ({} given): the channel orders grow as k! (x 2^k reversible) and cannot be searched in bounded time; split the part's channels into groups of at most {MAX_ESD_CHANNELS} that may trade places among themselves",
                        self.channels.len()
                    ));
                }
                let all: Vec<String> = self.channels.iter().flatten().cloned().collect();
                if !distinct(&all) {
                    return Err("a pad may belong to one channel only".into());
                }
            }
        }
        Ok(())
    }

    /// The checks that do not depend on the kind.
    pub(crate) fn validate_common(&self) -> Result<(), String> {
        if let Some(d) = &self.device {
            if !SWAP_DEVICES.contains(&d.as_str()) {
                return Err(format!("device must be one of {SWAP_DEVICES:?}"));
            }
        }
        if let Some(v) = self.signal_level_v {
            if !(v.is_finite() && v > 0.0) {
                return Err("signal_level_v must be > 0".into());
            }
        }
        if let Some(a) = self.allow_pads.iter().find(|a| a.source.trim().is_empty()) {
            return Err(format!("allow_pads {}: a source is required", a.pad));
        }
        Ok(())
    }

    /// Every pad this group names (its `pads` and channel pads).
    pub(crate) fn named_pads(&self) -> Vec<String> {
        self.pads.iter().chain(self.channels.iter().flatten()).cloned().collect()
    }
}

/// An explicit, structured exception to the plane-connection rule. Each kind
/// names the alternative rule that replaces "own via to the plane", and
/// `check_design_intent` verifies that rule (`excepted_pass`,
/// `excepted_fail`, `excepted_unverified`): nothing is skipped silently.
/// A new kind is one more variant here plus its arm in
/// [`evaluate_plane_exceptions`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlaneException {
    /// Buck input capacitors close their hot loop to the regulator's PGND
    /// pins on their own outer layer, and that node reaches the plane through
    /// vias at the PGND pins or thermal pad (TI LMR33630 §10.1: "the most
    /// critical PCB feature is the loop formed by the input capacitor … and
    /// power ground" [docdb ti-lmr33630-layout]).
    SwitchingHotLoop {
        regulator: String,
        input_caps: Vec<String>,
        /// `REF.PAD`.
        pgnd_pins: Vec<String>,
        /// Cap GND pad to PGND pin on the outer layer, mm (default: 1 nH / L′).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_path_mm: Option<f64>,
        /// Plane vias at the PGND pins or thermal pad (default 2).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_vias: Option<u32>,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The crystal's load capacitors (and the crystal's case/GND pads) return
    /// to one VSS pin by a short local path (ST AN2867, not retrieved). Opt-in:
    /// published guidance is mixed (guard ring versus continuous plane).
    CrystalLocalGround {
        crystal: String,
        load_caps: Vec<String>,
        /// `REF.PAD`.
        vss_pin: String,
        /// Default: the crystal trace budget (0.5 pF / C′).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_path_mm: Option<f64>,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Separate analog and digital grounds joined at exactly one point at
    /// the converter ([docdb johnson-edn-adc-grounding]; ADI MT-031). Pads
    /// on `analog_net` are plane-checked against the analog net's own zones.
    SplitGround {
        analog_net: String,
        digital_net: String,
        /// `REF.PAD|REF.PAD` (the converter's AGND and DGND pins, tied at
        /// the package) or the reference of a net-tie (or 0 Ω / bead) part.
        tie: String,
        /// The converter the tie must sit at (needed when `tie` is a part).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        converter: Option<String>,
        /// Tie part to converter, pad edge to pad edge, mm (default 5).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_tie_mm: Option<f64>,
        /// Parts on both nets that are not ties (e.g. a common-mode filter):
        /// listed, not counted. Capacitors never count.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed_bridges: Vec<String>,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The net has no plane (e.g. a 2-layer board): each SMD pad on it joins
    /// `star_point` by its own trace instead (not through another part's pad).
    NoPlane {
        net: String,
        /// `REF.PAD`; without it the plane rule is reported not applicable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        star_point: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_path_mm: Option<f64>,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A pad the vendor's reference layout grounds through a chip ground pin
    /// rather than straight to the plane (Nordic nRF52840 OPS v0.5 §56.8: "It
    /// is not directly connected to the ground plane, but grounded via VSS_PA
    /// pin F23. This is done to create additional filtering of harmonic
    /// components." [docdb nordic-nrf52840-ops-v0-5]). The pad must join
    /// `via_pin` on its own layer with 0 vias within `max_path_mm`.
    VendorReferenceGround {
        /// `REF.PAD`.
        pad: String,
        /// `REF.PAD` of the chip ground pin.
        via_pin: String,
        /// Default: the hot-loop budget (1 nH / L′ of a 0.3 mm outer trace).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_path_mm: Option<f64>,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Anything else a datasheet asks for: the rule is echoed back and the
    /// pads are reported `excepted_unverified`.
    Datasheet {
        /// `REF.PAD` or `REF`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pad: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        net: Option<String>,
        rule: String,
        source: String,
    },
}

/// `REF.PAD` split, or `None` when malformed.
fn ref_pad(s: &str) -> Option<(&str, &str)> {
    s.split_once('.').filter(|(r, p)| !r.is_empty() && !p.is_empty())
}

impl PlaneException {
    fn kind(&self) -> &'static str {
        match self {
            Self::SwitchingHotLoop { .. } => "switching_hot_loop",
            Self::CrystalLocalGround { .. } => "crystal_local_ground",
            Self::SplitGround { .. } => "split_ground",
            Self::NoPlane { .. } => "no_plane",
            Self::VendorReferenceGround { .. } => "vendor_reference_ground",
            Self::Datasheet { .. } => "datasheet",
        }
    }

    fn source(&self) -> &str {
        match self {
            Self::SwitchingHotLoop { source, .. }
            | Self::CrystalLocalGround { source, .. }
            | Self::SplitGround { source, .. }
            | Self::NoPlane { source, .. }
            | Self::VendorReferenceGround { source, .. }
            | Self::Datasheet { source, .. } => source,
        }
    }

    /// A short name for reports.
    fn label(&self) -> String {
        match self {
            Self::SwitchingHotLoop { regulator, .. } => format!("switching_hot_loop {regulator}"),
            Self::CrystalLocalGround { crystal, .. } => format!("crystal_local_ground {crystal}"),
            Self::SplitGround { analog_net, digital_net, .. } => format!("split_ground {analog_net}/{digital_net}"),
            Self::NoPlane { net, .. } => format!("no_plane {net}"),
            Self::VendorReferenceGround { pad, via_pin, .. } => format!("vendor_reference_ground {pad} → {via_pin}"),
            Self::Datasheet { pad, net, .. } => format!("datasheet {}{}", pad.as_deref().unwrap_or(""), net.as_deref().map(|n| format!(" ({n})")).unwrap_or_default()),
        }
    }

    /// Schema-level validation (no board needed).
    fn validate(&self) -> Result<(), String> {
        if self.source().trim().is_empty() {
            return Err("a source is required (datasheet section, app note or review)".into());
        }
        let pin = |name: &str, v: &str| if ref_pad(v).is_some() { Ok(()) } else { Err(format!("{name} '{v}' must be REF.PAD")) };
        let part = |name: &str, v: &str| if v.trim().is_empty() || v.contains('.') { Err(format!("{name} '{v}' must be a reference such as C3")) } else { Ok(()) };
        let limit = |name: &str, v: Option<f64>| match v {
            Some(x) if !(x.is_finite() && x > 0.0) => Err(format!("{name} must be > 0")),
            _ => Ok(()),
        };
        match self {
            Self::SwitchingHotLoop { regulator, input_caps, pgnd_pins, max_path_mm, .. } => {
                part("regulator", regulator)?;
                if input_caps.is_empty() || pgnd_pins.is_empty() {
                    return Err("input_caps and pgnd_pins must not be empty".into());
                }
                input_caps.iter().try_for_each(|c| part("input_caps", c))?;
                pgnd_pins.iter().try_for_each(|p| pin("pgnd_pins", p))?;
                limit("max_path_mm", *max_path_mm)
            }
            Self::CrystalLocalGround { crystal, load_caps, vss_pin, max_path_mm, .. } => {
                part("crystal", crystal)?;
                if load_caps.is_empty() {
                    return Err("load_caps must not be empty".into());
                }
                load_caps.iter().try_for_each(|c| part("load_caps", c))?;
                pin("vss_pin", vss_pin)?;
                limit("max_path_mm", *max_path_mm)
            }
            Self::SplitGround { analog_net, digital_net, tie, converter, max_tie_mm, .. } => {
                if analog_net.is_empty() || digital_net.is_empty() || analog_net == digital_net {
                    return Err("analog_net and digital_net must be two different nets".into());
                }
                match tie.split_once('|') {
                    Some((a, b)) => {
                        pin("tie", a)?;
                        pin("tie", b)?;
                    }
                    None => {
                        part("tie", tie)?;
                        if converter.is_none() {
                            return Err(format!("tie '{tie}' is a part: set `converter` (the part the tie must sit at), or name the converter's pins as 'U5.4|U5.9'"));
                        }
                    }
                }
                if let Some(c) = converter {
                    part("converter", c)?;
                }
                limit("max_tie_mm", *max_tie_mm)
            }
            Self::NoPlane { net, star_point, max_path_mm, .. } => {
                if net.is_empty() {
                    return Err("net is required".into());
                }
                if let Some(s) = star_point {
                    pin("star_point", s)?;
                }
                limit("max_path_mm", *max_path_mm)
            }
            Self::VendorReferenceGround { pad, via_pin, max_path_mm, .. } => {
                pin("pad", pad)?;
                pin("via_pin", via_pin)?;
                limit("max_path_mm", *max_path_mm)
            }
            Self::Datasheet { pad, rule, .. } => {
                // A net alone would waive a whole plane net: name the pads.
                if pad.is_none() {
                    return Err("give pad (REF.PAD or REF); `net` only narrows it, a net-wide waiver is refused".into());
                }
                if pad.as_deref().is_some_and(|p| p.is_empty() || p.starts_with('.') || p.ends_with('.')) {
                    return Err("pad must be REF.PAD or REF".into());
                }
                if rule.trim().is_empty() {
                    return Err("rule is required: what the datasheet asks for instead".into());
                }
                Ok(())
            }
        }
    }

    /// The part references the exception names (checked against the board).
    fn references(&self) -> Vec<String> {
        let of = |p: &String| p.split_once('.').map_or(p.clone(), |(r, _)| r.to_string());
        match self {
            Self::SwitchingHotLoop { regulator, input_caps, pgnd_pins, .. } => {
                std::iter::once(regulator.clone()).chain(input_caps.iter().cloned()).chain(pgnd_pins.iter().map(of)).collect()
            }
            Self::CrystalLocalGround { crystal, load_caps, vss_pin, .. } => {
                std::iter::once(crystal.clone()).chain(load_caps.iter().cloned()).chain([of(vss_pin)]).collect()
            }
            Self::SplitGround { tie, converter, .. } => tie.split('|').map(|t| of(&t.to_string())).chain(converter.iter().cloned()).collect(),
            Self::NoPlane { star_point, .. } => star_point.iter().map(of).collect(),
            Self::VendorReferenceGround { pad, via_pin, .. } => vec![of(pad), of(via_pin)],
            Self::Datasheet { pad, .. } => pad.iter().map(of).collect(),
        }
    }

    /// The pins (`REF.PAD`) the exception names.
    fn pins(&self) -> Vec<String> {
        match self {
            Self::SwitchingHotLoop { pgnd_pins, .. } => pgnd_pins.clone(),
            Self::CrystalLocalGround { vss_pin, .. } => vec![vss_pin.clone()],
            Self::SplitGround { tie, .. } if tie.contains('|') => tie.split('|').map(str::to_string).collect(),
            Self::NoPlane { star_point, .. } => star_point.iter().cloned().collect(),
            Self::VendorReferenceGround { pad, via_pin, .. } => vec![pad.clone(), via_pin.clone()],
            Self::Datasheet { pad, .. } => pad.iter().filter(|p| p.contains('.')).cloned().collect(),
            _ => Vec::new(),
        }
    }

    /// The nets the exception names.
    fn nets(&self) -> Vec<String> {
        match self {
            Self::SplitGround { analog_net, digital_net, .. } => vec![analog_net.clone(), digital_net.clone()],
            Self::NoPlane { net, .. } => vec![net.clone()],
            Self::Datasheet { net, .. } => net.iter().cloned().collect(),
            _ => Vec::new(),
        }
    }

    /// What on the board the exception names but the board lacks.
    fn unknown_on(&self, pads: &[CopperPad], board_nets: &BTreeSet<String>) -> Vec<String> {
        let mut out = Vec::new();
        for r in self.references() {
            if !pads.iter().any(|p| p.reference == r) {
                out.push(format!("reference {r}"));
            }
        }
        for pin in self.pins() {
            if let Some((r, n)) = ref_pad(&pin) {
                if pads.iter().any(|p| p.reference == r) && !pads.iter().any(|p| p.reference == r && p.number == n) {
                    out.push(format!("pin {pin}"));
                }
            }
        }
        for n in self.nets() {
            if !board_nets.is_empty() && !board_nets.contains(&n) {
                out.push(format!("net {n}"));
            }
        }
        out
    }
}

fn schema_version() -> u32 {
    INTENT_SCHEMA
}

/// The board build the calculators assume. Defaults: JLCPCB JLC04161H-7628
/// (1 oz outer, 0.5 oz inner, 0.2104 mm 7628 prepreg, εr 4.4).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Stackup {
    #[serde(default = "one")]
    pub outer_copper_oz: f64,
    #[serde(default = "half")]
    pub inner_copper_oz: f64,
    /// Outer layer to its reference plane, mm.
    #[serde(default = "prepreg")]
    pub outer_dielectric_mm: f64,
    #[serde(default = "fr4_er")]
    pub er: f64,
}

fn one() -> f64 { 1.0 }
fn half() -> f64 { 0.5 }
fn prepreg() -> f64 { 0.2104 }
fn fr4_er() -> f64 { 4.4 }

impl Default for Stackup {
    fn default() -> Self {
        Self { outer_copper_oz: 1.0, inner_copper_oz: 0.5, outer_dielectric_mm: 0.2104, er: 4.4 }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NetIntent {
    pub role: String,
    /// 1 is routed (and locked) first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u8>,
    /// The other net of a differential pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<String>,
    /// Differential impedance for a pair, single-ended otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impedance_ohm: Option<f64>,
    /// Edge-to-edge gap for a differential pair (default 0.15 mm).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_mm: Option<f64>,
    /// Impedance tolerance, ± percent (default 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impedance_tolerance_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_a: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_temp_rise_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_drop_mv: Option<f64>,
    /// The pad that feeds the net, `REF.PAD` (e.g. `U10.3`), for voltage drop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_skew_mm: Option<f64>,
    /// Keep other nets at least this far away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clearance_mm: Option<f64>,
    /// The interface the net belongs to (`usb2_fs`, `usb2_hs`,
    /// `ethernet_100base_tx`, `ethernet_1000base_t`, `rmii`): fills the
    /// impedance, tolerance, skew and length the user leaves unset with
    /// published values. See [`standard_defaults`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standard: Option<String>,
    /// 10–90 % edge time of the signal, ns: a pair without a published skew
    /// limit gets one from it (see [`EDGE_SKEW_FRACTION`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rise_time_ns: Option<f64>,
    /// Plane nets: longest connecting trace from an SMD pad to its via to the
    /// plane, mm (overrides the intent-wide value and the default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_plane_stub_mm: Option<f64>,
    /// Plane nets: the copper layers that are this net's plane, overriding
    /// the coverage rule (a zone covering a quarter of the board).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plane_layers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// A part that must sit close to another part's pin: a decoupling capacitor,
/// a pull-up, a crystal, an ESD array.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tie {
    pub part: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    /// Pad edge to pad edge, mm. Optional when `kind` supplies a default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_mm: Option<f64>,
    /// `crystal`, `core_regulator_cap` or `decoupling`: defaults for the
    /// distance, routed path and via count. See [`tie_limits`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Routed track length from the part's pad to the pin, mm, along the
    /// shortest track path on their shared net (via barrels not counted;
    /// vias are limited by `max_vias`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_path_mm: Option<f64>,
    /// Vias on that routed path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vias: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

impl DesignIntent {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let positive = |name: &str, value: Option<f64>| match value {
            Some(v) if !(v.is_finite() && v > 0.0) => Err(format!("{name} must be > 0")),
            _ => Ok(()),
        };
        if let Some(choice) = &self.clearance_floor {
            if choice != "dru" && choice != "class" {
                return Err(format!("clearance_floor must be \"dru\" or \"class\", not '{choice}'"));
            }
        }
        for (net, intent) in &self.nets {
            // Review B-F3: every intent net is written into rule conditions.
            for name in std::iter::once(net).chain(intent.pair.iter()) {
                if let Some(why) = unwritable_in_rules(name) {
                    return Err(format!("net '{}': {why}", name.escape_debug()));
                }
            }
            if !ROLES.contains(&intent.role.as_str()) {
                return Err(format!("net '{net}': role must be one of {ROLES:?}"));
            }
            for (name, value) in [
                ("impedance_ohm", intent.impedance_ohm),
                ("gap_mm", intent.gap_mm),
                ("impedance_tolerance_pct", intent.impedance_tolerance_pct),
                ("current_a", intent.current_a),
                ("max_temp_rise_c", intent.max_temp_rise_c),
                ("max_drop_mv", intent.max_drop_mv),
                ("max_length_mm", intent.max_length_mm),
                ("max_skew_mm", intent.max_skew_mm),
                ("clearance_mm", intent.clearance_mm),
                ("rise_time_ns", intent.rise_time_ns),
                ("max_plane_stub_mm", intent.max_plane_stub_mm),
            ] {
                positive(&format!("net '{net}': {name}"), value)?;
            }
            if let Some(bad) = intent.plane_layers.iter().find(|l| !l.ends_with(".Cu")) {
                return Err(format!("net '{net}': plane_layers entry '{bad}' is not a copper layer"));
            }
            if intent.role == "diff_pair" {
                let Some(partner) = &intent.pair else {
                    return Err(format!("net '{net}': a diff_pair needs `pair`"));
                };
                match self.nets.get(partner) {
                    Some(other) if other.role == "diff_pair" && other.pair.as_deref() == Some(net) => {}
                    _ => return Err(format!("net '{net}': its pair '{partner}' must also be a diff_pair naming '{net}'")),
                }
            }
            if let Some(other) = intent.pair.as_ref().and_then(|p| self.nets.get(p)) {
                for (name, mine, theirs) in [
                    ("rise_time_ns", intent.rise_time_ns, other.rise_time_ns),
                    ("impedance_ohm", intent.impedance_ohm, other.impedance_ohm),
                    ("impedance_tolerance_pct", intent.impedance_tolerance_pct, other.impedance_tolerance_pct),
                    ("gap_mm", intent.gap_mm, other.gap_mm),
                    ("max_skew_mm", intent.max_skew_mm, other.max_skew_mm),
                ] {
                    if let (Some(a), Some(b)) = (mine, theirs) {
                        if (a - b).abs() > 1e-9 {
                            return Err(format!("net '{net}': {name} {a} differs from its pair's {b}; a pair shares one value (set it on either net)"));
                        }
                    }
                }
            }
            if let Some(standard) = &intent.standard {
                let Some(d) = standard_defaults(standard) else {
                    return Err(format!("net '{net}': standard must be one of {STANDARDS:?}"));
                };
                if d.pair != (intent.role == "diff_pair") {
                    return Err(format!(
                        "net '{net}': standard '{standard}' is for {}",
                        if d.pair { "a diff_pair" } else { "single-ended nets, not a diff_pair" }
                    ));
                }
                if let Some(other) = intent.pair.as_ref().and_then(|p| self.nets.get(p)) {
                    if other.standard.is_some() && other.standard != intent.standard {
                        return Err(format!("net '{net}': its pair has a different standard"));
                    }
                }
            }
            if let Some(source) = &intent.source {
                if source.split_once('.').is_none_or(|(r, p)| r.is_empty() || p.is_empty()) {
                    return Err(format!("net '{net}': source must be REF.PAD, e.g. U10.3"));
                }
            }
        }
        for tie in &self.ties {
            if tie.part.is_empty() || tie.to.is_empty() {
                return Err(format!("tie {} → {}: part and to are required", tie.part, tie.to));
            }
            if let Some(kind) = &tie.kind {
                if !TIE_KINDS.contains(&kind.as_str()) {
                    return Err(format!("tie {} → {}: kind must be one of {TIE_KINDS:?}", tie.part, tie.to));
                }
            } else if tie.max_mm.is_none() && tie.max_path_mm.is_none() {
                return Err(format!("tie {} → {}: give max_mm (or max_path_mm), or a kind that supplies them", tie.part, tie.to));
            }
            for (name, value) in [("max_mm", tie.max_mm), ("max_path_mm", tie.max_path_mm)] {
                positive(&format!("tie {} → {}: {name}", tie.part, tie.to), value)?;
            }
        }
        positive("max_plane_stub_mm", self.max_plane_stub_mm)?;
        for (i, e) in self.plane_exceptions.iter().enumerate() {
            e.validate().map_err(|m| format!("plane_exceptions[{i}] ({}): {m}", e.kind()))?;
        }
        // Swap groups are not checked here (Pass 29 re-review, R-M1): a
        // group that is invalid (an older file) or stale is disabled with a
        // warning when used, and never blocks loading the intent or an
        // unrelated edit. New groups are checked by `set_design_intent`.
        if let Some(s) = self.stackup {
            for (name, v) in [("outer_copper_oz", s.outer_copper_oz), ("inner_copper_oz", s.inner_copper_oz), ("outer_dielectric_mm", s.outer_dielectric_mm), ("er", s.er)] {
                positive(&format!("stackup {name}"), Some(v))?;
            }
            // Review B-L2: no dielectric has a relative permittivity below 1.
            if s.er < 1.0 {
                return Err(format!("stackup er {} is below 1 (vacuum); a dielectric's relative permittivity is at least 1", s.er));
            }
        }
        Ok(())
    }

    pub(crate) fn stackup(&self) -> Stackup {
        self.stackup.unwrap_or_default()
    }
}

// ─── Files ──────────────────────────────────────────────────────────────────

/// `<stem>` from a `.kicad_pro`, `.kicad_pcb` or `.kicad_sch` path, or a
/// directory holding exactly one `.kicad_pro`.
fn project_stem(path: &Path) -> anyhow::Result<PathBuf> {
    if path.is_dir() {
        let projects = std::fs::read_dir(path)?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "kicad_pro"))
            .collect::<Vec<_>>();
        match projects.as_slice() {
            [one] => return Ok(one.with_extension("")),
            [] => bail!("{} holds no .kicad_pro", path.display()),
            _ => bail!("{} holds several .kicad_pro files; name one", path.display()),
        }
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some("kicad_pro" | "kicad_pcb" | "kicad_sch") => Ok(path.with_extension("")),
        _ => bail!("project must be a .kicad_pro, .kicad_pcb, .kicad_sch or a project directory"),
    }
}

fn intent_path(stem: &Path) -> PathBuf {
    PathBuf::from(format!("{}.intent.json", stem.display()))
}

fn load_intent(stem: &Path) -> anyhow::Result<(DesignIntent, Option<String>)> {
    let path = intent_path(stem);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let intent: DesignIntent = serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
            if intent.schema != INTENT_SCHEMA {
                bail!("{} is intent schema {}, this server reads {INTENT_SCHEMA}", path.display(), intent.schema);
            }
            // A file edited by hand (or written by an older build) gets the
            // same checks as `set_design_intent`: an unknown kind or standard,
            // or a tie without a limit, must not resolve to "no limit".
            if let Err(reason) = intent.validate() {
                bail!("{} is not a valid design intent: {reason}; fix the file or rewrite it with set_design_intent", path.display());
            }
            Ok((intent, Some(text)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((DesignIntent { schema: INTENT_SCHEMA, ..Default::default() }, None)),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn conflict(path: &Path, what: &str) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::Conflict { paths: vec![path.display().to_string()] },
        format!("{} changed after Konnect read it, so {what} wrote nothing; retry.", path.display()),
    )
}

/// Write `content` only if the file still holds `expected` (or is still
/// absent when `expected` is `None`).
fn write_checked(path: &Path, expected: Option<&str>, content: &str, what: &str) -> anyhow::Result<Option<CallToolResult>> {
    let result = match expected {
        Some(expected) => konnect_sexp::write_atomic_if_unchanged(path, expected, content),
        None => konnect_sexp::write_new_atomic(path, content),
    };
    match result {
        Ok(()) => Ok(None),
        Err(konnect_sexp::SexpError::Conflict { .. }) => Ok(Some(conflict(path, what))),
        Err(e) if expected.is_none() && path.exists() => {
            let _ = e;
            Ok(Some(conflict(path, what)))
        }
        Err(e) => Err(e.into()),
    }
}

// ─── Derived requirements ───────────────────────────────────────────────────

/// What the intent works out to, net by net.
#[derive(Debug, Clone, Serialize)]
struct NetRequirement {
    net: String,
    role: String,
    priority: Option<u8>,
    /// The net-class width: the autorouter routes every layer with it.
    track_width_mm: Option<f64>,
    /// IPC-2152 minimum widths for the current, outer and inner layers.
    current_width_mm: Option<f64>,
    inner_current_width_mm: Option<f64>,
    /// Impedance width bounds per layer that has a reference model.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    impedance_widths: Vec<LayerWidth>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    impedance_unmodelled: Vec<String>,
    diff_pair_gap_mm: Option<f64>,
    clearance_mm: Option<f64>,
    max_length_mm: Option<f64>,
    max_skew_mm: Option<f64>,
    basis: Vec<Value>,
    /// Where each number came from: "user" or the default's citation.
    sources: BTreeMap<String, String>,
    /// The net's intent with defaults filled in; checks use this.
    #[serde(skip)]
    effective: NetIntent,
    warnings: Vec<String>,
}

/// A diff pair's net with the pair-level fields (standard, rise time,
/// impedance, tolerance, gap, skew, length) its partner sets and it leaves unset, so
/// both halves resolve to the same limits whichever net carries them. Also
/// returns the fields taken from the partner.
fn with_pair_fields(intent: &DesignIntent, n: &NetIntent) -> (NetIntent, Vec<&'static str>) {
    let mut m = n.clone();
    let mut taken = Vec::new();
    let Some(other) = (n.role == "diff_pair").then(|| n.pair.as_ref().and_then(|p| intent.nets.get(p))).flatten() else {
        return (m, taken);
    };
    if m.standard.is_none() && other.standard.is_some() {
        m.standard = other.standard.clone();
        taken.push("standard");
    }
    for (name, slot, theirs) in [
        ("rise_time_ns", &mut m.rise_time_ns, other.rise_time_ns),
        ("impedance_ohm", &mut m.impedance_ohm, other.impedance_ohm),
        ("impedance_tolerance_pct", &mut m.impedance_tolerance_pct, other.impedance_tolerance_pct),
        ("gap_mm", &mut m.gap_mm, other.gap_mm),
        ("max_skew_mm", &mut m.max_skew_mm, other.max_skew_mm),
        ("max_length_mm", &mut m.max_length_mm, other.max_length_mm),
    ] {
        if slot.is_none() && theirs.is_some() {
            *slot = theirs;
            taken.push(name);
        }
    }
    (m, taken)
}

/// The net's intent with defaults filled in for every field the user left
/// unset, and the source of each value. User values always win.
fn resolve_net(n: &NetIntent, layers: &LayerStack, planes: &BTreeSet<String>) -> (NetIntent, BTreeMap<String, String>, Vec<String>) {
    let mut e = n.clone();
    let mut src = BTreeMap::new();
    let mut warnings = Vec::new();
    for (field, set) in [
        ("impedance_ohm", n.impedance_ohm.is_some()),
        ("impedance_tolerance_pct", n.impedance_tolerance_pct.is_some()),
        ("max_skew_mm", n.max_skew_mm.is_some()),
        ("max_length_mm", n.max_length_mm.is_some()),
        ("current_a", n.current_a.is_some()),
        ("max_temp_rise_c", n.max_temp_rise_c.is_some()),
        ("rise_time_ns", n.rise_time_ns.is_some()),
        ("gap_mm", n.gap_mm.is_some()),
    ] {
        if set {
            src.insert(field.to_string(), "user".to_string());
        }
    }
    let d = n.standard.as_deref().and_then(standard_defaults);
    let mut fill = |slot: &mut Option<f64>, field: &str, value: Option<(f64, &str)>| {
        if let (None, Some((v, why))) = (*slot, value) {
            *slot = Some(v);
            src.insert(field.to_string(), format!("default {}: {why}", n.standard.as_deref().unwrap_or("")));
        }
    };
    if let Some(d) = d {
        fill(&mut e.impedance_ohm, "impedance_ohm", d.impedance_ohm);
        fill(&mut e.impedance_tolerance_pct, "impedance_tolerance_pct", d.tolerance_pct);
        fill(&mut e.max_length_mm, "max_length_mm", d.max_length_mm);
        fill(&mut e.rise_time_ns, "rise_time_ns", d.rise_time_ns);
    }
    if n.role == "diff_pair" && n.max_skew_mm.is_none() {
        // Edge-rate bound: EDGE_SKEW_FRACTION of the rise time, as length at
        // the slowest routable signal layer's propagation velocity (largest
        // delay per mm, so the fewest mm per ps: always the conservative
        // choice; a stripline is slower than the outer microstrip). With no
        // modelled signal layer, c/√εr of the slowest dielectric, which no
        // real line is slower than.
        let edge = e.rise_time_ns.map(|tr| {
            let slowest = layers
                .copper
                .iter()
                .filter(|(l, _)| !planes.contains(l))
                .filter_map(|(l, _)| layers.model(l, planes).ok().map(|m| (m.per_mm(0.2).delay_ps_per_mm, l.clone())))
                .max_by(|a, b| a.0.total_cmp(&b.0));
            let (delay, how) = match slowest {
                Some((d, l)) => (d, format!("{l}, the slowest routable signal layer (εeff from the stack)")),
                None => {
                    let er = layers.gaps.iter().map(|g| g.er).fold(f64::NAN, f64::max);
                    let er = if er.is_finite() { er } else { 4.4 };
                    (er.sqrt() / crate::tools::layer_stack::C0_MM_PER_PS, format!("c/√εr, εr {er} (no modelled signal layer)"))
                }
            };
            let mm = EDGE_SKEW_FRACTION * tr * 1000.0 / delay;
            (mm, format!("{:.0} % of tr {tr} ns = {:.0} ps at {:.2} ps/mm ({how}); Johnson, EDN 2004 'Common Mode Analysis of Skew' (20 % of tr → 10 % common mode) and EDN 2002 'Your Layout is Skewed' (driver skew ≥ 10 % of tr) [docdb johnson-edn-2004-cm-analysis-of-skew, johnson-edn-2002-your-layout-is-skewed]", EDGE_SKEW_FRACTION * 100.0, EDGE_SKEW_FRACTION * tr * 1000.0, delay))
        });
        let published = d.and_then(|d| d.max_skew_mm);
        let chosen = match (published, edge) {
            (Some((p, why)), Some((m, how))) if p <= m => Some((p, format!("default {}: {why}; tighter than the edge-rate bound {} mm ({how})", n.standard.as_deref().unwrap_or(""), r3(m)))),
            (Some((p, why)), Some((m, how))) => Some((m, format!("edge-rate bound ({how}); tighter than the published {p} mm ({why})"))),
            (Some((p, why)), None) => Some((p, format!("default {}: {why}", n.standard.as_deref().unwrap_or("")))),
            (None, Some((m, how))) => Some((m, format!("edge-rate bound: {how}"))),
            (None, None) => None,
        };
        match chosen {
            Some((v, why)) => {
                e.max_skew_mm = Some(r3(v));
                src.insert("max_skew_mm".to_string(), why);
            }
            None => warnings.push("no skew limit: give max_skew_mm, a standard, or rise_time_ns".to_string()),
        }
    }
    if e.current_a.is_some() && e.max_temp_rise_c.is_none() {
        e.max_temp_rise_c = Some(DEFAULT_RISE_C);
        src.insert("max_temp_rise_c".to_string(), "default 10 °C rise (KiCad pcb_calculator default; IPC-2152 conservative no-plane case)".to_string());
    }
    if n.role == "power" && e.current_a.is_none() {
        warnings.push("power net without current_a: no width is derived; give current_a (e.g. the fuse or PTC trip current)".to_string());
    }
    if n.role == "diff_pair" && e.impedance_ohm.is_some() && e.gap_mm.is_none() {
        src.insert("gap_mm".to_string(), "default 0.15 mm (Konnect): the impedance width is solved for this gap".to_string());
    }
    (e, src, warnings)
}

#[cfg(test)]
fn requirements(intent: &DesignIntent) -> Vec<NetRequirement> {
    requirements_on(intent, None)
}

/// Copper layers that act as reference planes: those holding a zone of a
/// `plane` net (and the intent's `plane_layers`), else the inner plane
/// layers of the plane nets by the rule every Tier 2 tool shares
/// (`plane_status`, Pass 26 review Low 5), else any inner layer with a net
/// zone (a board whose pours are all too small to be planes).
fn plane_layers(tree: &SexpNode, intent: &DesignIntent) -> BTreeSet<String> {
    let zones = konnect_sexp::board::zones(tree).items;
    let plane_nets: BTreeSet<&str> = intent.nets.iter().filter(|(_, n)| n.role == "plane").map(|(k, _)| k.as_str()).collect();
    let mut layers: BTreeSet<String> = zones
        .iter()
        .filter(|z| z.net.as_deref().is_some_and(|n| plane_nets.contains(n)))
        .flat_map(|z| z.layers.iter().filter(|l| l.ends_with(".Cu")).cloned())
        .collect();
    layers.extend(intent.plane_layers.iter().cloned());
    if layers.is_empty() {
        layers = crate::tools::plane_status::PlaneNets::read(tree, intent)
            .nets
            .into_values()
            .flat_map(|n| n.layers.into_iter().filter(|l| l.starts_with("In")))
            .collect();
    }
    if layers.is_empty() {
        layers = zones
            .iter()
            .filter(|z| z.net.is_some())
            .flat_map(|z| z.layers.iter().filter(|l| l.starts_with("In")).cloned())
            .collect();
    }
    layers
}

/// The stack and reference planes the requirements use, and where they came from.
fn stack_and_planes(intent: &DesignIntent, board: Option<&SexpNode>) -> (LayerStack, BTreeSet<String>, String) {
    match board {
        Some(tree) => {
            let stack = LayerStack::for_board(tree, intent.stackup());
            let planes = plane_layers(tree, intent);
            let note = format!("{} (saved board file); reference planes from the board's zones: {:?}", stack.source, planes);
            (stack, planes, note)
        }
        None => {
            let names: Vec<String> = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"].iter().map(|s| s.to_string()).collect();
            let stack = LayerStack::from_intent(intent.stackup(), &names, 1.6);
            let planes: BTreeSet<String> = if intent.plane_layers.is_empty() {
                ["In1.Cu".to_string(), "In2.Cu".to_string()].into()
            } else {
                intent.plane_layers.iter().cloned().collect()
            };
            let note = format!("assumed default stack-up (no board file read): 4 layers, 1.6 mm, planes on {planes:?}; limits change once the board exists");
            (stack, planes, note)
        }
    }
}

/// The fab's minimum track width on a layer (JLCPCB standard process).
fn fab_min_width(stack: &LayerStack, layer: &str) -> f64 {
    if stack.is_outer(layer) { 0.127 } else { 0.09 }
}

fn requirements_on(intent: &DesignIntent, board: Option<&SexpNode>) -> Vec<NetRequirement> {
    let (layers, planes, stack_note) = stack_and_planes(intent, board);
    let outer_oz = layers.copper.first().map_or(intent.stackup().outer_copper_oz, |c| c.1 / eecalc::MM_PER_OZ);
    let inner_oz = if layers.copper.len() > 2 { layers.copper[1].1 / eecalc::MM_PER_OZ } else { intent.stackup().inner_copper_oz };
    // Only inner layers that can carry tracks need the inner-layer width:
    // a board whose inner layers are all planes routes power on the outside.
    let has_inner = layers.copper.iter().skip(1).take(layers.copper.len().saturating_sub(2)).any(|(l, _)| !planes.contains(l));
    let mut out = Vec::new();
    for (net, user) in &intent.nets {
        let (merged, taken) = with_pair_fields(intent, user);
        let (resolved, mut sources, resolve_warnings) = resolve_net(&merged, &layers, &planes);
        for field in taken {
            // A default filled from an inherited standard keeps its citation.
            if field == "standard" || sources.get(field).is_some_and(|s| s == "user") {
                sources.insert(field.to_string(), format!("user, set on pair partner {}", user.pair.as_deref().unwrap_or("")));
            }
        }
        let n = &resolved;
        let mut r = NetRequirement {
            net: net.clone(),
            role: n.role.clone(),
            priority: n.priority,
            track_width_mm: None,
            current_width_mm: None,
            inner_current_width_mm: None,
            impedance_widths: vec![],
            impedance_unmodelled: vec![],
            diff_pair_gap_mm: None,
            clearance_mm: n.clearance_mm,
            max_length_mm: n.max_length_mm,
            max_skew_mm: n.max_skew_mm,
            basis: vec![],
            sources,
            effective: resolved.clone(),
            warnings: resolve_warnings,
        };
        if let Some(current) = n.current_a {
            let rise = n.max_temp_rise_c.unwrap_or(DEFAULT_RISE_C);
            let outer = eecalc::width_for_current(current, rise, outer_oz, false);
            let inner = eecalc::width_for_current(current, rise, inner_oz, true);
            let (wo, wi) = (outer.result.width_mm.max(0.15), inner.result.width_mm.max(0.15));
            r.current_width_mm = Some(wo);
            r.inner_current_width_mm = has_inner.then_some(wi);
            // One net-class width serves every layer the autorouter uses, so
            // it is the wider (inner) width when the board has inner layers.
            r.track_width_mm = Some(if has_inner { wo.max(wi) } else { wo });
            if has_inner && n.role != "plane" {
                r.warnings.push(format!("net-class width {} mm is the inner-layer width ({inner_oz:.2} oz); outer runs need only {} mm", r3(wo.max(wi)), r3(wo)));
            }
            r.warnings.extend(outer.warnings.clone());
            r.basis.push(serde_json::to_value(&outer).unwrap_or(Value::Null));
            if has_inner {
                r.warnings.extend(inner.warnings.clone());
                r.basis.push(serde_json::to_value(&inner).unwrap_or(Value::Null));
            }
        }
        if let Some(target) = n.impedance_ohm {
            let gap = (n.role == "diff_pair").then(|| n.gap_mm.unwrap_or(0.15));
            let tol = n.impedance_tolerance_pct.unwrap_or(10.0) / 100.0;
            r.diff_pair_gap_mm = gap;
            for (layer, _) in &layers.copper {
                if planes.contains(layer) {
                    continue;
                }
                match layers.model(layer, &planes) {
                    Ok(model) => match width_bounds(model, layer, target, tol, gap) {
                        Some(bounds) => {
                            let fab = fab_min_width(&layers, layer);
                            if bounds.min_mm < fab {
                                r.warnings.push(format!("conflict: on {layer} the {target} Ω ±{:.0} % minimum width {} mm is below the fab minimum {fab} mm", tol * 100.0, r3(bounds.min_mm)));
                            }
                            if !bounds.in_range {
                                r.warnings.push(format!("{layer}: the geometry is outside the {} fit; treat the width as an estimate", bounds.method));
                            }
                            r.impedance_widths.push(bounds);
                        }
                        None => r.warnings.push(format!("{layer}: {target} Ω is not reachable with widths 0.01–5 mm")),
                    },
                    Err(reason) => r.impedance_unmodelled.push(reason),
                }
            }
            if r.impedance_widths.is_empty() {
                r.warnings.push(format!("no signal layer has a reference model for {target} Ω: {}", r.impedance_unmodelled.join("; ")));
            }
            let preferred = r.impedance_widths.iter().find(|w| layers.is_outer(&w.layer)).or(r.impedance_widths.first());
            if let Some(p) = preferred {
                if let Some(cw) = r.current_width_mm {
                    if cw > p.max_mm {
                        r.warnings.push(format!(
                            "conflict: the current needs {} mm but {target} Ω allows at most {} mm on {}; the impedance governs and the current rule is not emitted",
                            r3(cw), r3(p.max_mm), p.layer
                        ));
                    }
                }
                r.track_width_mm = Some(p.opt_mm);
                if r.impedance_widths.iter().any(|w| (w.opt_mm - p.opt_mm).abs() > 0.01) {
                    r.warnings.push(format!("the net class carries the {} width ({} mm); per-layer width rules hold the other layers, so keep this net on {} or route it by hand", p.layer, r3(p.opt_mm), p.layer));
                }
            }
            r.basis.push(json!({ "stackup": stack_note, "tolerance_pct": tol * 100.0 }));
        }
        if n.role == "diff_pair" {
            let recognised = |name: &str| name.ends_with('P') || name.ends_with('N') || name.ends_with('+') || name.ends_with('-');
            if !recognised(net) {
                r.warnings.push(format!(
                    "KiCad pairs nets by a P/N or +/- suffix; '{net}' has neither, so its diff-pair gap and skew rules are not applied by DRC (rename, e.g. USB_D_P/USB_D_N)"
                ));
            }
        }
        out.push(r);
    }
    out.sort_by_key(|r| (r.priority.unwrap_or(u8::MAX), r.net.clone()));
    out
}

fn mm(value: f64) -> String {
    format!("{}mm", (value * 10_000.0).round() / 10_000.0)
}

/// A net name as a literal inside a DRC condition's `'…'` string. Review
/// B-F3: KiCad's expression tokenizer (`TOKENIZER::GetString`,
/// `kicad-10-0-8-libeval-compiler-cpp`) knows one escape, `\'`; every other
/// backslash is literal. So only `'` is escaped here (the old code also
/// doubled `\`, which only worked because the missing outer escaping undid
/// it). `dru_string` then escapes the whole condition for the rules file.
fn quoted(name: &str) -> String {
    name.replace('\'', "\\'")
}

/// Text as the inside of a `"…"` string in the `.kicad_dru` s-expression:
/// `\` and `"` escaped. Review B-F3: a raw `"` in a net name ended the
/// string early and KiCad dropped the whole rules file (kicad-cli 10.0.8,
/// `reviews/review-fixes-1-artefacts/bf3-quote`: `"` then `\"` and `\` then
/// `\\` are read back exactly).
pub(crate) fn dru_string(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Why a net name cannot be written into a DRC condition exactly, if it
/// cannot: a backslash right before `'` (or at the end, before the closing
/// quote) is read by KiCad as an escaped quote, and a line break cannot sit
/// inside a rules-file string.
pub(crate) fn unwritable_in_rules(name: &str) -> Option<&'static str> {
    if name.chars().any(|c| c.is_control()) {
        Some("it contains a control character (a line break or tab), which a KiCad rules-file string cannot hold")
    } else if name.contains("\\'") || name.ends_with('\\') {
        Some("a backslash right before a ' (or at the end) is read by KiCad's rule conditions as an escaped quote, so no condition can name it exactly")
    } else if name.contains(['*', '?']) {
        // Round-1 review Low 6, proved with kicad-cli 10.0.8
        // (reviews/review-fixes-2a-artefacts/intent-clearance): a rule for
        // `D*` fired on D1 … D7 and DX.
        Some("KiCad reads * and ? in a rule condition as wildcards, so the rules for this net would also apply to other nets")
    } else {
        None
    }
}

/// A netclass pattern that matches exactly `net`: every regular-expression
/// metacharacter escaped with a backslash.
fn netclass_pattern(net: &str) -> String {
    let mut out = String::with_capacity(net.len());
    for c in net.chars() {
        if "\\.+*?()[]{}|^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Board nets that KiCad's rule conditions would also take for an intent
/// net: KiCad compares `A.NetName == '…'` ignoring case (round-1 review
/// Low 6; kicad-cli 10.0.8: a rule for `W` fired on `w`). Pairs (intent net,
/// board net).
fn case_twins(intent: &DesignIntent, board: &SexpNode) -> Vec<(String, String)> {
    let nets = konnect_sexp::net::collect_net_keys(board);
    let mut out = Vec::new();
    for name in intent.nets.keys() {
        for other in &nets {
            if other != name && other.to_lowercase() == name.to_lowercase() {
                out.push((name.clone(), other.clone()));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// One managed rule, keyed by its name as written between the quotes in
/// the file (escaped), so `named_rule_range` and `managed_rule_names` find
/// it as written.
fn insert_rule(rules: &mut BTreeMap<String, String>, name: &str, layer: Option<&str>, condition: &str, body: &str) {
    let key = dru_string(name);
    let layer = layer.map_or(String::new(), |l| format!("\n  (layer {l})"));
    let text = format!("(rule \"{key}\"{layer}\n  (condition \"{}\")\n{body})", dru_string(condition));
    rules.insert(key, text);
}

/// The `.kicad_dru` rules the intent implies, by rule name (as written in
/// the file: escaped).
fn dru_rules(intent: &DesignIntent, reqs: &[NetRequirement]) -> BTreeMap<String, String> {
    let mut rules = BTreeMap::new();
    let mut paired = BTreeSet::new();
    for r in reqs {
        let net = &r.net;
        let n = &intent.nets[net];
        if n.role == "diff_pair" {
            let partner = n.pair.clone().unwrap_or_default();
            let key = if *net < partner { (net.clone(), partner.clone()) } else { (partner.clone(), net.clone()) };
            if paired.insert(key.clone()) {
                let either = format!("A.NetName == '{}' || A.NetName == '{}'", quoted(&key.0), quoted(&key.1));
                let mut body = Vec::new();
                if let Some(g) = r.diff_pair_gap_mm {
                    body.push(format!("  (constraint diff_pair_gap (min {}) (opt {}) (max {}))", mm(g * 0.9), mm(g), mm(g * 1.2)));
                }
                for w in &r.impedance_widths {
                    let layer = format!("\"{}\"", dru_string(&w.layer));
                    insert_rule(&mut rules, &format!("{RULE_PREFIX}impedance {}/{} {}", key.0, key.1, w.layer), Some(&layer), &either, &format!("  (constraint track_width (min {}) (opt {}))", mm(w.min_mm), mm(w.opt_mm)));
                }
                if let Some(skew) = r.max_skew_mm {
                    body.push(format!("  (constraint skew (max {}))", mm(skew)));
                }
                if !body.is_empty() {
                    insert_rule(&mut rules, &format!("{RULE_PREFIX}pair {}/{}", key.0, key.1), None, &either, &body.join("\n"));
                }
            }
        } else if !r.impedance_widths.is_empty() {
            for w in &r.impedance_widths {
                let layer = format!("\"{}\"", dru_string(&w.layer));
                insert_rule(&mut rules, &format!("{RULE_PREFIX}impedance {net} {}", w.layer), Some(&layer), &format!("A.NetName == '{}'", quoted(net)), &format!("  (constraint track_width (min {}) (opt {}))", mm(w.min_mm), mm(w.opt_mm)));
            }
        } else if let (Some(w), true) = (r.current_width_mm, n.role != "plane") {
            let layer = r.inner_current_width_mm.is_some().then_some("outer");
            let only = format!("A.NetName == '{}'", quoted(net));
            insert_rule(&mut rules, &format!("{RULE_PREFIX}width {net}"), layer, &only, &format!("  (constraint track_width (min {}))", mm(w)));
            if let Some(wi) = r.inner_current_width_mm {
                insert_rule(&mut rules, &format!("{RULE_PREFIX}width {net} inner"), Some("inner"), &only, &format!("  (constraint track_width (min {}))", mm(wi)));
            }
        }
        if let Some(length) = r.max_length_mm {
            insert_rule(&mut rules, &format!("{RULE_PREFIX}length {net}"), None, &format!("A.NetName == '{}'", quoted(net)), &format!("  (constraint length (max {}))", mm(length)));
        }
        // No `intent: clearance` rule (round-1 leftover): a matching custom
        // `clearance` rule replaces both nets' class clearances, so it
        // checked an intent net next to an HV net at the intent value instead
        // of the HV class's larger one (kicad-cli 10.0.8,
        // reviews/review-fixes-2a-artefacts/intent-clearance, C1). The
        // `intent_<net>` class carries `clearance_mm`, and KiCad checks the
        // larger of the two classes' clearances.
    }
    rules
}

/// Rewrite a `.kicad_dru` so its `intent: …` rules are exactly `rules`,
/// leaving every other rule and comment as it was.
fn merge_dru(existing: Option<&str>, rules: &BTreeMap<String, String>) -> String {
    merge_managed_rules(existing, rules, RULE_PREFIX)
}

/// Fab limits are floors: KiCad lets a later rule override an earlier one
/// for the same constraint, so they go first in the file, where any user or
/// intent rule (an 0.8 mm power width, say) takes precedence over them.
fn merge_fab_rules(existing: Option<&str>, rules: &[(String, String)]) -> String {
    let none = BTreeMap::new();
    let content = merge_managed_rules(existing, &none, FAB_PREFIX);
    // In table order: within the fab set too, a later rule overrides an
    // earlier one, so general limits come before specific ones.
    let block: String = rules.iter().map(|(_, rule)| format!("{rule}\n")).collect();
    let insert_at = match content.find("(version") {
        Some(at) => content[at..].find('\n').map_or(content.len(), |end| at + end + 1),
        None => 0,
    };
    let mut out = content;
    out.insert_str(insert_at, &block);
    out
}

/// Rewrite a `.kicad_dru` so the rules whose names start with `prefix` are
/// exactly `rules`, leaving every other rule and comment as it was.
fn merge_managed_rules(existing: Option<&str>, rules: &BTreeMap<String, String>, prefix: &str) -> String {
    let mut content = existing.map(str::to_string).unwrap_or_else(|| "(version 1)\n".to_string());
    // Remove stale managed rules.
    loop {
        let names = managed_rule_names(&content, prefix);
        let Some(stale) = names.into_iter().find(|name| !rules.contains_key(name)) else { break };
        let Some((start, end)) = crate::tools::verification::named_rule_range(&content, &stale) else { break };
        let end = if content[end..].starts_with('\n') { end + 1 } else { end };
        content.replace_range(start..end, "");
    }
    for (name, rule) in rules {
        content = crate::tools::verification::upsert_named_rule(&content, name, rule);
    }
    if !content.ends_with('\n') {
        content.push('\n');
    }
    content
}

/// Names of the rules whose names start with `prefix`, as written between
/// the quotes (escapes kept, so each is the key `named_rule_range` finds).
/// Review B-F3: the name ends at the first unescaped `"`.
fn managed_rule_names(content: &str, prefix: &str) -> Vec<String> {
    let needle = format!("(rule \"{prefix}");
    let mut names = Vec::new();
    let mut rest = content;
    while let Some(at) = rest.find(&needle) {
        // Review 2b2 N-3: a rule in a comment line is no rule (KiCad's
        // parser and kicad_dru::strip_comments drop those lines).
        let line_start = rest[..at].rfind('\n').map_or(0, |i| i + 1);
        if rest[line_start..at].trim_start().starts_with('#') {
            rest = &rest[at + needle.len()..];
            continue;
        }
        let after = &rest[at + "(rule \"".len()..];
        let mut escaped = false;
        let end = after.char_indices().find(|&(_, c)| {
            let close = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            close
        });
        if let Some((end, _)) = end {
            names.push(after[..end].to_string());
        }
        rest = &rest[at + needle.len()..];
    }
    names
}

const CUSTOM_PREFIX: &str = "custom: ";
/// Board-wide minimums written as rules (Pass 31 review H1): kept **first**
/// in the file, so every fab, intent and custom rule overrides them, the way
/// Board Setup minimums sit under every rule.
const BOARD_MIN_PREFIX: &str = "board-min: ";
const SOURCE_COMMENT: &str = "# source: ";

/// One cited custom rule (Pass 31, board run #6): `apply_fab_rules`
/// `custom_rules`, written as `(rule "custom: <name>" <body>)` under a
/// `# source: …` line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CustomRule {
    pub name: String,
    pub body: String,
    pub source: String,
    pub prefix: &'static str,
}

impl CustomRule {
    fn text(&self) -> String {
        format!("{SOURCE_COMMENT}{}\n(rule \"{}{}\"\n  {})", self.source, self.prefix, self.name, self.body.trim())
    }
}

/// The custom rules a caller passed, checked: a one-line name and source,
/// and a body of `(constraint …)`, `(condition …)`, `(layer …)` and
/// `(severity …)` forms with at least one constraint.
pub(crate) fn parse_custom_rules(value: &Value) -> Result<Vec<CustomRule>, CallToolResult> {
    parse_rule_list(value, "custom_rules", CUSTOM_PREFIX)
}

fn parse_rule_list(value: &Value, field_name: &'static str, prefix: &'static str) -> Result<Vec<CustomRule>, CallToolResult> {
    let invalid = |_f: &str, reason: &str| invalid(field_name, reason);
    if value.is_null() {
        return Ok(Vec::new());
    }
    let items = value.as_array().ok_or_else(|| invalid(field_name, "must be an array of {name, rule, source}"))?;
    let mut out: Vec<CustomRule> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let field = |key: &str| item[key].as_str().map(str::trim).filter(|v| !v.is_empty());
        let (Some(name), Some(body), Some(source)) = (field("name"), field("rule"), field("source")) else {
            return Err(invalid("custom_rules", &format!("entry {i} needs a non-empty name, rule and source")));
        };
        if name.contains(['"', '\n', '\\']) || source.contains('\n') {
            return Err(invalid("custom_rules", &format!("entry {i}: name and source are one line, and the name has no quotes")));
        }
        let wrapped = format!("(rule \"x\" {body})");
        let tree = konnect_sexp::parse_sexp(&wrapped).map_err(|e| invalid("custom_rules", &format!("'{name}': the rule body does not parse ({e})")))?;
        let forms = tree.children().map(|c| &c[2..]).unwrap_or(&[]);
        if forms.is_empty() || wrapped.matches('(').count() != wrapped.matches(')').count() {
            return Err(invalid("custom_rules", &format!("'{name}': the rule body is empty or unbalanced")));
        }
        for form in forms {
            match form.head() {
                Some("constraint" | "condition" | "layer" | "severity") => {}
                other => return Err(invalid("custom_rules", &format!("'{name}': '{}' is not a rule form (constraint, condition, layer, severity)", other.unwrap_or("an atom")))),
            }
        }
        if !forms.iter().any(|f| f.head() == Some("constraint")) {
            return Err(invalid("custom_rules", &format!("'{name}': a rule needs at least one (constraint …)")));
        }
        if out.iter().any(|r| r.name == name) {
            return Err(invalid("custom_rules", &format!("'{name}' is named twice")));
        }
        out.push(CustomRule { name: name.to_string(), body: body.to_string(), source: source.to_string(), prefix });
    }
    Ok(out)
}

/// The byte range of a custom rule with the `# source:` lines just above it
/// and the newline after it.
fn custom_rule_span(content: &str, name: &str) -> Option<(usize, usize)> {
    let (mut start, end) = crate::tools::verification::named_rule_range(content, name)?;
    let end = if content[end..].starts_with('\n') { end + 1 } else { end };
    loop {
        let before = &content[..start];
        let line_start = before.trim_end_matches('\n').rfind('\n').map_or(0, |i| i + 1);
        let line = &before[line_start..];
        if line.starts_with(SOURCE_COMMENT) && before.ends_with('\n') {
            start = line_start;
        } else {
            break;
        }
    }
    Some((start, end))
}

/// Every custom rule, with its source lines, moved to the end of the file in
/// its order: KiCad gives the later rule priority, so a cited exception
/// overrides the fab floors and the intent rules (both writers call this).
fn keep_custom_last(content: &str) -> String {
    let mut text = content.to_string();
    let mut blocks = Vec::new();
    for name in managed_rule_names(content, CUSTOM_PREFIX) {
        if let Some((start, end)) = custom_rule_span(&text, &name) {
            blocks.push(text[start..end].trim_end().to_string());
            text.replace_range(start..end, "");
        }
    }
    if blocks.is_empty() {
        return content.to_string();
    }
    let mut out = text.trim_end().to_string();
    for block in blocks {
        out.push_str("\n\n");
        out.push_str(&block);
    }
    out.push('\n');
    out
}

/// Every board-minimum rule, with its source lines, moved to just after the
/// `(version …)` line, before the fab, intent and custom rules (review H1).
fn keep_board_minimums_first(content: &str) -> String {
    let mut text = content.to_string();
    let mut blocks = Vec::new();
    for name in managed_rule_names(content, BOARD_MIN_PREFIX) {
        if let Some((start, end)) = custom_rule_span(&text, &name) {
            blocks.push(text[start..end].trim_end().to_string());
            text.replace_range(start..end, "");
        }
    }
    if blocks.is_empty() {
        return content.to_string();
    }
    let insert_at = match text.find("(version") {
        Some(at) => text[at..].find('\n').map_or(text.len(), |end| at + end + 1),
        None => 0,
    };
    let block: String = blocks.iter().map(|b| format!("{b}\n")).collect();
    text.insert_str(insert_at, &block);
    text
}

/// Board minimums first, custom rules last: the order both writers keep.
pub(crate) fn arrange_managed(content: &str) -> String {
    keep_board_minimums_first(&keep_custom_last(content))
}

/// Custom rules that override the fab or intent rules for a whole constraint
/// (no net, class, part or area condition), named with the constraints they
/// mask (review H1): a broad rule kept last switches the managed rules off.
fn broad_custom_rules(content: &str, rules: &[CustomRule]) -> Vec<Value> {
    let managed_constraints = |prefix: &str| -> BTreeSet<String> {
        managed_rule_names(content, prefix)
            .into_iter()
            .filter_map(|n| crate::tools::verification::named_rule_range(content, &n).map(|(a, b)| content[a..b].to_string()))
            .flat_map(|t| constraint_names(&t))
            .collect()
    };
    let managed: BTreeSet<String> = managed_constraints(FAB_PREFIX).into_iter().chain(managed_constraints(RULE_PREFIX)).collect();
    let scoped = ["NetName", "A.Net", "B.Net", "NetClass", "memberOf", "intersects", "inside", "Reference", "hasNetclass", "hasComponentClass", "existsOnLayer", "Pad_Type", "Via_Type", "isPlated"];
    rules
        .iter()
        .filter(|r| !scoped.iter().any(|k| r.body.contains(k)))
        .filter_map(|r| {
            let masked: Vec<String> = constraint_names(&r.body).into_iter().filter(|c| managed.contains(c)).collect();
            (!masked.is_empty()).then(|| json!({
                "rule": format!("{}{}", r.prefix, r.name),
                "overrides": masked,
                "why": "it has no net, class, part or area condition and is kept last, so it overrides every fab and intent rule for these constraints in every DRC gate; for a board-wide minimum pass it in board_minimums (kept first) instead",
            }))
        })
        .collect()
}

fn constraint_names(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("(constraint ") {
        let after = &rest[at + "(constraint ".len()..];
        if let Some(name) = after.split(|c: char| c.is_whitespace() || c == ')').next() {
            out.push(name.to_string());
        }
        rest = after;
    }
    out
}

/// Custom rules written in place (or appended), then all custom rules kept
/// last. `replace`: custom rules not passed are removed; otherwise kept.
fn merge_custom_rules(existing: &str, rules: &[CustomRule], replace: bool) -> String {
    merge_prefixed(existing, rules, replace, CUSTOM_PREFIX)
}

fn merge_prefixed(existing: &str, rules: &[CustomRule], replace: bool, prefix: &str) -> String {
    let mut text = existing.to_string();
    if replace {
        let wanted: BTreeSet<String> = rules.iter().map(|r| format!("{prefix}{}", r.name)).collect();
        for name in managed_rule_names(existing, prefix) {
            if !wanted.contains(&name) {
                if let Some((start, end)) = custom_rule_span(&text, &name) {
                    text.replace_range(start..end, "");
                }
            }
        }
    }
    for rule in rules {
        let full = format!("{prefix}{}", rule.name);
        match custom_rule_span(&text, &full) {
            Some((start, end)) => text.replace_range(start..end, &format!("{}\n", rule.text())),
            None => {
                text = text.trim_end().to_string();
                text.push_str("\n\n");
                text.push_str(&rule.text());
                text.push('\n');
            }
        }
    }
    arrange_managed(&text)
}

/// Whether KiCad accepts the whole rules file. kicad-cli silently drops
/// every rule of a `.kicad_dru` with one bad rule (an unknown constraint, a
/// condition that does not parse: found while writing Pass 31), and every
/// DRC gate would then run on Board Setup defaults. A sentinel rule after
/// the file must fire on a one-track board. `Err`: why it could not be
/// checked (review B-L4: kicad-cli not configured, or the check itself
/// failed, are told apart).
pub(crate) async fn kicad_accepts_rules(cli: &str, dru: &str) -> Result<bool, String> {
    if cli.is_empty() {
        return Err("kicad-cli is not configured, so the rules file was not proved to load in KiCad; run run_drc after writing".into());
    }
    let failed = |what: &str, e: String| format!("the check that KiCad loads the rules file could not run ({what}: {e}), so it was not proved to load; run run_drc after writing");
    const BOARD: &str = "(kicad_pcb (version 20241229) (generator \"konnect\") (generator_version \"10.0\")\n  (general (thickness 1.6) (legacy_teardrops no))\n  (paper \"A4\")\n  (layers (0 \"F.Cu\" signal) (31 \"B.Cu\" signal) (44 \"Edge.Cuts\" user))\n  (setup (pad_to_mask_clearance 0))\n  (net 0 \"\") (net 1 \"S\")\n  (gr_rect (start 0 0) (end 20 20) (stroke (width 0.1) (type default)) (fill no) (layer \"Edge.Cuts\"))\n  (segment (start 5 10) (end 15 10) (width 0.2) (layer \"F.Cu\") (net 1))\n)\n";
    let dir = tempfile::tempdir().map_err(|e| failed("temporary folder", e.to_string()))?;
    let pcb = dir.path().join("sentinel.kicad_pcb");
    std::fs::write(&pcb, BOARD).map_err(|e| failed("sentinel board", e.to_string()))?;
    let text = format!("{}\n(rule \"konnect: rules-file sentinel\"\n  (condition \"A.Type == 'track'\")\n  (constraint track_width (min 1000mm)))\n", dru.trim_end());
    std::fs::write(pcb.with_extension("kicad_dru"), text).map_err(|e| failed("sentinel rules", e.to_string()))?;
    let report = crate::tools::cli::run_drc(cli, &pcb, false).await.map_err(|e| failed("kicad-cli drc", format!("{e:#}")))?;
    Ok(report.violations.iter().any(|v| v.description.contains("konnect: rules-file sentinel")))
}

/// Net classes in the `.kicad_pro`: one `intent_<net>` class per net with a
/// width or pair geometry, cloned from `Default` so every field KiCad expects
/// is present, plus an exact-name `netclass_patterns` entry. Stale
/// `intent_*` classes and patterns are removed.
/// `net_settings` as KiCad 10.0 writes it for a new project.
fn kicad_default_net_settings() -> Value {
    json!({
        "classes": [{
            "bus_width": 12, "clearance": 0.2, "diff_pair_gap": 0.25, "diff_pair_via_gap": 0.25,
            "diff_pair_width": 0.2, "line_style": 0, "microvia_diameter": 0.3, "microvia_drill": 0.1,
            "name": "Default", "pcb_color": "rgba(0, 0, 0, 0.000)", "priority": 2147483647,
            "schematic_color": "rgba(0, 0, 0, 0.000)", "track_width": 0.2, "tuning_profile": "",
            "via_diameter": 0.6, "via_drill": 0.3, "wire_width": 6
        }],
        "meta": { "version": 5 },
        "net_colors": {},
        "netclass_assignments": {},
        "netclass_patterns": []
    })
}

fn merge_netclasses(project: &mut Value, intent: &DesignIntent, reqs: &[NetRequirement]) -> anyhow::Result<Vec<String>> {
    // A project made by `create_project` (or never opened in KiCad) has no
    // net settings yet: start from KiCad 10's own defaults.
    let root = project.as_object_mut().context("project file is not a JSON object")?;
    if !root.get("net_settings").is_some_and(Value::is_object) {
        root.insert("net_settings".to_string(), kicad_default_net_settings());
    }
    let settings = project
        .get_mut("net_settings")
        .and_then(Value::as_object_mut)
        .context("project has no net_settings object")?;
    let default = settings
        .get("classes")
        .and_then(Value::as_array)
        .and_then(|classes| classes.iter().find(|c| c["name"] == "Default"))
        .cloned()
        .unwrap_or_else(|| json!({ "name": "Default", "clearance": 0.2, "track_width": 0.2, "via_diameter": 0.6, "via_drill": 0.3 }));
    let mut wanted: Vec<(String, String, Value)> = Vec::new();
    for r in reqs {
        if r.track_width_mm.is_none() && r.clearance_mm.is_none() {
            continue;
        }
        let class_name = format!("intent_{}", r.net.replace(['/', ' '], "_"));
        // Round-1 review L3: `/A/B` and `_A_B` (or `A B` and `A_B`) would
        // share one class.
        if let Some((other, _, _)) = wanted.iter().find(|(_, c, _)| *c == class_name) {
            bail!("intent nets '{other}' and '{}' would both get net class '{class_name}' ('/' and ' ' become '_'); rename one in the intent", r.net);
        }
        let mut class = default.clone();
        class["name"] = json!(class_name);
        class["priority"] = json!(0);
        if let Some(w) = r.track_width_mm {
            class["track_width"] = json!(w);
            if intent.nets[&r.net].role == "diff_pair" {
                class["diff_pair_width"] = json!(w);
            }
        }
        if let Some(g) = r.diff_pair_gap_mm {
            class["diff_pair_gap"] = json!(g);
        }
        if let Some(c) = r.clearance_mm {
            class["clearance"] = json!(c.max(class["clearance"].as_f64().unwrap_or(0.0)));
        }
        wanted.push((r.net.clone(), class_name, class));
    }
    let classes = settings.entry("classes").or_insert_with(|| json!([])).as_array_mut().context("net_settings.classes is not a list")?;
    classes.retain(|c| !c["name"].as_str().is_some_and(|n| n.starts_with("intent_")));
    classes.extend(wanted.iter().map(|(_, _, c)| c.clone()));
    let patterns = settings.entry("netclass_patterns").or_insert_with(|| json!([])).as_array_mut().context("netclass_patterns is not a list")?;
    let intent_nets: BTreeSet<&str> = wanted.iter().map(|(n, _, _)| n.as_str()).collect();
    patterns.retain(|p| {
        !(p["netclass"].as_str().is_some_and(|n| n.starts_with("intent_"))
            || p["pattern"].as_str().is_some_and(|n| intent_nets.contains(n) || intent_nets.iter().any(|net| netclass_pattern(net) == n)))
    });
    // Intent patterns go first so they win over broader user patterns. KiCad
    // matches a pattern as a wildcard or a regular expression (whole name,
    // case-sensitive): `A.B` also took AxB and `P+` took PP, while the
    // escaped `A\.B` and `P\+` take only their own net (kicad-cli 10.0.8,
    // reviews/review-fixes-2a-artefacts/intent-clearance/patterns-result.txt).
    let mut new_patterns: Vec<Value> = wanted.iter().map(|(net, class, _)| json!({ "netclass": class, "pattern": netclass_pattern(net) })).collect();
    new_patterns.append(patterns);
    *patterns = new_patterns;
    Ok(wanted.into_iter().map(|(_, class, _)| class).collect())
}

// ─── Tie limits ─────────────────────────────────────────────────────────────

/// The electrical budget a tie's routed connection is compared with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TieBudget {
    /// Per node (each shared net on its own): routed capacitance, pF.
    CapacitancePf(f64),
    /// Over the whole loop (supply leg + return leg): inductance, nH.
    LoopInductanceNh(f64),
}

/// A tie's limits with defaults from its kind, and where each came from.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct TieLimits {
    /// Pad edge to pad edge. `None` only when nothing resolves (an intent
    /// that never passed validation): the checks then report `unverified`,
    /// never a pass against "no limit".
    pub max_mm: Option<f64>,
    /// Routed track length per leg: the user's value, or the crystal guide.
    pub max_path_mm: Option<f64>,
    pub max_vias: Option<u32>,
    #[serde(skip)]
    pub budget: Option<TieBudget>,
    /// Length guide for a leg whose tracks have no line model (no reference
    /// plane), where the budget cannot be evaluated.
    pub unmodelled_path_mm: Option<f64>,
    pub sources: BTreeMap<String, String>,
}

impl TieLimits {
    fn budget_pf(&self) -> Option<f64> {
        match self.budget {
            Some(TieBudget::CapacitancePf(v)) => Some(v),
            _ => None,
        }
    }

    fn budget_nh(&self) -> Option<f64> {
        match self.budget {
            Some(TieBudget::LoopInductanceNh(v)) => Some(v),
            _ => None,
        }
    }

    /// The limits as the tools report them.
    fn to_json(&self) -> Value {
        json!({
            "max_mm": self.max_mm.map(r3),
            "max_path_mm": self.max_path_mm,
            "max_vias": self.max_vias,
            "budget_pf": self.budget_pf(),
            "budget_nh": self.budget_nh(),
            "unmodelled_path_mm": self.unmodelled_path_mm,
            "sources": self.sources,
        })
    }
}

/// Crystal: routed-trace capacitance budget per node, pF. AVR186 gives typical
/// PCB parasitics of 1 pF XTALIN–GND (2 pF XTALOUT); about half goes to the
/// crystal, load-capacitor and pin pads, leaving 0.5 pF for the trace.
const CRYSTAL_TRACE_PF: f64 = 0.5;
/// Crystal: routed length guide per node, mm, whatever the capacitance works
/// out to (Konnect judgement, WORKFLOW.md §5 item 6; the app notes only say
/// "as short as possible"). It also caps the budget on a board whose plane is
/// far away: there C′ is small and the 0.5 pF alone would allow 12 mm.
const CRYSTAL_PATH_MM: f64 = 6.0;
/// Decoupling capacitor: budget for the inductance of the whole connection
/// loop (supply leg + return leg: tracks, via barrels and the plane between
/// the vias), nH.
///
/// A Konnect judgement, not a published limit. No cited source gives a
/// number for the whole loop: Xilinx UG483 ch. 2 gives 0.3–4 nH for the
/// capacitor's own lands, traces and vias [docdb xilinx-ug483-7series-pcb],
/// which leaves out the pin's side and the plane. The figure is the 2 nH of
/// supply track this check allowed before (about 6 mm of 0.3 mm track) plus
/// the rest of a loop on a 1.6 mm four-layer board with a 1 mm core: two
/// vias a leg and the plane between them come to 3–4 nH there however close
/// the parts sit. On the three saved boards loops of capacitors placed at
/// their pins measure 2.7–5.3 nH and the ones routed far away 6–11 nH.
const DECOUPLING_LOOP_NH: f64 = 6.0;
/// Core-regulator capacitor (VCAP, VDDCR): the same reasoning from the 1 nH
/// of supply track allowed before (Konnect judgement; ST and Microchip only
/// say "as close as possible", "heavy, wide trace").
const CORE_REG_LOOP_NH: f64 = 5.0;
/// Placement distance defaults, pad edge to pad edge, mm (Konnect judgement:
/// `place_decoupling` puts a 100 nF bypass capacitor within 2.5 mm; no cited
/// source gives a number).
const DECOUPLING_PLACE_MM: f64 = 2.5;
const CORE_REG_PLACE_MM: f64 = 2.5;
/// Switching hot loop (`plane_exceptions`, Pass 18): track inductance budget
/// that its default path limit is derived from, nH (Konnect judgement).
const HOT_LOOP_NH: f64 = 1.0;

/// Defaults for a tie's kind on this stack; explicit tie values win.
pub(crate) fn tie_limits(tie: &Tie, layers: &LayerStack, planes: &BTreeSet<String>) -> TieLimits {
    let mut sources = BTreeMap::new();
    let outer = layers.copper.first().map(|c| c.0.clone()).unwrap_or_default();
    let model = layers.model(&outer, planes).ok();
    type Cited<T> = Option<(T, String)>;
    let mut budget = None;
    let mut unmodelled_path_mm = None;
    let (path, vias, place): (Cited<f64>, Cited<u32>, Cited<f64>) = match tie.kind.as_deref() {
        Some("crystal") => {
            budget = Some(TieBudget::CapacitancePf(CRYSTAL_TRACE_PF));
            let equivalent = match model {
                Some(m) => format!("≈ {:.1} mm of 0.2 mm track on {outer} at {:.3} pF/mm", CRYSTAL_TRACE_PF / m.per_mm(0.2).c_pf_per_mm, m.per_mm(0.2).c_pf_per_mm),
                None => format!("no line model for {outer}: only the length guide applies"),
            };
            sources.insert(
                "budget_pf".to_string(),
                format!("crystal: {CRYSTAL_TRACE_PF} pF of routed track per node, compared with Σ C′·len of every track of the net, the whole node, + 0.4 pF per via ({equivalent}); Microchip AVR186 typical parasitics (XTALIN 1 pF) less the pads [docdb microchip-avr186-oscillator-layout]"),
            );
            (
                Some((CRYSTAL_PATH_MM, format!("crystal: {CRYSTAL_PATH_MM} mm length guide per node (Konnect judgement, WORKFLOW.md §5 item 6); ST AN5711 §3.1, TI AM67 §8.3.1, LAN8742 routing checklist say only: as short as possible, outer layer"))),
                Some((0, "crystal: route on the outer layer over the ground plane, no vias (TI AM67 §8.3.1; LAN8742 routing checklist)".to_string())),
                Some((CRYSTAL_PATH_MM, "default: the crystal length guide (placement distance ≤ routed path)".to_string())),
            )
        }
        Some(kind @ ("core_regulator_cap" | "decoupling")) => {
            let (nh, place_mm, guide) = if kind == "decoupling" { (DECOUPLING_LOOP_NH, DECOUPLING_PLACE_MM, 6.0) } else { (CORE_REG_LOOP_NH, CORE_REG_PLACE_MM, 3.0) };
            budget = Some(TieBudget::LoopInductanceNh(nh));
            unmodelled_path_mm = Some(guide);
            sources.insert(
                "budget_nh".to_string(),
                format!("{kind}: {nh} nH for the whole loop, supply leg + return leg, tracks + via barrels + plane. A Konnect judgement, not a published limit: Xilinx UG483 gives 0.3–4 nH for a capacitor's own lands, traces and vias [docdb xilinx-ug483-7series-pcb], and ST AN5711 §7.4/§9.3 and the LAN8742 checklist give no number; read a result near the budget with its per-leg breakdown"),
            );
            sources.insert("unmodelled_path_mm".to_string(), format!("{kind}: length guide for a leg routed where no reference plane gives a line model (WORKFLOW.md §5 item 6); such a leg is never a pass"));
            (
                None,
                Some((1, format!("{kind}: at most one via on a leg routed as tracks (the cap on the other side at the pin's via); ST AN5711 Fig. 20: fewer vias. Not applied to a leg carried by a plane, whose two vias are in the inductance"))),
                Some((place_mm, format!("{kind}: default {place_mm} mm pad edge to pad edge (Konnect judgement, as place_decoupling's 100 nF default; give max_mm for a bulk capacitor)"))),
            )
        }
        _ => (None, None, None),
    };
    let max_path_mm = match (tie.max_path_mm, path) {
        (Some(v), _) => {
            sources.insert("max_path_mm".into(), "user".into());
            Some(v)
        }
        (None, Some((v, why))) => {
            sources.insert("max_path_mm".into(), why);
            Some(v)
        }
        _ => None,
    };
    let max_vias = match (tie.max_vias, vias) {
        (Some(v), _) => {
            sources.insert("max_vias".into(), "user".into());
            Some(v)
        }
        (None, Some((v, why))) => {
            sources.insert("max_vias".into(), why);
            Some(v)
        }
        _ => None,
    };
    let max_mm = match (tie.max_mm, place, max_path_mm) {
        (Some(v), _, _) => {
            sources.insert("max_mm".into(), "user".into());
            Some(v)
        }
        (None, Some((v, why)), _) => {
            sources.insert("max_mm".into(), why);
            Some(v)
        }
        (None, None, Some(v)) => {
            // The pad-edge distance can be no more than the routed path.
            sources.insert("max_mm".into(), "default: the path limit (placement distance ≤ routed path)".into());
            Some(v)
        }
        (None, None, None) => {
            sources.insert("max_mm".into(), "none: the tie gives no max_mm, max_path_mm or known kind".into());
            None
        }
    };
    TieLimits { max_mm, max_path_mm, max_vias, budget, unmodelled_path_mm, sources }
}

/// Every tie's resolved limits.
fn tie_requirements(intent: &DesignIntent, board: Option<&SexpNode>) -> Vec<Value> {
    let (layers, planes, _) = stack_and_planes(intent, board);
    intent
        .ties
        .iter()
        .map(|t| {
            let mut row = tie_limits(t, &layers, &planes).to_json();
            row["part"] = json!(t.part);
            row["to"] = json!(t.to);
            row["pin"] = json!(t.pin);
            row["kind"] = json!(t.kind);
            row
        })
        .collect()
}

// ─── Checking the board ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
struct Check {
    kind: &'static str,
    subject: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Value::is_null")]
    measured: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    required: Value,
    detail: String,
}

/// A routed piece of copper: (start, end, width_mm, layer).
type Segment = ((f64, f64), (f64, f64), f64, String);
/// A footprint's courtyard: (reference, bbox, back side, anchor, rotation).
type Courtyard = (String, Rect, bool, (f64, f64), f64);
/// A pad's net and outline.
type PadOutline = (Option<String>, Vec<(f64, f64)>);

struct NetCopper {
    segments: Vec<Segment>,
    has_zone: bool,
}

/// A curved track, sampled as chords.
pub(crate) struct ArcTrack {
    pub net: String,
    pub layer: String,
    pub width: f64,
    pub uuid: Option<String>,
    pub points: Vec<(f64, f64)>,
}

pub(crate) fn arc_tracks(tree: &SexpNode) -> Vec<ArcTrack> {
    let table = konnect_sexp::board::net_table(tree);
    tree.find_all("arc")
        .into_iter()
        .filter_map(|arc| {
            let point = |tag: &str| arc.find(tag).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?)));
            Some(ArcTrack {
                points: sample_arc(point("start")?, point("mid")?, point("end")?, 16),
                // `(net "GND")` (KiCad 10) or `(net 3)` through the table (KiCad ≤ 9).
                net: table.item_net(arc)?,
                layer: arc.find_str("layer").unwrap_or("").to_string(),
                width: arc.find_f64("width").unwrap_or(0.2),
                uuid: arc.find_str("uuid").map(str::to_string),
            })
        })
        .collect()
}

fn board_copper(tree: &SexpNode) -> BTreeMap<String, NetCopper> {
    let mut nets: BTreeMap<String, NetCopper> = BTreeMap::new();
    fn entry<'a>(nets: &'a mut BTreeMap<String, NetCopper>, net: &str) -> &'a mut NetCopper {
        nets.entry(net.to_string()).or_insert_with(|| NetCopper { segments: vec![], has_zone: false })
    }
    for t in konnect_sexp::board::tracks(tree).items {
        if let Some(net) = &t.net {
            entry(&mut nets, net).segments.push(((t.x1, t.y1), (t.x2, t.y2), t.width, t.layer.clone()));
        }
    }
    for arc in arc_tracks(tree) {
        let target = entry(&mut nets, &arc.net);
        for w in arc.points.windows(2) {
            target.segments.push((w[0], w[1], arc.width, arc.layer.clone()));
        }
    }
    for zone in konnect_sexp::board::zones(tree).items {
        if let Some(net) = &zone.net {
            entry(&mut nets, net).has_zone = true;
        }
    }
    nets
}

/// Filled pieces of `net`'s zones per layer, as the board file holds them
/// (`filled_polygon`). Empty when no zone of the net is filled: a file saved
/// before the fill, or changed since. KiCad removes or keeps unconnected
/// islands by the zone's own setting; every piece left counts.
fn pour_pieces(tree: &SexpNode, net: &str) -> BTreeMap<String, usize> {
    let mut pieces = BTreeMap::new();
    let table = konnect_sexp::board::net_table(tree);
    for zone in tree.find_all("zone") {
        if table.item_net(zone).as_deref() != Some(net) {
            continue;
        }
        for fill in zone.find_all("filled_polygon") {
            if let Some(layer) = fill.find_str("layer") {
                *pieces.entry(layer.to_string()).or_insert(0) += 1;
            }
        }
    }
    pieces
}

/// A net's routed copper as `check_design_intent` measures it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RoutedLength {
    /// Tracks and arcs, vias excluded.
    pub mm: f64,
    /// Pads the tracks and vias do not join: the length is partial.
    pub unjoined: Vec<String>,
    pub pads: usize,
    pub vias: usize,
    pub max_skew_mm: Option<f64>,
}

pub(crate) fn routed_length(tree: &SexpNode, intent: &DesignIntent, net: &str) -> Option<RoutedLength> {
    let copper = board_copper(tree);
    let mine = copper.get(net).filter(|c| !c.segments.is_empty())?;
    let pads = copper_pads(tree);
    let vias = konnect_sexp::board::vias(tree).items;
    let (layers, _, _) = stack_and_planes(intent, Some(tree));
    Some(RoutedLength {
        mm: length(&mine.segments),
        unjoined: unjoined_pads(net, mine, &pads, &vias, &layers),
        pads: pads.iter().filter(|p| p.net.as_deref() == Some(net)).count(),
        vias: vias.iter().filter(|v| v.net.as_deref() == Some(net)).count(),
        max_skew_mm: requirements_on(intent, Some(tree)).into_iter().find(|r| r.net == net).and_then(|r| r.max_skew_mm),
    })
}

fn length(segments: &[Segment]) -> f64 {
    segments.iter().map(|(a, b, _, _)| (b.0 - a.0).hypot(b.1 - a.1)).sum()
}

fn r3(v: f64) -> f64 {
    // `+ 0.0` turns −0 (an empty sum) into 0.
    (v * 1000.0).round() / 1000.0 + 0.0
}

/// Plating thickness assumed for via barrels (mm): JLCPCB's typical hole wall.
const VIA_PLATING_MM: f64 = 0.020;

/// The voltage-drop result over routed copper.
#[derive(Debug)]
struct DropResult {
    drop_mv: f64,
    worst_pad: String,
    /// Load pads no routed path reaches (fed through a zone, or not routed).
    unreachable: Vec<String>,
    temp_c: f64,
}

/// One conducting piece of a net's routed copper, between two graph nodes.
#[derive(Debug, Clone)]
enum EdgeKind {
    /// A straight run of track on one layer (arcs arrive pre-sampled).
    Track { len: f64, width: f64, layer: String },
    /// A via barrel between two consecutive copper layers; `via` indexes the
    /// net's vias so a path can count distinct vias.
    Barrel { via: usize, height: f64, drill: f64 },
    /// A pad joining a node that lies on it, or a via's copper joining a
    /// track end inside its annulus (no length).
    Pad,
}

/// A net's routed copper as a graph. Nodes are per layer; a via joins the
/// layers it spans through its barrel; a track end, via or pad centre lying on
/// another segment splits it (a T); a surface pad joins its own layer, a
/// through pad every layer. Each pad is a node of its own, named `REF.PAD`.
/// Zones are not modelled.
struct NetGraph {
    edges: Vec<(usize, usize, EdgeKind)>,
    /// Per node: (neighbour, edge index).
    adj: Vec<Vec<(usize, usize)>>,
    pads: Vec<(String, usize)>,
    /// Per node: its copper layer (`None` for a pad node).
    layer: Vec<Option<String>>,
    /// Per node: its position (a pad node sits at its pad's centre).
    pos: Vec<(f64, f64)>,
}

impl NetGraph {
    fn pad(&self, name: &str) -> Option<usize> {
        self.pads.iter().find(|(n, _)| n == name).map(|(_, node)| *node)
    }

    /// Multi-source Dijkstra with `weight` per edge: each node's distance and
    /// the edge it was reached by.
    fn shortest(&self, starts: &[usize], weight: impl Fn(&EdgeKind) -> f64) -> (Vec<f64>, Vec<Option<usize>>) {
        self.shortest_from(starts, |_, _, e| weight(e))
    }

    /// [`Self::shortest`] with a weight that also sees the step's nodes
    /// (from, to); an infinite weight blocks the step.
    fn shortest_from(&self, starts: &[usize], weight: impl Fn(usize, usize, &EdgeKind) -> f64) -> (Vec<f64>, Vec<Option<usize>>) {
        let count = self.adj.len();
        let mut dist = vec![f64::INFINITY; count];
        let mut via: Vec<Option<usize>> = vec![None; count];
        #[derive(PartialEq)]
        struct State(f64, usize);
        impl Eq for State {}
        impl PartialOrd for State {
            fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(o)) }
        }
        impl Ord for State {
            fn cmp(&self, o: &Self) -> std::cmp::Ordering { o.0.total_cmp(&self.0) }
        }
        let mut heap = BinaryHeap::new();
        for &s in starts {
            dist[s] = 0.0;
            heap.push(State(0.0, s));
        }
        while let Some(State(d, u)) = heap.pop() {
            if d > dist[u] {
                continue;
            }
            for &(v, e) in &self.adj[u] {
                let nd = d + weight(u, v, &self.edges[e].2);
                if nd < dist[v] {
                    dist[v] = nd;
                    via[v] = Some(e);
                    heap.push(State(nd, v));
                }
            }
        }
        (dist, via)
    }

    /// The path from a start to `node`, start first, following `via` back:
    /// the start node and each (edge, node reached).
    fn path(&self, via: &[Option<usize>], node: usize) -> (usize, Vec<(&EdgeKind, usize)>) {
        let mut out = Vec::new();
        let mut at = node;
        while let Some(e) = via[at] {
            let (a, b, kind) = &self.edges[e];
            out.push((kind, at));
            at = if *a == at { *b } else { *a };
            if out.len() > self.edges.len() {
                break;
            }
        }
        out.reverse();
        (at, out)
    }
}

fn pad_centre(pad: &CopperPad) -> (f64, f64) {
    (pad.corners.iter().map(|c| c.0).sum::<f64>() / 4.0, pad.corners.iter().map(|c| c.1).sum::<f64>() / 4.0)
}

fn net_graph(net: &str, copper: &NetCopper, pads: &[CopperPad], vias: &[konnect_sexp::board::Via], layers: &LayerStack) -> NetGraph {
    let snap = |p: (f64, f64)| ((p.0 * 100.0).round() as i64, (p.1 * 100.0).round() as i64);
    type NodeKey = (String, (i64, i64));
    let mut ids: HashMap<NodeKey, usize> = HashMap::new();
    let node = |layer: &str, p: (f64, f64), ids: &mut HashMap<NodeKey, usize>| {
        let next = ids.len();
        *ids.entry((layer.to_string(), snap(p))).or_insert(next)
    };
    let net_pads: Vec<&CopperPad> = pads.iter().filter(|p| p.net.as_deref() == Some(net)).collect();
    let net_vias: Vec<&konnect_sexp::board::Via> = vias.iter().filter(|v| v.net.as_deref() == Some(net)).collect();
    // The layers a via spans, in stack order.
    let span = |v: &konnect_sexp::board::Via| -> Vec<String> {
        let idx: Vec<usize> = v.layers.iter().filter_map(|l| layers.index(l)).collect();
        match (idx.iter().min(), idx.iter().max()) {
            (Some(&a), Some(&b)) => (a..=b).map(|i| layers.copper[i].0.clone()).collect(),
            _ => Vec::new(),
        }
    };
    // Points that split a segment on a layer, with how far off the centreline
    // their copper reaches: other track ends (their half width), vias (their
    // radius), pad centres (0; a pad the track crosses is split below).
    /// A split point and how far its copper reaches off the centreline.
    type Split = ((f64, f64), f64);
    let mut splits: HashMap<&str, Vec<Split>> = HashMap::new();
    for (a, b, w, layer) in &copper.segments {
        splits.entry(layer.as_str()).or_default().extend([(*a, w / 2.0), (*b, w / 2.0)]);
    }
    for pad in &net_pads {
        let centre = pad_centre(pad);
        for (layer, list) in splits.iter_mut() {
            if !pad.smd || *layer == pad.layer {
                list.push((centre, 0.0));
            }
        }
    }
    let via_spans: Vec<Vec<String>> = net_vias.iter().map(|v| span(v)).collect();
    for (v, layers_of) in net_vias.iter().zip(&via_spans) {
        for l in layers_of {
            if let Some(list) = splits.get_mut(l.as_str()) {
                list.push(((v.x, v.y), v.size / 2.0));
            }
        }
    }
    let mut edges: Vec<(usize, usize, EdgeKind)> = Vec::new();
    for (a, b, w, layer) in &copper.segments {
        let len = (b.0 - a.0).hypot(b.1 - a.1);
        if len < 1e-9 {
            continue;
        }
        let (ux, uy) = ((b.0 - a.0) / len, (b.1 - a.1) / len);
        let mut cuts: Vec<f64> = vec![0.0, len];
        for (p, reach) in splits.get(layer.as_str()).into_iter().flatten() {
            let t = (p.0 - a.0) * ux + (p.1 - a.1) * uy;
            let off = ((p.0 - a.0) * uy - (p.1 - a.1) * ux).abs();
            if t > 1e-3 && t < len - 1e-3 && off <= w / 2.0 + reach + 1e-6 {
                cuts.push(t);
            }
        }
        // A track crossing a pad (neither end in it) gets a node inside the pad.
        for pad in net_pads.iter().filter(|p| !p.smd || p.layer == layer.as_str()) {
            let ends_in = [*a, *b].iter().any(|e| outlines_meet(&[*e, *e, *e], &pad.outline, 0.02));
            if ends_in {
                continue;
            }
            if let Some((t0, t1)) = clip_convex(*a, *b, &pad.outline) {
                let t = (t0 + t1) / 2.0 * len;
                if t > 1e-3 && t < len - 1e-3 {
                    cuts.push(t);
                }
            }
        }
        cuts.sort_by(f64::total_cmp);
        cuts.dedup_by(|x, y| (*x - *y).abs() < 1e-3);
        for pair in cuts.windows(2) {
            let (t0, t1) = (pair[0], pair[1]);
            let p0 = (a.0 + ux * t0, a.1 + uy * t0);
            let p1 = (a.0 + ux * t1, a.1 + uy * t1);
            let (i0, i1) = (node(layer, p0, &mut ids), node(layer, p1, &mut ids));
            edges.push((i0, i1, EdgeKind::Track { len: t1 - t0, width: *w, layer: layer.clone() }));
        }
    }
    // Via barrels between consecutive spanned layers.
    for (k, (v, layers_of)) in net_vias.iter().zip(&via_spans).enumerate() {
        for pair in layers_of.windows(2) {
            let (i, j) = (layers.index(&pair[0]).unwrap_or(0), layers.index(&pair[1]).unwrap_or(0));
            let height = layers.gaps.get(i.min(j)).map_or(0.2, |g| g.thickness_mm);
            let (a, b) = (node(&pair[0], (v.x, v.y), &mut ids), node(&pair[1], (v.x, v.y), &mut ids));
            edges.push((a, b, EdgeKind::Barrel { via: k, height, drill: v.drill }));
        }
    }
    // Copper that touches without sharing a snapped node (KiCad connects it;
    // the 0.01 mm snap does not): a track node inside a via's annulus (plus
    // its half width) joins the via; overlapping track nodes are joined below.
    let on_layer: Vec<(NodeKey, usize)> = ids.iter().map(|(k, v)| (k.clone(), *v)).collect();
    let mut node_width = vec![0.0f64; ids.len()];
    let mut track_degree = vec![0usize; ids.len()];
    for (a, b, kind) in &edges {
        if let EdgeKind::Track { width, .. } = kind {
            for n in [*a, *b] {
                node_width[n] = node_width[n].max(*width);
                track_degree[n] += 1;
            }
        }
    }
    let key_point = |key: &(i64, i64)| (key.0 as f64 / 100.0, key.1 as f64 / 100.0);
    for (v, layers_of) in net_vias.iter().zip(&via_spans) {
        for l in layers_of {
            let centre = node(l, (v.x, v.y), &mut ids);
            for ((layer, key), other) in &on_layer {
                let p = key_point(key);
                if layer == l && *other != centre && (p.0 - v.x).hypot(p.1 - v.y) <= v.size / 2.0 + node_width[*other] / 2.0 + 1e-6 {
                    edges.push((centre, *other, EdgeKind::Pad));
                }
            }
        }
    }
    // Track nodes whose copper overlaps, (w1 + w2) / 2 apart or less, without
    // an edge between them: joined by a `Track` edge as long as their
    // distance. Every node takes part, not only a dangling end joined to its
    // nearest node: an end's nearest node can be its own neighbour (a last
    // piece shorter than the gap), and a corner can touch another track too.
    // Because the join has its real length, joining the close nodes of one
    // finely segmented track (an arc) cannot shorten a path below the
    // straight line through copper that is there.
    let mut linked: BTreeSet<(usize, usize)> = edges.iter().map(|(a, b, _)| (*a.min(b), *a.max(b))).collect();
    let cell = node_width.iter().copied().fold(0.1_f64, f64::max);
    let bucket = |p: (f64, f64)| ((p.0 / cell).floor() as i64, (p.1 / cell).floor() as i64);
    /// Track nodes by (layer, grid cell): (position, node).
    type Grid<'a> = HashMap<(&'a str, (i64, i64)), Vec<((f64, f64), usize)>>;
    let mut grid: Grid = HashMap::new();
    for ((layer, key), n) in &on_layer {
        if track_degree[*n] > 0 {
            let p = key_point(key);
            grid.entry((layer.as_str(), bucket(p))).or_default().push((p, *n));
        }
    }
    for ((layer, key), n) in &on_layer {
        if track_degree[*n] == 0 {
            continue;
        }
        let p = key_point(key);
        let (cx, cy) = bucket(p);
        for (dx, dy) in (-1..=1).flat_map(|dx| (-1..=1).map(move |dy| (dx, dy))) {
            for (q, m) in grid.get(&(layer.as_str(), (cx + dx, cy + dy))).into_iter().flatten() {
                let d = (q.0 - p.0).hypot(q.1 - p.1);
                if m > n && d <= (node_width[*n] + node_width[*m]) / 2.0 + 1e-6 && linked.insert((*n, *m)) {
                    edges.push((*n, *m, EdgeKind::Track { len: d, width: node_width[*n].min(node_width[*m]), layer: layer.clone() }));
                }
            }
        }
    }
    // How far each node's copper reaches around it: half the widest track
    // through it, or a via's radius at its centre.
    let mut reach: Vec<f64> = (0..ids.len()).map(|n| node_width.get(n).map_or(0.0, |w| w / 2.0)).collect();
    for (v, layers_of) in net_vias.iter().zip(&via_spans) {
        for l in layers_of {
            if let Some(&n) = ids.get(&(l.clone(), snap((v.x, v.y)))) {
                reach[n] = reach[n].max(v.size / 2.0);
            }
        }
    }
    // Pads join every node on their layers whose copper touches them: a
    // track end or via centre on the pad, and a via annulus or track end
    // overlapping its edge (UG483 p.30: the via butted against the land
    // [docdb xilinx-ug483-7series-pcb]; KiCad connects overlapping copper).
    let endpoint_list: Vec<(NodeKey, usize)> = ids.iter().map(|(k, v)| (k.clone(), *v)).collect();
    let mut pad_nodes: Vec<(String, usize)> = Vec::new();
    let mut pad_centres: Vec<(f64, f64)> = Vec::new();
    for pad in &net_pads {
        let pad_node = ids.len() + pad_nodes.len();
        pad_nodes.push((format!("{}.{}", pad.reference, pad.number), pad_node));
        pad_centres.push(pad_centre(pad));
        for ((layer, key), endpoint) in &endpoint_list {
            if pad.smd && layer != pad.layer {
                continue;
            }
            let p = (key.0 as f64 / 100.0, key.1 as f64 / 100.0);
            if outlines_meet(&[p, p, p], &pad.outline, reach[*endpoint].max(0.02) + 1e-6) {
                edges.push((pad_node, *endpoint, EdgeKind::Pad));
            }
        }
    }
    let mut adj = vec![Vec::new(); ids.len() + pad_nodes.len()];
    for (e, (a, b, _)) in edges.iter().enumerate() {
        adj[*a].push((*b, e));
        adj[*b].push((*a, e));
    }
    let mut layer = vec![None; adj.len()];
    let mut pos = vec![(0.0, 0.0); adj.len()];
    let first_pad = ids.len();
    for ((l, key), id) in ids {
        layer[id] = Some(l);
        pos[id] = (key.0 as f64 / 100.0, key.1 as f64 / 100.0);
    }
    for (k, c) in pad_centres.into_iter().enumerate() {
        pos[first_pad + k] = c;
    }
    NetGraph { edges, adj, pads: pad_nodes, layer, pos }
}

/// The pads of `net` that its routed tracks and vias do not join to the
/// rest (`REF.PAD`, at most 10 named): empty when the copper joins them all,
/// or when the net has fewer than two pads. Zones are not modelled, so a net
/// joined only through a pour is reported as not joined (review B-F4).
fn unjoined_pads(net: &str, copper: &NetCopper, pads: &[CopperPad], vias: &[konnect_sexp::board::Via], layers: &LayerStack) -> Vec<String> {
    let graph = net_graph(net, copper, pads, vias, layers);
    let Some(&(_, first)) = graph.pads.first() else { return Vec::new() };
    let (dist, _) = graph.shortest(&[first], |_| 1.0);
    let mut open: Vec<String> = graph.pads.iter().filter(|(_, node)| !dist[*node].is_finite()).map(|(name, _)| name.clone()).collect();
    if open.is_empty() {
        return open;
    }
    // Name the side that is cut off: the smaller group, with the first pad's
    // group named instead when that is smaller.
    if open.len() * 2 > graph.pads.len() {
        open = graph.pads.iter().filter(|(_, node)| dist[*node].is_finite()).map(|(name, _)| name.clone()).collect();
    }
    open.sort();
    open.truncate(10);
    open
}

/// Worst-case voltage drop from `source` to each pad of the net through the
/// routed tracks and vias (Dijkstra on resistance over [`net_graph`]),
/// assuming the full current flows along each path: conservative for a net
/// with several loads. Copper is taken at 25 °C plus the allowed rise. Zones
/// are not modelled.
fn voltage_drop(
    net: &str,
    n: &NetIntent,
    copper: &NetCopper,
    pads: &[CopperPad],
    vias: &[konnect_sexp::board::Via],
    layers: &LayerStack,
) -> Result<DropResult, String> {
    let (src_ref, src_pad) = n.source.as_deref().and_then(|s| s.split_once('.')).ok_or("no source")?;
    let current = n.current_a.ok_or("no current_a")?;
    let temp_c = 25.0 + n.max_temp_rise_c.unwrap_or(10.0);
    let oz = |layer: &str| layers.index(layer).map_or(1.0, |i| layers.copper[i].1 / eecalc::MM_PER_OZ);
    let graph = net_graph(net, copper, pads, vias, layers);
    let resistance = |e: &EdgeKind| match e {
        EdgeKind::Track { len, width, layer } => eecalc::trace_resistance(*len, *width, oz(layer), temp_c, None).result.resistance_ohm,
        EdgeKind::Barrel { height, drill, .. } => {
            let circumference = std::f64::consts::PI * (drill + VIA_PLATING_MM);
            eecalc::trace_resistance(*height, circumference, VIA_PLATING_MM / eecalc::MM_PER_OZ, temp_c, None).result.resistance_ohm
        }
        EdgeKind::Pad => 0.0,
    };
    let start = graph.pad(&format!("{src_ref}.{src_pad}")).ok_or_else(|| format!("source pad {src_ref}.{src_pad} is not on net {net}"))?;
    let (dist, _) = graph.shortest(&[start], resistance);
    let loads: Vec<&(String, usize)> = graph.pads.iter().filter(|(_, node)| *node != start).collect();
    let unreachable: Vec<String> = loads.iter().filter(|(_, node)| !dist[*node].is_finite()).map(|(name, _)| name.clone()).collect();
    if loads.is_empty() {
        return Err("the net has no load pad besides the source".to_string());
    }
    // No reachable load still reports which loads are cut off.
    let (worst, r) = loads
        .iter()
        .filter(|(_, node)| dist[*node].is_finite())
        .map(|(name, node)| (name.clone(), dist[*node]))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap_or_default();
    Ok(DropResult { drop_mv: current * r * 1000.0, worst_pad: worst, unreachable, temp_c })
}

// ─── Routed tie legs ────────────────────────────────────────────────────────

/// μ/2π for a non-magnetic board, nH per mm (2·10⁻⁷ H/m).
const MU_OVER_2PI_NH_PER_MM: f64 = 0.2;
/// Capacitance one via adds to a node, pF: Johnson measured 0.37–0.40 pF for
/// a 10 mil via with 24 mil pads through FR-4 planes [docdb
/// johnson-sigcon-via-inductance-2]. One geometry, used as a round figure.
const VIA_PF: f64 = 0.4;

/// Inductance of `h` mm of via barrel of this drill, nH.
///
/// Johnson, "Via Inductance" [docdb johnson-sigcon-via-inductance]: a via
/// and one return via `s` apart make a loop of (μ/2π)·h·2·ln(s/r), each via
/// contributing half of the flux, so one barrel is (μ/2π)·h·ln(s/r). With no
/// known return via the return is taken at s = 2e·h, which is formula [7.9]
/// of *High-Speed Digital Design*, L = 5.08·h·[ln(4h/d) + 1] nH (inches) —
/// "a gross approximation" in Johnson's words, and the larger of the two, so
/// it is also the cap. "Via Inductance II" checks the first form against
/// measurements [docdb johnson-sigcon-via-inductance-2].
fn barrel_nh(h: f64, drill: f64, return_mm: Option<f64>) -> f64 {
    let r = (drill / 2.0).max(0.01);
    let far = 2.0 * std::f64::consts::E * h;
    let s = return_mm.map_or(far, |s| s.min(far)).max(2.0 * r);
    MU_OVER_2PI_NH_PER_MM * h * (s / r).ln()
}

/// Inductance of the plane between two vias `span` mm apart, for one leg of
/// a loop whose other conductor is `h` mm away, nH: the same flux integral,
/// (μ/2π)·h·ln(span/r) per leg. It agrees with the spreading inductance of a
/// plane pair, μ0·h per square (Xilinx UG483 Table 2-10: 130 pH/square at
/// 102 µm [docdb xilinx-ug483-7series-pcb]).
fn plane_nh(h: f64, span: f64, drill: f64) -> f64 {
    let r = (drill / 2.0).max(0.01);
    if span <= r {
        0.0
    } else {
        MU_OVER_2PI_NH_PER_MM * h * (span / r).ln()
    }
}

/// A via used by a walk: its index in the net's vias, position, the barrel
/// length traversed and its drill.
#[derive(Debug, Clone, Copy)]
struct BarrelUse {
    via: usize,
    at: (f64, f64),
    height: f64,
    drill: f64,
}

/// What a path over a net's graph adds up to.
#[derive(Debug, Clone, Default)]
struct Walk {
    /// Track length (via barrels excluded).
    path_mm: f64,
    /// Track length on layers without a line model (no reference plane).
    unmodelled_mm: f64,
    /// Σ L′·len and Σ C′·len over the modelled tracks, each at its own width.
    track_nh: f64,
    track_pf: f64,
    /// Copper layers in path order.
    layers: Vec<String>,
    barrels: Vec<BarrelUse>,
}

impl Walk {
    /// Follow `pred` back from `end`: the start node and what the path holds.
    fn of(graph: &NetGraph, pred: &[Option<usize>], end: usize, layers: &LayerStack, planes: &BTreeSet<String>) -> (usize, Walk) {
        let (start, steps) = graph.path(pred, end);
        let mut models: HashMap<&str, Option<crate::tools::layer_stack::LineModel>> = HashMap::new();
        let mut w = Walk::default();
        let barrel = |k: Option<&(&EdgeKind, usize)>| matches!(k, Some((EdgeKind::Barrel { .. }, _)));
        for (i, &(e, reached)) in steps.iter().enumerate() {
            // Copper layers in path order, including a layer a via lands on
            // straight into a pad, but not the inner layers a via passes through.
            let passing = barrel(Some(&steps[i])) && barrel(steps.get(i + 1));
            if let (Some(l), false) = (&graph.layer[reached], passing) {
                if w.layers.last() != Some(l) {
                    w.layers.push(l.clone());
                }
            }
            match e {
                EdgeKind::Track { len, width, layer } => {
                    w.path_mm += len;
                    match models.entry(layer.as_str()).or_insert_with(|| layers.model(layer, planes).ok()) {
                        Some(m) => {
                            let pm = m.per_mm(*width);
                            w.track_nh += pm.l_nh_per_mm * len;
                            w.track_pf += pm.c_pf_per_mm * len;
                        }
                        None => w.unmodelled_mm += len,
                    }
                }
                EdgeKind::Barrel { via, height, drill } => match w.barrels.iter_mut().find(|b| b.via == *via) {
                    Some(b) => b.height += height,
                    None => w.barrels.push(BarrelUse { via: *via, at: graph.pos[reached], height: *height, drill: *drill }),
                },
                EdgeKind::Pad => {}
            }
        }
        (start, w)
    }
}

/// One conductor of a tie between the tied part and its target on one net:
/// routed tracks and vias all the way, or a stub and via at each end with
/// the net's plane between them.
#[derive(Debug, Clone, Serialize)]
struct TiePath {
    net: String,
    /// `tracks` or `plane`.
    carried_by: &'static str,
    from_pad: String,
    to_pad: String,
    /// Track length along the leg (via barrels and plane excluded).
    path_mm: f64,
    vias: u32,
    /// Via barrel length along the leg.
    via_barrel_mm: f64,
    /// Copper layers in path order, from the part to the pin.
    layers: Vec<String>,
    /// Plane leg: distance between the two vias that drop to the plane,
    /// through the plane layer's copper (review fixes 3, G-M4 rest).
    #[serde(skip_serializing_if = "Option::is_none")]
    plane_span_mm: Option<f64>,
    /// Plane leg: the straight centre-to-centre distance of the two vias.
    #[serde(skip_serializing_if = "Option::is_none")]
    plane_span_straight_mm: Option<f64>,
    /// Plane leg: how much shorter the way through copper may be (the grid's
    /// uncertainty; 0 when the straight line is all copper).
    #[serde(skip_serializing_if = "Option::is_none")]
    plane_span_band_mm: Option<f64>,
    /// Plane leg: how the span was measured (`through_fill`, or why straight).
    #[serde(skip_serializing_if = "Option::is_none")]
    plane_span_measure: Option<&'static str>,
    /// Plane leg: the inductance the span's band can take off (nH).
    #[serde(skip)]
    plane_band_nh: f64,
    /// Plane leg: the two vias are not joined through the plane's copper
    /// within the search reach, or are beyond it (the straight span stood in).
    #[serde(skip)]
    plane_span_open: Option<&'static str>,
    /// Σ L′·len over the tracks whose layer has a line model.
    track_inductance_nh: f64,
    /// Σ over the via barrels, see [`barrel_nh`].
    via_inductance_nh: f64,
    /// Plane leg: see [`plane_nh`]. `None` on a plane leg when no second
    /// plane fixes the loop height, and then the estimate is a lower bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    plane_inductance_nh: Option<f64>,
    /// Tracks + via barrels + plane. A lower bound when `unmodelled_mm` > 0.
    est_inductance_nh: f64,
    /// Σ C′·len over the modelled tracks plus [`VIA_PF`] per via.
    est_capacitance_pf: f64,
    /// A pF budget (crystal): the whole node, Σ C′·len over every track of
    /// the net plus [`VIA_PF`] per via of the net, path or not (AVR186's
    /// "XTALIN to ground 1pF" is the node's parasitic capacitance
    /// [docdb microchip-avr186-oscillator-layout]).
    #[serde(skip_serializing_if = "Option::is_none")]
    net_capacitance_pf: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    net_track_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    net_vias: Option<u32>,
    /// Track of the net on layers without a line model, left out of
    /// `net_capacitance_pf`.
    #[serde(skip_serializing_if = "Option::is_none")]
    net_unmodelled_mm: Option<f64>,
    /// Track length on layers without a line model (no reference plane),
    /// left out of both estimates.
    unmodelled_mm: f64,
    #[serde(skip)]
    barrels: Vec<BarrelUse>,
    /// Plane leg: the plane's layer.
    #[serde(skip)]
    plane_layer: Option<String>,
    /// Plane leg: the plane's zone has no fill in the file, so the outline
    /// stood in for the copper.
    #[serde(skip)]
    plane_unfilled: bool,
}

impl TiePath {
    fn new(net: &str, carried_by: &'static str, from_pad: String, to_pad: String, walk: Walk) -> Self {
        let mut vias: Vec<usize> = walk.barrels.iter().map(|b| b.via).collect();
        vias.sort_unstable();
        vias.dedup();
        let mut leg = TiePath {
            net: net.to_string(),
            carried_by,
            from_pad,
            to_pad,
            path_mm: r3(walk.path_mm),
            vias: vias.len() as u32,
            via_barrel_mm: r3(walk.barrels.iter().map(|b| b.height).sum()),
            layers: walk.layers,
            plane_span_mm: None,
            plane_span_straight_mm: None,
            plane_span_band_mm: None,
            plane_span_measure: None,
            plane_band_nh: 0.0,
            plane_span_open: None,
            track_inductance_nh: walk.track_nh,
            via_inductance_nh: 0.0,
            plane_inductance_nh: None,
            est_inductance_nh: 0.0,
            est_capacitance_pf: r3(walk.track_pf + VIA_PF * vias.len() as f64),
            net_capacitance_pf: None,
            net_track_mm: None,
            net_vias: None,
            net_unmodelled_mm: None,
            unmodelled_mm: r3(walk.unmodelled_mm),
            barrels: walk.barrels,
            plane_layer: None,
            plane_unfilled: false,
        };
        leg.estimate(&[], None);
        leg
    }

    /// Work out the inductance, given the vias of the tie's other legs (the
    /// nearest one is each barrel's return) and, for a plane leg, the
    /// distance to the conductor that closes the loop.
    fn estimate(&mut self, return_vias: &[(f64, f64)], plane_height: Option<f64>) {
        self.via_inductance_nh = self
            .barrels
            .iter()
            .map(|b| {
                let nearest = return_vias.iter().map(|v| (v.0 - b.at.0).hypot(v.1 - b.at.1)).filter(|d| *d > 1e-6).fold(f64::INFINITY, f64::min);
                barrel_nh(b.height, b.drill, nearest.is_finite().then_some(nearest))
            })
            .sum();
        let drill = self.barrels.iter().map(|b| b.drill).fold(f64::INFINITY, f64::min);
        let drill = if drill.is_finite() { drill } else { 0.3 };
        self.plane_inductance_nh = match (self.plane_span_mm, plane_height) {
            (Some(span), Some(h)) => Some(plane_nh(h, span, drill)),
            _ => None,
        };
        self.plane_band_nh = match (self.plane_span_mm, self.plane_span_band_mm, plane_height) {
            (Some(span), Some(band), Some(h)) if band > 0.0 => plane_nh(h, span, drill) - plane_nh(h, (span - band).max(0.0), drill),
            _ => 0.0,
        };
        self.est_inductance_nh = self.track_inductance_nh + self.via_inductance_nh + self.plane_inductance_nh.unwrap_or(0.0);
    }

    /// The inductance estimate leaves something out, so it is a lower bound.
    fn lower_bound_only(&self) -> bool {
        self.unmodelled_mm > 0.0 || (self.carried_by == "plane" && (self.plane_inductance_nh.is_none() || self.plane_span_open.is_some()))
    }

    fn rounded(mut self) -> Self {
        for v in [&mut self.track_inductance_nh, &mut self.via_inductance_nh, &mut self.est_inductance_nh] {
            *v = r3(*v);
        }
        self.plane_inductance_nh = self.plane_inductance_nh.map(r3);
        self
    }
}

/// Shortest routed path (by length, barrels counted at their height) from any
/// of `from` to any of `to` over `net`'s [`net_graph`]. `None` when routed copper does not join them.
fn tie_path(graph: &NetGraph, net: &str, from: &[&CopperPad], to: &[&CopperPad], layers: &LayerStack, planes: &BTreeSet<String>) -> Option<TiePath> {
    tie_path_with(graph, net, from, to, layers, planes, false)
}

/// [`tie_path`]; with `no_vias` the search may not use via barrels, so a
/// shorter path through vias cannot hide a valid same-layer one.
fn tie_path_with(graph: &NetGraph, net: &str, from: &[&CopperPad], to: &[&CopperPad], layers: &LayerStack, planes: &BTreeSet<String>, no_vias: bool) -> Option<TiePath> {
    let name = |p: &CopperPad| format!("{}.{}", p.reference, p.number);
    let starts: Vec<(String, usize)> = from.iter().filter_map(|p| graph.pad(&name(p)).map(|n| (name(p), n))).collect();
    let start_nodes: Vec<usize> = starts.iter().map(|s| s.1).collect();
    let (dist, pred) = graph.shortest(&start_nodes, |e| match e {
        EdgeKind::Barrel { .. } if no_vias => f64::INFINITY,
        _ => length_weight(e),
    });
    let (to_pad, end) = to
        .iter()
        .filter_map(|p| graph.pad(&name(p)).map(|n| (name(p), n)))
        .filter(|(_, n)| dist[*n].is_finite())
        .min_by(|a, b| dist[a.1].total_cmp(&dist[b.1]))?;
    let (at, walk) = Walk::of(graph, &pred, end, layers, planes);
    let from_pad = starts.iter().find(|s| s.1 == at).map(|s| s.0.clone()).unwrap_or_default();
    Some(TiePath::new(net, "tracks", from_pad, to_pad, walk))
}

fn length_weight(e: &EdgeKind) -> f64 {
    match e {
        EdgeKind::Track { len, .. } => *len,
        EdgeKind::Barrel { height, .. } => *height,
        EdgeKind::Pad => 0.0,
    }
}

/// The leg of a tie that a plane carries: from the part's pads to the
/// nearest via that drops into the net's pour on an inner layer, across the
/// plane, and from a via in the same plane to the target's pads. `None` when
/// either end has no routed way to such a via. A via counts when the zone's
/// filled copper reaches it; a zone without a fill in the file is read by
/// its outline and the leg is marked `plane_unfilled` (a lower bound,
/// judged unverified).
fn plane_leg(
    graph: &NetGraph,
    net: &str,
    from: &[&CopperPad],
    to: &[&CopperPad],
    zone: Option<&ZoneLayers>,
    layers: &LayerStack,
    planes: &BTreeSet<String>,
) -> Option<TiePath> {
    let zone = zone?;
    // Graph nodes where a via of the net sits in the net's pour on an inner layer.
    let mut drops: Vec<(usize, usize, &str)> = Vec::new();
    for (a, b, kind) in &graph.edges {
        let EdgeKind::Barrel { via, .. } = kind else { continue };
        for n in [*a, *b] {
            let at = graph.pos[n];
            let Some(layer) = graph.layer[n].as_deref() else { continue };
            let poured = zone.touches_point(layer, at, 0.0);
            if poured && !layers.is_outer(layer) && !drops.iter().any(|d| d.0 == n) {
                drops.push((n, *via, layer));
            }
        }
    }
    let name = |p: &CopperPad| format!("{}.{}", p.reference, p.number);
    // The nearest drop from a set of pads, optionally on one layer only.
    // (pad name, the walk, the drop's node, the plane's layer).
    let stub = |pads: &[&CopperPad], on: Option<&str>| -> Option<(String, Walk, usize, String)> {
        let starts: Vec<(String, usize)> = pads.iter().filter_map(|p| graph.pad(&name(p)).map(|n| (name(p), n))).collect();
        let (dist, pred) = graph.shortest(&starts.iter().map(|s| s.1).collect::<Vec<_>>(), length_weight);
        let (node, _, layer) = drops
            .iter()
            .filter(|d| dist[d.0].is_finite() && on.is_none_or(|l| l == d.2))
            .min_by(|x, y| dist[x.0].total_cmp(&dist[y.0]))?;
        let (at, walk) = Walk::of(graph, &pred, *node, layers, planes);
        let pad = starts.iter().find(|s| s.1 == at).map(|s| s.0.clone()).unwrap_or_default();
        Some((pad, walk, *node, layer.to_string()))
    };
    // Each plane layer the drops reach, nearest stub from both ends on that
    // layer; the lowest-inductance leg wins (the near side's nearest drop
    // may be on a layer the far side does not reach, or reaches further).
    let mut plane_layers: Vec<&str> = drops.iter().map(|d| d.2).collect();
    plane_layers.sort_unstable();
    plane_layers.dedup();
    plane_layers
        .into_iter()
        .filter_map(|layer| {
            let (from_pad, near, drop_a, plane_layer) = stub(from, Some(layer))?;
            let (to_pad, far, drop_b, _) = stub(to, Some(layer))?;
            Some(plane_leg_on(graph, net, zone, (from_pad, near, drop_a), (to_pad, far, drop_b), plane_layer))
        })
        .min_by(|x, y| x.est_inductance_nh.total_cmp(&y.est_inductance_nh).then(x.path_mm.total_cmp(&y.path_mm)))
}

/// A plane leg from its two stubs (pad, walk, drop node) on `plane_layer`.
fn plane_leg_on(graph: &NetGraph, net: &str, zone: &ZoneLayers, (from_pad, near, drop_a): (String, Walk, usize), (to_pad, far, drop_b): (String, Walk, usize), plane_layer: String) -> TiePath {
    let (a, b) = (graph.pos[drop_a], graph.pos[drop_b]);
    let mut walk = near;
    walk.path_mm += far.path_mm;
    walk.unmodelled_mm += far.unmodelled_mm;
    walk.track_nh += far.track_nh;
    walk.track_pf += far.track_pf;
    for l in far.layers.iter().rev() {
        if walk.layers.last() != Some(l) {
            walk.layers.push(l.clone());
        }
    }
    // The same via from both ends is one barrel: its two runs, one from
    // each side down to the plane's layer, do not overlap and add up.
    for barrel in far.barrels {
        match walk.barrels.iter_mut().find(|x| x.via == barrel.via) {
            Some(x) => x.height += barrel.height,
            None => walk.barrels.push(barrel),
        }
    }
    let mut leg = TiePath::new(net, "plane", from_pad, to_pad, walk);
    leg.plane_unfilled = !zone.has_fill(&plane_layer);
    // Review fixes 3 (G-M4 rest): the span through the plane's copper (a
    // slot or a split between the vias makes it long), as the same-layer
    // pour join; the straight span beside it.
    let straight = (a.0 - b.0).hypot(a.1 - b.1);
    let polys: Vec<&[Pt]> = zone.copper(&plane_layer).iter().map(|p| p.as_slice()).collect();
    let field = CopperField::from_source(&polys, &[a, a, a], POUR_PATH_REACH_MM);
    // To a circle of one grid step round the far via's centre (a point
    // alone falls between cell centres), that step added back.
    let r = field.step();
    let through = field.measure_to(&[b, b, b], r).map(|t| crate::tools::copper_path::Through { mm: t.mm + r, band_mm: t.band_mm });
    leg.plane_span_straight_mm = Some(r3(straight));
    match through {
        Some(t) => {
            leg.plane_span_mm = Some(r3(t.mm.max(straight)));
            leg.plane_span_band_mm = Some(r3(t.band_mm));
            leg.plane_span_measure = Some("through_fill");
        }
        None => {
            leg.plane_span_mm = Some(r3(straight));
            leg.plane_span_band_mm = Some(0.0);
            let why = if straight > POUR_PATH_REACH_MM {
                "straight: the vias are further apart than the 15 mm search reach, so the way through the plane's copper was not measured (a lower bound)"
            } else {
                "straight: the two vias are not joined through the plane layer's copper within 15 mm (a split or a slot), so the straight span is a lower bound"
            };
            leg.plane_span_measure = Some(why);
            leg.plane_span_open = Some(why);
        }
    }
    leg.plane_layer = Some(plane_layer);
    leg
}

/// Dielectric between two copper layers of the stack, mm.
fn layer_distance(layers: &LayerStack, a: &str, b: &str) -> Option<f64> {
    let (i, j) = (layers.index(a)?, layers.index(b)?);
    Some(layers.gaps.get(i.min(j)..i.max(j))?.iter().map(|g| g.thickness_mm).sum())
}

/// One leg of a tie as judged: the measured path (when there is one) and the verdict.
struct LegResult {
    net: String,
    /// `pass`, `fail`, `unverified`, or `not_judged` (a plane net of a tie
    /// whose limit is not about it).
    status: &'static str,
    detail: String,
    leg: Option<TiePath>,
}

impl LegResult {
    fn to_json(&self) -> Value {
        let mut v = self.leg.clone().map(|l| serde_json::to_value(l.rounded()).unwrap_or(Value::Null)).filter(Value::is_object).unwrap_or_else(|| json!({ "net": self.net }));
        v["status"] = json!(self.status);
        v["detail"] = json!(self.detail);
        v
    }
}

/// The routed-path check of one tie: every leg that matters, measured, and
/// one verdict that no unmeasured leg can overturn.
///
/// - `decoupling`, `core_regulator_cap`: the loop. Every net of the part is a
///   leg to the target (the pin's net to the pin, the others to any pad of the
///   target). A leg is the lower-inductance of its routed track path and its
///   path through the net's plane. The legs' inductances add up and are
///   compared with the budget. A leg that cannot be measured leaves the check
///   `unverified`, unless what was measured already exceeds the budget.
/// - `crystal` and ties with only `max_path_mm` / `max_vias`: every shared
///   net is a leg and each must meet the limits on its own (a crystal's two
///   nodes each have their budget). Plane nets are not judged, unless the tie
///   names a pin on one.
#[allow(clippy::too_many_arguments)]
fn tie_path_check(
    tie: &Tie,
    limits: &TieLimits,
    subject: &str,
    part: &[&CopperPad],
    target: &[&CopperPad],
    all_pads: &[CopperPad],
    intent: &DesignIntent,
    copper: &BTreeMap<String, NetCopper>,
    vias: &[konnect_sexp::board::Via],
    zones: &[konnect_sexp::board::ZoneOutline],
    fills: &BTreeMap<String, ZoneLayers>,
    layers: &LayerStack,
    planes: &BTreeSet<String>,
    graphs: &mut HashMap<String, NetGraph>,
) -> Check {
    let empty = NetCopper { segments: vec![], has_zone: false };
    let mut required = limits.to_json();
    if let Some(o) = required.as_object_mut() {
        o.remove("max_mm");
    }
    let done = |status: &'static str, measured: Value, detail: String| Check { kind: "tie_path", subject: subject.to_string(), status, measured, required: required.clone(), detail };
    let pin_nets: BTreeSet<&str> = target.iter().filter_map(|p| p.net.as_deref()).collect();
    let part_nets: BTreeSet<&str> = part.iter().filter_map(|p| p.net.as_deref()).collect();
    if !part_nets.iter().any(|n| pin_nets.contains(n)) {
        return done("unverified", Value::Null, "the part shares no net with the pin, so there is no path to measure".to_string());
    }
    let inductive = limits.budget_nh().is_some();
    let inner_pour = |net: &str| zones.iter().any(|z| z.net.as_deref() == Some(net) && z.layers.iter().any(|l| layers.index(l).is_some() && !layers.is_outer(l)));
    let is_plane_net = |net: &str| intent.nets.get(net).is_some_and(|n| n.role == "plane") || inner_pour(net);
    // Why a net of a crystal tie is its ground or return, not an oscillator
    // node: a zone, a `plane` / `power` role, or a ground-like name.
    let crystal_return = |net: &str| -> Option<String> {
        if tie.kind.as_deref() != Some("crystal") {
            return None;
        }
        if let Some(role) = intent.nets.get(net).map(|n| n.role.as_str()).filter(|r| *r == "plane" || *r == "power") {
            return Some(format!("role {role}"));
        }
        if zones.iter().any(|z| z.net.as_deref() == Some(net)) {
            return Some("it has a zone".to_string());
        }
        // A ground name (GND, AGND, GND_PA, VSSA, 0V; not XTAL_GND_SENSE),
        // and the net goes on past the oscillator: to pads of parts other
        // than the crystal, its target and the load capacitors (capacitors
        // on another net of the crystal).
        let base = net.rsplit('/').next().unwrap_or(net).to_ascii_uppercase();
        let ground_name = base == "GND" || base.ends_with("GND") || base.starts_with("GND") || base.starts_with("VSS") || base == "0V";
        if !ground_name {
            return None;
        }
        let crystal_nets: BTreeSet<&str> = all_pads.iter().filter(|p| p.reference == tie.part).filter_map(|p| p.net.as_deref()).filter(|n| *n != net).collect();
        let load_cap = |r: &str| ref_kind(r) == "capacitor" && all_pads.iter().any(|p| p.reference == r && p.net.as_deref().is_some_and(|n| crystal_nets.contains(n)));
        let beyond: BTreeSet<&str> = all_pads
            .iter()
            .filter(|p| p.net.as_deref() == Some(net) && p.reference != tie.part && p.reference != tie.to && !load_cap(&p.reference))
            .map(|p| p.reference.as_str())
            .collect();
        (!beyond.is_empty()).then(|| format!("a ground name, and it reaches {}", beyond.into_iter().take(3).collect::<Vec<_>>().join(", ")))
    };
    fn on_net<'a>(pads: &[&'a CopperPad], net: &str) -> Vec<&'a CopperPad> {
        pads.iter().copied().filter(|p| p.net.as_deref() == Some(net)).collect()
    }
    let mut results: Vec<LegResult> = Vec::new();
    // Nets whose zone might carry a leg that was measured over tracks only.
    let mut unmeasured_zone: Vec<String> = Vec::new();
    for net in &part_nets {
        let shared = pin_nets.contains(net);
        if !inductive && !shared {
            continue;
        }
        let from = on_net(part, net);
        // The pin's own net goes to the pin; a return net to any pad of the target.
        let to: Vec<&CopperPad> = if shared { on_net(target, net) } else { all_pads.iter().filter(|p| p.reference == tie.to && p.net.as_deref() == Some(*net)).collect() };
        let c = copper.get(*net).unwrap_or(&empty);
        if !inductive && tie.pin.is_none() && is_plane_net(net) {
            results.push(LegResult { net: net.to_string(), status: "not_judged", detail: "a plane net: its connection is each pad's via to the plane, not a routed path between the two parts".to_string(), leg: None });
            continue;
        }
        // A crystal's ground (a 4-pin can's case pins, the load caps'
        // return): the pF budget and length guide are for the oscillator
        // nodes, XTALIN and XTALOUT (AVR186 [docdb microchip-avr186-oscillator-layout]);
        // the whole ground net is not a node.
        if let (Some(why), true) = (crystal_return(net), !inductive && tie.pin.is_none()) {
            results.push(LegResult { net: net.to_string(), status: "not_judged", detail: format!("the crystal's ground or return net ({why}): the pF budget and path guide are for the oscillator nodes"), leg: None });
            continue;
        }
        if to.is_empty() {
            results.push(LegResult { net: net.to_string(), status: "unverified", detail: format!("{} has no pad on {net}, so this leg of the loop cannot be measured", tie.to), leg: None });
            continue;
        }
        // One graph per net for the whole check: a plane net is a leg of many ties.
        let graph = &*graphs.entry(net.to_string()).or_insert_with(|| net_graph(net, c, all_pads, vias, layers));
        let tracks = tie_path(graph, net, &from, &to, layers, planes);
        let plane = if inductive { plane_leg(graph, net, &from, &to, fills.get(*net), layers, planes) } else { None };
        // Copper that could carry the leg without being measured: any zone
        // for a tie measured over tracks only; for a loop, a pour on an outer
        // layer, an inner pour a through-hole pad sits in directly, or an
        // inner pour that a via of the net drops into although `plane_leg`
        // found no way through it from both ends (surface pads joined to it
        // in a way the track graph misses). A zone could only shorten the
        // leg, so a failure over it is not proven. An inner pour no via or
        // through-hole pad of the net reaches carries nothing.
        let outer_pour = zones.iter().any(|z| z.net.as_deref() == Some(*net) && z.layers.iter().any(|l| layers.is_outer(l)));
        let through_hole = from.iter().chain(&to).any(|p| !p.smd);
        let inner_drop = fills.get(*net).is_some_and(|z| {
            vias.iter().filter(|v| v.net.as_deref() == Some(*net)).any(|v| via_lands_on(z, v, layers).iter().any(|(l, _)| !layers.is_outer(l)))
        });
        if c.has_zone && plane.is_none() && (!inductive || outer_pour || through_hole || inner_drop) {
            unmeasured_zone.push(net.to_string());
        }
        let leg = match (tracks, plane) {
            (Some(t), Some(p)) => Some(if p.est_inductance_nh < t.est_inductance_nh { p } else { t }),
            (t, p) => t.or(p),
        };
        match leg {
            Some(leg) => results.push(LegResult { net: net.to_string(), status: "pass", detail: String::new(), leg: Some(leg) }),
            None if c.has_zone => results.push(LegResult {
                net: net.to_string(),
                status: "unverified",
                detail: if inductive {
                    format!("no routed track path, and no via of {net} inside its inner-layer pour is reached by tracks from both pads (an outer-layer pour or a through-hole pad in the plane is not measured)")
                } else {
                    format!("no routed track path joins the part and the pin; net {net} has a zone that may carry the connection (zone paths are not measured)")
                },
                leg: None,
            }),
            None => results.push(LegResult { net: net.to_string(), status: "unverified", detail: "no path found in the track graph between the part and the target (not routed, or joined in a way the graph does not model)".to_string(), leg: None }),
        }
    }

    // Inductance of each leg, now that every leg's vias are known.
    let via_sets: Vec<Vec<(f64, f64)>> = results.iter().map(|r| r.leg.as_ref().map(|l| l.barrels.iter().map(|b| b.at).collect()).unwrap_or_default()).collect();
    let plane_layers: Vec<Option<String>> = results.iter().map(|r| r.leg.as_ref().and_then(|l| l.plane_layer.clone())).collect();
    for (i, result) in results.iter_mut().enumerate() {
        let Some(leg) = result.leg.as_mut() else { continue };
        let others: Vec<(f64, f64)> = via_sets.iter().enumerate().filter(|(j, _)| *j != i).flat_map(|(_, v)| v.iter().copied()).collect();
        // The loop height of a plane leg: to the nearest other plane, be it
        // another leg's plane or a reference plane of the stack.
        let height = leg.plane_layer.as_ref().and_then(|mine| {
            plane_layers
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .filter_map(|(_, l)| l.as_deref())
                .chain(planes.iter().map(String::as_str))
                .filter(|l| *l != mine.as_str())
                .filter_map(|l| layer_distance(layers, mine, l))
                .min_by(f64::total_cmp)
        });
        leg.estimate(&others, height);
    }

    let mut over: Vec<String> = Vec::new();
    // Some excess stands whatever the unmeasured zones do: a zone can only
    // shorten the leg of its own net.
    let mut proven = false;
    let zone_leg = |net: &str| unmeasured_zone.iter().any(|n| n == net);
    let mut open: Vec<String> = Vec::new();
    let mut measured = json!({});
    if inductive {
        let budget = limits.budget_nh().unwrap_or(f64::INFINITY);
        let legs: Vec<&TiePath> = results.iter().filter_map(|r| r.leg.as_ref()).collect();
        let total: f64 = legs.iter().map(|l| l.est_inductance_nh).sum();
        // Review fixes 3 (G-M4 rest): over the budget by less than the
        // plane spans' measuring band is unverified, not fail.
        let band_nh: f64 = legs.iter().map(|l| l.plane_band_nh).sum();
        if total > budget && total - band_nh <= budget {
            open.push(format!("loop inductance {} nH is over the {budget} nH budget by less than the plane span's measuring band ({} nH): check it in KiCad", r3(total), r3(band_nh)));
        } else if total > budget {
            over.push(format!("loop inductance {} nH > {budget} nH", r3(total)));
            // The legs a zone could shorten taken out, the rest still exceeds.
            let fixed: f64 = legs.iter().filter(|l| !zone_leg(&l.net)).map(|l| l.est_inductance_nh).sum();
            proven |= fixed > budget;
        }
        for leg in &legs {
            if let Some(max) = limits.max_path_mm.filter(|m| leg.path_mm > *m) {
                over.push(format!("{}: path {} mm > {max} mm", leg.net, leg.path_mm));
                proven |= !zone_leg(&leg.net);
            }
            if let Some(max) = limits.max_vias.filter(|m| leg.carried_by == "tracks" && leg.vias > *m) {
                over.push(format!("{}: {} vias > {max}", leg.net, leg.vias));
                proven |= !zone_leg(&leg.net);
            }
            if leg.unmodelled_mm > 0.0 {
                match limits.unmodelled_path_mm.filter(|m| leg.path_mm > *m) {
                    Some(guide) => {
                        over.push(format!("{}: {} mm of track has no reference plane and the path {} mm exceeds the {guide} mm guide", leg.net, leg.unmodelled_mm, leg.path_mm));
                        proven |= !zone_leg(&leg.net);
                    }
                    None => open.push(format!("{}: {} mm of track has no reference plane, so its inductance is not in the estimate", leg.net, leg.unmodelled_mm)),
                }
            } else if let Some(why) = leg.plane_span_open.filter(|_| leg.plane_inductance_nh.is_some()) {
                open.push(format!("{}: plane span {why}", leg.net));
            } else if leg.lower_bound_only() {
                open.push(format!("{}: no second plane fixes the loop height, so the plane between the vias is not in the estimate", leg.net));
            }
            if leg.plane_unfilled {
                open.push(format!("{}: the zone on {} has no fill in the file, so its outline stood in for the plane (refill zones and check again)", leg.net, leg.plane_layer.as_deref().unwrap_or("?")));
            }
        }
        for r in results.iter().filter(|r| r.leg.is_none()) {
            open.push(format!("{}: {}", r.net, r.detail));
        }
        measured["loop_inductance_nh"] = json!(r3(total));
    } else {
        for r in results.iter_mut() {
            let Some(leg) = r.leg.as_mut() else {
                if r.status == "unverified" {
                    open.push(format!("{}: {}", r.net, r.detail));
                }
                continue;
            };
            let mut leg_over = Vec::new();
            if let Some(max) = limits.budget_pf() {
                // The whole node: every track and via of the net, not only
                // the path (a stub left beside a short path loads the pin too).
                let c = copper.get(r.net.as_str()).unwrap_or(&empty);
                let mut lc = LcSum::new(layers, planes);
                for (a, b, w, layer) in &c.segments {
                    lc.add(layer, *w, (b.0 - a.0).hypot(b.1 - a.1));
                }
                let net_vias = vias.iter().filter(|v| v.net.as_deref() == Some(r.net.as_str())).count() as u32;
                let pf = r3(lc.c_pf + VIA_PF * net_vias as f64);
                leg.net_capacitance_pf = Some(pf);
                leg.net_track_mm = Some(r3(length(&c.segments)));
                leg.net_vias = Some(net_vias);
                leg.net_unmodelled_mm = Some(r3(lc.unmodelled_mm));
                if pf > max {
                    // More copper (a zone) only adds to the node's capacitance.
                    proven = true;
                    leg_over.push(format!("{pf} pF > {max} pF on the whole node ({} mm of track, {net_vias} vias)", r3(length(&c.segments))));
                }
                // Track with no reference plane is left out of C, so a pF
                // budget cannot pass on it: fail above the length guide, else
                // unverified.
                if lc.unmodelled_mm > 0.0 {
                    match limits.unmodelled_path_mm.filter(|m| leg.path_mm > *m) {
                        Some(guide) => leg_over.push(format!("{} mm of track has no reference plane and the path {} mm exceeds the {guide} mm guide", r3(lc.unmodelled_mm), leg.path_mm)),
                        None => open.push(format!("{}: {} mm of track has no reference plane, so its capacitance is not in the estimate", r.net, r3(lc.unmodelled_mm))),
                    }
                }
            }
            let leg = &*leg;
            if let Some(max) = limits.max_path_mm.filter(|m| leg.path_mm > *m) {
                leg_over.push(format!("path {} mm > {max} mm", leg.path_mm));
            }
            if let Some(max) = limits.max_vias.filter(|m| leg.vias > *m) {
                leg_over.push(format!("{} vias > {max}", leg.vias));
            }
            if !leg_over.is_empty() {
                proven |= !zone_leg(&r.net);
                r.status = "fail";
                r.detail = leg_over.join(", ");
                over.push(format!("{}: {}", r.net, r.detail));
            }
        }
        if !results.iter().any(|r| r.leg.is_some() || r.status == "unverified") {
            let why: Vec<String> = results.iter().filter(|r| r.status == "not_judged").map(|r| format!("{}: {}", r.net, r.detail)).collect();
            open.push(format!("no net the part shares with the target is judged ({}); name a pin to check a routed path", why.join("; ")));
        }
    }
    // The leg the top-level fields describe: the worst judged one, else the first measured.
    let governing = results
        .iter()
        .filter(|r| r.leg.is_some())
        .max_by(|a, b| (a.status == "fail").cmp(&(b.status == "fail")).then(a.leg.as_ref().map_or(0.0, |l| l.path_mm).total_cmp(&b.leg.as_ref().map_or(0.0, |l| l.path_mm))));
    if let Some(leg) = governing.and_then(|r| r.leg.clone()) {
        if let (Some(m), Value::Object(fields)) = (measured.as_object_mut(), serde_json::to_value(leg.rounded()).unwrap_or(Value::Null)) {
            m.extend(fields);
        }
    }
    // A zone could only shorten a leg, so a pass stands; a failure over a
    // net whose zone was not measured is not proven.
    let status = if !over.is_empty() {
        if proven { "fail" } else { "unverified" }
    } else if !open.is_empty() {
        "unverified"
    } else {
        "pass"
    };
    if inductive {
        for r in results.iter_mut().filter(|r| r.leg.is_some()) {
            r.status = "measured";
        }
    }
    measured["legs"] = Value::Array(results.iter().map(LegResult::to_json).collect());
    let mut detail = match (inductive, status) {
        (true, _) => "loop = every net of the part to the target; each leg is the lower-inductance of its routed tracks and its path through the net's plane; L = Σ L′·len of the tracks at their own width and layer + via barrels (Johnson: (μ/2π)·h·ln(s/r), return at the nearest via of another leg, at most 2e·h) + the plane between the vias".to_string(),
        (false, _) => "every shared net is a leg and each must meet the limits; a pF budget is for the whole node: C = Σ C′·len of every track of the net at its own width and layer + 0.4 pF per via of the net (est_capacitance_pf is the path's share)".to_string(),
    };
    if !over.is_empty() {
        detail.push_str(&format!("; exceeds the limit: {}", over.join("; ")));
    }
    if !open.is_empty() {
        detail.push_str(&format!("; not verified: {}", open.join("; ")));
    }
    if !unmeasured_zone.is_empty() {
        detail.push_str(&format!("; net {} also has a zone that is not measured and may join the pads more directly", unmeasured_zone.join(", ")));
    }
    done(status, measured, detail)
}

/// Σ L′·len and Σ C′·len over track runs, each at its own width on its
/// layer's line model; runs on a layer with no model (no reference plane)
/// add to `unmodelled_mm` instead.
struct LcSum<'a> {
    layers: &'a LayerStack,
    planes: &'a BTreeSet<String>,
    models: HashMap<String, Option<crate::tools::layer_stack::LineModel>>,
    l_nh: f64,
    c_pf: f64,
    modelled: bool,
    unmodelled_mm: f64,
}

impl<'a> LcSum<'a> {
    fn new(layers: &'a LayerStack, planes: &'a BTreeSet<String>) -> Self {
        Self { layers, planes, models: HashMap::new(), l_nh: 0.0, c_pf: 0.0, modelled: false, unmodelled_mm: 0.0 }
    }

    fn add(&mut self, layer: &str, width: f64, len: f64) {
        let (layers, planes) = (self.layers, self.planes);
        match self.models.entry(layer.to_string()).or_insert_with(|| layers.model(layer, planes).ok()) {
            Some(m) => {
                let pm = m.per_mm(width);
                self.l_nh += pm.l_nh_per_mm * len;
                self.c_pf += pm.c_pf_per_mm * len;
                self.modelled = true;
            }
            None => self.unmodelled_mm += len,
        }
    }
}

// ─── Plane connection ───────────────────────────────────────────────────────
//
// User rule (2026-11-19): an SMD pad on a plane net (GND first) drops straight
// to its plane through its own via, with no long trace, unless the intent
// records an explicit exception. Sources:
// - AMD/Xilinx UG483 v1.14 [docdb xilinx-ug483-7series-pcb] p.24 "Vias should
//   be butted directly against the pads"; p.30 "When possible, a connecting
//   trace should not be used and the via should butt up against the land",
//   and never share vias between capacitors: "maintain a one-to-one ratio of
//   lands to vias"; Table 2-5: 0603/0805 MLCC ESL ≤ 0.5 nH.
// - TI SLUA457 [docdb ti-slua457-decoupling]: "place a via near the VSS pin
//   to a ground plane layer" (no number).
// - LearnEMC [docdb learnemc-decoupling-closely-spaced-planes]: "Never use
//   traces! Locate the vias adjacent to the mounting pads"; "Do not let
//   high-frequency decoupling capacitors share a via with an active device"
//   (no number).
// No source gives a trace length in mm. The default below is a Konnect
// judgement (like the 1 nH / 2 nH tie budgets): the connecting trace may add
// at most 0.5 nH, the ESL UG483 lists for one 0603/0805 MLCC.

/// Connecting-trace inductance budget for a plane-net pad, nH (Konnect
/// judgement; see the section comment).
const PLANE_STUB_NH: f64 = 0.5;
/// Track width the default limit is computed at (fan-out stub width).
const PLANE_STUB_WIDTH_MM: f64 = 0.3;
/// Limit without a line model for the outer layer (no reference plane).
const PLANE_STUB_FALLBACK_MM: f64 = 1.0;
/// A pad whose shorter side is under this is a small passive's pad (0402,
/// 0603 lands are 0.5–0.95 mm) for the via-in-pad warning (Konnect judgement).
const SMALL_PAD_MM: f64 = 1.0;
/// A pad whose shorter side is at least this is an exposed/thermal pad
/// (fanout_to_plane's `large_pad_mm` default).
const LARGE_PAD_MM: f64 = 2.0;

/// The default connecting-trace limit for plane-net pads on this stack, with
/// its source.
pub(crate) fn plane_stub_limit(layers: &LayerStack, planes: &BTreeSet<String>) -> (f64, String) {
    let outer = layers.copper.first().map(|c| c.0.clone()).unwrap_or_default();
    match layers.model(&outer, planes) {
        Ok(m) => {
            let pm = m.per_mm(PLANE_STUB_WIDTH_MM);
            let v = ((PLANE_STUB_NH / pm.l_nh_per_mm) * 10.0).floor() / 10.0;
            (
                v,
                format!(
                    "default: {PLANE_STUB_NH} nH connecting-trace budget (Konnect judgement: one 0603/0805 MLCC's ESL, UG483 Table 2-5) / {:.3} nH/mm ({PLANE_STUB_WIDTH_MM} mm on {outer}); UG483 p.30: no connecting trace, via butted against the land [docdb xilinx-ug483-7series-pcb]; TI SLUA457: via near the ground pin [docdb ti-slua457-decoupling]; LearnEMC: never use traces, vias adjacent to the pads [docdb learnemc-decoupling-closely-spaced-planes]; no source gives a length",
                    pm.l_nh_per_mm
                ),
            )
        }
        Err(_) => (PLANE_STUB_FALLBACK_MM, format!("default: fallback {PLANE_STUB_FALLBACK_MM} mm (no line model for {outer}); Konnect judgement, UG483 p.30 asks for no connecting trace [docdb xilinx-ug483-7series-pcb]")),
    }
}

type Pt = (f64, f64);

/// A net's zone copper per layer: outlines, and the fill when the file has one.
#[derive(Default)]
pub(crate) struct ZoneLayers {
    outlines: BTreeMap<String, Vec<Vec<Pt>>>,
    fills: BTreeMap<String, Vec<Vec<Pt>>>,
    /// Per layer, worked out once on first use, after `zone_layers` has
    /// filled the maps above: every pad and via asks about every polygon.
    extents: std::sync::OnceLock<BTreeMap<String, Extent>>,
}

/// Of the polygons in [`ZoneLayers::copper`] for one layer.
struct Extent {
    /// (min x, min y, max x, max y) of each.
    boxes: Vec<[f64; 4]>,
    main: Option<usize>,
}

fn point_box(points: &[Pt]) -> [f64; 4] {
    let start = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    points.iter().fold(start, |b, p| [b[0].min(p.0), b[1].min(p.1), b[2].max(p.0), b[3].max(p.1)])
}

/// How a pour joins two pieces of copper is measured (review G-M4): the
/// shortest way through the fill polygons KiCad stored (thermal spokes,
/// slots and necks included), on a grid; the straight gap is reported
/// beside it. Stated in every reply that uses it.
pub(crate) const POUR_MEASURE: &str = "through_fill: shortest way through the zone's filled copper (exact when the straight line is all copper; else a 16-neighbour grid, up to 2.7 % + 1.5 grid steps long, given as the band); over the limit by less than the band is unverified, not fail; the straight pad-edge gap is given beside it";
/// How far from the pad the way through a pour is searched (mm). A target
/// further than this through copper counts as not joined within reach.
const POUR_PATH_REACH_MM: f64 = 15.0;

/// A pour's join of a pad to its targets.
struct PourJoin {
    /// Through the copper; `None`: not within [`POUR_PATH_REACH_MM`].
    path_mm: Option<f64>,
    /// How much shorter the true way may be (0: exact).
    band_mm: f64,
    straight_mm: f64,
    grid_mm: f64,
    filled: bool,
}

impl ZoneLayers {
    /// Every copper layer with an outline or a fill of the zone's net.
    pub(crate) fn layers(&self) -> impl Iterator<Item = &String> {
        let mut all: Vec<&String> = self.outlines.keys().chain(self.fills.keys()).collect();
        all.sort();
        all.dedup();
        all.into_iter()
    }

    fn has_fill(&self, layer: &str) -> bool {
        self.fills.get(layer).is_some_and(|f| !f.is_empty())
    }

    /// The copper polygons on `layer`: the fill when present, else the outline.
    pub(crate) fn copper(&self, layer: &str) -> &[Vec<Pt>] {
        match self.fills.get(layer) {
            Some(f) if !f.is_empty() => f,
            _ => self.outlines.get(layer).map_or(&[], |o| o.as_slice()),
        }
    }

    fn extent(&self, layer: &str) -> Option<&Extent> {
        let all = self.extents.get_or_init(|| {
            let of = |layer: &String| {
                let copper = self.copper(layer);
                let main = copper.iter().enumerate().max_by(|a, b| polygon_area(a.1).total_cmp(&polygon_area(b.1))).map(|(i, _)| i);
                (layer.clone(), Extent { boxes: copper.iter().map(|p| point_box(p)).collect(), main })
            };
            self.layers().map(of).collect()
        });
        all.get(layer)
    }

    /// Indices (into [`Self::copper`]) of the polygons within `reach` of an
    /// outline.
    fn meeting<'a>(&'a self, layer: &str, outline: &'a [Pt], reach: f64) -> impl Iterator<Item = usize> + 'a {
        let own = point_box(outline);
        let near = move |b: &[f64; 4]| own[0] - reach <= b[2] && b[0] - reach <= own[2] && own[1] - reach <= b[3] && b[1] - reach <= own[3];
        let copper = self.copper(layer);
        let boxes = self.extent(layer).map_or(&[][..], |e| &e.boxes);
        boxes.iter().enumerate().filter(move |(i, b)| near(b) && outlines_meet(outline, &copper[*i], reach)).map(|(i, _)| i)
    }

    /// Zone copper on `layer` reaches a circle at `p` of radius `r`.
    fn touches_point(&self, layer: &str, p: Pt, r: f64) -> bool {
        self.meeting(layer, &[p, p, p], r + 1e-6).next().is_some()
    }

    /// Indices (into [`Self::copper`]) of the polygons touching a pad.
    fn touching_pad(&self, layer: &str, corners: &[Pt]) -> Vec<usize> {
        self.meeting(layer, corners, 0.01).collect()
    }

    /// Index (into [`Self::copper`]) of the largest polygon on `layer`: the
    /// main piece of a filled pour.
    fn main_piece(&self, layer: &str) -> Option<usize> {
        self.extent(layer)?.main
    }

    /// How an outline within `reach` of a polygon lands on `layer`'s pour:
    /// `None` when it misses.
    fn landing(&self, layer: &str, outline: &[Pt], reach: f64) -> Option<Landing> {
        let touched: Vec<usize> = self.meeting(layer, outline, reach).collect();
        if touched.is_empty() {
            None
        } else if !self.has_fill(layer) {
            Some(Landing::Unfilled)
        } else if self.main_piece(layer).is_some_and(|m| touched.contains(&m)) {
            Some(Landing::Main)
        } else {
            Some(Landing::Island)
        }
    }
}

/// Where a via or through-hole pad lands on a plane layer's pour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Landing {
    /// On the largest filled piece: the plane.
    Main,
    /// Only on a smaller filled piece (an island, or a part of a cut plane):
    /// whether it joins the plane is not known here.
    Island,
    /// On a zone without a fill in the file (outline used): nothing is
    /// joined until the zone is filled.
    Unfilled,
}

impl Landing {
    /// Why a way down landing like this is not proven, `None` for the plane.
    fn doubt(self, layer: &str) -> Option<String> {
        match self {
            Landing::Main => None,
            Landing::Island => Some(format!("it lands only on a smaller piece of the pour on {layer}, not its main piece: check that piece joins the plane")),
            Landing::Unfilled => Some(format!("the zone on {layer} has no fill in the file (outline used): refill zones and check again")),
        }
    }
}

/// The best landing among `lands` (layer, landing), with its layer.
fn best_landing(lands: &[(String, Landing)]) -> Option<&(String, Landing)> {
    lands.iter().min_by_key(|l| l.1)
}

/// Every net's zone copper, per copper layer (footprint zones included;
/// keep-outs have no net and are left out).
pub(crate) fn zone_copper(tree: &SexpNode, copper_names: &[String]) -> BTreeMap<String, ZoneLayers> {
    let pts = |node: &SexpNode| -> Vec<Pt> {
        node.find("pts").map(|p| p.find_all("xy").iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))).collect()).unwrap_or_default()
    };
    let expand = |l: &str| -> Vec<String> {
        match l {
            "*.Cu" => copper_names.to_vec(),
            "F&B.Cu" => vec!["F.Cu".into(), "B.Cu".into()],
            _ => vec![l.to_string()],
        }
    };
    let mut nodes: Vec<&SexpNode> = tree.find_all("zone");
    for fp in konnect_sexp::board::footprints(tree) {
        nodes.extend(fp.find_all("zone"));
    }
    let mut out: BTreeMap<String, ZoneLayers> = BTreeMap::new();
    let table = konnect_sexp::board::net_table(tree);
    for zone in nodes {
        // KiCad 10 `(net "GND")`, or KiCad ≤ 9 `(net 3) (net_name "GND")`.
        let Some(net) = table.item_net(zone) else { continue };
        let mut layers = Vec::new();
        for tag in ["layers", "layer"] {
            if let Some(node) = zone.find(tag) {
                for l in node.children().unwrap_or_default().iter().skip(1).filter_map(SexpNode::as_str) {
                    layers.extend(expand(l));
                }
            }
        }
        let outline = zone.find("polygon").map(pts).unwrap_or_default();
        let entry = out.entry(net.to_string()).or_default();
        if outline.len() >= 3 {
            for l in layers.iter().filter(|l| l.ends_with(".Cu")) {
                entry.outlines.entry(l.clone()).or_default().push(outline.clone());
            }
        }
        for fill in zone.find_all("filled_polygon") {
            let p = pts(fill);
            if let (Some(l), true) = (fill.find_str("layer"), p.len() >= 3) {
                entry.fills.entry(l.to_string()).or_default().push(p);
            }
        }
    }
    out
}

/// Length of segment a→b inside a convex polygon.
fn length_inside_convex(a: Pt, b: Pt, poly: &[Pt]) -> f64 {
    clip_convex(a, b, poly).map_or(0.0, |(t0, t1)| (t1 - t0) * (b.0 - a.0).hypot(b.1 - a.1))
}

/// The part of segment a→b inside a convex polygon, as (t0, t1) in 0..1
/// (Cyrus–Beck clipping); `None` when it misses.
fn clip_convex(a: Pt, b: Pt, poly: &[Pt]) -> Option<(f64, f64)> {
    let n = poly.len();
    if n < 3 {
        return None;
    }
    let c = (poly.iter().map(|p| p.0).sum::<f64>() / n as f64, poly.iter().map(|p| p.1).sum::<f64>() / n as f64);
    let cross = |o: Pt, e: Pt, p: Pt| (e.0 - o.0) * (p.1 - o.1) - (e.1 - o.1) * (p.0 - o.0);
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    for i in 0..n {
        let (p, q) = (poly[i], poly[(i + 1) % n]);
        let side = cross(p, q, c).signum();
        if side == 0.0 {
            continue;
        }
        let (fa, fb) = (cross(p, q, a) * side, cross(p, q, b) * side);
        if fa < 0.0 && fb < 0.0 {
            return None;
        }
        if fa < 0.0 {
            t0 = t0.max(fa / (fa - fb));
        } else if fb < 0.0 {
            t1 = t1.min(fa / (fa - fb));
        }
    }
    (t1 > t0).then_some((t0, t1))
}

/// Pass 32 (#16): each via's site, the smallest index of the group of
/// same-net vias whose copper overlaps it (transitively, union–find).
fn merged_via_sites(vias: &[&konnect_sexp::board::Via]) -> Vec<usize> {
    let mut parent: Vec<usize> = (0..vias.len()).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for i in 0..vias.len() {
        for j in i + 1..vias.len() {
            let (a, b) = (vias[i], vias[j]);
            if (a.x - b.x).hypot(a.y - b.y) < (a.size + b.size) / 2.0 - 1e-6 {
                let (ri, rj) = (root(&mut parent, i), root(&mut parent, j));
                if ri != rj {
                    let (lo, hi) = (ri.min(rj), ri.max(rj));
                    parent[hi] = lo;
                }
            }
        }
    }
    (0..vias.len()).map(|i| root(&mut parent, i)).collect()
}

/// Length of segment a→b inside a circle.
fn length_inside_circle(a: Pt, b: Pt, centre: Pt, r: f64) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (fx, fy) = (a.0 - centre.0, a.1 - centre.1);
    let qa = dx * dx + dy * dy;
    if qa < 1e-12 {
        return 0.0;
    }
    let qb = 2.0 * (fx * dx + fy * dy);
    let qc = fx * fx + fy * fy - r * r;
    let disc = qb * qb - 4.0 * qa * qc;
    if disc <= 0.0 {
        return 0.0;
    }
    let s = disc.sqrt();
    let (t0, t1) = (((-qb - s) / (2.0 * qa)).max(0.0), ((-qb + s) / (2.0 * qa)).min(1.0));
    (t1 - t0).max(0.0) * qa.sqrt()
}

/// What a plane-net pad reaches its plane through.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
enum PlaneTarget {
    /// The net's `k`-th via.
    Via(usize),
    /// The net's `k`-th pad (a through-hole pad on the plane).
    Pad(usize),
}

/// A routed path from a pad to its plane.
#[derive(Clone)]
struct PlanePath {
    target: PlaneTarget,
    /// Connecting-trace length: track outside the pad and the target's copper.
    stub_mm: f64,
    vias: u32,
    est_inductance_nh: Option<f64>,
    unmodelled_mm: f64,
    /// Other parts' pads the path runs through (names, and indices into the
    /// net's pads).
    through_pads: Vec<String>,
    through_idx: Vec<usize>,
}

/// Planes at most this far apart count as closely spaced (LearnEMC's two
/// decoupling pages split at ~0.5 mm [docdb learnemc-decoupling-closely-spaced-planes,
/// learnemc-decoupling-widely-spaced-planes]).
const CLOSE_PLANES_MM: f64 = 0.5;

/// Shoelace area of a polygon (KiCad fills are fractured into one outline).
pub(crate) fn polygon_area(poly: &[Pt]) -> f64 {
    let n = poly.len();
    (0..n).map(|i| poly[i].0 * poly[(i + 1) % n].1 - poly[(i + 1) % n].0 * poly[i].1).sum::<f64>().abs() / 2.0
}

/// Area of the board's Edge.Cuts bounding box, if it has an outline.
pub(crate) fn board_box_area(tree: &SexpNode) -> Option<f64> {
    let mut pts: Vec<Pt> = Vec::new();
    for node in tree.children().unwrap_or_default() {
        if node.find_str("layer") != Some("Edge.Cuts") {
            continue;
        }
        for tag in ["start", "end", "mid", "center"] {
            if let Some(p) = node.find(tag).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?))) {
                pts.push(p);
            }
        }
        if let Some(list) = node.find("pts") {
            pts.extend(list.find_all("xy").iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))));
        }
    }
    if pts.len() < 2 {
        return None;
    }
    let (x0, x1) = pts.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), p| (a.min(p.0), b.max(p.0)));
    let (y0, y1) = pts.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), p| (a.min(p.1), b.max(p.1)));
    let area = (x1 - x0) * (y1 - y0);
    (area > 1e-6).then_some(area)
}

/// Distance between two different copper layers, mm (dielectric plus the
/// copper in between); `None` for the same layer.
fn plane_distance(layers: &LayerStack, a: &str, b: &str) -> Option<f64> {
    let (i, j) = (layers.index(a)?, layers.index(b)?);
    let (lo, hi) = (i.min(j), i.max(j));
    if lo == hi {
        return None;
    }
    let gaps: f64 = layers.gaps.get(lo..hi)?.iter().map(|g| g.thickness_mm).sum();
    let copper: f64 = layers.copper[lo + 1..hi].iter().map(|c| c.1).sum();
    Some(gaps + copper)
}

/// Is the part a capacitor / an active device, by its reference?
fn ref_kind(reference: &str) -> &'static str {
    crate::tools::fanout::ref_kind(reference)
}

/// The decoupling regime of the net's planes.
#[derive(Clone)]
struct Regime {
    spacing_mm: Option<f64>,
    /// "closely_spaced", "widely_spaced" or "unknown".
    name: &'static str,
    note: String,
}

/// Is sharing a plane connection between `me` and `other` (references, with
/// their sides) allowed? `(ok, warning, reason)`.
fn sharing_policy(me: (&str, &str), other: (&str, &str), regime: &Regime) -> (&'static str, Option<String>, String) {
    const UG: &str = "[docdb xilinx-ug483-7series-pcb]";
    const CLOSE: &str = "[docdb learnemc-decoupling-closely-spaced-planes]";
    const WIDE: &str = "[docdb learnemc-decoupling-widely-spaced-planes]";
    let (a, b) = (ref_kind(me.0), ref_kind(other.0));
    let same_side = me.1 == other.1;
    let spacing = || regime.spacing_mm.map_or("?".into(), |s| r3(s).to_string());
    let has_cap = a == "capacitor" || b == "capacitor";
    let partner = if a == "capacitor" { b } else { a };
    match (has_cap, partner) {
        (true, "capacitor") => ("fail", None, format!("capacitors {} and {} share it: UG483 p.29, sharing vias among capacitors \"should not be used under any circumstances\" {UG}", me.0, other.0)),
        (true, "connector") => ("fail", None, format!("capacitor and connector pin share it ({} and {}): UG483 keeps one via per capacitor land, \"a one-to-one ratio of lands to vias\" {UG}", me.0, other.0)),
        (true, "device") => {
            if !same_side {
                ("fail", None, format!("{} and {} are on opposite sides: \"Decoupling capacitors should never share a via with an active device when they are located on opposite sides of the board\" {WIDE}", me.0, other.0))
            } else {
                match regime.name {
                    "closely_spaced" => ("fail", None, format!("{} and {} share it with planes {} mm apart: \"Do not let high-frequency decoupling capacitors share a via with an active device\" {CLOSE}", me.0, other.0, spacing())),
                    "widely_spaced" => ("pass", None, format!("{} and {} share it, same side, planes {} mm apart: \"If the decoupling capacitor can be located near enough to the active device to share the same via, this is optimal\" {WIDE}", me.0, other.0, spacing())),
                    // Review B-L6: neither source decides it, so not a pass.
                    _ => ("unverified", Some(format!("{} shares its plane connection with {}; the plane spacing is unknown ({}), so whether that is optimal (planes > 0.5 mm apart {WIDE}) or to be avoided (≤ 0.5 mm {CLOSE}) is not decided", me.0, other.0, regime.note)), format!("shared with {} (regime unknown)", other.0)),
                }
            }
        }
        (true, _) => ("unverified", None, format!("capacitor land shares its via with {} (a part Konnect cannot classify from its reference); UG483 asks one via per capacitor land {UG}: check it, or give the part its own via", if a == "capacitor" { other.0 } else { me.0 })),
        _ => ("pass", Some(format!("{} shares its plane connection with {} (no capacitor involved; no source covers it)", me.0, other.0)), format!("shared with {}", other.0)),
    }
}

/// Plane connection of every SMD pad on the plane nets.
fn plane_connection_checks(
    tree: &SexpNode,
    intent: &DesignIntent,
    pads: &[CopperPad],
    copper: &BTreeMap<String, NetCopper>,
    vias: &[konnect_sexp::board::Via],
    layers: &LayerStack,
    planes: &BTreeSet<String>,
) -> Vec<Check> {
    let names: Vec<String> = layers.copper.iter().map(|c| c.0.clone()).collect();
    let zones = zone_copper(tree, &names);
    let board_area = board_box_area(tree);
    // Plane nets and their plane layers: the one rule every Tier 2 tool
    // shares (`plane_status`, Pass 26 review H1).
    let kinds: BTreeMap<String, String> =
        konnect_sexp::layers::copper(&konnect_sexp::layers::layers(tree)).into_iter().map(|l| (l.name.clone(), l.kind.clone())).collect();
    let (default_limit, default_source) = plane_stub_limit(layers, planes);
    let net_planes: BTreeMap<String, Vec<String>> = crate::tools::plane_status::plane_layers_by_net(&zones, intent, board_area, &kinds, pads, default_limit)
        .planes
        .into_iter()
        .map(|(net, (layers, _))| (net, layers))
        .collect();
    let plane_nets: Vec<String> = net_planes.keys().cloned().collect();
    let stack_known = layers.source == "board stackup" || intent.stackup.is_some();
    let empty = NetCopper { segments: vec![], has_zone: false };
    let cx = ExceptCtx { tree, pads, copper, vias, layers, planes, zones: &zones, plane_nets: &plane_nets, near_mm: intent.max_plane_stub_mm.unwrap_or(default_limit) };
    let (excepted, mut checks) = evaluate_plane_exceptions(intent, &cx);
    let mut emitted: BTreeSet<(String, String)> = BTreeSet::new();
    for net in &plane_nets {
        let z = &zones[net];
        let my_planes = &net_planes[net];
        // Spacing to the nearest plane of another net (the return plane).
        let spacing = my_planes
            .iter()
            .flat_map(|a| net_planes.iter().filter(|(n, _)| *n != net).flat_map(|(_, ls)| ls.iter()).filter_map(move |b| plane_distance(layers, a, b)))
            .fold(None, |m: Option<f64>, d| Some(m.map_or(d, |m| m.min(d))));
        let regime = match (spacing, stack_known) {
            (Some(s), true) => Regime { spacing_mm: Some(s), name: if s <= CLOSE_PLANES_MM { "closely_spaced" } else { "widely_spaced" }, note: format!("{} mm to the nearest other plane ({})", r3(s), layers.source) },
            (Some(s), false) => Regime { spacing_mm: Some(s), name: "unknown", note: format!("{} mm on an assumed stack-up (no stackup in the board or the intent)", r3(s)) },
            (None, _) => Regime { spacing_mm: None, name: "unknown", note: "no plane of another net to measure against".into() },
        };
        let (limit, limit_source) = match (intent.nets.get(net).and_then(|n| n.max_plane_stub_mm), intent.max_plane_stub_mm) {
            (Some(v), _) => (v, format!("user (net {net})")),
            (None, Some(v)) => (v, "user (intent max_plane_stub_mm)".to_string()),
            _ => (default_limit, default_source.clone()),
        };
        let required = json!({"max_stub_mm": limit, "source": limit_source, "plane_layers": my_planes, "plane_spacing_mm": regime.spacing_mm.map(r3), "regime": regime.name, "regime_note": regime.note});
        let net_pads: Vec<&CopperPad> = pads.iter().filter(|p| p.net.as_deref() == Some(net.as_str())).collect();
        if !net_pads.iter().any(|p| p.smd) {
            continue;
        }
        let graph = net_graph(net, copper.get(net).unwrap_or(&empty), pads, vias, layers);
        let net_vias: Vec<&konnect_sexp::board::Via> = vias.iter().filter(|v| v.net.as_deref() == Some(net.as_str())).collect();
        // The plane layers each via and through-hole pad lands on.
        // With how each lands (the main filled piece, an island, or an
        // unfilled zone): a way down that reaches only an island or an
        // unfilled zone is not proven, see `doubt`.
        let landing_on_plane = |ls: Vec<(&String, Landing)>| -> Vec<(String, Landing)> { ls.into_iter().filter(|(l, _)| my_planes.contains(l)).map(|(l, q)| (l.clone(), q)).collect() };
        let mut via_landing: Vec<Vec<(String, Landing)>> = net_vias.iter().map(|v| landing_on_plane(via_lands_on(z, v, layers))).collect();
        // Pass 32 (#16): same-net vias whose copper overlaps are one way
        // down (one site), so two pads on them share it instead of each
        // passing "on its own via" (eth U6.9 / C39.1, 0.02 mm apart).
        let via_site = merged_via_sites(&net_vias);
        let mut via_members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (k, &s) in via_site.iter().enumerate() {
            via_members.entry(s).or_default().push(k);
        }
        for (&s, members) in via_members.iter().filter(|(_, m)| m.len() > 1) {
            let union: Vec<(String, Landing)> = members.iter().flat_map(|&k| via_landing[k].clone()).collect();
            via_landing[s] = union;
        }
        let merged_note = |s: usize| -> Option<String> {
            let members = via_members.get(&s).filter(|m| m.len() > 1)?;
            let at = |k: usize| format!("({}, {})", r3(net_vias[k].x), r3(net_vias[k].y));
            let gap = members.iter().skip(1).map(|&k| (net_vias[k].x - net_vias[s].x).hypot(net_vias[k].y - net_vias[s].y)).fold(0.0, f64::max);
            Some(format!("its via at {} overlaps {} other via(s) of the net ({}; {} mm apart): one way down, not one each", at(s), members.len() - 1, members.iter().skip(1).map(|&k| at(k)).collect::<Vec<_>>().join(", "), r3(gap)))
        };
        let pad_landing: Vec<Vec<(String, Landing)>> = net_pads
            .iter()
            .map(|p| {
                if p.smd {
                    return Vec::new();
                }
                landing_on_plane(z.outlines.keys().filter_map(|l| z.landing(l, &p.outline, 0.01).map(|q| (l, q))).collect())
            })
            .collect();
        let names_of = |ls: &Vec<(String, Landing)>| -> Vec<String> { ls.iter().map(|(l, _)| l.clone()).collect() };
        let via_lands: Vec<Vec<String>> = via_landing.iter().map(names_of).collect();
        let pad_lands: Vec<Vec<String>> = pad_landing.iter().map(names_of).collect();
        // Why a way down off `own` layer is not proven (`None`: it lands on
        // the main filled piece of a plane layer).
        let doubt = |t: PlaneTarget, own: &str| -> Option<String> {
            let lands = match t {
                PlaneTarget::Via(k) => &via_landing[k],
                PlaneTarget::Pad(j) => &pad_landing[j],
            };
            let off: Vec<(String, Landing)> = lands.iter().filter(|(l, _)| l.as_str() != own).cloned().collect();
            best_landing(&off).and_then(|(l, q)| q.doubt(l))
        };
        let lands_off = |lands: &[String], own: &str| lands.iter().any(|l| l.as_str() != own);
        let on_pads = pads_on_nodes(&graph, net_pads.len());
        let pads_of = |r: &str| pads.iter().filter(|p| p.reference == r).count();
        let short_side = |p: &CopperPad| {
            let c = &p.corners;
            (c[1].0 - c[0].0).hypot(c[1].1 - c[0].1).min((c[2].0 - c[1].0).hypot(c[2].1 - c[1].1))
        };

        // Phase 1: per pad, every in-limit way down (no other part's pad on
        // the way), the best one regardless of limit, and a chained path.
        struct PadPaths {
            cands: Vec<PlanePath>,
            best: Option<PlanePath>,
            chained: Option<PlanePath>,
        }
        let mut paths: BTreeMap<usize, PadPaths> = BTreeMap::new();
        for (i, pad) in net_pads.iter().enumerate() {
            if !pad.smd {
                continue;
            }
            let Some(&(_, start)) = graph.pads.get(i) else { continue };
            let mut targets: HashMap<usize, PlaneTarget> = HashMap::new();
            for (a, b, kind) in &graph.edges {
                if let EdgeKind::Barrel { via, .. } = kind {
                    for node in [*a, *b] {
                        if let Some(l) = &graph.layer[node] {
                            if l != pad.layer && via_lands[*via].contains(l) {
                                targets.insert(node, PlaneTarget::Via(via_site[*via]));
                            }
                        }
                    }
                }
            }
            for (j, lands) in pad_lands.iter().enumerate() {
                if lands_off(lands, pad.layer) {
                    targets.insert(graph.pads[j].1, PlaneTarget::Pad(j));
                }
            }
            let foreign_pad = |j: usize| net_pads[j].reference != pad.reference && !(lands_off(&pad_lands[j], pad.layer));
            let foreign = |node: usize| on_pads[node].iter().any(|&j| foreign_pad(j));
            let search = |block: bool| -> Vec<PlanePath> {
                let (dist, pred) = graph.shortest_from(&[start], |u, v, e| {
                    if u != start && targets.contains_key(&u) {
                        return f64::INFINITY; // stop at the plane
                    }
                    if block && foreign(v) {
                        return f64::INFINITY;
                    }
                    match e {
                        EdgeKind::Track { len, .. } => *len,
                        EdgeKind::Barrel { height, .. } => *height,
                        EdgeKind::Pad => 0.0,
                    }
                });
                let mut found: Vec<(usize, PlaneTarget)> = targets.iter().filter(|(n, _)| dist[**n].is_finite()).map(|(n, t)| (*n, *t)).collect();
                // Ties broken by the target, so equal choices come out the same every run.
                found.sort_by(|a, b| dist[a.0].total_cmp(&dist[b.0]).then(a.1.cmp(&b.1)));
                let mut seen: Vec<PlaneTarget> = Vec::new();
                let mut out = Vec::new();
                // stub ≤ path weight, so targets far past the limit need no
                // reconstruction (the nearest is kept for reporting).
                let horizon = limit + 5.0;
                for (n, (end, target)) in found.into_iter().enumerate() {
                    if seen.contains(&target) || (n > 0 && dist[end] > horizon) {
                        continue;
                    }
                    seen.push(target);
                    let (_, steps) = graph.path(&pred, end);
                    let mut lc = LcSum::new(layers, planes);
                    let (mut stub, mut used, mut through, mut through_idx) = (0.0, BTreeSet::new(), Vec::new(), Vec::new());
                    let mut prev = start;
                    for &(e, reached) in &steps {
                        match e {
                            EdgeKind::Track { width, layer, .. } => {
                                let (a, b) = (graph.pos[prev], graph.pos[reached]);
                                let len = (b.0 - a.0).hypot(b.1 - a.1);
                                let mut inside = if layer == pad.layer { length_inside_convex(a, b, &pad.outline) } else { 0.0 };
                                inside += match target {
                                    PlaneTarget::Via(k) => via_members.get(&k).into_iter().flatten().map(|&m| length_inside_circle(a, b, (net_vias[m].x, net_vias[m].y), net_vias[m].size / 2.0)).fold(0.0, f64::max),
                                    PlaneTarget::Pad(j) => length_inside_convex(a, b, &net_pads[j].outline),
                                };
                                let out = (len - inside).max(0.0);
                                stub += out;
                                lc.add(layer, *width, out);
                            }
                            EdgeKind::Barrel { via, .. } => {
                                used.insert(*via);
                            }
                            EdgeKind::Pad => {}
                        }
                        for &j in &on_pads[reached] {
                            if foreign_pad(j) && !through_idx.contains(&j) {
                                through_idx.push(j);
                                through.push(format!("{}.{}", net_pads[j].reference, net_pads[j].number));
                            }
                        }
                        prev = reached;
                    }
                    out.push(PlanePath { target, stub_mm: r3(stub), vias: used.len() as u32, est_inductance_nh: lc.modelled.then(|| r3(lc.l_nh)), unmodelled_mm: r3(lc.unmodelled_mm), through_pads: through, through_idx });
                }
                out
            };
            let all = search(true);
            let best = all.iter().min_by(|a, b| a.stub_mm.total_cmp(&b.stub_mm)).cloned();
            let mut cands: Vec<PlanePath> = all.into_iter().filter(|p| p.stub_mm <= limit).collect();
            cands.sort_by(|a, b| a.stub_mm.total_cmp(&b.stub_mm));
            let chained = if cands.is_empty() { search(false).into_iter().filter(|p| !p.through_pads.is_empty()).min_by(|a, b| a.stub_mm.total_cmp(&b.stub_mm)) } else { None };
            paths.insert(i, PadPaths { cands, best, chained });
        }

        // Phase 2: give each pad a way down of its own where it can have
        // one (pads of one part may share): a bipartite matching of pads to
        // ways down by augmenting paths, so an early choice cannot take the
        // only via a later pad has (A [V1, V2], B [V2, V3], C [V1, V2] gets
        // all three their own). Only pads left without one share.
        let mut order: Vec<usize> = paths.keys().copied().filter(|i| !paths[i].cands.is_empty()).collect();
        order.sort_by_key(|i| paths[i].cands.len());
        // A part's own through-hole pad is always free for its own pads and
        // is never owned; any other way down belongs to the first part
        // matched to it.
        let own_tht = |t: PlaneTarget, i: usize| matches!(t, PlaneTarget::Pad(j) if net_pads[j].reference == net_pads[i].reference);
        let mut assign: BTreeMap<usize, usize> = BTreeMap::new(); // pad → index into its cands
        let mut owner: HashMap<PlaneTarget, String> = HashMap::new();
        #[allow(clippy::too_many_arguments)]
        fn augment(
            i: usize,
            paths: &BTreeMap<usize, PadPaths>,
            net_pads: &[&CopperPad],
            own_tht: &dyn Fn(PlaneTarget, usize) -> bool,
            visited: &mut BTreeSet<PlaneTarget>,
            assign: &mut BTreeMap<usize, usize>,
            owner: &mut HashMap<PlaneTarget, String>,
        ) -> bool {
            let me = &net_pads[i].reference;
            let cands = &paths[&i].cands;
            // A free way down (or one of this part's) first, nearest first.
            for (c, p) in cands.iter().enumerate() {
                if own_tht(p.target, i) || owner.get(&p.target).is_none_or(|o| o == me) {
                    if !own_tht(p.target, i) {
                        owner.insert(p.target, me.clone());
                    }
                    assign.insert(i, c);
                    return true;
                }
            }
            // Else move the part holding one elsewhere.
            for (c, p) in cands.iter().enumerate() {
                if !visited.insert(p.target) {
                    continue;
                }
                let (saved_assign, saved_owner) = (assign.clone(), owner.clone());
                let holders: Vec<usize> = assign.iter().filter(|(u, k)| paths[u].cands[**k].target == p.target).map(|(u, _)| *u).collect();
                for u in &holders {
                    assign.remove(u);
                }
                owner.insert(p.target, me.clone());
                assign.insert(i, c);
                if holders.iter().all(|&u| augment(u, paths, net_pads, own_tht, visited, assign, owner)) {
                    return true;
                }
                *assign = saved_assign;
                *owner = saved_owner;
            }
            false
        }
        let mut unmatched: Vec<usize> = Vec::new();
        for &i in &order {
            let mut visited = BTreeSet::new();
            if !augment(i, &paths, &net_pads, &own_tht, &mut visited, &mut assign, &mut owner) {
                unmatched.push(i);
            }
        }
        // Per pad: the chosen path and, when no way down of its own was free,
        // the pads it shares with.
        let mut users: HashMap<PlaneTarget, Vec<usize>> = HashMap::new();
        let mut chosen: BTreeMap<usize, (PlanePath, Vec<usize>)> = BTreeMap::new();
        for &i in order.iter().filter(|i| assign.contains_key(i)) {
            let p = paths[&i].cands[assign[&i]].clone();
            users.entry(p.target).or_default().push(i);
            chosen.insert(i, (p, Vec::new()));
        }
        for i in unmatched {
            let me = net_pads[i].reference.clone();
            let p = paths[&i].cands[0].clone();
            let others: Vec<usize> = users.get(&p.target).cloned().unwrap_or_default().into_iter().filter(|j| net_pads[*j].reference != me).collect();
            users.entry(p.target).or_default().push(i);
            chosen.insert(i, (p, others));
        }

        // Per graph node: how far its copper reaches (half the widest
        // track through it, a via's radius at its centre), and the pad (index
        // into `net_pads`) a pad node stands for.
        let mut node_reach = vec![0.0f64; graph.adj.len()];
        for (a, b, kind) in &graph.edges {
            let r = match kind {
                EdgeKind::Track { width, .. } => width / 2.0,
                EdgeKind::Barrel { via, .. } => net_vias[*via].size / 2.0,
                EdgeKind::Pad => 0.0,
            };
            node_reach[*a] = node_reach[*a].max(r);
            node_reach[*b] = node_reach[*b].max(r);
        }
        let first_pad_node = graph.pads.first().map_or(usize::MAX, |p| p.1);
        let pad_of_node = |n: usize| n.checked_sub(first_pad_node).filter(|j| *j < net_pads.len());

        // Phase 3: one check per pad.
        // Whether via or pad `k` lies in polygon `t` of a layer does not
        // depend on the pad being checked: each is worked out once.
        #[derive(PartialEq, Eq, Hash)]
        enum Lander {
            Via(usize),
            Pad(usize),
        }
        let landed: std::cell::RefCell<std::collections::HashMap<(&str, usize, Lander), bool>> = Default::default();
        let mut results: Vec<Check> = Vec::new();
        for (i, pad) in net_pads.iter().enumerate() {
            let Some(pp) = paths.get(&i) else { continue };
            let name = format!("{}.{}", pad.reference, pad.number);
            let start = graph.pads[i].1;
            let touching = z.touching_pad(pad.layer, &pad.outline);
            let pour = (!touching.is_empty()).then(|| {
                let polys = z.copper(pad.layer);
                let in_pour = |who: fn(usize) -> Lander, k: usize, p: Pt, r: f64| {
                    let mut landed = landed.borrow_mut();
                    touching.iter().any(|&t| *landed.entry((pad.layer, t, who(k))).or_insert_with(|| outlines_meet(&[p, p, p], &polys[t], r + 1e-6)))
                };
                let edge = |p: Pt, r: f64| (polygon_distance(&[p, p, p], &pad.outline) - r).max(0.0);
                // Review G-M4: the stub through the pour is the way through
                // its copper (thermal spokes, slots, necks), not the straight
                // gap; a way longer than the reach is no way.
                let pieces: Vec<&[Pt]> = touching.iter().map(|&t| polys[t].as_slice()).collect();
                let field = std::cell::LazyCell::new(|| CopperField::from_source(&pieces, &pad.outline, POUR_PATH_REACH_MM));
                // (through-copper mm, what, where, straight mm, band mm)
                let mut nearest: Option<(f64, String, Pt, f64, f64)> = None;
                let mut nearest_target: Option<PlaneTarget> = None;
                for (k, v) in net_vias.iter().enumerate() {
                    if lands_off(&via_lands[k], pad.layer) && in_pour(Lander::Via, k, (v.x, v.y), v.size / 2.0) {
                        let p = (v.x, v.y);
                        let Some(m) = field.measure_to(&[p, p, p], v.size / 2.0) else { continue };
                        let d = m.mm;
                        if nearest.as_ref().is_none_or(|n| d < n.0) {
                            nearest = Some((d, "via".to_string(), p, edge(p, v.size / 2.0), m.band_mm));
                            nearest_target = Some(PlaneTarget::Via(k));
                        }
                    }
                }
                for (j, p) in net_pads.iter().enumerate() {
                    let c = pad_centre(p);
                    if lands_off(&pad_lands[j], pad.layer) && in_pour(Lander::Pad, j, c, 0.0) {
                        let Some(m) = field.measure_to(&p.outline, 0.0) else { continue };
                        let d = m.mm;
                        if nearest.as_ref().is_none_or(|n| d < n.0) {
                            nearest = Some((d, format!("{}.{}", p.reference, p.number), c, polygon_distance(&p.outline, &pad.outline), m.band_mm));
                            nearest_target = Some(PlaneTarget::Pad(j));
                        }
                    }
                }
                // The pour as the plane (its only plane layer): the pad must
                // touch the main piece, or a piece whose copper the net's
                // graph joins to the main piece. Walked breadth-first from
                // the pad and from every track node, via and through-hole pad
                // on the piece, through tracks and vias on any layer; it
                // succeeds only at copper on the pad's layer that touches the
                // main piece (a node, a via's annulus or a through-hole pad).
                // A via or through-hole pad is no way down here: the plane is
                // this layer. Another part's pad on the same island joins
                // nothing more.
                let main = z.main_piece(pad.layer);
                let on_layer = |n: usize| graph.layer[n].as_deref() == Some(pad.layer);
                let touches = |n: usize, poly: &[Pt]| match pad_of_node(n) {
                    Some(j) => !net_pads[j].smd && outlines_meet(&net_pads[j].outline, poly, 0.01),
                    None => on_layer(n) && outlines_meet(&[graph.pos[n]; 3], poly, node_reach[n] + 1e-6),
                };
                let joined = |t: usize| {
                    let Some(m) = main else { return false };
                    let mut seen = vec![false; graph.adj.len()];
                    let mut queue: Vec<usize> = (0..graph.adj.len()).filter(|&n| n == start || touches(n, &polys[t])).collect();
                    for &n in &queue {
                        seen[n] = true;
                    }
                    while let Some(n) = queue.pop() {
                        if touches(n, &polys[m]) {
                            return true;
                        }
                        for &(k, _) in &graph.adj[n] {
                            if !seen[k] {
                                seen[k] = true;
                                queue.push(k);
                            }
                        }
                    }
                    false
                };
                let on_plane_piece = touching.iter().any(|&t| Some(t) == main || joined(t));
                (nearest, z.has_fill(pad.layer), nearest_target, on_plane_piece)
            });
            let only_layer = !my_planes.iter().any(|l| l.as_str() != pad.layer);
            let connected = !graph.adj[start].is_empty() || pour.is_some();
            let describe = |p: &PlanePath| -> Value {
                let what = match p.target {
                    PlaneTarget::Via(k) => json!({"via": [r3(net_vias[k].x), r3(net_vias[k].y)], "lands_on": via_lands[k]}),
                    PlaneTarget::Pad(j) => json!({"through_hole_pad": format!("{}.{}", net_pads[j].reference, net_pads[j].number), "lands_on": pad_lands[j]}),
                };
                // Information only: the via barrel from the pad's layer down to
                // the nearest plane layer it lands on (Johnson, [7.9] via
                // barrel_nh; no return via known, so the cap value).
                let via_nh = match p.target {
                    PlaneTarget::Via(k) => via_lands[k]
                        .iter()
                        .filter_map(|l| plane_distance(layers, pad.layer, l))
                        .fold(None, |m: Option<f64>, h| Some(m.map_or(h, |m| m.min(h))))
                        .map(|h| r3(barrel_nh(h, net_vias[k].drill, None))),
                    PlaneTarget::Pad(_) => None,
                };
                json!({"stub_mm": p.stub_mm, "vias": p.vias, "target": what, "est_inductance_nh": p.est_inductance_nh, "est_via_nh": via_nh, "unmodelled_mm": p.unmodelled_mm, "through_pads": p.through_pads})
            };
            let limit_ok = limit.is_finite() && limit > 0.0;
            let pour_ok = pour.as_ref().is_some_and(|(n, _, _, main)| (only_layer && *main) || n.as_ref().is_some_and(|n| n.0 <= limit));
            let island = only_layer && pour.as_ref().is_some_and(|(_, _, _, main)| !main);
            let pour_json = pour.as_ref().map(|(n, filled, _, main)| {
                let mut v = json!({"nearest_plane_via_mm": n.as_ref().map(|n| r3(n.0)), "nearest_straight_mm": n.as_ref().map(|n| r3(n.3)), "nearest_band_mm": n.as_ref().map(|n| r3(n.4)), "measure": POUR_MEASURE, "nearest": n.as_ref().map(|n| json!({"what": n.1, "at": [r3(n.2 .0), r3(n.2 .1)]})), "zone_filled": filled, "pour_is_the_plane": only_layer});
                if only_layer {
                    v["on_main_piece_or_joined"] = json!(main);
                }
                v
            });
            let mut warnings: Vec<String> = Vec::new();
            let side = |j: usize| net_pads[j].layer;
            let worse = |a: &'static str, b: &'static str| {
                let rank = |s: &str| match s {
                    "fail" => 2,
                    "unverified" => 1,
                    _ => 0,
                };
                if rank(b) > rank(a) { b } else { a }
            };
            // A chained path (through other parts' pads) within the limit.
            let chain_policy = pp.chained.as_ref().filter(|c| c.stub_mm <= limit).map(|c| {
                let mut ok = "pass";
                let mut reasons = Vec::new();
                for &j in &c.through_idx {
                    let other = &net_pads[j];
                    if short_side(other) >= LARGE_PAD_MM && ref_kind(&other.reference) == "device" {
                        // An IC's exposed pad with its own plane vias: a way down.
                        reasons.push(format!("reaches the plane through {}.{}'s exposed pad ({:.1} mm) and its vias", other.reference, other.number, short_side(other)));
                        warnings.push(format!("joined to the plane through {}'s exposed pad rather than a via of its own", other.reference));
                        continue;
                    }
                    let (verdict, warn, why) = sharing_policy((&pad.reference, pad.layer), (&other.reference, side(j)), &regime);
                    ok = worse(ok, verdict);
                    warnings.extend(warn);
                    reasons.push(why);
                }
                (ok, reasons.join("; "))
            });
            let assigned = chosen.get(&i);
            let mut connection_override: Option<&str> = None;
            let (status, connection, detail): (&'static str, &str, String) = if !limit_ok {
                ("unverified", "invalid_limit", format!("max_stub_mm {limit} is not a positive number (hand-edited intent?); fix it with set_design_intent"))
            } else if let Some((p, shared)) = assigned {
                let how = if p.stub_mm < 1e-3 { "via_in_pad" } else { "via" };
                if shared.is_empty() {
                    ("pass", how, format!("{} mm connecting trace to a plane via of its own (≤ {limit} mm)", p.stub_mm))
                } else {
                    let mut ok = "pass";
                    let mut reasons = Vec::new();
                    for &j in shared {
                        let (verdict, warn, why) = sharing_policy((&pad.reference, pad.layer), (&net_pads[j].reference, side(j)), &regime);
                        ok = worse(ok, verdict);
                        warnings.extend(warn);
                        reasons.push(why);
                    }
                    reasons.dedup();
                    connection_override = Some(if ok == "pass" { "shared_via_ok" } else { "shared_via" });
                    match ok {
                        "pass" => ("pass", how, format!("{} mm connecting trace; no way down of its own is free, and sharing is allowed: {}", p.stub_mm, reasons.join("; "))),
                        "unverified" => ("unverified", "shared_via", format!("no way down of its own within {limit} mm: {}", reasons.join("; "))),
                        _ => ("fail", "shared_via", format!("no way down of its own within {limit} mm: {}; give this pad its own via", reasons.join("; "))),
                    }
                }
            } else if pour_ok {
                let (n, filled) = pour.as_ref().map(|(n, f, _, _)| (n.clone(), *f)).unwrap_or((None, false));
                let why = if only_layer {
                    format!("joined to the {net} pour on {}, which is the net's only plane layer: the pour is the plane", pad.layer)
                } else {
                    let (d, what, _, straight, _) = n.unwrap_or_default();
                    format!("joined to the {net} pour on {}; nearest via to a plane layer ({what}) is {} mm from the pad through the pour's copper (straight gap {} mm; ≤ {limit} mm); the pour is far wider than a trace, so this is a legitimate plane connection", pad.layer, r3(d), r3(straight))
                };
                if filled {
                    ("pass", "pour", why)
                } else {
                    ("unverified", "pour", format!("{why}; but the zone on {} has no fill in the file (outline used): refill zones and check again", pad.layer))
                }
            } else if !connected {
                ("unverified", "none", "not connected yet: no track, via or pour touches the pad".to_string())
            } else if let Some(("pass", why)) = &chain_policy {
                ("pass", "shared_pad_ok", format!("{} mm connecting trace through another part's pad, allowed: {why}", pp.chained.as_ref().map_or(0.0, |c| c.stub_mm)))
            } else if let (Some(("unverified", why)), Some(c)) = (&chain_policy, &pp.chained) {
                ("unverified", "shared_pad", format!("{} mm connecting trace through another part's pad: {why}", c.stub_mm))
            } else if let Some(c) = &pp.chained {
                let why = chain_policy.as_ref().map(|(_, w)| format!(" ({w})")).unwrap_or_default();
                ("fail", "daisy_chain", format!("reaches the plane only through {} ({} mm of trace){why}: give this pad its own via (UG483 p.30: one-to-one lands to vias)", c.through_pads.join(", "), c.stub_mm))
            } else if island {
                ("fail", "pour_island", format!("touches only an isolated piece of the {net} pour on {} (not its main piece, and no via or through-hole pad of the net reaches that piece): it does not join the plane; join the piece to the pour or add a via", pad.layer))
            } else if let Some(p) = &pp.best {
                ("fail", "long_stub", format!("{} mm connecting trace to the nearest plane via > {limit} mm: add a via at the pad", p.stub_mm))
            } else if let Some((Some((d, _, _, straight, band)), _, _, _)) = pour.as_ref().filter(|(n, _, _, _)| n.as_ref().is_some_and(|n| n.0 - n.4 <= limit)) {
                // Review M-1: within the measure's own uncertainty of the
                // limit: not proven either way.
                ("unverified", "pour", format!("joined to the {net} pour on {}; the nearest via to a plane layer is {} mm through the pour's copper, which is over the {limit} mm limit by less than the measure's uncertainty ({} mm; straight gap {} mm): check it in KiCad or add a via at the pad", pad.layer, r3(*d), r3(*band), r3(*straight)))
            } else if let Some((Some((d, _, _, straight, _)), _, _, _)) = &pour {
                ("fail", "pour", format!("joined to the {net} pour on {} but the nearest via to a plane layer is {} mm away through the pour's copper (straight gap {} mm; > {limit} mm): add a via at the pad", pad.layer, r3(*d), r3(*straight)))
            } else {
                ("fail", "no_via", format!("the track graph finds no path from the pad to a via landing on a {net} plane layer {my_planes:?} (tracks, arcs and vias as modelled; zones other than the pad's own-layer pour are not): add a via at the pad, or check the routing if it is meant to be there"))
            };
            let connection = connection_override.unwrap_or(connection);
            // A way down landing only on an island or an unfilled zone of the
            // plane layer is not proven (Pass 19: an unfilled zone joins
            // nothing yet).
            let used: Option<PlaneTarget> = match connection {
                _ if assigned.is_some() => assigned.map(|a| a.0.target),
                "shared_pad_ok" | "shared_pad" => pp.chained.as_ref().map(|c| c.target),
                "pour" if !only_layer => pour.as_ref().and_then(|p| p.2),
                _ => None,
            };
            let (status, detail) = match (status, used.and_then(|t| doubt(t, pad.layer))) {
                ("pass", Some(why)) => ("unverified", format!("{detail}; but {why}")),
                (s, _) => (s, detail),
            };
            // `pad_uuid` and `at` tell same-numbered pads apart (a SOT-223's pin 2
            // and tab 2), for fanout_to_plane (Pass 24 review H1).
            let mut measured = json!({"pad": name, "pad_uuid": pad.uuid, "at": [r3(pad.center.0), r3(pad.center.1)], "net": net, "layer": pad.layer, "connection": connection});
            let shown = assigned.map(|a| &a.0).or(pp.chained.as_ref()).or(pp.best.as_ref());
            if let Some(p) = shown {
                if let (Value::Object(m), Value::Object(d)) = (&mut measured, describe(p)) {
                    m.extend(d);
                }
            }
            // Every other pad on the same way down, the owner's included.
            if let (Some((p, _)), Value::Object(m)) = (assigned, &mut measured) {
                let others: Vec<String> = users.get(&p.target).into_iter().flatten().filter(|j| **j != i).map(|j| format!("{}.{}", net_pads[*j].reference, net_pads[*j].number)).collect();
                if !others.is_empty() {
                    m.insert("via_shared_with".into(), json!(others));
                }
                if let PlaneTarget::Via(k) = p.target {
                    if let Some(note) = merged_note(k) {
                        m.insert("via_merged".into(), json!(note));
                        // Review L2: overlapping vias are a drill on a drill
                        // (DRC only warns hole_to_hole): name the fix.
                        warnings.push(format!("{note}: a drill on a drill; delete all but one of these vias (delete_vias), they are one way down"));
                    }
                }
            }
            if let (Value::Object(m), Some(pj)) = (&mut measured, pour_json) {
                m.insert("pour".into(), pj);
            }
            // A via whose annulus reaches into a small 2-pad passive's pad:
            // 0 mm electrically, but an open via wicks solder and can
            // tombstone the part.
            if let Some((p, _)) = assigned {
                if let PlaneTarget::Via(k) = p.target {
                    let overlaps = via_members.get(&k).into_iter().flatten().any(|&m| {
                        let v = net_vias[m];
                        polygon_distance(&[(v.x, v.y); 3], &pad.outline) < v.size / 2.0 - 1e-6
                    });
                    if overlaps && pads_of(&pad.reference) == 2 && short_side(pad) < SMALL_PAD_MM {
                        warnings.push(format!(
                            "via overlaps a {:.2} mm pad of a 2-pad part: an open via wicks solder and can tombstone it; use a filled and capped via, or keep it about 0.25 mm outside the pad edge (Eurocircuits PCB assembly guidelines: tombstoning, https://www.eurocircuits.com/pcb-assembly-guidelines-tombstoning/, not in the doc DB); the fill/cap state is not in the board file",
                            short_side(pad)
                        ));
                    }
                }
            }
            if let (Value::Object(m), false) = (&mut measured, warnings.is_empty()) {
                m.insert("warnings".into(), json!(warnings));
            }
            let key = (name.clone(), net.clone());
            let (status, detail) = match excepted.get(&key) {
                Some(ex) => {
                    emitted.insert(key);
                    if let Value::Object(m) = &mut measured {
                        m.insert("exception".into(), ex.measured.clone());
                    }
                    (ex.status, format!("{}; the plane rule alone would give {status}: {detail}", ex.detail))
                }
                None => (status, detail),
            };
            results.push(Check { kind: "plane_connection", subject: format!("{name} ({net})"), status, measured, required: required.clone(), detail });
        }
        checks.extend(results);
    }
    // Covered pads off the plane nets (e.g. a no_plane net) are reported too.
    for ((pad, net), ex) in &excepted {
        if !emitted.contains(&(pad.clone(), net.clone())) {
            checks.push(Check {
                kind: "plane_connection",
                subject: format!("{pad} ({net})"),
                status: ex.status,
                measured: json!({"pad": pad, "net": net, "connection": "excepted", "exception": ex.measured}),
                required: Value::Null,
                detail: ex.detail.clone(),
            });
        }
    }
    checks
}

/// One pad's `plane_connection` verdict, for `fanout_to_plane` (Pass 24).
#[derive(Debug, Clone)]
pub(crate) struct PlaneVerdict {
    /// `REF.PAD`.
    pub pad: String,
    pub net: String,
    pub status: String,
    pub detail: String,
    pub measured: Value,
    pub required: Value,
}

/// The `plane_connection` check alone, on a board, as `check_design_intent`
/// runs it (same pads, copper, stack-up and exceptions).
pub(crate) fn plane_verdicts(tree: &SexpNode, intent: &DesignIntent) -> Vec<PlaneVerdict> {
    let pads = copper_pads(tree);
    let copper = board_copper(tree);
    let (layers, planes, _) = stack_and_planes(intent, Some(tree));
    let vias = konnect_sexp::board::vias(tree).items;
    plane_connection_checks(tree, intent, &pads, &copper, &vias, &layers, &planes)
        .into_iter()
        .filter(|c| c.kind == "plane_connection")
        .map(|c| PlaneVerdict {
            pad: c.measured["pad"].as_str().unwrap_or("").to_string(),
            net: c.measured["net"].as_str().unwrap_or("").to_string(),
            status: c.status.to_string(),
            detail: c.detail,
            measured: c.measured,
            required: c.required,
        })
        .collect()
}

/// The design intent saved beside a board (`<stem>.intent.json`), or the
/// empty intent when there is none, and the file it came from.
pub(crate) fn intent_for_board(board: &Path) -> anyhow::Result<(DesignIntent, Option<PathBuf>)> {
    let stem = project_stem(board)?;
    let (intent, text) = load_intent(&stem)?;
    Ok((intent, text.map(|_| intent_path(&stem))))
}

/// Review F-INT1: the design intent for a tool that acts on the board. A
/// missing intent file is the empty intent; one that exists but cannot be
/// used (a JSON error, a failed check, another schema) is a refusal, as in
/// fanout_to_plane and the pin-swap tools: the intent decides which nets
/// are planes, their exceptions and limits, and `load_intent` must never
/// turn a broken file into "no limit". Only check_routability (advice,
/// with `intent_note`) and update_pcb_from_schematic (which uses the
/// intent for one follow-up hint, with `intent_note`) run on without it.
pub(crate) fn intent_or_refusal(board: &Path, tool: &str) -> Result<(DesignIntent, Option<PathBuf>), String> {
    intent_checked(board).map_err(|error| format!("{tool} refused: {error:#}"))
}

/// [`intent_or_refusal`] as an error, for code that runs inside a tool.
pub(crate) fn intent_checked(board: &Path) -> anyhow::Result<(DesignIntent, Option<PathBuf>)> {
    intent_for_board(board).map_err(|error| {
        anyhow::anyhow!(
            "the design intent beside the board cannot be used ({error:#}). It decides the plane nets, \
             their exceptions and the limits this tool applies, so the tool does not run without it. Fix the file \
             (get_design_intent shows the error; set_design_intent writes a valid one) or move it aside, then call again. \
             Nothing was changed"
        )
    })
}

/// The plane-connection limits the check will use: the default with its
/// source, intent-wide and per-net overrides, and the exceptions.
fn plane_requirements(intent: &DesignIntent, board: Option<&SexpNode>) -> Value {
    let (layers, planes, _) = stack_and_planes(intent, board);
    let (limit, source) = plane_stub_limit(&layers, &planes);
    let per_net: BTreeMap<&String, f64> = intent.nets.iter().filter_map(|(k, n)| n.max_plane_stub_mm.map(|v| (k, v))).collect();
    json!({
        "default_max_stub_mm": limit,
        "default_source": source,
        "max_stub_mm": intent.max_plane_stub_mm,
        "per_net_max_stub_mm": per_net,
        "exceptions": intent.plane_exceptions,
        "applies_to": "every SMD pad on a net with an inner-layer zone, or a `plane` net with a zone",
    })
}

// ─── Plane exceptions: the alternative rules ────────────────────────────────

/// Plane vias required at a switching regulator's PGND pins or thermal pad
/// (Konnect judgement; LMR33630 asks for "an array of heat-sinking vias" under
/// the thermal pad without a count [docdb ti-lmr33630-layout]).
const HOT_LOOP_MIN_VIAS: u32 = 2;
/// Tie part to converter, mm, for a split ground (Konnect judgement; Johnson:
/// "ties to other grounds at one point, underneath the ADC"
/// [docdb johnson-edn-adc-grounding]).
const SPLIT_TIE_MM: f64 = 5.0;

/// A covered pad's result under its exception's alternative rule.
#[derive(Clone)]
struct PadExcept {
    status: &'static str,
    detail: String,
    measured: Value,
}

/// The zone layers a via lands on (its span reaches the layer and the zone's
/// copper reaches the via), each with how it lands: a zone without a fill
/// in the file is read by its outline and lands `Unfilled`, never as the
/// plane (Pass 19: an unfilled zone joins nothing yet).
fn via_lands_on<'z>(z: &'z ZoneLayers, v: &konnect_sexp::board::Via, layers: &LayerStack) -> Vec<(&'z String, Landing)> {
    let span: Vec<usize> = v.layers.iter().filter_map(|l| layers.index(l)).collect();
    let (lo, hi) = (span.iter().min().copied().unwrap_or(1), span.iter().max().copied().unwrap_or(0));
    let p = (v.x, v.y);
    z.outlines
        .keys()
        .filter(|l| layers.index(l).is_some_and(|i| i >= lo && i <= hi))
        .filter_map(|l| z.landing(l, &[p, p, p], v.size / 2.0 + 1e-6).map(|q| (l, q)))
        .collect()
}

/// Per graph node: the indices (into the net's pads, in [`net_graph`] order)
/// of the pads it lies on; a pad node lists its own pad.
fn pads_on_nodes(graph: &NetGraph, pad_count: usize) -> Vec<Vec<usize>> {
    let first = graph.pads.first().map_or(usize::MAX, |p| p.1);
    let index = |node: usize| node.checked_sub(first).filter(|i| *i < pad_count);
    let mut on = vec![Vec::new(); graph.adj.len()];
    for (a, b, kind) in &graph.edges {
        if matches!(kind, EdgeKind::Pad) {
            for (x, y) in [(*a, *b), (*b, *a)] {
                if let Some(j) = index(x) {
                    on[y].push(j);
                }
            }
        }
    }
    for (j, (_, node)) in graph.pads.iter().enumerate() {
        on[*node].push(j);
    }
    on
}

/// Footprints that are net ties (KiCad `net_tie_pad_groups`, or a NetTie
/// library footprint).
fn net_tie_refs(tree: &SexpNode) -> BTreeSet<String> {
    konnect_sexp::board::footprints(tree)
        .into_iter()
        .filter(|fp| fp.find("net_tie_pad_groups").is_some() || fp.get(1).and_then(SexpNode::as_str).is_some_and(|n| n.contains("NetTie")))
        .filter_map(|fp| {
            fp.find_all("property")
                .into_iter()
                .find(|p| p.get(1).and_then(SexpNode::as_str) == Some("Reference"))
                .and_then(|p| p.get(2))
                .and_then(SexpNode::as_str)
                .map(str::to_string)
        })
        .collect()
}

/// Board data the exception rules read.
struct ExceptCtx<'a> {
    tree: &'a SexpNode,
    pads: &'a [CopperPad],
    copper: &'a BTreeMap<String, NetCopper>,
    vias: &'a [konnect_sexp::board::Via],
    layers: &'a LayerStack,
    planes: &'a BTreeSet<String>,
    zones: &'a BTreeMap<String, ZoneLayers>,
    plane_nets: &'a [String],
    near_mm: f64,
}

impl ExceptCtx<'_> {
    /// Default length of a short same-layer join (hot loop, vendor reference
    /// ground): the 1 nH hot-loop budget over L′ of a 0.3 mm outer trace.
    fn short_join_default(&self) -> (f64, String) {
        let outer = self.layers.copper.first().map(|c| c.0.clone()).unwrap_or_default();
        match self.layers.model(&outer, self.planes) {
            Ok(m) => {
                let l = m.per_mm(0.3).l_nh_per_mm;
                (((HOT_LOOP_NH / l) * 10.0).floor() / 10.0, format!("default: {HOT_LOOP_NH} nH hot-loop budget / {l:.3} nH/mm (0.3 mm on {outer}); Konnect judgement, LMR33630: input caps \"as close as possible to the VIN and GND terminals\" [docdb ti-lmr33630-layout]"))
            }
            Err(_) => (3.0, "default: fallback 3 mm (no outer line model); Konnect judgement".to_string()),
        }
    }

    fn graph(&self, net: &str) -> NetGraph {
        let empty = NetCopper { segments: vec![], has_zone: false };
        net_graph(net, self.copper.get(net).unwrap_or(&empty), self.pads, self.vias, self.layers)
    }

    fn pin(&self, name: &str) -> Vec<&CopperPad> {
        let Some((r, n)) = ref_pad(name) else { return Vec::new() };
        self.pads.iter().filter(|p| p.reference == r && p.number == n).collect()
    }

    /// A short local join from `from` to any of `to` on `net`: the routed
    /// path ([`tie_path`]) or, failing that, a filled pour of the net on the
    /// pad's layer touching both (straight pad-edge distance). `Some(true)`
    /// pass, `Some(false)` fail, `None` unverified.
    fn local_join(&self, net: &str, graph: &NetGraph, from: &CopperPad, to: &[&CopperPad], limit: f64, max_vias: Option<u32>) -> (Option<bool>, Value, String) {
        // A same-layer rule cannot be met by a surface pad on the other side
        // from every target: no copper joins them without a via.
        if max_vias == Some(0) && from.smd && !to.is_empty() && to.iter().all(|t| t.smd && t.layer != from.layer) {
            return (
                Some(false),
                json!({"max_path_mm": limit, "max_vias": 0, "pad_layer": from.layer, "target_layers": to.iter().map(|t| t.layer).collect::<BTreeSet<_>>()}),
                format!("the pad is on {} and every target pad on the other side: no same-layer join without a via", from.layer),
            );
        }
        // A 0-via rule searches without barrels; fall back to any path to report it.
        let path = if max_vias == Some(0) {
            tie_path_with(graph, net, &[from], to, self.layers, self.planes, true).or_else(|| tie_path(graph, net, &[from], to, self.layers, self.planes))
        } else {
            tie_path(graph, net, &[from], to, self.layers, self.planes)
        };
        let pour = self.zones.get(net).and_then(|z| {
            let touching = z.touching_pad(from.layer, &from.outline);
            let polys = z.copper(from.layer);
            // Only targets with copper on the pour's layer: a surface pad on
            // the other side is not joined by this pour, whatever its outline.
            let targets: Vec<&&CopperPad> = to
                .iter()
                .filter(|t| t.layer == from.layer || !t.smd)
                .filter(|t| touching.iter().any(|&i| outlines_meet(&t.outline, &polys[i], 0.01)))
                .collect();
            if targets.is_empty() {
                return None;
            }
            // Review G-M4: the join is as long as the way through the pour's
            // copper (round slots and necks, out through thermal spokes), not
            // the straight gap; both are reported.
            let straight = targets.iter().map(|t| polygon_distance(&from.outline, &t.outline)).fold(f64::INFINITY, f64::min);
            let pieces: Vec<&[Pt]> = touching.iter().map(|&i| polys[i].as_slice()).collect();
            let field = CopperField::from_source(&pieces, &from.outline, POUR_PATH_REACH_MM);
            let through = targets.iter().filter_map(|t| field.measure_to(&t.outline, 0.0)).min_by(|a, b| a.mm.total_cmp(&b.mm));
            Some(PourJoin { path_mm: through.map(|t| r3(t.mm)), band_mm: through.map_or(0.0, |t| r3(t.band_mm)), straight_mm: r3(straight), grid_mm: r3(field.step()), filled: z.has_fill(from.layer) })
        });
        let mut measured = json!({"max_path_mm": limit});
        if let (Value::Object(m), Some(p)) = (&mut measured, &path) {
            m.insert("path_mm".into(), json!(p.path_mm));
            m.insert("vias".into(), json!(p.vias));
            m.insert("to_pad".into(), json!(p.to_pad));
            m.insert("layers".into(), json!(p.layers));
            m.insert("est_inductance_nh".into(), json!(p.est_inductance_nh));
        }
        if let (Value::Object(m), Some(p)) = (&mut measured, &pour) {
            m.insert("pour_distance_mm".into(), json!(p.straight_mm));
            m.insert("pour_path_mm".into(), json!(p.path_mm));
            m.insert("pour_path_grid_mm".into(), json!(p.grid_mm));
            m.insert("pour_path_band_mm".into(), json!(p.band_mm));
            m.insert("pour_filled".into(), json!(p.filled));
            m.insert("pour_measure".into(), json!(POUR_MEASURE));
        }
        if let Some(p) = &path {
            let vias_ok = max_vias.is_none_or(|v| p.vias <= v);
            if p.path_mm <= limit && vias_ok {
                let warn = if max_vias.is_none() && p.vias > 0 { format!(" ({} vias; none is preferred)", p.vias) } else { String::new() };
                return (Some(true), measured, format!("routed {} mm to {} (≤ {limit} mm){warn}", p.path_mm, p.to_pad));
            }
        }
        match pour.as_ref().and_then(|p| p.path_mm.map(|d| (d, p))) {
            Some((d, p)) if p.filled && d <= limit => (Some(true), measured, format!("joined through the {net} pour on {}, {d} mm through its copper (straight gap {} mm; ≤ {limit} mm)", from.layer, p.straight_mm)),
            Some((d, p)) if !p.filled && d <= limit => (None, measured, format!("only a {net} zone on {} without a fill in the file joins them ({d} mm): refill zones and check again", from.layer)),
            // Review M-1: over the limit by less than the measure's own
            // uncertainty: not proven either way.
            Some((d, p)) if d - p.band_mm <= limit && path.as_ref().is_none_or(|q| q.path_mm > limit) => (None, measured, format!("joined through the {net} pour on {}, {d} mm through its copper: over the {limit} mm limit by less than the measure's uncertainty ({} mm; straight gap {} mm); check it in KiCad", from.layer, p.band_mm, p.straight_mm)),
            _ => match &path {
                Some(p) => (Some(false), measured, format!(
                    "routed {} mm with {} vias to {} (limit {limit} mm{})",
                    p.path_mm,
                    p.vias,
                    p.to_pad,
                    max_vias.map(|v| format!(", {v} vias")).unwrap_or_default()
                )),
                None => (Some(false), measured, "no copper path found by the track graph, and no shared filled pour on the pad's layer".to_string()),
            },
        }
    }

    /// Shortest routed path from `start` (index into `net_pads`) to any pad
    /// satisfying `is_target`, not through the copper of other parts' pads
    /// (pads of `allowed_ref` excepted): (track length, vias).
    fn own_trace(&self, graph: &NetGraph, net_pads: &[&CopperPad], start: usize, is_target: impl Fn(usize) -> bool, allowed_ref: &str) -> Option<(f64, u32)> {
        let on = pads_on_nodes(graph, net_pads.len());
        let me = &net_pads[start].reference;
        let foreign = |node: usize| on[node].iter().any(|&j| &net_pads[j].reference != me && net_pads[j].reference != allowed_ref);
        let (dist, pred) = graph.shortest_from(&[graph.pads[start].1], |_, v, e| {
            if foreign(v) {
                return f64::INFINITY;
            }
            match e {
                EdgeKind::Track { len, .. } => *len,
                EdgeKind::Barrel { height, .. } => *height,
                EdgeKind::Pad => 0.0,
            }
        });
        let end = graph.pads.iter().enumerate().filter(|(j, (_, n))| is_target(*j) && dist[*n].is_finite()).min_by(|a, b| dist[a.1 .1].total_cmp(&dist[b.1 .1]))?.1 .1;
        let (_, steps) = graph.path(&pred, end);
        let (mut len, mut used) = (0.0, BTreeSet::new());
        for (e, _) in steps {
            match e {
                EdgeKind::Track { len: l, .. } => len += l,
                EdgeKind::Barrel { via, .. } => {
                    used.insert(*via);
                }
                EdgeKind::Pad => {}
            }
        }
        Some((r3(len), used.len() as u32))
    }
}

/// Evaluate every plane exception's alternative rule: per covered pad
/// (keyed by `REF.PAD` and net) and one `plane_exception` check each.
fn evaluate_plane_exceptions(intent: &DesignIntent, cx: &ExceptCtx) -> (BTreeMap<(String, String), PadExcept>, Vec<Check>) {
    let mut covered: BTreeMap<(String, String), PadExcept> = BTreeMap::new();
    let mut checks = Vec::new();
    let board_nets: BTreeSet<String> = konnect_sexp::net::collect_net_keys(cx.tree).into_iter().collect();
    let name = |p: &CopperPad| format!("{}.{}", p.reference, p.number);
    for e in &intent.plane_exceptions {
        let kind = e.kind();
        let mut check = Check { kind: "plane_exception", subject: e.label(), status: "pass", measured: json!({"kind": kind}), required: Value::Null, detail: String::new() };
        let unknown = e.unknown_on(cx.pads, &board_nets);
        if !unknown.is_empty() {
            check.status = "fail";
            check.detail = format!("names {} that the board does not have: fix the exception (local nets carry the sheet path, e.g. /AGND)", unknown.join(", "));
            checks.push(check);
            continue;
        }
        let source = e.source().to_string();
        let mut cover = |p: &CopperPad, net: &str, status: &'static str, detail: String, measured: Value| {
            let mut m = json!({"kind": kind, "source": source});
            if let (Value::Object(a), Value::Object(b)) = (&mut m, measured) {
                a.extend(b);
            }
            covered.insert((name(p), net.to_string()), PadExcept { status, detail: format!("excepted ({kind}, source: {source}): {detail}"), measured: m });
        };
        let worst = |a: &'static str, b: &'static str| {
            let rank = |s: &str| match s {
                "fail" => 2,
                "unverified" => 1,
                _ => 0,
            };
            if rank(b) > rank(a) { b } else { a }
        };
        match e {
            PlaneException::SwitchingHotLoop { regulator, input_caps, pgnd_pins, max_path_mm, min_vias, .. } => {
                let pg: Vec<&CopperPad> = pgnd_pins.iter().flat_map(|p| cx.pin(p)).collect();
                let Some(net) = pg.iter().find_map(|p| p.net.clone()) else {
                    check.status = "fail";
                    check.detail = "the PGND pins have no net".into();
                    checks.push(check);
                    continue;
                };
                let (limit, limit_src) = match max_path_mm {
                    Some(v) => (*v, "user".to_string()),
                    None => cx.short_join_default(),
                };
                let need = min_vias.unwrap_or(HOT_LOOP_MIN_VIAS);
                // Plane vias at the PGND pins or the regulator's pads on PGND
                // (thermal pad), pad edge to via edge within the plane-stub limit.
                let anchors: Vec<&CopperPad> = cx.pads.iter().filter(|p| (p.reference == *regulator && p.net.as_deref() == Some(net.as_str())) || pg.iter().any(|q| std::ptr::eq(*q, *p))).collect();
                let z = cx.zones.get(&net);
                // (x, y, pad edge mm, lands on the main filled piece of a
                // layer off the PGND pin's).
                let near: Vec<(f64, f64, f64, bool)> = cx
                    .vias
                    .iter()
                    .filter(|v| v.net.as_deref() == Some(net.as_str()))
                    .filter_map(|v| {
                        let lands: Vec<Landing> = z.map(|z| via_lands_on(z, v, cx.layers).into_iter().filter(|l| l.0.as_str() != pg[0].layer).map(|l| l.1).collect()).unwrap_or_default();
                        let best = lands.into_iter().min()?;
                        let d = anchors.iter().map(|a| (polygon_distance(&[(v.x, v.y); 3], &a.outline) - v.size / 2.0).max(0.0)).fold(f64::INFINITY, f64::min);
                        (d <= cx.near_mm).then_some((r3(v.x), r3(v.y), r3(d), best == Landing::Main))
                    })
                    .collect();
                let proven = near.iter().filter(|v| v.3).count();
                let vias_ok = proven as u32 >= need;
                // Enough vias only when those landing on an island or an
                // unfilled zone count: not proven either way.
                let vias_open = !vias_ok && near.len() as u32 >= need;
                let graph = cx.graph(&net);
                let mut status = if vias_ok { "pass" } else if vias_open { "unverified" } else { "fail" };
                let mut notes = Vec::new();
                for cap in input_caps {
                    let cap_pads: Vec<&CopperPad> = cx.pads.iter().filter(|p| p.reference == *cap && p.smd && p.net.as_deref() == Some(net.as_str())).collect();
                    if cap_pads.is_empty() {
                        status = "fail";
                        notes.push(format!("{cap} has no SMD pad on {net}"));
                    }
                    for p in cap_pads {
                        let (ok, mut m, d) = cx.local_join(&net, &graph, p, &pg, limit, Some(0));
                        if let Value::Object(mm) = &mut m {
                            mm.insert("plane_vias_at_pgnd".into(), json!(proven));
                            mm.insert("min_vias".into(), json!(need));
                        }
                        let s = match (ok, vias_ok, vias_open) {
                            (Some(false), _, _) | (_, false, false) => "excepted_fail",
                            (None, _, _) | (_, false, true) => "excepted_unverified",
                            (Some(true), true, _) => "excepted_pass",
                        };
                        status = worst(status, if s == "excepted_fail" { "fail" } else if s == "excepted_unverified" { "unverified" } else { "pass" });
                        cover(p, &net, s, format!(
                            "hot loop to PGND on its own layer: {d}; {} plane vias at the PGND pins/thermal pad (need {need}){}{}",
                            proven,
                            if near.len() > proven { format!(", {} more landing only on an island or an unfilled zone (refill zones and check again)", near.len() - proven) } else { String::new() },
                            if p.layer == pg[0].layer { "" } else { "; the cap is on the other side from the PGND pin" }
                        ), m);
                    }
                }
                check.status = status;
                check.measured = json!({"kind": kind, "net": net, "plane_vias_at_pgnd": proven, "vias": near.iter().map(|v| json!({"at": [v.0, v.1], "pad_edge_mm": v.2, "on_main_fill": v.3})).collect::<Vec<_>>(), "within_mm": cx.near_mm});
                check.required = json!({"min_vias": need, "max_path_mm": limit, "path_source": limit_src});
                check.detail = format!("input caps close the hot loop to {} on the outer layer, and the PGND node reaches the plane through ≥ {need} vias{}", pgnd_pins.join(", "), if notes.is_empty() { String::new() } else { format!("; {}", notes.join("; ")) });
            }
            PlaneException::CrystalLocalGround { crystal, load_caps, vss_pin, max_path_mm, .. } => {
                let vss = cx.pin(vss_pin);
                let Some(net) = vss.iter().find_map(|p| p.net.clone()) else {
                    check.status = "fail";
                    check.detail = format!("{vss_pin} has no net");
                    checks.push(check);
                    continue;
                };
                let (limit, limit_src) = match max_path_mm {
                    Some(v) => (*v, "user".to_string()),
                    None => {
                        let t = Tie { part: crystal.clone(), to: crystal.clone(), kind: Some("crystal".into()), ..Default::default() };
                        let l = tie_limits(&t, cx.layers, cx.planes);
                        (l.max_path_mm.unwrap_or(6.0), format!("default: the crystal trace budget (Konnect judgement): {}", l.sources.get("max_path_mm").cloned().unwrap_or_default()))
                    }
                };
                let graph = cx.graph(&net);
                let mut status = "pass";
                let parts: Vec<&String> = load_caps.iter().chain(std::iter::once(crystal)).collect();
                for part in parts {
                    for p in cx.pads.iter().filter(|p| p.reference == *part && p.smd && p.net.as_deref() == Some(net.as_str())) {
                        let (ok, m, d) = cx.local_join(&net, &graph, p, &vss, limit, None);
                        let s = match ok {
                            Some(true) => "excepted_pass",
                            Some(false) => "excepted_fail",
                            None => "excepted_unverified",
                        };
                        status = worst(status, match ok { Some(true) => "pass", Some(false) => "fail", None => "unverified" });
                        cover(p, &net, s, format!("local return to {vss_pin}: {d}"), m);
                    }
                }
                check.status = status;
                check.measured = json!({"kind": kind, "net": net});
                check.required = json!({"max_path_mm": limit, "path_source": limit_src});
                check.detail = format!("load caps and crystal GND return to {vss_pin} locally (ST AN2867 \"Oscillator design guide for STM8 and STM32\", not retrieved: st.com unreachable); opt-in, because published guidance is mixed (a guard ring versus a continuous plane under the crystal)");
            }
            PlaneException::SplitGround { analog_net, digital_net, tie, converter, max_tie_mm, allowed_bridges, .. } => {
                let ties = net_tie_refs(cx.tree);
                // Parts with pads on both nets.
                let mut bridges: BTreeMap<&str, bool> = BTreeMap::new();
                for p in cx.pads.iter().filter(|p| p.net.as_deref() == Some(analog_net.as_str())) {
                    if cx.pads.iter().any(|q| q.reference == p.reference && q.net.as_deref() == Some(digital_net.as_str())) {
                        // Every part on both nets is a tie (0 Ω, bead, solder
                        // bridge, jumper, connector …) except capacitors and
                        // parts the user lists in `allowed_bridges`.
                        let dc = ties.contains(&p.reference) || (ref_kind(&p.reference) != "capacitor" && !allowed_bridges.contains(&p.reference));
                        bridges.insert(p.reference.as_str(), dc);
                    }
                }
                let (tie_part, pins_ok) = match tie.split_once('|') {
                    Some((a, b)) => {
                        let (pa, pb) = (cx.pin(a), cx.pin(b));
                        let nets: BTreeSet<Option<&str>> = pa.iter().chain(pb.iter()).map(|p| p.net.as_deref()).collect();
                        (a.split_once('.').map(|x| x.0.to_string()).unwrap_or_default(), nets.contains(&Some(analog_net.as_str())) && nets.contains(&Some(digital_net.as_str())))
                    }
                    None => (tie.clone(), bridges.contains_key(tie.as_str())),
                };
                let allowed: BTreeSet<&str> = std::iter::once(tie_part.as_str()).chain(converter.as_deref()).collect();
                let extra: Vec<&str> = bridges.iter().filter(|(r, dc)| **dc && !allowed.contains(**r)).map(|(r, _)| *r).collect();
                let other: Vec<&str> = bridges.iter().filter(|(r, dc)| !**dc && !allowed.contains(**r)).map(|(r, _)| *r).collect();
                let limit = max_tie_mm.unwrap_or(SPLIT_TIE_MM);
                let at_package: (Option<bool>, Option<f64>) = if tie.contains('|') {
                    (Some(true), Some(0.0))
                } else {
                    match converter {
                        Some(c) => {
                            let d = cx.pads.iter().filter(|p| p.reference == *tie).flat_map(|a| cx.pads.iter().filter(|p| p.reference == *c).map(move |b| polygon_distance(&a.outline, &b.outline))).fold(f64::INFINITY, f64::min);
                            (Some(d <= limit), d.is_finite().then(|| r3(d)))
                        }
                        None => (None, None),
                    }
                };
                let mut problems = Vec::new();
                if !pins_ok {
                    problems.push(if tie.contains('|') { format!("the tie pins {tie} are not one on {analog_net} and one on {digital_net}") } else { format!("{tie} has no pads on both {analog_net} and {digital_net}") });
                }
                if !extra.is_empty() {
                    problems.push(format!("more tie points between the nets: {} (exactly one is allowed)", extra.join(", ")));
                }
                if at_package.0 == Some(false) {
                    problems.push(format!("the tie is {} mm from the converter (> {limit} mm): put it at the package", at_package.1.unwrap_or(f64::INFINITY)));
                }
                check.status = if !problems.is_empty() { "fail" } else if at_package.0.is_none() { "unverified" } else { "pass" };
                let analog_plane = cx.plane_nets.contains(analog_net);
                check.measured = json!({"kind": kind, "tie": tie, "tie_points": bridges.iter().filter(|(_, dc)| **dc).map(|(r, _)| *r).collect::<Vec<_>>(), "other_parts_on_both_nets": other, "allowed_bridges": allowed_bridges, "tie_to_converter_mm": at_package.1, "analog_net_is_a_plane": analog_plane});
                check.required = json!({"tie_points": 1, "max_tie_mm": limit});
                check.detail = format!(
                    "{}{}; pads on {analog_net} are plane-checked against {analog_net}'s own zones{}. Tie points counted: every part with pads on both nets except capacitors and `allowed_bridges` (net ties, 0 Ω, beads, solder bridges, jumpers, connectors), besides the named tie and converter. Note: ADI MT-031 (\"Grounding Data Converters and Solving the Mystery of AGND and DGND\", not retrieved: analog.com returns 502) now prefers one solid ground plane with partitioned placement over a split; Johnson: one connection \"underneath the ADC, and nowhere else\" [docdb johnson-edn-adc-grounding]",
                    if problems.is_empty() { "one tie point at the converter".to_string() } else { problems.join("; ") },
                    if at_package.0.is_none() { "; give `converter` so the tie's position can be checked" } else { "" },
                    if analog_plane { "" } else { " (it is not a plane net, so none are)" }
                );
            }
            PlaneException::NoPlane { net, star_point, max_path_mm, .. } => {
                let net_pads: Vec<&CopperPad> = cx.pads.iter().filter(|p| p.net.as_deref() == Some(net.as_str())).collect();
                let graph = cx.graph(net);
                let star = star_point.as_deref().and_then(ref_pad);
                let mut status = if star.is_some() { "pass" } else { "unverified" };
                let mut count = 0;
                for (i, p) in net_pads.iter().enumerate().filter(|(_, p)| p.smd) {
                    if star.is_some_and(|(r, n)| p.reference == r && p.number == n) {
                        continue;
                    }
                    count += 1;
                    let Some((sr, sn)) = star else {
                        cover(p, net, "excepted_unverified", "no plane on this net: the plane rule does not apply; give `star_point` to check that each pad has its own trace to it".into(), json!({}));
                        continue;
                    };
                    let found = cx.own_trace(&graph, &net_pads, i, |j| net_pads[j].reference == sr && net_pads[j].number == sn, sr);
                    let (s, d, m) = match found {
                        Some((len, v)) if max_path_mm.is_none_or(|m| len <= m) => ("excepted_pass", format!("own trace to {sr}.{sn}: {len} mm, {v} vias"), json!({"path_mm": len, "vias": v, "max_path_mm": max_path_mm})),
                        Some((len, v)) => ("excepted_fail", format!("own trace to {sr}.{sn}: {len} mm > {} mm", max_path_mm.unwrap_or_default()), json!({"path_mm": len, "vias": v, "max_path_mm": max_path_mm})),
                        None => ("excepted_fail", format!("the track graph finds no trace of its own to {sr}.{sn} (not through another part's pad)"), json!({"max_path_mm": max_path_mm})),
                    };
                    status = worst(status, if s == "excepted_fail" { "fail" } else { "pass" });
                    cover(p, net, s, d, m);
                }
                check.status = if count == 0 { "unverified" } else { status };
                check.measured = json!({"kind": kind, "net": net, "pads": count});
                check.detail = format!(
                    "{net} has no plane: each SMD pad joins {} by its own trace{}{}",
                    star_point.as_deref().unwrap_or("its star point (not given)"),
                    if count == 0 { "; matches no SMD pad" } else { "" },
                    if cx.plane_nets.contains(net) { "; note: the net does have an inner-layer zone" } else { "" }
                );
            }
            PlaneException::VendorReferenceGround { pad, via_pin, max_path_mm, .. } => {
                let (targets, from) = (cx.pin(via_pin), cx.pin(pad));
                let Some(net) = from.iter().find_map(|p| p.net.clone()) else {
                    check.status = "fail";
                    check.detail = format!("{pad} has no net");
                    checks.push(check);
                    continue;
                };
                let same: Vec<&CopperPad> = targets.iter().copied().filter(|t| t.net.as_deref() == Some(net.as_str())).collect();
                let (limit, limit_src) = match max_path_mm {
                    Some(v) => (*v, "user".to_string()),
                    None => cx.short_join_default(),
                };
                let graph = cx.graph(&net);
                let mut status = "pass";
                if same.is_empty() {
                    status = "fail";
                }
                for p in &from {
                    let (ok, m, d) = if same.is_empty() { (Some(false), json!({}), format!("{via_pin} is not on {net}")) } else { cx.local_join(&net, &graph, p, &same, limit, Some(0)) };
                    let s = match ok {
                        Some(true) => "excepted_pass",
                        Some(false) => "excepted_fail",
                        None => "excepted_unverified",
                    };
                    status = worst(status, match ok { Some(true) => "pass", Some(false) => "fail", None => "unverified" });
                    cover(p, &net, s, format!("grounded through {via_pin} on its own layer, no via: {d}"), m);
                }
                check.status = status;
                check.measured = json!({"kind": kind, "net": net});
                check.required = json!({"max_path_mm": limit, "path_source": limit_src, "max_vias": 0});
                check.detail = format!("{pad} is grounded through chip pin {via_pin} as the vendor reference layout does, exempt from its own plane via (e.g. nRF52840 OPS v0.5 §56.8: grounded via VSS_PA \"to create additional filtering of harmonic components\" [docdb nordic-nrf52840-ops-v0-5])");
            }
            PlaneException::Datasheet { pad, net, rule, .. } => {
                let mut count = 0;
                for p in cx.pads.iter().filter(|p| p.smd) {
                    let Some(n) = p.net.as_deref() else { continue };
                    let pad_ok = pad.as_deref().is_none_or(|x| match ref_pad(x) {
                        Some((r, num)) => p.reference == r && p.number == num,
                        None => p.reference == x,
                    });
                    if pad_ok && net.as_deref().is_none_or(|x| x == n) && (net.is_some() || cx.plane_nets.iter().any(|pn| pn == n)) {
                        count += 1;
                        cover(p, n, "excepted_unverified", format!("datasheet rule (not checked by Konnect): {rule}"), json!({"rule": rule}));
                    }
                }
                check.status = "unverified";
                check.measured = json!({"kind": kind, "pads": count, "rule": rule});
                check.detail = if count == 0 { format!("matches no SMD pad: check the reference, pad and net; rule: {rule}") } else { format!("{count} pad(s) follow the datasheet rule instead (not checked): {rule}") };
            }
        }
        checks.push(check);
    }
    (covered, checks)
}

/// Per plane net: pad counts by status and the worst connecting traces.
fn plane_connection_summary(checks: &[Check]) -> Value {
    /// Per net: counts by status, and failing pads as (stub, pad,
    /// connection, status). A pad failing its exception's own rule
    /// (`excepted_fail`) is a failure too, labelled by its status.
    type NetTally<'a> = (BTreeMap<&'a str, usize>, Vec<(f64, String, &'a str, &'a str)>);
    let mut nets: BTreeMap<String, NetTally> = BTreeMap::new();
    for c in checks.iter().filter(|c| c.kind == "plane_connection") {
        let net = c.measured["net"].as_str().unwrap_or_default().to_string();
        let e = nets.entry(net).or_default();
        *e.0.entry(c.status).or_default() += 1;
        if c.status == "fail" || c.status == "excepted_fail" {
            let stub = c.measured["stub_mm"].as_f64().unwrap_or(f64::INFINITY);
            e.1.push((stub, c.measured["pad"].as_str().unwrap_or_default().to_string(), c.measured["connection"].as_str().unwrap_or_default(), c.status));
        }
    }
    let out: serde_json::Map<String, Value> = nets
        .into_iter()
        .map(|(net, (counts, mut worst))| {
            worst.sort_by(|a, b| b.0.total_cmp(&a.0));
            let worst: Vec<Value> = worst.iter().take(5).map(|(s, p, c, st)| json!({"pad": p, "stub_mm": s.is_finite().then_some(*s), "connection": c, "status": st})).collect();
            (net, json!({"by_status": counts, "worst_failing": worst}))
        })
        .collect();
    if out.is_empty() {
        return json!({"note": "no plane nets found: no zone covers a quarter of the board on an inner layer, and no intent net is a `plane` net with a zone (set the net's plane_layers to name one)"});
    }
    Value::Object(out)
}

/// How much of a net's routed length meets its impedance target.
#[derive(Debug, Default, Serialize)]
struct ImpedanceProfile {
    total_mm: f64,
    in_tolerance_mm: f64,
    out_of_tolerance_mm: f64,
    /// No reference model for the layer, or no plane under the segment:
    /// `no_model_mm` + `no_plane_mm`.
    unmodelled_mm: f64,
    /// No model for the layer, or a plane zone with no fill in the file
    /// there: the impedance is unknown.
    no_model_mm: f64,
    /// Over no filled copper of a plane net on a reference layer (a split or
    /// a void), outside the transition: counted as out of tolerance (review
    /// B-F5; TI SPRAAR7J §2.4).
    no_plane_mm: f64,
    /// Over the void a via or through-hole pad of the net itself cuts in the
    /// plane (the plane's own clearance around it): reported, not judged.
    transition_mm: f64,
    /// Pair copper with no parallel partner segment beside it (escape
    /// excluded): reported; beyond [`UNCOUPLED_ALLOWANCE_MM`] unverified.
    uncoupled_mm: f64,
    /// The length the check judges: total less escape and transition.
    judged_mm: f64,
    /// `uncoupled_mm` and `no_plane_mm` as fractions of `judged_mm`.
    uncoupled_fraction: f64,
    no_plane_fraction: f64,
    /// Modelled, but outside the formula's fitted range.
    outside_fit_mm: f64,
    z_min_ohm: Option<f64>,
    z_max_ohm: Option<f64>,
    gap_min_mm: Option<f64>,
    gap_max_mm: Option<f64>,
    /// Pass 31 (board run #17): copper within one pin pitch of a pad of its
    /// own net, the package escape. Reported with its impedance range, left
    /// out of the tolerance fraction and of the modelled length.
    #[serde(skip_serializing_if = "Option::is_none")]
    escape_mm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    escape_z_ohm: Option<(f64, f64)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    escape_basis: Option<&'static str>,
    reasons: Vec<String>,
}

const ESCAPE_BASIS: &str = "within min(one pin pitch, 1.0 mm) of an IC pad of its own net (a part with 3 or more pads, not a connector; pitch: centre distance to the nearest other pad of the footprint) is the package escape, where the pins set the spacing: reported, not counted against tolerance. TI SPRAAR7J §3.3 (docdb ti-spraar7j): deviations from pair symmetry occur naturally in package escape and must be as short as possible, with break-out within 0.25 in of the package; the 1 mm cap and the IC-only scope are the user's decision of 2026-11-26";

/// Where a pair net's copper is the package escape: each pad of the net
/// (outline, layer, through-hole) with its footprint's pin pitch.
#[derive(Debug, Clone)]
struct EscapeZone {
    outline: Vec<(f64, f64)>,
    layer: &'static str,
    smd: bool,
    pitch: f64,
}

/// The escape allowance's ceiling (user decision 2026-11-26).
const ESCAPE_CAP_MM: f64 = 1.0;

/// A connector by its reference designator (J, P, CN, then a digit).
fn is_connector(reference: &str) -> bool {
    let letters: String = reference.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    matches!(letters.as_str(), "J" | "P" | "CN") && reference[letters.len()..].starts_with(|c: char| c.is_ascii_digit())
}

fn escape_zones(pads: &[CopperPad], net: &str) -> Vec<EscapeZone> {
    pads.iter()
        .filter(|p| p.net.as_deref() == Some(net))
        // IC pins only (user decision 2026-11-26): a part with at least three
        // pads, not a connector; 2-pad parts and connectors get no allowance.
        .filter(|p| !is_connector(&p.reference) && pads.iter().filter(|o| o.reference == p.reference).map(|o| &o.number).collect::<BTreeSet<_>>().len() >= 3)
        .filter_map(|p| {
            let pitch = pads
                .iter()
                .filter(|o| o.reference == p.reference && o.number != p.number)
                .map(|o| (o.center.0 - p.center.0).hypot(o.center.1 - p.center.1))
                .filter(|d| *d > 1e-6)
                .fold(f64::INFINITY, f64::min);
            pitch.is_finite().then(|| EscapeZone { outline: p.outline.clone(), layer: p.layer, smd: p.smd, pitch: pitch.min(ESCAPE_CAP_MM) })
        })
        .collect()
}

fn point_outline_distance(p: (f64, f64), outline: &[(f64, f64)]) -> f64 {
    if outline.len() >= 3 && point_in_polygon(p, outline) {
        return 0.0;
    }
    let n = outline.len();
    (0..n)
        .map(|i| {
            let (a, b) = (outline[i], outline[(i + 1) % n]);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let l2 = dx * dx + dy * dy;
            let t = if l2 > 0.0 { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
            (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
        })
        .fold(f64::INFINITY, f64::min)
}

/// Uncoupled pair length (escape excluded) that still passes: 0.25 in.
/// TI SPRAAR7J §3.3 (docdb ti-spraar7j): pairs are routed together,
/// symmetric and parallel; deviations occur naturally at package escape and
/// connector pins, "must be as short as possible", and break-out must lie
/// within 0.25 in of the package. Beyond that the coupled-line model covers
/// too little of the pair to call its impedance met (review B-F6).
const UNCOUPLED_ALLOWANCE_MM: f64 = 6.35;
const UNCOUPLED_BASIS: &str = "TI SPRAAR7J §3.3 (docdb ti-spraar7j): pairs run together, symmetric and parallel; deviations at package escape and connector pins must be as short as possible, break-out within 0.25 in (6.35 mm)";
const NO_PLANE_BASIS: &str = "TI SPRAAR7J §2.4 (docdb ti-spraar7j): high-speed signals are routed over a solid reference plane, not across a plane split or a void";

impl ImpedanceProfile {
    /// Fail when more than 10 % of the modelled length is out of tolerance,
    /// length over no plane counted as out of tolerance. Then unverified
    /// when less than half the judged length could be modelled (the rule
    /// before review B-F6, kept so no check got looser), when any length has
    /// no model, or when uncoupled length passes the allowance.
    fn status(&self) -> &'static str {
        let out = self.out_of_tolerance_mm + self.no_plane_mm;
        let modelled = self.in_tolerance_mm + out;
        if modelled <= 0.0 {
            "unverified"
        } else if out > 0.1 * modelled {
            "fail"
        } else if modelled < 0.5 * self.judged_mm || self.no_model_mm > 0.0 || self.uncoupled_mm > UNCOUPLED_ALLOWANCE_MM {
            "unverified"
        } else {
            "pass"
        }
    }
}

/// Reference copper per copper layer: the fills of plane nets, the outlines
/// of plane-net zones that have no fill in the file, and the largest pad
/// clearance of those zones (the void they leave around another net's via
/// or hole). Review B-F5: the plane is the filled copper of a plane net,
/// not any net's zone outline.
#[derive(Default)]
struct PlaneCopper {
    layers: BTreeMap<String, PlaneLayerCopper>,
}

#[derive(Default)]
struct PlaneLayerCopper {
    fills: Vec<Vec<Pt>>,
    unfilled: Vec<Vec<Pt>>,
    clearance: f64,
}

/// KiCad's default zone clearance (Board Setup, zone properties): used when
/// a plane zone names none.
const DEFAULT_ZONE_CLEARANCE_MM: f64 = 0.5;

impl PlaneCopper {
    /// Plane nets, in the order `plane_layers` takes them: the intent's
    /// `plane` nets; else the nets the Tier 2 plane rule finds
    /// (`plane_status`); else every net with a zone.
    fn read(tree: &SexpNode, intent: &DesignIntent, zones: &BTreeMap<String, ZoneLayers>) -> Self {
        let mut nets: BTreeSet<String> = intent.nets.iter().filter(|(_, n)| n.role == "plane").map(|(k, _)| k.clone()).collect();
        if nets.is_empty() {
            nets.extend(crate::tools::plane_status::PlaneNets::read(tree, intent).nets.into_keys());
        }
        if nets.is_empty() {
            nets = zones.keys().cloned().collect();
        }
        let mut out = PlaneCopper::default();
        for net in &nets {
            let Some(z) = zones.get(net) else { continue };
            for (layer, fills) in &z.fills {
                out.layers.entry(layer.clone()).or_default().fills.extend(fills.iter().cloned());
            }
            for (layer, outlines) in &z.outlines {
                if !z.fills.contains_key(layer) {
                    out.layers.entry(layer.clone()).or_default().unfilled.extend(outlines.iter().cloned());
                }
            }
        }
        let table = konnect_sexp::board::net_table(tree);
        for zone in tree.find_all("zone") {
            if !table.item_net(zone).is_some_and(|n| nets.contains(&n)) {
                continue;
            }
            let clearance = zone.find("connect_pads").and_then(|c| c.find_f64("clearance")).unwrap_or(DEFAULT_ZONE_CLEARANCE_MM);
            let mut layers: Vec<String> = Vec::new();
            for tag in ["layers", "layer"] {
                if let Some(node) = zone.find(tag) {
                    layers.extend(node.children().unwrap_or_default().iter().skip(1).filter_map(SexpNode::as_str).map(str::to_string));
                }
            }
            for l in layers {
                if let Some(entry) = out.layers.get_mut(&l) {
                    entry.clearance = entry.clearance.max(clearance);
                }
            }
        }
        for entry in out.layers.values_mut() {
            if entry.clearance <= 0.0 {
                entry.clearance = DEFAULT_ZONE_CLEARANCE_MM;
            }
        }
        out
    }
}

/// Where a net's own vias and through-hole pads cut the plane: each via
/// (centre, radius) and each through-hole pad outline.
struct Transitions {
    vias: Vec<((f64, f64), f64)>,
    pads: Vec<Vec<(f64, f64)>>,
}

impl Transitions {
    fn of(net: &str, pads: &[CopperPad], vias: &[konnect_sexp::board::Via]) -> Self {
        Transitions {
            vias: vias.iter().filter(|v| v.net.as_deref() == Some(net)).map(|v| ((v.x, v.y), v.size / 2.0)).collect(),
            pads: pads.iter().filter(|p| !p.smd && p.net.as_deref() == Some(net)).map(|p| p.outline.clone()).collect(),
        }
    }

    /// Whether `p` lies within the plane's clearance (plus 0.1 mm) of the
    /// net's own via or through-hole pad copper.
    fn near(&self, p: (f64, f64), clearance: f64) -> bool {
        let reach = clearance + 0.1;
        self.vias.iter().any(|(c, r)| (p.0 - c.0).hypot(p.1 - c.1) <= r + reach)
            || self.pads.iter().any(|o| point_in_polygon(p, o) || point_outline_distance(p, o) <= reach)
    }
}

/// How the points along a segment stand against its reference planes.
#[derive(Clone, Copy, PartialEq)]
enum Under {
    Plane,
    Unfilled,
    Transition,
    NoPlane,
}

/// How the partner net runs beside `(a, b)` on the same layer: the
/// edge-to-edge gap (length-weighted) and the length of `(a, b)` that has a
/// partner alongside. Partner segments must be parallel within 5°, overlap in
/// projection, and lie within `max_gap` — beyond about three dielectric
/// heights the lines barely couple and the coupled-line fit no longer holds.
/// Overlaps from several partner segments (either side of a length-matching
/// bump) add up; overlapping intervals count once.
fn coupled_gap(a: (f64, f64), b: (f64, f64), w: f64, layer: &str, partner: &NetCopper, max_gap: f64) -> Option<(f64, f64)> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx.hypot(dy);
    if len < 1e-6 {
        return None;
    }
    let (ux, uy) = (dx / len, dy / len);
    let mut spans: Vec<(f64, f64, f64)> = Vec::new(); // (from, to, gap) along (a, b)
    for (p, q, pw, pl) in &partner.segments {
        if pl != layer {
            continue;
        }
        let (ex, ey) = (q.0 - p.0, q.1 - p.1);
        let plen = ex.hypot(ey);
        if plen < 1e-6 || (ux * ey - uy * ex).abs() / plen > (5.0_f64).to_radians().sin() {
            continue;
        }
        let along = |pt: (f64, f64)| (pt.0 - a.0) * ux + (pt.1 - a.1) * uy;
        let (s0, s1) = { let (x, y) = (along(*p), along(*q)); (x.min(y).max(0.0), x.max(y).min(len)) };
        if s1 - s0 <= 1e-6 {
            continue;
        }
        let mid = ((p.0 + q.0) / 2.0, (p.1 + q.1) / 2.0);
        let distance = ((mid.0 - a.0) * uy - (mid.1 - a.1) * ux).abs();
        let gap = distance - (w + pw) / 2.0;
        if gap > 0.0 && gap <= max_gap {
            spans.push((s0, s1, gap));
        }
    }
    if spans.is_empty() {
        return None;
    }
    // Union of the intervals, keeping the nearest partner where they overlap.
    spans.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut covered = 0.0;
    let mut weighted = 0.0;
    let mut reach = 0.0_f64;
    for (s0, s1, gap) in &spans {
        let start = s0.max(reach);
        if *s1 > start {
            covered += s1 - start;
            weighted += (s1 - start) * gap;
            reach = *s1;
        }
    }
    (covered > 1e-6).then(|| (weighted / covered, covered))
}

/// The dielectric height that scales coupling: to the plane for a
/// microstrip, to the nearer plane for a stripline.
fn model_height(model: &crate::tools::layer_stack::LineModel) -> f64 {
    match *model {
        crate::tools::layer_stack::LineModel::Microstrip { h_mm, .. } => h_mm,
        crate::tools::layer_stack::LineModel::Stripline { h1_mm, h2_mm, .. } => h1_mm.min(h2_mm),
    }
}

#[allow(clippy::too_many_arguments)]
fn impedance_profile(
    layers: &LayerStack,
    planes: &BTreeSet<String>,
    plane_copper: &PlaneCopper,
    transitions: &Transitions,
    copper: &NetCopper,
    partner: Option<&NetCopper>,
    target: f64,
    tol: f64,
    escape: &[EscapeZone],
) -> ImpedanceProfile {
    let mut p = ImpedanceProfile::default();
    let note = |p: &mut ImpedanceProfile, reason: String| {
        if !p.reasons.contains(&reason) && p.reasons.len() < 6 {
            p.reasons.push(reason);
        }
    };
    // The reference copper under `point` on `layer` (review B-F5: sampled
    // along the segment against the plane nets' fills, not at its midpoint
    // against any zone outline).
    let under = |layer: &str, point: (f64, f64)| -> Under {
        let Some(c) = plane_copper.layers.get(layer) else {
            return if transitions.near(point, DEFAULT_ZONE_CLEARANCE_MM) { Under::Transition } else { Under::NoPlane };
        };
        if c.fills.iter().any(|f| point_in_polygon(point, f)) {
            Under::Plane
        } else if transitions.near(point, c.clearance) {
            Under::Transition
        } else if c.unfilled.iter().any(|o| point_in_polygon(point, o)) {
            Under::Unfilled
        } else {
            Under::NoPlane
        }
    };
    for (a, b, w, layer) in &copper.segments {
        let len = (b.0 - a.0).hypot(b.1 - a.1);
        p.total_mm += len;
        let model = match layers.model(layer, planes) {
            Ok(m) => m,
            Err(reason) => {
                p.no_model_mm += len;
                note(&mut p, reason);
                continue;
            }
        };
        let idx = layers.index(layer).unwrap_or(0);
        let refs: Vec<&str> = [idx.checked_sub(1), Some(idx + 1)]
            .into_iter()
            .flatten()
            .filter_map(|j| layers.copper.get(j))
            .map(|c| c.0.as_str())
            .filter(|l| planes.contains(*l))
            .collect();
        // Samples every 0.1 mm (at most 20,000 per segment): escape first,
        // then the worst reference layer at the point.
        let n = ((len / 0.1).ceil() as usize).clamp(1, 20_000);
        let escape_zones: Vec<&EscapeZone> = if partner.is_some() { escape.iter().filter(|z| !z.smd || z.layer == layer.as_str()).collect() } else { Vec::new() };
        let (mut esc, mut plane, mut unfilled, mut transition, mut none) = (0usize, 0usize, 0usize, 0usize, 0usize);
        let mut first_void: Option<((f64, f64), &str)> = None;
        let mut first_unfilled: Option<&str> = None;
        for k in 0..n {
            let t = (k as f64 + 0.5) / n as f64;
            let pt = (a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1));
            if escape_zones.iter().any(|z| point_outline_distance(pt, &z.outline) <= z.pitch + 1e-9) {
                esc += 1;
                continue;
            }
            let states: Vec<(Under, &str)> = refs.iter().map(|l| (under(l, pt), *l)).collect();
            if let Some((_, l)) = states.iter().find(|(u, _)| *u == Under::NoPlane) {
                none += 1;
                first_void.get_or_insert((pt, l));
            } else if let Some((_, l)) = states.iter().find(|(u, _)| *u == Under::Unfilled) {
                unfilled += 1;
                first_unfilled.get_or_insert(l);
            } else if states.iter().any(|(u, _)| *u == Under::Transition) {
                transition += 1;
            } else {
                plane += 1;
            }
        }
        let part = |count: usize| count as f64 / n as f64 * len;
        if let Some((pt, l)) = first_void {
            note(&mut p, format!("no filled plane-net copper on {l} under the segment at ({:.2}, {:.2}) ({} mm of it)", pt.0, pt.1, r3(part(none))));
        }
        if let Some(l) = first_unfilled {
            note(&mut p, format!("the plane zone on {l} has no fill in the file under the segment: refill zones, save, and check again"));
        }
        p.no_plane_mm += part(none);
        p.no_model_mm += part(unfilled);
        p.transition_mm += part(transition);
        let escaped_len = part(esc);
        let plane_len = part(plane);
        // Coupling over the segment as a whole, spread evenly over the part
        // that has its plane.
        let (gap, coupled_fraction) = match partner {
            Some(other) => match coupled_gap(*a, *b, *w, layer, other, 3.0 * model_height(&model)) {
                Some((g, overlap)) => {
                    p.gap_min_mm = Some(p.gap_min_mm.map_or(g, |m: f64| m.min(g)));
                    p.gap_max_mm = Some(p.gap_max_mm.map_or(g, |m: f64| m.max(g)));
                    (Some(g), (overlap / len).min(1.0))
                }
                None => (None, 0.0),
            },
            None => (None, 1.0),
        };
        if partner.is_some() {
            p.uncoupled_mm += plane_len * (1.0 - coupled_fraction);
        }
        if partner.is_some() && gap.is_none() {
            // A segment with no partner beside it is uncoupled along its
            // whole length, near the pins too: the escape allowance applies
            // to coupled copper only, as before review B-F6.
            p.uncoupled_mm += escaped_len;
            continue;
        }
        let z = model.impedance(*w, gap);
        // A pair's escape at the pins: reported, not judged (board run #17).
        if escaped_len > 0.0 {
            p.escape_mm = Some(p.escape_mm.unwrap_or(0.0) + escaped_len);
            let (lo, hi) = p.escape_z_ohm.unwrap_or((z.z_ohm, z.z_ohm));
            p.escape_z_ohm = Some((lo.min(z.z_ohm), hi.max(z.z_ohm)));
            p.escape_basis = Some(ESCAPE_BASIS);
        }
        let modelled_len = plane_len * coupled_fraction;
        if modelled_len <= 1e-9 {
            continue;
        }
        if !z.in_range {
            p.outside_fit_mm += modelled_len;
        }
        p.z_min_ohm = Some(p.z_min_ohm.map_or(z.z_ohm, |m: f64| m.min(z.z_ohm)));
        p.z_max_ohm = Some(p.z_max_ohm.map_or(z.z_ohm, |m: f64| m.max(z.z_ohm)));
        if (z.z_ohm - target).abs() <= target * tol {
            p.in_tolerance_mm += modelled_len;
        } else {
            p.out_of_tolerance_mm += modelled_len;
        }
    }
    p.unmodelled_mm = p.no_model_mm + p.no_plane_mm;
    p.judged_mm = (p.total_mm - p.escape_mm.unwrap_or(0.0) - p.transition_mm).max(0.0);
    if p.judged_mm > 0.0 {
        p.uncoupled_fraction = p.uncoupled_mm / p.judged_mm;
        p.no_plane_fraction = p.no_plane_mm / p.judged_mm;
    }
    if p.uncoupled_mm > UNCOUPLED_ALLOWANCE_MM {
        let reason = format!("{} mm of the pair runs without its partner beside it (escape excluded), more than the {UNCOUPLED_ALLOWANCE_MM} mm allowance ({UNCOUPLED_BASIS})", r3(p.uncoupled_mm));
        note(&mut p, reason);
    }
    if p.no_plane_mm > 0.0 {
        note(&mut p, format!("length over no plane counts as out of tolerance ({NO_PLANE_BASIS})"));
    }
    for v in [
        &mut p.total_mm,
        &mut p.in_tolerance_mm,
        &mut p.out_of_tolerance_mm,
        &mut p.unmodelled_mm,
        &mut p.no_model_mm,
        &mut p.no_plane_mm,
        &mut p.transition_mm,
        &mut p.uncoupled_mm,
        &mut p.judged_mm,
        &mut p.outside_fit_mm,
    ] {
        *v = r3(*v);
    }
    p.uncoupled_fraction = r3(p.uncoupled_fraction);
    p.no_plane_fraction = r3(p.no_plane_fraction);
    p.escape_mm = p.escape_mm.map(r3);
    p.escape_z_ohm = p.escape_z_ohm.map(|(a, b)| ((a * 100.0).round() / 100.0, (b * 100.0).round() / 100.0));
    p
}

/// Every check's kind, subject and status (tidy_routes compares them before
/// and after an edit, Pass 31 #18).
pub(crate) fn check_statuses(tree: &SexpNode, intent: &DesignIntent) -> Vec<(String, String, String)> {
    check_board(tree, intent).into_iter().map(|c| (c.kind.to_string(), c.subject, c.status.to_string())).collect()
}

/// [`check_board`] as JSON rows (tests outside this module).
#[cfg(test)]
pub(crate) fn check_board_json(tree: &SexpNode, intent: &DesignIntent) -> Vec<Value> {
    check_board(tree, intent).iter().map(|c| serde_json::to_value(c).unwrap_or(Value::Null)).collect()
}

fn check_board(tree: &SexpNode, intent: &DesignIntent) -> Vec<Check> {
    let mut checks = Vec::new();
    let pads = copper_pads(tree);
    let copper = board_copper(tree);
    let reqs = requirements_on(intent, Some(tree));
    let (layers, planes, stack_note) = stack_and_planes(intent, Some(tree));
    let zones = konnect_sexp::board::zones(tree).items;
    let vias = konnect_sexp::board::vias(tree).items;
    let empty = NetCopper { segments: vec![], has_zone: false };

    let mut tie_graphs: HashMap<String, NetGraph> = HashMap::new();
    let copper_names: Vec<String> = layers.copper.iter().map(|c| c.0.clone()).collect();
    let fills = zone_copper(tree, &copper_names);
    let plane_copper = PlaneCopper::read(tree, intent, &fills);
    for tie in &intent.ties {
        let limits = tie_limits(tie, &layers, &planes);
        let subject = format!("{} → {}{}", tie.part, tie.to, tie.pin.as_deref().map(|p| format!(".{p}")).unwrap_or_default());
        let part: Vec<&CopperPad> = pads.iter().filter(|p| p.reference == tie.part).collect();
        let target: Vec<&CopperPad> = pads
            .iter()
            .filter(|p| p.reference == tie.to && tie.pin.as_deref().is_none_or(|pin| p.number == pin))
            .collect();
        if part.is_empty() || target.is_empty() {
            checks.push(Check { kind: "tie", subject, status: "unverified", measured: Value::Null, required: json!({"max_mm": limits.max_mm.map(r3)}), detail: "part or pin not on the board".to_string() });
            continue;
        }
        // Measure from the part's pads on the pin's net (the pad that does
        // the job), falling back to any pad when the pin has no net.
        let nets: BTreeSet<&str> = target.iter().filter_map(|p| p.net.as_deref()).collect();
        let sharing: Vec<&&CopperPad> = part.iter().filter(|p| p.net.as_deref().is_some_and(|n| nets.contains(n))).collect();
        let (from, note) = if sharing.is_empty() {
            (part.iter().collect::<Vec<_>>(), "part shares no net with the pin; measured from its nearest pad")
        } else {
            (sharing, "measured from the part's pad on the pin's net, pad edge to pad edge")
        };
        let d = from
            .iter()
            .flat_map(|a| target.iter().map(move |b| polygon_distance(&a.outline, &b.outline)))
            .fold(f64::INFINITY, f64::min);
        let same_side = from.iter().any(|a| target.iter().any(|b| a.layer == b.layer));
        checks.push(Check {
            kind: "tie",
            subject: subject.clone(),
            // No limit is never a pass.
            status: match limits.max_mm {
                Some(max) if d <= max => "pass",
                Some(_) => "fail",
                None => "unverified",
            },
            measured: json!({"distance_mm": r3(d), "same_side": same_side}),
            required: json!({"max_mm": limits.max_mm.map(r3), "sources": limits.sources}),
            detail: tie.why.clone().map_or(note.to_string(), |w| format!("{w}; {note}")),
        });
        if limits.max_path_mm.is_some() || limits.max_vias.is_some() || limits.budget.is_some() {
            checks.push(tie_path_check(tie, &limits, &subject, &part, &target, &pads, intent, &copper, &vias, &zones, &fills, &layers, &planes, &mut tie_graphs));
        }
    }

    checks.extend(plane_connection_checks(tree, intent, &pads, &copper, &vias, &layers, &planes));

    // An intent net the board does not have is a typo or a missing sheet
    // prefix: KiCad names local nets `/NAME`. Its rules would never match.
    let board_nets: BTreeSet<String> = konnect_sexp::net::collect_net_keys(tree).into_iter().collect();
    for net in intent.nets.keys() {
        if !board_nets.is_empty() && !board_nets.contains(net) {
            let hint = [format!("/{net}"), net.trim_start_matches('/').to_string()]
                .into_iter()
                .find(|candidate| candidate != net && board_nets.contains(candidate));
            checks.push(Check {
                kind: "net_on_board",
                subject: net.clone(),
                status: "fail",
                measured: Value::Null,
                required: json!({"exists": true}),
                detail: match hint {
                    Some(h) => format!("no net '{net}' on the board; did you mean '{h}'? (KiCad names local nets with the sheet path)"),
                    None => format!("no net '{net}' on the board; its rules and checks match nothing"),
                },
            });
        }
    }
    for r in &reqs {
        let n = &r.effective;
        let net_copper = copper.get(&r.net).unwrap_or(&empty);
        let routed = !net_copper.segments.is_empty();
        if n.role == "plane" {
            // The pour as the board file holds it filled: pieces per layer.
            let pieces = pour_pieces(tree, &r.net);
            // The inner layers are the plane; a net with no inner pour (a
            // two-layer board) has its outer pour judged instead.
            let inner = |l: &str| layers.index(l).is_some() && !layers.is_outer(l);
            let has_inner = pieces.keys().any(|l| inner(l));
            let judged: Vec<&String> = pieces.keys().filter(|l| layers.index(l).is_some() && (inner(l) || !has_inner)).collect();
            let which = if has_inner { "an inner layer" } else { "its outer layer (the net has no inner pour)" };
            let cut: Vec<String> = pieces.iter().filter(|(l, n)| **n > 1 && judged.contains(l)).map(|(l, n)| format!("{l}: {n} pieces")).collect();
            let narrowest = net_copper.segments.iter().map(|s| s.2).fold(f64::INFINITY, f64::min);
            let track_mm = length(&net_copper.segments);
            let (status, detail) = if !net_copper.has_zone {
                ("fail", "a plane net needs a zone".to_string())
            } else if pieces.is_empty() {
                ("unverified", "the zone is not filled in this board file, so it joins nothing yet: refill the zones, save, and check again".to_string())
            } else if !cut.is_empty() {
                (
                    "unverified",
                    format!(
                        "the pour is cut into pieces on {which} ({}); the pieces are joined only through vias to another layer or by the net's tracks{}; whether they are joined at all is DRC's unconnected-items check, and the current those links carry is not computed",
                        cut.join(", "),
                        if routed { format!(" ({} mm of track, narrowest {} mm)", r3(track_mm), r3(narrowest)) } else { String::new() }
                    ),
                )
            } else {
                ("pass", if has_inner { "a zone of the net, filled in one piece on every inner layer it is on".to_string() } else { "a zone of the net, filled in one piece on every layer it is on (no inner pour, so the outer pour is the plane)".to_string() })
            };
            checks.push(Check {
                kind: "plane",
                subject: r.net.clone(),
                status,
                measured: json!({
                    "has_zone": net_copper.has_zone,
                    "filled_pieces": pieces,
                    "judged_layers": judged,
                    "track_length_mm": r3(track_mm),
                    "narrowest_track_mm": routed.then(|| r3(narrowest)),
                }),
                required: json!({"has_zone": true, "inner_layer_pieces": 1}),
                detail,
            });
            // A plane net's tracks still carry its current where they are the
            // only link: with `current_a` the width check below applies to them.
        }
        if let (Some(outer_min), true) = (r.current_width_mm, r.impedance_widths.is_empty()) {
            if routed {
                // Each segment against its own layer's minimum, rounded as the
                // DRC rule is, so this check and KiCad's DRC agree.
                let inner_min = r.inner_current_width_mm.unwrap_or(outer_min);
                let rounded = |w: f64| (w * 10_000.0).round() / 10_000.0;
                let (mut under, mut total, mut narrowest) = (0.0, 0.0, f64::INFINITY);
                for (a, b, w, layer) in &net_copper.segments {
                    let len = (b.0 - a.0).hypot(b.1 - a.1);
                    let need = rounded(if layers.is_outer(layer) { outer_min } else { inner_min });
                    total += len;
                    narrowest = narrowest.min(*w);
                    if *w + 1e-6 < need {
                        under += len;
                    }
                }
                checks.push(Check {
                    kind: "track_width",
                    subject: r.net.clone(),
                    status: if under <= 1.0 { "pass" } else { "fail" },
                    measured: json!({"undersized_length_mm": r3(under), "routed_length_mm": r3(total), "narrowest_mm": r3(narrowest)}),
                    required: json!({"outer_min_mm": r3(outer_min), "inner_min_mm": r.inner_current_width_mm.map(r3)}),
                    detail: "IPC-2152 width for the current on each segment's layer (inner layers from the inner copper weight); up to 1 mm of narrower copper (pad necks) passes here, DRC still lists it".to_string(),
                });
            } else if !net_copper.has_zone {
                checks.push(Check { kind: "track_width", subject: r.net.clone(), status: "unverified", measured: Value::Null, required: json!({"outer_min_mm": r3(outer_min)}), detail: "net not routed yet".to_string() });
            }
        }
        if let Some(max) = r.max_length_mm {
            let l = length(&net_copper.segments);
            // Review B-F4: "routed" means the copper joins every pad of the
            // net, not "has a segment". A partial route's length is a lower
            // bound: over the limit it already fails, under it proves nothing.
            let open = if routed { unjoined_pads(&r.net, net_copper, &pads, &vias, &layers) } else { Vec::new() };
            checks.push(Check {
                kind: "length",
                subject: r.net.clone(),
                status: if !routed {
                    "unverified"
                } else if l > max {
                    "fail"
                } else if !open.is_empty() {
                    "unverified"
                } else {
                    "pass"
                },
                measured: json!({"routed_length_mm": r3(l), "pads_joined": open.is_empty(), "unjoined_pads": open}),
                required: json!({"max_mm": max}),
                detail: if open.is_empty() {
                    "sum of routed segment and arc lengths (vias excluded)".to_string()
                } else {
                    format!("sum of routed segment and arc lengths (vias excluded); the routed copper does not join {} of the net's pads (tracks and vias only, zones not modelled), so the length is partial: a pass needs the whole route", open.len())
                },
            });
        }
        if let (Some(max_skew), Some(partner)) = (r.max_skew_mm, n.pair.as_ref()) {
            if r.net < *partner {
                let other = copper.get(partner).unwrap_or(&empty);
                let skew = (length(&net_copper.segments) - length(&other.segments)).abs();
                let both = routed && !other.segments.is_empty();
                // Review B-F4: both halves must join their pads, else the
                // difference compares partial lengths.
                let mut open: Vec<String> = Vec::new();
                if both {
                    open.extend(unjoined_pads(&r.net, net_copper, &pads, &vias, &layers));
                    open.extend(unjoined_pads(partner, other, &pads, &vias, &layers));
                }
                checks.push(Check {
                    kind: "skew",
                    subject: format!("{}/{}", r.net, partner),
                    status: if !both || !open.is_empty() { "unverified" } else if skew <= max_skew { "pass" } else { "fail" },
                    measured: json!({"skew_mm": r3(skew), "pads_joined": both && open.is_empty(), "unjoined_pads": open}),
                    required: json!({"max_mm": max_skew}),
                    detail: if open.is_empty() {
                        "difference of routed lengths".to_string()
                    } else {
                        format!("difference of routed lengths; {} pad(s) of the pair are not joined by its routed copper (tracks and vias only), so the lengths are partial", open.len())
                    },
                });
            }
        }
        if let Some(max_mv) = n.max_drop_mv {
            let check = if !routed && net_copper.has_zone {
                Check { kind: "voltage_drop", subject: r.net.clone(), status: "unverified", measured: Value::Null, required: json!({"max_mv": max_mv}), detail: "carried by a zone; zone resistance is not computed".to_string() }
            } else {
                match voltage_drop(&r.net, n, net_copper, &pads, &vias, &layers) {
                    Ok(d) => {
                        let zone_note = if net_copper.has_zone { "; a zone on this net may carry part of the current, so this track-only drop is an upper bound" } else { "" };
                        let status = if !d.unreachable.is_empty() {
                            "unverified"
                        } else if d.drop_mv <= max_mv {
                            "pass"
                        } else if net_copper.has_zone {
                            "unverified"
                        } else {
                            "fail"
                        };
                        Check {
                            kind: "voltage_drop",
                            subject: r.net.clone(),
                            status,
                            measured: json!({"drop_mv": r3(d.drop_mv), "worst_pad": d.worst_pad, "unreachable_pads": d.unreachable, "copper_temp_c": d.temp_c, "tracks_only": true}),
                            required: json!({"max_mv": max_mv}),
                            detail: format!(
                                "I × resistance of routed tracks and via barrels ({VIA_PLATING_MM} mm plating) from the source to the farthest reachable pad, full current on every path{}{zone_note}",
                                if d.unreachable.is_empty() { String::new() } else { format!("; {} load pad(s) are not reached by routed copper, so the net is not verified", d.unreachable.len()) }
                            ),
                        }
                    }
                    Err(reason) => Check { kind: "voltage_drop", subject: r.net.clone(), status: "unverified", measured: Value::Null, required: json!({"max_mv": max_mv}), detail: reason },
                }
            };
            checks.push(check);
        }
        if let (Some(target), true) = (n.impedance_ohm, routed) {
            let partner = n.pair.as_ref().map(|p| copper.get(p).unwrap_or(&empty));
            let escape = if partner.is_some() { escape_zones(&pads, &r.net) } else { Vec::new() };
            let transitions = Transitions::of(&r.net, &pads, &vias);
            let z = impedance_profile(&layers, &planes, &plane_copper, &transitions, net_copper, partner, target, n.impedance_tolerance_pct.unwrap_or(10.0) / 100.0, &escape);
            checks.push(Check {
                kind: "impedance",
                subject: r.net.clone(),
                status: z.status(),
                measured: serde_json::to_value(&z).unwrap_or(Value::Null),
                required: json!({"target_ohm": target, "tolerance_pct": n.impedance_tolerance_pct.unwrap_or(10.0), "pair_with": n.pair}),
                detail: format!(
                    "per segment on its own layer's model ({stack_note}); the reference planes are sampled every 0.1 mm against the filled copper of plane nets (no_plane_mm: over a split or void, counted as out of tolerance, {NO_PLANE_BASIS}; transition_mm: inside the plane's clearance around the net's own via or through-hole pad, reported, not judged); a pair is measured edge to edge against the partner's parallel overlapping segments; copper within one pin pitch of its own pads is the package escape (escape_mm, reported, not judged); fails when over 10 % of the modelled length is out of tolerance or over no plane; unverified when under half the judged length (judged_mm: total less escape and transition) can be modelled, when any length has no model or an unfilled plane zone (no_model_mm), or when uncoupled length (escape excluded) exceeds {UNCOUPLED_ALLOWANCE_MM} mm ({UNCOUPLED_BASIS})"
                ),
            });
        }
    }
    checks
}

// ─── Fab rules ──────────────────────────────────────────────────────────────

const FAB_PREFIX: &str = "fab: ";

/// JLCPCB standard-process limits as KiCad DRC rules. Values from the
/// community rule set annotated against jlcpcb.com/capabilities (document
/// database: `labtroll-jlcpcb-kicad-dru`; JLCPCB's page itself was not
/// reachable to cross-check). Outer layers use the 1–2-layer 0.127 mm
/// track/space; inner layers JLCPCB's multilayer 0.09 mm.
fn jlcpcb_rules() -> Vec<(&'static str, &'static str)> {
    vec![
        // The board-wide hole range first: the NPTH rule below must override it.
        ("hole diameter", "(constraint hole_size (min 0.2mm) (max 6.3mm))"),
        ("track width, outer", "(layer outer)\n  (condition \"A.Type == 'track'\")\n  (constraint track_width (min 0.127mm))"),
        // Review B-F2: the copper spacing limits are `physical_clearance`
        // floors, not `clearance` rules. KiCad takes one matching rule for
        // `clearance` (the last in the file) and skips the net-class
        // clearance when a custom rule matches (`drc_engine.cpp` EvalRules,
        // KiCad 10.0.8), so a `clearance` floor here switched every class's
        // clearance off (an HV class at 1.0 mm, the Default 0.2 mm between
        // outer tracks). KiCad checks `physical_clearance` on its own, beside
        // the class clearance, so both hold and the larger one bites
        // (kicad-cli: reviews/review-fixes-1-artefacts/bf2-precedence).
        // Different nets only: physical clearance applies to any two items,
        // so a net's own touching copper would otherwise be flagged.
        ("track spacing, outer", "(layer outer)\n  (condition \"A.Type == 'track' && B.Type == A.Type && A.Net != B.Net\")\n  (constraint physical_clearance (min 0.127mm))"),
        ("track width, inner", "(layer inner)\n  (condition \"A.Type == 'track'\")\n  (constraint track_width (min 0.09mm))"),
        ("track spacing, inner", "(layer inner)\n  (condition \"A.Type == 'track' && B.Type == A.Type && A.Net != B.Net\")\n  (constraint physical_clearance (min 0.09mm))"),
        ("silkscreen text", "(layer \"?.Silkscreen\")\n  (condition \"A.Type == 'Text' || A.Type == 'Text Box'\")\n  (constraint text_thickness (min 0.15mm))\n  (constraint text_height (min 1mm))"),
        ("pad to silkscreen", "(layer outer)\n  (condition \"A.Type == 'pad' && B.Layer == '?.Silkscreen'\")\n  (constraint silk_clearance (min 0.15mm))"),
        ("routed edge to track", "(condition \"A.Type == 'track'\")\n  (constraint edge_clearance (min 0.3mm))"),
        // `!A.isPlated()` never matches an NPTH pad in KiCad 10 (found by the
        // DRC oracle test); the pad type does.
        ("NPTH diameter", "(condition \"A.Pad_Type == 'NPTH, mechanical'\")\n  (constraint hole_size (min 0.5mm))"),
        ("annular ring, via and PTH", "(layer outer)\n  (condition \"A.isPlated()\")\n  (constraint annular_width (min 0.075mm))"),
        // Pass 34 (board-run N9): hole to hole by object type. JLCPCB gives
        // "Pad Hole-to-Hole Spacing 0.45mm" and "Via Hole-to-Hole Spacing
        // 0.2mm" (jlcpcb-pcb-capabilities-2026-11-28, re-fetched; same as
        // -2026-11), and no figure for a via next to a pad hole. Before, one
        // rule (`A.Type == 'pad'`, KiCad tries A and B both ways round) held
        // pad/pad and via/pad to 0.45 under the name "different nets".
        // Pad/pad: JLCPCB's pad figure, any nets (user decision 2026-11-26).
        ("pad hole to pad hole", "(layer outer)\n  (condition \"A.Type == 'pad' && B.Type == 'pad'\")\n  (constraint hole_to_hole (min 0.45mm))"),
        // Via/pad (plated or not): not stated by JLCPCB; a pad hole is
        // involved, so its pad figure, the conservative choice (default D-6,
        // awaiting the user; the alternative is the via figure, 0.2 mm).
        // fanout_to_plane reads this rule and keeps its vias clear of it.
        ("via hole to pad hole", "(layer outer)\n  (condition \"A.Type == 'via' && B.Type == 'pad'\")\n  (constraint hole_to_hole (min 0.45mm))"),
        // JLCPCB "Via Hole-to-Hole Spacing 0.2mm" (jlcpcb-pcb-capabilities-2026-11).
        ("via hole to via hole", "(layer outer)\n  (condition \"A.Type == 'via' && B.Type == 'via'\")\n  (constraint hole_to_hole (min 0.2mm))"),
        ("track to NPTH", "(condition \"A.Pad_Type == 'NPTH, mechanical' && B.Type == 'track'\")\n  (constraint hole_clearance (min 0.254mm))"),
        // Bites where the hole has no copper on the track's layer (an inner
        // layer with unused via pads removed); elsewhere copper clearance governs.
        // JLCPCB "PTH to Track 0.28mm" (0.35 recommended;
        // jlcpcb-pcb-capabilities-2026-11; user decision 2026-11-26, was 0.33).
        ("track to PTH hole", "(condition \"A.Type == 'pad' && A.isPlated() && B.Type == 'track' && A.Net != B.Net\")\n  (constraint hole_clearance (min 0.28mm))"),
        // JLCPCB "Via hole to Track 0.2mm" (jlcpcb-pcb-capabilities-2026-11).
        ("via hole to track", "(condition \"A.Type == 'via' && B.Type == 'track' && A.Net != B.Net\")\n  (constraint hole_clearance (min 0.2mm))"),
        // Floors like the track spacing above (review B-F2).
        ("track to pad", "(condition \"A.Type == 'pad' && B.Type == 'track' && A.Net != B.Net\")\n  (constraint physical_clearance (min 0.2mm))"),
        ("pad/via to pad/via", "(layer outer)\n  (condition \"A.isPlated() && B.isPlated() && A.Net != B.Net\")\n  (constraint physical_clearance (min 0.127mm))"),
    ]
}

/// PCBWay's standard-process limits, only those its own capabilities page
/// publishes ("PCB Capabilities - Standard PCB", read 2026-12-21). The page
/// gives one track and one spacing figure for every layer, one drill range and
/// one annular ring. Its Advanced table has more figures, for another process;
/// they are not used here. What the page leaves out is in [`fab_not_covered`].
fn pcbway_rules() -> Vec<(&'static str, &'static str)> {
    vec![
        // "Drill Sizes (CNC) 0.15-6.0mm"; under 0.2 mm costs extra.
        ("hole diameter", "(constraint hole_size (min 0.15mm) (max 6mm))"),
        // "Min Trace 0.1mm/4mil", "Min Spacing 4mil(0.1mm)". Spacing is a
        // physical_clearance floor for the reason given at JLCPCB's.
        ("track width", "(condition \"A.Type == 'track'\")\n  (constraint track_width (min 0.1mm))"),
        ("track spacing", "(condition \"A.Type == 'track' && B.Type == A.Type && A.Net != B.Net\")\n  (constraint physical_clearance (min 0.1mm))"),
        // "Min Width of Annular Ring 0.15mm(6mil)".
        ("annular ring, via and PTH", "(layer outer)\n  (condition \"A.isPlated()\")\n  (constraint annular_width (min 0.15mm))"),
        // "Minimum Character Width (Legend) 0.15mm", "... Height (Legend) 0.8mm".
        ("silkscreen text", "(layer \"?.Silkscreen\")\n  (condition \"A.Type == 'Text' || A.Type == 'Text Box'\")\n  (constraint text_thickness (min 0.15mm))\n  (constraint text_height (min 0.8mm))"),
    ]
}

/// Where a fab's figures come from.
fn fab_source(fab: &str) -> &'static str {
    match fab {
        "pcbway" => "https://www.pcbway.com/capabilities.html, table 'PCB Capabilities - Standard PCB', read 2026-12-21; holes under 0.2 mm cost extra",
        _ => "jlcpcb-pcb-capabilities-2026-11 (via hole to track 0.2 mm, via hole to via hole 0.2 mm, PTH to track 0.28 mm, pad hole-to-hole 0.45 mm) and labtroll-jlcpcb-kicad-dru (community rules annotated against jlcpcb.com/capabilities; the other values); standard process, 1 oz outer",
    }
}

/// Limits other fabs publish and this one's standard table does not: DRC does
/// not check them against the fab, so a clean run says nothing about them.
fn fab_not_covered(fab: &str) -> &'static [&'static str] {
    match fab {
        "pcbway" => &["copper to routed or V-cut board edge", "hole to hole", "hole to track", "NPTH diameter and clearance", "pad to pad and pad to track", "pad to silkscreen", "track and spacing by copper weight", "solder mask bridge"],
        _ => &[],
    }
}

/// Review H-M3: the fab rules that are not floors of what the fab can make.
/// JLCPCB clips silkscreen from pads and mask openings in its own CAM and
/// prints text below its minimum size illegibly, not refusing the board, so
/// these keep KiCad's severity (`silk_overlap` and friends are warnings by
/// default) and the caller decides on them, listed by rule. Every other fab
/// rule (copper width and spacing, holes, annular ring, edge) is a floor and
/// is written `(severity error)` (KiCad 10.0.8: a rule's severity clause
/// sets the violation's severity, checked with kicad-cli in
/// `reviews/review-fixes-3-artefacts/h-m3-severity/`).
const FAB_NOT_FLOORS: [&str; 2] = ["silkscreen text", "pad to silkscreen"];

/// The fab's rules in the order they must be written, general first.
fn fab_rules(fab: &str) -> Option<Vec<(String, String)>> {
    let table = match fab {
        "jlcpcb" => jlcpcb_rules(),
        "pcbway" => pcbway_rules(),
        _ => return None,
    };
    Some(
        table
            .into_iter()
            .map(|(name, body)| {
                let full = format!("{FAB_PREFIX}{fab} {name}");
                let severity = if FAB_NOT_FLOORS.contains(&name) { "" } else { "(severity error)\n  " };
                (full.clone(), format!("(rule \"{full}\"\n  {severity}{body})"))
            })
            .collect(),
    )
}

/// Whether `rule` (a custom rule name KiCad gives in a violation's
/// description) is a fab floor this tool writes (review H-M3). A package
/// gate counts its violations as errors whatever their severity, so a
/// `.kicad_dru` written before the rules carried `(severity error)` is held
/// to the same floor.
pub(crate) fn is_fab_floor_rule(rule: &str) -> bool {
    let Some(rest) = rule.strip_prefix(FAB_PREFIX) else { return false };
    ["jlcpcb", "pcbway"].iter().any(|fab| {
        rest.strip_prefix(fab).and_then(|r| r.strip_prefix(' ')).is_some_and(|name| {
            !FAB_NOT_FLOORS.contains(&name) && fab_rules(fab).is_some_and(|rules| rules.iter().any(|(full, _)| full == rule))
        })
    })
}

async fn handle_apply_fab_rules(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let stem = match project_arg(args) {
        Ok(s) => s,
        Err(e) => return Ok(e),
    };
    let fab = args["fab"].as_str().unwrap_or("jlcpcb");
    let Some(rules) = fab_rules(fab) else {
        return Ok(invalid("fab", "supported: jlcpcb, pcbway"));
    };
    let custom = match parse_custom_rules(&args["custom_rules"]) {
        Ok(custom) => custom,
        Err(refusal) => return Ok(refusal),
    };
    let minimums = match parse_rule_list(&args["board_minimums"], "board_minimums", BOARD_MIN_PREFIX) {
        Ok(m) => m,
        Err(refusal) => return Ok(refusal),
    };
    let replace_custom = args["replace_custom"].as_bool().unwrap_or(false);
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let dru_path = stem.with_extension("kicad_dru");
    let existing = std::fs::read_to_string(&dru_path).ok();
    let with_custom = merge_custom_rules(&merge_fab_rules(existing.as_deref(), &rules), &custom, replace_custom);
    let merged = merge_prefixed(&with_custom, &minimums, false, BOARD_MIN_PREFIX);
    let broad = broad_custom_rules(&merged, &custom);
    let accepted_check = kicad_accepts_rules(&ctx.config.kicad_cli, &merged).await;
    let accepted = accepted_check.as_ref().ok().copied();
    let in_file = managed_rule_names(&merged, CUSTOM_PREFIX);
    let removed: Vec<String> = existing.as_deref().map(|e| managed_rule_names(e, CUSTOM_PREFIX)).unwrap_or_default().into_iter().filter(|n| !in_file.contains(n)).collect();
    let mut plan = json!({
        "fab": fab,
        "dry_run": dry_run,
        "rules": rules.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        "custom_rules": in_file,
        "custom_rules_removed": removed,
        "board_minimums": managed_rule_names(&merged, BOARD_MIN_PREFIX),
        "broad_custom_rules": broad,
        "kicad_accepts_rules": accepted,
        "source": fab_source(fab),
        "not_covered": fab_not_covered(fab),
        "path": dru_path,
        "kicad_open": "allowed: KiCad writes the .kicad_dru only on Save As to a new project (docdb kicad-10-0-8-files) or when a person saves rules in Board Setup > Custom Rules, so do not edit rules there at the same time; every Konnect DRC gate reads the file at each run, KiCad's own editor at its next board load (restore_checkpoint, or reopening)",
        "dru_text": if dry_run { Value::String(merged.clone()) } else { Value::Null },
    });
    if accepted == Some(false) {
        let message = "KiCad does not accept the resulting .kicad_dru (a sentinel rule after it did not fire, so kicad-cli dropped the whole file): check the custom rule bodies (constraint names, condition syntax). Nothing was written.";
        if dry_run {
            plan["warning"] = json!(message);
            return Ok(CallToolResult::json(&plan));
        }
        return Ok(invalid("custom_rules", message));
    }
    let mut warnings: Vec<String> = Vec::new();
    if !fab_not_covered(fab).is_empty() {
        warnings.push(format!("{fab} publishes no standard limit for the items in not_covered, so DRC does not check them for this fab: ask the fab, and add each answer as a cited custom rule."));
    }
    // Agreed 2026-11-28 row 1 (note): say where the project's Board Setup
    // hole minimums govern instead of the fab rules. KiCad applies a Board
    // Setup minimum only to pairs no custom rule matches; a matching rule
    // wins, looser or stricter (kicad-cli, reviews/pass34-artefacts/fix/l5-kicad-precedence.txt).
    let project = std::fs::read_to_string(stem.with_extension("kicad_pro")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let board_min = |key: &str| project.as_ref().and_then(|p| p["board"]["design_settings"]["rules"][key].as_f64());
    let mut setup = Vec::new();
    for (key, constraint, pairs) in [
        ("min_hole_to_hole", "hole_to_hole", vec![("pad", "pad"), ("via", "pad"), ("via", "via")]),
        ("min_hole_clearance", "hole_clearance", vec![("pad", "track"), ("via", "track"), ("pad", "pad"), ("via", "via"), ("pad", "via")]),
    ] {
        let Some(v) = board_min(key) else { continue };
        let rules_here = crate::tools::fanout::constraint_rules(&merged, constraint);
        let mut rows = Vec::new();
        for (a, b) in pairs {
            // KiCad's grammar (final check N3: `||` binds tighter than `&&`),
            // either item as A; the last matching rule governs.
            let reading = |c: &Option<String>| {
                let c = c.as_deref().unwrap_or("");
                [crate::tools::fanout::condition_decided(c, a, b), crate::tools::fanout::condition_decided(c, b, a)]
            };
            let gi = rules_here.iter().rposition(|(_, c, _)| reading(c).contains(&Some(true)));
            // Final check N3: a later rule whose condition Konnect cannot
            // decide for this pair (nets, layers, or unread) may govern some
            // pairs; it is named, not guessed away.
            let undecided: Vec<&String> = rules_here[gi.map_or(0, |i| i + 1)..].iter().filter(|(_, c, _)| { let r = reading(c); !r.contains(&Some(true)) && r.contains(&None) }).map(|(n, _, _)| n).collect();
            let mut row = match gi.map(|i| &rules_here[i]) {
                Some((name, _, min)) => json!({"pair": format!("{a}/{b}"), "governed_by": name, "min_mm": min, "board_setup_mm": v, "note": if *min < v - 1e-9 { format!("the rule's {min} mm is enforced, not the Board Setup {v} mm") } else { String::new() }}),
                None => json!({"pair": format!("{a}/{b}"), "governed_by": format!("Board Setup {key}"), "min_mm": v, "note": "no fab rule matches every such pair, so the project's own minimum governs (other-net and same-net alike, where no conditional rule applies)"}),
            };
            if !undecided.is_empty() {
                row["undecided_rules"] = json!(undecided);
                row["undecided_note"] = json!(format!("later in the file, with a condition that depends on more than the item types or that Konnect cannot read: where it matches, it governs instead ({})", undecided.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ")));
            }
            rows.push(row);
        }
        setup.push(json!({"setting": key, "board_setup_mm": v, "by_pair": rows}));
    }
    if !setup.is_empty() {
        plan["board_setup_minimums"] = json!(setup);
    }
    if !broad.is_empty() {
        warnings.push(format!("{} custom rule(s) have no net, class, part or area condition and override the fab and intent rules they share a constraint with in every DRC gate (broad_custom_rules); for a board-wide minimum use board_minimums", broad.len()));
    }
    // Review B-F2: name every rule that replaces net-class clearances where
    // its condition matches (KiCad uses a matching `clearance` rule instead
    // of the class value, looser or stricter); the fab floors are
    // `physical_clearance` and replace nothing.
    let over_classes: Vec<Value> = crate::tools::fanout::constraint_rules(&merged, "clearance")
        .into_iter()
        .map(|(name, condition, min)| json!({"rule": name, "condition": condition, "min_mm": min}))
        .collect();
    if !over_classes.is_empty() {
        plan["clearance_rules_over_net_classes"] = json!(over_classes);
        warnings.push(format!(
            "{} rule(s) set a copper clearance (clearance_rules_over_net_classes): where a rule's condition matches, KiCad checks its value instead of either net's class clearance, even a larger one (an HV class); the fab floors are physical_clearance and leave the classes in force. For a floor that keeps the classes, write physical_clearance",
            over_classes.len()
        ));
    }
    if let Err(why) = &accepted_check {
        warnings.push(why.clone());
    }
    if !warnings.is_empty() {
        plan["warning"] = json!(warnings.join(" "));
    }
    if dry_run {
        return Ok(CallToolResult::json(&plan));
    }
    if let Some(refusal) = write_checked(&dru_path, existing.as_deref(), &merged, "apply_fab_rules")? {
        return Ok(refusal);
    }
    plan["written"] = json!(dru_path);
    Ok(CallToolResult::json(&plan))
}

// ─── Placement for ties ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TiePlacement {
    pub reference: String,
    pub x: f64,
    pub y: f64,
    pub rotation: f64,
    pub tie: String,
    pub distance_mm: f64,
    pub max_mm: f64,
    pub meets: bool,
    /// Pass 32 (#3): whether the place keeps a via site for every plane
    /// pad near it (the fan-out planner's own check), when checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via_room: Option<Value>,
    /// User decision D3: the tie stretched past its limit because the via
    /// room won (`{distance_mm, max_mm, by_mm, why}`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stretched: Option<Value>,
    /// Pass 34 (Pass 32 final check N1): the tie is missed because no
    /// place meets it (crowding), not because the via room won.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_met: Option<Value>,
}

type Rect = (f64, f64, f64, f64);

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

fn hull(points: &[(f64, f64)]) -> Rect {
    points.iter().fold((f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY), |acc, p| {
        (acc.0.min(p.0), acc.1.min(p.1), acc.2.max(p.0), acc.3.max(p.1))
    })
}

/// Board point → footprint-local point for a footprint at `at`, `rot`.
fn to_local(p: (f64, f64), at: (f64, f64), rot: f64) -> (f64, f64) {
    konnect_sexp::geometry::transform_pad(p.0 - at.0, p.1 - at.1, 0.0, 0.0, -rot)
}

fn to_board(p: (f64, f64), at: (f64, f64), rot: f64) -> (f64, f64) {
    konnect_sexp::geometry::transform_pad(p.0, p.1, at.0, at.1, rot)
}

/// Pass 32 (#15): every tie with a distance limit, as `(part, to, pin,
/// max_mm)`, for the fan-out's part-move search.
pub(crate) fn tie_radii(tree: &SexpNode, intent: &DesignIntent) -> Vec<(String, String, Option<String>, f64)> {
    let (layers, planes, _) = stack_and_planes(intent, Some(tree));
    intent.ties.iter().filter_map(|t| Some((t.part.clone(), t.to.clone(), t.pin.clone(), tie_limits(t, &layers, &planes).max_mm?))).collect()
}

/// For each tie that fails, the position and rotation (same side) that put
/// the part's pad on the pin's net closest to the pin, with its courtyard
/// clear of every other courtyard on that side and inside the outline.
/// A plan only: apply with `set_component_placements`.
pub(crate) fn plan_ties(tree: &SexpNode, intent: &DesignIntent, clearance: f64) -> (Vec<TiePlacement>, Vec<Value>) {
    plan_ties_with(tree, intent, clearance, None)
}

/// Candidate placements checked for via room, per tie, at most (Pass 32 #3).
const ROOM_CHECKS: usize = 12;

/// [`plan_ties`] with the fan-out planner as a constraint (Pass 32 #3,
/// board-run #3: the planner packed C5/C11/C12, then C7, into the strips
/// U1.8/U1.9/U1.48 need for their plane vias). For each tie the candidate
/// placements are taken best first; one is accepted when the fan-out
/// (`fanout::ViaRoom`, its own site search and joint repair) leaves no
/// plane pad near it without a site that had one with the part away. Later
/// ties see earlier picks' pads, not only their courtyards. When no
/// candidate keeps the room, the best is proposed and flagged (`via_room.ok:
/// false`, the pads it starves).
pub(crate) fn plan_ties_with(tree: &SexpNode, intent: &DesignIntent, clearance: f64, room: Option<&crate::tools::fanout::ViaRoom>) -> (Vec<TiePlacement>, Vec<Value>) {
    plan_ties_reserved(tree, intent, clearance, room, &[], &|_| 0.0)
}

/// Pass 34 (board-run N7): a stretch of copper the planner keeps clear: a
/// reserved hand-route corridor or a track already on the board.
#[derive(Debug, Clone)]
pub(crate) struct Corridor {
    pub net: String,
    pub layer: String,
    pub a: (f64, f64),
    pub b: (f64, f64),
    pub half_width: f64,
    /// Review D-8: the net's own rule clearance (the planner's clearance is
    /// the floor), and what this copper is, for the refusal note.
    pub clearance: f64,
    /// `reserved`, `locked track`, `track`, `locked via`, `via`.
    pub what: &'static str,
}

/// The tie parts this plan moves: those whose tie the board fails now.
pub(crate) fn tie_parts_to_place(tree: &SexpNode, intent: &DesignIntent) -> BTreeSet<String> {
    let (layers, planes, _) = stack_and_planes(intent, Some(tree));
    let pads = copper_pads(tree);
    intent
        .ties
        .iter()
        .filter(|tie| {
            let Some(max_mm) = tie_limits(tie, &layers, &planes).max_mm else { return false };
            let target: Vec<&CopperPad> = pads.iter().filter(|p| p.reference == tie.to && tie.pin.as_deref().is_none_or(|pin| p.number == pin)).collect();
            let part: Vec<&CopperPad> = pads.iter().filter(|p| p.reference == tie.part).collect();
            let nets: BTreeSet<&str> = target.iter().filter_map(|p| p.net.as_deref()).collect();
            let on: Vec<&&CopperPad> = part.iter().filter(|p| p.net.as_deref().is_some_and(|n| nets.contains(n))).collect();
            let job: Vec<&&CopperPad> = if on.is_empty() { part.iter().collect() } else { on };
            let d = job.iter().flat_map(|a| target.iter().map(move |b| polygon_distance(&a.outline, &b.outline))).fold(f64::INFINITY, f64::min);
            !target.is_empty() && !part.is_empty() && d > max_mm
        })
        .map(|t| t.part.clone())
        .collect()
}

/// Pass 34 (N7; review D-8, agreed row 3): `reserved_routes` in
/// route_path's `routes` shape (an array, or `{width, routes}` with
/// route_path's top-level `width`) as corridors on the board as it stands.
/// Width as route_path resolves it: the path's `width`, then the route's,
/// then the top-level, then the net class (`width_of`, raised to any
/// .kicad_dru width rule naming the net). A leg that touches a pad of a part
/// in `moving` is dropped (its geometry follows that part; no re-anchoring),
/// the fixed-to-fixed legs of the same path are kept; each drop is reported.
/// `Err` names a malformed entry.
#[allow(clippy::type_complexity)]
pub(crate) fn reserved_corridors(routes: &Value, tree: &SexpNode, moving: &BTreeSet<String>, width_of: &dyn Fn(&str) -> f64, clearance_of: &dyn Fn(&str) -> f64) -> Result<(Vec<Corridor>, Vec<Value>), String> {
    let (list, top_width) = match routes {
        Value::Array(a) => (a.clone(), None),
        Value::Object(o) => match o.get("routes").and_then(Value::as_array) {
            Some(a) => (a.clone(), o.get("width").and_then(Value::as_f64)),
            None => return Err("an object must hold `routes` (route_path's routes shape) and may hold `width`".into()),
        },
        _ => return Err("must be an array of routes (route_path's routes shape), or {width, routes}".into()),
    };
    let pads = copper_pads(tree);
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for (ri, r) in list.iter().enumerate() {
        let net = r["net"].as_str().ok_or_else(|| format!("routes[{ri}].net is missing"))?.to_string();
        let route_width = r["width"].as_f64().or(top_width);
        if route_width.is_some_and(|w| w <= 0.0) {
            return Err(format!("routes[{ri}].width must be > 0"));
        }
        let paths = r["paths"].as_array().ok_or_else(|| format!("routes[{ri}].paths must be an array"))?;
        for (pi, path) in paths.iter().enumerate() {
            let layer = path["layer"].as_str().ok_or_else(|| format!("routes[{ri}].paths[{pi}].layer is missing"))?.to_string();
            let points = path["points"].as_array().ok_or_else(|| format!("routes[{ri}].paths[{pi}].points must be an array"))?;
            let width = path["width"].as_f64().or(route_width).unwrap_or_else(|| width_of(&net));
            // None: a pad of a moving part.
            let mut pts: Vec<Option<(f64, f64)>> = Vec::new();
            let mut names: Vec<String> = Vec::new();
            for (k, q) in points.iter().enumerate() {
                if let (Some(x), Some(y)) = (q["x"].as_f64(), q["y"].as_f64()) {
                    pts.push(Some((x, y)));
                    names.push(format!("({x}, {y})"));
                } else if let (Some(rf), Some(pad)) = (q["ref"].as_str(), q["pad"].as_str()) {
                    names.push(format!("{rf}.{pad}"));
                    if moving.contains(rf) {
                        pts.push(None);
                        continue;
                    }
                    match pads.iter().find(|p| p.reference == rf && p.number == pad) {
                        Some(p) => pts.push(Some(p.center)),
                        None => return Err(format!("routes[{ri}].paths[{pi}].points[{k}]: pad {rf}.{pad} is not on the board")),
                    }
                } else {
                    return Err(format!("routes[{ri}].paths[{pi}].points[{k}] must be {{x, y}} or {{ref, pad}}"));
                }
            }
            for (w, nm) in pts.windows(2).zip(names.windows(2)) {
                match (w[0], w[1]) {
                    (Some(a), Some(b)) => out.push(Corridor { net: net.clone(), layer: layer.clone(), a, b, half_width: width / 2.0, clearance: clearance_of(&net), what: "reserved" }),
                    _ => skipped.push(json!({"net": net, "route": ri, "path": pi, "layer": layer, "leg": [nm[0], nm[1]], "why": "this leg touches a pad of a part this plan places: its geometry follows that part (dropped, not re-anchored; the dry run after placing checks it)"})),
                }
            }
        }
    }
    Ok((out, skipped))
}

/// The solder-mask expansion round a part's pads: the board's
/// `pad_to_mask_clearance`, or a larger footprint/pad `solder_mask_margin`.
fn mask_expansion(tree: &SexpNode, reference: &str) -> f64 {
    let board = tree.find("setup").and_then(|s| s.find_f64("pad_to_mask_clearance")).unwrap_or(0.0);
    let fp = konnect_sexp::board::footprints(tree).into_iter().find(|f| f.find_all("property").into_iter().any(|p| p.get(1).and_then(SexpNode::as_str) == Some("Reference") && p.get(2).and_then(SexpNode::as_str) == Some(reference)));
    let mut m = board;
    if let Some(fp) = fp {
        m = m.max(fp.find_f64("solder_mask_margin").unwrap_or(0.0));
        for pad in fp.find_all("pad") {
            m = m.max(pad.find_f64("solder_mask_margin").unwrap_or(0.0));
        }
    }
    m.max(0.0)
}

/// Review G-L2: a rule area (keep-out zone) that does not allow pads or
/// footprints, with its layers.
struct KeepoutArea {
    polygon: Vec<(f64, f64)>,
    layers: Vec<String>,
    no_pads: bool,
    no_footprints: bool,
}

fn keepout_areas(tree: &SexpNode) -> Vec<KeepoutArea> {
    let mut zones: Vec<&SexpNode> = tree.find_all("zone");
    for footprint in konnect_sexp::board::footprints(tree) {
        zones.extend(footprint.find_all("zone"));
    }
    zones
        .into_iter()
        .filter_map(|zone| {
            let keepout = zone.find("keepout")?;
            let not_allowed = |tag: &str| keepout.find(tag).and_then(|n| n.get(1)).and_then(SexpNode::as_str) == Some("not_allowed");
            let (no_pads, no_footprints) = (not_allowed("pads"), not_allowed("footprints"));
            if !no_pads && !no_footprints {
                return None;
            }
            let polygon: Vec<(f64, f64)> = zone.find("polygon").and_then(|p| p.find("pts")).map(|pts| pts.find_all("xy").into_iter().filter_map(|xy| Some((xy.get_f64(1)?, xy.get_f64(2)?))).collect()).unwrap_or_default();
            let mut layers: Vec<String> = zone.find("layers").and_then(|l| l.children()).map(|c| c.iter().skip(1).filter_map(|c| c.as_str().map(str::to_string)).collect()).unwrap_or_default();
            if let Some(layer) = zone.find_str("layer") {
                layers.push(layer.to_string());
            }
            (polygon.len() >= 3).then_some(KeepoutArea { polygon, layers, no_pads, no_footprints })
        })
        .collect()
}

/// Two polygons overlap (a corner of one inside the other, or edges cross).
fn polygons_touch(a: &[(f64, f64)], b: &[(f64, f64)]) -> bool {
    use crate::tools::fanout::point_in_polygon;
    a.iter().any(|p| point_in_polygon(*p, b)) || b.iter().any(|p| point_in_polygon(*p, a)) || outlines_meet(a, b, 1e-9)
}

fn seg_poly_distance(a: (f64, f64), b: (f64, f64), poly: &[(f64, f64)]) -> f64 {
    let seg = [a, b];
    polygon_distance(&seg, poly).min(if crate::tools::fanout::point_in_polygon(a, poly) { 0.0 } else { f64::INFINITY })
}

/// [`plan_ties_with`] with `reserved` corridors (Pass 34, board-run N7):
/// a planned pad of another net keeps `clearance` from every reserved
/// corridor and from the copper already on the board (tracks and vias) on
/// its layer. At f4068cc the planner put C3.2 on the module's +5V trunk path
/// (`route_path` refused: solder_mask_bridge at (107.75, 122.363)).
pub(crate) fn plan_ties_reserved(tree: &SexpNode, intent: &DesignIntent, clearance: f64, room: Option<&crate::tools::fanout::ViaRoom>, reserved: &[Corridor], clearance_of: &dyn Fn(&str) -> f64) -> (Vec<TiePlacement>, Vec<Value>) {
    let mut board_now = tree.clone();
    // Existing copper as corridors too, and its vias (review D-8: each with
    // its net's rule clearance and lock state, for the refusal note).
    let locked_of = |n: &SexpNode| n.find("locked").is_some_and(|l| l.get(1).and_then(SexpNode::as_str) != Some("no"));
    let mut copper: Vec<Corridor> = reserved.to_vec();
    for node in tree.find_all("segment") {
        let pt = |tag: &str| node.find(tag).and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?)));
        let (Some(a), Some(b)) = (pt("start"), pt("end")) else { continue };
        let net = node.find("net").and_then(konnect_sexp::net::net_name).unwrap_or("").to_string();
        copper.push(Corridor { clearance: clearance_of(&net), net, layer: node.find_str("layer").unwrap_or("").to_string(), a, b, half_width: node.find_f64("width").unwrap_or(0.2) / 2.0, what: if locked_of(node) { "locked track" } else { "track" } });
    }
    let vias: Vec<((f64, f64), f64, String, &'static str)> = tree
        .find_all("via")
        .into_iter()
        .filter_map(|v| {
            let at = v.find("at").and_then(|n| Some((n.get_f64(1)?, n.get_f64(2)?)))?;
            Some((at, v.find_f64("size").unwrap_or(0.6) / 2.0, v.find("net").and_then(konnect_sexp::net::net_name).unwrap_or("").to_string(), if locked_of(v) { "locked via" } else { "via" }))
        })
        .collect();
    let outline = BoardOutline::read(tree);
    let mut courtyards: Vec<Courtyard> = konnect_sexp::board::footprint_courtyards(tree)
        .items
        .into_iter()
        .filter_map(|c| Some((c.reference?, c.bbox, matches!(c.layer_side, konnect_sexp::board::Side::Back), c.at, c.rotation_deg)))
        .collect();
    let mut plans = Vec::new();
    let mut notes = Vec::new();
    let (layers, planes, _) = stack_and_planes(intent, Some(tree));
    for tie in &intent.ties {
        let pads = copper_pads(&board_now);
        let label = format!("{} → {}{}", tie.part, tie.to, tie.pin.as_deref().map(|p| format!(".{p}")).unwrap_or_default());
        let Some(max_mm) = tie_limits(tie, &layers, &planes).max_mm else {
            notes.push(json!({"tie": label, "status": "skipped", "reason": "the tie has no distance limit"}));
            continue;
        };
        let mut target: Vec<&CopperPad> = pads.iter().filter(|p| p.reference == tie.to && tie.pin.as_deref().is_none_or(|pin| p.number == pin)).collect();
        let part: Vec<&CopperPad> = pads.iter().filter(|p| p.reference == tie.part).collect();
        // Review G-L2: a tie without `pin` is to the target's pad on a net
        // the part shares that lies nearest the part now (not the target's
        // first pad, nor a pad of another net). The reply names it; `pin`
        // in the intent chooses another.
        let mut chosen_pin: Option<String> = None;
        if tie.pin.is_none() {
            let shared: Vec<(&CopperPad, f64)> = target
                .iter()
                .filter_map(|t| {
                    let d = part.iter().filter(|p| p.net.is_some() && p.net == t.net).map(|p| polygon_distance(&p.outline, &t.outline)).fold(f64::INFINITY, f64::min);
                    d.is_finite().then_some((*t, d))
                })
                .collect();
            if let Some((nearest, _)) = shared.iter().min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.number.cmp(&b.0.number))) {
                chosen_pin = Some(nearest.number.clone());
                target = vec![*nearest];
            }
        }
        let (Some(me), Some(ic)) = (
            courtyards.iter().position(|c| c.0 == tie.part),
            courtyards.iter().find(|c| c.0 == tie.to).cloned(),
        ) else {
            notes.push(json!({"tie": label, "status": "skipped", "reason": "part or target has no readable courtyard"}));
            continue;
        };
        if target.is_empty() || part.is_empty() {
            notes.push(json!({"tie": label, "status": "skipped", "reason": "part or pin not on the board"}));
            continue;
        }
        let nets: BTreeSet<&str> = target.iter().filter_map(|p| p.net.as_deref()).collect();
        let net_pads: Vec<&&CopperPad> = part.iter().filter(|p| p.net.as_deref().is_some_and(|n| nets.contains(n))).collect();
        let job: Vec<&&CopperPad> = if net_pads.is_empty() { part.iter().collect() } else { net_pads };
        // Pad edge to pad edge by the true pad shapes (a round pad's bounding
        // square sits closer than its copper).
        let distance_now = job.iter().flat_map(|a| target.iter().map(move |b| polygon_distance(&a.outline, &b.outline))).fold(f64::INFINITY, f64::min);
        if let Some(pin) = &chosen_pin {
            notes.push(json!({"tie": label, "status": "pin_chosen", "pin": pin, "reason": format!("the tie names no pin: {}.{pin} is {}'s pad on a shared net nearest {} now; set pin in the intent to choose another", tie.to, tie.to, tie.part)}));
        }
        if distance_now <= max_mm {
            notes.push(json!({"tie": label, "status": "already_met", "distance_mm": r3(distance_now)}));
            continue;
        }
        let (_, my_rect, back, at, rot) = courtyards[me].clone();
        // The part in its own frame: courtyard corners and the working pad.
        let local_courtyard: Vec<(f64, f64)> = [(my_rect.0, my_rect.1), (my_rect.2, my_rect.1), (my_rect.2, my_rect.3), (my_rect.0, my_rect.3)]
            .iter().map(|p| to_local(*p, at, rot)).collect();
        let local_pads: Vec<PadOutline> = part.iter()
            .map(|p| (p.net.clone(), p.corners.iter().map(|c| to_local(*c, at, rot)).collect()))
            .collect();
        let work_net = job[0].net.clone();
        let work_local: Vec<(f64, f64)> = local_pads.iter().find(|(n, _)| *n == work_net).map(|(_, c)| c.clone()).unwrap_or_default();
        let work_center = (work_local.iter().map(|p| p.0).sum::<f64>() / 4.0, work_local.iter().map(|p| p.1).sum::<f64>() / 4.0);
        // The working pad's true outline, for the distance.
        let work_shape: Vec<(f64, f64)> = part.iter().find(|p| p.net == work_net).map(|p| p.outline.iter().map(|c| to_local(*c, at, rot)).collect()).unwrap_or_default();
        let pin = target[0];
        let pin_center = (pin.corners.iter().map(|p| p.0).sum::<f64>() / 4.0, pin.corners.iter().map(|p| p.1).sum::<f64>() / 4.0);
        let (dx, dy) = (pin_center.0 - ic.3 .0, pin_center.1 - ic.3 .1);
        // Outward along the pin's dominant axis; lateral along the IC edge.
        let outward = if dx.abs() >= dy.abs() { (dx.signum(), 0.0) } else { (0.0, dy.signum()) };
        let lateral = (-outward.1, outward.0);
        let others: Vec<Rect> = courtyards.iter().enumerate().filter(|(i, c)| *i != me && c.2 == back).map(|(_, c)| c.1).collect();
        let other_pads: Vec<&CopperPad> = pads.iter().filter(|p| p.reference != tie.part).collect();
        // Review G-L2: KiCad's solder_mask_bridge test keeps a pad's mask
        // aperture this far from another part's pad: both expansions
        // (docdb kicad-10-0-8-drc-test-provider-solder-mask; the project's
        // solder_mask_to_copper_clearance, 0 by default, is not read here).
        let mut other_mask: BTreeMap<&str, f64> = BTreeMap::new();
        for o in &other_pads {
            other_mask.entry(o.reference.as_str()).or_insert_with(|| mask_expansion(&board_now, &o.reference));
        }
        // Review G-L2: rule areas that do not allow pads or footprints.
        let keepouts = keepout_areas(&board_now);
        let mut found: Vec<(f64, (f64, f64), f64)> = Vec::new();
        // Review D-8: every copper layer the part has pads on (a plated
        // hole: all of them), and its mask expansion.
        let pad_layers: Vec<Option<&'static str>> = part.iter().map(|p| p.smd.then_some(p.layer)).collect();
        let mask = mask_expansion(&board_now, &tie.part);
        let mut corridor_refused = 0usize;
        let mut blocking: BTreeMap<String, usize> = BTreeMap::new();
        for rotation in [0.0, 90.0, 180.0, 270.0] {
            let offset = to_board(work_center, (0.0, 0.0), rotation);
            let mut s = 0.0;
            while s <= max_mm + 4.0 {
                s += 0.1;
                let mut t = -3.0;
                while t <= 3.0 + 1e-9 {
                    let want = (pin_center.0 + outward.0 * s + lateral.0 * t, pin_center.1 + outward.1 * s + lateral.1 * t);
                    let origin = (want.0 - offset.0, want.1 - offset.1);
                    t += 0.25;
                    let court: Vec<(f64, f64)> = local_courtyard.iter().map(|p| to_board(*p, origin, rotation)).collect();
                    let rect = hull(&court);
                    if others.iter().any(|o| rects_overlap(rect, *o)) || !court.iter().all(|p| outline.contains(*p, 0.0)) {
                        continue;
                    }
                    let placed: Vec<PadOutline> = local_pads.iter()
                        .map(|(n, c)| (n.clone(), c.iter().map(|p| to_board(*p, origin, rotation)).collect()))
                        .collect();
                    // Review G-M5: the moving part's own pad layers (its
                    // side, a plated hole on every layer), not the pin's.
                    let clash = placed.iter().enumerate().any(|(pi, (n, c))| {
                        let mine = pad_layers.get(pi).copied().flatten();
                        other_pads.iter().any(|o| {
                            let shared = mine.is_none() || !o.smd || Some(o.layer) == mine;
                            let gap = clearance.max(mask + other_mask.get(o.reference.as_str()).copied().unwrap_or(0.0));
                            shared && o.net != *n && polygon_distance(c, &o.corners) < gap
                        })
                    });
                    if clash {
                        continue;
                    }
                    let in_keepout = keepouts.iter().any(|k| {
                        let on_side = |layer: Option<&str>| layer.is_none_or(|l| k.layers.iter().any(|kl| kl == l || kl == "*.Cu" || (kl == "F&B.Cu" && (l == "F.Cu" || l == "B.Cu"))));
                        let pads_hit = k.no_pads && placed.iter().enumerate().any(|(pi, (_, c))| on_side(pad_layers.get(pi).copied().flatten()) && polygons_touch(c, &k.polygon));
                        let side = if back { "B.Cu" } else { "F.Cu" };
                        let body_hit = k.no_footprints && on_side(Some(side)) && polygons_touch(&court, &k.polygon);
                        pads_hit || body_hit
                    });
                    if in_keepout {
                        corridor_refused += 1;
                        *blocking.entry("rule area (keep-out)".to_string()).or_default() += 1;
                        continue;
                    }
                    // Pass 34 (N7): clear of reserved corridors and existing
                    // copper of other nets on the part's layer.
                    let mut hit: Option<String> = None;
                    'pads: for (pi, (n, c)) in placed.iter().enumerate() {
                        let net = n.as_deref().unwrap_or("");
                        let on_layer = |l: &str| pad_layers.get(pi).copied().flatten().is_none_or(|pl| pl == l);
                        for k in copper.iter().filter(|k| on_layer(&k.layer) && k.net != net) {
                            let gap = clearance.max(k.clearance).max(mask);
                            if seg_poly_distance(k.a, k.b, c) < k.half_width + gap - 1e-9 {
                                hit = Some(format!("{} ({})", k.net, k.what));
                                break 'pads;
                            }
                        }
                        for (at, r, vn, what) in vias.iter().filter(|v| v.2 != net) {
                            let gap = clearance.max(clearance_of(vn)).max(mask);
                            if polygon_distance(&[*at], c) < r + gap - 1e-9 || crate::tools::fanout::point_in_polygon(*at, c) {
                                hit = Some(format!("{vn} ({what})"));
                                break 'pads;
                            }
                        }
                    }
                    if let Some(h) = hit {
                        corridor_refused += 1;
                        *blocking.entry(h).or_default() += 1;
                        continue;
                    }
                    let work: Vec<(f64, f64)> = work_shape.iter().map(|p| to_board(*p, origin, rotation)).collect();
                    let d = target.iter().map(|b| polygon_distance(&work, &b.outline)).fold(f64::INFINITY, f64::min);
                    let score = d + 0.02 * (t - 0.25).abs();
                    found.push((score, origin, rotation));
                }
            }
        }
        if corridor_refused > 0 {
            notes.push(json!({"tie": label, "status": "places_refused_for_copper", "count": corridor_refused, "blocking": blocking, "reason": "places whose pads come within the clearance (max of the planner's, the copper's net rule and the part's mask expansion) of a reserved corridor (reserved_routes) or of other nets' copper on a layer the part has pads on, or that put a pad or the part's body in a rule area that does not allow pads or footprints; blocking counts them by net and kind (reserved, locked or unlocked track or via, rule area)"}));
        }
        // Best first; ties broken by position so the order is stable.
        found.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1 .0.total_cmp(&b.1 .0)).then(a.1 .1.total_cmp(&b.1 .1)).then(a.2.total_cmp(&b.2)));
        // Pass 32 (#3): the first candidate that leaves the via room.
        let mut room_note: Option<Value> = None;
        let mut best: Option<(f64, (f64, f64), f64)> = found.first().copied();
        if let (Some(room), Some(_)) = (room, found.first()) {
            // Review M4: each candidate and its baseline (the board with the
            // part away) are planned with the same scope, the candidate's
            // neighbourhood (courtyard + 3.5 mm, the fan-out's reach), so the
            // same pads compete in the same order; small scopes keep it fast.
            let away = crate::tools::fanout::tree_without_footprint(&board_now, &tie.part);
            let tie_d = |origin: (f64, f64), rotation: f64| -> f64 {
                let work: Vec<(f64, f64)> = work_shape.iter().map(|p| to_board(*p, origin, rotation)).collect();
                target.iter().map(|b| polygon_distance(&work, &b.outline)).fold(f64::INFINITY, f64::min)
            };
            let mut checked = 0usize;
            let mut seen: Vec<((f64, f64), f64)> = Vec::new();
            let mut first_fail: Option<Vec<String>> = None;
            let mut accepted: Option<(f64, (f64, f64), f64)> = None;
            // Pass 34 (Pass 32 final check N1): tie-meeting places checked
            // and refused for room, and how many exist.
            let meeting_total = {
                let mut d: Vec<((f64, f64), f64)> = Vec::new();
                for &(_, o, r) in found.iter().filter(|(_, o, r)| tie_d(*o, *r) <= max_mm + 1e-9) {
                    if !d.iter().any(|(q, rr)| *rr == r && (q.0 - o.0).hypot(q.1 - o.1) < 0.2) {
                        d.push((o, r));
                    }
                }
                d.len()
            };
            let mut meeting_refused = 0usize;
            // User decision D3 (2026-11-26): the via room wins. First the
            // places that meet the tie; if none keeps the room, the places
            // past the tie limit, nearest first: the part goes where the room
            // is kept, as close as it can, and the tie is reported stretched.
            'passes: for meets_tie in [true, false] {
                let mut in_pass = 0usize;
                for &(score, origin, rotation) in &found {
                    if in_pass >= ROOM_CHECKS {
                        break;
                    }
                    if (tie_d(origin, rotation) <= max_mm + 1e-9) != meets_tie {
                        continue;
                    }
                    // Distinct places only (the scan repeats near-equal spots).
                    if seen.iter().any(|(o, r)| *r == rotation && (o.0 - origin.0).hypot(o.1 - origin.1) < 0.2) {
                        continue;
                    }
                    seen.push((origin, rotation));
                    checked += 1;
                    in_pass += 1;
                    let placed = crate::tools::fanout::tree_with_footprint_at(&board_now, &tie.part, origin.0, origin.1, rotation);
                    let court: Vec<(f64, f64)> = local_courtyard.iter().map(|p| to_board(*p, origin, rotation)).collect();
                    let r = hull(&court);
                    let near = (r.0 - 3.5, r.1 - 3.5, r.2 + 3.5, r.3 + 3.5);
                    // The baseline is needed only when the candidate leaves a
                    // pad without a site.
                    let with = room.no_site(&placed, near);
                    let starved: Vec<String> = if with.is_empty() { Vec::new() } else { with.difference(&room.no_site(&away, near)).cloned().collect() };
                    if starved.is_empty() {
                        accepted = Some((score, origin, rotation));
                        room_note = Some(json!({"ok": true, "checked": checked, "meeting_places_refused": meeting_refused, "note": if !meets_tie && meeting_refused > 0 {
                            format!("none of the {meeting_refused} best of {meeting_total} tie-meeting places checked keeps a via site for every plane pad near it: the via room wins (user decision D3), this is the nearest place that keeps it, and the tie is stretched (meets false)")
                        } else if !meets_tie {
                            "no place scanned meets the tie (none within the limit clears the other courtyards, pads and copper): this is the nearest place, and it keeps the via room; see not_met".to_string()
                        } else if checked > 1 {
                            format!("{} better-scored place(s) refused: they leave a plane pad near them without a via site", checked - 1)
                        } else {
                            "the fan-out keeps a via site for every plane pad near it".to_string()
                        }}));
                        break 'passes;
                    }
                    if meets_tie {
                        meeting_refused += 1;
                    }
                    first_fail.get_or_insert(starved);
                }
            }
            match accepted {
                Some(a) => best = Some(a),
                None => {
                    room_note = Some(json!({
                        "ok": false,
                        "checked": checked,
                        "meeting_places_refused": meeting_refused,
                        "starves": first_fail.unwrap_or_default(),
                        "note": "no place checked (meeting the tie or past it) keeps a via site for every plane pad near it: this one is the best for the tie; move another part, or use fanout_to_plane's site_advice after placing",
                    }));
                }
            }
        }
        match best {
            Some((_, origin, rotation)) => {
                let work: Vec<(f64, f64)> = work_shape.iter().map(|p| to_board(*p, origin, rotation)).collect();
                let d = target.iter().map(|b| polygon_distance(&work, &b.outline)).fold(f64::INFINITY, f64::min);
                // The part's new courtyard is an obstacle for the next tie.
                let court: Vec<(f64, f64)> = local_courtyard.iter().map(|p| to_board(*p, origin, rotation)).collect();
                courtyards[me].1 = hull(&court);
                courtyards[me].3 = origin;
                courtyards[me].4 = rotation;
                // Later ties see this part's pads where it now is.
                board_now = crate::tools::fanout::tree_with_footprint_at(&board_now, &tie.part, origin.0, origin.1, rotation);
                plans.push(TiePlacement {
                    reference: tie.part.clone(),
                    x: r3(origin.0),
                    y: r3(origin.1),
                    rotation,
                    tie: label,
                    distance_mm: r3(d),
                    max_mm,
                    // Pass 34: the same tolerance the via-room passes use.
                    meets: d <= max_mm + 1e-9,
                    // Pass 34 (final check N1): stretched only when tie-meeting
                    // places were checked and the via room refused them all.
                    stretched: (d > max_mm + 1e-9 && room_note.as_ref().is_some_and(|v| v["ok"] == true && v["meeting_places_refused"].as_u64().unwrap_or(0) > 0)).then(|| {
                        let n = room_note.as_ref().and_then(|v| v["meeting_places_refused"].as_u64()).unwrap_or(0);
                        json!({"distance_mm": r3(d), "max_mm": max_mm, "by_mm": r3(d - max_mm), "why": format!("the via room wins (user decision D3): none of the {n} best tie-meeting places checked keeps every nearby plane pad a via site")})
                    }),
                    not_met: (d > max_mm + 1e-9 && room_note.as_ref().is_none_or(|v| v["meeting_places_refused"].as_u64().unwrap_or(0) == 0)).then(|| {
                        let reach = max_mm + (my_rect.2 - my_rect.0).hypot(my_rect.3 - my_rect.1);
                        let crowded: Vec<&String> = courtyards
                            .iter()
                            .filter(|c| c.0 != tie.part && c.0 != tie.to && c.2 == back)
                            .filter(|c| {
                                let r = c.1;
                                let dx = (r.0 - pin_center.0).max(pin_center.0 - r.2).max(0.0);
                                let dy = (r.1 - pin_center.1).max(pin_center.1 - r.3).max(0.0);
                                dx.hypot(dy) <= reach
                            })
                            .map(|c| &c.0)
                            .collect();
                        json!({"distance_mm": r3(d), "max_mm": max_mm, "by_mm": r3(d - max_mm), "crowded_by": crowded, "why": "no place within the limit clears the other courtyards, pads and copper on this side: move one of crowded_by (or the pin's part), or widen the tie with its source; this is the nearest place found"})
                    }),
                    via_room: room_note,
                });
            }
            None => notes.push(json!({"tie": label, "status": "no_site", "reason": "no position clears the other courtyards inside the outline"})),
        }
    }
    (plans, notes)
}

// ─── Tools ──────────────────────────────────────────────────────────────────

/// JSON schema of `plane_exceptions` (separate to keep `json!` within its
/// recursion limit).
/// `swap_groups` as `set_design_intent` takes it (Pass 29).
pub(crate) fn swap_groups_schema() -> Value {
    json!({ "type": "array", "description": "Replaces the list. Pins whose nets suggest_pin_swaps / apply_pin_swaps may reassign. A pad is free when it is listed and has no net in the schematic (no-connect); listed pads with a net make that net movable inside the group; unlisted pads never change. Plane, power, diff-pair, clock, USB, SWD/JTAG, boot, reset and crystal nets never move (except whole ESD channels).", "items": {
        "type": "object",
        "properties": {
            "id": { "type": "string" },
            "kind": { "type": "string", "enum": SWAP_KINDS, "description": "gpio | connector: any listed pad takes any net on the listed pads; peripheral: nets move jointly to pads carrying their ST signals on one instance; esd_channels: channels permute" },
            "part": { "type": "string", "description": "Reference, e.g. U1" },
            "pads": { "type": "array", "items": { "type": "string" }, "description": "gpio/connector: the interchangeable pad numbers (used and free); peripheral: the pads the signals may move to (required). List only pads every net of the group may use (e.g. no low-frequency-only pins for a UART unless the group has device)" },
            "signals": { "type": "object", "additionalProperties": { "type": "string" }, "description": "peripheral: net -> MCU signal it needs, e.g. {\"/NRF_RX\": \"USART1_TX\"}" },
            "instances": { "type": "array", "items": { "type": "string" }, "description": "peripheral: instances the signals may move to, e.g. [\"USART1\", \"USART2\"] (default: only the one named)" },
            "pin_data": { "type": "object", "properties": { "mcu": { "type": "string" }, "gpio": { "type": "string" }, "datasheet": { "type": "string", "description": "The datasheet's text (its pin table's I/O structure column: FT, FTf, TTa…)" } }, "required": ["mcu"], "description": "peripheral: ST STM32_open_pin_data files, relative to the project directory: mcu/<RefName>.xml and (for AF numbers) mcu/IP/GPIO-<version>_Modes.xml" },
            "channels": { "type": "array", "items": { "type": "array", "items": { "type": "string" } }, "description": "esd_channels: pads that move together, e.g. [[\"1\",\"6\"],[\"3\",\"4\"]]; 2 to 8 channels" },
            "reversible": { "type": "boolean", "description": "esd_channels: the pads of one channel are one internal node per the part's datasheet (may trade places); both channels of a differential pair always flip and move together" },
            "signal_level_v": { "type": "number", "description": "The nets' logic level, V: needed to move a net off a 5 V-tolerant (FT) pin to one that is not (checked when pin_data.datasheet is given)" },
            "device": { "type": "string", "enum": SWAP_DEVICES, "description": "nRF52840: low-frequency-only pins (PS §4.1 Table 2) take only slow_nets" },
            "slow_nets": { "type": "array", "items": { "type": "string" }, "description": "Nets slow enough for low-frequency-only pins (LEDs, resets, IRQs); every other net stays off them" },
            "allow_pads": { "type": "array", "items": { "type": "object", "properties": { "pad": { "type": "string" }, "source": { "type": "string" } }, "required": ["pad", "source"] }, "description": "Pads whose oscillator, debug or USB protection is waived, each with its source (e.g. PF0/PF1 with no crystal)" },
            "source": { "type": "string", "description": "Required: datasheet section, pin data file, or the user's decision" }
        },
        "required": ["id", "kind", "part", "source"]
    } })
}

fn plane_exceptions_schema() -> Value {
    json!({ "type": "array", "description": "Replaces the list. Structured exceptions to the own-via rule; check_design_intent verifies each kind's alternative rule (excepted_pass / excepted_fail / excepted_unverified)", "items": {
                        "type": "object",
                        "properties": {
                            "kind": { "type": "string", "enum": ["switching_hot_loop", "crystal_local_ground", "split_ground", "no_plane", "vendor_reference_ground", "datasheet"] },
                            "source": { "type": "string", "description": "Required: datasheet section, app note or review" },
                            "reason": { "type": "string" },
                            "regulator": { "type": "string", "description": "switching_hot_loop" },
                            "input_caps": { "type": "array", "items": { "type": "string" }, "description": "switching_hot_loop" },
                            "pgnd_pins": { "type": "array", "items": { "type": "string" }, "description": "switching_hot_loop: REF.PAD" },
                            "min_vias": { "type": "integer", "minimum": 0, "description": "switching_hot_loop: plane vias at PGND/thermal pad (default 2)" },
                            "crystal": { "type": "string", "description": "crystal_local_ground" },
                            "load_caps": { "type": "array", "items": { "type": "string" }, "description": "crystal_local_ground" },
                            "vss_pin": { "type": "string", "description": "crystal_local_ground: REF.PAD" },
                            "max_path_mm": { "type": "number", "description": "switching_hot_loop, crystal_local_ground, no_plane" },
                            "analog_net": { "type": "string", "description": "split_ground" },
                            "digital_net": { "type": "string", "description": "split_ground" },
                            "tie": { "type": "string", "description": "split_ground: 'REF.PAD|REF.PAD' (converter pins) or a net-tie / 0 Ω part reference" },
                            "converter": { "type": "string", "description": "split_ground: the part the tie must sit at" },
                            "max_tie_mm": { "type": "number", "description": "split_ground (default 5)" },
                            "allowed_bridges": { "type": "array", "items": { "type": "string" }, "description": "split_ground: parts on both nets that are not ties (every other non-capacitor part counts as a tie)" },
                            "net": { "type": "string", "description": "no_plane, datasheet" },
                            "star_point": { "type": "string", "description": "no_plane: REF.PAD" },
                            "pad": { "type": "string", "description": "datasheet (required): REF.PAD or REF, a net-wide waiver is refused; vendor_reference_ground: REF.PAD" },
                            "via_pin": { "type": "string", "description": "vendor_reference_ground: the chip ground pin (REF.PAD) the pad is grounded through" },
                            "rule": { "type": "string", "description": "datasheet: what it asks for instead" }
                        },
                        "required": ["kind", "source"]
                    } })
}

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "engineering_calc",
            "Engineering numbers for design decisions, as JSON with method, assumptions, valid \
             range and warnings. calculation: width_for_current (IPC-2152; method: ipc2221 for the old chart), trace_resistance \
             (with voltage drop), impedance (microstrip/stripline, differential with gap_mm), \
             width_for_impedance, standard_value (E12/E24/E96), divider. Lengths mm, current A, \
             temperature °C.",
            json!({
                "type": "object",
                "properties": {
                    "calculation": { "type": "string", "enum": ["width_for_current", "trace_resistance", "impedance", "width_for_impedance", "standard_value", "divider"] },
                    "current_a": { "type": "number", "description": "A" },
                    "temp_rise_c": { "type": "number", "default": 10, "description": "Allowed rise, °C" },
                    "copper_oz": { "type": "number", "default": 1 },
                    "layer": { "type": "string", "enum": ["outer", "inner"], "default": "outer" },
                    "method": { "type": "string", "enum": ["ipc2152", "ipc2221"], "default": "ipc2152", "description": "width_for_current only" },
                    "length_mm": { "type": "number" },
                    "width_mm": { "type": "number" },
                    "temp_c": { "type": "number", "default": 25 },
                    "geometry": { "type": "string", "enum": ["microstrip", "stripline"], "default": "microstrip" },
                    "height_mm": { "type": "number", "description": "Microstrip: dielectric to the plane. Stripline: plane-to-plane spacing." },
                    "thickness_mm": { "type": "number", "default": 0.035 },
                    "er": { "type": "number", "description": "Relative permittivity" },
                    "gap_mm": { "type": "number", "description": "Differential pair edge-to-edge gap; omit for single-ended" },
                    "target_ohm": { "type": "number" },
                    "value": { "type": "number", "minimum": 1e-15, "maximum": 1e15, "description": "standard_value: the wanted value (1e-15 to 1e15)" },
                    "series": { "type": "string", "enum": ["E12", "E24", "E96"], "default": "E24" },
                    "ratio": { "type": "number", "description": "divider: Vout/Vin (or give vin_v and vout_v)" },
                    "vin_v": { "type": "number" },
                    "vout_v": { "type": "number" },
                    "total_ohm": { "type": "number", "default": 100000, "minimum": 0.001, "maximum": 1e12, "description": "divider: target Rtop + Rbottom (0.001 to 1e12)" }
                },
                "required": ["calculation"]
            }),
            |args, _ctx| async move { handle_engineering_calc(args) }
        ),
        tool!(
            "get_design_intent",
            "Read the project's design intent (<project>.intent.json): net roles, priorities, pair \
             and current targets, part ties, stackup. Also returns what it works out to per net \
             (track width, pair gap, with the calculation behind each), sorted by routing priority.",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": ".kicad_pro, .kicad_pcb, .kicad_sch or project directory" }
                },
                "required": ["project"]
            }),
            |args, _ctx| async move { handle_get_design_intent(args) }
        ),
        tool!(
            "set_design_intent",
            "Merge into the project's design intent. nets: {NET: {role: signal|diff_pair|power|clock|sensitive|plane, \
             priority, pair, impedance_ohm, gap_mm, current_a, max_temp_rise_c, max_drop_mv, source: 'REF.PAD', \
             max_length_mm, max_skew_mm, clearance_mm, standard, rise_time_ns, why}}; a null value removes the net; \
             unset values are filled from `standard` and physics, and `requirements[].sources` names each \
             number's origin. ties: [{part, to, pin, max_mm, kind: crystal|core_regulator_cap|decoupling, \
             max_path_mm, max_vias, why}] replace ties with the same part/to/pin. stackup: \
             {outer_copper_oz, inner_copper_oz, outer_dielectric_mm, er}. max_plane_stub_mm (per \
             net too) and plane_exceptions set the plane-connection check (every SMD pad on a \
             plane net needs its own via to the plane). plane_exceptions replaces the list; each \
             has a kind, a mandatory source, an optional reason, and the kind's parameters, and \
             check_design_intent verifies the alternative rule: \
             {kind: switching_hot_loop, regulator: 'U3', input_caps: ['C20','C21'], pgnd_pins: ['U3.7'], \
             max_path_mm?, min_vias?, source}; {kind: crystal_local_ground, crystal: 'Y1', \
             load_caps: ['C3','C4'], vss_pin: 'U1.47', max_path_mm?, source}; {kind: split_ground, \
             analog_net: 'AGND', digital_net: 'GND', tie: 'U5.4|U5.9' or 'NT1', converter?, max_tie_mm?, \
             allowed_bridges?, source}; {kind: no_plane, net: 'GND', star_point?: 'J1.2', \
             max_path_mm?, source}; {kind: vendor_reference_ground, pad: 'C3.2', via_pin: 'U1.F23', \
             max_path_mm?, source}; {kind: datasheet, pad: 'U2.5'|'U2', net?, rule, source}. swap_groups replaces \
             the list of pins whose nets suggest_pin_swaps may reassign: {id, kind: gpio|connector, part, pads, source}, \
             {id, kind: peripheral, part, signals: {net: 'USART1_TX'}, instances?, pin_data: {mcu, gpio?}, source}, \
             {id, kind: esd_channels, part, channels: [['1','6'],['3','4']], reversible?, source}; a listed pad \
             with no net is free. Parts, pins and nets must \
             exist on the saved board. Validated before writing; revision-checked write.",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "nets": {
                        "type": "object",
                        "description": "Keyed by net name; null removes the net",
                        "additionalProperties": {
                            "type": ["object", "null"],
                            "properties": {
                                "role": { "type": "string", "enum": ["signal", "diff_pair", "power", "clock", "sensitive", "plane"] },
                                "priority": { "type": ["integer", "null"], "minimum": 1, "maximum": 255 },
                                "pair": { "type": ["string", "null"] },
                                "impedance_ohm": { "type": ["number", "null"] },
                                "gap_mm": { "type": ["number", "null"] },
                                "current_a": { "type": ["number", "null"] },
                                "max_temp_rise_c": { "type": ["number", "null"] },
                                "max_drop_mv": { "type": ["number", "null"] },
                                "source": { "type": ["string", "null"], "description": "REF.PAD feeding the net" },
                                "max_length_mm": { "type": ["number", "null"] },
                                "max_skew_mm": { "type": ["number", "null"] },
                                "clearance_mm": { "type": ["number", "null"] },
                                "standard": { "type": ["string", "null"], "enum": ["usb2_fs", "usb2_hs", "ethernet_100base_tx", "ethernet_1000base_t", "rmii", null], "description": "Fills unset impedance, tolerance, skew, length and rise time with published values" },
                                "rise_time_ns": { "type": ["number", "null"], "description": "10–90 % edge; a pair's skew default is 10 % of it as length at the slowest signal layer's velocity, or the standard's published skew when that is tighter" },
                                "max_plane_stub_mm": { "type": ["number", "null"], "description": "Plane nets: longest connecting trace from an SMD pad to its via to the plane (overrides the intent-wide value and the default)" },
                                "plane_layers": { "type": ["array", "null"], "items": { "type": "string" }, "description": "Plane nets: the layers that are this net's plane (default: zone layers covering a quarter of the board outline box)" },
                                "why": { "type": ["string", "null"] }
                            },
                            "additionalProperties": false
                        }
                    },
                    "ties": { "type": "array", "items": {
                        "type": "object",
                        "properties": {
                            "part": { "type": "string" },
                            "to": { "type": "string" },
                            "pin": { "type": "string" },
                            "max_mm": { "type": "number", "description": "Pad edge to pad edge; optional with a kind" },
                            "kind": { "type": "string", "enum": ["crystal", "core_regulator_cap", "decoupling"], "description": "crystal: 0.5 pF of routed track per shared net, 6 mm and no via; decoupling / core_regulator_cap: a loop-inductance budget (6 / 5 nH, Konnect judgement) over the supply and return legs, placement within 2.5 mm" },
                            "max_path_mm": { "type": "number", "description": "Routed track length per leg, part pad to pin on each shared net, checked by check_design_intent" },
                            "max_vias": { "type": "integer", "minimum": 0, "description": "Vias on each leg routed as tracks" },
                            "why": { "type": "string" }
                        },
                        "required": ["part", "to"],
                        "additionalProperties": false
                    } },
                    "remove_nets": { "type": "array", "items": { "type": "string" }, "description": "Net names to delete from the intent" },
                    "remove_ties": { "type": "array", "description": "[{part, to, pin}] to delete", "items": {
                        "type": "object",
                        "properties": { "part": { "type": "string" }, "to": { "type": "string" }, "pin": { "type": "string" } },
                        "required": ["part", "to"],
                        "additionalProperties": false
                    } },
                    "stackup": {
                        "type": "object",
                        "properties": {
                            "outer_copper_oz": { "type": "number" },
                            "inner_copper_oz": { "type": "number" },
                            "outer_dielectric_mm": { "type": "number" },
                            "er": { "type": "number" }
                        },
                        "additionalProperties": false
                    },
                    "plane_layers": { "type": "array", "items": { "type": "string" }, "description": "Copper layers planned as reference planes, e.g. [\"In1.Cu\", \"In2.Cu\"], before their pours exist" },
                    "max_plane_stub_mm": { "type": ["number", "null"], "description": "Longest connecting trace (track outside the pad and the via) from an SMD pad on a plane net to its via to the plane, for nets without their own value; null restores the default (0.5 nH / L′ of a 0.3 mm outer trace, ≈ 1.5 mm on JLC04161H-7628)" },
                    "plane_exceptions": plane_exceptions_schema(),
                    "swap_groups": swap_groups_schema(),
                    "notes": { "type": "array", "items": { "type": "string" } },
                    "clearance_floor": { "type": ["string", "null"], "enum": ["dru", "class", null], "description": "Review R3-M2: the clearance the planners (fan-out, route_path, tie planner, check_routability, pin swaps, DSN export) plan tracks at. dru (default): the larger of the class clearance and the .kicad_dru's board-wide spacing floor (rules on item types only, every layer; each planner's reply names it); class: the class clearance, with KiCad's DRC and the fab gate as the backstop. null restores the default" }
                },
                "required": ["project"]
            }),
            |args, _ctx| async move { handle_set_design_intent(args) }
        ),
        tool!(
            "apply_design_intent",
            "Write the intent's numbers into KiCad: an intent_<net> net class per net with a width \
             or pair geometry (track_width, diff_pair_width/gap, clearance) in the .kicad_pro, and \
             'intent: …' rules in the .kicad_dru (track_width min, diff_pair_gap, skew, length, \
             clearance) so KiCad's DRC enforces them. Other classes and rules are kept. dry_run \
             (default true) returns the plan. Refused while KiCad holds the project.",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": true }
                },
                "required": ["project"]
            }),
            |args, ctx| async move { handle_apply_design_intent(args, ctx).await }
        ),
        tool!(
            "apply_fab_rules",
            "Write a fab house's manufacturing limits into the project's .kicad_dru as named \
             'fab: <fab> …' rules (track width/space outer and inner, edge clearance, hole sizes, \
             annular ring, plated-pad hole-to-hole and hole clearance, via hole-to-hole and via \
             hole to track, pad clearances, silkscreen) so KiCad's DRC checks them (the copper \
             spacing limits are physical_clearance floors: KiCad still checks each net class's own \
             clearance beside them, and a custom rule goes below a floor only with a \
             physical_clearance of its own; rules that replace class clearances are listed in \
             clearance_rules_over_net_classes), plus optional \
             cited custom rules ('custom: <name>', each under a '# source:' line, kept last in the \
             file so they override the fab and intent rules; a custom rule with no net, \
             class, part or area condition is flagged in broad_custom_rules, since it switches \
             the managed rules off), and board_minimums ('board-min: <name>', kept first, \
             under every other rule). Rewritten in place, never duplicated. Other rules are kept. The result is proved to load in KiCad (a sentinel \
             rule must fire: kicad-cli drops a whole rules file with one bad rule). Works with \
             KiCad open: Konnect writes the .kicad_dru (KiCad writes it only on Save As to a new \
             project) and its DRC gates read it at once; KiCad's own engine reads it at the next \
             board load (restore_checkpoint, or reopening the board). Dry run by default.",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "fab": { "type": "string", "enum": ["jlcpcb", "pcbway"], "default": "jlcpcb", "description": "pcbway: only the few limits its standard-process page publishes; not_covered in the reply lists what DRC will not check for it. Changing fab replaces the other fab's rules" },
                    "custom_rules": { "type": "array", "description": "Cited custom rules, kept across calls: each {name, rule, source}; rule is the body of a KiCad rule, e.g. \"(condition \\\"A.NetName == '/RP_1V1'\\\") (constraint track_width (min 0.15mm))\"", "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "rule": { "type": "string", "description": "(constraint …), (condition …), (layer …), (severity …) forms" },
                            "source": { "type": "string", "description": "Why the rule is right: a document id, datasheet section or decision" }
                        },
                        "required": ["name", "rule", "source"],
                        "additionalProperties": false
                    } },
                    "replace_custom": { "type": "boolean", "default": false, "description": "true: custom rules not in custom_rules are removed; false keeps them" },
                    "board_minimums": { "type": "array", "description": "Board-wide minimums as rules, kept FIRST in the file ('board-min: <name>'), so every fab, intent and custom rule still binds over them, as Board Setup minimums do; each {name, rule, source}; rewritten in place, never removed by this call", "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "rule": { "type": "string" },
                            "source": { "type": "string" }
                        },
                        "required": ["name", "rule", "source"],
                        "additionalProperties": false
                    } },
                    "dry_run": { "type": "boolean", "default": true }
                },
                "required": ["project"]
            }),
            |args, ctx| async move { handle_apply_fab_rules(args, ctx).await }
        ),
        super::length_tuning::tool(),
        super::board_stackup_write::tool(),
        tool!(
            "plan_tie_placement",
            "For each design-intent tie that the board fails, propose a position and rotation (same \
             side) that puts the part's pad on the pin's net as close to the pin as possible, with \
             its courtyard clear of other courtyards and inside the real board outline, and pads \
             clear of other nets. A plan only: apply with set_component_placements, then re-run \
             check_design_intent. Later ties see earlier planned positions (pads and courtyards). \
             via_room (default true): a place is taken only if fanout_to_plane's own planner still \
             finds a via site for every plane pad near it (best candidates first). When no place \
             meets the tie and keeps the room, the room wins: the nearest place that keeps it, with \
             the tie reported stretched (meets false, stretched); a tie no place meets is \
             not_met with crowded_by. Before the pours exist the intent's role plane nets \
             give the via room its planes (via_room.planes). reserved_routes (route_path's \
             routes shape) and the copper on the board are kept clear of planned pads of other \
             nets. Each placement reports via_room.",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "clearance": { "type": "number", "minimum": 0, "default": 0.2, "description": "Pad-to-pad clearance to other nets, mm" },
                    "via_room": { "type": "boolean", "default": true, "description": "Keep a via site for every plane pad near each placed part (the fan-out planner as the constraint)" },
                    "via_size": { "type": "number", "description": "Fan-out via diameter for the via-room check, mm (default: each net's class)" },
                    "via_drill": { "type": "number", "description": "Fan-out via drill for the via-room check, mm (default: each net's class)" },
                    "reserved_routes": { "type": ["array", "object"], "description": "Hand-route corridors to keep clear (Pass 34): route_path's own routes shape (an array, or {width, routes} with route_path's top-level width), e.g. the build's hand-route table before it is routed. Width as route_path resolves it (path, route, top level, net class). Each leg is kept max(clearance, its net's rule clearance, the part's mask expansion) from planned pads of other nets on every layer the part has pads on. A leg that touches a pad of a part this plan places is dropped (reserved.skipped), the fixed legs stay. Copper already on the board is always kept clear", "properties": { "width": { "type": "number" }, "routes": { "type": "array" } }, "items": {
                        "type": "object",
                        "properties": {
                            "net": { "type": "string" },
                            "width": { "type": "number", "description": "Track width, mm (default 0.2)" },
                            "paths": { "type": "array", "items": { "type": "object", "properties": {
                                "layer": { "type": "string" },
                                "points": { "type": "array", "items": { "type": "object", "properties": { "x": { "type": "number" }, "y": { "type": "number" }, "ref": { "type": "string" }, "pad": { "type": "string" } } } }
                            }, "required": ["layer", "points"] } }
                        },
                        "required": ["net", "paths"]
                    } },
                    "board_source": board_source::board_source_schema()
                },
                "required": ["project"]
            }),
            |args, ctx| async move { crate::tools::routability::with_floor_report(handle_plan_tie_placement(args, ctx).await, args) }
        ),
        tool!(
            "check_design_intent",
            "Measure the board against the design intent: part ties (pad-edge distance, and for \
             ties with a kind, max_path_mm or max_vias a tie_path check over every leg: each \
             shared net for a crystal (pF per net against its budget), the supply and return \
             legs of a decoupling loop through tracks or the plane (loop nH against its budget, \
             via barrels and plane included); unverified whenever a leg cannot be measured), routed length, pair skew, track width against the current/impedance requirement, voltage \
             drop from the source pad, impedance estimate, plane zones, and plane_connection: \
             every SMD pad on a plane net (inner-layer zone, or role plane) must reach a via to \
             a zone layer of its net within max_stub_mm of connecting trace (track outside the \
             pad and the via; via-in-pad = 0), not through another part's pad (daisy_chain); a \
             pad in a filled same-layer pour passes when a plane via is within the limit through \
             the pour. Each pad needs a via of its own; sharing follows the plane regime \
             (spacing to the nearest other plane, from the stack-up): capacitor–capacitor \
             fails, capacitor–device on opposite sides fails, same side fails when planes are \
             ≤ 0.5 mm apart and passes (optimal) when wider, unknown regime warns. A via \
             overlapping a small 2-pad passive's pad warns (tombstoning). Plane layers: zones \
             covering a quarter of the board, or the net's plane_layers. Per pad: stub_mm, vias, target via, est_inductance_nh, \
             connection. Pads covered by plane_exceptions are excepted_pass / excepted_fail / \
             excepted_unverified under the kind's alternative rule, and each exception gets a \
             plane_exception check (tie points, PGND vias, unknown references). Other checks are \
             pass, fail or unverified, with measured and required values; plane_connection \
             summarises per net. Reads the live board when KiCad holds it.",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "board_source": board_source::board_source_schema()
                },
                "required": ["project"]
            }),
            |args, ctx| async move { handle_check_design_intent(args, ctx).await }
        ),
    ]
}

fn invalid(field: &str, reason: &str) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::InvalidArgument { field: field.to_string(), reason: reason.to_string() },
        format!("Invalid '{field}': {reason}"),
    )
}

fn handle_engineering_calc(args: &Value) -> anyhow::Result<CallToolResult> {
    let num = |key: &str| args[key].as_f64();
    let need = |key: &str| num(key).ok_or_else(|| invalid(key, "required for this calculation"));
    let calc = args["calculation"].as_str().unwrap_or("");
    // Physical inputs must be finite and in range: the formulas otherwise
    // return infinities or NaN that read like answers. Review B-F1: every
    // numeric input also has an upper bound far beyond any board (and
    // `value` and `total_ohm` a lower one), so no formula or search sees a
    // number whose decade, product or square overflows.
    // Round-1 review L-CALC: lower bounds were only "> 0", so a tiny
    // positive input (5e-324) answered null or 1e298 Ω. Each lower bound is
    // now far below any board (0.1 µm of geometry, 1 nA, 0.01 oz, 0.001 °C)
    // yet keeps every formula's intermediate finite; the output guard below
    // refuses anything that still is not.
    for (key, lower, inclusive, upper) in [
        ("current_a", 1e-9, true, 1e4), ("temp_rise_c", 1e-3, true, 1e3), ("copper_oz", 0.01, true, 100.0),
        ("length_mm", 1e-4, true, 1e6), ("width_mm", 1e-4, true, 1e4), ("height_mm", 1e-4, true, 1e3),
        ("thickness_mm", 0.0, true, 1e3), ("er", 1.0, true, 1e4), ("gap_mm", 1e-4, true, 1e4),
        ("target_ohm", 1e-3, true, 1e6), ("total_ohm", 1e-3, true, 1e12), ("temp_c", -273.15, false, 1e4),
        ("value", 1e-15, true, 1e15), ("ratio", 1e-6, true, 1.0 - 1e-6), ("vin_v", -1e6, true, 1e6), ("vout_v", -1e6, true, 1e6),
    ] {
        if let Some(v) = args.get(key).filter(|v| !v.is_null()) {
            let ok = v.as_f64().is_some_and(|x| x.is_finite() && (if inclusive { x >= lower } else { x > lower }) && x <= upper);
            if !ok {
                let bound = if inclusive { "≥" } else { ">" };
                return Ok(invalid(key, &format!("must be a finite number {bound} {lower} and ≤ {upper}")));
            }
        }
    }
    let value = (|| -> Result<Value, CallToolResult> {
        Ok(match calc {
            "width_for_current" => serde_json::to_value((if args["method"].as_str() == Some("ipc2221") { eecalc::width_for_current_ipc2221 } else { eecalc::width_for_current })(
                need("current_a")?,
                num("temp_rise_c").unwrap_or(10.0),
                num("copper_oz").unwrap_or(1.0),
                args["layer"].as_str() == Some("inner"),
            )),
            "trace_resistance" => serde_json::to_value(eecalc::trace_resistance(
                need("length_mm")?,
                need("width_mm")?,
                num("copper_oz").unwrap_or(1.0),
                num("temp_c").unwrap_or(25.0),
                num("current_a"),
            )),
            "impedance" | "width_for_impedance" => {
                let g = LineGeometry {
                    width_mm: if calc == "impedance" { need("width_mm")? } else { 0.0 },
                    height_mm: need("height_mm")?,
                    thickness_mm: num("thickness_mm").unwrap_or(0.035),
                    er: need("er")?,
                    gap_mm: num("gap_mm"),
                };
                let strip = args["geometry"].as_str() == Some("stripline");
                if calc == "impedance" {
                    serde_json::to_value(if strip { eecalc::stripline(g) } else { eecalc::microstrip(g) })
                } else {
                    let target = need("target_ohm")?;
                    match eecalc::width_for_impedance(target, g, strip) {
                        Some(c) => serde_json::to_value(c),
                        None => return Err(invalid("target_ohm", "not reachable with widths between 0.01 mm and 20 × height")),
                    }
                }
            }
            "standard_value" => {
                let name = match args["series"].as_str().unwrap_or("E24") { "E12" => "E12", "E96" => "E96", _ => "E24" };
                let target = need("value")?;
                if target <= 0.0 {
                    return Err(invalid("value", "must be > 0"));
                }
                serde_json::to_value(eecalc::nearest_standard(target, name, eecalc::series(name).unwrap()))
            }
            "divider" => {
                let name = match args["series"].as_str().unwrap_or("E24") { "E12" => "E12", "E96" => "E96", _ => "E24" };
                let ratio = match (num("ratio"), num("vin_v"), num("vout_v")) {
                    (Some(r), _, _) => r,
                    (None, Some(vin), Some(vout)) if vin > 0.0 => vout / vin,
                    _ => return Err(invalid("ratio", "give ratio, or vin_v and vout_v")),
                };
                // The same range as a given ratio (round-1 L-CALC): a ratio
                // from vout_v / vin_v of 1e-306 answered with a null error.
                if !(1e-6..=1.0 - 1e-6).contains(&ratio) {
                    return Err(invalid("ratio", "must be between 1e-6 and 1 − 1e-6 (vout_v / vin_v when ratio is not given)"));
                }
                serde_json::to_value(eecalc::divider(ratio, num("total_ohm").unwrap_or(100_000.0), eecalc::series(name).unwrap(), name, num("vin_v")))
            }
            other => return Err(invalid("calculation", &format!("unknown calculation '{other}'"))),
        }
        .unwrap_or(Value::Null))
    })();
    Ok(match value {
        Ok(v) => match non_finite_outputs(&v, args) {
            bad if bad.is_empty() => CallToolResult::json(&json!({ "calculation": calc, "output": v })),
            bad => invalid(
                "calculation",
                &format!("the inputs give no finite result ({} came out infinite or not a number); check the inputs' units and size", bad.join(", ")),
            ),
        },
        Err(e) => e,
    })
}

/// Result fields that came out NaN or infinite (serde writes them as null),
/// leaving out the optional ones whose input was not given.
fn non_finite_outputs(output: &Value, args: &Value) -> Vec<String> {
    let given = |key: &str| args.get(key).is_some_and(|v| !v.is_null());
    let optional = |key: &str| match key {
        "voltage_drop_v" | "power_w" => !given("current_a"),
        "zdiff_ohm" | "gap_mm" => !given("gap_mm"),
        "vout_v" | "divider_current_a" => !given("vin_v"),
        "er_eff" => true,
        _ => false,
    };
    fn walk(v: &Value, path: &str, optional: &dyn Fn(&str) -> bool, out: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    if child.is_null() && !optional(k) {
                        out.push(format!("{path}{k}"));
                    } else {
                        walk(child, &format!("{path}{k}."), optional, out);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|i| walk(i, path, optional, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&output["result"], "", &optional, &mut out);
    if output.is_null() {
        out.push("result".to_string());
    }
    out
}

fn project_arg(args: &Value) -> Result<PathBuf, CallToolResult> {
    let raw = args["project"].as_str().ok_or_else(|| invalid("project", "required"))?;
    project_stem(Path::new(raw)).map_err(|e| invalid("project", &e.to_string()))
}

/// The project's saved board file, parsed, when it exists: its stack-up and
/// plane pours make the get/set outputs match check and apply.
fn saved_board(stem: &Path) -> Option<SexpNode> {
    std::fs::read_to_string(stem.with_extension("kicad_pcb")).ok().and_then(|text| konnect_sexp::parse_sexp(&text).ok())
}

fn handle_get_design_intent(args: &Value) -> anyhow::Result<CallToolResult> {
    let stem = match project_arg(args) {
        Ok(s) => s,
        Err(e) => return Ok(e),
    };
    let (intent, text) = load_intent(&stem)?;
    let board = saved_board(&stem);
    Ok(CallToolResult::json(&json!({
        "path": intent_path(&stem),
        "exists": text.is_some(),
        "intent": intent,
        "stackup_used": intent.stackup(),
        "stackup_basis": stack_and_planes(&intent, board.as_ref()).2,
        "requirements": requirements_on(&intent, board.as_ref()),
        "tie_requirements": tie_requirements(&intent, board.as_ref()),
        "plane_connection": plane_requirements(&intent, board.as_ref()),
    })))
}

fn handle_set_design_intent(args: &Value) -> anyhow::Result<CallToolResult> {
    let stem = match project_arg(args) {
        Ok(s) => s,
        Err(e) => return Ok(e),
    };
    let (mut intent, text) = load_intent(&stem)?;
    if let Some(nets) = args["nets"].as_object() {
        for (name, value) in nets {
            if value.is_null() {
                intent.nets.remove(name);
                continue;
            }
            let mut merged = intent.nets.get(name).map(|n| serde_json::to_value(n).unwrap_or(json!({}))).unwrap_or(json!({}));
            if let (Some(base), Some(update)) = (merged.as_object_mut(), value.as_object()) {
                for (k, v) in update {
                    if v.is_null() { base.remove(k); } else { base.insert(k.clone(), v.clone()); }
                }
            }
            match serde_json::from_value::<NetIntent>(merged) {
                Ok(n) => {
                    intent.nets.insert(name.clone(), n);
                }
                Err(e) => return Ok(invalid("nets", &format!("net '{name}': {e}"))),
            }
        }
    }
    let key = |t: &Tie| (t.part.clone(), t.to.clone(), t.pin.clone());
    if let Some(remove) = args["remove_nets"].as_array() {
        for net in remove.iter().filter_map(Value::as_str) {
            intent.nets.remove(net);
        }
    }
    if let Some(remove) = args["remove_ties"].as_array() {
        for r in remove {
            let part = r["part"].as_str().unwrap_or_default();
            let to = r["to"].as_str().unwrap_or_default();
            let pin = r["pin"].as_str().map(str::to_string);
            intent.ties.retain(|t| key(t) != (part.to_string(), to.to_string(), pin.clone()));
        }
    }
    if let Some(ties) = args["ties"].as_array() {
        for t in ties {
            match serde_json::from_value::<Tie>(t.clone()) {
                Ok(tie) => {
                    intent.ties.retain(|existing| key(existing) != key(&tie));
                    intent.ties.push(tie);
                }
                Err(e) => return Ok(invalid("ties", &e.to_string())),
            }
        }
    }
    if !args["stackup"].is_null() {
        match serde_json::from_value::<Stackup>(args["stackup"].clone()) {
            Ok(s) => intent.stackup = Some(s),
            Err(e) => return Ok(invalid("stackup", &e.to_string())),
        }
    }
    if let Some(layers) = args["plane_layers"].as_array() {
        intent.plane_layers = layers.iter().filter_map(|l| l.as_str().map(str::to_string)).collect();
        if let Some(bad) = intent.plane_layers.iter().find(|l| !l.ends_with(".Cu")) {
            return Ok(invalid("plane_layers", &format!("'{bad}' is not a copper layer")));
        }
    }
    // Review R3-M2: the caller's choice of planning clearance.
    match args.get("clearance_floor") {
        None => {}
        Some(Value::Null) => intent.clearance_floor = None,
        Some(Value::String(v)) if v == "dru" || v == "class" => intent.clearance_floor = Some(v.clone()),
        Some(_) => return Ok(invalid("clearance_floor", "must be \"dru\", \"class\" or null")),
    }
    // A number sets the intent-wide limit; an explicit null restores the default.
    match args.get("max_plane_stub_mm") {
        None => {}
        Some(Value::Null) => intent.max_plane_stub_mm = None,
        Some(v) => match v.as_f64() {
            Some(x) => intent.max_plane_stub_mm = Some(x),
            None => return Ok(invalid("max_plane_stub_mm", "must be a number")),
        },
    }
    if !args["plane_exceptions"].is_null() {
        match serde_json::from_value::<Vec<PlaneException>>(args["plane_exceptions"].clone()) {
            Ok(list) => intent.plane_exceptions = list,
            Err(e) => return Ok(invalid("plane_exceptions", &e.to_string())),
        }
    }
    // The groups before this call: unchanged ones are not re-judged (R-M1).
    let old_groups = intent.swap_groups.clone();
    let sets_groups = !args["swap_groups"].is_null();
    if sets_groups {
        match serde_json::from_value::<Vec<SwapGroup>>(args["swap_groups"].clone()) {
            Ok(list) => intent.swap_groups = list,
            Err(e) => return Ok(invalid("swap_groups", &e.to_string())),
        }
        // New or changed groups must be valid and unique.
        let mut ids = BTreeSet::new();
        for (i, g) in intent.swap_groups.iter().enumerate() {
            if !ids.insert(g.id.clone()) {
                return Ok(invalid("swap_groups", &format!("swap_groups[{i}]: id '{}' is used twice", g.id)));
            }
            if !old_groups.contains(g) {
                if let Err(m) = g.validate() {
                    return Ok(invalid("swap_groups", &format!("swap_groups[{i}] ('{}'): {m}", g.id)));
                }
            }
        }
    }
    if let Some(notes) = args["notes"].as_array() {
        intent.notes = notes.iter().filter_map(|n| n.as_str().map(str::to_string)).collect();
    }
    if let Err(reason) = intent.validate() {
        let field = if reason.starts_with("swap_groups") { "swap_groups" } else { "nets" };
        return Ok(invalid(field, &reason));
    }
    let mut swap_warnings: Vec<String> = Vec::new();
    // Exceptions must name parts, pins and nets the board has.
    if let Some(tree) = saved_board(&stem) {
        let pads = copper_pads(&tree);
        let nets: BTreeSet<String> = konnect_sexp::net::collect_net_keys(&tree).into_iter().collect();
        for (i, e) in intent.plane_exceptions.iter().enumerate() {
            let unknown = e.unknown_on(&pads, &nets);
            if !unknown.is_empty() {
                return Ok(invalid("plane_exceptions", &format!("plane_exceptions[{i}] ({}): the saved board has no {}", e.kind(), unknown.join(", "))));
            }
        }
        // New or changed swap groups must name a part and pads the board
        // has (Pass 29); unchanged ones only warn (R-M1).
        for (i, g) in intent.swap_groups.iter().enumerate().filter(|(_, g)| sets_groups && !old_groups.contains(g)) {
            if !pads.iter().any(|p| p.reference == g.part) {
                return Ok(invalid("swap_groups", &format!("swap_groups[{i}] ('{}'): the saved board has no part {}", g.id, g.part)));
            }
            let missing: Vec<String> = g.named_pads().into_iter().filter(|n| !pads.iter().any(|p| p.reference == g.part && &p.number == n)).collect();
            if !missing.is_empty() {
                return Ok(invalid("swap_groups", &format!("swap_groups[{i}] ('{}'): {} has no pad {}", g.id, g.part, missing.join(", "))));
            }
        }
        // Review Low 2: every group must resolve on the saved board (pin
        // data readable, signals on their pins, nothing protected in a
        // channel), so the errors come here, not later as empty searches.
        // Re-review R-M1: only groups this call adds or changes are refused;
        // a group the call does not touch, or that a swap made stale, is
        // disabled and named in swap_group_warnings.
        if !intent.swap_groups.is_empty() {
            let model = crate::tools::routability::BoardModel::read_with_intent(&tree, &intent);
            let project_dir = stem.parent().map(Path::to_path_buf).unwrap_or_default();
            let sch = std::fs::read_to_string(stem.with_extension("kicad_sch")).ok();
            let prepared = crate::tools::pin_swap::prepare(&intent, &model, &project_dir, sch.as_deref());
            let errors: Vec<String> = prepared
                .domains
                .iter()
                .filter(|d| sets_groups && !old_groups.contains(&d.group))
                .filter_map(|d| d.error.as_ref().map(|e| format!("'{}': {e}", d.group.id)))
                .collect();
            if !errors.is_empty() {
                return Ok(invalid("swap_groups", &format!("these new or changed swap groups do not resolve on the saved board: {}", errors.join("; "))));
            }
            swap_warnings.extend(prepared.domains.iter().filter_map(|d| d.error.as_ref().map(|e| format!("swap group '{}' is disabled: {e}", d.group.id))));
        }
    }
    let path = intent_path(&stem);
    let content = serde_json::to_string_pretty(&intent)? + "\n";
    if let Some(refusal) = write_checked(&path, text.as_deref(), &content, "set_design_intent")? {
        return Ok(refusal);
    }
    let board = saved_board(&stem);
    Ok(CallToolResult::json(&json!({
        "path": path,
        "nets": intent.nets.len(),
        "ties": intent.ties.len(),
        "stackup_basis": stack_and_planes(&intent, board.as_ref()).2,
        "requirements": requirements_on(&intent, board.as_ref()),
        "tie_requirements": tie_requirements(&intent, board.as_ref()),
        "plane_connection": plane_requirements(&intent, board.as_ref()),
        "swap_group_warnings": swap_warnings,
    })))
}

async fn handle_apply_design_intent(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let stem = match project_arg(args) {
        Ok(s) => s,
        Err(e) => return Ok(e),
    };
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let (intent, text) = load_intent(&stem)?;
    if text.is_none() {
        return Ok(invalid("project", "no design intent yet; call set_design_intent first"));
    }
    let board_tree = saved_board(&stem);
    let reqs = requirements_on(&intent, board_tree.as_ref());
    let rules = dru_rules(&intent, &reqs);
    let pro_path = stem.with_extension("kicad_pro");
    let dru_path = stem.with_extension("kicad_dru");
    let pro_text = std::fs::read_to_string(&pro_path).with_context(|| format!("read {}", pro_path.display()))?;
    let mut project: Value = serde_json::from_str(&pro_text).with_context(|| format!("parse {}", pro_path.display()))?;
    let classes = match merge_netclasses(&mut project, &intent, &reqs) {
        Ok(c) => c,
        Err(e) => return Ok(invalid("project", &format!("{e:#}. Nothing was written."))),
    };
    let twins = board_tree.as_ref().map(|b| case_twins(&intent, b)).unwrap_or_default();
    if !twins.is_empty() {
        let list: Vec<String> = twins.iter().map(|(a, b)| format!("'{a}' would also hit '{b}'")).collect();
        let message = format!(
            "KiCad compares net names in rule conditions ignoring case, so the intent rules would also apply to other nets on the board: {}. Rename one net of each pair (in the schematic) or drop it from the intent. Nothing was written.",
            list.join("; ")
        );
        if dry_run {
            return Ok(CallToolResult::json(&json!({"dry_run": true, "error": message, "case_twins": twins})));
        }
        return Ok(invalid("project", &message));
    }
    let dru_text = std::fs::read_to_string(&dru_path).ok();
    let new_dru = arrange_managed(&merge_dru(dru_text.as_deref(), &rules));
    let mut warnings: Vec<String> = reqs.iter().flat_map(|r| r.warnings.iter().map(move |w| format!("{}: {w}", r.net))).collect();
    // Review B-F3: the same proof as apply_fab_rules, so this tool cannot
    // report success for a rules file KiCad drops whole.
    let accepted_check = kicad_accepts_rules(&ctx.config.kicad_cli, &new_dru).await;
    let accepted = accepted_check.as_ref().ok().copied();
    if let Err(why) = &accepted_check {
        warnings.push(why.clone());
    }
    let mut plan = json!({
        "dry_run": dry_run,
        "netclasses": classes,
        "dru_rules": rules.keys().collect::<Vec<_>>(),
        "dru_text": if dry_run { Value::String(new_dru.clone()) } else { Value::Null },
        "kicad_accepts_rules": accepted,
        "requirements": reqs,
        "tie_requirements": tie_requirements(&intent, board_tree.as_ref()),
        "warnings": warnings,
    });
    if accepted == Some(false) {
        let message = "KiCad does not accept the resulting .kicad_dru (a sentinel rule after it did not fire, so kicad-cli would drop the whole file, fab and custom rules included): check the rules file's other rules and the intent's net names. Nothing was written.";
        if dry_run {
            plan["error"] = json!(message);
            return Ok(CallToolResult::json(&plan));
        }
        return Ok(invalid("project", message));
    }
    if dry_run {
        return Ok(CallToolResult::json(&plan));
    }
    if let Some(refusal) = crate::tools::pcb_board::refuse_if_project_locked_by_kicad(&pro_path, "design-intent rules") {
        return Ok(refusal);
    }
    let pro_new = serde_json::to_string_pretty(&project)? + "\n";
    // Review B-F7: both files in one durable transaction (konnect-sexp's
    // write-ahead journal), so the net classes are never written without
    // their rules. A file that changed since it was read refuses both.
    #[cfg(test)]
    crate::tools::pcb_board::board_write_hook::run(&dru_path);
    match commit_intent_files(&pro_path, &pro_text, &pro_new, &dru_path, dru_text.as_deref(), &new_dru) {
        Ok(()) => {}
        Err(refusal) => return Ok(refusal),
    }
    let mut done = plan;
    done["written"] = json!([pro_path, dru_path]);
    Ok(CallToolResult::json(&done))
}

/// Write the project file and the rules file together or not at all.
/// Unchanged files are left out of the transaction.
fn commit_intent_files(pro_path: &Path, pro_text: &str, pro_new: &str, dru_path: &Path, dru_text: Option<&str>, new_dru: &str) -> Result<(), CallToolResult> {
    let mut transitions = Vec::new();
    if pro_new != pro_text {
        transitions.push(konnect_sexp::FileTransition::replace(pro_path, pro_text, pro_new));
    }
    match dru_text {
        Some(old) if old == new_dru => {}
        Some(old) => transitions.push(konnect_sexp::FileTransition::replace(dru_path, old, new_dru)),
        None => transitions.push(konnect_sexp::FileTransition::create(dru_path, new_dru)),
    }
    if transitions.is_empty() {
        return Ok(());
    }
    let dir = pro_path.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let paths = vec![pro_path.display().to_string(), dru_path.display().to_string()];
    match konnect_sexp::try_commit_file_transaction(&dir, transitions) {
        Ok(_) => Ok(()),
        Err(failure) => match (failure.journal, failure.error) {
            (None, konnect_sexp::SexpError::Conflict { path } | konnect_sexp::SexpError::TransactionConflict { path, .. }) => Err(CallToolResult::error_kind(
                ToolErrorKind::Conflict { paths },
                format!(
                    "{} changed after Konnect read it, so apply_design_intent wrote neither the project file nor the rules file; retry.",
                    path.display()
                ),
            )),
            (None, error) => Err(CallToolResult::error_kind(
                ToolErrorKind::HandlerError { reason: error.to_string() },
                format!("apply_design_intent wrote neither the project file nor the rules file: {error}"),
            )),
            (Some(journal), error) => Err(CallToolResult::error_kind(
                ToolErrorKind::MutationOutcomeUncertain {
                    operation: "apply_design_intent".to_string(),
                    path: dir.display().to_string(),
                    reason: error.to_string(),
                },
                format!(
                    "apply_design_intent started writing {} and {} but did not finish ({error}). Its journal {} records both files; the next Konnect write in this folder rolls it forward, or leaves the files as they are and reports a conflict if one changed. Inspect both files before retrying.",
                    pro_path.display(),
                    dru_path.display(),
                    journal.display()
                ),
            )),
        },
    }
}

async fn read_intent_board(args: &Value, ctx: &ToolContext, what: &str) -> anyhow::Result<Result<(DesignIntent, PathBuf, SexpNode, String), CallToolResult>> {
    let stem = match project_arg(args) {
        Ok(s) => s,
        Err(e) => return Ok(Err(e)),
    };
    let source = match BoardSource::from_args(args) {
        Ok(s) => s,
        Err(e) => return Ok(Err(e)),
    };
    let (intent, text) = load_intent(&stem)?;
    if text.is_none() {
        return Ok(Err(invalid("project", "no design intent yet; call set_design_intent first")));
    }
    let board = stem.with_extension("kicad_pcb");
    let read = board_source::read_board(ctx, &board, source, what, |client, document| client.save_document_to_string_in(document)).await?;
    let (snapshot, from) = match read {
        BoardRead::Live(text) => (text, "live".to_string()),
        BoardRead::Saved(saved) => (
            std::fs::read_to_string(&board).with_context(|| format!("read {}", board.display()))?,
            format!("saved file ({})", saved.detail()),
        ),
        BoardRead::Refused(result) => return Ok(Err(result)),
    };
    // Pass 34 (N3): canonical order (geometry, not item order or KIIDs).
    let tree = crate::tools::canonical::parse_board(&snapshot).context("parse board")?;
    Ok(Ok((intent, board, tree, from)))
}

async fn handle_plan_tie_placement(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let clearance = args["clearance"].as_f64().unwrap_or(0.2);
    // Review F-L4: a clearance is a distance >= 0.
    if !(clearance.is_finite() && clearance >= 0.0) {
        return Ok(CallToolResult::error(format!("plan_tie_placement: clearance {clearance} is not a distance (>= 0 mm)")));
    }
    let (intent, board, tree, from) = match read_intent_board(args, ctx, "tie placement plan").await? {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let classes = crate::tools::pcb_routing::netclass_fanout_options(&board);
    let (via_size, via_drill) = (args["via_size"].as_f64(), args["via_drill"].as_f64());
    let options_for = move |net: &str| {
        let mut o = classes(net);
        if let Some(v) = via_size {
            o.via_size_mm = v;
        }
        if let Some(v) = via_drill {
            o.via_drill_mm = v;
        }
        o
    };
    let probe = options_for("");
    if !(probe.via_drill_mm > 0.0 && probe.via_size_mm > probe.via_drill_mm) {
        return Ok(invalid("via_size", "need via_size > via_drill > 0"));
    }
    let mut room = if args["via_room"].as_bool().unwrap_or(true) { crate::tools::fanout::ViaRoom::new(&tree, &intent, &options_for) } else { None };
    // Pass 34 (N9): the via room keeps the same hole-to-hole gap as the fan-out.
    if let Some(r) = room.as_mut() {
        r.li.pad_hole_gap = crate::tools::fanout::hole_rules_for_board(&board);
    }
    // Pass 34 (N7): the hand-route corridors the build will route later.
    // Review D-8: widths and clearances by the project's own rules.
    let classes_w = crate::tools::pcb_routing::netclass_fanout_options(&board);
    let net_rules = crate::tools::routability::NetRules::for_board(&board).unwrap_or_else(|| crate::tools::routability::NetRules::from_project(None));
    let clearance_of = move |n: &str| net_rules.rule(n).1;
    let moving = tie_parts_to_place(&tree, &intent);
    let (corridors, skipped) = if args["reserved_routes"].is_null() {
        (Vec::new(), Vec::new())
    } else {
        match reserved_corridors(&args["reserved_routes"], &tree, &moving, &|n: &str| classes_w(n).track_width_mm, &clearance_of) {
            Ok(v) => v,
            Err(e) => return Ok(invalid("reserved_routes", &e)),
        }
    };
    let (plans, notes) = plan_ties_reserved(&tree, &intent, clearance, room.as_ref(), &corridors, &clearance_of);
    let starving: Vec<&String> = plans.iter().filter(|p| p.via_room.as_ref().is_some_and(|v| v["ok"] == false)).map(|p| &p.reference).collect();
    Ok(CallToolResult::json(&json!({
        "board": board,
        "source": from,
        "placements": plans.iter().map(|p| json!({"reference": p.reference, "x": p.x, "y": p.y, "rotation": p.rotation})).collect::<Vec<_>>(),
        "detail": plans,
        "notes": notes,
        "via_room": match (&room, starving.is_empty()) {
            (None, _) => json!({"checked": false, "why": if args["via_room"].as_bool() == Some(false) { "via_room: false".to_string() } else { crate::tools::fanout::ViaRoom::why_none(&tree, &intent) }}),
            (Some(r), true) => json!({"checked": true, "ok": true, "planes": r.planes_note, "ties_stretched": plans.iter().filter(|p| p.stretched.is_some()).map(|p| &p.reference).collect::<Vec<_>>(), "ties_not_met": plans.iter().filter(|p| p.not_met.is_some()).map(|p| &p.reference).collect::<Vec<_>>()}),
            (Some(r), false) => json!({"checked": true, "ok": false, "planes": r.planes_note, "starving": starving, "ties_stretched": plans.iter().filter(|p| p.stretched.is_some()).map(|p| &p.reference).collect::<Vec<_>>()}),
        },
        "reserved": {
            "segments": corridors.len(),
            "skipped": skipped,
            "existing_copper": "tracks and vias already on the board are kept clear too",
            "clearance": "max of the planner's clearance, the copper's net rule clearance and the part's solder-mask expansion, on every copper layer the part has pads on",
            "check": "after set_component_placements, run route_path with the same routes, dry_run: true (as a batch, independent: true once Pass 33 is merged): it is the check for the dropped legs and the exact DRC",
        },
        "next_step": "set_component_placements with `placements`, then check_design_intent, then fanout_to_plane",
    })))
}

async fn handle_check_design_intent(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let stem = match project_arg(args) {
        Ok(s) => s,
        Err(e) => return Ok(e),
    };
    let source = match BoardSource::from_args(args) {
        Ok(s) => s,
        Err(e) => return Ok(e),
    };
    let (intent, text) = load_intent(&stem)?;
    if text.is_none() {
        return Ok(invalid("project", "no design intent yet; call set_design_intent first"));
    }
    let board = stem.with_extension("kicad_pcb");
    let read = board_source::read_board(ctx, &board, source, "design intent check", |client, document| {
        client.save_document_to_string_in(document)
    })
    .await?;
    let (snapshot, from) = match read {
        BoardRead::Live(text) => (text, "live".to_string()),
        BoardRead::Saved(saved) => (
            std::fs::read_to_string(&board).with_context(|| format!("read {}", board.display()))?,
            format!("saved file ({})", saved.detail()),
        ),
        BoardRead::Refused(result) => return Ok(result),
    };
    let tree = konnect_sexp::parse_sexp(&snapshot).context("parse board")?;
    let checks = check_board(&tree, &intent);
    let count = |s: &str| checks.iter().filter(|c| c.status == s).count();
    Ok(CallToolResult::json(&json!({
        "board": board,
        "source": from,
        "summary": { "pass": count("pass"), "fail": count("fail"), "unverified": count("unverified"), "excepted_pass": count("excepted_pass"), "excepted_fail": count("excepted_fail"), "excepted_unverified": count("excepted_unverified") },
        "plane_connection": plane_connection_summary(&checks),
        "routing_quality": routing_quality_advice(&tree, &board, &crate::tools::route_log::sha256_hex(&snapshot), Some(&intent)),
        "checks": checks,
    })))
}

/// Pass 31 (board run #18): untidy copper as an action item. Advisory: it
/// does not change pass/fail.
/// Review M1: advice that converges. `needs_action` names `tidy_routes` only
/// for unlocked, non-pair nets with a defect class tidy re-lays (jogs,
/// stairs, tiny steps, acute joints, back-tracks, off-centre vias), and not
/// for nets the last `tidy_routes` call on this very board could not improve
/// (`route_quality::tidy_refused_on`). Layer hops and via overshoots are
/// reported only. Every flagged net is considered, not only the listed rows.
pub(crate) fn routing_quality_advice(tree: &SexpNode, board: &Path, board_sha256: &str, intent: Option<&DesignIntent>) -> Value {
    let mut q = crate::tools::route_quality::route_quality(tree, usize::MAX);
    let rows: Vec<Value> = q["nets"].as_array().cloned().unwrap_or_default();
    let names: BTreeSet<String> = rows.iter().filter_map(|n| n["net"].as_str().map(str::to_string)).collect();
    let protected = crate::tools::route_quality::protected_nets(intent, &names);
    let refused = crate::tools::route_quality::tidy_refused_on(board, board_sha256);
    let relayable = |n: &Value| ["short_jogs", "stair_steps", "tiny_steps", "acute_joints", "back_tracks", "off_centre_vias"].iter().any(|k| n[*k].as_u64().unwrap_or(0) > 0);
    let todo: Vec<String> = rows
        .iter()
        .filter(|n| n["locked"] == false && relayable(n))
        .filter_map(|n| n["net"].as_str().map(str::to_string))
        .filter(|n| !protected.contains(n) && !refused.contains_key(n))
        .collect();
    // The listed rows: unlocked first, then by score (as before), ten.
    let mut listed = rows.clone();
    listed.sort_by_key(|n| (n["locked"] == true, std::cmp::Reverse(n["defect_score"].as_u64().unwrap_or(0))));
    q["nets"] = json!(listed.into_iter().take(10).collect::<Vec<_>>());
    q["needs_action"] = if todo.is_empty() {
        json!([])
    } else {
        json!([{"action": "tidy_routes", "tool": "tidy_routes", "args": {"board": board, "nets": todo}, "why": "unlocked copper with zig-zag jogs, stair-steps, tiny steps, acute joints, back-tracks or off-centre via kinks; tidy_routes re-lays it under the DRC gate (dry run first)"}])
    };
    let score = q["defect_score"].as_u64().unwrap_or(0);
    if todo.is_empty() && score > 0 {
        q["note"] = json!(format!(
            "the remaining defects (score {score}) are reported only: locked or pair copper, layer hops and via overshoots (tidy_routes never moves a via){}; no tool call is advised for them",
            if refused.is_empty() { String::new() } else { format!(", and nets the last tidy_routes call on this board could not improve ({})", refused.keys().cloned().collect::<Vec<_>>().join(", ")) }
        ));
    }
    q
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb_intent() -> DesignIntent {
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.nets.insert("USB_D_P".into(), NetIntent { role: "diff_pair".into(), pair: Some("USB_D_N".into()), impedance_ohm: Some(90.0), max_skew_mm: Some(1.0), priority: Some(1), ..Default::default() });
        intent.nets.insert("USB_D_N".into(), NetIntent { role: "diff_pair".into(), pair: Some("USB_D_P".into()), impedance_ohm: Some(90.0), max_skew_mm: Some(1.0), priority: Some(1), ..Default::default() });
        intent.nets.insert("+5V".into(), NetIntent { role: "power".into(), current_a: Some(1.0), max_drop_mv: Some(100.0), source: Some("J1.A4".into()), priority: Some(2), ..Default::default() });
        intent.nets.insert("GND".into(), NetIntent { role: "plane".into(), ..Default::default() });
        intent.ties.push(Tie { part: "C1".into(), to: "U1".into(), pin: Some("1".into()), max_mm: Some(2.0), ..Default::default() });
        intent
    }

    #[test]
    fn validation_catches_unpaired_pairs_and_bad_roles() {
        assert!(usb_intent().validate().is_ok());
        let mut bad = usb_intent();
        bad.nets.get_mut("USB_D_N").unwrap().pair = Some("OTHER".into());
        assert!(bad.validate().is_err());
        let mut bad = usb_intent();
        bad.nets.get_mut("+5V").unwrap().role = "rail".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn requirements_follow_the_calculators_and_priority() {
        let reqs = requirements(&usb_intent());
        assert_eq!(reqs[0].priority, Some(1));
        let pair = reqs.iter().find(|r| r.net == "USB_D_P").unwrap();
        let w = pair.track_width_mm.unwrap();
        // 90 Ω differential on 0.2104 mm 7628 with a 0.15 mm gap.
        let z = eecalc::microstrip(LineGeometry { width_mm: w, height_mm: 0.2104, thickness_mm: eecalc::MM_PER_OZ, er: 4.4, gap_mm: Some(0.15) });
        assert!((z.result.zdiff_ohm.unwrap() - 90.0).abs() < 0.5, "{w} → {:?}", z.result);
        let power = reqs.iter().find(|r| r.net == "+5V").unwrap();
        assert!(power.track_width_mm.unwrap() >= 0.15);
    }

    #[test]
    fn dru_rules_are_named_and_merged_without_touching_user_rules() {
        let intent = usb_intent();
        let rules = dru_rules(&intent, &requirements(&intent));
        assert!(rules.keys().any(|k| k == "intent: pair USB_D_N/USB_D_P"));
        assert!(rules.keys().any(|k| k == "intent: width +5V"));
        let user = "(version 1)\n(rule \"my rule\"\n  (constraint clearance (min 0.3mm)))\n(rule \"intent: width OLD\"\n  (constraint track_width (min 1mm)))\n";
        let merged = merge_dru(Some(user), &rules);
        assert!(merged.contains("(rule \"my rule\""));
        assert!(!merged.contains("intent: width OLD"), "stale intent rule removed: {merged}");
        assert!(merged.contains("diff_pair_gap"));
        // Re-applying is idempotent.
        assert_eq!(merge_dru(Some(&merged), &rules), merged);
    }

    #[test]
    fn fab_rules_coexist_with_intent_and_user_rules() {
        let user = "(version 1)\n(rule \"mine\"\n  (constraint clearance (min 0.3mm)))\n";
        let intent = usb_intent();
        let with_intent = merge_dru(Some(user), &dru_rules(&intent, &requirements(&intent)));
        let fab = fab_rules("jlcpcb").unwrap();
        let both = merge_fab_rules(Some(&with_intent), &fab);
        assert!(both.contains("(rule \"mine\""));
        assert!(both.contains("(rule \"intent: width +5V\""), "intent rules untouched by the fab merge");
        assert_eq!(managed_rule_names(&both, FAB_PREFIX).len(), fab.len());
        // Fab floors come before every other rule, whichever was applied first,
        // so KiCad's later-rule-wins order lets intent and user rules override them.
        let fab_first = |text: &str| {
            let last_fab = text.rfind("(rule \"fab: ").unwrap();
            let first_other = ["(rule \"mine\"", "(rule \"intent: "].iter().filter_map(|n| text.find(n)).min().unwrap();
            last_fab < first_other
        };
        assert!(fab_first(&both));
        // Re-applying is idempotent, and re-merging intent keeps the fab rules first.
        assert_eq!(merge_fab_rules(Some(&both), &fab), both);
        let again = merge_dru(Some(&both), &dru_rules(&intent, &requirements(&intent)));
        assert_eq!(managed_rule_names(&again, FAB_PREFIX).len(), fab.len());
        assert!(fab_first(&again));
        let reversed = merge_dru(Some(&merge_fab_rules(Some(user), &fab)), &dru_rules(&intent, &requirements(&intent)));
        assert!(fab_first(&reversed));
    }

    /// Review B-F3 (`review_b_quote_in_net_name_breaks_the_rule_text`): a
    /// `"` in a net name was written raw into the rule name and condition,
    /// so the rules file no longer parsed as one rule each (KiCad dropped
    /// it whole).
    #[test]
    fn a_quote_in_a_net_name_is_escaped_in_the_rule_text() {
        for net in ["Q\"R", "A'B", "B\\S", "/X\"Y'Z"] {
            let mut i = DesignIntent { schema: 1, ..Default::default() };
            i.nets.insert(net.into(), NetIntent { role: "power".into(), current_a: Some(1.0), max_length_mm: Some(50.0), clearance_mm: Some(0.3), ..Default::default() });
            assert!(i.validate().is_ok(), "{net}");
            let reqs = requirements_on(&i, None);
            let dru = merge_dru(None, &dru_rules(&i, &reqs));
            let tree = konnect_sexp::parse_sexp(&format!("(root {dru})")).unwrap_or_else(|e| panic!("{net}: {e:?}\n{dru}"));
            let rules: Vec<_> = tree.children().unwrap_or(&[]).iter().filter(|c| c.head() == Some("rule")).collect();
            let names: Vec<String> = rules.iter().filter_map(|c| c.children().and_then(|k| k.get(1)).and_then(|a| a.as_str()).map(str::to_string)).collect();
            for kind in ["width", "length"] {
                assert!(names.iter().any(|n| n == &format!("intent: {kind} {net}")), "{net}: rule names as parsed: {names:?}\n{dru}");
            }
            // No clearance rule: the intent_<net> class carries clearance_mm
            // (a clearance rule would replace the other net's class clearance).
            assert!(!names.iter().any(|n| n.starts_with("intent: clearance")), "{names:?}");
            // Each condition, read back, names the net with only ' escaped
            // (KiCad's expression tokenizer knows `\'` and nothing else).
            let expected = format!("A.NetName == '{}'", net.replace('\'', "\\'"));
            let width = rules.iter().find(|r| r.children().and_then(|k| k.get(1)).and_then(|a| a.as_str()) == Some(&format!("intent: width {net}"))).unwrap();
            assert_eq!(width.find("condition").and_then(|c| c.get(1)).and_then(|a| a.as_str()), Some(expected.as_str()), "{dru}");
            // Re-merging finds the escaped names: idempotent, and stale ones go.
            assert_eq!(merge_dru(Some(&dru), &dru_rules(&i, &reqs)), dru);
            assert_eq!(managed_rule_names(&dru, RULE_PREFIX).len(), 2, "{:?}", managed_rule_names(&dru, RULE_PREFIX));
            let emptied = merge_dru(Some(&dru), &BTreeMap::new());
            assert!(managed_rule_names(&emptied, RULE_PREFIX).is_empty(), "{emptied}");
        }
    }

    /// Names no condition can spell exactly are refused when the intent is
    /// set, with the reason.
    #[test]
    fn net_names_a_rule_condition_cannot_spell_are_refused() {
        for (net, why) in [("a\\'b", "escaped quote"), ("X\\", "escaped quote"), ("L1\nL2", "control character"), ("D*", "wildcards"), ("N?", "wildcards")] {
            let mut i = DesignIntent { schema: 1, ..Default::default() };
            i.nets.insert(net.into(), NetIntent { role: "signal".into(), ..Default::default() });
            let e = i.validate().unwrap_err();
            assert!(e.contains(why), "{net}: {e}");
        }
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.nets.insert("D_P".into(), NetIntent { role: "diff_pair".into(), pair: Some("D_N\\".into()), ..Default::default() });
        assert!(i.validate().unwrap_err().contains("D_N"), "the pair name is checked too");
    }

    /// Review B-F2: a `clearance` rule that matches a pair replaces the net
    /// class clearance in KiCad (winner takes all, `drc_engine.cpp`
    /// EvalRules), so the fab's copper spacing limits are written as
    /// `physical_clearance`, which KiCad checks on its own, beside the class
    /// clearance (`fab_floors_keep_net_class_clearances` proves it with
    /// kicad-cli). Different nets only: physical clearance would otherwise
    /// flag a net's own touching copper.
    #[test]
    fn fab_copper_spacing_is_a_physical_clearance_floor_between_nets() {
        let fab = fab_rules("jlcpcb").unwrap();
        for (name, text) in &fab {
            assert!(!constraint_names(text).iter().any(|c| c == "clearance"), "'{name}' would replace the net-class clearance: {text}");
        }
        for name in ["track spacing, outer", "track spacing, inner", "track to pad", "pad/via to pad/via"] {
            let (_, text) = fab.iter().find(|(n, _)| n == &format!("{FAB_PREFIX}jlcpcb {name}")).unwrap();
            assert!(text.contains("(constraint physical_clearance (min "), "{text}");
            assert!(text.contains("A.Net != B.Net"), "'{name}' must leave a net's own copper alone: {text}");
        }
    }

    #[test]
    fn a_new_project_without_net_settings_gets_kicads_defaults() {
        let intent = usb_intent();
        let mut project = json!({ "meta": { "filename": "x.kicad_pro", "version": 1 }, "board": { "design_settings": {} } });
        let classes = merge_netclasses(&mut project, &intent, &requirements(&intent)).unwrap();
        assert!(!classes.is_empty());
        let names: Vec<&str> = project["net_settings"]["classes"].as_array().unwrap().iter().filter_map(|c| c["name"].as_str()).collect();
        assert_eq!(names[0], "Default");
        assert!(names.contains(&"intent_USB_D_P"));
        assert_eq!(project["net_settings"]["meta"]["version"], 5);
    }

    #[test]
    fn netclasses_are_cloned_from_default_and_patterns_go_first() {
        let mut project = json!({ "net_settings": {
            "classes": [{ "name": "Default", "clearance": 0.2, "track_width": 0.2, "via_diameter": 0.6, "via_drill": 0.3, "wire_width": 6 }],
            "netclass_patterns": [{ "netclass": "Power", "pattern": "+5V" }, { "netclass": "Power", "pattern": "+3V3" }]
        }});
        let intent = usb_intent();
        let classes = merge_netclasses(&mut project, &intent, &requirements(&intent)).unwrap();
        assert!(classes.contains(&"intent_+5V".to_string()));
        let pats = project["net_settings"]["netclass_patterns"].as_array().unwrap();
        assert!(pats[0]["netclass"].as_str().unwrap().starts_with("intent_"));
        assert!(!pats.iter().any(|p| p["netclass"] == "Power" && p["pattern"] == "+5V"), "the intent class replaces the old +5V pattern");
        assert!(pats.iter().any(|p| p["pattern"] == "+3V3"));
        let class = project["net_settings"]["classes"].as_array().unwrap().iter().find(|c| c["name"] == "intent_USB_D_P").unwrap();
        assert_eq!(class["wire_width"], 6, "cloned from Default");
        assert!(class["diff_pair_gap"].as_f64().unwrap() > 0.0);
    }

    /// Review 2b2 N-3: a managed rule in a comment line is not counted.
    #[test]
    fn a_commented_managed_rule_is_no_rule() {
        let text = format!("(version 1)\n# (rule \"{RULE_PREFIX}old\" (constraint track_width (min 1mm)))\n(rule \"{RULE_PREFIX}live\"\n  (constraint track_width (min 0.2mm)))\n");
        assert_eq!(managed_rule_names(&text, RULE_PREFIX), vec![format!("{RULE_PREFIX}live")]);
    }

    /// Review G-M5: a back-side capacitor tied to a front-side pin is kept
    /// clear of back-side pads (R9, no courtyard, sits on the best site) and
    /// is not kept off front-side pads it cannot touch.
    #[test]
    fn a_back_side_tie_part_is_checked_against_back_side_pads() {
        let board = |extra: &str| {
            konnect_sexp::parse_sexp(&format!(
                "(kicad_pcb
                  (gr_rect (start 0 0) (end 60 40) (layer \"Edge.Cuts\"))
                  (footprint \"QFP\" (layer \"F.Cu\") (at 20 20) (property \"Reference\" \"U1\")
                    (fp_rect (start -4 -4) (end 4 4) (layer \"F.CrtYd\"))
                    (pad \"1\" smd rect (at -3.5 0) (size 1.0 0.3) (layers \"F.Cu\") (net \"VDD\")))
                  (footprint \"C\" (layer \"B.Cu\") (at 50 30) (property \"Reference\" \"C1\")
                    (fp_rect (start -1.5 -0.75) (end 1.5 0.75) (layer \"B.CrtYd\"))
                    (pad \"1\" smd rect (at -0.8 0) (size 0.9 0.95) (layers \"B.Cu\") (net \"VDD\"))
                    (pad \"2\" smd rect (at 0.8 0) (size 0.9 0.95) (layers \"B.Cu\") (net \"GND\")))
                  {extra})"
            ))
            .unwrap()
        };
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.ties.push(Tie { part: "C1".into(), to: "U1".into(), pin: Some("1".into()), max_mm: Some(2.0), ..Default::default() });
        let r9 = |layer: &str| format!("(footprint \"R\" (layer \"{layer}\") (at 14.8 20) (property \"Reference\" \"R9\") (pad \"1\" smd rect (at 0 0) (size 1.6 1.6) (layers \"{layer}\") (net \"N9\")))");
        let c1_pads = |p: &TiePlacement| -> Vec<Vec<(f64, f64)>> {
            [-0.8, 0.8]
                .iter()
                .map(|x| {
                    let c = konnect_sexp::geometry::transform_pad(*x, 0.0, p.x, p.y, p.rotation);
                    let (w, h) = (0.45, 0.475);
                    [(-w, -h), (w, -h), (w, h), (-w, h)].iter().map(|(a, b)| konnect_sexp::geometry::transform_pad(*a, *b, c.0, c.1, p.rotation)).collect()
                })
                .collect()
        };
        let r9_pad = vec![(14.0, 19.2), (15.6, 19.2), (15.6, 20.8), (14.0, 20.8)];
        // A back-side pad on the site: never overlapped.
        let (plans, notes) = plan_ties(&board(&r9("B.Cu")), &intent, 0.2);
        for p in &plans {
            for pad in c1_pads(p) {
                assert!(polygon_distance(&pad, &r9_pad) >= 0.2 - 1e-6, "C1 planned onto R9's back-side pad: {p:?}");
            }
        }
        // The same pad on the front: no clash for a back-side part, so the
        // plan is the one without R9.
        let (front, _) = plan_ties(&board(&r9("F.Cu")), &intent, 0.2);
        let (none, _) = plan_ties(&board(""), &intent, 0.2);
        assert_eq!(front.len(), 1, "{notes:?}");
        assert_eq!((front[0].x, front[0].y, front[0].rotation), (none[0].x, none[0].y, none[0].rotation), "a front pad does not move a back part");
        // Review 2b2 L-5 (kills R-M13): a front-side part's plated hole is
        // copper on the back too: the back part keeps clear of it.
        let th = "(footprint \"R\" (layer \"F.Cu\") (at 14.8 20) (property \"Reference\" \"R9\") (pad \"1\" thru_hole circle (at 0 0) (size 1.6 1.6) (drill 0.8) (layers \"*.Cu\" \"*.Mask\") (net \"N9\")))";
        let (plans, _) = plan_ties(&board(th), &intent, 0.2);
        assert_eq!(plans.len(), 1);
        assert_ne!((plans[0].x, plans[0].y, plans[0].rotation), (none[0].x, none[0].y, none[0].rotation), "the plated hole moves the back part");
        for pad in c1_pads(&plans[0]) {
            assert!(polygon_distance(&pad, &r9_pad) >= 0.2 - 1e-6, "C1 planned onto R9's plated hole: {:?}", plans[0]);
        }
    }

    #[test]
    fn a_far_capacitor_is_planned_beside_its_pin_without_overlapping_the_ic() {
        let board = konnect_sexp::parse_sexp(
            "(kicad_pcb
              (gr_rect (start 0 0) (end 60 40) (layer \"Edge.Cuts\"))
              (footprint \"QFP\" (layer \"F.Cu\") (at 20 20) (property \"Reference\" \"U1\")
                (fp_rect (start -4 -4) (end 4 4) (layer \"F.CrtYd\"))
                (pad \"1\" smd rect (at -3.5 0) (size 1.0 0.3) (layers \"F.Cu\") (net \"VDD\"))
                (pad \"2\" smd rect (at -3.5 0.5) (size 1.0 0.3) (layers \"F.Cu\") (net \"SIG\")))
              (footprint \"C\" (layer \"F.Cu\") (at 50 30) (property \"Reference\" \"C1\")
                (fp_rect (start -1.5 -0.75) (end 1.5 0.75) (layer \"F.CrtYd\"))
                (pad \"1\" smd rect (at -0.8 0) (size 0.9 0.95) (layers \"F.Cu\") (net \"VDD\"))
                (pad \"2\" smd rect (at 0.8 0) (size 0.9 0.95) (layers \"F.Cu\") (net \"GND\"))))",
        )
        .unwrap();
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.ties.push(Tie { part: "C1".into(), to: "U1".into(), pin: Some("1".into()), max_mm: Some(2.0), ..Default::default() });
        let (plans, notes) = plan_ties(&board, &intent, 0.2);
        assert_eq!(plans.len(), 1, "{notes:?}");
        let p = &plans[0];
        assert!(p.meets && p.distance_mm <= 2.0, "{p:?}");
        // Left of the pin row (outward is −x), so its courtyard clears U1's.
        assert!(p.x < 16.0, "{p:?}");
        // Re-checking the moved board agrees with the planner.
        let moved = konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb
              (footprint \"QFP\" (layer \"F.Cu\") (at 20 20) (property \"Reference\" \"U1\")
                (pad \"1\" smd rect (at -3.5 0) (size 1.0 0.3) (layers \"F.Cu\") (net \"VDD\")))
              (footprint \"C\" (layer \"F.Cu\") (at {} {} {}) (property \"Reference\" \"C1\")
                (pad \"1\" smd rect (at -0.8 0 {}) (size 0.9 0.95) (layers \"F.Cu\") (net \"VDD\"))))",
            p.x, p.y, p.rotation, p.rotation
        ))
        .unwrap();
        let tie = check_board(&moved, &intent).into_iter().find(|c| c.kind == "tie").unwrap();
        assert_eq!(tie.status, "pass", "{tie:?}");
    }

    #[test]
    fn checks_measure_ties_lengths_widths_and_drop() {
        let board = konnect_sexp::parse_sexp(
            "(kicad_pcb
              (footprint \"U\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"U1\")
                (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"+5V\")))
              (footprint \"C\" (layer \"F.Cu\") (at 11.5 10) (property \"Reference\" \"C1\")
                (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"+5V\")))
              (footprint \"J\" (layer \"F.Cu\") (at 40 10) (property \"Reference\" \"J1\")
                (pad \"A4\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"+5V\")))
              (segment (start 40 10) (end 10 10) (width 0.2) (layer \"F.Cu\") (net \"+5V\"))
              (segment (start 20 20) (end 30 20) (width 0.2) (layer \"F.Cu\") (net \"USB_D_P\"))
              (segment (start 20 21) (end 32 21) (width 0.2) (layer \"F.Cu\") (net \"USB_D_N\"))
              (zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50)))))",
        )
        .unwrap();
        let checks = check_board(&board, &usb_intent());
        let get = |kind: &str| checks.iter().find(|c| c.kind == kind).unwrap();
        let tie = get("tie");
        assert_eq!(tie.status, "pass", "{tie:?}");
        assert!((tie.measured["distance_mm"].as_f64().unwrap() - 1.0).abs() < 1e-6);
        let skew = get("skew");
        assert_eq!(skew.status, "fail");
        assert!((skew.measured["skew_mm"].as_f64().unwrap() - 2.0).abs() < 1e-6);
        let drop = get("voltage_drop");
        // 30 mm of 0.2 mm 1 oz copper ≈ 75.6 mΩ at 25 °C, ≈ 78.6 mΩ at
        // 35 °C (25 °C + the default 10 °C rise); × 1 A. C1 sits on the
        // trace mid-segment (a T), so it is reached, not silently dropped.
        assert_eq!(drop.status, "pass", "{drop:?}");
        assert_eq!(drop.measured["unreachable_pads"], json!([]));
        let mv = drop.measured["drop_mv"].as_f64().unwrap();
        assert!((mv - 78.6).abs() < 1.0, "{mv}");
        let width = checks.iter().find(|c| c.kind == "track_width" && c.subject == "+5V").unwrap();
        assert_eq!(width.status, "fail", "0.2 mm is under the IPC-2221 width for 1 A (≈0.3 mm): {width:?}");
        // The zone has no fill in this file: it joins nothing yet.
        assert_eq!(get("plane").status, "unverified");
    }
}

#[cfg(test)]
mod per_layer_tests {
    use super::*;

    fn intent() -> DesignIntent {
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        for (net, pair) in [("USB_D_P", "USB_D_N"), ("USB_D_N", "USB_D_P")] {
            intent.nets.insert(net.into(), NetIntent { role: "diff_pair".into(), pair: Some(pair.into()), impedance_ohm: Some(90.0), ..Default::default() });
        }
        intent.nets.insert("+5V".into(), NetIntent { role: "power".into(), current_a: Some(2.0), ..Default::default() });
        intent.nets.insert("GND".into(), NetIntent { role: "plane".into(), ..Default::default() });
        intent.nets.insert("+3V3".into(), NetIntent { role: "plane".into(), ..Default::default() });
        intent
    }

    /// GND on In1 covers x 0–30 only; +3V3 on In2 covers the board.
    fn board(segments: &str) -> SexpNode {
        konnect_sexp::parse_sexp(&format!(
            r#"(kicad_pcb (general (thickness 1.6))
              (layers (0 "F.Cu" signal) (4 "In1.Cu" signal) (6 "In2.Cu" signal) (2 "B.Cu" signal))
              (zone (net "GND") (layer "In1.Cu") (polygon (pts (xy 0 0) (xy 30 0) (xy 30 50) (xy 0 50)))
                (filled_polygon (layer "In1.Cu") (pts (xy 0 0) (xy 30 0) (xy 30 50) (xy 0 50))))
              (zone (net "+3V3") (layer "In2.Cu") (polygon (pts (xy 0 0) (xy 60 0) (xy 60 50) (xy 0 50)))
                (filled_polygon (layer "In2.Cu") (pts (xy 0 0) (xy 60 0) (xy 60 50) (xy 0 50))))
              {segments})"#
        ))
        .unwrap()
    }

    fn seg(net: &str, layer: &str, w: f64, (x1, y1): (f64, f64), (x2, y2): (f64, f64)) -> String {
        format!(r#"(segment (start {x1} {y1}) (end {x2} {y2}) (width {w}) (layer "{layer}") (net "{net}"))"#)
    }

    #[test]
    fn rules_are_per_layer_and_power_has_an_inner_minimum() {
        let tree = board("");
        let reqs = requirements_on(&intent(), Some(&tree));
        let pair = reqs.iter().find(|r| r.net == "USB_D_P").unwrap();
        let layers: Vec<&str> = pair.impedance_widths.iter().map(|w| w.layer.as_str()).collect();
        assert_eq!(layers, ["F.Cu", "B.Cu"], "inner layers are planes here");
        let rules = dru_rules(&intent(), &reqs);
        assert!(rules.contains_key("intent: impedance USB_D_N/USB_D_P F.Cu"));
        assert!(rules.contains_key("intent: impedance USB_D_N/USB_D_P B.Cu"));
        assert!(rules["intent: impedance USB_D_N/USB_D_P F.Cu"].contains("(layer \"F.Cu\")"));
        // With In2 a signal layer (its +3V3 pour not a plane net), power can
        // run inside and needs the inner width.
        let mut signal_in2 = intent();
        signal_in2.nets.remove("+3V3");
        let reqs = requirements_on(&signal_in2, Some(&tree));
        let rules = dru_rules(&signal_in2, &reqs);
        let power = reqs.iter().find(|r| r.net == "+5V").unwrap();
        let (outer, inner) = (power.current_width_mm.unwrap(), power.inner_current_width_mm.unwrap());
        // IPC-2152 does not derate inner layers; the 0.5 oz inner copper alone
        // makes the inner width ≈ 1.5× the 1 oz outer one.
        assert!(inner > 1.3 * outer && inner < 2.0 * outer, "{outer} vs {inner}");
        assert_eq!(power.track_width_mm, Some(inner), "net class carries the width valid on every layer");
        assert!(rules["intent: width +5V"].contains("(layer outer)"));
        assert!(rules["intent: width +5V inner"].contains("(layer inner)"));
    }

    #[test]
    fn impedance_is_measured_per_segment_with_the_real_gap_and_plane_coverage() {
        let tree = board("");
        let reqs = requirements_on(&intent(), Some(&tree));
        let w = reqs.iter().find(|r| r.net == "USB_D_P").unwrap().impedance_widths[0].opt_mm;
        let pitch = w + 0.15;
        let routed = |gap_pitch: f64| {
            board(&[
                seg("USB_D_P", "F.Cu", w, (1.0, 10.0), (20.0, 10.0)),
                seg("USB_D_N", "F.Cu", w, (1.0, 10.0 + gap_pitch), (20.0, 10.0 + gap_pitch)),
                // Beyond x = 30 there is no GND under F.Cu.
                seg("USB_D_P", "F.Cu", w, (31.0, 10.0), (40.0, 10.0)),
                seg("USB_D_N", "F.Cu", w, (31.0, 10.0 + gap_pitch), (40.0, 10.0 + gap_pitch)),
            ]
            .join("\n"))
        };
        // Review B-F6: this asserted `pass` with 9 of 28 mm (32 %) over no
        // plane. Length over no plane now counts as out of tolerance (TI
        // SPRAAR7J §2.4), so the pair fails, with the measured lengths.
        let good = check_board(&routed(pitch), &intent());
        let z = good.iter().find(|c| c.kind == "impedance" && c.subject == "USB_D_P").unwrap();
        assert_eq!(z.status, "fail", "{:?}", z.measured);
        assert!((z.measured["in_tolerance_mm"].as_f64().unwrap() - 19.0).abs() < 1e-6);
        assert!((z.measured["no_plane_mm"].as_f64().unwrap() - 9.0).abs() < 1e-6, "{:?}", z.measured);
        assert!((z.measured["unmodelled_mm"].as_f64().unwrap() - 9.0).abs() < 1e-6);
        assert!((z.measured["no_plane_fraction"].as_f64().unwrap() - 9.0 / 28.0).abs() < 1e-3, "{:?}", z.measured);
        assert!((z.measured["gap_min_mm"].as_f64().unwrap() - 0.15).abs() < 1e-6);
        // Over the plane only: pass.
        let on_plane = board(&[seg("USB_D_P", "F.Cu", w, (1.0, 10.0), (20.0, 10.0)), seg("USB_D_N", "F.Cu", w, (1.0, 10.0 + pitch), (20.0, 10.0 + pitch))].join("\n"));
        let z = check_board(&on_plane, &intent()).into_iter().find(|c| c.kind == "impedance" && c.subject == "USB_D_P").unwrap();
        assert_eq!(z.status, "pass", "{:?}", z.measured);
        // The same widths 0.6 mm apart: the rule's gap no longer stands in for
        // the routed one, so Zdiff is out of tolerance.
        let wide = check_board(&routed(w + 0.6), &intent());
        let z = wide.iter().find(|c| c.kind == "impedance" && c.subject == "USB_D_P").unwrap();
        assert_eq!(z.status, "fail", "{:?}", z.measured);
    }

    #[test]
    fn declared_plane_layers_stand_in_for_pours_and_plane_only_inners_need_no_inner_width() {
        let mut i = intent();
        i.plane_layers = vec!["In1.Cu".into(), "In2.Cu".into()];
        // No zones at all: the declared planes give F.Cu and B.Cu a model.
        let bare = konnect_sexp::parse_sexp(r#"(kicad_pcb (general (thickness 1.6)) (layers (0 "F.Cu" signal) (4 "In1.Cu" signal) (6 "In2.Cu" signal) (2 "B.Cu" signal)))"#).unwrap();
        let reqs = requirements_on(&i, Some(&bare));
        let pair = reqs.iter().find(|r| r.net == "USB_D_P").unwrap();
        assert_eq!(pair.impedance_widths.len(), 2, "{:?}", pair.warnings);
        // Both inner layers are planes: power keeps the outer width.
        let power = reqs.iter().find(|r| r.net == "+5V").unwrap();
        assert_eq!(power.inner_current_width_mm, None);
        assert_eq!(power.track_width_mm, power.current_width_mm);
    }

    /// Pass 31 (board run #17): the straight escape from 0.635 mm-pitch pins
    /// runs at the pins' gap, not the pair's. Within one pitch of the pads it
    /// is escape (reported, TI SPRAAR7J §3.3), not out of tolerance.
    #[test]
    fn the_pin_escape_is_reported_not_counted_against_tolerance() {
        let tree = board("");
        let reqs = requirements_on(&intent(), Some(&tree));
        let w = reqs.iter().find(|r| r.net == "USB_D_P").unwrap().impedance_widths[0].opt_mm;
        let gap = 0.15;
        let pitch = 0.635;
        let pads = r#"(footprint "SSOP" (layer "F.Cu") (at 0 0) (property "Reference" "U3")
            (pad "4" smd rect (at 5 10) (size 1.5 0.35) (layers "F.Cu") (net "USB_D_P"))
            (pad "5" smd rect (at 5 10.635) (size 1.5 0.35) (layers "F.Cu") (net "USB_D_N"))
            (pad "6" smd rect (at 5 11.27) (size 1.5 0.35) (layers "F.Cu") (net "X")))"#;
        let routed = board(&[
            pads.to_string(),
            // P straight on; N escapes at the pin pitch for 1.26 mm, then jogs to the pair gap.
            seg("USB_D_P", "F.Cu", w, (5.0, 10.0), (14.0, 10.0)),
            seg("USB_D_N", "F.Cu", w, (5.0, 10.0 + pitch), (6.26, 10.0 + pitch)),
            seg("USB_D_N", "F.Cu", w, (6.26, 10.0 + pitch), (6.5, 10.0 + w + gap)),
            seg("USB_D_N", "F.Cu", w, (6.5, 10.0 + w + gap), (14.0, 10.0 + w + gap)),
        ]
        .join("\n"));
        let checks = check_board(&routed, &intent());
        let n = checks.iter().find(|c| c.kind == "impedance" && c.subject == "USB_D_N").unwrap();
        assert_eq!(n.status, "pass", "{:?}", n.measured);
        let escape = n.measured["escape_mm"].as_f64().unwrap();
        assert!(escape > 1.2 && escape < 1.6, "the 1.26 mm escape is reported: {:?}", n.measured);
        assert_eq!(n.measured["out_of_tolerance_mm"].as_f64().unwrap(), 0.0, "{:?}", n.measured);
        assert!(n.measured["escape_basis"].as_str().unwrap().contains("SPRAAR7J"));
        // A connector's pins (J3) or a 2-pad part get no allowance.
        let as_connector = board(&[
            pads.replace("\"U3\"", "\"J3\""),
            seg("USB_D_P", "F.Cu", w, (5.0, 10.0), (14.0, 10.0)),
            seg("USB_D_N", "F.Cu", w, (5.0, 10.0 + pitch), (6.26, 10.0 + pitch)),
            seg("USB_D_N", "F.Cu", w, (6.26, 10.0 + pitch), (6.5, 10.0 + w + gap)),
            seg("USB_D_N", "F.Cu", w, (6.5, 10.0 + w + gap), (14.0, 10.0 + w + gap)),
        ]
        .join("\n"));
        let n = check_board(&as_connector, &intent()).into_iter().find(|c| c.kind == "impedance" && c.subject == "USB_D_N").unwrap();
        assert!(n.measured.get("escape_mm").is_none(), "{:?}", n.measured);
        assert!(is_connector("J12") && is_connector("CN1") && !is_connector("JP1") && !is_connector("U3"));
        // The same run 2 mm long is beyond one pitch: its far part counts.
        let long = board(&[
            pads.to_string(),
            seg("USB_D_P", "F.Cu", w, (5.0, 10.0), (14.0, 10.0)),
            seg("USB_D_N", "F.Cu", w, (5.0, 10.0 + pitch), (8.0, 10.0 + pitch)),
            seg("USB_D_N", "F.Cu", w, (8.0, 10.0 + pitch), (8.24, 10.0 + w + gap)),
            seg("USB_D_N", "F.Cu", w, (8.24, 10.0 + w + gap), (14.0, 10.0 + w + gap)),
        ]
        .join("\n"));
        let checks = check_board(&long, &intent());
        let n = checks.iter().find(|c| c.kind == "impedance" && c.subject == "USB_D_N").unwrap();
        assert!(n.measured["out_of_tolerance_mm"].as_f64().unwrap() > 1.0, "{:?}", n.measured);
    }

    #[test]
    fn a_length_matching_bump_is_uncoupled_not_out_of_tolerance() {
        let tree = board("");
        let reqs = requirements_on(&intent(), Some(&tree));
        let w = reqs.iter().find(|r| r.net == "USB_D_P").unwrap().impedance_widths[0].opt_mm;
        let pitch = w + 0.15;
        // N: one straight run. P: alongside, with a 1.2 mm bump away from N
        // in the middle (x 10–11.2).
        let routed = board(&[
            seg("USB_D_N", "F.Cu", w, (1.0, 10.0), (20.0, 10.0)),
            seg("USB_D_P", "F.Cu", w, (1.0, 10.0 + pitch), (10.0, 10.0 + pitch)),
            seg("USB_D_P", "F.Cu", w, (10.0, 10.0 + pitch), (10.0, 11.2 + pitch)),
            seg("USB_D_P", "F.Cu", w, (10.0, 11.2 + pitch), (11.2, 11.2 + pitch)),
            seg("USB_D_P", "F.Cu", w, (11.2, 11.2 + pitch), (11.2, 10.0 + pitch)),
            seg("USB_D_P", "F.Cu", w, (11.2, 10.0 + pitch), (20.0, 10.0 + pitch)),
        ]
        .join("\n"));
        let checks = check_board(&routed, &intent());
        let n = checks.iter().find(|c| c.kind == "impedance" && c.subject == "USB_D_N").unwrap();
        // N's single segment has P beside it on both sides of the bump: 17.8 of 19 mm coupled.
        assert_eq!(n.status, "pass", "{:?}", n.measured);
        assert!((n.measured["uncoupled_mm"].as_f64().unwrap() - 1.2).abs() < 1e-6, "{:?}", n.measured);
        let p = checks.iter().find(|c| c.kind == "impedance" && c.subject == "USB_D_P").unwrap();
        // The bump's far side (1.2 mm away) is uncoupled, not a 1.2 mm-gap pair out of tolerance.
        assert_eq!(p.status, "pass", "{:?}", p.measured);
        assert_eq!(p.measured["out_of_tolerance_mm"].as_f64().unwrap(), 0.0, "{:?}", p.measured);
    }

    #[test]
    fn an_inner_run_at_the_outer_width_fails() {
        let mut i = intent();
        i.nets.remove("+3V3"); // In2 carries signals
        let tree = board("");
        let reqs = requirements_on(&i, Some(&tree));
        let outer = reqs.iter().find(|r| r.net == "+5V").unwrap().current_width_mm.unwrap();
        let ok = check_board(&board(&seg("+5V", "F.Cu", outer, (0.0, 0.0), (5.0, 0.0))), &i);
        assert_eq!(ok.iter().find(|c| c.kind == "track_width").unwrap().status, "pass");
        let bad = check_board(&board(&seg("+5V", "In2.Cu", outer, (0.0, 0.0), (5.0, 0.0))), &i);
        let c = bad.iter().find(|c| c.kind == "track_width").unwrap();
        assert_eq!(c.status, "fail");
        assert!((c.measured["undersized_length_mm"].as_f64().unwrap() - 5.0).abs() < 1e-6);
    }
}

#[cfg(test)]
mod calc_input_tests {
    use super::handle_engineering_calc;
    use serde_json::json;

    #[test]
    fn non_physical_inputs_are_refused() {
        for args in [
            json!({"calculation": "impedance", "width_mm": 0.2, "height_mm": 0.0, "er": 4.4}),
            json!({"calculation": "impedance", "width_mm": 0.2, "height_mm": 0.2, "er": 0.5}),
            json!({"calculation": "width_for_current", "current_a": 1.0, "temp_rise_c": -5.0}),
            json!({"calculation": "trace_resistance", "length_mm": 10.0, "width_mm": -1.0}),
            json!({"calculation": "width_for_current", "current_a": "lots"}),
        ] {
            assert!(handle_engineering_calc(&args).unwrap().is_error, "{args}");
        }
        assert!(!handle_engineering_calc(&json!({"calculation": "impedance", "width_mm": 0.2, "height_mm": 0.2, "er": 4.4})).unwrap().is_error);
    }

    /// Runs the call on its own thread and fails after `secs` instead of
    /// hanging the test run (the spinning thread is left behind).
    fn within(secs: u64, args: serde_json::Value) -> crate::mcp::protocol::CallToolResult {
        let (tx, rx) = std::sync::mpsc::channel();
        let shown = args.to_string();
        std::thread::spawn(move || {
            let _ = tx.send(handle_engineering_calc(&args).unwrap());
        });
        rx.recv_timeout(std::time::Duration::from_secs(secs)).unwrap_or_else(|_| panic!("engineering_calc {shown} did not return within {secs} s"))
    }

    /// Review B-F1 (`review_b_standard_value_huge_hangs`,
    /// `_subnormal_hangs`, `review_b_divider_huge_total_hangs`): extreme but
    /// finite inputs used to loop forever or abort on allocation. Now they are
    /// refused at once.
    #[test]
    fn extreme_series_inputs_are_refused_at_once() {
        for args in [
            json!({"calculation": "standard_value", "value": 1e308, "series": "E24"}),
            json!({"calculation": "standard_value", "value": 5e-324, "series": "E24"}),
            json!({"calculation": "divider", "ratio": 0.5, "total_ohm": 1e308, "series": "E24"}),
            json!({"calculation": "divider", "ratio": 0.5, "total_ohm": 1e-300}),
            json!({"calculation": "width_for_current", "current_a": 1e300}),
            json!({"calculation": "trace_resistance", "length_mm": 1e300, "width_mm": 0.2}),
            json!({"calculation": "divider", "vin_v": 1e300, "vout_v": 1.0}),
        ] {
            let r = within(10, args.clone());
            assert!(r.is_error, "{args} must be refused: {:?}", r.content);
        }
    }

    /// The output guard: a null result field is a NaN or infinity, except an
    /// optional field whose input was not given.
    #[test]
    fn the_output_guard_names_non_finite_fields() {
        let out = json!({"result": {"z0_ohm": null, "zdiff_ohm": null, "er_eff": null, "geometry": {"gap_mm": null, "width_mm": 0.2}}});
        assert_eq!(super::non_finite_outputs(&out, &json!({})), vec!["z0_ohm".to_string()]);
        let mut named = super::non_finite_outputs(&out, &json!({"gap_mm": 0.2}));
        named.sort();
        assert_eq!(named, vec!["geometry.gap_mm".to_string(), "z0_ohm".to_string(), "zdiff_ohm".to_string()]);
        let ok = json!({"result": {"resistance_ohm": 0.1, "voltage_drop_v": null, "power_w": null}});
        assert!(super::non_finite_outputs(&ok, &json!({})).is_empty());
        assert_eq!(super::non_finite_outputs(&ok, &json!({"current_a": 1.0})).len(), 2);
    }

    /// Round-1 review L-CALC: tiny positive inputs answered null (NaN or
    /// infinity) or absurd numbers. They are refused now, and no input in a
    /// sweep of tiny and huge values answers with a null result field.
    #[test]
    fn tiny_positive_inputs_are_refused_not_answered_with_null() {
        for args in [
            json!({"calculation": "width_for_current", "current_a": 1.0, "copper_oz": 5e-324}),
            json!({"calculation": "width_for_current", "current_a": 1.0, "temp_rise_c": 5e-324}),
            json!({"calculation": "impedance", "width_mm": 0.2, "height_mm": 5e-324, "er": 4.4}),
            json!({"calculation": "divider", "ratio": 5e-324}),
            json!({"calculation": "trace_resistance", "length_mm": 10.0, "width_mm": 0.2, "copper_oz": 1e-300}),
            json!({"calculation": "divider", "ratio": 1.0}),
            json!({"calculation": "divider", "vin_v": 1e6, "vout_v": 1e-300}),
            json!({"calculation": "divider", "vin_v": 1.0, "vout_v": 1.0}),
        ] {
            let r = within(10, args.clone());
            assert!(r.is_error, "{args} must be refused: {:?}", r.content);
        }
        // A ratio computed from vout_v / vin_v is held to the same range and
        // refused on `ratio`, not left to the output guard.
        let r = within(10, json!({"calculation": "divider", "vin_v": 1e6, "vout_v": 1e-300}));
        let crate::mcp::protocol::ToolContent::Text { text } = &r.content[0] else { panic!() };
        assert!(r.is_error && text.contains("\"field\":\"ratio\""), "{text}");
        let keys = ["current_a", "temp_rise_c", "copper_oz", "length_mm", "width_mm", "height_mm", "thickness_mm", "er", "gap_mm", "target_ohm", "total_ohm", "temp_c", "value", "ratio", "vin_v", "vout_v"];
        let base = [
            json!({"calculation": "width_for_current", "current_a": 1.0}),
            json!({"calculation": "width_for_current", "current_a": 1.0, "method": "ipc2221", "layer": "inner"}),
            json!({"calculation": "trace_resistance", "length_mm": 10.0, "width_mm": 0.2, "current_a": 1.0}),
            json!({"calculation": "impedance", "width_mm": 0.2, "height_mm": 0.2, "er": 4.4, "gap_mm": 0.2}),
            json!({"calculation": "impedance", "width_mm": 0.2, "height_mm": 0.5, "er": 4.4, "geometry": "stripline"}),
            json!({"calculation": "width_for_impedance", "target_ohm": 50.0, "height_mm": 0.2, "er": 4.4}),
            json!({"calculation": "standard_value", "value": 4700.0}),
            json!({"calculation": "divider", "ratio": 0.5, "vin_v": 5.0}),
        ];
        for b in &base {
            for key in keys {
                for x in [5e-324, 1e-300, 1e-12, 1e-6, 1e-4, 1e-3, 0.01, 0.999999, 1e3, 1e6, 1e12, 1e15] {
                    let mut args = b.clone();
                    args[key] = json!(x);
                    let r = within(10, args.clone());
                    if r.is_error {
                        continue;
                    }
                    let crate::mcp::protocol::ToolContent::Text { text } = &r.content[0] else { panic!() };
                    let v: serde_json::Value = serde_json::from_str(text).unwrap();
                    assert!(super::non_finite_outputs(&v["output"], &args).is_empty(), "{args} answered with a null: {v}");
                }
            }
        }
    }

    /// The bounds themselves are usable and fast.
    #[test]
    fn series_searches_at_the_range_ends_answer() {
        for args in [
            json!({"calculation": "standard_value", "value": 1e15, "series": "E96"}),
            json!({"calculation": "standard_value", "value": 1e-15, "series": "E96"}),
            json!({"calculation": "standard_value", "value": 4.7e3}),
            json!({"calculation": "divider", "ratio": 0.5, "total_ohm": 1e12, "series": "E96"}),
            json!({"calculation": "divider", "ratio": 0.25, "total_ohm": 0.001}),
        ] {
            let r = within(10, args.clone());
            assert!(!r.is_error, "{args}: {:?}", r.content);
            let crate::mcp::protocol::ToolContent::Text { text } = &r.content[0] else { panic!() };
            let v: serde_json::Value = serde_json::from_str(text).unwrap();
            let out = &v["output"]["result"];
            let picked = out["nearest"].as_f64().or(out["r_top"].as_f64()).unwrap_or(f64::NAN);
            assert!(picked.is_finite() && picked > 0.0, "{args}: {v}");
        }
    }
}

#[cfg(test)]
mod voltage_drop_tests {
    use super::*;

    fn intent() -> DesignIntent {
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.nets.insert("+5V".into(), NetIntent { role: "power".into(), current_a: Some(1.0), max_drop_mv: Some(500.0), source: Some("J1.1".into()), ..Default::default() });
        intent
    }

    const PADS: &str = r#"
      (layers (0 "F.Cu" signal) (2 "B.Cu" signal))
      (footprint "J" (layer "F.Cu") (at 0 0) (property "Reference" "J1")
        (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net "+5V")))
      (footprint "U" (layer "F.Cu") (at 20 0) (property "Reference" "U1")
        (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net "+5V")))"#;

    fn drop(extra: &str) -> Check {
        let tree = konnect_sexp::parse_sexp(&format!("(kicad_pcb (general (thickness 1.6)) {PADS} {extra})")).unwrap();
        check_board(&tree, &intent()).into_iter().find(|c| c.kind == "voltage_drop").unwrap()
    }

    #[test]
    fn an_intent_net_missing_its_sheet_prefix_is_flagged_with_a_hint() {
        let mut i = intent();
        i.nets.insert("USB_D_P".into(), NetIntent { role: "signal".into(), ..Default::default() });
        let tree = konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb (general (thickness 1.6)) {PADS} (segment (start 0 5) (end 5 5) (width 0.2) (layer \"F.Cu\") (net \"/USB_D_P\")))"
        ))
        .unwrap();
        let checks = check_board(&tree, &i);
        let missing = checks.iter().find(|c| c.kind == "net_on_board").unwrap();
        assert_eq!(missing.subject, "USB_D_P");
        assert!(missing.detail.contains("did you mean '/USB_D_P'"), "{}", missing.detail);
        assert!(!checks.iter().any(|c| c.kind == "net_on_board" && c.subject == "+5V"));
    }

    #[test]
    fn a_layer_change_needs_a_via() {
        let tracks = r#"(segment (start 0 0) (end 10 0) (width 0.5) (layer "F.Cu") (net "+5V"))
                        (segment (start 10 0) (end 20 0) (width 0.5) (layer "B.Cu") (net "+5V"))"#;
        // Without a via the B.Cu half does not join: U1 is unreachable.
        let no_via = drop(tracks);
        assert_eq!(no_via.status, "unverified", "{no_via:?}");
        assert_eq!(no_via.measured["unreachable_pads"], json!(["U1.1"]));
        // An SMD pad on F.Cu does not touch B.Cu either: a via is needed at U1 too.
        let with_vias = drop(&format!(
            r#"{tracks}
               (via (at 10 0) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net "+5V"))
               (via (at 20 0) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net "+5V"))"#
        ));
        assert_eq!(with_vias.status, "pass", "{with_vias:?}");
        // Two barrels add a little over the 20 mm of 0.5 mm track.
        let tracks_only = eecalc::trace_resistance(20.0, 0.5, 1.0, 35.0, None).result.resistance_ohm * 1000.0;
        let mv = with_vias.measured["drop_mv"].as_f64().unwrap();
        assert!(mv > tracks_only && mv < tracks_only * 1.2, "{mv} vs {tracks_only}");
    }

    #[test]
    fn a_tee_into_the_middle_of_a_segment_conducts() {
        let tracks = r#"(segment (start 0 0) (end 20 0) (width 0.5) (layer "F.Cu") (net "+5V"))
                        (footprint "C" (layer "F.Cu") (at 10 5) (property "Reference" "C1")
                          (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu") (net "+5V")))
                        (segment (start 10 5) (end 10 0) (width 0.3) (layer "F.Cu") (net "+5V"))"#;
        let d = drop(tracks);
        assert_eq!(d.status, "pass", "{d:?}");
        assert_eq!(d.measured["unreachable_pads"], json!([]));
    }
}

/// KiCad's own DRC as the oracle for the generated rules: each fab rule fires
/// on a seeded violation and stays silent on a near-miss at least 10 µm clear
/// of its limit; an intent rule still wins over the fab floor. Needs
/// kicad-cli (KICAD_CLI or PATH): `cargo test -p konnect-core --lib -- --ignored drc_oracle`.
#[cfg(test)]
mod drc_oracle {
    use super::*;

    fn kicad_cli() -> String {
        std::env::var("KICAD_CLI").unwrap_or_else(|_| "kicad-cli".to_string())
    }

    /// The nets used: A, B and +5V.
    const HEADER: &str = r#"(kicad_pcb (version 20241229) (generator "konnect-test") (generator_version "9.0")
  (general (thickness 1.6) (legacy_teardrops no))
  (paper "A4")
  (layers (0 "F.Cu" signal) (1 "In1.Cu" signal) (2 "In2.Cu" signal) (31 "B.Cu" signal)
    (37 "F.SilkS" user "F.Silkscreen") (39 "F.Mask" user) (44 "Edge.Cuts" user))
  (setup (pad_to_mask_clearance 0))
  (net 0 "") (net 1 "A") (net 2 "B") (net 3 "+5V")
  (gr_rect (start 0 0) (end 100 100) (stroke (width 0.1) (type default)) (fill no) (layer "Edge.Cuts"))
"#;

    fn seg(x1: f64, y1: f64, x2: f64, y2: f64, w: f64, layer: &str, net: u32) -> String {
        format!("  (segment (start {x1} {y1}) (end {x2} {y2}) (width {w}) (layer \"{layer}\") (net {net}))\n")
    }

    fn via(x: f64, y: f64, size: f64, drill: f64, net: u32) -> String {
        format!("  (via (at {x} {y}) (size {size}) (drill {drill}) (layers \"F.Cu\" \"B.Cu\") (net {net}))\n")
    }

    fn footprint(r: &str, x: f64, y: f64, pads: &str) -> String {
        format!("  (footprint \"T:{r}\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{r}\" (at 0 -3) (layer \"F.Fab\")) {pads})\n")
    }

    /// One board seeding every fab rule; `e` is how far each item sits from
    /// the limit: negative violates it, positive clears it.
    fn seeded(e: f64) -> String {
        let mut b = HEADER.to_string();
        // Track width, outer (0.127) and inner (0.09).
        b += &seg(10.0, 10.0, 20.0, 10.0, 0.127 + e, "F.Cu", 1);
        b += &seg(10.0, 20.0, 20.0, 20.0, 0.09 + e, "In1.Cu", 1);
        // Track spacing, outer (0.127) and inner (0.09): 0.2 / 0.1 wide tracks.
        b += &seg(30.0, 10.0, 40.0, 10.0, 0.2, "F.Cu", 1);
        b += &seg(30.0, 10.0 + 0.2 + 0.127 + e, 40.0, 10.0 + 0.2 + 0.127 + e, 0.2, "F.Cu", 2);
        b += &seg(30.0, 20.0, 40.0, 20.0, 0.1, "In1.Cu", 1);
        b += &seg(30.0, 20.0 + 0.1 + 0.09 + e, 40.0, 20.0 + 0.1 + 0.09 + e, 0.1, "In1.Cu", 2);
        // Routed edge to track (0.3): a 0.2 mm track along the top edge.
        b += &seg(50.0, 0.1 + 0.3 + e, 60.0, 0.1 + 0.3 + e, 0.2, "F.Cu", 1);
        // Hole diameter (0.2 min) and annular ring (0.075).
        b += &via(10.0, 40.0, 0.2 + e + 0.3, 0.2 + e, 1);
        b += &via(15.0, 40.0, 0.3 + 2.0 * (0.075 + e), 0.3, 1);
        // Hole to hole between plated pads: 0.45 any net (0.3 drills, 0.5 mm
        // pads: 0.1 mm rings).
        let pth = |n: u32| format!("(pad \"1\" thru_hole circle (at 0 0) (size 0.5 0.5) (drill 0.3) (layers \"*.Cu\" \"*.Mask\") (remove_unused_layers yes) (keep_end_layers yes) (net {n} \"{}\"))", ["", "A", "B"][n as usize]);
        b += &footprint("Q1", 30.0, 40.0, &pth(1));
        b += &footprint("Q2", 30.0 + 0.3 + 0.45 + e, 40.0, &pth(2));
        b += &footprint("Q3", 40.0, 40.0, &pth(1));
        b += &footprint("Q4", 40.0 + 0.3 + 0.45 + e, 40.0, &pth(1));
        // Via hole to pad hole (0.45, Pass 34): a 0.3 mm via beside a plated
        // pad's 0.3 mm hole (same net, so only the holes count) and beside an
        // NPTH peg (board-run N9: a fan-out via 0.356 mm from J1's peg).
        b += &footprint("Q6", 30.0, 45.0, &pth(1));
        b += &via(30.0 + 0.3 + 0.45 + e, 45.0, 0.45, 0.3, 1);
        b += &footprint("H3", 40.0, 45.0, "(pad \"\" np_thru_hole circle (at 0 0) (size 0.65 0.65) (drill 0.65) (layers \"*.Cu\" \"*.Mask\"))");
        b += &via(40.0 + 0.325 + 0.15 + 0.45 + e, 45.0, 0.45, 0.3, 1);
        // Via hole to via hole (0.2), any nets: one net here so the 0.45 mm
        // copper (0.075 rings) may touch.
        b += &via(70.0, 40.0, 0.45, 0.3, 1);
        b += &via(70.0 + 0.3 + 0.2 + e, 40.0, 0.45, 0.3, 1);
        // Track to PTH hole (0.28): hole edge to track edge, on an inner layer
        // where the pad's unused copper is removed so the hole is bare.
        b += &footprint("Q5", 50.0, 40.0, &pth(2));
        b += &seg(45.0, 40.0 + 0.15 + 0.28 + e + 0.1, 55.0, 40.0 + 0.15 + 0.28 + e + 0.1, 0.2, "In1.Cu", 1);
        // Via hole to track (0.2), the same way round a via.
        b += "  (via (at 80 50) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (remove_unused_layers yes) (keep_end_layers yes) (net 2))\n";
        b += &seg(75.0, 50.0 + 0.15 + 0.2 + e + 0.1, 85.0, 50.0 + 0.15 + 0.2 + e + 0.1, 0.2, "In1.Cu", 1);
        // NPTH diameter (0.5) and track to NPTH (0.254).
        b += &footprint("H1", 10.0, 60.0, &format!("(pad \"\" np_thru_hole circle (at 0 0) (size {d} {d}) (drill {d}) (layers \"*.Cu\" \"*.Mask\"))", d = 0.5 + e));
        b += &footprint("H2", 20.0, 60.0, "(pad \"\" np_thru_hole circle (at 0 0) (size 1 1) (drill 1) (layers \"*.Cu\" \"*.Mask\"))");
        b += &seg(15.0, 60.0 + 0.5 + 0.254 + e + 0.1, 25.0, 60.0 + 0.5 + 0.254 + e + 0.1, 0.2, "F.Cu", 1);
        // Track to pad (0.2): a 1 × 1 mm SMD pad on B.
        b += &footprint("P1", 30.0, 60.0, "(pad \"1\" smd rect (at 0 0) (size 1 1) (layers \"F.Cu\" \"F.Mask\") (net 2 \"B\"))");
        b += &seg(25.0, 60.0 + 0.5 + 0.2 + e + 0.1, 35.0, 60.0 + 0.5 + 0.2 + e + 0.1, 0.2, "F.Cu", 1);
        // Pad to pad, plated (0.127): two 1 mm through pads with 0.3 drills.
        let th = |n: u32, name: &str| format!("(pad \"1\" thru_hole circle (at 0 0) (size 1 1) (drill 0.3) (layers \"*.Cu\" \"*.Mask\") (net {n} \"{name}\"))");
        b += &footprint("P2", 50.0, 60.0, &th(1, "A"));
        b += &footprint("P3", 50.0 + 1.0 + 0.127 + e, 60.0, &th(2, "B"));
        // Silkscreen text (1 mm high, 0.15 thick) and pad to silkscreen (0.15).
        b += &format!("  (gr_text \"T\" (at 10 80) (layer \"F.SilkS\") (effects (font (size {h} {h}) (thickness {t}))))\n", h = 1.0 + e, t = 0.15 + e);
        b += &footprint("P4", 30.0, 80.0, "(pad \"1\" smd rect (at 0 0) (size 1 1) (layers \"F.Cu\" \"F.Mask\") (net 1 \"A\"))");
        let y = 80.0 + 0.5 + 0.15 + e + 0.06;
        b += &format!("  (gr_line (start 28 {y}) (end 32 {y}) (stroke (width 0.12) (type default)) (layer \"F.SilkS\"))\n");
        b += ")\n";
        b
    }

    /// kicad-cli instances share a lock file; run them one at a time.
    static KICAD_CLI: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn drc(board: &str, dru: &str) -> Vec<String> {
        let _one_at_a_time = KICAD_CLI.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let pcb = dir.path().join("o.kicad_pcb");
        std::fs::write(&pcb, board).unwrap();
        std::fs::write(dir.path().join("o.kicad_dru"), dru).unwrap();
        let out = dir.path().join("o.json");
        let run = std::process::Command::new(kicad_cli())
            .args(["pcb", "drc", "--format", "json", "-o"])
            .arg(&out)
            .arg(&pcb)
            .output()
            .expect("kicad-cli");
        let stderr = String::from_utf8_lossy(&run.stderr);
        let errors: Vec<&str> = stderr.lines().filter(|l| l.to_lowercase().contains("error") && !l.contains("lock file")).collect();
        assert!(errors.is_empty(), "kicad-cli reported: {errors:?}");
        let report: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        report["violations"].as_array().unwrap().iter().map(|v| v["description"].as_str().unwrap_or("").to_string()).collect()
    }

    fn fired<'a>(descriptions: &'a [String], rule: &str) -> Vec<&'a String> {
        let needle = format!("rule '{rule}'");
        descriptions.iter().filter(|d| d.contains(&needle)).collect()
    }

    #[test]
    #[ignore = "needs kicad-cli"]
    fn every_fab_rule_fires_on_its_violation_and_not_on_a_near_miss() {
        let rules = fab_rules("jlcpcb").unwrap();
        let dru = merge_fab_rules(None, &rules);
        let bad = drc(&seeded(-0.02), &dru);
        let near = drc(&seeded(0.01), &dru);
        // Silkscreen thresholds clear by 50 µm: KiCad compares text sizes in
        // integer nm after its own rounding.
        let mut missing = Vec::new();
        for (name, _) in &rules {
            // At 0.2 mm a bare via hole is first a copper clearance error
            // (default class clearance 0.2); the via test below checks it
            // with the clearance lowered.
            if fired(&bad, name).is_empty() && name != "fab: jlcpcb via hole to track" {
                missing.push(name.clone());
            }
            let false_alarms = fired(&near, name);
            assert!(false_alarms.is_empty(), "'{name}' fired on a near-miss: {false_alarms:?}");
        }
        assert!(missing.is_empty(), "rules that did not fire on their seeded violation: {missing:?}\nall: {bad:#?}");
    }

    /// One board with an item `e` from each PCBWay limit.
    fn seeded_pcbway(e: f64) -> String {
        let mut b = HEADER.to_string();
        b += &seg(10.0, 10.0, 20.0, 10.0, 0.1 + e, "F.Cu", 1);
        b += &seg(30.0, 10.0, 40.0, 10.0, 0.2, "F.Cu", 1);
        b += &seg(30.0, 10.0 + 0.2 + 0.1 + e, 40.0, 10.0 + 0.2 + 0.1 + e, 0.2, "F.Cu", 2);
        b += &via(10.0, 40.0, 1.0, 0.15 + e, 1);
        b += &via(20.0, 40.0, 0.3 + 2.0 * (0.15 + e), 0.3, 1);
        b += &format!("  (gr_text \"T\" (at 10 80) (layer \"F.SilkS\") (effects (font (size {h} {h}) (thickness {t}))))\n", h = 0.8 + e, t = 0.15 + e);
        b += ")\n";
        b
    }

    #[test]
    #[ignore = "needs kicad-cli"]
    fn every_pcbway_rule_fires_on_its_violation_and_not_on_a_near_miss() {
        let rules = fab_rules("pcbway").unwrap();
        let dru = merge_fab_rules(None, &rules);
        let (bad, near) = (drc(&seeded_pcbway(-0.02), &dru), drc(&seeded_pcbway(0.01), &dru));
        for (name, _) in &rules {
            assert!(!fired(&bad, name).is_empty(), "'{name}' did not fire: {bad:#?}");
            assert!(fired(&near, name).is_empty(), "'{name}' fired on a near-miss: {near:#?}");
        }
    }

    #[test]
    fn changing_fab_replaces_the_other_fabs_rules() {
        let jlc = merge_fab_rules(None, &fab_rules("jlcpcb").unwrap());
        let both = merge_fab_rules(Some(&jlc), &fab_rules("pcbway").unwrap());
        let names = managed_rule_names(&both, FAB_PREFIX);
        assert_eq!(names.len(), pcbway_rules().len());
        assert!(names.iter().all(|n| n.starts_with("fab: pcbway ")), "{names:?}");
        assert!(fab_rules("nofab").is_none());
        // The package gate holds the board to PCBWay's floors too, not to its legend sizes.
        assert!(is_fab_floor_rule("fab: pcbway track width") && is_fab_floor_rule("fab: pcbway hole diameter"));
        assert!(!is_fab_floor_rule("fab: pcbway silkscreen text") && !is_fab_floor_rule("fab: nofab track width"));
        assert!(!fab_not_covered("pcbway").is_empty() && fab_not_covered("jlcpcb").is_empty());
    }

    /// Pass 31 (board run #6): vias are held to JLCPCB's via limits (via
    /// hole to track 0.2 mm, via hole to hole 0.2 mm,
    /// `jlcpcb-pcb-capabilities-2026-11`), not to the PTH values. A via
    /// 0.21 mm from a track and 0.21 mm from another via passes; a plated
    /// pad at the same distances still fails the PTH rules.
    #[test]
    #[ignore = "needs kicad-cli"]
    fn vias_get_the_via_limits_and_plated_pads_keep_the_pth_ones() {
        let dru = merge_fab_rules(None, &fab_rules("jlcpcb").unwrap());
        let gap = 0.21;
        let mut b = HEADER.to_string();
        // A bare via hole on In1 (unused pad removed) and a track gap from it.
        b += "  (via (at 50 40) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (remove_unused_layers yes) (keep_end_layers yes) (net 2))\n";
        b += &seg(45.0, 40.0 + 0.15 + gap + 0.1, 55.0, 40.0 + 0.15 + gap + 0.1, 0.2, "In1.Cu", 1);
        // Two vias of different nets, holes gap apart.
        b += &via(30.0, 40.0, 0.45, 0.3, 1);
        b += &via(30.0 + 0.3 + gap, 40.0, 0.45, 0.3, 2);
        let via_board = format!("{b})\n");
        let found = drc(&via_board, &dru);
        for rule in ["fab: jlcpcb track to PTH hole", "fab: jlcpcb pad hole to pad hole", "fab: jlcpcb via hole to pad hole", "fab: jlcpcb via hole to track", "fab: jlcpcb via hole to via hole"] {
            assert!(fired(&found, rule).is_empty(), "'{rule}' fired on a via within JLCPCB's via limits: {found:#?}");
        }
        // Under 0.2 mm the via rules fire. Copper clearance (0.2 by default)
        // would report the bare hole first, so a later rule lowers it here.
        let low = format!("{dru}(rule \"low copper clearance\"\n  (constraint clearance (min 0.1mm)))\n");
        let close = via_board.replace(&format!("{}", 40.0 + 0.15 + gap + 0.1), &format!("{}", 40.0 + 0.15 + 0.18 + 0.1)).replace(&format!("{}", 30.0 + 0.3 + gap), &format!("{}", 30.0 + 0.3 + 0.18));
        let found = drc(&close, &low);
        for rule in ["fab: jlcpcb via hole to track", "fab: jlcpcb via hole to via hole"] {
            assert!(!fired(&found, rule).is_empty(), "'{rule}' must fire at 0.18 mm: {found:#?}");
        }
        // The same distances from a plated pad's hole break the PTH rules.
        let mut p = HEADER.to_string();
        let th = |n: u32, name: &str| format!("(pad \"1\" thru_hole circle (at 0 0) (size 0.6 0.6) (drill 0.3) (layers \"*.Cu\" \"*.Mask\") (remove_unused_layers yes) (keep_end_layers yes) (net {n} \"{name}\"))");
        p += &footprint("P5", 50.0, 40.0, &th(2, "B"));
        p += &seg(45.0, 40.0 + 0.15 + gap + 0.1, 55.0, 40.0 + 0.15 + gap + 0.1, 0.2, "In1.Cu", 1);
        p += &footprint("P6", 30.0, 40.0, &th(1, "A"));
        p += &footprint("P7", 30.0 + 0.3 + gap, 40.0, &th(2, "B"));
        let pad_board = format!("{p})\n");
        let found = drc(&pad_board, &dru);
        for rule in ["fab: jlcpcb track to PTH hole", "fab: jlcpcb pad hole to pad hole"] {
            assert!(!fired(&found, rule).is_empty(), "'{rule}' must still hold plated pads: {found:#?}");
        }
    }

    #[test]
    #[ignore = "needs kicad-cli"]
    fn an_intent_rule_wins_over_the_fab_floor_only_when_written_after_it() {
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.nets.insert("+5V".into(), NetIntent { role: "power".into(), current_a: Some(3.0), ..Default::default() });
        let reqs = requirements_on(&intent, None);
        let intent_rules = dru_rules(&intent, &reqs);
        let fab = fab_rules("jlcpcb").unwrap();
        let board = format!("{HEADER}{}\n)\n", seg(10.0, 10.0, 20.0, 10.0, 0.5, "F.Cu", 3));
        // As written by the tools: fab floors first, intent after.
        let good = merge_dru(Some(&merge_fab_rules(None, &fab)), &intent_rules);
        assert!(!fired(&drc(&board, &good), "intent: width +5V").is_empty(), "the 3 A width rule must flag a 0.5 mm track");
        // The order the review warned about: fab last masks the intent rule.
        let masked = merge_managed_rules(Some(&merge_dru(None, &intent_rules)), &fab.into_iter().collect(), FAB_PREFIX);
        assert!(fired(&drc(&board, &masked), "intent: width +5V").is_empty(), "KiCad's later-rule-wins order changed");
    }

    #[test]
    #[ignore = "needs kicad-cli"]
    fn per_layer_intent_rules_fire_on_their_own_layer_only() {
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.nets.insert("A".into(), NetIntent { role: "signal".into(), impedance_ohm: Some(50.0), ..Default::default() });
        intent.nets.insert("+5V".into(), NetIntent { role: "power".into(), current_a: Some(1.0), ..Default::default() });
        // In1 is the plane; In2 carries signals, so power needs an inner width.
        intent.plane_layers = vec!["In1.Cu".into()];
        let reqs = requirements_on(&intent, None);
        let a = reqs.iter().find(|r| r.net == "A").unwrap();
        let f = a.impedance_widths.iter().find(|w| w.layer == "F.Cu").unwrap();
        let p = reqs.iter().find(|r| r.net == "+5V").unwrap();
        let (outer, inner) = (p.current_width_mm.unwrap(), p.inner_current_width_mm.unwrap());
        let dru = merge_dru(Some(&merge_fab_rules(None, &fab_rules("jlcpcb").unwrap())), &dru_rules(&intent, &reqs));
        // A at 20 µm under its F.Cu minimum; +5V at the outer width on F.Cu
        // (fine) and on In2.Cu (too narrow for an inner layer).
        let board = format!(
            "{HEADER}{}{}{})\n",
            seg(10.0, 10.0, 20.0, 10.0, f.min_mm - 0.02, "F.Cu", 1),
            seg(10.0, 30.0, 20.0, 30.0, outer + 0.01, "F.Cu", 3),
            seg(10.0, 50.0, 20.0, 50.0, outer + 0.01, "In2.Cu", 3),
        );
        let found = drc(&board, &dru);
        assert_eq!(fired(&found, "intent: impedance A F.Cu").len(), 1, "{found:#?}");
        assert!(fired(&found, "intent: width +5V").is_empty(), "outer width is enough on F.Cu: {found:#?}");
        assert_eq!(fired(&found, "intent: width +5V inner").len(), 1, "inner {inner} mm: {found:#?}");
    }

    /// Review B-F3: rules for nets with `"`, `'` and `\` load in KiCad and
    /// fire on their own net (with the fab rules and a sentinel in the file).
    #[test]
    #[ignore = "needs kicad-cli"]
    fn rules_for_nets_with_quotes_and_backslashes_load_and_fire() {
        let nets = ["", "Q\"R", "A'B", "B\\S", "S"];
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        for n in &nets[1..4] {
            intent.nets.insert(n.to_string(), NetIntent { role: "power".into(), current_a: Some(3.0), ..Default::default() });
        }
        let reqs = requirements_on(&intent, None);
        let dru = merge_dru(Some(&merge_fab_rules(None, &fab_rules("jlcpcb").unwrap())), &dru_rules(&intent, &reqs));
        let mut b = String::from("(kicad_pcb (version 20241229) (generator \"konnect-test\") (generator_version \"10.0\")\n  (general (thickness 1.6) (legacy_teardrops no))\n  (paper \"A4\")\n  (layers (0 \"F.Cu\" signal) (31 \"B.Cu\" signal) (44 \"Edge.Cuts\" user))\n  (setup (pad_to_mask_clearance 0))\n");
        for (i, n) in nets.iter().enumerate() {
            b += &format!("  (net {i} \"{}\")\n", dru_string(n));
        }
        b += "  (gr_rect (start 0 0) (end 50 50) (stroke (width 0.1) (type default)) (fill no) (layer \"Edge.Cuts\"))\n";
        for i in 1..nets.len() {
            b += &seg(10.0, 10.0 * i as f64, 30.0, 10.0 * i as f64, 0.3, "F.Cu", i as u32);
        }
        b += ")\n";
        let found = drc(&b, &format!("{dru}(rule \"sentinel\"\n  (condition \"A.NetName == 'S'\")\n  (constraint track_width (min 1000mm)))\n"));
        assert!(!fired(&found, "sentinel").is_empty(), "the file loaded: {found:#?}");
        for n in &nets[1..4] {
            assert_eq!(fired(&found, &format!("intent: width {n}")).len(), 1, "{n}: {found:#?}");
        }
    }

    /// Review B-F3: apply_design_intent runs the same KiCad load proof as
    /// apply_fab_rules; a rules file KiCad would drop is refused, nothing
    /// written (here an existing user rule with an unknown constraint).
    #[tokio::test]
    #[ignore = "needs kicad-cli"]
    async fn apply_design_intent_refuses_a_rules_file_kicad_drops() {
        let dir = tempfile::tempdir().unwrap();
        let pro = dir.path().join("p.kicad_pro");
        std::fs::write(&pro, r#"{"meta": {"filename": "p.kicad_pro", "version": 3}, "board": {"design_settings": {}}}"#).unwrap();
        let bad = "(version 1)\n(rule \"user rule\"\n  (constraint no_such_constraint (min 1mm)))\n";
        std::fs::write(dir.path().join("p.kicad_dru"), bad).unwrap();
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.nets.insert("Q\"R".into(), NetIntent { role: "power".into(), current_a: Some(1.0), ..Default::default() });
        std::fs::write(dir.path().join("p.intent.json"), serde_json::to_string(&intent).unwrap()).unwrap();
        let h = crate::mcp::handler::McpHandler::new(crate::tools::ServerConfig { kicad_cli: kicad_cli(), kicad_binary: String::new(), ipc_address: String::new(), project_dir: None, jlcpcb_db_path: None, auto_load_toolsets: true, eager_toolsets: true }).await.unwrap();
        let call = |id: u64, dry: bool| {
            let h = &h;
            let pro = pro.clone();
            async move { serde_json::to_value(h.handle_message(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "apply_design_intent", "arguments": {"project": pro, "dry_run": dry}}})).await.unwrap()).unwrap() }
        };
        let r = call(1, false).await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert!(r.to_string().contains("does not accept"), "{r}");
        assert_eq!(std::fs::read_to_string(dir.path().join("p.kicad_dru")).unwrap(), bad, "nothing written");
        // With the bad rule gone, the quoted net's rules are proved and written.
        std::fs::write(dir.path().join("p.kicad_dru"), "(version 1)\n").unwrap();
        let r = call(2, false).await;
        assert_ne!(r["result"]["isError"], true, "{r}");
        let body: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["kicad_accepts_rules"], true, "{body}");
        assert!(std::fs::read_to_string(dir.path().join("p.kicad_dru")).unwrap().contains("(rule \"intent: width Q\\\"R\""));
    }

    /// DRC with a `.kicad_pro` beside the board; each violation as
    /// (description, y of its first item), so probes on separate rows can be
    /// told apart.
    fn drc_rows(board: &str, dru: &str, project: &Value) -> Vec<(String, f64)> {
        let _one_at_a_time = KICAD_CLI.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let pcb = dir.path().join("o.kicad_pcb");
        std::fs::write(&pcb, board).unwrap();
        std::fs::write(dir.path().join("o.kicad_dru"), dru).unwrap();
        std::fs::write(dir.path().join("o.kicad_pro"), project.to_string()).unwrap();
        let out = dir.path().join("o.json");
        let run = std::process::Command::new(kicad_cli())
            .args(["pcb", "drc", "--format", "json", "--units", "mm", "-o"])
            .arg(&out)
            .arg(&pcb)
            .output()
            .expect("kicad-cli");
        assert!(out.exists(), "kicad-cli wrote no report: {}", String::from_utf8_lossy(&run.stderr));
        let report: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        report["violations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == "clearance")
            .map(|v| (v["description"].as_str().unwrap_or("").to_string(), v["items"][0]["pos"]["y"].as_f64().unwrap_or(f64::NAN)))
            .collect()
    }

    /// Review H-M3, by KiCad 10.0.8's kicad-cli: the fab floors are written
    /// `(severity error)`, so two via holes 0.15 mm apart are an error under
    /// a project that keeps KiCad's default `hole_to_hole: warning`; the
    /// silkscreen rules keep KiCad's severity.
    #[test]
    #[ignore = "needs kicad-cli"]
    fn fab_floors_are_errors_whatever_the_project_severity() {
        let rules = fab_rules("jlcpcb").unwrap();
        for (name, text) in &rules {
            let silk = name.contains("silkscreen");
            assert_eq!(text.contains("(severity error)"), !silk, "{text}");
            assert_eq!(is_fab_floor_rule(name), !silk, "{name}");
        }
        assert!(!is_fab_floor_rule("fab: jlcpcb no such rule") && !is_fab_floor_rule("custom: x"));
        let dru = merge_fab_rules(None, &rules);
        let project = json!({"board": {"design_settings": {"rules": {}, "rule_severities": {"hole_to_hole": "warning"}}}, "meta": {"filename": "o.kicad_pro", "version": 3}});
        let mut b = String::from("(kicad_pcb (version 20241229) (generator \"konnect-test\") (generator_version \"10.0\")\n  (general (thickness 1.6) (legacy_teardrops no))\n  (paper \"A4\")\n  (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user))\n  (setup (pad_to_mask_clearance 0))\n  (net 0 \"\")\n  (net 1 \"A\")\n");
        b += "  (gr_rect (start 0 0) (end 20 20) (stroke (width 0.1) (type default)) (fill no) (layer \"Edge.Cuts\"))\n";
        b += &(via(10.0, 10.0, 0.45, 0.3, 1) + &via(10.45, 10.0, 0.45, 0.3, 1));
        b += ")\n";
        let _one_at_a_time = KICAD_CLI.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let pcb = dir.path().join("o.kicad_pcb");
        std::fs::write(&pcb, &b).unwrap();
        std::fs::write(dir.path().join("o.kicad_dru"), &dru).unwrap();
        std::fs::write(dir.path().join("o.kicad_pro"), project.to_string()).unwrap();
        let out = dir.path().join("o.json");
        std::process::Command::new(kicad_cli()).args(["pcb", "drc", "--format", "json", "--severity-all", "--units", "mm", "-o"]).arg(&out).arg(&pcb).output().expect("kicad-cli");
        let report: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let holes: Vec<&Value> = report["violations"].as_array().unwrap().iter().filter(|v| v["type"] == "hole_to_hole").collect();
        assert!(!holes.is_empty(), "{report:#}");
        for v in holes {
            assert_eq!(v["severity"], "error", "{v}");
            assert!(v["description"].as_str().unwrap().contains("rule 'fab: jlcpcb via hole to via hole'"), "{v}");
        }
    }

    /// Review B-F2: the fab clearance limits are floors. KiCad still checks
    /// every net class's own clearance (a: HV 1.0 mm, b: Default 0.2 mm on
    /// outer tracks, pads and vias), the fab floor still catches a gap a
    /// looser class would allow (c), and intent and custom rules still
    /// override as documented (d: the intent clearance governs its net; a
    /// custom rule that also gives physical_clearance goes below the floor).
    #[test]
    #[ignore = "needs kicad-cli"]
    fn fab_floors_keep_net_class_clearances() {
        let class = |name: &str, clearance: f64, priority: i64| json!({"name": name, "clearance": clearance, "track_width": 0.2, "via_diameter": 0.6, "via_drill": 0.3, "priority": priority, "diff_pair_gap": 0.25, "diff_pair_width": 0.2, "diff_pair_via_gap": 0.25, "bus_width": 12, "line_style": 0, "microvia_diameter": 0.3, "microvia_drill": 0.1, "pcb_color": "rgba(0, 0, 0, 0.000)", "schematic_color": "rgba(0, 0, 0, 0.000)", "wire_width": 6, "tuning_profile": ""});
        let mut project = json!({
            "board": {"design_settings": {"rules": {}}},
            "meta": {"filename": "o.kicad_pro", "version": 3},
            "net_settings": {"classes": [class("Default", 0.2, 2147483647), class("HV", 1.0, 0), class("LOW", 0.1, 1)],
                "meta": {"version": 5}, "net_colors": {}, "netclass_assignments": {},
                "netclass_patterns": [{"netclass": "HV", "pattern": "HV*"}, {"netclass": "LOW", "pattern": "LOW*"}]}
        });
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.nets.insert("I".into(), NetIntent { role: "signal".into(), clearance_mm: Some(0.5), ..Default::default() });
        let reqs = requirements_on(&intent, None);
        merge_netclasses(&mut project, &intent, &reqs).unwrap();
        let custom = vec![CustomRule {
            name: "C below the floor".into(),
            body: "(condition \"A.NetName == 'C'\")\n  (constraint clearance (min 0.05mm))\n  (constraint physical_clearance (min 0.05mm))".into(),
            source: "test".into(),
            prefix: CUSTOM_PREFIX,
        }];
        let dru = merge_custom_rules(&merge_dru(Some(&merge_fab_rules(None, &fab_rules("jlcpcb").unwrap())), &dru_rules(&intent, &reqs)), &custom, false);
        let nets = ["", "A", "B", "HV1", "LOW1", "LOW2", "I", "C", "HV2", "D1", "D2", "S"];
        let id = |n: &str| nets.iter().position(|x| *x == n).unwrap();
        let t = |net: &str, y: f64, layer: &str| seg(10.0, y, 30.0, y, 0.2, layer, id(net) as u32);
        let mut b = String::from("(kicad_pcb (version 20241229) (generator \"konnect-test\") (generator_version \"10.0\")\n  (general (thickness 1.6) (legacy_teardrops no))\n  (paper \"A4\")\n  (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user) (1 \"F.Mask\" user))\n  (setup (pad_to_mask_clearance 0))\n");
        for (i, n) in nets.iter().enumerate() {
            b += &format!("  (net {i} \"{n}\")\n");
        }
        b += "  (gr_rect (start 0 0) (end 50 100) (stroke (width 0.1) (type default)) (fill no) (layer \"Edge.Cuts\"))\n";
        // Rows 10 mm apart; centre spacing = 0.2 mm track + gap.
        b += &(t("HV1", 10.0, "F.Cu") + &t("A", 10.5, "F.Cu")); // (a) gap 0.30 < HV 1.0
        b += &(t("A", 20.0, "F.Cu") + &t("B", 20.35, "F.Cu")); // (b) gap 0.15 < Default 0.2
        b += &(t("LOW1", 30.0, "F.Cu") + &t("LOW2", 30.31, "F.Cu")); // (c) gap 0.11 < fab 0.127, > LOW 0.1
        b += &(t("I", 40.0, "F.Cu") + &t("B", 40.6, "F.Cu")); // (d) gap 0.40 < intent 0.5
        b += &(t("C", 50.0, "F.Cu") + &t("B", 50.3, "F.Cu")); // (d) gap 0.10: the custom rule allows it
        b += &footprint("U1", 20.0, 60.0, &format!("(pad \"1\" smd rect (at 0 0) (size 1 1) (layers \"F.Cu\" \"F.Mask\") (net {} \"HV2\"))", id("HV2")));
        b += &t("A", 61.1, "F.Cu"); // (a) pad gap 0.50 < HV 1.0
        b += &(via(20.0, 70.0, 0.6, 0.3, id("D1") as u32) + &via(20.75, 70.0, 0.6, 0.3, id("D2") as u32)); // (b) vias gap 0.15
        b += &(t("S", 80.0, "F.Cu") + &seg(20.0, 80.0, 20.0, 83.0, 0.2, "F.Cu", id("S") as u32)); // one net: nothing
        b += &(t("I", 90.0, "F.Cu") + &t("HV1", 90.9, "F.Cu")); // (e) gap 0.70: over intent 0.5, under HV 1.0
        b += ")\n";
        let found = drc_rows(&b, &dru, &project);
        let at = |y: f64| -> Vec<&String> { found.iter().filter(|(_, fy)| (fy - y).abs() < 4.0).map(|(d, _)| d).collect() };
        let has = |y: f64, needle: &str| at(y).iter().any(|d| d.contains(needle));
        assert!(has(10.0, "netclass 'HV'"), "(a) HV 1.0 mm between tracks: {:?}", at(10.0));
        assert!(has(60.0, "netclass 'HV'"), "(a) HV 1.0 mm pad to track: {:?}", at(60.0));
        assert!(has(20.0, "netclass 'Default'"), "(b) Default 0.2 mm between outer tracks: {:?}", at(20.0));
        // Through vias meet on all four layers; the old outer-layer fab rule
        // left only the two inner ones to the class.
        assert_eq!(at(70.0).iter().filter(|d| d.contains("netclass 'Default'")).count(), 4, "(b) Default 0.2 mm between vias on every layer: {:?}", at(70.0));
        assert!(has(30.0, "rule 'fab: jlcpcb track spacing, outer'"), "(c) the fab floor under a looser class: {:?}", at(30.0));
        // Round 2a: the intent clearance lives in the `intent_I` class only;
        // there is no `intent: clearance` rule to replace the other net's
        // class clearance (e).
        assert!(has(40.0, "netclass 'intent_I'"), "(d) the intent clearance: {:?}", at(40.0));
        assert!(!dru.contains("intent: clearance"), "{dru}");
        assert!(has(90.0, "netclass 'HV'"), "(e) HV 1.0 mm still applies next to an intent net: {:?}", at(90.0));
        assert!(at(50.0).is_empty(), "(d) the custom rule overrides class and floor: {:?}", at(50.0));
        assert!(at(80.0).is_empty(), "one net touching itself: {:?}", at(80.0));
    }
}

#[cfg(test)]
mod default_tests {
    use super::*;

    fn pair(standard: Option<&str>, skew: Option<f64>, rise: Option<f64>) -> DesignIntent {
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        for (net, other) in [("D_P", "D_N"), ("D_N", "D_P")] {
            intent.nets.insert(
                net.into(),
                NetIntent { role: "diff_pair".into(), pair: Some(other.into()), standard: standard.map(str::to_string), max_skew_mm: skew, rise_time_ns: rise, ..Default::default() },
            );
        }
        intent
    }

    fn req(intent: &DesignIntent, net: &str) -> NetRequirement {
        requirements(intent).into_iter().find(|r| r.net == net).unwrap()
    }

    #[test]
    fn a_standard_fills_impedance_skew_and_length_with_cited_sources() {
        let i = pair(Some("ethernet_100base_tx"), None, None);
        assert!(i.validate().is_ok());
        let r = req(&i, "D_P");
        assert_eq!(r.effective.impedance_ohm, Some(100.0));
        assert_eq!(r.max_skew_mm, Some(1.27), "TI SNLA387: 50 mil");
        assert_eq!(r.max_length_mm, Some(50.8), "TI SNLA387: 2 in");
        assert!(r.sources["max_skew_mm"].contains("SNLA387"), "{:?}", r.sources);
        assert!(r.sources["impedance_ohm"].contains("SNLA387"));
        let usb = req(&pair(Some("usb2_hs"), None, None), "D_P");
        assert_eq!((usb.effective.impedance_ohm, usb.max_skew_mm), (Some(90.0), Some(1.27)));
        assert!(usb.sources["max_skew_mm"].contains("SPRAAR7J"));
        // The published 50 mil is tighter than 10 % of 500 ps (≈ 8 mm).
        assert!(usb.sources["max_skew_mm"].contains("tighter than the edge-rate bound"), "{}", usb.sources["max_skew_mm"]);
        assert_eq!(req(&pair(Some("ethernet_1000base_t"), None, None), "D_P").max_skew_mm, Some(0.508));
    }

    #[test]
    fn explicit_user_values_override_every_default() {
        let mut i = pair(Some("ethernet_100base_tx"), Some(12.0), None);
        for n in i.nets.values_mut() {
            n.impedance_ohm = Some(95.0);
            n.max_length_mm = Some(30.0);
        }
        let r = req(&i, "D_N");
        assert_eq!((r.max_skew_mm, r.max_length_mm, r.effective.impedance_ohm), (Some(12.0), Some(30.0), Some(95.0)));
        for f in ["max_skew_mm", "max_length_mm", "impedance_ohm"] {
            assert_eq!(r.sources[f], "user", "{f}");
        }
        // The unset tolerance still comes from the standard.
        assert_eq!(r.effective.impedance_tolerance_pct, Some(10.0));
    }

    #[test]
    fn a_pair_without_a_standard_gets_skew_from_its_edge_rate_and_the_stackup_velocity() {
        // 1 ns edge, 10 % → 100 ps; default 4-layer stack: F.Cu microstrip
        // over In1. Length = 100 ps / delay(ps/mm) from the line model.
        let i = pair(None, None, Some(1.0));
        let (layers, planes, _) = stack_and_planes(&i, None);
        let delay = layers.model("F.Cu", &planes).unwrap().per_mm(0.2).delay_ps_per_mm;
        // FR-4 (εr 4.4) microstrip, w/h ≈ 1: εeff ≈ 2.9–3.5 → 5.7–6.2 ps/mm
        // (≈ 145–158 ps/in, the usual "≈150 ps/in outer layer" figure).
        assert!((5.6..6.3).contains(&delay), "{delay}");
        let r = req(&i, "D_P");
        assert!((r.max_skew_mm.unwrap() - r3(100.0 / delay)).abs() < 1e-9, "{:?}", r.max_skew_mm);
        assert!(r.sources["max_skew_mm"].contains("edge-rate bound"));
        // Nothing to go on: no limit, and a warning says so.
        let none = req(&pair(None, None, None), "D_P");
        assert_eq!(none.max_skew_mm, None);
        assert!(none.warnings.iter().any(|w| w.contains("no skew limit")));
    }

    #[test]
    fn standards_are_validated_against_the_role() {
        let mut i = pair(Some("rmii"), None, None);
        assert!(i.validate().is_err(), "rmii is single-ended");
        i = DesignIntent { schema: 1, ..Default::default() };
        i.nets.insert("RXD0".into(), NetIntent { role: "signal".into(), standard: Some("rmii".into()), ..Default::default() });
        assert!(i.validate().is_ok());
        assert_eq!(req(&i, "RXD0").max_length_mm, Some(152.4));
        i.nets.get_mut("RXD0").unwrap().standard = Some("usb2_hs".into());
        assert!(i.validate().is_err());
        i.nets.get_mut("RXD0").unwrap().standard = Some("hdmi".into());
        assert!(i.validate().is_err());
    }

    #[test]
    fn power_rise_defaults_to_10c_and_a_power_net_without_current_is_flagged() {
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.nets.insert("+5V".into(), NetIntent { role: "power".into(), current_a: Some(1.5), ..Default::default() });
        i.nets.insert("+3V3".into(), NetIntent { role: "power".into(), ..Default::default() });
        let r = req(&i, "+5V");
        assert_eq!(r.effective.max_temp_rise_c, Some(10.0));
        assert!(r.sources["max_temp_rise_c"].contains("10 °C"));
        // IPC-2152 external 1 oz, 1.5 A, 10 °C: ≈ 0.56 mm (Brooks & Adam).
        assert!((0.53..0.60).contains(&r.current_width_mm.unwrap()), "{:?}", r.current_width_mm);
        assert!(req(&i, "+3V3").warnings.iter().any(|w| w.contains("without current_a")));
    }

    #[test]
    fn tie_kinds_give_budgets_and_placement_defaults_and_user_values_win() {
        let intent = DesignIntent { schema: 1, ..Default::default() };
        let (layers, planes, _) = stack_and_planes(&intent, None);
        let tie = |kind: &str| Tie { part: "Y1".into(), to: "U1".into(), kind: Some(kind.into()), ..Default::default() };
        let x = tie_limits(&tie("crystal"), &layers, &planes);
        assert_eq!(x.budget, Some(TieBudget::CapacitancePf(CRYSTAL_TRACE_PF)));
        // The length guide is flat, not the budget turned into millimetres.
        assert_eq!((x.max_path_mm, x.max_vias, x.max_mm), (Some(6.0), Some(0), Some(6.0)));
        assert!(x.sources["budget_pf"].contains("AVR186"));
        assert!(x.sources["max_path_mm"].contains("Konnect judgement"));
        let v = tie_limits(&tie("core_regulator_cap"), &layers, &planes);
        assert_eq!(v.budget, Some(TieBudget::LoopInductanceNh(CORE_REG_LOOP_NH)));
        // No length proxy: the loop inductance is compared directly.
        assert_eq!((v.max_path_mm, v.max_vias, v.max_mm, v.unmodelled_path_mm), (None, Some(1), Some(2.5), Some(3.0)));
        let d = tie_limits(&tie("decoupling"), &layers, &planes);
        assert_eq!(d.budget, Some(TieBudget::LoopInductanceNh(DECOUPLING_LOOP_NH)));
        assert_eq!((d.max_mm, d.unmodelled_path_mm), (Some(2.5), Some(6.0)));
        assert!(d.sources["max_mm"].contains("Konnect judgement"));
        assert!(d.sources["budget_nh"].contains("xilinx-ug483-7series-pcb"));
        // Explicit values override the kind.
        let user = Tie { max_mm: Some(2.5), max_path_mm: Some(9.0), max_vias: Some(3), ..tie("crystal") };
        let u = tie_limits(&user, &layers, &planes);
        assert_eq!((u.max_mm, u.max_path_mm, u.max_vias), (Some(2.5), Some(9.0), Some(3)));
        assert!(["max_mm", "max_path_mm", "max_vias"].iter().all(|k| u.sources[*k] == "user"));
        // A tie with only a path limit is placed within it.
        let plain = Tie { part: "R1".into(), to: "U1".into(), max_path_mm: Some(4.0), ..Default::default() };
        assert_eq!(tie_limits(&plain, &layers, &planes).max_mm, Some(4.0));
        // Review D2: a plane 1.5 mm away gives a small C′, and the 0.5 pF
        // alone would allow about 12 mm; the guide still says 6.
        let two = LayerStack::from_intent(Stackup::default(), &["F.Cu".to_string(), "B.Cu".to_string()], 1.6);
        let far: BTreeSet<String> = ["B.Cu".to_string()].into();
        assert!(CRYSTAL_TRACE_PF / two.model("F.Cu", &far).unwrap().per_mm(0.2).c_pf_per_mm > 10.0);
        assert_eq!(tie_limits(&tie("crystal"), &two, &far).max_path_mm, Some(6.0));
        // Review B2: nothing resolves → no limit at all, not an infinite one.
        let none = Tie { part: "C1".into(), to: "U1".into(), kind: Some("ferrite".into()), ..Default::default() };
        let n = tie_limits(&none, &layers, &planes);
        assert_eq!((n.max_mm, n.max_path_mm, n.budget), (None, None, None));
        // A plain tie needs a limit; a kind supplies one.
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.ties.push(Tie { part: "C1".into(), to: "U1".into(), ..Default::default() });
        assert!(i.validate().is_err());
        i.ties[0].kind = Some("decoupling".into());
        assert!(i.validate().is_ok());
        i.ties[0].kind = Some("ferrite".into());
        assert!(i.validate().is_err());
    }

    #[test]
    fn a_crystal_tie_fails_placement_beyond_its_derived_limit() {
        let board = konnect_sexp::parse_sexp(
            "(kicad_pcb (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
              (zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50))))
              (footprint \"U\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"U1\")
                (pad \"5\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"XI\")))
              (footprint \"Y\" (layer \"F.Cu\") (at 19 10) (property \"Reference\" \"Y1\")
                (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"XI\"))))",
        )
        .unwrap();
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.ties.push(Tie { part: "Y1".into(), to: "U1".into(), pin: Some("5".into()), kind: Some("crystal".into()), ..Default::default() });
        let checks = check_board(&board, &i);
        let tie = checks.iter().find(|c| c.kind == "tie").unwrap();
        assert_eq!(tie.status, "fail", "8.5 mm apart: {tie:?}");
        assert!(tie.required["sources"]["max_mm"].as_str().unwrap().contains("crystal length guide"));
        assert_eq!(checks.iter().find(|c| c.kind == "tie_path").unwrap().status, "unverified");
    }
}

/// The routed path of a tie: shortest track + via path from the tied part's
/// pad to the pin on their shared net, with its vias and L/C estimate.
#[cfg(test)]
mod tie_path_tests {
    use super::*;

    /// Four layers, In1/In2 ground planes; U1.5 on F.Cu at (10, 10) on XI.
    fn checks(kind: &str, extra: &str) -> Vec<Check> {
        let board = konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
              (zone (net \"GND\") (layers \"In1.Cu\" \"In2.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50))))
              (footprint \"U\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"U1\")
                (pad \"5\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"XI\")))
              {extra})"
        ))
        .unwrap();
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.ties.push(Tie { part: "Y1".into(), to: "U1".into(), pin: Some("5".into()), kind: Some(kind.into()), ..Default::default() });
        check_board(&board, &i)
    }

    fn path(kind: &str, extra: &str) -> Check {
        checks(kind, extra).into_iter().find(|c| c.kind == "tie_path").unwrap()
    }

    const Y1_TOP: &str = "(footprint \"Y\" (layer \"F.Cu\") (at 14 10) (property \"Reference\" \"Y1\")
        (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"XI\")) (pad \"2\" smd rect (at 2 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"XO\")))";
    const Y1_BOTTOM: &str = "(footprint \"Y\" (layer \"B.Cu\") (at 13 10) (property \"Reference\" \"Y1\")
        (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"B.Cu\") (net \"XI\")))";

    fn seg(layer: &str, w: f64, (x1, y1): (f64, f64), (x2, y2): (f64, f64)) -> String {
        format!("(segment (start {x1} {y1}) (end {x2} {y2}) (width {w}) (layer \"{layer}\") (net \"XI\"))")
    }

    #[test]
    fn a_direct_trace_passes_with_its_length_and_capacitance() {
        let c = path("crystal", &format!("{Y1_TOP} {}", seg("F.Cu", 0.2, (10.0, 10.0), (14.0, 10.0))));
        assert_eq!(c.status, "pass", "{c:?}");
        assert_eq!(c.measured["path_mm"], json!(4.0));
        assert_eq!(c.measured["vias"], json!(0));
        assert_eq!((c.measured["from_pad"].as_str(), c.measured["to_pad"].as_str()), (Some("Y1.1"), Some("U1.5")));
        // Σ C′·len on the outer microstrip at 0.2 mm.
        let intent = DesignIntent { schema: 1, ..Default::default() };
        let (layers, _, _) = stack_and_planes(&intent, None);
        let planes: BTreeSet<String> = ["In1.Cu".to_string(), "In2.Cu".to_string()].into();
        let pm = layers.model("F.Cu", &planes).unwrap().per_mm(0.2);
        let pf = c.measured["est_capacitance_pf"].as_f64().unwrap();
        let nh = c.measured["est_inductance_nh"].as_f64().unwrap();
        assert!((pf - 4.0 * pm.c_pf_per_mm).abs() < 0.01, "{pf} vs {}", 4.0 * pm.c_pf_per_mm);
        assert!((nh - 4.0 * pm.l_nh_per_mm).abs() < 0.01, "{nh}");
        assert!(c.required["sources"]["budget_pf"].as_str().unwrap().contains("AVR186"));
        assert_eq!(c.required["budget_pf"], json!(0.5));
    }

    #[test]
    fn a_detour_fails_on_length_and_the_shortest_branch_counts() {
        let detour = [seg("F.Cu", 0.2, (10.0, 10.0), (10.0, 20.0)), seg("F.Cu", 0.2, (10.0, 20.0), (14.0, 20.0)), seg("F.Cu", 0.2, (14.0, 20.0), (14.0, 10.0))].join(" ");
        let c = path("crystal", &format!("{Y1_TOP} {detour}"));
        assert_eq!(c.status, "fail", "{c:?}");
        assert_eq!(c.measured["path_mm"], json!(24.0));
        assert!(c.detail.contains("exceeds"), "{}", c.detail);
        // A tee straight across makes the short path win, but the detour
        // left beside it still loads the node: 28 mm of track is far over
        // the 0.5 pF (review 3 #2).
        let c = path("crystal", &format!("{Y1_TOP} {detour} {}", seg("F.Cu", 0.2, (10.0, 10.0), (14.0, 10.0))));
        assert_eq!((c.status, c.measured["path_mm"].clone()), ("fail", json!(4.0)), "{c:?}");
        assert!(c.detail.contains("on the whole node (28 mm of track"), "{}", c.detail);
        // The tee alone passes.
        let c = path("crystal", &format!("{Y1_TOP} {}", seg("F.Cu", 0.2, (10.0, 10.0), (14.0, 10.0))));
        assert_eq!((c.status, c.measured["path_mm"].clone()), ("pass", json!(4.0)), "{c:?}");
    }

    #[test]
    fn a_path_through_a_via_to_the_bottom_counts_the_via() {
        let routed = format!(
            "{Y1_BOTTOM} {} {} (via (at 12 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"XI\"))",
            seg("F.Cu", 0.3, (10.0, 10.0), (12.0, 10.0)),
            seg("B.Cu", 0.3, (12.0, 10.0), (13.0, 10.0))
        );
        // A crystal allows no via.
        let c = path("crystal", &routed);
        assert_eq!(c.status, "fail", "{c:?}");
        assert_eq!((c.measured["path_mm"].clone(), c.measured["vias"].clone()), (json!(3.0), json!(1)));
        // Layers in path order, from the tied part to the pin.
        assert_eq!(c.measured["layers"], json!(["B.Cu", "F.Cu"]));
        assert!(c.detail.contains("1 vias > 0"), "{}", c.detail);
        // A decoupling capacitor allows one.
        assert_eq!(path("decoupling", &routed).status, "pass");
        // A bottom pad sitting on the via: no bottom track, but B.Cu is on the path.
        let on_via = format!(
            "{} {} (via (at 12 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"XI\"))",
            Y1_BOTTOM.replace("(at 13 10)", "(at 12 10)"),
            seg("F.Cu", 0.3, (10.0, 10.0), (12.0, 10.0))
        );
        let c = path("decoupling", &on_via);
        assert_eq!((c.status, c.measured["path_mm"].clone(), c.measured["vias"].clone()), ("pass", json!(2.0), json!(1)), "{c:?}");
        assert_eq!(c.measured["layers"], json!(["B.Cu", "F.Cu"]));
        // Without the via the bottom track does not connect.
        let unjoined = format!("{Y1_BOTTOM} {} {}", seg("F.Cu", 0.3, (10.0, 10.0), (12.0, 10.0)), seg("B.Cu", 0.3, (12.0, 10.0), (13.0, 10.0)));
        assert_eq!(path("decoupling", &unjoined).status, "unverified");
    }

    #[test]
    fn an_unrouted_or_zone_carried_tie_is_unverified_with_the_reason() {
        let c = path("crystal", Y1_TOP);
        assert_eq!(c.status, "unverified");
        assert!(c.detail.contains("not routed"), "{}", c.detail);
        let zone = "(zone (net \"XI\") (layers \"F.Cu\") (polygon (pts (xy 9 9) (xy 15 9) (xy 15 11) (xy 9 11))))";
        let c = path("crystal", &format!("{Y1_TOP} {zone}"));
        assert_eq!(c.status, "unverified");
        assert!(c.detail.contains("zone"), "{}", c.detail);
        // A routed path under the limit passes even when a zone is present.
        let c = path("crystal", &format!("{Y1_TOP} {zone} {}", seg("F.Cu", 0.2, (10.0, 10.0), (14.0, 10.0))));
        assert_eq!(c.status, "pass", "{c:?}");
    }
}

/// Review fixes: pair-level fields on one net only, conservative edge-rate
/// velocity, stack-up basis of get/set, more tie-path and drop shapes.
#[cfg(test)]
mod review_tests {
    use super::*;

    fn half_pair(p: NetIntent) -> DesignIntent {
        // Metadata on the P net only; the N net sorts first.
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.nets.insert("ETH_TX_P".into(), NetIntent { role: "diff_pair".into(), pair: Some("ETH_TX_N".into()), ..p });
        i.nets.insert("ETH_TX_N".into(), NetIntent { role: "diff_pair".into(), pair: Some("ETH_TX_P".into()), ..Default::default() });
        i
    }

    #[test]
    fn a_standard_on_one_half_of_a_pair_applies_to_both_and_to_the_pair_rule() {
        let i = half_pair(NetIntent { standard: Some("ethernet_100base_tx".into()), ..Default::default() });
        assert!(i.validate().is_ok());
        let reqs = requirements(&i);
        let (p, n) = (reqs.iter().find(|r| r.net == "ETH_TX_P").unwrap(), reqs.iter().find(|r| r.net == "ETH_TX_N").unwrap());
        assert_eq!((n.max_skew_mm, n.effective.impedance_ohm), (Some(1.27), Some(100.0)));
        assert_eq!((p.max_skew_mm, p.effective.impedance_ohm, p.max_length_mm), (n.max_skew_mm, n.effective.impedance_ohm, n.max_length_mm));
        assert!(n.sources["standard"].contains("pair partner ETH_TX_P"), "{:?}", n.sources);
        assert!(n.sources["max_skew_mm"].contains("SNLA387"), "the standard's citation is kept");
        let rules = dru_rules(&i, &reqs);
        let pair = &rules["intent: pair ETH_TX_N/ETH_TX_P"];
        assert!(pair.contains("(constraint skew (max 1.27mm))"), "{pair}");
        assert!(rules.keys().any(|k| k.starts_with("intent: impedance ETH_TX_N/ETH_TX_P")), "{:?}", rules.keys());
        // A rise time or a skew on one half only is shared the same way.
        let r = requirements(&half_pair(NetIntent { rise_time_ns: Some(1.0), ..Default::default() }));
        assert_eq!(r[0].max_skew_mm, r[1].max_skew_mm);
        assert!(r[0].max_skew_mm.is_some());
        let r = requirements(&half_pair(NetIntent { max_skew_mm: Some(2.0), ..Default::default() }));
        assert_eq!((r[0].max_skew_mm, r[1].max_skew_mm), (Some(2.0), Some(2.0)));
        assert!(r.iter().find(|r| r.net == "ETH_TX_N").unwrap().sources["max_skew_mm"].contains("pair partner"));
    }

    #[test]
    fn conflicting_pair_values_are_refused() {
        let mut i = half_pair(NetIntent { rise_time_ns: Some(1.0), ..Default::default() });
        i.nets.get_mut("ETH_TX_N").unwrap().rise_time_ns = Some(2.0);
        assert!(i.validate().unwrap_err().contains("rise_time_ns"));
        let mut i = half_pair(NetIntent { standard: Some("usb2_fs".into()), ..Default::default() });
        i.nets.get_mut("ETH_TX_N").unwrap().standard = Some("usb2_hs".into());
        assert!(i.validate().is_err());
    }

    #[test]
    fn the_edge_rate_skew_uses_the_slowest_routable_layer() {
        // Planes on In1 and B.Cu: In2 is a stripline between them, slower
        // than the F.Cu microstrip, so it sets the (tighter) bound.
        let mut i = half_pair(NetIntent { rise_time_ns: Some(1.0), ..Default::default() });
        i.plane_layers = vec!["In1.Cu".into(), "B.Cu".into()];
        let (layers, planes, _) = stack_and_planes(&i, None);
        let strip = layers.model("In2.Cu", &planes).unwrap().per_mm(0.2).delay_ps_per_mm;
        let micro = layers.model("F.Cu", &planes).unwrap().per_mm(0.2).delay_ps_per_mm;
        assert!(strip > micro);
        let r = &requirements(&i)[0];
        assert!((r.max_skew_mm.unwrap() - r3(100.0 / strip)).abs() < 1e-9, "{:?} vs {}", r.max_skew_mm, 100.0 / strip);
        assert!(r.sources["max_skew_mm"].contains("In2.Cu"), "{}", r.sources["max_skew_mm"]);
    }

    #[test]
    fn get_design_intent_resolves_against_the_saved_board() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.kicad_pro"), "{}").unwrap();
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.ties.push(Tie { part: "Y1".into(), to: "U1".into(), kind: Some("crystal".into()), ..Default::default() });
        std::fs::write(dir.path().join("b.intent.json"), serde_json::to_string(&i).unwrap()).unwrap();
        let get = |dir: &Path| -> Value {
            let res = handle_get_design_intent(&json!({"project": dir.join("b.kicad_pro")})).unwrap();
            let crate::mcp::protocol::ToolContent::Text { text } = &res.content[0] else { panic!() };
            serde_json::from_str(text).unwrap()
        };
        let assumed = get(dir.path());
        assert!(assumed["stackup_basis"].as_str().unwrap().contains("assumed default stack-up"), "{}", assumed["stackup_basis"]);
        // A 2-layer board with a bottom ground pour: 1.6 mm to the plane, so
        // C′ is far lower and the crystal path limit far longer.
        std::fs::write(
            dir.path().join("b.kicad_pcb"),
            "(kicad_pcb (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))
               (zone (net \"GND\") (layers \"B.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50)))))",
        )
        .unwrap();
        let mut with_plane = i.clone();
        with_plane.plane_layers = vec!["B.Cu".into()];
        std::fs::write(dir.path().join("b.intent.json"), serde_json::to_string(&with_plane).unwrap()).unwrap();
        let real = get(dir.path());
        assert!(real["stackup_basis"].as_str().unwrap().contains("saved board file"), "{}", real["stackup_basis"]);
        // The budget's length equivalent follows the stack-up that was read;
        // the length guide does not.
        let equivalent = |v: &Value| -> f64 {
            let text = v["tie_requirements"][0]["sources"]["budget_pf"].as_str().unwrap().to_string();
            text.split("≈ ").nth(1).and_then(|t| t.split(" mm").next()).and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{text}"))
        };
        let (a, r) = (equivalent(&assumed), equivalent(&real));
        assert!(r > 1.5 * a, "2-layer {r} mm vs assumed 4-layer {a} mm");
        assert_eq!((assumed["tie_requirements"][0]["max_path_mm"].clone(), real["tie_requirements"][0]["max_path_mm"].clone()), (json!(6.0), json!(6.0)));
    }

    fn tie_board(extra: &str, tie: Tie) -> Check {
        let board = konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
              (zone (net \"GND\") (layers \"In1.Cu\" \"In2.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50))))
              {extra})"
        ))
        .unwrap();
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.ties.push(tie);
        check_board(&board, &i).into_iter().find(|c| c.kind == "tie_path").unwrap()
    }

    #[test]
    fn a_tie_without_a_pin_must_meet_the_limit_on_every_shared_net() {
        let extra = "(footprint \"J\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"J1\")
              (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"A\")) (pad \"2\" smd rect (at 0 5) (size 0.5 0.5) (layers \"F.Cu\") (net \"B\")))
            (footprint \"U\" (layer \"F.Cu\") (at 18 10) (property \"Reference\" \"U2\")
              (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"F.Cu\") (net \"A\")) (pad \"2\" smd rect (at -5 5) (size 0.5 0.5) (layers \"F.Cu\") (net \"B\")))
            (segment (start 10 10) (end 18 10) (width 0.2) (layer \"F.Cu\") (net \"A\"))
            (segment (start 10 15) (end 13 15) (width 0.2) (layer \"F.Cu\") (net \"B\"))";
        // Review B1: the 8 mm leg on A fails the tie; the 3 mm leg on B does
        // not rescue it. The top-level fields describe the failing leg.
        let c = tie_board(extra, Tie { part: "U2".into(), to: "J1".into(), max_path_mm: Some(5.0), ..Default::default() });
        assert_eq!(c.status, "fail", "{c:?}");
        assert_eq!((c.measured["net"].as_str(), c.measured["path_mm"].clone()), (Some("A"), json!(8.0)));
        let legs: Vec<(&str, &str)> = c.measured["legs"].as_array().unwrap().iter().map(|l| (l["net"].as_str().unwrap(), l["status"].as_str().unwrap())).collect();
        assert_eq!(legs, vec![("A", "fail"), ("B", "pass")]);
        assert!(c.detail.contains("A: path 8 mm > 5 mm"), "{}", c.detail);
        // With room for both, it passes and reports the longer leg.
        let c = tie_board(extra, Tie { part: "U2".into(), to: "J1".into(), max_path_mm: Some(9.0), ..Default::default() });
        assert_eq!((c.status, c.measured["net"].as_str()), ("pass", Some("A")), "{c:?}");
    }

    #[test]
    fn a_through_hole_pin_joins_a_bottom_track_without_a_via() {
        let extra = "(footprint \"U\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"U1\")
              (pad \"5\" thru_hole circle (at 0 0) (size 1.6 1.6) (drill 0.8) (layers \"*.Cu\") (net \"XI\")))
            (footprint \"Y\" (layer \"B.Cu\") (at 13 10) (property \"Reference\" \"Y1\")
              (pad \"1\" smd rect (at 0 0) (size 0.5 0.5) (layers \"B.Cu\") (net \"XI\")))
            (segment (start 10 10) (end 13 10) (width 0.2) (layer \"B.Cu\") (net \"XI\"))";
        let c = tie_board(extra, Tie { part: "Y1".into(), to: "U1".into(), pin: Some("5".into()), kind: Some("crystal".into()), ..Default::default() });
        assert_eq!(c.status, "pass", "{c:?}");
        assert_eq!((c.measured["path_mm"].clone(), c.measured["vias"].clone(), c.measured["layers"].clone()), (json!(3.0), json!(0), json!(["B.Cu"])));
    }

    /// Pins voltage_drop on a fixed graph: the drop is exactly the shortest
    /// resistance path (10 mm top, barrel, 10 mm bottom, barrel), not the
    /// longer parallel top route.
    #[test]
    fn voltage_drop_follows_the_least_resistance_path_exactly() {
        let mut intent = DesignIntent { schema: 1, ..Default::default() };
        intent.nets.insert("+5V".into(), NetIntent { role: "power".into(), current_a: Some(1.0), max_drop_mv: Some(500.0), source: Some("J1.1".into()), ..Default::default() });
        let board = konnect_sexp::parse_sexp(
            "(kicad_pcb (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))
              (footprint \"J\" (layer \"F.Cu\") (at 0 0) (property \"Reference\" \"J1\") (pad \"1\" smd rect (at 0 0) (size 1 1) (layers \"F.Cu\") (net \"+5V\")))
              (footprint \"U\" (layer \"F.Cu\") (at 20 0) (property \"Reference\" \"U1\") (pad \"1\" smd rect (at 0 0) (size 1 1) (layers \"F.Cu\") (net \"+5V\")))
              (segment (start 0 0) (end 10 0) (width 0.5) (layer \"F.Cu\") (net \"+5V\"))
              (segment (start 10 0) (end 20 0) (width 0.5) (layer \"B.Cu\") (net \"+5V\"))
              (via (at 10 0) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"+5V\"))
              (via (at 20 0) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"+5V\"))
              (segment (start 0 0) (end 0 10) (width 0.2) (layer \"F.Cu\") (net \"+5V\"))
              (segment (start 0 10) (end 20 10) (width 0.2) (layer \"F.Cu\") (net \"+5V\"))
              (segment (start 20 10) (end 20 0) (width 0.2) (layer \"F.Cu\") (net \"+5V\")))",
        )
        .unwrap();
        let c = check_board(&board, &intent).into_iter().find(|c| c.kind == "voltage_drop").unwrap();
        let (layers, _, _) = stack_and_planes(&intent, Some(&board));
        let oz = layers.copper[0].1 / eecalc::MM_PER_OZ;
        let track = eecalc::trace_resistance(10.0, 0.5, oz, 35.0, None).result.resistance_ohm;
        let bottom = eecalc::trace_resistance(10.0, 0.5, layers.copper[1].1 / eecalc::MM_PER_OZ, 35.0, None).result.resistance_ohm;
        let barrel = eecalc::trace_resistance(layers.gaps[0].thickness_mm, std::f64::consts::PI * (0.3 + VIA_PLATING_MM), VIA_PLATING_MM / eecalc::MM_PER_OZ, 35.0, None).result.resistance_ohm;
        let want = (track + bottom + 2.0 * barrel) * 1000.0;
        assert_eq!(c.measured["drop_mv"], json!(r3(want)), "{c:?}");
        assert_eq!(c.measured["worst_pad"], json!("U1.1"));
    }
}

/// Pass 19: fixes from the second independent review of Tier 1 (B1–B5, D1–D6).
#[cfg(test)]
mod second_review_tests {
    use super::*;

    const LAYERS4: &str = "(general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" power) (6 \"In2.Cu\" power) (2 \"B.Cu\" signal))";
    /// Ground on In1 and +3V3 on In2, both over the whole 50 mm square.
    const PLANES: &str = "(zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))
          (filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))))
        (zone (net \"+3V3\") (layers \"In2.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))
          (filled_polygon (layer \"In2.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))))";

    fn seg(net: &str, layer: &str, w: f64, (x1, y1): (f64, f64), (x2, y2): (f64, f64)) -> String {
        format!("(segment (start {x1} {y1}) (end {x2} {y2}) (width {w}) (layer \"{layer}\") (net \"{net}\"))")
    }

    fn via(net: &str, (x, y): (f64, f64)) -> String {
        format!("(via (at {x} {y}) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"{net}\"))")
    }

    /// A footprint with 0.5 mm square surface pads: (number, net, dx, dy).
    fn part(reference: &str, layer: &str, (x, y): (f64, f64), pads: &[(&str, &str, f64, f64)]) -> String {
        let pads: String = pads.iter().map(|(n, net, dx, dy)| format!("(pad \"{n}\" smd rect (at {dx} {dy}) (size 0.5 0.5) (layers \"{layer}\") (net \"{net}\"))")).collect();
        format!("(footprint \"X\" (layer \"{layer}\") (at {x} {y}) (property \"Reference\" \"{reference}\") {pads})")
    }

    fn board(layers: &str, body: &str) -> SexpNode {
        konnect_sexp::parse_sexp(&format!("(kicad_pcb {layers} {body})")).unwrap()
    }

    fn path_check(board: &SexpNode, tie: Tie) -> Check {
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.ties.push(tie);
        check_board(board, &i).into_iter().find(|c| c.kind == "tie_path").expect("a tie_path check")
    }

    fn tie(part: &str, to: &str, pin: Option<&str>, kind: Option<&str>) -> Tie {
        Tie { part: part.into(), to: to.into(), pin: pin.map(str::to_string), kind: kind.map(str::to_string), ..Default::default() }
    }

    fn stack4() -> (LayerStack, BTreeSet<String>) {
        let names: Vec<String> = ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"].iter().map(|s| s.to_string()).collect();
        (LayerStack::from_intent(Stackup::default(), &names, 1.6), ["In1.Cu".to_string(), "In2.Cu".to_string()].into())
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.002
    }

    // ── B1 ──────────────────────────────────────────────────────────────

    /// A crystal tie without a pin: each node has its own budget, so a long
    /// XO leg fails the tie however short XI is. The ground pads are on a
    /// plane net and are not judged.
    #[test]
    fn a_pinless_crystal_fails_on_its_worse_leg() {
        let u1 = part("U1", "F.Cu", (10.0, 10.0), &[("5", "XI", 0.0, 0.0), ("6", "XO", 0.0, 1.0), ("7", "GND", 0.0, 2.0)]);
        let y1 = part("Y1", "F.Cu", (14.0, 10.0), &[("1", "XI", 0.0, 0.0), ("3", "XO", 0.0, 1.0), ("2", "GND", 0.0, 2.0)]);
        let xi = seg("XI", "F.Cu", 0.2, (10.0, 10.0), (14.0, 10.0));
        let long_xo = [seg("XO", "F.Cu", 0.2, (10.0, 11.0), (10.0, 31.0)), seg("XO", "F.Cu", 0.2, (10.0, 31.0), (14.0, 31.0)), seg("XO", "F.Cu", 0.2, (14.0, 31.0), (14.0, 11.0))].join(" ");
        let c = path_check(&board(LAYERS4, &format!("{PLANES} {u1} {y1} {xi} {long_xo}")), tie("Y1", "U1", None, Some("crystal")));
        assert_eq!(c.status, "fail", "{c:?}");
        assert_eq!((c.measured["net"].as_str(), c.measured["path_mm"].clone()), (Some("XO"), json!(44.0)));
        let legs: Vec<(&str, &str)> = c.measured["legs"].as_array().unwrap().iter().map(|l| (l["net"].as_str().unwrap(), l["status"].as_str().unwrap())).collect();
        assert_eq!(legs, vec![("GND", "not_judged"), ("XI", "pass"), ("XO", "fail")]);
        assert!(c.detail.contains("XO:"), "{}", c.detail);
        // Both legs short: a pass, reporting the longer one.
        let xo = seg("XO", "F.Cu", 0.2, (10.0, 11.0), (14.0, 11.0));
        let c = path_check(&board(LAYERS4, &format!("{PLANES} {u1} {y1} {xi} {xo}")), tie("Y1", "U1", None, Some("crystal")));
        assert_eq!(c.status, "pass", "{c:?}");
        // One leg not routed: nothing proves the tie, so it is not a pass.
        let c = path_check(&board(LAYERS4, &format!("{PLANES} {u1} {y1} {xi}")), tie("Y1", "U1", None, Some("crystal")));
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("XO:"), "{}", c.detail);
    }

    // ── B2 ──────────────────────────────────────────────────────────────

    #[test]
    fn an_invalid_intent_file_is_refused_by_every_reader() {
        for (body, reason) in [
            (r#"{"schema":1,"ties":[{"part":"C1","to":"U1"}]}"#, "give max_mm"),
            (r#"{"schema":1,"ties":[{"part":"C1","to":"U1","kind":"decoupling_cap"}]}"#, "kind must be one of"),
            (r#"{"schema":1,"ties":[{"part":"C1","to":"U1","max_mm":-1}]}"#, "max_mm must be > 0"),
            (r#"{"schema":1,"nets":{"A_P":{"role":"diff_pair","pair":"A_N","standard":"usb3"},"A_N":{"role":"diff_pair","pair":"A_P"}}}"#, "standard must be one of"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("p.kicad_pro"), "{}").unwrap();
            std::fs::write(dir.path().join("p.intent.json"), body).unwrap();
            let error = load_intent(&dir.path().join("p")).expect_err(body).to_string();
            assert!(error.contains(reason) && error.contains("not a valid design intent"), "{error}");
            // get_design_intent (and check/apply, which load the same way) fail too.
            assert!(handle_get_design_intent(&json!({"project": dir.path().join("p.kicad_pro")})).is_err());
        }
        // A valid file still loads.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.intent.json"), r#"{"schema":1,"ties":[{"part":"C1","to":"U1","max_mm":2.0}]}"#).unwrap();
        assert_eq!(load_intent(&dir.path().join("p")).unwrap().0.ties.len(), 1);
    }

    /// Even past validation, a tie with no limit is never a pass.
    #[test]
    fn a_tie_with_no_limit_is_unverified_not_passed() {
        let b = board(LAYERS4, &format!("{} {}", part("U1", "F.Cu", (10.0, 10.0), &[("1", "V", 0.0, 0.0)]), part("C1", "F.Cu", (90.0, 10.0), &[("1", "V", 0.0, 0.0)])));
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.ties.push(tie("C1", "U1", None, None));
        assert!(i.validate().is_err());
        let checks = check_board(&b, &i);
        let t = checks.iter().find(|c| c.kind == "tie").unwrap();
        assert_eq!((t.status, t.required["max_mm"].clone()), ("unverified", Value::Null), "{t:?}");
        assert!(!checks.iter().any(|c| c.kind == "tie_path"));
        assert!(plan_ties(&b, &i, 0.2).0.is_empty());
    }

    // ── B3 ──────────────────────────────────────────────────────────────

    /// Copper KiCad treats as connected is connected in the graph (Pass 18's
    /// joins, extended here): the piece that bridges an offset between two
    /// tracks is in the length; a via's annulus joins at no length.
    #[test]
    fn overlapping_copper_is_joined_where_coordinates_do_not_coincide() {
        let u1 = part("U1", "F.Cu", (10.0, 10.0), &[("5", "XI", 0.0, 0.0)]);
        let y1 = part("Y1", "F.Cu", (14.0, 10.0), &[("1", "XI", 0.0, 0.0)]);
        let limit = |max: f64| Tie { max_path_mm: Some(max), ..tie("Y1", "U1", Some("5"), None) };
        let run = |body: String| path_check(&board(LAYERS4, &body), limit(9.0));
        // (a) A track through a 0.9 × 0.95 pad, 0.3 mm off its centre, that
        // does not end in it.
        let wide = "(footprint \"X\" (layer \"F.Cu\") (at 14 10) (property \"Reference\" \"Y1\") (pad \"1\" smd rect (at 0 0) (size 0.9 0.95) (layers \"F.Cu\") (net \"XI\")))";
        let c = run(format!("{u1} {wide} {} {}", seg("XI", "F.Cu", 0.2, (10.0, 10.0), (10.0, 10.3)), seg("XI", "F.Cu", 0.2, (10.0, 10.3), (18.0, 10.3))));
        // The corner at (10, 10.3) is 0.05 mm off U1.5's edge, inside the
        // 0.1 mm half width: its copper overlaps the pad, which joins it
        // there (review 3 #3), so the 0.3 mm jog is pad copper.
        assert_eq!((c.status, c.measured["path_mm"].clone()), ("pass", json!(4.0)), "{c:?}");
        // (b) Two track ends 0.05 mm apart, each inside the other's width.
        let c = run(format!("{u1} {y1} {} {}", seg("XI", "F.Cu", 0.25, (10.0, 10.0), (12.0, 10.0)), seg("XI", "F.Cu", 0.25, (12.0, 10.05), (14.0, 10.05))));
        // The 0.05 mm between the ends is copper too, and counted.
        assert_eq!((c.status, c.measured["path_mm"].clone()), ("pass", json!(4.05)), "{c:?}");
        // (c) A stub landing mid-trunk, 0.05 mm off the trunk's centreline.
        let c = run(format!("{u1} {y1} {} {}", seg("XI", "F.Cu", 0.25, (10.0, 10.0), (10.0, 14.0)), seg("XI", "F.Cu", 0.25, (10.05, 12.0), (14.0, 10.2))));
        let want = 2.0 + 0.05 + (3.95_f64).hypot(1.8);
        assert_eq!(c.status, "pass", "{c:?}");
        assert!(close(c.measured["path_mm"].as_f64().unwrap(), want), "{} vs {want}", c.measured["path_mm"]);
        // (d) A track ending on a via's annular ring, 0.1 mm from its centre.
        let below = part("Y1", "B.Cu", (12.0, 10.0), &[("1", "XI", 0.0, 0.0)]);
        let c = run(format!("{u1} {below} {} {}", seg("XI", "F.Cu", 0.25, (10.0, 10.0), (11.9, 10.0)), via("XI", (12.0, 10.0))));
        assert_eq!((c.status, c.measured["path_mm"].clone(), c.measured["vias"].clone()), ("pass", json!(1.9), json!(1)), "{c:?}");
        // (e) A stub whose last piece is shorter than the gap to the trunk:
        // its end's nearest node is its own neighbour, not the trunk.
        let c = run(format!(
            "{u1} {y1} {} {} {}",
            seg("XI", "F.Cu", 0.25, (10.0, 10.0), (10.0, 14.0)),
            seg("XI", "F.Cu", 0.25, (10.08, 12.0), (10.1, 12.0)),
            seg("XI", "F.Cu", 0.25, (10.1, 12.0), (14.0, 10.2))
        ));
        assert_eq!(c.status, "pass", "{c:?}");
        // (f) A corner of a track (not an end) touching the trunk off its centreline.
        let y2 = part("Y1", "F.Cu", (12.0, 13.0), &[("1", "XI", 0.0, 0.0)]);
        let c = run(format!(
            "{u1} {y2} {} {} {}",
            seg("XI", "F.Cu", 0.25, (10.0, 10.0), (10.0, 14.0)),
            seg("XI", "F.Cu", 0.25, (12.0, 11.0), (10.05, 12.0)),
            seg("XI", "F.Cu", 0.25, (10.05, 12.0), (12.0, 13.0))
        ));
        assert_eq!(c.status, "pass", "{c:?}");
        // Not joined: a 0.25 mm track ending 0.5 mm from the via centre does
        // not reach its 0.3 mm ring (0.3 + 0.125 < 0.5)…
        let c = run(format!("{u1} {below} {} {}", seg("XI", "F.Cu", 0.25, (10.0, 10.0), (11.5, 10.0)), via("XI", (12.0, 10.0))));
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("no path found in the track graph"), "{}", c.detail);
        // …and two 0.25 mm tracks whose centrelines are 0.3 mm apart do not
        // overlap (the rule is copper overlap, (w1 + w2) / 2, which is a
        // little wider than KiCad's "end inside the other track").
        let c = run(format!("{u1} {y1} {} {}", seg("XI", "F.Cu", 0.25, (10.0, 10.0), (10.0, 14.0)), seg("XI", "F.Cu", 0.25, (10.3, 12.0), (14.0, 10.2))));
        assert_eq!(c.status, "unverified", "{c:?}");
    }

    /// The graph itself, as the voltage-drop check and others use it: a load
    /// on a pad the feed track only crosses is reachable.
    #[test]
    fn net_graph_reaches_a_pad_a_track_only_crosses() {
        let body = format!(
            "{} (footprint \"X\" (layer \"F.Cu\") (at 14 10) (property \"Reference\" \"C1\") (pad \"1\" smd rect (at 0 0) (size 0.9 0.95) (layers \"F.Cu\") (net \"V\"))) {}",
            part("U1", "F.Cu", (10.0, 10.3), &[("1", "V", 0.0, 0.0)]),
            seg("V", "F.Cu", 0.2, (10.0, 10.3), (18.0, 10.3))
        );
        let tree = board(LAYERS4, &body);
        let (layers, _) = stack4();
        let graph = net_graph("V", &board_copper(&tree)["V"], &copper_pads(&tree), &[], &layers);
        let (dist, _) = graph.shortest(&[graph.pad("U1.1").unwrap()], length_weight);
        assert!(close(dist[graph.pad("C1.1").unwrap()], 4.0), "{:?}", dist[graph.pad("C1.1").unwrap()]);
    }

    #[test]
    fn clipping_a_segment_to_a_pad_gives_the_part_inside() {
        let square = [(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)];
        let (t0, t1) = clip_convex((-1.0, 1.0), (3.0, 1.0), &square).unwrap();
        assert!(close(t0, 0.25) && close(t1, 0.75), "{t0} {t1}");
        // Either winding.
        let reversed: Vec<(f64, f64)> = square.iter().rev().copied().collect();
        assert!(clip_convex((-1.0, 1.0), (3.0, 1.0), &reversed).is_some());
        assert!(clip_convex((-1.0, 3.0), (3.0, 3.0), &square).is_none());
        assert!(clip_convex((-1.0, 1.0), (-0.5, 1.0), &square).is_none());
    }

    // ── D1 ──────────────────────────────────────────────────────────────

    /// Johnson's own numbers: "Via Inductance II" predicts 0.49 nH and
    /// 1.29 nH for a via pair 0.017 in and 0.12 in apart (h 0.040 in, r
    /// 0.005 in); each via is half of the pair. With no return via the
    /// barrel is formula [7.9], 5.08·h·[ln(4h/d) + 1] nH with inches.
    #[test]
    fn via_barrel_inductance_matches_johnsons_published_values() {
        let mm = 25.4;
        for (s, pair_nh) in [(0.017, 0.49), (0.02, 0.56), (0.03, 0.73), (0.06, 1.00)] {
            let got = 2.0 * barrel_nh(0.040 * mm, 0.010 * mm, Some(s * mm));
            assert!((got - pair_nh).abs() < 0.011, "s {s} in: {got} vs {pair_nh}");
        }
        let (h, d): (f64, f64) = (0.063, 0.012);
        let formula_7_9 = 5.08 * h * ((4.0 * h / d).ln() + 1.0);
        assert!((barrel_nh(h * mm, d * mm, None) - formula_7_9).abs() < 1e-6, "{formula_7_9}");
        // A far return never gives more than [7.9].
        assert_eq!(barrel_nh(h * mm, d * mm, Some(500.0)), barrel_nh(h * mm, d * mm, None));
        // The plane term is the spreading inductance of UG483 Table 2-10:
        // μ0·h = 128 pH per square at 102 µm, i.e. (μ/2π)·h per e-fold of span.
        assert!((plane_nh(0.102, 0.15 * std::f64::consts::E.powf(2.0 * std::f64::consts::PI), 0.3) - 0.128).abs() < 0.001);
    }

    /// The verdict compares the estimate with the budget, not a length.
    #[test]
    fn a_crystal_leg_is_judged_on_its_capacitance() {
        let u1 = part("U1", "F.Cu", (10.0, 10.0), &[("5", "XI", 0.0, 0.0)]);
        let run = |w: f64, len: f64| {
            let y1 = part("Y1", "F.Cu", (10.0 + len, 10.0), &[("1", "XI", 0.0, 0.0)]);
            path_check(&board(LAYERS4, &format!("{PLANES} {u1} {y1} {}", seg("XI", "F.Cu", w, (10.0, 10.0), (10.0 + len, 10.0)))), tie("Y1", "U1", Some("5"), Some("crystal")))
        };
        let (layers, planes) = stack4();
        let per_mm = |w: f64| layers.model("F.Cu", &planes).unwrap().per_mm(w).c_pf_per_mm;
        // 0.3 mm × 5.7 mm is inside the 6 mm guide but over 0.5 pF.
        let wide = run(0.3, 5.7);
        assert!(5.7 * per_mm(0.3) > 0.5);
        assert_eq!(wide.status, "fail", "{wide:?}");
        assert!(wide.detail.contains("pF > 0.5 pF"), "{}", wide.detail);
        assert!(close(wide.measured["est_capacitance_pf"].as_f64().unwrap(), 5.7 * per_mm(0.3)));
        // 0.1 mm × 5.9 mm is under both.
        let thin = run(0.1, 5.9);
        assert!(5.9 * per_mm(0.1) < 0.5);
        assert_eq!(thin.status, "pass", "{thin:?}");
        // Under 0.5 pF but past the length guide still fails, on the guide.
        let long = run(0.1, 6.5);
        assert!(6.5 * per_mm(0.1) < 0.5);
        assert_eq!(long.status, "fail", "{long:?}");
        assert!(long.detail.contains("path 6.5 mm > 6 mm"), "{}", long.detail);
    }

    /// Review M2: a crystal leg with track that has no reference plane is
    /// never a pass on its capacitance (that track is left out of C).
    #[test]
    fn a_crystal_leg_without_a_reference_plane_is_not_a_pass() {
        let two = "(general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))";
        let run = |len: f64| {
            let u1 = part("U1", "F.Cu", (10.0, 10.0), &[("5", "XI", 0.0, 0.0)]);
            let y1 = part("Y1", "F.Cu", (10.0 + len, 10.0), &[("1", "XI", 0.0, 0.0)]);
            path_check(&board(two, &format!("{u1} {y1} {}", seg("XI", "F.Cu", 0.2, (10.0, 10.0), (10.0 + len, 10.0)))), tie("Y1", "U1", Some("5"), Some("crystal")))
        };
        let short = run(2.0);
        assert_eq!(short.status, "unverified", "{short:?}");
        assert!(short.detail.contains("capacitance is not in the estimate"), "{}", short.detail);
    }

    fn u1_supply() -> String {
        part("U1", "F.Cu", (10.0, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)])
    }

    /// A capacitor beside its pin, both legs routed as tracks: the loop is
    /// the two legs added up.
    #[test]
    fn a_decoupling_loop_adds_the_supply_and_return_legs() {
        let c1 = part("C1", "F.Cu", (12.0, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)]);
        let supply = |len: f64| seg("+3V3", "F.Cu", 0.3, (10.0, 10.0), (10.0 + len, 10.0));
        let ground = seg("GND", "F.Cu", 0.3, (10.0, 11.0), (12.0, 11.0));
        let (layers, planes) = stack4();
        let l = layers.model("F.Cu", &planes).unwrap().per_mm(0.3).l_nh_per_mm;
        let c = path_check(&board(LAYERS4, &format!("{PLANES} {} {c1} {} {ground}", u1_supply(), supply(2.0))), tie("C1", "U1", Some("1"), Some("decoupling")));
        assert_eq!(c.status, "pass", "{c:?}");
        assert!(close(c.measured["loop_inductance_nh"].as_f64().unwrap(), 4.0 * l), "{} vs {}", c.measured["loop_inductance_nh"], 4.0 * l);
        assert_eq!(c.required["budget_nh"], json!(DECOUPLING_LOOP_NH));
        let legs = c.measured["legs"].as_array().unwrap();
        assert_eq!(legs.iter().map(|l| (l["net"].as_str().unwrap(), l["carried_by"].as_str().unwrap(), l["to_pad"].as_str().unwrap())).collect::<Vec<_>>(), vec![("+3V3", "tracks", "U1.1"), ("GND", "tracks", "U1.2")]);
        // Without the pin the same two legs are found.
        let pinless = path_check(&board(LAYERS4, &format!("{PLANES} {} {c1} {} {ground}", u1_supply(), supply(2.0))), tie("C1", "U1", None, Some("decoupling")));
        assert_eq!((pinless.status, pinless.measured["loop_inductance_nh"].clone()), ("pass", c.measured["loop_inductance_nh"].clone()));
        // Review B1/D4: the ground leg missing is not a pass on the supply leg alone…
        let c = path_check(&board(LAYERS4, &format!("{PLANES} {} {c1} {}", u1_supply(), supply(2.0))), tie("C1", "U1", Some("1"), Some("decoupling")));
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("not verified: GND:"), "{}", c.detail);
        // …but a supply leg that alone is over the budget is a proven failure.
        let far = part("C1", "F.Cu", (30.0, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)]);
        assert!(20.0 * l > DECOUPLING_LOOP_NH);
        let c = path_check(&board(LAYERS4, &format!("{PLANES} {} {far} {}", u1_supply(), supply(20.0))), tie("C1", "U1", Some("1"), Some("decoupling")));
        assert_eq!(c.status, "fail", "{c:?}");
        assert!(c.detail.contains("loop inductance") && c.detail.contains("> 6 nH"), "{}", c.detail);
        // A wide 7 mm pair of legs is under the budget where a length limit
        // of 6 mm used to fail it.
        let seven = part("C1", "F.Cu", (17.0, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)]);
        let lw = layers.model("F.Cu", &planes).unwrap().per_mm(1.0).l_nh_per_mm;
        assert!(14.0 * lw < DECOUPLING_LOOP_NH);
        let body = format!("{PLANES} {} {seven} {} {}", u1_supply(), seg("+3V3", "F.Cu", 1.0, (10.0, 10.0), (17.0, 10.0)), seg("GND", "F.Cu", 1.0, (10.0, 11.0), (17.0, 11.0)));
        assert_eq!(path_check(&board(LAYERS4, &body), tie("C1", "U1", Some("1"), Some("decoupling"))).status, "pass");
    }

    /// The capacitor on the other side, each leg through its own via: the
    /// barrels are in the estimate, each with the other leg's via as return.
    #[test]
    fn via_barrels_are_part_of_the_loop_inductance() {
        let c1 = part("C1", "B.Cu", (11.2, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)]);
        let mut body = format!("{} {c1}", u1_supply());
        for (net, y) in [("+3V3", 10.0), ("GND", 11.0)] {
            body.push_str(&format!(" {} {} {}", seg(net, "F.Cu", 0.3, (10.0, y), (10.6, y)), seg(net, "B.Cu", 0.3, (10.6, y), (11.2, y)), via(net, (10.6, y))));
        }
        let c = path_check(&board(LAYERS4, &format!("{PLANES} {body}")), tie("C1", "U1", Some("1"), Some("decoupling")));
        let (layers, planes) = stack4();
        let height: f64 = layers.gaps.iter().map(|g| g.thickness_mm).sum();
        // The return via of each leg is the other leg's, 1 mm away.
        let barrel = MU_OVER_2PI_NH_PER_MM * height * (1.0_f64 / 0.15).ln();
        let tracks = 0.6 * (layers.model("F.Cu", &planes).unwrap().per_mm(0.3).l_nh_per_mm + layers.model("B.Cu", &planes).unwrap().per_mm(0.3).l_nh_per_mm);
        for leg in c.measured["legs"].as_array().unwrap() {
            assert_eq!((leg["vias"].clone(), leg["path_mm"].clone()), (json!(1), json!(1.2)), "{leg}");
            assert!(close(leg["via_barrel_mm"].as_f64().unwrap(), height), "{leg}");
            assert!(close(leg["via_inductance_nh"].as_f64().unwrap(), barrel), "{leg} vs {barrel}");
            assert!(close(leg["est_inductance_nh"].as_f64().unwrap(), tracks + barrel), "{leg}");
        }
        assert!(barrel > 0.5, "a through via is not negligible: {barrel}");
        assert!(close(c.measured["loop_inductance_nh"].as_f64().unwrap(), 2.0 * (tracks + barrel)), "{c:?}");
        assert_eq!(c.status, "pass", "{c:?}");
        // A lone leg has no return via to pair with: formula [7.9].
        let lone = tie_path(
            &net_graph("+3V3", &board_copper(&board(LAYERS4, &body))["+3V3"], &copper_pads(&board(LAYERS4, &body)), &konnect_sexp::board::vias(&board(LAYERS4, &body)).items, &layers),
            "+3V3",
            &copper_pads(&board(LAYERS4, &body)).iter().filter(|p| p.reference == "C1").collect::<Vec<_>>(),
            &copper_pads(&board(LAYERS4, &body)).iter().filter(|p| p.reference == "U1").collect::<Vec<_>>(),
            &layers,
            &planes,
        )
        .unwrap();
        assert!(close(lone.via_inductance_nh, barrel_nh(height, 0.3, None)) && lone.via_inductance_nh > barrel);
    }

    // ── D4 ──────────────────────────────────────────────────────────────

    /// Review fixes 3 (G-M4 rest): the plane span is the way through the
    /// plane's copper, round a slot between the two vias, with the straight
    /// span beside it; vias the plane does not join leave the check open.
    #[test]
    fn a_plane_span_round_a_slot_is_measured_through_the_copper() {
        let c1 = part("C1", "F.Cu", (20.0, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)]);
        let mut body = format!("{} {c1}", u1_supply());
        for (net, pin_via, pad_y) in [("+3V3", (10.0, 9.2), 10.0), ("GND", (10.0, 11.8), 11.0)] {
            body.push_str(&format!(" {} {} {} {}", seg(net, "F.Cu", 0.3, (10.0, pad_y), pin_via), via(net, pin_via), seg(net, "F.Cu", 0.3, (20.0, pad_y), (20.8, pad_y)), via(net, (20.8, pad_y))));
        }
        let gnd_fill = "(filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))";
        let slotted = PLANES.replace(gnd_fill, "(filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 14 0) (xy 14 18) (xy 16 18) (xy 16 0) (xy 50 0) (xy 50 50) (xy 0 50)))");
        assert_ne!(slotted, PLANES);
        let gnd_leg = |planes: &str| {
            let c = path_check(&board(LAYERS4, &format!("{planes} {body}")), tie("C1", "U1", Some("1"), Some("decoupling")));
            let leg = c.measured["legs"].as_array().and_then(|l| l.iter().find(|l| l["net"] == "GND").cloned()).unwrap_or_else(|| panic!("{c:?}"));
            (c, leg)
        };
        let straight = (10.8_f64).hypot(0.8);
        let (_, solid) = gnd_leg(PLANES);
        assert!(close(solid["plane_span_mm"].as_f64().unwrap(), straight) && solid["plane_span_band_mm"] == json!(0.0), "{solid}");
        assert_eq!(solid["plane_span_measure"], "through_fill");
        let (_, round) = gnd_leg(&slotted);
        let span = round["plane_span_mm"].as_f64().unwrap();
        assert!(close(round["plane_span_straight_mm"].as_f64().unwrap(), straight), "{round}");
        assert!(span > straight + 5.0, "round the 18 mm slot: {round}");
        assert!(round["plane_inductance_nh"].as_f64().unwrap() > solid["plane_inductance_nh"].as_f64().unwrap(), "{round}");
        // Split all the way: the vias are not joined through the plane.
        let split = PLANES.replace(gnd_fill, "(filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 14 0) (xy 14 50) (xy 0 50))) (filled_polygon (layer \"In1.Cu\") (pts (xy 16 0) (xy 50 0) (xy 50 50) (xy 16 50)))");
        let (c, leg) = gnd_leg(&split);
        assert!(leg["plane_span_measure"].as_str().unwrap().starts_with("straight: the two vias are not joined"), "{leg}");
        assert_ne!(c.status, "pass", "{c:?}");
    }

    /// Capacitor and pin each drop to the planes through their own vias: the
    /// legs are stub + via at each end with the plane between.
    #[test]
    fn a_leg_through_the_plane_is_measured_stub_via_plane_via_stub() {
        let c1 = part("C1", "F.Cu", (20.0, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)]);
        let mut body = format!("{} {c1}", u1_supply());
        // Pin side: vias 0.8 mm above / below the pads; capacitor side: 0.8
        // mm to the right (clear of the pads: an annulus overlapping a pad
        // joins it with no track, review 3 #3).
        for (net, pin_via, pad_y) in [("+3V3", (10.0, 9.2), 10.0), ("GND", (10.0, 11.8), 11.0)] {
            body.push_str(&format!(" {} {} {} {}", seg(net, "F.Cu", 0.3, (10.0, pad_y), pin_via), via(net, pin_via), seg(net, "F.Cu", 0.3, (20.0, pad_y), (20.8, pad_y)), via(net, (20.8, pad_y))));
        }
        let c = path_check(&board(LAYERS4, &format!("{PLANES} {body}")), tie("C1", "U1", Some("1"), Some("decoupling")));
        let (layers, planes) = stack4();
        let core = layers.gaps[1].thickness_mm;
        let legs = c.measured["legs"].as_array().unwrap();
        assert_eq!(legs.len(), 2, "{c:?}");
        for leg in legs {
            let net = leg["net"].as_str().unwrap();
            assert_eq!((leg["carried_by"].as_str(), leg["path_mm"].clone(), leg["vias"].clone()), (Some("plane"), json!(1.6), json!(2)), "{leg}");
            // Either net: 10.8 mm along x, 0.8 mm along y between its two vias.
            let span = (10.8_f64).hypot(0.8);
            assert!(close(leg["plane_span_mm"].as_f64().unwrap(), span), "{leg}");
            // The loop height of the plane part is the In1–In2 core.
            assert!(close(leg["plane_inductance_nh"].as_f64().unwrap(), MU_OVER_2PI_NH_PER_MM * core * (span / 0.15).ln()), "{leg}");
            // Barrels run from F.Cu to the net's own plane only.
            let depth = if net == "GND" { layers.gaps[0].thickness_mm } else { layers.gaps[0].thickness_mm + core };
            assert!(close(leg["via_barrel_mm"].as_f64().unwrap(), 2.0 * depth), "{leg}");
            let tracks = 1.6 * layers.model("F.Cu", &planes).unwrap().per_mm(0.3).l_nh_per_mm;
            let sum = leg["track_inductance_nh"].as_f64().unwrap() + leg["via_inductance_nh"].as_f64().unwrap() + leg["plane_inductance_nh"].as_f64().unwrap();
            assert!(close(leg["track_inductance_nh"].as_f64().unwrap(), tracks) && close(leg["est_inductance_nh"].as_f64().unwrap(), sum), "{leg}");
        }
        let total: f64 = legs.iter().map(|l| l["est_inductance_nh"].as_f64().unwrap()).sum();
        assert!(close(c.measured["loop_inductance_nh"].as_f64().unwrap(), total));
        assert_eq!(c.status, if total <= DECOUPLING_LOOP_NH { "pass" } else { "fail" }, "{c:?}");
        // The pin's via missing: that end has no way into the plane.
        let cut = body.replace(&via("+3V3", (10.0, 9.2)), "");
        let c = path_check(&board(LAYERS4, &format!("{PLANES} {cut}")), tie("C1", "U1", Some("1"), Some("decoupling")));
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("+3V3: no routed track path, and no via"), "{}", c.detail);
        // A via outside the net's pour does not count as a drop into it.
        let small = PLANES.replace("(filled_polygon (layer \"In2.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))", "(filled_polygon (layer \"In2.Cu\") (pts (xy 0 0) (xy 15 0) (xy 15 50) (xy 0 50)))");
        assert_ne!(small, PLANES);
        let c = path_check(&board(LAYERS4, &format!("{small} {body}")), tie("C1", "U1", Some("1"), Some("decoupling")));
        assert_eq!(c.status, "unverified", "{c:?}");
        // Review M1: the outline alone (no fill in the file) gives a leg that
        // is only a lower bound, so the check is unverified with the reason.
        let outlines = "(zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))))
            (zone (net \"+3V3\") (layers \"In2.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))))";
        let c = path_check(&board(LAYERS4, &format!("{outlines} {body}")), tie("C1", "U1", Some("1"), Some("decoupling")));
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("has no fill in the file"), "{}", c.detail);
    }

    /// No reference plane: the inductance is not modelled, so a short leg is
    /// unverified (never a pass) and a long one fails the guide.
    #[test]
    fn a_loop_without_a_reference_plane_is_never_a_pass() {
        let two = "(general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))";
        let run = |len: f64| {
            let c1 = part("C1", "F.Cu", (10.0 + len, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)]);
            let body = format!("{} {c1} {} {}", u1_supply(), seg("+3V3", "F.Cu", 0.3, (10.0, 10.0), (10.0 + len, 10.0)), seg("GND", "F.Cu", 0.3, (10.0, 11.0), (10.0 + len, 11.0)));
            path_check(&board(two, &body), tie("C1", "U1", Some("1"), Some("decoupling")))
        };
        let short = run(2.0);
        assert_eq!(short.status, "unverified", "{short:?}");
        assert!(short.detail.contains("no reference plane"), "{}", short.detail);
        let long = run(8.0);
        assert_eq!(long.status, "fail", "{long:?}");
        assert!(long.detail.contains("exceeds the 6 mm guide"), "{}", long.detail);
    }

    // ── B5, D6 ──────────────────────────────────────────────────────────

    #[test]
    fn a_length_limit_on_one_half_of_a_pair_applies_to_both() {
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.nets.insert("M_P".into(), NetIntent { role: "diff_pair".into(), pair: Some("M_N".into()), standard: Some("ethernet_1000base_t".into()), ..Default::default() });
        i.nets.insert("M_N".into(), NetIntent { role: "diff_pair".into(), pair: Some("M_P".into()), max_length_mm: Some(20.0), ..Default::default() });
        assert!(i.validate().is_ok());
        let reqs = requirements(&i);
        let of = |net: &str| reqs.iter().find(|r| r.net == net).unwrap();
        assert_eq!((of("M_P").max_length_mm, of("M_N").max_length_mm), (Some(20.0), Some(20.0)));
        assert_eq!(of("M_P").sources["max_length_mm"], "user, set on pair partner M_N");
        assert_eq!(of("M_N").sources["max_length_mm"], "user");
    }

    #[test]
    fn full_speed_usb_takes_its_skew_from_the_edge_rate_not_the_high_speed_number() {
        let pair = |standard: &str| {
            let mut i = DesignIntent { schema: 1, ..Default::default() };
            i.nets.insert("D_P".into(), NetIntent { role: "diff_pair".into(), pair: Some("D_N".into()), standard: Some(standard.into()), ..Default::default() });
            i.nets.insert("D_N".into(), NetIntent { role: "diff_pair".into(), pair: Some("D_P".into()), ..Default::default() });
            requirements(&i).into_iter().find(|r| r.net == "D_P").unwrap()
        };
        let fs = pair("usb2_fs");
        // 10 % of 4 ns at about 6–7 ps/mm.
        assert!((55.0..75.0).contains(&fs.max_skew_mm.unwrap()), "{:?}", fs.max_skew_mm);
        assert!(fs.sources["max_skew_mm"].starts_with("edge-rate bound"), "{}", fs.sources["max_skew_mm"]);
        assert_eq!(fs.effective.impedance_ohm, Some(90.0));
        let hs = pair("usb2_hs");
        assert_eq!(hs.max_skew_mm, Some(1.27));
        assert!(hs.sources["max_skew_mm"].contains("ti-spraar7j"));
    }

    // ── D5 ──────────────────────────────────────────────────────────────

    #[test]
    fn a_plane_check_counts_the_filled_pieces_of_the_pour() {
        let fill = |layer: &str, x: f64| format!("(filled_polygon (layer \"{layer}\") (pts (xy {x} 0) (xy {} 0) (xy {} 10)))", x + 10.0, x + 10.0);
        let plane = |fills: &str, extra: &str| {
            let b = board(LAYERS4, &format!("(zone (net \"+3V3\") (layers \"In2.Cu\" \"F.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50))) {fills}) {extra}"));
            let mut i = DesignIntent { schema: 1, ..Default::default() };
            i.nets.insert("+3V3".into(), NetIntent { role: "plane".into(), current_a: Some(1.0), ..Default::default() });
            check_board(&b, &i).into_iter().filter(|c| c.subject == "+3V3").collect::<Vec<_>>()
        };
        let of = |checks: &[Check], kind: &str| checks.iter().find(|c| c.kind == kind).cloned();
        // Not filled: it joins nothing yet.
        let c = of(&plane("", ""), "plane").unwrap();
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("not filled"), "{}", c.detail);
        // One piece on the inner layer; an outer pour in pieces is normal.
        let c = of(&plane(&format!("{} {} {}", fill("In2.Cu", 0.0), fill("F.Cu", 0.0), fill("F.Cu", 20.0)), ""), "plane").unwrap();
        assert_eq!(c.status, "pass", "{c:?}");
        assert_eq!(c.measured["filled_pieces"], json!({"F.Cu": 2, "In2.Cu": 1}));
        // The inner pour cut in two, rejoined by a 0.127 mm track: not a pass,
        // and the track is held to the net's current.
        let checks = plane(&format!("{} {}", fill("In2.Cu", 0.0), fill("In2.Cu", 20.0)), &seg("+3V3", "In2.Cu", 0.127, (9.0, 1.0), (21.0, 1.0)));
        let c = of(&checks, "plane").unwrap();
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("In2.Cu: 2 pieces") && c.detail.contains("narrowest 0.127 mm"), "{}", c.detail);
        assert_eq!(c.measured["narrowest_track_mm"], json!(0.127));
        let width = of(&checks, "track_width").expect("a plane net with current_a has its tracks checked");
        assert_eq!(width.status, "fail", "{width:?}");
        // No zone at all is still a failure.
        let mut i = DesignIntent { schema: 1, ..Default::default() };
        i.nets.insert("+3V3".into(), NetIntent { role: "plane".into(), ..Default::default() });
        assert_eq!(check_board(&board(LAYERS4, ""), &i).into_iter().find(|c| c.kind == "plane").unwrap().status, "fail");
    }
}

#[cfg(test)]
mod plane_connection_tests {
    use super::*;

    /// Four layers, GND plane on In1/In2; C1.2 (GND) is a 0.6 mm square SMD
    /// pad on F.Cu at (10, 10), C1.1 on +3V3 at (8, 10).
    fn checks_with(extra: &str, intent: &DesignIntent) -> Vec<Check> {
        let board = konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
              (zone (net \"GND\") (layers \"In1.Cu\" \"In2.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))
                (filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))
                (filled_polygon (layer \"In2.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))))
              (zone (net \"+3V3\") (layers \"F.Cu\") (polygon (pts (xy 40 40) (xy 45 40) (xy 45 45))))
              (footprint \"C\" (layer \"F.Cu\") (at 9 10) (property \"Reference\" \"C1\")
                (pad \"1\" smd rect (at -1 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"+3V3\"))
                (pad \"2\" smd rect (at 1 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"GND\")))
              {extra})"
        ))
        .unwrap();
        check_board(&board, intent).into_iter().filter(|c| c.kind == "plane_connection").collect()
    }

    fn intent() -> DesignIntent {
        DesignIntent { schema: 1, ..Default::default() }
    }

    fn c1(extra: &str) -> Check {
        checks_with(extra, &intent()).into_iter().find(|c| c.measured["pad"] == "C1.2").unwrap()
    }

    fn seg(net: &str, layer: &str, (x1, y1): (f64, f64), (x2, y2): (f64, f64)) -> String {
        format!("(segment (start {x1} {y1}) (end {x2} {y2}) (width 0.3) (layer \"{layer}\") (net \"{net}\"))")
    }

    fn via(x: f64, y: f64) -> String {
        format!("(via (at {x} {y}) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\"))")
    }

    #[test]
    fn the_default_limit_comes_from_the_inductance_budget() {
        let (layers, planes, _) = stack_and_planes(&intent(), None);
        let (limit, source) = plane_stub_limit(&layers, &planes);
        let l = layers.model("F.Cu", &planes).unwrap().per_mm(0.3).l_nh_per_mm;
        assert!((limit - (0.5 / l * 10.0).floor() / 10.0).abs() < 1e-9 && limit > 0.5 && limit < 3.0, "{limit} {l}");
        assert!(source.contains("xilinx-ug483-7series-pcb") && source.contains("Konnect judgement"), "{source}");
    }

    #[test]
    fn a_via_beside_the_pad_passes_with_its_connecting_trace() {
        // Pad edge at 10.3, via edge at 10.6: 0.3 mm of connecting trace.
        let c = c1(&format!("{} {}", seg("GND", "F.Cu", (10.0, 10.0), (10.9, 10.0)), via(10.9, 10.0)));
        assert_eq!(c.status, "pass", "{c:?}");
        assert_eq!(c.measured["connection"], "via");
        assert_eq!(c.measured["stub_mm"], json!(0.3));
        assert_eq!(c.measured["vias"], json!(1));
        assert_eq!(c.measured["target"]["via"], json!([10.9, 10.0]));
        assert_eq!(c.measured["target"]["lands_on"], json!(["In1.Cu", "In2.Cu"]));
        let nh = c.measured["est_inductance_nh"].as_f64().unwrap();
        assert!(nh > 0.05 && nh < 0.2, "{nh}");
        // The barrel down to In1 (0.21 mm, 0.3 mm drill): about 0.06 nH, reported only.
        let via_nh = c.measured["est_via_nh"].as_f64().unwrap();
        assert!(via_nh > 0.02 && via_nh < 0.15, "{via_nh}");
        // The +3V3 pad is not on a plane net (its zone is on F.Cu only).
        assert!(checks_with("", &intent()).iter().all(|c| c.measured["net"] == "GND"));
    }

    #[test]
    fn a_track_ending_off_the_via_centre_still_joins_the_via() {
        // Seen on the Ethernet board: the track ends 0.0125 mm from the via
        // centre, which the 0.01 mm node snap kept apart.
        let c = c1(&format!("{} {}", seg("GND", "F.Cu", (10.0, 10.0), (10.9, 10.0125)), via(10.9, 10.0)));
        assert_eq!((c.status, c.measured["connection"].as_str()), ("pass", Some("via")), "{c:?}");
    }

    #[test]
    fn copper_that_touches_off_its_nodes_still_connects() {
        // A stub landing 0.05 mm off a trunk's centreline, the trunk ending on
        // a via annulus 0.1 mm from its centre.
        let c = c1(&format!(
            "{} {} {}",
            seg("GND", "F.Cu", (10.0, 10.0), (10.0, 10.75)),
            seg("GND", "F.Cu", (9.5, 10.8), (10.8, 10.8)),
            via(10.9, 10.8)
        ));
        assert_eq!((c.status, c.measured["connection"].as_str()), ("pass", Some("via")), "{c:?}");
        // Two track ends 0.05 mm apart (0.3 mm wide).
        let c = c1(&format!("{} {} {}", seg("GND", "F.Cu", (10.0, 10.0), (10.5, 10.0)), seg("GND", "F.Cu", (10.55, 10.0), (11.0, 10.0)), via(11.0, 10.0)));
        assert_eq!(c.status, "pass", "{c:?}");
        // A track crossing the pad off its centre, ending on neither side in it.
        let c = c1(&format!("{} {}", seg("GND", "F.Cu", (9.5, 10.2), (11.0, 10.2)), via(11.0, 10.2)));
        assert_eq!((c.status, c.measured["connection"].as_str()), ("pass", Some("via")), "{c:?}");
    }

    #[test]
    fn a_via_in_pad_is_zero_mm() {
        let c = c1(&via(10.0, 10.0));
        assert_eq!((c.status, c.measured["connection"].as_str(), c.measured["stub_mm"].clone()), ("pass", Some("via_in_pad"), json!(0.0)), "{c:?}");
    }

    #[test]
    fn a_long_trace_to_a_distant_via_fails_with_its_length() {
        let c = c1(&format!("{} {}", seg("GND", "F.Cu", (10.0, 10.0), (20.0, 10.0)), via(20.0, 10.0)));
        assert_eq!(c.status, "fail", "{c:?}");
        assert_eq!(c.measured["connection"], "long_stub");
        assert_eq!(c.measured["stub_mm"], json!(9.4));
        assert!(c.detail.contains("9.4 mm"), "{}", c.detail);
        // A per-net override lifts the limit; it is reported as the user's.
        let mut i = intent();
        i.nets.insert("GND".into(), NetIntent { role: "plane".into(), max_plane_stub_mm: Some(10.0), ..Default::default() });
        let c = checks_with(&format!("{} {}", seg("GND", "F.Cu", (10.0, 10.0), (20.0, 10.0)), via(20.0, 10.0)), &i).remove(0);
        assert_eq!(c.status, "pass", "{c:?}");
        assert_eq!(c.required["source"], "user (net GND)");
        // The intent-wide value applies to nets without their own.
        let i = DesignIntent { max_plane_stub_mm: Some(0.2), ..intent() };
        let c = checks_with(&format!("{} {}", seg("GND", "F.Cu", (10.0, 10.0), (10.9, 10.0)), via(10.9, 10.0)), &i).remove(0);
        assert_eq!(c.status, "fail", "{c:?}");
    }

    #[test]
    fn no_via_at_all_fails_and_an_untouched_pad_is_unverified() {
        let c = c1(&seg("GND", "F.Cu", (10.0, 10.0), (20.0, 10.0)));
        assert_eq!((c.status, c.measured["connection"].as_str()), ("fail", Some("no_via")), "{c:?}");
        // A via whose barrel misses the plane (outside the GND zone) is no way down.
        let c = c1(&format!("{} {}", seg("GND", "F.Cu", (10.0, 10.0), (10.0, 55.0)), via(10.0, 55.0)));
        assert_eq!(c.measured["connection"], "no_via", "{c:?}");
        let c = c1("");
        assert_eq!((c.status, c.measured["connection"].as_str()), ("unverified", Some("none")), "{c:?}");
    }

    #[test]
    fn a_pad_reaching_the_plane_only_through_another_parts_pad_fails() {
        // C2.2 has a via in its pad; C1.2 is tied to it by a surface trace.
        let c2 = "(footprint \"C\" (layer \"F.Cu\") (at 14 10) (property \"Reference\" \"C2\")
            (pad \"2\" smd rect (at 0 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"GND\")))";
        let extra = format!("{c2} {} {}", seg("GND", "F.Cu", (10.0, 10.0), (14.0, 10.0)), via(14.0, 10.0));
        let all = checks_with(&extra, &intent());
        let c = all.iter().find(|c| c.measured["pad"] == "C1.2").unwrap();
        assert_eq!((c.status, c.measured["connection"].as_str()), ("fail", Some("daisy_chain")), "{c:?}");
        assert_eq!(c.measured["through_pads"], json!(["C2.2"]));
        assert!(c.detail.contains("C2.2"), "{}", c.detail);
        let c = all.iter().find(|c| c.measured["pad"] == "C2.2").unwrap();
        assert_eq!(c.status, "pass", "{c:?}");
        // Its own via beside the pad fixes it, even with the chain left in.
        let fixed = format!("{extra} {} {}", seg("GND", "F.Cu", (10.0, 10.0), (10.0, 10.9)), via(10.0, 10.9));
        let c = checks_with(&fixed, &intent()).into_iter().find(|c| c.measured["pad"] == "C1.2").unwrap();
        assert_eq!(c.status, "pass", "{c:?}");
        assert_eq!(c.measured["through_pads"], json!([]));
    }

    #[test]
    fn through_hole_pads_and_non_plane_nets_are_ignored_and_a_tht_pad_is_a_way_down() {
        let j1 = "(footprint \"J\" (layer \"F.Cu\") (at 13 10) (property \"Reference\" \"J1\")
            (pad \"1\" thru_hole circle (at 0 0) (size 1.7 1.7) (drill 1.0) (layers \"*.Cu\") (net \"GND\"))
            (pad \"2\" smd rect (at 0 5) (size 0.6 0.6) (layers \"F.Cu\") (net \"SIG\")))";
        let all = checks_with(&format!("{j1} {}", seg("GND", "F.Cu", (10.0, 10.0), (13.0, 10.0))), &intent());
        assert_eq!(all.len(), 1, "{all:?}");
        let c = &all[0];
        assert_eq!(c.status, "fail", "{c:?}"); // 3 − 0.3 − 0.85 = 1.85 mm > default
        assert_eq!(c.measured["target"]["through_hole_pad"], "J1.1");
        assert_eq!(c.measured["stub_mm"], json!(1.85));
        assert_eq!(c.measured["connection"], "long_stub");
    }

    #[test]
    fn a_pad_in_a_same_layer_pour_passes_with_a_stitching_via_nearby() {
        let pour = "(zone (net \"GND\") (layers \"F.Cu\") (polygon (pts (xy 9.5 5) (xy 30 5) (xy 30 15) (xy 9.5 15)))
            (filled_polygon (layer \"F.Cu\") (pts (xy 9.5 5) (xy 30 5) (xy 30 15) (xy 9.5 15))))";
        // Stitching via 0.5 mm from the pad edge.
        let c = c1(&format!("{pour} {}", via(11.1, 10.0)));
        assert_eq!((c.status, c.measured["connection"].as_str()), ("pass", Some("pour")), "{c:?}");
        assert_eq!(c.measured["pour"]["nearest_plane_via_mm"], json!(0.5));
        assert!(c.detail.contains("legitimate"), "{}", c.detail);
        // Only a far via: fails, with the distance.
        let c = c1(&format!("{pour} {}", via(25.0, 10.0)));
        assert_eq!((c.status, c.measured["connection"].as_str()), ("fail", Some("pour")), "{c:?}");
        // An unfilled pour cannot prove the connection.
        let outline_only = "(zone (net \"GND\") (layers \"F.Cu\") (polygon (pts (xy 9.5 5) (xy 30 5) (xy 30 15) (xy 9.5 15))))";
        let c = c1(&format!("{outline_only} {}", via(11.1, 10.0)));
        assert_eq!(c.status, "unverified", "{c:?}");
    }

    /// Review G-M4: a slot in the fill between the pad and the stitching
    /// via. The straight gap is still 0.5 mm; the way through the copper
    /// runs round the slot's end, far beyond the limit. It used to pass.
    #[test]
    fn a_slot_in_the_pour_makes_the_way_to_the_via_long() {
        let slotted = "(zone (net \"GND\") (layers \"F.Cu\") (polygon (pts (xy 9.5 5) (xy 30 5) (xy 30 15) (xy 9.5 15)))
            (filled_polygon (layer \"F.Cu\") (pts (xy 9.5 5) (xy 10.5 5) (xy 10.5 13) (xy 10.7 13) (xy 10.7 5) (xy 30 5) (xy 30 15) (xy 9.5 15))))";
        let c = c1(&format!("{slotted} {}", via(11.1, 10.0)));
        assert_eq!((c.status, c.measured["connection"].as_str()), ("fail", Some("pour")), "{c:?}");
        let through = c.measured["pour"]["nearest_plane_via_mm"].as_f64().unwrap();
        assert!(through > 5.0, "round the slot: {c:?}");
        assert_eq!(c.measured["pour"]["nearest_straight_mm"], json!(0.5));
        assert!(c.measured["pour"]["measure"].as_str().unwrap().starts_with("through_fill"));
        assert!(c.detail.contains("through the pour's copper") && c.detail.contains("straight gap 0.5 mm"), "{}", c.detail);
        // Review M-1: with the limit inside the band, unverified, not fail.
        let (d, band) = (c.measured["pour"]["nearest_plane_via_mm"].as_f64().unwrap(), c.measured["pour"]["nearest_band_mm"].as_f64().unwrap());
        assert!(band > 0.0);
        let i = DesignIntent { max_plane_stub_mm: Some(d - band / 2.0), ..intent() };
        let c = checks_with(&format!("{slotted} {}", via(11.1, 10.0)), &i).into_iter().find(|c| c.measured["pad"] == "C1.2").unwrap();
        assert_eq!((c.status, c.measured["connection"].as_str()), ("unverified", Some("pour")), "{c:?}");
    }

    fn fp(r: &str, x: f64, y: f64, pads: &[(&str, f64, f64, &str)]) -> String {
        let pads: String = pads
            .iter()
            .map(|(n, px, py, net)| format!("(pad \"{n}\" smd rect (at {px} {py}) (size 0.6 0.6) (layers \"F.Cu\") (net \"{net}\"))"))
            .collect();
        format!("(footprint \"X\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{r}\") {pads})")
    }

    fn with(exceptions: Vec<PlaneException>) -> DesignIntent {
        DesignIntent { plane_exceptions: exceptions, ..intent() }
    }

    fn pad_check<'a>(all: &'a [Check], pad: &str) -> &'a Check {
        all.iter().find(|c| c.kind == "plane_connection" && c.measured["pad"] == pad).unwrap_or_else(|| panic!("no check for {pad}: {all:?}"))
    }

    fn exception_check(all: &[Check]) -> &Check {
        all.iter().find(|c| c.kind == "plane_exception").unwrap_or_else(|| panic!("{all:?}"))
    }

    /// Board-wide checks (plane_connection and plane_exception).
    fn all_checks(extra: &str, i: &DesignIntent) -> Vec<Check> {
        let board = konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
              (zone (net \"GND\") (layers \"In1.Cu\" \"In2.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))
                (filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))
                (filled_polygon (layer \"In2.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))))
              (footprint \"C\" (layer \"F.Cu\") (at 9 10) (property \"Reference\" \"C1\")
                (pad \"1\" smd rect (at -1 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"+3V3\"))
                (pad \"2\" smd rect (at 1 0) (size 0.6 0.6) (layers \"F.Cu\") (net \"GND\")))
              {extra})"
        ))
        .unwrap();
        check_board(&board, i).into_iter().filter(|c| c.kind.starts_with("plane_")).collect()
    }

    /// GND on In1 and +3V3 on In2 over the whole board, no outline; the
    /// regime comes from `stackup` (None: assumed, so unknown).
    fn regime_checks(extra: &str, stackup: Option<Stackup>) -> Vec<Check> {
        let board = konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
              (zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))
                (filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))))
              (zone (net \"+3V3\") (layers \"In2.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50)))
                (filled_polygon (layer \"In2.Cu\") (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))))
              {extra})"
        ))
        .unwrap();
        let i = DesignIntent { stackup, ..intent() };
        check_board(&board, &i).into_iter().filter(|c| c.kind == "plane_connection").collect()
    }

    const WIDE: Option<Stackup> = Some(Stackup { outer_copper_oz: 1.0, inner_copper_oz: 0.5, outer_dielectric_mm: 0.2104, er: 4.4 });
    const CLOSE: Option<Stackup> = Some(Stackup { outer_copper_oz: 1.0, inner_copper_oz: 0.5, outer_dielectric_mm: 0.55, er: 4.4 });

    #[test]
    fn capacitors_sharing_a_via_fail_but_only_the_one_left_without_its_own() {
        let c2 = fp("C2", 12.0, 10.0, &[("2", 0.0, 0.0, "GND")]);
        let tee = [seg("GND", "F.Cu", (10.0, 10.0), (11.0, 10.0)), seg("GND", "F.Cu", (11.0, 10.0), (12.0, 10.0)), seg("GND", "F.Cu", (11.0, 10.0), (11.0, 11.0)), via(11.0, 11.0)].join(" ");
        let all = all_checks(&format!("{c2} {tee}"), &intent());
        let fails: Vec<&Check> = ["C1.2", "C2.2"].iter().map(|p| pad_check(&all, p)).filter(|c| c.status == "fail").collect();
        assert_eq!(fails.len(), 1, "{all:?}");
        assert_eq!(fails[0].measured["connection"], "shared_via");
        assert!(fails[0].detail.contains("UG483"), "{}", fails[0].detail);
        // Two pads of the same part may share one.
        let u = fp("U1", 20.0, 10.0, &[("1", 0.0, 0.0, "GND"), ("2", 0.0, 1.0, "GND")]);
        let tee = [seg("GND", "F.Cu", (20.0, 10.0), (21.0, 10.5)), seg("GND", "F.Cu", (20.0, 11.0), (21.0, 10.5)), via(21.0, 10.5)].join(" ");
        let all = all_checks(&format!("{u} {tee}"), &intent());
        assert!(["U1.1", "U1.2"].iter().all(|p| pad_check(&all, p).status == "pass"), "{all:?}");
    }

    #[test]
    fn a_pad_with_a_via_of_its_own_passes_even_when_a_neighbour_routes_to_it() {
        // C1 has only VA; C2 reaches VA (0.5 mm) and its own VB (0.6 mm).
        let c2 = fp("C2", 12.0, 10.0, &[("2", 0.0, 0.0, "GND")]);
        let routed = [
            seg("GND", "F.Cu", (10.0, 10.0), (10.9, 10.0)),
            via(10.9, 10.0),
            seg("GND", "F.Cu", (12.0, 10.0), (10.9, 10.0)),
            seg("GND", "F.Cu", (12.0, 10.0), (12.0, 11.2)),
            via(12.0, 11.2),
        ]
        .join(" ");
        let all = all_checks(&format!("{c2} {routed}"), &intent());
        let (a, b) = (pad_check(&all, "C1.2"), pad_check(&all, "C2.2"));
        assert_eq!((a.status, b.status), ("pass", "pass"), "{all:?}");
        assert_eq!(a.measured["target"]["via"], json!([10.9, 10.0]));
        assert_eq!(b.measured["target"]["via"], json!([12.0, 11.2]));
    }

    #[test]
    fn a_capacitor_sharing_its_devices_via_follows_the_plane_regime() {
        // U1.5 (device) owns the via; C5.2 runs 0.6 mm to it.
        let parts = format!(
            "{} {} {}",
            fp("U1", 20.0, 10.0, &[("5", 0.0, 0.0, "GND"), ("6", 0.0, 3.0, "SIG"), ("7", 0.0, 6.0, "SIG")]),
            fp("C5", 21.2, 10.9, &[("2", 0.0, 0.0, "GND")]),
            [seg("GND", "F.Cu", (20.0, 10.0), (20.0, 10.9)), seg("GND", "F.Cu", (21.2, 10.9), (20.0, 10.9)), via(20.0, 10.9)].join(" ")
        );
        let c5 = |st: Option<Stackup>| regime_checks(&parts, st).into_iter().find(|c| c.measured["pad"] == "C5.2").unwrap();
        let wide = c5(WIDE);
        assert_eq!((wide.status, wide.measured["connection"].as_str()), ("pass", Some("shared_via_ok")), "{wide:?}");
        assert!(wide.detail.contains("optimal") && wide.detail.contains("widely-spaced"), "{}", wide.detail);
        assert_eq!(wide.required["regime"], "widely_spaced");
        assert!(wide.required["plane_spacing_mm"].as_f64().unwrap() > 0.5);
        let close = c5(CLOSE);
        assert_eq!((close.status, close.measured["connection"].as_str()), ("fail", Some("shared_via")), "{close:?}");
        assert!(close.detail.contains("closely-spaced"), "{}", close.detail);
        // Review B-L6: neither source decides it with the spacing unknown.
        let unknown = c5(None);
        assert_eq!(unknown.status, "unverified", "{unknown:?}");
        assert!(unknown.measured["warnings"][0].as_str().unwrap().contains("unknown"), "{unknown:?}");
        // On the other side of the board: fails whatever the spacing.
        let bottom = format!(
            "{} (footprint \"C\" (layer \"B.Cu\") (at 21.2 10.9) (property \"Reference\" \"C5\") (pad \"2\" smd rect (at 0 0) (size 0.6 0.6) (layers \"B.Cu\") (net \"GND\"))) {} {} {}",
            fp("U1", 20.0, 10.0, &[("5", 0.0, 0.0, "GND"), ("6", 0.0, 3.0, "SIG")]),
            seg("GND", "F.Cu", (20.0, 10.0), (20.0, 10.9)),
            seg("GND", "B.Cu", (21.2, 10.9), (20.0, 10.9)),
            via(20.0, 10.9)
        );
        let c = regime_checks(&bottom, WIDE).into_iter().find(|c| c.measured["pad"] == "C5.2").unwrap();
        assert_eq!((c.status, c.measured["connection"].as_str()), ("fail", Some("shared_via")), "{c:?}");
        assert!(c.detail.contains("opposite sides"), "{}", c.detail);
    }

    #[test]
    fn a_supply_pin_through_its_capacitors_pad_follows_the_regime_and_an_exposed_pad_is_a_way_down() {
        // U1.5 (+3V3) → C5.1's pad → C5's via: the device shares the cap's via.
        let parts = format!(
            "{} {} {}",
            fp("U1", 20.0, 10.0, &[("5", 0.0, 0.0, "+3V3"), ("6", 0.0, 3.0, "SIG")]),
            fp("C5", 21.0, 10.0, &[("1", 0.0, 0.0, "+3V3")]),
            [seg("+3V3", "F.Cu", (20.0, 10.0), (21.0, 10.0)), seg("+3V3", "F.Cu", (21.0, 10.0), (21.0, 10.9)), "(via (at 21 10.9) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"+3V3\"))".to_string()].join(" ")
        );
        let u1 = |st: Option<Stackup>| regime_checks(&parts, st).into_iter().find(|c| c.measured["pad"] == "U1.5").unwrap();
        let wide = u1(WIDE);
        assert_eq!((wide.status, wide.measured["connection"].as_str()), ("pass", Some("shared_pad_ok")), "{wide:?}");
        let close = u1(CLOSE);
        assert_eq!((close.status, close.measured["connection"].as_str()), ("fail", Some("daisy_chain")), "{close:?}");
        // A capacitor routed to an IC's exposed pad that has its own via.
        let ep = format!(
            "{} {} {} {}",
            fp("C6", 30.8, 10.0, &[("2", 0.0, 0.0, "GND")]),
            "(footprint \"QFN\" (layer \"F.Cu\") (at 33 10) (property \"Reference\" \"U2\") (pad \"57\" smd rect (at 0 0) (size 3 3) (layers \"F.Cu\") (net \"GND\")) (pad \"1\" smd rect (at -2 0) (size 0.3 0.8) (layers \"F.Cu\") (net \"SIG\")))",
            seg("GND", "F.Cu", (30.8, 10.0), (31.5, 10.0)),
            via(33.0, 10.0)
        );
        let c = regime_checks(&ep, CLOSE).into_iter().find(|c| c.measured["pad"] == "C6.2").unwrap();
        assert_eq!((c.status, c.measured["connection"].as_str()), ("pass", Some("shared_pad_ok")), "{c:?}");
        assert!(c.measured["warnings"][0].as_str().unwrap().contains("exposed pad"), "{c:?}");
    }

    #[test]
    fn the_tombstoning_warning_is_for_small_two_pad_parts_and_an_overlapping_annulus() {
        // Via centre 0.15 mm outside C1.2's edge: the annulus overlaps the pad.
        let c = c1(&format!("{} {}", seg("GND", "F.Cu", (10.0, 10.0), (10.45, 10.0)), via(10.45, 10.0)));
        assert_eq!(c.status, "pass");
        assert!(c.measured["warnings"][0].as_str().unwrap().contains("tombstone"), "{c:?}");
        // A QFN pin with a via in it: no tombstoning text.
        let u = fp("U1", 20.0, 10.0, &[("1", 0.0, 0.0, "GND"), ("2", 0.0, 1.0, "SIG"), ("3", 0.0, 2.0, "SIG")]);
        let all = all_checks(&format!("{u} {}", via(20.0, 10.0)), &intent());
        assert!(pad_check(&all, "U1.1").measured.get("warnings").is_none(), "{all:?}");
    }

    #[test]
    fn a_small_inner_pour_is_not_a_plane_and_a_via_to_an_island_does_not_count() {
        let board = |extra: &str| {
            konnect_sexp::parse_sexp(&format!(
                "(kicad_pcb (general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))
                  (gr_rect (start 0 0) (end 50 50) (layer \"Edge.Cuts\"))
                  (zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 30 0) (xy 30 50) (xy 0 50))))
                  (zone (net \"+5V\") (layers \"In2.Cu\") (polygon (pts (xy 40 40) (xy 45 40) (xy 45 45) (xy 40 45))))
                  (zone (net \"GND\") (layers \"B.Cu\") (polygon (pts (xy 39 9) (xy 41 9) (xy 41 11) (xy 39 11))))
                  {extra})"
            ))
            .unwrap()
        };
        let parts = format!("{} {}", fp("C1", 40.0, 10.0, &[("2", -1.0, 0.0, "GND")]), fp("C2", 42.0, 42.0, &[("1", 0.0, 0.0, "+5V")]));
        // C1.2's via sits outside the In1 plane, on the small B.Cu island only.
        let tree = board(&format!("{parts} {} {}", seg("GND", "F.Cu", (39.0, 10.0), (40.0, 10.0)), via(40.0, 10.0)));
        let checks: Vec<Check> = check_board(&tree, &intent()).into_iter().filter(|c| c.kind == "plane_connection").collect();
        assert!(checks.iter().all(|c| c.measured["net"] != "+5V"), "+5V is not a plane net: {checks:?}");
        let c = checks.iter().find(|c| c.measured["pad"] == "C1.2").unwrap();
        assert_eq!(c.measured["connection"], "no_via", "{c:?}");
        assert_eq!(c.required["plane_layers"], json!(["In1.Cu"]));
        // The intent can name the plane layer.
        let mut i = intent();
        i.nets.insert("+5V".into(), NetIntent { role: "plane".into(), plane_layers: vec!["In2.Cu".into()], ..Default::default() });
        assert!(check_board(&tree, &i).iter().any(|c| c.kind == "plane_connection" && c.measured["net"] == "+5V"));
    }

    #[test]
    fn round_pads_join_by_their_real_shape() {
        // A 1 mm round pad: a track end in its bounding square's corner is not on it.
        let p = "(footprint \"TP\" (layer \"F.Cu\") (at 30 10) (property \"Reference\" \"TP1\") (pad \"1\" smd circle (at 0 0) (size 1 1) (layers \"F.Cu\") (net \"GND\")))";
        // (0.18 mm off the circle: past the 0.15 mm half width of the track,
        // whose copper would otherwise overlap the pad and join it.)
        let corner = format!("{p} {} {}", seg("GND", "F.Cu", (30.48, 10.48), (31.0, 10.48)), via(31.0, 10.48));
        let c = pad_check(&all_checks(&corner, &intent()), "TP1.1").clone();
        assert_eq!(c.measured["connection"], "none", "{c:?}");
        // A track grazing past the circle without touching it.
        let graze = format!("{p} {} {}", seg("GND", "F.Cu", (29.0, 10.6), (31.0, 10.6)), via(31.0, 10.6));
        assert_eq!(pad_check(&all_checks(&graze, &intent()), "TP1.1").measured["connection"], "none");
        // Ending inside the circle does join.
        let inside = format!("{p} {} {}", seg("GND", "F.Cu", (30.3, 10.0), (31.0, 10.0)), via(31.0, 10.0));
        assert_eq!(pad_check(&all_checks(&inside, &intent()), "TP1.1").status, "pass");
    }

    #[test]
    fn a_bad_limit_or_an_exception_naming_a_missing_part_is_flagged() {
        let i = DesignIntent { max_plane_stub_mm: Some(f64::NAN), ..intent() };
        let c = checks_with(&via(10.0, 10.0), &i).remove(0);
        assert_eq!((c.status, c.measured["connection"].as_str()), ("unverified", Some("invalid_limit")), "{c:?}");
        let all = all_checks("", &with(vec![PlaneException::Datasheet { pad: Some("U9.3".into()), net: None, rule: "r".into(), source: "s".into() }]));
        let c = exception_check(&all);
        assert_eq!(c.status, "fail", "{c:?}");
        assert!(c.detail.contains("reference U9"), "{}", c.detail);
        // A pin the part does not have.
        let all = all_checks("", &with(vec![PlaneException::Datasheet { pad: Some("C1.7".into()), net: None, rule: "r".into(), source: "s".into() }]));
        assert!(exception_check(&all).detail.contains("pin C1.7"));
    }

    fn hot_loop(min_vias: Option<u32>) -> PlaneException {
        PlaneException::SwitchingHotLoop {
            regulator: "U3".into(),
            input_caps: vec!["C20".into()],
            pgnd_pins: vec!["U3.7".into()],
            max_path_mm: None,
            min_vias,
            source: "TI LMR33630 §10.1".into(),
            reason: None,
        }
    }

    #[test]
    fn switching_hot_loop_checks_the_cap_to_pgnd_path_and_the_pgnd_vias() {
        let parts = format!("{} {}", fp("U3", 20.0, 10.0, &[("7", 0.0, 0.0, "GND")]), fp("C20", 22.0, 10.0, &[("2", 0.0, 0.0, "GND")]));
        let routed = format!("{parts} {} {} {}", seg("GND", "F.Cu", (22.0, 10.0), (20.0, 10.0)), via(20.0, 11.0), via(20.0, 9.0));
        let all = all_checks(&routed, &with(vec![hot_loop(None)]));
        let c = pad_check(&all, "C20.2");
        assert_eq!(c.status, "excepted_pass", "{c:?}");
        assert_eq!(c.measured["exception"]["path_mm"], json!(2.0));
        assert_eq!(c.measured["exception"]["plane_vias_at_pgnd"], json!(2));
        assert_eq!(exception_check(&all).status, "pass");
        // One via short of min_vias: both fail.
        let all = all_checks(&routed, &with(vec![hot_loop(Some(3))]));
        assert_eq!(pad_check(&all, "C20.2").status, "excepted_fail");
        assert_eq!(exception_check(&all).status, "fail");
        // A loop closed through a via (other layer) fails the same-layer rule.
        let detour = format!(
            "{parts} {} {} {} (via (at 22 12) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\")) (via (at 20 12) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\")) {} {}",
            seg("GND", "F.Cu", (22.0, 10.0), (22.0, 12.0)),
            seg("GND", "B.Cu", (22.0, 12.0), (20.0, 12.0)),
            seg("GND", "F.Cu", (20.0, 12.0), (20.0, 10.0)),
            via(20.0, 11.0),
            via(20.0, 9.0)
        );
        let c = pad_check(&all_checks(&detour, &with(vec![hot_loop(None)])), "C20.2").clone();
        assert_eq!(c.status, "excepted_fail", "{c:?}");
    }

    #[test]
    fn crystal_local_ground_checks_the_return_to_the_vss_pin() {
        let parts = format!(
            "{} {} {}",
            fp("Y1", 30.0, 14.0, &[("1", 0.0, 0.0, "XI")]),
            fp("C3", 30.0, 10.0, &[("2", 0.0, 0.0, "GND")]),
            fp("U1", 33.0, 10.0, &[("47", 0.0, 0.0, "GND")])
        );
        let e = PlaneException::CrystalLocalGround { crystal: "Y1".into(), load_caps: vec!["C3".into()], vss_pin: "U1.47".into(), max_path_mm: None, source: "ST AN2867 §5".into(), reason: None };
        let all = all_checks(&format!("{parts} {}", seg("GND", "F.Cu", (30.0, 10.0), (33.0, 10.0))), &with(vec![e.clone()]));
        let c = pad_check(&all, "C3.2");
        assert_eq!(c.status, "excepted_pass", "{c:?}");
        assert_eq!(c.measured["exception"]["path_mm"], json!(3.0));
        assert!(exception_check(&all).detail.contains("not retrieved"));
        let all = all_checks(&parts, &with(vec![e]));
        let c = pad_check(&all, "C3.2");
        assert_eq!(c.status, "excepted_fail", "{c:?}");
        assert!(c.detail.contains("no copper path"), "{}", c.detail);
    }

    #[test]
    fn split_ground_needs_exactly_one_tie_at_the_converter() {
        let u5 = fp("U5", 30.0, 30.0, &[("4", 0.0, 0.0, "AGND"), ("9", 1.0, 0.0, "GND")]);
        let pins = |extra: &str, allowed: Vec<String>| {
            let e = PlaneException::SplitGround { analog_net: "AGND".into(), digital_net: "GND".into(), tie: "U5.4|U5.9".into(), converter: None, max_tie_mm: None, allowed_bridges: allowed, source: "ADS1115 DS §10".into(), reason: None };
            exception_check(&all_checks(&format!("{u5} {extra}"), &with(vec![e]))).clone()
        };
        let both = |r: &str, x: f64| fp(r, x, 30.0, &[("1", 0.0, 0.0, "AGND"), ("2", 1.0, 0.0, "GND")]);
        let c = pins("", vec![]);
        assert_eq!(c.status, "pass", "{c:?}");
        assert!(c.detail.contains("MT-031"), "{}", c.detail);
        // A capacitor between the nets is not a tie.
        let c = pins(&both("C9", 35.0), vec![]);
        assert_eq!(c.status, "pass", "{c:?}");
        assert_eq!(c.measured["other_parts_on_both_nets"], json!(["C9"]));
        // A 0 Ω, a solder bridge or a connector on both nets is a second tie...
        for r in ["R9", "SB1", "J2", "W1"] {
            let c = pins(&both(r, 40.0), vec![]);
            assert_eq!(c.status, "fail", "{r}: {c:?}");
            assert!(c.detail.contains(r), "{}", c.detail);
        }
        // ...unless the user lists it as not a tie.
        assert_eq!(pins(&both("J2", 40.0), vec!["J2".into()]).status, "pass");
        // A net-tie part must sit at the converter.
        let tie_at = |x: f64| {
            let e = PlaneException::SplitGround { analog_net: "AGND".into(), digital_net: "GND".into(), tie: "NT1".into(), converter: Some("U5".into()), max_tie_mm: None, allowed_bridges: vec![], source: "s".into(), reason: None };
            exception_check(&all_checks(&format!("{u5} {}", fp("NT1", x, 32.0, &[("1", 0.0, 0.0, "AGND"), ("2", 1.0, 0.0, "GND")])), &with(vec![e]))).clone()
        };
        assert_eq!(tie_at(30.0).status, "pass");
        let far = tie_at(45.0);
        assert_eq!(far.status, "fail", "{far:?}");
        assert!(far.detail.contains("at the package"), "{}", far.detail);
    }

    #[test]
    fn no_plane_checks_each_pad_has_its_own_trace_to_the_star_point() {
        let parts = format!(
            "{} {} {}",
            fp("J1", 40.0, 20.0, &[("2", 0.0, 0.0, "GNDX")]),
            fp("C7", 40.0, 10.0, &[("2", 0.0, 0.0, "GNDX")]),
            fp("C8", 44.0, 10.0, &[("2", 0.0, 0.0, "GNDX")])
        );
        // C7 runs to the star; C8 only reaches it through C7's pad.
        let routed = format!("{parts} {} {}", seg("GNDX", "F.Cu", (40.0, 10.0), (40.0, 20.0)), seg("GNDX", "F.Cu", (44.0, 10.0), (40.0, 10.0)));
        let e = |star: Option<&str>| PlaneException::NoPlane { net: "GNDX".into(), star_point: star.map(str::to_string), max_path_mm: None, source: "2-layer board".into(), reason: None };
        let all = all_checks(&routed, &with(vec![e(Some("J1.2"))]));
        let c = pad_check(&all, "C7.2");
        assert_eq!(c.status, "excepted_pass", "{c:?}");
        assert_eq!(c.measured["exception"]["path_mm"], json!(10.0));
        assert_eq!(pad_check(&all, "C8.2").status, "excepted_fail");
        assert_eq!(exception_check(&all).status, "fail");
        // Without a star point the plane rule is reported not applicable.
        let all = all_checks(&routed, &with(vec![e(None)]));
        let c = pad_check(&all, "C7.2");
        assert_eq!(c.status, "excepted_unverified");
        assert!(c.detail.contains("does not apply"), "{}", c.detail);
    }

    #[test]
    fn a_datasheet_exception_echoes_its_rule_and_needs_a_source() {
        let e = PlaneException::Datasheet { pad: Some("C1".into()), net: None, rule: "GND pin to the shield pour only".into(), source: "XYZ DS §9.2".into() };
        let all = all_checks(&seg("GND", "F.Cu", (10.0, 10.0), (20.0, 10.0)), &with(vec![e]));
        let c = pad_check(&all, "C1.2");
        assert_eq!(c.status, "excepted_unverified", "{c:?}");
        assert!(c.detail.contains("shield pour only") && c.detail.contains("XYZ DS") && c.detail.contains("would give fail"), "{}", c.detail);
        // The +3V3 pad is not on a plane net, so a part-wide datasheet exception leaves it alone.
        assert!(all.iter().all(|c| c.measured["pad"] != "C1.1"));
        for bad in [
            PlaneException::Datasheet { pad: Some("C1".into()), net: None, rule: "x".into(), source: " ".into() },
            PlaneException::Datasheet { pad: None, net: None, rule: "x".into(), source: "s".into() },
            PlaneException::Datasheet { pad: None, net: Some("GND".into()), rule: "x".into(), source: "s".into() },
            PlaneException::Datasheet { pad: Some("C1".into()), net: None, rule: "".into(), source: "s".into() },
        ] {
            assert!(with(vec![bad]).validate().is_err());
        }
    }

    #[test]
    fn a_through_hole_pad_is_owned_like_a_via() {
        // C1 and C2 both reach the plane only through J1's through-hole GND pin.
        let j1 = "(footprint \"J\" (layer \"F.Cu\") (at 11.6 10) (property \"Reference\" \"J1\") (pad \"1\" thru_hole circle (at 0 0) (size 1.7 1.7) (drill 1.0) (layers \"*.Cu\") (net \"GND\")))";
        let c2 = fp("C2", 13.2, 10.0, &[("2", 0.0, 0.0, "GND")]);
        let routed = format!("{j1} {c2} {} {}", seg("GND", "F.Cu", (10.0, 10.0), (11.6, 10.0)), seg("GND", "F.Cu", (13.2, 10.0), (11.6, 10.0)));
        let all = all_checks(&routed, &intent());
        let (a, b) = (pad_check(&all, "C1.2"), pad_check(&all, "C2.2"));
        let statuses = [a.status, b.status];
        assert!(statuses.contains(&"pass") && statuses.contains(&"fail"), "{all:?}");
        let failed = if a.status == "fail" { a } else { b };
        assert!(failed.detail.contains("UG483"), "{}", failed.detail);
        // The owner lists who shares its way down (review L2).
        let owner = if a.status == "pass" { a } else { b };
        assert_eq!(owner.measured["via_shared_with"].as_array().map(|v| v.len()), Some(1), "{owner:?}");
    }

    #[test]
    fn a_capacitor_sharing_with_an_unclassified_part_is_unverified_and_with_a_connector_fails() {
        let share = |r: &str| {
            let other = fp(r, 12.0, 10.0, &[("1", 0.0, 0.0, "GND"), ("2", 0.0, 3.0, "SIG")]);
            let tee = [seg("GND", "F.Cu", (12.0, 10.0), (11.0, 10.0)), seg("GND", "F.Cu", (10.0, 10.0), (11.0, 10.0)), seg("GND", "F.Cu", (11.0, 10.0), (11.0, 11.0)), via(11.0, 11.0)].join(" ");
            let all = all_checks(&format!("{other} {tee}"), &intent());
            [pad_check(&all, "C1.2").clone(), pad_check(&all, &format!("{r}.1")).clone()]
        };
        // Whichever got the via, the capacitor side of the pair is judged.
        let judged = |pair: [Check; 2]| pair.into_iter().find(|c| c.status != "pass").unwrap_or_else(|| panic!("one side must be judged"));
        let fb = judged(share("FB1"));
        assert_eq!((fb.status, fb.measured["connection"].as_str()), ("unverified", Some("shared_via")), "{fb:?}");
        let j = judged(share("J2"));
        assert_eq!(j.status, "fail", "{j:?}");
        assert!(j.detail.contains("connector"), "{}", j.detail);
    }

    #[test]
    fn a_split_ground_tie_part_needs_a_converter_and_an_empty_board_says_so() {
        let e = PlaneException::SplitGround { analog_net: "AGND".into(), digital_net: "GND".into(), tie: "NT1".into(), converter: None, max_tie_mm: None, allowed_bridges: vec![], source: "s".into(), reason: None };
        assert!(with(vec![e]).validate().unwrap_err().contains("converter"));
        let summary = plane_connection_summary(&[]);
        assert!(summary["note"].as_str().unwrap().contains("no plane nets found"), "{summary}");
    }

    #[test]
    fn the_hot_loop_finds_a_same_layer_path_even_when_a_via_path_is_shorter() {
        let parts = format!("{} {}", fp("U3", 20.0, 10.0, &[("7", 0.0, 0.0, "GND")]), fp("C20", 22.0, 10.0, &[("2", 0.0, 0.0, "GND")]));
        let blind = |x: f64| format!("(via (at {x} 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"In1.Cu\") (net \"GND\"))");
        let routed = format!(
            "{parts} {} {} {} {} {} {} {} {} {} {}",
            seg("GND", "F.Cu", (22.0, 10.0), (22.0, 10.6)),
            seg("GND", "F.Cu", (22.0, 10.6), (20.0, 10.6)),
            seg("GND", "F.Cu", (20.0, 10.6), (20.0, 10.0)),
            seg("GND", "F.Cu", (22.0, 10.0), (21.7, 10.0)),
            blind(21.7),
            seg("GND", "In1.Cu", (21.7, 10.0), (20.3, 10.0)),
            blind(20.3),
            seg("GND", "F.Cu", (20.3, 10.0), (20.0, 10.0)),
            via(20.0, 11.5),
            via(19.0, 10.0)
        );
        let e = PlaneException::SwitchingHotLoop { regulator: "U3".into(), input_caps: vec!["C20".into()], pgnd_pins: vec!["U3.7".into()], max_path_mm: Some(3.5), min_vias: Some(2), source: "s".into(), reason: None };
        let c = pad_check(&all_checks(&routed, &with(vec![e])), "C20.2").clone();
        assert_eq!(c.status, "excepted_pass", "{c:?}");
        assert_eq!((c.measured["exception"]["path_mm"].clone(), c.measured["exception"]["vias"].clone()), (json!(3.2), json!(0)));
    }

    #[test]
    fn vendor_reference_ground_joins_the_named_chip_pin_on_its_own_layer() {
        let parts = format!("{} {}", fp("U1", 20.0, 10.0, &[("F23", 0.0, 0.0, "GND")]), fp("C3", 22.0, 10.0, &[("2", 0.0, 0.0, "GND")]));
        let e = PlaneException::VendorReferenceGround { pad: "C3.2".into(), via_pin: "U1.F23".into(), max_path_mm: None, source: "nRF52840 OPS v0.5 §56.8".into(), reason: None };
        let all = all_checks(&format!("{parts} {}", seg("GND", "F.Cu", (22.0, 10.0), (20.0, 10.0))), &with(vec![e.clone()]));
        let c = pad_check(&all, "C3.2");
        assert_eq!(c.status, "excepted_pass", "{c:?}");
        assert_eq!((c.measured["exception"]["path_mm"].clone(), c.measured["exception"]["vias"].clone()), (json!(2.0), json!(0)));
        assert!(exception_check(&all).detail.contains("nordic-nrf52840-ops-v0-5"));
        // Through a via, or not joined at all: fails.
        let via_path = format!(
            "{parts} {} {} {} (via (at 22 11) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\")) (via (at 20 11) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\"))",
            seg("GND", "F.Cu", (22.0, 10.0), (22.0, 11.0)),
            seg("GND", "B.Cu", (22.0, 11.0), (20.0, 11.0)),
            seg("GND", "F.Cu", (20.0, 11.0), (20.0, 10.0))
        );
        assert_eq!(pad_check(&all_checks(&via_path, &with(vec![e.clone()])), "C3.2").status, "excepted_fail");
        assert_eq!(pad_check(&all_checks(&parts, &with(vec![e])), "C3.2").status, "excepted_fail");
    }

    #[test]
    fn worked_examples_parse_and_unknown_fields_or_missing_sources_are_refused() {
        let examples = r#"[
          {"kind": "switching_hot_loop", "regulator": "U3", "input_caps": ["C20", "C21"], "pgnd_pins": ["U3.7"], "source": "TI LMR33630 datasheet §10.1"},
          {"kind": "crystal_local_ground", "crystal": "Y1", "load_caps": ["C3", "C4"], "vss_pin": "U1.47", "source": "ST AN2867 §5"},
          {"kind": "split_ground", "analog_net": "AGND", "digital_net": "GND", "tie": "U5.4|U5.9", "source": "ADS1115 datasheet §10"},
          {"kind": "no_plane", "net": "GND", "star_point": "J1.2", "source": "2-layer board"},
          {"kind": "vendor_reference_ground", "pad": "C3.2", "via_pin": "U1.F23", "source": "nRF52840 OPS v0.5 §56.8"},
          {"kind": "datasheet", "pad": "U2.5", "rule": "EP to the shield pour only", "source": "XYZ datasheet §9.2"}
        ]"#;
        let list: Vec<PlaneException> = serde_json::from_str(examples).unwrap();
        let i = with(list);
        assert!(i.validate().is_ok(), "{:?}", i.validate());
        assert_eq!(i.plane_exceptions.iter().map(|e| e.kind()).collect::<Vec<_>>(), ["switching_hot_loop", "crystal_local_ground", "split_ground", "no_plane", "vendor_reference_ground", "datasheet"]);
        assert!(serde_json::from_str::<PlaneException>(r#"{"kind": "no_plane", "net": "GND", "star": "J1.2", "source": "s"}"#).is_err());
        assert!(serde_json::from_str::<PlaneException>(r#"{"kind": "no_plane", "net": "GND"}"#).is_err());
        assert!(serde_json::from_str::<PlaneException>(r#"{"kind": "waiver", "source": "s"}"#).is_err());
        // Old intent files still load.
        let old = r#"{"schema":1,"nets":{"GND":{"role":"plane"}},"ties":[{"part":"C1","to":"U1","max_mm":2}]}"#;
        let i: DesignIntent = serde_json::from_str(old).unwrap();
        assert!(i.plane_exceptions.is_empty() && i.max_plane_stub_mm.is_none());
    }

    #[test]
    fn set_design_intent_writes_exceptions_and_refuses_unknown_parts_on_the_saved_board() {
        let dir = tempfile::tempdir().unwrap();
        let pro = dir.path().join("b.kicad_pro");
        std::fs::write(&pro, "{}").unwrap();
        let call = |args: Value| -> (bool, Value) {
            let res = handle_set_design_intent(&args).unwrap();
            let crate::mcp::protocol::ToolContent::Text { text } = &res.content[0] else { panic!() };
            (res.is_error, serde_json::from_str(text).unwrap_or(Value::Null))
        };
        let e = json!([{"kind": "datasheet", "pad": "C1.2", "rule": "r", "source": "s"}]);
        let (err, out) = call(json!({"project": pro, "max_plane_stub_mm": 1.2, "plane_exceptions": e}));
        assert!(!err, "{out}");
        assert_eq!(out["plane_connection"]["max_stub_mm"], json!(1.2));
        assert_eq!(out["plane_connection"]["exceptions"][0]["kind"], "datasheet");
        assert!(out["plane_connection"]["default_source"].as_str().unwrap().contains("Konnect judgement"));
        let (_, out) = call(json!({"project": pro, "max_plane_stub_mm": null}));
        assert!(out["plane_connection"]["max_stub_mm"].is_null(), "{out}");
        // With a saved board, a part it lacks is refused.
        std::fs::write(dir.path().join("b.kicad_pcb"), format!("(kicad_pcb (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal)) {})", fp("C1", 9.0, 10.0, &[("2", 1.0, 0.0, "GND")]))).unwrap();
        assert!(!call(json!({"project": pro, "plane_exceptions": e})).0);
        let (err, _) = call(json!({"project": pro, "plane_exceptions": [{"kind": "datasheet", "pad": "U9.2", "rule": "r", "source": "s"}]}));
        assert!(err);
        let (err, _) = call(json!({"project": pro, "plane_exceptions": [{"kind": "datasheet", "pad": "C1.2", "rule": "r"}]}));
        assert!(err, "missing source refused");
    }
}

#[cfg(test)]
mod third_review_tests {
    //! Pass 21: the third review of the Tier 1 work (one test per finding).
    use super::*;

    const LAYERS4: &str = "(general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) (6 \"In2.Cu\" signal) (2 \"B.Cu\" signal))";
    const LAYERS2: &str = "(general (thickness 1.6)) (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))";

    fn square(x0: f64, y0: f64, x1: f64, y1: f64) -> String {
        format!("(pts (xy {x0} {y0}) (xy {x1} {y0}) (xy {x1} {y1}) (xy {x0} {y1}))")
    }

    /// A `net` zone on `layers`, filled with `pieces` (layer, x0, y0, x1, y1).
    fn zone(net: &str, layers: &[&str], outline: (f64, f64, f64, f64), pieces: &[(&str, f64, f64, f64, f64)]) -> String {
        let ls: String = layers.iter().map(|l| format!(" \"{l}\"")).collect();
        let fills: String = pieces.iter().map(|(l, a, b, c, d)| format!(" (filled_polygon (layer \"{l}\") {})", square(*a, *b, *c, *d))).collect();
        format!("(zone (net \"{net}\") (layers{ls}) (polygon {}){fills})", square(outline.0, outline.1, outline.2, outline.3))
    }

    /// GND filled over the whole 50 mm square on In1 and In2.
    fn gnd_planes() -> String {
        zone("GND", &["In1.Cu", "In2.Cu"], (0.0, 0.0, 50.0, 50.0), &[("In1.Cu", 0.0, 0.0, 50.0, 50.0), ("In2.Cu", 0.0, 0.0, 50.0, 50.0)])
    }

    fn seg(net: &str, layer: &str, w: f64, (x1, y1): (f64, f64), (x2, y2): (f64, f64)) -> String {
        format!("(segment (start {x1} {y1}) (end {x2} {y2}) (width {w}) (layer \"{layer}\") (net \"{net}\"))")
    }

    fn via_on(net: &str, (x, y): (f64, f64), from: &str, to: &str) -> String {
        format!("(via (at {x} {y}) (size 0.6) (drill 0.3) (layers \"{from}\" \"{to}\") (net \"{net}\"))")
    }

    fn via(net: &str, at: (f64, f64)) -> String {
        via_on(net, at, "F.Cu", "B.Cu")
    }

    /// A footprint on `side` with 0.6 mm square surface pads (number, net, dx, dy).
    fn part(reference: &str, side: &str, (x, y): (f64, f64), pads: &[(&str, &str, f64, f64)]) -> String {
        let pads: String = pads.iter().map(|(n, net, dx, dy)| format!("(pad \"{n}\" smd rect (at {dx} {dy}) (size 0.6 0.6) (layers \"{side}\") (net \"{net}\"))")).collect();
        format!("(footprint \"X\" (layer \"{side}\") (at {x} {y}) (property \"Reference\" \"{reference}\") {pads})")
    }

    fn board(layers: &str, body: &str) -> SexpNode {
        konnect_sexp::parse_sexp(&format!("(kicad_pcb {layers} {body})")).unwrap()
    }

    fn intent() -> DesignIntent {
        DesignIntent { schema: 1, ..Default::default() }
    }

    fn plane_pad(tree: &SexpNode, i: &DesignIntent, pad: &str) -> Check {
        check_board(tree, i).into_iter().find(|c| c.kind == "plane_connection" && c.measured["pad"] == pad).unwrap_or_else(|| panic!("no plane_connection check for {pad}"))
    }

    fn with(e: PlaneException) -> DesignIntent {
        DesignIntent { plane_exceptions: vec![e], ..intent() }
    }

    // ── #1 ─────────────────────────────────────────────────────────────

    /// A pour on the cap's side is no same-layer join to a PGND pin on the
    /// other side, however their outlines overlap in 2-D.
    #[test]
    fn a_pour_on_the_other_side_does_not_join_a_hot_loop_or_a_local_ground() {
        let u3 = part("U3", "F.Cu", (20.0, 10.0), &[("7", "GND", 0.0, 0.0)]);
        let c20 = part("C20", "B.Cu", (20.0, 10.0), &[("2", "GND", 0.0, 0.0)]);
        let bottom = zone("GND", &["B.Cu"], (15.0, 5.0, 25.0, 15.0), &[("B.Cu", 15.0, 5.0, 25.0, 15.0)]);
        let body = format!("{} {bottom} {u3} {c20} {} {}", gnd_planes(), via("GND", (20.0, 11.0)), via("GND", (20.0, 9.0)));
        let hot = PlaneException::SwitchingHotLoop { regulator: "U3".into(), input_caps: vec!["C20".into()], pgnd_pins: vec!["U3.7".into()], max_path_mm: None, min_vias: None, source: "s".into(), reason: None };
        let c = plane_pad(&board(LAYERS4, &body), &with(hot), "C20.2");
        assert_eq!(c.status, "excepted_fail", "{c:?}");
        assert!(c.detail.contains("no same-layer join without a via"), "{}", c.detail);
        // The same with the cap on the PGND pin's side passes through the F.Cu pour.
        let top = bottom.replace("B.Cu", "F.Cu");
        let c20_top = part("C20", "F.Cu", (21.0, 10.0), &[("2", "GND", 0.0, 0.0)]);
        let body_top = format!("{} {top} {u3} {c20_top} {} {}", gnd_planes(), via("GND", (20.0, 11.0)), via("GND", (20.0, 9.0)));
        let hot = PlaneException::SwitchingHotLoop { regulator: "U3".into(), input_caps: vec!["C20".into()], pgnd_pins: vec!["U3.7".into()], max_path_mm: None, min_vias: None, source: "s".into(), reason: None };
        assert_eq!(plane_pad(&board(LAYERS4, &body_top), &with(hot), "C20.2").status, "excepted_pass");
        // crystal_local_ground (vias allowed): the bottom pour is no join to
        // the VSS pin on top, and no track joins them either.
        let u1 = part("U1", "F.Cu", (20.0, 10.0), &[("47", "GND", 0.0, 0.0)]);
        let c3 = part("C3", "B.Cu", (20.0, 10.0), &[("2", "GND", 0.0, 0.0)]);
        let y1 = part("Y1", "F.Cu", (30.0, 30.0), &[("1", "XI", 0.0, 0.0)]);
        let xtal = PlaneException::CrystalLocalGround { crystal: "Y1".into(), load_caps: vec!["C3".into()], vss_pin: "U1.47".into(), max_path_mm: None, source: "s".into(), reason: None };
        let c = plane_pad(&board(LAYERS4, &format!("{} {bottom} {u1} {c3} {y1}", gnd_planes())), &with(xtal), "C3.2");
        assert_eq!(c.status, "excepted_fail", "{c:?}");
    }

    /// Review G-M4: a hot loop joined through a top pour. Solid fill
    /// between the PGND pin and the cap: the straight 0.4 mm gap, pass. A
    /// slot in the fill between them: the way through the copper runs round
    /// the slot's end (about 8 mm) and fails; the reply gives both lengths.
    #[test]
    fn a_hot_loop_through_a_slotted_pour_is_measured_round_the_slot() {
        let u3 = part("U3", "F.Cu", (20.0, 10.0), &[("7", "GND", 0.0, 0.0)]);
        let c20 = part("C20", "F.Cu", (21.0, 10.0), &[("2", "GND", 0.0, 0.0)]);
        let hot = || PlaneException::SwitchingHotLoop { regulator: "U3".into(), input_caps: vec!["C20".into()], pgnd_pins: vec!["U3.7".into()], max_path_mm: Some(2.0), min_vias: None, source: "s".into(), reason: None };
        let solid = zone("GND", &["F.Cu"], (15.0, 5.0, 25.0, 15.0), &[("F.Cu", 15.0, 5.0, 25.0, 15.0)]);
        let vias = format!("{} {}", via("GND", (20.0, 11.0)), via("GND", (20.0, 9.0)));
        let c = plane_pad(&board(LAYERS4, &format!("{} {solid} {u3} {c20} {vias}", gnd_planes())), &with(hot()), "C20.2");
        assert_eq!(c.status, "excepted_pass", "{c:?}");
        let slotted = "(zone (net \"GND\") (layers \"F.Cu\") (polygon (pts (xy 15 5) (xy 25 5) (xy 25 15) (xy 15 15)))
            (filled_polygon (layer \"F.Cu\") (pts (xy 15 5) (xy 20.4 5) (xy 20.4 14) (xy 20.6 14) (xy 20.6 5) (xy 25 5) (xy 25 15) (xy 15 15))))";
        let c = plane_pad(&board(LAYERS4, &format!("{} {slotted} {u3} {c20} {vias}", gnd_planes())), &with(hot()), "C20.2");
        assert_eq!(c.status, "excepted_fail", "{c:?}");
        let text = format!("{c:?}");
        assert!(text.contains("pour_path_mm") && text.contains("through_fill"), "{text}");
        // Review M-1: a limit inside the measure's band is not a fail.
        let measured = &c.measured["exception"];
        let (path, band) = (measured["pour_path_mm"].as_f64().unwrap(), measured["pour_path_band_mm"].as_f64().unwrap());
        assert!(band > 0.0, "{c:?}");
        let near = || PlaneException::SwitchingHotLoop { regulator: "U3".into(), input_caps: vec!["C20".into()], pgnd_pins: vec!["U3.7".into()], max_path_mm: Some(path - band / 2.0), min_vias: None, source: "s".into(), reason: None };
        let c = plane_pad(&board(LAYERS4, &format!("{} {slotted} {u3} {c20} {vias}", gnd_planes())), &with(near()), "C20.2");
        assert!(c.status != "excepted_fail" && c.status.contains("unverified"), "{c:?}");
        assert!(c.detail.contains("less than the measure's uncertainty"), "{}", c.detail);
        // Past the band it fails.
        let far = || PlaneException::SwitchingHotLoop { regulator: "U3".into(), input_caps: vec!["C20".into()], pgnd_pins: vec!["U3.7".into()], max_path_mm: Some(path - band - 0.05), min_vias: None, source: "s".into(), reason: None };
        assert_eq!(plane_pad(&board(LAYERS4, &format!("{} {slotted} {u3} {c20} {vias}", gnd_planes())), &with(far()), "C20.2").status, "excepted_fail");
    }

    // ── #2 ─────────────────────────────────────────────────────────────

    /// AVR186's 1 pF is the node's: a stub left beside a short path counts.
    #[test]
    fn a_crystal_budget_counts_every_track_of_the_node() {
        let u1 = part("U1", "F.Cu", (10.0, 10.0), &[("5", "XI", 0.0, 0.0)]);
        let y1 = part("Y1", "F.Cu", (13.0, 10.0), &[("1", "XI", 0.0, 0.0)]);
        let path = seg("XI", "F.Cu", 0.2, (10.0, 10.0), (13.0, 10.0));
        let stub = seg("XI", "F.Cu", 0.2, (13.0, 10.0), (13.0, 25.0));
        let mut i = intent();
        i.ties.push(Tie { part: "Y1".into(), to: "U1".into(), pin: Some("5".into()), kind: Some("crystal".into()), ..Default::default() });
        let run = |body: String| check_board(&board(LAYERS4, &format!("{} {u1} {y1} {body}", gnd_planes())), &i).into_iter().find(|c| c.kind == "tie_path").unwrap();
        let short = run(path.clone());
        assert_eq!(short.status, "pass", "{short:?}");
        let c = run(format!("{path} {stub}"));
        assert_eq!(c.status, "fail", "{c:?}");
        // The path alone is still 3 mm, under the 6 mm guide and 0.5 pF.
        assert_eq!(c.measured["path_mm"], json!(3.0));
        assert!(c.measured["est_capacitance_pf"].as_f64().unwrap() < 0.5, "{c:?}");
        assert_eq!(c.measured["net_track_mm"], json!(18.0));
        assert!(c.measured["net_capacitance_pf"].as_f64().unwrap() > 0.5);
        assert!(c.detail.contains("on the whole node (18 mm of track, 0 vias)"), "{}", c.detail);
        // A via on the node adds its 0.4 pF.
        let with_via = run(format!("{path} {}", via("XI", (11.5, 10.0))));
        assert_eq!(with_via.measured["net_vias"], json!(1));
        assert_eq!(with_via.status, "fail", "{with_via:?}");
    }

    // ── #3 ─────────────────────────────────────────────────────────────

    /// UG483 p.30's via butted against the land, with no trace, joins the
    /// pad; so does a track end whose copper overlaps the pad edge.
    #[test]
    fn a_via_or_track_end_overlapping_a_pad_joins_it() {
        let c1 = part("C1", "F.Cu", (9.0, 10.0), &[("1", "+3V3", -1.0, 0.0), ("2", "GND", 1.0, 0.0)]);
        // Pad edge at 10.3; via centre at 10.5 (outside), its annulus to 10.2.
        let c = plane_pad(&board(LAYERS4, &format!("{} {c1} {}", gnd_planes(), via("GND", (10.5, 10.0)))), &intent(), "C1.2");
        assert_eq!((c.status, c.measured["stub_mm"].clone()), ("pass", json!(0.0)), "{c:?}");
        // A 0.3 mm track ending 0.1 mm outside the pad edge, its far end on a via.
        let c = plane_pad(&board(LAYERS4, &format!("{} {c1} {} {}", gnd_planes(), seg("GND", "F.Cu", 0.3, (10.4, 10.0), (11.4, 10.0)), via("GND", (11.4, 10.0)))), &intent(), "C1.2");
        assert_eq!(c.status, "pass", "{c:?}");
        // 0.4 mm of track outside the via's copper (the pad side is not in the pad).
        assert_eq!(c.measured["stub_mm"], json!(0.7));
        // Copper that stops short of the pad still does not join it.
        let c = plane_pad(&board(LAYERS4, &format!("{} {c1} {}", gnd_planes(), via("GND", (10.65, 10.0)))), &intent(), "C1.2");
        assert_eq!(c.measured["connection"], "none", "{c:?}");
    }

    // ── #4 ─────────────────────────────────────────────────────────────

    /// A via into a plane zone with no fill in the file, or only onto an
    /// island of it, is not a proven way down.
    #[test]
    fn a_via_to_an_unfilled_plane_or_an_island_is_unverified() {
        let c1 = part("C1", "F.Cu", (9.0, 10.0), &[("1", "+3V3", -1.0, 0.0), ("2", "GND", 1.0, 0.0)]);
        let filled = plane_pad(&board(LAYERS4, &format!("{} {c1} {}", gnd_planes(), via("GND", (10.0, 10.0)))), &intent(), "C1.2");
        assert_eq!(filled.status, "pass", "{filled:?}");
        let outline = "(zone (net \"GND\") (layers \"In1.Cu\" \"In2.Cu\") (polygon (pts (xy 0 0) (xy 50 0) (xy 50 50) (xy 0 50))))";
        let c = plane_pad(&board(LAYERS4, &format!("{outline} {c1} {}", via("GND", (10.0, 10.0)))), &intent(), "C1.2");
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("no fill in the file"), "{}", c.detail);
        // Main piece below y = 8, an island around the pad.
        let island = zone("GND", &["In1.Cu", "In2.Cu"], (0.0, 0.0, 50.0, 50.0), &[("In1.Cu", 0.0, 0.0, 50.0, 8.0), ("In1.Cu", 9.0, 9.0, 11.0, 11.0), ("In2.Cu", 0.0, 0.0, 50.0, 8.0), ("In2.Cu", 9.0, 9.0, 11.0, 11.0)]);
        let c = plane_pad(&board(LAYERS4, &format!("{island} {c1} {}", via("GND", (10.0, 10.0)))), &intent(), "C1.2");
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("smaller piece"), "{}", c.detail);
        // The hot loop's PGND vias: into an unfilled plane they do not count as proven.
        let u3 = part("U3", "F.Cu", (20.0, 10.0), &[("7", "GND", 0.0, 0.0)]);
        let c20 = part("C20", "F.Cu", (22.0, 10.0), &[("2", "GND", 0.0, 0.0)]);
        let routed = format!("{u3} {c20} {} {} {}", seg("GND", "F.Cu", 0.3, (22.0, 10.0), (20.0, 10.0)), via("GND", (20.0, 11.0)), via("GND", (20.0, 9.0)));
        let hot = || PlaneException::SwitchingHotLoop { regulator: "U3".into(), input_caps: vec!["C20".into()], pgnd_pins: vec!["U3.7".into()], max_path_mm: None, min_vias: None, source: "s".into(), reason: None };
        assert_eq!(plane_pad(&board(LAYERS4, &format!("{} {routed}", gnd_planes())), &with(hot()), "C20.2").status, "excepted_pass");
        let c = plane_pad(&board(LAYERS4, &format!("{outline} {routed}")), &with(hot()), "C20.2");
        assert_eq!(c.status, "excepted_unverified", "{c:?}");
    }

    // ── #5 ─────────────────────────────────────────────────────────────

    /// A [V1, V2], B [V2, V3], C [V1, V2]: greedy first choice leaves C
    /// sharing; a matching gives all three their own via.
    #[test]
    fn ways_down_are_matched_not_handed_out_greedily() {
        let (v1, v2, v3) = ((10.0, 10.0), (12.0, 10.0), (14.0, 10.0));
        let (a, b, c) = ((10.6, 11.0), (12.6, 11.0), (11.0, 9.0));
        let mut body = gnd_planes();
        for (r, at) in [("C11", a), ("C12", b), ("C13", c)] {
            body.push_str(&part(r, "F.Cu", at, &[("2", "GND", 0.0, 0.0)]));
        }
        for v in [v1, v2, v3] {
            body.push_str(&via("GND", v));
        }
        for (from, to) in [(a, v1), (a, v2), (b, v2), (b, v3), (c, v1), (c, v2)] {
            body.push_str(&seg("GND", "F.Cu", 0.3, from, to));
        }
        let tree = board(LAYERS4, &body);
        let checks: Vec<Check> = check_board(&tree, &intent()).into_iter().filter(|c| c.kind == "plane_connection").collect();
        assert_eq!(checks.len(), 3);
        for c in &checks {
            assert_eq!(c.status, "pass", "{c:?}");
            assert!(c.measured.get("via_shared_with").is_none(), "{c:?}");
        }
        // Each its own via, from its own choices (C13 has two equal ones,
        // so more than one perfect matching exists).
        let via_of = |pad: &str| checks.iter().find(|c| c.measured["pad"] == pad).unwrap().measured["target"]["via"].clone();
        let got = [via_of("C11.2"), via_of("C12.2"), via_of("C13.2")];
        let set: BTreeSet<String> = got.iter().map(Value::to_string).collect();
        assert_eq!(set.len(), 3, "{got:?}");
        assert!([json!([10.0, 10.0]), json!([12.0, 10.0])].contains(&got[0]) && [json!([12.0, 10.0]), json!([14.0, 10.0])].contains(&got[1]), "{got:?}");
        // The same answer every time (ties are broken by the target, not hash order).
        for _ in 0..5 {
            let again: Vec<Value> = check_board(&tree, &intent()).into_iter().filter(|c| c.kind == "plane_connection").map(|c| c.measured["target"]["via"].clone()).collect();
            assert_eq!(again, checks.iter().map(|c| c.measured["target"]["via"].clone()).collect::<Vec<_>>());
        }
    }

    /// Pass 32 (#16, eth U6.9 / C39.1): two vias 0.02 mm apart are one
    /// way down. Before, each pad "passed on its own via"; now one of them
    /// shares (and the sharing rules judge it), and the merge is named.
    #[test]
    fn overlapping_vias_are_one_way_down_not_one_each() {
        let c1 = part("C1", "F.Cu", (10.0, 10.0), &[("2", "GND", 0.0, 0.0)]);
        let c2 = part("C2", "F.Cu", (12.0, 10.0), &[("2", "GND", 0.0, 0.0)]);
        let (va, vb) = ((11.0, 11.0), (11.02, 11.0));
        let routed = format!("{c1} {c2} {} {} {} {}", via("GND", va), via("GND", vb), seg("GND", "F.Cu", 0.3, (10.0, 10.0), va), seg("GND", "F.Cu", 0.3, (12.0, 10.0), vb));
        let tree = board(LAYERS4, &format!("{} {routed}", gnd_planes()));
        let checks: Vec<Check> = check_board(&tree, &intent()).into_iter().filter(|c| c.kind == "plane_connection").collect();
        assert_eq!(checks.len(), 2);
        let shared: Vec<&Check> = checks.iter().filter(|c| c.measured.get("via_shared_with").is_some()).collect();
        assert_eq!(shared.len(), 2, "both pads see the one site as shared: {checks:?}");
        assert!(checks.iter().all(|c| c.measured["via_merged"].as_str().is_some_and(|n| n.contains("one way down") && n.contains("0.02 mm apart"))), "{checks:?}");
        assert!(checks.iter().any(|c| c.status != "pass"), "two capacitors never share a via: {checks:?}");
        assert!(checks.iter().all(|c| c.measured["warnings"].to_string().contains("drill on a drill")), "{checks:?}");
        // Review L2: one pad on two coincident vias passes, with the warning.
        let dup = format!("{c1} {} {} {}", via("GND", va), via("GND", vb), seg("GND", "F.Cu", 0.3, (10.0, 10.0), va));
        let tree = board(LAYERS4, &format!("{} {dup}", gnd_planes()));
        let one = check_board(&tree, &intent()).into_iter().find(|c| c.kind == "plane_connection").unwrap();
        assert_eq!(one.status, "pass", "{one:?}");
        assert!(one.measured["warnings"].to_string().contains("delete all but one"), "{one:?}");
        // Vias 0.6 mm apart (copper clear) stay two ways down: each passes.
        let apart = format!("{c1} {c2} {} {} {} {}", via("GND", va), via("GND", (11.7, 11.0)), seg("GND", "F.Cu", 0.3, (10.0, 10.0), va), seg("GND", "F.Cu", 0.3, (12.0, 10.0), (11.7, 11.0)));
        let tree = board(LAYERS4, &format!("{} {apart}", gnd_planes()));
        for c in check_board(&tree, &intent()).into_iter().filter(|c| c.kind == "plane_connection") {
            assert_eq!(c.status, "pass", "{c:?}");
            assert!(c.measured.get("via_merged").is_none(), "{c:?}");
        }
    }

    // ── #6 ─────────────────────────────────────────────────────────────

    /// A two-layer board: the outer pour is the plane, so its pieces are
    /// judged, and a pad on an isolated island of it is not on the plane.
    #[test]
    fn an_outer_plane_is_judged_by_its_pieces_and_an_island_is_not_the_plane() {
        let mut i = intent();
        i.nets.insert("GND".into(), NetIntent { role: "plane".into(), ..Default::default() });
        let five: Vec<(&str, f64, f64, f64, f64)> = (0..5).map(|k| ("B.Cu", k as f64 * 10.0, 0.0, k as f64 * 10.0 + 8.0, 50.0)).collect();
        let cut = board(LAYERS2, &zone("GND", &["B.Cu"], (0.0, 0.0, 50.0, 50.0), &five));
        let plane = check_board(&cut, &i).into_iter().find(|c| c.kind == "plane").unwrap();
        assert_eq!(plane.status, "unverified", "{plane:?}");
        assert!(plane.detail.contains("B.Cu: 5 pieces") && plane.detail.contains("outer layer"), "{}", plane.detail);
        let whole = board(LAYERS2, &zone("GND", &["B.Cu"], (0.0, 0.0, 50.0, 50.0), &[("B.Cu", 0.0, 0.0, 50.0, 50.0)]));
        assert_eq!(check_board(&whole, &i).into_iter().find(|c| c.kind == "plane").unwrap().status, "pass");
        // C1.2 on B.Cu: on the main piece it passes; on a 2 mm island it fails.
        let c1 = part("C1", "B.Cu", (9.0, 30.0), &[("1", "SIG", -1.0, 0.0), ("2", "GND", 1.0, 0.0)]);
        let pieces = zone("GND", &["B.Cu"], (0.0, 0.0, 50.0, 50.0), &[("B.Cu", 0.0, 0.0, 50.0, 20.0), ("B.Cu", 9.0, 29.0, 11.0, 31.0)]);
        let c = plane_pad(&board(LAYERS2, &format!("{pieces} {c1}")), &i, "C1.2");
        assert_eq!((c.status, c.measured["connection"].as_str()), ("fail", Some("pour_island")), "{c:?}");
        let on_main = board(LAYERS2, &format!("{} {c1}", zone("GND", &["B.Cu"], (0.0, 0.0, 50.0, 50.0), &[("B.Cu", 0.0, 0.0, 50.0, 50.0), ("B.Cu", 60.0, 60.0, 61.0, 61.0)])));
        assert_eq!(plane_pad(&on_main, &i, "C1.2").status, "pass");
        // A via of the net on the island joins it only when copper beyond
        // it reaches the main piece (second follow-up): alone it does not.
        let lone = board(LAYERS2, &format!("{pieces} {c1} {}", via("GND", (10.5, 30.5))));
        assert_eq!(plane_pad(&lone, &i, "C1.2").measured["connection"], "pour_island");
        let joined = board(LAYERS2, &format!("{pieces} {c1} {} {} {}", via("GND", (10.5, 30.5)), seg("GND", "F.Cu", 0.3, (10.5, 30.5), (10.5, 10.0)), via("GND", (10.5, 10.0))));
        assert_eq!(plane_pad(&joined, &i, "C1.2").status, "pass");
    }

    // ── #7 ─────────────────────────────────────────────────────────────

    /// The near pad's nearest drop is on In1, the far pad reaches only In2:
    /// the leg through In2 is found.
    #[test]
    fn a_plane_leg_tries_every_plane_layer_the_drops_reach() {
        let c1 = part("C1", "F.Cu", (10.0, 10.0), &[("2", "GND", 0.0, 0.0)]);
        let u1 = part("U1", "B.Cu", (20.0, 10.0), &[("2", "GND", 0.0, 0.0)]);
        let body = format!(
            "{} {c1} {u1} {} {} {} {} {} {}",
            gnd_planes(),
            seg("GND", "F.Cu", 0.3, (10.0, 10.0), (10.0, 10.8)),
            via_on("GND", (10.0, 10.8), "F.Cu", "In1.Cu"),
            seg("GND", "F.Cu", 0.3, (10.0, 10.0), (10.0, 8.0)),
            via("GND", (10.0, 8.0)),
            seg("GND", "B.Cu", 0.3, (20.0, 10.0), (20.0, 11.0)),
            via_on("GND", (20.0, 11.0), "In2.Cu", "B.Cu")
        );
        let tree = board(LAYERS4, &body);
        let (layers, planes, _) = stack_and_planes(&intent(), Some(&tree));
        let pads = copper_pads(&tree);
        let copper = board_copper(&tree);
        let vias = konnect_sexp::board::vias(&tree).items;
        let names: Vec<String> = layers.copper.iter().map(|c| c.0.clone()).collect();
        let fills = zone_copper(&tree, &names);
        let graph = net_graph("GND", &copper["GND"], &pads, &vias, &layers);
        let from: Vec<&CopperPad> = pads.iter().filter(|p| p.reference == "C1").collect();
        let to: Vec<&CopperPad> = pads.iter().filter(|p| p.reference == "U1").collect();
        let leg = plane_leg(&graph, "GND", &from, &to, fills.get("GND"), &layers, &planes).expect("a leg through In2");
        assert_eq!(leg.plane_layer.as_deref(), Some("In2.Cu"));
        assert_eq!(leg.vias, 2);
    }

    /// A loop over its budget on a track leg whose net has an inner pour a
    /// via drops into, but which `plane_leg` cannot use from both ends (the
    /// via is not joined to the leg in the track graph; copper the graph
    /// misses may join it), is not a proven failure.
    #[test]
    fn a_track_leg_beside_an_unmeasured_inner_pour_is_unverified_not_failed() {
        let u1 = part("U1", "F.Cu", (10.0, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)]);
        let c1 = part("C1", "F.Cu", (30.0, 10.0), &[("1", "+3V3", 0.0, 0.0), ("2", "GND", 0.0, 1.0)]);
        let supply = zone("+3V3", &["In2.Cu"], (0.0, 0.0, 50.0, 50.0), &[("In2.Cu", 0.0, 0.0, 50.0, 50.0)]);
        let gnd = zone("GND", &["In1.Cu"], (0.0, 0.0, 50.0, 50.0), &[("In1.Cu", 0.0, 0.0, 50.0, 50.0)]);
        let base = format!("{supply} {gnd} {u1} {c1} {}", seg("+3V3", "F.Cu", 0.3, (10.0, 10.0), (30.0, 10.0)));
        let mut i = intent();
        i.ties.push(Tie { part: "C1".into(), to: "U1".into(), pin: Some("1".into()), kind: Some("decoupling".into()), ..Default::default() });
        let run = |body: &str| check_board(&board(LAYERS4, body), &i).into_iter().find(|c| c.kind == "tie_path").unwrap();
        // No via of +3V3 at all: the pour carries nothing, the failure stands.
        assert_eq!(run(&base).status, "fail");
        // A via joined to the leg gives a plane leg, measured: still a fail.
        assert_eq!(run(&format!("{base} {} {}", seg("+3V3", "F.Cu", 0.3, (10.0, 10.0), (9.0, 10.0)), via("+3V3", (9.0, 10.0)))).status, "fail");
        // A via of +3V3 in the pour that the graph does not join to the leg: unverified.
        let c = run(&format!("{base} {}", via("+3V3", (25.0, 15.0))));
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("net +3V3 also has a zone"), "{}", c.detail);
    }

    // ── #9 ─────────────────────────────────────────────────────────────

    /// KiCad ≤ 9 files: `(net 1) (net_name "GND")` zones and `(net 2)` arcs.
    #[test]
    fn kicad_9_zones_and_arcs_are_read() {
        let tree = konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb {LAYERS4} (net 0 \"\") (net 1 \"GND\") (net 2 \"SIG\")
              (zone (net 1) (net_name \"GND\") (layers \"In1.Cu\" \"In2.Cu\") (polygon {sq})
                (filled_polygon (layer \"In1.Cu\") {sq}) (filled_polygon (layer \"In2.Cu\") {sq}))
              (footprint \"C\" (layer \"F.Cu\") (at 9 10) (property \"Reference\" \"C1\")
                (pad \"1\" smd rect (at -1 0) (size 0.6 0.6) (layers \"F.Cu\") (net 2 \"SIG\"))
                (pad \"2\" smd rect (at 1 0) (size 0.6 0.6) (layers \"F.Cu\") (net 1 \"GND\")))
              (via (at 10 10) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net 1))
              (arc (start 0 0) (mid 1 1) (end 2 0) (width 0.2) (layer \"F.Cu\") (net 2)))",
            sq = square(0.0, 0.0, 50.0, 50.0)
        ))
        .unwrap();
        let c = plane_pad(&tree, &intent(), "C1.2");
        assert_eq!((c.status, c.measured["connection"].as_str()), ("pass", Some("via_in_pad")), "{c:?}");
        let copper = board_copper(&tree);
        assert!(length(&copper["SIG"].segments) > 3.0, "the arc is routed copper of SIG");
    }

    // ── #11 ────────────────────────────────────────────────────────────

    #[test]
    fn the_summary_lists_pads_failing_their_exception() {
        let check = |pad: &str, status: &'static str| Check {
            kind: "plane_connection",
            subject: pad.into(),
            status,
            measured: json!({"pad": pad, "net": "GND", "connection": "excepted"}),
            required: Value::Null,
            detail: String::new(),
        };
        let s = plane_connection_summary(&[check("C20.2", "excepted_fail"), check("C1.2", "pass")]);
        let worst = s["GND"]["worst_failing"].as_array().unwrap();
        assert_eq!(worst.len(), 1, "{s}");
        assert_eq!((worst[0]["pad"].as_str(), worst[0]["status"].as_str()), (Some("C20.2"), Some("excepted_fail")));
    }

    // ── #12 ────────────────────────────────────────────────────────────

    /// Round pads on a diagonal: their bounding squares are 0.28 mm apart,
    /// the copper 0.70 mm.
    #[test]
    fn tie_distance_is_measured_between_the_true_pad_shapes() {
        let round = |r: &str, x: f64, y: f64| format!("(footprint \"X\" (layer \"F.Cu\") (at {x} {y}) (property \"Reference\" \"{r}\") (pad \"1\" smd circle (at 0 0) (size 1 1) (layers \"F.Cu\") (net \"V\")))");
        let tree = board(LAYERS4, &format!("{} {}", round("U1", 10.0, 10.0), round("C1", 11.2, 11.2)));
        let mut i = intent();
        i.ties.push(Tie { part: "C1".into(), to: "U1".into(), max_mm: Some(0.5), ..Default::default() });
        let t = check_board(&tree, &i).into_iter().find(|c| c.kind == "tie").unwrap();
        assert_eq!(t.status, "fail", "{t:?}");
        let d = t.measured["distance_mm"].as_f64().unwrap();
        assert!((d - (1.2_f64.hypot(1.2) - 1.0)).abs() < 0.01, "{d}");
    }

    // ── Follow-up A ────────────────────────────────────────────────────

    /// A pinless crystal tie on a 4-pin can: its ground net is not an
    /// oscillator node, so 25 mm of unrelated ground track is not in a pF
    /// budget (review follow-up to #2).
    #[test]
    fn a_crystal_ground_net_is_not_judged_as_an_oscillator_node() {
        let run = |gnd: &str, extra: &str| {
            let u1 = part("U1", "F.Cu", (10.0, 10.0), &[("5", "XI", 0.0, 0.0), ("6", gnd, 0.0, 1.0), ("7", "XO", 0.0, 2.0)]);
            let y1 = part("Y1", "F.Cu", (14.0, 10.0), &[("1", "XI", 0.0, 0.0), ("2", gnd, 0.0, 1.0), ("3", "XO", 0.0, 2.0), ("4", gnd, 0.0, 3.0)]);
            let r9 = part("R9", "F.Cu", (14.0, 38.0), &[("1", gnd, 0.0, 0.0)]);
            let body = format!(
                "{u1} {y1} {r9} {} {} {} {} {extra}",
                seg("XI", "F.Cu", 0.2, (10.0, 10.0), (14.0, 10.0)),
                seg(gnd, "F.Cu", 0.2, (10.0, 11.0), (14.0, 11.0)),
                seg("XO", "F.Cu", 0.2, (10.0, 12.0), (14.0, 12.0)),
                seg(gnd, "F.Cu", 0.2, (14.0, 13.0), (14.0, 38.0))
            );
            let mut i = DesignIntent { plane_layers: vec!["B.Cu".into()], ..intent() };
            i.ties.push(Tie { part: "Y1".into(), to: "U1".into(), kind: Some("crystal".into()), ..Default::default() });
            check_board(&board(LAYERS2, &body), &i).into_iter().find(|c| c.kind == "tie_path").unwrap()
        };
        let legs = |c: &Check| -> Vec<(String, String)> { c.measured["legs"].as_array().unwrap().iter().map(|l| (l["net"].as_str().unwrap().to_string(), l["status"].as_str().unwrap().to_string())).collect() };
        // By its name.
        let c = run("GND", "");
        assert_eq!(c.status, "pass", "{c:?}");
        assert_eq!(legs(&c), vec![("GND".into(), "not_judged".into()), ("XI".into(), "pass".into()), ("XO".into(), "pass".into())]);
        assert!(c.measured["legs"][0]["detail"].as_str().unwrap().contains("ground name"), "{c:?}");
        // By its zone (an outer pour), whatever the name.
        let c = run("RET", &zone("RET", &["B.Cu"], (0.0, 0.0, 50.0, 50.0), &[("B.Cu", 0.0, 0.0, 50.0, 50.0)]));
        assert_eq!(c.status, "pass", "{c:?}");
        assert!(c.measured["legs"][0]["detail"].as_str().unwrap().contains("has a zone"), "{c:?}");
        // The oscillator nodes are still judged on the whole node.
        let c = run("GND", &seg("XO", "F.Cu", 0.2, (14.0, 12.0), (40.0, 12.0)));
        assert_eq!(c.status, "fail", "{c:?}");
        assert!(c.detail.contains("XO:") && !c.detail.contains("GND:"), "{}", c.detail);
    }

    // ── Follow-up B ────────────────────────────────────────────────────

    /// A pad on a small piece of its only plane layer, with a track of the
    /// net from that piece to the main pour, is joined (KiCad connects it).
    #[test]
    fn a_pour_island_joined_by_a_track_to_the_main_pour_is_on_the_plane() {
        let mut i = intent();
        i.nets.insert("GND".into(), NetIntent { role: "plane".into(), ..Default::default() });
        let c1 = part("C1", "B.Cu", (9.0, 30.0), &[("1", "SIG", -1.0, 0.0), ("2", "GND", 1.0, 0.0)]);
        let pieces = zone("GND", &["B.Cu"], (0.0, 0.0, 50.0, 50.0), &[("B.Cu", 0.0, 0.0, 50.0, 20.0), ("B.Cu", 9.0, 29.0, 11.0, 31.0)]);
        // A track from the island into the main piece.
        let joined = board(LAYERS2, &format!("{pieces} {c1} {}", seg("GND", "B.Cu", 0.3, (10.5, 30.5), (10.5, 15.0))));
        let c = plane_pad(&joined, &i, "C1.2");
        assert_eq!(c.status, "pass", "{c:?}");
        // A track from the pad itself does too.
        let from_pad = board(LAYERS2, &format!("{pieces} {c1} {}", seg("GND", "B.Cu", 0.3, (10.0, 30.0), (30.0, 10.0))));
        assert_eq!(plane_pad(&from_pad, &i, "C1.2").status, "pass");
        // A track that ends nowhere joins nothing.
        let dangling = board(LAYERS2, &format!("{pieces} {c1} {}", seg("GND", "B.Cu", 0.3, (10.5, 30.5), (30.0, 40.0))));
        assert_eq!(plane_pad(&dangling, &i, "C1.2").measured["connection"], "pour_island");
    }

    // ── Second follow-up ───────────────────────────────────────────────

    /// The island rule walks to the main piece itself: a via or track that
    /// goes nowhere does not join an island of the pad's only plane layer
    /// (review: `zz_island_via_nowhere`), and a via sitting on the island
    /// counts only through copper that reaches the main piece.
    #[test]
    fn an_island_is_joined_only_by_copper_that_reaches_the_main_piece() {
        let mut i = intent();
        i.nets.insert("GND".into(), NetIntent { role: "plane".into(), ..Default::default() });
        let c1 = part("C1", "B.Cu", (9.0, 30.0), &[("1", "SIG", -1.0, 0.0), ("2", "GND", 1.0, 0.0)]);
        let pieces = zone("GND", &["B.Cu"], (0.0, 0.0, 50.0, 50.0), &[("B.Cu", 0.0, 0.0, 50.0, 20.0), ("B.Cu", 9.0, 29.0, 11.0, 31.0)]);
        let run = |extra: String| plane_pad(&board(LAYERS2, &format!("{pieces} {c1} {extra}")), &i, "C1.2");
        // The reviewer's case: a track from the island to a via joined to nothing.
        let c = run(format!("{} {}", seg("GND", "B.Cu", 0.3, (10.5, 30.5), (10.5, 35.0)), via("GND", (10.5, 35.0))));
        assert_eq!((c.status, c.measured["connection"].as_str()), ("fail", Some("pour_island")), "{c:?}");
        // A via on the island itself, going nowhere.
        let c = run(via("GND", (10.5, 30.5)));
        assert_eq!(c.measured["connection"], "pour_island", "{c:?}");
        // A through-hole pad on the island only.
        let j1 = "(footprint \"J\" (layer \"F.Cu\") (at 9.5 29.5) (property \"Reference\" \"J1\") (pad \"1\" thru_hole circle (at 0 0) (size 0.8 0.8) (drill 0.4) (layers \"*.Cu\") (net \"GND\")))";
        assert_eq!(run(j1.to_string()).measured["connection"], "pour_island");
        // The via on the island, up to F.Cu, across, and down into the main piece: joined.
        let c = run(format!("{} {} {}", via("GND", (10.5, 30.5)), seg("GND", "F.Cu", 0.3, (10.5, 30.5), (10.5, 15.0)), via("GND", (10.5, 15.0))));
        assert_eq!(c.status, "pass", "{c:?}");
        // A via whose annulus touches the main piece ends the walk too.
        let c = run(format!("{} {} {}", via("GND", (10.5, 30.5)), seg("GND", "F.Cu", 0.3, (10.5, 30.5), (10.5, 20.2)), via("GND", (10.5, 20.2))));
        assert_eq!(c.status, "pass", "{c:?}");
    }

    /// Only ground names, and only a ground that goes on past the
    /// oscillator, are exempt; an all-exempt pinless tie says why.
    #[test]
    fn only_a_real_ground_net_is_exempt_from_the_crystal_budget() {
        let run = |nets: (&str, &str), extra: &str| {
            let (a, b) = nets;
            let u1 = part("U1", "F.Cu", (10.0, 10.0), &[("5", a, 0.0, 0.0), ("6", b, 0.0, 1.0)]);
            let y1 = part("Y1", "F.Cu", (14.0, 10.0), &[("1", a, 0.0, 0.0), ("2", b, 0.0, 1.0)]);
            let body = format!("{u1} {y1} {} {} {extra}", seg(a, "F.Cu", 0.2, (10.0, 10.0), (14.0, 10.0)), seg(b, "F.Cu", 0.2, (10.0, 11.0), (14.0, 11.0)));
            let mut i = DesignIntent { plane_layers: vec!["B.Cu".into()], ..intent() };
            i.ties.push(Tie { part: "Y1".into(), to: "U1".into(), kind: Some("crystal".into()), ..Default::default() });
            check_board(&board(LAYERS2, &body), &i).into_iter().find(|c| c.kind == "tie_path").unwrap()
        };
        let status_of = |c: &Check, net: &str| c.measured["legs"].as_array().unwrap().iter().find(|l| l["net"] == net).map(|l| l["status"].as_str().unwrap().to_string()).unwrap();
        // An oscillator net with GND inside its name is judged: its 30 mm stub fails.
        let stub = seg("XTAL_GND_SENSE", "F.Cu", 0.2, (14.0, 11.0), (44.0, 11.0));
        let c = run(("XI", "XTAL_GND_SENSE"), &stub);
        assert_eq!(c.status, "fail", "{c:?}");
        assert_eq!(status_of(&c, "XTAL_GND_SENSE"), "fail");
        // A ground name that only joins the crystal, its target and a load
        // capacitor is part of the oscillator circuit: judged.
        let c2 = part("C2", "F.Cu", (14.0, 14.0), &[("1", "XI", 0.0, 0.0), ("2", "AGND", 0.0, 1.0)]);
        let c = run(("XI", "AGND"), &c2);
        assert_eq!(status_of(&c, "AGND"), "pass", "{c:?}");
        // The same ground going on to another part is exempt.
        let r9 = part("R9", "F.Cu", (30.0, 30.0), &[("1", "AGND", 0.0, 0.0)]);
        let c = run(("XI", "AGND"), &format!("{c2} {r9}"));
        assert_eq!(status_of(&c, "AGND"), "not_judged", "{c:?}");
        // Every shared net exempt: the reason names them, not "a plane net".
        let u1 = part("U1", "F.Cu", (10.0, 10.0), &[("6", "GND", 0.0, 1.0)]);
        let y1 = part("Y1", "F.Cu", (14.0, 10.0), &[("2", "GND", 0.0, 1.0), ("1", "XI", 0.0, 0.0)]);
        let mut i = DesignIntent { plane_layers: vec!["B.Cu".into()], ..intent() };
        i.ties.push(Tie { part: "Y1".into(), to: "U1".into(), kind: Some("crystal".into()), ..Default::default() });
        let body = format!("{u1} {y1} {} {}", seg("GND", "F.Cu", 0.2, (10.0, 11.0), (14.0, 11.0)), part("R9", "F.Cu", (30.0, 30.0), &[("1", "GND", 0.0, 0.0)]));
        let c = check_board(&board(LAYERS2, &body), &i).into_iter().find(|c| c.kind == "tie_path").unwrap();
        assert_eq!(c.status, "unverified", "{c:?}");
        assert!(c.detail.contains("no net the part shares with the target is judged (GND: the crystal's ground") && !c.detail.contains("plane net"), "{}", c.detail);
    }
}

#[cfg(test)]
#[path = "design_intent_checks_tests.rs"]
mod checks_tests;
