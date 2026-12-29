#!/usr/bin/env python3
"""Shared statistics, preset selection, hashing, memory sampling and Markdown reporting
utilities for BRouter benchmark scripts.

Standard-library only (no third-party dependencies).
"""

from __future__ import annotations

import hashlib
import json
import math
import random
import re
import statistics
import subprocess
import threading
import time
from collections import defaultdict
from pathlib import Path
from typing import Any, Callable, Sequence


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


def _normalize_pairs(pairs: Iterable[Any]) -> list[tuple[float, float]]:
    out: list[tuple[float, float]] = []
    for item in pairs:
        try:
            if isinstance(item, dict):
                base = item.get("baseline", item.get("base", item.get("java")))
                cand = item.get("candidate", item.get("cand", item.get("rust")))
            else:
                base, cand = item[0], item[1]
            b = float(base)
            c = float(cand)
        except (TypeError, ValueError, IndexError, KeyError):
            continue
        if not (math.isfinite(b) and math.isfinite(c)) or b <= 0:
            continue
        out.append((b, c))
    return out


def _sign_test_p(diffs: Sequence[float]) -> float:
    """Exact two-sided sign test p-value (normal approximation for n > 1000)."""
    nz = [d for d in diffs if d != 0.0]
    n = len(nz)
    if n == 0:
        return 1.0
    pos = sum(1 for d in nz if d > 0)
    neg = n - pos
    k = min(pos, neg)
    if n <= 1000:
        tail = sum(math.comb(n, i) for i in range(0, k + 1)) / (2.0**n)
        return min(1.0, 2.0 * tail)
    # Normal approximation with continuity correction.
    mean = n / 2.0
    sd = math.sqrt(n / 4.0)
    if sd == 0:
        return 1.0
    z = (abs(k - mean) - 0.5) / sd
    return min(1.0, math.erfc(-z / math.sqrt(2.0)))


def _wilcoxon_signed_rank_p(diffs: Sequence[float]) -> float:
    """Two-sided Wilcoxon signed-rank p-value (normal approximation, tie-corrected)."""
    nz = [d for d in diffs if d != 0.0]
    n = len(nz)
    if n == 0:
        return 1.0
    abs_sorted = sorted(abs(d) for d in nz)
    # Average ranks for ties.
    ranks: dict[float, float] = {}
    i = 0
    while i < n:
        j = i
        while j + 1 < n and abs_sorted[j + 1] == abs_sorted[i]:
            j += 1
        avg_rank = (i + 1 + j + 1) / 2.0
        ranks[abs_sorted[i]] = avg_rank
        i = j + 1
    w_plus = sum(ranks[abs(d)] for d in nz if d > 0)
    mean = n * (n + 1) / 4.0
    # Variance with tie correction.
    tie_counts = defaultdict(int)
    for v in abs_sorted:
        tie_counts[v] += 1
    tie_term = sum(t * (t * t - 1) for t in tie_counts.values())
    var = (n * (n + 1) * (2 * n + 1) - tie_term) / 24.0
    if var <= 0:
        return 1.0
    z = (w_plus - mean) / math.sqrt(var)
    return min(1.0, math.erfc(abs(z) / math.sqrt(2.0)))


