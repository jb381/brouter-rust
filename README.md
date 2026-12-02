# BRouter Rust

An idiomatic, zero-`unsafe` Rust port of [`abrensch/brouter`](https://github.com/abrensch/brouter) featuring binary `.rd5` / `lookups.dat` / `.brf` parity, an Axum HTTP server & unified CLI, a pure-Rust OSM `.pbf` + DEM segment compiler, and a Leptos CSR WASM + Leaflet web UI.

## Highlights

- **Zero `unsafe` across the entire codebase** (`unsafe_code = "forbid"` in every crate).
- **Drop-in `.rd5` & `.brf` compatibility**: reads official `brouter.de` 5°×5° `.rd5` segment files and upstream `profiles2/` `.brf` routing profiles directly.
- **Fast 2-pass guided A\* engine**: supports `StdModel`, `KinematicModel` / `KinematicNoCostModel`, turn restrictions, no-go circles/polylines/polygons, alternative routes (`0..=3`), elevation/info/roundtrip engine modes, voice hints, and GPX / GeoJSON / KML / CSV export.
- **Built-in Axum HTTP server**: upstream-compatible `/brouter` and `/brouter/profile` endpoints, bounded worker concurrency, request timeouts, client-disconnect cancellation, and metadata-validated cross-request `.rd5` header caching with automatic hot-reload.
- **Built-in Interactive Web UI (Leptos WASM + Leaflet)**:
  - Slope-colored routes with white map casing + classic blue toggle
  - Interactive elevation profile with hover-marker sync and click-to-pan
  - Address & coordinate search (OSM Photon + Nominatim fallback + offline `lat, lon`)
  - Shareable URL hash permalinks (`#map=...&lonlats=...&nogos=...&profile=...`)
  - Click-on-route via-point insertion, 50-step Undo/Redo (`Ctrl+Z` / `Ctrl+Shift+Z`), and `AbortController` request cancellation
  - Drag-and-drop GPX reference track overlay + waypoint sampling
  - Live `.brf` profile editor & dynamic `%param%` overrides
  - Self-hosted Leaflet 1.9.4 assets and inline SVG icons (works cleanly on LAN without external JS/CSS CDNs)

## Workspace Layout

| Crate | Responsibility | `wasm32` |
|---|---|---|
| [`brouter-util`](crates/brouter-util) | Bit/byte/varint/diff/mix coders, BRouter CRC32, CheapRuler/CheapAngleMeter, median filter | Yes |
| [`brouter-codec`](crates/brouter-codec) | `StatCoder`, `NoisyDiffCoder`, `TagValueCoder`, 3-pass `MicroCache2` codec | Yes |
| [`brouter-expressions`](crates/brouter-expressions) | `lookups.dat` v11 parser & tag codec, `.brf` AST compiler, constant optimizer, `%param%` metadata | Yes |
| [`brouter-mapaccess`](crates/brouter-mapaccess) | `.rd5` reader/writer, cross-request header cache, arena-backed `GraphArena` & `NodesCache`, waypoint snapping, turn restrictions, `.df5` diff/patch | Yes |
| [`brouter-core`](crates/brouter-core) | 2-pass guided A\*, `StdModel` & `KinematicModel`, no-go geometry, voice hints, roundtrips, GPX/GeoJSON/KML/CSV formatters | Yes |
| [`brouter-map-creator`](crates/brouter-map-creator) | Pure-Rust OSM `.pbf` + DEM (`.bef`/`.hgt`) → 5°×5° `.rd5` segment compiler | Native |
| [`brouter-mcp`](crates/brouter-mcp) | Model Context Protocol (MCP) server built on `rmcp` (tools + resources for AI trip planning) | Native |
| [`brouter-server`](crates/brouter-server) | Axum HTTP server (`/brouter`, `/brouter/profile`, `/api/*`, OpenAPI 3.1, static UI) & unified `brouter` CLI | Native |
| [`brouter-ui`](crates/brouter-ui) | Leptos 0.7 CSR WASM + Leaflet web UI (excluded from native workspace; built with `trunk`) | WASM |

## Prerequisites

- **Rust 1.89+** (Edition 2024)
- Optional (for building the Web UI):
  ```bash
  rustup target add wasm32-unknown-unknown
  cargo install trunk
  ```

## Quick Start

### 1. Build the server & CLI

```bash
cargo build --release -p brouter-server --bin brouter
```

### 2. Build the Leptos Web UI (optional)

```bash
cd crates/brouter-ui
trunk build --release
cd ../..
```

### 3. Get `.rd5` Routing Segments

Either download official prebuilt 5°×5° tiles from `brouter.de` (e.g., Germany: `E5_N50`, `E5_N45`, `E10_N50`, `E10_N45`):

```bash
mkdir -p segments
curl -fSL -o segments/E5_N50.rd5 https://brouter.de/brouter/segments4/E5_N50.rd5
./target/release/brouter check segments
```

Or compile your own directly from an OSM `.pbf` extract + DEM tiles (using the bundled Dreieich test fixture as an example):

```bash
./target/release/brouter build-segments \
  --pbf fixtures/map-creator/dreieich.pbf \
  --lookups fixtures/profiles2/lookups.dat \
  --filter-profile fixtures/profiles2/all.brf \
  --report-profile fixtures/profiles2/trekking.brf \
  --check-profile fixtures/profiles2/softaccess.brf \
  --elevation-dir fixtures/map-creator \
  --output ./segments
```

### 4. Start the HTTP Server + Web UI

```bash
./target/release/brouter serve \
  --segments ./segments \
  --profiles ./fixtures/profiles2 \
  --custom-profiles ./custom-profiles \
  --ui-dir ./crates/brouter-ui/dist \
  --bind 127.0.0.1:17777
```

Open **<http://127.0.0.1:17777/>** in your browser. Use `--bind 0.0.0.0:17777` to expose on your local network.

> **Hot-reloading segments:** Adding or atomically replacing `.rd5` files inside `--segments` is picked up automatically without restarting the server.

## CLI Reference

All operations are exposed via the single `brouter` binary (`./target/release/brouter --help`):

| Subcommand | Description |
|---|---|
| `serve` | Run the HTTP routing server (`--segments`, `--profiles`, `--custom-profiles`, `--ui-dir`, `--bind`, `--threads`, `--timeout-secs`, `--rfc-mime-type`) |
| `route` | Compute a single route on the CLI (`--segments`, `--profile`, `--lonlats`, `--format gpx\|geojson\|kml\|csv`, `--alternative-idx`, `--timode`, `--param key=val`, `-o`) |
| `check <path>` | Verify CRC32 checksums and container structure for a `.rd5` file or directory |
| `build-segments` | Compile an OSM `.pbf` + optional `.bef`/`.hgt` DEM tiles into `.rd5` segments |
| `diff <old> <new> <out.df5>` | Generate a `.df5` delta patch between two `.rd5` segment files |
| `patch <base> <patch.df5> <out.rd5>` | Apply a `.df5` delta patch to a base `.rd5` file |
| `mcp` | Run the Model Context Protocol (MCP) server over stdio (`--segments`, `--profiles`, `--custom-profiles`, `--ui-url`, `--threads`, `--timeout-secs`) |

Example CLI route:

```bash
./target/release/brouter route \
  --segments ./segments \
  --profile fixtures/profiles2/trekking.brf \
  --lonlats "8.720897,50.002515|8.723658,49.997510" \
  --format gpx
```

## HTTP API

| Method & Path | Description |
|---|---|
| `GET / POST / PUT /brouter` | Compute a route (`lonlats`, `profile`, `alternativeidx`, `format=gpx\|geojson\|kml\|csv`, `timode`, `nogos`, `polylines`, `polygons`, `pois`, `heading`, `engineMode`, `profile:<key>=<val>`) |
| `POST /brouter/profile` | Upload & validate a custom `.brf` profile; returns `{"profileid": "custom_..."}` |
| `POST /brouter/profile/{id}` | Update an existing custom profile |
| `GET /api/profiles` | List available profiles with parsed `%param%` UI metadata |
| `GET /api/profiles/{name}` | Fetch raw `.brf` source for a profile |
| `GET /api/segments` | List installed `.rd5` tiles with bounding boxes and file sizes |
| `GET /api/openapi.yaml` | OpenAPI 3.1 YAML specification (also checked in at [`docs/openapi.yaml`](docs/openapi.yaml)) |

Example query:

```bash
curl "http://127.0.0.1:17777/brouter?lonlats=8.720897,50.002515|8.723658,49.997510&profile=trekking&alternativeidx=0&format=geojson&timode=3"
```

## Model Context Protocol (MCP) Server

`brouter mcp` runs an `rmcp`-based MCP server over stdio (logging strictly to `stderr`), exposing 7 structured tools (`list_profiles`, `get_profile_source`, `list_segments`, `plan_route`, `plan_roundtrip`, `get_point_info`, `validate_profile`) and 3 resources (`brouter://profiles`, `brouter://segments`, `brouter://openapi`).

**Codex CLI:**

```bash
codex mcp add brouter -- \
  /path/to/brouter-rust/target/release/brouter mcp \
  --segments /path/to/brouter-rust/segments \
  --profiles /path/to/brouter-rust/fixtures/profiles2 \
  --custom-profiles /path/to/brouter-rust/custom-profiles \
  --ui-url http://127.0.0.1:17777
```

**`pi` coding agent:**

```bash
pi mcp add brouter -l --exposure direct -- \
  /path/to/brouter-rust/target/release/brouter mcp \
  --segments /path/to/brouter-rust/segments \
  --profiles /path/to/brouter-rust/fixtures/profiles2 \
  --custom-profiles /path/to/brouter-rust/custom-profiles \
  --ui-url http://127.0.0.1:17777
```

**Claude Desktop / Cursor / VS Code (`mcp.json`):**

```json
{
  "mcpServers": {
    "brouter": {
      "command": "/path/to/brouter-rust/target/release/brouter",
      "args": [
        "mcp",
        "--segments", "/path/to/brouter-rust/segments",
        "--profiles", "/path/to/brouter-rust/fixtures/profiles2",
        "--custom-profiles", "/path/to/brouter-rust/custom-profiles",
        "--ui-url", "http://127.0.0.1:17777"
      ]
    }
  }
}
```

When `--ui-url` is set, route and roundtrip responses include clickable `ui_permalink` URLs that reopen the computed route directly in the interactive web UI. See [`docs/mcp.md`](docs/mcp.md) for the full tool/resource reference and MCP operational best practices.

## Development & Verification

```bash
cargo test --workspace
cargo test --manifest-path crates/brouter-ui/Cargo.toml
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --manifest-path crates/brouter-ui/Cargo.toml --target wasm32-unknown-unknown -- -D warnings
cargo check --target wasm32-unknown-unknown -p brouter-core
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for contributor guidelines and [CHANGELOG.md](CHANGELOG.md) for release notes.

## Attribution & License

- Licensed under the [MIT License](LICENSE), matching upstream [`abrensch/brouter`](https://github.com/abrensch/brouter).
- Routing data formats, profiles (`fixtures/profiles2`), and algorithms are ported from Arndt Brenschede and the BRouter contributors.
- Web UI bundles [Leaflet 1.9.4](crates/brouter-ui/vendor/leaflet/LICENSE) (BSD-2-Clause), displays map tiles from OpenStreetMap, CyclOSM, and OpenTopoMap, and optionally queries OSM Photon / Nominatim for address search.
