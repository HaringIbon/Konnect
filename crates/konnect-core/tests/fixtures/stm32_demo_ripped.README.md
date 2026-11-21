# stm32_demo_ripped

The Tier 2 chained regression board (Pass 26, review H1): the benchmark
`stm32_demo` (4 layers: F.Cu / In1.Cu GND power plane / In2.Cu +3V3 power
plane / B.Cu) as the Tier 2 review's scenario B leaves it.

- `stm32_demo_ripped.kicad_pcb`: `boards/stm32_demo/stm32_demo.kicad_pcb`
  (md5 d8c59e14f897095f8130ec7e7b520de0) with every top-level `segment`,
  `arc` and `via` on GND or +3V3 removed (98 items), then zones refilled and
  saved by `kicad-cli pcb drc --refill-zones --save-board` (KiCad 10.0.8).
  The signal routing is kept (unlocked), so only a grouped export accepts it.
- `stm32_demo_ripped.dsn`: `pcbnew.ExportSpecctraDSN` of that board,
  unmodified. The fan-out the test adds changes only the board's wiring, not
  the network, classes or planes the export reads, so the test lowers this
  DSN with the fanned-out board as the snapshot.
- `stm32_demo_ripped.kicad_pro`, `stm32_demo_ripped.kicad_dru`,
  `stm32_demo_ripped.intent.json`: the board's project (net classes), custom
  rules (fab and intent widths) and design intent, unchanged.

# stm32_demo_split

The Pass 26 review's split-plane copy (`reviews/pass26-live-artefacts/split`):
`stm32_demo_ripped` fanned out as `fanout_to_plane` plans it (scenario B), plus
a rule area forbidding pour on In1.Cu at x = 130–131 mm, refilled and saved by
KiCad 10.0.8, so the GND plane is in two pieces.
`stm32_demo_split.drc.json` is kicad-cli's DRC of it (zones refilled): 6
unconnected items, the 5 open plane pads and one GND airwire between the
pieces. The project, rules and intent are `stm32_demo_ripped`'s (identical).
