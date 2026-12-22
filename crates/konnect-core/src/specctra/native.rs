//! Specctra export through KiCad's own exporter, for boards outside the strict
//! profile of [`super::export_dsn`].
//!
//! KiCad's `ExportSpecctraDSN` already represents what the strict exporter
//! refuses: roundrect, oval, trapezoid and custom pads, unplated holes, arc
//! outlines, back-side parts, repeated pad numbers and any copper layer count.
//! It runs here on the exact IPC snapshot the strict exporter would have read,
//! written to a private temporary directory, so the live board file is never
//! touched and the manifest stays bound to that revision.
//!
//! Zones need one change. KiCad writes every copper zone as a Specctra
//! `(plane …)` covering the zone outline, and Freerouting 2.1 treats those as
//! obstacles for every other net: on a 4-layer board with GND and +3V3 inner
//! planes, no via of another net can cross them, and the router stalls with
//! most connections unrouted (measured: 35 of 41 left after 999 passes). With
//! the planes removed the same board routes completely. So the planes are
//! stripped from the DSN and reported. The layers stay, typed `power` when
//! KiCad typed them so, and Freerouting does not route on a power layer; the
//! zone nets are routed as ordinary nets on the signal layers. Refilling the
//! zones after import reconnects the planes, and the import's DRC runs with
//! refill.
//!
//! The reverse manifest is built from this DSN itself (schema 2), not by
//! correlating it with the strict exporter's output, which cannot exist for
//! these boards.

use super::{
    dsn_atom, parse_dsn_sexp, sha256_hex, ExportBundle, Manifest,
    ManifestComponent, ManifestLayer, ManifestNet, ManifestPadstack, ManifestPin, PadShape,
    SupportedProfile,
};
use anyhow::{bail, Context, Result};
use konnect_sexp::{parse_sexp, SexpNode};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Version 2 manifests come from a KiCad-native DSN.
pub(crate) const NATIVE_SCHEMA_VERSION: u32 = 2;

const EXPORT_TIMEOUT: Duration = Duration::from_secs(180);

/// The only code this runs: load the board, export the DSN. Paths arrive as
/// arguments, never interpolated into the script.
const EXPORT_SCRIPT: &str = "import sys, pcbnew\n\
board = pcbnew.LoadBoard(sys.argv[1])\n\
sys.exit(0 if pcbnew.ExportSpecctraDSN(board, sys.argv[2]) else 3)\n";

/// A plane `(plane NET (polygon LAYER …))` removed from the DSN.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RemovedPlane {
    pub net: String,
    pub layer: String,
}

#[derive(Debug, Clone)]
pub(crate) struct NativeExport {
    pub bundle: ExportBundle,
    pub removed_planes: Vec<RemovedPlane>,
    /// Plane nets on a solid inner plane whose fill joins every drop: left
    /// out of the routing job, because the refilled planes connect them.
    /// Since Pass 26 this holds whether or not every pad is fanned out; the
    /// pads with no way down are in `plane_pads_unconnected`.
    pub left_to_planes: Vec<String>,
    /// Plane nets kept in the routing job, because every inner pour of
    /// theirs is on a `mixed` layer: routes on
    /// that layer can cut the pour into islands, so the net's own traces must
    /// connect its pads.
    pub kept_for_mixed_planes: Vec<String>,
    /// Nets with a local island on a power-typed layer that cannot serve
    /// their pads (`kept_partial_plane`): routed as ordinary nets, the pour
    /// kept. (A real plane whose fill misses some drops leaves the job; the
    /// drops are reported in `plane_status`.)
    pub kept_for_partial_planes: Vec<String>,
    /// Pads of the nets left to their planes with no way down yet (no via,
    /// no pour, `no_site` after a fan-out): nothing routes them, so they stay
    /// open until they are fanned out (Pass 26).
    pub plane_pads_unconnected: Vec<crate::tools::plane_status::PlanePad>,
    /// Every plane net with its disposition and pad counts (`plane_status`).
    pub plane_status: serde_json::Value,
    /// Nets moved into a class of their own because a `.kicad_dru` width
    /// minimum names them and is wider than their class (Pass 26, M3).
    pub widened_classes: Vec<WidenedClass>,
    /// Review H-L2: the DSN clearances raised to the `.kicad_dru`'s
    /// board-wide spacing floor; `None` when none was below it.
    pub clearance_floor: Option<ClearanceFloor>,
    /// Nets left to a solid plane that is split, or has no fill: an open no
    /// route makes (`join_plane_pieces`, `refill_zones`; review H-A).
    pub plane_fill_issues: Vec<serde_json::Value>,
    /// Inner layers typed `signal` in the board that the DSN types `power`
    /// (they carry a plane), with the other nets' track count there.
    pub retyped_signal_layers: Vec<serde_json::Value>,
    /// Open pads of plane nets kept in the job: left out of their net in
    /// the DSN, so the router never joins them by traces (the import would
    /// reject that); fan them out (re-review Q1).
    pub kept_plane_pads_unconnected: Vec<crate::tools::plane_status::PlanePad>,
    /// Kept plane nets whose pour already joins every other pad: left out of
    /// the job, nothing to route (re-review N3).
    pub kept_nets_already_joined: Vec<String>,
    /// Nets in the job whose pins the board's copper does not yet join into
    /// one piece: the routing demand. Empty: nothing to autoroute (Pass 27
    /// review Low).
    pub nets_to_route: Vec<String>,
    pub copper_layers: usize,
    pub power_layers: Vec<String>,
    pub custom_rules: bool,
    /// What a grouped export put in the routing job; `None` for a whole-board
    /// export.
    pub group: Option<GroupReport>,
}

/// The nets one grouped autoroute job routes: named nets plus every member
/// of the named net classes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RoutingGroup {
    pub nets: BTreeSet<String>,
    pub classes: BTreeSet<String>,
}

/// A requested net that is not in the routing job, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct NetNotRouted {
    pub net: String,
    pub reason: String,
}

/// What a grouped export did.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct GroupReport {
    /// The nets in the routing job, sorted.
    pub nets: Vec<String>,
    /// Requested nets (directly or through a class) left out of the job.
    pub not_in_job: Vec<NetNotRouted>,
    /// Nets of the board's job that are not in the group: their pads stay as
    /// obstacles with no net, their copper becomes keep-outs.
    pub nets_held_fixed: usize,
    /// Existing tracks and vias of the group's own nets written `(type fix)`:
    /// the router connects to them but neither moves them nor writes them back
    /// into the session.
    pub fixed_group_wiring: usize,
}

/// The Python that can `import pcbnew`: `KONNECT_KICAD_PYTHON` when set, else
/// the interpreter KiCad ships with `kicad-cli` (Windows, macOS), else
/// `python3` (Linux packages install `pcbnew` into the system Python).
pub(crate) fn kicad_python(kicad_cli: &str) -> PathBuf {
    if let Some(explicit) = std::env::var_os("KONNECT_KICAD_PYTHON") {
        return PathBuf::from(explicit);
    }
    python_beside(&crate::tools::cli::resolve_cli_executable(kicad_cli)).unwrap_or_else(|| PathBuf::from("python3"))
}

