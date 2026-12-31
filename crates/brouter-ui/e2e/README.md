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
npm test                                          # everything
npx playwright test tests/26_avoid_areas.spec.mjs --project=chromium-desktop  # one file
npm run test:headed                               # with a visible browser
npm run report                                    # open the last report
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

`07_frontend_performance.spec.mjs` measures start-up, online routing, hovering over the elevation graph, offline routing, and drawing on the map. To compare two versions, build and run each, then compare the files:

```bash
PERF_JSON_OUT=/tmp/frontend-perf-baseline.json npm run test:perf   # old version
PERF_JSON_OUT=/tmp/frontend-perf.json npm run test:perf            # new version

npm run perf:compare -- \
  --baseline /tmp/frontend-perf-baseline.json \
  --current /tmp/frontend-perf.json \
  --markdown-out /tmp/frontend-perf-diff.md
```

A time counts as a regression if it is more than 20% and more than 15 ms worse. Change this with `--max-regression-pct` and `--max-regression-abs-ms`. Other values, such as MB/s, only use the percentage. With `--fail-on-regression`, the command exits with an error if there is one.

Compare only runs with the same map files; the report warns if they differ. The offline part needs tiles below 25 MB, and the 180 km route needs `segments-full/`.
