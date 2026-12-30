import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { test, expect } from "@playwright/test";
import { TEST_ROUTE, openApp, openPlanner, parseDistanceMeters, setupPage, waitForRouteSummary } from "./helpers.mjs";

const { a, b, zoom } = TEST_ROUTE;
const START_HASH = `#map=${zoom}/${a.lat}/${a.lon}&lonlats=${a.lon},${a.lat}&profile=tretvieh`;

// The CI map is too small for real loops of a chosen length. Every reply is a short real loop
// with the length the test asks for, in run order. `null` fails the run.
async function fakeLoops(page, lengthsKm, { delay = 0 } = {}) {
  const radii = [];
  await page.route(/\/brouter\?.*engineMode=4/, async (route) => {
    const url = new URL(route.request().url());
    const km = lengthsKm[radii.length];
    radii.push(Number(url.searchParams.get("roundtripDistance")));
    try {
      if (delay) await new Promise((done) => setTimeout(done, delay));
      if (km == null) {
        await route.fulfill({ status: 400, body: "no track found" });
        return;
      }
      url.searchParams.set("roundtripDistance", "250");
      const response = await route.fetch({ url: url.href });
      const json = await response.json();
      json.features[0].properties["track-length"] = String(km * 1000);
      await route.fulfill({ response, json });
    } catch {
      await route.abort().catch(() => {});
    }
  });
  return radii;
}

const popover = (page) => page.locator(".roundtrip-popover");
const stops = (page) => page.locator(".brouter-wpt-icon");
const summary = (page) => page.locator(".nav-stat-strong").first();
const note = (page) => page.locator(".map-note");
const pill = (page) => page.locator(".map-loading-pill");
const generate = (page) => popover(page).getByRole("button", { name: "Generate route" });
const lengthField = (page) => popover(page).getByLabel("Length (km)");
const openFromTools = async (page) => {
  await page.getByRole("button", { name: "Tools", exact: true }).click();
  await page.getByRole("button", { name: "Plan a round trip", exact: true }).click();
};
const expectSelected = (field) =>
  expect.poll(() => field.evaluate((el) => [el.selectionStart, el.selectionEnd - el.value.length])).toEqual([0, 0]);
// The selection after a click comes with the next frame.
const nextFrame = (page) =>
  page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))));

async function openForm(page, hash = START_HASH) {
  await openApp(page, hash);
  await openPlanner(page);
  await page.getByRole("button", { name: "Create round trip" }).click();
  await expect(popover(page)).toBeVisible();
}

