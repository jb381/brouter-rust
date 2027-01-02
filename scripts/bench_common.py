#!/usr/bin/env python3
"""Shared statistics, preset selection, hashing, memory sampling and Markdown reporting
utilities for BRouter benchmark scripts.

Standard-library only (no third-party dependencies).
"""

from __future__ import annotations

import hashlib
import json
import math
import re
import socket
import statistics
import subprocess
import threading
import time
from collections import defaultdict
from pathlib import Path
from typing import Any, Iterable, Iterator, Sequence


# ---------------------------------------------------------------------------
# Statistics
# ---------------------------------------------------------------------------


def fmt_opt(value: Any, digits: int = 2, signed: bool = False, default: str = "n/a") -> str:
    """Format an optional float with fixed decimals, falling back to ``default``."""
    if value is None:
        return default
    try:
        num = float(value)
    except (TypeError, ValueError):
        return default
    return f"{num:+.{digits}f}" if signed else f"{num:.{digits}f}"


def quantile(sorted_vals: Sequence[float], p: float) -> float:
    """Linear-interpolated quantile (R-7 / numpy default).

    ``p`` may be specified as a percentile in ``[0, 100]`` or, when ``p <= 1``,
    as a fraction in ``[0, 1]`` (``0.5`` == ``50`` == median).
    """
    if not sorted_vals:
        return 0.0
    if p <= 1.0:
        p *= 100.0
    p = max(0.0, min(100.0, float(p)))
    n = len(sorted_vals)
    if n == 1:
        return float(sorted_vals[0])
    h = (n - 1) * p / 100.0
    lo = int(math.floor(h))
    hi = int(math.ceil(h))
    if lo == hi:
        return float(sorted_vals[lo])
    frac = h - lo
    return float(sorted_vals[lo]) + (float(sorted_vals[hi]) - float(sorted_vals[lo])) * frac


def latency_stats(values: Iterable[float]) -> dict[str, Any]:
    """Compute descriptive latency statistics.

    All returned floats are unrounded. ``cv`` is the coefficient of variation
    in percent (``stddev / mean * 100``).
    """
    vals = sorted(float(v) for v in values)
    n = len(vals)
    if n == 0:
        return {
            "count": 0,
            "min": 0.0,
            "mean": 0.0,
            "median": 0.0,
            "p50": 0.0,
            "q25": 0.0,
            "q75": 0.0,
            "iqr": 0.0,
            "mad": 0.0,
            "stddev": 0.0,
            "cv": 0.0,
            "p90": 0.0,
            "p95": 0.0,
            "p99": 0.0,
            "max": 0.0,
        }

    mean = statistics.fmean(vals)
    med = quantile(vals, 50.0)
    q25 = quantile(vals, 25.0)
    q75 = quantile(vals, 75.0)
    mad = statistics.median([abs(v - med) for v in vals])
    stddev = statistics.stdev(vals) if n > 1 else 0.0
    cv = (stddev / mean * 100.0) if mean > 0 else 0.0
    return {
        "count": n,
        "min": vals[0],
        "mean": mean,
        "median": med,
        "p50": med,
        "q25": q25,
        "q75": q75,
        "iqr": q75 - q25,
        "mad": mad,
        "stddev": stddev,
        "cv": cv,
        "p90": quantile(vals, 90.0),
        "p95": quantile(vals, 95.0),
        "p99": quantile(vals, 99.0),
        "max": vals[-1],
    }


# The same definition, field names and random generator as
# `brouter_server::bench_stats::compare_latencies`; bench_verdict_vectors.json is tested on both.
BOOTSTRAP_RESAMPLES = 2000
DEFAULT_THRESHOLD_PCT = 5.0
_EPS = 1e-9


def _splitmix64(seed: int) -> Iterator[int]:
    mask = (1 << 64) - 1
    while True:
        seed = (seed + 0x9E3779B97F4A7C15) & mask
        z = ((seed ^ (seed >> 30)) * 0xBF58476D1CE4E5B9) & mask
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & mask
        yield z ^ (z >> 31)


def _metric_verdict(change: float, low: float, high: float, threshold: float) -> str:
    if low > 0.0 and change >= threshold - _EPS:
        return "slower"
    if high < 0.0 and change <= -threshold + _EPS:
        return "faster"
    return "inconclusive" if high - low > threshold + _EPS else "same"


def compare_latencies(
    pairs: Iterable[tuple[float, float]],
    threshold_pct: float = DEFAULT_THRESHOLD_PCT,
    seed: int = 42,
) -> dict[str, Any]:
    """Compare ``(baseline_ms, candidate_ms)`` pairs, one per route (median of its trials).

    Reports the change of the total time and of the geometric mean of the per-route ratios,
    each with a 95 % bootstrap interval over routes. Positive means the candidate is slower.
    """
    kept = [(float(b), float(c)) for b, c in pairs if b > 0 and c > 0 and math.isfinite(b + c)]
    n = len(kept)
    out: dict[str, Any] = {"n_pairs": n, "verdict": "inconclusive"}
    for key in ("baseline_median_ms", "candidate_median_ms"):
        out[key] = None
    for name in ("total", "geomean"):
        for key in ("change_pct", "ci_low_pct", "ci_high_pct"):
            out[f"{name}_{key}"] = None
    if not kept:
        return out
    out["baseline_median_ms"] = statistics.median(b for b, _ in kept)
    out["candidate_median_ms"] = statistics.median(c for _, c in kept)
    logs = [math.log(c / b) for b, c in kept]

    def changes(indices: Sequence[int]) -> tuple[float, float]:
        total = sum(kept[i][1] for i in indices) / sum(kept[i][0] for i in indices)
        geomean = math.exp(sum(logs[i] for i in indices) / len(indices))
        return (total - 1.0) * 100.0, (geomean - 1.0) * 100.0

    rng = _splitmix64(seed)
    boot = [changes([next(rng) % n for _ in range(n)]) for _ in range(BOOTSTRAP_RESAMPLES)]
    verdicts = []
    for name, change, samples in zip(("total", "geomean"), changes(range(n)), zip(*boot)):
        ordered = sorted(samples)
        low, high = quantile(ordered, 0.025), quantile(ordered, 0.975)
        out.update({f"{name}_change_pct": change, f"{name}_ci_low_pct": low, f"{name}_ci_high_pct": high})
        verdicts.append(_metric_verdict(change, low, high, abs(threshold_pct)))
    if n > 1:  # one route says nothing about the others
        out["verdict"] = next(v for v in ("slower", "faster", "inconclusive", "same") if v in verdicts)
    return out


def format_comparison(stats: dict[str, Any]) -> str:
    def part(name: str) -> str:
        return (
            f"{_fmt_pct(stats.get(f'{name}_change_pct'))} (95% CI "
            f"{_fmt_pct(stats.get(f'{name}_ci_low_pct'))} to {_fmt_pct(stats.get(f'{name}_ci_high_pct'))})"
        )

    return (
        f"{stats.get('verdict', 'inconclusive')}: total time {part('total')}, "
        f"geometric mean {part('geomean')}, {stats.get('n_pairs', 0)} routes"
    )


# ---------------------------------------------------------------------------
# Deterministic selection & presets
# ---------------------------------------------------------------------------


def _sha_key(seed: int | str, index: int, item: Any = None) -> str:
    material = f"{seed}:{index}".encode("utf-8")
    if item is not None:
        try:
            material += b":" + json.dumps(item, sort_keys=True, separators=(",", ":")).encode("utf-8")
        except (TypeError, ValueError):
            material += b":" + repr(item).encode("utf-8")
    return hashlib.sha256(material).hexdigest()


