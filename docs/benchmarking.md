# Benchmarking Guide

This guide is the single entry point for measuring, comparing, and regression-testing
the performance of `brouter-rust`. It covers the route-suite corpus, native and HTTP
runners, head-to-head Java comparison, Criterion microbenchmarks, the map-creator
pipeline, the Web UI performance suite, and the CI benchmark workflow.

## Did my change break, slow down, or bloat anything?

```bash
cargo test --workspace                    # correct?       about 1 minute, no downloads
scripts/fetch_test_segments.sh            # once, about 760 MB of maps
scripts/compare_routes.sh --speed         # same real routes, and no slower? about 5 minutes
```

The second command compares the working tree with the commit where the branch left `main` and
ends with a clear answer. Pull requests run both. What is protected, and by what:

| What | Check | Fails if |
|---|---|---|
| Routes, times, energy, turn instructions, output files | `routing_harness` test, stored answers | anything changes |
| Cheapest route | `routing_harness` test, second search algorithm on five regions | the cost is not the lowest possible |
| Agreement with the original BRouter | `routing_harness` test, stored answers of Java BRouter 1.7.10 | the original finds a better route, or other numbers on the same path |
| Routes on real roads | `scripts/compare_routes.sh`, Route Comparison workflow | anything changes, without the label `routes-change` |
| CPU work | `--speed`, Route Comparison workflow | 0.5 % more cold+1st or warm instructions in total, or 2 % for one kind of route, without the label `slower-ok` |
| Memory | `route_memory` test; `--speed` with real maps | 3 % more memory or allocations on the made-up map; 10 % more peak memory on real ones |
| Map reading | `route_memory` test | 3 % more tiles or bytes read |
| Road ratings from profiles | `reference_evaluator` test, second evaluator | any value differs |
| Damaged map files | `damaged_maps` test | a crash, an endless search, huge allocations, or wrong data without an error |
| Server under load: queue, time limits, cancelling, caches | `service_limits` test | a worker is lost, a cache stops working, a limit is ignored |
| Memory leaks and limits | `soak_memory` test | memory grows from round to round, or uploaded profiles take more than their limit |
| Download size of the web app | CI, web UI job | above the limits in `ci.yml` |

Times are not on this list on purpose. On a shared machine they vary by 10 % and more between two
runs of the same program. The number of executed instructions varies by about 0.02 %.

### Expected routes

`fixtures/golden/routes.json` has one line per request: distance, cost, ascent, time, energy,
number of points and turns, and hashes of the path and of the whole response. The requests in
`crates/brouter-server/tests/routing_harness/cases.rs` cover 15 profiles, alternatives, avoided
areas, all output formats and turn instruction modes, tours, round trips, profile settings,
motorway exits, a roundabout with separate lanes, finer height data, and stops in odd places or a
little beside the route. They run with the map in memory, with a large and a tiny tile cache, from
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
BRouter, which do not always find the optimum. Four more regions, built from other seeds, catch
mistakes that need an arrangement of roads the main region lacks.

### The original BRouter

`fixtures/golden/java.json` has the answers of the original BRouter 1.7.10 to the same requests, so
the comparison runs without Java. Both programs differ in known ways, listed at the top of
`java.rs`. The test therefore checks what must hold anyway: every stop is placed at least as close,
no route costs more than 1 % more (3 % for alternatives), and on the same path the distance, the
number of points and the turn instructions are equal and time and energy agree. After adding requests, ask Java again:

```bash
scripts/record_java_answers.py            # needs Docker, takes about a minute
```

### Memory

`fixtures/golden/route-memory.json` has the peak memory, the allocated bytes, the number of
allocations, and the map tiles and bytes read for ten routes. These numbers do not depend on how
fast or busy a machine is. The test fails if one of them grows by more than 3 %. If a number
gets better, accept it so that the gain is kept:

```bash
cargo test -p brouter-server --test route_memory -- --ignored accept_current_memory
```

For the real-map route suite, `examples/route_suite.rs` always emits deterministic tile I/O and
micro-tile cache counters (`tile_io`), and `--features alloc-stats` adds the same deterministic
allocation, allocated-byte, and peak-live-heap counters per route and in aggregate (see section 4).
Use those to confirm whether a change actually allocated more or read more tiles when process-level
`VmHWM` fluctuates by a few percent.

### Real roads and speed

```bash
scripts/compare_routes.sh                         # routes only
scripts/compare_routes.sh --speed                 # also instructions, time, and memory
scripts/compare_routes.sh --preset full v1.3.0    # all 1,528 routes against a release
```

