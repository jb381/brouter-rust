import { expect, test } from "@playwright/test";
import { TEST_ROUTE, navTab, openApp, openPlanner, setupPage, waitForRouteSummary } from "./helpers.mjs";

const setting = (page, name) =>
  page.locator(".param-item").filter({ has: page.locator("code").getByText(name, { exact: true }) });

async function openSettings(page, hash) {
  const tracker = await setupPage(page);
  await openApp(page, hash);
  await openPlanner(page);
  await navTab(page, "More").click();
  await page.getByRole("button", { name: "Advanced profile" }).click();
  await expect(page.locator(".param-item").first()).toBeVisible();
  return tracker;
}

for (const profile of ["tretvieh", "gravel", "fastbike"]) {
  test(`${profile}: every setting shows its explanation and script name`, async ({ page, request }) => {
    const tracker = await openSettings(page, `#map=13/50.0/8.7&profile=${profile}`);
    const profiles = await (await request.get("/api/profiles")).json();
    const { params } = profiles.find((p) => p.name === profile);
    await expect(page.locator(".param-item")).toHaveCount(params.length);
    for (const [i, { name, description }] of params.entries()) {
      const row = page.locator(".param-item").nth(i);
      await expect(row.getByText(description, { exact: true })).toBeVisible();
      await expect(row.getByText(name, { exact: true })).toBeVisible();
      await expect(row.locator("input, select")).toHaveAccessibleDescription(description);
    }
    await expect(page.getByRole("button", { name: "Edit .brf" })).toBeInViewport();
    tracker.assertNoErrors();
  });
}

test("clicking a name or explanation reaches its control", async ({ page }) => {
  const tracker = await openSettings(page, "");
  const gravel = page.getByRole("checkbox", { name: "Gravel bike", exact: true });
  await expect(gravel).not.toBeChecked();
  await page.getByText("Gravel bike", { exact: true }).click();
  await expect(gravel).toBeChecked();
  await setting(page, "gravel_bike").locator("small").click();
  await expect(gravel).not.toBeChecked();
  await page.getByText("Uphill cost", { exact: true }).click();
  await expect(page.getByRole("spinbutton", { name: "Uphill cost", exact: true })).toBeFocused();
  tracker.assertNoErrors();
});

test("one changed setting shows its default and goes back without the others", async ({ page }) => {
  const tracker = await openSettings(page, TEST_ROUTE.hash);
  await waitForRouteSummary(page);
  const cost = page.getByRole("spinbutton", { name: "Uphill cost", exact: true });
  const traffic = page.getByRole("combobox", { name: "Consider traffic", exact: true });
  await expect(page.locator(".param-default")).toHaveCount(0);

  await cost.fill("30");
  await cost.press("Tab");
  await traffic.selectOption("3");
  await expect(page).toHaveURL(/profile:consider_traffic=3&profile:uphillcost=30/);
  await expect(setting(page, "uphillcost")).toContainText("Default: 64");
  await expect(cost).toHaveAccessibleDescription(/Default: 64$/);
  await expect(setting(page, "consider_traffic")).toContainText(
    "Default: Three Peaks balanced (avoid fast primaries)"
  );
  await expect(page.locator(".param-default")).toHaveCount(2);

  const reset = page.getByRole("button", { name: "Reset Uphill cost", exact: true });
  await reset.focus();
  await page.keyboard.press("Enter");
  await expect(cost).toHaveValue("64");
  await expect(reset).toHaveCount(0);
  await expect(setting(page, "uphillcost")).toBeFocused();
  await expect(traffic).toHaveValue("3");
  await expect(page).toHaveURL(/profile:consider_traffic=3/);
  await expect(page).not.toHaveURL(/uphillcost/);

  await page.getByRole("button", { name: "Reset all" }).click();
  await expect(page).not.toHaveURL(/profile:/);
  await expect(traffic).toHaveValue("2");
  tracker.assertNoErrors();
});

