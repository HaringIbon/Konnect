//! One reader for a project's `.kicad_dru` custom rules (review D4, D6).
//!
//! Every reader goes through it (review 2c-L3): the DSN edge clearance,
//! `routability::NetRules::with_dru`, the fan-out's hole rules
//! (`fanout::hole_rules_for_board`, design_intent's clearance checks),
//! `route_verdict::dru_groups` and the route-lock fingerprint.
//!
//! Before this module three readers disagreed: the DSN export's edge
//! clearance read `(min 12mil)` as 12 mm and counted rules inside `#`
//! comment lines; `routability::NetRules::with_dru` converts mil but is
//! fed the raw text. This module does the two things every reader needs:
//! drop KiCad's comment lines and convert a length with its unit.
//!
//! KiCad reads the rules file with its DSN lexer: a line whose first
//! non-blank character is `#` is a comment, and a comment cannot follow a
//! token on the same line (`DSNLEXER::NextTok`). Lengths take `mm`, `mil`,
//! `in` or `um`; a bare number is millimetres (as `NetRules::with_dru`).

use konnect_sexp::SexpNode;

/// The rules text without KiCad's comment lines (first non-blank `#`).
pub(crate) fn strip_comments(text: &str) -> String {
    text.lines().filter(|line| !line.trim_start().starts_with('#')).collect::<Vec<_>>().join("\n")
}

/// The rules file as one tree, `(dru <version> <rule>…)`, comments dropped.
/// `None` when it does not parse (KiCad then loads no rule from it either).
pub(crate) fn parse(text: &str) -> Option<SexpNode> {
    konnect_sexp::parse_sexp(&format!("(dru\n{}\n)", strip_comments(text))).ok()
}

/// A rule length in millimetres: `0.3mm`, `12mil`, `0.01in`, `300um`, or a
/// bare number (mm). `None` for anything else (an unknown unit is not
/// guessed).
pub(crate) fn length_mm(atom: &str) -> Option<f64> {
    let atom = atom.trim();
    let (number, scale) = if let Some(v) = atom.strip_suffix("mm") {
        (v, 1.0)
    } else if let Some(v) = atom.strip_suffix("mil") {
        (v, 0.0254)
    } else if let Some(v) = atom.strip_suffix("um") {
        (v, 0.001)
    } else if let Some(v) = atom.strip_suffix("in") {
        (v, 25.4)
    } else {
        (atom, 1.0)
    };
    let value: f64 = number.trim().parse().ok()?;
    value.is_finite().then_some(value * scale)
}

/// Every `(constraint <kind> (min X))` minimum of every rule, in mm, with
/// the rule's name and its condition (if any).
pub(crate) fn minimums<'a>(tree: &'a SexpNode, kind: &str) -> Vec<(f64, &'a str, Option<&'a str>)> {
    let mut out = Vec::new();
    for rule in tree.find_all("rule") {
        let name = rule.get(1).and_then(SexpNode::as_str).unwrap_or("");
        let condition = rule.find("condition").and_then(|c| c.get(1)).and_then(SexpNode::as_str);
        for constraint in rule.find_all("constraint") {
            if constraint.get(1).and_then(SexpNode::as_str) != Some(kind) {
                continue;
            }
            if let Some(v) = constraint.find("min").and_then(|m| m.get(1)).and_then(SexpNode::as_str).and_then(length_mm) {
                out.push((v, name, condition));
            }
        }
    }
    out
}

/// `(name, condition, min mm)` of every rule with a `min` for `constraint`,
/// in file order, from the rules text (comments dropped; a file that does
/// not parse gives none, as KiCad loads none from it).
pub(crate) fn constraint_rules(text: &str, constraint: &str) -> Vec<(String, Option<String>, f64)> {
    let Some(tree) = parse(text) else { return Vec::new() };
    minimums(&tree, constraint).into_iter().map(|(v, name, condition)| (name.to_string(), condition.map(str::to_string), v)).collect()
}

/// Every name in `<side>.<key> == '…'` terms of a rule condition.
pub(crate) fn condition_names(condition: &str, key: &str, sides: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for side in sides {
        let needle = format!("{side}.{key} == '");
        let mut rest = condition;
        while let Some(at) = rest.find(&needle) {
            let tail = &rest[at + needle.len()..];
            let Some(end) = tail.find('\'') else { break };
            out.push(tail[..end].to_string());
            rest = &tail[end..];
        }
    }
    out
}

