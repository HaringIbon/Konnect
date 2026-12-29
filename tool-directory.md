# Konnect — Tool Directory

Canonical reference for every MCP tool exposed by Konnect. Generated from the Rust source (not from hand-maintained prose), so it reflects what the binary actually serves.

**Source of truth**
- Toolset metadata + declared counts: `crates/konnect-core/src/router/registry.rs` (`ALL_TOOLSETS`)
- Meta-tool definitions: `crates/konnect-core/src/router/meta_tools.rs` (`meta_tool_descriptions()`)
- Per-tool names + descriptions: `crates/konnect-core/src/tools/<toolset>.rs` (each `tool!(…)` in the `tools()` vec)

Compatibility notes for removed or narrowed arguments are recorded in
[`docs/API_MIGRATIONS.md`](docs/API_MIGRATIONS.md).

## Overview

- **22 toolsets** organized into 10 categories
- **265 registered tools** + **7 always-visible meta-tools** = **272 total**
- **Discovery pattern**: the server pre-loads only the **starter kit** (`project`, `config`) so baseline `tools/list` costs ~2K tokens instead of ~23K. The LLM reads `list_toolboxes` → calls `load_toolset(name)` to expose additional tools on demand; `unload_toolset(name)` prunes them. `tools/list_changed` is notified on every mutation. If the LLM calls a tool whose toolset isn't loaded, the error names the owning toolset so recovery is a single `load_toolset` hop. `load_toolset` also accepts an array of names to load several toolsets with a single `tools/list` refresh.
- **Observability**: every `tools/call` is recorded — ring buffer of the last 100 calls + per-tool counters + JSONL at `<konnect dir>/logs/calls.jsonl`. The LLM self-diagnoses via `get_recent_calls` and `server_stats`.

## Meta-tools (always visible)

Seven cross-platform tools, grouped into *discovery/routing*, *observability*,
and *runtime diagnostics*. The standalone Unix executable running exclusively
over stdio also advertises `reload_server`; embedded, HTTP, mixed-transport,
and Windows servers do not.

### Discovery / routing

| Tool | Purpose |
|------|---------|
| `list_toolboxes` | List all 22 toolsets with category, tool count, and whether each is currently loaded. The LLM's starting point. |
| `load_toolset` | Load a toolset by name to expose its tools in `tools/list`. Returns the list of tools added. |
| `unload_toolset` | Unload a toolset to prune its tools from `tools/list`. Use when switching tasks to keep context small. |
| `get_active_toolsets` | Return the currently loaded toolsets and how many tools each provides. |

### Observability

| Tool | Purpose |
|------|---------|
| `get_recent_calls` | Last N tool calls (newest first) — `call_id`, tool, toolset, duration, status (ok/error/not_found), `error_kind`. The LLM's debug log. Default limit 20, max 100. |
| `server_stats` | Uptime, total/error call counts, per-tool totals + errors, and the JSONL log path. |

### Runtime diagnostics

| Tool | Purpose |
|------|---------|
| `get_installation_info` | Report the serving build version and commit, executable path, verified install source, on-disk binary version, KiCad CLI version, redacted IPC endpoint, proven stale-process evidence, platform-specific restart guidance, and whether installed skills, agents, and hooks match this build's bundle. |

### Unix stdio maintenance

| Tool | Purpose |
|------|---------|
| `reload_server` | After explicit confirmation, open and validate the on-disk Konnect binary, preserve the original argv (including `--config`), flush the reply, stop accepting requests, release process bookkeeping, recheck the candidate identity at the final handoff, and replace the current standalone Unix stdio process image. Linux executes the open file directly. Same-version development rebuilds require `allow_same_version=true`; downgrades are refused. |

---

## Project

### `project` · 7 tools
**Purpose:** Create, open, save, rename, snapshot KiCAD projects, and launch the live schematic viewer.
**Source:** [`crates/konnect-core/src/tools/project.rs`](crates/konnect-core/src/tools/project.rs)

| Tool | Description |
|------|-------------|
| `create_project` | Create a new KiCAD project at the given path. Creates the directory, a blank `.kicad_pro`, empty `.kicad_sch`, and blank `.kicad_pcb`; refuses to replace any existing project file. |
| `open_project` | List PCB documents open in the running KiCad UI and optionally check a specific `.kicad_pro` or `.kicad_pcb` path over IPC; when KiCad does not answer, `ipc_failure` names why. |
| `save_project` | Save the currently open PCB board file via KiCAD IPC. Requires KiCAD to be running with IPC enabled. With `board`, saves that board only and refuses when KiCAD has another one open. |
| `get_project_info` | Read project metadata from a `.kicad_pro` file. Returns name, schematic/PCB paths, last-modified time, project-file format version, and the generator versions recorded by the sibling design files. |
| `rename_project` | Rename the `.kicad_pro`/`.kicad_sch`/`.kicad_pcb`/`.kicad_prl` files *and* the internal references that carry the old name. Renaming the files alone makes KiCad treat the design as unannotated, losing every reference designator, because each symbol instance stores `(project "name")`. Supports `dry_run`. |
| `snapshot_project` | Export the schematic and PCB to PDF as a timestamped snapshot/checkpoint. Useful before major edits. |
| `open_schematic_viewer` | Launch the live schematic viewer (SVG with auto-refresh on file change). Use after placing components so the user can see changes in real time. |

### `editor_navigation` · 5 tools
**Purpose:** Observe and semantically navigate exact KiCad editor, document, sheet, selection, and cross-probe context.
**Source:** [`crates/konnect-core/src/tools/editor_navigation.rs`](crates/konnect-core/src/tools/editor_navigation.rs)

| Tool | Description |
|------|-------------|
| `get_editor_state` | Observe the configured KiCad IPC endpoint's running version, addressable schematic/PCB editors, exact open document identities, capability availability, and explicit active-context limitations. |
| `get_editor_selection` | Read the selection from one exact editor, project, document, and hierarchical sheet instance with stable KIID/UUID identities and document-readback freshness checks. |
| `resolve_navigation_target` | Resolve an exact open project/document/sheet object by stable KIID, or by a human reference only when saved KiCad structure yields one unambiguous candidate. |
| `mutate_editor_selection` | Clear, add to, or remove from one exact editor selection after saved-object validation; report success only when a fresh typed selection readback proves the complete requested set transition. |
| `resolve_cross_probe_target` | Resolve an exact schematic-symbol/PCB-footprint destination in either direction from saved KiCad symbol-path linkage, while proving both explicit live document contexts and performing no activation or selection. |

---

## Schematic

### `sch_components` · 18 tools
**Purpose:** Add, edit, move, rotate, and delete schematic symbols.
**Source:** [`crates/konnect-core/src/tools/sch_components.rs`](crates/konnect-core/src/tools/sch_components.rs)

