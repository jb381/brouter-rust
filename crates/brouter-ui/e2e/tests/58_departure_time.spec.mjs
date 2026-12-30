import { test, expect } from "@playwright/test";
import { openApp, setupPage, TEST_ROUTE } from "./helpers.mjs";

// The browser's own language decides between a 12 and a 24 hour clock, not the page's locale.
test.use({
  launchOptions: [
    ({ launchOptions }, use) => use({ ...launchOptions, env: { ...process.env, LANGUAGE: "en_US" } }),
    { scope: "worker" },
  ],
});

test("the departure time fits its field on a phone with a 12 hour clock", async ({ page }) => {
  await setupPage(page);
  await page.setViewportSize({ width: 390, height: 780 });
  await openApp(page, TEST_ROUTE.hash);
  await page.getByRole("group", { name: "Route tools" }).getByText("Weather").click();
  const [width, needed] = await page.getByLabel("Departure time").evaluate((el) => {
    const width = el.offsetWidth;
    el.style.width = "max-content";
    return [width, el.offsetWidth];
  });
  expect(width).toBeGreaterThanOrEqual(needed);
});
