<a name="top"></a>

<div align="center">

<img src="resources/images/KiCAD-MCP-Server-rust.svg" alt="KiCAD-MCP-Server Logo" height="240" />


# Konnect — HaringIbon fork

</div>

This is a fork of [mixelpixx/Konnect](https://github.com/mixelpixx/Konnect), based on its
final `main` (`676efce`, v0.13.0 plus 62 commits). The original repository is archived
and no longer developed. This fork carries the code on under the same AGPL-3.0 license.

**Modified version.** This is a modified version of mixelpixx/Konnect `676efce`
(2026-11-01). It has been changed since November 2026; every change is listed, with
its date, in [FORK_CHANGES.md](FORK_CHANGES.md).

## Why this fork exists

Konnect lets an AI assistant work a KiCad project directly. This fork exists to make
that safe and dependable enough to take a real board from schematic to a JLCPCB order,
with the AI driving the work. Three rules guide every change:

- **A write never loses or corrupts a design.** Every file write is checked against what
  was read, and every live edit reports truthfully whether KiCad took it.
- **A check never says "pass" when the thing is not true.** Checks answer pass, fail or
  *unverified*, and say what they could not check.
- **A tool may remove computation, never choice.** Tools do the repeated geometry and
  bookkeeping. Design, layout and trade-off decisions stay with the AI (or you): a tool
  either applies a sourced rule and reports it with an override, or returns the options
  with numbers.

## What this fork changes and adds

The fork serves **265 tools** (upstream: 228). All upstream tools are kept, and 37 are new.
Every change is listed, with its tests and review, in [FORK_CHANGES.md](FORK_CHANGES.md).
Changed reply shapes are listed in [docs/API_MIGRATIONS.md](docs/API_MIGRATIONS.md).

- **Safe writes**
  - File writes are revision-checked: a file changed since it was read is not overwritten
    (`conflict`). Writes are atomic, follow symlinks to the real file, and respect KiCad's
    project lock files.
  - `rename_project` commits as one journaled transaction and rolls back on conflict.
  - Live writers report a typed commit outcome (`committed`, `not_committed` or
    `unknown`), so a caller can tell a refused change from one that failed after KiCad
    took it, and does not repeat a change that was already made.
  - A panic in a tool no longer ends the server, and calculator and pin-swap inputs that
    used to hang it no longer do.
  - `checkpoint_board`, `restore_checkpoint` and `diff_board` take, restore and compare
    board snapshots.
  - `set_board_stackup` writes a fabricator's stackup into a board that is closed in
    KiCad, once KiCad has loaded the result. The original project chose not to write
    stackups; this fork does, with a checkpoint and a dry run by default.
- **Design intent** (`set_design_intent`, `get_design_intent`, `apply_design_intent`,
  `check_design_intent`, `engineering_calc`)
  - A per-board intent file records what the design needs: net classes, impedance-
    controlled pairs, length and skew limits, decoupling, net ties, planes and their
    connections.
  - `check_design_intent` checks the board against it: pairs over their plane, skew on
    fully routed nets only, pour connections measured through the copper fill, tie paths
    against their pF/nH budgets.
  - An invalid intent file makes the tools that read it refuse instead of using an empty
    intent.
- **Libraries and schematics**
  - `check_symbol_pins` compares a symbol with a pin table and with its footprint's pads.
  - `create_footprint` builds ball grids from rows, columns and pitch, and draws the
    courtyard round a body that reaches past its pads.
  - `batch_connect_to_net` wires many nets, up to a whole sheet, in one call.
  - `check_netlist_rules` checks the netlist against rules from the datasheets: pin supplies,
    required parts, capacitance per rail, and pull resistors against a chip's own pulls.
  - `check_net_pieces` counts missing connections without KiCad's ceiling of 499 and shows
    where a broken supply area comes closest. `list_far_parts` lists small parts far from
    the pin they serve.
- **Routing toolflow**
  - Hand-routing tools: `route_path`, `fanout_to_plane` (low-inductance fan-out to planes),
    `plan_tie_placement`, `rip_up_nets`, `tidy_routes`, `delete_vias`, `lock_routing`.
  - `tune_track_length` lengthens a net with a meander, to a length or to match another
    net, where KiCad's DRC and the design intent accept it. One net at a time: it does
    not tune a pair as a coupled whole.
  - The routing gates also catch shorts KiCad's own DRC does not report: new copper that
    touches a via or stub of another net not yet joined to a pad.
  - Freerouting chain: KiCad's own Specctra export (rotated pads, keep-outs, 4-layer boards
    with inner planes), grouped autoroute jobs, per-net import, seeded job order, and a
    `check_routability` pre-check that says what blocks a net before a long run.
  - `check_freerouting` says available only when routing can start, and names the Java
    release Freerouting needs when the one found is too old (`java_path` in the configuration file selects another).
  - Pad geometry follows KiCad: shape offsets and trapezoid pads.
