#!/usr/bin/env python3
"""Unit tests for bench_common.py and CLI validation in run_route_suite.py."""

from __future__ import annotations

import json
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
import bench_vs_java as bvj  # noqa: E402
import run_route_suite as rrs  # noqa: E402
from unittest import mock  # noqa: E402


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

    def test_verdicts_match_the_vectors_shared_with_rust(self) -> None:
        keys = [f"{m}_{k}" for m in ("total", "geomean") for k in ("change_pct", "ci_low_pct", "ci_high_pct")]
        cases = json.loads((SCRIPTS_DIR / "bench_verdict_vectors.json").read_text(encoding="utf-8"))
        for case in cases:
            pairs = [(b, c) for n, b, c in case["groups"] for _ in range(n)]
            got = bc.compare_latencies(pairs)
            self.assertEqual(got["verdict"], case["verdict"], case["name"])
            for key, expected in zip(keys, case["expected"]):
                self.assertAlmostEqual(got[key], expected, places=6, msg=case["name"])
        self.assertEqual(bc.compare_latencies([])["verdict"], "inconclusive")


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

    def test_presets_come_from_the_suite(self) -> None:
        suite = _make_suite(6)
        ids = [c["id"] for c in suite["routes"][:3]]
        suite["presets"] = {
            "quick": {"aliases": ["fast"], "route_ids": ids, "count": 3},
            "full": {"all": True},
        }
        self.assertEqual([c["id"] for c in bc.resolve_preset(suite, "fast")], ids)
        self.assertEqual(len(bc.resolve_preset(suite, "full")), 6)
        with self.assertRaises(ValueError):
            bc.resolve_preset(suite, "smoke")
        self.assertEqual(bc.list_presets(suite)["fast"]["alias"], "quick")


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
        self.assertAlmostEqual(agg["r2"]["latency_ms"], 20.0)  # failed trial (40.0) excluded
        self.assertEqual(agg["r2"]["passed_trials"], 1)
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
        self.assertEqual(cmp["overall"]["verdict"], "faster")
        self.assertEqual(cmp["overall"]["n_pairs"], 9)  # r0..r7 + parity_reg (status_reg candidate failed)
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
            "🟢 faster",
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

        slower = bc.compare_reports(candidate, baseline)
        self.assertIn("🔴 slower", bc.render_markdown_report(candidate, slower))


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

    def test_gates_without_a_baseline_are_an_error(self) -> None:
        for flags in (["--fail-on-regression"], ["--fail-on-parity"], ["--strict-parity"]):
            with self.subTest(flags=flags):
                proc = subprocess.run(
                    [sys.executable, str(SCRIPTS_DIR / "run_route_suite.py"), *flags],
                    capture_output=True,
                    text=True,
                    cwd=SCRIPTS_DIR.parent,
                )
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertIn("need a baseline", proc.stderr)

    def test_route_cache_flag_only_for_binaries_that_have_it(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            binary = Path(td) / "brouter"
            for help_text, expected in (("--route-cache-mb <MB>", ["--route-cache-mb", "0"]), ("--threads", [])):
                binary.write_text(f"#!/bin/sh\necho '{help_text}'\n", encoding="utf-8")
                binary.chmod(0o755)
                self.assertEqual(bc.route_cache_off_args(binary), expected)

    def test_cli_list_presets(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "suite.json"
            suite = _make_suite(6)
            suite["presets"] = {
                "smoke": {"count": 2, "description": "smoke"},
                "quick": {"count": 4, "aliases": ["fast"]},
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


class TestStatsAndSuiteRigor(unittest.TestCase):
    def test_failed_trial_excluded_and_nondeterminism_detected(self) -> None:
        results = [
            _result("det", 10.0, trial=0, ok=True),
            _result("det", 0.0, trial=1, ok=False),
            _result("det", 20.0, trial=2, ok=True),
            _result("all_fail", 0.0, trial=0, ok=False),
            _result("all_fail", 5.0, trial=1, ok=False),
            _result("nondet", 15.0, trial=0, distance_m=5000, cost=1000, geometry_sha256="h1"),
            _result("nondet", 16.0, trial=1, distance_m=5050, cost=1010, geometry_sha256="h2"),
        ]
        agg = bc.aggregate_by_route_id(results)
        self.assertAlmostEqual(agg["det"]["latency_ms"], 15.0)
        self.assertEqual(agg["det"]["trial_latencies_ms"], [10.0, 20.0])
        self.assertFalse(agg["det"]["nondeterministic"])
        self.assertEqual(agg["det"]["nondeterministic_trials"], 0)

        self.assertAlmostEqual(agg["all_fail"]["latency_ms"], 2.5)
        self.assertFalse(agg["all_fail"]["ok"])

        self.assertTrue(agg["nondet"]["nondeterministic"])
        self.assertEqual(agg["nondet"]["nondeterministic_trials"], 1)
        self.assertEqual(
            set(agg["nondet"]["nondeterministic_fields"]),
            {"distance_m", "cost", "geometry_sha256"},
        )

    def test_paired_trials_bootstrap_seed_and_ess(self) -> None:
        # Construct multi-trial data where shared drift affects both baseline and candidate
        # equally within each trial, while candidate is consistently ~10% faster.
        base_results = []
        cand_results = []
        drift = [0.7, 1.0, 1.4, 1.8]
        for i in range(6):
            for t, factor in enumerate(drift):
                b = (10.0 + i) * factor
                c = b * 0.9
                base_results.append(_result(f"r{i}", b, trial=t))
                cand_results.append(_result(f"r{i}", c, trial=t))
        baseline = _report(base_results)
        candidate = _report(cand_results)

        cmp_a = bc.compare_reports(baseline, candidate, seed=101)
        cmp_b = bc.compare_reports(baseline, candidate, seed=101)
        self.assertEqual(cmp_a["seed"], 101)
        self.assertEqual(cmp_a["paired_trials"], cmp_b["paired_trials"])
        pt = cmp_a["paired_trials"]
        self.assertIsNotNone(pt)
        self.assertEqual(pt["n_routes"], 6)
        self.assertEqual(pt["n_trial_pairs"], 24)
        self.assertAlmostEqual(pt["geomean_change_pct"], -10.0, places=4)
        self.assertEqual(pt["verdict"], "faster")

        # ESS: uniform weights -> ESS == n; heavily skewed weights -> ESS < 0.5 * n.
        self.assertAlmostEqual(bc.effective_sample_size([10.0] * 10), 10.0, places=6)
        skewed = [1000.0] + [1.0] * 9
        ess_skewed = bc.effective_sample_size(skewed)
        self.assertLess(ess_skewed, 2.0)

        skew_base = _report([_result(f"s{i}", w, trial=0) for i, w in enumerate(skewed)])
        skew_cand = _report([_result(f"s{i}", w * 0.95, trial=0) for i, w in enumerate(skewed)])
        skew_cmp = bc.compare_reports(skew_base, skew_cand, seed=7)
        self.assertAlmostEqual(skew_cmp["overall"]["effective_sample_size"], ess_skewed, places=5)
        skew_md = bc.render_markdown_report(skew_cand, skew_cmp)
        self.assertIn("ESS ", skew_md)

    def test_compare_reports_seed_threads_through(self) -> None:
        base_results = [_result(f"r{i}", 100.0 + (i % 3) * 10.0) for i in range(12)]
        cand_results = [_result(f"r{i}", 95.0 + (i % 5) * 8.0) for i in range(12)]
        c1 = bc.compare_reports(_report(base_results), _report(cand_results), seed=1)
        c2 = bc.compare_reports(_report(base_results), _report(cand_results), seed=2)
        self.assertEqual(c1["seed"], 1)
        self.assertEqual(c2["seed"], 2)
        self.assertNotEqual(
            (c1["overall"]["total_ci_low_pct"], c1["overall"]["total_ci_high_pct"]),
            (c2["overall"]["total_ci_low_pct"], c2["overall"]["total_ci_high_pct"]),
        )

    def test_asymmetric_hash_output_parity_guard(self) -> None:
        base_results = [_result("r1", 50.0, geometry_sha256="abc", formatted_sha256="fmt1")]
        cand_results = [_result("r1", 48.0, geometry_sha256=None, formatted_sha256=None)]
        baseline = _report(base_results)
        baseline["hash_output"] = True
        candidate = _report(cand_results)
        candidate["hash_output"] = False

        cmp = bc.compare_reports(baseline, candidate, exact_parity=False)
        self.assertTrue(cmp["hash_comparison_skipped"])
        self.assertEqual(cmp["parity_total"], 0)
        md = bc.render_markdown_report(candidate, cmp)
        self.assertIn("hash comparison skipped", md.lower())

        # Strict parity still flags missing hashes.
        cmp_strict = bc.compare_reports(baseline, candidate, exact_parity=True)
        fields = {d["field"] for d in cmp_strict["parity_diffs"]}
        self.assertIn("geometry_sha256", fields)
        self.assertIn("formatted_sha256", fields)

    def test_markdown_no_duplicate_metadata_and_rich_ab_diffs(self) -> None:
        base_results = [_result(f"r{i}", 100.0 + i, category="short") for i in range(4)]
        cand_results = [_result(f"r{i}", 80.0 + i, category="short") for i in range(4)]
        baseline = _report(base_results)
        candidate = _report(cand_results)
        candidate["workers"] = 4
        candidate["wall_time_secs"] = 1.23
        candidate["routes_per_sec"] = 3.25
        candidate["server_memory_mb"]["peak_mb"] = 30.0
        candidate["stage_timings"]["server_ms"]["p50_ms"] = 6.0
        md_single = bc.render_markdown_report(candidate)
        for label in ("| Client workers |", "| Wall time (s) |", "| Throughput (req/s) |"):
            self.assertEqual(md_single.count(label), 1, f"duplicate row {label} in:\n{md_single}")

        # Missing groups must render n/a, not fake 0/N.
        cmp = bc.compare_reports(baseline, candidate)
        sparse_cand = dict(candidate)
        sparse_cand["by_category"] = {}
        md_sparse = bc.render_markdown_report(sparse_cand, cmp)
        self.assertIn("| short | n/a |", md_sparse)
        self.assertNotIn("| short | 0/", md_sparse)

        # Comparison group table + A/B Memory & Stage Timings delta columns.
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
        self.assertIn("Geomean Δ%", md_ab)
        self.assertIn("Geomean 95% CI", md_ab)
        self.assertIn("| Δ |", md_ab)
        self.assertIn("| Δ% |", md_ab)
        self.assertIn("+5.0 MiB", md_ab)  # peak 25.0 -> 30.0
        self.assertIn("| Stage | Base p50 | Cand p50 | Δ ms | Δ% | Base p95 | Cand p95 | p95 Δ% |", md_ab)
        self.assertIn("| server_ms | 4.00 ms | 6.00 ms | +2.00 | +50.0% |", md_ab)

    def test_route_cache_off_args_caches_and_handles_oserror(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            binary = Path(td) / "brouter-cached"
            binary.write_text("#!/bin/sh\necho '--route-cache-mb <MB>'\n", encoding="utf-8")
            binary.chmod(0o755)
            bc._ROUTE_CACHE_OFF_CACHE.clear()
            with mock.patch("bench_common.subprocess.run") as mrun:
                mrun.return_value = subprocess.CompletedProcess([], 0, stdout="--route-cache-mb <MB>\n", stderr="")
                self.assertEqual(bc.route_cache_off_args(binary), ["--route-cache-mb", "0"])
                self.assertEqual(bc.route_cache_off_args(binary), ["--route-cache-mb", "0"])
                self.assertEqual(mrun.call_count, 1)
            missing = Path(td) / "does-not-exist"
            self.assertEqual(bc.route_cache_off_args(missing), [])
            bc._ROUTE_CACHE_OFF_CACHE.clear()
            with mock.patch("bench_common.subprocess.run", side_effect=subprocess.TimeoutExpired(["x"], 30)):
                self.assertEqual(bc.route_cache_off_args(binary), [])

    def test_cold_process_memory_sampler_restart_aggregation(self) -> None:
        agg = bc.aggregate_memory_stats([
            {"idle_mb": 10.0, "warm_mb": 12.0, "steady_median_mb": 15.0, "peak_mb": 20.0, "hwm_mb": 21.0, "samples": 4},
            {"idle_mb": 14.0, "warm_mb": 16.0, "steady_median_mb": 19.0, "peak_mb": 28.0, "hwm_mb": 30.0, "samples": 6},
            {"idle_mb": None, "warm_mb": None, "steady_median_mb": None, "peak_mb": None, "hwm_mb": None, "samples": 0},
        ])
        self.assertEqual(agg["samples"], 10)
        self.assertAlmostEqual(agg["idle_mb"], 12.0)
        self.assertAlmostEqual(agg["warm_mb"], 14.0)
        self.assertAlmostEqual(agg["steady_median_mb"], 17.0)
        self.assertAlmostEqual(agg["peak_mb"], 28.0)
        self.assertAlmostEqual(agg["hwm_mb"], 30.0)

        # Verify run_single_target restarts ProcessMemorySampler on each cold-process trial
        # and cleans up tmp_dir on restart while recording warmup=0.
        with tempfile.TemporaryDirectory() as td:
            tmp_dirs = [Path(td) / "srv0", Path(td) / "srv1"]
            for d in tmp_dirs:
                d.mkdir()
            pids = [1001, 1002]
            started_pids: list[int] = []

            class FakeProc:
                def __init__(self, pid: int) -> None:
                    self.pid = pid

                def poll(self):
                    return None

            servers = [
                rrs.ServerProcess(FakeProc(pids[0]), tmp_dirs[0], tmp_dirs[0] / "err.log", "http://127.0.0.1:1"),
                rrs.ServerProcess(FakeProc(pids[1]), tmp_dirs[1], tmp_dirs[1] / "err.log", "http://127.0.0.1:2"),
            ]
            srv_iter = iter(servers)

            class FakeSampler:
                def __init__(self, pid: int, interval_s: float = 0.05) -> None:
                    self.pid = pid
                    started_pids.append(pid)

                def mark_idle(self):
                    return 10.0

                def mark_warm(self):
                    return 12.0

                def stop(self):
                    idx = pids.index(self.pid)
                    return {
                        "idle_mb": 10.0 + idx * 2,
                        "warm_mb": 12.0 + idx * 2,
                        "steady_median_mb": 15.0 + idx * 5,
                        "peak_mb": 20.0 + idx * 10,
                        "hwm_mb": 21.0 + idx * 11,
                        "samples": 5,
                    }

            args = rrs.build_arg_parser().parse_args([
                "--cache-mode", "cold-process",
                "--trials", "2",
                "--warmup", "all",
                "--quiet",
            ])
            case = {
                "id": "r1",
                "category": "short",
                "profile": "trekking",
                "lonlats": "8.0,50.0|8.1,50.1",
                "waypoints": 2,
                "beeline_m": 1000,
                "params": {"format": "geojson"},
            }
            with mock.patch.object(rrs, "start_local_server", side_effect=lambda *a, **kw: next(srv_iter)), \
                 mock.patch.object(rrs, "ProcessMemorySampler", FakeSampler), \
                 mock.patch.object(rrs.ServerProcess, "stop", lambda self: None), \
                 mock.patch.object(rrs, "run_one", return_value=rrs.make_result(case, True, None, 10.0)):
                report, fails, code = rrs.run_single_target(args, [case], "s", None, None, [])
            self.assertEqual(code, 0)
            self.assertEqual(fails, 0)
            self.assertEqual(started_pids, pids)
            self.assertEqual(report["warmup"], 0)
            self.assertEqual(report["server_memory_mb"]["samples"], 10)
            self.assertEqual(report["server_memory_mb"]["peak_mb"], 30.0)
            self.assertEqual(report["server_memory_mb"]["hwm_mb"], 32.0)
            self.assertFalse(tmp_dirs[0].exists())
            self.assertFalse(tmp_dirs[1].exists())

    def test_validate_and_extract_non_dict_json_guard(self) -> None:
        for mode in ("0", "2", "3"):
            for payload in (b"[1, 2, 3]", b'"hello"', b"42", b"null"):
                with self.subTest(mode=mode, payload=payload):
                    case = {"params": {"format": "geojson", "engineMode": mode}, "waypoints": 2, "expected": {}}
                    ok, err, _ = rrs.validate_and_extract(case, payload)
                    self.assertFalse(ok)
                    self.assertIn("object", (err or "").lower())

    def test_bench_vs_java_cos_lat_and_extract_props_guard(self) -> None:
        # 1 degree longitude at equator (~111320m) vs 60 deg N (~55660m)
        eq = bvj.geometry_metrics([[0.0, 0.0]], [[1.0, 0.0]])
        hi = bvj.geometry_metrics([[0.0, 60.0]], [[1.0, 60.0]])
        self.assertAlmostEqual(eq["median_dist_m"], 111320.0, delta=5.0)
        self.assertAlmostEqual(hi["median_dist_m"], 55660.0, delta=5.0)

        for bad in ([], "str", 123, None, {}, {"features": []}, {"features": [None]}):
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    bvj.extract_props(bad)

        md = bvj.render_java_markdown({
            "meta": {"suite": "classic-32"},
            "cold_first_hit": [
                {"case": "frankfurt_city", "category": "short", "rust_ms": 12.3, "java_ms": 45.6, "speedup": 3.71},
            ],
        })
        self.assertIn("## Cold First-Hit Latency", md)
        self.assertIn("frankfurt_city", md)
        self.assertIn("3.71x", md)

    def test_single_missing_hash_does_not_disable_hash_parity(self) -> None:
        base = {
            "hash_output": True,
            "results": [
                {"id": "a", "category": "short", "profile": "trekking", "ok": True, "latency_ms": 10.0, "geometry_sha256": "aaa"},
                {"id": "b", "category": "short", "profile": "trekking", "ok": True, "latency_ms": 10.0, "geometry_sha256": "bbb"},
            ],
        }
        cand = {
            "hash_output": True,
            "results": [
                {"id": "a", "category": "short", "profile": "trekking", "ok": True, "latency_ms": 10.0, "geometry_sha256": None},
                {"id": "b", "category": "short", "profile": "trekking", "ok": True, "latency_ms": 10.0, "geometry_sha256": "xxx"},
            ],
        }
        comp = bc.compare_reports(base, cand)
        self.assertFalse(comp["hash_comparison_skipped"])
        diff_ids = [d["id"] for d in comp["parity_diffs"] if d["field"] == "geometry_sha256"]
        self.assertEqual(diff_ids, ["a", "b"])


if __name__ == "__main__":
    unittest.main()