def paired_bootstrap_ci(
    pairs: Iterable[Any],
    n_resamples: int = 3000,
    seed: int = 42,
    alpha: float = 0.05,
) -> dict[str, Any]:
    """Paired bootstrap confidence interval + sign-test / Wilcoxon p-values.

    ``pairs`` is a sequence of ``(baseline_ms, candidate_ms)`` tuples (or dicts
    with ``baseline``/``candidate`` keys). Positive percentage deltas mean the
    candidate is slower (regression); negative means faster (speedup).
    """
    norm = _normalize_pairs(pairs)
    n = len(norm)
    empty: dict[str, Any] = {
        "n": n,
        "pct_delta": None,
        "delta_ms": None,
        "ci_low_pct": None,
        "ci_high_pct": None,
        "ci_low_ms": None,
        "ci_high_ms": None,
        "p_value": None,
        "sign_test_p": None,
        "wilcoxon_p_value": None,
        "speedup": None,
        "alpha": alpha,
        "n_resamples": n_resamples,
    }
    if n == 0:
        return empty

    pcts = [(c / b - 1.0) * 100.0 for b, c in norm]
    deltas = [c - b for b, c in norm]
    pct_delta = statistics.median(pcts)
    delta_ms = statistics.median(deltas)
    base_med = statistics.median([b for b, _ in norm])
    cand_med = statistics.median([c for _, c in norm])
    speedup = (cand_med / base_med) if base_med > 0 else None

    empty["pct_delta"] = pct_delta
    empty["delta_ms"] = delta_ms
    empty["speedup"] = speedup
    if n < 2:
        return empty

    rng = random.Random(seed)
    boot_pct: list[float] = []
    boot_delta: list[float] = []
    for _ in range(max(1, n_resamples)):
        sample = [norm[rng.randrange(n)] for _ in range(n)]
        boot_pct.append(statistics.median([(c / b - 1.0) * 100.0 for b, c in sample]))
        boot_delta.append(statistics.median([c - b for b, c in sample]))
    boot_pct.sort()
    boot_delta.sort()
    lo_p = quantile(boot_pct, alpha / 2.0 * 100.0)
    hi_p = quantile(boot_pct, (1.0 - alpha / 2.0) * 100.0)
    lo_m = quantile(boot_delta, alpha / 2.0 * 100.0)
    hi_m = quantile(boot_delta, (1.0 - alpha / 2.0) * 100.0)

    sign_p = _sign_test_p(deltas)
    wilcoxon_p = _wilcoxon_signed_rank_p(deltas)
    empty.update(
        {
            "ci_low_pct": lo_p,
            "ci_high_pct": hi_p,
            "ci_low_ms": lo_m,
            "ci_high_ms": hi_m,
            "p_value": sign_p,
            "sign_test_p": sign_p,
            "wilcoxon_p_value": wilcoxon_p,
        }
    )
    return empty


def classify_change(
    pct_delta: float | None,
    ci_low: float | None,
    ci_high: float | None,
    p_value: float | None,
    threshold_pct: float = 5.0,
) -> str:
    """Classify a paired comparison into speedup / regression / noise."""
    if (
        pct_delta is None
        or ci_low is None
        or ci_high is None
        or p_value is None
        or not all(math.isfinite(x) for x in (pct_delta, ci_low, ci_high, p_value))
    ):
        return "insufficient_data"
    if p_value < 0.05 and ci_high < 0.0 and pct_delta <= -abs(threshold_pct):
        return "significant_speedup"
    if p_value < 0.05 and ci_low > 0.0 and pct_delta >= abs(threshold_pct):
        return "significant_regression"
    return "within_noise"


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


BUILTIN_PRESETS: dict[str, dict[str, Any]] = {
    "smoke": {
        "count": 20,
        "seed": 7,
        "description": "Fast 20-route stratified smoke check across all categories & profiles",
    },
    "quick": {
        "count": 100,
        "seed": 42,
        "description": "100-route stratified quick benchmark",
    },
    "fast": {"alias": "quick", "description": "Alias for quick"},
    "medium": {
        "count": 400,
        "seed": 42,
        "description": "400-route stratified medium benchmark",
    },
    "full": {
        "count": None,
        "seed": 42,
        "description": "Complete route corpus",
    },
}


