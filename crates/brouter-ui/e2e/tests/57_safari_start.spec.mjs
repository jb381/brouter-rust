import { test, expect } from "@playwright/test";
import { setupPage } from "./helpers.mjs";

test("the map takes clicks when style.css applies only after Leaflet has started", async ({ page }) => {
  await setupPage(page);
  // Safari loads a stylesheet again when its media changes and the cache cannot answer.
  // Chromium does not, so the test holds the switch until the map has started.
  await page.addInitScript(() => {
    const set = Element.prototype.setAttribute;
    HTMLLinkElement.prototype.setAttribute = function (name, value) {
      if (this.id === "boot-css-app" && name === "media") window.__applyStyle = () => set.call(this, name, value);
      else set.call(this, name, value);
    };
  });
  await page.goto("/");
  await page.locator("#brouter-map.leaflet-container").waitFor({ state: "attached" });
  await expect(page.locator("#boot-css-app")).toHaveAttribute("media", "print");
  expect(await page.locator("#brouter-map").evaluate((map) => map.clientHeight)).toBeGreaterThan(0);

  await page.evaluate(() => window.__applyStyle());
  await page.locator(".planner-launch").waitFor();
  await page.mouse.click(700, 400);
  await expect(page.locator(".brouter-wpt-icon")).toHaveCount(1);
});
