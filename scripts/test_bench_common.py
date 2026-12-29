#!/usr/bin/env python3
"""Unit tests for bench_common.py and CLI validation in run_route_suite.py."""

from __future__ import annotations

import json
import math
import statistics
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import bench_common as bc  # noqa: E402
import run_route_suite as rrs  # noqa: E402


class TestStatistics(unittest.TestCase):
    def test_quantile_linear_interpolation(self) -> None:
        vals = [1.0, 2.0, 3.0, 4.0]
        self.assertAlmostEqual(bc.quantile(vals, 0), 1.0)
        self.assertAlmostEqual(bc.quantile(vals, 25), 1.75)
        self.assertAlmostEqual(bc.quantile(vals, 50), 2.5)
        self.assertAlmostEqual(bc.quantile(vals, 75), 3.25)
        self.assertAlmostEqual(bc.quantile(vals, 100), 4.0)
        # Fraction form q in [0, 1]
        self.assertAlmostEqual(bc.quantile(vals, 0.5), 2.5)
        self.assertAlmostEqual(bc.quantile([42.0], 95), 42.0)
        self.assertAlmostEqual(bc.quantile([], 50), 0.0)

    def test_latency_stats(self) -> None:
        vals = [1.0, 2.0, 3.0, 4.0, 5.0]
        st = bc.latency_stats(vals)
        self.assertEqual(st["count"], 5)
        self.assertAlmostEqual(st["min"], 1.0)
        self.assertAlmostEqual(st["max"], 5.0)
        self.assertAlmostEqual(st["mean"], 3.0)
        self.assertAlmostEqual(st["median"], 3.0)
        self.assertAlmostEqual(st["p50"], 3.0)
        self.assertAlmostEqual(st["q25"], 2.0)
        self.assertAlmostEqual(st["q75"], 4.0)
        self.assertAlmostEqual(st["iqr"], 2.0)
        self.assertAlmostEqual(st["mad"], 1.0)
        self.assertAlmostEqual(st["stddev"], statistics.stdev(vals))
        self.assertAlmostEqual(st["cv"], statistics.stdev(vals) / 3.0 * 100.0)
        self.assertAlmostEqual(st["p90"], 4.6)
        self.assertAlmostEqual(st["p95"], 4.8)
        self.assertAlmostEqual(st["p99"], 4.96)
        self.assertEqual(set(st.keys()), {
            "count", "min", "mean", "median", "p50", "q25", "q75", "iqr",
            "mad", "stddev", "cv", "p90", "p95", "p99", "max",
        })
        empty = bc.latency_stats([])
        self.assertEqual(empty["count"], 0)
        self.assertEqual(empty["mean"], 0.0)

    def test_paired_bootstrap_and_classification(self) -> None:
        speedup_pairs = [(100.0, 50.0 + (i % 3)) for i in range(10)]
        boot = bc.paired_bootstrap_ci(speedup_pairs, n_resamples=500, seed=42)
        self.assertEqual(boot["n"], 10)
        self.assertLess(boot["pct_delta"], -40.0)
        self.assertLess(boot["ci_high_pct"], 0.0)
        self.assertLess(boot["p_value"], 0.05)
        self.assertEqual(
            bc.classify_change(
                boot["pct_delta"], boot["ci_low_pct"], boot["ci_high_pct"], boot["p_value"]
            ),
            "significant_speedup",
        )
        # Deterministic bootstrap with same seed.
        boot2 = bc.paired_bootstrap_ci(speedup_pairs, n_resamples=500, seed=42)
        self.assertEqual(boot["ci_low_pct"], boot2["ci_low_pct"])
        self.assertEqual(boot["ci_high_pct"], boot2["ci_high_pct"])

        regression_pairs = [(100.0, 120.0 + (i % 3)) for i in range(10)]
        boot_r = bc.paired_bootstrap_ci(regression_pairs, n_resamples=500, seed=1)
        self.assertEqual(
            bc.classify_change(
                boot_r["pct_delta"], boot_r["ci_low_pct"], boot_r["ci_high_pct"], boot_r["p_value"]
            ),
            "significant_regression",
        )

        noise_pairs = [(100.0, 101.0), (100.0, 99.0), (100.0, 100.5), (100.0, 99.5),
                       (100.0, 100.0), (100.0, 101.0), (100.0, 99.0), (100.0, 100.0)]
        boot_n = bc.paired_bootstrap_ci(noise_pairs, n_resamples=500, seed=7)
        self.assertEqual(
            bc.classify_change(
                boot_n["pct_delta"],
                boot_n["ci_low_pct"],
                boot_n["ci_high_pct"],
                boot_n["p_value"],
            ),
            "within_noise",
        )
        # Below threshold even if CI significant:
        self.assertEqual(
            bc.classify_change(-2.0, -3.0, -1.0, 0.001, threshold_pct=5.0),
            "within_noise",
        )
        # Empty / insufficient data:
        empty_boot = bc.paired_bootstrap_ci([])
        self.assertEqual(empty_boot["n"], 0)
        self.assertIsNone(empty_boot["pct_delta"])
        self.assertEqual(
            bc.classify_change(
                empty_boot["pct_delta"],
                empty_boot["ci_low_pct"],
                empty_boot["ci_high_pct"],
                empty_boot["p_value"],
            ),
            "insufficient_data",
        )


