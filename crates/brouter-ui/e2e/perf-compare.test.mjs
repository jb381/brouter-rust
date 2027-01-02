import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import {
  buildBundleMarkdown,
  buildMarkdown,
  classifyMetric,
  compareBundles,
  compareLatencies,
  compareMetrics,
  compareSampleArrays,
  extractMetrics,
  isBundleSizeDoc,
  metricDirection,
} from "./perf-compare.mjs";
import { isFullSegmentsDir, resolveOfflineTileFixtures } from "./tests/perf_helpers.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../../..");

test("deduplicates legacy flat aliases inside canvas_and_overlays", () => {
  const doc = {
    schema_version: 2,
    metrics: {
      canvas_and_overlays: {
        color_mode_swap_ms: 42,
        pan_zoom_p95_ms: 19.5,
        pan_zoom_max_ms: 33.1,
        squadrats_ingest_ms: 120,
        squadrats_route_new_ms: 18,
        squadrats_pan_zoom_p95_ms: 21,
        squadrats_pan_zoom_max_ms: 45,
        poi_fetch_project_render_ms: 300,
        poi_main_thread_max_gap_ms: 55,
        poi_show_more_ms: 25,
        pan_zoom: { p95_ms: 19.5, max_ms: 33.1, frames: 30 },
        squadrats: {
          ingest_ms: 120,
          route_new_ms: 18,
          pan_zoom_p95_ms: 21,
          pan_zoom_max_ms: 45,
          z14_tiles: 2000,
        },
        poi: {
          fetch_project_render_ms: 300,
          main_thread_max_gap_ms: 55,
          show_more_ms: 25,
          rendered_rows: 50,
          postpass_calls: 1,
        },
      },
    },
  };
  const { metrics } = extractMetrics(doc);
  assert.equal("canvas_and_overlays.pan_zoom_p95_ms" in metrics, false);
  assert.equal("canvas_and_overlays.pan_zoom_max_ms" in metrics, false);
  assert.equal("canvas_and_overlays.squadrats_ingest_ms" in metrics, false);
  assert.equal("canvas_and_overlays.poi_show_more_ms" in metrics, false);
  assert.equal(metrics["canvas_and_overlays.pan_zoom.p95_ms"], 19.5);
  assert.equal(metrics["canvas_and_overlays.squadrats.ingest_ms"], 120);
  assert.equal(metrics["canvas_and_overlays.poi.show_more_ms"], 25);

  // If a legacy file ONLY contains flat alias keys, they are canonicalized.
  const aliasOnly = extractMetrics({
    metrics: {
      canvas_and_overlays: {
        pan_zoom_p95_ms: 22.2,
      },
    },
  });
  assert.equal(aliasOnly.metrics["canvas_and_overlays.pan_zoom.p95_ms"], 22.2);
  assert.equal("canvas_and_overlays.pan_zoom_p95_ms" in aliasOnly.metrics, false);
});