| Tool | Description |
|------|-------------|
| `add_schematic_component` | Add a symbol from a KiCAD library to the schematic. Snaps to the 1.27mm grid, copies the library Value and Footprint unless explicitly overridden, preserves every saved hierarchy instance, and reports committed-file readback. Refuses stale instance metadata before writing. |
| `delete_schematic_component` | Remove a component and all of its placed units by reference designator. |
| `edit_schematic_component` | Update shared fields consistently across every placed unit of a component, and move or hide any field's text. |
| `get_schematic_component` | Get shared properties and every placed unit's position for a component. |
| `list_schematic_components` | List all symbol instances with positions, values, footprints, and properties. |
| `move_schematic_component` | Move the lowest-numbered unit to a new position and translate every other unit by the same delta. Does NOT adjust connected wires. Junction dots are re-judged, and a no-connect flag travels with the pin it protects. |
| `rotate_schematic_component` | Set the lowest-numbered unit's absolute rotation and rotate every other unit by the same delta. Does NOT adjust connected wires; junction dots are re-judged where the pins turned, and a no-connect flag travels with the pin it protects. |
| `move_connected` | **Not implemented:** always refuses, naming `move_schematic_component` (moves the symbol only, wires stay) as the working alternative. |
| `move_region` | Move all symbols within a bounding box by a given offset. |
| `annotate_schematic` | Number `?` designators the way eeschema's Tools → Annotate does (first free number in the project, ascending X per sheet instance, numbers reserved across every instance in the file, both places written). The units of one multi-unit part share one designator. Separate parts sharing a designator are reported as `unresolved` with a `partial` outcome, or renumbered with `resolve_duplicates`; a shared designator that could be a package is never renumbered. Annotates one project's instance records (`project`, default the schematic's owner). Konnect's own implementation; kicad-cli has no annotate command. |
| `get_schematic_pin_locations` | Get exact (X,Y) coordinates of every pin on every placed unit, accounting for rotation/mirroring, plus each pin's `orientation_degrees` and `length_mm`. |
| `batch_get_schematic_pin_locations` | Get pin locations for multiple components in a single file read, with the same per-pin fields. |
| `add_component_annotation` | Add or update a custom property across every placed unit of a component. |
| `group_components` | Add or update a group property across every placed unit of multiple components. |
| `replace_component` | Replace every placed unit's `lib_id` while preserving and validating its unit number. |
| `update_symbols_from_library` | Re-embed placed symbols' definitions from their libraries, like KiCad's "Update Symbols from Library". Refuses a symbol whose pins moved or disappeared (wires attach at pin coordinates) unless `allow_pin_moves` is set. |
| `reset_schematic_field_positions` | Move each symbol's Reference and Value text back to its library anchor, through the symbol's rotation — KiCad's "Reset field text positions". Repairs sheets whose fields sit at a uniform offset. |
| `get_schematic_view` | Render a sheet with kicad-cli and return the path to the SVG it wrote. There is no PNG — KiCad has no schematic rasteriser. The file lands in a temp directory; use `export_schematic_svg` to choose the location. |

### `sch_wiring` · 20 tools
**Purpose:** Wires, net labels, power symbols, junctions, no-connects, pin-to-pin connections.
**Source:** [`crates/konnect-core/src/tools/sch_wiring.rs`](crates/konnect-core/src/tools/sch_wiring.rs)

| Tool | Description |
|------|-------------|
| `add_wire` | Add a wire segment (H or V) between two points. T-junctions are auto-detected and junction dots inserted. |
| `batch_add_wire` | Add multiple wire segments in a single file read/write cycle. |
| `delete_schematic_wire` | Delete a wire segment by UUID or by matching start/end coordinates, pruning the junction dots it leaves unjustified. |
| `batch_delete_schematic_wire` | Delete multiple wire segments in a single file read/write cycle, pruning the junction dots they leave unjustified. |
| `split_wire_at_point` | Split a wire at a given point, creating two segments and a junction. |
| `add_schematic_net_label` | Add a net label (`net_label`, `global_label`, or `hierarchical_label`). |
| `delete_schematic_net_label` | Delete a net label by net name and position. |
| `rotate_schematic_label` | Rotate a net label to a new angle and update its justify direction. |
| `move_labels_by_offset` | Move all labels matching a net name by a given X/Y offset. |
| `batch_rotate_labels` | Rotate multiple labels by net name in a single file read/write cycle. |
| `add_power_symbol` | Add a power symbol (VCC, GND, etc.). Snaps to the 1.27mm grid like the other placers and reports the placed coordinates. Auto-numbers the internal `#PWR` reference to the lowest number free on the sheet. Preserves every saved hierarchy instance and reports committed-file readback; refuses stale instance metadata before writing. |
| `add_no_connect` | Add a no-connect flag (X marker) to an unconnected pin endpoint. |
| `delete_no_connect` | Remove a no-connect flag at a given position. |
| `batch_delete_no_connect` | Delete multiple no-connect flags in a single file read/write cycle. |
| `batch_add_no_connect` | Add multiple no-connect flags in one write. Marking one MCU's unused pins is routinely 15–20 flags. |
| `add_junction` | Add a junction dot at a point where wires cross or T-intersect. |
| `batch_add_junction` | Add multiple junction dots in a single file read/write cycle. |
| `connect_to_net` | Connect a pin to a named net by adding a short wire stub + net label. Name the pin (reference + pin_number) or give its coordinates; the stub direction defaults to `auto`, pointing away from the symbol body. |
| `connect_pins` | Connect two component pins by reference+pin number. Looks up pin coordinates and routes a wire. |
| `add_schematic_connection` | Connect two schematic points directly with a wire (auto H+V routing). Use `connect_pins` if you have references instead of coordinates. |

### `sch_bus` · 4 tools
**Purpose:** Buses, bus entries, and fanning a group of pins out onto a bus.
**Source:** [`crates/konnect-core/src/tools/sch_bus.rs`](crates/konnect-core/src/tools/sch_bus.rs)

| Tool | Description |
|---|---|
| `add_bus` | Add a bus segment. Geometrically a wire; KiCad treats it as a bus, carrying the members named by the bus label (`NAME[1..6]` or `{A B C}`). Wires join it only through a bus entry. |
| `batch_add_bus` | Add multiple bus segments in one file read/write cycle. |
| `add_bus_entry` | Add the 45° tick that connects a wire to a bus. Required — a wire and bus that merely touch are *not* connected. `x`/`y` are the wire-side end; `direction` picks which corner the tick runs to (`down_right` default, `down_left`, `up_right`, `up_left`). |
| `connect_pins_to_bus` | Fan a set of pins onto a bus: wire stub + bus entry + member label per pin. Bus membership is by name, so the label is part of the connection, not decoration. |

### `sch_analysis` · 15 tools
**Purpose:** Net connectivity, pin queries, trace paths, overlap/orphan detection.
**Source:** [`crates/konnect-core/src/tools/sch_analysis.rs`](crates/konnect-core/src/tools/sch_analysis.rs)

| Tool | Description |
|------|-------------|
| `list_schematic_wires` | List all wire segments with start/end coordinates and UUIDs. |
| `list_schematic_nets` | List all distinct net names from net labels, global labels, and power symbols. |
| `list_schematic_labels` | List all label instances (net/global/hierarchical) with positions, names, and types. |
| `get_net_connections` | Get all pins and labels connected to a named net. |
| `get_net_connectivity` | Build the full connectivity graph for a net using union-find. Returns wires, labels, and T-junction locations. |
| `get_pin_connections` | Get the net connected to a specific pin by tracing wires from the pin endpoint. |
| `get_pin_net_name` | Return just the net name for a specific pin on a component. |
| `get_component_nets` | Get all nets connected to every pin of a component. |
| `get_net_components` | Get all components (and their pins) connected to a named net. |
| `trace_from_point` | Trace connectivity from any (X,Y) point — returns the wires, labels, component pins and junction dots at that point, and the net it belongs to. Hierarchical sheet pins and no-connect flags are not reported, so an empty pins_here does not prove a wire dangles. |
| `find_orphan_items` | Find dangling wire ends, floating labels, and unconnected pin endpoints. Pins, sheet pins, junctions, and no-connect flags all count as connections. |
| `find_shorted_nets` | Detect accidentally merged nets — distinct net names that KiCad nets together, through a wire path they share or through a name that joins their segments. |
| `find_single_pin_nets` | Find nets that reach at most one pin — often a missing counterpart, an orphan label, or a stub left by a deleted component. Component pins and hierarchical sheet pins count; a power symbol's own pin names the rail rather than consuming it and does not. Reports the pin and label counts, and every label kind that named the net. Read per sheet: a net a global, hierarchical or power label can carry off this one is flagged cross_sheet_unverified. |
| `get_connected_items` | Get all wires, labels, and components connected to a given component by tracing each of its pins. |
| `check_schematic_overlaps` | Find collisions using transformed symbol drawings and pins (excluding free text), with a reported origin fallback when geometry is unavailable. |

### `sch_batch` · 13 tools
**Purpose:** Bulk add, edit, delete, and move schematic elements in one call.
**Source:** [`crates/konnect-core/src/tools/sch_batch.rs`](crates/konnect-core/src/tools/sch_batch.rs)

| Tool | Description |
|------|-------------|
| `batch_connect_to_net` | Connect many pins to a named net by adding labels at each endpoint, oriented away from the symbol body. `stub_length`, `direction` and `label_type` give `connect_to_net`'s stub and label for every pin in the call. `nets` wires many nets at once, each with its own options. Single read → all edits → single write. |
| `batch_delete` | Delete multiple schematic items (wires, labels, junctions, components) by UUID or reference — single file write. |
| `bulk_move_schematic_components` | Move multiple components by a uniform dx/dy offset in a single atomic write. Junction dots are re-judged, and a no-connect flag travels with the pin it protects. |
| `batch_edit_schematic_components` | Update fields on multiple schematic components in one atomic write. Set `create_missing: true` to create missing custom fields on every placed unit; built-in fields remain update-only. Per-field `updated_units` and `created_units` report what happened. |
| `set_symbol_flags` | Set placed symbols' `dnp`, exclude-from-BOM (`in_bom`) and exclude-from-position-files (`in_pos_files`) on every unit, in KiCad's node order, in one atomic write. `update_pcb_from_schematic` copies them to the footprint attributes. Reply: `updated: [{reference, units, flags: {name: {from, to}}}]`, `written`. |
| `batch_delete_schematic_components` | Delete multiple components by reference designator in a single atomic write. |
| `connect_passthrough` | Add a wire stub and matching net label at a point to route a signal through a region without drawing a full path. Direction defaults to `auto`. |
| `add_schematic_text` | Add a text annotation (non-net label) to the schematic at a given position. Aligns the text against that position with `justify`, per axis and defaulting to `left bottom` as KiCad does; an omitted axis is centred, and `center` centres both. Takes `bold`, `italic`, `thickness` and `color` for the font. |
| `get_schematic_layout` | Return component positions and transformed drawing/pin bounds (excluding free text), reporting unresolved geometry; optionally include wires and labels. |
| `validate_wire_connections` | Check all wire endpoints for floating ends not connected to a pin, label, or another wire. |
| `validate_component_connections` | Check that every non-passive pin has at least one wire or label connected. Reports unconnected pins. |
| `batch_place_components` | Place multiple symbols from KiCAD libraries in one write with committed-file readback. Copies each library Value and Footprint unless that entry explicitly overrides it, preserves every saved hierarchy instance, and preflights stale metadata before any placement. Pass explicit references -- there is no auto-numbering; an omitted reference becomes '?' like an eeschema-unannotated symbol, same as `add_schematic_component`. |
| `batch_connect_pins` | Connect multiple component pin pairs by reference and pin number, in a single file read/write cycle. |

### `sch_export` · 10 tools
**Purpose:** Export schematic to SVG/PDF/PNG/netlist, run ERC, and synchronize a live PCB.
**Source:** [`crates/konnect-core/src/tools/sch_export.rs`](crates/konnect-core/src/tools/sch_export.rs)

| Tool | Description |
|------|-------------|
| `export_schematic_svg` | Export a schematic sheet to SVG using kicad-cli, with optional monochrome rendering and colour theme. |
| `render_schematic_png` | Render a sheet to PNG: kicad-cli SVG rasterized in-process with deterministic stroke-font rendering. Returns the path and actual pixel dimensions; `inline` adds base64 content so the caller can inspect its own output. |
| `set_visual_baseline` | Capture the current render of a sheet as its visual baseline under the project's `.konnect/baselines/`, recording the source hash and renderer identity. |
| `compare_visual_baseline` | Re-render at the baseline's width and report pixel drift vs a 2% threshold, with the changed region's bounding box; "no baseline stored" is an explicit result, and a stale-renderer baseline is flagged, never silently trusted. |
| `export_schematic_pdf` | Export a schematic to PDF using kicad-cli, optionally monochrome or limited to the root sheet. |
| `generate_netlist` | Generate a KiCAD netlist file from the schematic using kicad-cli. |
| `export_netlist_summary` | Return a human-readable JSON netlist summary (components, nets, pin counts). Nets come from labels and power symbols. Does not require kicad-cli. |
| `run_erc` | Run the Electrical Rules Check via kicad-cli and return violations filtered by severity. A report that is not in kicad-cli's ERC shape is an error, never zero violations. |
| `fix_connectivity` | Scan for near-miss wire endpoints within `snap_tolerance` of a pin/label and snap them into place. Supports `dry_run`. |
| `update_pcb_from_schematic` | Plan or atomically apply saved schematic hierarchy changes to the live KiCad PCB. Defaults to a non-mutating dry run; apply requires its exact plan revision. Preserves placement, routing, board-only footprints, and footprint artwork. A symbol with no footprint assigned is reported under `unassigned_footprints` and the sync proceeds for every other component. A library footprint that cannot be placed, or a connected pad its footprint does not have, makes the dry run a conflict whose diagnostics name the footprint and every part that needs it. |

### `sch_hierarchy` · 14 tools
**Purpose:** Sheet files and hierarchical sheets: create a schematic file and set its page size, add/edit/move/delete/duplicate a sheet, hierarchy and page-numbering queries, import/add/edit/delete sheet pins, pin/label sync validation.
**Source:** [`crates/konnect-core/src/tools/sch_hierarchy.rs`](crates/konnect-core/src/tools/sch_hierarchy.rs)

| Tool | Description |
|------|-------------|
| `create_schematic` | Create a new blank `.kicad_sch` schematic file, on A4 unless another paper size is given. Use `set_schematic_page` to change it later. |
| `set_schematic_page` | Set the sheet's paper size (A0–A5, A–E, US Letter/Legal/Ledger) and orientation. Returns the size in mm — content outside the frame still exports and still nets up, so a too-small page is a silent defect. |
| `add_hierarchical_sheet` | Insert a hierarchical sheet into a parent schematic, linking it to a child `.kicad_sch` file. Creates the child file if it doesn't exist, or links to an existing one (multi-instance reuse). Patches existing symbols' instance paths if the linked file already has components. |
| `edit_sheet` | Rename, resize, reposition, or repoint (`Sheetfile`) an existing sheet. |
| `move_sheet` | Reposition a sheet on the parent canvas without touching any other field. |
| `delete_sheet` | Remove a sheet reference from the parent schematic. Does not delete the child file. |
| `duplicate_sheet` | Copy an existing sheet and its child file under a new name/file, offset from the source, with an independent internal UUID. |
| `get_sheet_hierarchy` | Recursively walk the sheet tree, returning nested JSON with each sheet's name/file/uuid/position/size/page/pins and its own children. |
| `renumber_sheet_pages` | Walk the whole sheet tree and reassign sequential page numbers in depth-first order, fixing gaps left by delete/duplicate. |
| `import_sheet_pins` | Scan the child sheet's hierarchical_labels and auto-generate matching pins on the parent sheet block, skipping names that already have a pin — the primary way pins get created. Optional `side` (`right`, `left`, `top`, `bottom`, default `right`) picks the edge and sets each pin's rotation, which is what KiCad reads the edge from; a `right`/`left` stack runs down the edge, a `top`/`bottom` one across it. Pins stack after the pin that reaches furthest along that edge, so an existing gap is left alone rather than filled — one pin on the last slot therefore fills the edge, and the refusal says so rather than suggesting a resize. An occupied slot is never written over, including one held by a pin whose rotation names no edge or one the sheet shrank away from. The whole import is planned and validated before anything is written, and refused entire — nothing written — if it would run past a corner, because KiCad clamps such a pin back onto the box. |
| `add_sheet_pin` | Manually add a single pin to an existing sheet block. Optional `side` (`right`, `left`, `top`, `bottom`) selects the edge by writing the rotation KiCad reads it from, and makes the call validate `x`/`y` against that edge on both axes, corners included — an off-edge position is refused rather than written and then relocated by KiCad on load. Omitting `side` keeps the previous behavior: rotation `0` and no position check. `x`, `y`, and `side` in the response are read back off the saved pin. |
| `edit_sheet_pin` | Rename a pin, change its electrical type, reposition it along the sheet border, or move it to another edge with the optional `side` (`right`, `left`, `top`, `bottom`). `side` is judged against the position the pin ends up with, so `side` and `x`+`y` in one call are checked together. `changed_fields` names only what actually differs — restating the side a pin already has is an honest no-op that writes nothing — alongside `requested_fields` and the `pin` read back off the file. |
| `delete_sheet_pin` | Remove a single pin without touching the rest of the sheet. |
| `validate_sheet_pins` | Read-only. Walk the sheet tree and report unmatched hierarchical labels/pins and stored pin positions inconsistent with their rotation-selected edge or its span. Geometry findings identify the pin, stored position, expected edge and recovery action; no pins are repaired. |

---

## PCB

### `pcb_board` · 20 tools
**Purpose:** Board outline, layers, physical stackup, zones, mounting holes, board text, SVG logo import.
**Source:** [`crates/konnect-core/src/tools/pcb_board.rs`](crates/konnect-core/src/tools/pcb_board.rs)

| Tool | Description |
|------|-------------|
| `set_board_size` | Add a rectangular board outline of the given dimensions on the Edge.Cuts layer. Appends — clear the old edges with `delete_graphics` first. |
| `get_board_info` | Return metadata about the PCB: title, revision, company, paper size (with `paper_size_mm` dimensions on a custom User size), `layer_count`, `copper_layer_count`, and `net_count` (IPC, falls back to a file parse that counts from the tree, so KiCad 10 boards report real numbers instead of 0). |
| `get_board_extents` | Return the box enclosing the board's items, footprint text excluded. Reads the live board where it can (`board_source`); a saved-file answer names what it could not measure, and a live answer names each item class KiCad would not list (tables and generators on KiCad 10). |
| `get_layer_list` | Return the board's enabled layers: `name`, `display_name` and a `copper` flag, plus the file-backed `id`, `type` and optional `user_name`. IPC-first, so an unsaved stackup change in a live KiCad is visible; `board_source` (`auto`/`live`/`saved`) selects the board state and `sources` names where each part of the answer came from. |
| `get_board_stackup` | Read the physical stackup of the board KiCad holds open: each layer's type, thickness and material, dielectric εr and loss tangent, the copper finish, impedance control, edge settings, and the board thickness KiCad computes from the stack. `findings` lists unspecified fabrication values and, given `expected`, every value that differs from it. Live only and read-only; changes are made in Board Setup. |
| `checkpoint_board` | Save the board's current state (live snapshot when KiCad holds it, else the saved file) as a named checkpoint under `.konnect/checkpoints/`, with the project's `.kicad_pro`, `.kicad_dru` and `.intent.json` beside it. |
| `diff_board` | What changed against a checkpoint (default the latest): parts added/removed/moved/rotated/flipped/renamed (keyed by footprint UUID, so duplicate references are told apart), per-net segment and via counts and routed length by layer and width, zones, `other_changes` (Edge.Cuts, zone outlines and settings, pad nets, board setup and stackup) and the project files; lists checkpoints. |
| `restore_checkpoint` | Restore a checkpoint to a closed board: the id must be a plain checkpoint name, the stored files must match their recorded sha256 and the board must parse; the board and its project, rules and intent files are written in one journaled transaction, after checkpointing the current state. |
| `add_layer` | Add a new inner copper or technical layer to the board stack. Rejects a non-canonical layer name — KiCad refuses to open a board containing one. Use the canonical name and pass your own label as its user name. |
| `set_active_layer` | Return `unsupported_capability` without writing: active layer is editor-session state and the bundled stable KiCad IPC protocol exposes no supported mutation/readback. |
| `add_board_outline` | Add a rectangular Edge.Cuts outline with sharp or circular rounded corners, identically over IPC and file fallback. Appends — clear the old edges with `delete_graphics` first. |
| `delete_graphics` | Delete board graphics (lines, rects, arcs, circles, polys, curves, text, textboxes, dimensions) matching a UUID/layer/type filter; `dry_run` lists them instead. |
| `add_mounting_hole` | Add an NPTH mounting hole footprint at the specified position, under the MountingHole library name stock KiCad 10 ships for that drill; a drill with no shipped footprint is refused. |
| `add_board_text` | Add a silkscreen or fabrication text string to the board. |
| `add_zone` | Add a copper fill zone polygon on a specified layer and net, with optional `name`, `priority` and `pad_connection` (`solid`/`thermal`/`none`). Tries KiCad IPC first — a live board gets the zone through the API and a refill, so it appears immediately and is undoable — and falls back to an S-expression file insert only when no live KiCad answers, reporting `source` and a `warning` when it does. Refuses a net the board does not declare rather than binding copper to net 0, and refuses outright if KiCad answers but rejects the request. |
| `import_svg_logo` | Import an SVG file as filled silkscreen/copper artwork (curves flattened to polygons). |
| `delete_vias` | Delete vias from the live board in one undo step, selected by UUID and/or position (`{x, y}` within `tolerance_mm`, optionally by net); dry run by default; vias are verified absent afterwards. |
| `rip_up_nets` | Rip up tracks, arcs and vias in one undo step: named nets whole, and for named footprints only the copper connected to their pads (a walk that stops at other parts' pads; on plane nets also at vias and the pour; on power and ground nets also at the first branch, so a shared trunk and other parts' taps stay; segments go whole; `footprint_walk` reports where it stopped). Optional region (items touching it), locked copper kept unless `include_locked`. Dry run by default; per-net counts and length; items verified absent (Pass 22). `accepted_copper` names nets of a route-lock replay in effect whose copper it rips (Pass 37). |
| `set_footprint_text` | Restyle the reference or value text of placed footprints (stroke thickness, size, visibility) in one undo step, by reference and/or side. |
| `set_footprint_attributes` | Set placed footprints' "not in schematic" (`board_only`: fiducials, holes, logos), exclude-from-BOM and exclude-from-position-files in one undo step, by exact reference; the caller chooses, nothing is inferred. |

### `pcb_components` · 20 tools
**Purpose:** Place, refresh, move, rotate, flip, align, duplicate and repair PCB footprints; inspect pads; inspect and edit a placed footprint's graphics and 3D models.
**Source:** [`crates/konnect-core/src/tools/pcb_components.rs`](crates/konnect-core/src/tools/pcb_components.rs)

| Tool | Description |
|------|-------------|
| `place_component` | Place a footprint through live KiCAD IPC when reachable, or use a revision-aware file fallback when no KiCAD process can hold the board open. The fallback preserves complete footprint content and rejects duplicate references. |
| `move_component` | Move a placed footprint through live KiCAD IPC when reachable, or use a revision-aware closed-board file fallback. |
| `rotate_component` | Set a placed footprint's absolute rotation through live KiCAD IPC when reachable, or use a revision-aware closed-board file fallback that updates child angles. |
| `set_component_placements` | Set X/Y positions and absolute rotations for multiple existing footprints atomically, using one live KiCAD update and one undo step or one revision-aware closed-board write. |
| `flip_component` | Set a placed footprint to F.Cu or B.Cu. On a board open in KiCad 10.0.6+, uses KiCad's native FlipItems IPC command, including the 3D-model transform. Falls back to a revision-aware file edit only when no live KiCad holds the board; an older reachable KiCad returns `unsupported_capability`. The file path refuses unsupported 3D-model geometry. |
| `delete_component` | Remove a footprint from the board via KiCAD IPC. |
| `edit_component` | Update the value or other properties of a placed footprint via KiCAD IPC. |
| `repair_corrupted_footprints` | Dry-run and atomically repair the exact legacy corruption from issue #244: anonymous layerless pads that replaced footprint drawing shapes. Restores the affected shapes from the registered library while preserving live placement, identity, pad nets and non-shape children; apply requires the dry-run revision and is one KiCAD undo commit. |
| `find_component` | Find a footprint by reference designator and return its position. |
| `update_footprints_from_library` | Plan or atomically apply KiCad's Update Footprints from Library operation to placed footprints on the live board. Defaults to a non-mutating dry run; apply requires its exact plan revision. Preserves placed-instance state and pad nets while refreshing supported library-owned content. |
| `list_board_footprint_graphics` | List the graphic items inside a footprint placed on the board — silkscreen, fabrication, and courtyard artwork — with the UUID needed to edit one. Reports `editable`, plus `outlines` and `holes` for polygons. Requires KiCAD running with the board open. |
| `edit_board_footprint_graphic` | Replace the vertices of a single-outline polygon inside a placed footprint, selected by UUID, without re-placing the part. Anything with multiple outlines or holes is refused by name rather than flattened. Requires KiCAD running with the board open. |
| `set_placed_footprint_models` | Inspect, append, replace, or remove one exact indexed 3D-model entry on a placed footprint through live KiCad IPC. Mutations require the latest inspection revision, update the complete parent footprint in one undo step, preserve unrelated entries, and return fresh readback. There is no open-board file fallback. |
| `get_component_pads` | Return live board-space pad positions, layers, and net assignments when KiCAD IPC is reachable; fall back to the saved board only when IPC is unreachable. A pad whose saved net node is present but unreadable reports `null` rather than an empty string. |
| `get_pad_position` | Return the live board-space position, layers, and net assignment of a specific pad number. |
| `get_component_list` | List all footprints on the board with positions, layers, and values. |
| `place_component_array` | Place multiple copies of a footprint in a grid or line array via KiCAD IPC. |
| `align_components` | Align multiple footprints along a common X or Y axis via KiCAD IPC. |
| `duplicate_component` | Duplicate an existing footprint at a new position via KiCAD IPC. |
| `get_board_2d_view` | Render the board with kicad-cli and return a base64 PNG. This is the 3-D render viewed from the top, not a layer plot, and takes no layer selection — use `export_svg` for layer-aware output. |

### `pcb_routing` · 20 tools
**Purpose:** Traces, vias, copper pours, net classes, differential pairs, and strict Specctra SES import.
**Source:** [`crates/konnect-core/src/tools/pcb_routing.rs`](crates/konnect-core/src/tools/pcb_routing.rs)

| Tool | Description |
|------|-------------|
| `add_net` | Idempotently add a net to a pre-KiCad-10 board's top-level net table (S-expression insert, no IPC required). Existing names return their observed ID without writing. KiCad 10 has no top-level net table, so this fails closed there and points at `route_trace` / `add_via` / `add_copper_pour`, which create a net by naming it on copper. |
| `route_trace` | Route a trace segment between two points on a copper layer via KiCAD IPC. |
| `route_pad_to_pad` | Route a direct trace between two pads of named components (L-bend routing) via IPC. |
| `add_via` | Add a via at a position and assign it to a net via IPC: through by default, or blind/buried/micro with `start_layer`/`end_layer`/`via_type`. |
| `lock_routing` | Lock or unlock existing tracks, arcs and vias, optionally only on named nets, in one undoable commit with read-back. Freeze hand-routed critical nets before autorouting. |
| `fanout_to_plane` | Drop every SMD pad on a plane net to its plane. Default `low_inductance` (Pass 24): pads that the `plane_connection` judge does not already pass get their own via against the pad (drill edge 0.25 mm from the pad, not in it unless `via_in_pad: filled_capped`), beside a two-pad part on the side facing its IC, both pads alike; a capacitor shares an adjacent IC pin's via only on the same side with planes > 0.5 mm apart (`share_with_ic`); never touches another part's pad or body, keep-outs, the edge or other-net copper on any layer; intent exceptions honoured. Leads with `unconnected_pads`, `needs_action` and a `next_step` naming the open pads (Pass 26); `pads` lists only the pads that need action, with their decision (blockers for `no_site`) and the judge's verdict on the result, unless `verbosity: full`. Default nets and sizes come from the rules every Tier 2 tool shares (`plane_status`, net class + `.kicad_dru`). `mode: legacy` keeps the old planner. Locked by default; `drc_gate` removes only the pads whose items new DRC errors name (`rejected_pads`), and undoes it all for an unblamable error or more unconnected items; `exclude_pads` leaves pads out; `dry_run` works on the saved file when KiCad is closed. |
| `add_keepout_area` | Add a rule-area keep-out (polygon on chosen copper layers forbidding tracks, vias, pours, optionally pads and footprints) in one undo step; KiCad's DRC enforces it and its Specctra export passes it to the router. Remove with `delete_zones(names=[…])`. |
| `delete_zones` | Delete copper zones and rule-area keep-outs from the live board in one undo step, selected by net, layer and/or name; dry run by default. Zones are matched in the board's saved text (KiCad's zone API has no net) and deleted by UUID. |
| `route_path` | Route one net as polylines in one undo step: points `{x, y}` or `{ref, pad}` (ends exactly on pads), plus through/blind/buried vias; net given or inferred from the pads; widths and via sizes default to the net class; optional lock. With `drc_gate` (default) it is undone, leaving the board byte-identical, if KiCad DRC finds any new error (compared by rule and item UUIDs; shorts and clearance block even if downgraded to warnings) or more unconnected items. `routes` takes several nets (each `{net, width, paths, vias}`) in one undo step and one gate, so a differential pair goes in together. |
| `plan_specctra_ses_import` | Strictly validate a Freerouting SES against its revision-bound manifest and the exact live board, returning every planned route item, a per-net summary (tracks, vias, length) and the preserved track/via inventory without mutation. `nets` keeps only those nets' routes. |
| `apply_specctra_ses` | Preserve the manifest-bound fixed tracks and vias, apply a validated SES through KiCad IPC, verify post-commit IPC read-back, create a separate candidate board, and report direct KiCad DRC evidence. New DRC errors are found by identity (rule + item UUIDs). `accept: "all"` (default) keeps every route or none; `accept: "per_net"` keeps each net whose routes add no DRC error and join something, with pairs and skew groups (design intent, `.kicad_dru`, `_P`/`_N` names, `groups`) kept or dropped whole; trials run offline on the imported board's text, a fault no net is named in is traced by bisection, and the kept nets are re-imported in one commit (`require_complete`, `nets` subset). Every response has `nets[]` (status, reason, `decided_by`, tracks, vias, session and board length, unconnected before/after, `complete`, `new_drc_errors`), `unconnected_by_net`, `groups` and `undo` (entries added, what Ctrl-Z undoes), judged by KiCad's DRC, not the router's log (Pass 22). A plane net's routes that make one of its pads newly fail `plane_connection` (a daisy chain) are rejected (Pass 26). `still_open` lists every job net still open after the import, also one the session had no wire for (what the route log records and `next_step` names), and `job: {scope, order_seed}` echoes the manifest's sample (Pass 35). Only the job's nets are imported (a grouped export's group; a whole-board job without the nets of a route-lock replay in effect unless `nets` names them): a session wire on another net equal to board copper is dropped, any other is reported in `outside_job.anomalies` and never imported (Pass 37). |
| `add_copper_pour` | Alias of `add_zone`, kept for compatibility: same arguments, same defaults, same IPC-first behaviour. (Its `min_width` default was 0.25 and is now 0.2, matching `add_zone` and KiCad.) |
| `delete_trace` | Delete one observed trace segment by UUID via KiCad IPC. Refuses non-trace or stale UUIDs before deletion, targets the requested board, and reports the observed preimage only after readback proves the segment is absent. |
| `query_traces` | List trace segments on the board, optionally filtered by net and/or layer. |
| `get_nets_list` | Return all nets defined on the PCB via KiCAD IPC. |
| `modify_trace` | Modify a trace segment by deleting and re-adding it with new parameters. |
| `create_netclass` | Create or update a netclass in the project's `net_settings` (the sibling `.kicad_pro`, where KiCad keeps netclasses since v7). Never touches the board file. An update changes only the settings named; use `get_netclasses` to look, since naming an unknown class here creates it. |
| `get_netclasses` | Read every netclass with its settings, its `netclass_patterns` and the board nets those patterns match. Mixed-source: definitions and patterns come from the `.kicad_pro`, the board nets from a live KiCad where one holds the board and from the saved board file otherwise (`board_source` selects that), and `sources` names each. KiCad need not be running. Reports `Default` (marked) and any pattern naming a class that does not exist. |
| `assign_net_to_class` | Assign a net to an existing netclass via a `netclass_patterns` entry in the `.kicad_pro`; reassigning moves the entry. |
| `route_differential_pair` | Route a differential pair (two parallel traces with a specified gap). |

### `design_intent` · 9 tools
**Purpose:** What the design must do, kept per project in `<project>.intent.json`: net roles (diff pair, power, clock, sensitive, plane), priorities, current/impedance/length/skew targets, part ties; engineering calculators for decisions; intent turned into KiCad net classes and `.kicad_dru` rules; checks and placement plans against the board.
**Source:** [`crates/konnect-core/src/tools/design_intent.rs`](crates/konnect-core/src/tools/design_intent.rs), [`eecalc.rs`](crates/konnect-core/src/tools/eecalc.rs)

| Tool | Description |
|------|-------------|
| `engineering_calc` | Width for current (IPC-2221), trace resistance and voltage drop, microstrip/stripline and differential impedance, width for a target impedance, E12/E24/E96 values, dividers. JSON with method, assumptions, valid range and warnings. |
| `get_design_intent` | Read the intent and what it works out to per net (track width, pair gap, with the calculation behind each), sorted by routing priority. |
| `set_design_intent` | Merge nets, ties, stackup and notes into the intent; validated (roles, reciprocal pairs, positive values, `REF.PAD` sources); revision-checked write. `plane_layers` declares planned reference planes before their pours exist; `remove_nets` deletes intent nets. `max_plane_stub_mm` (intent-wide or per net) and `plane_exceptions` (structured kinds: `switching_hot_loop`, `crystal_local_ground`, `split_ground`, `no_plane`, `vendor_reference_ground`, `datasheet`; `source` required; references checked against the saved board) configure the plane-connection check. |
| `apply_design_intent` | Write `intent_<net>` net classes into the `.kicad_pro` and `intent: …` rules into the `.kicad_dru` (track width, diff-pair gap, skew, length, clearance) so KiCad's DRC enforces them; user classes and rules kept; dry run by default; refused while KiCad holds the project. Impedance targets become per-layer width rules from the board's own stackup (or the intent's) and its plane layers: microstrip over an adjacent plane, symmetric or asymmetric stripline between two; current targets get separate outer and inner minimums. A project without `net_settings` (fresh from `create_project`) gets KiCad 10's defaults. |
| `apply_fab_rules` | Write a fab house's limits (`pcbway`: only the few its standard-process page publishes, the rest listed in `not_covered`; `jlcpcb`, default: track/space outer and inner, edge, holes, annular ring, hole-to-hole, hole and pad clearances, silkscreen) into the project's `.kicad_dru` as `fab: …` rules. They go first in the file so intent and user rules, which KiCad lets later rules override, take precedence. Dry run by default. |
| `plan_tie_placement` | For each failing tie, a position and rotation that puts the part's pad on the pin's net closest to the pin, courtyard clear and inside the real outline, keeping the fan-out's via room (before the pours too), reserved hand-route corridors (`reserved_routes`) and existing copper clear. A plan to apply with `set_component_placements`. |
| `check_design_intent` | Measure the live or saved board against the intent: tie distances, `tie_path` (every leg of a tie measured: a crystal's shared nets each against 0.5 pF and 6 mm; a decoupling or core-regulator capacitor's supply and return legs, through tracks or the plane, summed to a loop inductance with via barrels and plane against its budget; `unverified` when a leg cannot be measured), routed length, pair skew, track width against current/impedance, voltage drop from the source pad, impedance estimate, plane zones (filled pieces per layer; a pour cut in pieces on an inner layer or not filled is `unverified`). pass / fail / unverified with measured and required values. Impedance is evaluated per segment on its layer's model with the plane coverage and, for pairs, the measured gap; widths per layer; voltage drop through tracks and via barrels per layer, listing loads no routed copper reaches. Intent nets missing from the board fail `net_on_board`, with a hint when only the `/` sheet prefix is missing. Pair coupling counts every parallel partner segment within 3 dielectric heights. `plane_connection`: every SMD pad on a plane net must reach a via to its plane within `max_stub_mm` of connecting trace (default 0.5 nH ÷ L′, ≈ 1.5 mm), not through another part's pad (`daisy_chain`); a pad left without a via of its own may share only per the plane regime (capacitor–capacitor fails; capacitor–device passes as optimal with planes > 0.5 mm apart on the same side, else fails); a via overlapping a small 2-pad part's pad warns; `est_via_nh` reported; per pad `stub_mm`, via, `est_inductance_nh`; pads under `plane_exceptions` are `excepted_pass`/`excepted_fail`/`excepted_unverified` by the kind's alternative rule, with a `plane_exception` check per exception; per-net summary in `plane_connection`. |
| `tune_track_length` | Lengthen a fully routed net with a chamfered meander on one of its unlocked straight tracks, to `target_length_mm` or to `match_net`. Lengths as `check_design_intent` measures them (vias excluded). Each placement must pass KiCad's DRC and leave no intent check worse. The new tracks are locked. Never shortens a net or touches locked copper; dry run by default; one undo step or a checkpointed file write. |
| `set_board_stackup` | Write a fabricator's stackup into a **closed** board file: copper thickness per layer, each core or prepreg with thickness, material, εr and loss tangent, finish and impedance control; the board thickness follows. Copper layers must be the board's own. KiCad must load the result first; checkpointed; dry run by default. Refused while KiCad holds the board (KiCad 10 has no live way). |

### `placement` · 9 tools
**Purpose:** Placement quality and automation — score, pre-check routability, pin-swap optimiser, plan decoupling rows, plan BGA fanouts; every plan reports its own before/after score.
**Source:** [`crates/konnect-core/src/tools/placement.rs`](crates/konnect-core/src/tools/placement.rs), [`crates/konnect-core/src/tools/routability/`](crates/konnect-core/src/tools/routability/), [`crates/konnect-core/src/tools/pin_swap/`](crates/konnect-core/src/tools/pin_swap/)

| Tool | Description |
|------|-------------|
| `score_placement` | Score the placement 0-100 with named deductions (courtyard overlaps, off-board parts, connector edge distance, decoupling distance). Hard failures decide the verdict regardless of the score; a missing outline blocks a pass. Containment uses a rectangular outline directly and any other outline through its real Edge.Cuts geometry (`outline_checks`); edge-mount connectors overhanging the edge go to `edge_overhangs`. Decoupling is measured pad edge to pad edge from the cap's supply pad to the nearest IC pin on that net; `decoupling_associations` reports each, `interface_filter_caps` lists caps waived as cable filtering. |
| `list_far_parts` | List two-pad parts by the extra line length their place costs, longest first: capacitors and resistors far from the pin they serve, series parts off the way. Read-only. |
| `check_routability` | Read-only routability pre-check before autorouting: verdict `doomed` / `tight` / `fine`, each reason with its threshold marked `sourced` (doc-DB slug) or `judgement`, and the numbers, coordinates and nets behind it. Airwire crossings (DSatur layer estimate, via estimate, worst net pairs, rotation what-ifs for the parts most involved); pin-escape capacity per IC side (Wang channel capacity, UG1099 row rule; nets behind the part, interior nets needing a via); full-board section cuts (a failing cut proves no router can finish) and cuts through the gaps beside ICs and connectors; a RUDY congestion grid with pads, keep-outs, tracks and mixed-layer pours subtracted; Holden's U = Wd/Wc (E calibrated, default 0.13) and pin density. Airwires are KiCad's own from an offline `kicad-cli` DRC (else a per-net spanning tree, `airwires: "mst"`); plane nets the export leaves to their planes are not demand, plane nets it keeps in the job are. `doomed` only on true lower bounds at the fab minimum; estimates (UG1099 row rule, class widths) give `tight`. `needs_action` comes first: plane pads with no way down, split or unfilled planes (`join_plane_pieces`, `refill_zones`), plane-net airwires no open pad explains, kept plane nets' open pads, and airwires blocked on every layer with the nets to rip up (signal nets first); at most 20 pads per entry unless `verbosity: full` (Pass 26). `nets` / `net_classes` pre-check one routing group. `tight` recommends a short grouped Freerouting pass of the named worst nets (Pass 23). When every rung of the tiebreak ladder ran and nets stay open on a board that descends from a whole-board import, the tiebreak becomes a whole-board resample (`kind: "resample"`): restore the import's before-import checkpoint (`restore_args`), `lock_routing`, export with `export_args.order_seed` (the smallest seed not yet sampled from that start), route, import `per_net`; up to `RESAMPLE_CAP` per start, every sample listed (`samples`), and `tiebreak_exhausted` names the seeds tried (`order_seeds_tried`) and the best sample. The resample is also next whenever nets stay open and no grouped step is left (an undone rip-up round, a `fine` verdict); hand routing is then its `fallback_for` and the recommendation leads with it. A grouped rung's tried record holds on the whole-board sample it ran on (on another sample only when the rest of the job is the same); back at a sampled start the next unused seed is in progress; the check after a resample does not advise undoing it (Pass 35 and its review fixes). |
| `suggest_pin_swaps` | Read-only pin-assignment optimiser over the design intent's `swap_groups` (GPIO, connector pins marked free, peripheral remaps from ST's open pin data, ESD channels). A proxy (airwire length + crossings + airwires blocked by copper; Hungarian start, pairwise swaps) generates candidates; each is re-checked with `check_routability`'s own analysis on the board with the swap applied, before → after. `decision` first, `best.apply_args` for `apply_pin_swaps`, the nets it frees, copper it must rip up, firmware notes (pin, AF number, instance). Plane, power, pair, clock, USB, debug, boot, reset and crystal nets never move; swaps undone from this state are not proposed again (Pass 29). |
| `apply_pin_swaps` | Apply a pin swap to schematic and board in one step (dry run by default): labels renamed or moved to the free pin (stub + label, no-connect on the vacated pin), pad nets changed in one KiCad commit 'Swap pins' (else a revision-checked file write); attached copper refused unless `attached_copper: rip_up`; checkpoint first (with the schematic), KiCad netlist and board read-back, both sides restored on failure; logged in the route log; returns `check_routability`'s verdict (Pass 29). |
| `place_decoupling_caps` | Plan (dry-run default) or apply decoupling caps beside an IC, from `capacitor_references` the caller supplies. Each cap is assigned the nearest IC pin on its supply net and placed beside it (courtyard- and real-outline-aware); caps already within their limit stay and are listed in `unplaced`; caps sharing no supply net fall back to a row on `side`. Blocked (with reasons) when a target is off the board or the plan does not improve the score. |
| `plan_bga_fanout` | Plan a BGA fanout with the pitch detected from the pad grid: dogbone or inline vias for inner pads, stub traces, conservative via sizes. Apply executes the whole plan as one KiCad undo commit over live IPC. |
| `auto_place_from_schematic` | **Deprecated:** diagnostic planning only. It can return a deterministic net-clustered starting plan and before/after scores, but autonomous whole-board mutation is retired. `dry_run: false` returns structured `plan_blocked` without writing; apply bounded, explicit `move_component` operations instead. |
| `refine_placement_force_directed` | **Deprecated:** diagnostic deterministic spring embedder, not a recommended bulk-placement workflow. Dry-run reports applicability and displacement; non-converged, non-improving (including score ties), hard-fail, off-board, unbounded, or over-limit plans cannot apply. A board outline that is not provably rectangular is refused with `plan_blocked` before any plan is made. Use explicit moves for justified score-neutral changes. |

---

### `pcb_export` · 18 tools
**Purpose:** Gerber, PDF, SVG, 3D model, BOM, revision-bound Specctra DSN, pick-and-place, DRC, DXF/GenCAD/IPC-2581/ODB++.
**Source:** [`crates/konnect-core/src/tools/pcb_export.rs`](crates/konnect-core/src/tools/pcb_export.rs)

| Tool | Description |
|------|-------------|
| `export_gerber` | Export Gerber production files for all copper/mask layers using kicad-cli. |
| `export_pdf` | Export selected PCB layers to one PDF file using kicad-cli, optionally in black and white. |
| `export_svg` | Export selected PCB layers to one SVG file using kicad-cli, optionally in black and white. |
| `export_3d` | Export the PCB as a 3D model using kicad-cli, with explicit control over unspecified footprint models. |
| `export_bom` | Generate KiCad 10's CSV Bill of Materials from schematic fields. |
| `export_netlist` | Export the PCB netlist in KiCAD or IPC-D-356 format. |
| `export_specctra_dsn` | Export a deterministic, revision-bound Specctra DSN plus reverse manifest from a supported live KiCad board. The Rust exporter is the default. On KiCad 10, explicitly set `native_bridge_mode` to `prefer` or `require` for the optional authenticated ActionPlugin native exporter. Preserves locked straight tracks and through vias as fixed wiring; refuses unlocked routing, arcs, unsupported geometry, or incomplete rules. The board's copper-to-edge clearance (largest of the `.kicad_dru` edge rules and the project setting) goes to the router as keep-out bands along each outline edge. `nets` / `net_classes` make a grouped export: only those nets are routed, every other net and all existing copper (locked or not) are fixed obstacles, and the session holds only the group's new copper (`group.nets`, `group.not_in_job`; Pass 22). On KiCad's exporter, plane nets on a solid plane always leave the job and their pads with no way down are reported (`plane_pads_unconnected`, `plane_status`); `.kicad_dru` widths wider than a net's class become a DSN class of its own (`widened_classes`; Pass 26). `order_seed` (default 0, the canonical job) lists the job's components, their places, each image's pins and the fixed wiring in a seeded order: same geometry, rules and nets, another routing order for Freerouting (whose order is the DSN's listing order); echoed in the reply, the manifest and the route log's `export` event, and a repeat export of one board state, scope and seed is flagged `repeated_job`; an export starts the route log when there is none (Pass 35). |
| `render_board_png` | Render the live or saved board as a PNG for visual review: chosen layers on a dark background, whole board or a region in board mm, with `px_per_mm` so pixels map back to board coordinates. `overlay` draws courtyard, fab and Edge.Cuts over the copper, optional reference labels, highlighted nets (rest dimmed) and model-fit colours (red = does not fit/missing/unreadable, orange = stand-in, light blue = undeclared source or no STEP to check); `overlay: true` = the default outlines. |
| `render_board_3d` | kicad-cli's 3D render (real models) with every model fit-checked first. Untruthful = any verdict but pass (fail, stand_in, undeclared, missing, unreadable, unsupported); `untruthful`: `flag` lists them with a note per group, `hide` hides fail/stand-in/unreadable models in a render copy (undeclared ones stay, listed), `refuse` renders nothing while any exist. Fetched models carry their EasyEDA attribution. (Pass 36) |
| `check_model_fit` | Read-only, per footprint: does the 3D model sit where the part is, and is it the part's own? Model path and resolution, declared source (library/project/fetched/stand_in from a `<model>.provenance.json` sidecar with the file's sha256, or KiCad's installed library; otherwise `undeclared`), pins against pads (residuals, pin section against the drill, terminal against its land, mean shift on symmetric lands), body bbox against fab and courtyard per side; front/back and rotation as KiCad's 3D viewer applies them. Verdicts worst first against stated thresholds; `truthful` = passes with a declared source that is not a stand-in. Pin 1 and polarity are not checked on symmetric pad patterns. (Pass 36) |
| `fetch_lcsc_model` | Fetch a part's real STEP from LCSC/EasyEDA (C# from `lcsc` or the footprint's LCSC field) into a project folder with a provenance sidecar (C#, uuid, URLs, date, sha256), solve the rotation and offset that put its pins on the pads, and apply it live (one undo step) or to the saved file only when the fit passes and the rotation is decided (a tie on an asymmetric model needs EasyEDA's hint or `rotation_z`, else `ambiguous_rotation`); `dry_run` first; a second call is a cached no-op; `refresh` re-solves other footprints sharing the file. Never writes the KiCad library; the sidecar carries EasyEDA's licence (commit the sidecar, not the .step). (Pass 36) |
| `export_position_file` | Generate a component placement (pick-and-place) position file for SMT assembly. |
| `export_dxf` | Export the PCB to DXF, one file per requested layer, using kicad-cli. `layers` is required — there is no all-layers default. For mechanical CAD interchange. |
| `export_gencad` | Export the PCB in GenCAD format using kicad-cli. |
| `export_ipc2581` | Export the PCB in IPC-2581 format using kicad-cli — a unified fab/assembly/test data format. |
| `export_odb` | Export the PCB in ODB++ format using kicad-cli — a unified fabrication data format. |
| `refill_zones` | Refill every copper pour zone over KiCad IPC. Per-zone selection is not available; requires a running KiCad with the board open. |
| `get_drc_violations` | Run the Design Rule Check and return a list of violations. Each violation item names what owns it — `owner.kind` `board` or `footprint` (with the reference), plus `item_kind`, `layer`, and `ownership_status` — resolved by exact UUID against the board that was checked. |

---

## Library

### `library` · 18 tools
**Purpose:** Search, register, and author symbol and footprint libraries — create symbols and footprints, edit pads, graphics, metadata and 3D models.
**Source:** [`crates/konnect-core/src/tools/library.rs`](crates/konnect-core/src/tools/library.rs)

| Tool | Description |
|------|-------------|
| `create_footprint` | Create a new footprint (`.kicad_mod`) file from a pad list, a ball grid (`pad_array`), or both. The courtyard goes round the pads and the body; `body_x`/`body_y` place a body that is not centred on its pads. |
| `edit_footprint_pad` | Atomically edit or renumber matching pads, including valid circle/rect/oval/roundrect shape transitions, independent dimensions, and the pad's zone connection override. |
| `set_footprint_graphics` | Atomically append, replace, or delete line, arc, rectangle, circle, and polygon primitives on one footprint layer. Replacement/deletion preserves unrelated source and rejects graphics referenced by a group. |
| `set_footprint_metadata` | Atomically replace a footprint description, tags, or supported attributes while preserving unrelated source. Empty tags or attributes remove their block. |
| `set_footprint_models` | Atomically append, replace, or delete one or more top-level 3D model blocks with optional offset, scale, and rotation transforms. |
| `register_footprint_library` | Register a local footprint library directory in the KiCAD global or project library table. Set `replace_existing` to update a stale URI in place while preserving entry metadata. |
| `list_footprint_libraries` | List all registered footprint libraries (global and/or project). |
| `create_symbol` | Create a new KiCAD schematic symbol and append it to a `.kicad_sym` library. |
| `delete_symbol` | Delete a symbol definition from a `.kicad_sym` library. |
| `list_symbols_in_library` | List all symbol names defined in a `.kicad_sym` library file. |
| `register_symbol_library` | Register a `.kicad_sym` library file in the KiCAD global or project symbol table. Reports `inserted`/`unchanged`/`updated`; set `replace_existing` to update a stale URI in place while preserving entry metadata. |
| `list_symbol_libraries` | List all registered symbol libraries (global and/or project). |
| `search_symbols` | Search for symbols across all registered libraries by name or keyword. |
| `list_library_footprints` | List all footprints in a specific registered library (`.pretty` directory). |
| `get_footprint_info` | Return detailed information about a footprint. Set `include_graphics` (and optionally `graphics_layer`) to inspect supported top-level primitives, geometry, stroke, fill, and item IDs. |
| `search_footprints` | Search for footprints across all registered libraries by name or keyword. |
| `get_symbol_info` | Return detailed information about a schematic symbol: pins, properties, description. |
| `check_symbol_pins` | Compare a symbol's pins with a CSV pin table and/or a footprint's pads: missing, extra, duplicate and differently named pins, and pads without a pin. Read-only. |

---

## Integration

### `integration` · 13 tools
**Purpose:** JLCPCB parts database, local Freerouting MCP routing, the route lock, datasheet URLs.
**Source:** [`crates/konnect-core/src/tools/integration.rs`](crates/konnect-core/src/tools/integration.rs)

| Tool | Description |
|------|-------------|
| `download_jlcpcb_database` | Download or update the local JLCPCB parts database cache (SQLite). |
| `search_jlcpcb_parts` | Search the local JLCPCB database by keyword, value, or category. The query is split on whitespace; a part matches only if every word appears, in any order, in its LCSC number, MPN, package, manufacturer or description (case-insensitive, `%` and `_` literal). |
| `get_jlcpcb_part` | Retrieve full details for a single JLCPCB part by LCSC part number. |
| `suggest_jlcpcb_alternatives` | Suggest JLCPCB-stocked parts with the same value in the package a KiCad footprint maps to. Excludes parts below a stock floor and ranks Basic, then Preferred, then Extended parts, then known price and stock; the response states the LCSC package names matched, the ranking and what was excluded. |
| `assign_lcsc_parts` | Give every in-BOM, non-DNP symbol (root and sub-sheets) an LCSC number from the local JLCPCB database, and check existing ones for existence, stock × boards and package. Passive values are normalised (`100n` → `100nF`, `4k7` → `4.7kΩ`), ratings written in the value (`16V`, `X7R`, `1%`, `1/10W`) are enforced, and other parts match by MPN. Reports unchecked ratings and the Extended-part count. Dry run by default. |
| `get_jlcpcb_database_stats` | Statistics about the local JLCPCB cache: part count, last updated, file size. |
| `enrich_datasheets` | Fetch and cache datasheet URLs for all components in a schematic (LCSC API). |
| `get_datasheet_url` | Retrieve the datasheet URL for a component by MPN or LCSC ID — from the local JLCPCB catalog first, falling back to the LCSC API. |
| `check_freerouting` | Locate a Freerouting installation, including KiCad PCM plugin directories, then report `engine_found`, `native_mcp_available`, and `bridge_available` as separate observed facts. |
| `route_specctra_dsn` | Route a DSN through the discovered local Freerouting JAR's native headless MCP server and create a new SES without cloud upload or replacement. The owned unauthenticated service is loopback-only; its child is reaped on every exit path. |
| `tidy_routes` | Clean up unlocked routed copper: straighten zig-zag jogs (two-bend paths of equal length allowed), remove back-tracks and acute joints, never lengthen, never touch locked copper, pairs or skew-matched nets; every edit through the DRC gate with rollback. Dry run by default; works on the saved file with KiCad closed (DRC gate mandatory). Reports routing-quality metrics before/after, `propose_locked` for hand routes, and `reroute_with_neighbour` advice for boxed-in jogs. The nets of a route-lock replay in effect are left alone and listed in `skipped_replayed` unless `include_replayed` (Pass 37). |
| `save_route_lock` | Record the accepted copper (Pass 37): `<board>.routelock.json` holds a canonical pre-route fingerprint of the board in parts (footprints and pads, outline, keep-outs, zones, copper graphics, layers, stack-up, rules, nets, caller inputs such as hand-route tables), every track, arc and via per net, the copper digest, the DRC result and provenance. Refuses a board with DRC errors or unconnected items unless `accept_drc_findings`. Deterministic text; read-only on the board. |
| `replay_route_lock` | Put the locked copper back on a clean rebuild (Pass 37). Same fingerprint: one gated step (offline DRC trial on refilled copies, then the saved file or one live commit), copper digest verified, live DRC on KiCad's board; it does not refill the board itself (`next_step`: `refill_zones`). A failure before the write writes nothing; a failure after it replies `committed: true` with `failed_step`, rolls back where it can and says whether it did. Logged as a `replay` route-log event: `check_routability` treats those nets as routed, `apply_specctra_ses` imports nothing on them unless the job names them, `tidy_routes` skips them unless `include_replayed` (`replayed_nets_protection` in the reply). Changed fingerprint: writes nothing and reports the changed parts, the touched nets (stated rule), and the options `replay_untouched` (with `apply_args`, never `replace`) and `reroute_all` with cost estimates; the caller chooses. Copper already on the board is listed (`would_rip`) and refused unless `replace` with `expect_foreign_sha` (checkpointed). `mode: check` only reports. |

Migration from the former `autoroute` tool: use `export_specctra_dsn`,
`route_specctra_dsn`, then `plan_specctra_ses_import` / `apply_specctra_ses`.
Konnect delegates routing to Freerouting's native MCP server instead of duplicating
the router or relying on the KiCad ActionPlugin workflow.

---

## Verification

### `verification` · 11 tools
**Purpose:** DRC, design rules, layer constraints, clearance checks, KiCAD UI control. ERC lives in `sch_export` (`run_erc`), not here.
**Source:** [`crates/konnect-core/src/tools/verification.rs`](crates/konnect-core/src/tools/verification.rs)

| Tool | Description |
|------|-------------|
| `run_drc` | Run KiCad's complete configured DRC ruleset — schematic parity included when the board's project has a root schematic to compare against, reported as unchecked (`null`, with a diagnostic quoting KiCad) when KiCad says it could not fetch one — and return structured violation results. Each violation item names what owns it — `owner.kind` `board` or `footprint` (with the reference), plus `item_kind`, `layer`, and `ownership_status` — so an `Edge.Cuts` hit on a footprint's own cutout is distinguishable from one on the board outline. `detail: summary` returns counts per rule with one example each (a few hundred bytes); every response includes `by_rule`. |
| `set_design_rules` | Set board-level design rules (clearance, trace width, via size) in the sibling `.kicad_pro` project file. The board file is not modified. |
| `get_design_rules` | Return the current design rule constraints from the sibling `.kicad_pro` project file. |
| `set_predefined_sizes` | Write the PCB editor Pre-defined Sizes list (track widths and via pad/drill pairs) into the sibling `.kicad_pro`. These fill the Track/Via dropdowns; they are not DRC limits. |
| `get_predefined_sizes` | Return the Pre-defined Sizes list from the sibling `.kicad_pro`, including the 0 / 0,0 netclass sentinel. |
| `check_kicad_ui` | Check whether the KiCad GUI is running and whether IPC responds within the requested bounded timeout; when it does not, `ipc_failure` names why. |
| `launch_kicad_ui` | Launch the KiCAD GUI application and optionally open a project file. |
| `copy_routing_pattern` | Copy a routing pattern (traces, arcs and vias) from one region of the board to another. |
| `set_layer_constraints` | Set per-layer design constraints (min trace width, clearance) as named rules in the sibling `.kicad_dru` custom-rules file. |
| `check_clearance` | Measure footprint spacing from the live KiCad board when open, otherwise the saved file. `mode: "anchor"` (default) preserves placement-origin distance and its deprecated `distance_mm` alias. `mode: "courtyard"` measures transformed authored-courtyard bbox edge distance, reports overlap, and refuses absent/unreadable courtyards or opposite-side comparisons. Neither mode measures copper clearance; use `run_drc` for that. |
| `check_net_pieces` | Count missing connections per net without KiCad DRC's ceiling of 499, list the pieces of each net, where a supply in pieces comes closest, loose copper, and overlapping zones of equal priority. `without_fills_on` shows what holds without a layer's pours. Read-only. |

---

## Configuration

### `config` · 7 tools
**Purpose:** User preferences, project rules, design rules, fab constraints. **Call `load_user_config` at session start.**
**Source:** [`crates/konnect-core/src/tools/config.rs`](crates/konnect-core/src/tools/config.rs)

| Tool | Description |
|------|-------------|
| `load_user_config` | Load the user's global Konnect preferences (manufacturers, fab constraints, default passives, design rules). Call at session start. `source` says file or defaults; a file that exists but cannot be parsed or read is refused (`invalid_configuration`), never replaced by defaults. |
| `save_user_config` | Update a user preference using dot-notation, e.g. `fab_constraints.fab_house`. Keeps every other key, reports the file as read back, and refuses to write over a file it could not read. |
| `load_project_config` | Load project-specific config from `<project_dir>/.konnect/project.json`. Project overrides user. `source` says file or defaults; an unusable file is refused. |
| `save_project_config` | Save a project-specific rule or override (same dot-notation and the same refusals as `save_user_config`). |
| `get_effective_config` | Return the merged config (user defaults + project overrides) with `sources` for each half. The config Claude should use for design decisions; refuses rather than merge defaults in place of a file that cannot be used. |
| `add_design_rule` | Add a natural-language design rule Claude should follow. Examples: "Always use 100nF X7R for MCU decoupling within 3mm of power pin". |
| `list_design_rules` | List all active design rules (user-level + project-level). |

---

## Design Review

### `design_review` · 7 tools
**Purpose:** AI-powered design audits: decoupling, connections, power rails, DFM, BOM health.
**Source:** [`crates/konnect-core/src/tools/design_review.rs`](crates/konnect-core/src/tools/design_review.rs)

| Tool | Description |
|------|-------------|
| `audit_decoupling` | Audit schematic connectivity between IC power nets and decoupling capacitors; does not measure PCB placement distance. Defaults to one file; `schematic_scope: hierarchy` covers every reachable sheet instance. |
| `audit_connections` | Check for common connection mistakes: missing pull-ups on I2C/reset, missing series resistors on LEDs, floating inputs, shorted outputs. Defaults to one file; `schematic_scope: hierarchy` covers every reachable sheet instance. |
| `audit_power_rails` | Check power rail integrity: missing bulk capacitance, no test points, missing regulator output caps. Defaults to one file; `schematic_scope: hierarchy` covers every reachable sheet instance. |
| `audit_manufacturing` | DFM checks for the configured fab house: component spacing, silkscreen overlap, via-in-pad, acid traps, board-outline issues. |
| `run_design_review` | Run all available audit checks across every reachable schematic sheet and produce a consolidated report with status, coverage, and diagnostics. Returns `INCOMPLETE` rather than approval when coverage is partial or failed. |
| `check_bom_health` | Analyze the BOM for supply-chain risks: parts with no MPN, lifecycle warnings, low stock, unavailable from preferred distributors. Defaults to one file; `schematic_scope: hierarchy` covers every reachable sheet instance. |
| `check_netlist_rules` | Check the netlist against rules from the datasheets (inline or a JSON file): pin supplies, joined pins, parts between two nets, nets for certain parts only, capacitance per rail, pull resistors against reset states. Lists every rail's nominal capacitance. Read-only. |

---

## Templates

### `templates` · 4 tools
**Purpose:** Reference circuit library — USB-C, LDO, buck converter, STM32, I2C, LED — verified component values.
**Source:** [`crates/konnect-core/src/tools/templates.rs`](crates/konnect-core/src/tools/templates.rs)

| Tool | Description |
|------|-------------|
| `search_templates` | Search the reference circuit template library. Returns matches for common subcircuits; templates have verified component values. |
| `get_template` | Get full details for a template: components, connections, design notes. Use the template ID from `search_templates`. |
| `apply_template` | Instantiate a template into the current schematic. Places all components in a column; it does **not** draw wires. Returns the template's connections rewritten to the placed references, to wire with `connect_to_net` / `connect_pins`; `net_mappings` renames template nets in that list. |
| `list_template_categories` | List all available template categories and the number of templates in each. |

**Built-in templates** (loaded by `load_all_templates` in `templates.rs`):
`usb_c_5v_sink`, `ldo_3v3`, `stm32_minimal`, `i2c_pullups`, `led_indicator`, `buck_converter`.

---

## Manufacturing

### `manufacturing` · 3 tools
**Purpose:** Design-to-fab pipeline: export Gerber+BOM+positions package, validate for fab house, estimate cost.
**Source:** [`crates/konnect-core/src/tools/manufacturing.rs`](crates/konnect-core/src/tools/manufacturing.rs)

| Tool | Description |
|------|-------------|
| `export_manufacturing_package` | Generate Gerbers, drill, fab-house BOM, and pick-and-place. JLCPCB assembly requires the exact board open with IPC enabled: native pad-box midpoints and board exports share a stable live snapshot, then versioned CPL corrections apply. Geometry and correction evidence remain separate; Component Placements preview is required. For JLCPCB the BOM defaults to JLCPCB's columns (Comment, Designator, Footprint, LCSC Part #) grouped by LCSC number; any row without a valid LCSC number makes the package incomplete unless its references are in `allow_unsourced`; the Gerbers and drills are also zipped for upload. Footprints excluded from the BOM (fiducials) are left out of the JLCPCB CPL. |
| `validate_for_manufacturing` | Board pre-flight before ordering: checks outline, design rules, footprints, routing evidence, and complete DRC results. |
| `estimate_cost` | Estimate total manufacturing cost from board dimensions, layers, and footprint count, with an itemized breakdown. |

---

## Appendix: Structural observations

### Is the structure intelligent?

**Yes — the split holds up.** A few observations worth tracking as the tool surface grows:

1. **Categories mirror the KiCAD editor boundaries** — Schematic (`sch_*`), PCB (`pcb_*`), plus library/integration/verification/review/templates/manufacturing as cross-cutting concerns. A new tool's home is usually obvious.

2. **Batch tools are split across two places**:
   - `sch_batch` holds top-level batch primitives (`batch_connect_to_net`, `batch_delete`, `bulk_move_schematic_components`, etc.) plus validation
   - `sch_wiring` / `sch_components` also contain `batch_*` tools (`batch_add_wire`, `batch_delete_no_connect`, `batch_rotate_labels`, `batch_get_schematic_pin_locations`, `batch_delete_schematic_components`, `batch_edit_schematic_components`)
   The split is defensible (tight-scope batches live with their domain; cross-domain batches live in `sch_batch`) but worth a one-paragraph convention note in DEV.md so future additions land consistently.

3. **Cross-toolset cleanups** (historical notes):
   - `search_footprints` and `get_symbol_info` were originally in `verification`; moved to `library` where they belong semantically. Users who were loading `verification` for these will be auto-redirected by the smart "tool not loaded" error.
   - `get_drc_violations` (`pcb_export`) and `run_drc` (`verification`) run the same kicad-cli check. Their tool descriptions now cross-reference each other and steer the LLM toward `run_drc` for interactive use (cleaner summary with error/warning counts) and `get_drc_violations` for bundling into a build package.
     Both go through `tools::drc` for explicit `sync_live_board` / `refill_zones` ordering and source evidence, then `cli::run_drc` for parsing and item ownership. See [DRC synchronization](docs/DRC_SYNCHRONIZATION.md). Default calls remain saved-file checks; standalone refill waits for completion but does not save.

### Implementation notes

- The `tool!(name, description, input_schema, handler)` macro lives in `crates/konnect-core/src/tools/mod.rs` and produces a `ToolDef` inserted into each toolset's `tools()` vec.
- Dispatch: `router::registry::tools_for(name)` maps each toolset string to its `tools::<mod>::tools()` vec; `handler.rs` looks up `tools/call` in the currently-loaded toolsets. If the tool exists but its toolset isn't loaded, the error names the owning toolset for single-hop recovery (`router::ToolRouter::find_toolset_for_tool`).
- Some schematic handlers are mid-migration from raw `konnect-sexp` to the typed `konnect-schematic-editor` model (Phase 2 Waves 1–4). Tool names and semantics are unchanged; only the internal implementation is in flux.

### Regenerating this doc

The tool list is extracted mechanically from the `tool!(...)` invocations in `crates/konnect-core/src/tools/*.rs`. To regenerate after adding tools, re-run the same extraction and re-verify counts against `registry.rs::ALL_TOOLSETS` — the row count in each table here must equal each toolset's `tool_count`.
