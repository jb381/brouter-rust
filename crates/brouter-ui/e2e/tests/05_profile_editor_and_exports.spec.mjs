import { readFile } from "node:fs/promises";
import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const ROUTE_HASH = TEST_ROUTE.hash;

test.describe("05 · Profile Editor, Parameter Overrides, Exports & GPX Import", () => {
  test("edits, validates errors, uploads a custom .brf profile, and resets back to built-in", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH);
    await openPlanner(page);
    await waitForRouteSummary(page);

    // Open Profile tab -> Edit .brf
    await page
      .getByRole("navigation", { name: "Planner" })
      .getByRole("button", { name: "More" })
      .click();
    await page.getByRole("button", { name: "Advanced profile" }).click();
    await page.getByRole("button", { name: "Edit .brf" }).click();

    const dialog = page.getByRole("dialog", { name: "Profile editor" });
    await expect(dialog).toBeVisible();
    const textarea = dialog.getByLabel("Profile source");
    await expect(textarea).not.toHaveValue("");
    const originalSrc = await textarea.inputValue();
    expect(originalSrc).toContain("---context:way");

    // 1. Submit deliberately broken .brf -> should display Compile error and stay open
    await textarea.fill("---context:way\nassign costfactor = (");
    await dialog.getByRole("button", { name: "Compile and apply" }).click();
    await expect(dialog).toContainText(/Compile error/i);
    await expect(dialog).toBeVisible();

    // 2. Restore valid .brf with a comment change -> uploads custom_* profile and routes with it
    const routeReq = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("profile=custom_")
    );
    await textarea.fill(`# e2e custom edit\n${originalSrc}`);
    await dialog.getByRole("button", { name: "Compile and apply" }).click();
    await expect(dialog).toHaveCount(0);
    expect((await routeReq).status()).toBe(200);
    await expect(page.locator(".custom-badge-row")).toContainText("Active: custom_");

    // 3. Reset back to built-in tretvieh
    await page.locator(".custom-badge-row button", { hasText: "Reset" }).click();
    await expect(page.locator(".custom-badge-row")).toHaveCount(0);

    tracker.assertNoErrors();
  });

  test("toggles profile parameters (profile:* overrides) and resets them", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH);
    await openPlanner(page);
    await waitForRouteSummary(page);

    await page
      .getByRole("navigation", { name: "Planner" })
      .getByRole("button", { name: "More" })
      .click();
    await page.getByRole("button", { name: "Advanced profile" }).click();

    const gravelBikeRow = page.locator(".param-item", { hasText: "gravel_bike" });
    await expect(gravelBikeRow).toBeVisible();

    const ovReq = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("profile:gravel_bike=1")
    );
    await gravelBikeRow.locator('input[type="checkbox"]').check();
    expect((await ovReq).status()).toBe(200);

    // Reset button appears and clears overrides
    const resetBtn = page
      .locator(".subcard", { hasText: "Parameters" })
      .getByRole("button", { name: "Reset" });
    await expect(resetBtn).toBeVisible();
    await resetBtn.click();
    await expect(resetBtn).toHaveCount(0);

    tracker.assertNoErrors();
  });

  test("export download links produce valid GPX, GeoJSON, KML, and CSV outputs", async ({
    page,
    request,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH);
    await openPlanner(page);
    await waitForRouteSummary(page);

    await page.getByRole("button", { name: "More", exact: true }).click();
    await expect(page.getByRole("button", { name: "GPX with pins on route" })).toBeDisabled();
    await expect(page.getByText("Pin places in Explore to add course points.")).toBeVisible();
    const links = page.locator(".download-grid a.btn-link");
    await expect(links).toHaveCount(4);

    const checks = [
      { label: "GPX", marker: "<trkpt" },
      { label: "GeoJSON", marker: "FeatureCollection" },
      { label: "KML", marker: "<coordinates>" },
      { label: "CSV", marker: "Longitude\tLatitude" },
    ];

    const stem = (await links.first().getAttribute("download")).replace(/\.gpx$/, "");
    expect(stem).toMatch(/^brouter-tretvieh-(?:\d+m|\d+\.\dkm)$/);
    for (const { label, marker } of checks) {
      const link = links.filter({ hasText: label });
      const filename = `${stem}.${label.toLowerCase()}`;
      await expect(link).toHaveAttribute("download", filename);
      const href = await link.getAttribute("href");
      expect(href).toBeTruthy();
      const resp = await request.get(href);
      expect(resp.status()).toBe(200);
      expect(resp.headers()["content-disposition"]).toBe(`attachment; filename="${filename}"`);
      const body = await resp.text();
      expect(body).toContain(marker);
      if (label === "GPX") {
        expect(href).toContain("timode=0");
        expect(body).not.toContain("<wpt ");
        const custom = await request.get(href + "&trackname=My+Ride");
        expect(custom.headers()["content-disposition"]).toBe('attachment; filename="My Ride.gpx"');
      }
    }

    tracker.assertNoErrors();
  });

  test("GPX turns are opt-in and app shortcuts download a clean track before manual import", async ({
    page, context,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, ROUTE_HASH + "&profile:turnInstructionMode=2");
    await openPlanner(page);
    await waitForRouteSummary(page);
    await page.getByRole("button", { name: "More", exact: true }).click();

    const turns = page.getByRole("checkbox", { name: /Include turn instructions/ });
    await expect(turns).not.toBeChecked();
    await turns.check();
    await expect(page.getByRole("link", { name: "GPX", exact: true })).toHaveAttribute("href", /timode=2/);
    await expect(page.getByRole("link", { name: "GeoJSON" })).toHaveAttribute("href", /timode=2/);

    // Stub the new tabs so the test never contacts a third-party service.
    const stubExternal = (route) => route.fulfill({ body: "Import" });
    await context.route("https://**/*", stubExternal);
    try {
      for (const [name, url] of [
        ["Garmin Connect", "https://connect.garmin.com/app/courses"],
        ["komoot", "https://www.komoot.com/upload"],
        ["Strava", "https://www.strava.com/maps/create"],
      ]) {
        const link = page.getByRole("link", { name });
        const icon = link.locator("img");
        await expect(icon).toHaveAttribute("src", /^assets\/export\//);
        await expect(icon).toHaveAttribute("alt", "");
        await expect(icon).toHaveJSProperty("naturalWidth", 96);
        await expect(link).toHaveAttribute("rel", /noreferrer/);
        const [file, tab] = await Promise.all([
          page.waitForEvent("download"),
          page.waitForEvent("popup"),
          link.click(),
        ]);
        await expect(tab).toHaveURL(url);
        await tab.close();
        const gpx = await readFile(await file.path(), "utf8");
        expect(gpx).toContain("<trkpt ");
        expect(gpx).not.toContain("<wpt ");
      }
    } finally {
      await context.unroute("https://**/*", stubExternal);
    }
    await expect(turns).toBeChecked();
    await turns.uncheck();
    await expect(page.getByRole("link", { name: "GPX", exact: true })).toHaveAttribute("href", /timode=0/);
    await expect(page.getByRole("link", { name: "GeoJSON" })).toHaveAttribute("href", /timode=2/);
    tracker.assertNoErrors();
  });

  test("imports a GPX file as reference overlay and traces waypoints from it", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page);
    await openPlanner(page);

    const gpxPayload = `<?xml version="1.0" encoding="UTF-8"?>
<gpx version="1.1">
  <trk><name>E2E Test Track</name><trkseg>
    <trkpt lat="${TEST_ROUTE.a.lat}" lon="${TEST_ROUTE.a.lon}"><ele>105</ele></trkpt>
    <trkpt lat="${TEST_ROUTE.mid.lat}" lon="${TEST_ROUTE.mid.lon}"><ele>108</ele></trkpt>
    <trkpt lat="${TEST_ROUTE.b.lat}" lon="${TEST_ROUTE.b.lon}"><ele>112</ele></trkpt>
  </trkseg></trk>
</gpx>`;

    const fileInput = page.locator('input[type="file"][accept*=".rd5"][accept*=".gpx"]');
    await fileInput.setInputFiles({
      name: "e2e-track.gpx",
      mimeType: "application/gpx+xml",
      buffer: Buffer.from(gpxPayload, "utf-8"),
    });

    const refPill = page.locator(".gpx-ref-pill");
    await expect(refPill).toBeVisible();
    await expect(refPill).toContainText("3 pts");

    // Trace waypoints from reference GPX and verify route computes
    await refPill.getByRole("button", { name: "Route", exact: true }).click();
    await waitForRouteSummary(page);
    expect(await page.locator(".wpt-row").count()).toBeGreaterThanOrEqual(2);

    // Dismiss reference overlay. An undo takes its place until that is dismissed too.
    await refPill.getByRole("button", { name: "Remove imported GPX parcours" }).click();
    await expect(refPill).toHaveText(/^Removed E2E Test Track/);
    await expect(page.locator(".parcours-pin")).toHaveCount(0);
    await refPill.getByRole("button", { name: "Dismiss" }).click();
    await expect(refPill).toHaveCount(0);

    tracker.assertNoErrors();
  });

  test("renumbers the active free leg after removing a preceding parcours", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page);
    const coords = [TEST_ROUTE.a, TEST_ROUTE.mid, TEST_ROUTE.b];
    const fileInput = page.locator('input[type="file"][accept*=".rd5"][accept*=".gpx"]');
    await fileInput.setInputFiles(coords.map(({ lat, lon }, i) => ({
      name: `stage-${i + 1}.gpx`,
      mimeType: "application/gpx+xml",
      buffer: Buffer.from(`<gpx><trk><name>Stage ${i + 1}</name><trkseg>
        <trkpt lat="${lat}" lon="${lon}"/>
        <trkpt lat="${lat}" lon="${lon + 0.0001}"/>
      </trkseg></trk></gpx>`),
    })));
    await expect(page.locator(".parcours-card")).toHaveCount(3);

    const leg = page.locator(".free-leg-card").nth(1);
    await leg.getByRole("button", { name: "Plan", exact: true }).click();
    const anchors = page.locator(".active-leg-editor .leg-anchor-pill");
    await expect(anchors).toHaveText(["P2 End", "P3 Start"]);
    const editor = await page.locator(".active-leg-editor").elementHandle();
    await page.locator(".parcours-card").first()
      .getByRole("button", { name: "Remove P1 Stage 1" }).click();

    await expect(page.locator(".parcours-card")).toHaveCount(2);
    await expect(anchors).toHaveText(["P1 End", "P2 Start"]);
    expect(await editor.evaluate((element) => element.isConnected)).toBe(true);
    tracker.assertNoErrors();
  });
});
