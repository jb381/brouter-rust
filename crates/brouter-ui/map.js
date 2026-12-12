(function () {
  let map = null;
  let waypointLayer = null;
  let nogoLayer = null;
  let nogoPolygonLayer = null;
  let draftPolygonLayer = null;
  let routeLayer = null;
  let referenceLayer = null;
  let segmentLayer = null;
  let hoverMarker = null;
  let callbacks = {
    onMapClick: null,
    onWaypointDrag: null,
    onWaypointRightClick: null,
    onNogoRightClick: null,
    onNogoPolygonRightClick: null,
    onRouteClick: null,
    onViewChange: null,
  };
  let resizeObserver = null;

  window.__brouterMap = {
    init(
      containerId,
      onMapClick,
      onWaypointDrag,
      onWaypointRightClick,
      onNogoRightClick,
      onNogoPolygonRightClick,
      onRouteClick,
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
        maxNativeZoom: 18, maxZoom: 19,
        attribution: '&copy; <a href="https://www.openstreetmap.org/copyright">OpenStreetMap</a> contributors, tiles by OpenStreetMap.de',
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
      referenceLayer = L.layerGroup().addTo(map);
      nogoLayer = L.layerGroup().addTo(map);
      nogoPolygonLayer = L.layerGroup().addTo(map);
      draftPolygonLayer = L.layerGroup().addTo(map);
      routeLayer = L.layerGroup().addTo(map);
      waypointLayer = L.layerGroup().addTo(map);

      L.control
        .layers(
          { "OSM Germany": osmDe, OpenStreetMap: osm, CyclOSM: cyclosm, OpenTopoMap: topo },
          {
            "Installed .rd5 Segments": segmentLayer,
            "Imported GPX Reference": referenceLayer,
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

    setWaypoints(jsonStr) {
      if (!map || !waypointLayer) return;
      waypointLayer.clearLayers();
      const pts = JSON.parse(jsonStr);
      pts.forEach((pt, idx) => {
        const label = idx === 0 ? "A" : idx === pts.length - 1 ? "B" : String(idx);
        const cls =
          idx === 0 ? "wpt-start" : idx === pts.length - 1 ? "wpt-end" : "wpt-via";
        const icon = L.divIcon({
          className: `brouter-wpt-icon ${cls}`,
          html: `<span>${label}</span>`,
          iconSize: [32, 32],
          iconAnchor: [16, 16],
        });
        const marker = L.marker([pt.lat, pt.lon], { draggable: true, icon }).addTo(
          waypointLayer
        );
        marker.bindTooltip(
          idx === 0
            ? "Start (drag to move, right-click to remove)"
            : idx === pts.length - 1
            ? "Destination (drag to move, right-click to remove)"
            : `Via ${idx} (drag to move, right-click to remove)`,
          { direction: "top", offset: [0, -17] }
        );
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

    setReferenceTrack(coordsJson, fit) {
      if (!map || !referenceLayer) return;
      referenceLayer.clearLayers();
      const coords = JSON.parse(coordsJson);
      if (!coords || coords.length < 2) return;
      const latlngs = coords.map((c) => [c[1], c[0]]);
      L.polyline(latlngs, {
        color: "#9333ea",
        weight: 3.5,
        opacity: 0.85,
        dashArray: "8 6",
        lineJoin: "round",
        lineCap: "round",
        interactive: false,
      }).addTo(referenceLayer);
      if (fit) {
        const bounds = L.latLngBounds(latlngs);
        map.fitBounds(bounds, { padding: [36, 36] });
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
