import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  openApp,
  openPlanner,
  parseDistanceMeters,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const ROUTE_CALL = /\/brouter\?/;

const routeSummary = async (page) =>
  ((await page.locator(".nav-stat-strong").textContent().catch(() => "")) || "").trim();

async function waitSummary(page, expected, timeout = 20_000) {
  await expect.poll(() => routeSummary(page), { timeout }).toBe(expected);
  await expect(page.locator(".map-loading-pill")).toHaveCount(0);
}

// On the small CI map, alternatives and profiles can produce the same route. Give each request
// URL its own length so the summary always tells which route is shown.
async function labelRoutes(page) {
  const lengths = new Map();
  await page.route(ROUTE_CALL, async (route) => {
    const url = route.request().url();
    if (!lengths.has(url)) lengths.set(url, 2000 + lengths.size * 500);
    try {
      const response = await route.fetch();
      const json = await response.json();
      json.features[0].properties["track-length"] = String(lengths.get(url));
      await route.fulfill({ response, json });
    } catch {
      await route.abort().catch(() => {});
    }
  });
}

function countProfileRequests(page, predicate) {
  const state = { count: 0 };
  const handler = (req) => {
    if (req.url().includes("/brouter?") && predicate(new URL(req.url()).searchParams)) {
      state.count += 1;
    }
  };
  page.on("request", handler);
  state.stop = () => page.off("request", handler);
  return state;
}

