import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage } from "./helpers.mjs";

const { a, b, mid, hash } = TEST_ROUTE;
const link = (count) => {
  const stops = Array.from({ length: count }, (_, i) => {
    const part = i / (count - 1);
    return [a.lon + (b.lon - a.lon) * part, a.lat + (b.lat - a.lat) * part]
      .map((value) => value.toFixed(6))
      .join(",");
  });
  return hash.replace(/lonlats=[^&]*/, `lonlats=${stops.join(";")}`);
};
const plan = (page) => page.locator(".stops .wpt-jump .mono").allTextContents();
const scrollTop = (page) => page.locator(".sidebar-scroll").evaluate((panel) => panel.scrollTop);

/** Real touch input. The browser decides itself whether a move scrolls. */
async function finger(page) {
  const client = await page.context().newCDPSession(page);
  const send = (type, ...touchPoints) =>
    client.send("Input.dispatchTouchEvent", { type, touchPoints });
  let at;
  return {
    down: (x, y) => send("touchStart", (at = { x, y })),
    async moveTo(x, y) {
      const from = at;
      for (let i = 1; i <= 10; i++) {
        at = { x: from.x + ((x - from.x) * i) / 10, y: from.y + ((y - from.y) * i) / 10 };
        await send("touchMove", at);
      }
    },
    up: () => send("touchEnd"),
  };
}
async function swipeUp(page, touch, x, y) {
  await touch.down(x, y);
  await touch.moveTo(x, y - 150);
  // Hold still before lifting, so that the list does not coast on.
  await page.waitForTimeout(200);
  await touch.moveTo(x, y - 150);
  await touch.up();
}
/** Which corners of a 44 x 44 px area around the circle a finger can drag. */
const dragArea = (circle) =>
  circle.evaluate((el) => {
    const { x, y } = el.getBoundingClientRect();
    return [x - 15.5, x + 27.5].flatMap((px) =>
      [y - 9.5, y + 33.5].map((py) => document.elementFromPoint(px, py) === el)
    );
  });
const FINGER = [true, true, true, true];
const centre = (box) => [box.x + box.width / 2, box.y + box.height / 2];

