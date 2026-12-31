# Route suite

`routes.json` has **1,528 routes** in Central Europe (tiles `E5_N45`, `E5_N50`, `E10_N45`, `E10_N50`). They serve as a functional test and as a benchmark, for this server and for any other BRouter-compatible one. To run benchmarks, see the [benchmarking guide](../../docs/benchmarking.md).

## Contents

| Category | Routes | Covers |
|---|---:|---|
| `micro` | 115 | 0.2–2 km: dense city streets, bridges, parks |
| `short` | 185 | 2–15 km: commutes, foothill climbs |
| `medium` | 188 | 15–60 km: between towns, low mountains |
| `long` | 138 | 60–200 km: across tile borders, Alpine passes |
| `ultra` | 47 | 200–600 km: across countries and all four tiles |
| `multi_step` | 202 | 3 to 32 stops, straight sections, meeting points, closed loops |
| `profile_matrix` | 180 | The same 12 connections with each of the 15 profiles |
| `alternatives` | 98 | `alternativeidx` 1 to 3 |
| `nogos` | 118 | Circles, polygons and polylines to avoid, with and without weight |
| `profile_overrides` | 68 | Changed settings with `profile:<key>=<value>` |
| `formats_and_hints` | 89 | All output formats, `timode` 0 to 9, `heading`, `pois`, waypoint export |
| `roundtrip` | 56 | Loops with different radii, directions and numbers of points |
| `point_query` | 44 | Elevation (`engineMode=2`) and road data (`engineMode=3`) for 1 to 15 points |

The tag `nogo_stress` marks 60 routes with many areas to avoid. The profiles `rail` and `river` are left out, because they analyse networks and are not meant for travel.

The presets `smoke` (32 routes), `quick` (84), `medium` (301) and `full` select fixed parts of the suite.

## Test

`cargo test --workspace` checks the file itself: structure, parameters and profiles. To calculate all routes and compare them with the expected distances, [download the four tiles](../../docs/benchmarking.md#2-tile-setup) to `segments-full/` and run:

```bash
cargo test --release -p brouter-server --test route_suite -- --ignored --nocapture
```

## Change the suite

`routes.json` is generated. Do not edit it by hand; change `scripts/generate_route_suite.py` and run:

```bash
# Write the file, and keep the expected distances of routes that still exist
python3 scripts/generate_route_suite.py \
  --out fixtures/route-suite/routes.json \
  --preserve-expected-from fixtures/route-suite/routes.json

# Check that the file matches the generator
python3 scripts/generate_route_suite.py --check fixtures/route-suite/routes.json

# Show the number of routes per category, profile and preset
python3 scripts/generate_route_suite.py --summary
```

New routes have no expected distances yet. The native runner measures them and writes a copy of the suite:

```bash
cargo run --release -p brouter-server --example route_suite -- \
  --preset full --allow-partial-calibrate \
  --calibrate-out /tmp/calibrated-routes.json
```

With `--allow-partial-calibrate`, routes that fail keep their old values. Without it, one failed route stops the calibration. Check the differences, then copy the result over `routes.json`.
