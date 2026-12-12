# BRouter Central Europe Route Test & Benchmark Suite

A reproducible, verified corpus of **1,300+ distinct routes** across Central Europe (`E5_N45`, `E5_N50`, `E10_N45`, `E10_N50`) designed for both **functional regression testing** and **performance benchmarking** of `brouter-rust` (and any BRouter-compatible HTTP server).

## Corpus Coverage (`routes.json`)

- **Scale & Distance Diversity**:
  - `micro` (0.2–2 km): dense urban hops across 25 European cities, one-way grids, bridges, parks
  - `short` (2–15 km): city commutes, suburban trips, foothill climbs
  - `medium` (15–60 km): regional inter-city & low-mountain corridors across 14 regions
  - `long` (60–200 km): cross-region, tile-seam crossings (`E5↔E10`, `N45↔N50`), and Alpine passes
  - `ultra` (200–600 km): cross-country and 4-tile long-distance corridors
- **All 13 Standard Activity Profiles**:
  - `trekking`, `fastbike`, `fastbike-verylowtraffic`, `gravel`, `mtb`, `hiking-mountain`
  - `car-vario` (`KinematicModel`), `car-vario-nocost` (`KinematicNoCostModel`)
  - `moped`, `shortest`, `skating`
  - `vm-forum-liegerad-schnell`, `vm-forum-velomobil-schnell`
- **Multi-Step & Complex Waypoint Topologies (`multi_step`)**:
  - 3-, 4–5-, 6–10-, and 12–20-waypoint touring & dense checkpoint routes
  - Direct beeline legs (`straight=` and `,d` flags), meeting points (`,m`), and closed manual loops
- **Same-Corridor Multi-Profile Matrix (`profile_matrix`)**:
  - 12 diverse corridors routed across all 13 activity profiles for apples-to-apples functional & performance comparisons
- **Full Feature Matrix**:
  - `alternatives`: `alternativeidx` = `1`, `2`, `3`
  - `nogos`: hard/soft circular no-gos, polygons, polylines, and combined multi-nogo zones
  - `profile_overrides`: `profile:<key>=<val>` runtime parameter overrides across profiles
  - `formats_and_hints`: `geojson`, `gpx`, `kml`, `csv`, all `timode` values (`0..=9`), `heading`, `pois` (including Unicode/apostrophe escaping), `exportWaypoints`, `trackname`
  - `roundtrip`: `engineMode=4` loops across radii, directions, point counts, and `allowSameway`
  - `point_query`: single-point and 3–15 point batched `GetElev` (`engineMode=2`) & `GetInfo` (`engineMode=3`)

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

### 3. Native In-Process Engine Benchmark Runner (Zero HTTP Overhead)

```bash
# Full suite benchmark with 6 threads + JSON & Markdown report
cargo run --release -p brouter-server --example route_suite -- \
  --suite fixtures/route-suite/routes.json \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --threads 6 \
  --json-out /tmp/brouter-baseline.json \
  --markdown-out /tmp/brouter-report.md

# Single-threaded warm vs cold tile-cache latency benchmark on a filtered slice
cargo run --release -p brouter-server --example route_suite -- \
  --category micro --category short --category medium \
  --threads 1 --warmup 20 --json-out /tmp/warm.json

cargo run --release -p brouter-server --example route_suite -- \
  --category micro --category short --category medium \
  --threads 1 --cold-cache --json-out /tmp/cold.json

# Compare a new build against a saved baseline (latency + functional parity diff)
cargo run --release -p brouter-server --example route_suite -- \
  --threads 6 --compare-baseline /tmp/brouter-baseline.json

# Filter by profile, category, or tag (e.g., cross-tile routes or kinematic profiles)
cargo run --release -p brouter-server --example route_suite -- \
  --tag cross_tile --profile car-vario --profile fastbike
```

### 4. End-to-End HTTP Benchmark Runner (Works Against Rust or Java BRouter)

```bash
# Auto-start local target/release/brouter serve and run with 4 concurrent HTTP workers
python3 scripts/run_route_suite.py \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --workers 4 \
  --out /tmp/http-baseline.json

# Target an already running server (brouter-rust, brouter-fast, or Java BRouter) & compare
python3 scripts/run_route_suite.py \
  --url http://127.0.0.1:17777 \
  --workers 4 \
  --compare /tmp/http-baseline.json
```

### 5. Downloading Required Tiles

If you don't already have `segments-full/` populated:

```bash
./target/release/brouter download --output segments-full E5_N45 E5_N50 E10_N45 E10_N50
```