test("a fractional default selects the matching option", async ({ page }) => {
  const tracker = await openSettings(page, "#map=13/50.0/8.7&profile=fastbike");
  await expect(page.getByRole("combobox", { name: "Consider traffic", exact: true })).toHaveValue("0.1");
  tracker.assertNoErrors();
});

test("a link may write a setting in another way", async ({ page }) => {
  const tracker = await openSettings(
    page,
    "#map=13/50.0/8.7&profile=tretvieh&profile:gravel_bike=true&profile:consider_traffic=3.0"
  );
  await expect(page.getByRole("checkbox", { name: "Gravel bike", exact: true })).toBeChecked();
  await expect(setting(page, "gravel_bike")).toContainText("Default: off");
  await expect(page.getByRole("combobox", { name: "Consider traffic", exact: true })).toHaveValue("3");
  tracker.assertNoErrors();
});

test("going back to a default by hand leaves nothing to reset", async ({ page }) => {
  const tracker = await openSettings(page, TEST_ROUTE.hash);
  const gravel = page.getByRole("checkbox", { name: "Gravel bike", exact: true });
  const cost = page.getByRole("spinbutton", { name: "Uphill cost", exact: true });
  await gravel.check();
  await expect(page).toHaveURL(/profile:gravel_bike=1/);
  await gravel.uncheck();
  await expect(page).not.toHaveURL(/profile:/);
  await expect(page.getByRole("button", { name: "Reset all" })).toHaveCount(0);

  await cost.fill("1e40");
  await cost.press("Tab");
  await expect(cost).toHaveValue("64");
  await expect(page).not.toHaveURL(/profile:/);
  tracker.assertNoErrors();
});

test("with an edited script, a value equal to the usual default is still sent", async ({ page }) => {
  const tracker = await openSettings(page, TEST_ROUTE.hash);
  await waitForRouteSummary(page);
  await page.getByRole("button", { name: "Edit .brf" }).click();
  const dialog = page.getByRole("dialog", { name: "Profile editor" });
  const source = dialog.getByLabel("Profile source");
  await expect(source).toHaveValue(/uphillcost/);
  // The edited script has another default than the settings know.
  const edited = (await source.inputValue()).replace(/(assign\s+uphillcost\s*=?\s*)64/, "$190");
  expect(edited).not.toBe(await source.inputValue());
  await source.fill(edited);
  await dialog.getByRole("button", { name: "Compile and apply" }).click();
  await expect(page.locator(".custom-badge-row")).toContainText("Active: custom_");

  const cost = page.getByRole("spinbutton", { name: "Uphill cost", exact: true });
  await cost.fill("65");
  await cost.press("Tab");
  const request = page.waitForRequest((r) => r.url().includes("/brouter?") && r.url().includes("uphillcost=64"));
  await cost.fill("64");
  await cost.press("Tab");
  await request;
  await page.getByRole("button", { name: "Reset all" }).click();
  await expect(page).not.toHaveURL(/profile:/);
  tracker.assertNoErrors();
});

for (const viewport of [{ width: 390, height: 780 }, { width: 320, height: 640 }]) {
  test(`fits a ${viewport.width} px phone with large controls`, async ({ page }) => {
    await page.setViewportSize(viewport);
    const tracker = await openSettings(page, "");
    const controls = await page.locator('.param-item :is(input[type="number"], select)').evaluateAll((els) =>
      els.map((el) => [el.getBoundingClientRect().height, parseFloat(getComputedStyle(el).fontSize)])
    );
    for (const [height, font] of controls) {
      expect(height).toBeGreaterThanOrEqual(44);
      expect(font).toBeGreaterThanOrEqual(16);
    }
    const overflow = await page.locator(".sidebar-scroll").evaluate((el) => el.scrollWidth - el.clientWidth);
    expect(overflow).toBe(0);
    tracker.assertNoErrors();
  });
}