The script builds both versions, calculates the same routes with both, and fails if an answer
differs in a single byte. With `--speed` it also runs 25 routes of all kinds in
[valgrind](https://valgrind.org) (Cachegrind) and compares executed instructions. Install valgrind
for this (`apt install valgrind`); without it, only times are compared, and these are only as good
as the machine is idle.

How `scripts/compare_speed.py` keeps measurements accurate and fast:

- **Cold vs. warm instruction split (`--warm-split` / `--no-warm-split`, default on):** for each
  category, Cachegrind runs `--trials 1` (cold startup, `lookups.dat`, profile compile, tile decode,
  and first route) and `--trials 2` (same process, warm tile cache and compiled profiles). The
  difference `Ir(trials=2) - Ir(trials=1)` isolates steady-state warm per-pass routing and
  formatting, canceling startup and cold I/O overhead. Both cold+1st and warm totals are gated
  (0.5 % overall, 2 % per category).
- **Zero hashing waste:** when both `route_suite` binaries advertise `--no-hash-output`, it is
  passed automatically so double JSON parsing and SHA-256 hashing are excluded from instruction and
  timing measurements. `route_suite` also skips spawning `git`/`rustc` when no JSON or Markdown
  output is requested.
- **Cache simulation (`--cache-sim off|sample|full`, default `sample`):** runs a single
  Cachegrind `--cache-sim=yes` pass per side in parallel with pinned geometry
  (`--I1=32768,8,64 --D1=32768,8,64 --LL=8388608,16,64`). `sample` covers 5 representative routes
  (`short`, `medium`, `long`, `nogos`, `profile_matrix`, excluding `ultra`). It reports `Ir`,
  `D refs`, `I1 misses`, `D1 misses`, `LL misses`, and **Est. cycles**
  (`(Ir + D_refs) + 4*(I1_misses + D1_misses) + 30*(LLi_misses + LLd_misses)`, equivalently
  `L1_hits + 5*LL_hits + 35*RAM_hits` from the `gungraun` / `iai-callgrind` / Pythonspeed model).
  Cache simulation is **informational only** and does not fail the PR gate.
- **Reports:** writes both `speed.md` and machine-readable `speed.json` (and CI uploads them with
  `report.md` as the `route-comparison-report` artifact).

Times in the output give a hint. To be sure, run it on an idle machine with `--rounds 20`, and see
the benchmarks below for single functions.

The Route Comparison workflow runs the same script for every pull request that touches routing. If a
difference is intended, add the label `routes-change` or `slower-ok`. The label stays visible, so
the review sees that something changed on purpose.

## 1. Quick-Reference Decision Table

| Change area | Minimum recommended benchmark | Also useful |
|---|---|---|
| Routing hot path (`brouter-core` A*, models, no-gos, formatters, climb detection) | `cargo bench -p brouter-core --bench core_hot_bench` and `cargo bench -p brouter-core --bench nogo_bench` | Native `route_suite --preset smoke` / `quick`; `run_route_suite.py` interleaved A/B |
| Server, HTTP API, caching, profile store, parameter parsing | Native `route_suite --preset quick --cache-mode warm` and `--cache-mode cold-source` | `cargo run --release -p brouter-server --example service_bench`; `cargo bench -p brouter-service --bench service_bench`; `cargo bench -p brouter-server --bench routing_bench` |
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

`scripts/fetch_test_segments.sh` builds `brouter`, downloads any missing tiles
into `<dir>` (or `$BROUTER_SEGMENTS_DIR`, defaulting to `segments-full/`), and
verifies them. Inside a linked git worktree, if the main checkout already has
all four intact tiles in `segments-full/`, it skips re-downloading them unless
`CI` is set or `--force` is passed.

When `--segments` is omitted, `scripts/compare_routes.sh` searches for all four
required tiles in this order:

1. `$BROUTER_SEGMENTS_DIR`
2. `<repo-root>/segments-full`
3. `<main-worktree>/segments-full` (linked git worktrees)
4. `${XDG_CACHE_HOME:-$HOME/.cache}/brouter-rust/segments-full`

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
- `--threads 1` measures sequential latency on a single thread; `>1` measures concurrent
  throughput and lets an extra thread search later legs of a route.
- `--json-out` writes schema v2 JSON; `--markdown-out` writes the Markdown summary.
- `--timeout-ms`, `--fail-fast`, `--quiet`, `--hash-output` (default enabled) and
  `--no-hash-output` are also available.

Reports include pass/fail counts, throughput, latency dispersion (mean, median/p50,
IQR, MAD, stddev, CV, p90/p95/p99, min/max), **stage timings** (`parse_ms`,
`profile_ms`, `route_ms`, `format_ms`, `total_ms` means/medians), **memory** (idle,
warm, steady median, peak, and `VmHWM`), **deterministic tile I/O and cache stats**
(`tiles_read`, `bytes_read` in compressed `.rd5` bytes across all requested tiles including
cache hits, `tile_cache_hits`, `tile_cache_misses`, `tile_cache_evictions`,
`tile_cache_entries`, `tile_cache_used_bytes`, and `tile_cache_hit_rate_pct`, measured
after warmup; multi-threaded runs produce approximate totals because of concurrent cache
timing), plus breakdowns by category, profile, and distance bucket.

### Deterministic allocation and peak live heap (`--features alloc-stats`)

Process-level `VmHWM` fluctuates by ±3–4% across identical runs because of allocator retention,
OS paging, and thread timing. To measure exact, reproducible allocation counts, allocated bytes,
and peak live heap bytes on real-map routes (using the same `peakmem-alloc` + `stats_alloc`
global allocator setup as `tests/route_memory.rs`, without changing the default `mimalloc`
benchmark build), enable the opt-in `alloc-stats` feature with `--threads 1`:

```bash
cargo run --release -p brouter-server --example route_suite --features alloc-stats -- \
  --suite fixtures/route-suite/routes.json \
  --segments segments-full \
  --profiles fixtures/profiles2 \
  --preset smoke --threads 1 --warmup all \
  --json-out /tmp/route-suite-alloc.json \
  --markdown-out /tmp/route-suite-alloc.md
```

- With `--threads 1`, the background RSS sampler thread is disabled during measurement so no
  off-thread `/proc/self/status` reads pollute the counters. Each `RouteResult` records
  `alloc: { allocations, allocated_bytes, peak_live_bytes }` for the route execution and
  formatting window, and the report adds `alloc: { total_allocations, total_allocated_bytes,
  max_peak_live_bytes, median_allocated_bytes, median_peak_live_bytes }`.
- With `--threads > 1`, per-route and peak-live-heap numbers are not isolated across threads, so
  `route_suite` omits per-route `alloc` entries and emits only approximate process-wide
  `total_allocations` and `total_allocated_bytes` (use `--threads 1` for strictly deterministic
  counts).
- `--compare-baseline` prints `Δ` / `Δ%` tables for `tile_io` and `alloc` only when both reports
  include them, share the same `threads`, `trials`, `cache_mode`, `tile_cache_mib`, `warmup`, and
  route IDs, and have zero failed routes (otherwise printing `not comparable: <reason>`). Zero-to-nonzero
  deltas display `n/a` instead of `+0.00%`.
- Because `alloc-stats` replaces `mimalloc` with `stats_alloc<System>`, do not use an
  `alloc-stats` build to compare wall-clock latency or throughput against normal builds.

### Baseline comparison and gates

```bash
./target/release/examples/route_suite \
  --preset quick --trials 3 --warmup all --threads 4 \
  --compare-baseline /tmp/route-suite-baseline.json \
  --strict-parity --fail-on-regression \
  --json-out /tmp/route-suite-new.json \
  --markdown-out /tmp/route-suite-new.md
```

- `--compare-baseline <json>` (accepts schema v1 or v2 reports) takes the median of each route's
  trials and compares two numbers: the total time of all routes, and the geometric mean of the
  change per route. Each comes with a 95 % interval (2,000 bootstrap resamples of routes, seeded by
  `--seed`). The first catches a few slow routes getting slower, the second many fast ones. It also
  reports the top 10 changes, missing or extra routes, and functional parity.
- The verdict is `slower` or `faster` if the interval of either number excludes 0 and the change is
  at least `--regression-threshold-pct` (default `5.0`), `inconclusive` if the interval is wider
  than that, and `same` otherwise. `run_route_suite.py` and `bench_vs_java.py` use the same rules;
  `scripts/bench_verdict_vectors.json` keeps the implementations in step.
- `--fail-on-regression` exits nonzero if the overall verdict is `slower`. Results per category and
  profile are only information. All gates need `--compare-baseline`.
- `--fail-on-parity` exits nonzero on missing/extra IDs, status regressions, or metric
  mismatches. `--strict-parity` upgrades parity checks to require byte-for-byte
  `formatted_sha256` equality (missing hashes on either side count as mismatches) and
  implies parity gating; it requires output hashing to remain enabled.
- `--calibrate-out <path>` writes a copy of the suite with verified expected bounds
  for passing routes; add `--allow-partial-calibrate` to allow partial runs.

## 5. HTTP Runner & Interleaved A/B Binary Comparison (`scripts/run_route_suite.py`)

Runs the corpus against any BRouter-compatible HTTP server. With no `--url`, it
auto-starts a local `brouter serve` process (default `--bin target/release/brouter`) on a free
port. The server runs without its cache for finished routes, so repeated requests are really
calculated again. If you start a server yourself for `--url`, give it `--route-cache-mb 0`.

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
  `--tile-cache-mb 0` for auto-started local servers; `cold-process` restarts local
  binaries per trial, suppresses warmup and records `warmup: 0`, and aggregates RSS
  samples across restarted PIDs). Note the native runner's equivalent fresh-source
  mode is named `cold-source`.
