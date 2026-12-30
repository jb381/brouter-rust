import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, setupPage, waitForRouteSummary } from "./helpers.mjs";

const { a, b, mid, hash } = TEST_ROUTE;
const PLACES = { market: ["Marktplatz", mid], station: ["Hauptbahnhof", a] };

async function setup(page) {
  const tracker = await setupPage(page);
  await page.route("https://photon.komoot.io/api/*", (route) => {
    const [name, { lon, lat }] = PLACES[new URL(route.request().url()).searchParams.get("q")];
    route.fulfill({
      json: {
        type: "FeatureCollection",
        features: [
          {
            type: "Feature",
            geometry: { type: "Point", coordinates: [lon, lat] },
            properties: { name },
          },
        ],
      },
    });
  });
  return tracker;
}

const lonlats = (...points) =>
  points.map(({ lon, lat }) => `${lon.toFixed(6)},${lat.toFixed(6)}`).join(";");
const expectStops = (page, points) =>
  expect
    .poll(() => page.evaluate(() => (location.hash.match(/lonlats=([^&]*)/) || ["", ""])[1]))
    .toBe(lonlats(...points));
const gpxFile = (name, points) => ({
  name: `${name}.gpx`,
  mimeType: "application/gpx+xml",
  buffer: Buffer.from(
    `<gpx><trk><name>${name}</name><trkseg>${points
      .map(({ lat, lon }) => `<trkpt lat="${lat}" lon="${lon}"><ele>100</ele></trkpt>`)
      .join("")}</trkseg></trk></gpx>`
  ),
});

test.describe("24 · Add a stop by name", () => {
  test("further stops are added below the last one with the keyboard alone", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, hash);
    await page.getByRole("button", { name: "Open planner", exact: true }).click();
    await waitForRouteSummary(page);
    const add = page.getByLabel("Add a stop");
    const last = page.locator(".stops .wpt-row").last();
    expect((await add.boundingBox()).y).toBeGreaterThan((await last.boundingBox()).y);

    for (const [query, expected] of [
      ["market", [a, b, mid]],
      ["station", [a, b, mid, a]],
    ]) {
      await add.fill(query);
      await page.keyboard.press("Enter");
      await expect(page.locator(".stop-search .search-result-main")).toBeVisible();
      await page.keyboard.press("Tab");
      await page.keyboard.press("Tab");
      await page.keyboard.press("Tab");
      await page.keyboard.press("Enter");
      await expectStops(page, expected);
      // Ready for the next one.
      await expect(add).toHaveValue("");
      await expect(add).toBeFocused();
    }
    await waitForRouteSummary(page);
    await expect(page.locator(".wpt-name")).toHaveText(["Hauptbahnhof", "Marktplatz", "Hauptbahnhof"]);
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expectStops(page, [a, b, mid]);
    tracker.assertNoErrors();
  });

  test("an empty plan is filled without leaving the keyboard", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, hash.split("&")[0]);
    await page.getByRole("button", { name: "Open planner", exact: true }).click();
    await page.getByLabel("Choose a starting point").focus();
    for (const [query, next] of [
      ["station", "Choose a destination"],
      ["market", "Add a stop"],
    ]) {
      await page.keyboard.type(query);
      await page.keyboard.press("Enter");
      await page.locator(".stop-search .search-result-main").press("Enter");
      await expect(page.getByLabel(next)).toBeFocused();
    }
    await expectStops(page, [a, mid]);
    tracker.assertNoErrors();
  });

  test("in a race leg the field sits above the fixed end and inserts before it", async ({
    page,
  }) => {
    const tracker = await setup(page);
    await page.setViewportSize({ width: 1280, height: 560 });
    await openApp(page, hash.split("&")[0]);
    await page
      .locator(".map-wrap input[type=file]")
      .setInputFiles([gpxFile("one", [mid, a]), gpxFile("two", [b, mid])]);
    await page.locator(".free-leg-card").getByRole("button", { name: "Plan", exact: true }).click();
    const list = page.locator(".leg-wpt-list");
    const add = list.getByLabel("Add a stop");
    const end = list.locator(".leg-wpt-row").last();
    expect((await add.boundingBox()).y).toBeLessThan((await end.boundingBox()).y);
    await add.fill("market");
    await add.press("Enter");
    // The results are brought into view even at the bottom of the planner.
    await expect(list.locator(".search-result-main")).toBeInViewport({ ratio: 1 });
    await list.locator(".search-result-main").click();
    await expectStops(page, [a, mid, b]);
    await expect(list.locator(".wpt-name")).toHaveText(["Marktplatz"]);
    await expect(add).toHaveValue("");
    tracker.assertNoErrors();
  });

  test.describe("phone", () => {
    test.use({ hasTouch: true, isMobile: true, viewport: { width: 320, height: 640 } });

    test("the planner stays open and the keyboard stays away after adding a stop", async ({
      page,
    }) => {
      const tracker = await setup(page);
      await openApp(page, hash);
      await page.getByRole("button", { name: "Open planner" }).tap();
      const add = page.getByLabel("Add a stop");
      expect((await add.locator("..").boundingBox()).height).toBeGreaterThanOrEqual(44);
      await add.tap();
      await add.fill("market");
      await add.press("Enter");
      const result = page.locator(".stop-search .search-result-main");
      await result.tap();
      await expect(page.locator(".stops .wpt-name")).toHaveText(["Marktplatz"]);
      await expect(page.locator("#planner")).toBeVisible();
      await expect(page.locator(".stops .wpt-row").last()).toBeInViewport({ ratio: 1 });
      await expect(add).toHaveValue("");
      await expect(add).not.toBeFocused();
      tracker.assertNoErrors();
    });
  });
});
