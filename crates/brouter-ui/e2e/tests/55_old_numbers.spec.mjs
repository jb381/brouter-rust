import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const ROUTE_CALL = /\/brouter\?/;
const TEXT = "rgb(25, 38, 52)";
const MUTED = "rgb(86, 102, 117)";

const stats = (page) => page.locator(".nav-stats");
const details = (page) => page.locator(".route-summary");

/** Holds every further route request until the returned function answers it. */
async function holdRoutes(page) {
  let answer;
  const answered = new Promise((resolve) => (answer = resolve));
  await page.route(ROUTE_CALL, async (route) => {
    await (await answered)(route).catch(() => {});
  });
  return answer;
}

async function expectDimmed(page) {
  for (const part of [stats(page), details(page)]) {
    await expect(part).toHaveAttribute("aria-busy", "true");
  }
  // Distance has its own element, time and ascent are plain text in theirs.
  await expect(page.locator(".nav-stat-strong")).toHaveCSS("color", MUTED);
  await expect(page.locator(".nav-ascent")).toHaveCSS("color", MUTED);
  await expect(details(page)).toHaveCSS("opacity", "0.65");
}

async function expectFullStrength(page) {
  for (const part of [stats(page), details(page)]) {
    await expect(part).toHaveAttribute("aria-busy", "false");
  }
  await expect(page.locator(".nav-stat-strong")).toHaveCSS("color", TEXT);
  await expect(page.locator(".nav-ascent")).toHaveCSS("color", TEXT);
  await expect(details(page)).toHaveCSS("opacity", "1");
}

async function openRoute(page) {
  await setupPage(page);
  await openApp(page, TEST_ROUTE.hash);
  await waitForRouteSummary(page);
  await openPlanner(page);
}

test("the old numbers are dimmed in place until the new route is there", async ({ page }) => {
  await openRoute(page);
  await expectFullStrength(page);
  const text = await stats(page).innerText();
  // The busy GPX button beside them may move them sideways, so only size and row count.
  const box = async () => (({ y, width, height }) => ({ y, width, height }))(await stats(page).boundingBox());
  const before = await box();

  const answer = await holdRoutes(page);
  await page.getByRole("button", { name: "Alt 1" }).click();
  await expectDimmed(page);
  expect(await stats(page).innerText()).toBe(text);
  expect(await box()).toEqual(before);

  answer((route) => route.continue());
  await waitForRouteSummary(page);
  await expectFullStrength(page);
});

test("a quick answer does not flash", async ({ page }) => {
  await openRoute(page);
  await holdRoutes(page);
  await page.getByRole("button", { name: "Alt 1" }).click();
  // The dimming is on its way, but waits first and then switches without a fade.
  for (const part of [stats(page), details(page)]) {
    await expect(part).toHaveCSS("transition-delay", "0.15s");
    await expect(part).toHaveCSS("transition-duration", "0s");
  }

  // The first route is remembered and comes back at once.
  await page.getByRole("button", { name: "Main route" }).click();
  await expectFullStrength(page);
});

test("a failed round trip leaves the kept route at full strength", async ({ page }) => {
  await openRoute(page);
  const answer = await holdRoutes(page);
  await page.getByRole("button", { name: "Create round trip" }).click();
  await page.locator(".roundtrip-popover button.primary").click();
  await expectDimmed(page);

  answer((route) => route.fulfill({ status: 503, body: "" }));
  await expect(page.getByRole("alert").filter({ visible: true })).toBeVisible();
  await expectFullStrength(page);
});
