# Konnect MCP API migrations

Konnect's tool schemas are public API. This file records intentional argument
removals and the supported replacement workflow.

## Unreleased: board text, logo and zone writers write a layer alias under its canonical name (patch release)

`add_board_text`, `import_svg_logo`, `add_zone` and `add_copper_pour` still
accept KiCad's long display names and other spellings `layer_from_name` maps
(`F.Silkscreen`, `F.Courtyard`, `User.Drawings`, `In01.Cu`, ...), but now
write and report KiCad's canonical name (`F.SilkS`, `F.CrtYd`, `Dwgs.User`,
`In1.Cu`). Before, the board-file fallbacks wrote the alias verbatim and
KiCad 10 refused to load the board ("items were found on undefined layers").
The response's `layer` field now echoes the canonical name (#849).

## Unreleased: project-file writers refuse a .kicad_pro that changed mid-edit (patch release)

`set_design_rules`, `set_predefined_sizes`, `create_netclass` and
`assign_net_to_class` now replace the sibling `.kicad_pro` only while it still
holds the text they read. If another call, Konnect server or KiCad program
rewrote it in between, the call returns `conflict` naming the project file and
leaves that newer file untouched; retry to apply the change on top of it. A
file that no longer holds the edit when read back after the write returns
`mutation_outcome_uncertain`. Successful responses are unchanged (#964).

## Unreleased: board file fallbacks refuse a board that changed mid-edit (patch release)

`add_layer` always edits the saved board file. `set_board_size`,
`add_board_outline`, `delete_graphics`, `add_board_text`, `add_zone`,
`add_copper_pour` and `import_svg_logo` edit it when no live KiCad holds the
board. They used to read the file, splice in the edit and replace it
unconditionally, so a save that landed in between (KiCad's autosave, an editor,
another call) was overwritten with an edit of the older read, and the call
still reported success.

The write now goes through only while the file still holds the bytes the edit
was read from. Otherwise the call returns `conflict` with the board in `paths`
and leaves the newer file as it is; reload and retry. If the file no longer
holds the edit when read back after the write, the call returns
`mutation_outcome_uncertain`; reload and inspect the board before retrying.
Successful responses and the IPC path are unchanged (#845).

## Unreleased: board text, logo and zone writers refuse an unknown layer (patch release)

`add_board_text`, `import_svg_logo`, `add_zone` and `add_copper_pour` now
refuse a `layer` KiCad has no board layer for, such as the typo `F.Silk`, as
`invalid_argument` with `field: "layer"`. Before, a live KiCad was sent the
item on `BL_UNDEFINED`, which KiCad 10 does not validate (#237), and the file
fallback wrote the name into the board, which KiCad 10.0.6 then refuses to
load. The refusal comes before KiCad is asked anything or the board is read,
so neither changes. Every name these tools accepted and KiCad also accepts
still works, and the `F.SilkS` default is unchanged. Response shapes are
unchanged (#844).

## Unreleased: `rename_project` refuses a file that changed mid-rename (patch release)

`rename_project` used to read each file it rewrites and write it back
unconditionally. If KiCad or another writer saved one of them in between, the
rename replaced that save with the older copy plus the new name, and reported
success.

It now reads every file before renaming any, and rewrites them in one journaled
transaction that replaces a file only if it still holds what was read. If one
changed, or KiCad opened one under its new name, nothing is rewritten, the
renames are undone, and the call returns `conflict` naming that file under its
old name. Retry the rename. As with other writes, a KiCad lock on a board
returns `unsafe_file_fallback` rather than `conflict`.

Three refusals now come before anything moves:

- KiCad holds one of the files under its old name (a `~NAME.kicad_sch.lck` or
  `~NAME.kicad_pcb.lck` beside it). Its next save would recreate the old name,
  outside the renamed project. Close the project in KiCad first.
- A file cannot be read.
- A `.konnect-transaction-*.json` journal left by an earlier interrupted call
  cannot be recovered. Use `konnect transaction status` to inspect it.

When the outcome cannot be proven, the call returns
`mutation_outcome_uncertain`. This happens when the transaction fails after its
journal was written (the `path` is that journal, and the files stay renamed), or
when undoing the renames fails. Arguments and the success response are unchanged
(#851).

## Unreleased: omitted rectangular symbol pin coordinates are distributed (patch release)

`create_symbol` no longer places every coordinate-less rectangular-unit pin at
one point. On each angle-selected edge (left by default), omitted `y` values
for left/right pins or omitted `x` values for top/bottom pins are spaced at
2.54 mm pitch in input order. Supplied edge-axis coordinates are preserved and
automatic slots avoid them. Repeated physical pin numbers share an automatic
slot on the same edge, preserving intentional graphical stacks.

This shared rectangle behavior applies to `pins`, `units[].pins`, and a glyph
that falls back to a rectangle. Existing body sizing can still move the other
coordinate outward to meet the body; use the returned resolved pin coordinates
for wiring. Custom `graphics` still require explicit coordinates and glyphs
that fit retain their established layout. Tool schemas and response shapes are
unchanged; this does not infer electrical pin roles or redesign a supplied layout.

## Unreleased: project-file writers also refuse while KiCad holds the project (patch release)

`set_design_rules`, `set_predefined_sizes`, `create_netclass` and
`assign_net_to_class` already refused while KiCad held the board. Eeschema
rewrites the project file from its own copy when it saves too, and it holds no
board. So with only the schematic editor open, these tools wrote the
`.kicad_pro`, reported success, and the next schematic save reverted the change.
Measured on KiCad 10.0.5 (#804).

All four now also refuse while KiCad's project lock, `~<project>.kicad_pro.lck`,
sits beside the project file. pcbnew, Eeschema and the project manager each
create that lock while they hold the project. The lock does not say which
program holds it, so the project manager's lock refuses too. The refusal is
`unsafe_file_fallback`, with reason `kicad_project_lock_present`, or
`kicad_project_lock_unreadable` when the lock cannot be inspected. It names the
lock and leaves the project file unchanged.

Close the project in KiCad, or make the change there, and retry. A lock left by
a crash, with no KiCad program running, refuses until it is deleted. Response
shapes are unchanged.

## Unreleased: project-file writers refuse while KiCad holds the board (patch release)

`set_design_rules`, `create_netclass` and `assign_net_to_class` edit the
board's sibling `.kicad_pro`. When KiCad saves a board it holds, it rewrites
that file from its own copy. So an edit made while KiCad held the board was
reported as a success and then reverted on KiCad's next save, with no warning.
On KiCad 10.0.5, all three values went back as soon as `run_drc` with
`sync_live_board` saved the board.

All three tools now run the check `set_predefined_sizes` already runs. While
KiCad holds the board, they refuse and leave the project file untouched. The
check comes before the file is read as well as before it is written, so a call
that would change nothing is refused too: while KiCad holds the board, the file
can be older than what KiCad holds. Close the board in KiCad, or make the
change there, and retry. A KiCad that holds a different board, or none, does
not affect these tools. Response shapes are unchanged (#791).

## Unreleased: `get_board_extents` names what KiCad will not list, and measures text boxes (minor release)

KiCad 10 will not list tables or generators through `GetItems`; it answers
`AS_BAD_REQUEST`. The live read used to skip both without a word, so an answer
read as complete bounds when it was not. It now asks for both on every read and
adds `unavailable_item_classes`, one entry per class it could not measure:

- `{"class": "tables", "reason": "refused", "kiapi_status": "AS_BAD_REQUEST",
  "message": "…"}` carries KiCad's own answer;
- `{"class": …, "reason": "undecodable", "listed_count": n}` is for a KiCad that
  does list a class the bundled protocol has no message for, so the items
  cannot be measured.

A class that Konnect does measure, if KiCad refuses it the same way, is now
named there too, and the rest of the read still answers. It used to fail the
whole read. Any other failure still fails the read. A saved-file answer
carries `unavailable_item_classes: []`, since it lists every item and names
what it cannot measure in `unmeasured_item_counts`.

The saved file now measures text boxes, as KiCad does: their corners, or the
four `pts` KiCad writes for a turned box, plus half the stroke width whether or
not the border is drawn. Text overflowing the box does not count. Board text
boxes move from `unmeasured_item_counts` to `measured_item_counts`
(`text_boxes`). Footprint text boxes count toward their footprint's box, except
on `Cmts.User`, `Dwgs.User`, `Eco1.User`, `Eco2.User` or a private layer, and
`footprint_text_boxes` is gone from `unmeasured_item_counts`. A saved-file
extent can therefore grow where a board has text boxes.

A footprint point or a via layer whose `size` is present but unreadable is now
skipped and counted in `skipped_item_count`. The point used to take the 1 mm
default, and the via used to keep its base diameter (#688).

## Unreleased: `update_pcb_from_schematic` places footprints with their library data (patch release)

Footprints that `update_pcb_from_schematic` added used to reach the board with
only their pads, drawings and Reference/Value fields. Everything else the library
footprint carries was left at its default:

- the mounting style (`smd`, `through_hole`) and exclusion flags from `(attr …)`;
- the description and keywords;
- every 3D model.

As a result, KiCad treated each synced part as unspecified. `export_3d` with its
default arguments left all of them out of the STEP, and KiCad's DRC flagged each
one as `lib_footprint_mismatch`.

A footprint the sync adds now carries all of these from its library. DNP still
comes from the schematic, overriding a library `dnp`, as in KiCad's own Update
PCB from Schematic.

The post-apply readback also checks each footprint's instance attributes and 3D
model files against what was sent. The attributes are the mounting style,
`board_only`, `exclude_from_pos_files`, `exclude_from_bom`,
`allow_missing_courtyard`, `allow_soldermask_bridges` and `dnp` (DNP as finally
sent, after the schematic's override). A difference is reported in `diagnostics`
as `board_readback_differs`, the same way a changed drawing count is reported.

`update_footprints_from_library` uses the same readers, so it now accepts a 3D
model hidden with KiCad 10's `(hide yes)`. 16 models in KiCad 10.0.5's own
library are written that way, and the refresh used to refuse those footprints.
Both tools now refuse a model whose `(opacity …)` is present but not a number,
where it used to be read as fully opaque. An absent opacity still defaults to
fully opaque.

Library properties (Datasheet, Description and custom fields) and each field's
layer and visibility are not part of this change (#789).

## Unreleased: grid-snapped coordinates are written as KiCad writes them (patch release)

A point snapped to the 1.27 mm grid is now rounded to the six decimals KiCad
writes. `bulk_move_schematic_components` used to write a symbol at
132 × 1.27 as `(at … 167.64000000000001 …)` and report the same value as
`placements[].new_y`. It now writes and reports `167.64`, and `add_wire`'s
`added_wire` echo is rounded the same way. The values differ by less than
1e-12 mm; nothing else in the request or response changes (#744).

## Unreleased: `open_schematic_viewer` reports a viewer that exits during startup (patch release)

`open_schematic_viewer` used to return `launched: true` as soon as the viewer
process spawned, even when it crashed straight away, for example on Linux with
no `DISPLAY` or `WAYLAND_DISPLAY`. It now watches the viewer for one second. If
the viewer exits in that time, the call is an error whose message gives the exit
status and the last 20 lines of the viewer's stderr, each cut to 500
characters. A viewer that is still running after that second gets the same
successful response as before. Every successful call now takes about one second
longer, and on the stdio transport no other request is answered during it.

The viewer no longer inherits the server's stdin and stdout, which carry the
stdio transport's JSON-RPC stream. Its stderr is read by the server and written
to the server log as `schematic_viewer` warnings, so that output now stops when
the server exits (#702).

## Unreleased: `get_board_extents` reads the live board and measures every item (minor release)

`get_board_extents` used to ask KiCad for the box of an empty item list.
KiCad 10.0.5 answers that with no boxes on every board, so the IPC branch never
answered. The tool then discarded the failure and answered from the saved file,
using only top-level `gr_line` endpoints and footprint anchor points (#688).

It now lists each class of board item and has KiCad measure every one in
`BBM_ITEM_ONLY` mode, which leaves footprint text out. It reads through the same
board-source contract as `get_layer_list`:

- **New argument:** an optional `board_source` (`auto`, `live`, `saved`). The
  default, `auto`, answers from KiCad when it holds the board.
- **When KiCad holds the board but cannot complete the read,** the call is
  refused rather than answered from a file that may be older than the editor.
- **The saved file is measured the way KiCad measures a live board:** pads,
  graphics with stroke width, tracks and arcs with width, vias and zone outlines.
  It agrees with KiCad item by item on its demo boards.
- **What the file cannot be measured for, it names:** board text, dimensions,
  text boxes, targets and the like are counted in `unmeasured_item_counts`.

Response changes:

- **New fields:**
  - `item_count`;
  - `measured_item_counts` and `unmeasured_item_counts`, objects keyed by item class;
  - `skipped_item_count` (unreadable items in the saved file);
  - `shared_kiid_count` (items KiCad listed under a KIID it had already listed);
  - `sources` (`{"bounds": "ipc"}` or `{"bounds": "saved_board"}`);
  - `source_evidence`.
- **`source`** still reads `ipc` or `file`.
- **A board with no items** now returns `null` for `x_min`, `y_min`, `x_max`,
  `y_max`, `width` and `height`, with `item_count: 0`. It used to return a zero
  box with `source: "empty"`.
- **Values change:** a saved-file answer now includes pads, tracks, vias, zones
  and stroke widths, so it is usually larger than before; a live answer is
  KiCad's own measurement.

`update_pcb_from_schematic` measures the live board the same way, and stages new
footprints 5 mm to the right of it. It used to stage them beside the page origin
(0, 0), because it read KiCad's empty answer as an empty board. Staged positions,
and therefore `plan_revision`, differ from plans computed before this change.
Apply already requires a fresh dry run.

`update_pcb_from_schematic` stages the footprints it adds beside the same live
measurement, and now says what that measurement covered. Its dry-run and apply
responses gain `staging`:

- `basis` is one of:
  - `complete_geometry`: every class was listed and measured;
  - `partial_geometry`: staged beside what KiCad measured, without the classes
    listed below (on KiCad 10.0.5, every board's tables and generators);
  - `empty_board`: every class was listed and none held an item;
  - `no_measured_geometry`: nothing was measured, but some classes could not
    be listed, so the board is not known to be empty. Staging starts at the
    origin.
- `unavailable_item_classes` uses the same shape as `get_board_extents`.

`staging` is `null` when the sync was refused before it read the board. It
never refuses a sync: staging is a starting position.

## Unreleased: `check_freerouting` reports where it searched (minor release)

The `jar_path` argument of `check_freerouting` and `route_specctra_dsn` was
described as "uses config default", but no Freerouting setting exists. Both
descriptions now list where discovery looks, in order: the directories named
by `KICAD10_3RD_PARTY`, `KICAD9_3RD_PARTY` and `KICAD8_3RD_PARTY`; the KiCad
10.0, 9.0 and 8.0 plugin folders `$HOME/Documents/KiCad/<version>/3rdparty/plugins`,
`$HOME/.local/share/kicad/<version>/3rdparty/plugins` and, on Windows,
`$USERPROFILE/Documents/KiCad/<version>/3rdparty/plugins`; `freerouting.jar` in
the server's working directory; `/usr/local/lib/freerouting` and
`/opt/freerouting`; then every directory on `PATH`. The search and both
descriptions are built from the same table of places, and the search itself is
unchanged.

When nothing is found, `check_freerouting` adds `searched_locations`: one
entry per location visited, with `kind`, `location_path`, `max_depth` and
`exists`, read from the server's own environment. `location_path` is always
absolute: a relative value from the environment is reported against the
server's working directory, where the search reads it. A location reached twice, such as the
`Documents` plugin folders when `HOME` and `USERPROFILE` are the same
directory, is searched once. When `jar_path` is passed and is not a file, it
reports `checked_path` and says so instead of giving download advice.
`route_specctra_dsn` now refuses such a `jar_path` with `file_not_found` naming
the path, where it used to answer "install Freerouting or pass jar_path"
(#787).

## Unreleased: `suggest_jlcpcb_alternatives` matches KiCad footprints and ranks by library type (minor release)

`suggest_jlcpcb_alternatives` used the last `_` segment of the footprint ID as
the package, so every standard KiCad footprint (`C_0402_1005Metric` becomes
`1005Metric`) matched nothing and returned `[]`. It now maps the footprint to
the package names LCSC uses: two-terminal chip parts to their imperial size
(`0402`), named discrete packages through a measured alias table (`SOT-23`,
`SOT-223`, `SOD-123`, `SMA` and others), and SOIC, SOP, TSSOP, MSOP, SSOP,
quad flat and leadless ICs by pin count and body size. Packages are compared
exactly, so `0402` no longer also matches `0402x4` arrays. A value without a
library prefix is still taken as LCSC's own package name, so `footprint: "0402"`
keeps working. A library footprint with no known LCSC package is refused with
`invalid_argument` on `footprint`, where it used to return an empty list.

The value now matches as a whole value in the description or the
manufacturer part number: no digit or `.` may come directly before or after
it. `10k` used to match `110kΩ` and `510kΩ`, and `20pF` matched `220pF`. Unit
spellings are not converted; `100nF` does not find `0.1uF`. An empty value is
refused.

Results used to be ordered by price alone. Parts with fewer than `min_stock_count`
units in stock (new, default 100) are now excluded. The rest are ranked Basic,
then Preferred, then Extended when `prefer_basic` (new, default true) is on,
then known price before unknown, price ascending, stock descending and LCSC
number. A stored price of 0 is treated as unknown (#582): it sorts after every
known price, and `max_price_usd` excludes it. The response adds
`package_match` (the rule and the LCSC names searched), `value_match`,
`ranking` (the criteria and the effective settings), `count`, `matched_count`
and `exclusions`, which counts the parts the stock floor and the price limit
removed (#785).

## Unreleased: `konnect init` refreshes stale Claude hook matchers (patch release)

A hook's `matcher` is built from the tool registry, so it changes when a board
tool is added, renamed or reclassified. `konnect init` used to skip any hook
whose command was already in `~/.claude/settings.json`, leaving an older
install matching the old tool set. It now rewrites the matcher of an entry that
holds only Konnect's handler. When a user handler shares that entry, Konnect's
handler moves to a new entry with the current matcher, and the user's handler
keeps its own. An install whose matcher is already current is not rewritten.
Extra copies of Konnect's handler, such as a hand edit can leave, are removed
so that each hook runs once.
The `Hooks: N entries patched` count now includes refreshed entries and a
removed legacy handler, so it is non-zero whenever the hook settings changed
(#739).

## Unreleased: `create_schematic` and `set_schematic_page` move to `sch_hierarchy` (minor release)

`create_schematic` and `set_schematic_page` move from the `sch_components`
toolset to `sch_hierarchy`. Both act on a whole sheet file rather than on a
symbol: one creates the file, the other sets its paper size and orientation.
Their names, arguments and responses are unchanged.

A client that loads only `sch_components` and then calls either tool now gets
`toolset_not_loaded` naming `sch_hierarchy`; load that toolset as well. With
`auto_load_toolsets` enabled the call loads it automatically, as before.

`sch_components` drops to 18 tools and `sch_hierarchy` rises to 14. The two
freed slots leave room under the 20-tool toolset cap for a symbol-mirroring
tool (#450).

## Unreleased: autonomous placement apply retired and decoupling evidence narrowed (#754)

`auto_place_from_schematic` is now a deprecated diagnostic planner only. Its
default dry-run still returns the deterministic proposed layout and placement
scores, with `applied: false`, `plan_status: "blocked"`, and a reason explaining
that autonomous whole-board mutation is retired. Passing `dry_run: false`
returns structured `plan_blocked` before any board write. Callers should make
small, explicit `move_component` operations, read the requested board back
after each batch, and run placement scoring and DRC before continuing.

`score_placement` no longer treats a shared ground rail as proof that a
capacitor decouples the nearest IC. A decoupling-distance deduction now requires
the capacitor and IC to share a non-ground net used by no more than eight
distinct references. The response adds `decoupling_associations`, which names
the qualifying net and its fanout, and `unproven_decoupling_caps`, which explains
why no conservative association was made. The existing `uncoupled_caps` field
is retained for compatibility. Scores can therefore increase on boards whose
previous apparent cap-to-IC pairing was supported only by a board-wide rail.

The deprecated `refine_placement_force_directed` planner continues to block
non-improving plans, including score ties. Use explicit moves when a
score-neutral change is justified by design intent rather than weakening this
safety gate.

## Unreleased: bounded schematic-transfer create groups (#658, terminal increment)

`update_pcb_from_schematic` now sends creates in ordered groups of at most 32
footprints. All groups and updates remain inside one recovery-enabled KiCad
commit: successful publication produces one Undo entry. Applied counts are
reported only after the whole transaction publishes. The first rejected,
malformed or late response stops the apply; there is no automatic group retry
or partial publication. Known failures drop the transaction; bounded late-reply
recovery and unknown-outcome reporting remain as described below.

This is an item-count bound, not a request-byte bound or a guarantee against
KiCad listener limits/timeouts. There is no new input, general timeout setting,
automatic publish-on-readback, or change to other creation tools.

Live acceptance on KiCad 10.0.6 / Windows created 70 real-footprint instances
in 32/32/6 groups, observed all references, and verified one native Undo restored
the entire pre-apply serialized board. Redo restored the entire published state;
a final Undo left the disposable board unchanged. The ignored regression is
`sync_chunk_live_one_undo_restores_entire_board`; run it only with a disposable
sole open board identified by `KONNECT_LIVE_CHUNK_BOARD`. Its native action names
are version-specific test probes, not a new production API.

## Unreleased: unknown IPC outcomes (#658, first increment)

A delivered IPC request whose receive fails, whose envelope cannot be decoded,
or whose status is missing is no longer reported as a KiCad rejection. A failed
transaction rollback also makes the outcome unknown and preserves the original
error. Shared live-board reads/writes return an error with
`error.kind: ipc_outcome_unknown`, `error.board_state: unknown`,
`error.retry_safe: false`, and `error.reason`. `update_pcb_from_schematic`
preserves this error instead of converting it to a preflight `conflict`.

Do not retry a mutation or edit the saved file on this result. Inspect and
reconcile the requested live board first: some or all of the mutation may have
been applied. Konnect does not send a blind transaction drop after an uncertain
operation or publish. The diagnostic includes the known commit identifier, but
does not claim a successful rollback. Known API refusals retain their existing
classification and ordinary failed batches still attempt a drop.

The second increment opts only `update_pcb_from_schematic` into bounded
late-reply recovery. It captures the serialized live target before beginning
the transaction. One receive remains alive for the ordinary 30-second window
plus a 30-second recovery allowance; NNG cancels the request if the receive
itself times out, so Konnect does not cancel at the ordinary boundary or resend
the request. A reply arriving after the ordinary window aborts the apply.
The remaining recovery allowance is shared by exact-target checks, dropping
the known commit, and observing a fresh serialized snapshot. Confirmed drop
plus a byte-identical snapshot of the same document returns an **error**, not
success: `error.kind: ipc_batch_recovered`, `board_state: unchanged`,
`drop_confirmed: true`, `retry_safe: false`, and `reason`.

No reply, malformed envelope, failed drop, changed target, unequal snapshot,
or exhausted recovery budget remains `ipc_outcome_unknown`. A late publish
reply never triggers an automatic drop. Request-timer resends are disabled
on this scoped client; NNG peer-disconnect retransmission is not an exactly-once
guarantee. Neither outcome authorizes automatic retry or saved-file fallback.
Other tools keep their existing timeout. No new tool or timeout setting is
introduced. Chunking and its live one-step-undo evidence remain tracked in
#658, which this partial increment does not close.

## Unreleased: sheet-pin geometry findings

`validate_sheet_pins` keeps its read-only `issue_count` / `issues` response,
and now counts stored sheet pins whose position disagrees with their
rotation-selected edge or lies past its corner. New geometry entries have
`kind: pin_position_mismatch` (or `invalid_pin_rotation` when no edge is
identified), `schematic`, `sheet`, `file`, `pin`, `stored_position`,
`expected_edge`, `error`, and `recovery`. An expected edge names its side,
fixed axis/coordinate and the other axis's finite span. An invalid rotation
has no expected edge. Existing label-name and missing-child findings remain.

Inspect these findings before loading/resaving in KiCad: KiCad may relocate
an inconsistent pin onto another pin and join their nets without an ERC
warning. Correct the intended side/position explicitly with `edit_sheet_pin`
and verify the netlist. The validator does not modify either schematic, and
the existing add/edit behavior when `side` is omitted is unchanged (#687).
## Unreleased: reading the board's physical stackup (minor release)

The `pcb_board` toolset adds `get_board_stackup`. It reads the physical
stackup of the board KiCad holds open through `GetBoardStackup`: each layer's
type, thickness and material, dielectric εr and loss tangent, the copper
finish, impedance control, edge settings, and the board thickness KiCad
computes from the stack.

`findings` lists fabrication values the board leaves unspecified and, when the
optional `expected` stackup is given, every value that differs from it. The
tool is read-only and requires the requested board to be open in KiCad; it
never reads the board file in its place. KiCad 10 declares
`UpdateBoardStackup` but does not implement it, so changes are made in Board
Setup (#716). This is an additive tool and response surface planned for the
next minor release.

## Unreleased: installed guidance drift is reported (minor release)

`get_installation_info` adds a `guidance` object (#728). From the standalone
binary it holds `probe_status: "ok"`, `bundle_version`, and one entry each for
`claude` and `codex`: a `state` (`not_installed`, `current`, `out_of_sync`),
the install `marker` (`path`, `version`, `legacy`) or `null`, and per-item
`files` and `hooks` whose `status` is `current`, `different`, `missing`, or
`unreadable`. A `different` hook adds a `reason`: `legacy_handler` or
`other_executable`. `marker.version` is `null` when the marker is not a plain
version string. A client with no marker and no installed file is
`not_installed` even if hooks remain, since `uninstall` removes only the hooks
of the binary that runs it. An embedded or library server reports
`probe_status: "not_available"`.

The server checks each client once per installed guidance version, identified
by the install marker alone. A new binary over the same marker does not
rescan. The first start for a marker scans and records the
state in `~/.konnect/.guidance-checked-claude` or `.guidance-checked-codex`.
`konnect init` and `konnect uninstall` delete that client's record, so a
re-init with the same version is checked again.
Each client entry carries `checked`: `now` when this process scanned, or
`earlier` when it reuses the record. An `earlier` entry has `state` and
`marker` but no `files` or `hooks`.

The `initialize` result gains `instructions`, present only on the first
`initialize` after a scan that found a client `out_of_sync`. It holds one line
per such client, naming the marker version and the `konnect init` command to
run. Later starts with the same install marker omit it.

`konnect status` prints `[current]`, `[different]`, `[missing]`, or
`[unreadable]` for each skill file, agent, and hook in place of `[+]`/`[-]`,
and a closing `Guidance:` state line.

Nothing is installed or rewritten; the only files written are the two
records. A differing file is not classified as stale
or user-modified, because the version-only marker cannot tell them apart.

## Unreleased: opt-in custom fields in `batch_edit_schematic_components` (minor release)

`batch_edit_schematic_components` adds an optional `create_missing` boolean,
defaulting to `false`. Existing calls remain update-only. When it is `true`, a
missing custom field from an edit's `fields` object is created on every placed
unit of that component; a field already present on some units is updated there
and created on the remaining units in the same atomic file write.

Built-in properties remain update-only, and `Reference` cannot be routed
through `fields`. Custom field values must be strings. Duplicate assignments to
the same component and field are skipped after the first and reported in
`errors`, preserving the tool's existing partial-batch response contract.

Each successful field result adds `updated_units` and `created_units`; each
component result adds `updated_fields` and `created_fields`; the top-level
response adds `updated_unit_copies` and `created_unit_copies`. The existing
`updated_count`, `updated`, and `errors` fields keep their meanings.

## Unreleased: placed-footprint 3D-model editing (minor release)

The `pcb_components` toolset adds `set_placed_footprint_models`. It can inspect
the ordered 3D-model entries on one exact placed footprint, then append,
replace, or remove one zero-based entry. Every mutation requires the exact
`models_revision` returned by a current inspection and updates the complete
parent footprint through live KiCad IPC in one undo step.

Each model carries its path, offset, rotation, scale, visibility, and opacity.
Success is derived from a fresh readback; a changed precondition is refused as
`stale_target`, and an unconfirmed post-mutation state is reported as
`mutation_outcome_uncertain`. The tool requires the requested board to be open
in KiCad and never rewrites the board file behind the editor. This is an
additive tool and response surface planned for the next minor release.

## Unreleased: `route_pad_to_pad` reads its pads from the live board (patch release)

`route_pad_to_pad` wrote its tracks to the board open in KiCad but read the two
pad positions from the saved `.kicad_pcb`. After any unsaved move, including
one made by `move_component`, the track ended where the pad had been and the
call still reported `routed: true` (#700).

Both pads are now read from the board open in KiCad, the same lookup
`get_component_pads` makes first. The response adds `source: "ipc"`, and
`from` / `to` carry the live coordinates the tracks were drawn between. The two
segments of an L-bend are sent in one `CreateItems` rather than two. Arguments
are unchanged.

A footprint that is in the saved file but not on the live board is refused
with `Footprint 'X' not found on the board open in KiCad`, and a missing pad
with `Pad 'N' not found on 'X'`. Both are tool errors, and no track is written.
Before, the first case routed to the saved position, and a pad missing from
the file failed as an unclassified error rather than a tool result.

## Unreleased: `side` on the sheet-pin tools (minor release)

`add_sheet_pin`, `edit_sheet_pin`, and `import_sheet_pins` take one optional
`side`: `right`, `left`, `top`, or `bottom`, written as the KiCad rotations
`0`, `180`, `90`, and `270`. KiCad reads a sheet pin's edge from that rotation,
so `top` and `bottom` were unreachable: `add_sheet_pin` and `edit_sheet_pin`
had no rotation input at all and always wrote `0`, and `import_sheet_pins.side`
accepted only `right` and `left`.

Omitting `side` keeps the existing behavior exactly — the pin is written at
rotation `0`, on the right edge, and its position is not checked. **No existing
call changes meaning**, and nothing a caller could do before is refused now.

Supplying `side` also selects validation. The position is checked against the
named edge on both axes — the coordinate the edge pins the pin to, and the span
it runs along, corners inclusive — and a point that is not on it is refused with
`invalid_argument` naming the offending axis, before anything is written. Such a
point was previously written and then relocated by KiCad on load, so a caller
that starts passing `side` can see a refusal where it used to see a success
whose file did not describe the pin the editor showed. Surfacing that is what
the argument is for; omit `side` to keep the old behavior.

`import_sheet_pins` stacks a `top` or `bottom` import along the edge in x, as a
`right` or `left` import stacks down it in y, and continues after the pin that
reaches furthest along the edge it was given rather than after every pin on the
sheet or after a count of them — an edge holding pins in slots 1 and 3 is filled
through slot 3, so the import takes slot 4 and the gap at slot 2 is left alone.

**This can refuse an import that previously succeeded.** A single pin sitting on
an edge's last slot fills it through that slot while every slot before it stays
empty; the import continues after the furthest pin rather than filling the gap,
so it now returns an error where it used to place pins into the free space. The
refusal says how many slots below the outlying pin are empty and names moving or
deleting that pin as the remedy, rather than sending the caller to `edit_sheet`.
An imported pin is never written onto a coordinate something already stands on.
The stack still continues after the furthest pin genuinely on the edge rather
than filling gaps below it, but any slot already occupied is stepped over — by a
pin the rotation cannot attribute to an edge, by one `edit_sheet` stranded past
the end when it shrank the sheet, and by the corner KiCad would clamp such a pin
back onto. A count of those pins is not enough: it says how many to step past,
not where they are, so an import of several labels used to walk onto them.

Edge capacity is measured with the same slack the slot arithmetic uses. A span
that is an exact number of slots long does not divide to an exact integer once
it has been through a subtraction, so an edge could be judged one slot shorter
than it is — which decided whether a pin counted as being on the edge at all,
and so whether an import could overwrite it. It
derives every position itself, so it validates every one of them against that
edge before it writes any: an import that would run past a corner is refused
entire, with nothing written, rather than letting KiCad clamp the overflow onto
the corner. A sheet whose labels no longer fit on one edge therefore returns an
error where it previously returned success over a silently relocated pin.

Response `x`, `y`, and `side` are derived from the sheet pin read back out of
the committed file rather than echoed from the request; `import_sheet_pins`
reads `side` off a pin it actually saved and reports `null` when it saved none.

`edit_sheet_pin` gains `changed` and `requested_fields` next to the existing
`changed_fields`, matching `edit_sheet`. `changed_fields` now carries `side`
only when the rotation actually differs, so restating the edge a pin is already
on is reported as the no-op it is and commits nothing. The other fields keep the
behavior they had. Existing response fields keep their names and their meanings.

No tool, argument, or existing response field was renamed or removed. This
additive schema and response change is planned for the next minor release.

## Unreleased: `batch_connect_to_net` takes `connect_to_net`'s placement options (minor release)

`batch_connect_to_net` could only put a local label on each pin endpoint.
`connect_to_net` draws a wire stub, lets the caller choose its direction and
can place a global label, so a sheet built with the batch tool looked
different from one built pin by pin (#701).

The batch tool now takes `stub_length`, `direction` and `label_type`. Each one
applies to every pin in the call, and an explicit value places exactly what
`connect_to_net` places with the same value. The defaults keep the old output:
`stub_length: 0` (label on the endpoint, no wire), `direction: "auto"` and
`label_type: "net_label"`. `stub_length` must be `0` or more. Unlike
`connect_to_net`, `0` draws no wire at all rather than a zero-length one.

Each pin gets its own stub wire. Where a label of the net already sits at a
stub's end, from the file or from an earlier pin in the call, the batch reuses
that label instead of stacking a second one. An entry is `deduplicated` only
when the pin's wire and label both already exist.

`net` is accepted as an alias of `net_name`. Giving both with different values
is refused with `invalid_argument` on `net`, and nothing is written. Giving
neither is `invalid_argument` on `net_name`, as before.

A call that uses the defaults gets the same response as before. When any
option differs from its default, each `added` entry also reports `direction`,
`label` (`x`, `y`, `rotation`) and, for a drawn stub, `wire`. The top level
then also reports `stub_length` and `label_type`.

## Unreleased: `reload_server` and `get_installation_info` follow a replaced binary on Linux (patch release)

On Linux, once an update replaced the file at the serving binary's path,
`/proc/self/exe` gained a ` (deleted)` suffix. Both tools used that path
literally: `reload_server` failed with "could not open the Konnect binary at
… (deleted)", and `get_installation_info` reported
`binary_on_disk.probe_status: "launch_failed"` (#699).

When that suffixed path does not exist, both now use it without the suffix,
which is the installed path holding the update. `reload_server` probes and
loads that file under its existing version checks. `get_installation_info`
reports it as `runtime.executable_path` and probes it for `binary_on_disk`, so
`newer_than_running` reflects the pending update. Other platforms, and a
Linux binary that was not replaced, are unaffected.

## Unreleased: an omitted reference keeps the library prefix (patch release)

`add_schematic_component` and `batch_place_components` wrote a bare `?` when
the caller passed no `reference`, dropping the library symbol's prefix.
`annotate_schematic` then numbered the symbol `1`, and a `#`-prefixed symbol
such as `power:PWR_FLAG` lost the `#` that keeps it off the board (#669).

The default is now the library `Reference` property plus `?` (`R?`, `#FLG?`),
as eeschema places a symbol, so annotation yields `R1` and `#FLG01`. It
appears in the written symbol, its `(instances …)` records and the response's
`fields.Reference`. A library symbol with no `Reference` property still gets
`?`. An explicit `reference` is unchanged, and so is `batch_place_components`'
failure entry, which still reports `"reference": "?"` for an entry that named
none.

## Unreleased: `run_erc` reports coordinates that can be found on the sheet (minor release)

KiCad's ERC **JSON** writer divided every violation coordinate by 100, from
the release that introduced it (8.0) through 10.0.6: it formatted schematic
internal units through `pcbIUScale` (1e6 IU/mm) where the text report used
`schIUScale` (1e4 IU/mm). `run_erc` reads that JSON, so a pin
`get_schematic_pin_locations` puts at `(100.33, 104.14)` came back from
`run_erc` at `(1.0033, 1.0414)` — a location that cannot be found on the sheet
(#541). Upstream fixed it in `6d8e1fe` for KiCad 10.0.7
([kicad#25582](https://gitlab.com/kicad/code/kicad/-/issues/25582)).

`run_erc` now checks the `kicad_version` the report states — the binary that
wrote those numbers — and says what it did in a new `coordinates` object:

- `status: "corrected"` — an affected version wrote the report; every `x`/`y`
  was multiplied by 100, and `scale_applied` says so. This is the change a
  caller sees: coordinates from KiCad 10.0.6 and earlier are now 100× larger,
  and match `get_schematic_pin_locations` for the same pin.
- `status: "verbatim"` — KiCad 10.0.7 or newer wrote it; coordinates are
  KiCad's own, untouched.
- `status: "withheld"` — the version could not be placed on either side of the
  fix (no `kicad_version`, an unrecognized one, or a development build, whose
  version cannot date it against the fix). No `x`/`y` is reported at all;
  KiCad's raw numbers ride along as `kicad_reported_x`/`kicad_reported_y` on
  the violation and on each item, deliberately under a name that is not a
  location. `coordinates.reason` says why.

`run_erc`'s optional `output` file changes with it: it used to hold the
filtered violation array alone, and now holds the whole response — the same
JSON the tool returns, with `violations` under that key beside `coordinates`.
That file is the copy handed to another tool or another person, so it must not
carry a coordinate without the block saying what the coordinate is worth. A
consumer of that file reads `<file>.violations` where it used to read the
top-level array.

One case the boundary cannot see: a KiCad built from the 10.0 branch between
the 10.0.6 release and the 10.0.7 one carries the fix but still stamps its
reports `10.0.6`, because `kicad_version` comes from `KICAD_SEMANTIC_VERSION`,
which upstream leaves at the last released version until the release commit
bumps it. Such a build reports correct coordinates and `run_erc` will multiply
them by 100. Nothing in the report distinguishes it from the affected release.
Released KiCad builds are unaffected, and only released builds are the
supported contract: an in-between branch build is outside it (maintainer
decision on #541). If you run a self-built 10.0-branch KiCad, check `coordinates.kicad_version` against your own build and treat a
`"corrected"` status from it as the one case where the correction is wrong.

`pcb drc` has its own report writer and never carried the defect, so
`run_drc`, `get_drc_violations` and every DRC coordinate are unchanged.

A caller that compensated for the scaling itself must stop: read
`coordinates.status` instead, and multiply only when something else says to. A
caller that reads `x`/`y` unconditionally must handle their absence when
`status` is `withheld` — where it previously received a number that could be
off by 100× with nothing saying so. KiCad scales the lengths quoted inside its
own violation *text* the same way ("Horizontal Wire, length 0.1270 mm" for a
12.70 mm wire); Konnect does not rewrite KiCad's prose, and
`coordinates.reason` states that.

## Unreleased: `run_erc` refuses a report it does not recognise (patch release)

`run_erc` decoded kicad-cli's JSON report leniently: a missing or wrong-typed
`sheets` array produced an empty violation list, and a sheet without a
`violations` array was skipped. Zero violations is what a clean schematic looks
like, so a report Konnect did not recognise — the configured `kicad_cli` not
being KiCad's, a wrapper script, a truncated file, a future schema — was served
as `total: 0, errors: 0, warnings: 0` (#581). `run_drc` already refused the
equivalent DRC case.

`run_erc` now returns an error that says what was wrong: no `sheets` array
(naming the top-level keys it found), an empty `sheets` array, or a sheet with
no `violations` array (naming the sheet). kicad-cli writes all three for every
schematic; a blank sheet still reports its root with `"violations": []`
(measured on 10.0.5), so a real ERC run is unaffected. Fields the schema leaves
optional (`items`, `pos`, `uuid`) stay optional. No argument or success-path
response field changed.

## Unreleased: placement stops trusting the outline's bounding box (minor release)

`score_placement`, `auto_place_from_schematic` and
`refine_placement_force_directed` treated every Edge.Cuts outline as its
bounding box (#594). On a concave, notched, rounded, rotated or
multi-boundary board, a part could sit inside the bounding box but off the
board and still score as inside it, or be placed there.

Konnect now classifies the outline. It is `rectangular` only when it is
provably an axis-aligned rectangle: a single `gr_rect`, a four-vertex
`gr_poly` whose edges are the rectangle's four sides in order, or four
`gr_line` segments that are its four sides, each once. Any other outline
that parses is `unproven`, and there is no containment engine for those
shapes: the bounding box is reported as advice, never as proof.

- **`score_placement`** adds `outline_shape` (`"rectangular"`, `"unproven"`
  or `"missing"`) and `outline_unproven: bool`. On an unproven outline the
  `outside_outline` hard failure and the connector-edge check are skipped,
  and the verdict is the new `outline_unproven` instead of `pass`. Verdict
  precedence is `hard_fail`, then `outline_missing`, then
  `outline_unproven`, then `pass`. A rectangular outline scores exactly as
  before.
- **`auto_place_from_schematic`** and **`refine_placement_force_directed`**
  refuse an unproven outline with `error.kind: "plan_blocked"`, naming the
  operation and the advisory bounding box, whether `dry_run` or apply was
  asked for. Nothing is planned or written. A rectangular or missing
  outline behaves as before.
- **`place_decoupling_caps`** reports `outline_unproven` in its planned
  verdict and blocks application on an unproven outline. A dry-run can
  expose the blocked plan, but its advisory bounding box cannot authorize
  a write.

No argument changed. A caller that treated `score_placement`'s `pass` as the
only non-failing verdict must also handle `outline_unproven`. On such a
board, place parts with small explicit moves and check the saved board with
KiCad DRC.

## Unreleased: configuration tools refuse a file they cannot use (minor release)

`load_user_config`, `save_user_config`, `load_project_config`,
`save_project_config`, `get_effective_config`, `add_design_rule` and
`list_design_rules` treated a preferences file that failed to parse, or failed
to read for any reason, as if it did not exist. The load answered with
Konnect's defaults and said "User preferences loaded."; the next save then
wrote those defaults, plus the one key being set, over the user's file (#580).

A configuration file now has four states that are never merged:

- **absent** — the defaults, and the response says so: `source: "defaults"`
  (`"file"` otherwise). `load_user_config` still leaves the defaults on disk
  for the user to edit, and reports `persisted: true|false` with
  `persist_error` instead of discarding a failed write. `load_project_config`
  writes nothing, as before.
- **loaded** — unchanged.
- **malformed** (invalid JSON, or a root that is not an object) and
  **unreadable** (permissions, a directory at the path, invalid UTF-8) — a
  structured refusal, `error.kind: "invalid_configuration"`, carrying `path`
  and a `reason` starting `malformed_json:` or `unreadable:`. Nothing is
  written. Repair or move the file and retry.

The saves (`save_*_config`, `add_design_rule`) refuse in the same two states,
keep every other key, persist with an atomic conditional write against the
text that was read (an atomic no-clobber create when there was no file), and
answer from the file as read back. They add `path` and `created`. A
persistence error, including the conditional writer's `conflict`, is
`mutation_outcome_uncertain`: that writer reports a conflict both before a
replacement and after one whose readback differs, so the response does not
claim nothing was written — read the file before retrying. The one no-write
statement is a file that appears while Konnect is creating one, which is a
`conflict`. `get_effective_config` and `list_design_rules` add `sources:
{user, project}` (`"file"`, `"defaults"`, or `"not_configured"` when there is
no project directory) and refuse, naming which file, rather than merge
defaults in place of one that cannot be used.

No argument changed. A caller that relied on a broken preferences file being
silently reset must now repair or remove it.

## Unreleased: `get_schematic_component` and `list_schematic_components` return every property (minor release)

Both tools answered from a fixed list of keys, so neither reported a custom
property such as `LCSC` or `MPN` (#679).

Each now carries one `properties` object: every property on the placed symbol
by name, standard and custom alike. `get_schematic_component` reads it from the
lowest-numbered unit, the unit that already supplies `x`, `y` and `uuid`; each
`list_schematic_components` row reads its own unit. A name repeated on one
symbol reports its first value, the one `value` and `footprint` are read from.

No tool, argument, or existing response field was renamed or removed.

## Unreleased: `add_power_symbol` snaps to the schematic grid (patch release)

`add_schematic_component` and `batch_place_components` snap the requested
position to KiCad's 1.27 mm schematic grid; `add_power_symbol` wrote it as
given (#662). Wires and labels are snapped too, so a power symbol left off the
grid could not be reached by them: ERC reported the endpoint off grid and the
power pin unconnected.

`add_power_symbol` now snaps like the other two placers. No argument or
response field changed. `x` and `y` in the response were already read back
from the committed file, so they now report the snapped position. A request
that was on the grid, which includes any pin endpoint of a placed component,
lands exactly where it did before; only an off-grid request moves, by at most
0.635 mm on each axis.

## Unreleased: `update_pcb_from_schematic` names every footprint it cannot place (minor release)

One library footprint the typed placement path cannot carry (custom-shape pads
today) turned the whole dry run into a `conflict` with a single diagnostic that
named neither the footprint nor a part: `reference: null`, no footprint id, and
preparation stopped at the first failure, so a second unusable footprint stayed
hidden until the first was replaced. Separately, a connected pad the footprint
does not have was checked only during apply, so a dry run could say `ready` for a
plan whose apply then failed with `footprint J601 has no pad 3`.

Both are now found while planning, and named. Status is still `conflict` and
nothing is planned or applied.

- Every diagnostic gains `references`, the list of every part it concerns, and
  `footprint_id`, the library footprint it is about or `null`. `reference` keeps
  its meaning: the one part concerned, or `null` when there are several or none.
  For the existing single-part diagnostics `references` holds that one part.
  This includes the single `preflight_conflict` diagnostic of a refusal before
  any plan exists (saved hierarchy, netlist export, IPC preflight), which used
  to carry only `code` and `message` and now carries `reference: null`,
  `references: []` and `footprint_id: null` as well.
- There is one diagnostic per footprint that cannot be prepared, listing every
  part that needs it. Its `code` says which stage failed, in the vocabulary
  `update_footprints_from_library` already uses:
  `footprint_library_resolution_failed` (the library id does not resolve),
  `footprint_library_read_failed` (the file cannot be read) and
  `unsupported_library_footprint` (it holds something Konnect cannot place).
  **Changed value:** the custom-pad case was reported as
  `footprint_library_resolution_failed`, although the library resolved; it is
  now `unsupported_library_footprint`.
- New code `footprint_pad_missing`: the schematic connects a pad the library
  footprint (for an addition) or the live footprint (for an update) does not
  have. It carries `reference` and `footprint_id`, and the message names the pads.

Callers do not change their requests. A caller that matched
`footprint_library_resolution_failed` to detect custom-shape pads should match
`unsupported_library_footprint` instead. Custom-shape pads are still not
supported; the fix is that the refusal now says which footprint to substitute
and for which parts.

## Unreleased: `get_layer_list` and `get_netclasses` answer about the live board (minor release)

Both tools previously parsed the saved `.kicad_pcb` unconditionally. A board
open in KiCad with unsaved changes was therefore answered from the file on
disk, and nothing in `get_layer_list`'s response said so.

Both now take an optional `board_source` selector:

- `auto` (the default, and what an existing caller gets) uses the exact board
  KiCad holds open, and reads the saved file only when the response can state
  why no live observation was used;
- `live` returns a structured error unless the exact board is open in a
  reachable KiCad;
- `saved` inspects the last saved file and reports that unsaved editor changes
  are excluded.

Under `auto` and `live`, a query that fails after KiCad has positively
identified the board — a rejection, or an editor this session had reached that
is no longer reachable — is returned as an error rather than answered from the
saved file.

Under `live`, a reachable KiCad that holds some other board returns the
established `wrong_document` error naming the boards it does hold, rather than
a generic unavailability.

A KiCad running with no PCB editor open — the project manager alone, which
refuses `GetOpenDocuments` itself — is not a live board and never identified
one, so `auto` answers from the saved file and reports
`no_pcb_editor_at_endpoint` (or its `…_with_editor_lock` /
`…_with_uninspectable_lock` forms). `live` refuses. A board this server
observed live before that editor closed is the exception and still refuses, as
`unsafe_file_fallback`. Mutating tools treat this state exactly as they did
before it had a name.

An endpoint whose build does not implement `GetOpenDocuments` at all falls back
the same way, under its own reason `open_documents_unimplemented_at_endpoint`
(with the same two lock forms). It is reported separately because it is not
evidence about KiCad's editors: nothing was identified, and a board may still
be open with unsaved changes behind a command that was never answered.

Both responses gain a `sources` object naming the origin of each domain
(`ipc`, `saved_board`, `project_file`, `derived`, `unavailable`) and a
`source_evidence` object carrying `board_state`,
`excludes_unsaved_editor_state`, a machine-readable `reason` and its prose
`detail`. `get_layer_list` additionally reports `copper_layer_count` and a
per-layer `display_name`; its `id`, `type` and `user_name` remain file-backed
and are `null` for a layer the live editor has enabled that the saved file does
not carry. `get_netclasses` keeps its existing `nets_source` string, whose
wording now also covers the live case.

`get_layer_list` also refuses, rather than answering, when KiCad returns an
`AS_OK` with no enabled-layer set: no board has zero enabled layers, and
reporting that non-answer as a live stackup of nothing would be a confident
lie about a board whose real stackup is in the file. A layer whose *name*
KiCad declines is different — the enabled set it did give still stands, and
that layer reports its canonical name.

The `display_name` lookups are one IPC round trip per layer, and together they
get ten seconds of KiCad's time. That is a bound on the waiting, not only on
when the last lookup may start: the lookups stop once it is spent, and each one
that starts waits at most what is left of it rather than the client's usual
30-second reply timeout. A live read of a KiCad that slows to a crawl therefore
returns inside the bound, with `display_name: null` on the layers it did not
get to and the canonical `name` on every layer as always.

`error.kind: "unsafe_file_fallback"` can now be returned by a read. It carries
the same `reason` as the write path — the fact is the same one — but nothing
was going to be written: reporting the saved file as current is the unsafe act
it refuses. `board_source: "saved"` inspects that snapshot deliberately.

Callers that want the previous behaviour exactly should pass
`board_source: "saved"`.

## Unreleased: `add_power_symbol` spells designators as eeschema does (patch release)

`add_power_symbol` numbered its hidden designators `#PWR001`, `#PWR002`, and
past ninety-nine `#PWR100`. eeschema writes the prefix, a `0`, then the number:
`#PWR01`, `#PWR010`, `#PWR0100`. `annotate_schematic` already follows eeschema,
so one sheet could carry both spellings of the same series.

`add_power_symbol` now uses the same rule. The `reference` it reports, and
writes to the `Reference` property and to each instance record, changes for
numbers 1 to 9 (`#PWR001` becomes `#PWR01`) and from 100 upward (`#PWR100`
becomes `#PWR0100`). For 10 to 99 the two spellings are the same text. No field
is added, removed or renamed.

Designators already in a file are not rewritten. The older spellings still
count toward the free-number search, so a sheet holding `#PWR001` and `#PWR002`
is handed `#PWR03`, never a duplicate. A caller that matched the literal text
`#PWR001` should read `reference` from the response instead.

## Unreleased: force-directed refinement refuses unsafe plans

`refine_placement_force_directed` is deprecated as a recommended bulk-cleanup
workflow. Its global-net spring model can pull one footprint toward every
other footprint sharing a board-wide rail, and a non-converged plan previously
applied without proving that it improved placement.

Dry-run responses now include `plan_status`, `blocking_reasons`, and
`displacement_mm` for each planned move. A plan is blocked when it does not
converge, does not improve the shared placement score, retains a hard-fail
verdict, places a courtyard outside the board outline, exceeds the optional
positive `max_displacement_mm`, or omits that limit. Dry-run still returns a
blocked plan for diagnosis. Apply mode returns structured `plan_blocked` before
the first mutation, and therefore requires `max_displacement_mm` even though
the argument remains optional for diagnostic dry-runs.

Use bounded explicit `move_component` / `rotate_component` operations derived
from schematic function, with `score_placement` and KiCad DRC after each small
batch, instead of treating the deprecated heuristic as an automatic placer.

## Unreleased: hierarchical sheets open without KiCad repair (patch release)

`add_hierarchical_sheet` and `duplicate_sheet` previously omitted canonical
KiCad 10 sheet defaults and the root schematic's page-one instance/footer
records. CLI ERC and PDF export still succeeded, but opening the generated root
in Eeschema displayed an automatic-repair warning and changed the file on save.

New and duplicated sheets now carry the defaults observed in a real KiCad
10.0.6 repaired-save, and a hierarchy root gains `sheet_instances` and
`embedded_fonts` only when those records are absent. Existing footer records
are preserved. Callers do not need to change their requests.

## Unreleased: `place_decoupling_caps` requires exact references

`place_decoupling_caps` no longer discovers capacitors by looking for any net
shared with the target IC. A board-wide net such as GND made that inference
select unrelated parts and could generate a row far outside the board.

Callers must now supply a non-empty `capacitor_references` array containing the
exact existing footprints to move. Those references are trusted as the
caller's design intent; Konnect does not apply a reference-prefix or value
heuristic to second-guess them. Missing, duplicate, unknown, or geometrically
unplaceable references return structured invalid input before planning.

Dry runs now report `plan_status` (`applicable` or `blocked`) and
`blocking_reasons`. A target outside the board outline, a non-improving score,
or a newly introduced hard failure blocks the plan. Apply mode evaluates the
same plan and returns a structured `plan_blocked` error with the same reasons
before writing. Existing net-inference callers must choose the exact references
from schematic evidence and pass them explicitly.

## Unreleased: component replacement preserves pin junction and no-connect intent

`replace_component` previously changed a placed symbol's library identity and
reported success without re-evaluating the junction dots at its old and new
pin endpoints. A replacement whose new pin landed on a wire could therefore
look connected while remaining absent from KiCad's netlist; a pin that left a
wire could strand an unjustified dot.

Replacement now reconciles the whole old/new pin-endpoint difference and
commits the symbol, carried no-connect markers, and junction changes in one
conditional atomic write. A no-connect marker follows a protected pin only
when the old pin maps to exactly one new pin with the same placed-symbol UUID,
unit, and pin number. Local geometry is intentionally allowed to change;
removed, renumbered, or duplicated protected pins return a structured refusal
before writing instead of guessing correspondence.

The response gains `junctions_added_count`, `junctions_pruned_count`,
`no_connects_moved_count`, and `no_connects_moved`. Existing component fields
are now bound to the selected UUIDs and read back from the committed file. An
unprovable committed result returns `mutation_outcome_uncertain` rather than
echoing the requested library identifier as proof.

## Unreleased: region moves preserve pin junction and no-connect intent

`move_region` previously translated every selected symbol unit and reported a
successful placement without re-evaluating the junction dots at any moved pin.
A pin moved onto the interior of a wire therefore looked connected in
eeschema but remained unconnected in KiCad's netlist; a pin moved away left an
unjustified dot behind. No-connect markers were also left at their old
coordinates.

Region movement now treats the selected units as one placement change. It
carries no-connect markers by stable pin identity, reconciles the whole-sheet
symmetric pin-endpoint difference once, and commits symbols, markers, and
junctions in one conditional atomic write. Whole-region reconciliation is
important when selected pins swap coordinates: processing the symbols one at
a time could briefly invent or remove a dot that remains justified by the
complete move.

The response gains `junctions_added_count`, `junctions_pruned_count`,
`no_connects_moved_count`, and `no_connects_moved`. Returned placements are
read back from the committed file. If a marker cannot be followed one-to-one,
the tool returns a structured `ambiguous_target` or `stale_target` error and
leaves the schematic byte-identical. If committed readback cannot prove the
selected UUIDs landed at their requested positions, the tool reports
`mutation_outcome_uncertain` rather than echoing its plan as success.

The tool still moves symbols only; it does not stretch or reroute connected
wires. Re-route the affected nets after a successful region move.

## Unreleased: batch placement preserves pin-on-wire connectivity

`batch_place_components` previously placed a pin directly on the interior of
an existing wire without adding the junction KiCad requires at that point. The
sheet looked connected, the tool reported a complete placement, but KiCad's
netlister left the pin unconnected. Single-component placement already handled
the same geometry correctly.

Batch placement now reconciles every new pin endpoint once after planning the
whole batch and commits the symbols and required junctions in one conditional
atomic write. Its response gains `junctions_added_count` and
`junctions_pruned_count`; existing fields keep their meanings. A batch that
does not change junction state reports zero for both fields.

## Unreleased: `set_active_layer` refuses instead of corrupting KiCad 10 boards

`set_active_layer` previously inserted an `(active_layer "...")` entry into the
board's `(setup ...)` block. KiCad 10.0.6 does not support that document token:
active layer is editor-session state, and a board containing the inserted entry
cannot be loaded.

The tool now returns a structured `unsupported_capability` error and leaves the
board byte-identical. There is no supported replacement call in the bundled
stable KiCad IPC protocol. If v0.12.0 already changed a board, close it, make a
backup, remove only the injected `(active_layer "...")` line, and reopen it.
See [Troubleshooting](TROUBLESHOOTING.md#a-board-no-longer-opens-after-set_active_layer).

## Unreleased: a stale-target refusal is bounded, not one line per symbol (patch release)

Every mutating schematic tool preflights placed-symbol instance metadata. When
that check refused, `error.reason` carried one `"{reference}: observed [...],
expected [...]"` line per stale symbol. A sheet goes stale as a whole — copy a
`.kicad_sch` to a new filename stem and every symbol records the old project
name — so the answer repeated one fact once per symbol: 18 535 B of `reason` and
a 37 301 B response for a 46-symbol sheet, growing linearly with the sheet (#592).

`reason` now names the expected instance identity once, states how many of the
sheet's placed symbols are stale, and groups the symbols by their diagnosis,
naming at most three symbols and five distinct diagnoses before counting the
rest. Instance lists themselves are never sampled — an elided path is one the
caller cannot write back:

```text
placed-symbol instance metadata disagrees with project 'demo': 46 of 46 placed
symbols are stale; every symbol must record exactly [demo:/<root>/<sheet>];
RV201, C201, R203 and 43 more (46 symbols): observed [old:/<root>/<sheet>]
```

The same sheet now answers in 1 373 B. Symbols that disagree with each other
keep separate entries, so a mixed sheet still names each distinct failure.

The guard itself is unchanged: the same documents are refused, `error.kind`
stays `stale_target`, `error.target` is unchanged, and nothing is written. Only
the `reason` text — and the `message` that interpolates it — is shorter. Callers
matching on `error.kind` need no change; a caller parsing individual symbols out
of `reason` should read the sampled identities and counts instead, or inspect
the file. `reason` remains prose for a human or a model, not a parsed field.
## Unreleased: a placement change carries the no-connect on the pin it moves (minor release)

A no-connect marker is a sheet item at a coordinate, so
`move_schematic_component`, `rotate_schematic_component` and
`bulk_move_schematic_components` used to leave it where it was while the pin it
protected moved away. The junction pass then saw
an unprotected pin, and where that pin had landed mid-span on a wire it wrote a
dot — putting the pin the caller had explicitly declared unconnected onto that
net (#626). ERC reported the stranded marker; nothing reported the new
connection.

All three now treat the marker as intent attached to a pin. The marker is
followed by symbol instance UUID, unit, pin number and library pin geometry —
never by coordinate coincidence alone — and moves in the same write as the
symbol, so the junction pass sees it at the arrival point and adds no dot.

All three responses gain `no_connects_moved_count` and `no_connects_moved`, an array
of `{ uuid, from: { x, y }, to: { x, y } }` read back from the written file.
A placement change that carries nothing reports `0` and `[]`. No existing field
changes meaning, and `junctions_added_count` on a move or bulk shift can now be
`0` where it was `1`, which is the fix.

`move_region` and `replace_component` now inherit this contract together with
their whole-mutation junction reconciliation as documented above (#623,
#625). `batch_place_components` reconciles its newly placed pins as documented
above (#622).

A placement change that cannot follow a marker one-to-one now **refuses before
writing** instead of orphaning it:

- `ambiguous_target` when the pins under one marker land on different points —
  two pins stacked on it with only one of them moving — or when carrying it
  would stack two markers on one point. `target` names the marker and its
  position; `candidates` name the competing pins or markers.
- `stale_target` when the sheet cannot answer for the marker at all: a
  `lib_symbols` lookup that failed, a placed symbol with no UUID, or a marker
  with no UUID to follow.

A refusal leaves the file byte-identical. The remedy depends on which one it is:

- For `ambiguous_target`, delete or replace the competing marker with
  `delete_no_connect` / `add_no_connect`, then repeat the placement change.
- For `stale_target` naming unresolved pin geometry, repair the sheet rather
  than the marker: the refusal is sheet-wide, so **one** placed symbol whose
  `lib_symbols` entry is missing blocks every placement change on a sheet that
  has any no-connect, including changes nowhere near a marker. An unresolvable
  symbol means Konnect cannot tell which pins sit under a marker at all, and
  `delete_schematic_component` already refuses the same way for the same
  reason. Re-embed the definition (re-place the symbol, or restore the
  `lib_symbols` entry) and retry.
- For `stale_target` naming a marker with no UUID, delete and re-add that
  marker so KiCad's writer gives it one.

## Unreleased: explicit live-board synchronization for CLI DRC

`run_drc` and `get_drc_violations` accept `sync_live_board: false` and
`refill_zones: false` by default. Existing calls continue to check the saved
file without requiring IPC. To check recent editor changes, finish other
mutations first and call either tool with `sync_live_board: true`. Konnect binds
the exact requested open board, optionally refills and waits for KiCad to stop
returning `AS_BUSY`, saves that same document, verifies its native snapshot
against the saved file, and only then runs CLI DRC. A changed source during DRC
invalidates the result rather than being reported as synchronized evidence.

Both summaries add `source: "saved_file"`, `live_board_synced`,
`zones_refilled`, and `zone_refill_source` (`"ipc"`, `"kicad_cli"`, or null).
These do not turn CLI DRC into an unsaved in-memory check. Without synchronization,
CLI zone refill is analysis-only and does not save the open editor's board.
Standalone `refill_zones` now binds its requested board, waits for completion,
returns a structured refusal on failure, and reports `saved: false` on success.

Wrong targets and unavailable IPC stop before mutation/CLI. Once refill/save
has been attempted, failed or unproven work returns `mutation_outcome_uncertain`
with the requested path and operation. Inspect/reconcile the editor and saved
file before retrying; Konnect does not replay a possibly applied mutation or
fall back to a different board. See [DRC synchronization](DRC_SYNCHRONIZATION.md).

## Unreleased: `rotate_schematic_component` reconciles junctions (minor release)

A turn relocates a symbol's pin endpoints exactly as a move does, but only
`move_schematic_component` re-judged the junction dots at the points its pins
left and arrived at. A pin turned off a wire left its dot behind with nothing
to justify it, and — the half that changes the design rather than the picture —
a pin turned *onto* a wire mid-span got no dot, so KiCad left it off the net it
visibly touches (#615).

`rotate_schematic_component` now makes the same reconciliation call, with the
same rules: a dot is pruned when nothing is left to justify it, and one is
added only where a pin has landed mid-span on exactly one wire with no
no-connect flag at the point.

The response gains the two keys the move has always carried, always present:

- `junctions_added_count`
- `junctions_pruned_count`

Both are derived from the reconciliation that actually ran, not predicted. No
argument changed and no existing response key changed in name, shape or
content. A caller that reads only the old keys is unaffected; one that assumed
a turn never touches junction dots will now see the dots it used to have to
repair by hand.

Sheets a previous version left behind are not migrated by this change. A
stranded dot costs no connectivity and can be deleted at leisure; a *missing*
dot does cost connectivity, and the repair is `add_junction` at the pin's
coordinate, or re-running the turn.

## Unreleased: fixed tool arguments reject unknown keys (patch release)

Following #551's validator, #546 closes fixed tool argument records before
advertising and compiling their schemas. Unknown top-level arguments and unknown
fields in fixed nested records now return `invalid_argument` before a handler
runs. For example, use `query` rather than `part_name` in `search_symbols`, and
`rotation` rather than `rotaton` in `create_footprint.pads`. A missing required
field still takes precedence over other validation errors. Correct the named
field using the current `tools/list` schema, then retry; a refusal writes nothing.

Intentional caller-keyed maps remain extensible: schematic custom `fields`,
field-name keys in `field_placements`, routing `net_map`, and template
`net_mappings`. Fixed placement records inside `field_placements` are closed.
Arbitrary configuration `value` data remains unrestricted. The optional footprint
model `offset`, `scale`, and `rotate` records now declare numeric `x`, `y`, `z`
fields; omission keeps the existing coordinate defaults.

Previously ignored extension keys on fixed records are no longer accepted.
Tool authors must explicitly declare `additionalProperties: true` or a value
schema for intentional caller-keyed maps. Catalogue tests inventory those
exceptions. This changes refusals, not success-response shapes or tool counts.

## Unreleased: `annotate_schematic` reports what it did, and numbers the way eeschema does (minor release)

`annotate_schematic` returned the string "Annotation complete." whatever it
had done, including nothing: two symbols that already shared a designator were
never candidates, the file was left byte-identical, and KiCad's netlister then
merged them into one component (#454). It also rewrote only the
`(instances …)` reference of a `?` symbol and left its `(property "Reference"
…)` behind, so KiCad and Konnect's own readers disagreed about the designator.

The response is now JSON, with the shared `outcome` envelope:

- `assigned` — one entry per `(uuid, unit, project, path, from, to)` that was
  written;
- `project` — the project whose instance records were annotated; `paths` —
  its sheet instances in the file; `duplicates_before` and
  `unannotated_before` — what the file looked like; `outside_project` —
  symbols whose instance records name only other projects, left untouched;
- `unresolved` — designator groups the tool will not decide for you, each with
  its `project`, `paths`, `uuids` and a `reason`;
- `written`, `dry_run`, `resolve_duplicates`, `remaining_unannotated`;
- `outcome.status` is `complete` only when the committed file, read back, has
  no `?` and no duplicate in the project; `partial` when `unresolved` is
  non-empty; `failed` when the tool refused before writing; `uncertain` when
  the write or the readback could not be proven.

A caller matching "Annotation complete." must update. No argument was renamed
or removed. Persistence conflicts return `mutation_outcome_uncertain` with an
`uncertain` outcome and `inspect_target` retry scope, not a no-write refusal:
the conditional writer can detect a conflict either before replacement or
after replacement during readback, without distinguishing that timing in its
error. Reload and inspect the schematic before retrying; applied work is not
known on this path and the response does not claim that nothing was written.
Three optional arguments are added: `resolve_duplicates` (default
false) renumbers all but the first of each group of separate parts sharing a
designator, in ascending X, which is what eeschema's "Reset existing
annotations" produced on the fixture; `dry_run` (default false) returns the
plan without writing; `project` (string) names the project whose instance
records to annotate.

References are unique across a project (KiCad's flat list), so numbers are
reserved per project across every sheet instance the file carries: a reused
sheet's instances each get their own number, and a designator shared across
instances is a duplicate unless it is the units of one package. Exactly one
project's instance records are annotated — the schematic's owning project (its
`.kicad_pro`, resolved the way #189 resolves ownership), else the only project
the file names, else `project` — and anything ambiguous is refused with the
candidates (`invalid_argument`, field `project`). Other projects' records are
never edited. Multi-unit parts are recognised from the embedded library
definition: units with the same definition and value, distinct within the
declared unit count, are one package. Unannotated units of one package get one
shared number; a shared designator that could be a package (a unit repeats, is
out of range, the values differ, or the definition is missing) is never
renumbered, even with `resolve_duplicates`, and is reported with a reason.
When the owning project is proven, the numbers used on its other sheets are
reserved by walking the sheet tree from the root (`other_sheets_consulted`
lists them; `other_sheets_unreadable` names any that could not be read), so a
child sheet annotated on its own never hands out a number the root owns.
Duplicates that already exist across sheets are not detected or renumbered
here; annotating a hierarchy from its root is tracked in #463.

Numbering now follows eeschema's Tools → Annotate defaults, measured on
eeschema 10.0.5 rather than assumed: ascending X per sheet instance, the first
free number for a prefix (a gap between `R1` and `R3` is filled; before, the
next number was always the maximum plus one), and `#`-prefixed designators
spelled `#PWR01`, `#PWR010`, `#PWR0100` as eeschema spells them (before:
`#PWR1`). Both places a designator lives are written.
## Unreleased: `rotate_schematic_component` carries field text round (patch release)

`rotate_schematic_component` wrote the symbol's new angle and nothing else.
A field's `(at …)` is an absolute sheet coordinate, not an offset from the
body, so Reference and Value stayed where the old orientation had put them:
a `Device:LED` placed horizontally and then turned to 90° kept its designator
2.54mm above the origin, which is the middle of the vertical body and the wire
into its anode (#612).

The turn now rotates each field's position about the symbol origin, so a
symbol placed unrotated and turned afterwards ends up field-for-field
identical to the same symbol placed at that angle outright — the placement
path has transformed its anchors since #101. A reflected body turns its fields
the opposite way, matching the rotate-then-mirror order a placement uses —
counting axes, not the token's presence, so `(mirror xy)` (two reflections, a
proper 180° turn) and `(mirror none)` turn the unreflected way.

A field's stored *angle* is unchanged, and deliberately so: KiCad adds the
symbol's rotation to it when drawing, so turning the angle here would draw the
text at twice the angle.

No argument and no response key changed. A caller that positioned a field by
hand keeps that offset, carried round with the body rather than reset — the
offset rotates, so its absolute coordinates change.
`reset_schematic_field_positions` remains the only tool that discards a manual
offset and puts fields back on their library anchors; it is also the repair
for sheets a previous version left behind, and it already accounted for
rotation.

## Unreleased: `trace_from_point` reports pins and junctions (minor release)

`trace_from_point`'s answer to "what is at this point" listed wires and labels
only. A component pin and a junction dot at the same coordinate were omitted,
and no `pins_here` or `junctions_here` key was present to be empty, so a caller
could not tell the two had been skipped (#539).

The response gains two arrays, always present:

- `pins_here` — every placed pin at the point, each carrying `reference`,
  `pin`, `pin_name`, `electrical_type`, `x` and `y`, spelled as
  `find_orphan_items` already spells them. Pins stacked on one point are all
  reported. Only the unit actually placed contributes, so a multi-unit symbol
  never answers with another unit's pins.
- `junctions_here` — every junction dot at the point, as `x`/`y`.

`x`, `y`, `net`, `wires_here` and `labels_here` are unchanged in name, shape
and content, and the `tolerance` argument governs the two new arrays exactly as
it governs the existing ones. A caller that reads only the old keys is
unaffected; one that treated the absence of `pins_here` as "no pin here" was
reading a key that never existed.

`tolerance` is now declared `exclusiveMinimum: 0` and refused with a structured
`invalid_argument` when it is zero, negative or not a number — previously any
value was accepted. `tolerance: -1` used to answer successfully with `net`
named and all four `*_here` arrays empty: the net comes from the shared net
graph, which resolves at its own fixed tolerance and never saw the argument, so
the response asserted a net at a point it also reported as bare. The argument
still does not reach `net`; what changes is that a value which can only produce
empty evidence is no longer answered. `find_orphan_items` already refused the
same input.

Hierarchical sheet pins and no-connect flags can also sit on a point and are
still not reported. The tool description now names the four kinds it does
report, and says so, rather than promising "what is at that point" in the
abstract.

## Unreleased: tool input schemas are enforced at dispatch (patch release)

Konnect now compiles and caches every advertised Draft 2020-12 tool-input
schema and validates calls before invoking either a domain handler or a
meta-tool. A malformed present option no longer looks like omission and cannot
silently select the option's default.

Calls newly return a structured `invalid_argument` naming the failing field
when they contain a wrong JSON type, a fractional value for an integer field,
a declared out-of-range value, or an unknown property inside an object that
explicitly declares `additionalProperties: false`. Nested fields use paths such
as `components[0].unit` and `graphics[0].colour`. Objects without a closed
schema remain open; this change does not invent new restrictions that the
served schema does not declare.

JSON numbers `2` and `2.0` both satisfy an integer schema; `2.7` does not.
Omitted optional arguments and their existing defaults remain compatible.
`add_schematic_component`, `batch_place_components`, and `replace_component`
now declare `unit >= 1`. `add_hierarchical_sheet` and `edit_sheet` now declare
and directly enforce `width > 0` and `height > 0`; refusals occur before a
schematic write or child-file creation. Correct the named field and retry.

Tool authors now get an immediate failure while constructing the catalogue if
an advertised schema cannot compile. Catalogue conformance tests cover schema
compilation, cached reuse, closed nested objects and unions, declared bounds,
wrong-typed options, integer-number compatibility, and no-write-on-refusal.

## Unreleased: placement preserves library Value and Footprint (minor release)

`add_schematic_component`, every entry of `batch_place_components`, and
`add_power_symbol` now copy the resolved library symbol's `Value` and
`Footprint` onto the placed instance (#506). Previously, placement derived
`Value` from the name after `:` in `lib_id` and always wrote an empty
`Footprint`, even when the embedded library definition already carried both.
KiCad's netlister reads the instance fields and does not fall back to that
embedded definition, so the old result could have the wrong value and no
`(footprint …)` node downstream.

The single and batch placement schemas gain optional `footprint` arguments.
Explicit `value` and `footprint` values win over the library defaults. An
explicit empty `footprint` therefore clears a library assignment. A library
whose Footprint is genuinely empty, such as the generic `Device:R`, remains
empty. If a malformed library omits Value, the historical symbol-name fallback
is retained.

The placed-file readback now binds and verifies both effective fields. The new
optional arguments are backward compatible. Existing response field names are
unchanged, but their `Value` and `Footprint` contents now match the library
rather than Konnect's discarded defaults.

## Unreleased: Windows discovers KiCad's IPC endpoint (patch release)

No tool, argument, or response field changed shape. What changes on **Windows**
is which path a hybrid tool takes, and therefore the value it reports in
`source`.

NNG maps `ipc://` to a named pipe there, which has no filesystem presence, and
discovery probed the candidate path as a file — so it never found anything.
A Konnect launched by an MCP client with no `ipc_address` and no
`KICAD_API_SOCKET` reported the transport unreachable even with KiCad running,
and every hybrid tool took its direct-file fallback while KiCad held the board
open (#529). Discovery now looks the same path up in the pipe namespace.

For a Windows caller this means:

- Tools that reported `source: "file"` with a `fallback_reason` of
  `transport_unreachable` now report `source: "ipc"` when KiCad is running with
  the API server enabled, and their edits go through KiCad rather than to the
  saved file.
- Live-only tools (`update_pcb_from_schematic`, `refill_zones`, the routing
  tools) stop refusing and start working.
- `get_installation_info` reports the discovered endpoint instead of a null one.

Nothing changes on Linux or macOS, where discovery already worked, and nothing
changes for any caller that set the address explicitly. Discovery still only
ever runs at startup, so a server launched before KiCad stays unresolved for its
lifetime — see `docs/TROUBLESHOOTING.md`.

## Unreleased: `check_clearance` adds explicit courtyard spacing (minor release)

`check_clearance` returned the straight-line distance between two footprints'
placement anchors under a description that said "physical clearance". Read as
copper-to-copper spacing, a `21.125` answer stood in for a courtyard gap of
about 3 mm (#410). Footprint size and shape were never considered.

Stage 1 changed nothing about the number and everything about what the response
says it is:

- `measurement: "anchor_to_anchor"` and `anchor_distance_mm` are added; the
  latter is the value `distance_mm` carried.
- `distance_mm` is kept, identical, as a **deprecated** alias, listed in a new
  `deprecated_fields` array so a consumer can see it without reading prose.
- `note` states in words that this is not pad, trace or courtyard clearance.
- The tool description and the directory row no longer claim clearance, and
  point to `run_drc` for the question the old description implied.

Stage 2 adds an optional `mode` argument. The compatibility default remains
`"anchor"`, so existing calls keep the same fields and number. The new
`"courtyard"` mode returns:

- `measurement: "courtyard_bbox_edge_to_edge"` and
  `courtyard_clearance_mm`, measured between the axis-aligned board-space hulls
  of the two transformed, authored courtyards;
- `geometry1` / `geometry2`, including each measured bbox and footprint
  rotation, plus `side1`, `side2`, and the actual `source` (`ipc` or
  `saved_file`);
- `overlaps: true` with a zero distance when the two same-side hulls overlap;
  touching hulls have zero distance and `overlaps: false`;
- a structured unavailable result when either authored courtyard is absent or
  unreadable. Pad and anchor fallbacks are deliberately not substituted;
- `reason_code: "opposite_board_sides"` and `applicable: false` for footprints
  on opposite sides, rather than presenting their projected bboxes as a
  placement collision.

Both modes read a read-only IPC serialization when the requested board is open
in KiCad and otherwise read the saved file. This remains a placement-spacing
tool, not an electrical-clearance oracle: run `run_drc` for copper clearance.
For non-cardinal footprint rotations, the reported bbox is the conservative
axis-aligned hull of the rotated courtyard artwork.

`distance_mm` remains available only in `anchor` mode as a deprecated alias;
this additive release does not remove it. This terminal stage closes #410.

## Unreleased: `update_pcb_from_schematic` reports an unassigned footprint (minor release)

`kicad-cli sch export netlist` writes no `(footprint …)` node for a symbol whose
`Footprint` property is empty, and the sync required one for every component.
One footprint-less symbol — a legitimate state for a generic `Device:R` whose
package has not been chosen yet, and until #506 every symbol Konnect itself
placed — failed the whole sync with *KiCad netlist node is missing footprint*,
naming no component and blocking every other one (#507).

Such a component is now **reported, not fatal**, the way eeschema's own Update
PCB dialog says "footprint not assigned" and continues:

- `coverage.unassigned_footprint` — a `{planned, applied}` count pair beside
  `skipped_by_flag`.
- top-level `unassigned_footprints` — one entry per component: `reference`,
  `value`, `lib_id` (from the export's `libsource`, when present), `symbol_path`,
  and `board_state`: `absent` (nothing is added; the part is not counted under
  `footprints_added`) or `kept` (a footprint with that identity or reference
  already exists on the board and is left exactly as it is — it is counted as
  matched, so it does not appear under `board_only_preserved`).
- A wired pin of such a component is dropped from the plan's net assignments,
  since there is no pad to carry it. Its saved `on_board` / `in_bom` flags
  still apply.

A schematic whose every component is unassigned is a `noop` that still names
them, and a genuine conflict still clears `changes` while keeping the list.

Both additions are additive; `status`, `changes`, `diagnostics` and every
existing count keep their names and meanings. No argument was renamed or
removed.

## Unreleased: IPC health responses say why KiCad did not answer (minor release)

`check_kicad_ui` and `open_project` gain an `ipc_failure` field (#532). It is
`{ "kind", "message" }` when a failure kind was established, where `kind` is
one of `not_configured`, `no_listener`, `access_denied`, `handshake_failed`,
`transport_error`, or `request_failed`. `request_failed` means the request
did not complete and may have reached the endpoint: an explicit KiCad error
status in `message` proves receipt, a receive timeout or malformed reply does
not. `access_denied` means the operating system refused this account; it does
not prove who owns the endpoint. Before this, every one of those
surfaced only as `ipc_responsive: false` or `ipc_available: false`, so a KiCad
that was listening but refused this account looked exactly like one that was
closed.

`ipc_failure: null` means **no failure kind was established**. That happens in
two cases: the Ping succeeded with `AS_OK`, or `check_kicad_ui`'s own
`timeout_seconds` deadline expired before the Ping finished. The second case
still reports `timed_out: true`. A listener that accepts but never negotiates
takes NNG's 10-second limit to report `handshake_failed`, longer than the
default `timeout_seconds` of 5.

No existing field was removed or renamed. Two existing values change wording:

- `open_project`'s `message` for a KiCad that did not answer now depends on the
  kind. Before, every unanswered call returned "KiCad IPC is not reachable.
  Start KiCad and enable the IPC API, or work in file-only mode." That message
  is kept for `not_configured`, `no_listener`, and `transport_error`. The other
  three kinds return:
  - `access_denied`: "The KiCad IPC endpoint refused this account, likely a
    different account or a restrictive ACL; run Konnect as the same
    operating-system user as KiCad. See ipc_failure."
  - `handshake_failed`: "A listener at the KiCad IPC address did not complete
    NNG's handshake, so it is probably not KiCad; see ipc_failure."
  - `request_failed`: "The KiCad IPC request did not complete and may have
    reached the endpoint; a KiCad status in ipc_failure proves receipt, and
    KiCad may still be starting."
- An IPC tool whose dial fails now says in its error text why the dial failed
  ("Nothing is listening there…", "…it refused this account…", "…did not
  complete NNG's handshake…"), instead of one sentence listing every possible
  cause. Callers classifying these errors by type are unaffected. Callers
  matching the old text must update.

## Unreleased: atomic validation for schematic edits (minor release)

`edit_schematic_component`, `add_component_annotation`, and
`group_components` now parse and semantically validate the exact prospective
command result before committing it. A missing UUID, wrong reference, unit,
library, hierarchy path, position, rotation, mirror, requested property, or
field-text placement returns `stale_target` while leaving the schematic
byte-for-byte unchanged. `edit_sheet`, `move_sheet`, `import_sheet_pins`,
`add_sheet_pin`, `edit_sheet_pin`, and `delete_sheet_pin` use the same contract:
their prospective document must contain exactly one sheet with the bound UUID
and its complete serialized state must match the edited intent. `delete_sheet`
must instead prove that the bound sheet UUID is absent. A mismatch refuses the
operation before writing.

Committed-file readback remains an independent backstop. If that second
observation cannot load the schematic or cannot prove the requested component
or hierarchy state, every tool listed above now returns the new structured
error kind `mutation_outcome_uncertain`, carrying `operation`, `path`, and
`reason`. The message explicitly says the file may have changed and must be
reloaded and inspected before retrying. It does not return `stale_target`,
because that kind is used for a pre-commit refusal whose no-write result has
been established.

No tool or argument was renamed or removed. The new error shape is an additive
public response change and is planned for the next minor release.

## Unreleased: `get_netclasses` names the patterns that fit no net (minor release)

`get_netclasses` reported `orphan_patterns` — patterns naming a class that
does not exist — but a pattern whose class exists and which fits no net on
the board was invisible: the class simply governed nothing, and the caller
had to subtract `matched_nets` from `patterns` by hand, which on a class with
several patterns does not even say which one is idle. That is the usual trace
of a renamed net, a pattern carried over from another board, or a glob that
never fitted the net's real name.

One additive response field, `unmatched_patterns`, lists those patterns in
the shape of the project file (`{ "pattern", "netclass" }`), the same shape
as `orphan_patterns`. A pattern is listed in one of the two, never both.
The nets are the ones the tool already reads, so `board_source` applies.
When they are unavailable the field is `null` rather than `[]`, because an empty list
would claim every pattern matched; `nets_source` carries the reason, as
before. The `sources` map gains a matching `unmatched_patterns` key:
`"derived"` when the field was computed from `patterns` and `board_nets`,
`"unavailable"` when it is `null`. Nothing is renamed or removed.

## Unreleased: mirrored schematic placement (minor release)

`add_schematic_component` and every entry of `batch_place_components` accept a
new optional `mirror`, and the schematic component responses gain two boolean
fields. Nothing is renamed or removed, and omitting `mirror` reproduces the
previous behaviour exactly: no `(mirror …)` token is written and the symbol is
placed upright.

`mirror` uses the file format's own vocabulary — `"x"`, `"y"` or `"none"`.
`"x"` negates screen-Y and `"y"` negates screen-X, which is eeschema's meaning
for the tokens it writes, and `"none"` is the explicit spelling of unmirrored,
which KiCad records by omitting the token rather than writing one. There is
deliberately no way to ask for both axes: KiCad stores at most one mirror flag
per symbol and reflecting both is rotation 180, so a pair of booleans would let
a caller request a state the format cannot hold. Mirroring is applied after
rotation, and it does not substitute for rotation 180 on a symbol whose pins
are not symmetric — 180 keeps every pin's coordinates correct but reverses
their visual order along the body.

Any other value is refused rather than dropped. `add_schematic_component`
returns `invalid_argument` naming `mirror` and writes nothing;
`batch_place_components` refuses only the offending entry, reporting it in
`errors` and placing the rest, as it already does for every other per-entry
problem. A caller who misspells the axis is asking for a reflection, so placing
the symbol upright and reporting success is the failure this argument exists to
end.

A placement's field anchors follow the mirror. `Reference` and `Value` are
positioned through the same transform as the symbol body, which previously
hardcoded an unmirrored frame, so a mirrored symbol's field text sat on its
unmirrored side (#101).

Responses add `mirror_x` and `mirror_y`, at the top level and in each `units[]`
entry, for every tool that shares the committed-file component readback:
`add_schematic_component`, `batch_place_components`, `add_power_symbol`,
`edit_schematic_component`, `move_schematic_component`,
`rotate_schematic_component` and `add_component_annotation`. Both are read from
the reparsed committed schematic beside `x`, `y`, `rotation`, `lib_id` and
`units[].field_placements` — never echoed from the request — and the requested
axis is bound as placement intent, so a reflection that did not reach the file
refuses with `stale_target` rather than reporting success. The mutations that
do not change a reflection bind the axis the file already carries, which makes
them assert they left an existing one alone; `add_power_symbol` binds none,
because a power symbol is placed upright.

No tool mirrors an already-placed symbol: changing a placement's reflection
still means deleting it and placing it again. This additive change is planned
for the next minor release; no tool or argument was renamed or removed.

## Unreleased: DRC checks schematic parity on every run (minor release)

`run_drc`, `get_drc_violations`, `run_design_review`, `validate_for_manufacturing`
and `export_manufacturing_package` all run `kicad-cli pcb drc` through one
path, and that path never passed `--schematic-parity`. KiCad gates the parity
test behind that flag; without it, KiCad 10 still writes the `schematic_parity`
key as an *empty* array, so the parser from #245 read "never asked" as
"checked, none found" and every board reported parity `0` (#516). The flag is
now always sent.

Two visible consequences:

- **`schematic_parity` becomes non-zero on boards that reported `0`**, and the
  review and readiness verdicts that fold DRC in change on them. A board whose
  footprints disagree with its schematic — KiCad's own `ecc83` demo included —
  now reports `footprint_symbol_mismatch` / `missing_footprint` /
  `extra_footprint` items under `schematic_parity` and is no longer `READY` /
  `LOOKS GOOD` on that evidence.
- **`null` keeps meaning "not checked", and gains a reason.** With the flag on
  and no root schematic for the board's project, kicad-cli exits 0, prints
  *Failed to fetch schematic netlist for parity tests* to stderr, and writes an
  empty array — the same silent zero, one layer down. Konnect reads that
  statement and reports `schematic_parity: null`, lists it under
  `categories_not_reported`, and adds `schematic_parity_diagnostic` quoting
  KiCad's statement and naming the root schematic the test reads: the one
  sharing the board's file stem, i.e. the board's own project's root. A
  project of a different name beside the board is not consulted, because KiCad
  does not consult it either. A non-empty parity array is always kept as
  KiCad's evidence, whatever that lookup says. Review and manufacturing
  diagnostics carry the same reason.

`schematic_parity_diagnostic` is additive and absent when parity was checked
or when the kicad-cli never reported the category at all. No tool, argument, or
existing field was renamed or removed.

## Unreleased: `add_mounting_hole` uses KiCad's shipped footprint names (minor release)

`add_mounting_hole` wrote `MountingHole:MountingHole_{drill:.1}mm`. KiCad 10
ships no plain `MountingHole_3.2mm` — 3.2 mm exists only as the M3 family — and
spells round sizes without a decimal (`MountingHole_3mm`), so the default call
and every integer size produced a name no stock KiCad resolves (#462).

The lib_id now comes from a table of the footprints KiCad 10 ships (`3.2` →
`MountingHole_3.2mm_M3`, `3` → `MountingHole_3mm`, `4.3` →
`MountingHole_4.3mm_M4`, …), and a drill with no shipped footprint is refused
with `invalid_argument` on `drill_diameter` listing the shipped sizes, before
anything is written. When `MountingHole.pretty` resolves from the machine
(project or global `fp-lib-table`, or a discovered install), the hole placed is
KiCad's own library footprint, as `place_component` would place it; otherwise
Konnect's unplated-hole geometry is written under the shipped name. That
geometry's pad now equals the drill (no `+0.5` annulus), matching KiCad's plain
`MountingHole_*` footprints.

Results add `geometry` (`"library"` or `"inline"`) and, for inline geometry,
`geometry_note`. The `footprint` field is now read back from the saved board
rather than repeated from the request. No tool or argument was renamed or
removed; `drill_diameter` keeps its default of 3.2.

## Unreleased: DRC item ownership (minor release)

`run_drc` and `get_drc_violations` now say what owns each item of each
violation. Every item in `violations`, `unconnected_items`, and
`schematic_parity` gains up to four additive fields:

- `ownership_status`: `resolved`, `uuid_missing`, `not_found`, `ambiguous`, or
  `unavailable`.
- `owner`: `{"kind":"board"}` or a footprint owner with its reference and UUID
  when resolved; `null` for every unresolved state.
- `item_kind`: the board node head when uniquely resolved.
- `layer`: the item's single layer when uniquely resolved.

Ownership is derived only from exact UUIDs in the saved `.kicad_pcb`; it is
never inferred from KiCad's prose. Duplicate UUIDs are `ambiguous` rather than
resolved according to file order. If the saved board cannot be reread or
parsed, every item is marked `unavailable` and the report adds
`ownership_diagnostic` with the reason, while retaining all original DRC
findings.

Footprint ownership does not make a finding false. Footprint-owned `Edge.Cuts`
is fabrication geometry; ownership identifies whether the board or footprint
definition is the likely repair location. KiCad's existing `description`,
`pos`, `uuid`, `severity`, and `rule` fields remain unchanged.

## Unreleased: `create_symbol` draws a symbol body (minor release)

`create_symbol` accepts `graphics`, an array of drawing primitives, at the top
level beside `pins` and per unit inside `units[]`. The vocabulary is
`set_footprint_graphics`'s — `line`, `arc`, `rect`, `circle`, `poly`, with points
as `{x, y}` and `stroke_width_mm` — generated for both tools by one function, so
the two domains cannot drift. Only `fill` differs: a symbol adds KiCad's pale
`background`, which is what the stock libraries use for a body box.
`set_footprint_graphics`'s own schema is unchanged.

**Whether the key is present is itself the contract, and `[]` is present.**
Omitting `graphics` keeps the existing behaviour exactly: the automatic body
rectangle is sized to the pin names, and pins are slid out to the edge it
computes. Supplying `graphics` suppresses that body for that unit — including
`graphics: []`, which asks for a symbol with no body at all and cannot be
expressed any other way. Supplying it also means pin `x`/`y` are written exactly
as given rather than moved, which is the reason the feature exists.

Two consequences follow for callers who combine `graphics` with older arguments:

- A `glyph` on a unit that also supplies `graphics` is not drawn; the response
  carries a warning saying so, rather than discarding the request silently.
- A triangular `glyph` (op-amp, buffer, inverter, schmitt) carrying power pins
  normally moves them to a generated rectangular power unit, because the
  triangle's apex has no room for their names. **With `graphics` supplied that
  split no longer happens**, since a body the caller drew has whatever room they
  gave it, and moving the pins would overwrite the coordinates they supplied. A
  caller relying on the split must omit `graphics` for that unit.

`units[].body` reports `"graphics"` when geometry was supplied, alongside the
existing `"rectangle"` and glyph names. No tool, argument, or existing response
field was renamed or removed.

**Four request shapes that previously returned success now fail**, because each
wrote something other than what was asked for:

| request | before | now |
|---|---|---|
| `rect`, `circle` or `poly` with no `fill` (schema-required) | `(fill (type none))` written | `invalid_argument` naming `graphics[i]` |
| any primitive carrying a key outside its schema | key ignored, the rest drawn | `invalid_argument` naming `graphics[i].<key>` |
| a pin with no numeric `x`/`y` in a unit supplying `graphics` | pin written at `(0 0)` | `invalid_argument` naming `units[i].pins[j].x` |
| `graphics` present but not an array | read as absent; automatic body and success | `invalid_argument` |

Nothing is written to the library file in any of those cases. Callers that
depended on the defaults must now send `fill`, drop the extra key, or supply the
pin coordinates. This additive argument and these refusals are planned for the
next minor release.

## Unreleased: `estimate_cost` and `validate_for_manufacturing` count copper structurally (minor release)

Both tools counted copper layers by finding the substring `signal)` in the
board text, which misses every `power`, `mixed` and `jumper` copper layer and
quoted a six-layer board as two-layer (#461). Both now read the `(layers …)`
table through the same function `get_board_info` uses, so the three tools
report one number for one file.

`estimate_cost` keeps its optional `layers` argument as the count to quote at.
Two additive response fields make an override visible instead of silent:
`board.board_copper_layers` (what the file declares) beside the existing
`board.copper_layers` (what was priced), and a top-level `warnings` array that
names the discrepancy when they differ, or states that the file declares no
copper layers at all. Omitting `layers` now prices at the board's declared
count rather than a substring count clamped to a minimum of two; a board with
no `(layers …)` table reports `0` and a warning rather than an invented `2`.
`validate_for_manufacturing`'s `board_info.copper_layers` changes value on any
board with non-`signal` copper; its shape is unchanged.
## Unreleased: schematic nets resolve by identity (minor release)

One electrical net can carry several names — a rail named by a `+3V3` power
symbol that also has a `VCC` label, a local label on a net that also carries a
global one — and KiCad nets a sheet by name as well as by wire, so two segments
each carrying a `SIG` label are one net. The shared net graph now joins
same-named points, and every audit compares net *identity* rather than a net
name. Where a name is reported it is the one KiCad's netlister would choose:
global label, then power symbol, then local label, then hierarchical label,
ties broken on the name ascending.

Two response shapes change meaning:

- `audit_power_rails.power_nets` lists one entry per **net**, named the way
  KiCad names it. It previously listed one entry per name, so a rail named by
  both a power symbol and a label appeared twice, as did a rail named by two
  power symbols on separate stubs. `summary`'s rail count follows. A consumer
  counting rails gets a smaller, truer number; one matching a specific string
  should match the KiCad name, since an alias may no longer appear.
- `get_connected_items.nets` is sorted and deduplicated, where it was in
  `HashSet` order. Its `labels` array now carries every label on the queried
  component's nets rather than only those spelling a net its winning way, and
  its `wires`/`connected_components` now include items on a net that carries no
  label at all, which were omitted entirely.

Two more tools change what they report, through the shared graph rather than
through any code of their own:

- `find_shorted_nets` keys off the same label-to-root relation, so a net
  carrying more than one name is now reported as a short. On a sheet where a
  rail is named by a power symbol and labelled for readability, that is a new
  finding per such net — five on this change's own fixture (`+3V3`/`ALT`/`VCC`,
  `RETURN`/`GND`, `SYS`/`+5V`/`PULLUP`, `AAA`/`ZZZ`, `MIX`/`MIX_H`), reported as
  one group per net rather than one per pair. It is the same condition KiCad's
  own ERC reports as `multiple_net_names`, and the tool description now says so.
- `points_on_net(name)` resolves the whole merged net, so `get_net_components`,
  `get_net_connections` and `count_net_connections` return the complete net for
  any name on it. Querying an alias — `VCC` on a rail KiCad calls `+3V3` —
  returns everything on that rail rather than the segment the alias sits on.

Findings change with them, in the direction of fewer false positives:
`audit_decoupling`, `audit_power_rails` and `audit_connections` no longer report
a decoupled rail as undecoupled, a rail twice, or a fitted pull-up as missing
when the capacitor or resistor sits on another segment of the same net. The
ground skips read every name on a rail, so a `GND` net that a global label
renames is skipped rather than reported as an undecoupled power rail.

`net_at`-backed reporting — `get_pin_net`, `get_component_nets`,
`trace_from_point`, `export_netlist_summary` — returns a stable name across
processes. For a net with one name the answer is unchanged; for a net with
several, callers that happened to see an alias now always see the KiCad name.

No tool, argument, or response field was renamed or removed. These changes are
planned for the next minor release.

## Unreleased: `find_single_pin_nets` counts pins, not labels (minor release)

`find_single_pin_nets` counted label instances per net name, so an ordinary net
— one label on a wire reaching two or more pins — was reported, and a genuine
single-pin net disappeared as soon as it carried a second label. Membership now
comes from the shared net graph: a net is reported when it reaches **at most one
pin**, zero included, since a label whose net reaches nothing is the orphan label
and the deleted-component stub the tool is sent looking for. Hierarchical sheet
pins count as pins; a power symbol's own pin does not, or the rail reaching
exactly one component pin would be hidden.

Every existing field remains with its existing meaning: `single_pin_net_count`,
and per net `net`, `x`, `y`, and `type`. `type` is still the kind of the *first*
label found, so a consumer matching on it is unaffected.

Results add five fields:

- `pin_count` — pins the net reaches, `0` or `1` for a reported net.
- `label_count` — label instances naming it, the value the old membership rule
  used. A net with no label at all is a different smell, so the count is kept.
- `pins` — the reached pin, as a one-or-zero-element array of the same
  `component_pin` / `sheet_pin` objects the other connectivity tools return.
- `label_types` — every distinct label kind naming the net, sorted. Local labels
  are extracted first, so a net carrying both a local and a global label reports
  `type: "NetLabel"` and says nothing about the global one; this field does.
- `cross_sheet_unverified` — true when any label naming the net can carry it off
  this sheet (global, hierarchical, or a power symbol). The answer is per sheet,
  and a flagged net is a lead rather than a finding. Such nets are still
  reported: a rail reaching one pin on this sheet is worth showing.

**`single_pin_net_count` changes meaning**: it now counts nets reaching at most
one actual pin, not nets named by exactly one label instance. A consumer reading
it as a defect count gets a smaller, truer number and needs no migration; one
that had learned to ignore this tool's noise can stop. No consumer can keep the
old set, since it was wrong in both directions.

No tool, argument, or existing response field was renamed or removed.

## Unreleased: guarded PCB file fallback reports its observed reason

Hybrid PCB mutation tools may use their existing direct-file fallback when
KiCad IPC is unreachable or when a reachable KiCad positively reports that the
requested board is not open. A successful file-path result now includes
`fallback_reason.kind` (`transport_unreachable` or `board_not_open`) and
`fallback_reason.message`; its warning is derived from that same observation.
Existing `source: "file"` and operation-specific fields remain unchanged.

If KiCad answers but any relevant open PCB document identity is empty, bare,
malformed, unresolved, duplicated, or otherwise prevents a complete comparison,
the tool fails closed with structured error kind `ambiguous_open_board` and the
requested `path`. No IPC mutation or file mutation is attempted. Callers should
make KiCad's open documents identifiable, then retry; they must not treat this
error as permission to edit the saved file directly.

## Unreleased: `score_placement` reports interface filter caps (minor release)

`score_placement`'s decoupling deduction no longer fires on a capacitor placed on
a connector's own pins for cable/EMI filtering (#411). A cap beyond its value
family's limit from the nearest shared-net IC is exempted only when a `J*`
connector carries **every** net that cap carries and its courtyard edge is within
that same limit of the cap's center. The cap must be on the connector's face,
unless the connector's pads carrying those nets reach both copper faces — a
plated through-hole pin, not an SMD one.

Results add `interface_filter_caps`: one entry per exempted cap, with
`reference`, `value`, `connector`, `connector_distance_mm`, and `limit_mm`. It is
evidence rather than a score — an exempted cap deducts nothing, and a waiver that
vanished silently would be indistinguishable from a check that never ran. The
array is empty on boards without such caps.

No tool, argument, or existing response field was renamed or removed. This
additive response field is planned for the next minor release.

## Unreleased: type-safe trace deletion (minor release)

`delete_trace` now accepts only a UUID observed in the requested live board's
trace-segment inventory. Via, zone, graphic, footprint, missing, and stale UUIDs
return `stale_target` before `DeleteItems` is sent. A successful call reads the
same board again and refuses success if the segment remains.

The existing `deleted_uuid` field remains, but it is now derived from the
observed segment rather than echoed from the request. Results add
`deleted_type: "trace_segment"`, the observed net/layer/width/endpoints under
`preimage`, and `postcondition: "absent_from_trace_readback"`. No argument or
tool was renamed or removed.

## Unreleased: schematic field text placement (minor release)

`edit_schematic_component` accepts two new optional arguments and returns one
new response field. Nothing is renamed or removed, and omitting both arguments
reproduces the previous behaviour exactly.

`field_placements` is an object keyed by field name — `Reference`, `Value`,
`Footprint`, or any custom property — whose entries each set any of `x`, `y`,
`rotation` and `hide`. An omitted member leaves that aspect as the committed
file holds it, so moving a field cannot change its visibility and hiding one
cannot move it. Coordinates are absolute schematic millimetres as KiCad stores
them, not offsets from the symbol body, and they are not snapped to the 1.27 mm
grid that component placement applies.

Because a field position is absolute it belongs to one placement, so `unit`
names which placed unit `field_placements` applies to. It is required when `x`
or `y` is given and the component has more than one placed unit; that request
is refused rather than writing one coordinate to every unit, which would stack
a multi-unit part's field text on a single point. `hide` and `rotation` without
a coordinate apply to every placed unit when `unit` is omitted.

Visibility is read in both forms KiCad writes: `(hide yes)` as a direct child
of the property, which is what `lib_symbols` definitions carry, and nested
inside the property's `(effects …)`, which is what KiCad writes on a placement.
Writes use the direct-child form; KiCad 10.0.6 treats the two identically.

`units[].field_placements` reports each field's `x`, `y`, `rotation` and `hide`
**as observed in the committed file**, not as requested, and is present for
every property carrying an `(at …)`. Every requested placement is first
compared against the prospective command result; a mismatch returns
`stale_target` without writing. The committed file is checked again before
success is reported. Failure of that second observation returns
`mutation_outcome_uncertain`, explicitly naming the file that may have changed.

A malformed existing placement is refused before anything is written.
`(at …)` is parsed positionally and must carry finite numeric x and y, and a
finite rotation when a third value is present; a placement with more values
than that is refused too. Previously an unparseable token was dropped and the
remaining values shifted left, so a rotation-only edit could commit a position
the file never held.

This additive change is planned for the next minor release; no tool or argument
was renamed or removed.

## Unreleased: committed schematic component mutation readback (minor release)

Schematic component placement, batch placement, field edits and renames, moves,
rotations, annotations, and grouping now bind the selected symbol UUIDs before
writing and build their success responses from one reload of the committed
schematic. Existing response fields remain. Results add observed identity and
placement evidence including `schematic`, `reference`, `uuid`, `lib_id`,
`unit_count`, `units`, `fields`, coordinates, rotation, and instance paths or
references where applicable. Grouping returns the same evidence per component.

Success additionally requires every bound unit's observed unit number, library
ID, project/hierarchy paths, x/y, rotation, and property values to match the
preselected target plus the intended mutation. Placement compares requested
Reference/Value, library and unit, and its tool's coordinate rules (component
placement snaps to 1.27 mm; power placement retains requested coordinates).
Edits preserve the other bound values; moves preserve relative unit positions,
and rotations preserve relative unit angles. Coordinate/angle comparisons allow
only serialization rounding below 0.000001 mm/degrees.

Missing, malformed, stale-revision, or wrong-document identities refuse with
`stale_target`, including mismatched intended values, before edits,
annotations, or grouping are committed. Component-target
resolution and committed readback reject duplicate UUID, reference/unit,
property, or instance identities and conflicting project, instance-unit,
or cross-unit hierarchy records
with the new `ambiguous_target` kind and include their candidates whenever
Konnect cannot prove one top-level symbol per bound UUID and one logical
reference across its units. A post-commit verification failure from edits,
annotations, or grouping returns `mutation_outcome_uncertain`, so inspect and
reload the named schematic before retrying. A move commits the symbol placement
before a separate junction-reconciliation write; if that second write or final
readback refuses, the move can already be durable. This additive response
change is planned for the next minor release; no tool or argument was renamed
or removed.

## Unreleased: connectivity-safe component deletion (minor release)

`delete_schematic_component`, `batch_delete`, and
`batch_delete_schematic_components` now resolve a complete logical component
before writing, remove only no-connect markers owned exclusively by deleted
pins, and reconcile junctions only at affected pin endpoints. Wires and labels
remain, matching KiCad's plain-delete behavior. Selecting one placed-unit UUID
through `batch_delete` deletes every placed unit of that reference.

The existing single-delete fields (`deleted`, `deleted_units`) and batch fields
(`deleted_count`, `deleted`, `errors`) remain. Single-delete results add
`deleted_unit_uuids`, plus count-and-UUID evidence for removed no-connects and
added or pruned junctions. Batch results add `deleted_components` (including
each reference's observed unit count and UUIDs), `deleted_item_uuids`, and the
same connectivity evidence fields. These values come from reloading the
committed schematic rather than echoing requested selectors.

Missing, protected, malformed, stale, wrong-document, or editor-locked targets
refuse with `stale_target` before a write. Duplicate UUID or reference/unit
identities refuse with `ambiguous_target` when Konnect cannot prove a unique
safe deletion. A post-write readback
that still observes a selected reference or UUID also returns `stale_target`;
inspect and reload the saved schematic before retrying because that refusal can
follow a committed write. This additive response change is planned for the next
minor release; no tool or argument was renamed or removed.

## Unreleased: complete schematic placement instances (minor release)

`add_schematic_component`, `batch_place_components`, and `add_power_symbol`
preserve every instance path when the saved root reuses a child schematic.
Existing inputs and response fields remain. Placement results now include
`schematic`, `project`, `instance_paths`, and observed symbol fields (`uuid`,
`added`, `reference`, `value`, `x`, `y`, `rotation`, `unit`). Batch results put
these fields in each `placed` entry; power placement retains `added_power` and
`junctions_added`. Values come from reloading the committed file.

Missing, foreign, duplicate, malformed, or obsolete saved instance paths,
references, or units return `stale_target` with `target` and `reason` before
placement writes. Repair the saved hierarchy and its complete symbol instance
metadata before retrying. Ambiguous
project ownership continues to use the existing `conflict` kind from #189.
If post-write readback cannot verify the target or symbol, `stale_target` may
follow a committed write: inspect/reload the file before retrying to avoid a
duplicate placement. This observes saved files only and does not claim an
atomic snapshot of the complete hierarchy or unsaved editor state.

See [Schematic project ownership](PROJECT_OWNERSHIP.md#placement-instance-validation)
for the acceptance matrix and limits. This additive response change is planned
for the next minor release; no tool or argument was renamed or removed.

## Unreleased: schematic ownership conflicts (minor release)

Symbol-loading operations and ERC root detection now refuse unproven or ambiguous
ancestor project ownership with the existing `conflict` kind. Previously, some
of these cases silently inherited unrelated libraries or treated the schematic
as projectless. `error.paths` names the schematic directory and every candidate
root. Restore the saved hierarchy or separate the independent document from the
unrelated project before retrying. Loose schematics with no candidate project
and adjacent library-table authority remain supported. See
[Schematic project ownership](PROJECT_OWNERSHIP.md) for the behavior and limits.

## Unreleased: Rust Specctra export is the default

`export_specctra_dsn.native_bridge_mode` now defaults to `disable`, so an
omitted value always selects the Rust/IPC exporter. This keeps the default path
free of Python and SWIG and makes its KiCad 11 direction explicit.

KiCad 10 users who deliberately want the authenticated ActionPlugin bridge can
pass `prefer` (use the native export when available, otherwise Rust) or
`require` (refuse when the native bridge is unavailable). No tool or argument
was removed.

## Unreleased: JLCPCB CPL uses native pad-box midpoints

JLCPCB assembly packages now require the requested board open in KiCad with IPC
enabled. `Mid X`/`Mid Y` use the union of KiCad's native board-space pad boxes,
then apply the existing correction policy. Board exports share one stable live
snapshot without saving the editor. Missing pad geometry or concurrent edits
refuse export before creating output. Other manufacturers and no-assembly
exports are unchanged. Review legacy anchor-compensation offsets to avoid double
correction; see [coordinates and evidence](JLCPCB_CPL_CORRECTIONS.md#matching-and-coordinates).

## Unreleased: JLCPCB manufacturing files use vendor-ready names and schema

`export_manufacturing_package(fab_house="jlcpcb", include_assembly=true)` now
publishes `BOM-<project>.csv` and `CPL-<project>.csv` instead of `bom.csv` and
`positions.csv`. The CPL contains JLCPCB's documented `Designator`, `Mid X`,
`Mid Y`, `Layer`, and `Rotation` columns rather than KiCad's native position
headers. The existing `files_generated.type="pick_and_place"` discriminator is
unchanged.

JLCPCB assembly exports require `position_units="mm"`. Grouped BOM references
are individually enumerated and DNP parts are excluded from both the BOM and
CPL. A malformed CPL, compressed BOM range, or BOM/CPL designator mismatch
returns an incomplete/error result instead of an upload instruction. Generic
and other-fabricator exports retain the existing `bom.csv`/`positions.csv`
names, inclusion policy, and KiCad-native position schema.

JLCPCB CPL rotation and position corrections are now applied after KiCad's
native geometry export. The optional `jlcpcb_cpl_corrections_path` input points
to a versioned project JSON policy; exact designator overrides take precedence
over the first matching project footprint prefix, which takes precedence over
Konnect's independently verified built-in rules. See
[JLCPCB CPL corrections](JLCPCB_CPL_CORRECTIONS.md) for the policy schema.

The response adds `placement_orientation` at the top level and on the
`pick_and_place` artifact. It records policy provenance, each applied rule with
before/after values, and every unmatched footprint. Its status is always
`PREVIEW_REQUIRED` and `physical_validation` is always `false`: a structurally
complete package is not evidence that JLCPCB's selected component models are
physically aligned. Inspect every part in Component Placements before ordering.

## Unreleased: remove inputs that never affected an operation

The following optional inputs were advertised but never read by their handlers.
Keeping them would let a client believe a request was honoured when the result was
identical without it.

| Removed input | Migration |
|---|---|
| `import_sheet_pins.project_name` | Omit it. Importing hierarchical labels as sheet pins does not modify project-instance paths. |
| `refill_zones.zones` | Omit it. KiCad IPC refills every zone on the active board and exposes no per-net selector. |
| `run_drc.tests` | Omit it. `kicad-cli pcb drc` runs the complete configured ruleset. Configure rules/waivers in KiCad; `severity` and `limit` only filter Konnect's returned report. |
| `audit_decoupling.board` and `audit_decoupling.max_distance_mm` | Run `audit_decoupling(schematic)` for net-connectivity coverage, then use PCB placement/clearance inspection for physical capacitor distance. The audit never measured PCB distance. |
| `export_manufacturing_package.quantity` | Omit it from export. Manufacturing files are quantity-independent; pass `quantity` to `estimate_cost` for pricing context. |
| `validate_for_manufacturing.schematic` | Run the board validator without it. Use `check_bom_health(schematic)` for the separate schematic/BOM review. |
| `estimate_cost.schematic` | Omit it. The estimator counts placed board footprints, which are the components relevant to assembly pricing. |
| `move_connected.*` (all parameters) | The tool now refuses unconditionally: it never implemented the connected move and silently delegated to a plain symbol move while reporting connections preserved (#315). Use `move_schematic_component`, then re-route the affected nets. The parameters return when the wire-carrying move is actually built. |

These removals narrow the schema to behavior Konnect can verify. They do not change
the generated files or analysis because the removed values had no implementation.

## Unreleased: `flip_component` on an open board uses KiCad 10.0.6's native `FlipItems`

`flip_component` previously refused unconditionally whenever KiCad was
reachable, because the vendored IPC protocol had no footprint-flip command
(#604). KiCad 10.0.6 added a native `FlipItems` command, so a board that is
open live in KiCad **10.0.6 or newer** now flips through that command inside
one KiCad undo transaction — the same transform the GUI's **F** key performs,
including the footprint's 3D-model offset/rotation — and reports
`"source": "ipc"`. Konnect never saves the board on this path.

A reachable KiCad older than 10.0.6 (or any endpoint without the handler)
answers `AS_UNHANDLED`; Konnect reports this as a structured
`unsupported_capability` error naming the observed KiCad version and the
10.0.6 requirement, rather than falling back to editing the file. A mutation
that appears to succeed but whose fresh post-flip readback cannot confirm the
result returns a distinct `mutation_outcome_uncertain` error instead of either
success or a plain failure — inspect the board in KiCad and reconcile before
retrying.

The **closed-board** file fallback is unchanged and only reachable when no
live KiCad holds the named board at all: it keeps refusing any footprint whose
3D model carries a non-zero `offset.y`, `rotate.x`, or `rotate.y`, since
reproducing KiCad's own 3D-model flip transform for that path remains out of
scope. `flip_component`'s tool description and `BoardAccess` classification
changed from "requires a closed board" to live-preferred-with-fallback to
reflect this; existing closed-board callers are unaffected.

## Unreleased: `add_net` is idempotent on legacy boards

`add_net` now returns an existing legacy net's observed numeric ID without
writing when the requested name is already declared. Its JSON response adds a
`created` boolean so callers can distinguish a new insertion from an idempotent
no-op. New declarations use the board's newline convention, canonical tab
indentation, escaped S-expression text, and an ID one greater than the highest
observed top-level declaration.

KiCad 10 boards still refuse the operation before writing because they have no
top-level numeric net table. That refusal is now the structured
`unsupported_capability` kind. Create a KiCad 10 net by naming it on a pad or
copper item instead.

## Unreleased: `score_placement` discloses whether it scored a live or saved board (patch release)

`score_placement` always read the saved `.kicad_pcb` file, even when KiCad held
that exact board open live with unsaved moves or edits. A hard courtyard-overlap
introduced by a live `move_component` could be entirely absent from the response
with no error and no indication the answer was stale (#595).

The tool now prefers the exact board's live IPC snapshot (via `SaveDocumentToString`,
the same read-only mechanism `run_drc`'s `sync_live_board` uses) when KiCad has it
open, falling back to the saved file otherwise. Scoring policy and every existing
field are unchanged; the response adds `source`, either `"ipc"` or `"saved_file"`
(matching `run_drc`'s own source-disclosure convention), so a caller can tell
which board state was judged.

## Unreleased (fork): `add_via` accepts blind, buried and micro vias

`add_via` takes three optional properties: `start_layer` (default `F.Cu`),
`end_layer` (default `B.Cu`) and `via_type` (`through`, `blind`, `buried` or
`micro`, inferred from the span when omitted). A call without them still
creates the same through via. A `via_type` that contradicts the span (for
example `blind` on F.Cu → B.Cu) is refused with `invalid_argument` and nothing
is sent. The response adds `start_layer`, `end_layer` and `via_type`.

## Unreleased (fork): `apply_template` names placed references

`connections_to_wire` entries now name the parts the call placed (`R8.2`)
instead of the template's own names (`R1.2`, or a bare `U` for the first U)
(#784). The description no longer claims the tool wires the circuit.

## Unreleased (fork): placement tools keep library attributes

`place_component`, `add_mounting_hole` and `duplicate_component` now place a
footprint over IPC with its library `(attr …)` flags, description, keywords and
3D models, as `update_pcb_from_schematic` has done since #789. A footprint
whose `(attr …)` or `(model …)` the shared reader cannot represent is now
refused by these tools too, rather than placed without it.

## Unreleased (fork): `export_specctra_dsn` falls back to KiCad's exporter

`export_specctra_dsn` takes an optional `exporter`:
- `auto` (default): when the strict Rust exporter refuses a board, or the board has a `.kicad_dru`, the DSN comes from KiCad's own exporter (`pcbnew.ExportSpecctraDSN` on the same IPC snapshot), and the result's `method` is `kicad_native_pcbnew`.
- `strict`: restores the previous behaviour, including the up-front `.kicad_dru` refusal.
- `kicad`: always uses KiCad's exporter.

Boards the strict exporter accepted are exported exactly as before.

In KiCad's DSN, zones are removed from the routing job and listed in `removed_planes`. Their nets are routed as ordinary nets. Layers KiCad types `power` are listed in `power_layers_not_routed`. The reverse manifest for such an export is schema 2. `plan_specctra_ses_import` and `apply_specctra_ses` accept schemas 1 and 2.

The SES importer now accepts Freerouting 2.1's repeated via padstacks, and drops exact repeated wires instead of refusing the session. The plan reports how many were dropped as `duplicate_wires_dropped`.

## Unreleased (fork): `design_intent` toolset

There are six new tools: `engineering_calc`, `get_design_intent`, `set_design_intent`, `apply_design_intent`, `plan_tie_placement` and `check_design_intent`.

They store intent in `<project>.intent.json`. When applied, intent writes net classes named `intent_<net>` into the `.kicad_pro` and rules named `intent: …` into the `.kicad_dru`. Applying intent removes stale classes and rules with those names; other classes and rules are untouched.

`apply_design_intent` defaults to `dry_run: true`.

## Unreleased (fork): placement on real outlines, pin-level decoupling

- **`score_placement`:**
  - A non-rectangular outline is now judged against its real geometry, so the verdict can be `pass` where it used to be `outline_unproven`.
  - New field `outline_checks` (`rectangle`, `real_outline` or `none`), and new list `edge_overhangs`.
  - Decoupling `distance_mm` is now pad edge to supply pin, not cap centre to IC courtyard, so scores on existing boards change.
- **`place_decoupling_caps`:** caps are placed beside their supply pins, the plan gains an `unplaced` list, and `planned_moves` entries can carry `pin`, `pin_distance_mm` and `within_limit`.

## Unreleased (fork): AI-control tools

- **New tools:** `route_path`, `render_board_png` (returns a text block plus an image block), `checkpoint_board`, `diff_board`, `restore_checkpoint`.
- **`run_drc`:** takes `detail: "summary"`, and every response includes `by_rule`.
- **Errors:** an error caused by KiCad's `AS_NOT_READY` now has kind `editor_not_ready`, with `retry_after_s` and `original_kind`.

## Unreleased (fork): ordering loop

- **New tools:** `apply_fab_rules` (`design_intent`), `assign_lcsc_parts` (`integration`).
- **`export_manufacturing_package` with `fab_house: jlcpcb`:**
  - Without `bom_fields`, the BOM now has columns Comment, Designator, Footprint and LCSC Part #, grouped by Value, Footprint and LCSC. Before, it had KiCad's default columns.
  - BOM rows without a valid LCSC number make the package `complete: false`; list exempt references in `allow_unsourced`.
  - A `gerbers-<board>.zip` entry (`type: gerber_zip`) is added.

## Unreleased (fork): review fixes

- **`route_path` and `fanout_to_plane`:** they now run KiCad DRC before and after by default (`drc_gate`). They are refused, and undone, when DRC finds a new error or more unconnected items. Responses carry a `drc_gate` evidence object, and fan-out carries `plane_source`.
- **`apply_specctra_ses`:** new errors are compared by identity. A new short now fails the import even when it is offset by a fixed error of the same rule.
- **`apply_design_intent`:**
  - Impedance nets get per-layer `intent: impedance <net> <layer>` rules instead of one width rule.
  - Current nets get `intent: width <net>` restricted to `(layer outer)` on boards with inner layers, plus `intent: width <net> inner`.
  - The `requirements` entries gain `current_width_mm`, `inner_current_width_mm`, `impedance_widths` and `impedance_unmodelled`. `track_width_mm` is now the net-class width.
- **`check_design_intent`:**
  - The `impedance` check's `measured` is a length profile (in/out of tolerance, unmodelled, uncoupled, Z range, measured gap).
  - The `track_width` check reports `undersized_length_mm` against outer and inner minimums.
  - The `voltage_drop` check adds `unreachable_pads`, `copper_temp_c` and `tracks_only`, and can be `unverified` where it used to pass.
- **`diff_board`:** adds `other_changes`, `project_files`, `renamed_from`, and `length_by_layer_and_width` per net.
- **`restore_checkpoint`:** also restores the project, rules and intent files saved with the checkpoint. It refuses ids that are not plain names, and checkpoints whose stored sha256 does not match.
- **`engineering_calc`:** refuses non-physical inputs with `invalid_argument`.
- **`apply_fab_rules` (JLCPCB):** the NPTH rules now match on the pad type, and the rules are written in authored order.

## Unreleased (fork): STM32 demo fixes

- **`route_path`:** takes `routes` (several nets in one call). The response always has `routes`, and keeps the flat `net`/`segments`/`vias`/`routed_length_mm` fields for a single route.
- **`set_design_intent`:** gains `plane_layers` and `remove_nets`.
- **`check_design_intent`:** new check kind `net_on_board`. Pair coupling now ignores partners further than 3 dielectric heights away and combines several partner segments.
- **`export_specctra_dsn`:** adds edge-clearance keep-outs, so routes keep the `.kicad_dru` edge clearance.
- **`export_manufacturing_package` (JLCPCB):** the CPL leaves out footprints marked `exclude_from_bom`.
- **`assign_lcsc_parts`:** an explicit `parts` choice already present on the symbol reports `ok`, not `assign`.

## Unreleased (fork): delete_zones

- **New tool:** `delete_zones` (`pcb_routing`).

## Unreleased (fork): rotated pads in Specctra export

- **`export_specctra_dsn`:** boards with pads rotated inside their footprint (common on two-sided boards) now export through KiCad's exporter. They used to fail with "DSN is missing pin name". No argument or response changes.

## Unreleased (fork): keep-outs, layer retype, mixed layers

- **New tool:** `add_keepout_area` (`pcb_routing`): `board`, `name` and `points` are required; `layers`, `tracks`, `vias`, `copper_pour`, `pads` and `footprints` are optional.
- **`add_layer`:** an existing inner copper layer named with a different explicit `layer_type` is now retyped rather than refused. The response has `retyped_layer`, `from` and `type`.
- **`export_specctra_dsn`:** a `mixed` inner layer that carries a pour stays a signal layer in the DSN. It used to be retyped to `power`.

## Unreleased (fork): delete_vias, set_footprint_text

- **New tools** (`pcb_board`):
  - `delete_vias`: `board` plus `uuids` and/or `at` [{x, y, net?}]; optional `tolerance_mm`, `dry_run` (default true).
  - `set_footprint_text`: `board`; optional `references`, `side`, `field` (reference|value), `thickness_mm`, `size_mm`, `visible`, `dry_run`.

## Unreleased (fork): route_specctra_dsn reports the router's result

- **`route_specctra_dsn`:** the response gains `routing` (`complete`, `initial_unrouted`, `unrouted`, `violations`, `score`, `autoroute_passes`, `source`) and `warning`. `final_state` is unchanged (job state only); read `routing.complete`, not `final_state`, to know whether the board was routed.

## Unreleased (fork): design-intent defaults and IPC-2152

- **`Tie.max_mm` is optional:** it is `Option<f64>` in Rust. Rust code that builds a `Tie` literal needs `max_mm: Some(x)` and `..Default::default()`. Existing intent JSON files read unchanged.
- **New optional intent fields:** net `standard` and `rise_time_ns`; tie `kind`, `max_path_mm` and `max_vias`. A tie without `kind` still needs `max_mm` (or `max_path_mm`).
- **Width requirements change:** IPC-2152 replaces IPC-2221. The two curves cross near 1 A (1 oz outer, 10 °C): below that IPC-2152 is narrower, above it wider. Inner widths are no longer about 2.6× the outer (0.5 oz inner is about 1.5×). Re-run `apply_design_intent` so the rules pick up the new widths.
- **Existing boards can flip either way in `check_design_intent` `track_width`:** on the Ethernet board, +5V and VBUS (1.5 A, routed at 0.53 mm) now fail against 0.564 mm, while /RP_1V1 goes from fail to pass (0.279 mm needed; 0.9 mm of narrower neck is within the 1 mm allowance).
- **`engineering_calc` width_for_current:** takes `method` (`"ipc2152"`, the default, or `"ipc2221"`).
- **Responses:**
  - `requirements[].sources` and `tie_requirements` are added.
  - `check_design_intent` adds `required.sources` on tie checks.
  - `check_design_intent` adds a `tie_path` check for every tie that has a `kind`, `max_path_mm` or `max_vias`. `measured` holds `from_pad`, `to_pad`, `net`, `path_mm`, `vias`, `layers`, `est_inductance_nh`, `est_capacitance_pf` and `unmodelled_mm`. The check is `unverified` with the reason when the pads are not joined by routed tracks, or when a zone may carry the connection.
  - Intents that set a tie `kind` can now get new `fail` results from `tie_path`.
  - `get_design_intent` and `set_design_intent` resolve defaults against the project's saved `.kicad_pcb` when it exists (as `apply_design_intent` does), and add `stackup_basis` saying which stack-up was used. Without a board file it reads "assumed default stack-up". Tie and skew defaults in those outputs can change on boards that are not 4-layer.
- **Diff pairs share pair-level fields:** `standard`, `rise_time_ns`, `impedance_ohm`, `impedance_tolerance_pct`, `gap_mm` and `max_skew_mm` set on one net of a pair now apply to both; the inherited value's source reads "user, set on pair partner …". `set_design_intent` refuses a pair whose two nets set different values.
- **Edge-rate skew default:** it now converts time to length at the slowest routable signal layer (a stripline, where one is modelled), not the outer microstrip, so it can come out tighter.
- **Older builds cannot read new intent files:** the intent schema uses `deny_unknown_fields`, so an intent with `standard`, `rise_time_ns`, `kind`, `max_path_mm` or `max_vias` (or a tie without `max_mm`) is refused by builds before this change.

## Unreleased (fork): Tier 1 fixes (mixed-layer plane nets, CPL pads-only, mirrored bottom text)

- **`export_specctra_dsn`:** a fully fanned plane net whose inner pours are all on `mixed` layers now stays in the routing job; it used to be dropped like a `power`-plane net. The response gains `kept_for_mixed_planes` (list of net names) and a warning naming them. `left_to_planes` no longer lists those nets.
- **`export_manufacturing_package` (JLCPCB):** footprints marked `exclude_from_pos_files`, `exclude_from_bom` or `dnp` (and `board_only` alongside one of those, or with no pads) no longer make the package incomplete. Their designators are removed from the BOM when the row has no LCSC number, and pad-less `board_only` rows are dropped from the CPL. A `board_only` footprint with pads is still a placement. The response gains `not_placed: [{reference, reasons, removed_from_bom}]` and a non-blocking `notes` array naming each designator removed from the BOM; the summary lists them. A sourced row whose footprint is not placed still fails, and the mismatch warning names the attribute. `allow_unsourced` is no longer needed for pads-only footprints.
- **`add_board_text`:** text on a back layer (`B.SilkS`, `B.Cu`, `B.Fab`, …) is now mirrored by default, on both the IPC and the file path. New optional `mirror` (boolean) overrides that. The response gains `mirrored`.


## Unreleased (fork): plane-connection check

- **New `check_design_intent` check, `plane_connection`, one per SMD pad on a plane net.** A plane net is one whose zone covers at least 25 % of the board's Edge.Cuts box on an inner layer, or one the intent names (net `plane_layers`, or role `plane`). Only vias landing on those plane layers count. It is on by default, so **existing boards get new `fail`s**: 21 of 140 plane pads on the Ethernet board, 1 of 60 on the module board, 1 of 49 on the demo board.
  - `measured`: `pad`, `net`, `layer`, `connection`, `stub_mm`, `vias`, `target` (`via` [x, y] or `through_hole_pad`, plus `lands_on`), `est_inductance_nh`, `unmodelled_mm` and `through_pads`. It may also hold `pour`, `via_shared_with`, `warnings` and `exception`.
  - `connection` is one of `via`, `via_in_pad`, `pour`, `long_stub`, `daisy_chain`, `shared_via`, `shared_via_ok`, `shared_pad_ok`, `no_via`, `none`, `invalid_limit` or `excepted`.
  - `est_via_nh` (information only): the barrel from the pad's layer to the plane it lands on, from Johnson's formula via `barrel_nh`. It is not counted against the limit.
  - `required`: `max_stub_mm`, its `source`, `plane_layers`, `plane_spacing_mm` and `regime` (`closely_spaced`, `widely_spaced` or `unknown`).
  - `stub_mm` is the connecting trace: routed track outside the pad and outside the target via (or through-hole pad). A via in the pad is 0. It is not fan-out's centre-to-centre stub.
  - **Each pad is assigned a via of its own where one is free** (pads of one part may share). Sharing is judged only for a pad left without one:
    - capacitor–capacitor fails (UG483);
    - capacitor–device fails on opposite sides, or when the planes are ≤ 0.5 mm apart;
    - capacitor–device on the same side with planes > 0.5 mm apart passes as optimal (`shared_via_ok`, LearnEMC widely-spaced page);
    - an unknown regime, or another pair, passes with a warning.

    A supply pin reaching the plane through its capacitor's pad is judged the same way (`shared_pad_ok`). A path through an IC's exposed pad and its vias passes with a warning.
  - **Via-in-pad warning:** a via whose annulus overlaps the pad (shorter side under 1 mm) of a 2-pad part adds a tombstoning warning to `warnings`; the status is not changed.
- **New statuses:** `excepted_pass`, `excepted_fail` and `excepted_unverified`. A pad covered by a `plane_exceptions` entry is judged by that kind's alternative rule. Its `measured.exception` holds the kind's own measurements, and `detail` also says what the plain plane rule would have given. `summary` gains a count for each new status. Callers that only expect pass, fail or unverified must handle them.
- **New check kind `plane_exception`:** one per exception. It covers the exception-level result (tie points, PGND vias, references the board lacks, an exception that matches no pad) and is pass, fail or unverified.
- **New response fields:** `check_design_intent` adds `plane_connection` (per net: `by_status` and `worst_failing`). `get_design_intent` and `set_design_intent` add `plane_connection` (the default limit and its source, the overrides, the exceptions).
- **New optional intent fields:**
  - `max_plane_stub_mm`, intent-wide and per net. An explicit `null` in `set_design_intent` restores the default.
  - Net `plane_layers`: the copper layers that are the net's plane.
  - `plane_exceptions`: a list of tagged objects. `kind` and a non-empty `source` are required, `reason` is optional, and unknown fields are refused. `set_design_intent` replaces the whole list and refuses parts, pins or nets that the saved `.kicad_pcb` lacks.
  - Existing intent files read unchanged. Builds before this change refuse files that use the new fields (`deny_unknown_fields`).
- **Exception kinds, one worked example each:**

  ```json
  {"kind": "switching_hot_loop", "regulator": "U3", "input_caps": ["C20", "C21"], "pgnd_pins": ["U3.7"], "max_path_mm": 3.0, "min_vias": 2, "source": "TI LMR33630 datasheet §10.1"}
  ```
  Each input cap's GND pad must join a PGND pin with no via (the search may not use vias) and within `max_path_mm` (default 1 nH ÷ L′, about 3.0 mm), either routed or through a shared filled pour. The PGND node needs at least `min_vias` (default 2) plane vias within the plane-stub limit of the PGND pins or the regulator's PGND pads.

  ```json
  {"kind": "crystal_local_ground", "crystal": "Y1", "load_caps": ["C3", "C4"], "vss_pin": "U1.47", "source": "ST AN2867 §5"}
  ```
  The load caps' and the crystal's pads on the VSS net must join `vss_pin` within `max_path_mm` (default: the crystal tie's 6 mm). Vias are allowed but reported.

  ```json
  {"kind": "split_ground", "analog_net": "AGND", "digital_net": "GND", "tie": "U5.4|U5.9", "source": "ADS1115 datasheet §10"}
  {"kind": "split_ground", "analog_net": "AGND", "digital_net": "GND", "tie": "NT1", "converter": "U5", "max_tie_mm": 5, "allowed_bridges": ["FL1"], "source": "…"}
  ```
  There must be exactly one tie between the nets. Every non-capacitor part with pads on both nets counts as a tie (net tie, 0 Ω, bead, solder bridge, jumper, connector) unless it is listed in `allowed_bridges`; the named tie and converter are not counted. A tie part must be within `max_tie_mm` of the converter. `analog_net` pads are plane-checked against that net's own zones. The check adds a note that ADI MT-031 now prefers a single plane.

  ```json
  {"kind": "no_plane", "net": "GND", "star_point": "J1.2", "source": "2-layer board"}
  ```
  Each SMD pad on the net must reach `star_point` by its own trace, not through another part's pad, within the optional `max_path_mm`. Without `star_point` the pads are `excepted_unverified` ("the plane rule does not apply").

  ```json
  {"kind": "vendor_reference_ground", "pad": "C3.2", "via_pin": "U1.F23", "source": "Nordic nRF52840 OPS v0.5 §56.8"}
  ```
  The pad is exempt from its own plane via. It must join `via_pin` on its own layer with 0 vias within `max_path_mm` (default 1 nH ÷ L′, about 3.0 mm), reported as `excepted_pass` or `excepted_fail` with the path. Source `nordic-nrf52840-ops-v0-5` §56.8: "grounded via VSS_PA pin F23 … to create additional filtering of harmonic components".

  ```json
  {"kind": "datasheet", "pad": "U2.5", "rule": "EP to the shield pour only", "source": "XYZ datasheet §9.2"}
  ```
  `pad` (`REF.PAD` or `REF`) is required; `net` only narrows it, and a net-wide waiver is refused. The matched pads are reported `excepted_unverified` with the rule.
- **Default limit:** 0.5 nH ÷ L′ of a 0.3 mm outer trace. That is 1.5 mm on JLC04161H-7628, or 1.0 mm when the outer layer has no reference plane.
- **`fanout_to_plane` is unchanged:** its `max_stub` default stays 2.5 mm, measured centre to centre (see FORK_CHANGES Pass 18).
- **Real pad shapes:** circle, oval and roundrect pads join copper by their real outline, not their bounding rectangle (`CopperPad.outline`). This also affects `tie_path` and `voltage_drop`.
- **Connectivity in the shared track graph** (`net_graph`, used by `tie_path` and `voltage_drop` too) now joins copper that KiCad connects but the old exact-node graph missed:
  - a track end inside a via's annulus;
  - a dangling track end within (w1 + w2) / 2 of another node;
  - a track crossing a pad without ending in it.

  As a result, `tie_path` and `voltage_drop` can turn "not routed" or `unverified` into a measured result.

- **Final-review changes:**
  - A tie's plane leg reads the zone fill. With an unfilled zone the tie is `unverified`.
  - A crystal leg over track with no reference plane is `unverified`, or fails above the guide.
  - A through-hole pad is owned like a via.
  - A capacitor sharing with a connector pin fails; sharing with an unclassified part is `unverified` (new `connection` value `shared_pad`).
  - `via_shared_with` now appears on the owner too.
  - `plane_connection` in the response is `{"note": "no plane nets found …"}` when no plane net exists.
  - A `split_ground` tie given as a part needs `converter` (refused on load without one).
  - The Specctra export leaves a net to its plane only when the zone's fill reaches every via and through-hole pad. An unfilled zone keeps the net in the job.

## Unreleased (fork): Tier 1 review fixes (tie legs and budgets, validation on load, plane pieces)

- **Intent files are validated when read.** `get_design_intent`, `apply_design_intent`, `check_design_intent` and `plan_tie_placement` now fail on a file that `set_design_intent` would refuse (a tie with no `max_mm` / `max_path_mm` / `kind`, an unknown `kind` or `standard`, a non-positive number, a pair with conflicting values). Fix the file or rewrite it with `set_design_intent`.
- **`tie_path` verdicts change.**
  - Every leg is judged: all shared nets for `crystal` and for ties with only `max_path_mm` / `max_vias` (it used to be the shortest one); the supply and return legs for `decoupling` and `core_regulator_cap`.
  - `crystal`: Σ C′·len (+ 0.4 pF per via) against `budget_pf` 0.5, and a flat 6 mm `max_path_mm` (it was 0.5 pF ÷ C′, about 5.5 mm on the default stack and 12 mm on a 2-layer board).
  - `decoupling` / `core_regulator_cap`: `loop_inductance_nh` (tracks + via barrels + plane, both legs) against `budget_nh` 6 / 5. These kinds no longer have a default `max_path_mm` (it was about 6 / 3 mm). The old budgets of 2 / 1 nH covered the supply leg's tracks only.
  - A capacitor on a plane net is now measured through the plane instead of `unverified`.
  - A leg with no reference plane under its tracks makes the tie `unverified` (or `fail` above `unmodelled_path_mm`, 6 / 3 mm).
- **`tie_path` response.**
  - `measured.legs[]` is new; `measured.loop_inductance_nh` is new for the decoupling kinds.
  - The top-level `measured` fields now describe the governing leg and add `carried_by`, `via_barrel_mm`, `track_inductance_nh`, `via_inductance_nh`, and for a plane leg `plane_span_mm`, `plane_inductance_nh`.
  - `est_inductance_nh` now includes via barrels and the plane; `est_capacitance_pf` includes 0.4 pF per via. Both are always numbers (they were `null` when nothing was modelled); `unmodelled_mm` says how much track they leave out.
  - `required` adds `budget_pf`, `budget_nh`, `unmodelled_path_mm`.
  - "not routed" now reads "no path found in the track graph…".
- **`tie` (placement) defaults.** A tie with a kind and no `max_mm` defaults to 6 mm (`crystal`) or 2.5 mm (`decoupling`, `core_regulator_cap`), not to the path limit. A tie whose limits do not resolve is `unverified` with `required.max_mm: null`.
- **`tie_requirements[]`** (get / set / apply): adds `budget_pf`, `budget_nh`, `unmodelled_path_mm`; `max_mm` can be `null`.
- **`plane` check.** `measured` adds `filled_pieces` (per layer), `track_length_mm`, `narrowest_track_mm`. A zone that is not filled in the board file, or whose fill is in more than one piece on an inner layer, is now `unverified` (it was `pass`). A plane net with `current_a` now also gets a `track_width` check on its tracks.
- **Pairs.** `max_length_mm` on one net of a pair applies to both.
- **`usb2_fs`.** The default skew is the edge-rate bound (tens of millimetres), not 1.27 mm. Re-run `apply_design_intent` to update the DRC skew rule.
- **`engineering_calc` width_for_current.** The half-ounce note is in `assumptions`, not `warnings`; power nets no longer carry it as a requirement warning.
- **`export_specctra_dsn`.** Adds `kept_for_partial_planes` (fully fanned plane nets kept in the job because their solid-plane pour does not lie under every via and through-hole pad) and a warning. `left_to_planes` no longer lists those nets. The refusal for a renamed copper layer has a longer message.
- **Graph (internal).** `net_graph` joins overlapping track nodes with `Track` edges as long as their distance; path lengths over such joins grow by that distance.


## Unreleased (fork): Tier 1 third-review fixes

- **`tie_path`, `crystal`.** `budget_pf` (0.5 pF) is compared with the whole node: Σ C′·len over every track of the net plus 0.4 pF per via of the net. A short path with a stub left beside it now fails. Legs add `net_capacitance_pf`, `net_track_mm`, `net_vias`, `net_unmodelled_mm`; `est_capacitance_pf` is still the path's share. `required.sources.budget_pf` says so.
- **`tie_path`, verdict.** A failure is `unverified` only when the exceeded limit is on a net whose zone was not measured; the loop total still fails when the other legs alone exceed the budget. An inner pour that a via of the net drops into but no measured leg uses now counts as unmeasured. `plane_leg` tries every plane layer, so some legs that were track-only or unmeasured are now measured through the plane.
- **`tie` and `plan_tie_placement`.** Distances are pad edge to pad edge by the true pad outline (circle, oval, roundrect), not the bounding rectangle: round and oval pads measure farther apart than before.
- **`plane_connection`.**
  - A via or track end whose copper overlaps a pad joins it (no track needed): pads that were `unverified` "not connected", or failed `long_stub` / `daisy_chain`, can now pass.
  - A way down landing on a plane zone with no fill in the file, or only on a smaller piece of the fill than its main piece, gives `unverified` instead of `pass`. Refill zones and save before checking.
  - New `connection: "pour_island"` (`fail`): a pad whose pour is the net's only plane layer touches only an isolated piece of it. `measured.pour.on_main_piece_or_joined` is new for such pads.
  - Ways down are assigned by a matching, so fewer pads report `shared_via` / `via_shared_with`.
  - `switching_hot_loop`: `plane_vias_at_pgnd` counts vias landing on a main fill only; `vias[]` adds `on_main_fill`; enough vias only counting the others is `excepted_unverified`.
- **`plane` check.** A plane net with no inner pour (two-layer board) is judged on its outer pour's pieces: more than one piece is `unverified`. `measured.judged_layers` is new.
- **`plane_connection_summary`.** `worst_failing[]` includes `excepted_fail` pads and each entry has `status`.
- **`export_specctra_dsn`.** A fully fanned plane net leaves the job only when its solid-plane fill joins every via (within its layer span) and through-hole pad into one connected piece; a split plane keeps the net in the job (`kept_for_partial_planes`).
- **KiCad ≤ 9 boards.** Zones written `(net 3) (net_name "GND")` and arcs written `(net 3)` are now read by the design-intent checks and the Specctra plane test (they were skipped).
- **`route_specctra_dsn`.** `routing.final_score_estimated` is new: `true` when Freerouting's log had no stage-completed line and the counts are the last pass's; the warning says so.
- **`tie_path`, pinless `crystal`.** A net with a zone, a `plane` or `power` role, or a ground name (`GND`, `…GND`, `GND…`, `VSS…`, `0V`) that also reaches parts other than the crystal, its target and its load capacitors is a leg with `status: "not_judged"` and a reason; only the oscillator nets are held to the pF budget and path guide. A pinless tie with every shared net exempt is `unverified` and lists each net's reason.
- **`plane_connection`, `pour_island`.** A piece of the pour counts as the plane when the net's copper (tracks and vias on any layer) joins it to the main piece of that layer. A via or through-hole pad on the piece, or reached from it, counts only if the walk reaches the main piece through it; one joined to nothing leaves the pad `pour_island`.

## Unreleased (fork): grouped autoroute, per-net SES import, rip-up (Pass 22)

- **`export_specctra_dsn`: new optional `nets` and `net_classes`** (arrays of names). Either makes a *grouped* export:
  - Only the named nets (and every member of the named KiCad net classes; `Default` means the nets with no other class) are in the routing job. Every other net leaves the DSN network: its pads stay as obstacles with no net, its copper becomes keep-outs.
  - All existing tracks and vias, locked or not, are held fixed: the group's own copper is written `(type fix)` and is not echoed in the session. The "existing routing must be locked" refusal does not apply to a grouped export. Arcs are still refused.
  - Always uses KiCad's exporter (`exporter: "strict"` with a group is refused).
  - Response adds `group`: `nets` (in the job), `not_in_job` (`[{net, reason}]`: single pad, left to its plane, no pad), `nets_held_fixed`, `fixed_group_wiring`; and a warning.
  - An unknown net or class is refused; a group with no routable net is refused.
  - The manifest gains `routing_group` and `supported_profile.existing_routing_fixed` (all existing items are counted, not only locked ones). Older Konnect builds refuse these manifests (unknown field).
- **`plan_specctra_ses_import`:** new optional `nets` (only those nets' routes; each must be in the job). Response adds `nets` (`[{net, tracks, arcs, vias, length_mm}]`), `routing_group`, and `preserved_locked_routing.all_existing_fixed`.
- **`apply_specctra_ses`:**
  - New optional `accept` (`"all"`, default and unchanged behaviour, or `"per_net"`), `require_complete` (per-net only; drops partial nets) and `nets` (import a subset).
  - `per_net`: each net is judged on KiCad's DRC of the board with the routes (project rules, zones refilled): kept when it adds no DRC error (by identity, blamed on the nets of the created items involved) and joins something (fewer unconnected items or none left). Rejected nets are dropped and the kept ones re-imported in one commit (`Import Freerouting SES (k of n nets)`), up to 4 rounds. New errors that no imported net can be blamed for, or another net losing connections after the zone refill, roll the whole import back.
  - Every response (both modes) adds `accept`, `summary` (`nets_imported`, `nets_complete`, `nets_incomplete`, `nets_rejected`, `nets_without_routes`, `rounds`, `verified_by`), `nets[]` (`net`, `status` imported/rejected/no_routes, `reason`, `tracks`, `arcs`, `vias`, `session_length_mm` (the session's length for the net, imported or not), `unconnected_before`, `unconnected_after`, `complete`, `new_drc_errors`, `board_length_mm`, `board_vias`) and `unconnected_by_net` (the whole board after the import), plus `preserved_locked_routing.all_existing_fixed`.
  - `track_count` / `arc_count` / `via_count` now count what was imported (equal to the plan in `all` mode).
  - With `per_net` and nothing kept the call succeeds with `created_count: 0`, `undo_description: "nothing imported"`, and the candidate is the unchanged board.
  - The `all`-mode rollback message now lists new errors by net and points at `per_net`.
- **New tool `rip_up_nets`** (`pcb_board`, live only): deletes the tracks, arcs and vias of `nets` and/or every net on the pads of `footprints`, optionally inside `region` (`{x0, y0, x1, y1}` mm), keeping locked copper unless `include_locked`. Dry run by default. One undo step (`Rip up nets`), items verified absent. Response: `count`, `by_net` (tracks, arcs, vias, length), `locked_kept`, `items`, `undo`, `next_step`.
- **Empty sessions.** A session with no wire or via (the router routed nothing) is no longer refused as malformed. `plan_specctra_ses_import` returns an empty plan with a `warning`; `apply_specctra_ses` refuses it with `accept: "all"` and reports every net `no_routes` with `accept: "per_net"`.
- **`apply_specctra_ses` `<candidate>.drc.json`** now holds Konnect's parsed DRC report of the final board (violations, `unconnected_items`, `schematic_parity`). It used to be written empty, because `run_drc` deletes KiCad's own JSON after parsing it.
- **Counts:** 248 registered tools (255 with meta-tools); `pcb_board` has 19.
- **Review fixes (same pass):**
  - `rip_up_nets` with `footprints` no longer takes every net on the part's pads board-wide. It walks the copper connected to the part's pads, stopping at other parts' pads and, on plane nets (a zone or intent role `plane`), at vias and at the pour. New `footprint_walk` (`[{footprint, net, plane_net, items, stopped_at}]`). Named `nets` still go whole. `region` now takes an item when any part of a track or arc lies in it (it took only items with an end point inside).
  - `apply_specctra_ses` `per_net`: new optional `groups` (arrays of nets kept or dropped together; refused with `accept: "all"`). Pairs and skew groups from the design intent, the `.kicad_dru` pair/skew rules and `_P`/`_N`, `+`/`-` names are kept or dropped whole; the response lists them in `groups`. `nets[].decided_by` (`judged`, `group`, `bisection`) is new.
  - Trials run offline on the imported board's text, so the undo history holds at most three entries (trial import, its rollback, the re-import of the kept nets). New `undo` (`entries_added`, `last_entry`, `warning`); `undo_description` is now the real label of the last entry (`Import Freerouting SES`, `Import Freerouting SES (k of n nets)`, or `Rollback failed Freerouting SES import` when nothing was kept), and `next_step` warns not to undo past it.
  - A fault no net can be blamed for (an unattributed DRC error, or another net losing connections) is traced by delta-debugging bisection (at most 2·units + 8 extra trial DRCs, capped at 64) and only the nets that bring it are rejected; it rolls the whole import back only when bisection runs out. `summary.trial_drcs` is new.
  - A trial or final DRC without an unconnected list now fails the import (it read as "all complete").
  - The candidate and its `.drc.json` are written last, each atomically; a failure removes them and takes the import off the board, so the error now means what it says.
- **`export_specctra_dsn` (review fix):** a `net_classes` class whose nets were all left to their planes is no longer refused as unknown; with nothing to route at all, the refusal names every requested net with its reason.
- **Final follow-up (same pass):**
  - `rip_up_nets` footprint walk: on supply nets (plane, intent role `power`, ground-like name, or more than 3 pads) it also stops at the first branch, a tap onto another track's body or a node where 3 or more tracks meet. So a shared trunk and other parts' taps stay; a part's own segment up to the branch goes whole. `footprint_walk[]` gains `supply_net`; `stopped_at` can hold `branch`.
  - `apply_specctra_ses` `per_net`: pairs and skew groups are built from the job's nets. A routed half whose partner has no routes and was still unconnected before the import is rejected (`decided_by: "group"`).
  - Konnect's DRC copies of the project report unconnected items even when the project ignores them.
  - Trials leave out teardrop zones the import created for the nets they drop.
  - The re-import of the kept nets also fails on more unconnected items than its trial or another net's regression.
  - A rolled-back import's error carries the undo warning.

## Unreleased (fork): `check_routability` pre-check (Pass 23)

- **New tool `check_routability`** (`placement` toolset, read-only; live board over IPC when open, else the saved file). Arguments: `board`; optional `nets` / `net_classes` (same group meaning as `export_specctra_dsn`; unknown names refused), `signal_layers` (copper layer names; default the stack-up's `signal` and `mixed` layers), `cell_mm` (0.25–5, default 1), `layout_efficiency` (0 < E ≤ 1, default 0.13), `airwires` (`auto` default, `kicad`, `mst`).
- **Response:** `verdict` (`doomed` | `tight` | `fine`), `reasons[]` (`metric`, `level`, `detail`, `measured`, `threshold {id, value, kind: sourced|judgement, source}`), `recommendation`, `airwires` (`source`: `kicad_drc` or `mst`, `fallback_reason`, `total`, `demand`, `plane_net_airwires`, `outside_group`, `plane_nets`), `rules`, `crossings`, `escape[]`, `cuts {doomed[], worst[]}`, `channels[]`, `congestion`, `density`, `pin_density`, `rotation_hints[]`, `thresholds[]`, `board_source`, and `group` for a grouped check.
- No existing tool changed. `placement` then listed 6 tools (8 since Pass 29).
- Review follow-ups (same pass):
  - `rules` gains `plane_layers` (power-typed inner layers), `ambiguous_plane_layers` (signal-typed inner layers poured over at least half the board), `ambiguous_plane_layers_note` and `proof_layers` (the layers the doom proofs route on).
  - `escape[]` gains `layers_needed_at_class_rules`, `needs_neck_down`, `interior_needs_via_at_class_rules_only` and `via_outside_ring_at_class_rules_only`; `grid` gains `c_at_fab_minimum`. `layers_needed` and the via lists are at the fab minimum.
  - `congestion.blocked_cells_with_demand` is new.
  - Channels are informational (`channels_note`).
  - Density only ever gives `tight`.
  - A group with nothing left to route returns `fine` with `group.note`; an empty array, a blank name, or a group of only plane or single-pad nets is refused.

## Unreleased (fork): low-inductance `fanout_to_plane` (Pass 24)

- **Changed default: `mode: "low_inductance"`.** `fanout_to_plane` now asks the `plane_connection` judge (as `check_design_intent` runs it, with the intent beside the board) which pads already pass, which are excepted, and each net's plane regime and connecting-trace limit. Every SMD pad that does not pass gets its own via against the pad. Pass `mode: "legacy"` for the old planner (nearest clear site, 8 directions, skips any pad whose track reaches a plane via).
  - **What callers will see differ:** a pad joined to its plane through a long trace, a daisy chain or a forbidden shared via is no longer skipped; it gets a via. Vias sit with the drill edge `via_hole_gap` (0.25 mm) from the pad edge, never in a small pad unless `via_in_pad: "filled_capped"`; beside the pads of a two-pad part, on the side facing the IC it serves; within the judge's limit (1.5 mm connecting trace on JLC04161H-7628) as well as `max_stub` (centre to centre).
  - **New optional arguments:** `mode` (`low_inductance` | `legacy`), `share_with_ic` (`auto` default | `never`), `via_in_pad` (`never` default | `filled_capped`), `via_hole_gap` (mm, default 0.25), `share_max_gap` (mm; default after the review: none, meaning the shared via must be butted against the pad, see below), `avoid_courtyards` (default true: no via under another part's body on the pad's side, the courtyard less its courtyard excess).
  - **`share_with_ic: auto`:** a capacitor pad takes a stub to an IC pin's via instead of its own via only when the IC pad is on the same side, the planes are > 0.5 mm apart in the stack-up (`regime: widely_spaced`), the via is within `share_max_gap` of the pad, and no other capacitor uses that via. An unknown stack-up never shares.
- **Response additions** (all modes): `board_source` (`ipc`, or `saved_file` for a dry run with KiCad closed), `mode`, `intent` (the intent file used, or null), `vias_planned`, `vias_shared`, `settings` (low-inductance mode), `pads[]` (low-inductance mode: one decision per pad on the nets, `action` = `via` | `via_in_pad` | `via_grid` | `share` | `tie` | `kept` | `exception` | `through_hole` | `not_planned` | `no_site`, with `reason`, `source`, `via`, `placement`, `stub_mm`, `via_gap_mm`, `hole_gap_mm`, `shares_via_of`, `symmetry`), and `self_check` (`stage`, `before` and `summary` counts by status, `failing`, `pads[]` with the judge's `status`, `connection`, `stub_mm`, `via`, `via_shared_with`, `warnings`, `exception`, `detail`). `fanouts[]` entries gain `placement`, `via_gap_mm`, `hole_gap_mm` and `shares_via_of` in low-inductance mode (absent in legacy mode). `next_step` names the failing count when the self-check still fails pads.
- **Dry run without KiCad:** `dry_run: true` now plans from the saved file when KiCad is not reachable or does not have the board open (board access `ApplyModeDependent`, was `LiveOnly`). Applying still needs the board open in KiCad.
- **Bug fixes that change plans in both modes:**
  - A via or stub never touches another part's pad, same net or not (Pass 18 finding: a capacitor's via inside a neighbour's same-net pad made a daisy chain). On the `fanout_regress2` fixture the QFN's exposed-pad grid drops from 9 to 5 vias, because 4 would touch a back-side capacitor's GND pad.
  - A tie into an exposed pad (`via: false`) no longer creates a via at its end on apply.
  - A tie's end is checked against copper on the pad's layer only (a via site still against every layer).
  - A via near a fracture slit of a filled plane (the zero-width cut KiCad uses to join a hole to the outline) is no longer refused as off the plane.
- An invalid intent file beside the board refuses the call (`InvalidArgument` on `board`).
- **Review fixes (same pass):**
  - `share_max_gap` now defaults to "butted": a shared IC via may be no further from the capacitor pad than an own via would be (drill edge `via_hole_gap` from the pad, plus 0.05 mm). Passing a number (e.g. 0.5) is an explicit opt-in to a short trace; `settings.share_max_gap_mm` echoes `"butted (no connecting trace beyond the own-via gap)"` or the number.
  - `pads[]` entries gain `pad_uuid` (when the file has one) and `at` (`[x, y]`), and `self_check.pads[]` rows gain `pad_uuid` and `at`: pad numbers repeat (a SOT-223's pin 2 and tab 2), so `pad` alone does not identify a pad. The `plane_connection` check's `measured` (in `check_design_intent` too) gains `pad_uuid` and `at`.
  - `self_check.stage` is `planned (dry run …)`, `applied (read back from KiCad)` or `nothing to place: the board as it is`. When an applied fan-out cannot be read back, the call still succeeds and `self_check` is `{"note": …, "stage": …, "before": …}` instead of an error.
  - `locked` is true only when items were actually created.
  - In `low_inductance` mode `skipped[].reason` is the decision's reason (e.g. `already passes plane_connection (via): …`, an exception, `no via site …`), no longer the fixed `already reaches its plane through a via`; use `pads[].action` to branch. `legacy` mode keeps the old strings.
  - A via or stub no longer enters a small pad of the same part on the same net (a neighbouring GND pin); only the part's exposed pad (short side ≥ 2 mm) stays free. This also applies to `legacy`.
  - The body test reads only the footprint's own side's courtyard (`F.CrtYd` for front parts, `B.CrtYd` for back parts), and the courtyard excess depends on the part: 0.15 mm for two-terminal chips smaller than 0603, 0.25 mm otherwise, 0.5 mm for connectors, 1 mm for BGAs.

## Unreleased (fork): Tier 2 integration fixes (Pass 26)

One definition of "plane net" (`plane_status`) now drives `fanout_to_plane`, `check_routability`, `check_design_intent`'s `plane_connection`, `rip_up_nets`' footprint walk and `export_specctra_dsn`.

- **Plane net:** a net whose zone copper (fill, else outline) on a layer covers at least 25 % of the board's outline box, with at least one such layer inner, or that the intent names (`plane_layers`, role `plane`). An outer-layer pour alone no longer makes a net a plane net in `check_routability` (it was ≥ 50 % of the board), and neither does a small zone on an inner layer in `fanout_to_plane` (it was any inner zone) or in `check_routability` (it was any zone on a power-typed layer). `check_design_intent` is unchanged (it used this coverage rule already).
- **`export_specctra_dsn`:**
  - A plane net with a solid inner plane (not `mixed`) always leaves the routing job. It used to stay in the job, routed as traces, unless the legacy fan-out walk found every pad fanned and its fill reached every via and through-hole pad. What the plane does not reach is reported instead: SMD pads with no way down, and vias or through-hole pads the fill misses directly or through the net's own tracks (`plane_status.nets[].off_plane`; through-hole ones are also open pads). `kept_for_partial_planes` is always empty now (kept for the response's shape). New response fields: `plane_pads_unconnected` (count), `plane_status` (`nets[]` with `plane_layers`, `why`, `disposition`, `disposition_reason`, `off_plane[]`, `fill_note`, pad counts by state; `unconnected_pads[]`; `fails_rule_pads[]`), `widened_classes[]`, `next_step`. The `not_in_job` reason for such a net changed to "it is left to its solid plane (plane_status) …".
  - Only the solid plane layers are retyped `power` in the DSN (was: every non-mixed inner layer that held any zone; KiCad itself writes power-typed layers as `power`).
  - A `.kicad_dru` `track_width` minimum that names a net (`A.NetName == '…'`) and is wider than the net's class moves the net into its own DSN class (`konnect_width_<n>`) at that width (`widened_classes[]`: `net`, `class`, `from_class`, `width_um`, `was_um`, `rule`).
- **`check_routability`:**
  - New top-level `needs_action[]` (`fan_out_plane_pads` and `join_through_hole_pads_to_plane` with `pads[]`; `rip_up_and_reroute` with `rip_up_nets[]` and `then_route_group[]`), `planes` (`unconnected_pads`, `fails_rule_pads`, `pads_needing_action[]`, `nets[]`), `airwires.plane_nets_in_job` (plane nets the export keeps: mixed-layer, or no inner plane; their airwires are now demand) and `airwires.demand_net_names[]`. `intent_note` when the intent beside the board cannot be read.
  - New reasons (all `tight`, judgement): `planes.unconnected_pads` (whole-board pre-check only), `crossings.blocked_everywhere`, `escape.row_rule`, `cut.neck_down`. The recommendation starts with the actions.
  - `doomed` now comes only from true lower bounds at the fab minimum: `escape.layers` is the ring-crossing bound (`escape[].layers_lower_bound`, `interior_crossing_ring`, `ring_gap_capacity`), `cut.lower_bound` compares the forced crossings with `capacity_lanes_at_fab_minimum`. The UG1099 row rule and the perimeter channel estimate (`layers_needed`) and class-width cuts give `tight`. Boards that were `doomed` only by those (an 8×8 BGA at 0.8 mm on two layers; the module "wall" board, 7 nets against 6 class lanes but 10 at the fab minimum) now read `tight`.
  - A net's own via or pour on a cut line counts as already crossing it.
  - Widths per net now include `.kicad_dru` minimums naming the net.
- **`fanout_to_plane`:**
  - Default `nets`: the plane nets with an inner plane layer, by the shared rule, read with the intent.
  - New top-level `unconnected_pads`, `needs_action`, `decisions` (count per action); `next_step` names the open pads and their blockers, and says when the export will leave their net to the plane. Through-hole pads the plane's fill misses are open pads too (`connection: "off_plane_fill"`).
  - **Compact by default:** `pads[]` holds only the pads that need action (self-check not `pass`, or a `no_site` / `not_planned` decision), each with `state`, `status`, `connection`, `detail`, `decision`, `decision_reason`. `verbosity: "full"` adds `all_pads[]` (the old `pads[]`), `fanouts[]`, `skipped[]` and `self_check.pads[]`. **Callers that read `pads[]` as every decision must pass `verbosity: "full"` and read `all_pads[]`.**
  - `exclude_pads` (array of `REF.PAD`): leave those pads out (`action: "excluded"`).
  - The DRC gate blames new errors by created KIID on the pads whose fan-out they name and deletes only those pads' items (`drc_gate.rejected_pads[]` with up to 3 errors each, `drc_gate.undo_entries` 2). An error that names no created item, errors on more than half the pads, more unconnected items, or remaining errors after the partial removal still undo the whole fan-out.
  - The input schema no longer advertises defaults for `via_size`, `via_drill`, `track_width` and `clearance` (a client that filled them in overrode the net classes). Omitted, each net's class applies (assignments, then patterns), with the width raised to a `.kicad_dru` minimum naming the net. `route_path` uses the same resolver.
  - Placement reasons: "against the pad" only when the via is butted against it; the 0.25 mm hole gap is cited as tombstoning only for two-terminal parts (a soldermask dam against solder wicking otherwise).
- **`apply_specctra_ses`:** imported copper of a plane net that makes one of its pads newly fail `plane_connection` (a daisy chain, a long stub) rejects that net in `per_net` (`reason` names the pads) and rolls back an `all` import.
- **`rip_up_nets` (footprint walk):** a net's walk stops where its copper enters its fill for every net (was: only nets with a zone or the intent role `plane`, which was every net with a zone); it stops at vias for plane nets by the shared rule (or intent role `plane`).
- **Pairs:** `_DP` / `_DM` names are a pair in `per_net` imports.

### Pass 26 review fixes

- **Plane net rule (M-D):** a zone on an inner layer typed `power` is a plane of its net whatever its size (KiCad itself exports a power-typed layer as a plane), so each rail of a split power layer is a plane net, fanned out and left out of the routing job. On other layers the 25 % coverage rule now also needs the pour to be the layer's largest (inner layers), and every `why` that uses it says it is a Konnect judgement.
- **`check_routability`:**
  - New `needs_action` entries: `join_plane_pieces` (`net`, `pieces[]` with `drops` and `at`, `airwires_between[]`), `refill_zones`, `check_plane_connectivity` (plane-net KiCad airwires no open pad explains), `fan_out_kept_plane_net_pads` (open pads of plane nets the export keeps in the job). Pad lists carry `count` and are capped at 20 unless `verbosity: "full"` (new argument).
  - New reasons: `planes.split_or_unfilled`, `planes.unexplained_airwires` (KiCad airwires only).
  - `planes` gains `kept_net_unconnected_pads`, `split_or_unfilled`, `unexplained_airwires`. `rip_up_nets[]` entries gain `supply` and list signal nets first.
- **`export_specctra_dsn`:** new `plane_fill_issues[]`, `kept_plane_pads_unconnected[]`, `retyped_signal_layers[]` (an inner signal-typed layer the DSN types `power`, with its plane nets and other nets' track count), with warnings. `next_step` lists the fill issues and the kept nets' open pads. The "Zones were removed" warning no longer says every zone net is routed.
- **`apply_specctra_ses`:** on a plane net the export keeps in the job (mixed pour, no inner plane), a pad that was open and is now joined by the imported traces against the own-via rule is accepted, with `nets[].plane_rule_warnings`; only a pad that was connected and now fails rejects the net. On other plane nets every new fail still rejects.
- **`fanout_to_plane`:**
  - A pad the DRC gate refused reads `decision: "refused_by_drc"` with the error and the advice (`exclude_pads`, remove the cause, or an intent exception); `next_step` says that planning again gives the same via.
  - A refused IC pin via takes the capacitor stubs that share it (`rejected_pads[]` entry with rule `shared_via_removed`).
  - `rejected_pads[]` entries gain `at`; stacked pads with one number are blamed apart. `exclude_pads` also accepts `REF.PAD@x,y`.
  - In summary mode `skipped[]` holds the skips that are not a pass (`no_site`, `not_planned`, `exception`, `excluded`), so scripts reading it for what is left are not silently satisfied. `verbosity: "full"` returns every skip as before.
  - `next_step` names a split or unfilled plane on its nets and the pads left unverified by it; a `no_site` pad of a net the judge does not judge (an explicit non-plane `nets`) counts as unconnected.
  - With no `.kicad_pro`, sizes are KiCad's default class (0.2 mm track and clearance, 0.6/0.3 via) with the `.kicad_dru` still applied, as in the pre-check (was 0.3 mm track, no `.kicad_dru`). Single-layer pads take the layer their own `(layers …)` names (a B.Cu card-edge finger in a front footprint).
- **Rule resolver:** `.kicad_dru` `A.NetClass == '…'` track-width minimums, and clearance minimums naming a net or class on either item, now count.

### Pass 26 re-review fixes

- **Plane nets (re-review Q4):** a pour that is a plane only by its power-typed layer (a local island under 25 % of the board) is a plane net only when it can serve the net's pads, each within 1.5 mm of its fill. Otherwise the net is **`kept_partial_plane`**: an ordinary net in every tool (not judged, not fanned by default, demand in the pre-check, in the export's job, its pour kept). It is listed in `plane_status.nets[]` with that disposition, in `check_routability`'s `airwires.plane_nets_in_job`, and in the export's `kept_for_partial_planes` (no longer always empty), with a warning. On a layer not typed power every pour over 25 % is a plane (both halves of a split signal-typed layer); the "largest pour" condition is gone.
- **`apply_specctra_ses` (re-review Q1):** a new `plane_connection` fail on any plane net rejects it, kept nets included; only a documented intent exception (`excepted_*`) passes. `nets[].plane_rule_warnings` is removed.
- **`export_specctra_dsn`:** the open pads of plane nets kept in the job (`kept_plane_pads_unconnected`) are left out of their net's `(pins …)` in the DSN, so the router never joins them by traces; `next_step` says joined plane pads would be rejected, and to fan them out or declare an exception.
- **`check_routability`:** a kept plane net's open pads' airwires are fan-out work (`plane_net_airwires`), not demand; `fan_out_kept_plane_net_pads` says they are left out of the job. An airwire between plane pieces is counted once, under `join_plane_pieces` (`planes.airwires_between_plane_pieces`); `planes.unexplained_airwires` and its reason count only the rest. `rip_up_nets[]` entries gain `locked` (the net has locked copper), ranked last.
- **`fanout_to_plane`:** summary `skipped` leaves out pads that pass after the fan-out (a stacked twin's via) and adds the pads the DRC gate refused.

### Pass 26 final check fixes

- **`check_routability`:** open pads of a plane net with only an outer-layer pour (`kept_no_inner_plane`) are listed under the new `join_outer_plane_pads` action (tool `route_path`, or the `no_plane` intent exception), not `fan_out_kept_plane_net_pads`. An airwire that ends on the copper of a left-out pad group is fan-out work, not demand.
- **`export_specctra_dsn`:** `next_step` gives the same advice for those pads.
- **Plane classification:** a power-layer island's reach is the net's `plane_connection` limit (intent `max_plane_stub_mm`, else the stack-up default), no longer a fixed 1.5 mm.

## Unreleased (fork): Tier 2 re-review fixes (Pass 27)

- **All JSON responses keep insertion order** (`serde_json` `preserve_order`): each tool's head keys come first. `check_routability` now leads with `verdict`, `recommendation`, `needs_action`, `reasons`, `rip_up_state`.
- **`check_routability`:**
  - New argument `previous_state` (the `rip_up_state` object the previous call returned). New `needs_action` entries: `stop_rip_up`, `route_by_hand`, `blocked_by_protected_or_recent_nets`, `connect_excepted_pads`, `fix_plane_rule_pads`, `join_off_plane_vias`.
  - `rip_up_and_reroute` gains `fallback_for`, `protected_blockers` (`net`, `protected`: `locked` or `pair`) and `recently_routed_blockers`; its `rip_up_nets[]` entries lose `locked` (locked nets are no longer proposed).
  - New reason `planes.rule_failing_pads`; plane reasons now also apply to a group pre-check.
  - `group.job_nets`. The `thresholds` table and the escape reports of parts with no reason come only with `verbosity: "full"`.
- **`plane_status`:** new pad state `excepted_unconnected`, counted as open by every tool; pad rows carry `exception`.
- **`fanout_to_plane`:** `pads[].site_advice` (`kind`: `rip_up_one_net` with `nets`, `move_part` with `parts`, or `no_single_change`, plus `text`) for `no_site` pads; `exclude_pads_unknown`; legacy-mode `decisions`; the "more than half" whole refusal applies only from 4 pads.
- **`export_specctra_dsn`:** `kept_nets_already_joined` (kept plane nets left out of the job because their pour already joins them); excepted open pads in `plane_pads_unconnected` and `next_step`; `next_step` is the second key.
- **`apply_specctra_ses`:** session wires shorter than 10 µm or with no width are dropped (`degenerate_wires_dropped` in the plan), so a net only they "routed" reads `no_routes`. `next_step` leads with the nets still open.
- **`rip_up_nets`:** new `verbosity`; `items` is a count unless `"full"`; `next_step` comes first.
- **Pass 27 review fixes:**
  - `check_routability.previous_state` now declares its fields and is accepted (before, schema validation refused anything but `{}`). It is optional: the pre-check reads the board's route log `<board>.konnect-route-log.json` (new sidecar file, written by `check_routability`, `rip_up_nets` and `apply_specctra_ses`).
  - `rip_up_state` gains `source` (`route_log`, `previous_state` or `none`), `proposed`, `rerouted` and `rerouted_before_this_round`. `ripped` now means nets actually ripped, not proposed. `stop_rip_up` needs an import since the last pre-check and an open set that is not a strict subset of the last one.
  - `rip_up_nets` and `apply_specctra_ses` gain `route_log_note` (set only when the log could not be written). `apply_specctra_ses` `next_step` moves right after `success`.
  - `plane_status`: new pad state `excepted_island` (excepted, with copper that reaches no fill or joined pad of its net), counted as open. `connect_excepted_pads` pads gain `state` and `isolated`.
  - `fanout_to_plane` `site_advice` (`rip_up_one_net`) gains `net_sites`, `parts`, `reroute_blocked`, and `cost` when ripping would leave the net blocked; such advice may become `move_part` with an `alternative`. The two-net text reads "either … or …".
  - `export_specctra_dsn`: new `nets_to_route`; with none, `next_step` leads with the actions. A kept plane net with a through-hole pad off its pour is no longer in `kept_nets_already_joined`.
  - `server_stats.per_tool` keys are sorted by tool name.
- **Pass 27 re-review fixes:**
  - The route log moves to `<board dir>/.konnect/route-log/<board stem>.json`, with `.konnect/route-log/.gitignore` (`*`). The old `<board>.konnect-route-log.json` is no longer read.
  - `check_routability` never changes the board; it writes only that log (description updated).
  - `rip_up_state` gains `scope`, `log`, `stale_note` (when `source` is the new `route_log_stale`) and `calls_since` (in the log's state). `round` goes up once per reroute. Group and whole-board pre-checks keep separate rounds. The `previous_state` schema accepts the new fields.
  - New `needs_action` entry `undo_last_round` (`open_nets_before`, `open_nets_now`, `newly_open`, `undo_entries`, `calls_since_last_check`, tool `restore_checkpoint`). It comes first when a reroute left more nets open; the recommendation then leads with "Undo the last round first".
  - Route-log events carry `board_sha256` after `rip_up_nets` and `apply_specctra_ses`, plus `undo_entries` and `undo_last_entry`. Other board-changing tool calls on a board with a log add `tool` events.
  - A KiCad airwire ending on an excepted island's copper is no longer also counted under `check_plane_connectivity`.
  - The `next_step` of `apply_specctra_ses` and `rip_up_nets`, and the pre-check's fallback sentence, no longer mention `previous_state`.

## Unreleased (fork): Tier 2 undo-path fixes (Pass 28)

- **Route log:**
  - Hashes are now taken over the board's canonical token form, so a log written before this pass reads as stale once.
  - New `rip_up_state.source` value `route_log_rewound`, with `rewind_note`, when the board is back in a logged state.
  - `rip_up_state` gains `tried` (nets ripped or rerouted from this board state; never proposed again while the board stays in it) and `ripped_since`, and loses `rerouted`.
  - `stop_rip_up` gains `tried_from_this_state`, and fires only after a rip-up round or at a tried state. A grouped pass that ripped nothing keeps the rip-up fallback, with a new `fallback_for` text.
  - `tool` events are written only when the board's hash changed, and carry `board_sha256` and `undo_entries`. Read-only tools are an explicit list.
- **`undo_last_round`:**
  - `tool` is `restore_checkpoint` with `checkpoint` when a checkpoint exists, else "the user (Ctrl-Z in KiCad)".
  - New fields: `user_alternative` (the exact Ctrl-Z count, or "at least") and `undo_entries_unknown_for`. `undo_entries` now counts `refill_zones`.
- **`restore_checkpoint`:** meant to work while KiCad holds the board. It writes the board file, has KiCad reload it (IPC `RevertDocument`) and verifies the result. New response fields `method` and `not_restored`. Checkpoints ignore themselves in git (`.konnect/checkpoints/.gitignore`). **Correction:** on a real KiCad, KiCad's editor lock refused that write, so the live restore always failed. See the Pass 28 review fixes below.
- **`rip_up_nets`** and **`apply_specctra_ses`:** new `checkpoint_before`. `apply_specctra_ses` also gains `summary.degenerate_wires_dropped` and `already_connected_without_routes`; such nets leave `nets`.
- **`fanout_to_plane`:**
  - `site_advice` never names a plane or supply net; they are listed in `protected_blockers`.
  - Closed excepted pads are no action.
- **`konnect-ipc`:** new `KiCadIpcClient::revert_document_in`.
- **Texts:** net lists in the recommendation and the export warnings are JSON arrays.

## Unreleased (fork): Pass 28 review fixes

- **`restore_checkpoint`:**
  - **Live restore past KiCad's own lock.** When the connected KiCad is proven over IPC to hold this very board, the board file is written past KiCad's editor lock `~<board>.kicad_pcb.lck`, right before the reload. The lock file is left as it is. In every other case a lock still refuses the write.
  - **Saved file kept.** New response field `saved_file_checkpoint` (`pre-restore-saved`) when the saved file held another state than KiCad's board. New field `editor_lock`.
  - **Failed reload.** If the reload fails (AS_BUSY, an error, or the board does not match), the previous board file is written back, and the call is an error. The error names what disk and editor hold and both checkpoints. Kinds: `handler_error` (put back), `ipc_outcome_unknown` (reload timed out; put back), `mutation_outcome_uncertain` (the put-back itself failed).
  - **No PCB editor.** With KiCad running but no PCB editor (AS_UNHANDLED), it restores from the file again, as before Pass 28.
  - **Hooks.** Board access is now `LivePreferredWithFallback`. `konnect install` moves it from the `pre-pcb-closed` hook to `pre-pcb-fallback`; re-run `konnect install` to update installed hooks.
- **`check_routability`:**
  - New `rip_up_state.tried_note`, also accepted in `previous_state`. It says when `tried` was kept across an edit that cannot change the tried round, or released by one that can (naming the change), or released by a new round.
  - `tried` now survives such edits, including a hand edit that makes the log stale.
  - `rewind_note` now counts only the calls the undo undid ("the N later call(s) that changed it (…) were undone").
  - A rip-up or import that reproduces an earlier logged state is read as that step (`source: route_log`), not as an undo.
  - The `previous_state` description names `.konnect/route-log/`.
- **Route log:** `precheck` events may carry `tried_basis` (internal).
- **`konnect-sexp`:** new `writer::replace_board_held_by_connected_kicad`, for `restore_checkpoint` only.

## Unreleased (fork): Pass 28 re-review fixes

- **`restore_checkpoint`:**
  - The board path is resolved once. A symlinked `board` now restores the real file and keeps the link; `files` names the resolved file.
  - Project files are taken beside the resolved board. Checkpoints are still looked up beside the path as given.
  - A `board` that cannot be resolved is `file_not_found`.
  - If writing the previous file back fails, the error reports what the file really holds (re-read, with its sha256) instead of assuming the checkpoint.
- **`konnect-sexp`:** `writer::replace_board_held_by_connected_kicad` is unchanged in signature. Its only allowed caller is konnect-core's `HeldBoard`; a test pins the call sites.

## Unreleased (fork): pin-assignment optimiser (Pass 29)

- **New tools** (toolset `placement`, now 8 tools):
  - `suggest_pin_swaps` (read-only): `board`, optional `schematic`, `groups`, `allow_rip_up` (default true), `max_verified` (1–12, default 6), `verbosity`. The response leads with `decision`, then `best` (`moves`, `metrics` as `[before, after, delta]` per metric plus `reopened_nets`, `frees`, `rips_up`, `firmware`, `apply_args`), `alternatives`, `baseline`, `plan_revision` (the board's hash), `groups`, `refused`, `tried_swaps` and `search`.
  - `apply_pin_swaps`: `board`, `assignments` (`[{pad, net | null, group}]`), optional `schematic`, `attached_copper` (`refuse` (default) | `rip_up`), `expected_plan_revision`, `dry_run` (default true), `verbosity`. The response carries `diff`, `schematic_edits`, `rips_up`, `predicted`, `firmware`, and, when applied, `method`, `verified`, `checkpoint_before`, `undo`, `swap_key` and a `check_routability` head. Board access: `LivePreferredWithFallback`.
- **`set_design_intent`:** new `swap_groups` (replaces the list): `{id, kind: gpio|connector|peripheral|esd_channels, part, pads?, signals?, instances?, pin_data?: {mcu, gpio?}, channels?, reversible?, source}`. The intent file gains `swap_groups`. An older Konnect refuses an intent that has it (`deny_unknown_fields`).
- **`check_routability`:**
  - `needs_action[stop_rip_up].pin_swap` was the string "not available yet (Tier 3)". It is now an object: `{available: true, tool: "apply_pin_swaps", decision, metrics, frees, rips_up, firmware, apply_args, tried_swaps}` (no `moves`: they are in `apply_args`; changed again by the Pass 29 review, below) or `{available: false, why}`. The same field is added to `route_by_hand` and `blocked_by_protected_or_recent_nets`.
  - When a swap is available, the recommendation ends with a sentence naming it.
  - `rip_up_state` may carry `tried_swaps`, which `previous_state` accepts too.
- **Route log:** new event kind `pin_swap`, with `before_sha256` and `swaps`. It counts as a board change (`calls_since`, undo counts), and a rewind lists the swaps it undid (`tried_swaps`, plus a sentence in `rewind_note`).
- **Checkpoints and `restore_checkpoint`:** a `before-pin-swap` checkpoint also stores the schematic beside the board (`<stem>.kicad_sch`). `restore_checkpoint` puts it back:
  - **file restore:** in the same journaled transaction;
  - **live restore:** with the ordinary writer, after KiCad reloads the board. KiCad's schematic lock refuses that write, and the file is then listed in `not_restored`.

  Older checkpoints are unaffected. A live restore lists the schematic it put back in `files`.
- **Internal:** `routability::net_mst_airwires`; `ViaItem.locked`; `pcb_sync::netlist_pad_nets`.

## Unreleased (fork): Pass 29 review fixes

- **Checkpoints and `restore_checkpoint`** (H1):
  - Every checkpoint now carries the schematic beside the board (`<stem>.kicad_sch`), whichever tool takes it, and a restore puts both back. A checkpoint written before this carries only the board. It stays restorable, and the response then has `warning`.
  - New input `only: "schematic"`: restores just the checkpoint's schematic and leaves the board untouched.
  - New response field `schematic_sync`: `{in_sync, mismatched_count, mismatched: [{pad, board, schematic}], note}`, from KiCad's netlist export compared with the board. When the two disagree it adds `fix`, `{tool, args, why, do_not}`, plus a loud `warning`.
- **`check_routability`** (H1):
  - Once the route log holds a `pin_swap`, the response has `schematic_sync`.
  - When the two disagree, a new first `needs_action` entry `resync_schematic` gives the mismatched pads, the restore step (`tool`, `args`) and why. The recommendation starts with "FIRST RESYNC THE SCHEMATIC", and no swap is named.
  - The `undo_last_round` Ctrl-Z text warns that Ctrl-Z undoes "Swap pins" on the board only.
- **`pin_swap` in `check_routability`** (M3, Low 8):
  - It is named only when `recommended`.
  - New fields: `recommended`, and `deltas` (`blocked_everywhere`, `crossings`, `vias_estimate`, `airwire_length_mm`, `reopened_nets`).
  - The `[before, after, delta]` `metrics` are gone, so the response carries one vias estimate.
  - `decision` is new text. When nothing is recommended, `why` carries no numbers.
- **`suggest_pin_swaps`:**
  - `best` and `alternatives` hold only recommended candidates (M3).
  - New `marginal`: better on the metrics, but not recommended (`not_recommended` says why, and there are no `apply_args`).
  - Every candidate has `recommended`.
  - `rips_up` may carry `also_disconnects` and `note` (the D2 caveat).
  - Each `groups[]` entry has `limits` (`io_structure`, `pin_speed`, and for ESD groups `pairs`): what was checked, or "NOT checked".
  - `search` gains `dropped_as_repeats_of_tried` and `tried_rule` (M2).
  - It refuses unknown `groups` ids (Low 4).
  - While the schematic and the board disagree it answers "Resync first", with `schematic_sync`.
- **`apply_pin_swaps`:**
  - It refuses when the schematic disagrees with the board (`schematic_sync`, with `fix`), when the checkpoint cannot be written, and when `kicad-cli` exists but fails.
  - `verified.schematic` now covers every pin of KiCad's netlist (M1). It reads "NOT CHECKED BY KICAD …" only when `kicad-cli` is missing.
  - A refused apply leaves no checkpoint.
  - In its `check_routability` head, `needs_action[].pin_swap` is shortened to `{available, recommended, decision}`.
- **`swap_groups`** (M4, D3, Lows):
  - `peripheral` groups require `pads`.
  - New fields: `signal_level_v`, `device` (`nRF52840`), `slow_nets`, `allow_pads: [{pad, source}]`, and `pin_data.datasheet`.
  - `set_design_intent` resolves every group on the saved board and refuses those that do not resolve.
  - Several groups are now refused, or lose pads or configurations, where they were accepted before:
    - a peripheral net whose current pin lacks its declared signal;
    - a pad with no number or no schematic pin;
    - an ESD configuration that flips or moves half a differential pair;
    - a move from a 5 V-tolerant to a non-tolerant pin without `signal_level_v` ≤ 3.6;
    - a non-slow net onto an nRF52840 low-frequency pin.
  - `/NRF_RST`-style nets (`RST` token) are now protected.
  - ST pin protection is by role in every family: SWD, oscillator and USB data pins. JTAG-only and trace pins (PA15, PB3, PB4, PE2–6 on the H5) are no longer protected.
- **Route log:** the rewind note adds "nor any swap that repeats half or more of their moves".

## Unreleased (fork): Pass 29 re-review fixes

- **Schematic and board mismatch** (R-H1, user decision): there is no `schematic_sync.fix` any more. A mismatch now gives `actions` in `schematic_sync` (restore, suggest, apply) and `needs_action` entries in `check_routability`:
  - `resync_schematic`, only for the pads that a pin swap undone from this board state explains. Fields: `count`, `pads [{pad, schematic, board}]`, `tool: "restore_checkpoint"`, and `args: {board, checkpoint, only: "schematic", pads}`. The checkpoint is the one taken before that swap.
  - `ask_user_schematic_or_board`, for every other pad. Fields: `count`, `pads` with both nets, and `tool: null`. The AI asks the user which side is right; nothing is restored.
  - Recommendation heads: "FIRST RESYNC THE SCHEMATIC …" and "THE SCHEMATIC AND THE BOARD DISAGREE … ask the user".
- **`check_routability`:** `schematic_sync` is on every call whenever a schematic sits beside the board, for information. When `kicad-cli` is missing it says the check was skipped (`in_sync: null`). It never blocks the analysis.
- **`restore_checkpoint`:**
  - New input `pads` (`REF.PAD` list, only with `only: "schematic"`): puts back just those pads' labels, as the checkpoint's schematic has them. KiCad's netlist of the result must change exactly those pins.
  - A schematic-only restore first writes a `pre-restore-schematic` checkpoint holding the current schematic, and names it in `previous_state_checkpoint`.
  - Under the schematic editor's lock, the message asks the user to save and close Eeschema.
- **`suggest_pin_swaps`:**
  - The out-of-sync decision now names the split ("No swap while the schematic and the board disagree …").
  - New field `swap_group_warnings`.
  - `search.tried_rule` changed: a candidate is dropped when it carries half or more of the moves of a swap undone from this state.
- **`check_routability` `pin_swap`:** carries `swap_group_warnings`.
- **`set_design_intent` and loading the intent** (R-M1):
  - Swap groups no longer make the intent fail to load.
  - An invalid or stale group (an older `peripheral` group without `pads`, a group a swap made stale, a repeated id) is disabled, ignored by the swap tools, and named in `swap_group_warnings`.
  - Only groups that the call adds or changes are refused.
  - A rewrite, including `swap_groups: []`, always works.
  - The response gains `swap_group_warnings`.
- **Protection** (R-M2): nets named `JTDI`, `JTDO`, `JTMS`, `JTCK`, `NJTRST`, `JTRST` or `TRACE*` are protected. So is a net whose name echoes the ST debug function of the pin it sits on.
- **`limits`:** gains `boot_strap` ("NOT checked" on MCU groups).
- **ESD channels:** on parts with 4 or more channels, a pair also stays on adjacent channels.
- **5 V tolerance:** a current pin with no parsed I/O structure counts as 5 V tolerant.

## Unreleased (fork): sync fixes (Pass 30)

**`update_pcb_from_schematic`, behaviour:**
- **Pad-net changes with zones present:** they are now planned. Zones no longer count as routed copper; tracks, arcs and vias still refuse (`routed_pad_net_change`).
- **New refusals**, only when the plan changes pad nets:
  - `zone_net_unverified`: KiCad's zone list and its serialised board text disagree on a copper zone;
  - `zone_net_ambiguous`: a pour's pads move to several nets;
  - `zone_net_removed`: the plan leaves a pour with no pad on its net and no successor.
- **Zone re-netting:** a pour whose net dies follows the single net its pads moved to, in the same commit.
- **Embedded zones:** added footprints now carry their library zones and keep-outs. A matched footprint with no zone gets its library's zones back. A library zone that cannot be placed exactly makes the addition `unsupported_library_footprint`.
- **Fields:** symbol fields are copied (Datasheet and Description into their own fields; others as hidden Fab user fields). A footprint whose fields differ is now an update, so the first sync on an existing board updates most footprints.

**Request:** new optional `verbosity` (`"summary"` default, `"full"`).

**Response:**
- New leading keys `needs_action` (array of `{action, tool, args?, count?, why}`) and `diff`:
  - `{basis, verified, footprints, pad_nets_changed, zones, embedded_zones, fields_copied, refused, mismatches}`;
  - `verified` is `null` for a plan and a boolean after an apply.
- **`changes[]` in summary mode:** rows are compact.
  - Add: `{kind, reference, footprint_id, pads_with_nets, position, fields}`.
  - Update: `{kind, reference, kiid, pads_changed, fields_changed, restore_zones}`.
  - The full `PlannedChange` (now with `fields`, `fields_changed`, `restore_zones`) needs `verbosity: "full"`.
  - **Callers that read `changes[].pad_nets` must pass `verbosity: "full"`.** A truthiness test on `changes` works unchanged.
- **`undo`:** now set only after an apply. Its condition is unchanged.
- **Read-back mismatches** (pad nets, fields, zone counts, zone nets) are added to `diagnostics` as `board_readback_differs`, as before for pads, drawings and models.

**Internal:**
- `konnect_ipc::wire` (`carry_unknown_fields`, `merge_patch`, `fields`);
- `library_footprint::{zones, LibraryZone, FootprintPose}`;
- `pcb_routing::{zone_records, ZoneRecord}` are `pub(crate)`.
- **`apply_pin_swaps`:** keeps pad and footprint fields that the vendored proto lacks.

## Unreleased (fork): Pass 30 review fixes

**`update_pcb_from_schematic`, request:**
- New optional `restore_footprint_zones`: `"all"`, or an array of references.

**Behaviour:**
- **Existing footprints:** a matched footprint lacking its library zones is reported and left unchanged. This replaces the automatic restore of the first Pass 30 build, and the plan can now be `noop` while zones are missing. Pass `restore_footprint_zones` to put them back.
- **Unplaceable library zones:** a library zone that cannot be placed no longer refuses the addition (no more `unsupported_library_footprint` for a zone); the footprint is added without it.
- **Arcs:** arc outlines are sent as arcs.
- **Layers:** inner copper layers the board lacks are left out of a placed zone.

**Response:**
- **`diff.embedded_zones`:** new `not_added` (`[{reference, footprint_id, reason}]`), `missing_count` and `missing` (`[{reference, footprint_id, zones, restorable, reason}]`).
- **Other new `diff` keys:** `removed_nets` (array), and `would_change` (`{footprints_added, footprints_updated, pad_nets, fields, zones_renetted}`), present only on a conflict.
- **New `needs_action` entries:**
  - `restore_footprint_zones`, with `footprints` and dry-run `args`;
  - `add_missing_keepouts`, with `zones`;
  - `update_design_intent`, with `nets`.
- **`apply` args:** carry `restore_footprint_zones` when it was given.
- **After an apply:**
  - every `diff` list is what the read-back confirms;
  - `diff.mismatches` also names a sent footprint that is missing or duplicated, zones whose kind, layers or rules differ, and planned pad nets, fields and zone nets the board does not hold.
- **`stale_fills[].net`:** now the net after the plan, which differs for a re-netted pour.

**`delete_zones`:** description text only.

## Unreleased (fork): board-run fixes (Pass 31)

**`route_specctra_dsn`:**
- **Job settings now reach Freerouting:** they are sent under Freerouting's Gson names (`max_passes`, `job_timeout`, `optimizer.*`). Before this, `max_passes` and `job_timeout_seconds` were ignored and every run used Freerouting's own 9999 passes and 12 h. **Runs that relied on the old, effectively unlimited passes now stop at the `max_passes` given.**
- **Neck-downs off:** every job sends `automatic_neckdown: false` and `fanout.enabled: false`.
- **New request fields:**
  - `freerouting_fanout` (boolean, default `false`): turns Freerouting's SMD fanout pre-pass back on; its neck-downs come with it.
  - `optimizer_improvement_threshold` (0–0.1, default `0.001`; Freerouting's own default is 0.01). It is harmless but measured to have no effect on the module and eth jobs (Pass 31 review M3).
  - `optimizer_max_passes` (1–1000).
- **New response keys:**
  - `necked_wires`: an array of `{net, layer, width_mm, class_width_mm, at}`, or `{unchecked}`;
  - `router_settings_applied`: the echoed value of each key that was sent.
- `warning` now also names settings Freerouting did not echo back, and necked wires.

**`route_path`:**
- **New request fields:** `dry_run` (default `false`) and `board_source`.
- **Board access:** `LivePreferredWithFallback` (was `LiveOnly`). With KiCad closed, the call works on the saved file: a dry run always, a write only when KiCad's lock is absent.
- **Refusals** are decided before any commit:
  - the error body now carries `violations[]` (`{rule, severity, description, at, layer, items[{description, at, uuid, new, kind, pad, net, layers}]}`), `new_unconnected`, `drc_trial`, `basis` and `undo`;
  - a refusal leaves no undo entry (was 2).
- **Success:** adds `basis` (`live` or `saved_file`) and `drc_trial`. A saved-file write adds `written` and `checkpoint_before`, and its `undo` names that checkpoint.
- **Internal:** `gated_commit` was replaced by `gated_commit_with_baseline(…, baseline: Option<DrcReport>)`.

**`export_specctra_dsn`:**
- **With KiCad closed:** KiCad's exporter runs on the saved file. The response gains `basis: "saved_file"` and `basis_note`. `exporter: "strict"` is refused in that case.
- **Own job:** an existing DSN and manifest pair is replaced when the manifest names this board and records the DSN's current sha256 (`replaced_previous_job: true`). Anything else is still refused.
- **Manifest:** new optional keys `dsn_sha256` and `source_basis`. Older manifests still parse.

**`apply_specctra_ses`:**
- **Saved-file jobs:** a job exported from the saved file (`source_basis: "saved_file"`) passes the revision check when the board file still has the exported hash and KiCad holds the same board. "The same" means equal as a tree, with a footprint's own version/generator ignored and angles taken modulo 360°.
- **Response:** new `routing_quality` (whole-board counts, plus the imported nets that have defects).

**`apply_fab_rules`:**
- **Rule changes:**
  - new rules `fab: jlcpcb via hole to via hole` (0.2 mm) and `fab: jlcpcb via hole to track` (0.2 mm);
  - `track to PTH hole` and the two `hole to hole` rules now match pads only.
- **New request fields:** `custom_rules` (`[{name, rule, source}]`) and `replace_custom` (default `false`). Custom rules are written as `custom: <name>` and kept last, also by `apply_design_intent`.
- **No longer refused while KiCad holds the project.** The tool writes only the `.kicad_dru`.
- **Refusal:** a resulting file that KiCad would drop (a sentinel rule does not fire) is refused with an `invalid_argument` on `custom_rules`.
- **New response keys:** `custom_rules`, `custom_rules_removed`, `kicad_accepts_rules` (`true`, `false` or `null`), `kicad_open`; `warning` when the check could not run.

**`set_design_rules`:** the refusal while KiCad holds the board now carries `why_not_live`, `needs_action[apply_fab_rules]` (ready-made `custom_rules` args) and `not_offered`.

**`restore_checkpoint`:**
- **Live restore:** the read-back is compared as a tree, with angles taken modulo 360° and a footprint's own version/generator ignored.
- **Mismatch message:** now names the first difference.

**`check_routability`:** new top-level `tiebreak` (`{nets, export_args, route_args, import_args, note}`, or `null`), placed after `recommendation`.

**`rip_up_nets`:** a `region` alone is accepted.

**`check_design_intent`:**
- **Pair impedance:** `measured` gains `escape_mm`, `escape_z_ohm` and `escape_basis` when a pair has copper within one pin pitch of its pads. That copper is no longer counted in `in_tolerance_mm`/`out_of_tolerance_mm`, so **a pair that failed only on its pin escape now passes.**
- **New `routing_quality`:** `{segments, short_jogs, acute_joints, back_tracks, nets_flagged, nets[], definitions, needs_action[tidy_routes]}`. It is advisory: pass/fail is unchanged.

**New tool `tidy_routes`** (toolset `integration`): `{board, nets?, dry_run = true}`.

## Unreleased (fork): Pass 31 review fixes

- **`apply_fab_rules`:**
  - **New request field `board_minimums`** (`[{name, rule, source}]`): written as `board-min: <name>` directly after `(version)`, so every fab, intent and custom rule overrides them.
  - **New response keys:** `board_minimums` (names) and `broad_custom_rules` (`[{rule, overrides, why}]`); `warning` when that list is non-empty.
  - **Rule values:** `track to PTH hole` is now 0.28 mm (was 0.33), and both pad `hole to hole` rules are 0.45 mm (were 0.5 and 0.254).
- **`set_design_rules`:** the live alternative's args use `board_minimums` (were `custom_rules`).
- **`apply_specctra_ses`:** a saved-file job is now matched to KiCad's board with the items compared as a set keyed by KIID (it was in order). The offline hand-off works.
- **`route_path`:**
  - writing the saved file with `drc_gate: false` is refused (`invalid_argument`, field `drc_gate`);
  - a write refused because KiCad holds the board, or its lock is present, is a `conflict` naming the live path.
- **`tidy_routes`:**
  - **New request field `propose_locked`** (dry run only): adds `locked_proposals[{…, path, replaces_kiids}]` to the response.
  - **New response key `needs_action[reroute_with_neighbour]`:** `{nets, at, why, on_failure, steps}`.
  - **Rollback:** a live commit that fails the post-commit gate is rolled back through its checkpoint, and the result is an error with `rolled_back: true`.
  - **Connectivity:** an edit that changes connectivity in any way is rejected.
- **`route_quality` / `routing_quality`:** `short_jogs` counts only zig-zags (turns of opposite hand). A chamfered corner is no longer counted.
- **`route_specctra_dsn`:**
  - **New request field `pull_tight_accuracy`.**
  - **`job_timeout_seconds` now has a default:** `overall_timeout_seconds` less a tenth, at least 60 s.
- **`export_specctra_dsn`:**
  - an earlier own job is put back when the re-export fails;
  - a failed saved-file export no longer carries `basis`/`basis_note`.
- **`check_design_intent`:** the pair escape is now at most 1.0 mm, and applies only to parts with 3 or more pads that are not connectors (references J, P, CN).

## Unreleased (fork): board-run fixes (Pass 32)

**`fanout_to_plane`:**
- **New fields:** `fanouts[].elbow` and `all_pads[].elbow` (`[x, y]`) on a dog-leg stub. The stub then runs pad centre → elbow → via, as two tracks (two IPC items, two DRC-gate units). Callers that draw the stub from `pad_x/pad_y` to `via_x/via_y` must use the elbow when it is present.
- **`verbosity: "full"`:** `pads` now lists every pad, the pads that need action first. Each row has `needs_action` (true/false); rows that need no action carry their decision, via, elbow and self-check status. `all_pads` is unchanged.
- **`site_advice`:**
  - New kind `move_part_to`: `{reference, x, y, side, rotation, from, frees_site, elbow, pads_after, tie, verified, text, instead_of}`.
  - `no_single_change` and `move_part` advice may carry `move_search` (`{movers, positions_tried, site_searches, refused, text}`) when no move works.
- **Joint repair:** a pad reported `no_site` by the greedy pass may now come back as `via`. Its reason then ends "jointly assigned with …", and its neighbours' vias may move.

**`plan_tie_placement`:**
- **New arguments:** `via_room` (bool, default `true`), `via_size`, `via_drill` (mm; default each net's class).
- **New fields:**
  - `detail[].via_room`: `{ok, checked, note}`, and `starves` when not ok;
  - top-level `via_room`: `{checked, ok, starving}`.
- **Behaviour:**
  - With `via_room` (the default), a tie's place may differ from Pass 31: the best place that keeps every nearby plane pad a via site is taken.
  - Later ties see earlier picks' pads.
  - Pass `via_room: false` for the old choice of place.

**`check_routability`:**
- **New `needs_action` entries:**
  - `route_with_neighbours`: `{net, airwire, parts, rip_up_nets, then_route_group, why}`;
  - `lane_fenced_by_plane_vias`: `{net, pad, vias: [{at, net, uuid, serves, locked}], then, why}`.

  Both appear only after a logged reroute that left the net open.
- **`recommendation`:** with those entries it begins "<nets> stayed open after the last reroute …".
- **Unchanged pre-checks:** a pre-check with nothing logged since the last one of its scope (same board) now reports the state that pre-check saw. `rip_up_state.source` can then be `route_log_rewound` twice in a row, where the second used to be `route_log`.
- **`needs_action[].pin_swap.stage`:** new, as in `suggest_pin_swaps` below.

**`suggest_pin_swaps`:**
- **New `stage`:** `{stage: pre_fanout | pre_autoroute | partly_routed | routed, provisional, valid_for, note}`.
- **Recommended swaps:** fewer than before. A swap that frees no blocked airwire must cut crossings by at least max(2, ⌈10 %⌉) without adding vias, or vias by at least 2 without adding crossings. A swap that puts a net back on a pad an applied swap moved it off is `marginal`, with a "Tabu …" `not_recommended` reason, until an import after that swap left the net open.

**Route log:**
- **`pin_swap` events:** new `left` (`{net: [REF.PAD]}`).
- **Retention:** events that fall out of the 50-event window are kept as `pin_swap_history` (no board hashes), at most 100.

**Plane judge (`check_design_intent` `plane_connection`, and every tool that uses it):**
- **Overlapping vias:** same-net vias whose copper overlaps are one way down. The second pad on them now shares, which the sharing rules may fail.
- **New `measured.via_merged`:** names the merged vias.

### Pass 32 review fixes

- **`fanout_to_plane` `site_advice` `move_part_to`:**
  - new `rip_up` (`[{kind: track|via, net, from/to or at, uuid, layer}]`);
  - new `rip_up_args` (`{tool: "rip_up_nets", args: {footprints, include_locked: true, dry_run: true}, then: {tool: "delete_vias", args: {at, dry_run}}}`, or null);
  - `text` begins with the rip-up when there is attached copper.
- **`fanout_to_plane` joint repair:** may place pads that Pass 32 left `no_site` (module C5.1 at 0.6 mm).
- **`check_routability`:**
  - `needs_action` may hold `route_by_hand` (`{tool: "route_path", airwires, why}`) for pair, USB and locked nets the last import left open;
  - the lone-net actions apply only to nets the last import had in its job;
  - with verdict `fine`, the recommendation no longer ends with "autoroute".
- **`suggest_pin_swaps` / `check_routability` `stage`:** `partly_routed` also after an import whose copper `lock_routing` locked.
- **Plane judge:** `measured.warnings` gains "a drill on a drill" for overlapping vias.
- **`suggest_pin_swaps` (user decision D4):**
  - a reversal of an applied swap that frees a blocked airwire is recommended at once;
  - the crossings margin is max(2, min(⌈10 %⌉, 5)).
- **`plan_tie_placement` (user decision D3):**
  - new `detail[].stretched` (`{distance_mm, max_mm, by_mm, why}`) when the via room won over the tie (`meets: false`, `via_room.ok: true`);
  - new `via_room.ties_stretched` in the summary.
- **`fanout_to_plane` `move_part_to` (user decision D5):**
  - never proposes a side with no parts;
  - when that is the only working move, `move_search.only_working_move_adds_a_side` holds it and `text` says so.
- **Route log `import` events:** `open_nets` now holds every job net (from the DSN manifest) that is still unconnected after the import, including rejected nets and nets with no route. Before, it held only imported nets that were still incomplete.

## Unreleased (fork): restore, routing, the route-quality metric and tidy (Pass 33)

**`restore_checkpoint`:**
- **Verification:** KiCad's reload is compared with the checkpoint by KIID (item order ignored; angles modulo 360°). Restores that used to fail with "does not match the checkpoint (first difference … `segment > start` …)" now succeed.
- **After a reload that really differs:** the error message now says "KiCad's board and the board file both hold KiCad's board from before the restore (checkpoint '<pre-restore>')". Before, the file was put back and KiCad kept the reload ("do not save it unchecked"). **The board file can change in this case:** it then holds KiCad's pre-restore board; its previous bytes are checkpoint `pre-restore-saved` (named in the message when they differed).
- **Read-back failure after a reload:** the file keeps the checkpoint KiCad loaded (was: put back).

**Route log:**
- **Board hash:** the hash of a board state no longer depends on item order or on how an angle is written (`-90` = `270`). **Logs written before Pass 33** hold hashes in the old form: the first pre-check on such a board finds no logged state and starts fresh (the existing stale path), once.
- **`import` events:** new `before_sha256` (the board's hash before the import).

**`suggest_pin_swaps` / `check_routability` `stage`:** a board restored to a state logged before the last import is `pre_autoroute` (was `partly_routed`).

**`tidy_routes`:**
- **What it edits:** whole chains (a run between pads, vias and junctions), not windows. An edit's `segments_removed` can include segments wholly inside a pad (an end moved onto the pad centre). New candidates: the direct pad-to-pad segment at any angle (whole chains between two pads or vias only), then octilinear runs.
- **Edit rows:** new `defect_score_before`, `defect_score_after`; new `kind` values `stair_steps`, `tiny_steps`, `off_centre_via`.
- **`rolled_back`:** false when the recovery restore failed; the message then begins "tidy_routes NOT rolled back" and `needs_action` holds `{action: "restore_checkpoint", args: {checkpoint}}`.
- **`skipped`:** new rows with `kind: "layer_hop"` or `"via_overshoot"` ("reported only").
- **`rejected`:** new reason "the net's whole-board defect score would not fall".
- **`quality_before` / `quality_after`:** new keys below.

**Route-quality report** (`tidy_routes`, `apply_specctra_ses` `routing_quality`, `check_design_intent` `routing_quality`):
- **New totals and per-net counts:** `stair_steps`, `tiny_steps`, `off_centre_vias`, `via_overshoots`, `layer_hops`, `via_returns_at_nearest_site` (information only), `defect_score`.
- **New per-net locations** under `at`: `stair_steps` `[x, y]`, `tiny_steps` `{x, y, length_mm}`, `off_centre_vias` `{x, y, offset_mm, kind: kink_into_via | via_stub_off_pad_centre}`, `via_overshoots` and `via_returns_at_nearest_site` `{x, y, beyond_nearest_site_mm}`, `layer_hops` `[x, y]`.
- **Changed counts:** `acute_joints` drops joints within max(1°, rounding) of 90° and joints inside a pad of their net; `back_tracks` drops reversals inside a pad; `short_jogs` no longer counts segments under 0.1 mm (now `tiny_steps`) but counts a first segment that leaves an elongated SMD pad sideways. `nets` rows sort by `defect_score`.

**`route_path`:**
- **New request field** `independent` (boolean, default `false`). With it and several `routes`: one DRC trial; refused routes are left out and listed in `refused_routes` (`[{net, why, violations, new_unconnected}]`), with `partial` (text); the rest are committed together. When every route is refused: an error with `refused_routes`, nothing committed.
- **Saved-file refusal** (`board_source: "saved"` while KiCad holds the board): the message now says "KiCad holds this board (it answered over IPC) … call route_path again without board_source 'saved'". Other IPC outcomes return their own refusal. The same applies to `tidy_routes`.
- **Speed:** DRC reports are cached in-process (16, keyed by the exact inputs), so a call's baseline DRC is often not re-run.

**`route_specctra_dsn`:** the default `job_timeout_seconds` is never under half of `overall_timeout_seconds` (60 → 30 s; 900 → 810 s unchanged).

**`export_specctra_dsn`:** the DSN's placement, library, network and wiring sections are listed in a canonical order (layers unchanged). The text differs from KiCad's own export; the manifest's `dsn_sha256` is that of the canonical text. A DSN and manifest written by an earlier version are not recognised as "own job" for replacement (their recorded hash used the old hash form): remove them or choose a new output path.

**Internal:** `board_history::restore_for_recovery` returns `Recovery {restored, summary}`; `pcb_routing::saved_file_held_refusal` takes a `SavedFileHold`; `RouteTrial` is `Clone`; `route_quality::chain_defects`, `optimise_chain`, `net_scores`, `board_defects` are new.

### Pass 33 review fixes

- **`tidy_routes`:**
  - new request field `any_angle` (boolean, default `true`);
  - edit rows gain `shape` (`{form, segments, length_mm, angle_deg, max_off_octilinear_deg}`);
  - on a score tie the plan now takes the clean octilinear run, not the direct segment (fewer any-angle edits);
  - nets the previous call on the same board state could not improve are skipped (a `skipped` row says "refused by the last tidy_routes call on this same board"); a second call on an unchanged board plans nothing it already failed on;
  - nets with a re-layable defect but no edit get a `skipped` row;
  - new response key `retrial_after_net_check`; `rejected` can hold edits dropped by the per-net check before the DRC trial.
- **`check_design_intent` `routing_quality`:** `needs_action` is built from every flagged net and lists only re-layable, unlocked, non-pair nets not refused on this board; when nothing is advised but defects remain, `note` says they are reported only. `nets` (ten rows) lists unlocked nets first; each row gains `defect_score`.
- **Route-quality metric:** fewer `layer_hops` (only with a clear link or the T-stub shape; never a pad's own via) and fewer `off_centre_vias` (no via inside the pad, offsets of 0.3 mm or more are not counted).
- **`route_path` `independent`:** refusals now follow DRC errors and per-net unconnected counts; a refused route's pair partner and its net's other routes are refused with it, listed as `"<net> (with its pair or net, refused together)"`.
- **`restore_checkpoint`:** a reload that differs returns an error body with `difference`, `board_state {now, verified, kicad_board_before_restore_checkpoint, board_file_before_restore_checkpoint}`, `retry: false` and `needs_action [{action: "restore_with_kicad_closed"}]`; an item without a KIID in the checkpoint no longer counts as a difference.
- **New local state:** `.konnect/route-log/<stem>.tidy.json` (ignored by the directory's own `.gitignore`).

### Pass 33 final-check fixes

- **`tidy_routes`:** a refusal is remembered per edit. The `skipped` row for an edit refused on the same board state now reads "this edit was refused by a tidy_routes call on this same board"; the other edits of that net are planned (before, the whole net was skipped). `.konnect/route-log/<stem>.tidy.json` states hold `settled` and `refused_edits` (the old `refused` key is no longer read).
- **`tidy_routes` `any_angle: false`:** no edit adds an off-octilinear segment; some chains that used to get a skewed end segment are planned with their ends where they are, or not at all.
- **Saved-file writes (`route_path`, `tidy_routes`, `restore_checkpoint` with KiCad closed, the pin-swap file path, placement and the other file writers, the offline Specctra export):**
  - `editor_not_ready` refusals from the startup-race guard carry `retry_after_s` of at most 15 and never beyond the end of a 60 s start-up window; `original_kind` is `kicad_starting`, `no_open_documents` or `rejected`.
  - New final refusal (no `retry_after_s`): kind `unsafe_file_fallback` with reason `kicad_lists_no_document` (KiCad has listed no board for over 60 s) or `kicad_refused` (KiCad refuses requests for over 60 s); the body has `retry: false` and `needs_action [{action: "ask_user", options: […]}]`.
  - A KiCad project manager open without the PCB editor (it answers `AS_UNHANDLED` for itself) no longer blocks writes; a `pcbnew`/`kicad` process naming the board blocks them only during its first 60 s.
  - When KiCad lists another board, writes go to the file whatever a command line names, unless the IPC endpoint is known to be another process.
- **`route_path`:** a write can also be refused by the saved-file hold right before the write (after the DRC trial).
- **`route_path` `independent`:** a batch that fails with nobody blamed (e.g. a route cuts another net's pour) now names the culprit in `refused_routes` and commits the rest, instead of refusing every route as `"A + B"`.
- **`apply_pin_swaps`:** a refused board write returns the gate's own error kind (e.g. `editor_not_ready` with `retry_after_s`), its message extended by "schematic restored: …", instead of a plain `handler_error`.
- **`restore_checkpoint`:** the mismatch's `needs_action[restore_with_kicad_closed].when` is now "after the user has quit KiCad (PCB editor and project manager)".
- **Per-net connectivity gates:** `route_path` (single route, its live commit), the fan-out and `tidy_routes` (live) now refuse a change that leaves any net with more unconnected items, even when the total is level (one net completed, another cut). `route_path`'s `drc_trial` and `tidy_routes`' `drc_gate` gain `nets_with_more_unconnected`; the refusal message names the nets.

## Unreleased (fork): placement, fan-out and pre-check advice (Pass 34)

**All advice tools** (`fanout_to_plane`, `plan_tie_placement`, `check_routability`, `suggest_pin_swaps`, and the pre-check that `apply_pin_swaps` returns):
- **Order:** the board is read in a canonical order: geometry and names, not KiCad's item order or KIIDs.
- **Results:** they can differ from Pass 32's where two choices were equal, and are now the same on every rebuild of one design.
- **Airwire lists:** `check_routability`'s airwire lists (examples, `needs_action[].airwires`) are sorted by net and ends.

**`fanout_to_plane`:**
- **New `settings.pad_hole_to_hole_mm`:** `{min_mm, from}` or null.
- **Hole gap:** vias keep that hole-to-hole gap from every drilled pad, plated or NPTH. A site Pass 32 took near a connector peg may move.
- **`site_advice` `move_part_to.rip_up_args`:**
  - `args.board` is set;
  - `then` (`delete_vias`) is null when `rip_up_nets`' footprint walk takes the vias, and `then_note` says so;
  - otherwise `then.args` has `board` and only the vias the walk leaves.

**`apply_fab_rules` (JLCPCB):**
- **Renamed rules:** `fab: jlcpcb hole to hole, different nets` and `fab: jlcpcb hole to hole, same net` are replaced by `fab: jlcpcb pad hole to pad hole` (0.45 mm) and `fab: jlcpcb via hole to pad hole` (0.45 mm). Re-running `apply_fab_rules` removes the old names.
- **Scripts:** scripts that look for the old rule names must use the new ones.

**`plan_tie_placement`:**
- **New argument `reserved_routes`:** route_path's `routes` shape. A malformed entry or an unknown pad is refused (`invalid_argument`).
- **New top-level `reserved`:** `{segments, skipped: [{net, route, path, layer, why}], existing_copper}`.
- **Existing copper:** tracks and vias already on the board are now kept clear of planned pads of other nets. A place on other copper is no longer proposed.
- **`via_room`:**
  - `checked: true` also before the pours (from the intent's role `plane` nets), with the new `planes`;
  - the new `ties_not_met`;
  - when `checked: false`, `why` now names the missing intent role.
- **`detail[]`:**
  - new `not_met` (`{distance_mm, max_mm, by_mm, crowded_by, why}`) when no place meets the tie;
  - `stretched` only when tie-meeting places were refused for room;
  - `via_room.meeting_places_refused`, and the D3 note counts the places;
  - `meets` uses a 1e-9 mm tolerance.
- **`notes`:** may hold `places_refused_for_copper` (`{tie, count, reason}`).

**`check_routability`:**
- **`tiebreak`:**
  - now has `kind` (`plain` | `neighbours`);
  - a `neighbours` tiebreak has `rip_up` (`{tool: rip_up_nets, args: {nets, include_locked, dry_run}}`) and `steps`: rip first;
  - null on `fine`, and null once every group was tried.
- **New `tiebreak_exhausted`:** `{nets, tried, why, next}` or null.
- **`rip_up_state`:** new `groups_offered` and `groups_tried`. Both are also accepted in `previous_state`.
- **`needs_action`:**
  - new `route_power_by_hand`: `{tool: route_path, airwires: [{…, width_mm, neck_down?}], why}`;
  - `route_by_hand` rows carry `why` (`pair`, `hand_route_locked`, `neighbours_tried`, `no_neighbour_no_fence`, `tiebreak_exhausted`), and the action has `reasons`;
  - `route_with_neighbours` gains `rip_up_args` (`{nets, include_locked, dry_run}`).
- **Supply nets:** a supply net left open is no longer silent (`fine` with no action) and no longer called "pair, USB or locked".
- **Locked autorouted copper:** a net whose locked copper came from `lock_routing` is ripped with its neighbours.
- **`recommendation`:** the lone-net sentence now reads "…; each has its own action in needs_action: …".

**Route log, `precheck` events:** new `groups_offered` and `groups_tried`.

### Pass 34 review fixes

**`check_routability`:**
- **`rip_up_state.ladder`:** `{tried: [{kind, nets, rip}], offered_not_run: [{kind, nets, rip, in_progress}], released: [why]}`. It replaces `groups_offered` and `groups_tried`.
- **`tiebreak`:** gains `in_progress`. A `neighbours` tiebreak also gains `steps_remaining`. It can now be a neighbours rung offered earlier and not yet run.
- **`tiebreak_exhausted.tried`:** now lists the rungs (`{kind, nets, rip}`), not `plain:<net>` keys.
- **`lone_not_shown`:** new, the open nets past the lone advice's cap.
- **`route_with_neighbours`:**
  - one row per group;
  - new `nets` (the open nets the row covers);
  - `rip_up_args.include_locked` comes from every rip net.

  A net whose locked copper cannot be shown to be import-created is now `route_by_hand` (`hand_route_locked`), not ripped.
- **`route_power_by_hand` rows:** `neck_down` gains `possible` and `governing_min` (`{min_mm, from}`), and `remedies` when `possible` is false.
- **`previous_state`:** accepts `ladder`.

**Route log:** `precheck` events carry `rungs_offered` (`[{kind, nets, rip, basis, rip_needed}]`) and `rung_bases`. `groups_offered` and `groups_tried` are gone.

**`plan_tie_placement`:**
- **`reserved_routes`:** also takes `{width, routes}`. Widths resolve as in route_path.
- **`reserved.skipped`:** now lists legs (`leg: [from, to]`), not whole paths.
- **New `reserved.clearance` and `reserved.check`.**
- **`notes[].blocking`:** counts per `"<net> (<kind>)"` for `places_refused_for_copper`.
- **`via_room.planes`:** may name a partial pour plus virtual planes.
- **`via_room.why`:** when `checked` is false, it gives the actual reason.

**`fanout_to_plane`:**
- **`settings.pad_hole_to_hole_mm.from`:** names the rule KiCad applies (the last matching one).
- **Gap value:** it can be lower than the Board Setup `min_hole_to_hole` when a rule says so.

**`apply_fab_rules`:** new `board_setup_minimums` (`[{setting, board_setup_mm, by_pair: [{pair, governed_by, min_mm, note}]}]`).

### Pass 34 final-check fix round

**`check_routability`:**
- **`rip_up_state.ladder.tried[]`:** gains `bases` (the bases the record holds on).
- **`rip_up_state.ladder.offered`:** new, the rungs this call offers (`[{kind, nets, rip, basis}]`).
- **`previous_state.ladder`:** now read when the board has no route log: `tried` (with `bases`) is kept, and `offered` counts as run when its nets are still open. `offered_not_run` and `released` are reported, not read.
- **`rip_up_state.ladder.released`:** the reason now reads "(a moved part, a pin swap, a route or a rip-up on them)".
- **`tiebreak_exhausted.why`:** says "(route log, or previous_state without one)".

**Route log:** `import` events carry `rung_end_bases` (rung key → basis on the board the import left).

**`fanout_to_plane` and `apply_fab_rules`:** `.kicad_dru` conditions are read with KiCad's precedence (`||` binds tighter than `&&`). An unparenthesised `A && B || C && D` therefore no longer counts as matching a via/pad pair. `from` texts say "…may hold for some pads or that Konnect cannot decide".

**`apply_fab_rules`:** `board_setup_minimums[].by_pair[]` gains `undecided_rules` and `undecided_note` when a later rule's condition cannot be decided for that pair.

**Re-check fixes:**
- **Route log:** `precheck` events carry `rung_kept_bases` and `import` events carry `rung_before_bases` (rung key → basis without the step's rip-set copper).
- **`check_routability` `previous_state.ladder.offered`:** counts as run only when `previous_state.rerouted` is `true`. Before, it counted unless `rerouted` was `false`.
- **Route log (re-check 2):** `precheck` and `import` events carry `rip_copper` (rip net → its copper item digests: at the offer, and on the board before the import).


## Unreleased (fork): seeded routing order and the whole-board resample (Pass 35)

**`export_specctra_dsn`:**
- **New argument `order_seed`:** integer, 0..4294967295, default 0. Without it, or with 0, the job is unchanged. Any other value lists the same job in another order: components, places, image pins and fixed wiring. A value out of range, negative, fractional or not a number is refused (`invalid_argument`, field `order_seed`).
- **Reply:** always has `order_seed`. It gains `repeated_job: {order_seed, exported_at_unix, note}` when the route log shows the same board state, scope, nets and seed exported before.
- **Manifest:** gains `order_seed` only when it is non-zero. Older manifests import unchanged.

**`apply_specctra_ses`:**
- **New `still_open`:** every job net still open after the import, including nets the session had no wire for. `next_step` now names those nets too.
- **New `job: {scope, order_seed}`:** echoes the manifest's sample.

**`check_routability`:**
- **New tiebreak kind `resample`:** `{kind, scope: "board", nets, order_seed, restore_args: {checkpoint}, export_args: {order_seed}, route_args: {max_passes: 40}, import_args: {accept: "per_net"}, steps, in_progress, steps_remaining, samples, cap, resamples_left_after_this, note}`.
  - **When:** it is offered after the grouped rungs are tried, up to 6 times per start, before `tiebreak_exhausted`.
  - **Callers:** callers that switch on `tiebreak.kind` must handle it. Restore the checkpoint, `lock_routing`, export the whole board (no `nets`) with `export_args`, route with `route_args`, then import with `import_args`.
- **More places for the resample:** it can also be the tiebreak on a `fine` verdict, and after an undone rip-up round (where Pass 34 said `stop_rip_up`), once every open net is covered by a tried canonical rung. While it is offered, `stop_rip_up`, `route_by_hand`, `route_power_by_hand`, `route_with_neighbours` and `lane_fenced_by_plane_vias` carry `fallback_for`.
- **After a resample:** the check after the resample's import no longer advises `undo_last_round`, and no longer says the grouped pass failed.
- **`route_with_neighbours` is withheld** when its rip-up would rebuild the start of a grouped pass of the same group that already ran. The net gets `route_by_hand` with why `neighbours_tried` instead.
- **`tiebreak_exhausted`:** gains `order_seeds_tried` and `resample: {available: false, samples, cap, best, why, restore_args}`. Its `tried` rows carry `order_seed`.
- **`rip_up_state.ladder`:** `tried`, `offered` and `offered_not_run` rows carry `order_seed`, and `previous_state.ladder` accepts it.

**Route log:**
- **New event kinds:** `export` and `sample_history`.
- **`import` events:** carry `order_seed` and `job`.
- **Window:** 200 events (was 50).

### Pass 35 review fixes (Opus review `reviews/pass35-opus-review.md`)

**`check_routability`:**
- **Recommendation order (M1):** while `tiebreak.kind` is `resample`, the recommendation starts with the resample. The "Stop ripping up … route by hand" sentence is left out; the `stop_rip_up` row is still in `needs_action`, with `fallback_for`. Callers that stop on `stop_rip_up` should check `fallback_for` first.
- **No false `stop_rip_up` at a sample's start (M1):** when the board is back at a whole-board pass's start (the resample's restore, or the caller's own), `rip_up_state.tried` no longer lists that pass's nets and `rewind_note` says the pass was a sample.
- **Tried records per whole-board sample (M2):** a grouped rung run on one whole-board sample no longer counts as tried on another, unless the rest of the job (every other net's copper and pads) is the same. The ladder can therefore offer a rung again after a resample. `rip_up_state.ladder.released` names how many records belong to another sample. A whole-board import no longer counts as a run of a grouped rung offered before it.
- **More places for the resample (M3):** it is the tiebreak whenever nets stay open and no grouped step is left (no canonical rung, no rip-up round, no `route_with_neighbours`), within the cap. A `fine` reply with open nets after a reroute and nothing else to do now names a grouped pass of those nets instead of "autoroute".
- **Back at a sampled start (L1):** with no resample offered, the tiebreak is the resample with the next unused seed, `in_progress: true` (no restore needed). With the cap used, nothing is offered and the recommendation names the best sample to replay.

**`export_specctra_dsn`:**
- **Route log (L6):** an export now starts the route log when the board has none, so the first export's repeat is flagged too.
- **`order_seed` description (L2):** corrected: the network (nets, classes, pins of each net) is not permuted.

**Route log:**
- **`import` events:** gain `rung_rest_bases` (per offered rung, the digest of the rest of its job on the board before the import).

## Unreleased (fork): truthful renders (Pass 36)

**New tools (3; 255 registered, 262 with meta-tools):**
- `check_model_fit` (`pcb_export`, read-only): `{board, references?, model_vars?, detail?: problems|full, board_source?}` → `{summary, thresholds, rows, truthful_references}`. Row verdicts: `missing`, `unreadable`, `fail`, `stand_in`, `unsupported`, `no_model`, `pass`.
- `fetch_lcsc_model` (`pcb_export`): `{board, reference, lcsc?, apply?: dry_run|apply, models_dir?, model_index?, refresh?, model_vars?}`. `dry_run` downloads into `models_dir` but does not change the board. Error kinds: `no_model`, `network_error`, `bad_response`, `bad_model`, `fit_failed`, `io_error`, `stale_board`, `edit_failed`, `write_failed`, `live_edit_not_applied`, `readback_mismatch`.
- `render_board_3d` (`pcb_export`): `{board, side?, rotate?, zoom?, perspective?, quality?, width_px?, height_px?, untruthful?: flag|hide|refuse, output?, model_vars?, board_source?}` → text (fit summary, `untruthful_models`, `hidden_in_render`) plus a PNG. `refuse` returns error kind `untruthful_models`.

**`render_board_png`:**
- **New optional `overlay`:** `true` or `{courtyard, fab, edge, labels, nets, model_fit, model_vars}`. The reply gains `overlay: {legend, model_fit}` (null without an overlay). Unknown overlay keys and more than 8 nets are refused.

**Provenance sidecar (new file convention):** `<model file>.provenance.json`, `{"schema": "konnect.model_provenance/1", "source": "library"|"project"|"fetched"|"stand_in", "sha256", ...}`. `fetch_lcsc_model` writes them; `check_model_fit` reads them.

**Pass 36 fix round (2026-12-04), changes against the first Pass 36 build:**
- `check_model_fit`:
  - new verdict `undeclared` (between `stand_in` and `unsupported`): the model fits but has no sidecar, an invalid one, or one whose `sha256` no longer matches the file. `source.kind` is then `undeclared`; a stale sidecar adds `stale_provenance: true` and `claimed`. Only a sidecar or KiCad's installed library declares a source (a model in the board's folder without a sidecar is no longer `project`).
  - `truthful` = `pass` with a declared source that is not a stand-in. `summary` gains `undeclared` and `headline` (one line with the references per group); `all_models_truthful` is false while any model is undeclared.
  - `pins` gains `systematic_shift_mm`, `symmetric_shift_mm`, `max_pin_past_drill_wall_mm`, `max_terminal_past_land_mm`; `pins.worst[*]` gains `outline_past_land_mm`; rows gain `warnings`. New rules (`thresholds.rules`): `pin_in_hole`, `land_overhang`, `symmetric_shift`, and a `not_checked` entry. `unmatched_pads` names a repeated pad number with its position (`"4 (at 0.00, 2.00)"`).
- `fetch_lcsc_model`:
  - new optional `rotation_z` (0/90/180/270);
  - new error kind `ambiguous_rotation` (apply), and `status: "ambiguous_rotation"` with `would_apply: false` on a dry run;
  - `bad_model` also covers a reader or solver failure (never a server error);
  - reply gains `attribution`, `commit_policy`, `caller_rotation_z`, `solution.rotation_basis` wording, and `shared_with` (other footprints drawing the same file, solved again) when `refresh` is set or the file changed;
  - sidecar gains `license` (owner, record licence text, attribution requirement, commercial-use scope, terms URL, redistribution) and the `attribution` wording changed;
  - downloads are capped at 64 MB while streaming.
- `render_board_3d`: `note` is now the sentences of a new `notes` array, one per verdict group (a missing model is "not in the picture"); `attribution` when a fetched model is present; `hide` hides `fail`, `stand_in` and `unreadable` models and leaves `undeclared` ones (listed). Error kinds: `untruthful_models` (`refuse`), `render_failed` (kicad-cli failed), `invalid_argument` (bad `side`, `untruthful`, `quality`, `output`, `model_vars`).
- `render_board_png`: the `overlay` schema is `boolean | object` (`true` was accepted before but not declared); a non-string `overlay.model_vars` value is now `invalid_argument` (it was read as ""). With `model_fit`, `overlay` gains `model_fit_headline` and `attribution`, and `legend.model_fit` gains `undeclared_or_unchecked` (light blue) and its references.
- `check_model_fit`, `fetch_lcsc_model`: `invalid_argument` for a bad `model_vars`, `references`, `reference`, `lcsc`, `apply`, `models_dir`, `model_index` or `rotation_z`.

**Pass 36 fix round 2 (2026-12-04):**
- STEP reading (`check_model_fit`, `fetch_lcsc_model`, overlays, `render_board_3d`): a model that expands to more than 5 M representation items is refused like any unreadable file (`unreadable` row; `bad_model` in `fetch_lcsc_model`).
- `check_model_fit`, `fetch_lcsc_model`: a surface pad counts as a land only on the footprint's own outer copper side. A far-side SMD pad (the `B.Cu` heatsink pad of a front `_ThermalVias` footprint) no longer needs or measures a contact, so such footprints can pass where they failed.
- `fetch_lcsc_model`: a rotation tie on a model too large to compare (more than 5 M densified points over the tied rotations) is `ambiguous_rotation`, with `rotation_basis` saying "too large to compare"; pass `rotation_z`.

**Provenance sidecar schema (`konnect.model_provenance/1`):** a JSON object beside the model, named `<model file name>.provenance.json`.
- `schema`: `"konnect.model_provenance/1"`.
- `source` (required): `library` (a library's own model for this package), `project` (made or chosen for this board), `fetched` (downloaded by `fetch_lcsc_model`) or `stand_in` (another part's model; never truthful).
- `sha256` (recommended): hex SHA-256 of the model file. When present and different from the file, the sidecar no longer declares (`undeclared`, `stale_provenance`). When absent, the sidecar is trusted as written.
- Optional, shown in the row: `stand_in_for`, `actually`, `lcsc`, `manufacturer_part`, `easyeda_uuid`, `fetched_at`, `origin`, `license`, `note`. Other keys are kept in the file and ignored.

**Fetched models and version control:** EasyEDA's models are JLCEDA/EasyEDA's (the record's licence and the Terms & Conditions, docdb `easyeda-terms-and-conditions-2026-09`): attribution required, commercial use granted only inside JLCEDA/EasyEDA, no redistribution granted. Commit the sidecars and records, not the STEPs. Recommended `.gitignore` line in a board repository: `3dmodels/lcsc/*.step`. `fetch_lcsc_model` downloads one part per call, on request.

## Unreleased (fork): whole-fork review fixes, round 1 (B-F2, B-F1, E-H1, F-PANIC1, B-F3)

**`apply_fab_rules` (JLCPCB): the copper spacing limits are floors (B-F2).**
- `fab: jlcpcb track spacing, outer`, `… track spacing, inner`, `… track to pad` and `… pad/via to pad/via` now use `(constraint physical_clearance (min …))`, and the two track-spacing rules gained `A.Net != B.Net`. Before, they were `clearance` rules, and KiCad 10 uses a matching `clearance` rule instead of either net's class clearance (`drc_engine.cpp` EvalRules), so every net class's clearance was switched off (an HV class at 1.0 mm passed at 0.3 mm; the Default 0.2 mm between outer tracks was checked at 0.127 mm). Now KiCad checks the class clearance and the fab floor side by side; where both are broken, DRC shows two markers for one gap.
- Re-run `apply_fab_rules` (`dry_run: false`) to rewrite the four rules in place.
- **Custom rules:** a custom `clearance` rule still replaces class clearances where it matches, but no longer goes below a fab floor. To go below one (a cited fab exception), give the custom rule its own `physical_clearance` too.
- **New reply field `clearance_rules_over_net_classes`** (`[{rule, condition, min_mm}]`, with a warning): every rule left in the file that sets a `clearance` and so replaces class clearances where it matches (custom, board-min, intent and user rules).
- Tool description updated.

**`engineering_calc`: input ranges (B-F1).** Every numeric input must be finite and within a range; outside it the call is `invalid_argument` naming the field: `value` 1e-15…1e15, `total_ohm` 0.001…1e12, `ratio` (0, 1) (1.0 itself was refused; corrected in round 2a, which also sets lower bounds), `vin_v`/`vout_v` ±1e6, `current_a` ≤ 1e4, `temp_rise_c` ≤ 1000, `copper_oz` ≤ 100, `length_mm` ≤ 1e6, `width_mm`/`gap_mm` ≤ 1e4, `height_mm`/`thickness_mm` ≤ 1000, `er` 1…1e4, `target_ohm` ≤ 1e6, `temp_c` ≤ 1e4. Before, `value: 1e308`, `value: 5e-324` or `total_ohm: 1e308` hung the server or aborted it on memory. The schema gives `minimum`/`maximum` for `value` and `total_ohm`.

**`esd_channels` swap groups: at most 8 channels (E-H1).**
- `set_design_intent` refuses a group with more than 8 channels (`invalid_argument` on `swap_groups`: "at most 8 channels (N given) …"). A group already saved with more is disabled when resolved (its `error` gives the reason) instead of hanging every `check_routability`, `suggest_pin_swaps` and `apply_pin_swaps`.
- Resolution walks the channel orders one at a time and stops at 256 configurations or 200,000 visited (order, flip) pairs; when it stops early, the group's `refused` gains `{"search_stopped": {visited, configurations_kept, max_configurations, max_visits}, "reason"}`, and `configurations_refused` counts only the orders searched. The configurations kept are the first in the old order; they are the same as before unless the visit limit stops the walk first (one 7-channel layout with its pairs listed apart keeps 224 where cdc3b72 kept 256; corrected in review fixes 2c, see its section).

**All tools: a panic is an error, not a dead server (F-PANIC1).**
- New error kind `handler_panicked` (`{"kind": "handler_panicked", "tool", "reason"}`, reason = panic message and source location). The message says the server is still running and that whether the tool changed anything is unknown: inspect before retrying. Before, any panic in a handler ended the stdio server.
- A panic in message handling outside a tool answers that request with JSON-RPC error -32603 over stdio; over HTTP the connection is closed with no response (the server keeps running). Meta-tools are inside the tool guard from round 2a on.
- `check_routability`: `previous_state.round` u64::MAX now saturates (it overflowed: a panic in debug builds, a wrap to 0 in release).

**Design-intent rule text (B-F3).**
- Net names with `"` or `\` are now escaped in `intent: …` rule names and conditions (`"` → `\"`, `\` → `\\` in the file; `'` → `\'` in the condition). Before, a `"` made KiCad drop the whole rules file. `dru_rules` keys in `apply_design_intent`'s reply are the names as written in the file (escaped). Rule text for other names is unchanged.
- `set_design_intent` (and loading a saved intent) refuses a net or pair name with a control character, a backslash right before `'`, or a trailing backslash: no KiCad condition can name it exactly.
- `apply_design_intent` now proves the merged `.kicad_dru` loads in KiCad (as `apply_fab_rules` does). New reply field `kicad_accepts_rules` (true/false/null). False: refused with `invalid_argument`, nothing written (dry run: `error` in the plan). Null (no kicad-cli): a warning.

## Unreleased (fork): the route lock (Pass 37)

**New tools (2, `integration`; 257 registered, 264 with meta-tools):**
- `save_route_lock`: `{board, output?, scope?: all|unlocked, inputs?: [{name, digest, nets?}], note?, route_seconds?, accept_drc_findings?}` → `{lock, bytes, scope, fingerprint: {sha256, parts}, copper: {sha256, items, nets, segments, arcs, vias, locked, outside_the_lock}, drc, inputs, touch_distance_mm}`. Errors: `invalid_argument` (bad `scope` or `inputs`; no copper in scope), `handler_error` reason `DRC findings` (errors or unconnected items without `accept_drc_findings`; the body holds the DRC summary).
- `replay_route_lock`: `{board, lock?, mode?: replay|replay_untouched|check, expect_fingerprint?, inputs?, replace?}`.
  - Replayed: `{status: replayed|replayed_untouched, basis: saved_file|live, fingerprint_matches, items_written, items_already_present, items_removed, nets_replayed, nets_to_route, copper: {lock_sha256, board_sha256, verified}, drc: {errors_before, errors_after, new_errors, unconnected_before, unconnected_after, live_gate}, seconds, checkpoint_before, undo, route_log, next_step}`.
  - Mismatch (an error result; `mode: check` returns it as a normal result with `status: fingerprint_mismatch`): `{status, replayed: false, changed: false, lock_fingerprint, board_fingerprint, changed_parts: [{part, means, count, items: [{key, change, was, now}]}], touch_rule: {distance_mm, rule, source}, touched_nets: [{net, lock_items, dropped, why}], options: [{option: replay_untouched, available, nets_kept, items_kept, items_dropped, nets_to_route, estimate_s, apply_args}, {option: reroute_all, nets_to_route, items_dropped, estimate_s}], costs_basis, decision}`.
  - Errors: `invalid_argument` (lock unreadable or edited, bad `mode` or `inputs`, `replay_untouched` without `expect_fingerprint`, live replay of items with attributes the API does not set); `conflict` (a stale `expect_fingerprint`, with the report for the board as it is; copper not in the lock without `replace`, with `existing_copper` and an `options` entry naming `replace`; the board file changed during the write); `handler_error` reason `fingerprint mismatch` (the report above), `replay DRC gate` (the offline trial failed; nothing written; `drc_trial`), or a verify or live-gate failure after the write (`rolled_back`, `checkpoint_before`, `mismatched_nets`, `differences`: per net, up to 4 nets, `lock_items`, `board_items`, `missing_on_board`, `not_in_lock`, 3 items each). A change that touches every net refuses `replay_untouched` with the report and no other option than `reroute_all`.
  - `mode: check` → `status: would_replay` when the fingerprint matches.

**Lock file (new convention):** `<board stem>.routelock.json` beside the board, JSON, `format: "konnect-route-lock/1"`. Written only by `save_route_lock`; any edit makes it unreadable (digests). Commit it with the board when the copper is accepted.

**Route log:** new event kind `replay` (`tool: replay_route_lock`, `nets`, `open_nets`, `board_sha256`, `before_sha256`, `checkpoint`, `undo_entries`). `save_route_lock` and `replay_route_lock` are not logged as `tool` events.

**`check_routability`:**
- route-log memory (rip-ups, ladder, resample) starts at the replay in effect;
- `rip_up_state` gains `replayed` (nets a replay wrote; never ripped, never in a rip set) and the `previous_state` schema accepts it;
- with no open airwire and nothing to do, `recommendation` starts "Nothing to route" (it said "Fine: no metric is near its limit; autoroute.").

### Pass 37 fix round (2026-12-04)

- **`replay_route_lock`:**
  - new argument `expect_foreign_sha` (string). `replace: true` without it, or with a digest that does not match the copper on the board now, is refused (`conflict`); nothing is ripped.
  - the mismatch report's `replay_untouched` option never has `replace` in `apply_args`; it gains `would_rip: {items, nets, shown, foreign_sha}` (null when nothing would be ripped) and `replace_note`. The `conflict` refusal for copper not in the lock gains `would_rip` and drops its `options` entry.
  - a failure after the write is no longer "refused" or a bare error: `handler_error` with `committed: true`, `failed_step` (`read_back`, `parse`, `verify`, `live_drc`, `live_drc_gate`), `rolled_back`, `recovery`, `checkpoint_before`, `replayed: false`, `needs_action` (restore_checkpoint, when not rolled back); `verify` and `live_drc_gate` keep `mismatched_nets`, `differences`, `drc_gate`.
  - a replayed reply gains `replayed_nets_protection` (what keeps the replayed copper); `next_step` no longer says "protected".
- **Lock file:** gains `lock_sha256` (one digest over the whole body). Locks saved before the fix round are refused: save the lock again. Coordinates and sizes outside 10 m and a `scope` other than `all`/`unlocked` are refused.
- **Touched nets:** a pair or skew group is kept or dropped whole (reason "in a pair or skew group with …").
- **Fingerprint:** zone outline `hatch` no longer counts; mask/paste-only Board Setup keys and layer user names are reported but touch no net; footprint keep-outs and copper graphics are footprint shapes; an outline change touches copper outside the new outline; a class change touches the members' neighbours. A lock saved before the fix round has another fingerprint for the same board where these apply (and is refused anyway, above).
- **`apply_specctra_ses`:** imports only the job's nets (routing group; whole-board job minus the replayed nets unless `nets` names them). The dry run and the result gain `outside_job: {job, replayed_left_out, repeats_dropped, anomalies}`; `next_step` names anomalies.
- **`tidy_routes`:** new argument `include_replayed` (default false); the reply gains `skipped_replayed`.
- **`rip_up_nets`:** the reply gains `accepted_copper: {nets, note}` (null unless it rips or would rip replayed nets).
- **Route log:** a failed replay after the write logs a `tool` event (`tool: replay_route_lock`). `since_replay` ends the replay for a net a later rip-up or import names.
- **`konnect_ipc::builders::mm_to_nm`** rounds to the nearest nm (it truncated). Every live write through the builders can land 1 nm higher than before where the mm value was just under a whole nm.

## Unreleased (fork): whole-fork review fixes, round 2a (A-2, A-6, A-7, A-8, B-F4 to B-F7, round-1 leftovers)

**Saved-file writers follow a symlinked document (A-7).** All revision-checked writers (board, schematic, project, rules files) now resolve a file symlink and edit the real file; the link stays a link. Before, the write replaced the link with a plain file and left the real board unchanged while reporting success. A dangling link, or a link to something that is not a file, is refused. Upstream `konnect-sexp` behaviour change: `write_atomic` through a symlink used to replace the link.

**Document lock wait is bounded.** Konnect's advisory lock on a document is waited for at most `KONNECT_LOCK_WAIT_S` seconds (default 30). Then the write is refused with a new `konnect-sexp` error `LockTimeout { path, waited_s }` ("… stayed held by another process for N s, so nothing was written"). Before, a hung second Konnect process blocked every writer for ever.

**`rename_project` refuses while KiCad holds the project (A-2).** Same refusal as the board writers when KiCad's `.lck` for the project is present, dry run included.

**`editor_not_ready` only for plain refusals (A-6).** KiCad's not-ready code in an error now becomes `editor_not_ready` ("nothing was done; retry") only when the error kind is `handler_error`, `stale_target` or `editor_unavailable`, and the body does not say `committed`/`applied`/`written: true`. `mutation_outcome_uncertain`, unknown-outcome, recovered and conflict kinds keep their kind. Agents that retried on `editor_not_ready` keep working; those that saw an uncertain outcome rewritten to it now see the real kind.

**IPC wire decoding (A-8).** A protobuf field length beyond the buffer (or one that overflows) is an error, not a panic.

**`check_design_intent`: length and skew (B-F4).**
- A length check passes only when the routed copper joins every pad of the net. Partly routed: `unverified` (or `fail` when the routed length is already over the maximum). A skew check is `unverified` while either half has pads not joined.
- New measured fields: `pads_joined` (bool), `unjoined_pads` (the smaller cut-off group, at most 10 `REF.PAD` names).

**`check_design_intent`: impedance (B-F5, B-F6).**
- The reference plane is sampled every 0.1 mm along each segment (was: the midpoint) against the **filled** copper of **plane nets** on the reference layers (was: any zone outline). Plane nets: intent nets with role `plane`, else the board's plane nets, else all zone nets. A plane zone that has no fill makes that length `no_model_mm` (unverified: refill the zones).
- Near the net's own vias and THT pads, within the plane zone's pad clearance + 0.1 mm, the plane is cleared by design: that length is `transition_mm`, reported and not judged.
- Length over a split or void (`no_plane_mm`) counts as out of tolerance (TI SPRAAR7J §2.4). Status: `fail` when out of tolerance + no plane is over 10 % of the modelled length; then `unverified` when under half the judged length is modelled (as before), when any length has no model, or when the pair runs uncoupled for more than 6.35 mm outside the package escape (TI SPRAAR7J §3.3: break-out within 0.25 in); else `pass`. A pair segment with no partner beside it is uncoupled along its whole length, near the pins too (as before).
- New measured fields: `no_model_mm`, `no_plane_mm`, `transition_mm`, `judged_mm` (total less escape and transition), `uncoupled_fraction`, `no_plane_fraction`. `unmodelled_mm` is now `no_model_mm + no_plane_mm`.
- Effect on the repository boards (scratch re-check, `reviews/review-fixes-2a-artefacts/board-recheck/`): eth_board `/USB2_D_N` and `/USB2_D_P` impedance pass → unverified (6.72 and 6.97 mm uncoupled, over 6.35 mm). Nothing else changed.

**`apply_design_intent` writes both files or neither (B-F7).** The project file and the `.kicad_dru` are committed in one durable transaction. A file changed on disk since it was read refuses both (`conflict`, "wrote neither the project file nor the rules file; retry"). An interrupted commit is `mutation_outcome_uncertain` and names its journal file. Before, a failure after the project write left it half-applied while saying nothing was written.

**Design-intent net classes and rules (round-1 leftovers).**
- No more `intent: clearance <net>` rule. The `intent_<net>` net class carries `clearance_mm`. The rule replaced the other net's class clearance where it matched: an intent net at 0.5 mm next to a 1.0 mm HV net was checked at 0.5 (kicad-cli 10.0.8). Re-run `apply_design_intent` to drop the old rule; the managed rules are rewritten as a set.
- `netclass_patterns` for intent nets are regex-escaped (`A.B` → `A\.B`). KiCad matches a pattern as a wildcard or a regex, whole name, case-sensitive, so `A.B` also took `AxB`. Re-run `apply_design_intent`; the old unescaped pattern is replaced.
- `set_design_intent` (and loading a saved intent) refuses net or pair names with `*` or `?`: rule conditions treat them as wildcards with no escape. A saved intent with such a name no longer loads: tools that refuse an invalid intent say so; the F-INT1 tools that read the intent quietly (round 1, L-LOAD) run with no intent. Rename the net in the intent.
- `apply_design_intent` refuses (dry run: `error` and `case_twins` in the plan) when a board net differs from an intent net only by case: rule conditions compare names ignoring case, so the rule would also hit the other net.
- Two intent nets that map to the same class name are refused; nothing is written.

**`engineering_calc` lower bounds (round-1 L-CALC).** Tiny positive inputs answered null or absurd numbers (`copper_oz: 5e-324`, `height_mm: 5e-324`, `copper_oz: 1e-300` → 2.5e298 Ω). New lower bounds: `current_a` ≥ 1e-9, `temp_rise_c` ≥ 0.001, `copper_oz` ≥ 0.01, `length_mm`/`width_mm`/`height_mm`/`gap_mm` ≥ 1e-4, `target_ohm` ≥ 0.001, `ratio` 1e-6…1 − 1e-6 (also when computed from `vout_v / vin_v`). Any result field that still comes out infinite or not a number refuses the call (`invalid_argument` on `calculation`).

**Meta-tools inside the panic guard (round-1 Low 5).** A panic in a meta-tool (`list_toolboxes`, `load_toolset`, `get_recent_calls`, `server_stats`, …) now answers `handler_panicked` like a domain tool, on stdio and HTTP.

**Correction to round 1 (E-H1 entry).** "The configurations kept are the same as before" is not always true: a 7-channel reversible group with three pairs listed apart stops at 200,000 visits with 224 configurations, where cdc3b72 kept 256 (reported as `search_stopped`).

## Unreleased (fork): whole-fork review fixes, round 2c (D1–D10, E-M1–E-M4, E-L1–E-L8)

**`route_specctra_dsn` and other local Freerouting runs (D1, D2, D7–D10).**
- The diagnostics log never replaces an existing one: a taken `<stem>.freerouting.log` gives `<stem>.freerouting-<n>.log`. When no log can be written the route still succeeds; `RouteEvidence` gains `diagnostics_note` (string or null).
- A routing error is the reason, then the last 40 lines (at most 4 KiB) of Freerouting's log with its size and path; read the file for the rest.
- New argument checks (`invalid_argument`): `job_timeout` must be less than the overall timeout; `optimizer_improvement_threshold` finite in 0…0.1; `optimizer_max_passes` 1…1000; `pull_tight_accuracy` 1…10000. An SES over 32 MiB is refused.

**DSN export: `.kicad_dru` edge clearance (D4, D6).** `(min 12mil)` is read as 0.3048 mm (was 12 mm); rules on `#` comment lines are ignored, as KiCad ignores them. Boards whose rules use mil or have commented edge rules get a different (correct) edge keep-out.

**`suggest_pin_swaps` / `apply_pin_swaps` (E-M1, E-M2, ESD Lows 3/4, E-L1).**
- A net bound by a peripheral group on the same part moves in a gpio/connector group only to pads that carry its function and that the peripheral group lists; otherwise it is held (`refused` entry with `bound_by`). Proposals and applies that broke this before are now refused.
- Analog nets keep an ADC/DAC/comparator/op-amp pin; two interrupt nets never newly share an EXTI line. `limits` gains `analog`, `exti`, `supply_domain` (and `bound_by_other_groups` when used).
- A requested ESD or peripheral configuration is checked directly; legal configurations outside the 256-configuration sample are now accepted.
- A schematic write refused after the checkpoint leaves no checkpoint.

**`assign_lcsc_parts` (E-M3, E-M4, E-L3, E-L4, E-L5).**
- `parts` choices apply per reference; a BOM line whose references get different choices is split.
- New per-line fields `checked`, `unchecked`, `write`, `confirmed`; `problems` now also holds identity mismatches. New status `unchecked`: the number is valid and in stock, but its package (no LCSC package known for the footprint) or identity (no MPN field, value not a part number) could not be compared. It is still written; `summary.unchecked` counts lines.
- **Behaviour change:** `ready_to_order` is false while any line is `unchecked`, or a sheet placed more than once was not scanned. A number whose value or MPN disagrees with the part is now `rejected`/`problem`.
- New argument `confirm: [{reference, lcsc, by, why}]` (one entry per reference). With `dry_run: false` it is written to the symbol field `LCSC_Confirmed` as `C123 | by: … | why: …`. A recorded confirmation clears unchecked items and comparison mismatches for that number only (never not-in-database or stock); for another number the line shows `confirmed.not_applied`.
- A number found under `LCSC Part #`, `LCSC Part`, `LCSC#`, `JLCPCB Part #` or `JLC` is copied to `LCSC` (status `assign`).
- `boards` maximum 1,000,000.

**`export_manufacturing_package` (JLCPCB; E-M4, E-L2, E-L4, E-L8).**
- **Behaviour change:** the package is incomplete (no zip, `isError`) when a BOM number is unchecked and unconfirmed, fails its check, is not the number on that symbol, when no JLCPCB database is found (run `download_jlcpcb_database`), or when a sheet was not scanned. Designators in `allow_unsourced` are skipped.
- **Behaviour change:** a part taken out of the BOM because its footprint is not a placement (pads-only, excluded from position files, DNP on the board) now needs `allow_unsourced`; the warning says board and schematic disagree.
- An earlier `gerbers-<stem>.zip` in `output_dir` is removed (with a warning) when this run builds no zip; a failed zip leaves no `.zip.tmp`.

**`fetch_lcsc_model` (E-L7).** Replacing a model keeps its `(hide yes)` and `(opacity …)`.

## Unreleased (fork): review fixes round 2b, part 2

Full list with sources: `FORK_CHANGES.md`, "Review fixes round 2b, part 2".

**One commit outcome for live writers (F-COMMIT1, A-1, C-M1, L-R1).**
- New error kind `failed_after_commit` (`operation`, `failed_step`, `commit_outcome`, `retry_safe: false`, `reason`): the change was committed in KiCad and a later step (read-back, DRC, log) failed. The body has `committed` (true; null when unknown), `commit_outcome` (`committed` / `not_committed` / `unknown`), `failed_step`, `undo`, `rollback`, `next_step`. Do not repeat the call; read the board back.
- **Behaviour change:** these cases used to say "refused" / "nothing was changed" (kind `handler_error`), and route_path could then write the same route again through the saved file. Failures before the commit now carry `committed: false, commit_outcome: not_committed`; `ipc_outcome_unknown` and `ipc_batch_recovered` carry `commit_outcome: unknown`.
- `replay_route_lock`: a failure after the write is `failed_after_commit` (was `handler_error` with `committed: true`); `committed` is false when the checkpoint was restored. An uncertain push is `commit_outcome: unknown` with `needs_action` (was "nothing was committed").
- `update_pcb_from_schematic`: a committed sync whose read-back fails is `status: applied_unverified` with `planned` (was a preflight conflict).
- `editor_not_ready` normalisation reads `commit_outcome` / `committed`.

**Unusable design intent (F-INT1).** `export_specctra_dsn`, `apply_specctra_ses`, `rip_up_nets`, `tidy_routes` and `route_path` with `drc_gate` and several routes refuse (`invalid_argument`, field `board`) when the intent file beside the board cannot be read. `update_pcb_from_schematic` runs on and adds the action `fix_design_intent`.

**`export_manufacturing_package` (G-M2).** New argument `require_checks` (default true). **Behaviour change:** the package is incomplete when KiCad's DRC on the exported board text (zones refilled, project rules) finds errors or unconnected items, cannot run, or the saved fills give different results than a refill (`checks.fills: stale`). New reply fields `board_sha256`, `checked`, `require_checks`, `checks`, `check_file`; new file `package-check.json`. With `require_checks: false` the package can be complete and the summary says UNCHECKED.

**`update_pcb_from_schematic` (G-M3).** Copies exclude-from-BOM and exclude-from-position-files to the footprint attributes. **Behaviour change:** a symbol with `in_bom no` is no longer dropped from the sync. Plan rows gain `dnp`, `exclude_from_bom`, `exclude_from_pos_files` (full rows: `exclude`). New tool `set_symbol_flags`.

**`check_design_intent` (G-M4).** A pour join is measured through the fill's copper. `pour.nearest_plane_via_mm` is now that way; new `pour.nearest_straight_mm`, `pour.measure`; local joins gain `pour_path_mm`, `pour_path_grid_mm`, `pour_measure`. **Behaviour change:** a pad joined round a slot or through thermal spokes can now fail where the straight gap passed.

**Pad geometry (F-PAD1).** Pads with a shape offset are placed at their copper, not their hole, in every check that reads pads (fanout, plane checks, routability, DSN export, pin swap, route lock). Custom pads use their primitives.

**Route log (D3).** An unreadable log is moved to `<stem>.json.corrupt-<unix>`; `check_routability` `rip_up_state.log_note` names skipped events and set-aside logs.

### Fix round (review of part 2)

- `update_pcb_from_schematic`: plan rows gain `attributes_changed: [{attribute, from, to}]` (`dnp`, `exclude_from_bom`, `exclude_from_pos_files`); the diff gains `attributes_changed {count, footprints}`; a ready plan that clears an attribute gains `needs_action` `review_cleared_attributes`. The behaviour (the symbol decides, as in KiCad's updater) is unchanged.
- `check_design_intent`: plane_connection `pour.nearest_band_mm` and local joins `pour_path_band_mm` (new). **Behaviour change:** a pour way over the limit by less than the band is `unverified`, not `fail`.
- `place_component_array`, `align_components`, `delete_zones`, `set_footprint_text`, `delete_trace`, `bga_fanout` (apply): failures carry `commit_outcome` / `committed`; a failure after the commit is `failed_after_commit` (was a plain message or `handler_error`).
- `export_manufacturing_package`: `checks.fills` is `stale` also when counts match but findings differ; a board file that changes during the export makes the package incomplete (new warning naming both hashes).
- `route_path` / `fanout_to_plane` with `drc_gate`: a gate rollback that cannot reach KiCad (KiCad gone) is `commit_outcome: unknown`, `committed: null` (was `committed`), and the rollback text says where the items are now is unknown.
- `editor_not_ready` (normalised) keeps `commit_outcome` when the original body stated `not_committed`.
- Rust: `KiCadIpcClient::delete_trace_segment_verified` returns `Result<AfterCommit<Option<IpcTrack>>>`.

## Unreleased (fork): review fixes round 3, chunk 1

Full list: `FORK_CHANGES.md`, "Review fixes round 3, chunk 1".

- **Live writers behind the shared write gate** (add_zone, set_component_placements, move/rotate/flip_component, add_board_outline, set_board_size, add_board_text, delete_graphics, add_mounting_hole, import_svg_logo, place_component, repair_corrupted_footprints, update_footprints_from_library, fit_3d_model, update_pcb_from_schematic, apply_pin_swaps): a failure after KiCad acknowledged a change is now kind `failed_after_commit` with `commit_outcome: committed` (or `unknown`, `committed: null`), `failed_step`, `acknowledged_command`. **Behaviour change:** these used to be `editor_not_ready` "Nothing was done; retry" / `handler_error` with `commit_outcome: not_committed`. Do not repeat the call; read the board back.
- `editor_not_ready` without a stated `commit_outcome`: same kind, but the message no longer says "Nothing was done".
- `export_manufacturing_package`: **`board_sha256` is the saved file's sha256** (was a canonical hash of the plotted text; that is now `plotted_content_sha256`). New fields `board_content_sha256`, `plotted_content_sha256`, `live_matches_saved`, `incomplete_marker`; `package-check.json` gains `complete`, `warnings`, `file_sha256`. No Gerber zip for an incomplete package; `INCOMPLETE-DO-NOT-UPLOAD.txt` instead. New argument `allow_unsaved_changes` (default false: unsaved live changes make the package incomplete). `checks.drc_refilled` gains `counted_as_errors_by_rule`, `warnings_by_rule`; fab floors and always-blocking copper faults count as errors whatever their severity.
- `apply_fab_rules`: floor rules carry `(severity error)`; re-run it to rewrite an existing `.kicad_dru`.
- `update_pcb_from_schematic`: new status **`needs_decision`** (plan clears attributes the symbols do not state), new action `decide_attribute_changes`, new argument `accept_attribute_changes`. **Behaviour change:** such an apply is refused without the argument.
- `export_specctra_dsn`: new field `clearance_floor` (null unless a DSN clearance was raised to the `.kicad_dru` floor).

## Unreleased (fork): review fixes round 3, chunk 2 and the round 3 review fixes

Full list: `FORK_CHANGES.md`, "Review fixes round 3, chunk 2 and the round 3 review fixes".

- **New tool `set_footprint_attributes`** (pcb_board): `{board, references, board_only?, exclude_from_bom?, exclude_from_pos_files?, dry_run?}`; reply `{dry_run, count, footprints: [{reference, before, after, changed, has_symbol}], notes, undo}`.
- Planners (check_routability, export_specctra_dsn, route_path, fanout_to_plane, plan_tie_placement, suggest_pin_swaps, apply_pin_swaps): new `clearance_floor_rules {applied, declined, found, not_applied, note}`. **Behaviour change:** a `.kicad_dru` clearance rule with a condition other than item types and `A.Net != B.Net`, or with a `(layer)` clause, no longer raises the planning floor (listed in `not_applied`).
- Design intent: new field `clearance_floor` (`"dru"` default, `"class"`); `set_design_intent` takes it.
- `export_manufacturing_package`: reply and `package-check.json` gain `unsaved_changes_accepted`; the stamp gains `board_sha256_is_of`, `notes`; an incomplete package also has `gerbers/INCOMPLETE-DO-NOT-UPLOAD.txt`.
- Live writes: a commit a failed call left open is dropped; the reply is `not_committed` with `dropped_open_commit`. `failed_step` is the first failure after the change. Tools on the `ipc!` path (pcb_routing, pcb_components) reply `failed_after_commit` after a change, and a KiCad refusal on its merits is its own message (was "KiCad must be running").
- `modify_trace` and `route_diff_pair` are one commit each (one undo step; a failed add keeps the old track).
- `batch_rotate_labels`: stops at the first failure; reply `rotated`, `failed_index`, `failed_reply`; `commit_outcome` per what the file holds. `fix_connectivity`: a read-back failure after the write is `failed_after_commit`.
- `run_drc` uncertain replies: `commit_outcome: unknown`.
- `rip_up_state` / rip-up echo: `rerouted` (false when missing).
- `score_placement`: argument `max_connector_overhang_mm`; `edge_overhangs[]` is `{reference, overhang_mm, max_overhang_mm}`.
- `fanout_to_plane`: arguments `vias_in_large_pads` (`grid` | `never`), `large_pad_mm`; reply `large_pads {...}`.
- `plan_tie_placement`: note status `pin_chosen` (a tie without `pin`); `blocking` may count `"rule area (keep-out)"`; `clearance` must be >= 0.
- `update_pcb_from_schematic`: `diff.footprints.board_only[]` `{reference, footprint_id, value, marked_board_only, locked, choices}`.
- `check_design_intent` tie legs on a plane: `plane_span_mm` is through the copper; new `plane_span_straight_mm`, `plane_span_band_mm`, `plane_span_measure`. A shared via with unknown plane spacing is **unverified** (was pass).
- `suggest_pin_swaps` / `apply_pin_swaps`: `limits.supply_domain` is NOT checked for STM32 parts from ST's open data (was "checked" when no VDDIO2); notes name the unchecked analog, EXTI and supply-domain limits.
- `delete_zones`: an empty `nets` / `layers` / `names` list is refused (omit it instead). `delete_vias`: `tolerance_mm` >= 0. `route_path`: width, via size and drill must be positive, drill < size; on the saved file the reply has `zones_stale: true`, `zones_note` (also `tidy_routes`).
- Rust: the vendored proto is KiCad 10.0.8's (`ZoneTeardropSettings`, embedded files, variants, `BeginCommit` header); `konnect_ipc::wire::{reencode_keeping_unknown, pack_keeping_unknown}`; `KiCadIpcClient::drop_open_commit`; `design_intent::kicad_accepts_rules` returns `Result<bool, String>`.

## Unreleased (fork): Pass 36

Full list: `FORK_CHANGES.md`, "Pass 36".

- New tools `set_board_stackup` (closed boards only) and `tune_track_length`, both in `design_intent`.
- **Behaviour change:** every DRC gate (`route_path`, `fanout_to_plane`, `bga_fanout`, `tidy_routes`, `apply_specctra_ses`, `replay_route_lock`, `export_manufacturing_package`) counts a `shorting_items` error for touching copper of two nets that KiCad does not report because one item reaches no pad of its own net. `run_drc` returns KiCad's report unchanged.
- **Behaviour change:** `check_freerouting` `available` is `bridge_available`: false when the JAR and Java are found but cannot route. New fields `java_path`, `java_required`, `java_found` (null unless Java is too old) and `note`.
- `apply_fab_rules`: `fab` accepts `pcbway`; the reply gains `not_covered`.
- New configuration key `java_path` (blank or unset: `java` from `PATH`).
- `fetch_lcsc_model` refuses a new folder inside a KiCad library that is reached through a symlink.

## Unreleased (fork): Pass 37

Full list: `FORK_CHANGES.md`, "Pass 37".

- New tools `check_symbol_pins` (`library`), `check_netlist_rules` (`design_review`), `check_net_pieces` (`verification`) and `list_far_parts` (`placement`): 265 registered, 272 with meta-tools.
- `create_footprint`: new arguments `pad_array`, `body_x`, `body_y`. `pads` is required only without `pad_array`.
- **Behaviour change:** `create_footprint` draws the courtyard and silkscreen round the pads and the body, whichever reaches further. A body larger than its pads used to get a courtyard round the pads only. The fab outline is unchanged.
- **Behaviour change:** `create_footprint` refuses `body_width` without `body_height` (or the reverse), and sizes of 0 or less, as `invalid_argument`. One alone used to be ignored.
- `create_symbol`: a body is wider when long names face each other on rows half a pitch apart, so pins can move further out than before. The reply lists the final positions, as before.
- `batch_connect_to_net`: new argument `nets`. The reply is then `net_count`, `added_count`, `error_count` and `nets`, a list of the one-net replies. `pins` is required only without `nets`. The one-net form is unchanged.
- `save_project`: new argument `board`. The reply is then `{saved, board}`. Without it nothing changed.
- `run_erc`: a violation caused by a symbol's pin type carries `likely_cause` (a rail driven only by pins marked as logic outputs, or a power flag against such a pin).
- `batch_place_components`, `edit_schematic_component`, `batch_edit_schematic_components`: when a call sets a footprint whose pads differ from the symbol's pins, or that cannot be read, the reply gains `footprint_warnings`. The edit is made either way.
- `create_footprint` and `create_symbol` escape quotes and backslashes in names, descriptions, values and pins; `create_footprint` refuses a pad `type` or `shape` that is not a plain word. A caller that escaped the text itself must stop doing so.
- `delete_symbol` finds a symbol in a library KiCad saved (tab-indented), where it answered "not found", and refuses a library that changed while it was edited.
- `create_symbol`, `create_footprint` and `batch_connect_to_net` refuse line breaks, tabs and other control characters in text, and `create_symbol` a name with `"`, `\`, `<`, `>` or `:`. KiCad could not load what they wrote.
- `batch_connect_to_net`: an entry gains `also_joins` when its stub touches pins the call does not list.

## Unreleased (fork): Pass 38

Full list: `FORK_CHANGES.md`, "Pass 38".

- **Behaviour change:** schematic tools refuse a file whose root is not `kicad_sch`; `create_symbol` one whose root is not `kicad_symbol_lib`.
- **Behaviour change:** `score_placement`, `check_routability`, `audit_manufacturing` and `copy_routing_pattern` refuse, as `invalid_argument` on `board`, a file that is no board or is in the format of KiCad 5 or older.
- **Behaviour change:** the bus tools, `copy_routing_pattern` and `set_layer_constraints` return `conflict` when the file changed since they read it; retry.
- `copy_routing_pattern`: the reply gains `segments`, `arcs`, `vias` and `tracks_ending_outside_the_region`; arcs are copied too; an unknown target in `net_map` is refused on boards that number their nets.
- `audit_manufacturing`: the reply gains `tracks_measured` and `not_checked`; new findings for an empty Edge.Cuts layer and for narrow tracks.
- `validate_sheet_pins`: an unreadable root sheet is an error instead of 0 issues.
- **Behaviour change:** `create_symbol` refuses a name the library already has, as `invalid_argument` on `name`; it used to add a second symbol of that name.
- **Behaviour change:** `copy_routing_pattern` also copies a track that only ends in the region, not only one that starts there.
