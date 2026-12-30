import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  downloadFrom,
  navTab,
  openApp,
  openPlanner,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const ROUTE_CALL = "**/brouter?**";

async function openExport(page) {
  await openPlanner(page);
  await navTab(page, "Export").click();
  await expect(page.locator(".planner-heading h1")).toHaveText("Export");
}

const mainButton = (page) => page.locator(".export-tab .primary");

/** Everything in the panel that would hand out a file. */
async function expectDownloads(page, enabled) {
  const buttons = [
    mainButton(page),
    ...["GeoJSON", "KML", "CSV"].map((name) => page.getByRole("button", { name, exact: true })),
  ];
  for (const button of buttons) await expect(button).toBeEnabled({ enabled });
  for (const app of [/Garmin Connect/, /komoot/, /Strava/]) {
    const link = page.getByRole("link", { name: app });
    await expect(link).toHaveAttribute("aria-disabled", String(!enabled));
    if (enabled) await expect(link).toHaveAttribute("href", /^https:/);
    else await expect(link).not.toHaveAttribute("href");
  }
}

test.describe("27 · Export tab and route link", () => {
  test("without a route the tab says what to do and offers no file", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page);
    await openExport(page);
    await expect(page.locator(".export-tab")).toContainText(
      "Set a start and a destination in Plan to download a route."
    );
    await expectDownloads(page, false);
    // A click on a greyed-out app must not open its site or save a file.
    let files = 0;
    page.on("download", () => files++);
    await page.getByRole("link", { name: /komoot/ }).click({ force: true });
    await page.waitForTimeout(300);
    expect(files).toBe(0);
    expect(page.context().pages()).toHaveLength(1);
    await expect(page.getByRole("button", { name: "Copy route link" })).toBeEnabled();
    tracker.assertNoErrors();
  });

  test("while a new route is calculated the panel stays still and gives out no old file", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    await openExport(page);
    await expect(mainButton(page)).toHaveText("Download GPX");
    await expectDownloads(page, true);
    const layout = () =>
      page.locator(".export-tab :is(button, .app-export, h2, p)").evaluateAll((els) =>
        els.map((el) => Math.round(el.getBoundingClientRect().top))
      );
    const before = await layout();

    let release;
    const held = new Promise((resolve) => (release = resolve));
    const hold = async (route) => {
      await held;
      await route.continue();
    };
    await page.route(ROUTE_CALL, hold);
    await page.evaluate(() => (location.hash += "&alt=1"));
    await expect(mainButton(page)).toHaveText("Calculating route…");
    await expectDownloads(page, false);
    await expect(page.locator(".bar-gpx")).toBeDisabled();
    expect(await layout()).toEqual(before);

    release();
    await expect(mainButton(page)).toHaveText("Download GPX");
    await expectDownloads(page, true);
    expect(await layout()).toEqual(before);
    const { filename } = await downloadFrom(page, "Download GPX");
    expect(filename).toMatch(/-alt-1\.gpx$/);
    tracker.assertNoErrors();
  });

  test("the bar button saves the same file as the panel and is left out on phones", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    const bar = page.getByRole("button", { name: "Download GPX" });
    const [plain] = await Promise.all([page.waitForEvent("download"), bar.click()]);
    expect(plain.suggestedFilename()).toMatch(/km\.gpx$|m\.gpx$/);

    await openExport(page);
    await page.getByRole("checkbox", { name: "Include turn instructions" }).check();
    const panel = await downloadFrom(page, "Download GPX");
    expect(panel.filename).toBe(plain.suggestedFilename().replace(".gpx", "-turns.gpx"));
    const [turns] = await Promise.all([
      page.waitForEvent("download"),
      page.locator(".bar-gpx").click(),
    ]);
    expect(turns.suggestedFilename()).toBe(panel.filename);

    // Totals and button share one row without overlapping, also with the planner open.
    for (const width of [769, 1024, 1280]) {
      await page.setViewportSize({ width, height: 800 });
      const boxes = await page
        .locator(".nav-stats > span, .bar-gpx")
        .evaluateAll((els) => els.map((el) => el.getBoundingClientRect().toJSON()));
      expect(boxes).toHaveLength(4);
      for (let i = 1; i < boxes.length; i++) {
        expect(boxes[i].left).toBeGreaterThanOrEqual(boxes[i - 1].right);
      }
      expect(boxes[3].right).toBeLessThanOrEqual(width);
    }
    await page.setViewportSize({ width: 390, height: 780 });
    await expect(page.locator(".bar-gpx")).toBeHidden();
    tracker.assertNoErrors();
  });

  test("a failed export shows the reason and saves nothing", async ({ page }) => {
    await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    await openExport(page);
    let files = 0;
    page.on("download", () => files++);
    await page.route("**/brouter?**format=gpx**", (route) =>
      route.fulfill({ status: 503, contentType: "text/html", body: "<html>Error</html>" })
    );
    await mainButton(page).click();
    await expect(page.getByRole("alert")).toContainText("The server is temporarily unavailable.");
    expect(files).toBe(0);
    await page.unroute("**/brouter?**format=gpx**");
    await downloadFrom(page, "Download GPX");
    await expect(page.getByRole("alert")).toHaveCount(0);
  });

  test("copies the route link, says so and names what the link leaves out", async ({
    page, context,
  }) => {
    const tracker = await setupPage(page);
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    await openExport(page);
    const share = page.getByRole("region", { name: "Share route" });
    await share.getByRole("button", { name: "Copy route link" }).click();
    await expect(share.getByRole("button", { name: "Link copied" })).toBeVisible();
    await expect(share.getByRole("status")).toHaveText("Link copied");
    expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(page.url());
    await expect(share.getByRole("button", { name: "Copy route link" })).toBeVisible();
    await expect(share).not.toContainText("does not include");

    const { a, b } = TEST_ROUTE;
    await page.locator('input[type="file"][accept*=".gpx"]').setInputFiles({
      name: "stage.gpx",
      mimeType: "application/gpx+xml",
      buffer: Buffer.from(
        `<gpx><trk><trkseg><trkpt lat="${a.lat}" lon="${a.lon}"/><trkpt lat="${b.lat}" lon="${b.lon}"/></trkseg></trk></gpx>`
      ),
    });
    await expect(page.locator(".gpx-ref-pill")).toBeVisible();
    await navTab(page, "Export").click();
    await expect(share).toContainText("The link does not include your imported GPX tracks.");
    tracker.assertNoErrors();
  });

  test("four tabs fit on one line at 320 px and are easy to tap", async ({ page }) => {
    const tracker = await setupPage(page);
    await page.setViewportSize({ width: 320, height: 640 });
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    await openExport(page);
    const tabs = await page
      .getByRole("navigation", { name: "Planner" })
      .getByRole("button")
      .evaluateAll((els) =>
        els.map((el) => ({
          top: el.getBoundingClientRect().top,
          height: el.getBoundingClientRect().height,
          fits: el.scrollWidth <= el.clientWidth,
        }))
      );
    expect(tabs).toHaveLength(4);
    for (const tab of tabs) {
      expect(tab.top).toBe(tabs[0].top);
      expect(tab.height).toBeGreaterThanOrEqual(44);
      expect(tab.fits).toBe(true);
    }
    const heights = await page
      .locator(".export-tab :is(button, .app-export)")
      .evaluateAll((els) => els.map((el) => el.getBoundingClientRect().height));
    expect(Math.min(...heights)).toBeGreaterThanOrEqual(44);
    const sidebar = page.locator("aside.sidebar");
    expect(await sidebar.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
    tracker.assertNoErrors();
  });
});
