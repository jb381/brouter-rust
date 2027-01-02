#!/usr/bin/env python3
"""Head-to-head differential parity & performance benchmark: brouter-rust vs upstream Java BRouter.

Runs both servers against the EXACT same `.rd5` segments and `.brf` profiles directory
with identical thread budgets, measuring:
  1. Repeated cold-start latency (process launch -> first HTTP 200 route) median/IQR
  2. Differential parity across routes (classic 32-case matrix or a corpus preset)
     (distance, filtered/plain ascent, cost, time, energy, voice hints, geometry,
      canonical geometry SHA-256)
  3. Interleaved randomized AB/BA warm-cache latency trials
  4. Interleaved multi-worker concurrent throughput windows (1, 4, 8 workers)
  5. Idle, warm, steady, peak & HWM memory footprint (RSS sampler + Docker cgroup)

Exits non-zero if a request failed or parity broke (--no-strict-parity allows the latter).
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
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
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from bench_common import (
    ProcessMemorySampler,
    allocate_free_port,
    canonical_geometry_sha256,
    compare_latencies,
    fmt_opt as _fmt_opt,
    format_comparison,
    latency_stats,
    read_docker_cgroup_memory_mb,
    read_proc_rss_mb,
    resolve_preset,
    route_cache_off_args,
)


@dataclass(frozen=True)
class RouteCase:
    name: str
    category: str  # short | medium | long | profile | feature (or corpus category)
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
    return f"{base.rstrip('/')}/brouter?{urllib.parse.urlencode(params)}"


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


def fetch_rust_version_info(base: str) -> dict[str, Any]:
    info, _, err = fetch_json_safe(f"{base}/api/version", timeout=5.0)
    if err or not isinstance(info, dict):
        return {}
    return info


def format_rust_version(info: dict[str, Any], tile_cache_mb: int, threads: int) -> str:
    if not info:
        return f"brouter-rust (version unknown, tile_cache_mb={tile_cache_mb}, threads={threads})"
    version = info.get("version", "unknown")
    sha = info.get("git_sha")
    tag = info.get("release_tag")
    parts = [f"brouter-rust {version}"]
    extras = []
    if tag:
        extras.append(str(tag))
    if sha:
        extras.append(str(sha))
    extras.append(f"tile_cache_mb={tile_cache_mb}")
    extras.append(f"threads={threads}")
    return f"{parts[0]} ({', '.join(extras)})"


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
            best = float("inf")
            for lon2, lat2 in dst:
                avg_lat = (lat1 + lat2) * 0.5
                dlon = (lon2 - lon1) * (111320.0 * math.cos(math.radians(avg_lat)))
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


def extract_props(fc: Any) -> dict[str, Any]:
    if not isinstance(fc, dict):
        raise ValueError(f"expected GeoJSON object, got {type(fc).__name__}")
    features = fc.get("features")
    if not isinstance(features, list) or not features:
        raise ValueError("GeoJSON has no features")
    feat = features[0]
    if not isinstance(feat, dict):
        raise ValueError("GeoJSON feature is not an object")
    p = feat.get("properties")
    if p is None:
        p = {}
    elif not isinstance(p, dict):
        raise ValueError("GeoJSON feature properties is not an object")
    geom = feat.get("geometry")
    if not isinstance(geom, dict):
        raise ValueError("GeoJSON feature missing geometry object")
    coords = geom.get("coordinates")
    if not isinstance(coords, list):
        raise ValueError("GeoJSON geometry missing coordinates list")
    return {
        "track_length": float(p.get("track-length", 0) or 0),
        "filtered_ascend": float(p.get("filtered ascend", 0) or 0),
        "plain_ascend": float(p.get("plain-ascend", 0) or 0),
        "total_time": float(p.get("total-time", 0) or 0),
        "total_energy": float(p.get("total-energy", 0) or 0),
        "cost": float(p.get("cost", 0) or 0),
        "voicehints": len(p.get("voicehints", []) or []),
        "coords_len": len(coords),
        "coords": coords,
        "canonical_geometry_sha256": canonical_geometry_sha256(fc),
    }


def pct_diff(rust_val: float, java_val: float) -> float:
    if java_val == 0:
        return 0.0 if rust_val == 0 else 100.0
    return round((rust_val - java_val) / abs(java_val) * 100.0, 3)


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
        tile_cache_mb: int = 128,
        probe_case: RouteCase | None = None,
    ) -> None:
        self.rust_bin = rust_bin
        self.java_dir = java_dir
        self.segments = segments
        self.profiles = profiles
        self.threads = threads
        self.java_port = java_port
        self.rust_port = rust_port
        self.tile_cache_mb = tile_cache_mb
        self.probe_case = probe_case or CASES[0]
        self.tmp_dir = Path(tempfile.mkdtemp(prefix="brouter-bench-"))
        (self.tmp_dir / "custom-rust").mkdir()
        (self.tmp_dir / "custom-java").mkdir()
        self.rust_proc: subprocess.Popen[bytes] | None = None
        self.java_container = f"brouter-java-bench-{os.getpid()}"
        self.rust_stderr_path = self.tmp_dir / "rust-server.stderr.log"

    @property
    def java_url(self) -> str:
        return f"http://127.0.0.1:{self.java_port}"

    @property
    def rust_url(self) -> str:
        return f"http://127.0.0.1:{self.rust_port}"

    def _rust_stderr_tail(self) -> str:
        try:
            return self.rust_stderr_path.read_text(encoding="utf-8", errors="replace")[-1500:].strip()
        except OSError:
            return ""

    def start_rust(self) -> float:
        self.stop_rust()
        t0 = time.perf_counter()
        cmd = [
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
            "--tile-cache-mb",
            str(self.tile_cache_mb),
            "--no-mcp",
            *route_cache_off_args(self.rust_bin),
        ]
        with open(self.rust_stderr_path, "wb") as errf:
            self.rust_proc = subprocess.Popen(
                cmd,
                stdout=subprocess.DEVNULL,
                stderr=errf,
            )
        return self._wait_first_route(self.rust_url, t0)

    def start_java(self) -> float:
        self.stop_java()
        t0 = time.perf_counter()
        cmd = [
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
        ]
        try:
            subprocess.run(cmd, check=True, capture_output=True, text=True)
        except subprocess.CalledProcessError as e:
            raise RuntimeError(
                f"Failed to start Java BRouter container: {(e.stderr or e.stdout or '')[-1500:]}"
            )
        return self._wait_first_route(self.java_url, t0)

    def _wait_first_route(self, base: str, t0: float) -> float:
        probe_url = build_url(base, self.probe_case)
        deadline = time.perf_counter() + 30.0
        while time.perf_counter() < deadline:
            if base == self.rust_url and self.rust_proc is not None:
                rc = self.rust_proc.poll()
                if rc is not None:
                    tail = self._rust_stderr_tail()
                    raise RuntimeError(
                        f"Rust server exited early with code {rc}"
                        + (f":\n{tail}" if tail else "")
                    )
            try:
                fetch_json(probe_url, timeout=5.0)
                return round((time.perf_counter() - t0) * 1000.0, 2)
            except Exception:
                if base == self.rust_url and self.rust_proc is not None and self.rust_proc.poll() is not None:
                    tail = self._rust_stderr_tail()
                    raise RuntimeError(
                        f"Rust server exited early with code {self.rust_proc.returncode}"
                        + (f":\n{tail}" if tail else "")
                    )
                time.sleep(0.02)
        raise RuntimeError(f"Server at {base} failed to answer within 30s")

    def stop_rust(self) -> None:
        if self.rust_proc is not None:
            if self.rust_proc.poll() is None:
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


def run_concurrency_raw(
    base: str, cases: list[RouteCase], workers: int, duration_s: float
) -> tuple[list[float], int, float]:
    urls = [build_url(base, c) for c in cases]
    if not urls:
        return [], 0, 0.0
    latencies: list[float] = []
    errors = 0

    def worker(idx: int, stop_at: float) -> tuple[list[float], int]:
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
    stop_at = t0 + duration_s
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [ex.submit(worker, w, stop_at) for w in range(workers)]
        for f in futs:
            try:
                ls, err = f.result()
            except Exception:
                ls, err = [], 1
            latencies.extend(ls)
            errors += err
    elapsed = time.perf_counter() - t0
    return latencies, errors, elapsed


def summarize_concurrency(
    latencies: list[float], errors: int, elapsed: float, workers: int
) -> dict[str, Any]:
    st = latency_stats(latencies)
    return {
        "workers": workers,
        "requests": len(latencies),
        "errors": errors,
        "req_per_sec": round(len(latencies) / elapsed, 2) if elapsed > 0 else 0.0,
        "p50_ms": round(st["p50"], 2),
        "p95_ms": round(st["p95"], 2),
        "p99_ms": round(st["p99"], 2),
        "mean_ms": round(st["mean"], 2),
        "max_ms": round(st["max"], 2),
    }


def suite_to_cases(routes: list[dict[str, Any]]) -> tuple[list[RouteCase], int]:
    """Convert corpus routes into differential benchmark cases (routing GeoJSON only)."""
    out: list[RouteCase] = []
    skipped = 0
    for r in routes:
        params = r.get("params", {}) or {}
        mode = str(params.get("engineMode", "0"))
        fmt = str(params.get("format", "geojson")).lower()
        if mode not in ("0", "4") or fmt not in ("geojson", "json"):
            skipped += 1
            continue
        extra = {
            str(k): str(v)
            for k, v in params.items()
            if k not in ("format", "lonlats", "profile")
        }
        cat = str(r.get("category", "corpus"))
        bench_runs = 1 if cat == "ultra" else (2 if cat == "long" else 3)
        out.append(
            RouteCase(
                name=str(r["id"]),
                category=cat,
                lonlats=str(r["lonlats"]),
                profile=str(r["profile"]),
                extra=extra,
                bench_runs=bench_runs,
            )
        )
    return out, skipped


def _order_hash(seed: int, *parts: Any) -> int:
    material = ":".join([str(seed)] + [str(p) for p in parts]).encode("utf-8")
    return hashlib.sha256(material).digest()[0]


def render_java_markdown(report: dict[str, Any]) -> str:
    meta = report.get("meta", {})
    lines: list[str] = ["# BRouter Rust vs Java Differential Benchmark", ""]
    lines.append("## Metadata")
    lines.append("")
    lines.append("| Field | Value |")
    lines.append("|---|---|")
    for key, label in (
        ("suite", "Suite"),
        ("preset", "Preset"),
        ("cases", "Routes"),
        ("threads", "Server threads"),
        ("tile_cache_mb", "Tile cache budget (MiB)"),
        ("rust_version", "Rust version"),
        ("java_version", "Java version"),
        ("timestamp", "Timestamp"),
    ):
        if key in meta and meta[key] is not None:
            lines.append(f"| {label} | {meta[key]} |")
    if meta.get("segments"):
        lines.append(f"| Segments | {', '.join(meta['segments'])} |")
    lines.append("")

    cold = report.get("cold_start_ms", {})
    lines.append("## Cold Start Latency (launch → first HTTP 200 route)")
    lines.append("")
    lines.append("| Server | Median | IQR | Min | Max | Samples |")
    lines.append("|---|---|---|---|---|---|")
    for side in ("rust", "java"):
        lines.append(
            f"| {side} | {cold.get(f'{side}_median_ms', 'n/a')} ms | "
            f"{cold.get(f'{side}_iqr_ms', 'n/a')} ms | "
            f"{cold.get(f'{side}_min_ms', 'n/a')} ms | "
            f"{cold.get(f'{side}_max_ms', 'n/a')} ms | "
            f"{len(cold.get(f'{side}_samples', []))} |"
        )
    lines.append("")

    mem = report.get("memory_mb", {})
    lines.append("## Memory Footprint")
    lines.append("")
    lines.append("| Server | Idle | Warm | Steady median | Peak | HWM |")
    lines.append("|---|---|---|---|---|---|")
    rmem = mem.get("rust", {})
    jmem = mem.get("java", {})
    r_samples = rmem.get("sampler") or {}
    r_idle = r_samples.get("idle_mb", (rmem.get("idle") or {}).get("rss_mb"))
    r_warm = r_samples.get("warm_mb", (rmem.get("warm") or {}).get("rss_mb"))
    r_steady = r_samples.get("steady_median_mb")
    r_peak = r_samples.get("peak_mb", (rmem.get("post_load") or {}).get("rss_mb"))
    r_hwm = r_samples.get("hwm_mb", (rmem.get("post_load") or {}).get("hwm_mb"))
    j_idle = (jmem.get("idle") or {}).get("rss_mb")
    j_warm = (jmem.get("warm") or {}).get("rss_mb")
    j_peak = (jmem.get("post_load") or {}).get("rss_mb")
    j_hwm = (jmem.get("post_load") or {}).get("hwm_mb")
    for label, row in (
        ("Rust", (r_idle, r_warm, r_steady, r_peak, r_hwm)),
        ("Java", (j_idle, j_warm, None, j_peak, j_hwm)),
    ):
        cells = [f"{v:.1f} MiB" if isinstance(v, (int, float)) else "n/a" for v in row]
        lines.append(f"| {label} | " + " | ".join(cells) + " |")
    lines.append("")

    parity = report.get("parity", [])
    failures = report.get("parity_failures", [])
    lines.append("## Differential Parity")
    lines.append("")
    lines.append(f"- Routes compared: **{len(parity)}**")
    lines.append(f"- Parity failures: **{len(failures)}**")
    if failures:
        for f in failures[:30]:
            lines.append(f"  - {f}")
    else:
        lines.append("✅ No parity failures detected.")
    lines.append("")
    lines.append(
        "| Case | Category | Dist R/J (m) | ΔDist% | Ascend R/J | Plain R/J | Cost R/J | Energy R/J | Time Δ% | Geo med/max | SHA match |"
    )
    lines.append("|---|---|---|---|---|---|---|---|---|---|---|")
    for r in parity:
        if "rust_error" in r or "java_error" in r:
            lines.append(
                f"| `{r.get('case')}` | {r.get('category')} | ERROR rust={r.get('rust_error')} java={r.get('java_error')} |"
                + " |" * 9
            )
            continue
        lines.append(
            f"| `{r.get('case')}` | {r.get('category')} | "
            f"{int(r.get('rust_length_m', 0))}/{int(r.get('java_length_m', 0))} | "
            f"{r.get('length_diff_pct', 0):+.2f}% | "
            f"{int(r.get('rust_ascend_m', 0))}/{int(r.get('java_ascend_m', 0))} | "
            f"{int(r.get('rust_plain_ascend_m', 0))}/{int(r.get('java_plain_ascend_m', 0))} | "
            f"{int(r.get('rust_cost', 0))}/{int(r.get('java_cost', 0))} | "
            f"{r.get('rust_energy_j', 0):.0f}/{r.get('java_energy_j', 0):.0f} | "
            f"{r.get('time_diff_pct', 0):+.2f}% | "
            f"{r.get('median_dist_m', -1):.1f}m/{r.get('max_dist_m', -1):.1f}m | "
            f"{'✅' if r.get('canonical_geometry_match') else '❌'} |"
        )
    lines.append("")

    cold_first_hit = report.get("cold_first_hit", [])
    if cold_first_hit:
        lines.append("## Cold First-Hit Latency (per route)")
        lines.append("")
        lines.append("| Case | Category | Rust | Java | Speedup |")
        lines.append("|---|---|---|---|---|")
        for r in cold_first_hit:
            lines.append(
                f"| `{r.get('case')}` | {r.get('category')} | "
                f"{_fmt_opt(r.get('rust_ms'))} ms | "
                f"{_fmt_opt(r.get('java_ms'))} ms | "
                f"{_fmt_opt(r.get('speedup'))}x |"
            )
        lines.append("")

    warm = report.get("warm_latency", [])
    if warm:
        wov = report.get("warm_overall") or {}
        lines.append("## Warm-Cache Latency (interleaved AB/BA trials)")
        lines.append("")
        if wov:
            lines.append(f"Overall, Rust against Java: {format_comparison(wov)}")
            lines.append("")
        lines.append(
            "| Case | Cat | Runs | Rust med | Java med | Speedup | Rust p95 | Java p95 | Δ% |"
        )
        lines.append("|---|---|---|---|---|---|---|---|---|")
        for r in warm:
            if r.get("error"):
                lines.append(f"| `{r.get('case')}` | {r.get('category')} | ERROR {r.get('error')} |" + " |" * 6)
                continue
            lines.append(
                f"| `{r.get('case')}` | {r.get('category')} | {r.get('runs')} | "
                f"{_fmt_opt(r.get('rust_median_ms'))} ms | {_fmt_opt(r.get('java_median_ms'))} ms | "
                f"{_fmt_opt(r.get('speedup'))}x | {_fmt_opt(r.get('rust_p95_ms'))} ms | "
                f"{_fmt_opt(r.get('java_p95_ms'))} ms | {_fmt_opt(r.get('pct_delta'), 2, True)}% |"
            )
        lines.append("")

    conc = report.get("concurrency", [])
    if conc:
        lines.append("## Concurrent Throughput (interleaved windows)")
        lines.append("")
        lines.append(
            "| Workers | Rust req/s | Rust p50/p95 | Java req/s | Java p50/p95 | Ratio |"
        )
        lines.append("|---|---|---|---|---|---|")
        for c in conc:
            rr = c.get("rust", {})
            jj = c.get("java", {})
            lines.append(
                f"| {c.get('workers')} | {rr.get('req_per_sec', 0):.1f} | "
                f"{rr.get('p50_ms', 0):.1f}/{rr.get('p95_ms', 0):.1f} ms | "
                f"{jj.get('req_per_sec', 0):.1f} | "
                f"{jj.get('p50_ms', 0):.1f}/{jj.get('p95_ms', 0):.1f} ms | "
                f"{c.get('throughput_ratio', 0):.2f}x |"
            )
        lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Benchmark & differential-test brouter-rust vs Java BRouter")
    ap.add_argument("--rust-bin", type=Path, default=Path("target/release/brouter"))
    ap.add_argument("--java-dir", type=Path, required=True, help="Directory containing brouter-1.7.10-all.jar")
    ap.add_argument("--segments", type=Path, default=Path("segments-full"))
    ap.add_argument("--profiles", type=Path, default=Path("fixtures/profiles2"))
    ap.add_argument("--suite", type=Path, default=None, help="Optional route-suite routes.json")
    ap.add_argument("--preset", type=str, default=None, help="Optional corpus preset name (requires suite)")
    ap.add_argument("--threads", type=int, default=4)
    ap.add_argument("--java-port", type=int, default=None, help="Default: a free port")
    ap.add_argument("--rust-port", type=int, default=None, help="Default: a free port")
    ap.add_argument("--tile-cache-mb", type=int, default=128)
    ap.add_argument("--concurrency-secs", type=float, default=6.0)
    ap.add_argument("--cold-starts", type=int, default=3, help="Repeated cold-start measurements")
    ap.add_argument("--bench-runs", type=int, default=None, help="Override warm-latency trial count per benchmarked route")
    ap.add_argument("--warmup-runs", type=int, default=None, help="Override warmup repetitions per benchmarked route")
    ap.add_argument("--seed", type=int, default=42, help="Seed for AB/BA interleaving")
    ap.add_argument(
        "--strict-parity",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Exit non-zero if any route exceeds parity thresholds (failed requests always do)",
    )
    ap.add_argument("--skip-bench", action="store_true", help="Run differential parity matrix only (skip warm/concurrency benchmarks)")
    ap.add_argument("--out", type=Path, default=None, help="Write JSON report to this path")
    ap.add_argument("--markdown-out", type=Path, default=None, help="Write Markdown report to this path")
    args = ap.parse_args(argv)

    if args.cold_starts <= 0:
        ap.error("--cold-starts must be > 0")
    if args.bench_runs is not None and args.bench_runs <= 0:
        ap.error("--bench-runs must be > 0")
    if args.warmup_runs is not None and args.warmup_runs < 0:
        ap.error("--warmup-runs must be >= 0")
    if args.tile_cache_mb < 0:
        ap.error("--tile-cache-mb must be >= 0")

    suite_data: dict[str, Any] | None = None
    suite_name = "classic-32"
    preset_name: str | None = None
    cases: list[RouteCase] = CASES
    skipped = 0
    if args.preset and args.suite is None:
        default_suite = Path("fixtures/route-suite/routes.json")
        if default_suite.is_file():
            args.suite = default_suite
    if args.suite is not None:
        try:
            suite_data = json.loads(args.suite.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as e:
            print(f"Failed to load suite {args.suite}: {e}", file=sys.stderr)
            return 2
        suite_name = str(suite_data.get("name", args.suite.name))
        preset_name = args.preset
        if args.preset:
            try:
                selected = resolve_preset(suite_data, args.preset)
            except ValueError as e:
                print(f"Error: {e}", file=sys.stderr)
                return 2
        else:
            selected = list(suite_data.get("routes", []))
        cases, skipped = suite_to_cases(selected)
        if skipped:
            print(
                f"Note: skipped {skipped} non-GeoJSON-routing corpus routes for differential parity benchmark",
                file=sys.stderr,
            )
        if not cases:
            print("No benchmarkable routes selected.", file=sys.stderr)
            return 1

    harness = ServerHarness(
        rust_bin=args.rust_bin.resolve(),
        java_dir=args.java_dir.resolve(),
        segments=args.segments.resolve(),
        profiles=args.profiles.resolve(),
        threads=args.threads,
        java_port=args.java_port or allocate_free_port(),
        rust_port=args.rust_port or allocate_free_port(),
        tile_cache_mb=args.tile_cache_mb,
        probe_case=cases[0],
    )

    try:
        print(f"=== 1. Cold-Start Benchmark ({args.cold_starts} runs, launch -> first HTTP 200 route) ===")
        request_failures: list[str] = []
        rust_cold_samples: list[float] = []
        java_cold_samples: list[float] = []
        for i in range(args.cold_starts):
            harness.stop_rust()
            harness.stop_java()
            sides = ["rust", "java"] if _order_hash(args.seed, "cold", i) % 2 == 0 else ["java", "rust"]
            run_rust: float | None = None
            run_java: float | None = None
            for side in sides:
                try:
                    if side == "rust":
                        run_rust = harness.start_rust()
                        rust_cold_samples.append(run_rust)
                        harness.stop_rust()
                    else:
                        run_java = harness.start_java()
                        java_cold_samples.append(run_java)
                        harness.stop_java()
                except Exception as e:
                    request_failures.append(f"cold start {side}, run {i}: {e}")
                    print(f"Cold start {side} failed on run {i}: {e}", file=sys.stderr)
            print(
                f"  run {i + 1}/{args.cold_starts}: "
                f"rust={f'{run_rust} ms' if run_rust is not None else 'ERR'}, "
                f"java={f'{run_java} ms' if run_java is not None else 'ERR'}"
            )
        # Ensure both servers are freshly running for the parity matrix.
        harness.stop_rust()
        harness.stop_java()
        rust_cold_first = harness.start_rust()
        java_cold_first = harness.start_java()

        rust_cold_stats = latency_stats(rust_cold_samples)
        java_cold_stats = latency_stats(java_cold_samples)
        print(
            f"Rust cold start median: {rust_cold_stats['median']:.1f} ms (IQR {rust_cold_stats['iqr']:.1f} ms)"
        )
        print(
            f"Java cold start median: {java_cold_stats['median']:.1f} ms (IQR {java_cold_stats['iqr']:.1f} ms)"
        )

        rust_sampler: ProcessMemorySampler | None = None
        if harness.rust_proc is not None:
            rust_sampler = ProcessMemorySampler(harness.rust_proc.pid)
            rust_sampler.mark_idle()
        rust_mem_idle = read_proc_rss_mb(harness.rust_proc.pid) if harness.rust_proc is not None else {"rss_mb": 0.0, "hwm_mb": 0.0}
        java_mem_idle = read_docker_cgroup_memory_mb(harness.java_container)
        print(f"Rust idle RSS: {rust_mem_idle['rss_mb']:.1f} MiB | Java idle RSS: {java_mem_idle.get('rss_mb')} MiB")

        print(f"\n=== 2. Differential Parity Matrix ({len(cases)} routes/profiles/features) ===")
        parity_results: list[dict[str, Any]] = []
        cold_first_hit: list[dict[str, Any]] = []
        hdr = (
            f"{'Case':32s} {'Dist(R/J m)':18s} {'dDist%':7s} {'Asc(R/J)':11s} "
            f"{'Cost(R/J)':15s} {'MedGeo':7s} {'Cold(R/J ms)':15s}"
        )
        print(hdr)
        print("-" * len(hdr))
        for case in cases:
            rust_first = _order_hash(args.seed, "parity", case.name) % 2 == 0
            if rust_first:
                r_fc, r_ms, r_err = fetch_json_safe(build_url(harness.rust_url, case))
                j_fc, j_ms, j_err = fetch_json_safe(build_url(harness.java_url, case))
            else:
                j_fc, j_ms, j_err = fetch_json_safe(build_url(harness.java_url, case))
                r_fc, r_ms, r_err = fetch_json_safe(build_url(harness.rust_url, case))

            rp: dict[str, Any] | None = None
            jp: dict[str, Any] | None = None
            if not r_err:
                try:
                    rp = extract_props(r_fc)
                except ValueError as e:
                    r_err = f"invalid Rust response: {e}"
            if not j_err:
                try:
                    jp = extract_props(j_fc)
                except ValueError as e:
                    j_err = f"invalid Java response: {e}"

            if r_err or j_err or rp is None or jp is None:
                entry = {
                    "case": case.name,
                    "category": case.category,
                    "profile": case.profile,
                    "rust_error": r_err,
                    "java_error": j_err,
                }
                parity_results.append(entry)
                request_failures.append(f"{case.name}: rust={r_err} java={j_err}")
                print(f"{case.name:32s} ERROR rust={r_err} java={j_err}")
                continue

            geo = geometry_metrics(rp["coords"], jp["coords"])
            dd = pct_diff(rp["track_length"], jp["track_length"])
            da = pct_diff(rp["filtered_ascend"], jp["filtered_ascend"])
            dpa = pct_diff(rp["plain_ascend"], jp["plain_ascend"])
            dc = pct_diff(rp["cost"], jp["cost"])
            dt = pct_diff(rp["total_time"], jp["total_time"])
            de = pct_diff(rp["total_energy"], jp["total_energy"])
            canonical_match = rp["canonical_geometry_sha256"] == jp["canonical_geometry_sha256"]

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
                "plain_ascend_diff_pct": dpa,
                "rust_cost": rp["cost"],
                "java_cost": jp["cost"],
                "cost_diff_pct": dc,
                "rust_time_s": rp["total_time"],
                "java_time_s": jp["total_time"],
                "time_diff_pct": dt,
                "rust_energy_j": rp["total_energy"],
                "java_energy_j": jp["total_energy"],
                "energy_diff_pct": de,
                "rust_voicehints": rp["voicehints"],
                "java_voicehints": jp["voicehints"],
                "rust_coords": rp["coords_len"],
                "java_coords": jp["coords_len"],
                "rust_geometry_sha256": rp["canonical_geometry_sha256"],
                "java_geometry_sha256": jp["canonical_geometry_sha256"],
                "canonical_geometry_match": canonical_match,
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
                f"{case.name:32s} "
                f"{int(rp['track_length']):7d}/{int(jp['track_length']):<7d}   "
                f"{dd:+6.2f}% "
                f"{int(rp['filtered_ascend']):4d}/{int(jp['filtered_ascend']):<5d} "
                f"{int(rp['cost']):6d}/{int(jp['cost']):<7d} "
                f"{geo['median_dist_m']:5.1f}m "
                f"{r_ms:6.1f}/{j_ms:<6.1f}"
            )

        warm_results: list[dict[str, Any]] = []
        concurrency_results: list[dict[str, Any]] = []
        warm_overall: dict[str, Any] = {}
        rust_mem_warm = rust_mem_idle
        java_mem_warm = java_mem_idle

        if not args.skip_bench:
            print("\n=== 3. Warm-Cache Latency Benchmark (interleaved AB/BA trials) ===")
            ok_names = {r["case"] for r in parity_results if "rust_error" not in r}
            bench_cases = [c for c in cases if c.bench_runs > 0 and c.name in ok_names]
            # Extra warmup pass so JVM C2 JIT and the Rust tile LRU are both fully warm.
            for c in bench_cases:
                warm_reps = (
                    args.warmup_runs
                    if args.warmup_runs is not None
                    else (1 if c.category in ("long", "ultra") else 3)
                )
                for rep in range(warm_reps):
                    order = [harness.rust_url, harness.java_url]
                    if _order_hash(args.seed, "warmup", c.name, rep) % 2:
                        order.reverse()
                    for base in order:
                        try:
                            fetch_json(build_url(base, c))
                        except Exception:
                            pass

            if rust_sampler is not None:
                rust_sampler.mark_warm()
            rust_mem_warm = read_proc_rss_mb(harness.rust_proc.pid) if harness.rust_proc is not None else rust_mem_idle
            java_mem_warm = read_docker_cgroup_memory_mb(harness.java_container)

            whdr = (
                f"{'Case':32s} {'Cat':9s} {'Rust med':10s} {'Java med':10s} "
                f"{'Speedup':8s} {'Rust p95':10s} {'Java p95':10s}"
            )
            print(whdr)
            print("-" * len(whdr))
            case_median_pairs: list[tuple[float, float]] = []
            for c in bench_cases:
                runs = args.bench_runs if args.bench_runs is not None else c.bench_runs
                r_times: list[float] = []
                j_times: list[float] = []
                errors: list[str] = []
                for run_idx in range(runs):
                    rust_first = _order_hash(args.seed, "warm", c.name, run_idx) % 2 == 0
                    r_ms: float | None = None
                    j_ms: float | None = None
                    if rust_first:
                        _, r_ms, r_err = fetch_json_safe(build_url(harness.rust_url, c))
                        _, j_ms, j_err = fetch_json_safe(build_url(harness.java_url, c))
                    else:
                        _, j_ms, j_err = fetch_json_safe(build_url(harness.java_url, c))
                        _, r_ms, r_err = fetch_json_safe(build_url(harness.rust_url, c))
                    if r_err or j_err:
                        errors.append(f"rust={r_err} java={j_err}")
                        continue
                    if r_ms is not None and j_ms is not None:
                        r_times.append(r_ms)
                        j_times.append(j_ms)
                request_failures.extend(f"{c.name} (warm): {e}" for e in errors)
                if not r_times or not j_times:
                    warm_results.append(
                        {
                            "case": c.name,
                            "category": c.category,
                            "profile": c.profile,
                            "runs": runs,
                            "error": "; ".join(errors)[:300] if errors else "no valid samples",
                        }
                    )
                    print(f"{c.name:32s} {c.category:9s} ERROR")
                    continue
                r_st = latency_stats(r_times)
                j_st = latency_stats(j_times)
                r_med = r_st["median"]
                j_med = j_st["median"]
                speedup = j_med / r_med if r_med > 0 else 0.0
                case_median_pairs.append((j_med, r_med))
                warm_results.append(
                    {
                        "case": c.name,
                        "category": c.category,
                        "profile": c.profile,
                        "runs": runs,
                        "rust_median_ms": round(r_med, 2),
                        "java_median_ms": round(j_med, 2),
                        "rust_p95_ms": round(r_st["p95"], 2),
                        "java_p95_ms": round(j_st["p95"], 2),
                        "rust_iqr_ms": round(r_st["iqr"], 2),
                        "java_iqr_ms": round(j_st["iqr"], 2),
                        "rust_mean_ms": round(r_st["mean"], 2),
                        "java_mean_ms": round(j_st["mean"], 2),
                        "speedup": round(speedup, 2),
                        "pct_delta": round((r_med / j_med - 1.0) * 100.0, 3) if j_med > 0 else None,
                        "errors": errors,
                    }
                )
                print(
                    f"{c.name:32s} {c.category:9s} {r_med:7.2f} ms {j_med:7.2f} ms {speedup:6.2f}x "
                    f"{r_st['p95']:7.2f} ms {j_st['p95']:7.2f} ms"
                )
            if case_median_pairs:  # baseline Java, candidate Rust
                warm_overall = compare_latencies(case_median_pairs, seed=args.seed)
                print(f"Overall: {format_comparison(warm_overall)}")

            print(
                f"\n=== 4. Concurrent Throughput ({args.concurrency_secs:.0f}s per side, interleaved windows) ==="
            )
            conc_cases = [
                c
                for c in cases
                if c.category in ("short", "medium", "micro") and c.bench_runs > 0 and c.name in ok_names
            ]
            if not conc_cases:
                conc_cases = bench_cases[: min(8, len(bench_cases))]
            for workers in (1, 4, 8):
                rust_lats: list[float] = []
                java_lats: list[float] = []
                rust_errs = 0
                java_errs = 0
                rust_elapsed = 0.0
                java_elapsed = 0.0
                windows = 2
                each_dur = max(0.1, args.concurrency_secs / windows)
                for w_idx in range(windows):
                    sides = ["rust", "java"] if _order_hash(args.seed, "conc", workers, w_idx) % 2 == 0 else ["java", "rust"]
                    for side in sides:
                        base = harness.rust_url if side == "rust" else harness.java_url
                        lats, errs, elapsed = run_concurrency_raw(base, conc_cases, workers, each_dur)
                        if side == "rust":
                            rust_lats.extend(lats)
                            rust_errs += errs
                            rust_elapsed += elapsed
                        else:
                            java_lats.extend(lats)
                            java_errs += errs
                            java_elapsed += elapsed
                r_conc = summarize_concurrency(rust_lats, rust_errs, rust_elapsed, workers)
                j_conc = summarize_concurrency(java_lats, java_errs, java_elapsed, workers)
                ratio = (
                    round(r_conc["req_per_sec"] / j_conc["req_per_sec"], 2)
                    if j_conc["req_per_sec"] > 0
                    else 0.0
                )
                if rust_errs or java_errs:
                    request_failures.append(f"{workers} workers: rust={rust_errs} java={java_errs} failed requests")
                concurrency_results.append(
                    {"workers": workers, "rust": r_conc, "java": j_conc, "throughput_ratio": ratio}
                )
                print(
                    f"workers={workers}: Rust {r_conc['req_per_sec']:6.1f} req/s "
                    f"(p50={r_conc['p50_ms']:5.1f}ms, p95={r_conc['p95_ms']:5.1f}ms) | "
                    f"Java {j_conc['req_per_sec']:6.1f} req/s "
                    f"(p50={j_conc['p50_ms']:5.1f}ms, p95={j_conc['p95_ms']:5.1f}ms) | "
                    f"Ratio {ratio:.2f}x"
                )

        rust_sampler_stats = rust_sampler.stop() if rust_sampler is not None else None
        rust_mem_peak = read_proc_rss_mb(harness.rust_proc.pid) if harness.rust_proc is not None else rust_mem_idle
        java_mem_peak = read_docker_cgroup_memory_mb(harness.java_container)
        print("\n=== 5. Memory Footprint (RSS) ===")
        if rust_sampler_stats:
            print(
                f"Rust: idle={rust_sampler_stats.get('idle_mb')} MiB, "
                f"warm={rust_sampler_stats.get('warm_mb')} MiB, "
                f"steady={rust_sampler_stats.get('steady_median_mb')} MiB, "
                f"peak={rust_sampler_stats.get('peak_mb')} MiB, "
                f"VmHWM={rust_sampler_stats.get('hwm_mb')} MiB"
            )
        print(
            f"Java: idle={java_mem_idle.get('rss_mb')} MiB, warm={java_mem_warm.get('rss_mb')} MiB, "
            f"post-load={java_mem_peak.get('rss_mb')} MiB (HWM={java_mem_peak.get('hwm_mb')} MiB)"
        )

        case_by_name = {c.name: c for c in cases}
        parity_failures: list[str] = []
        for r in parity_results:
            if "rust_error" in r or "java_error" in r:
                parity_failures.append(
                    f"{r['case']}: error rust={r.get('rust_error')} java={r.get('java_error')}"
                )
                continue
            if r["rust_coords"] == 0 or r["java_coords"] == 0 or r["median_dist_m"] < 0:
                parity_failures.append(
                    f"{r['case']}: empty/invalid geometry rust_coords={r['rust_coords']} "
                    f"java_coords={r['java_coords']}"
                )
                continue
            if abs(r["length_diff_pct"]) > 0.25:
                parity_failures.append(f"{r['case']}: length diff {r['length_diff_pct']:+.2f}% > 0.25%")
            if abs(r["cost_diff_pct"]) > 0.25:
                parity_failures.append(f"{r['case']}: cost diff {r['cost_diff_pct']:+.2f}% > 0.25%")
            asc_tol = max(5.0, 0.02 * abs(r["java_ascend_m"]))
            if abs(r["rust_ascend_m"] - r["java_ascend_m"]) > asc_tol:
                parity_failures.append(
                    f"{r['case']}: ascend diff rust={r['rust_ascend_m']} java={r['java_ascend_m']} "
                    f"(tol={asc_tol:.1f}m)"
                )
            plain_tol = max(5.0, 0.02 * abs(r["java_plain_ascend_m"]))
            if abs(r["rust_plain_ascend_m"] - r["java_plain_ascend_m"]) > plain_tol:
                parity_failures.append(
                    f"{r['case']}: plain ascend diff rust={r['rust_plain_ascend_m']} "
                    f"java={r['java_plain_ascend_m']} (tol={plain_tol:.1f}m)"
                )
            energy_tol = max(10.0, 0.03 * abs(r["java_energy_j"]))
            if abs(r["rust_energy_j"] - r["java_energy_j"]) > energy_tol:
                parity_failures.append(
                    f"{r['case']}: energy diff rust={r['rust_energy_j']:.1f} "
                    f"java={r['java_energy_j']:.1f} (tol={energy_tol:.1f})"
                )
            case = case_by_name[r["case"]]
            if "straight" not in case.extra and abs(r["time_diff_pct"]) > 3.0:
                parity_failures.append(f"{r['case']}: time diff {r['time_diff_pct']:+.2f}% > 3.0%")
            if "timode" in case.extra and (r["rust_voicehints"] == 0 or r["java_voicehints"] == 0):
                parity_failures.append(
                    f"{r['case']}: missing voicehints rust={r['rust_voicehints']} "
                    f"java={r['java_voicehints']}"
                )
            if r["median_dist_m"] > 350.0:
                parity_failures.append(f"{r['case']}: median geometry diff {r['median_dist_m']}m > 350m")
            if r["max_dist_m"] > 1000.0:
                parity_failures.append(f"{r['case']}: max geometry diff {r['max_dist_m']}m > 1000m")
            if not r.get("canonical_geometry_match"):
                parity_failures.append(f"{r['case']}: canonical geometry SHA-256 mismatch")

        version_info = fetch_rust_version_info(harness.rust_url)
        rust_version = format_rust_version(version_info, args.tile_cache_mb, args.threads)
        timestamp = datetime.now(timezone.utc).isoformat()
        report = {
            "meta": {
                "suite": suite_name,
                "preset": preset_name,
                "cases": len(cases),
                "skipped_non_geojson_routes": skipped,
                "threads": args.threads,
                "tile_cache_mb": args.tile_cache_mb,
                "cold_starts": args.cold_starts,
                "bench_runs_override": args.bench_runs,
                "warmup_runs_override": args.warmup_runs,
                "seed": args.seed,
                "segments": sorted(p.name for p in args.segments.glob("*.rd5")),
                "java_version": "BRouter 1.7.10 (OpenJDK 21 JRE, -Xmx512m)",
                "rust_version": rust_version,
                "rust_version_info": version_info,
                "timestamp": timestamp,
            },
            "cold_start_ms": {
                "rust": round(rust_cold_stats["median"], 2),
                "java": round(java_cold_stats["median"], 2),
                "rust_median_ms": round(rust_cold_stats["median"], 2),
                "rust_iqr_ms": round(rust_cold_stats["iqr"], 2),
                "rust_min_ms": round(rust_cold_stats["min"], 2),
                "rust_max_ms": round(rust_cold_stats["max"], 2),
                "java_median_ms": round(java_cold_stats["median"], 2),
                "java_iqr_ms": round(java_cold_stats["iqr"], 2),
                "java_min_ms": round(java_cold_stats["min"], 2),
                "java_max_ms": round(java_cold_stats["max"], 2),
                "rust_samples": [round(x, 2) for x in rust_cold_samples],
                "java_samples": [round(x, 2) for x in java_cold_samples],
                "initial_first_hit_ms": {
                    "rust": rust_cold_first,
                    "java": java_cold_first,
                },
            },
            "memory_mb": {
                "rust": {
                    "idle": rust_mem_idle,
                    "warm": rust_mem_warm,
                    "post_load": rust_mem_peak,
                    "sampler": rust_sampler_stats,
                },
                "java": {"idle": java_mem_idle, "warm": java_mem_warm, "post_load": java_mem_peak},
            },
            "parity": parity_results,
            "parity_failures": parity_failures,
            "request_failures": request_failures,
            "cold_first_hit": cold_first_hit,
            "warm_latency": warm_results,
            "warm_overall": warm_overall,
            "concurrency": concurrency_results,
        }

        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(report, indent=2), encoding="utf-8")
            print(f"\nWrote full JSON report to {args.out}")

        if args.markdown_out is not None:
            md = render_java_markdown(report)
            args.markdown_out.parent.mkdir(parents=True, exist_ok=True)
            args.markdown_out.write_text(md, encoding="utf-8")
            print(f"Wrote Markdown report to {args.markdown_out}")

        failed = False
        for title, found in (
            ("REQUESTS FAILED", request_failures),
            ("STRICT PARITY FAILED", parity_failures if args.strict_parity else []),
        ):
            if found:
                failed = True
                print(f"\n{title}:", file=sys.stderr)
                for f in found:
                    print(f"  - {f}", file=sys.stderr)
        return 1 if failed else 0
    finally:
        harness.cleanup()


if __name__ == "__main__":
    sys.exit(main())