test.describe("25 · Round trip by length", () => {
  test("asks for a length and a direction, with points under more options", async ({ page }) => {
    const tracker = await setupPage(page);
    const radii = await fakeLoops(page, [40]);
    await openForm(page);
    const form = popover(page);
    await expect(form.getByLabel("Length (km)")).toHaveValue("40");
    await expect(form.getByLabel("Direction").locator("option:checked")).toHaveText("North-east");
    await expect(form.getByLabel("Points")).toBeHidden();
    await form.getByText("More options").click();
    await expect(form.getByLabel("Points")).toHaveValue("5");

    const length = form.getByLabel("Length (km)");
    for (const typed of ["999", "1", "abc", ""]) {
      await length.fill(typed);
      await generate(page).click();
      await expect(page.locator(".map-error-toast")).toContainText("The length can be 2 to 300 km.");
      await expect(length).toHaveValue(typed);
    }
    expect(radii).toHaveLength(0);
    await length.fill("40");
    await form.getByLabel("Direction").selectOption("South-west");
    const request = page.waitForRequest(/engineMode=4/);
    await generate(page).click();
    expect(new URL((await request).url()).searchParams.get("roundtripDirection")).toBe("225.0");
    await expect(summary(page)).toContainText("40.0");
    await expect(form).toBeHidden();
    await expect(note(page)).toHaveCount(0);
    expect(radii).toHaveLength(1);
    tracker.assertNoErrors();
  });

  test("typing replaces the length, and Enter uses it", async ({ page }) => {
    await setupPage(page);
    const radii = await fakeLoops(page, []);
    await openForm(page);
    const length = lengthField(page);
    await expect(length).toBeFocused();
    await page.keyboard.type("25,5");
    await page.keyboard.press("Enter");
    await expect.poll(() => radii.length).toBe(1);
    await expect(length).toHaveValue("25.5");

    // The second click lands on the selected value.
    for (let i = 0; i < 2; i += 1) {
      await length.click();
      await expectSelected(length);
    }
    await page.keyboard.type("60");
    // Once the value was edited, a click only places the cursor.
    await length.click();
    await nextFrame(page);
    await page.keyboard.type(".5");
    await generate(page).click();
    await expect.poll(() => radii.length).toBe(2);
    expect(radii[1] / radii[0]).toBeCloseTo(60.5 / 25.5, 2);

    await popover(page).getByText("More options").click();
    const points = popover(page).getByLabel("Points");
    await points.click();
    await nextFrame(page);
    await page.keyboard.type("7");
    await expect(points).toHaveValue("7");
  });

  test("an impossible length stops the running search and is explained", async ({ page }) => {
    await setupPage(page);
    const radii = await fakeLoops(page, [40], { delay: 700 });
    await openForm(page);
    await generate(page).click();
    await expect.poll(() => radii.length).toBe(1);
    await lengthField(page).fill("999");
    await page.keyboard.press("Enter");
    await expect(pill(page)).toHaveCount(0);
    await page.waitForTimeout(1000);
    await expect(page.locator(".map-error-toast")).toContainText("The length can be 2 to 300 km.");
    await expect(stops(page)).toHaveCount(1);
    await expect(lengthField(page)).toBeFocused();
    await page.keyboard.type("60");
    await page.keyboard.press("Enter");
    await expect.poll(() => radii.length).toBe(2);
    expect(radii[1] / radii[0]).toBeCloseTo(60 / 40, 2);
  });

  test("Escape closes the form and gives the focus back", async ({ page }) => {
    await setupPage(page);
    await fakeLoops(page, []);
    await openForm(page);
    await expect(lengthField(page)).toBeFocused();
    await page.keyboard.type("999");
    await page.keyboard.press("Enter");
    const error = page.locator(".map-error-toast");
    await expect(error).toContainText("The length can be 2 to 300 km.");
    await page.keyboard.press("Escape");
    await expect(popover(page)).toBeHidden();
    await expect(error).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Create round trip" })).toBeFocused();

    // That button is not there on another tab.
    await page.getByRole("navigation", { name: "Planner" }).getByRole("button", { name: /Explore/ }).click();
    await openFromTools(page);
    await expect(lengthField(page)).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(error).toContainText("no track found");
    await page.keyboard.press("Escape");
    await expect(page.getByRole("button", { name: "Tools", exact: true })).toBeFocused();
    await expect(error).toContainText("no track found");
  });

  test("a second run corrects the length and makes one undo step", async ({ page }) => {
    const tracker = await setupPage(page);
    const radii = await fakeLoops(page, [60, 41]);
    await openForm(page);
    await generate(page).click();
    await expect(summary(page)).toContainText("41.0");
    expect(radii).toHaveLength(2);
    expect(radii[1] / radii[0]).toBeCloseTo(40 / 60, 2);
    await expect(stops(page)).not.toHaveCount(1);
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect(stops(page)).toHaveCount(1);
    await expect(page.getByTitle("Undo (Ctrl+Z)")).toBeDisabled();
    tracker.assertNoErrors();
  });

  test("keeps the first loop when the second run fails, and says how long it is", async ({ page }) => {
    await setupPage(page);
    await fakeLoops(page, [52, null]);
    await openForm(page);
    await generate(page).click();
    await expect(note(page)).toContainText("Closest loop found: 52 km");
    await expect(summary(page)).toContainText("52.0");
    await expect(page.locator(".map-error-toast")).toHaveCount(0);
    await note(page).getByRole("button", { name: "Dismiss" }).click();
    await expect(note(page)).toHaveCount(0);
  });

  test("closing the form stops the search and brings back an interrupted route", async ({ page }) => {
    await setupPage(page);
    const radii = await fakeLoops(page, [60, 41], { delay: 700 });
    await openForm(page);
    await generate(page).click();
    await expect.poll(() => radii.length).toBe(2);
    await expect(pill(page)).toBeVisible();
    await page.getByRole("button", { name: "Close round trip" }).click();
    await expect(pill(page)).toHaveCount(0);
    await page.waitForTimeout(1000);
    await expect(stops(page)).toHaveCount(1);
    await expect(summary(page)).toHaveCount(0);
    expect(radii).toHaveLength(2);
  });

  test("closing the form brings back a route that was still being calculated", async ({ page }) => {
    await setupPage(page);
    await fakeLoops(page, [40], { delay: 3000 });
    let held = 0;
    await page.route(/\/brouter\?(?!.*engineMode=4)/, async (route) => {
      if (held++ === 0) return; // the first calculation never ends
      await route.continue();
    });
    await openForm(page, TEST_ROUTE.hash);
    await generate(page).click();
    await page.keyboard.press("Escape");
    await expect(popover(page)).toBeHidden();
    await waitForRouteSummary(page);
    await expect(stops(page)).toHaveCount(2);
  });

  test("a failed round trip brings back the route it interrupted", async ({ page }) => {
    await setupPage(page);
    await fakeLoops(page, [null, null]);
    let held = 0;
    await page.route(/\/brouter\?(?!.*engineMode=4)/, async (route) => {
      if (held++ === 0) return; // the first calculation never ends
      await route.continue();
    });
    await openForm(page, TEST_ROUTE.hash);
    // Trying again does not forget the interrupted route.
    for (let i = 0; i < 2; i += 1) {
      const answer = page.waitForResponse(/engineMode=4/);
      await generate(page).click();
      await answer;
      await expect(pill(page)).toHaveCount(0);
    }
    await page.getByRole("button", { name: "Close round trip" }).click();
    await waitForRouteSummary(page);
    await expect(stops(page)).toHaveCount(2);
    await expect(page.getByRole("alert").filter({ visible: true })).toHaveCount(0);
  });

  test("editing the map while searching commits nothing late", async ({ page }) => {
    await setupPage(page);
    const radii = await fakeLoops(page, [60, 41], { delay: 1500 });
    await openForm(page);
    await generate(page).click();
    await expect.poll(() => radii.length).toBe(1);
    await page.getByRole("button", { name: "Tools", exact: true }).click();
    await page.getByRole("button", { name: "Clear map" }).click();
    await expect(pill(page)).toHaveCount(0);
    await page.waitForTimeout(1800);
    await expect(stops(page)).toHaveCount(0);
    expect(radii).toHaveLength(1);
  });

  test("starts at stop A when a route already exists", async ({ page }) => {
    await setupPage(page);
    await fakeLoops(page, [40]);
    await openForm(page, TEST_ROUTE.hash);
    await expect(popover(page)).toContainText("Starts at stop A and replaces the other stops.");
    const request = page.waitForRequest(/engineMode=4/);
    await generate(page).click();
    const start = new URL((await request).url()).searchParams.get("lonlats").split(",").map(Number);
    expect(start[0]).toBeCloseTo(a.lon, 4);
    expect(start[1]).toBeCloseTo(a.lat, 4);
    await expect(summary(page)).toContainText("40.0");
    await page.getByTitle("Undo (Ctrl+Z)").click();
    await expect(stops(page)).toHaveCount(2);
    expect(parseDistanceMeters(await waitForRouteSummary(page))).toBeLessThan(TEST_ROUTE.maxDistM);
  });
});

