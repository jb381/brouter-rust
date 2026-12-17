(function () {
  let map = null;
  let waypointLayer = null;
  let nogoLayer = null;
  let nogoPolygonLayer = null;
  let draftPolygonLayer = null;
  let routeLayer = null;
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

  function safeHttpUrl(url) {
    if (!url || typeof url !== "string") return "";
    const trimmed = url.trim();
    return trimmed.startsWith("https://") || trimmed.startsWith("http://") ? trimmed : "";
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
      .replace(/"/g, "&quot;");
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
      // Retain the last private center until the user moves away from it.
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
        callbacks.gps("unavailable", 0, 0, 0);
        return;
      }
      const weak = () => {
        if (token !== generation) return;
        clearFix();
        callbacks.gps("weak", 0, 0, 0);
      };
      watchId = navigator.geolocation.watchPosition(({ coords }) => {
        if (token !== generation) return;
        if (!(coords.accuracy <= 60)) return weak();
        showFix(coords, follow, marker ? map.getZoom() : Math.max(map.getZoom(), 15));
        clearTimeout(expiry);
        expiry = setTimeout(weak, 25000);
        callbacks.gps("fix", coords.longitude, coords.latitude, coords.accuracy);
      }, ({ code }) => {
        if (token !== generation) return;
        if (code !== 1) return weak();
        watch(false);
        callbacks.gps("denied", 0, 0, 0);
      }, options);
    }

    control.onAdd = () => {
      const box = L.DomUtil.create("div", "locate-control");
      L.DomEvent.disableClickPropagation(box);
      button = L.DomUtil.create("button", "locate-button", box);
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
      watch, pauseFollow,
      privateView: (center) => watchId !== null || (fix !== null && center.distanceTo(fix) < 1000),
    };
  }

  window.__brouterMap = {
    setGpsCallback(callback) { callbacks.gps = callback; },
    watchLocation(start) { locationControl.watch(start); },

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
      callbacks.onMapClick = onMapClick;
      callbacks.onWaypointDrag = onWaypointDrag;
      callbacks.onWaypointRightClick = onWaypointRightClick;
      callbacks.onNogoRightClick = onNogoRightClick;
      callbacks.onNogoPolygonRightClick = onNogoPolygonRightClick;
      callbacks.onRouteClick = onRouteClick;
      callbacks.onSavedLegClick = onSavedLegClick;
      callbacks.onViewChange = onViewChange;

      const el = document.getElementById(containerId);
      if (!el) return;
      if (typeof L === "undefined") {
        el.textContent = "Map failed to load: Leaflet library unavailable.";
        el.style.padding = "24px";
        el.style.color = "#b91c1c";
        return;
      }
      if (resizeObserver) {
        resizeObserver.disconnect();
        resizeObserver = null;
      }
      if (map) {
        map.remove();
        hoverMarker = null;
      }

      const osmDe = L.tileLayer("https://tile.openstreetmap.de/{z}/{x}/{y}.png", {
        maxNativeZoom: 18,
        maxZoom: 19,
        attribution:
          '&copy; <a href="https://www.openstreetmap.org/copyright">OpenStreetMap</a> contributors, tiles by OpenStreetMap.de',
      });
      const osm = L.tileLayer("https://{s}.tile.openstreetmap.org/{z}/{x}/{y}.png", {
        maxZoom: 19,
        attribution: "&copy; OpenStreetMap contributors",
      });
      const cyclosm = L.tileLayer(
        "https://{s}.tile-cyclosm.openstreetmap.fr/cyclosm/{z}/{x}/{y}.png",
        {
          maxZoom: 20,
          attribution: "&copy; CyclOSM &amp; OpenStreetMap contributors",
        }
      );
      const topo = L.tileLayer("https://{s}.tile.opentopomap.org/{z}/{x}/{y}.png", {
        maxZoom: 17,
        attribution: "&copy; OpenTopoMap &amp; OpenStreetMap contributors",
      });
      const satellite = L.tileLayer(
        "https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{z}/{y}/{x}",
        {
          maxZoom: 19,
          attribution: "Tiles &copy; Esri &mdash; World Imagery",
        }
      );

      // Free signed-route overlays from Waymarked Trails (off by default, toggleable in Layer Control)
      const waymarkedCycling = L.tileLayer(
        "https://tile.waymarkedtrails.org/cycling/{z}/{x}/{y}.png",
        {
          maxZoom: 18,
          opacity: 0.82,
          attribution: '&copy; <a href="https://waymarkedtrails.org">Waymarked Trails</a>',
        }
      );
      const waymarkedHiking = L.tileLayer(
        "https://tile.waymarkedtrails.org/hiking/{z}/{x}/{y}.png",
        {
          maxZoom: 18,
          opacity: 0.82,
          attribution: '&copy; <a href="https://waymarkedtrails.org">Waymarked Trails</a>',
        }
      );
      const waymarkedMtb = L.tileLayer(
        "https://tile.waymarkedtrails.org/mtb/{z}/{x}/{y}.png",
        {
          maxZoom: 18,
          opacity: 0.82,
          attribution: '&copy; <a href="https://waymarkedtrails.org">Waymarked Trails</a>',
        }
      );

      map = L.map(el, {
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
            "Waymarked Cycling": waymarkedCycling,
            "Waymarked Hiking": waymarkedHiking,
            "Waymarked MTB": waymarkedMtb,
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
        if (callbacks.onMapClick) {
          callbacks.onMapClick(e.latlng.lng, e.latlng.lat);
        }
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
        resizeObserver.observe(el);
      }
    },

    invalidateSize() {
      if (map) {
        map.invalidateSize(false);
      }
    },

    setView(lat, lon, zoom) {
      if (map) {
        map.setView([lat, lon], zoom, { animate: false });
      }
    },

    showSegmentsOverlay() {
      if (map && segmentLayer && !map.hasLayer(segmentLayer)) {
        segmentLayer.addTo(map);
      }
    },

    setWaypoints(jsonStr, lockEndpoints, lockPins) {
      if (pinsLocked !== lockPins) map.closePopup();
      pinsLocked = lockPins;
      if (!map || !waypointLayer) return;
      waypointLayer.clearLayers();
      const pts = JSON.parse(jsonStr);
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
            if (callbacks.onWaypointDrag) {
              callbacks.onWaypointDrag(idx, ll.lng, ll.lat);
            }
          });
          marker.on("contextmenu", (ev) => {
            L.DomEvent.preventDefault(ev);
            L.DomEvent.stopPropagation(ev);
            if (callbacks.onWaypointRightClick) {
              callbacks.onWaypointRightClick(idx);
            }
          });
        }
      });
    },

    setNogos(jsonStr) {
      if (!map || !nogoLayer) return;
      nogoLayer.clearLayers();
      const nogos = JSON.parse(jsonStr);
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
        circle.on("contextmenu", (ev) => {
          L.DomEvent.preventDefault(ev);
          L.DomEvent.stopPropagation(ev);
          if (!pinsLocked && callbacks.onNogoRightClick) {
            callbacks.onNogoRightClick(idx);
          }
        });
      });
    },

    setNogoPolygons(jsonStr) {
      if (!map || !nogoPolygonLayer) return;
      nogoPolygonLayer.clearLayers();
      const polys = JSON.parse(jsonStr);
      polys.forEach((p, idx) => {
        if (!p.points || p.points.length < 3) return;
        const latlngs = p.points.map((pt) => [pt[1], pt[0]]);
        const poly = L.polygon(latlngs, {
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
        poly.on("contextmenu", (ev) => {
          L.DomEvent.preventDefault(ev);
          L.DomEvent.stopPropagation(ev);
          if (!pinsLocked && callbacks.onNogoPolygonRightClick) {
            callbacks.onNogoPolygonRightClick(idx);
          }
        });
      });
    },

    setDraftPolygon(jsonStr) {
      if (!map || !draftPolygonLayer) return;
      draftPolygonLayer.clearLayers();
      const pts = JSON.parse(jsonStr);
      if (!pts || pts.length === 0) return;
      const latlngs = pts.map((pt) => [pt[1], pt[0]]);
      if (latlngs.length >= 3) {
        L.polygon(latlngs, {
          color: "#ea580c",
          fillColor: "#fb923c",
          fillOpacity: 0.18,
          weight: 2,
          dashArray: "4 4",
          interactive: false,
        }).addTo(draftPolygonLayer);
      } else if (latlngs.length === 2) {
        L.polyline(latlngs, {
          color: "#ea580c",
          weight: 2,
          dashArray: "4 4",
          interactive: false,
        }).addTo(draftPolygonLayer);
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
      routeLayer.clearLayers();
      const coords = JSON.parse(coordsJson);
      if (!coords || coords.length < 2) return;
      const latlngs = coords.map((c) => [c[1], c[0]]);

      // Crisp white outer casing so route stands out cleanly on OSM/CyclOSM/Topo maps
      L.polyline(latlngs, {
        color: "#ffffff",
        weight: 8,
        opacity: 0.9,
        lineJoin: "round",
        lineCap: "round",
        interactive: false,
      }).addTo(routeLayer);

      if (useSlope && slopeJson) {
        const segs = JSON.parse(slopeJson);
        if (segs && segs.length > 0) {
          for (const seg of segs) {
            if (!seg.pts || seg.pts.length < 2) continue;
            L.polyline(
              seg.pts.map((c) => [c[1], c[0]]),
              {
                color: seg.color,
                weight: 4.8,
                opacity: 0.95,
                lineJoin: "round",
                lineCap: "round",
                interactive: false,
              }
            ).addTo(routeLayer);
          }
        }
      } else {
        L.polyline(latlngs, {
          color: "#315bee",
          weight: 4.8,
          opacity: 0.95,
          lineJoin: "round",
          lineCap: "round",
          interactive: false,
        }).addTo(routeLayer);
      }

      // Transparent wider hit target on top so clicking anywhere along the route inserts a via-point
      const hitLine = L.polyline(latlngs, {
        color: "#000000",
        weight: 14,
        opacity: 0.001,
        interactive: true,
      }).addTo(routeLayer);
      hitLine.bindTooltip(() => pinsLocked ? "Pins locked" : "Click route to insert a via-point", {
        sticky: true,
        opacity: 0.9,
      });
      hitLine.on("click", (ev) => {
        L.DomEvent.stopPropagation(ev);
        if (callbacks.onRouteClick) {
          callbacks.onRouteClick(ev.latlng.lng, ev.latlng.lat);
        }
      });
    },

    setParcoursSegments(jsonStr) {
      if (!map || !parcoursLayer) return;
      parcoursLayer.clearLayers();
      const segs = JSON.parse(jsonStr);
      if (!segs || segs.length === 0) return;

      for (const seg of segs) {
        if (!seg.visible || !seg.coords || seg.coords.length < 2) continue;
        const latlngs = seg.coords.map((c) => [c[1], c[0]]);
        const col = seg.color || "#9333ea";
        const num = seg.index + 1;
        const ascPart = seg.ascent_m > 0 ? ` · +${seg.ascent_m} m` : "";
        const statsTip = `<strong>P${num} · ${escapeHtml(seg.name)}</strong><br/>Mandatory Parcours · ${formatDistJs(seg.distance_m)}${ascPart}`;

        // White halo casing + rich mandatory parcours stroke
        L.polyline(latlngs, {
          color: "#ffffff",
          weight: 8.5,
          opacity: 0.92,
          lineJoin: "round",
          lineCap: "round",
          interactive: false,
        }).addTo(parcoursLayer);

        const mainLine = L.polyline(latlngs, {
          color: col,
          weight: 4.8,
          opacity: 0.96,
          lineJoin: "round",
          lineCap: "round",
          interactive: true,
        }).addTo(parcoursLayer);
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
        const startLL = latlngs[0];
        const endLL = latlngs[latlngs.length - 1];

        const startIcon = L.divIcon({
          className: "parcours-pin parcours-pin-start",
          html: `<span style="background:${col}">P${num}▸</span>`,
          iconSize: [38, 22],
          iconAnchor: [19, 11],
        });
        L.marker(startLL, { icon: startIcon, interactive: true })
          .bindTooltip(`P${num} Start · ${escapeHtml(seg.name)}`, {
            direction: "top",
            offset: [0, -12],
          })
          .addTo(parcoursLayer);

        const endIcon = L.divIcon({
          className: "parcours-pin parcours-pin-end",
          html: `<span style="border-color:${col};color:${col}">P${num}■</span>`,
          iconSize: [38, 22],
          iconAnchor: [19, 11],
        });
        L.marker(endLL, { icon: endIcon, interactive: true })
          .bindTooltip(`P${num} End · ${escapeHtml(seg.name)}`, {
            direction: "top",
            offset: [0, -12],
          })
          .addTo(parcoursLayer);
      }
    },

    setSavedFreeLegs(jsonStr) {
      if (!map || !savedLegsLayer) return;
      savedLegsLayer.clearLayers();
      const legs = JSON.parse(jsonStr);
      if (!legs || legs.length === 0) return;

      for (const leg of legs) {
        if (!leg.coords || leg.coords.length < 2) continue;
        const latlngs = leg.coords.map((c) => [c[1], c[0]]);
        const legNum = leg.index + 1;

        if (leg.routed) {
          // White casing + distinct indigo-slate line for saved (inactive) free legs
          L.polyline(latlngs, {
            color: "#ffffff",
            weight: 7,
            opacity: 0.85,
            lineJoin: "round",
            lineCap: "round",
            interactive: false,
          }).addTo(savedLegsLayer);

          L.polyline(latlngs, {
            color: "#3b82f6",
            weight: 4,
            opacity: 0.72,
            lineJoin: "round",
            lineCap: "round",
            interactive: false,
          }).addTo(savedLegsLayer);

          const hit = L.polyline(latlngs, {
            color: "#000000",
            weight: 14,
            opacity: 0.001,
            interactive: true,
          }).addTo(savedLegsLayer);
          hit.bindTooltip(
            `<strong>Leg ${legNum}: ${escapeHtml(leg.from_name)} → ${escapeHtml(leg.to_name)}</strong><br/>${formatDistJs(leg.distance_m)} · +${leg.ascent_m} m · ${escapeHtml(leg.profile)} (click to edit)`,
            { sticky: true, opacity: 0.95 }
          );
          hit.on("click", (ev) => {
            L.DomEvent.stopPropagation(ev);
            if (!pinsLocked && callbacks.onSavedLegClick) {
              callbacks.onSavedLegClick(leg.from_id, leg.to_id);
            }
          });
        } else {
          // Subtle dotted connector showing unplanned gap between consecutive mandatory segments
          L.polyline(latlngs, {
            color: "#64748b",
            weight: 2.5,
            opacity: 0.65,
            dashArray: "5 8",
            interactive: false,
          }).addTo(savedLegsLayer);

          const hit = L.polyline(latlngs, {
            color: "#000000",
            weight: 14,
            opacity: 0.001,
            interactive: true,
          }).addTo(savedLegsLayer);
          hit.bindTooltip(
            `<strong>Unplanned Leg ${legNum}: ${escapeHtml(leg.from_name)} → ${escapeHtml(leg.to_name)}</strong><br/>Click to plan this free leg`,
            { sticky: true, opacity: 0.95 }
          );
          hit.on("click", (ev) => {
            L.DomEvent.stopPropagation(ev);
            if (!pinsLocked && callbacks.onSavedLegClick) {
              callbacks.onSavedLegClick(leg.from_id, leg.to_id);
            }
          });
        }
      }
    },

    setSegments(jsonStr) {
      if (!map || !segmentLayer) return;
      segmentLayer.clearLayers();
      const segs = JSON.parse(jsonStr);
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
      const bounds = L.latLngBounds(coords.map((c) => [c[1], c[0]]));
      map.fitBounds(bounds, { padding: [36, 36] });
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
      callbacks.onPoiAddVia = onPoiAddVia;
      callbacks.onPoiTogglePin = onPoiTogglePin;
      callbacks.onPhotoSelect = onPhotoSelect;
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
        const badge = escapeHtml(poi.badge || "P");
        const pinnedCls = poi.pinned ? " poi-pin-pinned" : "";
        const icon = L.divIcon({
          className: `brouter-poi-icon${pinnedCls}`,
          html: `<span style="background:${escapeHtml(bg)}">${badge}</span>`,
          iconSize: [26, 26],
          iconAnchor: [13, 13],
        });
        const marker = L.marker([poi.lat, poi.lon], { icon }).addTo(poiLayer);
        marker.bindTooltip(
          `${escapeHtml(poi.name)} · ${escapeHtml(poi.category_label)}`,
          { direction: "top", offset: [0, -14] }
        );

        const container = document.createElement("div");
        container.className = "poi-popup";

        const head = document.createElement("div");
        head.className = "poi-popup-head";
        const catPill = document.createElement("span");
        catPill.className = "poi-popup-cat";
        catPill.style.background = bg;
        catPill.textContent = poi.category_label || "POI";
        head.appendChild(catPill);
        if (typeof poi.route_dist_m === "number") {
          const km = document.createElement("span");
          km.className = "poi-popup-km";
          km.textContent = `km ${(poi.route_dist_m / 1000).toFixed(1)}`;
          head.appendChild(km);
        }
        container.appendChild(head);

        const title = document.createElement("div");
        title.className = "poi-popup-title";
        title.textContent = poi.name || "Point of interest";
        container.appendChild(title);

        if (poi.detail) {
          const det = document.createElement("div");
          det.className = "poi-popup-meta";
          det.textContent = poi.detail;
          container.appendChild(det);
        }
        if (poi.opening_hours) {
          const hrs = document.createElement("div");
          hrs.className = "poi-popup-meta";
          hrs.textContent = `Hours: ${poi.opening_hours}`;
          container.appendChild(hrs);
        }
        if (poi.phone) {
          const ph = document.createElement("div");
          ph.className = "poi-popup-meta";
          ph.textContent = `Tel: ${poi.phone}`;
          container.appendChild(ph);
        }

        const links = document.createElement("div");
        links.className = "poi-popup-links";
        const webHref = safeHttpUrl(poi.website);
        if (webHref) {
          const a = document.createElement("a");
          a.href = webHref;
          a.target = "_blank";
          a.rel = "noopener noreferrer";
          a.textContent = "Website";
          links.appendChild(a);
        }
        const osmHref = safeHttpUrl(poi.osm_url);
        if (osmHref) {
          const a = document.createElement("a");
          a.href = osmHref;
          a.target = "_blank";
          a.rel = "noopener noreferrer";
          a.textContent = "OSM";
          links.appendChild(a);
        }
        if (links.childElementCount > 0) {
          container.appendChild(links);
        }

        const actions = document.createElement("div");
        actions.className = "poi-popup-actions";

        const viaBtn = document.createElement("button");
        viaBtn.type = "button";
        viaBtn.className = "poi-popup-btn poi-popup-btn-primary";
        viaBtn.textContent = "+ Via-point";
        viaBtn.addEventListener("click", (ev) => {
          ev.stopPropagation();
          if (!pinsLocked && callbacks.onPoiAddVia) {
            callbacks.onPoiAddVia(poi.lon, poi.lat);
          }
          marker.closePopup();
        });
        actions.appendChild(viaBtn);

        const pinBtn = document.createElement("button");
        pinBtn.type = "button";
        pinBtn.className = "poi-popup-btn";
        pinBtn.textContent = poi.pinned ? "Unpin GPX" : "Pin to GPX";
        pinBtn.addEventListener("click", (ev) => {
          ev.stopPropagation();
          if (!pinsLocked && callbacks.onPoiTogglePin) {
            callbacks.onPoiTogglePin(poi.id);
          }
          marker.closePopup();
        });
        actions.appendChild(pinBtn);

        container.appendChild(actions);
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

        const container = document.createElement("div");
        container.className = "photo-popup";
        const thumbSrc = safeHttpUrl(ph.thumb_url);
        if (thumbSrc) {
          const img = document.createElement("img");
          img.src = thumbSrc;
          img.alt = ph.title || "Route photo";
          img.loading = "lazy";
          img.className = "photo-popup-img";
          img.addEventListener("click", (ev) => {
            ev.stopPropagation();
            if (callbacks.onPhotoSelect) {
              callbacks.onPhotoSelect(ph.id);
            }
          });
          container.appendChild(img);
        }
        const title = document.createElement("div");
        title.className = "poi-popup-title";
        title.textContent = ph.title || "Photo";
        container.appendChild(title);

        const meta = document.createElement("div");
        meta.className = "poi-popup-meta";
        const metaParts = [ph.source_label];
        if (ph.captured_at) metaParts.push(ph.captured_at);
        if (typeof ph.route_dist_m === "number") {
          metaParts.push(`km ${(ph.route_dist_m / 1000).toFixed(1)}`);
        }
        meta.textContent = metaParts.join(" · ");
        container.appendChild(meta);

        const actions = document.createElement("div");
        actions.className = "poi-popup-actions";
        const openBtn = document.createElement("button");
        openBtn.type = "button";
        openBtn.className = "poi-popup-btn poi-popup-btn-primary";
        openBtn.textContent = "Preview";
        openBtn.addEventListener("click", (ev) => {
          ev.stopPropagation();
          if (callbacks.onPhotoSelect) {
            callbacks.onPhotoSelect(ph.id);
          }
          marker.closePopup();
        });
        actions.appendChild(openBtn);

        const extHref = safeHttpUrl(ph.page_url);
        if (extHref) {
          const a = document.createElement("a");
          a.href = extHref;
          a.target = "_blank";
          a.rel = "noopener noreferrer";
          a.className = "poi-popup-btn";
          a.textContent = "Source";
          actions.appendChild(a);
        }
        container.appendChild(actions);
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
