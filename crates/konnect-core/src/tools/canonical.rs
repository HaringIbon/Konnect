//! Pass 34 (board-run N3): the board in one order that depends on its
//! geometry and names only, never on KiCad's item order or on KIIDs.
//!
//! The advice tools are greedy or tie-breaking in places (the fan-out plans
//! pads one after the other; spanning trees take the first of equal edges;
//! lists are capped at the first N). With the board read in file order, two
//! boards built from identical inputs (KiCad's item order after a sync
//! differs from run to run) got different fan-out vias, hence different
//! blocked airwires and a different pin-swap recommendation (module runs 5
//! and 6 of the 2026-11-27 board run; reproduced in
//! `reviews/pass34-artefacts/baseline/n3`: an item shuffle alone moves up to
//! 11 of 65 planned vias). A greedy result is a function of its input order
//! (`arxiv-2407-00009-parallel-fpga-routing-pathfinder`: net-order
//! dependence, fixed by a stable order); a minimum spanning tree is unique
//! only for distinct weights, else the tie-break decides
//! (`wikipedia-minimum-spanning-tree`, Uniqueness; `wikipedia-kruskal-algorithm`).
//! So every advice tool reads the board
//! through [`canonical_board`]: a total order on the items, keyed by their
//! text without `uuid`/`tstamp`.
//!
//! Outputs name pads by `REF.PAD`, UUID and position and copper by UUID and
//! position, never by index into the file, so reading the board in this
//! order changes nothing but which of two equal choices is taken.

use konnect_sexp::SexpNode;

/// Top-level heads that stay where they are, in file order (the header).
const HEADER: &[&str] = &["version", "generator", "generator_version", "general", "paper", "title_block", "layers", "setup", "property", "net", "embedded_fonts"];

/// The node's text with every `(uuid …)` / `(tstamp …)` list left out, at
/// any depth: the key of an item by what it is, not by its KIID.
pub(crate) fn key(node: &SexpNode) -> String {
    let mut out = String::new();
    write_key(node, &mut out);
    out
}

fn write_key(node: &SexpNode, out: &mut String) {
    match node {
        SexpNode::Atom(s) => out.push_str(s),
        SexpNode::Str(s) => {
            out.push('"');
            out.push_str(s);
            out.push('"');
        }
        SexpNode::List(items) => {
            if matches!(node.head(), Some("uuid" | "tstamp")) {
                return;
            }
            out.push('(');
            for (i, c) in items.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                write_key(c, out);
            }
            out.push(')');
        }
    }
}

fn reference(node: &SexpNode) -> Option<&str> {
    node.find_all("property").into_iter().find(|p| p.get(1).and_then(SexpNode::as_str) == Some("Reference")).and_then(|p| p.get(2)).and_then(SexpNode::as_str)
}

/// A footprint with its pads in key order (the other children stay).
fn canonical_footprint(node: &SexpNode) -> SexpNode {
    let SexpNode::List(children) = node else { return node.clone() };
    let mut pads: Vec<(String, SexpNode)> = children.iter().filter(|c| c.head() == Some("pad")).map(|c| (key(c), c.clone())).collect();
    // Stable: pads equal but for their UUID keep their file order.
    pads.sort_by(|a, b| a.0.cmp(&b.0));
    let mut next = pads.into_iter().map(|(_, p)| p);
    SexpNode::List(children.iter().map(|c| if c.head() == Some("pad") { next.next().unwrap_or_else(|| c.clone()) } else { c.clone() }).collect())
}

