//! Root Leptos `<App />` with planner navigation, full-bleed Leaflet map,
//! URL hash permalinks, AbortController request cancellation, undo/redo, click-to-insert via-points,
//! drag-and-drop GPX overlay, collapsible planner, and bottom elevation drawer.

use std::sync::Arc;

use leptos::ev;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    ComputedRoute, PermalinkState, ProfileSummary, WaypointPt,
    build_roundtrip_url, build_route_url, fetch_profiles, fetch_roundtrip,
    fetch_route, fetch_segments, format_permalink_hash,
    parse_permalink_hash, preview_overrides,
};
use crate::components::elevation_chart::ElevationChart;
use crate::components::error_message::ErrorMessage;
use crate::components::icons::{
    IconFit, IconGrid, IconLoop, IconMapPin, IconPolygon, IconRedo,
    IconSettings, IconTrash, IconUndo, IconUpload,
};
use crate::components::parcours_panel::{ParcoursUndo, import_gpx_files};
use crate::components::profile_editor::ProfileEditorModal;
use crate::components::search_box::{SearchBox, focus_stop_field, touch_device};
use crate::components::sidebar::{Sidebar, format_distance};
use crate::components::squadrats_panel::SquadratsPopover;
use crate::components::theme_toggle::ThemeToggle;
use crate::last_used;
use crate::map_bridge;
use crate::parcours::{FreeLegKey, RaceTotals, SavedFreeLeg, compute_race_totals};
use crate::round_trip;
use crate::route_cache::{is_cacheable_profile, now_ms as route_cache_now_ms};
use crate::squadrats::{
    analyze_route_impact, import_squadrats_file, is_squadrats_filename, save_prefs as save_squadrats_prefs,
    sync_squadrats_uid,
};
use crate::state::{DrawMode, EngineBackend, SidebarTab, UiState};
use crate::stop_names::{look_up_stop, stop_key};
use crate::wasm_client::{
    LocalExportHandle, LocalRouteArgs, RouteCallOutcome, WasmRouterClient, file_list_to_vec,
    load_rd5_files_into_wasm, sleep_ms,
};
use crate::wasm_engine::{EMBEDDED_PROFILES, offline_fallback_profiles};

// The initial map and a round trip without a start point share the same center.
const DEFAULT_VIEW: (u8, f64, f64) = (13, 50.109, 8.682);
// How long the server may take before a long route also gets a preview. Long enough that
// quick routes and a server that is just starting do not get a second request.
const PREVIEW_DELAY_MS: i32 = 1_000;

fn sample_gpx_waypoints(coords: &[(f64, f64)], max_pts: usize) -> Vec<WaypointPt> {
    if coords.is_empty() {
        return Vec::new();
    }
    if coords.len() <= max_pts {
        return coords
            .iter()
            .map(|&(lon, lat)| WaypointPt::new(lon, lat))
            .collect();
    }
    let steps = max_pts.saturating_sub(1).max(1);
    let mut out = Vec::with_capacity(max_pts);
    for i in 0..max_pts {
        let idx = i * (coords.len() - 1) / steps;
        let (lon, lat) = coords[idx];
        out.push(WaypointPt::new(lon, lat));
    }
    out
}

fn filter_web_profiles(list: Vec<ProfileSummary>) -> Vec<ProfileSummary> {
    EMBEDDED_PROFILES
        .iter()
        .filter_map(|&(wanted, _)| list.iter().find(|p| p.name == wanted).cloned())
        .collect()
}

/// True when the click added a stop.
fn handle_draw_click(state: UiState, lon: f64, lat: f64, on_waypoint: impl FnOnce()) -> bool {
    match state.draw_mode.get_untracked() {
        DrawMode::Waypoint if state.area_just_finished.get_value() => {}
        DrawMode::Waypoint => {
            on_waypoint();
            state.clicked_plans.update_value(|plans| {
                plans.insert(0, state.waypoints.get_untracked());
                plans.truncate(2);
            });
            return true;
        }
        DrawMode::NogoPolygon => {
            state.add_area_corner(lon, lat);
            if !state.drawing_area() {
                ignore_second_click(state);
            }
        }
    }
    false
}

/// Drawing may end with a double click. The second click must not add a stop.
fn ignore_second_click(state: UiState) {
    state.area_just_finished.set_value(true);
    set_timeout(
        move || {
            let _ = state.area_just_finished.try_set_value(false);
        },
        std::time::Duration::from_millis(400),
    );
}

/// Moves the map to a link's view, or around its stops when the link has none.
/// `own_view`: the user returns to a view of their own, so it stays exactly as it was.
fn show_link_on_map(
    view: Option<(u8, f64, f64)>,
    stops: Option<(f64, f64, f64, f64)>,
    own_view: bool,
) {
    if let Some((zoom, lat, lon)) = view {
        map_bridge::set_view(lon, lat, zoom);
        if own_view {
            return;
        }
    }
    if let Some(bounds) = stops {
        map_bridge::fit_linked_stops(bounds, view.is_some());
    }
}

/// Opens a link pasted into a running planner. Undo brings the previous stops back.
fn open_link(state: UiState, link: PermalinkState, own_view: bool) {
    show_link_on_map(link.map_view, link.waypoint_bounds(), own_view);
    if !link.has_plan() {
        return;
    }
    if state.active_leg.get_untracked().is_some() {
        state.exit_free_leg(true);
        // The restored route is replaced right away, so its recalculation must not be skipped.
        state.skip_next_route_calc.set(false);
    }
    state.roundtrip_open.set(false);
    state.push_history();
    if let Some(profile) = link.profile {
        let in_catalog = state.profiles.with_untracked(|list| {
            list.is_empty() || list.iter().any(|p| p.name == profile)
        });
        if in_catalog && !profile.starts_with("custom_") {
            state.custom_profile_id.set(None);
            state.selected_profile.set(profile);
        } else {
            state.custom_profile_id.set(Some(profile));
        }
    }
    state.param_overrides.set(link.profile_overrides);
    state.alternative_idx.set(link.alternative_idx.unwrap_or(0));
    state.nogos.set(link.nogos);
    state.nogo_polygons.set(link.nogo_polygons);
    state.waypoints.set(link.waypoints);
}

/// The browser undoes typing. An empty field shows nothing to undo, so there and on
/// controls without text the shortcut changes the route, as everywhere else on the page.
fn has_own_undo(el: &web_sys::HtmlElement) -> bool {
    match el.dyn_ref::<web_sys::HtmlInputElement>() {
        Some(input) => {
            matches!(input.type_().as_str(), "text" | "search" | "number")
                // A number field reports unfinished text such as "-" as empty.
                && (!input.value().is_empty() || input.validity().bad_input())
        }
        None => el.tag_name() == "TEXTAREA" || el.is_content_editable(),
    }
}

/// Text, links and images can be dragged too. Only files are ours to handle.
fn dragged_files(ev: &web_sys::DragEvent) -> Option<web_sys::DataTransfer> {
    ev.data_transfer()
        .filter(|dt| dt.types().includes(&wasm_bindgen::JsValue::from_str("Files"), 0))
}

#[derive(Clone)]
struct ArcPtrEq(Arc<ComputedRoute>);

impl PartialEq for ArcPtrEq {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, PartialEq)]
struct SavedLegEntryFp {
    key: FreeLegKey,
    route: Option<ArcPtrEq>,
    profile: String,
    start_bits: Option<(u64, u64)>,
    end_bits: Option<(u64, u64)>,
}

#[derive(Clone, PartialEq)]
struct SavedLegsFingerprint {
    active_leg: Option<FreeLegKey>,
    segment_meta: Vec<(u64, String)>,
    entries: Vec<SavedLegEntryFp>,
}

#[derive(Clone, PartialEq, Eq)]
enum ParcoursPillState {
    Empty,
    Single {
        color: &'static str,
        name: String,
        pt_count: usize,
    },
    Multi(RaceTotals),
}

/// Where a route ends, or nothing for a loop. Its length says more than the place.
fn destination(stops: &[WaypointPt]) -> Option<(f64, f64)> {
    let (start, end) = (stops.first()?, stops.last()?);
    (stop_key(start.lon, start.lat) != stop_key(end.lon, end.lat)).then_some((end.lon, end.lat))
}

/// The destination comes first, because a narrow tab shows only about 20 characters.
fn page_title(destination: Option<&str>, distance_m: i32) -> String {
    let length = if distance_m < 1000 {
        format_distance(distance_m)
    } else {
        format!("{:.0} km", f64::from(distance_m) / 1000.0)
    };
    match destination {
        Some(place) => format!("{place}, {length} · BRouter.courses"),
        None => format!("{length} · BRouter.courses"),
    }
}

