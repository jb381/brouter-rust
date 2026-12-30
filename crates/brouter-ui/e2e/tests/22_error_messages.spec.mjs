import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, setupPage, waitForRouteSummary } from "./helpers.mjs";

const ROUTE_CALL = /\/brouter\?/;
const MESSAGE = "temporarily unavailable";

const failRouting = (page) =>
  page.route(ROUTE_CALL, (route) =>
    route.fulfill({ status: 503, contentType: "text/html", body: "<h1>Service Unavailable</h1>" })
  );

/** The visible error. Fails unless the message shows exactly once. */
async function onlyError(page) {
  await expect(page.getByText(MESSAGE).filter({ visible: true })).toHaveCount(1);
  const alert = page.getByRole("alert").filter({ visible: true });
  await expect(alert).toHaveCount(1);
  await expect(alert).toContainText(MESSAGE);
  return alert;
}

function overlapArea(a, b) {
  const width = Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x);
  const height = Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y);
  return Math.max(0, width) * Math.max(0, height);
}

async function expectLargeButtons(alert) {
  for (const button of await alert.getByRole("button").all()) {
    const box = await button.boundingBox();
    expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(43.9);
  }
}

test.describe("on a phone", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 320, height: 640 } });

  test("one error follows from the map into the planner and stays reachable", async ({ page }) => {
    await setupPage(page);
    await failRouting(page);
    await openApp(page, TEST_ROUTE.hash);
    await expectLargeButtons(await onlyError(page));

    await page.getByRole("button", { name: "Open planner" }).tap();
    const alert = await onlyError(page);
    await expectLargeButtons(alert);
    await page.locator(".sidebar-scroll").evaluate((el) => el.scrollTo(0, el.scrollHeight));
    await expect(alert).toBeInViewport({ ratio: 1 });

    await page.unroute(ROUTE_CALL);
    await alert.getByRole("button", { name: "Retry" }).tap();
    await expect(page.getByRole("alert").filter({ visible: true })).toHaveCount(0);
    await page.getByRole("button", { name: "Close panel" }).tap();
    await waitForRouteSummary(page);
  });

  test("closing the error in the planner closes it everywhere", async ({ page }) => {
    await setupPage(page);
    await failRouting(page);
    await openApp(page, TEST_ROUTE.hash);
    await page.getByRole("button", { name: "Open planner" }).tap();
    await (await onlyError(page)).getByRole("button", { name: "Dismiss error" }).tap();
    await expect(page.getByText(MESSAGE)).toHaveCount(0);
    await page.getByRole("button", { name: "Close panel" }).tap();
    await expect(page.getByRole("alert")).toHaveCount(0);
  });

  test("a failed race leg is not reported a second time in its card", async ({ page }) => {
    await setupPage(page);
    await failRouting(page);
    await openApp(page);
    await page.locator('input[type="file"][accept*=".rd5"][accept*=".gpx"]').setInputFiles(
      [TEST_ROUTE.a, TEST_ROUTE.b].map(({ lat, lon }, i) => ({
        name: `${i + 1}.gpx`,
        mimeType: "application/gpx+xml",
        buffer: Buffer.from(`<gpx><trk><trkseg>
          <trkpt lat="${lat}" lon="${lon}"/><trkpt lat="${lat}" lon="${lon + 0.0001}"/>
        </trkseg></trk></gpx>`),
      }))
    );
    await page.getByRole("button", { name: "Plan", exact: true }).last().tap();
    const alert = await onlyError(page);
    // Closing the message leaves the reason on the leg that failed.
    await alert.getByRole("button", { name: "Dismiss error" }).tap();
    await expect(page.locator(".leg-error-msg")).toContainText(MESSAGE);

    // Routing all legs sums up. The open leg still says why it failed.
    await page.getByRole("button", { name: "Route all legs" }).tap();
    await expect(page.getByRole("alert").filter({ visible: true })).toContainText(
      "1 free leg(s) could not be routed. See the error on each leg."
    );
    await expect(page.locator(".leg-error-msg")).toHaveText([new RegExp(MESSAGE)]);
  });
});

for (const [width, height] of [[320, 640], [390, 780], [640, 360], [1024, 500], [1280, 800]]) {
  test(`a failed round trip leaves its form uncovered at ${width}x${height}`, async ({ page }) => {
    await setupPage(page);
    await page.setViewportSize({ width, height });
    await failRouting(page);
    await openApp(page);
    await page.getByRole("button", { name: "Tools", exact: true }).click();
    await page.getByRole("button", { name: "Plan a round trip" }).click();
    const form = page.locator(".roundtrip-popover");
    await form.locator("button.primary").click();

    const alert = await onlyError(page);
    await expect(form).toBeVisible();
    await expect(alert).toBeInViewport({ ratio: 1 });
    expect(overlapArea(await alert.boundingBox(), await form.boundingBox())).toBe(0);
    if (width <= 768 || height <= 560) await expectLargeButtons(alert);
    await alert.getByRole("button", { name: "Dismiss error" }).click();
    await expect(alert).toHaveCount(0);
  });
}

test("a short window beside the map shows the error once", async ({ page }) => {
  await setupPage(page);
  await page.setViewportSize({ width: 1024, height: 500 });
  await failRouting(page);
  await openApp(page, TEST_ROUTE.hash);
  await page.getByRole("button", { name: "Open planner" }).click();
  await onlyError(page);
});
