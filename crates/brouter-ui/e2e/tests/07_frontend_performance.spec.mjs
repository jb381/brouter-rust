import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  addWaypointByCoords,
  navTab,
  openApp,
  openPlanner,
  parseDistanceMeters,
  setupPage,
  usingFullSegments,
  waitForRouteSummary,
} from "./helpers.mjs";
import {
  createCdpPerfCollector,
  installPerfProbe,
  resolveOfflineTileFixtures,
  round2,
  summarizeSamples,
} from "./perf_helpers.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const e2eDir = path.resolve(__dirname, "..");

function readGitSha() {
  try {
    return execFileSync("git", ["rev-parse", "--short", "HEAD"], {
      cwd: e2eDir,
      encoding: "utf-8",
      stdio: ["ignore", "pipe", "ignore"],
    }).trim() || null;
  } catch {
    return null;
  }
}

async function waitForUpdatedRouteSummary(page, previousText, expectedDistM = null) {
  const summary = page.locator(".nav-stat-strong");
  await expect(summary).toBeVisible({ timeout: 20_000 });
  if (
    previousText &&
    expectedDistM !== null &&
    Number.isFinite(expectedDistM) &&
    expectedDistM > 0
  ) {
    const prevDist = parseDistanceMeters(previousText);
    const diffM = Number.isFinite(prevDist) ? Math.abs(prevDist - expectedDistM) : Infinity;
    const shouldDiffer = expectedDistM >= 1000 ? diffM >= 15 : diffM >= 5;
    if (shouldDiffer) {
      await expect(summary).not.toHaveText(previousText, { timeout: 20_000 });
    }
  }
  await expect(page.locator(".map-loading-pill")).toHaveCount(0, { timeout: 20_000 });
  return ((await summary.textContent()) || "").trim();
}

function buildSummaryFlat(metrics) {
  const boot = metrics.boot || {};
  const online = metrics.online_routing || {};
  const hover = metrics.elevation_hover || {};
  const canvas = metrics.canvas_and_overlays || {};
  const panZoom = canvas.pan_zoom || {};
  const squadrats = canvas.squadrats || {};
  const poi = canvas.poi || {};
  const offline = metrics.offline_wasm || {};

  const entries = [
    ["cold_boot_ms", boot.cold_boot_ms],
    ["warm_boot_ms", boot.warm_boot_ms],
    ["dom_content_loaded_ms", boot.dom_content_loaded_ms],
    ["fcp_ms", boot.fcp_ms],
    ["lcp_ms", boot.lcp_ms],
    ["app_hydrated_ms", boot.app_hydrated_ms],
    ["first_map_frame_ms", boot.first_map_frame_ms],
    ["boot_long_tasks_count", boot.long_tasks_count],
    ["boot_long_tasks_max_ms", boot.long_tasks_max_ms],
    ["short_route_ms", online.first_route_ms],
    ["short_route_load_and_render_ms", online.first_route_ms],
    ["route_network_ms", online.network_ms],
    ["ui_render_ms", online.ui_render_ms],
    ["reroute_ms", online.reroute_ms],
    ["reroute_warm_ms", online.reroute_warm_ms],
    ["multi_waypoint_route_ms", online.multi_waypoint_route_ms],
    ["hover_avg_ms", hover.avg_ms],
    ["elevation_hover_avg_ms", hover.avg_ms],
    ["hover_frames", hover.frames],
    ["hover_p50_ms", hover.p50_ms],
    ["hover_p95_ms", hover.p95_ms],
    ["hover_p99_ms", hover.p99_ms],
    ["hover_max_ms", hover.max_ms],
    ["hover_dropped_frames", hover.dropped_frames],
    ["hover_long_frames_50ms", hover.long_frames_50ms],
    ["pan_zoom_p95_ms", panZoom.p95_ms],
    ["pan_zoom_max_ms", panZoom.max_ms],
    ["color_mode_swap_ms", canvas.color_mode_swap_ms],
    ["squadrats_ingest_ms", squadrats.ingest_ms],
    ["squadrats_route_new_ms", squadrats.route_new_ms],
    ["squadrats_pan_zoom_p95_ms", squadrats.pan_zoom_p95_ms],
    ["squadrats_pan_zoom_max_ms", squadrats.pan_zoom_max_ms],
    ["poi_fetch_project_render_ms", poi.fetch_project_render_ms],
    ["poi_main_thread_max_gap_ms", poi.main_thread_max_gap_ms],
    ["poi_show_more_ms", poi.show_more_ms],
  ];

  const summaryFlat = {};
  for (const [key, value] of entries) {
    if (typeof value === "number" && Number.isFinite(value)) {
      summaryFlat[key] = value;
    }
  }

  if (online.long_route && !online.long_route.skipped) {
    if (typeof online.long_route.long_route_ms === "number") {
      summaryFlat.long_route_ms = online.long_route.long_route_ms;
      summaryFlat.long_180km_route_render_ms = online.long_route.long_route_ms;
    }
  }
  if (offline && !offline.skipped && typeof offline.worker_boot_ms === "number") {
    Object.assign(summaryFlat, {
      worker_boot_ms: offline.worker_boot_ms,
      rd5_transfer_ingest_ms: offline.rd5_transfer_ingest_ms,
      rd5_total_bytes: offline.rd5_total_bytes,
      rd5_throughput_mb_s: offline.rd5_throughput_mb_s,
      offline_route_cold_ms: offline.offline_route_cold_ms,
      offline_route_warm_ms: offline.offline_route_warm_ms,
      main_thread_max_frame_gap_ms: offline.main_thread_max_frame_gap_ms,
      main_thread_p95_frame_ms: offline.main_thread_p95_frame_ms,
      main_thread_dropped_frames: offline.main_thread_dropped_frames,
      main_thread_long_tasks_count: offline.main_thread_long_tasks_count,
      main_thread_long_tasks_max_ms: offline.main_thread_long_tasks_max_ms,
    });
  }
  return summaryFlat;
}

test.describe.configure({ mode: "serial" });

