import fs from "node:fs";
import path from "node:path";
import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  openApp,
  openPlanner,
  setupPage,
  usingFullSegments,
  waitForRouteSummary,
} from "./helpers.mjs";

test.describe("07 · Frontend Performance Benchmarks", () => {
  test("measures cold WASM hydration, short & long route render times, and SVG hover smoothness", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    const metrics = { dataset: TEST_ROUTE.name };

    // 1. Cold boot -> WASM hydrated & Leaflet map ready
    const tBoot0 = performance.now();
    await openApp(page);
    metrics.cold_boot_ms = Math.round((performance.now() - tBoot0) * 100) / 100;

    // 2. Short urban route end-to-end UI latency
    await page.goto("about:blank");
    const tShort0 = performance.now();
    await openApp(page, TEST_ROUTE.hash);
    await openPlanner(page);
    await waitForRouteSummary(page);
    metrics.short_route_load_and_render_ms =
      Math.round((performance.now() - tShort0) * 100) / 100;

    // 3. Rapid elevation chart hover responsiveness (25 mousemoves across SVG)
    await page.locator(".ele-collapse-btn").click();
    const svg = page.locator(".elevation-svg");
    const svgBox = await svg.boundingBox();
    expect(svgBox).not.toBeNull();
    const hoverSteps = 25;
    const tHover0 = performance.now();
    for (let i = 0; i < hoverSteps; i += 1) {
      const x = svgBox.x + svgBox.width * ((i + 0.5) / hoverSteps);
      const y = svgBox.y + svgBox.height * 0.5;
      await page.mouse.move(x, y);
    }
    const hoverTotalMs = performance.now() - tHover0;
    metrics.elevation_hover_25_moves_ms = Math.round(hoverTotalMs * 100) / 100;
    metrics.elevation_hover_avg_ms =
      Math.round((hoverTotalMs / hoverSteps) * 100) / 100;

    // 4. Long multi-thousand-point route UI render benchmark (Frankfurt -> Cologne ~180 km)
    if (usingFullSegments) {
      await page.goto("about:blank");
      const tLong0 = performance.now();
      await openApp(
        page,
        "#map=9/50.52/7.82&lonlats=8.6821,50.1109;6.9570,50.9375&profile=car-vario"
      );
      await openPlanner(page);
      await waitForRouteSummary(page);
      metrics.long_180km_route_render_ms =
        Math.round((performance.now() - tLong0) * 100) / 100;

      // Verify downsampled elevation SVG & paginated Directions tab stay snappy
      await page.locator(".ele-collapse-btn").click();
      await expect(page.locator(".elevation-svg")).toBeVisible();
      const svgPaths = await page
        .locator(".elevation-svg path")
        .count();
      metrics.long_route_elevation_svg_paths = svgPaths;
      expect(svgPaths).toBeLessThanOrEqual(500);

      const tTurns0 = performance.now();
      await page
        .getByRole("navigation", { name: "Planner" })
        .getByRole("button", { name: "Directions" })
        .click();
      await expect(
        page.locator(".sidebar table.data-table tbody tr").first()
      ).toBeVisible();
      metrics.long_route_turns_tab_ms =
        Math.round((performance.now() - tTurns0) * 100) / 100;
    }

    console.log("\n=== Frontend Performance Metrics ===");
    console.log(JSON.stringify(metrics, null, 2));

    if (process.env.FRONTEND_PERF_OUT) {
      fs.mkdirSync(path.dirname(process.env.FRONTEND_PERF_OUT), {
        recursive: true,
      });
      fs.writeFileSync(
        process.env.FRONTEND_PERF_OUT,
        JSON.stringify(metrics, null, 2) + "\n",
        "utf-8"
      );
    }

    // Generous regression guardrails to catch major regressions without hardware flakiness
    expect(metrics.cold_boot_ms).toBeLessThan(8_000);
    expect(metrics.short_route_load_and_render_ms).toBeLessThan(8_000);
    expect(metrics.elevation_hover_avg_ms).toBeLessThan(120);
    if (usingFullSegments) {
      expect(metrics.long_180km_route_render_ms).toBeLessThan(15_000);
      expect(metrics.long_route_turns_tab_ms).toBeLessThan(2_000);
    }

    tracker.assertNoErrors();
  });
});
