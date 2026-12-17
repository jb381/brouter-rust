import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, setupPage } from "./helpers.mjs";

test.use({ hasTouch: true, isMobile: true });

test("the small-screen planner keeps round trips in reach without scrolling", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width: 320, height: 568 });
  await openApp(page);
  await page.getByRole("button", { name: "Open planner" }).tap();

  const planner = page.locator("#planner");
  const loop = planner.getByRole("button", { name: "Create round trip" });
  await expect(page.locator(".roundtrip-popover")).toBeHidden();
  await expect(planner.getByRole("button", { name: "Reverse" })).toBeHidden();
  await expect(planner.getByRole("group", { name: "Alternative Route" })).toBeHidden();
  await expect(loop).toBeInViewport({ ratio: 1 });
  await expect(planner.locator("details.avoid summary")).toBeInViewport({ ratio: 1 });
  await loop.tap();
  await expect(planner).toBeHidden();
  await expect(page.locator(".roundtrip-popover")).toBeVisible();
  tracker.assertNoErrors();
});

test("reorder stops by touch on a small phone", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width: 320, height: 568 });
  await openApp(page, TEST_ROUTE.hash);
  await page.getByRole("button", { name: "Open planner" }).tap();
  const rows = page.locator(".stops .wpt-row");
  const coords = rows.locator(".mono");
  const original = await coords.allTextContents();
  // Allow a line break between latitude and longitude, never inside a number.
  const lines = await coords.first().evaluate((element) => {
    const range = document.createRange();
    range.selectNodeContents(element);
    return range.getClientRects().length;
  });
  expect(lines).toBeLessThanOrEqual(2);
  const moveUp = rows.last().getByTitle("Move waypoint up");
  await expect(moveUp).toBeInViewport({ ratio: 1 });
  const box = await moveUp.boundingBox();
  expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
  await moveUp.tap();
  await expect(coords).toHaveText(original.reverse());
  await expect(rows.first().getByTitle("Remove waypoint")).toBeInViewport({ ratio: 1 });
  await coords.first().tap();
  await expect(page.locator("#planner")).toBeHidden();
  await page.getByRole("button", { name: "Open planner" }).tap();
  await expect(coords).toHaveText(original);
  tracker.assertNoErrors();
});

test("touch drag reorders stops while a tap still reveals the map", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width: 375, height: 667 });
  await openApp(page, TEST_ROUTE.hash);
  await page.getByRole("button", { name: "Open planner" }).tap();
  const coords = page.locator(".stops .wpt-jump .mono");
  const original = await coords.allTextContents();
  const first = await coords.first().boundingBox();
  const last = await coords.last().boundingBox();
  const client = await page.context().newCDPSession(page);
  const touch = (type, box) => client.send("Input.dispatchTouchEvent", {
    type,
    touchPoints: box ? [{ x: box.x + box.width / 2, y: box.y + box.height / 2 }] : [],
  });
  await touch("touchStart", first);
  await touch("touchMove", last);
  await touch("touchCancel");
  await expect(coords).toHaveText(original);
  await touch("touchStart", last);
  await touch("touchMove", first);
  await touch("touchEnd");
  await expect(coords).toHaveText(original.reverse());
  await coords.first().tap();
  await expect(page.locator("#planner")).toBeHidden();
  await expect(page.locator(".brouter-wpt-icon")).toHaveCount(2);
  tracker.assertNoErrors();
});

test("tap the map, undo and reopen tools without dropping extra pins", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width: 320, height: 568 });
  await openApp(page);

  const tools = page.getByRole("button", { name: "Tools", exact: true });
  const circle = page.getByRole("button", { name: "Avoid a circle" });
  const pins = page.locator(".brouter-wpt-icon");
  await expect(tools).toBeVisible();
  await expect(page.locator(".map-toolbar")).toBeHidden();
  await tools.tap();
  await expect(circle).toBeVisible();
  await page.touchscreen.tap(275, 240);
  await expect(circle).toBeHidden();
  await expect(pins).toHaveCount(0);

  await page.touchscreen.tap(160, 240);
  await expect(pins).toHaveCount(1);
  await page.getByTitle("Undo (Ctrl+Z)").tap();
  await expect(pins).toHaveCount(0);
  await page.getByTitle("Redo (Ctrl+Shift+Z)").tap();
  await expect(pins).toHaveCount(1);
  await tools.tap();
  await circle.tap();
  await expect(tools).toHaveAttribute("aria-expanded", "false");
  await page.getByRole("button", { name: "Done" }).tap();
  await tools.tap();
  await page.getByRole("button", { name: "Plan a round trip", exact: true }).tap();
  await page.getByRole("button", { name: "Close round trip" }).tap();
  await tools.tap();
  await page.getByRole("button", { name: "Clear map" }).tap();
  await expect(pins).toHaveCount(0);
  tracker.assertNoErrors();
});

