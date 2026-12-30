import { test, expect } from "@playwright/test";
import {
  TEST_ROUTE,
  openApp,
  setupPage,
  waitForRouteSummary,
} from "./helpers.mjs";

function makeRoute(n, { lat, lon }) {
  const coordinates = [];
  for (let i = 0; i < n; i += 1) {
    const t = i / (n - 1);
    const u = t - 0.5;
    const dx = u * 0.012 + 0.0012 * Math.sin(u * 37) + 0.0004 * Math.sin(u * 113);
    const dy = 0.0022 * Math.sin(u * 29) + 0.0012 * Math.sin(u * 71);
    const ele = 160 + 60 * Math.sin(t * Math.PI * 6);
    coordinates.push([lon + dx, lat + dy, ele]);
  }
  return {
    type: "FeatureCollection",
    features: [
      {
        type: "Feature",
        properties: { name: "selection-test", "track-length": "4200" },
        geometry: { type: "LineString", coordinates },
      },
    ],
  };
}

async function openWithGatedRoute(page, body, hash) {
  const tracker = await setupPage(page);
  await page.addInitScript(() => {
    window.__selPerf = { projectedPoints: 0 };
    let leaflet;
    Object.defineProperty(window, "L", {
      configurable: true,
      get() {
        return leaflet;
      },
      set(value) {
        leaflet = value;
        Object.defineProperty(window, "L", {
          configurable: true,
          writable: true,
          value,
        });
        if (!value || value.__selPerfHooked) return;
        value.__selPerfHooked = true;
        const orig = value.Polyline.prototype._projectLatlngs;
        value.Polyline.prototype._projectLatlngs = function (latlngs, ...rest) {
          if (latlngs && latlngs.length && latlngs[0] instanceof value.LatLng) {
            window.__selPerf.projectedPoints += latlngs.length;
          }
          return orig.call(this, latlngs, ...rest);
        };
      },
    });
  });
  let release;
  const gate = new Promise((resolve) => {
    release = resolve;
  });
  const payload = JSON.stringify(body);
  await page.route(/\/brouter\?/, async (route) => {
    await gate;
    await route.fulfill({
      status: 200,
      contentType: "application/geo+json",
      body: payload,
    });
  });
  await openApp(page, hash);
  await page.waitForFunction(() => Boolean(window.__selPerf));
  await page.evaluate(() => {
    window.__selPerf.projectedPoints = 0;
  });
  release();
  await waitForRouteSummary(page);
  await page.evaluate(
    () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)))
  );
  return { tracker };
}

function mercatorWorld(lon, lat, zoom) {
  const clamped = Math.max(Math.min(85.0511287798, lat), -85.0511287798);
  const sin = Math.sin((clamped * Math.PI) / 180);
  const scale = 256 * Math.pow(2, zoom);
  return [
    (lon / 360 + 0.5) * scale,
    (0.5 - Math.log((1 + sin) / (1 - sin)) / (4 * Math.PI)) * scale,
  ];
}

function pointAt(coords, index) {
  const max = coords.length - 1;
  if (index >= max) return coords[max];
  const i = Math.floor(index);
  const t = index - i;
  if (!t) return coords[i];
  const a = coords[i];
  const b = coords[i + 1];
  return [a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])];
}

async function selectionScreenInfo(page) {
  return page.evaluate(() => {
    const line = document.querySelector(".leaflet-overlay-pane .route-selection");
    if (!line) return null;
    const mapRect = document.querySelector("#brouter-map").getBoundingClientRect();
    const ctm = line.getScreenCTM();
    const screenPoint = (length) => {
      const p = line.getPointAtLength(length);
      const q = new DOMPoint(p.x, p.y).matrixTransform(ctm);
      return [q.x - mapRect.left, q.y - mapRect.top];
    };
    const dots = [...document.querySelectorAll(".leaflet-overlay-pane svg path")]
      .filter(
        (el) =>
          el !== line &&
          el.getAttribute("stroke") === "#1e293b" &&
          el.getAttribute("fill") === "#fbbf24"
      )
      .map((el) => {
        const r = el.getBoundingClientRect();
        return [r.x + r.width / 2 - mapRect.left, r.y + r.height / 2 - mapRect.top];
      });
    return {
      d: line.getAttribute("d") || "",
      start: screenPoint(0),
      end: screenPoint(line.getTotalLength()),
      dots,
      mapSize: [mapRect.width, mapRect.height],
    };
  });
}

async function expectedEndpoints(page, coords, zoom) {
  const center = { lat: TEST_ROUTE.mid.lat, lon: TEST_ROUTE.mid.lon };
  const args = await page.evaluate(() => window.__selArgs.at(-1));
  const info = await selectionScreenInfo(page);
  const cw = mercatorWorld(center.lon, center.lat, zoom);
  const expected = (index) => {
    const [lon, lat] = pointAt(coords, index);
    const w = mercatorWorld(lon, lat, zoom);
    return [w[0] - cw[0] + info.mapSize[0] / 2, w[1] - cw[1] + info.mapSize[1] / 2];
  };
  return { args, info, expected };
}

