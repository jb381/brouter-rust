#!/usr/bin/env node
/**
 * Compare two frontend performance JSON files (schema v2 structured or v1 flat)
 * or two WASM/UI bundle-size JSON files (schema "bundle-size-v1").
 *
 * Usage:
 *   node perf-compare.mjs --baseline baseline.json --current current.json \
 *     [--max-regression-pct 20] [--max-regression-abs-ms 15] \
 *     [--max-regression-abs-count 2] [--max-regression-abs-bytes 4096] \
 *     [--seed 42] [--fail-on-regression] [--markdown-out diff.md]
 *
 *   node perf-compare.mjs --bundle-before old-bundle.json --bundle-after new-bundle.json \
 *     [--max-regression-pct 20] [--max-regression-abs-bytes 4096] \
 *     [--fail-on-regression] [--markdown-out bundle-diff.md]
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const BOOTSTRAP_RESAMPLES = 2000;
export const DEFAULT_VERDICT_THRESHOLD_PCT = 5.0;

const MASK_64 = (1n << 64n) - 1n;
const SPLITMIX_INC = 0x9e3779b97f4a7c15n;
const SPLITMIX_MUL1 = 0xbf58476d1ce4e5b9n;
const SPLITMIX_MUL2 = 0x94d049bb133111ebn;
const EPS = 1e-9;

// Flat aliases emitted inside legacy v2 `metrics.canvas_and_overlays` mapped to
// their canonical nested keys to prevent double-counting.
const CANVAS_FLAT_ALIAS_TO_CANONICAL = Object.freeze({
  "canvas_and_overlays.pan_zoom_p95_ms": "canvas_and_overlays.pan_zoom.p95_ms",
  "canvas_and_overlays.pan_zoom_max_ms": "canvas_and_overlays.pan_zoom.max_ms",
  "canvas_and_overlays.squadrats_ingest_ms": "canvas_and_overlays.squadrats.ingest_ms",
  "canvas_and_overlays.squadrats_route_new_ms":
    "canvas_and_overlays.squadrats.route_new_ms",
  "canvas_and_overlays.squadrats_pan_zoom_p95_ms":
    "canvas_and_overlays.squadrats.pan_zoom_p95_ms",
  "canvas_and_overlays.squadrats_pan_zoom_max_ms":
    "canvas_and_overlays.squadrats.pan_zoom_max_ms",
  "canvas_and_overlays.poi_fetch_project_render_ms":
    "canvas_and_overlays.poi.fetch_project_render_ms",
  "canvas_and_overlays.poi_main_thread_max_gap_ms":
    "canvas_and_overlays.poi.main_thread_max_gap_ms",
  "canvas_and_overlays.poi_show_more_ms": "canvas_and_overlays.poi.show_more_ms",
});

const USAGE = `Usage: node perf-compare.mjs --baseline <a.json> --current <b.json> [options]
       node perf-compare.mjs --bundle-before <a.json> --bundle-after <b.json> [options]

Options:
  --baseline <file>                Baseline performance or bundle-size JSON
  --current <file>                 Current performance or bundle-size JSON
  --bundle-before <file>           Baseline bundle-size-v1 JSON
  --bundle-after <file>            Current bundle-size-v1 JSON
  --max-regression-pct <n>         Relative regression threshold in percent (default: 20)
  --max-regression-abs-ms <n>      Absolute threshold in ms for *_ms metrics (default: 15)
  --max-regression-abs-count <n>   Absolute threshold for count metrics (default: 2)
  --max-regression-abs-bytes <n>   Absolute threshold in bytes for byte metrics (default: 4096)
  --seed <n>                       Deterministic bootstrap PRNG seed (default: 42)
  --fail-on-regression             Exit nonzero if any compared metric regresses
  --markdown-out <file>            Write a GitHub-flavored Markdown comparison table
  --help, -h                       Show this help
`;

export function parseArgs(argv) {
  const opts = {
    baseline: null,
    current: null,
    bundleBefore: null,
    bundleAfter: null,
    maxRegressionPct: 20,
    maxRegressionAbsMs: 15,
    maxRegressionAbsCount: 2,
    maxRegressionAbsBytes: 4096,
    seed: 42,
    failOnRegression: false,
    markdownOut: null,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const nextValue = () => {
      const value = argv[i + 1];
      if (value === undefined || value.startsWith("--")) {
        throw new Error(`Missing value for ${arg}`);
      }
      i += 1;
      return value;
    };
    const eqIndex = arg.indexOf("=");
    const flag = eqIndex > 0 ? arg.slice(0, eqIndex) : arg;
    const inlineValue = eqIndex > 0 ? arg.slice(eqIndex + 1) : undefined;
    const valueFor = () => (inlineValue !== undefined ? inlineValue : nextValue());
    const nonNegativeNumber = (name) => {
      const parsed = Number(valueFor());
      if (!Number.isFinite(parsed) || parsed < 0) {
        throw new Error(`${name} must be a non-negative number`);
      }
      return parsed;
    };

    switch (flag) {
      case "--baseline":
        opts.baseline = valueFor();
        break;
      case "--current":
        opts.current = valueFor();
        break;
      case "--bundle-before":
        opts.bundleBefore = valueFor();
        break;
      case "--bundle-after":
        opts.bundleAfter = valueFor();
        break;
      case "--max-regression-pct":
        opts.maxRegressionPct = nonNegativeNumber("--max-regression-pct");
        break;
      case "--max-regression-abs-ms":
        opts.maxRegressionAbsMs = nonNegativeNumber("--max-regression-abs-ms");
        break;
      case "--max-regression-abs-count":
        opts.maxRegressionAbsCount = nonNegativeNumber("--max-regression-abs-count");
        break;
      case "--max-regression-abs-bytes":
        opts.maxRegressionAbsBytes = nonNegativeNumber("--max-regression-abs-bytes");
        break;
      case "--seed": {
        const parsed = Number.parseInt(valueFor(), 10);
        if (!Number.isFinite(parsed) || parsed < 0) {
          throw new Error("--seed must be a non-negative integer");
        }
        opts.seed = parsed;
        break;
      }
      case "--fail-on-regression":
        opts.failOnRegression = true;
        break;
      case "--markdown-out":
        opts.markdownOut = valueFor();
        break;
      case "--help":
      case "-h":
        console.log(USAGE);
        process.exit(0);
        break;
      default:
        throw new Error(`Unknown option: ${arg}`);
    }
  }

  const hasPerfPair = Boolean(opts.baseline || opts.current);
  const hasBundlePair = Boolean(opts.bundleBefore || opts.bundleAfter);
  if (hasBundlePair && (!opts.bundleBefore || !opts.bundleAfter)) {
    throw new Error("Both --bundle-before and --bundle-after are required");
  }
  if (hasPerfPair && (!opts.baseline || !opts.current)) {
    throw new Error("Both --baseline and --current are required");
  }
  if (!hasPerfPair && !hasBundlePair) {
    throw new Error(
      "Either (--baseline and --current) or (--bundle-before and --bundle-after) are required"
    );
  }
  if (hasPerfPair && hasBundlePair) {
    throw new Error(
      "Specify either (--baseline/--current) or (--bundle-before/--bundle-after), not both"
    );
  }
  return opts;
}

function round2(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) return 0;
  return Math.round(value * 100) / 100;
}

function isNumericArray(value) {
  return (
    Array.isArray(value) &&
    value.length > 0 &&
    value.every((item) => typeof item === "number" && Number.isFinite(item))
  );
}

/**
 * SplitMix64 PRNG matching `scripts/bench_common.py::_splitmix64` and
 * `brouter_server::bench_stats` bit-for-bit.
 */