const smallTiles = ["E5_N50.rd5", "E5_N45.rd5"].map((name) =>
  path.join(path.dirname(fileURLToPath(import.meta.url)), "../../../../segments", name));

test("25 · offline round trips use the length too", async ({ page }) => {
  test.skip(!smallTiles.every((tile) => fs.existsSync(tile)), "Requires local Dreieich segments");
  const tracker = await setupPage(page);
  await openApp(page, "#map=15/50.0000/8.7222&lonlats=8.720897,50.002515&profile=tretvieh");
  await openPlanner(page);
  await page.getByRole("navigation", { name: "Planner" }).getByRole("button", { name: "More" }).click();
  await page.getByRole("button", { name: /^Offline (maps & data|routing)$/ }).click();
  await page.locator('input[type="file"][accept=".rd5"]').setInputFiles(smallTiles);
  await expect(page.getByRole("button", { name: /^(Local \(WASM\)|On this device)$/ })).toHaveClass(/active/);
  let serverCalls = 0;
  await page.route(/\/brouter\?/, (route) => {
    serverCalls += 1;
    return route.abort();
  });
  await page.getByRole("button", { name: "Tools", exact: true }).click();
  await page.getByRole("button", { name: "Plan a round trip", exact: true }).click();
  await popover(page).getByLabel("Length (km)").fill("2");
  await generate(page).click();
  const meters = parseDistanceMeters(await waitForRouteSummary(page));
  expect(Math.abs(meters - 2000)).toBeLessThanOrEqual(1000);
  await page.getByTitle("Undo (Ctrl+Z)").click();
  await expect(stops(page)).toHaveCount(1);
  expect(serverCalls).toBe(0);
  tracker.assertNoErrors();
});

