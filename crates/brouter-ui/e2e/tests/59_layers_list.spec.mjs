import { test, expect } from "@playwright/test";
import { openApp, setupPage, TEST_ROUTE } from "./helpers.mjs";

test("no map button covers the layers list on a phone with the elevation profile open", async ({ page }) => {
  await setupPage(page);
  await page.setViewportSize({ width: 390, height: 780 });
  await openApp(page, TEST_ROUTE.hash);
  await page.getByRole("button", { name: "Elevation", exact: true }).click();
  await page.locator(".ele-plot-area").waitFor();
  await page.locator(".leaflet-control-layers").hover();
  const covered = await page.locator(".leaflet-control-layers-overlays label").evaluateAll((labels) =>
    labels
      .filter((label) => {
        const box = label.getBoundingClientRect();
        return !label.contains(document.elementFromPoint(box.right - 2, box.top + box.height / 2));
      })
      .map((label) => label.textContent.trim())
  );
  expect(covered).toEqual([]);
});
