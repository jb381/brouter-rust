# BRouter Web UI E2E & Frontend Performance Test Suite

Playwright end-to-end functional and frontend performance tests for the Leptos CSR WASM + Leaflet web UI (`crates/brouter-ui`).

## Prerequisites

1. Native release binary built:
   ```bash
   cargo build --release -p brouter-server --bin brouter
   ```
2. Release WASM UI bundle built:
   ```bash
   (cd crates/brouter-ui && trunk build --release)
   ```
3. Node dependencies installed:
   ```bash
   cd crates/brouter-ui/e2e
   npm install
   # Only needed if Chromium is not already cached in ~/.cache/ms-playwright:
   npx playwright install chromium
   ```

## Running Tests

```bash
cd crates/brouter-ui/e2e

# Run all E2E + offline WASM + frontend performance specs (auto-starts `brouter serve`)
npm test

# Run only the frontend performance benchmark and save metrics JSON
# PERF_JSON_OUT takes precedence over FRONTEND_PERF_OUT (both are supported)
PERF_JSON_OUT=/tmp/frontend-perf.json npm run test:perf
FRONTEND_PERF_OUT=/tmp/frontend-perf.json npm run test:perf

# Run against an already running server
BROUTER_E2E_URL=http://127.0.0.1:17777 npm test
```

## Frontend Performance Benchmark & Comparison

`07_frontend_performance.spec.mjs` writes schema v2 JSON with structured metric groups
(`boot`, `online_routing`, `elevation_hover`, `offline_wasm`, `canvas_and_overlays`)
plus a backward-compatible `summary_flat` map. It also attaches the JSON to the
Playwright test result.

```bash
cd crates/brouter-ui/e2e

# Collect current metrics (default output: test-results/frontend-perf.json)
PERF_JSON_OUT=/tmp/frontend-perf.json npm run test:perf

# Compare against a baseline and print a terminal + Markdown diff
npm run perf:compare -- \
  --baseline /tmp/frontend-perf-baseline.json \
  --current /tmp/frontend-perf.json \
  --max-regression-pct 20 \
  --max-regression-abs-ms 15 \
  --markdown-out /tmp/frontend-perf-diff.md

# Gate CI (exit nonzero only when --fail-on-regression is passed and a metric
# breaches both relative and absolute thresholds)
node perf-compare.mjs \
  --baseline /tmp/frontend-perf-baseline.json \
  --current /tmp/frontend-perf.json \
  --fail-on-regression
```

Notes:

- `--fail-on-regression` exits non-zero only when a metric exceeds both
  `--max-regression-pct` and `--max-regression-abs-ms` (absolute threshold applies
  to `*_ms` latency metrics; non-latency metrics use the relative threshold).
  Higher-is-better metrics such as `rd5_throughput_mb_s` are handled with the
  correct direction.
- Fixture-mode mismatches (`full` vs `dreieich`), skipped scenarios (for example
  the optional 180 km long route without `segments-full`, or offline WASM when
  `.rd5` fixtures are missing/too large), and missing/new metrics are reported as
  warnings.
- Offline WASM uploads prefer the tiny Dreieich tiles in `segments/` (or
  `BROUTER_SEGMENTS`); full-size `.rd5` tiles above 25 MB are skipped rather than
  uploaded through Playwright. `segments/E5_N50.rd5` and `segments/E5_N45.rd5`
  drive the offline routing benchmark.

## Coverage

- `01_bootstrap_and_assets.spec.mjs`: WASM hydration, Leaflet init, `/api/profiles`, `/api/segments`, full-screen map, mobile drawer and shared routes, `/api/docs` & OpenAPI 3.1 YAML, zero console/page/asset errors.
- `02_routing_and_map_interactions.spec.mjs`: Coordinate search waypoint placement, route stats & road/surface breakdown bars, switching activity profiles, alternatives (`Alt 1`/`Main`), direct beeline toggle, reverse, clear, Undo/Redo.
- `03_elevation_turns_and_data.spec.mjs`: Elevation chart rendering, SVG hover tooltip & map marker sync, Slope vs Blue toggle, collapse/expand, and offline data under More.
- `04_nogos_roundtrip_and_permalink.spec.mjs`: Polygon drawing and removal of saved circular no-go zones, Roundtrip popover loop generation, URL hash permalink encoding & full page-reload state restoration.
- `05_profile_editor_and_exports.spec.mjs`: `.brf` live editor compile-error handling & valid custom upload/reset, `profile:*` parameter overrides/reset, GPX/GeoJSON/KML/CSV export downloads, GPX file reference overlay import & waypoint tracing.
- `06_offline_wasm_routing.spec.mjs`: Loading `.rd5` tiles into browser WASM memory, hard-blocking `/brouter*` server requests to prove zero-server offline routing, offline Blob downloads, offline custom `.brf` validation.
- `07_frontend_performance.spec.mjs`: Schema v2 benchmark suite covering cold & warm WASM boot (Navigation/FCP/LCP/Resource Timing & long tasks), online route load/reroute/multi-waypoint routing, rAF-synchronized elevation hover frame pacing, offline WASM Web Worker boot + `.rd5` transfer/ingest + zero-server routing responsiveness, route canvas pan/zoom + color swap, synthetic large Squadrats `Uint32Array` ingest/render, 1,000-POI Postpass projection/pagination, and the optional 180 km long route. Supports `PERF_JSON_OUT` / `FRONTEND_PERF_OUT` plus `perf-compare.mjs` regression gating.
- `08_mobile_map.spec.mjs` covers touch waypoint placement, undo and redo, the Tools menu, search, elevation, phone rotation, route shortcuts, and one-shot location privacy.
- `09_explore_enrichment.spec.mjs`: OSM POI discovery & Postpass/Overpass fallback, pinning POIs to GPX export, adding via-points, Open-Meteo weather/daylight forecast, stale-forecast rejection, and Leaflet overlay registration.
