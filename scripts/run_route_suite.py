#!/usr/bin/env python3
"""HTTP functional test & performance benchmark runner for the BRouter route suite.

Runs the canonical route corpus (`fixtures/route-suite/routes.json`) against any
BRouter-compatible HTTP server (`brouter-rust`, `brouter-fast`, or upstream Java BRouter).
Can connect to an already-running server (`--url`), auto-launch a local
`target/release/brouter serve` process, or run an interleaved head-to-head A/B
comparison between two binaries/URLs (`--baseline-bin` / `--candidate-bin`).

Examples:
  # Run a quick stratified preset against an auto-started local server:
  python3 scripts/run_route_suite.py --preset quick --segments segments-full --profiles fixtures/profiles2

  # Run against an already running server with 4 concurrent workers & save JSON baseline:
  python3 scripts/run_route_suite.py --url http://127.0.0.1:17777 --workers 4 --out baseline.json

  # Compare a new run against a saved baseline:
  python3 scripts/run_route_suite.py --url http://127.0.0.1:17777 --compare baseline.json

  # Interleaved A/B comparison of two binaries:
  python3 scripts/run_route_suite.py --preset quick \
      --baseline-bin target/release/brouter --candidate-bin target/release/brouter-new \
      --trials 5 --markdown-out ab.md --out ab.json
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import http.client
import json
import math
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from collections import defaultdict
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from bench_common import (
    DEFAULT_THRESHOLD_PCT,
    ProcessMemorySampler,
    aggregate_by_route_id,
    aggregate_memory_stats,
    allocate_free_port,
    canonical_geometry_sha256,
    compare_reports,
    deterministic_shuffle,
    format_comparison,
    latency_stats,
    list_presets,
    parse_server_timing,
    render_markdown_report,
    resolve_preset,
    route_cache_off_args,
    sha256_bytes,
    stratified_sample,
    summarize_by_distance_bucket,
    summarize_latencies,
)


# ---------------------------------------------------------------------------
# Case helpers / HTTP request construction
# ---------------------------------------------------------------------------


def build_url(base: str, case: dict[str, Any]) -> str:
    params: dict[str, str] = dict(case.get("params", {}))
    params["lonlats"] = case["lonlats"]
    params["profile"] = case["profile"]
    params.setdefault("format", "geojson")
    return f"{base.rstrip('/')}/brouter?{urllib.parse.urlencode(params)}"


EMPTY_METRICS: dict[str, Any] = {
    "distance_m": 0,
    "ascend_m": 0,
    "plain_ascend_m": 0,
    "cost": 0,
    "time_s": 0.0,
    "energy_j": 0.0,
    "track_points": 0,
    "voice_hints": 0,
    "output_bytes": 0,
    "formatted_sha256": None,
    "geometry_sha256": None,
}


def make_result(
    case: dict[str, Any],
    ok: bool,
    error: str | None,
    latency_ms: float,
    metrics: dict[str, Any] | None = None,
    *,
    trial: int = 0,
    round_idx: int = 0,
    role: str | None = None,
    server_ms: float | None = None,
    http_overhead_ms: float | None = None,
    timings: dict[str, float | None] | None = None,
) -> dict[str, Any]:
    m = {**EMPTY_METRICS, **(metrics or {})}
    rec: dict[str, Any] = {
        "id": case["id"],
        "category": case["category"],
        "profile": case["profile"],
        "waypoints": case["waypoints"],
        "beeline_m": case["beeline_m"],
        "ok": ok,
        "error": error,
        "latency_ms": latency_ms,
        "trial": trial,
        "round": round_idx,
        "server_ms": server_ms,
        "http_overhead_ms": http_overhead_ms,
        "timings": timings,
        **m,
    }
    if role is not None:
        rec["role"] = role
    return rec


# ---------------------------------------------------------------------------
# Validation helpers
# ---------------------------------------------------------------------------


def _haversine_m(lon1: float, lat1: float, lon2: float, lat2: float) -> float:
    r = 6371008.8
    p1 = math.radians(lat1)
    p2 = math.radians(lat2)
    dphi = math.radians(lat2 - lat1)
    dlmb = math.radians(lon2 - lon1)
    a = math.sin(dphi / 2.0) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dlmb / 2.0) ** 2
    return 2.0 * r * math.asin(min(1.0, math.sqrt(a)))


def _track_length_m(points: list[tuple[float, float]]) -> float:
    total = 0.0
    for (lon1, lat1), (lon2, lat2) in zip(points, points[1:]):
        total += _haversine_m(lon1, lat1, lon2, lat2)
    return total


def _valid_lonlat(lon: float, lat: float) -> bool:
    return math.isfinite(lon) and math.isfinite(lat) and -180.0 <= lon <= 180.0 and -90.0 <= lat <= 90.0


def _parse_float_pair(coord: Any) -> tuple[float, float] | None:
    if not isinstance(coord, (list, tuple)) or len(coord) < 2:
        return None
    try:
        lon = float(coord[0])
        lat = float(coord[1])
    except (TypeError, ValueError):
        return None
    if not _valid_lonlat(lon, lat):
        return None
    return lon, lat


def _check_expected_distance(
    expected: dict[str, Any], dist_m: float
) -> str | None:
    min_d = expected.get("min_distance_m")
    max_d = expected.get("max_distance_m")
    if min_d is not None and dist_m < float(min_d):
        return f"distance {dist_m:.1f}m < min {min_d}m"
    if max_d is not None and dist_m > float(max_d):
        return f"distance {dist_m:.1f}m > max {max_d}m"
    return None


_GPX_TRKPT_RE = re.compile(r"<trkpt\b([^>]*)>", re.IGNORECASE)
_ATTR_RE = re.compile(r"""(\w+)\s*=\s*["']([^"']*)["']""")
_KML_COORDS_RE = re.compile(r"<coordinates>(.*?)</coordinates>", re.IGNORECASE | re.DOTALL)


def validate_and_extract(case: dict[str, Any], raw: bytes) -> tuple[bool, str | None, dict[str, Any]]:
    text = raw.decode("utf-8", errors="replace")
    if not text.strip():
        return False, "empty response body", dict(EMPTY_METRICS)

    params = case.get("params", {})
    mode = str(params.get("engineMode", "0"))
    fmt = str(params.get("format", "geojson")).lower()
    expected = case.get("expected") or {}
    min_points_default = 1 if mode in ("2", "3") else 2
    min_points = int(expected.get("min_points", min_points_default))

    metrics: dict[str, Any] = {**EMPTY_METRICS, "output_bytes": len(raw)}

    if mode in ("2", "3"):
        try:
            doc = json.loads(text)
        except json.JSONDecodeError as e:
            return False, f"invalid point-query JSON: {e}", metrics
        if not isinstance(doc, dict):
            return False, f"expected JSON object for point-query response, got {type(doc).__name__}", metrics
        if doc.get("type") != "FeatureCollection":
            return False, f"expected FeatureCollection, got {doc.get('type')}", metrics
        feats = doc.get("features") or []
        if not isinstance(feats, list):
            return False, "point-query features field is not a list", metrics
        metrics["track_points"] = len(feats)
        if len(feats) < min_points:
            return False, f"expected >= {min_points} features, got {len(feats)}", metrics
        has_geom = False
        for i, f in enumerate(feats):
            if not isinstance(f, dict):
                return False, f"point-query feature {i} is not an object", metrics
            geom = f.get("geometry")
            if not isinstance(geom, dict):
                return False, f"point-query feature {i} missing geometry", metrics
            coords = geom.get("coordinates")
            if not isinstance(coords, list) or len(coords) < 2:
                return False, f"point-query feature {i} has <2 coordinate elements", metrics
            if _parse_float_pair(coords) is None:
                return False, f"point-query feature {i} has invalid coordinates", metrics
            has_geom = True
            if mode == "3":
                if not isinstance((f.get("properties") or {}).get("message"), str):
                    return False, f"GetInfo feature {i} missing message", metrics
        if has_geom:
            metrics["geometry_sha256"] = canonical_geometry_sha256(doc)
        return True, None, metrics

    if fmt in ("geojson", "json"):
        try:
            doc = json.loads(text)
        except json.JSONDecodeError as e:
            return False, f"invalid GeoJSON: {e}", metrics
        if not isinstance(doc, dict):
            return False, f"expected JSON object for GeoJSON response, got {type(doc).__name__}", metrics
        if doc.get("type") != "FeatureCollection":
            return False, f"expected FeatureCollection, got {doc.get('type')}", metrics
        feats = doc.get("features") or []
        if not isinstance(feats, list) or not feats:
            return False, "GeoJSON has no features", metrics
        feat = feats[0]
        if not isinstance(feat, dict):
            return False, "GeoJSON feature is not an object", metrics
        props = feat.get("properties")
        if props is None:
            props = {}
        elif not isinstance(props, dict):
            return False, "GeoJSON feature properties is not an object", metrics
        geometry = feat.get("geometry")
        if not isinstance(geometry, dict):
            return False, "GeoJSON feature missing geometry object", metrics
        if geometry.get("type") not in ("LineString", "MultiLineString"):
            # Roundtrip / normal routes are LineString; accept MultiLineString too.
            return False, f"unexpected GeoJSON geometry type: {geometry.get('type')}", metrics
        coords = geometry.get("coordinates") or []
        if geometry.get("type") == "MultiLineString":
            flat_coords = [p for line in coords for p in (line or [])]
        else:
            flat_coords = coords
        if not flat_coords:
            return False, "GeoJSON geometry has no coordinates", metrics
        for i, coord in enumerate(flat_coords):
            if _parse_float_pair(coord) is None:
                return False, f"GeoJSON coordinate {i} is invalid", metrics

        dist_f = float(props.get("track-length", 0) or 0)
        asc_f = float(props.get("filtered ascend", 0) or 0)
        plain_asc_f = float(props.get("plain-ascend", 0) or 0)
        cost_f = float(props.get("cost", 0) or 0)
        total_time = float(props.get("total-time", 0.0) or 0.0)
        total_energy = float(props.get("total-energy", 0.0) or 0.0)
        vh = len(props.get("voicehints") or [])
        dist = int(round(dist_f))
        asc = int(round(asc_f))
        plain_asc = int(round(plain_asc_f))
        cost = int(round(cost_f))
        metrics.update(
            {
                "distance_m": dist,
                "ascend_m": asc,
                "plain_ascend_m": plain_asc,
                "cost": cost,
                "time_s": total_time,
                "energy_j": total_energy,
                "track_points": len(flat_coords),
                "voice_hints": vh,
                "geometry_sha256": canonical_geometry_sha256(doc),
            }
        )
        if dist <= 0:
            return False, f"non-positive track-length: {dist}", metrics
        if len(flat_coords) < min_points:
            return False, f"too few coordinates: {len(flat_coords)}", metrics
        err = _check_expected_distance(expected, dist_f)
        if err:
            return False, err, metrics
        if expected.get("expect_voice_hints") and vh == 0:
            return False, "expected non-empty voicehints", metrics
        return True, None, metrics

    if fmt == "gpx":
        if "<gpx" not in text.lower() or "</gpx>" not in text.lower():
            return False, "malformed GPX output (missing <gpx> wrapper)", metrics
        if "<trk" not in text.lower():
            return False, "malformed GPX output (missing <trk>)", metrics
        points: list[tuple[float, float]] = []
        for attr_blob in _GPX_TRKPT_RE.findall(text):
            attrs = {k.lower(): v for k, v in _ATTR_RE.findall(attr_blob)}
            try:
                lat = float(attrs["lat"])
                lon = float(attrs["lon"])
            except (KeyError, ValueError):
                return False, "malformed GPX trkpt coordinates", metrics
            if not _valid_lonlat(lon, lat):
                return False, f"GPX trkpt out of bounds: {lon},{lat}", metrics
            points.append((lon, lat))
        if not points:
            return False, "malformed GPX output (no trkpt elements)", metrics
        metrics["track_points"] = len(points)
        if len(points) < min_points:
            return False, f"GPX too few trkpt: {len(points)} < {min_points}", metrics
        dist_f = _track_length_m(points)
        metrics["distance_m"] = int(round(dist_f))
        err = _check_expected_distance(expected, dist_f)
        if err:
            return False, f"GPX {err}", metrics
        return True, None, metrics

    if fmt == "kml":
        if "<kml" not in text.lower() or "</kml>" not in text.lower():
            return False, "malformed KML output", metrics
        blocks = _KML_COORDS_RE.findall(text)
        if not blocks:
            return False, "malformed KML output (missing <coordinates>)", metrics
        points = []
        for block in blocks:
            for token in re.split(r"\s+", block.strip()):
                if not token:
                    continue
                parts = token.split(",")
                if len(parts) < 2:
                    return False, f"malformed KML coordinate: {token!r}", metrics
                try:
                    lon = float(parts[0])
                    lat = float(parts[1])
                except ValueError:
                    return False, f"malformed KML coordinate: {token!r}", metrics
                if not _valid_lonlat(lon, lat):
                    return False, f"KML coordinate out of bounds: {lon},{lat}", metrics
                points.append((lon, lat))
        if not points:
            return False, "malformed KML output (empty coordinates)", metrics
        metrics["track_points"] = len(points)
        if len(points) < min_points:
            return False, f"KML too few coordinates: {len(points)} < {min_points}", metrics
        dist_f = _track_length_m(points)
        metrics["distance_m"] = int(round(dist_f))
        err = _check_expected_distance(expected, dist_f)
        if err:
            return False, f"KML {err}", metrics
        return True, None, metrics

    if fmt == "csv":
        lines = [ln for ln in text.splitlines() if ln.strip()]
        if len(lines) < 2 or "Longitude" not in lines[0] or "Latitude" not in lines[0]:
            return False, f"malformed CSV output ({len(lines)} lines)", metrics
        delim = "\t" if "\t" in lines[0] else ","
        header = [h.strip() for h in lines[0].split(delim)]
        try:
            lon_idx = next(i for i, h in enumerate(header) if h.lower() == "longitude")
            lat_idx = next(i for i, h in enumerate(header) if h.lower() == "latitude")
        except StopIteration:
            return False, "malformed CSV header (Longitude/Latitude columns missing)", metrics
        points = []
        for ln in lines[1:]:
            cols = ln.split(delim)
            if len(cols) <= max(lon_idx, lat_idx):
                return False, "malformed CSV row (too few columns)", metrics
            try:
                lon = float(cols[lon_idx])
                lat = float(cols[lat_idx])
            except ValueError:
                return False, "malformed CSV coordinates", metrics
            # BRouter CSV encodes Longitude/Latitude as integer microdegrees
            # (e.g. 11575425, 48137208 for 11.575425, 48.137208).
            if abs(lon) > 180.0 or abs(lat) > 90.0:
                lon /= 1_000_000.0
                lat /= 1_000_000.0
            if not _valid_lonlat(lon, lat):
                return False, f"CSV coordinate out of bounds: {lon},{lat}", metrics
            points.append((lon, lat))
        metrics["track_points"] = len(points)
        if len(points) < min_points:
            return False, f"CSV too few points: {len(points)} < {min_points}", metrics
        dist_f = _track_length_m(points)
        metrics["distance_m"] = int(round(dist_f))
        err = _check_expected_distance(expected, dist_f)
        if err:
            return False, f"CSV {err}", metrics
        return True, None, metrics

    return False, f"unsupported output format: {fmt!r}", metrics


# ---------------------------------------------------------------------------
# HTTP client (thread-local keep-alive)
# ---------------------------------------------------------------------------

_TLS = threading.local()


def _thread_conns() -> dict[tuple[str, float], http.client.HTTPConnection]:
    conns = getattr(_TLS, "conns", None)
    if conns is None:
        conns = {}
        _TLS.conns = conns
    return conns


def _close_conn(conn: http.client.HTTPConnection) -> None:
    try:
        conn.close()
    except Exception:
        pass


def _http_get(
    base_url: str, path: str, timeout_s: float, keep_alive: bool
) -> tuple[int, bytes, dict[str, str], float]:
    """Perform GET with optional thread-local keep-alive; returns status/body/headers/ms."""
    parsed = urllib.parse.urlsplit(base_url)
    scheme = parsed.scheme or "http"
    host = parsed.hostname or "127.0.0.1"
    port = parsed.port or (443 if scheme == "https" else 80)
    key = (base_url, float(timeout_s))

    def make_conn() -> http.client.HTTPConnection:
        if scheme == "https":
            return http.client.HTTPSConnection(host, port, timeout=timeout_s)
        return http.client.HTTPConnection(host, port, timeout=timeout_s)

    conns = _thread_conns()
    last_exc: Exception | None = None
    for attempt in range(2):
        conn: http.client.HTTPConnection | None = None
        reused = False
        if keep_alive and attempt == 0:
            conn = conns.get(key)
            reused = conn is not None
        if conn is None:
            conn = make_conn()
        headers = {"Accept": "*/*"}
        if not keep_alive:
            headers["Connection"] = "close"
        t0 = time.perf_counter()
        try:
            conn.request("GET", path, headers=headers)
            resp = conn.getresponse()
            raw = resp.read()
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            resp_headers = {k.lower(): v for k, v in resp.getheaders()}
            status = resp.status
            if keep_alive and not resp.will_close:
                conns[key] = conn
            else:
                _close_conn(conn)
                conns.pop(key, None)
            return status, raw, resp_headers, elapsed_ms
        except (OSError, http.client.HTTPException) as e:
            last_exc = e
            _close_conn(conn)
            conns.pop(key, None)
            if reused and attempt == 0:
                continue
            raise
    raise last_exc if last_exc is not None else RuntimeError("HTTP request failed")


def run_one(
    base: str,
    case: dict[str, Any],
    timeout_s: float,
    *,
    keep_alive: bool = True,
    timing_headers: bool = False,
    hash_output: bool = True,
    trial: int = 0,
    round_idx: int = 0,
    role: str | None = None,
) -> dict[str, Any]:
    full_url = build_url(base, case)
    parsed = urllib.parse.urlsplit(full_url)
    path = parsed.path or "/"
    if parsed.query:
        path += "?" + parsed.query
    try:
        status, raw, headers, elapsed_ms = _http_get(base, path, timeout_s, keep_alive)
    except Exception as e:
        return make_result(
            case,
            False,
            f"request error: {e}",
            0.0,
            trial=trial,
            round_idx=round_idx,
            role=role,
        )

    if status >= 400:
        body = raw.decode("utf-8", errors="replace")[:300]
        return make_result(
            case,
            False,
            f"HTTP {status}: {body}",
            elapsed_ms,
            trial=trial,
            round_idx=round_idx,
            role=role,
        )

    ok, err, metrics = validate_and_extract(case, raw)
    if hash_output:
        metrics["formatted_sha256"] = sha256_bytes(raw)
    else:
        metrics["formatted_sha256"] = None
        metrics["geometry_sha256"] = None

    server_ms: float | None = None
    http_overhead_ms: float | None = None
    timings: dict[str, float | None] | None = None
    if timing_headers:
        parsed_timing = parse_server_timing(headers.get("server-timing", ""))
        timings = {
            f"{name}_ms": parsed_timing.get(name)
            for name in ("parse", "queue", "profile", "route", "total")
        }
        if "total" in parsed_timing:
            server_ms = parsed_timing["total"]
        elif parsed_timing:
            server_ms = sum(parsed_timing.values())
        if server_ms is not None:
            http_overhead_ms = max(0.0, elapsed_ms - server_ms)

    return make_result(
        case,
        ok,
        err,
        elapsed_ms,
        metrics,
        trial=trial,
        round_idx=round_idx,
        role=role,
        server_ms=server_ms,
        http_overhead_ms=http_overhead_ms,
        timings=timings,
    )


# ---------------------------------------------------------------------------
# Server lifecycle helpers
# ---------------------------------------------------------------------------


@dataclass
class ServerProcess:
    proc: subprocess.Popen[bytes]
    tmp_dir: Path
    stderr_path: Path
    base_url: str

    def stderr_tail(self, max_chars: int = 2000) -> str:
        try:
            text = self.stderr_path.read_text(encoding="utf-8", errors="replace")
            return text[-max_chars:].strip()
        except OSError:
            return ""

    def stop(self) -> None:
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                try:
                    self.proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pass


def start_local_server(
    bin_path: Path,
    segments: Path,
    profiles: Path,
    threads: int,
    timeout_s: int,
    *,
    tile_cache_mb: int | None = 128,
    timing_headers: bool = False,
) -> ServerProcess:
    port = allocate_free_port()  # a server left over on a fixed port could answer instead
    tmp = Path(tempfile.mkdtemp(prefix="brouter-suite-"))
    custom = tmp / "custom"
    custom.mkdir()
    stderr_path = tmp / "server-stderr.log"
    cmd = [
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
        *route_cache_off_args(bin_path),
    ]
    if tile_cache_mb is not None:
        cmd += ["--tile-cache-mb", str(int(tile_cache_mb))]
    if timing_headers:
        cmd += ["--timing-headers"]
    with open(stderr_path, "wb") as errf:
        proc = subprocess.Popen(
            cmd,
            stdout=subprocess.DEVNULL,
            stderr=errf,
        )
    handle = ServerProcess(proc, tmp, stderr_path, f"http://127.0.0.1:{port}")
    deadline = time.perf_counter() + 20.0
    while time.perf_counter() < deadline:
        rc = proc.poll()
        if rc is not None:
            tail = handle.stderr_tail()
            shutil.rmtree(tmp, ignore_errors=True)
            raise RuntimeError(
                f"Local brouter server exited early with code {rc} on port {port}"
                + (f":\n{tail}" if tail else "")
            )
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2.0)
            conn.request("GET", "/api/profiles")
            resp = conn.getresponse()
            resp.read()
            conn.close()
            if resp.status == 200 and proc.poll() is None:
                return handle
        except Exception:
            time.sleep(0.05)
    handle.stop()
    tail = handle.stderr_tail()
    shutil.rmtree(tmp, ignore_errors=True)
    raise RuntimeError(
        f"Failed to start local brouter server on port {port} within 20s"
        + (f":\n{tail}" if tail else "")
    )


# ---------------------------------------------------------------------------
# Reporting helpers
# ---------------------------------------------------------------------------


def print_table(title: str, groups: dict[str, dict[str, Any]]) -> None:
    print(f"\n=== {title} ===")
    print(
        f"{'Group':<28} {'Pass':>6} {'Fail':>6} {'Mean':>11} {'p50':>11} "
        f"{'p95':>11} {'p99':>11} {'Max':>11} {'Dist(km)':>10}"
    )
    print("-" * 112)
    for name in sorted(groups):
        s = groups[name]
        print(
            f"{name:<28} {s['passed']:>6} {s['failed']:>6} "
            f"{s['mean_ms']:>9.2f}ms {s['p50_ms']:>9.2f}ms {s['p95_ms']:>9.2f}ms "
            f"{s['p99_ms']:>9.2f}ms {s['max_ms']:>9.2f}ms {s['total_distance_km']:>10.1f}"
        )


def compute_stage_timings(results: list[dict[str, Any]]) -> dict[str, dict[str, Any]] | None:
    buckets: dict[str, list[float]] = defaultdict(list)
    for r in results:
        for key in ("server_ms", "http_overhead_ms"):
            val = r.get(key)
            if val is not None:
                buckets[key].append(float(val))
        timings = r.get("timings")
        if isinstance(timings, dict):
            for key, val in timings.items():
                if val is not None:
                    buckets[key].append(float(val))
    if not buckets:
        return None
    out: dict[str, dict[str, Any]] = {}
    for key in (
        "server_ms",
        "http_overhead_ms",
        "parse_ms",
        "queue_ms",
        "profile_ms",
        "route_ms",
        "total_ms",
    ):
        vals = buckets.get(key)
        if not vals:
            continue
        st = latency_stats(vals)
        out[key] = {
            "count": st["count"],
            "mean_ms": st["mean"],
            "p50_ms": st["p50"],
            "p95_ms": st["p95"],
            "p99_ms": st["p99"],
            "min_ms": st["min"],
            "max_ms": st["max"],
        }
    return out or None


def summarize_results_grouped(results: list[dict[str, Any]]) -> dict[str, Any]:
    by_cat: dict[str, list[dict[str, Any]]] = defaultdict(list)
    by_prof: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in results:
        by_cat[r["category"]].append(r)
        by_prof[r["profile"]].append(r)
    return {
        "overall": summarize_latencies(results),
        "by_category": {k: summarize_latencies(v) for k, v in sorted(by_cat.items())},
        "by_profile": {k: summarize_latencies(v) for k, v in sorted(by_prof.items())},
        "by_distance_bucket": summarize_by_distance_bucket(results),
    }


# ---------------------------------------------------------------------------
# CLI / argument handling
# ---------------------------------------------------------------------------


def _non_negative_int(value: str) -> int:
    try:
        n = int(value)
    except ValueError:
        raise argparse.ArgumentTypeError(f"expected integer, got {value!r}")
    if n < 0:
        raise argparse.ArgumentTypeError(f"must be >= 0, got {n}")
    return n


def _positive_int(value: str) -> int:
    try:
        n = int(value)
    except ValueError:
        raise argparse.ArgumentTypeError(f"expected integer, got {value!r}")
    if n <= 0:
        raise argparse.ArgumentTypeError(f"must be > 0, got {n}")
    return n


def _warmup_value(value: str) -> int | str:
    if str(value).strip().lower() == "all":
        return "all"
    try:
        n = int(value)
    except ValueError:
        raise argparse.ArgumentTypeError(f"expected 'all' or a non-negative integer, got {value!r}")
    if n < 0:
        raise argparse.ArgumentTypeError(f"must be >= 0, got {n}")
    return n


def _shuffle_seed(args: argparse.Namespace) -> int | None:
    raw = args.shuffle
    if raw is None:
        return None
    if raw == "__SEED__":
        return int(args.seed)
    try:
        return int(raw)
    except ValueError:
        raise SystemExit(f"error: --shuffle seed must be an integer, got {raw!r}")


def build_arg_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="HTTP functional & benchmark runner for the BRouter route suite"
    )
    ap.add_argument("--suite", type=Path, default=Path("fixtures/route-suite/routes.json"))
    ap.add_argument("--url", type=str, default=None, help="Existing server base URL (auto-starts brouter if omitted)")
    ap.add_argument("--bin", type=Path, default=Path("target/release/brouter"))
    ap.add_argument("--segments", type=Path, default=Path("segments-full"))
    ap.add_argument("--profiles", type=Path, default=Path("fixtures/profiles2"))
    ap.add_argument("--server-threads", "--threads", dest="server_threads", type=int, default=4)
    ap.add_argument("--workers", type=int, default=1, help="Concurrent HTTP client workers")
    ap.add_argument("--category", action="append", default=[])
    ap.add_argument("--profile", action="append", default=[])
    ap.add_argument("--tag", action="append", default=[])
    ap.add_argument("--preset", type=str, default=None, help="Preset stored in the suite file (see --list-presets)")
    ap.add_argument("--list-presets", action="store_true", help="List available corpus presets and exit")
    ap.add_argument("--stratified", type=_non_negative_int, default=None, help="Deterministic stratified sample size")
    ap.add_argument("--offset", type=_non_negative_int, default=0, help="Skip first N selected routes")
    ap.add_argument("--id-prefix", type=str, default="", help="Prefix applied to route IDs")
    ap.add_argument("--seed", type=int, default=42, help="Seed for stratification/shuffling/interleaving")
    ap.add_argument("--limit", type=_non_negative_int, default=None)
    ap.add_argument("--trials", "--repeat", dest="trials", type=_positive_int, default=1)
    ap.add_argument(
        "--warmup",
        type=_warmup_value,
        default=0,
        help="Number of routes to warm up before measurement, or 'all'",
    )
    ap.add_argument(
        "--shuffle",
        nargs="?",
        const="__SEED__",
        default=None,
        help="Deterministic per-trial shuffle (optional seed; defaults to --seed)",
    )
    ap.add_argument("--timeout-secs", "--timeout", dest="timeout_secs", type=float, default=60.0)
    ap.add_argument(
        "--cache-mode",
        choices=["warm", "tile-disabled", "cold-process"],
        default="warm",
        help="Cache mode (tile-disabled sets --tile-cache-mb 0; cold-process restarts per trial)",
    )
    ap.add_argument("--tile-cache-mb", type=_non_negative_int, default=128)
    ap.add_argument("--timing-headers", action="store_true", help="Enable Server-Timing header parsing")
    ap.add_argument(
        "--keep-alive",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Reuse thread-local HTTP connections (use --no-keep-alive to disable)",
    )
    ap.add_argument(
        "--hash-output",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Record formatted & geometry SHA-256 hashes (use --no-hash-output to disable)",
    )
    ap.add_argument("--out", type=Path, default=None, help="Write JSON report to this path")
    ap.add_argument("--markdown-out", type=Path, default=None, help="Write Markdown report to this path")
    ap.add_argument("--compare", type=Path, default=None, help="Compare against a previous JSON report")
    ap.add_argument("--fail-fast", action="store_true", help="Stop at the first failed request")
    ap.add_argument("--fail-on-regression", action="store_true", help="Exit non-zero if the overall verdict is slower")
    ap.add_argument(
        "--regression-threshold-pct",
        type=float,
        default=DEFAULT_THRESHOLD_PCT,
        help="Smallest change that counts as slower or faster",
    )
    ap.add_argument("--fail-on-parity", action="store_true", help="Exit non-zero if parity diffs are detected")
    ap.add_argument(
        "--strict-parity",
        action="store_true",
        help="Require byte-for-byte equal responses (implies --fail-on-parity)",
    )
    ap.add_argument("--baseline-bin", type=Path, default=None, help="Baseline binary for A/B comparison")
    ap.add_argument("--candidate-bin", type=Path, default=None, help="Candidate binary for A/B comparison")
    ap.add_argument("--baseline-profiles", type=Path, default=None, help="Profiles of --baseline-bin (default: --profiles)")
    ap.add_argument("--baseline-url", type=str, default=None, help="Baseline server URL for A/B comparison")
    ap.add_argument("--candidate-url", type=str, default=None, help="Candidate server URL for A/B comparison")
    ap.add_argument("--quiet", action="store_true")
    return ap


def filter_cases(
    cases: list[dict[str, Any]],
    categories: list[str],
    profiles: list[str],
    tags: list[str],
) -> list[dict[str, Any]]:
    out = list(cases)
    if categories:
        cats = set(categories)
        out = [c for c in out if c.get("category") in cats]
    if profiles:
        profs = set(profiles)
        out = [c for c in out if c.get("profile") in profs]
    if tags:
        tagset = set(tags)
        out = [c for c in out if tagset.intersection(c.get("tags", []))]
    return out


def resolve_warmup_cases(cases: list[dict[str, Any]], warmup: int | str) -> list[dict[str, Any]]:
    if warmup == "all":
        return list(cases)
    if isinstance(warmup, int) and warmup > 0:
        return cases[: min(warmup, len(cases))]
    return []


def gates_failed(args: argparse.Namespace, comparison: dict[str, Any]) -> bool:
    """Print every requested gate that failed; only the overall result counts."""
    failures: list[str] = []
    overall = comparison["overall"]
    if args.fail_on_regression:
        if not overall["n_pairs"]:
            failures.append("REGRESSION GATE FAILED: no route succeeded in both runs")
        elif overall["verdict"] == "slower":
            failures.append(f"REGRESSION GATE FAILED: {format_comparison(overall)}")
    if args.fail_on_parity and (
        comparison["parity_total"] > 0
        or comparison["missing_ids"]
        or comparison["extra_ids"]
        or comparison["status_regressions"]
    ):
        failures.append("PARITY GATE FAILED: parity differences detected")
    for failure in failures:
        print(failure, file=sys.stderr)
    return bool(failures)


# ---------------------------------------------------------------------------
# Single-target execution
# ---------------------------------------------------------------------------


def run_single_target(
    args: argparse.Namespace,
    cases: list[dict[str, Any]],
    suite_name: str,
    preset: str | None,
    shuffle_seed: int | None,
    warmup_cases: list[dict[str, Any]],
) -> tuple[dict[str, Any], int, int]:
    """Execute the route suite against a single server; returns (report, fails, exit_code)."""
    server: ServerProcess | None = None
    base_url = args.url
    sampler: ProcessMemorySampler | None = None
    mem_snapshots: list[dict[str, Any]] = []
    effective_warmup: int | str = 0 if args.cache_mode == "cold-process" else args.warmup
    tile_cache_mb: int | None = (
        None
        if base_url is not None
        else (0 if args.cache_mode == "tile-disabled" else args.tile_cache_mb)
    )
    try:
        if base_url is None:
            server = start_local_server(
                args.bin.resolve(),
                args.segments.resolve(),
                args.profiles.resolve(),
                args.server_threads,
                max(1, int(args.timeout_secs)),
                tile_cache_mb=tile_cache_mb,
                timing_headers=args.timing_headers,
            )
            base_url = server.base_url
            sampler = ProcessMemorySampler(server.proc.pid)
            sampler.mark_idle()

        kwargs = dict(
            keep_alive=args.keep_alive,
            timing_headers=args.timing_headers,
            hash_output=args.hash_output,
        )

        if warmup_cases and args.cache_mode != "cold-process":
            if not args.quiet:
                print(f"Warming up on {len(warmup_cases)} routes (workers={args.workers})...")
            if args.workers <= 1:
                for c in warmup_cases:
                    run_one(base_url, c, args.timeout_secs, **kwargs)
            else:
                with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
                    list(pool.map(lambda c: run_one(base_url, c, args.timeout_secs, **kwargs), warmup_cases))
        if sampler is not None:
            sampler.mark_warm()

        total_requests = len(cases) * args.trials
        if not args.quiet:
            print(
                f"Running HTTP suite `{suite_name}`: {len(cases)} routes x {args.trials} trials "
                f"= {total_requests} requests (workers={args.workers}, "
                f"cache_mode={args.cache_mode}, target={base_url})"
            )

        t0 = time.perf_counter()
        results: list[dict[str, Any]] = []
        fails = 0
        processed = 0
        stop_fast = False

        def record(r: dict[str, Any]) -> None:
            nonlocal fails, processed, stop_fast
            results.append(r)
            processed += 1
            if not r["ok"]:
                fails += 1
                if not args.quiet:
                    print(
                        f"FAIL [{r['id']}] ({r['category']}, {r['profile']}): {r['error']}",
                        file=sys.stderr,
                    )
                if args.fail_fast:
                    stop_fast = True
            if not args.quiet and (processed % 100 == 0 or processed == total_requests):
                print(
                    f"Progress: {processed}/{total_requests} ({fails} failed) "
                    f"[{time.perf_counter() - t0:.1f}s]"
                )

        for trial in range(args.trials):
            if stop_fast:
                break
            if args.cache_mode == "cold-process" and trial > 0 and server is not None:
                if sampler is not None:
                    mem_snapshots.append(sampler.stop())
                    sampler = None
                server.stop()
                shutil.rmtree(server.tmp_dir, ignore_errors=True)
                server = start_local_server(
                    args.bin.resolve(),
                    args.segments.resolve(),
                    args.profiles.resolve(),
                    args.server_threads,
                    max(1, int(args.timeout_secs)),
                    tile_cache_mb=tile_cache_mb,
                    timing_headers=args.timing_headers,
                )
                base_url = server.base_url
                sampler = ProcessMemorySampler(server.proc.pid)
                sampler.mark_idle()
                sampler.mark_warm()

            order = (
                deterministic_shuffle(cases, int(shuffle_seed) + trial * 1_000_003)
                if shuffle_seed is not None
                else list(cases)
            )

            if args.workers <= 1:
                for round_idx, case in enumerate(order):
                    if stop_fast:
                        break
                    r = run_one(
                        base_url,
                        case,
                        args.timeout_secs,
                        trial=trial,
                        round_idx=round_idx,
                        **kwargs,
                    )
                    record(r)
            else:
                with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as ex:
                    futs = [
                        ex.submit(
                            run_one,
                            base_url,
                            case,
                            args.timeout_secs,
                            trial=trial,
                            round_idx=round_idx,
                            **kwargs,
                        )
                        for round_idx, case in enumerate(order)
                    ]
                    for fut in concurrent.futures.as_completed(futs):
                        if stop_fast:
                            for f in futs:
                                f.cancel()
                            break
                        record(fut.result())

        wall_s = time.perf_counter() - t0
        if sampler is not None:
            mem_snapshots.append(sampler.stop())
            sampler = None
        mem_stats = aggregate_memory_stats(mem_snapshots) if mem_snapshots else None
        stage_timings = compute_stage_timings(results) if args.timing_headers else None
        grouped = summarize_results_grouped(results)
        overall = grouped["overall"]
        rps = round(len(results) / wall_s, 2) if wall_s > 0 else 0.0
        timestamp = datetime.now(timezone.utc).isoformat()

        print("\n==================== HTTP SUITE SUMMARY ====================")
        print(
            f"Passed: {overall['passed']}/{overall['count']} | Failed: {overall['failed']} | "
            f"Wall: {wall_s:.2f}s | Throughput: {rps:.2f} req/s"
        )
        if mem_stats and mem_stats.get("hwm_mb") is not None:
            print(
                f"Server Memory: idle={mem_stats.get('idle_mb')} MiB | "
                f"warm={mem_stats.get('warm_mb')} MiB | peak={mem_stats.get('peak_mb')} MiB | "
                f"VmHWM={mem_stats.get('hwm_mb')} MiB"
            )
        print(
            f"Latency: min={overall['min_ms']:.2f}ms mean={overall['mean_ms']:.2f}ms "
            f"p50={overall['p50_ms']:.2f}ms p90={overall['p90_ms']:.2f}ms "
            f"p95={overall['p95_ms']:.2f}ms p99={overall['p99_ms']:.2f}ms max={overall['max_ms']:.2f}ms"
        )
        print_table("By Category", grouped["by_category"])
        print_table("By Profile", grouped["by_profile"])

        report: dict[str, Any] = {
            "schema_version": 2,
            "mode": "single",
            "suite_name": suite_name,
            "target": base_url,
            "preset": preset,
            "timestamp": timestamp,
            "cache_mode": args.cache_mode,
            "tile_cache_mb": tile_cache_mb,
            "timing_headers": args.timing_headers,
            "keep_alive": args.keep_alive,
            "hash_output": args.hash_output,
            "workers": args.workers,
            "threads": args.server_threads,
            "trials": args.trials,
            "warmup": effective_warmup,
            "seed": args.seed,
            "wall_time_secs": wall_s,
            "routes_per_sec": rps,
            "server_memory_mb": mem_stats,
            "stage_timings": stage_timings,
            "overall": overall,
            "by_category": grouped["by_category"],
            "by_profile": grouped["by_profile"],
            "by_distance_bucket": grouped["by_distance_bucket"],
            "by_route": aggregate_by_route_id(results),
            "results": results,
        }

        comparison: dict[str, Any] | None = None
        if args.compare is not None:
            baseline = json.loads(args.compare.read_text(encoding="utf-8"))
            comparison = compare_reports(
                baseline,
                report,
                regression_threshold_pct=args.regression_threshold_pct,
                exact_parity=args.strict_parity,
                seed=args.seed,
            )
            report["comparison"] = comparison
            print(f"\n=== Comparison vs {args.compare} ===")
            print(format_comparison(comparison["overall"]))
            print(
                f"Parity diffs: {comparison['parity_total']} | "
                f"missing={len(comparison['missing_ids'])} extra={len(comparison['extra_ids'])} | "
                f"status_regressions={len(comparison['status_regressions'])}"
            )
            for d in comparison["parity_diffs"][:20]:
                print(
                    f"  DIFF [{d['id']}] {d['field']}: {d['baseline']} -> {d['candidate']}"
                )

        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(report, indent=2), encoding="utf-8")
            print(f"\nWrote JSON report to {args.out}")

        if args.markdown_out is not None:
            md = render_markdown_report(report, comparison)
            args.markdown_out.parent.mkdir(parents=True, exist_ok=True)
            args.markdown_out.write_text(md, encoding="utf-8")
            print(f"Wrote Markdown report to {args.markdown_out}")

        exit_code = 1 if overall["failed"] > 0 else 0
        if comparison is not None and gates_failed(args, comparison):
            exit_code = 1
        return report, fails, exit_code
    finally:
        if server is not None:
            server.stop()
            shutil.rmtree(server.tmp_dir, ignore_errors=True)


# ---------------------------------------------------------------------------
# Head-to-head interleaved A/B execution
# ---------------------------------------------------------------------------


@dataclass
class ABTarget:
    label: str
    base_url: str
    server: ServerProcess | None = None
    sampler: ProcessMemorySampler | None = None
    mem_snapshots: list[dict[str, Any]] | None = None


def run_ab_comparison(
    args: argparse.Namespace,
    cases: list[dict[str, Any]],
    suite_name: str,
    preset: str | None,
    shuffle_seed: int | None,
    warmup_cases: list[dict[str, Any]],
) -> tuple[dict[str, Any], int, int]:
    bin_mode = args.baseline_bin is not None and args.candidate_bin is not None
    effective_warmup: int | str = 0 if args.cache_mode == "cold-process" else args.warmup
    tile_cache_mb: int | None = (
        (0 if args.cache_mode == "tile-disabled" else args.tile_cache_mb) if bin_mode else None
    )
    targets: list[ABTarget] = []
    try:
        if bin_mode:
            for label, binary, profiles in (
                ("baseline", args.baseline_bin, args.baseline_profiles or args.profiles),
                ("candidate", args.candidate_bin, args.profiles),
            ):
                server = start_local_server(
                    binary.resolve(),
                    args.segments.resolve(),
                    profiles.resolve(),
                    args.server_threads,
                    max(1, int(args.timeout_secs)),
                    tile_cache_mb=tile_cache_mb,
                    timing_headers=args.timing_headers,
                )
                sampler = ProcessMemorySampler(server.proc.pid)
                sampler.mark_idle()
                targets.append(ABTarget(label, server.base_url, server, sampler, []))
        else:
            targets = [
                ABTarget("baseline", str(args.baseline_url).rstrip("/")),
                ABTarget("candidate", str(args.candidate_url).rstrip("/")),
            ]

        kwargs = dict(
            keep_alive=args.keep_alive,
            timing_headers=args.timing_headers,
            hash_output=args.hash_output,
        )

        # Warm both servers independently.
        if warmup_cases and args.cache_mode != "cold-process":
            if not args.quiet:
                print(f"Warming up both targets on {len(warmup_cases)} routes (workers={args.workers})...")
            for target in targets:
                if args.workers <= 1:
                    for c in warmup_cases:
                        run_one(target.base_url, c, args.timeout_secs, **kwargs)
                else:
                    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
                        list(
                            pool.map(
                                lambda c, url=target.base_url: run_one(url, c, args.timeout_secs, **kwargs),
                                warmup_cases,
                            )
                        )
        for target in targets:
            if target.sampler is not None:
                target.sampler.mark_warm()

        total_requests = len(cases) * args.trials * 2
        if not args.quiet:
            print(
                f"Running interleaved A/B suite `{suite_name}`: {len(cases)} routes x {args.trials} trials "
                f"x 2 targets = {total_requests} requests "
                f"(baseline={targets[0].base_url}, candidate={targets[1].base_url})"
            )

        t0 = time.perf_counter()
        all_results: list[dict[str, Any]] = []
        fails = 0
        processed = 0
        stop_fast = False

        def record(r: dict[str, Any]) -> None:
            nonlocal fails, processed, stop_fast
            all_results.append(r)
            processed += 1
            if not r["ok"]:
                fails += 1
                if not args.quiet:
                    print(
                        f"FAIL [{r['role']} {r['id']}] ({r['category']}, {r['profile']}): {r['error']}",
                        file=sys.stderr,
                    )
                if args.fail_fast:
                    stop_fast = True
            if not args.quiet and (processed % 100 == 0 or processed == total_requests):
                print(
                    f"Progress: {processed}/{total_requests} ({fails} failed) "
                    f"[{time.perf_counter() - t0:.1f}s]"
                )

        for trial in range(args.trials):
            if stop_fast:
                break
            if args.cache_mode == "cold-process" and trial > 0 and bin_mode:
                for target in targets:
                    assert target.server is not None
                    if target.sampler is not None:
                        if target.mem_snapshots is None:
                            target.mem_snapshots = []
                        target.mem_snapshots.append(target.sampler.stop())
                        target.sampler = None
                    target.server.stop()
                    shutil.rmtree(target.server.tmp_dir, ignore_errors=True)
                    baseline = target.label == "baseline"
                    target.server = start_local_server(
                        (args.baseline_bin if baseline else args.candidate_bin).resolve(),
                        args.segments.resolve(),
                        ((args.baseline_profiles if baseline else None) or args.profiles).resolve(),
                        args.server_threads,
                        max(1, int(args.timeout_secs)),
                        tile_cache_mb=tile_cache_mb,
                        timing_headers=args.timing_headers,
                    )
                    target.base_url = target.server.base_url
                    target.sampler = ProcessMemorySampler(target.server.proc.pid)
                    target.sampler.mark_idle()
                    target.sampler.mark_warm()

            order = (
                deterministic_shuffle(cases, int(shuffle_seed) + trial * 1_000_003)
                if shuffle_seed is not None
                else list(cases)
            )
            for round_idx, case in enumerate(order):
                if stop_fast:
                    break
                # Deterministic randomized AB/BA order per route/trial.
                ab_key = f"{args.seed}:{trial}:{round_idx}:{case.get('id')}".encode("utf-8")
                baseline_first = (hashlib.sha256(ab_key).digest()[0] % 2) == 0
                pair = [targets[0], targets[1]] if baseline_first else [targets[1], targets[0]]
                for target in pair:
                    if stop_fast:
                        break
                    r = run_one(
                        target.base_url,
                        case,
                        args.timeout_secs,
                        trial=trial,
                        round_idx=round_idx,
                        role=target.label,
                        **kwargs,
                    )
                    record(r)

        wall_s = time.perf_counter() - t0
        timestamp = datetime.now(timezone.utc).isoformat()

        # Build per-target reports.
        def build_target_report(target: ABTarget) -> dict[str, Any]:
            res = [r for r in all_results if r.get("role") == target.label]
            if target.sampler is not None:
                if target.mem_snapshots is None:
                    target.mem_snapshots = []
                target.mem_snapshots.append(target.sampler.stop())
                target.sampler = None
            mem = aggregate_memory_stats(target.mem_snapshots) if target.mem_snapshots else None
            grouped = summarize_results_grouped(res)
            # Requests alternate between the targets, so each one's time is only its own requests.
            busy_s = sum(r["latency_ms"] for r in res) / 1000.0
            rps = round(len(res) / busy_s, 2) if busy_s > 0 else 0.0
            return {
                "schema_version": 2,
                "mode": "single",
                "label": target.label,
                "suite_name": suite_name,
                "target": target.base_url,
                "preset": preset,
                "timestamp": timestamp,
                "cache_mode": args.cache_mode,
                "tile_cache_mb": tile_cache_mb,
                "timing_headers": args.timing_headers,
                "keep_alive": args.keep_alive,
                "hash_output": args.hash_output,
                "workers": 1,
                "threads": args.server_threads,
                "trials": args.trials,
                "warmup": effective_warmup,
                "seed": args.seed,
                "wall_time_secs": busy_s,
                "routes_per_sec": rps,
                "server_memory_mb": mem,
                "stage_timings": compute_stage_timings(res) if args.timing_headers else None,
                "overall": grouped["overall"],
                "by_category": grouped["by_category"],
                "by_profile": grouped["by_profile"],
                "by_distance_bucket": grouped["by_distance_bucket"],
                "by_route": aggregate_by_route_id(res),
                "results": res,
            }

        baseline_report = build_target_report(targets[0])
        candidate_report = build_target_report(targets[1])
        comparison = compare_reports(
            baseline_report,
            candidate_report,
            regression_threshold_pct=args.regression_threshold_pct,
            exact_parity=args.strict_parity,
            seed=args.seed,
        )

        combined: dict[str, Any] = {
            "schema_version": 2,
            "mode": "ab",
            "suite_name": suite_name,
            "baseline_label": str(targets[0].base_url),
            "candidate_label": str(targets[1].base_url),
            "preset": preset,
            "timestamp": timestamp,
            "cache_mode": args.cache_mode,
            "tile_cache_mb": tile_cache_mb,
            "timing_headers": args.timing_headers,
            "keep_alive": args.keep_alive,
            "hash_output": args.hash_output,
            "threads": args.server_threads,
            "trials": args.trials,
            "warmup": effective_warmup,
            "seed": args.seed,
            "wall_time_secs": wall_s,
            "routes_per_sec": round(len(all_results) / wall_s, 2) if wall_s > 0 else 0.0,
            "overall": candidate_report["overall"],
            "by_category": candidate_report["by_category"],
            "by_profile": candidate_report["by_profile"],
            "by_distance_bucket": candidate_report["by_distance_bucket"],
            "baseline": baseline_report,
            "candidate": candidate_report,
            "comparison": comparison,
            "results": all_results,
        }

        print("\n==================== INTERLEAVED A/B SUMMARY ====================")
        print(
            f"Baseline: {targets[0].base_url} | Candidate: {targets[1].base_url}"
        )
        print(
            f"Routes: {comparison['counts']['paired_routes']} paired | "
            f"Baseline pass {baseline_report['overall']['passed']}/{baseline_report['overall']['count']} | "
            f"Candidate pass {candidate_report['overall']['passed']}/{candidate_report['overall']['count']}"
        )
        print(f"Overall: {format_comparison(comparison['overall'])}")
        print(
            f"Parity diffs: {comparison['parity_total']} | "
            f"missing={len(comparison['missing_ids'])} extra={len(comparison['extra_ids'])} | "
            f"status_regressions={len(comparison['status_regressions'])} | "
            f"status_fixes={len(comparison['status_fixes'])}"
        )
        for d in comparison["parity_diffs"][:20]:
            print(f"  DIFF [{d['id']}] {d['field']}: {d['baseline']} -> {d['candidate']}")

        if args.out is not None:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(json.dumps(combined, indent=2), encoding="utf-8")
            print(f"\nWrote JSON report to {args.out}")

        if args.markdown_out is not None:
            md = render_markdown_report(combined, comparison)
            args.markdown_out.parent.mkdir(parents=True, exist_ok=True)
            args.markdown_out.write_text(md, encoding="utf-8")
            print(f"Wrote Markdown report to {args.markdown_out}")

        exit_code = 1 if (fails > 0 or comparison["status_regressions"]) else 0
        if gates_failed(args, comparison):
            exit_code = 1
        return combined, fails, exit_code
    finally:
        for target in targets:
            if target.server is not None:
                target.server.stop()
                shutil.rmtree(target.server.tmp_dir, ignore_errors=True)


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    ap = build_arg_parser()
    args = ap.parse_args(argv)

    try:
        suite = json.loads(args.suite.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as e:
        print(f"Failed to load suite {args.suite}: {e}", file=sys.stderr)
        return 2

    if args.list_presets:
        presets = list_presets(suite)
        print(f"Presets for {args.suite}:")
        for name, meta in presets.items():
            count = meta.get("count")
            alias = meta.get("alias")
            desc = meta.get("description", "")
            alias_txt = f" (alias -> {alias})" if alias else ""
            count_txt = f"{count if count is not None else 'all'} routes"
            print(f"  {name:<10} {count_txt:<12} {desc}{alias_txt}")
        return 0

    # Validate A/B flags.
    ab_bin_any = args.baseline_bin is not None or args.candidate_bin is not None
    ab_url_any = args.baseline_url is not None or args.candidate_url is not None
    if ab_bin_any and not (args.baseline_bin is not None and args.candidate_bin is not None):
        ap.error("--baseline-bin and --candidate-bin must be supplied together")
    if ab_url_any and not (args.baseline_url is not None and args.candidate_url is not None):
        ap.error("--baseline-url and --candidate-url must be supplied together")
    if ab_bin_any and ab_url_any:
        ap.error("cannot combine binary A/B mode with URL A/B mode")
    if args.strict_parity and not args.hash_output:
        ap.error("--strict-parity compares hashes; remove --no-hash-output")
    args.fail_on_parity = args.fail_on_parity or args.strict_parity
    if (args.fail_on_regression or args.fail_on_parity) and not (args.compare or ab_bin_any or ab_url_any):
        ap.error(
            "--fail-on-regression, --fail-on-parity and --strict-parity need a baseline: "
            "--compare, --baseline-bin/--candidate-bin or --baseline-url/--candidate-url"
        )

    if args.limit is not None and not (args.preset or args.stratified is not None or args.category):
        print(
            "Warning: --limit is being used without --preset, --stratified, or --category; "
            "the selected subset is not stratified.",
            file=sys.stderr,
        )

    shuffle_seed: int | None
    try:
        shuffle_seed = _shuffle_seed(args)
    except SystemExit as e:
        print(str(e), file=sys.stderr)
        return 2

    routes: list[dict[str, Any]] = suite.get("routes", [])
    preset_name: str | None = args.preset
    if args.preset:
        try:
            selected = resolve_preset(suite, args.preset)
        except ValueError as e:
            print(f"Error: {e}", file=sys.stderr)
            return 2
        cases = filter_cases(selected, args.category, args.profile, args.tag)
    elif args.stratified is not None:
        filtered = filter_cases(routes, args.category, args.profile, args.tag)
        cases = stratified_sample(filtered, args.stratified, seed=args.seed)
    else:
        cases = filter_cases(routes, args.category, args.profile, args.tag)

    if args.offset:
        cases = cases[args.offset :]
    if args.limit is not None:
        cases = cases[: args.limit]
    if shuffle_seed is not None:
        cases = deterministic_shuffle(cases, shuffle_seed)
    if args.id_prefix:
        cases = [{**c, "id": f"{args.id_prefix}{c['id']}"} for c in cases]

    if not cases:
        print("No routes matched filters.", file=sys.stderr)
        return 1

    warmup_cases = resolve_warmup_cases(cases, args.warmup)
    if args.cache_mode == "cold-process":
        if args.warmup != 0:
            print(
                "Warning: --warmup is suppressed under --cache-mode cold-process; recording warmup=0.",
                file=sys.stderr,
            )
        warmup_cases = []

    if (ab_bin_any or ab_url_any) and args.workers > 1:
        print(
            f"Warning: --workers {args.workers} is ignored during A/B measurement "
            "(requests run sequentially in interleaved AB/BA order).",
            file=sys.stderr,
        )
    if args.cache_mode == "tile-disabled" and (args.url is not None or ab_url_any):
        print(
            "Warning: --cache-mode tile-disabled cannot override tile cache on external "
            "URL server(s); start them with --tile-cache-mb 0.",
            file=sys.stderr,
        )

    if ab_bin_any or ab_url_any:
        _, _, code = run_ab_comparison(args, cases, suite.get("name", "route-suite"), preset_name, shuffle_seed, warmup_cases)
        return code
    _, _, code = run_single_target(args, cases, suite.get("name", "route-suite"), preset_name, shuffle_seed, warmup_cases)
    return code


if __name__ == "__main__":
    sys.exit(main())