export function createSplitMix64(seed = 42) {
  let state = BigInt(seed) & MASK_64;
  return function nextU64() {
    state = (state + SPLITMIX_INC) & MASK_64;
    let z = ((state ^ (state >> 30n)) * SPLITMIX_MUL1) & MASK_64;
    z = ((z ^ (z >> 27n)) * SPLITMIX_MUL2) & MASK_64;
    return z ^ (z >> 31n);
  };
}

/**
 * Linear-interpolated quantile (R-7 / numpy default), matching
 * `scripts/bench_common.py::quantile`. Values `p <= 1` are treated as fractions.
 */
export function quantile(sortedVals, p) {
  if (!Array.isArray(sortedVals) || sortedVals.length === 0) return 0;
  let pct = Number(p);
  if (pct <= 1.0) pct *= 100.0;
  pct = Math.max(0.0, Math.min(100.0, pct));
  const n = sortedVals.length;
  if (n === 1) return sortedVals[0];
  const h = ((n - 1) * pct) / 100.0;
  const lo = Math.floor(h);
  const hi = Math.ceil(h);
  if (lo === hi) return sortedVals[lo];
  return sortedVals[lo] + (sortedVals[hi] - sortedVals[lo]) * (h - lo);
}

export function median(values) {
  if (!Array.isArray(values) || values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  return quantile(sorted, 0.5);
}

/**
 * Verdict rule matching `scripts/bench_common.py::_metric_verdict` and
 * `scripts/bench_verdict_vectors.json`.
 */
export function metricVerdict(change, low, high, threshold) {
  if (low > 0.0 && change >= threshold - EPS) return "slower";
  if (high < 0.0 && change <= -threshold + EPS) return "faster";
  return high - low > threshold + EPS ? "inconclusive" : "same";
}

/**
 * Paired route/metric comparison matching `scripts/bench_common.py::compare_latencies`
 * and verified against `scripts/bench_verdict_vectors.json`.
 */
export function compareLatencies(
  pairs,
  thresholdPct = DEFAULT_VERDICT_THRESHOLD_PCT,
  seed = 42
) {
  const kept = [];
  for (const [rawB, rawC] of pairs) {
    const b = Number(rawB);
    const c = Number(rawC);
    if (b > 0 && c > 0 && Number.isFinite(b + c)) kept.push([b, c]);
  }
  const n = kept.length;
  const out = {
    n_pairs: n,
    verdict: "inconclusive",
    baseline_median_ms: null,
    candidate_median_ms: null,
    total_change_pct: null,
    total_ci_low_pct: null,
    total_ci_high_pct: null,
    geomean_change_pct: null,
    geomean_ci_low_pct: null,
    geomean_ci_high_pct: null,
  };
  if (n === 0) return out;

  out.baseline_median_ms = median(kept.map((pair) => pair[0]));
  out.candidate_median_ms = median(kept.map((pair) => pair[1]));
  const logs = kept.map(([b, c]) => Math.log(c / b));

  const computeChanges = (indices) => {
    let sumB = 0;
    let sumC = 0;
    let sumLog = 0;
    for (let i = 0; i < indices.length; i += 1) {
      const idx = indices[i];
      sumB += kept[idx][0];
      sumC += kept[idx][1];
      sumLog += logs[idx];
    }
    return [
      (sumC / sumB - 1.0) * 100.0,
      (Math.exp(sumLog / indices.length) - 1.0) * 100.0,
    ];
  };

  const nextU64 = createSplitMix64(seed);
  const nBig = BigInt(n);
  const totalBoot = new Array(BOOTSTRAP_RESAMPLES);
  const geomeanBoot = new Array(BOOTSTRAP_RESAMPLES);
  const indices = new Array(n);
  for (let r = 0; r < BOOTSTRAP_RESAMPLES; r += 1) {
    for (let i = 0; i < n; i += 1) {
      indices[i] = Number(nextU64() % nBig);
    }
    const [totalPct, geomeanPct] = computeChanges(indices);
    totalBoot[r] = totalPct;
    geomeanBoot[r] = geomeanPct;
  }

  const allIndices = Array.from({ length: n }, (_, i) => i);
  const [totalChange, geomeanChange] = computeChanges(allIndices);
  totalBoot.sort((a, b) => a - b);
  geomeanBoot.sort((a, b) => a - b);

  const totalLow = quantile(totalBoot, 0.025);
  const totalHigh = quantile(totalBoot, 0.975);
  const geomeanLow = quantile(geomeanBoot, 0.025);
  const geomeanHigh = quantile(geomeanBoot, 0.975);

  out.total_change_pct = totalChange;
  out.total_ci_low_pct = totalLow;
  out.total_ci_high_pct = totalHigh;
  out.geomean_change_pct = geomeanChange;
  out.geomean_ci_low_pct = geomeanLow;
  out.geomean_ci_high_pct = geomeanHigh;

  const threshold = Math.abs(thresholdPct);
  const verdicts = [
    metricVerdict(totalChange, totalLow, totalHigh, threshold),
    metricVerdict(geomeanChange, geomeanLow, geomeanHigh, threshold),
  ];
  if (n > 1) {
    for (const candidate of ["slower", "faster", "inconclusive", "same"]) {
      if (verdicts.includes(candidate)) {
        out.verdict = candidate;
        break;
      }
    }
  }
  return out;
}

/**
 * Deterministic two-sample bootstrap CI for the percent change in median between
 * two independent multi-trial numeric arrays (same SplitMix64 + verdict rules).
 */
export function compareSampleArrays(baseSamples, curSamples, opts = {}) {
  const direction = opts.direction || "lower";
  const thresholdPct = Math.abs(opts.thresholdPct ?? DEFAULT_VERDICT_THRESHOLD_PCT);
  const seed = opts.seed ?? 42;

  const baseMed = median(baseSamples);
  const curMed = median(curSamples);
  const rawChangePct =
    baseMed === 0
      ? curMed === 0
        ? 0
        : null
      : ((curMed - baseMed) / Math.abs(baseMed)) * 100.0;

  if (baseSamples.length < 2 || curSamples.length < 2 || baseMed === 0) {
    return {
      baseMedian: baseMed,
      curMedian: curMed,
      changePct: rawChangePct,
      ciLowPct: null,
      ciHighPct: null,
      worseCiLowPct: null,
      worseCiHighPct: null,
      verdict: null,
    };
  }

  const nextU64 = createSplitMix64(seed);
  const nB = baseSamples.length;
  const nC = curSamples.length;
  const nBBig = BigInt(nB);
  const nCBig = BigInt(nC);
  const bootRaw = new Array(BOOTSTRAP_RESAMPLES);
  const bootWorse = new Array(BOOTSTRAP_RESAMPLES);
  const drawB = new Array(nB);
  const drawC = new Array(nC);

  for (let r = 0; r < BOOTSTRAP_RESAMPLES; r += 1) {
    for (let i = 0; i < nB; i += 1) drawB[i] = baseSamples[Number(nextU64() % nBBig)];
    for (let i = 0; i < nC; i += 1) drawC[i] = curSamples[Number(nextU64() % nCBig)];
    const mb = median(drawB);
    const mc = median(drawC);
    const pct = mb === 0 ? 0 : ((mc - mb) / Math.abs(mb)) * 100.0;
    bootRaw[r] = pct;
    bootWorse[r] = direction === "lower" ? pct : -pct;
  }

  bootRaw.sort((a, b) => a - b);
  bootWorse.sort((a, b) => a - b);

  const ciLowPct = quantile(bootRaw, 0.025);
  const ciHighPct = quantile(bootRaw, 0.975);
  const worseCiLowPct = quantile(bootWorse, 0.025);
  const worseCiHighPct = quantile(bootWorse, 0.975);
  const worseChangePct = direction === "lower" ? rawChangePct : -rawChangePct;
  const verdict = metricVerdict(
    worseChangePct,
    worseCiLowPct,
    worseCiHighPct,
    thresholdPct
  );

  return {
    baseMedian: baseMed,
    curMedian: curMed,
    changePct: rawChangePct,
    ciLowPct,
    ciHighPct,
    worseCiLowPct,
    worseCiHighPct,
    verdict,
  };
}

/**
 * Classifies a metric key into its unit, optimization direction, comparability,
 * and minimum absolute regression threshold floor.
 */
export function classifyMetric(key, opts = {}) {
  const maxAbsMs = opts.maxRegressionAbsMs ?? 15;
  const maxAbsCount = opts.maxRegressionAbsCount ?? 2;
  const maxAbsBytes = opts.maxRegressionAbsBytes ?? 4096;

  const lower = key.toLowerCase();
  const leaf = lower.includes(".") ? lower.slice(lower.lastIndexOf(".") + 1) : lower;

  // Derived summary-stat objects (`*_stats.p50_ms`, `*_stats.total_ms`, etc.)
  // are informational only; the primary metric is compared directly (with samples).
  if (/(^|\.)[^.]+_stats\./.test(lower)) {
    return {
      unit: "derived_stat",
      direction: "info",
      compare: false,
      absThreshold: 0,
      reason: "derived summary stat",
    };
  }

  // Absolute timestamps are wall-clock coordinates, never regressions.
  if (/_at_ms$/.test(leaf)) {
    return {
      unit: "timestamp_ms",
      direction: "info",
      compare: false,
      absThreshold: 0,
      reason: "absolute timestamp",
    };
  }

  // Fixture metadata, structural constants, and fixed loop counters.
  if (
    /^fixture_/.test(leaf) ||
    leaf === "version" ||
    leaf === "schema_version" ||
    leaf === "max_upload_bytes" ||
    leaf === "width" ||
    leaf === "height" ||
    leaf === "count" ||
    leaf === "moves" ||
    leaf === "frames" ||
    leaf === "pan_zoom_frames" ||
    leaf === "hover_frames" ||
    leaf === "rendered_rows" ||
    leaf === "show_more_rendered_rows" ||
    leaf === "multi_waypoint_count" ||
    leaf === "elevation_svg_paths" ||
    leaf === "worker_starts" ||
    leaf === "worker_constructs" ||
    leaf === "worker_ready_count" ||
    leaf === "postpass_calls" ||
    leaf === "server_route_calls" ||
    leaf === "rd5_total_bytes" ||
    leaf === "rd5_transfer_count" ||
    leaf === "rd5_insert_reply_count" ||
    leaf === "route_reply_count" ||
    leaf === "route_success_count" ||
    leaf === "route_error_count" ||
    leaf === "resource_count" ||
    /_resource_count$/.test(leaf) ||
    /_tile_count$/.test(leaf) ||
    /_tiles$/.test(leaf) ||
    leaf === "distance_m" ||
    /_distance_m$/.test(leaf)
  ) {
    return {
      unit: /_distance_m$|^distance_m$/.test(leaf) ? "distance_m" : "meta",
      direction: "info",
      compare: false,
      absThreshold: 0,
      reason: "metadata or fixed fixture count",
    };
  }

  // Throughput / rate metrics (higher is better).
  if (/(throughput|bandwidth|mb_s|mb\/s|fps|frames_per_sec|_per_sec$)/.test(lower)) {
    return {
      unit: "mb_s",
      direction: "higher",
      compare: true,
      absThreshold: 0,
    };
  }

  // Millisecond latency / duration metrics.
  if (/_ms$/.test(leaf) || /_ms_/.test(lower) || leaf === "ms") {
    return {
      unit: "ms",
      direction: "lower",
      compare: true,
      absThreshold: maxAbsMs,
    };
  }

  // Transfer / heap byte metrics.
  if (/_bytes$/.test(leaf) || leaf === "bytes") {
    return {
      unit: "bytes",
      direction: "lower",
      compare: true,
      absThreshold: maxAbsBytes,
    };
  }

  // DOM node count has higher natural jitter than dropped-frame/long-task counts.
  if (leaf === "dom_nodes") {
    return {
      unit: "count",
      direction: "lower",
      compare: true,
      absThreshold: Math.max(maxAbsCount, 50),
    };
  }

  // Performance count metrics (long_tasks_count, dropped_frames, long_frames_50ms, layout_count, ...).
  if (
    /(_count$|^dropped_frames$|_dropped_frames$|^long_frames_50ms$|_long_frames_50ms$)/.test(
      leaf
    )
  ) {
    return {
      unit: "count",
      direction: "lower",
      compare: true,
      absThreshold: maxAbsCount,
    };
  }

  return {
    unit: "number",
    direction: "lower",
    compare: true,
    absThreshold: 0,
  };
}

export function metricDirection(key) {
  return classifyMetric(key).direction;
}

function flattenValue(obj, prefix, out, sampleMap, skipped) {
  if (obj === null || obj === undefined || typeof obj !== "object") return;
  if (Array.isArray(obj)) {
    if (prefix && isNumericArray(obj)) {
      sampleMap[prefix] = obj.slice();
      out[prefix] = median(obj);
    }
    return;
  }
  if (obj.skipped === true) {
    skipped.push({
      key: prefix || "(root)",
      reason: typeof obj.reason === "string" ? obj.reason : "skipped",
    });
    return;
  }
  for (const [key, value] of Object.entries(obj)) {
    const fullKey = prefix ? `${prefix}.${key}` : key;
    if (typeof value === "number" && Number.isFinite(value)) {
      out[fullKey] = value;
    } else if (isNumericArray(value)) {
      const targetKey =
        key === "samples" && prefix ? prefix : fullKey;
      sampleMap[targetKey] = value.slice();
      if (!Object.prototype.hasOwnProperty.call(out, targetKey)) {
        out[targetKey] = median(value);
      }
    } else if (value && typeof value === "object" && !Array.isArray(value)) {
      flattenValue(value, fullKey, out, sampleMap, skipped);
    }
  }
}

export function extractMetrics(doc) {
  const skipped = [];
  let source = doc;
  if (doc && typeof doc === "object") {
    if (doc.metrics && typeof doc.metrics === "object") {
      source = doc.metrics;
    } else if (doc.summary_flat && typeof doc.summary_flat === "object") {
      source = doc.summary_flat;
    }
  }
  const rawMetrics = {};
  const rawSamples = {};
  flattenValue(source, "", rawMetrics, rawSamples, skipped);

  // Merge optional top-level `doc.samples` map.
  if (doc && typeof doc === "object" && doc.samples && typeof doc.samples === "object") {
    const extraMetrics = {};
    const extraSamples = {};
    flattenValue(doc.samples, "", extraMetrics, extraSamples, skipped);
    for (const [key, arr] of Object.entries(extraSamples)) {
      rawSamples[key] = arr;
      if (!Object.prototype.hasOwnProperty.call(rawMetrics, key)) {
        rawMetrics[key] = median(arr);
      }
    }
  }

  // Deduplicate legacy flat aliases inside `canvas_and_overlays`.
  const metrics = {};
  const samples = {};
  for (const [key, value] of Object.entries(rawMetrics)) {
    const canonical = CANVAS_FLAT_ALIAS_TO_CANONICAL[key];
    if (canonical) {
      if (Object.prototype.hasOwnProperty.call(rawMetrics, canonical)) {
        continue;
      }
      metrics[canonical] = value;
    } else {
      metrics[key] = value;
    }
  }
  for (const [key, arr] of Object.entries(rawSamples)) {
    const canonical = CANVAS_FLAT_ALIAS_TO_CANONICAL[key];
    if (canonical) {
      if (Object.prototype.hasOwnProperty.call(rawSamples, canonical)) {
        continue;
      }
      samples[canonical] = arr;
    } else {
      samples[key] = arr;
    }
  }

  return { metrics, samples, skipped };
}

function formatViewport(doc) {
  const vp = doc?.viewport;
  if (!vp || typeof vp !== "object") return null;
  if (typeof vp.width === "number" && typeof vp.height === "number") {
    return `${vp.width}x${vp.height}`;
  }
  return null;
}

function extractBrowserVersion(doc) {
  if (!doc || typeof doc !== "object") return null;
  if (typeof doc.browser_version === "string" && doc.browser_version) {
    return doc.browser_version;
  }
  if (typeof doc.chromium_version === "string" && doc.chromium_version) {
    return doc.chromium_version;
  }
  if (doc.browser && typeof doc.browser === "object" && typeof doc.browser.version === "string") {
    return doc.browser.version;
  }
  return null;
}

function extractGitSha(doc) {
  if (!doc || typeof doc !== "object") return null;
  if (typeof doc.git_sha === "string" && doc.git_sha) return doc.git_sha;
  if (typeof doc.git_commit === "string" && doc.git_commit) return doc.git_commit;
  return null;
}

function formatNumber(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) return "n/a";
  if (Number.isInteger(value)) return String(value);
  const rounded = round2(value);
  return Number.isInteger(rounded)
    ? String(rounded)
    : rounded.toFixed(2).replace(/0+$/, "").replace(/\.$/, "");
}

