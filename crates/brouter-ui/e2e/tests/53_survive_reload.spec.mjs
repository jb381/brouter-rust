import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  downloadFrom,
  navTab,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const { a, b, mid, hash } = TEST_ROUTE;
const NAMES = ["Hauptbahnhof, Musterstadt", "Marktplatz 5, Musterstadt"];

const place = ({ lon, lat }, properties) => ({
  type: "Feature",
  geometry: { type: "Point", coordinates: [lon, lat] },
  properties,
});
const collection = (...features) => ({ json: { type: "FeatureCollection", features } });

const names = (page) => page.locator(".wpt-name");
const pins = (page) => page.locator(".pinned-poi-name");

/** Answers the public services locally and records every leave warning. */
async function setup(page) {
  const tracker = await setupPage(page);
  const warnings = [];
  page.on("dialog", (dialog) => {
    warnings.push(dialog.type());
    return dialog.accept();
  });
  await page.route("https://photon.komoot.io/api/*", (route) => {
    const start = new URL(route.request().url()).searchParams.get("q") === "station";
    return route.fulfill(
      start
        ? collection(place(a, { name: "Hauptbahnhof", city: "Musterstadt" }))
        : collection(place(b, { street: "Marktplatz", housenumber: "5", city: "Musterstadt" }))
    );
  });
  await page.route("https://postpass.geofabrik.de/**", (route) =>
    route.fulfill(
      collection(
        place(mid, { osm_id: 7, osm_type: "N", tags: { shop: "bicycle", name: "Radhaus" } })
      )
    )
  );
  return { tracker, warnings };
}

/** Plans between two searched places and pins one place on the way. */
async function planWithPin(page) {
  await openPlanner(page);
  for (const [label, query] of [
    ["Choose a starting point", "station"],
    ["Choose a destination", "market"],
  ]) {
    await page.getByLabel(label).fill(query);
    await page.keyboard.press("Enter");
    await page.locator(".stop-search .search-result-main").first().click();
  }
  await waitForRouteSummary(page);
  await expect(names(page)).toHaveText(NAMES);
  await navTab(page, "Explore").click();
  await page.getByRole("button", { name: "Along route" }).click();
  await page.getByRole("button", { name: "Pin", exact: true }).click();
  await expect(pins(page)).toHaveText(["Radhaus"]);
}

async function importTracks(page) {
  await page.locator(".map-wrap input[type=file]").setInputFiles(
    [a, mid, b].map(({ lat, lon }, i) => ({
      name: `${i + 1}.gpx`,
      mimeType: "application/gpx+xml",
      buffer: Buffer.from(
        `<gpx><trk><name>Section ${i + 1}</name><trkseg>
          <trkpt lat="${lat}" lon="${lon}"><ele>100</ele></trkpt>
          <trkpt lat="${lat}" lon="${lon + 0.0001}"><ele>120</ele></trkpt>
        </trkseg></trk></gpx>`
      ),
    }))
  );
  await expect(page.locator(".parcours-card")).toHaveCount(3);
}

/** Whether the page asks before it is left, without leaving it. */
const asksBeforeLeaving = (page) =>
  page.evaluate(() => !window.dispatchEvent(new Event("beforeunload", { cancelable: true })));

