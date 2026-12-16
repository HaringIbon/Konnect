//! What a library footprint carries besides its pads, drawings and fields,
//! read into the typed messages KiCad's API takes.
//!
//! Shared by `update_pcb_from_schematic`, which places new footprints, and
//! `update_footprints_from_library`, which refreshes placed ones, so both put
//! the same library data on the board. Before #789 only the refresh read it,
//! and every footprint the sync placed reached the board with no mounting
//! style, no exclusion flags, no description or keywords and no 3D model.

use anyhow::{bail, Context, Result};
use konnect_ipc::gen::kiapi;
use konnect_sexp::SexpNode;

/// The instance attributes a library footprint's `(attr …)` declares.
///
/// A footprint with no `(attr …)` gets KiCad's default: no mounting style,
/// which KiCad treats as unspecified. 17 of the 15,451 footprints KiCad 10.0.5
/// ships have none. An unknown token is refused rather than dropped, because
/// it would change what the board says about the part.
pub(crate) fn attributes(root: &SexpNode) -> Result<kiapi::board::types::FootprintAttributes> {
    use kiapi::board::types::FootprintMountingStyle;

    let mut attributes = kiapi::board::types::FootprintAttributes::default();
    let Some(attr) = root.find("attr") else {
        return Ok(attributes);
    };
    for value in attr.children().unwrap_or_default().iter().skip(1) {
        match value
            .as_str()
            .context("footprint attr contains a non-atom")?
        {
            "smd" => attributes.mounting_style = FootprintMountingStyle::FmsSmd as i32,
            "through_hole" => {
                attributes.mounting_style = FootprintMountingStyle::FmsThroughHole as i32
            }
            "board_only" => attributes.not_in_schematic = true,
            "exclude_from_pos_files" => attributes.exclude_from_position_files = true,
            "exclude_from_bom" => attributes.exclude_from_bill_of_materials = true,
            "allow_missing_courtyard" => attributes.exempt_from_courtyard_requirement = true,
            "dnp" => attributes.do_not_populate = true,
            "allow_soldermask_bridges" => attributes.allow_soldermask_bridges = true,
            // Review E-L6: the legacy token (before 20200826), as KiCad 10.0.8
            // reads it (docdb kicad-10-0-8-pcb-io-kicad-sexpr-parser 5563).
            "virtual" => {
                attributes.exclude_from_position_files = true;
                attributes.exclude_from_bill_of_materials = true;
            }
            unsupported => bail!("footprint attribute '{unsupported}' is not supported"),
        }
    }
    Ok(attributes)
}

/// The library description and keywords. KiCad keeps these on the footprint
/// definition, not the instance, in the same message type as the attributes.
pub(crate) fn description_and_keywords(
    root: &SexpNode,
) -> kiapi::board::types::FootprintAttributes {
    kiapi::board::types::FootprintAttributes {
        description: root.find_str("descr").unwrap_or_default().to_string(),
        keywords: root.find_str("tags").unwrap_or_default().to_string(),
        ..Default::default()
    }
}

/// Every `(model …)`, with its offset, scale, rotation, opacity and
/// visibility.
///
/// A hidden model is written two ways: the bare `hide` atom, and the
/// `(hide yes)` list KiCad 10 writes. 16 models in KiCad 10.0.5's own library
/// use the list form. Both are read; any other clause is refused.
///
/// The vector values go into the `*_nm` fields unconverted, because that is
/// how KiCad's own serializer packs a 3D model's millimetre offset, scale and
/// degrees. An absent opacity is KiCad's default, fully opaque; a present one
/// that is not a number is refused rather than read as that default.
pub(crate) fn models(root: &SexpNode) -> Result<Vec<kiapi::board::types::Footprint3DModel>> {
    root.find_all("model")
        .into_iter()
        .map(|model| {
            let mut hidden = false;
            for child in model.children().unwrap_or_default().iter().skip(2) {
                let Some(tag) = child.head() else {
                    if child.as_str() == Some("hide") {
                        hidden = true;
                        continue;
                    }
                    bail!("3D model contains an unsupported atom");
                };
                match tag {
                    "offset" | "scale" | "rotate" | "opacity" => {}
                    "hide" => {
                        hidden = match child.get(1).and_then(SexpNode::as_str) {
                            Some("yes") => true,
                            Some("no") => false,
                            _ => bail!("3D model hide must be yes or no"),
                        }
                    }
                    _ => bail!("3D model clause '{tag}' is not supported"),
                }
            }
            let vector = |tag: &str, default: [f64; 3]| -> Result<kiapi::common::types::Vector3D> {
                let Some(wrapper) = model.find(tag) else {
                    return Ok(kiapi::common::types::Vector3D {
                        x_nm: default[0],
                        y_nm: default[1],
                        z_nm: default[2],
                    });
                };
                let xyz = wrapper
                    .find("xyz")
                    .with_context(|| format!("3D model {tag} is missing xyz"))?;
                Ok(kiapi::common::types::Vector3D {
                    x_nm: xyz
                        .get_f64(1)
                        .with_context(|| format!("3D model {tag}.x is invalid"))?,
                    y_nm: xyz
                        .get_f64(2)
                        .with_context(|| format!("3D model {tag}.y is invalid"))?,
                    z_nm: xyz
                        .get_f64(3)
                        .with_context(|| format!("3D model {tag}.z is invalid"))?,
                })
            };
            Ok(kiapi::board::types::Footprint3DModel {
                filename: model
                    .get(1)
                    .and_then(SexpNode::as_str)
                    .context("3D model is missing its filename")?
                    .to_string(),
                scale: Some(vector("scale", [1.0, 1.0, 1.0])?),
                rotation: Some(vector("rotate", [0.0, 0.0, 0.0])?),
                offset: Some(vector("offset", [0.0, 0.0, 0.0])?),
                visible: !hidden,
                opacity: match model.find("opacity") {
                    None => 1.0,
                    Some(opacity) => opacity
                        .get_f64(1)
                        .context("3D model opacity is not a number")?,
                },
            })
        })
        .collect()
}