function isRouteResponse(response) {
  try {
    const url = new URL(response.url());
    return (
      url.pathname === "/brouter" &&
      url.searchParams.get("preview") !== "1" &&
      response.request().method() === "GET"
    );
  } catch {
    return false;
  }
}

function routeDistanceFromJson(json) {
  const properties = json?.features?.[0]?.properties;
  const value = Number(properties?.["track-length"] ?? properties?.trackLength ?? 0);
  return Number.isFinite(value) ? value : 0;
}

async function waitForRafs(page, count = 2) {
  await page.evaluate(
    (frames) =>
      new Promise((resolve) => {
        let remaining = Math.max(1, frames);
        const step = () => {
          remaining -= 1;
          if (remaining <= 0) resolve(performance.now());
          else requestAnimationFrame(step);
        };
        requestAnimationFrame(step);
      }),
    count
  );
}

async function fillWaypointSearch(page, stop, lat, lon) {
  const label = stop === "A" ? "Choose a starting point" : "Choose a destination";
  const box = page.locator(".stop-search").filter({ has: page.getByLabel(label) });
  const input = box.getByLabel(label);
  await expect(input).toBeEnabled();
  await input.fill(`${lat}, ${lon}`);
  await input.press("Enter");
  const resultBtn = box.locator(".search-result-main").first();
  await expect(resultBtn).toBeVisible();
  return resultBtn;
}

async function getLatestRouteResource(page) {
  const entry = await page.evaluate(() => {
    const entries = window.__perf
      .getResources()
      .filter((item) => {
        if (item.pathname !== "/brouter") return false;
        try {
          return new URL(item.name, location.href).searchParams.get("preview") !== "1";
        } catch {
          return true;
        }
      })
      .sort((a, b) => a.start_time - b.start_time);
    return entries.length > 0 ? entries[entries.length - 1] : null;
  });
  return entry;
}

async function runPanZoomPacing(page, label, mid, zoom, cycles = 10) {
  return page.evaluate(
    async ({ label: frameLabel, mid: center, zoom: baseZoom, cycles: loopCount }) => {
      const perf = window.__perf;
      const mapEl = document.querySelector("#brouter-map");
      const rect = mapEl.getBoundingClientRect();
      const cx = rect.left + rect.width * 0.6;
      const cy = rect.top + rect.height * 0.5;
      const nextFrame = () => new Promise((resolve) => requestAnimationFrame(resolve));
      const offsets = [
        [0.0015, 0.001],
        [-0.0015, 0.0008],
        [0.0012, -0.0012],
        [-0.0012, -0.0009],
      ];
      const zoomIn = document.querySelector(".leaflet-control-zoom-in");
      const zoomOut = document.querySelector(".leaflet-control-zoom-out");
      perf.startFrames(frameLabel);
      for (let i = 0; i < loopCount; i += 1) {
        const [dLon, dLat] = offsets[i % offsets.length];
        window.__brouterMap.panToZoom(center.lon + dLon, center.lat + dLat, baseZoom);
        await nextFrame();
        if (i % 3 === 0 && zoomIn) {
          zoomIn.click();
        } else if (i % 3 === 2 && zoomOut) {
          zoomOut.click();
        } else {
          mapEl.dispatchEvent(
            new WheelEvent("wheel", {
              deltaY: i % 2 === 0 ? -64 : 64,
              clientX: cx,
              clientY: cy,
              bubbles: true,
              cancelable: true,
            })
          );
        }
        await nextFrame();
        await nextFrame();
      }
      window.__brouterMap.panToZoom(center.lon, center.lat, baseZoom);
      await nextFrame();
      await nextFrame();
      return perf.stopFrames(frameLabel);
    },
    { label, mid, zoom, cycles }
  );
}

