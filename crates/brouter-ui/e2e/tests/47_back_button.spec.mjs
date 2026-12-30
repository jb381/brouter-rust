import { test, expect } from "@playwright/test";
import { TEST_ROUTE, navTab, openApp, openPlanner, setupPage } from "./helpers.mjs";

const { hash } = TEST_ROUTE;
const PHONE = { viewport: { width: 390, height: 780 }, hasTouch: true, isMobile: true };
const LANDSCAPE = { width: 844, height: 390 };

const planner = (page) => page.locator("#planner");
const editor = (page) => page.getByRole("dialog", { name: "Profile editor" });
const openEditor = async (page) => {
  await navTab(page, "More").click();
  await page.getByRole("button", { name: "Advanced profile" }).click();
  await page.getByRole("button", { name: "Edit .brf" }).click();
  await expect(editor(page)).toBeVisible();
};
const expectWatchers = (page, count) =>
  expect.poll(() => page.evaluate(() => window.__watchers.size)).toBe(count);

/**
 * A close request without a key event, like Back on Android. In desktop Chromium only Esc makes
 * one, so the key event is hidden from the app and its Esc handlers cannot close anything.
 */
async function closeRequest(page) {
  await page.evaluate(() => (window.__hideEsc = true));
  await page.keyboard.press("Escape");
  await page.evaluate(() => (window.__hideEsc = false));
}

/** Opens the app from another page, so that leaving it can be seen. */
async function start(page) {
  const tracker = await setupPage(page);
  await page.addInitScript(() => {
    addEventListener("keydown", (e) => window.__hideEsc && e.stopImmediatePropagation(), true);
    // The watchers that would still catch Back.
    window.__watchers = new Set();
    const Native = window.CloseWatcher;
    window.CloseWatcher = class extends Native {
      constructor() {
        super();
        window.__watchers.add(this);
        this.addEventListener("close", () => window.__watchers.delete(this));
      }
      destroy() {
        super.destroy();
        window.__watchers.delete(this);
      }
    };
  });
  await page.goto("about:blank");
  await openApp(page, hash);
  await expect(page.locator(".brouter-wpt-icon")).toHaveCount(2);
  return tracker;
}

test.describe("47 · A close request closes what covers the map", () => {
  test.use(PHONE);

  test("it closes the panel, keeps the plan and leaves Back alone afterwards", async ({ page }) => {
    const tracker = await start(page);
    await expectWatchers(page, 0);
    await openPlanner(page);
    await expectWatchers(page, 1);
    await page.getByRole("button", { name: "Reverse" }).click();
    const plan = await page.evaluate(() => location.hash);
    await closeRequest(page);
    await expect(planner(page)).toBeHidden();
    await expect(page.getByRole("button", { name: "Open planner", exact: true })).toBeFocused();
    expect(await page.evaluate(() => location.hash)).toBe(plan);
    await expectWatchers(page, 0);
    tracker.assertNoErrors();
    await page.goBack();
    await expect(page).toHaveURL("about:blank");
  });

  test("closing the panel another way ends the watching", async ({ page }) => {
    const tracker = await start(page);
    for (const close of [
      () => page.getByRole("button", { name: "Close panel" }).click(),
      () => page.getByRole("button", { name: "Back to map" }).click(),
      () => page.keyboard.press("Escape"),
      () => page.locator(".stops .wpt-jump").first().click(),
    ]) {
      await openPlanner(page);
      await expectWatchers(page, 1);
      await close();
      await expect(planner(page)).toBeHidden();
      await expectWatchers(page, 0);
    }
    tracker.assertNoErrors();
  });

  test("the profile editor closes first, also during an upload", async ({ page }) => {
    const tracker = await start(page);
    // An upload that never ends.
    await page.route("**/brouter/profile*", (route) =>
      route.request().method() === "POST" ? undefined : route.fallback()
    );
    await openPlanner(page);
    await openEditor(page);
    await expectWatchers(page, 1);
    const apply = editor(page).getByRole("button", { name: "Compile and apply" });
    await apply.click();
    await expect(apply).toBeDisabled();
    await closeRequest(page);
    await expect(editor(page)).toBeHidden();
    await expect(planner(page)).toBeVisible();

    await page.getByRole("button", { name: "Edit .brf" }).click();
    await expect(apply).toBeEnabled();
    // Two requests in a row, without a tap between them.
    await closeRequest(page);
    await expect(editor(page)).toBeHidden();
    await expectWatchers(page, 1);
    await closeRequest(page);
    await expect(planner(page)).toBeHidden();
    await expectWatchers(page, 0);
    tracker.assertNoErrors();
  });

  test("Esc closes one thing at a time", async ({ page }) => {
    const tracker = await start(page);
    for (const focused of [true, false]) {
      await openPlanner(page);
      await openEditor(page);
      if (!focused) await page.evaluate(() => document.activeElement.blur());
      await page.keyboard.press("Escape");
      await expect(editor(page)).toBeHidden();
      // The panel is watched again, so nothing is left that could close it with the same press.
      await expectWatchers(page, 1);
      await expect(planner(page)).toBeVisible();
      if (!focused) await page.evaluate(() => document.activeElement.blur());
      await page.keyboard.press("Escape");
      await expect(planner(page)).toBeHidden();
    }
    tracker.assertNoErrors();
  });

  test("in landscape it closes the ride panel, not the planner beside the map", async ({ page }) => {
    const tracker = await start(page);
    await openPlanner(page);
    await expectWatchers(page, 1);
    await page.setViewportSize(LANDSCAPE);
    await expectWatchers(page, 0);
    await closeRequest(page);
    await expect(planner(page)).toBeVisible();
    await page.setViewportSize(PHONE.viewport);
    await expectWatchers(page, 1);
    await closeRequest(page);
    await expect(planner(page)).toBeHidden();

    await page.setViewportSize(LANDSCAPE);
    await page.getByRole("button", { name: "Places", exact: true }).click();
    await expect(planner(page)).toHaveClass(/ride-panel/);
    await expectWatchers(page, 1);
    await closeRequest(page);
    await expect(planner(page)).toBeHidden();
    await expectWatchers(page, 0);
    tracker.assertNoErrors();
  });

  test("without CloseWatcher everything works as before", async ({ page }) => {
    const tracker = await setupPage(page);
    await page.addInitScript(() => delete window.CloseWatcher);
    await openApp(page, hash);
    await openPlanner(page);
    await openEditor(page);
    await page.keyboard.press("Escape");
    await expect(editor(page)).toBeHidden();
    await page.getByRole("button", { name: "Close panel" }).click();
    await expect(planner(page)).toBeHidden();
    tracker.assertNoErrors();
  });
});

test("47 · On a wide screen nothing is watched", async ({ page }) => {
  const tracker = await start(page);
  await openPlanner(page);
  await openEditor(page);
  await expectWatchers(page, 0);
  tracker.assertNoErrors();
});
