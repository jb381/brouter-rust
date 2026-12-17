import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage } from "./helpers.mjs";

test.describe("01 · Bootstrap, Assets & Responsive Layout", () => {
  test("loads WASM bundle, Leaflet map, profiles, and segments with zero errors", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page);

    const map = page.locator("#brouter-map");
    expect(await map.boundingBox()).toEqual({ x: 0, y: 0, ...page.viewportSize() });
    await expect(page.locator("aside.sidebar")).toBeHidden();
    await expect(page.locator(".map-history")).toBeHidden();
    const tools = page.getByRole("button", { name: "Tools", exact: true });
    await expect(page.locator(".map-toolbar")).toBeHidden();
    await tools.click();
    await expect(page.locator(".map-toolbar .tool-btn:visible")).toHaveCount(4);
    await tools.click();
    await expect(page.getByLabel("Search places or coordinates")).toBeVisible();

    await openPlanner(page);
    const nav = page.getByRole("navigation", { name: "Planner" });
    await expect(nav.getByRole("button")).toHaveText(["Plan", "Explore", "Ride", "More"]);

    // Leaflet map initialized and sized
    const mapBox = await page.locator("#brouter-map").boundingBox();
    expect(mapBox).not.toBeNull();
    expect(mapBox.width).toBeGreaterThan(400);
    expect(mapBox.height).toBeGreaterThan(400);

    // Curated web profiles loaded from /api/profiles (only tretvieh, fastbike, gravel)
    const profileOptions = await page
      .locator(".nav-profile-select option")
      .allTextContents();
    expect(profileOptions).toHaveLength(3);
    expect(profileOptions[0].toLowerCase()).toContain("tretvieh");
    expect(profileOptions[1].toLowerCase()).toContain("fastbike");
    expect(profileOptions[2].toLowerCase()).toContain("gravel");

    await nav.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "About" }).click();
    const footer = page.locator("footer.sidebar-footer");
    await expect(footer).toBeVisible();
    await expect(footer.locator(".version-link")).toContainText(/^v\d+\.\d+\.\d+/);

    // Data tab lists installed .rd5 segments from /api/segments
    await nav.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Offline maps & data" }).click();
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText("Routing data");
    await expect(page.locator(".sidebar")).toContainText(".rd5");
    await page.keyboard.press("Escape");
    await expect(page.getByRole("button", { name: "Open planner" })).toBeFocused();

    tracker.assertNoErrors();
  });

  test("supports mobile viewport sidebar collapse/open without overflow or errors", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await page.setViewportSize({ width: 390, height: 844 });
    await openApp(page);

    const sidebar = page.locator("aside.sidebar");
    const nav = page.getByRole("navigation", { name: "Planner" });

    await expect(sidebar).toBeHidden();
    await expect(page.locator("#brouter-map")).toHaveCSS("height", "844px");
    await openPlanner(page);
    expect(await sidebar.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    await nav.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Advanced profile" }).click();
    await expect(sidebar).toHaveClass(/sidebar-open/);
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText(
      "Advanced profile"
    );

    await page.locator(".sidebar-close-btn").click();
    await expect(sidebar).not.toHaveClass(/sidebar-open/);

    await openPlanner(page);
    await expect(nav.getByRole("button", { name: "More" })).toHaveAttribute("aria-pressed", "true");
    await nav.getByRole("button", { name: "Plan", exact: true }).click();
    await expect(page.locator(".planner-heading h1")).toHaveText("Route planner");

    tracker.assertNoErrors();
  });

  test("keeps a shared route usable with both panels closed", async ({ page }) => {
    const tracker = await setupPage(page);
    await page.setViewportSize({ width: 360, height: 740 });
    await openApp(page, TEST_ROUTE.hash);
    await expect(page.locator(".nav-stat-strong")).toContainText(/km|m/);
    await expect(page.locator(".ride-toggle")).toBeVisible();
    await expect(page.locator("aside.sidebar")).toBeHidden();
    await expect(page.locator(".elevation-svg")).toHaveCount(0);
    await page.getByRole("button", { name: "Elevation", exact: true }).click();
    await expect(page.locator(".elevation-svg")).toBeVisible();
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(2);
    tracker.assertNoErrors();
  });

  test("serves interactive OpenAPI docs and valid YAML spec", async ({ request }) => {
    const docsResp = await request.get("/api/docs");
    expect(docsResp.status()).toBe(200);
    const html = await docsResp.text();
    expect(html.toLowerCase()).toContain("brouter");

    const yamlResp = await request.get("/api/openapi.yaml");
    expect(yamlResp.status()).toBe(200);
    const yaml = await yamlResp.text();
    expect(yaml).toContain("openapi: 3.1.0");
    expect(yaml).toContain("/brouter:");
    expect(yaml).toContain("/api/version:");

    const verResp = await request.get("/api/version");
    expect(verResp.status()).toBe(200);
    const ver = await verResp.json();
    expect(ver.name).toBe("brouter-server");
    expect(ver.version).toMatch(/^\d+\.\d+\.\d+/);
  });
});