- `--trials` (alias `--repeat`), `--warmup all|N`, `--tile-cache-mb`,
  `--timeout-secs`, `--hash-output`/`--no-hash-output`, `--fail-fast`, `--quiet`.
- Filters: `--preset`, `--stratified`, `--category`, `--profile`, `--tag`,
  `--offset`, `--id-prefix`, `--limit`, `--seed`, `--shuffle [seed]`.
- `--compare <previous.json>` compares a single-target run against a saved JSON
  report. A/B runs compare baseline vs candidate automatically. Multi-trial reports
  with matching `(route_id, trial)` passing rows also include a two-level paired
  bootstrap (`paired_trials`, seeded by `--seed`) that keeps AB/BA trial pairs
  together so shared drift cancels inside each ratio. Comparison reports also compute
  Kish's effective sample size (`ESS = (Σ bᵢ)² / Σ bᵢ²`) for the weighted total time
  change and flag it in Markdown when `ESS < 0.5 × n`. Failed trials are excluded
  from route latency medians when at least one trial succeeded, repeated OK trials
  are checked for output non-determinism, and asymmetric `--no-hash-output` comparisons
  skip hash diffs instead of emitting false mismatches.
- `--baseline-profiles` gives the baseline its own profiles, for a change that includes profiles.
- Gates, all of which need a baseline: `--fail-on-regression` exits nonzero if the overall verdict
  is `slower` (see section 4), `--fail-on-parity` on parity differences. `--strict-parity` requires
  the same response byte for byte and implies `--fail-on-parity`.
  `--regression-threshold-pct` defaults to `5.0`.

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

