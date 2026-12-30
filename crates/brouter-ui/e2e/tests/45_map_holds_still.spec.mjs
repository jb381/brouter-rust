import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const { mid, zoom, hash } = TEST_ROUTE;
const EMPTY = `#map=${zoom}/${mid.lat}/${mid.lon}&profile=tretvieh`;
const HOME = { latitude: 51.1234, longitude: 7.4321, accuracy: 10 };
const PHONE = { viewport: { width: 390, height: 780 }, isMobile: true, hasTouch: true };

const pins = (page) => page.locator(".brouter-wpt-icon");
const locate = (page) => page.getByRole("button", { name: "Show my location" });
const status = (page) => page.locator(".locate-status");
const linkView = (page) => page.evaluate(() => location.hash.match(/map=([^&]+)/)[1].split("/").map(Number));

// The center of the visible map, read from the bounds that places and weather use.
const center = (page) => page.evaluate(() => {
  const { north, south, east, west } = JSON.parse(window.__brouterMap.getBounds());
  const y = (lat) => Math.asinh(Math.tan((lat * Math.PI) / 180));
  return [(Math.atan(Math.sinh((y(north) + y(south)) / 2)) * 180) / Math.PI, (east + west) / 2];
});

async function spot(pin) {
  const box = await pin.boundingBox();
  return [box.x + box.width / 2, box.y + box.height / 2];
}

async function expectSpot(pin, [x, y], tolerance = 1) {
  await expect(async () => {
    const [nowX, nowY] = await spot(pin);
    expect(Math.abs(nowX - x)).toBeLessThanOrEqual(tolerance);
    expect(Math.abs(nowY - y)).toBeLessThanOrEqual(tolerance);
  }).toPass({ timeout: 3000 });
}

async function expectLinkShowsMap(page) {
  await expect(async () => {
    const [, lat, lon] = await linkView(page);
    const [mapLat, mapLon] = await center(page);
    expect(Math.abs(lat - mapLat)).toBeLessThan(0.0002);
    expect(Math.abs(lon - mapLon)).toBeLessThan(0.0002);
  }).toPass({ timeout: 3000 });
}

// The resize observer answers in the next frame.
const settle = (page) => page.evaluate(() => new Promise((done) => setTimeout(done, 150)));

const mapHeight = async (page) => (await page.locator("#brouter-map").boundingBox()).height;

// Answers a location request only when the test says so.
async function mockLocation(page) {
  await page.addInitScript(() => {
    navigator.geolocation.getCurrentPosition = (found, failed) => { window.__geo = { found, failed }; };
  });
}
const answer = (page) => page.evaluate((coords) => window.__geo.found({ coords }), HOME);

test.describe("phone", () => {
  test.use(PHONE);

  test("a new route leaves the map where it is, also when the phone is turned", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, EMPTY);
    await page.touchscreen.tap(150, 300);
    await expect(pins(page)).toHaveCount(1);
    const before = await spot(pins(page).first());
    const height = await mapHeight(page);
    await page.touchscreen.tap(250, 380);
    await waitForRouteSummary(page);
    await settle(page);
    expect(await mapHeight(page)).toBeLessThan(height - 80);
    await expectSpot(pins(page).first(), before);
    await expectLinkShowsMap(page);

    await page.setViewportSize({ width: 780, height: 390 });
    await settle(page);
    await expectSpot(pins(page).first(), before);
    await expectLinkShowsMap(page);
    tracker.assertNoErrors();
  });

  test("a link still opens around the center it was shared with", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, hash);
    await waitForRouteSummary(page);
    await settle(page);
    const [, lat, lon] = await linkView(page);
    expect(lat).toBeCloseTo(mid.lat, 3);
    expect(lon).toBeCloseTo(mid.lon, 3);
    await expectLinkShowsMap(page);
    tracker.assertNoErrors();
  });

  test("a stop held at the edge moves the map until it is dropped", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, EMPTY);
    await page.touchscreen.tap(150, 300);
    await expect(pins(page)).toHaveCount(1);
    const cdp = await page.context().newCDPSession(page);
    const touch = (type, x, y) =>
      cdp.send("Input.dispatchTouchEvent", { type, touchPoints: type === "touchEnd" ? [] : [{ x, y }] });
    const [, , startLon] = await linkView(page);
    await touch("touchStart", 150, 300);
    for (const x of [200, 300, 360]) await touch("touchMove", x, 300);
    // Slowly, because every step of the map used to leave the stop a little behind.
    for (let x = 361; x <= 380; x++) {
      await touch("touchMove", x, 300);
      await page.waitForTimeout(40);
    }
    // About half a screen further east.
    await expect.poll(async () => (await center(page))[1] - startLon).toBeGreaterThan((180 * 360) / (256 * 2 ** zoom));
    await touch("touchEnd");
    const dropped = await center(page);
    await expectSpot(pins(page).first(), [380, 300], 2);
    await expectLinkShowsMap(page);
    expect(await center(page)).toEqual(dropped);
    tracker.assertNoErrors();
  });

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