def _make_suite(n: int = 24) -> dict:
    cats = ["micro", "short", "medium", "long"]
    profs = ["trekking", "fastbike", "mtb"]
    routes = []
    for i in range(n):
        routes.append(
            {
                "id": f"route_{i:03d}",
                "category": cats[i % len(cats)],
                "profile": profs[i % len(profs)],
                "lonlats": "8.0,50.0|8.1,50.1",
                "params": {"format": "geojson"},
                "tags": [],
                "waypoints": 2,
                "beeline_m": 1000,
            }
        )
    return {"schema_version": 2, "name": "test-suite", "routes": routes}


class TestSelectionAndPresets(unittest.TestCase):
    def test_deterministic_shuffle(self) -> None:
        items = list(range(20))
        a = bc.deterministic_shuffle(items, seed=42)
        b = bc.deterministic_shuffle(items, seed=42)
        c = bc.deterministic_shuffle(items, seed=43)
        self.assertEqual(a, b)
        self.assertNotEqual(a, c)
        self.assertEqual(sorted(a), items)

    def test_stratified_sample_covers_all_strata(self) -> None:
        suite = _make_suite(24)
        cases = suite["routes"]
        sample = bc.stratified_sample(cases, 12, seed=42)
        self.assertEqual(len(sample), 12)
        strata = {(c["category"], c["profile"]) for c in sample}
        all_strata = {(c["category"], c["profile"]) for c in cases}
        self.assertEqual(strata, all_strata)
        # Deterministic across calls.
        self.assertEqual([c["id"] for c in sample], [c["id"] for c in bc.stratified_sample(cases, 12, seed=42)])
        # Small sample covers as many strata as possible.
        small = bc.stratified_sample(cases, len(all_strata), seed=7)
        self.assertEqual(len({(c["category"], c["profile"]) for c in small}), len(all_strata))
        self.assertEqual(len(bc.stratified_sample(cases, 100, seed=1)), len(cases))
        self.assertEqual(bc.stratified_sample(cases, 0, seed=1), [])

    def test_resolve_preset_named_alias_and_fallback(self) -> None:
        suite = _make_suite(24)
        suite["presets"] = {
            "quick": {"count": 6, "seed": 42, "description": "six"},
            "fast": "quick",
            "aliased": {"alias": "fast"},
            "full": {"count": None},
        }
        q = bc.resolve_preset(suite, "quick")
        self.assertEqual(len(q), 6)
        self.assertEqual(
            [c["id"] for c in bc.resolve_preset(suite, "fast")],
            [c["id"] for c in q],
        )
        self.assertEqual(
            [c["id"] for c in bc.resolve_preset(suite, "aliased")],
            [c["id"] for c in q],
        )
        self.assertEqual(len(bc.resolve_preset(suite, "full")), 24)
        with self.assertRaises(ValueError):
            bc.resolve_preset(suite, "does-not-exist")

        # Generator-style preset metadata: route_ids + aliases list, no explicit "fast" key.
        ids = [c["id"] for c in suite["routes"][:5]]
        gen_style = {
            "schema_version": 1,
            "routes": suite["routes"],
            "presets": {
                "quick": {
                    "description": "q",
                    "aliases": ["fast"],
                    "all": False,
                    "count": len(ids),
                    "route_ids": ids,
                },
                "full": {"aliases": [], "all": True, "count": 24, "route_ids": []},
            },
        }
        self.assertEqual([c["id"] for c in bc.resolve_preset(gen_style, "quick")], ids)
        self.assertEqual([c["id"] for c in bc.resolve_preset(gen_style, "fast")], ids)
        self.assertEqual(len(bc.resolve_preset(gen_style, "full")), 24)
        listed_gen = bc.list_presets(gen_style)
        self.assertEqual(listed_gen["fast"]["alias"], "quick")

        # Older v1 suite without presets uses deterministic built-in stratification.
        v1 = {"schema_version": 1, "routes": _make_suite(24)["routes"]}
        quick_v1 = bc.resolve_preset(v1, "quick")
        fast_v1 = bc.resolve_preset(v1, "fast")
        self.assertEqual(len(quick_v1), 24)  # count 100 > 24 routes => all
        self.assertEqual([c["id"] for c in fast_v1], [c["id"] for c in quick_v1])
        smoke = bc.resolve_preset(v1, "smoke")
        self.assertEqual(len(smoke), 20)
        self.assertEqual(len(bc.resolve_preset(v1, "smoke")), len(smoke))

    def test_list_presets(self) -> None:
        suite = _make_suite(6)
        suite["presets"] = {"quick": {"count": 2, "description": "q"}, "fast": "quick"}
        listed = bc.list_presets(suite)
        self.assertIn("quick", listed)
        self.assertEqual(listed["fast"]["alias"], "quick")


