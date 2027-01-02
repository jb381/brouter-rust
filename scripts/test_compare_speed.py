#!/usr/bin/env python3
"""Unit tests for scripts/compare_speed.py."""

from __future__ import annotations

import contextlib
import io
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SCRIPTS_DIR = pathlib.Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import compare_speed as cs  # noqa: E402


SAMPLE_CG_NO_SIM = """==12345== Cachegrind, a cache and branch-prediction profiler
==12345== I   refs:      1,234,567,890
"""

SAMPLE_CG_WITH_SIM = """==12345== Cachegrind, a cache and branch-prediction profiler
==12345== I   refs:      1,234,567,890
==12345== I1  misses:        1,234,567
==12345== LLi misses:          123,456
==12345== I1  miss rate:          0.10%
==12345== LLi miss rate:          0.01%
==12345==
==12345== D   refs:        456,789,012  (300,000,000 rd   + 156,789,012 wr)
==12345== D1  misses:        2,345,678  (  1,500,000 rd   +     845,678 wr)
==12345== LLd misses:          234,567  (    150,000 rd   +      84,567 wr)
==12345== D1  miss rate:           0.5% (        0.5%     +         0.5%  )
==12345== LLd miss rate:           0.1% (        0.1%     +         0.1%  )
"""


def _fake_suite() -> dict:
    return {
        "schema_version": 2,
        "name": "fake",
        "routes": [
            {
                "id": rid,
                "category": rid.split("_")[0],
                "profile": "trekking",
                "lonlats": "8.0,50.0|8.1,50.1",
            }
            for rid in cs.ROUTES
        ],
        "presets": {"smoke": {"route_ids": [cs.ROUTES[0]]}},
    }


def _cg_stderr(ir: int, *, cache_sim: bool = False, d1m: int = 1000, llm: int = 100) -> str:
    if not cache_sim:
        return f"==1== I   refs:      {ir:,}\n"
    d_refs = ir // 3
    return (
        f"==1== I   refs:      {ir:,}\n"
        f"==1== I1  misses:        {d1m // 2:,}\n"
        f"==1== LLi misses:          {llm // 2:,}\n"
        f"==1== D   refs:        {d_refs:,}  ({d_refs // 2:,} rd   + {d_refs - d_refs // 2:,} wr)\n"
        f"==1== D1  misses:        {d1m:,}  ({d1m // 2:,} rd   + {d1m - d1m // 2:,} wr)\n"
        f"==1== LLd misses:          {llm:,}  ({llm // 2:,} rd   + {llm - llm // 2:,} wr)\n"
    )


