import { readFile } from "node:fs/promises";
import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  navTab,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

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

test.describe("09 · Explore Enrichment (OSM POIs, Weather & Overlays)", () => {
  test("discovers OSM POIs, pins to GPX export, adds via-point, loads weather, and exposes overlays", async ({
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
    const picker = page.getByRole("button", { name: /stop types/ });
    await expect(picker).toHaveText("4 stop types");
    await picker.press("Enter");
    const options = page.getByRole("group", { name: "Stop types" });
    await expect(options.getByRole("checkbox")).toHaveCount(7);
    const water = options.getByRole("checkbox", { name: /Drinking water/ });
    await expect(water).toBeChecked();
    await water.press("Space");
    await expect(picker).toHaveText("3 stop types");
    await water.press("Escape");
    await expect(picker).toBeFocused();
    await expect(options).toBeHidden();
    await page.getByRole("button", { name: "Along route" }).click();
    await expect(page.locator(".poi-item")).toHaveCount(2);
    await picker.click();
    await water.check();
    await page.getByRole("button", { name: "Along route" }).click();
    await expect(options).toBeHidden();
    await expect(page.locator(".poi-item")).toHaveCount(3);
    expect(postpassCalls).toBe(1);

    // Pin Radhaus Mitte -> included in Pinned card and GPX export URL (&pois=...)
    const radhausRow = page.locator(".poi-item").filter({ hasText: "Radhaus Mitte" });
    const originalRow = await radhausRow.elementHandle();
    await radhausRow.getByRole("button", { name: "Pin", exact: true }).click();
    await expect(radhausRow.getByRole("button", { name: "Pinned", exact: true })).toBeVisible();
    expect(await originalRow.evaluate((row) => row.isConnected)).toBe(true);
    await expect(page.locator(".pinned-pois-box")).toContainText("Pinned for GPX (1)");
    await expect(page.locator(".pinned-pois-box")).toContainText("Radhaus Mitte");

    await nav.getByRole("button", { name: "More" }).click();
    const gpxLink = page.getByRole("link", { name: "GPX", exact: true });
    const stem = (await gpxLink.getAttribute("download")).slice(0, -4);
    const gpxHref = await gpxLink.getAttribute("href");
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
    const withTurnsHref = await gpxLink.getAttribute("href");
    expect(withTurnsHref).toContain("timode=3");
    await expect(gpxLink).toHaveAttribute("download", `${stem}-turns.gpx`);
    const [turnFile] = await Promise.all([page.waitForEvent("download"), gpxLink.click()]);
    expect(turnFile.suggestedFilename()).toBe(`${stem}-turns.gpx`);
    const withTurns = await readFile(await turnFile.path(), "utf8");
    expect(withTurns).toContain("<name>Radhaus Mitte</name>");
    expect(withTurns.match(/<wpt /g).length).toBeGreaterThan(1);
    expect(withTurns.split("<trk>")[1]).toEqual(gpx.split("<trk>")[1]);
    const [pinnedFile] = await Promise.all([page.waitForEvent("download"), direct.click()]);
    expect(pinnedFile.suggestedFilename()).toBe(`${stem}-pins.gpx`);
    expect(page.context().pages()).toHaveLength(1);
    await expect(turns).toBeChecked();
    const projected = await readFile(await pinnedFile.path(), "utf8");
    expect(projected).toContain(`Original location: ${MOCK_POIS[0].lat.toFixed(6)}, ${MOCK_POIS[0].lon.toFixed(6)}`);
    expect(projected.match(/<trkpt /g)).toHaveLength(gpx.match(/<trkpt /g).length);

    // Every app uses the displayed route, even with turn cues enabled and no router available.
    const blockRouter = route => route.abort("blockedbyclient");
    await page.route("**/brouter?**", blockRouter);
    for (const [service, host, suffix] of [
      ["Garmin Connect", "connect.garmin.com", "garmin"],
      ["komoot", "www.komoot.com", "komoot"],
      ["Strava", "www.strava.com", "strava"],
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
        expect(download.suggestedFilename()).toBe(`${stem}-${suffix}.gpx`);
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
    await expect(gpxLink).toHaveAttribute("href", gpxHref);

    await nav.getByRole("button", { name: "Explore" }).click();
    // Insert Rewe City as a via-point -> route waypoint count rises from 2 to 3
    const reweRow = page.locator(".poi-item").filter({ hasText: "Rewe City" });
    await reweRow.getByRole("button", { name: "+ Via" }).click();
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(3);
    await expect(page.locator(".poi-item")).toHaveCount(3);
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
    await expect(page.locator(".weather-report-wrap")).toBeVisible();
    await expect(page.getByText("This forecast is for the previous route.")).toBeVisible();

    await nav.getByRole("button", { name: "More" }).click();
    await expect(page.getByRole("button", { name: /Photos/i })).toHaveCount(0);
    expect(layersText).not.toContain("Route Photos");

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

  test("summarizes stop choices and requires a selection for area search", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page);
    await openPlanner(page);
    await navTab(page, "Explore").click();
    const picker = page.getByRole("button", { name: "4 stop types" });
    await expect(picker).toHaveAccessibleDescription(/Drinking water/);
    await picker.click();
    const options = page.getByRole("group", { name: "Stop types" });
    for (const option of await options.getByRole("checkbox").all()) {
      await option.uncheck();
    }
    const search = page.getByRole("button", { name: "Search this area" });
    await expect(search).toBeDisabled();
    await expect(page.getByRole("button", { name: "Choose stop types" })).toBeVisible();
    await options.getByText("Cafés & food").click();
    await page.getByRole("button", { name: "Cafés & food" }).click();
    await expect(options).toBeHidden();
    await expect(search).toBeEnabled();
    tracker.assertNoErrors();
  });

  test("paginates places and refreshes details for an existing OSM ID", async ({ page }) => {
    const tracker = await setupPage(page);
    await page.route("https://postpass.geofabrik.de/api/interpreter", (route) => {
      const query = new URLSearchParams(route.request().postData()).get("data");
      const areaSearch = !query.includes("ST_DWithin");
      const features = Array.from({ length: 55 }, (_, i) => ({
        type: "Feature",
        geometry: { type: "Point", coordinates: [MOCK_POIS[0].lon, MOCK_POIS[0].lat] },
        properties: {
          osm_type: "N",
          osm_id: 4000 + i,
          tags: { shop: "bicycle", name: areaSearch ? `Updated shop ${i + 1}` : `Shop ${i + 1}` },
        },
      }));
      return route.fulfill({ json: { type: "FeatureCollection", features } });
    });

    await openExploreOnTestRoute(page);
    await page.getByRole("button", { name: "Along route", exact: true }).click();
    const rows = page.locator(".poi-item");
    await expect(rows).toHaveCount(50);
    await expect(rows.first()).not.toContainText("Updated shop");
    const first = await rows.first().elementHandle();
    await page.getByRole("button", { name: "Show more (+5)", exact: true }).click();
    await expect(rows).toHaveCount(55);
    expect(await first.evaluate((row) => row.isConnected)).toBe(true);

    await page.getByRole("button", { name: "This area", exact: true }).click();
    await expect(rows).toHaveCount(50);
    await expect(rows.first()).toContainText("Updated shop");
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

  test("syncs Squadrats across the map, route bar, cache and Explore", async ({ page }) => {
    const tracker = await setupPage(page);
    const uid = "fixture-rider";
    await page.route(`https://mainframe-api.squadrats.com/anonymous/squadrants/${uid}`, route =>
      route.fulfill({
        headers: { "access-control-allow-origin": "*" },
        json: { timestamp: 1234, raw: { 14: ["8500-5500"], 17: ["68000-44000"] }, locked: [] },
      })
    );
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    await page.getByRole("button", { name: "Tools", exact: true }).click();
    await page.getByRole("button", { name: "Squadrats overlay" }).click();
    const popover = page.locator(".squadrats-popover");
    const field = popover.getByLabel("Squadrats link or UID");
    await expect(field).toHaveAccessibleDescription(/My achievements.*UID.*\/u\/.*\/map\//);
    await field.fill(`https://squadrats.com/map/${uid}`);
    await field.press("Enter");
    const toggle = popover.getByRole("switch", { name: "Show on map" });
    await expect(toggle).toBeChecked();
    const canvas = page.locator(".leaflet-squadrats-pane canvas").first();
    await expect(canvas).toBeVisible();
    expect(await page.evaluate(async id => {
      const entry = await window.__brouterMap.loadSquadratsCache(id);
      return [entry.timestamp, ...entry.z14, ...entry.z17];
    }, uid)).toEqual([1234, 8500, 5500, 68000, 44000]);

    const layers = page.locator(".leaflet-control-layers");
    await layers.hover();
    await layers.getByRole("checkbox", { name: "Squadrats" }).uncheck();
    await expect(toggle).not.toBeChecked();
    await expect(canvas).toHaveCount(0);
    await toggle.check();
    await expect(canvas).toBeVisible();
    await popover.getByRole("button", { name: "Both" }).click();
    await page.keyboard.press("Escape");
    await expect(popover).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Tools", exact: true })).toBeFocused();
    await page.setViewportSize({ width: 360, height: 740 });
    const badge = page.locator(".ele-squadrats-badge");
    await expect(badge).toContainText(/\+\d+ · \+\d+/);
    await badge.click();
    await expect(page.locator(".sq-impact")).toContainText("Squadratinhos");
    await expect(page.locator(".sq-modes [aria-pressed=true]")).toHaveText("Both");
    await expect(page.locator(".sq-layers [role=switch]")).toHaveCount(5);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);

    // Failed switch to an empty/invalid UID must not clobber the active account or saved UID
    await page.route("https://mainframe-api.squadrats.com/anonymous/squadrants/missing-rider", route =>
      route.fulfill({ headers: { "access-control-allow-origin": "*" }, json: { raw: {} } })
    );
    await page.locator(".sq-panel details summary").click();
    const switchField = page.locator(".sq-panel details").getByLabel("Squadrats link or UID");
    await expect(switchField).toHaveAccessibleDescription(/My achievements/);
    await switchField.fill("missing-rider");
    await switchField.press("Enter");
    const switchError = page.locator(".sq-panel details").getByRole("alert");
    await expect(switchError).toContainText("No visited tiles");
    await expect(switchError).toBeInViewport({ ratio: 1 });
    await expect(switchField).toBeInViewport({ ratio: 1 });
    expect(await page.evaluate(() => JSON.parse(localStorage.getItem("brouter_squadrats_prefs_v1")).uid)).toBe(uid);

    await page.getByRole("button", { name: "Disconnect" }).click();
    await expect(badge).toHaveCount(0);
    await expect.poll(() => page.evaluate(id => window.__brouterMap.loadSquadratsCache(id), uid)).toBeNull();

    // Reconnect from Explore with the whole My achievements link, no manual UID extraction.
    const panel = page.locator(".sq-panel");
    await expect(panel.getByRole("link", { name: "squadrats.com" })).toHaveAttribute("href", "https://squadrats.com/");
    const link = panel.getByLabel("Squadrats link or UID");
    await expect(link).toHaveAccessibleDescription(/My achievements/);
    await link.fill(`https://squadrats.com/u/${uid}`);
    await panel.getByRole("button", { name: "Sync", exact: true }).click();
    await expect(panel.getByRole("switch", { name: "Show on map" })).toBeChecked();
    await expect(panel.locator(".sq-trophies")).toBeVisible();
    tracker.assertNoErrors();
  });

  test("paints dense Squadrats grids linearly with union coverage", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    const result = await page.evaluate(async () => {
      const cx = 8587, cy = 5547, side = Math.ceil(Math.sqrt(50_000));
      const x0 = cx - Math.floor(side / 2), y0 = cy - Math.floor(side / 2);
      const z14 = new Uint32Array(side * side * 2);
      let k = 0;
      for (let i = 0; i < side; i++) {
        for (let j = 0; j < side; j++) {
          z14[k++] = x0 + i;
          z14[k++] = y0 + j;
        }
      }
      const empty = new Uint32Array(0);
      const meta = JSON.stringify({ z14_uber: null, z17_uber: null, z17_locked: false });
      const map = window.__brouterMap;
      const options = {
        visible: false,
        grid_mode: "auto",
        opacity: 0.5,
        show_grid: false,
        show_yard: false,
        show_uber: false,
        show_targets: false,
        show_route_new: false,
      };
      map.setSquadratsData(z14, empty, empty, empty, empty, empty, meta);
      map.setSquadratsOptions(JSON.stringify(options));
      map.setView(8.682, 50.109, 5);
      const raf = () => new Promise((resolve) => requestAnimationFrame(resolve));
      await raf();
      await raf();
      const start = performance.now();
      map.setSquadratsOptions(JSON.stringify({ ...options, visible: true }));
      await raf();
      await raf();
      const paintMs = performance.now() - start;
      let maxAlpha = 0;
      for (const canvas of document.querySelectorAll(".leaflet-squadrats-pane canvas")) {
        const ctx = canvas.getContext("2d");
        const data = ctx.getImageData(0, 0, canvas.width, canvas.height).data;
        for (let i = 3; i < data.length; i += 4) {
          if (data[i] > maxAlpha) maxAlpha = data[i];
        }
      }
      return { paintMs, maxAlpha };
    });
    // 50k cells at z5 must paint in one frame, and overlapping subpixel rects
    // must union to opacity 0.5 instead of accumulating per cell.
    expect(result.paintMs).toBeLessThan(1500);
    expect(result.maxAlpha).toBeGreaterThan(120);
    expect(result.maxAlpha).toBeLessThan(136);
    tracker.assertNoErrors();
  });

  test("draws Squadrats as one area with a stronger Yard, an outline and green route tiles", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    const seen = await page.evaluate(async () => {
      const [cx, cy] = [8587, 5547];
      const block = [-1, 0, 1].flatMap(dx => [-1, 0, 1].flatMap(dy => [cx + dx, cy + dy]));
      const empty = new Uint32Array(0);
      const meta = JSON.stringify({ z14_uber: null, z17_uber: null, z17_locked: false });
      const map = window.__brouterMap;
      map.setSquadratsData(new Uint32Array(block), empty, new Uint32Array([cx, cy]), empty, empty, empty, meta);
      map.setSquadratsRouteNew(new Uint32Array([cx + 3, cy]), empty);
      map.setSquadratsOptions(JSON.stringify({
        visible: true, grid_mode: "z14", opacity: 0.4, show_grid: false, show_yard: true,
        show_uber: false, show_targets: false, show_route_new: true,
      }));
      // At zoom 11 a Squadrat is 32 px wide. The middle of the block is in the middle of the map.
      const n = Math.PI * (1 - (2 * (cy + 0.5)) / 2 ** 14);
      map.setView(((cx + 0.5) / 2 ** 14) * 360 - 180, (Math.atan(Math.sinh(n)) * 180) / Math.PI, 11);
      const raf = () => new Promise(resolve => requestAnimationFrame(resolve));
      for (let i = 0; i < 4; i++) await raf();
      const box = document.querySelector("#brouter-map").getBoundingClientRect();
      const canvases = [...document.querySelectorAll(".leaflet-squadrats-pane canvas")];
      // The strongest color of both canvas layers, `dx` and `dy` px from the middle.
      const at = (dx, dy) => {
        const [x, y] = [box.x + box.width / 2 + dx, box.y + box.height / 2 + dy];
        const colors = canvases.flatMap(canvas => {
          const r = canvas.getBoundingClientRect();
          if (x < r.left || x >= r.right || y < r.top || y >= r.bottom) return [];
          const scale = canvas.width / r.width;
          return [[...canvas.getContext("2d").getImageData((x - r.left) * scale, (y - r.top) * scale, 1, 1).data]];
        });
        return colors.sort((a, b) => b[3] - a[3])[0];
      };
      const line = (from, to, point) => Array.from({ length: to - from + 1 }, (_, i) => point(from + i));
      return {
        yard: at(0, 4),
        visited: at(32, 4),
        betweenVisited: line(8, 24, dy => at(32, dy)),
        border: line(40, 56, dx => at(dx, 4)),
        outside: at(64, 4),
        route: at(96, 4),
      };
    });
    const [, , , visited] = seen.visited;
    expect(seen.visited[0]).toBeGreaterThan(seen.visited[2] + 150); // orange
    expect(seen.yard[3]).toBeGreaterThan(visited + 30);
    expect(new Set(seen.betweenVisited.map(String)).size).toBe(1);
    expect(Math.max(...seen.border.map(([, , , alpha]) => alpha))).toBeGreaterThan(visited + 30);
    expect(seen.outside[3]).toBe(0);
    expect(seen.route[1]).toBeGreaterThan(seen.route[0] + 150); // green
    tracker.assertNoErrors();
  });
});
