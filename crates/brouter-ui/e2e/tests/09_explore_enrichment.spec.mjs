import { readFile } from "node:fs/promises";
import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  clickMapFraction,
  navTab,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const SAMPLE_PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
  "base64"
);

const MOCK_POIS = [
  {
    type: "node",
    id: 1001,
    lat: TEST_ROUTE.mid.lat + 0.0004,
    lon: TEST_ROUTE.mid.lon + 0.0004,
    tags: {
      name: "Radhaus Mitte",
      shop: "bicycle",
      opening_hours: "Mo-Sa 09:00-18:00",
      "service:bicycle:pump": "yes",
      website: "https://radhaus.example.org",
    },
  },
  {
    type: "way",
    id: 2002,
    center: { lat: TEST_ROUTE.mid.lat - 0.0003, lon: TEST_ROUTE.mid.lon - 0.0002 },
    tags: { name: "Rewe City", shop: "supermarket" },
  },
  {
    type: "node",
    id: 3003,
    lat: TEST_ROUTE.b.lat,
    lon: TEST_ROUTE.b.lon,
    tags: { amenity: "drinking_water", fee: "no" },
  },
];

function buildHourly(times, tempC, precipProb, precipMm, windKmh, windDir) {
  return {
    time: times,
    temperature_2m: times.map(() => tempC),
    precipitation_probability: times.map(() => precipProb),
    precipitation: times.map(() => precipMm),
    weather_code: times.map(() => 2),
    wind_speed_10m: times.map(() => windKmh),
    wind_direction_10m: times.map(() => windDir),
  };
}

async function openExploreOnTestRoute(page) {
  await openApp(page, TEST_ROUTE.hash);
  await openPlanner(page);
  await waitForRouteSummary(page);
  await navTab(page, "Explore").click();
}

test.use({ timezoneId: "Europe/Berlin" });