/// The footprint-level rule overrides of a library footprint: its own
/// clearance, mask and paste margins, zone connection, net-tie pad groups and
/// private layers (Fable review G-H1: placement dropped them, so a net-tie
/// footprint from the library was no net tie on the board, and KiCad flagged
/// the footprint as different from its library).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct FootprintRules {
    clearance: Option<f64>,
    solder_mask_margin: Option<f64>,
    solder_paste_margin: Option<f64>,
    solder_paste_margin_ratio: Option<f64>,
    zone_connect: Option<u8>,
    net_ties: Vec<Vec<String>>,
    private_layers: Vec<String>,
}

/// Whether the footprint file predates KiCad 9's format (`version` <=
/// 20240201, or no version at all), where a margin or clearance of 0 means
/// "inherit": KiCad's parser then reads 0 as no override, for pads and for
/// the footprint (docdb `kicad-10-0-8-pcb-io-kicad-sexpr-parser`; review 2b
/// part 1, F1).
pub(crate) fn zero_means_inherit(root: &SexpNode) -> bool {
    root.find("version")
        .and_then(|version| version.get_f64(1))
        .is_none_or(|version| version <= 20_240_201.0)
}

pub(crate) fn footprint_rules(root: &SexpNode) -> Result<FootprintRules> {
    let mut rules = FootprintRules::default();
    let zero_inherits = zero_means_inherit(root);
    let override_of = |value: f64| (!(zero_inherits && value == 0.0)).then_some(value);
    for child in root.children().unwrap_or_default() {
        let Some(tag) = child.head() else {
            continue;
        };
        let number = || {
            child
                .get_f64(1)
                .with_context(|| format!("footprint has an invalid {tag}"))
        };
        match tag {
            "clearance" => rules.clearance = override_of(number()?),
            "solder_mask_margin" => rules.solder_mask_margin = override_of(number()?),
            "solder_paste_margin" => rules.solder_paste_margin = override_of(number()?),
            "solder_paste_margin_ratio" | "solder_paste_ratio" => {
                rules.solder_paste_margin_ratio = override_of(number()?)
            }
            "zone_connect" => {
                let value = number()?;
                // -1 is KiCad's INHERITED.
                if value == -1.0 {
                    rules.zone_connect = None;
                } else if [0.0, 1.0, 2.0, 3.0].contains(&value) {
                    rules.zone_connect = Some(value as u8);
                } else {
                    bail!("footprint has zone_connect {value}; KiCad 10 knows -1 to 3");
                }
            }
            "net_tie_pad_groups" => {
                for group in child.children().unwrap_or_default().iter().skip(1) {
                    let pads: Vec<String> = group
                        .as_str()
                        .context("footprint net_tie_pad_groups contains a non-atom")?
                        .split(',')
                        .map(|pad| pad.trim().to_string())
                        .filter(|pad| !pad.is_empty())
                        .collect();
                    if !pads.is_empty() {
                        rules.net_ties.push(pads);
                    }
                }
            }
            "private_layers" => {
                for layer in child.children().unwrap_or_default().iter().skip(1) {
                    let name = layer
                        .as_str()
                        .context("footprint private_layers contains a non-atom")?;
                    konnect_ipc::builders::try_layer_from_name(name)
                        .with_context(|| format!("footprint private layer '{name}'"))?;
                    rules.private_layers.push(name.to_string());
                }
            }
            _ => {}
        }
    }
    Ok(rules)
}

impl FootprintRules {
    /// Put the rules on a footprint built by `build_footprint_item`. KiCad
    /// reads the overrides from the instance, the net ties and private
    /// layers from the definition (docdb `kicad-10-0-8-footprint`,
    /// `FOOTPRINT::Deserialize`).
    pub(crate) fn apply(&self, footprint: &mut kiapi::board::types::FootprintInstance) -> Result<()> {
        use kiapi::board::types as board;
        if self.clearance.is_some()
            || self.solder_mask_margin.is_some()
            || self.solder_paste_margin.is_some()
            || self.solder_paste_margin_ratio.is_some()
            || self.zone_connect.is_some()
        {
            footprint.overrides = Some(board::FootprintDesignRuleOverrides {
                solder_mask: self.solder_mask_margin.map(|margin| board::SolderMaskOverrides {
                    solder_mask_margin: Some(konnect_ipc::builders::distance(margin)),
                    ..Default::default()
                }),
                solder_paste: (self.solder_paste_margin.is_some()
                    || self.solder_paste_margin_ratio.is_some())
                .then(|| board::SolderPasteOverrides {
                    solder_paste_margin: self.solder_paste_margin.map(konnect_ipc::builders::distance),
                    solder_paste_margin_ratio: self
                        .solder_paste_margin_ratio
                        .map(|value| kiapi::common::types::Ratio { value }),
                }),
                copper_clearance: self.clearance.map(konnect_ipc::builders::distance),
                zone_connection: match self.zone_connect {
                    Some(0) => board::ZoneConnectionStyle::ZcsNone,
                    Some(1) => board::ZoneConnectionStyle::ZcsThermal,
                    Some(2) => board::ZoneConnectionStyle::ZcsFull,
                    Some(3) => board::ZoneConnectionStyle::ZcsPthThermal,
                    _ => board::ZoneConnectionStyle::ZcsInherited,
                } as i32,
            });
        }
        let definition = footprint
            .definition
            .as_mut()
            .context("built footprint has no definition")?;
        definition.net_ties = self
            .net_ties
            .iter()
            .map(|pads| board::NetTieDefinition { pad_number: pads.clone() })
            .collect();
        definition.private_layers = self
            .private_layers
            .iter()
            .map(|name| konnect_ipc::builders::layer_from_name(name) as i32)
            .collect();
        Ok(())
    }
}

