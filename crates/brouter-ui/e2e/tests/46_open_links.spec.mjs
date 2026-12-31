import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, setupPage } from "./helpers.mjs";

const lonlats = (page) =>
  page.evaluate(() => (location.hash.match(/lonlats=([^&]*)/) || ["", ""])[1]);
const view = (page) => page.evaluate(() => location.hash.match(/map=([^&]*)/)[1]);
const pins = (page) => page.locator(".brouter-wpt-icon");

// The whole route fits this view on a 1280 px screen. On a phone both ends are outside.
const STOPS = "8.692300,50.165000;8.940000,50.255000";
const SHARED = `#map=12/50.2100/8.8160&lonlats=${STOPS}&profile=tretvieh`;
const DETAIL = `#map=16/50.1650/8.6923&lonlats=${STOPS}&profile=tretvieh`;
const OTHER = "#map=14/50.1130/8.6670&lonlats=8.682100,50.110900;8.667000,50.118000&profile=tretvieh";

async function setup(page) {
  const tracker = await setupPage(page);
  // Only the map view matters here, so leave the routes pending.
  await page.route("**/brouter?*", () => {});
  return tracker;
}

/** Goes to another hash like the address bar does, without loading the page again. */
const paste = (page, hash) => page.evaluate((next) => (location.hash = next), hash);

async function expectBothEnds(page) {
  await expect(pins(page)).toHaveCount(2);
  for (const pin of await pins(page).all()) await expect(pin).toBeInViewport({ ratio: 1 });
}

/** The map shows this view, and no zoom is left that could still change it. */
async function expectView(page, expected) {
  await expect.poll(() => view(page)).toMatch(expected);
  await expect(page.locator(".leaflet-zoom-anim")).toHaveCount(0);
  expect(await view(page)).toMatch(expected);
}

test.describe("46 · Opened links", () => {
  test("a link opens even if a finished map move replaces its address first", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, TEST_ROUTE.hash);
    await expect(pins(page)).toHaveCount(2);
    await page.evaluate((next) => {
      const old = location.hash;
      location.hash = next;
      // What the app does when a map move ends, here always before `hashchange`.
      history.replaceState(null, "", old);
    }, OTHER);
    await expect.poll(() => lonlats(page)).toBe("8.682100,50.110900;8.667000,50.118000");
    tracker.assertNoErrors();
  });

  for (const [link, expected] of [
    [OTHER, /^14\/50\.1130\/8\.6670$/],
    // Without a map view: around its stops.
    ["#lonlats=13.400000,52.500000;13.410000,52.510000", /^1\d\/52\.50\d+\/13\.40\d+$/],
  ]) test(`a link opened during a zoom shows its own view: ${link.slice(0, 8)}`, async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, TEST_ROUTE.hash);
    await page.evaluate((next) => {
      const pane = document.querySelector("#brouter-map .leaflet-map-pane");
      window.__zoomObserver = new MutationObserver(() => {
        if (!pane.classList.contains("leaflet-zoom-anim")) return;
        window.__zoomObserver.disconnect();
        window.__opened = true;
        location.hash = next;
      });
      window.__zoomObserver.observe(pane, { attributeFilter: ["class"] });
    }, link);
    await page.locator("#brouter-map").hover();
    await page.mouse.wheel(0, -240);
    await page.waitForFunction(() => window.__opened);
    await expectView(page, expected);
    tracker.assertNoErrors();
  });

  test("a wide screen keeps the view of a link", async ({ page }) => {
    const tracker = await setup(page);
    await openApp(page, SHARED);
    await expectBothEnds(page);
    await expectView(page, "12/50.2100/8.8160");
    tracker.assertNoErrors();
  });

  test.describe("on a phone", () => {
    test.use({ viewport: { width: 390, height: 780 }, hasTouch: true, isMobile: true });

    test("a link from a bigger screen shows both ends of the route", async ({ page }) => {
      const tracker = await setup(page);
      await openApp(page, SHARED);
      await expectBothEnds(page);

      await paste(page, OTHER);
      await expectView(page, "14/50.1130/8.6670");
      await paste(page, SHARED);
      await expect.poll(() => lonlats(page)).toBe(STOPS);
      await expectBothEnds(page);
      tracker.assertNoErrors();
    });

    // On a phone, on a small tablet with a summary as high, and in a very low window.
    for (const [width, height] of [[390, 780], [600, 780], [390, 210]]) {
      test(`both ends of a tall route stay above the summary at ${width}x${height}`, async ({ page }) => {
        const tracker = await setupPage(page);
        await page.setViewportSize({ width, height });
        const { a } = TEST_ROUTE;
        // 681 px at zoom 13: that fits a map of 780 px, but not above the summary.
        const [south, north] = [a.lat - 0.0375, a.lat + 0.0375];
        const stops = `${a.lon},${south};${a.lon},${north}`;
        const route = { coordinates: [[a.lon, south, 100], [a.lon, north, 100]], type: "LineString" };
        await page.route("**/brouter?*", (r) =>
          r.fulfill({
            json: {
              type: "FeatureCollection",
              features: [{ type: "Feature", properties: { "track-length": "8300" }, geometry: route }],
            },
          })
        );
        for (const linkView of [`map=13/${a.lat}/${a.lon}&`, ""]) {
          await page.goto("about:blank");
          await openApp(page, `#${linkView}lonlats=${stops}&profile=tretvieh`);
          await expect(page.locator(".elevation-drawer")).toBeVisible();
          await expect(pins(page)).toHaveCount(2);
          const cut = () =>
            page.evaluate(() => {
              const map = document.querySelector("#brouter-map").getBoundingClientRect();
              return [...document.querySelectorAll(".brouter-wpt-icon")]
                .map((pin) => pin.getBoundingClientRect())
                .filter((r) => r.top < map.top || r.bottom > map.bottom).length;
            });
          await expect.poll(cut).toBe(0);
          expect(Number((await view(page)).split("/")[0])).toBeGreaterThanOrEqual(8);
        }
        tracker.assertNoErrors();
      });
    }

    test("a link to a detail stays there", async ({ page }) => {
      const tracker = await setup(page);
      await openApp(page, DETAIL);
      await expectView(page, "16/50.1650/8.6923");
      await paste(page, OTHER);
      await expectView(page, "14/50.1130/8.6670");
      await paste(page, DETAIL);
      await expectView(page, "16/50.1650/8.6923");
      tracker.assertNoErrors();
    });

    test("a reload and Back keep the view the user chose", async ({ page }) => {
      const tracker = await setup(page);
      await openApp(page, SHARED);
      await expectBothEnds(page);
      // Back at the zoom of the link, where a link that was just opened would be fitted.
      for (const zoom of ["11/", "12/"]) {
        await page.getByRole("button", { name: "Zoom in" }).tap();
        await expect.poll(() => view(page)).toContain(zoom);
      }
      const chosen = await view(page);
      await expect(pins(page).first()).not.toBeInViewport();

      await page.reload();
      await expect(pins(page)).toHaveCount(2);
      await expectView(page, chosen);

      await paste(page, OTHER);
      await expectView(page, "14/50.1130/8.6670");
      await page.goBack();
      await expect.poll(() => lonlats(page)).toBe(STOPS);
      await expectView(page, chosen);
      tracker.assertNoErrors();
    });
  });
});
