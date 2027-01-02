import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "../../../..");

// Keep in-browser WASM tile uploads small in CI; full-country .rd5 tiles can be 100+ MB.
const MAX_OFFLINE_UPLOAD_BYTES = 25 * 1024 * 1024;
const REQUIRED_DREIEICH_TILES = ["E5_N50.rd5", "E5_N45.rd5"];
export const FULL_CORPUS_TILES = [
  "E5_N45.rd5",
  "E5_N50.rd5",
  "E10_N45.rd5",
  "E10_N50.rd5",
];

/**
 * Returns true if `dir` looks like a full Central Europe tile directory rather
 * than the tiny Dreieich CI fixture directory (< 1 MB per tile).
 */
export function isFullSegmentsDir(dir) {
  if (!dir) return false;
  const resolved = path.resolve(dir);
  if (!fs.existsSync(resolved)) return false;
  if (path.basename(resolved) === "segments-full") {
    return FULL_CORPUS_TILES.some((name) => fs.existsSync(path.join(resolved, name)));
  }
  return FULL_CORPUS_TILES.some((name) => {
    const tilePath = path.join(resolved, name);
    if (!fs.existsSync(tilePath)) return false;
    try {
      return fs.statSync(tilePath).size > MAX_OFFLINE_UPLOAD_BYTES;
    } catch {
      return false;
    }
  });
}

/**
 * Rounds a numeric value to two decimal places, mapping non-finite values to 0.
 */
export function round2(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) return 0;
  return Math.round(value * 100) / 100;
}

/**
 * Linear-interpolated percentile. `p` is a number in 0..100 (e.g. 50, 95, 99).
 */
export function percentile(values, p) {
  if (!Array.isArray(values) || values.length === 0) return 0;
  const clean = values.filter((v) => typeof v === "number" && Number.isFinite(v));
  if (clean.length === 0) return 0;
  const sorted = [...clean].sort((a, b) => a - b);
  const clamped = Math.min(100, Math.max(0, Number.isFinite(p) ? p : 0));
  const rank = (clamped / 100) * (sorted.length - 1);
  const lo = Math.floor(rank);
  const hi = Math.ceil(rank);
  if (lo === hi) return sorted[lo];
  return sorted[lo] + (sorted[hi] - sorted[lo]) * (rank - lo);
}

/**
 * Summarizes raw millisecond samples into robust latency statistics.
 */
export function summarizeSamples(samples) {
  const clean = (Array.isArray(samples) ? samples : []).filter(
    (v) => typeof v === "number" && Number.isFinite(v)
  );
  if (clean.length === 0) {
    return {
      count: 0,
      min_ms: 0,
      avg_ms: 0,
      p50_ms: 0,
      p90_ms: 0,
      p95_ms: 0,
      p99_ms: 0,
      max_ms: 0,
      total_ms: 0,
    };
  }
  const total = clean.reduce((sum, v) => sum + v, 0);
  const min = Math.min(...clean);
  const max = Math.max(...clean);
  return {
    count: clean.length,
    min_ms: round2(min),
    avg_ms: round2(total / clean.length),
    p50_ms: round2(percentile(clean, 50)),
    p90_ms: round2(percentile(clean, 90)),
    p95_ms: round2(percentile(clean, 95)),
    p99_ms: round2(percentile(clean, 99)),
    max_ms: round2(max),
    total_ms: round2(total),
  };
}

/**
 * Resolves small local Dreieich `.rd5` tiles suitable for an in-browser WASM upload.
 * Matches `playwright.config.mjs` precedence: `BROUTER_SEGMENTS` first, then
 * `segments/` (the tiny CI fixtures), then `segments-full/`.
 * Full-size tiles are skipped rather than uploading 100+ MB through Playwright.
 */
