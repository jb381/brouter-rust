# Benchmarking Guide

This guide is the single entry point for measuring, comparing, and regression-testing
the performance of `brouter-rust`. It covers the route-suite corpus, native and HTTP
runners, head-to-head Java comparison, Criterion microbenchmarks, the map-creator
pipeline, the Web UI performance suite, and the CI benchmark workflow.

## Do the routes stay the same?

Work on speed or memory must not change a single route. Three checks answer that. The first two
run with `cargo test --workspace` and need no downloads.

| Check | Map | Runs | Finds |
|---|---|---|---|
| `routing_harness` test | Made-up region, Dreieich | `cargo test`, every pull request | Changed routes, routes that are not the cheapest, caches or threads that influence a route |
| `route_memory` test | Made-up region | `cargo test`, every pull request | More memory, more allocations, more map tiles read |
| `scripts/compare_routes.sh` | Four real map files | By hand, and on pull requests that touch routing | Changed routes on real roads |

### Expected routes

`fixtures/golden/routes.json` has one line per request: distance, cost, ascent, time, energy,
number of points and turns, and hashes of the path and of the whole response. The requests in
`crates/brouter-server/tests/routing_harness/cases.rs` cover 15 profiles, alternatives, avoided
areas, all output formats and turn instruction modes, tours, round trips, profile settings, and
stops in odd places. They run with the map in memory, with a large and a tiny tile cache, from
four threads at once, with a second thread that helps with later parts of a route, and through the
HTTP server with its route cache. All of them must give exactly the stored answers.

If a test fails, it says how many routes changed and in what way: a different path, the same
path with different numbers, or only a different text. If you want that change, accept it:

```bash
cargo test -p brouter-server --test routing_harness -- --ignored accept_current_routes
git diff --stat fixtures/golden/routes.json
```

The diff has one line per changed route, so a reviewer sees what a change does. Pull requests
that should only make things faster must not touch this file.

### The made-up region

`world.rs` builds a region of about 17 x 17 km in code, where four map files meet. It has about
4,000 junctions, hills, one-way streets, turn restrictions, roundabouts, a river with two bridges
and a ferry, dead ends, parallel roads, and villages without a connection. It is the same on every
machine.

### Cheapest route

The stored routes only show that nothing changed, not that they were right. So `reference.rs`
searches the same region with a second, simple algorithm that shares no code with the engine
except the table of meters per degree. Both must find exactly the same cost. This covers road
types, one-way streets, turn restrictions, turn costs, barriers, and avoided areas, but not
elevation and not the car model: there the engine uses the same shortcuts as the original
BRouter, which do not always find the optimum.

### Memory

`fixtures/golden/route-memory.json` has the peak memory, the allocated bytes, the number of
allocations, and the number of map tiles read for ten routes. These numbers do not depend on how
fast or busy a machine is. The test fails if one of them grows by more than 10 %. If a number
gets better, accept it so that the gain is kept:

```bash
cargo test -p brouter-server --test route_memory -- --ignored accept_current_memory
```

It does not measure run time. For that, use the benchmarks below, for example
`cargo bench -p brouter-server --bench region_bench`, which uses the same region.

### Real roads

```bash
scripts/fetch_test_segments.sh                  # once, about 760 MB
scripts/compare_routes.sh                       # working tree against origin/main
scripts/compare_routes.sh --preset full v1.3.0  # all 1,528 routes against a release
```

The script builds both versions, calculates the same routes with both, and fails if an answer
differs in a single byte. The `Route Comparison` workflow does the same with the `quick` preset.
If a pull request also changes `fixtures/golden/routes.json`, the workflow only warns, because
the change is visible in the review.

## 1. Quick-Reference Decision Table

