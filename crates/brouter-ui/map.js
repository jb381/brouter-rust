(function () {
  let map = null;
  let vectorRenderer = null;
  let svgRenderer = null;
  let waypointLayer = null;
  let waypointMarkers = [];
  let nogoLayer = null;
  let nogoPolygonLayer = null;
  let draftPolygonLayer = null;
  let routeLayer = null;
  let previewLayer = null;
  let previewShown = false;
  let routeHitLine = null;
  let routeCache = null;
  let selection = null;
  let selRaf = null;
  let pendingSelection = null;
  let parcoursLayer = null;
  let savedLegsLayer = null;
  let segmentLayer = null;
  let poiLayer = null;
  let weatherLayer = null;
  let stopPopup = null;
  let hoverMarker = null;
  let locationControl = null;
  let callbacks = {
    onMapClick: null,
    onWaypointDrag: null,
    onWaypointRightClick: null,
    onNogoRightClick: null,
    onNogoPolygonRightClick: null,
    onRouteClick: null,
    onSavedLegClick: null,
    onViewChange: null,
    onPoiAddVia: null,
    onPoiTogglePin: null,
  };
  let drawing = false;
  // How far beside a route line a click still counts as on it, in px.
  const HIT_MOUSE = 12;
  const HIT_TOUCH = 22;
  let hitDistance = HIT_MOUSE;
  let resizeObserver = null;
  let resizeRaf = null;

  const BASE_LAYER_KEY = "brouter_base_layer";

  const LINE_CAPS = { lineJoin: "round", lineCap: "round", interactive: false };
  // The SVG layer extends 10% past the window, which shows while the map is being moved.
  const SELECTION_PADDING = 0.1;
  const SELECTION_MARGIN = 24;
  const SELECTION_TOL2 = 1;
  const SLOPE_PALETTE = [
    "#15803d",
    "#22c55e",
    "#2563eb",
    "#eab308",
    "#f97316",
    "#dc2626",
  ];
  const toLatLngs = (coords) => coords.map((c) => [c[1], c[0]]);
  function flatToLatLngs(flat, startPair = 0, pairCount = flat ? flat.length >> 1 : 0) {
    const out = new Array(pairCount);
    let j = startPair * 2;
    for (let i = 0; i < pairCount; i++, j += 2) {
      out[i] = L.latLng(flat[j], flat[j + 1]);
    }
    return out;
  }

  function safeHttpUrl(url) {
    if (!url || typeof url !== "string") return "";
    const trimmed = url.trim();
    return /^https?:\/\//i.test(trimmed) ? trimmed : "";
  }

  function safeColor(value, fallback) {
    const trimmed = typeof value === "string" ? value.trim() : "";
    return /^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/.test(trimmed) ? trimmed : fallback;
  }

  function safeParseJson(jsonStr, label) {
    try {
      return JSON.parse(jsonStr);
    } catch (err) {
      console.warn(`[brouter-map] Failed to parse JSON in ${label}:`, err);
      return null;
    }
  }

  // Leaflet reports longitudes beyond ±180° when the view shows a neighbouring world copy.
  function lonLat(latlng) {
    const { lng, lat } = latlng.wrap();
    return [lng, lat];
  }

  function savedBaseLayer() {
    try {
      return localStorage.getItem(BASE_LAYER_KEY);
    } catch {
      return null;
    }
  }

  let lastTileWarnAt = 0;
  function attachTileErrorHandler(layer, name) {
    layer.on("tileerror", (ev) => {
      const now = Date.now();
      if (now - lastTileWarnAt < 15000) return;
      lastTileWarnAt = now;
      console.warn(`[brouter-map] Tile load failed (${name})`, ev?.tile?.src || ev?.error || "");
    });
    return layer;
  }

  function formatDistJs(meters) {
    if (meters >= 100000) return `${(meters / 1000).toFixed(1)} km`;
    if (meters >= 1000) return `${(meters / 1000).toFixed(2)} km`;
    return `${Math.round(meters)} m`;
  }

  function escapeHtml(str) {
    return String(str)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  // One-shot location snapshot button. Invalidate pending callbacks on destroy.
  function addLocateControl(map) {
    const control = L.control({ position: "bottomright" });
    // Show the user even when a waypoint marker occupies the same spot.
    const pane = map.createPane("locationPane");
    pane.style.zIndex = "625";
    pane.style.pointerEvents = "none";
    const options = { enableHighAccuracy: true, timeout: 15000, maximumAge: 0 };
    let fix = null;
    let marker, expiry, messageTimeout, button, status;
    let generation = 0;

    function announce(message) {
      clearTimeout(messageTimeout);
      status.textContent = message;
      messageTimeout = setTimeout(() => { status.textContent = ""; }, 5000);
    }
    function clearFix() {
      clearTimeout(expiry);
      marker?.remove();
      marker = null;
      fix = null;
    }
    function destroy() {
      generation++;
      clearFix();
      clearTimeout(messageTimeout);
    }
    function showFix(coords, zoom) {
      fix = L.latLng(coords.latitude, coords.longitude);
      map.setView(fix, zoom, { animate: false });
      if (marker) marker.setLatLng(fix);
      else marker = L.circleMarker(fix, {
        className: "location-fix", pane: "locationPane", interactive: false,
        radius: 9, color: "white", weight: 3, fillColor: "#2159ed", fillOpacity: 1,
      }).addTo(map);
    }

    control.onAdd = () => {
      const box = L.DomUtil.create("div", "locate-control");
      L.DomEvent.disableClickPropagation(box);
      button = L.DomUtil.create("button", "locate-button", box);
      button.type = "button";
      button.title = "Show my location";
      button.setAttribute("aria-label", button.title);
      status = L.DomUtil.create("span", "locate-status", box);
      status.setAttribute("role", "status");
      button.onclick = () => {
        if (!navigator.geolocation) return announce("Location unavailable.");
        const token = ++generation;
        button.disabled = true;
        announce("Finding your location…");
        navigator.geolocation.getCurrentPosition(({ coords }) => {
          if (token !== generation) return;
          button.disabled = false;
          showFix(coords, Math.max(map.getZoom(), 15));
          clearTimeout(expiry);
          expiry = setTimeout(clearFix, 60000);
          announce(`Location snapshot · ±${Math.round(coords.accuracy)} m`);
        }, ({ code }) => {
          if (token !== generation) return;
          button.disabled = false;
          announce(code === 1 ? "Allow location access to center the map." : "Location unavailable. Try again.");
        }, options);
      };
      return box;
    };
    control.addTo(map);
    return {
      destroy,
      privateView: (center) => fix !== null && center.distanceTo(fix) < 1000,
    };
  }

  // XSS-safe DOM builder: strings always become Text nodes; never uses innerHTML.
  function el(tag, props, ...children) {
    const node = document.createElement(tag);
    if (props) {
      for (const [k, v] of Object.entries(props)) {
        if (v == null || v === false) continue;
        if (k === "class") node.className = v;
        else if (k === "style" && typeof v === "object") Object.assign(node.style, v);
        else if (k === "onClick") node.addEventListener("click", v);
        else node.setAttribute(k, String(v));
      }
    }
    for (const child of children.flat()) {
      if (child == null || child === false) continue;
      node.append(typeof child === "string" ? document.createTextNode(child) : child);
    }
    return node;
  }

  function extLink(url, label) {
    const href = safeHttpUrl(url);
    return href
      ? el("a", { href, target: "_blank", rel: "noopener noreferrer" }, label)
      : null;
  }

  function waymarkedLayer(kind) {
    return attachTileErrorHandler(
      L.tileLayer(`https://tile.waymarkedtrails.org/${kind}/{z}/{x}/{y}.png`, {
        maxNativeZoom: 18,
        maxZoom: 19,
        opacity: 0.82,
        attribution:
          '&copy; <a href="https://waymarkedtrails.org" target="_blank" rel="noopener noreferrer">Waymarked Trails</a>',
      }),
      `waymarked-${kind}`
    );
  }

  function bindRightClick(layer, cbName, idx) {
    layer.on("contextmenu", (ev) => {
      L.DomEvent.preventDefault(ev);
      L.DomEvent.stopPropagation(ev);
      if (callbacks[cbName]) callbacks[cbName](idx);
    });
  }

  function addCasedLine(layer, latlngs, casingOpts, mainOpts) {
    L.polyline(latlngs, {
      color: "#ffffff",
      renderer: vectorRenderer,
      ...LINE_CAPS,
      ...casingOpts,
    }).addTo(layer);
    if (mainOpts) {
      return L.polyline(latlngs, {
        renderer: vectorRenderer,
        ...LINE_CAPS,
        ...mainOpts,
      }).addTo(layer);
    }
    return null;
  }

  // Laptops with a touch screen have both, so the pointer in use decides, not the device.
  // Right-clicks have no meaning on these lines and go to the avoid area below.
  function trackPointer(ev) {
    hitDistance = ev.type === "contextmenu" ? -1 : ev.pointerType === "touch" ? HIT_TOUCH : HIT_MOUSE;
  }

  // An invisible wide line that only takes clicks. It costs no drawing time, and it stops
  // straight at both ends, so a click past the start or destination still adds a new stop.
  const HitLine = typeof L === "undefined" ? null : L.Polyline.extend({
    _updatePath() {},
    _clickTolerance: () => HIT_TOUCH,
    _containsPoint(p) {
      if (drawing || hitDistance < 0 || !this._pxBounds?.contains(p)) return false;
      const max = hitDistance * hitDistance;
      return this._parts.some((part) => {
        const last = part.length - 1;
        for (let i = 0; i < last; i++) {
          const a = part[i], b = part[i + 1];
          const dx = b.x - a.x, dy = b.y - a.y;
          const t = ((p.x - a.x) * dx + (p.y - a.y) * dy) / (dx * dx + dy * dy || 1);
          if ((t < 0 && i === 0) || (t > 1 && i === last - 1)) continue;
          const at = Math.max(0, Math.min(1, t));
          if ((a.x + at * dx - p.x) ** 2 + (a.y + at * dy - p.y) ** 2 <= max) return true;
        }
        return false;
      });
    },
  });

  function addHitLine(layer, latlngs, tooltip, tooltipOpts, onClick) {
    const hit = new HitLine(latlngs, { renderer: vectorRenderer }).addTo(layer);
    hit.bindTooltip(tooltip, tooltipOpts);
    hit.on("click", (ev) => {
      L.DomEvent.stopPropagation(ev);
      if (!closeStopPopup()) onClick(ev);
    });
    return hit;
  }

  // Each coordinate needs at most 17 bits. Arithmetic keeps the full 34-bit key.
  const tileKey = (x, y) => x * 131072 + y;
  function tileSet(pairs) {
    const keys = new Set();
    for (let i = 0; i + 1 < pairs.length; i += 2) keys.add(tileKey(pairs[i], pairs[i + 1]));
    return keys;
  }

  // At z5 a canvas covers 262,144 Squadrats. Skip empty 32×32 blocks
  // instead of probing every possible cell or walking the rider's history.
  function indexedTiles(pairs) {
    const keys = tileSet(pairs);
    const blocks = new Map();
    for (const key of keys) {
      const block = tileKey(Math.floor(key / 131072 / 32), Math.floor(key % 131072 / 32));
      if (!blocks.has(block)) blocks.set(block, []);
      blocks.get(block).push(key);
    }
    return { keys, blocks };
  }

  function forEachCell(tiles, x0, y0, count, draw) {
    if (count < 32) {
      for (let x = x0; x < x0 + count; x++) {
        for (let y = y0; y < y0 + count; y++) {
          const key = tileKey(x, y);
          if (tiles.keys.has(key)) draw(x, y, key);
        }
      }
    } else {
      // Powers of two ensure the canvas contains only complete blocks.
      for (let x = x0; x < x0 + count; x += 32) {
        for (let y = y0; y < y0 + count; y += 32) {
          const block = tiles.blocks.get(tileKey(x / 32, y / 32));
          if (block) for (const key of block) draw(Math.floor(key / 131072), key % 131072, key);
        }
      }
    }
  }

  let squadratsLayer, onSquadratsVisible;
  let settingVisibility = false;
  let sqOptions = {
    visible: false,
    grid_mode: "auto",
    opacity: 0.26,
    show_grid: true,
    show_yard: true,
    show_uber: true,
    show_targets: false,
    show_route_new: true,
  };
  let sq14, sq17, sq17Locked;
  let pendingRoute14 = null, pendingRoute17 = null;
  const sqCanvases = new Map();
  const sqRouteCanvases = new Map();
  const paintedRoutes = new WeakSet();
  let sqFrame = null;
  let redrawHistory = false;

  // Chromium rasterizes a path with thousands of disjoint rects
  // superlinearly. Tiny cells are averaged into pixel coverage; larger cells
  // are merged into horizontal runs or drawn in bounded rect batches.
  const RECT_BATCH = 256;
  let sqRaster = null;

  function getSquadratsRaster(ctx) {
    const width = ctx.canvas.width, height = ctx.canvas.height;
    if (!sqRaster || sqRaster.width !== width || sqRaster.height !== height) {
      const pixels = width * height;
      sqRaster = {
        width, height, pixelScale: width / 256,
        image: new ImageData(width, height),
        coverage: new Float32Array(pixels),
        touched: new Uint32Array(pixels),
        touchedCount: 0,
        minX: width, maxX: -1, minY: height, maxY: -1,
        lastMinX: width, lastMaxX: -1, lastMinY: height, lastMaxY: -1,
        active: false,
      };
    }
    sqRaster.touchedCount = 0;
    sqRaster.minX = width;
    sqRaster.maxX = -1;
    sqRaster.minY = height;
    sqRaster.maxY = -1;
    return sqRaster;
  }

  function addRasterRect(raster, x, y, w, h) {
    const s = raster.pixelScale;
    const x0 = x * s, y0 = y * s, x1 = (x + w) * s, y1 = (y + h) * s;
    const ix0 = Math.max(0, Math.floor(x0));
    const ix1 = Math.min(raster.width, Math.ceil(x1));
    const iy0 = Math.max(0, Math.floor(y0));
    const iy1 = Math.min(raster.height, Math.ceil(y1));
    if (ix1 <= ix0 || iy1 <= iy0) return;
    if (ix0 < raster.minX) raster.minX = ix0;
    if (ix1 - 1 > raster.maxX) raster.maxX = ix1 - 1;
    if (iy0 < raster.minY) raster.minY = iy0;
    if (iy1 - 1 > raster.maxY) raster.maxY = iy1 - 1;
    const coverage = raster.coverage, touched = raster.touched;
    let touchedCount = raster.touchedCount;
    for (let py = iy0; py < iy1; py++) {
      const oy = Math.min(y1, py + 1) - Math.max(y0, py);
      if (oy <= 0) continue;
      const row = py * raster.width;
      for (let px = ix0; px < ix1; px++) {
        const ox = Math.min(x1, px + 1) - Math.max(x0, px);
        if (ox <= 0) continue;
        const index = row + px;
        if (coverage[index] === 0) touched[touchedCount++] = index;
        coverage[index] += ox * oy;
      }
    }
    raster.touchedCount = touchedCount;
  }

  function compositeRaster(raster, red, green, blue, alpha) {
    const data = raster.image.data;
    if (!raster.active) {
      if (raster.lastMaxX >= raster.lastMinX) {
        const stride = raster.width * 4;
        if (raster.lastMinX === 0 && raster.lastMaxX === raster.width - 1) {
          data.fill(0, raster.lastMinY * stride, (raster.lastMaxY + 1) * stride);
        } else {
          const start = raster.lastMinX * 4, end = (raster.lastMaxX + 1) * 4;
          for (let y = raster.lastMinY; y <= raster.lastMaxY; y++) {
            data.fill(0, y * stride + start, y * stride + end);
          }
        }
      }
      raster.active = true;
    }
    const touched = raster.touched, coverage = raster.coverage;
    const count = raster.touchedCount;
    const layerAlpha = Math.min(1, alpha);
    for (let i = 0; i < count; i++) {
      const index = touched[i];
      const a = Math.min(1, coverage[index]) * layerAlpha;
      coverage[index] = 0;
      if (a <= 0) continue;
      const di = index * 4;
      const da = data[di + 3] / 255;
      const outA = a + da * (1 - a);
      if (outA <= 0) continue;
      const keep = (1 - a) * da;
      data[di] = Math.round((red * a + data[di] * keep) / outA);
      data[di + 1] = Math.round((green * a + data[di + 1] * keep) / outA);
      data[di + 2] = Math.round((blue * a + data[di + 2] * keep) / outA);
      data[di + 3] = Math.round(outA * 255);
    }
    raster.touchedCount = 0;
  }

  function flushRaster(ctx) {
    const raster = sqRaster;
    if (!raster || !raster.active) return;
    const x = raster.minX, y = raster.minY;
    const w = raster.maxX - x + 1, h = raster.maxY - y + 1;
    if (w > 0 && h > 0) {
      ctx.putImageData(raster.image, 0, 0, x, y, w, h);
      raster.lastMinX = x;
      raster.lastMaxX = raster.maxX;
      raster.lastMinY = y;
      raster.lastMaxY = raster.maxY;
    }
    raster.active = false;
  }

  function drawRectPath(ctx, rects, style, stroke, lineWidth) {
    if (!rects.length) return;
    if (stroke) {
      ctx.strokeStyle = style;
      ctx.lineWidth = lineWidth;
    } else {
      ctx.fillStyle = style;
    }
    ctx.beginPath();
    for (let i = 0; i < rects.length; i += 4) {
      ctx.rect(rects[i], rects[i + 1], rects[i + 2], rects[i + 3]);
    }
    if (stroke) ctx.stroke();
    else ctx.fill();
  }

  // Separate fills that share a device pixel leave a light seam between two batches. Moving the
  // horizontal edges to whole device pixels keeps rows apart, also at 110% browser zoom.
  function alignRowsToPixels(ctx, rects) {
    const scale = ctx.canvas.height / 256;
    for (let i = 0; i < rects.length; i += 4) {
      const top = Math.round(rects[i + 1] * scale) / scale;
      const bottom = Math.round((rects[i + 1] + rects[i + 3]) * scale) / scale;
      rects[i + 1] = top;
      rects[i + 3] = bottom - top;
    }
  }

  function drawFills(ctx, rects, style, onePath) {
    if (onePath || rects.length <= RECT_BATCH * 4) return drawRectPath(ctx, rects, style, false);
    alignRowsToPixels(ctx, rects);
    drawRectBatches(ctx, rects, style, false);
  }

  function drawRectBatches(ctx, rects, style, stroke, lineWidth) {
    if (!rects.length) return;
    const step = RECT_BATCH * 4;
    if (stroke) {
      ctx.strokeStyle = style;
      ctx.lineWidth = lineWidth;
    } else {
      ctx.fillStyle = style;
    }
    for (let start = 0; start < rects.length; start += step) {
      const end = Math.min(rects.length, start + step);
      ctx.beginPath();
      for (let i = start; i < end; i += 4) {
        ctx.rect(rects[i], rects[i + 1], rects[i + 2], rects[i + 3]);
      }
      if (stroke) ctx.stroke();
      else ctx.fill();
    }
  }

  function paintGrid(ctx, coords, data, zoom, routeOnly) {
    const size = 256 * 2 ** (coords.z - zoom);
    const count = Math.max(1, 256 / size);
    const tilesAtZ = 2 ** coords.z;
    const wrappedX = ((coords.x % tilesAtZ) + tilesAtZ) % tilesAtZ;
    const left = wrappedX * 256, top = coords.y * 256;
    const x0 = Math.floor(left / size), y0 = Math.floor(top / size);
    const { visited, yard, targets, route, uber } = data;
    const { opacity, show_grid, show_yard, show_targets, show_route_new, show_uber } = sqOptions;
    const maxTile = 2 ** zoom;
    const pixelScale = ctx.canvas.width / 256;
    const smallData = (routeOnly ? route?.keys.size : visited.keys.size) <= 4096;
    const pixelMode = !smallData && size <= 4 && size * pixelScale <= 4;
    const baseX = x0 * size - left, baseY = y0 * size - top;
    if (routeOnly) {
      if (!show_route_new || !route?.keys.size) return;
      if (pixelMode) {
        let raster = null;
        const strokeRects = size >= 4 ? [] : null;
        forEachCell(route, x0, y0, count, (x, y) => {
          if (!raster) raster = getSquadratsRaster(ctx);
          const px = x * size - left, py = y * size - top;
          addRasterRect(raster, px, py, size, size);
          if (strokeRects) strokeRects.push(px + 1, py + 1, size - 2, size - 2);
        });
        if (!raster || raster.touchedCount === 0) return;
        paintedRoutes.add(ctx.canvas);
        compositeRaster(raster, 5, 194, 131, Math.min(.85, opacity * 1.4));
        flushRaster(ctx);
        if (strokeRects) drawRectBatches(ctx, strokeRects, "#00855e", true, 2);
        return;
      }
      let grid = null, rows = null, sparse = null;
      forEachCell(route, x0, y0, count, (x, y) => {
        if (grid) {
          const row = y - y0;
          grid[row * count + x - x0] = 1;
          rows[row] = 1;
        } else {
          if (!sparse) sparse = [];
          sparse.push(x, y);
          if (sparse.length > 256 * 2) {
            grid = new Uint8Array(count * count);
            rows = new Uint8Array(count);
            for (let i = 0; i < sparse.length; i += 2) {
              const row = sparse[i + 1] - y0;
              grid[row * count + sparse[i] - x0] = 1;
              rows[row] = 1;
            }
            sparse = null;
          }
        }
      });
      if (!grid && !sparse) return;
      if (!grid) {
        const fillRects = [], strokeRects = size >= 4 ? [] : null;
        for (let i = 0; i < sparse.length; i += 2) {
          const px = sparse[i] * size - left, py = sparse[i + 1] * size - top;
          fillRects.push(px, py, size, size);
          if (strokeRects) strokeRects.push(px + 1, py + 1, size - 2, size - 2);
        }
        paintedRoutes.add(ctx.canvas);
        drawRectPath(ctx, fillRects, `rgba(5, 194, 131, ${Math.min(.85, opacity * 1.4)})`, false);
        if (strokeRects) drawRectPath(ctx, strokeRects, "#00855e", true, 2);
        return;
      }
      const routeRuns = [];
      const strokeRects = size >= 4 ? [] : null;
      for (let row = 0; row < count; row++) {
        if (!rows[row]) continue;
        const offset = row * count, py = baseY + row * size;
        let col = 0;
        while (col < count) {
          if (!grid[offset + col]) {
            col++;
            continue;
          }
          let end = col + 1;
          while (end < count && grid[offset + end]) end++;
          routeRuns.push(baseX + col * size, py, (end - col) * size, size);
          if (strokeRects) {
            for (let k = col; k < end; k++) {
              strokeRects.push(baseX + k * size + 1, py + 1, size - 2, size - 2);
            }
          }
          col = end;
        }
      }
      if (!routeRuns.length) return;
      paintedRoutes.add(ctx.canvas);
      drawFills(ctx, routeRuns, `rgba(5, 194, 131, ${Math.min(.85, opacity * 1.4)})`, smallData);
      if (strokeRects) drawRectBatches(ctx, strokeRects, "#00855e", true, 2);
      return;
    }
    ctx.save();
    if (show_grid && size >= 8) {
      ctx.fillStyle = "rgba(54, 60, 92, 0.19)";
      ctx.beginPath();
      // Above the native zoom a cell spans several Leaflet canvases.
      if (left % size === 0) {
        for (let x = 0; x < 256; x += size) ctx.rect(x, 0, 1, 256);
      }
      if (top % size === 0) {
        for (let y = 0; y < 256; y += size) ctx.rect(0, y, 256, 1);
      }
      ctx.fill();
    }

    if (pixelMode) {
      let raster = null;
      forEachCell(visited, x0, y0, count, (x, y, key) => {
        if (show_yard && yard.has(key)) return;
        if (!raster) raster = getSquadratsRaster(ctx);
        addRasterRect(raster, x * size - left, y * size - top, size, size);
      });
      if (raster?.touchedCount) compositeRaster(raster, 239, 89, 107, opacity);
      if (show_yard) {
        forEachCell(visited, x0, y0, count, (x, y, key) => {
          if (!yard.has(key)) return;
          if (!raster) raster = getSquadratsRaster(ctx);
          addRasterRect(raster, x * size - left, y * size - top, size, size);
        });
        if (raster?.touchedCount) compositeRaster(raster, 156, 74, 166, opacity * 1.12);
        // Keep edges inside their cell so clipping at Leaflet tile seams
        // never cuts the perimeter in half, even above the native zoom.
        const w = Math.min(2, size / 3);
        forEachCell(visited, x0, y0, count, (x, y, key) => {
          if (!yard.has(key)) return;
          if (!raster) raster = getSquadratsRaster(ctx);
          const px = x * size - left, py = y * size - top;
          const westX = (x + maxTile - 1) % maxTile;
          const eastX = (x + 1) % maxTile;
          const north = !y || !yard.has(key - 1);
          const south = y === maxTile - 1 || !yard.has(key + 1);
          const west = !yard.has(tileKey(westX, y));
          const east = !yard.has(tileKey(eastX, y));
          if (north) addRasterRect(raster, px, py, size, w);
          if (south) addRasterRect(raster, px, py + size - w, size, w);
          const vy = py + (north ? w : 0);
          const vh = size - (north ? w : 0) - (south ? w : 0);
          if (west) addRasterRect(raster, px, vy, w, vh);
          if (east) addRasterRect(raster, px + size - w, vy, w, vh);
        });
        if (raster?.touchedCount) compositeRaster(raster, 103, 57, 147, 1);
      }
      flushRaster(ctx);
    } else {
      let grid = null, rows = null, sparse = null;
      forEachCell(visited, x0, y0, count, (x, y, key) => {
        const value = show_yard && yard.has(key) ? 2 : 1;
        if (grid) {
          const row = y - y0;
          grid[row * count + x - x0] = value;
          rows[row] = 1;
        } else {
          if (!sparse) sparse = [];
          sparse.push(x, y, key, value);
          if (sparse.length > 256 * 4) {
            grid = new Uint8Array(count * count);
            rows = new Uint8Array(count);
            for (let i = 0; i < sparse.length; i += 4) {
              const row = sparse[i + 1] - y0;
              grid[row * count + sparse[i] - x0] = sparse[i + 3];
              rows[row] = 1;
            }
            sparse = null;
          }
        }
      });
      if (!grid && sparse?.length) {
        const coralRects = [], yardRects = [], borderRects = [], perimeterRects = [];
        const w = Math.min(2, size / 3);
        for (let i = 0; i < sparse.length; i += 4) {
          const x = sparse[i], y = sparse[i + 1], key = sparse[i + 2], value = sparse[i + 3];
          const px = x * size - left, py = y * size - top;
          if (value === 1) coralRects.push(px, py, size, size);
          else yardRects.push(px, py, size, size);
          if (size >= 6) borderRects.push(px + .5, py + .5, size - 1, size - 1);
          if (value === 2) {
            const westX = (x + maxTile - 1) % maxTile;
            const eastX = (x + 1) % maxTile;
            if (!yard.has(tileKey(westX, y))) perimeterRects.push(px, py, w, size);
            if (!yard.has(tileKey(eastX, y))) perimeterRects.push(px + size - w, py, w, size);
            if (!y || !yard.has(key - 1)) perimeterRects.push(px, py, size, w);
            if (y === maxTile - 1 || !yard.has(key + 1)) perimeterRects.push(px, py + size - w, size, w);
          }
        }
        drawRectPath(ctx, coralRects, `rgba(239, 89, 107, ${opacity})`, false);
        drawRectPath(ctx, yardRects, `rgba(156, 74, 166, ${opacity * 1.12})`, false);
        if (borderRects.length) drawRectPath(ctx, borderRects, "rgba(169, 45, 80, 0.26)", true, 1);
        drawRectPath(ctx, perimeterRects, "#673993", false);
      } else if (grid) {
        const coralRects = [], yardRects = [], borderRects = [];
        const perimeterBatches = [];
        let perimeterBatch = [], perimeterBatchRects = 0;
        const w = Math.min(2, size / 3);
        for (let row = 0; row < count; row++) {
          if (!rows[row]) continue;
          const offset = row * count, py = baseY + row * size;
          let col = 0;
          while (col < count) {
            const value = grid[offset + col];
            if (!value) {
              col++;
              continue;
            }
            let end = col + 1;
            while (end < count && grid[offset + end] === value) end++;
            const px = baseX + col * size;
            if (value === 1) coralRects.push(px, py, (end - col) * size, size);
            else yardRects.push(px, py, (end - col) * size, size);
            if (size >= 6) {
              for (let k = col; k < end; k++) {
                borderRects.push(baseX + k * size + .5, py + .5, size - 1, size - 1);
              }
            }
            if (value === 2) {
              for (let k = col; k < end; k++) {
                if (perimeterBatchRects >= RECT_BATCH - 4) {
                  perimeterBatches.push(perimeterBatch);
                  perimeterBatch = [];
                  perimeterBatchRects = 0;
                }
                const x = x0 + k, y = y0 + row;
                const key = tileKey(x, y);
                const cellX = baseX + k * size;
                const westX = (x + maxTile - 1) % maxTile;
                const eastX = (x + 1) % maxTile;
                const north = !y || !yard.has(key - 1);
                const south = y === maxTile - 1 || !yard.has(key + 1);
                const west = !yard.has(tileKey(westX, y));
                const east = !yard.has(tileKey(eastX, y));
                if (north) { perimeterBatch.push(cellX, py, size, w); perimeterBatchRects++; }
                if (south) { perimeterBatch.push(cellX, py + size - w, size, w); perimeterBatchRects++; }
                const vy = py + (north ? w : 0);
                const vh = size - (north ? w : 0) - (south ? w : 0);
                if (west) { perimeterBatch.push(cellX, vy, w, vh); perimeterBatchRects++; }
                if (east) { perimeterBatch.push(cellX + size - w, vy, w, vh); perimeterBatchRects++; }
              }
            }
            col = end;
          }
        }
        drawFills(ctx, coralRects, `rgba(239, 89, 107, ${opacity})`, smallData);
        drawFills(ctx, yardRects, `rgba(156, 74, 166, ${opacity * 1.12})`, smallData);
        if (borderRects.length) drawRectBatches(ctx, borderRects, "rgba(169, 45, 80, 0.26)", true, 1);
        if (perimeterBatch.length) perimeterBatches.push(perimeterBatch);
        for (const batch of perimeterBatches) drawRectBatches(ctx, batch, "#673993", false);
      }
    }

    if (show_targets && size >= 8) {
      const frames = [], arms = [];
      const arm = Math.min(9, size / 3);
      forEachCell(targets, x0, y0, count, (x, y) => {
        const px = x * size - left + 1, py = y * size - top + 1;
        frames.push(px, py, size - 2, size - 2);
        arms.push(px, py, arm, 3, px, py, 3, arm);
      });
      if (frames.length) {
        ctx.setLineDash([4, 3]);
        drawRectBatches(ctx, frames, "#bb6505", true, 1.5);
        ctx.setLineDash([]);
        drawRectBatches(ctx, arms, "#bb6505", false);
      }
    }
    if (show_uber && uber && uber.size > 0) {
      const span = size * uber.size;
      const w = Math.min(5, span / 2);
      const px = uber.x * size - left + w / 2, py = uber.y * size - top + w / 2;
      const rw = span - w;
      if (px + rw + w >= 0 && px - w <= 256 && py + rw + w >= 0 && py - w <= 256) {
        ctx.lineWidth = w;
        ctx.strokeStyle = zoom === 14 ? "#714010" : "#ffffff";
        ctx.strokeRect(px, py, rw, rw);
        ctx.lineWidth = w * .6;
        ctx.strokeStyle = zoom === 14 ? "#ffcc44" : "#2659e0";
        ctx.strokeRect(px, py, rw, rw);
      }
    }
    ctx.restore();
  }

  function paintSquadrats(canvas, coords, routeOnly) {
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    if (!routeOnly || paintedRoutes.delete(canvas)) ctx.clearRect(0, 0, 256, 256);
    if (!sq14 || coords.z < 5) return;
    const mode = sqOptions.grid_mode;
    const hasFine = !sq17Locked && sq17.visited.keys.size > 0;
    const autoFine = coords.z >= 14 && hasFine;
    const show14 = mode === "z14" || mode === "both" || (mode === "auto" && !autoFine)
      || (mode === "z17" && (!hasFine || coords.z < 10));
    const show17 = hasFine && ((mode === "z17" && coords.z >= 10)
      || (mode === "both" && coords.z >= 13)
      || (mode === "auto" && autoFine));
    if (show14) paintGrid(ctx, coords, sq14, 14, routeOnly);
    if (show17) paintGrid(ctx, coords, sq17, 17, routeOnly);
  }

  function repaintSquadrats(routeOnly = false) {
    if (!sqCanvases.size) return;
    if (!routeOnly) redrawHistory = true;
    if (sqFrame !== null) return;
    sqFrame = requestAnimationFrame(() => {
      sqFrame = null;
      if (redrawHistory) {
        for (const [canvas, coords] of sqCanvases) paintSquadrats(canvas, coords, false);
        redrawHistory = false;
      }
      for (const [canvas, coords] of sqRouteCanvases) paintSquadrats(canvas, coords, true);
    });
  }

  function createSquadratsLayer() {
    const pane = map.createPane("squadratsPane");
    pane.style.zIndex = "350";
    pane.style.pointerEvents = "none";
    const Grid = L.GridLayer.extend({
      createTile(coords) {
        const tile = document.createElement("canvas");
        tile.width = tile.height = Math.round(256 * (window.devicePixelRatio || 1));
        tile.getContext("2d")?.scale(tile.width / 256, tile.height / 256);
        this.options.canvases.set(tile, coords);
        paintSquadrats(tile, coords, this.options.routeOnly);
        return tile;
      },
    });
    // Route edits only repaint the transparent upper grid. Dense visited
    // tiles, Yard outlines and trophy frames stay in the lower grid.
    function grid(canvases, routeOnly) {
      canvases.clear();
      const layer = new Grid({ pane: "squadratsPane", minZoom: 5, keepBuffer: 1, canvases, routeOnly });
      layer.on("tileunload", ({ tile }) => canvases.delete(tile));
      return layer;
    }
    return L.layerGroup([grid(sqCanvases, false), grid(sqRouteCanvases, true)]);
  }

  // Cache failures (including private browsing and quota limits) must never
  // prevent an online sync. Close after the transaction, including on abort.
  async function squadratsCache(mode, operation) {
    try {
      return await new Promise((resolve, reject) => {
        const request = indexedDB.open("brouter-squadrats", 1);
        request.onupgradeneeded = () => request.result.createObjectStore("tiles");
        request.onerror = () => reject(request.error);
        request.onblocked = () => {
          // A blocked request can still succeed later. Discard stale writes.
          request.onsuccess = () => request.result.close();
          reject();
        };
        request.onsuccess = () => {
          const db = request.result;
          try {
            const tx = db.transaction("tiles", mode);
            const result = operation(tx.objectStore("tiles"));
            tx.oncomplete = () => {
              db.close();
              resolve(result?.result ?? null);
            };
            tx.onabort = () => {
              db.close();
              reject(tx.error);
            };
          } catch (error) {
            db.close();
            reject(error);
          }
        };
      });
    } catch {
      return null;
    }
  }

  function buildPoiPopup(poi, marker) {
    const bg = poi.color || "#2563eb";
    const linkEls = [
      extLink(poi.website, "Website"),
      extLink(poi.osm_url, "OSM"),
    ].filter(Boolean);

    return el(
      "div",
      { class: "poi-popup" },
      el(
        "div",
        { class: "poi-popup-head" },
        el("span", { class: "poi-popup-cat", style: { background: bg } }, poi.category_label || "POI"),
        typeof poi.route_dist_m === "number" &&
          el("span", { class: "poi-popup-km" }, `km ${(poi.route_dist_m / 1000).toFixed(1)}`)
      ),
      el("div", { class: "poi-popup-title" }, poi.name || "Point of interest"),
      poi.detail && el("div", { class: "poi-popup-meta" }, poi.detail),
      poi.opening_hours && el("div", { class: "poi-popup-meta" }, `Hours: ${poi.opening_hours}`),
      poi.phone && el("div", { class: "poi-popup-meta" }, `Tel: ${poi.phone}`),
      linkEls.length > 0 && el("div", { class: "poi-popup-links" }, linkEls),
      el(
        "div",
        { class: "poi-popup-actions" },
        el(
          "button",
          {
            type: "button",
            class: "poi-popup-btn poi-popup-btn-primary",
            onClick: (ev) => {
              ev.stopPropagation();
              if (callbacks.onPoiAddVia) callbacks.onPoiAddVia(poi.lon, poi.lat, poi.name);
              marker.closePopup();
            },
          },
          "+ Via-point"
        ),
        el(
          "button",
          {
            type: "button",
            class: "poi-popup-btn",
            onClick: (ev) => {
              ev.stopPropagation();
              if (callbacks.onPoiTogglePin) callbacks.onPoiTogglePin(poi.id);
              marker.closePopup();
            },
          },
          poi.pinned ? "Unpin GPX" : "Pin to GPX"
        )
      )
    );
  }

  function openStopPopup(rec, byKeyboard) {
    const index = waypointMarkers.indexOf(rec);
    const content = el(
      "div",
      { class: "poi-popup" },
      el("div", { class: "poi-popup-title" }, rec.title),
      !rec.locked && el(
        "div",
        { class: "poi-popup-actions" },
        el("button", {
          type: "button",
          class: "poi-popup-btn",
          // A second click while the popup fades out must not remove the next stop.
          onClick: () => stopPopup === popup && callbacks.onWaypointRightClick?.(index),
        }, "Remove stop")
      )
    );
    rec.marker.closeTooltip();
    // Keep it clear of the search box above and the buttons at the right and below.
    const popup = L.popup({
      maxWidth: 200,
      offset: [0, -12],
      closeOnClick: false,
      closeOnEscapeKey: false,
      autoPanPaddingTopLeft: [12, 76],
      autoPanPaddingBottomRight: [64, 96],
    });
    popup.index = index;
    popup.on("remove", () => {
      stopPopup = null;
      if (!popup.getElement().contains(document.activeElement)) return;
      // Back to the stop, or to the one that took its place. A focused stop shows its
      // tooltip, which would only be in the way after a click or tap.
      const next = byKeyboard && waypointMarkers[Math.min(index, waypointMarkers.length - 1)];
      (next ? next.marker.getElement() : map.getContainer()).focus({ preventScroll: true });
    });
    popup.setLatLng(rec.marker.getLatLng()).setContent(content).openOn(map);
    stopPopup = popup;
    const box = popup.getElement();
    box.setAttribute("role", "dialog");
    box.setAttribute("aria-label", rec.name);
    if (byKeyboard) {
      // Holding Enter must not press the button as well.
      box.addEventListener("keydown", (ev) => ev.repeat && ev.key !== "Tab" && ev.preventDefault());
      box.querySelector("button, .leaflet-popup-close-button").focus({ preventScroll: true });
    } else {
      // Screen readers click as well. They announce the dialog when it gets the focus.
      box.tabIndex = -1;
      box.focus({ preventScroll: true });
    }
  }

  function closeStopPopup() {
    const open = stopPopup !== null;
    stopPopup?.close();
    return open;
  }

  function onStopClick(tapped, ev) {
    const at = map.mouseEventToLatLng(ev.originalEvent);
    if (drawing) {
      callbacks.onMapClick?.(...lonLat(at));
      return;
    }
    // Touch areas of close stops overlap, so the nearest stop counts, not the topmost.
    const distance = (r) => at.distanceTo(r.marker.getLatLng());
    const rec = waypointMarkers.reduce((a, b) => (distance(b) < distance(a) ? b : a), tapped);
    const wasOpen = stopPopup?.index === waypointMarkers.indexOf(rec);
    closeStopPopup();
    if (!wasOpen) openStopPopup(rec, false);
  }

  function selectionPointAt(points, index) {
    const i = Math.floor(index), t = index - i;
    if (i >= points.length - 1) return points[points.length - 1];
    if (!t) return points[i];
    const a = points[i], b = points[i + 1];
    return L.latLng(a.lat + t * (b.lat - a.lat), a.lng + t * (b.lng - a.lng));
  }

  function selectionBounds(points, start, end) {
    const a = selectionPointAt(points, start), b = selectionPointAt(points, end);
    let minLat = Math.min(a.lat, b.lat), maxLat = Math.max(a.lat, b.lat);
    let minLon = Math.min(a.lng, b.lng), maxLon = Math.max(a.lng, b.lng);
    for (let i = Math.floor(start) + 1, last = Math.ceil(end); i < last; i++) {
      const p = points[i];
      minLat = Math.min(minLat, p.lat);
      maxLat = Math.max(maxLat, p.lat);
      minLon = Math.min(minLon, p.lng);
      maxLon = Math.max(maxLon, p.lng);
    }
    return L.latLngBounds([minLat, minLon], [maxLat, maxLon]);
  }

  function selectionWorld(rc) {
    if (!rc.selectionWorld) {
      const points = rc.latlngs;
      const wx = new Float64Array(points.length);
      const wy = new Float64Array(points.length);
      for (let i = 0; i < points.length; i++) {
        const lat = Math.max(-85.0511287798, Math.min(85.0511287798, points[i].lat)) * (Math.PI / 180);
        wx[i] = 256 * ((points[i].lng + 180) / 360);
        wy[i] = 128 * (1 - Math.log(Math.tan(lat) + 1 / Math.cos(lat)) / Math.PI);
      }
      rc.selectionWorld = { wx, wy };
    }
    return rc.selectionWorld;
  }

  function selectionView(rc) {
    const zoom = map.getZoom();
    const origin = map.getPixelOrigin();
    const size = map.getSize();
    const tl = map.containerPointToLayerPoint([0, 0]);
    const key = `${zoom}|${origin.x}|${origin.y}|${tl.x}|${tl.y}|${size.x}|${size.y}`;
    if (rc.selectionView && rc.selectionView.key === key) return rc.selectionView.runs;
    const { wx, wy } = selectionWorld(rc);
    const count = rc.latlngs.length;
    const scale = Math.pow(2, zoom);
    const ox = origin.x, oy = origin.y;
    const marginX = size.x * SELECTION_PADDING + SELECTION_MARGIN;
    const marginY = size.y * SELECTION_PADDING + SELECTION_MARGIN;
    const minX = tl.x - marginX, minY = tl.y - marginY;
    const maxX = tl.x + size.x + marginX, maxY = tl.y + size.y + marginY;
    const runs = [];
    let run = null;
    let keptX = 0, keptY = 0, lastI = 0, lastPushed = true;
    const flush = () => {
      if (!run) return;
      if (!lastPushed) run.push(lastI);
      if (run.length >= 2) runs.push(run);
      run = null;
    };
    const push = (i, x, y) => {
      if (!run) {
        run = [i];
        keptX = x;
        keptY = y;
        lastI = i;
        lastPushed = true;
        return;
      }
      lastI = i;
      const dx = x - keptX, dy = y - keptY;
      if (dx * dx + dy * dy > SELECTION_TOL2) {
        run.push(i);
        keptX = x;
        keptY = y;
        lastPushed = true;
      } else {
        lastPushed = false;
      }
    };
    if (count >= 2) {
      let prevX = Math.round(wx[0] * scale) - ox;
      let prevY = Math.round(wy[0] * scale) - oy;
      for (let i = 1; i < count; i++) {
        const x = Math.round(wx[i] * scale) - ox;
        const y = Math.round(wy[i] * scale) - oy;
        if (
          (prevX < minX && x < minX) || (prevX > maxX && x > maxX) ||
          (prevY < minY && y < minY) || (prevY > maxY && y > maxY)
        ) {
          flush();
        } else {
          if (!run) push(i - 1, prevX, prevY);
          push(i, x, y);
        }
        prevX = x;
        prevY = y;
      }
      flush();
    }
    rc.selectionView = { key, runs };
    return runs;
  }

  function selectionParts(rc, points, start, end, atStart, atEnd) {
    const runs = selectionView(rc);
    const parts = [];
    for (let r = 0; r < runs.length; r++) {
      const run = runs[r];
      const first = run[0], last = run[run.length - 1];
      if (last <= start || first >= end) continue;
      const part = [];
      if (start >= first && start <= last) part.push(atStart);
      for (let k = 0; k < run.length; k++) {
        const i = run[k];
        if (i > start && i < end) part.push(points[i]);
      }
      if (end >= first && end <= last) part.push(atEnd);
      if (part.length >= 2) parts.push(part);
    }
    return parts;
  }

  function scheduleSelectionApply(start, end, reveal) {
    pendingSelection = { start, end, reveal };
    if (selRaf !== null) return;
    selRaf = requestAnimationFrame(() => {
      selRaf = null;
      const next = pendingSelection;
      pendingSelection = null;
      if (next) applyRouteSelection(next.start, next.end, next.reveal);
    });
  }

  function refreshSelectionOnViewChange() {
    if (!selection || pendingSelection || selection.cache !== routeCache) return;
    scheduleSelectionApply(selection.start, selection.end, false);
  }

  function applyRouteSelection(start, end, reveal) {
    if (!routeHitLine || !routeCache || !(start < end)) {
      selection?.group.remove();
      selection = null;
      return;
    }

    // The hit line has one vertex per route point even in slope mode.
    const points = routeCache.latlngs;
    if (!points || points.length < 2) {
      selection?.group.remove();
      selection = null;
      return;
    }
    const maxIdx = points.length - 1;
    const clampedStart = Math.max(0, Math.min(maxIdx, Number(start)));
    const clampedEnd = Math.max(0, Math.min(maxIdx, Number(end)));
    if (!(clampedStart < clampedEnd)) {
      selection?.group.remove();
      selection = null;
      return;
    }
    const atStart = selectionPointAt(points, clampedStart);
    const atEnd = selectionPointAt(points, clampedEnd);
    const bounds = reveal && !previewShown ? selectionBounds(points, clampedStart, clampedEnd) : null;
    const willFit = Boolean(bounds && !map.getBounds().contains(bounds));
    // Update the same SVG paths while dragging, including both endpoint dots.
    if (!selection) {
      const group = L.featureGroup();
      if (!previewShown) group.addTo(map);
      const casing = L.polyline([], {
        ...LINE_CAPS, weight: 11, color: "#1e293b", renderer: svgRenderer,
      }).addTo(group);
      const line = L.polyline([], {
        ...LINE_CAPS, weight: 7, color: "#fbbf24", className: "route-selection", renderer: svgRenderer,
      }).addTo(group);
      const dot = (pt) => L.circleMarker(pt, {
        radius: 6, color: "#1e293b", weight: 3, fillColor: "#fbbf24",
        fillOpacity: 1, interactive: false, renderer: svgRenderer,
      }).addTo(group);
      selection = { group, casing, line, first: dot(atStart), last: dot(atEnd) };
    }
    selection.first.setLatLng(atStart);
    selection.last.setLatLng(atEnd);
    selection.cache = routeCache;
    selection.start = clampedStart;
    selection.end = clampedEnd;
    const parts = selectionParts(routeCache, points, clampedStart, clampedEnd, atStart, atEnd);
    const latlngs = parts.length === 0 ? [] : parts.length === 1 ? parts[0] : parts;
    selection.casing.setLatLngs(latlngs);
    selection.line.setLatLngs(latlngs);
    // The part that is already in view stays visible until the map has moved.
    if (willFit) map.fitBounds(bounds, { padding: [36, 36], maxZoom: map.getZoom() });
  }

  function buildSlopeGroup(slopeFlat, slopeColors, slopeCounts) {
    const group = L.layerGroup();
    if (!slopeFlat || !slopeColors || !slopeCounts) return group;
    let pairOffset = 0;
    const totalPairs = slopeFlat.length >> 1;
    const nRuns = Math.min(slopeColors.length, slopeCounts.length);
    for (let r = 0; r < nRuns; r++) {
      const count = slopeCounts[r];
      if (count >= 2 && pairOffset + count <= totalPairs) {
        const col = SLOPE_PALETTE[slopeColors[r]] || "#315bee";
        L.polyline(flatToLatLngs(slopeFlat, pairOffset, count), {
          color: col,
          weight: 4.8,
          opacity: 0.95,
          renderer: vectorRenderer,
          ...LINE_CAPS,
        }).addTo(group);
      }
      pairOffset += count;
    }
    return group;
  }

  function teardownMap() {
    if (resizeRaf !== null) {
      cancelAnimationFrame(resizeRaf);
      resizeRaf = null;
    }
    if (selRaf !== null) {
      cancelAnimationFrame(selRaf);
      selRaf = null;
    }
    if (sqFrame !== null) {
      cancelAnimationFrame(sqFrame);
      sqFrame = null;
    }
    pendingSelection = null;
    if (resizeObserver) {
      resizeObserver.disconnect();
      resizeObserver = null;
    }
    if (locationControl) {
      locationControl.destroy();
      locationControl = null;
    }
    routeHitLine = null;
    routeCache = null;
    selection = null;
    waypointMarkers = [];
    vectorRenderer = null;
    svgRenderer = null;
    sqRaster = null;
    if (map) {
      map.remove();
      map = null;
      hoverMarker = null;
    }
  }

  window.__brouterMap = {
    destroy() {
      for (const k of Object.keys(callbacks)) callbacks[k] = null;
      onSquadratsVisible = null;
      teardownMap();
    },

    fitGeoBounds(west, south, east, north) {
      map?.fitBounds([[south, west], [north, east]], { padding: [40, 40], maxZoom: 17 });
    },

    setView(lon, lat, zoom) {
      map?.setView([lat, lon], zoom, { animate: false });
    },

    setSquadratsCallbacks(onVisibleChange) {
      onSquadratsVisible = onVisibleChange;
    },

    setSquadratsData(z14, z17, yard14, yard17, targets14, targets17, metaJson) {
      const meta = safeParseJson(metaJson, "setSquadratsData") || {};
      const empty = z14.length === 0 && z17.length === 0;
      const route14 = empty ? null : (pendingRoute14 ?? sq14?.route);
      const route17 = empty ? null : (pendingRoute17 ?? sq17?.route);
      pendingRoute14 = pendingRoute17 = null;
      sq14 = {
        visited: indexedTiles(z14), yard: tileSet(yard14), targets: indexedTiles(targets14),
        uber: meta.z14_uber, route: route14,
      };
      sq17 = {
        visited: indexedTiles(z17), yard: tileSet(yard17), targets: indexedTiles(targets17),
        uber: meta.z17_uber, route: route17,
      };
      sq17Locked = Boolean(meta.z17_locked);
      if (empty) sqRaster = null;
      repaintSquadrats();
    },

    setSquadratsRouteNew(newZ14, newZ17) {
      const r14 = indexedTiles(newZ14);
      const r17 = indexedTiles(newZ17);
      if (!sq14) {
        pendingRoute14 = r14;
        pendingRoute17 = r17;
        return;
      }
      sq14.route = r14;
      sq17.route = r17;
      repaintSquadrats(true);
    },

    setSquadratsOptions(jsonStr) {
      const options = safeParseJson(jsonStr, "setSquadratsOptions");
      if (!options) return;
      const prev = sqOptions;
      const visualChanged = prev.grid_mode !== options.grid_mode
        || prev.opacity !== options.opacity
        || prev.show_grid !== options.show_grid
        || prev.show_yard !== options.show_yard
        || prev.show_uber !== options.show_uber
        || prev.show_targets !== options.show_targets
        || prev.show_route_new !== options.show_route_new;
      sqOptions = options;
      if (!options.visible) sqRaster = null;
      if (!map || !squadratsLayer) return;
      if (map.hasLayer(squadratsLayer) !== options.visible) {
        settingVisibility = true;
        try {
          if (options.visible) map.addLayer(squadratsLayer);
          else map.removeLayer(squadratsLayer);
        } finally {
          settingVisibility = false;
        }
      } else if (visualChanged && options.visible) {
        repaintSquadrats();
      }
    },

    loadSquadratsCache(uid) {
      return squadratsCache("readonly", store => store.get(uid));
    },

    async saveSquadratsCache(uid, timestamp, z14, z17, z17Locked) {
      await squadratsCache("readwrite", store => store.put({ timestamp, z14, z17, z17Locked }, uid));
    },

    async clearSquadratsCache(uid) {
      await squadratsCache("readwrite", store => store.delete(uid));
    },

    init(
      containerId,
      onMapClick,
      onWaypointDrag,
      onWaypointRightClick,
      onNogoRightClick,
      onNogoPolygonRightClick,
      onRouteClick,
      onSavedLegClick,
      onViewChange,
      initialLat,
      initialLon,
      initialZoom
    ) {
      Object.assign(callbacks, {
        onMapClick,
        onWaypointDrag,
        onWaypointRightClick,
        onNogoRightClick,
        onNogoPolygonRightClick,
        onRouteClick,
        onSavedLegClick,
        onViewChange,
      });

      const container = document.getElementById(containerId);
      if (!container) return;
      if (typeof L === "undefined") {
        container.textContent = "Map failed to load: Leaflet library unavailable.";
        container.style.padding = "24px";
        container.style.color = "#b91c1c";
        return;
      }
      teardownMap();

      const osmDe = attachTileErrorHandler(
        L.tileLayer("https://tile.openstreetmap.de/{z}/{x}/{y}.png", {
          maxNativeZoom: 18,
          maxZoom: 19,
          attribution:
            '&copy; <a href="https://www.openstreetmap.org/copyright" target="_blank" rel="noopener noreferrer">OpenStreetMap</a> contributors, tiles by OpenStreetMap.de',
        }),
        "osm-de"
      );
      const osm = attachTileErrorHandler(
        L.tileLayer("https://tile.openstreetmap.org/{z}/{x}/{y}.png", {
          maxZoom: 19,
          attribution: "&copy; OpenStreetMap contributors",
        }),
        "osm"
      );
      const cyclosm = attachTileErrorHandler(
        L.tileLayer(
          "https://{s}.tile-cyclosm.openstreetmap.fr/cyclosm/{z}/{x}/{y}.png",
          {
            maxZoom: 20,
            attribution: "&copy; CyclOSM &amp; OpenStreetMap contributors",
          }
        ),
        "cyclosm"
      );
      const topo = attachTileErrorHandler(
        L.tileLayer("https://{s}.tile.opentopomap.org/{z}/{x}/{y}.png", {
          maxNativeZoom: 17,
          maxZoom: 19,
          attribution: "&copy; OpenTopoMap &amp; OpenStreetMap contributors",
        }),
        "topo"
      );
      const satellite = attachTileErrorHandler(
        L.tileLayer(
          "https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{z}/{y}/{x}",
          {
            maxZoom: 19,
            attribution: "Tiles &copy; Esri &mdash; World Imagery",
          }
        ),
        "satellite"
      );

      const baseLayers = {
        "OSM Germany": osmDe,
        OpenStreetMap: osm,
        CyclOSM: cyclosm,
        OpenTopoMap: topo,
        Satellite: satellite,
      };
      const savedBase = savedBaseLayer();

      map = L.map(container, {
        center: [initialLat, initialLon],
        zoom: initialZoom,
        layers: [Object.hasOwn(baseLayers, savedBase) ? baseLayers[savedBase] : osmDe],
        zoomControl: false,
        worldCopyJump: true,
      });
      map.on("baselayerchange", ({ name }) => {
        try {
          localStorage.setItem(BASE_LAYER_KEY, name);
        } catch {
          // Blocked or full storage only means the choice is not remembered.
        }
      });
      // Mount shared Canvas renderer before SVG renderer inside overlayPane so
      // SVG route-selection highlights always paint above Canvas route polylines.
      vectorRenderer = L.canvas({ padding: 0.5 }).addTo(map);
      svgRenderer = L.svg().addTo(map);
      for (const type of ["pointerdown", "pointermove", "contextmenu"]) {
        container.addEventListener(type, trackPointer, true);
      }

      // Segments overlay is optional via Layer Control so dashed boxes don't clutter the map
      squadratsLayer = createSquadratsLayer();
      if (sqOptions.visible && sq14 && (sq14.visited.keys.size || sq17?.visited.keys.size)) {
        settingVisibility = true;
        try {
          map.addLayer(squadratsLayer);
        } finally {
          settingVisibility = false;
        }
      }
      map.on("overlayadd overlayremove", event => {
        if (event.layer === squadratsLayer && !settingVisibility) {
          onSquadratsVisible?.(event.type === "overlayadd");
        }
      });
      segmentLayer = L.layerGroup();
      savedLegsLayer = L.layerGroup().addTo(map);
      parcoursLayer = L.layerGroup().addTo(map);
      nogoLayer = L.layerGroup().addTo(map);
      nogoPolygonLayer = L.layerGroup().addTo(map);
      draftPolygonLayer = L.layerGroup().addTo(map);
      routeLayer = L.layerGroup().addTo(map);
      previewLayer = L.layerGroup().addTo(map);
      previewShown = false;
      selection = null;
      poiLayer = L.layerGroup().addTo(map);
      weatherLayer = L.layerGroup().addTo(map);
      waypointLayer = L.layerGroup().addTo(map);

      L.control
        .layers(
          baseLayers,
          {
            "Waymarked Cycling": waymarkedLayer("cycling"),
            "Waymarked Hiking": waymarkedLayer("hiking"),
            "Waymarked MTB": waymarkedLayer("mtb"),
            "OSM Points of Interest": poiLayer,
            "Weather & Wind": weatherLayer,
            Squadrats: squadratsLayer,
            "Installed .rd5 Segments": segmentLayer,
            "Mandatory Parcours GPX": parcoursLayer,
            "Planned Free Legs": savedLegsLayer,
          },
          { position: "topright" }
        )
        .addTo(map);

      locationControl = addLocateControl(map);
      L.control.zoom({ position: "bottomright" }).addTo(map);
      L.control.scale({ imperial: false, position: "bottomleft" }).addTo(map);

      map.on("click", (e) => {
        if (closeStopPopup()) return;
        if (callbacks.onMapClick) callbacks.onMapClick(...lonLat(e.latlng));
      });

      map.on("moveend", () => {
        if (callbacks.onViewChange && map) {
          const c = map.getCenter();
          const [lon, lat] = lonLat(c);
          callbacks.onViewChange(map.getZoom(), lat, lon, locationControl.privateView(c));
        }
      });
      map.on("moveend zoomend resize", refreshSelectionOnViewChange);

      if (typeof ResizeObserver !== "undefined") {
        resizeObserver = new ResizeObserver(() => {
          if (resizeRaf !== null) return;
          resizeRaf = requestAnimationFrame(() => {
            resizeRaf = null;
            if (map) map.invalidateSize(false);
          });
        });
        resizeObserver.observe(container);
      }
    },

    invalidateSize() {
      if (map) map.invalidateSize(false);
    },

    showSegmentsOverlay() {
      if (map && segmentLayer && !map.hasLayer(segmentLayer)) {
        segmentLayer.addTo(map);
      }
    },

    setWaypoints(jsonStr, lockEndpoints) {
      if (!map || !waypointLayer) return;
      const pts = safeParseJson(jsonStr, "setWaypoints");
      if (!Array.isArray(pts)) return;
      const locked = Boolean(lockEndpoints);
      const count = pts.length;
      let changed = waypointMarkers.length !== count;

      // Remove surplus markers if the waypoint list shrank
      while (waypointMarkers.length > count) {
        const rec = waypointMarkers.pop();
        waypointLayer.removeLayer(rec.marker);
      }

      // Diff existing markers in place and append only newly added waypoints
      for (let idx = 0; idx < count; idx++) {
        const pt = pts[idx];
        const isStart = idx === 0;
        const isEnd = idx === count - 1;
        const isLockedEnd = locked && (isStart || isEnd);
        const label = isStart ? "A" : isEnd ? "B" : String(idx);
        const baseCls = isStart ? "wpt-start" : isEnd ? "wpt-end" : "wpt-via";
        const cls = isLockedEnd ? `${baseCls} wpt-locked` : baseCls;
        const role = isStart ? "Start" : isEnd ? "Destination" : `Via ${idx}`;
        const name = isLockedEnd
          ? isStart ? "Leg Start" : "Leg End"
          : pt.name ? `${role}: ${pt.name}` : role;
        const hint = !isLockedEnd
          ? "drag to move, right-click to remove"
          : isStart
          ? "anchored to parcours end"
          : "anchored to next parcours start";
        const tip = `${escapeHtml(name)} (${hint})`;
        // The mouse hint does not belong into the popup, the reason for a fixed end does.
        const title = isLockedEnd ? `${name} (${hint})` : name;

        if (idx < waypointMarkers.length) {
          const rec = waypointMarkers[idx];
          const marker = rec.marker;
          marker._wptIdx = idx;
          marker._wptLocked = isLockedEnd;
          if (rec.lat !== pt.lat || rec.lon !== pt.lon) {
            changed = true;
            marker.setLatLng([pt.lat, pt.lon]);
            rec.lat = pt.lat;
            rec.lon = pt.lon;
          }
          if (rec.cls !== cls || rec.label !== label) {
            marker.setIcon(
              L.divIcon({
                className: `brouter-wpt-icon ${cls}`,
                html: `<span>${label}</span>`,
                iconSize: [32, 32],
                iconAnchor: [16, 16],
              })
            );
            rec.cls = cls;
            rec.label = label;
          }
          if (rec.tip !== tip) {
            marker.setTooltipContent(tip);
            Object.assign(rec, { tip, name, title });
            marker.getElement()?.setAttribute("aria-label", name);
            // The place name can arrive while the popup is open.
            if (stopPopup?.index === idx) {
              const box = stopPopup.getElement();
              box.setAttribute("aria-label", name);
              box.querySelector(".poi-popup-title").textContent = title;
            }
          }
          if (rec.locked !== isLockedEnd) {
            changed = true;
            if (isLockedEnd) marker.dragging?.disable();
            else marker.dragging?.enable();
            rec.locked = isLockedEnd;
          }
        } else {
          const icon = L.divIcon({
            className: `brouter-wpt-icon ${cls}`,
            html: `<span>${label}</span>`,
            iconSize: [32, 32],
            iconAnchor: [16, 16],
          });
          const marker = L.marker([pt.lat, pt.lon], {
            draggable: !isLockedEnd,
            zIndexOffset: 1000,
            icon,
          }).addTo(waypointLayer);
          marker._wptIdx = idx;
          marker._wptLocked = isLockedEnd;
          marker.bindTooltip(tip, { direction: "top", offset: [0, -17] });
          marker.on("click", (ev) => onStopClick(rec, ev));
          marker.on("keydown", ({ originalEvent: ev }) => {
            if (drawing || (ev.key !== "Enter" && ev.key !== " ")) return;
            ev.preventDefault();
            closeStopPopup();
            openStopPopup(rec, true);
          });
          marker.on("dragstart", closeStopPopup);
          marker.on("dragend", (ev) => {
            if (marker._wptLocked) return;
            const position = lonLat(ev.target.getLatLng());
            if (callbacks.onWaypointDrag) callbacks.onWaypointDrag(marker._wptIdx, ...position);
          });
          marker.on("contextmenu", (ev) => {
            if (marker._wptLocked) return;
            L.DomEvent.preventDefault(ev);
            L.DomEvent.stopPropagation(ev);
            if (callbacks.onWaypointRightClick) callbacks.onWaypointRightClick(marker._wptIdx);
          });
          const rec = {
            marker,
            lat: pt.lat,
            lon: pt.lon,
            cls,
            label,
            tip,
            name,
            title,
            locked: isLockedEnd,
          };
          waypointMarkers.push(rec);
          marker.getElement()?.setAttribute("aria-label", name);
          marker.getElement()?.setAttribute("aria-haspopup", "dialog");
        }
      }
      if (changed) closeStopPopup();
    },

    setNogos(jsonStr) {
      if (!map || !nogoLayer) return;
      const nogos = safeParseJson(jsonStr, "setNogos");
      if (!Array.isArray(nogos)) return;
      nogoLayer.clearLayers();
      nogos.forEach((n, idx) => {
        const circle = L.circle([n.lat, n.lon], {
          radius: n.radius,
          color: "#dc2626",
          fillColor: "#ef4444",
          fillOpacity: 0.24,
          weight: 2,
          dashArray: "6 4",
          renderer: vectorRenderer,
        }).addTo(nogoLayer);
        circle.bindTooltip(`Nogo ${Math.round(n.radius)} m (right-click to remove)`, {
          sticky: true,
        });
        bindRightClick(circle, "onNogoRightClick", idx);
      });
    },

    setNogoPolygons(jsonStr) {
      if (!map || !nogoPolygonLayer) return;
      const polys = safeParseJson(jsonStr, "setNogoPolygons");
      if (!Array.isArray(polys)) return;
      nogoPolygonLayer.clearLayers();
      polys.forEach((p, idx) => {
        if (!p.points || p.points.length < 3) return;
        const poly = L.polygon(toLatLngs(p.points), {
          color: "#b91c1c",
          fillColor: "#ef4444",
          fillOpacity: 0.24,
          weight: 2,
          dashArray: "6 4",
          renderer: vectorRenderer,
        }).addTo(nogoPolygonLayer);
        poly.bindTooltip(
          `Nogo polygon (${p.points.length} vertices — right-click to remove)`,
          { sticky: true }
        );
        bindRightClick(poly, "onNogoPolygonRightClick", idx);
      });
    },

    setDraftPolygon(jsonStr) {
      if (!map || !draftPolygonLayer) return;
      const pts = safeParseJson(jsonStr, "setDraftPolygon");
      if (!Array.isArray(pts)) return;
      draftPolygonLayer.clearLayers();
      if (pts.length === 0) return;
      const latlngs = toLatLngs(pts);
      const draftStyle = {
        color: "#ea580c",
        weight: 2,
        dashArray: "4 4",
        interactive: false,
        renderer: vectorRenderer,
      };
      if (latlngs.length >= 3) {
        L.polygon(latlngs, { ...draftStyle, fillColor: "#fb923c", fillOpacity: 0.18 }).addTo(
          draftPolygonLayer
        );
      } else if (latlngs.length === 2) {
        L.polyline(latlngs, draftStyle).addTo(draftPolygonLayer);
      }
      latlngs.forEach((ll) => {
        L.circleMarker(ll, {
          radius: 5,
          color: "#ffffff",
          weight: 2,
          fillColor: "#ea580c",
          fillOpacity: 1,
          interactive: false,
          renderer: vectorRenderer,
        }).addTo(draftPolygonLayer);
      });
    },

    closeStopPopup,

    setDrawing(on) {
      drawing = on;
      if (on) closeStopPopup();
    },

    setRouteBinary(coordsFlat, slopeFlat, slopeColors, slopeCounts, useSlope) {
      if (!map || !routeLayer) return;
      if (selRaf !== null) {
        cancelAnimationFrame(selRaf);
        selRaf = null;
      }
      pendingSelection = null;
      routeLayer.clearLayers();
      routeHitLine = null;
      routeCache = null;
      if (!coordsFlat || coordsFlat.length < 4) {
        selection?.group.remove();
        selection = null;
        return;
      }

      const latlngs = flatToLatLngs(coordsFlat, 0, coordsFlat.length >> 1);
      // Crisp white outer casing so route stands out cleanly on OSM/CyclOSM/Topo maps
      L.polyline(latlngs, {
        color: "#ffffff",
        weight: 8,
        opacity: 0.9,
        renderer: vectorRenderer,
        ...LINE_CAPS,
      }).addTo(routeLayer);

      const showingSlope = Boolean(useSlope);
      let classicLine = null;
      let slopeGroup = null;
      if (showingSlope) {
        slopeGroup = buildSlopeGroup(slopeFlat, slopeColors, slopeCounts).addTo(routeLayer);
      } else {
        classicLine = L.polyline(latlngs, {
          color: "#315bee",
          weight: 4.8,
          opacity: 0.95,
          renderer: vectorRenderer,
          ...LINE_CAPS,
        }).addTo(routeLayer);
      }

      // On top, so clicking anywhere along the route inserts a via-point
      routeHitLine = addHitLine(
        routeLayer,
        latlngs,
        "Click route to insert a via-point",
        { sticky: true, opacity: 0.9 },
        (ev) => {
          if (callbacks.onRouteClick) callbacks.onRouteClick(...lonLat(ev.latlng));
        }
      );

      routeCache = {
        latlngs,
        classicLine,
        slopeGroup,
        slopeFlat,
        slopeColors,
        slopeCounts,
        showingSlope,
      };
      // Keep any active selection and hover marker stacked above the route.
      selection?.group.bringToFront();
      hoverMarker?.bringToFront();
    },

    // A preview replaces the previous route on the map until the final route arrives.
    setRoutePreview(coordsFlat) {
      if (!map || !routeLayer || !previewLayer) return;
      previewLayer.clearLayers();
      if (!coordsFlat || coordsFlat.length < 4) {
        previewShown = false;
        if (!map.hasLayer(routeLayer)) {
          routeLayer.addTo(map);
          routeHitLine?.bringToFront();
          selection?.group.addTo(map);
          selection?.group.bringToFront();
        }
        return;
      }
      // The elevation chart still belongs to the previous route, so its marks go as well.
      previewShown = true;
      routeLayer.remove();
      selection?.group.remove();
      hoverMarker?.remove();
      hoverMarker = null;
      const latlngs = flatToLatLngs(coordsFlat, 0, coordsFlat.length >> 1);
      const line = { interactive: false, renderer: vectorRenderer, ...LINE_CAPS };
      L.polyline(latlngs, { ...line, color: "#ffffff", weight: 7, opacity: 0.85 }).addTo(previewLayer);
      L.polyline(latlngs, {
        ...line,
        color: "#315bee",
        weight: 4,
        opacity: 0.8,
        dashArray: "2 9",
      }).addTo(previewLayer);
    },

    setRouteColorMode(useSlope) {
      if (!map || !routeLayer || !routeCache) return;
      const wantSlope = Boolean(useSlope);
      if (routeCache.showingSlope === wantSlope) return;

      if (wantSlope) {
        if (routeCache.classicLine) routeLayer.removeLayer(routeCache.classicLine);
        if (!routeCache.slopeGroup) {
          routeCache.slopeGroup = buildSlopeGroup(
            routeCache.slopeFlat,
            routeCache.slopeColors,
            routeCache.slopeCounts
          );
        }
        routeCache.slopeGroup.addTo(routeLayer);
      } else {
        if (routeCache.slopeGroup) routeLayer.removeLayer(routeCache.slopeGroup);
        if (!routeCache.classicLine) {
          routeCache.classicLine = L.polyline(routeCache.latlngs, {
            color: "#315bee",
            weight: 4.8,
            opacity: 0.95,
            renderer: vectorRenderer,
            ...LINE_CAPS,
          });
        }
        routeCache.classicLine.addTo(routeLayer);
      }
      routeCache.showingSlope = wantSlope;
      routeHitLine?.bringToFront();
      selection?.group.bringToFront();
      hoverMarker?.bringToFront();
    },

    setRouteSelection(start, end, reveal) {
      // Clear immediately or flush immediately when revealing (climb click / drag release).
      if (!routeHitLine || !(start < end) || reveal) {
        if (selRaf !== null) {
          cancelAnimationFrame(selRaf);
          selRaf = null;
        }
        pendingSelection = null;
        applyRouteSelection(start, end, Boolean(reveal));
        return;
      }
      scheduleSelectionApply(start, end, false);
    },

    setParcoursSegments(metaJson, coordsArrays) {
      if (!map || !parcoursLayer) return;
      const segs = safeParseJson(metaJson, "setParcoursSegments");
      if (!Array.isArray(segs)) return;
      parcoursLayer.clearLayers();
      if (segs.length === 0) return;

      for (let i = 0; i < segs.length; i++) {
        const seg = segs[i];
        const flat = coordsArrays?.[i];
        if (!seg.visible || !flat || flat.length < 4) continue;
        const latlngs = flatToLatLngs(flat, 0, flat.length >> 1);
        const col = safeColor(seg.color, "#9333ea");
        const num = seg.index + 1;
        const ascPart = seg.ascent_m > 0 ? ` · +${seg.ascent_m} m` : "";
        const statsTip = `<strong>P${num} · ${escapeHtml(seg.name)}</strong><br/>Mandatory Parcours · ${formatDistJs(seg.distance_m)}${ascPart}`;

        // White halo casing + rich mandatory parcours stroke
        const mainLine = addCasedLine(
          parcoursLayer,
          latlngs,
          { weight: 8.5, opacity: 0.92 },
          { color: col, weight: 4.8, opacity: 0.96, interactive: true }
        );
        mainLine.bindTooltip(statsTip, { sticky: true, opacity: 0.95 });

        // Crisp subtle dashed highlight along mandatory parcours to visually differentiate from free legs
        L.polyline(latlngs, {
          color: "#ffffff",
          weight: 1.5,
          opacity: 0.55,
          dashArray: "6 8",
          interactive: false,
          renderer: vectorRenderer,
        }).addTo(parcoursLayer);

        // Start & End markers for each mandatory parcours segment
        const safeCol = escapeHtml(col);
        const endpoints = [
          [latlngs[0], "start", `<span style="background:${safeCol}">P${num}▸</span>`, "Start"],
          [
            latlngs[latlngs.length - 1],
            "end",
            `<span style="border-color:${safeCol};color:${safeCol}">P${num}■</span>`,
            "End",
          ],
        ];
        for (const [ll, kind, html, label] of endpoints) {
          const icon = L.divIcon({
            className: `parcours-pin parcours-pin-${kind}`,
            html,
            iconSize: [38, 22],
            iconAnchor: [19, 11],
          });
          L.marker(ll, { icon, interactive: true })
            .bindTooltip(`P${num} ${label} · ${escapeHtml(seg.name)}`, {
              direction: "top",
              offset: [0, -12],
            })
            .addTo(parcoursLayer);
        }
      }
    },

    setSavedFreeLegs(metaJson, coordsArrays) {
      if (!map || !savedLegsLayer) return;
      savedLegsLayer.clearLayers();
      const legs = safeParseJson(metaJson, "setSavedFreeLegs");
      if (!Array.isArray(legs) || legs.length === 0) return;

      for (let i = 0; i < legs.length; i++) {
        const leg = legs[i];
        const flat = coordsArrays?.[i];
        if (!flat || flat.length < 4) continue;
        const latlngs = flatToLatLngs(flat, 0, flat.length >> 1);
        const legNum = leg.index + 1;
        const legTitle = `${escapeHtml(leg.from_name)} → ${escapeHtml(leg.to_name)}`;

        let tip;
        if (leg.routed) {
          // White casing + distinct indigo-slate line for saved (inactive) free legs
          addCasedLine(
            savedLegsLayer,
            latlngs,
            { weight: 7, opacity: 0.85 },
            { color: "#3b82f6", weight: 4, opacity: 0.72 }
          );
          tip = `<strong>Leg ${legNum}: ${legTitle}</strong><br/>${formatDistJs(leg.distance_m)} · +${leg.ascent_m} m · ${escapeHtml(leg.profile)} (click to edit)`;
        } else {
          // Subtle dotted connector showing unplanned gap between consecutive mandatory segments
          L.polyline(latlngs, {
            color: "#64748b",
            weight: 2.5,
            opacity: 0.65,
            dashArray: "5 8",
            interactive: false,
            renderer: vectorRenderer,
          }).addTo(savedLegsLayer);
          tip = `<strong>Unplanned Leg ${legNum}: ${legTitle}</strong><br/>Click to plan this free leg`;
        }

        addHitLine(savedLegsLayer, latlngs, tip, { sticky: true, opacity: 0.95 }, () => {
          if (callbacks.onSavedLegClick) {
            callbacks.onSavedLegClick(leg.from_id, leg.to_id);
          }
        });
      }
    },

    setSegments(jsonStr) {
      if (!map || !segmentLayer) return;
      const segs = safeParseJson(jsonStr, "setSegments");
      if (!Array.isArray(segs)) return;
      segmentLayer.clearLayers();
      segs.forEach((s) => {
        L.rectangle(
          [
            [s.min_lat, s.min_lon],
            [s.max_lat, s.max_lon],
          ],
          {
            color: "#059669",
            weight: 1.5,
            dashArray: "6 4",
            fillColor: "#10b981",
            fillOpacity: 0.05,
            interactive: false,
            renderer: vectorRenderer,
          }
        ).addTo(segmentLayer);
      });
    },

    setHoverMarker(lon, lat, visible) {
      if (!map) return;
      if (!visible || previewShown) {
        if (hoverMarker) {
          map.removeLayer(hoverMarker);
          hoverMarker = null;
        }
        return;
      }
      if (!hoverMarker) {
        // Keep hoverMarker on SVG so it paints above SVG route-selection highlights.
        hoverMarker = L.circleMarker([lat, lon], {
          radius: 7,
          color: "#1e293b",
          fillColor: "#f59e0b",
          fillOpacity: 1.0,
          weight: 2.5,
          interactive: false,
          renderer: svgRenderer,
        }).addTo(map);
      } else {
        hoverMarker.setLatLng([lat, lon]);
      }
      hoverMarker.bringToFront();
    },

    panTo(lon, lat) {
      if (!map) return;
      map.panTo([lat, lon], { animate: true, duration: 0.35 });
    },

    panToZoom(lon, lat, minZoom) {
      if (!map) return;
      const targetZoom = Math.max(map.getZoom(), minZoom || 13);
      map.setView([lat, lon], targetZoom, { animate: true });
    },

    setEnrichmentCallbacks(onPoiAddVia, onPoiTogglePin) {
      Object.assign(callbacks, { onPoiAddVia, onPoiTogglePin });
    },

    getBounds() {
      if (!map) return "";
      const b = map.getBounds();
      // A wide view reaches into neighbouring world copies, which place queries reject.
      return JSON.stringify({
        south: Math.max(b.getSouth(), -90),
        west: Math.max(b.getWest(), -180),
        north: Math.min(b.getNorth(), 90),
        east: Math.min(b.getEast(), 180),
      });
    },

    setPois(jsonStr) {
      if (!map || !poiLayer) return;
      poiLayer.clearLayers();
      const pois = safeParseJson(jsonStr, "setPois");
      if (!Array.isArray(pois) || pois.length === 0) return;

      for (const poi of pois) {
        const bg = poi.color || "#2563eb";
        const icon = L.divIcon({
          className: `brouter-poi-icon${poi.pinned ? " poi-pin-pinned" : ""}`,
          html: `<span style="background:${escapeHtml(bg)}">${escapeHtml(poi.badge || "P")}</span>`,
          iconSize: [26, 26],
          iconAnchor: [13, 13],
        });
        const marker = L.marker([poi.lat, poi.lon], { icon }).addTo(poiLayer);
        marker.bindTooltip(
          `${escapeHtml(poi.name)} · ${escapeHtml(poi.category_label)}`,
          { direction: "top", offset: [0, -14] }
        );
        // Lazy popup factory: build DOM subtree and listeners only when opened.
        marker.bindPopup(() => buildPoiPopup(poi, marker), {
          maxWidth: 260,
        });
      }
    },

    setWeatherPoints(jsonStr) {
      if (!map || !weatherLayer) return;
      weatherLayer.clearLayers();
      const pts = safeParseJson(jsonStr, "setWeatherPoints");
      if (!Array.isArray(pts)) return;

      for (const wp of pts) {
        // Rotate arrow toward direction wind blows TO (wind_from + 180 deg)
        const blowTo = ((wp.wind_from_deg || 0) + 180) % 360;
        const col = wp.wind_color || "#475569";
        const html = `<div class="weather-pin-inner" style="border-color:${escapeHtml(col)}">
          <span class="weather-pin-temp">${Math.round(wp.temp_c)}°</span>
          <span class="weather-pin-arrow" style="color:${escapeHtml(col)};transform:rotate(${Math.round(blowTo)}deg)">↑</span>
        </div>`;
        const icon = L.divIcon({
          className: "brouter-weather-icon",
          html,
          iconSize: [52, 24],
          // Keep the 32px draggable waypoint below the forecast badge clear.
          iconAnchor: [26, 44],
        });
        const tip = `<strong>${escapeHtml(wp.eta_local)} · km ${(wp.dist_m / 1000).toFixed(1)}</strong><br/>${escapeHtml(wp.condition)} · ${wp.temp_c.toFixed(1)}°C · ${wp.precip_prob_pct}% rain<br/>${escapeHtml(wp.wind_label)} (${Math.round(wp.wind_speed_kmh)} km/h)`;
        L.marker([wp.lat, wp.lon], { icon, interactive: true })
          .bindTooltip(tip, { direction: "top", offset: [0, -46] })
          .addTo(weatherLayer);
      }
    },
  };
})();
