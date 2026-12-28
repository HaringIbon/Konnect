//! `create_footprint`'s `pad_array`: the pads of a ball-grid package from its
//! rows, columns and pitch.
//!
//! Seen from above with A1 at the top left, as KiCad draws a footprint and as
//! makers draw the "top view, balls facing down" map: columns count to the
//! right from 1, rows go down through the JEDEC letters (I, O, Q, S, X and Z
//! are not used; after Y comes AA). The grid is centred on the origin.

use crate::mcp::protocol::CallToolResult;
use crate::tools::{invalid_arg, opt_str_list, require_f64};
use serde_json::{json, Value};
use std::collections::BTreeSet;

const ROW_LETTERS: &[u8] = b"ABCDEFGHJKLMNPRTUVWY";
/// One- and two-letter rows: more than any package has, and a bound on what
/// one call can ask for.
const MAX_SIDE: usize = 100;
/// Longest pitch or pad, mm: a guard against wrong units.
const MAX_LENGTH: f64 = 100.0;

/// The row name of 0-based `index`: A..Y, then AA, AB, ...
fn row_name(index: usize) -> String {
    let n = ROW_LETTERS.len();
    let last = ROW_LETTERS[index % n] as char;
    match index / n {
        0 => last.to_string(),
        lead => format!("{}{last}", ROW_LETTERS[lead - 1] as char),
    }
}

/// The 0-based `(row, column)` of a ball name such as `AB12`.
fn parse_ball(name: &str, rows: usize, columns: usize) -> Result<(usize, usize), String> {
    let name = name.trim().to_ascii_uppercase();
    let split = name
        .find(|c: char| c.is_ascii_digit())
        .ok_or_else(|| format!("'{name}' is not a ball name such as 'A1'"))?;
    let (letters, digits) = name.split_at(split);
    let row = (0..rows).find(|&r| row_name(r) == letters).ok_or_else(|| {
        format!(
            "'{name}' has no row '{letters}': the {rows} rows run A to {} without I, O, Q, S, X and Z",
            row_name(rows - 1)
        )
    })?;
    match digits.parse::<usize>() {
        Ok(column) if (1..=columns).contains(&column) => Ok((row, column - 1)),
        _ => Err(format!("'{name}' is outside columns 1 to {columns}")),
    }
}

/// The balls a list names. An entry is one ball (`"A1"`) or the rectangle
/// between two corners (`"C3:F6"`).
fn parse_balls(
    entries: &[String],
    field: &str,
    rows: usize,
    columns: usize,
) -> Result<BTreeSet<(usize, usize)>, CallToolResult> {
    let mut out = BTreeSet::new();
    for entry in entries {
        let (from, to) = entry.split_once(':').unwrap_or((entry, entry));
        let corner =
            |name| parse_ball(name, rows, columns).map_err(|e| invalid_arg(field, &e));
        let ((r1, c1), (r2, c2)) = (corner(from)?, corner(to)?);
        for r in r1.min(r2)..=r1.max(r2) {
            for c in c1.min(c2)..=c1.max(c2) {
                // A ball named twice is a slip in a list copied from a
                // datasheet, and the count would hide it.
                if !out.insert((r, c)) {
                    let ball = format!("{}{}", row_name(r), c + 1);
                    return Err(invalid_arg(field, &format!("names ball {ball} twice")));
                }
            }
        }
    }
    Ok(out)
}