test.describe("50 · Swipe over the stop list", () => {
  for (const viewport of [
    { width: 390, height: 780 },
    { width: 320, height: 640 },
  ]) {
    test.describe(`phone ${viewport.width}`, () => {
      test.use({ hasTouch: true, isMobile: true, viewport });

      test("a swipe on a name scrolls, a tap shows the stop, the circle drags", async ({ page }) => {
        const tracker = await setupPage(page);
        await openApp(page, link(6));
        await page.getByRole("button", { name: "Open planner" }).tap();
        const names = page.locator(".stops .wpt-jump .mono");
        const circles = page.locator(".stops .wpt-dot");
        await expect(names).toHaveCount(6);
        const before = await plan(page);
        const touch = await finger(page);

        // From the middle of the name and from its first pixel.
        const name = await names.nth(4).boundingBox();
        const [middle, y] = centre(name);
        for (const x of [middle, name.x + 1]) {
          await swipeUp(page, touch, x, y);
          await expect.poll(() => scrollTop(page)).toBeGreaterThan(20);
          expect(await plan(page)).toEqual(before);
          await expect(page.locator("#planner")).toBeVisible();
          await page.locator(".sidebar-scroll").evaluate((panel) => (panel.scrollTop = 0));
        }

        expect(await dragArea(circles.nth(1))).toEqual(FINGER);

        await touch.down(...centre(await circles.nth(4).boundingBox()));
        await touch.moveTo(...centre(await circles.nth(1).boundingBox()));
        await expect(page.locator(".wpt-dragging")).toHaveCount(1);
        await touch.up();
        const moved = [...before];
        moved.splice(1, 0, ...moved.splice(4, 1));
        await expect(names).toHaveText(moved);
        expect(await scrollTop(page)).toBe(0);

        await names.nth(2).tap();
        await expect(page.locator("#planner")).toBeHidden();
        await expect(page.locator(".brouter-wpt-icon")).toHaveCount(6);
        tracker.assertNoErrors();
      });
    });
  }

  test.describe("long list", () => {
    test.use({ hasTouch: true, isMobile: true, viewport: { width: 320, height: 640 } });

    test("a stop held at the edge scrolls the list and lands at the end", async ({ page }) => {
      const tracker = await setupPage(page);
      await openApp(page, link(16));
      await page.getByRole("button", { name: "Open planner" }).tap();
      const names = page.locator(".stops .wpt-jump .mono");
      await expect(names).toHaveCount(16);
      const before = await plan(page);
      const touch = await finger(page);
      const panel = await page.locator(".sidebar-scroll").boundingBox();
      const [x, y] = centre(await page.locator(".stops .wpt-dot").nth(1).boundingBox());
      await touch.down(x, y);
      await touch.moveTo(x, panel.y + panel.height - 8);
      await page.waitForFunction((bottom) => {
        const row = [...document.querySelectorAll(".stops .wpt-row")].at(-1);
        return row.getBoundingClientRect().bottom < bottom;
      }, panel.y + panel.height - 60);
      // Leave the edge first. The list scrolls as long as the stop is held there.
      await touch.moveTo(x, panel.y + panel.height / 2);
      await touch.moveTo(...centre(await page.locator(".stops .wpt-dot").last().boundingBox()));
      await touch.up();
      await expect(names).toHaveText([before[0], ...before.slice(2), before[1]]);
      tracker.assertNoErrors();
    });
  });

  test.describe("race leg", () => {
    test.use({ hasTouch: true, isMobile: true, viewport: { width: 320, height: 640 } });

    test("names scroll, circles drag and the button below stays free", async ({ page }) => {
      const tracker = await setupPage(page);
      const gpxFile = (name, { lat, lon }) => ({
        name: `${name}.gpx`,
        mimeType: "application/gpx+xml",
        buffer: Buffer.from(
          `<gpx><trk><name>${name}</name><trkseg>${[0, 0.0001]
            .map((d) => `<trkpt lat="${lat}" lon="${lon + d}"><ele>100</ele></trkpt>`)
            .join("")}</trkseg></trk></gpx>`
        ),
      });
      await openApp(page, hash.split("&")[0]);
      await page
        .locator(".map-wrap input[type=file]")
        .setInputFiles([gpxFile("one", a), gpxFile("two", b)]);
      await page.locator(".free-leg-card").getByRole("button", { name: "Plan", exact: true }).tap();
      const list = page.locator(".leg-wpt-list");
      const names = list.locator(".wpt-jump .mono");
      const circles = list.locator(".leg-wpt-row .wpt-dot");
      for (const { lat, lon } of [mid, { lat: mid.lat + 0.001, lon: mid.lon }]) {
        const count = await names.count();
        await list.getByLabel("Add a stop").fill(`${lat}, ${lon}`);
        await list.getByLabel("Add a stop").press("Enter");
        await list.locator(".search-result-main").tap();
        await expect(names).toHaveCount(count + 1);
      }
      const before = await names.allTextContents();
      const touch = await finger(page);
      await circles.nth(1).evaluate((el) => el.scrollIntoView({ block: "center" }));

      const below = await list
        .locator(".leg-wpt-row")
        .nth(1)
        .getByRole("button", { name: "Route", exact: true })
        .evaluate((el) => {
          const { x, y, width } = el.getBoundingClientRect();
          return document.elementFromPoint(x + width / 4, y + 0.5) === el;
        });
      expect(below).toBe(true);
      expect(await dragArea(circles.nth(0))).toEqual(FINGER);

      await touch.down(...centre(await circles.nth(1).boundingBox()));
      await touch.moveTo(...centre(await circles.nth(0).boundingBox()));
      await touch.up();
      const swapped = [before[0], before[2], before[1], before[3]];
      await expect(names).toHaveText(swapped);

      const name = await names.nth(2).boundingBox();
      const top = await scrollTop(page);
      await swipeUp(page, touch, name.x + 1, name.y + name.height / 2);
      await expect.poll(() => scrollTop(page)).toBeGreaterThan(top + 20);
      expect(await names.allTextContents()).toEqual(swapped);
      tracker.assertNoErrors();
    });
  });

  test("a single stop has the same colour in the list and on the map", async ({ page }) => {
    await setupPage(page);
    await openApp(page, hash.split("&")[0]);
    await openPlanner(page);
    await page.locator("#brouter-map").click();
    const circle = page.locator(".stops .wpt-row .wpt-dot");
    await expect(circle).toHaveText("A");
    const colour = (locator) => locator.evaluate((el) => getComputedStyle(el).backgroundColor);
    expect(await colour(circle)).toBe(await colour(page.locator(".brouter-wpt-icon")));
  });
});
