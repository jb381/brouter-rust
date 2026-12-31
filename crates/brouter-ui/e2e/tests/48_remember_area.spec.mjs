import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage } from "./helpers.mjs";

const VIEW_KEY = "brouter_last_view";
const PROFILE_KEY = "brouter_last_profile";
const MUNICH = "#map=11/48.1370/11.5750";
const stored = (page, key) => page.evaluate((k) => localStorage.getItem(k), key);
const profileMenu = (page) => page.getByLabel("Routing Profile").first();
async function chooseProfile(page, name) {
  await openPlanner(page);
  await profileMenu(page).selectOption(name);
}

/** Opens an address in a new tab of the same browser. */
async function visit(context, hash = "") {
  const page = await context.newPage();
  const tracker = await setupPage(page);
  await openApp(page, hash);
  return { page, tracker };
}

test.describe("48 · Remember the last area and profile", () => {
  test("the plain address opens where the last visit ended, without its stops", async ({ context }) => {
    const first = await visit(context, TEST_ROUTE.hash);
    await chooseProfile(first.page, "gravel");
    await first.page.evaluate(() => window.__brouterMap.setView(11.575, 48.137, 11));
    await expect.poll(() => stored(first.page, VIEW_KEY)).toBe(MUNICH);

    const { page, tracker } = await visit(context);
    await expect(page).toHaveURL(/#map=11\/48\.1370\/11\.5750&profile=gravel$/);
    await expect(profileMenu(page)).toHaveValue("gravel");
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(0);

    // What the address says always wins.
    const linked = await visit(context, "#map=12/49.4500/11.0800&profile=fastbike");
    await expect(linked.page).toHaveURL(/#map=12\/49\.4500\/11\.0800&profile=fastbike$/);
    await expect(profileMenu(linked.page)).toHaveValue("fastbike");
    // Its profile was not chosen here, so it is not remembered.
    expect(await stored(linked.page, PROFILE_KEY)).toBe("gravel");

    // Stops without a view are still shown completely.
    const { a, b } = TEST_ROUTE;
    const stops = await visit(context, `#lonlats=${a.lon},${a.lat};${b.lon},${b.lat}`);
    await expect
      .poll(() =>
        stops.page.evaluate(([a, b]) => {
          const { north, south, east, west } = JSON.parse(window.__brouterMap.getBounds());
          return [a, b].every((p) => p.lat < north && p.lat > south && p.lon < east && p.lon > west);
        }, [a, b])
      )
      .toBe(true);
    for (const t of [first.tracker, tracker, linked.tracker, stops.tracker]) t.assertNoErrors();
  });

  test("your own location is not remembered", async ({ context }) => {
    await context.grantPermissions(["geolocation"]);
    await context.setGeolocation({ latitude: 51.1234, longitude: 7.4321, accuracy: 10 });
    await context.clock.install();
    const { page, tracker } = await visit(context, MUNICH);
    await expect.poll(() => stored(page, VIEW_KEY)).toBe(MUNICH);
    await page.getByRole("button", { name: "Show my location" }).click();
    await expect(page.locator(".location-fix")).toBeVisible();
    // Well past the wait before a save.
    await page.clock.runFor(5000);
    expect(await stored(page, VIEW_KEY)).toBe(MUNICH);
    tracker.assertNoErrors();
  });

  test("many quick map moves save once", async ({ context }) => {
    await context.clock.install();
    const { page, tracker } = await visit(context, MUNICH);
    await expect.poll(() => stored(page, VIEW_KEY)).toBe(MUNICH);
    // From here on time only passes when the test says so.
    await page.clock.pauseAt(Date.now() + 60_000);
    await page.evaluate((key) => {
      // The ids of Playwright's timers start at 1e12. WebAssembly keeps 32 bits of them,
      // so without smaller ids the app could not cancel a timer.
      const { setTimeout, clearTimeout } = window;
      window.setTimeout = (...args) => setTimeout(...args) - 1e12;
      window.clearTimeout = (id) => clearTimeout(id + 1e12);
      window.viewWrites = 0;
      const { setItem } = Storage.prototype;
      Storage.prototype.setItem = function (k, v) {
        if (k === key) window.viewWrites += 1;
        return setItem.call(this, k, v);
      };
    }, VIEW_KEY);
    for (let i = 1; i <= 5; i += 1) {
      await page.evaluate((lon) => window.__brouterMap.setView(lon, 48.137, 11), 11.575 + i / 10);
      await page.clock.runFor(16);
    }
    expect(await stored(page, VIEW_KEY)).toBe(MUNICH);
    await page.clock.runFor(5000);
    expect(await stored(page, VIEW_KEY)).toMatch(/^#map=11\/48\.137\d\/12\.07[45]\d$/);
    expect(await page.evaluate(() => window.viewWrites)).toBe(1);
    tracker.assertNoErrors();
  });

  test("the profile of a race leg is not remembered", async ({ context }) => {
    const { page, tracker } = await visit(context);
    await chooseProfile(page, "gravel");
    expect(await stored(page, PROFILE_KEY)).toBe("gravel");
    const { a, b, mid } = TEST_ROUTE;
    const segment = (name, points) => ({
      name: `${name}.gpx`,
      mimeType: "application/gpx+xml",
      buffer: Buffer.from(
        `<gpx><trk><name>${name}</name><trkseg>${points
          .map(({ lat, lon }) => `<trkpt lat="${lat}" lon="${lon}"><ele>100</ele></trkpt>`)
          .join("")}</trkseg></trk></gpx>`
      ),
    });
    await page
      .locator('input[type="file"][accept*=".rd5"][accept*=".gpx"]')
      .setInputFiles([segment("One", [a, mid]), segment("Two", [b, a])]);
    await page.locator(".free-leg-card").getByRole("button", { name: "Plan", exact: true }).click();
    await profileMenu(page).selectOption("fastbike");
    await expect(page).toHaveURL(/profile=fastbike/);
    expect(await stored(page, PROFILE_KEY)).toBe("gravel");
    tracker.assertNoErrors();
  });

  test("a removed profile, a broken view and blocked storage change nothing", async ({ context }) => {
    const start = /#map=13\/50\.1090\/8\.6820&profile=tretvieh$/;
    const { page, tracker } = await visit(context);
    await expect.poll(() => stored(page, VIEW_KEY)).toBe("#map=13/50.1090/8.6820");
    await page.evaluate(
      ([view, profile]) => {
        localStorage.setItem(view, "#map=12/999/abc");
        localStorage.setItem(profile, "trekking-2019");
      },
      [VIEW_KEY, PROFILE_KEY]
    );
    const broken = await visit(context);
    await expect(broken.page).toHaveURL(start);
    await expect(profileMenu(broken.page)).toHaveValue("tretvieh");

    // Still known to the app, but no longer offered by the server.
    await page.evaluate((key) => localStorage.setItem(key, "gravel"), PROFILE_KEY);
    await context.route("**/api/profiles", async (route) => {
      const response = await route.fetch();
      const json = (await response.json()).filter((p) => p.name !== "gravel");
      await route.fulfill({ response, json });
    });
    const removed = await visit(context);
    await expect(profileMenu(removed.page)).toHaveValue("tretvieh");
    await expect(removed.page).toHaveURL(start);
    await context.unroute("**/api/profiles");

    await context.addInitScript(() =>
      Object.defineProperty(window, "localStorage", {
        get() {
          throw new DOMException("blocked", "SecurityError");
        },
      })
    );
    const blocked = await visit(context);
    await expect(blocked.page).toHaveURL(start);
    await chooseProfile(blocked.page, "gravel");
    await expect(blocked.page).toHaveURL(/profile=gravel$/);
    for (const t of [tracker, broken.tracker, removed.tracker, blocked.tracker]) t.assertNoErrors();
  });
});