function formatSigned(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) return "n/a";
  const rounded = round2(value);
  const text = formatNumber(Math.abs(rounded));
  if (rounded > 0) return `+${text}`;
  if (rounded < 0) return `-${text}`;
  return "0";
}

function formatPct(value) {
  if (value === null || value === undefined) return "n/a";
  if (!Number.isFinite(value)) return "+∞%";
  const rounded = round2(value);
  const sign = rounded > 0 ? "+" : rounded < 0 ? "-" : "";
  return `${sign}${Math.abs(rounded).toFixed(1)}%`;
}

function formatCi(low, high) {
  if (low === null || low === undefined || high === null || high === undefined) {
    return "";
  }
  return `[${formatPct(low)}, ${formatPct(high)}]`;
}

function formatBytesKB(bytes) {
  if (typeof bytes !== "number" || !Number.isFinite(bytes)) return "n/a";
  return `${(bytes / 1000).toFixed(1)} KB`;
}

function formatSignedBytes(delta) {
  if (typeof delta !== "number" || !Number.isFinite(delta)) return "n/a";
  const sign = delta > 0 ? "+" : delta < 0 ? "-" : "";
  return `${sign}${Math.abs(delta)} B`;
}

export function isBundleSizeDoc(doc) {
  return Boolean(doc && typeof doc === "object" && doc.schema === "bundle-size-v1");
}