class TestCompareSpeedHelpers(unittest.TestCase):
    def test_parse_cachegrind_stats_no_sim(self) -> None:
        stats = cs.parse_cachegrind_stats(SAMPLE_CG_NO_SIM)
        self.assertEqual(stats, {"ir": 1_234_567_890})

    def test_parse_cachegrind_stats_with_sim(self) -> None:
        stats = cs.parse_cachegrind_stats(SAMPLE_CG_WITH_SIM)
        self.assertEqual(
            stats,
            {
                "ir": 1_234_567_890,
                "i1_misses": 1_234_567,
                "lli_misses": 123_456,
                "d_refs": 456_789_012,
                "d1_misses": 2_345_678,
                "lld_misses": 234_567,
            },
        )

    def test_parse_cachegrind_stats_missing_ir_raises(self) -> None:
        with self.assertRaises(ValueError):
            cs.parse_cachegrind_stats("no valgrind output here")

    def test_estimated_cycles_matches_hit_latency_model(self) -> None:
        stats = cs.parse_cachegrind_stats(SAMPLE_CG_WITH_SIM)
        got = cs.estimated_cycles(stats)
        l1_m = stats["i1_misses"] + stats["d1_misses"]
        ll_m = stats["lli_misses"] + stats["lld_misses"]
        l1_hits = (stats["ir"] + stats["d_refs"]) - l1_m
        ll_hits = l1_m - ll_m
        ram_hits = ll_m
        expected_hits_model = l1_hits + 5 * ll_hits + 35 * ram_hits
        self.assertEqual(got, expected_hits_model)

    def test_compute_warm_split(self) -> None:
        split = cs.compute_warm_split(100_000, 140_000)
        self.assertEqual(
            split,
            {
                "cold_plus_first": 100_000,
                "total_2": 140_000,
                "warm": 40_000,
                "cold_overhead": 60_000,
            },
        )
        # Edge cases: warm <= 0
        for total_2 in (100_000, 90_000):
            bad = cs.compute_warm_split(100_000, total_2)
            self.assertIsNone(bad["warm"])
            self.assertIsNone(bad["cold_overhead"])

    def test_safe_percent_and_formatters(self) -> None:
        self.assertAlmostEqual(cs.safe_percent(100.0, 105.0), 5.0)
        self.assertIsNone(cs.safe_percent(0.0, 10.0))
        self.assertIsNone(cs.safe_percent(-1.0, 10.0))
        self.assertIsNone(cs.safe_percent(None, 10.0))
        self.assertIsNone(cs.safe_percent(10.0, None))
        self.assertEqual(cs.format_pct(None), "n/a")
        self.assertEqual(cs.format_ir(850_000), "850.0 k")
        self.assertEqual(cs.format_ir(123_456_789), "123.5 M")
        self.assertEqual(cs.format_ir(None), "n/a")

    def test_select_routes_reports_missing_and_duplicates(self) -> None:
        suite = _fake_suite()
        suite["routes"].pop()
        with self.assertRaises(SystemExit) as ctx:
            cs.select_routes(suite, cs.ROUTES, "suite.json")
        self.assertIn(cs.ROUTES[-1], str(ctx.exception))
        self.assertIn("missing", str(ctx.exception))

        dup_suite = _fake_suite()
        dup_suite["routes"].append(dict(dup_suite["routes"][0]))
        with self.assertRaises(SystemExit) as ctx2:
            cs.select_routes(dup_suite, cs.ROUTES, "suite.json")
        self.assertIn(cs.ROUTES[0], str(ctx2.exception))
        self.assertIn("duplicates", str(ctx2.exception))

    def test_supports_no_hash_output(self) -> None:
        with mock.patch.object(
            cs.subprocess,
            "run",
            return_value=subprocess.CompletedProcess([], 0, stdout="--no-hash-output", stderr=""),
        ):
            self.assertTrue(cs.supports_no_hash_output("/bin/fake"))
        with mock.patch.object(
            cs.subprocess,
            "run",
            return_value=subprocess.CompletedProcess([], 0, stdout="--threads", stderr=""),
        ):
            self.assertFalse(cs.supports_no_hash_output("/bin/fake"))


