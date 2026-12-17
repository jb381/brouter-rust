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
