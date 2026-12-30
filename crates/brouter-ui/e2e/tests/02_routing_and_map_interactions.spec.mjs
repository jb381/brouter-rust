import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  addWaypointByCoords,
  openApp,
  openPlanner,
  parseDistanceMeters,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

const START_A = TEST_ROUTE.a;
const END_B = TEST_ROUTE.b;

test.describe("02 · Routing, Profiles, Alternatives, Direct Legs & Undo/Redo", () => {
  test("plans a route via coordinate search, renders Leaflet layers, and displays stats & breakdowns", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page);
    await openPlanner(page);

    await addWaypointByCoords(page, START_A.lat, START_A.lon, "A");
    await expect(page.locator(".stops .wpt-row")).toHaveCount(1);
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(1);

    await addWaypointByCoords(page, END_B.lat, END_B.lon, "B");
    await expect(page.locator(".stops .wpt-row")).toHaveCount(2);
    await expect(page.locator(".brouter-wpt-icon")).toHaveCount(2);

    const distText = await waitForRouteSummary(page);
    const distM = parseDistanceMeters(distText);
    expect(distM).toBeGreaterThan(TEST_ROUTE.minDistM);
    expect(distM).toBeLessThan(TEST_ROUTE.maxDistM);

    await expect(page.locator("#planner").getByRole("button", { name: "Create round trip" })).toBeVisible();
    await expect(page.getByRole("button", { name: "Main route" })).toHaveAttribute("aria-pressed", "true");

    // Compact route stats & route summary breakdowns rendered
    await expect(page.locator(".nav-stats")).toBeVisible();
    await expect(page.locator(".breakdown-block")).toHaveCount(2);
    await expect(page.locator(".leaflet-overlay-pane canvas").first()).toBeVisible();

    tracker.assertNoErrors();
  });

  test("switching activity profiles recalculates distinct routes", async ({ page }) => {
    const tracker = await setupPage(page);
    const signature = (resp) => {
      const props = resp.features?.[0]?.properties ?? {};
      return `${props["track-length"]}|${props["total-time"]}|${props.cost}`;
    };
    const initialResponse = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("profile=tretvieh")
    );
    await openApp(page, TEST_ROUTE.hash);
    await openPlanner(page);

    const initialSummary = (await page.locator(".nav-stat-strong").textContent())?.trim();
    const initialDist = parseDistanceMeters(await waitForRouteSummary(page));
    expect(initialDist).toBeGreaterThan(TEST_ROUTE.minDistM);
    const observedSignatures = new Set([signature(await (await initialResponse).json())]);

    const picker = page.locator(".nav-profile-select");
    for (const prof of ["fastbike", "gravel", "vibepacking"]) {
      const respPromise = page.waitForResponse(
        (r) => r.url().includes("/brouter?") && r.url().includes(`profile=${prof}`)
      );
      await picker.selectOption(prof);
      const resp = await respPromise;
      expect(resp.status()).toBe(200);
      const gj = await resp.json();
      const dist = Number(gj.features?.[0]?.properties?.["track-length"]);
      expect(dist).toBeGreaterThan(TEST_ROUTE.minDistM);
      await waitForRouteSummary(page);
      observedSignatures.add(signature(gj));
    }

    // Switching back to the already loaded profile reuses the cached route.
    let cachedProfileRequests = 0;
    const countRequests = (req) => {
      if (req.url().includes("/brouter?") && req.url().includes("profile=tretvieh")) {
        cachedProfileRequests += 1;
      }
    };
    page.on("request", countRequests);
    await picker.selectOption("tretvieh");
    await expect
      .poll(async () => (await page.locator(".nav-stat-strong").textContent())?.trim())
      .toBe(initialSummary);
    await expect(page.locator(".map-loading-pill")).toHaveCount(0);
    page.off("request", countRequests);
    expect(cachedProfileRequests).toBe(0);

    expect(observedSignatures.size).toBeGreaterThanOrEqual(
      TEST_ROUTE.minDistinctProfileDists
    );

    tracker.assertNoErrors();
  });

  test("switches alternatives (Alt 1, Alt 2) and toggles direct beeline leg", async ({
    page,
  }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await openPlanner(page);

    const mainSummary = (await page.locator(".nav-stat-strong").textContent())?.trim();
    const mainDist = parseDistanceMeters(await waitForRouteSummary(page));

    // Switch to Alt 1
    const alt1Promise = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("alternativeidx=1")
    );
    await page.getByRole("button", { name: "Alt 1" }).click();
    expect((await alt1Promise).status()).toBe(200);
    const alt1Dist = parseDistanceMeters(await waitForRouteSummary(page));
    expect(alt1Dist).toBeGreaterThan(TEST_ROUTE.minDistM);
    await expect(page.getByRole("button", { name: "Alt 1" })).toHaveAttribute("aria-pressed", "true");

    // Switching back to Main route reuses the cached route without another request.
    let mainRequests = 0;
    const countMain = (req) => {
      if (req.url().includes("/brouter?") && req.url().includes("alternativeidx=0")) {
        mainRequests += 1;
      }
    };
    page.on("request", countMain);
    await page.getByRole("button", { name: "Main route" }).click();
    await expect
      .poll(async () => (await page.locator(".nav-stat-strong").textContent())?.trim())
      .toBe(mainSummary);
    await expect(page.locator(".map-loading-pill")).toHaveCount(0);
    page.off("request", countMain);
    expect(mainRequests).toBe(0);

    // Toggle Direct beeline leg on waypoint A -> distance drops to straight beeline
    const directPromise = page.waitForResponse(
      (r) => r.url().includes("/brouter?") && r.url().includes("straight=0")
    );
    await page.locator(".wpt-direct-btn").first().click();
    expect((await directPromise).status()).toBe(200);
    await expect(page.locator(".wpt-direct-btn").first()).toHaveText("Direct");
    const directDist = parseDistanceMeters(await waitForRouteSummary(page));
    expect(directDist).toBeLessThan(mainDist);

    tracker.assertNoErrors();
  });

  test("reorders stops, recalculates the route and updates the permalink", async ({ page }) => {
    const tracker = await setupPage(page);
    const [a, via, b] = [START_A, TEST_ROUTE.mid, END_B].map(
      ({ lon, lat }) => `${lon.toFixed(6)},${lat.toFixed(6)}`
    );
    await openApp(page, TEST_ROUTE.hash.replace(/lonlats=[^&]+/, `lonlats=${a};${via};${b}`));
    await openPlanner(page);
    await waitForRouteSummary(page);

    const rows = page.locator(".stops .wpt-row");
    const coords = rows.locator(".mono");
    const original = await coords.allTextContents();
    await expect(rows.first().getByTitle("Move waypoint up")).toBeDisabled();
    await expect(rows.last().getByTitle("Move waypoint down")).toBeDisabled();

    const rerouted = page.waitForResponse((response) =>
      new URL(response.url()).searchParams.get("lonlats") === [via, a, b].join("|")
    );
    await rows.first().getByTitle("Move waypoint down").press("Enter");
    await expect(rows.nth(1).getByTitle("Move waypoint down")).toBeFocused();
    expect((await rerouted).status()).toBe(200);
    await expect(coords).toHaveText([original[1], original[0], original[2]]);
    expect(page.url()).toContain(`lonlats=${via};${a};${b}`);

    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect(coords).toHaveText(original);
    await page.getByTitle("Redo (Ctrl+Shift+Z)").click();
    await expect(coords).toHaveText([original[1], original[0], original[2]]);
    tracker.assertNoErrors();
  });

  test("dragging across several stops commits only on drop and undoes in one step", async ({ page }) => {
    const tracker = await setupPage(page);
    const { lon, lat } = TEST_ROUTE.mid;
    await openApp(page, TEST_ROUTE.hash.replace(";", `;${lon},${lat};`));
    await openPlanner(page);
    await waitForRouteSummary(page);
    const rows = page.locator(".stops .wpt-row");
    const coords = rows.locator(".mono");
    const [a, via, b] = await coords.allTextContents();
    const start = rows.first().locator(".wpt-dot");
    const last = rows.last().locator(".mono");
    await start.hover();
    await page.mouse.down();
    await last.hover();
    await expect(rows.last()).toHaveAttribute("data-drop", "after");
    await expect(coords).toHaveText([a, via, b]);
    await page.mouse.up();
    await expect(coords).toHaveText([via, b, a]);
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect(coords).toHaveText([a, via, b]);

    await last.dragTo(page.locator(".nav-profile-select"));
    await expect(coords).toHaveText([a, via, b]);
    await expect(page.locator(".wpt-dragging, [data-drop]")).toHaveCount(0);
    await last.dragTo(start);
    await expect(coords).toHaveText([b, a, via]);
    tracker.assertNoErrors();
  });

  test("reverses route, clears waypoints, and supports Undo/Redo", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await openPlanner(page);
    await waitForRouteSummary(page);

    const firstCoordsBefore = await page
      .locator(".stops .wpt-row .mono")
      .first()
      .textContent();

    // Reverse waypoints
    await page.getByRole("button", { name: "Reverse" }).click();
    await waitForRouteSummary(page);
    const firstCoordsAfter = await page
      .locator(".stops .wpt-row .mono")
      .first()
      .textContent();
    expect(firstCoordsAfter).not.toBe(firstCoordsBefore);

    // Undo restores original order.
    await page.keyboard.press("Control+z");
    await waitForRouteSummary(page);
    expect(await page.locator(".stops .wpt-row .mono").first().textContent()).toBe(
      firstCoordsBefore
    );

    // Native text undo takes precedence while editing the search field.
    const search = page.getByRole("textbox", { name: "Search places or coordinates" });
    await search.pressSequentially("f/");
    await expect(search).toHaveValue("f/");
    await search.press("Control+z");
    await expect(search).not.toHaveValue("f/");
    await expect(page.locator(".stops .wpt-row .mono").first()).toHaveText(firstCoordsBefore);

    // Redo re-applies reversal after focus leaves the search field.
    await page.getByRole("button", { name: "Reverse" }).focus();
    await page.keyboard.press("Control+Shift+z");
    await waitForRouteSummary(page);
    expect(await page.locator(".stops .wpt-row .mono").first().textContent()).toBe(
      firstCoordsAfter
    );

    // Clear all stops via Clear button, then Undo restores them
    await page.locator(".clear-stops").click();
    await expect(page.locator(".stops .wpt-row")).toHaveCount(0);
    await expect(page.locator(".route-summary")).toHaveCount(0);

    await page.keyboard.press("Meta+z");
    await expect(page.locator(".stops .wpt-row")).toHaveCount(2);
    await page.keyboard.press("Control+y");
    await expect(page.locator(".stops .wpt-row")).toHaveCount(0);
    await page.keyboard.press("Control+z");
    await expect(page.locator(".stops .wpt-row")).toHaveCount(2);
    await waitForRouteSummary(page);

    tracker.assertNoErrors();
  });

  test("focuses search and fits the route from the map, and cancels drawing an area", async ({ page }) => {
    const tracker = await setupPage(page);
    await openApp(page, TEST_ROUTE.hash);
    await openPlanner(page);
    await waitForRouteSummary(page);

    const map = page.getByRole("region", { name: "Route map" });
    const search = page.getByRole("textbox", { name: "Search places or coordinates" });
    await map.press("/");
    await expect(search).toBeFocused();
    await expect(search).toHaveValue("");

    const startingUrl = page.url();
    await map.press("ArrowRight");
    await expect(page).not.toHaveURL(startingUrl);
    await map.press("Equal");
    await expect(page).toHaveURL(new RegExp(`#map=${TEST_ROUTE.zoom + 1}/`));
    const zoomedUrl = page.url();
    await map.press("f");
    await expect(page).not.toHaveURL(zoomedUrl);

    await page.getByRole("button", { name: "Tools", exact: true }).click();
    await page.getByRole("button", { name: "Draw area to avoid" }).click();
    await map.click({ position: { x: 650, y: 180 } });
    const drawing = page.locator(".nogo-floating-pill");
    await expect(drawing).toContainText("1 corner");
    await page.keyboard.press("Escape");
    await expect(drawing).toBeHidden();
    await expect(page.locator(".stops .wpt-row")).toHaveCount(2);
    expect(page.url()).not.toContain("polygons=");
    tracker.assertNoErrors();
  });
});
