import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, setupPage } from "./helpers.mjs";

test.use({ hasTouch: true, isMobile: true });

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