def deterministic_shuffle(items: Iterable[Any], seed: int | str) -> list[Any]:
    """Deterministic SHA-256-keyed shuffle (independent of PYTHONHASHSEED)."""
    arr = list(items)
    keyed = [(_sha_key(seed, i), i, item) for i, item in enumerate(arr)]
    keyed.sort(key=lambda t: (t[0], t[1]))
    return [t[2] for t in keyed]


def _derived_seed(seed: int | str, label: str) -> str:
    return hashlib.sha256(f"{seed}:{label}".encode("utf-8")).hexdigest()


def stratified_sample(cases: Sequence[dict[str, Any]], count: int, seed: int = 42) -> list[dict[str, Any]]:
    """Deterministic SHA-256 round-robin stratified sampling by (category, profile).

    Small sample sizes cover every stratum before taking a second route from any
    stratum. If ``count`` exceeds the input size, all cases are returned.
    """
    if count <= 0:
        return []
    if count >= len(cases):
        return list(cases)
    strata: dict[tuple[str, str], list[dict[str, Any]]] = defaultdict(list)
    for c in cases:
        strata[(str(c.get("category", "")), str(c.get("profile", "")))].append(c)
    strata_order = deterministic_shuffle(sorted(strata.keys()), seed)
    queues: dict[tuple[str, str], list[dict[str, Any]]] = {
        s: deterministic_shuffle(strata[s], _derived_seed(seed, f"stratum:{s[0]}:{s[1]}"))
        for s in strata_order
    }
    selected: list[dict[str, Any]] = []
    while len(selected) < count:
        progressed = False
        for s in strata_order:
            q = queues[s]
            if q:
                selected.append(q.pop(0))
                progressed = True
                if len(selected) >= count:
                    break
        if not progressed:
            break
    return selected


def list_presets(suite_data: dict[str, Any]) -> dict[str, dict[str, Any]]:
    """Return a name -> metadata mapping of the presets stored in the suite."""
    out: dict[str, dict[str, Any]] = {}
    for name, cfg in sorted((suite_data.get("presets") or {}).items()):
        meta = {"description": cfg.get("description", ""), "count": cfg.get("count"), "alias": None}
        out[name] = meta
        for alias in cfg.get("aliases", []):
            out[alias] = {**meta, "alias": name}
    return out


def resolve_preset(suite_data: dict[str, Any], preset_name: str) -> list[dict[str, Any]]:
    """Return the route cases of a preset stored in the suite (by name or alias)."""
    routes: list[dict[str, Any]] = list(suite_data.get("routes", []))
    presets = suite_data.get("presets") or {}
    for name, cfg in presets.items():
        if preset_name == name or preset_name in cfg.get("aliases", []):
            if cfg.get("all"):
                return routes
            by_id = {str(r.get("id")): r for r in routes}
            return [by_id[i] for i in cfg.get("route_ids", []) if i in by_id]
    raise ValueError(f"Unknown preset {preset_name!r}. Available: {', '.join(sorted(presets))}")


# ---------------------------------------------------------------------------
# Hashing & Server-Timing
# ---------------------------------------------------------------------------


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


_DECIMALS_GEOM = 5


def _round_coord_pair(coord: Any) -> list[float] | None:
    if not isinstance(coord, (list, tuple)) or len(coord) < 2:
        return None
    try:
        lon = float(coord[0])
        lat = float(coord[1])
    except (TypeError, ValueError):
        return None
    if not (math.isfinite(lon) and math.isfinite(lat)):
        return None
    return [round(lon, _DECIMALS_GEOM), round(lat, _DECIMALS_GEOM)]


def canonical_geometry_sha256(geojson_obj: Any) -> str | None:
    """Return a SHA-256 of rounded ``[lon, lat]`` geometry coordinates.

    Handles ``FeatureCollection``/``Feature``/``GeometryCollection`` wrappers and
    ``LineString``, ``MultiLineString``, ``Point`` and ``MultiPoint`` geometries.
    Returns ``None`` when no valid coordinates are present.
    """
    geometries: list[dict[str, Any]] = []

    def visit(obj: Any) -> None:
        if isinstance(obj, list):
            for item in obj:
                visit(item)
            return
        if not isinstance(obj, dict):
            return
        gtype = obj.get("type")
        if gtype == "FeatureCollection":
            for feat in obj.get("features") or []:
                visit(feat)
        elif gtype == "Feature":
            visit(obj.get("geometry"))
        elif gtype == "GeometryCollection":
            for geom in obj.get("geometries") or []:
                visit(geom)
        elif gtype in ("LineString", "MultiPoint"):
            coords = obj.get("coordinates") or []
            rounded = [c for c in (_round_coord_pair(p) for p in coords) if c is not None]
            if rounded:
                geometries.append({"type": gtype, "coordinates": rounded})
        elif gtype == "MultiLineString":
            lines: list[list[list[float]]] = []
            for line in obj.get("coordinates") or []:
                rounded = [c for c in (_round_coord_pair(p) for p in line) if c is not None]
                if rounded:
                    lines.append(rounded)
            if lines:
                geometries.append({"type": gtype, "coordinates": lines})
        elif gtype == "Point":
            pair = _round_coord_pair(obj.get("coordinates"))
            if pair is not None:
                geometries.append({"type": gtype, "coordinates": pair})

    visit(geojson_obj)
    if not geometries:
        return None
    payload = json.dumps(geometries, separators=(",", ":"), sort_keys=True).encode("utf-8")
    return sha256_bytes(payload)


_SERVER_TIMING_TOKEN = re.compile(r"^\s*([^;=,\s]+)\s*(?:;(.*))?$")


def parse_server_timing(header_value: str) -> dict[str, float]:
    """Parse RFC 8673 ``Server-Timing`` headers into ``{metric_name: ms}``.

    Example: ``parse;dur=0.12, queue;dur=0.01, route;dur=4.32``.
    Only metrics carrying a numeric ``dur`` parameter are returned.
    """
    out: dict[str, float] = {}
    if not header_value:
        return out
    for line in re.split(r"[\r\n]+", header_value):
        # Split on commas not inside quoted descriptions.
        parts: list[str] = []
        buf: list[str] = []
        in_quote = False
        for ch in line:
            if ch == '"':
                in_quote = not in_quote
                buf.append(ch)
            elif ch == "," and not in_quote:
                parts.append("".join(buf))
                buf = []
            else:
                buf.append(ch)
        if buf:
            parts.append("".join(buf))
        for part in parts:
            m = _SERVER_TIMING_TOKEN.match(part)
            if not m:
                continue
            name = m.group(1).strip().lower()
            params = m.group(2) or ""
            dur: float | None = None
            for seg in params.split(";"):
                k, sep, v = seg.partition("=")
                if sep and k.strip().lower() == "dur":
                    try:
                        dur = float(v.strip().strip('"'))
                    except ValueError:
                        dur = None
            if dur is not None and name:
                out[name] = dur
    return out


def allocate_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


_ROUTE_CACHE_OFF_CACHE: dict[tuple[str, int, int, int], list[str]] = {}


def route_cache_off_args(bin_path: Path | str) -> list[str]:
    """``serve`` arguments that stop benchmarks from timing lookups of finished routes.

    Older binaries without the flag get nothing. Results are cached per binary path
    and file metadata (inode, mtime_ns, size) so repeated restarts avoid spawning
    ``--help`` while rebuilt/replaced binaries invalidate the entry automatically.
    """
    path = Path(bin_path)
    cache_key: tuple[str, int, int, int] | None = None
    try:
        st = path.stat()
        cache_key = (str(path.resolve()), st.st_ino, st.st_mtime_ns, st.st_size)
        cached = _ROUTE_CACHE_OFF_CACHE.get(cache_key)
        if cached is not None:
            return list(cached)
    except OSError:
        return []
    try:
        proc = subprocess.run(
            [str(path), "serve", "--help"], capture_output=True, text=True, timeout=30
        )
    except (OSError, subprocess.TimeoutExpired):
        return []
    args = ["--route-cache-mb", "0"] if "--route-cache-mb" in (proc.stdout or "") else []
    if cache_key is not None:
        _ROUTE_CACHE_OFF_CACHE[cache_key] = list(args)
    return list(args)