test.describe("25 · Round trip form on a small phone", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 320, height: 640 } });

  test("opening the form leaves the length alone, and a tap selects it", async ({ page }) => {
    await setupPage(page);
    const radii = await fakeLoops(page, []);
    await openApp(page, START_HASH);
    await page.getByRole("button", { name: "Tools", exact: true }).tap();
    await page.getByRole("button", { name: "Plan a round trip", exact: true }).tap();
    await generate(page).waitFor();
    await nextFrame(page);
    await expect(lengthField(page)).not.toBeFocused();
    await generate(page).tap();
    await expect.poll(() => radii.length).toBe(1);
    await lengthField(page).tap();
    await expectSelected(lengthField(page));
    await page.keyboard.type("60");
    await generate(page).tap();
    await expect.poll(() => radii.length).toBe(2);
    expect(radii[1] / radii[0]).toBeCloseTo(60 / 40, 2);
  });

  test("fits the screen with large touch targets", async ({ page }) => {
    await setupPage(page);
    await fakeLoops(page, [52, 52]);
    await openApp(page, START_HASH);
    await page.getByRole("button", { name: "Open planner" }).tap();
    await page.getByRole("button", { name: "Create round trip" }).tap();
    const form = popover(page);
    await form.getByText("More options").tap();
    const controls = [form.getByLabel("Length (km)"), form.getByLabel("Direction"), form.getByLabel("Points"),
      form.locator("summary"), generate(page), form.getByRole("button", { name: "Close round trip" })];
    for (const control of controls) {
      await expect(control).toBeInViewport({ ratio: 1 });
      expect((await control.boundingBox()).height).toBeGreaterThanOrEqual(44);
    }
    await generate(page).tap();
    await expect(note(page)).toBeInViewport({ ratio: 1 });
    await expect(form).toBeHidden();

    // The note would cover the form.
    await page.getByRole("button", { name: "Tools", exact: true }).tap();
    await page.getByRole("button", { name: "Plan a round trip", exact: true }).tap();
    await expect(form).toBeVisible();
    await expect(note(page)).toHaveCount(0);
  });
});