def _resolve_alias(config: Any, presets: dict[str, Any], name: str) -> tuple[str, Any]:
    seen: set[str] = set()
    cur_name = name
    cur_cfg = config
    while isinstance(cur_cfg, str) or (isinstance(cur_cfg, dict) and "alias" in cur_cfg):
        if cur_name in seen:
            raise ValueError(f"Preset alias cycle involving {cur_name!r}")
        seen.add(cur_name)
        target = cur_cfg if isinstance(cur_cfg, str) else str(cur_cfg["alias"])
        if target not in presets:
            raise ValueError(f"Preset {cur_name!r} aliases unknown preset {target!r}")
        cur_name = target
        cur_cfg = presets[target]
    return cur_name, cur_cfg


def _preset_aliases(presets: dict[str, Any]) -> dict[str, str]:
    """Collect alias -> canonical preset name mappings (string, alias field, aliases list)."""
    aliases: dict[str, str] = {}
    for name, cfg in presets.items():
        if isinstance(cfg, str):
            aliases.setdefault(name, cfg)
        elif isinstance(cfg, dict):
            if "alias" in cfg:
                aliases.setdefault(name, str(cfg["alias"]))
            for alias in cfg.get("aliases") or []:
                aliases.setdefault(str(alias), name)
    return aliases


def list_presets(suite_data: dict[str, Any]) -> dict[str, dict[str, Any]]:
    """Return a name -> metadata mapping of available presets (suite + builtins)."""
    out: dict[str, dict[str, Any]] = {}
    suite_presets = suite_data.get("presets") if isinstance(suite_data, dict) else None
    source = suite_presets if isinstance(suite_presets, dict) and suite_presets else BUILTIN_PRESETS
    for name in sorted(source.keys()):
        cfg = source[name]
        direct_alias: str | None = None
        if isinstance(cfg, str):
            direct_alias = cfg
        elif isinstance(cfg, dict) and "alias" in cfg:
            direct_alias = str(cfg["alias"])
        try:
            _, resolved = _resolve_alias(cfg, source, name)
        except ValueError:
            resolved = cfg
        meta: dict[str, Any] = {"description": "", "count": None, "alias": direct_alias}
        if isinstance(resolved, str):
            meta["alias"] = direct_alias or resolved
        elif isinstance(resolved, dict):
            meta["description"] = str(resolved.get("description", ""))
            meta["count"] = resolved.get("count", resolved.get("limit", resolved.get("sample_size")))
            if "alias" in resolved and meta["alias"] is None:
                meta["alias"] = resolved["alias"]
        elif isinstance(resolved, list):
            meta["count"] = len(resolved)
        elif isinstance(resolved, int):
            meta["count"] = resolved
        if isinstance(cfg, dict) and cfg.get("description"):
            meta["description"] = str(cfg["description"])
        elif direct_alias and not meta["description"]:
            meta["description"] = f"Alias for {direct_alias}"
        out[name] = meta
        if isinstance(cfg, dict):
            for alias in cfg.get("aliases") or []:
                alias_name = str(alias)
                if alias_name in source or alias_name in out:
                    continue
                out[alias_name] = {
                    "description": f"Alias for {name}",
                    "count": meta["count"],
                    "alias": name,
                }
    return out


def _resolve_preset_config(
    presets: dict[str, Any], preset_name: str
) -> tuple[str, Any]:
    if preset_name in presets:
        return _resolve_alias(presets[preset_name], presets, preset_name)
    aliases = _preset_aliases(presets)
    if preset_name in aliases:
        target = aliases[preset_name]
        if target in presets:
            return _resolve_alias(presets[target], presets, target)
    raise ValueError(
        f"Unknown preset {preset_name!r}. Available: {', '.join(sorted(presets.keys()))}"
    )