# ---------------------------------------------------------------------------
# Process / container memory sampling
# ---------------------------------------------------------------------------


def _read_proc_status_memory(pid: int) -> tuple[float, float] | None:
    status_path = Path(f"/proc/{pid}/status")
    try:
        text = status_path.read_text(encoding="utf-8")
    except OSError:
        return None
    rss_kb: int | None = None
    hwm_kb: int | None = None
    for line in text.splitlines():
        if line.startswith("VmRSS:"):
            try:
                rss_kb = int(line.split()[1])
            except (IndexError, ValueError):
                pass
        elif line.startswith("VmHWM:"):
            try:
                hwm_kb = int(line.split()[1])
            except (IndexError, ValueError):
                pass
    if rss_kb is None and hwm_kb is None:
        return None
    if rss_kb is None:
        rss_kb = hwm_kb or 0
    if hwm_kb is None:
        hwm_kb = rss_kb
    return rss_kb / 1024.0, hwm_kb / 1024.0


def read_proc_rss_mb(pid: int) -> dict[str, float]:
    """Read current RSS and peak RSS (VmHWM) in MiB from /proc/<pid>/status."""
    sample = _read_proc_status_memory(pid)
    if sample is None:
        return {"rss_mb": 0.0, "hwm_mb": 0.0}
    return {"rss_mb": round(sample[0], 2), "hwm_mb": round(sample[1], 2)}


class ProcessMemorySampler:
    """Background daemon thread polling ``/proc/<pid>/status`` for RSS / VmHWM."""

    def __init__(self, pid: int, interval_s: float = 0.05) -> None:
        self.pid = int(pid)
        self.interval_s = max(0.005, float(interval_s))
        self._lock = threading.Lock()
        self._stop_event = threading.Event()
        self._samples: list[tuple[float, float, float]] = []  # (t, rss_mb, hwm_mb)
        self._idle_mb: float | None = None
        self._warm_mb: float | None = None
        self._steady_start = 0
        self._platform_available = Path(f"/proc/{self.pid}/status").is_file()
        self._thread = threading.Thread(
            target=self._run, name=f"mem-sampler-{self.pid}", daemon=True
        )
        self._thread.start()

    def _sample_once(self) -> tuple[float, float] | None:
        sample = _read_proc_status_memory(self.pid)
        if sample is None:
            self._platform_available = False
            return None
        with self._lock:
            self._samples.append((time.perf_counter(), sample[0], sample[1]))
            if len(self._samples) > 200_000:
                del self._samples[: len(self._samples) - 200_000]
        return sample

    def _run(self) -> None:
        while not self._stop_event.wait(self.interval_s):
            self._sample_once()

    def mark_idle(self) -> float | None:
        sample = self._sample_once()
        with self._lock:
            if sample is not None:
                self._idle_mb = sample[0]
            elif self._samples:
                self._idle_mb = self._samples[-1][1]
            return self._idle_mb

    def mark_warm(self) -> float | None:
        sample = self._sample_once()
        with self._lock:
            if sample is not None:
                self._warm_mb = sample[0]
            elif self._samples:
                self._warm_mb = self._samples[-1][1]
            self._steady_start = len(self._samples)
            return self._warm_mb

    def stop(self) -> dict[str, Any]:
        self._stop_event.set()
        if self._thread.is_alive():
            self._thread.join(timeout=max(1.0, self.interval_s * 10))
        self._sample_once()
        with self._lock:
            samples = list(self._samples)
            idle = self._idle_mb
            warm = self._warm_mb
            steady_start = self._steady_start
        if not self._platform_available or not samples:
            return {
                "idle_mb": None,
                "warm_mb": None,
                "steady_median_mb": None,
                "peak_mb": None,
                "hwm_mb": None,
                "samples": 0,
            }
        rss_vals = [s[1] for s in samples]
        hwm_vals = [s[2] for s in samples]
        steady_vals = [s[1] for s in samples[steady_start:]] or rss_vals
        if idle is None:
            idle = rss_vals[0]
        if warm is None:
            warm = steady_vals[0]
        return {
            "idle_mb": round(idle, 2),
            "warm_mb": round(warm, 2),
            "steady_median_mb": round(statistics.median(steady_vals), 2),
            "peak_mb": round(max(rss_vals), 2),
            "hwm_mb": round(max(hwm_vals), 2),
            "samples": len(samples),
        }


def aggregate_memory_stats(snapshots: Sequence[dict[str, Any] | None]) -> dict[str, Any]:
    """Aggregate memory stats dicts across multiple server restarts (e.g. ``cold-process``)."""
    valid = [
        s for s in snapshots if isinstance(s, dict) and int(s.get("samples", 0) or 0) > 0
    ]
    if not valid:
        return {
            "idle_mb": None,
            "warm_mb": None,
            "steady_median_mb": None,
            "peak_mb": None,
            "hwm_mb": None,
            "samples": 0,
        }

    def _vals(key: str) -> list[float]:
        out: list[float] = []
        for s in valid:
            v = s.get(key)
            if isinstance(v, (int, float)) and math.isfinite(float(v)):
                out.append(float(v))
        return out

    idles = _vals("idle_mb")
    warms = _vals("warm_mb")
    steadies = _vals("steady_median_mb")
    peaks = _vals("peak_mb")
    hwms = _vals("hwm_mb")
    return {
        "idle_mb": round(statistics.median(idles), 2) if idles else None,
        "warm_mb": round(statistics.median(warms), 2) if warms else None,
        "steady_median_mb": round(statistics.median(steadies), 2) if steadies else None,
        "peak_mb": round(max(peaks), 2) if peaks else None,
        "hwm_mb": round(max(hwms), 2) if hwms else None,
        "samples": sum(int(s.get("samples", 0) or 0) for s in valid),
    }


def read_docker_cgroup_memory_mb(container_name: str) -> dict[str, Any]:
    """Best-effort memory usage of a Docker container via cgroup or ``docker stats``."""
    out: dict[str, Any] = {"rss_mb": None, "hwm_mb": None}
    cid = ""
    pid = 0
    try:
        info = subprocess.check_output(
            ["docker", "inspect", "-f", "{{.Id}} {{.State.Pid}}", container_name],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=5.0,
        ).strip().split()
        if info:
            cid = info[0]
            if len(info) > 1:
                pid = int(info[1])
    except Exception:
        pass

    if cid:
        v2_current = [
            Path(f"/sys/fs/cgroup/system.slice/docker-{cid}.scope/memory.current"),
            Path(f"/sys/fs/cgroup/docker/{cid}/memory.current"),
            Path(f"/sys/fs/cgroup/{cid}/memory.current"),
        ]
        v2_peak = [
            Path(f"/sys/fs/cgroup/system.slice/docker-{cid}.scope/memory.peak"),
            Path(f"/sys/fs/cgroup/docker/{cid}/memory.peak"),
            Path(f"/sys/fs/cgroup/{cid}/memory.peak"),
        ]
        v1_usage = [Path(f"/sys/fs/cgroup/memory/docker/{cid}/memory.usage_in_bytes")]
        v1_peak = [Path(f"/sys/fs/cgroup/memory/docker/{cid}/memory.max_usage_in_bytes")]
        for p in v2_current + v1_usage:
            try:
                if p.is_file():
                    out["rss_mb"] = round(int(p.read_text().strip()) / (1024.0 * 1024.0), 2)
                    break
            except (OSError, ValueError):
                pass
        for p in v2_peak + v1_peak:
            try:
                if p.is_file():
                    out["hwm_mb"] = round(int(p.read_text().strip()) / (1024.0 * 1024.0), 2)
                    break
            except (OSError, ValueError):
                pass

    if out["rss_mb"] is None and pid > 0:
        sample = _read_proc_status_memory(pid)
        if sample is not None:
            out["rss_mb"] = round(sample[0], 2)
            out["hwm_mb"] = round(sample[1], 2) if out["hwm_mb"] is None else out["hwm_mb"]

    if out["rss_mb"] is None:
        try:
            raw = subprocess.check_output(
                ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", container_name],
                text=True,
                stderr=subprocess.DEVNULL,
                timeout=5.0,
            ).strip()
            part = raw.split("/")[0].strip()
            if part.endswith("GiB"):
                out["rss_mb"] = round(float(part[:-3]) * 1024.0, 2)
            elif part.endswith("MiB"):
                out["rss_mb"] = round(float(part[:-3]), 2)
            elif part.endswith("KiB"):
                out["rss_mb"] = round(float(part[:-3]) / 1024.0, 2)
            elif part.endswith("B"):
                out["rss_mb"] = round(float(part[:-1]) / (1024.0 * 1024.0), 2)
        except Exception:
            pass
    if out["hwm_mb"] is None:
        out["hwm_mb"] = out["rss_mb"]
    return out


