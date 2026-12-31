import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const { a, b, mid, zoom, hash } = TEST_ROUTE;
const EMPTY = `#map=${zoom}/${mid.lat}/${mid.lon}&profile=tretvieh`;
const HOME = { latitude: 51.1234, longitude: 7.4321, accuracy: 10 };
const PHONE = { viewport: { width: 390, height: 780 }, isMobile: true, hasTouch: true };

const pins = (page) => page.locator(".brouter-wpt-icon");
const locate = (page) => page.getByRole("button", { name: "Show my location" });
const status = (page) => page.locator(".locate-status");
const linkView = (page) => page.evaluate(() => location.hash.match(/map=([^&]+)/)[1].split("/").map(Number));

// The visible map as places and weather see it: its center, and its size in pixels.
const shown = (page, z = 0) => page.evaluate((z) => {
  const { north, south, east, west } = JSON.parse(window.__brouterMap.getBounds());
  const crs = L.CRS.EPSG3857;
  const [nw, se] = [[north, west], [south, east]].map((at) => crs.latLngToPoint(L.latLng(at), z));
  const { lat, lng } = crs.pointToLatLng(nw.add(se).divideBy(2), z);
  return { center: [lat, lng], width: se.x - nw.x, height: se.y - nw.y };
}, z);
const center = async (page) => (await shown(page)).center;

async function spot(pin) {
  const box = await pin.boundingBox();
  return [box.x + box.width / 2, box.y + box.height / 2];
}

async function expectSpot(pin, [x, y]) {
  const [nowX, nowY] = await spot(pin);
  expect(Math.abs(nowX - x)).toBeLessThanOrEqual(1);
  expect(Math.abs(nowY - y)).toBeLessThanOrEqual(1);
}

async function expectLinkShowsMap(page) {
  await expect(async () => {
    const [, lat, lon] = await linkView(page);
    const [mapLat, mapLon] = await center(page);
    expect(Math.abs(lat - mapLat)).toBeLessThan(0.0002);
    expect(Math.abs(lon - mapLon)).toBeLessThan(0.0002);
  }).toPass({ timeout: 3000 });
}

const mapSize = async (page) => {
  const { width, height } = await page.locator("#brouter-map").boundingBox();
  return { width, height };
};

// Does something that changes the size of the map, and waits until Leaflet has noticed.
async function resize(page, act) {
  const before = await mapSize(page);
  await act();
  await expect.poll(() => mapSize(page)).not.toEqual(before);
  await expect(async () => {
    const [z] = await linkView(page);
    const { width, height } = await mapSize(page);
    const map = await shown(page, z);
    expect(Math.abs(map.width - width)).toBeLessThan(2);
    expect(Math.abs(map.height - height)).toBeLessThan(2);
  }).toPass({ timeout: 5000 });
}

// Answers a location request only when the test says so.
async function mockLocation(page) {
  await page.addInitScript(() => {
    navigator.geolocation.getCurrentPosition = (found, failed) => { window.__geo = { found, failed }; };
  });
}
const answer = (page) => page.evaluate((coords) => window.__geo.found({ coords }), HOME);

test.describe("phone", () => {
  test.use(PHONE);

  test("a new route leaves the map where it is, also when the window gets shorter", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, EMPTY);
    await page.touchscreen.tap(150, 300);
    await expect(pins(page)).toHaveCount(1);
    const before = await spot(pins(page).first());
    // Leaflet zooms in when two taps are at most 200 ms apart, even on different places.
    await page.waitForTimeout(300);
    await resize(page, () => page.touchscreen.tap(250, 380));
    await expectSpot(pins(page).first(), before);
    await expectLinkShowsMap(page);

    await resize(page, () => page.setViewportSize({ width: 390, height: 700 }));
    await expectSpot(pins(page).first(), before);
    await expectLinkShowsMap(page);
    tracker.assertNoErrors();
  });

  const stops = hash.match(/lonlats=.*/)[0];
  for (const [what, link, lat] of [
    ["with a view", hash, mid.lat],
    ["with stops only", `#${stops}`, (a.lat + b.lat) / 2],
  ]) {
    test(`a link ${what} keeps its center when the route bar opens`, async ({ page }) => {
      const tracker = await setupPage(page);
      // Far away: a short way is animated, and the animation ends at the right center anyway.
      await openApp(page, `#map=${zoom}/51.5/9.9&profile=tretvieh`);
      await page.touchscreen.tap(150, 300);
      await expect(pins(page)).toHaveCount(1);
      // Pasted into the address bar of a page that has been used already.
      await resize(page, () => page.evaluate((next) => { location.hash = next; }, link));
      await expectLinkShowsMap(page);
      expect(Math.abs((await center(page))[0] - lat)).toBeLessThan(0.0002);

      await page.reload();
      await waitForRouteSummary(page);
      await resize(page, () => page.setViewportSize({ width: 390, height: 700 }));
      expect(Math.abs((await center(page))[0] - lat)).toBeLessThan(0.0002);
      tracker.assertNoErrors();
    });
  }

  test("the location search says so until there is an answer", async ({ page }) => {
    const tracker = await setupPage(page);
    await mockLocation(page);
    await page.clock.install();
    await openApp(page, EMPTY);
    await locate(page).tap();
    await page.clock.runFor(14_000);
    await expect(status(page)).toHaveText("Finding your location…");
    await answer(page);
    await expect(status(page)).toContainText("Location snapshot");
    expect((await center(page))[0]).toBeCloseTo(HOME.latitude, 3);
    await page.clock.runFor(5_500);
    await expect(status(page)).toBeEmpty();
    tracker.assertNoErrors();
  });

  for (const [what, act] of [
    ["moving the map", async (page) => {
      await page.getByRole("button", { name: "Zoom in" }).tap();
      await expect.poll(async () => (await linkView(page))[0]).toBe(zoom + 1);
    }],
    ["placing a stop", async (page) => {
      await page.touchscreen.tap(150, 300);
      await expect(pins(page)).toHaveCount(1);
    }],
  ]) {
    test(`a late location does not take the map away after ${what}`, async ({ page }) => {
      const tracker = await setupPage(page);
      await mockLocation(page);
      await openApp(page, EMPTY);
      await locate(page).tap();
      await act(page);
      const view = await center(page);
      await answer(page);
      await expect(status(page)).toHaveText("Location found. Press again to go there.");
      await expect(page.locator(".location-fix")).toHaveCount(1);
      expect(await center(page)).toEqual(view);
      await locate(page).tap();
      await answer(page);
      await expect(page.locator(".location-fix")).toBeInViewport();
      expect((await center(page))[0]).toBeCloseTo(HOME.latitude, 3);
      tracker.assertNoErrors();
    });
  }
});

