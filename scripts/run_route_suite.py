#!/usr/bin/env python3
"""HTTP functional test & performance benchmark runner for the BRouter 1,000+ route suite.

Runs the canonical route corpus (`fixtures/route-suite/routes.json`) against any
BRouter-compatible HTTP server (`brouter-rust`, `brouter-fast`, or upstream Java BRouter).
Can either connect to an already-running server (`--url`) or automatically launch and
manage a local `target/release/brouter serve` process.

Examples:
  # Run full 1,200+ route suite against an auto-started local brouter-rust server:
  python3 scripts/run_route_suite.py --segments segments-full --profiles fixtures/profiles2

  # Run against an already running server with 4 concurrent workers & save JSON baseline:
  python3 scripts/run_route_suite.py --url http://127.0.0.1:17777 --workers 4 --out baseline.json

  # Compare a new run against a saved baseline:
  python3 scripts/run_route_suite.py --url http://127.0.0.1:17777 --compare baseline.json
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import defaultdict
from pathlib import Path
from typing import Any


def build_url(base: str, case: dict[str, Any]) -> str:
    params: dict[str, str] = dict(case.get("params", {}))
    params["lonlats"] = case["lonlats"]
    params["profile"] = case["profile"]
    params.setdefault("format", "geojson")
    return f"{base.rstrip('/')}/brouter?{urllib.parse.urlencode(params)}"


def validate_and_extract(case: dict[str, Any], raw: bytes) -> tuple[bool, str | None, dict[str, Any]]:
    text = raw.decode("utf-8", errors="replace")
    if not text.strip():
        return False, "empty response body", {}

    params = case.get("params", {})
    mode = str(params.get("engineMode", "0"))
    fmt = str(params.get("format", "geojson")).lower()
    expected = case.get("expected") or {}

    metrics: dict[str, Any] = {
        "distance_m": 0,
        "ascend_m": 0,
        "cost": 0,
        "time_s": 0.0,
        "track_points": 0,
        "voice_hints": 0,
        "output_bytes": len(raw),
    }

    if mode in ("2", "3"):
        try:
            doc = json.loads(text)
        except json.JSONDecodeError as e:
            return False, f"invalid point-query JSON: {e}", metrics
        if doc.get("type") != "FeatureCollection":
            return False, f"expected FeatureCollection, got {doc.get('type')}", metrics
        feats = doc.get("features") or []
        metrics["track_points"] = len(feats)
        min_pts = expected.get("min_points", case.get("waypoints", 1))
        if len(feats) < min_pts:
            return False, f"expected >= {min_pts} features, got {len(feats)}", metrics
        if mode == "3":
            for i, f in enumerate(feats):
                if not isinstance((f.get("properties") or {}).get("message"), str):
                    return False, f"GetInfo feature {i} missing message", metrics
        return True, None, metrics

    if fmt in ("geojson", "json"):
        try:
            doc = json.loads(text)
        except json.JSONDecodeError as e:
            return False, f"invalid GeoJSON: {e}", metrics
        if doc.get("type") != "FeatureCollection":
            return False, f"expected FeatureCollection, got {doc.get('type')}", metrics
        feats = doc.get("features") or []
        if not feats:
            return False, "GeoJSON has no features", metrics
        feat = feats[0]
        props = feat.get("properties") or {}
        coords = (feat.get("geometry") or {}).get("coordinates") or []
        dist = int(round(float(props.get("track-length", 0))))
        asc = int(round(float(props.get("filtered ascend", 0))))
        cost = int(round(float(props.get("cost", 0))))
        total_time = float(props.get("total-time", 0.0))
        vh = len(props.get("voicehints") or [])
        metrics.update(
            {
                "distance_m": dist,
                "ascend_m": asc,
                "cost": cost,
                "time_s": round(total_time, 2),
                "track_points": len(coords),
                "voice_hints": vh,
            }
        )
        if dist <= 0:
            return False, f"non-positive track-length: {dist}", metrics
        if len(coords) < expected.get("min_points", 2):
            return False, f"too few coordinates: {len(coords)}", metrics
        if expected.get("min_distance_m") is not None and dist < expected["min_distance_m"]:
            return False, f"distance {dist}m < min {expected['min_distance_m']}m", metrics
        if expected.get("max_distance_m") is not None and dist > expected["max_distance_m"]:
            return False, f"distance {dist}m > max {expected['max_distance_m']}m", metrics
        if expected.get("expect_voice_hints") and vh == 0:
            return False, "expected non-empty voicehints", metrics
        return True, None, metrics

    if fmt == "gpx":
        if "<gpx" not in text or "<trkpt" not in text or "</gpx>" not in text:
            return False, "malformed GPX output", metrics
        metrics["track_points"] = text.count("<trkpt")
        return True, None, metrics

    if fmt == "kml":
        if "<kml" not in text or "<coordinates>" not in text or "</kml>" not in text:
            return False, "malformed KML output", metrics
        return True, None, metrics

    if fmt == "csv":
        lines = text.splitlines()
        if len(lines) < 2 or "Longitude\tLatitude" not in lines[0]:
            return False, f"malformed CSV output ({len(lines)} lines)", metrics
        metrics["track_points"] = len(lines) - 1
        return True, None, metrics

    return True, None, metrics


def run_one(base: str, case: dict[str, Any], timeout_s: float) -> dict[str, Any]:
    url = build_url(base, case)
    t0 = time.perf_counter()
    try:
        req = urllib.request.Request(url)
        with urllib.request.urlopen(req, timeout=timeout_s) as resp:
            raw = resp.read()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
    except urllib.error.HTTPError as e:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        body = e.read().decode("utf-8", errors="replace")[:300]
        return {
            "id": case["id"],
            "category": case["category"],
            "profile": case["profile"],
            "waypoints": case["waypoints"],
            "beeline_m": case["beeline_m"],
            "ok": False,
            "error": f"HTTP {e.code}: {body}",
            "latency_ms": round(elapsed_ms, 2),
            "distance_m": 0,
            "ascend_m": 0,
            "cost": 0,
            "time_s": 0.0,
            "track_points": 0,
            "voice_hints": 0,
            "output_bytes": 0,
        }
    except Exception as e:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return {
            "id": case["id"],
            "category": case["category"],
            "profile": case["profile"],
            "waypoints": case["waypoints"],
            "beeline_m": case["beeline_m"],
            "ok": False,
            "error": f"request error: {e}",
            "latency_ms": round(elapsed_ms, 2),
            "distance_m": 0,
            "ascend_m": 0,
            "cost": 0,
            "time_s": 0.0,
            "track_points": 0,
            "voice_hints": 0,
            "output_bytes": 0,
        }

    ok, err, metrics = validate_and_extract(case, raw)
    return {
        "id": case["id"],
        "category": case["category"],
        "profile": case["profile"],
        "waypoints": case["waypoints"],
        "beeline_m": case["beeline_m"],
        "ok": ok,
        "error": err,
        "latency_ms": round(elapsed_ms, 2),
        **metrics,
    }


def pct(sorted_vals: list[float], p: float) -> float:
    if not sorted_vals:
        return 0.0
    k = min(len(sorted_vals) - 1, int(round((p / 100.0) * (len(sorted_vals) - 1))))
    return round(sorted_vals[k], 2)


def summarize(rows: list[dict[str, Any]]) -> dict[str, Any]:
    lats = sorted(r["latency_ms"] for r in rows)
    passed = sum(1 for r in rows if r["ok"])
    dist_km = sum(r["distance_m"] for r in rows if r["ok"] and r["distance_m"] > 0) / 1000.0
    return {
        "count": len(rows),
        "passed": passed,
        "failed": len(rows) - passed,
        "min_ms": round(lats[0], 2) if lats else 0.0,
        "mean_ms": round(statistics.fmean(lats), 2) if lats else 0.0,
        "p50_ms": pct(lats, 50),
        "p90_ms": pct(lats, 90),
        "p95_ms": pct(lats, 95),
        "p99_ms": pct(lats, 99),
        "max_ms": round(lats[-1], 2) if lats else 0.0,
        "total_distance_km": round(dist_km, 1),
    }


def print_table(title: str, groups: dict[str, dict[str, Any]]) -> None:
    print(f"\n=== {title} ===")
    print(f"{'Group':<28} {'Pass':>6} {'Fail':>6} {'Mean':>9} {'p50':>9} {'p95':>9} {'p99':>9} {'Max':>10} {'Dist(km)':>10}")
    print("-" * 102)
    for name in sorted(groups):
        s = groups[name]
        print(
            f"{name:<28} {s['passed']:>6} {s['failed']:>6} "
            f"{s['mean_ms']:>7.2f}ms {s['p50_ms']:>7.2f}ms {s['p95_ms']:>7.2f}ms "
            f"{s['p99_ms']:>7.2f}ms {s['max_ms']:>8.2f}ms {s['total_distance_km']:>10.1f}"
        )


def read_proc_rss_mb(pid: int) -> dict[str, float]:
    """Read current RSS and peak RSS (VmHWM) in MiB from /proc/<pid>/status on Linux."""
    out = {"rss_mb": 0.0, "hwm_mb": 0.0}
    status_path = Path(f"/proc/{pid}/status")
    if not status_path.is_file():
        return out
    try:
        for line in status_path.read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                out["rss_mb"] = round(int(line.split()[1]) / 1024.0, 1)
            elif line.startswith("VmHWM:"):
                out["hwm_mb"] = round(int(line.split()[1]) / 1024.0, 1)
    except OSError:
        pass
    return out


def start_local_server(
    bin_path: Path, segments: Path, profiles: Path, port: int, threads: int, timeout_s: int
) -> tuple[subprocess.Popen[bytes], Path]:
    tmp = Path(tempfile.mkdtemp(prefix="brouter-suite-"))
    custom = tmp / "custom"
    custom.mkdir()
    proc = subprocess.Popen(
        [
            str(bin_path),
            "serve",
            "--segments",
            str(segments),
            "--profiles",
            str(profiles),
            "--custom-profiles",
            str(custom),
            "--bind",
            f"127.0.0.1:{port}",
            "--threads",
            str(threads),
            "--timeout-secs",
            str(timeout_s),
            "--no-mcp",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    deadline = time.perf_counter() + 20.0
    probe = f"http://127.0.0.1:{port}/api/profiles"
    while time.perf_counter() < deadline:
        try:
            with urllib.request.urlopen(probe, timeout=2.0) as r:
                if r.status == 200:
                    return proc, tmp
        except Exception:
            time.sleep(0.05)
    proc.kill()
    shutil.rmtree(tmp, ignore_errors=True)
    raise RuntimeError(f"Failed to start local brouter server on port {port}")


def main() -> int:
    ap = argparse.ArgumentParser(description="HTTP functional & benchmark runner for BRouter route suite")
    ap.add_argument("--suite", type=Path, default=Path("fixtures/route-suite/routes.json"))
    ap.add_argument("--url", type=str, default=None, help="Existing server base URL (auto-starts brouter if omitted)")
    ap.add_argument("--bin", type=Path, default=Path("target/release/brouter"))
    ap.add_argument("--segments", type=Path, default=Path("segments-full"))
    ap.add_argument("--profiles", type=Path, default=Path("fixtures/profiles2"))
    ap.add_argument("--port", type=int, default=17781)
    ap.add_argument("--server-threads", type=int, default=4)
    ap.add_argument("--workers", type=int, default=1, help="Concurrent HTTP client workers")
    ap.add_argument("--category", action="append", default=[])
    ap.add_argument("--profile", action="append", default=[])
    ap.add_argument("--tag", action="append", default=[])
    ap.add_argument("--limit", type=int, default=None)
    ap.add_argument("--repeat", type=int, default=1)
    ap.add_argument("--warmup", type=int, default=0)
    ap.add_argument("--shuffle", type=int, default=None)
    ap.add_argument("--timeout-secs", type=float, default=60.0)
    ap.add_argument("--out", type=Path, default=None, help="Write JSON report to this path")
    ap.add_argument("--compare", type=Path, default=None, help="Compare against a previous JSON report")
    ap.add_argument("--quiet", action="store_true")
    args = ap.parse_args()

    suite = json.loads(args.suite.read_text(encoding="utf-8"))
    cases: list[dict[str, Any]] = suite["routes"]
    if args.category:
        cats = set(args.category)
        cases = [c for c in cases if c["category"] in cats]
    if args.profile:
        profs = set(args.profile)
        cases = [c for c in cases if c["profile"] in profs]
    if args.tag:
        tags = set(args.tag)
        cases = [c for c in cases if tags.intersection(c.get("tags", []))]
    if args.limit is not None:
        cases = cases[: args.limit]
    if args.shuffle is not None:
        rng = random.Random(args.shuffle)
        cases = list(cases)
        rng.shuffle(cases)

    if not cases:
        print("No routes matched filters.", file=sys.stderr)
        return 1

    proc: subprocess.Popen[bytes] | None = None
    tmp_dir: Path | None = None
    base_url = args.url
    try:
        if base_url is None:
            proc, tmp_dir = start_local_server(
                args.bin.resolve(),
                args.segments.resolve(),
                args.profiles.resolve(),
                args.port,
                args.server_threads,
                int(args.timeout_secs),
            )
            base_url = f"http://127.0.0.1:{args.port}"

        if args.warmup > 0:
            warm = cases[: min(args.warmup, len(cases))]
            if not args.quiet:
                print(f"Warming up on {len(warm)} routes...")
            for c in warm:
                run_one(base_url, c, args.timeout_secs)

        work = cases * max(1, args.repeat)
        if not args.quiet:
            print(
                f"Running HTTP suite `{suite['name']}`: {len(work)} requests "
                f"(workers={args.workers}, target={base_url})"
            )

        t0 = time.perf_counter()
        results: list[dict[str, Any]] = []
        if args.workers <= 1:
            for i, c in enumerate(work, 1):
                r = run_one(base_url, c, args.timeout_secs)
                results.append(r)
                if not r["ok"] and not args.quiet:
                    print(f"FAIL [{r['id']}] ({r['category']}, {r['profile']}): {r['error']}", file=sys.stderr)
                if not args.quiet and (i % 100 == 0 or i == len(work)):
                    fails = sum(1 for x in results if not x["ok"])
                    print(f"Progress: {i}/{len(work)} ({fails} failed) [{time.perf_counter() - t0:.1f}s]")
        else:
            with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as ex:
                futs = [ex.submit(run_one, base_url, c, args.timeout_secs) for c in work]
                for i, fut in enumerate(concurrent.futures.as_completed(futs), 1):
                    r = fut.result()
                    results.append(r)
                    if not r["ok"] and not args.quiet:
                        print(f"FAIL [{r['id']}] ({r['category']}, {r['profile']}): {r['error']}", file=sys.stderr)
                    if not args.quiet and (i % 100 == 0 or i == len(work)):
                        fails = sum(1 for x in results if not x["ok"])
                        print(f"Progress: {i}/{len(work)} ({fails} failed) [{time.perf_counter() - t0:.1f}s]")
        wall_s = time.perf_counter() - t0

        by_cat_map: dict[str, list[dict[str, Any]]] = defaultdict(list)
        by_prof_map: dict[str, list[dict[str, Any]]] = defaultdict(list)
        for r in results:
            by_cat_map[r["category"]].append(r)
            by_prof_map[r["profile"]].append(r)

        overall = summarize(results)
        by_category = {k: summarize(v) for k, v in sorted(by_cat_map.items())}
        by_profile = {k: summarize(v) for k, v in sorted(by_prof_map.items())}
        rps = round(len(results) / wall_s, 2) if wall_s > 0 else 0.0
        server_mem = read_proc_rss_mb(proc.pid) if proc is not None else None

        print("\n==================== HTTP SUITE SUMMARY ====================")
        print(
            f"Passed: {overall['passed']}/{overall['count']} | Failed: {overall['failed']} | "
            f"Wall: {wall_s:.2f}s | Throughput: {rps:.2f} req/s"
        )
        if server_mem is not None and server_mem["hwm_mb"] > 0:
            print(
                f"Server Memory: current RSS={server_mem['rss_mb']:.1f} MiB | "
                f"Peak RSS (VmHWM)={server_mem['hwm_mb']:.1f} MiB"
            )
        print(
            f"Latency: min={overall['min_ms']:.2f}ms mean={overall['mean_ms']:.2f}ms "
            f"p50={overall['p50_ms']:.2f}ms p90={overall['p90_ms']:.2f}ms "
            f"p95={overall['p95_ms']:.2f}ms p99={overall['p99_ms']:.2f}ms max={overall['max_ms']:.2f}ms"
        )
        print_table("By Category", by_category)
        print_table("By Profile", by_profile)

        report = {
            "suite_name": suite["name"],
            "target": base_url,
            "workers": args.workers,
            "wall_time_secs": round(wall_s, 2),
            "routes_per_sec": rps,
            "server_memory_mb": server_mem,
            "overall": overall,
            "by_category": by_category,
            "by_profile": by_profile,
            "results": results,
        }

        if args.compare is not None:
            base = json.loads(args.compare.read_text(encoding="utf-8"))
            b_ov = base["overall"]
            print(f"\n=== Comparison vs {args.compare} ===")
            print(
                f"Throughput: {base['routes_per_sec']:.2f} -> {rps:.2f} req/s | "
                f"Wall: {base['wall_time_secs']:.2f}s -> {wall_s:.2f}s | "
                f"p50: {b_ov['p50_ms']:.2f}ms -> {overall['p50_ms']:.2f}ms | "
                f"p95: {b_ov['p95_ms']:.2f}ms -> {overall['p95_ms']:.2f}ms | "
                f"p99: {b_ov['p99_ms']:.2f}ms -> {overall['p99_ms']:.2f}ms"
            )
            b_mem = base.get("server_memory_mb")
            if b_mem and server_mem and b_mem.get("hwm_mb", 0) > 0 and server_mem["hwm_mb"] > 0:
                delta_pct = (server_mem["hwm_mb"] - b_mem["hwm_mb"]) / b_mem["hwm_mb"] * 100.0
                print(
                    f"Server Peak RSS (VmHWM): {b_mem['hwm_mb']:.1f} -> {server_mem['hwm_mb']:.1f} MiB ({delta_pct:+.1f}%)"
                )
            base_by_id = {r["id"]: r for r in base.get("results", [])}
            dist_diffs = []
            cost_diffs = []
            asc_diffs = []
            vh_diffs = []
            for r in results:
                b = base_by_id.get(r["id"])
                if not b or not r["ok"] or not b["ok"]:
                    continue
                if r["distance_m"] != b["distance_m"]:
                    dist_diffs.append((r["id"], r["profile"], b["distance_m"], r["distance_m"], b["cost"], r["cost"]))
                if r["cost"] != b["cost"]:
                    cost_diffs.append((r["id"], r["profile"], b["cost"], r["cost"], b["distance_m"], r["distance_m"]))
                if r["ascend_m"] != b["ascend_m"]:
                    asc_diffs.append((r["id"], r["profile"], b["ascend_m"], r["ascend_m"]))
                if r["voice_hints"] != b["voice_hints"]:
                    vh_diffs.append((r["id"], r["profile"], b["voice_hints"], r["voice_hints"]))
            print(
                f"Parity diffs vs baseline: distance={len(dist_diffs)}, cost={len(cost_diffs)}, "
                f"ascend={len(asc_diffs)}, voice_hints={len(vh_diffs)}"
            )
            for rid, prof, bc, rc, bd, rd in cost_diffs[:20]:
                print(f"  COST DIFF [{rid}] ({prof}): cost {bc} -> {rc} ({rc - bc:+d}), dist {bd} -> {rd} ({rd - bd:+d}m)")
            for rid, prof, bd, rd, bc, rc in dist_diffs[:20]:
                if bc == rc:
                    print(f"  DIST DIFF (equal cost={rc}) [{rid}] ({prof}): dist {bd} -> {rd} ({rd - bd:+d}m)")

        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(report, indent=2), encoding="utf-8")
            print(f"\nWrote JSON report to {args.out}")

        return 1 if overall["failed"] > 0 else 0
    finally:
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
        if tmp_dir is not None:
            shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
