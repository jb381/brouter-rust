//! Safe zero-`unsafe` JS bridge to `window.__brouterMap` (Leaflet) using `js_sys::Reflect`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;

use js_sys::{Array, Float64Array, Function, Promise, Reflect, Uint8Array, Uint32Array};
use serde::Serialize;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::JsFuture;

use crate::api::{
    ComputedRoute, NogoCircle, NogoPolygon, SegmentInfo, WaypointPt, downsample_flat_lat_lon,
};
use crate::enrichment::{
    MapBounds, OsmPoi, PinnedPoi, RouteWeatherReport, format_hhmm_local,
    wmo_weather_label,
};
use crate::parcours::{FreeLegKey, ParcoursSegment, SavedFreeLeg};
use crate::squadrats::{
    SquadratsDataset, SquadratsPrefs, SquadratsRouteImpact, UberSquare, ZOOM_SQUADRAT,
    ZOOM_SQUADRATINHO, pack_tile_pairs, unpack_tile_pairs,
};
use crate::stop_names::StopNames;

fn bridge_obj() -> Option<JsValue> {
    let win = web_sys::window()?;
    let val = Reflect::get(&win, &JsValue::from_str("__brouterMap")).ok()?;
    if val.is_undefined() || val.is_null() {
        None
    } else {
        Some(val)
    }
}

fn call_bridge(method: &str, args: &Array) -> Option<JsValue> {
    let obj = bridge_obj()?;
    let func = Reflect::get(&obj, &JsValue::from_str(method)).ok()?;
    func.dyn_ref::<Function>()?.apply(&obj, args).ok()
}

fn send_json<T: Serialize + ?Sized>(method: &str, value: &T) {
    if let Ok(json) = serde_json::to_string(value) {
        call_bridge(method, &Array::of1(&JsValue::from_str(&json)));
    }
}

#[derive(Default)]
struct RegisteredCallbacks {
    init: Vec<Box<dyn Any>>,
    enrichment: Vec<Box<dyn Any>>,
    squadrats: Vec<Box<dyn Any>>,
    close: Vec<Box<dyn Any>>,
}

thread_local! {
    static MAP_CALLBACKS: RefCell<RegisteredCallbacks> = RefCell::new(RegisteredCallbacks::default());
}

/// Drops all registered JS bridge closures after detaching JS references cleanly.
pub fn cleanup_map() {
    call_bridge("destroy", &Array::new());
    let old = MAP_CALLBACKS.with(|slot| std::mem::take(&mut *slot.borrow_mut()));
    drop(old);
}

macro_rules! push_cb {
    ($args:expr, $store:expr, $ty:ty, $cb:expr) => {{
        let closure = Closure::<$ty>::new($cb);
        $args.push(closure.as_ref());
        $store.push(Box::new(closure));
    }};
}

/// Calls `on_close` if the user asks to close something, e.g. with Back on Android.
/// Replaces the previous callback, `None` ends it.
pub fn watch_close(on_close: Option<impl Fn() + 'static>) {
    let args = Array::new();
    let mut stored: Vec<Box<dyn Any>> = Vec::new();
    if let Some(on_close) = on_close {
        push_cb!(args, stored, dyn Fn(), on_close);
    }
    call_bridge("watchClose", &args);
    let old = MAP_CALLBACKS.with(|slot| std::mem::replace(&mut slot.borrow_mut().close, stored));
    drop(old);
}