test.describe("11 · Route cache reuse & invalidation", () => {
  test("reuses finished routes for alternatives, profile changes and undo/redo", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await labelRoutes(page);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    const initialSummary = await routeSummary(page);
    await openPlanner(page);

    // Each alternative is requested once, then switching back to either is a cache hit.
    const alt1Response = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("alternativeidx=1")
    );
    await page.getByRole("button", { name: "Alt 1" }).click();
    expect((await alt1Response).status()).toBe(200);
    await waitForRouteSummary(page);
    const alt1Summary = await routeSummary(page);
    expect(alt1Summary).not.toBe(initialSummary);

    const mainRequests = countProfileRequests(page, (p) => p.get("alternativeidx") === "0");
    await page.getByRole("button", { name: "Main route" }).click();
    await waitSummary(page, initialSummary);
    expect(mainRequests.count).toBe(0);
    // Clicking the already active alternative must be a complete no-op.
    await page.getByRole("button", { name: "Main route" }).click();
    await waitSummary(page, initialSummary);
    expect(mainRequests.count).toBe(0);
    mainRequests.stop();

    // Alt 1 was loaded before, so revisiting it is also a cache hit.
    const altBackRequests = countProfileRequests(page, (p) => p.get("alternativeidx") === "1");
    await page.getByRole("button", { name: "Alt 1" }).click();
    await waitSummary(page, alt1Summary);
    expect(altBackRequests.count).toBe(0);
    altBackRequests.stop();
    await page.getByRole("button", { name: "Main route" }).click();
    await waitSummary(page, initialSummary);

    // Profile change and back reuses the cached route.
    const picker = page.locator(".nav-profile-select");
    const fastbikeResponse = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("profile=fastbike")
    );
    await picker.selectOption("fastbike");
    expect((await fastbikeResponse).status()).toBe(200);
    await waitForRouteSummary(page);
    const fastbikeSummary = await routeSummary(page);
    expect(fastbikeSummary).not.toBe(initialSummary);
    const backRequests = countProfileRequests(page, (p) => p.get("profile") === "tretvieh");
    await picker.selectOption("tretvieh");
    await waitSummary(page, initialSummary);
    expect(backRequests.count).toBe(0);
    backRequests.stop();

    // Build five history states (each cached), then undo/redo across them.
    const summaries = [initialSummary];
    for (let i = 0; i < 5; i += 1) {
      const previous = await routeSummary(page);
      await page.locator("#brouter-map").click({
        position: { x: 620 + i * 18, y: 330 + i * 16 },
      });
      await expect.poll(() => routeSummary(page)).not.toBe(previous);
      await expect(page.locator(".map-loading-pill")).toHaveCount(0);
      summaries.push(await routeSummary(page));
    }

    const undoRequests = countProfileRequests(page, () => true);
    for (let i = 0; i < 5; i += 1) {
      await page.getByTitle("Undo (Ctrl+Z)").click();
      await page.waitForTimeout(120);
    }
    await waitSummary(page, summaries[0]);
    expect(undoRequests.count).toBe(0);

    for (let i = 0; i < 5; i += 1) {
      await page.getByTitle("Redo (Ctrl+Shift+Z)").click();
      await page.waitForTimeout(120);
    }
    await waitSummary(page, summaries[summaries.length - 1]);
    expect(undoRequests.count).toBe(0);
    undoRequests.stop();

    tracker.assertNoErrors();
  });

  test("a request for a newer route cannot overwrite a cached route selected afterwards", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    const mainSummary = await routeSummary(page);
    await openPlanner(page);

    let release;
    const held = new Promise((resolve) => {
      release = resolve;
    });
    let heldRequests = 0;
    const holdFastbike = async (route) => {
      if (route.request().url().includes("profile=fastbike")) {
        heldRequests += 1;
        await held;
        await route.continue().catch(() => {});
      } else {
        await route.continue().catch(() => {});
      }
    };
    await page.route(ROUTE_CALL, holdFastbike);

    const picker = page.locator(".nav-profile-select");
    await picker.selectOption("fastbike");
    await expect.poll(() => heldRequests).toBe(1);
    await expect(page.locator(".map-loading-pill")).toBeVisible();

    // Going back to the cached tretvieh route aborts fastbike and shows tretvieh immediately.
    await picker.selectOption("tretvieh");
    await waitSummary(page, mainSummary);
    expect(await routeSummary(page)).toBe(mainSummary);

    release();
    await page.waitForTimeout(400);
    await page.unroute(ROUTE_CALL, holdFastbike);
    expect(await routeSummary(page)).toBe(mainSummary);
    await expect(page.locator(".map-error-toast")).toHaveCount(0);
    await expect(page.locator(".map-loading-pill")).toHaveCount(0);
    tracker.assertNoErrors();
  });

  test("offline after the first answers still shows routes that were already loaded", async ({
    page,
    context,
  }) => {
    const tracker = await setupPage(page);
    await labelRoutes(page);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    const mainSummary = await routeSummary(page);
    await openPlanner(page);

    const alt1Response = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("alternativeidx=1")
    );
    await page.getByRole("button", { name: "Alt 1" }).click();
    expect((await alt1Response).status()).toBe(200);
    await waitForRouteSummary(page);
    const alt1Summary = await routeSummary(page);
    expect(alt1Summary).not.toBe(mainSummary);

    await page.unroute(ROUTE_CALL);
    await context.setOffline(true);
    const requests = countProfileRequests(page, () => true);
    await page.getByRole("button", { name: "Main route" }).click();
    await waitSummary(page, mainSummary);
    await page.getByRole("button", { name: "Alt 1" }).click();
    await waitSummary(page, alt1Summary);
    expect(requests.count).toBe(0);
    await expect(page.locator(".map-error-toast")).toHaveCount(0);
    requests.stop();

    // An unknown route cannot be loaded offline, but cached routes remain usable.
    await page.getByRole("button", { name: "Alt 2" }).click();
    await expect(page.locator(".map-error-toast")).toBeVisible();
    await page.getByRole("button", { name: "Main route" }).click();
    await waitSummary(page, mainSummary);
    await expect(page.locator(".map-error-toast")).toHaveCount(0);
    await context.setOffline(false);
    // Failed requests while offline are expected; any other browser error still fails.
    tracker.errors.splice(
      0,
      tracker.errors.length,
      ...tracker.errors.filter((e) => !e.includes("net::ERR_INTERNET_DISCONNECTED"))
    );
    tracker.assertNoErrors();
  });

  test("re-uploading a custom profile under the same id routes with the new profile", async ({
    page,
    request,
  }) => {
    const tracker = await setupPage(page);
    const customId = "custom_e2e_route_cache";
    const slowProfile = await (await request.get("/api/profiles/tretvieh")).text();
    const fastProfile = await (await request.get("/api/profiles/fastbike")).text();
    expect(slowProfile).toContain("---context:way");
    expect(fastProfile).toContain("---context:way");
    let upload = await request.post(`/brouter/profile/${customId}`, {
      data: slowProfile,
      headers: { "Content-Type": "text/plain; charset=utf-8" },
    });
    expect(await upload.json()).toEqual({ profileid: customId });

    const hash =
      `#map=${TEST_ROUTE.zoom}/${TEST_ROUTE.mid.lat}/${TEST_ROUTE.mid.lon}` +
      `&lonlats=${TEST_ROUTE.a.lon},${TEST_ROUTE.a.lat};${TEST_ROUTE.b.lon},${TEST_ROUTE.b.lat}` +
      `&profile=${customId}`;
    // The cost differs between the two profiles even where the small CI map has only one route.
    const cost = async (response) => (await response.json()).features[0].properties.cost;
    const directUrl =
      `/brouter?lonlats=${TEST_ROUTE.a.lon},${TEST_ROUTE.a.lat}|${TEST_ROUTE.b.lon},${TEST_ROUTE.b.lat}` +
      `&profile=${customId}&alternativeidx=0&format=geojson&timode=0`;
    const costBefore = await cost(await request.get(directUrl));
    await openApp(page, hash);
    await waitForRouteSummary(page);
    await openPlanner(page);

    upload = await request.post(`/brouter/profile/${customId}`, {
      data: fastProfile,
      headers: { "Content-Type": "text/plain; charset=utf-8" },
    });
    expect(await upload.json()).toEqual({ profileid: customId });

    // Reverse then undo returns to the exact initial URL while the profile changed on the server.
    const reverseResponse = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes(`profile=${customId}`)
    );
    await page.getByRole("button", { name: "Reverse" }).click();
    expect((await reverseResponse).status()).toBe(200);
    await waitForRouteSummary(page);

    const undoResponse = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes(`profile=${customId}`)
    );
    await page.getByTitle("Undo (Ctrl+Z)").click();
    expect((await undoResponse).status()).toBe(200);
    expect(await cost(await undoResponse)).not.toBe(costBefore);
    await waitForRouteSummary(page);
    const after = parseDistanceMeters(await routeSummary(page));
    const expected = await request.get(directUrl);
    const trackLength = Number(
      (await expected.json()).features?.[0]?.properties?.["track-length"]
    );
    expect(Math.abs(after - trackLength)).toBeLessThanOrEqual(15);

    tracker.assertNoErrors();
  });

  test("uploading a custom profile clears cached server routes", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await waitForRouteSummary(page);
    await openPlanner(page);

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
    const original = await textarea.inputValue();

    const customRoute = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("profile=custom_")
    );
    await textarea.fill(`# route cache invalidation test\n${original}`);
    await dialog.getByRole("button", { name: "Compile and apply" }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.locator(".custom-badge-row")).toContainText("Active: custom_");
    expect((await customRoute).status()).toBe(200);
    await waitForRouteSummary(page);

    // Cache was cleared by the upload, so switching back to the earlier URL asks the server.
    const restoredRoute = page.waitForResponse(
      (r) =>
        r.url().includes("/brouter?") &&
        r.url().includes("profile=tretvieh") &&
        r.url().includes("alternativeidx=0")
    );
    await page.locator(".custom-badge-row button", { hasText: "Reset" }).click();
    expect((await restoredRoute).status()).toBe(200);
    await waitForRouteSummary(page);
    tracker.assertNoErrors();
  });
});