/// The interpreter KiCad ships with this `kicad-cli`: beside it (Windows), or
/// in the app bundle's Python framework (macOS: `Contents/MacOS/kicad-cli`,
/// `Contents/Frameworks/Python.framework`).
fn python_beside(kicad_cli: &Path) -> Option<PathBuf> {
    let dir = kicad_cli.parent()?;
    ["python.exe", "python3", "../Frameworks/Python.framework/Versions/Current/bin/python3"]
        .iter()
        .map(|name| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Run KiCad's exporter on `snapshot` and build the bundle.
pub(crate) async fn export(
    python: &Path,
    board_path: &Path,
    snapshot: &str,
    group: Option<&RoutingGroup>,
) -> Result<NativeExport> {
    let dsn = run_kicad_exporter(python, board_path, snapshot).await?;
    lower_grouped(board_path, snapshot, &dsn, group)
}

async fn run_kicad_exporter(python: &Path, board_path: &Path, snapshot: &str) -> Result<String> {
    let temp = tempfile::tempdir().context("create private export directory")?;
    let stem = board_path
        .file_stem()
        .context("board path has no file name")?;
    let board = temp.path().join(stem).with_extension("kicad_pcb");
    std::fs::write(&board, snapshot).context("write board snapshot for KiCad's exporter")?;
    // The project file carries the net classes the exporter turns into
    // Specctra classes; without it every net would get the defaults.
    let project = board_path.with_extension("kicad_pro");
    if project.is_file() {
        std::fs::copy(&project, board.with_extension("kicad_pro"))
            .context("copy project file for KiCad's exporter")?;
    }
    let dsn_path = board.with_extension("dsn");
    let mut command = tokio::process::Command::new(python);
    command
        .arg("-I")
        .arg("-c")
        .arg(EXPORT_SCRIPT)
        .arg(&board)
        .arg(&dsn_path)
        .current_dir(temp.path())
        .kill_on_drop(true);
    let output = tokio::time::timeout(EXPORT_TIMEOUT, command.output())
        .await
        .context("KiCad's Specctra exporter timed out")?
        .with_context(|| format!("start {} to run KiCad's Specctra exporter", python.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr
            .lines()
            .filter(|line| !line.contains("Debug:") && !line.starts_with("swig/python"))
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "KiCad's Specctra exporter failed ({}) using {}: {}",
            output.status,
            python.display(),
            tail.chars().rev().take(600).collect::<String>().chars().rev().collect::<String>()
        );
    }
    std::fs::read_to_string(&dsn_path).context("read the DSN KiCad exported")
}

/// Strip planes and build the schema-2 manifest. Separate from the process
/// call so it can be tested on a stored KiCad DSN.
#[cfg(test)]
pub(crate) fn lower(board_path: &Path, snapshot: &str, raw_dsn: &str) -> Result<NativeExport> {
    lower_grouped(board_path, snapshot, raw_dsn, None)
}

/// [`lower`], optionally restricted to a routing group: only the group's nets
/// stay in the job, and all existing copper is fixed.
pub(crate) fn lower_grouped(
    board_path: &Path,
    snapshot: &str,
    raw_dsn: &str,
    group: Option<&RoutingGroup>,
) -> Result<NativeExport> {
    let board = parse_sexp(snapshot).context("parse KiCad IPC board snapshot")?;
    if board.head() != Some("kicad_pcb") {
        bail!("KiCad IPC snapshot root is not 'kicad_pcb'");
    }
    let (dsn, removed_planes) = strip_planes(raw_dsn)?;
    // Which nets the planes carry, and where each plane pad stands: the one
    // definition every Tier 2 tool shares (`plane_status`, Pass 26 review
    // H1). A plane net on a solid inner plane leaves the job whatever its
    // pads' state; pads without a way down are reported, never routed as
    // traces (a routed daisy chain breaks the own-via rule).
    // Review F-INT1: an intent file that cannot be used refuses the export.
    let intent = crate::tools::design_intent::intent_or_refusal(board_path, "export_specctra_dsn").map_err(|refusal| anyhow::anyhow!(refusal))?.0;
    let status = crate::tools::plane_status::PlaneStatus::read(&board, &intent);
    // The solid plane layers are typed `power` in the DSN: Freerouting never
    // routes there (`freerouting-2-3-0-structure-java`). A `mixed` layer
    // stays `(type signal)` and routable.
    let dsn = retype_as_power(&dsn, &status.nets.solid_layers)?;
    use crate::tools::plane_status::Disposition;
    let left_to_planes = status.nets.left_to_planes();
    let kept_for_mixed_planes = status.nets.with(Disposition::KeptForMixedPlane);
    // A local island on a power layer that cannot serve its net's pads: the
    // net is routed as an ordinary net, its pour kept (re-review Q4). (A
    // real plane whose fill misses some drops leaves the job, and the drops
    // are reported in plane_status.nets[].off_plane.)
    let kept_for_partial_planes: Vec<String> = status.nets.partial.keys().cloned().collect();
    let plane_pads_unconnected: Vec<crate::tools::plane_status::PlanePad> =
        status.unconnected_left_to_planes().into_iter().cloned().collect();
    // A split or unfilled solid plane is an open no route makes (review H-A).
    let plane_fill_issues: Vec<serde_json::Value> = status
        .nets
        .nets
        .values()
        .filter(|n| n.disposition == Disposition::LeftToPlane)
        .filter_map(|n| n.fill_issue.as_ref().map(|f| serde_json::json!({"net": n.net, "action": f.action, "pieces": f.pieces, "detail": f.detail})))
        .collect();
    // A signal-typed inner layer the DSN types `power` loses its routing
    // (review M-D): say so, with the other nets' copper on it.
    let tracks = konnect_sexp::board::tracks(&board).items;
    let retyped_signal_layers: Vec<serde_json::Value> = status
        .nets
        .signal_typed_solid_layers()
        .into_iter()
        .map(|layer| {
            let planes_here: Vec<String> = status.nets.nets.values().filter(|n| n.solid_layers.contains(&layer)).map(|n| n.net.clone()).collect();
            let other_tracks = tracks.iter().filter(|t| t.layer == layer && t.net.as_ref().is_none_or(|n| !planes_here.contains(n))).count();
            serde_json::json!({"layer": layer, "plane_nets": planes_here, "other_net_tracks": other_tracks})
        })
        .collect();
    let before_planes = dsn.clone();
    // Plane nets kept in the job (routed as traces): their pads with no way
    // down are left out of the job (`drop_pins`) and reported (re-review Q1).
    let kept = status.kept_in_job();
    let kept_plane_pads_unconnected: Vec<crate::tools::plane_status::PlanePad> =
        status.pads.iter().filter(|p| p.state == "unconnected" && kept.contains(&p.net)).cloned().collect();
    // A kept plane net whose pour already joins every other pad (all
    // `connected`, `excepted` or joined against the rule) has nothing to
    // route: the router would lay the whole net over the pour, and the
    // import would throw it away (re-review N3, 160 mm of GND). It leaves
    // the job; its open pads are still reported.
    // A through-hole pad the judge does not see, off the net's pour, keeps
    // the net in the job: the pre-check counts its airwire as demand, and
    // the router joins it (review Low).
    let copper = crate::tools::plane_status::BoardCopper::read(&board);
    let kept_nets_already_joined: Vec<String> = kept
        .iter()
        .filter(|net| {
            let pads: Vec<&crate::tools::plane_status::PlanePad> = status.pads.iter().filter(|p| &p.net == *net && p.state != "unconnected").collect();
            !pads.is_empty()
                && pads.iter().all(|p| matches!(p.state, "connected" | "excepted" | "fails_rule"))
                && crate::tools::plane_status::through_hole_pads_off_fill(&copper, net).is_empty()
        })
        .cloned()
        .collect();
    let mut dropped = left_to_planes.clone();
    dropped.extend(kept_nets_already_joined.iter().cloned());
    let dsn = drop_nets(&dsn, &dropped)?;
    // A kept plane net's pads with no way down leave its net in the DSN, so
    // Freerouting never joins them by traces (the import would reject that
    // as a daisy chain); they are reported as fan-out work (re-review Q1).
    let pads_all = crate::tools::fanout::copper_pads(&board);
    let dsn = drop_pins(&dsn, &kept_plane_pads_unconnected, &pads_all)?;
    let (dsn, group_report) = match group {
        Some(group) => {
            let (dsn, report) = restrict_to_group(&board, &dsn, &before_planes, group, &dropped)?;
            (dsn, Some(report))
        }
        None => (dsn, None),
    };
    // Intent widths the net classes do not carry (a `.kicad_dru` track-width
    // minimum naming the net) go into the DSN as a class of their own, so the
    // router lays them at the width the import's DRC checks (review M3).
    let net_rules = crate::tools::routability::NetRules::for_board(board_path);
    let (dsn, widened_classes) = match &net_rules {
        Some(rules) => widen_classes(&dsn, rules)?,
        None => (dsn, Vec::new()),
    };
    // Review H-L2: the router keeps the board-wide spacing floor of the
    // `.kicad_dru` (the fab rules' physical_clearance), not only the class
    // clearance, which may be smaller.
    let (dsn, clearance_floor) = match net_rules.as_ref().and_then(|r| r.clearance_floor()) {
        Some((mm, rule)) => {
            let (dsn, raised) = raise_clearances(&dsn, mm)?;
            (dsn, (!raised.is_empty()).then(|| ClearanceFloor { mm, rule: rule.to_string(), raised }))
        }
        None => (dsn, None),
    };
    let dsn = edge_clearance_keepouts(&dsn, board_edge_clearance_mm(board_path))?;
    // Pass 33 (board run N2): one board, one DSN text, whatever order KiCad
    // listed it in (net codes follow the editor's history).
    let dsn = canonical_dsn(&dsn);
    // Not `validate_dsn_syntax`: Topola's reader rejects KiCad's own image
    // outlines (`(outline (polygon …))`, which every stock footprint with a
    // courtyard polygon produces). The structural parse below plus the
    // manifest checks are the gate; the router is the real consumer.
    let root = parse_dsn_sexp(&dsn)?;
    if root.head() != Some("pcb") {
        bail!("KiCad's Specctra export root is not 'pcb'");
    }
    // The demand: job nets whose pins lie in more than one copper piece.
    let nets_to_route: Vec<String> = {
        let mut open = Vec::new();
        for net in root.find("network").map(|n| n.find_all("net")).unwrap_or_default() {
            let Some(name) = net.children().and_then(|c| c.get(1)).and_then(|c| c.as_str()) else { continue };
            let pins: BTreeSet<String> = net
                .find("pins")
                .map(|p| p.children().unwrap_or_default().iter().skip(1).filter_map(|c| c.as_str()).map(|c| c.split('@').next().unwrap_or(c).to_string()).collect())
                .unwrap_or_default();
            if pins.len() < 2 {
                continue;
            }
            let islands = copper.islands(name);
            let roots: BTreeSet<usize> = islands
                .pads
                .iter()
                .zip(&islands.pad_root)
                .filter(|(p, _)| pins.contains(&format!("{}-{}", p.reference, p.number)))
                .map(|(_, r)| *r)
                .collect();
            if roots.len() != 1 {
                open.push(name.to_string());
            }
        }
        open.sort();
        open
    };
    // A grouped export fixes every existing item, so it need not be locked.
    let (locked_tracks, locked_vias) = if group_report.is_some() {
        existing_routing(&board)?
    } else {
        locked_routing(&board)?
    };

    // Layers: every DSN layer must be a copper layer of the board.
    let board_copper = konnect_sexp::layers::copper(&konnect_sexp::layers::layers(&board))
        .into_iter()
        .map(|layer| layer.name.clone())
        .collect::<BTreeSet<_>>();
    let structure = root.find("structure").context("DSN has no structure")?;
    let mut layers = Vec::new();
    let mut power_layers = Vec::new();
    for layer in structure.find_all("layer") {
        let name = dsn_atom(layer, 1, "layer name")?.to_string();
        if !board_copper.contains(&name) {
            // KiCad's exporter writes a renamed layer under its user name;
            // the plane handling (and the session import) know layers by
            // KiCad's own names, so such a board is refused, not half-routed.
            bail!(
                "KiCad's DSN names layer '{name}', which is not a copper layer of the board by its \
                 standard name (board copper layers: {}). If the layer was renamed in Board Setup, \
                 restore the standard name (F.Cu, In<n>.Cu, B.Cu) and export again",
                board_copper.iter().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        let index = layer
            .find("property")
            .and_then(|property| property.find("index"))
            .and_then(|index| index.get(1))
            .and_then(SexpNode::as_str)
            .context("DSN layer has no index")?
            .parse::<usize>()
            .context("DSN layer index is not an integer")?;
        if layer.find("type").and_then(|kind| kind.get(1)).and_then(SexpNode::as_str)
            == Some("power")
        {
            power_layers.push(name.clone());
        }
        layers.push(ManifestLayer {
            kicad_name: name.clone(),
            dsn_name: name,
            index,
        });
    }
    if layers.len() < 2 || layers.len() != board_copper.len() {
        bail!(
            "KiCad's DSN has {} copper layers but the board has {}",
            layers.len(),
            board_copper.len()
        );
    }
    let layer_names = layers
        .iter()
        .map(|layer| layer.dsn_name.clone())
        .collect::<BTreeSet<_>>();

    // Padstacks. Vias are the ones the structure lists; their names encode
    // KiCad's size and drill (`Via[0-3]_600:300_um`), and the import needs both.
    let via_names = structure
        .find("via")
        .and_then(SexpNode::children)
        .unwrap_or_default()
        .iter()
        .skip(1)
        .filter_map(SexpNode::as_str)
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
    if via_names.is_empty() {
        bail!("KiCad's DSN declares no via padstack");
    }
    let library = root.find("library").context("DSN has no library")?;
    let mut padstacks = Vec::new();
    for padstack in library.find_all("padstack") {
        let name = dsn_atom(padstack, 1, "padstack name")?.to_string();
        let shape_layers = padstack
            .find_all("shape")
            .iter()
            .filter_map(|shape| shape.get(1))
            .filter_map(|geometry| geometry.get(1).and_then(SexpNode::as_str))
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        if via_names.contains(&name) {
            let (size_um, drill_um) = via_geometry(&name)?;
            if shape_layers != layer_names {
                bail!("via padstack '{name}' does not span every copper layer");
            }
            padstacks.push(ManifestPadstack {
                name,
                purpose: "via".to_string(),
                shape: PadShape::Circle,
                layers: shape_layers.into_iter().collect(),
                size_x_um: size_um,
                size_y_um: size_um,
                drill_um: Some(drill_um),
            });
        } else {
            // Pad geometry is KiCad's; the import only needs the name to exist.
            padstacks.push(ManifestPadstack {
                name,
                purpose: "pad".to_string(),
                shape: PadShape::Native,
                layers: shape_layers.into_iter().collect(),
                size_x_um: 0,
                size_y_um: 0,
                drill_um: None,
            });
        }
    }
    if let Some(missing) = via_names
        .iter()
        .find(|name| !padstacks.iter().any(|padstack| &padstack.name == *name))
    {
        bail!("KiCad's DSN lists via '{missing}' but defines no padstack for it");
    }

    // Images: pin name → padstack.
    let mut images = BTreeMap::<String, Vec<(String, String)>>::new();
    for image in library.find_all("image") {
        let name = dsn_atom(image, 1, "image name")?.to_string();
        let mut pins = Vec::new();
        for pin in image.find_all("pin") {
            // `(pin <padstack> [(rotate <deg>)] <pin id> <x> <y>)`: a pad
            // rotated within its footprint puts a list before the id.
            let name = pin
                .children()
                .unwrap_or_default()
                .iter()
                .skip(2)
                .find_map(SexpNode::as_str)
                .context("DSN is missing pin name")?;
            pins.push((
                name.to_string(),
                dsn_atom(pin, 1, "pin padstack")?.to_string(),
            ));
        }
        if images.insert(name.clone(), pins).is_some() {
            bail!("KiCad's DSN repeats image '{name}'");
        }
    }

    // Network: pin → net, net → class.
    let network = root.find("network").context("DSN has no network")?;
    let mut pin_nets = BTreeMap::<String, String>::new();
    let mut net_pins = BTreeMap::<String, Vec<String>>::new();
    for net in network.find_all("net") {
        let name = dsn_atom(net, 1, "net name")?.to_string();
        let pins = net
            .find("pins")
            .and_then(SexpNode::children)
            .unwrap_or_default()
            .iter()
            .skip(1)
            .filter_map(SexpNode::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>();
        for pin in &pins {
            if pin_nets.insert(pin.clone(), name.clone()).is_some() {
                bail!("KiCad's DSN puts pin '{pin}' on two nets");
            }
        }
        if net_pins.insert(name.clone(), pins).is_some() {
            bail!("KiCad's DSN repeats net '{name}'");
        }
    }
    let mut net_classes = BTreeMap::<String, String>::new();
    for class in network.find_all("class") {
        let class_name = dsn_atom(class, 1, "class name")?.to_string();
        for net in class
            .children()
            .unwrap_or_default()
            .iter()
            .skip(2)
            .filter_map(SexpNode::as_str)
        {
            net_classes.insert(net.to_string(), class_name.clone());
        }
    }
    // A net with no pins (a zone-only or track-only net) gives the router
    // nothing to connect, so it is not part of the job.
    net_pins.retain(|_, pins| !pins.is_empty());
    let nets = net_pins
        .iter()
        .map(|(name, pins)| {
            Ok(ManifestNet {
                name: name.clone(),
                pins: pins.clone(),
                class_name: net_classes
                    .get(name)
                    .cloned()
                    .with_context(|| format!("KiCad's DSN puts net '{name}' in no class"))?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    // Placement, bound to the board's footprints by reference.
    let kiids = footprint_kiids(&board)?;
    let placement = root.find("placement").context("DSN has no placement")?;
    let mut components = Vec::new();
    let mut sides = BTreeSet::new();
    for component in placement.find_all("component") {
        let image_name = dsn_atom(component, 1, "component image")?.to_string();
        let image_pins = images
            .get(&image_name)
            .with_context(|| format!("DSN placement uses unknown image '{image_name}'"))?;
        for place in component.find_all("place") {
            let reference = dsn_atom(place, 1, "place reference")?.to_string();
            let x_um = whole_um(place, 2, &reference)?;
            let y_um = whole_um(place, 3, &reference)?;
            let side = dsn_atom(place, 4, "place side")?.to_string();
            if side != "front" && side != "back" {
                bail!("component '{reference}' has unknown side '{side}'");
            }
            sides.insert(side.clone());
            let rotation_degrees: f64 = dsn_atom(place, 5, "place rotation")?
                .parse()
                .with_context(|| format!("component '{reference}' rotation is not a number"))?;
            // KiCad writes -90 where Freerouting writes 270.
            let rotation_degrees = rotation_degrees.rem_euclid(360.0);
            let kiid = kiids
                .get(&reference)
                .cloned()
                .with_context(|| format!("DSN component '{reference}' is not on the board"))?;
            let pads = image_pins
                .iter()
                .map(|(pin, padstack)| {
                    let dsn_pin = format!("{reference}-{pin}");
                    ManifestPin {
                        pad_number: pin.clone(),
                        net: pin_nets.get(&dsn_pin).cloned(),
                        dsn_pin,
                        padstack_name: padstack.clone(),
                    }
                })
                .collect();
            components.push(ManifestComponent {
                reference,
                kiid,
                image_name: image_name.clone(),
                x_um,
                y_um,
                rotation_degrees,
                side,
                pads,
            });
        }
    }
    if components.is_empty() {
        bail!("KiCad's DSN places no components");
    }
    let mut seen = BTreeSet::new();
    if let Some(repeated) = components
        .iter()
        .find(|component| !seen.insert(component.reference.as_str()))
    {
        bail!(
            "reference '{}' is on more than one footprint; the SES cannot be mapped back",
            repeated.reference
        );
    }

    let custom_rules = board_path.with_extension("kicad_dru").is_file();
    let copper_zones = !board.find_all("zone").is_empty();
    let source_sha256 = sha256_hex(snapshot.as_bytes());
    let pad_count = components.iter().map(|component| component.pads.len()).sum();
    let manifest = Manifest {
        schema_version: NATIVE_SCHEMA_VERSION,
        board_path: board_path.display().to_string(),
        source_sha256: source_sha256.clone(),
        coordinate_unit: "um".to_string(),
        resolution: super::DSN_RESOLUTION as u32,
        supported_profile: SupportedProfile {
            copper_layers: layers.len() as u32,
            component_side: if sides.contains("back") { "both" } else { "front" }.to_string(),
            pad_shapes: vec!["kicad_native".to_string()],
            existing_routing: locked_tracks + locked_vias > 0,
            locked_track_count: locked_tracks,
            locked_via_count: locked_vias,
            copper_zones,
            custom_rules,
            outline: "kicad_native".to_string(),
            plane_layers: power_layers.clone(),
            existing_routing_fixed: group_report.is_some(),
        },
        layers,
        components,
        nets,
        padstacks,
        routing_group: group_report.as_ref().map(|report| report.nets.clone()),
    };
    let component_count = manifest.components.len();
    let net_count = manifest.nets.len();
    let class_count = net_classes.values().collect::<BTreeSet<_>>().len();
    let copper_layers = manifest.layers.len();
    let manifest = serde_json::to_string_pretty(&manifest).context("serialize routing manifest")?;
    Ok(NativeExport {
        bundle: ExportBundle {
            dsn,
            manifest,
            source_sha256,
            component_count,
            pad_count,
            net_count,
            class_count,
        },
        removed_planes,
        left_to_planes,
        kept_for_mixed_planes,
        kept_for_partial_planes,
        plane_pads_unconnected,
        plane_status: status.json(),
        widened_classes,
        clearance_floor,
        plane_fill_issues,
        retyped_signal_layers,
        kept_plane_pads_unconnected,
        kept_nets_already_joined,
        nets_to_route,
        copper_layers,
        power_layers,
        custom_rules,
        group: group_report,
    })
}

/// Remove every `(plane …)` form, keeping the rest of the DSN byte-for-byte.
/// The spans of the child lists of the list opening at `open`, and the
/// index of its closing parenthesis. DSN strings are `"…"` without escapes
/// (`(string_quote ")`).
fn child_spans(text: &str, open: usize) -> (Vec<(usize, usize)>, usize) {
    let b = text.as_bytes();
    let mut spans = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let mut in_str = false;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            // `(string_quote ")` declares the quote: it opens no string.
            b'"' if !in_str && text[..i].trim_end().ends_with("string_quote") => {}
            b'"' => in_str = !in_str,
            b'(' if !in_str => {
                depth += 1;
                if depth == 2 {
                    start = i;
                }
            }
            b')' if !in_str => {
                if depth == 2 {
                    spans.push((start, i + 1));
                }
                depth -= 1;
                if depth == 0 {
                    return (spans, i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    (spans, b.len())
}

/// The first `n` tokens of a form (its head and name).
fn form_tokens(form: &str, n: usize) -> Vec<String> {
    let inner = form.trim_start();
    dsn_tokens(inner.strip_prefix('(').unwrap_or(inner)).into_iter().take(n).collect()
}

/// Natural order key: digit runs compared as numbers (J1-2 before J1-10).
fn natural_key(s: &str) -> Vec<(u8, u64, String)> {
    let mut out = Vec::new();
    let mut digits = String::new();
    let mut other = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            if !other.is_empty() {
                out.push((1, 0, std::mem::take(&mut other)));
            }
            digits.push(c);
        } else {
            if !digits.is_empty() {
                out.push((0, digits.parse().unwrap_or(u64::MAX), std::mem::take(&mut digits)));
            }
            other.push(c);
        }
    }
    if !digits.is_empty() {
        out.push((0, digits.parse().unwrap_or(u64::MAX), digits));
    }
    if !other.is_empty() {
        out.push((1, 0, other));
    }
    out
}

/// The list opening at `open` with its child lists reordered by `key`
/// (stable; text between children kept as the first separator).
fn reorder<K: Ord>(text: &str, open: usize, mut rewrite: impl FnMut(&str) -> String, key: impl Fn(&str) -> K) -> String {
    let (spans, close) = child_spans(text, open);
    if spans.is_empty() {
        return text[open..=close.min(text.len() - 1)].to_string();
    }
    let sep = if spans.len() > 1 { &text[spans[0].1..spans[1].0] } else { "" };
    let mut children: Vec<String> = spans.iter().map(|(a, e)| rewrite(&text[*a..*e])).collect();
    children.sort_by_cached_key(|c| key(c));
    let mut out = text[open..spans[0].0].to_string();
    out.push_str(&children.join(sep));
    out.push_str(&text[spans.last().unwrap().1..=close]);
    out
}

/// Pass 33 (board run N2): Freerouting routes in the order the DSN lists
/// things (insertion order: `(network)` nets give the net numbers, then
/// components in `(placement)` order with their image's pins, then
/// `(wiring)`; docdb `freerouting-2-3-0-undoableobjects-java`,
/// `freerouting-2-3-0-network-java`, `freerouting-2-3-0-item-java`;
/// reports/pass33-artefacts/research/freerouting-neck-determinism.md). KiCad's exporter
/// lists nets by net code, which follows the editor's history, so two clean
/// builds of one board give two DSNs and two routings. Sorted here:
/// placement components by image and their places by reference; library
/// images and padstacks by name; network nets by name (pins sorted), then
/// classes by name (their nets sorted); wiring by its text. Layers and the
/// rest of the structure keep KiCad's order (a layer's index is meaningful).
pub(crate) fn canonical_dsn(dsn: &str) -> String {
    let Some(root) = dsn.find('(') else { return dsn.to_string() };
    let (sections, close) = child_spans(dsn, root);
    let mut out = String::with_capacity(dsn.len());
    let mut copied = 0;
    for (a, e) in sections {
        let section = &dsn[a..e];
        let head = form_tokens(section, 1).pop().unwrap_or_default();
        let group = |heads: &[&str], form: &str| {
            let t = form_tokens(form, 2);
            let rank = t.first().and_then(|h| heads.iter().position(|x| x == h)).unwrap_or(heads.len());
            (rank, natural_key(t.get(1).map(|n| n.trim_matches('"')).unwrap_or("")), form.to_string())
        };
        let rewritten = match head.as_str() {
            "placement" => reorder(section, 0, |component| reorder(component, 0, |p| p.to_string(), |place| group(&["place"], place)), |c| group(&["component"], c)),
            "library" => reorder(section, 0, |item| item.to_string(), |item| group(&["image", "padstack"], item)),
            "network" => reorder(
                section,
                0,
                |item| {
                    let t = form_tokens(item, 1);
                    match t.first().map(String::as_str) {
                        Some("net") => reorder(item, 0, |pins| sort_atoms(pins, 1), |c| group(&["pins"], c)),
                        Some("class") => sort_class_nets(item),
                        _ => item.to_string(),
                    }
                },
                |item| group(&["net", "class"], item),
            ),
            "wiring" => reorder(section, 0, |w| w.to_string(), |w| group(&["wire", "via"], w)),
            _ => section.to_string(),
        };
        out.push_str(&dsn[copied..a]);
        out.push_str(&rewritten);
        copied = e;
    }
    let _ = close;
    out.push_str(&dsn[copied..]);
    out
}

/// Pass 35: the largest `order_seed` `export_specctra_dsn` takes (0 is the
/// canonical order).
pub(crate) const MAX_ORDER_SEED: u64 = u32::MAX as u64;

/// SplitMix64 (Steele, Lea, Flood 2014; the reference generator Java's
/// `SplittableRandom` uses): a fixed, documented stream for one seed, so a
/// seeded job text never depends on a library version.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (n ≥ 1), by rejection (no modulo bias).
    fn below(&mut self, n: usize) -> usize {
        let n = n as u64;
        let zone = u64::MAX - (u64::MAX % n);
        loop {
            let v = self.next();
            if v < zone {
                return (v % n) as usize;
            }
        }
    }

    /// Fisher–Yates (Durstenfeld) shuffle.
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

/// The list opening at `open` with the child lists of each head in `heads`
/// shuffled among that head's places (other children stay where they are),
/// each child first rewritten by `rewrite`.
fn shuffle_children(text: &str, open: usize, heads: &[&str], rng: &mut SplitMix64, mut rewrite: impl FnMut(&str, &mut SplitMix64) -> String) -> String {
    let (spans, close) = child_spans(text, open);
    if spans.is_empty() {
        return text[open..=close.min(text.len() - 1)].to_string();
    }
    let sep = if spans.len() > 1 { &text[spans[0].1..spans[1].0] } else { "" };
    let mut children: Vec<String> = spans.iter().map(|(a, e)| rewrite(&text[*a..*e], rng)).collect();
    // Each head among its own places: nets stay before classes, wires
    // before vias, as the canonical text has them.
    for head in heads {
        let slots: Vec<usize> = (0..children.len()).filter(|&i| form_tokens(&children[i], 1).first().is_some_and(|h| h == head)).collect();
        let mut picked: Vec<String> = slots.iter().map(|&i| std::mem::take(&mut children[i])).collect();
        rng.shuffle(&mut picked);
        for (slot, child) in slots.into_iter().zip(picked) {
            children[slot] = child;
        }
    }
    let mut out = text[open..spans[0].0].to_string();
    out.push_str(&children.join(sep));
    out.push_str(&text[spans.last().unwrap().1..=close]);
    out
}

/// Pass 35 (eth board run 2026-12-03): the canonical job text with its
/// routing order permuted from `seed`, so a retry of one board is a new
/// sample of Freerouting's sequential router. `0` is the canonical text
/// itself, byte for byte.
///
/// Freerouting routes in the order of its board item list, which is the
/// DSN's insertion order: components in `(placement)` order, each with its
/// image's pins (`freerouting-2-3-0-network-java` 722–728, 835–882;
/// `-undoableobjects-java`, `-item-java`); the single-threaded batch pass
/// takes that "natural order" (`freerouting-2-3-0-batchautorouter-java`
/// 476–483, the airline sort disabled in 2.3; only the unused multi-thread
/// pass shuffles, with a fixed `Random(0)`). Net order matters in every
/// sequential router (`arxiv-2412-21035-ml-net-ordering-global-routing`;
/// OpenROAD's detailed router perturbs its reroute order from a seed,
/// `-or_seed`/`-or_k`, `openroad-drt-readme`, `openroad-drt-flexdr-maze-cpp`
/// 1573–1617). Permuted here: what feeds the item list, each section
/// measured alone on the eth job of 2026-12-03 (`reviews/pass35-report.md`,
/// three seeds each): the placement's components, each component's places,
/// each image's pins and the fixed wiring (fixed wires are connectable
/// items too) each changed the routing; the network's nets, the pins in a
/// net and the classes changed nothing and stay canonical. Structure,
/// layers, padstacks, the network, rules and every coordinate are
/// untouched; names are unchanged, so the KIID-keyed SES import maps any
/// seed's session the same way.
pub(crate) fn seeded_dsn(dsn: &str, seed: u64) -> String {
    let canonical = canonical_dsn(dsn);
    if seed == 0 {
        return canonical;
    }
    let dsn = canonical.as_str();
    let Some(root) = dsn.find('(') else { return canonical };
    // One stream per seed; the sections draw from it in file order.
    let mut rng = SplitMix64(seed ^ 0x6B6F_6E6E_6563_7435); // "konnect5"
    let (sections, _) = child_spans(dsn, root);
    let mut out = String::with_capacity(dsn.len());
    let mut copied = 0;
    for (a, e) in sections {
        let section = &dsn[a..e];
        let head = form_tokens(section, 1).pop().unwrap_or_default();
        let rewritten = match head.as_str() {
            "placement" => shuffle_children(section, 0, &["component"], &mut rng, |component, rng| shuffle_children(component, 0, &["place"], rng, |p, _| p.to_string())),
            "library" => shuffle_children(section, 0, &[], &mut rng, |item, rng| {
                if form_tokens(item, 1).first().map(String::as_str) == Some("image") {
                    shuffle_children(item, 0, &["pin"], rng, |p, _| p.to_string())
                } else {
                    item.to_string()
                }
            }),
            "wiring" => shuffle_children(section, 0, &["wire", "via"], &mut rng, |w, _| w.to_string()),
            _ => section.to_string(),
        };
        out.push_str(&dsn[copied..a]);
        out.push_str(&rewritten);
        copied = e;
    }
    out.push_str(&dsn[copied..]);
    out
}

/// A flat list `(head a b c)` with its atoms after the first `keep` sorted
/// naturally (a net's pins).
fn sort_atoms(form: &str, keep: usize) -> String {
    let inner = form.trim();
    let inner = inner.strip_prefix('(').and_then(|i| i.strip_suffix(')')).unwrap_or(inner);
    if !child_spans(form.trim(), 0).0.is_empty() {
        return form.to_string();
    }
    let atoms = dsn_tokens(inner);
    if atoms.len() <= keep {
        return form.to_string();
    }
    let (head, rest) = atoms.split_at(keep);
    let mut rest = rest.to_vec();
    rest.sort_by_cached_key(|a| natural_key(a.trim_matches('"')));
    format!("({} {})", head.join(" "), rest.join(" "))
}

/// A class `(class NAME net… (rule …) …)` with its net names sorted.
fn sort_class_nets(form: &str) -> String {
    // The first child list, found quote-aware: net names hold brackets
    // ("unconnected-(J1-SBU1-PadA8)").
    let Some(first_list) = child_spans(form, 0).0.first().map(|(a, _)| *a) else { return sort_atoms(form, 2) };
    let head = &form[..first_list];
    let atoms = dsn_tokens(head.trim_start_matches('('));
    if atoms.len() <= 2 {
        return form.to_string();
    }
    let mut nets = atoms[2..].to_vec();
    nets.sort_by_cached_key(|a| natural_key(a.trim_matches('"')));
    format!("({} {} {} {}", atoms[0], atoms[1], nets.join(" "), &form[first_list..])
}

fn strip_planes(dsn: &str) -> Result<(String, Vec<RemovedPlane>)> {
    let mut out = String::with_capacity(dsn.len());
    let mut removed = Vec::new();
    let mut rest = dsn;
    while let Some(start) = rest.find("(plane ") {
        let end = start + balanced_len(&rest[start..]).context("unbalanced (plane …) in DSN")?;
        let form = parse_dsn_sexp(&rest[start..end]).context("parse DSN plane")?;
        let net = dsn_atom(&form, 1, "plane net")?.to_string();
        let layer = form
            .find("polygon")
            .or_else(|| form.find("rect"))
            .or_else(|| form.find("circle"))
            .or_else(|| form.find("path"))
            .and_then(|shape| shape.get(1))
            .and_then(SexpNode::as_str)
            .unwrap_or_default()
            .to_string();
        removed.push(RemovedPlane { net, layer });
        // Drop the indentation in front of the form along with it.
        let keep = rest[..start].trim_end_matches([' ', '\t']);
        out.push_str(keep);
        rest = rest[end..].strip_prefix('\n').unwrap_or(&rest[end..]);
    }
    out.push_str(rest);
    Ok((out, removed))
}

/// The DSN pin name of a board pad: `REF-PAD`, and for the n-th repeat of
/// a pad number in its footprint (stacked twins, KiCad's order) `REF-PAD@n`
/// (re-review Low 1: `SW2-2` / `SW2-2@1`).
fn dsn_pin_name(pad: &crate::tools::plane_status::PlanePad, pads: &[crate::tools::fanout::CopperPad]) -> Option<String> {
    let (reference, number) = pad.pad.split_once('.')?;
    let at = pad.at.as_array().filter(|a| a.len() == 2).map(|a| (a[0].as_f64().unwrap_or(f64::NAN), a[1].as_f64().unwrap_or(f64::NAN)));
    let twins: Vec<&crate::tools::fanout::CopperPad> = pads.iter().filter(|p| p.reference == reference && p.number == number).collect();
    let index = match at {
        Some((x, y)) if twins.len() > 1 => twins.iter().position(|p| (p.center.0 - x).abs() < 2e-3 && (p.center.1 - y).abs() < 2e-3).unwrap_or(0),
        _ => 0,
    };
    Some(if index == 0 { format!("{reference}-{number}") } else { format!("{reference}-{number}@{index}") })
}

/// Take pads (`REF.PAD`, DSN pin `REF-PAD`, `REF-PAD@n` for a stacked twin)
/// out of their net's `(pins …)`.
fn drop_pins(dsn: &str, pads: &[crate::tools::plane_status::PlanePad], board_pads: &[crate::tools::fanout::CopperPad]) -> Result<String> {
    if pads.is_empty() {
        return Ok(dsn.to_string());
    }
    let mut by_net: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for p in pads {
        if let Some(pin) = dsn_pin_name(p, board_pads) {
            by_net.entry(p.net.as_str()).or_default().insert(pin);
        }
    }
    let mut out = String::with_capacity(dsn.len());
    let mut rest = dsn;
    while let Some(start) = rest.find("(net ") {
        let end = start + balanced_len(&rest[start..]).context("unbalanced DSN net")?;
        let form = &rest[start..end];
        let name = dsn_tokens(&form[5..]).first().cloned().unwrap_or_default();
        let name = name.trim_matches('"');
        match (by_net.get(name), form.find("(pins")) {
            (Some(drop), Some(at)) => {
                let pins_end = at + balanced_len(&form[at..]).context("unbalanced DSN pins")?;
                let pins = dsn_tokens(&form[at + 1..pins_end - 1]);
                let kept: Vec<&String> = pins.iter().skip(1).filter(|pin| !drop.contains(pin.trim_matches('"'))).collect();
                out.push_str(&rest[..start]);
                out.push_str(&form[..at]);
                out.push_str(&format!("(pins {})", kept.iter().map(|p| p.as_str()).collect::<Vec<_>>().join(" ")));
                out.push_str(&form[pins_end..]);
            }
            _ => out.push_str(&rest[..end]),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The DSN clearances the export raised to a `.kicad_dru` spacing floor.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct ClearanceFloor {
    pub mm: f64,
    pub rule: String,
    /// "structure" and the class names whose clearance was below the floor,
    /// each with its old value in µm.
    pub raised: Vec<(String, u64)>,
}

/// Raise every untyped `(clearance N)` of the DSN's structure rule and of
/// each class rule to `floor_mm` where N is smaller. Typed clearances
/// (`(clearance 50 (type smd_smd))`) are KiCad's own pad-to-pad figures and
/// stay. Only a DSN in `(unit um)` is changed (as `widen_classes`).
fn raise_clearances(dsn: &str, floor_mm: f64) -> Result<(String, Vec<(String, u64)>)> {
    let root = parse_dsn_sexp(dsn)?;
    if root.find("unit").and_then(|u| u.get(1)).and_then(SexpNode::as_str).is_some_and(|u| u != "um") {
        return Ok((dsn.to_string(), Vec::new()));
    }
    let floor_um = (floor_mm * 1000.0).round() as u64;
    let mut out = String::with_capacity(dsn.len());
    let mut raised = Vec::new();
    let mut rest = dsn;
    // The owner of the next `(clearance …)`: the last `(class NAME` or
    // `(structure` opened before it.
    let mut owner = String::new();
    loop {
        let next = ["(class ", "(structure", "(clearance "].iter().filter_map(|t| rest.find(t).map(|at| (at, *t))).min_by_key(|(at, _)| *at);
        let Some((at, tag)) = next else {
            out.push_str(rest);
            break;
        };
        match tag {
            "(class " => {
                owner = dsn_tokens(&rest[at + 1..]).get(1).cloned().unwrap_or_default();
                out.push_str(&rest[..at + tag.len()]);
                rest = &rest[at + tag.len()..];
            }
            "(structure" => {
                owner = "structure".to_string();
                out.push_str(&rest[..at + tag.len()]);
                rest = &rest[at + tag.len()..];
            }
            _ => {
                let end = at + balanced_len(&rest[at..]).context("unbalanced DSN clearance")?;
                let form = &rest[at..end];
                let tokens = dsn_tokens(&form[1..form.len() - 1]);
                let value = tokens.get(1).and_then(|v| v.parse::<f64>().ok());
                out.push_str(&rest[..at]);
                match value {
                    // `dsn_tokens` stops at a nested form: a typed
                    // clearance has one.
                    Some(v) if tokens.len() == 2 && !form[1..].contains('(') && (v.round() as u64) < floor_um => {
                        out.push_str(&format!("(clearance {floor_um})"));
                        raised.push((owner.clone(), v.round() as u64));
                    }
                    _ => out.push_str(form),
                }
                rest = &rest[end..];
            }
        }
    }
    Ok((out, raised))
}

/// A net the export gave its own DSN class, at the width its `.kicad_dru`
/// minimum asks.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct WidenedClass {
    pub net: String,
    pub class: String,
    pub from_class: String,
    pub width_um: u64,
    pub was_um: u64,
    pub rule: String,
}

/// Move every net whose resolved width (`NetRules::rule`: class, raised to
/// a `.kicad_dru` minimum naming it) is wider than its DSN class into a
/// class of its own: a copy of the old class (same via and clearance) with
/// the wider `(width …)`. Freerouting routes a net at its class width
/// (`freerouting-2-3-0-network-java`), and does not read `.kicad_dru`.
fn widen_classes(dsn: &str, rules: &crate::tools::routability::NetRules) -> Result<(String, Vec<WidenedClass>)> {
    let root = parse_dsn_sexp(dsn)?;
    let Some(network) = root.find("network") else { return Ok((dsn.to_string(), Vec::new())) };
    // Widths below are µm: KiCad writes `(unit um)`; any other unit is left
    // alone rather than mis-scaled (review Low 8).
    if root.find("unit").and_then(|u| u.get(1)).and_then(SexpNode::as_str).is_some_and(|u| u != "um") {
        return Ok((dsn.to_string(), Vec::new()));
    }
    let width_of = |class: &SexpNode| -> Option<u64> {
        class.find("rule")?.find("width")?.get(1)?.as_str()?.parse::<f64>().ok().map(|w| w.round() as u64)
    };
    let mut moves: Vec<(String, String, u64, u64, String)> = Vec::new();
    for class in network.find_all("class") {
        let name = dsn_atom(class, 1, "class name")?.to_string();
        let Some(width) = width_of(class) else { continue };
        for net in class.children().unwrap_or_default().iter().skip(2).filter_map(SexpNode::as_str) {
            let Some((wanted, rule)) = rules.dru_width(net) else { continue };
            let wanted_um = (wanted * 1000.0).round() as u64;
            if wanted_um > width {
                moves.push((net.to_string(), name.clone(), width, wanted_um, rule.to_string()));
            }
        }
    }
    if moves.is_empty() {
        return Ok((dsn.to_string(), Vec::new()));
    }
    let moved: Vec<String> = moves.iter().map(|m| m.0.clone()).collect();
    let quoted = |name: &str| if name.chars().any(|c| c.is_whitespace() || "()\"".contains(c)) { format!("\"{name}\"") } else { name.to_string() };
    // Take the nets out of their classes, and copy each source class.
    let mut out = String::with_capacity(dsn.len() + 256 * moves.len());
    let mut rest = dsn;
    let mut sources: BTreeMap<String, String> = BTreeMap::new();
    while let Some(start) = rest.find("(class ") {
        let end = start + balanced_len(&rest[start..]).context("unbalanced DSN class")?;
        let form = &rest[start..end];
        let body_end = form.find("(circuit").or_else(|| form.find("(rule")).unwrap_or(form.len() - 1);
        let tokens = dsn_tokens(&form[1..body_end]);
        let class_name = tokens.get(1).cloned().unwrap_or_default();
        let members: Vec<String> = tokens.iter().skip(2).cloned().collect();
        sources.insert(class_name.clone(), form[body_end..].to_string());
        let kept: Vec<String> = members.iter().filter(|m| !moved.contains(&m.trim_matches('"').to_string())).cloned().collect();
        if kept.len() == members.len() {
            out.push_str(&rest[..end]);
        } else if kept.is_empty() {
            out.push_str(rest[..start].trim_end_matches([' ', '\t']));
        } else {
            out.push_str(&rest[..start]);
            out.push_str(&format!("(class {class_name} {}\n      ", kept.join(" ")));
            out.push_str(&form[body_end..]);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    // New classes go at the end of the network.
    let network_at = out.find("(network").context("DSN has no network")?;
    let network_end = network_at + balanced_len(&out[network_at..]).context("unbalanced DSN network")?;
    let mut added = String::new();
    let mut report = Vec::new();
    for (i, (net, from, was, width, rule)) in moves.iter().enumerate() {
        let class = format!("konnect_width_{}", i + 1);
        let body = sources.get(from).cloned().unwrap_or_else(|| ")".to_string());
        let body = match body.find("(width ") {
            Some(at) => {
                let close = at + body[at..].find(')').unwrap_or(0);
                format!("{}(width {width}{}", &body[..at], &body[close..])
            }
            None => body,
        };
        added.push_str(&format!("    (class {class} {}\n      {}\n", quoted(net), body.trim_end()));
        report.push(WidenedClass { net: net.clone(), class, from_class: from.clone(), width_um: *width, was_um: *was, rule: rule.clone() });
    }
    let insert_at = out[..network_end - 1].trim_end().len();
    out.insert_str(insert_at, &format!("\n{}", added.trim_end_matches('\n')));
    Ok((out, report))
}

/// Remove nets from a DSN: their `(net …)` in the network, their names in
/// every `(class …)` (a class left with no nets is removed), and every
/// `(wire …)` / `(via …)` of theirs in the wiring.
fn drop_nets(dsn: &str, nets: &[String]) -> Result<String> {
    if nets.is_empty() {
        return Ok(dsn.to_string());
    }
    let mut removed_wiring = Vec::new();
    let quoted = |name: &str| {
        if name.chars().any(|c| c.is_whitespace() || "()\"".contains(c)) {
            format!("\"{name}\"")
        } else {
            name.to_string()
        }
    };
    let names: BTreeSet<String> = nets.iter().flat_map(|n| [n.clone(), format!("\"{n}\"")]).collect();
    let mut out = String::with_capacity(dsn.len());
    let mut rest = dsn;
    loop {
        // The next form that may mention a dropped net.
        let next = ["(net ", "(class ", "(wire", "(via "]
            .iter()
            .filter_map(|tag| rest.find(tag).map(|at| (at, *tag)))
            .min_by_key(|(at, _)| *at);
        let Some((start, tag)) = next else {
            out.push_str(rest);
            break;
        };
        let end = start + balanced_len(&rest[start..]).context("unbalanced DSN form")?;
        let form = &rest[start..end];
        let keep_prefix = |out: &mut String| out.push_str(rest[..start].trim_end_matches([' ', '\t']));
        match tag {
            "(net " => {
                let first = dsn_tokens(&form[5..]);
                let name = first.first().map(String::as_str).unwrap_or("");
                // `(net NAME (pins …))` in the network; `(net NAME)` inside a
                // wire or via is handled with its parent below.
                if names.contains(name) && form.contains("(pins") {
                    keep_prefix(&mut out);
                    rest = rest[end..].strip_prefix('\n').unwrap_or(&rest[end..]);
                    continue;
                }
            }
            "(class " => {
                let body_end = form.find("(circuit").or_else(|| form.find("(rule")).unwrap_or(form.len() - 1);
                let head = &form[..body_end];
                let all = dsn_tokens(&head[1..]);
                let class_tag = "(class";
                let class_name = all.get(1).cloned().unwrap_or_default();
                let members = all.iter().skip(2).cloned().collect::<Vec<_>>();
                let kept = members.iter().filter(|token| !names.contains(*token)).cloned().collect::<Vec<_>>();
                if kept.len() != members.len() {
                    if kept.is_empty() {
                        keep_prefix(&mut out);
                        rest = rest[end..].strip_prefix('\n').unwrap_or(&rest[end..]);
                        continue;
                    }
                    out.push_str(&rest[..start]);
                    out.push_str(&format!("{class_tag} {class_name} {}\n      ", kept.join(" ")));
                    out.push_str(&form[body_end..]);
                    rest = &rest[end..];
                    continue;
                }
            }
            _ => {
                // A wire or via of a dropped net.
                if nets.iter().any(|n| form.contains(&format!("(net {})", quoted(n)))) {
                    removed_wiring.push(form.to_string());
                    keep_prefix(&mut out);
                    rest = rest[end..].strip_prefix('\n').unwrap_or(&rest[end..]);
                    continue;
                }
            }
        }
        // Keep this form; continue scanning inside it.
        let step = start + tag.len();
        out.push_str(&rest[..step]);
        rest = &rest[step..];
    }
    keep_copper_as_obstacles(&out, &removed_wiring)
}

/// The board's copper-to-edge clearance: the largest `edge_clearance` minimum
/// in the project's `.kicad_dru` (the fab rules write one) or the
/// `min_copper_edge_clearance` design setting in the `.kicad_pro`. The rules
/// file is read by the shared `.kicad_dru` reader: units kept, `#` comment
/// lines skipped (review D4, D6).
fn board_edge_clearance_mm(board_path: &Path) -> f64 {
    let mut best: f64 = 0.0;
    if let Ok(dru) = std::fs::read_to_string(board_path.with_extension("kicad_dru")) {
        if let Some(v) = crate::tools::kicad_dru::edge_clearance_mm(&dru) {
            best = best.max(v);
        }
    }
    if let Ok(pro) = std::fs::read_to_string(board_path.with_extension("kicad_pro")) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&pro) {
            if let Some(v) = value["board"]["design_settings"]["rules"]["min_copper_edge_clearance"].as_f64() {
                best = best.max(v);
            }
        }
    }
    best
}

/// KiCad's Specctra export carries the board outline but not the
/// copper-to-edge clearance, so Freerouting keeps only its net-class
/// clearance from the edge (0.24 mm against JLCPCB's 0.3 mm on the demo
/// board, which the import's DRC gate then refused). The outline goes back in
/// as a keep-out band on every signal layer, `2 × clearance` wide.
fn edge_clearance_keepouts(dsn: &str, clearance_mm: f64) -> Result<String> {
    if clearance_mm <= 0.0 {
        return Ok(dsn.to_string());
    }
    let root = parse_dsn_sexp(dsn)?;
    let structure = root.find("structure").context("DSN has no structure")?;
    let unit_per_mm = match root.find("resolution").and_then(|r| r.get(1)).and_then(SexpNode::as_str) {
        Some("mil") => 1000.0 / 25.4,
        Some("mm") => 1.0,
        _ => 1000.0, // KiCad writes um
    };
    let mut keepouts = String::new();
    let signal_layers: Vec<String> = structure
        .find_all("layer")
        .iter()
        .filter(|layer| layer.find("type").and_then(|t| t.get(1)).and_then(SexpNode::as_str) == Some("signal"))
        .filter_map(|layer| layer.get(1).and_then(SexpNode::as_str).map(str::to_string))
        .collect();
    let width = 2.0 * clearance_mm * unit_per_mm;
    for boundary in structure.find_all("boundary") {
        for shape in boundary.children().unwrap_or_default() {
            let points: Vec<&str> = match shape.head() {
                Some("path") | Some("polygon") => shape.children().unwrap_or_default().iter().skip(3).filter_map(SexpNode::as_str).collect(),
                Some("rect") => continue,
                _ => continue,
            };
            if points.len() < 4 {
                continue;
            }
            // One keep-out per edge: Freerouting reads a closed keep-out path
            // as the area it encloses — the whole board (found on the demo
            // board: nothing routed).
            let xy: Vec<(&str, &str)> = points.chunks(2).filter(|c| c.len() == 2).map(|c| (c[0], c[1])).collect();
            for layer in &signal_layers {
                for pair in xy.windows(2) {
                    let ((x1, y1), (x2, y2)) = (pair[0], pair[1]);
                    if (x1, y1) != (x2, y2) {
                        keepouts.push_str(&format!("    (keepout \"\" (path {layer} {width} {x1} {y1} {x2} {y2}))\n"));
                    }
                }
            }
        }
    }
    if keepouts.is_empty() {
        return Ok(dsn.to_string());
    }
    let start = dsn.find("(structure").context("DSN has no structure")?;
    let close = start + balanced_len(&dsn[start..]).context("unbalanced DSN structure")? - 1;
    let insert_at = dsn[..close].trim_end_matches([' ', '\t']).len();
    Ok(format!("{}{}{}", &dsn[..insert_at], keepouts, &dsn[insert_at..]))
}

/// The copper of a net left to its plane (its fan-out stubs and vias) is
/// still on the board. Without it the router routes straight through it, so
/// it goes back into the structure as keep-outs of the copper's own size:
/// Freerouting already keeps its clearance from a keep-out. Widening them by
/// the clearance as well walled in USB-C pins on the PoC board (1 connection
/// left unrouted); at copper size it routes completely and KiCad's DRC is
/// clean.
fn keep_copper_as_obstacles(dsn: &str, wiring: &[String]) -> Result<String> {
    if wiring.is_empty() {
        return Ok(dsn.to_string());
    }
    let root = parse_dsn_sexp(dsn)?;
    let structure = root.find("structure").context("DSN has no structure")?;
    let layers = structure
        .find_all("layer")
        .iter()
        .filter_map(|layer| layer.get(1).and_then(SexpNode::as_str))
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut keepouts = String::new();
    for form in wiring {
        let node = parse_dsn_sexp(form)?;
        match node.head() {
            Some("wire") => {
                let Some(path) = node.find("path") else { continue };
                let atoms = path
                    .children()
                    .unwrap_or_default()
                    .iter()
                    .skip(1)
                    .filter_map(SexpNode::as_str)
                    .collect::<Vec<_>>();
                if atoms.len() < 4 {
                    continue;
                }
                let width: f64 = atoms[1].parse().context("DSN wire width")?;
                keepouts.push_str(&format!(
                    "    (keepout \"\" (path {} {} {}))\n",
                    atoms[0],
                    width,
                    atoms[2..].join(" ")
                ));
            }
            Some("via") => {
                let padstack = dsn_atom(&node, 1, "via padstack")?;
                let (size, _) = via_geometry(padstack)?;
                let (x, y) = (dsn_atom(&node, 2, "via x")?, dsn_atom(&node, 3, "via y")?);
                for layer in &layers {
                    keepouts.push_str(&format!(
                        "    (keepout \"\" (circle {layer} {} {x} {y}))\n",
                        size
                    ));
                }
            }
            _ => {}
        }
    }
    let start = dsn.find("(structure").context("DSN has no structure")?;
    let close = start + balanced_len(&dsn[start..]).context("unbalanced DSN structure")? - 1;
    let insert_at = dsn[..close].trim_end_matches([' ', '\t']).len();
    Ok(format!("{}{}{}", &dsn[..insert_at], keepouts, &dsn[insert_at..]))
}

/// Whitespace-separated atoms up to the first `(` or `)` outside quotes;
/// a quoted atom keeps its quotes (`"GND A"`), as DSN names are written.
fn dsn_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in text.chars() {
        match ch {
            '"' => {
                current.push(ch);
                quoted = !quoted;
            }
            c if !quoted && (c == '(' || c == ')') => break,
            c if !quoted && c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Mark these layers `power` in the DSN, so Freerouting does not route on
/// them whatever KiCad typed them. An inner layer carrying a copper zone is a
/// plane on this board even when its type is `signal` (the default for a
/// layer `add_layer` creates).
fn retype_as_power(dsn: &str, layers: &BTreeSet<String>) -> Result<String> {
    let mut out = dsn.to_string();
    for layer in layers {
        let Some(start) = out.find(&format!("(layer {layer}")) else { continue };
        let end = start + balanced_len(&out[start..]).context("unbalanced DSN layer")?;
        let form = out[start..end].replace("(type signal)", "(type power)").replace("(type mixed)", "(type power)");
        out.replace_range(start..end, &form);
    }
    Ok(out)
}

/// Length of the parenthesised form at the start of `text`, honouring quotes.
fn balanced_len(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quoted = false;
    for (index, ch) in text.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// `Via[0-3]_600:300_um` → (600, 300): KiCad's via padstack name carries the
/// diameter and drill in micrometres; the DSN shapes carry only the diameter.
fn via_geometry(name: &str) -> Result<(i64, i64)> {
    let parse = || -> Option<(i64, i64)> {
        let sizes = name.rsplit_once(']')?.1.strip_prefix('_')?.strip_suffix("_um")?;
        let (size, drill) = sizes.split_once(':')?;
        Some((size.parse().ok()?, drill.parse().ok()?))
    };
    match parse() {
        Some((size, drill)) if size > 0 && drill > 0 && drill < size => Ok((size, drill)),
        _ => bail!("cannot read via size and drill from KiCad padstack name '{name}'"),
    }
}

fn whole_um(place: &SexpNode, index: usize, reference: &str) -> Result<i64> {
    let value: f64 = dsn_atom(place, index, "place coordinate")?
        .parse()
        .with_context(|| format!("component '{reference}' coordinate is not a number"))?;
    if !value.is_finite() || value.fract() != 0.0 {
        bail!(
            "component '{reference}' is not on the 1 µm grid ({value}); the SES placement \
             check cannot match it"
        );
    }
    Ok(value as i64)
}

fn footprint_kiids(board: &SexpNode) -> Result<BTreeMap<String, String>> {
    let mut kiids = BTreeMap::new();
    for footprint in board.find_all("footprint") {
        let Some(reference) = footprint
            .find_all("property")
            .into_iter()
            .find(|property| property.get(1).and_then(SexpNode::as_str) == Some("Reference"))
            .and_then(|property| property.get(2))
            .and_then(SexpNode::as_str)
        else {
            continue;
        };
        let kiid = footprint
            .find_str("uuid")
            .or_else(|| footprint.find_str("tstamp"))
            .with_context(|| format!("footprint '{reference}' has no uuid"))?;
        kiids.insert(reference.to_string(), kiid.to_string());
    }
    Ok(kiids)
}

/// Existing routing must be locked, as on the strict path: the SES is applied
/// on top of the board, and an unlocked track the router moved would be added
/// a second time. The counts bind the manifest to the board.
fn locked_routing(board: &SexpNode) -> Result<(usize, usize)> {
    // Review D13: the same reading as the strict path.
    let locked = |node: &&SexpNode| crate::tools::routability::is_locked(node);
    if !board.find_all("arc").is_empty() {
        bail!("board has a routed arc; existing routing must be straight, locked tracks");
    }
    let tracks = board.find_all("segment");
    let vias = board.find_all("via");
    let unlocked_tracks = tracks.iter().filter(|track| !locked(track)).count();
    let unlocked_vias = vias.iter().filter(|via| !locked(via)).count();
    if unlocked_tracks + unlocked_vias > 0 {
        bail!(
            "board has {unlocked_tracks} unlocked track(s) and {unlocked_vias} unlocked via(s); \
             lock existing routing (or delete it) before exporting for the autorouter"
        );
    }
    Ok((tracks.len(), vias.len()))
}

/// Every existing track and via, locked or not, for a grouped export, which
/// writes all of them as fixed. Arcs are still refused: KiCad's exporter
/// writes an arc as the straight chord between its ends
/// (`kicad-10-0-8-specctra-export`, the wiring loop), so as an obstacle it
/// would be in the wrong place.
fn existing_routing(board: &SexpNode) -> Result<(usize, usize)> {
    if !board.find_all("arc").is_empty() {
        bail!("board has a routed arc; existing routing must be straight tracks");
    }
    Ok((board.find_all("segment").len(), board.find_all("via").len()))
}

/// The nets of a DSN's `(network …)` with their pin counts, and each class's
/// members, by their unquoted names.
/// Net name → pin count, and class name → member nets.
type DsnNetwork = (BTreeMap<String, usize>, BTreeMap<String, BTreeSet<String>>);

fn dsn_network(dsn: &str) -> Result<DsnNetwork> {
    let root = parse_dsn_sexp(dsn)?;
    let network = root.find("network").context("DSN has no network")?;
    let mut nets = BTreeMap::new();
    for net in network.find_all("net") {
        let pins = net
            .find("pins")
            .and_then(SexpNode::children)
            .map_or(0, |pins| pins.len().saturating_sub(1));
        nets.insert(dsn_atom(net, 1, "net name")?.to_string(), pins);
    }
    let mut classes = BTreeMap::new();
    for class in network.find_all("class") {
        let name = dsn_atom(class, 1, "class name")?.to_string();
        let members = class
            .children()
            .unwrap_or_default()
            .iter()
            .skip(2)
            .filter_map(SexpNode::as_str)
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        classes.insert(name, members);
    }
    Ok((nets, classes))
}

/// Whether a KiCad net class name selects a DSN class. KiCad writes one DSN
/// class per combination of classes a net has (`Power,Default`) and the
/// default class as `kicad_default`.
fn class_selects(requested: &str, dsn_class: &str) -> bool {
    if requested == "Default" {
        // Every class falls back to Default (`Power,Default`); asking for
        // Default means the nets that have no other class.
        return dsn_class == "kicad_default" || dsn_class == "Default";
    }
    dsn_class == requested || dsn_class.split(',').any(|part| part == requested)
}

/// Restrict the routing job to a group of nets.
///
/// Every other net leaves the `(network …)`, with its existing copper turned
/// into keep-outs of the copper's own size (the same lowering as a net left to
/// its plane, [`drop_nets`]). Freerouting reads a pin whose net is not in the
/// network as a pin with no net, which every net keeps clear of
/// (`freerouting-2-3-0-network-java`, `insert_component`), and routes only the
/// nets in the network. Freerouting 2.3.0 has a per-class "ignored by the
/// autorouter" flag, but nothing in a DSN sets it and its `ignore_net_classes`
/// setting is `transient`, so the API cannot pass it
/// (`freerouting-2-3-0-routersettings-java`); leaving the nets out of the DSN
/// works with any router.
///
/// The group's own existing tracks and vias are written `(type fix)`, locked or
/// not. Freerouting reads `fix` as `SYSTEM_FIXED` (`protect` would be
/// `USER_FIXED`; `freerouting-2-3-0-wiring-java`, `calc_fixed`), connects new
/// routes to such copper, never moves it, and leaves it out of the session it
/// writes (`freerouting-2-3-0-seswriter-java`, `writeNet` skips
/// `SYSTEM_FIXED`). So the session holds only new copper, and importing it
/// cannot duplicate a track. KiCad itself writes `fix` only for locked items
/// and `route` for the rest (`kicad-10-0-8-specctra-export`).
fn restrict_to_group(
    board: &SexpNode,
    dsn: &str,
    before_planes: &str,
    group: &RoutingGroup,
    left_to_planes: &[String],
) -> Result<(String, GroupReport)> {
    let (job_nets, _) = dsn_network(dsn)?;
    // Class membership as KiCad wrote it, before nets left to their planes
    // were taken out: a class whose every net went to a plane is still the
    // user's class, and its nets are reported, not refused as unknown.
    let (_, classes) = dsn_network(before_planes)?;
    let mut requested = group.nets.clone();
    for wanted in &group.classes {
        let matching: Vec<&String> = classes.keys().filter(|name| class_selects(wanted, name)).collect();
        if matching.is_empty() {
            bail!(
                "net class '{wanted}' has no net in the routing job (classes in the job: {})",
                classes.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        for name in matching {
            requested.extend(classes[name].iter().map(|member| member.trim_matches('"').to_string()));
        }
    }
    let board_nets = konnect_sexp::board::PcbConnectivityIndex::build(board)
        .nets()
        .into_iter()
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
    let unknown: Vec<&String> = group
        .nets
        .iter()
        .filter(|net| !board_nets.contains(*net) && !job_nets.contains_key(*net))
        .collect();
    if !unknown.is_empty() {
        bail!(
            "net(s) {} are not on the board",
            unknown.iter().map(|net| format!("'{net}'")).collect::<Vec<_>>().join(", ")
        );
    }
    let mut not_in_job = Vec::new();
    let mut routed = Vec::new();
    for net in &requested {
        let reason = match job_nets.get(net) {
            Some(&pins) if pins >= 2 => {
                routed.push(net.clone());
                continue;
            }
            Some(_) => "it has a single pad, so there is nothing to connect",
            None if left_to_planes.contains(net) => {
                "it is left to its plane (plane_status), or its pour already joins its pads: the refilled pour connects every pad with a way down; fan out the others first (check_routability lists them, fanout_to_plane drops their vias)"
            }
            None => "it has no pad to connect (a zone- or track-only net)",
        };
        not_in_job.push(NetNotRouted { net: net.clone(), reason: reason.to_string() });
    }
    if routed.is_empty() {
        bail!(
            "no net of the group needs routing: {}",
            not_in_job.iter().map(|n| format!("'{}' ({})", n.net, n.reason)).collect::<Vec<_>>().join("; ")
        );
    }
    let others: Vec<String> = job_nets.keys().filter(|net| !routed.contains(*net)).cloned().collect();
    let dsn = drop_nets(dsn, &others)?;
    let (dsn, fixed) = fix_wiring(&dsn)?;
    Ok((
        dsn,
        GroupReport { nets: routed, not_in_job, nets_held_fixed: others.len(), fixed_group_wiring: fixed },
    ))
}

/// Write every `(wire …)` and `(via …)` of the `(wiring …)` section as
/// `(type fix)`, replacing whatever type KiCad gave it. Returns the DSN and
/// how many forms it fixed.
fn fix_wiring(dsn: &str) -> Result<(String, usize)> {
    let Some(start) = dsn.find("(wiring") else {
        return Ok((dsn.to_string(), 0));
    };
    let end = start + balanced_len(&dsn[start..]).context("unbalanced DSN wiring")?;
    let section = &dsn[start..end];
    let mut out = String::with_capacity(section.len() + 64);
    let mut rest = &section["(wiring".len()..];
    out.push_str("(wiring");
    let mut fixed = 0;
    loop {
        let next = ["(wire", "(via "]
            .iter()
            .filter_map(|tag| rest.find(tag))
            .min();
        let Some(at) = next else {
            out.push_str(rest);
            break;
        };
        let form_end = at + balanced_len(&rest[at..]).context("unbalanced DSN wiring form")?;
        out.push_str(&rest[..at]);
        let form = &rest[at..form_end];
        let typed = match form.find("(type ") {
            Some(type_at) => {
                let type_end = type_at + balanced_len(&form[type_at..]).context("unbalanced DSN type")?;
                format!("{}(type fix){}", &form[..type_at], &form[type_end..])
            }
            None => format!("{}(type fix))", &form[..form.len() - 1]),
        };
        out.push_str(&typed);
        fixed += 1;
        rest = &rest[form_end..];
    }
    Ok((format!("{}{}{}", &dsn[..start], out, &dsn[end..]), fixed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pass 33 (board run N2): the same board listed in another order gives
    /// the same DSN text; the content is unchanged.
    #[test]
    fn the_dsn_is_canonical_whatever_order_kicad_listed_it_in() {
        let a = "(pcb x\n  (parser (string_quote \"))\n  (structure (layer F.Cu (type signal)) (layer B.Cu (type signal)))\n  (placement\n    (component B:Img\n      (place R2 1 1 front 0)\n      (place R10 2 2 front 0)\n    )\n    (component A:Img\n      (place U1 3 3 front 0 (PN \"X\"))\n    )\n  )\n  (library\n    (padstack Via[0-1]_600:300_um (shape (circle F.Cu 600)))\n    (image B:Img (pin Rect 1 0 0))\n    (image A:Img (pin Rect 1 0 0))\n  )\n  (network\n    (net \"/Z\"\n      (pins R2-1 R10-1 U1-1)\n    )\n    (net +5V\n      (pins U1-2 R2-2)\n    )\n    (class kicad_default \"/Z\" +5V\n      (circuit (use_via Via[0-1]_600:300_um))\n      (rule (width 200))\n    )\n  )\n  (wiring\n    (wire (path F.Cu 200 1 1 2 2)(net \"/Z\")(type fix))\n    (wire (path B.Cu 200 0 0 1 1)(net +5V)(type fix))\n  )\n)\n";
        let b = "(pcb x\n  (parser (string_quote \"))\n  (structure (layer F.Cu (type signal)) (layer B.Cu (type signal)))\n  (placement\n    (component A:Img\n      (place U1 3 3 front 0 (PN \"X\"))\n    )\n    (component B:Img\n      (place R10 2 2 front 0)\n      (place R2 1 1 front 0)\n    )\n  )\n  (library\n    (image A:Img (pin Rect 1 0 0))\n    (image B:Img (pin Rect 1 0 0))\n    (padstack Via[0-1]_600:300_um (shape (circle F.Cu 600)))\n  )\n  (network\n    (net +5V\n      (pins R2-2 U1-2)\n    )\n    (net \"/Z\"\n      (pins U1-1 R10-1 R2-1)\n    )\n    (class kicad_default +5V \"/Z\"\n      (circuit (use_via Via[0-1]_600:300_um))\n      (rule (width 200))\n    )\n  )\n  (wiring\n    (wire (path B.Cu 200 0 0 1 1)(net +5V)(type fix))\n    (wire (path F.Cu 200 1 1 2 2)(net \"/Z\")(type fix))\n  )\n)\n";
        assert_ne!(a, b);
        let (ca, cb) = (canonical_dsn(a), canonical_dsn(b));
        assert_eq!(ca, cb);
        // Natural order (R2 before R10), nets before classes, the layer
        // order kept, and nothing lost.
        assert!(ca.find("place R2").unwrap() < ca.find("place R10").unwrap(), "{ca}");
        assert!(ca.find("(net +5V").unwrap() < ca.find("(net \"/Z\"").unwrap() && ca.find("(net \"/Z\"").unwrap() < ca.find("(class").unwrap(), "{ca}");
        assert!(ca.find("layer F.Cu").unwrap() < ca.find("layer B.Cu").unwrap());
        let words = |t: &str| { let mut w: Vec<String> = t.split(|c: char| c.is_whitespace() || c == '(' || c == ')').filter(|s| !s.is_empty()).map(str::to_string).collect(); w.sort(); w };
        assert_eq!(words(&ca), words(a));
        assert!(crate::specctra::parse_dsn_sexp(&ca).is_ok());
        assert_eq!(canonical_dsn(&ca), ca, "idempotent");
    }

    /// Board run N2 evidence (reviews/pass33-artefacts/fr): KiCad's DSN of
    /// the module and four permutations of its net and placement order (what
    /// another net-code history gives) are one canonical text.
    #[test]
    #[ignore = "needs PASS33_FR"]
    fn permuted_module_dsns_are_one_canonical_text() {
        let dir = std::path::PathBuf::from(std::env::var("PASS33_FR").unwrap());
        let body = |t: &str| t.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_default();
        let base = canonical_dsn(&std::fs::read_to_string(dir.join("base-a/job.dsn")).unwrap());
        for k in 1..=4 {
            let raw = std::fs::read_to_string(dir.join(format!("perm{k}/job.dsn"))).unwrap();
            assert_ne!(body(&raw), body(&std::fs::read_to_string(dir.join("base-a/job.dsn")).unwrap()));
            let c = canonical_dsn(&raw);
            assert_eq!(body(&c), body(&base), "perm{k}");
            let out = dir.join(format!("canon{k}"));
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(out.join("job.dsn"), c).unwrap();
        }
    }

    /// The module's real DSN (2026-11-27 run) keeps every token and parses.
    #[test]
    fn a_real_dsn_stays_whole_when_made_canonical() {
        let dsn = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/module_20261125_job.dsn")).unwrap();
        let c = canonical_dsn(&dsn);
        let words = |t: &str| { let mut w: Vec<String> = t.split(|c: char| c.is_whitespace() || c == '(' || c == ')').filter(|s| !s.is_empty()).map(str::to_string).collect(); w.sort(); w };
        assert_eq!(words(&c), words(&dsn));
        assert!(crate::specctra::parse_dsn_sexp(&c).is_ok());
        assert_ne!(c, dsn, "KiCad's listing is not canonical");
        assert_eq!(canonical_dsn(&c), c);
    }

    /// Section `head` of a DSN (the first top-level form with that head).
    fn section<'a>(dsn: &'a str, head: &str) -> &'a str {
        let root = dsn.find('(').unwrap();
        let (spans, _) = super::child_spans(dsn, root);
        spans.iter().map(|(a, e)| &dsn[*a..*e]).find(|s| super::form_tokens(s, 1).first().map(String::as_str) == Some(head)).unwrap_or("")
    }

    /// The child forms of `form` with head `head`, each as its sorted words
    /// (what a listing order cannot change).
    fn members(form: &str, head: &str) -> Vec<Vec<String>> {
        let words = |t: &str| { let mut w: Vec<String> = t.split(|c: char| c.is_whitespace() || c == '(' || c == ')').filter(|s| !s.is_empty()).map(str::to_string).collect(); w.sort(); w };
        let (spans, _) = super::child_spans(form, 0);
        let mut v: Vec<Vec<String>> = spans.iter().map(|(a, e)| &form[*a..*e]).filter(|c| super::form_tokens(c, 1).first().map(String::as_str) == Some(head)).map(words).collect();
        v.sort();
        v
    }

    fn module_dsn() -> String {
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/module_20261125_job.dsn")).unwrap()
    }

    /// Pass 35 requirement 1: seed 0 is the canonical text byte for byte
    /// (what an export without a seed writes), for a canonical input and for
    /// KiCad's own listing.
    #[test]
    fn seed_zero_is_the_canonical_job_text() {
        let dsn = module_dsn();
        let canonical = canonical_dsn(&dsn);
        assert_eq!(seeded_dsn(&dsn, 0), canonical);
        assert_eq!(seeded_dsn(&canonical, 0), canonical);
    }

    /// Pass 35: a seed permutes only the listing: every word is kept, the
    /// text parses, the structure (layers, rules, outline) and the network
    /// are byte-identical, each component keeps its places, each image its
    /// pins; the same seed gives the same text, and seeds 1..=8 give eight
    /// different texts.
    #[test]
    fn a_seed_permutes_the_listing_and_nothing_else() {
        let dsn = canonical_dsn(&module_dsn());
        let words = |t: &str| { let mut w: Vec<String> = t.split(|c: char| c.is_whitespace() || c == '(' || c == ')').filter(|s| !s.is_empty()).map(str::to_string).collect(); w.sort(); w };
        let mut seen = std::collections::BTreeSet::new();
        for seed in 1..=8u64 {
            let s = seeded_dsn(&dsn, seed);
            assert_ne!(s, dsn, "seed {seed}");
            assert_eq!(s, seeded_dsn(&dsn, seed), "deterministic");
            assert_eq!(words(&s), words(&dsn), "seed {seed}: same words");
            assert!(crate::specctra::parse_dsn_sexp(&s).is_ok());
            assert_eq!(section(&s, "structure"), section(&dsn, "structure"), "seed {seed}: structure untouched");
            assert_eq!(section(&s, "parser"), section(&dsn, "parser"));
            assert_eq!(section(&s, "network"), section(&dsn, "network"), "seed {seed}: the network is not permuted (no measured effect)");
            for (sec, head) in [("placement", "component"), ("library", "image"), ("library", "padstack"), ("wiring", "wire"), ("wiring", "via")] {
                assert_eq!(members(section(&s, sec), head), members(section(&dsn, sec), head), "seed {seed}: {sec}/{head} members");
            }
            // Padstacks and images keep their places (only image pins move).
            let lib = |t: &str| -> Vec<String> { let s = section(t, "library"); super::child_spans(s, 0).0.iter().map(|(a, e)| super::form_tokens(&s[*a..*e], 2).join(" ")).collect() };
            assert_eq!(lib(&s), lib(&dsn), "seed {seed}");
            assert!(seen.insert(s), "seed {seed} repeats another seed's text");
        }
    }

    /// Pass 35: every section the measurement found to matter moves under
    /// some seed (placement components, places within a component, image
    /// pins, fixed wiring), so a mutation that drops one is seen.
    #[test]
    fn each_permuted_section_moves_under_some_seed() {
        let dsn = canonical_dsn(&module_dsn());
        let order = |t: &str, sec: &str, head: &str| -> Vec<String> {
            let s = section(t, sec);
            let (spans, _) = super::child_spans(s, 0);
            spans.iter().map(|(a, e)| &s[*a..*e]).filter(|c| super::form_tokens(c, 1).first().map(String::as_str) == Some(head)).map(|c| super::form_tokens(c, 2).get(1).cloned().unwrap_or_default()).collect()
        };
        let inner = |t: &str, sec: &str, head: &str| -> Vec<String> {
            let s = section(t, sec);
            let (spans, _) = super::child_spans(s, 0);
            let mut v: Vec<(String, String)> = spans.iter().map(|(a, e)| &s[*a..*e]).filter(|c| super::form_tokens(c, 1).first().map(String::as_str) == Some(head)).map(|c| (super::form_tokens(c, 2).get(1).cloned().unwrap_or_default(), c.split_whitespace().collect::<Vec<_>>().join(" "))).collect();
            v.sort();
            v.into_iter().map(|(_, c)| c).collect()
        };
        let mut moved = std::collections::BTreeMap::new();
        for seed in 1..=4u64 {
            let s = seeded_dsn(&dsn, seed);
            for (name, a, b) in [
                ("components", order(&s, "placement", "component"), order(&dsn, "placement", "component")),
                ("places", inner(&s, "placement", "component"), inner(&dsn, "placement", "component")),
                ("image pins", inner(&s, "library", "image"), inner(&dsn, "library", "image")),
                ("wiring", section(&s, "wiring").split_whitespace().map(str::to_string).collect(), section(&dsn, "wiring").split_whitespace().map(str::to_string).collect()),
            ] {
                *moved.entry(name).or_insert(false) |= a != b;
            }
        }
        for (name, m) in moved {
            assert!(m, "{name} never moved under seeds 1..=4");
        }
    }

    /// The seeded stream is fixed (SplitMix64), not a library's: a pinned
    /// listing for seed 1 on the small two-part job.
    #[test]
    fn the_seed_stream_is_pinned() {
        let mut rng = super::SplitMix64(1);
        // SplitMix64's published first outputs for state 1.
        assert_eq!(rng.next(), 0x910a_2dec_8902_5cc1);
        assert_eq!(rng.next(), 0xbeeb_8da1_658e_ec67);
        let mut v: Vec<u32> = (0..10).collect();
        super::SplitMix64(7).shuffle(&mut v);
        let mut sorted = v.clone();
        sorted.sort();
        assert_eq!(sorted, (0..10).collect::<Vec<_>>());
        assert_ne!(v, (0..10).collect::<Vec<_>>());
    }

    /// Pass 35 review L3 (MUT_SEED_XOR): the seeded job text itself is
    /// pinned, not only SplitMix64: the measured tables (eth seed 2
    /// completes, module seed 4 leaves /SWCLK open, ...) hold for this exact
    /// stream (`seed ^ "konnect5"`, sections in file order). A change here
    /// voids them; re-measure before updating these hashes.
    #[test]
    fn the_seeded_job_text_is_pinned() {
        use sha2::{Digest, Sha256};
        let dsn = canonical_dsn(&module_dsn());
        let sha = |t: &str| Sha256::digest(t.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
        let got: Vec<(u64, String)> = [1u64, 2, 4].iter().map(|&s| (s, sha(&seeded_dsn(&dsn, s)))).collect();
        assert_eq!(got, vec![(1, "dc34a68c35d129d7dc18eb1423fc983d0fddb812a63a09eafb3d0b6f8a95e4e5".to_string()), (2, "c959e08408ca7a8bf814409ff6d5c73a16a979a132fab059c5bbe16a9e6aa7e9".to_string()), (4, "c21ac335e1d8460e019c9261dcb2e0232fa9a3777af4f8a12f716ae0cc7f1ee3".to_string())]);
    }

    #[test]
    fn via_names_carry_size_and_drill() {
        assert_eq!(via_geometry("Via[0-3]_600:300_um").unwrap(), (600, 300));
        assert_eq!(via_geometry("Via[0-1]_800:400_um").unwrap(), (800, 400));
        assert!(via_geometry("Via[0-1]_300:600_um").is_err());
        assert!(via_geometry("MyVia").is_err());
    }

    /// Re-review Low 1: a stacked twin's DSN pin is `REF-PAD@n`; the open
    /// twin, not its connected sibling, leaves the net.
    #[test]
    fn drop_pins_takes_the_right_stacked_twin() {
        let board = konnect_sexp::parse_sexp(
            "(kicad_pcb (layers (0 \"F.Cu\" signal)) (footprint \"SW\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"SW2\") \
             (pad \"2\" smd rect (at -2 0) (size 1 1) (layers \"F.Cu\") (net \"GND\")) (pad \"2\" smd rect (at 2 0) (size 1 1) (layers \"F.Cu\") (net \"GND\"))))",
        )
        .unwrap();
        let pads = crate::tools::fanout::copper_pads(&board);
        let open = crate::tools::plane_status::PlanePad {
            pad: "SW2.2".into(), pad_uuid: None, at: serde_json::json!([12.0, 10.0]), net: "GND".into(), state: "unconnected",
            connection: "none".into(), judge: "unverified".into(), detail: String::new(), exception: None, island_points: Vec::new(),
        };
        let dsn = "(pcb x\n  (network\n    (net GND\n      (pins SW2-2 SW2-2@1 C1-1)\n    )\n  )\n)\n";
        let out = super::drop_pins(dsn, &[open.clone()], &pads).unwrap();
        assert!(out.contains("(pins SW2-2 C1-1)"), "{out}");
        let first = crate::tools::plane_status::PlanePad { at: serde_json::json!([8.0, 10.0]), ..open };
        assert!(super::drop_pins(dsn, &[first], &pads).unwrap().contains("(pins SW2-2@1 C1-1)"));
    }

    #[test]
    fn dropped_nets_leave_network_classes_and_wiring() {
        let dsn = "(pcb x\n  (structure\n    (layer F.Cu (type signal))\n  )\n  (network\n    (net GND\n      (pins U1-1 C1-2)\n    )\n    (net SDA\n      (pins U1-2 R1-1)\n    )\n    (class Power GND\n      (circuit (use_via V))\n      (rule (width 300))\n    )\n    (class kicad_default SDA GND\n      (circuit (use_via V))\n    )\n  )\n  (wiring\n    (wire (path F.Cu 300  0 0  1 1)(net GND)(type protect))\n    (via \"Via[0-1]_600:300_um\" 1 1 (net GND)(type protect))\n    (wire (path F.Cu 200  0 0  2 2)(net SDA)(type protect))\n  )\n)\n";
        let out = drop_nets(dsn, &["GND".to_string()]).unwrap();
        let root = super::super::parse_dsn_sexp(&out).unwrap();
        let network = root.find("network").unwrap();
        assert_eq!(network.find_all("net").len(), 1, "{out}");
        assert_eq!(network.find_all("class").len(), 1, "a class left empty is removed: {out}");
        assert!(!out.contains("GND"), "{out}");
        assert!(out.contains("(class kicad_default SDA"), "{out}");
        assert_eq!(root.find("wiring").unwrap().find_all("wire").len(), 1, "{out}");
    }

    #[test]
    fn dropped_copper_stays_as_keepouts() {
        let dsn = "(pcb x\n  (structure\n    (layer F.Cu (type signal))\n    (layer B.Cu (type signal))\n    (rule (width 200) (clearance 200) (clearance 50 (type smd_smd)))\n  )\n  (network\n    (net GND\n      (pins U1-1)\n    )\n  )\n  (wiring\n    (wire (path F.Cu 300  0 0  800 0)(net GND)(type protect))\n    (via \"Via[0-1]_600:300_um\" 800 0 (net GND)(type protect))\n  )\n)\n";
        let out = drop_nets(dsn, &["GND".to_string()]).unwrap();
        let root = super::super::parse_dsn_sexp(&out).unwrap();
        let keepouts = root.find("structure").unwrap().find_all("keepout");
        // One path plus one circle per layer, at the copper's own size.
        assert_eq!(keepouts.len(), 3, "{out}");
        assert!(out.contains("(path F.Cu 300 0 0 800 0)"), "{out}");
        assert!(out.contains("(circle B.Cu 600 800 0)"), "{out}");
        assert!(!out.contains("(net GND"), "{out}");
    }

    #[test]
    fn names_with_spaces_or_brackets_are_dropped_whole() {
        let dsn = "(pcb x\n  (structure\n    (layer F.Cu (type signal))\n  )\n  (network\n    (net \"GND A\"\n      (pins U1-1)\n    )\n    (net \"GND(A)\"\n      (pins U1-2)\n    )\n    (net SDA\n      (pins U1-3)\n    )\n    (class Power \"GND A\" \"GND(A)\" SDA\n      (circuit (use_via V))\n    )\n  )\n  (wiring\n  )\n)\n";
        let out = drop_nets(dsn, &["GND A".to_string(), "GND(A)".to_string()]).unwrap();
        let root = super::super::parse_dsn_sexp(&out).unwrap();
        let network = root.find("network").unwrap();
        assert_eq!(network.find_all("net").len(), 1, "{out}");
        assert!(!out.contains("GND"), "{out}");
        assert!(out.contains("(class Power SDA"), "{out}");
    }

    #[test]
    fn inner_layers_with_planes_become_power_layers() {
        let dsn = "(pcb x\n  (structure\n    (layer F.Cu\n      (type signal)\n    )\n    (layer In1.Cu\n      (type signal)\n    )\n  )\n)\n";
        let out = retype_as_power(dsn, &["In1.Cu".to_string()].into_iter().collect()).unwrap();
        assert!(out.contains("(layer In1.Cu\n      (type power)"), "{out}");
        assert!(out.contains("(layer F.Cu\n      (type signal)"), "{out}");
    }

    #[test]
    fn planes_are_removed_and_reported() {
        let dsn = "(pcb x\n  (structure\n    (layer F.Cu)\n    (plane GND (polygon In1.Cu 0  1 2  3 4))\n    (plane \"+3V3\" (polygon In2.Cu 0  1 2  3 4))\n    (via V)\n  )\n)\n";
        let (out, removed) = strip_planes(dsn).unwrap();
        assert_eq!(out, "(pcb x\n  (structure\n    (layer F.Cu)\n    (via V)\n  )\n)\n");
        assert_eq!(
            removed,
            vec![
                RemovedPlane { net: "GND".into(), layer: "In1.Cu".into() },
                RemovedPlane { net: "+3V3".into(), layer: "In2.Cu".into() },
            ]
        );
    }
}

#[cfg(test)]
mod round_trip_tests {
    //! The real KiCad 10.0.8 + Freerouting 2.1.0 round trip in
    //! `tests/fixtures/specctra_native_4layer.README.md`.
    use super::{balanced_len, parse_dsn_sexp};
    use crate::tools::plane_status::fill_joins_every_drop;
    use konnect_sexp::SexpNode;
    use std::path::PathBuf;

    const BOARD: &str = include_str!("../../tests/fixtures/specctra_native_4layer.kicad_pcb");
    const DSN: &str = include_str!("../../tests/fixtures/specctra_native_4layer.dsn");
    const SES: &str = include_str!("../../tests/fixtures/specctra_native_4layer.ses");
    /// The fixture session's tracks and vias once GND and +3V3 (244 / 12 with
    /// them) are taken out.
    const TRACKS_WITHOUT_PLANE_NETS: usize = 95;
    const VIAS_WITHOUT_PLANE_NETS: usize = 7;

    /// The fixture session (Freerouting 2.1.0, from a job that still routed
    /// GND and +3V3 as traces) without those nets: since Pass 26 a plane net
    /// on a solid plane is never in the job, so a session for today's job
    /// holds no route for it.
    pub(super) fn job_ses() -> String {
        super::group_tests::session_without(&["GND", "+3V3"])
    }

    fn board() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        // The SES names its base design after the exported file.
        let path = dir.path().join("mcu_board_unrouted.kicad_pcb");
        std::fs::write(&path, BOARD).unwrap();
        (dir, path)
    }

    /// Review L6 (MUT-F): the export's lowering applies the canonical
    /// order: KiCad's DSN and the same DSN with its nets and components
    /// listed in reverse lower to one text, which is canonical.
    #[test]
    fn the_lowered_dsn_is_canonical_whatever_kicads_order() {
        let (_dir, path) = board();
        let reversed = {
            let mut text = DSN.to_string();
            for section in ["(network", "(placement"] {
                let open = text.find(section).unwrap();
                let (spans, _) = super::child_spans(&text, open);
                let first = spans.first().unwrap().0;
                let last = spans.last().unwrap().1;
                let sep = &text[spans[0].1..spans[1].0];
                let items: Vec<&str> = spans.iter().rev().map(|(a, e)| &text[*a..*e]).collect();
                text = format!("{}{}{}", &text[..first], items.join(sep), &text[last..]);
            }
            text
        };
        assert_ne!(reversed, DSN);
        let a = super::lower(&path, BOARD, DSN).unwrap().bundle.dsn;
        let b = super::lower(&path, BOARD, &reversed).unwrap().bundle.dsn;
        assert_eq!(a, b, "one board, one job text");
        assert_eq!(super::canonical_dsn(&a), a, "the job text is canonical");
    }

    #[test]
    fn kicad_dsn_lowers_to_a_four_layer_manifest_without_planes() {
        let (_dir, path) = board();
        let export = super::lower(&path, BOARD, DSN).unwrap();
        assert!(!export.bundle.dsn.contains("(plane "));
        assert_eq!(export.removed_planes.len(), 3);
        assert_eq!(export.copper_layers, 4);
        assert_eq!(export.power_layers, vec!["In1.Cu", "In2.Cu"]);
        assert_eq!(export.bundle.component_count, 32);
        let manifest: serde_json::Value = serde_json::from_str(&export.bundle.manifest).unwrap();
        assert_eq!(manifest["schema_version"], 2);
        assert_eq!(manifest["supported_profile"]["copper_zones"], true);
        let via = manifest["padstacks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|padstack| padstack["name"] == "Via[0-3]_600:300_um")
            .unwrap();
        assert_eq!((via["size_x_um"].as_i64(), via["drill_um"].as_i64()), (Some(600), Some(300)));
    }

    /// A `mixed` inner layer keeps its pour out of the DSN but stays a
    /// routing layer for Freerouting.
    #[test]
    fn a_mixed_inner_layer_stays_routable() {
        let (_dir, path) = board();
        let line = BOARD
            .lines()
            .find(|line| line.contains("\"In2.Cu\""))
            .expect("fixture has In2.Cu");
        let kind = line.trim().trim_end_matches(')').rsplit(' ').next().unwrap();
        let mixed_board = BOARD.replacen(line, &line.replacen(kind, "mixed", 1), 1);
        // KiCad's exporter writes a `mixed` layer as `(type signal)`.
        let dsn = DSN.replacen("(layer In2.Cu\n      (type power)", "(layer In2.Cu\n      (type signal)", 1);
        assert_ne!(dsn, DSN);
        let export = super::lower(&path, &mixed_board, &dsn).unwrap();
        assert_eq!(export.power_layers, vec!["In1.Cu"]);
        assert!(export.bundle.dsn.contains("(layer In2.Cu\n      (type signal)"));
        assert!(!export.bundle.dsn.contains("(plane "));
    }

    /// The fixture board with every `+3V3` pad made through-hole: such pads
    /// reach the planes on their own, so the fan-out planner reports the net
    /// fully fanned without a via per pad.
    pub(super) fn board_with_fanned_3v3(board: &str) -> String {
        let mut out = String::with_capacity(board.len());
        let mut rest = board;
        while let Some(start) = rest.find("(pad ") {
            let end = start + balanced_len(&rest[start..]).unwrap();
            let form = &rest[start..end];
            out.push_str(&rest[..start]);
            if form.contains("(net \"+3V3\")") {
                out.push_str(&form.replacen(" smd ", " thru_hole ", 1));
            } else {
                out.push_str(form);
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    }

    fn with_in2_typed(board: &str, kind: &str) -> String {
        let line = board.lines().find(|line| line.contains("(6 \"In2.Cu\"")).expect("fixture has In2.Cu");
        board.replacen(line, &line.replacen("power", kind, 1), 1)
    }

    /// On a `power` plane layer a fully fanned plane net leaves the routing
    /// job (the solid plane connects every via): Pass 4 behaviour.
    #[test]
    fn a_fully_fanned_net_on_a_power_plane_leaves_the_job() {
        let (_dir, path) = board();
        let fanned = board_with_fanned_3v3(BOARD);
        assert_ne!(fanned, BOARD);
        let export = super::lower(&path, &fanned, DSN).unwrap();
        // Since Pass 26 GND leaves the job too, fanned out or not.
        assert_eq!(export.left_to_planes, vec!["+3V3", "GND"]);
        assert!(export.kept_for_mixed_planes.is_empty());
        let root = super::super::parse_dsn_sexp(&export.bundle.dsn).unwrap();
        let network = root.find("network").unwrap();
        assert!(network.find_all("net").iter().all(|net| net.get(1).and_then(SexpNode::as_str) != Some("+3V3")));
    }

    /// Tier 1 fix: when the net's pour is on a `mixed` layer Freerouting may
    /// cut it into islands, so the net stays in the job with all its pins.
    #[test]
    fn a_fully_fanned_net_on_a_mixed_layer_stays_in_the_job() {
        let (_dir, path) = board();
        let mixed_board = with_in2_typed(&board_with_fanned_3v3(BOARD), "mixed");
        let dsn = DSN.replacen("(layer In2.Cu\n      (type power)", "(layer In2.Cu\n      (type signal)", 1);
        let export = super::lower(&path, &mixed_board, &dsn).unwrap();
        assert_eq!(export.left_to_planes, vec!["GND"], "GND's plane is on the power layer In1");
        assert_eq!(export.kept_for_mixed_planes, vec!["+3V3"]);
        assert_eq!(export.power_layers, vec!["In1.Cu"]);
        let root = super::super::parse_dsn_sexp(&export.bundle.dsn).unwrap();
        let net = root
            .find("network")
            .unwrap()
            .find_all("net")
            .into_iter()
            .find(|net| net.get(1).and_then(SexpNode::as_str) == Some("+3V3"))
            .expect("+3V3 stays in the network");
        let pins = net.find("pins").and_then(SexpNode::children).unwrap().len() - 1;
        let raw = parse_dsn_sexp(&dsn).unwrap();
        let raw_pins = raw
            .find("network")
            .unwrap()
            .find_all("net")
            .into_iter()
            .find(|net| net.get(1).and_then(SexpNode::as_str) == Some("+3V3"))
            .and_then(|net| net.find("pins").and_then(SexpNode::children))
            .unwrap()
            .len()
            - 1;
        assert_eq!(pins, raw_pins);
        let manifest: serde_json::Value = serde_json::from_str(&export.bundle.manifest).unwrap();
        assert!(manifest["nets"].as_array().unwrap().iter().any(|net| net["name"] == "+3V3"));
    }

    #[test]
    fn a_net_with_a_pour_on_a_power_layer_too_still_leaves_the_job() {
        // GND on In1 (power) and In2 (mixed); +3V3 only on mixed In2; +5V on
        // B.Cu and mixed In2. Every pour covers the board.
        let fill = |net: &str, layer: &str| format!("(zone (net \"{net}\") (layers \"{layer}\") (polygon (pts (xy 0 0) (xy 40 0) (xy 40 40) (xy 0 40))) (filled_polygon (layer \"{layer}\") (pts (xy 0 0) (xy 40 0) (xy 40 40) (xy 0 40))))");
        let board = konnect_sexp::parse_sexp(&format!(
            "(kicad_pcb (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" power) (6 \"In2.Cu\" mixed) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user))
              (gr_rect (start 0 0) (end 40 40) (layer \"Edge.Cuts\")) {} {} {} {} {})",
            fill("GND", "In1.Cu"), fill("GND", "In2.Cu"), fill("+3V3", "In2.Cu"), fill("+5V", "B.Cu"), fill("+5V", "In2.Cu")
        ))
        .unwrap();
        let planes = crate::tools::plane_status::PlaneNets::read(&board, &Default::default());
        assert_eq!(planes.left_to_planes(), vec!["GND"]);
        // An outer-layer pour is never a solid plane.
        assert_eq!(planes.with(crate::tools::plane_status::Disposition::KeptForMixedPlane), vec!["+3V3", "+5V"]);
    }

    /// Pass 26 (review H1): a plane net on a solid plane leaves the job even
    /// when some of its pads have no way down yet; those pads are reported,
    /// never routed as traces.
    #[test]
    fn a_plane_net_that_is_not_fanned_out_still_leaves_the_job_and_names_its_open_pads() {
        let (_dir, path) = board();
        let export = super::lower(&path, BOARD, DSN).unwrap();
        assert!(export.left_to_planes.contains(&"+3V3".to_string()), "{:?} / {}", export.left_to_planes, export.plane_status);
        let root = super::super::parse_dsn_sexp(&export.bundle.dsn).unwrap();
        let network = root.find("network").unwrap();
        assert!(network.find_all("net").iter().all(|net| !export.left_to_planes.iter().any(|n| net.get(1).and_then(SexpNode::as_str) == Some(n.as_str()))));
        assert!(!export.plane_pads_unconnected.is_empty(), "the fixture's +3V3 pads are not fanned out");
        assert!(export.plane_pads_unconnected.iter().all(|p| export.left_to_planes.contains(&p.net) && crate::tools::plane_status::is_open(p.state)));
    }

    /// Review B4: a net leaves the job only when its solid-plane pour lies
    /// under every via and through-hole pad of the net.
    #[test]
    fn a_partial_pour_is_detected_and_a_far_power_layer_island_is_routed() {
        let synthetic = |zones: &str, extra: &str| {
            konnect_sexp::parse_sexp(&format!(
                "(kicad_pcb (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" power) (6 \"In2.Cu\" mixed) (2 \"B.Cu\" signal))
                  {zones}
                  (via (at 5 5) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"+5V\"))
                  (via (at 30 5) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"+5V\"))
                  (via (at 30 30) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"GND\"))
                  {extra})"
            ))
            .unwrap()
        };
        let mixed = vec!["In1.Cu".to_string()];
        let island = "(zone (net \"+5V\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 10 0) (xy 10 10) (xy 0 10)))
            (filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 10 0) (xy 10 10) (xy 0 10))))";
        let main = "(zone (net \"+5V\") (layers \"In2.Cu\") (polygon (pts (xy 0 0) (xy 40 0) (xy 40 40) (xy 0 40)))
            (filled_polygon (layer \"In2.Cu\") (pts (xy 0 0) (xy 40 0) (xy 40 40) (xy 0 40))))";
        // The In1 island covers one of the two vias; the pour that covers
        // both is on the mixed layer, which routes may cut.
        assert!(!fill_joins_every_drop(&synthetic(&format!("{island} {main}"), ""), "+5V", &mixed).is_ok());
        // The same big pour on the solid layer does reach both.
        let solid = main.replace("In2.Cu", "In1.Cu");
        assert!(fill_joins_every_drop(&synthetic(&solid, ""), "+5V", &mixed).is_ok());
        // A through-hole pad outside the pour counts like a via outside it.
        let pad = "(footprint \"J\" (layer \"F.Cu\") (at 45 45) (property \"Reference\" \"J1\")
            (pad \"1\" thru_hole circle (at 0 0) (size 1.6 1.6) (drill 0.8) (layers \"*.Cu\") (net \"+5V\")))";
        assert!(!fill_joins_every_drop(&synthetic(&solid, pad), "+5V", &mixed).is_ok());
        // Other nets' vias do not matter, and a net without any solid pour is not reached.
        assert!(!fill_joins_every_drop(&synthetic(main, ""), "+5V", &mixed).is_ok());
        // Review L1: the fill, not the outline, decides. An unfilled pour
        // keeps the net in the job, and so does a fill that misses a via
        // (a void around (30, 5)) although the outline covers it.
        let unfilled = "(zone (net \"+5V\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 40 0) (xy 40 40) (xy 0 40))))";
        assert!(!fill_joins_every_drop(&synthetic(unfilled, ""), "+5V", &mixed).is_ok());
        let void = "(zone (net \"+5V\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 40 0) (xy 40 40) (xy 0 40)))
            (filled_polygon (layer \"In1.Cu\") (pts (xy 0 0) (xy 20 0) (xy 20 40) (xy 0 40))))";
        assert!(!fill_joins_every_drop(&synthetic(void, ""), "+5V", &mixed).is_ok());
        // End to end on the real fixture: +3V3's In2 pour (a power-typed
        // layer) shrunk to a 1 mm corner far from its pads is a local island
        // that serves none of them: `kept_partial_plane`, routed as an
        // ordinary net (Pass 26 re-review Q4), not left to a plane it cannot
        // reach.
        let (_dir, path) = board();
        let fanned = board_with_fanned_3v3(BOARD);
        let whole = super::lower(&path, &fanned, DSN).unwrap();
        assert_eq!(whole.left_to_planes, vec!["+3V3", "GND"]);
        assert!(whole.kept_for_partial_planes.is_empty());
        let shrunk = with_3v3_pour_shrunk(&fanned);
        let partial = super::lower(&path, &shrunk, DSN).unwrap();
        assert_eq!(partial.left_to_planes, vec!["GND"]);
        assert_eq!(partial.kept_for_partial_planes, vec!["+3V3"]);
        assert!(partial.plane_pads_unconnected.iter().all(|p| p.net != "+3V3"));
        let root = super::super::parse_dsn_sexp(&partial.bundle.dsn).unwrap();
        assert!(root.find("network").unwrap().find_all("net").iter().any(|net| net.get(1).and_then(SexpNode::as_str) == Some("+3V3")));
    }

    /// Review 3 #8/#9: every drop must reach one joined piece of the solid
    /// plane, within the via's layer span; KiCad ≤ 9 zones count too.
    #[test]
    fn a_split_plane_or_a_via_that_stops_short_keeps_the_net_in_the_job() {
        let synthetic = |body: &str| {
            konnect_sexp::parse_sexp(&format!(
                "(kicad_pcb (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" power) (6 \"In2.Cu\" power) (2 \"B.Cu\" signal))
                  (via (at 5 5) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"+5V\"))
                  (via (at 30 5) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"B.Cu\") (net \"+5V\"))
                  {body})"
            ))
            .unwrap()
        };
        let none = vec!["In1.Cu".to_string(), "In2.Cu".to_string()];
        let piece = |layer: &str, x0: f64, x1: f64| format!("(filled_polygon (layer \"{layer}\") (pts (xy {x0} 0) (xy {x1} 0) (xy {x1} 10) (xy {x0} 10)))");
        // In1 split in two halves, one via in each: nothing joins them.
        let split = format!("(zone (net \"+5V\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 40 0) (xy 40 10) (xy 0 10))) {} {})", piece("In1.Cu", 0.0, 10.0), piece("In1.Cu", 20.0, 40.0));
        assert!(!fill_joins_every_drop(&synthetic(&split), "+5V", &none).is_ok());
        // A third via reaching both halves through In2's whole plane joins them.
        let joined = format!("{split} (zone (net \"+5V\") (layers \"In2.Cu\") (polygon (pts (xy 0 0) (xy 40 0) (xy 40 10) (xy 0 10))) {})", piece("In2.Cu", 0.0, 40.0));
        assert!(fill_joins_every_drop(&synthetic(&joined), "+5V", &none).is_ok());
        // Touching halves on one layer are one piece.
        let touching = format!("(zone (net \"+5V\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 40 0) (xy 40 10) (xy 0 10))) {} {})", piece("In1.Cu", 0.0, 20.0), piece("In1.Cu", 20.0, 40.0));
        assert!(fill_joins_every_drop(&synthetic(&touching), "+5V", &none).is_ok());
        // A blind via F.Cu–In1 does not reach a plane on In2.
        let whole2 = format!("(zone (net \"+5V\") (layers \"In2.Cu\") (polygon (pts (xy 0 0) (xy 40 0) (xy 40 10) (xy 0 10))) {})", piece("In2.Cu", 0.0, 40.0));
        assert!(fill_joins_every_drop(&synthetic(&whole2), "+5V", &none).is_ok());
        let blind = format!("{whole2} (via (at 15 5) (size 0.6) (drill 0.3) (layers \"F.Cu\" \"In1.Cu\") (net \"+5V\"))");
        assert!(!fill_joins_every_drop(&synthetic(&blind), "+5V", &none).is_ok());
        // KiCad ≤ 9: `(net 3) (net_name "+5V")` on the zone.
        let old = whole2.replace("(net \"+5V\")", "(net 3) (net_name \"+5V\")");
        assert!(fill_joins_every_drop(&synthetic(&old), "+5V", &none).is_ok());
    }

    /// The fixture with the outline and fill of every `+3V3` zone replaced
    /// by a 1 mm triangle far from the board.
    fn with_3v3_pour_shrunk(board: &str) -> String {
        let mut out = String::with_capacity(board.len());
        let mut rest = board;
        let mut changed = 0;
        while let Some(start) = rest.find("(zone") {
            let end = start + balanced_len(&rest[start..]).unwrap();
            let form = &rest[start..end];
            out.push_str(&rest[..start]);
            match (form.contains("(net \"+3V3\")") || form.contains("(net_name \"+3V3\")"), form.find("(polygon")) {
                (true, Some(at)) => {
                    let polygon_end = at + balanced_len(&form[at..]).unwrap();
                    out.push_str(&form[..at]);
                    out.push_str("(polygon (pts (xy 900 900) (xy 901 900) (xy 901 901)))");
                    // The fill shrinks with it: a refill would leave only the corner.
                    let mut tail = &form[polygon_end..];
                    while let Some(f) = tail.find("(filled_polygon") {
                        let fe = f + balanced_len(&tail[f..]).unwrap();
                        out.push_str(&tail[..f]);
                        out.push_str("(filled_polygon (layer \"In2.Cu\") (pts (xy 900 900) (xy 901 900) (xy 901 901)))");
                        tail = &tail[fe..];
                    }
                    out.push_str(tail);
                    changed += 1;
                }
                _ => out.push_str(form),
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        assert!(changed > 0, "the fixture has a +3V3 zone");
        out
    }

    /// Review B6: a layer KiCad exports under a user name is refused with
    /// the reason, never routed with its plane silently ignored.
    #[test]
    fn a_renamed_layer_is_refused_with_the_reason() {
        let (_dir, path) = board();
        let renamed = DSN.replace("In2.Cu", "PWR");
        assert_ne!(renamed, DSN);
        let error = format!("{:#}", super::lower(&path, BOARD, &renamed).unwrap_err());
        assert!(error.contains("'PWR'") && error.contains("renamed in Board Setup") && error.contains("In2.Cu"), "{error}");
    }

    /// A pad rotated within its footprint is written
    /// `(pin <padstack> (rotate <deg>) <id> <x> <y>)`; the id is the first
    /// atom after the padstack, not index 2.
    #[test]
    fn rotated_pins_keep_their_names() {
        let (_dir, path) = board();
        let pin = "(pin RoundRect[T]Pad_900.000000x950.000000_225.856000_um_0.000000_0 1 -775 0)";
        assert!(DSN.contains(pin));
        let rotated = DSN.replacen(
            pin,
            "(pin RoundRect[T]Pad_900.000000x950.000000_225.856000_um_0.000000_0 (rotate 90) 1 -775 0)",
            1,
        );
        let plain = super::lower(&path, BOARD, DSN).unwrap();
        let export = super::lower(&path, BOARD, &rotated).unwrap();
        assert_eq!(export.bundle.component_count, plain.bundle.component_count);
        assert_eq!(export.bundle.manifest, plain.bundle.manifest);
    }

    #[test]
    fn freerouting_session_plans_onto_the_signal_layers() {
        let (_dir, path) = board();
        let export = super::lower(&path, BOARD, DSN).unwrap();
        let ses = job_ses();
        let plan =
            crate::specctra_ses::parse_import_plan(&path, BOARD, &export.bundle.manifest, &ses)
                .unwrap();
        assert_eq!((plan.tracks.len(), plan.vias.len(), plan.arcs.len()), (TRACKS_WITHOUT_PLANE_NETS, VIAS_WITHOUT_PLANE_NETS, 0));
        // The plane nets' routes are refused: they are not in the job.
        let full = crate::specctra_ses::parse_import_plan(&path, BOARD, &export.bundle.manifest, SES).unwrap_err();
        assert!(format!("{full:#}").contains("unknown net"), "{full:#}");
        assert!(plan.duplicate_wires_dropped > 0);
        assert!(plan.refill_zones);
        assert!(plan.tracks.iter().all(|track| track.layer == "F.Cu" || track.layer == "B.Cu"));
        assert!(plan.vias.iter().all(|via| via.drill_mm > 0.0 && via.size_mm > via.drill_mm));
    }

    /// Pass 35 requirement 1: a seeded job round-trips. Its manifest (with
    /// `order_seed` and the seeded DSN's hash, as `export_specctra_dsn`
    /// writes it) imports the session exactly as the canonical job's does:
    /// the import matches pins, nets and components by name and KIID, never
    /// by listing order. The import logs the seed and scope it read.
    #[test]
    fn a_seeded_job_imports_its_session_like_the_canonical_one() {
        let (_dir, path) = board();
        let export = super::lower(&path, BOARD, DSN).unwrap();
        let ses = job_ses();
        let base = crate::specctra_ses::parse_import_plan(&path, BOARD, &export.bundle.manifest, &ses).unwrap();
        for seed in [1u64, 7, 4_000_000_000] {
            let dsn = super::seeded_dsn(&export.bundle.dsn, seed);
            assert_ne!(dsn, export.bundle.dsn, "seed {seed}");
            let manifest = crate::tools::pcb_export::manifest_with_dsn_hash(&crate::tools::pcb_export::manifest_with_order_seed(&export.bundle.manifest, seed), &dsn);
            let m: serde_json::Value = serde_json::from_str(&manifest).unwrap();
            assert_eq!(m["order_seed"], seed);
            assert_eq!(crate::tools::pcb_routing::job_sample(&manifest), (seed, "board"));
            let plan = crate::specctra_ses::parse_import_plan(&path, BOARD, &manifest, &ses).unwrap();
            assert_eq!(format!("{:?}", plan.tracks), format!("{:?}", base.tracks), "seed {seed}");
            assert_eq!(format!("{:?}", plan.vias), format!("{:?}", base.vias), "seed {seed}");
            assert_eq!(plan.refill_zones, base.refill_zones);
        }
        // Seed 0: the manifest is the canonical one, unchanged.
        assert_eq!(crate::tools::pcb_export::manifest_with_order_seed(&export.bundle.manifest, 0), export.bundle.manifest);
        assert_eq!(crate::tools::pcb_routing::job_sample(&export.bundle.manifest), (0, "board"));
    }

    /// Pass 27 (re-review N4): a sub-micron session wire (Freerouting's pad
    /// snap) is dropped at import, so a net it alone "routes" reads no_routes.
    #[test]
    fn degenerate_session_wires_are_dropped() {
        let (_dir, path) = board();
        let export = super::lower(&path, BOARD, DSN).unwrap();
        let ses = job_ses();
        let base = crate::specctra_ses::parse_import_plan(&path, BOARD, &export.bundle.manifest, &ses).unwrap();
        // A 0.5 µm stub (5 units at the session's 0.1 µm resolution) on /SDA.
        let stub = "(net /SDA\n        (wire\n          (path F.Cu 2000\n            1396750 -1076000\n            1396755 -1076000\n          )\n        )\n";
        let tiny = ses.replacen("(net /SDA\n", stub, 1);
        assert_ne!(tiny, ses);
        let plan = crate::specctra_ses::parse_import_plan(&path, BOARD, &export.bundle.manifest, &tiny).unwrap();
        assert_eq!(plan.tracks.len(), base.tracks.len());
        assert_eq!(plan.degenerate_wires_dropped, base.degenerate_wires_dropped + 1);
    }

    /// Freerouting 2.3.0 writes KiCad's variant images (`…::1`) under their
    /// base name.
    #[test]
    fn a_session_naming_variants_by_base_image_is_accepted() {
        let (_dir, path) = board();
        let export = super::lower(&path, BOARD, DSN).unwrap();
        let ses = job_ses();
        let base_named = ses.replace("C_0603_1608Metric::1", "C_0603_1608Metric");
        let renamed = ses.replace("C_0603_1608Metric::1", "C_0805_2012Metric");
        assert_ne!(base_named, ses, "the 2.1.0 fixture keeps variant names");
        crate::specctra_ses::parse_import_plan(&path, BOARD, &export.bundle.manifest, &base_named)
            .unwrap();
        assert!(crate::specctra_ses::parse_import_plan(
            &path,
            BOARD,
            &export.bundle.manifest,
            &renamed
        )
        .is_err());
    }

    #[test]
    fn a_session_routing_on_a_plane_layer_is_refused() {
        let (_dir, path) = board();
        let export = super::lower(&path, BOARD, DSN).unwrap();
        let ses = job_ses();
        let cut = ses.replacen("(path B.Cu ", "(path In1.Cu ", 1);
        assert_ne!(cut, ses);
        let error =
            crate::specctra_ses::parse_import_plan(&path, BOARD, &export.bundle.manifest, &cut)
                .unwrap_err();
        assert!(format!("{error:#}").contains("plane layer"), "{error:#}");
    }

    /// The second regression board types its inner planes `signal`; they must
    /// still be treated as planes.
    #[test]
    fn inner_planes_typed_signal_become_unroutable_plane_layers() {
        const BOARD2: &str = include_str!("../../tests/fixtures/fanout_regress2.kicad_pcb");
        const DSN2: &str = include_str!("../../tests/fixtures/fanout_regress2.dsn");
        assert!(DSN2.contains("(layer In1.Cu\n      (type signal)"), "fixture premise");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("regress2.kicad_pcb");
        std::fs::write(&path, BOARD2).unwrap();
        let export = super::lower(&path, BOARD2, DSN2).unwrap();
        assert_eq!(export.power_layers, vec!["In1.Cu", "In2.Cu"]);
        assert!(export.bundle.dsn.contains("(layer In1.Cu\n      (type power)"));
        let manifest: serde_json::Value = serde_json::from_str(&export.bundle.manifest).unwrap();
        assert_eq!(manifest["supported_profile"]["plane_layers"], serde_json::json!(["In1.Cu", "In2.Cu"]));
    }

    #[test]
    fn a_session_for_another_revision_is_refused() {
        let (_dir, path) = board();
        let export = super::lower(&path, BOARD, DSN).unwrap();
        let edited = BOARD.replacen("(paper \"A4\")", "(paper \"A3\")", 1);
        assert_ne!(edited, BOARD);
        assert!(crate::specctra_ses::parse_import_plan(&path, &edited, &export.bundle.manifest, &job_ses())
            .is_err());
    }
}

#[cfg(test)]
mod group_tests {
    //! Grouped export (`export_specctra_dsn` with `nets` / `net_classes`) on
    //! the real KiCad 10.0.8 DSN of the 4-layer fixture board.
    use super::{balanced_len, fix_wiring, lower, lower_grouped, RoutingGroup};
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    const BOARD: &str = include_str!("../../tests/fixtures/specctra_native_4layer.kicad_pcb");
    const DSN: &str = include_str!("../../tests/fixtures/specctra_native_4layer.dsn");
    const SES: &str = include_str!("../../tests/fixtures/specctra_native_4layer.ses");

    fn board_file(board: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcu_board_unrouted.kicad_pcb");
        std::fs::write(&path, board).unwrap();
        (dir, path)
    }

    fn nets(names: &[&str]) -> RoutingGroup {
        RoutingGroup { nets: names.iter().map(|n| n.to_string()).collect(), classes: BTreeSet::new() }
    }

    fn classes(names: &[&str]) -> RoutingGroup {
        RoutingGroup { nets: BTreeSet::new(), classes: names.iter().map(|n| n.to_string()).collect() }
    }

    fn manifest_nets(manifest: &str) -> Vec<String> {
        let manifest: serde_json::Value = serde_json::from_str(manifest).unwrap();
        manifest["nets"].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap().to_string()).collect()
    }

    /// The board with an unlocked /SDA track and an unlocked /MOSI track and
    /// via, and the DSN KiCad writes for them (`(type route)`, as
    /// `kicad-10-0-8-specctra-export` does for unlocked copper).
    fn with_unlocked_copper() -> (String, String) {
        let copper = "\t(segment\n\t\t(start 130 110)\n\t\t(end 135 110)\n\t\t(width 0.2)\n\t\t(layer \"F.Cu\")\n\t\t(net \"/SDA\")\n\t\t(uuid \"aaaaaaaa-0000-0000-0000-000000000001\")\n\t)\n\
\t(segment\n\t\t(start 130 112)\n\t\t(end 135 112)\n\t\t(width 0.2)\n\t\t(layer \"F.Cu\")\n\t\t(net \"/MOSI\")\n\t\t(uuid \"aaaaaaaa-0000-0000-0000-000000000002\")\n\t)\n\
\t(via\n\t\t(at 135 112)\n\t\t(size 0.6)\n\t\t(drill 0.3)\n\t\t(layers \"F.Cu\" \"B.Cu\")\n\t\t(net \"/MOSI\")\n\t\t(uuid \"aaaaaaaa-0000-0000-0000-000000000003\")\n\t)\n";
        let at = BOARD.find("\t(gr_arc").expect("fixture has board graphics");
        let board = format!("{}{}{}", &BOARD[..at], copper, &BOARD[at..]);
        let wiring = "  (wiring\n    (wire (path F.Cu 200  130000 -110000  135000 -110000)(net /SDA)(type route))\n    \
(wire (path F.Cu 200  130000 -112000  135000 -112000)(net /MOSI)(type route))\n    \
(via \"Via[0-3]_600:300_um\" 135000 -112000 (net /MOSI)(type route))\n  )";
        let dsn = DSN.replacen("  (wiring\n  )", wiring, 1);
        assert_ne!(dsn, DSN, "fixture premise: empty wiring");
        (board, dsn)
    }

    #[test]
    fn only_the_group_is_in_the_job_and_the_manifest() {
        let (_dir, path) = board_file(BOARD);
        let export = lower_grouped(&path, BOARD, DSN, Some(&nets(&["/SDA", "/SCL"]))).unwrap();
        let group = export.group.as_ref().unwrap();
        assert_eq!(group.nets, vec!["/SCL", "/SDA"]);
        assert!(group.not_in_job.is_empty());
        let whole = lower(&path, BOARD, DSN).unwrap();
        assert_eq!(group.nets_held_fixed, whole.bundle.net_count - 2);
        assert_eq!(manifest_nets(&export.bundle.manifest), vec!["/SCL", "/SDA"]);
        let root = super::parse_dsn_sexp(&export.bundle.dsn).unwrap();
        let network = root.find("network").unwrap();
        assert_eq!(network.find_all("net").len(), 2);
        // The pins of the other nets stay placed (obstacles), with no net.
        assert!(export.bundle.dsn.contains("(place U1 "));
        assert!(!export.bundle.dsn.contains("U1-30"), "/RXD's pins leave the network");
        let manifest: serde_json::Value = serde_json::from_str(&export.bundle.manifest).unwrap();
        assert_eq!(manifest["routing_group"], serde_json::json!(["/SCL", "/SDA"]));
        assert_eq!(manifest["supported_profile"]["existing_routing_fixed"], true);
        assert!(whole.group.is_none());
        let whole_manifest: serde_json::Value = serde_json::from_str(&whole.bundle.manifest).unwrap();
        assert!(whole_manifest.get("routing_group").is_none());
    }

    #[test]
    fn net_classes_select_their_members_by_kicad_class_name() {
        let (_dir, path) = board_file(BOARD);
        // KiCad writes the class as `Power,Default` (a net in two classes).
        let power = lower_grouped(&path, BOARD, DSN, Some(&classes(&["Power"]))).unwrap();
        let power = power.group.unwrap();
        // Since Pass 26 the solid-plane nets GND and +3V3 are never in the
        // job; they are reported with the reason.
        assert_eq!(power.nets, vec!["+5V"]);
        let left: Vec<&str> = power.not_in_job.iter().filter(|n| n.reason.contains("left to its plane")).map(|n| n.net.as_str()).collect();
        assert_eq!(left, vec!["+3V3", "GND"], "{:?}", power.not_in_job);
        // `Default` is written `kicad_default`; single-pin nets are not routed.
        let default = lower_grouped(&path, BOARD, DSN, Some(&classes(&["Default"]))).unwrap();
        let group = default.group.unwrap();
        assert!(group.nets.contains(&"/SDA".to_string()) && !group.nets.contains(&"GND".to_string()));
        assert!(group.not_in_job.iter().any(|n| n.net.starts_with("unconnected-")), "{:?}", group.not_in_job);
        let error = format!("{:#}", lower_grouped(&path, BOARD, DSN, Some(&classes(&["HighSpeed"]))).unwrap_err());
        assert!(error.contains("'HighSpeed'") && error.contains("kicad_default"), "{error}");
    }

    #[test]
    fn an_unknown_net_is_refused_and_a_pinless_one_is_reported() {
        let (_dir, path) = board_file(BOARD);
        let error = format!("{:#}", lower_grouped(&path, BOARD, DSN, Some(&nets(&["/SDA", "/NOPE"]))).unwrap_err());
        assert!(error.contains("'/NOPE'") && error.contains("not on the board"), "{error}");
        let single = lower_grouped(&path, BOARD, DSN, Some(&nets(&["/SDA", "unconnected-(U1-PD2-Pad32)"]))).unwrap();
        let group = single.group.unwrap();
        assert_eq!(group.nets, vec!["/SDA"]);
        assert_eq!(group.not_in_job.len(), 1);
        assert!(group.not_in_job[0].reason.contains("single pad"), "{:?}", group.not_in_job);
        let error = format!("{:#}", lower_grouped(&path, BOARD, DSN, Some(&nets(&["unconnected-(U1-PD2-Pad32)"]))).unwrap_err());
        assert!(error.contains("no net of the group") && error.contains("single pad"), "{error}");
    }

    /// Review finding 11: a class whose every net is left to its planes was
    /// refused as "no net in the routing job"; its nets are now named, each
    /// with the reason.
    #[test]
    fn a_class_left_entirely_to_planes_names_its_nets_and_why() {
        // +3V3 alone in a class `Supply`, every pad of it through-hole (so it
        // is fully fanned and left to its In2 plane).
        let fanned = super::round_trip_tests::board_with_fanned_3v3(BOARD);
        let dsn = DSN.replacen(
            "    (class Power,Default +3V3 +5V GND",
            "    (class Supply +3V3\n      (circuit\n        (use_via \"Via[0-3]_700:350_um\")\n      )\n      (rule\n        (width 400)\n        (clearance 200)\n      )\n    )\n    (class Power,Default +5V GND",
            1,
        );
        assert_ne!(dsn, DSN);
        let (_dir, path) = board_file(&fanned);
        let export = lower(&path, &fanned, &dsn).unwrap();
        assert!(export.left_to_planes.contains(&"+3V3".to_string()), "fixture premise");
        let error = format!("{:#}", lower_grouped(&path, &fanned, &dsn, Some(&classes(&["Supply"]))).unwrap_err());
        assert!(error.contains("'+3V3' (it is left to its plane"), "{error}");
        // With a routable net beside it, the plane net is reported, not refused.
        let mut mixed = classes(&["Supply"]);
        mixed.nets.insert("/SDA".into());
        let report = lower_grouped(&path, &fanned, &dsn, Some(&mixed)).unwrap().group.unwrap();
        assert_eq!(report.nets, vec!["/SDA"]);
        assert_eq!(report.not_in_job.len(), 1);
        assert_eq!(report.not_in_job[0].net, "+3V3");
    }

    /// Review M3: a `.kicad_dru` width minimum wider than the net's class
    /// becomes a DSN class of its own, so Freerouting routes the net at the
    /// width the import's DRC checks.
    #[test]
    fn a_dru_width_wider_than_the_class_gets_its_own_dsn_class() {
        let (dir, path) = board_file(BOARD);
        std::fs::write(
            path.with_extension("kicad_pro"),
            r#"{"net_settings": {"classes": [{"name": "Default", "track_width": 0.2, "clearance": 0.2}]}}"#,
        )
        .unwrap();
        std::fs::write(
            path.with_extension("kicad_dru"),
            "(version 1)\n(rule \"intent: width /SDA\"\n  (condition \"A.NetName == '/SDA'\")\n  (constraint track_width (min 0.45mm)))\n\
             (rule \"narrower\"\n  (condition \"A.NetName == '/SCL'\")\n  (constraint track_width (min 0.1mm)))\n",
        )
        .unwrap();
        let export = lower_grouped(&path, BOARD, DSN, Some(&nets(&["/SDA", "/SCL"]))).unwrap();
        assert_eq!(export.widened_classes.len(), 1, "{:?}", export.widened_classes);
        let w = &export.widened_classes[0];
        assert_eq!((w.net.as_str(), w.width_um, w.was_um, w.rule.as_str()), ("/SDA", 450, 200, "intent: width /SDA"));
        let root = super::parse_dsn_sexp(&export.bundle.dsn).unwrap();
        let classes = root.find("network").unwrap().find_all("class");
        let own = classes.iter().find(|c| c.get(1).and_then(super::SexpNode::as_str) == Some(w.class.as_str())).expect("the new class");
        assert_eq!(own.find("rule").unwrap().find("width").unwrap().get(1).and_then(super::SexpNode::as_str), Some("450"));
        assert!(own.find("circuit").is_some(), "the via rule is copied");
        assert!(classes.iter().filter(|c| c.get(1).and_then(super::SexpNode::as_str) != Some(w.class.as_str())).all(|c| !c.children().unwrap().iter().skip(2).any(|t| t.as_str() == Some("/SDA"))));
        let manifest: serde_json::Value = serde_json::from_str(&export.bundle.manifest).unwrap();
        let sda = manifest["nets"].as_array().unwrap().iter().find(|n| n["name"] == "/SDA").unwrap();
        assert_eq!(sda["class_name"], serde_json::json!(w.class));
        drop(dir);
    }

    /// Review H-L2: a `.kicad_dru` board-wide spacing floor above the class
    /// clearance raises the DSN's clearances to it, and the export says so.
    #[test]
    fn a_dru_spacing_floor_above_the_class_clearance_raises_the_dsn_clearance() {
        let (dir, path) = board_file(BOARD);
        std::fs::write(path.with_extension("kicad_pro"), r#"{"net_settings": {"classes": [{"name": "Default", "track_width": 0.2, "clearance": 0.2}]}}"#).unwrap();
        std::fs::write(
            path.with_extension("kicad_dru"),
            "(version 1)\n(rule \"fab: jlcpcb track to pad\"\n  (severity error)\n  (condition \"A.Type == 'pad' && B.Type == 'track' && A.Net != B.Net\")\n  (constraint physical_clearance (min 0.25mm)))\n",
        )
        .unwrap();
        let export = lower_grouped(&path, BOARD, DSN, Some(&nets(&["/SDA", "/SCL"]))).unwrap();
        let floor = export.clearance_floor.clone().expect("a clearance was raised");
        assert_eq!((floor.mm, floor.rule.as_str()), (0.25, "fab: jlcpcb track to pad"));
        assert!(!floor.raised.is_empty(), "{floor:?}");
        let root = super::parse_dsn_sexp(&export.bundle.dsn).unwrap();
        for class in root.find("network").unwrap().find_all("class") {
            let clearance = class.find("rule").and_then(|r| r.find("clearance")).and_then(|c| c.get(1)).and_then(super::SexpNode::as_str).and_then(|v| v.parse::<f64>().ok());
            assert!(clearance.is_none_or(|c| c >= 250.0), "{class:?}");
        }
        drop(dir);
    }

    #[test]
    fn existing_copper_is_fixed_for_the_group_and_an_obstacle_for_the_rest() {
        let (board, dsn) = with_unlocked_copper();
        let (_dir, path) = board_file(&board);
        // A whole-board export still refuses unlocked copper.
        let error = format!("{:#}", lower(&path, &board, &dsn).unwrap_err());
        assert!(error.contains("unlocked"), "{error}");
        let export = lower_grouped(&path, &board, &dsn, Some(&nets(&["/SDA"]))).unwrap();
        let out = &export.bundle.dsn;
        assert_eq!(export.group.as_ref().unwrap().fixed_group_wiring, 1);
        assert!(out.contains("(net /SDA)(type fix))"), "the group's own track is fixed:\n{out}");
        assert!(!out.contains("(type route)"), "nothing stays routable");
        assert!(!out.contains("(net /MOSI)"), "another net's copper leaves the wiring");
        assert!(out.contains("(keepout \"\" (path F.Cu 200 130000 -112000 135000 -112000))"), "and is an obstacle");
        assert!(out.contains("(keepout \"\" (circle F.Cu 600 135000 -112000))"));
        let manifest: serde_json::Value = serde_json::from_str(&export.bundle.manifest).unwrap();
        assert_eq!(manifest["supported_profile"]["locked_track_count"], 2, "every existing track is counted");
        assert_eq!(manifest["supported_profile"]["locked_via_count"], 1);
    }

    /// The fixture session cut down to `keep`'s nets, as a grouped job
    /// returns it.
    fn session_with_only(keep: &[&str]) -> String {
        session_filtered(&|name| keep.contains(&name))
    }

    /// The fixture session without `drop`'s nets.
    pub(super) fn session_without(drop: &[&str]) -> String {
        session_filtered(&|name| !drop.contains(&name))
    }

    fn session_filtered(keep: &dyn Fn(&str) -> bool) -> String {
        let mut out = String::new();
        let start = SES.find("(network_out").unwrap();
        let end = start + balanced_len(&SES[start..]).unwrap();
        out.push_str(&SES[..start]);
        out.push_str("(network_out\n");
        let mut rest = &SES[start + "(network_out".len()..end - 1];
        while let Some(at) = rest.find("(net ") {
            let form_end = at + balanced_len(&rest[at..]).unwrap();
            let form = &rest[at..form_end];
            let name = form[5..].split_whitespace().next().unwrap();
            if keep(name) {
                out.push_str("      ");
                out.push_str(form);
                out.push('\n');
            }
            rest = &rest[form_end..];
        }
        out.push_str("    )");
        out.push_str(&SES[end..]);
        out
    }

    #[test]
    fn a_grouped_session_imports_on_top_of_unlocked_copper() {
        let (board, dsn) = with_unlocked_copper();
        let (_dir, path) = board_file(&board);
        let export = lower_grouped(&path, &board, &dsn, Some(&nets(&["/SDA", "/SCL"]))).unwrap();
        let ses = session_with_only(&["/SDA", "/SCL"]);
        let plan = crate::specctra_ses::parse_import_plan(&path, &board, &export.bundle.manifest, &ses).unwrap();
        assert!(plan.existing_routing_fixed);
        assert_eq!((plan.locked_track_count, plan.locked_via_count), (2, 1));
        assert_eq!(plan.routing_group.as_deref(), Some(&["/SCL".to_string(), "/SDA".to_string()][..]));
        let per_net = plan.per_net();
        assert_eq!(per_net.iter().map(|r| r.net.as_str()).collect::<Vec<_>>(), vec!["/SCL", "/SDA"]);
        assert!(per_net.iter().all(|r| r.tracks > 0 && r.length_mm > 1.0), "{per_net:?}");
        // A session routing a net outside the group is refused.
        let full = crate::specctra_ses::parse_import_plan(&path, &board, &export.bundle.manifest, SES).unwrap_err();
        assert!(format!("{full:#}").contains("unknown net"), "{full:#}");
        // The whole-board manifest of the same copper still refuses it
        // (another copy of the board, with the copper locked, is needed).
        let locked = board.replace("(uuid \"aaaaaaaa", "(locked yes)\n\t\t(uuid \"aaaaaaaa");
        assert_ne!(locked, board);
        let whole = lower(&path, &locked, &dsn).unwrap();
        let job = super::round_trip_tests::job_ses();
        crate::specctra_ses::parse_import_plan(&path, &locked, &whole.bundle.manifest, &job).unwrap();
        // The same whole-board manifest on the same board with one track
        // unlocked is refused because of the lock, before the revision check.
        let one_unlocked = locked.replacen("(locked yes)\n\t\t(uuid \"aaaaaaaa-0000-0000-0000-000000000002", "(uuid \"aaaaaaaa-0000-0000-0000-000000000002", 1);
        assert_ne!(one_unlocked, locked);
        let error = crate::specctra_ses::parse_import_plan(&path, &one_unlocked, &whole.bundle.manifest, &job).unwrap_err();
        assert!(format!("{error:#}").contains("not locked"), "{error:#}");
    }

    #[test]
    fn a_plan_keeps_only_the_requested_nets_and_refuses_strangers() {
        let (_dir, path) = board_file(BOARD);
        let export = lower(&path, BOARD, DSN).unwrap();
        let mut plan = crate::specctra_ses::parse_import_plan(&path, BOARD, &export.bundle.manifest, &super::round_trip_tests::job_ses()).unwrap();
        let all = plan.per_net();
        let sda = all.iter().find(|r| r.net == "/SDA").unwrap().clone();
        plan.retain_nets(&["/SDA".to_string()].into()).unwrap();
        assert!(plan.tracks.iter().all(|t| t.net_name == "/SDA"));
        assert!(plan.vias.iter().all(|v| v.net_name == "/SDA"));
        assert_eq!(plan.per_net(), vec![sda]);
        let error = plan.retain_nets(&["/NOPE".to_string()].into()).unwrap_err();
        assert!(format!("{error:#}").contains("'/NOPE'"), "{error:#}");
    }

    #[test]
    fn wiring_forms_are_all_written_fixed() {
        let dsn = "(pcb x\n  (structure (via \"V1\"))\n  (wiring\n    (wire (path F.Cu 200 0 0 1 1)(net A)(type route))\n    (wire (path F.Cu 200 1 1 2 2)(net A))\n    (via \"V1\" 2 2 (net A)(type protect))\n  )\n)\n";
        let (out, fixed) = fix_wiring(dsn).unwrap();
        assert_eq!(fixed, 3);
        assert_eq!(out.matches("(type fix)").count(), 3, "{out}");
        assert!(out.contains("(structure (via \"V1\"))"), "the structure's via list is not wiring");
        assert!(!out.contains("route") && !out.contains("protect"));
        super::parse_dsn_sexp(&out).unwrap();
        assert_eq!(fix_wiring("(pcb x)").unwrap(), ("(pcb x)".to_string(), 0));
    }
}

#[cfg(test)]
mod clearance_floor_tests {
    use super::raise_clearances;

    /// Review H-L2: class and structure clearances below the floor are
    /// raised; typed ones, and those at or above it, stay.
    #[test]
    fn clearances_below_the_floor_are_raised_and_typed_ones_stay() {
        let dsn = "(pcb x\n  (resolution um 10)\n  (unit um)\n  (structure\n    (layer F.Cu (type signal))\n    (rule (width 150) (clearance 150) (clearance 50 (type smd_smd)))\n  )\n  (network\n    (class Default A B\n      (circuit (use_via V))\n      (rule (width 150) (clearance 150))\n    )\n    (class HV C\n      (rule (width 300) (clearance 500))\n    )\n  )\n)\n";
        let (out, raised) = raise_clearances(dsn, 0.2).unwrap();
        assert_eq!(raised, vec![("structure".to_string(), 150), ("Default".to_string(), 150)]);
        assert!(out.contains("(rule (width 150) (clearance 200) (clearance 50 (type smd_smd)))"), "{out}");
        assert!(out.contains("(rule (width 150) (clearance 200))"), "{out}");
        assert!(out.contains("(clearance 500)"), "{out}");
        let (same, none) = raise_clearances(dsn, 0.1).unwrap();
        assert_eq!((same.as_str(), none.len()), (dsn, 0));
    }
}

#[cfg(test)]
mod edge_clearance_tests {
    use super::edge_clearance_keepouts;

    const DSN: &str = "(pcb x\n  (resolution um 10)\n  (unit um)\n  (structure\n    (layer F.Cu (type signal))\n    (layer In1.Cu (type power))\n    (layer B.Cu (type signal))\n    (boundary\n      (path pcb 0  0 0  1000 0  1000 -1000  0 -1000  0 0)\n    )\n  )\n)\n";

    #[test]
    fn the_outline_becomes_a_keepout_band_on_each_signal_layer() {
        let out = edge_clearance_keepouts(DSN, 0.3).unwrap();
        // Four open edges on each of the two signal layers, never a closed loop.
        assert_eq!(out.matches("(keepout").count(), 8, "{out}");
        assert!(out.contains("(keepout \"\" (path F.Cu 600 0 0 1000 0))"), "{out}");
        assert!(out.contains("(keepout \"\" (path B.Cu 600 0 -1000 0 0))"), "{out}");
        assert!(!out.contains("(path In1.Cu"), "planes are not routed");
        // Still parses, and the keep-outs sit inside the structure.
        let root = super::parse_dsn_sexp(&out).unwrap();
        assert_eq!(root.find("structure").unwrap().find_all("keepout").len(), 8);
        assert_eq!(edge_clearance_keepouts(DSN, 0.0).unwrap(), DSN);
    }
}

#[cfg(test)]
#[path = "review_d_native.rs"]
mod review_d_native;

#[cfg(test)]
mod python_tests {
    use super::*;

    #[test]
    fn kicads_own_python_is_found_beside_the_cli_or_in_the_app_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let touch = |p: &str| {
            let path = dir.path().join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            path
        };
        let mac = touch("KiCad.app/Contents/MacOS/kicad-cli");
        assert_eq!(python_beside(&mac), None);
        let framework = touch("KiCad.app/Contents/Frameworks/Python.framework/Versions/Current/bin/python3");
        assert_eq!(python_beside(&mac).unwrap().canonicalize().unwrap(), framework.canonicalize().unwrap());
        let windows = touch("bin/kicad-cli.exe");
        let python = touch("bin/python.exe");
        assert_eq!(python_beside(&windows), Some(python));
    }
}