class TestCompareSpeedMain(unittest.TestCase):
    def _run_main(
        self,
        extra_args: list[str],
        *,
        before_help: str = "--no-hash-output",
        after_help: str = "--no-hash-output",
        warm_delta_pct: float = 0.0,
        cache_sim_miss_mult: float = 1.0,
        hwm_mb: float = 0.0,
        empty_latencies: bool = False,
    ) -> tuple[int, dict, str, list[list[str]]]:
        seen_cmds: list[list[str]] = []
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            suite_path = root / "routes.json"
            suite_path.write_text(json.dumps(_fake_suite()), encoding="utf-8")
            out_dir = root / "nested" / "out"  # intentionally non-existent

            def fake_run(cmd, **_kwargs):
                seen_cmds.append(list(cmd))
                if cmd[-1] == "--help":
                    txt = before_help if "before" in cmd[0] else after_help
                    return subprocess.CompletedProcess(cmd, 0, stdout=txt, stderr="")
                if cmd[0] == "valgrind":
                    self.assertEqual(cmd.count("--suite"), 1, f"duplicate --suite in {cmd}")
                    is_after = any("after" in part for part in cmd)
                    if "--cache-sim=yes" in cmd:
                        mult = cache_sim_miss_mult if is_after else 1.0
                        stderr = _cg_stderr(
                            50_000_000,
                            cache_sim=True,
                            d1m=int(100_000 * mult),
                            llm=int(10_000 * mult),
                        )
                        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr=stderr)
                    trials = int(cmd[cmd.index("--trials") + 1])
                    base_cold = 10_000_000
                    base_warm = 5_000_000
                    warm = int(base_warm * (1.0 + warm_delta_pct / 100.0)) if is_after else base_warm
                    ir = base_cold + (warm if trials == 2 else 0)
                    return subprocess.CompletedProcess(cmd, 0, stdout="", stderr=_cg_stderr(ir))
                if "--json-out" in cmd:
                    report_path = pathlib.Path(cmd[cmd.index("--json-out") + 1])
                    results = []
                    if not empty_latencies:
                        for rid in cs.ROUTES:
                            results.append({"id": rid, "route_ms": 10.0})
                    report_path.write_text(
                        json.dumps({"memory": {"hwm_mb": hwm_mb}, "results": results}),
                        encoding="utf-8",
                    )
                    return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
                raise AssertionError(f"unexpected command: {cmd}")

            argv = [
                "compare_speed.py",
                "--before",
                "/tmp/route_suite-before",
                "--before-profiles",
                "/tmp/profiles",
                "--after",
                "/tmp/route_suite-after",
                "--after-profiles",
                "/tmp/profiles",
                "--segments",
                "/tmp/segments",
                "--suite",
                str(suite_path),
                "--out",
                str(out_dir),
                "--jobs",
                "1",
                *extra_args,
            ]
            with (
                mock.patch.object(sys, "argv", argv),
                mock.patch.object(cs.shutil, "which", return_value="/usr/bin/valgrind"),
                mock.patch.object(cs.subprocess, "run", side_effect=fake_run),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                rc = cs.main()
            speed_json = json.loads((out_dir / "speed.json").read_text(encoding="utf-8"))
            speed_md = (out_dir / "speed.md").read_text(encoding="utf-8")
            return rc, speed_json, speed_md, seen_cmds

    def test_end_to_end_creates_out_dir_handles_zero_hwm_and_none_latencies(self) -> None:
        rc, data, md, cmds = self._run_main(
            ["--rounds", "1"],
            hwm_mb=0.0,
            empty_latencies=True,
        )
        self.assertEqual(rc, 0)
        self.assertTrue(data["no_hash_output"])
        self.assertTrue(data["warm_split"])
        self.assertEqual(data["cache_sim_mode"], "sample")
        self.assertEqual(len(data["cache_sim"]["route_ids"]), 5)
        self.assertIsNone(data["memory_hwm_mb"]["change_pct"])
        self.assertIn("Time: n/a", md)
        self.assertIn("Peak memory: 0 -> 0 MiB (n/a)", md)
        self.assertIn("Cache simulation (sample, 5 routes, warm, informational)", md)
        self.assertIn("Est. cycles", md)
        valgrind_cmds = [c for c in cmds if c[0] == "valgrind"]
        self.assertTrue(all("--no-hash-output" in c for c in valgrind_cmds))

    def test_no_hash_output_only_when_both_sides_support_it(self) -> None:
        _, data, _, cmds = self._run_main(
            ["--rounds", "0", "--cache-sim", "off"],
            before_help="--threads",
            after_help="--no-hash-output",
        )
        self.assertFalse(data["no_hash_output"])
        self.assertIsNone(data["cache_sim"])
        valgrind_cmds = [c for c in cmds if c[0] == "valgrind"]
        self.assertTrue(all("--no-hash-output" not in c for c in valgrind_cmds))

    def test_cache_sim_is_informational_only(self) -> None:
        rc, data, md, _ = self._run_main(
            ["--rounds", "0", "--cache-sim", "sample"],
            cache_sim_miss_mult=5.0,
        )
        self.assertEqual(rc, 0)
        self.assertEqual(data["problems"], [])
        self.assertIn("+400.00 %", md)

    def test_warm_regression_gate_fails(self) -> None:
        rc, data, md, _ = self._run_main(
            ["--rounds", "0", "--cache-sim", "off"],
            warm_delta_pct=3.0,
        )
        self.assertEqual(rc, 20)
        self.assertTrue(any("warm instructions" in p for p in data["problems"]))
        self.assertIn("Instructions (warm): +3.00 %", md)

    def test_no_warm_split_runs_single_trial_only(self) -> None:
        rc, data, md, cmds = self._run_main(
            ["--rounds", "0", "--no-warm-split", "--cache-sim", "off"],
        )
        self.assertEqual(rc, 0)
        self.assertFalse(data["warm_split"])
        self.assertIsNone(data["instructions"]["warm"])
        self.assertIn("| Kind of route | Before | After | Change |", md)
        valgrind_cmds = [c for c in cmds if c[0] == "valgrind"]
        self.assertTrue(all(c[c.index("--trials") + 1] == "1" for c in valgrind_cmds))


if __name__ == "__main__":
    unittest.main()
