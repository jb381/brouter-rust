import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  navTab,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const NOTE = "Route changed. Search again to find places on new sections.";
const OLD_FORECAST = "Route changed. This forecast is for the previous route.";
const { a, b } = TEST_ROUTE;

const FOUNTAINS = [0.2, 0.4, 0.6, 0.8].map((t, i) => ({
  type: "Feature",
  geometry: {
    type: "Point",
    coordinates: [a.lon + (b.lon - a.lon) * t, a.lat + (b.lat - a.lat) * t],
  },
  properties: {
    osm_id: 700 + i,
    osm_type: "N",
    tags: { amenity: "drinking_water", name: `Fountain ${i + 1}` },
  },
}));

/** Answers the public services locally and counts every request to them. */
async function openExplore(page) {
  const requests = { places: 0, weather: 0 };
  const tracker = await setupPage(page);
  await page.route(/ovp\.dresel\.systems|overpass\.private\.coffee/, (route) => {
    requests.places += 1;
    return route.fulfill({ json: { remark: "timeout", elements: [] } });
  });
  await page.route("https://postpass.geofabrik.de/**", (route) => {
    requests.places += 1;
    return route.fulfill({ json: { type: "FeatureCollection", features: FOUNTAINS } });
  });
  await page.route("https://api.open-meteo.com/**", (route) => {
    requests.weather += 1;
    const count = new URL(route.request().url()).searchParams.get("latitude").split(",").length;
    const start = Math.floor(Date.now() / 3_600_000) * 3600;
    const time = Array.from({ length: 12 }, (_, i) => start + i * 3600);
    const all = (value) => time.map(() => value);
    const hourly = {
      time,
      temperature_2m: all(17),
      precipitation_probability: all(10),
      precipitation: all(0),
      weather_code: all(2),
      wind_speed_10m: all(20),
      wind_direction_10m: all(100),
    };
    return route.fulfill({ json: Array.from({ length: count }, () => ({ hourly })) });
  });
  await openApp(page, TEST_ROUTE.hash);
  await openPlanner(page);
  await waitForRouteSummary(page);
  await navTab(page, "Explore").click();
  return { requests, tracker };
}

const rows = (page) => page.locator(".poi-item");
const notice = (page, text) => page.locator(".explore-notice").filter({ hasText: text });

async function reverseRoute(page) {
  await navTab(page, "Plan").click();
  const answer = page.waitForResponse(/\/brouter\?/);
  await page.getByTitle("Reverse route").click();
  await answer;
  await waitForRouteSummary(page);
  await navTab(page, "Explore").click();
}

