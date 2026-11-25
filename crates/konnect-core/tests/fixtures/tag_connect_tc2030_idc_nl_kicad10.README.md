# tag_connect_tc2030_idc_nl_kicad10

`Connector:Tag-Connect_TC2030-IDC-NL_2x03_P1.27mm_Vertical` exactly as KiCad
10.0.8 installs it (`/usr/share/kicad/footprints/Connector.pretty/`), copied
unchanged on 2026-11-25 for Pass 30. It carries one footprint-embedded rule
area on F.Cu (vias, copper pour and footprints not allowed; tracks and pads
allowed): the pad-field keep-out that `update_pcb_from_schematic` used to drop
when it placed the part, so the served sync tests check that an added
footprint now carries it.
