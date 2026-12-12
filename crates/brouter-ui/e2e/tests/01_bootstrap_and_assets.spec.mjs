import { test, expect } from "@playwright/test";
import { openApp, setupPage } from "./helpers.mjs";

test.describe("01 · Bootstrap, Assets & Responsive Layout", () => {
  test("loads WASM bundle, Leaflet map, profiles, and segments with zero errors", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page);

    // Topbar brand & 4 navigation tabs
    const nav = page.getByRole("navigation", { name: "Planner" });
    await expect(nav.getByRole("button", { name: "Planner" })).toBeVisible();
    await expect(nav.getByRole("button", { name: "Profile" })).toBeVisible();
    await expect(nav.getByRole("button", { name: "Directions" })).toBeVisible();
    await expect(nav.getByRole("button", { name: "Data" })).toBeVisible();

    // Leaflet map initialized and sized
    const mapBox = await page.locator("#brouter-map").boundingBox();
    expect(mapBox).not.toBeNull();
    expect(mapBox.width).toBeGreaterThan(400);
    expect(mapBox.height).toBeGreaterThan(400);

    // Built-in profiles loaded from /api/profiles
    const profileOptions = await page
      .locator(".nav-profile-select option")
      .allTextContents();
    expect(profileOptions.length).toBeGreaterThanOrEqual(10);
    expect(profileOptions.some((o) => o.toLowerCase().includes("trekking"))).toBe(true);
    expect(profileOptions.some((o) => o.toLowerCase().includes("fastbike"))).toBe(true);

    // Data tab lists installed .rd5 segments from /api/segments
    await nav.getByRole("button", { name: "Data" }).click();
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText("Routing data");
    await expect(page.locator(".sidebar")).toContainText(".rd5");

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

    // On mobile viewports, opening a tab reveals the drawer and close-btn hides it
    await nav.getByRole("button", { name: "Profile" }).click();
    await expect(sidebar).toHaveClass(/sidebar-open/);
    await expect(page.locator(".sidebar .planner-heading h1")).toHaveText(
      "Routing profile"
    );

    await page.locator(".sidebar-close-btn").click();
    await expect(sidebar).not.toHaveClass(/sidebar-open/);

    await nav.getByRole("button", { name: "Planner" }).click();
    await expect(sidebar).toHaveClass(/sidebar-open/);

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
  });
});