/// What a footprint carries besides pads, drawings and fields, read once so
/// every placement path can put it on the built item. Before this, only
/// `update_pcb_from_schematic` (#789) applied it; `place_component`,
/// `add_mounting_hole` and `duplicate_component` placed footprints with no
/// `(attr …)` flags, so a mounting hole landed in the CPL but not the BOM.
#[derive(Debug, Clone, Default)]
pub(crate) struct LibraryExtras {
    attributes: kiapi::board::types::FootprintAttributes,
    description_and_keywords: kiapi::board::types::FootprintAttributes,
    models: Vec<kiapi::board::types::Footprint3DModel>,
    rules: FootprintRules,
    /// The library's keep-outs and rule areas, and why each one that cannot
    /// be placed is left out (Pass 30 gave these to the schematic sync;
    /// `place_component` used to drop them without a word).
    zones: Vec<LibraryZone>,
    zones_skipped: Vec<String>,
}

impl LibraryExtras {
    /// Put the library's zones on a placed footprint item. `inner_layers`
    /// are the board's inner copper layer names. A zone that cannot go on
    /// this board at `pose` (its only layers are inner layers the board does
    /// not have, or a bottom-side inner layer without a counterpart) is left
    /// out, as the schematic sync does; [`Self::zones_report`] lists it with
    /// the reason (review 2b part 1, F2).
    pub(crate) fn add_zones(
        &self,
        item: prost_types::Any,
        pose: FootprintPose,
        inner_layers: &[String],
    ) -> Result<prost_types::Any> {
        use prost::Message;
        if self.zones.is_empty() {
            return Ok(item);
        }
        let mut footprint =
            kiapi::board::types::FootprintInstance::decode(item.value.as_slice())?;
        let definition = footprint
            .definition
            .as_mut()
            .context("built footprint has no definition")?;
        for zone in &self.zones {
            if let Ok(zone) = zone.to_zone(pose, inner_layers) {
                definition
                    .items
                    .push(konnect_ipc::builders::pack_any(&zone, "kiapi.board.types.Zone"));
            }
        }
        Ok(konnect_ipc::builders::pack_any(
            &footprint,
            "kiapi.board.types.FootprintInstance",
        ))
    }

    /// What became of the library's zones at `pose` on a board with these
    /// inner layers, for the tool's reply; `None` when the footprint has
    /// none. Same rule as [`Self::add_zones`].
    pub(crate) fn zones_report(
        &self,
        pose: FootprintPose,
        inner_layers: &[String],
    ) -> Option<serde_json::Value> {
        if self.zones.is_empty() && self.zones_skipped.is_empty() {
            return None;
        }
        let mut added = Vec::new();
        let mut not_added = self.zones_skipped.clone();
        for zone in &self.zones {
            match zone.to_zone(pose, inner_layers) {
                Ok(_) => added.push(zone.name.clone()),
                Err(error) => not_added.push(format!("{}: {error:#}", zone.label())),
            }
        }
        Some(serde_json::json!({ "added": added, "not_added": not_added }))
    }

    /// Read from a footprint's S-expression (a library `.kicad_mod`, or the
    /// `(footprint …)` Konnect writes for inline geometry).
    pub(crate) fn from_source(source: &str) -> Result<Self> {
        let root = konnect_sexp::parse_sexp(source).context("invalid footprint S-expression")?;
        let (zones, zones_skipped) = zones(&root);
        Ok(Self {
            attributes: attributes(&root)?,
            description_and_keywords: description_and_keywords(&root),
            models: models(&root)?,
            rules: footprint_rules(&root)?,
            zones,
            zones_skipped,
        })
    }

    /// Put the extras on an item built by `build_footprint_item`.
    pub(crate) fn apply(&self, item: prost_types::Any) -> Result<prost_types::Any> {
        use prost::Message;
        let mut footprint =
            kiapi::board::types::FootprintInstance::decode(item.value.as_slice())?;
        footprint.attributes = Some(self.attributes.clone());
        self.rules.apply(&mut footprint)?;
        let definition = footprint
            .definition
            .as_mut()
            .context("built footprint has no definition")?;
        definition.attributes = Some(self.description_and_keywords.clone());
        definition.items.extend(self.models.iter().map(|model| {
            konnect_ipc::builders::pack_any(model, "kiapi.board.types.Footprint3DModel")
        }));
        Ok(konnect_ipc::builders::pack_any(
            &footprint,
            "kiapi.board.types.FootprintInstance",
        ))
    }
}

/// A zone, rule area or keep-out a library footprint carries (Pass 30).
///
/// `update_pcb_from_schematic` used to build footprints from pads, drawings
/// and fields only, so an antenna keep-out or a Tag-Connect pad-field keep-out
/// never reached the board. KiCad's API carries them: `FOOTPRINT::Serialize`
/// lists a footprint's zones among `definition.items` and
/// `FOOTPRINT::Deserialize` re-creates them from there (docdb
/// `kicad-10-0-8-footprint`; `ZONE::Deserialize`, `kicad-10-0-8-zone`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LibraryZone {
    pub name: String,
    /// Layer names as KiCad writes them, wildcards expanded.
    pub layers: Vec<String>,
    pub priority: u32,
    /// Footprint-local outline, mm.
    pub outline: Vec<OutlineNode>,
    pub kind: LibraryZoneKind,
}

/// One node of a zone outline: a corner, or an arc through three points.
/// KiCad's API carries arcs natively: `UnpackPolyLine` turns an `arc` node
/// (start, mid, end) into a `SHAPE_ARC` (docdb `kicad-10-0-8-api-utils`), so
/// an arc is sent as an arc, never approximated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OutlineNode {
    Point(f64, f64),
    Arc { start: (f64, f64), mid: (f64, f64), end: (f64, f64) },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LibraryZoneKind {
    /// What the rule area forbids (`not_allowed`).
    RuleArea { tracks: bool, vias: bool, pads: bool, copper_pour: bool, footprints: bool },
    /// A net-less copper zone and its fill settings (`(fill …)`).
    Copper {
        clearance_mm: f64,
        min_thickness_mm: f64,
        connection: kiapi::board::types::ZoneConnectionStyle,
        thermal_gap_mm: f64,
        thermal_bridge_mm: f64,
        island_mode: kiapi::board::types::IslandRemovalMode,
        /// mm², for `island_mode` = area.
        min_island_area_mm2: f64,
        /// (thickness, gap, orientation°) when the fill is hatched.
        hatch: Option<(f64, f64, f64)>,
    },
}