def resolve_preset(suite_data: dict[str, Any], preset_name: str) -> list[dict[str, Any]]:
    """Resolve a named preset to a deterministic list of route cases.

    Supports schema v2 top-level ``presets`` maps (including string/``alias``
    aliases and ``aliases: ["fast"]`` declarations such as ``fast -> quick``)
    and falls back to built-in deterministic stratified presets for older v1
    suites without ``presets``.
    """
    routes: list[dict[str, Any]] = list(suite_data.get("routes", []))
    suite_presets = suite_data.get("presets")
    if isinstance(suite_presets, dict) and suite_presets:
        presets = suite_presets
    else:
        presets = BUILTIN_PRESETS
    try:
        _, cfg = _resolve_preset_config(presets, preset_name)
    except ValueError:
        if presets is not BUILTIN_PRESETS and preset_name in BUILTIN_PRESETS:
            presets = BUILTIN_PRESETS
            _, cfg = _resolve_preset_config(presets, preset_name)
        else:
            raise
    seed = 42
    description = ""

    ids: list[str] | None = None
    categories: set[str] | None = None
    profiles: set[str] | None = None
    tags: set[str] | None = None
    count: int | None = None
    strategy = "stratified"

    if isinstance(cfg, int):
        count = cfg
    elif isinstance(cfg, list):
        ids = [str(x) for x in cfg]
    elif isinstance(cfg, dict):
        seed = int(cfg.get("seed", 42))
        description = str(cfg.get("description", ""))
        raw_ids = cfg.get("ids", cfg.get("route_ids", cfg.get("routes")))
        if raw_ids is not None and not cfg.get("all"):
            ids = [str(x) for x in raw_ids]
        elif cfg.get("all"):
            ids = None
        if cfg.get("categories") is not None:
            categories = {str(x) for x in cfg.get("categories", [])}
        elif cfg.get("category") is not None:
            categories = {str(cfg["category"])}
        if cfg.get("profiles") is not None:
            profiles = {str(x) for x in cfg.get("profiles", [])}
        elif cfg.get("profile") is not None:
            profiles = {str(cfg["profile"])}
        if cfg.get("tags") is not None:
            tags = {str(x) for x in cfg.get("tags", [])}
        if cfg.get("count", cfg.get("limit", cfg.get("sample_size"))) is not None:
            count = int(cfg.get("count", cfg.get("limit", cfg.get("sample_size"))))
        strategy = str(cfg.get("strategy", "stratified")).lower()
    elif cfg is None:
        count = None

    selected = routes
    if ids is not None:
        by_id = {str(r.get("id")): r for r in routes}
        selected = [by_id[i] for i in ids if i in by_id]
    if categories is not None:
        selected = [r for r in selected if str(r.get("category")) in categories]
    if profiles is not None:
        selected = [r for r in selected if str(r.get("profile")) in profiles]
    if tags is not None:
        selected = [r for r in selected if tags.intersection(r.get("tags", []))]
    if count is not None and ids is None:
        if count <= 0:
            return []
        if count >= len(selected):
            return list(selected)
        if strategy in ("head", "first", "slice"):
            return list(selected[:count])
        return stratified_sample(selected, count, seed=seed)
    return list(selected)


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


