import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  clickMapFraction,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const { a, b, mid, hash } = TEST_ROUTE;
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

/** The places the search box can find. "twin" is another place with the name of "station". */
const FOUND = {
  station: collection(a, { name: "Hauptbahnhof", city: "Musterstadt" }),
  town: collection(b, { name: "Zielort" }),
  twin: collection(b, { name: "Hauptbahnhof", city: "Musterstadt" }),
  via: collection(mid, { name: "Neues Ziel" }),
};

/** Answers place searches locally and records every title the page shows. */
async function setup(page) {
  const tracker = await setupPage(page);
  await page.route("https://photon.komoot.io/api/*", (route) =>
    route.fulfill(FOUND[new URL(route.request().url()).searchParams.get("q")])
  );
  await page.addInitScript(() => {
    window.titles = [];
    new MutationObserver(() => {
      if (document.title && window.titles.at(-1) !== document.title) window.titles.push(document.title);
    }).observe(document, { childList: true, subtree: true, characterData: true });
  });
  return tracker;
}

const titles = (page) => page.evaluate(() => window.titles);

async function searchStop(page, label, query) {
  await page.getByLabel(label).fill(query);
  await page.keyboard.press("Enter");
  await page.locator(".stop-search .search-result-main").first().click();
}

async function planNamedRoute(page, end = "town") {
  await openPlanner(page);
  await searchStop(page, "Choose a starting point", "station");
  await searchStop(page, "Choose a destination", end);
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
    await searchStop(page, "Add a stop", "via");
    await expect.poll(() => held.length).toBeGreaterThan(0);
    await expect(page.locator(".wpt-name")).toHaveText([
      "Hauptbahnhof, Musterstadt",
      "Zielort",
      "Neues Ziel",
    ]);
    // The new stop and its name are known, but the length still belongs to the old destination.
    expect(await titles(page)).toEqual(before);
    await held[0].continue();
    await expect(page).toHaveTitle(named("Neues Ziel"));
    expect(await titles(page)).toHaveLength(before.length + 1);

    await page.unroute(/\/brouter\?/);
    await page.route(/\/brouter\?/, (route) => route.fulfill({ status: 400, body: "no track found" }));
    await page.getByTitle("Reverse route").click();
    await expect(page).toHaveTitle(PLAIN);
    // The browser logs the failed answer of this test.
    expect(tracker.errors.filter((error) => !error.includes("status of 400"))).toEqual([]);
  });

  test("takes the name of a stop that is found after the route", async ({ page }) => {
    const tracker = await setup(page);
    const held = [];
    await page.route("https://photon.komoot.io/reverse*", (route) => held.push(route));
    await openApp(page, hash);
    await waitForRouteSummary(page);
    await clickMapFraction(page, 0.7, 0.3);
    await expect.poll(() => held.length).toBe(1);
    await waitForRouteSummary(page);
    await expect(page).toHaveTitle(UNNAMED);
    await held[0].fulfill(collection(mid, { name: "Neues Ziel" }));
    await expect(page).toHaveTitle(named("Neues Ziel"));
    tracker.assertNoErrors();
  });

  test("two places with the same name are not a round trip", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page);
    await planNamedRoute(page, "twin");
    await expect(page).toHaveTitle(named("Hauptbahnhof, Musterstadt"));
    tracker.assertNoErrors();
  });

  test("a link without names and a round trip show the length", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, hash);
    await expect(page).toHaveTitle(UNNAMED);
    await openPlanner(page);
    await page.getByRole("button", { name: "Clear", exact: true }).click();
    await expect(page).toHaveTitle(PLAIN);

    await searchStop(page, "Choose a starting point", "station");
    await page.getByRole("button", { name: "Create round trip" }).click();
    const popover = page.locator(".roundtrip-popover");
    await popover.getByLabel("Length (km)").fill(String(TEST_ROUTE.roundtripLengthKm));
    await popover.locator("button.primary").click();
    await expect.poll(() => page.locator(".stops .wpt-row").count()).toBeGreaterThanOrEqual(3);
    // It starts and ends at the named station.
    await expect(page.locator(".wpt-name")).toHaveText(Array(2).fill("Hauptbahnhof, Musterstadt"));
    await expect(page).toHaveTitle(UNNAMED);
    const km = parseInt(await page.title(), 10);
    expect(km * 1000).toBeGreaterThan(TEST_ROUTE.roundtripMinDistM);
    tracker.assertNoErrors();
  });
});
