import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { test, expect } from "@playwright/test";
import { navTab, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const segments = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../../../segments");
const files = ["E5_N50.rd5", "E5_N45.rd5"].map((name) => path.join(segments, name));
const DREIEICH = "#map=15/50.0000/8.7222&lonlats=8.720897,50.002515;8.723658,49.99751&profile=tretvieh";
const MUNICH = "#map=12/48.1370/11.5750&lonlats=11.57,48.137;11.6,48.15&profile=tretvieh";

const heading = (page) => page.locator(".planner-heading h1");
const status = (page) => page.locator(".offline-status");
const engine = (page, name) =>
  page.getByRole("group", { name: "Calculate routes" }).getByRole("button", { name });

test.describe("28 · Offline routing panel", () => {
  test("says what works offline and keeps the tables behind one heading", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page);
    await openPlanner(page);
    await navTab(page, "More").click();
    await page.getByRole("button", { name: "Offline routing" }).click();
    await expect(heading(page)).toHaveText("Offline routing");
    const panel = page.locator(".sidebar-scroll");
    await expect(panel).toContainText("The map pictures and the place search still need one");
    await expect(panel).toContainText("reloading the page removes the files");
    await expect(engine(page, "Online")).toHaveAttribute("aria-pressed", "true");
    await expect(engine(page, "On this device")).toHaveAttribute("aria-pressed", "false");

    await expect(page.locator(".data-table:visible")).toHaveCount(0);
    await page.getByText("Technical details").click();
    await expect(page.getByText(/Files on the server \(\d+\)/)).toBeVisible();
    await expect(page.locator(".data-table:visible").first()).toBeVisible();
    tracker.assertNoErrors();
  });

  test.describe("with files", () => {
    test.skip(!files.every(fs.existsSync), "Requires local Dreieich segments/*.rd5");

    for (const [name, selector, viewport] of [
      ["the header Import button", 'input[type="file"][accept*=".gpx"]', { width: 390, height: 780 }],
      ["the panel button", 'input[type="file"][accept=".rd5"]', { width: 1280, height: 800 }],
    ]) {
      test(`${name} confirms what was loaded and who calculates now`, async ({ page }) => {
        const tracker = await setupPage(page);
        await page.setViewportSize(viewport);
        await openApp(page, DREIEICH);
        await waitForRouteSummary(page);
        await openPlanner(page);
        if (selector.includes('=".rd5"')) {
          await navTab(page, "More").click();
          await page.getByRole("button", { name: "Offline routing" }).click();
        }
        await page.locator(selector).setInputFiles(files);
        await expect(heading(page)).toHaveText("Offline routing");
        await expect(status(page)).toBeInViewport();
        await expect(status(page)).toHaveText(
          /^Loaded 2 files \([\d.]+ KB\): E5_N50\.rd5, E5_N45\.rd5\. Routes are now calculated on this device\.$/
        );
        await expect(engine(page, "On this device")).toHaveAttribute("aria-pressed", "true");

        if (viewport.width < 768) {
          const heights = await page
            .locator(".offline-tab button:visible")
            .evaluateAll((els) => els.map((el) => el.getBoundingClientRect().height));
          expect(Math.min(...heights)).toBeGreaterThanOrEqual(44);
        }

        // A reload removes the files, as the panel says.
        await page.reload();
        await openPlanner(page);
        await navTab(page, "More").click();
        await page.getByRole("button", { name: "Offline routing" }).click();
        await expect(engine(page, "Online")).toHaveAttribute("aria-pressed", "true");
        await expect(status(page)).toBeEmpty();
        tracker.assertNoErrors();
      });
    }

    test("loading several files calculates the route once", async ({ page }) => {
      await setupPage(page);
      await page.addInitScript(() => {
        window.localRoutes = 0;
        const post = Worker.prototype.postMessage;
        Worker.prototype.postMessage = function (message, ...rest) {
          if (typeof message === "string" && message.includes('"preview":false')) window.localRoutes += 1;
          return post.call(this, message, ...rest);
        };
      });
      await openApp(page, DREIEICH);
      await waitForRouteSummary(page);
      const input = page.locator('input[type="file"][accept*=".gpx"]');
      await input.setInputFiles(files);
      for (const count of [1, 2]) {
        await expect(status(page)).toContainText("Routes are now calculated on this device.");
        await waitForRouteSummary(page);
        await page.waitForTimeout(300);
        expect(await page.evaluate(() => window.localRoutes)).toBe(count);
        // The second time the files are replaced while this device already calculates.
        if (count === 1) await input.setInputFiles(files);
      }
    });

    test("a file that fails while the panel is closed is reported on the map", async ({ page }) => {
      await setupPage(page);
      await openApp(page, DREIEICH);
      await waitForRouteSummary(page);
      await page.locator('input[type="file"][accept*=".gpx"]').setInputFiles(files);
      await expect(status(page)).toContainText("Loaded 2 files");
      const broken = { name: "E5_N55.rd5", mimeType: "application/octet-stream", buffer: Buffer.alloc(4096, 7) };
      const input = page.locator('input[type="file"][accept=".rd5"]');
      await input.setInputFiles(broken);
      await expect(status(page)).toContainText("E5_N55.rd5 was not loaded");
      await expect(page.getByRole("alert")).toHaveCount(0);

      // Closing the panel in the same moment, before the file has been checked.
      await page.evaluate(() => {
        const bytes = new Uint8Array(4096).fill(7);
        const files = new DataTransfer();
        files.items.add(new File([bytes], "E5_N55.rd5"));
        const input = document.querySelector('input[type="file"][accept=".rd5"]');
        input.files = files.files;
        input.dispatchEvent(new Event("change", { bubbles: true }));
        document.querySelector(".sidebar-close-btn").click();
      });
      await expect(page.getByRole("alert")).toContainText("E5_N55.rd5 was not loaded");
    });

    test("without a connection routes work, and a missing file is named", async ({ page, context }) => {
      await setupPage(page);
      await openApp(page, DREIEICH);
      await waitForRouteSummary(page);
      await page.locator('input[type="file"][accept*=".gpx"]').setInputFiles(files);
      await expect(status(page)).toContainText("Routes are now calculated on this device.");
      await context.setOffline(true);
      await page.evaluate(() => (location.hash += "&alt=1"));
      await waitForRouteSummary(page);
      await expect(page.getByRole("alert")).toHaveCount(0);

      await page.evaluate((hash) => (location.hash = hash), MUNICH);
      const alert = page.getByRole("alert");
      await expect(alert).toContainText(
        "This route needs E10_N45.rd5, which is not loaded on this device. Load it or switch to Online."
      );
      await page.locator(".sidebar-close-btn").click();
      await alert.getByRole("button", { name: "Offline routing" }).click();
      await expect(heading(page)).toHaveText("Offline routing");

      // Going back online needs no reload.
      await context.setOffline(false);
      await page.evaluate((hash) => (location.hash = hash), DREIEICH);
      await engine(page, "Online").click();
      // Nothing may still say that this device calculates.
      await expect(status(page)).toBeEmpty();
      await waitForRouteSummary(page);
      await expect(alert).toHaveCount(0);
    });
  });
});
