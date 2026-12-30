import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  addWaypointByCoords,
  clickMapFraction,
  navTab,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const { a, b, mid, hash } = TEST_ROUTE;
const START = "Hauptbahnhof, Musterstadt";
const END = "Marktplatz 5, Musterstadt";
const MAP_VIEW = hash.split("&")[0];

const place = ({ lon, lat }, properties) => ({
  type: "Feature",
  geometry: { type: "Point", coordinates: [lon, lat] },
  properties: { city: "Musterstadt", ...properties },
});
const answer = (...features) => ({ json: { type: "FeatureCollection", features } });

const names = (page) => page.locator(".wpt-name");
const lonlats = (page) =>
  page.evaluate(() => (location.hash.match(/lonlats=([^&]*)/) || ["", ""])[1]);

/** Counts route calculations and answers place searches with two fixed places. */
async function setup(page) {
  const tracker = await setupPage(page);
  const calls = { routes: 0, reverse: [] };
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (url.pathname === "/brouter") calls.routes++;
    if (url.pathname === "/reverse") calls.reverse.push({ at: Date.now(), url });
  });
  await page.route("https://photon.komoot.io/api/*", (route) =>
    route.fulfill(
      new URL(route.request().url()).searchParams.get("q") === "station"
        ? answer(place(a, { name: "Hauptbahnhof" }))
        : answer(place(b, { street: "Marktplatz", housenumber: "5" }))
    )
  );
  return { tracker, calls };
}

async function searchStop(page, label, query) {
  await page.getByLabel(label).fill(query);
  await page.keyboard.press("Enter");
  await page.locator(".stop-search .search-result-main").first().click();
}

const gpxFile = (name, points) => ({
  name: `${name}.gpx`,
  mimeType: "application/gpx+xml",
  buffer: Buffer.from(
    `<gpx><trk><name>${name}</name><trkseg>${points
      .map(({ lat, lon }) => `<trkpt lat="${lat}" lon="${lon}"><ele>100</ele></trkpt>`)
      .join("")}</trkseg></trk></gpx>`
  ),
});
const importInput = (page) => page.locator(".map-wrap input[type=file]");