/// The array's pads as `pads` items, row by row.
pub(crate) fn expand(array: &Value) -> Result<Vec<Value>, CallToolResult> {
    if !array.is_object() {
        return Err(invalid_arg("pad_array", "must be an object"));
    }
    let side = |key: &str| match array[key].as_u64() {
        Some(n) if (1..=MAX_SIDE as u64).contains(&n) => Ok(n as usize),
        _ => Err(invalid_arg(
            &format!("pad_array.{key}"),
            &format!("must be a whole number from 1 to {MAX_SIDE}"),
        )),
    };
    let length = |key: &str| {
        let field = format!("pad_array.{key}");
        match require_f64(array, key) {
            Ok(v) if v > 0.0 && v <= MAX_LENGTH => Ok(v),
            _ => Err(invalid_arg(&field, "must be a number above 0 and at most 100 mm")),
        }
    };
    let (rows, columns) = (side("rows")?, side("columns")?);
    let pitch = length("pitch")?;
    let pitch_y = if array["pitch_y"].is_null() {
        pitch
    } else {
        length("pitch_y")?
    };
    let diameter = length("pad_diameter")?;
    if diameter >= pitch.min(pitch_y) {
        return Err(invalid_arg(
            "pad_array.pad_diameter",
            "must be smaller than the pitch, or neighbouring pads touch",
        ));
    }

    let balls = opt_str_list(array, "balls")
        .map_err(|_| invalid_arg("pad_array.balls", "must be a list of ball names"))?;
    let missing = opt_str_list(array, "missing")
        .map_err(|_| invalid_arg("pad_array.missing", "must be a list of ball names"))?;
    let present: BTreeSet<(usize, usize)> = match (balls, missing) {
        (Some(_), Some(_)) => {
            return Err(invalid_arg(
                "pad_array.missing",
                "give 'balls' (those present) or 'missing' (those left out), not both",
            ))
        }
        (Some(list), None) => parse_balls(&list, "pad_array.balls", rows, columns)?,
        (None, list) => {
            let gone = parse_balls(
                &list.unwrap_or_default(),
                "pad_array.missing",
                rows,
                columns,
            )?;
            (0..rows)
                .flat_map(|r| (0..columns).map(move |c| (r, c)))
                .filter(|ball| !gone.contains(ball))
                .collect()
        }
    };
    if present.is_empty() {
        return Err(invalid_arg("pad_array", "leaves no balls"));
    }
    if !array["expected_count"].is_null()
        && array["expected_count"].as_u64() != Some(present.len() as u64)
    {
        return Err(invalid_arg(
            "pad_array.expected_count",
            &format!(
                "is {}, but the array has {} balls; check it against the datasheet's ball map",
                array["expected_count"],
                present.len()
            ),
        ));
    }

    let round = konnect_sexp::geometry::round6;
    Ok(present
        .into_iter()
        .map(|(r, c)| {
            json!({
                "number": format!("{}{}", row_name(r), c + 1),
                "type": "smd",
                "shape": "circle",
                "x": round((c as f64 - (columns - 1) as f64 / 2.0) * pitch),
                "y": round((r as f64 - (rows - 1) as f64 / 2.0) * pitch_y),
                "width": diameter,
                "height": diameter
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused_field(array: Value) -> String {
        let error = expand(&array).expect_err("must be refused");
        let crate::mcp::protocol::ToolContent::Text { text } = &error.content[0] else {
            panic!("text expected");
        };
        serde_json::from_str::<Value>(text).unwrap()["error"]["field"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn rows_follow_the_jedec_letters() {
        let names: Vec<String> = (0..29).map(row_name).collect();
        assert_eq!(
            names.join(" "),
            "A B C D E F G H J K L M N P R T U V W Y AA AB AC AD AE AF AG AH AJ"
        );
    }

    #[test]
    fn a_grid_is_centred_with_a1_at_the_top_left() {
        let pads = expand(&json!({"rows": 2, "columns": 3, "pitch": 0.8, "pitch_y": 0.65, "pad_diameter": 0.35})).unwrap();
        let at: Vec<_> = pads
            .iter()
            .map(|p| {
                (
                    p["number"].as_str().unwrap(),
                    p["x"].as_f64().unwrap(),
                    p["y"].as_f64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            at,
            [
                ("A1", -0.8, -0.325),
                ("A2", 0.0, -0.325),
                ("A3", 0.8, -0.325),
                ("B1", -0.8, 0.325),
                ("B2", 0.0, 0.325),
                ("B3", 0.8, 0.325)
            ]
        );
    }

    #[test]
    fn missing_and_present_lists_describe_the_same_package() {
        let base = json!({"rows": 4, "columns": 4, "pitch": 0.5, "pad_diameter": 0.25, "expected_count": 12});
        let with = |key: &str, list: Value| {
            let mut array = base.clone();
            array[key] = list;
            expand(&array).unwrap()
        };
        assert_eq!(
            with("missing", json!(["B2:C3"])),
            with("balls", json!(["A1:A4", "D1:D4", "B1", "c1", "B4", "C4"]))
        );
    }

    #[test]
    fn a_list_that_does_not_fit_the_package_is_refused() {
        for (key, value, field) in [
            ("missing", json!(["I1"]), "pad_array.missing"),
            ("missing", json!(["A5"]), "pad_array.missing"),
            ("missing", json!(["A0"]), "pad_array.missing"),
            ("balls", json!(["A1", "A1:A2"]), "pad_array.balls"),
            ("balls", json!([]), "pad_array"),
            ("balls", json!([7]), "pad_array.balls"),
            ("expected_count", json!(15), "pad_array.expected_count"),
            ("pad_diameter", json!(0.5), "pad_array.pad_diameter"),
            ("pitch", json!(0), "pad_array.pitch"),
            ("pitch", json!(1e308), "pad_array.pitch"),
            ("rows", json!(0), "pad_array.rows"),
        ] {
            let mut array = json!({"rows": 4, "columns": 4, "pitch": 0.5, "pad_diameter": 0.25});
            array[key] = value;
            assert_eq!(refused_field(array.clone()), field, "{array}");
        }
    }
}
