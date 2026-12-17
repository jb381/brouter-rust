//! Safe zero-`unsafe` JS bridge to `window.__brouterMap` (Leaflet) using `js_sys::Reflect`.

use std::collections::HashMap;

use js_sys::{Array, Function, Reflect};
use serde::Serialize;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;

use crate::api::{NogoCircle, NogoPolygon, SegmentInfo, WaypointPt};
use crate::enrichment::{
    MapBounds, OsmPoi, PhotoItem, PinnedPoi, RouteWeatherReport, format_hhmm_local,
    wmo_weather_label,
};
use crate::parcours::{FreeLegKey, ParcoursSegment, SavedFreeLeg};

fn bridge_obj() -> Option<JsValue> {
    let win = web_sys::window()?;
    let val = Reflect::get(&win, &JsValue::from_str("__brouterMap")).ok()?;
    if val.is_undefined() || val.is_null() {
        None
    } else {
        Some(val)
    }
}

fn call_bridge(method: &str, args: &Array) {
    let Some(obj) = bridge_obj() else {
        return;
    };
    let Ok(func_val) = Reflect::get(&obj, &JsValue::from_str(method)) else {
        return;
    };
    let Some(func) = func_val.dyn_ref::<Function>() else {
        return;
    };
    let _ = func.apply(&obj, args);
}

/// Initializes the Leaflet map and registers Rust callbacks for map clicks, waypoint drags,
/// right-clicks, route line clicks (via-point insertion), saved free-leg clicks, and viewport changes.
#[allow(clippy::too_many_arguments)]
pub fn init_map<F1, F2, F3, F4, F5, F6, F7, F8>(
    container_id: &str,
    on_click: F1,
    on_drag: F2,
    on_right_click: F3,
    on_nogo_right_click: F4,
    on_nogo_polygon_right_click: F5,
    on_route_click: F6,
    on_saved_leg_click: F7,
    on_view_change: F8,
    initial_view: (f64, f64, u8),
) where
    F1: Fn(f64, f64) + 'static,
    F2: Fn(usize, f64, f64) + 'static,
    F3: Fn(usize) + 'static,
    F4: Fn(usize) + 'static,
    F5: Fn(usize) + 'static,
    F6: Fn(f64, f64) + 'static,
    F7: Fn(u64, u64) + 'static,
    F8: Fn(u8, f64, f64, bool) + 'static,
{
    let cb_click = Closure::<dyn Fn(f64, f64)>::new(on_click);
    let cb_drag = Closure::<dyn Fn(u32, f64, f64)>::new(move |idx, lon, lat| {
        on_drag(idx as usize, lon, lat);
    });
    let cb_rc = Closure::<dyn Fn(u32)>::new(move |idx| {
        on_right_click(idx as usize);
    });
    let cb_nogo_rc = Closure::<dyn Fn(u32)>::new(move |idx| {
        on_nogo_right_click(idx as usize);
    });
    let cb_nogo_poly_rc = Closure::<dyn Fn(u32)>::new(move |idx| {
        on_nogo_polygon_right_click(idx as usize);
    });
    let cb_route_click = Closure::<dyn Fn(f64, f64)>::new(on_route_click);
    let cb_saved_leg_click = Closure::<dyn Fn(f64, f64)>::new(move |from_id, to_id| {
        if from_id >= 0.0 && to_id >= 0.0 {
            on_saved_leg_click(from_id as u64, to_id as u64);
        }
    });
    let cb_view = Closure::<dyn Fn(f64, f64, f64, bool)>::new(
        move |zoom: f64, lat: f64, lon: f64, private: bool| {
            let z = zoom.round().clamp(1.0, 20.0) as u8;
            on_view_change(z, lat, lon, private);
        },
    );

    let args = Array::new();
    args.push(&JsValue::from_str(container_id));
    args.push(cb_click.as_ref());
    args.push(cb_drag.as_ref());
    args.push(cb_rc.as_ref());
    args.push(cb_nogo_rc.as_ref());
    args.push(cb_nogo_poly_rc.as_ref());
    args.push(cb_route_click.as_ref());
    args.push(cb_saved_leg_click.as_ref());
    args.push(cb_view.as_ref());
    let (lat, lon, zoom) = initial_view;
    args.push(&JsValue::from_f64(lat));
    args.push(&JsValue::from_f64(lon));
    args.push(&JsValue::from_f64(f64::from(zoom)));
    call_bridge("init", &args);

    // Keep closures alive for the lifetime of the SPA page
    cb_click.forget();
    cb_drag.forget();
    cb_rc.forget();
    cb_nogo_rc.forget();
    cb_nogo_poly_rc.forget();
    cb_route_click.forget();
    cb_saved_leg_click.forget();
    cb_view.forget();
}

