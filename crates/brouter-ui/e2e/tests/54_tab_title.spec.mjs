import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  clickMapFraction,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const { a, b, hash } = TEST_ROUTE;
const PLAIN = "BRouter.courses · Route planner";
const LENGTH = "\\d+ k?m · BRouter\\.courses$";
const UNNAMED = new RegExp(`^${LENGTH}`);
const named = (place) => new RegExp(`^${place}, ${LENGTH}`);

const collection = ({ lon, lat }, properties) => ({
  json: {
    type: "FeatureCollection",
    features: [{ type: "Feature", geometry: { type: "Point", coordinates: [lon, lat] }, properties }],
  },
});

/** Answers place searches locally and records every title the page shows. */
async function setup(page) {
  const tracker = await setupPage(page);
  await page.route("https://photon.komoot.io/api/*", (route) => {
    const start = new URL(route.request().url()).searchParams.get("q") === "station";
    return route.fulfill(
      start
        ? collection(a, { name: "Hauptbahnhof", city: "Musterstadt" })
        : collection(b, { name: "Zielort" })
    );
  });
  await page.addInitScript(() => {
    window.titles = [];
    new MutationObserver(() => {
      if (document.title && window.titles.at(-1) !== document.title) window.titles.push(document.title);
    }).observe(document, { childList: true, subtree: true, characterData: true });
  });
  return tracker;
}

const titles = (page) => page.evaluate(() => window.titles);

async function planNamedRoute(page) {
  await openPlanner(page);
  for (const [label, query] of [
    ["Choose a starting point", "station"],
    ["Choose a destination", "town"],
  ]) {
    await page.getByLabel(label).fill(query);
    await page.keyboard.press("Enter");
    await page.locator(".stop-search .search-result-main").first().click();
  }
  await waitForRouteSummary(page);
}

test.describe("54 · Tab title", () => {
  test("says where the route goes and how long it is", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page);
    await expect(page).toHaveTitle(PLAIN);
    await planNamedRoute(page);
    await expect(page).toHaveTitle(named("Zielort"));

    await page.getByTitle("Reverse route").click();
    await expect(page).toHaveTitle(named("Hauptbahnhof, Musterstadt"));
    await page.getByRole("button", { name: "Clear", exact: true }).click();
    await expect(page).toHaveTitle(PLAIN);
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect(page).toHaveTitle(named("Hauptbahnhof, Musterstadt"));
    // Every title once: nothing in between, not even the old one.
    expect((await titles(page)).map((title) => title.replace(/, \d.*/, ""))).toEqual([
      PLAIN,
      "Zielort",
      "Hauptbahnhof, Musterstadt",
      PLAIN,
      "Hauptbahnhof, Musterstadt",
    ]);
    tracker.assertNoErrors();
  });

  test("stays while a route is calculated and goes when it fails", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page);
    await planNamedRoute(page);
    await expect(page).toHaveTitle(named("Zielort"));
    const before = await titles(page);

    const held = [];
    await page.route(/\/brouter\?/, (route) => held.push(route));
    await page.route("https://photon.komoot.io/reverse*", (route) =>
      route.fulfill(collection(b, { name: "Neues Ziel" }))
    );
    await clickMapFraction(page, 0.7, 0.3);
    await expect.poll(() => held.length).toBeGreaterThan(0);
    await expect(page.locator(".wpt-name")).toHaveText([
      "Hauptbahnhof, Musterstadt",
      "Zielort",
      "Neues Ziel",
    ]);
    // The new name is known, but the length still belongs to the old destination.
    expect(await titles(page)).toEqual(before);
    await held[0].continue();
    await expect(page).toHaveTitle(named("Neues Ziel"));
    expect(await titles(page)).toHaveLength(before.length + 1);

    await page.unroute(/\/brouter\?/);
    await page.route(/\/brouter\?/, (route) => route.fulfill({ status: 400, body: "no track found" }));
    await page.getByTitle("Reverse route").click();
    await expect(page).toHaveTitle(PLAIN);
    tracker.errors.length = 0; // The browser logs the 400 of this test itself.
  });

  test("a link without names and a round trip show the length", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, hash);
    await expect(page).toHaveTitle(UNNAMED);
    await openPlanner(page);
    await page.getByRole("button", { name: "Clear", exact: true }).click();
    await page.getByLabel("Choose a starting point").fill("station");
    await page.keyboard.press("Enter");
    await page.locator(".stop-search .search-result-main").first().click();
    await page.getByRole("button", { name: "Create round trip" }).click();
    await page.locator(".roundtrip-popover button.primary").click();
    await expect(page).toHaveTitle(UNNAMED);
    await expect(page.locator(".wpt-name").first()).toHaveText("Hauptbahnhof, Musterstadt");
    tracker.assertNoErrors();
  });
});
