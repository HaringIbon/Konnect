//! Byte-level protobuf helpers for round-tripping KiCad messages that carry
//! fields the vendored `.proto` files do not know (Pass 30).
//!
//! prost keeps no unknown fields: a message decoded and re-encoded with an
//! older schema loses every field the schema lacks. The vendored
//! `board_types.proto` predates KiCad 10.0.7, so a `Pad` re-sent through
//! `UpdateItems` lost its `teardrop`, `zone_layer_overrides` and
//! `fab_property` (14–16), and a `FootprintInstance` its `embedded_files`,
//! `variants` and `symbol_units` (18, 20, 21). KiCad 10.0.8's
//! `PAD::Deserialize` sets the fab property unconditionally, so a heatsink or
//! test-point pad came back as a plain one (docdb `kicad-10-0-8-pad`,
//! `kicad-10-0-8-board-types-proto`).
//!
//! Protobuf allows fields in any order, and a parser merges repeated
//! occurrences of a field ("Last One Wins", docdb `protobuf-encoding-guide`),
//! which the two helpers below rely on.

use anyhow::{bail, Result};

/// The highest field number of `kiapi.board.types.Pad` in the vendored proto.
pub const PAD_MAX_KNOWN_FIELD: u32 = 13;
/// The highest field number of `kiapi.board.types.FootprintInstance` in the
/// vendored proto.
pub const FOOTPRINT_INSTANCE_MAX_KNOWN_FIELD: u32 = 17;

fn varint(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let Some(&byte) = bytes.get(*at) else {
            bail!("truncated varint");
        };
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    bail!("varint too long")
}

/// Every top-level field of an encoded message: its number and its byte
/// range, tag included.
pub fn fields(bytes: &[u8]) -> Result<Vec<(u32, std::ops::Range<usize>)>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        let start = at;
        let tag = varint(bytes, &mut at)?;
        let number = u32::try_from(tag >> 3)?;
        match tag & 7 {
            0 => {
                varint(bytes, &mut at)?;
            }
            1 => at += 8,
            2 => {
                let len = usize::try_from(varint(bytes, &mut at)?)?;
                at += len;
            }
            5 => at += 4,
            other => bail!("unsupported wire type {other} in field {number}"),
        }
        if at > bytes.len() {
            bail!("field {number} runs past the end of the message");
        }
        out.push((number, start..at));
    }
    Ok(out)
}

/// `reencoded` (the message after prost re-encoded it) followed by every field
/// of `original` whose number is above `max_known`, byte for byte. Those are
/// the fields prost could not see, so they cannot have changed.
pub fn carry_unknown_fields(original: &[u8], mut reencoded: Vec<u8>, max_known: u32) -> Result<Vec<u8>> {
    for (number, range) in fields(original)? {
        if number > max_known {
            reencoded.extend_from_slice(&original[range]);
        }
    }
    Ok(reencoded)
}

