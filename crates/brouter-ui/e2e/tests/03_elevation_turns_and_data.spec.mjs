import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, parseDistanceMeters, setupPage, waitForRouteSummary } from "./helpers.mjs";

const ROUTE_HASH = TEST_ROUTE.hash;

test.describe("03 · Elevation Chart, Slope Toggle & Data Tab", () => {
  test("renders elevation chart, syncs map hover marker, toggles Slope/Blue, and collapses drawer", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH);
    await openPlanner(page);
    await waitForRouteSummary(page);

    const drawer = page.locator(".elevation-drawer");
    await expect(drawer).toBeVisible();
    await expect(drawer).toHaveClass(/elevation-collapsed/);
    await drawer.locator(".ele-collapse-btn").click();
    await expect(drawer.locator(".ele-range-badge")).toContainText("m");

    const svg = drawer.locator(".elevation-svg");
    await expect(svg).toBeVisible();

    // Hover across SVG chart -> shows tooltip & Leaflet hover marker
    const svgBox = await svg.boundingBox();
    expect(svgBox).not.toBeNull();
    await page.mouse.move(
      svgBox.x + svgBox.width * 0.45,
      svgBox.y + svgBox.height * 0.5
    );
    await expect(drawer.locator(".ele-tooltip")).toBeVisible();

    // Toggle route line color between Slope and Classic Blue
    await drawer.getByRole("button", { name: "Blue" }).click();
    await expect(drawer.getByRole("button", { name: "Blue" })).toHaveClass(/active/);
    await drawer.getByRole("button", { name: "Slope" }).click();
    await expect(drawer.getByRole("button", { name: "Slope" })).toHaveClass(/active/);

    // Collapse & expand elevation drawer
    await drawer.locator(".ele-collapse-btn").click();
    await expect(drawer).toHaveClass(/elevation-collapsed/);
    await drawer.locator(".ele-collapse-btn").click();
    await expect(drawer).not.toHaveClass(/elevation-collapsed/);

    tracker.assertNoErrors();
  });

  test("cycles classified climbs and shares the map and profile selection", async ({ page }) => {
    const tracker = await setupPage(page);
    await page.setViewportSize({ width: 320, height: 568 });
    // Two sustained ascents with a descent between them, independent of local map tiles.
    const { lon, lat } = TEST_ROUTE.mid;
    await page.route(/\/brouter\?/, (request) => request.fulfill({
      json: {
        features: [{
          properties: { "track-length": "5004" },
          geometry: {
            type: "LineString",
            coordinates: [100, 200, 150, 260, 350, 200].map((ele, i) =>
              [lon + i * 0.001, lat + (i - 2) * 0.009, ele]),
          },
        }],
      },
    }));
    await openApp(page, ROUTE_HASH);
    await waitForRouteSummary(page);
    const toggle = page.locator(".ele-collapse-btn");
    await toggle.click();
    const cards = page.locator(".climb-card");
    await expect(cards).toHaveCount(2);
    await expect(cards.first()).toContainText("Cat 4");
    await expect(cards.last()).toContainText("Cat 3");
    await expect(cards.last()).toContainText("+200 m · 10.0%");
    const plot = await page.locator(".ele-plot-area").boundingBox();
    await page.mouse.move(plot.x + plot.width * 0.6, plot.y + 10);
    await expect(page.locator(".ele-tooltip")).toContainText("Climb 2 · Cat 3");
    const line = page.locator(".route-selection");
    await expect(line).toHaveCount(0);
    await cards.first().click();
    await expect(line).toBeVisible();
    const next = page.getByRole("button", { name: "Next climb" });
    await next.click();
    await expect(cards.last()).toHaveAttribute("aria-pressed", "true");
    await expect(cards.last()).toBeInViewport({ ratio: 1 });
    await expect(line).toBeInViewport();
    await expect(page.locator(".climb-count")).toContainText("2 / 2");
    const band = await page.locator(".ele-selection").boundingBox();
    expect((band.x - plot.x) / plot.width).toBeCloseTo(0.4, 2);
    expect(band.width / plot.width).toBeCloseTo(0.4, 2);
    await next.click();
    await expect(cards.first()).toHaveAttribute("aria-pressed", "true");
    await page.getByRole("button", { name: "Previous climb" }).click();
    await expect(cards.last()).toHaveAttribute("aria-pressed", "true");
    // A custom drag must clear the active card while keeping the new map range.
    await page.mouse.move(plot.x + plot.width * 0.3, plot.y + 10);
    await page.mouse.down();
    await page.mouse.move(plot.x + plot.width * 0.7, plot.y + 10);
    await page.mouse.up();
    await expect(page.locator('.climb-card[aria-pressed="true"]')).toHaveCount(0);
    await expect(line).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(line).toHaveCount(0);
    await expect(page.locator('.climb-card[aria-pressed="true"]')).toHaveCount(0);
    tracker.assertNoErrors();
  });

  test("dragging the profile highlights only the selected distance on the map", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH);
    const total = parseDistanceMeters(await waitForRouteSummary(page));
    const toggle = page.locator(".ele-collapse-btn");
    await toggle.click();
    const plot = page.locator(".ele-plot-area");
    const box = await plot.boundingBox();
    const move = (fraction) => page.mouse.move(box.x + box.width * fraction, box.y + box.height / 2);
    const band = plot.locator(".ele-selection");
    const line = page.locator(".leaflet-overlay-pane .route-selection");
    const clear = page.getByTitle("Clear selection (Esc)");

    // Preview a reverse drag before release, then leave the graph.
    await move(0.75);
    await page.mouse.down();
    await move(0.25);
    await expect(line).toBeVisible();
    await expect(band).toBeVisible();
    await page.mouse.up();
    await page.mouse.move(10, 10);
    const selected = await band.boundingBox();
    expect(Math.abs(selected.x - box.x - box.width / 4)).toBeLessThan(2);
    expect(Math.abs(selected.width - box.width / 2)).toBeLessThan(2);
    const distance = parseDistanceMeters((await clear.innerText()).split("·")[0]);
    expect(Math.abs(distance - total / 2)).toBeLessThan(total * 0.03);
    const path = await line.getAttribute("d");
    await page.getByRole("button", { name: "Blue", exact: true }).click();
    await expect(line).toHaveAttribute("d", path);
    await expect(line).toHaveCSS("pointer-events", "none");

    // A replacement drag may finish outside the plot.
    await move(0.8);
    await page.mouse.down();
    await move(1.005);
    await page.mouse.up();
    await expect(line).not.toHaveAttribute("d", path);
    await page.keyboard.press("Escape");
    await expect(line).toHaveCount(0);
    await expect(band).toHaveCount(0);

    await move(0.2);
    await page.mouse.down();
    await move(0.6);
    await page.mouse.up();
    await expect(line).toBeVisible();
    await toggle.click();
    await expect(line).toHaveCount(0);
    tracker.assertNoErrors();
  });

  test("reveals an offscreen section and clears it when the route changes", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH.replace(/#map=[^&]+/, "#map=14/51.0/9.0"));
    await openPlanner(page);
    await waitForRouteSummary(page);
    await page.locator(".ele-collapse-btn").click();
    const plot = page.locator(".ele-plot-area");
    const box = await plot.boundingBox();
    await page.mouse.move(box.x + box.width * 0.1, box.y + 10);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width * 0.9, box.y + 10, { steps: 4 });
    await page.mouse.up();
    await expect(page.locator(".route-selection")).toBeInViewport();
    await page.getByRole("button", { name: "Reverse" }).click();
    await expect(page.locator(".route-selection")).toHaveCount(0);
    await expect(plot.locator(".ele-selection")).toHaveCount(0);
    tracker.assertNoErrors();
  });

  test("opens road segments from More", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH);
    await openPlanner(page);
    await waitForRouteSummary(page);

    const nav = page.getByRole("navigation", { name: "Planner" });

    // Data tab shows engine toggle, installed segments, and route message rows
    await nav.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Offline routing" }).click();
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText("Offline routing");
    await expect(page.getByRole("button", { name: "Online" })).toHaveClass(/active/);
    await expect(page.getByRole("button", { name: "On this device" })).toBeVisible();
    await page.getByText("Technical details").click();
    await expect(page.locator(".sidebar table.data-table tbody tr").first()).toBeVisible();

    tracker.assertNoErrors();
  });
});
