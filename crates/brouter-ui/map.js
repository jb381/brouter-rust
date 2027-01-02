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
  let tagHighlight = null;
  let selRaf = null;
  let pendingSelection = null;
  let hoverRaf = null;
  let pendingHoverLatLng = null;
  let lastEmittedHoverIdx = -1;
  let lastPointerType = "mouse";
  let parcoursLayer = null;
  let savedLegsLayer = null;
  let segmentLayer = null;
  let poiLayer = null;
  let poiMarkers = new Map();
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
    onDoubleClick: null,
    onRouteHover: null,
    onPoiAddVia: null,
    onPoiTogglePin: null,
  };
  let drawing = false;
  // How far beside a route line a click still counts as on it, in px.
  const HIT_MOUSE = 12;
  const HIT_TOUCH = 22;
  let hitDistance = HIT_MOUSE;
  // Something was open when the pointer went down, so the click only closes it.
  let closing = false;
  // Whether the last two clicks added a stop. A double click takes those back.
  let clicksAdded = [false, false];
  let resizeObserver = null;
  let resizeRaf = null;
  let resizingPrivate = false;
  // A view set by the app, like that of a link, keeps its center when the route bar opens.
  // From the next input on, nothing on the map moves.
  let keepCenter = true;
  for (const type of ["pointerdown", "keydown", "wheel"]) {
    window.addEventListener(type, () => { keepCenter = false; }, { capture: true, passive: true });
  }

  const BASE_LAYER_KEY = "brouter_base_layer";

  // style.css darkens these in dark mode. Satellite pictures stay as they are.
  const MAP_TILES = "map-tiles";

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
    // Views centered on these are private: found positions, and where a resize then put the center.
    const privateCenters = [];
    let marker, expiry, messageTimeout, button, status;
    let generation = 0;
    let follow = false;

    const keepView = () => { follow = false; };
    map.on("movestart click", keepView);

    function announce(message, searching) {
      clearTimeout(messageTimeout);
      status.textContent = message;
      if (!searching) messageTimeout = setTimeout(() => { status.textContent = ""; }, 5000);
    }
    function hideDot() {
      clearTimeout(expiry);
      marker?.remove();
      marker = null;
    }
    function destroy() {
      generation++;
      hideDot();
      clearTimeout(messageTimeout);
    }
    function showFix(coords, zoom) {
      const fix = L.latLng(coords.latitude, coords.longitude);
      privateCenters.push(fix);
      if (follow) map.setView(fix, zoom, { animate: false });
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
        follow = true;
        announce("Finding your location…", true);
        navigator.geolocation.getCurrentPosition(({ coords }) => {
          if (token !== generation) return;
          button.disabled = false;
          showFix(coords, Math.max(map.getZoom(), 15));
          clearTimeout(expiry);
          expiry = setTimeout(hideDot, 60000);
          announce(map.getBounds().contains(marker.getLatLng())
            ? `Location snapshot · ±${Math.round(coords.accuracy)} m`
            : "Location found. Press again to go there.");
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
      keepView,
      privateView(center) {
        const near = privateCenters.some((c) => center.distanceTo(c) < 1000);
        if (!near && resizingPrivate) privateCenters.push(center);
        return near || resizingPrivate;
      },
    };
  }

  // A new width keeps the center. When only the height changes, nothing on the map moves.
  function fitContainer() {
    if (!map) return;
    // Asked now, not taken from the last report: the map may be in the middle of a drag.
    resizingPrivate = Boolean(locationControl?.privateView(map.getCenter()));
    map.invalidateSize({ pan: keepCenter || map.getContainer().clientWidth !== map.getSize().x });
    resizingPrivate = false;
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
    if (ev.pointerType) lastPointerType = ev.pointerType;
    hitDistance = ev.type === "contextmenu" ? -1 : ev.pointerType === "touch" ? HIT_TOUCH : HIT_MOUSE;
  }

  function startClick() {
    clicksAdded = [clicksAdded[1], false];
    const open = document.querySelectorAll(".leaflet-control-layers-expanded, .search-dropdown");
    closing = map._popup?.isOpen() || [...open].some((el) => el.getClientRects().length);
  }

  function clickAddsNothing(ev) {
    const closes = closeStopPopup() || closing;
    closing = false;
    if (closes) window.dispatchEvent(new Event("mapcloses"));
    // A third quick click comes from someone who is zooming in further.
    return closes || ev.originalEvent.detail > 2;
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
      // The layers menu closes itself when the map gets the click.
      if (closing) return;
      L.DomEvent.stopPropagation(ev);
      if (!clickAddsNothing(ev)) onClick(ev);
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

  function fillRectPath(ctx, rects, style) {
    if (!rects.length) return;
    ctx.fillStyle = style;
    ctx.beginPath();
    for (let i = 0; i < rects.length; i += 4) {
      ctx.rect(rects[i], rects[i + 1], rects[i + 2], rects[i + 3]);
    }
    ctx.fill();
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
    if (onePath || rects.length <= RECT_BATCH * 4) return fillRectPath(ctx, rects, style);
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

  // Same visual language as Squadrats itself: one orange that gets stronger
  // inside the Yard, flat green for new route tiles, and thin lines only
  // around areas. Cells never get their own border, so the map stays readable.
  const SQ_FILLS = { visited: [255, 115, 0], route: [0, 224, 112] };
  const SQ_LINES = {
    light: {
      outline: "rgba(74, 58, 46, 0.62)",
      grid: "rgba(54, 60, 92, 0.15)",
      gridMajor: "rgba(54, 60, 92, 0.42)",
      uber: "#8a5a00",
      target: "#663399",
    },
    dark: {
      outline: "rgba(255, 226, 200, 0.62)",
      grid: "rgba(214, 222, 255, 0.15)",
      gridMajor: "rgba(214, 222, 255, 0.42)",
      uber: "#e5b04a",
      target: "#b794f0",
    },
  };
  const sqLines = () => SQ_LINES[document.documentElement.dataset.theme] || SQ_LINES.light;
  function themeHex(hex) {
    const safe = safeColor(hex, "#94a3b8");
    if (document.documentElement.dataset.theme !== "dark" || safe.length !== 7) return safe;
    // Match CSS --tint-fill: 22% (color-mix toward white) so map lines and breakdown bars agree.
    const mix = (s) => Math.round(parseInt(s, 16) * 0.78 + 255 * 0.22).toString(16).padStart(2, "0");
    return `#${mix(safe.slice(1, 3))}${mix(safe.slice(3, 5))}${mix(safe.slice(5, 7))}`;
  }
  window.addEventListener("themechange", () => {
    repaintSquadrats();
    refreshRouteTheme();
  });

  // Fills the cells of each layer ({ alpha, keep(key) }) in one color.
  // Returns whether the canvas contains any cell.
  function fillTiles(ctx, tiles, view, rgb, layers) {
    const { x0, y0, count, size, left, top } = view;
    const small = tiles.keys.size <= 4096;
    if (!small && size <= 4 && size * ctx.canvas.width / 256 <= 4) {
      let raster = null;
      for (const { alpha, keep } of layers) {
        forEachCell(tiles, x0, y0, count, (x, y, key) => {
          if (keep && !keep(key)) return;
          if (!raster) raster = getSquadratsRaster(ctx);
          addRasterRect(raster, x * size - left, y * size - top, size, size);
        });
        if (raster?.touchedCount) compositeRaster(raster, ...rgb, alpha);
      }
      flushRaster(ctx);
      return raster !== null;
    }
    let painted = false;
    for (const { alpha, keep } of layers) {
      const rects = [];
      const cells = small ? null : new Uint8Array(count * count);
      forEachCell(tiles, x0, y0, count, (x, y, key) => {
        if (keep && !keep(key)) return;
        if (cells) cells[(y - y0) * count + x - x0] = 1;
        else rects.push(x * size - left, y * size - top, size, size);
      });
      // Large collections: merge neighbors into horizontal runs.
      for (let i = 0; cells && i < cells.length; i++) {
        if (!cells[i]) continue;
        const col = i % count, first = i;
        while (i + 1 < first - col + count && cells[i + 1]) i++;
        const y = y0 + (first - col) / count;
        rects.push((x0 + col) * size - left, y * size - top, (i - first + 1) * size, size);
      }
      if (!rects.length) continue;
      painted = true;
      drawFills(ctx, rects, `rgba(${rgb}, ${alpha})`, small);
    }
    return painted;
  }

  // Line around a whole area. Edges stay inside their cell so clipping at
  // Leaflet tile seams never cuts them in half, even above the native zoom.
  function outlineTiles(ctx, tiles, view, maxTile, w) {
    const { x0, y0, count, size, left, top } = view;
    const { keys } = tiles;
    const rects = [];
    forEachCell(tiles, x0, y0, count, (x, y, key) => {
      const px = x * size - left, py = y * size - top;
      const north = !y || !keys.has(key - 1) ? w : 0;
      const south = y === maxTile - 1 || !keys.has(key + 1) ? w : 0;
      if (north) rects.push(px, py, size, w);
      if (south) rects.push(px, py + size - w, size, w);
      const vh = size - north - south;
      if (!keys.has(tileKey((x + maxTile - 1) % maxTile, y))) rects.push(px, py + north, w, vh);
      if (!keys.has(tileKey((x + 1) % maxTile, y))) rects.push(px + size - w, py + north, w, vh);
    });
    drawRectBatches(ctx, rects, sqLines().outline, false);
  }

  // `backdrop` marks Squadrats drawn underneath Squadratinhos: a pale area
  // with a stronger outline, so two layers of orange never look like a Yard.
  function paintGrid(ctx, coords, data, zoom, routeOnly, backdrop) {
    const size = 256 * 2 ** (coords.z - zoom);
    const count = Math.max(1, 256 / size);
    const tilesAtZ = 2 ** coords.z;
    const wrappedX = ((coords.x % tilesAtZ) + tilesAtZ) % tilesAtZ;
    const left = wrappedX * 256, top = coords.y * 256;
    const x0 = Math.floor(left / size), y0 = Math.floor(top / size);
    const view = { x0, y0, count, size, left, top };
    const { visited, yard, targets, route, uber } = data;
    const { show_grid, show_yard, show_targets, show_route_new, show_uber } = sqOptions;
    const opacity = sqOptions.opacity * (backdrop ? .4 : 1);
    if (routeOnly) {
      if (!show_route_new || !route?.keys.size) return;
      const alpha = Math.min(.85, opacity * 1.9);
      if (fillTiles(ctx, route, view, SQ_FILLS.route, [{ alpha }])) paintedRoutes.add(ctx.canvas);
      return;
    }
    ctx.save();
    fillTiles(ctx, visited, view, SQ_FILLS.visited, show_yard && !backdrop ? [
      { alpha: opacity, keep: key => !yard.has(key) },
      // Like stacking two layers: clearly stronger at any opacity setting.
      { alpha: 1 - (1 - opacity) ** 2, keep: key => yard.has(key) },
    ] : [{ alpha: opacity }]);

    // Zoomed further out, the full grid is only noise over the map.
    if (show_grid && size >= 16) {
      // Above the native zoom a cell spans several Leaflet canvases.
      const cols = left % size === 0 ? count : 0;
      const rows = top % size === 0 ? count : 0;
      // Every eighth Squadratinho line is also a Squadrat boundary.
      for (const major of zoom === 17 ? [false, true] : [false]) {
        const wanted = index => zoom !== 17 || (index % 8 === 0) === major;
        ctx.fillStyle = major ? sqLines().gridMajor : sqLines().grid;
        ctx.beginPath();
        for (let i = 0; i < cols; i++) if (wanted(x0 + i)) ctx.rect(i * size, 0, 1, 256);
        for (let i = 0; i < rows; i++) if (wanted(y0 + i)) ctx.rect(0, i * size, 256, 1);
        ctx.fill();
      }
    }
    // Below 4px per cell the lines would cover the areas they surround.
    if (size >= 4) outlineTiles(ctx, visited, view, 2 ** zoom, backdrop ? 2 : 1);

    if (show_targets && size >= 8) {
      const frames = [];
      forEachCell(targets, x0, y0, count, (x, y) => {
        frames.push(x * size - left + 1.5, y * size - top + 1.5, size - 3, size - 3);
      });
      ctx.setLineDash([4, 3]);
      drawRectBatches(ctx, frames, sqLines().target, true, 1.5);
      ctx.setLineDash([]);
    }
    if (show_uber && uber && uber.size > 0) {
      const span = size * uber.size;
      const w = Math.min(zoom === 14 ? 3 : 2, span / 2);
      const px = uber.x * size - left, py = uber.y * size - top;
      if (px + span >= 0 && px <= 256 && py + span >= 0 && py <= 256) {
        ctx.lineWidth = w;
        ctx.strokeStyle = sqLines().uber;
        ctx.strokeRect(px + w / 2, py + w / 2, span - w, span - w);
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
    if (show14) paintGrid(ctx, coords, sq14, 14, routeOnly, show17);
    if (show17) paintGrid(ctx, coords, sq17, 17, routeOnly, false);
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
    // tiles, area outlines and trophy frames stay in the lower grid.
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
    if (tagHighlight && tagHighlight.cache === routeCache) applyTagHighlightPaths();
    if (!selection || pendingSelection || selection.cache !== routeCache) return;
    scheduleSelectionApply(selection.start, selection.end, false);
  }

  function clearTagHighlights() {
    tagHighlight?.group.remove();
    tagHighlight = null;
  }

  function applyTagHighlightPaths() {
    if (!tagHighlight || !routeCache || !routeCache.latlngs || routeCache.latlngs.length < 2) {
      return;
    }
    const points = routeCache.latlngs;
    const maxIdx = points.length - 1;
    const parts = [];
    const ranges = tagHighlight.ranges;
    for (let i = 0; i + 1 < ranges.length; i += 2) {
      const start = Math.max(0, Math.min(maxIdx, ranges[i]));
      const end = Math.max(0, Math.min(maxIdx, ranges[i + 1]));
      if (!(start < end)) continue;
      const atStart = selectionPointAt(points, start);
      const atEnd = selectionPointAt(points, end);
      const segParts = selectionParts(routeCache, points, start, end, atStart, atEnd);
      for (let k = 0; k < segParts.length; k++) parts.push(segParts[k]);
    }
    const latlngs = parts.length === 0 ? [] : parts.length === 1 ? parts[0] : parts;
    tagHighlight.casing.setLatLngs(latlngs);
    tagHighlight.line.setLatLngs(latlngs);
  }

  function cancelRouteHoverRaf() {
    if (hoverRaf !== null) {
      cancelAnimationFrame(hoverRaf);
      hoverRaf = null;
    }
    pendingHoverLatLng = null;
  }

  function resetRouteHover() {
    cancelRouteHoverRaf();
    if (lastEmittedHoverIdx !== -1) {
      lastEmittedHoverIdx = -1;
      callbacks.onRouteHover?.(-1);
    }
  }

  function nearestRouteIndex(rc, latlng) {
    const { wx, wy } = selectionWorld(rc);
    const n = wx.length;
    if (n === 0) return -1;
    if (n === 1) return 0;
    const lat = Math.max(-85.0511287798, Math.min(85.0511287798, latlng.lat)) * (Math.PI / 180);
    const mx = 256 * ((latlng.lng + 180) / 360);
    const my = 128 * (1 - Math.log(Math.tan(lat) + 1 / Math.cos(lat)) / Math.PI);
    let bestIdx = 0;
    let bestD2 = Infinity;
    for (let i = 0; i < n - 1; i++) {
      const ax = wx[i], ay = wy[i];
      const dx = wx[i + 1] - ax, dy = wy[i + 1] - ay;
      const len2 = dx * dx + dy * dy;
      const t = len2 > 0 ? Math.max(0, Math.min(1, ((mx - ax) * dx + (my - ay) * dy) / len2)) : 0;
      const ex = ax + t * dx - mx;
      const ey = ay + t * dy - my;
      const d2 = ex * ex + ey * ey;
      if (d2 < bestD2) {
        bestD2 = d2;
        bestIdx = t < 0.5 ? i : i + 1;
      }
    }
    return bestIdx;
  }

  function scheduleRouteHover(latlng) {
    if (drawing || previewShown || lastPointerType === "touch" || !routeCache) return;
    pendingHoverLatLng = latlng;
    if (hoverRaf !== null) return;
    hoverRaf = requestAnimationFrame(() => {
      hoverRaf = null;
      const next = pendingHoverLatLng;
      pendingHoverLatLng = null;
      if (!next || !routeCache || drawing || previewShown) return;
      const idx = nearestRouteIndex(routeCache, next);
      if (idx >= 0 && idx !== lastEmittedHoverIdx) {
        lastEmittedHoverIdx = idx;
        callbacks.onRouteHover?.(idx);
      }
    });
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

  function buildRunGroup(flat, colors, counts, palette, adaptTheme) {
    const group = L.layerGroup();
    if (!flat || !colors || !counts || !palette) return group;
    let pairOffset = 0;
    const totalPairs = flat.length >> 1;
    const nRuns = Math.min(colors.length, counts.length);
    for (let r = 0; r < nRuns; r++) {
      const count = counts[r];
      if (count >= 2 && pairOffset + count <= totalPairs) {
        const raw = palette[colors[r]] || "#94a3b8";
        const col = adaptTheme ? themeHex(raw) : raw;
        L.polyline(flatToLatLngs(flat, pairOffset, count), {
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

  function ensureRouteModeLayer(rc, mode) {
    if (mode === 1) {
      if (!rc.slopeGroup) {
        rc.slopeGroup = buildRunGroup(rc.slopeFlat, rc.slopeColors, rc.slopeCounts, SLOPE_PALETTE, false);
      }
      return rc.slopeGroup;
    }
    if (mode === 2 && rc.surfaceFlat?.length >= 4 && rc.surfacePalette?.length > 0) {
      if (!rc.surfaceGroup) {
        rc.surfaceGroup = buildRunGroup(rc.surfaceFlat, rc.surfaceColors, rc.surfaceCounts, rc.surfacePalette, true);
      }
      return rc.surfaceGroup;
    }
    if (mode === 3 && rc.highwayFlat?.length >= 4 && rc.highwayPalette?.length > 0) {
      if (!rc.highwayGroup) {
        rc.highwayGroup = buildRunGroup(rc.highwayFlat, rc.highwayColors, rc.highwayCounts, rc.highwayPalette, true);
      }
      return rc.highwayGroup;
    }
    if (!rc.classicLine) {
      rc.classicLine = L.polyline(rc.latlngs, {
        color: "#315bee",
        weight: 4.8,
        opacity: 0.95,
        renderer: vectorRenderer,
        ...LINE_CAPS,
      });
    }
    return rc.classicLine;
  }

  function refreshRouteTheme() {
    if (!map || !routeLayer || !routeCache) return;
    if (routeCache.surfaceGroup) {
      routeLayer.removeLayer(routeCache.surfaceGroup);
      routeCache.surfaceGroup = null;
    }
    if (routeCache.highwayGroup) {
      routeLayer.removeLayer(routeCache.highwayGroup);
      routeCache.highwayGroup = null;
    }
    const mode = routeCache.colorMode;
    if (mode === 2 || mode === 3) {
      routeCache.activeLayer = ensureRouteModeLayer(routeCache, mode).addTo(routeLayer);
      routeHitLine?.bringToFront();
    }
    if (tagHighlight) {
      tagHighlight.line.setStyle({ color: themeHex(tagHighlight.color) });
    }
    tagHighlight?.group.bringToFront();
    selection?.group.bringToFront();
    hoverMarker?.bringToFront();
  }

  function teardownMap() {
    window.removeEventListener("pointerdown", startClick, true);
    if (resizeRaf !== null) {
      cancelAnimationFrame(resizeRaf);
      resizeRaf = null;
    }
    if (selRaf !== null) {
      cancelAnimationFrame(selRaf);
      selRaf = null;
    }
    cancelRouteHoverRaf();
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
    tagHighlight = null;
    lastEmittedHoverIdx = -1;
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

  // The first route opens a summary below the map. Returns the height it will take, 0 if it is
  // open. Its rows are stacked on a narrow map and on phones, unless these are held sideways.
  function comingSummary() {
    const summary = document.querySelector(".elevation-drawer");
    if (!summary.hidden) return 0;
    const stacked = map.getSize().x < 550 || (innerWidth <= 768 && innerHeight > 560);
    const [closed, open] = stacked ? [118, 343] : [55, 264];
    return summary.matches(".elevation-collapsed") ? closed : open;
  }

  // Leaflet ignores a new view while a zoom animation runs.
  const endZoom = () => map?._onZoomTransitionEnd();

  window.__brouterMap = {
    destroy() {
      for (const k of Object.keys(callbacks)) callbacks[k] = null;
      onSquadratsVisible = null;
      this.watchClose();
      teardownMap();
    },

    // Android's back button or gesture, and Esc. Browsers without it keep Back as it is.
    watchClose(onClose) {
      this.closeWatcher?.destroy();
      this.closeWatcher = onClose && window.CloseWatcher ? new CloseWatcher() : null;
      if (this.closeWatcher) this.closeWatcher.onclose = onClose;
    },

    fitGeoBounds(west, south, east, north) {
      map?.fitBounds([[south, west], [north, east]], { padding: [40, 40], maxZoom: 17 });
      keepCenter = true;
    },

    // The search bar covers the top of the map, and the summary may take its bottom.
    showStops(west, south, east, north) {
      if (!map) return;
      const { x, y } = map.getSize();
      const safe = L.bounds([40, 84], [x - 40, Math.max(y - comingSummary() - 30, 124)]);
      const [topLeft, bottomRight] = [[north, west], [south, east]];
      if ([topLeft, bottomRight].every((p) => safe.contains(map.latLngToContainerPoint(p)))) return;
      map.fitBounds([topLeft, bottomRight], {
        paddingTopLeft: safe.min, paddingBottomRight: map.getSize().subtract(safe.max), maxZoom: 17,
      });
    },

    setView(lon, lat, zoom) {
      endZoom();
      map?.setView([lat, lon], zoom, { animate: false });
      keepCenter = true;
    },

    // Fits the stops of an opened link that has no view, or was made on a bigger screen:
    // a 1920 x 1080 one shows all stops in its view. With stops further out it was made
    // for a detail and keeps its view.
    fitLinkedStops(west, south, east, north, hasView) {
      if (!map) return;
      const { x, y } = map.getSize();
      // The map keeps its center when the summary opens, so that takes half from each side.
      const height = y - Math.min(comingSummary(), y / 2);
      const pad = Math.min(40, x / 4, height / 4);
      const corners = [[south, west], [north, east]];
      const stops = L.bounds(corners.map((c) => map.latLngToContainerPoint(c).subtract([x / 2, y / 2])));
      const shows = (w, h) => L.bounds([-w / 2, -h / 2], [w / 2, h / 2]).contains(stops);
      if (hasView && (shows(x, height) || !shows(1920, 1080))) return;
      const zoom = map.getBoundsZoom(corners, false, L.point(2 * pad, 2 * pad + y - height));
      const { lat, lng } = map.containerPointToLatLng(stops.getCenter().add([x / 2, y / 2]));
      this.setView(lng, lat, Math.min(zoom, hasView ? map.getZoom() : 17));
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
      onDoubleClick,
      onRouteHover,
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
        onDoubleClick,
        onRouteHover,
      });

      const container = document.getElementById(containerId);
      if (!container) return;
      if (typeof L === "undefined") {
        container.textContent = "Map failed to load: Leaflet library unavailable.";
        container.style.padding = "24px";
        container.style.color = "var(--danger)";
        return;
      }
      teardownMap();

      const osmDe = attachTileErrorHandler(
        L.tileLayer("https://tile.openstreetmap.de/{z}/{x}/{y}.png", {
          className: MAP_TILES,
          maxNativeZoom: 18,
          maxZoom: 19,
          attribution:
            '&copy; <a href="https://www.openstreetmap.org/copyright" target="_blank" rel="noopener noreferrer">OpenStreetMap</a> contributors, tiles by OpenStreetMap.de',
        }),
        "osm-de"
      );
      const osm = attachTileErrorHandler(
        L.tileLayer("https://tile.openstreetmap.org/{z}/{x}/{y}.png", {
          className: MAP_TILES,
          maxZoom: 19,
          attribution: "&copy; OpenStreetMap contributors",
        }),
        "osm"
      );
      const cyclosm = attachTileErrorHandler(
        L.tileLayer(
          "https://{s}.tile-cyclosm.openstreetmap.fr/cyclosm/{z}/{x}/{y}.png",
          {
            className: MAP_TILES,
            maxZoom: 20,
            attribution: "&copy; CyclOSM &amp; OpenStreetMap contributors",
          }
        ),
        "cyclosm"
      );
      const topo = attachTileErrorHandler(
        L.tileLayer("https://{s}.tile.opentopomap.org/{z}/{x}/{y}.png", {
          className: MAP_TILES,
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
        trackResize: false, // the ResizeObserver below does it
      });
      keepCenter = true;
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
      window.addEventListener("pointerdown", startClick, true);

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
      tagHighlight = null;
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
        if (clickAddsNothing(e)) return;
        if (callbacks.onMapClick) clicksAdded[1] = callbacks.onMapClick(...lonLat(e.latlng));
      });
      map.on("dblclick", () => {
        closeStopPopup();
        callbacks.onDoubleClick?.(clicksAdded[0] + clicksAdded[1]);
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
            fitContainer();
          });
        });
        resizeObserver.observe(container);
      }
    },

    invalidateSize: fitContainer,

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
          marker.on("dragstart", () => {
            closeStopPopup();
            locationControl?.keepView();
          });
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
      if (changed) {
        closeStopPopup();
        locationControl?.keepView();
      }
    },

    setNogos(jsonStr) {
      if (!map || !nogoLayer) return;
      const nogos = safeParseJson(jsonStr, "setNogos");
      if (!Array.isArray(nogos)) return;
      nogoLayer.clearLayers();
      nogos.forEach((n, idx) => {
        const circle = L.circle([n.lat, n.lon], {
          radius: n.radius,
          color: "#ef4444",
          fillColor: "#ef4444",
          fillOpacity: 0.3,
          weight: 3,
          dashArray: "6 4",
          renderer: vectorRenderer,
        }).addTo(nogoLayer);
        circle.bindTooltip(`Avoided circle, ${Math.round(n.radius)} m (right-click to remove)`, {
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
          color: "#ef4444",
          fillColor: "#ef4444",
          fillOpacity: 0.3,
          weight: 3,
          dashArray: "6 4",
          renderer: vectorRenderer,
        }).addTo(nogoPolygonLayer);
        poly.bindTooltip(
          `Avoided area, ${p.points.length} corners (right-click to remove)`,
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

    setRouteBinary(
      coordsFlat,
      slopeFlat,
      slopeColors,
      slopeCounts,
      surfaceFlat,
      surfaceColors,
      surfaceCounts,
      surfacePalette,
      highwayFlat,
      highwayColors,
      highwayCounts,
      highwayPalette,
      colorMode
    ) {
      if (!map || !routeLayer) return;
      if (selRaf !== null) {
        cancelAnimationFrame(selRaf);
        selRaf = null;
      }
      pendingSelection = null;
      resetRouteHover();
      clearTagHighlights();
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

      const mode = Number(colorMode) || 0;
      routeCache = {
        latlngs,
        classicLine: null,
        slopeGroup: null,
        surfaceGroup: null,
        highwayGroup: null,
        activeLayer: null,
        slopeFlat,
        slopeColors,
        slopeCounts,
        surfaceFlat,
        surfaceColors,
        surfaceCounts,
        surfacePalette,
        highwayFlat,
        highwayColors,
        highwayCounts,
        highwayPalette,
        colorMode: mode,
      };
      routeCache.activeLayer = ensureRouteModeLayer(routeCache, mode).addTo(routeLayer);

      // On top, so clicking anywhere along the route inserts a via-point
      routeHitLine = addHitLine(
        routeLayer,
        latlngs,
        "Click route to insert a via-point",
        { sticky: true, opacity: 0.9 },
        (ev) => {
          if (callbacks.onRouteClick) clicksAdded[1] = callbacks.onRouteClick(...lonLat(ev.latlng));
        }
      );
      routeHitLine.on("mousemove", (ev) => scheduleRouteHover(ev.latlng));
      routeHitLine.on("mouseout", () => resetRouteHover());

      // Keep any active highlight, selection and hover marker stacked above the route.
      tagHighlight?.group.bringToFront();
      selection?.group.bringToFront();
      hoverMarker?.bringToFront();
    },

    setRouteTagHighlights(rangesFlat, color) {
      if (!map || !routeCache || !rangesFlat || rangesFlat.length < 2 || previewShown) {
        clearTagHighlights();
        return;
      }
      const adapted = themeHex(color);
      if (!tagHighlight) {
        const group = L.featureGroup().addTo(map);
        const casing = L.polyline([], {
          ...LINE_CAPS,
          weight: 11,
          color: "#0f172a",
          opacity: 0.85,
          className: "route-tag-highlight-casing",
          renderer: svgRenderer,
        }).addTo(group);
        const line = L.polyline([], {
          ...LINE_CAPS,
          weight: 6.5,
          color: adapted,
          opacity: 0.95,
          className: "route-tag-highlight",
          renderer: svgRenderer,
        }).addTo(group);
        tagHighlight = { group, casing, line, ranges: rangesFlat, color, cache: routeCache };
      } else {
        tagHighlight.ranges = rangesFlat;
        tagHighlight.color = color;
        tagHighlight.cache = routeCache;
        tagHighlight.line.setStyle({ color: adapted });
      }
      applyTagHighlightPaths();
      tagHighlight.group.bringToFront();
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
          tagHighlight?.group.addTo(map);
          tagHighlight?.group.bringToFront();
          selection?.group.addTo(map);
          selection?.group.bringToFront();
        }
        return;
      }
      // The elevation chart still belongs to the previous route, so its marks go as well.
      previewShown = true;
      resetRouteHover();
      routeLayer.remove();
      tagHighlight?.group.remove();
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

    setRouteColorMode(colorMode) {
      if (!map || !routeLayer || !routeCache) return;
      const mode = Number(colorMode) || 0;
      if (routeCache.colorMode === mode) return;
      if (routeCache.activeLayer) routeLayer.removeLayer(routeCache.activeLayer);
      routeCache.activeLayer = ensureRouteModeLayer(routeCache, mode).addTo(routeLayer);
      routeCache.colorMode = mode;
      routeHitLine?.bringToFront();
      tagHighlight?.group.bringToFront();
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
          addCasedLine(
            savedLegsLayer,
            latlngs,
            { weight: 5, opacity: 0.7, dashArray: "5 8" },
            { color: "#64748b", weight: 2.5, opacity: 0.9, dashArray: "5 8" }
          );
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
      const pois = safeParseJson(jsonStr, "setPois");
      const old = poiMarkers;
      poiMarkers = new Map();

      for (const poi of Array.isArray(pois) ? pois : []) {
        // A route change only alters the distances. Keep those markers, and an open popup.
        const key = JSON.stringify({ ...poi, route_dist_m: null });
        const kept = old.get(key);
        if (kept) {
          old.delete(key);
          poiMarkers.set(key, kept);
          kept.poi = poi;
          if (kept.isPopupOpen()) kept.getPopup().update();
          continue;
        }
        const bg = poi.color || "#2563eb";
        const icon = L.divIcon({
          className: `brouter-poi-icon${poi.pinned ? " poi-pin-pinned" : ""}`,
          html: `<span style="background:${escapeHtml(bg)}">${escapeHtml(poi.badge || "P")}</span>`,
          iconSize: [26, 26],
          iconAnchor: [13, 13],
        });
        const marker = L.marker([poi.lat, poi.lon], { icon }).addTo(poiLayer);
        marker.poi = poi;
        poiMarkers.set(key, marker);
        marker.bindTooltip(
          `${escapeHtml(poi.name)} · ${escapeHtml(poi.category_label)}`,
          { direction: "top", offset: [0, -14] }
        );
        // Lazy popup factory: build DOM subtree and listeners only when opened.
        marker.bindPopup(() => buildPoiPopup(marker.poi, marker), {
          maxWidth: 260,
        });
      }
      for (const marker of old.values()) poiLayer.removeLayer(marker);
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
        const html = `<div class="weather-pin-inner tint" style="--tint:${escapeHtml(col)}">
          <span class="weather-pin-temp">${Math.round(wp.temp_c)}°</span>
          <span class="weather-pin-arrow" style="transform:rotate(${Math.round(blowTo)}deg)">↑</span>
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