/// Initializes the Leaflet map and registers Rust callbacks for map clicks, waypoint drags,
/// right-clicks, route line clicks (via-point insertion), saved free-leg clicks, viewport changes,
/// and double clicks. Map and route clicks return whether they added a stop.
#[allow(clippy::too_many_arguments)]
pub fn init_map<F1, F2, F3, F4, F5, F6, F7, F8, F9, F10>(
    container_id: &str,
    on_click: F1,
    on_drag: F2,
    on_right_click: F3,
    on_nogo_right_click: F4,
    on_nogo_polygon_right_click: F5,
    on_route_click: F6,
    on_saved_leg_click: F7,
    on_view_change: F8,
    on_double_click: F9,
    on_route_hover: F10,
    initial_view: (f64, f64, u8),
) where
    F1: Fn(f64, f64) -> bool + 'static,
    F2: Fn(usize, f64, f64) + 'static,
    F3: Fn(usize) + 'static,
    F4: Fn(usize) + 'static,
    F5: Fn(usize) + 'static,
    F6: Fn(f64, f64) -> bool + 'static,
    F7: Fn(u64, u64) + 'static,
    F8: Fn(u8, f64, f64, bool) + 'static,
    F9: Fn(usize) + 'static,
    F10: Fn(Option<usize>) + 'static,
{
    let args = Array::new();
    let mut stored: Vec<Box<dyn Any>> = Vec::with_capacity(10);
    args.push(&JsValue::from_str(container_id));
    push_cb!(args, stored, dyn Fn(f64, f64) -> bool, on_click);
    push_cb!(args, stored, dyn Fn(u32, f64, f64), move |idx, lon, lat| on_drag(idx as usize, lon, lat));
    push_cb!(args, stored, dyn Fn(u32), move |idx| on_right_click(idx as usize));
    push_cb!(args, stored, dyn Fn(u32), move |idx| on_nogo_right_click(idx as usize));
    push_cb!(args, stored, dyn Fn(u32), move |idx| on_nogo_polygon_right_click(idx as usize));
    push_cb!(args, stored, dyn Fn(f64, f64) -> bool, on_route_click);
    push_cb!(args, stored, dyn Fn(f64, f64), move |from_id, to_id| {
        if from_id >= 0.0 && to_id >= 0.0 {
            on_saved_leg_click(from_id as u64, to_id as u64);
        }
    });
    push_cb!(args, stored, dyn Fn(f64, f64, f64, bool), move |zoom: f64, lat: f64, lon: f64, private: bool| {
        on_view_change(zoom.round().clamp(1.0, 20.0) as u8, lat, lon, private);
    });
    push_cb!(args, stored, dyn Fn(u32), move |added| on_double_click(added as usize));
    push_cb!(args, stored, dyn Fn(f64), move |idx: f64| {
        on_route_hover((idx >= 0.0).then_some(idx as usize));
    });
    let (lat, lon, zoom) = initial_view;
    args.push(&JsValue::from_f64(lat));
    args.push(&JsValue::from_f64(lon));
    args.push(&JsValue::from_f64(f64::from(zoom)));
    call_bridge("init", &args);
    // Replace previous init closures only after JS has overwritten its callback references,
    // dropping old closures outside the RefCell borrow.
    let old = MAP_CALLBACKS.with(|slot| std::mem::replace(&mut slot.borrow_mut().init, stored));
    drop(old);
}

pub fn invalidate_size() {
    call_bridge("invalidateSize", &Array::new());
}

pub fn show_segments_overlay() {
    call_bridge("showSegmentsOverlay", &Array::new());
}

#[derive(Serialize)]
struct JsWaypoint<'a> {
    lon: f64,
    lat: f64,
    name: Option<&'a str>,
}

pub fn sync_waypoints(waypoints: &[WaypointPt], names: &StopNames, lock_endpoints: bool) {
    let stops: Vec<_> = waypoints
        .iter()
        .map(|&WaypointPt { lon, lat, .. }| JsWaypoint { lon, lat, name: names.get(lon, lat) })
        .collect();
    if let Ok(json) = serde_json::to_string(&stops) {
        let args = Array::of2(
            &JsValue::from_str(&json),
            &JsValue::from_bool(lock_endpoints),
        );
        call_bridge("setWaypoints", &args);
    }
}

pub fn sync_nogos(nogos: &[NogoCircle]) {
    send_json("setNogos", nogos);
}

pub fn sync_nogo_polygons(polygons: &[NogoPolygon]) {
    send_json("setNogoPolygons", polygons);
}