test("plan by search, expand elevation and use tools after rotating", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width: 375, height: 667 });
  await openApp(page);
  const search = page.getByLabel("Search places or coordinates");
  for (const [label, point] of [["Start", TEST_ROUTE.a], ["End", TEST_ROUTE.b]]) {
    await search.tap();
    await search.fill(`${point.lat}, ${point.lon}`);
    await page.getByRole("button", { name: "Search address" }).tap();
    await page.getByRole("button", { name: label, exact: true }).tap();
    await expect(search).toHaveValue("");
  }
  await expect(page.locator(".nav-stat-strong")).toBeVisible();
  await expect(page.locator(".sidebar")).toBeHidden();
  await page.getByRole("button", { name: "Elevation", exact: true }).tap();
  await expect(page.locator(".elevation-svg")).toBeVisible();

  await page.setViewportSize({ width: 812, height: 375 });
  await page.getByRole("button", { name: "Tools", exact: true }).tap();
  await page.getByRole("button", { name: "Zoom to fit route" }).tap();
  await page.getByRole("button", { name: "Elevation", exact: true }).tap();
  await page.getByRole("button", { name: "Open planner", exact: true }).tap();
  await expect(page.locator(".stops .wpt-row")).toHaveCount(2);
  await page.getByTitle("Close panel").tap();
  await expect(page.locator(".sidebar")).toBeHidden();
  tracker.assertNoErrors();
});

test("drag a section of the elevation profile by touch and clear it", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width: 375, height: 667 });
  await openApp(page, TEST_ROUTE.hash);
  await page.getByRole("button", { name: "Elevation", exact: true }).tap();
  const box = await page.locator(".ele-plot-area").boundingBox();
  const client = await page.context().newCDPSession(page);
  const touch = (type, fraction) => client.send("Input.dispatchTouchEvent", {
    type,
    touchPoints: fraction == null ? [] : [{ x: box.x + box.width * fraction, y: box.y + box.height / 2 }],
  });
  await touch("touchStart", 0.15);
  await touch("touchMove", 0.65);
  await touch("touchEnd");
  await expect(page.locator(".route-selection")).toBeVisible();
  await expect(page.locator(".ele-selection")).toBeVisible();
  await page.getByTitle("Clear selection (Esc)").tap();
  await expect(page.locator(".route-selection")).toHaveCount(0);
  await expect(page.locator(".ele-selection")).toHaveCount(0);
  tracker.assertNoErrors();
});

test("route totals and ride shortcuts stay accessible on a small phone", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width: 320, height: 568 });
  await openApp(page, TEST_ROUTE.hash);
  const dock = page.getByRole("group", { name: "Route tools" });
  const panel = page.locator("#planner");
  for (const selector of [".nav-stat-strong", ".nav-duration", ".nav-ascent"]) {
    await expect(page.locator(selector)).toBeInViewport({ ratio: 1 });
  }
  for (const button of await dock.getByRole("button").all()) {
    await expect(button).toBeInViewport({ ratio: 1 });
    const box = await button.boundingBox();
    expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
  }
  await dock.getByText("Places").tap();
  await expect(panel.getByText("Drinking water")).toBeVisible();
  const distances = panel.getByRole("group", { name: "Distance from route" });
  await expect(distances.getByRole("radio")).toHaveCount(5);
  for (const radio of await distances.getByRole("radio").all()) {
    await expect(radio).toBeInViewport({ ratio: 1 });
    const box = await radio.boundingBox();
    expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
  }
  await distances.getByRole("radio", { name: "100 m" }).tap();
  await expect(panel.getByText("Along route", { exact: true })).toBeInViewport({ ratio: 1 });
  await expect(panel.getByText("This area", { exact: true })).toBeInViewport({ ratio: 1 });
  await expect(panel.getByText("Check forecast")).toBeHidden();
  await panel.getByText("Back to map").tap();
  await dock.getByText("Weather").tap();
  await expect(panel.getByLabel("Departure time")).toBeInViewport();
  await expect(panel.locator(".daylight-card")).toBeVisible();
  await expect(panel.getByRole("button", { name: "Photos" })).toHaveCount(0);
  await panel.getByRole("button", { name: "Places", exact: true }).tap();
  await expect(distances.getByRole("radio", { name: "100 m" })).toBeChecked();
  await panel.getByText("Back to map").tap();
  await dock.getByText("Turns").tap();
  await panel.locator(".turns-table .clickable-row").last().tap();
  await expect(panel).toBeHidden();
  await dock.getByText("Turns").tap();
  await expect(panel.locator(".turns-table .selected-turn")).toBeInViewport({ ratio: 1 });
  await panel.getByText("Back to map").tap();
  await page.getByRole("button", { name: "Open planner" }).tap();
  await expect(panel.getByRole("heading", { name: "Route planner" })).toBeVisible();
  tracker.assertNoErrors();
});

