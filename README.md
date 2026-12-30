# [![BRouter.courses](crates/brouter-ui/assets/brouter-courses.svg)](https://brouter.courses/)

An idiomatic, zero-`unsafe` Rust port of [`abrensch/brouter`](https://github.com/abrensch/brouter) featuring binary `.rd5` / `lookups.dat` / `.brf` parity, an Axum HTTP server with embedded Streamable HTTP MCP & interactive OpenAPI docs, a pure-Rust OSM `.pbf` + DEM segment compiler, and a Leptos CSR WASM + Leaflet web UI with zero-server offline WASM routing.

## Highlights

- **Zero `unsafe` across the entire codebase** (`unsafe_code = "forbid"` in every crate).
- **Drop-in `.rd5` & `.brf` compatibility**: reads official `brouter.de` 5°×5° `.rd5` segment files and upstream `profiles2/` `.brf` routing profiles directly.
- **Fast 2-pass guided A\* engine**:
  - `StdModel`, `KinematicModel` / `KinematicNoCostModel`, turn restrictions, circular/polyline/polygon no-go zones (additive soft weights), alternative routes (`0..=3`), antimeridian-safe roundtrips, batched multi-point `GetElev`/`GetInfo`, voice hints, and GPX / GeoJSON / KML / CSV export.
  - Bounded cross-request **128 MiB cache of decoded 1/32° micro-tiles** + inode-validated `.rd5` header cache with automatic hot-reload.
- **Axum HTTP server + Embedded Streamable HTTP MCP + Interactive API Docs**:
  - Upstream-compatible `/brouter` (including `roundtripDistance`, `roundtripDirection`, `roundtripPoints`, `allowSameway`) and `/brouter/profile` endpoints.
  - Embedded **Streamable HTTP `/mcp`** sharing the segment cache and worker concurrency semaphore, protected by DNS-rebinding `Host` allowlist, strict browser `Origin` allowlist, scoped CORS, and optional Bearer token authentication (`--mcp-bearer-token` / `BROUTER_MCP_TOKEN`).
  - Self-contained offline-capable **Interactive API Explorer** at `GET /api/docs` backed by `GET /api/openapi.yaml` (OpenAPI 3.1).
  - Built-in **`.rd5` segment downloader** (`brouter download`) and optional `--auto-download` with atomic no-clobber installation, strict streaming CRC32 verification, and per-tile singleflight deduplication.
- **Built-in Interactive Web UI (Leptos WASM + Leaflet)**:
  - **Plan** a route, then use **Explore** to find places along it or check the weather. Choose a search distance from 100 m to 2 km.
  - In **Plan**, drag a waypoint's badge or coordinates to reorder stops, or use the up and down arrows. Tap the coordinates to center the map. Drag the pin on the map to change its location.
  - Open **Elevation** and drag across the graph with a mouse or finger to highlight that stretch on the map and see its length. Drag again to select a different stretch, or choose **Clear** or press **Esc** to remove the highlight.
  - **Classified climbs** appear in route order above the elevation graph. Select a climb or use the arrows to highlight its full length on the map and graph. Each card shows where it starts, its length, net rise and average grade. The bars under the graph match the category colours on the cards. Hover over the graph to identify a climb.
    - BRouter looks for sustained rises above a 2% baseline. It ends a climb at the best point above that baseline once the route loses 15 m relative to it. For example, 750 m of flat road separates climbs, while a brief dip can stay inside one climb. Missing elevations break a climb even where the graph draws a line through the gap. The detector skips an isolated spike or pit when both sides exceed 35% grade.
    - Categories follow [Strava’s published thresholds](https://support.strava.com/en-us/articles/15402015-how-does-strava-categorize-climbs). Length in metres × average grade in percent equals 100 × net rise in metres. Scores must exceed 8,000 for Cat 4, 16,000 for Cat 3, 32,000 for Cat 2, 64,000 for Cat 1 or 80,000 for HC. Detected boundaries can differ from named race climbs.
  - **[Vibepacking](fixtures/profiles2/vibepacking.brf)** favours compacted paths, fine gravel and forest tracks, with quiet paved roads between them. Under **More → Advanced profile**, set `gravel_intensity` to All-road, Balanced (default) or Max gravel. Enable `bikepacking_loaded` for gentler climbs with bags or `assume_wet_conditions` to avoid soft ground. Both settings work together and offline.
  - **Ride** locks route editing and shows a preview. Choose **Start GPS** to follow your position, estimate remaining distance and climbing, and see upcoming turns and stops from your place searches. Pan to inspect the map and tap the location button to resume following. **End ride** stops tracking and restores editing. GPS fixes stay out of shared links. Map tile requests still reflect the area you view.
  - **More** contains advanced profiles, offline routing and Parcours. Load `.rd5` files under **More → Offline routing**, with **Import** or by dropping them onto the map to calculate routes and download GPX, GeoJSON, KML or CSV files without a connection. Map pictures and place search still need one, and reloading the page removes the files.
  - **Export → Download GPX** includes pinned places in your GPX. On wide screens the bar below the map has the same download. Turn instructions are off by default because apps can treat them as extra course points. Check **Include turn instructions** to add them without changing directions in **Ride**.
  - Online and offline downloads use the same filename for a given route, such as `brouter-tretvieh-42.3km.gpx`. Alternatives add `-alt-1`, `-alt-2` or `-alt-3`. GPX variants add `-turns`, `-pins`, `-garmin`, `-komoot` or `-strava`. Race exports start with `brouter-race-` and individual legs include their number and endpoints.
  - **GPX with pins on route** downloads a file directly after you pin places in **Explore**. Each course point sits on the nearest part of the track. Its description preserves the original coordinates and straight-line distance to the place. This download omits turn cues and leaves the route unchanged.
  - **Export → Copy route link** copies a link to the plan. Pinned places and imported GPX tracks are not part of it.
  - **Export → Send to another app** downloads a GPX with pinned places and no turn cues, then opens Garmin Connect, komoot or Strava in a new tab. Select the file there to finish importing. The Garmin shortcut uses the same on-route pins as **GPX with pins on route**. Creating routes on Strava requires a subscription.
  - **Surface & Way-Type Breakdown Charts**: color-coded stacked horizontal bars for OSM `highway` and `surface` tags.
  - **No-Go Polygon Drawing & Roundtrip Loop Generator** directly on the map.
  - **Full URL Hash Permalink Parity**: encodes map view, waypoints (with `,d` direct beeline flags), circular & polygonal no-gos, active custom/built-in profile, `profile:<k>=<v>` overrides, and alternative index.
  - Slope-colored routes, address/coordinate search, click-on-route via-point insertion, 50-step Undo/Redo, `AbortController` cancellation, GPX overlay, live `.brf` editor, and self-hosted Leaflet 1.9.4 assets.
  - **Keyboard shortcuts**. With the map focused, press `/` to search, `F` to fit the route, the arrow keys to pan, or `+` and `-` to zoom. Use `Ctrl/⌘+Z` to undo a route edit and `Ctrl/⌘+Shift+Z` or `Ctrl/⌘+Y` to redo it. While drawing an area to avoid, `Ctrl/⌘+Z` removes the last corner and `Esc` cancels. `Esc` also dismisses an open panel.

## Workspace Layout

| Crate | Responsibility | `wasm32` |
|---|---|---|
| [`brouter-util`](crates/brouter-util) | Bit/byte/varint/diff/mix coders, streaming BRouter CRC32, CheapRuler/CheapAngleMeter, antimeridian-safe geo helpers | Yes |
| [`brouter-codec`](crates/brouter-codec) | `StatCoder`, `NoisyDiffCoder`, `TagValueCoder`, 3-pass `MicroCache2` codec | Yes |
| [`brouter-expressions`](crates/brouter-expressions) | `lookups.dat` v11 parser & tag codec, `.brf` AST compiler, constant optimizer, `%param%` metadata | Yes |
| [`brouter-mapaccess`](crates/brouter-mapaccess) | `.rd5` reader/writer, inode-validated header cache + 128 MiB decoded micro-tile cache, arena-backed `GraphArena` & `NodesCache`, turn restrictions, `.df5` diff/patch | Yes |
| [`brouter-core`](crates/brouter-core) | 2-pass guided A\*, `StdModel` & `KinematicModel`, no-go geometry, voice hints, roundtrips, batched point queries, GPX/GeoJSON/KML/CSV formatters | Yes |
| [`brouter-map-creator`](crates/brouter-map-creator) | Pure-Rust OSM `.pbf` + DEM (`.bef`/`.hgt`) → 5°×5° `.rd5` segment compiler | Native |
| [`brouter-service`](crates/brouter-service) | Transport-independent application layer: `.brf` profile store, worker pool (admission, deadline, cancellation), and route execution shared by HTTP and MCP | Native |
| [`brouter-mcp`](crates/brouter-mcp) | Model Context Protocol (MCP) server built on `rmcp 3.12` (stdio + Streamable HTTP, 9 tools + 3 resources) | Native |
| [`brouter-server`](crates/brouter-server) | Axum HTTP server (`/brouter`, `/brouter/profile`, `/api/*`, `/api/docs`, `/mcp`, static UI), `.rd5` downloader, Criterion benchmarks & unified `brouter` CLI | Native |
| [`brouter-ui`](crates/brouter-ui) | Leptos 0.7 CSR WASM + Leaflet web UI with embedded offline `brouter-core` WASM engine (built with `trunk`) | WASM |

For a high-speed experimental routing engine, CLI, HTTP server, and benchmark suite built on top of `brouter-rust`, see the standalone [`jb381/brouter-fast`](https://github.com/jb381/brouter-fast) repository.

## Prerequisites

- **Rust 1.89+** (Edition 2024)
- Optional (for building the Web UI):
  ```bash
  rustup target add wasm32-unknown-unknown
  cargo install trunk
  ```

## Quick Start

### Option A: Docker / Docker Compose (Fastest)

```bash
docker compose up -d --build
```

Docker Compose publishes to loopback (`127.0.0.1:17777`) using named volumes pre-owned by the unprivileged `brouter` user (UID `10001`). Open **<http://127.0.0.1:17777/>** for the Web UI and **<http://127.0.0.1:17777/api/docs>** for the interactive API explorer.

### Option B: Build from Source

```bash
# 1. Build native server & CLI
cargo build --release -p brouter-server --bin brouter

# 2. Build the Leptos Web UI (optional)
(cd crates/brouter-ui && trunk build --release --locked)

# 3. Prepare local data directories and download CRC32-verified 5°×5° .rd5 tiles
mkdir -p ./segments ./custom-profiles ./exports
./target/release/brouter download --output ./segments E5_N50 E5_N45
# Or by bounding box (min_lon,min_lat,max_lon,max_lat):
./target/release/brouter download --output ./segments --bbox 8.2,49.8,9.0,50.3

# 4. Start the HTTP server + Web UI + Streamable HTTP /mcp + /api/docs
./target/release/brouter serve \
  --segments ./segments \
  --profiles ./fixtures/profiles2 \
  --custom-profiles ./custom-profiles \
  --export-dir ./exports \
  --ui-dir ./crates/brouter-ui/dist \
  --bind 127.0.0.1:17777
```

Pass `--auto-download` to `brouter serve` or `brouter mcp` to fetch missing 5°×5° `.rd5` tiles on demand (with full streaming CRC32 verification and per-tile singleflight). Or compile your own `.rd5` tiles from OSM `.pbf` + DEM data:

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

> **Hot-reloading segments:** Adding or atomically replacing `.rd5` files inside `--segments` is picked up automatically without restarting the server. Route cache keys use the 30 s cached segment listing and check segment file stamps at most once per second, so replaced files invalidate routes within 1 s while newly added tiles are seen within 30 s.

## CLI Reference

All operations are exposed via the single `brouter` binary (`./target/release/brouter --help`):

| Subcommand | Description |
|---|---|
| `serve` | Run the Axum HTTP server + `/mcp` + `/api/docs` + optional Web UI (`--segments`, `--profiles`, `--lookups`, `--custom-profiles`, `--shared-profiles`, `--ui-url`, `--export-dir`, `--ui-dir`, `--bind`, `--threads`, `--express-permits`, `--timeout-secs`, `--tile-cache-mb`, `--route-cache-mb`, `--rfc-mime-type`, `--auto-download`, `--segments-base-url`, `--allow-nominatim-fallback`, `--offline`, `--no-mcp`, `--mcp-stateless`, `--mcp-allowed-host`, `--mcp-allowed-origin`, `--mcp-bearer-token`) |
| `download` | Download and strictly CRC32-verify 5°×5° `.rd5` tiles (`--output`, `--bbox min_lon,min_lat,max_lon,max_lat`, `--base-url`, `--force`, `[TILES...]`) |
| `route` | Compute a single route on the CLI (`--segments`, `--profile`, `--lookups`, `--lonlats`, `--format gpx\|geojson\|kml\|csv`, `--alternative-idx`, `--timode`, `--param key=val`, `-o`) |
| `check [--deep] <path>` | Verify CRC32 checksums and container structure for a `.rd5` file or directory (fast by default; `--deep` also decodes every micro-tile payload to catch CRC-valid malformed content) |
| `build-segments` | Compile an OSM `.pbf` + optional `.bef`/`.hgt` DEM tiles into `.rd5` segments |
| `diff <old> <new> <out.df5>` | Generate a `.df5` delta patch between two `.rd5` segment files |
| `patch <base> <patch.df5> <out.rd5>` | Apply a `.df5` delta patch to a base `.rd5` file |
| `mcp` | Run the Model Context Protocol (MCP) server over stdio (`--segments`, `--profiles`, `--lookups`, `--custom-profiles`, `--shared-profiles`, `--export-dir`, `--ui-url`, `--allow-nominatim-fallback`, `--offline`, `--auto-download`, `--segments-base-url`, `--threads`, `--express-permits`, `--timeout-secs`, `--tile-cache-mb`, `--route-cache-mb`) |

## HTTP API

| Method & Path | Description |
|---|---|
| `GET / POST / PUT /brouter` | Compute a route, roundtrip (`engineMode=4`), or multi-point `GetElev`/`GetInfo` (`lonlats`, `profile`, `alternativeidx`, `format`, `timode`, `nogos`, `polylines`, `polygons`, `pois`, `straight`, `heading`, `engineMode`, `roundtripDistance`, `roundtripDirection`, `roundtripPoints`, `allowSameway`, `profile:<key>=<val>`) |
| `POST /brouter/profile` | Upload & validate a custom `.brf` profile; returns `{"profileid": "custom_..."}` |
| `POST /brouter/profile/{id}` | Update an existing custom profile |
| `GET /api/profiles` | List available profiles with parsed `%param%` UI metadata |
| `GET /api/profiles/{name}` | Fetch raw `.brf` source for a profile |
| `GET /api/segments` | List installed `.rd5` tiles with bounding boxes and file sizes |
| `GET /api/version` | Server build version, short git commit SHA, and optional release tag |
| `GET /api/openapi.yaml` | OpenAPI 3.1 YAML specification ([`docs/openapi.yaml`](docs/openapi.yaml)) |
| `GET /api/docs` | Self-contained offline-capable Interactive API Explorer & MCP tester |
| `GET /robots.txt` | Crawler disallow policy (`Disallow: /`) |
| `POST / GET / DELETE /mcp` | Streamable HTTP Model Context Protocol endpoint (loopback Host/Origin allowlisted by default; optional Bearer auth and `--mcp-stateless`) |

## Model Context Protocol (MCP) Server

BRouter Rust supports **both** stdio (`brouter mcp`) and embedded Streamable HTTP (`http://127.0.0.1:17777/mcp` on `brouter serve`), exposing **9 structured tools** (`list_profiles`, `get_profile_source`, `list_segments`, `plan_route`, `plan_roundtrip`, `get_point_info`, `validate_profile`, `geocode`, `export_route_gpx`) and **3 resources** (`brouter://profiles`, `brouter://segments`, `brouter://openapi`).

**Codex CLI (stdio):**

```bash
codex mcp add brouter -- \
  /path/to/brouter-rust/target/release/brouter mcp \
  --segments /path/to/brouter-rust/segments \
  --profiles /path/to/brouter-rust/fixtures/profiles2 \
  --custom-profiles /path/to/brouter-rust/custom-profiles \
  --export-dir /path/to/brouter-rust/exports \
  --ui-url http://127.0.0.1:17777
```

**Streamable HTTP (when `brouter serve` is already running):**

```json
{
  "mcpServers": {
    "brouter": {
      "url": "http://127.0.0.1:17777/mcp"
    }
  }
}
```

See [`docs/mcp.md`](docs/mcp.md) for full tool/resource docs, security configuration (`--mcp-bearer-token`, `--mcp-allowed-origin`, `--offline`), and MCP operational best practices.

## Development, Benchmarks & Verification

```bash
cargo test --workspace
cargo test --manifest-path crates/brouter-ui/Cargo.toml
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --manifest-path crates/brouter-ui/Cargo.toml --target wasm32-unknown-unknown -- -D warnings
cargo check --target wasm32-unknown-unknown -p brouter-core
```

### Benchmarks

See [`docs/benchmarking.md`](docs/benchmarking.md) for the unified benchmark guide covering routing hot paths, HTTP/server changes, profiles, codecs, map creator, MCP, and Web UI/WASM performance. Key commands:

```bash
# One-time Central Europe tiles for the 1,528-route corpus
./target/release/brouter download --output segments-full E5_N45 E5_N50 E10_N45 E10_N50
# Fast checksum/index check; add --deep to also decode every micro-tile payload
./target/release/brouter check segments-full

# Native route-suite run (default presets: smoke 32 / quick 84 / medium 301 / full 1,528)
cargo run --release -p brouter-server --example route_suite -- \
  --preset quick --trials 3 --warmup all --threads 4 \
  --json-out /tmp/route-suite.json --markdown-out /tmp/route-suite.md

# Interleaved HTTP A/B comparison of two binaries (Server-Timing + paired bootstrap CI)
python3 scripts/run_route_suite.py --preset quick --trials 5 --warmup all \
  --timing-headers --baseline-bin /tmp/brouter-old --candidate-bin target/release/brouter \
  --out ab-report.json --markdown-out ab-report.md

# Differential parity & performance vs upstream Java BRouter
python3 scripts/bench_vs_java.py --java-dir /path/to/java-brouter \
  --suite fixtures/route-suite/routes.json --preset quick

# Criterion microbenchmarks, map-creator pipeline, and frontend performance
cargo bench -p brouter-server --bench routing_bench
cargo run --release -p brouter-map-creator --example bench_pipeline -- \
  run-dreieich /tmp/dreieich-out 5 --json-out /tmp/dreieich.json --verify-encoding
(cd crates/brouter-ui/e2e && PERF_JSON_OUT=/tmp/frontend-perf.json npm run test:perf)
```

The [`Route Suite Benchmark`](.github/workflows/route-suite-bench.yml) GitHub Actions workflow can be dispatched manually for quick/full corpus runs, baseline comparison by artifact or git ref, Criterion microbenchmarks, and map-creator pipeline benchmarks.

See [CONTRIBUTING.md](CONTRIBUTING.md) for contributor guidelines and [CHANGELOG.md](CHANGELOG.md) for release notes.

## Attribution & License

- Licensed under the [MIT License](LICENSE), matching upstream [`abrensch/brouter`](https://github.com/abrensch/brouter).
- Routing data formats, profiles (`fixtures/profiles2`), and algorithms are ported from Arndt Brenschede and the BRouter contributors.
- Web UI bundles [Leaflet 1.9.4](crates/brouter-ui/vendor/leaflet/LICENSE) (BSD-2-Clause), displays map tiles from OpenStreetMap, OpenStreetMap.de, CyclOSM, OpenTopoMap, Esri World Imagery, and Waymarked Trails overlays, and optionally queries third-party services for address search (OSM Photon / Nominatim), place names for stops set on the map (OSM Photon reverse lookup), places (Geofabrik Postpass / Overpass instances `ovp.dresel.systems` and `overpass.private.coffee`), and weather (Open-Meteo).