pub fn invalidate_size() {
    call_bridge("invalidateSize", &Array::new());
}

pub fn show_segments_overlay() {
    call_bridge("showSegmentsOverlay", &Array::new());
}

pub fn sync_waypoints(waypoints: &[WaypointPt], lock_endpoints: bool, locked: bool) {
    if let Ok(json) = serde_json::to_string(waypoints) {
        let args = Array::of3(
            &JsValue::from_str(&json),
            &JsValue::from_bool(lock_endpoints),
            &JsValue::from_bool(locked),
        );
        call_bridge("setWaypoints", &args);
    }
}

pub fn sync_nogos(nogos: &[NogoCircle]) {
    if let Ok(json) = serde_json::to_string(nogos) {
        let args = Array::of1(&JsValue::from_str(&json));
        call_bridge("setNogos", &args);
    }
}

pub fn sync_nogo_polygons(polygons: &[NogoPolygon]) {
    if let Ok(json) = serde_json::to_string(polygons) {
        let args = Array::of1(&JsValue::from_str(&json));
        call_bridge("setNogoPolygons", &args);
    }
}

pub fn sync_draft_polygon(points: &[(f64, f64)]) {
    if let Ok(json) = serde_json::to_string(points) {
        let args = Array::of1(&JsValue::from_str(&json));
        call_bridge("setDraftPolygon", &args);
    }
}

pub fn sync_route_styled(
    coords_json: Option<&str>,
    slope_segments_json: Option<&str>,
    use_slope: bool,
) {
    let args = Array::of3(
        &JsValue::from_str(coords_json.unwrap_or("[]")),
        &JsValue::from_str(slope_segments_json.unwrap_or("[]")),
        &JsValue::from_bool(use_slope),
    );
    call_bridge("setRoute", &args);
}

#[derive(Serialize)]
struct JsParcoursSegment<'a> {
    id: u64,
    index: usize,
    name: &'a str,
    color: &'a str,
    visible: bool,
    distance_m: i32,
    ascent_m: i32,
    coords: Vec<[f64; 2]>,
}

pub fn sync_parcours_segments(segments: &[ParcoursSegment]) {
    let payload: Vec<JsParcoursSegment<'_>> = segments
        .iter()
        .enumerate()
        .map(|(idx, seg)| {
            // Downsample extremely dense GPX tracks only for map rendering (>3000 pts)
            // while always preserving exact start and end coordinates.
            let n = seg.points.len();
            let step = (n / 2500).max(1);
            let mut coords: Vec<[f64; 2]> = seg
                .points
                .iter()
                .step_by(step)
                .map(|p| [p.lon, p.lat])
                .collect();
            if let Some(last) = seg.points.last()
                && coords.last() != Some(&[last.lon, last.lat])
            {
                coords.push([last.lon, last.lat]);
            }
            JsParcoursSegment {
                id: seg.id,
                index: idx,
                name: &seg.name,
                color: seg.color,
                visible: seg.visible,
                distance_m: seg.distance_m,
                ascent_m: seg.ascent_m,
                coords,
            }
        })
        .collect();
    if let Ok(json) = serde_json::to_string(&payload) {
        let args = Array::of1(&JsValue::from_str(&json));
        call_bridge("setParcoursSegments", &args);
    }
}

#[derive(Serialize)]
struct JsSavedFreeLeg<'a> {
    from_id: u64,
    to_id: u64,
    index: usize,
    from_name: &'a str,
    to_name: &'a str,
    routed: bool,
    distance_m: i32,
    ascent_m: i32,
    profile: &'a str,
    coords: Vec<[f64; 2]>,
}