/// `original` with `patch` merged into it, without decoding `original`: the
/// patch's set fields win and nested messages merge, as protobuf defines for
/// concatenated messages. Only use it to set non-default values (proto3 does
/// not encode a default, so a patch cannot clear a field).
pub fn merge_patch(original: &[u8], patch: &impl prost::Message) -> Vec<u8> {
    let mut out = original.to_vec();
    patch.encode(&mut out).expect("encoding into a Vec cannot fail");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gen::kiapi::board::types as board;
    use prost::Message;

    /// Field 16 (KiCad 10.0.7+ `fab_property`) as KiCad sends it: varint 6
    /// (`PFP_HEATSINK`).
    const FAB_HEATSINK: [u8; 3] = [0x80, 0x01, 0x06];

    fn pad_with_fab_property() -> Vec<u8> {
        let mut bytes = board::Pad { number: "EP".into(), ..Default::default() }.encode_to_vec();
        bytes.extend_from_slice(&FAB_HEATSINK);
        bytes
    }

    #[test]
    fn prost_drops_a_field_the_vendored_proto_lacks_and_the_carry_keeps_it() {
        let original = pad_with_fab_property();
        let mut pad = board::Pad::decode(original.as_slice()).unwrap();
        pad.net = Some(board::Net { code: None, name: "GND".into() });
        let reencoded = pad.encode_to_vec();
        assert!(!reencoded.windows(3).any(|w| w == FAB_HEATSINK), "prost loses field 16");
        let carried = carry_unknown_fields(&original, reencoded, PAD_MAX_KNOWN_FIELD).unwrap();
        assert!(carried.windows(3).any(|w| w == FAB_HEATSINK), "the carry keeps it");
        let back = board::Pad::decode(carried.as_slice()).unwrap();
        assert_eq!(back.net.unwrap().name, "GND");
        assert_eq!(back.number, "EP");
        // Known fields are never duplicated.
        assert_eq!(fields(&carried).unwrap().iter().filter(|(n, _)| *n == 3).count(), 1);
    }

    #[test]
    fn the_max_known_constants_match_the_vendored_proto() {
        let proto = include_str!("../proto/board/board_types.proto");
        let max = |message: &str| -> u32 {
            let start = proto.find(&format!("\nmessage {message}\n")).expect("message present");
            let body = &proto[start..];
            let end = body.find("\n}").unwrap();
            body[..end]
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .filter_map(|l| l.split('=').nth(1))
                .filter_map(|n| n.trim().trim_end_matches(';').trim().parse::<u32>().ok())
                .max()
                .unwrap()
        };
        assert_eq!(max("Pad"), PAD_MAX_KNOWN_FIELD);
        assert_eq!(max("FootprintInstance"), FOOTPRINT_INSTANCE_MAX_KNOWN_FIELD);
    }

    #[test]
    fn a_merge_patch_sets_the_zone_net_and_keeps_fields_the_proto_lacks() {
        // A captured KiCad 10 copper zone, plus CopperZoneSettings field 11
        // (corner_smoothing, 10.0.7+) appended inside field 6 as KiCad sends it.
        let zone = board::Zone {
            name: "GND plane".into(),
            settings: Some(board::zone::Settings::CopperSettings(board::CopperZoneSettings {
                net: Some(board::Net { code: None, name: "GND".into() }),
                min_island_area: 7,
                ..Default::default()
            })),
            ..Default::default()
        };
        let encoded = zone.encode_to_vec();
        let mut original = Vec::new();
        for (number, range) in fields(&encoded).unwrap() {
            if number == 6 {
                let Some(board::zone::Settings::CopperSettings(copper)) = zone.settings.clone() else { unreachable!() };
                let mut body = copper.encode_to_vec();
                body.extend_from_slice(&[0x58, 0x03]); // field 11 = ZCSM_FILLET
                original.push(0x32);
                prost::encoding::encode_varint(body.len() as u64, &mut original);
                original.extend_from_slice(&body);
            } else {
                original.extend_from_slice(&encoded[range]);
            }
        }
        let patch = board::Zone {
            settings: Some(board::zone::Settings::CopperSettings(board::CopperZoneSettings {
                net: Some(board::Net { code: None, name: "+3V3".into() }),
                ..Default::default()
            })),
            ..Default::default()
        };
        let merged = merge_patch(&original, &patch);
        let back = board::Zone::decode(merged.as_slice()).unwrap();
        let Some(board::zone::Settings::CopperSettings(copper)) = back.settings else { panic!() };
        assert_eq!(copper.net.unwrap().name, "+3V3");
        assert_eq!(copper.min_island_area, 7, "the original's settings survive the merge");
        assert_eq!(back.name, "GND plane");
        assert!(merged.windows(2).any(|w| w == [0x58, 0x03]), "the unknown nested field is still on the wire");
    }

    #[test]
    fn a_malformed_message_is_an_error_not_a_silent_drop() {
        assert!(carry_unknown_fields(&[0x0a, 0x05, 0x01], Vec::new(), 1).is_err());
    }
}