pub fn sync_draft_polygon(points: &[(f64, f64)]) {
    send_json("setDraftPolygon", points);
}

/// Closes the popup of a stop. False when none was open.
pub fn close_stop_popup() -> bool {
    call_bridge("closeStopPopup", &Array::new()).is_some_and(|open| open.is_truthy())
}

/// While corners of an avoid area are placed, clicks on route lines belong to the area.
pub fn set_drawing(on: bool) {
    call_bridge("setDrawing", &Array::of1(&JsValue::from_bool(on)));
}

fn palette_js_array(items: &[crate::api::TagShare]) -> Array {
    let arr = Array::new_with_length(items.len() as u32);
    for (i, it) in items.iter().enumerate() {
        arr.set(i as u32, JsValue::from_str(it.color.as_ref()));
    }
    arr
}

/// Transfers route polyline & slope/surface/road-type runs to Leaflet via typed arrays
/// (zero JSON serialization or parsing).
pub fn sync_route(route: Option<&ComputedRoute>, color_mode: u8) {
    let args = Array::new();
    match route {
        Some(r) if r.points.len() >= 2 => {
            let mut flat = Vec::with_capacity(r.points.len() * 2);
            for p in &r.points {
                flat.push(p.lat);
                flat.push(p.lon);
            }
            args.push(&Float64Array::from(flat.as_slice()));
            args.push(&Float64Array::from(r.slope_lat_lon.as_slice()));
            args.push(&Uint8Array::from(r.slope_run_colors.as_slice()));
            args.push(&Uint32Array::from(r.slope_run_counts.as_slice()));
            args.push(&Float64Array::from(r.surface_runs.lat_lon.as_slice()));
            args.push(&Uint8Array::from(r.surface_runs.colors.as_slice()));
            args.push(&Uint32Array::from(r.surface_runs.counts.as_slice()));
            args.push(&palette_js_array(&r.surface_breakdown));
            args.push(&Float64Array::from(r.highway_runs.lat_lon.as_slice()));
            args.push(&Uint8Array::from(r.highway_runs.colors.as_slice()));
            args.push(&Uint32Array::from(r.highway_runs.counts.as_slice()));
            args.push(&palette_js_array(&r.highway_breakdown));
            args.push(&JsValue::from_f64(f64::from(color_mode)));
        }
        _ => {
            let empty_f64 = Float64Array::new_with_length(0);
            let empty_u8 = Uint8Array::new_with_length(0);
            let empty_u32 = Uint32Array::new_with_length(0);
            let empty_arr = Array::new();
            args.push(&empty_f64);
            args.push(&empty_f64);
            args.push(&empty_u8);
            args.push(&empty_u32);
            args.push(&empty_f64);
            args.push(&empty_u8);
            args.push(&empty_u32);
            args.push(&empty_arr);
            args.push(&empty_f64);
            args.push(&empty_u8);
            args.push(&empty_u32);
            args.push(&empty_arr);
            args.push(&JsValue::from_f64(f64::from(color_mode)));
        }
    }
    call_bridge("setRouteBinary", &args);
}

/// Highlights matching OSM tag spans along the active route via fractional point index pairs.
pub fn set_route_tag_highlights(ranges_flat: &[f64], color: &str) {
    let args = Array::of2(
        &Float64Array::from(ranges_flat),
        &JsValue::from_str(color),
    );
    call_bridge("setRouteTagHighlights", &args);
}

/// Shows a first-pass route as a dashed line in place of the active route, or removes it.
pub fn sync_route_preview(route: Option<&ComputedRoute>) {
    let flat: Vec<f64> = route
        .filter(|r| r.points.len() >= 2)
        .map(|r| r.points.iter().flat_map(|p| [p.lat, p.lon]).collect())
        .unwrap_or_default();
    call_bridge(
        "setRoutePreview",
        &Array::of1(&Float64Array::from(flat.as_slice())),
    );
}