test.describe("23 · Stop names", () => {
  test("searched places keep their names when the plan changes", async ({ page }) => {
    const { tracker, calls } = await setup(page);
    await openApp(page);
    await openPlanner(page);
    await searchStop(page, "Choose a starting point", "station");
    await searchStop(page, "Choose a destination", "market");
    await waitForRouteSummary(page);
    await expect(names(page)).toHaveText([START, END]);
    // The coordinates stay in the tooltip.
    await expect(page.locator(".stops .mono")).toHaveCount(0);
    await expect(page.locator(".wpt-jump").first()).toHaveAttribute(
      "title",
      new RegExp(`^${START}\\n${a.lat.toFixed(5)}, ${a.lon.toFixed(5)}\\n`)
    );
    expect(calls.routes).toBe(1);

    await page.getByRole("button", { name: `Move stop A, ${START} down` }).click();
    await expect(names(page)).toHaveText([END, START]);
    await page.getByRole("button", { name: "Reverse", exact: true }).click();
    await expect(names(page)).toHaveText([START, END]);
    await page.getByRole("button", { name: `Remove stop B, ${END}` }).click();
    await expect(names(page)).toHaveText([START]);
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect(names(page)).toHaveText([START, END]);
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect(names(page)).toHaveText([END, START]);
    await page.getByTitle("Redo (Ctrl+Shift+Z)").click();
    await expect(names(page)).toHaveText([START, END]);

    const mode = page.locator(".wpt-direct-btn");
    await expect(mode).toHaveAttribute("title", /^Follows roads/);
    await mode.click();
    await expect(mode).toHaveAttribute("title", /^Straight line/);
    await expect(names(page)).toHaveText([START, END]);
    expect(calls.reverse).toHaveLength(0);
    tracker.assertNoErrors();
  });

  test.describe("phone", () => {
    test.use({ hasTouch: true, isMobile: true, viewport: { width: 320, height: 640 } });

    test("names stay readable on a small phone", async ({ page }) => {
      const { tracker } = await setup(page);
      await page.route("https://photon.komoot.io/api/*", (route) =>
        route.fulfill(
          new URL(route.request().url()).searchParams.get("q") === "station"
            ? answer(place(a, { name: "Frankfurt Hauptbahnhof", city: "Frankfurt am Main" }))
            : answer(
                place(b, { street: "Braubachstraße", housenumber: "4", city: "Frankfurt am Main" })
              )
        )
      );
      await openApp(page);
      const search = page.getByLabel("Search places or coordinates");
      // The middle row has both arrows and so the least room.
      for (const query of ["market", "station", "market"]) {
        await search.fill(query);
        await search.press("Enter");
        await page.getByTitle("Add as route waypoint").click();
      }
      await openPlanner(page);
      await expect(names(page)).toHaveCount(3);
      const rows = await page.locator(".stops .wpt-row").evaluateAll((list) =>
        list.map((row) => {
          const name = row.querySelector(".wpt-name");
          const range = document.createRange();
          // Everything before the town must be visible, with no word broken in two.
          const text = name.firstChild;
          const box = name.getBoundingClientRect();
          const words = text.data.split(",")[0].split(" ");
          let at = 0;
          const readable = words.every((word) => {
            range.setStart(text, text.data.indexOf(word, at));
            range.setEnd(text, (at = range.startOffset + word.length));
            const { height, bottom } = range.getBoundingClientRect();
            return height < 20 && bottom <= box.bottom + 1;
          });
          const targets = [...row.querySelectorAll("button")].map((button) => button.offsetWidth);
          return { readable, height: row.offsetHeight, target: Math.min(...targets) };
        })
      );
      expect(rows).toEqual(Array(3).fill({ readable: true, height: 50, target: 44 }));
      tracker.assertNoErrors();
    });
  });

  test("a race leg shows its named stop again after switching legs", async ({ page }) => {
    const { tracker, calls } = await setup(page);
    await openApp(page, MAP_VIEW);
    await importInput(page).setInputFiles([
      gpxFile("1", [b, a]),
      gpxFile("2", [mid, a]),
      gpxFile("3", [mid, b]),
    ]);
    const legs = page.locator(".free-leg-card");
    const plan = (idx) => legs.nth(idx).getByRole("button", { name: /^(Plan|Edit)$/ });
    await plan(0).click();
    await page.getByLabel("Search places or coordinates").fill("market");
    await page.keyboard.press("Enter");
    await page.getByRole("button", { name: "Add", exact: true }).click();
    await expect(names(page)).toHaveText([END]);
    await expect(page.locator(".leg-anchor-pill")).toHaveText(["P1 End", "P2 Start"]);
    await waitForRouteSummary(page);
    await plan(1).click();
    await expect(names(page)).toHaveCount(0);
    await waitForRouteSummary(page);
    const before = calls.routes;
    await plan(0).click();
    await expect(names(page)).toHaveText([END]);
    await waitForRouteSummary(page);
    expect(calls.routes).toBe(before);
    expect(calls.reverse).toHaveLength(0);
    tracker.assertNoErrors();
  });

  test("a stop set on the map is named without a new route or link", async ({ page }) => {
    const { tracker, calls } = await setup(page);
    const held = [];
    await page.route("https://photon.komoot.io/reverse*", (route) => held.push(route));
    await openApp(page, hash);
    await openPlanner(page);
    await waitForRouteSummary(page);

    await clickMapFraction(page, 0.3, 0.3);
    await expect.poll(() => held.length).toBe(1);
    await expect(page.locator(".stops .wpt-row")).toHaveCount(3);
    await waitForRouteSummary(page);
    await expect(names(page)).toHaveCount(0);
    const before = { routes: calls.routes, hash: await page.evaluate(() => location.hash) };

    const popup = page.getByRole("dialog", { name: /^Destination/ });
    await page.locator(".brouter-wpt-icon.wpt-end").click();
    await expect(popup).toHaveAccessibleName("Destination");

    // The answer must not take the focus away from the row it renames.
    const up = page.locator(".stops .wpt-row").nth(1).getByTitle("Move waypoint up");
    await up.focus();
    await held[0].fulfill(answer(place(b, { name: "<b>Café</b>" })));
    await expect(names(page)).toHaveText(["<b>Café</b>, Musterstadt"]);
    await expect(up).toBeFocused();
    await expect(popup).toHaveAccessibleName("Destination: <b>Café</b>, Musterstadt");
    await expect(popup.locator(".poi-popup-title")).toHaveText("Destination: <b>Café</b>, Musterstadt");
    await popup.getByRole("button", { name: "Close popup" }).click();
    await page.locator(".brouter-wpt-icon.wpt-end").hover();
    await expect(page.locator(".leaflet-tooltip")).toHaveText(
      "Destination: <b>Café</b>, Musterstadt (drag to move, right-click to remove)"
    );
    expect(await page.evaluate(() => location.hash)).toBe(before.hash);
    expect(calls.routes).toBe(before.routes);

    // Dragging the stop drops the old name. The answer for its first position comes too late.
    const pin = page.locator(".brouter-wpt-icon.wpt-end");
    const drag = async (dx, dy) => {
      const box = await pin.boundingBox();
      const [x, y] = [box.x + box.width / 2, box.y + box.height / 2];
      await page.mouse.move(x, y);
      await page.mouse.down();
      await page.mouse.move(x + dx, y + dy, { steps: 4 });
      await page.mouse.up();
    };
    await drag(60, 40);
    await expect(names(page)).toHaveCount(0);
    await expect.poll(() => held.length).toBe(2);
    await drag(60, 40);
    await held[1].fulfill(answer(place(b, { name: "Old place" })));
    await expect.poll(() => held.length).toBe(3);
    await expect(names(page)).toHaveCount(0);
    await held[2].fulfill(answer(place(b, { name: "New place" })));
    await expect(names(page)).toHaveText(["New place, Musterstadt"]);

    // One request per position, never two at a time and at least a second apart.
    expect(calls.reverse).toHaveLength(3);
    expect(calls.reverse[2].at - calls.reverse[1].at).toBeGreaterThanOrEqual(1000);
    expect([...calls.reverse[0].url.searchParams.keys()].sort()).toEqual([
      "lat",
      "limit",
      "lon",
      "radius",
    ]);
    tracker.assertNoErrors();
  });

  test("a stop removed again is never looked up, a failed lookup keeps coordinates", async ({
    page,
  }) => {
    const { tracker, calls } = await setup(page);
    await page.route("https://photon.komoot.io/reverse*", (route) =>
      route.fulfill({ contentType: "text/html", body: "<html>busy</html>" })
    );
    await openApp(page, MAP_VIEW);
    await openPlanner(page);
    await clickMapFraction(page, 0.4, 0.4);
    await clickMapFraction(page, 0.6, 0.6);
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect.poll(() => calls.reverse.length).toBe(1);
    await page.waitForTimeout(1500);
    expect(calls.reverse).toHaveLength(1);
    await expect(names(page)).toHaveCount(0);
    await expect(page.locator(".stops .mono")).toHaveText([/^[\d.]+, [\d.]+$/]);
    tracker.assertNoErrors();
  });

  test("a place added from Explore keeps its name", async ({ page }) => {
    const { tracker, calls } = await setup(page);
    await page.route("https://postpass.geofabrik.de/api/interpreter", (route) =>
      route.fulfill({
        json: {
          type: "FeatureCollection",
          features: [
            {
              type: "Feature",
              geometry: { type: "Point", coordinates: [mid.lon, mid.lat] },
              properties: {
                osm_id: 7,
                osm_type: "N",
                tags: { shop: "bicycle", name: "Radhaus" },
              },
            },
          ],
        },
      })
    );
    await openApp(page, hash);
    await openPlanner(page);
    await waitForRouteSummary(page);
    await navTab(page, /Explore/).click();
    await page.getByRole("button", { name: "Along route" }).click();
    await page.getByRole("button", { name: "+ Via" }).click();
    await navTab(page, /Plan/).click();
    await expect(names(page)).toHaveText(["Radhaus"]);
    expect(calls.reverse).toHaveLength(0);
    tracker.assertNoErrors();
  });

  test("links, imports, round trips and offline mode never ask for names", async ({ page }) => {
    const { tracker, calls } = await setup(page);
    await openApp(page, hash);
    await openPlanner(page);
    await waitForRouteSummary(page);
    await page.evaluate((next) => (location.hash = next), `${hash}&alternativeidx=1`);
    await waitForRouteSummary(page);

    await page.getByRole("button", { name: "Clear", exact: true }).click();
    await addWaypointByCoords(page, a.lat, a.lon);
    await page.getByRole("button", { name: "Create round trip" }).click();
    await page.locator(".roundtrip-popover button.primary").click();
    await expect.poll(async () => (await lonlats(page)).split(";").length).toBeGreaterThan(2);
    await waitForRouteSummary(page);

    await importInput(page).setInputFiles([gpxFile("one", [a, mid]), gpxFile("two", [b, a])]);
    await expect(page.locator(".free-leg-card")).toHaveCount(1);

    await navTab(page, /More/).click();
    await page.getByRole("button", { name: /^Offline (maps & data|routing)$/ }).click();
    await page.getByRole("button", { name: /^(Local \(WASM\)|On this device)$/ }).click();
    await clickMapFraction(page, 0.4, 0.4);
    await page.waitForTimeout(1200);
    expect(calls.reverse).toHaveLength(0);
    await expect(names(page)).toHaveCount(0);
    tracker.assertNoErrors();
  });
});
