import { test, expect } from "@playwright/test";
import { openApp, setupPage } from "./helpers.mjs";

const MAP_VIEW = "#map=15/50.1130/8.6670";
const FIX = { latitude: 48.1372, longitude: 11.5756 };

/** Answers searches with nothing and keeps their addresses. `photon` can be out of order. */
async function setup(page, photon = 200) {
  const tracker = await setupPage(page);
  const asked = [];
  const keep = (reply) => (route) => {
    asked.push(new URL(route.request().url()));
    route.fulfill(reply);
  };
  await page.route(
    "https://photon.komoot.io/api/*",
    keep({ status: photon, json: { type: "FeatureCollection", features: [] } })
  );
  await page.route("https://nominatim.openstreetmap.org/search*", keep({ json: [] }));
  return { tracker, asked };
}

async function search(page, query) {
  const field = page.getByLabel("Search places or coordinates");
  await field.fill(query);
  await field.press("Enter");
  await expect(page.locator(".search-err")).toHaveText("No matching places found.");
}

test.describe("40 · Search near the map", () => {
  test("a search prefers places around the map, sent as a coarse position", async ({ page }) => {
    const { tracker, asked } = await setup(page);
    await openApp(page, MAP_VIEW);
    await search(page, "Bahnhofstraße 12");
    const sent = asked[0].searchParams;
    expect(sent.get("q")).toBe("Bahnhofstraße 12");
    expect([sent.get("lat"), sent.get("lon")]).toEqual(["50.1", "8.7"]);

    // It follows the map.
    await page.evaluate(() => window.__brouterMap.setView(13.405, 52.52, 9));
    await search(page, "Hauptstraße");
    const moved = asked[1].searchParams;
    expect([moved.get("lat"), moved.get("lon")]).toEqual(["52.5", "13.4"]);
    tracker.assertNoErrors();
  });

  test("the fallback prefers the same area without excluding others", async ({ page }) => {
    const { asked } = await setup(page, 503);
    await openApp(page, MAP_VIEW);
    await search(page, "Bahnhofstraße 12");
    const sent = asked[1].searchParams;
    expect(asked[1].hostname).toBe("nominatim.openstreetmap.org");
    expect(sent.get("viewbox")).toBe("8.2,50.6,9.2,49.6");
    expect(sent.has("bounded")).toBe(false);
  });

  test("a GPS position is never sent", async ({ page, context }) => {
    await context.grantPermissions(["geolocation"]);
    await context.setGeolocation(FIX);
    const { tracker, asked } = await setup(page);
    await openApp(page, MAP_VIEW);
    await page.getByRole("button", { name: "Show my location" }).click();
    await expect(page.locator(".locate-status")).toHaveText(/^Location snapshot/);
    await search(page, "Bahnhofstraße 12");
    const sent = asked[0].searchParams;
    expect([sent.get("lat"), sent.get("lon")]).toEqual(["50.1", "8.7"]);
    tracker.assertNoErrors();
  });
});