- **Reproducible rebuilds:** `save_route_lock` records the accepted copper, and
  `replay_route_lock` replays it on a clean rebuild, so a rebuild gives identical copper.
- **Pin swaps:** `suggest_pin_swaps` and `apply_pin_swaps` work from peripheral and
  function groups, and list what they did not check.
- **Placement**
  - Placed footprints keep the library's pad-level settings (mask and paste margins,
    clearances, pad properties), footprint zones and keep-outs.
  - New: `add_keepout_area`, `delete_zones`, `set_footprint_text`.
- **Schematic-to-board sync**
  - `update_pcb_from_schematic` handles pad-net changes with zones present, keeps
    footprint zones, and copies LCSC/MPN fields and the DNP and exclude flags as KiCad
    does.
  - The plan shows every attribute change before it is applied.
  - New: `set_symbol_flags` sets a symbol's DNP / exclude-from-BOM / exclude-from-position
    flags.
  - New: `set_footprint_attributes` marks board-only footprints (fiducials, holes) "not in
    schematic" and sets their exclude flags.
- **Manufacturing (JLCPCB, and PCBWay design rules)**
  - `apply_fab_rules` writes JLCPCB's limits as design rules, without switching off
    net-class clearances. With `fab: "pcbway"` it writes the few limits PCBWay publishes
    for its standard process and lists the rest as not covered.
  - `assign_lcsc_parts` checks LCSC numbers against part and package, with explicit
    confirmations where it cannot compare.
  - `export_manufacturing_package` is tied to two DRC runs (refilled and as saved), fill
    freshness and the board's hash, and says plainly when a package is not complete.
- **Truthful renders:** `check_model_fit` and `fetch_lcsc_model` check and fetch the
  part's own 3D model; `render_board_png` (with overlay) and `render_board_3d` render
  the board as it will be built.
- **How changes are made:** every round is reviewed independently, mutation-tested and
  checked live against KiCad 10.0.8 before it is merged.

## Using this fork