test("ride mode prevents accidental map edits until the ride ends", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width: 390, height: 844 });
  await openApp(page, TEST_ROUTE.hash);
  const pins = page.locator(".brouter-wpt-icon");
  await page.locator(".ride-toggle").tap();
  await expect(page.locator(".map-history")).toBeHidden();
  await expect(page.locator(".map-search")).toBeHidden();
  await expect(page.locator(".tools-toggle")).toBeHidden();
  await expect(page.locator(".ride-cue")).toContainText("Preview");
  await page.locator(".ride-cue").tap();
  await expect(page.locator(".tabs")).toBeHidden();
  await expect(page.locator(".turns-table")).toBeVisible();
  await page.getByText("Back to map").tap();
  await expect(page.locator(".brouter-wpt-icon.leaflet-marker-draggable")).toHaveCount(0);
  await page.touchscreen.tap(88, 210);
  await expect(pins).toHaveCount(2);
  await page.getByRole("button", { name: "End ride" }).tap();
  await page.touchscreen.tap(88, 210);
  await expect(pins).toHaveCount(3);
  tracker.assertNoErrors();
});

test("locate centers a single fix without adding pins or sharing it", async ({ page, context }) => {
  const tracker = await setupPage(page);
  await context.grantPermissions(["geolocation"]);
  await context.setGeolocation({ latitude: 51.1234, longitude: 7.4321, accuracy: 10 });
  await page.setViewportSize({ width: 375, height: 667 });
  await openApp(page, TEST_ROUTE.hash);
  await expect(page.locator(".nav-ascent")).toBeVisible();
  const url = page.url();
  await expect(page.locator(".location-fix")).toHaveCount(0);
  await page.getByRole("button", { name: "Show my location" }).tap();
  await expect(page.locator(".location-fix")).toBeVisible();
  const bounds = await page.evaluate(() => JSON.parse(window.__brouterMap.getBounds()));
  expect((bounds.north + bounds.south) / 2).toBeCloseTo(51.1234, 3);
  expect((bounds.east + bounds.west) / 2).toBeCloseTo(7.4321, 3);
  await expect(page).toHaveURL(url);
  await expect(page.locator(".brouter-wpt-icon")).toHaveCount(2);
  tracker.assertNoErrors();
});

test("denied location access leaves the route usable", async ({ page, context }) => {
  const tracker = await setupPage(page);
  await context.grantPermissions([]);
  await page.setViewportSize({ width: 375, height: 667 });
  await openApp(page, TEST_ROUTE.hash);
  await expect(page.locator(".nav-ascent")).toBeVisible();
  const locate = page.getByRole("button", { name: "Show my location" });
  await locate.tap();
  await expect(page.locator(".locate-status")).toContainText("Allow location access");
  await expect(locate).toBeEnabled();
  await page.locator(".ride-toggle").tap();
  await page.getByText("Start GPS").tap();
  await expect(page.locator(".ride-cue")).toContainText("Location blocked");
  await expect(page.getByText("Start GPS")).toBeEnabled();
  await page.getByText("End ride").tap();
  await expect(page.locator(".location-fix")).toHaveCount(0);
  await expect(page.locator(".brouter-wpt-icon")).toHaveCount(2);
  await page.getByRole("button", { name: "Tools", exact: true }).tap();
  await expect(page.getByRole("button", { name: "Zoom to fit route" })).toBeVisible();
  tracker.assertNoErrors();
});

