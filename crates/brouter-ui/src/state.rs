//! Reactive Leptos signals, undo/redo history, and multi-GPX parcours / free-leg state
//! for the BRouter Web UI.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use leptos::prelude::*;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::api::{
    ComputedRoute, NogoCircle, NogoPolygon, ProfileSummary, SegmentInfo, TagKind, WaypointPt,
    find_via_insert_index, is_retryable_error,
};
use crate::enrichment::{
    FoundPlaces, OsmPoi, PinnedPoi, PoiCategory, PoiSearch, RouteWeatherReport, route_areas_touch,
    same_path,
};
use crate::parcours::{
    FreeLegKey, ParcoursSegment, ParsedGpxTrack, RemovedParcours, SavedFreeLeg,
    parcours_color_for_index,
};
use crate::route_cache::RouteCache;
use crate::squadrats::{
    SquadratsDataset, SquadratsPrefs, SquadratsRouteImpact, load_prefs as load_squadrats_prefs,
};
use crate::stop_names::{StopLookups, StopNames};
use crate::wasm_client::LocalExportHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawMode {
    Waypoint,
    NogoPolygon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineBackend {
    Server,
    LocalWasm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExploreSection {
    Places,
    Weather,
    Squadrats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarTab {
    Profile,
    Waypoints,
    Explore,
    Export,
    Parcours,
    More,
    About,
    Data,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteColorMode {
    Classic,
    Slope,
    Surface,
    RoadType,
}

impl RouteColorMode {
    /// Wire integer passed to `map.js` (`setRouteBinary` / `setRouteColorMode`).
    pub fn as_js_code(self) -> u8 {
        match self {
            RouteColorMode::Classic => 0,
            RouteColorMode::Slope => 1,
            RouteColorMode::Surface => 2,
            RouteColorMode::RoadType => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistorySnapshot {
    pub waypoints: Vec<WaypointPt>,
    pub nogos: Vec<NogoCircle>,
    pub nogo_polygons: Vec<NogoPolygon>,
}

const MAX_HISTORY: usize = 50;
pub const MIN_AREA_CORNERS: usize = 3;

/// Distance on the screen between two nearby places, in CSS pixels.
fn screen_distance_px(a: (f64, f64), b: (f64, f64), zoom: u8) -> f64 {
    let px_per_degree = 256.0 * f64::from(zoom).exp2() / 360.0;
    let dx = (a.0 - b.0) * px_per_degree;
    let dy = (a.1 - b.1) * px_per_degree / a.1.to_radians().cos();
    dx.hypot(dy)
}

#[derive(Debug, Clone)]
pub struct NormalPlannerSnapshot {
    pub waypoints: Vec<WaypointPt>,
    pub selected_profile: String,
    pub custom_profile_id: Option<String>,
    pub param_overrides: HashMap<String, String>,
    pub alternative_idx: u8,
    pub engine_backend: EngineBackend,
    pub nogos: Vec<NogoCircle>,
    pub nogo_polygons: Vec<NogoPolygon>,
    pub route: Option<Arc<ComputedRoute>>,
    pub local_exports: Option<LocalExportHandle>,
}

#[derive(Clone, Copy)]
pub struct UiState {
    pub profiles: RwSignal<Vec<ProfileSummary>>,
    pub segments: RwSignal<Vec<SegmentInfo>>,
    pub local_segments: RwSignal<Vec<SegmentInfo>>,
    /// Changes once per finished load or removal, so several files cause one new route.
    pub local_files_rev: RwSignal<u64>,
    pub engine_backend: RwSignal<EngineBackend>,
    pub local_exports: RwSignal<Option<LocalExportHandle>>,
    pub wasm_upload_gen: RwSignal<u64>,
    pub wasm_status: RwSignal<Option<String>>,
    pub backend_user_gen: RwSignal<u64>,
    pub skip_next_route_calc: RwSignal<bool>,
    /// Calculates the same route again without rebuilding the stop list.
    pub route_retry: Trigger,
    pub selected_profile: RwSignal<String>,
    pub custom_profile_id: RwSignal<Option<String>>,
    pub param_overrides: RwSignal<HashMap<String, String>>,
    pub alternative_idx: RwSignal<u8>,
    pub waypoints: RwSignal<Vec<WaypointPt>>,
    pub stop_names: RwSignal<StopNames>,
    pub stop_lookups: StoredValue<StopLookups>,
    pub nogos: RwSignal<Vec<NogoCircle>>,
    pub nogo_polygons: RwSignal<Vec<NogoPolygon>>,
    pub draft_polygon: RwSignal<Vec<(f64, f64)>>,
    /// Set for a moment after an area was finished.
    pub area_just_finished: StoredValue<bool>,
    pub draw_mode: RwSignal<DrawMode>,
    pub roundtrip_open: RwSignal<bool>,
    pub roundtrip_length_km: RwSignal<f64>,
    pub roundtrip_dir_deg: RwSignal<f64>,
    pub roundtrip_points: RwSignal<usize>,
    /// Request number of the round trip that has not succeeded yet, and whether it interrupted
    /// another route.
    pub roundtrip_request: StoredValue<(u64, bool)>,
    /// Shown when the closest round trip is far from the wanted length.
    pub roundtrip_note: RwSignal<Option<String>>,
    pub explore_section: RwSignal<ExploreSection>,
    pub ride_tab: RwSignal<Option<SidebarTab>>,
    pub sidebar_tab: RwSignal<SidebarTab>,
    pub sidebar_open: RwSignal<bool>,
    pub elevation_open: RwSignal<bool>,
    pub route_color_mode: RwSignal<RouteColorMode>,
    pub highlighted_tag: RwSignal<Option<(TagKind, String)>>,
    pub route: RwSignal<Option<Arc<ComputedRoute>>>,
    pub loading: RwSignal<bool>,
    pub error: RwSignal<Option<String>>,
    pub route_request_seq: RwSignal<u64>,
    pub route_abort: StoredValue<Option<web_sys::AbortController>, LocalStorage>,
    pub route_cache: StoredValue<RefCell<RouteCache>, LocalStorage>,
    /// First-pass route shown while the full search for a long route is still running.
    pub route_preview: RwSignal<Option<Arc<ComputedRoute>>>,
    pub hovered_point_idx: RwSignal<Option<usize>>,
    pub editor_open: RwSignal<bool>,
    pub editor_source: RwSignal<String>,
    pub editor_status: RwSignal<Option<String>>,
    pub editor_seq: RwSignal<u64>,
    pub map_view: RwSignal<Option<(u8, f64, f64)>>,
    /// The last `map_view` that was not centered on the person's GPS fix. Only this one may
    /// leave the browser, in links and place searches.
    pub public_view: RwSignal<Option<(u8, f64, f64)>>,
    pub undo_stack: RwSignal<Vec<HistorySnapshot>>,
    pub redo_stack: RwSignal<Vec<HistorySnapshot>>,
    /// The plans that the last two clicks on the map left, latest first.
    pub clicked_plans: StoredValue<Vec<Vec<WaypointPt>>>,
    pub parcours_segments: RwSignal<Vec<ParcoursSegment>>,
    pub next_parcours_id: RwSignal<u64>,
    pub free_legs: RwSignal<HashMap<FreeLegKey, SavedFreeLeg>>,
    pub removed_parcours: RwSignal<Vec<RemovedParcours>>,
    pub active_leg: RwSignal<Option<FreeLegKey>>,
    pub batch_routing_legs: RwSignal<bool>,
    pub batch_route_gen: RwSignal<u64>,
    pub batch_status: RwSignal<Option<String>>,
    pub batch_abort: StoredValue<Option<web_sys::AbortController>, LocalStorage>,
    pub normal_snapshot: StoredValue<Option<NormalPlannerSnapshot>, LocalStorage>,
    pub include_gpx_turns: RwSignal<bool>,
    pub gpx_dragging: RwSignal<bool>,
    // Enrichment: OSM POIs, Open-Meteo weather & daylight
    pub poi_categories: RwSignal<Vec<PoiCategory>>,
    pub poi_corridor_m: RwSignal<u32>,
    pub pois: RwSignal<Rc<[OsmPoi]>, LocalStorage>,
    pub pinned_pois: RwSignal<Vec<PinnedPoi>>,
    pub poi_loading: RwSignal<bool>,
    pub poi_error: RwSignal<Option<String>>,
    pub poi_status: RwSignal<Option<String>>,
    pub poi_seq: RwSignal<u64>,
    /// The last search started, repeated by "Try again".
    pub poi_search: RwSignal<Option<PoiSearch>>,
    /// Complete result behind `pois`, which only holds what fits the current route.
    pub poi_found: RwSignal<Option<FoundPlaces>, LocalStorage>,
    pub departure_utc_secs: RwSignal<i64>,
    pub tz_offset_east_min: RwSignal<i32>,
    pub weather_report: RwSignal<Option<RouteWeatherReport>>,
    pub weather_loading: RwSignal<bool>,
    pub weather_error: RwSignal<Option<String>>,
    pub weather_seq: RwSignal<u64>,
    /// The route `weather_report` was made for.
    pub weather_route: RwSignal<Option<Arc<ComputedRoute>>>,
    // Squadrats tile-hunting overlay & live route impact
    pub squadrats_prefs: RwSignal<SquadratsPrefs>,
    pub squadrats_popover_open: RwSignal<bool>,
    pub squadrats_dataset: RwSignal<Option<SquadratsDataset>>,
    pub squadrats_route_impact: RwSignal<Option<SquadratsRouteImpact>>,
    pub squadrats_loading: RwSignal<bool>,
    pub squadrats_error: RwSignal<Option<String>>,
    pub squadrats_status: RwSignal<Option<String>>,
    pub squadrats_seq: RwSignal<u64>,
}

/// Browser offset east of UTC at `utc_secs`, which differs across a daylight-saving change.
#[cfg(target_arch = "wasm32")]
pub fn tz_offset_east_min_at(utc_secs: i64) -> i32 {
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(utc_secs as f64 * 1000.0));
    -(date.get_timezone_offset() as i32)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn tz_offset_east_min_at(_utc_secs: i64) -> i32 {
    0
}

fn default_clock_utc_and_tz() -> (i64, i32) {
    #[cfg(target_arch = "wasm32")]
    {
        let now_secs = (js_sys::Date::now() / 1000.0).floor() as i64;
        // Round to the nearest 5-minute mark for a clean datetime-local default
        let rounded = (now_secs / 300) * 300;
        (rounded, tz_offset_east_min_at(rounded))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        (1_781_600_400, 0) // 2026-06-16T09:00:00Z deterministic default for native unit tests
    }
}

/// Keeps `signal` for a reload of this browser tab. Nothing is sent anywhere, and blocked or
/// full storage only means that it is not remembered.
pub fn keep_for_reload<T>(signal: RwSignal<T>, key: &'static str)
where
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    let storage = || web_sys::window()?.session_storage().ok().flatten();
    let saved = storage().and_then(|tab| tab.get_item(key).ok().flatten());
    if let Some(value) = saved.and_then(|json| serde_json::from_str(&json).ok()) {
        signal.set(value);
    }
    Effect::watch(
        move || signal.with(|value| serde_json::to_string(value).ok()),
        move |json, old, _| {
            if old != Some(json)
                && let Some(json) = json
                && let Some(tab) = storage()
            {
                let _ = tab.set_item(key, json);
            }
        },
        false,
    );
}

impl UiState {
    pub fn new() -> Self {
        let (default_dep, default_tz) = default_clock_utc_and_tz();
        Self {
            profiles: RwSignal::new(Vec::new()),
            segments: RwSignal::new(Vec::new()),
            local_segments: RwSignal::new(Vec::new()),
            local_files_rev: RwSignal::new(0),
            engine_backend: RwSignal::new(EngineBackend::Server),
            local_exports: RwSignal::new(None),
            wasm_upload_gen: RwSignal::new(0),
            wasm_status: RwSignal::new(None),
            backend_user_gen: RwSignal::new(0),
            skip_next_route_calc: RwSignal::new(false),
            route_retry: Trigger::new(),
            selected_profile: RwSignal::new("tretvieh".to_owned()),
            custom_profile_id: RwSignal::new(None),
            param_overrides: RwSignal::new(HashMap::new()),
            alternative_idx: RwSignal::new(0),
            waypoints: RwSignal::new(Vec::new()),
            stop_names: RwSignal::new(StopNames::default()),
            stop_lookups: StoredValue::new(StopLookups::default()),
            nogos: RwSignal::new(Vec::new()),
            nogo_polygons: RwSignal::new(Vec::new()),
            draft_polygon: RwSignal::new(Vec::new()),
            area_just_finished: StoredValue::new(false),
            draw_mode: RwSignal::new(DrawMode::Waypoint),
            roundtrip_open: RwSignal::new(false),
            roundtrip_length_km: RwSignal::new(40.0),
            roundtrip_dir_deg: RwSignal::new(45.0),
            roundtrip_points: RwSignal::new(5),
            roundtrip_request: StoredValue::new((u64::MAX, false)),
            roundtrip_note: RwSignal::new(None),
            explore_section: RwSignal::new(ExploreSection::Places),
            ride_tab: RwSignal::new(None),
            sidebar_tab: RwSignal::new(SidebarTab::Waypoints),
            sidebar_open: RwSignal::new(false),
            elevation_open: RwSignal::new(false),
            route_color_mode: RwSignal::new(RouteColorMode::Slope),
            highlighted_tag: RwSignal::new(None),
            route: RwSignal::new(None),
            loading: RwSignal::new(false),
            error: RwSignal::new(None),
            route_request_seq: RwSignal::new(0),
            route_abort: StoredValue::new_local(None),
            route_cache: StoredValue::new_local(RefCell::new(RouteCache::new())),
            route_preview: RwSignal::new(None),
            hovered_point_idx: RwSignal::new(None),
            editor_open: RwSignal::new(false),
            editor_source: RwSignal::new(String::new()),
            editor_status: RwSignal::new(None),
            editor_seq: RwSignal::new(0),
            map_view: RwSignal::new(None),
            public_view: RwSignal::new(None),
            undo_stack: RwSignal::new(Vec::new()),
            redo_stack: RwSignal::new(Vec::new()),
            clicked_plans: StoredValue::new(Vec::new()),
            parcours_segments: RwSignal::new(Vec::new()),
            next_parcours_id: RwSignal::new(1),
            free_legs: RwSignal::new(HashMap::new()),
            removed_parcours: RwSignal::new(Vec::new()),
            active_leg: RwSignal::new(None),
            batch_routing_legs: RwSignal::new(false),
            batch_route_gen: RwSignal::new(0),
            batch_status: RwSignal::new(None),
            batch_abort: StoredValue::new_local(None),
            normal_snapshot: StoredValue::new_local(None),
            include_gpx_turns: RwSignal::new(false),
            gpx_dragging: RwSignal::new(false),
            poi_categories: RwSignal::new(vec![
                PoiCategory::Bike,
                PoiCategory::Water,
                PoiCategory::FoodShop,
                PoiCategory::Lodging,
            ]),
            poi_corridor_m: RwSignal::new(500),
            pois: RwSignal::new_local(Rc::from([])),
            pinned_pois: RwSignal::new(Vec::new()),
            poi_loading: RwSignal::new(false),
            poi_error: RwSignal::new(None),
            poi_status: RwSignal::new(None),
            poi_seq: RwSignal::new(0),
            poi_search: RwSignal::new(None),
            poi_found: RwSignal::new_local(None),
            departure_utc_secs: RwSignal::new(default_dep),
            tz_offset_east_min: RwSignal::new(default_tz),
            weather_report: RwSignal::new(None),
            weather_loading: RwSignal::new(false),
            weather_error: RwSignal::new(None),
            weather_seq: RwSignal::new(0),
            weather_route: RwSignal::new(None),
            squadrats_prefs: RwSignal::new(load_squadrats_prefs()),
            squadrats_popover_open: RwSignal::new(false),
            squadrats_dataset: RwSignal::new(None),
            squadrats_route_impact: RwSignal::new(None),
            squadrats_loading: RwSignal::new(false),
            squadrats_error: RwSignal::new(None),
            squadrats_status: RwSignal::new(None),
            squadrats_seq: RwSignal::new(0),
        }
    }

    pub fn open_ride_panel(&self, tab: SidebarTab) {
        self.ride_tab.set(Some(tab));
        self.sidebar_open.set(true);
    }

    pub fn open_offline_panel(&self) {
        self.ride_tab.set(None);
        self.sidebar_tab.set(SidebarTab::Data);
        self.sidebar_open.set(true);
    }

    /// On narrow screens the planner covers the map instead of sitting beside it.
    pub fn reveal_map(&self) {
        if self.ride_tab.get_untracked().is_some()
            || web_sys::window()
                .and_then(|win| win.inner_width().ok()?.as_f64())
                .is_some_and(|px| px <= 768.0)
        {
            self.sidebar_open.set(false);
        }
    }

    pub fn active_profile_name(&self) -> String {
        self.custom_profile_id
            .get()
            .unwrap_or_else(|| self.selected_profile.get())
    }

    fn current_snapshot(&self) -> HistorySnapshot {
        HistorySnapshot {
            waypoints: self.waypoints.get_untracked(),
            nogos: self.nogos.get_untracked(),
            nogo_polygons: self.nogo_polygons.get_untracked(),
        }
    }

    fn apply_history(
        &self,
        from: RwSignal<Vec<HistorySnapshot>>,
        to: RwSignal<Vec<HistorySnapshot>>,
    ) {
        let mut popped = None;
        from.update(|stack| popped = stack.pop());
        if let Some(target) = popped {
            let current = self.current_snapshot();
            to.update(|stack| {
                stack.push(current);
                if stack.len() > MAX_HISTORY {
                    stack.remove(0);
                }
            });
            self.waypoints.set(target.waypoints);
            self.nogos.set(target.nogos);
            self.nogo_polygons.set(target.nogo_polygons);
        }
    }

    /// Saves the current waypoints & nogos onto the undo stack before a mutation.
    pub fn push_history(&self) {
        let snap = self.current_snapshot();
        self.undo_stack.update(|stack| {
            if stack.last() == Some(&snap) {
                return;
            }
            stack.push(snap);
            if stack.len() > MAX_HISTORY {
                stack.remove(0);
            }
        });
        self.redo_stack.update(|stack| stack.clear());
    }

    pub fn undo(&self) {
        self.apply_history(self.undo_stack, self.redo_stack);
    }

    pub fn redo(&self) {
        self.apply_history(self.redo_stack, self.undo_stack);
    }

    /// A double click only zooms, so the stops its clicks added go again, unless the plan changed.
    pub fn take_back_clicks(&self, count: usize) {
        for plan in self.clicked_plans.get_value().iter().take(count) {
            if *plan == self.waypoints.get_untracked() {
                self.undo();
                self.redo_stack.update(|steps| drop(steps.pop()));
            }
        }
    }

    pub fn cached_route(&self, url: &str, now_ms: u64) -> Option<Arc<ComputedRoute>> {
        self.route_cache
            .try_with_value(|cache| cache.borrow_mut().get(url, now_ms))
            .flatten()
    }

    pub fn cache_route(&self, url: String, route: Arc<ComputedRoute>, now_ms: u64) {
        let _ = self
            .route_cache
            .try_with_value(|cache| cache.borrow_mut().insert(url, route, now_ms));
    }

    /// Clears all cached server routes, e.g. after a profile upload changed what a URL means.
    pub fn clear_route_cache(&self) {
        let _ = self
            .route_cache
            .try_with_value(|cache| cache.borrow_mut().clear());
    }

    pub fn start_area(&self) {
        self.roundtrip_open.set(false);
        // On a phone it would cover the guidance.
        self.roundtrip_note.set(None);
        self.draw_mode.set(DrawMode::NogoPolygon);
    }

    pub fn drawing_area(&self) -> bool {
        self.draw_mode.get_untracked() == DrawMode::NogoPolygon
    }

    /// Adds a corner to the drawn area. Tapping the first corner again finishes the area.
    pub fn add_area_corner(&self, lon: f64, lat: f64) {
        let first = self.draft_polygon.with_untracked(|corners| {
            (corners.len() >= MIN_AREA_CORNERS).then(|| corners[0])
        });
        let zoom = self.map_view.get_untracked().map(|(zoom, _, _)| zoom);
        if let (Some(first), Some(zoom)) = (first, zoom)
            && screen_distance_px(first, (lon, lat), zoom) <= 14.0
        {
            self.finish_area();
        } else {
            self.draft_polygon.update(|corners| corners.push((lon, lat)));
        }
    }

    pub fn undo_area_corner(&self) {
        self.draft_polygon.update(|corners| {
            corners.pop();
        });
    }

    pub fn finish_area(&self) {
        let points = self.draft_polygon.get_untracked();
        if points.len() < MIN_AREA_CORNERS {
            return;
        }
        self.push_history();
        self.nogo_polygons
            .update(|areas| areas.push(NogoPolygon { points }));
        self.draft_polygon.set(Vec::new());
        self.draw_mode.set(DrawMode::Waypoint);
    }

    /// Aborts any in-flight single-leg HTTP route request and invalidates pending responses.
    pub fn cancel_active_route(&self) -> u64 {
        let _ = self.route_abort.try_update_value(|prev| {
            if let Some(ctrl) = prev.take() {
                ctrl.abort();
            }
        });
        self.clear_route_preview();
        let next = self.route_request_seq.get_untracked() + 1;
        self.route_request_seq.set(next);
        next
    }

    /// True while a round trip runs or after it failed, until another route is calculated.
    pub fn roundtrip_pending(&self) -> bool {
        self.roundtrip_request.get_value().0 == self.route_request_seq.get_untracked()
    }

    /// Whether the current error offers "Retry".
    pub fn can_retry_route(&self) -> bool {
        self.error.read_untracked().as_deref().is_some_and(is_retryable_error)
            && self.route.read_untracked().is_none()
            && self.waypoints.read_untracked().len() >= 2
    }

    pub fn retry_route(&self) {
        self.error.set(None);
        self.route_retry.notify();
    }

    pub fn clear_route_preview(&self) {
        if self.route_preview.read_untracked().is_some() {
            self.route_preview.set(None);
        }
    }

    /// Cancels any in-flight batch free-leg routing job.
    pub fn cancel_batch_routing(&self) {
        self.batch_route_gen.update(|g| *g += 1);
        self.batch_routing_legs.set(false);
        self.batch_status.set(None);
        let _ = self.batch_abort.try_update_value(|prev| {
            if let Some(ctrl) = prev.take() {
                ctrl.abort();
            }
        });
    }

    /// Removes intermediate via-points while preserving start and end anchors.
    pub fn clear_intermediate_vias(&self) {
        self.waypoints.update(|v| {
            if v.len() > 2 {
                let end = v.pop().unwrap();
                v.truncate(1);
                v.push(end);
            }
        });
    }

    /// Appends a parsed GPX track as a new mandatory parcours segment with a distinct color.
    pub fn add_parcours_segment(&self, parsed: ParsedGpxTrack) -> u64 {
        let id = self.next_parcours_id.get_untracked();
        self.next_parcours_id.set(id + 1);
        let color = parcours_color_for_index((id as usize).saturating_sub(1));
        let points: Arc<[crate::parcours::GpxTrackPoint]> = Arc::from(parsed.points);
        let seg = ParcoursSegment {
            id,
            name: parsed.name,
            points,
            distance_m: parsed.distance_m,
            ascent_m: parsed.ascent_m,
            descent_m: parsed.descent_m,
            color,
            visible: true,
        };
        self.parcours_segments.update(|list| list.push(seg));
        id
    }

    /// Snapshots the currently active free leg's editor parameters back into `free_legs`.
    pub fn snapshot_active_leg(&self) {
        let Some(key) = self.active_leg.get_untracked() else {
            return;
        };
        let wpts = self.waypoints.get_untracked();
        let profile = self.selected_profile.get_untracked();
        let custom_profile_id = self.custom_profile_id.get_untracked();
        let param_overrides = self.param_overrides.get_untracked();
        let alternative_idx = self.alternative_idx.get_untracked();
        // Until the pending response lands, `self.route` still shows earlier inputs.
        let loading = self.loading.get_untracked();
        let route = self.route.get_untracked();
        let err = self.error.get_untracked();

        self.free_legs.update(|legs| {
            let entry = legs.entry(key).or_insert_with(|| {
                SavedFreeLeg::new(
                    profile.clone(),
                    custom_profile_id.clone(),
                    param_overrides.clone(),
                )
            });
            entry.update_from_editor(
                &wpts,
                profile,
                custom_profile_id,
                param_overrides,
                alternative_idx,
            );
            if !loading && let Some(route) = route {
                entry.set_route(route);
                return;
            }
            if entry.route_outdated {
                entry.clear_route();
            }
            if !loading && err.is_some() {
                entry.error = err;
            }
        });
    }

    /// Returns `(from_seg_end, to_seg_start)` for a consecutive parcours pair.
    pub fn leg_anchor_coords(&self, key: FreeLegKey) -> Option<((f64, f64), (f64, f64))> {
        self.parcours_segments.with_untracked(|segs| {
            let pair = segs.windows(2).find(|w| (w[0].id, w[1].id) == key)?;
            Some((pair[0].end_coord()?, pair[1].start_coord()?))
        })
    }

    /// Activates a free leg between two consecutive mandatory parcours segments for live editing.
    /// Returns the leg's anchor endpoints if the leg exists and was activated.
    pub fn select_free_leg(&self, key: FreeLegKey) -> Option<((f64, f64), (f64, f64))> {
        if self.active_leg.get_untracked() == Some(key) {
            return self.leg_anchor_coords(key);
        }
        let (start, end) = self.leg_anchor_coords(key)?;

        // Cancel any running batch route operation and persist the outgoing active leg
        self.cancel_batch_routing();
        if self.active_leg.get_untracked().is_none() {
            // A route still being computed is recalculated on return instead of
            // restoring the outdated geometry it was about to replace.
            let settled = !self.loading.get_untracked();
            let snap = NormalPlannerSnapshot {
                waypoints: self.waypoints.get_untracked(),
                selected_profile: self.selected_profile.get_untracked(),
                custom_profile_id: self.custom_profile_id.get_untracked(),
                param_overrides: self.param_overrides.get_untracked(),
                alternative_idx: self.alternative_idx.get_untracked(),
                engine_backend: self.engine_backend.get_untracked(),
                nogos: self.nogos.get_untracked(),
                nogo_polygons: self.nogo_polygons.get_untracked(),
                route: self.route.get_untracked().filter(|_| settled),
                local_exports: self.local_exports.get_untracked().filter(|_| settled),
            };
            self.normal_snapshot.set_value(Some(snap));
        } else {
            self.snapshot_active_leg();
        }

        let existing = self
            .free_legs
            .with_untracked(|legs| legs.get(&key).cloned());
        let leg = existing.unwrap_or_else(|| {
            SavedFreeLeg::new(
                self.selected_profile.get_untracked(),
                self.custom_profile_id.get_untracked(),
                self.param_overrides.get_untracked(),
            )
        });
        let wpts = leg.build_waypoints(start, end);

        self.free_legs.update(|legs| {
            legs.entry(key).or_insert_with(|| leg.clone());
        });

        self.undo_stack.update(|s| s.clear());
        self.redo_stack.update(|s| s.clear());
        self.roundtrip_open.set(false);
        self.active_leg.set(Some(key));
        self.selected_profile.set(leg.profile);
        self.custom_profile_id.set(leg.custom_profile_id);
        self.param_overrides.set(leg.param_overrides);
        self.alternative_idx.set(leg.alternative_idx);
        self.error.set(None);
        self.local_exports.set(None);
        self.route.set(leg.route);
        self.waypoints.set(wpts);
        Some((start, end))
    }

    /// Exits active free-leg editing while keeping all planned legs persisted and visible on the map.
    pub fn exit_free_leg(&self, save_current: bool) {
        if save_current {
            self.snapshot_active_leg();
        }
        self.cancel_active_route();
        self.active_leg.set(None);
        self.undo_stack.update(|s| s.clear());
        self.redo_stack.update(|s| s.clear());
        if let Some(snap) = self.normal_snapshot.try_update_value(Option::take).flatten() {
            let reuse_route = snap.route.is_some()
                && self.engine_backend.get_untracked() == snap.engine_backend
                && self.nogos.get_untracked() == snap.nogos
                && self.nogo_polygons.get_untracked() == snap.nogo_polygons;
            self.selected_profile.set(snap.selected_profile);
            self.custom_profile_id.set(snap.custom_profile_id);
            self.param_overrides.set(snap.param_overrides);
            self.alternative_idx.set(snap.alternative_idx);
            if reuse_route {
                self.local_exports.set(snap.local_exports);
                self.skip_next_route_calc.set(true);
                self.waypoints.set(snap.waypoints);
                self.route.set(snap.route);
            } else {
                self.local_exports.set(None);
                self.skip_next_route_calc.set(false);
                self.waypoints.set(snap.waypoints);
                self.route.set(None);
            }
            self.error.set(None);
        } else {
            self.waypoints.set(Vec::new());
            self.route.set(None);
            self.local_exports.set(None);
            self.error.set(None);
        }
        self.loading.set(false);
    }

    /// Resets a free leg's saved route and via-points back to unplanned state.
    pub fn reset_free_leg(&self, key: FreeLegKey) {
        // A running batch job would otherwise write the old via-points back.
        self.cancel_batch_routing();
        self.snapshot_active_leg();
        if self.active_leg.get_untracked() == Some(key) {
            self.exit_free_leg(false);
        }
        let number = self.parcours_segments.with_untracked(|segs| {
            segs.windows(2).position(|w| (w[0].id, w[1].id) == key)
        });
        self.keep_for_undo(
            format!("Cleared free leg {}", number.map_or(1, |idx| idx + 1)),
            Vec::new(),
            |leg_key| leg_key == key,
        );
    }

    /// Moves the matching legs out of the plan and remembers them together with `segments`.
    fn keep_for_undo(
        &self,
        what: String,
        segments: Vec<(usize, ParcoursSegment)>,
        is_removed: impl Fn(FreeLegKey) -> bool,
    ) {
        let mut removed = HashMap::new();
        self.free_legs.update(|legs| {
            let (gone, kept) = std::mem::take(legs)
                .into_iter()
                .partition(|&(key, _)| is_removed(key));
            removed = gone;
            *legs = kept;
        });
        self.removed_parcours.update(|stack| {
            stack.push(RemovedParcours { what, segments, legs: removed });
        });
    }

    /// Puts back what the last removal took away. Segments and legs added since then stay,
    /// but a leg that was planned again is replaced by the removed one.
    pub fn undo_parcours_removal(&self) {
        let Some(last) = self.removed_parcours.try_update(Vec::pop).flatten() else {
            return;
        };
        self.cancel_batch_routing();
        self.snapshot_active_leg();
        self.parcours_segments.update(|list| {
            for (idx, seg) in last.segments {
                list.insert(idx.min(list.len()), seg);
            }
        });
        // The open leg is replaced by the restored one, or a restored segment now splits it.
        if let Some(active) = self.active_leg.get_untracked()
            && (last.legs.contains_key(&active) || self.leg_anchor_coords(active).is_none())
        {
            self.exit_free_leg(false);
        }
        self.free_legs.update(|legs| legs.extend(last.legs));
    }

    pub fn movable_waypoints(&self) -> std::ops::Range<usize> {
        let len = self.waypoints.read().len();
        let anchors = usize::from(self.active_leg.get().is_some());
        anchors..len.saturating_sub(anchors)
    }

    /// Insert a stop at its final index, keeping Route/Direct at each leg position.
    pub fn move_waypoint(&self, from: usize, to: usize) {
        let movable = untrack(|| self.movable_waypoints());
        if from == to || !movable.contains(&from) || !movable.contains(&to) {
            return;
        }
        self.push_history();
        self.waypoints.update(|points| {
            let span = &mut points[from.min(to)..=from.max(to)];
            let modes: Vec<_> = span.iter().map(|point| point.direct).collect();
            if from < to {
                span.rotate_left(1);
            } else {
                span.rotate_right(1);
            }
            for (point, direct) in span.iter_mut().zip(modes) {
                point.direct = direct;
            }
        });
    }

    /// Remembers the place name of a stop. Reordering, undo and race legs find it by position.
    pub fn name_stop(&self, lon: f64, lat: f64, name: String) {
        self.stop_names.update(|names| names.insert(lon, lat, name));
    }

    /// Inserts a waypoint cleanly: appends in normal planner mode, or inserts as a via-point
    /// right before the locked end anchor when editing a free leg.
    pub fn add_waypoint_point(&self, lon: f64, lat: f64) {
        self.push_history();
        let locked = self.active_leg.get_untracked().is_some();
        self.waypoints.update(|v| {
            if locked && v.len() >= 2 {
                let pos = v.len() - 1;
                v.insert(pos, WaypointPt::new(lon, lat));
            } else {
                v.push(WaypointPt::new(lon, lat));
            }
        });
    }

    // Invalidate pending responses as well as visible data. Pins are user
    // selections and deliberately survive a new search or a route edit.
    pub fn clear_pois(&self) {
        self.poi_seq.update(|seq| *seq += 1);
        self.poi_loading.set(false);
        self.poi_search.set(None);
        self.poi_found.set(None);
        self.pois.set(Rc::from([]));
        self.poi_status.set(None);
        self.poi_error.set(None);
    }

    /// Shows the found places with their distances for the current route.
    pub fn show_found_places(&self) {
        let shown = self.poi_found.with_untracked(|found| {
            let found = found.as_ref()?;
            Some(self.route.with_untracked(|route| {
                let route = route.as_deref();
                let pois = found.for_route(route);
                // Nothing on the old route says nothing about the new one.
                let unknown = found.pois.is_empty()
                    && route.is_some_and(|route| found.search.scope.misses_parts_of(route));
                ((!unknown).then(|| found.status(pois.len())), pois)
            }))
        });
        let (status, pois) = shown.unwrap_or_else(|| (None, Rc::from([])));
        if !self.poi_loading.get_untracked() {
            self.poi_status.set(status);
        }
        if !self.pois.with_untracked(|old| Rc::ptr_eq(old, &pois)) {
            self.pois.set(pois);
        }
    }

    /// The search behind the shown places, or the last one if none has finished, when it followed
    /// a route that is not the current one any more.
    pub fn outdated_poi_search(&self) -> Option<PoiSearch> {
        let route = self.route.get()?;
        self.poi_found
            .get()
            .map(|found| found.search)
            .or_else(|| self.poi_search.get())
            .filter(|search| search.scope.misses_parts_of(&route))
    }

    /// False while the forecast belongs to another path or to other arrival times.
    pub fn weather_is_current(&self) -> bool {
        self.route.with(|route| {
            self.weather_route.with(|old| {
                route.as_ref().zip(old.as_ref()).is_some_and(|(new, old)| {
                    new.total_time_s == old.total_time_s && same_path(new, old)
                })
            })
        })
    }

    /// Keeps places and forecast usable after the route changed. Never asks a public service.
    pub fn fit_enrichment_to_route(&self) {
        let route = self.route.get_untracked();
        let route = route.as_deref();
        // A failed calculation is not a removed route. Undo brings the last one back.
        let failed = route.is_none() && self.error.with_untracked(Option::is_some);

        self.weather_seq.update(|seq| *seq += 1);
        self.weather_loading.set(false);
        self.weather_error.set(None);
        let keep_weather = failed
            || self.weather_route.with_untracked(|old| {
                old.as_deref().zip(route).is_some_and(|(old, new)| route_areas_touch(old, new))
            });
        if !keep_weather {
            self.clear_weather();
        }

        self.poi_error.set(None);
        let obsolete = |search: &PoiSearch| search.scope.is_obsolete_for(route);
        let outdated = self.poi_search.with_untracked(|search| {
            search.as_ref().is_some_and(|search| {
                obsolete(search) || route.is_some_and(|route| search.scope.misses_parts_of(route))
            })
        });
        if outdated && self.poi_loading.get_untracked() {
            self.poi_seq.update(|seq| *seq += 1);
            self.poi_loading.set(false);
            self.poi_status.set(None);
        }
        if failed {
            return;
        }
        self.poi_search
            .maybe_update(|search| search.take_if(|search| obsolete(search)).is_some());
        self.poi_found
            .maybe_update(|found| found.take_if(|found| obsolete(&found.search)).is_some());
        self.show_found_places();
    }

    pub fn clear_weather(&self) {
        self.weather_seq.update(|seq| *seq += 1);
        self.weather_loading.set(false);
        self.weather_report.set(None);
        self.weather_route.set(None);
        self.weather_error.set(None);
    }

    /// Inserts a stop into the closest leg of the route, or of the lines between the stops while
    /// there is no route. Appends when fewer than two waypoints exist.
    pub fn insert_via_point_smart(&self, lon: f64, lat: f64) {
        let insert_at = self.waypoints.with_untracked(|wpts| {
            self.route.with_untracked(|route| {
                let points = route.as_ref().map_or(&[][..], |r| &r.points);
                find_via_insert_index(wpts, points, lon, lat)
            })
        });
        self.push_history();
        self.waypoints
            .update(|v| v.insert(insert_at, WaypointPt::new(lon, lat)));
    }

    /// Toggles an OSM POI category in the active selection.
    pub fn toggle_poi_category(&self, cat: PoiCategory) {
        self.poi_categories.update(|list| {
            if let Some(pos) = list.iter().position(|&c| c == cat) {
                list.remove(pos);
            } else {
                list.push(cat);
            }
        });
    }

    /// Toggles pinning a POI (by OSM id) for GPX/GeoJSON/KML export and persistent map display.
    pub fn toggle_pin_poi_by_id(&self, id: &str) {
        let already_pinned = self
            .pinned_pois
            .with_untracked(|list| list.iter().any(|p| p.id == id));
        if already_pinned {
            self.pinned_pois.update(|list| list.retain(|p| p.id != id));
            return;
        }
        let pin = self
            .pois
            .with_untracked(|list| list.iter().find(|p| p.id == id).map(PinnedPoi::from_osm));
        if let Some(pin) = pin {
            self.pinned_pois.update(|list| list.push(pin));
        }
    }

    /// Removes a pinned POI by id.
    pub fn unpin_poi(&self, id: &str) {
        self.pinned_pois.update(|list| list.retain(|p| p.id != id));
    }

    /// Toggles visibility of the parcours segment at `idx`.
    pub fn toggle_parcours_visibility(&self, idx: usize) {
        self.parcours_segments.update(|list| {
            if let Some(seg) = list.get_mut(idx) {
                seg.visible = !seg.visible;
            }
        });
    }

    /// Moves parcours segment at `idx` by `delta` (`-1` up, `+1` down).
    pub fn move_parcours_segment(&self, idx: usize, delta: isize) {
        let len = self.parcours_segments.read_untracked().len();
        let target = idx as isize + delta;
        if idx >= len || target < 0 || (target as usize) >= len {
            return;
        }
        self.cancel_batch_routing();
        self.snapshot_active_leg();

        self.parcours_segments.update(|list| {
            list.swap(idx, target as usize);
        });

        if let Some(active) = self.active_leg.get_untracked()
            && self.leg_anchor_coords(active).is_none()
        {
            self.exit_free_leg(false);
        }
    }

    /// Reverses the direction of the parcours segment at `idx` and refreshes any affected legs.
    pub fn reverse_parcours_segment(&self, idx: usize) {
        self.cancel_batch_routing();

        let mut seg_id = None;
        self.parcours_segments.update(|list| {
            if let Some(seg) = list.get_mut(idx) {
                seg.reverse_direction();
                seg_id = Some(seg.id);
            }
        });
        let Some(id) = seg_id else {
            return;
        };

        // Invalidate cached routes for legs adjacent to the reversed segment
        let invalidate = |legs: &mut HashMap<FreeLegKey, SavedFreeLeg>| {
            for (&(from_id, to_id), leg) in legs.iter_mut() {
                if from_id == id || to_id == id {
                    leg.clear_route();
                    leg.error = None;
                }
            }
        };
        self.free_legs.update(invalidate);
        self.removed_parcours
            .update(|stack| stack.iter_mut().for_each(|removed| invalidate(&mut removed.legs)));

        // If the currently active leg touches this segment, update its anchor coordinates immediately
        if let Some(active @ (from_id, to_id)) = self.active_leg.get_untracked()
            && (from_id == id || to_id == id)
            && let Some((start, end)) = self.leg_anchor_coords(active)
        {
            self.waypoints.update(|wpts| {
                if wpts.len() >= 2 {
                    wpts[0].lon = start.0;
                    wpts[0].lat = start.1;
                    let last = wpts.len() - 1;
                    wpts[last].lon = end.0;
                    wpts[last].lat = end.1;
                }
            });
        }
    }

    /// Removes the parcours segment at `idx` and cleans up legs referencing it.
    pub fn remove_parcours_segment(&self, idx: usize) {
        self.cancel_batch_routing();
        self.snapshot_active_leg();

        let mut removed = None;
        self.parcours_segments.update(|list| {
            if idx < list.len() {
                removed = Some(list.remove(idx));
            }
        });
        let Some(seg) = removed else {
            return;
        };
        let id = seg.id;

        if let Some((from_id, to_id)) = self.active_leg.get_untracked()
            && (from_id == id || to_id == id)
        {
            self.exit_free_leg(false);
        }

        self.keep_for_undo(
            format!("Removed {}", seg.name),
            vec![(idx, seg)],
            |(from_id, to_id)| from_id == id || to_id == id,
        );
    }

    /// Clears all imported parcours segments and planned free legs.
    pub fn clear_parcours(&self) {
        self.cancel_batch_routing();
        self.snapshot_active_leg();
        if self.active_leg.get_untracked().is_some() {
            self.exit_free_leg(false);
        }
        let mut segments = Vec::new();
        self.parcours_segments.update(|list| segments = std::mem::take(list));
        let what = match segments.as_slice() {
            [seg] => format!("Removed {}", seg.name),
            _ => "Cleared race plan".to_owned(),
        };
        self.keep_for_undo(what, segments.into_iter().enumerate().collect(), |_| true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parcours::GpxTrackPoint;
    use leptos::reactive::owner::Owner;

    fn mk_parsed(name: &str, pts: &[(f64, f64)]) -> ParsedGpxTrack {
        ParsedGpxTrack {
            name: name.to_owned(),
            points: pts
                .iter()
                .map(|&(lon, lat)| GpxTrackPoint {
                    lon,
                    lat,
                    ele: Some(100.0),
                })
                .collect(),
            distance_m: 1000,
            ascent_m: 50,
            descent_m: 10,
        }
    }

    #[test]
    fn drawing_an_area_undoes_corners_and_closes_at_the_first_one() {
        Owner::new().with(|| {
            let state = UiState::new();
            state.map_view.set(Some((13, 50.0, 8.0)));
            state.start_area();
            state.undo_area_corner(); // nothing to undo yet
            for corner in [(8.0, 50.0), (8.02, 50.0), (8.5, 50.5)] {
                state.add_area_corner(corner.0, corner.1);
            }
            state.undo_area_corner();
            state.finish_area(); // two corners are not enough
            assert!(state.drawing_area());
            assert_eq!(state.draft_polygon.get_untracked().len(), 2);

            state.add_area_corner(8.02, 50.02);
            state.add_area_corner(8.0, 50.02); // about 180 px away from the first corner
            assert_eq!(state.draft_polygon.get_untracked().len(), 4);
            state.add_area_corner(8.001, 50.0005); // about 7 px away
            assert!(!state.drawing_area());
            assert!(state.draft_polygon.get_untracked().is_empty());
            assert_eq!(state.nogo_polygons.get_untracked()[0].points.len(), 4);

            state.undo();
            assert!(state.nogo_polygons.get_untracked().is_empty());
        });
    }

    #[test]
    fn undo_redo_history_round_trip_dedup_branch_and_cap() {
        let owner = Owner::new();
        owner.with(|| {
            let state = UiState::new();

            // Active profile prefers custom_profile_id over selected_profile
            assert_eq!(state.active_profile_name(), "tretvieh");
            state.custom_profile_id.set(Some("custom_42".to_owned()));
            assert_eq!(state.active_profile_name(), "custom_42");
            state.custom_profile_id.set(None);
            state.selected_profile.set("fastbike".to_owned());
            assert_eq!(state.active_profile_name(), "fastbike");

            // Push duplicate snapshots -> deduplicated
            state.push_history();
            state.push_history();
            assert_eq!(state.undo_stack.get_untracked().len(), 1);

            // Mutate waypoints + nogos + polygons
            state.waypoints.set(vec![WaypointPt::new(8.68, 50.11)]);
            state.push_history();
            state.waypoints.set(vec![
                WaypointPt::new(8.68, 50.11),
                WaypointPt::new(8.65, 50.12),
            ]);
            state.nogos.set(vec![NogoCircle {
                lon: 8.66,
                lat: 50.11,
                radius: 100.0,
            }]);
            assert_eq!(state.undo_stack.get_untracked().len(), 2);

            // Undo restores previous state and populates redo
            state.undo();
            assert_eq!(state.waypoints.get_untracked().len(), 1);
            assert!(state.nogos.get_untracked().is_empty());
            assert_eq!(state.redo_stack.get_untracked().len(), 1);

            // Redo restores the 2-waypoint + nogo state
            state.redo();
            assert_eq!(state.waypoints.get_untracked().len(), 2);
            assert_eq!(state.nogos.get_untracked().len(), 1);
            assert!(state.redo_stack.get_untracked().is_empty());

            // Undo then push_history clears redo branch
            state.undo();
            assert_eq!(state.redo_stack.get_untracked().len(), 1);
            state.waypoints.set(vec![WaypointPt::new(9.0, 49.0)]);
            state.push_history();
            assert!(state.redo_stack.get_untracked().is_empty());

            // Cap at MAX_HISTORY (50)
            for i in 0..70 {
                state
                    .waypoints
                    .set(vec![WaypointPt::new(8.0 + f64::from(i) * 0.01, 50.0)]);
                state.push_history();
            }
            assert_eq!(state.undo_stack.get_untracked().len(), MAX_HISTORY);
        });
    }

    #[test]
    fn moving_waypoints_keeps_leg_modes_and_records_only_valid_moves() {
        Owner::new().with(|| {
            let state = UiState::new();
            let mut start = WaypointPt::new(8.1, 50.1);
            start.direct = true;
            let via = WaypointPt::new(8.2, 50.2);
            let end = WaypointPt::new(8.3, 50.3);
            let original = vec![start, via, end];
            state.waypoints.set(original.clone());

            state.move_waypoint(0, 0);
            state.move_waypoint(2, 3);
            state.move_waypoint(3, 0);
            assert!(state.undo_stack.read_untracked().is_empty());

            state.move_waypoint(0, 2);
            let moved = state.waypoints.get_untracked();
            assert_eq!((moved[0].lon, moved[0].lat), (8.2, 50.2));
            assert!(moved[0].direct);
            assert_eq!(moved[1], original[2]);
            assert_eq!((moved[2].lon, moved[2].lat), (8.1, 50.1));
            assert!(!moved[2].direct);
            state.undo();
            assert_eq!(state.waypoints.get_untracked(), original);
            state.redo();
            assert_eq!(state.waypoints.get_untracked(), moved);
            state.move_waypoint(2, 0);
            assert_eq!(state.waypoints.get_untracked(), original);
        });
    }

    #[test]
    fn parcours_free_leg_lifecycle_anchors_via_insert_and_reorder() {
        let owner = Owner::new();
        owner.with(|| {
            let state = UiState::new();
            let id1 = state.add_parcours_segment(mk_parsed(
                "Start",
                &[(16.37, 48.20), (16.30, 48.18)],
            ));
            let id2 = state.add_parcours_segment(mk_parsed(
                "Peak 1",
                &[(10.45, 46.52), (10.50, 46.55)],
            ));
            let id3 = state.add_parcours_segment(mk_parsed(
                "Finish",
                &[(7.26, 43.70), (7.27, 43.69)],
            ));

            // Select Leg 1 (id1.end -> id2.start)
            assert!(state.select_free_leg((id1, id2)).is_some());
            assert_eq!(state.active_leg.get_untracked(), Some((id1, id2)));
            let wpts = state.waypoints.get_untracked();
            assert_eq!(wpts.len(), 2);
            assert_eq!((wpts[0].lon, wpts[0].lat), (16.30, 48.18));
            assert_eq!((wpts[1].lon, wpts[1].lat), (10.45, 46.52));

            // Adding a waypoint while editing a free leg inserts it as a via-point before the end anchor
            state.add_waypoint_point(13.0, 47.2);
            let wpts = state.waypoints.get_untracked();
            assert_eq!(wpts.len(), 3);
            assert_eq!((wpts[1].lon, wpts[1].lat), (13.0, 47.2));
            assert_eq!((wpts[2].lon, wpts[2].lat), (10.45, 46.52));

            // Only via-points can trade places, never the anchors.
            state.add_waypoint_point(12.0, 47.0);
            let anchored = state.waypoints.get_untracked();
            state.move_waypoint(1, 0);
            state.move_waypoint(2, 3);
            state.move_waypoint(0, 2);
            state.move_waypoint(3, 1);
            assert_eq!(state.waypoints.get_untracked(), anchored);
            state.move_waypoint(1, 2);

            // Switch to Leg 2 -> Leg 1 via-points are persisted in the new order.
            assert!(state.select_free_leg((id2, id3)).is_some());
            assert_eq!(state.active_leg.get_untracked(), Some((id2, id3)));
            let saved_leg1 = state.free_legs.get_untracked().get(&(id1, id2)).cloned().unwrap();
            assert_eq!(saved_leg1.via_waypoints.len(), 2);
            assert_eq!(saved_leg1.via_waypoints[0].lon, 12.0);
            assert_eq!(saved_leg1.via_waypoints[1].lon, 13.0);

            // Reversing segment 2 updates active Leg 2 start anchor from (10.50, 46.55) to (10.45, 46.52)
            state.reverse_parcours_segment(1);
            let wpts_after_rev = state.waypoints.get_untracked();
            assert_eq!((wpts_after_rev[0].lon, wpts_after_rev[0].lat), (10.45, 46.52));

            // Moving segment 2 up breaks adjacency of (id2, id3) -> exits active leg cleanly
            state.move_parcours_segment(1, -1);
            assert_eq!(state.active_leg.get_untracked(), None);
            assert!(state.waypoints.get_untracked().is_empty());

            // Deleting a segment cleans up legs referencing it
            state.remove_parcours_segment(0);
            assert_eq!(state.parcours_segments.get_untracked().len(), 2);
        });
    }

    #[test]
    fn enrichment_state_toggles_categories_pins_pois_and_inserts_via_points() {
        let owner = Owner::new();
        owner.with(|| {
            let state = UiState::new();

            // Category toggle adds and removes cleanly
            assert!(state.poi_categories.get_untracked().contains(&PoiCategory::Bike));
            state.toggle_poi_category(PoiCategory::Bike);
            assert!(!state.poi_categories.get_untracked().contains(&PoiCategory::Bike));
            state.toggle_poi_category(PoiCategory::Cafe);
            assert!(state.poi_categories.get_untracked().contains(&PoiCategory::Cafe));

            // Pinning & unpinning a discovered POI
            state.pois.set(Rc::from([OsmPoi {
                id: "node/42".into(),
                category: PoiCategory::Bike,
                name: "Cycle Lab".into(),
                lat: 50.11,
                lon: 8.68,
                detail: Some("bicycle".into()),
                opening_hours: None,
                website: None,
                phone: None,
                osm_url: "https://www.openstreetmap.org/node/42".into(),
                route_dist_m: Some(1500.0),
                off_route_m: Some(40.0),
            }]));
            state.toggle_pin_poi_by_id("node/42");
            assert_eq!(state.pinned_pois.get_untracked().len(), 1);
            assert_eq!(state.pinned_pois.get_untracked()[0].name, "Cycle Lab");
            state.toggle_pin_poi_by_id("node/42");
            assert!(state.pinned_pois.get_untracked().is_empty());

            // Smart via insertion appends when no route exists yet
            state.insert_via_point_smart(8.68, 50.11);
            assert_eq!(state.waypoints.get_untracked().len(), 1);
        });
    }

    #[test]
    fn route_changes_keep_places_and_forecast_until_they_no_longer_apply() {
        use crate::api::RoutePoint;
        use crate::enrichment::{MapBounds, PoiSearchScope};

        let owner = Owner::new();
        owner.with(|| {
            let state = UiState::new();
            // Straight north for about 11 km.
            let route = |lon: f64| {
                let points = [0.0, 0.05, 0.1].map(|dlat| RoutePoint {
                    lon,
                    lat: 50.0 + dlat,
                    ele: None,
                    cum_dist_m: dlat * 111_320.0,
                    grade_pct: 0.0,
                });
                Arc::new(ComputedRoute {
                    distance_m: 11_132,
                    filtered_ascend_m: 0,
                    total_time_s: 3600,
                    bounds: None,
                    slope_lat_lon: Vec::new(),
                    slope_run_colors: Vec::new(),
                    slope_run_counts: Vec::new(),
                    points: points.into(),
                    climbs: Vec::new(),
                    message_rows: Vec::new(),
                    highway_breakdown: Vec::new(),
                    surface_breakdown: Vec::new(),
                    attribute_spans: Vec::new(),
                    surface_runs: crate::api::ColorRuns::default(),
                    highway_runs: crate::api::ColorRuns::default(),
                })
            };
            let poi = |name: &str, lon: f64, lat: f64| OsmPoi {
                id: name.into(),
                category: PoiCategory::Water,
                name: name.into(),
                lat,
                lon,
                detail: None,
                opening_hours: None,
                website: None,
                phone: None,
                osm_url: String::new(),
                route_dist_m: Some(1.0),
                off_route_m: Some(1.0),
            };
            let search = |scope| PoiSearch { scope, categories: vec![PoiCategory::Water] };
            let find = |scope: PoiSearchScope| {
                state.poi_search.set(Some(search(scope.clone())));
                state.poi_found.set(Some(FoundPlaces {
                    search: search(scope),
                    // 700 m west and 0 m from the second route.
                    pois: Rc::from([poi("west", 8.69, 50.02), poi("east", 8.70, 50.08)]),
                }));
                state.show_found_places();
            };
            let change = |route: Option<Arc<ComputedRoute>>, error: Option<&str>| {
                state.route.set(route);
                state.error.set(error.map(str::to_owned));
                state.fit_enrichment_to_route();
            };
            let shown = || {
                state.pois.with_untracked(|pois| {
                    pois.iter().map(|p| p.name.clone()).collect::<Vec<_>>()
                })
            };
            let status = || state.poi_status.get_untracked().unwrap_or_default();
            let outdated = || state.outdated_poi_search().is_some();
            let (first, second, far) = (route(8.695), route(8.70), route(9.5));
            let corridor = |route: &Arc<ComputedRoute>| PoiSearchScope::Corridor {
                route: Arc::clone(route),
                radius_m: 500,
            };
            let report = RouteWeatherReport {
                checkpoints: Vec::new(),
                min_temp_c: 1.0,
                max_temp_c: 2.0,
                max_precip_prob_pct: 0,
                avg_tailwind_kmh: 9.0,
                avg_wind_speed_kmh: 9.0,
            };
            let forecast = |route: &Arc<ComputedRoute>| {
                state.weather_route.set(Some(Arc::clone(route)));
                state.weather_report.set(Some(report.clone()));
            };

            change(Some(Arc::clone(&first)), None);
            find(corridor(&first));
            forecast(&first);
            assert_eq!(status(), "Found 2 places within 500 m of the route.");
            assert!(!outdated() && state.weather_is_current());

            // Another way nearby: measured again, and nothing beyond 500 m stays in the list.
            change(Some(Arc::clone(&second)), None);
            assert_eq!(shown(), ["east"]);
            assert_eq!(status(), "Still within 500 m of the route: 1 of 2.");
            let km = state.pois.with_untracked(|pois| pois[0].route_dist_m.unwrap());
            assert!((km - 0.08 * 111_320.0).abs() < 1.0);
            assert!(outdated() && !state.weather_is_current());
            assert!(state.weather_report.with_untracked(Option::is_some));

            // A failed calculation removes nothing, and the same path again is no change.
            change(None, Some("no track found"));
            assert_eq!(shown(), ["east"]);
            assert!(!outdated() && !state.weather_is_current());
            change(Some(route(8.695)), None);
            assert_eq!(shown(), ["west", "east"]);
            assert!(!outdated() && state.weather_is_current());

            // Same path, other riding speed: the places still fit, the forecast times do not.
            let mut slower = (*first).clone();
            slower.total_time_s = 7200;
            change(Some(Arc::new(slower)), None);
            assert!(!outdated() && !state.weather_is_current());

            // A search on another route that found nothing new does not mark these places as old.
            change(Some(Arc::clone(&second)), None);
            state.poi_search.set(Some(search(corridor(&second))));
            assert!(outdated());
            change(Some(Arc::clone(&first)), None);
            assert!(!outdated());

            // Nothing found along the old route says nothing about the new one.
            state.poi_found.set(Some(FoundPlaces { search: search(corridor(&first)), pois: Rc::from([]) }));
            change(Some(Arc::clone(&second)), None);
            assert!(status().is_empty() && outdated());
            change(Some(Arc::clone(&first)), None);
            assert_eq!(status(), "No matching places within 500 m of the route.");

            // A running search along the old route is dropped, but can be repeated.
            let seq = state.poi_seq.get_untracked();
            state.clear_pois();
            state.poi_search.set(Some(search(corridor(&first))));
            state.poi_loading.set(true);
            change(Some(Arc::clone(&second)), None);
            assert!(!state.poi_loading.get_untracked() && outdated());
            assert!(state.poi_seq.get_untracked() > seq + 1);

            for next in [None, Some(Arc::clone(&far))] {
                state.route.set(Some(Arc::clone(&first)));
                find(corridor(&first));
                forecast(&first);
                change(next, None);
                assert!(shown().is_empty() && status().is_empty() && !outdated());
                assert!(state.weather_report.with_untracked(Option::is_none));
            }

            // Places of a map area do not depend on the route, only their distances do.
            let bounds = MapBounds { south: 50.0, west: 8.6, north: 50.1, east: 8.8 };
            state.route.set(None);
            find(PoiSearchScope::Viewport { bounds, route: None });
            change(Some(Arc::clone(&second)), None);
            assert_eq!(shown(), ["west", "east"]);
            assert_eq!(status(), "Found 2 places in this map view.");
            assert!(!outdated());
            find(PoiSearchScope::Viewport { bounds, route: Some(Arc::clone(&second)) });
            change(None, None);
            assert_eq!(shown(), ["east", "west"]);
            assert!(state.pois.with_untracked(|pois| pois.iter().all(|p| p.off_route_m.is_none())));
            for old in [Some(second), None] {
                state.route.set(old.clone());
                find(PoiSearchScope::Viewport { bounds, route: old });
                change(Some(Arc::clone(&far)), None);
                assert!(shown().is_empty());
            }
        });
    }

    #[test]
    fn free_leg_enter_and_exit_restores_prior_normal_planner_state() {
        let owner = Owner::new();
        owner.with(|| {
            let state = UiState::new();
            let normal_wpts = vec![WaypointPt::new(8.68, 50.11), WaypointPt::new(8.80, 50.20)];
            let mut normal_overrides = HashMap::new();
            normal_overrides.insert("avoid_main_roads".to_owned(), "2.0".to_owned());
            let normal_route = Arc::new(ComputedRoute {
                distance_m: 15_000,
                filtered_ascend_m: 120,
                total_time_s: 3600,
                bounds: Some((8.68, 50.11, 8.80, 50.20)),
                slope_lat_lon: Vec::new(),
                slope_run_colors: Vec::new(),
                slope_run_counts: Vec::new(),
                points: Vec::new(),
                message_rows: Vec::new(),
                highway_breakdown: Vec::new(),
                surface_breakdown: Vec::new(),
                attribute_spans: Vec::new(),
                surface_runs: crate::api::ColorRuns::default(),
                highway_runs: crate::api::ColorRuns::default(),
                climbs: Vec::new(),
            });

            state.waypoints.set(normal_wpts.clone());
            state.selected_profile.set("gravel".to_owned());
            state.custom_profile_id.set(Some("custom_abc".to_owned()));
            state.param_overrides.set(normal_overrides.clone());
            state.alternative_idx.set(2);
            state.route.set(Some(Arc::clone(&normal_route)));

            let id1 = state.add_parcours_segment(mk_parsed(
                "Start",
                &[(16.37, 48.20), (16.30, 48.18)],
            ));
            let id2 = state.add_parcours_segment(mk_parsed(
                "Peak 1",
                &[(10.45, 46.52), (10.50, 46.55)],
            ));
            let id3 = state.add_parcours_segment(mk_parsed(
                "Finish",
                &[(7.26, 43.70), (7.27, 43.69)],
            ));

            // Enter free leg 1 and mutate profile/overrides/alt/waypoints
            assert!(state.select_free_leg((id1, id2)).is_some());
            state.selected_profile.set("fastbike".to_owned());
            state.custom_profile_id.set(None);
            state.param_overrides.set(HashMap::new());
            state.alternative_idx.set(0);
            state.add_waypoint_point(13.0, 47.2);

            // Switch directly to free leg 2 (must NOT overwrite saved normal snapshot)
            assert!(state.select_free_leg((id2, id3)).is_some());
            state.selected_profile.set("tretvieh".to_owned());
            state.alternative_idx.set(1);

            // Exit free-leg mode -> restores exact pre-free-leg normal state
            state.exit_free_leg(true);
            assert_eq!(state.active_leg.get_untracked(), None);
            assert_eq!(state.waypoints.get_untracked(), normal_wpts);
            assert_eq!(state.selected_profile.get_untracked(), "gravel");
            assert_eq!(state.custom_profile_id.get_untracked().as_deref(), Some("custom_abc"));
            assert_eq!(state.param_overrides.get_untracked(), normal_overrides);
            assert_eq!(state.alternative_idx.get_untracked(), 2);
            assert_eq!(state.route.get_untracked(), Some(normal_route));
            assert!(state.skip_next_route_calc.get_untracked());
        });
    }

    #[test]
    fn exit_free_leg_invalidates_cached_route_when_backend_or_nogos_change() {
        let mk_route = || ComputedRoute {
            distance_m: 15_000,
            filtered_ascend_m: 120,
            total_time_s: 3600,
            bounds: Some((8.68, 50.11, 8.80, 50.20)),
            slope_lat_lon: Vec::new(),
            slope_run_colors: Vec::new(),
            slope_run_counts: Vec::new(),
            points: Vec::new(),
            message_rows: Vec::new(),
            highway_breakdown: Vec::new(),
            surface_breakdown: Vec::new(),
            attribute_spans: Vec::new(),
            surface_runs: crate::api::ColorRuns::default(),
            highway_runs: crate::api::ColorRuns::default(),
            climbs: Vec::new(),
        };

        for mutation in ["backend", "nogos", "polygons"] {
            let owner = Owner::new();
            owner.with(|| {
                let state = UiState::new();
                let normal_wpts = vec![WaypointPt::new(8.68, 50.11), WaypointPt::new(8.80, 50.20)];
                state.waypoints.set(normal_wpts.clone());
                state.selected_profile.set("gravel".to_owned());
                state.engine_backend.set(EngineBackend::Server);
                state.route.set(Some(Arc::new(mk_route())));

                let id1 = state.add_parcours_segment(mk_parsed(
                    "Start",
                    &[(16.37, 48.20), (16.30, 48.18)],
                ));
                let id2 = state.add_parcours_segment(mk_parsed(
                    "Finish",
                    &[(10.45, 46.52), (10.50, 46.55)],
                ));

                assert!(state.select_free_leg((id1, id2)).is_some());
                match mutation {
                    "backend" => state.engine_backend.set(EngineBackend::LocalWasm),
                    "nogos" => state.nogos.set(vec![NogoCircle {
                        lon: 8.74,
                        lat: 50.15,
                        radius: 250.0,
                    }]),
                    "polygons" => state.nogo_polygons.set(vec![NogoPolygon {
                        points: vec![(8.72, 50.14), (8.75, 50.14), (8.74, 50.17)],
                    }]),
                    _ => unreachable!(),
                }

                state.exit_free_leg(true);
                assert_eq!(state.active_leg.get_untracked(), None);
                assert_eq!(state.waypoints.get_untracked(), normal_wpts);
                assert_eq!(state.selected_profile.get_untracked(), "gravel");
                assert_eq!(state.route.get_untracked(), None, "case: {mutation}");
                assert!(state.local_exports.get_untracked().is_none(), "case: {mutation}");
                assert!(
                    !state.skip_next_route_calc.get_untracked(),
                    "case: {mutation}"
                );
            });
        }
    }

    #[test]
    fn switching_legs_while_routing_never_saves_another_routes_geometry() {
        let mk_route = |distance_m| {
            Arc::new(ComputedRoute {
                distance_m,
                filtered_ascend_m: 0,
                total_time_s: 60,
                bounds: None,
                slope_lat_lon: Vec::new(),
                slope_run_colors: Vec::new(),
                slope_run_counts: Vec::new(),
                points: Vec::new(),
                message_rows: Vec::new(),
                highway_breakdown: Vec::new(),
                surface_breakdown: Vec::new(),
                attribute_spans: Vec::new(),
                surface_runs: crate::api::ColorRuns::default(),
                highway_runs: crate::api::ColorRuns::default(),
                climbs: Vec::new(),
            })
        };
        let owner = Owner::new();
        owner.with(|| {
            let state = UiState::new();
            state.waypoints.set(vec![WaypointPt::new(8.68, 50.11), WaypointPt::new(8.80, 50.20)]);
            state.route.set(Some(mk_route(111)));
            let id1 = state.add_parcours_segment(mk_parsed("One", &[(8.0, 50.0), (8.1, 50.0)]));
            let id2 = state.add_parcours_segment(mk_parsed("Two", &[(8.2, 50.0), (8.3, 50.0)]));
            let id3 = state.add_parcours_segment(mk_parsed("Three", &[(8.4, 50.0), (8.5, 50.0)]));
            let (first, second) = ((id1, id2), (id2, id3));
            let saved = |key| {
                state
                    .free_legs
                    .with_untracked(|legs| legs[&key].route.as_ref().map(|r| r.distance_m))
            };
            let shown = || state.route.get_untracked().map(|r| r.distance_m);

            // Entering a leg must not show the main route as if it belonged to the leg.
            assert!(state.select_free_leg(first).is_some());
            assert_eq!(shown(), None);
            state.loading.set(true);
            assert!(state.select_free_leg(second).is_some());
            assert_eq!(saved(first), None);

            // A finished leg keeps its route while selecting it again recalculates it.
            state.loading.set(false);
            state.route.set(Some(mk_route(222)));
            assert!(state.select_free_leg(first).is_some());
            assert_eq!(saved(second), Some(222));
            assert!(state.select_free_leg(second).is_some());
            assert_eq!(shown(), Some(222));
            state.loading.set(true);
            assert!(state.select_free_leg(first).is_some());
            assert_eq!(saved(second), Some(222));

            // Leaving in the middle of an edit drops the route from before the edit.
            state.loading.set(false);
            assert!(state.select_free_leg(second).is_some());
            state.waypoints.update(|w| w.insert(1, WaypointPt::new(8.35, 50.1)));
            state.loading.set(true);
            state.exit_free_leg(true);
            assert_eq!(saved(second), None);
            assert_eq!(shown(), Some(111));
        });
    }

    #[test]
    fn entering_a_leg_while_the_main_route_loads_recalculates_it_on_return() {
        let owner = Owner::new();
        owner.with(|| {
            let state = UiState::new();
            let id1 = state.add_parcours_segment(mk_parsed("One", &[(8.0, 50.0), (8.1, 50.0)]));
            let id2 = state.add_parcours_segment(mk_parsed("Two", &[(8.2, 50.0), (8.3, 50.0)]));
            state.route.set(Some(Arc::new(ComputedRoute {
                distance_m: 111,
                filtered_ascend_m: 0,
                total_time_s: 60,
                bounds: None,
                slope_lat_lon: Vec::new(),
                slope_run_colors: Vec::new(),
                slope_run_counts: Vec::new(),
                points: Vec::new(),
                message_rows: Vec::new(),
                highway_breakdown: Vec::new(),
                surface_breakdown: Vec::new(),
                attribute_spans: Vec::new(),
                surface_runs: crate::api::ColorRuns::default(),
                highway_runs: crate::api::ColorRuns::default(),
                climbs: Vec::new(),
            })));
            state.loading.set(true);
            assert!(state.select_free_leg((id1, id2)).is_some());
            state.exit_free_leg(true);
            assert_eq!(state.route.get_untracked(), None);
            assert!(!state.skip_next_route_calc.get_untracked());
        });
    }

    #[test]
    fn removing_from_the_race_plan_can_be_undone_with_legs_and_routes() {
        let mk_route = |distance_m| {
            Arc::new(ComputedRoute {
                distance_m,
                filtered_ascend_m: 0,
                total_time_s: 60,
                bounds: None,
                slope_lat_lon: Vec::new(),
                slope_run_colors: Vec::new(),
                slope_run_counts: Vec::new(),
                points: Vec::new(),
                message_rows: Vec::new(),
                highway_breakdown: Vec::new(),
                surface_breakdown: Vec::new(),
                attribute_spans: Vec::new(),
                surface_runs: crate::api::ColorRuns::default(),
                highway_runs: crate::api::ColorRuns::default(),
                climbs: Vec::new(),
            })
        };
        Owner::new().with(|| {
            let state = UiState::new();
            let ids: Vec<u64> = ["One", "Two", "Three"]
                .iter()
                .zip([8.0, 8.2, 8.4])
                .map(|(name, lon)| {
                    state.add_parcours_segment(mk_parsed(name, &[(lon, 50.0), (lon + 0.1, 50.0)]))
                })
                .collect();
            let (first, second) = ((ids[0], ids[1]), (ids[1], ids[2]));
            let order = || {
                state
                    .parcours_segments
                    .with_untracked(|segs| segs.iter().map(|s| s.id).collect::<Vec<_>>())
            };
            let saved = |key| {
                state.free_legs.with_untracked(|legs| {
                    legs.get(&key).and_then(|l| l.route.as_ref().map(|r| r.distance_m))
                })
            };
            let what = || state.removed_parcours.with_untracked(|s| s.last().map(|r| r.what.clone()));

            for (key, distance_m) in [(first, 111), (second, 222)] {
                assert!(state.select_free_leg(key).is_some());
                state.route.set(Some(mk_route(distance_m)));
            }

            // Clearing while a leg is open keeps that leg's newest route and via-points.
            state.add_waypoint_point(8.35, 50.1);
            state.route.set(Some(mk_route(223)));
            let batch = state.batch_route_gen.get_untracked();
            let request = state.route_request_seq.get_untracked();
            state.clear_parcours();
            assert!(order().is_empty() && state.free_legs.read_untracked().is_empty());
            assert_eq!(what().as_deref(), Some("Cleared race plan"));
            // Answers to earlier requests no longer count.
            assert_ne!(state.batch_route_gen.get_untracked(), batch);
            assert_ne!(state.route_request_seq.get_untracked(), request);

            // Work done in between survives the undo.
            let added = state.add_parcours_segment(mk_parsed("Four", &[(8.6, 50.0), (8.7, 50.0)]));
            state.undo_parcours_removal();
            assert_eq!(order(), [ids[0], ids[1], ids[2], added]);
            assert_eq!((saved(first), saved(second)), (Some(111), Some(223)));
            assert_eq!(state.free_legs.with_untracked(|l| l[&second].via_waypoints.len()), 1);
            assert_eq!(what(), None);

            // Two removals are undone one after the other, the newest first.
            state.remove_parcours_segment(1);
            state.remove_parcours_segment(0);
            assert_eq!(order(), [ids[2], added]);
            assert_eq!(what().as_deref(), Some("Removed One"));
            state.undo_parcours_removal();
            assert_eq!(what().as_deref(), Some("Removed Two"));
            // The leg planned across the gap is closed and saved when the segment returns.
            assert!(state.select_free_leg((ids[0], ids[2])).is_some());
            state.route.set(Some(mk_route(333)));
            state.undo_parcours_removal();
            assert_eq!(state.active_leg.get_untracked(), None);
            assert_eq!(order(), [ids[0], ids[1], ids[2], added]);
            assert_eq!((saved(first), saved(second)), (Some(111), Some(223)));
            assert_eq!(saved((ids[0], ids[2])), Some(333));

            // A reset leg comes back too, and stops a batch that would overwrite it.
            let batch = state.batch_route_gen.get_untracked();
            state.reset_free_leg(second);
            assert_ne!(state.batch_route_gen.get_untracked(), batch);
            assert_eq!(what().as_deref(), Some("Cleared free leg 2"));
            assert_eq!(saved(second), None);
            assert!(state.select_free_leg(second).is_some());
            state.undo_parcours_removal();
            assert_eq!(state.active_leg.get_untracked(), None);
            assert_eq!(saved(second), Some(223));

            // Reversing a neighbor makes the removed leg's route wrong, but keeps its via-points.
            state.remove_parcours_segment(1);
            state.reverse_parcours_segment(1);
            state.undo_parcours_removal();
            assert_eq!((saved(first), saved(second)), (Some(111), None));
            assert_eq!(state.free_legs.with_untracked(|l| l[&second].via_waypoints.len()), 1);
        });
    }
}
