import { test, expect } from "@playwright/test";
import { TEST_ROUTE, clickMapFraction, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const drawing = (page) => page.getByRole("group", { name: "Draw area to avoid" });
const guidance = (page) => drawing(page).getByRole("status");
const button = (page, name) => drawing(page).getByRole("button", { name });
const avoid = (page) => page.locator("details.avoid");
const stops = (page) => page.locator(".brouter-wpt-icon");

test("26 · start in the planner, fix wrong corners and finish", async ({ page }) => {
  const tracker = await setupPage(page);
  await openApp(page, TEST_ROUTE.hash);
  await openPlanner(page);
  const lengthBefore = await waitForRouteSummary(page);
  await avoid(page).locator("summary").click();
  await avoid(page).getByRole("button", { name: "Draw area" }).click();
  await expect(guidance(page)).toHaveText("Tap at least 3 corners on the map.");
  await expect(button(page, "Undo corner")).toBeHidden();
  await expect(button(page, "Finish")).toBeHidden();

  await clickMapFraction(page, 0.6, 0.42);
  await expect(guidance(page)).toHaveText("1 corner. Tap 2 more.");
  await clickMapFraction(page, 0.7, 0.42);
  await expect(guidance(page)).toHaveText("2 corners. Tap 1 more.");
  await button(page, "Undo corner").click();
  await expect(guidance(page)).toHaveText("1 corner. Tap 2 more.");

  // The keyboard removes corners too, and never touches the route while an area is drawn.
  await clickMapFraction(page, 0.7, 0.42);
  for (let i = 0; i < 4; i += 1) await page.keyboard.press("Control+z");
  await expect(guidance(page)).toHaveText("Tap at least 3 corners on the map.");
  await expect(stops(page)).toHaveCount(2);

  await clickMapFraction(page, 0.6, 0.42);
  await clickMapFraction(page, 0.7, 0.42);
  await clickMapFraction(page, 0.65, 0.5);
  await expect(guidance(page)).toHaveText("3 corners. Tap more or finish.");
  await button(page, "Finish").click();
  await expect(drawing(page)).toHaveCount(0);
  await expect(avoid(page)).toContainText("Areas (1)");
  await expect(avoid(page)).toContainText("Area 1 (3 corners)");
  await expect(page).toHaveURL(/polygons=/);

  await page.keyboard.press("Control+z");
  await expect(avoid(page).getByText(/Areas \(/)).toBeHidden();
  await expect(stops(page)).toHaveCount(2);
  expect(await waitForRouteSummary(page)).toBe(lengthBefore);
  tracker.assertNoErrors();
});

test("26 · undo leaves the route alone while an area is drawn", async ({ page }) => {
  await setupPage(page);
  await openApp(page, TEST_ROUTE.hash);
  await clickMapFraction(page, 0.8, 0.3); // a third stop, so there is something to undo
  await expect(stops(page)).toHaveCount(3);
  await page.getByRole("button", { name: "Tools", exact: true }).click();
  await page.getByRole("button", { name: "Draw area to avoid" }).click();
  await expect(page.getByTitle("Undo (Ctrl+Z)")).toBeHidden();
  await clickMapFraction(page, 0.6, 0.6);
  await page.keyboard.press("Control+z");
  await page.keyboard.press("Control+z");
  await expect(stops(page)).toHaveCount(3);
  await page.keyboard.press("Escape");
  await expect(drawing(page)).toHaveCount(0);
  await page.keyboard.press("Control+z");
  await expect(stops(page)).toHaveCount(2);
});

test("26 · clicking the first corner again finishes the area", async ({ page }) => {
  await setupPage(page);
  await openApp(page);
  await openPlanner(page);
  await avoid(page).locator("summary").click();
  await avoid(page).getByRole("button", { name: "Draw area" }).click();
  await clickMapFraction(page, 0.6, 0.4);
  await clickMapFraction(page, 0.7, 0.4);
  await clickMapFraction(page, 0.7, 0.5);
  await clickMapFraction(page, 0.6, 0.5);
  await clickMapFraction(page, 0.602, 0.403);
  await expect(drawing(page)).toHaveCount(0);
  await expect(avoid(page)).toContainText("Area 1 (4 corners)");
  await expect(stops(page)).toHaveCount(0);
});

test.describe("26 · on a small phone", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 320, height: 640 } });

  test("the button shows the map and all controls fit", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await page.getByRole("button", { name: "Open planner" }).tap();
    await avoid(page).locator("summary").tap();
    const draw = avoid(page).getByRole("button", { name: "Draw area" });
    await draw.scrollIntoViewIfNeeded();
    expect((await draw.boundingBox()).height).toBeGreaterThanOrEqual(44);
    await draw.tap();
    await expect(page.locator("#planner")).toBeHidden();
    const start = await drawing(page).boundingBox();
    for (const [x, y] of [[60, 260], [220, 260], [140, 400]]) await page.touchscreen.tap(x, y);
    await expect(guidance(page)).toHaveText("3 corners. Tap more or finish.");
    expect(await drawing(page).boundingBox()).toEqual(start); // nothing moves under the finger
    for (const name of ["Cancel", "Undo corner", "Finish"]) {
      await expect(button(page, name)).toBeInViewport({ ratio: 1 });
      const box = await button(page, name).boundingBox();
      expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
    }
    await button(page, "Finish").tap();
    await page.getByRole("button", { name: "Open planner" }).tap();
    const remove = avoid(page).getByRole("button", { name: "Remove area 1" });
    const box = await remove.boundingBox();
    expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
    await remove.tap();
    await expect(avoid(page).getByText(/Areas \(/)).toBeHidden();
    tracker.assertNoErrors();
  });
});

for (const way of ["the first corner", "Finish", "Cancel"]) {
  test(`26 · a double click on ${way} adds no stop`, async ({ page }) => {
    await setupPage(page);
    await openApp(page);
    await openPlanner(page);
    await avoid(page).locator("summary").click();
    await avoid(page).getByRole("button", { name: "Draw area" }).click();
    for (const [x, y] of [[0.6, 0.4], [0.7, 0.4], [0.7, 0.5]]) await clickMapFraction(page, x, y);
    const map = await page.locator("#brouter-map").boundingBox();
    const [x, y] = [map.x + map.width * 0.6, map.y + map.height * 0.4];
    if (way === "the first corner") await page.mouse.dblclick(x, y);
    else await button(page, way).dblclick();
    await expect(drawing(page)).toHaveCount(0);
    if (way === "Cancel") await expect(avoid(page).getByText(/Areas \(/)).toBeHidden();
    else await expect(avoid(page)).toContainText("Area 1 (3 corners)");
    await expect(stops(page)).toHaveCount(0);
    await page.waitForTimeout(500);
    await clickMapFraction(page, 0.5, 0.3);
    await expect(stops(page)).toHaveCount(1);
  });
}
