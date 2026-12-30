import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, setupPage, waitForRouteSummary } from "./helpers.mjs";

/** Opens a stubbed 5 km route with two climbs, with the elevation profile showing. */
async function openProfile(page, width, height, press = "tap") {
  const tracker = await setupPage(page);
  await page.setViewportSize({ width, height });
  const { lon, lat } = TEST_ROUTE.mid;
  await page.route(/\/brouter\?/, (request) => request.fulfill({
    json: {
      features: [{
        properties: { "track-length": "5004" },
        geometry: {
          type: "LineString",
          coordinates: Array.from({ length: 101 }, (_, i) => {
            const ele = [100, 200, 150, 260, 350, 200];
            const k = Math.min(Math.floor(i / 20), 4);
            return [lon + i * 0.00005, lat + (i - 50) * 0.00045, ele[k] + (ele[k + 1] - ele[k]) * (i / 20 - k)];
          }),
        },
      }],
    },
  }));
  await openApp(page, TEST_ROUTE.hash);
  await waitForRouteSummary(page);
  // Touch tests must not use the mouse: Chrome repeats its last position after scrolling.
  await page.getByRole("button", { name: "Elevation", exact: true })[press]();
  const plot = page.locator(".ele-plot-area");
  await expect(plot).toBeVisible();
  return {
    tracker,
    plot,
    tip: page.locator(".ele-tooltip"),
    marker: page.locator('.leaflet-overlay-pane path[fill="#f59e0b"]'),
    band: page.locator(".ele-selection"),
    slider: page.getByRole("slider", { name: "Point on the elevation profile" }),
  };
}

test.describe("31 · Elevation profile by touch", () => {
  test.use({ hasTouch: true, isMobile: true });

  /** Real touch input: a list of [x, y] positions inside the plot, as fractions. */
  async function swipe(page, positions) {
    const box = await page.locator(".ele-plot-area").boundingBox();
    const client = await page.context().newCDPSession(page);
    const send = (type, touchPoints) => client.send("Input.dispatchTouchEvent", { type, touchPoints });
    for (const [i, [x, y]] of positions.entries()) {
      await send(i ? "touchMove" : "touchStart", [{ x: box.x + box.width * x, y: box.y + box.height * y }]);
      await page.waitForTimeout(20);
    }
    await send("touchEnd", []);
    await client.detach();
  }

  test("a tap keeps showing distance, height and grade; the next tap there hides it", async ({ page }) => {
    const { tracker, tip, marker, band } = await openProfile(page, 320, 640);
    for (const x of [0.01, 0.35, 0.5, 0.7, 0.99]) {
      await swipe(page, [[x, 0.5]]);
      await expect(tip).toHaveText(/^[\d.]+ k?m · \d+ m · [+-]\d+\.\d%/);
      await expect(marker).toHaveCount(1);
      const box = await tip.boundingBox();
      expect(box.x).toBeGreaterThanOrEqual(0);
      expect(box.x + box.width).toBeLessThanOrEqual(320);
      // The tooltip leaves the point itself visible.
      const dot = await page.locator(".ele-dot").boundingBox();
      const y = dot.y + dot.height / 2;
      expect(y < box.y || y > box.y + box.height).toBe(true);
    }
    await swipe(page, [[0.5, 0.5]]);
    await expect(tip).toContainText(/^2\.5\d km · 20\d m · \+11\.0%/);
    await expect(tip).toContainText("Climb 2 · Cat 3");
    await swipe(page, [[0.505, 0.4]]);
    await expect(tip).toHaveCount(0);
    await expect(marker).toHaveCount(0);

    // A tap also replaces a selected section, as before.
    await swipe(page, [[0.2, 0.5], [0.4, 0.5], [0.6, 0.5]]);
    await expect(band).toBeVisible();
    await swipe(page, [[0.8, 0.5]]);
    await expect(band).toHaveCount(0);
    await expect(tip).toBeVisible();
    tracker.assertNoErrors();
  });

  test("a vertical swipe scrolls and leaves the profile alone, a horizontal one selects", async ({ page }) => {
    const { tracker, tip, band } = await openProfile(page, 390, 780);
    await swipe(page, [[0.3, 0.5]]);
    const reading = await tip.textContent();
    const up = [[0.5, 0.9], [0.51, 0.7], [0.52, 0.5], [0.53, 0.2], [0.53, -0.5]];
    await swipe(page, up);
    await expect(band).toHaveCount(0);
    await expect(tip).toHaveText(reading);

    // The app itself fits the screen, so give the page something to scroll.
    await page.addStyleTag({ content: "body { overflow: auto !important; } body::after { content: ''; display: block; height: 600px; }" });
    await swipe(page, up);
    await expect.poll(() => page.evaluate(() => scrollY)).toBeGreaterThan(20);
    await expect(band).toHaveCount(0);
    await expect(tip).toHaveText(reading);
    await page.evaluate(() => scrollTo(0, 0));

    await swipe(page, [[0.2, 0.5], [0.3, 0.55], [0.5, 0.6], [0.7, 0.9]]);
    await expect(band).toBeVisible();
    await expect(tip).toHaveCount(0);
    tracker.assertNoErrors();
  });

  test("Escape, a climb, collapsing and a new route each hide the tapped point", async ({ page }) => {
    const { tracker, tip, marker } = await openProfile(page, 390, 780);
    const elevation = page.getByRole("button", { name: "Elevation", exact: true });
    const hide = [
      () => page.keyboard.press("Escape"),
      () => page.locator(".climb-card").first().tap(),
      async () => { await elevation.tap(); await elevation.tap(); },
      async () => {
        await page.getByRole("button", { name: "Open planner" }).tap();
        await page.getByRole("button", { name: "Reverse" }).tap();
        await page.getByTitle("Close panel").tap();
      },
    ];
    for (const action of hide) {
      await swipe(page, [[0.5, 0.5]]);
      await expect(tip).toBeVisible();
      await action();
      await expect(tip).toHaveCount(0);
      await expect(marker).toHaveCount(0);
    }
    tracker.assertNoErrors();
  });
});