| Change area | Minimum recommended benchmark | Also useful |
|---|---|---|
| Routing hot path (`brouter-core` A*, models, no-gos, formatters, climb detection) | `cargo bench -p brouter-core --bench core_hot_bench` and `cargo bench -p brouter-core --bench nogo_bench` | Native `route_suite --preset smoke` / `quick`; `run_route_suite.py` interleaved A/B |
| Server, HTTP API, caching, profile store, parameter parsing | Native `route_suite --preset quick --cache-mode warm` and `--cache-mode cold-source` | `cargo bench -p brouter-server --bench routing_bench`; `run_route_suite.py --timing-headers` A/B |
| Profiles, expressions, lookup table, `.brf` compilation | `cargo bench -p brouter-expressions --bench expr_bench` | `route_suite --preset quick --profile <name>`; `run_route_suite.py` A/B |
| Codec, bit/byte coders, `.rd5` I/O, map access, tile cache | `cargo bench -p brouter-codec --bench codec_bench` and `cargo bench -p brouter-mapaccess --bench mapaccess_bench` | `cargo bench -p brouter-util --bench util_bench`; `route_suite --preset quick --cache-mode tile-disabled` / `cold-source` |
| Map creator / segment compiler (`brouter-map-creator`) | `bench_pipeline run-dreieich` | `bench_pipeline generate` + `run-synthetic`; `--compare-baseline` |
| MCP server, request summarization, geocode cache | `cargo bench -p brouter-mcp --bench mcp_bench` | Route-suite functional runs for shared server behavior |
| Web UI, WASM offline engine, canvas/POI/Squadrats rendering | `npm run test:perf` in `crates/brouter-ui/e2e` | `npm run perf:compare`; Criterion `core_hot_bench` for shared WASM routing code |
| Java compatibility / differential parity | `python3 scripts/bench_vs_java.py --java-dir ...` | Add `--suite fixtures/route-suite/routes.json --preset quick` |

See the sections below for exact commands, flags, and report formats.

## 2. Tile Setup

Most route-suite benchmarks use the four Central Europe 5°×5° tiles
(`E5_N45`, `E5_N50`, `E10_N45`, `E10_N50`) in `segments-full/`:

```bash
cargo build --release -p brouter-server --bin brouter

./target/release/brouter download --output segments-full \
  E5_N45 E5_N50 E10_N45 E10_N50

# Verify CRC32 checksums and .rd5 container structure (fast; does not decode payloads)
./target/release/brouter check segments-full

# Also decode every micro-tile payload (slow; catches CRC-valid malformed content)
./target/release/brouter check --deep segments-full
```

`brouter download` skips files that are already there without checking them. Use
`brouter check` to verify them, and `--force` to download them again.

## 3. Route Suite Presets

The route suite has 1,528 routes across the four tiles. The
[route suite guide](../fixtures/route-suite/README.md) describes what they cover and how to
regenerate them. Pick a preset by how much time you have:

| Preset | Routes | Use |
|---|---:|---|
| `smoke` | 32 | Check that everything runs |
| `quick` (alias `fast`) | 84 | Compare two versions during development |
| `medium` | 301 | Compare before merging |
| `full` | 1,528 | Final comparison |

Every preset covers all categories, profiles, tiles, formats, and engine modes, and always
selects the same routes. `--stratified N` picks `N` routes spread over categories and
profiles; set `--seed`, because the two runners have different defaults (`0` native, `42`
HTTP). Avoid `--limit N`: it takes the first `N` routes and can leave out whole categories.

To compare two versions, first build the old one and keep its result:

- for the native runner, a report written with `--json-out /tmp/route-suite-baseline.json`
- for the HTTP runner, a copy of `target/release/brouter` at `/tmp/brouter-baseline`

## 4. Native Route Suite Runner (`examples/route_suite.rs`)

Runs directly against `brouter_core::RoutingEngine` + `FileSegmentSource` with zero
HTTP overhead.

```bash
cargo build --release -p brouter-server --example route_suite

# Quick warm sanity/benchmark run
./target/release/examples/route_suite \
  --suite fixtures/route-suite/routes.json \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --preset quick --trials 3 --warmup all \
  --cache-mode warm --threads 4 \
  --json-out /tmp/route-suite.json \
  --markdown-out /tmp/route-suite.md

# Full corpus run
./target/release/examples/route_suite \
  --preset full --trials 2 --warmup all --threads 4 \
  --json-out /tmp/route-suite-full.json \
  --markdown-out /tmp/route-suite-full.md
```

