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
  const moveUp = rows.last().getByTitle("Move stop up");
  await expect(moveUp).toBeInViewport({ ratio: 1 });
  const box = await moveUp.boundingBox();
  expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
  await moveUp.tap();
  await expect(coords).toHaveText(original.reverse());
  await expect(rows.first().getByTitle("Remove stop")).toBeInViewport({ ratio: 1 });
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
  const circles = page.locator(".stops .wpt-jump .wpt-dot");
  const first = await circles.first().boundingBox();
  const last = await circles.last().boundingBox();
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
  const area = page.getByRole("button", { name: "Draw area to avoid" });
  const pins = page.locator(".brouter-wpt-icon");
  await expect(tools).toBeVisible();
  await expect(page.locator(".map-toolbar")).toBeHidden();
  await tools.tap();
  await expect(area).toBeVisible();
  await page.touchscreen.tap(275, 240);
  await expect(area).toBeHidden();
  await expect(pins).toHaveCount(0);

  await page.touchscreen.tap(160, 240);
  await expect(pins).toHaveCount(1);
  await page.getByTitle("Undo (Ctrl+Z)").tap();
  await expect(pins).toHaveCount(0);
  await page.getByTitle("Redo (Ctrl+Shift+Z)").tap();
  await expect(pins).toHaveCount(1);
  await tools.tap();
  await area.tap();
  await expect(tools).toHaveAttribute("aria-expanded", "false");
  await page.locator(".nogo-floating-pill").getByRole("button", { name: "Cancel" }).tap();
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
  const picker = panel.getByRole("button", { name: /stop types/ });
  const initialHeight = (await picker.boundingBox()).height;
  await picker.tap();
  const options = panel.getByRole("group", { name: "Stop types" });
  for (const option of await options.getByRole("checkbox").all()) {
    await option.check();
  }
  await expect(picker).toHaveText("7 stop types");
  expect((await picker.boundingBox()).height).toBe(initialHeight);
  expect(await picker.evaluate((button) => button.scrollWidth <= button.clientWidth)).toBe(true);
  await panel.getByText("Drinking water").tap();
  await expect(picker).toHaveText("6 stop types");
  await picker.tap();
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
  await page.getByRole("button", { name: "Open planner" }).tap();
  await expect(panel.getByRole("heading", { name: "Route planner" })).toBeVisible();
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
  await expect(page.locator(".location-fix")).toHaveCount(0);
  await expect(page.locator(".brouter-wpt-icon")).toHaveCount(2);
  await page.getByRole("button", { name: "Tools", exact: true }).tap();
  await expect(page.getByRole("button", { name: "Zoom to fit route" })).toBeVisible();
  tracker.assertNoErrors();
});