/// Swaps the active route's cached Classic/Slope/Surface/RoadType layers in place.
pub fn set_route_color_mode(color_mode: u8) {
    call_bridge("setRouteColorMode", &Array::of1(&JsValue::from_f64(f64::from(color_mode))));
}

#[derive(Serialize)]
struct JsParcoursSegmentMeta<'a> {
    index: usize,
    name: &'a str,
    color: &'a str,
    visible: bool,
    distance_m: i32,
    ascent_m: i32,
}

pub fn sync_parcours_segments(segments: &[ParcoursSegment]) {
    let mut meta = Vec::with_capacity(segments.len());
    let coords_arr = Array::new();
    for (idx, seg) in segments.iter().enumerate() {
        meta.push(JsParcoursSegmentMeta {
            index: idx,
            name: &seg.name,
            color: seg.color,
            visible: seg.visible,
            distance_m: seg.distance_m,
            ascent_m: seg.ascent_m,
        });
        let flat = if seg.visible {
            downsample_flat_lat_lon(&seg.points, 2500, |p| (p.lat, p.lon))
        } else {
            Vec::new()
        };
        coords_arr.push(&Float64Array::from(flat.as_slice()));
    }
    if let Ok(json) = serde_json::to_string(&meta) {
        let args = Array::of2(&JsValue::from_str(&json), &coords_arr);
        call_bridge("setParcoursSegments", &args);
    }
}

#[derive(Serialize)]
struct JsSavedFreeLegMeta<'a> {
    from_id: u64,
    to_id: u64,
    index: usize,
    from_name: &'a str,
    to_name: &'a str,
    routed: bool,
    distance_m: i32,
    ascent_m: i32,
    profile: &'a str,
}

/// Syncs all consecutive inter-parcours free legs (except the currently active leg, which is
/// rendered in `routeLayer` with full slope styling and via-point editing) to Leaflet.
pub fn sync_saved_free_legs(
    segments: &[ParcoursSegment],
    free_legs: &HashMap<FreeLegKey, SavedFreeLeg>,
    active_leg: Option<FreeLegKey>,
) {
    let mut meta = Vec::new();
    let coords_arr = Array::new();
    for (idx, pair) in segments.windows(2).enumerate() {
        let from = &pair[0];
        let to = &pair[1];
        let key = (from.id, to.id);
        if active_leg == Some(key) {
            continue;
        }
        if let Some(leg) = free_legs.get(&key)
            && let Some(ref route) = leg.route
            && route.points.len() >= 2
        {
            meta.push(JsSavedFreeLegMeta {
                from_id: from.id,
                to_id: to.id,
                index: idx,
                from_name: &from.name,
                to_name: &to.name,
                routed: true,
                distance_m: route.distance_m,
                ascent_m: route.filtered_ascend_m,
                profile: leg.effective_profile(),
            });
            let flat = downsample_flat_lat_lon(&route.points, 1800, |p| (p.lat, p.lon));
            coords_arr.push(&Float64Array::from(flat.as_slice()));
        } else if let (Some(start), Some(end)) = (from.end_coord(), to.start_coord()) {
            meta.push(JsSavedFreeLegMeta {
                from_id: from.id,
                to_id: to.id,
                index: idx,
                from_name: &from.name,
                to_name: &to.name,
                routed: false,
                distance_m: 0,
                ascent_m: 0,
                profile: "",
            });
            let flat = [start.1, start.0, end.1, end.0];
            coords_arr.push(&Float64Array::from(flat.as_slice()));
        }
    }
    if let Ok(json) = serde_json::to_string(&meta) {
        let args = Array::of2(&JsValue::from_str(&json), &coords_arr);
        call_bridge("setSavedFreeLegs", &args);
    }
}

pub fn sync_segments(segments: &[SegmentInfo]) {
    send_json("setSegments", segments);
}

/// Fractional indices place the two ends between vertices of the full route.
pub fn set_route_selection(start: f64, end: f64, reveal: bool) {
    let args = Array::of3(
        &JsValue::from_f64(start),
        &JsValue::from_f64(end),
        &JsValue::from_bool(reveal),
    );
    call_bridge("setRouteSelection", &args);
}

