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

/// Which top-level field numbers of a message the vendored proto declares:
/// every number up to `up_to`, and the listed ones above it.
#[derive(Debug, Clone, Copy)]
pub struct KnownFields {
    pub up_to: u32,
    pub also: &'static [u32],
}

impl KnownFields {
    pub const fn up_to(up_to: u32) -> Self {
        Self { up_to, also: &[] }
    }
    fn knows(&self, number: u32) -> bool {
        number <= self.up_to || self.also.contains(&number)
    }
}

/// The fields of `kiapi.board.types.Pad` in the vendored proto: 1 to 13 and
/// `fab_property` (16, declared for Fable review G-H1). `teardrop` (14) and
/// `zone_layer_overrides` (15) are still unknown and carried as bytes.
pub const PAD_KNOWN_FIELDS: KnownFields = KnownFields { up_to: 13, also: &[16] };
/// The fields of `kiapi.board.types.FootprintInstance` in the vendored proto.
pub const FOOTPRINT_INSTANCE_KNOWN_FIELDS: KnownFields = KnownFields::up_to(17);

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
        let skip = match tag & 7 {
            0 => {
                varint(bytes, &mut at)?;
                0
            }
            1 => 8,
            // A length from the wire is untrusted: it may be near u64::MAX,
            // so it is never added unchecked (review A-8).
            2 => usize::try_from(varint(bytes, &mut at)?).unwrap_or(usize::MAX),
            5 => 4,
            other => bail!("unsupported wire type {other} in field {number}"),
        };
        at = match at.checked_add(skip) {
            Some(end) if end <= bytes.len() => end,
            _ => bail!("field {number} runs past the end of the message"),
        };
        out.push((number, start..at));
    }
    Ok(out)
}

/// `reencoded` (the message after prost re-encoded it) followed by every field
/// of `original` whose number is above `max_known`, byte for byte. Those are
/// the fields prost could not see, so they cannot have changed.
pub fn carry_unknown_fields(original: &[u8], mut reencoded: Vec<u8>, known: KnownFields) -> Result<Vec<u8>> {
    for (number, range) in fields(original)? {
        if !known.knows(number) {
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

    /// Field 15 (KiCad 10.0.7+ `zone_layer_overrides`), which the vendored
    /// proto does not declare: one length-delimited entry of two bytes.
    const UNKNOWN_15: [u8; 4] = [0x7a, 0x02, 0x08, 0x03];
    /// Field 16 (`fab_property`) as KiCad sends it: varint 6 (`PFP_HEATSINK`).
    const FAB_HEATSINK: [u8; 3] = [0x80, 0x01, 0x06];

    fn pad_with_fab_property() -> Vec<u8> {
        let mut bytes = board::Pad { number: "EP".into(), ..Default::default() }.encode_to_vec();
        bytes.extend_from_slice(&UNKNOWN_15);
        bytes.extend_from_slice(&FAB_HEATSINK);
        bytes
    }

    /// Review A-8: a length-delimited field whose length is near u64::MAX
    /// is an error, not an overflow panic (debug) or a wrapped offset that a
    /// later slice panics on (release).
    #[test]
    fn a_huge_field_length_is_an_error_not_a_panic() {
        // field 20, wire type 2, length u64::MAX
        let bytes = [0xa2u8, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        let outcome = std::panic::catch_unwind(|| carry_unknown_fields(&bytes, Vec::new(), KnownFields::up_to(17)));
        assert!(matches!(outcome, Ok(Err(_))), "a malformed length must be an error, not a panic");
        // usize::MAX - 1 after a two-byte tag and a ten-byte varint.
        let mut near = vec![0xa2u8, 0x01];
        let mut v = (usize::MAX - 1) as u64;
        while v >= 0x80 {
            near.push((v as u8) | 0x80);
            v >>= 7;
        }
        near.push(v as u8);
        assert!(std::panic::catch_unwind(|| fields(&near)).is_ok_and(|r| r.is_err()));
        // A truncated fixed64 is refused too.
        assert!(fields(&[0x09, 0x01, 0x02]).is_err());
        // A well-formed message still splits.
        let ok = [0x08u8, 0x01, 0x12, 0x02, b'h', b'i'];
        assert_eq!(fields(&ok).unwrap(), vec![(1, 0..2), (2, 2..6)]);
    }

    #[test]
    fn prost_drops_a_field_the_vendored_proto_lacks_and_the_carry_keeps_it() {
        let original = pad_with_fab_property();
        let mut pad = board::Pad::decode(original.as_slice()).unwrap();
        pad.net = Some(board::Net { code: None, name: "GND".into() });
        let reencoded = pad.encode_to_vec();
        assert!(!reencoded.windows(4).any(|w| w == UNKNOWN_15), "prost loses field 15");
        assert_eq!(pad.fab_property, board::PadFabricationProperty::PfpHeatsink as i32, "field 16 is declared now");
        let carried = carry_unknown_fields(&original, reencoded, PAD_KNOWN_FIELDS).unwrap();
        assert!(carried.windows(4).any(|w| w == UNKNOWN_15), "the carry keeps it");
        // A declared field is re-encoded by prost, never carried a second time.
        assert_eq!(fields(&carried).unwrap().iter().filter(|(n, _)| *n == 16).count(), 1);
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
        // The Pad's highest declared field is one of the listed extras.
        assert_eq!(max("Pad"), *PAD_KNOWN_FIELDS.also.iter().max().unwrap());
        assert!(proto.contains("kiapi.common.types.KIID parent = 13;"));
        assert_eq!(max("FootprintInstance"), FOOTPRINT_INSTANCE_KNOWN_FIELDS.up_to);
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
        assert!(carry_unknown_fields(&[0x0a, 0x05, 0x01], Vec::new(), KnownFields::up_to(1)).is_err());
    }
}