# ---------------------------------------------------------------------------
# Aggregation, report comparison & Markdown rendering
# ---------------------------------------------------------------------------


def distance_bucket(distance_m: float) -> str:
    if distance_m <= 0:
        return "unknown"
    if distance_m < 1000:
        return "<1km"
    if distance_m < 5000:
        return "1-5km"
    if distance_m < 25000:
        return "5-25km"
    if distance_m < 100000:
        return "25-100km"
    return "100km+"


DISTANCE_BUCKET_ORDER = ["<1km", "1-5km", "5-25km", "25-100km", "100km+", "unknown"]


def summarize_latencies(rows: Sequence[dict[str, Any]]) -> dict[str, Any]:
    """Summarize route result rows (keeps legacy v1 keys + v2 statistics)."""
    lats = [float(r.get("latency_ms", 0.0)) for r in rows]
    st = latency_stats(lats)
    passed = sum(1 for r in rows if r.get("ok"))
    dist_km = (
        sum(float(r.get("distance_m", 0)) for r in rows if r.get("ok") and float(r.get("distance_m", 0)) > 0)
        / 1000.0
    )
    return {
        "count": len(rows),
        "passed": passed,
        "failed": len(rows) - passed,
        # legacy v1 keys
        "min_ms": st["min"],
        "mean_ms": st["mean"],
        "p50_ms": st["p50"],
        "p90_ms": st["p90"],
        "p95_ms": st["p95"],
        "p99_ms": st["p99"],
        "max_ms": st["max"],
        "total_distance_km": round(dist_km, 1),
        # v2 keys
        "median_ms": st["median"],
        "q25_ms": st["q25"],
        "q75_ms": st["q75"],
        "iqr_ms": st["iqr"],
        "mad_ms": st["mad"],
        "stddev_ms": st["stddev"],
        "cv_pct": st["cv"],
        "latency_stats": st,
    }