Key options:

- `--preset <smoke|quick|fast|medium|full>` or `--stratified N` (seeded by `--seed`).
- Filters: `--category`, `--profile`, `--tag` (all repeatable), `--id-prefix`,
  `--offset`, `--limit`, and deterministic `--shuffle <seed>`.
- `--trials N` (alias `--repeat`): repeat each selected route `N` times (default `1`).
- `--warmup all` warms every selected route once untimed before measurement; an
  integer `N` warms the first `N` selected routes.
- `--cache-mode warm|tile-disabled|cold-source` (legacy `--cold-cache` aliases
  `tile-disabled`):
  - `warm` reuses a shared `FileSegmentSource` with a 128 MiB decoded micro-tile cache
    (`--tile-cache-mib`).
  - `tile-disabled` disables the micro-tile LRU (`0` MiB cache).
  - `cold-source` creates a fresh `FileSegmentSource` per route.
- `--threads 1` measures sequential latency; `>1` measures concurrent throughput.
- `--json-out` writes schema v2 JSON; `--markdown-out` writes the Markdown summary.
- `--timeout-ms`, `--fail-fast`, `--quiet`, `--hash-output` (default enabled) and
  `--no-hash-output` are also available.

Reports include pass/fail counts, throughput, latency dispersion (mean, median/p50,
IQR, MAD, stddev, CV, p90/p95/p99, min/max), **stage timings** (`parse_ms`,
`profile_ms`, `route_ms`, `format_ms`, `total_ms` means/medians), **memory** (idle,
warm, steady median, peak, and `VmHWM`), plus breakdowns by category, profile, and
distance bucket.

### Baseline comparison and gates

```bash
./target/release/examples/route_suite \
  --preset quick --trials 3 --warmup all --threads 4 \
  --compare-baseline /tmp/route-suite-baseline.json \
  --strict-parity --fail-on-regression \
  --json-out /tmp/route-suite-new.json \
  --markdown-out /tmp/route-suite-new.md
```

- `--compare-baseline <json>` (accepts schema v1 or v2 reports) aggregates per-route
  medians, computes a paired bootstrap (2,000 resamples seeded by `--seed`) with 95%
  confidence intervals and p-values, and reports significance badges globally, by
  category, and by profile. It also reports top 10 regressions/improvements,
  throughput change, missing/extra route IDs, status regressions/fixes, and functional
  parity across route metrics and output hashes.
- `--regression-threshold-pct` sets the minimum relative delta for significance
  (default `5.0`).
- `--fail-on-regression` exits nonzero when the overall, any category, or any profile
  comparison is a statistically significant regression.
- `--fail-on-parity` exits nonzero on missing/extra IDs, status regressions, or metric
  mismatches. `--strict-parity` upgrades parity checks to require byte-for-byte
  `formatted_sha256` equality (missing hashes on either side count as mismatches) and
  implies parity gating; it requires output hashing to remain enabled.
- `--calibrate-out <path>` writes a copy of the suite with verified expected bounds
  for passing routes; add `--allow-partial-calibrate` to allow partial runs.

## 5. HTTP Runner & Interleaved A/B Binary Comparison (`scripts/run_route_suite.py`)

Runs the corpus against any BRouter-compatible HTTP server. With no `--url`, it
auto-starts a local `brouter serve` process (default `--bin target/release/brouter`,
`--port 17781`).

```bash
# Single-target HTTP run (auto-started local brouter serve)
python3 scripts/run_route_suite.py \
  --suite fixtures/route-suite/routes.json \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --preset quick --trials 3 --warmup all \
  --server-threads 4 --workers 1 \
  --timing-headers --keep-alive \
  --out /tmp/http-suite.json \
  --markdown-out /tmp/http-suite.md

# Interleaved A/B comparison of two binaries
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
```

Key options:

- `--baseline-bin` + `--candidate-bin` start both binaries on free local ports and
  run interleaved AB/BA requests per route and trial, with deterministic AB/BA order
  from `--seed` (`42` by default). `--baseline-url`
  + `--candidate-url` do the same against already-running servers. Both pairs must be
  supplied together and cannot be mixed.
- `--timing-headers` starts local servers with `--timing-headers` and parses
  `Server-Timing` phases (`parse`, `queue`, `profile`, `route`, `total`), deriving
  `server_ms` and `http_overhead_ms` from total request latency.
- `--keep-alive` (default) reuses thread-local HTTP connections; use
  `--no-keep-alive` to send `Connection: close`.
- `--server-threads` (alias `--threads`) sets worker threads; `--workers` sets
  concurrent HTTP client workers.
- `--cache-mode warm|tile-disabled|cold-process` (`tile-disabled` sets
  `--tile-cache-mb 0`; `cold-process` restarts local binaries per trial). Note the
  native runner's equivalent fresh-source mode is named `cold-source`.
- `--trials` (alias `--repeat`), `--warmup all|N`, `--tile-cache-mb`,
  `--timeout-secs`, `--hash-output`/`--no-hash-output`, `--fail-fast`, `--quiet`.
- Filters: `--preset`, `--stratified`, `--category`, `--profile`, `--tag`,
  `--offset`, `--id-prefix`, `--limit`, `--seed`, `--shuffle [seed]`.
- `--compare <previous.json>` compares a single-target run against a saved JSON
  report. A/B runs compare baseline vs candidate automatically.
- Comparison reports use paired bootstrap 95% confidence intervals and p-values with
  significance classifications/badges (`🟢 speedup`, `🔴 regression`, `⚪ noise`,
  `⚠️ insufficient data`).
- Gates: `--fail-on-regression` exits nonzero on a significant overall regression;
  `--fail-on-parity` exits nonzero on parity differences. `--strict-parity` enables
  byte-for-byte `formatted_sha256` parity comparison (pair it with `--fail-on-parity`
  to gate). `--regression-threshold-pct` defaults to `5.0`.

JSON reports are schema v2 with `mode: "single"` or `mode: "ab"`; Markdown reports
include metadata, tables by category/profile/distance bucket, stage timings, memory,
and comparison sections.

## 6. Head-to-Head vs Java BRouter (`scripts/bench_vs_java.py`)

Requires Docker (runs upstream Java BRouter in
`eclipse-temurin:21-jre-alpine` with `-Xmx512m` on the host network) and a directory
containing `brouter-1.7.10-all.jar` (`--java-dir`).

```bash
# Classic 32-case differential parity + performance matrix
python3 scripts/bench_vs_java.py \
  --rust-bin target/release/brouter \
  --java-dir /path/to/java-brouter \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --threads 4 --cold-starts 3 --concurrency-secs 6 \
  --out /tmp/java-bench.json --markdown-out /tmp/java-bench.md

# Corpus preset differential run with strict parity gate
python3 scripts/bench_vs_java.py \
  --rust-bin target/release/brouter \
  --java-dir /path/to/java-brouter \
  --suite fixtures/route-suite/routes.json --preset quick \
  --strict-parity \
  --out /tmp/java-quick.json --markdown-out /tmp/java-quick.md
```

What it measures:

- **Repeated cold starts** (`--cold-starts`, default `3`): process launch → first
  HTTP 200 route, randomized AB/BA order, median/IQR/min/max.
- **Differential parity**: default `classic-32` matrix (short, medium, long, profile,
  and feature cases) or corpus routes selected via `--suite` (optionally `--preset`;
  when `--preset` is given without `--suite`, `fixtures/route-suite/routes.json` is
  used if present). Non-GeoJSON routing corpus cases are skipped. Compares distance,
  filtered/plain ascend, cost, time, energy, voice hints, geometry distance metrics,
  and canonical geometry SHA-256.
- **Interleaved warm-cache latency**: randomized AB/BA trials (classic cases run 10
  short / 7 medium / 3 long; corpus cases run 3 normal, 2 long, 1 ultra) with paired
  bootstrap 95% CI, p-values, and significance badges.
