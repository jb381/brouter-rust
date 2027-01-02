import { readFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { expect } from "@playwright/test";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../../../..");

import { FULL_CORPUS_TILES, isFullSegmentsDir } from "./perf_helpers.mjs";

export { FULL_CORPUS_TILES, isFullSegmentsDir };

// Determine whether the active server is backed by full Central Europe tiles or Dreieich fixtures
export const usingFullSegments = (() => {
  if (process.env.BROUTER_SEGMENTS) {
    return isFullSegmentsDir(process.env.BROUTER_SEGMENTS);
  }
  return isFullSegmentsDir(path.join(repoRoot, "segments-full"));
})();

// Shared test coordinates that work seamlessly on both full tiles (Frankfurt) and CI Dreieich tiles
export const TEST_ROUTE = usingFullSegments
  ? {
      name: "frankfurt",
      a: { lat: 50.1109, lon: 8.6821 },
      b: { lat: 50.1155, lon: 8.6512 },
      mid: { lat: 50.113, lon: 8.667 },
      zoom: 13,
      minDistM: 2000,
      maxDistM: 4000,
      minDistinctProfileDists: 2,
      roundtripLengthKm: 40,
      roundtripMinDistM: 32_000,
      nogoCircle: "8.6680,50.1135,150",
      nogoPoly: "8.660,50.110,8.664,50.110,8.662,50.114",
      hash: "#map=13/50.1130/8.6670&lonlats=8.6821,50.1109;8.6512,50.1155&profile=tretvieh",
    }
  : {
      name: "dreieich",
      a: { lat: 50.002515, lon: 8.720897 },
      b: { lat: 49.99751, lon: 8.723658 },
      mid: { lat: 50.0, lon: 8.7222 },
      zoom: 15,
      minDistM: 500,
      maxDistM: 2000,
      minDistinctProfileDists: 2,
      roundtripLengthKm: 2,
      roundtripMinDistM: 300,
      nogoCircle: "8.7222,50.0000,40",
      nogoPoly: "8.7215,49.9995,8.7230,49.9995,8.7222,50.0008",
      hash: "#map=15/50.0000/8.7222&lonlats=8.720897,50.002515;8.723658,49.997510&profile=tretvieh",
    };

// 1x1 transparent PNG so external OSM tile servers are never hit during E2E runs
const TRANSPARENT_PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
  "base64"
);

/**
 * Installs deterministic offline tile stubs and captures uncaught page/console/local-asset errors.
 */
export async function setupPage(page) {
  const errors = [];

  page.on("pageerror", (err) => {
    errors.push(`pageerror: ${err.message}`);
  });
  page.on("console", (msg) => {
    if (msg.type() === "error") {
      errors.push(`console.error: ${msg.text()}`);
    }
  });
  let configuredOrigin = null;
  if (process.env.BROUTER_E2E_URL) {
    try {
      configuredOrigin = new URL(process.env.BROUTER_E2E_URL).origin;
    } catch {
      configuredOrigin = null;
    }
  }

  page.on("response", (resp) => {
    const url = resp.url();
    let isLocal = false;
    try {
      const respOrigin = new URL(url).origin;
      if (configuredOrigin) {
        isLocal = respOrigin === configuredOrigin;
      } else {
        const pageUrl = page.url();
        isLocal = pageUrl.startsWith("http")
          ? respOrigin === new URL(pageUrl).origin
          : respOrigin.startsWith("http://127.0.0.1");
      }
    } catch {
      isLocal = false;
    }
    if (
      isLocal &&
      resp.status() >= 400 &&
      !url.includes("/brouter/profile") &&
      !url.includes("/brouter?")
    ) {
      errors.push(`HTTP ${resp.status()} on local asset: ${url}`);
    }
  });

  // Stub external map tiles & geocoder so tests run 100% deterministically without internet access
  await page.route(
    /https?:\/\/(.*\.)?(openstreetmap\.de|openstreetmap\.org|openstreetmap\.fr|opentopomap\.org|waymarkedtrails\.org|arcgisonline\.com)\//,
    (route) =>
      route.fulfill({
        status: 200,
        contentType: "image/png",
        body: TRANSPARENT_PNG,
      })
  );
  // Map clicks ask Photon for a place name. Tests that need one add their own answer.
  await page.route("https://photon.komoot.io/reverse*", (route) =>
    route.fulfill({ json: { type: "FeatureCollection", features: [] } })
  );

  return {
    errors,
    assertNoErrors() {
      expect(errors, `Unexpected browser errors:\n${errors.join("\n")}`).toEqual([]);
    },
  };
}