export function compareMetrics(baselineDoc, currentDoc, opts = {}) {
  const maxRegressionPct = opts.maxRegressionPct ?? 20;
  const seed = opts.seed ?? 42;

  const baselineExtract = extractMetrics(baselineDoc);
  const currentExtract = extractMetrics(currentDoc);
  const base = baselineExtract.metrics;
  const cur = currentExtract.metrics;
  const baseSamplesMap = baselineExtract.samples;
  const curSamplesMap = currentExtract.samples;

  const warnings = [];
  const incomplete = {
    baseline: baselineDoc?.completed === false,
    current: currentDoc?.completed === false,
  };
  if (incomplete.baseline) {
    const reason = baselineDoc?.failed_error ? ` (${baselineDoc.failed_error})` : "";
    warnings.push(`Baseline report is incomplete (completed=false)${reason}.`);
  }
  if (incomplete.current) {
    const reason = currentDoc?.failed_error ? ` (${currentDoc.failed_error})` : "";
    warnings.push(`Current report is incomplete (completed=false)${reason}.`);
  }
  const metadata = {
    fixture_mode: {
      baseline: baselineDoc?.fixture_mode ?? null,
      current: currentDoc?.fixture_mode ?? null,
    },
    viewport: {
      baseline: formatViewport(baselineDoc),
      current: formatViewport(currentDoc),
    },
    browser_version: {
      baseline: extractBrowserVersion(baselineDoc),
      current: extractBrowserVersion(currentDoc),
    },
    git_sha: {
      baseline: extractGitSha(baselineDoc),
      current: extractGitSha(currentDoc),
    },
  };

  if (
    metadata.fixture_mode.baseline &&
    metadata.fixture_mode.current &&
    metadata.fixture_mode.baseline !== metadata.fixture_mode.current
  ) {
    warnings.push(
      `Fixture mode mismatch: baseline=${metadata.fixture_mode.baseline}, current=${metadata.fixture_mode.current}; comparison may not be meaningful.`
    );
  }
  if (
    metadata.viewport.baseline &&
    metadata.viewport.current &&
    metadata.viewport.baseline !== metadata.viewport.current
  ) {
    warnings.push(
      `Viewport mismatch: baseline=${metadata.viewport.baseline}, current=${metadata.viewport.current}; layout/paint timings may not be comparable.`
    );
  }
  if (
    metadata.browser_version.baseline &&
    metadata.browser_version.current &&
    metadata.browser_version.baseline !== metadata.browser_version.current
  ) {
    warnings.push(
      `Browser version mismatch: baseline=${metadata.browser_version.baseline}, current=${metadata.browser_version.current}; results may not be comparable.`
    );
  }
  for (const item of baselineExtract.skipped) {
    warnings.push(`Skipped metric in baseline: ${item.key} (${item.reason})`);
  }
  for (const item of currentExtract.skipped) {
    warnings.push(`Skipped metric in current: ${item.key} (${item.reason})`);
  }

  const allKeys = Array.from(new Set([...Object.keys(base), ...Object.keys(cur)])).sort();
  const rows = [];
  const excluded = [];
  const missingInCurrent = [];
  const newInCurrent = [];

  for (const key of allKeys) {
    const spec = classifyMetric(key, opts);
    const inBase = Object.prototype.hasOwnProperty.call(base, key);
    const inCur = Object.prototype.hasOwnProperty.call(cur, key);

    if (!spec.compare) {
      excluded.push({
        key,
        baseline: inBase ? base[key] : null,
        current: inCur ? cur[key] : null,
        unit: spec.unit,
        reason: spec.reason || "context",
      });
      continue;
    }

    if (!inBase || !inCur) {
      if (inBase) missingInCurrent.push(key);
      else newInCurrent.push(key);
      rows.push({
        key,
        baseline: inBase ? base[key] : null,
        current: inCur ? cur[key] : null,
        delta: null,
        changePct: null,
        ciLowPct: null,
        ciHighPct: null,
        verdict: null,
        baseCount: inBase ? baseSamplesMap[key]?.length ?? 1 : 0,
        curCount: inCur ? curSamplesMap[key]?.length ?? 1 : 0,
        direction: spec.direction,
        unit: spec.unit,
        compare: true,
        status: inBase ? "removed" : "new",
        absThreshold: spec.absThreshold,
        worseDelta: null,
        worsePct: null,
      });
      continue;
    }

    const baseArr = baseSamplesMap[key];
    const curArr = curSamplesMap[key];
    const hasMulti =
      Array.isArray(baseArr) &&
      baseArr.length >= 2 &&
      Array.isArray(curArr) &&
      curArr.length >= 2;

    let b = base[key];
    let c = cur[key];
    let ciLowPct = null;
    let ciHighPct = null;
    let verdict = null;
    let changePct;

    if (hasMulti) {
      const stats = compareSampleArrays(baseArr, curArr, {
        direction: spec.direction,
        thresholdPct: maxRegressionPct,
        seed,
      });
      b = stats.baseMedian;
      c = stats.curMedian;
      changePct = stats.changePct;
      ciLowPct = stats.ciLowPct;
      ciHighPct = stats.ciHighPct;
      verdict = stats.verdict;
    } else {
      changePct = b === 0 ? (c === 0 ? 0 : null) : ((c - b) / Math.abs(b)) * 100;
    }

    const delta = round2(c - b);
    const worseDelta = spec.direction === "lower" ? c - b : b - c;
    let worsePct;
    if (b === 0) {
      worsePct = worseDelta > 0 ? Number.POSITIVE_INFINITY : 0;
    } else {
      worsePct = (worseDelta / Math.abs(b)) * 100;
    }

    const breachesPct = worsePct > maxRegressionPct;
    const breachesAbs = worseDelta > spec.absThreshold;
    let status;
    if (verdict !== null) {
      if (verdict === "slower" && breachesAbs) status = "regression";
      else if (verdict === "faster") status = "better";
      else if (verdict === "inconclusive") status = "inconclusive";
      else status = worseDelta === 0 ? "same" : worseDelta < 0 ? "better" : "worse";
    } else if (worseDelta === 0) {
      status = "same";
    } else if (worseDelta < 0) {
      status = "better";
    } else if (breachesPct && breachesAbs) {
      status = "regression";
    } else {
      status = "worse";
    }

    rows.push({
      key,
      baseline: b,
      current: c,
      delta,
      changePct,
      ciLowPct,
      ciHighPct,
      verdict,
      baseCount: baseArr?.length ?? 1,
      curCount: curArr?.length ?? 1,
      direction: spec.direction,
      unit: spec.unit,
      compare: true,
      status,
      absThreshold: spec.absThreshold,
      worseDelta: round2(worseDelta),
      worsePct,
    });
  }

  if (missingInCurrent.length > 0) {
    warnings.push(`Missing in current: ${missingInCurrent.join(", ")}`);
  }
  if (newInCurrent.length > 0) {
    warnings.push(`Only in current (new): ${newInCurrent.join(", ")}`);
  }

  return {
    kind: "perf",
    rows,
    excluded,
    warnings,
    metadata,
    incomplete,
    fixtures: metadata.fixture_mode,
  };
}

