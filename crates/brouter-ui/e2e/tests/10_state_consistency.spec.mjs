import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  navTab,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const { a, b, mid, hash } = TEST_ROUTE;
const ROUTE_CALL = /\/brouter\?/;

// Berlin is far from the default view, but no test tiles cover it.
const BERLIN = "13.400000,52.500000;13.500000,52.600000";
const holdRoutes = (page) => page.route(ROUTE_CALL, () => {});

const lonlats = (page) =>
  page.evaluate(() => (location.hash.match(/lonlats=([^&]*)/) || ["", ""])[1]);

function gpxFile(name, points) {
  const trkpts = points
    .map(({ lat, lon }) => `<trkpt lat="${lat}" lon="${lon}"><ele>100</ele></trkpt>`)
    .join("");
  return {
    name: `${name}.gpx`,
    mimeType: "application/gpx+xml",
    buffer: Buffer.from(
      `<gpx><trk><name>${name}</name><trkseg>${trkpts}</trkseg></trk></gpx>`
    ),
  };
}

const importInput = (page) => page.locator(".map-wrap input[type=file]");

test.describe("10 · State consistency & recovery", () => {
  test("leaving a free leg before its route arrives keeps it unrouted", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, hash);
    await waitForRouteSummary(page);

    let releaseRoutes;
    const held = new Promise((resolve) => {
      releaseRoutes = resolve;
    });
    await page.route(ROUTE_CALL, async (route) => {
      await held;
      await route.continue().catch(() => {});
    });
    await importInput(page).setInputFiles([
      gpxFile("one", [a, mid]),
      gpxFile("two", [b, mid]),
      gpxFile("three", [a, b]),
    ]);

    const legs = page.locator(".free-leg-card");
    await expect(legs).toHaveCount(2);
    const plan = (idx) => legs.nth(idx).getByRole("button", { name: "Plan", exact: true });
    await plan(0).click();
    await expect(page.locator(".map-loading-pill")).toBeVisible();
    await plan(1).click();
    await expect(legs.nth(1).getByRole("button", { name: "Done" })).toBeVisible();
    await legs.nth(1).getByRole("button", { name: "Done" }).click();
    await expect(page.locator(".race-progress-pill")).toContainText("0/2");

    releaseRoutes();
    await page.getByRole("button", { name: /Route all/ }).click();
    await expect(page.locator(".race-progress-pill")).toContainText("2/2");
    tracker.assertNoErrors();
  });

  test("a link pasted into an open planner replaces the plan and can be undone", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, hash);
    await waitForRouteSummary(page);
    const original = await lonlats(page);

    await holdRoutes(page);
    await page.evaluate((stops) => {
      location.hash = `#lonlats=${stops}&profile=gravel&alt=1`;
    }, BERLIN);
    await expect.poll(() => lonlats(page)).toBe(BERLIN);
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(2);
    // Without a map view, the map moves to the linked stops.
    await expect(page).toHaveURL(/map=\d+\/52\.5\d*\/13\.4\d*/);
    await expect(page).toHaveURL(/profile=gravel/);

    await page.getByRole("button", { name: "Undo" }).click();
    await expect.poll(() => lonlats(page)).toBe(original);

    // Fragments without planner state must neither clear the plan nor stay in the URL.
    await page.evaluate(() => {
      location.hash = "#unrelated";
    });
    await expect(page).not.toHaveURL(/unrelated/);
    expect(await lonlats(page)).toBe(original);
    tracker.assertNoErrors();
  });

  test("a first visit through a link without a map view shows its stops", async ({ page }) => {
    const tracker = await setupPage(page);
    await holdRoutes(page);
    await openApp(page, `#lonlats=${BERLIN}`);
    await expect(page).toHaveURL(/map=\d+\/52\.5\d*\/13\.4\d*/);
    await expect(page.locator(".brouter-wpt-icon").first()).toBeInViewport();
    tracker.assertNoErrors();
  });

  test("stops placed past the antimeridian get valid longitudes", async ({ page }) => {
    await setupPage(page);
    await page.route(ROUTE_CALL, (route) => route.abort());
    await openApp(page, "#map=5/50.0000/179.5000");
    const box = await page.locator("#brouter-map").boundingBox();
    await page.mouse.click(box.x + box.width * 0.8, box.y + box.height * 0.5);
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(1);
    const lon = Number((await lonlats(page)).split(",")[0]);
    expect(lon).toBeGreaterThan(-180);
    expect(lon).toBeLessThan(-140);
  });

  test("files can be dropped anywhere without leaving the planner", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page);
    await openPlanner(page);
    const dispatch = (selector, type, related) =>
      page.evaluate(
        ([sel, eventType, rel]) => {
          const dataTransfer = new DataTransfer();
          dataTransfer.items.add(
            new File(
              [
                '<gpx><trk><name>dropped</name><trkseg><trkpt lat="50" lon="8.72"/><trkpt lat="50.001" lon="8.721"/></trkseg></trk></gpx>',
              ],
              "dropped.gpx"
            )
          );
          const event = new DragEvent(eventType, {
            bubbles: true,
            cancelable: true,
            dataTransfer,
            relatedTarget: rel ? document.querySelector(rel) : null,
          });
          document.querySelector(sel).dispatchEvent(event);
          return event.defaultPrevented;
        },
        [selector, type, related]
      );
    const overlay = page.locator(".gpx-drop-overlay");

    expect(await dispatch("#planner", "dragover")).toBe(true);
    await expect(overlay).toBeVisible();
    await dispatch("#brouter-map", "dragleave", ".map-search");
    await expect(overlay).toBeVisible();
    await dispatch("#brouter-map", "dragleave", null);
    await expect(overlay).toHaveCount(0);

    expect(await dispatch("#planner", "drop")).toBe(true);
    await expect(page.locator(".gpx-ref-pill")).toContainText("dropped");
    tracker.assertNoErrors();
  });

  test("an unreachable server is explained and can be retried", async ({ page }) => {
    await setupPage(page);
    await openApp(page, hash);
    await waitForRouteSummary(page);
    await openPlanner(page);
    const toast = page.locator(".map-error-toast");
    const reverse = page.getByRole("button", { name: "Reverse" });

    await page.route(ROUTE_CALL, (route) =>
      route.fulfill({
        status: 503,
        contentType: "text/html",
        body: "<!doctype html><h1>Service Unavailable</h1>",
      })
    );
    await reverse.click();
    await expect(toast).toContainText("temporarily unavailable");
    await expect(toast).not.toContainText("<");

    await page.unroute(ROUTE_CALL);
    await page.route(ROUTE_CALL, (route) => route.abort());
    // Reversing again would show the route from before; ask for one that was never loaded.
    await page.getByRole("button", { name: "Alt 1" }).click();
    await expect(toast).toContainText("Could not reach the server");
    // The toast is visible next to the planner, so the message is not repeated there.
    await expect(page.locator(".error-banner")).toBeHidden();

    await page.unroute(ROUTE_CALL);
    await toast.getByRole("button", { name: "Retry" }).click();
    await waitForRouteSummary(page);
    await expect(toast).toHaveCount(0);
  });

  test("the profile editor never applies an empty profile and manages focus", async ({ page }) => {
    await setupPage(page);
    await openApp(page);
    await openPlanner(page);
    await navTab(page, "More").click();
    await page.getByRole("button", { name: "Advanced profile" }).click();
    await page.route("**/api/profiles/*", (route) => route.abort());
    const edit = page.getByRole("button", { name: "Edit .brf" });
    await edit.click();

    const dialog = page.getByRole("dialog", { name: "Profile editor" });
    await expect(dialog).toContainText("Load error");
    await expect(dialog.getByRole("button", { name: "Compile and apply" })).toBeDisabled();
    await expect(dialog.getByLabel("Profile source")).toBeFocused();

    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
    await expect(edit).toBeFocused();
  });

  test.describe("in a daylight-saving time zone", () => {
    test.use({ timezoneId: "Europe/Berlin" });

    test("departures use the offset of the chosen day", async ({ page }) => {
      const tracker = await setupPage(page);
      await openApp(page, hash);
      await waitForRouteSummary(page);
      await openPlanner(page);
      await navTab(page, "Explore").click();
      await page.getByRole("button", { name: /Weather/ }).first().click();
      const departure = page.getByLabel("Departure time");
      const sun = page.locator(".daylight-sun");
      // One of these always lies on the other side of a clock change.
      for (const [when, sunset] of [
        ["2027-07-01T12:00", /– 21:[34]\d/],
        ["2027-01-10T12:00", /– 16:[45]\d/],
      ]) {
        await departure.fill(when);
        await departure.blur();
        await expect(departure).toHaveValue(when);
        await expect(sun).toHaveText(sunset);
      }
      tracker.assertNoErrors();
    });
  });

  test("the chosen base map is remembered", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page);
    const pick = page.getByRole("radio", { name: "CyclOSM" });
    await page.locator(".leaflet-control-layers").hover();
    await pick.check();
    await page.reload();
    await page.waitForFunction(() => document.querySelector(".leaflet-container"));
    await page.locator(".leaflet-control-layers").hover();
    await expect(pick).toBeChecked();
    tracker.assertNoErrors();
  });
});