fn commit_route_arc_result(
    state: UiState,
    active_leg_key: Option<FreeLegKey>,
    res: Result<(Arc<ComputedRoute>, Option<LocalExportHandle>), String>,
) {
    state.loading.set(false);
    state.clear_route_preview();
    match res {
        Ok((route, exports)) => {
            state.error.set(None);
            state.local_exports.set(exports);
            if let Some(key) = active_leg_key {
                let r_clone = Arc::clone(&route);
                state.free_legs.update(|legs| {
                    if let Some(entry) = legs.get_mut(&key) {
                        entry.set_route(r_clone);
                    }
                });
            }
            state.route.set(Some(route));
        }
        Err(err) => {
            state.route.set(None);
            state.local_exports.set(None);
            if let Some(key) = active_leg_key {
                let e_clone = err.clone();
                state.free_legs.update(|legs| {
                    if let Some(entry) = legs.get_mut(&key) {
                        entry.clear_route();
                        entry.error = Some(e_clone);
                    }
                });
            }
            state.error.set(Some(err));
        }
    }
}

fn commit_route_result(
    state: UiState,
    active_leg_key: Option<FreeLegKey>,
    res: Result<(ComputedRoute, Option<LocalExportHandle>), String>,
) {
    commit_route_arc_result(
        state,
        active_leg_key,
        res.map(|(route, exports)| (Arc::new(route), exports)),
    );
}

struct RoundtripResult {
    route: ComputedRoute,
    exports: Option<LocalExportHandle>,
    loop_waypoints: Option<Vec<WaypointPt>>,
}

impl RoundtripResult {
    fn length_km(&self) -> f64 {
        f64::from(self.route.distance_m) / 1000.0
    }
}

fn commit_roundtrip_result(state: UiState, wanted_km: f64, res: Result<RoundtripResult, String>) {
    state.loading.set(false);
    match res {
        Ok(rt) => {
            state.roundtrip_request.set_value((u64::MAX, false));
            state
                .roundtrip_note
                .set(round_trip::length_note(wanted_km, rt.length_km()));
            let route = Arc::new(rt.route);
            let bounds = route.geo_bounds();
            state.error.set(None);
            state.local_exports.set(rt.exports);
            state.route.set(Some(route));
            if let Some(wpts) = rt.loop_waypoints
                && wpts.len() >= 2
            {
                state.push_history();
                state.skip_next_route_calc.set(true);
                state.waypoints.set(wpts);
            }
            if let Some((w, s, e, n)) = bounds {
                map_bridge::fit_geo_bounds(w, s, e, n);
            }
            state.roundtrip_open.set(false);
        }
        Err(e) => state.error.set(Some(e)),
    }
}

