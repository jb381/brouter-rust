(function () {
  let map = null;
  let waypointLayer = null;
  let nogoLayer = null;
  let nogoPolygonLayer = null;
  let draftPolygonLayer = null;
  let routeLayer = null;
  let routeHitLine = null;
  let selection = null;
  let parcoursLayer = null;
  let savedLegsLayer = null;
  let segmentLayer = null;
  let poiLayer = null;
  let photoLayer = null;
  let weatherLayer = null;
  let hoverMarker = null;
  let pinsLocked = false;
  let locationControl;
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
    onPhotoSelect: null,
  };
  let resizeObserver = null;

  const LINE_CAPS = { lineJoin: "round", lineCap: "round", interactive: false };
  const toLatLngs = (coords) => coords.map((c) => [c[1], c[0]]);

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

  // Keep snapshots and the optional ride watch mutually exclusive. Invalidate
  // pending callbacks when stopping or changing modes, even after clearWatch.
  function addLocateControl(map) {
    const control = L.control({ position: "bottomright" });
    // Show the rider even when a waypoint marker occupies the same spot.
    const pane = map.createPane("locationPane");
    pane.style.zIndex = "625";
    pane.style.pointerEvents = "none";
    const options = { enableHighAccuracy: true, timeout: 15000, maximumAge: 0 };
    let fix = null;
    let marker, expiry, messageTimeout, button, status;
    let watchId = null;
    let generation = 0;
    let follow = false;
    const pauseFollow = () => { follow = false; };
    map.on("dragstart popupopen", pauseFollow);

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
      watch(false);
      clearTimeout(messageTimeout);
      map.off("dragstart popupopen", pauseFollow);
    }
    function showFix(coords, center, zoom) {
      fix = L.latLng(coords.latitude, coords.longitude);
      if (center) map.setView(fix, zoom, { animate: false });
      if (marker) marker.setLatLng(fix);
      else marker = L.circleMarker(fix, {
        className: "location-fix", pane: "locationPane", interactive: false,
        radius: 9, color: "white", weight: 3, fillColor: "#2159ed", fillOpacity: 1,
      }).addTo(map);
    }
    function watch(start) {
      const token = ++generation;
      if (watchId !== null) navigator.geolocation.clearWatch(watchId);
      watchId = null;
      button.disabled = false;
      status.textContent = "";
      clearFix();
      follow = start;
      if (!start) return;
      if (!navigator.geolocation?.watchPosition) {
        if (callbacks.gps) callbacks.gps("unavailable", 0, 0, 0);
        return;
      }
      const weak = () => {
        if (token !== generation) return;
        clearFix();
        if (callbacks.gps) callbacks.gps("weak", 0, 0, 0);
      };
      watchId = navigator.geolocation.watchPosition(({ coords }) => {
        if (token !== generation) return;
        if (!(coords.accuracy <= 60)) return weak();
        showFix(coords, follow, marker ? map.getZoom() : Math.max(map.getZoom(), 15));
        clearTimeout(expiry);
        expiry = setTimeout(weak, 25000);
        if (callbacks.gps) callbacks.gps("fix", coords.longitude, coords.latitude, coords.accuracy);
      }, ({ code }) => {
        if (token !== generation) return;
        if (code !== 1) return weak();
        watch(false);
        if (callbacks.gps) callbacks.gps("denied", 0, 0, 0);
      }, options);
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
        if (watchId !== null) {
          follow = true;
          if (marker) map.setView(fix, Math.max(map.getZoom(), 15), { animate: false });
          else announce("Waiting for GPS…");
          return;
        }
        if (!navigator.geolocation) return announce("Location unavailable.");
        const token = ++generation;
        button.disabled = true;
        announce("Finding your location…");
        navigator.geolocation.getCurrentPosition(({ coords }) => {
          if (token !== generation) return;
          button.disabled = false;
          showFix(coords, true, Math.max(map.getZoom(), 15));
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
      watch, pauseFollow, destroy,
      privateView: (center) => watchId !== null || (fix !== null && center.distanceTo(fix) < 1000),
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

  function extLink(url, label, cls) {
    const href = safeHttpUrl(url);
    return href
      ? el("a", { href, target: "_blank", rel: "noopener noreferrer", class: cls }, label)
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
      if (!pinsLocked && callbacks[cbName]) callbacks[cbName](idx);
    });
  }

  function addCasedLine(layer, latlngs, casingOpts, mainOpts) {
    L.polyline(latlngs, { color: "#ffffff", ...LINE_CAPS, ...casingOpts }).addTo(layer);
    if (mainOpts) {
      return L.polyline(latlngs, { ...LINE_CAPS, ...mainOpts }).addTo(layer);
    }
    return null;
  }

  function addHitLine(layer, latlngs, tooltip, tooltipOpts, onClick) {
    const hit = L.polyline(latlngs, {
      color: "#000000",
      weight: 14,
      opacity: 0.001,
      interactive: true,
    }).addTo(layer);
    hit.bindTooltip(tooltip, tooltipOpts);
    hit.on("click", (ev) => {
      L.DomEvent.stopPropagation(ev);
      onClick(ev);
    });
    return hit;
  }

  window.__brouterMap = {
    setGpsCallback(callback) { callbacks.gps = callback; },
    watchLocation(start) {
      if (!locationControl) return;
      locationControl.watch(start);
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
      if (resizeObserver) {
        resizeObserver.disconnect();
        resizeObserver = null;
      }
      if (locationControl) {
        locationControl.destroy();
        locationControl = null;
      }
      routeHitLine = null;
      selection = null;
      pinsLocked = false;
      if (map) {
        map.remove();
        hoverMarker = null;
      }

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
        L.tileLayer("https://{s}.tile.openstreetmap.org/{z}/{x}/{y}.png", {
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

      map = L.map(container, {
        center: [initialLat, initialLon],
        zoom: initialZoom,
        layers: [osmDe],
        zoomControl: false,
      });

      // Segments overlay is optional via Layer Control so dashed boxes don't clutter the map
      segmentLayer = L.layerGroup();
      savedLegsLayer = L.layerGroup().addTo(map);
      parcoursLayer = L.layerGroup().addTo(map);
      nogoLayer = L.layerGroup().addTo(map);
      nogoPolygonLayer = L.layerGroup().addTo(map);
      draftPolygonLayer = L.layerGroup().addTo(map);
      routeLayer = L.layerGroup().addTo(map);
      selection = null;
      poiLayer = L.layerGroup().addTo(map);
      photoLayer = L.layerGroup().addTo(map);
      weatherLayer = L.layerGroup().addTo(map);
      waypointLayer = L.layerGroup().addTo(map);

      L.control
        .layers(
          {
            "OSM Germany": osmDe,
            OpenStreetMap: osm,
            CyclOSM: cyclosm,
            OpenTopoMap: topo,
            Satellite: satellite,
          },
          {
            "Waymarked Cycling": waymarkedLayer("cycling"),
            "Waymarked Hiking": waymarkedLayer("hiking"),
            "Waymarked MTB": waymarkedLayer("mtb"),
            "OSM Points of Interest": poiLayer,
            "Route Photos": photoLayer,
            "Weather & Wind": weatherLayer,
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
        if (callbacks.onMapClick) callbacks.onMapClick(e.latlng.lng, e.latlng.lat);
      });

      map.on("moveend", () => {
        if (callbacks.onViewChange && map) {
          const c = map.getCenter();
          callbacks.onViewChange(map.getZoom(), c.lat, c.lng, locationControl.privateView(c));
        }
      });

      if (typeof ResizeObserver !== "undefined") {
        resizeObserver = new ResizeObserver(() => {
          if (map) map.invalidateSize(false);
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

    setWaypoints(jsonStr, lockEndpoints, lockPins) {
      if (!map || !waypointLayer) return;
      if (pinsLocked !== lockPins) map.closePopup();
      pinsLocked = lockPins;
      const pts = safeParseJson(jsonStr, "setWaypoints");
      if (!Array.isArray(pts)) return;
      waypointLayer.clearLayers();
      const locked = Boolean(lockEndpoints);
      pts.forEach((pt, idx) => {
        const isStart = idx === 0;
        const isEnd = idx === pts.length - 1;
        const isLockedEnd = locked && (isStart || isEnd);
        const label = isStart ? "A" : isEnd ? "B" : String(idx);
        const baseCls = isStart ? "wpt-start" : isEnd ? "wpt-end" : "wpt-via";
        const cls = isLockedEnd ? `${baseCls} wpt-locked` : baseCls;
        const icon = L.divIcon({
          className: `brouter-wpt-icon ${cls}`,
          html: `<span>${label}</span>`,
          iconSize: [32, 32],
          iconAnchor: [16, 16],
        });
        const marker = L.marker([pt.lat, pt.lon], {
          draggable: !isLockedEnd && !pinsLocked,
          interactive: !pinsLocked,
          keyboard: !pinsLocked,
          zIndexOffset: 1000,
          icon,
        }).addTo(waypointLayer);
        if (pinsLocked) return;
        const tip = isLockedEnd
          ? isStart
            ? "Leg Start (anchored to parcours end)"
            : "Leg End (anchored to next parcours start)"
          : isStart
          ? "Start (drag to move, right-click to remove)"
          : isEnd
          ? "Destination (drag to move, right-click to remove)"
          : `Via ${idx} (drag to move, right-click to remove)`;
        marker.bindTooltip(tip, { direction: "top", offset: [0, -17] });
        if (!isLockedEnd) {
          marker.on("dragend", (ev) => {
            const ll = ev.target.getLatLng();
            if (callbacks.onWaypointDrag) callbacks.onWaypointDrag(idx, ll.lng, ll.lat);
          });
          bindRightClick(marker, "onWaypointRightClick", idx);
        }
      });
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
      const draftStyle = { color: "#ea580c", weight: 2, dashArray: "4 4", interactive: false };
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
        }).addTo(draftPolygonLayer);
      });
    },

    setRoute(coordsJson, slopeJson, useSlope) {
      if (!map || !routeLayer) return;
      const coords = safeParseJson(coordsJson, "setRoute");
      if (coords === null) return;
      routeLayer.clearLayers();
      routeHitLine = null;
      if (!Array.isArray(coords) || coords.length < 2) {
        selection?.group.remove();
        selection = null;
        return;
      }
      const latlngs = toLatLngs(coords);

      // Crisp white outer casing so route stands out cleanly on OSM/CyclOSM/Topo maps
      if (useSlope && slopeJson) {
        addCasedLine(routeLayer, latlngs, { weight: 8, opacity: 0.9 }, null);
        const slopeSegs = safeParseJson(slopeJson, "setRoute.slope");
        for (const seg of Array.isArray(slopeSegs) ? slopeSegs : []) {
          if (!seg || !Array.isArray(seg.pts) || seg.pts.length < 2) continue;
          L.polyline(toLatLngs(seg.pts), {
            color: safeColor(seg.color, "#315bee"),
            weight: 4.8,
            opacity: 0.95,
            ...LINE_CAPS,
          }).addTo(routeLayer);
        }
      } else {
        addCasedLine(
          routeLayer,
          latlngs,
          { weight: 8, opacity: 0.9 },
          { color: "#315bee", weight: 4.8, opacity: 0.95 }
        );
      }

      // Transparent wider hit target on top so clicking anywhere along the route inserts a via-point
      routeHitLine = addHitLine(
        routeLayer,
        latlngs,
        () => (pinsLocked ? "Pins locked" : "Click route to insert a via-point"),
        { sticky: true, opacity: 0.9 },
        (ev) => {
          if (!pinsLocked && callbacks.onRouteClick) callbacks.onRouteClick(ev.latlng.lng, ev.latlng.lat);
        }
      );
      // Keep the selection visible when switching between slope and blue.
      selection?.group.bringToFront();
    },

    setRouteSelection(start, end, reveal) {
      if (!routeHitLine || !(start < end)) {
        selection?.group.remove();
        selection = null;
        return;
      }

      // The hit line has one vertex per route point even in slope mode.
      const points = routeHitLine.getLatLngs();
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
      const at = (index) => {
        const i = Math.floor(index);
        if (i >= maxIdx) return points[maxIdx];
        const t = index - i;
        if (!t || i + 1 >= points.length) return points[i];
        const a = points[i], b = points[i + 1];
        return L.latLng(a.lat + t * (b.lat - a.lat), a.lng + t * (b.lng - a.lng));
      };
      const segment = points.slice(Math.floor(clampedStart) + 1, Math.ceil(clampedEnd));
      segment.unshift(at(clampedStart));
      segment.push(at(clampedEnd));
      // Update the same paths while dragging, including both endpoint dots.
      if (!selection) {
        const group = L.featureGroup().addTo(map);
        const casing = L.polyline([], { ...LINE_CAPS, weight: 11, color: "#1e293b" }).addTo(group);
        const line = L.polyline([], {
          ...LINE_CAPS, weight: 7, color: "#fbbf24", className: "route-selection",
        }).addTo(group);
        const dot = (pt) => L.circleMarker(pt, {
          radius: 6, color: "#1e293b", weight: 3, fillColor: "#fbbf24",
          fillOpacity: 1, interactive: false,
        }).addTo(group);
        selection = { group, casing, line, first: dot(segment[0]), last: dot(segment.at(-1)) };
      }
      selection.casing.setLatLngs(segment);
      selection.line.setLatLngs(segment);
      selection.first.setLatLng(segment[0]);
      selection.last.setLatLng(segment.at(-1));

      const bounds = selection.line.getBounds();
      if (reveal && !map.getBounds().contains(bounds)) {
        locationControl.pauseFollow();
        map.fitBounds(bounds, { padding: [36, 36], maxZoom: map.getZoom() });
      }
    },

    setParcoursSegments(jsonStr) {
      if (!map || !parcoursLayer) return;
      const segs = safeParseJson(jsonStr, "setParcoursSegments");
      if (!Array.isArray(segs)) return;
      parcoursLayer.clearLayers();
      if (segs.length === 0) return;

      for (const seg of segs) {
        if (!seg.visible || !seg.coords || seg.coords.length < 2) continue;
        const latlngs = toLatLngs(seg.coords);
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

    setSavedFreeLegs(jsonStr) {
      if (!map || !savedLegsLayer) return;
      savedLegsLayer.clearLayers();
      const legs = JSON.parse(jsonStr);
      if (!legs || legs.length === 0) return;

      for (const leg of legs) {
        if (!leg.coords || leg.coords.length < 2) continue;
        const latlngs = toLatLngs(leg.coords);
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
          }).addTo(savedLegsLayer);
          tip = `<strong>Unplanned Leg ${legNum}: ${legTitle}</strong><br/>Click to plan this free leg`;
        }

        addHitLine(savedLegsLayer, latlngs, tip, { sticky: true, opacity: 0.95 }, () => {
          if (!pinsLocked && callbacks.onSavedLegClick) {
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
          }
        ).addTo(segmentLayer);
      });
    },

    setHoverMarker(lon, lat, visible) {
      if (!map) return;
      if (!visible) {
        if (hoverMarker) {
          map.removeLayer(hoverMarker);
          hoverMarker = null;
        }
        return;
      }
      if (!hoverMarker) {
        hoverMarker = L.circleMarker([lat, lon], {
          radius: 7,
          color: "#1e293b",
          fillColor: "#f59e0b",
          fillOpacity: 1.0,
          weight: 2.5,
        }).addTo(map);
      } else {
        hoverMarker.setLatLng([lat, lon]);
      }
    },

    fitRoute(jsonStr) {
      if (!map) return;
      locationControl.pauseFollow();
      const coords = JSON.parse(jsonStr);
      if (!coords || coords.length < 2) return;
      map.fitBounds(L.latLngBounds(toLatLngs(coords)), { padding: [36, 36] });
    },

    panTo(lon, lat) {
      if (!map) return;
      locationControl.pauseFollow();
      map.panTo([lat, lon], { animate: true, duration: 0.35 });
    },

    panToZoom(lon, lat, minZoom) {
      if (!map) return;
      locationControl.pauseFollow();
      const targetZoom = Math.max(map.getZoom(), minZoom || 13);
      map.setView([lat, lon], targetZoom, { animate: true });
    },

    setEnrichmentCallbacks(onPoiAddVia, onPoiTogglePin, onPhotoSelect) {
      Object.assign(callbacks, { onPoiAddVia, onPoiTogglePin, onPhotoSelect });
    },

    getBounds() {
      if (!map) return "";
      const b = map.getBounds();
      return JSON.stringify({
        south: b.getSouth(),
        west: b.getWest(),
        north: b.getNorth(),
        east: b.getEast(),
        zoom: Math.round(map.getZoom()),
      });
    },

    setPois(jsonStr) {
      if (!map || !poiLayer) return;
      poiLayer.clearLayers();
      const pois = JSON.parse(jsonStr);
      if (!pois || pois.length === 0) return;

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

        const linkEls = [
          extLink(poi.website, "Website"),
          extLink(poi.osm_url, "OSM"),
        ].filter(Boolean);

        const container = el(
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
                  if (!pinsLocked && callbacks.onPoiAddVia) callbacks.onPoiAddVia(poi.lon, poi.lat);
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
                  if (!pinsLocked && callbacks.onPoiTogglePin) callbacks.onPoiTogglePin(poi.id);
                  marker.closePopup();
                },
              },
              poi.pinned ? "Unpin GPX" : "Pin to GPX"
            )
          )
        );
        marker.bindPopup(container, { maxWidth: 260, className: "brouter-rich-popup" });
      }
    },

    setPhotos(jsonStr) {
      if (!map || !photoLayer) return;
      photoLayer.clearLayers();
      const photos = JSON.parse(jsonStr);
      if (!photos || photos.length === 0) return;

      for (const ph of photos) {
        const bg = ph.color || "#0284c7";
        const icon = L.divIcon({
          className: "brouter-photo-icon",
          html: `<span style="background:${escapeHtml(bg)}">📷</span>`,
          iconSize: [26, 26],
          iconAnchor: [13, 13],
        });
        const marker = L.marker([ph.lat, ph.lon], { icon }).addTo(photoLayer);
        marker.bindTooltip(`${escapeHtml(ph.title)} (${escapeHtml(ph.source_label)})`, {
          direction: "top",
          offset: [0, -14],
        });

        const thumbSrc = safeHttpUrl(ph.thumb_url);
        const metaParts = [ph.source_label];
        if (ph.captured_at) metaParts.push(ph.captured_at);
        if (typeof ph.route_dist_m === "number") {
          metaParts.push(`km ${(ph.route_dist_m / 1000).toFixed(1)}`);
        }

        const container = el(
          "div",
          { class: "photo-popup" },
          thumbSrc &&
            el("img", {
              src: thumbSrc,
              alt: ph.title || "Route photo",
              loading: "lazy",
              class: "photo-popup-img",
              onClick: (ev) => {
                ev.stopPropagation();
                if (callbacks.onPhotoSelect) callbacks.onPhotoSelect(ph.id);
              },
            }),
          el("div", { class: "poi-popup-title" }, ph.title || "Photo"),
          el("div", { class: "poi-popup-meta" }, metaParts.join(" · ")),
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
                  if (callbacks.onPhotoSelect) callbacks.onPhotoSelect(ph.id);
                  marker.closePopup();
                },
              },
              "Preview"
            ),
            extLink(ph.page_url, "Source", "poi-popup-btn")
          )
        );
        marker.bindPopup(container, { maxWidth: 270, className: "brouter-rich-popup" });
      }
    },

    setWeatherPoints(jsonStr) {
      if (!map || !weatherLayer) return;
      weatherLayer.clearLayers();
      const pts = JSON.parse(jsonStr);
      if (!pts || pts.length === 0) return;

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
