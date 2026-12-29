# BRouter Central Europe Route Test & Benchmark Suite

A reproducible, verified corpus of **1,528 distinct routes** across Central Europe
(`E5_N45`, `E5_N50`, `E10_N45`, `E10_N50`) designed for both **functional regression
testing** and **performance benchmarking** of `brouter-rust` (and any
BRouter-compatible HTTP server).

For the full benchmarking guide (presets, native/HTTP runners, A/B binary comparison,
Criterion, map-creator pipeline, frontend performance, and CI workflow), see
[`docs/benchmarking.md`](../../docs/benchmarking.md).

## Corpus Coverage (`routes.json`)

Generated deterministically by `scripts/generate_route_suite.py` (seed `20261212`,
schema revision 2) with additive top-level `presets`, `tiles`, `profiles`,
`metadata`, and per-route `tiles`, `features`, and `presets` fields.

- **Scale & Distance Diversity**:
  - `micro` (0.2–2 km): dense urban hops across European cities, one-way grids, bridges, parks
  - `short` (2–15 km): city commutes, suburban trips, foothill climbs
  - `medium` (15–60 km): regional inter-city & low-mountain corridors
  - `long` (60–200 km): cross-region, tile-seam crossings (`E5↔E10`, `N45↔N50`), and Alpine passes
  - `ultra` (200–600 km): cross-country and 4-tile long-distance corridors
- **All 15 Standard Activity Profiles**:
  - `trekking`, `fastbike`, `fastbike-verylowtraffic`, `gravel`, `mtb`, `hiking-mountain`
  - `car-vario` (`KinematicModel`), `car-vario-nocost` (`KinematicNoCostModel`)
  - `moped`, `shortest`, `skating`
  - `vm-forum-liegerad-schnell`, `vm-forum-velomobil-schnell`
  - `tretvieh`, `vibepacking`
  - (`rail` and `river` are auxiliary network-analysis profiles and are intentionally
    excluded from the standard routing-profile matrix.)
- **Multi-Step & Complex Waypoint Topologies (`multi_step`)**:
  - 3-, 4–5-, 6–10-, and 12–20-waypoint touring & dense checkpoint routes (up to 32 waypoints)
  - Direct beeline legs (`straight=` and `,d` flags), meeting points (`,m`), and closed manual loops
- **Same-Corridor Multi-Profile Matrix (`profile_matrix`)**:
  - 12 diverse corridors routed across all 15 activity profiles = **180 matrix cells**
    for apples-to-apples functional & performance comparisons
- **No-Go Stress Cases**:
  - **60** routes tagged `nogo_stress` (dense circular/polygon/polyline no-go combinations,
    roundtrip/alternative/format combined no-go stress cases)
- **Full Feature Matrix**:
  - `alternatives`: `alternativeidx` = `1`, `2`, `3`
  - `nogos`: hard/soft circular no-gos, polygons, polylines, and combined multi-nogo zones
  - `profile_overrides`: `profile:<key>=<val>` runtime parameter overrides across profiles
  - `formats_and_hints`: `geojson`, `gpx`, `kml`, `csv`, all `timode` values (`0..=9`), `heading`, `pois` (including Unicode/apostrophe escaping), `exportWaypoints`, `trackname`
  - `roundtrip`: `engineMode=4` loops across radii, directions, point counts, and `allowSameway`
  - `point_query`: single-point and 3–15 point batched `GetElev` (`engineMode=2`) & `GetInfo` (`engineMode=3`)

## Deterministic Presets

The corpus ships four stored, deterministic presets (list them with `--list-presets`):

| Preset | Routes | Coverage |
|---|---:|---|
| `smoke` | 32 | All 13 categories, 15 profiles, 4 tiles, 4 formats, 4 engine modes, 1 `nogo_stress` |
| `quick` (alias `fast`) | 84 | All categories/profile/tile/format/engine-mode coverage, 5 `nogo_stress` cases |
| `medium` | 301 | Proportional stratified sample across profile × tier × feature strata |
| `full` | 1,528 | Complete corpus |

Use `--preset <name>` (or `--stratified N` with `--seed`) instead of naive `--limit`
so runs remain comparable and cover every category/profile/tile/format/engine mode.
`--stratified N` deterministically samples across `(category, profile)` strata.

## Usage

### 1. Fast Schema & Parameter Validation (no `.rd5` tiles needed)

Runs automatically as part of `cargo test --workspace`:

```bash
cargo test -p brouter-server --test route_suite
```

### 2. Full Functional Verification Against `segments-full/`

```bash
cargo test --release -p brouter-server --test route_suite -- --ignored --nocapture
```

### 3. Downloading Required Tiles

If you don't already have `segments-full/` populated:

```bash
./target/release/brouter download --output segments-full E5_N45 E5_N50 E10_N45 E10_N50
./target/release/brouter check segments-full
```

### 4. Native In-Process Engine Benchmark Runner (Zero HTTP Overhead)

```bash
# Quick preset benchmark with trials + JSON & Markdown report
cargo run --release -p brouter-server --example route_suite -- \
  --suite fixtures/route-suite/routes.json \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --preset quick --trials 3 --warmup all --threads 4 \
  --json-out /tmp/brouter-baseline.json \
  --markdown-out /tmp/brouter-report.md

# Full corpus benchmark
cargo run --release -p brouter-server --example route_suite -- \
  --preset full --trials 2 --warmup all --threads 4 \
  --json-out /tmp/brouter-full.json \
  --markdown-out /tmp/brouter-full.md

# Single-threaded warm vs tile-disabled latency benchmark on a filtered slice
cargo run --release -p brouter-server --example route_suite -- \
  --category micro --category short --category medium \
  --threads 1 --warmup all --cache-mode warm --json-out /tmp/warm.json

cargo run --release -p brouter-server --example route_suite -- \
  --category micro --category short --category medium \
  --threads 1 --cache-mode tile-disabled --json-out /tmp/cold.json

# Fresh FileSegmentSource per route (cold source benchmark)
cargo run --release -p brouter-server --example route_suite -- \
  --preset smoke --cache-mode cold-source --json-out /tmp/cold-source.json

# Compare a new build against a saved baseline (paired bootstrap + parity diff)
cargo run --release -p brouter-server --example route_suite -- \
  --preset quick --trials 3 --warmup all --threads 4 \
  --compare-baseline /tmp/brouter-baseline.json \
  --strict-parity --fail-on-regression \
  --json-out /tmp/brouter-new.json --markdown-out /tmp/brouter-new.md

# Stratified custom sample / tag & profile filters
cargo run --release -p brouter-server --example route_suite -- \
  --stratified 120 --seed 42 --tag cross_tile --profile car-vario --profile fastbike
```

See `--help` for all options (`--list-presets`, `--cache-mode`,
`--regression-threshold-pct`, `--fail-on-parity`, `--calibrate-out`,
`--allow-partial-calibrate`, `--tile-cache-mib`, etc.).

### 5. End-to-End HTTP Benchmark Runner & A/B Binary Comparison

```bash
# Auto-start local target/release/brouter serve and run with 4 concurrent HTTP workers
python3 scripts/run_route_suite.py \
  --suite fixtures/route-suite/routes.json \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --preset quick --trials 3 --warmup all \
  --workers 4 --timing-headers \
  --out /tmp/http-baseline.json --markdown-out /tmp/http-baseline.md

# Interleaved A/B comparison between two binaries
python3 scripts/run_route_suite.py \
  --suite fixtures/route-suite/routes.json \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --preset quick --trials 5 --warmup all \
  --timing-headers --keep-alive \
  --baseline-bin /tmp/brouter-baseline \
  --candidate-bin target/release/brouter \
  --strict-parity --fail-on-parity \
  --out ab-report.json --markdown-out ab-report.md

# Target an already running server and compare against a saved JSON report
python3 scripts/run_route_suite.py \
  --url http://127.0.0.1:17777 \
  --preset quick --workers 4 \
  --compare /tmp/http-baseline.json
```

### 6. Regenerating, Calibrating & Checking Corpus Drift

```bash
# Inspect counts and preset coverage without writing
python3 scripts/generate_route_suite.py --summary

# Regenerate deterministically (optionally preserving calibrated expected bounds)
python3 scripts/generate_route_suite.py \
  --out fixtures/route-suite/routes.json \
  --preserve-expected-from fixtures/route-suite/routes.json

# Verify routes.json matches generated output on all non-calibrated fields
python3 scripts/generate_route_suite.py --check fixtures/route-suite/routes.json

# Refresh expected distance/point bounds using the native runner
cargo run --release -p brouter-server --example route_suite -- \
  --segments segments-full --profiles fixtures/profiles2 \
  --preset full --allow-partial-calibrate \
  --calibrate-out /tmp/calibrated-routes.json
```