impl LibraryZoneKind {
    /// Pours are kept out of the zone (a rule area forbidding copper pour).
    pub(crate) fn forbids_pour(&self) -> bool {
        matches!(self, LibraryZoneKind::RuleArea { copper_pour: true, .. })
    }
}

/// Where a footprint sits: its anchor, orientation and side.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FootprintPose {
    pub x: f64,
    pub y: f64,
    pub rotation: f64,
    pub bottom: bool,
}

fn expand_layers(names: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for name in names {
        match *name {
            "*.Cu" => {
                out.push("F.Cu".to_string());
                out.extend((1..=30).map(|n| format!("In{n}.Cu")));
                out.push("B.Cu".to_string());
            }
            "F&B.Cu" => out.extend(["F.Cu".to_string(), "B.Cu".to_string()]),
            other => out.push(other.to_string()),
        }
    }
    out
}

fn xy(node: &SexpNode) -> Option<(f64, f64)> {
    let coord = |i: usize| node.get(i).and_then(SexpNode::as_str).and_then(|v| v.parse::<f64>().ok());
    Some((coord(1)?, coord(2)?))
}

/// One `(zone …)` of a library footprint, or why it cannot be placed.
fn zone(index: usize, zone: &SexpNode) -> Result<LibraryZone> {
    let name = zone.find_str("name").unwrap_or_default().to_string();
    let label = if name.is_empty() { format!("zone {}", index + 1) } else { format!("zone '{name}'") };
    let mut names = Vec::new();
    for tag in ["layer", "layers"] {
        if let Some(node) = zone.find(tag) {
            names.extend(node.children().unwrap_or_default().iter().skip(1).filter_map(SexpNode::as_str));
        }
    }
    let layers = expand_layers(&names);
    if layers.is_empty() {
        bail!("{label} has no layer");
    }
    for layer in &layers {
        konnect_ipc::builders::try_layer_from_name(layer).with_context(|| format!("{label} is on layer '{layer}'"))?;
    }
    let polygon = zone.find("polygon").and_then(|p| p.find("pts")).with_context(|| format!("{label} has no outline"))?;
    let mut outline = Vec::new();
    for node in polygon.children().unwrap_or_default().iter().skip(1) {
        match node.head() {
            Some("xy") => {
                let (x, y) = xy(node).with_context(|| format!("{label} has a bad outline point"))?;
                outline.push(OutlineNode::Point(x, y));
            }
            Some("arc") => {
                let point = |tag: &str| node.find(tag).and_then(xy).with_context(|| format!("{label} has an arc without {tag}"));
                outline.push(OutlineNode::Arc { start: point("start")?, mid: point("mid")?, end: point("end")? });
            }
            other => bail!("{label} has an outline segment '{}' this reader does not place", other.unwrap_or("?")),
        }
    }
    if outline.len() < 3 && !outline.iter().any(|n| matches!(n, OutlineNode::Arc { .. })) {
        bail!("{label} has fewer than 3 outline points");
    }
    let kind = if let Some(keepout) = zone.find("keepout") {
        if zone.find("placement").and_then(|p| p.find_str("enabled")) == Some("yes") {
            bail!("{label} is a placement rule area, which this reader does not place");
        }
        let forbids = |what: &str| keepout.find_str(what) == Some("not_allowed");
        LibraryZoneKind::RuleArea {
            tracks: forbids("tracks"),
            vias: forbids("vias"),
            pads: forbids("pads"),
            copper_pour: forbids("copperpour"),
            footprints: forbids("footprints"),
        }
    } else {
        use kiapi::board::types::{IslandRemovalMode as Island, ZoneConnectionStyle as Style};
        let number = |node: Option<&SexpNode>, tag: &str| -> Option<f64> { node?.find_str(tag)?.parse().ok() };
        let connect = zone.find("connect_pads");
        let connection = match connect.and_then(|c| c.get(1)).and_then(SexpNode::as_str) {
            Some("yes") => Style::ZcsFull,
            Some("no") => Style::ZcsNone,
            Some("thru_hole_only") => Style::ZcsPthThermal,
            _ => Style::ZcsThermal,
        };
        let fill = zone.find("fill");
        let island_mode = match number(fill, "island_removal_mode").map(|m| m as i32) {
            Some(1) => Island::IrmNever,
            Some(2) => Island::IrmArea,
            _ => Island::IrmAlways,
        };
        let hatch = (fill.and_then(|f| f.find_str("mode")) == Some("hatch")).then(|| {
            (
                number(fill, "hatch_thickness").unwrap_or(1.0),
                number(fill, "hatch_gap").unwrap_or(1.5),
                number(fill, "hatch_orientation").unwrap_or(0.0),
            )
        });
        LibraryZoneKind::Copper {
            clearance_mm: number(connect, "clearance").unwrap_or(0.5),
            min_thickness_mm: zone.find_str("min_thickness").and_then(|v| v.parse().ok()).unwrap_or(0.25),
            connection,
            thermal_gap_mm: number(fill, "thermal_gap").unwrap_or(0.5),
            thermal_bridge_mm: number(fill, "thermal_bridge_width").unwrap_or(0.5),
            island_mode,
            min_island_area_mm2: number(fill, "island_area_min").unwrap_or(10.0),
            hatch,
        }
    };
    Ok(LibraryZone {
        name,
        layers,
        priority: zone.find_str("priority").and_then(|v| v.parse().ok()).unwrap_or(0),
        outline,
        kind,
    })
}

/// Every top-level `(zone …)` of a library footprint that can be placed
/// exactly, and the reason for each that cannot (a placement rule area, an
/// unknown layer). Arcs in an outline are carried as arcs. A zone that
/// cannot be placed never blocks the footprint: the caller adds it and
/// reports the zone (Pass 30 review M2).
pub(crate) fn zones(root: &SexpNode) -> (Vec<LibraryZone>, Vec<String>) {
    let mut placed = Vec::new();
    let mut skipped = Vec::new();
    for (index, node) in root.find_all("zone").into_iter().enumerate() {
        match zone(index, node) {
            Ok(z) => placed.push(z),
            Err(error) => skipped.push(format!("{error:#}")),
        }
    }
    (placed, skipped)
}

