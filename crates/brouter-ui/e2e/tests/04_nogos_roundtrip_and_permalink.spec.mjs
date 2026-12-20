import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  clickMapFraction,
  openApp,
  openPlanner,
  parseDistanceMeters,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const ROUTE_HASH = TEST_ROUTE.hash;

test.describe("04 · No-Go Zones, Roundtrip Generator & Permalink Persistence", () => {
  test("draws circular and polygonal no-go zones and removes them cleanly", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH);
    await openPlanner(page);
    await waitForRouteSummary(page);

    // Switch to circular no-go mode and place a circle near map center
    await page.getByRole("button", { name: "Tools", exact: true }).click();
    await page.getByRole("button", { name: "Avoid a circle" }).click();
    await expect(page.locator(".nogo-floating-pill")).toBeVisible();

    const nogoReq = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("nogos=")
    );
    await clickMapFraction(page, 0.5, 0.5);
    expect((await nogoReq).status()).toBe(200);
    await waitForRouteSummary(page);

    // Expand Avoid areas details -> should report 1 circle
    const avoidDetails = page.locator("details.avoid");
    await avoidDetails.locator("summary").click();
    await expect(avoidDetails).toContainText("Circles (1)");

    // Switch to polygon no-go mode, click 3 vertices, and finish polygon
    await page.getByRole("button", { name: "Tools", exact: true }).click();
    await page.getByRole("button", { name: "Avoid a polygon" }).click();
    await clickMapFraction(page, 0.44, 0.42);
    await clickMapFraction(page, 0.54, 0.42);
    await clickMapFraction(page, 0.49, 0.48);

    const polyReq = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("polygons=")
    );
    await page.locator(".nogo-floating-pill button", { hasText: /Finish|Done/i }).click();
    expect((await polyReq).status()).toBe(200);
    await waitForRouteSummary(page);
    await expect(avoidDetails).toContainText("Polygons (1)");

    // Remove both via delete buttons
    await avoidDetails.locator('button[title="Remove nogo"]').click();
    await expect(avoidDetails).toContainText("Circles (0)");
    await avoidDetails.locator('button[title="Remove polygon"]').click();
    await expect(avoidDetails).toContainText("Polygons (0)");

    tracker.assertNoErrors();
  });

  test("generates a roundtrip loop from the Roundtrip popover", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(
      page,
      `#map=${TEST_ROUTE.zoom}/${TEST_ROUTE.a.lat}/${TEST_ROUTE.a.lon}&lonlats=${TEST_ROUTE.a.lon},${TEST_ROUTE.a.lat}&profile=tretvieh`
    );
    await openPlanner(page);
    await expect(page.locator(".stops .wpt-row")).toHaveCount(1);

    await page.getByRole("button", { name: "Tools", exact: true }).click();
    await page.getByRole("button", { name: "Plan a round trip", exact: true }).click();
    const popover = page.locator(".roundtrip-popover");
    await expect(popover).toBeVisible();

    // Use a radius fitting the active tile dataset (5 km on full tiles, 0.25 km on Dreieich fixture)
    const radiusInput = popover.locator('input[type="number"]').first();
    await radiusInput.fill(String(TEST_ROUTE.roundtripRadiusKm));
    await radiusInput.dispatchEvent("change");

    const rtResp = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("engineMode=4")
    );
    await popover.locator("button.primary").click();
    expect((await rtResp).status()).toBe(200);

    const loopDist = parseDistanceMeters(await waitForRouteSummary(page));
    expect(loopDist).toBeGreaterThan(TEST_ROUTE.roundtripMinDistM);
    expect(await page.locator(".stops .wpt-row").count()).toBeGreaterThanOrEqual(3);

    tracker.assertNoErrors();
  });

  test("encodes state into URL hash permalink and restores exact state after full reload", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    const fullHash = `#map=${TEST_ROUTE.zoom}/${TEST_ROUTE.mid.lat}/${TEST_ROUTE.mid.lon}&lonlats=${TEST_ROUTE.a.lon},${TEST_ROUTE.a.lat},d;${TEST_ROUTE.b.lon},${TEST_ROUTE.b.lat}&nogos=${TEST_ROUTE.nogoCircle}&polygons=${TEST_ROUTE.nogoPoly}&profile=fastbike&alternativeidx=1&profile:allow_steps=0`;
    await openApp(page, fullHash);
    await openPlanner(page);
    await waitForRouteSummary(page);

    // Verify restored UI state
    await expect(page.locator(".nav-profile-select")).toHaveValue("fastbike");
    await expect(page.locator(".stops .wpt-row")).toHaveCount(2);
    await expect(page.locator(".wpt-direct-btn").first()).toHaveText("Direct");
    await expect(page.getByRole("button", { name: "Alt 1" })).toHaveClass(/active/);
    await expect(page.locator("details.avoid summary")).toContainText("Avoid areas (2)");

    // Reload the exact current hash and assert full persistence
    const savedHash = await page.evaluate(() => window.location.hash);
    expect(savedHash).toContain("profile=fastbike");
    expect(savedHash).toContain("alt=1");
    expect(savedHash).toContain("profile:allow_steps=0");
    expect(savedHash).toContain("nogos=");
    expect(savedHash).toContain("polygons=");

    await page.reload({ waitUntil: "domcontentloaded" });
    await page.waitForFunction(
      () =>
        Boolean(window.__brouterMap) &&
        Boolean(document.querySelector(".leaflet-container")) &&
        document.querySelectorAll(".nav-profile-select option").length >= 3,
      { timeout: 20_000 }
    );
    await openPlanner(page);
    await page.waitForFunction(
      () => document.querySelectorAll(".stops .wpt-row").length === 2,
      { timeout: 15_000 }
    );
    await waitForRouteSummary(page);
    await expect(page.locator(".nav-profile-select")).toHaveValue("fastbike");
    await expect(page.getByRole("button", { name: "Alt 1" })).toHaveClass(/active/);

    tracker.assertNoErrors();
  });
});
