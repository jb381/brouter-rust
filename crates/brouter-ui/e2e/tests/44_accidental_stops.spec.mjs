import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const { mid } = TEST_ROUTE;
const pins = (page) => page.locator(".brouter-wpt-icon");
const stopPopup = (page) => page.getByRole("dialog", { name: /^(Start|Via|Destination)/ });
const undo = (page) => page.getByTitle("Undo (Ctrl+Z)");
const zoom = (page) => Number(page.url().match(/#map=(\d+)/)[1]);
const stops = (page) => page.url().match(/lonlats=([^&]+)/)?.[1] ?? "";

async function openRoute(page) {
  const tracker = await setupPage(page);
  const answer = page.waitForResponse((r) => r.url().includes("/brouter?"));
  await openApp(page, TEST_ROUTE.hash);
  const route = (await (await answer).json()).features[0].geometry.coordinates;
  await waitForRouteSummary(page);
  // The map still changes its height for a moment.
  await expect(async () => {
    const box = await pins(page).nth(1).boundingBox();
    await page.waitForTimeout(200);
    expect(await pins(page).nth(1).boundingBox()).toEqual(box);
  }).toPass();
  const toMiddle = ([lon]) => Math.abs(lon - mid.lon);
  const onRoute = route.reduce((a, b) => (toMiddle(b) < toMiddle(a) ? b : a));
  return Object.assign(tracker, { routeSpot: () => screenSpot(page, onRoute) });
}

/** A free place on the map below the route, or above it. */
async function freeSpot(page, height = 0.75) {
  const map = await page.locator("#brouter-map").boundingBox();
  return [map.x + map.width / 2, map.y + map.height * height];
}

const screenSpot = (page, at) => page.evaluate(([lon, lat]) => {
  const box = document.querySelector("#brouter-map").getBoundingClientRect();
  const { west, east, south, north } = JSON.parse(window.__brouterMap.getBounds());
  const y = (v) => Math.log(Math.tan(Math.PI / 4 + (v * Math.PI) / 360));
  return [
    box.x + ((lon - west) / (east - west)) * box.width,
    box.y + ((y(north) - y(lat)) / (y(north) - y(south))) * box.height,
  ];
}, at);

for (const touch of [false, true]) {
  test.describe(touch ? "touch" : "mouse", () => {
    test.use(touch
      ? { hasTouch: true, isMobile: true, viewport: { width: 390, height: 780 } }
      : { viewport: { width: 1280, height: 800 } });

    const click = (page, [x, y]) => touch ? page.touchscreen.tap(x, y) : page.mouse.click(x, y);
    async function twice(page, [x, y]) {
      if (!touch) return page.mouse.dblclick(x, y);
      // Sent in one go. Finger tips rarely hit the same place twice.
      const cdp = await page.context().newCDPSession(page);
      await Promise.all([[x - 9, y - 8], [x + 9, y]].flatMap(([x, y]) => [
        cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x, y }] }),
        cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] }),
      ]));
    }

    test("a click that closes the layers menu, a place or a stop adds nothing", async ({ page }) => {
      const tracker = await openRoute(page);
      const spot = await freeSpot(page);
      const before = stops(page);

      const menu = page.locator(".leaflet-control-layers-expanded");
      // On a phone the menu covers the route.
      for (const at of touch ? [spot] : [spot, await tracker.routeSpot()]) {
        if (touch) await page.locator(".leaflet-control-layers-toggle").tap();
        else await page.locator(".leaflet-control-layers-toggle").press("Enter");
        await expect(menu).toBeVisible();
        await click(page, at);
        await expect(menu).toHaveCount(0);
        await page.waitForTimeout(250);
        expect(stops(page)).toBe(before);
      }

      const place = page.locator(".leaflet-popup").filter({ hasText: "Test bakery" });
      const openPlace = async () => {
        await click(page, await freeSpot(page, 0.35));
        await expect(place).toBeVisible();
        await page.waitForTimeout(400);
      };
      await page.evaluate(() => {
        const { west, east, south, north } = JSON.parse(window.__brouterMap.getBounds());
        window.__brouterMap.setPois(JSON.stringify([{
          id: "n1", name: "Test bakery", category_label: "Bakery", badge: "B", pinned: false,
          lat: north + 0.35 * (south - north), lon: (west + east) / 2,
        }]));
      });
      await openPlace();
      await click(page, spot);
      await expect(place).toHaveCount(0);
      await page.waitForTimeout(250);
      expect(stops(page)).toBe(before);

      // The route line takes clicks too.
      await openPlace();
      await click(page, await tracker.routeSpot());
      await expect(place).toHaveCount(0);
      await page.waitForTimeout(250);
      expect(stops(page)).toBe(before);

      // Nothing is open any more, so the next click counts.
      await page.waitForTimeout(600);
      await click(page, await tracker.routeSpot());
      await expect(pins(page)).toHaveCount(3);
      // It was on the line, so the new stop is not the last one.
      expect(stops(page).split(";").at(-1)).toBe(before.split(";").at(-1));
      tracker.assertNoErrors();
    });

    test("a click beside the search results closes them and keeps the text", async ({ page }) => {
      const tracker = await openRoute(page);
      const spot = await freeSpot(page);
      const input = page.getByLabel("Search places or coordinates");
      await input.fill(`${mid.lat}, ${mid.lon}`);
      await page.locator(".map-search-box").getByTitle("Search address").click();
      await expect(page.locator(".search-dropdown")).toBeVisible();
      await click(page, spot);
      await expect(page.locator(".search-dropdown")).toHaveCount(0);
      await page.waitForTimeout(250);
      await expect(pins(page)).toHaveCount(2);
      await expect(input).toHaveValue(`${mid.lat}, ${mid.lon}`);

      // A field that only has the focus does not take the click.
      await input.focus();
      // Not at the same place, that could be a double tap.
      await click(page, await freeSpot(page, 0.85));
      await expect(pins(page)).toHaveCount(3);
      tracker.assertNoErrors();
    });

    test("a click beside a running search stops it, and Enter searches again", async ({ page }) => {
      const tracker = await openRoute(page);
      const asked = [];
      // The first answer never comes.
      await page.route("https://photon.komoot.io/api/*", (route) => {
        if (asked.push(route) > 1) return route.fulfill({ json: { type: "FeatureCollection", features: [] } });
      });
      const input = page.getByLabel("Search places or coordinates");
      await input.fill("place");
      await input.press("Enter");
      await expect(page.locator(".search-dropdown")).toBeVisible();
      await click(page, await freeSpot(page));
      await expect(page.locator(".search-dropdown")).toHaveCount(0);
      await input.press("Enter");
      await expect.poll(() => asked.length).toBe(2);
      await expect(pins(page)).toHaveCount(2);
      tracker.assertNoErrors();
    });

    test("a double click only zooms", async ({ page }) => {
      const tracker = await openRoute(page);
      const before = stops(page);
      const distance = await waitForRouteSummary(page);
      const spot = await freeSpot(page);
      let level = zoom(page);
      for (const at of [() => spot, tracker.routeSpot]) {
        await twice(page, await at());
        await expect.poll(() => zoom(page)).toBe(++level);
        await expect(pins(page)).toHaveCount(2);
        expect(stops(page)).toBe(before);
        await expect(stopPopup(page)).toHaveCount(0);
        await expect(undo(page)).toBeHidden();
        await page.waitForTimeout(600);
      }
      expect(await waitForRouteSummary(page)).toBe(distance);
      tracker.assertNoErrors();
    });
  });
}