fn place(point: (f64, f64), pose: FootprintPose) -> (f64, f64) {
    konnect_sexp::geometry::transform_pad(point.0, if pose.bottom { -point.1 } else { point.1 }, pose.x, pose.y, pose.rotation)
}

impl LibraryZone {
    /// A one-line description for a report.
    pub(crate) fn label(&self) -> String {
        let name = if self.name.is_empty() { "unnamed zone" } else { self.name.as_str() };
        let inner = self.layers.iter().filter(|l| l.starts_with("In")).count();
        let mut layers: Vec<String> = self.layers.iter().filter(|l| !l.starts_with("In")).cloned().collect();
        if inner > 0 {
            layers.push(format!("{inner} inner layer(s)"));
        }
        format!("{name} on {}", layers.join(", "))
    }

    /// The layers this zone lands on for a footprint on `bottom`, as
    /// `FOOTPRINT::Flip` moves them (`BOARD::FlipLayer`, docdb
    /// `kicad-10-0-8-footprint`): front and back swap. KiCad also mirrors
    /// inner copper layers, so an inner layer is only passed through when the
    /// zone covers every inner layer of the board (then the flip is a
    /// permutation of the same set); anything else is refused rather than
    /// guessed. Inner copper layers the board does not have are left out,
    /// as KiCad leaves them out when it saves the board.
    pub(crate) fn layers_for(&self, bottom: bool, board_inner: &[String]) -> Result<Vec<String>> {
        let on_board = |layer: &String| !(layer.starts_with("In") && layer.ends_with(".Cu")) || board_inner.contains(layer);
        let layers: Vec<String> = if !bottom {
            self.layers.iter().filter(|l| on_board(l)).cloned().collect()
        } else {
            let covers_inner = board_inner.iter().all(|layer| self.layers.contains(layer));
            self.layers
                .iter()
                .filter(|l| on_board(l))
                .map(|layer| {
                    if let Some(rest) = layer.strip_prefix("F.") {
                        Ok(format!("B.{rest}"))
                    } else if let Some(rest) = layer.strip_prefix("B.") {
                        Ok(format!("F.{rest}"))
                    } else if layer.starts_with("In") && layer.ends_with(".Cu") && !covers_inner {
                        bail!("its inner layer {layer} has no unambiguous bottom-side counterpart")
                    } else {
                        Ok(layer.clone())
                    }
                })
                .collect::<Result<_>>()?
        };
        if layers.is_empty() {
            bail!("none of its layers ({}) is on this board", self.layers.join(", "));
        }
        Ok(layers)
    }

    /// The board-coordinate `Zone` for a footprint at `pose`: library-local
    /// points mirrored in Y on the bottom side, then rotated and translated
    /// as KiCad places a footprint's children (`FOOTPRINT::Flip` mirrors
    /// about the anchor at 0° and negates the orientation, so a bottom child
    /// is `pos + R(θ)·(x, −y)`). Arc nodes are placed point by point.
    pub(crate) fn to_zone(&self, pose: FootprintPose, board_inner: &[String]) -> Result<kiapi::board::types::Zone> {
        use kiapi::common::types::{poly_line_node::Geometry, ArcStartMidEnd, PolyLineNode};
        let vec = |p: (f64, f64)| {
            let (x, y) = place(p, pose);
            konnect_ipc::builders::vec2(x, y)
        };
        let nodes: Vec<PolyLineNode> = self
            .outline
            .iter()
            .map(|node| PolyLineNode {
                geometry: Some(match *node {
                    OutlineNode::Point(x, y) => Geometry::Point(vec((x, y))),
                    OutlineNode::Arc { start, mid, end } => Geometry::Arc(ArcStartMidEnd { start: Some(vec(start)), mid: Some(vec(mid)), end: Some(vec(end)) }),
                }),
            })
            .collect();
        let layers = self.layers_for(pose.bottom, board_inner)?;
        let refs: Vec<&str> = layers.iter().map(String::as_str).collect();
        // Built from the corners, then given the exact outline.
        let corners: Vec<(f64, f64)> = vec![(0.0, 0.0); 3];
        let mut zone = match self.kind {
            LibraryZoneKind::RuleArea { tracks, vias, pads, copper_pour, footprints } => konnect_ipc::builders::build_keepout(
                &corners,
                &refs,
                &self.name,
                konnect_ipc::builders::KeepoutRules { tracks, vias, pads, copper_pour, footprints },
            ),
            LibraryZoneKind::Copper { clearance_mm, min_thickness_mm, connection, thermal_gap_mm, thermal_bridge_mm, island_mode, min_island_area_mm2, hatch } => {
                use kiapi::board::types::zone::Settings;
                let mut zone = konnect_ipc::builders::build_zone(
                    &konnect_ipc::builders::ZoneSpec {
                        layer: refs[0],
                        net_name: "",
                        points: &corners,
                        clearance_mm,
                        min_thickness_mm,
                        name: &self.name,
                        priority: self.priority,
                        connection,
                    },
                    0,
                );
                zone.layers = refs.iter().map(|l| konnect_ipc::builders::layer_from_name(l) as i32).collect();
                if let Some(Settings::CopperSettings(copper)) = zone.settings.as_mut() {
                    if let Some(spokes) = copper.connection.as_mut().and_then(|c| c.thermal_spokes.as_mut()) {
                        spokes.gap = Some(konnect_ipc::builders::distance(thermal_gap_mm));
                        spokes.width = Some(konnect_ipc::builders::distance(thermal_bridge_mm));
                    }
                    copper.island_mode = island_mode as i32;
                    // KiCad stores the minimum island area in nm².
                    copper.min_island_area = (min_island_area_mm2 * 1e12) as u64;
                    if let Some((thickness, gap, orientation)) = hatch {
                        copper.fill_mode = kiapi::board::types::ZoneFillMode::ZfmHatched as i32;
                        copper.hatch_settings = Some(kiapi::board::types::HatchFillSettings {
                            thickness: Some(konnect_ipc::builders::distance(thickness)),
                            gap: Some(konnect_ipc::builders::distance(gap)),
                            orientation: Some(kiapi::common::types::Angle { value_degrees: orientation }),
                            ..Default::default()
                        });
                    }
                }
                zone
            }
        };
        if let Some(polygon) = zone.outline.as_mut().and_then(|o| o.polygons.first_mut()).and_then(|p| p.outline.as_mut()) {
            polygon.nodes = nodes;
        }
        zone.priority = self.priority;
        // A KIID of its own: `ZONE::Deserialize` takes the id it is given.
        zone.id = Some(kiapi::common::types::Kiid { value: uuid::Uuid::new_v4().to_string() });
        Ok(zone)
    }

