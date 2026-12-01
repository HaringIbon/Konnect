# module_20261125_job

The module board's whole-board Freerouting job from the board run on Konnect
f443ecc (Pass 30), with Freerouting's automatic neck-down still on:
`job.dsn` (Konnect's export) and `job.ses` (Freerouting 2.3.0's session).
Copied unchanged from the kicad project repository at commit 05500b3
(`boards/stm32_nrf_module/route/all/job.{dsn,ses}`, 2026-11-25; byte-identical
to the same files at 0df8f84, and to the fixture of the same name Pass 33 adds).

The session necks /NRF_SWDCLK (and others) to 3/4 of its 0.2 mm class width
(0.15 mm). Pass 31 (09127e2) turned Freerouting's neck-downs off
(agreed 2026-11-28 row 5 (b)), so later board runs no longer produce such a
session; this copy keeps `necked_wires` tested on a real necked job.