function compareByteEntry(key, label, beforeObj, afterObj, opts) {
  const maxRegressionPct = opts.maxRegressionPct ?? 20;
  const maxAbsBytes = opts.maxRegressionAbsBytes ?? 4096;
  const rawBefore = beforeObj?.raw_bytes ?? null;
  const rawAfter = afterObj?.raw_bytes ?? null;
  const gzipBefore = beforeObj?.gzip_bytes ?? null;
  const gzipAfter = afterObj?.gzip_bytes ?? null;
  const brotliBefore = beforeObj?.brotli_bytes ?? null;
  const brotliAfter = afterObj?.brotli_bytes ?? null;
  const limitGzip = afterObj?.limit_gzip_bytes ?? beforeObj?.limit_gzip_bytes ?? null;

  const deltaFor = (b, a) => (b !== null && a !== null ? a - b : null);
  const pctFor = (b, a) => {
    if (b === null || a === null) return null;
    if (b === 0) return a === 0 ? 0 : Number.POSITIVE_INFINITY;
    return ((a - b) / Math.abs(b)) * 100;
  };

  const gzipDelta = deltaFor(gzipBefore, gzipAfter);
  const gzipPct = pctFor(gzipBefore, gzipAfter);
  const brotliDelta = deltaFor(brotliBefore, brotliAfter);
  const brotliPct = pctFor(brotliBefore, brotliAfter);
  const rawDelta = deltaFor(rawBefore, rawAfter);
  const rawPct = pctFor(rawBefore, rawAfter);

  let status = "same";
  if (beforeObj && !afterObj) {
    status = "removed";
  } else if (!beforeObj && afterObj) {
    status = "new";
  } else if (limitGzip !== null && gzipAfter !== null && gzipAfter > limitGzip) {
    status = "regression";
  } else if (gzipDelta !== null) {
    if (gzipDelta === 0) status = "same";
    else if (gzipDelta < 0) status = "better";
    else if (gzipPct > maxRegressionPct && gzipDelta > maxAbsBytes) status = "regression";
    else status = "worse";
  }

  return {
    key,
    label,
    file: afterObj?.file ?? beforeObj?.file ?? key,
    rawBefore,
    rawAfter,
    rawDelta,
    rawPct,
    gzipBefore,
    gzipAfter,
    gzipDelta,
    gzipPct,
    brotliBefore,
    brotliAfter,
    brotliDelta,
    brotliPct,
    limitGzip,
    status,
  };
}