pub fn set_hover_marker(pos: Option<(f64, f64)>) {
    let args = match pos {
        Some((lon, lat)) => Array::of3(
            &JsValue::from_f64(lon),
            &JsValue::from_f64(lat),
            &JsValue::from_bool(true),
        ),
        None => Array::of3(
            &JsValue::from_f64(0.0),
            &JsValue::from_f64(0.0),
            &JsValue::from_bool(false),
        ),
    };
    call_bridge("setHoverMarker", &args);
}

pub fn pan_to(lon: f64, lat: f64) {
    let args = Array::of2(&JsValue::from_f64(lon), &JsValue::from_f64(lat));
    call_bridge("panTo", &args);
}

pub fn pan_to_zoom(lon: f64, lat: f64, min_zoom: u8) {
    let args = Array::of3(
        &JsValue::from_f64(lon),
        &JsValue::from_f64(lat),
        &JsValue::from_f64(f64::from(min_zoom)),
    );
    call_bridge("panToZoom", &args);
}

/// Registers interactive callbacks from POI map popups back into Leptos state.
pub fn register_enrichment_callbacks<F1, F2>(
    on_poi_add_via: F1,
    on_poi_toggle_pin: F2,
) where
    F1: Fn(f64, f64, String) + 'static,
    F2: Fn(String) + 'static,
{
    let args = Array::new();
    let mut stored: Vec<Box<dyn Any>> = Vec::with_capacity(2);
    push_cb!(args, stored, dyn Fn(f64, f64, String), on_poi_add_via);
    push_cb!(args, stored, dyn Fn(String), on_poi_toggle_pin);
    call_bridge("setEnrichmentCallbacks", &args);
    let old =
        MAP_CALLBACKS.with(|slot| std::mem::replace(&mut slot.borrow_mut().enrichment, stored));
    drop(old);
}

/// Queries the current Leaflet map viewport bounds (`south, west, north, east, zoom`).
pub fn get_map_bounds() -> Option<MapBounds> {
    let obj = bridge_obj()?;
    let func_val = Reflect::get(&obj, &JsValue::from_str("getBounds")).ok()?;
    let func = func_val.dyn_ref::<Function>()?;
    let res = func.call0(&obj).ok()?;
    let json = res.as_string()?;
    if json.is_empty() {
        return None;
    }
    serde_json::from_str::<MapBounds>(&json).ok()
}

#[derive(Serialize)]
struct JsPoi<'a> {
    id: &'a str,
    name: &'a str,
    lat: f64,
    lon: f64,
    color: &'static str,
    badge: &'static str,
    category_label: &'static str,
    detail: Option<&'a str>,
    opening_hours: Option<&'a str>,
    website: Option<&'a str>,
    phone: Option<&'a str>,
    osm_url: &'a str,
    route_dist_m: Option<f64>,
    pinned: bool,
}

/// Renders discovered OSM POIs plus any pinned POIs onto the Leaflet map.
pub fn sync_pois(pois: &[OsmPoi], pinned: &[PinnedPoi]) {
    let mut payload: Vec<JsPoi<'_>> = Vec::with_capacity(pois.len() + pinned.len());
    for poi in pois {
        payload.push(JsPoi {
            id: &poi.id,
            name: &poi.name,
            lat: poi.lat,
            lon: poi.lon,
            color: poi.category.color(),
            badge: poi.category.badge_char(),
            category_label: poi.category.label(),
            detail: poi.detail.as_deref(),
            opening_hours: poi.opening_hours.as_deref(),
            website: poi.website.as_deref(),
            phone: poi.phone.as_deref(),
            osm_url: &poi.osm_url,
            route_dist_m: poi.route_dist_m,
            pinned: pinned.iter().any(|p| p.id == poi.id),
        });
    }
    // Keep pinned POIs visible on the map even if the user clears or switches POI search results
    for pin in pinned.iter().filter(|pin| !pois.iter().any(|p| p.id == pin.id)) {
        payload.push(JsPoi {
            id: &pin.id,
            name: &pin.name,
            lat: pin.lat,
            lon: pin.lon,
            color: pin.category.color(),
            badge: pin.category.badge_char(),
            category_label: pin.category.label(),
            detail: Some("Pinned for GPX export"),
            opening_hours: None,
            website: None,
            phone: None,
            osm_url: "",
            route_dist_m: None,
            pinned: true,
        });
    }
    send_json("setPois", &payload);
}