# Corpus preset
python3 scripts/bench_vs_java.py \
  --rust-bin target/release/brouter \
  --java-dir /path/to/java-brouter \
  --suite fixtures/route-suite/routes.json --preset quick \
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
  short / 7 medium / 3 long; corpus cases run 3 normal, 2 long, 1 ultra), judged as in section 4.
- **Concurrent throughput**: two interleaved windows at 1, 4, and 8 workers
  with `--concurrency-secs` (default `6.0`) in total per side.
- **Memory**: idle, warm, steady median, and peak.
- **Parity gates**: length/cost within 0.25%, filtered/plain ascent within max(5 m,
  2%), energy within max(10 J, 3%), time within 3% (except `straight` cases), voice
  hints for `timode` cases, geometry median ≤ 350 m / max ≤ 1000 m, and canonical
  geometry SHA-256 match. The script exits nonzero on failures; `--no-strict-parity` tolerates
  parity differences, but not failed requests.
  `--skip-bench` skips the warm-cache latency and concurrent-throughput benchmarks
  (cold-start and parity measurements still run).
- Options: `--threads`, `--tile-cache-mb`, `--bench-runs`, `--warmup-runs`, `--seed`,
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
| `brouter-service` | `service_bench` | Request classification, `RouteService` cache hit/miss/disabled lookups, eviction churn, `cache_stats` snapshots |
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
cargo bench -p brouter-service --bench service_bench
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

### Multi-threaded `brouter-service` Concurrency Benchmark (`examples/service_bench.rs`)

Measures multi-threaded `RouteService`, `WorkerPool`, and `RouteCache` behavior directly (zero
HTTP overhead), including `RouteCacheStats` counters (hit rate, evictions, compactions),
`RoutedJob::queue_time`, and duplicate-burst coalescing ratio (`requests / engine_executions`):

```bash
# Default synthetic 4-tile world (no map downloads required)
cargo run --release -p brouter-server --example service_bench -- \
  --json-out /tmp/service-bench-synthetic.json \
  --markdown-out /tmp/service-bench-synthetic.md

# Real .rd5 tiles (save a baseline in the same mode before comparing)
cargo run --release -p brouter-server --example service_bench -- \
  --segments segments-full --profiles fixtures/profiles2 \
  --threads 1,2,4,8 --burst 16 \
  --json-out /tmp/service-bench-segments-base.json

cargo run --release -p brouter-server --example service_bench -- \
  --segments segments-full --profiles fixtures/profiles2 \
  --threads 1,2,4,8 --burst 16 \
  --compare-baseline /tmp/service-bench-segments-base.json
```