test("measures boot, online routing, elevation hover, offline WASM & canvas/overlay performance", async ({
  page,
}, testInfo) => {
  test.setTimeout(240_000);
  const tracker = await setupPage(page);
  await installPerfProbe(page);
  const viewport = page.viewportSize() || { width: 1440, height: 900 };
  const fixtureMode = usingFullSegments ? "full" : "dreieich";
  const browserVersion = page.context().browser()?.version() ?? null;
  const gitSha = readGitSha();
  const perfSamples = Math.max(
    1,
    Number.parseInt(process.env.PERF_SAMPLES || "1", 10) || 1
  );
  const metrics = {
    boot: {},
    online_routing: {},
    elevation_hover: {},
    offline_wasm: {},
    canvas_and_overlays: {},
    cdp_metrics: {},
  };
  const samples = {};
  let completed = false;
  let failedError = null;
  const cdp = await createCdpPerfCollector(page);

  try {
    // -------------------------------------------------------------------------
    // 1. Cold & Warm boot
    // -------------------------------------------------------------------------
    const tCold0 = performance.now();
    await openApp(page);
    const coldAppHydratedMs = await page.evaluate(() => performance.now());
    await waitForRafs(page, 2);
    const coldFirstMapFrameMs = await page.evaluate(() => performance.now());
    const coldBootMs = performance.now() - tCold0;
    const coldSnapshot = await page.evaluate(() => window.__perf.getBootSnapshot());

    const tWarm0 = performance.now();
    await openApp(page);
    const warmAppHydratedMs = await page.evaluate(() => performance.now());
    await waitForRafs(page, 2);
    const warmFirstMapFrameMs = await page.evaluate(() => performance.now());
    const warmBootMs = performance.now() - tWarm0;
    const warmSnapshot = await page.evaluate(() => window.__perf.getBootSnapshot());
    const cdpBootSnap = cdp ? await cdp.snapshot() : null;
    metrics.cdp_metrics.after_boot = cdpBootSnap || {
      skipped: true,
      reason: "CDP unavailable",
    };

    metrics.boot = {
      cold_boot_ms: round2(coldBootMs),
      warm_boot_ms: round2(warmBootMs),
      dom_content_loaded_ms: coldSnapshot.dom_content_loaded_ms,
      load_event_end_ms: coldSnapshot.load_event_end_ms,
      fcp_ms: coldSnapshot.fcp_ms,
      lcp_ms: coldSnapshot.lcp_ms,
      app_hydrated_ms: round2(coldAppHydratedMs),
      first_map_frame_ms: round2(coldFirstMapFrameMs),
      long_tasks_count: coldSnapshot.long_tasks_count,
      long_tasks_max_ms: coldSnapshot.long_tasks_max_ms,
      long_tasks_total_ms: coldSnapshot.long_tasks_total_ms,
      js_resource_count: coldSnapshot.js_resource_count,
      js_transfer_bytes: coldSnapshot.js_transfer_bytes,
      wasm_resource_count: coldSnapshot.wasm_resource_count,
      wasm_fetch_ms: coldSnapshot.wasm_fetch_ms,
      wasm_transfer_bytes: coldSnapshot.wasm_transfer_bytes,
      wasm_decoded_bytes: coldSnapshot.wasm_decoded_bytes,
      resource_count: coldSnapshot.resource_count,
      warm: {
        dom_content_loaded_ms: warmSnapshot.dom_content_loaded_ms,
        load_event_end_ms: warmSnapshot.load_event_end_ms,
        fcp_ms: warmSnapshot.fcp_ms,
        lcp_ms: warmSnapshot.lcp_ms,
        app_hydrated_ms: round2(warmAppHydratedMs),
        first_map_frame_ms: round2(warmFirstMapFrameMs),
        long_tasks_count: warmSnapshot.long_tasks_count,
        long_tasks_max_ms: warmSnapshot.long_tasks_max_ms,
        long_tasks_total_ms: warmSnapshot.long_tasks_total_ms,
        js_resource_count: warmSnapshot.js_resource_count,
        js_transfer_bytes: warmSnapshot.js_transfer_bytes,
        wasm_resource_count: warmSnapshot.wasm_resource_count,
        wasm_fetch_ms: warmSnapshot.wasm_fetch_ms,
        wasm_transfer_bytes: warmSnapshot.wasm_transfer_bytes,
        wasm_decoded_bytes: warmSnapshot.wasm_decoded_bytes,
        resource_count: warmSnapshot.resource_count,
      },
    };

  // -------------------------------------------------------------------------
  // 2. Online route load, reroute & multi-waypoint route (hydrated page)
  // -------------------------------------------------------------------------
  await openPlanner(page);
  await addWaypointByCoords(page, TEST_ROUTE.a.lat, TEST_ROUTE.a.lon, "A");
  const destinationBtn = await fillWaypointSearch(
    page,
    "B",
    TEST_ROUTE.b.lat,
    TEST_ROUTE.b.lon
  );

  const tRoute0 = performance.now();
  const firstRouteResponsePromise = page.waitForResponse(isRouteResponse);
  await destinationBtn.click();
  const firstRouteResponse = await firstRouteResponsePromise;
  const tRouteResponse = performance.now();
  const firstRouteDistText = await waitForRouteSummary(page);
  await waitForRafs(page, 2);
  const tRouteDone = performance.now();
  const firstRouteMs = round2(tRouteDone - tRoute0);
  const firstRouteUiMs = round2(tRouteDone - tRouteResponse);
  const firstRouteJson = await firstRouteResponse.json();
  const firstRouteDist = parseDistanceMeters(firstRouteDistText);
  const firstRouteJsonDist = routeDistanceFromJson(firstRouteJson);
  expect(firstRouteDist).toBeGreaterThan(0);
  expect(firstRouteJsonDist).toBeGreaterThan(0);
  await expect(page.locator(".leaflet-overlay-pane canvas").first()).toBeVisible();
  const firstRouteResource = await getLatestRouteResource(page);
  const firstNetworkMs = firstRouteResource ? firstRouteResource.duration : 0;

  // Reroute by switching routing profile
  const rerouteResponsePromise = page.waitForResponse((response) => {
    if (!isRouteResponse(response)) return false;
    try {
      return new URL(response.url()).searchParams.get("profile") === "fastbike";
    } catch {
      return false;
    }
  });
  const tReroute0 = performance.now();
  await page.locator(".nav-profile-select").selectOption("fastbike");
  const rerouteResponse = await rerouteResponsePromise;
  const tRerouteResponse = performance.now();
  const rerouteJson = await rerouteResponse.json();
  const rerouteExpectedDist = routeDistanceFromJson(rerouteJson);
  const rerouteDistText = await waitForUpdatedRouteSummary(
    page,
    firstRouteDistText,
    rerouteExpectedDist
  );
  await waitForRafs(page, 2);
  const tRerouteDone = performance.now();
  const rerouteMs = round2(tRerouteDone - tReroute0);
  const rerouteUiMs = round2(tRerouteDone - tRerouteResponse);
  const rerouteDist = parseDistanceMeters(rerouteDistText);
  expect(rerouteDist).toBeGreaterThan(0);
  const rerouteResource = await getLatestRouteResource(page);
  const rerouteNetworkMs = rerouteResource ? rerouteResource.duration : 0;

  // Repeated identical warm-server reroutes (tretvieh -> fastbike) when PERF_SAMPLES > 1.
  // Each extra sample reloads the permalink so the client route cache starts cold and every
  // trial measures the same profile/route pair identically.
  const warmRerouteSamples = [rerouteMs];
  for (let i = 1; i < perfSamples; i += 1) {
    await openApp(page, TEST_ROUTE.hash);
    await openPlanner(page);
    const baseText = await waitForRouteSummary(page);
    const warmPromise = page.waitForResponse((response) => {
      if (!isRouteResponse(response)) return false;
      try {
        return new URL(response.url()).searchParams.get("profile") === "fastbike";
      } catch {
        return false;
      }
    });
    const tWarmReroute0 = performance.now();
    await page.locator(".nav-profile-select").selectOption("fastbike");
    const warmResp = await warmPromise;
    const warmJson = await warmResp.json();
    await waitForUpdatedRouteSummary(page, baseText, routeDistanceFromJson(warmJson));
    await waitForRafs(page, 2);
    warmRerouteSamples.push(round2(performance.now() - tWarmReroute0));
  }
  const rerouteWarmStats = summarizeSamples(warmRerouteSamples);
  if (warmRerouteSamples.length >= 2) {
    samples["online_routing.reroute_warm_ms"] = warmRerouteSamples;
  }

  // Multi-waypoint route: add a 3rd waypoint via the map coordinate search box
  // (deterministic, avoids fragile map-pixel hit-testing across viewport/sidebar layouts).
  const mapSearchInput = page.getByLabel("Search places or coordinates");
  await expect(mapSearchInput).toBeVisible();
  await mapSearchInput.fill(`${TEST_ROUTE.mid.lat}, ${TEST_ROUTE.mid.lon}`);
  await mapSearchInput.press("Enter");
  const addThirdStopBtn = page.locator(".search-add-btn").first();
  await expect(addThirdStopBtn).toBeVisible({ timeout: 10_000 });
  const tMulti0 = performance.now();
  const multiResponsePromise = page.waitForResponse(isRouteResponse);
  await addThirdStopBtn.click();
  const multiResponse = await multiResponsePromise;
  const tMultiResponse = performance.now();
  await expect(page.locator(".stops .wpt-row")).toHaveCount(3, { timeout: 10_000 });
  const multiDistText = await waitForRouteSummary(page);
  await waitForRafs(page, 2);
  const tMultiDone = performance.now();
  const multiRouteMs = round2(tMultiDone - tMulti0);
  const multiUiMs = round2(tMultiDone - tMultiResponse);
  const multiDist = parseDistanceMeters(multiDistText);
  expect(multiDist).toBeGreaterThan(0);
  const multiJson = await multiResponse.json();
  expect(routeDistanceFromJson(multiJson)).toBeGreaterThan(0);
  const multiResource = await getLatestRouteResource(page);
  const multiNetworkMs = multiResource ? multiResource.duration : 0;

  metrics.online_routing = {
    route_name: TEST_ROUTE.name,
    distance_m: firstRouteJsonDist,
    first_route_ms: firstRouteMs,
    network_ms: firstNetworkMs,
    ui_render_ms: firstRouteUiMs,
    route_transfer_bytes: firstRouteResource ? firstRouteResource.transfer_size : 0,
    reroute_ms: rerouteMs,
    reroute_network_ms: rerouteNetworkMs,
    reroute_ui_render_ms: rerouteUiMs,
    reroute_distance_m: rerouteDist,
    reroute_warm_ms: rerouteWarmStats.p50_ms,
    reroute_warm_stats: rerouteWarmStats,
    multi_waypoint_route_ms: multiRouteMs,
    multi_waypoint_network_ms: multiNetworkMs,
    multi_waypoint_ui_render_ms: multiUiMs,
    multi_waypoint_count: 3,
    multi_waypoint_distance_m: multiDist,
    long_route: {},
  };

  // -------------------------------------------------------------------------
  // 3. Elevation profile hover frame pacing
  // -------------------------------------------------------------------------
  const drawer = page.locator(".elevation-drawer");
  await expect(drawer).toBeVisible();
  if (await drawer.evaluate((el) => el.classList.contains("elevation-collapsed"))) {
    await drawer.locator(".ele-collapse-btn").click();
  }
  await expect(page.locator(".elevation-svg")).toBeVisible();

  const hoverResult = await page.evaluate(async () => {
    const perf = window.__perf;
    const plot = document.querySelector(".ele-plot-area");
    const rect = plot.getBoundingClientRect();
    const nextFrame = () => new Promise((resolve) => requestAnimationFrame(resolve));
    const dispatchMove = (fraction) => {
      plot.dispatchEvent(
        new PointerEvent("pointermove", {
          clientX: rect.left + rect.width * fraction,
          clientY: rect.top + rect.height * 0.5,
          pointerId: 1,
          pointerType: "mouse",
          isPrimary: true,
          bubbles: true,
          cancelable: true,
        })
      );
    };
    const readCrosshair = () =>
      document.querySelector(".ele-crosshair")?.style.left || "";
    const readTooltip = () =>
      document.querySelector(".ele-tooltip")?.textContent || "";

    // Prime the tooltip at the midpoint so the sweep verifies movement.
    dispatchMove(0.5);
    await nextFrame();
    await nextFrame();
    const initialCrosshair = readCrosshair();
    const initialTooltip = readTooltip();

    perf.startFrames("ele_hover");
    const moves = 90;
    for (let i = 0; i < moves; i += 1) {
      await nextFrame();
      dispatchMove(0.06 + (i / (moves - 1)) * 0.88);
    }
    await nextFrame();
    await nextFrame();
    const stats = perf.stopFrames("ele_hover");
    const finalCrosshair = readCrosshair();
    const finalTooltip = readTooltip();
    return {
      stats,
      moves,
      initial_crosshair: initialCrosshair,
      final_crosshair: finalCrosshair,
      initial_tooltip: initialTooltip,
      final_tooltip: finalTooltip,
    };
  });

  await expect(page.locator(".ele-tooltip")).toBeVisible();
  await expect(page.locator(".ele-crosshair")).toBeVisible();
  expect(hoverResult.final_crosshair).not.toBe(hoverResult.initial_crosshair);
  expect(hoverResult.final_tooltip.length).toBeGreaterThan(0);
  const hoverStats = hoverResult.stats;
  expect(hoverStats.frames).toBeGreaterThan(0);
  metrics.elevation_hover = {
    ...hoverStats,
    moves: hoverResult.moves,
    tooltip_updated:
      hoverResult.final_crosshair !== hoverResult.initial_crosshair &&
      hoverResult.final_tooltip.length > 0,
    initial_crosshair: hoverResult.initial_crosshair,
    final_crosshair: hoverResult.final_crosshair,
    tooltip_sample: hoverResult.final_tooltip.slice(0, 80),
  };

  const cdpOnlineSnap = cdp ? await cdp.snapshot() : null;
  metrics.cdp_metrics.after_online_routing = cdp
    ? cdp.delta(cdpBootSnap, cdpOnlineSnap) || { skipped: true, reason: "CDP unavailable" }
    : { skipped: true, reason: "CDP unavailable" };

  // -------------------------------------------------------------------------
  // 2b. Optional 180 km long route (requires segments-full)
  // -------------------------------------------------------------------------
  if (usingFullSegments) {
    await page.goto("about:blank");
    let tLongResponse = null;
    const longResponsePromise = page.waitForResponse(isRouteResponse).then((resp) => {
      tLongResponse = performance.now();
      return resp;
    });
    const tLong0 = performance.now();
    await openApp(
      page,
      "#map=9/50.52/7.82&lonlats=8.6821,50.1109;6.9570,50.9375&profile=tretvieh"
    );
    await openPlanner(page);
    await longResponsePromise;
    const longDistText = await waitForRouteSummary(page);
    await waitForRafs(page, 2);
    const tLongDone = performance.now();
    const longMs = tLongDone - tLong0;
    const longDist = parseDistanceMeters(longDistText);
    expect(longDist).toBeGreaterThan(0);
    const longResource = await getLatestRouteResource(page);
    const longNetworkMs = longResource ? longResource.duration : 0;
    const longUiRenderMs =
      tLongResponse !== null
        ? round2(Math.max(0, tLongDone - tLongResponse))
        : round2(Math.max(0, longMs - longNetworkMs));

    const longDrawer = page.locator(".elevation-drawer");
    if (await longDrawer.evaluate((el) => el.classList.contains("elevation-collapsed"))) {
      await longDrawer.locator(".ele-collapse-btn").click();
    }
    await expect(page.locator(".elevation-svg")).toBeVisible();
    const svgPaths = await page.locator(".elevation-svg path").count();
    expect(svgPaths).toBeLessThanOrEqual(500);

    metrics.online_routing.long_route = {
      long_route_ms: round2(longMs),
      distance_m: longDist,
      network_ms: longNetworkMs,
      ui_render_ms: longUiRenderMs,
      elevation_svg_paths: svgPaths,
    };
  } else {
    metrics.online_routing.long_route = {
      skipped: true,
      reason: "requires segments-full",
    };
  }

  // -------------------------------------------------------------------------
  // 4. Offline WASM web worker, .rd5 transfer & main-thread responsiveness
  // -------------------------------------------------------------------------
  const offlineFixtures = resolveOfflineTileFixtures();
  await page.goto("about:blank");
  if (!offlineFixtures.available) {
    metrics.offline_wasm = {
      skipped: true,
      reason: offlineFixtures.reason || "offline .rd5 fixtures unavailable",
      fixture_total_bytes: offlineFixtures.total_bytes,
      fixture_tile_count: offlineFixtures.tile_count,
    };
  } else {
    await openApp(page);
    await openPlanner(page);
    const nav = page.getByRole("navigation", { name: "Planner" });
    await nav.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Offline routing" }).click();

    const rd5Input = page.locator('input[type="file"][accept=".rd5"]');
    const tUpload0 = performance.now();
    await rd5Input.setInputFiles(offlineFixtures.tile_paths);
    await expect(page.locator(".sidebar")).toContainText(
      `Loaded ${offlineFixtures.tile_count} file`,
      { timeout: 30_000 }
    );
    const uploadWallMs = performance.now() - tUpload0;
    await expect(page.getByRole("button", { name: "On this device" })).toHaveClass(
      /active/
    );
    await waitForRafs(page, 2);
    const uploadStats = await page.evaluate(() => window.__perf.getWorkerStats());

    expect(uploadStats.worker_starts).toBeGreaterThanOrEqual(1);
    expect(uploadStats.worker_ready_count).toBeGreaterThanOrEqual(1);
    expect(uploadStats.worker_boot_ms).not.toBeNull();
    expect(uploadStats.rd5_insert_reply_count).toBeGreaterThanOrEqual(
      offlineFixtures.tile_count
    );
    const workerBootMs = round2(uploadStats.worker_boot_ms);
    const rd5TransferIngestMs = round2(
      uploadStats.rd5_transfer_ingest_ms > 0
        ? uploadStats.rd5_transfer_ingest_ms
        : uploadWallMs
    );
    const rd5TotalBytes =
      uploadStats.rd5_total_transfer_bytes > 0
        ? uploadStats.rd5_total_transfer_bytes
        : offlineFixtures.total_bytes;
    expect(rd5TotalBytes).toBeGreaterThan(0);
    const rd5ThroughputMbS =
      rd5TransferIngestMs > 0
        ? round2(
            rd5TotalBytes / (1024 * 1024) / (rd5TransferIngestMs / 1000)
          )
        : 0;

    // Hard-block backend /brouter endpoints during offline routing.
    let serverRouteCalls = 0;
    const blockMatcher = (url) => /^\/brouter(\/|$)/.test(url.pathname);
    const blockHandler = (route) => {
      serverRouteCalls += 1;
      route.abort("blockedbyclient");
    };
    await page.route(blockMatcher, blockHandler);
    try {
      await nav.getByRole("button", { name: "Plan", exact: true }).click();
      await page.getByLabel("Routing Profile").selectOption("vibepacking");
      await addWaypointByCoords(page, 50.002515, 8.720897, "A");
      const offlineDestBtn = await fillWaypointSearch(
        page,
        "B",
        49.99751,
        8.723658
      );

      const beforeCold = await page.evaluate(() => window.__perf.getWorkerStats());
      await page.evaluate(() => window.__perf.startFrames("offline_route"));
      const tOfflineCold0 = performance.now();
      await offlineDestBtn.click();
      await page.waitForFunction(
        (previous) => window.__perf.getWorkerStats().route_reply_count > previous,
        beforeCold.route_reply_count,
        { timeout: 20_000 }
      );
      const coldDistText = await waitForRouteSummary(page);
      await waitForRafs(page, 2);
      const offlineColdMs = performance.now() - tOfflineCold0;
      const coldDist = parseDistanceMeters(coldDistText);
      expect(coldDist).toBeGreaterThan(500);
      expect(coldDist).toBeLessThan(3000);

      const beforeWarm = await page.evaluate(() => window.__perf.getWorkerStats());
      const tOfflineWarm0 = performance.now();
      await page.getByTitle("Reverse route").click();
      await page.waitForFunction(
        (previous) => window.__perf.getWorkerStats().route_reply_count > previous,
        beforeWarm.route_reply_count,
        { timeout: 20_000 }
      );
      const warmDistText = await waitForRouteSummary(page);
      await waitForRafs(page, 2);
      const offlineWarmMs = performance.now() - tOfflineWarm0;
      const warmDist = parseDistanceMeters(warmDistText);
      expect(warmDist).toBeGreaterThan(500);
      expect(warmDist).toBeLessThan(3000);

      const offlineFrames = await page.evaluate(() =>
        window.__perf.stopFrames("offline_route")
      );
      expect(offlineFrames.frames).toBeGreaterThan(0);
      expect(serverRouteCalls).toBe(0);

      metrics.offline_wasm = {
        fixture_source: offlineFixtures.source,
        fixture_mode: offlineFixtures.mode,
        fixture_tile_count: offlineFixtures.tile_count,
        fixture_total_bytes: offlineFixtures.total_bytes,
        rd5_total_bytes: rd5TotalBytes,
        rd5_transfer_ingest_ms: rd5TransferIngestMs,
        rd5_throughput_mb_s: rd5ThroughputMbS,
        rd5_upload_wall_ms: round2(uploadWallMs),
        worker_starts: uploadStats.worker_starts,
        worker_boot_ms: workerBootMs,
        worker_construct_at_ms: uploadStats.worker_construct_at_ms,
        worker_ready_at_ms: uploadStats.worker_ready_at_ms,
        offline_route_cold_ms: round2(offlineColdMs),
        offline_route_warm_ms: round2(offlineWarmMs),
        offline_route_distance_m: coldDist,
        offline_route_reverse_distance_m: warmDist,
        main_thread_max_frame_gap_ms: offlineFrames.max_ms,
        main_thread_p95_frame_ms: offlineFrames.p95_ms,
        main_thread_dropped_frames: offlineFrames.dropped_frames,
        main_thread_long_frames_50ms: offlineFrames.long_frames_50ms,
        main_thread_long_tasks_count: offlineFrames.long_tasks_count,
        main_thread_long_tasks_max_ms: offlineFrames.long_tasks_max_ms,
        server_route_calls: serverRouteCalls,
      };
    } finally {
      await page.unroute(blockMatcher, blockHandler);
    }
  }

  // -------------------------------------------------------------------------
  // 5. Canvas/TypedArray rendering, Squadrats & POI projection
  // -------------------------------------------------------------------------
  await page.goto("about:blank");
  await openApp(page, TEST_ROUTE.hash);
  await openPlanner(page);
  const canvasRouteDistText = await waitForRouteSummary(page);
  await waitForRafs(page, 2);
  const cdpCanvasStartSnap = cdp ? await cdp.snapshot() : null;
  const canvasRouteDist = parseDistanceMeters(canvasRouteDistText);
  expect(canvasRouteDist).toBeGreaterThan(0);
  await expect(page.locator(".leaflet-overlay-pane canvas").first()).toBeVisible();

  // Color mode toggle latency (Slope <-> Blue), multi-sample
  const canvasDrawer = page.locator(".elevation-drawer");
  await expect(canvasDrawer).toBeVisible();
  if (await canvasDrawer.evaluate((el) => el.classList.contains("elevation-collapsed"))) {
    await canvasDrawer.locator(".ele-collapse-btn").click();
  }
  await expect(page.locator(".elevation-svg")).toBeVisible();
  const blueBtn = canvasDrawer.getByRole("button", { name: "Blue", exact: true });
  const slopeBtn = canvasDrawer.getByRole("button", { name: "Slope", exact: true });
  const colorSwapSamples = [];
  for (let i = 0; i < perfSamples; i += 1) {
    const tColor0 = performance.now();
    await blueBtn.click();
    await expect(blueBtn).toHaveClass(/active/);
    await waitForRafs(page, 2);
    colorSwapSamples.push(round2(performance.now() - tColor0));
    await slopeBtn.click();
    await expect(slopeBtn).toHaveClass(/active/);
    await waitForRafs(page, 2);
  }
  const colorModeSwapStats = summarizeSamples(colorSwapSamples);
  const colorModeSwapMs = colorModeSwapStats.p50_ms;
  if (colorSwapSamples.length >= 2) {
    samples["canvas_and_overlays.color_mode_swap_ms"] = colorSwapSamples;
  }

  // Route canvas pan/zoom rAF pacing
  const panZoomStats = await runPanZoomPacing(
    page,
    "pan_zoom",
    TEST_ROUTE.mid,
    TEST_ROUTE.zoom,
    9
  );
  expect(panZoomStats.frames).toBeGreaterThan(0);

  // Squadrats synthetic large dataset: 2,000 z14 + 4,000 z17 tiles via Uint32Array
  await page.evaluate(({ mid }) => {
    window.__brouterMap.panToZoom(mid.lon, mid.lat, 15);
  }, { mid: TEST_ROUTE.mid });
  await page.waitForTimeout(450);
  await waitForRafs(page, 2);
  await page.evaluate(() => {
    window.__brouterMap.setSquadratsOptions(
      JSON.stringify({
        visible: true,
        grid_mode: "both",
        opacity: 0.26,
        show_grid: true,
        show_yard: true,
        show_uber: true,
        show_targets: true,
        show_route_new: true,
      })
    );
  });
  await expect(page.locator(".leaflet-squadrats-pane canvas").first()).toBeVisible({
    timeout: 10_000,
  });

  const squadratsTimings = await page.evaluate(({ mid }) => {
    const nextFrame = () => new Promise((resolve) => requestAnimationFrame(resolve));
    const lonToTileX = (lon, zoom) =>
      Math.floor(((lon + 180) / 360) * Math.pow(2, zoom));
    const latToTileY = (lat, zoom) => {
      const rad = (lat * Math.PI) / 180;
      return Math.floor(
        ((1 - Math.log(Math.tan(rad) + 1 / Math.cos(rad)) / Math.PI) / 2) *
          Math.pow(2, zoom)
      );
    };
    const makeTiles = (columns, rows, zoom) => {
      const limit = Math.pow(2, zoom);
      const startX = lonToTileX(mid.lon, zoom) - Math.floor(columns / 2);
      const startY = latToTileY(mid.lat, zoom) - Math.floor(rows / 2);
      const pairs = new Uint32Array(columns * rows * 2);
      let idx = 0;
      for (let x = 0; x < columns; x += 1) {
        for (let y = 0; y < rows; y += 1) {
          pairs[idx++] = ((startX + x) % limit + limit) % limit;
          pairs[idx++] = Math.max(0, Math.min(limit - 1, startY + y));
        }
      }
      return pairs;
    };
    return (async () => {
      const z14 = makeTiles(50, 40, 14); // 2,000 tiles
      const z17 = makeTiles(80, 50, 17); // 4,000 tiles
      const empty = new Uint32Array(0);
      const meta = JSON.stringify({
        z14_uber: null,
        z17_uber: null,
        z17_locked: false,
      });

      const ingestStart = performance.now();
      window.__brouterMap.setSquadratsData(
        z14,
        z17,
        empty,
        empty,
        empty,
        empty,
        meta
      );
      const ingestSyncMs = performance.now() - ingestStart;
      await nextFrame();
      await nextFrame();
      const ingestTotalMs = performance.now() - ingestStart;

      const newZ14 = makeTiles(10, 10, 14); // 100 new z14 route tiles
      const newZ17 = makeTiles(20, 10, 17); // 200 new z17 route tiles
      const routeStart = performance.now();
      window.__brouterMap.setSquadratsRouteNew(newZ14, newZ17);
      const routeSyncMs = performance.now() - routeStart;
      await nextFrame();
      await nextFrame();
      const routeTotalMs = performance.now() - routeStart;

      return {
        ingest_ms: ingestTotalMs,
        ingest_sync_ms: ingestSyncMs,
        route_new_ms: routeTotalMs,
        route_new_sync_ms: routeSyncMs,
        z14_tiles: z14.length / 2,
        z17_tiles: z17.length / 2,
        new_z14_tiles: newZ14.length / 2,
        new_z17_tiles: newZ17.length / 2,
      };
    })();
  }, { mid: TEST_ROUTE.mid });
  expect(squadratsTimings.z14_tiles).toBe(2_000);
  expect(squadratsTimings.z17_tiles).toBe(4_000);
  expect(squadratsTimings.ingest_ms).toBeGreaterThanOrEqual(0);
  expect(squadratsTimings.route_new_ms).toBeGreaterThanOrEqual(0);

  const squadratsPanZoomStats = await runPanZoomPacing(
    page,
    "squadrats_pan_zoom",
    TEST_ROUTE.mid,
    TEST_ROUTE.zoom,
    9
  );
  expect(squadratsPanZoomStats.frames).toBeGreaterThan(0);
  await expect(page.locator(".leaflet-squadrats-pane canvas").first()).toBeVisible();

  // POI projection: mock Postpass with 1,000 POIs along TEST_ROUTE
  const poiFeatures = Array.from({ length: 1_000 }, (_, index) => {
    const t = (index + 0.5) / 1_000;
    const lat =
      TEST_ROUTE.a.lat +
      (TEST_ROUTE.b.lat - TEST_ROUTE.a.lat) * t +
      ((index % 5) - 2) * 0.00008;
    const lon =
      TEST_ROUTE.a.lon +
      (TEST_ROUTE.b.lon - TEST_ROUTE.a.lon) * t +
      (((index * 3) % 5) - 2) * 0.00008;
    return {
      type: "Feature",
      geometry: { type: "Point", coordinates: [lon, lat] },
      properties: {
        osm_type: "N",
        osm_id: 500_000 + index,
        tags: {
          shop: "bicycle",
          name: `Bench Shop ${index + 1}`,
          opening_hours: "Mo-Fr 09:00-18:00",
        },
      },
    };
  });
  let postpassCalls = 0;
  await page.route("https://postpass.geofabrik.de/api/interpreter", (route) => {
    postpassCalls += 1;
    return route.fulfill({
      json: { type: "FeatureCollection", features: poiFeatures },
    });
  });

  await navTab(page, "Explore").click();
  await expect(page.locator(".sidebar .planner-heading h1")).toHaveText("Explore");
  const exploreSections = page.getByRole("group", { name: "Explore" });
  await exploreSections.getByText("Places", { exact: true }).click();
  const alongRouteBtn = page.getByRole("button", { name: "Along route", exact: true });
  await expect(alongRouteBtn).toBeVisible();

  await page.evaluate(() => window.__perf.startFrames("poi_route"));
  const tPoi0 = performance.now();
  await alongRouteBtn.click();
  await expect(page.locator(".poi-item")).toHaveCount(50, { timeout: 20_000 });
  await waitForRafs(page, 2);
  const poiFetchProjectRenderMsRaw = performance.now() - tPoi0;
  const poiFrames = await page.evaluate(() => window.__perf.stopFrames("poi_route"));
  const poiRenderedRows = await page.locator(".poi-item").count();
  expect(postpassCalls).toBe(1);
  expect(poiRenderedRows).toBe(50);
  expect(poiFrames.frames).toBeGreaterThan(0);

  const showMoreBtn = page.getByRole("button", { name: /Show more/i }).first();
  await expect(showMoreBtn).toBeVisible();
  const tShowMore0 = performance.now();
  await showMoreBtn.click();
  await expect(page.locator(".poi-item")).toHaveCount(100, { timeout: 10_000 });
  await waitForRafs(page, 2);
  const poiShowMoreMsRaw = performance.now() - tShowMore0;
  const poiShowMoreRows = await page.locator(".poi-item").count();
  expect(poiShowMoreRows).toBe(100);

  const squadratsIngestMs = round2(squadratsTimings.ingest_ms);
  const squadratsRouteNewMs = round2(squadratsTimings.route_new_ms);
  const poiFetchProjectRenderMs = round2(poiFetchProjectRenderMsRaw);
  const poiShowMoreMs = round2(poiShowMoreMsRaw);
  metrics.canvas_and_overlays = {
    route_distance_m: canvasRouteDist,
    color_mode_swap_ms: colorModeSwapMs,
    color_mode_swap_stats: colorModeSwapStats,
    pan_zoom: {
      ...panZoomStats,
    },
    squadrats: {
      z14_tiles: squadratsTimings.z14_tiles,
      z17_tiles: squadratsTimings.z17_tiles,
      ingest_ms: squadratsIngestMs,
      ingest_sync_ms: round2(squadratsTimings.ingest_sync_ms),
      route_new_ms: squadratsRouteNewMs,
      route_new_sync_ms: round2(squadratsTimings.route_new_sync_ms),
      route_new_z14_tiles: squadratsTimings.new_z14_tiles,
      route_new_z17_tiles: squadratsTimings.new_z17_tiles,
      pan_zoom_frames: squadratsPanZoomStats.frames,
      pan_zoom_p50_ms: squadratsPanZoomStats.p50_ms,
      pan_zoom_p95_ms: squadratsPanZoomStats.p95_ms,
      pan_zoom_p99_ms: squadratsPanZoomStats.p99_ms,
      pan_zoom_max_ms: squadratsPanZoomStats.max_ms,
      pan_zoom_dropped_frames: squadratsPanZoomStats.dropped_frames,
      pan_zoom_long_frames_50ms: squadratsPanZoomStats.long_frames_50ms,
    },
    poi: {
      fetch_project_render_ms: poiFetchProjectRenderMs,
      main_thread_max_gap_ms: poiFrames.max_ms,
      main_thread_p95_frame_ms: poiFrames.p95_ms,
      main_thread_dropped_frames: poiFrames.dropped_frames,
      main_thread_long_frames_50ms: poiFrames.long_frames_50ms,
      main_thread_long_tasks_count: poiFrames.long_tasks_count,
      main_thread_long_tasks_max_ms: poiFrames.long_tasks_max_ms,
      rendered_rows: poiRenderedRows,
      show_more_ms: poiShowMoreMs,
      show_more_rendered_rows: poiShowMoreRows,
      postpass_calls: postpassCalls,
    },
  };

  const cdpCanvasEndSnap = cdp ? await cdp.snapshot() : null;
  metrics.cdp_metrics.after_canvas_and_overlays = cdp
    ? cdp.delta(cdpCanvasStartSnap, cdpCanvasEndSnap) || {
        skipped: true,
        reason: "CDP unavailable",
      }
    : { skipped: true, reason: "CDP unavailable" };

  if (!metrics.cdp_metrics.after_boot.skipped) {
    expect(metrics.cdp_metrics.after_boot.layout_count).toBeGreaterThan(0);
  }

  // Generous CI-safe functional & ceiling guardrails (tight gating lives in perf-compare.mjs)
  expect(metrics.boot.cold_boot_ms).toBeLessThan(10_000);
  expect(metrics.boot.warm_boot_ms).toBeLessThan(10_000);
  expect(metrics.online_routing.first_route_ms).toBeLessThan(10_000);
  expect(metrics.online_routing.reroute_ms).toBeLessThan(10_000);
  expect(metrics.online_routing.multi_waypoint_route_ms).toBeLessThan(10_000);
  expect(metrics.elevation_hover.p95_ms).toBeLessThan(500);
  expect(metrics.canvas_and_overlays.pan_zoom.p95_ms).toBeLessThan(500);
  expect(metrics.canvas_and_overlays.squadrats.ingest_ms).toBeLessThan(5_000);
  expect(metrics.canvas_and_overlays.poi.fetch_project_render_ms).toBeLessThan(
    15_000
  );
  if (!metrics.online_routing.long_route.skipped) {
    expect(metrics.online_routing.long_route.long_route_ms).toBeLessThan(15_000);
  }
  if (!metrics.offline_wasm.skipped) {
    expect(metrics.offline_wasm.rd5_transfer_ingest_ms).toBeLessThan(30_000);
    expect(metrics.offline_wasm.offline_route_cold_ms).toBeLessThan(15_000);
    expect(metrics.offline_wasm.offline_route_warm_ms).toBeLessThan(15_000);
    expect(metrics.offline_wasm.server_route_calls).toBe(0);
  }

  tracker.assertNoErrors();
  completed = true;
  } catch (err) {
    const rawMsg = err instanceof Error ? err.message : String(err);
    failedError = rawMsg.split("\n")[0];
    throw err;
  } finally {
    await cdp?.close();
    const summaryFlat = buildSummaryFlat(metrics);
    const payload = {
      schema_version: 2,
      generated_at: new Date().toISOString(),
      fixture_mode: fixtureMode,
      viewport,
      browser_version: browserVersion,
      git_sha: gitSha,
      perf_samples: perfSamples,
      completed,
      ...(failedError ? { failed_error: failedError } : {}),
      metrics,
      samples,
      summary_flat: summaryFlat,
    };

    const outPath =
      process.env.PERF_JSON_OUT ||
      process.env.FRONTEND_PERF_OUT ||
      path.join(e2eDir, "test-results", "frontend-perf.json");
    fs.mkdirSync(path.dirname(path.resolve(outPath)), { recursive: true });
    const serialized = JSON.stringify(payload, null, 2) + "\n";
    fs.writeFileSync(outPath, serialized, "utf-8");
    try {
      await testInfo.attach("frontend-perf.json", {
        body: serialized,
        contentType: "application/json",
      });
    } catch {
      // Never mask a test failure with an attachment error.
    }

    console.log("\n=== Frontend Performance Metrics (schema v2) ===");
    console.log(
      `fixture_mode=${payload.fixture_mode} viewport=${payload.viewport.width}x${payload.viewport.height} browser=${browserVersion ?? "unknown"} completed=${completed} output=${outPath}`
    );
    console.log("\n--- summary_flat ---");
    for (const [key, value] of Object.entries(summaryFlat)) {
      console.log(`${key.padEnd(38)} ${value}`);
    }
    console.log("\n--- structured metric groups ---");
    for (const [group, value] of Object.entries(metrics)) {
      const skipped = value?.skipped ? ` (skipped: ${value.reason})` : "";
      console.log(`${group.padEnd(22)} keys=${Object.keys(value).length}${skipped}`);
    }
  }
});
