import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { test, expect } from "@playwright/test";
import {
  addWaypointByCoords,
  openApp,
  openPlanner,
  parseDistanceMeters,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../../../..");

// Tiny Dreieich .rd5 tiles (7 KB + 11 KB) if present locally, ideal for instant in-browser WASM load
const smallSegDir = path.join(repoRoot, "segments");
const tileN50 = path.join(smallSegDir, "E5_N50.rd5");
const tileN45 = path.join(smallSegDir, "E5_N45.rd5");
const hasSmallTiles = fs.existsSync(tileN50) && fs.existsSync(tileN45);

test.describe("06 · Offline In-Browser WASM Routing Mode", () => {
  test.skip(!hasSmallTiles, "Requires local Dreieich segments/E5_N50.rd5 & E5_N45.rd5");

  test("loads local .rd5 tiles into browser WASM and routes with zero /brouter server calls", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    // Exercise the embedded profile catalog and its controls without server metadata.
    await page.route("**/api/profiles", (route) => route.fulfill({ json: [] }));
    await page.addInitScript(() => {
      window.routingWorkers = [];
      window.workerStarts = 0;
      window.Worker = class extends Worker {
        constructor(...args) {
          super(...args);
          if (String(args[0]).endsWith("/worker-loader.js")) window.workerStarts++;
          this.addEventListener("message", ({ data }) => {
            if (typeof data === "string" && JSON.parse(data).type === "Ready") {
              window.routingWorkers.push(this);
            }
          });
        }
      };
    });
    await openApp(page);
    await openPlanner(page);

    // Open Data tab and load both Dreieich .rd5 tiles into WASM memory
    const nav = page.getByRole("navigation", { name: "Planner" });
    await nav.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Offline routing" }).click();

    const rd5Input = page.locator('input[type="file"][accept=".rd5"]');
    await rd5Input.setInputFiles([tileN50, tileN45]);

    await expect(page.locator(".sidebar")).toContainText(
      "Routes are now calculated on this device."
    );
    await expect(page.getByRole("button", { name: "On this device" })).toHaveClass(
      /active/
    );

    // Hard-block all backend /brouter HTTP endpoints to prove 100% offline WASM execution
    let serverRouteCalls = 0;
    // Keep the worker's /brouter-worker.js and .wasm reloadable after a crash.
    await page.route((url) => /^\/brouter(\/|$)/.test(url.pathname), (route) => {
      serverRouteCalls += 1;
      route.abort("blockedbyclient");
    });

    // Switch back to Planner tab and route across Dreieich tile border (E5_N50 -> E5_N45)
    await nav.getByRole("button", { name: "Plan", exact: true }).click();
    await page.getByLabel("Routing Profile").selectOption("vibepacking");
    await addWaypointByCoords(page, 50.002515, 8.720897, "A");
    await addWaypointByCoords(page, 49.99751, 8.723658, "B");

    const distText = await waitForRouteSummary(page);
    const distM = parseDistanceMeters(distText);
    expect(distM).toBeGreaterThan(500);
    expect(distM).toBeLessThan(3000);
    expect(serverRouteCalls).toBe(0);

    // Downloads work without the server
    await nav.getByRole("button", { name: "Export" }).click();
    await expect(page.locator(".download-grid button")).toHaveCount(3);

    const [download] = await Promise.all([
      page.waitForEvent("download"),
      page.locator(".export-tab").getByRole("button", { name: "Download GPX" }).click(),
    ]);
    expect(download.suggestedFilename()).toMatch(/^brouter-vibepacking-(?:\d+m|\d+\.\dkm)\.gpx$/);
    const stem = download.suggestedFilename().slice(0, -4);
    const gpx = fs.readFileSync(await download.path(), "utf8");
    expect(gpx).toContain("<trkpt ");
    expect(gpx).not.toContain("<wpt ");
    expect(serverRouteCalls).toBe(0);

    await page.getByRole("checkbox", { name: /Include turn instructions/ }).check();
    const [withTurns] = await Promise.all([
      page.waitForEvent("download"),
      page.locator(".export-tab").getByRole("button", { name: "Download GPX" }).click(),
    ]);
    expect(withTurns.suggestedFilename()).toBe(`${stem}-turns.gpx`);
    const withCues = fs.readFileSync(await withTurns.path(), "utf8");
    expect(withCues).toContain("<wpt ");
    expect(withCues.split("<trk>")[1]).toEqual(gpx.split("<trk>")[1]);

    await page.context().route("https://connect.garmin.com/**", route => route.fulfill({ body: "Import" }));
    const [garmin, tab] = await Promise.all([
      page.waitForEvent("download"),
      page.waitForEvent("popup"),
      page.getByRole("link", { name: /Garmin Connect/ }).click(),
    ]);
    await tab.close();
    expect(garmin.suggestedFilename()).toBe(`${stem}-garmin.gpx`);
    const course = fs.readFileSync(await garmin.path(), "utf8");
    expect(course.match(/<trkpt /g)).toHaveLength(gpx.match(/<trkpt /g).length);
    expect(course).not.toContain("<wpt ");
    expect(serverRouteCalls).toBe(0);

    // Verify offline custom .brf validation in Profile editor
    await nav.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Advanced profile" }).click();
    const intensity = page.locator(".param-item", { hasText: "gravel_intensity" }).locator("select");
    await expect(intensity).toHaveValue("1");
    await intensity.selectOption("2");
    await page.locator(".param-item", { hasText: "bikepacking_loaded" }).locator("input").check();
    await expect(page).toHaveURL(/profile:bikepacking_loaded=1/);
    await waitForRouteSummary(page);
    await page.getByRole("button", { name: "Edit .brf" }).click();
    const dialog = page.getByRole("dialog", { name: "Profile editor" });
    await expect(dialog).toBeVisible();
    const src = await dialog.getByLabel("Profile source").inputValue();
    expect(src).toContain("gravel_intensity");
    await dialog.getByLabel("Profile source").fill(`# offline wasm edit\n${src}`);
    await dialog.getByRole("button", { name: "Compile and apply" }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.locator(".custom-badge-row")).toContainText("custom_local_");
    await nav.getByRole("button", { name: "Export" }).click();
    await expect(page.getByRole("region", { name: "Share route" })).toContainText(
      "The link does not include your edited profile."
    );
    expect(serverRouteCalls).toBe(0);

    // A worker loss must invalidate pending replies, tiles and export handles.
    await waitForRouteSummary(page);
    await page.evaluate(() => {
      window.routingWorkers[0].dispatchEvent(
        new ErrorEvent("error", { message: "simulated crash", cancelable: true })
      );
    });
    await expect(page.locator("body")).toContainText("Load them again to continue.");
    await nav.getByRole("button", { name: "More" }).click();
    await page.locator(".more-links").getByRole("button", { name: "Offline routing" }).click();
    await expect(page.locator(".sidebar")).toContainText("Offline routing stopped");
    await expect(page.getByRole("button", { name: "Remove all files" })).toHaveCount(0);
    expect(await page.evaluate(() => window.workerStarts)).toBe(1);
    await rd5Input.setInputFiles([tileN50, tileN45]);
    await expect(page.locator(".sidebar")).toContainText("Loaded 2 files");
    expect(await page.evaluate(() => window.routingWorkers.length)).toBe(2);
    await waitForRouteSummary(page);
    expect(serverRouteCalls).toBe(0);
    tracker.assertNoErrors();
  });

  test("rejects damaged and truncated .rd5 tiles at upload and keeps the app usable", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "brouter-damaged-"));
    try {
      const damaged = path.join(tmpDir, "E5_N50.rd5");
      const buf = fs.readFileSync(tileN50);
      const fileIndex = [];
      for (let i = 0; i < 25; i++) {
        fileIndex.push(Number(buf.readBigUInt64BE(i * 8) & 0x0000_ffff_ffff_ffffn));
      }
      const tile = fileIndex.findIndex((end, i) => end > (i === 0 ? 200 : fileIndex[i - 1]));
      const tileStart = tile === 0 ? 200 : fileIndex[tile - 1];
      // Flip a byte in the first micro-tile payload (after the 4096-byte 32x32 sub-index).
      buf[tileStart + 4096 + 4] ^= 0xff;
      fs.writeFileSync(damaged, buf);
      const truncated = path.join(tmpDir, "E5_N45.rd5");
      fs.writeFileSync(truncated, fs.readFileSync(tileN45).subarray(0, 1000));

      await openApp(page);
      await openPlanner(page);
      const nav = page.getByRole("navigation", { name: "Planner" });
      await nav.getByRole("button", { name: "More" }).click();
      await page.getByRole("button", { name: "Offline routing" }).click();
      const rd5Input = page.locator('input[type="file"][accept=".rd5"]');

      await rd5Input.setInputFiles([damaged]);
      await expect(page.locator(".sidebar")).toContainText("E5_N50.rd5 was not loaded:");
      await expect(page.locator(".sidebar")).toContainText("corrupt .rd5 file");

      await rd5Input.setInputFiles([truncated]);
      await expect(page.locator(".sidebar")).toContainText("E5_N45.rd5 was not loaded:");
      await expect(page.locator(".sidebar")).toContainText("invalid .rd5 file");

      // Valid tiles still load and route offline after the rejected uploads.
      await page.route((url) => /^\/brouter(\/|$)/.test(url.pathname), (route) =>
        route.abort("blockedbyclient")
      );
      await rd5Input.setInputFiles([tileN50, tileN45]);
      await expect(page.locator(".sidebar")).toContainText("Loaded 2 files");
      await nav.getByRole("button", { name: "Plan", exact: true }).click();
      await page.getByLabel("Routing Profile").selectOption("vibepacking");
      await addWaypointByCoords(page, 50.002515, 8.720897, "A");
      await addWaypointByCoords(page, 49.99751, 8.723658, "B");
      const distM = parseDistanceMeters(await waitForRouteSummary(page));
      expect(distM).toBeGreaterThan(500);
      expect(distM).toBeLessThan(3000);
      tracker.assertNoErrors();
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});
