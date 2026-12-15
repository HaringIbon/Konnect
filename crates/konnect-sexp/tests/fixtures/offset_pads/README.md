# offset_pads

Stock KiCad 10.0.8 footprints whose pads have a shape offset
(`(drill … (offset x y))`), placed and saved by KiCad's own `pcbnew` Python
module, with KiCad's answer for every copper pad. Used by
`tests/pad_geometry.rs` (review F-PAD1 / C-M2).

- `offset_pads.kicad_pcb`: `TO-92_HandSolder` (through-hole, offset (0, ±0.4))
  as Q1 (0°), Q2 (90°), Q3 (30°); `RaspberryPi_Pico_SMD` (SMD castellations
  with offset (-0.8, 0) or (0.8, 0) and pad angles 90/270) as U1 (0°) and
  U2 (-90°). Footprints from `/usr/share/kicad/footprints` (package
  kicad-footprints 10.0.8).
- `offset_pads.kicad10.json`: per copper pad, `pos` (`PAD::GetPosition`),
  `shape_pos` (`PAD::ShapePos`), `bbox` of `GetEffectivePolygon(layer,
  ERROR_INSIDE)` and `hole` (`GetEffectiveHoleShape`: segment ends and radius),
  all in mm.
- `oracle.py`: the script that made both (`python3 oracle.py
  offset_pads.kicad_pcb offset_pads.kicad10.json`).

KiCad source: `pcbnew/pad.cpp` 10.0.8, `PAD::ShapePos` (copper at position +
rotated offset) and `BuildEffectiveShapes` (hole at the position); stored in
the project doc database as `kicad-10-0-8-pad`.