test("panel, panel width and elevation profile leave the map where it is", async ({ page }) => {
  const tracker = await setupPage(page);
  await openApp(page, hash);
  await waitForRouteSummary(page);
  await settle(page);
  const pin = pins(page).first();
  const before = await spot(pin);
  const still = async () => {
    await settle(page);
    await expectSpot(pin, before);
    await expectLinkShowsMap(page);
  };

  await openPlanner(page);
  await still();
  const handle = await page.locator(".sidebar-resize").boundingBox();
  await page.mouse.move(handle.x + 6, handle.y + 300);
  await page.mouse.down();
  await page.mouse.move(handle.x + 86, handle.y + 300, { steps: 5 });
  await page.mouse.up();
  expect((await page.locator(".sidebar-resize").boundingBox()).x).toBeGreaterThan(handle.x + 40);
  await still();
  await page.getByRole("button", { name: "Close panel" }).click();
  await still();
  const height = await mapHeight(page);
  const elevation = page.getByRole("button", { name: "Elevation", exact: true });
  await elevation.click();
  await still();
  expect(await mapHeight(page)).toBeLessThan(height - 80);
  await elevation.click();
  await still();
  tracker.assertNoErrors();
});

test("the mouse moves the map with a stop too, and undo ends it", async ({ page }) => {
  const tracker = await setupPage(page);
  await openApp(page, EMPTY);
  await page.mouse.click(600, 400);
  await expect(pins(page)).toHaveCount(1);
  const [lat] = await center(page);
  await page.mouse.move(600, 400);
  await page.mouse.down();
  await page.mouse.move(600, 40, { steps: 5 });
  await expect.poll(async () => (await center(page))[0] - lat).toBeGreaterThan(0.001);
  await page.keyboard.press("Control+z");
  await expect(pins(page)).toHaveCount(0);
  const stopped = await center(page);
  await settle(page);
  expect(await center(page)).toEqual(stopped);
  await page.mouse.up();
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
  // Far out, so that the space the planner takes is several kilometers wide.
  for (let i = 0; i < 4; i++) {
    await page.getByRole("button", { name: "Zoom out" }).click();
    await page.clock.runFor(500);
  }
  await page.clock.runFor(61_000);
  await expect(page.locator(".location-fix")).toHaveCount(0);
  await openPlanner(page);
  await page.clock.runFor(500);
  expect(await linkView(page)).toEqual(shared);
  await page.getByRole("button", { name: "Close panel" }).click();
  await page.clock.runFor(500);
  expect(await linkView(page)).toEqual(shared);

  // A real move away from there is an ordinary view again.
  await page.mouse.move(700, 300);
  await page.mouse.down();
  await page.mouse.move(300, 300, { steps: 5 });
  await page.mouse.up();
  await page.clock.runFor(1000);
  await expect.poll(async () => (await linkView(page))[1]).toBeCloseTo(HOME.latitude, 1);
  tracker.assertNoErrors();
});