/**
 * Navigates to the UI (optional hash) and waits for WASM hydration, profiles, and Leaflet map.
 */
export async function openApp(page, hash = "") {
  const url = hash ? `/${hash.startsWith("#") ? hash : `#${hash}`}` : "/";
  await page.goto(url, { waitUntil: "domcontentloaded" });
  await page.waitForFunction(
    () =>
      Boolean(window.__brouterMap) &&
      Boolean(document.querySelector(".leaflet-container")) &&
      document.querySelectorAll(".nav-profile-select option").length >= 3,
    { timeout: 20_000 }
  );
}

export async function openPlanner(page) {
  await page.getByRole("button", { name: "Open planner", exact: true }).click();
  await expect(page.locator("aside.sidebar")).toBeVisible();
}

/** Clicks a download in the Export panel. Returns the saved file and the server response. */
export async function downloadFrom(page, name) {
  const [file, resp] = await Promise.all([
    page.waitForEvent("download"),
    page.waitForResponse((r) => r.url().includes("/brouter?")),
    page.locator(".export-tab").getByRole("button", { name, exact: true }).click(),
  ]);
  return { filename: file.suggestedFilename(), body: await readFile(await file.path(), "utf8"), resp };
}

export function navTab(page, name) {
  return page.getByRole("navigation", { name: "Planner" }).getByRole("button", { name });
}

/**
 * Adds a waypoint by typing "lat, lon" into the Planner stop search box ("A" or "B")
 * and clicking the coordinate search result.
 */
export async function addWaypointByCoords(page, lat, lon, stop = "A") {
  const label = stop === "A" ? "Choose a starting point" : "Choose a destination";
  const box = page.locator(".stop-search").filter({
    has: page.getByLabel(label),
  });
  const input = box.getByLabel(label);
  await expect(input).toBeEnabled();
  await input.fill(`${lat}, ${lon}`);
  await input.press("Enter");
  const resultBtn = box.locator(".search-result-main").first();
  await expect(resultBtn).toBeVisible();
  await resultBtn.click();
}

/**
 * Waits until a route is rendered in the persistent route summary.
 */
export async function waitForRouteSummary(page) {
  const summary = page.locator(".nav-stat-strong");
  await expect(summary).toBeVisible({ timeout: 20_000 });
  await expect(page.locator(".map-loading-pill")).toHaveCount(0, { timeout: 20_000 });
  const distText = (
    await summary.textContent()
  )?.trim();
  return distText || "";
}

/**
 * Parses a formatted UI distance string ("2.67 km" or "850 m") into meters.
 */
export function parseDistanceMeters(text) {
  const clean = text.trim();
  if (clean.endsWith("km")) {
    return Math.round(parseFloat(clean.replace("km", "").trim()) * 1000);
  }
  if (clean.endsWith("m")) {
    return Math.round(parseFloat(clean.replace("m", "").trim()));
  }
  return NaN;
}

/**
 * Clicks at a relative fraction (fx, fy in 0..1) inside the Leaflet map container.
 */
export async function clickMapFraction(page, fx, fy) {
  const mapEl = page.locator("#brouter-map");
  const box = await mapEl.boundingBox();
  if (!box) throw new Error("#brouter-map has no bounding box");
  await page.mouse.click(box.x + box.width * fx, box.y + box.height * fy);
}