    /// The board-coordinate bounding box at `pose` (arc control points
    /// included; a box only, for overlap tests).
    pub(crate) fn bounds_at(&self, pose: FootprintPose) -> (f64, f64, f64, f64) {
        let mut b = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        for node in &self.outline {
            let points: Vec<(f64, f64)> = match *node {
                OutlineNode::Point(x, y) => vec![(x, y)],
                OutlineNode::Arc { start, mid, end } => vec![start, mid, end],
            };
            for p in points {
                let (bx, by) = place(p, pose);
                b = (b.0.min(bx), b.1.min(by), b.2.max(bx), b.3.max(by));
            }
        }
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiapi::board::types::FootprintMountingStyle;

    const C_0603: &str = include_str!("../../tests/fixtures/c_0603_1608metric_kicad10.kicad_mod");

    fn root(source: &str) -> SexpNode {
        konnect_sexp::parse_sexp(source).unwrap()
    }

    /// The item `place_component`, `add_mounting_hole` and
    /// `duplicate_component` send carries the library's flags, description
    /// and model; before, it carried none of them.
    #[test]
    fn extras_land_on_the_built_item() {
        use prost::Message;
        let hole = C_0603.replace("(attr smd)", "(attr smd exclude_from_pos_files exclude_from_bom)");
        let extras = LibraryExtras::from_source(&hole).unwrap();
        let item = konnect_ipc::KiCadIpcClient::build_footprint_item(
            "Capacitor_SMD:C_0603_1608Metric",
            "C1",
            "100n",
            &[],
            &[],
            &konnect_ipc::IpcFieldPlacement::default(),
            100.0,
            100.0,
            0.0,
            "F.Cu",
        )
        .unwrap();
        let before = kiapi::board::types::FootprintInstance::decode(item.value.as_slice()).unwrap();
        assert!(before.attributes.is_none_or(|a| !a.exclude_from_bill_of_materials));

        let applied = extras.apply(item).unwrap();
        let after = kiapi::board::types::FootprintInstance::decode(applied.value.as_slice()).unwrap();
        let attributes = after.attributes.unwrap();
        assert!(attributes.exclude_from_bill_of_materials);
        assert!(attributes.exclude_from_position_files);
        assert_eq!(attributes.mounting_style, FootprintMountingStyle::FmsSmd as i32);
        let definition = after.definition.unwrap();
        assert!(definition
            .attributes
            .unwrap()
            .description
            .starts_with("Capacitor SMD 0603"));
        assert_eq!(
            definition
                .items
                .iter()
                .filter(|item| item.type_url.ends_with("Footprint3DModel"))
                .count(),
            1
        );
    }

    /// The KiCad-written 0603 capacitor: `(attr smd)`, its description and
    /// tags, and one visible model with identity transforms.
    #[test]
    fn a_kicad_library_footprint_reads_whole() {
        let root = root(C_0603);

        let attributes = attributes(&root).unwrap();
        assert_eq!(
            attributes.mounting_style,
            FootprintMountingStyle::FmsSmd as i32
        );
        assert!(!attributes.exclude_from_position_files);
        assert!(!attributes.do_not_populate);

        let text = description_and_keywords(&root);
        assert!(text
            .description
            .starts_with("Capacitor SMD 0603 (1608 Metric)"));
        assert_eq!(text.keywords, "capacitor");

        let models = models(&root).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(
            models[0].filename,
            "${KICAD10_3DMODEL_DIR}/Capacitor_SMD.3dshapes/C_0603_1608Metric.step"
        );
        assert!(models[0].visible);
        assert_eq!(models[0].opacity, 1.0);
        let scale = models[0].scale.as_ref().unwrap();
        assert_eq!((scale.x_nm, scale.y_nm, scale.z_nm), (1.0, 1.0, 1.0));
    }

    /// Where KiCad's own footprint libraries are installed, if they are.
    fn installed_footprint_dir() -> Option<std::path::PathBuf> {
        ["KICAD10_FOOTPRINT_DIR", "KICAD_FOOTPRINT_DIR"]
            .iter()
            .filter_map(std::env::var_os)
            .map(std::path::PathBuf::from)
            .chain(
                [
                    r"C:\KiCad\10.0\share\kicad\footprints",
                    r"C:\Program Files\KiCad\10.0\share\kicad\footprints",
                    "/usr/share/kicad/footprints",
                    "/usr/local/share/kicad/footprints",
                    "/Applications/KiCad/KiCad.app/Contents/SharedSupport/footprints",
                ]
                .iter()
                .map(std::path::PathBuf::from),
            )
            .find(|dir| dir.is_dir())
    }

    /// KiCad 10 hides a model with `(hide yes)`. Read from the installed
    /// library rather than committed, because the library is CC BY-SA (the
    /// same choice as #738's demo sheet). Skips without an installed KiCad.
    #[test]
    fn a_model_hidden_the_kicad_10_way_reads_as_hidden() {
        let Some(dir) = installed_footprint_dir() else {
            eprintln!("SKIP: no installed KiCad footprint library");
            return;
        };
        let path = dir.join("Package_SO.pretty/Texas_S-PDSO-G8_3x3mm_P0.65mm.kicad_mod");
        let Ok(source) = std::fs::read_to_string(&path) else {
            eprintln!("SKIP: {} is not installed", path.display());
            return;
        };
        let models = models(&root(&source)).unwrap();
        assert_eq!(models.len(), 1);
        assert!(
            !models[0].visible,
            "{} is hidden in the library",
            models[0].filename
        );
    }

    /// Opacity defaults only when the library leaves it out. A value that is
    /// there and readable is kept; one that is there and unreadable refuses the
    /// model, where it used to become full opacity without a word.
    #[test]
    fn opacity_defaults_only_when_absent() {
        let with = |opacity: &str| {
            root(&format!(
                "(footprint \"X\" (model \"m.step\" (offset (xyz 0 0 0)) {opacity}))"
            ))
        };
        assert_eq!(models(&with("")).unwrap()[0].opacity, 1.0);
        assert_eq!(models(&with("(opacity 0.4)")).unwrap()[0].opacity, 0.4);
        let refusal = models(&with("(opacity dim)")).unwrap_err();
        assert!(
            format!("{refusal:#}").contains("3D model opacity is not a number"),
            "{refusal:#}"
        );
        assert!(models(&with("(opacity)")).is_err());
    }

    #[test]
    fn hide_no_is_visible_and_anything_else_is_refused() {
        let with = |hide: &str| {
            root(&format!(
                "(footprint \"X\" (model \"m.step\" (offset (xyz 0 0 0)) {hide}))"
            ))
        };
        assert!(models(&with("(hide no)")).unwrap()[0].visible);
        assert!(!models(&with("(hide yes)")).unwrap()[0].visible);
        assert!(!models(&with("hide")).unwrap()[0].visible);
        assert!(models(&with("(hide maybe)")).is_err());
    }

    /// The two zones of KiCad 10's `RF_Module:Raytac_MDBT50Q` (an F.Cu
    /// keep-out and the antenna keep-out on every copper layer), abridged to
    /// what the reader looks at.
    const RAYTAC_ZONES: &str = r#"(footprint "Raytac_MDBT50Q"
	(zone (layer "F.Cu") (uuid "a") (hatch full 0.508) (connect_pads (clearance 0)) (min_thickness 0.254)
		(keepout (tracks not_allowed) (vias not_allowed) (pads not_allowed) (copperpour not_allowed) (footprints not_allowed))
		(placement (enabled no) (sheetname ""))
		(polygon (pts (xy -0.7 -2.75) (xy -2.3 -2.75) (xy -2.3 -3.95) (xy -0.7 -3.95))))
	(zone (layers "F.Cu" "B.Cu" "In1.Cu" "In2.Cu" "In3.Cu") (uuid "b") (hatch full 0.508) (connect_pads (clearance 0)) (min_thickness 0.254)
		(keepout (tracks not_allowed) (vias not_allowed) (pads not_allowed) (copperpour not_allowed) (footprints not_allowed))
		(placement (enabled no) (sheetname ""))
		(polygon (pts (xy -6.2 -4) (xy 6.2 -4) (xy 6.2 -7.75) (xy -6.2 -7.75)))))"#;