def summarize_by_distance_bucket(rows: Sequence[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    grouped: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in rows:
        dist = float(r.get("distance_m", 0) or 0)
        if not dist and r.get("beeline_m"):
            dist = float(r.get("beeline_m", 0) or 0)
        grouped[distance_bucket(dist)].append(r)
    out: dict[str, dict[str, Any]] = {}
    for key in DISTANCE_BUCKET_ORDER:
        if key in grouped:
            out[key] = summarize_latencies(grouped[key])
    return out


def effective_sample_size(weights: Sequence[float]) -> float:
    """Compute Kish's effective sample size ``(sum w_i)^2 / sum(w_i^2)`` for positive weights."""
    pos = [float(w) for w in weights if w > 0 and math.isfinite(w)]
    if not pos:
        return 0.0
    total = sum(pos)
    sq_total = sum(w * w for w in pos)
    if sq_total <= 0.0:
        return 0.0
    return (total * total) / sq_total


def compare_paired_trials(
    route_trial_pairs: dict[str, Sequence[tuple[float, float]]],
    threshold_pct: float = DEFAULT_THRESHOLD_PCT,
    seed: int = 42,
) -> dict[str, Any] | None:
    """Two-level hierarchical bootstrap (Kalibera & Jones) over matched ``(route, trial)`` pairs.

    Each route keeps its matched ``(baseline_ms, candidate_ms)`` trial pairs together during
    resampling so shared per-trial thermal/CPU drift cancels inside every ratio.
    Returns ``None`` when no route has at least two matched trials.
    """
    cleaned: list[list[tuple[float, float, float]]] = []
    for rid in sorted(route_trial_pairs.keys()):
        pairs = [
            (float(b), float(c), math.log(float(c) / float(b)))
            for b, c in route_trial_pairs[rid]
            if b > 0 and c > 0 and math.isfinite(b + c)
        ]
        if pairs:
            cleaned.append(pairs)
    if not cleaned:
        return None
    trial_counts = [len(p) for p in cleaned]
    if max(trial_counts) < 2:
        return None

    n_routes = len(cleaned)
    n_trial_pairs = sum(trial_counts)

    route_base_means = [sum(p[0] for p in r) / len(r) for r in cleaned]
    route_cand_means = [sum(p[1] for p in r) / len(r) for r in cleaned]
    route_log_means = [sum(p[2] for p in r) / len(r) for r in cleaned]

    point_total = (sum(route_cand_means) / sum(route_base_means) - 1.0) * 100.0
    point_geomean = (math.exp(sum(route_log_means) / n_routes) - 1.0) * 100.0

    rng = _splitmix64(seed)
    boot_total: list[float] = []
    boot_geomean: list[float] = []
    for _ in range(BOOTSTRAP_RESAMPLES):
        sum_b = 0.0
        sum_c = 0.0
        sum_l = 0.0
        for _ in range(n_routes):
            r = cleaned[next(rng) % n_routes]
            m = len(r)
            rb = 0.0
            rc = 0.0
            rl = 0.0
            for _ in range(m):
                pb, pc, pl = r[next(rng) % m]
                rb += pb
                rc += pc
                rl += pl
            sum_b += rb / m
            sum_c += rc / m
            sum_l += rl / m
        boot_total.append((sum_c / sum_b - 1.0) * 100.0)
        boot_geomean.append((math.exp(sum_l / n_routes) - 1.0) * 100.0)

    out: dict[str, Any] = {
        "n_routes": n_routes,
        "n_trial_pairs": n_trial_pairs,
        "min_trials_per_route": min(trial_counts),
        "max_trials_per_route": max(trial_counts),
        "effective_sample_size": effective_sample_size(route_base_means),
        "verdict": "inconclusive",
    }
    verdicts: list[str] = []
    for name, change, samples in (
        ("total", point_total, boot_total),
        ("geomean", point_geomean, boot_geomean),
    ):
        ordered = sorted(samples)
        low, high = quantile(ordered, 0.025), quantile(ordered, 0.975)
        out[f"{name}_change_pct"] = change
        out[f"{name}_ci_low_pct"] = low
        out[f"{name}_ci_high_pct"] = high
        verdicts.append(_metric_verdict(change, low, high, abs(threshold_pct)))
    if n_routes > 1:
        out["verdict"] = next(v for v in ("slower", "faster", "inconclusive", "same") if v in verdicts)
    return out


def aggregate_by_route_id(results: Sequence[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    """Aggregate multi-trial records per route ID (median OK latency + pass rate).

    Failed trials are excluded from ``latency_ms`` aggregation whenever at least one
    trial succeeded, so request-error ``0.0 ms`` rows do not skew latency medians.
    Repeated OK trials are also checked for output non-determinism across
    ``distance_m``, ``cost``, and ``geometry_sha256``.
    """
    grouped: dict[str, list[dict[str, Any]]] = defaultdict(list)
    order: list[str] = []
    for r in results:
        rid = str(r.get("id"))
        if rid not in grouped:
            order.append(rid)
        grouped[rid].append(r)

    aggregated: dict[str, dict[str, Any]] = {}
    for rid in order:
        rows = grouped[rid]
        ok_rows = [r for r in rows if r.get("ok")]
        # Exclude failed trials from latency aggregation whenever at least one OK trial exists.
        lat_rows = ok_rows if ok_rows else rows
        lats = [float(r.get("latency_ms", 0.0)) for r in lat_rows]
        first = ok_rows[0] if ok_rows else rows[0]

        nondet_fields: list[str] = []
        nondet_trials = 0
        if len(ok_rows) > 1:
            for field in ("distance_m", "cost", "geometry_sha256"):
                vals = [r.get(field) for r in ok_rows if field in r and r.get(field) is not None]
                if len(vals) > 1 and len(set(vals)) > 1:
                    nondet_fields.append(field)
            if nondet_fields:
                ref = {f: ok_rows[0].get(f) for f in nondet_fields}
                nondet_trials = sum(
                    1
                    for r in ok_rows[1:]
                    if any(r.get(f) is not None and r.get(f) != ref[f] for f in nondet_fields)
                )
                if nondet_trials == 0:
                    nondet_trials = 1

        rec = dict(first)
        rec["id"] = rid
        rec["latency_ms"] = statistics.median(lats)
        rec["ok"] = len(ok_rows) == len(rows)
        rec["error"] = (
            None
            if rec["ok"]
            else next((r.get("error") for r in rows if not r.get("ok")), first.get("error"))
        )
        rec["trial_count"] = len(rows)
        rec["trials"] = len(rows)
        rec["passed_trials"] = len(ok_rows)
        rec["pass_rate"] = len(ok_rows) / len(rows) if rows else 0.0
        rec["trial_latencies_ms"] = lats
        rec["latency_stats"] = latency_stats(lats)
        rec["nondeterministic"] = bool(nondet_fields)
        rec["nondeterministic_fields"] = nondet_fields
        rec["nondeterministic_trials"] = nondet_trials
        aggregated[rid] = rec
    return aggregated


def _trial_latency_map(results: Sequence[dict[str, Any]]) -> dict[tuple[str, int], float]:
    """Map ``(route_id, trial)`` -> median OK positive latency in ms."""
    buckets: dict[tuple[str, int], list[float]] = defaultdict(list)
    for r in results:
        if not r.get("ok"):
            continue
        try:
            lat = float(r.get("latency_ms", 0.0))
        except (TypeError, ValueError):
            continue
        if lat <= 0 or not math.isfinite(lat):
            continue
        try:
            trial = int(r.get("trial", 0) or 0)
        except (TypeError, ValueError):
            trial = 0
        buckets[(str(r.get("id")), trial)].append(lat)
    return {k: statistics.median(v) for k, v in buckets.items()}


def compare_reports(
    baseline: dict[str, Any],
    candidate: dict[str, Any],
    regression_threshold_pct: float = DEFAULT_THRESHOLD_PCT,
    exact_parity: bool = False,
    seed: int = 42,
) -> dict[str, Any]:
    """Compare paired routes between two route-suite reports (v1 or v2)."""
    base_results = baseline.get("results", []) or []
    cand_results = candidate.get("results", []) or []
    base_map = aggregate_by_route_id(base_results)
    cand_map = aggregate_by_route_id(cand_results)
    base_ids = set(base_map.keys())
    cand_ids = set(cand_map.keys())
    missing_ids = sorted(base_ids - cand_ids)
    extra_ids = sorted(cand_ids - base_ids)
    common_ids = sorted(base_ids & cand_ids)

    base_hash_disabled = baseline.get("hash_output") is False
    cand_hash_disabled = candidate.get("hash_output") is False
    if "hash_output" not in baseline or "hash_output" not in candidate:
        base_ok_rows = [r for r in base_map.values() if r.get("ok")]
        cand_ok_rows = [r for r in cand_map.values() if r.get("ok")]
        if "hash_output" not in baseline and base_ok_rows and all(r.get("geometry_sha256") is None for r in base_ok_rows):
            base_hash_disabled = True
        if "hash_output" not in candidate and cand_ok_rows and all(r.get("geometry_sha256") is None for r in cand_ok_rows):
            cand_hash_disabled = True
    hash_comparison_skipped = bool((base_hash_disabled or cand_hash_disabled) and not exact_parity)

    status_regressions: list[dict[str, Any]] = []
    status_fixes: list[dict[str, Any]] = []
    parity_diffs: list[dict[str, Any]] = []
    route_pairs: list[dict[str, Any]] = []
    latency_pairs: list[tuple[float, float]] = []
    nondeterministic_routes: list[str] = []

    int_fields = ["distance_m", "ascend_m", "plain_ascend_m", "cost", "voice_hints", "track_points"]
    float_fields = ["time_s", "energy_j"]

    for rid in common_ids:
        b = base_map[rid]
        c = cand_map[rid]
        if b.get("nondeterministic") or c.get("nondeterministic"):
            nondeterministic_routes.append(rid)
        b_ok = bool(b.get("ok"))
        c_ok = bool(c.get("ok"))
        meta = {
            "id": rid,
            "category": c.get("category", b.get("category", "")),
            "profile": c.get("profile", b.get("profile", "")),
        }
        if b_ok and not c_ok:
            status_regressions.append({**meta, "error": c.get("error"), "baseline_ok": b_ok, "candidate_ok": c_ok})
        if not b_ok and c_ok:
            status_fixes.append({**meta, "error": b.get("error"), "baseline_ok": b_ok, "candidate_ok": c_ok})
        if b_ok != c_ok:
            parity_diffs.append({**meta, "field": "ok", "baseline": b_ok, "candidate": c_ok})

        if b_ok and c_ok:
            for field in int_fields:
                if field not in b or field not in c:
                    continue
                if b.get(field) != c.get(field):
                    parity_diffs.append(
                        {**meta, "field": field, "baseline": b.get(field), "candidate": c.get(field)}
                    )
            for field in float_fields:
                if field not in b or field not in c:
                    continue
                try:
                    bv = float(b.get(field) or 0.0)
                    cv = float(c.get(field) or 0.0)
                except (TypeError, ValueError):
                    continue
                if not math.isclose(bv, cv, rel_tol=1e-9, abs_tol=1e-6):
                    parity_diffs.append(
                        {**meta, "field": field, "baseline": bv, "candidate": cv}
                    )
            if not hash_comparison_skipped:
                bv = b.get("geometry_sha256")
                cv = c.get("geometry_sha256")
                if (bv is not None or cv is not None) and bv != cv:
                    parity_diffs.append({**meta, "field": "geometry_sha256", "baseline": bv, "candidate": cv})
                if exact_parity:
                    bv = b.get("formatted_sha256")
                    cv = c.get("formatted_sha256")
                    if (bv is not None or cv is not None) and bv != cv:
                        parity_diffs.append(
                            {**meta, "field": "formatted_sha256", "baseline": bv, "candidate": cv}
                        )

            try:
                b_lat = float(b.get("latency_ms", 0.0))
                c_lat = float(c.get("latency_ms", 0.0))
            except (TypeError, ValueError):
                continue
            if b_lat > 0 and c_lat > 0:
                latency_pairs.append((b_lat, c_lat))
                pct = (c_lat / b_lat - 1.0) * 100.0
                route_pairs.append(
                    {
                        "id": rid,
                        "category": meta["category"],
                        "profile": meta["profile"],
                        "distance_m": c.get("distance_m", b.get("distance_m", 0)),
                        "baseline_ms": b_lat,
                        "candidate_ms": c_lat,
                        "delta_ms": c_lat - b_lat,
                        "pct_delta": pct,
                    }
                )

    overall = compare_latencies(latency_pairs, regression_threshold_pct, seed=seed)
    overall["effective_sample_size"] = effective_sample_size([b for b, _ in latency_pairs])

    # Paired per-trial AB/BA two-level bootstrap over matching (route_id, trial) OK rows.
    base_trial_map = _trial_latency_map(base_results)
    cand_trial_map = _trial_latency_map(cand_results)
    route_trial_pairs: dict[str, list[tuple[float, float]]] = defaultdict(list)
    ok_common = {rp["id"] for rp in route_pairs}
    for (rid, trial), b_lat in sorted(base_trial_map.items()):
        if rid not in ok_common:
            continue
        c_lat = cand_trial_map.get((rid, trial))
        if c_lat is not None:
            route_trial_pairs[rid].append((b_lat, c_lat))
    paired_trials = compare_paired_trials(
        route_trial_pairs, threshold_pct=regression_threshold_pct, seed=seed
    )

    def _compare_group_pairs(pairs: Sequence[tuple[float, float]]) -> dict[str, Any]:
        stat = compare_latencies(pairs, regression_threshold_pct, seed=seed)
        stat["effective_sample_size"] = effective_sample_size([b for b, _ in pairs])
        return stat

    def grouped_comparison(key: str) -> dict[str, Any]:
        groups: dict[str, list[tuple[float, float]]] = defaultdict(list)
        for rp in route_pairs:
            groups[str(rp.get(key, ""))].append((rp["baseline_ms"], rp["candidate_ms"]))
        return {
            name: _compare_group_pairs(pairs)
            for name, pairs in sorted(groups.items())
        }

    by_distance: dict[str, list[tuple[float, float]]] = defaultdict(list)
    for rp in route_pairs:
        by_distance[distance_bucket(float(rp.get("distance_m", 0) or 0))].append(
            (rp["baseline_ms"], rp["candidate_ms"])
        )
    by_distance_bucket = {
        name: _compare_group_pairs(by_distance[name])
        for name in DISTANCE_BUCKET_ORDER
        if name in by_distance
    }

    regressions = sorted(
        [rp for rp in route_pairs if rp["pct_delta"] > 0], key=lambda r: r["pct_delta"], reverse=True
    )
    improvements = sorted(
        [rp for rp in route_pairs if rp["pct_delta"] < 0], key=lambda r: r["pct_delta"]
    )

    parity_summary: dict[str, int] = defaultdict(int)
    for d in parity_diffs:
        parity_summary[str(d["field"])] += 1

    return {
        "baseline_label": baseline.get("label") or baseline.get("target") or "baseline",
        "candidate_label": candidate.get("label") or candidate.get("target") or "candidate",
        "regression_threshold_pct": regression_threshold_pct,
        "exact_parity": exact_parity,
        "seed": seed,
        "hash_comparison_skipped": hash_comparison_skipped,
        "nondeterministic_routes": nondeterministic_routes,
        "effective_sample_size": overall["effective_sample_size"],
        "counts": {
            "baseline_routes": len(base_ids),
            "candidate_routes": len(cand_ids),
            "paired_routes": len(common_ids),
            "paired_ok_routes": len(route_pairs),
        },
        "missing_ids": missing_ids,
        "extra_ids": extra_ids,
        "status_regressions": status_regressions,
        "status_fixes": status_fixes,
        "parity_diffs": parity_diffs,
        "parity_summary": dict(sorted(parity_summary.items())),
        "parity_total": len(parity_diffs),
        "overall": overall,
        "paired_trials": paired_trials,
        "by_category": grouped_comparison("category"),
        "by_profile": grouped_comparison("profile"),
        "by_distance_bucket": by_distance_bucket,
        "top_regressions": regressions[:10],
        "top_improvements": improvements[:10],
    }


VERDICT_BADGE = {
    "faster": "🟢 faster",
    "slower": "🔴 slower",
    "same": "⚪ same",
    "inconclusive": "⚠️ inconclusive",
}


def _fmt_ms(v: Any, digits: int = 2) -> str:
    if v is None:
        return "n/a"
    try:
        return f"{float(v):,.{digits}f} ms"
    except (TypeError, ValueError):
        return "n/a"


def _fmt_num(v: Any, digits: int = 2) -> str:
    if v is None:
        return "n/a"
    try:
        return f"{float(v):.{digits}f}"
    except (TypeError, ValueError):
        return "n/a"


def _fmt_pct(v: Any) -> str:
    if v is None:
        return "n/a"
    try:
        return f"{float(v):+.1f}%"
    except (TypeError, ValueError):
        return "n/a"


def _fmt_mem(v: Any) -> str:
    if v is None:
        return "n/a"
    try:
        return f"{float(v):.1f} MiB"
    except (TypeError, ValueError):
        return "n/a"


def _extract_memory(rep: dict[str, Any]) -> dict[str, Any]:
    mem = rep.get("server_memory_mb")
    if not isinstance(mem, dict):
        return {}
    return {
        "idle_mb": mem.get("idle_mb", mem.get("idle")),
        "warm_mb": mem.get("warm_mb", mem.get("warm")),
        "steady_median_mb": mem.get("steady_median_mb", mem.get("steady")),
        "peak_mb": mem.get("peak_mb", mem.get("peak", mem.get("rss_mb"))),
        "hwm_mb": mem.get("hwm_mb"),
    }


def render_markdown_report(
    report: dict[str, Any], comparison: dict[str, Any] | None = None
) -> str:
    """Render a crisp GitHub-Flavored Markdown benchmark report."""
    is_ab = report.get("mode") == "ab" and isinstance(report.get("candidate"), dict)
    candidate_rep: dict[str, Any] = report.get("candidate", report) if is_ab else report
    baseline_rep: dict[str, Any] | None = report.get("baseline") if is_ab else None
    if comparison is None:
        comparison = report.get("comparison") if isinstance(report.get("comparison"), dict) else None

    meta_source = report if is_ab else candidate_rep
    suite_name = meta_source.get("suite_name", candidate_rep.get("suite_name", "route-suite"))
    lines: list[str] = [f"# BRouter Route Suite Benchmark — `{suite_name}`", ""]

    # ---- Metadata ----
    lines.append("## Metadata")
    lines.append("")
    lines.append("| Field | Value |")
    lines.append("|---|---|")
    lines.append(f"| Suite | `{suite_name}` |")
    lines.append(f"| Schema version | {meta_source.get('schema_version', candidate_rep.get('schema_version', 1))} |")
    if is_ab:
        lines.append("| Mode | Head-to-head interleaved A/B |")
        lines.append(
            f"| Baseline | `{meta_source.get('baseline_label', 'baseline')}` |"
        )
        lines.append(
            f"| Candidate | `{meta_source.get('candidate_label', 'candidate')}` |"
        )
    else:
        lines.append("| Mode | Single target |")
        lines.append(f"| Target | `{candidate_rep.get('target', 'n/a')}` |")
    for key, label in (
        ("preset", "Preset"),
        ("timestamp", "Timestamp"),
        ("cache_mode", "Cache mode"),
        ("tile_cache_mb", "Tile cache budget (MiB)"),
        ("workers", "Client workers"),
        ("threads", "Server threads"),
        ("trials", "Trials"),
        ("warmup", "Warmup"),
        ("seed", "Seed"),
        ("wall_time_secs", "Wall time (s)"),
        ("routes_per_sec", "Throughput (req/s)"),
    ):
        val = meta_source.get(key, candidate_rep.get(key))
        if val is not None:
            lines.append(f"| {label} | {val} |")
    lines.append("")

    # ---- Headline summary ----
    overall = candidate_rep.get("overall", {}) or {}
    lines.append("## Headline Summary")
    lines.append("")
    lines.append("| Metric | Value |")
    lines.append("|---|---|")
    lines.append(
        f"| Passed / Failed | {overall.get('passed', 0)} / {overall.get('failed', 0)} "
        f"(of {overall.get('count', 0)}) |"
    )
    lines.append(
        f"| Latency p50 / p95 / p99 | {_fmt_ms(overall.get('p50_ms'))} / "
        f"{_fmt_ms(overall.get('p95_ms'))} / {_fmt_ms(overall.get('p99_ms'))} |"
    )
    lines.append(
        f"| Latency mean / min / max | {_fmt_ms(overall.get('mean_ms'))} / "
        f"{_fmt_ms(overall.get('min_ms'))} / {_fmt_ms(overall.get('max_ms'))} |"
    )
    iqr = overall.get("iqr_ms")
    if iqr is None and overall.get("q75_ms") is not None and overall.get("q25_ms") is not None:
        iqr = float(overall["q75_ms"]) - float(overall["q25_ms"])
    lines.append(
        f"| IQR / CV | {_fmt_ms(iqr)} / {_fmt_num(overall.get('cv_pct'), 1)}% |"
    )
    lines.append("")

    # ---- Comparison banner ----
    if comparison:
        ov = comparison.get("overall", {}) or {}
        badge = VERDICT_BADGE[ov.get("verdict", "inconclusive")]
        lines += [
            "## Comparison",
            "",
            f"**{badge}** over {ov.get('n_pairs', 0)} paired routes; median route "
            f"{_fmt_ms(ov.get('baseline_median_ms'))} → {_fmt_ms(ov.get('candidate_median_ms'))}",
            "",
            "| Metric | Change | 95% CI |",
            "|---|---|---|",
        ]
        n_pairs = int(ov.get("n_pairs", 0) or 0)
        ess = ov.get("effective_sample_size", comparison.get("effective_sample_size"))
        for name, label in (("total", "Total time"), ("geomean", "Geometric mean per route")):
            row_label = label
            if name == "total" and ess is not None and n_pairs > 0 and float(ess) < 0.5 * n_pairs:
                row_label = f"{label} (ESS {float(ess):.1f}/{n_pairs})"
            lines.append(
                f"| {row_label} | {_fmt_pct(ov.get(f'{name}_change_pct'))} | "
                f"[{_fmt_pct(ov.get(f'{name}_ci_low_pct'))}, {_fmt_pct(ov.get(f'{name}_ci_high_pct'))}] |"
            )
        pt = comparison.get("paired_trials")
        if isinstance(pt, dict):
            pt_badge = VERDICT_BADGE.get(pt.get("verdict", "inconclusive"), "⚠️ inconclusive")
            lines.append("")
            lines.append(
                f"Paired AB/BA trials ({pt.get('n_routes', 0)} routes, "
                f"{pt.get('n_trial_pairs', 0)} matched trial pairs): **{pt_badge}** — "
                f"total {_fmt_pct(pt.get('total_change_pct'))} "
                f"[{_fmt_pct(pt.get('total_ci_low_pct'))}, {_fmt_pct(pt.get('total_ci_high_pct'))}], "
                f"geomean {_fmt_pct(pt.get('geomean_change_pct'))} "
                f"[{_fmt_pct(pt.get('geomean_ci_low_pct'))}, {_fmt_pct(pt.get('geomean_ci_high_pct'))}]."
            )
        lines.append("")

    def group_table(title: str, key: str, group_key_name: str) -> None:
        groups = candidate_rep.get(key)
        if not groups:
            if comparison and comparison.get(key):
                groups = {}
                for name, cstat in comparison[key].items():
                    groups[name] = {
                        "passed": None,
                        "failed": None,
                        "count": cstat.get("n_pairs", 0),
                        "p50_ms": None,
                        "p95_ms": None,
                        "p99_ms": None,
                        "iqr_ms": None,
                        "mean_ms": None,
                    }
            else:
                return
        cmp_groups = (comparison or {}).get(key, {}) if comparison else {}
        lines.append(f"## {title}")
        lines.append("")
        if comparison:
            lines.append(
                f"| {group_key_name} | Pass/Fail | p50 | p95 | p99 | IQR | Mean | "
                f"Total Δ% | Total 95% CI | Geomean Δ% | Geomean 95% CI | Verdict |"
            )
            lines.append("|---|---|---|---|---|---|---|---|---|---|---|---|")
        else:
            lines.append(
                f"| {group_key_name} | Pass/Fail | p50 | p95 | p99 | IQR | Mean |"
            )
            lines.append("|---|---|---|---|---|---|---|")
        for name in sorted(groups.keys()):
            s = groups[name]
            cstat = cmp_groups.get(name, {}) if isinstance(cmp_groups, dict) else {}
            passed = s.get("passed")
            count = s.get("count", 0)
            fail = s.get("failed", (count - passed) if passed is not None else None)
            pass_fail = f"{passed}/{fail}" if passed is not None and fail is not None else "n/a"
            if s.get("p50_ms") is None:
                p50, p95, p99, mean = (
                    _fmt_ms(cstat.get("candidate_median_ms")),
                    "n/a",
                    "n/a",
                    "n/a",
                )
                iqr_s = "n/a"
            else:
                p50 = _fmt_ms(s.get("p50_ms"))
                p95 = _fmt_ms(s.get("p95_ms"))
                p99 = _fmt_ms(s.get("p99_ms"))
                mean = _fmt_ms(s.get("mean_ms"))
                group_iqr = s.get("iqr_ms")
                if group_iqr is None and s.get("q75_ms") is not None and s.get("q25_ms") is not None:
                    group_iqr = float(s["q75_ms"]) - float(s["q25_ms"])
                iqr_s = _fmt_ms(group_iqr)
            if comparison:
                if cstat:
                    t_delta = _fmt_pct(cstat.get("total_change_pct"))
                    t_ci = f"[{_fmt_pct(cstat.get('total_ci_low_pct'))}, {_fmt_pct(cstat.get('total_ci_high_pct'))}]"
                    g_delta = _fmt_pct(cstat.get("geomean_change_pct"))
                    g_ci = f"[{_fmt_pct(cstat.get('geomean_ci_low_pct'))}, {_fmt_pct(cstat.get('geomean_ci_high_pct'))}]"
                    status_cell = VERDICT_BADGE[cstat["verdict"]]
                else:
                    t_delta = t_ci = g_delta = g_ci = "n/a"
                    status_cell = "—"
                lines.append(
                    f"| {name} | {pass_fail} | {p50} | {p95} | {p99} | {iqr_s} | {mean} | "
                    f"{t_delta} | {t_ci} | {g_delta} | {g_ci} | {status_cell} |"
                )
            else:
                lines.append(
                    f"| {name} | {pass_fail} | {p50} | {p95} | {p99} | {iqr_s} | {mean} |"
                )
        lines.append("")

    group_table("By Category", "by_category", "Category")
    group_table("By Profile", "by_profile", "Profile")

    # Distance bucket table (compute lazily if missing).
    if not candidate_rep.get("by_distance_bucket") and candidate_rep.get("results"):
        candidate_rep = dict(candidate_rep)
        candidate_rep["by_distance_bucket"] = summarize_by_distance_bucket(
            candidate_rep.get("results", [])
        )
    if candidate_rep.get("by_distance_bucket") or (comparison and comparison.get("by_distance_bucket")):
        group_table("By Distance Bucket", "by_distance_bucket", "Distance bucket")

    # ---- Memory ----
    lines.append("## Memory")
    lines.append("")
    lines.append("| Server | Idle | Warm | Steady median | Peak | HWM |")
    lines.append("|---|---|---|---|---|---|")
    if is_ab and baseline_rep is not None:
        bmem = _extract_memory(baseline_rep)
        cmem = _extract_memory(candidate_rep)
        mem_keys = ("idle_mb", "warm_mb", "steady_median_mb", "peak_mb", "hwm_mb")
        lines.append(
            "| Baseline | " + " | ".join(_fmt_mem(bmem.get(k)) for k in mem_keys) + " |"
        )
        lines.append(
            "| Candidate | " + " | ".join(_fmt_mem(cmem.get(k)) for k in mem_keys) + " |"
        )
        delta_cells: list[str] = []
        pct_cells: list[str] = []
        for k in mem_keys:
            bv = bmem.get(k)
            cv = cmem.get(k)
            if isinstance(bv, (int, float)) and isinstance(cv, (int, float)):
                diff = float(cv) - float(bv)
                delta_cells.append(f"{diff:+.1f} MiB")
                pct_cells.append(_fmt_pct((diff / bv) * 100.0) if bv > 0 else "n/a")
            else:
                delta_cells.append("n/a")
                pct_cells.append("n/a")
        lines.append("| Δ | " + " | ".join(delta_cells) + " |")
        lines.append("| Δ% | " + " | ".join(pct_cells) + " |")
    else:
        mem = _extract_memory(candidate_rep)
        lines.append(
            f"| Target | {_fmt_mem(mem.get('idle_mb'))} | {_fmt_mem(mem.get('warm_mb'))} | "
            f"{_fmt_mem(mem.get('steady_median_mb'))} | {_fmt_mem(mem.get('peak_mb'))} | "
            f"{_fmt_mem(mem.get('hwm_mb'))} |"
        )
    lines.append("")

    # ---- Stage timings ----
    base_stage = baseline_rep.get("stage_timings") if is_ab and baseline_rep is not None else None
    cand_stage = candidate_rep.get("stage_timings")
    if isinstance(base_stage, dict) and base_stage and isinstance(cand_stage, dict) and cand_stage:
        lines.append("## Stage Timings")
        lines.append("")
        lines.append("| Stage | Base p50 | Cand p50 | Δ ms | Δ% | Base p95 | Cand p95 | p95 Δ% |")
        lines.append("|---|---|---|---|---|---|---|---|")
        ordered_keys = list(dict.fromkeys(list(cand_stage.keys()) + list(base_stage.keys())))
        for name in ordered_keys:
            bs = base_stage.get(name) if isinstance(base_stage.get(name), dict) else {}
            cs = cand_stage.get(name) if isinstance(cand_stage.get(name), dict) else {}
            bp50, cp50 = bs.get("p50_ms"), cs.get("p50_ms")
            bp95, cp95 = bs.get("p95_ms"), cs.get("p95_ms")
            if isinstance(bp50, (int, float)) and isinstance(cp50, (int, float)):
                dp50 = float(cp50) - float(bp50)
                dp50_s = f"{dp50:+.2f}"
                pp50_s = _fmt_pct((dp50 / bp50) * 100.0) if bp50 > 0 else "n/a"
            else:
                dp50_s = pp50_s = "n/a"
            if isinstance(bp95, (int, float)) and isinstance(cp95, (int, float)) and bp95 > 0:
                pp95_s = _fmt_pct(((float(cp95) - float(bp95)) / float(bp95)) * 100.0)
            else:
                pp95_s = "n/a"
            lines.append(
                f"| {name} | {_fmt_ms(bp50)} | {_fmt_ms(cp50)} | {dp50_s} | {pp50_s} | "
                f"{_fmt_ms(bp95)} | {_fmt_ms(cp95)} | {pp95_s} |"
            )
        lines.append("")
    else:
        timings_sections: list[tuple[str, dict[str, Any]]] = []
        if isinstance(base_stage, dict) and base_stage:
            timings_sections.append(("Baseline", base_stage))
        if isinstance(cand_stage, dict) and cand_stage:
            timings_sections.append(("Candidate" if is_ab else "Target", cand_stage))
        if timings_sections:
            lines.append("## Stage Timings")
            lines.append("")
            for label, stage in timings_sections:
                lines.append(f"### {label}")
                lines.append("")
                lines.append("| Stage | Count | Mean | p50 | p95 | p99 |")
                lines.append("|---|---|---|---|---|---|")
                for name, s in stage.items():
                    if not isinstance(s, dict):
                        continue
                    lines.append(
                        f"| {name} | {s.get('count', 'n/a')} | {_fmt_ms(s.get('mean_ms'))} | "
                        f"{_fmt_ms(s.get('p50_ms'))} | {_fmt_ms(s.get('p95_ms'))} | "
                        f"{_fmt_ms(s.get('p99_ms'))} |"
                    )
                lines.append("")

    # ---- Parity ----
    if comparison:
        lines.append("## Parity")
        lines.append("")
        parity_total = comparison.get("parity_total", len(comparison.get("parity_diffs", [])))
        summary = comparison.get("parity_summary", {})
        missing = comparison.get("missing_ids", [])
        extra = comparison.get("extra_ids", [])
        status_regs = comparison.get("status_regressions", [])
        status_fixes = comparison.get("status_fixes", [])
        hash_skipped = bool(comparison.get("hash_comparison_skipped"))
        nondet = comparison.get("nondeterministic_routes") or []
        if parity_total == 0 and not missing and not extra and not status_regs:
            if hash_skipped:
                lines.append("✅ No parity differences detected (hash comparison skipped).")
            else:
                lines.append("✅ No parity differences detected.")
        else:
            lines.append(f"- Parity diffs: **{parity_total}**")
            if summary:
                lines.append(
                    "- By field: "
                    + ", ".join(f"{k}={v}" for k, v in sorted(summary.items()))
                )
            lines.append(f"- Missing route IDs in candidate: {len(missing)}")
            lines.append(f"- Extra route IDs in candidate: {len(extra)}")
            lines.append(f"- Status regressions: {len(status_regs)} | Status fixes: {len(status_fixes)}")
            if missing:
                lines.append(f"- Missing IDs: {', '.join(f'`{x}`' for x in missing[:20])}")
            if extra:
                lines.append(f"- Extra IDs: {', '.join(f'`{x}`' for x in extra[:20])}")
            for d in (comparison.get("parity_diffs") or [])[:20]:
                lines.append(
                    f"  - `{d.get('id')}` ({d.get('field')}): "
                    f"`{d.get('baseline')}` → `{d.get('candidate')}`"
                )
        if hash_skipped and (parity_total > 0 or missing or extra or status_regs):
            lines.append("- Hash comparison skipped (output hashing disabled on at least one side).")
        if nondet:
            lines.append(
                f"- Cross-trial non-determinism detected on {len(nondet)} route(s): "
                + ", ".join(f"`{x}`" for x in nondet[:20])
            )
        lines.append("")

    # ---- Top regressions / improvements ----
    if comparison:
        for title, key in (
            ("Top 10 Regressions", "top_regressions"),
            ("Top 10 Improvements", "top_improvements"),
        ):
            rows = comparison.get(key) or []
            lines.append(f"## {title}")
            lines.append("")
            if not rows:
                lines.append("_None._")
                lines.append("")
                continue
            lines.append("| Route | Category | Profile | Baseline | Candidate | Δ ms | Δ% |")
            lines.append("|---|---|---|---|---|---|---|")
            for r in rows[:10]:
                lines.append(
                    f"| `{r.get('id')}` | {r.get('category', '')} | {r.get('profile', '')} | "
                    f"{_fmt_ms(r.get('baseline_ms'))} | {_fmt_ms(r.get('candidate_ms'))} | "
                    f"{_fmt_num(r.get('delta_ms'), 2)} | {_fmt_pct(r.get('pct_delta'))} |"
                )
            lines.append("")

    return "\n".join(lines).rstrip() + "\n"
