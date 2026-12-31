import { test, expect } from "@playwright/test";
import { openApp, openPlanner, setupPage } from "./helpers.mjs";

const PASTED = [
  "(50.1109, 8.6821)",
  "50.1109° N, 8.6821° E",
  "8.6821 E 50.1109 N",
  "50,1109 8,6821",
  "N 50° 06.654 E 008° 40.926",
  "50°06'39.24\"N 8°40'55.56\"E",
  "geo:50.1109,8.6821?z=15",
  "https://www.google.com/maps/place/R%C3%B6mer/@50.2,8.7,17z/data=!3m1!4b1!4m4!3m3!8m2!3d50.1109!4d8.6821",
  "https://www.openstreetmap.org/?mlat=50.1109&mlon=8.6821#map=15/50.2/8.7",
  "https://maps.apple.com/?ll=50.1109,8.6821&q=R%C3%B6mer",
];

/** Records what is sent to the place search, which finds nothing. */
async function setup(page) {
  const tracker = await setupPage(page);
  const searches = [];
  await page.route("https://photon.komoot.io/api/*", (route) => {
    searches.push(new URL(route.request().url()).searchParams.get("q"));
    return route.fulfill({ json: { type: "FeatureCollection", features: [] } });
  });
  await page.route("https://nominatim.openstreetmap.org/*", (route) => route.fulfill({ json: [] }));
  return { tracker, searches };
}

test.describe("43 · Paste a position", () => {
  test("positions and map links are read without a place search", async ({ page }) => {
    const { tracker, searches } = await setup(page);
    await openApp(page);
    const field = page.getByLabel("Search places or coordinates");
    for (const text of PASTED) {
      await field.fill(text);
      await field.press("Enter");
      await expect(page.locator(".search-result-title"), text).toHaveText(["50.11090, 8.68210"]);
    }
    expect(searches).toEqual([]);
    tracker.assertNoErrors();
  });

  test("a pasted link becomes the start", async ({ page }) => {
    const { tracker } = await setup(page);
    await openApp(page);
    await openPlanner(page);
    const start = page.getByLabel("Choose a starting point");
    await start.fill(PASTED[7]);
    await start.press("Enter");
    await page.locator(".stop-search .search-result-main").click();
    await expect.poll(() => page.evaluate(() => location.hash)).toContain("lonlats=8.682100,50.110900");
    tracker.assertNoErrors();
  });

  test("addresses and numbers still go to the place search", async ({ page }) => {
    const { searches } = await setup(page);
    await openApp(page);
    const field = page.getByLabel("Search places or coordinates");
    const queries = ["Hauptstraße 5, 60311 Frankfurt", "12, 14 Rue X", "A5", "50 8", "60311 10115"];
    for (const [i, text] of queries.entries()) {
      await field.fill(text);
      await field.press("Enter");
      await expect.poll(() => searches.length).toBe(i + 1);
      await expect(page.locator(".map-search-box .search-err")).toHaveText("No matching places found.");
    }
    expect(searches).toEqual(queries);
  });
});