class TestHashingAndTiming(unittest.TestCase):
    def test_parse_server_timing(self) -> None:
        hdr = "parse;dur=0.12, queue;dur=0.01, profile;dur=0.05, route;dur=4.32, total;dur=4.51"
        parsed = bc.parse_server_timing(hdr)
        self.assertEqual(parsed, {
            "parse": 0.12,
            "queue": 0.01,
            "profile": 0.05,
            "route": 4.32,
            "total": 4.51,
        })
        self.assertEqual(bc.parse_server_timing(""), {})
        # Descriptions and quoted values are tolerated.
        parsed2 = bc.parse_server_timing('db;desc="DB; query";dur=12.5, cache;desc=x')
        self.assertEqual(parsed2, {"db": 12.5})

    def test_canonical_geometry_sha256(self) -> None:
        fc1 = {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {},
                    "geometry": {
                        "type": "LineString",
                        "coordinates": [[8.1234561, 50.1234561], [8.2, 50.2]],
                    },
                }
            ],
        }
        fc2 = {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"x": 1},
                    "geometry": {
                        "type": "LineString",
                        "coordinates": [[8.1234564, 50.1234564], [8.2, 50.2]],
                    },
                }
            ],
        }
        fc3 = {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {},
                    "geometry": {
                        "type": "LineString",
                        "coordinates": [[8.3, 50.3], [8.2, 50.2]],
                    },
                }
            ],
        }
        h1 = bc.canonical_geometry_sha256(fc1)
        h2 = bc.canonical_geometry_sha256(fc2)
        h3 = bc.canonical_geometry_sha256(fc3)
        self.assertIsNotNone(h1)
        self.assertEqual(h1, h2)  # rounded to 5 decimals
        self.assertNotEqual(h1, h3)
        point = {"type": "Point", "coordinates": [8.0, 50.0]}
        self.assertIsNotNone(bc.canonical_geometry_sha256(point))
        multi = {
            "type": "MultiLineString",
            "coordinates": [[[8.0, 50.0], [8.1, 50.1]], [[8.2, 50.2], [8.3, 50.3]]],
        }
        self.assertIsNotNone(bc.canonical_geometry_sha256(multi))
        self.assertIsNone(bc.canonical_geometry_sha256({"type": "FeatureCollection", "features": []}))
        self.assertEqual(bc.sha256_bytes(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")

    def test_process_memory_sampler_off_or_on_linux(self) -> None:
        sampler = bc.ProcessMemorySampler(999_999_999, interval_s=0.01)
        sampler.mark_idle()
        sampler.mark_warm()
        stats = sampler.stop()
        self.assertEqual(stats["samples"], 0)
        self.assertIsNone(stats["idle_mb"])
        self.assertIsNone(stats["peak_mb"])
        if Path("/proc/self/status").is_file():
            own = bc.ProcessMemorySampler(__import__("os").getpid(), interval_s=0.01)
            own.mark_idle()
            own.mark_warm()
            st = own.stop()
            self.assertGreater(st["samples"], 0)
            self.assertGreater(st["peak_mb"], 0.0)
            self.assertGreater(st["hwm_mb"], 0.0)
            self.assertEqual(set(st.keys()), {
                "idle_mb", "warm_mb", "steady_median_mb", "peak_mb", "hwm_mb", "samples"
            })


def _result(
    rid: str,
    latency: float,
    *,
    category: str = "medium",
    profile: str = "trekking",
    ok: bool = True,
    distance_m: int = 5000,
    ascend_m: int = 100,
    plain_ascend_m: int = 120,
    cost: int = 1000,
    time_s: float = 300.0,
    energy_j: float = 50000.0,
    voice_hints: int = 3,
    track_points: int = 100,
    geometry_sha256: str | None = "geom-a",
    formatted_sha256: str | None = "fmt-a",
    trial: int = 0,
) -> dict:
    return {
        "id": rid,
        "category": category,
        "profile": profile,
        "waypoints": 2,
        "beeline_m": 4000,
        "ok": ok,
        "error": None if ok else "boom",
        "latency_ms": latency,
        "trial": trial,
        "round": trial,
        "distance_m": distance_m,
        "ascend_m": ascend_m,
        "plain_ascend_m": plain_ascend_m,
        "cost": cost,
        "time_s": time_s,
        "energy_j": energy_j,
        "track_points": track_points,
        "voice_hints": voice_hints,
        "output_bytes": 1000,
        "geometry_sha256": geometry_sha256,
        "formatted_sha256": formatted_sha256,
    }


def _report(results: list[dict]) -> dict:
    grouped = rrs.summarize_results_grouped(results)
    return {
        "schema_version": 2,
        "suite_name": "unit-suite",
        "target": "http://127.0.0.1:1234",
        "overall": grouped["overall"],
        "by_category": grouped["by_category"],
        "by_profile": grouped["by_profile"],
        "by_distance_bucket": grouped["by_distance_bucket"],
        "server_memory_mb": {
            "idle_mb": 10.0,
            "warm_mb": 20.0,
            "steady_median_mb": 21.0,
            "peak_mb": 25.0,
            "hwm_mb": 26.0,
            "samples": 10,
        },
        "stage_timings": {
            "server_ms": {"count": len(results), "mean_ms": 5.0, "p50_ms": 4.0, "p95_ms": 8.0, "p99_ms": 9.0},
            "route_ms": {"count": len(results), "mean_ms": 3.0, "p50_ms": 2.5, "p95_ms": 5.0, "p99_ms": 6.0},
        },
        "results": results,
    }


class TestAggregationAndComparison(unittest.TestCase):
    def test_aggregate_by_route_id_no_duplicate_overwrite(self) -> None:
        results = [
            _result("r1", 10.0, trial=0),
            _result("r1", 30.0, trial=1),
            _result("r2", 20.0, trial=0, ok=True),
            _result("r2", 40.0, trial=1, ok=False),
        ]
        agg = bc.aggregate_by_route_id(results)
        self.assertEqual(set(agg.keys()), {"r1", "r2"})
        self.assertAlmostEqual(agg["r1"]["latency_ms"], 20.0)  # median, not last (30)
        self.assertEqual(agg["r1"]["trial_count"], 2)
        self.assertAlmostEqual(agg["r1"]["pass_rate"], 1.0)
        self.assertTrue(agg["r1"]["ok"])
        self.assertAlmostEqual(agg["r2"]["latency_ms"], 30.0)
        self.assertAlmostEqual(agg["r2"]["pass_rate"], 0.5)
        self.assertFalse(agg["r2"]["ok"])
        self.assertEqual(agg["r2"]["error"], "boom")

    def test_compare_reports_missing_extra_status_and_parity(self) -> None:
        base_results = []
        cand_results = []
        for i in range(8):
            base_results.append(_result(f"r{i}", 100.0 + i, category="short" if i < 4 else "long"))
            cand_results.append(_result(f"r{i}", 50.0 + i, category="short" if i < 4 else "long"))
        # Multi-trial duplicate for r0: median should not be the overwritten last value.
        base_results.append(_result("r0", 102.0, trial=1))
        cand_results.append(_result("r0", 52.0, trial=1))
        base_results.append(_result("missing_in_cand", 80.0))
        cand_results.append(_result("extra_in_cand", 80.0))
        # Status regression on r7 and parity diffs on r1.
        cand_results[-2:] = cand_results[-2:]  # no-op keep lengths clear
        base_results.append(_result("status_reg", 50.0))
        cand_results.append(_result("status_reg", 50.0, ok=False))
        base_results.append(_result("parity_reg", 60.0))
        cand_results.append(_result("parity_reg", 60.0, geometry_sha256="geom-b", formatted_sha256="fmt-b"))

        baseline = _report(base_results)
        candidate = _report(cand_results)
        cmp = bc.compare_reports(baseline, candidate, regression_threshold_pct=5.0)

        self.assertIn("missing_in_cand", cmp["missing_ids"])
        self.assertIn("extra_in_cand", cmp["extra_ids"])
        reg_ids = [r["id"] for r in cmp["status_regressions"]]
        self.assertIn("status_reg", reg_ids)
        fields = {(d["id"], d["field"]) for d in cmp["parity_diffs"]}
        self.assertIn(("parity_reg", "geometry_sha256"), fields)
        self.assertNotIn(("parity_reg", "formatted_sha256"), fields)
        # exact parity adds formatted hash diff.
        cmp_exact = bc.compare_reports(baseline, candidate, exact_parity=True)
        fields_exact = {(d["id"], d["field"]) for d in cmp_exact["parity_diffs"]}
        self.assertIn(("parity_reg", "formatted_sha256"), fields_exact)
        self.assertEqual(cmp["overall"]["classification"], "significant_speedup")
        self.assertEqual(cmp["overall"]["n"], 9)  # r0..r7 + parity_reg (status_reg candidate failed)
        self.assertIn("short", cmp["by_category"])
        self.assertIn("long", cmp["by_category"])
        self.assertIn("by_profile", cmp)
        self.assertIn("by_distance_bucket", cmp)
        self.assertTrue(cmp["top_improvements"])
        self.assertLess(cmp["top_improvements"][0]["pct_delta"], 0)

    def test_render_markdown_report_smoke(self) -> None:
        base_results = [_result(f"r{i}", 100.0 + i) for i in range(8)]
        cand_results = [_result(f"r{i}", 80.0 + i) for i in range(8)]
        baseline = _report(base_results)
        candidate = _report(cand_results)
        cmp = bc.compare_reports(baseline, candidate)
        candidate["comparison"] = cmp
        md = bc.render_markdown_report(candidate, cmp)
        for expected in (
            "# BRouter Route Suite Benchmark",
            "## Metadata",
            "## Headline Summary",
            "## Comparison",
            "## By Category",
            "## By Profile",
            "## By Distance Bucket",
            "## Memory",
            "## Stage Timings",
            "## Parity",
            "## Top 10 Regressions",
            "## Top 10 Improvements",
            "🟢 speedup",
            "MiB",
        ):
            self.assertIn(expected, md)

        # Combined A/B report smoke check.
        ab = {
            "schema_version": 2,
            "mode": "ab",
            "suite_name": "unit-suite",
            "baseline": baseline,
            "candidate": candidate,
            "comparison": cmp,
            "overall": candidate["overall"],
            "by_category": candidate["by_category"],
            "by_profile": candidate["by_profile"],
        }
        md_ab = bc.render_markdown_report(ab, cmp)
        self.assertIn("Head-to-head interleaved A/B", md_ab)
        self.assertIn("Baseline", md_ab)
        self.assertIn("Candidate", md_ab)

        # Noise/regression badge rendering.
        self.assertIn("🔴 regression", bc.render_markdown_report(
            candidate,
            {"overall": {"classification": "significant_regression", "pct_delta": 12.0,
                         "ci_low_pct": 5.0, "ci_high_pct": 20.0, "p_value": 0.01,
                         "baseline_median_ms": 100.0, "candidate_median_ms": 112.0, "n": 8},
             "parity_diffs": [], "missing_ids": [], "extra_ids": [], "status_regressions": []},
        ))
        self.assertIn("⚪ noise", bc.render_markdown_report(
            candidate,
            {"overall": {"classification": "within_noise", "pct_delta": 1.0,
                         "ci_low_pct": -2.0, "ci_high_pct": 4.0, "p_value": 0.5,
                         "baseline_median_ms": 100.0, "candidate_median_ms": 101.0, "n": 8},
             "parity_diffs": [], "missing_ids": [], "extra_ids": [], "status_regressions": []},
        ))


class TestValidationAndCLI(unittest.TestCase):
    def test_validate_and_extract_rejects_unknown_format(self) -> None:
        case = {
            "params": {"format": "bogus"},
            "waypoints": 2,
            "expected": {},
        }
        ok, err, metrics = rrs.validate_and_extract(case, b"whatever")
        self.assertFalse(ok)
        self.assertIn("unsupported", (err or "").lower())

    def test_validate_and_extract_geojson_and_gpx(self) -> None:
        case = {
            "params": {"format": "geojson"},
            "waypoints": 2,
            "expected": {"min_points": 2, "min_distance_m": 100, "max_distance_m": 100000},
        }
        fc = {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {
                        "track-length": 1000.4,
                        "filtered ascend": 10.6,
                        "plain-ascend": 12.2,
                        "cost": 500,
                        "total-time": 123.456,
                        "total-energy": 9999.5,
                        "voicehints": ["a", "b"],
                    },
                    "geometry": {
                        "type": "LineString",
                        "coordinates": [[8.0, 50.0], [8.01, 50.01]],
                    },
                }
            ],
        }
        ok, err, m = rrs.validate_and_extract(case, json.dumps(fc).encode())
        self.assertTrue(ok, err)
        self.assertEqual(m["distance_m"], 1000)
        self.assertAlmostEqual(m["time_s"], 123.456)
        self.assertAlmostEqual(m["energy_j"], 9999.5)
        self.assertIsNotNone(m["geometry_sha256"])
        gpx_case = {
            "params": {"format": "gpx"},
            "waypoints": 2,
            "expected": {"min_points": 2, "min_distance_m": 10, "max_distance_m": 1000000},
        }
        gpx = (
            '<?xml version="1.0"?><gpx><trk><trkseg>'
            '<trkpt lat="50.0" lon="8.0"></trkpt>'
            '<trkpt lat="50.01" lon="8.01"></trkpt>'
            "</trkseg></trk></gpx>"
        )
        ok, err, m = rrs.validate_and_extract(gpx_case, gpx.encode())
        self.assertTrue(ok, err)
        self.assertEqual(m["track_points"], 2)
        self.assertGreater(m["distance_m"], 1000)
        # malformed / empty trkpt rejected
        ok, err, _ = rrs.validate_and_extract(gpx_case, b"<gpx><trk></trk></gpx>")
        self.assertFalse(ok)
        # BRouter CSV uses integer microdegrees for Longitude/Latitude
        csv_case = {
            "params": {"format": "csv"},
            "waypoints": 2,
            "expected": {"min_points": 2, "min_distance_m": 100, "max_distance_m": 50000},
        }
        csv_body = (
            "Longitude\tLatitude\tElevation\tDistance\tCostPerKm\tElevCost\tTurnCost\tNodeCost\tInitialCost\tWayTags\tNodeTags\n"
            "11575425\t48137208\t519\t0\t1000\t0\t0\t0\t0\thighway=residential\t\n"
            "11585425\t48147208\t520\t1340\t1000\t0\t0\t0\t0\thighway=residential\t\n"
        )
        ok, err, m = rrs.validate_and_extract(csv_case, csv_body.encode())
        self.assertTrue(ok, err)
        self.assertEqual(m["track_points"], 2)
        self.assertGreater(m["distance_m"], 1000)

    def test_cli_rejects_negative_values(self) -> None:
        suite_path = SCRIPTS_DIR.parent / "fixtures" / "route-suite" / "routes.json"
        if not suite_path.is_file():
            suite_path = SCRIPTS_DIR / "nonexistent.json"
        for flag in ("--limit", "--offset", "--stratified", "--trials"):
            with self.subTest(flag=flag):
                proc = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPTS_DIR / "run_route_suite.py"),
                        "--suite",
                        str(suite_path),
                        flag,
                        "-1",
                    ],
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(proc.returncode, 0)
                out = proc.stderr + proc.stdout
                self.assertTrue(">=" in out or "> 0" in out or "must be" in out, out)

    def test_cli_list_presets(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "suite.json"
            suite = _make_suite(6)
            suite["presets"] = {
                "smoke": {"count": 2, "description": "smoke"},
                "quick": {"count": 4},
                "fast": "quick",
            }
            p.write_text(json.dumps(suite), encoding="utf-8")
            proc = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "run_route_suite.py"),
                    "--suite",
                    str(p),
                    "--list-presets",
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("smoke", proc.stdout)
            self.assertIn("quick", proc.stdout)
            self.assertIn("fast", proc.stdout)
            self.assertIn("alias -> quick", proc.stdout)


if __name__ == "__main__":
    unittest.main()