test.describe("09 · Explore Enrichment (OSM POIs, Weather, Photos & Overlays)", () => {
  test("discovers OSM POIs, pins to GPX export, adds via-point, loads weather & photos, and exposes overlays", async ({
    page,
  }) => {
    const tracker = await setupPage(page);

    // Deterministic Postpass GeoJSON mock returning Bike shop, Supermarket & Drinking water near TEST_ROUTE
    let postpassCalls = 0;
    let postpassBody = "";
    await page.route("https://postpass.geofabrik.de/api/interpreter", async (route) => {
      postpassCalls++;
      postpassBody = route.request().postData() || "";
      const features = MOCK_POIS.map((el) => ({
        type: "Feature",
        geometry: {
          type: "Point",
          coordinates: [el.lon ?? el.center.lon, el.lat ?? el.center.lat],
        },
        properties: {
          osm_id: el.id,
          osm_type: el.type === "way" ? "W" : "N",
          tags: el.tags,
        },
      }));
      await route.fulfill({ json: { type: "FeatureCollection", features } });
    });

    // Deterministic Open-Meteo Forecast mock (handles multi-location array)
    await page.route(/https:\/\/api\.open-meteo\.com\/v1\/forecast.*/, async (route) => {
      const url = new URL(route.request().url());
      const lats = (url.searchParams.get("latitude") || "").split(",").filter(Boolean);
      const baseHour = Math.floor(Date.now() / 3_600_000) * 3600;
      const times = Array.from({ length: 12 }, (_, i) => baseHour + i * 3600);
      const payload = lats.map((_, idx) => ({
        hourly: buildHourly(times, 17 + idx, 15 + idx * 5, 0.1, 14, 180),
      }));
      await route.fulfill({ json: lats.length === 1 ? payload[0] : payload });
    });

    // Deterministic Wikimedia Commons + Panoramax mocks
    await page.route(/https:\/\/commons\.wikimedia\.org\/w\/api\.php.*/, (route) =>
      route.fulfill({
        json: {
          query: {
            pages: {
              555: {
                pageid: 555,
                title: "File:Scenic_Bridge_View.jpg",
                coordinates: [{ lat: TEST_ROUTE.mid.lat, lon: TEST_ROUTE.mid.lon }],
                imageinfo: [
                  {
                    url: "https://mock-photos.example/wm-full.png",
                    thumburl: "https://mock-photos.example/wm-thumb.png",
                    descriptionurl: "https://commons.wikimedia.org/wiki/File:Scenic_Bridge_View.jpg",
                    extmetadata: {
                      Artist: { value: "OSM Photographer" },
                      LicenseShortName: { value: "CC BY-SA 4.0" },
                    },
                  },
                ],
              },
            },
          },
        },
      })
    );

    let releasePhotos;
    const photoGate = new Promise((resolve) => { releasePhotos = resolve; });
    await page.route(/https:\/\/api\.panoramax\.xyz\/api\/search.*/, async (route) => {
      await photoGate;
      await route.fulfill({
        json: {
          type: "FeatureCollection",
          features: [
            {
              id: "px-sample-01",
              geometry: { type: "Point", coordinates: [TEST_ROUTE.mid.lon, TEST_ROUTE.mid.lat] },
              properties: { datetime: "2026-06-10T10:15:00Z", "geovisio:producer": "Cycling Mapper" },
              assets: {
                thumb: { href: "https://mock-photos.example/px-thumb.png" },
                sd: { href: "https://mock-photos.example/px-full.png" },
              },
            },
          ],
        },
      });
    });

    await page.route("https://mock-photos.example/*", (route) =>
      route.fulfill({ status: 200, contentType: "image/png", body: SAMPLE_PNG })
    );

    await openApp(page, TEST_ROUTE.hash);

    // 1) Verify Satellite basemap & Waymarked Trails overlays are registered in Leaflet layer control
    await page.locator(".leaflet-control-layers").hover();
    const layersText = await page.locator(".leaflet-control-layers-list").textContent();
    for (const label of ["Satellite", "Waymarked Cycling", "Waymarked Hiking", "Waymarked MTB", "OSM Points of Interest"]) {
      expect(layersText).toContain(label);
    }

    // 2) Open Planner & verify route computed, then switch to Explore tab
    await openPlanner(page);
    await waitForRouteSummary(page);

    const nav = page.getByRole("navigation", { name: "Planner" });
    await navTab(page, "Explore").click();
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText("Explore");

    const sections = page.getByRole("group", { name: "Explore" });
    await sections.getByText("Weather").click();
    // Offline daylight card renders immediately without external API calls
    await expect(page.locator(".daylight-card")).toBeVisible();
    await expect(page.locator(".daylight-card")).toContainText("ETA");

    await sections.getByText("Places").click();
    // 3) Search OSM POIs along route
    await page.getByRole("button", { name: "Along route" }).click();
    await expect(page.locator(".poi-item")).toHaveCount(3);
    await expect(page.getByRole("radio", { name: "500 m", exact: true })).toBeChecked();
    expect(decodeURIComponent(postpassBody)).toContain("ST_DWithin");
    expect(decodeURIComponent(postpassBody)).toContain(", 580)");
    await expect(page.locator(".brouter-poi-icon")).toHaveCount(3);

    // A narrower search can reuse a complete result, as can restoring the selection.
    const water = page.getByRole("group", { name: "POI categories" })
      .getByRole("button", { name: /Drinking water/ });
    await water.click();
    await page.getByRole("button", { name: "Along route" }).click();
    await expect(page.locator(".poi-item")).toHaveCount(2);
    await water.click();
    await page.getByRole("button", { name: "Along route" }).click();
    await expect(page.locator(".poi-item")).toHaveCount(3);
    expect(postpassCalls).toBe(1);

    // Pin Radhaus Mitte -> included in Pinned card and GPX export URL (&pois=...)
    const radhausRow = page.locator(".poi-item").filter({ hasText: "Radhaus Mitte" });
    await radhausRow.getByRole("button", { name: "Pin", exact: true }).click();
    await expect(page.locator(".pinned-pois-box")).toContainText("Pinned for GPX (1)");
    await expect(page.locator(".pinned-pois-box")).toContainText("Radhaus Mitte");

    await nav.getByRole("button", { name: "More" }).click();
    const gpxHref = await page.locator('.download-grid a[download="route.gpx"]').getAttribute("href");
    expect(gpxHref).toContain("&pois=");
    expect(gpxHref).toContain("Radhaus%20Mitte");
    const gpx = await (await page.request.get(gpxHref)).text();
    expect(gpx).toContain("<name>Radhaus Mitte</name>");
    expect(gpx.match(/<wpt /g)).toHaveLength(1);

    // Direct download positions reminders on the course without opening another app.
    const direct = page.getByRole("button", { name: "GPX with pins on route" });
    await expect(direct).toBeEnabled();
    await expect(direct).toHaveAccessibleDescription(/1 pin on the track/);
    const turns = page.getByRole("checkbox", { name: /Include turn instructions/ });
    await turns.check();
    const withTurnsHref = await page.locator('.download-grid a[download="route.gpx"]').getAttribute("href");
    expect(withTurnsHref).toContain("timode=3");
    const withTurns = await (await page.request.get(withTurnsHref)).text();
    expect(withTurns).toContain("<name>Radhaus Mitte</name>");
    expect(withTurns.match(/<wpt /g).length).toBeGreaterThan(1);
    expect(withTurns.split("<trk>")[1]).toEqual(gpx.split("<trk>")[1]);
    const [pinnedFile] = await Promise.all([page.waitForEvent("download"), direct.click()]);
    expect(pinnedFile.suggestedFilename()).toBe("route-with-pins.gpx");
    expect(page.context().pages()).toHaveLength(1);
    await expect(turns).toBeChecked();
    const projected = await readFile(await pinnedFile.path(), "utf8");
    expect(projected).toContain(`Original location: ${MOCK_POIS[0].lat.toFixed(6)}, ${MOCK_POIS[0].lon.toFixed(6)}`);
    expect(projected.match(/<trkpt /g)).toHaveLength(gpx.match(/<trkpt /g).length);

    // Every app uses the displayed route, even with turn cues enabled and no router available.
    const blockRouter = route => route.abort("blockedbyclient");
    await page.route("**/brouter?**", blockRouter);
    for (const [service, host] of [
      ["Garmin Connect", "connect.garmin.com"],
      ["komoot", "www.komoot.com"],
      ["Strava", "www.strava.com"],
    ]) {
      const pattern = `https://${host}/**`;
      const handler = route => route.fulfill({ body: "Import" });
      await page.context().route(pattern, handler);
      try {
        const [download, tab] = await Promise.all([
          page.waitForEvent("download"),
          page.waitForEvent("popup"),
          page.getByRole("link", { name: new RegExp(service) }).click(),
        ]);
        await tab.close();
        const course = await readFile(await download.path(), "utf8");
        expect(course).toContain("<name>Radhaus Mitte</name>");
        expect(course.match(/<wpt /g)).toHaveLength(1);
        expect(course.split("<trk>")[1]).toEqual(projected.split("<trk>")[1]);
        if (service === "Garmin Connect") {
          expect(course).toBe(projected);
        } else {
          expect(course).toContain(`<wpt lat="${MOCK_POIS[0].lat.toFixed(6)}" lon="${MOCK_POIS[0].lon.toFixed(6)}">`);
        }
      } finally {
        await page.context().unroute(pattern, handler);
      }
    }
    await page.unroute("**/brouter?**", blockRouter);
    await turns.uncheck();
    await expect(page.locator('.download-grid a[download="route.gpx"]')).toHaveAttribute("href", gpxHref);

    await nav.getByRole("button", { name: "Explore" }).click();
    // Insert Rewe City as a via-point -> route waypoint count rises from 2 to 3
    const reweRow = page.locator(".poi-item").filter({ hasText: "Rewe City" });
    await reweRow.getByRole("button", { name: "+ Via" }).click();
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(3);
    await expect(page.locator(".poi-item")).toHaveCount(0);
    await expect(page.locator(".pinned-pois-box")).toContainText("Radhaus Mitte");

    await sections.getByText("Weather").click();
    // 4) Fetch Open-Meteo route forecast & wind analysis
    await page.getByRole("button", { name: "Check forecast" }).click();
    await expect(page.locator(".weather-report-wrap")).toBeVisible();
    await expect(page.locator(".weather-cp-row")).toHaveCount(2);
    await expect(page.locator(".ele-weather-badge")).toBeVisible();
    await expect(page.locator(".brouter-weather-icon")).toHaveCount(2);

    // The weather layer must leave both waypoint centers draggable.
    for (const selector of [".wpt-start", ".wpt-end"]) {
      await page.locator(selector).click({ trial: true, position: { x: 16, y: 16 } });
    }
    await navTab(page, "Plan").click();
    await page.getByTitle("Reverse route").click();
    await waitForRouteSummary(page);
    await expect(page.locator(".brouter-weather-icon, .ele-weather-badge")).toHaveCount(0);
    await navTab(page, "Explore").click();
    await expect(page.locator(".weather-report-wrap")).toHaveCount(0);

    await nav.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Photos & street preview" }).click();
    // 5) Fetch Wikimedia Commons & Panoramax photos, inspect lightbox & map pick mode
    await page.getByRole("button", { name: "Wikimedia", exact: true }).click();
    await expect(page.locator(".photo-card")).toHaveCount(1);
    await expect(page.locator(".photo-card")).toContainText("Scenic Bridge View");
    await expect(page.locator(".brouter-photo-icon")).toHaveCount(1);

    await page.getByRole("button", { name: "Panoramax", exact: true }).click();
    // Open the previous gallery while its replacement is still loading.
    await page.locator(".photo-card").first().click();
    await expect(page.locator(".photo-lightbox-card")).toBeVisible();
    releasePhotos();
    await expect(page.locator(".photo-lightbox-card")).toHaveCount(0);
    await expect(page.locator(".workspace")).toHaveJSProperty("inert", false);
    await expect(page.locator(".photo-card")).toHaveCount(1);
    await expect(page.locator(".photo-card")).toContainText("Panoramax");

    // Open & close photo lightbox modal
    await page.locator(".photo-card").first().click();
    await expect(page.locator(".photo-lightbox-card")).toBeVisible();
    await expect(page.locator(".photo-lightbox-card")).toContainText("Cycling Mapper");
    await page.keyboard.press("Escape");
    await expect(page.locator(".photo-lightbox-card")).toHaveCount(0);

    // Pick-on-map street photo mode
    await page.getByRole("button", { name: "Pick on map" }).click();
    await expect(page.locator(".nogo-floating-pill")).toContainText("Panoramax");
    await clickMapFraction(page, 0.65, 0.5);
    await expect(page.locator(".photo-lightbox-card")).toBeVisible();
    await page.getByRole("button", { name: "Close photo preview" }).click();
    await expect(page.locator(".photo-lightbox-card")).toHaveCount(0);
    await page.getByRole("button", { name: "Done", exact: true }).click();

    tracker.assertNoErrors();
  });

  test("keeps the radius in sync and falls back across Postpass and Overpass mirrors", async ({ page }) => {
    const tracker = await setupPage(page);
    const postpassQueries = [];
    const overpassQueries = [];
    let unavailable = false;
    await page.route("https://postpass.geofabrik.de/api/interpreter", (route) => {
      postpassQueries.push(new URLSearchParams(route.request().postData()).get("data"));
      return route.fulfill({ contentType: "text/html", body: "<html>Postpass unavailable</html>" });
    });
    await page.route("https://ovp.dresel.systems/api/interpreter", (route) => {
      overpassQueries.push(new URLSearchParams(route.request().postData()).get("data"));
      return route.fulfill({ json: unavailable ? { remark: "timeout", elements: [] } : {
        elements: [
          { type: "node", id: 1, ...TEST_ROUTE.mid, tags: { man_made: "water_tap" } },
          { type: "node", id: 2, ...TEST_ROUTE.b, tags: { amenity: "drinking_water", name: "Finish" } },
          { type: "node", id: 3, lat: TEST_ROUTE.a.lat + 0.01, lon: TEST_ROUTE.a.lon, tags: { amenity: "drinking_water" } },
        ],
      } });
    });
    await page.route("https://overpass.private.coffee/api/interpreter", (route) =>
      route.fulfill({ contentType: "text/html", body: "<html>Server error</html>" })
    );
    await openExploreOnTestRoute(page);
    const radius = page.getByRole("group", { name: "Distance from route" });
    const narrowRadius = radius.getByRole("radio", { name: "100 m", exact: true });
    await expect(radius.getByRole("radio", { name: "500 m", exact: true })).toBeChecked();
    await narrowRadius.check();
    await navTab(page, "Plan").click();
    await navTab(page, "Explore").click();
    await expect(narrowRadius).toBeChecked();
    await page.getByRole("button", { name: "Along route" }).click();
    await expect(page.locator(".poi-item")).toHaveCount(1);
    await expect(page.locator(".poi-item")).toContainText("Finish");
    expect(postpassQueries[0]).toContain(", 120)");
    expect(overpassQueries[0]).toContain("out tags center qt 300;");
    expect(overpassQueries[0]).not.toContain("around:");
    unavailable = true;
    await page.getByRole("button", { name: "This area" }).click();
    await expect(page.locator(".explore-notice-err")).toContainText("retry later");
    await expect(page.locator(".explore-notice-err")).not.toContainText("JSON");

    // An outage must not cache an empty map. A retry can recover, and an
    // area search must not reuse the previous corridor's distance filter.
    unavailable = false;
    await page.getByRole("button", { name: "This area" }).click();
    await expect(page.locator(".poi-item")).toHaveCount(2);
    await expect(page.locator(".explore-notice-err")).toHaveCount(0);
    expect(postpassQueries).toHaveLength(3);
    expect(postpassQueries[2]).toContain("ST_MakeEnvelope");
    expect(postpassQueries[2]).not.toContain("ST_DWithin");
    tracker.assertNoErrors();
  });

  test("reports area search progress and accepts a valid empty result", async ({ page }) => {
    const tracker = await setupPage(page);
    let releasePrimary, releaseRegional;
    const primary = new Promise((resolve) => { releasePrimary = resolve; });
    const regional = new Promise((resolve) => { releaseRegional = resolve; });
    await page.route("https://postpass.geofabrik.de/api/interpreter", async (route) => {
      await primary;
      await route.fulfill({ json: { type: "FeatureCollection", features: [{}] } });
    });
    await page.route("https://ovp.dresel.systems/api/interpreter", async (route) => {
      await regional;
      await route.fulfill({ json: { remark: "timeout", elements: [] } });
    });
    await page.route("https://overpass.private.coffee/api/interpreter", (route) =>
      route.fulfill({ json: { elements: [] } })
    );
    await openExploreOnTestRoute(page);
    const area = page.getByRole("button", { name: "This area" });
    const status = page.locator(".explore-notice[role=status]");
    await area.click();
    await expect(status).toContainText("Searching for places in this map view");
    await expect(page.getByRole("button", { name: "Along route" })).toBeDisabled();
    releasePrimary();
    await expect(status).toContainText("Trying another OpenStreetMap server");
    releaseRegional();
    await expect(status).toContainText("No matching places in this map view");
    await expect(area).toBeEnabled();
    tracker.assertNoErrors();
  });

  test("rejects stale forecasts and warns for departures before sunrise", async ({ page }) => {
    const tracker = await setupPage(page);
    await page.clock.setFixedTime(new Date("2026-12-17T01:00:00Z"));
    await page.setViewportSize({ width: 320, height: 640 });
    await openExploreOnTestRoute(page);
    await page.getByRole("group", { name: "Explore" }).getByRole("button", { name: "Weather" }).click();
    const departure = page.getByLabel("Departure time");
    const button = page.getByRole("button", { name: "Check forecast" });
    const setTime = async (value) => {
      await departure.fill(value);
      await departure.blur();
    };
    expect((await departure.boundingBox()).width).toBeGreaterThan(210);
    const start = await page.evaluate(() => new Date("2026-12-17T03:00").getTime() / 1000);
    let releaseWeather;
    let requests = 0;
    const weatherGate = new Promise((resolve) => { releaseWeather = resolve; });
    await page.route("https://api.open-meteo.com/**", async (route) => {
      requests += 1;
      if (requests === 2) await weatherGate;
      const hourly = buildHourly([start], 2, 0, 0, 10, 45);
      await route.fulfill({ json: [{ hourly }, { hourly }] });
    });
    await setTime("2026-12-17T03:00");
    await expect(page.locator(".daylight-warn")).toContainText("before sunrise");
    await button.click();
    await expect(page.locator(".weather-report-wrap")).toBeVisible();
    await setTime("2026-12-17T03:15");
    await expect(page.locator(".weather-report-wrap")).toHaveCount(0);
    const request = page.waitForRequest("https://api.open-meteo.com/**");
    await button.click();
    await request;
    await setTime("2027-01-17T12:00");
    await expect(button).toBeEnabled();
    const finished = page.waitForResponse("https://api.open-meteo.com/**");
    releaseWeather();
    await (await finished).finished();
    await button.click();
    await expect(page.locator(".explore-notice-err")).toContainText("7-day forecast");
    expect(requests).toBe(2);
    await expect(page.locator(".weather-report-wrap, .brouter-weather-icon")).toHaveCount(0);
    tracker.assertNoErrors();
  });
});
