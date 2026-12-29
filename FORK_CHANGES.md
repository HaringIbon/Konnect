# Fork changes

Three passes so far:
1. The safe-write fixes (below).
2. The simple tool fixes found by the proof-of-concept boards ([Pass 2](#pass-2-simple-tool-fixes)).
3. Freerouting export through KiCad's own exporter, including 4-layer boards with inner planes ([Pass 3](#pass-3-freerouting-export-through-kicads-exporter)).

## Pass 1: safe-write fixes

This fork (`HaringIbon/Konnect`; branches `main` and `dev`, formerly `safe-writes`) is based on the final
upstream `mixelpixx/Konnect` `main` (`676efce`, v0.13.0 + 62 commits). Upstream
was archived on 2026-11-02 and development moved to the closed-source
Konnect-EDA.

**Scope:** only the open bugs where a tool can lose or corrupt a user's
design file, with the smallest change that fixes each one. Where an upstream
PR already existed (CI green, unmerged at archive time), it was merged as is
after review. Two issues had no PR, so the fixes were written here.

## Summary by tool

The served MCP surface did not change in that pass: no tool was added or
removed, and every `inputSchema` is byte-identical to upstream `main`. Only behaviour on the
unsafe paths changed, plus 4 tool descriptions.

| Tool | Issue(s) | What changed | Path affected |
|---|---|---|---|
| `set_board_size` | #845 | File write is revision-checked. A board changed between read and write returns `conflict` and is not overwritten. | File fallback (no live KiCad) |
| `add_layer` | #845 | Same as above | Always file |
| `add_board_outline` | #845 | Same as above | File fallback |
| `delete_graphics` | #845 | Same as above | File fallback |
| `add_board_text` | #845, #844, #849 | Revision-checked write. Unknown layer refused (`invalid_argument`). A layer alias (`F.Silkscreen`, `In01.Cu`, …) is written and reported under KiCad's canonical name (`F.SilkS`, `In1.Cu`). | Validation on both paths; revision check on file fallback |
| `import_svg_logo` | #845, #844, #849 | Same as `add_board_text` | Same as above |
| `add_zone` | #845, #844, #849 | Same as `add_board_text` | Same as above |
| `add_copper_pour` | #845, #844, #849 | Same as `add_board_text` (shares `add_zone_impl`) | Same as above |
| `rename_project` | #851 | Every file is read before any rename. Reference rewrites commit as one journaled transaction that only replaces files still holding what was read. A conflict rolls the renames back and returns `conflict` naming the file. Also refuses up front if KiCad holds any of the files. | Always |
| `set_design_rules` | #804, #964 | Refuses while `~<project>.kicad_pro.lck` exists (Eeschema / project manager / pcbnew). `.kicad_pro` write is revision-checked. **Description changed.** | Always |
| `set_predefined_sizes` | #804, #964 | Same as above. **Description changed.** | Always |
| `create_netclass` | #804, #964 | Same as above. **Description changed.** | Always |
| `assign_net_to_class` | #804, #964 | Same as above. **Description changed.** | Always |

### Error responses callers may now see

| `error.kind` | `reason` / meaning | Tools |
|---|---|---|
| `conflict` | The file changed after Konnect read it, so nothing was written. `paths` names the file. Retry. | the #845 board writers, `rename_project`, the four `.kicad_pro` writers |
| `mutation_outcome_uncertain` | The write happened, but reading it back did not show the edit (another program saved over it). Inspect before retrying. | the #845 board writers, `rename_project`, the four `.kicad_pro` writers |
| `unsafe_file_fallback` | `kicad_project_lock_present` / `kicad_project_lock_unreadable`: a KiCad program holds the project | the four `.kicad_pro` writers |
| `invalid_argument` (`field: layer`) | Not a KiCad board layer | `add_board_text`, `import_svg_logo`, `add_zone`, `add_copper_pour` |

Successful responses are unchanged, except that `layer` now echoes the
canonical name when an alias was passed (#849).

## Commits

| Commit | Source | Issue | Production change |
|---|---|---|---|
| `8f101cd` (merged in `f28a20b`) | upstream PR #852 | #845 | `pcb_board.rs`: new `write_board_edits` / `board_write_outcome` (compare under the writer lock with `transact_atomic`). 7 handlers switch from `read_to_string` + `write_atomic` to `read_consistent` + `write_board_edits`. |
| `c2d0908` (merged in `1f73ac1`) | upstream PR #850 | #844 (prerequisite of #849) | `pcb_board.rs`: new `board_layer_arg`, which validates the layer before either path runs |
| `6c3b191` (merged in `dba4dc9`) | upstream PR #868 | #851 | `project.rs`: `handle_rename_project` restructured (read, then rename, then one transaction, with rollback). `konnect-sexp`: new `try_commit_file_transaction` and `TransactionFailure`, which report whether a journal was written. |
| `4677626` (merged in `38ce521`) | upstream PR #817 | #804 | `writer.rs`: `kicad_project_lock_path`. `live_board.rs`: `project_lock`. `pcb_board.rs`: `refuse_if_project_locked_by_kicad`, called by the 4 project writers. 4 descriptions updated. |
| `44003bf` | **this fork** | #964 | `pcb_board.rs`: new `write_project_if_unchanged`. `verification.rs`: `set_design_rules` and `set_predefined_sizes` use it; `load_sibling_project` also returns the raw text. `pcb_routing.rs`: `save_project_settings` takes the text it read and returns a conflict result; `load_project_settings` also returns the raw text. |
| `74844f1` | **this fork** | #849 | `pcb_board.rs`: `board_layer_arg` returns `layer_name(try_layer_from_name(..))` instead of the caller's string (+11/−4 lines). |

The only merge conflicts were additive entries in `docs/API_MIGRATIONS.md`,
and all of them were kept. Each fix has its own entry there.

## Verification

**Automated:** `cargo clippy --workspace --all-targets -D warnings` is clean.
`cargo test --workspace` passes 2426 tests. The one failure,
`conformance_test::pin_anchored_labels_match_eeschema_orientation`, also fails
on unmodified upstream `main` in this environment, because it sweeps KiCad's
demo projects and `kicad-demos` is not installed. New regression tests:

- #964: `project_file_writer_tests::each_writer_refuses_a_project_file_changed_between_read_and_write`
  runs a served `tools/call` for all 4 writers with a concurrent rewrite injected between read and
  write. If the comparison is neutered, the test fails.
- #849: `board_layer_arg_tests::an_alias_is_returned_as_kicads_canonical_name`
- #845, #851, #804, #844 come with the tests from their upstream PRs.

**Live, against KiCad 10.0.8 on Linux** (proof-of-concept project in
`~/Projects/kicad/poc`):

- #804: with only Eeschema open, all 4 `.kicad_pro` writers refused with
  `kicad_project_lock_present` and left the file byte-identical.
- #849: with KiCad closed, `add_board_text(layer="F.Silkscreen")` used the file
  fallback, wrote `F.SilkS`, and `kicad-cli` loads the board. Control: the same
  board with `F.Silkscreen` written verbatim, which is what the old code did,
  fails with "Failed to load board: One or more items were found on undefined
  layers".
- #964: with KiCad closed, all 4 project writers succeed, and DRC afterwards
  shows 0 errors and 0 unconnected items.
- #851: `rename_project` on a copy produced the same ERC, DRC and
  schematic-parity results as the original, so no symbols were de-annotated.

## Known issues seen in the proof of concept, deliberately not fixed

These are out of scope for the minimal-change goal. None of them loses data.

- #788 / #789: `update_pcb_from_schematic` doesn't copy `Description` (and other
  fields) onto footprints, so DRC reports `footprint_symbol_field_mismatch`
  warnings plus a `lib_footprint_mismatch` warning.
- #465 (upstream PR #919): `export_pdf` with no `layers` fails ("At least one
  layer must be specified"). Workaround: pass `layers`.
- #790: the Specctra/Freerouting export refuses roundrect pads, which KiCad's
  stock 0805 footprints use, so the proof of concept routes with
  `route_pad_to_pad` / `route_trace`.
- #747: schematic tool responses report float noise (`78.74000000000001`).

## Pass 2: simple tool fixes

Found while building the 4-layer proof-of-concept board (`poc/mcu_board`) and
confirmed by an independent review. Each one is small and local. None of them
was on the upstream tracker except #784.

| Tool | What was wrong | What changed | Schema |
|---|---|---|---|
| `estimate_cost` | Every KiCad-saved board measured 0 × 0 mm. The text scan cut each `(gr_line` block at its first `)\n`, which comes before the `(layer "Edge.Cuts")` line. | Uses the parsed tree and the existing `board_outline_bbox` (lines, arcs, rects, polys), rounded to the micron. | unchanged |
| `audit_power_rails` | Any net starting with `VBUS`/`VCC`/`3V3`/… was audited as a rail, so `VBUS_SENSE` failed with "no decoupling". | A name with a signal suffix (`_SENSE`, `_EN`, `_PG`, `_DET`, `_FB`, `_OK`, `_FAULT`, …) is not a rail. | unchanged |
| `create_project` | The new board used pre-KiCad-9 layer ids (B.Cu = 31) under a KiCad 10 header; KiCad renumbered it on first save. | Writes the KiCad 10 ids, in the order KiCad 10 saves them. | unchanged |
| `add_layer` | Picked the first free id, which only matched legacy numbering: on a KiCad 10 board, adding `In2.Cu` alone took In1's id, and ids past In4 landed on technical-layer ids. Adding an existing layer duplicated it. | `In<n>.Cu` gets its canonical id (`2n+2`, or `n` on a legacy board). An existing layer, or an occupied id, is refused. | unchanged |
| `update_footprints_from_library` | Refused `(unlocked yes)` on a property or user text. Stock KiCad 10 libraries put it on Datasheet/Description: it was the refusal reason for 2,787 stock footprints, including SOT-223. | Accepted. On a property, it maps to the `BoardText` lock state (`yes` → `LS_UNLOCKED`, `no` → `LS_LOCKED`). On user text, `yes` is what the rebuild already sends, and `no` is still refused. | unchanged |
| `place_component`, `add_mounting_hole`, `duplicate_component` | Over IPC, the placed footprint got none of the library's `(attr …)` flags, description or 3D model (only the sync applied them, #789). Mounting holes landed in the CPL but not the BOM, so `export_manufacturing_package` reported INCOMPLETE. | Same library readers as the sync (`library_footprint::LibraryExtras`), applied to the built item before it is sent. The file fallback already copied the library text and is unchanged. | unchanged |
| `apply_template` | The description said it wires components; it only places them. Its `connections_to_wire` named template parts (`R1.2`, `D1.A`, `U.VIN`) instead of the references placed (R8, D8) (#784). | Description corrected. `from`/`to`/`via` are rewritten to the placed references. | **description changed** |
| `add_via` | Through vias only (F.Cu → B.Cu hardcoded), although KiCad 10's API takes blind, buried and micro vias. | Optional `start_layer`, `end_layer` and `via_type` (`through`/`blind`/`buried`/`micro`, inferred from the span when omitted). A type that contradicts the span is refused. The default call is unchanged. | **3 optional properties added** |

New internal API: `KiCadIpcClient::place_footprint_item` (place a pre-built
item; `place_footprint` now calls it), `builders::build_via_span`
(`build_via` calls it), and `library_footprint::LibraryExtras`.

### Measurements

- `update_footprints_from_library` parser over all 15,468 footprints in
  KiCad 10.0.8's library: 9,666 accepted before, 12,387 after. The remaining
  3,081 refusals are other clauses: pad `property` (fab properties, 1,069),
  `point` (617), custom pad shapes (459), footprint `solder_mask_margin`
  (252), `zone_connect`, zones, `justify`. Those need real mapping work and
  are not in this pass.
- The review's figure of 22% refused "for the `(unlocked)` clause" was about
  right for the total (37.5% before), but `(unlocked)` was the first refusal
  reason for only 2,787 of the 5,802. Fixing it accepted 2,721 of them; the
  other 66 hit a second unsupported clause.

### Verification

**Automated:**
- `cargo clippy --workspace --all-targets -D warnings` is clean.
- New tests:
  - `manufacturing::board_dimension_tests`
  - `design_review::power_net_name_tests`
  - `project::tests::blank_kicad_pcb_uses_kicad_10_layer_ids`
  - `pcb_board::add_layer_id_tests`
  - `pcb_footprint_update::tests::parser_accepts_the_unlocked_clause_as_the_field_lock_state`
  - `library_footprint::tests::extras_land_on_the_built_item`
  - `pcb_routing::via_span_tests`
  - the `apply_template` remapping assertions in `templates::tests`
- Three upstream tests used `(unlocked yes)` as their example of an unsupported clause. They now use the malformed `(unlocked maybe)`, so they still exercise the refusal path.

**Live, against KiCad 10.0.8** (`poc/simple_fixes_check.py`, on `poc/fixcheck`, a fresh copy of the 4-layer board): 21/21 checks pass.
- KiCad closed:
  - `create_project` + `add_layer` give ids 2/4/6, and pcbnew loads the board as 4 copper layers.
  - `apply_template` returns R8/D8.
  - `estimate_cost` measures 50 × 40 mm.
  - `audit_power_rails` no longer flags `VBUS_SENSE`.
- pcbnew live:
  - `update_footprints_from_library` plans U10 (SOT-223).
  - H1–H4 re-placed with `add_mounting_hole` are saved with `(attr exclude_from_pos_files exclude_from_bom)`, and so are TP90/TP91 from `place_component`/`duplicate_component`.
  - `export_manufacturing_package` (jlcpcb) is now `complete: true`.
  - Blind (F.Cu→In1.Cu), buried (In1.Cu→In2.Cu) and micro vias are saved as `(via blind|buried|micro … (layers …))`. A contradicting `via_type` is refused.
  - DRC accepts the new via types. The only errors were hole clearance to H1, from the test's own placement of the via 1.4 mm from the hole.

## Pass 3: Freerouting export through KiCad's exporter

**Problem:**
- `export_specctra_dsn` refused almost every real board: anything with
  - more or fewer than 2 copper layers (#449),
  - zones,
  - roundrect, oval or NPTH pads (#790),
  - arc outline corners,
  - repeated pad numbers,
  - back-side parts,
  - or a `.kicad_dru` (#670/#685).
- The SES importer mirrored the same 2-layer, no-zone profile.
- The optional native path (ActionPlugin bridge) correlated KiCad's DSN against the strict exporter's output, so it could only ever accept boards the strict exporter already accepted. Its Topola syntax check also rejects KiCad's own `(outline (polygon …))` image outlines.

**Change:** with the new default `exporter: "auto"`, a board the strict exporter refuses (or one with a `.kicad_dru`) is exported by KiCad's own `pcbnew.ExportSpecctraDSN`.
- It runs on the exact IPC snapshot, written to a private temp dir with the project file, so the live board file is never touched. The board must be unchanged afterwards, or the export returns `conflict`.
- Python is `KONNECT_KICAD_PYTHON`, else the interpreter beside `kicad-cli`, else `python3`.
- The DSN is post-processed:
  - **Zones:** every `(plane …)` form is removed and reported, because Freerouting 2.1 treats Specctra planes as obstacles to every other net. Measured on the 4-layer PoC board: 35 of 41 connections unrouted after 999 passes with the planes in; fully routed in 5 passes without them.
  - **Power layers:** layers KiCad types `power` stay in the DSN, and Freerouting does not route on them.
  - **Zone nets:** routed as ordinary nets on the signal layers.
- The reverse manifest is built from that DSN (**schema 2**): layers, components (bound to board KIIDs by reference), pins, nets and classes. Via padstacks get their size and drill from KiCad's `Via[a-b]_D:d_um` name. Rotations are normalised to [0, 360).
- Existing routing must still be locked, as on the strict path.

**SES importer:**
- Accepts schema 2: any copper layer count, zones, custom rules, and front or back parts. The manifest, revision-hash, placement, net, layer and via checks all still apply.
- Refuses copper on a plane layer.
- Compares rotations modulo 360.
- Two changes for Freerouting 2.1's real output, on both schemas:
  - A via padstack repeated in `library_out` is accepted (each copy is still checked).
  - An exact repeat of a wire (same net, layer, width and endpoints) is dropped and counted in `duplicate_wires_dropped`, instead of refusing the session.
- `apply_specctra_ses` runs its DRC with zone refill when the board has zones, and its response says to refill the live zones.

| Tool | Schema |
|---|---|
| `export_specctra_dsn` | **new optional `exporter`** (`auto`/`strict`/`kicad`); description changed. `strict` is the old behaviour. The response gains `strict_exporter_refusal`, `copper_layers`, `power_layers_not_routed`, `removed_planes` and `warnings` when KiCad's exporter was used (`method: kicad_native_pcbnew`). |
| `plan_specctra_ses_import`, `apply_specctra_ses` | unchanged inputs; `apply_specctra_ses` adds `drc.zones_refilled` and `next_step` |

**Verification:**
- **Fixture:** `tests/fixtures/specctra_native_4layer.*` holds the real KiCad 10.0.8 DSN and Freerouting 2.1.0 SES of the 4-layer board (see its README). `specctra::native::round_trip_tests` lowers it, plans the import (244 segments, 12 vias, all on F.Cu/B.Cu), and checks that a session routing on In1.Cu and one for another revision are both refused.
- **Live** (`poc/freerouting_check.py`, on `poc/frcheck`: the 4-layer board with all routing removed, zones and `.kicad_dru` kept):
  - `export_specctra_dsn` used KiCad's exporter (4 layers, In1/In2 not routed, 3 planes stripped, `.kicad_dru` warning).
  - Freerouting 2.1.0 routed it completely in 3 passes.
  - `plan_specctra_ses_import`, then `apply_specctra_ses`, created 243 tracks and 6 vias in one undoable commit, with an exact IPC read-back.
  - After `refill_zones`, DRC shows **0 errors and 0 unconnected items**. The warnings are the board's existing ones, plus 2 dangling track ends from Freerouting.
- **With Freerouting 2.3.0 (Java 25), entirely through Konnect tools:**
  - `export_specctra_dsn`, then `route_specctra_dsn` (25 s, local, `cloud_used: false`).
  - `plan_specctra_ses_import`, then `apply_specctra_ses`: 228 tracks and 7 vias.
  - After `refill_zones` and save, DRC shows **0 errors and 0 unconnected items**, with the same 13 rule warnings as the hand-routed board.
  - With the planes left in the DSN, 2.3.0 still stops at 25 unrouted and 12 violations, so stripping them is still required.

**Fixes needed for Freerouting 2.3.0 (build 2026-08-07):**
- `route_specctra_dsn` failed with MCP "Internal error" on `create_session`. 2.3.0 refuses a plain-HTTP API endpoint unless `api_server.http_allowed` is set, and its MCP tools call that API. Konnect now passes `--api_server.http_allowed=true` and `--mcp_server.http_allowed=true`; both endpoints are loopback, as before.
- 2.3.0 also reports usage to `api.freerouting.app` by default, which contradicts the tool's "never sends board data to a cloud service" promise. Konnect now passes `--usage_and_diagnostic_data.disable_analytics=true`.
- 2.3.0 writes KiCad's variant images (`Lib:Name::1`) back under the base name. Schema-2 imports accept a base name for a `::N` variant; placement is still checked by position, side and rotation.

**Still open:**
- Unlocked existing routing is refused, and no Konnect tool locks tracks.
- A Konnect-owned fanout-to-plane step would let plane nets drop straight to their planes instead of being routed as traces.

## Pass 4: lock_routing and fanout_to_plane

Two new tools in `pcb_routing`, both live-only (KiCad IPC), each one undoable commit:

- **`lock_routing`**: locks or unlocks existing tracks, arcs and vias, optionally only on named nets, then reads the board back to verify. It fills the gap left by the Specctra export's "existing routing must be locked" rule: route critical nets (USB pair, power, crystal) by hand, lock them, then autoroute the rest.
- **`fanout_to_plane`**: gives every surface-mount pad on a plane net a short stub and a through via, so the pad drops straight to its plane.
  - Plane nets default to nets with a zone on an inner layer.
  - Via sites are chosen clear of every other net's pads, tracks and vias, of keep-out zones and of the board edge. These are box-model checks, so DRC follows.
  - Directions pointing away from the part are preferred.
  - Through-hole pads, and pads already joined to a track or via, are skipped.
  - Fan-out copper is locked by default. `dry_run` returns the plan without creating anything.
  - The planner (`tools/fanout.rs`) is pure geometry with unit tests.

**Export change (`specctra::native`):** a plane net whose every SMD pad is already fanned out is left out of the routing job. Its `(net …)` and class membership are removed from the DSN. Its fan-out copper goes back into the structure as keep-outs at the copper's own size, so the router routes around it.
- Widening the keep-outs by the clearance walled in USB-C pins: 1 connection was left unrouted.
- Leaving the copper out entirely let the router short +5V through GND vias: 4 shorts and 2 clearance errors.
- The response lists such nets in `left_to_planes`.

**Live verification** (`poc/fanout_check.py`, on the 4-layer PoC board with all routing removed): 8/8 checks pass.
- `fanout_to_plane` planned and placed 41 SMD pads (82 items). The 9 through-hole pads were skipped.
- `lock_routing` unlocked and then relocked exactly the 27 GND vias and 27 GND stubs, with read-back.
- The export left GND and +3V3 to the planes.
- `route_specctra_dsn` (Freerouting 2.3.0) routed only the signal nets: 100 tracks and 2 vias.
- After import and zone refill, DRC shows **0 errors and 0 unconnected items**, with the board's usual 13 warnings.

**Counts:** the tool count is now 230 (237 with meta-tools). The registry, `tool-directory.md`, README, DEV, TROUBLESHOOTING and the plugin/packaging metadata are updated.

## Pass 5: fixes from the independent review

An independent review (fable model) of passes 1–4 reproduced three high-severity and several medium defects with probe tests. All are fixed here.

**Autorouting, high severity:**
- **Signal traces could be routed through a plane.** The plane guard keyed only on KiCad's layer *type*, and `add_layer` creates `signal` layers. Now any inner layer carrying a copper zone is a plane: it is retyped `power` in the DSN (Freerouting does not route on it), and it is listed in the manifest's `plane_layers`, where the importer refuses copper on it.
- **`apply_specctra_ses` committed routes that shorted nets and still reported success.**
  - It now runs KiCad's DRC on the board both before and after, with the project's own `.kicad_pro`/`.kicad_dru`. The candidate was previously checked as a bare file against KiCad's defaults.
  - Any DRC error the import adds rolls the whole import back.
  - The report separates `errors`, `errors_before_import`, `warnings` and `unconnected_items`. `clean` now means no errors and nothing unconnected; before, it counted warnings and so was always false.
- **A net could be left to its plane without reaching it.** "Already connected" accepted any same-net track ending on a pad. Now a pad counts only when it reaches, through same-net tracks, a via that lies inside the net's inner-layer zone. Every planned via must also land inside that zone, so split and partial planes are handled.

**Fan-out geometry, medium:**
- **Outline:** inside/outside and edge distance come from the real Edge.Cuts lines, arcs, rectangles, circles and polygons. Before, the bounding box let a via land outside an L-shaped board.
- **Obstacles:**
  - Routed arcs are obstacles.
  - Keep-out rule areas, board-level and footprint-embedded, are respected for the whole via circle (`vias not_allowed`) and the stub (`tracks not_allowed`).
  - Pads are their true rotated rectangles, not axis-aligned boxes. This unblocked 45° QFN pins.
  - Copper-less pads (exposed-pad paste windows) are not obstacles.
- **Large pads:** a pad whose smaller side is at least 2 mm (an exposed pad or a regulator tab) gets a grid of up to 3 × 3 vias inside the pad, laid out in the pad's own rotated frame.
- **Fine pitch:**
  - A pin with no clear via site can tie with a pin-width stub to a same-net large pad of the same part that has vias (QFN ground pins to the exposed pad).
  - Clearance comparisons allow 1e-6 mm, so 0.5 mm-pitch stubs at exactly the clearance pass.
- **Sizes:** stub width and via size and drill come from each net's net class in the `.kicad_pro` (`netclass_patterns` with `*`/`?`, falling back to `Default`). Explicit arguments still override.
- **`fanout_to_plane` response:** each fan-out reports `in_pad`, `via` (false for a tie) and its sizes.

**Other:**
- **DSN net names:** names with spaces or brackets (`"GND A"`, `"GND(A)"`) are tokenised with their quotes when nets are dropped. They used to leave the `(net …)` behind.
- **Freerouting ports:** the API/MCP HTTP servers get a free loopback port per run, so concurrent jobs no longer collide on fixed ports and no other process can sit on a well-known one.
- **Tool directory:** corrected the stale `apply_template` (it does not wire) and `move_connected` (not implemented) entries.
- **Test flakiness:** the review saw 3 parallel-run failures in a scratch copy of the repo. Three full runs here passed cleanly, so it is most likely the shared build directory documented in the fork notes.

**Second regression board:** `tests/fixtures/fanout_regress2.*`, built by `poc/regress2/build_regress2.py`. It has:
- an L-shaped outline with an arc corner;
- inner planes typed `signal`;
- an LQFP-48 at 0.5 mm pitch;
- a QFN-32 at 45° with an exposed pad;
- back-side 0603 capacitors;
- an ESP-12E with a footprint antenna keep-out;
- a board-level keep-out.

Its tests check every planned via independently: on the board, on its plane, out of keep-outs, and clear of every other net's pads and vias. On that board, all 37 SMD power pads plan (9 in-pad, 2 ties, 0 skipped).

**Live verification** (`poc/autoroute_check.py`: fan-out → export → `route_specctra_dsn` with Freerouting 2.3.0 → plan → apply → refill → DRC, all through tool calls):

| Board | Fan-out | Import | Final DRC |
|---|---|---|---|
| 4-layer PoC (`frcheck`) | 43 pads (3 in-pad on the SOT-223 tab), 0 skipped, no new DRC errors | `clean: true`, 0 errors, 13 warnings | **0 errors, 0 unconnected**; 8/8 checks |
| Regression board 2 | 37 pads (9 in-pad on the 45° QFN exposed pad, 2 ties), 0 skipped, no new DRC errors | 0 errors (gate passed), 1 unconnected | 0 errors, **1 unconnected** (SIG6, LQFP → rotated QFN) |

**Open:**
- On the regression board Freerouting left one signal net unrouted with `max_passes` 20.
- `route_specctra_dsn` still reports `COMPLETED` in that case, because Freerouting's job details give no unrouted count.
- The import does report `unconnected_items: 1` and `clean: false`, so the gap is visible, but the router tool itself should surface it.

## Pass 6: design intent, calculators and support-part placement

New toolset **`design_intent`** (6 tools, making 22 toolsets). The calculators exist for the AI's own decisions: results are JSON with the method, assumptions, valid range and warnings behind every number.

- **`engineering_calc`** (`tools/eecalc.rs`):
  - Width for current: IPC-2221 curve fit (outer k 0.048, inner 0.024). This errs wide compared with IPC-2152, which is the safe side for a decision.
  - Trace resistance and voltage drop: ρ(20 °C) = 1.7241e-8 Ω·m (IACS annealed copper). The temperature ratio comes from the NIST copper table (Matula 1979), as tabulated in EELearn's materials data.
  - Microstrip impedance: Hammerstad–Jensen with thickness correction.
  - Stripline and edge-coupled differential impedance: IPC-2141A.
  - Width for a target impedance (bisection), E12/E24/E96 values, and divider pairs.
  - Oracle tests against published values:
    - Pozar Example 3.7 (50 Ω, εe 1.87);
    - Wheeler's air microstrip (126.5 Ω at w/h 1);
    - the IPC-2141A stripline formula;
    - the IPC-2221 chart (1 A ≈ 0.3 mm, 2 A ≈ 0.76 mm);
    - 1 oz sheet resistance ≈ 0.495 mΩ/□ and +0.39 %/°C.
- **`get_design_intent` / `set_design_intent`:** `<project>.intent.json` (schema 1).
  - Contents:
    - per-net role (`signal`, `diff_pair`, `power`, `clock`, `sensitive`, `plane`), priority, pair, impedance, gap, current, temperature rise, maximum drop, source pad, maximum length, skew and clearance;
    - ties (`part`, `to`, `pin`, `max_mm`);
    - stackup, defaulting to JLC04161H-7628.
  - Merge semantics (null removes a net). Validated: roles, reciprocal pairs, positive values and `REF.PAD` sources. Revision-checked writes.
- **`apply_design_intent`:** dry run by default; refused while KiCad holds the project.
  - **Net classes:** one `intent_<net>` per net, cloned from `Default`, with exact-name patterns placed first.
  - **DRC rules:** `intent: …` rules in the `.kicad_dru` (track width minimum, diff-pair gap, skew, length, clearance).
  - Stale intent classes and rules are removed; user classes and rules are left as they were.
  - Warns when a pair's names lack the P/N or +/- suffix KiCad needs to treat them as a pair.
- **`check_design_intent`** (live or saved board), with each check pass, fail or unverified:
  - tie distance, pad edge to pad edge, measured from the part's pad on the pin's net;
  - routed length and pair skew;
  - track width against the current or impedance requirement;
  - voltage drop: Dijkstra over routed-copper resistance from the source pad, conservatively assuming the full current on every path;
  - impedance estimate and plane zones.
- **`plan_tie_placement`:** for each failing tie, a same-side position and rotation that minimises the distance from the part's pad on the pin's net to the pin. Its courtyard must clear the other courtyards and stay inside the real outline (via `fanout::BoardOutline`), and its pads must clear other nets. Later ties see earlier plans. It returns `placements` for `set_component_placements`.
- **Shared code:** `fanout.rs` now exposes `copper_pads` (true rotated pad outlines), `polygon_distance`, `sample_arc` and `BoardOutline`. `verification::named_rule_range` and `upsert_named_rule` are now `pub(crate)`.

**Verification:** 13 new unit tests, plus the oracle tests. Live run on a copy of the autorouted 4-layer board with KiCad closed (`poc/intent_check.py`, 9/9 checks):
- **Calculators through the tool:** 1 A → 0.302 mm; a 90 Ω pair on 7628 → 0.268 mm wide with a 0.15 mm gap; 5 V → 3 V → 20 k/30 k.
- **Rules and DRC:** `apply_design_intent` wrote 3 classes and 5 rules. `kicad-cli pcb drc` accepted them and enforced them: the XTAL2 length and its clearance to neighbouring nets were reported under the `intent:` rule names.
- **`check_design_intent`:** found C1, C2 and C3 at 5.9, 10.6 and 7.9 mm from VCC/AVCC (2 mm required), XTAL2 at 11.1 mm (10 mm allowed), and the +5V drop at 31 mV (100 mV allowed).
- **`plan_tie_placement`:** moved C1 to 1.1 mm and C3 to 0.5 mm. C2 reached 2.5 mm and is reported `meets: false`: VCC pins 4 and 6 share one side, and C1 took the nearest spot. After applying the plan, KiCad's DRC shows 0 courtyard violations, and `check_design_intent` agrees with the planner to 0.001 mm.

**Not done here:**
- `score_placement` and `place_decoupling_caps` keep their proven-rectangle outline model. Declared ties are now measured exactly by `check_design_intent` and placed by `plan_tie_placement` on any outline, so loosening that model, which several placement tools share, was left alone.
- Circuit-level checks with EELearn's nodal solver or ngspice are a separate step.

## Pass 7: AI-control tools and placement on real outlines

**Placement:** `score_placement` and `place_decoupling_caps`, committed separately as `8650a54`.
- **Real outlines:** any readable outline (rounded, notched, L-shaped, arcs) is checked against its real Edge.Cuts geometry through `fanout::BoardOutline::contains_rect`. A rectangle passes only if its corners are inside and no outline edge cuts into it. Before, such outlines skipped the checks with `outline_unproven`.
  - `outline_checks` reports `rectangle`, `real_outline` or `none`.
  - An edge-mount connector (J*) whose courtyard overhangs the edge, with its centre on the board, goes to `edge_overhangs` instead of failing.
- **Decoupling distance:** measured pad edge to pad edge, from the capacitor's pad on a shared supply net to the nearest IC pin on that net. The old courtyard distance and the 8-reference fanout limit remain only as a fallback when there is no pad geometry. This is why the 4-layer PoC's six MCU associations used to come out "unproven".
- **`place_decoupling_caps` is pin-driven:**
  - Each capacitor gets the nearest unclaimed same-net IC pin (pins are shared when they run out) and is placed beside it by the design-intent tie planner.
  - Capacitors already within their limit stay, and are listed in `unplaced` with the reason.
  - Capacitors sharing no supply net with the IC keep the old row on `side`.
  - Under the pin-level score the old row plan *lowered* the fixture's score (85 → 70); the pin-driven plan raises it to 100.
- **Tests:** about 20 tests were updated to the new metric, each with the distance hand-checked from the fixture geometry. Examples:
  - C2's VCC pad is 2.383 mm from U1 pin 8: dx 1.24, dy 2.035;
  - C1 is 7.146 mm from it, beside pins 1–4.

  One test's premise ("a cap within both the IC and the connector limit") cannot hold once the distance is measured to the VCC pin, so it was rewritten around the fixture's C2. The off-board row tests now use capacitors that share no supply net, so they still exercise the row path. The deprecated force-directed refiner's tests use a courtyard overlap, because its net-centroid model cannot improve a pin-level decoupling distance.
- **New tests:** a notch cutting a part whose four corners are all on the board, and connector overhang.
- **Live:** on the rounded 4-layer board, the score went from 50 to 85 (pass). C1, C2 and C3 moved to 1.1, 0.5 and 2.5 mm from their pins, with 0 courtyard violations in KiCad's DRC.

**AI-control tools:**
- **`route_path`** (`pcb_routing`): polylines whose points are `{x, y}` or `{ref, pad}`, plus through, blind or buried vias, in one KiCad undo step.
  - The net is given or inferred from the named pads. A pad on another net, or an SMD pad on another layer, is refused.
  - Widths and via sizes default to the net class. `lock` is optional.
  - Arguments are validated before any IPC call.
- **`render_board_png`** (`pcb_export`): renders the live board, or the saved file, as a PNG.
  - Chosen layers are drawn back to front: B.*, inner, F.Cu, front mask and paste, F.SilkS, outline.
  - `kicad-cli` paints in the order given, so a B.Cu pour used to hide the front copper.
  - A dark background is added.
  - The view is the whole board or a region in board mm, and the response returns `px_per_mm` and the region so pixels map back to board coordinates.
- **`checkpoint_board` / `diff_board` / `restore_checkpoint`** (`pcb_board`, new `board_history.rs`):
  - Checkpoints live under `.konnect/checkpoints/<board>/` with metadata.
  - The semantic diff reports parts added, removed, moved, rotated or flipped (with footprint changes), per-net segment, via and length changes, and zones.
  - A restore needs KiCad closed on the board, is revision-checked, and checkpoints the current file first.
- **`run_drc` `detail: "summary"`:** counts per rule with one example each (1.1 KB on the PoC, against about 33 KB in full). Every response gains `by_rule`.
- **`editor_not_ready` error kind:** any error result mentioning KiCad's `AS_NOT_READY` is normalised at dispatch, with `retry_after_s` and the original kind kept. It used to arrive as `stale_target`, `editor_unavailable`, `handler_error` or plain text, depending on the tool. A contract test now expects this kind for that one status.

**Live check** (`poc/step3_check.py`, 4-layer board):
- During pcbnew start-up the refusal arrived as `editor_unavailable` (no listener yet), then as `editor_not_ready` with `retry_after_s: 15`.
- Checks 7/7:
  - checkpoint from the live board;
  - whole-board render (1200 × 960, 24 px/mm) and a U1 zoom (56 px/mm), both inspected;
  - `route_path` U1.7 → Y1.1 inferred `/XTAL1` (3.302 mm, one undo step), and refused a pad on another net;
  - DRC summary 1,120 bytes;
  - `diff_board` showed the new XTAL1 segment.

**Counts:** `pcb_board` has 16 tools, `pcb_routing` 18 and `pcb_export` 15.

## Pass 8: ordering loop (fab rules, LCSC assignment, JLCPCB package gate)

- **`apply_fab_rules`** (`design_intent`): writes 16 JLCPCB standard-process limits into `.kicad_dru` as `fab: jlcpcb …` rules.
  - Limits: track width and space (outer 0.127 mm, inner 0.09 mm), routed-edge clearance, hole size, NPTH size, annular ring, hole-to-hole, track to PTH and NPTH, track to pad, pad and via to pad and via, silkscreen.
  - Values come from the community labtroll/KiCad-DesignRules file (document database `labtroll-jlcpcb-kicad-dru`). JLCPCB's own page could not be reached to cross-check them.
  - **Ordering:** KiCad lets a later rule override an earlier one for the same constraint. The fab rules are floors, so they are written at the top of the file, and intent and user rules override them.
    - The fable review predicted that appending them would mask intent rules. KiCad's DRC confirmed it on the PoC board: with fab rules last, one of three `intent: clearance /XTAL2` violations disappeared.
  - The intent merge was generalised to `merge_managed_rules(prefix)`, so the two rule families never touch each other.
- **`assign_lcsc_parts`** (`integration`, new `lcsc_assign.rs`) covers every in-BOM, non-DNP symbol in the root sheet and each sub-sheet file placed once.
  - **Existing numbers** are checked: existence, stock against quantity × `boards`, and package against the footprint.
  - **Missing numbers** are searched:
    - Passive values are parsed to SI and respelled the way LCSC descriptions are written: `100n`/`0.1u` → `100nF`, `4k7` → `4.7kΩ`, `2R2`, `1nF`/`1000pF`.
    - Candidates must be the right kind, so a "10kΩ" capacitor array is not a resistor.
    - Ratings written in the value (`16V`, `X7R`, `1%`, `1/10W`) must be stated in the description; an unstated rating fails closed.
    - Other parts match by an `MPN` field or the value as an exact MPN.
  - Ranking reuses `rank_alternatives`: Basic, then price, then stock, with a stock floor of max(100, quantity × boards).
  - **Each line reports:**
    - the search evidence and the ratings it could not check (capacitor voltage and dielectric, resistor power, inductor saturation);
    - the alternatives considered;
    - the number of distinct Extended parts, each of which carries a JLCPCB loading fee.
  - `parts` gives explicit choices, which are checked, not searched.
  - Dry run by default. Writing is one atomic batch edit per sheet file, through `batch_edit_schematic_components`.
- **`export_manufacturing_package` for JLCPCB:**
  - Without `bom_fields`, the BOM uses JLCPCB's template columns (Comment, Designator, Footprint, LCSC Part #), grouped by Value, Footprint and LCSC so different parts never share a row.
  - A row without a valid `C`+digits number makes the package incomplete. `allow_unsourced` lists consigned or hand-fitted parts.
  - The verified Gerber and drill files are also zipped (`gerbers-<board>.zip`).

**Live check** (`poc/step4_check.py`, copy of the 4-layer board, non-zero exit on failure): 13/13.
- **Fab rules:**
  - KiCad parses the merged rules.
  - The same intent-rule violations are reported before and after the fab rules are added.
  - Moving the fab rules last changes them, which demonstrates the ordering bug.
  - The fab rules themselves flag 32 silkscreen texts under 1 mm, 3 pad–silk and 1 track–pad violation on this board.
- **LCSC assignment:**
  - 8 lines assigned, all Basic: 100nF → C14663 (50 V X7R), 10uF → C15850, 22pF → C1653 (C0G), 5.1k/10k/4.7k/680 Ω, AMS1117-3.3 → C6186.
  - 2 existing numbers verified.
  - 6 unresolved with reasons: an LED valued "RED", the USB-C and pin-header connectors, and the button.
  - Both sheet files were written, and a re-run reports everything as ok.
- **Package:**
  - It is refused while those 6 parts are unsourced, and passes the LCSC gate with them in `allow_unsourced`.
  - The BOM header matches JLCPCB's template, and the zip holds 12 Gerber and drill files.
  - The one remaining warning is real: the board's 4 mounting holes predate the pass-2 attribute fix and lack `exclude_from_pos_files`, so they are in the CPL but not the BOM.

**Review:** a fable review of passes 1–7 and the test design ran alongside this pass. Its other findings are listed for the next pass: impedance enforcement and real stackup, inner-layer width check, voltage-drop reachability, SES gate by violation identity, in-pad via obstacles, diff and restore coverage, and calculator input validation. So are its test methods: KiCad-DRC oracles with seeded violations, negative gate tests, proptest geometry and metamorphic tests, published impedance tables, and CI for the live checks.

## Pass 9: review fixes (fable review of passes 1–8) and oracle tests

The fable reviewer critiqued the fix plan before coding. Its refinements are marked *(review)*.

1. **DRC gate by identity.**
   - **Comparison:** the gate used to compare error counts per rule, so one new short could cancel one fixed error. Now `new_drc_errors` takes the multiset difference of violations keyed by rule and sorted item KIIDs.
   - **Fallbacks:** a violation that names no items is keyed by rule and position at 10 µm, never by description, because descriptions embed measured values that change on a refill *(review)*.
   - **Always blocking:** `shorting_items`, `tracks_crossing`, `clearance` and `hole_clearance` block even when a project downgrades them to warnings *(review)*.
   - **Shared helper:** `gated_commit` creates items in one commit, then runs DRC before and after with the project rules and zones refilled on a copy. It refuses any new error, or any rise in unconnected items *(review)*. On refusal it deletes exactly the created KIIDs and proves the board serialises byte-identically.
   - **Coverage:** `route_path` and `fanout_to_plane` use it (`drc_gate`, default on). The SES import uses the identity comparison. Results report `zones_stale` *(review)*.
   - **Not fixed:** the SES path still refuses boards with existing arcs, because the exporter does not yet represent them to the router *(review)*.
2. **Impedance** (new `layer_stack.rs`).
   - **Stackup:** read from the board's `(setup (stackup))`, with sub-layers combined by thickness-weighted harmonic-mean εr. Falls back to the intent plus the board thickness.
   - **Per-layer model:** the reference planes are the copper layers holding plane-role zones. An outer layer over a plane is a microstrip; an inner layer between two planes is a symmetric stripline, or an IPC-2141A asymmetric one (2·Za·Zb/(Za+Zb)). Any other layer is unmodelled, never given a number.
   - **Rules:** per-layer width rules (`intent: impedance <net> <layer>`) with min and opt solved from Z·(1±tol) *(review)*. A width below the fab minimum, or a current width over the impedance maximum, is reported as a `conflict`; the width is no longer silently widened.
   - **Check:** each segment is evaluated on its own layer's model. A plane zone must cover the segment. A pair uses the measured edge-to-edge gap to the partner's parallel overlapping segments *(review)*. The check reports lengths in and out of tolerance, unmodelled, uncoupled and outside the formula's fit.
3. **Current width per layer.**
   - The inner minimum comes from the inner copper weight and the inner IPC-2221 factor. There are separate `(layer outer)` and `(layer inner)` rules.
   - The net-class width is the wider one, so the autorouter's single width is valid on every layer *(review)*.
   - The check compares each segment with its own layer's minimum at the DRC rule's rounding, and reports the undersized length. Up to 1 mm of necking passes.
   - The `eecalc` comment claiming IPC-2221 "errs wide" was corrected *(review)*.
4. **Voltage drop.**
   - Nodes are per layer, and vias join their span through a barrel resistance (0.020 mm plating). A segment is split wherever a track end, via or pad centre lies on it, which handles T-junctions.
   - An SMD pad joins its own layer; a through pad joins every layer. Copper is taken at 25 °C plus the allowed rise *(review)*.
   - A load that routed copper does not reach makes the check `unverified` and is listed by name. It used to be dropped silently, as an existing test showed: C1 sat mid-trace.
   - A failing track-only drop on a net that also has a zone is `unverified`, not `fail`.
5. **Fan-out.**
   - In-pad vias are now checked against other-net copper on every layer.
   - "Reaches the plane" is judged on the zone's `filled_polygon` when the file has one, and requires the whole via circle on copper *(review)*. Each plan reports its `plane_source`.
6. **Board history.**
   - Parts are keyed by footprint UUID, so duplicate references are told apart.
   - Routing is compared by length per layer and width. `other_changes` digests Edge.Cuts, zone outlines and settings (not fills), pad nets, and board setup and stackup.
   - Checkpoints include `.kicad_pro`, `.kicad_dru` and `.intent.json`.
   - A restore checks that the id is a plain name, verifies every stored sha256, parses the board, and refuses while the project is locked. It then writes all the files in one journaled `try_commit_file_transaction`. Older board-only checkpoints still restore *(review)*.
7. **Calculator inputs.** `engineering_calc` refuses inputs that are non-finite, ≤ 0, εr < 1, or a temperature at or below absolute zero *(review)*.

**Oracle tests** (method 1): `drc_oracle` builds seeded boards, judged by `kicad-cli`, and is added to the KiCad e2e workflow.
- **Coverage:** every JLCPCB rule must fire on a violation 20 µm past its limit and stay silent 10 µm inside it. The intent rule wins over the fab floor in the written order, and is masked in the reverse order. The per-layer impedance and inner-width rules fire only on their own layer.
- **Bugs found:** the oracle found two bugs that string tests had passed.
  - `!A.isPlated()` never matches an NPTH pad in KiCad 10; the rule now uses `A.Pad_Type == 'NPTH, mechanical'`.
  - The rule map sorted the fab rules by name, so the general `hole diameter` rule followed and overrode the NPTH one. Fab rules are now written in authored order, general first.
- **Dead-rule note:** "track to PTH hole" only bites where a hole has no copper on the track's layer, such as an inner layer with unused via pads removed.

**Negative gate tests** (method 2):
- **Unit tests:** a swap within one rule, ordering, multiset counts, uuid-less violations, a description re-measured after refill, and a downgraded short.
- **Live** (`poc/gate_check.py`, 4-layer board in pcbnew):
  - a `route_path` shorting XTAL1 into XTAL2 is refused (shorting_items, clearance, mask bridge) and the board diffs as identical;
  - a clean `route_path` passes;
  - a hand-made SES wire shorting two nets is rolled back, and the board is identical afterwards;
  - a clean SES wire is accepted.

  While I wrote the test, the gate also refused two "clean" wires I had chosen badly: one into Y1's GND pad, and one straight across it. Both were real shorts.

## Pass 10: fixes found by building the STM32 demo board (step 5)

The STM32F072 + Feather nRF52840 USB-C board (`~/Projects/kicad/stm32_demo/build.py`) was built end to end through these tools. A fable subagent reviewed the circuit and layout. Every fix below came from a real failure on that board.

**Design intent:**
- **New projects:** `apply_design_intent` failed on a project from `create_project` (no `net_settings`). It now starts from KiCad 10's defaults.
- **Planned planes:** the intent has `plane_layers`, so impedance rules can be made before the pours are drawn. Before this, no layer had a reference plane, and the pair got no rules at all.
- **Plane-only boards:** current widths only use the inner-layer width when an inner layer can carry tracks. A board with both inner layers as planes was getting a 0.6 mm net class for 0.5 A.
- **Net names:** `check_design_intent` fails intent nets that aren't on the board (`net_on_board`) and hints at a missing `/` sheet prefix. The demo's `USB_D_P` was really `/USB_D_P`, so its rules would have matched nothing. `set_design_intent` gained `remove_nets`.
- **Pair coupling:** it now unions every parallel partner segment, not only the best one. Partners further than 3 dielectric heights away count as uncoupled, which is where the coupled-line fit ends.
  - The demo's length-matching bump had read as a 112 Ω out-of-tolerance section.
  - The straight run beside two partner segments had read as 11.6 mm uncoupled.
  - It now measures 90.6 Ω over 17.5 mm.

**Routing:**
- **Atomic pairs:** `route_path` takes `routes`, several nets in one undo step and one DRC gate. Routing half a differential pair failed its own skew rule (KiCad: 22.4 mm vs 0 mm), so the gate rolled each half back.
- **Edge clearance:** the Specctra export now carries the copper-to-edge clearance as keep-out bands, one per outline edge on each signal layer.
  - Freerouting had kept only the 0.2 mm net-class clearance from the edge, and the gate refused its 0.24 mm tracks against JLCPCB's 0.3 mm rule.
  - A closed keep-out path is read as the whole board, which left nothing routed, so the band is drawn as separate edges.

**Checkpoints:**
- The list took the saved `<id>.intent.json` sidecar for a checkpoint, and `diff_board` failed on it.
- A restore failed when any saved file was unchanged, because the journal refuses no-op transitions. Unchanged files are now skipped.
- The restore test missed both bugs, so it now includes an intent file.

**Ordering:**
- **CPL:** the JLCPCB CPL leaves out footprints excluded from the BOM (fiducials). They broke the BOM/CPL designator cross-check.
- **LCSC:** `assign_lcsc_parts` reports an explicit choice that is already written as `ok`.

**Demo result:**
- **Schematic and parts:** ERC 0/0; 40 parts. The MCU changed to STM32F072C8T6 (C80488), because the CBT6 (C81720) shows 0 stock in the 2026-11-16 database.
- **Placement:** score 85 (pass); the one deduction is the Feather socket away from the edge, which is intended. All 14 ties are met.
- **USB pair:**
  - Routed by hand with `route_path`: 0.3/0.2 mm, length-matched to 22.431 mm each, 0 skew, no vias.
  - The channel swap on the USBLC6, suggested by the fable review, removed the crossing.
- **Rest of the board:** 49 pads fanned out to the planes; Freerouting did the rest through the identity gate.
- **DRC:** 0 errors, 0 unconnected, pours refilled.
- **Intent checks:** 27/27 pass:
  - Impedance 90.6 Ω.
  - +5V drop 86 mV against a 100 mV limit.
  - Widths and lengths.
- **JLCPCB package:**
  - Complete: 24 BOM lines and 37 placements.
  - The five hand-fitted connectors are listed in `allow_unsourced`.
  - Five Extended parts: J1, U1, U2, U3, F1.
- **Iterations:** reaching that took three routing passes. Twice Freerouting reported COMPLETED with 3 nets unrouted around the MCU. Moving C8 out of PF0/PF1/NRST's escape, C6 past C5, and the SWD header beside the MCU cleared it.

**Not fixed:**
- `route_specctra_dsn` still says COMPLETED when nets are unrouted.
- `update_pcb_from_schematic` doesn't copy custom fields (LCSC, MPN) to footprints: 37 DRC parity warnings. The BOM is built from the schematic, so the order is unaffected.
- There is no keep-out area tool. The antenna keep-out was done by stopping the plane pours.
- Footprint reference text is 0.12 mm thick, under JLCPCB's 0.15 mm guideline (47 DRC warnings).

## Pass 11: `delete_zones`

- **New tool, `delete_zones`** (`pcb_routing`): it deletes copper zones and rule-area keep-outs from the live board in one undo step.
  - Zones are selected by net, layer and/or name; dry run by default.
  - KiCad 10's zone protobuf has no net *(overturned in Pass 30: `ZONE::Serialize` does send the net name)*, so zones are matched in the live board's saved text, checked against KiCad's own zone list, and deleted by UUID.
  - Shrinking the demo board needed it: the old plane pours had to go, and only `delete_graphics` existed, which doesn't cover zones.
- **Demo board compacted:** from 76.5 × 58 mm to 55 × 46 mm (−43%).
  - Low-profile parts sit under the Feather.
  - The MCU turned back to 0°, so its GPIO side faces the headers and the USB pair runs straight with no length-matching bump.
  - SWDIO is hand-routed before the fan-out.
  - Results: DRC 0 errors / 0 unconnected; 27/27 intent checks (90.6 Ω pair, +5V drop 33 mV); JLCPCB package complete.
- **Not fixed:** the DRC gate compares unconnected items by count. One import lowered the total from 64 to 8 while stranding two fan-out vias, so per-item comparison would be stricter. KiCad doesn't give unconnected items stable identities across refills, so this is noted, not changed.

## Pass 12: rotated pads in KiCad's Specctra export

- **Bug:** `export_specctra_dsn` failed with "DSN is missing pin name" on any board where a pad is rotated within its footprint. Two-sided boards hit this all the time; the Ethernet board's agent reported it too.
  - KiCad writes such a pin as `(pin <padstack> (rotate <deg>) <id> <x> <y>)`.
  - The KiCad-exporter lowering in `specctra/native.rs` read the id at a fixed index 2, which is the `(rotate …)` list.
- **Fix:** the id is now the first atom after the padstack.
- **Test:** `rotated_pins_keep_their_names` inserts a `(rotate 90)` into the 4-layer fixture. The manifest must come out identical to the unrotated one.
- **Found while building:** `boards/stm32_nrf_module`, the two-sided castellated-module board.
- **Noted, not changed:**
  - `update_pcb_from_schematic` refuses every pad-net change on a board that has zones. KiCad 10's zone protobuf hides the net, so the check fails closed. Workaround: delete the pours first, sync, then pour again. *(Overturned in Pass 30: the protobuf carries the net, and the sync now allows these changes.)*
  - `add_board_outline` appends a second outline rather than replacing the old one; its description says so. Workaround: clear Edge.Cuts with `delete_graphics` first.

## Pass 13: keep-out areas, layer retyping, `mixed` routing layers

- **New tool, `add_keepout_area`** (`pcb_routing`, so it now has 20 tools; 245 registered and 252 with the meta-tools):
  - It writes a KiCad rule area to the live board in one undo step: a polygon on chosen copper layers (default: all of them).
  - The area can forbid tracks, vias and copper pour, and optionally pads and footprints.
  - KiCad's DRC enforces it, and KiCad's Specctra export passes it to Freerouting as a `(keepout …)`. Remove it with `delete_zones(names=[…])`.
  - Builder: `konnect_ipc::builders::build_keepout`, with a unit test.
  - **Why:** `update_pcb_from_schematic` and the footprint pipeline drop zones embedded in a footprint. As a result the MDBT50Q's antenna keep-out and the TC2030 pad-field keep-outs were missing from the module board. The Fable review found that the planes and tracks ran under the antenna. Restoring embedded zones in the sync is the larger fix and has not been done.
- **`add_layer` retypes:**
  - Naming an existing inner copper layer with a different explicit `layer_type` (for example `power` → `mixed`) changes its type in place.
  - Without a type, or with the same type, it still refuses as before.
  - Test: `an_existing_inner_layer_is_retyped_on_an_explicit_type`.
- **Specctra lowering keeps `mixed` layers routable:**
  - An inner layer the board types `mixed` keeps its pour out of the DSN, but is no longer forced to `power`, so Freerouting can route on it.
  - Test: `a_mixed_inner_layer_stays_routable`.
  - **Limit, found on the module board:** a pour net that every pad already reaches through fan-out is still dropped from the routing job. Routes on the mixed layer then cut the pour into islands that nothing rejoins (five +3V3 islands). That board went back to a solid `power` plane. A fix would keep such nets in the job when their plane is on a `mixed` layer.

## Pass 14: `delete_vias` and `set_footprint_text`

Both tools are registered in `pcb_board`, which now has 18 tools. `pcb_routing` and `pcb_components` are at the 20-tool cap. The code lives in `pcb_routing.rs`. Totals are 247 registered and 254 with the meta-tools.

- **`delete_vias`:**
  - Deletes vias selected by UUID, or by position within a tolerance, optionally filtered by net.
  - One undo step, dry run by default, and the vias are verified absent afterwards.
  - `delete_trace` refuses vias, so before this a dangling via (the Ethernet board's ETH_TX_EN) or a via from a re-route could not be removed.
- **`set_footprint_text`:**
  - Restyles the reference or value field of placed footprints over IPC (`FootprintInstance.reference_field` / `value_field`): stroke thickness, character size and visibility.
  - Footprints are selected by reference and/or side. One undo step.
  - `update_pcb_from_schematic` writes reference text at KiCad's automatic 0.125 mm, under JLCPCB's 0.15 mm minimum (107 warnings on the Ethernet board), and no tool could change it.
- **Tests:** `via_and_text_tool_tests` (via selection; field restyling).

## Pass 15: Freerouting's own result in `route_specctra_dsn`

- **Problem:**
  - Freerouting 2.3.0 ends every job in state `COMPLETED` even with connections still open. That was the "COMPLETED but unrouted" trap on every board.
  - Konnect also cut Freerouting's stderr at 64 KB. Under MCP that stream carries JSON-RPC traffic, so the router's final score lines were lost.
- **Evidence:**
  - The 2.3.0 jar logs its own counts: `BatchAutorouter` "Auto-routing pass #N … with the score of S (U unrouted and V violations)"; `RoutingJobSchedulerActionThread` "Auto-routing stage … started with N unrouted …, final score: …"; `BatchOptimizer` "Optimization stage completed … final score: …".
  - A real run on the module board's DSN was captured as `tests/fixtures/freerouting_2_3_0_run.log`: 64 unrouted at the start, 12 at the end, and 52 router-side violations.
- **Change:**
  - The whole log is kept (cap raised to 16 MB).
  - `parse_routing_log` reads the initial unrouted count, every pass's score, unrouted and violations, and the final figures (optimizer stage first, then auto-routing stage, then last pass).
  - `route_specctra_dsn` now returns `routing: {complete, initial_unrouted, unrouted, violations, score, autoroute_passes}`, and a `warning` when the router reports anything unrouted or any violation, or when the log holds no score.
  - `final_state` still reports the job state.
- **Tests:** `routing_log_tests` (4 tests, on the real fixture).
- **End-to-end check:** routing the module board through MCP (23 passes) returned `complete: false, initial_unrouted: 64, unrouted: 7, violations: 52`, with the warning.

## Pass 16: design-intent defaults

Code: `design_intent.rs`, `eecalc.rs`, `layer_stack.rs` (and a 3-line `Tie` literal update in `placement.rs`). Sources are cited by document-database slug.

- **Width from current is IPC-2152:**
  - The Brooks & Adam closed-form fit to the IPC-2152 data, ΔT = K·I^a·W^b·Th^c, with the same equation and coefficients as KiCad master commit `7f558e2779` [`kicad-ipc2152-track-width`]. The internal fit is chosen by the nearest nominal copper weight.
  - No internal-layer derating: IPC-2152's data show inner traces cool about as well as outer ones. Inner widths are now about 1.5× outer (0.5 oz inner, 1 oz outer), where IPC-2221 gave about 2.6×.
  - The old chart [`kicad-10-ipc2221-track-width`] stays available as `engineering_calc` width_for_current `method: "ipc2221"`.
  - Default rise is 10 °C (KiCad's calculator default). A power net without `current_a` gets a warning that no width is derived (suggested basis: the fuse or PTC trip current).
- **Interface standards on nets (`standard`, `rise_time_ns`):**
  - `usb2_fs`, `usb2_hs`: 90 Ω ±10 %, skew ≤ 1.27 mm (50 mil) [`ti-spraar7j`]; FS rise time 4 ns [`st-ds14258-stm32h563`], HS 0.5 ns (USB 2.0 spec §7.1.2.2, quoted from memory: usb.org is blocked from this host).
  - `ethernet_100base_tx`: 100 Ω ±10 %, skew 1.27 mm, length ≤ 50.8 mm [`ti-snla387-ethernet-phy-layout`], rise 3 ns [`microchip-lan8742a-ds`]. `ethernet_1000base_t`: skew 0.508 mm.
  - `rmii` (single-ended): length ≤ 152.4 mm [`ti-snla079d-phyter-layout`, `ti-snla387-ethernet-phy-layout`, `microchip-lan8742-routing-checklist`]. No impedance default, because TI says 50 Ω and Microchip 68 Ω.
  - **Edge-rate rule:** a pair without a published skew gets 10 % of its rise time as length, through the slowest routable signal layer's propagation delay √εeff/c0 (a stripline where one is modelled; c/√εr of the slowest dielectric when none is), so the bound is always conservative. Johnson gives a 20 % skew budget, and an unspecified driver already uses at least 10 % [`johnson-edn-2004-cm-analysis-of-skew`, `johnson-edn-2002-your-layout-is-skewed`]. With a standard, the tighter of the published value and the edge-rate bound wins.
  - The gap default stays 0.15 mm: no standard gives a gap.
  - **Pairs share pair-level fields:** `standard`, `rise_time_ns`, impedance, tolerance, gap and skew set on one net apply to both halves (source "user, set on pair partner …"), so both resolve to the same limits and `dru_rules` emits the pair's impedance and skew rules whichever net sorts first. Different values on the two nets are refused by validation.
- **Tie kinds (`kind`, `max_path_mm`, `max_vias`):**
  - `crystal`: path ≤ 0.5 pF ÷ C′ of a 0.2 mm outer trace, ≈ 5.5 mm on JLC04161H-7628; 0 vias. The 0.5 pF budget is AVR186's 1 pF XTALIN parasitic less the pads [`microchip-avr186-oscillator-layout`].
  - `core_regulator_cap`: path ≤ 1 nH ÷ L′ of a 0.3 mm outer trace, ≈ 3 mm; 1 via. `decoupling`: 2 nH ÷ L′, ≈ 6 mm; 1 via. The nH budgets are a Konnect choice, about one MLCC's own mounted ESL; ST and Microchip give no number [`st-an5711-stm32h5-hw`, `microchip-lan8742-routing-checklist`]. The output says so.
  - `max_mm` is optional with a kind (it defaults to the path limit). Without a line model for the outer layer the fallbacks are 6, 3 and 6 mm.
- **Stack-up basis:** `get_design_intent` and `set_design_intent` resolve against the saved `.kicad_pcb` when it exists, like `apply_design_intent`, and report `stackup_basis`; without a board the basis reads "assumed default stack-up".
- **Width flips on existing boards:** IPC-2152 is narrower than IPC-2221 below about 1 A and wider above. On the Ethernet board +5V and VBUS (1.5 A, routed 0.53 mm) now fail against 0.564 mm, and /RP_1V1 goes fail → pass.
- **Provenance:** an explicit user value always wins. Every resolved value reports where it came from: `requirements[].sources` (field → `"user"` or the citation) and `tie_requirements[]` in the get, set and apply outputs, and `required.sources` on tie checks.
- **`LineModel::per_mm`:** gives εeff, delay, C′ and L′ per mm for a microstrip or stripline.
- **Routed tie path (`tie_path` check):**
  - `voltage_drop`'s graph builder is factored into `net_graph`: per-layer nodes, tracks split at T-junctions, via barrels between consecutive spanned layers, and pads joining every node on them. Each edge is typed (`Track`, `Barrel`, `Pad`) so callers choose the weight. `NetGraph::shortest` is a multi-source Dijkstra with predecessors. `voltage_drop` now weighs that graph by resistance; its results are unchanged and its tests pass as before.
  - `tie_path` runs Dijkstra on length (barrels at their dielectric height) from the tied part's pads on each net it shares with the pin, to the pin pad, and keeps the shortest over the shared nets.
  - It reports `from_pad`, `to_pad`, `net`, `path_mm` (track length), `vias` (distinct vias), `layers` (in path order, including a layer a via lands on straight into a pad, but not inner layers a via only passes through), `est_inductance_nh` = Σ L′·len and `est_capacitance_pf` = Σ C′·len per segment at its own width and layer, and `unmodelled_mm` (track on layers with no reference plane, left out of the estimates).
  - It fails above `max_path_mm` or `max_vias`. It is `unverified`, with the reason, when the part shares no net with the pin, when no routed track path joins them (`not routed`), or when that net has a zone that may carry the connection. A failing path on a net that also has a zone is `unverified`, because a zone could only shorten the path. A passing path stands.
  - **Limits:** the L/C estimates leave out via barrels and pads. Via inductance is not estimated: no sourced formula is in the document database yet. The via limit stands in for it.
- **Tests:**
  - `eecalc`: `ipc_2152_matches_kicads_reference_values`; `ipc_2152_does_not_derate_inner_layers_and_tracks_the_old_chart_outside`.
  - `layer_stack`: `per_length_constants_match_published_values` (air, Pozar Ex. 3.7, FR-4 stripline, L′·C′ = τ²).
  - `design_intent::default_tests` (7 tests).
  - `design_intent::tie_path_tests`:
    - `a_direct_trace_passes_with_its_length_and_capacitance`: L/C equal L′·len and C′·len.
    - `a_detour_fails_on_length_and_the_shortest_branch_counts`.
    - `a_path_through_a_via_to_the_bottom_counts_the_via`: a crystal fails, decoupling passes, a bottom pad on the via counts B.Cu, and no via means no path.
    - `an_unrouted_or_zone_carried_tie_is_unverified_with_the_reason`.
  - `design_intent::review_tests` (7, after an independent review): a standard, rise time or skew on one half of a pair; conflicting pair values refused; the edge-rate skew at the slowest layer (stripline); `get_design_intent` on a saved 2-layer board against the assumed stack-up; a tie without a pin over two shared nets; a through-hole pin joined by a bottom track; `voltage_drop` pinned to the exact least-resistance path on a fixed graph.
  - `cargo test -p konnect-core --lib`: 1841 passed, 0 failed, 23 ignored.
- **Sanity check on the saved Ethernet board** (read-only, with every tie given a 1000 mm path limit in memory; no file changed, no KiCad):
  - 41 ties measured in about 0.25 s (debug build). 37 pass. 4 are unverified: +3V3 caps joined only by the 3V3 pour (C7, C11, C25, C26).
  - The figures are plausible: Y2 crystal 5.5 mm, 0 vias, 0.41 pF. C15 VCAP 2.4 mm, 1 via, 0.79 nH. C10 VBAT 10.8 mm, 3 vias. R1 CC1 27.2 mm, 3 vias.
- **Not done:** DRC rules from crystal and pair defaults; RMII group matching; re-reading ST AN2867 (st.com unreachable); migrating the board scripts (`eth_board/build.py` still sets explicit skews and tie lengths, so user values win there).

## Pass 17: Tier 1 fixes (mixed-layer plane nets, CPL pads-only, mirrored bottom text)

### Mixed layers keep the plane net in the routing job

- **Problem (Pass 13 limit):** a plane net whose every pad already reaches its pour through fan-out was dropped from the Freerouting job even when the pour sat on a `mixed` layer. Freerouting then routed other nets across that layer, cut the pour into islands, and nothing rejoined them (five +3V3 islands on the module board).
- **Freerouting's side** (2.3.0 source, doc DB `freerouting-2-3-0-structure-java`, `-layerstructure-java`, `-network-java`, `-net-java`):
  - `(type power)` sets `is_signal = false`, and the router never routes on such a layer. `signal` and `jumper` layers stay routable. KiCad writes a `mixed` layer as `(type signal)`.
  - A net counts as a plane net (`contains_plane`, which only buys cheaper vias) only through a non-signal layer's `use_net` or a `(plane …)`. Konnect strips every plane, so a net kept in the job is an ordinary net and is routed as traces.
  - A net left out of `(network …)` is invisible to the router, so nothing it routes connects that net's islands.
- **Change** (`specctra/native.rs`, `split_by_plane_layer`): a fully fanned plane net leaves the job only when at least one of its inner pours is on a layer that stays a solid plane (not `mixed`). Nets whose inner pours are all on `mixed` layers stay in the job and are reported.
  - A net that also has a pour on a `power` layer still leaves the job: the solid plane joins every fan-out via.
  - On a board without `mixed` layers nothing changes.
- **Response:** `export_specctra_dsn` gains `kept_for_mixed_planes` and a warning naming those nets.
- **Tests:** `a_fully_fanned_net_on_a_power_plane_leaves_the_job`, `a_fully_fanned_net_on_a_mixed_layer_stays_in_the_job` (the real 4-layer fixture with +3V3 pads made fully fanned: all pins stay in the network and the manifest), `a_net_with_a_pour_on_a_power_layer_too_still_leaves_the_job`.
- **Live** (copy of the module board, signal routing stripped, GND/+3V3 fan-out locked):
  - In2 `power`: `left_to_planes: ["+3V3", "GND"]`, In2 `(type power)`, neither net in the DSN network (unchanged behaviour).
  - In2 retyped `mixed` with `add_layer`: `left_to_planes: ["GND"]`, `kept_for_mixed_planes: ["+3V3"]`, In2 `(type signal)`, +3V3 in the network.
  - Freerouting 2.3.0 on the mixed DSN (25 passes): 28 → 4 unrouted, 46 router-side violations; 112 tracks on In2, 3 of them +3V3. `apply_specctra_ses` rolled the import back for reasons outside this fix (the board's intent rules for the stripped USB pair and VBUS width, then Freerouting's 0.112 mm tracks against the 0.127 mm board minimum).
  - The same SES imported offline with `pcbnew.ImportSpecctraSES`, zones refilled, then `kicad-cli pcb drc --refill-zones`: the In2 pour is cut into 8 pieces, yet **+3V3 has 0 unconnected items**, because its own traces join the pads. The 4 unconnected items left are 2 GND (J2/J7 pad 5 to their vias), 1 VBUS and 1 USB_D_P, all outside this fix.
  - Not measured: the same route with the old behaviour, for a side-by-side count. The Pass 13 record (five +3V3 islands left unjoined) is the baseline.

### CPL completeness ignores footprints that are not placements

- **Problem:** the schematic BOM lists a pads-only footprint (the Tag-Connect J3), but KiCad's position file omits it (`exclude_from_pos_files`), so `export_manufacturing_package` for JLCPCB reported "missing from CPL [J3]" plus an unsourced BOM row, and the package read INCOMPLETE. `allow_unsourced` only silenced the second warning.
- **Which footprints the position file omits:** KiCad 10.0.8 `PLACE_FILE_EXPORTER::GenPositionData` (doc DB `kicad-10-0-8-place-file-exporter`) skips `exclude_from_pos_files`, and with Konnect's `--exclude-dnp` also `dnp`. Konnect already drops `exclude_from_bom` rows from the JLCPCB CPL. KiCad never skips `board_only`, so `board_only` counts only alongside another exclusion attribute, or on a footprint with no pads (a logo, reported as `board_only` + `no_pads` and dropped from the CPL). A real part placed without a symbol (`board_only` with pads) is still a placement and still reported "missing from BOM".
- **Change** (`tools/manufacturing.rs`):
  - `not_placed_footprints` lists every footprint carrying one of those four attributes, with the attributes as reasons.
  - `drop_unplaced_bom_designators` takes those designators out of the JLCPCB BOM (whole rows, or one designator of a grouped row, with a Qty column kept in step), so they need no LCSC number and the BOM and CPL match. The file is rewritten through the verified-publish path.
  - A row that carries an LCSC number is left alone: a sourced part whose footprint is excluded from placement is a real inconsistency. The BOM/CPL mismatch warning now names the attribute that hides it.
- **Response:** `not_placed: [{reference, reasons, removed_from_bom}]`, and a non-blocking `notes` array with one line per designator removed from the BOM (and its attributes). The summary names the removed designators. Neither affects `complete`.
- **Tests:** `cpl_bom_exclusion_tests` (8): attribute reading, the J3 case end to end (BOM rewrite, LCSC check, designator match, notes, report), grouped rows and quantity, sourced rows still failing with the reason, a `board_only` part with pads staying a placement ("missing from BOM [C99]"), pad-less and excluded `board_only` footprints, untouched BOM without exclusions.
- **Review fix:** the first version dropped every `board_only` footprint from the CPL, which would have marked a package complete while a symbol-less real part was never placed.
- **Live** (copy of the Ethernet board, pcbnew open): without `allow_unsourced`, `complete: true`, no warnings. `not_placed` lists FID1–3 (`exclude_from_bom`), H1–4 and J3 (`exclude_from_pos_files`, `exclude_from_bom`); only J3 was in the schematic BOM and was removed from it. The BOM is otherwise identical to the board's last package apart from parts removed from the design since.

### Bottom-side `add_board_text` is mirrored

- **Problem:** text on B.SilkS, B.Cu, B.Fab and the other back layers was written unmirrored, so it read backwards from the bottom.
- **KiCad's behaviour:** its text tool sets `m_Mirrored = IsBackLayer(layer)` (doc DB `kicad-10-0-8-drawing-tool`), and the file form is `(justify mirror)` inside `(effects …)` (`kicad-10-0-8-eda-text`).
- **Change** (`tools/pcb_board.rs`): `board_text_mirrored` mirrors text on any `B.` layer by default; the IPC path sets `TextAttributes.mirrored`, and the file fallback writes `(justify mirror)`. A new optional `mirror` argument overrides the default. The response reports `mirrored`.
- **Tests:** `bottom_side_board_text_is_mirrored_in_the_file` (8 layer/override cases, parsed back), `bottom_side_board_text_is_mirrored_over_ipc` (the BoardText sent in `CreateItems`, and the file left untouched).
- **Live** (copy of the Ethernet board): over IPC, B.SilkS and B.Fab text saved by pcbnew as `(justify mirror)`, F.SilkS text without; through the file fallback (KiCad closed), B.SilkS and B.Cu text. `pcbnew.LoadBoard` reads `IsMirrored()` true for all four back-layer texts and false for both front ones, and `kicad-cli pcb export svg` loads the board.

## Pass 18: plane-connection check

Code: `design_intent.rs`, plus doc updates. Pass 17 is on another branch, so the number is left free.

- **The rule** (user, 2026-11-19): an SMD pad with a ground connection must drop straight to the ground plane through a via, with no long trace, unless documentation says otherwise (an analog/digital ground split, for example). Konnect applies this to every plane net, GND first.
- **Why a check was needed:** `fanout_to_plane` skips pads that already have a track or via. A GND pad that the autorouter, or a hand route, reached first through a long trace therefore passed silently.
- **Check `plane_connection`:** `check_design_intent` runs it for every SMD pad on a plane net. A plane net is one with an inner-layer zone (the `fanout_to_plane` default) or an intent `plane` net that has a zone.
  - **Path search:**
    - It reuses `net_graph` and its Dijkstra. `shortest_from` is a variant whose weight also sees the step's nodes, so a path can be blocked through a node.
    - It searches from the pad to the nearest via (or through-hole pad) that lands on a zone layer of the net other than the pad's own. "Lands" means the zone's fill reaches the via (the zone outline when the file has no fill).
  - **Reported per pad:**
    - `stub_mm`: the connecting trace, meaning track outside the pad and outside the target via's annulus. A via in the pad is 0, a via butted against the pad is about 0.
    - `vias`, the target via and the layers it lands on, `est_inductance_nh` (Σ L′·len over the connecting trace, through the `LcSum` factored out of `tie_path`), `connection`, and `through_pads`.
  - **Statuses:**
    - **Pass:** `stub_mm` ≤ limit.
    - **Fail `long_stub`:** the stub is over the limit.
    - **Fail `no_via`:** the track graph finds no path to a plane via. The detail says "the track graph finds no path", not "unconnected".
    - **Fail `daisy_chain`:** the pad reaches the plane only through another part's pad copper. The search runs first with foreign-pad copper blocked; a through-hole pad that is itself a way down is not blocked. UG483 calls for one via per land.
    - **Unverified `none`:** nothing touches the pad yet (not routed).
  - **Same-layer pour:**
    - A pad joined to a filled pour of its net on its own layer passes, with `connection: pour`, when a via landing on another zone layer sits in the same pour island within the limit. The distance is a straight line from the pad edge to the via edge, and the detail gives the reason: a pour is far wider than a trace, so this is a real plane connection.
    - It also passes when the pour's layer is the net's only zone layer, because then the pour is the plane.
    - It fails when the nearest such via is beyond the limit.
    - It is `unverified` when the zone has no fill in the file.
  - **Shared vias** follow the plane regime (see *Review fixes* below): capacitor–capacitor fails, capacitor–device fails on opposite sides or with closely spaced planes and passes as optimal with widely spaced planes, and an unknown regime warns.
  - **Via-in-pad warning:** a via whose annulus overlaps the pad of a 2-pad part with a shorter side under 1 mm (0402/0603) still counts 0 mm electrically, but adds a `warnings` entry. An open via wicks solder and can tombstone the part, and the board file does not record fill/cap. Source: Eurocircuits PCB assembly guidelines, tombstoning (https://www.eurocircuits.com/pcb-assembly-guidelines-tombstoning/), not in the doc DB (blocked); the thresholds are a Konnect judgement.
  - **Summary:** `check_design_intent` returns `plane_connection` with a per-net count by status and the 5 worst failing pads. `summary` counts `excepted_pass`, `excepted_fail` and `excepted_unverified`.
- **Limit:**
  - Default: `max_stub_mm` = 0.5 nH ÷ L′ of a 0.3 mm outer trace, floored to 0.1 mm. That is **1.5 mm** on JLC04161H-7628 (L′ = 0.330 nH/mm). The fallback without an outer line model is 1.0 mm.
  - **No source gives a length; the default is a Konnect judgement:**
    - AMD/Xilinx UG483 v1.14 [`xilinx-ug483-7series-pcb`]: p.24 "Vias should be butted directly against the pads"; p.30 "When possible, a connecting trace should not be used and the via should butt up against the land"; never share vias between capacitors and "maintain a one-to-one ratio of lands to vias". Table 2-5 gives ≤ 0.5 nH ESL for 0603/0805 MLCCs, which is the source of the budget: the connecting trace adds no more than one small capacitor's own ESL.
    - TI SLUA457 [`ti-slua457-decoupling`]: "place a via near the VSS pin to a ground plane layer" (no number).
    - LearnEMC, "Power Bus Decoupling Guidelines … Closely Spaced Power Distribution Planes" [`learnemc-decoupling-closely-spaced-planes`]: "Never use traces! Locate the vias adjacent to the mounting pads"; "If there is no room for the via adjacent to the pad, then move the whole capacitor"; "Do not let high-frequency decoupling capacitors share a via with an active device". No number.
  - A web search found only blog rules of thumb, so they are not cited. Intel's mounting-inductance page (683073) returned a 404 redirect. ADI MT-101 and ADI's exposed-pad design note returned 502 even after analog.com was allowed.
  - **Overrides:** `max_plane_stub_mm` per net, then intent-wide, then the default. Each check's `required.source` says which one applied. A limit that is not a positive finite number (a hand-edited file) gives `unverified`, `invalid_limit`, never infinity.
  - **`fanout_to_plane` stays at 2.5 mm:**
    - Its `max_stub` is measured pad centre to via centre, and the planner already takes the nearest clear site.
    - On the three saved boards every fan-out stub is within the new limit: the longest passing connecting trace is 1.40 mm, with a median of 0.1 mm.
    - In theory, 2.5 mm centre to centre on an 0402 pad is about 1.9 mm of connecting trace, so a fan-out made at the very end of its range would fail this check. That is left visible rather than made more restrictive without evidence.
- **Exceptions are structured specs, not waivers** (user request, 2026-11-19):
  - **Form:** `plane_exceptions` is a list of `PlaneException`, a serde-tagged enum (`kind`, `deny_unknown_fields`). Every kind has a mandatory `source` and an optional `reason`. A new kind is one variant plus one arm in `evaluate_plane_exceptions`.
  - **Every kind is checked:**
    - Each covered pad gets `excepted_pass`, `excepted_fail` or `excepted_unverified` under the kind's alternative rule, with that rule's measurements in `measured.exception`. The detail also says what the plain plane rule would have given.
    - Each exception gets a `plane_exception` check.
    - Covered pads on nets that are not plane nets (`no_plane`) are reported too.
  - **`switching_hot_loop`** `{regulator, input_caps, pgnd_pins, max_path_mm?, min_vias?}`:
    - Each input cap's PGND-net pad must join a PGND pin with 0 vias within `max_path_mm`, either by the routed path (`tie_path`) or through a shared filled pour (pad-edge distance).
    - The default path is 1 nH ÷ L′ (0.3 mm outer), about 3.0 mm: a Konnect judgement reusing the core-regulator budget.
    - The PGND node needs `min_vias` (default 2, Konnect judgement) plane vias within the plane-stub limit of the PGND pins or the regulator's PGND pads (thermal pad).
    - Source: TI LMR33630 §10.1 [`ti-lmr33630-layout`]: "the most critical PCB feature is the loop formed by the input capacitor … and power ground"; caps "as close as possible to the VIN and GND terminals"; "an array of heat-sinking vias" to the thermal pad.
  - **`crystal_local_ground`** `{crystal, load_caps, vss_pin, max_path_mm?}`:
    - The load caps' and the crystal's pads on the VSS net must join `vss_pin` within the crystal tie's `max_path_mm` (6 mm since Pass 19). Vias are reported, not failed.
    - Source: ST AN2867, cited by title and flagged as not retrieved (st.com unreachable). It is opt-in, because guidance is mixed (guard ring versus plane).
  - **`split_ground`** `{analog_net, digital_net, tie: "REF.PAD|REF.PAD" | REF, converter?, max_tie_mm?, allowed_bridges?}`:
    - There must be exactly one tie between the nets. Every part with pads on both nets counts as a tie (net ties, 0 Ω, beads, solder bridges, jumpers, connectors), besides the named tie and converter. Capacitors and parts listed in `allowed_bridges` are not counted; they are listed in `other_parts_on_both_nets`.
    - A tie given as a part needs `converter`, and is refused without one.
    - A tie part must be within `max_tie_mm` (default 5 mm, Konnect judgement) of `converter`. Without `converter` the position is `unverified`.
    - `analog_net` pads are plane-checked against that net's own zones.
    - Sources: Johnson [`johnson-edn-adc-grounding`]: one connection "underneath the ADC, and nowhere else". The note also cites ADI MT-031 by title (not retrieved: analog.com returns 502) for its current preference for one solid plane with partitioned placement.
  - **`no_plane`** `{net, star_point?, max_path_mm?}`:
    - Each SMD pad must reach `star_point` by its own trace, a routed path that does not pass through another part's pad copper.
    - Without `star_point` the pads are `excepted_unverified` ("the plane rule does not apply").
  - **`vendor_reference_ground`** `{pad, via_pin, max_path_mm?}`: the pad joins the named chip ground pin on its own layer with 0 vias (the hot-loop 0-via search; default 1 nH ÷ L′, about 3.0 mm) instead of having its own plane via. Source: [`nordic-nrf52840-ops-v0-5`] §56.8, "It is not directly connected to the ground plane, but grounded via VSS_PA pin F23. This is done to create additional filtering of harmonic components." Test: `vendor_reference_ground_joins_the_named_chip_pin_on_its_own_layer` (pass; fail through vias; fail when not joined).
  - **`datasheet`** `{pad, net?, rule}` (`pad` required, so a net-wide waiver is refused): the matched pads (plane nets, or the named net) are `excepted_unverified`, and the rule is echoed back.
  - **Validation:**
    - Schema-level: a source is required; pins must be `REF.PAD` and parts `REF`; lists must not be empty; limits must be positive.
    - Against the board: parts, pins and nets that the saved board lacks are refused by `set_design_intent`, and reported as a failing `plane_exception` check by `check_design_intent`.
  - Existing intent files deserialize unchanged; a test covers this.
- **`net_graph` connectivity:** prompted by the independent Pass 16 review, three joins were added. They also affect `tie_path` and `voltage_drop`, and all their existing tests pass unchanged.
  - **Track end in a via's annulus:** a track node within the via radius plus its half width joins the via. On the Ethernet board, C49.1's track ended 0.0125 mm off a via centre, and the 0.01 mm snap had made that a false `no_via`.
  - **Overlapping track nodes:** superseded by Pass 19's grid join (every overlapping node joined at its real length). Track ends and vias still split a crossing segment within w/2 plus their own reach (end half-width, via radius).
  - **Track crossing a pad:** a track that crosses a pad without ending in it gets a node inside the pad. Tracks that end in a pad keep their centre convention, so `tie_path` lengths are unchanged.
- **Tests (first version):** `design_intent::plane_connection_tests` (19):
  - default limit and its citation;
  - a via beside the pad (0.3 mm stub and its L estimate);
  - via in pad (0 mm, with the tombstoning warning);
  - a long trace (9.4 mm, fail), per-net and intent-wide overrides;
  - no via, a via outside the plane zone, and an untouched pad (`unverified`);
  - daisy chain through C2.2, fixed by the pad's own via;
  - a via shared with another part fails, while the same part's pads may share;
  - through-hole and non-plane pads ignored, a through-hole GND pad as a way down;
  - same-layer pour with a near via, a far via, and no fill;
  - off-centre via, off-centreline stub, end-to-end gap, and a track crossing the pad;
  - an invalid limit and unknown references;
  - one pass/fail test per exception kind (hot loop: path, via count, a detour through another layer; crystal: routed and unrouted; split ground: converter pins, a 0 Ω second tie, a capacitor not counted, a net tie near and far; no plane: own trace, through another pad, no star point; datasheet: rule echoed, source and rule required);
  - the worked JSON examples parse, while unknown fields, a missing source and an unknown kind are refused;
  - `set_design_intent` round trip, refusing a part the saved board lacks and a missing source;
  - old intent files load.
  - `cargo test -p konnect-core --lib` at 78af833: 1860 passed, 0 failed, 23 ignored (1841 before).
- **Offline sanity run** (saved boards, read-only, through a temporary ignored test that was not committed; existing intents, none with exceptions; default 1.5 mm limit; all three boards are widely spaced, In1–In2 1.075 mm):

  | Board | Plane pads | First version (78af833) | After the review fixes and the merge with Pass 19 |
  |---|---|---|---|
  | `eth_board` | 140 | 42 fail (24 `shared_via`, 12 `long_stub`, 6 `daisy_chain`) | 21 fail (13 `long_stub`, 5 `daisy_chain`, 3 `shared_via`) |
  | `stm32_nrf_module` | 60 | 18 fail (17 `shared_via`, 1 `daisy_chain`) | 1 fail (`daisy_chain`, C6.1 through C5.1, two capacitors) |
  | `stm32_demo` | 49 | 1 fail (`daisy_chain`) | 1 fail (`daisy_chain`, C9.1 through C10.1, two capacitors) |

  - **The 17 module `shared_via` results were false positives:** Dijkstra had given each pad its nearest via, even when a via of its own was free. With per-pad assignment every one of those pads has its own via.
  - **Ethernet board, worst pads:**
    - U1.99 (GND) reaches the plane through crystal Y4.2, over 17.8 mm.
    - U1.28 (+3V3): 9.3 mm. U9.2 (+3V3): 7.2 mm.
    - C5.1 (+3V3) through FB1.1: 4.6 mm. R20.2 through C36.2: 4.1 mm.
    - C49.1 (+3V3): 3.8 mm. C33.2: 3.6 mm. U4.1: 3.5 mm. U1.27: 3.5 mm.
  - **Daisy chains on the module and demo boards:** `fanout_to_plane` put a capacitor's via inside another capacitor's same-net pad. That is a fan-out bug for a later pass.
  - **Via barrels:** they come out at 0.085 nH (F.Cu to In1) and 1.0 nH (F.Cu to In2, for +3V3 pads). For +3V3 pads the barrel is larger than a 1.5 mm stub (about 0.5 nH).
- **Review fixes** (independent review; policy source-checked by the coordinator):
  - **Shared vias depend on the plane regime:**
    - **Spacing:** from the stack-up, the net's plane to the nearest plane of another net. It is reported as `required.plane_spacing_mm` and `required.regime` (`closely_spaced` ≤ 0.5 mm, `widely_spaced`, or `unknown`). The regime is `unknown` when there is no other plane, or when the stack-up is assumed (neither the board nor the intent declares one).
    - **Capacitor–capacitor:** always fails (UG483 p.29 [`xilinx-ug483-7series-pcb`]).
    - **Capacitor–device, same side:**
      - closely spaced: fails ("Do not let high-frequency decoupling capacitors share a via with an active device" [`learnemc-decoupling-closely-spaced-planes`]);
      - widely spaced: passes, `shared_via_ok`, noted as optimal ("If the decoupling capacitor can be located near enough to the active device to share the same via, this is optimal" [`learnemc-decoupling-widely-spaced-planes`]).
    - **Opposite sides:** fails in both regimes.
    - **Unknown regime:** passes with a warning.
    - **Other pairs:** pass with a warning; no source covers them.
    - **Part kinds:** read from the reference: C is a capacitor; U, IC and Q are devices.
    - **Power-net daisy chain:** a supply pin reaching the plane through its own capacitor's pad, within the stub limit, is judged the same way (`shared_pad_ok`). The stub limit still applies to the capacitor's own pads ("under no circumstances should a trace be used between the decoupling capacitor mounting pads and the vias").
  - **Per-pad via assignment (HIGH):** every in-limit way down is collected per pad, and vias are assigned greedily, pads with the fewest choices first. Pads of one part may share. Sharing is judged only for a pad that has no via of its own left.
  - **`split_ground` ties:** every non-capacitor part on both nets counts as a tie (solder bridges, connectors, jumpers, 0 Ω), unless it is listed in `allowed_bridges`.
  - **`datasheet` needs `pad`:** a net-only exception would waive a whole plane net, so it is refused.
  - **Real pad shapes:**
    - Circle, oval and roundrect pads are sampled into a convex outline (`CopperPad.outline`, `fanout.rs`).
    - That outline is used for pad joins, crossing splits, stub clipping and pour contact.
    - Tie distances and placement still use the rectangle.
  - **Plane layers:**
    - A zone layer is a plane of its net when its copper covers ≥ 25 % of the board's Edge.Cuts box (Konnect judgement), or when the intent names it in the new net field `plane_layers`.
    - A `plane` net with no covering layer uses all its zone layers.
    - Only vias landing on plane layers count. A small inner pour (+5V under a regulator) no longer makes a plane net, and a via onto a B.Cu island is no way down.
  - **Hot loop:** the 0-via search runs with via barrels at infinite weight (`tie_path_with`), so a shorter via path cannot hide a valid same-layer path.
  - **Exposed pad:** a path through an IC's large pad (short side ≥ 2 mm) and its own vias passes with a warning, not as a daisy chain.
  - **Via inductance (information only):** `est_via_nh`, the barrel from the pad's layer to the nearest plane layer it lands on, from Pass 19's `barrel_nh` (Johnson [7.9], the cap value with no return via). The pass/fail limit is still on the connecting trace alone. Via inductance is not counted against it, even though the barrel down to In2 can outweigh the trace for +3V3 pads.
  - **Performance:** path reconstruction stops 5 mm past the limit. The Ethernet board takes about 0.6 s in a debug build.
- **Merge:** `tier1-review-fixes` (Passes 17 and 19) is merged into this branch. Its `net_graph` grid join is kept, with the pad-outline fix on top. `layer_distance` (Pass 19) is kept; this pass's version is renamed `plane_distance` (`None` for the same layer).
- **Tests after the fixes:** `plane_connection_tests` has 27:
  - two capacitors on one via fail, but only the one left without a via;
  - a pad with a via of its own passes even when a neighbour routes to that via;
  - a capacitor sharing a device's via under the widely spaced, closely spaced and unknown regimes, and on opposite sides;
  - a supply pin through its capacitor's pad (widely spaced passes, closely spaced fails), and an exposed pad as a way down;
  - the tombstoning warning: an overlapping annulus warns, a QFN pin does not;
  - plane coverage, an island via, and an intent `plane_layers`;
  - a round pad: a corner end and a grazing track do not join, an end inside does;
  - the hot-loop 0-via path;
  - `split_ground` with SB, J and W parts and `allowed_bridges`;
  - a net-only `datasheet` exception refused.
  - `cargo test -p konnect-core --lib` after the merge with Pass 19: 1897 passed, 0 failed, 23 ignored.
- **Limits and what is not verified:**
  - Via inductance is reported (`est_via_nh`, information only) but not counted against the limit; `est_inductance_nh` covers only the connecting trace.
  - Part kinds (capacitor or device) are guessed from the reference prefix, and the greedy via assignment is not an optimal matching.
  - The regime uses the nearest plane of another net. A board with a single plane net gives `unknown`.
  - Pour paths are measured as straight lines, not through the fill geometry.
  - Thermal-relief spokes count as connections when the fill polygon touches the pad.
  - `zone_copper` expands `*.Cu` and `F&B.Cu` but no other wildcards.
  - Nothing has been checked against a live KiCad session or against KiCad's own connectivity; the board results above have not been verified by hand, apart from C9/C10 and C49.

- **Final-review fixes:**
  - **M1:** a tie's plane leg (`plane_leg`) now reads the zone's filled copper (`zone_copper`), as `plane_connection` does. A zone with no fill in the file falls back to its outline; the leg is then a lower bound and the tie is `unverified` ("has no fill in the file").
  - **M2:** a crystal (pF budget) leg with track that has no reference plane is never a pass. It fails above the length guide, and is `unverified` below it, as the inductive branch already was.
  - **M3:** a through-hole pad used as the way down is owned like a via. Two capacitors reaching the plane through one connector pin are judged as sharing (capacitor–capacitor fails). The pad's own part may always use it.
  - **M4:** a capacitor sharing with a connector pin (J, CN, P, X) fails (UG483's one via per land). With a part Konnect cannot classify, the result is `unverified` (`shared_via`, or `shared_pad` for a chained path). Sharing between non-capacitors still passes with a warning.
  - **L1:** the Specctra partial-pour guard (`solid_plane_reaches_every_drop`) reads `filled_polygon`s. An unfilled pour, or a fill that misses a via or through-hole pad, keeps the net in the routing job.
  - **L2:** `via_shared_with` is listed on every pad using a way down, the first owner included.
  - **L4:** with no plane nets, `plane_connection` in the response says so ("no plane nets found").
  - **L5:** a `split_ground` whose tie is a part needs `converter`; it is refused on load without one.
  - **L6:** docs corrected (crystal 6 mm, split-ground tie list, pad shapes).
  - Tests: `a_crystal_leg_without_a_reference_plane_is_not_a_pass`, the unfilled-outline case in `a_leg_through_the_plane_is_measured_stub_via_plane_via_stub`, `a_through_hole_pad_is_owned_like_a_via` (covers L2 too), `a_capacitor_sharing_with_an_unclassified_part_is_unverified_and_with_a_connector_fails`, `a_split_ground_tie_part_needs_a_converter_and_an_empty_board_says_so`, and the unfilled and voided cases in `a_partial_pour_on_a_solid_plane_does_not_take_the_net_out_of_the_job`.

## Pass 19: Tier 1 review fixes (second independent review)

Code: `design_intent.rs`, `eecalc.rs`, `specctra/native.rs`, `pcb_export.rs`. Built on Pass 18's branch (its `net_graph` joins and `NetGraph::pos` are used, not replaced). New sources in the document database: `johnson-sigcon-via-inductance`, `johnson-sigcon-via-inductance-2` (Howard Johnson's two "Via Inductance" newsletters; the formulas on those pages are images and are transcribed, with the check against his table, at the top of the stored text).

Principle: a `pass` is only given for what was measured. A leg that cannot be measured, a limit that does not resolve, a pour that is not filled: `unverified`, with the reason.

### `tie_path` judges every leg, against the budget itself

- **Every leg counts (review B1).** The check used to keep the shortest path over the nets a part shares with its target, so a crystal with a 4 mm XI and a 44 mm XO passed. Now:
  - `crystal`, and ties with only `max_path_mm` / `max_vias`: every shared net is a leg and each must meet the limits. A plane net of a tie without `pin` is `not_judged` (its connection is each pad's via, Pass 18's `plane_connection`).
  - `decoupling`, `core_regulator_cap`: the loop. Every net of the part is a leg to the target: the pin's net to the pin, the other net (the return) to any pad of the target on it.
- **Budget, not a length proxy (review D1).**
  - Crystal: Σ C′·len of the leg (+ 0.4 pF per via, Johnson's measured figure for one geometry) against 0.5 pF, and the leg's length against a flat 6 mm guide. The guide is no longer the budget turned into millimetres, which on a board with a distant plane came to 12 mm (review D2).
  - Decoupling kinds: the legs' inductances add up to `loop_inductance_nh`, compared with the budget. No default path limit; `max_path_mm` and `max_vias` still apply when set (`max_vias` defaults to 1 on a leg routed as tracks).
- **Via barrels and the plane are in the estimate.**
  - Barrel: (μ/2π)·h·ln(s/r), h the barrel length the path uses, r the drill radius, s the distance to the nearest via of another leg of the same tie, at most 2e·h. With no other via this is Johnson's formula [7.9], 5.08·h·[ln(4h/d) + 1] nH (inches), which he calls a gross approximation; with one it is half of his via-pair loop (μ/2π)·h·2·ln(s/r), which his second newsletter checks against measurement.
  - Plane between two vias: (μ/2π)·h·ln(span/r) per leg, h the distance to the nearest other plane. This is the spreading inductance of Xilinx UG483 Table 2-10 (μ0·h per square).
- **A leg through the plane is measured (review D4, tie side).** Where a net has a pour on an inner layer, a leg may be: pad → tracks → via into the pour, the plane, via → tracks → pin. A via counts only inside the zone's outline. The leg used is the lower-inductance of this and the routed track path. The per-pad rule (every pad its own via within a stub limit) stays Pass 18's `plane_connection`.
- **Budgets are Konnect judgements, and say so.** Loop budgets: `decoupling` 6 nH, `core_regulator_cap` 5 nH. No cited source gives a whole-loop number (UG483's 0.3–4 nH covers the capacitor's own lands, traces and vias only). The figures are the 2 nH / 1 nH of supply track the check allowed before, plus the vias and plane of a loop on a 1.6 mm four-layer board with a 1 mm core, which come to 3–4 nH however close the parts sit. A result near the budget should be read with its per-leg breakdown.
- **Verdict.**
  - `fail`: the measured part already exceeds a limit, and no unmeasured copper could shorten it.
  - `unverified`: a leg has no measurable path; a leg runs where no reference plane gives a line model (its inductance is not modelled; over the 6 / 3 mm guide it fails); a failing leg is on a net with a zone the check did not measure (an outer-layer pour, or a through-hole pad sitting in the plane).
  - `pass`: every leg measured and modelled, within every limit.
- **Output.** `measured.legs[]`: `net`, `status`, `detail`, `carried_by` (`tracks` / `plane`), `from_pad`, `to_pad`, `path_mm`, `vias`, `via_barrel_mm`, `layers`, `plane_span_mm`, `track_inductance_nh`, `via_inductance_nh`, `plane_inductance_nh`, `est_inductance_nh`, `est_capacitance_pf`, `unmodelled_mm`. The top-level fields describe the governing leg (the failing one, else the longest). `loop_inductance_nh` for the decoupling kinds. `required`: `budget_pf` / `budget_nh`, `max_path_mm`, `max_vias`, `unmodelled_path_mm`, `sources`.

### Limits and defaults

- **No limit is never a pass (review B2).**
  - `load_intent` validates the file as `set_design_intent` does, so `get_`, `apply_`, `check_design_intent` and `plan_tie_placement` refuse a hand-edited file with a tie that has no limit, an unknown `kind` or `standard`, or a non-positive number. Before Pass 16 serde refused a tie without `max_mm`; Pass 16 made the field optional and the file then resolved to an infinite limit that always passed.
  - `TieLimits.max_mm` is `Option<f64>`: with nothing to resolve the `tie` check is `unverified` and the placement plan skips the tie.
- **Placement defaults per kind (review D3):** `crystal` 6 mm (its length guide), `decoupling` and `core_regulator_cap` 2.5 mm pad edge to pad edge. Konnect judgement, the same figure `place_decoupling` uses for a 100 nF capacitor; no cited source gives a number. A bulk capacitor needs an explicit `max_mm`. The default used to be the path limit, about 5.8 mm for `decoupling`.
- **Pair length (review B5):** `max_length_mm` set on one net of a pair applies to its partner too.
- **Full-speed USB (review D6):** `usb2_fs` no longer takes TI's 50 mil skew, a high-speed layout number; its skew comes from the edge-rate rule (10 % of 4 ns, tens of millimetres). `usb2_hs` is unchanged.
- **IPC-2152 (review D6):** "0.5 oz inner copper: the half-ounce internal fit applies" moved from `warnings` to `assumptions`.

### `net_graph` connectivity (review B3)

Pass 18 had already made the graph join copper that overlaps without sharing coordinates (a track end in a via's annulus, ends a few hundredths apart, a stub off a trunk's centreline, a track crossing a pad). Reviewed here and extended in one place:

- **Found:** the rule that joined a dangling track end to its *nearest* overlapping node failed when the end's last piece was shorter than the gap to the other track: the nearest node was then the end's own neighbour, and the two tracks stayed apart. A track corner (not an end) touching another track was not joined at all.
- **Change:** every track node is joined to every track node of its layer whose copper overlaps it ((w1 + w2) / 2 apart or less) and that it has no edge to, by a `Track` edge as long as their distance (a grid keeps this near-linear). Because the join has its real length, joining the close nodes of one finely segmented track cannot shorten a path below the straight line through copper that is there. Via-annulus and pad joins stay Pass 18's zero-length `Pad` edges.
- Pads: in Pass 19 they were still rectangles; Pass 18's review fixes (merged after it) join copper by the real circle, oval or roundrect outline.
- The overlap rule is copper overlap, a little wider than KiCad's "end inside the other item".

### Specctra export

- **Partial pours (review B4).** A fully fanned plane net now leaves the routing job only when its pour on a solid plane layer lies under every via and through-hole pad of the net (`solid_plane_reaches_every_drop`, by the zone outline). A net with a small pour on a `power` layer and its main pour on a `mixed` layer used to leave the job and get its main pour cut. Response: `kept_for_partial_planes` and a warning.
- **Renamed layers (review B6).** The review suspected a board with renamed inner layers was routed with its planes silently ignored. It is not: `lower` already refused it ("names layer 'X', which is not a copper layer of the board"). The message now says what to do (restore the standard layer names) and lists the board's copper layers; a test pins the refusal.
- **Kept plane nets (review D5).** The export warning now says what to check after the import. Not done: routing kept plane nets at a power width (the net class decides; give the plane net `current_a` and apply the intent).

### `plane` check (review D5)

- Counts the pour's filled pieces per layer from the board file (`filled_polygon`): `measured.filled_pieces`, with `track_length_mm` and `narrowest_track_mm` of the net's own tracks.
- `unverified` when the zone is not filled in the file (it joins nothing yet), and when an inner layer holds more than one piece (the pieces are joined only through vias or tracks; whether they are joined is DRC's unconnected-items check, and the current through those links is not computed). `pass` only for a zone filled in one piece on every inner layer it is on. Outer-layer pieces are reported, not judged.
- A plane net with `current_a` now gets the `track_width` check on its tracks (it used to skip every other check).
- Needs a refilled, saved board: nothing here refills zones.

### Tests

- `design_intent::second_review_tests` (15): pinless crystal with unequal legs; an invalid intent file through `load_intent` and `get_design_intent`; a tie with no limit; the six connectivity cases with their lengths and two that must not join; `net_graph` reaching a pad a track only crosses; segment clipping; Johnson's published via values and formula [7.9], and UG483's pH/square; a crystal judged on pF (over budget inside the guide, under budget, over the guide); the decoupling loop (two track legs, pinless, return leg missing, proven failure, a wide 7 mm pair that passes); via barrels in the loop; a leg through the plane with every term checked against its formula, a missing via, a via outside the pour; a loop with no reference plane; pair length; full-speed USB skew; filled pieces of a plane.
- `specctra::native`: `a_partial_pour_on_a_solid_plane_does_not_take_the_net_out_of_the_job` (unit cases and the real fixture with the +3V3 outline shrunk), `a_renamed_layer_is_refused_with_the_reason`.
- Changed: `tie_kinds_give_budgets_and_placement_defaults_and_user_values_win` (was `…derive_path_limits…`), `a_tie_without_a_pin_must_meet_the_limit_on_every_shared_net` (was `…takes_the_shortest…`, which pinned the B1 behaviour), the plane assertion in `checks_measure_ties_lengths_widths_and_drop` (an unfilled zone is `unverified`).
- `cargo test -p konnect-core --lib`: 1889 passed, 0 failed, 23 ignored.

### Offline check on the three saved boards (read-only, no KiCad)

- **Intent files as saved** (no tie `kind`): every Pass 16/17 check kind gives the same counts as before. Ethernet 85 pass / 4 fail / 6 unverified, STM32 demo 27 / 0 / 0, module 28 / 0 / 2. Both plane nets on all three boards are filled in one piece.
- **With kinds set in memory** (capacitors `decoupling` or `core_regulator_cap`, crystals `crystal`, no `max_mm`), `tie_path` before → after:

| Board | Before (pass / fail / unverified) | After |
|---|---|---|
| Ethernet (35 ties) | 23 / 4 / 8 | 26 / 9 / 0 |
| STM32 demo (11) | 2 / 0 / 9 | 11 / 0 / 0 |
| Module (14) | 12 / 1 / 1 | 13 / 1 / 0 |

  - The unverified results were capacitors on plane nets; all are now measured through the plane.
  - Ethernet failures: C5 (11.5 nH), C25 (7.2), C12 (6.7), C21 (6.5), C20 (6.3), C14 (6.2), C17 (6.1), C10 (6.01), and C16 VCAP2 (5.1 against 5). Four of them failed before on length; C5, C10 and C25 were unverified; C16 and C17 passed. C10, C16 and C17 are within 3 % of a budget that is a judgement.
  - Loops of capacitors that pass measure 2.3–5.6 nH.
  - `tie` placement with the 2.5 mm default: Ethernet 37 pass / 4 fail (was 40 / 1 against the path limit).
- Time: Ethernet 270 checks in 0.26 s (debug build), with one graph per net shared by all ties.

### Not done, or not verified

- Nothing was run against KiCad: no live export, no refill, no DRC comparison of the connectivity joins.
- The inductance model is an estimate from closed-form terms. It was checked against the published numbers it comes from, not against a field solver or a measurement of these boards.
- A leg whose pad is a through-hole pad sitting in the plane, or that is carried by an outer-layer pour, is not measured (`unverified`).
- The plane leg reads zones by outline: clearances, thermal reliefs and cuts inside the outline are not seen.
- Pads in the graph: superseded by Pass 18's real pad outlines (merged after this pass).
- Kept plane nets are not routed at a power width, and pour pieces are counted, not traced for which pads each piece serves.


## Pass 21: Tier 1 third-review fixes

Code: `design_intent.rs`, `specctra/native.rs` (`solid_plane_reaches_every_drop` only), `freerouting_mcp.rs`, `tools/integration.rs` (two local additions to the `route_specctra_dsn` response), `konnect-sexp/src/board.rs` (`NetTable`). An independent read-only review of Passes 14–19 (`e7a8027..5813f87`) listed 12 findings. Each was checked against the code before it was fixed; all 12 held. Every fix has a test that fails without it.

### High

- **#1 Same-layer joins check the layer.** `local_join`'s pour fallback compared 2-D outlines only. A `switching_hot_loop` input cap on B.Cu under a regulator whose PGND pin is on F.Cu, with a filled GND pour on B.Cu, came out `excepted_pass` with `max_vias = 0`; `vendor_reference_ground` and `crystal_local_ground` had the same hole. Now the pour joins only targets with copper on the pad's layer (`t.layer == from.layer || !t.smd`), and a 0-via rule with the pad on the other side from every target fails at once ("no same-layer join without a via").
- **#2 The crystal budget is the whole node.** AVR186's "XTALIN to ground: 1pF" is the pin's parasitic capacitance [docdb microchip-avr186-oscillator-layout], so the 0.5 pF trace share is compared with Σ C′·len over every track of the net plus 0.4 pF per via of the net, not with the Dijkstra path alone. A 3 mm path with a 15 mm stub left beside it passed at about 0.3 pF; it now fails at about 1.5 pF. The 6 mm path guide stays. Leg output adds `net_capacitance_pf`, `net_track_mm`, `net_vias`, `net_unmodelled_mm`; `est_capacitance_pf` stays the path's share.

### Medium

- **#3 Pads join overlapping copper.** A pad joined a graph node only within 0.02 mm of its outline, and via annuli were joined only to track nodes. A via butted against the land with no trace, which UG483 p.30 asks for ("the via should butt up against the land" [docdb xilinx-ug483-7series-pcb]), came out `unverified` "not connected", or a false `long_stub` / `daisy_chain`. Now a pad joins every node on its layer within the node's reach of its outline: a via's radius at its centre, or half the widest track through the node.
- **#4 A way down must land on the fill, on its main piece.** `via_lands_on` read an unfilled zone by its outline, so a via into a plane with no fill in the file passed. It now returns how each layer is reached: `Main` (the largest filled piece), `Island` (only a smaller filled piece) or `Unfilled`. A pad's chosen way down (its via, a through-hole pad, a chained pad's via, or the pour's nearest via) that lands only on an island or an unfilled zone turns a `pass` into `unverified` with the reason (Pass 19's principle). The `switching_hot_loop` PGND vias count only on a main fill; with enough vias only counting the others, the result is `unverified`. Test fixtures that relied on unfilled planes now carry fills.
- **#5 Ways down are matched.** Each pad got a via by a greedy pass (fewest choices first). Now a bipartite matching by augmenting paths (Kuhn), with the existing ownership rules (pads of one part share freely; a part's own through-hole pad is always free), runs before any pad falls back to sharing. The review's counter-example A [V1, V2], B [V2, V3], C [V1, V2] now gives each its own via.
- **#6 Outer pours are judged when they are the plane.** The `plane` check judges outer-layer pieces when the net has no inner pour (a two-layer board): a B.Cu pour in 5 pieces was `pass`, it is now `unverified` with the pieces listed; `measured.judged_layers` is new. In `plane_connection`, a pad whose pour is its net's only plane layer must touch the main piece, or a piece a via or through-hole pad of the net reaches; a pad on an isolated island fails with the new connection `pour_island`. Another part's pad on the same island does not count: it joins nothing more.
- **#7 Plane legs try every plane layer.** `plane_leg` searched the far stub only on the near stub's plane layer. It now tries each plane layer the drops reach, both stubs on that layer, and keeps the lowest-inductance leg. An inner pour that a via of the net drops into, where `plane_leg` found no way through it from both ends, now counts as an unmeasured zone (`unverified`, not `fail`); an inner pour no via or through-hole pad of the net reaches carries nothing and does not. To keep that from hiding proven failures, a failure is now proven per net: a limit exceeded on a net whose zone was not measured is `unverified`, but the loop total still fails when the legs of the other nets alone exceed it, and a node over its pF budget fails whatever a zone does (more copper only adds capacitance).
- **#8 A plane split in pieces keeps its net in the routing job.** `solid_plane_reaches_every_drop` only asked that each drop touch some fill piece. Now pieces are joined when they touch on one layer or when one drop reaches both (a via only on the layers it spans; a through-hole pad on every layer), and every drop must reach the same joined piece. Otherwise the net stays in the job (`kept_for_partial_planes`), because nothing would route between the halves of a net dropped from the network [docdb freerouting-2-3-0-network-java].

### Low

- **#9 KiCad ≤ 9 nets.** `zone_copper`, `solid_plane_reaches_every_drop`, the arcs in `board_copper` and `pour_pieces` resolve `(net 3)` through the board's net table and `(net 3) (net_name "GND")` on zones: new `konnect_sexp::board::NetTable` (`net_table(tree).item_net(node)`).
- **#10 Freerouting's estimated score.** When the log has no stage-completed or optimizer line, `final_score` falls back to the last pass and `RoutingSummary.final_score_estimated` is now `true`. `route_specctra_dsn` reports it as `routing.final_score_estimated` and adds a warning sentence.
- **#11 Summary.** `plane_connection_summary.worst_failing` includes `excepted_fail` pads; each entry has a `status`.
- **#12 Tie distance by the true pad shape.** The `tie` check and `plan_tie_placement` measured pad edge to pad edge with the bounding rectangles (`corners`); they now use the real outline (two 1 mm round pads on a diagonal: 0.28 mm by rectangles, 0.70 mm by copper).

### Tests

- `design_intent::third_review_tests` (11), `specctra::native::…::a_split_plane_or_a_via_that_stops_short_keeps_the_net_in_the_job`, `freerouting_mcp::routing_log_tests::a_score_from_the_last_pass_is_marked_as_an_estimate`, `konnect_sexp::board::…::the_net_table_resolves_arcs_and_zones_in_every_format`. The 12 design-intent and Specctra tests were run against the unfixed `5813f87` code and each fails there for the reason it names; the Freerouting and `NetTable` tests exercise a new field and a new API.
- Changed: the `plane_connection_tests` fixtures (`checks_with`, `all_checks`, `regime_checks`) carry `filled_polygon`s, since an unfilled plane is no longer a pass (#4); `round_pads_join_by_their_real_shape` moves its corner track 0.03 mm out, because a 0.3 mm track 0.14 mm off the circle overlaps it (#3); `overlapping_copper_is_joined_where_coordinates_do_not_coincide` (a) measures 4.0 mm, its 0.3 mm jog lying on the pad's copper (#3); `a_leg_through_the_plane_is_measured_stub_via_plane_via_stub` moves its vias 0.8 mm off the pads, since at 0.5 mm their annuli overlapped the pads (#3); `a_crystal_leg_is_judged_on_its_capacitance` (message), `a_detour_fails_on_length_and_the_shortest_branch_counts` (the detour beside the tee now fails on the node's capacitance, #2).
- `cargo test --workspace --no-fail-fast`: `konnect-core` lib 1914 passed, 0 failed, 23 ignored (1901 before, + 13); `konnect-sexp` lib 216 passed (+ 1); every other target passes except `conformance_test::pin_anchored_labels_match_eeschema_orientation` (needs kicad-demos) and `konnect/tests/doc_tool_counts.rs` (4 tests: stale tool counts in DEV.md and tool-directory.md, the same at `5813f87`, untouched here; fixed in Pass 22). The design-intent tests ran three times in a row to rule out hash-order flakiness: ways down with equal stubs are now ordered by target as well as distance, so the matching gives the same answer every run.

### Follow-up: two false fails from #2 and #6 (review of this pass)

- **A. A crystal's ground is not an oscillator node.** With #2, a pinless `crystal` tie on a 4-pin can made every shared net a leg, and on a board where GND has no inner pour and no `plane` role (two layers, or GND poured only outside) the whole GND net went into the pF budget: XI 4 mm and GND 4 mm plus 25 mm of unrelated GND track failed with "GND: 2.964 pF > 0.5 pF on the whole node". AVR186's figures are for XTALIN and XTALOUT [docdb microchip-avr186-oscillator-layout]. A net of a pinless `crystal` tie is now `not_judged`, with the reason, when it has a zone, its role is `plane` or `power`, or its name (after the sheet path) contains `GND`, starts with `VSS` or is `0V`. The budget and the 6 mm guide apply to the remaining nets, the oscillator nodes.
- **B. A pour piece joined by a track is on the plane.** With #6, a pad on a small piece of its net's only plane layer failed `pour_island` unless the piece reached the main piece, a via or a through-hole pad directly; a track of the net from the piece to the main pour was ignored, though KiCad connects it. Now the net graph is followed (breadth-first) from the pad and from every track node on the piece; reaching a node on the main piece, a via, or a through-hole pad joins the piece. A track that ends nowhere still leaves it `pour_island`.
- Tests: `third_review_tests::a_crystal_ground_net_is_not_judged_as_an_oscillator_node`, `…::a_pour_island_joined_by_a_track_to_the_main_pour_is_on_the_plane`; both fail on `29f5940` (run against it) for the reported reason. `cargo test -p konnect-core --lib`: 1916 passed, 0 failed, 23 ignored.
- Not changed (noted by the reviewer): another part can take a part's own through-hole pad as its way down (C1 takes J1's through-hole GND pad), and the capacitor-and-connector sharing rule is then not applied to that pair. Fixing it changes who owns a through-hole pad and how sharing with a pad's own part is recorded, which is not a local change.

### Second follow-up: a false pass in B, a gap in A (review of the follow-up)

- **B. The island walk must end on the main piece.** The first follow-up stopped at the first via or through-hole pad of the net, and the older check from #6 counted any via or through-hole pad sitting on the island. On a net whose only plane layer is the pad's own, neither is a way to the plane: a track from an island to a via joined to nothing passed as `pour` (the reviewer's `zz_island_via_nowhere`). Now one breadth-first walk over the net graph starts from the pad and from every track node, via and through-hole pad on the piece, goes on through vias and tracks on any layer, and succeeds only at copper on the pad's layer that touches the main piece: a track node within its half width, a via's annulus, or a through-hole pad's outline. A via or through-hole pad on the island counts only when the walk goes on from it to the main piece. The per-node reach and pad index are computed once per net, not per pad. The #6 test that took a lone via on the island as joined now expects `pour_island`, and passes once that via is routed into the main piece.
- **A. Only a real ground is exempt.** "Contains GND" exempted oscillator nets such as `XTAL_GND_SENSE`. A ground name is now `GND`, a name ending in `GND` (AGND, DGND), starting with `GND`, starting with `VSS`, or `0V`. By name, a net is exempt only when it also reaches pads of a part other than the crystal, its target, and the load capacitors (capacitors with a pad on another net of the crystal). A ground that only closes the oscillator circuit is judged like the nodes. A zone or a `plane` / `power` role still exempts on its own. A pinless tie whose every shared net is exempt is `unverified` with each net's reason ("no net the part shares with the target is judged (GND: …)"), not the "plane net" wording.
- Tests: `third_review_tests::an_island_is_joined_only_by_copper_that_reaches_the_main_piece` (via nowhere, lone via, through-hole pad on the island only, a via routed on F.Cu down into the main piece, a via whose annulus touches the main piece) and `…::only_a_real_ground_net_is_exempt_from_the_crystal_budget` (`XTAL_GND_SENSE` judged and failing, `AGND` closing only the oscillator judged, `AGND` going on to another part exempt, the all-exempt reason). Both were run against `bfcefc4` and fail there for the reported reason. `cargo test -p konnect-core --lib`: 1918 passed, 0 failed, 23 ignored (one run had `schematic_placement_tests::native_placement_readback_requires_requested_values` fail once under load; it passed alone three times and in the full rerun).

### Not done, or not verified

- Nothing was run against KiCad: no refill, no DRC comparison of the new pad joins or of the island rule.
- The main piece of a plane layer is its largest filled polygon. A plane cut into two large halves joined through another layer gets `unverified` on the smaller half, not a pass.
- The pad-to-node join uses the node's reach; a track that passes beside a pad without a node near it (a long segment grazing the pad) is still not joined.

## Pass 22: grouped autoroute, per-net import, rip-up (Tier 2, item 1)

**Problem (WORKFLOW §3.1, §4.2):** routing was most of the time spent, and every failure cost a full cycle.
- The SES import was all or nothing: one length or width violation (USB_C 19.6 mm against 15 mm; VBUS at 0.112 mm against 0.15 mm) rolled back an otherwise good autoroute.
- There was no "route these nets again, keep the rest": a retry meant restoring a checkpoint, which needs KiCad closed (about 2 minutes).
- Freerouting ends every job `COMPLETED` with nets still open (Pass 15), so the router's word cannot decide what was routed.

**Sources (doc DB):**
- `freerouting-2-3-0-wiring-java` (`calc_fixed`): DSN `(type fix)` is `SYSTEM_FIXED`; `protect` is `USER_FIXED`. A wire whose net is not in the network is inserted with no net.
- `freerouting-2-3-0-seswriter-java` (`writeNet`): the session skips `SYSTEM_FIXED` items, so fixed copper never comes back in the SES. `USER_FIXED` items come back marked `protect`.
- `freerouting-2-3-0-network-java` (`insert_component`): a pin whose net is not in the network becomes a pin with no net, with the default class clearance; every net keeps clear of it.
- `freerouting-2-3-0-routersettings-java`: `ignore_net_classes` is `transient`, so it cannot be set through the API; no DSN form sets a class's "ignored by the autorouter" flag. Leaving nets out of the DSN is the router-independent way to exclude them.
- `freerouting-2-3-0-batchautorouter-java`: the batch router routes every incomplete connection of every net in the network.
- `kicad-10-0-8-specctra-export`: KiCad writes locked tracks and vias `(type fix)` ("not returned in .ses files") and unlocked ones `(type route)`. An arc is written as the straight chord between its ends.
- `kicad-10-0-8-specctra-import`: KiCad's own SES import deletes every unlocked track and re-creates the whole session, so it is all or nothing too.

**`export_specctra_dsn` with `nets` / `net_classes`: a grouped export** (`specctra/native.rs`, `restrict_to_group`, `fix_wiring`):
- Only the group's nets stay in the `(network …)`.
  - Every other net is removed with the Pass 4 lowering: its class membership goes, and its copper becomes keep-outs of the copper's own size.
  - Its pads stay in the placement as obstacles with no net.
- All existing copper is held fixed, locked or not.
  - The group's own tracks and vias are rewritten `(type fix)`. The router connects to them, never moves them, and does not echo them in the session, so the import cannot duplicate a track.
  - The whole-board "unlock means refuse" rule does not apply. Arcs are still refused, because KiCad exports them as chords.
- Net classes are matched by KiCad name:
  - `Power` matches the DSN class `Power,Default`.
  - `Default` matches only `kicad_default`, the nets with no other class.
- The response gives `group.nets` and `group.not_in_job`, each with its reason: a single pad, left to its plane, or no pad. Unknown nets or classes are refused.
- A grouped export always uses KiCad's exporter.
- The manifest records `routing_group` and `existing_routing_fixed`. The import then counts all existing tracks and vias, not only the locked ones.

**`apply_specctra_ses` `accept: "per_net"`** (`tools/route_verdict.rs`, pure, plus the IPC flow in `pcb_routing.rs`):
1. Import everything in one commit. DRC the board (project rules, zones refilled) against the baseline DRC.
2. Blame each new error, found by identity, on the nets of the created items it names. If it names no created item, blame the importing nets its items are on. Failing that, blame the nets its description names as whole names (a pair's skew rule names no track).
3. Count KiCad's unconnected items per net, by item KIID with `[NET]` in the description as fallback.
4. Judge each net. A net is rejected for DRC errors, for more unconnected items than before, for "joins nothing new" (still `n > 0`), or, with `require_complete`, for being incomplete.
5. If any net is rejected: delete exactly the created KIIDs, prove the board serialises as before, and re-import the survivors in one commit (`Import Freerouting SES (k of n nets)`). At most 4 rounds.
6. Roll everything back if a new error cannot be blamed on any net, or if a net outside the import loses connections after the refill. Both would mean a plane cut that no net owns.
- **Response, both modes:**
  - `nets[]`: status `imported`, `rejected` or `no_routes`, with the reason, tracks, vias, session and board length, unconnected before and after, `complete`, and up to 3 `new_drc_errors`.
  - `unconnected_by_net` for the whole board, and a `summary`.
  - `all` mode keeps its behaviour. Its rollback message now gives the errors by net.
- `nets` imports a subset of a session. `plan_specctra_ses_import` gives the same per-net summary.
- An empty session (the router routed nothing) is now a result, not a parse error.
- **Fix:** `<candidate>.drc.json` was always written empty, because `run_drc` deletes KiCad's JSON after parsing it. It now holds the parsed report.

**New tool `rip_up_nets`** (`pcb_board`, handler in `pcb_routing.rs`):
- Deletes the tracks, arcs and vias of `nets` and/or of every net on the pads of `footprints` ("move a part and re-route its nets").
- `region` limits it: an item goes whole if any end point or its centre is inside.
- Locked copper is kept unless `include_locked`, and listed in `locked_kept`.
- Dry run by default. One undo step. Items are verified absent afterwards.

**Docs:**
- `tool-directory.md` now lists `delete_vias`, `set_footprint_text` and `add_keepout_area`, which earlier passes registered but never documented.
- The tool counts were stale since Pass 14. The `doc_tool_counts` guards were failing on `safe-writes`; they now pass.
- 248 registered tools, 255 with the meta-tools.

**Tests:** 21 new; `konnect-core --lib` 1922 passed (was 1901). Whole workspace: 2624 passed, 1 failed (the environmental `conformance_test` pin-label test).
- `route_verdict` (7): item→net map and copper per net; KIID and description fallback; unconnected counts (absent is not zero); error blame including two imported nets, refills and rule-level errors by name (`/PA1` is not in `/PA10`); the net judge; other nets made worse.
- `specctra::native::group_tests` (7), on the real 4-layer fixture:
  - only the group is in the job and the manifest;
  - class selection (`Power,Default`, `Default`);
  - unknown nets refused, single-pad nets reported;
  - unlocked copper: fixed for the group, keep-outs for others, refused on a whole-board export;
  - a grouped session imports over unlocked copper, and a session with a stranger net is refused;
  - `retain_nets`;
  - `fix_wiring`.
- `rip_up_tests` (5): selection by net, region and lock; IPC records; argument refusals.
- One test each for `routing_group_argument` and the empty session.

**Live validation** (KiCad 10.0.8 headless, Freerouting 2.3.0, on copies in the session scratchpad; the originals were not touched):

*`stm32_nrf_module` (the benchmark):*

| Step | Time | Unconnected after |
|---|---|---|
| Saved board as built | | 5 |
| `rip_up_nets` on every net (327 unlocked items; 140 locked hand-route and fan-out items kept) | 0.2 s | 38 |
| Whole-board export, 40 passes, `per_net` | route 155 s, apply 5.6 s | 8 |
| Group retry, 4 open nets | export 0.4 s, route 21 s, apply 3.4 s | 8 |
| Region rip-up (190 items, 14 nets) and re-route of a 17-net group | route 69 s, apply 4.0 s | 8 |
| Group retry, 3 nets, 60 passes | route 12 s, apply 1.7 s | 8 |
| `accept: "all"` on VBUS | route 9 s, apply 3.4 s | rolled back |
| Move D3 0.5 mm, `rip_up_nets(footprints: [D3])`, re-route its nets | rip-up 0.1 s, route 9 s, apply 4.2 s | |

- **Whole-board run:** Freerouting reported 45 → 7 unrouted with 52 router-side violations.
  - The per-net import kept 22 nets (21 complete) in 2 rounds and rejected VBUS: 3 `track_width` errors, intent 0.15 mm against Freerouting's 0.112 mm.
  - The old all-or-nothing import would have rolled back all 254 tracks.
  - Still open: VBUS 3, GND 2 (the J2/J7 pad-5 fan-out gap seen in Pass 17), and /BOOT_SW, /NRF_TX and /SWDIO 1 each.
- **Group retry (4 open nets):** VBUS was rejected again (`track_width`). The router routed nothing for the 3 signals, and they are reported `no_routes`.
- **Region rip-up and 17-net group:**
  - 14 nets imported, all complete; /BOOT_SW was fixed.
  - /LDO_EN, /NRF_TX and /SWDIO got no routes, so the total stayed at 8.
  - 83 partial wires of the group were held fixed (`(type fix)`).
- **3-net retry at 60 passes:** an empty session, reported `no_routes` per net. This is the placement-limited case in WORKFLOW §4.2.
- **`accept: "all"` on VBUS:** the rollback message names "VBUS: 6", and the board is restored exactly.
- **Move-and-re-route:** D3's net /STATUS_K was imported complete. GND was reported `not_in_job` (left to its plane).

*`stm32_demo`:*

| Step | Time | Unconnected after |
|---|---|---|
| Saved board | | 0 |
| `rip_up_nets` on every net (586 unlocked items) | 0.2 s | 63 |
| Group: net classes `intent_*` (power and USB) | route 18 s | rolled back |
| Group: `net_classes: ["Default"]`, 46 nets, 50 passes | route 108 s, apply 3.6 s | 9 |
| Power group again (after the description-blame fix) | route 26 s, apply 3.9 s | 1 |
| `rip_up_nets(VBUS)` and VBUS alone | | 3 |

- **First power group:** it was rolled back as "involve no imported net". A pair-skew error names its nets only in the rule text. That led to the description fallback in the error blame, which is unit-tested.
- **Default group:** all 45 routed nets imported complete. /SWDIO was already connected by its fixed hand route (`no_routes`). The router said 1 unrouted; the board said 9, all of them in the power classes, which were not in this group.
- **Power group again:** +5V and /VBUS_F were imported complete, and VBUS was partial (3 → 1, kept).
- **VBUS alone, after ripping up its partial copper:** the router routed nothing, so VBUS went back to 3 open. Partial progress is worth keeping, and VBUS is a trunk to hand-route (§4.2).

**Limits and things not done:**
- Freerouting sees the other nets' pads with the default class clearance and does not see `.kicad_dru` rules (intent widths, lengths, skew). The DRC import catches violations per net, but the router does not avoid them. VBUS failed on width for this reason; give such nets a net class with the width, or hand-route them.
- Plane cuts cannot be blamed on a net. If a refill leaves another net with more unconnected items, the whole import is rolled back.
- Arcs on the board still refuse an export.
- Rejected nets' partial copper is not kept. Accepted partial nets are kept unless `require_complete`.
- A net that was already complete and receives tiny stubs (Freerouting's 0.001 mm pad snaps on the locked USB pair) is accepted, because it adds no error.
- The undo history holds one entry per round. The last one ("Import Freerouting SES (k of n nets)") removes the import.
- No orchestrating tool: export → route → apply is still three calls (`route_specctra_dsn` sits in another toolset).
- There is no `undo` tool, so a rip-up that made things worse (VBUS on the demo) needs the earlier copper re-imported or a checkpoint.

### Review fixes (independent Opus review of e118255)

Rebased by merging `safe-writes` 78bb158 (Pass 21); this pass was renumbered from 20 to 22. Some behaviour described above changed, as follows.

| # | Finding | Fix | Test (fails on e118255) |
|---|---|---|---|
| 1 | `rip_up_nets(footprints)` took every net on the part's pads board-wide, GND and +3V3 included, against the plane-pad-via rule | A walk from the part's pads over its own copper (`walk_from_footprint`). It stops at other parts' pads. On a plane net (a zone, or intent role `plane`) it also stops at a via and where the copper enters the net's fill. Named `nets` still go whole. `footprint_walk` reports each net's walk and its stops | `a_footprint_takes_only_the_copper_connected_to_its_pads` |
| 2 | Candidate and `.drc.json` were written with bare `?` after the import was accepted | `write_import_outputs`: both are created atomically and last. A failure removes the candidate and rolls the import back | `a_failed_report_write_leaves_no_candidate` |
| 3 | Half of a pair could be kept | Units kept or dropped whole, from the intent `pair`s, the `.kicad_dru` rules with `skew` / `diff_pair_gap` / `diff_pair_uncoupled` constraints, and `_P`/`_N`, `+`/`-`, `_DP`/`_DN` names. A new `groups` argument adds more. `nets[].decided_by` is `group` for a dropped partner | `a_pair_is_kept_or_dropped_as_a_unit`, `groups_come_from_names_rules_and_intent` |
| 4 | One unblamable error or one other-net regression rolled every net back | Delta-debugging bisection (below). Budget: 2·units + 8 trials, capped at 64 | `bisection_isolates_…`, `a_fault_that_needs_two_nets_…`, `running_out_of_bisection_trials_or_rounds_fails_the_import` |
| 5 | Undo history: per-net rounds left import/rollback pairs, and `undo_description` was wrong | Trials now run offline, so there are at most 3 entries (trial import, rollback, re-import). `undo` reports `entries_added`, `last_entry` and a warning, repeated in `next_step`. `undo_description` is the real last label | `the_undo_history_is_described_as_it_is` |
| 6 | A trial DRC without `unconnected_items` read as all complete | Trial and final DRCs now fail the import instead | (IPC path; the trial bails in `LiveTrial::run`) |
| 7 | Created KIIDs were paired with nets by position | `created_route_items` decodes each returned item's own net | `created_items_are_read_with_their_own_nets` |
| 8 | The board-unchanged check came before a multi-second DRC | `import` re-checks `save == before` right before each commit | (IPC path) |
| 9 | Region selection used only track end points | `Region::touches`: a track or arc by any chord (Liang–Barsky), a via by its centre | `a_track_crossing_the_region_with_both_ends_outside_is_taken` |
| 10 | A test assertion passed via "revision"; the round loop was not testable | Assertion fixed (same board text, one track unlocked → "not locked"). The loop is now pure (`route_verdict::decide` over a `Trial` trait) and tested with a fake DRC: rounds, the round-limit exit, groups, bisection and its budget. Trials replace live rollbacks between rounds | `a_clean_import_…`, `a_failing_net_is_dropped_…`, `require_complete_drops_partial_nets` |
| 11 | `net_classes` whose nets were all left to planes was refused as unknown | Classes are read from the DSN before the plane nets leave it. They are reported in `not_in_job`. When nothing at all is routable, the refusal names every net with its reason, as it now does for `nets` (it gave a bare count) | `a_class_left_entirely_to_planes_names_its_nets_and_why` |

**How `per_net` works now:**
1. The whole session is imported in one commit (the board-unchanged check runs right before it).
2. Every trial is an offline DRC of that board's text, with the other nets' created items cut out by KIID (`without_items`, which refuses unless it finds every KIID). Trials never touch the live board or its undo history.
3. `decide` runs rounds of: one trial of all remaining units. On a fault no net can be blamed for, it bisects and drops the units that bring the fault. Otherwise it judges each net and drops failing units whole.
4. Bisection trials each half with a context. When neither half shows the fault, the fault needs both (two routes that together cut a pour into an island). The second half is then searched again with the first half added to the context, so only its part of the pair is dropped.
5. If anything was rejected: one compensating deletion (proved byte-identical to before), one re-import of the kept nets, and a DRC check that the re-import has no more errors than its trial.

**Live** (KiCad 10.0.8, Freerouting 2.3.0, a fresh copy of `stm32_nrf_module`):
- **Fix 1, dry runs comparing a footprint walk against ripping its nets whole.** The walks stopped at plane vias and other pads, as listed below.

  | Footprint | Walk | Nets whole | GND | +3V3 |
  |---|---|---|---|---|
  | U1 | 175 items | 334 | 8 against 74 (4 plane vias) | 35 against 125 (7 plane vias, 1 other pad) |
  | U4 | 81 | 266 | 10 against 74 | 7 against 125 |
  | C8 (decoupling cap) | 9 | 199 | | |

- **Fix 4, the reviewer's case.**
  - Setup: every unlocked track ripped up (327 items), then full-board GND pours added on F.Cu and B.Cu, which Freerouting does not see.
  - Whole-board autoroute: route 136 s, 23 nets with routes.
  - On e118255's logic every net would have been rolled back. The first run here, with the old 12-trial cap, ran out and rolled back. That is why the budget is now 2·n + 8.
  - With the budget alone, the first bisection version dropped a whole half (14 nets rejected) for an island that only two routes make together. That is why the delta-debugging context was added.
  - Final run, apply 45 s:
    - 25 trial DRCs, 3 rounds; 19 nets kept (18 complete).
    - 4 rejected by bisection, each with its starved-thermal error: /LDO_EN, /NRF_IRQ, /NRF_RESET, and VBUS ("together with other kept nets").
    - Undo: 3 entries, last "Import Freerouting SES (19 of 23 nets)", with the warning.
  - Between the runs, `rip_up_nets` on the 9 nets imported in the second run restored the board exactly: the manifest's revision hash matched again.

**Tests:**
- `konnect-core --lib`: 1954 passed, 0 failed (1935 after the merge).
- Workspace: 2657 passed, 1 failed (the environmental `conformance_test` pin-label test).
- `doc_tool_counts`: 6/6.

**Not done:**
- No unit test for fixes 6 and 8: they are in the IPC closure, and no IPC fake exists.
- The offline trials assume KiCad's DRC on the text equals the live board. The re-import's own DRC is the check on that.

### Final follow-up (second review of 112e980)

| # | Finding | Fix | Test (fails on 112e980) |
|---|---|---|---|
| A | The footprint walk ripped shared supply trunks: it followed tees and joints to the next pad in every direction. The tool text claimed otherwise | On a supply net the walk also stops at the first branch: a tap onto another track's body, or a node where 3 or more tracks meet (vias are joints, not branches). A supply net is a plane net, intent role `power`, a ground-like name (`GND`, `VSS…`, `0V`) or a net with more than 3 pads. `footprint_walk` gains `supply_net` and the stop reason `branch`. The tool text and tool-directory now say exactly that, and also that a segment goes whole: a part's own stretch of a trunk up to the first branch goes with it | `a_supply_trunk_and_other_parts_taps_stay` |
| B | A pair half was kept when its partner had no routes, because groups were built from the routed nets only | Groups are built from the job's nets. A unit whose group has a member with no routes that was still unconnected before the import is rejected before any trial, with `decided_by: "group"` and the partner named. A partner that was already complete does not hold it back | `a_pair_half_without_its_partner_is_dropped_before_any_trial` |
| C | A project with `unconnected_items` set to `ignore` made every net read complete | The project copy used for every Konnect DRC (`drc_with_project_rules`: per-net trials, the import gate, `route_path` and `fanout_to_plane` gates) sets `unconnected_items` back to `error` when the project ignores it. Other severities and the user's project are untouched | `the_drc_copy_of_the_project_always_reports_unconnected_items` |
| D | API_MIGRATIONS said "at most 12 extra trial DRCs" | Corrected to 2·units + 8, capped at 64 | (doc) |

**Optional and low-priority items:**
- **Teardrops.** Trials now also leave out the teardrop zones the import created (zones with `(attr (teardrop …))` that the board did not have before) for the nets they cut. This is not checked live: no board here has teardrops enabled, and whether IPC-created tracks get teardrops is not established. Tests: `only_teardrops_the_import_made_are_tracked`, plus a teardrop case in `trial_boards_leave_out_exactly_the_named_items`.
- **Re-import gate.** The re-import of the kept nets now also fails, and is rolled back, when a kept net has more unconnected items than in its trial, or when another net has more than before the import (`reimport_regression`, tested by `a_reimport_must_not_open_more_than_its_trial`).
- **Undo warning on rollback.** A rolled-back import's error now ends with the undo warning: the history holds 2 to 4 entries from the call.

**Tests:**
- `konnect-core --lib`: 1959 passed, 0 failed.
- Workspace: 2662 passed, 1 failed (the environmental `conformance_test` pin-label test).
- `doc_tool_counts`: 6/6.

## Pass 23: routability pre-check (Tier 2, item 2)

**Problem (WORKFLOW §3.2, §5 item 1):** a doomed placement cost a 10-minute autoroute to discover. Ratsnest crossings, pin-escape capacity and channel capacity were worked out by hand (the module board's 23 → 5 unrouted came from reasoning about pins round the package), and nothing said where the board was short or which part to turn.

**New tool `check_routability`** (`placement` toolset, read-only, `tools/routability/`). It returns `doomed | tight | fine` in 1.2–2.1 s on the benchmark boards, with every reason naming its threshold as `sourced` (doc-DB slug) or `judgement`, the measured value, and the coordinates, parts and nets behind it.
- **Airwires.** KiCad's own ratsnest when possible: an offline `kicad-cli pcb drc` with zones refilled, on a copy with the project's rules (`drc_with_project_rules`, made `pub(crate)`). This counts partial routing and pours. Each `unconnected_items` entry becomes an airwire between the nearest anchors of its two items, found by UUID: a pad's centre, a track's nearer end, a via, or a zone's fill vertices. Without kicad-cli, or with `airwires: "mst"`: KiCad's construction, re-done. Per net, copper that touches is joined (weight 0), then Kruskal between clusters (`kicad-10-0-8-ratsnest-data`, `RN_NET::kruskalMST`). `airwires.source` says which was used.
- **Demand.** Nets with a zone on a `power` layer, a pour on a `mixed` layer, or an outer pour over at least half the board (judgement) are plane nets. Their airwires are reported as fan-out work (`plane_net_airwires`), not demand. The tool does not rebuild Pass 17's "kept for mixed planes" split; mixed-layer pours count as blocked area on that layer instead. `nets` / `net_classes` restrict demand to one routing group, as `export_specctra_dsn` does.
- **Rules.** Per net, the net class's track width and clearance, matched by `netclass_patterns` (`glob_matches`, made `pub(crate)`). Also the project's `min_track_width` / `min_clearance` (the "fab minimum") and `min_copper_edge_clearance`. Signal layers are the stack-up's `signal` and `mixed` copper layers, or `signal_layers`.

**Metrics** (one module each, reusable by the Tier 3 pin-swap optimiser):
1. **Crossings** (`crossings.rs`):
   - Proper crossings between airwires of different nets; per layer, airwires crossing other nets' existing copper; the worst net pairs with a location.
   - Layers: DSatur colouring of the conflict graph. Vias: colour classes mapped to layers to minimise end vias (one per single-layer end on another layer) plus 2 per crossing left on one layer. This generalises "2 per SMD–SMD airwire off its layer".
   - No planarity, thickness or crossing-number bound: the airwire graph is a forest (`wikipedia-graph-thickness`, `wikipedia-crossing-number`). Crossings as a placement signal: `arxiv-2210-14259-ns-place`.
   - Can only give `tight`: more than layers + 1 colours, K/E ≥ 0.3, or more than 1 via per airwire (judgement, calibrated below).
   - `rotation_hints`: for the three parts in most crossings, the crossings and airwire length with the part turned 90/180/270°, plus whether any turn `improves`. The airwires are kept, not rebuilt.
2. **Pin escape** (`escape.rs`), for footprints with at least 8 SMD pads:
   - Wang's `C = ⌊(p − d − s)/(w + s)⌋` per gap and `D = ⌊(√2·p − d − s)/(w + s)⌋` (`wang-iccad06-escape-layer-minimization`). The text extraction reads "2p"; the PDF in `docs/raw` (page 2, rendered and checked) and both worked examples confirm √2·p. With 2p, 225/100/25/25 would give D = 6, not 3.
   - AN114's 3-trace table row is inconsistent (`intel-an114-bga-board-design`), so the general formula is used.
   - **Perimeter parts** (QFN/QFP/SOIC): pads on the pad-centre bounding box form the sides; the rest are interior. Per side:
     - pitch, pad width, C, ΣC;
     - interior nets assigned to the side facing their destination (overflow goes to `interior_needs_via`);
     - ring pads wired to something inside the ring when C = 0 (`via_outside_ring`: a part underneath, the centre pad);
     - nets whose far end is behind the part (`behind`);
     - whether neighbouring pads that both need a trace are a track pitch apart. This uses each pad's own net width: half of each width plus the larger clearance.
   - **Grid arrays** (≥ 9 round pads on a ≥ 3×3 lattice): signal rows, C, D, the 4(n − 1) boundary channels, UG1099 Eq. 2-1, and `layers = 1 + ⌈max(0, R − (C+1))/C⌉` from the outermost-row rule (`xilinx-ug1099-bga-design-rules`). C = 0 with more than one signal row cannot escape.
   - `doomed` (sourced) when the escape needs more signal layers than the board has. `tight` (judgement) when interior nets use more than 80 % of a side's channels, or neighbouring trace pads are closer than their traces need.
3. **Capacity** (`capacity.rs`):
   - **Full-board section cuts** every 0.5 mm, horizontal and vertical (the section-crossing method named in `holden-tt42-density-equations`). Capacity per layer is Σ ⌊(g − s)/(w + s)⌋ over the free intervals. The free intervals are the line inside the outline minus the union of pads, tracks, vias, track keep-outs, mixed-layer pours and the edge clearance (`kim-iccad11-simplr`: count partial obstacles, union first).
   - **Demand on a cut** is the airwires crossing it, minus those crossing on their own pad. The **lower bound** is the nets with copper on both sides and none of their own across the line: each must cross at least once.
   - A full-board straight line cannot be gone round. So lower bound > lanes (at the narrowest crossing net's pitch), or Σ(w + s) > Σ(g − s_min), is a proof that no router can finish (`doomed`, sourced). The cut also reports the lanes at the fab minimum: "fits only if necked down".
   - Airwire utilisation over 0.8 on a cut is `tight` (judgement).
   - **Channel cuts** run between two parts facing each other across ≤ 3 mm with no third part between, one of them with at least 8 pads, sharing at least 2 mm. Each is a segment from one part's centre to the other's at 1/4, 1/2 and 3/4 of the shared span. A route can go round a channel, so these gave only `tight` (utilisation > 1 with ≥ 3 airwires; judgement). *Since the follow-up (N2) they are informational, measured between pad copper.*
   - **Congestion grid** (`cell_mm`): supply per cell is Σ_layers free area / (w + s), from a raster built from the same shape–line intersections as the cuts (`lou-ispd2001-probabilistic-congestion-slides`: tracks per pitch; PCB layers are not directional). Demand is RUDY per airwire, its box clamped to one track pitch and weighted by the net's pitch (`circuitnet-routability-features`, `arxiv-2206-03032-xie-thesis-rudy`). Overflow uses CircuitNet's definition.
   - Cells with no free track at all (pin fields) are counted apart as `blocked_cells_with_demand`, not as overflow. Otherwise every fine-pitch pad cell overflowed.
   - More than 5 % of cells overflowing is `tight` (judgement). On the benchmark boards it never exceeded 0.9 %.
4. **Density** (`holden-tt26-density-equation`): Wd = Σ Manhattan airwire length (pitch-weighted); Wc = Σ_layers free area / (w + s) · E; U = Wd / Wc. E is calibrated below. *Changed by the review (H2):* density only ever gives `tight` (judgement). U > 1 is `density.beyond_calibration`, "denser than any board routed so far"; U > 1/1.2 is `density.u_tight`.
- **Pin density** (informational, no threshold): pins per cm² and per in² of board area (`cadence-burkhert-pcb-density-layer-count`).
- **Verdict:** `doomed` only if the pin escape or a full-board cut proves it (after the review, density no longer dooms); `tight` if any metric says so; else `fine`.
- **`recommendation`:**
  - `doomed`: the failing necessary condition, and what to change first.
  - `tight`: the brief's tiebreaker, citing `kim-iccad11-simplr` (estimators miss what a router sees). Route the named worst nets first: the nets in the most crossings, on the worst cut and in the worst cells. Use a grouped `export_specctra_dsn`, about 10–20 passes and `per_net` import.

**Calibration on the benchmark boards.** The setup:
- Copies in the session scratchpad; the board files were not touched.
- "rip" = unlocked routing removed (as Pass 22). "base" and the perturbations = all routing removed.
- Freerouting 2.3.0 headless, 40 passes, on pcbnew's own DSN. The routes were imported with `ImportSpecctraSES`, then counted with `kicad-cli pcb drc --refill-zones`.
- "FR open" is KiCad's unconnected count after the route; in brackets, signal nets only. GND/+3V3 openings are plane fan-out work, which the tool does not count as demand.
- Freerouting is deterministic here: 4 repeated runs, identical results.
- The PoC `mcu_board` and `led_board` were added as boards Freerouting completes. `stm32_nrf_module_wall` is the base module with a 1 mm track/via keep-out across the board at y = 118–119, leaving a 2 mm gap at the right edge.

| board | verdict | reasons | airwires | K | K/E | k | vias | worst cut util | U (E=0.13) | pins/cm² | time s | FR open (signal) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| led_board_base | fine | | 3 | 0 | 0.00 | 1 | 0 | 0.02 | 0.09 | 1.3 | 1.2 | 0 (0) |
| mcu_board_base | fine | | 29 | 8 | 0.28 | 3 | 8 | 0.05 | 0.24 | 6.2 | 1.4 | 7 (0) |
| stm32_nrf_module_rip | tight | crossings | 33 | 29 | 0.88 | 3 | 35 | 0.12 | 0.63 | 24.2 | 1.7 | 6 (2) |
| stm32_nrf_module_base | tight | crossings | 39 | 30 | 0.77 | 3 | 43 | 0.11 | 0.66 | 24.2 | 1.4 | 19 (3) |
| stm32_nrf_module_u1r90 | tight | crossings | 39 | 40 | 1.03 | 5 | 56 | 0.11 | 0.70 | 24.2 | 1.4 | 20 (2) |
| stm32_nrf_module_u1r180 | tight | crossings | 39 | 47 | 1.21 | 5 | 55 | 0.16 | 0.74 | 24.2 | 1.4 | 20 (3) |
| stm32_nrf_module_swapJ2J7 | tight | crossings | 39 | 32 | 0.82 | 4 | 45 | 0.11 | 0.69 | 24.2 | 1.4 | 19 (3) |
| stm32_nrf_module_wall | **doomed** | cuts (sourced), crossings | 39 | 30 | 0.77 | 3 | 43 | **1.08** | 0.67 | 24.2 | 1.4 | 26 (10) |
| stm32_demo_rip | tight | crossings, density | 63 | 228 | 3.62 | 11 | 190 | 0.19 | 0.90 | 8.5 | 1.8 | 1 (1) |
| stm32_demo_base | tight | crossings, density | 66 | 244 | 3.70 | 11 | 195 | 0.19 | 0.93 | 8.5 | 1.6 | 20 (2) |
| stm32_demo_u1r90 | tight | crossings, density | 66 | 196 | 2.97 | 13 | 174 | 0.19 | 0.94 | 8.5 | 1.6 | 27 (5) |
| stm32_demo_u1r180 | tight | crossings, density | 66 | 273 | 4.14 | 12 | 206 | 0.19 | 0.96 | 8.5 | 1.5 | 21 (6) |
| stm32_demo_swapJ5J6 | tight | crossings, density | 66 | 281 | 4.26 | 10 | 246 | 0.20 | 0.93 | 8.5 | 1.5 | 19 (2) |
| eth_board_rip | tight | crossings | 58 | 25 | 0.43 | 3 | 56 | 0.06 | 0.26 | 15.8 | 2.1 | 9 (5) |
| eth_board_base | tight | crossings | 136 | 95 | 0.70 | 5 | 163 | 0.09 | 0.52 | 15.8 | 1.6 | 45 (5) |
| eth_board_u4r180 | tight | crossings | 136 | 198 | 1.46 | 8 | 259 | 0.16 | 0.59 | 15.8 | 1.7 | 50 (10) |

- **Verdict class against Freerouting: 16 of 16 consistent.**
  - The two boards it completes are `fine`.
  - Every board it leaves 1–10 signal nets open on is `tight`.
  - The wall board is `doomed`. The failing cut names 7 nets (/NRF_IRQ, /NRF_RESET, /NRF_RX, /NRF_TX, /NRST, /SWCLK, …) against 6 lanes (8 at the fab minimum). Freerouting left 10 signal connections open, mostly those nets.
- **The verdict is coarse.** `tight` spans 1 to 10 open nets, and no metric ranks the boards well. Spearman rank correlation with signal nets open over the 16 runs:
  - K/E 0.13, K 0.24, vias per airwire 0.19, U 0.16, worst cut utilisation 0.37, overflow fraction 0.06;
  - without the wall board: K/E 0.21, K 0.33.
  - Absolute crossing counts do not transfer between designs: the demo, at K/E 3.7, routes better than the Ethernet board at 0.7.
- **Perturbations (base → perturbed) against Freerouting:**
  - Agree: Ethernet U4 180° (K 95 → 198; open 5 → 10); demo U1 180° (K 244 → 273, U 0.93 → 0.96; open 2 → 6); module wall (open 3 → 10).
  - Metrics worse, Freerouting unchanged: demo J5/J6 swap; module U1 180° and J2/J7 swap.
  - Disagree: demo U1 90°: K 244 → 196 and `rotation_hints` proposes exactly this turn (195 predicted), but Freerouting went 2 → 5. Module U1 90°: K 30 → 40, open 3 → 2.
  - So the rotation what-if is a hint, not a predictor. The `tight` recommendation (a short grouped Freerouting pass) is the real tiebreaker, as `kim-iccad11-simplr` warns.
- **Thresholds calibrated on these runs (judgement):**
  - `crossings.layers` is now colours > layers + 1: the completed `mcu_board` needs 3 colours on 2 layers.
  - K/E ≥ 0.3 separates `mcu_board` (0.28, complete) from every failing board (≥ 0.43).
  - Vias per airwire > 1 does not fire on the complete boards.
  - The cut, channel and congestion thresholds never fired on a real board except the wall. The worst real cut was at 0.20 and overflow at 0.9 % of cells; failures on these boards are local, not capacity.
- **Fitted E (layout efficiency).** Holden's E is the share of capacity a router can deliver; `holden-tt42-density-equations` says to fit it on your own boards. Measured as routed signal track on F/B (plane nets excluded) over raw capacity (free area / pitch, ripped board):

  | board | routed signal track (mm) | raw capacity (mm) | ratio | state |
  |---|---|---|---|---|
  | stm32_demo as saved | 1396 | 11102 | 0.126 | complete |
  | stm32_demo Freerouting (rip) | 1402 | 11001 | 0.127 | 1 signal open |
  | stm32_nrf_module as saved | 401 | 3694 | 0.109 | 5 open |
  | eth_board as saved | 1098 | 15186 | 0.072 | 2 open |
  | mcu_board Freerouting | 237 | 9045 | 0.026 | complete |
  | led_board Freerouting | 21 | 2708 | 0.008 | complete |

  - **E = 0.13**: the densest completed board, rounded up. This replaces the unsourced 0.5 placeholder. At 0.5 every board read U ≤ 0.25, so the metric could never fire.
  - U > 1 means "denser than any board routed so far", not a physical proof. E rests on one dense completed board, so since the review it can only make a board `tight`.
  - `holden-tt42-density-equations` recommends a regression on your own boards to normalise the wiring-demand model. Here the same idea is applied to E, which has no other source.
  - Routed length is close to the Manhattan airwire length (demo 1396 against Wd 1341), so Wd needs no detour factor here.
- **Pin density** (informational): module 24.2, Ethernet 15.8, demo 8.5, mcu 6.2, led 1.3 pins/cm². It ranks the boards' hand-routing effort, not Freerouting's result: the module is densest but has fewer open nets than the Ethernet board.

**Tests:** 31 new unit tests in `tools/routability/tests.rs`, plus 1 ignored real-board report (`ROUTABILITY_BOARD`).
- Formulas: Wang C and D on the paper's worked examples, with a 2p-versus-√2·p check; the UG1099 row rule and Eq. 2-1.
- Geometry: line intervals per shape, interval algebra, raster area.
- Crossings: proper crossings only; DSatur; via and layer plan, including through-hole ends; the crossing bundle is `tight` and never `doomed`; the rotation what-if.
- Escape:
  - a QFN with C = 0 and a signal centre pad needs a via, so it is `doomed` on one layer;
  - a part underneath needs a via outside the ring;
  - a net behind the part is flagged;
  - BGA rows and layers;
  - fan-out pitch with per-net widths; the fab-minimum reason.
- Cuts:
  - a keep-out wall with a 1 mm gap proves doom; four nets still fit it;
  - a wall that can be gone round does not doom;
  - a partly routed net across the cut owes no crossing, and its track takes the lane;
  - channel cuts name the parts and never doom.
- Airwires: the spanning tree joins existing copper at zero weight; DRC items become airwires between the nearest anchors (by UUID, a track's nearer end).
- Plane nets, mixed-layer pours, groups, net classes from the project, the density verdict path, RUDY overflow against pin-field cells, threshold labelling (only sourced thresholds can doom), the `signal_layers` check, and the handler on a saved board.
- `konnect-core --lib`: 1990 passed, 0 failed (was 1959). `doc_tool_counts`: 6/6. 249 registered tools, 256 with the meta-tools.

**Known limits:**
- **Cuts** are axis-parallel lines only. A diagonal wall, or a slot that is not straight, cannot prove doom. Channel cuts are only examined next to parts with at least 8 pads.
- **Airwires are straight lines between KiCad's anchors.** Crossings depend on the ratsnest topology, which a router does not follow. Differential pairs are not treated as one unit.
- **Plane nets:** outer-layer pours are not counted as blocked, and mixed-layer pours are blocked in full. A net with a small pour on a mixed layer is treated as carried by it.
- **Widths come from net classes only.** Per-net `.kicad_dru` width rules are not read; the boards here carry intent widths as classes.
- **Escape classification** uses the pad-centre bounding box. Modules with castellations, and connectors, get a rough side analysis. Escape demand counts only pads with an unrouted airwire, so a channel already used by existing tracks is not subtracted.
- **Calibration:** E and the judgement thresholds come from 16 runs of 5 designs, all 2-signal-layer boards with inner planes, and one router (Freerouting 2.3.0, 40 passes). No 1-layer, 6-layer or BGA board was available, so the grid-escape and layers-needed paths are unit-tested only.
- **Not validated live in KiCad's GUI.** The IPC (open board) source path is shared with `score_placement` but not exercised here. The MCP path was run against the release binary on saved files.

### Review fixes (independent Opus review of f1dd99e)

| # | Finding | Fix | Regression test |
|---|---|---|---|
| H1 | A BGA was `doomed` (sourced) when C = 0 at the class width, though UG1099 allows neck-down in the breakout. The same report gave `ug1099_layers` 2 | Escape doom is judged at the fab minimum (`min_track_width` / `min_clearance`). The class-rule result is `layers_needed_at_class_rules`, with `needs_neck_down`; it gives `tight` (`escape.neck_down`, judgement) when it exceeds the layers. A grid adds `c_at_fab_minimum` | `review_h1_bga_escape_is_judged_at_the_fab_minimum` |
| H2 | Density `doomed` was labelled sourced, but E is a one-board fit; U > 1 is only 7.6 % denser than a completed board. TT26 also gives "layout performance 1.05 to 1.15" (U ≈ 0.87–0.95), which conflicts with a sourced 0.833 | Density can only give `tight`, both thresholds `judgement`, and the conflict is stated in the threshold text. "No router can finish" now appears only for cut and escape proofs. The tt42 citation now says what tt42 says (normalise the demand model on your own boards) | `holden_density_verdicts_follow_u` (rewritten) |
| M3 | Inner layers typed `signal` (KiCad's default) with a full GND/+3V3 pour were routing layers. On the demo: 47 plane airwires became demand, 4 layers, U 0.93 → 0.54 | The pour-area test runs on every copper layer. An inner layer poured over at least half the board is a plane layer (`rules.plane_layers`): its net is a plane net and the layer is not routed on by default. If `signal_layers` names it, its pour is blocked | `review_m3_a_signal_typed_inner_layer_poured_over_the_board_is_a_plane` |
| M4 | `nets: []` and `nets: ["GND"]` gave `fine`; names were not trimmed; `netclass_assignments` was ignored | Group arguments are read as `routing_group_argument` reads them: an empty array or a blank name is refused, names are trimmed. A group with no demand is refused, each net with its reason (left to its plane, single pad, already connected). `netclass_assignments` (string or array form) is applied before `netclass_patterns` | `review_m4_groups_are_read_as_export_specctra_dsn_reads_them`, `review_m4_netclass_assignments_come_before_patterns` |
| M5 | A QFN pin wired to its own exposed pad (non-plane net) was counted as needing vias: `doomed` on one layer | A connection to another pad of the same part on a shared layer is a direct stub inside the part, not escape demand | `review_m5_a_pin_wired_to_its_own_exposed_pad_is_a_stub_not_escape` |
| L6 | `crossings_by_part` counted a crossing twice when both airwires touch the part | Distinct crossings per part | `review_l6_a_crossing_counts_once_per_part` |
| L7 | Channel cuts ran centre to centre, counting space inside a part's pad ring | The segment spans only the gap, courtyard to courtyard | `review_l7_channel_cuts_span_only_the_gap` |
| L8 | `F&B.Cu` / `*.Cu` zone layers were not recognised; pads in tstamp-era files had no identity | Zone layer wildcards are expanded. A pad's `tstamp` is used when it has no `uuid`, and DRC items still fall back to the reported position | `review_l8_zone_layer_wildcards_are_expanded` |
| L9 | Edge clearance was charged twice: the band, then `s` again in the lane formula | A free interval that ends on the edge band (or the outline) gets that end's `s` back | `review_l9_the_edge_band_is_not_charged_a_clearance_twice`; the partly-routed-cut test now expects `[2, 1]` lanes (one track fits beside the edge) |
| L10 | The doom text did not say existing copper is kept (unlocked tracks count as fixed) | Cut and recommendation texts say "with existing copper kept" | (text) |
| L11 | `-0.0` printed | `round3` returns `+0.0` | (all reports) |

**After the review:**
- The reviewer's repro boards now give: `bga` `tight` (`escape.neck_down`, was `doomed`); `qfn` `tight` (not doomed); `demo_sig` the same as the power-typed demo (2 layers, 47 plane airwires, U 0.93); `fb` with GND recognised on `F&B.Cu`.
- The calibration table was re-run on all 16 boards: no verdict changed (none had been doomed by density or escape, and no channel cut had fired). With the edge fix (L9), the wall board's cut has 6 lanes (10 at the fab minimum, was 8) and width utilisation 0.93. It is still `doomed` on the lane count: 7 nets against 6 lanes.
- **Tests:** 9 new or rewritten; `konnect-core --lib` 1999 passed, 0 failed.

**Revised limits:**
- Doom now comes only from proofs: a full-board cut, or an escape that does not fit even at the fab minimum.
- Density is advisory.
- A partial inner pour (less than half the board) on a signal-typed layer is still routed on, unblocked.

### Follow-up (re-review of 457f664)

**Principle:** doom proofs assume the most favourable reading of the board; the advisory (`tight`) metrics assume the less favourable one; both are disclosed.

| # | Finding | Fix | Regression test |
|---|---|---|---|
| N1 | M3 turned a signal-typed inner layer with a flood of at least half the board into a plane for everything. A flooded routing layer (common; the pour yields to tracks) could then give a false sourced `doomed`. Repro: an 8×8 BGA with In2 signal + GND flood was `doomed`, "needs 3, routes on 2" | Such layers are now `rules.ambiguous_plane_layers`, with a note: "set the layer type to power if it is a plane, or remove/limit the pour if it is for routing". **Proofs** (`escape.layers`, `cut.lower_bound`) use `rules.proof_layers`: only `power`-typed inner layers are left out, ambiguous pours are unblocked, and full-board cuts are run on that set. **Advisory** metrics (crossings, cut utilisation, congestion, density) keep the M3 reading (a plane, pour blocked if named), so `demo_sig` still reads like the power-typed demo. The net is a plane net either way. An escape that fits only with the ambiguous layers is `tight` (`escape.ambiguous_layers`, judgement). Only `power`-typed inner layers are now in `plane_layers` | `followup_n1_a_flooded_signal_typed_inner_layer_never_proves_doom`, `followup_n1_the_cut_proof_reads_the_flood_as_routable`; `review_m3_…` updated |
| N2 | Channel cuts ran courtyard to courtyard: close parts got 0 lanes (Ethernet U5–C25, 0.52 mm) and a false `tight` | Channels are measured between the parts' pad copper; the lane formula keeps the clearance at both ends. They are now **informational** (`channels_note`), never a verdict reason. A route can go round a channel, and when the gap is the only way through, the full-board cut along the same line counts it. The `channel.utilization` threshold is removed | `channel_cuts_name_the_parts_and_never_doom` (rewritten: 15 airwires, utilisation > 1, no reason), `review_l7_…` (copper extents) |
| N3 | A group whose nets are all already connected was refused, but `export_specctra_dsn` accepts any net with 2 or more pins | Such a group returns `fine`, with `group.note` "nothing left to route: … already connected". Empty or blank names and groups of only plane or single-pad nets are still refused | `followup_n3_a_fully_routed_group_is_fine_with_a_note` |
| N4 | Perimeter escape mixed rule sets: the via lists were at the class rules, `layers_needed` at the fab minimum | `interior_needs_via` and `via_outside_ring` now follow `layers_needed` (fab minimum). What only the class widths add is listed in `interior_needs_via_at_class_rules_only` / `via_outside_ring_at_class_rules_only`. The `sides[]` channel numbers stay at the class rules | `followup_n4_via_lists_follow_layers_needed_at_the_fab_minimum` |
| N5 | M5 dropped every same-part connection on a shared layer, including pin to pin across the package past a different-net centre pad, and through-hole links | A direct stub only when both pads are SMD on one layer, one of them is an interior pad (off the pad-centre box), and the straight stub crosses no pad of another net. Everything else stays demand | `followup_n5_pin_to_pin_across_the_part_stays_demand`; `review_m5_…` still passes |

**After the follow-up:**
- The reviewer's `bga8` (In2 flooded): `tight`, with `escape.ambiguous_layers` naming In2.Cu (was `doomed`). `bga8nofill`: `tight` (`escape.neck_down`).
- Tests: 5 new; `konnect-core --lib` 2004 passed, 0 failed.
- The 16 calibration rows were re-run: no verdict changed.

**Revised limits:**
- An ambiguous layer is read both ways, so a board whose routability hinges on it is reported `tight`, never `doomed` or `fine`. Setting the layer's type resolves it.
- Channel cuts no longer affect the verdict.
  A crowded gap between two parts therefore no longer raises `tight` by itself; this is accepted because the calibration never saw it fire, and a gap that is the only way through is still counted by the full-board cut on the same line (third review, L-b).
- When the caller names an ambiguous layer in `signal_layers`, the advisory metrics (cut utilisation, density) still block its pour, so they understate that layer's capacity. It can only add a `tight` reason, never `doomed` (third review, L-a; not fixed).

## Pass 24: low-inductance fan-out (Tier 2, item 3)

Code: `tools/fanout.rs` (planner), `pcb_routing.rs` (`handle_fanout_to_plane`), `design_intent.rs` (`plane_verdicts`, `intent_for_board`, `regime_note`).

**Problem (WORKFLOW §5 item 4, §8 R4):** `fanout_to_plane` skipped any pad whose track reached a plane via, however long the track or whoever's pad it ran through; put vias wherever the nearest clear site was (often at the end of a capacitor, or in a small pad's neighbour); never shared a via even where the physics favours it; and put a capacitor's via inside another capacitor's same-net pad (the Pass 18 daisy chains on the module and demo boards). The AI then had to run `check_design_intent`, read the failures and hand-place vias.

**What it does now (`mode: "low_inductance"`, the new default; `legacy` keeps the old planner):**
- **The judge decides what needs a via.** Before planning, `plane_connection` runs on the board exactly as `check_design_intent` runs it (intent beside the board, its limits and exceptions). Pads it passes are `kept`; pads covered by an intent exception are `exception` with the exception's kind and source; pads it fails (long stub, daisy chain, forbidden shared via, no via) or leaves unconnected get a via. An `unverified` result a via cannot settle (an unfilled zone) is `not_planned` with the judge's reason. Every pad on the nets, through-hole included, gets exactly one decision in `pads[]`: nothing is skipped silently.
- **Own via against the pad, not in it.** Sites are searched on rings round the pad rectangle, starting where the drill edge is `via_hole_gap` (0.25 mm) from the pad edge and stepping out 0.05 mm, up to the judge's connecting-trace limit for the net (1.5 mm on JLC04161H-7628) and the old `max_stub` (centre to centre). A small pad takes the via inside it only with `via_in_pad: "filled_capped"`, and then both pads of a two-pad part do.
- **Side of the pad.** Among legal sites (rings up to 0.3 mm past the first legal one) the planner minimises `2 × connecting trace + distance to the partner point + 0.3 × distance to the served IC pin` (weights: Konnect judgement). The partner point is the other pad's planned via, else its centre, so both vias of a capacitor land beside the pads, close together, on the side facing the IC pin the part serves (nearest device pad on the part's nets, same side, ≤ 15 mm). Pads of other parts (ICs) keep the old outward preference. Sites under the part's own body (between its pads) are not used. The class is reported (`side`, `end`, `corner`, `outward`, `inner`).
- **Symmetry.** Both stubs of a two-pad part get the narrower of the two nets' track widths; `pads[].symmetry` says how the other pad was treated (`symmetric: …` or `check: …`, or that it is not on a plane net).
- **Shared via only where physics allows (`pwr.decoupling_via_sharing_with_device`).** With `share_with_ic: "auto"` (default) a capacitor pad takes a stub to an IC pin's via, instead of a via of its own, only when: the IC pad is on the same side; the net's regime from the stack-up is `widely_spaced` (planes > 0.5 mm apart); the via is within `share_max_gap` (0.5 mm in c80dea3; since the review fixes the default is butted against the pad, see L8 below) and keeps the 0.25 mm drill gap; the stub clears other copper and the IC's pad; and no other capacitor already uses that via (from the judge, or earlier in the plan). Capacitors never share with each other; opposite sides, `closely_spaced` and `unknown` regimes never share, and the reason says which (`share_note`). `never` gives every pad its own via.
- **Never in another part's pad, body or keep-out.** A pad of another part is an obstacle even on the same net, for the via and for the stub (the Pass 18 bug; fixed in the shared clearance test, so `legacy` gets it too). With `avoid_courtyards` (default) a via may not reach another same-side part's body, taken as its courtyard outline (real `F.CrtYd`/`B.CrtYd` lines, polygons, rects, arcs and circles, not the bounding box, so a QFP's cut corners stay usable) less the courtyard margin (0.25 mm in c80dea3; per part since the review fixes, see L6 below). Keep-outs, the edge, plane landing and copper on every layer (THT pads, back-side pads and tracks) are checked as before.
- **`no_site` is decision-ready.** The reason lists the refused-site counts by cause (`under U1's body`, `track of /PA0 on F.Cu`, `C5's same-net pad`, `off the plane fill`, …), so the AI knows what to move.
- **Self-check.** The response's `self_check` runs `plane_connection` on the result: after a dry run on the board text with the plan's items added (zones not refilled; new same-net vias sit inside the fill by construction), after apply on the board read back from KiCad. It gives `before` and `summary` counts, `failing`, and per pad `status`, `connection`, `stub_mm`, `via`, `via_shared_with`, `warnings`, `exception`, `detail`. Apply still goes through the DRC gate (`gated_commit`).
- **Dry run without KiCad.** `dry_run` plans from the saved file when KiCad is unreachable or does not have the board open (`board_source: "saved_file"`); board access is now `ApplyModeDependent`.

**Other fixes found on the way:**
- A tie into an exposed pad (`via: false`) created a via at its end on apply anyway; now no via is created, and the same holds for a shared stub.
- A tie's end (no via) is checked against copper on the pad's layer only; a via site still against every layer.
- `reaches_plane_with` refused sites within a via radius of the fill's fracture slits (the zero-width cuts KiCad uses to join holes to the outline), as "off the plane". Slits (an edge walked once each way) are no longer edges. Plane fills are indexed (y bands for even-odd, a 1 mm grid of solid edges), so a 140-pad board plans in about 1.5 s in a debug build.
- On the `fanout_regress2` fixture the QFN's exposed-pad grid drops from 9 to 5 vias: 4 touched C6.2, a GND pad of a back-side capacitor under the QFN. The test now says so.

**Sources (doc DB):**
- `xilinx-ug483-7series-pcb`: p.24 "Vias should be butted directly against the pads … more optimally located at the sides of the pads … Via placement at the sides of the pads decreases the mounting's overall parasitic inductance by increasing the mutual inductive coupling of one via to the other" (side placement); p.30 no connecting trace, via-in-pad "an option for reducing parasitic inductance" (`via_in_pad`), sharing vias among capacitors "should not be used under any circumstances" (no cap–cap sharing).
- `learnemc-decoupling-widely-spaced-planes` (planes > 0.5 mm): sharing the device's via "is optimal" if near enough; "never share a via with an active device when they are located on opposite sides"; "Locate the two capacitor vias as close together as possible" (partner point); "Never use traces … Locate the via adjacent to the mounting pad" (`share_max_gap`).
- `learnemc-decoupling-closely-spaced-planes` (≤ 0.5 mm): "Do not let high-frequency decoupling capacitors share a via with an active device"; "If there is no room for the via adjacent to the pad, then move the whole capacitor" (why `no_site` names the blockers rather than allowing a long trace).
- `eurocircuits-tombstoning`: "a minimum of 0.25mm from the edge of the component pad to the edge of the actual hole"; via filling helps but moving the hole "at least 0.25mm" away "is a more reliable solution" (`via_hole_gap`, in-pad only when declared); "make the track width to each pad of the component the same width" (symmetry). The guide measures to the *hole* edge, so with a 0.6/0.3 mm via the copper sits 0.1 mm from the pad: butted against it, as UG483 asks.
- Exceptions (hot loop, crystal, split ground, `vendor_reference_ground`, `no_plane`, `datasheet`) are the Pass 18 kinds, read through the judge; their sources are echoed per pad.

**Tests (`fanout::low_inductance_tests`, 15; lib 2004 → 2019 passed):** own via per pad beside the pads on one side, drill gap ≥ 0.25 mm and judged `pass`; side facing the IC (above and below); symmetric widths and `via_in_pad` for both pads, never in pad without it; no via near another part's same-net pad, no `daisy_chain` after (fails with the obstacle fix reverted); share allowed (widely spaced, same side) and judged `shared_via_ok`, refused with `never`; refused with close planes, unknown spacing, and across sides, each with its reason; capacitor–capacitor never shared; a `datasheet` exception reported with its source and no via; keep-out, THT and back-side pads never hit; via kept from under another part's body, allowed with `avoid_courtyards: false`, a back-side courtyard not blocking; every plane pad gets a decision; shared stubs write no via; legacy mode equals the old planner; fracture slits; courtyard outline (cut QFP corner) vs body. The ignored `fanout::board_validation::pass24_board_validation` (env `PASS24_BOARD`) reruns the board validation below.

**Validation on copies of the three boards (offline: kicad-cli DRC with project rules and zones refilled, the same comparison as the DRC gate; judge = `plane_connection` with each board's intent; the saved boards were never touched).** The saved boards have moved since Pass 18: they now fail 2/49 (demo), 3/60 (module) and 23/140 (Ethernet).

| Board | Saved board fails | A. in place: vias added → fails after (before = previous column) | B. GND/+3V3 ripped, then fan-out: vias / shared / no_site → pass, unverified, fail | Legacy on B | C. all routing ripped: vias / shared / no_site → pass, unverified, fail | Legacy on C | New DRC errors |
|---|---|---|---|---|---|---|---|
| `stm32_demo` (49 plane pads) | 2 | 1 → 1 | 44 / 1 / 4 → 45, 4, 0 | 44 vias → 43, 5, 1 | 47 / 0 / 2 → 47, 2, 0 | 47 → 47, 2, 0 | 0 in every run |
| `stm32_nrf_module` (60) | 3 | 1 → 2 | 45 / 1 / 14 → 48, 12, 0 | 49 → 48, 11, 1 | 53 / 1 / 6 → 55, 5, 0 | 54 → 52, 6, 2 | 0 (7 pre-existing) |
| `eth_board` (140) | 23 | 15 (9 pads + an exposed-pad grid) → 14 | 137 / 0 / 19 → 121, 19, 0 | 129 → 111, 27, 2 | 152 / 0 / 4 → 136, 4, 0 | 146 → 129, 10, 1 | 0 |

- Unverified pads after a fan-out are the `no_site` pads, left unconnected (KiCad's unconnected count drops, e.g. Ethernet C: 277 → 144 against 150 for legacy). The low-inductance planner never leaves a fail; legacy leaves 1–2 (shared or chained vias) in every scenario.
- **In place** fixes only what fails and keeps everything else: the remaining fails are pads with no legal site within 1.5 mm (Ethernet U1.28: tracks of /ETH_NRST and /ETH_TX_EN and the fill edge; demo C9.2: track of /USB_D_P and C10's body), which the response names. The old long traces stay (harmless; not removed).
- **Own-via connecting trace** (C): mean 0.13 / 0.19 / 0.19 mm, max 0.42 / 0.91 / 1.46 mm. Placements on Ethernet C: 66 side, 12 end, 5 corner, 50 outward (IC pins), 3 grids.
- **Routability (`check_routability` internals, KiCad airwires):** plane nets are not routing demand, so the fan-out changes only obstacles. On the bare boards (C) the verdict stays `tight` with the same crossings (244 / 30 / 95); density utilisation rises 0.929 → 0.935, 0.656 → 0.671, 0.521 → 0.529 (legacy the same); RUDY overflow 0.0010 → 0.0020 on Ethernet, unchanged elsewhere. On the routed boards (A, B) there is almost no demand left and nothing moves.
- Planning time (debug build, judge included): 0.3 s, 0.9 s and 1.5 s.

**Known limits:**
- Part kinds (capacitor, device) come from the reference prefix, as in the judge. A shared via must already exist (judged `via`/`via_in_pad` for a device pin) or be planned in this run; the planner does not move an IC pin's via towards its capacitor to make sharing possible, so sharing happens rarely (1 pad on demo and module, 0 on Ethernet).
- The cost weights, the 0.5 mm share gap, the 15 mm IC search and the courtyard-margin body are Konnect judgements. "Body" assumes the KLC 0.25 mm margin; a footprint with a larger margin (connectors, 0.5 mm) is treated as a slightly larger body.
- Sites are judged on pad rectangles (rounded pads are conservative) and on the file's fill; a dry run does not refill zones, so a new via can still cut another net's thin neck (the DRC gate's unconnected check catches that on apply).
- No live KiCad session was used: apply over IPC, the read-back self-check and the `saved_file` fallback over MCP were exercised only as far as noted in the final report; the offline harness replays the gate with kicad-cli.
- The stub runs from the pad centre to the via centre. Old long traces of in-place pads are left on the board.

### Review fixes (independent Opus review of c80dea3)

The review reproduced the board numbers and found one high, two medium and eight low items. All are fixed in "fix(fanout): Pass 24 review fixes"; each H/M item has a regression test that fails with the fix reverted.

| # | Finding | Fix | Test |
|---|---|---|---|
| H1 | Verdicts were keyed by `REF.PAD`, so same-numbered pads collapsed: a SOT-223's pin 2 and tab 2 (Ethernet U9), the switches' pads 1, 1, 2, 2. One pad's verdict decided both, depending on file order. | The judge's `measured` gains `pad_uuid` and `at`; the planner keys verdicts by `pad_identity` (UUID, else name and centre). `pads[]` and `self_check.pads[]` carry `pad_uuid` and `at`. On the Ethernet board it is the tab that fails (7.15 mm) and pin 2 that passes; pin 2 no longer gets a via it does not need (in place: 15 → 14 vias). | `same_numbered_pads_get_their_own_verdicts_and_decisions` (both file orders) |
| M1 | A via could land in another small pad of the same part on the same net (two GND pins at 0.65 mm pitch; the judge then called the neighbour `via_in_pad`). | Pad obstacles carry their centre and size; only the pad itself and its part's exposed pad (short side ≥ 2 mm) are free. Applies to `legacy` too. | `a_via_never_lands_in_a_neighbouring_pin_of_the_same_part` |
| M2 | No test went through `handle_fanout_to_plane`. | Response assembly is `fanout_response`, the IPC items `fanout_ipc_items`. Handler tests with KiCad unreachable: argument refusals (`mode`, `share_with_ic`, `via_in_pad`, `via_hole_gap`), the saved-file dry run with `self_check`/`before`, apply refused without writing; the items (own via: via + stub; shared/tie: stub only; in pad: via only; unknown net is an error). | `fanout_handler_tests` (5) |
| L1 | A failed read-back after a committed fan-out turned success into an error. | The read-back is optional; `self_check` then carries a note. | `the_response_survives_a_failed_read_back_and_names_an_empty_apply` |
| L2 | A non-dry run with nothing to place said "planned (dry run…)". | Stage `nothing to place: the board as it is`; `locked` only when items were created. | same |
| L3 | `legacy_mode_is_the_old_planner` compared `plan()` with itself. | Replaced by `legacy_mode_keeps_the_old_placement`, which pins the old result (via straight out along the axis, 0.05 mm off the pad). The obstacle fixes do change legacy plans: `fanout_regress2`'s exposed-pad grid 9 → 5 (documented above). | — |
| L4 | Two tests were weak. | The keep-out/THT test requires both pads planned and passing; the same-net-neighbour test has a tight box, requires C6.2 `no_site` naming C5's same-net pad, C5.1 planned, and no legacy via for C6. | — |
| L5 | `F.CrtYd` and `B.CrtYd` were merged into one even-odd outline (a footprint drawing both looked hollow). | Only the footprint's own side's courtyard. | `small_chips_have_a_smaller_courtyard_margin` |
| L6 | "KLC F5.3, 0.25 mm" had no doc-DB source. | klc.kicad.org and gitlab.com are blocked here (proxy 403). The KiCad footprint generator's own parameter files are in the DB instead: `kicad-fpgen-ipc7351b-two-terminal` (IPC-7351B courtyard excess, nominal: 0.15 mm below 0603, 0.25 mm at and above), `kicad-fpgen-ipc-definitions` (gull-wing/J-lead: 0.25 mm nominal), `kicad-fpgen-config-klcv3` (`courtyard_offset` default 0.25, connector 0.5, BGA 1). The margin is now per part (`courtyard_margin`). | same |
| L7 | New-mode `skipped[]` reasons are no longer `ALREADY_REACHES_PLANE`. | Documented in API_MIGRATIONS. | — |
| L8 | Sharing over a stub up to 0.5 mm conflicts with LearnEMC's "under no circumstances should a trace be used between the decoupling capacitor mounting pads and the vias". | `share_max_gap` defaults to "butted": no further than an own via would sit (drill edge `via_hole_gap` from the pad, plus one 0.05 mm step; 0.15 mm copper gap for a 0.6/0.3 mm via). A number is an explicit opt-in, a Konnect judgement. The tension remains: LearnEMC calls sharing "optimal" if the cap is "near enough", and Konnect reads "near enough" as butted. | `a_capacitor_shares_an_adjacent_ic_via_…` (0.32 mm: own via by default, shared with `share_max_gap: 0.5`) |

Also: three MCP dispatch tests used fixed names in the shared temp dir and collided across worktrees; they use `tempfile::tempdir()` (separate commit). Lib tests: 2019 → 2027 passed.

**Validation after the review fixes** (same harness and copies). Columns: fails before → vias added → fails after; for B and C: vias / shared / no_site → pass, unverified, fail.

| Board | A. in place | B. GND/+3V3 ripped | Legacy on B | C. all routing ripped | Legacy on C | New DRC errors |
|---|---|---|---|---|---|---|
| `stm32_demo` (49) | 2 → 1 → 1 | 43 / 0 / 6 → 44, 5, 0 | 43, 5, 1 | 47 / 0 / 2 → 47, 2, 0 | 47, 2, 0 | 0 |
| `stm32_nrf_module` (60) | 3 → 1 → 2 | 46 / 0 / 14 → 48, 12, 0 | 48, 11, 1 | 53 / 0 / 7 → 54, 6, 0 | 52, 6, 2 | 0 (7 pre-existing) |
| `eth_board` (140) | 23 → 14 → 14 | 134 / 0 / 22 → 118, 22, 0 | 109, 29, 2 | 150 / 0 / 6 → 134, 6, 0 | 128, 11, 1 | 0 |

- With the butted default no via is shared on these boards (the two earlier shares were 0.27 and 0.30 mm away). The stricter body margin for small chips (0.15 mm) and the same-part pin obstacles cost a few sites: the low-inductance planner now places 0–3 fewer vias than before the review, and still never leaves a failing pad where legacy leaves 1–2.
- Routability (C) is unchanged by the fixes: verdict `tight`, same crossings, density utilisation +0.006 to +0.015 with either planner.

**Revised known limits:**
- Sharing needs an IC via already butted against the capacitor pad (existing, or planned earlier in the run); the planner does not steer an IC pin's via towards its capacitor, so with the default it shares rarely (0 pads on these boards).
- The cost weights, the 15 mm IC search and the "smaller than 0603" test (two pads, courtyard ≤ 2.4 mm) are Konnect judgements; the courtyard excess values are IPC-7351B nominal as encoded by KiCad's footprint generator, not read from IPC-7351B itself or from KLC F5.3 (both unreachable here).
- Pad identity uses the file's pad UUID; a board without pad UUIDs falls back to name and centre (3 decimals).
- Apply over live IPC is still not exercised against KiCad; the handler tests cover argument handling, the saved-file dry run, response assembly and the IPC item list.

**Second review (re-review of 1fc8ba3): merge, with two small fixes applied:**
- The input schema no longer advertises `share_max_gap` default 0.5. Omitting it means butted, as the code does. A client that fills in schema defaults would otherwise have silently opted back into sharing over a short trace.
- `courtyard_margin`: an `X*` reference whose footprint is a crystal, oscillator or resonator keeps the standard 0.25 mm, not the 0.5 mm connector offset (test `a_crystal_referenced_x_keeps_the_standard_courtyard_margin`).
- **Known, not fixed:**
  - Exception pads that are on no plane net are emitted without `pad_uuid`/`at`, so they never match a planned pad. No effect today: such nets have no inner zone and are not fan-out nets.
  - `schematic_placement_tests::native_placement_preserves_unique_and_reused_paths_with_committed_readback` still fails intermittently in full runs and passes alone. This predates Pass 24.

## Pass 25: Tier 2 live-validation fixes

**What was run:** the Tier 2 tools against a running KiCad 10.0.8 pcbnew over IPC (headless Xvfb, release binary at 703bf6f, Freerouting 2.3.0), on copies of `stm32_demo`, `stm32_nrf_module` (also a copy with teardrops enabled on all 198 SMD pads) and `eth_board`. The undo history was read from pcbnew's Edit menu, and the board counts from its status bar.

**Confirmed live (no change needed):**
- `check_routability` reads the open board (`board_source: "ipc"`). An unsaved live move changes its airwires (demo D2 moved: 0 → 2 airwires), while the saved file still gives 0. After routing, the live and saved readings are identical (16 airwires, 11 demand), and they match pcbnew's "Unrouted" count.
- `fanout_to_plane`:
  - The applied `self_check`, read back from KiCad, equals the dry run on every pad of every board (demo 49, module 60, Ethernet 140). The one exception is cosmetic: on 4 Ethernet exposed pads with via grids, the "via" field names a different via of the grid.
  - On save and re-read, `plane_connection` gives the same result for every pad, and planning again places 0 vias.
  - The DRC gate ran before and after the fan-out and found 0 new errors.
  - One undo entry ("Fan out to plane"); one Ctrl-Z removes the whole fan-out.
  - A forced gate failure (a `.kicad_dru` rule that forbids GND vias) is rolled back byte for byte: the saved file's md5 is the same before and after. With teardrops enabled, this also holds.
- `apply_specctra_ses accept:"per_net"`:
  - The track, via and unconnected counts it reports match pcbnew's status bar.
  - A clean import leaves 1 undo entry.
  - With a rejected net (one forced with a width rule, and one natural case where Freerouting crossed a track on `/NRF_TX`), the call leaves exactly 3 entries. The second Ctrl-Z re-creates the rejected routes, as the warning says.
  - Teardrops: tracks created over IPC do get teardrop zones (8 for 4 nets). A rejected net's teardrops leave with its routes, and the kept nets' teardrops survive the save. `rip_up_nets` removes a net's teardrops with its tracks.
- `rip_up_nets` works live by nets, by footprint walk (locked fan-out copper is kept and the walk stops at plane vias) and by region with nets. Each call is one undo entry.

**Fixed:**

| # | Found live | Fix | Regression test (fails without the fix) |
|---|---|---|---|
| 1 | Tag-Connect TC2030 contacts (`connect` pads on F.Cu, no drill; on the module J2/J7 and the Ethernet board J3) were read as through-hole. `fanout_to_plane` reported them `through_hole` ("reaches every layer, the plane included"), so after a GND/+3V3 rip-up they kept no connection (4 of the module's 17 open plane airwires). The judge left them out of `plane_connection`, and routability counted them as all-layer ends. This is the "J2/J7 pad-5 gap" of Passes 17 and 22. | `collect_pads`: `smd` is `kind == "smd" \|\| kind == "connect"` (single-layer, no drill). Applies to the fan-out, the judge and `check_routability`. | `a_connect_pad_is_single_layer_and_gets_its_own_via` |
| 2 | After the DRC gate rolls back a gated commit (`fanout_to_plane`, `route_path`), the undo history holds 2 entries ("Fan out to plane", "Undo Fan out to plane"). One Ctrl-Z in pcbnew re-created the refused fan-out (vias 52 → 95, all failing the rule), with no warning. `apply_specctra_ses` already warned about this. | `gate_rollback_error`: the rollback error, and the "does not serialise" error, name both entries and say that one Ctrl-Z re-creates the refused items. | `a_rolled_back_gate_warns_that_ctrl_z_re_creates_the_items` |
| 3 | `check_routability` with `airwires: "mst"` on the routed demo gave a false `tight`: "J1 north side: neighbouring pads that both need a trace are 0 mm apart". These are the USB-C receptacle's stacked VBUS contacts, A4/B9 at one position. | The fan-out pitch check skips neighbours on the same net; one trace serves both. | `stacked_pads_of_one_net_share_a_trace` |

**After the fixes** (debug build of this branch):
- **Saved module board:** the judge now sees 64 plane pads (it saw 60): 5 fail and 2 unverified, where it reported 3 fails before. The fan-out plans vias for J2.1/J2.5/J7.1/J7.5, and the result is 2 fails, 62 pass.
- **Live, on the module after a fan-out:** the dry run and the apply both place 4 vias (8 items), with 0 new DRC errors. Unconnected items go from 20 to 16, and the self-check matches.
- **The demo board with `mst` airwires:** `fine`.
- **Tests:** `konnect-core --lib` 2031 passed, 0 failed (was 2028).

**Not fixed (noted):**
- With `airwires: "mst"`, plane nets are not joined through zone fills: 59 plane airwires against KiCad's 5 on the demo. Plane airwires are not demand, so the verdict does not change. Signal demand was 13 against 11.
- A gated rollback, or a per-net round, still leaves its entries in the undo history. KiCad's IPC has no way to drop a pushed commit.
- `route_path` judges `pad_type == "smd"` from IPC and does not treat `connect` pads the same way.

## Pass 26: Tier 2 integration fixes

**Problem (Tier 2 milestone review, `reviews/tier2-fable-review.md`):** the three Tier 2 tools worked one by one but did not compose. Five places had their own idea of a plane net. After a normal fan-out that left `no_site` pads (scenario B on `stm32_demo`: 5 open plane pads), `check_routability` said `fine … autoroute` while `export_specctra_dsn` handed all of GND and +3V3 to Freerouting (40 GND wires, 61 violations). The pre-check also called blocked airwires `fine`, and it called estimates (UG1099 row rule, class-width cuts) `doomed`.

**Principle:** each tool returns decision-ready, verified results that agree with the others, so the AI needs few steps. A regression test now chains the tools (below), because the per-pass reviews never ran them in sequence.

**Sources (doc DB):**
- `freerouting-2-3-0-structure-java`: a `(type power)` layer is not routed on.
- `freerouting-2-3-0-network-java`: a net is routed at its class width.
- `xilinx-ug483-7series-pcb`: p.24 "Vias should be butted directly against the pads"; p.30 one land to one via; sharing vias among capacitors "should not be used under any circumstances".
- `learnemc-decoupling-widely-spaced-planes`: "Never use traces on decoupling capacitors! Locate the via adjacent to the mounting pad".
- `eurocircuits-tombstoning`: 0.25 mm pad edge to hole edge. Tombstoning "is related mainly to Passive Components with 2 terminals"; a hole too close for "a reliable Soldermask Dam" lets solder wick into it.
- `xilinx-ug1099-bga-design-rules`: Eq. 2-1 is "a quick way to estimate the number of routing layers"; the outermost-row rule.
- `wang-iccad06-escape-layer-minimization`: C traces per gap.
- `holden-tt42-density-equations`: section crossing.
- `kim-iccad11-simplr`: estimators miss what a router sees.

### H1: one `plane_status` module (`tools/plane_status.rs`)

**Plane layers** (one rule for everyone; as revised by the review, M-D below):
- the intent's `plane_layers` for the net;
- every layer where the net's zone copper (fill, else outline) covers ≥ 25 % of the board's outline box (Konnect judgement);
- and every inner layer typed `power` with a zone of the net, when that pour can serve the net's pads (else `kept_partial_plane`, see the re-review fixes);
- else every zone layer of an intent role `plane` net.

A **plane net** has an inner plane layer, or the role `plane`.

**Disposition** (what the export does):
- **`left_to_plane`**: the net has a solid plane (inner, not `mixed`). Such a net *always* leaves the routing job.
- **`kept_for_mixed_plane`**: every inner pour is on a mixed layer; the net stays in the job and its airwires are demand.
- **`kept_no_inner_plane`**: an outer-only role `plane` net; it stays in the job.

What a solid plane does not reach is reported, never routed as traces:
- SMD pads with no way down (from the judge);
- vias and through-hole pads the fill misses, directly or through the net's own tracks and SMD pads (`off_plane`; this is the old Pass 17 fill check, now following tracks);
- a fill note (no fill in the file; a fill in pieces).

Per pad, the module derives a state from `plane_verdicts`: `connected`, `fails_rule` (daisy chain, long stub), `unconnected`, `unverified` or `excepted`. A through-hole pad off the fill is `unconnected` (`connection: off_plane_fill`).

**Consumers:**

| Place | Before | Now |
|---|---|---|
| `fanout_to_plane` default nets | any inner zone | `PlaneNets::fanout_nets` (with the intent) |
| `check_routability` demand | power layer, mixed pour, or ≥ 50 % pour (outer too); never demand | not demand only if `left_to_plane`; kept plane nets are demand (`airwires.plane_nets_in_job`); open plane pads are a `tight` reason |
| `plane_connection` judge | coverage or role | `plane_layers_by_net` (same rule, same code) |
| `rip_up_nets` footprint walk | any zone = plane | plane nets by the rule (or role `plane`) stop at vias; every net stops where its copper enters its fill |
| `export_specctra_dsn` | left out only if the legacy walk found every pad fanned **and** the fill reached every drop | solid plane → always out; `plane_pads_unconnected`, `plane_status`, `next_step`; only solid plane layers retyped `power` |
| `apply_specctra_ses` | DRC and connectivity only | imported copper of a plane net that makes a pad newly fail `plane_connection` rejects the net in `per_net` (`reason` names the pads) and rolls back `all` |

**Review "Uncertain" (THT pad vs legacy walk):** the export no longer runs the legacy walk. The judge counts a through-hole pad as a way down. A through-hole *drop* off the fill is reported, and does not keep the net in the job. On the ripped Ethernet copy this was the case that still kept all of GND in the job: J2's two shield pins.

### H2, H3 and recommendation 2: action first

- **`fanout_to_plane`:**
  - Leads with `unconnected_pads`, `needs_action` and a `next_step` that names each open pad with its blockers.
  - When the export will leave the pad's net to the plane, the `next_step` says the autorouter will not connect the pad.
  - The open pads come from the same `plane_status` the export uses, through-hole pads off the fill included.
- **`check_routability`:**
  - `needs_action[]` comes first: `fan_out_plane_pads`, `join_through_hole_pads_to_plane`, and `rip_up_and_reroute`.
  - `rip_up_and_reroute` (H3) lists the blocking nets per blocked airwire and the group to route again. An open airwire whose line crosses other nets' copper on every routing layer gives `tight` (`crossings.blocked_everywhere`, judgement; plane nets are never rip-up candidates).
  - Open plane pads give `tight` (`planes.unconnected_pads`, whole board only). When that is the only reason, the recommendation says routing itself is near no limit.
  - New output: `planes{}` and `airwires.demand_net_names`.

### H4, M1: doom only on true lower bounds at the fab minimum

- **Escape** (`escape.rs`, `layers_lower_bound`):
  - Every interior signal (no pad of its net on the outer ring) must cross the closed loop through the outer ring.
  - On the pads' layer it crosses through the ring's gaps: Wang's C per gap at the fab minimum, corner gaps included (perimeter parts), or the 2(cols−1)+2(rows−1) gaps of a grid.
  - Every other layer is taken as free: ⌊loop length/(w+s)⌋ traces.
  - `doomed` only when even this cannot carry them. The UG1099 row rule and the perimeter channel estimate (`layers_needed`) give `tight` (`escape.row_rule`).
  - The review's 8×8 BGA at 0.8 mm (C = 1, 2 layers): the row rule says 3; the lower bound is 2 (36 interior balls, 28 on top, 88 lanes below). Result: `tight`.
  - A QFN with a signal centre pad on one layer now escapes through a corner gap (`tight`). It is `doomed` only when no gap takes a trace even at the fab minimum.
- **Cuts:**
  - `proves_doom` compares the forced crossings with `capacity_lanes_at_fab_minimum`.
  - When they fit only necked down, the reason is `tight` (`cut.neck_down`). The module "wall" case (7 nets, 6 class lanes, 10 at the fab minimum) is now `tight`.
- **Low:** a net's own via or pour on the cut line counts as already crossing it (`Board.straddlers`).

### M3: one per-net rule resolver

`routability::NetRules` resolves a net's class (`netclass_assignments`, then `netclass_patterns`, else `Default`). It raises the width to any `.kicad_dru` `track_width` minimum that names the net (`A.NetName == '…'`, layer-limited rules too; `!=` conditions ignored), and gives the class via. It is used by:
- the pre-check (`NetRules::for_board`);
- `fanout_to_plane` and `route_path` (`netclass_fanout_options` now builds on it; it read patterns only);
- the export: a net whose `.kicad_dru` width is wider than its DSN class moves into its own class `konnect_width_<n>`, a copy of the old one at the new width (`widened_classes`).

The DRC gates already run KiCad's DRC with the same `.kicad_dru`.

**Low (schema defaults):** `fanout_to_plane` no longer advertises defaults for `via_size`, `via_drill`, `track_width` and `clearance`. Omitted, the net class applies. This is the bug class of the `share_max_gap` default fixed in Pass 24.

### M2: per-pad blame in the fan-out gate, `exclude_pads`

`gated_fanout_commit` maps every created KIID to its pad.
- New DRC errors are blamed on the pads whose items they name, and only those pads' items are deleted, in one more commit (`drc_gate.rejected_pads[]` with up to 3 errors each, `undo_entries: 2`).
- The board is checked again after the deletion.
- The whole fan-out is undone when:
  - an error names no created item;
  - more than half the pads are blamed (a project rule refusing it whole);
  - errors remain;
  - or unconnected items rise.
- The rollback message names the third undo entry when there is one.
- `exclude_pads: ["REF.PAD"]` leaves pads out (`action: excluded`).
- `route_path` keeps the all-or-nothing `gated_commit`.

### M4: compact responses

`fanout_to_plane` defaults to `verbosity: "summary"`:
- `pads[]` lists only the pads that need action, one row each, merging the decision and the self-check;
- `decisions` gives the counts;
- `fanouts`, `skipped`, `self_check.pads` and the full `all_pads[]` come with `verbosity: "full"`.

Ripped Ethernet board: 16 kB, against 199 kB for full (the review measured 124–178 kB).

### M5: calibration claims

The verdict is not a ranking. In-sample, every real board reads `tight`. The 16-run calibration (Pass 23) had one `doomed` row, the wall board, which is now `tight` by M1, so "16 of 16 consistent" no longer holds as stated. The `tight` recommendation now says so ("tight is the usual verdict for a real board; it does not predict how many nets stay open").

The new reasons are judgement, uncalibrated:
- `crossings.blocked_everywhere` has one data point (the module's /NRF_TX and /SWDIO, which failed three grouped retries);
- `planes.unconnected_pads` is a fact more than an estimate: the export does not route those pads.

The 16 board copies were not kept, so the table was not re-run.

### Low

- **Reason text:**
  - "against the pad" with UG483 only when the via is butted, within one 0.05 mm step of the drill-gap position; otherwise "not butted … closer sites are blocked".
  - The 0.25 mm hole gap is cited as tombstoning for two-terminal parts only, and as a soldermask dam against wicking for other pads.
- **`name_pairs`** knows `_DP` / `_DM`.
- **Guard test:** `schema_parameter_usage` now reads tool modules in subdirectories. It never found `check_routability`'s handler in `tools/routability/`, which is a hidden failure since Pass 23.

### The chained regression test

`tools::tier2_chain_tests::ripped_board_fanout_precheck_and_export_agree_on_planes_open_pads_and_demand`.

**Fixture:** `tests/fixtures/stm32_demo_ripped.*` is `stm32_demo` with GND/+3V3 tracks and vias ripped and zones refilled by kicad-cli, plus KiCad's DSN of it, the project, the rules and the intent (see the README).

**Steps:**
1. **Ripped board:** the plane set is {GND, +3V3}, both `left_to_plane`.
2. **Fan-out** as the handler plans it: the fan-out's nets are that set, and `no_site` pads are left. The open pads after it (C4.1, C5.1, C7.1, U1.9 on +3V3; C8.2 on GND) are a subset of `no_site`; J1.B12 is `no_site` but passes after the fan-out, through the via planned for its stacked twin J1.A1 at the same position. `fanout_response` reports exactly those pads, its `next_step` names the export consequence, and it is compact.
3. **`check_routability`:** the same plane set, no `plane_nets_in_job`, the same open pads in `planes` and `needs_action`. The verdict is `tight` with the plane-only advice, and no plane net is demand.
4. **`lower_grouped`** of the Default class (the review's call): `left_to_planes` is the same set (the review got `[]`), GND/+3V3 are in neither the job nor the manifest, and `plane_pads_unconnected` is the same pads. The pre-check's demand for the same group is a subset of the job.
5. **Per-net plane judge:** a GND/+3V3 track daisy-chaining an open pad to a connected one is reported by `new_plane_fails`.

### Scenario B re-run (`scenario_b`, ignored harness; Freerouting 2.3.0, 18 passes)

| | Review (703bf6f) | Pass 26 |
|---|---|---|
| `check_routability` on the fanned board (KiCad airwires) | `fine`, demand 0, "autoroute" | `tight`: `planes.unconnected_pads`. 5 open pads, the same as KiCad's 5 plane airwires; needs_action names them; "routing itself is near no limit" |
| `lower_grouped` (Default class) | `left_to_planes: []`, GND and +3V3 in the job | `left_to_planes: [+3V3, GND]`, 46 job nets, `plane_pads_unconnected` = the same 5 |
| Freerouting | 98 s, 77 → 44 unrouted (router's count), 40 GND wires (151 mm) and 11 +3V3 wires, 61 violations | 17 s, 0 plane-net wires. The router's own count was 43 → 20 unrouted, 4 violations |
| Session imported by KiCad on a locked copy, then kicad-cli DRC | not done | +24 items (pad snaps), 0 DRC errors, unconnected 5 → 5: exactly the 5 open plane pads |

On the Freerouting row: Freerouting counts KiCad's fixed signal wiring as unrouted; KiCad's DRC had 0 signal airwires before and after.

**Ripped Ethernet copy:** 136 vias; 22 `no_site` and 2 shield pins off the fill.
- Fan-out: `unconnected_pads: 24`.
- Pre-check: 24 open plane pads, equal to KiCad's 24 plane airwires; `rip_up_and_reroute` names the nets.
- Export: `left_to_planes: [+3V3, GND]`, 24 open pads.
- Before the track-following fill check and the always-out rule, the shield pins kept all of GND in the job.

**Saved boards** (copies; `check_routability` with KiCad airwires; originals' md5 unchanged):

| Board | Before | Now |
|---|---|---|
| `stm32_demo` | `fine` | `fine` |
| `stm32_nrf_module` | `fine` (3 demand airwires, 2 plane airwires) | `tight`: `crossings.blocked_everywhere` (/NRF_TX, /SWDIO; rip-up candidates /BOOT_SW, /NRST, +5V, /NRF_IRQ, /NRF_RESET, /NRF_RX, /SWCLK) and `planes.unconnected_pads` (J2.5, J7.5) |
| `eth_board` | `fine` | `tight`: `crossings.blocked_everywhere`. GND is now `left_to_plane`: the J2 shield is tracked to the plane. Before this pass the export kept it for a partial pour |
| PoC `mcu_board`, `led_board` | `fine` | `fine` |

### Tests

- `konnect-core --lib`: 2047 passed, 0 failed (was 2031).
- Workspace: 2759 passed, 1 failed: the environmental `conformance_test` pin-label test.
- `schematic_placement_tests` fails intermittently in full runs, as before.

New tests:
- `plane_status` (4): coverage rule; local island; dispositions; tracked shield pin, with the off-plane through-hole pad as an open pad.
- Export:
  - an unfanned plane net still leaves the job and names its pads;
  - a `.kicad_dru` width gets its own DSN class;
  - the mixed/power split on a synthetic board.
- Routability:
  - H3 blocked airwire with rip-up candidates; H4 row rule vs lower bound;
  - QFN corner gap (`tight`) vs coarse rules (`doomed`);
  - M1 neck-down cut; straddling via and pour;
  - M3 resolver;
  - plane-pad reason and the unfilled zone.
- `route_verdict`: plane-net daisy chain rejected; `_DP`/`_DM`.
- Fan-out gate: blame by KIID, `exclude_pads`, item-to-pad map; compact vs full response; reason citations.
- The chained test.

The SES round-trip fixture (Freerouting 2.1.0, from a job that routed GND/+3V3 as traces) is now read without those nets: 95 of its 244 tracks and 7 of its 12 vias remain.

### Not done, or not verified

- **No live IPC run.**
  - `gated_fanout_commit`'s partial deletion and re-check run only inside the IPC closure. They are unit-tested through `blame_fanout_pads` and the item map, not against pcbnew.
  - The `per_net` plane check runs offline on the trial text with stale fills. A daisy chain shows in the track graph, but a pour-only connection may read `unverified`; only new `fail`s reject.
- `route_path` keeps all-or-nothing gating, and still checks `pad_type == "smd"` only (Pass 25 note).
- `with_dru` reads track-width minimums only (no per-net clearance rules). The fab minimum is still the project's `min_track_width` / `min_clearance`.
- A two-pad part's symmetric stub width can fall below a `.kicad_dru` minimum of the wider net. This is not seen on the benchmark boards, where only GND/+3V3 are fanned.
- Freerouting does not read the per-net `.kicad_dru` widths beyond `widened_classes`. Its neck-down at pins (VBUS 0.112 mm in Pass 22) is not addressed.
- The calibration table was not re-run (copies not kept). See M5.
- `WORKFLOW.md` (outside the worktree) was not updated.

### Review fixes (Opus review of be55ede, `reviews/pass26-opus-review.md`)

The review verified the M2 gate live (blame, partial delete, re-check, two undo entries) and the H1 chain on the live board (6 = 6 = 6 = KiCad's Unrouted). It found two chained gaps (H-A, M-A), three mediums and 13 lows.

| # | Finding | Fix | Test |
|---|---|---|---|
| H-A | A split or unfilled solid plane was left to the plane, but no tool made it an action: the pre-check said "routing itself is near no limit" | `PlaneNet.fill_issue` (`join_plane_pieces` with the pieces that carry drops, or `refill_zones`). Pre-check: a `needs_action` entry with the KiCad airwires between the pieces, and a `tight` reason (`planes.split_or_unfilled`). With KiCad airwires, plane-net airwires that no open pad explains are flagged (`planes.unexplained_airwires`, `check_plane_connectivity`). Export: `plane_fill_issues`, a warning and `next_step`. Fan-out: `next_step` names it, with the unverified pads | chained `a_split_plane_is_an_action_in_fanout_precheck_and_export` (GND fill replaced by two halves) |
| M-A | Plane nets the export keeps in the job (mixed pour, no inner plane) were demand, but their open pads were listed nowhere, and `per_net` rejected the whole net when a route joined such a pad | Semantics: the export routes a kept net as traces, so a pad that had no way down and is now joined by them is the expected result. `per_net` accepts it with `plane_rule_warnings` and rejects only a pad that was connected and now fails. The open pads are listed up front: pre-check `fan_out_kept_plane_net_pads`, export `kept_plane_pads_unconnected` and `next_step` ("fan them out first to keep the own-via rule") | chained `a_plane_net_kept_in_the_job_lists_its_open_pads_and_its_routed_joins_are_warnings` (In1.Cu typed mixed) |
| M-B | A refused IC via left the stub of a capacitor that shared it | `with_dependents`: a pad whose `shares_via_of` names a refused pad goes with it (`shared_via_removed`) | `gate_errors_are_blamed_on_the_pads_whose_items_they_name` |
| M-C | Summary mode silently changed the user's build scripts (eth `build.py` check passed whatever was left) | Summary mode keeps the non-pass skips in `skipped`. The scripts in the parent repo (`boards/*/build.py`, the single-sided variant, the module log script, `poc/fanout_check.py`, `poc/autoroute_check.py`) pass `verbosity: "full"`; not committed there | handler test |
| M-D | The 25 % threshold was unsourced; split power layers' small rails were not planes; a retyped signal layer was not reported | A zone on a power-typed inner layer is a plane: KiCad's own exporter writes the layer `(type power)` (`kicad-10-0-8-specctra-export`, `LT_POWER: layerType = T_power`), a layer Freerouting never routes on. Every rail of a split power layer is a plane net. Elsewhere 25 % stays, as the layer's largest pour only, and is labelled a judgement in `why`. The export reports `retyped_signal_layers` with a warning (type it power, or mixed if it is a routing layer) | `a_rail_on_a_power_layer_is_a_plane_and_a_local_pour_on_a_signal_layer_is_not`; export round-trip tests updated |
| L1 | A refused pad read `decision: "via"`; the advice looped | `refused_by_drc` with the error; advice: `exclude_pads`, remove the cause, or an intent exception | — |
| L2 | "Zones were removed … routed as ordinary nets" contradicted `left_to_planes` | Reworded | — |
| L3 | Pre-check `needs_action` pads unbounded (45 kB) | 20 per entry with `count`; `verbosity: "full"` (new argument) | — |
| L4 | Stacked same-number pads blamed and excluded together | Units keyed `REF.PAD@x,y`; `rejected_pads[].at`; `exclude_pads` takes either form | blame test |
| L5 | Dead code; the planner's own "any inner zone" plane geometry; impedance reference planes from any inner zone | `all_pads_reach_planes`, `fanout::plane_nets` are test-only. `plan_with_judge` restricts a plane net's via landing to its plane layers (`BoardGeometry::read_with`); a non-plane net named in `nets` keeps any inner zone. `design_intent::plane_layers` takes the plane nets' inner plane layers before its old fallback | lib suite |
| L6 | `plane_reach` joined tracks end to end only, segments only | T-junctions (an end on another segment's body) and arcs (sampled) join | lib suite |
| L7 | Escape lower bound counted pads, assumed a full ring | Counted by net; a depopulated outer ring uses the free-layer bound on the pads' layer too | `review_h4_…` unchanged |
| L8 | Resolver: no `NetClass`, `B.NetName` or clearance rules; no-`.kicad_pro` divergence; DSN unit assumed | `A.NetClass` width rules; clearance minimums on either item, by net or class; `for_board` always applies the `.kicad_dru`, with KiCad's default class (0.2/0.2, 0.6/0.3; `docs/KICAD_NETCLASS_DEFAULTS.md`) without a project; `widen_classes` leaves a non-µm DSN alone | `review_m3_one_rule_resolver_…` extended |
| L9 | Single-layer pads took their layer from the footprint side | The pad's own `(layers …)` when it names one copper layer (card-edge `connect` fingers on B.Cu) | lib suite |
| L10 | Rip-up advice named supply nets (+5V) among the first | Signal nets first; `supply: true` flags power and ground trunks | H3 test |
| L11 | Explicit non-plane `nets`: `no_site` pads not counted | They count as unconnected | — |
| L12 | The guard test indexed `routability/tests.rs` | Subdirectory `tests.rs` files are skipped | guard test |
| L13 | `next_step` cut mid-word | `cut_words` at a list or word boundary | — |

**Re-run on the reviewer's split-plane copy** (`reviews/pass26-live-artefacts/split`, KiCad-refilled keep-out across In1.Cu; `scenario_b` harness, KiCad airwires):
- Pre-check: `tight` with `planes.unconnected_pads`, `planes.split_or_unfilled` and `planes.unexplained_airwires`. `needs_action`: `fan_out_plane_pads` (5) and `join_plane_pieces` for GND (pieces at (115.2, 125.5) with 22 drops and (145.0, 129.3) with 16; the one KiCad airwire between them).
- Fan-out: `next_step` leads with the split and its 10 unverified pads.
- Export: `left_to_planes [+3V3, GND]`, 5 open pads, the fill issue in `next_step`.

**Tests:** `konnect-core --lib` 2049 passed, 0 failed. Workspace 2761 passed, 1 failed: the environmental `conformance_test` pin-label test. The flaky `schematic_placement_tests` failed in two intermediate full runs (other tests of that module, an IO race) and passed on re-run.

**Still not done:** locked copper is not known to the pre-check's rip-up ranking (rip_up_nets keeps it unless `include_locked`); the split-plane case is in the chained test only synthetically (two rectangles), the real KiCad-refilled split was run through the harness, not committed as a fixture; the 25 % judgement has no source (it now only decides non-power-typed layers).

### Re-review fixes (Opus re-review of 32efda8)

The re-review confirmed H-A, the live gate, M-B, M-C and L1–L13, and found one new high (Q4) and a medium on the M-A semantics (Q1). The user decided Q1: reject.

| # | Finding | Fix | Test |
|---|---|---|---|
| Q4 (High) | A 4 × 3.5 mm VBUS pour on power-typed In2 made VBUS `left_to_plane`: its 6 pads `no_site`, VBUS never routed, pre-check demand 0 | A pour that is a plane only by its power-typed layer is a plane net only if it can serve the net's pads (each within 1.5 mm of its fill, the judge's connecting-trace limit on the benchmark stack-up). Otherwise **`kept_partial_plane`**: in `PlaneNets::partial`, never in `nets`, so every consumer treats it as an ordinary routed net (not judged, not fanned by default, demand, in the export's job, its pour kept), and it is reported with the reason. The layer stays typed power (not routed on) | chained `a_local_power_layer_island_keeps_its_net_routed_in_every_tool` (the reviewer's pour, added to the fixture); `a_power_layer_island_is_a_plane_only_when_it_serves_the_pads`; the export round trip (a 1 mm +3V3 corner far from its pads is routed) |
| Q4 Low | "Largest pour only" left half of a split signal-typed layer neither routable nor a plane | Every pour over 25 % is a plane; the layer is solid for both nets | `a_rail_on_a_power_layer_is_a_plane_…` |
| Q1 (decided: reject) | Accept-with-warning let undocumented daisy chains through on kept plane nets | `plane_judgement` rejects every new `fail` on every plane net; documented exceptions reach the judge as `excepted_*` and pass. `plane_rule_warnings` removed, no opt-in. The export leaves a kept net's open pads out of its DSN `(pins …)`, so Freerouting never daisy-chains them, reports them, and its `next_step` says joined pads would be rejected. The pre-check counts their airwires as fan-out work | chained `a_plane_net_kept_in_the_job_leaves_its_open_pads_out_and_rejects_routed_joins` (expects `fails`, the pins absent from the DSN net) |
| Low | The split airwire counted under both `join_plane_pieces` and `unexplained_airwires` | Counted once (`airwires_between_plane_pieces`) | split test |
| Low | Rip-up did not know locked nets | `(locked yes)` / bare `locked` read on tracks and arcs; `locked: true`, ranked last | H3 test |
| Nit | Summary `skipped` listed J1.B12 and not refused pads | Pads that pass after the fan-out are left out; `refused_by_drc` pads added | chained test |
| Gap | The split test was synthetic with MST airwires | `tests/fixtures/stm32_demo_split.*`: the reviewer's KiCad-refilled split copy and kicad-cli's DRC of it; the test uses KiCad's 6 airwires | `a_split_plane_is_an_action_in_fanout_precheck_and_export` |

Also: `fill_joins_every_drop` and `BoardModel::read` are test-only (a non-test build warned).

**Tests:** `konnect-core --lib` 2051 passed, 0 failed. Workspace 2763 passed, 1 failed: the environmental `conformance_test` pin-label test.

**Not done:** the 1.5 mm island reach is a geometric proxy (pad edge to fill), not a full via-site search; a pad that is in reach but has no legal site is still `no_site` after the fan-out and listed as an open plane pad.

### Final check fixes (`reviews/pass26-opus-review.md`, "Final check": go, three Lows)

| # | Low | Fix | Test |
|---|---|---|---|
| 1 | For an outer-only plane net (`kept_no_inner_plane`, e.g. a 2-layer board's bottom pour), "fan them out (fanout_to_plane)" was a dead end: the fan-out drops vias only to inner planes | Pre-check: their open pads get `join_outer_plane_pads` (tool `route_path`: a short track and a via to the pour's layer, or the `no_plane` intent exception with its source), not `fan_out_kept_plane_net_pads`. The export's `next_step` says the same | `final_check_outer_only_plane_pads_and_track_ended_airwires` |
| 2 | A KiCad airwire ending on the track of a left-out pad group (not on the pad) was counted as demand | The tracks joined to a kept net's open pads (a walk over their copper) leave the job with them; an airwire ending on their copper is fan-out work | same test |
| 3 | The island reach was a 1.5 mm constant | It is the judge's limit for the net: the intent's `max_plane_stub_mm` (per net, then board-wide), else the stack-up default (`plane_stub_limit`, the same function `plane_connection` uses). The reason text names the limit used | lib suite (island tests unchanged on the JLC stack-up, 1.5 mm) |

**Tests:** `konnect-core --lib` 2052 passed, 0 failed.

## Pass 27: Tier 2 milestone re-review fixes

**Problem (`reviews/tier2-fable-rereview.md`):** the Tier 2 tools agreed at every step on solid-plane boards, but the chain did not close where the AI follows the tools' own advice:
- the rip-up advice looped, re-naming nets it had just had routed (N1);
- a declared intent exception hid an open pad (N2);
- a mixed-layer plane net was demand 0 in the pre-check, yet a whole net for the router (N3);
- sub-micron pad snaps counted as routed nets (N4);
- rule-failing pads were no action (N5);
- the response head was alphabetical (N7);
- the fan-out's "free a site" advice freed 2 of 5 pads (N6).

**Rule adopted from the reviewer:** every tool gets a chained test that follows its own advice and asserts that the open set shrinks, or that the tool says stop.

| # | Finding | Fix | Test (follows the advice) |
|---|---|---|---|
| N1 | `rip_up_and_reroute` did not converge (live: 23 rip-ups and 3 routes left one more net open); locked nets and the USB pair were named in the prose; two plans in one sentence | `check_routability` returns `rip_up_state` and takes it back as `previous_state`. An airwire gets one rip-up round, then `route_by_hand`. Nets routed in the last round are not proposed again (`recently_routed_blockers`). When the open set did not shrink, the pre-check says **stop** (`stop_rip_up`: `route_path` for the blocked airwires, the parts to move, pin swap later). Locked nets, pair halves (`name_pairs`) and USB nets are never proposed, only listed (`protected_blockers`). One plan: the grouped pass of the worst plus blocked nets leads; rip-up is its stated fallback | `n1_rip_up_advice_followed_converges_or_says_stop` (rip what it names, reroute the same way, call again: stop and no re-naming; reroute that frees the airwire: no stop) |
| N2 | An excepted pad with no copper dropped out of every open list | `plane_status` state `excepted_unconnected` (an intent exception with connection `none`). It stays open in the fan-out (`unconnected_pads`, `next_step`: route it with `route_path`, the router is not given the net), the pre-check (`connect_excepted_pads`, tool `route_path`, with the exception) and the export (`plane_pads_unconnected`, `next_step`) | `an_excepted_pad_with_no_copper_stays_open_until_routed_as_its_exception_says` (a datasheet exception on C7.1 and U1.9; the trace it asks for shrinks the open set) |
| N3 | A mixed-layer GND: demand 0, yet 58 connections for the router, 160 mm of GND thrown away by the import | A kept plane net (mixed or outer pour) whose pour already joins every other pad leaves the job (`kept_nets_already_joined`, warning); its open pads stay listed and out of the DSN pins. Airwires on a kept net's open pads are fan-out work | kept-plane chained test (GND on a mixed In1.Cu: out of the job, its open pad listed, a routed join rejected) |
| N4 | 24 nets "imported, complete" from 0.5 µm pad snaps | `parse_import_plan` drops wires shorter than 10 µm or with no width (`degenerate_wires_dropped`); such a net reads `no_routes`, already connected | `degenerate_session_wires_are_dropped` |
| N5 | `fails_rule` pads (23 on the saved eth_board) only in a list; demo read "Fine" | `fix_plane_rule_pads` (tool `fanout_to_plane`) and a `tight` reason (`planes.rule_failing_pads`). Plane reasons also apply to a group pre-check, so a group is not `fine` with plane work pending | lib suite |
| N6 | "Free a site" named 7 blocking nets; ripping all freed 2 pads | Each `no_site` pad carries `site_advice`, found by re-checking every candidate site with its blockers: `rip_up_one_net` (one other net's tracks alone block a site), `move_part` (only bodies block), or `no_single_change`. `next_step` quotes it | `fanout_site_advice_followed_frees_the_pad` (rip the named net, fan out again: the pad gets its via) |
| N7 | Keys alphabetical; thresholds table 6 kB; `rip_up_nets` one row per item | `serde_json` `preserve_order` (workspace; no test changed). The pre-check leads with `verdict`, `recommendation`, `needs_action`, `reasons`, `rip_up_state`. The thresholds table, and the escape reports of parts with no reason, only with `verbosity: "full"`. `rip_up_nets` lists items only with `verbosity: "full"` (new) and leads with `next_step`; the export's `next_step` follows `success` | lib suite |
| L1 | `drop_pins` dropped the wrong stacked twin | The DSN pin of the n-th repeat of a number is `REF-PAD@n` (KiCad's order) | `drop_pins_takes_the_right_stacked_twin` |
| L2 | "More than half" refused 1–3-pad fan-outs whole | Applies only from 4 pads | — |
| L3 | Unknown `exclude_pads` ignored | `exclude_pads_unknown` and a `next_step` note | exclude test |
| L4 | "Set the layer type to power" on a power layer | Only on a non-power inner layer | — |
| L5 | Non-plane `nets` read as plane pads to fan out | They are routed as ordinary nets, and the response says so | — |
| L6 | `group.nets` meant two things | The pre-check's group gains `job_nets` (the export's meaning) | — |
| L7 | "Autoroute" with nothing to route | "No routing demand is left"; with demand, names `lock_routing` or a group for a whole-board export | chained test |
| L8 | Plane-only group error named a field it lacks | Names `fanout_to_plane` and `check_routability` | export tests |
| L9 | Off-plane vias in prose only | `join_off_plane_vias` | — |
| L10 | The pre-check sent `no_site` pads back to the fan-out | It points to their `site_advice` | — |
| L11 | Import `next_step` led with zone refill after a failed route | Leads with the nets still open and `check_routability` | — |
| L12 | Reach-rule edges | Not changed: a pour over 25 % far from some pads is a real plane, so its far pads are `no_site` with `site_advice`. With no board outline every zone layer still counts as covering (unchanged; reported in `why`) | — |
| L13 | Legacy mode: empty `decisions` | Counts of fan-outs, skips and through-hole pads | — |

**Tests:** `konnect-core --lib` 2057 passed, 0 failed. Workspace 2769 passed, 1 failed: the environmental `conformance_test` pin-label test. The flaky `schematic_placement_tests` failed in intermediate runs (other tests of that module) and passed on re-run.

**Not done, or not verified:**
- No live IPC run of Pass 27.
- The rip-up state is passed by the caller (`previous_state`), not derived from the board: a call without it starts a new round.
- `site_advice` checks single changes only (one net, or part bodies). Two blocking nets read `no_single_change`. A locked blocking track is not marked.
- The export does not give an excepted pad's net to the router; it names the pads with `route_path` advice.
- Pin swap (the Tier 3 alternative in `stop_rip_up`) does not exist yet.

### Pass 27 review fixes

**Problem (`reviews/pass27-opus-review.md`, no-go):**
- the server refused `previous_state` (P1);
- the rip-up memory was echoed by the caller and its stall test compared counts (P2);
- `site_advice` could trade a plane pad for a blocked signal net (P3);
- an excepted pad joined only to another excepted pad counted as closed (P4);
- the N3 coverage of a kept net that stays in the job was lost;
- six Lows.

| # | Finding | Fix | Test (follows the advice) |
|---|---|---|---|
| P1 | `previous_state` was `{"type": "object"}` with no properties; `close_input_schema` adds `additionalProperties: false`, so only `{}` passed validation | The schema declares every `rip_up_state` field. Audit: no tool input is a closed object with no declared fields (`previous_state` was the only one) | `no_tool_input_is_a_closed_object_with_no_declared_fields`; dispatch test through `McpHandler` (schema validation included): the returned `rip_up_state` is accepted back and the round advances |
| P2 | Caller-echoed state; "stalled" by counts; two calls with nothing between could say stop | A route log `<board>.konnect-route-log.json` (last 50 events, atomic writes) records facts: `check_routability` its pre-checks (open and blocked nets, proposals, round, board SHA-256), `rip_up_nets` the nets it actually ripped, `apply_specctra_ses` the nets imported and still open. The pre-check reads it automatically; `previous_state` is an optional override. `rip_up_state.source` says `route_log`, `previous_state` or `none`; `ripped` is what was ripped, `proposed` what is proposed. Stalled means a real reroute (an import) happened, and the open set is not a strict subset of the last one | `rip_up_state_round_trips_through_the_schema_and_the_route_log_drives_the_next_round` (MCP handler: round 1, echo accepted, no stop without a reroute, then rip and import recorded as the tools record them: stop); `route_log` unit tests |
| P3 | A rip-up advised to free a plane pad could leave the ripped net blocked on every layer | Before `rip_up_one_net`, the ripped net's spanning-tree airwires are tested on the post-rip board with the plan's new stubs and vias, by the pre-check's blocked-on-every-layer test (`crossings::track_blocks`). Blocked nets are dropped from the advice (`reroute_blocked`). When all are blocked: `move_part` if a part body alone blocks a site (the rip-up as `alternative` with its `cost`), else the advice names the trade and both options (rip and `route_path`, or move the part) | `fanout_site_advice_followed_frees_the_pad` follows every rip-up advice: the pad is freed, and the advice carries a `cost` exactly when the pre-check then finds the ripped net blocked |
| P4 | C7.1 → U1.9 (both excepted) counted as closed with no way to the plane | An `excepted` pad is closed only when its copper (tracks, arcs, vias and the pads they touch, layer by layer: `plane_status::BoardCopper::islands`) reaches a fill of its net, a joined pad (`connected`, `fails_rule`), or every pad of the net. Otherwise `excepted_island`: open in the fan-out, the pre-check (`connect_excepted_pads`, `isolated: true`) and the export | `an_excepted_pad_stays_open_until_its_copper_reaches_the_plane`: C7.1 → U1.9 alone stays open with mst and KiCad airwires (the KiCad airwire is explained, not a plane open); C7.1 → U1.9 → plane closes |
| N3 cov. | No chained test kept a net in the job with its open pins removed | — | `a_kept_plane_net_with_a_pad_off_its_pour_stays_in_the_job_without_its_open_pins` (J3.3 on GND off the mixed pour: GND stays in the job, J3-3 is a DSN pin, the open SMD pads' pins are not) |
| Low | `kept_nets_already_joined` saw only judged SMD pads: a through-hole pad off the pour left the job while the pre-check counted it | A through-hole pad that the net's copper does not join to a fill keeps the net in the job (`through_hole_pads_off_fill`), so it is demand in both tools | the N3 coverage test |
| Low | The export's `next_step` said "route" with no demand | New `nets_to_route` (job nets whose pins the copper does not yet join). When it is empty, `next_step` leads with the actions | the first chained test: `nets_to_route` equals the pre-check's demand; kept-plane test: a group of joined nets has none |
| Low | "moving A alone" for two nets | "moving either A or B alone frees a site" | — |
| Low | `apply_specctra_ses` `next_step` at the tail | Right after `success`; `route_log_note` follows | — |
| Low | `server_stats.per_tool` from a `HashMap` (key order varies under `preserve_order`) | `BTreeMap`. Audit: no other `HashMap`/`HashSet` reaches a JSON response | `per_tool_stats_track_errors` asserts the order |

**Tests:** `konnect-core --lib` 2062 passed, 0 failed. Workspace (`--no-fail-fast`) 2774 passed, 1 failed: the environmental `conformance_test` pin-label test.

**Not done, or not verified:**
- No live IPC run of the review fixes. The route-log writes in `rip_up_nets` and `apply_specctra_ses` run only on their IPC paths. The dispatch test appends the same events those handlers append.
- The route log is keyed by the board's path, and each pre-check stores the board's SHA-256 (`board_unchanged_since_last_precheck`). An edit made outside the tools (e.g. by hand in KiCad) is not an event: only an import counts as a reroute.
- P3 tests straight airwires against tracks and vias, as the pre-check does. Pads and part bodies are not obstacles in that test.
- `nets_to_route` judges copper geometry: pads, tracks, arcs, vias and fills. A net that only KiCad's zone refill would join reads as demand.

### Pass 27 re-review fixes

**Problem (`reviews/pass27-opus-review.md`, "Re-review", go):**
- the route log lived beside the user's board, not git-ignored, while the tool description said "read-only" (R1);
- a stale or foreign log was never acted on, and appends were unlocked (R2);
- a round that made things worse ended in hand routing, not an undo (R3);
- four Lows.

| # | Finding | Fix | Test |
|---|---|---|---|
| R1 | `<board>.konnect-route-log.json` beside the board, untracked in the user's repo; "read-only" | `<board dir>/.konnect/route-log/<stem>.json`, beside `.konnect/checkpoints/`. Konnect wrote no `.gitignore` for `.konnect/` before. The tool now ensures `.konnect/route-log/.gitignore` (`*`, which ignores itself too), so nothing shows untracked. The user's `.gitignore`, and `.konnect/project.json`, checkpoints and baselines stay as they were. The description says the tool never changes the board and writes only this log | `the_log_lives_in_dot_konnect_ignored_and_keeps_the_last_events`; dispatch test: only `.konnect/` appears beside the board |
| R2 | Only pre-checks carried a hash, and a mismatch was not acted on. Read-modify-write had no lock | `rip_up_nets` and `apply_specctra_ses` log the board's hash after their commit (SHA-256 of the whitespace-normalised text, so KiCad's live text and the saved file of one state agree). The dispatcher logs a `tool` event for any other successful call that may change a board that already has a log (no dry run, no read-only name prefix), so Konnect's own edits are explained. When the board differs from the last logged hash and no call after it explains that, the pre-check starts fresh: `source: "route_log_stale"`, `stale_note`, round 1. Appends hold an advisory lock file (create-new, retried for 3 s, a lock older than 10 s is broken), then write atomically | `a_board_no_logged_call_explains_makes_the_log_stale`, `only_board_changing_calls_are_noted`, `concurrent_appends_lose_no_event`; dispatch test: board replaced behind the log, so stale with no stop; a logged `route_path` explains a change |
| R3 | 3 → 6 open nets, and the only advice was to hand-route 6 | When a reroute leaves more nets open than before, `undo_last_round` comes first. It names the KiCad undo entries the logged calls added (`calls_since_last_check`, `undo_entries`), or `restore_checkpoint` to a `checkpoint_board` taken before the round, plus `newly_open`. The recommendation leads with "Undo the last round first"; hand routing comes after the undo | `a_round_that_made_it_worse_is_undone_before_hand_routing` (MCP handler: 1 → 2 open nets, 3 undo entries named) |
| Low | `previous_state` advice in the fallback sentence and in `apply_specctra_ses`/`rip_up_nets` `next_step` | Removed: the texts say the route log remembers the round. `previous_state` remains in the log-write-failure note only | dispatch test |
| Low | `round` counted twice per reroute | The log gives the last pre-check's round; the pre-check adds one per reroute | dispatch test |
| Low | Group and whole-board pre-checks mixed | Pre-checks are logged with `scope` (`board`, or `group:nets=…;classes=…`) and compared only with the same scope. Staleness and rip/import events count across scopes | `group_and_board_prechecks_compare_like_with_like`; dispatch test |
| Low | An island's KiCad airwire reported twice (`connect_excepted_pads` and `check_plane_connectivity`) | An airwire end on an excepted island's copper (its pad centres, track ends, vias) is explained by that island | N2 chained test, with the airwire anchored at the island's track end and no pad named, as the live run had it |

**Tests:** `konnect-core --lib` 2067 passed, 0 failed. Workspace (`--no-fail-fast`) 2779 passed, 1 failed: the environmental `conformance_test` pin-label test.

**Not done, or not verified:**
- No live IPC run of the re-review fixes.
- The `tool` events depend on the tool's name and `dry_run`. A read-only tool whose name has none of the read-only prefixes still logs an event, and such an event explains any later hand edit up to the next pre-check. Errors go that way, never toward a false stale.
- Live and saved hashes of one state are assumed equal after whitespace normalisation (KiCad's one serialiser). If they ever differ, a pre-check that reads the saved file after an IPC event reads the log as stale, and the memory starts fresh.
- Logs at the old place (`<board>.konnect-route-log.json`) are not read or removed.

## Pass 28: Tier 2 undo-path fixes (Fable review of Pass 27)

**Problem (`reviews/tier2-fable-pass27-review.md`, merge with conditions):**
- following `undo_last_round` restarted the loop, because the undone board read as a stale log (F1, High);
- the undo it named was one Ctrl-Z short, and no AI-executable step existed (F2);
- the live board and the saved file of one state hashed differently (F3);
- "stop ripping up" fired when nothing had been ripped (F4);
- `site_advice` proposed ripping plane and supply nets (F5);
- nine Lows.

| # | Finding | Fix | Test (follows the advice) |
|---|---|---|---|
| F1 | After the undo, the board matched no "last" state, so the log went stale and round 1 repeated the 8-net fallback | When the board's hash matches an earlier logged state, the log **rewinds** there (`source: "route_log_rewound"`, `rewind_note`). It does so whether the undo went unlogged (Ctrl-Z) or through a logged call such as `restore_checkpoint`. Every net ripped or rerouted after that state is kept as `tried`. Pre-checks log `tried` with their state. While the board stays in that state, those nets are never proposed again, and with the airwires still blocked the advice is `stop_rip_up` (`route_by_hand`, `move_parts`), whose `why` says the round was tried and undone. A state goes stale only when no logged state matches | MCP handler chain: worse round → `restore_checkpoint` as named → pre-check twice: rewound, `tried: [X, Y]`, no rip-up or undo proposed, stop. Unit tests: an unlogged undo rewinds; a second round from the same state is remembered too |
| F2 | "Undo 2 entries" (3 were needed: `refill_zones` adds "Fill Zone(s)"); the action's tool `restore_checkpoint` was refused on a live board; no checkpoint existed | **Investigated:** KiCad 10.0.8's IPC API has `RevertDocument`, which reloads the board from disk (the handler releases the file and reopens it with `KICTL_REVERT`). It has no undo command; `RunAction` is documented as not an API. Sources are in the doc DB: `kicad-10-0-8-api-handler-pcb`, `-api-handler-editor`, `-actions`. **Restore without restart:** while KiCad holds the board, `restore_checkpoint` checkpoints the live board (`pre-restore`), writes the checkpoint to the board file, calls `RevertDocument` (new `konnect-ipc` `revert_document_in`) and verifies that the live board matches. (On a real KiCad that write was refused by KiCad's editor lock until the Pass 28 review fix, H1.) Project files that differ are listed in `not_restored`, with the step to restore them. **Checkpoints:** `rip_up_nets` and `apply_specctra_ses` checkpoint the board before they change it (`checkpoint_before`, logged with the event). **Action:** `undo_last_round` names `restore_checkpoint` with that checkpoint, and as `user_alternative` "ask the user to press Ctrl-Z N times", with N summed over the logged calls (refill included). When a call's count is unknown, it says "at least N" and names the call. Without a checkpoint it names only the user's step | Mock-IPC test: the live restore reloads the open board and checkpoints the replaced live state. Chained test: the count includes the refill (4), and the named checkpoint is restored through the MCP handler. `undo_entries_come_from_what_each_response_says` |
| F3 | Saved and live hashes differed (`0)` and `)` on two lines vs `0))`; per-footprint `version`/`generator` lists in the live text only) | The hash runs over the s-expression tokens, without the footprint-level `version`, `generator` and `generator_version`. On the full saved/live pair from the Fable run, the token streams are identical (121 001 tokens). No other live-only field was found | `the_saved_file_and_kicads_live_text_of_one_state_hash_the_same`: a real pair from the Fable run, cut to three footprints and two segments (`tests/fixtures/live_vs_saved_*.kicad_pcb`) |
| F4 | A grouped pass that routed nothing and ripped nothing produced "stop ripping up", withdrawing the fallback offered just before | A round counts as a rip-up round only if `rip_up_nets` ripped something since the last check (`ripped_since`). A failed grouped pass keeps the same fallback: "The grouped pass left … open (… nothing was ripped up), so the fallback the last check named applies now", with `fallback_for` saying so. Stop texts name what was ripped | `a_grouped_pass_that_ripped_nothing_keeps_the_fallback_it_was_offered` |
| F5 | `site_advice` on eth C2.1: rip `+5V` or `GND` | Plane nets (the pad's own and those the plan knows) and supply nets (the pre-check's rule, now `pcb_routing::supply_like`) are listed under `protected_blockers` and never offered. When only they block, the advice is `move_part` or `no_single_change` | Chained fan-out test: no advice names a supply or plane net, and J1.B12 lists VBUS as protected |
| L1 | `tool` events had no hash, so one of them explained every later edit; read-only tools were logged | The dispatcher logs a `tool` event only when the board's hash changed (live text, else the saved file). The event carries that hash and the undo entries the response states. Read-only tools are an explicit list, not name prefixes. A tool missing from the list costs one board read, never a wrong event | dispatch test; `read_only_tools_are_listed_by_name` |
| L2 | `rerouted: true` on a first call | Removed from `rip_up_state` | dispatch test |
| L3 | Dropped pad-snap wires were not reported | `summary.degenerate_wires_dropped` and a `next_step` note | — |
| L4 | 12.8 kB for "nothing imported" | Nets with no routes that were already connected collapse to `already_connected_without_routes {count, nets}` | — |
| L5 | "left out of this job" and "stay in the routing job" for the same net | The "stay" warning excludes `kept_nets_already_joined` | — |
| L6 | The `site_advice` sentence with no `site_advice` | Only when a listed pad has one | — |
| L7 | `needs_action: 2` for closed excepted pads | Excepted pads whose copper reaches the net are no action | N2 chained test |
| L8 | Net lists printed as a Rust set | JSON arrays (recommendation, export warnings) | — |
| L9 | Checkpoints untracked in git | `.konnect/checkpoints/` ignores itself, like `route-log/` | live-restore test |

**Tests:** `konnect-core --lib` 2072 passed, 0 failed. Workspace (`--no-fail-fast`) 2784 passed, 1 failed: the environmental `conformance_test` pin-label test.

**Not done, or not verified:**
- No live IPC run. The live restore was tested only against a mock KiCad whose `RevertDocument` reads the file and which held no lock file. **Correction (Pass 28 review, H1):** on a real KiCad the restore always failed, because KiCad's editor lock `~<board>.kicad_pcb.lck` refused the board write. Fixed in the Pass 28 review section below.
- The live restore writes the board file while KiCad holds the board, by design: the revert reloads it at once. Only the board is restored live. (A failed reload left the saved file replaced until the Pass 28 review, M1.)
- Undo counts come from each response (`undo_entries`, `drc_gate.undo_entries`, `undo.entries_added`, the `undo` text) or from the tool (`refill_zones`). Calls that state nothing are "unknown", and the Ctrl-Z alternative then says "at least".
- `tried` is kept per board state: a different state (any change) starts without it. (Superseded by the Pass 28 review, M3: it is kept across changes that cannot alter the tried round.)

## Pass 28 review fixes (Opus review of Pass 28)

**Problem (`reviews/pass28-opus-review.md`, no-go until H1 is fixed):**
- H1: on a real KiCad, the live `restore_checkpoint` named by `undo_last_round` always failed: KiCad's editor lock `~<board>.kicad_pcb.lck` refused the board write. The mock test had no lock file.
- M1: when the reload failed after the write (AS_BUSY while routing), the saved board stayed replaced by the checkpoint and nobody was told.
- M2: with KiCad running but no PCB editor (AS_UNHANDLED), `restore_checkpoint` errored instead of restoring the file (regression).
- M3: `tried` was forgotten after any board change, so moving a mounting hole by 0.1 mm brought back the undone round.
- M4: a repeated rip-up reproduced an old logged state and was read as an undo ("18 later event(s) undone", "0 open nets before").
- Lows: L1 (`restore_checkpoint` classed as a closed-board tool for the Claude Code hooks) and L8 (outdated texts).

| # | Fix | Test |
|---|---|---|
| H1 | **A user-approved safety exception, in one place.** `board_history::write_past_lock_for_reload` is the only code that writes a board past KiCad's editor lock. It runs only inside the IPC call where `with_bound_board_ipc_classified` has bound this board path in the connected KiCad (`GetOpenDocuments` named exactly one document with this path), and only right before `RevertDocument` (or, after a failed reload, to put the previous bytes back). It uses the new `konnect_sexp::writer::replace_board_held_by_connected_kicad`: `.kicad_pcb` only, under Konnect's advisory lock, revision-checked (`expected`), readback-checked. The lock file is never read, moved, deleted or rewritten. KiCad's revert re-locks the board itself (`handleRevertDocument`: `ReleaseFile()` and `OpenProjectFiles(…, KICTL_REVERT)`, doc DB `kicad-10-0-8-api-handler-pcb`, lines 275–293). In every other case the lock refuses as before: KiCad unreachable, no PCB editor, another board open | The mock KiCad now holds a lock file, as KiCad does: the restore succeeds, and the lock bytes are unchanged. `the_lock_still_refuses_when_no_kicad_proves_it_holds_the_board`. Writer: `a_board_the_connected_kicad_holds_is_written_past_its_lock_and_the_lock_is_left_alone` (conflict, non-board, no scratch file left) |
| M1 | Before the write, the saved file is checkpointed too (`pre-restore-saved`, `saved_file_checkpoint`) when it holds another state than KiCad's board. If `RevertDocument` fails, or the readback fails or does not match, the previous file bytes are written back the same way. The error says what was tried, what the board file holds, what KiCad's editor shows, both checkpoints and, for AS_BUSY, "finish or cancel that in KiCad, then call restore_checkpoint again". If writing the old bytes back also fails, the kind is `mutation_outcome_uncertain`. An IPC timeout on the reload is `ipc_outcome_unknown` | `a_reload_kicad_refuses_puts_the_previous_board_file_back` (AS_BUSY, and a reload that loads something else) |
| M2 | `restore_checkpoint` uses `with_bound_board_ipc_classified`. `Unserved` (AS_UNHANDLED or AS_UNIMPLEMENTED) falls through to the file restore, as `checkpoint_board` reads the saved file then. The file path's own guards (the board and project locks) still decide | `kicad_without_a_pcb_editor_falls_back_to_the_file_restore` (dispatch: `checkpoint_board` and `restore_checkpoint`) |
| M3 | `tried` is no longer tied to the whole board's hash. The pre-check logs a **basis** with it (`Event.tried_basis`; internal, never in a response): the open nets, the blocked nets, and, for each open, blocked or tried net, a digest of its copper (tracks, vias, rounded to 0.1 µm) and the place and layer of each of its pads. **Why that key:** the stop advice itself asks for edits ("route by hand, or move one of the parts named"). Parts and copper of other nets act on the round only as obstacles, and through the blocked set when they block on every layer. The route log carries `tried` with its basis across calls that are not a new round, and across a change no logged call explains (a hand edit in KiCad; the stale note says so). The pre-check keeps it while the basis holds, and says so in the new `rip_up_state.tried_note`. A change that can alter the round releases it, and the note names that change (e.g. "U1 moved, rotated, flipped, added or removed (pads on …)"). A rip-up or import since releases it with a note. When `tried` is kept across an edit, the `stop_rip_up` text no longer says "back in a state": it says the tried board differs only in what cannot change that round | `tried_is_carried_across_other_calls_with_its_basis_and_released_by_a_new_round`. Chained test: an unrelated part moved 0.1 mm keeps the memory (by a logged call, and stale by hand); a part with a pad on the blocked net releases it, with the note; `tried_note` echoes through the `previous_state` schema |
| M4 | **The call that left the board decides.** A `rip_up` or `import` after the last pre-check is a forward step, even when it reproduces a state logged earlier. A tool call (`restore_checkpoint`, a move back) that returned the board to a state logged before it, with other states in between, is an undo, also to the last pre-check's own state (found in the live re-run). A rewind takes its open and blocked nets only from a pre-check of that very state. When no pre-check saw that state (e.g. Ctrl-Z of a refill after a rip-up), it is the state forward from the pre-check before it. `rewind_note` counts only the calls it undid, up to the call that brought the board back, and names them | `a_repeated_rip_up_from_an_earlier_state_is_a_forward_step_not_an_undo`, `an_undo_counts_only_the_calls_it_undid`, `a_restore_back_to_the_last_prechecks_own_state_is_an_undo`. Chained test: re-ripping from the restored state reads `route_log`, not rewound |
| L1 | `restore_checkpoint` is `BoardAccess::LivePreferredWithFallback`. `konnect install` therefore puts it under `pre-pcb-fallback`, not `pre-pcb-closed` ("ask the user to close that board"). **Installed hooks change only after `konnect install` is re-run** | `restore_checkpoint_is_not_a_closed_board_tool`; the install test asserts the hook class |
| L8 | The `previous_state` description names `.konnect/route-log/<board stem>.json`. The Pass 28 claims about the live restore in FORK_CHANGES and API_MIGRATIONS are corrected | — |

**Chained test, through the MCP handler (dispatch and schema validation), with a mock KiCad that holds the board and its lock:** `the_undo_path_works_on_a_board_kicad_holds_and_its_memory_stays_true`. The sequence is `check_routability` → `rip_up_nets` (real handler: GetItems, a commit, DeleteItems) → import (logged as `apply_specctra_ses` logs it) → `check_routability` (`undo_last_round`) → `restore_checkpoint` → `check_routability` (rewound, stop) → the same rip-up (M4) → restore → M3 edits.

**Tests:** `konnect-core --lib` 2081 passed, 0 failed (2072 before; +9). Workspace (`--no-fail-fast`) 2794 passed, 1 failed: the environmental `conformance_test` pin-label test. Details are in `reviews/pass28-fix-report.md`.

**Live re-run (KiCad 10.0.8 pcbnew on Xvfb, Freerouting 2.3.0, debug build; `reviews/pass28-fix-artefacts/`):** a worse round (3 → 6 open nets), then `restore_checkpoint` as named, with pcbnew holding the board and its lock: restored in 0.7–0.8 s, then rewind and stop. A real write past the lock: the saved file (`f29bda3d…`, and `82924e11…` on the final binary) became the checkpoint `b08321c4…`. The lock's bytes and inode were unchanged; only its mtime moves, because KiCad re-locks the board in the revert. A busy KiCad (interactive router) gives AS_BUSY, and the file is put back (`8abe67bb…` before and after). With the project manager alone, the file restore works. A fake lock with no PCB editor is still refused. M3 and M4 were run as above.

**Deferred (Pass 28 review Lows, not fixed here):**
- L2: the fan-out ignores the route log (`fanout_to_plane` may re-propose a tried rip-up).
- L3: `back_at_tried_state` stops even when untried blockers remain.
- L4: the `previous_state` override never sees F4 (an echoed state counts as a rip-up round).
- L5: checkpoints accumulate, with no pruning. This pass adds one more (`pre-restore-saved`) when the saved file differs from KiCad's board.
- L6: the `site_advice` sentence when every pad is `no_single_change`.
- L7: the wording of the stop text (it lists rerouted nets, and the list is cut at 8).
- L9: `undo_last_round` names the first call that has a checkpoint.

**Known limits:**
- A forward step into a state logged earlier (the M4 case) does not inherit what was tried from that state then. It is read as the step just done, so the grouped pass may be proposed again from it.
- `tried_basis` leaves out zones, keep-outs, other nets' parts and copper, and the rules files (see M3; re-review R4). The `.kicad_dru` and `.kicad_pro` are not in the board hash either, which predates M3. An edit there can still change a round's outcome without releasing the memory. The advice then errs towards stop, with route-by-hand and move-part advice, never towards a destructive action. The reverse also happens: hand-routing one blocked airwire changes that net's copper and the open set, so the fallback may be proposed again; that costs at most one round.
- The live restore proves that the connected KiCad holds the board, not that only it does (re-review R5). If the user forced a second KiCad past KiCad's own "file is locked" prompt, that instance keeps its stale board and could save over a restore. That is KiCad's own two-instance hazard; documented in `tools/held_board.rs`, no code.
- In the first live run, `ripped` in later states still carried 8 nets from one pre-check that a binary without the e5 fix had logged. The clean re-run on the final binary shows `ripped: []` there.

## Pass 28 re-review fixes (Opus re-review of the Pass 28 review fixes)

**Problem (`reviews/pass28-opus-rereview.md`, go once R1 is fixed):**
- R1 (Medium): with a symlinked board path, the identity check compared resolved paths, but the write used the path as given. The rename replaced the link with a regular file, the real board stayed unwritten, and KiCad reloaded its old saved state. The message said the saved board was unchanged.
- R2: `replace_board_held_by_connected_kicad` is public, and its IPC proof was a parameter that was never checked.
- R3: a failed write-back claimed "the board file now holds the checkpoint" without checking.
- R4, R5: documentation only.

| # | Fix | Test |
|---|---|---|
| R1 | `restore_checkpoint` resolves the board path once (`canonicalize`). It reads, writes, writes back, guards and names that file, on both the live path and the file path. Project files are taken beside the resolved board. Checkpoints stay keyed by the path as given, as `checkpoint_board`, `rip_up_nets` and `apply_specctra_ses` store them. A path that cannot be resolved is `file_not_found` | `a_board_named_through_a_symlink_is_restored_into_the_real_file` (mock KiCad with its lock, then the file path): the link stays a link, the real board holds the checkpoint, KiCad reloaded it, the response names the real file. Live: restored through `link/ln.kicad_pcb`, see below |
| R2 | New `tools::held_board::HeldBoard`. Its fields are private, and it is built only inside `with_held_board_ipc_classified`, after `with_bound_board_ipc_classified` bound the board. It carries the resolved path and the document. `HeldBoard::replace_file_past_lock(expected, content)` is the one write past KiCad's lock, and it takes no path. The `konnect-sexp` function stays `pub` (crate boundary); a source test pins its call sites (only `held_board.rs`, plus the writer's own definition and tests) and the two `replace_file_past_lock` calls in `board_history.rs` | `the_write_past_kicads_lock_has_exactly_its_known_call_sites` |
| R3 | When the write-back fails, the board file is re-read and hashed. The message says whether it holds its previous bytes, the checkpoint (with its sha256), or neither (with its sha256, e.g. a save in KiCad in between: "read it before saving anything") | `a_failed_write_back_reports_what_the_file_really_holds` (a mock KiCad that saves over the file, then answers AS_BUSY) |
| R4, R5 | Known limits above | — |

**Tests:** `konnect-core --lib` 2084 passed, 0 failed. `schematic_placement_tests::native_placement_…` failed once (known flaky) and passed alone three times and in a full rerun. Workspace (`--no-fail-fast`) 2797 passed, 1 failed: the environmental `conformance_test` pin-label test.

**Live (KiCad 10.0.8 pcbnew on Xvfb, debug build at `9321a20`; `reviews/pass28-fix-artefacts/rereview/`):**
- **Through the symlink:** `checkpoint_board` via `link/ln.kicad_pcb`, then a rip-up and save, then `restore_checkpoint` via the link.
  - The real board went from `88b01f28…` to the checkpoint `b08321c4…` in 0.7 s, and the link stayed a symbolic link.
  - The lock kept its bytes, inode and size.
  - KiCad's board matched the checkpoint.
- **Through the real path:** the same restore works (0.7 s).

## Pass 29: pin-assignment optimiser (Tier 3, item 1)

**Problem:**
- Pin order decided whether the module board routed at all. WORKFLOW §3.2: "23 → 11, and later 23 → 5".
- No tool supported this. The only recipe (§4.6) relabelled stub ends by hand: fragile, schematic first, the board synced afterwards.
- `check_routability`'s `stop_rip_up` had nothing to offer: `"pin_swap": "not available yet (Tier 3)"`.

**Spec:** `reviews/tier2-fable-rereview.md`, "Recommendations for Tier 3" §1, and `tier2-fable-pass27-review.md` "## Tier 3". **Design note:** `reviews/pass29-design.md`.

**Research (doc DB):**
- `altium-pin-pair-part-swapping`:
  - swap groups on the part;
  - a fast single-pass optimiser, then an iterative one, minimising "cross overs and connection lengths";
  - schematic back-annotation by swapping net labels.
- `kicad-10-0-8-edit-tool-swap-pad-nets`: KiCad's Swap Pad Nets. Connected tracks and vias follow the net; zones do not.
- `huang-2026-crossing-aware-pin-assignment`:
  - wirelength-only assignment ignores crossings, so the fitness is normalised HPWL plus flight-line crossings (eq. 25);
  - its survey cites ILP and min-cost-flow assignment (IBM RC24663) and Seemuth's route-then-reassign loop.
- `wikipedia-hungarian-algorithm`.
- ST open pin data, the MCU and GPIO-IP XML: `st-open-pin-data-stm32f072c8tx`, `st-open-pin-data-gpio-stm32f052-v1-0`, `st-open-pin-data-stm32h563vgtx`, `st-open-pin-data-gpio-stm32h56x-v1-0`.
- `nordic-nrf52840-ops-v0-5` ("All pins can be individually mapped to interface blocks").
- `st-usblc6-2`: I/O1 on pins 1/6, I/O2 on 3/4.
- Siemens Xpedition I/O Optimizer and Cadence's FPGA System Planner pages were refused by the proxy, so they are not in the DB.

### What was added

| Part | What |
|---|---|
| Intent `swap_groups` | Each group has `id`, `kind`, `part` and a mandatory `source`. **`gpio` / `connector`:** `pads`; a listed pad with no net (no-connect, `unconnected-(…)`) is free, and listed pads with a net make that net movable. **`peripheral`:** `signals` (net → `USART1_TX`), `instances`, `pin_data` (ST MCU XML and optional GPIO IP XML, relative to the project). **`esd_channels`:** `channels`, `reversible`. `set_design_intent` validates the group and checks parts and pads on the saved board |
| Never moved | Plane nets (`plane_status`), intent roles `plane`, `power`, `diff_pair` and `clock`, supply-like nets, and nets named for USB, SWD/JTAG, BOOT, reset or crystal. Also MCU pins whose ST signals are SWD, oscillator, USB or boot. A whole ESD channel may carry USB and pair nets, never a supply. Refused pads are listed with the reason |
| `suggest_pin_swaps` (read-only) | **Candidates (proxy):** Huang's eq. 25 plus airwires blocked on every layer and nets reopened, recomputed per touched net. Per `gpio`/`connector` group: a Hungarian assignment on wirelength, then steepest-descent pairwise swaps from the current and the Hungarian start, and the best single moves. Per `peripheral`/`esd_channels` group: every allowed configuration, the signals moving jointly on one instance. The best of each group combined. **Ranking (re-check):** `routability::analyse` on the board model with the candidate applied (pad nets, attached copper ripped), spanning-tree airwires for baseline and candidate alike. The key is doomed reasons, then blocked + reopened nets, escape reasons, crossings, vias estimate, airwire length. Only strictly better candidates are listed. **Response:** `decision` first; `best.apply_args`; per candidate `metrics` (before, after, delta), `frees`, `rips_up`, and `firmware` (old pin → new pin, ST signal and AF number, instance change; connector and ESD moves are "no firmware change", one line per part); `tried_swaps`; "No swap improves …; move a part, or route the blocked airwires by hand" when nothing helps |
| `apply_pin_swaps` | **Order:** dry run by default; re-validated against the groups; attached copper refused unless `attached_copper: "rip_up"` (locked copper always refuses). **Schematic plan:** labels renamed, or moved to the free pin (no-connect removed, 2.54 mm stub plus a copy of the label; the vacated pin gets a no-connect). Only a label on the pin or at the end of an unbranched wire chain is handled; anything else is refused before any write. **Checkpoint** `before-pin-swap`, which now carries the schematic. **Writes:** schematic (revision-checked; KiCad's lock refuses it), then KiCad's netlist export of the edited schematic, whose names become the board nets. Board: one KiCad commit "Swap pins" (footprint pad nets via `UpdateItems`, rips via `DeleteItems`) when KiCad holds it, else a revision-checked file edit. **Read-back:** the schematic attachments, the netlist, and the board (KiCad's own text when live). **On failure:** the schematic gets its old bytes; a board that was changed goes back through `restore_checkpoint`. **Then:** the route-log `pin_swap` event (hashes before and after, swap key, checkpoint, undo entries), and `check_routability`'s head in the response. **The `HeldBoard` exception is not used** |
| Route log | `pin_swap` events change the board, so `calls_since` and the undo counts include them. A return to a swap's before-state (restore, Ctrl-Z) makes it `tried_swaps` for that state: the rewind lists it, and the optimiser never proposes it from there |
| `restore_checkpoint` | Restores the schematic sidecar of a pin-swap checkpoint: in the file transaction, or with the ordinary writer after a live reload (`not_restored` when KiCad's schematic lock refuses). Undoing a swap restores both sides |
| `check_routability` | Fills `pin_swap` on `stop_rip_up`, `route_by_hand` and `blocked_by_protected_or_recent_nets` (the missing alternative for N1). It carries the optimiser's best verified swap with `apply_args` (fast mode, 3 candidates), or why there is none ("declare swap_groups", "no swap improves"). The recommendation names it |

### Tests

`pin_swap/tests.rs`, `st_pin_data.rs`, `board.rs`: 19 tests.
- **Parts:** Hungarian; the protected nets; group resolution (free pads, refusals, ESD configurations); a peripheral group on synthetic ST files (joint move, AF numbers in the firmware note); validation (permutation, unknown group, pad not in play); the proxy and the re-check agree on a crossed header; the attached-copper walk (stops at other pads, locked); the schematic plan (swap, move to a free pin, out-of-sync refusal, branch refusal); the route log (tried swaps, rewind); the real ST files parse.
- **Through the MCP handler:**
  - the closed schemas take what the tools hand out (`swap_groups`, `previous_state.tried_swaps`);
  - **the chained test:** check → suggest → apply `best.apply_args` → the pre-check in the response agrees with the suggestion → suggest says "No swap improves" → `restore_checkpoint` (board and schematic back) → suggest lists the swap in `tried_swaps` and does not propose it → `check_routability` rewinds with `tried_swaps`;
  - attached copper is refused and nothing changes; with `rip_up` it goes; a stale plan revision is refused;
  - a board write refused by KiCad's lock restores the schematic; an unsynced pin writes nothing;
  - **stalled rip-up:** `stop_rip_up.pin_swap` is available, applying its `apply_args` frees the blocked airwires, and without swap groups it says how to declare them;
  - **mock KiCad holding the board:** one commit, the saved file untouched, pad nets read back from KiCad, the route-log event with one undo entry.

**Test counts:** `konnect-core --lib` 2103 passed, 0 failed, 26 ignored (2084 before; +19). Workspace (`--no-fail-fast`): 2816 passed, 1 failed (the environmental `conformance_test` pin-label test), 53 ignored.

### Live benchmark

**Setup:** KiCad 10.0.8 pcbnew on Xvfb, Freerouting 2.3.0, debug build; copies in `reviews/pass29-artefacts/`.

**Protocol, the same for control and treatment:** rip up every unlocked signal track and via, then checkpoint. Then `lock_routing`, a whole-board export, Freerouting at 40 passes, `apply_specctra_ses accept: per_net`, a refill and DRC. The treatment first applies `suggest_pin_swaps`' best swap with `apply_pin_swaps`.

**Freerouting is deterministic here:** a repeated control and a repeated treatment on the headers board gave identical results.

| Board (copy) | Swap groups | Before rip-up | Ripped: pre-check (blocked / crossings / vias est.) | Suggested swap, verified by the pre-check | Control: DRC unconnected / open nets | Treatment: DRC unconnected / open nets |
|---|---|---|---|---|---|---|
| `stm32_nrf_module` with the two GPIO headers (`archive/two_sided_smd_swd`; the history's "23" board, header order already the human's clockwise reorder) | J5 and J6 headers, nRF GPIO, USB ESD channels, USART remap (no free pin on this board) | 14 unconnected | 18 / 93 / 88 | 32 moves: J5 and J6 reordered, nRF RX, TX and IRQ moved. Blocked 18 → 6, crossings 93 → 86 (KiCad ratsnest after the apply: 6 and 86, as predicted) | **25 / 19** | **21 / 15** |
| `stm32_nrf_module`, current build (power-only header; the history's "5") | STM32 GPIO (ST pin data), nRF GPIO, ESD, USART1–4 remap | 5 unconnected | 7 / 29 / 38 | STATUS_LED PB2 → PA15; nRF RX, TX, IRQ moved. Blocked 7 → 5, crossings 29 → 22 | **11 / 5** | **9 / 5** (the rest are SWD, NRST and VBUS, which never move) |
| `stm32_demo` (two GPIO headers) | J5, J6 | 0 unconnected | 4 / 228 / 195 | 28 moves, J5 and J6 reordered. Crossings 228 → 104, vias estimate 195 → 52 | **6 / 2** (Freerouting 99.5 s) | **5 / 1** (Freerouting 42.3 s) |

**History:** the manual reorder took the earlier revision from 23 to 11 unconnected. "23 → 5" removed 28 header nets (the power-only header), a design change no swap makes.

**The tools' own advice, live:**
- On the ripped headers board, the pre-check's `blocked_by_protected_or_recent_nets`, and after a restore its `stop_rip_up`, carried the same verified swap as `suggest_pin_swaps`.
- After the treatment route, following the pre-check's next swap plus a 20-pass grouped pass routed nothing new. The pre-check then said "No swap improves the board … Move a part, or route the blocked airwires by hand".
- `restore_checkpoint` of the `before-pin-swap` checkpoint, live (`RevertDocument`, 0.9 s), put the board and the schematic back. The schematic's md5 equals the original's. The next pre-check rewound with `tried_swaps` and proposed a different swap.

**Timing:** `suggest_pin_swaps` takes 0.9–3.8 s (6 candidates re-checked) and `apply_pin_swaps` 3.0–4.7 s live.

**Response size:** about 2 kB for a small swap. A 28-move reassignment of two headers is 8 kB, mostly its `apply_args`.

**Offline (file mode, no KiCad):** `eth_board` (STM32H563, USART3, I2C and GPIO groups from ST's data: 28 and 11 configurations) is routed but for 2 airwires on protected nets, and gets "no swap improves". A routed `stm32_demo` gets "no swap needed".

**Board safety:** the original boards' md5 sums are unchanged (`md5-originals-before.txt` = `md5-originals-after.txt`). pcbnew and Xvfb were stopped afterwards.

### Known limits

- **Schematics:** root sheet only. Only the canonical attachment is handled: a label on the pin or at the end of an unbranched wire, local or global. Hierarchical labels, junctions, wired pins and power symbols are refused, naming the pin. A moved global label keeps its Intersheetrefs field's old position.
- **Search model:** spanning-tree airwires per net, the same for the baseline and every candidate. `apply_pin_swaps` then reports KiCad's ratsnest, which matched on all three boards.
- **Search scope:** local search runs per group; groups combine only as "best of each" when their pads are disjoint. A peripheral group cannot free its pin by moving another group's net (e.g. a header net off PA9 to free USART1).
- **Gains are modest on boards a human already ordered:** −4 nets on the headers board (which carries the human's clockwise order), −2 unconnected items on the module, −1 on the demo. The pre-check metrics are proxies for a router's success (Pass 23).
- **Copper:** no "copper follows the net" mode (KiCad's Swap Pad Nets); attached copper is refused or ripped.
- **`tried_swaps`** is keyed by the exact board hash (any change releases it), unlike the rip-up memory's basis (Pass 28 M3).
- **ST pin data:** read from the files the intent names; nothing is bundled. AF numbers need the GPIO IP file.
- **Ranking:** the key counts reopened nets like blocked airwires. That is a judgement, documented in `optimise::Metrics::key`.

## Pass 29 review fixes (Opus review of Pass 29)

**Problem (`reviews/pass29-opus-review.md`, no-go until H1 and M1 are fixed):**
- **H1:** every way back except the `before-pin-swap` checkpoint (an older checkpoint, KiCad's Ctrl-Z, the `pre-restore` "redo") returned the board and left the schematic swapped, and no tool noticed. The next apply then advised `update_pcb_from_schematic`, which re-applies the undone swap.
- **M1:** the schematic check covered only the changed pins, and a failing `kicad-cli` counted as "not available". A stray label on a new stub merged `/VBUS_F` into `/STATUS_LED` and was reported as verified.
- **M2:** halves of an undone swap came back.
- **M3:** "Apply best" was given for a length-only or mixed gain.
- **M4:** 5 V tolerance, low-frequency pins and inferred peripheral pins were not modelled or stated.
- Ten Lows, D2's bused-net caveat, D3's half-pair flip.

**User decisions (binding):**
- H1: every checkpoint carries the schematic; restore and the rewind compare it with the board.
- M3: recommend only a swap that frees a blocked airwire or cuts crossings without adding vias.
- D3: differential pairs move through ESD channels only whole.

| # | Fix | Test |
|---|---|---|
| H1 | **Checkpoints and restore.** Every checkpoint (all tools, `pre-restore` included) carries `<stem>.kicad_sch`, and `restore_checkpoint` puts it back. File restore: in the journaled transaction. Live restore: with the ordinary writer after KiCad's reload; the schematic's own lock refuses it, and it is then listed in `not_restored`. **The sync check:** new `tools/schematic_sync.rs` compares KiCad's netlist export of the schematic with the board's pad nets, pin by pin. It runs after every restore, in every pre-check once the route log holds a `pin_swap` (which catches a Ctrl-Z), in suggest, and before any apply. **The resync step:** a mismatch leads `needs_action` as `resync_schematic` and opens the recommendation with "FIRST RESYNC THE SCHEMATIC". It names the pads and the step: `restore_checkpoint` with `only: "schematic"` of the newest checkpoint whose schematic's netlist matches the board, verified by `kicad-cli`. It says "Do not use update_pcb_from_schematic" when the schematic holds an undone swap. **Refusals:** suggest and apply refuse until the two are in sync. **Older checkpoints:** a checkpoint holding only the board stays restorable, with a warning and the sync report. **Ctrl-Z text:** `undo_last_round`'s Ctrl-Z text warns that "Swap pins" is undone on the board only. The `HeldBoard` exception is untouched; its call-site test passes | `h1_a_board_only_undo_is_reported_with_the_step_that_resyncs_and_following_it_brings_both_back`, `h1_restoring_an_older_checkpoint_after_a_swap_puts_both_back_in_sync` (board-only checkpoint included), the mock-KiCad live undo, `schematic_sync::tests` |
| M1 | **Whole-netlist check.** KiCad's netlist before and after the edit: every changed pin has its planned net, and every other pin keeps its net (`unplanned_netlist_changes`: no merge, no split). **`kicad-cli`:** one that exists but fails refuses, and the schematic is restored. Only a missing binary falls back, and then `verified.schematic` starts "NOT CHECKED BY KICAD". **Stub path:** a label, junction or flag anchored anywhere on a new stub is refused before writing | `m1_a_label_on_the_new_stub_that_merges_a_net_is_refused_and_nothing_changes` (stray label, `/bin/false`, missing binary), `m1_every_pin_of_the_netlist_is_held_to_the_plan` (the review's VBUS_F merge) |
| M2 | **Rule:** a candidate is dropped when half or more of its moves (`pad = net`) were in one swap undone from this state. Proposing them repeats the undone experiment; a swap sharing less is a different one. `search.dropped_as_repeats_of_tried` counts them. The rewind note says "nor any swap that repeats half or more of their moves", which is now true | `m2_…` unit test; the chained test asserts no proposal repeats ≥ half of the undone swap |
| M3 | **Recommended** only when it frees a blocked airwire (fewer blocked + reopened, or `frees` non-empty), or cuts crossings without more vias (or the reverse). Anything else goes to `marginal`, with `not_recommended` and no `apply_args`. `stop_rip_up`, `route_by_hand` and `blocked_by_protected_or_recent_nets` name only recommended swaps | `m3_…` |
| M4 | **5 V tolerance:** `pin_data.datasheet` reads the I/O structure from the ST datasheet's pin table (DS9826, DS14258 in the doc DB). A net on an FT pin moves only to FT pins unless `signal_level_v` ≤ 3.6. **nRF52840:** `device: "nRF52840"` keeps every net not in `slow_nets` off the 21 low-frequency-only pins (`nordic-nrf52840-ops-v0-5` §4.1 Table 2). **D1:** `peripheral` groups require `pads`. **Stated limits:** each group reports `limits` (checked or "NOT checked"), and firmware notes add the NOT-checked lines | `m4_…`, `io_structure_comes_from_the_datasheet_pin_table` (the real DS9826 and DS14258 texts) |
| D3 | Channels carrying the two halves of a pair (the intent's `pair`, else `_P`/`_N` names) flip and move together. Half-pair configurations are refused ("D3") | `d3_…` |
| D2 | `rips_up.also_disconnects` names the other pads whose copper goes with the rip-up | live |
| Low 1 | Pads with no number, or with no schematic pin, are never targets | `review_lows_…` |
| Low 2 | `set_design_intent` resolves every group on the saved board and refuses those that do not resolve | schema test |
| Low 3 | A peripheral net's current pin must carry its declared signal | `m4_…` |
| Low 4 | Unknown `groups` ids are refused | `review_lows_…` |
| Low 5 | ST protection by role, the same in every family: SWD (`SYS_SWDIO/SWCLK`, `SYS_JTMS-SWDIO`, `DEBUG_JTMS-SWDIO`…), oscillator, USB data. JTAG-only and trace pins are GPIO when listed. `allow_pads` waives a pad with a source. `port_pin` splits on `(` | `st_pin_data` tests |
| Low 6 | Reset nets include the `RST` token (`/NRF_RST`) | protected-net test |
| Low 7 | = D3 | |
| Low 8 | The pre-check's `pin_swap` carries `deltas` only (one vias estimate per response) | live |
| Low 9 | A checkpoint that cannot be written stops the apply. A board that cannot be read after the commit is "unknown" and is restored through the checkpoint | `review_lows_…` |
| Low 10 | A refused apply discards its checkpoint. The apply response's post-check shortens `pin_swap` to `{available, recommended, decision}`. API_MIGRATIONS no longer lists `moves` | M1 test |

**Tests:**
- `konnect-core --lib`: 2114 passed, 0 failed, 26 ignored (+11). One run showed the unrelated `sch_hierarchy::tests::import_sheet_pins_refuses_a_top_edge_import_that_runs_past_the_corner` failing once on a missing temp file; it passed alone three times and in a full rerun.
- Workspace: see `reviews/pass29-report.md`.

**Live re-run** (KiCad 10.0.8 pcbnew on Xvfb, debug build; `reviews/pass29-fix-artefacts/`):

| Finding | Run | Result |
|---|---|---|
| M3 | `stm32_demo` copy, ripped: suggest → apply the 28-move best (crossings 228 → 104) → next proposal | The review's crossings −3 / vias +3 swap is now `marginal` ("trades crossings against vias"). The pre-check names only a 2-move swap: crossings −2, vias ±0 |
| H1, older checkpoint | `restore_checkpoint` of the `ripped` checkpoint taken before the swap | files are the board and the schematic; `schematic_sync.in_sync: true`; schematic md5 = the original `4c78df48…`; DRC has no `net_conflict` and parity 42 |
| M2 | suggest from the restored state | `tried_swaps` 1; `dropped_as_repeats_of_tried` 6; the new best (a J6 reorder) shares 5 of its 12 moves with the undone swap, under half |
| H1, Ctrl-Z | apply that swap, then Ctrl-Z in pcbnew (xdotool), then the pre-check | DRC shows 12 `net_conflict`. The pre-check leads with `resync_schematic`: 12 pads, `restore_checkpoint '…-before-pin-swap'` with `only: "schematic"`, the "do not use update_pcb_from_schematic" warning; no swap named. After following the step: in sync, schematic md5 = the original, no `net_conflict` |
| M1 | module copy (file mode) with the review's stray `VBUS_F` label on the STATUS_LED stub | refused ("the path or end of its 2.54 mm label stub … is taken"); board and schematic md5 unchanged; no checkpoint left |
| M1 | `kicad_cli = "/bin/false"` | refused: "KiCad's netlist export failed …; nothing changed"; md5 unchanged |
| M4 | module copy: `stm_uart` with the DS9826 datasheet; `nrf_gpio` with `device: nRF52840`, `slow_nets: [/NRF_IRQ]` | PA0–PA3 (TTa) refused for the UART nets on PB6/PB7 (FTf), 2 configurations dropped. 19 low-frequency pads refused for `/NRF_RX` and `/NRF_TX`. `limits` say what was and was not checked. The module's length-only gains are now "No swap is worth applying" (marginal) |

**Board safety:** the original boards' md5 sums are unchanged. pcbnew and Xvfb were stopped afterwards.

**Left open:**
- The pair's length and skew limits after an ESD channel swap are not re-checked; `limits.pairs` says so.
- Drive strength and speed classes other than the nRF52840 rule are only stated, not modelled.
- Root-sheet schematics only.

## Pass 29 re-review fixes (Opus re-review of the review fixes)

**Problem (`reviews/pass29-opus-rereview.md`, no-go on one new High):**
- **R-H1:** the H1 resync step treated every mismatch as "the board is right". It reverted the schematic with no safety copy, so a user's schematic edit made after a swap was lost for good (the reviewer's `ue/` run).
- **R-M1:** `set_design_intent` refused unrelated edits once a group went stale, and an intent written before `pads` was required could not be loaded or rewritten. `check_routability` then ran silently without the intent.
- **R-M2:** ST's own JTAG and trace names were not protected.
- Six Lows.

**User decisions (binding):** R-H1: report and ask, with a restore only for what an undone swap explains, a safety copy on every schematic-only restore, and the sync check on every pre-check. R-M1: stale and older groups load disabled with a warning.

| # | Fix | Test |
|---|---|---|
| R-H1 | **Split.** `schematic_sync::plan_resync` splits a mismatch. **Explained pads:** pads that a pin swap logged from this exact board state (and so undone on the board) explains get `resync_schematic`. It restores only those pads' labels from the swap's own checkpoint (`restore_checkpoint` with `only: "schematic"` and `pads`), with "do not use update_pcb_from_schematic". **Every other pad** gets `ask_user_schematic_or_board`: both nets per pad, and "ask the user which side is right" (schematic right: `update_pcb_from_schematic`; board right: change the labels). There is no tool and nothing is restored. **Mixed cases** give both. **Safety copy:** every schematic-only restore first writes a `pre-restore-schematic` checkpoint of the current schematic and names it. **Pad restore:** it reuses the pin-swap schematic plan and is checked by KiCad's netlist (exactly the named pins change). **Every pre-check** runs the sync check, for information (it says when `kicad-cli` is missing, and never blocks the analysis). Suggest and apply refuse with the same split | `r_h1_a_users_schematic_edit_after_a_swap_is_reported_and_asked_about_never_restored`, `r_h1_an_undone_swap_plus_a_user_edit_splits_into_a_pad_restore_and_a_question`, `r_h1_the_precheck_checks_sync_on_every_call_and_says_when_it_was_skipped`; the Ctrl-Z chain now asserts the safety copy |
| R-M1 | `DesignIntent::validate` no longer checks swap groups, so an older or stale group never blocks loading or an unrelated edit. `set_design_intent` refuses only groups the call adds or changes. A rewrite, including to `[]`, works. Disabled groups (schema-invalid, stale on the board, repeated id) are ignored by the swap tools and named in `swap_group_warnings` (set, suggest, the pre-check's `pin_swap`) | `r_m1_an_older_intent_loads_with_its_stale_group_disabled_and_every_edit_works`, `r_m1_a_group_a_swap_made_stale_does_not_block_unrelated_edits` |
| R-M2 | Net names with JTDI, JTDO, JTMS, JTCK, NJTRST, JTRST or a TRACE* token are protected (`st-open-pin-data-stm32h563vgtx` pin names). A net on a pin whose ST debug function (`SYS_*`/`DEBUG_*` JTAG, SWD, trace) its name echoes stays put unless `allow_pads` waives the pad | `r_m2_st_debug_names_and_pin_functions_are_protected` |
| Low 1 | The M2 rule counts against the undone swap's moves: dropped when the candidate carries half or more of them. A whole small undone swap inside a large candidate is a repeat; one move of a 28-move swap is a new experiment | `m2_…` updated |
| Low 2 | On 4 or more channels, a pair's two channels stay adjacent (in the listed order) | `r_low_a_pair_keeps_adjacent_channels_on_a_four_channel_part` |
| Low 3 | A current pin whose I/O structure the datasheet text did not give counts as 5 V tolerant (never skipped). The DS14258 two-line rows now parse: 140 pins, including PA13 and PB3 | `r_low_an_unparsed_current_pin_counts_as_five_volt_tolerant`, the datasheet test |
| Low 4 | The schematic lock refusal asks the user to save and close Eeschema | — |
| Low 6 | BOOT1 on PB2 (F1/F2/F4): ST's open pin data lists PB2 as plain GPIO (`st-open-pin-data-stm32f401cbu`), and st.com answered 502 for the datasheet. So `limits.boot_strap` says it is not checked; only BOOT* net names protect it | — |
| Low 5 | `/NRF_RST`: kept as a reset net (spec); `refused` says why | — |

**Tests:** `konnect-core --lib` 2123 passed, 0 failed, 26 ignored (+9). Workspace: see `reviews/pass29-report.md`.

**Re-run (file mode, `reviews/pass29-fix-artefacts/rereview/`):**
- **`ue/`, the reviewer's scenario.** J5 swap, then a checkpoint, then the user renames PB13 to PB13_USER.
  - The pre-check leads with `ask_user_schematic_or_board`: 2 pads (J6.15 and U1.26: schematic `/PB13_USER`, board `/PB13`). There is no restore and no tool.
  - Suggest says the same, and the edit survives.
  - The reviewer's own hand restore (U2) now writes `pre-restore-schematic` and names it. Restoring that copy brings `PB13_USER` back: md5 equals the user's edit.
- **`ue_mixed/`.** A J5.5/J5.6 swap, then a board-only revert, then the user's edit.
  - The pre-check gives `resync_schematic` for J5.5 and J5.6 only, plus `ask_user_schematic_or_board` for J6.15 and U1.26.
  - Following the resync leaves only the question, and the user's edit is kept.
- **`old_intent/`** (the reviewer's b5c30ce intent).
  - `check_routability` loads the intent (no `intent_note`).
  - Suggest names `stm_uart` as disabled ("add pads"), and the other groups still work.
  - `set_design_intent {notes}` works, with the warning; `{swap_groups: []}` works.
- **`mstate/`.** After the swap that leaves `stm_uart` with no other pad, an unrelated `set_design_intent` works and names it as disabled.
- **Originals:** the md5 sums are unchanged. No pcbnew or Xvfb was started.

## Pass 29 final check (Opus final check of the re-review fixes: go)

- **F1, fixed:** the sync check and the apply's netlist verify run `kicad-cli` with a 30 s timeout (`schematic_sync::NETLIST_TIMEOUT`, through the new `cli::export_netlist_within`) instead of the 600 s export timeout, so a hung `kicad-cli` cannot stall every pre-check. Every `kicad-cli` child is now spawned with `kill_on_drop(true)`, so a timed-out process is killed rather than left running.
- **Deferred (Lows):**
  - **F2:** any board change after a Ctrl-Z (a zone refill, say) turns the undone swap's pads into a question to the user instead of a resync. It is safe, but costs one question.
  - **F3:** `suggest_pin_swaps` asked only for a disabled group answers "No swap improves the board". The reason is only in `swap_group_warnings`.
  - **F4:** duplicate group ids in a hand-edited intent file are no longer caught on load.

## Pass 30: sync fixes (Tier 3, item 2)

**Problem (WORKFLOW §3.3, §5 item 7):** `update_pcb_from_schematic` forced three board-script work-arounds.
- **Pad-net changes were refused while any zone existed.** The snapshot counted every net as routed because "KiCad 10's zone protobuf hides the net". Board scripts therefore deleted the pours, synced, and poured again.
- **Footprint keep-outs and zones were dropped**, for example the MDBT50Q antenna and the TC2030 pad field. Board scripts re-created them with `add_keepout_area` in `extras`.
- **Custom symbol fields (LCSC, MPN, Datasheet, Description) were not copied.** This caused 37 `footprint_symbol_field_mismatch` parity warnings on the module board.
- **Fable's Tier 3 input:** the sync should return a verified diff.

**Design note:** `reviews/pass30-design.md`. **Report:** `reviews/pass30-report.md`.

**Research (doc DB):**
- `kicad-10-0-8-board-netlist-updater`: the behaviour Konnect now follows.
  - `updateFootprintParameters` copies fields: hidden, on F.Fab or B.Fab, at the footprint position and angle. It leaves out Reference, Value, Footprint and Component Class, and keeps fields that are not in the symbol.
  - `updateCopperZoneNets` re-nets a zone whose net is dead to the new net of a pad it was connected to, or through the old→new net map. With neither, it only warns.
- `kicad-10-doc-schematic-to-pcb`: the dialog options "Update footprint fields from symbols" and "Remove footprint fields not found in symbols".
- `kicad-10-0-8-zone`, `kicad-10-0-8-board-connected-item`, `kicad-9-0-0-zone`: `ZONE::Serialize` packs the zone net name (`PackNet`); KiCad 9.0.0 packed the code and the name. `ZONE::Deserialize` and `ZONE::Flip` are in the same file.
  - The real KiCad 10 capture `issue_474_copper_zone_0.ipc.bin` carries `GND`, so the "hides the net" claim was wrong.
- `kicad-10-0-8-footprint`: `FOOTPRINT::Serialize` and `FOOTPRINT::Deserialize` carry user fields and zones as `definition.items`. `FOOTPRINT::Flip` mirrors the footprint in Y about its anchor and negates the orientation.
- `kicad-10-0-8-api-pcb-utils`, `kicad-10-0-8-pcb-field`, `kicad-10-0-8-template-fieldnames`: a footprint's `Field` children become `FIELD_T::USER`.
- `kicad-10-0-8-board-types-proto`, `kicad-10-0-8-pad`: KiCad 10.0.7 and later add `Pad` fields 14–16 and `FootprintInstance` fields 18, 20 and 21. `PAD::Deserialize` sets `fab_property` unconditionally.
- `protobuf-encoding-guide`: "Last One Wins". Concatenated messages merge.

### What changed

| Part | What |
|---|---|
| Zone nets (item 1) | The snapshot reads each board zone from KiCad's zone list (`copper_settings.net.name`) and again from the board text KiCad serialises (`SaveDocumentToString`, `pcb_routing::zone_records`, as `delete_zones` reads it). A copper zone is *certain* when both reads agree. Zones are no longer routed copper, but tracks, arcs and vias still refuse a pad-net change (`routed_pad_net_change`). When the plan changes pad nets:<ul><li>an uncertain copper zone refuses the plan (`zone_net_unverified`);</li><li>a zone whose net no pad carries after the plan follows the one net its pads moved to (`zones.renetted`; the update merges the new net into KiCad's own zone bytes);</li><li>several successor nets refuse the plan (`zone_net_ambiguous`);</li><li>no successor while pads carried the net refuses it (`zone_net_removed`; KiCad would only warn);</li><li>a zone already on a net no pad carried is reported (`on_dead_net`), not refused.</li></ul>Filled zones whose net is touched, that are re-netted, or that a restored keep-out overlaps are listed in `stale_fills`, and `refill_zones` follows in `needs_action`. The sync does not refill, as KiCad's does not |
| Embedded zones (item 2) | **Cause:** the add path built footprints from pads, drawings and Reference/Value only. It was not a protobuf gap. **Fix:** new `library_footprint::zones` reads a library's `(zone …)` blocks: rule areas with their five keep-out flags, net-less copper zones, and `*.Cu` expanded. `LibraryZone::to_zone` places each zone at the footprint's pose: rotated, and mirrored in Y on the bottom side as `FOOTPRINT::Flip` does. Inner layers pass through on the bottom side only when the zone covers every board inner layer.<ul><li>**Additions** carry their library zones.</li><li>**Updates** keep the live zones untouched.</li><li>**A matched footprint with no zone** gets its library's zones back (`embedded_zones.restored`).</li><li>**A zone that cannot be placed exactly** (arc outline, placement rule area) refuses the addition (`unsupported_library_footprint`). A restore that cannot be done is listed in `not_restored`</li></ul> |
| Fields (item 3) | `parse_exported_netlist` reads `(fields …)`. Datasheet and Description go into their own footprint fields; every other field becomes a user `Field` child of the footprint. An existing field gets new text and keeps its position, layer and visibility. A missing field is created hidden on F.Fab or B.Fab, at the anchor and angle, in 1 mm text with a 0.15 mm stroke. Footprint-only fields are kept, and Reference and Value are never touched. A footprint is updated when a field differs, even if nothing else changed |
| Verified diff | Every response now starts with `status`, `needs_action` (`apply` with its args, `refill_zones`, `resolve_refusals`, `inspect_readback`, `review_dead_net_zones`) and `diff`: footprints added, updated and removed (always empty), pad nets changed, zones (re-netted, left alone, on a dead net, stale fills, `refill_needed`), embedded zones (added, restored, kept, not restored), fields copied, refused, and the read-back mismatches. After an apply the board is read back over IPC: each sent footprint's pad nets, fields and zone count, and each re-netted zone's net. `verified` is true only when nothing differs. A dry run gives the same diff with `basis: "plan"`. The plan revision also hashes zones, footprint fields and zone counts |
| `verbosity` | New argument, `summary` (default) or `full`. In summary mode, lists are capped at 20 and `changes[]` rows are compact (`pads_changed`, `fields_changed`, `restore_zones`, with no `pad_nets` map) |
| Unknown protobuf fields | New `konnect_ipc::wire`. `carry_unknown_fields` copies back, byte for byte, the fields above the vendored maximum of a re-encoded `FootprintInstance` (18, 20, 21) or `Pad` (14–16); this applies to the sync and to `apply_pin_swaps`. `merge_patch` sets a value by protobuf merge. Before this, every pad the sync re-sent lost its fab property, teardrop settings and zone-layer overrides, and the footprint lost its variants, embedded files and unit info |

### Tests

**konnect-ipc `wire`:** 4 tests.
- prost drops pad field 16 and the carry keeps it;
- the max-field constants match the vendored proto;
- a merge patch sets the zone net and keeps unknown nested field 11;
- malformed bytes are an error.

**`library_footprint`:** 3 tests.
- the Raytac and TC2030 zones are read with their layers and rules;
- placement at 0°, at 90° and on the bottom; an inner-only zone is refused on the bottom;
- an arc outline and a placement area are refused.

**`pcb_sync`:** 16 tests.
- **Planner:**
  - a pad joining a pour's net (still refused with tracks);
  - a renamed pour net;
  - ambiguous and removed nets;
  - an orphan pour;
  - an uncertain zone blocks only pad-net changes;
  - zone certainty, from the real KiCad 10 capture against the text;
  - field export and field diff;
  - field placement;
  - restore at 90°, kept, and not restorable on the bottom;
  - diff verification;
  - the update keeps unknown fields.
- **Through `tools/call` (`ServedSync` mock, now with zones, the live text and stored updates):**
  - a pad moves onto a pour's net with the pour in place: the dry run is ready, stale fill, apply, verified read-back;
  - a pour re-netted and read back, then a second sync is `noop`;
  - an added Tag-Connect carries its library keep-out, placed and with its rules;
  - `verbosity` is refused by the served schema, and `full` keeps `pad_nets`.
- **Chained test** (`sync_with_pours_in_place_agrees_with_the_sync_check_and_the_precheck`), on `stm32_demo_ripped` with both pours in place. The schematic moves a free header pin onto GND and renames +3V3.
  1. Pass 29's `schematic_sync::compare` names exactly the pads the sync changes.
  2. The sync is ready, re-nets the +3V3 pour and names both fills stale; `needs_action` is `[apply, refill_zones]`.
  3. After the apply the sync check is empty.
  4. The pre-check (`PlaneStatus`, `routability::analyse`) sees `+3V3_MCU` as a plane net, `+3V3` gone, and the pin on GND.
  5. A second sync is `noop`.

**Counts:** `konnect-core --lib` 2143 passed, 0 failed, 26 ignored (baseline 2123); `konnect-ipc --lib` 84 passed, 1 ignored.

### Live (KiCad 10.0.8 pcbnew on Xvfb, debug build, copies in `reviews/pass30-artefacts/`)

| Copy | Before the sync | Sync | DRC before → after (zones refilled, with parity) |
|---|---|---|---|
| `routed` (the module as built, the route-phase sync) | `extras` keep-outs deleted first | Ready, 0 pad changes, 37 footprints with fields copied, keep-outs restored on U4 (2), J2 and J7. Apply `verified: true`; a second sync is `noop`; the pre-check's sync check `in_sync: true` | 106 violations, 7 errors, 5 unconnected → **the same, per type**. Parity 39 → 2: field mismatches 37 → 0; the two left are J2/J7 "exclude from BOM", an attribute this pass does not sync |
| `setup` (tracks and vias stripped, **GND and +3V3 pours kept**, `NRF_IRQ` renamed `NRF_INT` in the schematic, a test pour on `/NRF_IRQ`, U4 flipped to the bottom) | No `delete_zones` of the planes | Ready: 2 pads re-netted with the pours in place, the test pour re-netted `/NRF_IRQ` → `/NRF_INT`, 3 stale fills, 37 fields, U4's keep-outs restored **on the bottom**. Apply `verified: true`. U4's saved zones match the bottom transform. After KiCad's own flip back to the top, they match the library's top placement exactly. A second sync is `noop` | 106 / 7 / 101 → **the same, per type**. Parity 41 → 2: `net_conflict` 2 → 0, field mismatches 37 → 0 |

The originals in `boards/` are untouched (md5 before and after).

### Known limits

- **Exclude from BOM, exclude from position files, jumpers:** these attributes are not synced. The two J2/J7 parity warnings remain.
- **`lib_footprint_mismatch` warnings:** U4, J2, J7 and J1 keep them; they predate this pass (pads rebuilt by the add path). A restored rule area gets KiCad's default minimum thickness and border style, because the Zone proto has no thickness for rule areas.
- **Vias on a dead net:** KiCad re-nets these; Konnect still refuses (tracks and vias are routed copper).
- **Other placement tools:** `place_component` and `update_footprints_from_library` still place footprints without their zones.
- **Proto:** the vendored proto stays at the pre-10.0.7 schema. Only the fields re-sent by the sync and the pin swap are carried.

### Pass 30 review fixes (Opus review `reviews/pass30-opus-review.md`, conditional GO)

**User decisions (2026-11-25):**
- **D1** (refill is reported, not done) stays.
- **D2** (a pour left on a removed net is refused) stays.
- **D4** (Datasheet and Description are overwritten, as KiCad does) stays.
- **D3** changes: library zones are added automatically only to added footprints.

| # | Fix | Test |
|---|---|---|
| H1 | **Existing footprints:** a matched footprint lacking its library zones is reported (`diff.embedded_zones.missing`, `needs_action[restore_footprint_zones]` with ready-made args) and is no longer changed, so the plan stays `noop`. **Opt-in:** the new argument `restore_footprint_zones` (`"all"` or references) puts the zones back. It is in the served schema and, through the planned changes, in the plan revision. A reference that is not in the schematic, already has zones, or has an unreadable library or none is listed in `not_restored` with the reason | `library_zones_go_back_on_an_existing_footprint_only_when_asked`; dispatch: `served_sync_leaves_deleted_footprint_zones_alone_unless_asked` (noop twice, nothing put back, schema refuses `5`, opt-in restores and reads back) |
| M1 | **Missing or duplicate footprints:** a footprint the apply sent that the board no longer holds, or holds twice, is a mismatch naming the reference. **Zones:** compared by kind, sorted layers and keep-out rules (or net), not by count. **Plan checks:** the plan's pad nets, copied fields and zone nets are also held to the board, so an encoding that drops a planned change cannot read back as verified. **Diff lists:** after an apply, every list (added, updated, pad nets, fields, embedded zones, re-nets) is what the read-back confirms. **Message:** `inspect_readback` quotes the first mismatches | `the_diff_is_verified_only_by_a_clean_readback`; dispatch: `served_sync_readback_fails_when_the_board_differs` (footprint dropped, keep-out loosened with the count unchanged, fields dropped) |
| M2 | **Arcs:** zone outlines with arcs are carried as arc nodes (start, mid, end), which KiCad's `UnpackPolyLine` turns into `SHAPE_ARC` (docdb `kicad-10-0-8-api-utils`). No approximation, so no tolerance. **Unplaceable zones** (a placement rule area, or no layer on this board) no longer refuse the addition: the footprint is added and the zone is listed in `diff.embedded_zones.not_added` and `needs_action[add_missing_keepouts]`. **Inner layers:** those the board does not have are left out when a zone is built, as KiCad leaves them out on save, so the read-back compares like with like | `an_arc_outline_is_carried_as_an_arc_and_an_unplaceable_zone_is_skipped_with_its_reason` (Pico's "Pad Keep Out D2"); dispatch: `served_sync_adds_a_footprint_whose_library_zone_cannot_be_placed` |
| M3 | **Mock:** new read-back modes `Missing`, `LoosenedKeepouts` and `WithoutFields` exercise `verified: false` through `tools/call` (above). **Chain:** it now takes zone certainty from `board_zones` over a KiCad-shaped zone list. It writes the post-apply text from the bytes that `update_footprint_item` and `zone_renet_items` really send. Step 4 asserts that the pre-check's open plane pads follow the rename pad for pad, and that J3.10 joins GND's open pads until the refill | `sync_with_pours_in_place_agrees_with_the_sync_check_and_the_precheck` |
| L1 | A stale-fill row shows the zone's net after the plan. A restored keep-out makes a pour stale only if it forbids pour and shares a layer with it. The refill reminder says it cannot repeat, because KiCad's API has no stale-fill flag | restore test (other layer: not stale) |
| L2 | A conflict carries `diff.would_change` (footprints added and updated, pad nets, fields, zone re-nets), including after a preflight refusal | — |
| L3 | The served `delete_zones` description and the Pass 13 entries above no longer say the zone API hides the net | — |
| L4 | Library copper zones keep the thermal gap and bridge, the island-removal mode and area, and hatch fill (thickness, gap, orientation) | library test (hatched copper zone) |
| L5 | **Documented, not changed:** footprint `variants` and `symbol_units` are carried byte for byte but not synced from the symbol. A per-variant field override can survive beside the base field the sync changed | — |
| L6 | When the design intent names a net that no pad carries after the sync, `needs_action[update_design_intent]` lists it; `diff.removed_nets` lists all such nets | — |
| L7 | An unreadable library is reported only to a caller who opted in for that footprint | restore test |
| L8 | New fields use the project's Fab text defaults (`board.design_settings.defaults.fab_text_*`: size, thickness, italic, upright), else 1 mm and 0.15 mm, as KiCad's `StyleFromSettings` does | `new_fields_use_the_projects_fab_text_style` |

**Counts:** `konnect-core --lib` 2147 passed, 0 failed, 26 ignored; `konnect-ipc --lib` 84 passed, 1 ignored.

## Pass 31: board-run fixes (routing, rules, restore)

**Problem:** the 2026-11-25 board run (`reviews/board-run-2026-11-25.md` §3) ranked the tool problems that cost the most AI reasoning on the module and Ethernet boards. This pass takes items #1, #2, #6, #7, #10, #11, #12 (two of its three parts), #14 and #17, plus #18 (jagged autorouted copper, added by the user). Pass 32 runs in parallel on the fan-out and placement items.

**Design note:** `reviews/pass31-design.md`. **Report:** `reviews/pass31-report.md`. **Artefacts:** `reviews/pass31-artefacts/`.

Every item was reproduced on f443ecc first: a test that fails there, or a live run with the f443ecc binary (`reviews/pass31-artefacts/baseline-bin/`).

### Research (document DB)

- **Freerouting 2.3.0:**
  - **Fanout neck-down:** the SMD fanout pre-pass retries a failed escape at 3/4, 3/5 and 1/2 of the class half-width (`freerouting-2-3-0-insertfoundconnectionalgo-java`, `insert_fanout_micro_neckdown`). 0.15 → 0.1124 and 0.17 → 0.102 are exactly the board-run numbers.
  - **Pin neck-down:** `automatic_neckdown` narrows a trace to a pin narrower than it (`-mazesearchalgo-java`, `-pin-java`).
  - **Defaults:** both are on by default (`-defaultsettings-java`). The fanout runs on a wall-clock budget per pin (`-fanoutsettings-java`).
  - **Job settings:** `POST /jobs/{id}/settings` is parsed by Gson (`-jobcontrollerv1-java`), so only the `@SerializedName` keys count.
- **KiCad 10.0.8:**
  - **Angles:** `SaveDocumentToString` writes a text angle raw (`kicad-10-0-8-pcb-io-kicad-sexpr`), and the file loader normalises it.
  - **API:** there is no design-rule write. `BoardDesignRules` is empty (`kicad-10-0-8-board-proto`), `UpdateBoardStackup` is unimplemented (`-board-commands-proto`), and `SetNetClasses` sets definitions only (`-project-commands-proto`, `-api-handler-common`).
  - **What `RevertDocument` reloads:** the board, and the `.kicad_dru` (`OnBoardLoaded` → `InitEngine`, `kicad-10-0-8-pcb-edit-frame`). It does not reload the `.kicad_pro`: the project is reloaded only when its path changes (`kicad-10-0-8-files`).
  - **Project writes:** a board save writes the in-memory project back (`-settings-manager`, `-json-settings`). KiCad writes the `.kicad_dru` only on Save As.
  - **Route quality constraints:** `track_angle` and `track_segment_length` exist (`kicad-10-doc-pcbnew-advanced`, `kicad-10-0-8-drc-track-angle`).
- **kicad-cli trials** (`reviews/pass31-artefacts/minrule`, `viarule`):
  - a `.kicad_dru` rule overrides a Board Setup minimum (68 `via_diameter` errors → 0);
  - **one bad rule (an unknown constraint, or a condition that does not parse) silently drops the whole rules file**;
  - a bare via hole is first a copper clearance error under the default 0.2 mm class clearance.
- **Design sources:**
  - `jlcpcb-pcb-capabilities-2026-11`: via hole-to-hole 0.2 mm, via hole to track 0.2 mm, pad hole-to-hole 0.45 mm, PTH to track 0.28 mm;
  - `ti-spraar7j` §3.3: pair symmetry deviations occur in the package escape; §3.11: bends looser than 135°;
  - `ti-scaa082-hs-layout` §2.5: avoid right-angle bends, use two 45° corners.

### What changed

| # | Tool | What |
|---|---|---|
| 1 | `route_specctra_dsn` | **Neck-downs off:** every job sends `automatic_neckdown: false` and `fanout.enabled: false` (`freerouting_fanout: true` opts back in). **Settings fixed:** they go under Freerouting's Gson names. `max_passes` and `job_timeout_seconds` had never taken effect, because Konnect sent `maxPasses`/`jobTimeoutString`. **Read-back:** the echoed settings are compared with what was sent (`router_settings_applied`, with a warning on a mismatch). Wires narrower than their DSN class are listed (`necked_wires`) before the import |
| 2 | `restore_checkpoint` | **Comparison:** the live read-back is compared with the checkpoint as a tree, with angles taken modulo 360° and a footprint's own version/generator ignored. **Mismatch message:** a real mismatch names its first difference |
| 6 | `apply_fab_rules` | **New via rules:** `via hole to via hole` and `via hole to track`, both 0.2 mm (JLCPCB). **PTH rules:** match pads only; `A.isPlated()` had matched vias. **Custom rules:** `custom_rules [{name, rule, source}]` are written as `custom: <name>` under a `# source:` line, kept last (also by `apply_design_intent`), idempotent; `replace_custom` removes the ones not passed. **Load check:** the file is proved to load in KiCad (a sentinel rule must fire), else refused |
| 7 | `route_path` | **Trial before commit:** the route is laid on the board text and checked by kicad-cli DRC before anything is committed, so a refusal leaves no undo entry (was 2). **Located refusals:** `violations[]` gives each finding's position (the obstacle's), layer and both items (`REF.PAD` and net, track or via and net). **Gate:** the live commit keeps its post-commit gate (`gated_commit_with_baseline`) |
| 10 | rules writers | **`apply_fab_rules`:** writes with KiCad open; it writes only the `.kicad_dru`. **`set_design_rules` and `create_netclass`:** still refused while KiCad holds the board, since no safe live path exists. **`set_design_rules` refusal:** carries `why_not_live` and ready `apply_fab_rules` `custom_rules` args for track width, via diameter and via drill. Clearance and hole-to-hole are not offered, with the reason |
| 11 | `check_routability` | New top-level `tiebreak {nets, export_args, route_args, import_args}`, set exactly when the recommendation is the tight tiebreak |
| 12 | `rip_up_nets`, `export_specctra_dsn` | **`rip_up_nets`:** a region alone takes every net's unlocked copper in it. **`export_specctra_dsn`:** replaces its own earlier job, identified by the manifest's `dsn_sha256` and board path (`replaced_previous_job`). The `fanout_to_plane` part is left to Pass 32 |
| 14 | `route_path`, `export_specctra_dsn` | **KiCad closed: `route_path`:** dry-runs on the saved file, and writes it when no KiCad lock is present (after a checkpoint, if the file is unchanged). **KiCad closed: `export_specctra_dsn`:** runs KiCad's exporter on the saved file; the manifest records `source_basis`. **Import:** `apply_specctra_ses` accepts such a job once KiCad holds the same board |
| 17 | `check_design_intent` | **Pair escape:** pair copper within one pin pitch of its own pads is the package escape. It is reported (`escape_mm`, `escape_z_ohm`, `escape_basis`) and not judged against tolerance (TI SPRAAR7J §3.3) |
| 18 | new `tidy_routes`; `check_design_intent`, `apply_specctra_ses`, `route_specctra_dsn` | **Quality metric (`route_quality`):** short jogs, acute joints, back-tracks (also at pads and as overlapping spurs) and detour ratio, with locations. It appears in `check_design_intent` (`routing_quality`, `needs_action[tidy_routes]`) and in the import result. **`tidy_routes`** (toolset `integration`, dry run by default): replaces each defect window on unlocked, non-pair copper by the straight or one-45° run, never longer. Each window is its own edit. Candidates must keep the clearance the router left to other nets' pads, tracks and vias, else the window is reported as boxed in. Edits are accepted by KiCad DRC (no new error or unconnected item) and by the design intent (no check gets worse); blamed or bisected edits get their other path once. **Optimizer:** `route_specctra_dsn` sends `optimizer.improvement_threshold` 0.001. Measured in the review fixes below: it has no effect on these boards, and the optimizer still stops after one pass |

### Tests

`pass31_tests` (through `tools/call` and the served schemas): fab custom rules (kept last, idempotent, KiCad lock, `replace_custom`, malformed bodies refused), `set_design_rules` live alternative (JSON and text refusals), `route_specctra_dsn` arguments, `check_routability` tiebreak, export own-job detection, pair escape through `check_design_intent`.

Needing kicad-cli (ignored by default, run for this pass):
- `route_path` offline: a clash refused with its location, a dry run, KiCad's lock, the write, and DRC clean afterwards;
- the chained #6 → #7 test: the f443ecc rules refuse a fan-out via 0.275 mm from a track on In1, and the new rules accept it;
- `export_specctra_dsn` offline and own-job replacement;
- `tidy_routes` offline (unlocked jogs straightened, locked copper untouched, DRC and connectivity unchanged);
- a rules file KiCad would drop is refused;
- DRC oracle: the via rules fire at 0.18 mm and stay silent at 0.21 mm, and the PTH rules still hold plated pads.

Unit tests:
- `freerouting_mcp`: Gson body, echo comparison, necked wires (including the module's real session: six 0.15 mm wires in 0.2 mm classes);
- `board_history`: a 270° reload restores, and angle-modulo comparison;
- `route_quality`: staircase, back-track, acute joint, clean copper, and the finished boards' counts;
- `routability`: the tiebreak field.

### Live (KiCad 10.0.8 pcbnew on Xvfb, debug build; copies in `reviews/pass31-artefacts/`; f443ecc binary for the baseline)

| Item | f443ecc | Pass 31 |
|---|---|---|
| #2 restore, module copy, U1 rotated to 270° over IPC (checkpoint text `-90`) | "KiCad reloaded the board, but its board does not match the checkpoint" | restored live (`RevertDocument`) |
| #6/#10 `apply_fab_rules` with KiCad holding the module | refused (project lock) | written: via rules, a cited custom rule, `kicad_accepts_rules: true` |
| #10 `set_design_rules` with KiCad holding the module | refused, no way forward | refused, with `why_not_live` and ready `apply_fab_rules` args |
| #7 `route_path` across U4.51 (other net) | "rolled back … 2 undo entries", no location | refused before any commit: 3 errors, first at (115.15, 106.65) F.Cu between the new /NRF_SWDCLK track and U4.51 (/NRF_SWDIO); KiCad's board identical before and after |
| #14 parity | — | **Refusal:** the same route checked on the saved file (`board_source: "saved"`) gave the same three errors at the same place. **Valid route:** /NRF_RST re-laid after a rip-up. Offline: 0 new errors, unconnected 1 → 0. Live trial and post-commit gate: the same |
| #1 eth copy, all unlocked copper ripped (`rip_up_nets` with a region alone: 380 items, 76 nets), export → Freerouting → `accept: per_net` | settings echo absent; **13 wires on 10 nets necked to 0.75×** (accepted only because the board's classes are widened to rule/0.75: the eth work-around); 34 nets imported, 2 unconnected left | echo: `automatic_neckdown` false, `fanout.enabled` false, `max_passes` 40, threshold 0.001, `job_timeout` 15 min; **0 necked wires**, 35 nets imported, **0 rejected**, 4 unconnected left |
| #18 `tidy_routes` | — | **Module live:** 4 edits (/NRF_SWDCLK staircase by U4.53, /SWCLK, /NRF_RST acute joint, /NRST overlapping spur), DRC gate 0 new; jogs 12 → 11, acute 3 → 2 (the rest are in locked GND copper). **eth live** after the autoroute: 4 edits, 0 new errors. **eth offline**, finished board: 1 edit; 11 windows are in locked hand routes and 8 are boxed in. U4 → J7 render: `renders/module-u4-j7-before-after.png` |
| #17 eth `check_design_intent` | USB2_D± failed on the escape before the board's 45° work-around | USB2_D_N escape 1.17 mm (90.6–109 Ω) and USB2_D_P 2.70 mm reported, both pass; intent 230 pass / 0 fail, unchanged |

The originals in `boards/` are untouched (md5 before and after in `reviews/pass31-artefacts/`).

### Known limits

- **Freerouting fanout:** turning its fanout off removes the neck-downs and the wall-clock dependence, but it may route a little less on dense SMD boards. In the eth comparison, 4 unconnected were left against the baseline's 2 (one run each; Freerouting is not reproducible). `freerouting_fanout: true` brings it back, neck-downs included.
- **`tidy_routes` is conservative:**
  - only straight or one-45° replacements, never longer;
  - never on locked copper, pairs or skew-matched nets;
  - most remaining jogs on the finished boards are in locked hand routes, or boxed in by neighbours.
  
  Moving neighbours is not attempted.
- **`.kicad_pro` writes with KiCad open:** `set_design_rules` and `create_netclass` still need KiCad closed. `SetNetClasses` could set class definitions live, but not the assignments, and KiCad's netclass caches are not rebuilt. That claim rests on the source; it was not tried live.
- **`apply_specctra_ses`:** stays live-only. An offline export is imported once KiCad holds the board.

### Pass 31 review fixes (Opus review `reviews/pass31-opus-review.md`, conditional go)

**User decisions (2026-11-26):**
- Defaults 1, 2, 4, 7 and 8 kept.
- **3:** JLCPCB's published PTH values.
- **5:** escape capped at 1 mm, on IC pins only.
- **6:** saved-file writes only with the DRC gate on.
- **#18 follow-ups** in this pass.

| # | Fix | Evidence |
|---|---|---|
| H1 | **Ordering:** board minimums go first in the `.kicad_dru` (`board_minimums` → `board-min: <name>`), under every fab, intent and custom rule; `set_design_rules` offers them there. **Warning:** a custom rule with no net, class, part or area condition that shares a constraint with a managed rule is listed in `broad_custom_rules`, with a warning | `board_minimums_never_switch_off_intent_or_fab_width_rules` (kicad-cli, the reviewer's case): with the offered 0.1 mm minimum in place, a 0.13 mm +5V track still fails `intent: width +5V`, and a 0.11 mm track still fails the fab floor. The catch-all custom variant is flagged |
| H2 | **Comparison:** a saved-file job is matched to KiCad's board with the items keyed by KIID, not in order | **Live, fresh copies with unlocked copper stripped:** both exported and routed offline while another pcbnew ran, then imported with pcbnew holding them. Module: 17/17 nets, DRC 0 errors, 0 unconnected. eth: 35 nets, 0 rejected, DRC 0 errors. **Test:** `item_order_does_not_matter_but_items_do` |
| M1 | **Rollback:** `tidy_routes` restores its checkpoint (`restore_for_recovery`) when KiCad's board fails the post-commit gate, and returns an error with `rolled_back` | `the_live_gate_fails_on_a_new_error_or_more_unconnected` (decision); the rollback path itself was not forced live |
| M2 | **Jog definition:** a jog is a zig-zag (turns of opposite hand); a chamfered corner is not. Finished boards: module 12 → 8 jogs, eth 28 → 16 | `a_chamfer_is_not_a_jog_but_a_zig_zag_is` |
| M3 | **Measured, no effect.** The stripped module job (offline, deterministic with the fanout off), with optimizer threshold 0.01, 0.001 or the optimizer off, gives identical results: 3 jogs, 168 segments, 306.8 mm, 6 unrouted; the optimizer stops after one pass at 0.0000 % improvement. Pull-tight accuracy 100 or 20 is worse: 5 jogs, 318.0 mm. **Stripped eth job:** threshold 0.01 and 0.001 are identical (10 jogs, 338 segments, 521.9 mm, 23 unrouted). The optimizer itself helps a little (off: 12 jogs, 351 segments, 524.5 mm). Pull-tight 100 gives 8 jogs and 20 unrouted, but 567.5 mm (+9 %). **Kept:** the threshold. **Added:** `pull_tight_accuracy` as an option, not a default. **Docs:** the claim is dropped | `review-fixes/m3/` |
| M4 | **Gate always on for saved-file writes:** `route_path` refuses `drc_gate: false` when writing the saved file; `tidy_routes` always gates | `route_path_works_on_the_saved_file_and_names_what_it_hits` (extended) |
| L1, L2 | **L1:** a failed saved-file export carries no success note. **L2:** a failed re-export puts the earlier own job back | `a_failed_re_export_keeps_the_earlier_job` |
| L3 | **Message:** a saved-file write refused for a held board names the live path or the lock | offline route test |
| L4 | **Connectivity:** tidy accepts an edit only when no unconnected item changes (`new_unconnected` empty) | — |
| L5 | **Escape cap** (user decision 5): pair escape = min(pin pitch, 1.0 mm), on parts with 3 or more pads that are not connectors. eth USB2_D± still pass (escape 0.81 / 1.16 mm) | escape test (connector case added) |
| L6 | **Wording:** `kicad_open` now names Board Setup › Custom Rules as the other writer | — |
| L7 | **Timeout:** Freerouting's job timeout defaults to the overall timeout less a tenth (at least 60 s) | `the_default_job_timeout_leaves_room_for_the_result` |
| Default 3 | **PTH values:** track to PTH hole 0.28 mm; pad hole-to-hole 0.45 mm (`jlcpcb-pcb-capabilities-2026-11`). Both finished boards stay DRC-clean | DRC oracle (seeds moved) |
| #18 | **Candidates:** two-bend octilinear runs. **`propose_locked`** (dry run): hand-route replacements are checked and listed, never written. **`needs_action[reroute_with_neighbour]`:** for windows boxed in by another net's unlocked copper, checkpointed first. **`pull_tight_accuracy`** (see M3) | **Live fresh builds** (stripped copy → offline job → live import → `tidy_routes`): module jogs 6 → 4 (finished board 8), acute 2 (locked GND). eth 17 → 17, with 1 edit. The reroute actions on eth gave jogs 17 → 16, but one rip-and-reroute left /DBG_UART_RX open (unconnected 3 → 4), hence the checkpoint guard. **Hand-route jogs:** listed with offline-checked replacements in `reviews/pass31-report.md` |


## Pass 32: board-run fixes (placement, fan-out, advice)

**Problems:** the board run (`reviews/board-run-2026-11-25.md` §3) items #3, #4, #5, #8, #9, #15, #16 and the last bullet of #12.
- **Baseline:** every item was reproduced on the unmodified f443ecc first. The baseline unit tests and the copies of the module and eth boards are listed in `reviews/pass32-report.md`.
- **Design note:** `reviews/pass32-design.md`.
- **Report:** `reviews/pass32-report.md`, with the live results.

**Research (doc DB):**
- `wikipedia-assignment-problem`, `wikipedia-min-cost-flow`, `wikipedia-maximum-independent-set`, `wikipedia-hungarian-algorithm`. Pads to via sites is an assignment, but sites also conflict with each other. That makes it a one-per-pad independent set, solved exactly per small cluster.
- `wikipedia-tabu-search`: tabu attributes, and the aspiration criterion.
- `arxiv-2611-02304-global-routing-rrr-history`: negotiated-congestion rip-up and reroute (PathFinder) needs history to converge.
- `arxiv-2407-00009-parallel-fpga-routing-pathfinder`: net-order dependence.
- Not reachable through the proxy, so not in the DB: the pin-access placement papers (Kahng et al., Chu et al.) and the matching-based escape-routing paper (Liu et al. 2023).

### What changed

| Item | Change |
|---|---|
| #16 plane judge | Same-net vias whose copper overlaps are merged into one site (union–find) before the pad-to-way-down matching, so two pads on them share it and the sharing rules judge them. `measured.via_merged` names the merge. Eth copy: U6.9 and C39.1 on vias 0.02 mm apart. Before, both passed "on a plane via of its own". Now C39.1 is `fail` `shared_via`: opposite-side sharing [docdb learnemc-decoupling-widely-spaced-planes] |
| #5 dog-leg stubs | **Cause (measured):** the site search knew only a straight stub from the pad centre. U1.9's site (109.05, 118.72), which `route_path` accepted through (109.25, 119.15) with 0 new DRC errors, needs the stub to leave through the pad's tip: the straight line passes 0.14 mm from pad 10. **Fix:** when the via circle is clear but the straight stub is not, elbows on the pad's centre line past the facing edge are tried, nearest first. The stub counted is the copper outside the pad. `PlannedFanout.elbow` and `PadDecision.elbow` carry the elbow. The IPC items, the DRC-gate units, `board_with_plan` and the rip-up check draw two segments |
| #4 joint assignment | After the greedy pass (unchanged), each `no_site` pad's cluster is re-assigned jointly. The cluster is the nearby own vias of this plan that no capacitor shares, at most 8 pads.<ul><li>**Candidates:** up to 12 per pad, ≥ 0.15 mm apart, from the same site search against every obstacle except the cluster's own planned items.</li><li>**Conflicts:** by the planner's own clearance test (`site_is_clear_path`).</li><li>**Search:** branch and bound, at most 200 000 nodes. It maximises the pads placed, then minimises the summed Pass 24 cost, so the low-inductance preference stays the cost.</li><li>**Applied:** only when every member gets a site. Changed reasons end "jointly assigned with …"</li></ul> |
| #15 concrete moves | `no_single_change` and positionless `move_part` advice now try concrete moves:<ul><li>**Movers:** the pad's own part (≤ 4 SMD pads), the named parts, and small parts within 1.5 mm.</li><li>**Trials:** offsets ≤ 2 mm on a 0.25 mm grid, nearest first; this side, then the other (KiCad's flipped-footprint file model: local y mirrored); the current rotation, then ±90°.</li><li>**A trial must pass:** courtyards, outline and other copper; the part's tie (`design_intent::tie_radii`); a site for the pad by the fan-out's own search; and a site for the part's other plane pads. The search is capped at 150 site searches.</li><li>**Result:** `move_part_to` (`reference, x, y, side, rotation, from, frees_site, pads_after, tie, verified`), or `move_search` saying what was tried</li></ul> |
| #3 tie planner | `fanout::ViaRoom` is the fan-out planner (`plan_low_inductance`, scoped to the pads near the place by `LowInductance.scope`, with its joint repair) used as the placer's constraint.<ul><li>**Per tie:** the candidates are taken best first (at most 12 distinct places). One is accepted when it leaves no plane pad near it without a site that had one with the part away.</li><li>**Later ties:** see earlier picks' pads (the working board is updated), not only their courtyards.</li><li>**When none keeps the room:** the best is proposed, with `via_room.ok: false` and the pads it starves.</li><li>**New arguments:** `via_room` (default true), `via_size`, `via_drill`.</li></ul> |
| #9 lone open net | It applies when, after a logged reroute, a net is open before and after with no airwire blocked on every layer. `check_routability` then names `route_with_neighbours`: rip the signal nets that share the airwire's two parts and route them together with it. It also names `lane_fenced_by_plane_vias`, when every escape ray (48 rays, 2 mm) from an end pad is blocked with plane vias among the blockers and removing them frees one. The recommendation says it first. New module `routability/lone.rs` |
| #9 flip | `route_log::state_since_last_precheck`: with only pre-checks logged since the last one of its scope, on the same board, a pre-check sees the state that one saw. Consecutive pre-checks therefore give the same advice. **Baseline:** the first said `blocked_by_protected_or_recent_nets` and the second `rip_up_and_reroute` |
| #8 pin-swap convergence | <ul><li>**Hysteresis:** cut crossings by at least max(2, ⌈10 %⌉), or vias by 2, unless the swap frees a blocked airwire.</li><li>**Tabu:** `pin_swap` events record each net's `left` pads and are kept as `pin_swap_history` past the 50-event window. A reversal is marginal unless an import after the swap left the net open (aspiration).</li><li>**Ties:** the ranking ends on the swap key.</li><li>**`stage`:** `pre_fanout` (provisional), `pre_autoroute`, `partly_routed` or `routed`, in `suggest_pin_swaps` and in the pre-check's `pin_swap`</li></ul> |
| #12 last bullet | `fanout_to_plane` `verbosity: "full"`: `pads` lists every pad, the pads that need action first (`needs_action`) |

### Tests

- **New test files:**
  - `tools/pass32_tests.rs`, through `tools/call`, so schema validation and dispatch run:
    - full verbosity;
    - the tie planner's via room, as a unit test and through the served tool;
    - the chained test (tie planner → fan-out → pre-check on the module fixture);
    - the flip;
    - the lone open net.
  - Fixture `tests/fixtures/stm32_nrf_module_before_routing.*`: the module's `before-routing` checkpoint.
- **Fan-out tests:**
  - U1.9's site is clear by the dog-leg and blocked by the straight stub, and the planner gives U1.8 and U1.9 vias that the judge passes;
  - the joint two-window case;
  - C5.1 and C14.1 get `move_part_to`, and following it frees both;
  - the supply-net-only blocker (Pass 28 F5) is protected, and the move search reports what it tried.
- **Other tests:**
  - judge: overlapping vias;
  - route log: unchanged pre-checks, and swap history retention;
  - pin swaps: margin and tabu (unit), and a served reversal that waits for a failed import.
- **Changed:**
  - the chained Tier 2 test: J1.B12 now gets a dog-leg via, which kicad-cli DRC confirmed adds no error on the demo;
  - a dispatch test: the second unchanged pre-check is `route_log_rewound`.
- **Baseline:** the new tests ported to f443ecc fail there, 9 of 9 (`reviews/pass32-artefacts/baseline/unit-tests-at-f443ecc.txt`).
- **Counts:** `konnect-core --lib` 2162 passed, 0 failed, 26 ignored (f443ecc: 2147 passed, 26 ignored).

### Known limits

- **Dog-leg elbows:** on the pad's centre line only, with no lateral offset and no 45° rule.
- **Joint repair:** only for `no_site` pads, within one cluster. It does not move shared IC vias.
- **Move search:** small SMD parts only. It does not re-check routes to the moved part's other pads; re-route them, and the fan-out's DRC gate runs. It cost about 1–3 s on these boards.
- **Via room:** uses the judge's verdicts from the board before placement, which is fine pre-route. On the module, with every tie re-planned, the best place already kept the room. The gain there came from later ties seeing earlier picks' pads, and from #4 and #5.
- **Lane fence:** a 2 mm ray test, not a router. The `route_with_neighbours` advice is a grouped pass to try, not a proof.
- **Pin swaps:** the tabu needs the route log, so a rebuild that deletes `.konnect/` loses it.

### Pass 32 review fixes (Opus review `reviews/pass32-opus-review.md`, conditional go)

| Finding | Fix |
|---|---|
| **H1** The joint repair threw away full covers | <ul><li>**Before:** the search had no cost bound and, on real clusters, hit the 200 000-node cap. It then discarded the full cover it had found: module C5.1 at 0.6 mm (8 members, ~12 candidates each).</li><li>**Search:** `joint_full_cover` assigns every member (no skip branch, since only a full cover is ever used) and splits the cluster into conflict-connected components. It bounds by the summed Pass 24 cost plus each remaining member's cheapest candidate, and keeps the best full cover when capped.</li><li>**Result:** on the module at 0.6 mm, C5.1 now gets its own via, jointly with U1.1, U1.48, C11.1, C11.2 and C6.1. Offline, the plan adds 0 new DRC errors, unconnected 101 → 40. Only C14.1 is left, with `move_part_to`.</li><li>**Tie planner:** the via-room repairs run the same search</li></ul> |
| **M1** `move_part_to` ignored the mover's fanned-out pads | <ul><li>**Every plane pad of the mover** now needs a site in the new place, also one that had a via or shared an IC's via. Such a pad is searched with its net's sizes and limit; excepted pads are skipped.</li><li>**Attached copper:** the copper on the mover's pads (tracks walked to vias and other parts' pads) is left out of the trial. It is listed in `rip_up` and `rip_up_args` (`rip_up_nets` `footprints` with `include_locked`, then `delete_vias`), and the text says to rip it first.</li><li>**Also fixed:** the trial skips the mover's own planned items; obstacle indices no longer shift after the joint repair (a skip set replaces the filtered copy)</li></ul> |
| **M2** Lone-net advice | <ul><li>**Candidates:** the nets the last import had in its job and left open (route log `import_open`).</li><li>**Import event:** `apply_specctra_ses` now records every job net still open, including the rejected ones and those the router gave no route. Live on the module, the event had held only VBUS while /CC2 and both USB halves were open. This is a minimal change in a file Pass 31 also edits.</li><li>**No cap of three:** the first six are shown.</li><li>**Pair, USB and locked nets** get `route_by_hand`.</li><li>**Verdict `fine`:** the recommendation no longer ends in "autoroute"</li></ul> |
| **M4** Via-room scopes | Each candidate and its baseline are planned on the same scope, the candidate's neighbourhood. The baseline is planned only when the candidate leaves a pad open, and the scoped plans skip site advice. C12 now takes its best place at 0.6 mm. The module tie plan at 0.6 mm in a debug build takes 16 s, down from 59 s (0.45 mm: 11 s; `via_room: false`: 7 s) |
| **L1** Stage | Decided by `route_log::after_import` (the board is an import's result or a later state of it), or by an open net that already has copper. The lock state no longer decides it, since `lock_routing` locks autorouted copper |
| **L2** Duplicate via | A pad on two overlapping vias passes with the warning "a drill on a drill; delete all but one" |
| **L3** Stale reasons and advice | Jointly rebuilt reasons keep their share note. `site_advice` of the pads still without a site is recomputed after the repair |
| **L4** Code cleanup | The doc comment is back on `length_inside_circle`; the leftover binding is removed |
| **L5** WORKFLOW drift | WORKFLOW §4.6 states the margin, the tabu and the stage |
| **L6** Flip branch | New fixture `move_flip_trial`: a part hatched in on F.Cu is advised to B.Cu at the same place. KiCad's own Flip puts the pads at `pads_after`; the live flip is in the report |
| **M3 / D4** (user decision 2026-11-26) | A reversal of an applied swap that frees a blocked airwire (`frees_blocked`) is advice at once. The crossings margin is max(2, min(⌈10 %⌉, 5)), so a large board's real gains are not hidden |
| **D3** (user decision) | The via room wins over the tie distance. When no place that meets the tie keeps every nearby plane pad a via site, the planner checks the places past the limit, nearest first. It takes the first that keeps the room and reports the tie stretched: `meets: false`, `stretched: {distance_mm, max_mm, by_mm, why}`, `via_room.ok` true, and `ties_stretched` in the summary |
| **D5** (user decision) | `move_part_to` never proposes a move to a side with no parts today, since that adds an assembly side. When such a move is the only one that works, the advice reports it (`move_search.only_working_move_adds_a_side`) and names the next best |
| **Merge with Pass 31** | `routability::lone::tiebreak_group` gives the lone actions' group in Pass 31's `tiebreak` shape (`{nets, export_args, route_args, import_args, note}`). The pre-check computes it next to the actions (a MERGE HOOK comment), so the merge puts it in place of `tiebreak` when it fires. No competing field is added |

**Tests:** new unit and served tests for H1, M1, M2, M3/D4, M4, D3, D5, L1, L2, L6 and the merge hook, through `tools/call` where a tool is involved. `konnect-core --lib`: 2170 passed, 0 failed, 26 ignored.

### Merge of Passes 31 and 32 into `safe-writes` (2026-11-27)

- Conflicts were all keep-both (`tools/mod.rs`, `design_intent.rs` helpers, FORK_CHANGES, API_MIGRATIONS).
- Pass 32's `apply_specctra_ses` evidence (`job_nets`, wider `still_open` set in the route log) applied cleanly on Pass 31's rewritten function.
- **`tiebreak` hook not wired:** `routability::lone::tiebreak_group` stays computed but unused. The Pass 32 final check (L-e) found that the lone group needs a rip-up first, which the `tiebreak` shape carries only in its note. Replacing `tiebreak` would also put it on `fine` verdicts. So `tiebreak` is still Pass 31's field, and the lone-net actions stay in `needs_action`. Deferred to Pass 33.
- **Tool counts:** Pass 31 added `tidy_routes` without updating them. It now has a row in `tool-directory.md`, and the counts in the docs and in the plugin and packaging metadata read 252 registered / 259 with meta-tools (`doc_tool_counts` tests).
- **Tests on the merge:** konnect-core 2197 passed / 0 failed / 36 ignored; konnect-ipc 84 / 0; konnect-sexp 217 / 0; konnect all pass.

## Pass 33: restore, routing, the route-quality metric and tidy

**Problem:** the 2026-11-27 board run (`reviews/board-run-2026-11-27.md` §3) ranked `restore_checkpoint` misreporting a correct reload (N1, 12 of 15 live restores) as the costliest tool problem, then Freerouting's lower first-pass completion and run-to-run variation (N2), the route-quality metric's false joints (N8), `route_path`'s slower trial-plus-gate (N10) and `tidy_routes` leaving most defects boxed in (N11). The user's review of the module's U4 → J7 SWD traces added metric gaps (pad-exit stair-steps, off-centre via kinks, via overshoots, layer hops, tiny steps). Also the Pass 31 final-check Lows N1–N6 and the Pass 32 final-check N2 and L-a. Pass 34 (placement and advice) ran in parallel.

**Design note:** `reviews/pass33-design.md`. **Report:** `reviews/pass33-report.md`. **Artefacts:** `reviews/pass33-artefacts/` (the f4068cc binary in `baseline-bin/`).

### Research (document DB)

- **KiCad 10.0.8:** the board formatter writes tracks sorted by `PCB_TRACK::cmp_tracks`, net **code** first (`kicad-10-0-8-pcb-io-kicad-sexpr`, `format(BOARD*)`), and `SaveDocumentToString` uses the same formatter (`kicad-10-0-8-api-handler-pcb`); the file names nets only, and a reload renumbers them. One board, saved before and after a reload, lists its tracks in another order. Reproduced offline (the board run's `before-autoroute` checkpoint through KiCad's own loader) and live.
- **Freerouting 2.3.0** (`reviews/pass33-artefacts/research/freerouting-neck-determinism.md`): routing order is DSN insertion order (`freerouting-2-3-0-undoableobjects-java`, `-item-java`, `-batchautorouter-java` 476–480, `-network-java`); no DSN rule narrows a width locally (`-structure-java` 845–894 skips `region`, `-rule-java`, `-netclass-java`, `cadence-specctra-dsl-reference-v10-2000`); `automatic_neckdown` necks to the pad's narrow side − 1 unit (`-pin-java` 534–537); a pre-placed `(type shove_fixed)` stub in `(wiring)` is the one mechanism that routes a wide net into a fine-pitch pin (`-wiring-java`, `-trace-java`, `-seswriter-java`; experiment in the note).
- **Local repair** (`reviews/pass33-artefacts/research/local-route-repair.md`): KiCad's PNS optimizer `mergeFull`/`mergeStep`, `tightenSegment`, `fanoutCleanup` (`kicad-10-0-8-pns-optimizer-cpp` 544–750, 1107–1154, 1400–1536), shove (`kicad-10-0-8-pns-shove-cpp`), Freerouting pull-tight (`freerouting-2-3-0-pulltightalgo45-java`), homotopic shortest paths (`efrat-kobourov-lubiw-2002-homotopic-shortest-paths`), windowed rip-up and reroute (`openroad-drt-flexdr-cpp`).
- **Corners:** `ti-scaa082-hs-layout` §2.5, `ti-spraar7j` §3.11, `kicad-10-0-8-drc-track-angle`.

### What changed

| Item | Tool | What |
|---|---|---|
| N1 | `restore_checkpoint` | **KIID comparison:** KiCad's reload is compared with the checkpoint item by item, keyed by KIID (`same_board_difference`; angles modulo 360°, a footprint's own version/generator ignored), not in item order. **Editor and file agree:** after a reload that really differs, KiCad's own pre-restore board is written to the file and reloaded, so both hold it (verified by KIID); a failed second reload leaves the checkpoint in the file, which is what KiCad loaded; a read-back failure leaves the file on the checkpoint KiCad loaded. A reload KiCad refused still puts the previous file back. The guard test on writes past KiCad's lock counts the two new calls (both inside the held-board restore) |
| N1 | route log | **Hash:** `sha256_hex` hashes the top-level items as a sorted multiset of canonical token strings, angles modulo 360°, so a reloaded board hashes as the state it is (rewind, tried memory, stage) |
| P32 N2 | `restore_checkpoint` after `apply_pin_swaps` | Fixed by the two items above (the Pass 32 failure was the `-90`/`270` angles, fixed by Pass 31 but not in Pass 32's binary, plus the order risk); the schematic is put back beside the board. Live: restored, `schematic_sync.in_sync: true` |
| P32 L-a | `suggest_pin_swaps`, `check_routability` stage | **`after_import`:** a board state logged before the last import (or the import's new `before_sha256`) is not "after the import": a restore to the pre-import checkpoint is `pre_autoroute` again |
| P31 N1 | `tidy_routes`, `apply_pin_swaps` | `restore_for_recovery` returns `Recovery {restored, summary}`. `tidy_routes` sets `rolled_back` from it; when the restore failed it says "NOT rolled back" and gives `needs_action[restore_checkpoint]` |
| N8, J7 | route-quality metric (`tidy_routes`, `apply_specctra_ses`, `check_design_intent`) | **New classes:** `stair_steps` (0.5–1 mm between opposite turns ≥ 30°), the pad-exit direction as a virtual segment (a sideways exit then a step is a jog/stair), `tiny_steps` (< 0.1 mm, not inside a pad of the net), `off_centre_vias` (`kink_into_via`: a bend under 0.5 mm to reach a via under 0.3 mm off the track's line; `via_stub_off_pad_centre`: a via-to-pad stub under 2 mm entering the pad over 0.05 mm off its centre), `via_overshoots` (a return to a pad from a via sited over 0.15 mm beyond the nearest legal site; at the site it is reported as `via_returns_at_nearest_site`), `layer_hops` (two vias of a pour-less net joined on one layer, both continuing on another, closer than 3 mm or with a clear straight link there). **N8:** acute = interior under 90° − max(1°, the angle 2 µm makes on the shorter segment); a joint inside a pad of its net is not counted. **`defect_score`** per net and board |
| N11, P31 N4 | `tidy_routes` | **Chain optimiser** (KiCad PNS `mergeFull`): every span of a defective chain, longest first: the direct pad-to-pad segment (any angle, whole pad/via-to-pad/via chains only), stub + 45° (the one-bend run leaving along the pad's exit), straight, one-bend and two-bend octilinear runs; never longer; never closer to another net than the router left it (or 0.2 mm clear); ends inside a pad move to its centre and the segments wholly inside that pad go. **N4:** an edit is planned only when the chain's defect score falls, and kept only when the net's whole-board score falls. **Fallbacks on a DRC refusal:** the octilinear-only result, then the Pass 31 window tidy. **Stop:** via overshoots and layer hops are named in `skipped` as reported-only. Edits carry `defect_score_before/after` |
| N2 | `export_specctra_dsn` | **Canonical DSN:** placement components by image and places by reference, library images and padstacks by name, network nets by name (pins sorted) then classes by name (nets sorted), wiring by text; layers keep KiCad's order. One board gives one job text, so one Freerouting result |
| N10 | `route_path` (and every DRC gate) | **DRC cache:** `drc_with_project_rules` keeps the last 16 reports keyed by the exact board text, rules, project, kicad-cli and refill flag; a commit's gate DRC is the next call's trial baseline. **`independent: true`:** one trial for many routes; a route blamed by its own created KIIDs (the later of two that clash) is refused with its located violations (`refused_routes`), the rest go in one commit and one gate (`partial`); a failure naming no route is resolved by trialling each alone |
| P31 N2 | `route_path`, `tidy_routes` (saved-file writes) | The refusal names the check that fired: KiCad answered over IPC → "call again without board_source 'saved'"; only the lock → the lock text (`pcb_board::saved_file_hold`) |
| P31 N3 | `route_specctra_dsn` | Default job timeout `max(overall − max(overall/10, 60), overall/2)`: 60 → 30 s (was 1 s), 100 → 50 s, 900 → 810 s |
| P31 N5 | descriptions | `tidy_routes` (new behaviour), `optimizer_improvement_threshold` (no measured effect), `apply_fab_rules` (Konnect writes the `.kicad_dru`, KiCad reads it at load), `restore_checkpoint` (KIID check, editor/file agreement) |
| P31 N6 | tests | H2 call site (`validate_manifest` with KiCad's text in another order), M1 rollback flag, L4 (an edit that swaps which pad is unconnected) |

### Tests

New: `board_history` reorder and misload mocks; the pin-swap mock reload reorders tracks; route-log hash of a reordered, angle-normalised board, and the real board-run pairs (ignored, `PASS33_BOARDS`); `after_import` after a restore; tidy rollback flag; metric fixtures cut from the module's git history (`tests/fixtures/pass33_module_j7_{0df8f84,41ca058,575c5f7}.kicad_pcb`: every J7 case flagged on the old shapes, the hand routes clean); tidy plans on those fixtures (/NRF_SWDIO → the direct pad-to-pad segment); canonical DSN (synthetic, the real module DSN, and four permutations, ignored `PASS33_FR`); default job timeout; the held-board refusal through a mock IPC; through dispatch (`pass33_tests`, ignored, kicad-cli): the chained tidy test (dry run → apply → again: score falls, then "nothing to tidy"), the independent batch with a cache hit, the H2 call site; L4 through `accept`. The board-run necks test now reads a fixture (the board's `route/` files are rewritten by every rebuild).

### Measured (details in the report)

| What | f4068cc | Pass 33 |
|---|---|---|
| Live restore of the board run's own `before-autoroute` checkpoint (module copy, pcbnew holding it) | "does not match the checkpoint (first difference … `segment > start`: 106.3375 vs 103.713)", file put back | restored (`RevertDocument`); the reload lists the tracks in another order, same multiset; file = checkpoint |
| Live pin swap → `restore_checkpoint` | (P32 N2: failed on 7d2d749) | restored, schematic back, `in_sync: true` |
| Live import → restore `before-import` → stage | `partly_routed` (P32 L-a) | `pre_autoroute`, `route_log_rewound` |
| `route_path`, eth hand routes laid again on the saved file (90 chains, one call each) | 385 s | 192 s (same 76 committed, same 14 pair halves refused) |
| The same 90 as one `independent: true` call | — | 4 s, 90 committed (pairs together) |
| `tidy_routes` dry run, module 41ca058 / 575c5f7 / eth: jogs | 5 → 4 / 5 → 4 / 12 → 11 | 5 → 4 / 5 → 4 / 12 → 11 |
| … defect score (new metric) | — | 33 → 22 / 45 → 28 / 76 → 59 |
| … edits that add a defect | 1 (575c5f7: acute 3 → 4) | 0 |
| Live tidy on a freshly imported module | — | 11 edits, gate 0 new, 0 → 0 unconnected; score 44 → 30; a second call: nothing to tidy |
| Freerouting, the module's before-autoroute job in 5 listing orders (KiCad's and 4 permutations of nets and placements) | 5 different routings (Freerouting's own unrouted 7–8, 18–26 passes) | one canonical text: 5 identical routings (7 unrouted, 18 passes) |

### Known limits

- **Boxed-in jogs:** the chain optimiser fixes the new classes and keeps every Pass 31 fix, but on the old classes it removes no more jogs than Pass 31 did. Moving the neighbour (PNS shove, R2 in the research note) and a windowed rip-up with a small maze search (R3) are not implemented; `reroute_with_neighbour` stays the last resort.
- **Neck at pads (N2):** not implemented. Freerouting honours only a pre-placed `shove_fixed` stub, which puts copper under the net's rule width into the import; that needs a cited `.kicad_dru` rule allowing it near the pins (a user decision; options in the report).
- **First-pass completion:** canonical order makes the result repeatable, not better. On the module benchmark the live canonical run imported complete (stage `routed`); Freerouting's own unrouted count over five listing orders was 7–8 whatever the order (the canonical one: 7).
- **Metric thresholds** (1 mm stairs, 0.1 mm tiny steps, 0.3 mm kink offset, 3 mm hops, 0.2 mm assumed clearance for the nearest via site) are fixed constants, chosen on the module and eth boards.

### Pass 33 review fixes (Opus review `reviews/pass33-opus-review.md`, conditional go; user decision Q6)

| # | Fix | Evidence |
|---|---|---|
| M1 | **Advice converges.** `check_design_intent` names `tidy_routes` only for unlocked, non-pair nets with a class tidy re-lays (jogs, stairs, tiny steps, acute, back-tracks, off-centre vias), from every flagged net (not the ten listed rows), and never for a net the last `tidy_routes` call on the same board state could not improve. `tidy_routes` remembers those nets per board hash (`.konnect/route-log/<stem>.tidy.json`, last 8 states; refused by DRC or the per-net check, boxed in, locked/pair chains, defects at a pad or via joint) and skips them, naming why. Otherwise the advice says "the remaining defects are reported only". Also the coordinator's check (a second call planned 1–2 refused edits): now 0 | Full boards offline (`pass33-artefacts/out/converge.json`): module 41ca058, 575c5f7 and eth, apply → second call **0 planned** → advice empty with the note. Live module copy: the same (`live/out-fix`). Chained dispatch test `check_design_intents_tidy_advice_converges_when_followed` |
| M2 | **`independent` batches.** Blame by DRC errors only; a clash between two routes blames the one that fails alone (else the later); a net whose unconnected count rises has its routes trialled alone; the batch passes only with no new error and no net with more unconnected items (per-net counts from KiCad's item wording); a refused route takes its pair partner (intent `pair`, `_P`/`_N`, `+`/`-`) and its net's other routes with it | The reviewer's G/B case (good /NRST route, GND short) in both orders: only GND refused (`a_good_partial_route_is_kept_when_another_in_the_batch_fails`, and live). Unit tests for blame, per-net counts (level totals hiding an opening net), pair groups |
| M3 | **Metric false positives.** A layer hop needs a clear straight link on the other layer, or the J7 shape (a second via hung off a T by a stub under 1 mm, within 3 mm); a pad's own via (inside the pad, or a short stub to it) is never a hop. An off-centre stub excludes a via inside the pad (via grids) and offsets of 0.3 mm or more (deliberate dog-legs) | Fixtures from the real boards: module /SWCLK, /LDO_EN, /NRF_IRQ and eth /RP_1V1 no longer hops; eth GND U1.74 and U6.25 no longer stubs; every J7 case still flagged. Full boards: hops module 41ca058 1 (the J7 case), 575c5f7 0, eth 0 |
| L1 | The per-net check runs before the DRC trial; if anything is dropped after the DRC rounds, the remaining set is trialled again (`retrial_after_net_check`) | `an_edit_that_makes_its_net_worse_is_caught` |
| L2 | The live delete list is deduplicated | `the_live_delete_list_has_no_repeats` |
| L4 | **Restore mismatch.** Items without a KIID are matched by content; a real difference names the item and its side; the error carries `difference`, one `board_state` field, `retry: false` and `needs_action[restore_with_kicad_closed]` | `an_item_kicads_loader_gives_a_kiid_is_the_checkpoints_item`; the misload mock test; live: a checkpoint with a segment stripped of its KIID restores |
| L5 | The mock IPC server keeps answering after an idle gap (its receive timeout only polls); the pin-swap undo test checks in-sync with kicad-cli | `an_idle_mock_still_answers` |
| L6 | Tests for the three uncaught mutations: canonical order applied by the export's lowering (MUT-F), the DRC cache key covering rules and project (MUT-G), the per-net check (MUT-E, as a function); the blame rule as a non-ignored unit test (MUT-H) | `the_lowered_dsn_is_canonical_whatever_kicads_order` (fails with the canonical call removed), `the_drc_cache_key_covers_rules_and_project`, `a_clash_blames_the_later_route_only` |
| L7 | Descriptions: `tidy_routes` (vias, the real clearance floor, the tie rule, memory), `route_path` `independent`, `restore_checkpoint`; the stale `drc_runs_saved` comment; the design note's "rounds" | — |
| L8 | No bypass runs over a pad, via or track of its own net other than at its ends | `a_bypass_never_crosses_its_own_nets_copper` (fails with the check disabled) |
| Q6 | **User decision.** On equal score a clean octilinear run (every leg ≥ 0.5 mm) wins, then the direct segment, then an octilinear run with a short leg; the direct segment is allowed for a whole chain between two pads or vias (via ends: yes). Each edit carries `shape {form: direct | octilinear | stub+45, segments, length_mm, angle_deg, max_off_octilinear_deg}`. `any_angle: false` (schema-validated) turns the direct segment off | `a_clean_octilinear_run_wins_a_tie_over_the_direct_segment`, `a_via_link_with_only_a_short_dog_leg_goes_direct`, `any_angle_false_plans_octilinear_runs_only`, `tidy_routes_any_angle_is_schema_validated` |

Not done here: L3 (the `build.py` restore work-around), at the board rebuild.

### Pass 33: the startup race (coordinator decision after the review-fix live run)

**Problem (seen live):** a saved-file write made while pcbnew was starting went to the file pcbnew was loading. In the first seconds pcbnew serves no IPC and has not written its editor lock, so nothing said "KiCad holds this board". Later it answers `AS_NOT_READY` until the board is loaded (about 90 s on the module), and a KiCad with nothing open lists no document.

**Change (shared write gates `attempt_ipc_write`, `refuse_if_board_open_in_kicad`, `saved_file_hold`, and the offline export; so `route_path`, `tidy_routes`, restore with KiCad closed, the pin-swap file path and every other file writer behind them):** a saved-file write refuses as busy (`editor_not_ready`, retry in about 15 s, never "KiCad closed") when:
- KiCad answers IPC but lists no board document (`NoOpenDocuments`);
- KiCad is reachable but refuses (`AS_NOT_READY`; `saved_file_hold`);
- a `pcbnew` or `kicad` process whose command line names this board or its project is running (Linux, `/proc/*/cmdline`), whatever IPC says.

A board KiCad proves it does not hold (another board open) still allows the file path. Reads (dry runs, pre-checks) are unchanged.

**Tests:** `saved_file_writes_refuse_while_kicad_lists_no_document` (mock IPC with an empty document list: `route_path`, `tidy_routes` and `restore_checkpoint` refuse, the file is untouched; fails with the check removed), `saved_file_writes_refuse_while_a_pcbnew_for_the_board_is_starting` (a stand-in process named pcbnew); the two upstream tests that encoded "an empty document list edits the file" now expect the busy refusal.

**Live** (`reviews/pass33-artefacts/live/out-race/summary.json`): `tidy_routes` apply called every second from pcbnew's start: 1 "starting" refusal, 60 `AS_NOT_READY` refusals, then live; the saved file was never written. Before the fix the first call wrote it.

### Pass 33 final-check fixes (Opus final check `reviews/pass33-opus-review.md` § Final check 2026-12-01, conditional go)

| # | Fix | Evidence |
|---|---|---|
| N1 | **`tidy_routes` remembers refusals per edit, not per net.** An edit's key is its net, the KIIDs it replaces (sorted) and its first planned path (µm). Per board state the memory keeps the refused edits and the *settled* nets (a skip row or a refusal, and no edit of the net that passed); settled nets of an earlier call on the same state are kept (a call for other nets no longer forgets them). Before, a dry run's one DRC refusal (module /SWCLK) dropped the net's two accepted edits from the apply ("dry run first": 15 accepted, 13 made, score 24 instead of 22) and the advice never named the net again | Served chain on the whole module board (fixture `pass33_module_board_575c5f7.kicad_pcb` with its rules and intent): advice → dry run → apply makes exactly the dry run's edits (score 37 → 22) → advice stops after one more round, a plain tidy plans nothing (`the_module_advice_followed_dry_run_first_applies_every_accepted_edit_and_stops`); unit test `an_edit_refused_on_this_board_is_not_planned_again_but_its_nets_other_edits_are` |
| N2 | **The startup-race guard ends.** One rule for every saved-file gate (`attempt_ipc_write`, `refuse_if_board_open_in_kicad`, `saved_file_hold`, the offline export): a `pcbnew`/`kicad` process naming the board or its project counts only while younger than 60 s (`KICAD_STARTUP_WINDOW_S`; KiCad writes the board lock before reading the board, `pcbnew/files.cpp`), and not when it is the IPC endpoint's own process answering without this board (`AS_UNHANDLED`: KiCad registers a PCB editor's API handler when the editor window is built, `pcb_edit_frame.cpp`; the endpoint's process from `/proc/net/unix`, or `api-<pid>.sock`, `common/api/api_server.cpp`). An empty document list refuses with a retry hint bounded by the endpoint's age and, after 60 s, with a final `unsafe_file_fallback` / `kicad_lists_no_document` refusal: `retry: false`, `needs_action [ask_user]`. A `Rejected` answer at `saved_file_hold` likewise (`kicad_refused` after 60 s). A project manager open without the PCB editor no longer blocks writes as "starting" | `the_startup_race_rule_ends_and_believes_the_endpoints_own_answer` (every branch), `the_endpoints_own_process_is_found`, `a_project_manager_without_the_pcb_editor_blocks_writes_only_while_it_starts`, `saved_file_writes_refuse_while_a_pcbnew_for_the_board_is_starting` and `saved_file_writes_refuse_while_kicad_lists_no_document` (both now also prove the refusal ends) |
| N3 | The restore mismatch's way out says "ask the user to quit KiCad (the PCB editor and KiCad's project manager)": closing only the board leaves pcbnew's untitled board or the project lock, and both refuse the offline restore | `the_offline_restore_needs_kicad_quit_not_only_the_board_closed`; the L4 mismatch test checks the wording |
| N4 | `any_angle: false` plans no new off-octilinear segment: when moving an end to its pad's centre skews the end segment, the chain is planned again with its ends where they are, and dropped if that still skews | `any_angle_false_adds_no_skewed_segment_on_the_module_board` (fails without the fix: /NRST 3.9° direct) |
| N6 | `route_path` runs the saved-file hold again right before its write (the DRC trial can take tens of seconds); `apply_pin_swaps` keeps a typed board refusal (`editor_not_ready` and its retry hint) and says the schematic was put back | `route_path_checks_the_race_guard_right_before_its_write` (a stand-in kicad-cli starts a pcbnew during the trial), `a_board_write_refused_as_not_ready_keeps_its_kind_and_restores_the_schematic` |
| N7 | The gates agree: another board listed wins over a command line naming this one when the endpoint's process is that process or unknown; a known other endpoint does not clear a young process | `the_three_saved_file_gates_agree` |
| N8 | An `independent` batch whose failure nobody is blamed for (a route raised another net's unconnected count, e.g. cut a pour) trials each route alone before refusing all; the culprit is named | `a_route_that_cuts_another_nets_pour_is_named_and_the_rest_is_kept` (kicad-cli; fails without the fix: "A + C") |
| N9 | Test stand-ins named `pcbnew`/`kicad` are killed by a Drop guard (`StandIn`), so a failing assertion cannot leave a process every owner check takes for a running pcbnew | `a_stand_in_kicad_process_ends_when_its_test_panics` |
| N10 | `build.rs` watches only existing git paths (a missing worktree-local ref path re-ran it and recompiled `konnect-core` on every build) and makes `CARGO_TARGET_DIR` / `CARGO_BUILD_TARGET_DIR` part of the fingerprint (a clone built into this target dir left its own `.git` paths, and builds here reported its commit) | `reviews/pass33-finalfix-artefacts/n10/run.log`: two clones sharing a target dir, old script reports the other clone's commit, new one its own |
| N5 | Biting tests for the fix round's surviving mutations: M3C `a_via_grid_link_inside_an_exposed_pad_is_not_an_off_centre_stub`; M2C `a_refused_pair_half_takes_its_partner_and_the_good_route_is_kept`; L1A `edits_that_do_not_improve_their_net_are_dropped_before_the_drc_trial`; L1B `an_alternative_that_does_not_improve_its_net_is_dropped_after_the_drc_trial`; L2 `a_live_tidy_whose_edits_share_a_tail_deletes_it_once`; R3 `a_kicad_that_refuses_at_the_write_check_blocks_the_saved_file_write`; R1's sibling `the_offline_export_refuses_while_kicad_lists_no_document`; M1A–D and M2B by the module chain and the pour-cut test | `reviews/pass33-finalfix-artefacts/tests/mutations.txt` |

**Per-net connectivity in every gate (final-check follow-up):** `route_path`'s single-route trial (`RouteTrial::passes`), its live commit gate, the fan-out gate and `tidy_routes`' live gate refused only a higher *total* of unconnected items, so a change that completed one net and cut another net's pour passed. They now refuse any net with more unconnected items than before (and still a higher total, for items KiCad names no net in), naming the nets (`nets_with_more_unconnected`). The SES import's verdict was already per net; `apply_pin_swaps` runs no DRC gate. Tests: `a_single_route_that_cuts_another_nets_pour_is_refused` (kicad-cli; fails at 4f1b277), `route_paths_live_gate_refuses_a_net_that_opens_while_another_closes`, `tidy_routes_live_gate_refuses_a_net_that_opens_while_another_closes`, `a_net_that_opens_is_seen_when_another_closes` (now also `unconnected_regression`).

## Pass 34: placement, fan-out and pre-check advice

**Problems:** `reviews/board-run-2026-11-27.md` §3 N3, N4, N5, N6, N7 and N9, and the Pass 32 final check's N1, L-b, L-c, L-d and L-e (`reviews/pass32-opus-review.md`).
- **Branch:** `tier3-pass34` in `Konnect-p34`, from `safe-writes` f4068cc. Pass 33 (restore, routing, route quality, tidy) runs at the same time in `Konnect-live`.
- **Baseline:** every item was reproduced on f4068cc first, with the f4068cc binary on copies of the module's 2026-11-27 checkpoints and on synthetic boards.
- **Design note:** `reviews/pass34-design.md`.
- **Report:** `reviews/pass34-report.md`, with the baseline table and the live results.

**Research (doc DB):**
- `jlcpcb-pcb-capabilities-2026-11-28` (re-fetched): "Via Hole-to-Hole Spacing 0.2mm", "Pad Hole-to-Hole Spacing 0.45mm", "NPTH to Track 0.2mm". The page gives no via-to-pad-hole figure.
- `jlcpcb-qa-545-npth-to-pth` and `jlcpcb-qa-693-via-hole-to-pad`: the questions only. The answers are rendered by JavaScript and are not in the pages.
- `wikipedia-minimum-spanning-tree` (unique only for distinct weights) and `wikipedia-kruskal-algorithm`: with equal weights, the tie-break decides the tree.
- Reused: `arxiv-2407-00009-parallel-fpga-routing-pathfinder` (net-order dependence) and `arxiv-2611-02304-global-routing-rrr-history`.
- Not stored: the Eurocircuits drilled-holes guidelines (the page is rendered by JavaScript).

### What changed

| Item | Change |
|---|---|
| #1 (N3) advice from geometry only | **Cause (measured):** not the pre-check but `fanout_to_plane`. It is greedy in pad order, and that order is a stable sort on (large, device, rest), so KiCad's item order breaks ties. On the module's `before-autoroute` copy, an item shuffle alone moves up to 11 of 65 vias; fresh KIIDs alone move none. The transcript's runs 12 and 13 made identical calls, but their pre-checks saw different copper (`existing_track_mm` 149.06 vs 149.674).<br>**Fix:** new `tools/canonical.rs`. `canonical_board` orders footprints by reference, and every other item and every pad by its text without `uuid`/`tstamp`. `fanout_to_plane` (live and saved), `plan_tie_placement`, `check_routability`, `suggest_pin_swaps` and `apply_pin_swaps` read through it. Spanning trees break equal lengths by coordinates. The pre-check orders its airwires (`canonical_airwires`) |
| #2 (N4, L-e) tiebreak | The `tiebreak` is set only on `tight`. The ladder:<ol><li>the lone group (`kind: "neighbours"`), with `rip_up: {tool: rip_up_nets, args}` and `steps`;</li><li>else the plain group (`kind: "plain"`), less the nets a plain pass already left open;</li><li>else none, with `tiebreak_exhausted: {nets, tried, why, next}` and a `route_by_hand` action.</li></ol>Each pre-check logs `groups_offered` (`plain:<net>`, `neighbours:<net>`). An import since then that had those nets in its job and left them open adds them to `groups_tried`. That set is carried on forward steps only; a rewind or a stale log starts afresh |
| #3 (N6, L-b) lone-net advice | Every net a reroute left open gets one decision:<ul><li>a pair or USB net: `route_by_hand` (`why: pair`);</li><li>a supply net (supply-like name, or intent role `power`): the new `route_power_by_hand`, with `width_mm` and a `neck_down` hint where an end pad is narrower;</li><li>locked copper an import routed (so `lock_routing` locked it): ripped with its neighbours (`rip_up_args.include_locked`);</li><li>a locked hand route: `route_by_hand` (`hand_route_locked`);</li><li>a group already tried: `route_by_hand` (`neighbours_tried`);</li><li>otherwise: `route_by_hand` (`no_neighbour_no_fence`).</li></ul>A net whose airwire ends on partial copper uses its net's two parts as the neighbours' parts |
| #4 (N5) via room before the pours | When no pour exists, `ViaRoom::new` falls back to the intent's role `plane` nets, by plane_status's rule (coverage *or* role). Each gets a virtual filled zone over the outline box, on its `plane_layers`, else the intent's, else every inner layer. `via_room.planes` says which were used |
| #5 (N7) corridors | `plan_tie_placement` takes `reserved_routes` in route_path's `routes` shape.<ul><li>A path that names a pad of a part this plan places is skipped (`reserved.skipped`).</li><li>The kept segments, and every track and via already on the board, keep `clearance` from planned pads of other nets on their layer.</li><li>The notes gain `places_refused_for_copper`.</li></ul> |
| #6 (N9) hole to hole | **JLCPCB fab rules:** `pad hole to pad hole` 0.45 mm and the new `via hole to pad hole` 0.45 mm (default D-6) replace "hole to hole, different/same nets", whose `A.Type == 'pad'` condition also held vias.<br>**Fan-out:**<ul><li>It reads the board's via-to-pad hole minimum (`hole_rules_for_board`) from every `.kicad_dru` `hole_to_hole` rule whose condition can match (via, pad), at any severity (`condition_can_match`), and from the project's `min_hole_to_hole`.</li><li>It refuses via sites closer than that to a drilled pad, plated or NPTH (`Obstacle::Hole`, `PadInfo.drill`).</li><li>The tie planner's via room uses the same gap.</li><li>`settings.pad_hole_to_hole_mm` reports it.</li></ul> |
| #7 N1 | `stretched` is set only when tie-meeting places were checked and the via room refused all of them; the note says "none of the N best of M". Otherwise the result is `not_met`, with `crowded_by` and the summary `ties_not_met`. `meets` uses the passes' 1e-9 tolerance |
| #7 L-d | `move_part_to.rip_up_args.args.board` is set. `then: delete_vias` stays only for vias `walk_from_footprint` would not take (run on the board text, `records_from_tree`); otherwise `then` is null, with `then_note` |
| #7 L-c | Tests for the kept-pad check, scope parity, the cap branch (`joint_full_cover_capped`), the share note, and the import event's still-open set (`import_still_open`, now a pure function) |
| Also | `pass32_tests` is `#[cfg(test)]` again: it was being compiled into the server |

### Tests

New tests are in `tools/pass34_tests.rs`, which goes through `tools/call` wherever a tool is involved, and in `canonical.rs`, `fanout.rs` and `pcb_routing.rs`.

- **#1:**
  - the canonical plan is identical for 5 seeded shuffles with fresh KIIDs;
  - the raw-order plan differs, so the test detects the fault;
  - two copies of one board give identical fan-out, pre-check and `rip_up_state` through the served tools.
- **#2:**
  - a served chain follows the tiebreak through imports that route nothing: plain, then neighbours, then stop, never the same tiebreak twice;
  - the neighbours tiebreak carries its rip-up.
- **#3:**
  - one action per open net, by category, and no tiebreak on `fine`;
  - chained: following `route_power_by_hand` and `route_by_hand` closes those nets.
- **#4:**
  - unit: the plan is the same as on the poured board, the check binds, and with no role nothing is checked;
  - served;
  - module chain: plan before the pours, pour, fan out: no `no_site`, and the plane nets agree.
- **#5:**
  - with the trunk reserved, no planned pad of another net comes within 0.2 mm of the module trunk; without the reservation, one does;
  - served: schema, refusals and skipped paths.
- **#6:**
  - the NPTH gap, 0.45 vs 0.2 mm;
  - rules read by object type;
  - the served settings;
  - the kicad-cli DRC oracle (`--ignored`) fires on the new `via hole to pad hole` and passes its near-miss.
- **#7:**
  - N1: not_met vs stretched, and the counted note;
  - L-c1 fails with the kept-pad check removed (`MUT_LC1`);
  - L-c2 to L-c5;
  - L-d: unit and served.
- **Cross-tool chain:** tie planner (no pours, trunk reserved, hole gap) → pour → fan-out → pre-check. All ties are met, the trunk is clear, and there is no `no_site` and no open plane pad. The plane nets are the same in every tool.
- **Changed:** Pass 32's D3 test now runs on a board where the via room must win. At 0.38 mm no place met its tie at all, so the old test was itself the N1 case.
- **Counts:** in `reviews/pass34-report.md`.

### Known limits

- **Canonical order:** KiCad's own DRC ratsnest (the pre-check's airwires) is still KiCad's choice among equal-length edges; only the order in which the pre-check reads it is canonical. On the module copies the airwire set did not change with item order.
- **Virtual planes:** they cover the outline's box on every plane layer the intent names. With both nets on In1/In2, each net's via reaches "its" plane anywhere. Keep-outs still apply. Re-run after pouring to check against the real fill.
- **Corridors:** a path that names a part this plan places is skipped, not followed. A THT pad is checked against a corridor only on the part's layer.
- **Hole gap:** one gap (the largest rule that can match via/pad) applies to every drilled pad. Rule conditions on nets or layers are taken as possibly true.
- **Tiebreak memory:** it needs the route log, and a rewind (`restore_checkpoint`) or a stale log resets it, by design.

### Pass 34 review fixes (Opus review `reviews/pass34-opus-review.md`, conditional go; agreed decisions `reviews/decisions-2026-11-28/agreed.md` rows 1, 2, 3, 5)

Each review test (R1–R4, R6, R7) and Fable's D1/D2 failed on 3dd0714 (`reviews/pass34-artefacts/tests/review34-before-fix.log`) and is kept in `tools/review34_tests.rs`.

| Finding | Fix |
|---|---|
| **M1, M2** (D-7, agreed row 2) | New `routability/ladder.rs`. **A rung** is one job: kind, group and rip set. **Memory:** pre-checks log the rungs they offer (`Event.rungs_offered`, each with its **basis**: the copper and pad places of the group's nets, plus the rip set's for `neighbours`) and the bases they see (`Event.rung_bases`). The memory is derived from the whole route log at every pre-check, so a rewind or a stale log keeps it.<ul><li>**Tried:** the first import after the offer had the group's nets in its job and left them open. When the rip set had copper, there must first be a logged rip-up of that set (M3).</li><li>**Held:** while the board matches the rung's start or end basis, so it survives restores, repeated checks and unrelated edits. **Released**, with the reason in `rip_up_state.ladder.released`, when the basis changes.</li><li>**Not run yet:** an offered rung stays offered. One whose rip-up is done is `in_progress`, with `steps_remaining`.</li><li>**`tiebreak_exhausted`:** only when the plain rung and every neighbours rung that applies have tried records, all listed in `tried`.</li><li>Each rung runs once per basis; there is no plain retry.</li></ul> |
| **M3** | <ul><li>**(a)** One `route_with_neighbours` row per group. `include_locked` comes from every net of its rip set, so a locked neighbour that an import routed is ripped (R1).</li><li>**(b)** A lock counts as `lock_routing`'s only for a net that an import still in effect routed (an import a restore undid does not count; Pass 33's `before_sha256` reading, `ladder::imports_in_effect`). In addition, either the import's before-import checkpoint had no locked copper on that net, or, without a checkpoint, the import completed the net. A hand route is never ripped (R2).</li></ul> |
| **M4** (agreed row 5) | `neck_down` never goes below the governing minimum: the net's `.kicad_dru` width rule, or the board's track minimum. When the pad is narrower, the row says `possible: false` and names the two remedies: the pin's real current in the intent with its source, or a cited custom neck rule. The pin-current piece is backlogged |
| **D-8, L1, L2** (agreed row 3) | <ul><li>**Width**, as `route_path` resolves it: path, route, top-level (`{width, routes}`), then net class.</li><li>**Clearance:** max(planner, net rule, the part's solder-mask expansion), checked on every copper layer the part has pads on.</li><li>**Legs:** only legs that touch a moving pad are dropped, with no re-anchoring.</li><li>**Reply:** `reserved.check` names the `route_path` dry run (batch, `independent: true` after Pass 33).</li><li>**Refusals:** `places_refused_for_copper.blocking` counts the blocking nets by kind and lock state.</li></ul> |
| **L3** | Each role-plane net gets a virtual plane only on its own `plane_layers`. Without them, it gets one free inner plane layer, ground-like nets first, and the note says this is assumed. A partial pour gets a virtual plane for the missing net. `ViaRoom::why_none` gives the right reason (for example, a 2-layer board has no inner layer) |
| **L4** | `lone_not_shown` names the open nets past the 6-net / 8-airwire cap. The cap is stated in the description and in the recommendation |
| **L5** | `hole_rules_for_board` follows KiCad's order: the last matching rule governs (`kicad-10-doc-pcbnew-advanced`). Board Setup applies only where no rule matches; kicad-cli check in `reviews/pass34-artefacts/fix/l5-kicad-precedence.txt`. A later conditional rule may govern some pads; the gap then takes the larger, and `from` says so (`condition_decided`) |
| **L6** | `plan_with_judge` (the fan-out handler's own call) plans on the canonical tree, and its unit test guards that. The cross-tool chain runs through the served tools |
| **Row 1 note** | D-6 stays at 0.45 mm. `apply_fab_rules.board_setup_minimums` reports, per item pair, the rule KiCad applies or the Board Setup value where no rule matches, and when a lower rule value is enforced instead |
| Also | When a lone net merges into an existing group row, its plane-via fence check still runs |

**Not changed:**
- The boards' `build.py` still follows `rip_up_nets` rather than `rip_up_args`. `boards/` is out of scope; the switch is for the next board run.
- The import writer does not record `before_sha256`; Pass 33 adds it. The reader here uses it when present.

### Pass 34 final-check fix round (final check `reviews/pass34-opus-review.md` § Final check 2026-12-01, findings N1–N5 and the necks test)

The checker's ladder chains f1–f6 are kept in `tools/final34_tests.rs`, with the fix round's tests. f1, f2, f4, f5 and f6 failed on 5d83c4e.

| Finding | Fix |
|---|---|
| **N1** (Medium; agreed row 2 point 3) | <ul><li>**End basis where it is known:** `apply_specctra_ses` records, in the import event, every offered rung's basis on the board it left (`Event.rung_end_bases`, `ladder::import_end_bases`). Before, the end basis came only from a later pre-check with the import's exact hash. So a rung released itself at the first pre-check after its own import, and under build.py's import → `refill_zones` → pre-check it was never found.</li><li>**What the basis hashes:** the copper the router places (tracks, arcs, vias) and the pads' places, not zone fills. A refill between the import and the pre-check leaves it unchanged.</li><li>**The ladder's own later rungs:** a record that held where a later rung started still holds on the board that rung's import left. Otherwise two rungs sharing nets release each other in turn, and with run-to-run router variation the ladder never stops (f6).</li><li>An import logged without end bases (older logs) falls back to the first pre-check with its hash.</li></ul> |
| **N2** (Low) | A record keeps every start and end basis of every run. A re-offer half way (a pre-check after the rung's rip-up) no longer replaces the run's start basis. While a step is half way, the step's own rip-up releases no record. A repeated pre-check after the rip-up stays `in_progress` |
| **N3** (Low) | `condition_decided` parses with KiCad 10.0.8's grammar (`common/libeval_compiler/grammar.lemon`, docdb `kicad-10-0-8-libeval-grammar-lemon`; Lemon's precedence, `sqlite-lemon-parser-generator-doc`).<ul><li>**`\|\|` binds tighter than `&&`.** Comparisons are non-associative, `!` binds above comparisons, parentheses group.</li><li>Three-valued: item-type terms are decided (case-insensitive, `VALUE::EqualTo`). Nets, layers, functions, wildcards and anything unreadable are undecided, never guessed.</li><li>kicad-cli is the oracle: 18 variants (`n3_the_hole_gap_reader_agrees_with_kicad_on_every_oracle_variant`, and `drc_oracle_hole_gap_conditions_follow_kicads_precedence` with kicad-cli).</li><li>`apply_fab_rules.board_setup_minimums` names, per pair, the later rules Konnect cannot decide (`undecided_rules`).</li></ul> |
| **N4** (Low) | `previous_state.ladder` is read when the board has no route log at all. Its `tried` (with the `bases` each reply record now carries) is kept and judged on the board. Its new `offered` (the rungs that call offered, with their basis) counts as run when its nets are still open, since `previous_state` is passed after following the advice (`rerouted: false` says otherwise). With a log, the log is the record |
| **N5** (Low) | Tests for the six fixes no test caught: the end basis (the chains), "exhausted only on positive records" (now `ladder::Memory::exhausted`), one row per group, D-8 clearance (net rule and mask), D-8 pad layers (plated holes), `lone_not_shown` |
| **Necks test** | `the_module_board_runs_session_shows_its_necks` reads a fixture copy of the f443ecc module job (`tests/fixtures/module_20261125_job.*`, from the kicad repository at 05500b3; byte-identical to the fixture Pass 33 adds under the same name), not `boards/` |

**Re-check fixes (re-check `reviews/pass34-opus-review.md` § Re-check 2026-12-01; tests in `tools/recheck34_tests.rs`):**
- **RN1:** an earlier tried record is carried through a later rung's run only for the step's own changes. Every logged event between the offer and the import must be a pre-check, the step's own rip-up of its offered rip sets, or `refill_zones` / `save_project` / `checkpoint_board`. In addition, on the board just before the import, the rung's basis without the rip sets' copper (pads of every net kept) must equal its value at the offer (new `precheck.rung_kept_bases`, `import.rung_before_bases`). A hand route, a moved part or a pin swap made while the step runs, logged or not, releases the record.
- **RN2:** without a route log, `previous_state.ladder.offered` counts as run only with `rerouted: true`. An unchanged echo means nothing ran.
- **RN3 (re-check 2):** inside a step, the rip nets' copper may only shrink. On the board before the import, each rip net's copper items must be a subset of those at the offer (`rip_copper` on pre-check and import events), so a hand edit on a rip net no longer passes.
- **RN4 (re-check 2):** `run_drc`, `lock_routing` and the rules and intent writers are step-neutral; the before-board guard checks geometry.


## Pass 35: seeded routing order and the whole-board resample

**Problem:** the 2026-12-03 Ethernet rebuild (`reviews/pass35-inputs/eth-rebuild-20261203.log`) left /PROBE_RST and /PROBE_SWDIO open, and the tiebreak ladder could not help. Freerouting 2.3.0 is deterministic per job text, and since Pass 33 every export of one board state is the same canonical text. So every rung repeats one routing and `tiebreak_exhausted` follows.
- **Branch:** `tier3-pass35` in `Konnect-p35`, from `safe-writes` e392e53.
- **Design brief:** `reviews/pass35-design.md`.
- **Report:** `reviews/pass35-report.md`, with the per-seed tables, the chained-test transcripts and the final live run.

**Research (doc DB):**
- `freerouting-2-3-0-batchautorouter-java` lines 476–483 (reused): the airline sort of the autoroute items is commented out. Items are routed in board item order, which is the DSN's listing order.
- `openroad-drt-readme`: `-or_seed` "Random seed for the order of nets to reroute"; `-or_k` "Number of swaps is k * sizeof(rerouteNets)". Also `openroad-drt-flexdr-maze-cpp` lines 1573–1617 (`mazeIterInit_sortRerouteNets`, mt19937 adjacent swaps; reused). Seeding the order is a standard knob.
- `arxiv-2412-21035-ml-net-ordering-global-routing`, plus reused `arxiv-2407-00009-parallel-fpga-routing-pathfinder` and `arxiv-2611-02304-global-routing-rrr-history`: sequential routers depend on net order.
- `arxiv-1212-4287-las-vegas-parallel-speedup`, `arxiv-2304-11017-universal-restarts` and `arxiv-2506-19016-motion-planning-restarts`: Luby, Sinclair and Zuckerman's fixed-cutoff restarts. K independent samples with per-sample success p all fail with probability (1−p)^K.
- **Not stored:** the Luby et al. paper itself and the DAC 1987 net-ordering papers (proxy 403).

### What changed

| Item | Change |
|---|---|
| `export_specctra_dsn.order_seed` | **What it does:** optional, integer 0..2³²−1, default 0. Seed 0 is the canonical job, byte for byte as on e392e53: the seed-0 export of the eth before-autoroute board equals the 2026-12-03 board-run DSN except KiCad's temporary file name on line 1.<br>**What a seed permutes** (`specctra::native::seeded_dsn`, SplitMix64 with Fisher–Yates): the order of the placement's components, of the places within each component, of the pins within each image, and of the fixed wiring. Geometry, rules, nets, classes, padstacks and the image list stay as they are.<br>**What it leaves alone:** the network, because permuting nets, net pins or classes did not change Freerouting's result in 9 of 9 runs (offline experiment in the report).<br>**Where the seed is echoed:** in the reply, in the manifest (`order_seed`, only when non-zero) and in the route log's new `export` event. That event carries the job's scope, nets and seed, the board state read (`exported_sha256`) and the DSN's hash (`job_sha256`).<br>**Repeats:** exporting the same board state, scope, nets and seed again adds `repeated_job` to the reply. |
| `apply_specctra_ses` | **Import event:** it carries the job's `order_seed` and `job` scope (`group` / `board`).<br>**Reply:** gains `job: {scope, order_seed}` and `still_open`, which lists every job net still open, including nets the session had no wire for. `next_step` names them.<br>**Fixed:** on the eth seed-0 import the reply said only "refill zones", while the route log recorded both probe nets as open. |
| Ladder records | A rung record (`RungRecord.order_seed`, the `|seed=N` key) is tried only by an import of a job with the same seed. A seeded run never stands for the canonical rung or for another seed.<br>`previous_state.ladder` rows (`tried`, `offered`, `offered_not_run`) carry `order_seed`, and the schema now takes it. |
| Whole-board resample | **When it is offered:** after every canonical rung was run and nets stay open on a board that descends from a whole-board import (`job: board`, with a before-import checkpoint whose text hashes to that import's `before_sha256`). The tiebreak is then `kind: "resample"`: `restore_args.checkpoint`, then `lock_routing`, then `export_args.order_seed` (the smallest seed not yet sampled from that start), `route_args.max_passes` 40 and `import_args.accept` `per_net`.<br>**What it shows:** `steps`, `samples` (seed and open nets of every sample from that start), `cap` and `resamples_left_after_this`. A pre-check between the restore and the export keeps the resample `in_progress` with the same seed.<br>**Stopping:** `tiebreak_exhausted` comes only after `RESAMPLE_CAP` resamples. It names `order_seeds_tried` and the samples, and its `resample` block says why no further resample is offered (cap reached, no checkpoint, or no whole-board pass) and which sample was best.<br>**Kept:** RN1–RN4 are unchanged, and resample records are kept out of the rung bases. |
| Resample rounds and other stops (final live run) | **What the live run on b6ba424 found:** after the resample (seed 1) left /ETH_MDIO and /SWCLK open, the pre-check compared the sample with the round before it. It advised `undo_last_round`, which restored the unrouted start, then `stop_rip_up`.<br>**Fix 1, a resample is a sample:** a round that is the resample the last check offered (`BoardResample.just_sampled`) sets neither `worse` nor `grouped_failed`.<br>**Fix 2, more places to offer it:** the resample is also offered when the board stopped otherwise with every open net covered by a tried canonical rung. That covers a rip-up round that was undone (stalled, as on the e392e53 board run) and a `fine` verdict (`route_by_hand` `neighbours_tried`). It is never offered while a round is to be undone or the grouped pass's own fallback applies.<br>**What callers see while it is offered:** `stop_rip_up`, `route_by_hand`, `route_power_by_hand`, `route_with_neighbours` and `lane_fenced_by_plane_vias` carry `fallback_for`, and the recommendation leads with the resample.<br>**Fix 3, no repeated job through a rip-up:** `route_with_neighbours` is no longer offered when its rip-up would rebuild the start of a grouped pass of the same group that already ran (`ladder::basis_after_rip`). The net goes to `route_by_hand` `neighbours_tried`. The follower test found this: ripping /P after a plain pass had routed it exported the plain rung's job again. |
| `RESAMPLE_CAP` = 6 | Measured (report): on eth, seeds 1–10 complete every net in 4 of 10 runs. With p = 0.4, the smallest K with 0.6^K ≤ 0.05 is 6. A judgement on 10 samples per board, listed as an open question. |
| Route log | **New kinds:** `export`, which only reads the board (`reads_only`: it neither explains a later hand edit nor counts as a step), and `sample_history`, which keeps whole-board samples (start, seed, open nets) after they leave the window (last 100).<br>**Window:** 200 events (was 50). Export events and resample cycles filled 50, and the ladder forgot a rung it had run (caught by the chained test). |

### Tests

New tests:
- in `tools/pass35_tests.rs`;
- in `specctra/native.rs` (`seeded_dsn` and the seeded round trip);
- in `tools/pcb_export.rs` (`export_log_tests`);
- in `tools/pcb_routing.rs` (`import_reply_tests`).

- **Requirement 1:**
  - seed 0 is the canonical text;
  - a seed permutes only the four sections: same words, it parses, and structure, parser and network are byte-identical;
  - every permuted section moves under some seed;
  - the seed stream is pinned;
  - a seeded manifest imports a session exactly as the canonical one does (seeds 1, 7 and 4·10⁹);
  - served with KiCad's exporter (`--ignored`): no seed and seed 0 give one job, a seed gives its permutation, deterministic, logged and repeat-flagged.
- **Requirement 3:**
  - a run with seed s does not mark seed t tried;
  - pre-Pass-35 imports count as seed 0;
  - `previous_state` keeps seeds (unit and served, without a route log);
  - `board_resample` covers start, samples, checkpoint hash, next seed, a hand edit (another start) and in-progress;
  - samples outlive the log window;
  - export events read only.
- **Requirement 4, chained:** `pass35_tests::follow` follows the served tiebreak through grouped rungs and resamples, with export, route, import and restore simulated by the events the tools log. `pass35_tests::follow_all` follows the whole advice as the live driver does: `undo_last_round`, then rip-ups not marked as fallback, then the tiebreak. It checks every offered rip-up-and-route against the jobs already exported, in two scenarios: the live run, and the e392e53 board run.
  - It asserts that no job is exported twice (same board state, scope, nets and seed) and that no rung is offered again on a basis it ran on.
  - With a router that never closes, it stops at the cap with `order_seeds_tried` 0..6 and a `route_by_hand` action.
  - With a pre-check after each restore, the resample stays in progress.
  - When seed 2 closes the nets, it stops there.
- **Mutations** (`reviews/pass35-artefacts/tests/mutate.log`): 15 of 15 caught. Besides the nine below, the mutations covered: a resample round counted as worse; resample only on a done tight ladder; the same-job rule off; no fallback marking; a route-log window of 50; and the previous_state schema without `order_seed`. The first nine:
  - seed check in `ran_and_left_open` removed;
  - `next_seed` always 1;
  - cap `<=`;
  - wiring not permuted;
  - export not read-only;
  - import reply rows only;
  - `repeated_job` without the seed;
  - checkpoint hash not verified;
  - manifest without the seed.
- **Counts:** in `reviews/pass35-report.md`.

### Known limits

- **Resampling discards later work:** a resample starts again from the whole-board pass's before-import checkpoint, so grouped rungs run after that pass are discarded. The best sample is replayed by exporting its seed again from that start.
- **Grouped rungs are not resampled:** on the eth seed-0 board, a grouped export of the two probe nets with seeds 0–8 routed one of the two nets in 3 of 9 runs and both in none (Freerouting's SES, not imported). The data does not support offering seeded grouped rungs yet (open question).
- **The cap rests on 10 samples per board.** The module (canonical job complete) never reaches the resample. Its seeds 1–10 still vary in quality: defect score 27–45, vias 20–26, tracks 136–172.
- **`max_passes` 40** is the whole-board pass's setting in `boards/*/build.py`. It was not varied.
- **Grouped jobs after a live import are not one canonical text.** The final live run exported the plain rung from the same board state twice, and the two jobs differ: KiCad's exporter chains and lists the other nets' copper (keep-outs in the structure) in its item order, which follows the new items' KIIDs. In one run the plain rung routed /PROBE_RST; in the other it routed nothing. `canonical_dsn` (Pass 33) leaves the structure in KiCad's order. Fixing it changes grouped jobs, which this pass must keep byte-identical; it is listed as an open question in the report.

### Pass 35 review fixes (Opus review `reviews/pass35-opus-review.md`, conditional go)

| Finding | Fix |
|---|---|
| M1: while the resample was the tiebreak, the recommendation began "Stop ripping up … route by hand"; after the resample's restore the pre-check reported a `stop_rip_up` of 32 nets "tried and undone" | **Recommendation:** `actions_first` leaves the stop sentence out while the resample is the tiebreak; the `stop_rip_up` row stays, with `fallback_for`.<br>**Restore:** `route_log::rewound` stops the undone calls at a whole-board import from the state the board is back at: that import is a sample of the pass, not a rip-up round, so neither its nets nor the calls after it are `tried` from this state. |
| M2: canonical rung records carried across whole-board samples, so a later sample got no grouped rungs | **Sample:** a tried record belongs to the whole-board sample it ran on (`ladder::sample_of`: start and seed of the last whole-board import in effect).<br>**Same job on another sample:** it holds there only when the rest of the job is the same (`ladder::rest_basis`, every other net's copper and pads, recorded by each import per offered rung as `rung_rest_bases`). Otherwise the rung is another job and runs again.<br>**Unchanged:** within a sample, unrelated edits keep a record (RN1–RN4).<br>**Also:** a whole-board import is never a rung's run (a plain rung offered before the whole-board pass was read as tried by it). |
| M3: the reviewer's live eth chain ended `fine` with /ETH_MDIO open, nothing in `needs_action` and 5 resamples unused | **Resample:** it is next whenever nets stay open and no grouped step is left (no canonical rung, rip-up round or `route_with_neighbours`), not only when a held rung covers every open net.<br>**Fine with open nets:** with no resample to offer, a `fine` reply after a reroute with open nets and nothing else names a grouped pass of them instead of "autoroute".<br>**Not done (deferred, the user decides):** canonical grouped jobs. Grouped exports stay byte-identical to e392e53. |
| L1: back at a sampled start with no offer pending, nothing named the next seed | `board_resample` returns the next unused seed in progress (`at_start`). At the cap nothing is in progress and the recommendation names the best sample to replay. |
| L2: the `order_seed` description named nets, classes and pins | Corrected. |
| L3, L4, L5: mutations that survived | **Tests:** the seeded job text pinned by hash (`the_seeded_job_text_is_pinned`); samples read past the log window; the best sample; `resamples_left_after_this` in the follower; the followers flag a resample beside `undo_last_round` and open nets with nothing to do; the import event built by `import_event` and tested. |
| L6: the first export was logged only once a route log existed | An export starts the route log. |

**Tests:** in `tools/pass35_tests.rs`:
- `while_the_resample_is_the_tiebreak_the_advice_leads_with_it` (M1);
- `a_rung_tried_on_one_whole_board_sample_is_new_on_another` (the reviewer's `review_r2`) and `a_rung_whose_job_is_the_same_on_another_sample_is_not_run_again` (M2);
- `open_nets_with_no_grouped_step_left_get_the_resample` and, for the grouped-only flow, `open_nets_with_no_sample_to_resample_get_a_grouped_pass` (M3);
- `a_whole_board_import_is_not_a_run_of_a_rung_offered_before_it` (M2 follow-up);
- `back_at_a_sampled_start_the_advice_names_the_next_seed` (`review_r8`) and `back_at_a_start_with_the_cap_used_the_advice_names_the_best_sample` (L1);
- `the_best_sample_left_the_fewest_nets_open`, `the_resample_reads_samples_past_the_log_window` (L3);
- the reviewer's `review_r1`, `r4` and `r7` as regression tests.

Also `the_seeded_job_text_is_pinned` (native), `the_import_event_carries_the_jobs_seed_and_scope` (pcb_routing) and the L6 case in `export_log_tests`. Mutation and live-run counts: `reviews/pass35-report.md` § Fix round.

**Known limit (M3, what holds across runs):** the eth chain is still not one path. Grouped jobs after a live import are not one text per board state (KiCad's keep-out order), so a rung can route a net in one run and nothing in another. What holds in every run: no job is exported twice, the resample count stays within the cap, and the advice never ends with open nets and nothing to do while resamples are left. Whether the nets close depends on the samples.

## Pass 36: truthful renders (3D-model fit, real LCSC models, overlay and 3D renders)

**Problem:** a render showed whatever 3D model a footprint named, wherever its offset put it. Stand-in models (a GCT USB-C model under the HRO name, a C&K switch under the XKB name, a 2.5 mm-pad QFN under the LAN8742A) looked like the real parts, and a wrong offset (the HR911105A at (0, 0, 0) instead of (4.445, −6.555, 0)) was found only by eye (WORKFLOW §3.4, §4).
- **Branch:** `tier3-pass36` in `Konnect-p36`, from `safe-writes` 30699d3.
- **Design brief:** `reviews/pass36-design.md`.
- **Report:** `reviews/pass36-report.md`, with the fit tables of both boards, the fetched models and their provenance, and the before/after renders.

**Research (doc DB):**
- `kicad-10-0-8-render-3d-opengl` and `kicad-10-0-8-render-3d-raytrace-base` (`load3DModels`): the model transform `T(pos)·Rz(orient)·[flip: Ry(π)·Rz(π)]·T(offset)·Rz(−rz)·Ry(−ry)·Rx(−rx)·S`, offset in mm. `kicad-10-0-8-pcb-io-kicad-sexpr-parser` (reused): `(rotate)` is stored as written, legacy `(at)` is inches.
- `klc-f5-2-fab-layer` (fab outline = nominal body) and `klc-f5-3-courtyard` (encloses body and lands, 0.05 mm line): the outline thresholds.
- `easyeda-c12074-component` (reused), `easyeda-c165948-component`, `easyeda-c318884-component`, `easyeda-c621425-component`: the EasyEDA record (`packageDetail.dataStr.shape`: `SVGNODE` with `c_etype` `outline3D`, `uuid`, `c_rotation`; `PAD` primitives in 10-mil units). `lcsc-hr911105a-step` (reused): EasyEDA's STEP for C12074 is byte-identical to `libs/3dmodels`' HR911105A model.
- `lcsc-c165948-step-provenance`, `lcsc-c318884-step-provenance`, `lcsc-c621425-step-provenance`: the sidecars of the three fetched models.
- **Not stored:** klc.kicad.org itself (proxy 403; the KLC repo's text was stored instead).

### What changed

| Item | Change |
|---|---|
| `model3d::step` (new) | A minimal ISO 10303-21 reader: entities, units per representation context (SI prefixes, conversion-based units), B-rep faces and edges (lines, circles and ellipses sampled between their vertices, splines by their vertices with a note), planar face normals, and assembly placement through `(SHAPE_)REPRESENTATION_RELATIONSHIP` with `ITEM_DEFINED_TRANSFORMATION`, `MAPPED_ITEM`. AP203/AP214/AP242 files that KiCad's libraries and EasyEDA serve are read; a file with no faces is refused. Why not a crate: in the module doc. |
| `model3d::fit` (new) | **Contacts:** through pins are the connected edge geometry below the seating plane (z < −0.05 mm); surface contacts are horizontal faces at the seat level (lowest horizontal face at z ≥ −0.05 mm). A surface contact over two or more pad sites is a package underside: pins not checkable (`body_only`, e.g. crystal boxes, the Raytac module).<br>**Matching:** through pins to drilled pads, surface contacts to SMD copper, a contact counts only inside its pad's hole or copper; stacked pads (USB-C A1/B12) share their land's contact.<br>**Rules:** every numbered copper pad gets a contact; the model's footprint-plane box stays inside the courtyard (+0.05 mm); no side more than 0.5 mm inside the fab outline; an SMD-only part's lowest face within 0.1 mm of the board. Sources in `THRESHOLD_SOURCES`.<br>**Solver:** rotations 0/90/180/270, each with the shift that pairs a contact with a pad and the mean pad−contact refinement (through-hole pads only when the part has any); ties broken by EasyEDA's declared rotation, else reported as `ambiguous_rotations`. |
| `model3d::easyeda` (new) | Parses the component record: model uuid, `c_rotation`, pads. EasyEDA's z rotation is counter-clockwise (C621425: chamfer and pin 1 agree only so); the KiCad rotation it implies on a footprint turned `turn` from EasyEDA's (found by pad numbers) is `−(c_rotation_z + turn) mod 360`. Used only to break geometric ties. |
| `check_model_fit` (new, `pcb_export`) | Read-only, per footprint and visible model: path, resolution (`model_vars` → `${KIPRJMOD}` → environment → KiCad path settings → installed library), source from a `<model file>.provenance.json` sidecar (`library`/`project`/`fetched`/`stand_in`, sha256 checked; undeclared otherwise, never guessed from names), pins (matched, max/mean residual, worst five, unmatched pads and pins), body against fab and courtyard per side, reasons. Verdicts `missing`, `unreadable`, `fail`, `stand_in`, `unsupported`, `no_model`, `pass`, worst first; `truthful` = passes and not a stand-in; `next_step` names `fetch_lcsc_model` with the footprint's LCSC number. A `.wrl` is checked through the `.step` beside it. |
| `fetch_lcsc_model` (new, `pcb_export`) | LCSC number from `lcsc` or the footprint's LCSC field. Fetches the EasyEDA record and its STEP, proves the STEP readable, stores `<C#>.step`, `<C#>.step.provenance.json` (C#, uuid, URLs, date, sha256, attribution) and `<C#>.easyeda.json` in `models_dir` (default `<board folder>/3dmodels/lcsc`, written as `${KIPRJMOD}/…`); refuses a folder inside a KiCad 3D library. A copy whose sha256 matches its sidecar is used without the network. Solves the placement, then `dry_run` (default) or `apply`: live through IPC (`edit_footprint_3d_models_in`, one undo step) or the saved file (`write_atomic_if_unchanged`) when KiCad does not hold the board; only when the fit passes; checked again after. Refusals: `no_model`, `network_error`, `bad_response`, `bad_model`, `fit_failed`, `stale_board`, `readback_mismatch`. A second identical call is `unchanged`. |
| `render_board_png.overlay` | Courtyard, fab and Edge.Cuts drawn over the copper (back side dashed), reference labels in a stroke font (the rasteriser refuses `<text>`), up to 8 highlighted nets (tracks, arcs, vias, pads, zone fills; the rest dimmed), and `model_fit` colours (red = fails, missing or unreadable; orange = declared stand-in). `px_per_mm` and `region_mm` are unchanged; the reply's `overlay` holds the legend and the fit summary. |
| `render_board_3d` (new, `pcb_export`) | `kicad-cli pcb render` (works headless with Mesa) on a copy with `${KIPRJMOD}` pinned and `model_vars` passed as `--define-var`; side, rotate, zoom, perspective, quality. Every model is fit-checked first; `untruthful`: `flag` lists them, `hide` hides them in the copy, `refuse` renders nothing. |
| `kicad_user_path_vars` | Now `pub(crate)` (model path resolution). |

### Tests

New tests in `model3d/{step,fit,easyeda}.rs`, `tools/model_fit_tests.rs` and `tools/board_overlay.rs`, with a checked-in fixture (`crates/konnect-core/tests/fixtures/model3d/`: a 22 kB three-lead STEP drawn rotated 90° and offset (0.5, 0.25, 0) from its footprint, and its EasyEDA record).
- **Requirement 1:** the solver finds the fixture's rotation and offset on a front and a flipped back footprint; each rule fails alone (courtyard 0.1 mm over, 0.04 mm within tolerance; fab 0.6 mm inset; 0.3 mm float; wrong rotation); rows sort worst first; sidecars declare stand-ins and a changed sha256 is reported; paths resolve like KiCad (`${KIPRJMOD}`, `model_vars`, unset variables, `.wrl` → `.step`).
- **HR911105A known answer** (`hr911105a_known_answer`, uses this machine's `libs/3dmodels` STEP and KiCad's footprint, skipped where absent): rotation 0, offset within 0.01 mm of (4.445, −6.555, 0), pins 1–8 within 0.02 mm; the README placement passes; (0, 0, 0) fails.
- **Requirement 5, chained:** stand-in fails → dry run (board unchanged, sidecar written) → apply (saved file) → check passes, `fetched`, truthful → overlay has no red; a back-side footprint gets a model appended with the same rotation; a second fetch downloads nothing and changes nothing; `refresh` downloads again and changes nothing; a tampered cache is fetched again.
- **Refusals:** no model, network error, non-JSON answer, fit fails (board untouched; the dry run says `would_apply: false`), a library folder, a bad LCSC number, an unknown reference.
- **Network** (`lcsc_network_fetch_and_cache`, `--ignored`, `KONNECT_NET_TESTS=1`): C621425 fetched, uuid and sha256 checked, the second call cached.
- **Mutations and counts:** in `reviews/pass36-report.md`.

### Known limits

- **Pin geometry from B-rep edges and planar faces only.** Spline edges are read by their end points, so a pin drawn only with splines gives a coarser centre. `body_only` parts (one box over several pads) are checked by their outline only.
- **Four rotations.** A model needing a tilt (rx, ry) or a non-right-angle z rotation is not solved; it is evaluated as placed.
- **Symmetric parts:** a 4-pad tactile switch fits at 0° and 180° equally. Without an EasyEDA pad match, the tie is applied only when the model looks the same both ways; otherwise the call refuses with `ambiguous_rotation` until `rotation_z` is given. Pin 1 and polarity are not checked by `check_model_fit` on such patterns.
- **Sources need sidecars.** A stand-in whose pins happen to fit (the TL3342 under XKB, the GCT USB4105 under HRO) passes the geometry; only its sidecar makes it `stand_in`. Since the fix round a model without a sidecar is `undeclared` (not truthful); `libs/3dmodels` needs one sidecar per model (29, listed in the report).
- **3D render copies the board.** `${KIPRJMOD}` is pinned; other relative model paths in the copy are not rewritten.
- **Parts with no flat seating face fail (safe direction, review L7).** BGA balls, MELF and other round terminals give no surface contact at the seat (or a high seat), so a correct model of such a part fails. None is on these boards.
- **Polarity marks that are only colour.** The rotation-tie check compares geometry: a model whose pin-1 or cathode mark is a colour with no shape of its own looks symmetric, and the tie is resolved at 0°.
- **Custom pads are read by their anchor only** (re-check RL2). SOT-89-3's pad 2 is a custom pad: the land rule measures against the small anchor, so KiCad's correct model fails by 0.55 mm.
- **Lands set outward from the terminals fail the land rule** (re-check RL2, fix round 2). Bosch LGA-8 2×2.5 (BMP280) and 2.5×2.5: KiCad's lands sit 0.15 / 0.125 mm further out than the model's terminals, on every pad and symmetrically, so the inner end of each terminal is past its land by more than 0.1 mm. This looks like a manufacturer land pattern that reaches past the body edge (the lands end 0.05 / 0.025 mm outside it), not a wrong model, but it could not be checked against the datasheet (the download was refused). The rule cannot tell this from a model placed too far in. The 2.5×2.5 footprint also has a real fault: its model offset is (0.015, −0.035) while pads and fab are centred.
- **The pin-in-hole band starts 0.05 mm below the seat.** `Diode_Bridge_Vishay_GBU`: the 2 mm wide shoulder of the model's pin 3 sits 0.06 mm below the seating plane (pin 2's sits at 0), so it is read as part of the pin and fails the 1.6 mm drill. A model fault of 0.06 mm, caught because the band starts at 0.05 mm (`BELOW_SEAT_MM`); the rule is left as it is.

### Fix round (2026-12-04)

The Opus review (`reviews/pass36-opus-review.md`) was a conditional go. Fixes on `tier3-pass36`:

| Finding | Change |
|---|---|
| H1: panics and recursion in the STEP reader | Every slice bounds-checked (truncated enumeration or binary literal, an empty `CLOSED_SHELL()`), list nesting limited to 64, a 20 M-point budget, `read_shape_guarded` (a panic becomes an error). Every STEP read runs off the async runtime; one bad model is one `unreadable` row in `check_model_fit`, the overlay and `render_board_3d`; in `fetch_lcsc_model` it is a `bad_model` refusal. Fuzz tests (truncations and byte damage of the fixture, deep nesting, degenerate entities) and a stdio run with six malformed files: the server answered every call. |
| M1: plain `SHAPE_REPRESENTATION_RELATIONSHIP(SR, ABSR)` | Representations tied without a transformation are one shape, in either order, drawn wherever the group is placed; representations used by a `MAPPED_ITEM` are not roots. |
| M2: no sidecar counted as truthful | Verdict `undeclared`; `truthful` needs a declared, non-stand-in source; summary `undeclared`, `headline`; render notes per group. |
| M3: shifts inside the lands passed | Pin section inside the drill (0.02 mm), terminal at most 0.1 mm past its land (IPC-7351B goals, `kicad-fpgen-ipc-definitions`), mean offset on point-symmetric land pairs within 0.1 mm; `systematic_shift_mm` on every row. The reviewer's SOIC +0.5, 0603 +0.2, LED +0.25 and RJ45 +0.35 now fail; every correct model on both boards still passes. |
| M4: an unresolved tie applied as 0° | Applied only when the model's shape is the same under the tied rotations (edge points within 0.05 mm), or EasyEDA's hint or the new `rotation_z` decides; else `ambiguous_rotation`. |
| L1 | Tests for x/y rotation and order, scale, `MAPPED_ITEM`, `ITEM_DEFINED_TRANSFORMATION`, rotated pads, hidden entries, the back-side hint, `refuse`, `stale_board` (plus the reviewer's inch and SRR tests). |
| L2 | A stale sidecar is `undeclared` with `stale_provenance` and `claimed`. |
| L3 | `DATA` is found as the section keyword, outside strings and comments. |
| L4 | Every land of a repeated number needs a contact, except lands under a sibling's contact (thermal vias). |
| L5 | Overlay schema `boolean | object`; strict overlay `model_vars`; render notes; error kinds in API_MIGRATIONS. |
| L6 | Streaming 64 MB cap; `refresh` re-solves footprints sharing the file (`shared_with`); attribution in render and fetch replies. |
| L7 | Documented above (known limits). |
| Licensing | The sidecar records EasyEDA's terms (`license`); `.gitignore` recommendation `3dmodels/lcsc/*.step` (API_MIGRATIONS). Source: docdb `easyeda-terms-and-conditions-2026-09` and the component records. |

Report: `reviews/pass36-report.md`, section "Fix round (2026-12-04)".

### Fix round 2 (2026-12-04)

The re-check (`reviews/pass36-opus-review.md`, "Re-check") was a conditional go. Fixes:

| Finding | Change |
|---|---|
| RH1: a 2 kB STEP hung the server | `Reader` counts representation-item visits (faces, shells, solids, mapped items, placements; once per instance) and stops at `MAX_ITEMS` = 5 M with "the model expands to more than 5000000 representation items". Shells, `BREP_WITH_VOIDS` and `MAPPED_ITEM` listing one child many times can no longer grow without bound. Measured on 14 real models (kicad-packages3D, up to LQFP-208, BGA-1295, PinHeader 2×40, ESP32-WROOM-32, two LCSC models): at most 3 158 visits, about one per face, and 9 to 98 points per face. So a real model reaches 5 M visits only with about 5 M faces, far past the 20 M-point budget; only a faceted model of bare triangles (3 to 4 points a face) would meet both caps at about the same size. The reviewer's three tests pass; over stdio the server answered `check_model_fit` (U5 `unreadable`) in 1 s and `get_installation_info` after it. |
| RM1: `_ThermalVias` heatsink pads failed correct models | A surface pad is a land only on the footprint's own outer copper (`F.Cu`, or `B.Cu` for a flipped footprint), `*.Cu` or `F&B.Cu`. Drilled pads keep any copper layer. The far-side heatsink pad of `MSOP-8-1EP…_ThermalVias` (pad 9) and `VSON-10-1EP…_ThermalVias` (pad 11) is no longer a land; both pass with KiCad's models again. |
| RL1: `same_under` had no total bound | The densified points are counted first (no allocation); over `SAME_UNDER_MAX_POINTS` = 5 M over all tied rotations the answer is "too large to compare": the tie stays unresolved and apply refuses until `rotation_z` is given. Largest real need measured: 407 k points per rotation (PinSocket 2×40). |
| RL2 | Three unclear library cases looked at; documented under known limits (no rule change). |
| RL3 | Tests for the surviving mutations R4, R8, R9, R10, R20, R24 and N9. |

Report: `reviews/pass36-report.md`, section "Fix round 2 (2026-12-04)".

## Whole-fork review fixes, round 1 (2026-12-04)

**Problem:** the whole-fork Rust review (`reviews/rust-full-review/SUMMARY.md`) found three Highs and two Mediums fixed here: the JLCPCB fab rules switched off net-class clearances (B-F2), `engineering_calc` could hang or abort the server (B-F1), an ESD swap group of 8+ channels hung it (E-H1), any handler panic ended it (F-PANIC1), and a `"` in a net name made KiCad drop the whole rules file while the tool reported success (B-F3).
- **Branch:** `review-fixes-1` in `Konnect-fix1`, from `safe-writes` cdc3b72.
- **Report:** `reviews/review-fixes-1-report.md`; experiments and logs in `reviews/review-fixes-1-artefacts/`.

## Pass 37: the route lock (record the accepted copper, replay it on a clean rebuild)

**Problem:** the copper changed between clean rebuilds of the same board (KIIDs set Freerouting's job order), and the eth board's rebuild spent 235 of 535 s on its hand routes alone. Accepted, reviewed copper could not be kept across a rebuild.
- **Branch:** `tier3-pass37` in `Konnect-p37`, from `safe-writes` cdc3b72.
- **Design brief:** `reviews/pass37-design.md`.
- **Report:** `reviews/pass37-report.md` (scoreboard before/after, the changed-board case, tests, mutations, the `build.py` calls).

**Principle (user, 2026-12-04):** the tool records and replays; the AI keeps the decisions. The lock never accepts copper by itself, and never replays onto a changed board without the caller choosing an option.

### What changed

| Item | Change |
|---|---|
| `apply_fab_rules` (B-F2) | The four copper spacing rules (track spacing outer/inner, track to pad, pad/via to pad/via) are `physical_clearance` floors (track spacing with `A.Net != B.Net`). KiCad 10.0.8 takes one matching `clearance` rule and skips net-class clearances when a custom rule matches (`drc_engine.cpp` EvalRules, read from source); `physical_clearance` is checked by its own provider beside the class clearance. Proved with kicad-cli (`bf2-precedence/`): HV 1.0 mm and Default 0.2 mm (tracks, pads, vias) now enforced, the fab floor still catches a gap a looser class allows, intent clearance rules still govern their net, a custom rule goes below a floor only with its own `physical_clearance`. New reply field `clearance_rules_over_net_classes`. Re-check of the three boards with the corrected rules: no new violation (smallest different-net gap 0.200 mm on each). |
| `engineering_calc` (B-F1) | Finite range for every numeric input (`value` 1e-15…1e15, `total_ohm` 0.001…1e12, upper bounds on the rest). `eecalc::series_values` walks at most 40 decades by integer exponent; non-finite or non-positive bounds give no values. |
| `pin_swap::groups::resolve_esd` (E-H1) | Channel orders walked lazily (`next_permutation`, the old lexicographic order), stopping at 256 configurations or 200,000 visits (`search_stopped` reported). `SwapGroup::validate` refuses more than `MAX_ESD_CHANNELS` (8); a saved group over it is disabled at resolve time. |
| `mcp::panic_guard` (new, F-PANIC1) | `CatchUnwind` future adapter and a panic-location hook. `McpHandler` answers a handler panic with `handler_panicked` naming the tool; the stdio loop answers any other panic with JSON-RPC -32603 and keeps reading. `QueryCache` and `BoardSessionMemory` recover a poisoned lock. `routability/mod.rs:2961` round is a saturating add. |
| Design-intent rules (B-F3) | `dru_string` escapes `\` and `"` for the file; `quoted` escapes only `'` (KiCad's condition tokenizer knows `\'` only, `kicad-10-0-8-libeval-compiler-cpp`); rule names keyed as written; `managed_rule_names` escape-aware; unspellable names refused by `DesignIntent::validate`. `apply_design_intent` runs `kicad_accepts_rules` and refuses a file KiCad would drop. |

### Tests
- B-F2: `design_intent::tests::fab_copper_spacing_is_a_physical_clearance_floor_between_nets`; `drc_oracle::fab_floors_keep_net_class_clearances` (kicad-cli).
- B-F1: `calc_input_tests::extreme_series_inputs_are_refused_at_once` (the review's three hang cases and more, each with a 10 s guard), `calc_input_tests::series_searches_at_the_range_ends_answer`, `eecalc::tests::series_values_is_bounded_by_construction`.
- E-H1: `pin_swap::tests::esd_groups_up_to_the_limit_resolve_in_bounded_time`, `an_esd_group_over_the_channel_limit_is_refused_and_a_saved_one_is_disabled`, `esd_orders_are_walked_in_the_old_order`.
- F-PANIC1: `mcp::handler::panic_boundary_tests::a_panicking_tool_is_an_error_naming_it_and_the_server_keeps_answering`, `mcp::panic_guard::tests::*`, `tools::query_cache_poison_tests::a_poisoned_cache_lock_is_recovered`, `recheck34_tests::previous_state_round_u64_max_saturates`.
- B-F3: `design_intent::tests::a_quote_in_a_net_name_is_escaped_in_the_rule_text`, `net_names_a_rule_condition_cannot_spell_are_refused`; `drc_oracle::rules_for_nets_with_quotes_and_backslashes_load_and_fire`, `drc_oracle::apply_design_intent_refuses_a_rules_file_kicad_drops` (kicad-cli).
- Mutations for each fix are listed in the report; every one made its tests fail.

### Known limits
- An intent `clearance` rule (`intent: clearance <net>`) still replaces the *other* net's class clearance where it matches (intent 0.5 mm next to an HV 1.0 mm net checks 0.5; kicad-cli, `bf2-precedence` P13). The `intent_<net>` class already carries the intent clearance, so the rule could go; not changed in this round.
- Where a class clearance and a fab floor are both broken, KiCad reports two markers for one gap.
- Out-of-memory aborts cannot be caught (F-PANIC1); a tool that panics part-way through a multi-step change may leave some of it done (the reply says so).
- Intent rule-name collisions (`X inner` vs `X`'s inner rule; pair keys joined by `/`) and `specctra/native.rs`'s reading of escaped intent rule names are not addressed.

| `route_lock` (new module) | **Fingerprint:** a canonical pre-route digest of the board in parts: `footprints` (reference, library id, position, rotation, side, pads with shape, size, drill, layers, net; copper and Edge.Cuts graphics; keep-outs), `outline`, `keepouts`, `zones` (outline, layer, net, priority, settings; fills and teardrop zones left out), `copper_graphics`, `layers`, `stackup`, `rules` (Board Setup, `.kicad_dru` rules without comments, net classes from `.kicad_pro`, each net's class), `nets` (pads per net), `locked_copper` (scope `unlocked` only) and caller `inputs`. KIIDs, item order, number formatting (1 nm), angle formatting (mod 360), legacy net codes, fields, silk and fab text do not count. Each part keeps its items (key, digest, summary, nets, shapes) so a mismatch can name what changed. |
| `save_route_lock` (new, `integration`) | Writes `<board>.routelock.json`: format `konnect-route-lock/1`, scope (`all` default: every track, arc and via, hand routes too; `unlocked`: locked copper becomes a fingerprint part), the fingerprint, the items per net (sorted, one line each, digest each), the copper digest, the DRC result (KiCad DRC with the project rules, zones refilled; `unconnected_by_net`), the largest clearance a rule can ask for, provenance (time, Konnect commit, board source and sha256, note, route-log imports/exports/replays, `route_seconds`), the inputs. Refuses DRC errors or unconnected items unless `accept_drc_findings`. Read-only on the board. The same board in any item order, with any KIIDs, gives the same file. |
| `replay_route_lock` (new, `integration`) | **Lock check first:** every item digest, part digest, copper digest and the fingerprint digest are verified; a hand-edited lock is refused. **Same fingerprint:** the missing items are written in one step (saved file: hold check, checkpoint `before-replay`, atomic write; live: one `run_commit`, one undo entry) after an offline DRC trial of the result (no new errors, no net with more unconnected items than the lock recorded); the board's copper is then compared with the lock item for item; live, the DRC gate runs again; a failure restores the board. Logged as a `replay` route-log event. **Changed fingerprint:** nothing is written; the error result names the changed parts and items (was/now), the touched nets with the rule and the reason per net, and the options `replay_untouched` (nets and items kept, nets to route, `apply_args` with `expect_fingerprint`, estimate) and `reroute_all` (estimate). `mode: check` returns the same report as a normal result. **Copper already on the board:** lock items already there are kept; other copper in the lock's scope is refused unless `replace: true` with `expect_foreign_sha` (fix round F2; ripped in the same step, checkpointed). |
| Live writes to the exact nm | KiCad's IPC builders take mm and truncate to nm (`konnect_ipc::builders::mm_to_nm`), so `x / 1e6` mm comes back 1 nm short for many values (130 449 999 nm → 130 449 998). The first live eth replay was 1 nm off on 17 nets; the verify caught it and rolled back. First fixed with a half-nm nudge in `route_lock::ipc_mm`; in the fix round `mm_to_nm` itself rounds and `ipc_mm(n)` is plain `n / 1e6`. A failed verify now reports `differences`: per net (up to 4), lock items not on the board and board items not in the lock. |
| Touched-net rule | A net is touched when a changed item names it (a pad of a changed footprint, its class, its pads, its zone, its locked copper, an input naming it; a rule, layer or stack-up change names every net), or when a changed item's old or new shape comes within D of the net's lock copper or pads on a common copper layer. D = the largest clearance a rule of the board can ask for (net classes, Board Setup minimums, `.kicad_dru` clearance constraints) + 0.01 mm. A net with its own pour is judged per copper island (overlapping lock copper and pads, joined by union-find); other nets are kept or dropped whole. The replay's DRC trial checks the result. |
| `route_log` | New event kind `replay` (tool `replay_route_lock`, nets, open nets, checkpoint, board sha256 before and after). `since_replay(events, board_sha256)`: the events from the replay in effect on (the same rule as an import in effect), and its nets. |
| `check_routability` | Reads only the route-log events since the replay in effect (rip-up memory, ladder, resample, `lock_routing_nets`), so nothing from before a replay (an earlier build's samples or rungs) is offered again. Replayed nets are treated as routed: never offered for rip-up, never in a neighbour's rip set (`lone.rs`); what other tools do with them is in the fix round (F4). `rip_up_state.replayed` lists them and `previous_state.replayed` is in the schema (read when the board has no route log). A board with no open airwire and nothing to do now says "Nothing to route … No routing step is needed" instead of "autoroute". |
| `pcb_routing::{via_span, unconnected_by_net}`, `board_history::chrono_like_stamp` | Now `pub(crate)` (reused). |
| Registry | `integration` 11 → 13 tools (257 registered, 264 with meta-tools). Why `integration`: `pcb_routing` and `pcb_components` are at the 20-tool cap; `integration` already holds `route_specctra_dsn` and `tidy_routes`. |

### Tests

`crates/konnect-core/src/tools/route_lock_tests.rs` (14; the 5 that need kicad-cli are `#[ignore]`: run them with `cargo test -p konnect-core --lib -- --ignored route_lock`):
- **Requirement 1:** numbers, angles and net codes canonical; permuted boards with new KIIDs and a stripped (unrouted) rebuild give the same fingerprint; zone fills and fields do not count; **KiCad's own save and reload** (`kicad-cli pcb upgrade --force`) gives the same fingerprint (both scopes) and copper digest; each single change (footprint move by 1 µm, rotation, side, pad size, pad net, outline, keep-out, zone outline, zone priority, layer name, stack-up thickness, locked copper in scope `unlocked`, input digest, `.kicad_dru` rule, class clearance) gives a new fingerprint in exactly its part; restored, the same.
- **Requirement 2:** the lock text is the same for the same board in another order with new KIIDs; it round-trips; a one-character edit is refused.
- **Touched rule:** a moved part touches its own nets, keeps most nets, keeps most GND islands; kept + dropped = the lock per net; a larger distance drops at least as much; a rule change touches every net; an input naming one net touches only it.
- **Requirement 3/4 (served, kicad-cli):** the chained test save → clean rebuild (copper stripped, shuffled, new KIIDs, route log gone) → `mode: check` → replay → same copper digest, `new_errors` 0, lock file unchanged, `replay` logged → `check_routability`: no needs_action, no tiebreak, "Nothing to route", `replayed` non-empty, `rip_up_state` echoes through `previous_state` → a second replay writes 0 items; the moved part (mismatch error, nothing written, C1 named, both options, a stale `expect_fingerprint` refused, `mode: check` not an error, `apply_args` replays the rest, the pre-check's open nets ⊆ nets_to_route, no replayed net in a rip set); existing copper refused, `replace` rips it and restores the digest; a DRC-failing replay writes nothing; a hand-edited lock refused.
- **Route log:** `since_replay` (the replay in effect, a restore before it, an unknown board).
- **Mutation round additions:** lock digests checked separately (an item deleted: the copper digest refuses it; an item edited with the copper digest made to fit: its own digest refuses it); the touch distance counts (0 mm drops less, 2 mm more); a replayed blocker is protected like a locked one (`review_h3…`); a replayed net is never in a neighbour's rip set (`final34_tests::p37_…`); live coordinates land on the exact nm (`live_coordinates_land_on_the_locks_exact_nanometre`).

### Measured (scratch copies, live pcbnew; `reviews/pass37-report.md` §2–§4)

- **eth:** two clean rebuilds with replay give the routed board's copper_sha (47677cc3) both times; 174 s per rebuild (535 s quiet / 1292 s loaded before; 105 s of the 174 is pcbnew's start); replay 938 items in 7.3 s; DRC 0/0; intent 266 pass, 0 fail.
- **module:** both replay rebuilds give fcf9311b; 145 s (239 s before); replay 377 items in 6.5 s; DRC 0/0.
- **Changed board (eth, C13 moved 0.5 mm):** 3 of 78 nets touched (+3V3 3 items, /VDDA 13, GND 2); `replay_untouched` wrote 920 items in 7.1 s; the rest routed in 76 s; DRC 0/0; 246 s in all. One untouched net (/I2C_SDA) gained a 1 µm-rounded copy of a wire from the later SES import (an importer issue, open question 1 of the report).
- **Mutations:** 17 of 18 caught.

### Known limits

- **The build must recreate everything that shapes routing before the replay.** Zones the build adds after routing (eth: the VDDA_PHY mini-plane, the U9 spreader) and plane exceptions must be in place first, or the fingerprint differs (by design: those zones shape the copper).
- **Inputs are the caller's.** Hand-route tables and routing code live in `build.py`; the lock compares only the digests the caller passes. Pass the same `inputs` to save and replay.
- **The touched rule is a judgement.** Copper farther than D from every change gets no new clearance error from it; the DRC trial is the check. Thermal and electrical effects of a moved part beyond D (a longer trace elsewhere would route better) are not judged: choose `reroute_all` when that matters.
- **`mm_to_nm`** truncated until the fix round (every live write up to 1 nm short, e.g. 130.449999 for 130.45 in the eth hand routes); it rounds now. Boards built before keep their 1 nm-short coordinates until rebuilt; a lock saved from such a board replays them as they are.
- **Arcs and vias with extra fields** (teardrop settings, padstacks with per-layer sizes) are kept as written on the saved-file path; the live path refuses such items and names them (none on the two boards).

### Fix round (2026-12-04, Opus review `reviews/pass37-opus-review.md`)

| Finding | Fix |
|---|---|
| F1 (Medium) outline shrunk: copper outside kept | An outline change is an area change: lock copper with any point outside the new outline is touched wherever it lies (even-odd test over the outline's edges, unordered). An outline that does not close touches every net. |
| F2 (Medium) `apply_args` ripped copper by themselves | `apply_args` never carry `replace`. The option lists `would_rip` (items, nets, up to 20 shown, `foreign_sha`). `replace` needs `expect_foreign_sha`; copper added or removed since it was listed changes the digest and the call is refused, nothing ripped. The plain refusal lists `would_rip` too. |
| F3 (Medium) "refused" after a committed write | After the write (saved file or the live commit), a failed read-back, parse, verify, live DRC or live gate replies `committed: true`, `failed_step`, `rolled_back`, `recovery`, `checkpoint_before`, never "refused"; it rolls back where it can and says whether it did; it logs a `tool` event (never a `replay`) and a server warning. Saved file: the old bytes go back only if the file still holds what the replay wrote. |
| F4 (Medium) "protected" only in `check_routability` | `apply_specctra_ses` imports only the job's nets (the export's routing group; a whole-board job without the nets of the replay in effect unless `nets` names them). A session item on another net equal to board copper (within 0.2 µm, either direction) is dropped as a repeat; any other is reported in `outside_job.anomalies` and never imported (the /I2C_SDA case). `tidy_routes` leaves the replayed nets alone and lists them in `skipped_replayed` unless `include_replayed: true`. `rip_up_nets` names replayed nets whose copper it rips (`accepted_copper`). The replay reply states what protects the replayed nets (`replayed_nets_protection`). |
| Open question 2 | `konnect_ipc::builders::mm_to_nm` rounds to the nearest nm; `route_lock::ipc_mm(n)` is `n / 1e6` (same commit). All callers pass mm; the konnect-ipc tests (178) pass; a sweep test checks nm → mm → nm both ways. |
| F5 (Low) | A footprint's keep-out zones (board coordinates) and copper graphics (moved to board coordinates) are shapes of its fingerprint item, so the touched rule sees them. |
| F6 (Low) | A net-class change (its rules or a net's class) adds the members' pads and lock copper as changed geometry: other nets within D are touched. |
| F7 (Low) | One digest over the whole lock body (`lock_sha256`, keys sorted, exact numbers): `drc`, `scope`, `board`, inputs, provenance and the fingerprint items' nets and shapes are covered. Coordinates and sizes are range-checked (10 m). `scope` must be `all` or `unlocked`. Locks saved before the fix round have no `lock_sha256` and are refused ("save the lock again"). |
| F8 (Low) | A later rip-up or import of a replayed net (up to the board's place in the log; an undone one does not count) ends the replay's effect for that net. |
| F9 (Low) | The zone outline's display `hatch` is out of the fingerprint. Mask/paste-only Board Setup keys and a layer's user name are reported as changes but touch no net. |
| F10 (Low) | A live rollback of a replay that only added copper deletes exactly the created items in one more KiCad commit (`Roll back route lock replay`) and checks the copper against the board before; KiCad's undo history and unsaved edits stay. A replay that ripped copper (`replace`) still reverts from the checkpoint (RevertDocument). |
| F11 (Low) | Tests for each surviving mutation; see the report's mutation table. |
| Found in the live shrunk-outline run | A pair or skew group (design intent pairs, `.kicad_dru` pair/skew rules, `_P`/`_N` names: `pcb_routing::import_groups`) is kept or dropped whole. Before, /ETH_RX_P and /ETH_TX_P were dropped (outside the shrunk outline) while their partners were kept, and the DRC trial refused the option on skew. |

**Test counts (fix round):** lib 2468 passed, 0 failed, 63 ignored; kicad-cli `route_lock` (ignored) 9 passed; route_lock module 38 (`--include-ignored`); konnect crate 164 passed; konnect-ipc 178 passed. Mutations: the review's 17 plus R15b and 22 on the fix-round code, 40 in all; 39 caught; R16 (the live TOCTOU check) is live-only.

**Tests added (fix round):** the review's `route_lock_review_tests.rs` (12, 2 ignored; the `bug_*` ones inverted as fixed), and in `route_lock_tests.rs`: committed-failure replies per step (fault injection, test builds only), the SES job filter, the tidy filter, digest flags, islands, D from the `.kicad_dru` and its comments, the fill flag, footprint copper graphics, pads and pour islands near a change, the completeness gate, the inner lock digests, `mm_to_nm` sweeps (konnect-ipc).

**Known limits (fix round):**
- Live-only code paths (the live TOCTOU check before the commit, the live delete rollback, `rip_up_nets`'s `accepted_copper`) are covered by the live runs, not by unit tests: there is no IPC fake.
- The touched rule's outline test is per point (corners and arc points of the lock copper): a track whose ends are inside and whose middle crosses a concave notch of the new outline is not caught by it; the DRC trial is (edge clearance).
- Protection covers the tools named in `replayed_nets_protection`; others (`route_net`, a hand edit, a fan-out) do not check replayed nets.

## Whole-fork review fixes, round 2a (2026-12-05)

**Problem:** the whole-fork Rust review (`reviews/rust-full-review/`) chunks A (write safety) and B (design intent), plus the round-1 leftovers. Writes through a symlinked board left the real board untouched (A-7); `rename_project` ignored KiCad's project lock (A-2); uncertain outcomes were rewritten to "nothing was done; retry" (A-6); a huge wire length panicked (A-8); length/skew passed on partly routed nets (B-F4); the impedance check sampled the plane at segment midpoints against zone outlines and allowed up to 49 % uncoupled or plane-less length (B-F5, B-F6); `apply_design_intent` could be left half-applied (B-F7). Chunks D and E are fixed on a separate branch (round 2b).
- **Branch:** `review-fixes-2a` in `Konnect-fix2a`, from `safe-writes` 388270d.
- **Report:** `reviews/review-fixes-2a-report.md`; experiments, board re-check, mutation log in `reviews/review-fixes-2a-artefacts/`.

## Whole-fork review fixes, round 2c (2026-12-05)

- **Branch:** `review-fixes-2c` from `safe-writes` 388270d. Findings D1, D2, D4, D6–D10 (Freerouting, DSN), E-M1–E-M4, E-L1–E-L5, E-L7, E-L8 (pin swap, LCSC, export, model fit), round-1 ESD Lows 3 and 4.
- **Report:** `reviews/review-fixes-2c-report.md`; logs and mutation specs in `reviews/review-fixes-2c-artefacts/`.

### What changed

| Item | Change |
|---|---|
| `konnect-sexp` writer (A-7) | `resolve_document_path` follows a file symlink (canonicalize) for every revision-checked writer and `read_consistent`; one lock for link and target; dangling links and links to non-files refused. Upstream test inverted: the write edits the target and keeps the link. |
| `konnect-sexp` lock | `lock_document(path, Shared/Exclusive)` polls `try_lock` with 5–200 ms backoff up to `KONNECT_LOCK_WAIT_S` (30 s), then `SexpError::LockTimeout { path, waited_s }`. Used by all writers, `write_new_atomic` and transaction `lock_entries`. |
| `project::handle_rename_project` (A-2) | `refuse_if_project_locked_by_kicad` after the collision check, dry run too. |
| `mcp::error::normalize_editor_not_ready` (A-6) | Rewrites only `handler_error`, `stale_target`, `editor_unavailable`, and never a body saying `committed`/`applied`/`written: true`. |
| `konnect-ipc::wire::fields` (A-8) | Field skip computed per wire type with `checked_add`; out of range is an error. |
| `design_intent::check_board` length/skew (B-F4) | `unjoined_pads` (net graph BFS over the net's copper, pads, vias): partly routed → unverified (fail if already over max); skew unverified while either half is partly routed. Measured `pads_joined`, `unjoined_pads`. |
| `design_intent::impedance_profile` (B-F5, B-F6) | `PlaneCopper` (filled copper of plane nets per layer, unfilled plane zones, `connect_pads` clearance) sampled every 0.1 mm; `Transitions` (own vias and THT pads, clearance + 0.1 mm) are `transition_mm`; `no_plane_mm` counts as out of tolerance; uncoupled length beyond 6.35 mm (TI SPRAAR7J §3.3) unverified; the old "under half modelled → unverified" rule kept; escape allowance only on coupled segments, as before. New fields `no_model_mm`, `no_plane_mm`, `transition_mm`, `judged_mm`, `uncoupled_fraction`, `no_plane_fraction`. `escape_fraction` removed. |
| `design_intent::commit_intent_files` (B-F7) | `.kicad_pro` and `.kicad_dru` committed with `try_commit_file_transaction`; conflict before the journal → `conflict` (wrote neither); after → `mutation_outcome_uncertain` naming the journal. |
| Intent rules and classes (round-1 leftovers) | `intent: clearance` rule removed (the class carries it; kicad-cli experiment `intent-clearance/`); `netclass_pattern` regex-escapes the net name; `unwritable_in_rules` refuses `*` and `?`; `case_twins` refusal in `apply_design_intent`; `merge_netclasses` refuses two nets on one class name. |
| `engineering_calc` (round-1 L-CALC) | Lower bounds on every physical input; `non_finite_outputs` guard refuses a null (NaN/inf) result field. |
| `mcp::handler` (round-1 Low 5) | Meta-tool dispatch wrapped in the same `CatchUnwind`; shared `handler_panicked`. |

### Tests
- A: `write_safety_tests::*` (6), `konnect-sexp` `writers_follow_a_file_symlink_to_the_real_document`, `a_dangling_document_link_is_refused`, `a_held_document_lock_times_out_instead_of_hanging`, `atomic_write_through_a_symlink_edits_its_target_and_keeps_the_link`; `konnect-ipc` `a_huge_field_length_is_an_error_not_a_panic`.
- B: `design_intent::checks_tests::*` (11: partial length, partial skew, sampled plane, plane-net fills only, split pair, via transition, unpartnered segment at the pins, both-or-neither apply, clearance in class only, exact patterns, case twins); `drc_oracle::fab_floors_keep_net_class_clearances` now proves with kicad-cli that the `intent_<net>` class flags the intent clearance and that an HV class clearance still applies next to an intent net; `calc_input_tests::tiny_positive_inputs_are_refused_not_answered_with_null`, `the_output_guard_names_non_finite_fields`; `panic_boundary_tests::a_panicking_meta_tool_is_an_error_and_the_server_keeps_answering`.
- Mutations: every fix has at least one killed mutation (`reviews/review-fixes-2a-artefacts/mutations.log`).

### Board re-check (check_design_intent, saved files, 388270d vs round 2a)
- eth_board: impedance `/USB2_D_N` pass → unverified (uncoupled 6.719 mm of 15.719 judged), `/USB2_D_P` pass → unverified (6.972 of 15.972). All other checks unchanged; no board has any no-plane length; all length/skew checks have every pad joined.
- stm32_demo, stm32_nrf_module: no change.

### Known limits
- The round-1 known limit on the intent `clearance` rule is resolved (rule removed).
- The FORK_CHANGES round-1 row for `mcp::panic_guard` says other panics answer -32603: that holds over stdio; over HTTP the connection is closed (server keeps running).
- The engineering_calc output guard is defence in depth: no input inside the new bounds reaches it (sweep test), so its wiring in the handler has no test that can fail.
- Uncoupled length is measured only on the plane part of the route; transitions and escape are not judged.

| `freerouting_mcp::route_local` (D1, D2, D7–D10) | An existing `<stem>.freerouting.log` is kept; the new log takes `<stem>.freerouting-<n>.log`. A log that cannot be written is a note (`RouteEvidence.diagnostics_note`), never an error that loses the route. The temporary SES is removed on every exit, cancellation included (drop guard). An error carries the reason first, then the last 40 lines / 4 KiB of the log and the log's size and path (was the whole log, 141 KB in the review's case). Both loopback ports are held at once; a fast start failure (not a timeout, not a missing java) is retried once. `job_timeout` must be below the overall timeout; `optimizer_improvement_threshold` 0…0.1, `optimizer_max_passes` 1…1000, `pull_tight_accuracy` 1…10000. SES cap 32 MiB. |
| `tools/kicad_dru.rs` (new; D4, D6) | One reader for `.kicad_dru`: KiCad's comment lines (first non-blank `#`), lengths with mm/mil/in/um. The DSN export's edge clearance uses it (`(min 12mil)` was read as 12 mm; commented rules counted). |
| `pin_swap::groups` (E-M1) | Groups on one part respect each other: a net a peripheral group binds may move in a gpio/connector group only to pads with its exact ST signal that the peripheral group lists (no ST data: held). `refused` entry with `bound_by`; `limits.bound_by_other_groups`. |
| `pin_swap::groups` (E-M2) | Analog nets (names, or intent role `sensitive`) keep ADC/DAC/COMP/OPAMP pins. Interrupt nets (names) never newly share an STM32 EXTI line (same pin number), checked per whole configuration (`config_problem`, part of `admits_config`). Supply domain stated: a VDDIO* power pin in the ST data gives "NOT checked" naming it. `limits` gains `analog`, `exti`, `supply_domain`. |
| `pin_swap` validate (ESD Low 3, Low 4) | A requested ESD or peripheral configuration is decided by a direct check (channel rows, flips, pairs; peripheral pad options kept per instance), not by membership in the capped sample. Doc line of round 1 corrected (224 vs 256); `search_stopped` says the alternatives are a sample. |
| `apply_pin_swaps` (E-L1) | A schematic write refused after the checkpoint discards the checkpoint. |
| `assign_lcsc_parts` (E-M3) | Explicit choices are per reference: BOM lines are split before deciding, so one reference's number never reaches another. |
| `assign_lcsc_parts` (E-M4, E-L3, E-L4, E-L5) | Every number is checked for package and identity (MPN field, a part-number value, or a passive value in the part's description). Lines list `checked`, `unchecked` (what could not be compared, and what was compared instead) and `problems`. New status `unchecked`; new argument `confirm [{reference, lcsc, by, why}]` recorded in the `LCSC_Confirmed` symbol field; it clears only that number. `ready_to_order` is false while any line is unchecked or a sheet was not scanned. One shared `LCSC_FIELDS` list (model_fit too); a number in another field is copied to `LCSC`. `boards` 1…1,000,000. |
| `export_manufacturing_package` (E-M4, E-L2, E-L4, E-L8) | The JLCPCB BOM's numbers are checked as assign_lcsc_parts checks them; unchecked (unconfirmed), failed, unmatched numbers, a missing JLCPCB database, or unscanned sheets make the package incomplete (no zip). A part taken out of the BOM as not-a-placement needs `allow_unsourced`. A failed zip leaves no `.zip.tmp`; an earlier `gerbers-<stem>.zip` is removed when no zip is built. |
| `fetch_lcsc_model` (E-L7) | A replaced model keeps its `(hide yes)` / `(opacity …)` and other non-placement settings. |

### Tests
- D: `review_d_fr` (reviewer D1/D2, jar, ignored), `review_d_native` (D4/D6), `freerouting_mcp` tests for log names, unwritable log, error tail, cancelled temp SES, ranges, ports; `kicad_dru::tests`.
- E-M1/E-M2/ESD/E-L1: `pin_swap::review_e_tests`, `pin_swap::tests::{a_gpio_group_keeps_a_peripheral_net_on_pins_with_its_function, the_module_intents_overlapping_uart_and_gpio_groups_agree, an_analog_net_keeps_an_adc_pin_and_the_limits_say_what_was_checked, two_interrupt_nets_never_newly_share_an_exti_line, a_legal_esd_swap_outside_the_sample_is_accepted, the_direct_esd_check_agrees_with_the_full_walk, a_refused_schematic_write_leaves_no_checkpoint}`.
- LCSC/export: `lcsc_assign::review_e_lcsc_tests` (reviewer), `lcsc_assign::fix2c_tests::*`, `manufacturing::fix2c_export_tests::*`, `cpl_bom_exclusion_tests::a_pads_only_footprint_leaves_the_bom_and_the_package_is_complete_once_allowed`, stale zip in `package_is_an_error_when_cli_success_produces_no_artifacts`; ignored harness `manufacturing::fix2c_board_harness` (BOM checks on a saved board, env `FIX2C_*`). E-L7: `model_fit::fix2c_tests`.
- Mutations: every one caught except M-D8 (port race; cannot be forced).

### Known limits
- Analog and interrupt nets are found by name (or intent role `sensitive`); the intent has no explicit lists.
- The JLCPCB assembly export still needs a live KiCad for CPL midpoints; offline the BOM checks run only through the harness.
- `routability::NetRules::with_dru` and `route_verdict::dru_groups` still read `.kicad_dru` themselves (comment lines with unbalanced parens break `with_dru`); `integration.rs` does not show `diagnostics_note`; D3 (route_log.rs) not done.
- The three boards now have unchecked parts (connectors, switches, crystals, a QSOP, red LEDs by colour name) and two package-name mismatches (eth U7, U9): they need a person's `confirm` before the export reads complete.

## Review fixes round 2b, part 1: placement keeps the library's pad settings (Fable G-H1)

Placing a footprint (`place_component`, `add_mounting_hole`, `duplicate_component`, `place_array`, the Add path of `update_pcb_from_schematic`) built each pad from number, type, shape, position, size, drill, layers and round-rect ratio only. Every other pad clause of the library was dropped without a word. On the eth board the six fiducials lost their 2 mm mask opening, their clearance and their fiducial property.

| Where | Change |
|---|---|
| `konnect_ipc::IpcPadExtras` (new), `IpcPadDefinition.extras` | Carries `solder_mask_margin`, `solder_paste_margin`, `solder_paste_margin_ratio`, `clearance`, `zone_connect`, `thermal_bridge_width`, `thermal_bridge_angle`, `thermal_gap`, `chamfer_ratio` + `chamfer`, `rect_delta`, the shape offset in `(drill … (offset x y))`, `die_length`, `(property pad_prop_…)`, `remove_unused_layers`, `keep_end_layers`. |
| `pcb_components::extract_pad_definitions` | Reads those clauses. A pad clause it does not know, a property it does not know, or enabled teardrops refuses the footprint by name (custom-shape pads were already refused). `net`, `pinfunction`, `pintype`, ids are skipped: the board sets them. |
| `KiCadIpcClient::build_footprint_item` | Sends them: mask/paste on both outer layers, clearance override, zone connection, spokes, chamfered shape (`roundrect` + `chamfer` is KiCad's chamfered rectangle), trapezoid delta, shape offset (in the pad's frame; it used to be zeroed), die length, fabrication property, unused-layer mode. The spoke angle is always written out (the file's default: 45° for a circle, else 90°), because KiCad's own fallback differs for a trapezoid. |
| `board_types.proto` | `Pad.fab_property` (16) and `PadFabricationProperty` declared (KiCad 10.0.7+). `wire::KnownFields` replaces the "highest known field" constants, so 14 and 15 are still carried as bytes and 16 is not carried twice. A pad decoded, edited and sent back now keeps its property without the carry. |
| `library_footprint::FootprintRules` (new) | Footprint-level `clearance`, `solder_mask_margin`, `solder_paste_margin`, `solder_paste_margin_ratio`, `zone_connect`, `net_tie_pad_groups`, `private_layers` reach the board on both placement paths (a library net tie used to be no net tie on the board). |
| `place_component` | The library's keep-outs and rule areas are placed with the footprint (the schematic sync has done so since Pass 30). The reply lists them in `library_zones: {added, not_added}`. |

### Live check (KiCad 10.0.8, `reviews/review-fixes-2b-artefacts/gh1_live.py`)
Fifteen stock footprints placed, saved, then KiCad's own DRC asked which differ from the library (`lib_footprint_mismatch`).
- Before (00c690b): 13 of 15 differ (all but the two ordinary controls).
- After: 11 of 15 identical. Every pad of all 15 is identical to the library (`fpdiff.py`).

### Known limits
- Four of the fifteen still differ for reasons that are not pad settings: a closed `fp_poly` that repeats its first point comes back from KiCad without the repeat (HDC2080, ESP32-S2-MINI-1), and three footprints with a keep-out zone (cause in "Accepted library differences" below).
- `update_footprints_from_library` (typed refresh) still refuses these pad clauses; it does not use the new reader yet.
- Teardrops (`Pad.teardrop`, 14) and zone layer overrides (15) are not declared; enabled library teardrops refuse the footprint.
- A footprint already on a board is not repaired: place it again, or set the pad values in KiCad.

### Tests
- `pcb_components::tests::pad_level_library_settings_are_carried_into_the_placed_item`, `wire::tests::*`.

### Review fix round (independent Opus review, `reviews/review-fixes-2b-part1-review.md`)
| Finding | Change |
|---|---|
| F1 | A footprint file older than KiCad 9's format (`version` <= 20240201, or none) writes 0 for "inherit". `library_footprint::zero_means_inherit` reads the version; a 0 pad or footprint `solder_mask_margin`, `solder_paste_margin`, `solder_paste_margin_ratio` or `clearance` in such a file is no override (as KiCad's `parsePAD` reads it). It used to become an explicit 0 override, silently (KiCad's parity check does not flag it). |
| F2 | `LibraryExtras::add_zones` leaves out a library zone that cannot go on this board (only inner layers the board lacks, or an unreadable board file) instead of refusing the whole footprint; `place_component`'s `library_zones.not_added` names it with the reason, as the schematic sync does. Two stock footprints (`Connector_DIMM:SODIMM-200_*`) were refused on 2-layer boards. |
| F3 | Accepted pad clauses KiCad 10 accepts: `(locked …)` (ignored, as KiCad does), `(property none)` / `(property)` (no property), `(zone_connect -1)` (inherit; also at footprint level). Everything that changes copper or mask and cannot be sent still refuses by name. |
| F4 | `duplicate_component` goes through `PreparedFootprintPlacement` (same item as `place_component`: footprint rules, keep-outs) and lists `library_zones`; it used to drop the keep-outs without a word. `place_array` now applies the library's attributes, models, footprint rules, net ties, private layers and keep-outs to every instance and lists `library_zones`; it used to place bare pads and drawings. |
| F7 | Tests for the footprint-level rules on both placement paths, the keep-out step, the pre-9.0 zero, the newly accepted clauses, chamfer corners and the unused-layer modes. |

### Accepted library differences (KiCad's `lib_footprint_mismatch` after a correct placement)
A board-side `lib_footprint_mismatch` for these reasons is expected and has no effect on fabrication; `build.py` may accept it with the reason.
- **Keep-out / rule area settings.** A library zone carries `(connect_pads (clearance …))`, `(min_thickness …)` and `(fill (thermal_gap …) (thermal_bridge_width …) (island_removal_mode …))` even on a rule area. KiCad 10.0.8's API reads only the keep-out flags of a rule area (`ZONE::Deserialize`, docdb `kicad-10-0-8-zone`); the new zone takes the board's default zone settings. KiCad's library parity (`zoneNeedsUpdate`) compares clearance, thermal gap, spoke width, minimum thickness and island settings also for rule areas, so the footprint reads as different (e.g. 0.254 mm against the board default). A rule area has no fill; nothing is manufactured from these values. Not fixable through the API.
- **Net-tie groups without spaces.** `FOOTPRINT::Deserialize` rebuilds each net-tie group as `"a, b"` from its pad numbers. A library group `"1,2"` comes back as `"1, 2"` and parity reports "Net tie pad groups differ". Same pads, same meaning (KiCad splits and trims the group). Stock footprints affected: 7 (2 of them have custom pads and refuse anyway).
- **Closed `fp_poly` with a repeated first point** (see Known limits), and filled copper `fp_poly` in some net-tie footprints (e.g. `NetTie-2_SMD_Pad0.5mm`): a graphics round trip, older than this change.

### Still open after the fix round
- The file fallback of `place_component` inserts the library text into the board; a pre-9.0 footprint's 0 then becomes an override under the board's newer version (F1 on the file path).
- `update_footprints_from_library` (typed refresh) still refuses these pad clauses.

## Review fixes round 2b, part 2 (2026-12-15)

Six items from the whole-fork review (`reviews/rust-full-review/`) and its re-check. Report: `reviews/review-fixes-2b2-report.md` in the project repo. Every reply field that changed is listed here, because `boards/*/build.py` reads them.

### 1. One typed commit outcome (F-COMMIT1, A-1, C-M1, F-SES2, Pass 37 L-R1, round 2a L1)
A live writer used to say "refused" or "nothing was changed" when a step *after* its commit failed (a read-back, a DRC, a log write), and some fell back to a saved-file write that doubled the change.

| Where | Change |
|---|---|
| `konnect_ipc::outcome` (new) | `CommitOutcome` (`committed` / `not_committed` / `unknown`), `AfterCommitFailure {step, error, outcome, rollback}`, `after_commit!`. An IPC closure returns `Err` before or at the commit; a step after it returns `Ok(Err(AfterCommitFailure))`. `place_footprint` returns `AfterCommit<T>` (API type change). |
| `tools::commit_outcome` (new) | `after_commit_reply`, `live_failure_reply`, `with_outcome`. |
| Error kind `failed_after_commit` (new) | Fields `operation`, `failed_step`, `commit_outcome`, `retry_safe: false`, `reason`. |
| Reply fields on an after-commit failure (new) | `committed` (true, or null when unknown), `commit_outcome`, `failed_step`, `undo` (what KiCad's undo removes), `rollback` (what was done about it, or null), `next_step`, `message`. Never "refused", never a file fallback. |
| Reply fields on a failure before the commit | `committed: false`, `commit_outcome: not_committed` added. An uncertain push (`ipc_outcome_unknown`) and a recovered batch (`ipc_batch_recovered`) carry `commit_outcome: unknown`. |
| Tools | lock_routing, fanout_to_plane, add_keepout_area, delete_vias, rip_up_nets (the rip-up is logged; new `nets_ripped`, `route_log_note` on an after-commit failure), route_path (never the saved-file fallback after a commit), apply_specctra_ses, tidy_routes (restores its checkpoint; gate failures carry `commit_outcome`), update_pcb_from_schematic (a committed sync whose read-back fails says `status: applied_unverified` with `planned`, not a preflight conflict), place_component, add_mounting_hole, duplicate_component, fit_3d_model, replay_route_lock, apply_pin_swaps. |
| `replay_route_lock` (L-R1) | An uncertain push says `commit_outcome: unknown` with `needs_action` (restore_checkpoint), not "nothing was committed". A failure after the write is kind `failed_after_commit` (was `handler_error`); `committed` is false when the checkpoint was restored. |
| `mcp::error::normalize_editor_not_ready` (2a-L1) | Reads `commit_outcome` / `committed` instead of guessing from "applied"/"written". |
| Gate rollbacks | `pcb_routing::compensate`, shared; a rollback that cannot be proven is `unknown`; a proven rollback is rebuilt as text so it never reads as an unreachable KiCad. |

### 2. One pad geometry (F-PAD1, C-M2)
`konnect_sexp::bounds::{PadFrame, pad_frame, PadGeometry, pad_geometry}`. The copper is at the pad position plus the rotated shape offset (`PAD::ShapePos`); the hole stays at the pad position (`PAD::BuildEffectiveShapes`), KiCad 10.0.8 `pcbnew/pad.cpp` 1586-1598, 1161, 1182 (docdb `kicad-10-0-8-pad`). The outline of a trapezoid is its four corners; a custom pad is the convex hull of its anchor and primitives (was the anchor rectangle). `fanout::collect_pads` uses it, so every `CopperPad` consumer does (design_intent, plane_status, routability, route_quality, DSN, pin_swap, rip-up, route_lock, placement). **`CopperPad.center` is now the copper centre** (was the pad position); the drill comes from the geometry's hole.

### 3. Route log (D3)
`route_log::read` parses event by event. A bad event costs that event; it stays in the file as written. A log that is not a JSON list is moved aside to `<stem>.json.corrupt-<unix seconds>` (never overwritten) and a new log starts. **`check_routability` `rip_up_state.log_note`** now also names skipped events and set-aside logs (`route_log::health`).

### 4. Unusable design intent (F-INT1)
A design intent file next to the board that cannot be read used to be treated as "no intent". Now `export_specctra_dsn`, `apply_specctra_ses`, `rip_up_nets`, `tidy_routes` and `route_path`'s independent batch (`drc_gate` with more than one route) refuse: kind `invalid_argument`, field `board`, message "<tool> refused: the design intent beside the board cannot be used (...). ... Nothing was changed", `commit_outcome: not_committed` where the tool is live. `check_routability` runs on and says so (`intent_note`, as before). **`update_pcb_from_schematic`** runs on and adds an action `{"action": "fix_design_intent", "tool": "set_design_intent", "why": ...}`.

### 5. One DRU reader (2c-L3)
`kicad_dru::{parse, length_mm, constraint_rules, condition_names}` serve `NetRules`, the fanout's constraint rules, `route_verdict::dru_groups` (sides A and B), `route_lock`'s clearance and routability's DRU widths. All drop comment lines and read KiCad's units (mm, mil, in, um). No reply shape changes; values read from `mil`/`um` rules that used to be misread are now right.

### 6. G-M2 to G-M5 (Fable second opinion)
| Item | Change |
|---|---|
| G-M2 `export_manufacturing_package` | Runs KiCad's DRC (with the project's rules) twice on the exported board text: with `--refill-zones` and as saved. Errors, unconnected items, or a difference between the two (fills stale) make the package incomplete ("Refill the zones (refill_zones, then save) and export again"). New argument **`require_checks`** (default true); false takes the package anyway and the summary says "UNCHECKED". New reply fields **`board_sha256`, `checked`, `require_checks`, `checks`** (`ran`, `error`, `drc_refilled`, `drc_as_saved`, `fills`: `stale` / `no_difference_found`, `rules`), **`check_file`**; the summary starts "Complete package, checked", "Complete package, UNCHECKED (require_checks false)" or "INCOMPLETE package". New file **`package-check.json`** in the output folder (board, sha256, source, checks, files). |
| G-M3 `update_pcb_from_schematic` | Copies the symbol's "exclude from BOM" and "exclude from position files" to the footprint attributes (instance and definition), as KiCad's updater does (`board_netlist_updater.cpp` ~733-845, docdb `kicad-10-0-8-board-netlist-updater`; netlist property names from `netlist_exporter_xml.cpp` 393-411, docdb `kicad-10-0-8-netlist-exporter-xml`). A difference alone now plans an update. **Behaviour change:** a symbol with `in_bom no` used to be dropped from the sync (its footprint was then treated as not in the schematic); it is now kept and marked. Plan rows (compact) gain **`dnp`, `exclude_from_bom`, `exclude_from_pos_files`**; full rows gain **`exclude: {bom, pos_files}`**. |
| G-M3 `set_symbol_flags` (new tool, `sch_batch`) | `{schematic, edits: [{reference, dnp?, exclude_from_bom?, exclude_from_pos_files?}]}` sets KiCad's `(dnp)`, `(in_bom)`, `(in_pos_files)` on every placed unit, in KiCad's node order (`sch_io_kicad_sexpr.cpp` 775-779, docdb `kicad-10-0-8-sch-io-kicad-sexpr`), one atomic write; a variant's flags are not touched. Reply `{schematic, written, updated: [{reference, units, flags: {name: {from, to}}}], next_step}`. An unknown reference or an edit with no flag refuses (`invalid_argument`, nothing written). |
| G-M4 `check_design_intent` (plane_connection, tie_path / hot loop / crystal local ground) | A pour joins a pad to a via, a through-hole pad or another pad only through its own copper: `tools::copper_path::CopperField` measures the shortest way inside the fill polygons KiCad stored (thermal spokes, slots, necks), on a grid (≤ 400 cells a side, step ≥ 0.05 mm, octile steps, 15 mm reach); when the straight gap is all copper it is used exactly. The straight gap is still reported. Fields: plane_connection `pour` gains **`nearest_straight_mm`, `measure`** (`nearest_plane_via_mm` is now the way through the copper); local joins gain **`pour_path_mm`, `pour_path_grid_mm`, `pour_measure`** (`pour_distance_mm` stays the straight gap). The pass/fail uses the way through the copper; the detail text names both. A via further than 15 mm through the copper is not a candidate. The narrowest width along the way is not measured. |
| G-M5 tie planner | A moving part's pads are tested against pads on its own side (`design_intent` tie clash: `mine.is_none() || !o.smd || o.layer == mine`). |

### Review fix round (independent review, `reviews/review-fixes-2b2-review.md`)

| Item | Change |
|---|---|
| Merge | `review-fixes-2b` (part 1 fix round, 545ed35) merged: `place_live` returns `AfterCommit<IpcFootprint>` and keeps part 1's library extras and keep-outs. |
| H-1 trapezoids | `PadGeometry::outline` and `pad_bbox` had the `+y`/`-y` corner rows swapped. Now KiCad's (`PAD::BuildEffectiveShapes`); all four corners and the box of five trapezoids tested against KiCad 10.0.8 (`konnect-sexp/tests/fixtures/trapezoid/`, the reviewer's oracle). |
| M-1 pour path | 16-neighbour grid (knight moves across copper only): at most 2.7 % long plus about 1.5 grid steps, returned as a band. Exact (band 0) when the straight line is all copper. **Behaviour change:** over the limit by less than the band is `unverified` (plane stub) or `None` (local joins), not `fail`. New fields `pour.nearest_band_mm`, `pour_path_band_mm`; `POUR_MEASURE` text updated. |
| M-2 sync exclusions | Verified against KiCad 10.0.8 `BOARD_NETLIST_UPDATER::updateFootprintParameters` (board_netlist_updater.cpp ~733-845, docdb `kicad-10-0-8-board-netlist-updater`): KiCad sets each of exclude-from-BOM, DNP, exclude-from-position-files from the netlist property and **clears** it when the symbol does not state it. The sync does the same and now shows it before the apply: plan rows `attributes_changed: [{attribute, from, to}]`, diff `attributes_changed {count, footprints}`, and a ready plan that clears an attribute adds `needs_action` `review_cleared_attributes` (tool `set_symbol_flags`). |
| L-1 typed outcome | `place_component_array` (read-back after the commit is `failed_after_commit`), `align_components`, `delete_zones`, `set_footprint_text`, `delete_trace`, BGA fanout apply: `live_failure_reply` / `after_commit_reply`. **Rust API:** `KiCadIpcClient::delete_trace_segment_verified` returns `Result<AfterCommit<Option<IpcTrack>>>`. |
| L-2 rollback text | A compensating deletion that cannot reach KiCad says the items were on KiCad's board when it stopped answering, the saved file has them only if KiCad saved, and where they are now is unknown. **Behaviour change:** `commit_outcome: unknown` (`committed: null`) for that case (was `committed`; `CommitOutcome::of_failed_rollback` treats an unreachable KiCad like an unknown outcome), so the next step no longer says the change is on KiCad's board. |
| L-3 stale fills | Both DRC runs are compared by their findings (category, severity, rule, description, item uuids), not only counts. |
| L-4 export hash | After the plots the board file is hashed again; a changed hash makes the package incomplete and unchecked, naming both hashes. |
| L-5 tests | Kill the reviewer's surviving mutants R-M2, R-M3, R-M4, R-M5, R-M7 (new slot oracle, `fixtures/slots/`), R-M8, R-M12, R-M13. `replay_route_lock`'s push-failure reply is `route_lock::push_failure_reply`; `FaultAfterCommit::wrap_first` fails a command only the first n times. |
| Not-ready normaliser | A rewritten `not_committed` body keeps `commit_outcome` and `committed`. |
| N-1 | `after_commit_reply`'s next step follows the outcome (`not_committed`: the board is back as before). |
| N-2 | A second set-aside of a route log in one second gets `.corrupt-<s>-2`. |
| N-3 | `managed_rule_names` skips rules in comment lines. |

## Review fixes round 3, chunk 1 (2026-12-16)

Findings H-M1 to H-M4, H-L1, H-L2 of the Fable final review (`reviews/rust-full-review/H-fable-final-review.md`). Report: `reviews/review-fixes-3-report.md` in the project repo. Principle: a tool may remove computation, never choice.

| Item | Change |
|---|---|
| H-M1 outcome ledger | `KiCadIpcClient` keeps a `MutationLedger` (`konnect_ipc::MutationLedger`, `KiCadIpcClient::mutation_ledger()`): changes KiCad acknowledged outside a commit (`FlipItems`, `RevertDocument`, `SaveDocument`, `RunAction` answered OK; `CreateItems` / `UpdateItems` / `DeleteItems` with at least one item done by KiCad's per-item answer), commits that held staged changes, changes staged in a commit not ended, an OK item answer that could not be read (unknown), the last acknowledged and the last failed command. `RefillZones` does not count (repeating it changes nothing). A recovery-scoped client shares the ledger. |
| H-M1 `attempt_ipc_write` | Reads the ledger after the closure. A rejected or recovered call after a change is kind `failed_after_commit` (`commit_outcome: committed`, or `unknown` for a change in a commit not ended or a board KiCad stopped serving), with `failed_step` (the failed command, else `after_commit`), `acknowledged_command`, `error.operation` = the write's name; never `not_committed`, never a file fallback. A lost board after a change gets `commit_outcome: unknown`. Covers all 17 production callers (add_zone, set_component_placements, the legacy footprint repair, move/rotate/flip, board outline/size/text, graphic deletion, mounting hole, SVG logo, place_component, footprint update, 3D model fit, sync, pin swap). |
| H-M1 not-ready normaliser | Says "Nothing was done; retry" only for a stated `not_committed`. A body with no outcome still becomes `editor_not_ready` (retry hint) but the message says the reply does not state whether anything changed ("before repeating a write, read the board back"). |
| H-M1 sync | `update_pcb_from_schematic` keeps a refusal that states `committed`/`unknown` (was rewritten into a preflight conflict). |
| H-M2 package folder | The Gerber zip is built last, only for a package with no warning; an incomplete run removes an earlier zip (note, not a warning). An incomplete package writes `INCOMPLETE-DO-NOT-UPLOAD.txt` (summary + warnings) into the output folder; a complete run removes it. Round 2c's "incomplete, no zip" held only for a failed Gerber/drill export: the zip was built before the BOM, LCSC and board-changed checks. |
| H-M2 + H-L1 stamp | `package-check.json` gains `complete`, `warnings`, `file_sha256` (every file, sha256 of its bytes), `board_content_sha256`, `plotted_content_sha256`, `live_matches_saved`. **`board_sha256` is now the saved board file's bytes** (as `sha256sum` prints it; was the canonical hash of the plotted text). The reply gains the same fields and `incomplete_marker`. A live board whose content differs from the saved file (unsaved changes) makes the package incomplete unless the new argument **`allow_unsaved_changes: true`** is given (then a note). A saved file that changes during a live export is a warning. |
| H-M3 fab floors | `apply_fab_rules` writes every JLCPCB rule except the two silkscreen rules with `(severity error)` (KiCad 10.0.8 then reports them as errors whatever `rule_severities` says; kicad-cli oracle `fab_floors_are_errors_whatever_the_project_severity`). The silkscreen rules keep KiCad's severity (JLCPCB clips silk itself; small text is a legibility limit). |
| H-M3 package gate | Counts KiCad errors, violations naming a fab floor rule (for `.kicad_dru` files written before), and the write gate's always-blocking copper faults (`shorting_items`, `tracks_crossing`, `clearance`, `hole_clearance`) whatever their severity. `checks.drc_refilled` gains `counted_as_errors_by_rule` and `warnings_by_rule` (`{rule, custom_rule, count}`); `checks.errors_counted` says what counts. `warnings` now counts only the warnings not counted as errors. |
| H-M4 sync decision | A plan that clears footprint attributes the symbols do not state (`exclude_from_bom`, `exclude_from_pos_files`, `dnp`) has **status `needs_decision`** (was `ready`); `needs_action[0]` is `decide_attribute_changes` with `cleared` and `options` (`keep`: set_symbol_flags then dry-run; `accept`: the apply args with `accept_attribute_changes: true`); `review_cleared_attributes` stays. An apply of such a plan without the new argument **`accept_attribute_changes: true`** is refused (`isError`, status `needs_decision`, nothing sent). With it the dry run is `ready` and its apply action carries the flag. Attributes the symbols set (false to true) need no accept. |
| H-L2 clearance floor | `NetRules::with_dru` records the largest board-wide spacing minimum (`physical_clearance` or `clearance`, no net or class in the condition, may apply to a track); `NetRules::rule` raises a smaller class clearance to it (fan-out, route_path, tie planner, check_routability, pin-swap planning). `export_specctra_dsn` raises untyped structure/class clearances below it (typed ones stay) and reports **`clearance_floor`** `{mm, rule, raised: [[owner, old_um]]}` with a warning. Not changed: `tidy_routes` (fixed 0.2 mm assumption, gated by KiCad's DRC), routability's `fab_s` (the project's `min_clearance`, a what-if figure), `route_lock::clearance_max` (already read both). |

## Review fixes round 3, chunk 2 and the round 3 review fixes (2026-12-16)

Items D5, B-F8, G-M1, G-L1 to G-L5, E-M2, G-M3 (rest), G-M4 (rest), the F-COMMIT1 sweep and the cheap Lows of parts A-F (`reviews/review-fixes-3-design.md` items 1-9), and the findings R3-M1, R3-M2, R3-L1 to R3-L6 of the round 3 review of chunk 1 (`reviews/review-fixes-3-review.md`). Branch `review-fixes-3`, to be merged into `dev`. Report: `reviews/review-fixes-3-report.md` in the project repo.

| Item | Change |
|---|---|
| R3-M1 | `update_footprints_from_library`: a refusal that may have changed the board (`commit_outcome` committed/unknown, e.g. a failed EndCommit) keeps its outcome; it was rewritten into a preflight conflict. `commit_outcome::refusal_may_have_changed_the_board` is shared with the sync. |
| R3-M2 + R3-L1 | The planning floor (`NetRules::with_dru`) takes only `.kicad_dru` rules whose conditions are item types (track/pad/via, any case) and `A.Net != B.Net`, with no `(layer)` clause: rules that hold for every track pair on every copper layer. Others are listed as not applied. Every planner reply (check_routability, export_specctra_dsn, route_path, fanout_to_plane, plan_tie_placement, suggest/apply_pin_swaps) gains `clearance_floor_rules {applied, declined, found, not_applied, note}`. New design-intent field `clearance_floor`: `"dru"` (default) or `"class"` (plan at class clearance; the floor is listed as declined). |
| R3-L2 | `package-check.json` and the reply gain `unsaved_changes_accepted`; the stamp gains `board_sha256_is_of` and `notes`. |
| R3-L3 | A commit that a failed write left open is dropped (`KiCadIpcClient::drop_open_commit`); the reply is then `not_committed` with `dropped_open_commit`. If the drop fails, the unknown reply says the staged item is not on the board and that further commits from this process are refused until it is cleared. |
| R3-L4 | `failed_step` is the first failure after the change (ledger `failed_after_change`), not the last command. |
| R3-L5 | Tests for the untested arms (target failure after a change; a saved file that changed during a live export; every client command classified for the ledger). |
| R3-L6 | The incomplete marker is also written to (and removed from) `gerbers/INCOMPLETE-DO-NOT-UPLOAD.txt`. |
| D5 | A missing `rerouted` in a rip-up echo reads as false; `rip_up_state` carries `"rerouted": false`. |
| B-F8 | `score_placement`: new argument `max_connector_overhang_mm` (default 3.0); `edge_overhangs` entries are `{reference, overhang_mm, max_overhang_mm}`. Pin-level decoupling pairs only nets with fan-out <= 8 or a power net. |
| G-M1 | The vendored proto files are KiCad 10.0.8's 13 files (`embedded_files.proto` added). Every decode-edit-send of an item KiCad sent keeps the fields Konnect did not edit, unknown ones included (`konnect_ipc::wire::reencode_keeping_unknown` / `pack_keeping_unknown`): lock_routing, set_footprint_text, the sync's footprint/pad/field edits, pin swap. A source scan test lists every other `pack_any` of a decoded item. |
| F-COMMIT1 sweep | The `ipc!` tools (pcb_routing, pcb_components) reply with the typed outcome (`failed_after_commit` after a change); modify_trace and route_diff_pair run in one commit (one undo step); fix_connectivity's read-back and batch_rotate_labels say what the file holds after a failure (batch_rotate_labels stops at the first failure: `rotated`, `failed_index`, `failed_reply`); drc.rs uncertain replies carry `commit_outcome: unknown`. |
| G-L1 | `fanout_to_plane`: new arguments `vias_in_large_pads` (`grid` default, or `never`) and `large_pad_mm` (default 2.0); the reply gains `large_pads {vias_in_large_pads, large_pad_mm, default, via_grid_pads, note}`. |
| G-L2 | Tie planner: a tie without `pin` goes to the target's pad on a shared net nearest the part (note `pin_chosen`); a placed pad keeps max(clearance, both parts' mask expansions) from another part's pad (KiCad's solder_mask_bridge test); rule areas with pads or footprints not allowed refuse a place (`blocking: "rule area (keep-out)"`). |
| G-L3 | The grid escape lower bound (which dooms) counts only interior nets with a destination outside the ring. |
| G-L4 | `update_pcb_from_schematic`: `diff.footprints.board_only` lists every unmatched board footprint with `marked_board_only`, `locked` and the choices. |
| G-M3 rest | New tool **`set_footprint_attributes`** (pcb_board): `board_only` ("Not in schematic"), `exclude_from_bom`, `exclude_from_pos_files` on placed footprints by reference, one undo step. 259 registered tools. |
| G-L5 | `NetIslands` joins two pads, and two fills of one layer, where their copper meets, as KiCad's connectivity does (was never pad-pad or fill-fill). |
| E-M2 | `limits.supply_domain` is never "checked" from ST's open pin data (it has no per-pin domain); it names the group's PC13-PC15 pads on parts with VBAT. Swap notes also name unchecked analog, EXTI and supply-domain limits. |
| G-M4 rest | A plane leg's `plane_span_mm` is measured through the plane layer's copper; new `plane_span_straight_mm`, `plane_span_band_mm`, `plane_span_measure`. Over budget by less than the band: unverified. Vias the plane does not join within 15 mm: the straight span, a lower bound, check open. |
| Lows | A-3 checkpoint sidecars from the real board; A-4 the no-board clock resets; A-5 diff_board arcs on numeric nets; B-L2 εr < 1 never modelled; B-L4 a failed rules check is not "not configured"; B-L6 unknown plane spacing is unverified; C-L0 delete_zones refuses an empty filter list; C-L2 the routing gate's project copy reports ignored blocking rules; C-L5 saved-file route_path / tidy_routes replies say `zones_stale`; C-L7 the netclass glob is iterative; D13 one "locked" reading for both Specctra paths; E-L6 `(attr virtual)`; F-L1 backslash net names in assumed planes; F-L2 route_path width / via checks; F-L3 delete_vias tolerance >= 0; F-L4 tie clearance >= 0. Triage of all Lows: the report. |

## Pass 36: macOS, Java, PCBWay, stackups and length tuning

| Item | Change |
|---|---|
| Shorts KiCad hides | On load KiCad gives copper that reaches no pad of its own net the net of the pads it touches. A new track over a stitching via or stub of another net then reads as one net, and DRC reports no short (KiCad 10.0.9). `hidden_shorts` finds the overlap from the nets in the board text and `drc_with_project_rules`, which every gate uses, adds it as `shorting_items`. Tracks, arcs, vias and pads; not zone fills, custom or chamfered pads, or tracks meeting at a net tie. Limit: copper KiCad's editor has already re-netted before the board is read back cannot be told apart. |
| `tune_track_length` (new) | Meander on one straight track, to a length or to match a net. Same acceptance as `tidy_routes` (`route_quality::accept`, `commit_edits_live`). Its tracks are created locked, so `tidy_routes` and the autorouter keep them. A bump keeps a track width from the net's own copper (not from its pours). One segment per call; no differential-pair coupled tuning, and via length is not counted. |
| `set_board_stackup` (new) | Writes a stackup into a closed board file. **This departs from upstream's decision in #716** not to write stackups while KiCad has no live command for it: KiCad holding the board is a refusal, the copper layers cannot change, KiCad must load the candidate, and the file is checkpointed. |
| `apply_fab_rules` `pcbway` | Track 0.1 mm, spacing 0.1 mm, holes 0.15-6.0 mm, annular ring 0.15 mm, legend 0.15 / 0.8 mm, from pcbway.com/capabilities.html (standard table, read 2026-12-21). What that table leaves out is returned as `not_covered` with a warning. |
| Freerouting and Java | `java_path` setting; `check_freerouting` names the Java release the JAR needs and the one found, and is `available` only when routing can start. |
| macOS | KiCad's exporter runs with the Python in KiCad's app bundle; it used the system `python3`, which has no `pcbnew`, so exporting a closed board for Freerouting failed. `fetch_lcsc_model`'s library guard resolves symlinks for folders that do not exist yet. README: KiCad and its API socket are found without a configuration file. |
| Review | Independent review of the diff: findings B1-B6 fixed or documented. Not mutation-tested. `recheck_a_fan_out_chain_of_mapped_items_ends` has a 20 s limit that a busy Mac can miss in a debug build, on `main` too. |

## Pass 37: library, wiring and checking tools

Found while drawing two boards; none of it depends on a particular board.

| Item | Change |
|---|---|
| `create_symbol` name overlap | Facing pin names were only added up when exactly level. An odd and an even number of pins put the rows 1.27 mm apart, so the USB5744's 20- and 17-character names overlapped. Names closer than a line of text (2.03 mm) now share the width, and the top or bottom edge moves out where its names would cross the side pins'. |
| `create_footprint` body | Courtyard and silkscreen cover the pads and the body. `body_x`/`body_y` give the body's centre from the footprint origin; without them it stays centred on the pads. Half a body is refused. |
| `create_footprint` `pad_array` | Ball grids from rows, columns, pitch and pad diameter, with the balls present or missing as names or rectangles (`C3:F6`), JEDEC row letters and an `expected_count` that refuses a wrong total. |
| `batch_connect_to_net` `nets` | Many nets in one read and one write. A pin under two nets is refused before anything is written; a stub that would touch a pin or a stub of another net in the same call is reported and not drawn, whichever comes first. So is a stub over a pin the call does not list; the one-net form still draws it, as `connect_to_net` does, and names the pin in `also_joins`. Limit: contact with wires and labels already on the sheet is not checked, as before. |
| `check_symbol_pins` (new) | A symbol against a CSV pin table, a footprint's pads, or both. A table name matches any one of the names a symbol joins with `/`. |
| `save_project` `board` | Saves the named board, or refuses when KiCad at the configured endpoint does not hold it. |
| Footprint warnings | `batch_place_components` and the two component editing tools compare the pads of a footprint they set with the symbol's pins and report differences. `add_schematic_component` does not. |
| `check_netlist_rules` (new) | KiCad's netlist against the caller's rules. Parts marked DNP never satisfy one; a value or state it cannot read is `unverified`, no rules is `nothing_checked`. A wanted voltage, tolerance or other word the part does not state is `unverified`. Limits: capacitance is nominal, without voltage derating; pull arrays and pull-ups to a supply the rule does not list are `unverified`; a pull through a series chain, or to a net with neither a power pin nor a decoupling capacitor, is listed under `not_judged`, without a verdict. |
| `run_erc` `likely_cause` | Names the logic-output pin behind "power input not driven" and the power-flag conflict. Reads KiCad's English item text; in another language nothing is added. |
| `check_net_pieces` (new) | Missing connections from the copper itself. On a dense 8 MB board: 526, plus 3 loose pieces, against KiCad's 529, and equal net by net wherever KiCad's report (cut at 499) still listed the net. Black-box tested on 28 boards: 27 agreed, and the KiCad 5 one is now refused. A track or via that only abuts is apart, as in KiCad; pads sharing an edge are joined, where KiCad parts two that share one whole edge exactly. Not read in their true shape, and named in `approximations` when a board has them: copper drawings, chamfered pads, pads and vias that differ by layer, dropped rings. Zones that need a refill are read as they are. |
| `list_far_parts` (new) | Straight-line distances; no verdict. |
| `NetIslands` speed | Boxes and a contact test that skips edges which cannot decide (`outlines_meet`, checked against `polygon_distance` on 3,000 random pairs) replace the full distance between every pair. Also used by the routability pre-check and the plane tools. |
| Quoted text | `create_footprint` and `create_symbol` wrote names, descriptions, values and pin names unescaped, so a quote (`0.1" header`) made the file, or a whole symbol library, unreadable. Both now escape, refuse to write what would not parse, and refuse line breaks and, in symbol names, the characters KiCad cannot load (`" \ < > :`). `edit_footprint_pad` renames a pad whose number holds a quote without breaking the file, and `delete_symbol` finds a symbol by its real name whatever the file's indentation. Older than this pass. |
| Reviews | Two independent reviews of the diff (11 and 7 defects, some older than this pass), a stress run and black-box tests against KiCad: fixed, with tests. The stress run found the escaping fault, a non-board file answered as "nothing missing", and 2,000 stubs in one call recomputing every junction per wire (now once per call). |
| Speed on dense boards | The quick contact test replaces the full distance in the plane, routing and intent checks, and each pour's extent is worked out once. |

## Pass 38: file safety, checks that check, and speed

Found by running Konnect's own tools against KiCad. All of it is older than Pass 37. Each defect was reproduced on the Pass 37 build and is gone on this one.

| Item | Change |
|---|---|
| Brackets in text | `replace_component` counted brackets inside quoted text, so a symbol such as `STM32H503CBTx` in the sheet made it write the next definition into the middle of another, and KiCad refused the sheet. `add_schematic_component` answered "not found" for the same symbols: 332 of KiCad's 22,937 have unbalanced brackets in a text. Both now use the string-aware search. |
| Wrong file | A schematic tool given a symbol library or a board rewrote it as a schematic, without its contents, and reported success. Every schematic reader now refuses a file whose root is not `kicad_sch`; the schematic audits too, which answered "0 issues" for a board. |
| Lost edits | `create_symbol`, the bus tools, `copy_routing_pattern` and `set_layer_constraints` overwrote what another process had written since they read the file. They now write only if it is unchanged. `create_symbol` then adds its symbol to the new contents, up to 50 times, and refuses a name the library already has. |
| Quoted text | One escaper, `konnect_sexp::writer::escape_text`, for board text, zone nets and names, mounting holes, net labels, footprints and symbols. It writes a line break as `\n`, as KiCad does; a raw one made KiCad refuse the file. |
| `copy_routing_pattern` | Copied nothing from a board KiCad 10 saved (it looked for two-space indentation), and dropped vias and arcs without a word. It now reads the board's items, takes a track with either end in the region, gives every copy its own id, reports segments, arcs, vias and tracks that leave the region, and maps nets on boards from before KiCad 10 as well. |
| Checks that passed unread | `score_placement`, `check_routability` and `audit_manufacturing` refuse KiCad 5 boards and files that are no board. `validate_sheet_pins` fails on a sheet it cannot read. `audit_manufacturing` looks for something drawn on Edge.Cuts instead of the layer's name, measures the tracks, and lists what it does not check. |
| Speed | `check_routability` and `fanout_to_plane`: which vias lie in which copper area is worked out once instead of for every pad, the grid through a pour only when something is in it, and the joint via search stops at the first pad without a site. Output identical on two dense boards. |