test("excludes metadata, fixture constants, and absolute timestamps from regression comparisons", () => {
  const excludedKeys = [
    "online_routing.distance_m",
    "online_routing.multi_waypoint_count",
    "offline_wasm.fixture_tile_count",
    "offline_wasm.fixture_total_bytes",
    "offline_wasm.rd5_total_bytes",
    "offline_wasm.worker_starts",
    "offline_wasm.worker_construct_at_ms",
    "offline_wasm.worker_ready_at_ms",
    "offline_wasm.server_route_calls",
    "canvas_and_overlays.squadrats.z14_tiles",
    "canvas_and_overlays.squadrats.z17_tiles",
    "canvas_and_overlays.poi.rendered_rows",
    "canvas_and_overlays.poi.postpass_calls",
    "elevation_hover.frames",
    "canvas_and_overlays.pan_zoom.frames",
    "boot.resource_count",
    "boot.js_resource_count",
  ];
  for (const key of excludedKeys) {
    const spec = classifyMetric(key);
    assert.equal(spec.compare, false, `Expected ${key} to be excluded`);
  }

  const base = {
    schema_version: 2,
    metrics: {
      boot: { cold_boot_ms: 500, js_resource_count: 4 },
      online_routing: { distance_m: 1000, multi_waypoint_count: 3, first_route_ms: 200 },
      offline_wasm: {
        fixture_tile_count: 2,
        fixture_total_bytes: 50000,
        worker_starts: 1,
        worker_construct_at_ms: 100,
        worker_ready_at_ms: 150,
        rd5_throughput_mb_s: 12.5,
      },
      canvas_and_overlays: {
        squadrats: { z14_tiles: 2000 },
        poi: { rendered_rows: 50, postpass_calls: 1 },
      },
    },
  };
  const cur = {
    schema_version: 2,
    metrics: {
      boot: { cold_boot_ms: 510, js_resource_count: 8 },
      online_routing: { distance_m: 9999, multi_waypoint_count: 5, first_route_ms: 205 },
      offline_wasm: {
        fixture_tile_count: 4,
        fixture_total_bytes: 90000,
        worker_starts: 2,
        worker_construct_at_ms: 9000,
        worker_ready_at_ms: 9500,
        rd5_throughput_mb_s: 12.0,
      },
      canvas_and_overlays: {
        squadrats: { z14_tiles: 4000 },
        poi: { rendered_rows: 100, postpass_calls: 3 },
      },
    },
  };
  const result = compareMetrics(base, cur);
  const comparedKeys = result.rows.map((row) => row.key);
  assert.deepEqual(comparedKeys, [
    "boot.cold_boot_ms",
    "offline_wasm.rd5_throughput_mb_s",
    "online_routing.first_route_ms",
  ]);
  assert.equal(result.rows.filter((r) => r.status === "regression").length, 0);
  assert.ok(result.excluded.length >= 10);
});

test("count metrics use sensible minimum absolute thresholds so 0 -> 1 is not a regression", () => {
  const base = {
    metrics: {
      boot: { long_tasks_count: 0 },
      elevation_hover: { dropped_frames: 1, long_frames_50ms: 0 },
      offline_wasm: { main_thread_long_tasks_count: 0 },
    },
  };
  const curSmall = {
    metrics: {
      boot: { long_tasks_count: 1 },
      elevation_hover: { dropped_frames: 2, long_frames_50ms: 2 },
      offline_wasm: { main_thread_long_tasks_count: 1 },
    },
  };
  const smallResult = compareMetrics(base, curSmall);
  for (const row of smallResult.rows) {
    assert.notEqual(
      row.status,
      "regression",
      `Small jitter on ${row.key} should not fail regression gate`
    );
  }

  const curLarge = {
    metrics: {
      boot: { long_tasks_count: 4 },
      elevation_hover: { dropped_frames: 6, long_frames_50ms: 5 },
      offline_wasm: { main_thread_long_tasks_count: 4 },
    },
  };
  const largeResult = compareMetrics(base, curLarge);
  for (const row of largeResult.rows) {
    assert.equal(
      row.status,
      "regression",
      `Large spike on ${row.key} should trigger regression`
    );
  }
});

test("frames is treated as context/info while throughput rates remain higher-is-better", () => {
  assert.equal(metricDirection("elevation_hover.frames"), "info");
  assert.equal(metricDirection("canvas_and_overlays.pan_zoom.frames"), "info");
  assert.equal(classifyMetric("elevation_hover.frames").compare, false);
  assert.equal(metricDirection("offline_wasm.rd5_throughput_mb_s"), "higher");
  assert.equal(classifyMetric("offline_wasm.rd5_throughput_mb_s").compare, true);
  assert.equal(metricDirection("render.fps"), "higher");
});

test("compareLatencies matches scripts/bench_verdict_vectors.json exactly", () => {
  const vectorsPath = path.join(repoRoot, "scripts/bench_verdict_vectors.json");
  const vectors = JSON.parse(fs.readFileSync(vectorsPath, "utf-8"));
  for (const vec of vectors) {
    const pairs = [];
    for (const [count, baseMs, candMs] of vec.groups) {
      for (let i = 0; i < count; i += 1) {
        pairs.push([baseMs, candMs]);
      }
    }
    const stats = compareLatencies(pairs, 5.0, 42);
    assert.equal(
      stats.verdict,
      vec.verdict,
      `Verdict mismatch for ${vec.name}: got ${stats.verdict}, expected ${vec.verdict}`
    );
    const actual = [
      stats.total_change_pct,
      stats.total_ci_low_pct,
      stats.total_ci_high_pct,
      stats.geomean_change_pct,
      stats.geomean_ci_low_pct,
      stats.geomean_ci_high_pct,
    ];
    for (let i = 0; i < actual.length; i += 1) {
      assert.ok(
        Math.abs(actual[i] - vec.expected[i]) < 1e-6,
        `Vector ${vec.name}[${i}]: got ${actual[i]}, expected ${vec.expected[i]}`
      );
    }
  }
});