export function compareBundles(beforeDoc, afterDoc, opts = {}) {
  const warnings = [];
  const beforeAssets = beforeDoc?.assets || {};
  const afterAssets = afterDoc?.assets || {};
  const assetKeys = Array.from(
    new Set([...Object.keys(beforeAssets), ...Object.keys(afterAssets)])
  ).sort();
  const assetRows = assetKeys.map((key) =>
    compareByteEntry(key, key, beforeAssets[key] ?? null, afterAssets[key] ?? null, opts)
  );

  const beforeGroups = beforeDoc?.groups || {};
  const afterGroups = afterDoc?.groups || {};
  const groupKeys = Array.from(
    new Set([...Object.keys(beforeGroups), ...Object.keys(afterGroups)])
  ).sort();
  const groupRows = groupKeys.map((key) => {
    const label = afterGroups[key]?.label ?? beforeGroups[key]?.label ?? key;
    return compareByteEntry(key, label, beforeGroups[key] ?? null, afterGroups[key] ?? null, opts);
  });

  const totalRow =
    beforeDoc?.totals || afterDoc?.totals
      ? compareByteEntry("totals", "Total", beforeDoc?.totals ?? null, afterDoc?.totals ?? null, opts)
      : null;

  return {
    kind: "bundle",
    assetRows,
    groupRows,
    totalRow,
    warnings,
    metadata: {
      git_sha: {
        baseline: extractGitSha(beforeDoc),
        current: extractGitSha(afterDoc),
      },
    },
  };
}

