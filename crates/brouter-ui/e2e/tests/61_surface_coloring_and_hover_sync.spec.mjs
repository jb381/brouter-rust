import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const A = TEST_ROUTE.a;
const B = TEST_ROUTE.b;

function stubbedTaggedRoute() {
  const n = 41;
  const coordinates = [];
  for (let i = 0; i < n; i += 1) {
    const t = i / (n - 1);
    const lon = A.lon + (B.lon - A.lon) * t;
    const lat = A.lat + (B.lat - A.lat) * t;
    const ele = 120 + 180 * Math.sin(t * Math.PI);
    coordinates.push([lon, lat, ele]);
  }
  const mid = coordinates[20];
  const end = coordinates[40];
  const micro = (v) => String(Math.round(v * 1_000_000));
  return {
    type: "FeatureCollection",
    features: [
      {
        type: "Feature",
        properties: {
          "track-length": "4000",
          "filtered ascend": "180",
          "total-time": "900",
          messages: [
            ["Longitude", "Latitude", "Elevation", "Distance", "Cost", "", "", "", "", "WayTags"],
            [micro(mid[0]), micro(mid[1]), "300", "2000", "1000", "0", "0", "0", "0", "highway=cycleway surface=asphalt"],
            [micro(end[0]), micro(end[1]), "120", "2000", "1200", "0", "0", "0", "0", "highway=track surface=gravel"],
          ],
        },
        geometry: { type: "LineString", coordinates },
      },
    ],
  };
}

test("switches route color modes, highlights breakdown tags, syncs map hover, and shows selection stats", async ({ page }) => {
  const tracker = await setupPage(page);
  const body = stubbedTaggedRoute();
  await page.route(/\/brouter\?/, (route) => route.fulfill({ json: body }));

  await openApp(page, TEST_ROUTE.hash);
  await waitForRouteSummary(page);
  await page.getByRole("button", { name: "Elevation", exact: true }).click();

  // Route line color selector offers all 4 modes
  const modeGroup = page.getByRole("group", { name: "Route line color" });
  for (const label of ["Slope", "Surface", "Road", "Blue"]) {
    const btn = modeGroup.getByRole("button", { name: label, exact: true });
    await expect(btn).toBeVisible();
    await btn.click();
    await expect(btn).toHaveAttribute("aria-pressed", "true");
  }
  await modeGroup.getByRole("button", { name: "Surface", exact: true }).click();
  await expect(page.locator(".slope-legend")).toBeHidden();

  // Hovering the route on the map updates the elevation tooltip with surface & road type
  const pins = await page.locator(".brouter-wpt-icon").evaluateAll((els) =>
    els.map((el) => el.getBoundingClientRect()).map((r) => [r.x + r.width / 2, r.y + r.height / 2])
  );
  const mx = (pins[0][0] + pins[1][0]) * 0.5;
  const my = (pins[0][1] + pins[1][1]) * 0.5;
  await page.mouse.move(mx, my);
  const tip = page.locator(".ele-tooltip");
  await expect(tip).toBeVisible();
  await expect(tip).toContainText(/asphalt|gravel/);
  await expect(tip).toContainText(/cycleway|track/);
  await page.mouse.move(10, 10);
  await expect(tip).toHaveCount(0);

  // Elevation drag shows gain/loss/avg/max stats beside Clear
  const plot = page.locator(".ele-plot-area");
  const box = await plot.boundingBox();
  await page.mouse.move(box.x + box.width * 0.1, box.y + box.height * 0.5);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width * 0.6, box.y + box.height * 0.5);
  await page.mouse.up();
  const stats = page.locator(".ele-selection-stats");
  await expect(stats).toBeVisible();
  await expect(stats).toContainText(/\+\d+ m · (?:\d+|-\d+) m · avg -?\d+\.\d% · max -?\d+\.\d%/);
  const live = page.locator('.elevation-drawer [role="status"][aria-live="polite"]');
  await expect(live).toContainText(/^Selected [\d.]+ k?m: \+\d+ m · (?:\d+|-\d+) m · avg -?\d+\.\d% · max -?\d+\.\d%$/);
  await page.keyboard.press("Escape");
  await expect(stats).toHaveCount(0);
  await expect(live).toHaveText("");

  // Interactive breakdown highlighting works from both bar segment and legend item
  await openPlanner(page);
  const surfaceBlock = page.locator(".breakdown-block").last();
  const gravelBtn = surfaceBlock.locator(".breakdown-item-btn", { hasText: "gravel" });
  await gravelBtn.click();
  await expect(gravelBtn).toHaveAttribute("aria-pressed", "true");
  await expect(page.locator(".route-tag-highlight")).toHaveCount(1);
  await expect(page.locator(".tag-span")).toHaveCount(1);

  // Clicking the active entry again clears both overlays
  await gravelBtn.click();
  await expect(gravelBtn).toHaveAttribute("aria-pressed", "false");
  await expect(page.locator(".route-tag-highlight")).toHaveCount(0);
  await expect(page.locator(".tag-span")).toHaveCount(0);

  // Bar segments are also accessible toggle buttons
  const asphaltSeg = surfaceBlock.locator(".breakdown-seg").first();
  await asphaltSeg.click();
  await expect(asphaltSeg).toHaveAttribute("aria-pressed", "true");
  await expect(page.locator(".route-tag-highlight")).toHaveCount(1);

  tracker.assertNoErrors();
});
