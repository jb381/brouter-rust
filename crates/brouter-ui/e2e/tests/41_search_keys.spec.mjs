import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const { a, b, mid, hash } = TEST_ROUTE;
const MAP_VIEW = hash.split("&")[0];
const MAP_SEARCH = "Search places or coordinates";
const START = "Choose a starting point";
const names = (page) => page.locator(".stops .wpt-name");
const results = (page) => page.locator(".search-result-main");

/** Every search finds three places called "<query> 1" to "<query> 3", each time starting elsewhere. */
async function setup(page) {
  const tracker = await setupPage(page);
  const asked = [];
  let release = Promise.resolve();
  await page.route("https://photon.komoot.io/api/*", async (route) => {
    const q = new URL(route.request().url()).searchParams.get("q");
    const from = asked.push(q) - 1;
    await release;
    route.fulfill({
      json: {
        type: "FeatureCollection",
        features: [0, 1, 2].map((i) => {
          const { lon, lat } = [a, b, mid][(from + i) % 3];
          return {
            type: "Feature",
            geometry: { type: "Point", coordinates: [lon, lat] },
            properties: { name: `${q} ${i + 1}` },
          };
        }),
      },
    });
  });
  /** Holds the answers back until the returned function is called. */
  const hold = () => {
    let open;
    release = new Promise((resolve) => (open = resolve));
    return open;
  };
  return { tracker, asked, hold };
}