/// Syncs all consecutive inter-parcours free legs (except the currently active leg, which is
/// rendered in `routeLayer` with full slope styling and via-point editing) to Leaflet.
pub fn sync_saved_free_legs(
    segments: &[ParcoursSegment],
    free_legs: &HashMap<FreeLegKey, SavedFreeLeg>,
    active_leg: Option<FreeLegKey>,
) {
    let mut payload = Vec::new();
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
            let n = route.points.len();
            let step = (n / 1800).max(1);
            let mut coords: Vec<[f64; 2]> = route
                .points
                .iter()
                .step_by(step)
                .map(|p| [p.lon, p.lat])
                .collect();
            if let Some(last) = route.points.last()
                && coords.last() != Some(&[last.lon, last.lat])
            {
                coords.push([last.lon, last.lat]);
            }
            payload.push(JsSavedFreeLeg {
                from_id: from.id,
                to_id: to.id,
                index: idx,
                from_name: &from.name,
                to_name: &to.name,
                routed: true,
                distance_m: route.distance_m,
                ascent_m: route.filtered_ascend_m,
                profile: leg.effective_profile(),
                coords,
            });
        } else if let (Some(start), Some(end)) = (from.end_coord(), to.start_coord()) {
            payload.push(JsSavedFreeLeg {
                from_id: from.id,
                to_id: to.id,
                index: idx,
                from_name: &from.name,
                to_name: &to.name,
                routed: false,
                distance_m: 0,
                ascent_m: 0,
                profile: "",
                coords: vec![[start.0, start.1], [end.0, end.1]],
            });
        }
    }
    if let Ok(json) = serde_json::to_string(&payload) {
        let args = Array::of1(&JsValue::from_str(&json));
        call_bridge("setSavedFreeLegs", &args);
    }
}

pub fn sync_segments(segments: &[SegmentInfo]) {
    if let Ok(json) = serde_json::to_string(segments) {
        let args = Array::of1(&JsValue::from_str(&json));
        call_bridge("setSegments", &args);
    }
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

pub fn fit_route(coords_json: &str) {
    let args = Array::of1(&JsValue::from_str(coords_json));
    call_bridge("fitRoute", &args);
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

/// Registers interactive callbacks from POI and photo map popups back into Leptos state.
pub fn register_enrichment_callbacks<F1, F2, F3>(
    on_poi_add_via: F1,
    on_poi_toggle_pin: F2,
    on_photo_select: F3,
) where
    F1: Fn(f64, f64) + 'static,
    F2: Fn(String) + 'static,
    F3: Fn(String) + 'static,
{
    let cb_via = Closure::<dyn Fn(f64, f64)>::new(on_poi_add_via);
    let cb_pin = Closure::<dyn Fn(String)>::new(on_poi_toggle_pin);
    let cb_photo = Closure::<dyn Fn(String)>::new(on_photo_select);
    let args = Array::of3(cb_via.as_ref(), cb_pin.as_ref(), cb_photo.as_ref());
    call_bridge("setEnrichmentCallbacks", &args);
    cb_via.forget();
    cb_pin.forget();
    cb_photo.forget();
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
        let is_pinned = pinned.iter().any(|p| p.id == poi.id);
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
            pinned: is_pinned,
        });
    }
    // Keep pinned POIs visible on the map even if the user clears or switches POI search results
    for pin in pinned {
        if pois.iter().any(|p| p.id == pin.id) {
            continue;
        }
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
    if let Ok(json) = serde_json::to_string(&payload) {
        let args = Array::of1(&JsValue::from_str(&json));
        call_bridge("setPois", &args);
    }
}

#[derive(Serialize)]
struct JsPhoto<'a> {
    id: &'a str,
    title: &'a str,
    lat: f64,
    lon: f64,
    color: &'static str,
    source_label: &'static str,
    thumb_url: &'a str,
    page_url: &'a str,
    captured_at: Option<&'a str>,
    route_dist_m: Option<f64>,
}

/// Renders Wikimedia Commons & Panoramax photo pins onto the Leaflet map.
pub fn sync_photos(photos: &[PhotoItem]) {
    let payload: Vec<JsPhoto<'_>> = photos
        .iter()
        .map(|ph| JsPhoto {
            id: &ph.id,
            title: &ph.title,
            lat: ph.lat,
            lon: ph.lon,
            color: ph.source.color(),
            source_label: ph.source.label(),
            thumb_url: &ph.thumb_url,
            page_url: &ph.page_url,
            captured_at: ph.captured_at.as_deref(),
            route_dist_m: ph.route_dist_m,
        })
        .collect();
    if let Ok(json) = serde_json::to_string(&payload) {
        let args = Array::of1(&JsValue::from_str(&json));
        call_bridge("setPhotos", &args);
    }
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
    if let Ok(json) = serde_json::to_string(&payload) {
        let args = Array::of1(&JsValue::from_str(&json));
        call_bridge("setWeatherPoints", &args);
    }
}

pub fn register_gps(on_fix: impl Fn(String, f64, f64, f64) + 'static) {
    let callback = Closure::<dyn Fn(String, f64, f64, f64)>::new(on_fix);
    call_bridge("setGpsCallback", &Array::of1(callback.as_ref()));
    callback.forget();
}

pub fn watch_location(start: bool) {
    call_bridge("watchLocation", &Array::of1(&JsValue::from_bool(start)));
}