test.describe("33 · Places and weather survive route changes", () => {
  test("adds three water stops from one search, with true distances", async ({ page }) => {
    const { requests, tracker } = await openExplore(page);
    await page.getByRole("button", { name: "Along route" }).click();
    await expect(rows(page)).toHaveCount(4);
    await expect(notice(page, NOTE)).toHaveCount(0);

    for (const [i, name] of ["Fountain 1", "Fountain 2", "Fountain 3"].entries()) {
      const via = rows(page).filter({ hasText: name }).getByRole("button", { name: "+ Via" });
      await via.focus();
      await page.keyboard.press("Enter");
      await expect(page.locator(".brouter-wpt-icon")).toHaveCount(3 + i);
      await expect(page.getByRole("button", { name: "Along route" })).toBeEnabled();
      await expect(rows(page)).toHaveCount(4);
      // The row is updated in place, so keyboard users do not start again at the top.
      await expect(via).toBeFocused();
    }
    await expect(notice(page, NOTE)).toBeVisible();
    expect(requests).toEqual({ places: 1, weather: 0 });

    // The distances worked out here equal those of a fresh search for the new route.
    const local = await rows(page).allInnerTexts();
    await notice(page, NOTE).getByRole("button", { name: "Search again" }).click();
    await expect(notice(page, "Found 4 places within 500 m of the route.")).toBeVisible();
    await expect(notice(page, NOTE)).toHaveCount(0);
    expect(requests).toEqual({ places: 2, weather: 0 });
    expect(await rows(page).allInnerTexts()).toEqual(local);
    tracker.assertNoErrors();
  });

  test("shows no note after an undo to the same route and clears with the route", async ({ page }) => {
    const { requests, tracker } = await openExplore(page);
    await page.getByRole("button", { name: "Along route" }).click();
    await expect(rows(page)).toHaveCount(4);
    const before = await rows(page).allInnerTexts();
    await rows(page).first().getByRole("button", { name: "Pin", exact: true }).click();

    await reverseRoute(page);
    await expect(notice(page, NOTE)).toBeVisible();
    await expect(rows(page).first()).toContainText("Fountain 4");
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect(notice(page, NOTE)).toHaveCount(0);
    await expect(rows(page).first()).toContainText("Fountain 1");
    expect((await rows(page).allInnerTexts()).map((row) => row.replace("Pinned", "Pin"))).toEqual(before);

    await navTab(page, "Plan").click();
    await page.locator(".clear-stops").click();
    await navTab(page, "Explore").click();
    await expect(rows(page)).toHaveCount(0);
    await expect(notice(page, NOTE)).toHaveCount(0);
    await expect(page.locator(".pinned-pois-box")).toContainText("Fountain 1");
    expect(requests).toEqual({ places: 1, weather: 0 });
    tracker.assertNoErrors();
  });

  test("a race leg that fails while more legs follow keeps its places", async ({ page }) => {
    const { requests } = await openExplore(page);
    await page.locator('input[type="file"][accept*=".rd5"][accept*=".gpx"]').setInputFiles(
      [a, b, a].map(({ lat, lon }, i) => ({
        name: `${i + 1}.gpx`,
        mimeType: "application/gpx+xml",
        buffer: Buffer.from(`<gpx><trk><trkseg><trkpt lat="${lat}" lon="${lon}"/>
          <trkpt lat="${lat}" lon="${lon + 0.0001}"/></trkseg></trk></gpx>`),
      }))
    );
    await page.locator(".free-leg-card").first().getByRole("button", { name: "Plan", exact: true }).click();
    await waitForRouteSummary(page);
    await navTab(page, "Explore").click();
    await page.getByRole("button", { name: "Along route" }).click();
    await expect(rows(page)).toHaveCount(4);

    await navTab(page, "More").click();
    await page.getByRole("button", { name: "Parcours & race" }).click();
    await page.getByRole("button", { name: "Route all legs" }).click();
    await expect(page.getByRole("button", { name: "Re-route all" })).toBeEnabled({ timeout: 20_000 });

    let legs = 0;
    let release;
    const second = new Promise((resolve) => (release = resolve));
    await page.route(/\/brouter\?/, async (route) => {
      legs += 1;
      if (legs === 2) await second;
      await route.fulfill({ status: 503, body: "" });
    });
    await page.getByRole("button", { name: "Re-route all" }).click();
    // The open leg has failed and the next one is still running.
    await expect.poll(() => legs).toBe(2);
    await page.waitForTimeout(200);
    release();
    await navTab(page, "Explore").click();
    await expect(rows(page)).toHaveCount(4);
    expect(requests).toEqual({ places: 1, weather: 0 });
  });

  test("marks an old forecast and hides its wind until it is refreshed", async ({ page }) => {
    const { requests, tracker } = await openExplore(page);
    await page.getByRole("group", { name: "Explore" }).getByRole("button", { name: "Weather" }).click();
    await page.getByRole("button", { name: "Check forecast" }).click();
    const report = page.locator(".weather-report-wrap");
    const onMap = page.locator(".brouter-weather-icon");
    const badge = page.locator(".ele-weather-badge");
    await expect(report).toBeVisible();
    await expect(onMap).toHaveCount(2);
    await expect(badge).toBeVisible();
    await expect(notice(page, OLD_FORECAST)).toHaveCount(0);
    const wind = await badge.innerText();

    await reverseRoute(page);
    await expect(notice(page, OLD_FORECAST)).toBeVisible();
    await expect(report).toBeVisible();
    await expect(onMap).toHaveCount(0);
    await expect(badge).toHaveCount(0);
    expect(requests).toEqual({ places: 0, weather: 1 });

    await notice(page, OLD_FORECAST).getByRole("button", { name: "Refresh" }).click();
    await expect(notice(page, OLD_FORECAST)).toHaveCount(0);
    await expect(onMap).toHaveCount(2);
    // Same wind, opposite riding direction.
    await expect(badge).not.toHaveText(wind);
    expect(requests).toEqual({ places: 0, weather: 2 });
    tracker.assertNoErrors();
  });

  test("keeps places of a map area without a note and measures them again", async ({ page }) => {
    const { requests, tracker } = await openExplore(page);
    await page.getByRole("button", { name: "This area" }).click();
    await expect(rows(page)).toHaveCount(4);
    await expect(rows(page).first()).toContainText("Fountain 1");
    await page.locator(".brouter-poi-icon").nth(1).click();
    const popupKm = page.locator(".poi-popup-km");
    const before = await popupKm.innerText();
    await reverseRoute(page);
    await expect(rows(page).first()).toContainText("Fountain 4");
    await expect(rows(page)).toHaveCount(4);
    // An open popup stays open and shows the new distance too.
    await expect(popupKm).toBeVisible();
    await expect(popupKm).not.toHaveText(before);
    expect(await rows(page).filter({ hasText: "Fountain 2" }).innerText()).toContain(await popupKm.innerText());
    await expect(notice(page, NOTE)).toHaveCount(0);
    await expect(notice(page, "Found 4 places in this map view.")).toBeVisible();
    expect(requests).toEqual({ places: 1, weather: 0 });
    tracker.assertNoErrors();
  });

  test("repeats a failed search and fits a small phone", async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 640 });
    const { requests, tracker } = await openExplore(page);
    let down = true;
    await page.route("https://postpass.geofabrik.de/**", (route) =>
      down ? route.fulfill({ contentType: "text/html", body: "down" }) : route.fallback()
    );
    await page.getByRole("button", { name: "Along route" }).click();
    const again = page.getByRole("button", { name: "Try again" });
    await expect(again).toBeVisible();
    down = false;
    requests.places = 0;
    await again.click();
    await expect(rows(page)).toHaveCount(4);
    await expect(again).toHaveCount(0);
    expect(requests.places).toBe(1);

    await rows(page).first().getByRole("button", { name: "+ Via" }).click();
    const search = page.getByRole("button", { name: "Search again" });
    await expect(search).toBeVisible();
    const box = await search.boundingBox();
    expect(box.height).toBeGreaterThanOrEqual(44);
    expect(box.width).toBeGreaterThanOrEqual(44);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    tracker.assertNoErrors();
  });
});
