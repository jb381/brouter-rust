import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  addWaypointByCoords,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const { a, b, hash } = TEST_ROUTE;
// Close to the start, so the destination is out of view.
const CLOSE_TO_START = `#map=17/${a.lat}/${a.lon}`;
const PLACES = { start: a, end: b };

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

const markers = (page) => page.locator(".brouter-wpt-icon");
const view = (page) => page.evaluate(() => location.hash.match(/#map=([^&]*)/)[1]);
const setView = (page, { lon, lat }, zoom) =>
  page.evaluate(([x, y, z]) => window.__brouterMap.setView(x, y, z), [lon, lat, zoom]);

/** Every stop marker lies inside the map. */
async function expectStopsInView(page, count) {
  await expect(markers(page)).toHaveCount(count);
  for (let i = 0; i < count; i++) await expect(markers(page).nth(i)).toBeInViewport({ ratio: 1 });
}

/** Watches where the first stop is on the screen. Returns all places it was seen at. */
async function watchFirstStop(page) {
  await page.evaluate(async () => {
    // A new route opens the summary. The map follows its lower container a frame or two later.
    for (let i = 0; i < 5; i++) await new Promise(requestAnimationFrame);
    window.stopSeenAt = new Set();
    const look = () => {
      const { x, y } = document.querySelector(".brouter-wpt-icon").getBoundingClientRect();
      window.stopSeenAt.add(`${x},${y}`);
      requestAnimationFrame(look);
    };
    look();
  });
  return () => page.evaluate(() => [...window.stopSeenAt]);
}

test.describe("42 · Search shows the whole plan", () => {
  test("start and destination are both in view after the second pick", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, CLOSE_TO_START);
    await openPlanner(page);
    await addWaypointByCoords(page, a.lat, a.lon, "A");
    await expect.poll(() => view(page)).toBe(`17/${a.lat.toFixed(4)}/${a.lon.toFixed(4)}`);
    await addWaypointByCoords(page, b.lat, b.lon, "B");
    await waitForRouteSummary(page);
    await expectStopsInView(page, 2);
    tracker.assertNoErrors();
  });

  // At zoom 17 a degree of latitude is about 145000 px high here.
  for (const [name, size, expanded, step] of [
    ["under the search bar", [390, 780], false, 370],
    ["where the summary will be", [390, 780], false, -350],
    ["far away", [390, 780], false, -1130],
    ["far away, with the elevation profile open", [390, 780], true, -1130],
    ["far away on a phone held sideways", [844, 390], true, -1130],
  ]) {
    test.describe("phone", () => {
      test.use({ hasTouch: true, isMobile: true, viewport: { width: size[0], height: size[1] } });

      test(`no stop is covered: destination ${name}`, async ({ page }) => {
        const tracker = await setup(page);
        await openApp(page, hash);
        await waitForRouteSummary(page);
        if (expanded) await page.getByRole("button", { name: "Elevation", exact: true }).tap();
        const summary = (await page.locator(".elevation-drawer").boundingBox()).height;
        await openPlanner(page);
        await page.getByRole("button", { name: "Clear", exact: true }).tap();
        await expect(markers(page)).toHaveCount(0);
        // The first route opens the summary. It stays away here, only its room counts.
        await page.route("**/brouter?**", () => {});
        await setView(page, a, 17);
        await addWaypointByCoords(page, a.lat, a.lon, "A");
        await addWaypointByCoords(page, a.lat + step / 145_000, a.lon, "B");
        await expect(markers(page)).toHaveCount(2);

        const covered = () =>
          page.evaluate((summaryHeight) => {
            const top = document.querySelector(".map-search").getBoundingClientRect().bottom;
            return [...document.querySelectorAll(".brouter-wpt-icon")]
              .map((marker) => marker.getBoundingClientRect())
              .filter((r) => r.top < top || r.bottom > innerHeight - summaryHeight).length;
          }, summary);
        await expect.poll(covered).toBe(0);
        tracker.assertNoErrors();
      });
    });
  }

  test("a stop that is already in view does not move the map", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, hash);
    await openPlanner(page);
    await waitForRouteSummary(page);
    await expectStopsInView(page, 2);
    const seenAt = await watchFirstStop(page);
    const routed = page.waitForResponse((r) => r.url().includes("/brouter?"));
    // In view, but not in the middle of the map.
    await pick(page, "Add a stop", "start");
    await routed;
    await expect(markers(page)).toHaveCount(3);
    await waitForRouteSummary(page);
    expect(await seenAt()).toHaveLength(1);
    tracker.assertNoErrors();
  });

  test("the same place picked twice is shown like a single stop", async ({ page }) => {
    const tracker = await setup(page);
    // Without an answer, no route summary changes the size of the map.
    await page.route("**/brouter?**", () => {});
    await openApp(page, `#map=14/${b.lat}/${b.lon}`);
    await openPlanner(page);
    await pick(page, "Choose a starting point", "start");
    await expect(markers(page)).toHaveCount(1);
    await setView(page, { lon: b.lon - 1, lat: b.lat }, 14);
    await pick(page, "Choose a destination", "start");
    await expect(markers(page)).toHaveCount(2);
    await expect.poll(() => view(page)).toBe(`14/${a.lat.toFixed(4)}/${a.lon.toFixed(4)}`);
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

    await setView(page, a, 17);
    await pick(page, label, "end");
    await expect.poll(() => view(page)).toBe(`17/${b.lat.toFixed(4)}/${b.lon.toFixed(4)}`);
    tracker.assertNoErrors();
  });

  test("stops set by clicking the map never move it", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, hash);
    await waitForRouteSummary(page);
    const seenAt = await watchFirstStop(page);
    for (const [i, y] of [200, 650].entries()) {
      await page.locator("#brouter-map").click({ position: { x: 1000, y } });
      await expect(markers(page)).toHaveCount(3 + i);
      // Leaflet takes two quick clicks for a double click.
      await page.waitForTimeout(400);
    }
    await waitForRouteSummary(page);
    expect(await seenAt()).toHaveLength(1);
    tracker.assertNoErrors();
  });
});
