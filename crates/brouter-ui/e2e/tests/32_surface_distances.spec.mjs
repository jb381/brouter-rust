import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, parseDistanceMeters, setupPage, waitForRouteSummary } from "./helpers.mjs";

const rows = [
  [28_400, "highway=tertiary surface=asphalt"],
  [9_600, "highway=unclassified surface=paved"],
  [5_200, "highway=residential surface=paving_stones"],
  [3_100, "highway=path surface=concrete"],
  [2_300, "highway=footway surface=sett"],
  [250, "highway=living_street surface=cobblestone"],
  [1_150, "highway=pedestrian"],
];
const total = rows.reduce((sum, [distance]) => sum + distance, 0);

test("shows the distance of every road type and surface as text", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.route(/\/brouter\?/, (request) => request.fulfill({
    json: {
      features: [{
        properties: {
          "track-length": String(total),
          messages: [
            ["Longitude", "Latitude", "Elevation", "Distance", "Cost", "", "", "", "", "WayTags"],
            ...rows.map(([distance, tags]) => ["0", "0", "0", String(distance), "0", "0", "0", "0", "0", tags]),
          ],
        },
        geometry: {
          type: "LineString",
          coordinates: [TEST_ROUTE.a, TEST_ROUTE.b].map(({ lon, lat }) => [lon, lat, 100]),
        },
      }],
    },
  }));
  await openApp(page, TEST_ROUTE.hash);
  await waitForRouteSummary(page);
  await openPlanner(page);

  const lists = page.locator(".breakdown-block").getByRole("list");
  await expect(lists).toHaveCount(2);
  const [roads, surfaces] = [lists.first(), lists.last()];
  await expect(roads.getByRole("listitem")).toHaveText([
    "tertiary28.4 km, 57%", "minor road9.6 km, 19%", "residential5.2 km, 10%", "path3.1 km, 6%",
    "footway2.3 km, 5%", "pedestrian1.1 km, 2%", "other250 m, <1%",
  ]);
  await expect(surfaces.getByRole("listitem")).toHaveText([
    "asphalt28.4 km, 57%", "paved9.6 km, 19%", "paving stones5.2 km, 10%", "concrete3.1 km, 6%",
    "flat cobbles2.3 km, 5%", "unknown1.1 km, 2%", "other250 m, <1%",
  ]);

  for (const list of [roads, surfaces]) {
    const texts = await list.getByRole("listitem").allInnerTexts();
    const sum = texts.reduce((m, text) => m + parseDistanceMeters(text.match(/[\d.]+ k?m(?=,)/)[0]), 0);
    // Each entry is rounded to 100 m.
    expect(Math.abs(sum - total)).toBeLessThanOrEqual(50 * texts.length);
    const colors = await list.locator(".breakdown-dot").evaluateAll((dots) =>
      dots.map((dot) => getComputedStyle(dot).backgroundColor));
    expect(new Set(colors).size).toBe(colors.length);
  }

  // Every entry fits, without a name running into its distance. Two columns, one on the narrowest phone.
  for (const [width, columns] of [[1280, 2], [390, 2], [320, 1]]) for (const list of [roads, surfaces]) {
    await page.setViewportSize({ width, height: 640 });
    const box = await list.boundingBox();
    const items = await list.getByRole("listitem").evaluateAll((els) => els.map((el) => ({
      left: Math.round(el.getBoundingClientRect().left),
      right: el.getBoundingClientRect().right,
      fits: [el, el.querySelector(".breakdown-name")].every((e) => e.scrollWidth <= e.clientWidth),
    })));
    expect(items.every((item) => item.fits)).toBe(true);
    expect(Math.max(...items.map((item) => item.right))).toBeLessThanOrEqual(box.x + box.width + 0.5);
    expect(new Set(items.map((item) => item.left)).size).toBe(columns);
  }
  tracker.assertNoErrors();
});