test.describe("11 · Elevation selection highlight", () => {
  test("selection avoids full-track projection", async ({ page }) => {
    const n = 4000;
    const { lat, lon } = TEST_ROUTE.mid;
    const coordinates = [];
    for (let i = 0; i < n; i += 1) {
      const d = i * 37;
      const heading = Math.sin(d / 1700) * 1.1 + Math.sin(d / 430) * 0.35;
      coordinates.push([
        lon + (d * Math.sin(heading)) / (6371000 * Math.cos((lat * Math.PI) / 180)) * (180 / Math.PI),
        lat + (d * Math.cos(heading)) / 6371000 * (180 / Math.PI),
        100 + (i % 50),
      ]);
    }
    const body = {
      type: "FeatureCollection",
      features: [{
        type: "Feature",
        properties: { name: "long-selection", "track-length": "148000" },
        geometry: { type: "LineString", coordinates },
      }],
    };
    const { tracker } = await openWithGatedRoute(page, body, TEST_ROUTE.hash);
    await page.evaluate(
      ({ lat: la, lon: lo }) => window.__brouterMap.setView(lo, la, 13),
      { lat, lon }
    );
    await page.waitForTimeout(250);
    await page.evaluate(() => {
      window.__selPerf.projectedPoints = 0;
      window.__brouterMap.setRouteSelection(0, 3998, false);
    });
    await page.waitForTimeout(120);
    const perf = await page.evaluate(() => ({ ...window.__selPerf }));
    expect(perf.projectedPoints).toBeLessThan(n);
    await expect(page.locator(".route-selection")).toHaveCount(1);
    await page.evaluate(() => window.__brouterMap.setRouteSelection(0, 0, false));
    await expect(page.locator(".route-selection")).toHaveCount(0);
    tracker.assertNoErrors();
  });

  test("selection recomputes on zoom, survives reverse drag and clears", async ({ page }) => {
    const n = 4000;
    const body = makeRoute(n, TEST_ROUTE.mid);
    const coords = body.features[0].geometry.coordinates.map(([lon, lat]) => [lon, lat]);
    const { tracker } = await openWithGatedRoute(page, body, TEST_ROUTE.hash);
    await page.evaluate(
      ({ lat, lon }) => window.__brouterMap.setView(lon, lat, 16),
      TEST_ROUTE.mid
    );
    await page.waitForTimeout(250);
    await page.locator(".ele-collapse-btn").click();
    await page.waitForTimeout(200);
    await page.evaluate(() => {
      const bridge = window.__brouterMap;
      const orig = bridge.setRouteSelection;
      window.__selArgs = [];
      bridge.setRouteSelection = function (start, end, reveal) {
        window.__selArgs.push({ start, end, reveal });
        return orig.call(this, start, end, reveal);
      };
    });
    const plot = await page.locator(".ele-plot-area").boundingBox();
    const y = plot.y + plot.height * 0.5;
    await page.mouse.move(plot.x + plot.width * 0.1, y);
    await page.mouse.down();
    await page.mouse.move(plot.x + plot.width * 0.7, y, { steps: 6 });
    await page.mouse.up();
    await page.waitForTimeout(200);
    const before = await selectionScreenInfo(page);
    expect(before).not.toBeNull();

    await page.evaluate(
      ({ lat, lon }) => window.__brouterMap.setView(lon, lat, 15),
      TEST_ROUTE.mid
    );
    await page.waitForTimeout(350);
    const after = await selectionScreenInfo(page);
    expect(after).not.toBeNull();
    expect(after.d).not.toBe(before.d);

    // Reverse drag replaces the range and keeps exact endpoints.
    await page.mouse.move(plot.x + plot.width * 0.72, y);
    await page.mouse.down();
    await page.mouse.move(plot.x + plot.width * 0.15, y, { steps: 6 });
    await page.mouse.up();
    await page.waitForTimeout(200);
    await page.evaluate(
      ({ lat, lon }) => window.__brouterMap.setView(lon, lat, 15),
      TEST_ROUTE.mid
    );
    await page.waitForTimeout(300);
    const reversed = await expectedEndpoints(page, coords, 15);
    expect(reversed.info).not.toBeNull();
    expect(Math.hypot(reversed.info.start[0] - reversed.expected(reversed.args.start)[0], reversed.info.start[1] - reversed.expected(reversed.args.start)[1])).toBeLessThan(2.5);
    expect(Math.hypot(reversed.info.end[0] - reversed.expected(reversed.args.end)[0], reversed.info.end[1] - reversed.expected(reversed.args.end)[1])).toBeLessThan(2.5);

    await page.keyboard.press("Escape");
    await expect(page.locator(".route-selection")).toHaveCount(0);
    tracker.assertNoErrors();
  });

  test("multi-part visible selection draws separate parts and clears", async ({ page }) => {
    const { lat, lon } = TEST_ROUTE.mid;
    const coordinates = [
      [lon - 0.005, lat, 100],
      [lon - 0.002, lat, 110],
      [lon + 0.5, lat + 0.5, 200],
      [lon + 0.8, lat + 0.6, 300],
      [lon + 0.5, lat - 0.5, 200],
      [lon + 0.003, lat, 120],
      [lon + 0.005, lat, 100],
    ];
    const body = {
      type: "FeatureCollection",
      features: [{
        type: "Feature",
        properties: { name: "multipart", "track-length": "900000" },
        geometry: { type: "LineString", coordinates },
      }],
    };
    const { tracker } = await openWithGatedRoute(page, body, TEST_ROUTE.hash);
    await page.evaluate(
      ({ lat: la, lon: lo }) => window.__brouterMap.setView(lo, la, 16),
      { lat, lon }
    );
    await page.waitForTimeout(300);
    await page.evaluate(() => window.__brouterMap.setRouteSelection(0, 6, false));
    await page.waitForTimeout(300);
    const info = await selectionScreenInfo(page);
    expect(info).not.toBeNull();
    expect((info.d.match(/M/g) || []).length).toBeGreaterThanOrEqual(2);
    await page.evaluate(() => window.__brouterMap.setRouteSelection(0, 0, false));
    await expect(page.locator(".route-selection")).toHaveCount(0);
    tracker.assertNoErrors();
  });
});
