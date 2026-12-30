import { test, expect } from "@playwright/test";
import { openApp, setupPage, waitForRouteSummary } from "./helpers.mjs";

// The stand-in route runs straight from stop to stop, so its place on screen is known.
const A = [8.66, 50.11];
const B = [8.69, 50.11];
const HASH = `#map=14/50.1100/8.6750&lonlats=${A};${B}&profile=trekking`;

async function openStraightRoute(page, hash = HASH) {
  await page.route(/\/brouter\?/, (route) => {
    const stops = new URL(route.request().url()).searchParams.get("lonlats").split("|");
    const coordinates = stops.map((s) => [...s.split(",").slice(0, 2).map(Number), 100]);
    return route.fulfill({
      json: {
        type: "FeatureCollection",
        features: [{
          type: "Feature",
          properties: { "track-length": "2150", "filtered ascend": "0", "total-time": "400" },
          geometry: { type: "LineString", coordinates },
        }],
      },
    });
  });
  await openApp(page, hash);
  await waitForRouteSummary(page);
  const measure = () => page.locator(".brouter-wpt-icon").evaluateAll((pins) =>
    pins.map((pin) => pin.getBoundingClientRect()).map((r) => [r.x + r.width / 2, r.y + r.height / 2])
  );
  // The map still changes its height for a moment after the route summary appears.
  let centers;
  await expect(async () => {
    centers = await measure();
    await page.waitForTimeout(200);
    expect(await measure()).toEqual(centers);
  }).toPass();
  return { start: centers[0], end: centers[1] };
}

const stops = (page) => page.url().match(/lonlats=([^&]+)/)[1].split(";");
const lon = (stop) => Number(stop.split(",")[0]);

async function expectInserted(page, act) {
  await act();
  await expect.poll(() => stops(page).length).toBe(3);
  expect(lon(stops(page)[2])).toBeCloseTo(B[0], 4);
  await page.getByTitle("Undo (Ctrl+Z)").click();
  await expect.poll(() => stops(page).length).toBe(2);
  await waitForRouteSummary(page);
}

async function expectAppended(page, act) {
  await act();
  await expect.poll(() => stops(page).length).toBe(3);
  expect(lon(stops(page)[1])).toBeCloseTo(B[0], 4);
  await page.getByTitle("Undo (Ctrl+Z)").click();
  await expect.poll(() => stops(page).length).toBe(2);
  await waitForRouteSummary(page);
}

test("a click just beside the route adds a stop in between, further away a new destination", async ({ page }) => {
  const tracker = await setupPage(page);
  const { start, end } = await openStraightRoute(page);
  const x = (start[0] + end[0]) / 2 + 40;
  for (const dy of [0, 10, -10]) {
    await expectInserted(page, () => page.mouse.click(x, start[1] + dy));
  }
  await expectAppended(page, () => page.mouse.click(x, start[1] + 16));
  // Straight past either end is not on the route.
  await expectAppended(page, () => page.mouse.click(end[0] + 20, end[1]));
  await expectAppended(page, () => page.mouse.click(start[0] - 20, start[1]));
  tracker.assertNoErrors();
});

test("a right-click beside the route removes the avoid area below it", async ({ page }) => {
  const tracker = await setupPage(page);
  const middle = [(A[0] + B[0]) / 2, A[1], 300];
  const { start, end } = await openStraightRoute(page, `${HASH}&nogos=${middle}`);
  await expect(page).toHaveURL(/nogos=/);
  // Close enough that a left click would add a stop to the route.
  await page.mouse.click((start[0] + end[0]) / 2 + 20, start[1] + 6, { button: "right" });
  await expect(page).not.toHaveURL(/nogos=/);
  expect(stops(page)).toHaveLength(2);
  tracker.assertNoErrors();
});

test("corners of an avoid area can be placed on the route", async ({ page }) => {
  const tracker = await setupPage(page);
  const { start, end } = await openStraightRoute(page);
  const x = (start[0] + end[0]) / 2 + 40;
  const tip = page.locator(".leaflet-tooltip", { hasText: "Click route" });
  await page.mouse.move(x, start[1]);
  await expect(tip).toBeVisible();

  await page.getByRole("button", { name: "Tools", exact: true }).click();
  await page.getByRole("button", { name: /^(Avoid a polygon|Draw area to avoid)$/ }).click();
  await page.mouse.move(x + 20, start[1] + 3);
  await page.mouse.move(x, start[1]);
  await expect(page.locator("#brouter-map canvas.leaflet-interactive")).toHaveCount(0);
  await expect(tip).toHaveCount(0);
  await page.mouse.click(x, start[1]);
  await expect(page.locator(".nogo-floating-pill")).toContainText(/\b1 (pts|corner)\b/);
  expect(stops(page)).toHaveLength(2);
  tracker.assertNoErrors();
});

test.describe("touch", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 780 } });

  test("a tap next to the route adds a stop in between", async ({ page }) => {
    const tracker = await setupPage(page);
    const { start, end } = await openStraightRoute(page);
    const x = (start[0] + end[0]) / 2 + 40;
    const tap = async (dy) => {
      // Faster taps are a double tap, which zooms the map.
      await page.waitForTimeout(300);
      await page.touchscreen.tap(x, start[1] + dy);
    };
    for (const dy of [18, -18]) {
      await expectInserted(page, () => tap(dy));
    }
    await expectAppended(page, () => tap(28));
    tracker.assertNoErrors();
  });
});