- **Concurrent throughput**: two interleaved windows at 1, 4, and 8 workers
  with `--concurrency-secs` (default `6.0`) in total per side.
- **Memory**: idle, warm, steady median, and peak.
- **Parity gates**: length/cost within 0.25%, filtered/plain ascent within max(5 m,
  2%), energy within max(10 J, 3%), time within 3% (except `straight` cases), voice
  hints for `timode` cases, geometry median ≤ 350 m / max ≤ 1000 m, and canonical
  geometry SHA-256 match. `--strict-parity` exits nonzero on failures.
  `--skip-bench` skips the warm-cache latency and concurrent-throughput benchmarks
  (cold-start and parity measurements still run).
- Options: `--threads`, `--tile-cache-mb`, `--seed`, `--java-port`, `--rust-port`,
  `--profiles`, `--segments`, `--out`, `--markdown-out`.

## 7. Rust Microbenchmarks (Criterion)

All native workspace benchmark targets are declared with `harness = false`:

| Crate | Bench target | Focus |
|---|---|---|
| `brouter-codec` | `codec_bench` | `MicroCache2` build/encode/decode, Morton IDs, `StatBitReader`/`Writer`, `NoisyDiffCoder`, `TagValueCoder` |
| `brouter-util` | `util_bench` | CheapRuler geodesics, CRC32, bit/byte coders, `MixReader`, escaping, `ByteArrayUnifier` |
| `brouter-core` | `core_hot_bench` | Track formatters, voice hints, track post-processing, routing config/nogo-list lifecycle, climb detection |
| `brouter-core` | `nogo_bench` | Micro and end-to-end nogo-checking scenarios (supports filters like `-- circles`) |
| `brouter-expressions` | `expr_bench` | Profile compilation, cached/uncached way and node evaluation, lookup tables, program execution |
| `brouter-mapaccess` | `mapaccess_bench` | Multi-thread tile-cache contention, empty-tile fast path, waypoint snapping, `.rd5` diff/patch, `NodesCache` tile weaving |
| `brouter-mcp` | `mcp_bench` | Route summarization, JSON serialization, UI permalinks, Photon response parsing, geocode cache (no network I/O) |
| `brouter-server` | `routing_bench` | Node evaluation/crossing, Dreieich routing, `.rd5` verification, profile/cache concurrency, HTTP metadata, parameter parsing |
| `brouter-server` | `region_bench` | Routes and tours of 5 to 110 km on the made-up region of the routing harness, without map downloads |

```bash
cargo bench -p brouter-codec --bench codec_bench
cargo bench -p brouter-util --bench util_bench
cargo bench -p brouter-core --bench core_hot_bench
cargo bench -p brouter-core --bench nogo_bench
cargo bench -p brouter-expressions --bench expr_bench
cargo bench -p brouter-mapaccess --bench mapaccess_bench
cargo bench -p brouter-mcp --bench mcp_bench
cargo bench -p brouter-server --bench routing_bench
cargo bench -p brouter-server --bench region_bench
```

Save and compare a named Criterion baseline:

```bash
cargo bench -p brouter-core --bench core_hot_bench -- --save-baseline main
# ...make changes...
cargo bench -p brouter-core --bench core_hot_bench -- --baseline main
```

Criterion writes HTML reports and `estimates.json` under `target/criterion/`.

A new bench target needs no change to the `Dockerfile`. Add it to the table above and to
`route-suite-bench.yml`.

## 8. Map-Creator Pipeline Benchmark (`examples/bench_pipeline.rs`)

```bash
cargo build --release -p brouter-map-creator --example bench_pipeline

# Dreieich PBF pipeline (default 5 iterations)
./target/release/examples/bench_pipeline run-dreieich /tmp/dreieich-out 5 \
  --json-out /tmp/dreieich.json --verify-encoding

# Synthetic 4-tile regional PBF + 16 .hgt DEM benchmark
./target/release/examples/bench_pipeline generate /tmp/bench-work
./target/release/examples/bench_pipeline run-synthetic /tmp/bench-work /tmp/synthetic-out 3 \
  --json-out /tmp/synthetic.json --verify-encoding

# Compare against a previously saved JSON report
./target/release/examples/bench_pipeline run-synthetic /tmp/bench-work /tmp/synthetic-new 3 \
  --json-out /tmp/synthetic-new.json \
  --compare-baseline /tmp/synthetic.json \
  --verify-encoding
```

