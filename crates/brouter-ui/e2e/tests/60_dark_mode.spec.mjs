import { test, expect } from "@playwright/test";
import { TEST_ROUTE, navTab, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const theme = (page) => page.evaluate(() => document.documentElement.dataset.theme);
const saved = (page) => page.evaluate(() => localStorage.getItem("brouter_theme"));
const toggle = (page, mode) => page.getByRole("button", { name: `Switch to ${mode} mode` });

test("the toggle switches the theme and remembers it", async ({ page }) => {
  const tracker = await setupPage(page);
  await openApp(page);
  await openPlanner(page);
  expect(await theme(page)).toBe("light");

  await toggle(page, "dark").click();
  expect(await theme(page)).toBe("dark");
  await expect(toggle(page, "light")).toBeVisible();
  await expect(page.locator('meta[name="theme-color"]')).toHaveAttribute("content", "#1b222b");

  // Set before anything is painted, so a reload does not flash.
  await page.route("**/*_bg.wasm*", () => {});
  await page.reload({ waitUntil: "commit" });
  await page.locator("#boot-shell").waitFor();
  expect(await theme(page)).toBe("dark");
  await expect(page.locator("#boot-shell")).toHaveCSS("background-color", "rgb(34, 40, 45)");
  tracker.assertNoErrors();
});

test("the theme follows the system until the other one is chosen", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await setupPage(page);
  await openApp(page);
  await openPlanner(page);
  expect(await theme(page)).toBe("dark");
  await page.emulateMedia({ colorScheme: "light" });
  await expect(toggle(page, "dark")).toBeVisible();
  await page.emulateMedia({ colorScheme: "dark" });
  await expect(toggle(page, "light")).toBeVisible();

  await toggle(page, "light").click();
  expect(await saved(page)).toBe("light");
  await page.emulateMedia({ colorScheme: "light" });
  await page.emulateMedia({ colorScheme: "dark" });
  expect(await theme(page)).toBe("light");

  await toggle(page, "dark").click();
  expect(await saved(page)).toBeNull();
  await page.emulateMedia({ colorScheme: "light" });
  await expect.poll(() => theme(page)).toBe("light");
});

test("the toggle works without storage", async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(window, "localStorage", { get() { throw new DOMException("blocked", "SecurityError"); } });
  });
  const tracker = await setupPage(page);
  await openApp(page);
  await openPlanner(page);
  await toggle(page, "dark").click();
  expect(await theme(page)).toBe("dark");
  tracker.assertNoErrors();
});

test("dark mode darkens the map, but not satellite pictures", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await setupPage(page);
  await openApp(page);
  const filter = () => page.locator(".leaflet-tile-pane > .leaflet-layer").first().evaluate((el) => getComputedStyle(el).filter);
  const layers = page.locator(".leaflet-control-layers");
  for (const name of ["OpenStreetMap", "CyclOSM", "OpenTopoMap", "OSM Germany"]) {
    await layers.hover();
    await layers.getByRole("radio", { name, exact: true }).check();
    expect(await filter()).toContain("invert");
  }
  await layers.getByRole("radio", { name: "Satellite" }).check();
  expect(await filter()).toBe("none");
});

test("no panel stays light in dark mode", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await setupPage(page);
  await openApp(page, TEST_ROUTE.hash);
  await openPlanner(page);
  await waitForRouteSummary(page);
  // Areas with a light background, and text that is too close to its background.
  const problems = () => page.evaluate(() => {
    const ctx = document.createElement("canvas").getContext("2d", { willReadFrequently: true });
    const rgba = (color) => {
      ctx.clearRect(0, 0, 1, 1);
      ctx.fillStyle = color;
      ctx.fillRect(0, 0, 1, 1);
      return [...ctx.getImageData(0, 0, 1, 1).data];
    };
    const luminance = (color) => {
      const [r, g, b] = color.map((v) => (v / 255 <= 0.04045 ? v / 255 / 12.92 : ((v / 255 + 0.055) / 1.055) ** 2.4));
      return 0.2126 * r + 0.7152 * g + 0.0722 * b;
    };
    const found = [];
    for (const el of document.querySelectorAll(".sidebar *, .elevation-drawer *, .map-search *")) {
      const box = el.getBoundingClientRect();
      if (!el.checkVisibility() || el.closest(":disabled, .breakdown-bar") || box.width < 12 || box.height < 12) continue;
      const style = getComputedStyle(el);
      const own = rgba(style.backgroundColor);
      if (own[3] > 127 && luminance(own) > 0.5) found.push(`light: ${el.className || el.tagName}`);
      if (![...el.childNodes].some((n) => n.nodeType === Node.TEXT_NODE && n.textContent.trim())) continue;
      let behind = el;
      while (behind && rgba(getComputedStyle(behind).backgroundColor)[3] < 255) behind = behind.parentElement;
      const [a, b] = [luminance(rgba(style.color)), luminance(rgba(getComputedStyle(behind ?? document.body).backgroundColor))];
      const contrast = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
      if (contrast < 4.5) found.push(`contrast ${contrast.toFixed(1)}: ${el.textContent.trim()}`);
    }
    return found;
  });
  expect(await problems()).toEqual([]);
  for (const tab of ["Explore", "Export", "More"]) {
    await navTab(page, tab).click();
    expect(await problems(), tab).toEqual([]);
  }
  for (const panel of ["Advanced profile", "Offline routing", "Parcours & race", "About"]) {
    await navTab(page, "More").click();
    await page.getByRole("button", { name: panel }).click();
    expect(await problems(), panel).toEqual([]);
  }
});