test("the elevation profile leaves the map where it is, the side panel keeps its center", async ({ page }) => {
  const tracker = await setupPage(page);
  await openApp(page, EMPTY);
  await resize(page, () => page.evaluate((next) => { location.hash = next; }, hash));
  const pin = pins(page).first();
  const before = await spot(pin);
  // Only with the keyboard: no pointer has been pressed on this page.
  const elevation = page.getByRole("button", { name: "Elevation", exact: true });
  for (const key of ["Enter", "Space"]) {
    await resize(page, () => elevation.press(key));
    await expectSpot(pin, before);
    await expectLinkShowsMap(page);
  }

  const view = await linkView(page);
  await resize(page, () => openPlanner(page));
  expect(await linkView(page)).toEqual(view);
  await expectLinkShowsMap(page);
  tracker.assertNoErrors();
});

test("a late location does not take the map away while a stop is dragged", async ({ page }) => {
  const tracker = await setupPage(page);
  await mockLocation(page);
  await openApp(page, EMPTY);
  await page.mouse.click(600, 400);
  await expect(pins(page)).toHaveCount(1);
  await locate(page).click();
  const view = await center(page);
  await page.mouse.move(600, 400);
  await page.mouse.down();
  await page.mouse.move(700, 450, { steps: 3 });
  await answer(page);
  expect(await center(page)).toEqual(view);
  await page.mouse.up();
  await expectSpot(pins(page).first(), [700, 450]);
  tracker.assertNoErrors();
});

test("a view around the own location stays out of the link after the dot is gone", async ({ page }) => {
  const tracker = await setupPage(page);
  await mockLocation(page);
  await page.clock.install();
  await openApp(page, hash);
  await waitForRouteSummary(page);
  await locate(page).click();
  await answer(page);
  const shared = await linkView(page);
  expect(shared[1]).toBeCloseTo(mid.lat, 1);
  // Far out, so that the space the elevation profile takes is several kilometers high.
  for (let i = 0; i < 4; i++) {
    await page.getByRole("button", { name: "Zoom out" }).click();
    await page.clock.runFor(500);
  }
  await page.clock.runFor(61_000);
  await expect(page.locator(".location-fix")).toHaveCount(0);
  for (const name of ["Elevation", "Zoom out", "Elevation", "Zoom in"]) {
    await page.getByRole("button", { name, exact: true }).click();
    await page.clock.runFor(500);
    expect(await linkView(page)).toEqual(shared);
  }

  // A real move away from there is an ordinary view again.
  await page.mouse.move(700, 300);
  await page.mouse.down();
  await page.mouse.move(300, 300, { steps: 5 });
  await page.mouse.up();
  await page.clock.runFor(1000);
  await expect.poll(async () => (await linkView(page))[1]).toBeCloseTo(HOME.latitude, 1);
  tracker.assertNoErrors();
});

test("a resize while the map is dragged onto the own location stays out of the link", async ({ page }) => {
  const tracker = await setupPage(page);
  await mockLocation(page);
  await page.setViewportSize({ width: 1280, height: 800 });
  await openApp(page, EMPTY);
  await locate(page).click();
  await answer(page);
  // The location zooms in to 15. From there one drag away, and one back.
  const drag = async (from, to) => {
    await page.mouse.move(from, 300);
    await page.mouse.down();
    await page.mouse.move(to, 300, { steps: 5 });
    await page.waitForTimeout(150); // no inertia
  };
  for (let z = 14; z >= 11; z--) {
    await page.getByRole("button", { name: "Zoom out" }).click();
    await expect.poll(async () => Math.round((await shown(page, z)).width)).toBe(1280);
    await page.waitForTimeout(300); // the end of the zoom animation
  }
  await drag(700, 300);
  await page.mouse.up();
  await expectLinkShowsMap(page);
  const shared = await linkView(page);
  await drag(300, 700);
  const before = await center(page);
  expect(before[1]).toBeCloseTo(HOME.longitude, 2);
  await page.setViewportSize({ width: 1280, height: 500 });
  // The center moves by 150 px, more than 7 km.
  await expect.poll(async () => (await center(page))[0] - before[0]).toBeGreaterThan(0.05);
  expect(await linkView(page)).toEqual(shared);
  await page.mouse.up();
  await page.waitForTimeout(300);
  expect(await linkView(page)).toEqual(shared);
  tracker.assertNoErrors();
});
