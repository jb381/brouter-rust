import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, parseDistanceMeters, setupPage, waitForRouteSummary } from "./helpers.mjs";

const ROUTE_HASH = TEST_ROUTE.hash;

test.describe("03 · Elevation Chart, Slope Toggle, Directions & Data Tabs", () => {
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

  test("opens directions from Ride and road segments from More", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH);
    await openPlanner(page);
    await waitForRouteSummary(page);

    const nav = page.getByRole("navigation", { name: "Planner" });

    // The preview and the first turn should agree on the distance from the start.
    await nav.getByRole("button", { name: "Ride" }).click();
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText("Directions");
    const turnRows = page.locator(".sidebar table.data-table tbody tr.clickable-row");
    expect(await turnRows.count()).toBeGreaterThanOrEqual(1);
    const firstDistance = await turnRows.first().locator("td").last().innerText();
    await expect(page.locator(".turns-table thead")).toContainText("From start");
    await turnRows.first().click();
    await page.getByRole("button", { name: "Start ride" }).click();
    await expect(page.locator(".ride-cue")).toContainText(firstDistance);
    await expect(page.locator(".sidebar")).toBeHidden();
    await expect(page.getByRole("group", { name: "Route tools" }).getByRole("button")).toHaveCount(4);
    await page.getByText("End ride").click();
    await openPlanner(page);

    // Data tab shows engine toggle, installed segments, and route message rows
    await nav.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Offline maps & data" }).click();
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText("Routing data");
    await expect(page.getByRole("button", { name: "Server API" })).toHaveClass(/active/);
    await expect(page.getByRole("button", { name: "Local (WASM)" })).toBeVisible();
    await expect(page.locator(".sidebar table.data-table tbody tr").first()).toBeVisible();

    tracker.assertNoErrors();
  });
});