export function resolveOfflineTileFixtures() {
  const candidates = [];
  if (process.env.BROUTER_SEGMENTS) {
    const envDir = path.resolve(process.env.BROUTER_SEGMENTS);
    candidates.push({
      mode: path.basename(envDir) === "segments-full" ? "full" : "custom",
      source: "BROUTER_SEGMENTS",
      dir: envDir,
    });
  }
  candidates.push({
    mode: "dreieich",
    source: "segments",
    dir: path.join(REPO_ROOT, "segments"),
  });
  candidates.push({
    mode: "full",
    source: "segments-full",
    dir: path.join(REPO_ROOT, "segments-full"),
  });

  const seenDirs = new Set();
  const attempts = [];
  for (const candidate of candidates) {
    const dir = path.resolve(candidate.dir);
    if (seenDirs.has(dir)) continue;
    seenDirs.add(dir);

    const tiles = [];
    let missingTile = null;
    for (const name of REQUIRED_DREIEICH_TILES) {
      const tilePath = path.join(dir, name);
      if (!fs.existsSync(tilePath)) {
        missingTile = name;
        break;
      }
      const stat = fs.statSync(tilePath);
      tiles.push({ name, path: tilePath, bytes: stat.size });
    }
    if (missingTile) {
      attempts.push({
        source: candidate.source,
        dir,
        reason: `missing ${missingTile}`,
      });
      continue;
    }

    const totalBytes = tiles.reduce((sum, tile) => sum + tile.bytes, 0);
    if (totalBytes > MAX_OFFLINE_UPLOAD_BYTES) {
      attempts.push({
        source: candidate.source,
        dir,
        reason: `tiles total ${totalBytes} bytes (> ${MAX_OFFLINE_UPLOAD_BYTES} byte upload cap)`,
      });
      continue;
    }

    return {
      available: true,
      mode: candidate.mode,
      source: candidate.source,
      dir,
      max_upload_bytes: MAX_OFFLINE_UPLOAD_BYTES,
      tile_count: tiles.length,
      tiles,
      tile_paths: tiles.map((tile) => tile.path),
      total_bytes: totalBytes,
      reason: null,
    };
  }

  return {
    available: false,
    mode: "unavailable",
    source: null,
    dir: null,
    max_upload_bytes: MAX_OFFLINE_UPLOAD_BYTES,
    tile_count: 0,
    tiles: [],
    tile_paths: [],
    total_bytes: 0,
    reason:
      attempts.length > 0
        ? attempts
            .map((attempt) => `${attempt.source} (${attempt.dir}): ${attempt.reason}`)
            .join("; ")
        : "No offline .rd5 fixture directory found",
  };
}

function mapCdpMetrics(metrics) {
  const byName = new Map(metrics.map((m) => [m.name, m.value]));
  const get = (name) => (byName.has(name) ? byName.get(name) : 0);
  return {
    js_heap_used_bytes: Math.round(get("JSHeapUsedSize")),
    js_heap_total_bytes: Math.round(get("JSHeapTotalSize")),
    dom_nodes: Math.round(get("Nodes")),
    layout_count: Math.round(get("LayoutCount")),
    recalc_style_count: Math.round(get("RecalcStyleCount")),
    script_duration_ms: round2(get("ScriptDuration") * 1000),
    layout_duration_ms: round2(get("LayoutDuration") * 1000),
    recalc_style_duration_ms: round2(get("RecalcStyleDuration") * 1000),
    task_duration_ms: round2(get("TaskDuration") * 1000),
  };
}

/**
 * Opens a persistent Chromium DevTools Protocol (CDP) session and enables the
 * `Performance` domain *before* workload execution so cumulative counters
 * (`LayoutCount`, `RecalcStyleCount`, `ScriptDuration`, `LayoutDuration`,
 * `RecalcStyleDuration`, `TaskDuration`) actually accumulate.
 * Returns `null` gracefully if CDP is unavailable (e.g., non-Chromium).
 */
export async function createCdpPerfCollector(page) {
  let client = null;
  try {
    client = await page.context().newCDPSession(page);
    await client.send("Performance.enable");
  } catch {
    if (client) {
      try {
        await client.detach();
      } catch {
        // Ignore cleanup failures.
      }
    }
    return null;
  }

  return {
    async snapshot() {
      try {
        const { metrics } = await client.send("Performance.getMetrics");
        return mapCdpMetrics(metrics);
      } catch {
        return null;
      }
    },
    delta(before, after) {
      if (!after) return null;
      if (!before) return after;
      // Cumulative CDP counters reset across top-level document navigations;
      // if a counter decreased, treat `after` as the fresh post-navigation total.
      const diffCount = (key) =>
        after[key] >= before[key] ? after[key] - before[key] : after[key];
      const diffMs = (key) =>
        round2(after[key] >= before[key] ? after[key] - before[key] : after[key]);
      return {
        js_heap_used_bytes: after.js_heap_used_bytes,
        js_heap_total_bytes: after.js_heap_total_bytes,
        dom_nodes: after.dom_nodes,
        layout_count: diffCount("layout_count"),
        recalc_style_count: diffCount("recalc_style_count"),
        script_duration_ms: diffMs("script_duration_ms"),
        layout_duration_ms: diffMs("layout_duration_ms"),
        recalc_style_duration_ms: diffMs("recalc_style_duration_ms"),
        task_duration_ms: diffMs("task_duration_ms"),
      };
    },
    async close() {
      try {
        await client.detach();
      } catch {
        // Ignore detach errors if the page or context already closed.
      }
    },
  };
}