/// The board with its items in a total order that depends on geometry and
/// names only: the header first (as in the file), then footprints by
/// reference (then key), then every other item by its kind and key. Pads
/// inside a footprint by key.
pub(crate) fn canonical_board(tree: &SexpNode) -> SexpNode {
    let SexpNode::List(children) = tree else { return tree.clone() };
    let mut head: Vec<SexpNode> = Vec::new();
    let mut items: Vec<((u8, String, String), SexpNode)> = Vec::new();
    for (i, c) in children.iter().enumerate() {
        let tag = c.head().unwrap_or("");
        if i == 0 || !matches!(c, SexpNode::List(_)) || HEADER.contains(&tag) {
            head.push(c.clone());
            continue;
        }
        if tag == "footprint" {
            let fp = canonical_footprint(c);
            let k = key(&fp);
            items.push(((0, reference(c).unwrap_or("").to_string(), k), fp));
        } else {
            items.push(((1, tag.to_string(), key(c)), c.clone()));
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    head.extend(items.into_iter().map(|(_, n)| n));
    SexpNode::List(head)
}

/// Parse a board's text and put it in canonical order.
pub(crate) fn parse_board(text: &str) -> Result<SexpNode, konnect_sexp::SexpError> {
    konnect_sexp::parse_sexp(text).map(|t| canonical_board(&t))
}

/// Test helper: the same board with a seeded shuffle of its items (and of
/// the pads in each footprint) and, with `rekiid`, every UUID replaced
/// consistently. KiCad reads either the same.
#[cfg(test)]
pub(crate) fn permuted(text: &str, seed: u64, rekiid: bool) -> String {
    let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    let mut next = move || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        state >> 33
    };
    let tree = konnect_sexp::parse_sexp(text).unwrap();
    let SexpNode::List(children) = tree else { panic!("not a list") };
    let (mut head, mut rest): (Vec<SexpNode>, Vec<SexpNode>) = (Vec::new(), Vec::new());
    for (i, c) in children.into_iter().enumerate() {
        if i == 0 || HEADER.contains(&c.head().unwrap_or("")) {
            head.push(c);
        } else {
            rest.push(c);
        }
    }
    for i in (1..rest.len()).rev() {
        let j = (next() as usize) % (i + 1);
        rest.swap(i, j);
    }
    for item in rest.iter_mut() {
        if item.head() != Some("footprint") {
            continue;
        }
        let SexpNode::List(ch) = item else { continue };
        let slots: Vec<usize> = (0..ch.len()).filter(|&k| ch[k].head() == Some("pad")).collect();
        let mut pads: Vec<SexpNode> = slots.iter().map(|&k| ch[k].clone()).collect();
        for i in (1..pads.len()).rev() {
            let j = (next() as usize) % (i + 1);
            pads.swap(i, j);
        }
        for (k, p) in slots.into_iter().zip(pads) {
            ch[k] = p;
        }
    }
    head.extend(rest);
    let mut tree = SexpNode::List(head);
    if rekiid {
        let mut map: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
        rekiid_in(&mut tree, seed, &mut map);
    }
    let mut out = String::new();
    write_text(&tree, &mut out);
    out
}

/// Every KIID (`uuid`, `tstamp`, group `members`) replaced consistently.
#[cfg(test)]
fn rekiid_in(node: &mut SexpNode, seed: u64, map: &mut std::collections::BTreeMap<String, String>) {
    let SexpNode::List(items) = node else { return };
    let ids = matches!(items.first().and_then(SexpNode::as_str), Some("uuid" | "tstamp" | "members"));
    for (i, c) in items.iter_mut().enumerate() {
        match c {
            SexpNode::Atom(s) | SexpNode::Str(s) if ids && i > 0 => {
                let n = map.len() as u64;
                *s = map.entry(s.clone()).or_insert_with(|| format!("{:08x}-0000-4000-8000-{:012x}", seed as u32, n + 1)).clone();
            }
            SexpNode::List(_) => rekiid_in(c, seed, map),
            _ => {}
        }
    }
}

/// Plain S-expression text of a tree (tests only; KiCad's layout is not kept).
#[cfg(test)]
pub(crate) fn write_text(node: &SexpNode, out: &mut String) {
    match node {
        SexpNode::Atom(s) => out.push_str(s),
        SexpNode::Str(s) => {
            out.push('"');
            out.push_str(&s.replace('\\', "\\\\").replace('"', "\\\""));
            out.push('"');
        }
        SexpNode::List(items) => {
            out.push('(');
            for (i, c) in items.iter().enumerate() {
                if i > 0 {
                    out.push(if matches!(c, SexpNode::List(_)) { '\n' } else { ' ' });
                }
                write_text(c, out);
            }
            out.push(')');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODULE: &str = include_str!("../../tests/fixtures/stm32_nrf_module_before_routing.kicad_pcb");

    #[test]
    fn a_permuted_rekiided_board_reads_in_the_same_order_but_for_kiids() {
        let a = canonical_board(&konnect_sexp::parse_sexp(MODULE).unwrap());
        for seed in [1, 2, 3] {
            let b = canonical_board(&konnect_sexp::parse_sexp(&permuted(MODULE, seed, true)).unwrap());
            let (ka, kb): (Vec<String>, Vec<String>) = (a.children().unwrap().iter().map(key).collect(), b.children().unwrap().iter().map(key).collect());
            assert_eq!(ka, kb, "seed {seed}");
        }
    }

    #[test]
    fn the_permutation_helper_really_changes_the_order_and_the_kiids() {
        let p = permuted(MODULE, 7, true);
        let t = konnect_sexp::parse_sexp(&p).unwrap();
        let o = konnect_sexp::parse_sexp(MODULE).unwrap();
        let heads = |t: &SexpNode| t.children().unwrap().iter().map(|c| c.head().unwrap_or("").to_string()).collect::<Vec<_>>();
        assert_ne!(heads(&t), heads(&o));
        let uuids = |t: &SexpNode| konnect_sexp::board::vias(t).items.into_iter().filter_map(|v| v.uuid).collect::<std::collections::BTreeSet<_>>();
        assert!(uuids(&t).is_disjoint(&uuids(&o)) || uuids(&o).is_empty());
        let pads = |t: &SexpNode| crate::tools::fanout::copper_pads(t).len();
        assert_eq!(pads(&t), pads(&o));
    }
}