/// The largest `edge_clearance` minimum of any rule (conditions are not
/// evaluated: a rule for some items only still widens the whole band, the
/// safe direction for a router keep-out).
pub(crate) fn edge_clearance_mm(text: &str) -> Option<f64> {
    let tree = parse(text)?;
    minimums(&tree, "edge_clearance").into_iter().map(|(v, _, _)| v).fold(None, |a: Option<f64>, v| Some(a.map_or(v, |a| a.max(v))))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review 2c-L3: every reader goes through this module, so a rule in a
    /// comment line counts nowhere and every unit is read the same way.
    const RULES: &str = "(version 1)
# (rule \"old\" (condition \"A.NetName == '/X'\") (constraint track_width (min 5mm)))
# (rule \"oldpair\" (condition \"A.NetName == '/P' || A.NetName == '/Q'\") (constraint skew (max 1mm)))
# (rule \"oldhole\" (constraint hole_to_hole (min 3mm)))
(rule \"wide\"
  (condition \"A.NetName == '/X'\")
  (constraint track_width (min 20mil)))
(rule \"pair\"
  (condition \"A.NetName == '/D_P' || A.NetName == '/D_N'\")
  (constraint diff_pair_gap (min 0.15mm) (opt 0.2mm)))
(rule \"holes\"
  (constraint hole_to_hole (min 300um)))
(rule \"gap\"
  (constraint clearance (min 8mil)))
";

    #[test]
    fn every_dru_reader_drops_comment_lines_and_reads_units() {
        let rules = crate::tools::routability::NetRules::from_project(None).with_dru(RULES);
        assert_eq!(rules.dru_width_for_tests("/X"), Some(0.508), "20 mil, not the commented 5 mm");
        assert_eq!(crate::tools::route_verdict::dru_groups(RULES), vec![["/D_N".to_string(), "/D_P".to_string()].into_iter().collect()], "the commented skew pair is not a group");
        assert_eq!(crate::tools::fanout::hole_to_hole_rules(RULES), vec![("holes".to_string(), None, 0.3)], "300 um, the commented 3 mm rule ignored");
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(board.with_extension("kicad_dru"), RULES).unwrap();
        let (clearance, from) = crate::tools::route_lock::clearance_max(&board);
        assert!((clearance - 0.2032).abs() < 1e-9, "8 mil: {clearance} {from:?}");
    }

    #[test]
    fn lengths_keep_their_unit() {
        assert_eq!(length_mm("0.3mm"), Some(0.3));
        assert!((length_mm("12mil").unwrap() - 0.3048).abs() < 1e-12);
        assert!((length_mm("0.01in").unwrap() - 0.254).abs() < 1e-12);
        assert!((length_mm("300um").unwrap() - 0.3).abs() < 1e-12);
        assert_eq!(length_mm("0.5"), Some(0.5));
        assert_eq!(length_mm("3furlong"), None);
        assert_eq!(length_mm("nanmm"), None);
    }

    #[test]
    fn comment_lines_hold_no_rule_and_unbalanced_comments_do_not_break_the_file() {
        let text = "(version 1)\n  # (rule \"old\" (constraint edge_clearance (min 5mm)))\n# unbalanced ((\n(rule \"e\"\n  (constraint edge_clearance (min 12mil)))\n";
        assert!((edge_clearance_mm(text).unwrap() - 0.3048).abs() < 1e-12);
        assert_eq!(edge_clearance_mm("(version 1)\n"), None);
        assert_eq!(edge_clearance_mm("(version 1)\n(rule \"x\" (constraint edge_clearance (min 1mm))"), None, "an unbalanced file is not read (KiCad refuses it)");
    }

    #[test]
    fn the_largest_edge_rule_wins_and_other_kinds_are_ignored() {
        let text = "(version 1)\n(rule \"a\" (condition \"A.Type == 'track'\") (constraint edge_clearance (min 0.3mm)))\n(rule \"b\" (constraint edge_clearance (min 0.5mm)) (constraint clearance (min 9mm)))\n";
        assert_eq!(edge_clearance_mm(text), Some(0.5));
        let tree = parse(text).unwrap();
        let m = minimums(&tree, "edge_clearance");
        assert_eq!(m[0], (0.3, "a", Some("A.Type == 'track'")));
        assert_eq!(minimums(&tree, "clearance"), vec![(9.0, "b", None)]);
    }
}