#[derive(Serialize)]
struct JsWeatherPoint {
    lat: f64,
    lon: f64,
    dist_m: f64,
    eta_local: String,
    temp_c: f64,
    precip_prob_pct: u8,
    wind_speed_kmh: f64,
    wind_from_deg: f64,
    wind_label: &'static str,
    wind_color: &'static str,
    condition: &'static str,
}

/// Renders route weather & wind direction badges onto the Leaflet map.
pub fn sync_weather(report: Option<&RouteWeatherReport>, tz_offset_east_min: i32) {
    let payload: Vec<JsWeatherPoint> = match report {
        Some(rep) => rep
            .checkpoints
            .iter()
            .map(|c| JsWeatherPoint {
                lat: c.lat,
                lon: c.lon,
                dist_m: c.dist_m,
                eta_local: format_hhmm_local(c.eta_utc_secs, tz_offset_east_min),
                temp_c: c.temp_c,
                precip_prob_pct: c.precip_prob_pct,
                wind_speed_kmh: c.wind_speed_kmh,
                wind_from_deg: c.wind_from_deg,
                wind_label: c.wind_effect.kind.label(),
                wind_color: c.wind_effect.kind.color(),
                condition: wmo_weather_label(c.weather_code),
            })
            .collect(),
        None => Vec::new(),
    };
    send_json("setWeatherPoints", &payload);
}

pub fn set_view(lon: f64, lat: f64, zoom: u8) {
    let args = Array::of3(
        &JsValue::from_f64(lon),
        &JsValue::from_f64(lat),
        &JsValue::from_f64(f64::from(zoom)),
    );
    call_bridge("setView", &args);
}

/// Fits a link's stops if it has no view, or its view showed them only on a bigger screen.
pub fn fit_linked_stops((west, south, east, north): (f64, f64, f64, f64), has_view: bool) {
    let args: Array = [west, south, east, north].map(JsValue::from_f64).iter().collect();
    args.push(&has_view.into());
    call_bridge("fitLinkedStops", &args);
}

/// Fits the map smoothly to a geographic bounding box `(west, south, east, north)`.
pub fn fit_geo_bounds(west: f64, south: f64, east: f64, north: f64) {
    let args = Array::new();
    args.push(&JsValue::from_f64(west));
    args.push(&JsValue::from_f64(south));
    args.push(&JsValue::from_f64(east));
    args.push(&JsValue::from_f64(north));
    call_bridge("fitGeoBounds", &args);
}

/// Moves the map to a box around all stops, unless they are all in plain view already.
pub fn show_stops(west: f64, south: f64, east: f64, north: f64) {
    let args = [west, south, east, north].map(JsValue::from_f64);
    call_bridge("showStops", &args.iter().collect());
}

/// Registers a callback invoked when the user toggles the "Squadrats" overlay in Leaflet's layer control.
pub fn register_squadrats_callbacks<F>(on_visible_change: F)
where
    F: Fn(bool) + 'static,
{
    let args = Array::new();
    let mut stored: Vec<Box<dyn Any>> = Vec::with_capacity(1);
    push_cb!(args, stored, dyn Fn(bool), on_visible_change);
    call_bridge("setSquadratsCallbacks", &args);
    let old =
        MAP_CALLBACKS.with(|slot| std::mem::replace(&mut slot.borrow_mut().squadrats, stored));
    drop(old);
}