test("multi-sample arrays produce deterministic bootstrap CIs and verdict-aware statuses", () => {
  const baseDoc = {
    schema_version: 2,
    metrics: {
      online_routing: { reroute_warm_ms: 100 },
      canvas_and_overlays: { color_mode_swap_ms: 50 },
    },
    samples: {
      "online_routing.reroute_warm_ms": [98, 100, 102, 99, 101],
      "canvas_and_overlays.color_mode_swap_ms": [20, 50, 120, 30, 100],
    },
  };
  const curDoc = {
    schema_version: 2,
    metrics: {
      online_routing: { reroute_warm_ms: 150 },
      canvas_and_overlays: { color_mode_swap_ms: 65 },
    },
    samples: {
      "online_routing.reroute_warm_ms": [148, 150, 152, 149, 151],
      "canvas_and_overlays.color_mode_swap_ms": [15, 65, 180, 25, 150],
    },
  };

  const r1 = compareMetrics(baseDoc, curDoc, { seed: 42, maxRegressionPct: 20 });
  const r2 = compareMetrics(baseDoc, curDoc, { seed: 42, maxRegressionPct: 20 });
  assert.deepEqual(r1.rows, r2.rows);

  const reroute = r1.rows.find((row) => row.key === "online_routing.reroute_warm_ms");
  assert.equal(reroute.status, "regression");
  assert.equal(reroute.verdict, "slower");
  assert.ok(reroute.ciLowPct > 40 && reroute.ciHighPct < 60);

  const noisy = r1.rows.find((row) => row.key === "canvas_and_overlays.color_mode_swap_ms");
  assert.equal(noisy.status, "inconclusive");
  assert.equal(noisy.verdict, "inconclusive");

  const direct = compareSampleArrays([100, 100, 100], [70, 70, 70], {
    direction: "lower",
    thresholdPct: 20,
    seed: 42,
  });
  assert.equal(direct.verdict, "faster");

  const md = buildMarkdown(r1, { baseline: "a.json", current: "b.json" });
  assert.match(md, /95% CI/);
  assert.match(md, /Inconclusive/);
});

test("compares bundle-size-v1 documents for raw, gzip, and brotli deltas", () => {
  const before = {
    schema: "bundle-size-v1",
    git_sha: "aaa1111",
    assets: {
      app_wasm: {
        file: "brouter-ui-old_bg.wasm",
        raw_bytes: 2_000_000,
        gzip_bytes: 700_000,
        brotli_bytes: 550_000,
      },
      worker_wasm: {
        file: "brouter-worker_bg.wasm",
        raw_bytes: 600_000,
        gzip_bytes: 200_000,
        brotli_bytes: 160_000,
      },
    },
    groups: {
      app: {
        label: "App",
        limit_gzip_bytes: 900_000,
        raw_bytes: 2_000_000,
        gzip_bytes: 700_000,
        brotli_bytes: 550_000,
      },
    },
    totals: {
      raw_bytes: 2_600_000,
      gzip_bytes: 900_000,
      brotli_bytes: 710_000,
    },
  };
  const after = {
    schema: "bundle-size-v1",
    git_sha: "bbb2222",
    assets: {
      app_wasm: {
        file: "brouter-ui-new_bg.wasm",
        raw_bytes: 2_600_000,
        gzip_bytes: 920_000,
        brotli_bytes: 720_000,
      },
      worker_wasm: {
        file: "brouter-worker_bg.wasm",
        raw_bytes: 580_000,
        gzip_bytes: 190_000,
        brotli_bytes: 150_000,
      },
    },
    groups: {
      app: {
        label: "App",
        limit_gzip_bytes: 900_000,
        raw_bytes: 2_600_000,
        gzip_bytes: 920_000,
        brotli_bytes: 720_000,
      },
    },
    totals: {
      raw_bytes: 3_180_000,
      gzip_bytes: 1_110_000,
      brotli_bytes: 870_000,
    },
  };

  assert.equal(isBundleSizeDoc(before), true);
  assert.equal(isBundleSizeDoc({ schema_version: 2 }), false);

  const res = compareBundles(before, after, {
    maxRegressionPct: 20,
    maxRegressionAbsBytes: 4096,
  });
  const appAsset = res.assetRows.find((r) => r.key === "app_wasm");
  assert.equal(appAsset.rawDelta, 600_000);
  assert.equal(appAsset.gzipDelta, 220_000);
  assert.equal(appAsset.brotliDelta, 170_000);
  assert.equal(appAsset.status, "regression");

  const workerAsset = res.assetRows.find((r) => r.key === "worker_wasm");
  assert.equal(workerAsset.status, "better");

  const appGroup = res.groupRows.find((r) => r.key === "app");
  assert.equal(appGroup.status, "regression");

  const md = buildBundleMarkdown(res, {
    bundleBefore: "before.json",
    bundleAfter: "after.json",
  });
  assert.match(md, /Per-Asset Breakdown/);
  assert.match(md, /Brotli After/);
});

