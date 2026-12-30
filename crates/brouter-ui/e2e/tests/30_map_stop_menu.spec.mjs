import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, setupPage, waitForRouteSummary } from "./helpers.mjs";

const { a, mid, b } = TEST_ROUTE;
const HASH = TEST_ROUTE.hash.replace(
  /lonlats=[^&]+/,
  `lonlats=${a.lon},${a.lat};${mid.lon},${mid.lat};${b.lon},${b.lat}`
);
const pins = (page) => page.locator(".brouter-wpt-icon");
const popup = (page) => page.getByRole("dialog", { name: /^(Start|Via|Destination|Leg)/ });
const remove = (page) => popup(page).getByRole("button", { name: "Remove stop" });

async function openRoute(page) {
  const tracker = await setupPage(page);
  await openApp(page, HASH);
  await waitForRouteSummary(page);
  await expect(pins(page)).toHaveCount(3);
  return tracker;
}

// The map still changes its height for a moment after the route summary appears.
async function center(pin) {
  let box;
  await expect(async () => {
    box = await pin.boundingBox();
    await pin.page().waitForTimeout(200);
    expect(await pin.boundingBox()).toEqual(box);
  }).toPass();
  return [box.x + box.width / 2, box.y + box.height / 2];
}

test("Enter opens the stop, Escape closes it, and focus stays with the stops", async ({ page }) => {
  const tracker = await openRoute(page);
  const via = page.getByRole("button", { name: "Via 1", exact: true });
  await via.press("Enter");
  await expect(remove(page)).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(popup(page)).toHaveCount(0);
  await expect(via).toBeFocused();
  await expect(pins(page)).toHaveCount(3);

  await via.press("Enter");
  await remove(page).press("Enter");
  await expect(pins(page)).toHaveCount(2);
  await expect(page.getByRole("button", { name: "Destination", exact: true })).toBeFocused();
  await page.keyboard.press("Control+z");
  await expect(pins(page)).toHaveCount(3);
  tracker.assertNoErrors();
});

test("Escape closes the tools before the stop, and a double click removes one stop", async ({ page }) => {
  const tracker = await openRoute(page);
  await pins(page).nth(1).click();
  // Screen readers click too and announce what gets the focus.
  await expect(popup(page)).toBeFocused();
  await page.getByRole("button", { name: "Tools", exact: true }).click();
  await page.evaluate(() => document.activeElement.blur());
  await expect(page.locator("#map-tools")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.locator("#map-tools")).toBeHidden();
  await expect(popup(page)).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(popup(page)).toHaveCount(0);

  await pins(page).nth(1).click();
  await remove(page).dblclick();
  await expect(pins(page)).toHaveCount(2);
  await page.waitForTimeout(300);
  await expect(pins(page)).toHaveCount(2);
  tracker.assertNoErrors();
});

test("dragging a stop does not open it and a right-click still removes it", async ({ page }) => {
  const tracker = await openRoute(page);
  await pins(page).nth(1).click();
  await expect(popup(page).locator(".poi-popup-title")).toHaveText("Via 1");
  const [x, y] = await center(pins(page).nth(1));
  await page.mouse.move(x, y);
  await page.mouse.down();
  await page.mouse.move(x + 20, y + 40, { steps: 4 });
  await expect(popup(page)).toHaveCount(0);
  await page.mouse.up();
  await expect.poll(() => page.url()).not.toContain(`${mid.lon.toFixed(6)},${mid.lat.toFixed(6)}`);
  await expect(popup(page)).toHaveCount(0);

  await pins(page).nth(1).click({ button: "right" });
  await expect(pins(page)).toHaveCount(2);
  tracker.assertNoErrors();
});

test("on a loop, the pin on top opens, not the start hidden below it", async ({ page }) => {
  const tracker = await setupPage(page);
  await openApp(page, HASH.replace(`${b.lon},${b.lat}`, `${a.lon},${a.lat}`));
  await waitForRouteSummary(page);
  await pins(page).last().click();
  await expect(popup(page)).toContainText("Destination");
  tracker.assertNoErrors();
});

test("the ends of a race leg show their name but cannot be removed", async ({ page }) => {
  const tracker = await openRoute(page);
  await page.evaluate(([from, to]) => {
    window.__brouterMap.setWaypoints(JSON.stringify([from, to]), true);
  }, [a, b]);
  await pins(page).first().click();
  await expect(popup(page)).toContainText("Leg Start (anchored to parcours end)");
  await expect(remove(page)).toHaveCount(0);
  tracker.assertNoErrors();
});

test.describe("touch", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 780 } });

  test("a stop can be tapped, removed and brought back", async ({ page }) => {
    const tracker = await openRoute(page);
    // A finger may land a little beside the pin.
    const [x, y] = await center(pins(page).nth(1));
    await page.touchscreen.tap(x, y - 20);
    await expect(popup(page)).toContainText("Via 1");
    const box = await remove(page).boundingBox();
    expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);

    // A tap next to the popup only closes it.
    const map = await page.locator("#brouter-map").boundingBox();
    await page.touchscreen.tap(map.x + map.width / 2, map.y + map.height - 100);
    await expect(popup(page)).toHaveCount(0);
    await expect(pins(page)).toHaveCount(3);

    await pins(page).nth(1).tap();
    await remove(page).tap();
    await expect(pins(page)).toHaveCount(2);
    await expect(popup(page)).toHaveCount(0);
    await page.getByTitle("Undo (Ctrl+Z)").tap();
    await expect(pins(page)).toHaveCount(3);
    tracker.assertNoErrors();
  });

  test("the popup opens clear of the search box", async ({ page }) => {
    const tracker = await openRoute(page);
    const [x, y] = await center(pins(page).nth(1));
    await page.evaluate(([dx, dy]) => {
      const el = document.querySelector("#brouter-map");
      const { west, east, south, north } = JSON.parse(window.__brouterMap.getBounds());
      const zoom = Number(location.hash.match(/#map=(\d+)/)[1]);
      window.__brouterMap.setView(
        (west + east) / 2 + (dx * (east - west)) / el.clientWidth,
        (south + north) / 2 - (dy * (north - south)) / el.clientHeight,
        zoom
      );
    }, [x - 120, y - 95]);
    await pins(page).nth(1).tap();
    const search = await page.locator(".map-search").boundingBox();
    await expect.poll(async () => (await popup(page).boundingBox()).y)
      .toBeGreaterThanOrEqual(search.y + search.height);
    tracker.assertNoErrors();
  });

  test("while an avoid area is drawn, a tap on a stop places a corner", async ({ page }) => {
    const tracker = await openRoute(page);
    await page.getByRole("button", { name: "Tools", exact: true }).tap();
    await page.getByRole("button", { name: /^(Avoid a polygon|Draw area to avoid)$/ }).tap();
    await pins(page).nth(1).tap();
    await expect(page.locator(".nogo-floating-pill")).toContainText(/\b1 (pts|corner)\b/);
    await expect(popup(page)).toHaveCount(0);
    await expect(pins(page)).toHaveCount(3);
    tracker.assertNoErrors();
  });
});