test.describe("41 · Search with the keyboard", () => {
  test("place, Enter, Enter plans a route from start to end", async ({ page }) => {
    const { tracker, asked } = await setup(page);
    await openApp(page, MAP_VIEW);
    await page.getByRole("button", { name: "Open planner", exact: true }).press("Enter");
    for (const [label, query] of [
      [START, "one"],
      ["Choose a destination", "two"],
      ["Add a stop", "three"],
    ]) {
      await expect(page.getByLabel(label)).toBeFocused();
      await page.keyboard.type(query);
      await page.keyboard.press("Enter");
      await expect(results(page)).toHaveCount(3);
      await page.keyboard.press("Enter");
      await expect(results(page)).toHaveCount(0);
    }
    await expect(names(page)).toHaveText(["one 1", "two 1", "three 1"]);
    expect(asked).toEqual(["one", "two", "three"]);
    tracker.assertNoErrors();
  });

  test("the arrow keys choose another result and Escape returns to the field", async ({ page }) => {
    const { tracker } = await setup(page);
    await openApp(page, MAP_VIEW);
    await openPlanner(page);
    const field = page.getByLabel(START);
    const shade = (i) => results(page).nth(i).evaluate((el) => getComputedStyle(el).backgroundColor);
    await field.fill("place");
    await field.press("Enter");
    await expect(page.locator(".stop-search [role=status]").first()).toHaveText(
      "Places found: 3. Press Enter for place 1 or use the arrow keys."
    );
    // The result Enter would take looks different from the others.
    expect(await shade(0)).not.toBe(await shade(1));

    await page.keyboard.press("ArrowDown");
    await expect(results(page).nth(0)).toBeFocused();
    await page.keyboard.press("ArrowUp");
    await expect(field).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("ArrowDown");
    await expect(results(page).nth(1)).toBeFocused();
    expect(await shade(1)).not.toBe(await shade(0));
    await page.keyboard.press("Escape");
    await expect(results(page)).toHaveCount(0);
    await expect(field).toBeFocused();
    await expect(page.locator("#planner")).toBeVisible();

    await page.keyboard.press("Enter");
    await expect(results(page)).toHaveCount(3);
    for (let i = 0; i < 5; i++) await page.keyboard.press("ArrowDown");
    await expect(results(page).nth(2)).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(names(page)).toHaveText(["place 3"]);
    await expect(page.getByLabel("Choose a destination")).toBeFocused();
    tracker.assertNoErrors();
  });

  test("a held or early Enter picks nothing, and new text searches again", async ({ page }) => {
    const { tracker, asked, hold } = await setup(page);
    await openApp(page, MAP_VIEW);
    await openPlanner(page);
    await page.getByLabel(START).fill("place");
    const answer = hold();
    await page.keyboard.press("Enter");
    await page.keyboard.press("Enter");
    // The key stays down while the results arrive.
    await page.keyboard.down("Enter");
    answer();
    await expect(results(page)).toHaveCount(3);
    await page.keyboard.down("Enter");
    await page.keyboard.up("Enter");
    await expect(results(page)).toHaveCount(3);
    expect(asked).toEqual(["place"]);

    await page.keyboard.type("s");
    await page.keyboard.press("Enter");
    await expect(results(page).first()).toContainText("places 1");
    await expect(names(page)).toHaveCount(0);
    expect(asked).toEqual(["place", "places"]);
    tracker.assertNoErrors();
  });

  test("Escape stops a running search, and the next Enter starts a new one", async ({ page }) => {
    const { tracker, asked, hold } = await setup(page);
    await openApp(page, MAP_VIEW);
    await openPlanner(page);
    await page.getByLabel(START).fill("place");
    const answer = hold();
    await page.keyboard.press("Enter");
    await expect(page.locator(".search-dropdown")).toBeVisible();
    await page.keyboard.press("Escape");
    await page.keyboard.press("Enter");
    await expect.poll(() => asked.length).toBe(2);
    answer();
    await expect(results(page)).toHaveCount(3);
    tracker.assertNoErrors();
  });

  test("an Enter that ends typing with an input method neither searches nor picks", async ({ page }) => {
    const { tracker, asked } = await setup(page);
    await openApp(page, MAP_VIEW);
    await openPlanner(page);
    const field = page.getByLabel(START);
    const confirm = async () => {
      for (const init of [{ isComposing: true }, { keyCode: 229 }]) {
        await field.dispatchEvent("keydown", { key: "Enter", bubbles: true, cancelable: true, ...init });
      }
    };
    await field.fill("place");
    await confirm();
    await page.keyboard.press("Enter");
    await expect(results(page)).toHaveCount(3);
    expect(asked).toEqual(["place"]);
    await confirm();
    await expect(results(page)).toHaveCount(3);
    await expect(names(page)).toHaveCount(0);
    tracker.assertNoErrors();
  });

  test("a ride panel without a stop field takes the focus on its close button", async ({ page }) => {
    const { tracker } = await setup(page);
    // The shortcuts below the map need a narrow window. Without touch the start field gets the focus.
    await page.setViewportSize({ width: 600, height: 760 });
    await page.route(/engineMode=4/, async (route) => {
      const url = new URL(route.request().url());
      url.searchParams.set("roundtripDistance", "250");
      const response = await route.fetch({ url: url.href });
      const json = await response.json();
      // The loop alone, without its stops, leaves the plan empty.
      json.features.length = 1;
      json.features[0].properties["track-length"] = "40000";
      await route.fulfill({ response, json });
    });
    await openApp(page, MAP_VIEW);
    await page.getByRole("button", { name: "Tools", exact: true }).click();
    await page.getByRole("button", { name: "Plan a round trip" }).click();
    await page.getByRole("button", { name: "Generate route" }).click();
    await waitForRouteSummary(page);
    await page.getByRole("button", { name: "Places", exact: true }).click();
    await expect(page.getByRole("button", { name: "Close panel" })).toBeFocused();
    tracker.assertNoErrors();
  });

  test("in the map search Enter centers the map and adds no stop", async ({ page }) => {
    const { tracker } = await setup(page);
    await openApp(page, MAP_VIEW);
    const field = page.getByLabel(MAP_SEARCH);
    await field.fill("place");
    await field.press("Enter");
    await expect(results(page)).toHaveCount(3);
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("Enter");
    await expect
      .poll(() => page.evaluate(() => location.hash))
      .toContain(`/${b.lat.toFixed(4)}/${b.lon.toFixed(4)}`);
    expect(await page.evaluate(() => location.hash)).not.toContain("lonlats");
    await expect(field).toBeFocused();
    await expect(field).toHaveValue("");
    tracker.assertNoErrors();
  });

  test.describe("phone", () => {
    test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 780 } });

    test("opening the planner does not bring up the on-screen keyboard", async ({ page }) => {
      const { tracker } = await setup(page);
      await openApp(page, MAP_VIEW);
      await page.getByRole("button", { name: "Open planner" }).tap();
      await expect(page.getByRole("button", { name: "Close panel" })).toBeFocused();
      tracker.assertNoErrors();
    });

    test("a pick reported as a mouse click does not bring it up either", async ({ page }) => {
      const { tracker } = await setup(page);
      await openApp(page, MAP_VIEW);
      await page.getByRole("button", { name: "Open planner" }).tap();
      await page.getByLabel(START).fill("place");
      await page.getByLabel(START).press("Enter");
      await results(page).first().click();
      await expect(names(page)).toHaveText(["place 1"]);
      // The focus would move one frame after the pick.
      await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))));
      await expect(page.getByLabel("Choose a destination")).not.toBeFocused();
      tracker.assertNoErrors();
    });
  });
});