- **Build from source** (see [Build from source](#build-from-source) below). This fork
  has no release packages; the release and plugin-manager downloads mentioned below are
  the original project's and do not contain these changes.
- **Tested on:** Linux with KiCad 10.0.8 (including headless pcbnew under Xvfb), and macOS
  on Apple Silicon with KiCad 10.0.9 (unit tests and most `kicad-cli` tests; of the edits
  to a board open in KiCad, only `tune_track_length` was tried there). Windows is untested
  for the fork's changes.
- **Branches:**
  - `main`: reviewed and fully tested.
  - `dev`: integration; finished work is merged here, tested, then merged into `main`.
  - `upstream-main`: tracks the original repository.
- **Support links** further down (Discord, issues, roadmap) belong to the original
  project; this fork's issues are on its own GitHub page.
- **Licensing:** the fork's changes are under the AGPL-3.0. The commercial-license offer
  in the License section is the original authors' and does not cover this fork's
  changes.

---

**AI-assisted PCB design for KiCAD 10.** Konnect is a native KiCAD plugin — a single
Rust binary — that lets Claude and other AI assistants design schematics and PCBs
through the [Model Context Protocol](https://modelcontextprotocol.io) (MCP).

**265 tools across 22 on-demand toolsets.** Schematic capture, PCB layout and
routing, ERC/DRC, design-review audits, JLCPCB part search, reference
circuits, and a full manufacturing export pipeline — with bundled skills and agents
that teach Claude KiCAD conventions out of the box.


## Why Konnect exists

Konnect is the successor to [KiCAD-MCP-Server](https://github.com/mixelpixx/KiCAD-MCP-Server),
a Python/TypeScript project that proved AI-driven PCB design works — and, in the
process, showed exactly where that architecture runs out of road. Konnect was built
to fix those specific problems:

**The call path was too long.** In the original server, a single tool call travels
through TypeScript, schema validation, a spawned Python subprocess, JSON over
stdin/stdout, a command router, and finally SWIG-generated C++ proxy objects before
anything touches your board. That's four language and serialization boundaries, each
with its own failure modes — subprocess lifecycle management, stdout parsing that
filters out warnings KiCAD leaks into the stream, chunked-JSON reassembly. In
Konnect, a tool call is a function call. One process, one language, no plumbing.

**The dependency surface was enormous.** Running the original means carrying Node.js
and its npm tree, Python and its pip packages, wxPython, kicad-skip, and KiCAD's
SWIG bindings — two package ecosystems plus a binding layer, every one of them a
moving target that can break an install. Konnect is a single static binary —
20–25 MB depending on platform, a ~9 MB download. There is nothing to install
alongside it and nothing to version-match.

**SWIG is a dead end.** The original's PCB backend depends on KiCAD's SWIG Python
bindings, which KiCAD is deprecating in favor of its IPC API. SWIG also carried
real operational scars: a zone-fill call that can segfault the backend, proxy-object
comparison bugs, and a fallback path that can silently swap backends mid-session.
Konnect talks to KiCAD 10 through the official IPC API (protobuf over NNG) — the
interface KiCAD is investing in — with real-time board edits that integrate with
KiCAD's own undo/redo.

**Schematic edits should not corrupt files.** Konnect edits `.kicad_sch` files
through its own S-expression engine with atomic writes (write, fsync, rename), UUID
preservation, and round-trip tests — no third-party schematic library with known
gaps, no text-manipulation workarounds.

**Context economy is a feature.** Exposing all 265 tools to an LLM costs roughly 23K
tokens of context on every listing. Konnect's router loads a starter kit (~2K
tokens) and lets the model pull in toolsets on demand — plus built-in observability
(`get_recent_calls`, `server_stats`, JSONL call logs) so the model can diagnose its
own tool failures.

The result is smaller, faster to install, aligned with where KiCAD is going, and
built for production use rather than experimentation. The original project remains
open, maintained, and useful — see [the comparison below](#relationship-to-kicad-mcp-server).

## What it does

Instead of describing changes and applying them by hand, the AI works your project
directly:

- **Place and wire schematic components** — add resistors, ICs, connectors; wire them
  together by pin name
- **Lay out the PCB** — place, move, rotate, and route footprints in real time via
  KiCAD's IPC API, with full undo/redo integration
- **Run design checks** — ERC, DRC, connectivity validation, decoupling audits,
  power-rail review, BOM health checks
- **Export production files** — Gerbers, drill, BOM, pick-and-place, 3D models, PDF
- **Search JLCPCB parts** — find in-stock components in a local JLCPCB catalog (about 840,000 parts in December 2026) and
  suggest alternatives
- **Start from reference circuits** — USB-C, LDO, buck converter, STM32, I2C, LED
  templates with verified component values
- **Watch it happen** — a live schematic viewer auto-refreshes as the AI edits

The full tool catalog is documented in [tool-directory.md](tool-directory.md).

## How it works

| Layer | Mechanism |
|-------|-----------|
| Schematic editing | Direct `.kicad_sch` S-expression editing with atomic writes (no KiCAD required) |
| PCB editing | KiCad 10 IPC API (NNG + protobuf) — real-time and undo-aware; single-footprint placement has a safe headless fallback |
| Specctra routing | Revision-bound Rust DSN export, local Freerouting MCP routing, and strict one-transaction SES import; an authenticated KiCad 10 native-export bridge is explicit opt-in |
| Exports & checks | `kicad-cli` subprocess (Gerber, PDF, ERC, DRC, …) |
| Transport | MCP JSON-RPC over stdio (default), or Streamable HTTP (`transport = "http"` / `"both"`) |

Explore the request path and safety boundaries in the
[interactive architecture diagrams](docs/ARCHITECTURE_DIAGRAMS.md). They are
published from a standalone documentation repository and add no dependencies to
Konnect.

## Installation

### From the KiCAD Plugin Manager (recommended)

1. Download the package for your OS from [Releases](https://github.com/mixelpixx/Konnect/releases):
   `konnect-pcm-v<version>-windows.zip`, `-macos.zip`, or `-linux.zip`. Each
   bundles that platform's server binary — the macOS package is a universal
   build, so one download covers Apple Silicon and Intel. (The `konnect-pcm-*`
   assets are the KiCAD plugin packages; the other archives are standalone
   server binaries.)
2. Open KiCAD 10 → **Plugin and Content Manager**
3. Click **Install from File** and select the zip
4. Restart KiCAD

Verify: open the **PCB Editor** → **Tools → External Plugins** → you should see
**Konnect**.

For KiCad 10, the Konnect settings dialog also offers an optional **native
Specctra bridge**. When enabled, `export_specctra_dsn` can ask the active PCB
Editor to generate its native DSN while Konnect still binds the export to the
exact IPC snapshot and creates the strict reverse manifest used during SES
import. The bridge is local-only, authenticated, disabled by default, and not
the KiCad 11 integration path. Konnect uses its Rust exporter by default;
`native_bridge_mode: "prefer"` enables fallback to Rust when the bridge is
unavailable, while `"require"` refuses instead.

For end-to-end autorouting, run `check_freerouting`, then
`export_specctra_dsn` → `route_specctra_dsn` →
`plan_specctra_ses_import` / `apply_specctra_ses`. Readiness reports engine
discovery, native-MCP compatibility, and complete bridge availability
separately. The owned Java child is loopback-only and is reaped on success,
failure, timeout, or cancellation. The first supported profile preserves fixed
straight tracks and through vias; unlocked routing, arcs, zones, and unsupported
geometry are rejected before mutation.

### Build from source

```bash
# protoc is required (protobuf code generation), and cmake (the nng crate
# compiles the NNG C library with it).
# Windows: choco install protoc cmake
# macOS:   brew install protobuf cmake
# Linux:   apt install protobuf-compiler cmake
cargo build --release -p konnect
```

### Install guidance for your AI client

Konnect bundles shared KiCad skills for Claude and Codex. Select the client when
installing, checking, or removing that guidance:

```bash
# Existing behavior remains the default: Claude skills, agents, and hooks
konnect init

# Codex installs only the shared skills under ~/.agents/skills
konnect init --client codex
konnect status --client codex
konnect uninstall --client codex
```

MCP server startup never installs or restores guidance. Run `konnect init`
explicitly when you want those files installed; after `konnect uninstall`,
starting the server leaves them removed.

Guidance written by an older `konnect init` is not updated by upgrading the
binary. `konnect status` compares every installed skill, agent, and hook with
the bundle in the binary you run and marks each `current`, `different`, or
`missing`. The server makes the same check once for each installed version:
the first start after `konnect init` compares the files, records
the result in `~/.konnect`, and adds a one-line notice to its `initialize`
instructions if guidance is out of sync. Later starts reuse that record, so
guidance you chose to keep is not reported again. `get_installation_info`
shows the result. Re-run `konnect init` to update it.
It overwrites differing files, so keep a copy of any file you edited. `--client` remains accepted in server
commands for compatibility. For example, register a standalone binary with the
Codex CLI using:

```bash
codex mcp add konnect -- /path/to/konnect --client codex
```

Claude remains the default when `--client` is omitted. The installer tracks the
two clients independently, and a Codex install does not create or modify
`~/.claude`.

`--help` on any subcommand prints that subcommand's usage and writes nothing —
`konnect init --help` describes the installer rather than running it. An
argument Konnect does not recognise is an error rather than being ignored, so a
typo such as `--cleint codex` stops instead of quietly installing for the
default client.

To verify which Konnect process an MCP client is actually using, call the
always-visible `get_installation_info` tool. It reports the serving build,
executable path, verified installation source when one can be proven, KiCad
CLI and IPC detection, and restart guidance. A missing build commit or an
`unknown` installation source means the available evidence was insufficient;
it is not silently guessed from a directory name.

### macOS

The [Releases](https://github.com/mixelpixx/Konnect/releases) page ships
standalone server binaries for both Apple Silicon (`aarch64-apple-darwin`) and
Intel (`x86_64-apple-darwin`). They are not yet code-signed, so if you download
one through a browser, clear the quarantine flag before first launch:

```bash
tar xzf konnect-v*-aarch64-apple-darwin.tar.gz
xattr -d com.apple.quarantine ./konnect   # only needed for browser downloads
./konnect --help
```

Or build from source as above (verified on Apple Silicon; the same
`target/release/konnect` binary is the MCP server).

Konnect finds KiCad in `/Applications` or `~/Applications`, and its API socket,
without a configuration file. Enable the API in KiCad first: Preferences →
Plugins → "Enable KiCad API". For another KiCad, or a Java other than the first
on `PATH`, set them in `~/Library/Application Support/konnect/config.toml`:

```toml
kicad_cli = "/path/to/KiCad.app/Contents/MacOS/kicad-cli"
kicad_binary = "/path/to/KiCad.app/Contents/MacOS/kicad"
# Freerouting 2.3.0 needs Java 25 or later
java_path = "/opt/homebrew/opt/openjdk/bin/java"
```

Claude Desktop's config lives at
`~/Library/Application Support/Claude/claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "konnect": {
      "command": "/path/to/konnect"
    }
  }
}
```

For Claude Code, put the same snippet in a `.mcp.json` in your project root.

The macOS PCM package (`konnect-pcm-v<version>-macos.zip`) bundles a universal
server binary, so one download covers Apple Silicon and Intel. The schematic
viewer compiles and launches on macOS (Tauri 2 uses the system WKWebView —
WebView2 is only a Windows requirement) but hasn't had the same mileage as
the Windows build yet.

## Setup with Claude Desktop

After a PCM install, the server binary lives in your KiCAD documents folder:

```
C:\Users\<YOU>\Documents\KiCad\10.0\3rdparty\plugins\com_github_mixelpixx_konnect\bin\konnect.exe
```

Edit `%APPDATA%\Claude\claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "konnect": {
      "command": "C:\\Users\\<YOU>\\Documents\\KiCad\\10.0\\3rdparty\\plugins\\com_github_mixelpixx_konnect\\bin\\konnect.exe"
    }
  }
}
```

Restart Claude Desktop and the Konnect tools appear. For Claude Code, drop the same
snippet into a `.mcp.json` in your project root (see [examples/](examples/)).

## Schematic viewer

A standalone viewer that auto-refreshes as the schematic file changes:

```bash
schematic-viewer.exe path\to\your\root_schematic.kicad_sch
```

Point it at the root sheet of a hierarchical design and every sub-sheet is rendered
too, with a depth-indented sheet selector in the toolbar. Edits saved from KiCAD (or
made by the AI through the schematic tools) re-render only the sheets that changed
and refresh the view live — rendering runs against temp-folder snapshots, so the
viewer never blocks KiCAD from saving. Pan with click-drag, zoom with the wheel,
`0` to fit, `R` to refresh, drag-and-drop to open a different file. Also launchable
by the AI via the `open_schematic_viewer` tool.

Needs the WebView2 runtime (pre-installed on Windows 10/11) and a KiCAD install for
`kicad-cli` (auto-discovered, or pass `--kicad-cli <path>`). Built separately from
the main workspace — see [DEV.md](DEV.md) for build steps.

## Requirements

- KiCAD 10 (Windows is the most-tested platform; macOS works from the release
  binaries or a source build — see the [macOS section](#macos) above. Linux
  compiles and passes tests in CI but hasn't had per-platform QA yet; both are
  tracked on the [roadmap](ROADMAP.md))
- `kicad-cli` (ships with KiCAD — used for exports, ERC, DRC)
- For most PCB tools: KiCAD running with the target board open (IPC API).
  `place_component`, `move_component`, `rotate_component`, and (on KiCAD
  10.0.6+) `flip_component` can safely fall back to a closed board file when
  IPC is unreachable. An older reachable KiCAD makes `flip_component` fail
  closed with `unsupported_capability`; it never edits the file underneath a
  live editor that cannot perform the native flip.

## License: free for the little guys

Konnect is licensed under the **[GNU AGPL-3.0](LICENSE)**.

If you're a hobbyist, student, freelancer, or open-source project: **use it freely,
no strings attached.** Design boards, ship them, sell them.

If you're a business: the AGPL requires that anything you build on or around Konnect —
including software provided over a network — be open-sourced under the same license.
If that doesn't work for you, **commercial licenses are available**: see
[COMMERCIAL.md](COMMERCIAL.md).

## Relationship to KiCAD-MCP-Server

The original [Python/TypeScript project](https://github.com/mixelpixx/KiCAD-MCP-Server)
remains fully open (MIT) and maintained. Konnect is where new development happens —
the architecture it proved, rebuilt for production:

| | KiCAD-MCP-Server | Konnect |
|---|---|---|
| Runtime | Node.js + Python + SWIG bindings | Single static binary (20–25 MB) |
| Tool call path | TS → subprocess → Python → SWIG C++ | Direct function call |
| PCB backend | SWIG (deprecated by KiCAD) + experimental IPC | KiCAD 10 IPC API |
| Schematic backend | kicad-skip + custom loaders | Native S-expression engine, atomic writes |
| Context cost | Router pattern | Load/unload toolsets + observability |
| Skills / agents | — | 6 skills + 2 agents bundled |
| License | MIT | AGPL-3.0 + commercial |

## Troubleshooting

**Plugin doesn't appear in KiCAD** — install via the Plugin and Content Manager (not
manual copy), then restart KiCAD.

**PCB tools return "KiCAD must be running with the board loaded"** — open KiCAD
with that board first; most PCB tools talk to the running PCB editor. Only an
unreachable KiCAD produces that message: if KiCAD is running and the tool
refuses anyway, the error is the tool's own reason for refusing.
`place_component`, `move_component`, `rotate_component`, and (on KiCAD
10.0.6+) `flip_component` can fall back to a closed board file when no KiCAD
process is reachable. An older, reachable KiCAD makes `flip_component` refuse
rather than silently editing the file underneath it.

See [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md) for socket setup, tools
that don't appear after `load_toolset`, and transaction recovery.

**"kicad-cli not found"** — common install paths are auto-detected; set the path
explicitly in the plugin settings dialog, in a `settings.json` beside the binary,
or in a `konnect.toml` in the working directory. (A file under any other name
works only when passed with `--config`.)

## Support

- Community Discord: [join the Konnect community](https://discord.gg/NVp9RGMmDu)
  for installation help, AI-client setup, design-workflow discussion,
  contributor coordination, and live project-status updates
- Issues & feature requests: [GitHub Issues](https://github.com/mixelpixx/Konnect/issues)
- Roadmap: [ROADMAP.md](ROADMAP.md)
- Contributing: [CONTRIBUTING.md](CONTRIBUTING.md)
