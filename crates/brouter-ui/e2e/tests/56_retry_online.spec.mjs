import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const ROUTE_CALL = /\/brouter\?/;
const alert = (page) => page.getByRole("alert").filter({ visible: true });
const retry = (page) => alert(page).getByRole("button", { name: "Retry" });

/** Counts route requests. A preview only accompanies a request that takes long. */
function countRoutes(page) {
  const calls = [];
  page.on("request", (req) => {
    if (ROUTE_CALL.test(req.url()) && !req.url().includes("preview=1")) calls.push(req.url());
  });
  return calls;
}

/**
 * The app reacts before the next frame. Its route request, if there is one, is therefore sent
 * and counted before the answer to the request made here.
 */
const connectionReturns = (page) =>
  page.evaluate(async () => {
    window.dispatchEvent(new Event("online"));
    for (let i = 0; i < 2; i += 1) await new Promise(requestAnimationFrame);
    await fetch("/api/version");
  });

/** Two stops whose route got lost with the connection. */
async function loseConnection(page) {
  await setupPage(page);
  await page.route(ROUTE_CALL, (route) => route.abort("internetdisconnected"));
  await openApp(page, TEST_ROUTE.hash);
  await expect(retry(page)).toBeVisible();
}

test("the missing route is calculated once when the connection returns", async ({ page, context }) => {
  await setupPage(page);
  await openApp(page, TEST_ROUTE.hash);
  await waitForRouteSummary(page);
  await openPlanner(page);
  await context.setOffline(true);
  await page.getByRole("button", { name: "Alt 1" }).click();
  await expect(retry(page)).toBeVisible();

  const calls = countRoutes(page);
  await context.setOffline(false);
  await waitForRouteSummary(page);
  await expect(alert(page)).toHaveCount(0);
  await connectionReturns(page);
  expect(calls).toHaveLength(1);
  expect(calls[0]).toContain("alternativeidx=1");
});

test("a running request is left alone, also while the old message still shows", async ({ page }) => {
  await loseConnection(page);
  await page.unroute(ROUTE_CALL);
  let release;
  const held = new Promise((resolve) => (release = resolve));
  await page.route(ROUTE_CALL, async (route) => {
    await held;
    await route.continue().catch(() => {});
  });
  const calls = countRoutes(page);
  await openPlanner(page);
  await page.getByRole("button", { name: "Alt 1" }).click();
  await expect.poll(() => calls.length).toBe(1);
  await expect(retry(page)).toBeVisible();
  await connectionReturns(page);
  expect(calls).toHaveLength(1);
  release();
  await waitForRouteSummary(page);
});

test("other errors and a closed message stay as they are", async ({ page }) => {
  await loseConnection(page);
  const calls = countRoutes(page);
  await alert(page).getByRole("button", { name: "Dismiss error" }).click();
  await connectionReturns(page);
  expect(calls).toHaveLength(0);

  await page.unroute(ROUTE_CALL);
  await page.route(ROUTE_CALL, (route) => route.fulfill({ status: 400, body: "no track found" }));
  await openPlanner(page);
  await page.getByRole("button", { name: "Alt 1" }).click();
  await expect(alert(page)).toContainText("no track found");
  expect(calls).toHaveLength(1);
  await connectionReturns(page);
  expect(calls).toHaveLength(1);
  await expect(alert(page)).toContainText("no track found");
});

test("a failed round trip beside a finished route is not replaced", async ({ page }) => {
  await setupPage(page);
  await openApp(page, TEST_ROUTE.hash);
  await waitForRouteSummary(page);
  await openPlanner(page);
  await page.route(ROUTE_CALL, (route) => route.abort("internetdisconnected"));
  await page.getByRole("button", { name: "Create round trip" }).click();
  await page.locator(".roundtrip-popover button.primary").click();
  await expect(alert(page)).toContainText("Could not reach the server");
  // The message has no Retry here, so nothing is repeated by itself either.
  await expect(retry(page)).toHaveCount(0);

  const calls = countRoutes(page);
  await connectionReturns(page);
  expect(calls).toHaveLength(0);
  await expect(alert(page)).toContainText("Could not reach the server");
  await expect(page.locator(".roundtrip-popover")).toBeVisible();
});

test("typed text and the keyboard focus in the stop list survive", async ({ page }) => {
  await loseConnection(page);
  await openPlanner(page);
  const add = page.getByLabel("Add a stop");
  await add.fill("market");
  const remove = page.locator(".wpt-row").last().getByRole("button", { name: /^Remove/ });
  await remove.focus();

  await page.unroute(ROUTE_CALL);
  await connectionReturns(page);
  await waitForRouteSummary(page);
  await expect(add).toHaveValue("market");
  await expect(remove).toBeFocused();
});

test("a stop can still be dropped when the connection returns during the drag", async ({ page }) => {
  await loseConnection(page);
  await openPlanner(page);
  const stops = page.locator(".wpt-row .wpt-jump");
  const names = await stops.allInnerTexts();
  const [from, to] = [await stops.first().boundingBox(), await stops.last().boundingBox()];
  await page.mouse.move(from.x + from.width / 2, from.y + from.height / 2);
  await page.mouse.down();
  await page.mouse.move(to.x + to.width / 2, to.y + to.height / 2, { steps: 5 });
  await expect(page.locator(".wpt-row.wpt-dragging")).toHaveCount(1);

  await page.unroute(ROUTE_CALL);
  await connectionReturns(page);
  await waitForRouteSummary(page);
  await expect(page.locator(".wpt-row.wpt-dragging")).toHaveCount(1);
  await page.mouse.up();
  const coords = (text) => text.split("\n").at(-1);
  await expect
    .poll(async () => (await stops.allInnerTexts()).map(coords))
    .toEqual(names.map(coords).reverse());
});

test("a free leg between race segments gets its route back", async ({ page }) => {
  await setupPage(page);
  await page.route(ROUTE_CALL, (route) => route.abort("internetdisconnected"));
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
  await page.getByRole("button", { name: "Plan", exact: true }).last().click();
  await expect(retry(page)).toBeVisible();
  const add = page.getByLabel("Add a stop");
  await add.fill("market");

  await page.unroute(ROUTE_CALL);
  const calls = countRoutes(page);
  await connectionReturns(page);
  await waitForRouteSummary(page);
  await expect(alert(page)).toHaveCount(0);
  await expect(page.locator(".leg-error-msg")).toHaveCount(0);
  expect(calls).toHaveLength(1);
  await expect(add).toHaveValue("market");
  await expect(add).toBeFocused();
});
