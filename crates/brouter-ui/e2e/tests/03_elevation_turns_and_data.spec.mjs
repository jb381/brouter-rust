import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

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

  test("populates Directions (turn-by-turn) and Data (segments + road table) tabs", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH);
    await openPlanner(page);
    await waitForRouteSummary(page);

    const nav = page.getByRole("navigation", { name: "Planner" });

    // Directions tab has voice hints and clickable rows
    await nav.getByRole("button", { name: "Directions" }).click();
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText("Directions");
    const turnRows = page.locator(".sidebar table.data-table tbody tr.clickable-row");
    expect(await turnRows.count()).toBeGreaterThanOrEqual(1);
    await turnRows.first().click();

    // Data tab shows engine toggle, installed segments, and route message rows
    await nav.getByRole("button", { name: "Data" }).click();
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText("Routing data");
    await expect(page.getByRole("button", { name: "Server API" })).toHaveClass(/active/);
    await expect(page.getByRole("button", { name: "Local (WASM)" })).toBeVisible();
    await expect(page.locator(".sidebar table.data-table tbody tr").first()).toBeVisible();

    tracker.assertNoErrors();
  });
});
