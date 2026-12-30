import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, setupPage } from "./helpers.mjs";

test.use({ hasTouch: true, isMobile: true, viewport: { width: 320, height: 640 } });

const NAMES = ["Main river start with a long name", "Berger hill", "Finish loop"];

async function importRace(page) {
  const coords = [TEST_ROUTE.a, TEST_ROUTE.mid, TEST_ROUTE.b];
  await page.locator('input[type="file"][accept*=".rd5"][accept*=".gpx"]').setInputFiles(
    coords.map(({ lat, lon }, i) => ({
      name: `${i + 1}.gpx`,
      mimeType: "application/gpx+xml",
      buffer: Buffer.from(`<gpx><trk><name>${NAMES[i]}</name><trkseg>
        <trkpt lat="${lat}" lon="${lon}"><ele>100</ele></trkpt>
        <trkpt lat="${lat}" lon="${lon + 0.0001}"><ele>120</ele></trkpt>
      </trkseg></trk></gpx>`),
    }))
  );
  await expect(page.locator(".parcours-card")).toHaveCount(3);
}

async function routeAllLegs(page) {
  await page.getByRole("button", { name: "Route all legs" }).tap();
  await expect(page.locator(".leg-badge.routed")).toHaveCount(2, { timeout: 20_000 });
}

/** Everything in the plan that a person would miss: order, names, leg states and distances. */
const plan = (page) =>
  page.evaluate(() =>
    [...document.querySelectorAll(".parcours-name, .leg-badge, .free-leg-metrics")].map((e) => e.textContent)
  );

const smallTargets = (page, scope) =>
  page.locator(scope).evaluateAll((buttons) =>
    buttons
      .filter((b) => b.checkVisibility())
      .map((b) => [b.getAttribute("aria-label") || b.title || b.textContent, b.getBoundingClientRect()])
      .filter(([, r]) => r.width < 43.9 || r.height < 43.9)
      .map(([name, r]) => `${name}: ${r.width}x${r.height}`)
  );

test("race planner buttons are large enough to tap and fit a small phone", async ({ page }) => {
  const tracker = await setupPage(page);
  await openApp(page);
  await importRace(page);
  await page.locator(".free-leg-card").first().getByRole("button", { name: "Plan", exact: true }).tap();
  await expect(page.locator(".free-leg-card.routed")).toHaveCount(1, { timeout: 20_000 });

  expect(await smallTargets(page, ".parcours-tab button, .parcours-tab select")).toEqual([]);
  const overflow = await page.locator(".sidebar-scroll").evaluate((el) => {
    const right = el.getBoundingClientRect().right;
    return [...el.querySelectorAll(".parcours-tab *")].filter(
      (e) => e.checkVisibility() && e.getBoundingClientRect().right > right
    ).length;
  });
  expect(overflow).toBe(0);

  await page.getByRole("button", { name: "Close panel" }).tap();
  expect(await smallTargets(page, ".gpx-ref-pill button")).toEqual([]);
  tracker.assertNoErrors();
});

test("clearing the race plan or part of it can be undone", async ({ page }) => {
  const tracker = await setupPage(page);
  await openApp(page);
  await importRace(page);
  await routeAllLegs(page);
  const before = await plan(page);
  const undo = page.getByRole("button", { name: "Undo", exact: true }).filter({ visible: true });
  const status = page.locator(".parcours-undo");
  await expect(status).toHaveAttribute("role", "status");

  for (const [name, message] of [
    ["Clear all", "Cleared race plan"],
    ["Remove P2 Berger hill", "Removed Berger hill"],
    ["Clear free leg 2", "Cleared free leg 2"],
  ]) {
    await page.getByRole("button", { name, exact: true }).tap();
    await expect(status).toContainText(message);
    expect(await plan(page)).not.toEqual(before);
    // In reach without scrolling, wherever the removed item was.
    await expect(undo).toBeInViewport({ ratio: 1 });
    await undo.press("Enter");
    await expect.poll(() => plan(page)).toEqual(before);
    await expect(status).toBeEmpty();
    // The button is gone, but the keyboard stays in the race plan.
    await expect(status).toBeFocused();
  }

  // The close button on the map clears the plan too, so the map offers the undo.
  await page.getByRole("button", { name: "Close panel" }).tap();
  await page.getByRole("button", { name: "Clear all parcours segments" }).tap();
  await expect(page.locator(".parcours-pin")).toHaveCount(0);
  await expect(page.locator(".gpx-ref-pill")).toContainText("Cleared race plan");
  expect(await smallTargets(page, ".gpx-ref-pill button")).toEqual([]);
  await undo.tap();
  await expect(page.locator(".parcours-pin")).toHaveCount(6);
  await page.getByRole("button", { name: "Plan legs" }).tap();
  expect(await plan(page)).toEqual(before);
  tracker.assertNoErrors();
});

test("an answer that arrives after clearing or resetting changes nothing", async ({ page }) => {
  const tracker = await setupPage(page);
  await openApp(page);
  await importRace(page);
  let release;
  const gate = new Promise((resolve) => (release = resolve));
  await page.route(/\/brouter\?/, async (route) => {
    await gate;
    await route.continue().catch(() => {});
  });
  await page.getByRole("button", { name: "Route all legs" }).tap();
  await expect(page.locator(".parcours-tab").getByRole("status").first()).toContainText("(1/2)");
  await page.getByRole("button", { name: "Clear all", exact: true }).tap();
  await page.getByRole("button", { name: "Undo", exact: true }).filter({ visible: true }).tap();
  release();
  await page.unroute(/\/brouter\?/);
  await page.waitForTimeout(800);
  await expect(page.locator(".leg-badge")).toHaveText(["Unplanned", "Unplanned"]);
  await expect(page.locator(".batch-status-row")).toHaveCount(0);
  await expect(page.locator(".nav-stat-strong")).toHaveCount(0);
  await routeAllLegs(page);
  tracker.assertNoErrors();
});

test("a hidden segment stays readable and says that it is hidden", async ({ page }) => {
  await setupPage(page);
  await openApp(page);
  await importRace(page);
  await page.getByRole("button", { name: "Hide P2 Berger hill on map" }).tap();
  const card = page.locator(".parcours-card").nth(1);
  await expect(card).toContainText("Hidden");
  await expect(card).toHaveCSS("opacity", "1");
  await expect(page.locator(".parcours-pin")).toHaveCount(4);
  await page.getByRole("button", { name: "Show P2 Berger hill on map" }).tap();
  await expect(card).not.toContainText("Hidden");
  await expect(page.locator(".parcours-pin")).toHaveCount(6);
});
