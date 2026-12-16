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
  let hoverMarker = null;
  let callbacks = {
    onMapClick: null,
    onWaypointDrag: null,
    onWaypointRightClick: null,
    onNogoRightClick: null,
    onNogoPolygonRightClick: null,
    onRouteClick: null,
    onSavedLegClick: null,
    onViewChange: null,
  };
  let resizeObserver = null;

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

  window.__brouterMap = {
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
      waypointLayer = L.layerGroup().addTo(map);

      L.control
        .layers(
          {
            "OSM Germany": osmDe,
            OpenStreetMap: osm,
            CyclOSM: cyclosm,
            OpenTopoMap: topo,
          },
          {
            "Installed .rd5 Segments": segmentLayer,
            "Mandatory Parcours GPX": parcoursLayer,
            "Planned Free Legs": savedLegsLayer,
          },
          { position: "topright" }
        )
        .addTo(map);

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
          callbacks.onViewChange(map.getZoom(), c.lat, c.lng);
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

    setWaypoints(jsonStr, lockEndpoints) {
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
          draggable: !isLockedEnd,
          icon,
        }).addTo(waypointLayer);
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
          if (callbacks.onNogoRightClick) {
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
          if (callbacks.onNogoPolygonRightClick) {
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
      hitLine.bindTooltip("Click route to insert a via-point", {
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
            if (callbacks.onSavedLegClick) {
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
            if (callbacks.onSavedLegClick) {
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
      const coords = JSON.parse(jsonStr);
      if (!coords || coords.length < 2) return;
      const bounds = L.latLngBounds(coords.map((c) => [c[1], c[0]]));
      map.fitBounds(bounds, { padding: [36, 36] });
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
  };
})();