test.describe("53 · A reload keeps the plan", () => {
  test("stop names and pinned places come back, without a warning", async ({ page, context }) => {
    const { tracker, warnings } = await setup(page);
    await openApp(page);
    await planWithPin(page);

    await page.reload();
    await openPlanner(page);
    await waitForRouteSummary(page);
    await expect(names(page)).toHaveText(NAMES);
    await navTab(page, "Explore").click();
    await expect(pins(page)).toHaveText(["Radhaus"]);
    expect(warnings).toEqual([]);

    // The link in another tab carries neither, while this one still has both.
    const other = await context.newPage();
    const otherTracker = await setupPage(other);
    await openApp(other, new URL(page.url()).hash);
    await openPlanner(other);
    await waitForRouteSummary(other);
    await expect(other.locator(".stops .wpt-row")).toHaveCount(2);
    await expect(names(other)).toHaveCount(0);
    await navTab(other, "Explore").click();
    await expect(other.getByRole("button", { name: "Along route" })).toBeEnabled();
    await expect(pins(other)).toHaveCount(0);
    await expect(pins(page)).toHaveText(["Radhaus"]);
    otherTracker.assertNoErrors();

    // A place taken off the list stays off.
    await page.getByTitle("Remove pinned POI").click();
    await page.reload();
    await openPlanner(page);
    await navTab(page, "Explore").click();
    await expect(page.getByRole("button", { name: "Along route" })).toBeEnabled();
    await expect(pins(page)).toHaveCount(0);
    tracker.assertNoErrors();
  });

  test("only real changes are written", async ({ page }) => {
    const { tracker } = await setup(page);
    await page.addInitScript(() => {
      window.writes = [];
      const setItem = Storage.prototype.setItem;
      Storage.prototype.setItem = function (key, value) {
        if (this === sessionStorage) window.writes.push(key);
        return setItem.call(this, key, value);
      };
    });
    await openApp(page);
    const writes = () => page.evaluate(() => window.writes);
    expect(await writes()).toEqual([]);
    await planWithPin(page);
    expect(await writes()).toEqual([
      "brouter_stop_names_v1",
      "brouter_stop_names_v1",
      "brouter_pinned_places_v1",
    ]);
    await navTab(page, "Plan").click();
    await page.getByTitle("Reverse route").click();
    await waitForRouteSummary(page);
    expect(await writes()).toHaveLength(3);
    await page.reload();
    await openPlanner(page);
    await waitForRouteSummary(page);
    expect(await writes()).toEqual([]);
    tracker.assertNoErrors();
  });

  for (const [state, breakStorage] of [
    ["blocked", () => {
      Object.defineProperty(window, "sessionStorage", {
        get() {
          window.storageFailed = true;
          throw new DOMException("The operation is insecure.", "SecurityError");
        },
      });
    }],
    ["full", () => {
      Storage.prototype.setItem = function () {
        if (this === sessionStorage) window.storageFailed = true;
        throw new DOMException("Quota exceeded.", "QuotaExceededError");
      };
    }],
  ]) {
    test(`${state} storage changes nothing else`, async ({ page }) => {
      const { tracker } = await setup(page);
      await page.addInitScript(breakStorage);
      await openApp(page);
      await planWithPin(page);
      expect(await page.evaluate(() => window.storageFailed)).toBe(true);
      await page.reload();
      await openPlanner(page);
      await waitForRouteSummary(page);
      await expect(page.locator(".stops .wpt-row")).toHaveCount(2);
      await expect(names(page)).toHaveCount(0);
      tracker.assertNoErrors();
    });
  }

  test("unreadable saved names and pins are ignored and replaced", async ({ page }) => {
    const { tracker } = await setup(page);
    await page.addInitScript(() => {
      if (sessionStorage.length) return;
      sessionStorage.setItem("brouter_stop_names_v1", '[[["x"');
      sessionStorage.setItem("brouter_pinned_places_v1", '[{"id":1}]');
    });
    await openApp(page);
    await planWithPin(page);
    await page.reload();
    await openPlanner(page);
    await expect(names(page)).toHaveText(NAMES);
    await navTab(page, "Explore").click();
    await expect(pins(page)).toHaveText(["Radhaus"]);
    tracker.assertNoErrors();
  });

  test("only a plan with imported tracks asks before it is left", async ({ page }) => {
    const { tracker } = await setup(page);
    // A listener alone can keep a page out of the back/forward cache.
    await page.addInitScript(() => {
      window.leaveListeners = 0;
      for (const [method, change] of [["addEventListener", 1], ["removeEventListener", -1]]) {
        const original = window[method];
        window[method] = function (type, ...rest) {
          if (type === "beforeunload") window.leaveListeners += change;
          return original.call(this, type, ...rest);
        };
      }
    });
    const listeners = () => page.evaluate(() => window.leaveListeners);
    await openApp(page, hash);
    await waitForRouteSummary(page);
    expect(await listeners()).toBe(0);

    await importTracks(page);
    expect(await listeners()).toBe(1);
    expect(await asksBeforeLeaving(page)).toBe(true);

    // Removing the last track takes the warning away, undo brings it back.
    await page.getByTitle("Remove all parcours segments and planned free legs").click();
    await expect(page.locator(".parcours-card")).toHaveCount(0);
    expect(await listeners()).toBe(0);
    expect(await asksBeforeLeaving(page)).toBe(false);
    await page.getByRole("button", { name: "Undo", exact: true }).first().click();
    await expect(page.locator(".parcours-card")).toHaveCount(3);
    expect(await listeners()).toBe(1);
    tracker.assertNoErrors();
  });

  test("downloads, other apps and new addresses never ask, a reload does", async ({
    page,
    context,
  }) => {
    const { tracker, warnings } = await setup(page);
    await context.route(/^https:\/\/(?!photon|postpass)[^/]*(garmin|strava|komoot)/, (route) =>
      route.fulfill({ contentType: "text/html", body: "ok" })
    );
    await openApp(page, hash);
    await waitForRouteSummary(page);
    await importTracks(page);
    await navTab(page, "Export").click();
    await downloadFrom(page, "Download GPX");
    const apps = page.locator(".app-export");
    await expect(apps).toHaveCount(3);
    for (let i = 0; i < (await apps.count()); i++) {
      const [tab] = await Promise.all([
        page.waitForEvent("popup"),
        page.waitForEvent("download"),
        apps.nth(i).click(),
      ]);
      await tab.close();
    }
    await page.evaluate((next) => (location.hash = next), `${hash}&alternativeidx=1`);
    await waitForRouteSummary(page);
    expect(warnings).toEqual([]);
    await page.reload();
    expect(warnings).toEqual(["beforeunload"]);
    tracker.assertNoErrors();
  });
});