#[component]
pub fn App() -> impl IntoView {
    let state = UiState::new();
    let tools_open = RwSignal::new(false);
    let wasm_client = StoredValue::new_local(WasmRouterClient::new());
    wasm_client.with_value(|client| {
        client.set_failure_callback(move |detail| {
            state.wasm_upload_gen.update(|g| *g += 1);
            let message = format!(
                "Offline routing stopped ({detail}). The loaded .rd5 files were removed. Load them again to continue."
            );
            if state.engine_backend.get_untracked() == EngineBackend::LocalWasm {
                // Ignore pending replies and suppress the route triggered by clearing
                // the segment list. The next user action may start a fresh worker.
                state.cancel_active_route();
                state.cancel_batch_routing();
                state.skip_next_route_calc.set(true);
                state.route.set(None);
                state.loading.set(false);
                state.wasm_status.set(None);
                state.error.set(Some(message));
            } else {
                // A background tile upload must not cancel an active server route.
                state.wasm_status.set(Some(message));
            }
            state.local_exports.set(None);
            state.local_segments.set(Vec::new());
            state.local_files_rev.update(|rev| *rev += 1);
        });
    });

    // Restore initial state from URL hash permalink if present
    let initial_permalink = web_sys::window()
        .and_then(|w| w.location().hash().ok())
        .map(|h| parse_permalink_hash(&h))
        .unwrap_or_default();

    let permalink_profile = initial_permalink.profile.clone();
    let (link_view, link_stops) = (initial_permalink.map_view, initial_permalink.waypoint_bounds());
    // The app marks the addresses it writes, so a reload or Back differs from an opened link.
    let own_view = web_sys::window()
        .and_then(|w| w.history().ok()?.state().ok())
        .is_some_and(|mark| !mark.is_null());
    if !initial_permalink.waypoints.is_empty() {
        state.waypoints.set(initial_permalink.waypoints);
    }
    if !initial_permalink.nogos.is_empty() {
        state.nogos.set(initial_permalink.nogos);
    }
    if !initial_permalink.nogo_polygons.is_empty() {
        state.nogo_polygons.set(initial_permalink.nogo_polygons);
    }
    if let Some(prof) = initial_permalink.profile {
        if prof.starts_with("custom_") {
            state.custom_profile_id.set(Some(prof));
        } else {
            state.selected_profile.set(prof);
        }
    } else if let Some(prof) = last_used::profile() {
        state.selected_profile.set(prof);
    }
    if !initial_permalink.profile_overrides.is_empty() {
        state.param_overrides.set(initial_permalink.profile_overrides);
    }
    if let Some(alt) = initial_permalink.alternative_idx {
        state.alternative_idx.set(alt);
    }
    let (zoom, lat, lon) = initial_permalink
        .map_view
        .or_else(last_used::view)
        .unwrap_or(DEFAULT_VIEW);
    state.map_view.set(Some((zoom, lat, lon)));
    // Keep the last public viewport in copied links while viewing a GPS fix.
    let permalink_view = state.public_view;
    permalink_view.set(Some((zoom, lat, lon)));

    // The app rewrites the hash with `replaceState`, which stays silent. This event means
    // a link was pasted into the address bar or the browser went back to an earlier one.
    // `hashchange` comes later, when a finished map move may have replaced the new hash.
    let popstate_handle = window_event_listener(ev::popstate, move |ev| {
        let link = web_sys::window()
            .and_then(|w| w.location().hash().ok())
            .map(|h| parse_permalink_hash(&h))
            .unwrap_or_default();
        open_link(state, link, !ev.state().is_null());
        // Write the hash again, in case the new one was empty or had no planner state.
        permalink_view.notify();
    });
    on_cleanup(move || popstate_handle.remove());

    // On a small screen, Back on Android closes what covers the map, the editor first.
    let resized = RwSignal::new(());
    let resize_handle = window_event_listener(ev::resize, move |_| resized.notify());
    on_cleanup(move || resize_handle.remove());
    let on_top = Memo::new(move |_| {
        resized.track();
        let window = web_sys::window()?;
        let narrow = window.inner_width().ok()?.as_f64()? <= 768.0;
        let low = window.inner_height().ok()?.as_f64()? <= 560.0;
        if state.editor_open.get() {
            (narrow || low).then_some(state.editor_open)
        } else {
            let covered = narrow || low && state.ride_tab.get().is_some();
            (state.sidebar_open.get() && covered).then_some(state.sidebar_open)
        }
    });
    Effect::new(move |_| {
        map_bridge::watch_close(on_top.get().map(|open| move || open.set(false)));
    });

    // A route that got lost with the connection comes back with it.
    let online_handle = window_event_listener(ev::online, move |_| {
        if state.can_retry_route()
            && state.engine_backend.get_untracked() == EngineBackend::Server
            && !state.loading.get_untracked()
            && !state.batch_routing_legs.get_untracked()
        {
            state.retry_route();
        }
    });
    on_cleanup(move || online_handle.remove());

    // Let focused controls handle their own keys before applying planner shortcuts.
    let keydown_handle = window_event_listener(ev::keydown, move |ev: web_sys::KeyboardEvent| {
        if ev.default_prevented() || ev.is_composing() || ev.alt_key() {
            return;
        }
        let key = ev.key();
        if key == "Escape" && !ev.ctrl_key() && !ev.meta_key() && !ev.shift_key() {
            if state.editor_open.get_untracked() {
                state.editor_seq.update(|s| *s += 1);
                state.editor_open.set(false);
            } else if tools_open.get_untracked() {
                tools_open.set(false);
            } else if state.roundtrip_open.get_untracked() {
                state.roundtrip_open.set(false);
            } else if state.squadrats_popover_open.get_untracked() {
                state.squadrats_popover_open.set(false);
            } else if state.drawing_area()
                && state.ride_tab.get_untracked().is_none()
            {
                state.draw_mode.set(DrawMode::Waypoint);
            } else if !map_bridge::close_stop_popup() {
                return;
            }
            ev.prevent_default();
            return;
        }
        if ev.ctrl_key() == ev.meta_key() || state.editor_open.get_untracked() {
            return;
        }
        if let Some(target) = ev.target()
            && let Some(el) = target.dyn_ref::<web_sys::HtmlElement>()
            && has_own_undo(el)
        {
            return;
        }
        let z = key.eq_ignore_ascii_case("z");
        // While an area is drawn, undo belongs to its corners and the route stays as it is.
        if state.drawing_area() && (z || key.eq_ignore_ascii_case("y")) {
            ev.prevent_default();
            if z && !ev.shift_key() {
                state.undo_area_corner();
            }
            return;
        }
        if ((z && ev.shift_key()) || (key.eq_ignore_ascii_case("y") && !ev.shift_key()))
            && !state.redo_stack.read_untracked().is_empty()
        {
            ev.prevent_default();
            state.redo();
        } else if z && !ev.shift_key() && !state.undo_stack.read_untracked().is_empty() {
            ev.prevent_default();
            state.undo();
        }
    });
    on_cleanup(move || keydown_handle.remove());

    // Fetch profiles & installed .rd5 segments concurrently on startup (falls back to embedded profiles offline)
    Effect::new(move |_| {
        let preferred = permalink_profile.clone();
        let initial_selected = state.selected_profile.get_untracked();
        let initial_custom = state.custom_profile_id.get_untracked();
        spawn_local(async move {
            match fetch_profiles().await {
                Ok(list) if !list.is_empty() => {
                    let filtered = filter_web_profiles(list);
                    let catalog = if filtered.is_empty() {
                        offline_fallback_profiles()
                    } else {
                        filtered
                    };
                    let profile_untouched = state.active_leg.get_untracked().is_none()
                        && state.selected_profile.get_untracked() == initial_selected
                        && state.custom_profile_id.get_untracked() == initial_custom;
                    if profile_untouched {
                        if let Some(ref linked) = preferred {
                            if !catalog.iter().any(|p| p.name == *linked) {
                                // Keep linked custom/non-catalog profile active instead of silently rewriting it
                                state.custom_profile_id.set(Some(linked.clone()));
                            }
                        } else if !catalog.iter().any(|p| p.name == initial_selected)
                            && let Some(first) = catalog.first()
                        {
                            state.selected_profile.set(first.name.clone());
                        }
                    }
                    state.profiles.set(catalog);
                }
                _ => {
                    state.profiles.set(offline_fallback_profiles());
                }
            }
        });
        spawn_local(async move {
            if let Ok(segs) = fetch_segments().await {
                state.segments.set(segs);
            }
        });
    });

    // Initialize Leaflet map once mounted
    Effect::new(move |_| {
        map_bridge::init_map(
            "brouter-map",
            move |lon, lat| handle_draw_click(state, lon, lat, || {
                state.add_waypoint_point(lon, lat);
                look_up_stop(state, lon, lat);
            }),
            move |idx, lon, lat| {
                let locked = state.active_leg.get_untracked().is_some();
                let len = state.waypoints.get_untracked().len();
                if locked && (idx == 0 || idx + 1 >= len) {
                    return;
                }
                state.push_history();
                state.waypoints.update(|v| {
                    if let Some(wp) = v.get_mut(idx) {
                        wp.lon = lon;
                        wp.lat = lat;
                    }
                });
                look_up_stop(state, lon, lat);
            },
            move |idx| {
                let locked = state.active_leg.get_untracked().is_some();
                let len = state.waypoints.get_untracked().len();
                if locked && (idx == 0 || idx + 1 >= len) {
                    return;
                }
                state.push_history();
                state.waypoints.update(|v| {
                    if idx < v.len() {
                        v.remove(idx);
                    }
                });
            },
            move |idx| {
                state.push_history();
                state.nogos.update(|v| {
                    if idx < v.len() {
                        v.remove(idx);
                    }
                });
            },
            move |idx| {
                state.push_history();
                state.nogo_polygons.update(|v| {
                    if idx < v.len() {
                        v.remove(idx);
                    }
                });
            },
            move |lon, lat| {
                handle_draw_click(state, lon, lat, || {
                    state.insert_via_point_smart(lon, lat);
                    look_up_stop(state, lon, lat);
                })
            },
            move |from_id, to_id| {
                if let Some((start, end)) = state.select_free_leg((from_id, to_id)) {
                    state.sidebar_tab.set(SidebarTab::Parcours);
                    state.sidebar_open.set(true);
                    map_bridge::fit_geo_bounds(
                        start.0.min(end.0),
                        start.1.min(end.1),
                        start.0.max(end.0),
                        start.1.max(end.1),
                    );
                }
            },
            move |zoom, lat, lon, private| {
                state.map_view.set(Some((zoom, lat, lon)));
                if !private {
                    permalink_view.set(Some((zoom, lat, lon)));
                }
            },
            move |added| state.take_back_clicks(added),
            move |idx| {
                if !state.elevation_open.get_untracked() {
                    return;
                }
                if state.hovered_point_idx.try_get_untracked() != Some(idx) {
                    let _ = state.hovered_point_idx.try_set(idx);
                }
            },
            (lat, lon, zoom),
        );
        show_link_on_map(link_view, link_stops, own_view);
        map_bridge::register_enrichment_callbacks(
            move |lon, lat, name| {
                state.name_stop(lon, lat, name);
                state.insert_via_point_smart(lon, lat);
            },
            move |poi_id| {
                state.toggle_pin_poi_by_id(&poi_id);
            },
        );
        map_bridge::register_squadrats_callbacks(move |visible| {
            if visible && state.squadrats_dataset.read_untracked().is_none() {
                state.roundtrip_open.set(false);
                state.squadrats_popover_open.set(true);
            }
            state.squadrats_prefs.update(|p| p.visible = visible);
        });

        // Auto-load saved Squadrats UID (instant IndexedDB cache + background freshness sync)
        let saved_uid = state.squadrats_prefs.get_untracked().uid;
        if !saved_uid.is_empty() {
            sync_squadrats_uid(state, &saved_uid, false);
        }
    });
    on_cleanup(|| {
        map_bridge::cleanup_map();
    });

    // Sync waypoints, nogos, polygons, active segments, parcours overlays, and saved free legs to Leaflet
    Effect::new(move |_| {
        let lock_endpoints = state.active_leg.get().is_some();
        let names = state.stop_names.read();
        state.waypoints.with(|wpts| map_bridge::sync_waypoints(wpts, &names, lock_endpoints));
    });
    Effect::new(move |_| {
        state.nogos.with(|nogos| map_bridge::sync_nogos(nogos));
    });
    Effect::new(move |_| {
        state
            .nogo_polygons
            .with(|polys| map_bridge::sync_nogo_polygons(polys));
    });
    Effect::new(move |_| {
        state
            .draft_polygon
            .with(|draft| map_bridge::sync_draft_polygon(draft));
    });
    Effect::new(move |_| {
        if state.roundtrip_open.get() {
            state.squadrats_popover_open.set(false);
            state.roundtrip_note.set(None);
        } else if state.roundtrip_pending() {
            state.cancel_active_route();
            wasm_client.with_value(|c| c.cancel_queued_route());
            state.loading.set(false);
            if state.roundtrip_request.get_value().1 {
                state.waypoints.notify();
            }
        }
    });
    Effect::new(move |_| {
        map_bridge::set_drawing(state.draw_mode.get() == DrawMode::NogoPolygon);
    });
    // Clear any in-progress polygon draft when leaving polygon draw mode
    Effect::new(move |_| {
        state.squadrats_popover_open.set(false);
        if state.draw_mode.get() != DrawMode::NogoPolygon
            && !state.draft_polygon.read_untracked().is_empty()
        {
            state.draft_polygon.set(Vec::new());
        }
    });
    Effect::new(move |_| match state.engine_backend.get() {
        EngineBackend::Server => state.segments.with(|segs| map_bridge::sync_segments(segs)),
        EngineBackend::LocalWasm => state
            .local_segments
            .with(|segs| map_bridge::sync_segments(segs)),
    });
    Effect::new(move |_| {
        state
            .parcours_segments
            .with(|segs| map_bridge::sync_parcours_segments(segs));
    });
    // Decouple active-leg metadata/route writes from tearing down `savedLegsLayer`,
    // which intentionally skips the currently active leg anyway.
    let saved_legs_fp = Memo::new(move |_| {
        let active = state.active_leg.get();
        state.parcours_segments.with(|segs| {
            state.free_legs.with(|legs| {
                let segment_meta = segs.iter().map(|s| (s.id, s.name.clone())).collect();
                let mut entries = Vec::with_capacity(segs.len().saturating_sub(1));
                for pair in segs.windows(2) {
                    let key = (pair[0].id, pair[1].id);
                    if active == Some(key) {
                        continue;
                    }
                    let (route, profile) = match legs.get(&key) {
                        Some(leg) => (
                            leg.route.as_ref().map(|r| ArcPtrEq(Arc::clone(r))),
                            leg.effective_profile().to_owned(),
                        ),
                        None => (None, String::new()),
                    };
                    entries.push(SavedLegEntryFp {
                        key,
                        route,
                        profile,
                        start_bits: pair[0].end_coord().map(|(x, y)| (x.to_bits(), y.to_bits())),
                        end_bits: pair[1].start_coord().map(|(x, y)| (x.to_bits(), y.to_bits())),
                    });
                }
                SavedLegsFingerprint {
                    active_leg: active,
                    segment_meta,
                    entries,
                }
            })
        })
    });
    Effect::new(move |_| {
        saved_legs_fp.track();
        let active = state.active_leg.get_untracked();
        state.parcours_segments.with_untracked(|segs| {
            state.free_legs.with_untracked(|legs| {
                map_bridge::sync_saved_free_legs(segs, legs, active);
            });
        });
    });
    Effect::new(move |_| {
        state.pois.with(|pois| {
            state.pinned_pois.with(|pinned| {
                map_bridge::sync_pois(pois, pinned);
            });
        });
    });
    let weather_current = Memo::new(move |_| state.weather_is_current());
    Effect::new(move |_| {
        let tz = state.tz_offset_east_min.get();
        // Wind arrows are relative to the riding direction, so never show them on another route.
        let current = weather_current.get();
        state
            .weather_report
            .with(|report| map_bridge::sync_weather(report.as_ref().filter(|_| current), tz));
    });
    // Resizing the map reports a new view on every frame, so wait until it rests.
    let mut save_view = debounce(std::time::Duration::from_millis(300), last_used::save_view);
    Effect::new(move |_| save_view(permalink_view.get()));
    // Persist Squadrats preferences in localStorage only when preferences themselves change
    Effect::new(move |_| {
        let prefs = state.squadrats_prefs.get();
        save_squadrats_prefs(&prefs);
    });
    // The address does not carry these, because they do not belong in a shared link.
    crate::state::keep_for_reload(state.stop_names, "brouter_stop_names_v1");
    crate::state::keep_for_reload(state.pinned_pois, "brouter_pinned_places_v1");

    // Imported tracks are too large to keep, so the browser asks before they are lost, if the
    // page was used since it opened. Without tracks there is no listener, because some browsers
    // then skip the back/forward cache.
    let has_tracks = Memo::new(move |_| !state.parcours_segments.read().is_empty());
    Effect::new(move |_| {
        if has_tracks.get() {
            let handle = window_event_listener(ev::beforeunload, |ev| ev.prevent_default());
            on_cleanup(move || handle.remove());
        }
    });
    // Sync Squadrats visited/yard/target tile sets to Leaflet canvas overlay before visibility/options
    Effect::new(move |_| {
        state.squadrats_dataset.with(|ds| {
            map_bridge::sync_squadrats_data(ds.as_ref());
        });
    });
    // Live route-to-tile intersection & Yard/Übersquadrat diff whenever route or dataset changes
    Effect::new(move |_| {
        let impact = state.squadrats_dataset.with(|ds| {
            let dataset = ds.as_ref()?;
            state.route.with(|route| {
                let r = route.as_ref()?;
                Some(analyze_route_impact(dataset, &r.points))
            })
        });
        map_bridge::sync_squadrats_route_impact(impact.as_ref());
        state.squadrats_route_impact.set(impact);
    });
    // Sync Squadrats display options & effective visibility (masked off until a dataset is loaded)
    Effect::new(move |_| {
        let mut prefs = state.squadrats_prefs.get();
        prefs.visible &= state.squadrats_dataset.read().as_ref().is_some_and(|ds| !ds.is_empty());
        map_bridge::sync_squadrats_options(&prefs);
    });
    // A successful reroute replaces Some(route) directly.
    Effect::new(move |_| {
        state.route.track();
        state.fit_enrichment_to_route();
    });

    // Sync URL hash permalink cleanly via history.replaceState (serializing active custom profile ID too)
    Effect::new(move |_| {
        let hash = format_permalink_hash(&PermalinkState {
            map_view: permalink_view.get(),
            waypoints: state.waypoints.get(),
            nogos: state.nogos.get(),
            nogo_polygons: state.nogo_polygons.get(),
            profile: Some(state.active_profile_name()),
            profile_overrides: state.param_overrides.get(),
            alternative_idx: Some(state.alternative_idx.get()),
        });
        if let Some(win) = web_sys::window()
            && let Ok(history) = win.history()
        {
            let target = if hash.is_empty() { "#" } else { &hash };
            let _ = history.replace_state_with_url(&wasm_bindgen::JsValue::TRUE, "", Some(target));
        }
    });

    // Name the tab, bookmark and history entry after the route. Destination and length are taken
    // together when a route arrives, and stay until there is a new one or none.
    let titled_route = Memo::new(move |last: Option<&Option<_>>| {
        let route = state.route.read();
        let last = last.copied().flatten();
        if state.loading.get_untracked() {
            return last;
        }
        state.waypoints.with_untracked(|stops| match route.as_ref() {
            Some(route) => Some((destination(stops), route.distance_m)),
            None if stops.len() < 2 || state.error.read_untracked().is_some() => None,
            None => last,
        })
    });
    Effect::new(move |_| {
        let names = state.stop_names.read();
        let title = titled_route.get().map_or_else(
            || "BRouter.courses · Route planner".to_owned(),
            |(end, distance_m)| {
                page_title(end.and_then(|(lon, lat)| names.get(lon, lat)), distance_m)
            },
        );
        if title != document().title() {
            document().set_title(&title);
        }
    });

    // Sync route geometry to Leaflet via typed arrays whenever the computed route changes
    Effect::new(move |_| {
        state.route.with(|route| {
            let mode = state.route_color_mode.get_untracked().as_js_code();
            map_bridge::sync_route(route.as_deref(), mode);
        });
    });
    // Clear any highlighted breakdown tag whenever the route changes
    Effect::new(move |_| {
        state.route.track();
        if state.highlighted_tag.read_untracked().is_some() {
            state.highlighted_tag.set(None);
        }
    });
    // Sync highlighted breakdown tag overlay onto Leaflet
    Effect::new(move |_| {
        let tag = state.highlighted_tag.get();
        state.route.with(|route| {
            match (route.as_ref(), tag.as_ref()) {
                (Some(r), Some((kind, label))) => {
                    let (ranges, color) = r.highlight_map_ranges(*kind, label);
                    map_bridge::set_route_tag_highlights(&ranges, color);
                }
                _ => map_bridge::set_route_tag_highlights(&[], ""),
            }
        });
    });
    Effect::new(move |_| {
        state
            .route_preview
            .with(|route| map_bridge::sync_route_preview(route.as_deref()));
    });
    // Swap cached Classic/Slope/Surface/RoadType layers in place without re-transferring coordinates
    Effect::new(move |_| {
        map_bridge::set_route_color_mode(state.route_color_mode.get().as_js_code());
    });

    // Sync elevation hover marker to Leaflet map
    Effect::new(move |_| {
        let pos = state.hovered_point_idx.get().and_then(|idx| {
            state.route.with(|route| {
                route
                    .as_ref()
                    .and_then(|r| r.points.get(idx).map(|p| (p.lon, p.lat)))
            })
        });
        map_bridge::set_hover_marker(pos);
    });

    // Reactive route computation supporting both Server API (with AbortController) and Local WASM
    Effect::new(move |_| {
        state.route_retry.track();
        let wpts = state.waypoints.get();
        let nogos = state.nogos.get();
        let polys = state.nogo_polygons.get();
        let prof = state.active_profile_name();
        let ov = state.param_overrides.get();
        let alt = state.alternative_idx.get();
        let backend = state.engine_backend.get();
        if backend == EngineBackend::LocalWasm {
            state.local_files_rev.track();
        }

        // Skip redundant recalculation immediately after committing a freshly generated roundtrip
        if state.skip_next_route_calc.get_untracked() {
            state.skip_next_route_calc.set(false);
            return;
        }

        state.roundtrip_note.set(None);

        // Cancel any active batch free-leg run when the user edits route parameters
        if state.batch_routing_legs.get_untracked() {
            state.cancel_batch_routing();
        }

        // Abort any previous in-flight HTTP request so server cancels worker immediately
        let seq = state.cancel_active_route();
        state.hovered_point_idx.set(None);
        let active_leg_key = state.active_leg.get_untracked();
        let selected_prof = state.selected_profile.get_untracked();
        let custom_prof = state.custom_profile_id.get_untracked();

        // Keep active free leg's via-points & profile settings synced as the user edits
        if let Some(key) = active_leg_key {
            let wpts_snap = wpts.clone();
            let sp = selected_prof.clone();
            let cp = custom_prof.clone();
            let ov_snap = ov.clone();
            state.free_legs.update(|legs| {
                let entry = legs
                    .entry(key)
                    .or_insert_with(|| SavedFreeLeg::new(sp.clone(), cp.clone(), ov_snap.clone()));
                entry.update_from_editor(&wpts_snap, sp, cp, ov_snap, alt);
            });
        }

        if wpts.len() < 2 {
            wasm_client.with_value(|c| c.cancel_queued_route());
            state.loading.set(false);
            state.route.set(None);
            state.local_exports.set(None);
            state.error.set(None);
            return;
        }

        match backend {
            EngineBackend::Server => {
                wasm_client.with_value(|c| c.cancel_queued_route());
                state.local_exports.set(None);
                let url = build_route_url(&wpts, &nogos, &polys, &prof, &ov, alt, "geojson", 0);
                let cacheable = is_cacheable_profile(&prof);
                if cacheable
                    && let Some(route) = state.cached_route(&url, route_cache_now_ms())
                {
                    commit_route_arc_result(state, active_leg_key, Ok((route, None)));
                    return;
                }
                let controller = web_sys::AbortController::new().ok();
                let signal = controller.as_ref().map(|c| c.signal());
                let _ = state.route_abort.try_set_value(controller);
                state.loading.set(true);

                if let Some(preview_ov) = preview_overrides(&wpts, &ov, alt) {
                    // `preview=1`: the server answers only if it has a free worker right now.
                    let preview_url = build_route_url(
                        &wpts, &nogos, &polys, &prof, &preview_ov, alt, "geojson", 0,
                    ) + "&preview=1";
                    let signal = signal.clone();
                    let still_waiting = move || {
                        state.route_request_seq.get_untracked() == seq
                            && state.loading.get_untracked()
                    };
                    spawn_local(async move {
                        // Remembered and quick routes arrive first and need no preview.
                        sleep_ms(PREVIEW_DELAY_MS).await;
                        if !still_waiting() {
                            return;
                        }
                        // The full request reports any error, so a failed preview stays silent.
                        if let Ok(route) = fetch_route(&preview_url, signal.as_ref()).await
                            && still_waiting()
                        {
                            state.route_preview.set(Some(Arc::new(route)));
                        }
                    });
                }

                spawn_local(async move {
                    let res = fetch_route(&url, signal.as_ref())
                        .await
                        .map(|r| (Arc::new(r), None));
                    if state.route_request_seq.get_untracked() != seq {
                        return;
                    }
                    // Aborting also stops a preview that is still being calculated.
                    let _ = state.route_abort.try_update_value(|ctrl| {
                        if let Some(ctrl) = ctrl.take() {
                            ctrl.abort();
                        }
                    });
                    if cacheable
                        && let Ok((route, _)) = &res
                    {
                        state.cache_route(url, Arc::clone(route), route_cache_now_ms());
                    }
                    commit_route_arc_result(state, active_leg_key, res);
                });
            }
            EngineBackend::LocalWasm => {
                state.loading.set(true);
                let client = wasm_client.with_value(Clone::clone);
                spawn_local(async move {
                    let source_res = client.resolve_or_fetch_profile_source(&prof).await;
                    if state.route_request_seq.get_untracked() != seq {
                        return;
                    }
                    match source_res {
                        Ok(src) => {
                            // The worker calculates one route at a time, so the preview goes first.
                            if let Some(preview_ov) = preview_overrides(&wpts, &ov, alt) {
                                let preview = client
                                    .route_interactive(LocalRouteArgs {
                                        waypoints: wpts.clone(),
                                        nogos: nogos.clone(),
                                        nogo_polygons: polys.clone(),
                                        profile_source: src.clone(),
                                        overrides: preview_ov,
                                        alternative_idx: alt,
                                        roundtrip: None,
                                        preview: true,
                                    })
                                    .await;
                                if state.route_request_seq.get_untracked() != seq {
                                    return;
                                }
                                match preview {
                                    RouteCallOutcome::Completed(Ok(b)) => {
                                        state.route_preview.set(Some(Arc::new(b.route)));
                                    }
                                    // Profiles without a first pass cannot have a preview.
                                    RouteCallOutcome::Completed(Err(e))
                                        if e.contains("no guide track") => {}
                                    // The full search starts with the same pass and would fail
                                    // the same way, after the same wait.
                                    RouteCallOutcome::Completed(Err(e)) => {
                                        commit_route_result(state, active_leg_key, Err(e));
                                        return;
                                    }
                                    RouteCallOutcome::Cancelled => return,
                                }
                            }
                            let outcome = client
                                .route_interactive(LocalRouteArgs {
                                    waypoints: wpts,
                                    nogos,
                                    nogo_polygons: polys,
                                    profile_source: src,
                                    overrides: ov,
                                    alternative_idx: alt,
                                    roundtrip: None,
                                    preview: false,
                                })
                                .await;
                            if state.route_request_seq.get_untracked() != seq {
                                return;
                            }
                            match outcome {
                                RouteCallOutcome::Completed(res) => {
                                    commit_route_result(
                                        state,
                                        active_leg_key,
                                        res.map(|b| (b.route, Some(b.exports))),
                                    );
                                }
                                RouteCallOutcome::Cancelled => {}
                            }
                        }
                        Err(e) => {
                            commit_route_result(state, active_leg_key, Err(e));
                        }
                    }
                });
            }
        }
    });

    let load_dropped_files = move |files: web_sys::FileList| {
        let mut rd5_files = Vec::new();
        let mut squadrats_files = Vec::new();
        let mut gpx_files = Vec::new();
        for f in file_list_to_vec(&files) {
            let name = f.name();
            if name.to_ascii_lowercase().ends_with(".rd5") {
                rd5_files.push(f);
            } else if is_squadrats_filename(&name) {
                squadrats_files.push(f);
            } else {
                gpx_files.push(f);
            }
        }
        if !rd5_files.is_empty() {
            // The panel confirms what was loaded and that the routes come from this device.
            state.open_offline_panel();
        }
        load_rd5_files_into_wasm(rd5_files, state, wasm_client.with_value(Clone::clone));
        if let Some(sq_file) = squadrats_files.into_iter().last() {
            import_squadrats_file(state, sq_file, true);
        }
        if !gpx_files.is_empty() {
            import_gpx_files(gpx_files, state, true);
        }
    };

    // Listen on the window: a file dropped beside the map would otherwise replace the page.
    let dragover_handle = window_event_listener(ev::dragover, move |ev| {
        if let Some(dt) = dragged_files(&ev) {
            ev.prevent_default();
            let accepts = !state.editor_open.get_untracked();
            dt.set_drop_effect(if accepts { "copy" } else { "none" });
            if state.gpx_dragging.get_untracked() != accepts {
                state.gpx_dragging.set(accepts);
            }
        }
    });
    let dragleave_handle = window_event_listener(ev::dragleave, move |ev| {
        // Moving between elements also fires `dragleave`. Only leaving the window has no target.
        if ev.related_target().is_none() {
            state.gpx_dragging.set(false);
        }
    });
    let drop_handle = window_event_listener(ev::drop, move |ev| {
        state.gpx_dragging.set(false);
        if let Some(dt) = dragged_files(&ev) {
            ev.prevent_default();
            if !state.editor_open.get_untracked()
                && let Some(files) = dt.files()
            {
                load_dropped_files(files);
            }
        }
    });
    on_cleanup(move || {
        dragover_handle.remove();
        dragleave_handle.remove();
        drop_handle.remove();
    });

    let length_input = NodeRef::<leptos::html::Input>::new();
    Effect::new(move |_| {
        if let Some(input) = length_input.get()
            && !touch_device()
        {
            let _ = input.focus();
        }
    });
    // Typing replaces the number in a field, until it was edited.
    let edited = StoredValue::new(false);
    let number_field = |ev: web_sys::Event| {
        ev.target()?.dyn_into::<web_sys::HtmlInputElement>().ok()
    };
    let select_on_focus = move |ev: web_sys::FocusEvent| {
        edited.set_value(false);
        if let Some(input) = number_field(ev.into()) {
            input.select();
        }
    };
    let select_on_mouseup = move |ev: web_sys::MouseEvent| {
        let Some(input) = number_field(ev.into()) else {
            return;
        };
        // A click places the cursor, in Chromium only after this event.
        request_animation_frame(move || {
            if !edited.get_value() && document().active_element().as_ref() == Some(input.as_ref()) {
                input.select();
            }
        });
    };
    let generate_roundtrip = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        if state.active_leg.get_untracked().is_some() {
            return;
        }
        let Some(input) = length_input.get_untracked() else {
            return;
        };
        edited.set_value(false);
        let Some(wanted_km) = round_trip::parse_km(&input.value()) else {
            // A loop that is still being searched must not close the form.
            if state.roundtrip_pending() {
                let seq = state.cancel_active_route();
                wasm_client.with_value(|c| c.cancel_queued_route());
                state.roundtrip_request.update_value(|request| request.0 = seq);
                state.loading.set(false);
            }
            state.error.set(Some(round_trip::length_error()));
            let _ = input.focus();
            input.select();
            return;
        };
        state.roundtrip_length_km.set(wanted_km);
        let mut start = state
            .waypoints
            .get_untracked()
            .first()
            .cloned()
            .or_else(|| {
                state
                    .map_view
                    .get_untracked()
                    .map(|(_, lat, lon)| WaypointPt::new(lon, lat))
            })
            .unwrap_or_else(|| WaypointPt::new(DEFAULT_VIEW.2, DEFAULT_VIEW.1));
        start.direct = false;
        let dir_deg = state.roundtrip_dir_deg.get_untracked();
        let loop_pts = state.roundtrip_points.get_untracked();
        let nogos = state.nogos.get_untracked();
        let polys = state.nogo_polygons.get_untracked();
        let prof = state.active_profile_name();
        let ov = state.param_overrides.get_untracked();
        let alt = state.alternative_idx.get_untracked();
        let backend = state.engine_backend.get_untracked();

        if state.batch_routing_legs.get_untracked() {
            state.cancel_batch_routing();
        }
        // Closing the popover brings an interrupted route back.
        let interrupted = if state.roundtrip_pending() {
            state.roundtrip_request.get_value().1
        } else {
            state.loading.get_untracked()
        };
        let seq = state.cancel_active_route();
        state.roundtrip_request.set_value((seq, interrupted));
        state.loading.set(true);
        state.error.set(None);
        state.roundtrip_note.set(None);
        let is_current = move || state.route_request_seq.get_untracked() == seq;

        match backend {
            EngineBackend::Server => {
                let controller = web_sys::AbortController::new().ok();
                let signal = controller.as_ref().map(|c| c.signal());
                let _ = state.route_abort.try_set_value(controller);
                spawn_local(async move {
                    let calculate = |radius_km| {
                        let url = build_roundtrip_url(
                            &start, radius_km, dir_deg, loop_pts, &nogos, &polys, &prof, &ov, alt,
                        );
                        let signal = signal.as_ref();
                        async move {
                            let res = fetch_roundtrip(&url, signal).await;
                            is_current().then(|| {
                                res.map(|(route, wpts)| RoundtripResult {
                                    route,
                                    exports: None,
                                    loop_waypoints: Some(wpts),
                                })
                            })
                        }
                    };
                    let found = round_trip::find_loop(
                        wanted_km,
                        loop_pts,
                        RoundtripResult::length_km,
                        calculate,
                    );
                    if let Some(res) = found.await {
                        let _ = state.route_abort.try_set_value(None);
                        commit_roundtrip_result(state, wanted_km, res);
                    }
                });
            }
            EngineBackend::LocalWasm => {
                let client = wasm_client.with_value(Clone::clone);
                spawn_local(async move {
                    let source_res = client.resolve_or_fetch_profile_source(&prof).await;
                    if !is_current() {
                        return;
                    }
                    let src = match source_res {
                        Ok(src) => src,
                        Err(e) => {
                            commit_roundtrip_result(state, wanted_km, Err(e));
                            return;
                        }
                    };
                    let calculate = |radius_km| {
                        let args = LocalRouteArgs {
                            waypoints: vec![start.clone()],
                            nogos: nogos.clone(),
                            nogo_polygons: polys.clone(),
                            profile_source: src.clone(),
                            overrides: ov.clone(),
                            alternative_idx: alt,
                            roundtrip: Some((radius_km, dir_deg, loop_pts)),
                            preview: false,
                        };
                        let client = &client;
                        async move {
                            match client.route_interactive(args).await {
                                RouteCallOutcome::Completed(res) if is_current() => {
                                    Some(res.map(|b| RoundtripResult {
                                        route: b.route,
                                        exports: Some(b.exports),
                                        loop_waypoints: b.loop_waypoints,
                                    }))
                                }
                                _ => None,
                            }
                        }
                    };
                    let found = round_trip::find_loop(
                        wanted_km,
                        loop_pts,
                        RoundtripResult::length_km,
                        calculate,
                    );
                    if let Some(res) = found.await {
                        commit_roundtrip_result(state, wanted_km, res);
                    }
                });
            }
        }
    };

    let fit_route = move || {
        if let Some((w, s, e, n)) = state
            .route
            .read_untracked()
            .as_ref()
            .and_then(|route| route.geo_bounds())
        {
            map_bridge::fit_geo_bounds(w, s, e, n);
        }
    };
    let map_search_input = NodeRef::<leptos::html::Input>::new();
    let map_keydown = move |ev: web_sys::KeyboardEvent| {
        // Scope single-character shortcuts to the map itself, excluding controls within it.
        if ev.default_prevented()
            || ev.is_composing()
            || ev.ctrl_key()
            || ev.meta_key()
            || ev.alt_key()
            || !ev.target().is_some_and(|target| {
                target
                    .dyn_ref::<web_sys::Element>()
                    .is_some_and(|el| el.id() == "brouter-map")
            })
        {
            return;
        }

        match ev.key().as_str() {
            "/" => {
                if let Some(input) = map_search_input.get_untracked() {
                    ev.prevent_default();
                    let _ = input.focus();
                }
            }
            "f" | "F" if state.route.read_untracked().is_some() && !ev.repeat() => {
                ev.prevent_default();
                fit_route();
            }
            _ => {}
        }
    };
    let gpx_input_ref = NodeRef::<leptos::html::Input>::new();
    let planner_launch = NodeRef::<leptos::html::Button>::new();
    let planner_close = NodeRef::<leptos::html::Button>::new();
    let tools_toggle_ref = NodeRef::<leptos::html::Button>::new();
    // Restore focus to the Tools button when the Squadrats popover closes without opening the sidebar.
    Effect::watch(
        move || state.squadrats_popover_open.get(),
        move |open, prev, _| {
            if !*open
                && prev == Some(&true)
                && !state.sidebar_open.get_untracked()
                && let Some(btn) = tools_toggle_ref.get_untracked()
            {
                let _ = btn.focus();
            }
        },
        false,
    );
    // The round trip form takes the focus and its own message with it when it closes.
    Effect::watch(
        move || state.roundtrip_open.get(),
        move |open, prev, _| {
            if !*open && prev == Some(&true) {
                if state.error.get_untracked() == Some(round_trip::length_error()) {
                    state.error.set(None);
                }
                request_animation_frame(move || {
                    if document().active_element().is_some_and(|el| el.tag_name() != "BODY") {
                        return;
                    }
                    if let Some(btn) = tools_toggle_ref.get_untracked() {
                        let _ = btn.focus();
                    }
                    // Takes over from Tools only where it is visible.
                    if let Ok(Some(link)) = document().query_selector(".roundtrip-link")
                        && let Ok(link) = link.dyn_into::<web_sys::HtmlElement>()
                    {
                        let _ = link.focus();
                    }
                });
            }
        },
        false,
    );
    // The launcher disappears when the panel opens. Keep keyboard focus on its counterpart.
    Effect::watch(
        move || state.sidebar_open.get(),
        move |open, _, _| {
            if !open && state.ride_tab.get_untracked().is_some() {
                state.ride_tab.set(None);
            }
            let target = if *open { planner_close } else { planner_launch };
            if let Some(button) = target.get_untracked() {
                let _ = button.focus();
            }
            // An empty plan starts with typing. On touch that would bring up the keyboard.
            // The button keeps the focus if the panel shows no stop field.
            if *open && state.waypoints.read_untracked().is_empty() && !touch_device() {
                focus_stop_field();
            }
        },
        false,
    );

    let parcours_pill = Memo::new(move |_| {
        state.parcours_segments.with(|segs| match segs.as_slice() {
            [] => ParcoursPillState::Empty,
            [seg] => ParcoursPillState::Single {
                color: seg.color,
                name: seg.name.clone(),
                pt_count: seg.points.len(),
            },
            _ => state
                .free_legs
                .with(|legs| ParcoursPillState::Multi(compute_race_totals(segs, legs))),
        })
    });

    view! {
        <div class="app-shell">
            // Main workspace: full-bleed map + bottom elevation drawer + collapsible planner
            <div class="workspace" inert=move || state.editor_open.get()>
                <Sidebar state=state wasm_client=wasm_client close_ref=planner_close>
                    <ThemeToggle />
                    <button class="nav-import" aria-label="Import" title="Import GPX parcours files, .rd5 routing tiles, or Squadrats .geojson / .kml"
                        on:click=move |_| {
                            if let Some(input) = gpx_input_ref.get() {
                                input.click();
                            }
                        }
                    ><IconUpload /><span>"Import"</span></button>
                </Sidebar>
                <main class="main-pane" inert=move || state.ride_tab.get().is_some()>
                    <div class="map-wrap">
                        <div id="brouter-map" role="region" aria-label="Route map" on:keydown=map_keydown></div>

                        // Hidden multi-file input for GPX parcours & .rd5 import button
                        <input
                            type="file"
                            accept=".gpx,.rd5,.geojson,.kml,application/gpx+xml,application/geo+json,application/vnd.google-earth.kml+xml,text/xml"
                            multiple=true
                            style="display:none"
                            node_ref=gpx_input_ref
                            on:change=move |ev| {
                                if let Some(target) = ev.target()
                                    && let Some(input) = target.dyn_ref::<web_sys::HtmlInputElement>()
                                    && let Some(files) = input.files()
                                {
                                    load_dropped_files(files);
                                    input.set_value("");
                                }
                            }
                        />

                        <div class="map-search">
                            <button class="planner-launch" node_ref=planner_launch aria-label="Open planner"
                                aria-controls="planner" aria-expanded=move || state.sidebar_open.get().to_string()
                                hidden=move || state.sidebar_open.get()
                                on:click=move |_| state.sidebar_open.set(true)
                            >
                                <img src="assets/mark.svg" width="38" height="31" alt="BRouter.courses" />
                                "Planner"
                            </button>
                            <SearchBox state=state input_ref=map_search_input />
                        </div>

                        <div class="map-history" role="group" aria-label="History"
                            hidden=move || state.draw_mode.get() == DrawMode::NogoPolygon
                                || state.undo_stack.read().is_empty() && state.redo_stack.read().is_empty()
                        >
                            <button
                                class="tool-btn"
                                title="Undo (Ctrl+Z)"
                                aria-keyshortcuts="Control+Z Meta+Z"
                                disabled=move || state.undo_stack.read().is_empty()
                                on:click=move |_| state.undo()
                            ><IconUndo /></button>
                            <button
                                class="tool-btn"
                                title="Redo (Ctrl+Shift+Z)"
                                aria-keyshortcuts="Control+Shift+Z Meta+Shift+Z Control+Y Meta+Y"
                                disabled=move || state.redo_stack.read().is_empty()
                                on:click=move |_| state.redo()
                            ><IconRedo /></button>
                        </div>

                        // Dismissing the tools must not drop a waypoint on the map.
                        <div class="tools-backdrop" hidden=move || !tools_open.get()
                            on:click=move |_| tools_open.set(false)
                        ></div>
                        <button class="tools-toggle" node_ref=tools_toggle_ref aria-controls="map-tools"
                            aria-expanded=move || tools_open.get().to_string()
                            on:click=move |_| tools_open.update(|open| *open = !*open)
                        ><IconSettings />"Tools"</button>
                        <div class="map-toolbar" id="map-tools" role="group" aria-label="Map tools"
                            class:tools-open=move || tools_open.get()
                            on:click=move |_| tools_open.set(false)
                        >
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.draw_mode.get() == DrawMode::Waypoint && !state.roundtrip_open.get() && !state.squadrats_popover_open.get()
                                aria-label="Add stop"
                                on:click=move |_| {
                                    state.roundtrip_open.set(false);
                                    state.draw_mode.set(DrawMode::Waypoint);
                                }
                            ><IconMapPin /></button>
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.draw_mode.get() == DrawMode::NogoPolygon && !state.squadrats_popover_open.get()
                                aria-label="Draw area to avoid"
                                on:click=move |_| state.start_area()
                            ><IconPolygon /></button>
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.roundtrip_open.get()
                                disabled=move || state.active_leg.get().is_some()
                                title=move || if state.active_leg.get().is_some() {
                                    "Finish editing the free leg before planning a round trip"
                                } else {
                                    "Plan a round trip"
                                }
                                aria-label="Plan a round trip"
                                on:click=move |_| {
                                    if state.active_leg.get_untracked().is_some() {
                                        return;
                                    }
                                    state.draw_mode.set(DrawMode::Waypoint);
                                    state.roundtrip_open.update(|o| *o = !*o);
                                }
                            ><IconLoop /></button>
                            <button class="tool-btn sq-tool" title="Squadrats overlay" aria-label="Squadrats overlay"
                                aria-controls=move || state.squadrats_popover_open.get().then_some("squadrats-popover")
                                aria-expanded=move || state.squadrats_popover_open.get().to_string()
                                class:tool-active=move || state.squadrats_popover_open.get()
                                class:sq-on=move || state.squadrats_dataset.read().is_some() && state.squadrats_prefs.read().visible
                                on:click=move |_| {
                                    state.roundtrip_open.set(false);
                                    state.squadrats_popover_open.update(|open| *open = !*open);
                                }
                            ><IconGrid /></button>
                            <div class="tool-divider"></div>
                            <button
                                class="tool-btn"
                                title="Zoom to fit route (F with map focused)"
                                aria-label="Zoom to fit route" aria-keyshortcuts="F"
                                hidden=move || state.route.read().is_none()
                                on:click=move |_| fit_route()
                            ><IconFit /></button>
                            <button
                                class="tool-btn tool-danger"
                                aria-label="Clear map"
                                hidden=move || state.waypoints.read().is_empty() && state.nogos.read().is_empty() && state.nogo_polygons.read().is_empty() && state.draft_polygon.read().is_empty()
                                on:click=move |_| {
                                    state.push_history();
                                    state.nogos.set(Vec::new());
                                    state.nogo_polygons.set(Vec::new());
                                    state.draft_polygon.set(Vec::new());
                                    if state.active_leg.get_untracked().is_some() {
                                        state.clear_intermediate_vias();
                                    } else {
                                        state.waypoints.set(Vec::new());
                                        state.route.set(None);
                                        state.local_exports.set(None);
                                        state.error.set(None);
                                    }
                                }
                            ><IconTrash /></button>
                        </div>

                        // Guidance and buttons while an area is drawn
                        {move || (state.draw_mode.get() == DrawMode::NogoPolygon && !state.squadrats_popover_open.get()).then(|| {
                            let corners = move || state.draft_polygon.read().len();
                            view! {
                                <div class="nogo-floating-pill" role="group" aria-label="Draw area to avoid">
                                    <span class="nogo-pill-text" role="status">{move || match corners() {
                                        0 => "Tap at least 3 corners on the map.".to_owned(),
                                        1 => "1 corner. Tap 2 more.".to_owned(),
                                        2 => "2 corners. Tap 1 more.".to_owned(),
                                        n => format!("{n} corners. Tap more or finish."),
                                    }}</span>
                                    <button title="Cancel (Esc)" aria-keyshortcuts="Escape"
                                        on:click=move |_| {
                                            state.draw_mode.set(DrawMode::Waypoint);
                                            ignore_second_click(state);
                                        }
                                    >"Cancel"</button>
                                    <button title="Undo corner (Ctrl+Z)" aria-keyshortcuts="Control+Z Meta+Z"
                                        hidden=move || corners() == 0
                                        on:click=move |_| state.undo_area_corner()
                                    >"Undo corner"</button>
                                    <button class="primary" hidden=move || { corners() < crate::state::MIN_AREA_CORNERS }
                                        on:click=move |_| {
                                            state.finish_area();
                                            ignore_second_click(state);
                                        }
                                    >"Finish"</button>
                                </div>
                            }
                        })}

                        {move || state.squadrats_popover_open.get().then(|| view! {
                            <SquadratsPopover state=state />
                        })}

                        // An error stacks below the open round trip form instead of covering it.
                        <div class="map-notices">
                        // Floating Round trip Generator popover
                        {move || state.roundtrip_open.get().then(|| view! {
                            <form class="roundtrip-popover" novalidate on:submit=generate_roundtrip
                                on:focusin=select_on_focus
                                // Not `click`: closing the form removes it during that event.
                                on:mouseup=select_on_mouseup
                                on:input=move |_| edited.set_value(true)
                            >
                                <div class="roundtrip-head">
                                    <strong>"Round trip"</strong>
                                    <button type="button" class="gpx-ref-close" aria-label="Close round trip" on:click=move |_| state.roundtrip_open.set(false)>"×"</button>
                                </div>
                                <p class="hint-sub">{move || match state.waypoints.read().len() {
                                    0 => "Starts at the center of the map.",
                                    1 => "Starts at stop A.",
                                    _ => "Starts at stop A and replaces the other stops.",
                                }}</p>
                                <div class="roundtrip-fields">
                                    <label>
                                        <span>"Length (km)"</span>
                                        <input
                                            node_ref=length_input
                                            type="text"
                                            inputmode="decimal"
                                            prop:value=move || state.roundtrip_length_km.get().to_string()
                                        />
                                    </label>
                                    <label>
                                        <span>"Direction"</span>
                                        <select on:change=move |ev| {
                                            if let Ok(deg) = event_target_value(&ev).parse() {
                                                state.roundtrip_dir_deg.set(deg);
                                            }
                                        }>
                                            {round_trip::DIRECTIONS.map(|(name, deg)| view! {
                                                <option value=deg selected=move || state.roundtrip_dir_deg.get() == f64::from(deg)>{name}</option>
                                            }).collect_view()}
                                        </select>
                                    </label>
                                </div>
                                <details class="roundtrip-more">
                                    <summary>"More options"</summary>
                                    <label>
                                        <span>"Points"</span>
                                        <input
                                            type="number"
                                            min="3"
                                            max="12"
                                            step="1"
                                            prop:value=move || state.roundtrip_points.get().to_string()
                                            on:change=move |ev| {
                                                if let Ok(v) = event_target_value(&ev).parse::<usize>() {
                                                    state.roundtrip_points.set(v.clamp(3, 12));
                                                }
                                            }
                                        />
                                    </label>
                                </details>
                                <button class="primary">"Generate route"</button>
                            </form>
                        })}
                        <ErrorMessage state=state class="map-error-toast" />
                        </div>

                        // Imported GPX / multi-parcours status pill
                        {move || match parcours_pill.get() {
                            ParcoursPillState::Empty => None,
                            ParcoursPillState::Single { color, name, pt_count } => Some(view! {
                                <div class="gpx-ref-pill">
                                    <span class="gpx-ref-dot" style=format!("background:{color};")></span>
                                    <span class="gpx-ref-name">{format!("{name} ({pt_count} pts)")}</span>
                                    <button
                                        class="gpx-ref-btn"
                                        title="Create waypoints sampled from this GPX track"
                                        on:click=move |_| {
                                            let coords = state
                                                .parcours_segments
                                                .with_untracked(|segs| segs.first().map(crate::parcours::ParcoursSegment::coords))
                                                .unwrap_or_default();
                                            if state.active_leg.get_untracked().is_some() {
                                                state.exit_free_leg(true);
                                            }
                                            state.skip_next_route_calc.set(false);
                                            state.push_history();
                                            state.waypoints.set(sample_gpx_waypoints(&coords, 8));
                                        }
                                    >"Route"</button>
                                    <button
                                        class="gpx-ref-btn"
                                        title="Open Parcours & Race planner to add more mandatory GPX segments"
                                        on:click=move |_| {
                                            state.sidebar_tab.set(SidebarTab::Parcours);
                                            state.sidebar_open.set(true);
                                        }
                                    >"Parcours"</button>
                                    <button
                                        class="gpx-ref-close"
                                        title="Remove imported GPX parcours"
                                        aria-label="Remove imported GPX parcours"
                                        on:click=move |_| state.clear_parcours()
                                    >"×"</button>
                                </div>
                            }.into_any()),
                            ParcoursPillState::Multi(totals) => Some(view! {
                                <div class="gpx-ref-pill">
                                    <span class="gpx-ref-dot"></span>
                                    <span class="gpx-ref-name">
                                        {format!(
                                            "{} parcours · {}/{} legs · {}",
                                            totals.segment_count,
                                            totals.routed_legs,
                                            totals.total_legs,
                                            format_distance(totals.total_distance_m())
                                        )}
                                    </span>
                                    <button
                                        class="gpx-ref-btn"
                                        title="Open Parcours & Race planner"
                                        on:click=move |_| {
                                            state.sidebar_tab.set(SidebarTab::Parcours);
                                            state.sidebar_open.set(true);
                                        }
                                    >"Plan legs"</button>
                                    <button
                                        class="gpx-ref-close"
                                        title="Clear all parcours segments"
                                        aria-label="Clear all parcours segments"
                                        on:click=move |_| state.clear_parcours()
                                    >"×"</button>
                                </div>
                            }.into_any()),
                        }}

                        <ParcoursUndo state=state on_map=true />

                        {move || state.gpx_dragging.get().then(|| view! {
                            <div class="gpx-drop-overlay">
                                <div class="gpx-drop-card">
                                    <IconUpload />
                                    <span>"Drop GPX, .rd5, or Squadrats .geojson/.kml files here"</span>
                                </div>
                            </div>
                        })}

                        {move || state.loading.get().then(|| view! {
                            <div class="map-loading-pill" role="status">
                                <span class="spinner"></span>
                                {move || state.route_preview.with(|preview| preview.as_ref().map_or_else(
                                    || "Computing route…".to_owned(),
                                    |r| format!(
                                        "Preview, about {} km. Finding the best route…",
                                        (f64::from(r.distance_m) / 1000.0).round(),
                                    ),
                                ))}
                            </div>
                        })}

                        {move || state.roundtrip_note.get().map(|note| view! {
                            <div class="map-note" role="status">
                                {note}
                                <button class="gpx-ref-close" aria-label="Dismiss" on:click=move |_| state.roundtrip_note.set(None)>"×"</button>
                            </div>
                        })}
                    </div>

                    <ElevationChart state=state wasm_client=wasm_client tools_open=tools_open />
                </main>

                {move || state.sidebar_open.get().then(|| view! {
                    <div
                        class="mobile-backdrop"
                        on:click=move |_| {
                            state.sidebar_open.set(false);
                            map_bridge::invalidate_size();
                        }
                    />
                })}
            </div>

            <ProfileEditorModal state=state wasm_client=wasm_client />
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_web_profiles_keeps_only_curated_bike_profiles_in_order() {
        let raw = [
            "car-vario",
            "car-vario-nocost",
            "fastbike",
            "fastbike-verylowtraffic",
            "gravel",
            "hiking-mountain",
            "moped",
            "mtb",
            "rail",
            "river",
            "shortest",
            "skating",
            "trekking",
            "tretvieh",
            "vibepacking",
            "vm-forum-liegerad-schnell",
            "vm-forum-velomobil-schnell",
        ]
        .into_iter()
        .map(|name| ProfileSummary {
            name: name.to_owned(),
            valid_for_bikes: true,
            valid_for_cars: false,
            valid_for_foot: false,
            params: Vec::new(),
        })
        .collect();

        let filtered: Vec<String> = filter_web_profiles(raw)
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(filtered, vec!["tretvieh", "fastbike", "gravel", "vibepacking"]);
    }

    #[test]
    fn the_title_starts_with_the_destination() {
        assert_eq!(
            page_title(Some("Marktplatz 5, Gießen"), 63_240),
            "Marktplatz 5, Gießen, 63 km · BRouter.courses"
        );
        assert_eq!(page_title(None, 850), "850 m · BRouter.courses");

        let [start, end] = [(8.68, 50.11), (8.67, 50.58)].map(|(lon, lat)| WaypointPt::new(lon, lat));
        assert_eq!(destination(&[start.clone(), end.clone()]), Some((8.67, 50.58)));
        assert_eq!(destination(&[start.clone(), end, start]), None);
    }
}