    /// KiCad 10's Tag-Connect TC2030-IDC-NL pad-field keep-out: tracks and
    /// pads allowed, vias, pour and footprints not.
    const TC2030_ZONE: &str = r#"(footprint "Tag-Connect_TC2030-IDC-NL_2x03_P1.27mm_Vertical"
	(zone (layer "F.Cu") (uuid "c") (hatch full 0.508) (connect_pads (clearance 0)) (min_thickness 0.254)
		(keepout (tracks allowed) (vias not_allowed) (pads allowed) (copperpour not_allowed) (footprints not_allowed))
		(placement (enabled no) (sheetname ""))
		(polygon (pts (xy 1.27 -0.635) (xy -1.27 -0.635) (xy -1.27 0.635) (xy 1.27 0.635)))))"#;

    fn outline(zone: &kiapi::board::types::Zone) -> Vec<(f64, f64)> {
        use kiapi::common::types::poly_line_node::Geometry;
        zone.outline.as_ref().unwrap().polygons[0]
            .outline
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .map(|n| match n.geometry.as_ref().unwrap() {
                Geometry::Point(p) => (konnect_ipc::builders::nm_to_mm(p.x_nm), konnect_ipc::builders::nm_to_mm(p.y_nm)),
                _ => panic!("arc"),
            })
            .collect()
    }

    fn layer_names(zone: &kiapi::board::types::Zone) -> Vec<String> {
        zone.layers
            .iter()
            .map(|l| konnect_ipc::builders::layer_name(kiapi::board::types::BoardLayer::try_from(*l).unwrap()).unwrap().to_string())
            .collect()
    }

    #[test]
    fn library_keepouts_are_read_with_their_layers_and_rules() {
        let raytac = zones(&root(RAYTAC_ZONES)).0;
        assert_eq!(raytac.len(), 2);
        assert_eq!(raytac[0].layers, vec!["F.Cu"]);
        assert_eq!(raytac[1].layers, vec!["F.Cu", "B.Cu", "In1.Cu", "In2.Cu", "In3.Cu"]);
        assert_eq!(
            raytac[1].kind,
            LibraryZoneKind::RuleArea { tracks: true, vias: true, pads: true, copper_pour: true, footprints: true }
        );
        let tc = zones(&root(TC2030_ZONE)).0;
        assert_eq!(
            tc[0].kind,
            LibraryZoneKind::RuleArea { tracks: false, vias: true, pads: false, copper_pour: true, footprints: true }
        );
        let wild = zones(&root(r#"(footprint "X" (zone (layers "*.Cu") (keepout (vias not_allowed)) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1)))))"#)).0;
        assert_eq!(wild[0].layers.len(), 32);
    }

    #[test]
    fn a_library_zone_lands_where_the_footprint_puts_it() {
        let zone = &zones(&root(RAYTAC_ZONES)).0[1];
        let inner = vec!["In1.Cu".to_string(), "In2.Cu".to_string()];
        let rule = |z: &kiapi::board::types::Zone| match z.settings.clone().unwrap() {
            kiapi::board::types::zone::Settings::RuleAreaSettings(r) => r,
            _ => panic!("a rule area"),
        };
        // Front, 0°: a translation.
        let top = zone.to_zone(FootprintPose { x: 100.0, y: 50.0, rotation: 0.0, bottom: false }, &inner).unwrap();
        assert_eq!(outline(&top)[0], (93.8, 46.0));
        assert_eq!(top.r#type, kiapi::board::types::ZoneType::ZtRuleArea as i32);
        assert!(rule(&top).keepout_tracks && rule(&top).keepout_footprints);
        assert!(top.id.is_some());
        // Front, 90° (KiCad's screen-CCW, Y-down): local (−6.2, −4) → (−4, +6.2).
        let turned = zone.to_zone(FootprintPose { x: 100.0, y: 50.0, rotation: 90.0, bottom: false }, &inner).unwrap();
        let (x, y) = outline(&turned)[0];
        assert!((x - 96.0).abs() < 1e-6 && (y - 56.2).abs() < 1e-6, "{x},{y}");
        // Bottom, 0°: mirrored in Y about the anchor, sides swapped, inner
        // layers kept because the zone covers every board inner layer.
        let bottom = zone.to_zone(FootprintPose { x: 100.0, y: 50.0, rotation: 0.0, bottom: true }, &inner).unwrap();
        assert_eq!(outline(&bottom)[0], (93.8, 54.0));
        assert_eq!(layer_names(&bottom)[..2], ["B.Cu".to_string(), "F.Cu".to_string()]);
        // A zone on one inner layer has no unambiguous bottom-side layer.
        let only_in1 = zones(&root(r#"(footprint "X" (zone (layer "In1.Cu") (keepout (vias not_allowed)) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1)))))"#)).0;
        let refusal = only_in1[0].to_zone(FootprintPose { x: 0.0, y: 0.0, rotation: 0.0, bottom: true }, &inner).unwrap_err();
        assert!(format!("{refusal:#}").contains("In1.Cu"), "{refusal:#}");
    }

    #[test]
    fn an_arc_outline_is_carried_as_an_arc_and_an_unplaceable_zone_is_skipped_with_its_reason() {
        use kiapi::common::types::poly_line_node::Geometry;
        // KiCad 10's RaspberryPi_Pico_Common_SMD "Pad Keep Out D2" (abridged).
        let pico = r#"(footprint "X" (zone (layers "F.Cu" "F.Paste") (name "Pad Keep Out D2") (keepout (tracks not_allowed) (vias not_allowed) (pads not_allowed) (copperpour not_allowed) (footprints allowed)) (polygon (pts (xy -0.6 22.9) (xy 0 22.9) (arc (start 0 26.5) (mid -0.707107 26.207107) (end -1 25.5)) (xy -1 23.3)))))"#;
        let (placed, skipped) = zones(&root(pico));
        assert!(skipped.is_empty(), "{skipped:?}");
        let zone = placed[0].to_zone(FootprintPose { x: 10.0, y: 20.0, rotation: 0.0, bottom: false }, &[]).unwrap();
        let nodes = &zone.outline.as_ref().unwrap().polygons[0].outline.as_ref().unwrap().nodes;
        assert_eq!(nodes.len(), 4);
        let Some(Geometry::Arc(arc)) = &nodes[2].geometry else { panic!("an arc node") };
        assert_eq!(arc.mid, Some(konnect_ipc::builders::vec2(10.0 - 0.707107, 20.0 + 26.207107)));
        assert_eq!(arc.end, Some(konnect_ipc::builders::vec2(9.0, 45.5)));
        assert_eq!(layer_names(&zone), ["F.Cu", "F.Paste"]);
        // Bottom: the arc is mirrored with its outline.
        let bottom = placed[0].to_zone(FootprintPose { x: 10.0, y: 20.0, rotation: 0.0, bottom: true }, &[]).unwrap();
        let Some(Geometry::Arc(arc)) = &bottom.outline.as_ref().unwrap().polygons[0].outline.as_ref().unwrap().nodes[2].geometry else { panic!() };
        assert_eq!(arc.start, Some(konnect_ipc::builders::vec2(10.0, 20.0 - 26.5)));

        let placement = r#"(footprint "X" (zone (layer "F.Cu") (keepout (vias not_allowed)) (placement (enabled yes) (sheetname "/A")) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1)))) (zone (layer "F.Cu") (keepout (vias not_allowed)) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1)))))"#;
        let (placed, skipped) = zones(&root(placement));
        assert_eq!(placed.len(), 1, "the placeable zone is still read");
        assert!(skipped[0].contains("placement"), "{skipped:?}");
        let copper = zones(&root(r#"(footprint "X" (zone (layer "F.Cu") (connect_pads yes (clearance 0.3)) (min_thickness 0.2) (fill (mode hatch) (thermal_gap 0.4) (thermal_bridge_width 0.6) (island_removal_mode 2) (island_area_min 3) (hatch_thickness 0.3) (hatch_gap 0.7) (hatch_orientation 45)) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1)))))"#)).0;
        assert_eq!(
            copper[0].kind,
            LibraryZoneKind::Copper {
                clearance_mm: 0.3,
                min_thickness_mm: 0.2,
                connection: kiapi::board::types::ZoneConnectionStyle::ZcsFull,
                thermal_gap_mm: 0.4,
                thermal_bridge_mm: 0.6,
                island_mode: kiapi::board::types::IslandRemovalMode::IrmArea,
                min_island_area_mm2: 3.0,
                hatch: Some((0.3, 0.7, 45.0)),
            }
        );
        let built = copper[0].to_zone(FootprintPose { x: 0.0, y: 0.0, rotation: 0.0, bottom: false }, &[]).unwrap();
        let Some(kiapi::board::types::zone::Settings::CopperSettings(settings)) = built.settings else { panic!() };
        assert_eq!(settings.fill_mode, kiapi::board::types::ZoneFillMode::ZfmHatched as i32);
        assert_eq!(settings.min_island_area, 3_000_000_000_000);
        assert_eq!(settings.connection.unwrap().thermal_spokes.unwrap().gap, Some(konnect_ipc::builders::distance(0.4)));
        // A zone only on inner layers the board lacks has nowhere to go.
        let deep = zones(&root(r#"(footprint "X" (zone (layer "In5.Cu") (keepout (vias not_allowed)) (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1)))))"#)).0;
        assert!(deep[0].to_zone(FootprintPose { x: 0.0, y: 0.0, rotation: 0.0, bottom: false }, &["In1.Cu".into()]).is_err());
    }
}