#[derive(Serialize)]
struct JsSquadratsMeta {
    z14_uber: Option<UberSquare>,
    z17_uber: Option<UberSquare>,
    z17_locked: bool,
}

/// Transfers packed Squadrats visited, Yard, and 1-tile Yard target coordinate pairs to Leaflet
/// via `Uint32Array` (zero JSON serialization overhead for 100k+ tiles).
pub fn sync_squadrats_data(dataset: Option<&SquadratsDataset>) {
    let Some(ds) = dataset else {
        let empty = Uint32Array::new_with_length(0);
        let meta = serde_json::to_string(&JsSquadratsMeta {
            z14_uber: None,
            z17_uber: None,
            z17_locked: false,
        })
        .unwrap_or_else(|_| "{}".to_owned());
        let args = Array::new();
        for _ in 0..6 {
            args.push(&empty);
        }
        args.push(&JsValue::from_str(&meta));
        call_bridge("setSquadratsData", &args);
        return;
    };

    let z14 = pack_tile_pairs(&ds.z14.sorted_tiles);
    let z17 = pack_tile_pairs(&ds.z17.sorted_tiles);
    let z14_yard = pack_tile_pairs(&ds.z14.yard_tiles);
    let z17_yard = pack_tile_pairs(&ds.z17.yard_tiles);
    let z14_targets = pack_tile_pairs(&ds.z14.yard_targets);
    let z17_targets = pack_tile_pairs(&ds.z17.yard_targets);
    let meta = serde_json::to_string(&JsSquadratsMeta {
        z14_uber: ds.z14.uber,
        z17_uber: ds.z17.uber,
        z17_locked: ds.z17_locked,
    })
    .unwrap_or_else(|_| "{}".to_owned());

    let args = Array::new();
    args.push(&Uint32Array::from(z14.as_slice()));
    args.push(&Uint32Array::from(z17.as_slice()));
    args.push(&Uint32Array::from(z14_yard.as_slice()));
    args.push(&Uint32Array::from(z17_yard.as_slice()));
    args.push(&Uint32Array::from(z14_targets.as_slice()));
    args.push(&Uint32Array::from(z17_targets.as_slice()));
    args.push(&JsValue::from_str(&meta));
    call_bridge("setSquadratsData", &args);
}

/// Transfers the active route's newly collected Squadrats & Squadratinhos to Leaflet for live highlighting.
pub fn sync_squadrats_route_impact(impact: Option<&SquadratsRouteImpact>) {
    let (n14, n17) = match impact {
        Some(imp) => (pack_tile_pairs(&imp.new_z14), pack_tile_pairs(&imp.new_z17)),
        None => (Vec::new(), Vec::new()),
    };
    let args = Array::of2(
        &Uint32Array::from(n14.as_slice()),
        &Uint32Array::from(n17.as_slice()),
    );
    call_bridge("setSquadratsRouteNew", &args);
}

#[derive(Serialize)]
struct JsSquadratsOptions<'a> {
    visible: bool,
    grid_mode: &'a str,
    opacity: f64,
    show_grid: bool,
    show_yard: bool,
    show_uber: bool,
    show_targets: bool,
    show_route_new: bool,
}

/// Syncs Squadrats overlay display preferences (visibility, zoom mode, opacity, layer toggles) to Leaflet.
pub fn sync_squadrats_options(prefs: &SquadratsPrefs) {
    let opacity = if prefs.opacity.is_finite() {
        prefs.opacity.clamp(0.05, 0.85)
    } else {
        0.26
    };
    let opts = JsSquadratsOptions {
        visible: prefs.visible,
        grid_mode: prefs.grid_mode.as_js_str(),
        opacity,
        show_grid: prefs.show_grid,
        show_yard: prefs.show_yard,
        show_uber: prefs.show_uber,
        show_targets: prefs.show_targets,
        show_route_new: prefs.show_route_new,
    };
    send_json("setSquadratsOptions", &opts);
}