test.describe("31 · Elevation profile by keyboard", () => {
  test("arrow keys move the point and its reading is announced", async ({ page }) => {
    const { tracker, tip, marker, slider } = await openProfile(page, 1280, 800, "click");
    await page.getByRole("button", { name: "Blue", exact: true }).focus();
    await expect(page.getByRole("group", { name: "Route line color" })).toBeVisible();
    await expect(page.getByRole("button", { name: "Slope", exact: true })).toHaveAttribute("aria-pressed", "true");
    await page.keyboard.press("Enter");
    await expect(page.getByRole("button", { name: "Blue", exact: true })).toHaveAttribute("aria-pressed", "true");
    await expect(page.getByRole("button", { name: "Slope", exact: true })).toHaveAttribute("aria-pressed", "false");

    for (let i = 0; i < 8 && !(await slider.evaluate((el) => el === document.activeElement)); i += 1) {
      await page.keyboard.press("Tab");
    }
    await expect(slider).toBeFocused();
    await expect(slider).toHaveAttribute("aria-valuetext", "No point selected");

    const now = async () => Number(await slider.getAttribute("aria-valuenow"));
    // The keys land on track points, which are 50 m apart here.
    const near = async (metres) => expect(Math.abs(await now() - metres)).toBeLessThan(10);
    await page.keyboard.press("Home");
    await expect(slider).toHaveAttribute("aria-valuetext", "0 m, height 100 m, grade +10.0%, Climb 1 · Cat 4");
    await page.keyboard.press("ArrowRight");
    await near(50);
    await page.keyboard.press("Shift+ArrowRight");
    await near(550);
    await page.keyboard.press("ArrowLeft");
    await near(500);
    await expect(tip).toContainText("m · 150 m · +10.0%");
    await expect(marker).toHaveCount(1);
    await page.keyboard.press("End");
    expect(await now()).toBe(Number(await slider.getAttribute("aria-valuemax")));
    await page.keyboard.press("Escape");
    await expect(tip).toHaveCount(0);
    await expect(slider).toHaveAttribute("aria-valuetext", "No point selected");
    tracker.assertNoErrors();
  });
});
