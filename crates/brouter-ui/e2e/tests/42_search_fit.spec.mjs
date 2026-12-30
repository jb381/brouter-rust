import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const { a, b, hash, zoom } = TEST_ROUTE;
const MAP_VIEW = hash.split("&")[0];
// Close to the start, so the destination is out of view.
const CLOSE_TO_START = `#map=17/${a.lat}/${a.lon}`;
// Straight below the start. On a phone the two nearly fill the height of the map.
const south = { lat: a.lat - 0.0075, lon: a.lon };
const PLACES = { start: a, end: b, south };

async function setup(page) {
  const tracker = await setupPage(page);
  await page.route("https://photon.komoot.io/api/*", (route) => {
    const name = new URL(route.request().url()).searchParams.get("q");
    const { lon, lat } = PLACES[name];
    route.fulfill({
      json: {
        type: "FeatureCollection",
        features: [
          { type: "Feature", geometry: { type: "Point", coordinates: [lon, lat] }, properties: { name } },
        ],
      },
    });
  });
  return tracker;
}

async function pick(page, label, query, button = ".search-result-main") {
  await page.getByLabel(label).fill(query);
  await page.getByLabel(label).press("Enter");
  await page.locator(button).click();
}

const view = (page) => page.evaluate(() => location.hash.match(/#map=([^&]*)/)[1]);

/** Every stop marker lies inside the map. */
async function expectStopsInView(page, count) {
  const markers = page.locator(".brouter-wpt-icon");
  await expect(markers).toHaveCount(count);
  for (let i = 0; i < count; i++) await expect(markers.nth(i)).toBeInViewport({ ratio: 1 });
}

test.describe("42 · Search shows the whole plan", () => {
  for (const phone of [false, true]) {
    test.describe(phone ? "phone" : "desktop", () => {
      if (phone) test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 780 } });

      test("start and destination are both in view after the second pick", async ({ page }) => {
        const tracker = await setup(page);
        await openApp(page, CLOSE_TO_START);
        await openPlanner(page);
        await pick(page, "Choose a starting point", "start");
        await expect.poll(() => view(page)).toBe(`17/${a.lat.toFixed(4)}/${a.lon.toFixed(4)}`);
        await pick(page, "Choose a destination", "end");
        await waitForRouteSummary(page);
        await expectStopsInView(page, 2);
        tracker.assertNoErrors();
      });
    });
  }

  test.describe("phone", () => {
    test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 780 } });

    test("neither the search bar nor the route summary covers a stop", async ({ page }) => {
      const tracker = await setup(page);
      // Any route opens the summary, and this one exists in every set of test data.
      await page.route("**/brouter?**", (route) => {
        const url = new URL(route.request().url());
        url.searchParams.set("lonlats", `${a.lon},${a.lat}|${b.lon},${b.lat}`);
        route.continue({ url: url.href });
      });
      await openApp(page, CLOSE_TO_START);
      await openPlanner(page);
      await pick(page, "Choose a starting point", "start");
      await pick(page, "Choose a destination", "south");
      await waitForRouteSummary(page);
      await expectStopsInView(page, 2);
      const onTop = await page.locator(".brouter-wpt-icon").evaluateAll((markers) =>
        markers.map((marker) => {
          const { x, y, width, height } = marker.getBoundingClientRect();
          return [y + 4, y + height - 4].every((at) =>
            marker.contains(document.elementFromPoint(x + width / 2, at))
          );
        })
      );
      expect(onTop).toEqual([true, true]);
      tracker.assertNoErrors();
    });
  });

  test("a stop that is already in view does not move the map", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, hash);
    await openPlanner(page);
    await waitForRouteSummary(page);
    await expectStopsInView(page, 2);
    const before = await view(page);
    // In view, but not in the middle of the map.
    await pick(page, "Add a stop", "start");
    await expect(page.locator(".stops .wpt-row")).toHaveCount(3);
    await waitForRouteSummary(page);
    // Longer than a map animation.
    await page.waitForTimeout(500);
    expect(await view(page)).toBe(before);
    tracker.assertNoErrors();
  });

  test("the map search shows all stops after Add, but only centers without it", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, CLOSE_TO_START);
    const label = "Search places or coordinates";
    await pick(page, label, "start", ".search-add-btn");
    await pick(page, label, "end", ".search-add-btn");
    await waitForRouteSummary(page);
    await expectStopsInView(page, 2);

    await page.evaluate(({ lon, lat }) => window.__brouterMap.setView(lon, lat, 17), a);
    await pick(page, label, "end");
    await expect.poll(() => view(page)).toBe(`17/${b.lat.toFixed(4)}/${b.lon.toFixed(4)}`);
    tracker.assertNoErrors();
  });

  test("stops set by clicking the map never move it", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, MAP_VIEW);
    const before = await view(page);
    for (const x of [300, 700, 1000]) {
      await page.locator("#brouter-map").click({ position: { x, y: 400 } });
      // Leaflet takes two quick clicks for a double click.
      await page.waitForTimeout(400);
    }
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(3);
    await waitForRouteSummary(page);
    expect(before.startsWith(`${zoom}/`)).toBe(true);
    expect(await view(page)).toBe(before);
    tracker.assertNoErrors();
  });
});