- Commands: `generate <work_dir>`, `run-dreieich <out_dir> [iters]` (default `5`),
  `run-synthetic <work_dir> <out_dir> [iters]` (default `3`).
- Flags: `--json-out <path>`, `--compare-baseline <path>`, `--verify-encoding`
  (skips the encoding check by default for speed).
- Generated synthetic fixture spans all four tiles (`E5_N45`, `E5_N50`, `E10_N45`,
  `E10_N50`) with ~427,000 nodes (many unroutable building/POI nodes), 4,900 road
  ways, 40,000 building polygons, 160 route relations, 60 turn restrictions, and 16
  SRTM3 `.hgt` files.
- Reports stage distributions (`profile_load`, `pass1_pbf`, `pass2_pbf`, `relations`,
  `indexing_dem`, `linking_encode`, `total`) as min/p25/median/p75/p95/max/IQR,
  counts, and per-iteration `VmRSS`/`VmHWM`.
- **RD5 digest repeatability**: every iteration computes a deterministic FNV-1a
  128-bit digest of each `.rd5` file with the 8-byte `creation_time` trailer zeroed.
  Any mismatch fails the run as non-deterministic.
- `--compare-baseline` requires identical normalized `.rd5` digests and prints
  per-stage median deltas.

## 9. Web UI Performance

Set up the browser tests as described in the
[browser test guide](../crates/brouter-ui/e2e/README.md), then run in `crates/brouter-ui/e2e`:

```bash
# With the old version, then with the new one
PERF_JSON_OUT=/tmp/frontend-perf-baseline.json npm run test:perf
PERF_JSON_OUT=/tmp/frontend-perf.json npm run test:perf

npm run perf:compare -- \
  --baseline /tmp/frontend-perf-baseline.json \
  --current /tmp/frontend-perf.json
```

The benchmark measures start-up, online routing, hovering over the elevation graph, offline
routing, and drawing on the map. The browser test guide explains the report and the limits.

## 10. CI Benchmark Workflow

Start it by hand under **Actions → Route Suite Benchmark → Run workflow**
([`route-suite-bench.yml`](../.github/workflows/route-suite-bench.yml)).

| Input | Default | Purpose |
|---|---|---|
| `preset` | `quick` | Corpus preset: `smoke` / `quick` / `medium` / `full` |
| `trials` | `2` | Trials per route (native + A/B runners) |
| `warmup` | `all` | Untimed warmup (`all` or count) |
| `threads` | `4` | Server/worker threads |
| `cache_mode` | `warm` | Native cache mode: `warm` / `tile-disabled` / `cold-source` |
| `category` | empty | Optional category filter |
| `profile` | empty | Optional profile filter |
| `baseline_run_id` | empty | Download `route-suite-benchmark-report` JSON/Markdown from a previous workflow run |
| `baseline_ref` | empty | Build a baseline git ref in `baseline-src/` and run an interleaved A/B comparison |
| `strict_parity` | `false` | Fail if any output differs by a byte |
| `fail_on_regression` | `false` | Gate on significant paired-bootstrap regression |
| `run_criterion` | `false` | Run optional Criterion microbenchmark job |
| `run_map_creator` | `false` | Run optional map-creator Dreieich benchmark job |

The run's summary page shows the reports. They are also kept as artifacts for 30 days:

| Artifact | Created |
|---|---|
| `route-suite-benchmark-report` | Always. Use the run's ID as `baseline_run_id` to compare a later run with it. |
| `route-suite-ab-report` | With `baseline_ref`. More reliable, because both versions run on the same machine in turns. |
| `criterion-benchmark-report` | With `run_criterion` |
| `map-creator-benchmark-report` | With `run_map_creator` |