def aggregate_by_route_id(results: Sequence[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    """Aggregate multi-trial records per route ID (median latency + pass rate)."""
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
        lats = [float(r.get("latency_ms", 0.0)) for r in rows]
        first = ok_rows[0] if ok_rows else rows[0]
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
        aggregated[rid] = rec
    return aggregated


def _comparison_stats_from_pairs(pairs: list[tuple[float, float]], threshold: float) -> dict[str, Any]:
    if not pairs:
        return {
            "n": 0,
            "baseline_median_ms": None,
            "candidate_median_ms": None,
            "pct_delta": None,
            "delta_ms": None,
            "ci_low_pct": None,
            "ci_high_pct": None,
            "ci_low_ms": None,
            "ci_high_ms": None,
            "p_value": None,
            "wilcoxon_p_value": None,
            "classification": "insufficient_data",
        }
    boot = paired_bootstrap_ci(pairs)
    base_med = statistics.median([b for b, _ in pairs])
    cand_med = statistics.median([c for _, c in pairs])
    classification = classify_change(
        boot["pct_delta"],
        boot["ci_low_pct"],
        boot["ci_high_pct"],
        boot["p_value"],
        threshold_pct=threshold,
    )
    return {
        "n": len(pairs),
        "baseline_median_ms": base_med,
        "candidate_median_ms": cand_med,
        "pct_delta": boot["pct_delta"],
        "delta_ms": boot["delta_ms"],
        "ci_low_pct": boot["ci_low_pct"],
        "ci_high_pct": boot["ci_high_pct"],
        "ci_low_ms": boot["ci_low_ms"],
        "ci_high_ms": boot["ci_high_ms"],
        "p_value": boot["p_value"],
        "wilcoxon_p_value": boot["wilcoxon_p_value"],
        "classification": classification,
    }


def compare_reports(
    baseline: dict[str, Any],
    candidate: dict[str, Any],
    regression_threshold_pct: float = 5.0,
    exact_parity: bool = False,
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

    status_regressions: list[dict[str, Any]] = []
    status_fixes: list[dict[str, Any]] = []
    parity_diffs: list[dict[str, Any]] = []
    route_pairs: list[dict[str, Any]] = []
    latency_pairs: list[tuple[float, float]] = []

    int_fields = ["distance_m", "ascend_m", "plain_ascend_m", "cost", "voice_hints", "track_points"]
    float_fields = ["time_s", "energy_j"]

    for rid in common_ids:
        b = base_map[rid]
        c = cand_map[rid]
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
            for field in ("geometry_sha256",):
                bv = b.get(field)
                cv = c.get(field)
                if (bv is not None or cv is not None) and bv != cv:
                    parity_diffs.append({**meta, "field": field, "baseline": bv, "candidate": cv})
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

    overall = _comparison_stats_from_pairs(latency_pairs, regression_threshold_pct)

    def grouped_comparison(key: str) -> dict[str, Any]:
        groups: dict[str, list[tuple[float, float]]] = defaultdict(list)
        for rp in route_pairs:
            groups[str(rp.get(key, ""))].append((rp["baseline_ms"], rp["candidate_ms"]))
        return {
            name: _comparison_stats_from_pairs(pairs, regression_threshold_pct)
            for name, pairs in sorted(groups.items())
        }

    by_distance: dict[str, list[tuple[float, float]]] = defaultdict(list)
    for rp in route_pairs:
        by_distance[distance_bucket(float(rp.get("distance_m", 0) or 0))].append(
            (rp["baseline_ms"], rp["candidate_ms"])
        )
    by_distance_bucket = {
        name: _comparison_stats_from_pairs(by_distance[name], regression_threshold_pct)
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
        "by_category": grouped_comparison("category"),
        "by_profile": grouped_comparison("profile"),
        "by_distance_bucket": by_distance_bucket,
        "top_regressions": regressions[:10],
        "top_improvements": improvements[:10],
    }


_CLASS_BADGE = {
    "significant_speedup": "🟢 speedup",
    "significant_regression": "🔴 regression",
    "within_noise": "⚪ noise",
    "insufficient_data": "⚠️ insufficient data",
}


def _class_badge(status: str | None) -> str:
    return _CLASS_BADGE.get(status or "insufficient_data", "⚪ noise")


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
    if candidate_rep.get("workers") is not None and not is_ab:
        lines.append(f"| Client workers | {candidate_rep.get('workers')} |")
        lines.append(f"| Wall time (s) | {candidate_rep.get('wall_time_secs', 'n/a')} |")
        lines.append(f"| Throughput (req/s) | {candidate_rep.get('routes_per_sec', 'n/a')} |")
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
        status = ov.get("classification", "insufficient_data")
        lines.append("## Comparison")
        lines.append("")
        lines.append(
            f"**{_class_badge(status)}** — median latency change **{_fmt_pct(ov.get('pct_delta'))}** "
            f"(95% CI {_fmt_pct(ov.get('ci_low_pct'))} to {_fmt_pct(ov.get('ci_high_pct'))}, "
            f"p={_fmt_num(ov.get('p_value'), 4)})"
        )
        lines.append("")
        lines.append("| Metric | Baseline | Candidate | Δ% | Δ ms | 95% CI (Δ%) | p-value | Status |")
        lines.append("|---|---|---|---|---|---|---|---|")
        lines.append(
            f"| Overall ({ov.get('n', 0)} paired) | "
            f"{_fmt_ms(ov.get('baseline_median_ms'))} | "
            f"{_fmt_ms(ov.get('candidate_median_ms'))} | "
            f"{_fmt_pct(ov.get('pct_delta'))} | "
            f"{_fmt_num(ov.get('delta_ms'), 2)} | "
            f"[{_fmt_pct(ov.get('ci_low_pct'))}, {_fmt_pct(ov.get('ci_high_pct'))}] | "
            f"{_fmt_num(ov.get('p_value'), 4)} | {_class_badge(status)} |"
        )
        lines.append("")

    def group_table(title: str, key: str, group_key_name: str) -> None:
        groups = candidate_rep.get(key)
        if not groups:
            if comparison and comparison.get(key):
                groups = {}
                for name, cstat in comparison[key].items():
                    groups[name] = {
                        "passed": 0,
                        "count": cstat.get("n", 0),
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
        lines.append(
            f"| {group_key_name} | Pass/Fail | p50 | p95 | p99 | IQR | Mean | Δ% | Status |"
        )
        lines.append("|---|---|---|---|---|---|---|---|---|")
        for name in sorted(groups.keys()):
            s = groups[name]
            cstat = cmp_groups.get(name, {}) if isinstance(cmp_groups, dict) else {}
            passed = s.get("passed")
            count = s.get("count", 0)
            fail = s.get("failed", (count - passed) if passed is not None else None)
            pass_fail = f"{passed}/{fail}" if passed is not None else "n/a"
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
            delta = _fmt_pct(cstat.get("pct_delta")) if cstat else "n/a"
            status_cell = _class_badge(cstat.get("classification")) if cstat else "—"
            lines.append(
                f"| {name} | {pass_fail} | {p50} | {p95} | {p99} | {iqr_s} | {mean} | "
                f"{delta} | {status_cell} |"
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
        lines.append(
            f"| Baseline | {_fmt_mem(bmem.get('idle_mb'))} | {_fmt_mem(bmem.get('warm_mb'))} | "
            f"{_fmt_mem(bmem.get('steady_median_mb'))} | {_fmt_mem(bmem.get('peak_mb'))} | "
            f"{_fmt_mem(bmem.get('hwm_mb'))} |"
        )
        lines.append(
            f"| Candidate | {_fmt_mem(cmem.get('idle_mb'))} | {_fmt_mem(cmem.get('warm_mb'))} | "
            f"{_fmt_mem(cmem.get('steady_median_mb'))} | {_fmt_mem(cmem.get('peak_mb'))} | "
            f"{_fmt_mem(cmem.get('hwm_mb'))} |"
        )
    else:
        mem = _extract_memory(candidate_rep)
        lines.append(
            f"| Target | {_fmt_mem(mem.get('idle_mb'))} | {_fmt_mem(mem.get('warm_mb'))} | "
            f"{_fmt_mem(mem.get('steady_median_mb'))} | {_fmt_mem(mem.get('peak_mb'))} | "
            f"{_fmt_mem(mem.get('hwm_mb'))} |"
        )
    lines.append("")

    # ---- Stage timings ----
    timings_sections: list[tuple[str, dict[str, Any]]] = []
    if is_ab and baseline_rep is not None and baseline_rep.get("stage_timings"):
        timings_sections.append(("Baseline", baseline_rep["stage_timings"]))
    if candidate_rep.get("stage_timings"):
        timings_sections.append(("Candidate" if is_ab else "Target", candidate_rep["stage_timings"]))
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
        if parity_total == 0 and not missing and not extra and not status_regs:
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
