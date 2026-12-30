import { test, expect } from "@playwright/test";
import { openApp, openPlanner, setupPage } from "./helpers.mjs";

const WASM_RE = /\/brouter-ui-[^/]+_bg\.wasm(\?|$)/;
const JS_RE = /\/brouter-ui-[^/]+\.js(\?|$)/;

async function waitForShell(page) {
  await expect(page.locator("#boot-shell")).toBeVisible({ timeout: 10_000 });
  await expect(page.locator("#boot-status-text")).toHaveAttribute("role", "status");
  await expect(page.locator("#boot-status-text")).toContainText("Loading the route planner…");
}

async function visibleControls(page) {
  return page.evaluate(() =>
    [...document.querySelectorAll("#boot-shell *")]
      .filter((el) => el.offsetParent !== null)
      .filter(
        (el) =>
          el.matches("a[href],button,input,select,textarea,[tabindex]") ||
          el.tabIndex >= 0
      )
      .map((el) => `${el.tagName.toLowerCase()}#${el.id}`)
  );
}

test.describe("11 · Boot shell, early API and WASM recovery", () => {
  test("paints a plain HTML shell before WASM arrives and removes it cleanly on mount", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    let releaseWasm;
    const wasmSeen = new Promise((resolve) => {
      page.route(WASM_RE, async (route) => {
        resolve();
        await new Promise((r) => (releaseWasm = r));
        await route.continue().catch(() => {});
      });
    });

    await page.goto("/", { waitUntil: "commit" });
    await waitForShell(page);
    await expect(page.locator("#boot-status-text")).toHaveText("Loading the route planner…");
    await wasmSeen;
    const shell = await page.evaluate(() => {
      const el = document.getElementById("boot-shell");
      const style = getComputedStyle(el);
      const paint = performance.getEntriesByType("paint").find(
        (e) => e.name === "first-contentful-paint"
      );
      const text = el.innerText.replace(/\s+/g, " ").trim();
      return {
        bg: style.backgroundColor,
        font: style.fontFamily,
        brand: text.includes("BRouter.courses"),
        text,
        fcp: paint ? paint.startTime : null,
        fakeControls: el.querySelectorAll(
          ".boot-panel,.boot-searchbar,.boot-tools,.boot-zoom"
        ).length,
      };
    });
    expect(shell.bg).toBe("rgb(233, 238, 233)");
    expect(shell.font).toContain("Inter");
    expect(shell.brand).toBe(true);
    expect(shell.text).not.toContain("Planner");
    expect(shell.text).not.toContain("Search the map");
    expect(shell.text).not.toContain("Tools");
    expect(shell.fakeControls).toBe(0);
    expect(await visibleControls(page)).toEqual([]);
    expect(shell.fcp).not.toBeNull();
    expect(shell.fcp).toBeLessThan(5000);
    await expect(page.locator(".planner-launch")).toHaveCount(0);

    releaseWasm();
    await page.waitForSelector(".planner-launch", { state: "visible", timeout: 30_000 });
    await expect(page.locator("#boot-shell")).toHaveCount(0);
    await expect(page.locator(".app-shell")).toHaveCount(1);
    await openPlanner(page);
    await expect(page.locator("aside.sidebar")).toBeVisible();
    tracker.assertNoErrors();
  });

  test("requests profiles and segments once with the HTML and uses those responses", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    const counts = { profiles: 0, segments: 0 };
    page.on("request", (req) => {
      const path = new URL(req.url()).pathname;
      if (path === "/api/profiles") counts.profiles += 1;
      if (path === "/api/segments") counts.segments += 1;
    });
    await openApp(page);
    await expect(page.locator(".nav-profile-select option")).toHaveText([
      "Tretvieh · Bike",
      "Fastbike · Bike",
      "Gravel · Bike",
      "Vibepacking · Bike",
    ]);
    expect(counts).toEqual({ profiles: 1, segments: 1 });
    tracker.assertNoErrors();
  });

  test("falls back without breaking when /api returns HTTP or decode errors", async ({ page }) => {
    await setupPage(page);
    await page.route("**/api/profiles", (route) =>
      route.fulfill({
        status: 200,
        contentType: "text/html",
        body: "<!doctype html><title>Hosting</title>",
      })
    );
    await page.route("**/api/segments", (route) => route.fulfill({ status: 404, body: "not found" }));
    const counts = { profiles: 0, segments: 0 };
    page.on("request", (req) => {
      const path = new URL(req.url()).pathname;
      if (path === "/api/profiles") counts.profiles += 1;
      if (path === "/api/segments") counts.segments += 1;
    });
    await openApp(page);
    await expect(page.locator(".nav-profile-select option").first()).toBeAttached();
    expect(await page.locator(".nav-profile-select option").count()).toBeGreaterThanOrEqual(3);
    expect(counts).toEqual({ profiles: 1, segments: 1 });
    await page.locator("#brouter-map").click({ position: { x: 300, y: 200 } });
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(1);
  });

  test("retries a dropped WASM download automatically and mounts once", async ({ page }) => {
    await setupPage(page);
    let wasmRequests = 0;
    await page.route(WASM_RE, async (route) => {
      wasmRequests += 1;
      if (wasmRequests === 1) await route.abort("connectionreset");
      else await route.continue();
    });
    const pageErrors = [];
    page.on("pageerror", (err) => pageErrors.push(err.message));

    await page.goto("/", { waitUntil: "commit" });
    await page.waitForSelector(".planner-launch", { state: "visible", timeout: 30_000 });
    await expect(page.locator("#boot-shell")).toHaveCount(0);
    await expect(page.locator(".app-shell")).toHaveCount(1);
    expect(wasmRequests).toBeGreaterThanOrEqual(2);
    expect(pageErrors).toEqual([]);
  });

  test("retries a dropped JS module request automatically", async ({ page }) => {
    await setupPage(page);
    let jsFailures = 0;
    await page.route(JS_RE, async (route) => {
      if (jsFailures === 0) {
        jsFailures += 1;
        await route.abort("connectionreset");
      } else {
        await route.continue();
      }
    });
    await page.goto("/", { waitUntil: "commit" });
    await page.waitForSelector(".planner-launch", { state: "visible", timeout: 30_000 });
    await expect(page.locator("#boot-shell")).toHaveCount(0);
    await expect(page.locator(".app-shell")).toHaveCount(1);
    expect(jsFailures).toBe(1);
  });

  test("loads failed stylesheets and map scripts again before it mounts", async ({ page }) => {
    await setupPage(page);
    const failedOnce = new Set();
    await page.route(/(\.css|\/leaflet\.js|\/map-[^/]+\.js)(\?|$)/, async (route) => {
      const path = new URL(route.request().url()).pathname;
      if (failedOnce.has(path)) return route.continue();
      failedOnce.add(path);
      return route.abort("connectionreset");
    });
    await openApp(page);
    await expect(page.locator("#boot-shell")).toHaveCount(0);
    expect(failedOnce.size).toBe(4);
    // Both stylesheets apply: the map fills the window and Leaflet positions its panes.
    const layout = await page.evaluate(() => ({
      map: document.querySelector(".leaflet-container").getBoundingClientRect().height,
      pane: getComputedStyle(document.querySelector(".leaflet-pane")).position,
      window: innerHeight,
    }));
    expect(layout.map).toBeGreaterThan(layout.window / 2);
    expect(layout.pane).toBe("absolute");
  });

  test("shows an error with only Try again after repeated failures, then recovers", async ({
    page,
  }) => {
    await setupPage(page);
    let failing = true;
    let wasmRequests = 0;
    await page.route(WASM_RE, async (route) => {
      wasmRequests += 1;
      if (failing) await route.abort("connectionreset");
      else await route.continue();
    });
    await page.goto("/", { waitUntil: "commit" });
    const retry = page.locator("#boot-retry");
    await expect(retry).toBeVisible({ timeout: 15_000 });
    await expect(page.locator("#boot-status-text")).toContainText(
      "Couldn't load the route planner"
    );
    await expect(retry).toHaveText("Try again");
    await expect(page.locator(".app-shell")).toHaveCount(0);
    expect(wasmRequests).toBe(4);
    expect(await visibleControls(page)).toEqual(["button#boot-retry"]);
    const errorStyle = await page.locator("#boot-status").evaluate((el) => {
      const s = getComputedStyle(el);
      return { radius: s.borderRadius, bg: s.backgroundColor };
    });
    expect(errorStyle).toEqual({ radius: "7px", bg: "rgb(255, 243, 244)" });

    failing = false;
    await retry.click();
    await page.waitForSelector(".planner-launch", { state: "visible", timeout: 15_000 });
    await expect(page.locator("#boot-shell")).toHaveCount(0);
    await expect(page.locator(".app-shell")).toHaveCount(1);
    expect(wasmRequests).toBe(5);
  });

  test("retries immediately when the browser reports online", async ({ page }) => {
    await setupPage(page);
    let failing = true;
    await page.route(WASM_RE, async (route) => {
      if (failing) await route.abort("internetdisconnected");
      else await route.continue();
    });
    await page.goto("/", { waitUntil: "commit" });
    await expect(page.locator("#boot-shell")).toBeVisible({ timeout: 10_000 });
    await page.waitForTimeout(150);
    failing = false;
    const onlineAt = Date.now();
    await page.evaluate(() => window.dispatchEvent(new Event("online")));
    await page.waitForSelector(".planner-launch", { state: "visible", timeout: 5_000 });
    expect(Date.now() - onlineAt).toBeLessThan(4_000);
    await expect(page.locator("#boot-shell")).toHaveCount(0);
  });

  test("fetches profiles again after an offline start and online recovery", async ({ page }) => {
    await setupPage(page);
    let online = false;
    let profileRequests = 0;
    let segmentRequests = 0;
    await page.route("**/api/profiles", async (route) => {
      profileRequests += 1;
      if (!online) return route.abort("internetdisconnected");
      if (profileRequests === 2) {
        return route.fulfill({
          json: [
            {
              name: "tretvieh",
              valid_for_bikes: true,
              valid_for_cars: false,
              valid_for_foot: false,
              params: [],
            },
          ],
        });
      }
      return route.continue();
    });
    await page.route("**/api/segments", async (route) => {
      segmentRequests += 1;
      if (!online) return route.abort("internetdisconnected");
      return route.continue();
    });
    let wasmFailing = true;
    await page.route(WASM_RE, async (route) => {
      if (wasmFailing) await route.abort("internetdisconnected");
      else await route.continue();
    });
    const pageErrors = [];
    page.on("pageerror", (err) => pageErrors.push(err.message));

    await page.goto("/", { waitUntil: "commit" });
    await expect(page.locator("#boot-shell")).toBeVisible({ timeout: 10_000 });
    await page.waitForTimeout(150);
    online = true;
    wasmFailing = false;
    await page.evaluate(() => window.dispatchEvent(new Event("online")));
    await page.waitForSelector(".planner-launch", { state: "visible", timeout: 10_000 });
    await expect(page.locator(".nav-profile-select option")).toHaveText(["Tretvieh · Bike"]);
    expect(profileRequests).toBe(2);
    expect(segmentRequests).toBe(2);
    expect(pageErrors).toEqual([]);
  });
});
