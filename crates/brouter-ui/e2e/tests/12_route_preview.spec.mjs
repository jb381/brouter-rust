import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, setupPage } from "./helpers.mjs";

const LONG_HASH = "#map=9/50.0000/9.3000&lonlats=8.6821,50.1109;9.9300,49.7900&profile=trekking";
const isPreview = (url) => new URL(url).searchParams.get("profile:pass2coefficient") === "-1";

// The CI map is too small for long routes, so both answers reuse a short route that exists
// there, with a length and a delay that tell them apart.
async function fakeLongRoutes(page, { fullDelay, fullStatus = 200 }) {
  const seen = { preview: 0 };
  await page.route(/\/brouter\?/, async (route) => {
    const url = new URL(route.request().url());
    const preview = isPreview(url.href);
    if (preview) {
      seen.preview += 1;
      // The server may refuse a preview when it is busy.
      expect(url.searchParams.get("preview")).toBe("1");
    }
    try {
      if (!preview) await new Promise((r) => setTimeout(r, fullDelay));
      if (!preview && fullStatus !== 200) {
        await route.fulfill({ status: fullStatus, body: "no track found" });
        return;
      }
      const { a, b } = TEST_ROUTE;
      const response = await route.fetch({
        url: `${url.origin}/brouter?lonlats=${a.lon},${a.lat}|${b.lon},${b.lat}&profile=trekking&alternativeidx=0&format=geojson`,
      });
      const json = await response.json();
      json.features[0].properties["track-length"] = preview ? "118400" : "112000";
      await route.fulfill({ response, json });
    } catch {
      await route.abort().catch(() => {});
    }
  });
  return seen;
}

const pill = (page) => page.locator(".map-loading-pill");
const summary = (page) => page.locator(".nav-stat-strong").first();

test.describe("12 · Preview for long routes", () => {
  test("labels the preview and replaces it with the final route", async ({ page }) => {
    const tracker = await setupPage(page);
    const seen = await fakeLongRoutes(page, { fullDelay: 4000 });
    await openApp(page, LONG_HASH);
    await expect(pill(page)).toContainText("Preview, about 118 km");
    // The preview is not a result yet: its numbers stay out of the route summary.
    await expect(summary(page)).not.toContainText("118");
    await expect(summary(page)).toContainText("112", { timeout: 15_000 });
    await expect(pill(page)).toHaveCount(0);
    expect(seen.preview).toBe(1);
    tracker.assertNoErrors();
  });

  test("asks for no preview when the server answers quickly", async ({ page }) => {
    await setupPage(page);
    const seen = await fakeLongRoutes(page, { fullDelay: 0 });
    await openApp(page, LONG_HASH);
    await expect(summary(page)).toContainText("112", { timeout: 15_000 });
    await page.waitForTimeout(1300);
    expect(seen.preview).toBe(0);
  });

  test("removes the preview when the full calculation fails", async ({ page }) => {
    await setupPage(page);
    await fakeLongRoutes(page, { fullDelay: 2500, fullStatus: 400 });
    await openApp(page, LONG_HASH);
    await expect(pill(page)).toContainText("Preview");
    await expect(page.locator(".map-error-toast")).toBeVisible({ timeout: 15_000 });
    await expect(pill(page)).toHaveCount(0);
  });

  test("hides the marks of the previous route while a preview is shown", async ({ page }) => {
    await setupPage(page);
    await fakeLongRoutes(page, { fullDelay: 0 });
    await openApp(page, LONG_HASH);
    await expect(summary(page)).toContainText("112", { timeout: 15_000 });
    const selected = page.locator(".route-selection");
    await page.evaluate(() => window.__brouterMap.setRouteSelection(1, 5, false));
    await expect(selected).toHaveCount(1);

    await page.evaluate(() =>
      window.__brouterMap.setRoutePreview(new Float64Array([50.11, 8.68, 49.9, 9.3, 49.79, 9.93]))
    );
    await expect(selected).toHaveCount(0);
    // The elevation chart still shows the previous route. Selecting there draws nothing and
    // does not move the map.
    await page.evaluate(() => window.__brouterMap.setView(8.0, 50.5, 13));
    await page.waitForTimeout(1000);
    const mapPane = page.locator(".leaflet-map-pane");
    const position = await mapPane.getAttribute("style");
    await page.evaluate(() => {
      window.__brouterMap.setRouteSelection(2, 6, true);
      window.__brouterMap.setHoverMarker(9.3, 49.9, true);
    });
    await expect(selected).toHaveCount(0);
    await expect(page.locator('path[fill="#f59e0b"]')).toHaveCount(0);
    await page.waitForTimeout(500);
    expect(await mapPane.getAttribute("style")).toBe(position);

    await page.evaluate(() => window.__brouterMap.setRoutePreview(new Float64Array()));
    await expect(selected).toHaveCount(1);
  });
});
