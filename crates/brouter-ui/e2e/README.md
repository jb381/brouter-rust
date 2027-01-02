# Browser tests

[Playwright](https://playwright.dev/) tests for the web planner, including a performance benchmark. They start `brouter serve` themselves.

## Setup

Run this in the repository root. You need Node.js; CI uses version 22.

```bash
# Server and web planner
cargo build --release -p brouter-server --bin brouter
(cd crates/brouter-ui && trunk build --release)

# Small test tiles. This replaces E5_N45.rd5 and E5_N50.rd5 in segments/.
./target/release/brouter build-segments \
  --pbf fixtures/map-creator/dreieich.pbf \
  --lookups fixtures/profiles2/lookups.dat \
  --filter-profile fixtures/profiles2/all.brf \
  --report-profile fixtures/profiles2/trekking.brf \
  --check-profile fixtures/profiles2/softaccess.brf \
  --elevation-dir fixtures/map-creator \
  --output segments

cd crates/brouter-ui/e2e
npm ci
npx playwright install chromium
```

Without the small tiles in `segments/`, the offline tests are skipped. The server uses the real tiles in `segments-full/` if that folder exists, otherwise `segments/`.

## Run

```bash
# Everything
npm test
# One file
npx playwright test tests/26_avoid_areas.spec.mjs --project=chromium-desktop
# With a visible browser
npm run test:headed
# Open the last report
npm run report
```

Rebuild the web planner before each run after you change it: the tests use `crates/brouter-ui/dist`.

| Variable | Purpose |
|---|---|
| `BROUTER_E2E_URL` | Test a running server instead of starting one |
| `BROUTER_E2E_PORT` | Port of the started server (default `17789`) |
| `BROUTER_BIN`, `BROUTER_UI_DIR`, `BROUTER_SEGMENTS` | Use another program, build of the planner, or folder with tiles |
| `PLAYWRIGHT_WORKERS` | Number of tests at once (default 2, in CI 4) |

## Add a test

Each file in `tests/` covers one topic, and its name says which. Add to a matching file, or create one with the next free number. `helpers.mjs` has the shared steps, such as opening the planner and adding stops.

## Performance benchmark

`07_frontend_performance.spec.mjs` measures start-up, online routing, hovering over the elevation graph, offline routing, drawing on the map, and Chromium CDP heap/DOM/layout/style/script counters (`cdp_metrics`). Set `PERF_SAMPLES` (default `1` in CI; use `PERF_SAMPLES=10` locally for tight bootstrap 95% CIs) to repeat identical warm reroute and color-swap trials and emit `samples` arrays. Reports are written to `PERF_JSON_OUT` (falling back to `FRONTEND_PERF_OUT`) even when a late assertion fails. To compare two versions, build and run each, then compare the files:

```bash
# Old version
PERF_JSON_OUT=/tmp/frontend-perf-baseline.json npm run test:perf
# New version
PERF_JSON_OUT=/tmp/frontend-perf.json npm run test:perf

npm run perf:compare -- \
  --baseline /tmp/frontend-perf-baseline.json \
  --current /tmp/frontend-perf.json \
  --markdown-out /tmp/frontend-perf-diff.md

# Compare raw/gzip-9/brotli-9 bundle-size-v1 reports from CI
npm run perf:compare -- \
  --bundle-before /tmp/bundle-size-baseline.json \
  --bundle-after /tmp/bundle-size.json \
  --markdown-out /tmp/bundle-size-diff.md
```

`perf-compare.mjs` excludes fixture metadata, fixed counts, and absolute timestamps (`*_at_ms`, `distance_m`, `frames`, `z14_tiles`, `rendered_rows`, `worker_starts`, `postpass_calls`, `server_route_calls`, etc.), deduplicates legacy flat aliases in `canvas_and_overlays`, and warns on `fixture_mode`, `viewport`, or browser-version mismatches. A latency metric counts as a regression if it is more than 20% and more than 15 ms worse (`--max-regression-pct`, `--max-regression-abs-ms`). Count metrics such as `long_tasks_count` and `dropped_frames` also require exceeding `--max-regression-abs-count` (default `2`), and byte metrics require exceeding `--max-regression-abs-bytes` (default `4096`). Rate metrics such as MB/s use only the percentage. When both reports carry multi-sample arrays, `perf-compare.mjs` computes a deterministic bootstrap 95% CI using the same SplitMix64 generator and verdict rules as `scripts/bench_verdict_vectors.json`. With `--fail-on-regression`, the command exits with an error if any compared metric regresses.

Compare only runs with the same map files. The report warns if one run used `segments-full/` and the other the Dreieich tiles, or if viewport or browser version differs, but not if the tile contents themselves differ. The offline part needs tiles below 25 MB (and checks `BROUTER_SEGMENTS` first, matching `playwright.config.mjs`), and the 180 km route needs `segments-full/`.
