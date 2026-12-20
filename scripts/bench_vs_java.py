#!/usr/bin/env python3
"""Head-to-head differential parity & performance benchmark: brouter-rust vs upstream Java BRouter.

Runs both servers against the EXACT same `.rd5` segments and `.brf` profiles directory
with identical thread budgets, measuring:
  1. Cold-start latency (process launch -> first HTTP 200 route)
  2. Differential parity across 32 real Central Europe routes, profiles & features
     (distance, filtered ascent, cost, time, energy, voice hints, geometry Hausdorff)
  3. Cold-tile vs. warm-cache latency (after JIT/LRU warmup)
  4. Multi-worker concurrent throughput (1, 4, 8 workers)
  5. Idle, warm, and peak RSS memory footprint
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import math
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any


@dataclass(frozen=True)
class RouteCase:
    name: str
    category: str  # short | medium | long | profile | feature
    lonlats: str
    profile: str
    extra: dict[str, str]
    bench_runs: int = 0  # >0 means include in warm latency benchmark


CASES: list[RouteCase] = [
    # --- Short urban (2-6 km) ---
    RouteCase("frankfurt_city", "short", "8.6821,50.1109|8.6512,50.1155", "trekking", {}, bench_runs=10),
    RouteCase("munich_city", "short", "11.5755,48.1372|11.5400,48.1490", "trekking", {}, bench_runs=10),
    RouteCase("zurich_city", "short", "8.5417,47.3769|8.5170,47.3905", "trekking", {}, bench_runs=10),
    RouteCase("cologne_city", "short", "6.9570,50.9375|6.9250,50.9350", "fastbike", {}, bench_runs=10),
    RouteCase("basel_city", "short", "7.5886,47.5596|7.6150,47.5480", "trekking", {}, bench_runs=0),
    # --- Medium regional & hilly (20-55 km) ---
    RouteCase("frankfurt_wiesbaden", "medium", "8.6821,50.1109|8.2398,50.0782", "trekking", {}, bench_runs=7),
    RouteCase("munich_starnberg", "medium", "11.5755,48.1372|11.3404,47.9972", "fastbike", {}, bench_runs=7),
    RouteCase("zurich_winterthur", "medium", "8.5417,47.3769|8.7241,47.4988", "trekking", {}, bench_runs=7),
    RouteCase("freiburg_titisee", "medium", "7.8421,47.9990|8.1558,47.9022", "mtb", {}, bench_runs=7),
    RouteCase("heidelberg_mannheim", "medium", "8.6724,49.3988|8.4660,49.4875", "fastbike", {}, bench_runs=0),
    # --- Long & cross-tile (120-230 km) ---
    RouteCase("frankfurt_cologne", "long", "8.6821,50.1109|6.9570,50.9375", "fastbike", {}, bench_runs=3),
    RouteCase("frankfurt_nuremberg_xtile", "long", "8.6821,50.1109|11.0767,49.4521", "car-vario", {}, bench_runs=3),
    RouteCase("munich_innsbruck_alps", "long", "11.5755,48.1372|11.3928,47.2692", "trekking", {}, bench_runs=3),
    RouteCase("zurich_interlaken", "long", "8.5417,47.3769|7.8632,46.6863", "trekking", {}, bench_runs=3),
    RouteCase("basel_strasbourg", "long", "7.5886,47.5596|7.7521,48.5734", "fastbike", {}, bench_runs=3),
    # --- Multi-profile parity on same corridor (Frankfurt -> Offenbach -> Hanau ~22 km) ---
    RouteCase("profile_trekking", "profile", "8.6821,50.1109|8.9169,50.1328", "trekking", {}),
    RouteCase("profile_fastbike", "profile", "8.6821,50.1109|8.9169,50.1328", "fastbike", {}),
    RouteCase("profile_gravel", "profile", "8.6821,50.1109|8.9169,50.1328", "gravel", {}),
    RouteCase("profile_mtb", "profile", "8.6821,50.1109|8.9169,50.1328", "mtb", {}),
    RouteCase("profile_car_vario", "profile", "8.6821,50.1109|8.9169,50.1328", "car-vario", {}),
    RouteCase("profile_shortest", "profile", "8.6821,50.1109|8.9169,50.1328", "shortest", {}),
    RouteCase("profile_hiking_mtn", "profile", "7.8421,47.9990|7.9100,47.9750", "hiking-mountain", {}),
    RouteCase("profile_velomobil", "profile", "8.6821,50.1109|8.9169,50.1328", "vm-forum-velomobil-schnell", {}),
    # --- Feature parity ---
    RouteCase("feat_via_3pts", "feature", "8.6821,50.1109|8.6700,50.1250|8.6512,50.1155", "trekking", {}),
    RouteCase("feat_alt_1", "feature", "8.6821,50.1109|8.6100,50.1100", "trekking", {"alternativeidx": "1"}),
    RouteCase("feat_alt_2", "feature", "8.6821,50.1109|8.6100,50.1100", "trekking", {"alternativeidx": "2"}),
    RouteCase("feat_nogo_circle", "feature", "8.6821,50.1109|8.6512,50.1155", "trekking", {"nogos": "8.6680,50.1135,350"}),
    RouteCase("feat_nogo_polygon", "feature", "8.6821,50.1109|8.6512,50.1155", "trekking", {"polygons": "8.664,50.111,8.672,50.111,8.672,50.116,8.664,50.116"}),
    RouteCase("feat_nogo_polyline", "feature", "8.6821,50.1109|8.6512,50.1155", "trekking", {"polylines": "8.668,50.108,8.668,50.118"}),
    RouteCase("feat_voice_hints", "feature", "8.6821,50.1109|8.6512,50.1155", "trekking", {"timode": "3"}),
    RouteCase("feat_param_override", "feature", "8.6821,50.1109|8.5600,50.1100", "trekking", {"profile:avoid_unsafe": "1", "profile:stick_to_cycleroutes": "1"}),
    RouteCase("feat_direct_leg", "feature", "8.6821,50.1109|8.6650,50.1140|8.6512,50.1155", "trekking", {"straight": "0"}),
]


def build_url(base: str, case: RouteCase) -> str:
    params = {
        "lonlats": case.lonlats,
        "profile": case.profile,
        "alternativeidx": case.extra.get("alternativeidx", "0"),
        "format": "geojson",
    }
    for k, v in case.extra.items():
        params[k] = v
    return f"{base}/brouter?{urllib.parse.urlencode(params)}"


def fetch_json(url: str, timeout: float = 60.0) -> tuple[dict[str, Any], float]:
    t0 = time.perf_counter()
    req = urllib.request.Request(url, headers={"Connection": "close"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read()
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return json.loads(raw.decode("utf-8")), elapsed_ms


def fetch_json_safe(url: str, timeout: float = 60.0) -> tuple[dict[str, Any] | None, float, str | None]:
    try:
        fc, ms = fetch_json(url, timeout=timeout)
        return fc, ms, None
    except Exception as e:
        return None, 0.0, str(e)


def pct(sorted_vals: list[float], p: float) -> float:
    if not sorted_vals:
        return 0.0
    k = min(len(sorted_vals) - 1, int(round((p / 100.0) * (len(sorted_vals) - 1))))
    return round(sorted_vals[k], 2)


def fetch_rust_version(base: str) -> str:
    try:
        data, _ = fetch_json(f"{base}/api/version", timeout=5.0)
        ver = data.get("version", "unknown")
        sha = data.get("git_sha")
        suffix = f" ({sha})" if sha else ""
        return f"brouter-rust {ver}{suffix} (release, 64 MiB LRU)"
    except Exception:
        return "brouter-rust (release, 64 MiB LRU)"


def geometry_metrics(coords_a: list[list[float]], coords_b: list[list[float]]) -> dict[str, float]:
    """Sample up to 200 points along each track and compute symmetric point-to-point distances."""
    if not coords_a or not coords_b:
        return {"exact_ratio": 0.0, "median_dist_m": -1.0, "max_dist_m": -1.0}

    set_b = {(round(c[0], 5), round(c[1], 5)) for c in coords_b}
    exact = sum(1 for c in coords_a if (round(c[0], 5), round(c[1], 5)) in set_b)
    exact_ratio = exact / len(coords_a)

    def sample(pts: list[list[float]], n: int = 200) -> list[tuple[float, float]]:
        if len(pts) <= n:
            return [(p[0], p[1]) for p in pts]
        step = (len(pts) - 1) / (n - 1)
        return [(pts[int(round(i * step))][0], pts[int(round(i * step))][1]) for i in range(n)]

    sa = sample(coords_a)
    sb = sample(coords_b)

    def directed(src: list[tuple[float, float]], dst: list[tuple[float, float]]) -> list[float]:
        out = []
        for lon1, lat1 in src:
            # Equirectangular distance squared (accurate enough for local route comparison)
            best = float("inf")
            for lon2, lat2 in dst:
                dlon = (lon2 - lon1) * 71000.0
                dlat = (lat2 - lat1) * 111320.0
                approx2 = dlon * dlon + dlat * dlat
                if approx2 < best:
                    best = approx2
            out.append(math.sqrt(best))
        return out

    d_ab = directed(sa, sb)
    d_ba = directed(sb, sa)
    combined = d_ab + d_ba
    return {
        "exact_ratio": round(exact_ratio, 4),
        "median_dist_m": round(statistics.median(combined), 2),
        "max_dist_m": round(max(combined), 2),
    }


def extract_props(fc: dict[str, Any]) -> dict[str, Any]:
    feat = fc["features"][0]
    p = feat["properties"]
    coords = feat["geometry"]["coordinates"]
    return {
        "track_length": float(p.get("track-length", 0)),
        "filtered_ascend": float(p.get("filtered ascend", 0)),
        "plain_ascend": float(p.get("plain-ascend", 0)),
        "total_time": float(p.get("total-time", 0)),
        "total_energy": float(p.get("total-energy", 0)),
        "cost": float(p.get("cost", 0)),
        "voicehints": len(p.get("voicehints", []) or []),
        "coords_len": len(coords),
        "coords": coords,
    }


def pct_diff(rust_val: float, java_val: float) -> float:
    if java_val == 0:
        return 0.0 if rust_val == 0 else 100.0
    return round((rust_val - java_val) / abs(java_val) * 100.0, 3)


def read_proc_rss_mb(pid: int) -> dict[str, float]:
    out = {"rss_mb": 0.0, "hwm_mb": 0.0}
    try:
        with open(f"/proc/{pid}/status", encoding="utf-8") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    out["rss_mb"] = round(int(line.split()[1]) / 1024.0, 2)
                elif line.startswith("VmHWM:"):
                    out["hwm_mb"] = round(int(line.split()[1]) / 1024.0, 2)
    except OSError:
        pass
    return out


def read_docker_rss_mb(container: str) -> dict[str, float]:
    out = {"rss_mb": 0.0, "hwm_mb": 0.0}
    try:
        pid_str = subprocess.check_output(
            ["docker", "inspect", "-f", "{{.State.Pid}}", container], text=True
        ).strip()
        pid = int(pid_str)
        if pid > 0:
            out = read_proc_rss_mb(pid)
    except Exception:
        pass
    if out["rss_mb"] == 0.0:
        try:
            raw = subprocess.check_output(
                ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", container],
                text=True,
            ).strip()
            part = raw.split("/")[0].strip()
            if part.endswith("GiB"):
                out["rss_mb"] = round(float(part[:-3]) * 1024.0, 2)
            elif part.endswith("MiB"):
                out["rss_mb"] = round(float(part[:-3]), 2)
        except Exception:
            pass
    return out


class ServerHarness:
    def __init__(
        self,
        rust_bin: Path,
        java_dir: Path,
        segments: Path,
        profiles: Path,
        threads: int,
        java_port: int,
        rust_port: int,
    ) -> None:
        self.rust_bin = rust_bin
        self.java_dir = java_dir
        self.segments = segments
        self.profiles = profiles
        self.threads = threads
        self.java_port = java_port
        self.rust_port = rust_port
        self.tmp_dir = Path(tempfile.mkdtemp(prefix="brouter-bench-"))
        (self.tmp_dir / "custom-rust").mkdir()
        (self.tmp_dir / "custom-java").mkdir()
        self.rust_proc: subprocess.Popen[bytes] | None = None
        self.java_container = f"brouter-java-bench-{os.getpid()}"

    @property
    def java_url(self) -> str:
        return f"http://127.0.0.1:{self.java_port}"

    @property
    def rust_url(self) -> str:
        return f"http://127.0.0.1:{self.rust_port}"

    def start_rust(self) -> float:
        self.stop_rust()
        t0 = time.perf_counter()
        self.rust_proc = subprocess.Popen(
            [
                str(self.rust_bin),
                "serve",
                "--segments",
                str(self.segments),
                "--profiles",
                str(self.profiles),
                "--custom-profiles",
                str(self.tmp_dir / "custom-rust"),
                "--bind",
                f"127.0.0.1:{self.rust_port}",
                "--threads",
                str(self.threads),
                "--timeout-secs",
                "60",
                "--no-mcp",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        return self._wait_first_route(self.rust_url, t0)

    def start_java(self) -> float:
        self.stop_java()
        t0 = time.perf_counter()
        subprocess.run(
            [
                "docker",
                "run",
                "-d",
                "--name",
                self.java_container,
                "--network",
                "host",
                "-v",
                f"{self.java_dir}:/app:ro",
                "-v",
                f"{self.segments}:/segments:ro",
                "-v",
                f"{self.profiles}:/profiles:ro",
                "-v",
                f"{self.tmp_dir / 'custom-java'}:/customprofiles",
                "eclipse-temurin:21-jre-alpine",
                "java",
                "-Xmx512m",
                "-Xms128m",
                "-DmaxRunningTime=60",
                "-cp",
                "/app/brouter-1.7.10-all.jar",
                "btools.server.RouteServer",
                "/segments",
                "/profiles",
                "/customprofiles",
                str(self.java_port),
                str(self.threads),
                "127.0.0.1",
            ],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        return self._wait_first_route(self.java_url, t0)

    def _wait_first_route(self, base: str, t0: float) -> float:
        probe_url = build_url(base, CASES[0])
        deadline = time.perf_counter() + 30.0
        while time.perf_counter() < deadline:
            try:
                fetch_json(probe_url, timeout=5.0)
                return round((time.perf_counter() - t0) * 1000.0, 1)
            except Exception:
                time.sleep(0.02)
        raise RuntimeError(f"Server at {base} failed to answer within 30s")

    def stop_rust(self) -> None:
        if self.rust_proc is not None:
            self.rust_proc.terminate()
            try:
                self.rust_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.rust_proc.kill()
            self.rust_proc = None

    def stop_java(self) -> None:
        subprocess.run(
            ["docker", "rm", "-f", self.java_container],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    def cleanup(self) -> None:
        self.stop_rust()
        self.stop_java()
        shutil.rmtree(self.tmp_dir, ignore_errors=True)


def run_concurrency(base: str, cases: list[RouteCase], workers: int, duration_s: float) -> dict[str, Any]:
    urls = [build_url(base, c) for c in cases]
    latencies: list[float] = []
    errors = 0
    stop_at = time.perf_counter() + duration_s

    def worker(idx: int) -> tuple[list[float], int]:
        local_lats: list[float] = []
        local_err = 0
        i = idx
        while time.perf_counter() < stop_at:
            url = urls[i % len(urls)]
            i += 1
            try:
                _, ms = fetch_json(url, timeout=30.0)
                local_lats.append(ms)
            except Exception:
                local_err += 1
        return local_lats, local_err

    t0 = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [ex.submit(worker, w) for w in range(workers)]
        for f in futs:
            ls, err = f.result()
            latencies.extend(ls)
            errors += err
    elapsed = time.perf_counter() - t0
    latencies.sort()

    return {
        "workers": workers,
        "requests": len(latencies),
        "errors": errors,
        "req_per_sec": round(len(latencies) / elapsed, 2),
        "p50_ms": pct(latencies, 50),
        "p95_ms": pct(latencies, 95),
        "p99_ms": pct(latencies, 99),
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="Benchmark & differential-test brouter-rust vs Java BRouter")
    ap.add_argument("--rust-bin", type=Path, default=Path("target/release/brouter"))
    ap.add_argument("--java-dir", type=Path, required=True, help="Directory containing brouter-1.7.10-all.jar")
    ap.add_argument("--segments", type=Path, default=Path("segments-full"))
    ap.add_argument("--profiles", type=Path, default=Path("fixtures/profiles2"))
    ap.add_argument("--threads", type=int, default=4)
    ap.add_argument("--java-port", type=int, default=17778)
    ap.add_argument("--rust-port", type=int, default=17779)
    ap.add_argument("--concurrency-secs", type=float, default=6.0)
    ap.add_argument("--strict-parity", action="store_true", help="Exit non-zero if any route exceeds parity thresholds")
    ap.add_argument("--skip-bench", action="store_true", help="Run differential parity matrix only (skip warm/concurrency benchmarks)")
    ap.add_argument("--out", type=Path, default=None, help="Write JSON report to this path")
    args = ap.parse_args()

    harness = ServerHarness(
        rust_bin=args.rust_bin.resolve(),
        java_dir=args.java_dir.resolve(),
        segments=args.segments.resolve(),
        profiles=args.profiles.resolve(),
        threads=args.threads,
        java_port=args.java_port,
        rust_port=args.rust_port,
    )

    try:
        print("=== 1. Cold-Start Benchmark (launch -> first HTTP 200 route) ===")
        rust_cold_start = harness.start_rust()
        java_cold_start = harness.start_java()
        rust_mem_idle = read_proc_rss_mb(harness.rust_proc.pid)  # type: ignore[union-attr]
        java_mem_idle = read_docker_rss_mb(harness.java_container)
        print(f"Rust cold start: {rust_cold_start:7.1f} ms | RSS: {rust_mem_idle['rss_mb']:.1f} MiB")
        print(f"Java cold start: {java_cold_start:7.1f} ms | RSS: {java_mem_idle['rss_mb']:.1f} MiB")

        print("\n=== 2. Differential Parity Matrix (32 real routes/profiles/features) ===")
        parity_results: list[dict[str, Any]] = []
        cold_first_hit: list[dict[str, Any]] = []
        hdr = f"{'Case':28s} {'Dist(R/J m)':18s} {'dDist%':7s} {'Asc(R/J)':11s} {'Cost(R/J)':15s} {'MedGeo':7s} {'Cold(R/J ms)':15s}"
        print(hdr)
        print("-" * len(hdr))
        for case in CASES:
            r_fc, r_ms, r_err = fetch_json_safe(build_url(harness.rust_url, case))
            j_fc, j_ms, j_err = fetch_json_safe(build_url(harness.java_url, case))

            if r_err or j_err:
                entry = {
                    "case": case.name,
                    "category": case.category,
                    "profile": case.profile,
                    "rust_error": r_err,
                    "java_error": j_err,
                }
                parity_results.append(entry)
                print(f"{case.name:28s} ERROR rust={r_err} java={j_err}")
                continue

            rp = extract_props(r_fc)  # type: ignore[arg-type]
            jp = extract_props(j_fc)  # type: ignore[arg-type]
            geo = geometry_metrics(rp["coords"], jp["coords"])
            dd = pct_diff(rp["track_length"], jp["track_length"])
            da = pct_diff(rp["filtered_ascend"], jp["filtered_ascend"])
            dc = pct_diff(rp["cost"], jp["cost"])
            dt = pct_diff(rp["total_time"], jp["total_time"])

            entry = {
                "case": case.name,
                "category": case.category,
                "profile": case.profile,
                "rust_length_m": rp["track_length"],
                "java_length_m": jp["track_length"],
                "length_diff_pct": dd,
                "rust_ascend_m": rp["filtered_ascend"],
                "java_ascend_m": jp["filtered_ascend"],
                "ascend_diff_pct": da,
                "rust_plain_ascend_m": rp["plain_ascend"],
                "java_plain_ascend_m": jp["plain_ascend"],
                "rust_cost": rp["cost"],
                "java_cost": jp["cost"],
                "cost_diff_pct": dc,
                "rust_time_s": rp["total_time"],
                "java_time_s": jp["total_time"],
                "time_diff_pct": dt,
                "rust_voicehints": rp["voicehints"],
                "java_voicehints": jp["voicehints"],
                "rust_coords": rp["coords_len"],
                "java_coords": jp["coords_len"],
                **geo,
                "cold_rust_ms": round(r_ms, 2),
                "cold_java_ms": round(j_ms, 2),
            }
            parity_results.append(entry)
            if case.bench_runs > 0:
                cold_first_hit.append(
                    {
                        "case": case.name,
                        "category": case.category,
                        "rust_ms": round(r_ms, 2),
                        "java_ms": round(j_ms, 2),
                        "speedup": round(j_ms / r_ms, 2) if r_ms > 0 else 0.0,
                    }
                )
            print(
                f"{case.name:28s} "
                f"{int(rp['track_length']):7d}/{int(jp['track_length']):<7d}   "
                f"{dd:+6.2f}% "
                f"{int(rp['filtered_ascend']):4d}/{int(jp['filtered_ascend']):<5d} "
                f"{int(rp['cost']):6d}/{int(jp['cost']):<7d} "
                f"{geo['median_dist_m']:5.1f}m "
                f"{r_ms:6.1f}/{j_ms:<6.1f}"
            )

        warm_results: list[dict[str, Any]] = []
        concurrency_results: list[dict[str, Any]] = []
        rust_mem_warm = rust_mem_idle
        java_mem_warm = java_mem_idle

        if not args.skip_bench:
            print("\n=== 3. Warm-Cache Latency Benchmark (after JIT & LRU warmup) ===")
            ok_names = {r["case"] for r in parity_results if "rust_error" not in r}
            bench_cases = [c for c in CASES if c.bench_runs > 0 and c.name in ok_names]
            # Extra warmup pass so JVM C2 JIT and Rust 64 MiB LRU are both fully warm
            for c in bench_cases:
                warm_reps = 1 if c.category == "long" else 3
                for _ in range(warm_reps):
                    fetch_json(build_url(harness.rust_url, c))
                    fetch_json(build_url(harness.java_url, c))

            rust_mem_warm = read_proc_rss_mb(harness.rust_proc.pid)  # type: ignore[union-attr]
            java_mem_warm = read_docker_rss_mb(harness.java_container)

            whdr = f"{'Case':28s} {'Cat':7s} {'Rust med':10s} {'Java med':10s} {'Speedup':8s} {'Rust p95':10s} {'Java p95':10s}"
            print(whdr)
            print("-" * len(whdr))
            for c in bench_cases:
                r_times = [fetch_json(build_url(harness.rust_url, c))[1] for _ in range(c.bench_runs)]
                j_times = [fetch_json(build_url(harness.java_url, c))[1] for _ in range(c.bench_runs)]
                r_med = statistics.median(r_times)
                j_med = statistics.median(j_times)
                r_p95 = sorted(r_times)[min(len(r_times) - 1, int(0.95 * len(r_times)))]
                j_p95 = sorted(j_times)[min(len(j_times) - 1, int(0.95 * len(j_times)))]
                speedup = j_med / r_med if r_med > 0 else 0.0
                warm_results.append(
                    {
                        "case": c.name,
                        "category": c.category,
                        "runs": c.bench_runs,
                        "rust_median_ms": round(r_med, 2),
                        "java_median_ms": round(j_med, 2),
                        "rust_p95_ms": round(r_p95, 2),
                        "java_p95_ms": round(j_p95, 2),
                        "speedup": round(speedup, 2),
                    }
                )
                print(
                    f"{c.name:28s} {c.category:7s} {r_med:7.2f} ms {j_med:7.2f} ms {speedup:6.2f}x "
                    f"{r_p95:7.2f} ms {j_p95:7.2f} ms"
                )

            print(f"\n=== 4. Concurrent Throughput ({args.concurrency_secs:.0f}s per level, mixed short+medium) ===")
            conc_cases = [c for c in CASES if c.category in ("short", "medium") and c.bench_runs > 0 and c.name in ok_names]
            for workers in (1, 4, 8):
                r_conc = run_concurrency(harness.rust_url, conc_cases, workers, args.concurrency_secs)
                j_conc = run_concurrency(harness.java_url, conc_cases, workers, args.concurrency_secs)
                ratio = round(r_conc["req_per_sec"] / j_conc["req_per_sec"], 2) if j_conc["req_per_sec"] > 0 else 0.0
                concurrency_results.append({"workers": workers, "rust": r_conc, "java": j_conc, "throughput_ratio": ratio})
                print(
                    f"workers={workers}: Rust {r_conc['req_per_sec']:6.1f} req/s (p50={r_conc['p50_ms']:5.1f}ms, p95={r_conc['p95_ms']:5.1f}ms) | "
                    f"Java {j_conc['req_per_sec']:6.1f} req/s (p50={j_conc['p50_ms']:5.1f}ms, p95={j_conc['p95_ms']:5.1f}ms) | "
                    f"Ratio {ratio:.2f}x"
                )

        rust_mem_peak = read_proc_rss_mb(harness.rust_proc.pid)  # type: ignore[union-attr]
        java_mem_peak = read_docker_rss_mb(harness.java_container)
        print("\n=== 5. Memory Footprint (RSS) ===")
        print(f"Rust: idle={rust_mem_idle['rss_mb']:.1f} MiB, warm={rust_mem_warm['rss_mb']:.1f} MiB, post-load={rust_mem_peak['rss_mb']:.1f} MiB (VmHWM={rust_mem_peak['hwm_mb']:.1f} MiB)")
        print(f"Java: idle={java_mem_idle['rss_mb']:.1f} MiB, warm={java_mem_warm['rss_mb']:.1f} MiB, post-load={java_mem_peak['rss_mb']:.1f} MiB (VmHWM={java_mem_peak['hwm_mb']:.1f} MiB)")

        case_by_name = {c.name: c for c in CASES}
        parity_failures: list[str] = []
        for r in parity_results:
            if "rust_error" in r or "java_error" in r:
                parity_failures.append(f"{r['case']}: error rust={r.get('rust_error')} java={r.get('java_error')}")
                continue
            if r["rust_coords"] == 0 or r["java_coords"] == 0 or r["median_dist_m"] < 0:
                parity_failures.append(
                    f"{r['case']}: empty/invalid geometry rust_coords={r['rust_coords']} java_coords={r['java_coords']}"
                )
                continue
            if abs(r["length_diff_pct"]) > 0.25:
                parity_failures.append(f"{r['case']}: length diff {r['length_diff_pct']:+.2f}% > 0.25%")
            if abs(r["cost_diff_pct"]) > 0.25:
                parity_failures.append(f"{r['case']}: cost diff {r['cost_diff_pct']:+.2f}% > 0.25%")
            asc_tol = max(5.0, 0.02 * abs(r["java_ascend_m"]))
            if abs(r["rust_ascend_m"] - r["java_ascend_m"]) > asc_tol:
                parity_failures.append(
                    f"{r['case']}: ascend diff rust={r['rust_ascend_m']} java={r['java_ascend_m']} (tol={asc_tol:.1f}m)"
                )
            case = case_by_name[r["case"]]
            if "straight" not in case.extra and abs(r["time_diff_pct"]) > 3.0:
                parity_failures.append(f"{r['case']}: time diff {r['time_diff_pct']:+.2f}% > 3.0%")
            if "timode" in case.extra and (r["rust_voicehints"] == 0 or r["java_voicehints"] == 0):
                parity_failures.append(
                    f"{r['case']}: missing voicehints rust={r['rust_voicehints']} java={r['java_voicehints']}"
                )
            if r["median_dist_m"] > 350.0:
                parity_failures.append(f"{r['case']}: median geometry diff {r['median_dist_m']}m > 350m")

        rust_version = fetch_rust_version(harness.rust_url)
        report = {
            "meta": {
                "threads": args.threads,
                "segments": sorted(p.name for p in args.segments.glob("*.rd5")),
                "java_version": "BRouter 1.7.10 (OpenJDK 21 JRE, -Xmx512m)",
                "rust_version": rust_version,
            },
            "cold_start_ms": {"rust": rust_cold_start, "java": java_cold_start},
            "memory_mb": {
                "rust": {"idle": rust_mem_idle, "warm": rust_mem_warm, "post_load": rust_mem_peak},
                "java": {"idle": java_mem_idle, "warm": java_mem_warm, "post_load": java_mem_peak},
            },
            "parity": parity_results,
            "parity_failures": parity_failures,
            "cold_first_hit": cold_first_hit,
            "warm_latency": warm_results,
            "concurrency": concurrency_results,
        }

        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(report, indent=2), encoding="utf-8")
            print(f"\nWrote full JSON report to {args.out}")

        if args.strict_parity and parity_failures:
            print("\nSTRICT PARITY FAILED:", file=sys.stderr)
            for f in parity_failures:
                print(f"  - {f}", file=sys.stderr)
            return 1
        return 0
    finally:
        harness.cleanup()


if __name__ == "__main__":
    sys.exit(main())