function statusBadge(status) {
  switch (status) {
    case "same":
      return "✅ OK";
    case "better":
      return "✅ Better";
    case "worse":
      return "⚠️ Within threshold";
    case "inconclusive":
      return "〰️ Inconclusive";
    case "regression":
      return "❌ Regression";
    case "new":
      return "🆕 New";
    case "removed":
      return "➖ Missing";
    default:
      return status;
  }
}

function directionBadge(direction) {
  if (direction === "higher") return "higher-is-better";
  if (direction === "info") return "context";
  return "lower-is-better";
}

export function buildMarkdown(result, opts = {}) {
  const lines = [];
  lines.push("# Frontend Performance Comparison");
  lines.push("");
  lines.push(`- Baseline: \`${opts.baseline ?? "baseline"}\``);
  lines.push(`- Current: \`${opts.current ?? "current"}\``);
  lines.push(
    `- Thresholds: > ${opts.maxRegressionPct ?? 20}% relative, > ${opts.maxRegressionAbsMs ?? 15} ms (ms), > ${opts.maxRegressionAbsCount ?? 2} (count), > ${opts.maxRegressionAbsBytes ?? 4096} B (bytes)`
  );
  lines.push(
    `- Fixture mode: baseline=\`${result.metadata.fixture_mode.baseline ?? "unknown"}\`, current=\`${result.metadata.fixture_mode.current ?? "unknown"}\``
  );
  if (result.metadata.viewport.baseline || result.metadata.viewport.current) {
    lines.push(
      `- Viewport: baseline=\`${result.metadata.viewport.baseline ?? "unknown"}\`, current=\`${result.metadata.viewport.current ?? "unknown"}\``
    );
  }
  if (result.metadata.browser_version.baseline || result.metadata.browser_version.current) {
    lines.push(
      `- Browser: baseline=\`${result.metadata.browser_version.baseline ?? "unknown"}\`, current=\`${result.metadata.browser_version.current ?? "unknown"}\``
    );
  }
  if (result.metadata.git_sha.baseline || result.metadata.git_sha.current) {
    lines.push(
      `- Git SHA: baseline=\`${result.metadata.git_sha.baseline ?? "unknown"}\`, current=\`${result.metadata.git_sha.current ?? "unknown"}\``
    );
  }
  lines.push("");
  if (result.warnings.length > 0) {
    for (const warning of result.warnings) {
      lines.push(`> ⚠️ ${warning}`);
    }
    lines.push("");
  }
  lines.push(
    "| Metric | Baseline | Current | Delta | % Change | 95% CI | Direction | Status |"
  );
  lines.push("|---|---:|---:|---:|---:|---|---|---|");
  for (const row of result.rows) {
    const ci = formatCi(row.ciLowPct, row.ciHighPct) || "—";
    lines.push(
      `| \`${row.key}\` | ${formatNumber(row.baseline)} | ${formatNumber(row.current)} | ${formatSigned(row.delta)} | ${formatPct(row.changePct)} | ${ci} | ${directionBadge(row.direction)} | ${statusBadge(row.status)} |`
    );
  }
  lines.push("");
  const regressions = result.rows.filter((row) => row.status === "regression");
  const improved = result.rows.filter((row) => row.status === "better");
  const worse = result.rows.filter((row) => row.status === "worse");
  const inconclusive = result.rows.filter((row) => row.status === "inconclusive");
  const newOrMissing = result.rows.filter(
    (row) => row.status === "new" || row.status === "removed"
  );
  lines.push(
    `**Summary:** ${result.rows.length} metrics compared (${result.excluded.length} metadata/context excluded), ${regressions.length} regression(s), ${improved.length} improved, ${worse.length} within threshold, ${inconclusive.length} inconclusive, ${newOrMissing.length} missing/new.`
  );
  lines.push("");
  return lines.join("\n");
}

export function buildBundleMarkdown(result, opts = {}) {
  const lines = [];
  lines.push("# Web UI & WASM Bundle Size Comparison");
  lines.push("");
  lines.push(`- Before: \`${opts.bundleBefore ?? opts.baseline ?? "before"}\``);
  lines.push(`- After: \`${opts.bundleAfter ?? opts.current ?? "after"}\``);
  lines.push(
    `- Thresholds: > ${opts.maxRegressionPct ?? 20}% relative and > ${opts.maxRegressionAbsBytes ?? 4096} B (gzip), or over budget`
  );
  lines.push("");

  const renderTable = (heading, rows) => {
    lines.push(`## ${heading}`);
    lines.push("");
    lines.push(
      "| Asset / Group | Raw Δ | Gzip Before | Gzip After | Gzip Δ | Brotli Before | Brotli After | Brotli Δ | Status |"
    );
    lines.push("|---|---:|---:|---:|---:|---:|---:|---:|---|");
    for (const row of rows) {
      lines.push(
        `| \`${row.label}\` | ${formatSignedBytes(row.rawDelta)} (${formatPct(row.rawPct)}) | ${formatBytesKB(row.gzipBefore)} | ${formatBytesKB(row.gzipAfter)} | ${formatSignedBytes(row.gzipDelta)} (${formatPct(row.gzipPct)}) | ${formatBytesKB(row.brotliBefore)} | ${formatBytesKB(row.brotliAfter)} | ${formatSignedBytes(row.brotliDelta)} (${formatPct(row.brotliPct)}) | ${statusBadge(row.status)} |`
      );
    }
    lines.push("");
  };

  if (result.groupRows.length > 0) renderTable("Budget Groups", result.groupRows);
  if (result.assetRows.length > 0) renderTable("Per-Asset Breakdown", result.assetRows);
  if (result.totalRow) renderTable("Total", [result.totalRow]);
  return lines.join("\n");
}

function padRight(text, width) {
  const value = String(text);
  return value.length >= width ? value : value + " ".repeat(width - value.length);
}

function padLeft(text, width) {
  const value = String(text);
  return value.length >= width ? value : " ".repeat(width - value.length) + value;
}