/// Cached Squadrats snapshot loaded from IndexedDB via `map.js`.
pub struct CachedSquadratsPayload {
    pub timestamp_ms: Option<u64>,
    pub z14_tiles: crate::squadrats::TileSet,
    pub z17_tiles: crate::squadrats::TileSet,
    pub z17_locked: bool,
}

/// Loads a cached Squadrats tile snapshot from IndexedDB for `uid`, if available.
pub async fn load_squadrats_cache(uid: &str) -> Option<CachedSquadratsPayload> {
    let obj = bridge_obj()?;
    let func_val = Reflect::get(&obj, &JsValue::from_str("loadSquadratsCache")).ok()?;
    let func = func_val.dyn_ref::<Function>()?;
    let promise_val = func.call1(&obj, &JsValue::from_str(uid)).ok()?;
    let promise = promise_val.dyn_into::<Promise>().ok()?;
    let result = JsFuture::from(promise).await.ok()?;
    if result.is_null() || result.is_undefined() {
        return None;
    }
    let ts = Reflect::get(&result, &JsValue::from_str("timestamp"))
        .ok()
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v as u64);
    let z17_locked = Reflect::get(&result, &JsValue::from_str("z17Locked"))
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let z14_arr = Reflect::get(&result, &JsValue::from_str("z14"))
        .ok()
        .and_then(|v| v.dyn_into::<Uint32Array>().ok())
        .map(|a| a.to_vec())
        .unwrap_or_default();
    let z17_arr = Reflect::get(&result, &JsValue::from_str("z17"))
        .ok()
        .and_then(|v| v.dyn_into::<Uint32Array>().ok())
        .map(|a| a.to_vec())
        .unwrap_or_default();
    if z14_arr.is_empty() && z17_arr.is_empty() {
        return None;
    }
    Some(CachedSquadratsPayload {
        timestamp_ms: ts,
        z14_tiles: unpack_tile_pairs(&z14_arr, ZOOM_SQUADRAT),
        z17_tiles: unpack_tile_pairs(&z17_arr, ZOOM_SQUADRATINHO),
        z17_locked,
    })
}

/// Persists a packed Squadrats tile snapshot into IndexedDB (best-effort, ignores private-mode blocks).
pub async fn save_squadrats_cache(uid: &str, ds: &SquadratsDataset) {
    let Some(obj) = bridge_obj() else {
        return;
    };
    let Ok(func_val) = Reflect::get(&obj, &JsValue::from_str("saveSquadratsCache")) else {
        return;
    };
    let Some(func) = func_val.dyn_ref::<Function>() else {
        return;
    };
    let z14 = pack_tile_pairs(&ds.z14.sorted_tiles);
    let z17 = pack_tile_pairs(&ds.z17.sorted_tiles);
    let args = Array::new();
    args.push(&JsValue::from_str(uid));
    args.push(&match ds.timestamp_ms {
        Some(ts) => JsValue::from_f64(ts as f64),
        None => JsValue::NULL,
    });
    args.push(&Uint32Array::from(z14.as_slice()));
    args.push(&Uint32Array::from(z17.as_slice()));
    args.push(&JsValue::from_bool(ds.z17_locked));
    if let Ok(promise_val) = func.apply(&obj, &args)
        && let Ok(promise) = promise_val.dyn_into::<Promise>()
    {
        let _ = JsFuture::from(promise).await;
    }
}

/// Removes a cached Squadrats snapshot from IndexedDB.
pub async fn clear_squadrats_cache(uid: &str) {
    let Some(obj) = bridge_obj() else {
        return;
    };
    let Ok(func_val) = Reflect::get(&obj, &JsValue::from_str("clearSquadratsCache")) else {
        return;
    };
    let Some(func) = func_val.dyn_ref::<Function>() else {
        return;
    };
    if let Ok(promise_val) = func.call1(&obj, &JsValue::from_str(uid))
        && let Ok(promise) = promise_val.dyn_into::<Promise>()
    {
        let _ = JsFuture::from(promise).await;
    }
}