const press = (page, clickCount) =>
  Promise.all([page.mouse.down({ clickCount }), page.mouse.up({ clickCount })]);

test("quick mouse clicks at different places add their stops, more clicks at one place none", async ({ page }) => {
  const tracker = await openRoute(page);
  const [x, y] = await freeSpot(page);
  await page.mouse.click(x - 20, y);
  await page.mouse.click(x + 20, y);
  await expect(pins(page)).toHaveCount(4);
  await page.waitForTimeout(600);
  await expect(pins(page)).toHaveCount(4);

  // Two double clicks in a row, to zoom in further.
  await page.mouse.move(x + 200, y);
  for (const count of [1, 2, 3, 4]) await press(page, count);
  await page.waitForTimeout(500);
  await expect(pins(page)).toHaveCount(4);
  tracker.assertNoErrors();
});

test("a double click keeps what changed between its clicks", async ({ page }) => {
  const tracker = await openRoute(page);
  const before = stops(page);
  await page.mouse.move(...await freeSpot(page));
  await press(page, 1);
  await page.keyboard.press("Control+z");
  await press(page, 2);
  await page.waitForTimeout(500);
  expect(stops(page)).toBe(before);

  await page.mouse.move(...await freeSpot(page, 0.7));
  await press(page, 1);
  const link = before.split(";").reverse().join(";");
  await page.evaluate((lonlats) => { location.hash = `#lonlats=${lonlats}&profile=tretvieh`; }, link);
  // The planner has opened the link once it writes its own.
  await expect.poll(() => page.url()).toMatch(/#map=/);
  await press(page, 2);
  await page.waitForTimeout(500);
  expect(stops(page)).toBe(link);
  tracker.assertNoErrors();
});

test("search results in the closed planner do not take a click", async ({ page }) => {
  const tracker = await openRoute(page);
  await openPlanner(page);
  const field = page.locator(".stop-search").getByLabel("Add a stop");
  await field.fill(`${mid.lat}, ${mid.lon}`);
  await field.press("Enter");
  await expect(page.locator(".stop-search .search-result-main")).toBeVisible();
  await page.getByTitle("Close panel").press("Enter");
  await expect(page.locator("aside.sidebar")).toBeHidden();
  await page.waitForTimeout(400);
  await page.mouse.click(...await freeSpot(page));
  await expect(pins(page)).toHaveCount(3);
  tracker.assertNoErrors();
});
