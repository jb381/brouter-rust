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
FRONTEND_PERF_OUT=/tmp/frontend-perf.json npm run test:perf

# Run against an already running server
BROUTER_E2E_URL=http://127.0.0.1:17777 npm test
```

## Coverage

- `01_bootstrap_and_assets.spec.mjs`: WASM hydration, Leaflet init, `/api/profiles`, `/api/segments`, full-screen map, mobile drawer and shared routes, `/api/docs` & OpenAPI 3.1 YAML, zero console/page/asset errors.
- `02_routing_and_map_interactions.spec.mjs`: Coordinate search waypoint placement, route stats & road/surface breakdown bars, switching activity profiles, alternatives (`Alt 1`/`Main`), direct beeline toggle, reverse, clear, Undo/Redo.
- `03_elevation_turns_and_data.spec.mjs`: Elevation chart rendering, SVG hover tooltip & map marker sync, Slope vs Blue toggle, collapse/expand, Ride directions, and offline data under More.
- `04_nogos_roundtrip_and_permalink.spec.mjs`: Circular & polygonal no-go drawing/removal, Roundtrip popover loop generation, URL hash permalink encoding & full page-reload state restoration.
- `05_profile_editor_and_exports.spec.mjs`: `.brf` live editor compile-error handling & valid custom upload/reset, `profile:*` parameter overrides/reset, GPX/GeoJSON/KML/CSV export downloads, GPX file reference overlay import & waypoint tracing.
- `06_offline_wasm_routing.spec.mjs`: Loading `.rd5` tiles into browser WASM memory, hard-blocking `/brouter*` server requests to prove zero-server offline routing, offline Blob downloads, offline custom `.brf` validation.
- `07_frontend_performance.spec.mjs`: Cold WASM boot latency, short route render time, rapid SVG elevation hover responsiveness, and 180 km multi-thousand-point route rendering + downsampled SVG & paginated Directions tab timing.
- `08_mobile_map.spec.mjs` covers touch waypoint placement, undo and redo, the Tools menu, search, elevation, phone rotation, ride shortcuts, editing protection, optional GPS progress, signal loss, nearby stops, and location privacy.
- `09_explore_enrichment.spec.mjs`: OSM POI discovery & Postpass/Overpass fallback, pinning POIs to GPX export, adding via-points, Open-Meteo weather/daylight forecast, stale-forecast rejection, Wikimedia Commons & Panoramax photo previews/lightbox, and Leaflet overlay registration.
