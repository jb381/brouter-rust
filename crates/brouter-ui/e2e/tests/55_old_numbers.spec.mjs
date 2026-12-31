import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const ROUTE_CALL = /\/brouter\?/;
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

/** How the numbers and lists are drawn right now. Distance has its own element, ascent is plain text. */
const look = (page) =>
  page.evaluate(() => {
    const style = (selector) => getComputedStyle(document.querySelector(selector));
    return {
      distance: style(".nav-stat-strong").color,
      ascent: style(".nav-ascent").color,
      lists: Number(style(".route-summary").opacity),
    };
  });

async function expectDimmed(page, normal) {
  for (const part of [stats(page), details(page)]) {
    await expect(part).toHaveAttribute("aria-busy", "true");
  }
  await expect.poll(async () => (await look(page)).distance).not.toBe(normal.distance);
  await expect.poll(async () => (await look(page)).ascent).not.toBe(normal.ascent);
  await expect.poll(async () => (await look(page)).lists).toBeLessThan(normal.lists);
}

async function expectFullStrength(page, normal) {
  for (const part of [stats(page), details(page)]) {
    await expect(part).toHaveAttribute("aria-busy", "false");
  }
  await expect.poll(() => look(page)).toEqual(normal);
}

async function openRoute(page) {
  await setupPage(page);
  await openApp(page, TEST_ROUTE.hash);
  await waitForRouteSummary(page);
  await openPlanner(page);
  return look(page);
}

test("the old numbers are dimmed in place until the new route is there", async ({ page }) => {
  const normal = await openRoute(page);
  const text = await stats(page).innerText();
  const before = await stats(page).boundingBox();

  const answer = await holdRoutes(page);
  await page.getByRole("button", { name: "Alt 1" }).click();
  await expectDimmed(page, normal);
  expect(await stats(page).innerText()).toBe(text);
  // The busy GPX button beside them may move them sideways, so only size and row count.
  const after = await stats(page).boundingBox();
  for (const side of ["y", "width", "height"]) {
    expect(Math.abs(after[side] - before[side]), side).toBeLessThan(1);
  }

  answer((route) => route.continue());
  await waitForRouteSummary(page);
  await expectFullStrength(page, normal);
});

test("a quick answer does not flash", async ({ page }) => {
  const first = page.waitForResponse(ROUTE_CALL);
  const normal = await openRoute(page);
  const body = await (await first).text();

  // Looks at the moment the numbers become busy and in every frame until they are done.
  await page.evaluate(() => {
    window.busyLooks = [];
    const query = (selector) => document.querySelector(selector);
    const isBusy = () => query(".nav-stats").getAttribute("aria-busy") === "true";
    let start;
    const record = () => {
      if (!isBusy()) return;
      start ??= performance.now();
      window.busyLooks.push({
        ms: performance.now() - start,
        distance: getComputedStyle(query(".nav-stat-strong")).color,
        ascent: getComputedStyle(query(".nav-ascent")).color,
        lists: Number(getComputedStyle(query(".route-summary")).opacity),
      });
      requestAnimationFrame(record);
    };
    new MutationObserver(record).observe(query(".nav-stats"), { attributeFilter: ["aria-busy"] });
  });

  const answer = await holdRoutes(page);
  await page.getByRole("button", { name: "Alt 1" }).click();
  await page.waitForFunction(() => window.busyLooks.length > 0);
  answer((route) => route.fulfill({ contentType: "application/json", body }));
  await expectFullStrength(page, normal);

  // A slow computer may take longer to answer. Only the first 0.1 s must never be dimmed.
  const looks = await page.evaluate(() => window.busyLooks);
  const quick = looks.filter(({ ms }) => ms < 100).map(({ ms, ...drawn }) => drawn);
  expect(quick.length).toBeGreaterThan(0);
  for (const drawn of quick) expect(drawn).toEqual(normal);
});

test("a failed round trip leaves the kept route at full strength", async ({ page }) => {
  const normal = await openRoute(page);
  const answer = await holdRoutes(page);
  await page.getByRole("button", { name: "Create round trip" }).click();
  await page.locator(".roundtrip-popover button.primary").click();
  await expectDimmed(page, normal);

  answer((route) => route.fulfill({ status: 503, body: "" }));
  await expect(page.getByRole("alert").filter({ visible: true })).toBeVisible();
  await expectFullStrength(page, normal);
});
