# stm32_nrf_module_before_routing

The Pass 32 fan-out and placement regression board: `boards/stm32_nrf_module`
(4 layers: F.Cu / In1.Cu GND / In2.Cu +3V3 / B.Cu, JLC04161H-7628) as its
clean rebuild left it before routing, the `before-routing` checkpoint
`20261125-192139-before-routing` (md5 of the board in the header of the
Pass 32 report), unchanged: placed, planes poured and filled, no tracks.

- `.kicad_pcb`, `.kicad_pro`, `.kicad_dru`, `.intent.json`: the checkpoint's
  board and sidecars, byte for byte. The intent's swap-group `pin_data`
  paths are relative to `boards/stm32_nrf_module` and do not resolve here;
  only the fan-out and the tie planner read this fixture.

Used by: the U1.9 dog-leg site (board-run #5: `route_path` accepted a via at
(109.05, 118.72) through (109.25, 119.15) with 0 new DRC errors while the
fan-out said `no_site`), and the tie planner's via-room test (#3).