function printTerminalTable(result) {
  const headers = ["Metric", "Baseline", "Current", "Delta", "% Change", "95% CI", "Direction", "Status"];
  const data = result.rows.map((row) => [
    row.key,
    formatNumber(row.baseline),
    formatNumber(row.current),
    formatSigned(row.delta),
    formatPct(row.changePct),
    formatCi(row.ciLowPct, row.ciHighPct) || "-",
    row.direction,
    statusBadge(row.status),
  ]);
  const widths = headers.map((header, col) =>
    Math.max(header.length, ...data.map((cells) => String(cells[col]).length))
  );
  const formatRow = (cells) =>
    cells
      .map((cell, col) => {
        if (col === 0 || col === 5 || col === 6 || col === 7) return padRight(cell, widths[col]);
        return padLeft(cell, widths[col]);
      })
      .join("  ");
  console.log(formatRow(headers));
  console.log(widths.map((width) => "-".repeat(width)).join("  "));
  for (const cells of data) console.log(formatRow(cells));
}

function printBundleTerminalTable(result) {
  const rows = [...result.groupRows, ...result.assetRows];
  if (result.totalRow) rows.push(result.totalRow);
  const headers = ["Asset / Group", "Raw Delta", "Gzip After", "Gzip Delta", "Brotli After", "Brotli Delta", "Status"];
  const data = rows.map((row) => [
    row.label,
    `${formatSignedBytes(row.rawDelta)} (${formatPct(row.rawPct)})`,
    formatBytesKB(row.gzipAfter),
    `${formatSignedBytes(row.gzipDelta)} (${formatPct(row.gzipPct)})`,
    formatBytesKB(row.brotliAfter),
    `${formatSignedBytes(row.brotliDelta)} (${formatPct(row.brotliPct)})`,
    statusBadge(row.status),
  ]);
  const widths = headers.map((header, col) =>
    Math.max(header.length, ...data.map((cells) => String(cells[col]).length))
  );
  const formatRow = (cells) =>
    cells
      .map((cell, col) => (col === 0 || col === 6 ? padRight(cell, widths[col]) : padLeft(cell, widths[col])))
      .join("  ");
  console.log(formatRow(headers));
  console.log(widths.map((width) => "-".repeat(width)).join("  "));
  for (const cells of data) console.log(formatRow(cells));
}

function readJsonOrExit(filePath, label) {
  try {
    return JSON.parse(fs.readFileSync(filePath, "utf-8"));
  } catch (err) {
    console.error(`Error reading ${label} JSON ${filePath}: ${err.message}`);
    process.exit(2);
  }
}

function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`Error: ${err.message}`);
    console.error(USAGE);
    process.exit(2);
  }

  const beforePath = opts.bundleBefore ?? opts.baseline;
  const afterPath = opts.bundleAfter ?? opts.current;
  const baselineDoc = readJsonOrExit(beforePath, "baseline");
  const currentDoc = readJsonOrExit(afterPath, "current");

  const explicitBundle = Boolean(opts.bundleBefore && opts.bundleAfter);
  const baseIsBundle = isBundleSizeDoc(baselineDoc);
  const curIsBundle = isBundleSizeDoc(currentDoc);
  if (explicitBundle && (!baseIsBundle || !curIsBundle)) {
    console.error(
      "Error: --bundle-before and --bundle-after require bundle-size-v1 JSON documents."
    );
    process.exit(2);
  }
  if (baseIsBundle !== curIsBundle) {
    console.error(
      "Error: cannot compare a bundle-size-v1 document against a frontend-perf document."
    );
    process.exit(2);
  }
  const bundleMode = explicitBundle || (baseIsBundle && curIsBundle);

  if (bundleMode) {
    const result = compareBundles(baselineDoc, currentDoc, opts);
    printBundleTerminalTable(result);
    const regressions = [
      ...result.groupRows,
      ...result.assetRows,
    ].filter((row) => row.status === "regression");
    if (opts.markdownOut) {
      const markdown = buildBundleMarkdown(result, opts);
      fs.mkdirSync(path.dirname(path.resolve(opts.markdownOut)), { recursive: true });
      fs.writeFileSync(opts.markdownOut, markdown, "utf-8");
      console.log(`Markdown report written to ${opts.markdownOut}`);
    }
    if (opts.failOnRegression && (result.incomplete?.baseline || result.incomplete?.current)) {
    console.error("Failing because one or both performance reports are incomplete (completed=false).");
    process.exit(1);
  }
  if (opts.failOnRegression && regressions.length > 0) {
      console.error(
        `Failing due to ${regressions.length} bundle size regression(s): ${regressions
          .map((row) => row.key)
          .join(", ")}`
      );
      process.exit(1);
    }
    return;
  }

  const result = compareMetrics(baselineDoc, currentDoc, opts);
  for (const warning of result.warnings) {
    console.warn(`Warning: ${warning}`);
  }
  if (result.warnings.length > 0) console.warn("");

  printTerminalTable(result);
  const regressions = result.rows.filter((row) => row.status === "regression");
  const improved = result.rows.filter((row) => row.status === "better");
  const worse = result.rows.filter((row) => row.status === "worse");
  const inconclusive = result.rows.filter((row) => row.status === "inconclusive");
  const newOrMissing = result.rows.filter(
    (row) => row.status === "new" || row.status === "removed"
  );
  console.log("");
  console.log(
    `Summary: ${result.rows.length} metrics compared (${result.excluded.length} metadata/context excluded), ${regressions.length} regression(s), ${improved.length} improved, ${worse.length} worse within threshold, ${inconclusive.length} inconclusive, ${newOrMissing.length} new/missing.`
  );

  if (opts.markdownOut) {
    const markdown = buildMarkdown(result, opts);
    fs.mkdirSync(path.dirname(path.resolve(opts.markdownOut)), { recursive: true });
    fs.writeFileSync(opts.markdownOut, markdown, "utf-8");
    console.log(`Markdown report written to ${opts.markdownOut}`);
  }

  if (opts.failOnRegression && (result.incomplete?.baseline || result.incomplete?.current)) {
    console.error("Failing because one or both performance reports are incomplete (completed=false).");
    process.exit(1);
  }
  if (opts.failOnRegression && regressions.length > 0) {
    console.error(
      `Failing due to ${regressions.length} performance regression(s): ${regressions
        .map((row) => row.key)
        .join(", ")}`
    );
    process.exit(1);
  }
}

const isMain =
  process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  main();
}
