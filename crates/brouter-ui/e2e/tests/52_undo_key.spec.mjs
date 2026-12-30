import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const { mid, hash } = TEST_ROUTE;
const stops = (page) => page.locator(".stops .wpt-row");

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
            properties: { name: "Wrong place" },
          },
        ],
      },
    })
  );
  await openApp(page, hash);
  await openPlanner(page);
  await waitForRouteSummary(page);
  return tracker;
}

/** Adds a third stop by search, with the keyboard as a person would. */
async function addWrongPlace(page) {
  const add = page.getByLabel("Add a stop");
  await add.fill("wrong place");
  await page.keyboard.press("Enter");
  await page.locator(".stop-search .search-result-main").focus();
  await page.keyboard.press("Enter");
  await expect(stops(page)).toHaveCount(3);
  await expect(add).toBeFocused();
  await expect(add).toHaveValue("");
}

test.describe("52 · Undo key", () => {
  test("undo and redo work right after adding a place by search", async ({ page }) => {
    const tracker = await setup(page);
    const add = page.getByLabel("Add a stop");
    for (const [undo, redo] of [
      ["Control+z", "Control+Shift+z"],
      ["Control+z", "Control+y"],
      ["Meta+z", "Meta+Shift+z"],
    ]) {
      await addWrongPlace(page);
      await page.keyboard.press(undo);
      await expect(stops(page)).toHaveCount(2);
      await add.focus();
      await page.keyboard.press(redo);
      await expect(stops(page)).toHaveCount(3);
      await add.focus();
      await page.keyboard.press(undo);
      await expect(stops(page)).toHaveCount(2);
    }
    tracker.assertNoErrors();
  });

  test("text in a field is undone before the route", async ({ page }) => {
    const tracker = await setup(page);
    await addWrongPlace(page);
    const add = page.getByLabel("Add a stop");
    await add.pressSequentially("mar");
    // The browser may need more than one step to undo the word.
    await expect(async () => {
      await page.keyboard.press("Control+z");
      expect(await add.inputValue()).toBe("");
    }).toPass({ timeout: 5000 });
    await expect(stops(page)).toHaveCount(3);
    await page.keyboard.press("Control+z");
    await expect(stops(page)).toHaveCount(2);
    tracker.assertNoErrors();
  });

  test("a focused menu, checkbox or slider does not block undo", async ({ page }) => {
    const tracker = await setup(page);
    await addWrongPlace(page);
    const pins = page.locator(".brouter-wpt-icon");
    const undoAndRedo = async (control) => {
      await control.focus();
      await expect(control).toBeFocused();
      await page.keyboard.press("Control+z");
      await expect(pins).toHaveCount(2);
      await page.keyboard.press("Control+y");
      await expect(pins).toHaveCount(3);
    };
    await undoAndRedo(page.getByLabel("Routing Profile").filter({ visible: true }));
    await page.getByRole("button", { name: "Export", exact: true }).click();
    await undoAndRedo(page.getByLabel("Include turn instructions"));
    // The only slider needs Squadrats data. Any slider will do here.
    await page.evaluate(() => {
      document.body.append(Object.assign(document.createElement("input"), { type: "range" }));
    });
    await undoAndRedo(page.locator("body > input"));
    tracker.assertNoErrors();
  });
});