test("emits comparability warnings for fixture_mode, viewport, and browser mismatches", () => {
  const base = {
    schema_version: 2,
    fixture_mode: "dreieich",
    viewport: { width: 1440, height: 900 },
    browser_version: "136.0.0.0",
    git_sha: "1111111",
    metrics: { boot: { cold_boot_ms: 400 } },
  };
  const cur = {
    schema_version: 2,
    fixture_mode: "full",
    viewport: { width: 1280, height: 720 },
    browser_version: "137.0.0.0",
    git_sha: "2222222",
    metrics: { boot: { cold_boot_ms: 410 } },
  };
  const res = compareMetrics(base, cur);
  const joined = res.warnings.join("\n");
  assert.match(joined, /Fixture mode mismatch/);
  assert.match(joined, /Viewport mismatch/);
  assert.match(joined, /Browser version mismatch/);
});

test("BROUTER_SEGMENTS takes precedence in resolveOfflineTileFixtures and isFullSegmentsDir avoids tiny Dreieich false positives", () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "brouter-perf-test-"));
  const prevEnv = process.env.BROUTER_SEGMENTS;
  try {
    const customDir = path.join(tmpRoot, "custom-dreieich");
    fs.mkdirSync(customDir, { recursive: true });
    fs.writeFileSync(path.join(customDir, "E5_N50.rd5"), Buffer.alloc(1024));
    fs.writeFileSync(path.join(customDir, "E5_N45.rd5"), Buffer.alloc(1024));

    process.env.BROUTER_SEGMENTS = customDir;
    const resolved = resolveOfflineTileFixtures();
    assert.equal(resolved.available, true);
    assert.equal(resolved.source, "BROUTER_SEGMENTS");
    assert.equal(resolved.dir, customDir);

    // Tiny E5_N50/E5_N45 files must NOT be mistaken for full-corpus tiles.
    assert.equal(isFullSegmentsDir(customDir), false);

    // A directory named `segments-full` with one of the 4 tiles IS detected.
    const fullDir = path.join(tmpRoot, "segments-full");
    fs.mkdirSync(fullDir, { recursive: true });
    fs.writeFileSync(path.join(fullDir, "E10_N50.rd5"), Buffer.alloc(64));
    assert.equal(isFullSegmentsDir(fullDir), true);

    // An empty `segments-full` directory is NOT detected as full.
    const emptyFullDir = path.join(tmpRoot, "empty", "segments-full");
    fs.mkdirSync(emptyFullDir, { recursive: true });
    assert.equal(isFullSegmentsDir(emptyFullDir), false);
  } finally {
    if (prevEnv === undefined) delete process.env.BROUTER_SEGMENTS;
    else process.env.BROUTER_SEGMENTS = prevEnv;
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test("CLI supports --bundle-before/--bundle-after and auto-detects bundle-size-v1", () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "brouter-bundle-cli-"));
  try {
    const beforePath = path.join(tmpRoot, "before.json");
    const afterPath = path.join(tmpRoot, "after.json");
    const mdPath = path.join(tmpRoot, "diff.md");
    const makeDoc = (gzip) => ({
      schema: "bundle-size-v1",
      assets: {
        app_wasm: {
          file: "brouter-ui_bg.wasm",
          raw_bytes: gzip * 3,
          gzip_bytes: gzip,
          brotli_bytes: Math.round(gzip * 0.8),
        },
      },
      groups: {
        app: {
          label: "App",
          limit_gzip_bytes: 900_000,
          raw_bytes: gzip * 3,
          gzip_bytes: gzip,
          brotli_bytes: Math.round(gzip * 0.8),
        },
      },
      totals: {
        raw_bytes: gzip * 3,
        gzip_bytes: gzip,
        brotli_bytes: Math.round(gzip * 0.8),
      },
    });
    fs.writeFileSync(beforePath, JSON.stringify(makeDoc(500_000)));
    fs.writeFileSync(afterPath, JSON.stringify(makeDoc(490_000)));

    const cli = path.join(__dirname, "perf-compare.mjs");
    const stdout = execFileSync(
      process.execPath,
      [cli, "--bundle-before", beforePath, "--bundle-after", afterPath, "--markdown-out", mdPath],
      { encoding: "utf-8" }
    );
    assert.match(stdout, /app_wasm/);
    assert.match(stdout, /Better/);
    assert.ok(fs.existsSync(mdPath));
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});

