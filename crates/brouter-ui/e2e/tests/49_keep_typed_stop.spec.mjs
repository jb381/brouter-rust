import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  clickMapFraction,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const { a, b, mid, hash } = TEST_ROUTE;
const MAP_VIEW = hash.split("&")[0];

async function setup(page) {
  const tracker = await setupPage(page);
  await page.route("https://photon.komoot.io/api/*", (route) =>
    route.fulfill({
      json: {
        type: "FeatureCollection",
        features: [
          {
            type: "Feature",
            geometry: { type: "Point", coordinates: [mid.lon, mid.lat] },
            properties: { name: "Marktplatz" },
          },
        ],
      },
    })
  );
  return tracker;
}

const rows = (page) => page.locator(".stops .wpt-row");
const result = (page) => page.locator(".stop-search .search-result-main");

async function search(field) {
  await field.fill("market");
  await field.press("Enter");
}

test.describe("49 · Keep a typed stop", () => {
  test("typed text, results and focus stay when the plan changes", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, hash);
    await openPlanner(page);
    await waitForRouteSummary(page);
    const add = page.getByLabel("Add a stop");
    await search(add);
    await expect(result(page)).toBeVisible();

    await rows(page).first().getByRole("button", { name: "Route", exact: true }).click();
    await expect(rows(page).first().getByRole("button", { name: "Direct" })).toBeVisible();
    await expect(add).toHaveValue("market");
    await expect(result(page)).toBeVisible();

    const pin = await page.locator(".brouter-wpt-icon").last().boundingBox();
    const url = page.url();
    await page.mouse.move(pin.x + pin.width / 2, pin.y + pin.height / 2);
    await page.mouse.down();
    await page.mouse.move(pin.x + 60, pin.y + 60, { steps: 5 });
    await page.mouse.up();
    await expect.poll(() => page.url()).not.toBe(url);
    await expect(add).toHaveValue("market");
    await expect(result(page)).toBeVisible();

    // Also with the keyboard already on a result.
    await result(page).focus();
    await page.keyboard.press("Control+z");
    await expect.poll(() => page.url()).toBe(url);
    await expect(result(page)).toBeFocused();

    // A link pasted into the address bar changes the stops while the field has the focus.
    await add.focus();
    await page.evaluate((link) => (location.hash = link), hash.replace("&profile", `;${b.lon},${a.lat}&profile`));
    await expect(rows(page)).toHaveCount(3);
    await expect(add).toHaveValue("market");
    await expect(add).toBeFocused();

    await result(page).click();
    await expect(rows(page)).toHaveCount(4);
    await expect(rows(page).last()).toContainText("Marktplatz");
    await expect(add).toHaveValue("");
    await expect(add).toBeFocused();
    await expect(result(page)).toHaveCount(0);

    // The same field takes the next stops with the keyboard alone.
    for (const [count, keys] of [
      [5, ["Enter"]],
      [6, ["ArrowDown", "Enter"]],
    ]) {
      await page.keyboard.type("market");
      await page.keyboard.press("Enter");
      await expect(result(page)).toBeVisible();
      for (const key of keys) await page.keyboard.press(key);
      await expect(rows(page)).toHaveCount(count);
      await expect(add).toHaveValue("");
      await expect(add).toBeFocused();
    }
    tracker.assertNoErrors();
  });

  test("the field follows the number of stops and keeps its text", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, MAP_VIEW);
    await openPlanner(page);
    const start = page.getByLabel("Choose a starting point");
    const end = page.getByLabel("Choose a destination");
    const add = page.getByLabel("Add a stop");
    await clickMapFraction(page, 0.6, 0.4);
    await expect(start).toHaveCount(0);
    await search(end);
    await expect(result(page)).toBeVisible();

    // A click on the map would only close the results.
    await page.evaluate((link) => (location.hash = link), hash);
    await expect(rows(page)).toHaveCount(2);
    await expect(end).toHaveCount(0);
    await expect(add).toHaveValue("market");
    await expect(page.locator(".stop-add .search-leading-icon")).toBeVisible();
    await expect(page.locator(".stop-search .wpt-dot")).toHaveCount(0);

    // Without a start the destination waits, and its old results cannot become the start.
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect(start).toBeEnabled();
    await expect(start).toHaveValue("");
    await expect(end).toBeDisabled();
    await expect(end).toHaveValue("market");
    await expect(page.locator(".stop-search .wpt-dot")).toHaveText(["A", "B"]);
    await expect(result(page)).toHaveCount(0);

    await clickMapFraction(page, 0.6, 0.4);
    await expect(end).toBeEnabled();
    await expect(end).toHaveValue("market");
    await result(page).click();
    await expect(rows(page).last()).toContainText("Marktplatz");
    await expect(add).toHaveValue("");
    await expect(add).toBeFocused();
    tracker.assertNoErrors();
  });

  test("text typed in a race leg stays there", async ({ page }) => {
    const tracker = await setup(page);
    const gpxFile = (name, points) => ({
      name: `${name}.gpx`,
      mimeType: "application/gpx+xml",
      buffer: Buffer.from(
        `<gpx><trk><name>${name}</name><trkseg>${points
          .map(({ lat, lon }) => `<trkpt lat="${lat}" lon="${lon}"><ele>100</ele></trkpt>`)
          .join("")}</trkseg></trk></gpx>`
      ),
    });
    await openApp(page, hash);
    await page
      .locator(".map-wrap input[type=file]")
      .setInputFiles([gpxFile("one", [mid, a]), gpxFile("two", [b, mid])]);
    await page.locator(".free-leg-card").getByRole("button", { name: "Plan", exact: true }).click();
    await page.getByRole("navigation", { name: "Planner" }).getByRole("button", { name: "Plan" }).click();
    const add = page.getByLabel("Add a stop");
    await search(add);
    await expect(result(page)).toBeVisible();
    await rows(page).first().getByRole("button", { name: "Route", exact: true }).click();
    await expect(rows(page).first().getByRole("button", { name: "Direct" })).toBeVisible();
    await expect(add).toHaveValue("market");
    // Still in front of the fixed end.
    expect((await add.boundingBox()).y).toBeLessThan((await rows(page).last().boundingBox()).y);
    await expect(rows(page).last().getByTitle("Anchored to mandatory parcours")).toBeVisible();
    await add.press("Enter");
    await expect(rows(page)).toHaveCount(3);
    await expect(rows(page).nth(1)).toContainText("Marktplatz");
    await expect(add).toHaveValue("");
    await expect(add).toBeFocused();
    await search(add);
    await expect(result(page)).toBeVisible();

    await page.locator(".active-leg-banner").getByRole("button", { name: "Done" }).click();
    await expect(page.locator(".active-leg-banner")).toHaveCount(0);
    await expect(rows(page)).toHaveCount(2);
    await expect(add).toHaveValue("");
    await expect(result(page)).toHaveCount(0);
    expect((await add.boundingBox()).y).toBeGreaterThan((await rows(page).last().boundingBox()).y);
    tracker.assertNoErrors();
  });

  test.describe("phone", () => {
    test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 780 } });

    test("a destination typed first is still there after setting a stop on the map", async ({
      page,
    }) => {
      const tracker = await setup(page);
      await openApp(page, MAP_VIEW);
      await page.touchscreen.tap(150, 300);
      await page.getByRole("button", { name: "Open planner" }).tap();
      await page.getByLabel("Choose a destination").fill("market");
      await page.getByTitle("Close panel").tap();
      await page.touchscreen.tap(250, 400);
      await page.getByRole("button", { name: "Open planner" }).tap();
      await expect(rows(page)).toHaveCount(2);
      await expect(page.getByLabel("Add a stop")).toHaveValue("market");
      tracker.assertNoErrors();
    });
  });
});