/**
 * One-shot CDP snapshot helper (note: point-in-time heap/DOM only; prefer
 * `createCdpPerfCollector` enabled before the workload for layout/script counters).
 */
export async function collectCdpPerfMetrics(page) {
  const collector = await createCdpPerfCollector(page);
  if (!collector) return null;
  try {
    return await collector.snapshot();
  } finally {
    await collector.close();
  }
}

/**
 * Installs `window.__perf` before any application script runs on every document
 * loaded by this page (including subsequent navigations in the same context).
 *
 * Captures:
 * - Navigation Timing, FCP, LCP, and Resource Timing entries
 * - Long Tasks via PerformanceObserver (`longtask`, buffered)
 * - rAF frame pacing sessions (`startFrames(label)` / `stopFrames(label)`)
 * - Worker lifecycle / `Ready` boot timing, `.rd5` transfer + ingest replies,
 *   and worker route reply counts without altering normal Worker semantics
 */
export async function installPerfProbe(page) {
  await page.addInitScript(() => {
    if (window.__perf) return;

    function probeRound2(value) {
      if (typeof value !== "number" || !Number.isFinite(value)) return 0;
      return Math.round(value * 100) / 100;
    }

    function probePercentile(values, p) {
      if (!Array.isArray(values) || values.length === 0) return 0;
      const clean = values.filter((v) => typeof v === "number" && Number.isFinite(v));
      if (clean.length === 0) return 0;
      const sorted = [...clean].sort((a, b) => a - b);
      const clamped = Math.min(100, Math.max(0, Number.isFinite(p) ? p : 0));
      const rank = (clamped / 100) * (sorted.length - 1);
      const lo = Math.floor(rank);
      const hi = Math.ceil(rank);
      if (lo === hi) return sorted[lo];
      return sorted[lo] + (sorted[hi] - sorted[lo]) * (rank - lo);
    }

    function parseWorkerMessage(data) {
      if (typeof data === "string") {
        try {
          return JSON.parse(data);
        } catch {
          return null;
        }
      }
      if (data && typeof data === "object" && typeof data.type === "string") {
        return data;
      }
      return null;
    }

    function serializeResource(entry) {
      let pathname = "";
      try {
        pathname = new URL(entry.name, location.href).pathname;
      } catch {
        pathname = "";
      }
      return {
        name: entry.name,
        pathname,
        initiator_type: entry.initiatorType || "",
        start_time: probeRound2(entry.startTime),
        duration: probeRound2(entry.duration),
        transfer_size: entry.transferSize || 0,
        encoded_body_size: entry.encodedBodySize || 0,
        decoded_body_size: entry.decodedBodySize || 0,
        request_start: probeRound2(entry.requestStart || 0),
        response_start: probeRound2(entry.responseStart || 0),
        response_end: probeRound2(entry.responseEnd || 0),
      };
    }

    const perf = {
      installedAt: performance.now(),
      fcp: null,
      lcp: null,
      longTasks: [],
      resourceEntries: [],
      workerStarts: 0,
      workerConstructs: 0,
      workerConstructAt: null,
      workerReadyAt: null,
      workerBootMs: null,
      workerReadyCount: 0,
      workers: [],
      rd5Transfers: [],
      rd5TotalBytes: 0,
      rd5FirstTransferAt: null,
      rd5LastTransferAt: null,
      rd5InsertReplies: 0,
      rd5LastInsertReplyAt: null,
      routeReplies: 0,
      routeSuccessReplies: 0,
      routeErrorReplies: 0,
      lastRouteReplyAt: null,
      frameSessions: new Map(),
    };

    // Paint timings: FCP and LCP
    try {
      new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          if (entry.name === "first-contentful-paint") perf.fcp = entry.startTime;
        }
      }).observe({ type: "paint", buffered: true });
    } catch {
      // Paint observer unavailable
    }
    try {
      new PerformanceObserver((list) => {
        const entries = list.getEntries();
        const last = entries[entries.length - 1];
        if (last) perf.lcp = last.startTime;
      }).observe({ type: "largest-contentful-paint", buffered: true });
    } catch {
      // LCP observer unavailable
    }

    // Long Tasks (buffered) so any [t0, t1] window can be queried
    try {
      new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          perf.longTasks.push({
            startTime: entry.startTime,
            duration: entry.duration,
          });
        }
      }).observe({ type: "longtask", buffered: true });
    } catch {
      // Long task observer unavailable
    }

    // Resource Timing observer (WASM, worker/JS bundles, /brouter fetches)
    try {
      new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          perf.resourceEntries.push(serializeResource(entry));
        }
      }).observe({ type: "resource", buffered: true });
    } catch {
      // Resource observer unavailable
    }

    function readFcp() {
      if (perf.fcp !== null) return perf.fcp;
      try {
        const entry = performance
          .getEntriesByType("paint")
          .find((item) => item.name === "first-contentful-paint");
        if (entry) perf.fcp = entry.startTime;
      } catch {
        // ignore
      }
      return perf.fcp;
    }

    function getResources() {
      try {
        const entries = performance
          .getEntriesByType("resource")
          .map((entry) => serializeResource(entry));
        if (entries.length > 0) return entries;
      } catch {
        // fall through to observer cache
      }
      return perf.resourceEntries.slice();
    }

    function getLongTaskStats(t0 = 0, t1 = Number.POSITIVE_INFINITY) {
      const tasks = perf.longTasks.filter(
        (task) => task.startTime < t1 && task.startTime + task.duration > t0
      );
      let total = 0;
      let max = 0;
      for (const task of tasks) {
        total += task.duration;
        if (task.duration > max) max = task.duration;
      }
      return {
        count: tasks.length,
        total_ms: probeRound2(total),
        max_ms: probeRound2(max),
      };
    }

    function buildFrameStats(deltas, duration, t0, t1) {
      const clean = deltas.filter((d) => typeof d === "number" && Number.isFinite(d) && d >= 0);
      const total = clean.reduce((sum, d) => sum + d, 0);
      const p50 = probePercentile(clean, 50);
      const p95 = probePercentile(clean, 95);
      const p99 = probePercentile(clean, 99);
      const max = clean.length > 0 ? Math.max(...clean) : 0;
      let droppedFrames = 0;
      let longFrames50ms = 0;
      for (const delta of clean) {
        if (delta > 16.6667) {
          droppedFrames += Math.max(0, Math.round(delta / 16.6667) - 1);
        }
        if (delta >= 50) longFrames50ms += 1;
      }
      const longTasks = getLongTaskStats(t0, t1);
      return {
        frames: clean.length,
        duration_ms: probeRound2(duration),
        avg_ms: probeRound2(clean.length > 0 ? total / clean.length : 0),
        p50_ms: probeRound2(p50),
        p95_ms: probeRound2(p95),
        p99_ms: probeRound2(p99),
        max_ms: probeRound2(max),
        dropped_frames: droppedFrames,
        long_frames_50ms: longFrames50ms,
        long_tasks_count: longTasks.count,
        long_tasks_max_ms: longTasks.max_ms,
        long_tasks_total_ms: longTasks.total_ms,
      };
    }

    function startFrames(label) {
      const key = String(label || "default");
      const existing = perf.frameSessions.get(key);
      if (existing) {
        existing.running = false;
        if (existing.rafId !== null) cancelAnimationFrame(existing.rafId);
      }
      const session = {
        label: key,
        startedAt: performance.now(),
        firstFrameTs: null,
        lastFrameTs: null,
        deltas: [],
        rafId: null,
        running: true,
      };
      const tick = (timestamp) => {
        if (!session.running) return;
        if (session.firstFrameTs === null) session.firstFrameTs = timestamp;
        if (session.lastFrameTs !== null) {
          session.deltas.push(timestamp - session.lastFrameTs);
        }
        session.lastFrameTs = timestamp;
        session.rafId = requestAnimationFrame(tick);
      };
      session.rafId = requestAnimationFrame(tick);
      perf.frameSessions.set(key, session);
      return true;
    }

    function stopFrames(label) {
      const key = String(label || "default");
      const session = perf.frameSessions.get(key);
      if (!session) return buildFrameStats([], 0, performance.now(), performance.now());
      session.running = false;
      if (session.rafId !== null) {
        cancelAnimationFrame(session.rafId);
        session.rafId = null;
      }
      perf.frameSessions.delete(key);
      const stoppedAt = performance.now();
      const duration =
        session.firstFrameTs !== null && session.lastFrameTs !== null
          ? Math.max(0, session.lastFrameTs - session.firstFrameTs)
          : Math.max(0, stoppedAt - session.startedAt);
      return buildFrameStats(
        session.deltas.slice(),
        duration,
        session.startedAt,
        stoppedAt
      );
    }

    // Wrap Worker without changing constructor/postMessage/message semantics.
    const OriginalWorker = window.Worker;
    if (typeof OriginalWorker === "function") {
      class PerfWorker extends OriginalWorker {
        constructor(...args) {
          const constructAt = performance.now();
          const scriptURL = String(args[0]);
          const isRouting =
            /worker-loader\.js/.test(scriptURL) ||
            /brouter-worker(?:\.js)?/.test(scriptURL);
          const instanceInfo = {
            url: scriptURL,
            construct_at_ms: probeRound2(constructAt),
            ready_at_ms: null,
            boot_ms: null,
            is_routing: isRouting,
          };
          super(...args);
          perf.workerConstructs += 1;
          if (perf.workerConstructAt === null) perf.workerConstructAt = constructAt;
          if (isRouting) perf.workerStarts += 1;
          perf.workers.push(instanceInfo);
          this.__perfWorkerInfo = instanceInfo;

          this.addEventListener("message", (event) => {
            const parsed = parseWorkerMessage(event.data);
            if (!parsed || typeof parsed.type !== "string") return;
            if (parsed.type === "Ready") {
              const readyAt = performance.now();
              const bootMs = Math.max(0, readyAt - constructAt);
              instanceInfo.ready_at_ms = probeRound2(readyAt);
              instanceInfo.boot_ms = probeRound2(bootMs);
              perf.workerReadyCount += 1;
              perf.workerReadyAt = readyAt;
              perf.workerBootMs = bootMs;
            } else if (parsed.type === "InsertRd5") {
              perf.rd5InsertReplies += 1;
              perf.rd5LastInsertReplyAt = performance.now();
            } else if (parsed.type === "Route") {
              perf.routeReplies += 1;
              const result = parsed.result;
              const isErr =
                result &&
                typeof result === "object" &&
                Object.prototype.hasOwnProperty.call(result, "Err");
              if (isErr) perf.routeErrorReplies += 1;
              else perf.routeSuccessReplies += 1;
              perf.lastRouteReplyAt = performance.now();
            }
          });
        }

        postMessage(...args) {
          const message = args[0];
          if (
            message &&
            typeof message === "object" &&
            typeof message.header === "string"
          ) {
            try {
              const header = JSON.parse(message.header);
              if (header && header.type === "InsertRd5") {
                const now = performance.now();
                const bytes =
                  message.buffer && typeof message.buffer.byteLength === "number"
                    ? message.buffer.byteLength
                    : 0;
                perf.rd5Transfers.push({
                  at_ms: probeRound2(now),
                  bytes,
                  filename: header.filename || "",
                });
                perf.rd5TotalBytes += bytes;
                if (perf.rd5FirstTransferAt === null) perf.rd5FirstTransferAt = now;
                perf.rd5LastTransferAt = now;
              }
            } catch {
              // Ignore non-JSON control messages
            }
          }
          return super.postMessage(...args);
        }
      }
      window.Worker = PerfWorker;
    }

    function getBootSnapshot() {
      let nav = null;
      try {
        nav = performance.getEntriesByType("navigation")[0] || null;
      } catch {
        nav = null;
      }
      const now = performance.now();
      const longTasks = getLongTaskStats(0, now);
      const resources = getResources();
      const jsResources = resources.filter((entry) => /\.js(\?|$)/.test(entry.name));
      const wasmResources = resources.filter((entry) => /\.wasm(\?|$)/.test(entry.name));
      const routeResources = resources.filter((entry) => entry.pathname === "/brouter");
      return {
        snapshot_at_ms: probeRound2(now),
        dom_content_loaded_ms: probeRound2(nav ? nav.domContentLoadedEventEnd : 0),
        dom_interactive_ms: probeRound2(nav ? nav.domInteractive : 0),
        load_event_end_ms: probeRound2(nav ? nav.loadEventEnd : 0),
        response_start_ms: probeRound2(nav ? nav.responseStart : 0),
        fcp_ms: probeRound2(readFcp() || 0),
        lcp_ms: probeRound2(perf.lcp || 0),
        long_tasks_count: longTasks.count,
        long_tasks_total_ms: longTasks.total_ms,
        long_tasks_max_ms: longTasks.max_ms,
        resource_count: resources.length,
        js_resource_count: jsResources.length,
        js_transfer_bytes: jsResources.reduce((sum, r) => sum + r.transfer_size, 0),
        wasm_resource_count: wasmResources.length,
        wasm_fetch_ms: probeRound2(
          wasmResources.reduce((sum, r) => sum + r.duration, 0)
        ),
        wasm_transfer_bytes: wasmResources.reduce((sum, r) => sum + r.transfer_size, 0),
        wasm_decoded_bytes: wasmResources.reduce(
          (sum, r) => sum + r.decoded_body_size,
          0
        ),
        route_resource_count: routeResources.length,
      };
    }

    function getWorkerStats() {
      const ingestMs =
        perf.rd5FirstTransferAt !== null && perf.rd5LastInsertReplyAt !== null
          ? Math.max(0, perf.rd5LastInsertReplyAt - perf.rd5FirstTransferAt)
          : 0;
      return {
        worker_starts: perf.workerStarts,
        worker_constructs: perf.workerConstructs,
        worker_construct_at_ms:
          perf.workerConstructAt !== null ? probeRound2(perf.workerConstructAt) : null,
        worker_ready_at_ms:
          perf.workerReadyAt !== null ? probeRound2(perf.workerReadyAt) : null,
        worker_boot_ms:
          perf.workerBootMs !== null ? probeRound2(perf.workerBootMs) : null,
        worker_ready_count: perf.workerReadyCount,
        rd5_transfer_count: perf.rd5Transfers.length,
        rd5_total_transfer_bytes: perf.rd5TotalBytes,
        rd5_first_transfer_at_ms:
          perf.rd5FirstTransferAt !== null
            ? probeRound2(perf.rd5FirstTransferAt)
            : null,
        rd5_last_transfer_at_ms:
          perf.rd5LastTransferAt !== null ? probeRound2(perf.rd5LastTransferAt) : null,
        rd5_insert_reply_count: perf.rd5InsertReplies,
        rd5_last_insert_reply_at_ms:
          perf.rd5LastInsertReplyAt !== null
            ? probeRound2(perf.rd5LastInsertReplyAt)
            : null,
        rd5_transfer_ingest_ms: probeRound2(ingestMs),
        route_reply_count: perf.routeReplies,
        route_success_count: perf.routeSuccessReplies,
        route_error_count: perf.routeErrorReplies,
        last_route_reply_at_ms:
          perf.lastRouteReplyAt !== null ? probeRound2(perf.lastRouteReplyAt) : null,
      };
    }

    window.__perf = {
      version: 1,
      getBootSnapshot,
      getResources,
      getWorkerStats,
      getLongTaskStats,
      startFrames,
      stopFrames,
    };
    Object.defineProperties(window.__perf, {
      workerStarts: { get: () => perf.workerStarts, enumerable: true },
      workerConstructs: { get: () => perf.workerConstructs, enumerable: true },
      workerConstructAt: { get: () => perf.workerConstructAt, enumerable: true },
      workerReadyAt: { get: () => perf.workerReadyAt, enumerable: true },
      workerBootMs: { get: () => perf.workerBootMs, enumerable: true },
    });
  });
}