test("GPS progress, stops and recentering work without sharing or editing the route", async ({ page }) => {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width: 320, height: 568 });
  await page.addInitScript(() => {
    window.watches = [];
    window.cleared = [];
    navigator.geolocation.watchPosition = (fix, fail) => window.watches.push({ fix, fail }) - 1;
    navigator.geolocation.clearWatch = (id) => window.cleared.push(id);
  });
  const response = page.waitForResponse(r => r.url().includes("/brouter?"));
  await openApp(page, TEST_ROUTE.hash);
  const coords = (await (await response).json()).features[0].geometry.coordinates;
  const [lon, lat] = coords.at(-1);
  await page.route("https://postpass.geofabrik.de/api/interpreter", route => route.fulfill({
    json: {
      type: "FeatureCollection",
      features: [{
        type: "Feature",
        geometry: { type: "Point", coordinates: [lon, lat] },
        properties: { osm_id: 1, osm_type: "N", tags: { amenity: "drinking_water", name: "Fountain" } },
      }],
    },
  }));
  await page.locator(".ride-toggle").tap();
  const url = page.url();
  const cue = page.locator(".ride-cue");
  const stats = page.locator(".nav-stats");
  const fix = ([longitude, latitude], accuracy = 8) => page.evaluate(
    coords => window.watches.at(-1).fix({ coords }), { latitude, longitude, accuracy }
  );
  await expect(cue).toContainText("Preview");
  expect(await page.evaluate(() => window.watches.length)).toBe(0);
  await page.getByText("Start GPS").tap();
  await expect(cue).toContainText("Finding location");
  await fix(coords[0]);
  await expect(stats).toContainText("Remaining");
  await expect(page.locator(".location-fix")).toBeVisible();
  await expect(cue).toContainText("In ");
  await page.getByText("Places", { exact: true }).tap();
  await page.getByText("Along route", { exact: true }).tap();
  await expect(page.locator(".poi-item")).toContainText("Fountain");
  await expect(page.locator(".poi-item-actions")).toBeHidden();
  await page.getByText("Back to map").tap();
  await expect(page.locator(".next-stop")).toContainText("Fountain");
  await page.setViewportSize({ width: 568, height: 320 });
  await page.getByText("Elevation", { exact: true }).tap();
  for (const selector of [".fit-locked", ".next-stop", ".gps-toggle", ".locate-button", ".leaflet-control-layers-toggle"]) {
    await page.locator(selector).tap({ trial: true, timeout: 3000 });
  }
  await page.getByText("Elevation", { exact: true }).tap();
  await page.setViewportSize({ width: 320, height: 568 });
  await page.locator(".next-stop").tap();
  const centerLon = () => page.evaluate(() => {
    const { west, east } = JSON.parse(window.__brouterMap.getBounds());
    return (west + east) / 2;
  });
  await expect.poll(centerLon).toBeCloseTo(lon, 4);
  await fix(coords[0]);
  expect(await centerLon()).toBeCloseTo(lon, 4);
  await page.getByRole("button", { name: "Show my location" }).tap();
  await expect.poll(centerLon).toBeCloseTo(coords[0][0], 4);
  await fix(coords[0], 150);
  await expect(cue).toContainText("Weak GPS signal");
  await expect(page.locator(".location-fix, .next-stop")).toHaveCount(0);
  await fix([lon + 0.1, lat]);
  await expect(cue).toContainText("Off route");
  await expect(stats).not.toContainText("Remaining");
  await fix(coords.at(-1));
  await expect(cue).toContainText("Arrived");
  await expect(stats).toContainText("100%");
  await expect(page.locator(".next-stop")).toHaveCount(0);
  await page.getByText("Stop GPS").tap();
  await expect(cue).toContainText("Preview");
  await page.getByText("Start GPS").tap();
  await fix(coords[0]);
  await page.getByText("End ride").tap();
  await fix(coords.at(-1)); // A late callback must not restore tracking.
  expect(await page.evaluate(() => window.cleared)).toEqual([0, 1]);
  await expect(page.locator(".location-fix, .ride-cue")).toHaveCount(0);
  await expect(page.locator(".brouter-wpt-icon.leaflet-marker-draggable")).toHaveCount(2);
  await expect(page).toHaveURL(url);
  tracker.assertNoErrors();
});