Scenarios (`--scenario <name|all>`):

- `scaling_uncached`: Distinct routes across `--threads` with `route_cache_bytes = 0`.
- `scaling_route_cache_hot`: Fixed hot working set with warm `RouteCache` (exposes mutex contention, `spawn_blocking` overhead, and LRU order-queue compactions triggered by repeated hits).
- `mixed_hit_miss_evict`: 70% hot / 30% unique uncached routes under a tight byte budget forcing steady byte-budget eviction churn.
- `duplicate_burst_cold`: Barrier-released burst of `--burst` identical uncached requests against a cold cache (quantifies redundant engine executions and coalescing ratio).
- `express_lane_isolation`: Heavy multi-stop jobs continuously saturating normal permits while `JobClass::Express` queries arrive concurrently.

Flags: `--synthetic` (default), `--segments <dir>`, `--profiles <dir>`, `--suite <path>`,
`--scenario <name|all>`, `--threads <csv>`, `--iterations <n>`, `--burst <k>`,
`--json-out <path>`, `--markdown-out <path>`, `--compare-baseline <path>`.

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
# With the old version, then with the new one (PERF_SAMPLES=10 for tight bootstrap 95% CIs)
PERF_JSON_OUT=/tmp/frontend-perf-baseline.json PERF_SAMPLES=10 npm run test:perf
PERF_JSON_OUT=/tmp/frontend-perf.json PERF_SAMPLES=10 npm run test:perf

npm run perf:compare -- \
  --baseline /tmp/frontend-perf-baseline.json \
  --current /tmp/frontend-perf.json \
  --markdown-out /tmp/frontend-perf-diff.md

# Compare WASM/UI bundle-size-v1 artifacts (raw, gzip-9, brotli-9)
npm run perf:compare -- \
  --bundle-before /tmp/bundle-size-baseline.json \
  --bundle-after /tmp/bundle-size.json \
  --markdown-out /tmp/bundle-size-diff.md
```

The benchmark measures start-up, online routing, hovering over the elevation graph, offline
routing, drawing on the map, and Chromium CDP heap/DOM/layout/style/script counters. Reports
are written to `PERF_JSON_OUT` (with `FRONTEND_PERF_OUT` accepted as a fallback), even if a
late assertion fails, and include `samples` arrays for deterministic bootstrap 95% CIs
(same SplitMix64 + verdict rules as `scripts/bench_verdict_vectors.json`). CI uploads both
`frontend-perf.json` and `bundle-size.json` as workflow artifacts. The browser test guide
explains the report and the limits.

## 10. CI Benchmark Workflow

Start it by hand under **Actions → Route Suite Benchmark → Run workflow**
([`route-suite-bench.yml`](../.github/workflows/route-suite-bench.yml)). It is for detailed
numbers; the checks for pull requests are in
[the overview](#did-my-change-break-slow-down-or-bloat-anything).

| Input | Default | Purpose |
|---|---|---|
| `preset` | `quick` | Corpus preset: `smoke` / `quick` / `medium` / `full` |
| `trials` | `2` | Trials per route (native + A/B runners) |
| `warmup` | `all` | Untimed warmup (`all` or count) |
| `threads` | `4` | Server/worker threads |
| `cache_mode` | `warm` | `warm` / `tile-disabled` / `cold-source` (in the HTTP A/B step, maps to `--cache-mode cold-process --tile-cache-mb 0`, distinct from native per-route `cold-source`) |
| `category` | empty | Optional category filter |
| `profile` | empty | Optional profile filter |
| `baseline_ref` | empty | Build a baseline git ref in `baseline-src/` and run an interleaved A/B comparison |
| `strict_parity` | `false` | Require the same output byte for byte (needs `baseline_ref`) |
| `fail_on_regression` | `false` | Fail if the overall verdict is `slower` (needs `baseline_ref`) |
| `run_criterion` | `false` | Run optional Criterion microbenchmark job |
| `run_map_creator` | `false` | Run optional map-creator Dreieich benchmark job |

The run's summary page shows the reports. They are also kept as artifacts for 30 days:

| Artifact | Created |
|---|---|
| `route-suite-benchmark-report` | Always |
| `route-suite-ab-report` | With `baseline_ref`. Both versions run on the same machine in turns. |
| `criterion-benchmark-report` | With `run_criterion` |
| `map-creator-benchmark-report` | With `run_map_creator` |