test("excludes derived *_stats.* subkeys so they never double-gate or bypass bootstrap CIs", () => {
  const base = {
    schema_version: 2,
    metrics: {
      canvas_and_overlays: {
        color_mode_swap_ms: 100,
        color_mode_swap_stats: { count: 3, p50_ms: 100, total_ms: 300 },
      },
    },
    samples: {
      "canvas_and_overlays.color_mode_swap_ms": [95, 100, 105],
    },
  };
  const cur = {
    schema_version: 2,
    metrics: {
      canvas_and_overlays: {
        color_mode_swap_ms: 140,
        color_mode_swap_stats: { count: 9, p50_ms: 140, total_ms: 1260 },
      },
    },
    samples: {
      "canvas_and_overlays.color_mode_swap_ms": [100, 140, 150],
    },
  };
  const res = compareMetrics(base, cur);
  const comparedKeys = res.rows.map((r) => r.key);
  assert.ok(comparedKeys.includes("canvas_and_overlays.color_mode_swap_ms"));
  assert.equal(
    comparedKeys.some((k) => k.includes("_stats.")),
    false
  );
  assert.ok(res.excluded.some((e) => e.key.includes("color_mode_swap_stats.p50_ms")));
  assert.ok(res.excluded.some((e) => e.key.includes("color_mode_swap_stats.total_ms")));
});

test("warns on completed=false partial reports and fails under --fail-on-regression", () => {
  const base = {
    schema_version: 2,
    metrics: { boot: { cold_boot_ms: 400 } },
  };
  const partialCur = {
    schema_version: 2,
    completed: false,
    failed_error: "Timeout waiting for route",
    metrics: { boot: { cold_boot_ms: 390 } },
  };
  const res = compareMetrics(base, partialCur);
  assert.equal(res.incomplete.baseline, false);
  assert.equal(res.incomplete.current, true);
  assert.match(res.warnings.join("\n"), /Current report is incomplete/);

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "brouter-incomplete-cli-"));
  try {
    const basePath = path.join(tmpRoot, "base.json");
    const curPath = path.join(tmpRoot, "cur.json");
    fs.writeFileSync(basePath, JSON.stringify(base));
    fs.writeFileSync(curPath, JSON.stringify(partialCur));
    const cli = path.join(__dirname, "perf-compare.mjs");
    assert.throws(
      () =>
        execFileSync(
          process.execPath,
          [cli, "--baseline", basePath, "--current", curPath, "--fail-on-regression"],
          { encoding: "utf-8", stdio: "pipe" }
        ),
      (err) => err.status === 1
    );
    // --bundle-before/--bundle-after rejects non-bundle JSON with exit code 2.
    assert.throws(
      () =>
        execFileSync(
          process.execPath,
          [cli, "--bundle-before", basePath, "--bundle-after", curPath],
          { encoding: "utf-8", stdio: "pipe" }
        ),
      (err) => err.status === 2
    );
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
});
