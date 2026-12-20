//! Root Leptos `<App />` with planner navigation, full-bleed Leaflet map,
//! URL hash permalinks, AbortController request cancellation, undo/redo, click-to-insert via-points,
//! drag-and-drop GPX overlay, collapsible planner, and bottom elevation drawer.

use leptos::ev;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::{
    ComputedRoute, NogoCircle, NogoPolygon, PermalinkState, ProfileSummary, WaypointPt,
    build_roundtrip_url, build_route_url, extract_missing_segment, fetch_profiles, fetch_roundtrip,
    fetch_route, fetch_segments, find_via_insert_index, format_permalink_hash,
    parse_permalink_hash,
};
use crate::components::elevation_chart::ElevationChart;
use crate::components::explore_panel::{PhotoLightboxModal, inspect_street_photo_at};
use crate::components::icons::{
    IconBan, IconCamera, IconCheck, IconFit, IconLayers, IconLoop, IconMapPin, IconPolygon,
    IconRedo, IconSettings, IconShare, IconTrash, IconUndo, IconUpload,
};
use crate::components::parcours_panel::import_gpx_files;
use crate::components::profile_editor::ProfileEditorModal;
use crate::components::search_box::SearchBox;
use crate::components::sidebar::{Sidebar, format_distance};
use crate::map_bridge;
use crate::parcours::{FreeLegKey, SavedFreeLeg, compute_race_totals};
use crate::ride::{NextStop, RideBanner, RouteStats};
use crate::state::{DrawMode, EngineBackend, RouteColorMode, SidebarTab, UiState};
use crate::wasm_engine::{
    EMBEDDED_PROFILES, LocalExports, WasmRouterStore, file_list_to_vec, load_rd5_files_into_wasm,
    offline_fallback_profiles, resolve_or_fetch_profile_source,
};

// The initial map and a round trip without a start point share the same center.
const DEFAULT_VIEW: (u8, f64, f64) = (13, 50.109, 8.682);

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

fn handle_draw_click(state: UiState, lon: f64, lat: f64, on_waypoint: impl FnOnce()) {
    match state.draw_mode.get_untracked() {
        DrawMode::Ride => {}
        DrawMode::Waypoint => on_waypoint(),
        DrawMode::Nogo => {
            state.push_history();
            let radius = state.nogo_radius_m.get_untracked();
            state.nogos.update(|v| v.push(NogoCircle { lon, lat, radius }));
        }
        DrawMode::NogoPolygon => state.draft_polygon.update(|v| v.push((lon, lat))),
        DrawMode::StreetPhoto => inspect_street_photo_at(state, lon, lat),
    }
}

fn commit_route_result(
    state: UiState,
    active_leg_key: Option<FreeLegKey>,
    res: Result<(ComputedRoute, Option<LocalExports>), String>,
) {
    state.loading.set(false);
    match res {
        Ok((route, exports)) => {
            state.error.set(None);
            state.local_exports.set(exports);
            if let Some(key) = active_leg_key {
                let r_clone = route.clone();
                state.free_legs.update(|legs| {
                    if let Some(entry) = legs.get_mut(&key) {
                        entry.route = Some(r_clone);
                        entry.error = None;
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
                        entry.route = None;
                        entry.error = Some(e_clone);
                    }
                });
            }
            state.error.set(Some(err));
        }
    }
}

struct RoundtripResult {
    route: ComputedRoute,
    exports: Option<LocalExports>,
    loop_waypoints: Option<Vec<WaypointPt>>,
}

fn commit_roundtrip_result(state: UiState, res: Result<RoundtripResult, String>) {
    state.loading.set(false);
    match res {
        Ok(rt) => {
            let coords_fit = rt.route.coords_json.clone();
            state.error.set(None);
            state.local_exports.set(rt.exports);
            state.route.set(Some(rt.route));
            if let Some(wpts) = rt.loop_waypoints
                && wpts.len() >= 2
            {
                state.push_history();
                state.skip_next_route_calc.set(true);
                state.waypoints.set(wpts);
            }
            map_bridge::fit_route(&coords_fit);
            state.roundtrip_open.set(false);
        }
        Err(e) => state.error.set(Some(e)),
    }
}

#[component]
pub fn App() -> impl IntoView {
    let state = UiState::new();
    let tools_open = RwSignal::new(false);
    let wasm_store = StoredValue::new_local(WasmRouterStore::new());

    // Restore initial state from URL hash permalink if present
    let initial_permalink = web_sys::window()
        .and_then(|w| w.location().hash().ok())
        .map(|h| parse_permalink_hash(&h))
        .unwrap_or_default();

    let permalink_profile = initial_permalink.profile.clone();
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
    }
    if !initial_permalink.profile_overrides.is_empty() {
        state.param_overrides.set(initial_permalink.profile_overrides);
    }
    if let Some(alt) = initial_permalink.alternative_idx {
        state.alternative_idx.set(alt);
    }
    let (zoom, lat, lon) = initial_permalink.map_view.unwrap_or(DEFAULT_VIEW);
    state.map_view.set(Some((zoom, lat, lon)));
    // Keep the last public viewport in copied links while viewing a GPS fix.
    let permalink_view = RwSignal::new(Some((zoom, lat, lon)));

    // Global keyboard shortcuts: Escape dismissal, Ctrl/Cmd+Z for Undo, Ctrl/Cmd+Shift+Z or Ctrl+Y for Redo
    let keydown_handle = window_event_listener(ev::keydown, move |ev: web_sys::KeyboardEvent| {
        if ev.key() == "Escape" && !ev.default_prevented() {
            if state.editor_open.get_untracked() {
                ev.prevent_default();
                state.editor_seq.update(|s| *s += 1);
                state.editor_open.set(false);
                return;
            }
            if state.selected_photo_id.get_untracked().is_some() {
                ev.prevent_default();
                state.selected_photo_id.set(None);
                return;
            }
            if state.draw_mode.get_untracked() == DrawMode::StreetPhoto {
                ev.prevent_default();
                state.draw_mode.set(DrawMode::Waypoint);
                return;
            }
            if tools_open.get_untracked() {
                ev.prevent_default();
                tools_open.set(false);
                return;
            }
            if state.roundtrip_open.get_untracked() {
                ev.prevent_default();
                state.roundtrip_open.set(false);
                return;
            }
        }
        if state.editor_open.get_untracked() || state.selected_photo_id.get_untracked().is_some() {
            return;
        }
        // Do not hijack native undo/redo while typing in inputs or textareas
        if let Some(target) = ev.target()
            && let Some(el) = target.dyn_ref::<web_sys::Element>()
        {
            let tag = el.tag_name();
            if tag.eq_ignore_ascii_case("INPUT")
                || tag.eq_ignore_ascii_case("TEXTAREA")
                || tag.eq_ignore_ascii_case("SELECT")
            {
                return;
            }
        }
        let mod_key = ev.ctrl_key() || ev.meta_key();
        if !mod_key || state.draw_mode.get_untracked() == DrawMode::Ride {
            return;
        }
        let key = ev.key();
        if key.eq_ignore_ascii_case("z") {
            ev.prevent_default();
            if ev.shift_key() {
                state.redo();
            } else {
                state.undo();
            }
        } else if key.eq_ignore_ascii_case("y") {
            ev.prevent_default();
            state.redo();
        }
    });
    on_cleanup(move || keydown_handle.remove());

    // Fetch profiles & installed .rd5 segments on startup (falls back to embedded profiles offline)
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
                        } else if !catalog.iter().any(|p| p.name == "tretvieh")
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
            if let Ok(segs) = fetch_segments().await {
                state.segments.set(segs);
            }
        });
    });

    // Initialize Leaflet map once mounted
    Effect::new(move |_| {
        map_bridge::init_map(
            "brouter-map",
            move |lon, lat| handle_draw_click(state, lon, lat, || state.add_waypoint_point(lon, lat)),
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
                    // Click on route line inserts a via-point into the matching leg
                    let wpts = state.waypoints.get_untracked();
                    let insert_at = match state.route.get_untracked() {
                        Some(ref r) => find_via_insert_index(&wpts, &r.points, lon, lat),
                        None => wpts.len().saturating_sub(1),
                    };
                    state.push_history();
                    state.waypoints.update(|v| {
                        let pos = insert_at.min(v.len());
                        v.insert(pos, WaypointPt::new(lon, lat));
                    });
                });
            },
            move |from_id, to_id| {
                if let Some((start, end)) = state.select_free_leg((from_id, to_id)) {
                    state.sidebar_tab.set(SidebarTab::Parcours);
                    state.sidebar_open.set(true);
                    let bounds_json = serde_json::to_string(&[[start.0, start.1], [end.0, end.1]])
                        .unwrap_or_else(|_| "[]".to_owned());
                    map_bridge::fit_route(&bounds_json);
                }
            },
            move |zoom, lat, lon, private| {
                state.map_view.set(Some((zoom, lat, lon)));
                if !private {
                    permalink_view.set(Some((zoom, lat, lon)));
                }
            },
            (lat, lon, zoom),
        );
        crate::ride::register(state);
        map_bridge::register_enrichment_callbacks(
            move |lon, lat| {
                if state.draw_mode.get_untracked() != DrawMode::Ride {
                    state.insert_via_point_smart(lon, lat);
                }
            },
            move |poi_id| {
                state.toggle_pin_poi_by_id(&poi_id);
            },
            move |photo_id| {
                state.selected_photo_id.set(Some(photo_id));
            },
        );
    });

    // Sync waypoints, nogos, polygons, active segments, parcours overlays, and saved free legs to Leaflet
    Effect::new(move |_| {
        let wpts = state.waypoints.get();
        let lock_endpoints = state.active_leg.get().is_some();
        map_bridge::sync_waypoints(
            &wpts,
            lock_endpoints,
            state.draw_mode.get() == DrawMode::Ride,
        );
    });
    Effect::new(move |_| {
        let nogos = state.nogos.get();
        map_bridge::sync_nogos(&nogos);
    });
    Effect::new(move |_| {
        let polys = state.nogo_polygons.get();
        map_bridge::sync_nogo_polygons(&polys);
    });
    Effect::new(move |_| {
        let draft = state.draft_polygon.get();
        map_bridge::sync_draft_polygon(&draft);
    });
    // Clear any in-progress polygon draft when leaving polygon draw mode
    Effect::new(move |_| {
        if state.draw_mode.get() != DrawMode::NogoPolygon
            && !state.draft_polygon.get_untracked().is_empty()
        {
            state.draft_polygon.set(Vec::new());
        }
    });
    Effect::new(move |_| {
        let segs = match state.engine_backend.get() {
            EngineBackend::Server => state.segments.get(),
            EngineBackend::LocalWasm => state.local_segments.get(),
        };
        map_bridge::sync_segments(&segs);
    });
    Effect::new(move |_| {
        let segs = state.parcours_segments.get();
        map_bridge::sync_parcours_segments(&segs);
    });
    Effect::new(move |_| {
        let segs = state.parcours_segments.get();
        let legs = state.free_legs.get();
        let active = state.active_leg.get();
        map_bridge::sync_saved_free_legs(&segs, &legs, active);
    });
    Effect::new(move |_| {
        let pois = state.pois.get();
        let pinned = state.pinned_pois.get();
        map_bridge::sync_pois(&pois, &pinned);
    });
    Effect::new(move |_| {
        if state.riding() {
            tools_open.set(false);
            map_bridge::sync_photos(&[]);
        } else {
            map_bridge::sync_photos(&state.photos.read());
        }
    });
    Effect::new(move |_| {
        let report = state.weather_report.get();
        let tz = state.tz_offset_east_min.get();
        map_bridge::sync_weather(report.as_ref(), tz);
    });
    // A successful reroute replaces Some(route) directly. All projected
    // distances and wind bearings belong to the previous geometry.
    Effect::new(move |_| {
        state.route.track();
        if state.draw_mode.get_untracked() == DrawMode::Ride {
            state.end_ride();
        }
        state.selected_turn.set(None);
        state.clear_pois();
        state.clear_photos();
        state.clear_weather();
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
            let _ = history.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(target));
        }
    });

    // Re-style route polyline on map whenever route OR color mode changes
    Effect::new(move |_| {
        let route = state.route.get();
        let use_slope = state.route_color_mode.get() == RouteColorMode::Slope;
        match route {
            Some(r) => map_bridge::sync_route_styled(
                Some(&r.coords_json),
                Some(&r.slope_segments_json),
                use_slope,
            ),
            None => map_bridge::sync_route_styled(None, None, use_slope),
        }
    });

    // Sync elevation hover marker to Leaflet map
    Effect::new(move |_| {
        let route = state.route.read();
        let pos = state.hovered_point_idx.get().and_then(|idx| {
            route
                .as_ref()
                .and_then(|r| r.points.get(idx).map(|p| (p.lon, p.lat)))
        });
        map_bridge::set_hover_marker(pos);
    });

    // Reactive route computation supporting both Server API (with AbortController) and Local WASM
    Effect::new(move |_| {
        let wpts = state.waypoints.get();
        let nogos = state.nogos.get();
        let polys = state.nogo_polygons.get();
        let prof = state.active_profile_name();
        let ov = state.param_overrides.get();
        let alt = state.alternative_idx.get();
        let backend = state.engine_backend.get();
        if backend == EngineBackend::LocalWasm {
            state.local_segments.track();
        }

        // Skip redundant recalculation immediately after committing a freshly generated roundtrip
        if state.skip_next_route_calc.get_untracked() {
            state.skip_next_route_calc.set(false);
            return;
        }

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
                entry.update_from_editor_waypoints(&wpts_snap);
                entry.profile = sp;
                entry.custom_profile_id = cp;
                entry.param_overrides = ov_snap;
                entry.alternative_idx = alt;
            });
        }

        if wpts.len() < 2 {
            state.loading.set(false);
            state.route.set(None);
            state.local_exports.set(None);
            state.error.set(None);
            return;
        }

        match backend {
            EngineBackend::Server => {
                state.local_exports.set(None);
                let url = build_route_url(&wpts, &nogos, &polys, &prof, &ov, alt, "geojson", 3);
                let controller = web_sys::AbortController::new().ok();
                let signal = controller.as_ref().map(|c| c.signal());
                let _ = state.route_abort.try_set_value(controller);
                state.loading.set(true);

                spawn_local(async move {
                    let res = fetch_route(&url, signal.as_ref()).await.map(|r| (r, None));
                    if state.route_request_seq.get_untracked() != seq {
                        return;
                    }
                    let _ = state.route_abort.try_set_value(None);
                    commit_route_result(state, active_leg_key, res);
                });
            }
            EngineBackend::LocalWasm => {
                state.loading.set(true);
                spawn_local(async move {
                    let source_res = resolve_or_fetch_profile_source(wasm_store, &prof).await;
                    if state.route_request_seq.get_untracked() != seq {
                        return;
                    }
                    let res = source_res.and_then(|src| {
                        wasm_store
                            .with_value(|s| s.route_local(&wpts, &nogos, &polys, &src, &ov, alt, None))
                            .map(|b| (b.route, Some(b.exports)))
                    });
                    commit_route_result(state, active_leg_key, res);
                });
            }
        }
    });

    let load_dropped_files = move |files: web_sys::FileList| {
        let (rd5_files, gpx_files): (Vec<_>, Vec<_>) = file_list_to_vec(&files)
            .into_iter()
            .partition(|f| f.name().to_ascii_lowercase().ends_with(".rd5"));
        load_rd5_files_into_wasm(rd5_files, state, wasm_store, None);
        if !gpx_files.is_empty() {
            import_gpx_files(gpx_files, state, true);
        }
    };

    let generate_roundtrip = move |_| {
        if state.active_leg.get_untracked().is_some() {
            return;
        }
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
        let radius_km = state.roundtrip_radius_km.get_untracked().clamp(0.1, 100.0);
        let dir_deg = state.roundtrip_dir_deg.get_untracked();
        let loop_pts = state.roundtrip_points.get_untracked().clamp(3, 12);
        let nogos = state.nogos.get_untracked();
        let polys = state.nogo_polygons.get_untracked();
        let prof = state.active_profile_name();
        let ov = state.param_overrides.get_untracked();
        let alt = state.alternative_idx.get_untracked();
        let backend = state.engine_backend.get_untracked();

        if state.batch_routing_legs.get_untracked() {
            state.cancel_batch_routing();
        }
        let seq = state.cancel_active_route();
        state.loading.set(true);
        state.error.set(None);

        match backend {
            EngineBackend::Server => {
                let url = build_roundtrip_url(
                    &start, radius_km, dir_deg, loop_pts, &nogos, &polys, &prof, &ov, alt,
                );
                let controller = web_sys::AbortController::new().ok();
                let signal = controller.as_ref().map(|c| c.signal());
                let _ = state.route_abort.try_set_value(controller);
                spawn_local(async move {
                    let res = fetch_roundtrip(&url, signal.as_ref())
                        .await
                        .map(|(route, wpts)| RoundtripResult {
                            route,
                            exports: None,
                            loop_waypoints: Some(wpts),
                        });
                    if state.route_request_seq.get_untracked() != seq {
                        return;
                    }
                    let _ = state.route_abort.try_set_value(None);
                    commit_roundtrip_result(state, res);
                });
            }
            EngineBackend::LocalWasm => {
                spawn_local(async move {
                    let source_res = resolve_or_fetch_profile_source(wasm_store, &prof).await;
                    if state.route_request_seq.get_untracked() != seq {
                        return;
                    }
                    let res = source_res.and_then(|src| {
                        wasm_store
                            .with_value(|s| {
                                s.route_local(
                                    std::slice::from_ref(&start),
                                    &nogos,
                                    &polys,
                                    &src,
                                    &ov,
                                    alt,
                                    Some((radius_km, dir_deg, loop_pts)),
                                )
                            })
                            .map(|b| RoundtripResult {
                                route: b.route,
                                exports: Some(b.exports),
                                loop_waypoints: b.loop_waypoints,
                            })
                    });
                    commit_roundtrip_result(state, res);
                });
            }
        }
    };

    let fit_route = move |_| {
        if let Some(route) = state.route.read_untracked().as_ref() {
            map_bridge::fit_route(&route.coords_json);
        }
    };
    let gpx_input_ref = NodeRef::<leptos::html::Input>::new();
    let planner_launch = NodeRef::<leptos::html::Button>::new();
    let planner_close = NodeRef::<leptos::html::Button>::new();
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
        },
        false,
    );

    view! {
        <div class="app-shell">
            // Main workspace: full-bleed map + bottom elevation drawer + collapsible planner
            <div class="workspace" inert=move || state.editor_open.get() || state.selected_photo_id.read().is_some()>
                <Sidebar state=state wasm_store=wasm_store close_ref=planner_close>
                    <button class="nav-import" aria-label="Import" title="Import one or more GPX parcours files or .rd5 routing tiles"
                        on:click=move |_| {
                            if let Some(input) = gpx_input_ref.get() {
                                input.click();
                            }
                        }
                    ><IconUpload /><span>"Import"</span></button>
                    <ShareButton state=state />
                </Sidebar>
                <main class="main-pane" class:riding=move || state.riding() inert=move || state.ride_tab.get().is_some()>
                    <div
                        class="map-wrap"
                        on:dragover=move |ev: web_sys::DragEvent| {
                            ev.prevent_default();
                            if state.draw_mode.get_untracked() != DrawMode::Ride && !state.gpx_dragging.get_untracked() {
                                state.gpx_dragging.set(true);
                            }
                        }
                        on:dragleave=move |_| {
                            state.gpx_dragging.set(false);
                        }
                        on:drop=move |ev: web_sys::DragEvent| {
                            ev.prevent_default();
                            state.gpx_dragging.set(false);
                            if state.draw_mode.get_untracked() != DrawMode::Ride
                                && let Some(dt) = ev.data_transfer()
                                && let Some(files) = dt.files()
                            {
                                load_dropped_files(files);
                            }
                        }
                    >
                        <div id="brouter-map"></div>

                        // Hidden multi-file input for GPX parcours & .rd5 import button
                        <input
                            type="file"
                            accept=".gpx,.rd5,application/gpx+xml,text/xml"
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

                        {move || state.riding().then(|| view! {
                            <div class="ride-guidance">
                                <RideBanner state=state />
                                <NextStop state=state />
                            </div>
                        })}
                        <div class="map-search" hidden=move || state.riding()>
                            <button class="planner-launch" node_ref=planner_launch aria-label="Open planner"
                                aria-controls="planner" aria-expanded=move || state.sidebar_open.get().to_string()
                                hidden=move || state.sidebar_open.get()
                                on:click=move |_| state.sidebar_open.set(true)
                            >
                                <img src="assets/mark.svg" width="38" height="31" alt="BRouter.rs" />
                                "Planner"
                            </button>
                            <SearchBox state=state />
                        </div>

                        <div class="map-history" role="group" aria-label="History"
                            hidden=move || state.draw_mode.get() == DrawMode::Ride || (state.undo_stack.read().is_empty() && state.redo_stack.read().is_empty())
                        >
                            <button
                                class="tool-btn"
                                title="Undo (Ctrl+Z)"
                                disabled=move || state.undo_stack.read().is_empty()
                                on:click=move |_| state.undo()
                            ><IconUndo /></button>
                            <button
                                class="tool-btn"
                                title="Redo (Ctrl+Shift+Z)"
                                disabled=move || state.redo_stack.read().is_empty()
                                on:click=move |_| state.redo()
                            ><IconRedo /></button>
                        </div>

                        <button class="fit-locked" title="Zoom to fit route"
                            hidden=move || state.draw_mode.get() != DrawMode::Ride
                            on:click=fit_route
                        ><IconFit />"Fit route"</button>

                        // Dismissing the tools must not drop a waypoint on the map.
                        <div class="tools-backdrop" hidden=move || !tools_open.get() || state.riding()
                            on:click=move |_| tools_open.set(false)
                        ></div>
                        <button hidden=move || state.draw_mode.get() == DrawMode::Ride class="tools-toggle" aria-controls="map-tools"
                            aria-expanded=move || tools_open.get().to_string()
                            on:click=move |_| tools_open.update(|open| *open = !*open)
                        ><IconSettings />"Tools"</button>
                        <div hidden=move || state.draw_mode.get() == DrawMode::Ride class="map-toolbar" id="map-tools" role="group" aria-label="Map tools"
                            class:tools-open=move || tools_open.get()
                            on:click=move |_| tools_open.set(false)
                        >
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.draw_mode.get() == DrawMode::Waypoint && !state.roundtrip_open.get()
                                aria-label="Add waypoint"
                                on:click=move |_| {
                                    state.roundtrip_open.set(false);
                                    state.draw_mode.set(DrawMode::Waypoint);
                                }
                            ><IconMapPin /></button>
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.draw_mode.get() == DrawMode::Nogo
                                aria-label="Avoid a circle"
                                on:click=move |_| {
                                    state.roundtrip_open.set(false);
                                    state.draw_mode.set(DrawMode::Nogo);
                                }
                            ><IconBan /></button>
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.draw_mode.get() == DrawMode::NogoPolygon
                                aria-label="Avoid a polygon"
                                on:click=move |_| {
                                    state.draft_polygon.set(Vec::new());
                                    state.roundtrip_open.set(false);
                                    state.draw_mode.set(DrawMode::NogoPolygon);
                                }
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
                            <div class="tool-divider"></div>
                            <button
                                class="tool-btn"
                                title="Zoom to fit route" aria-label="Zoom to fit route"
                                hidden=move || state.route.read().is_none()
                                on:click=fit_route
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

                        // Floating compact Nogo radius pill when Nogo tool is active
                        {move || (state.draw_mode.get() == DrawMode::Nogo).then(|| view! {
                            <div class="nogo-floating-pill">
                                <span class="nogo-pill-icon"><IconBan /></span>
                                <span>"Avoid radius"</span>
                                <input
                                    type="number"
                                    min="10"
                                    max="50000"
                                    step="10"
                                    prop:value=move || format!("{:.0}", state.nogo_radius_m.get())
                                    on:change=move |ev| {
                                        if let Ok(r) = event_target_value(&ev).parse::<f64>() {
                                            state.nogo_radius_m.set(r.clamp(10.0, 50_000.0));
                                        }
                                    }
                                />
                                <span>"m"</span>
                                <button on:click=move |_| state.draw_mode.set(DrawMode::Waypoint)>"Done"</button>
                            </div>
                        })}

                        // Floating polygon drawing pill when NogoPolygon tool is active
                        {move || (state.draw_mode.get() == DrawMode::NogoPolygon).then(|| {
                            let count = state.draft_polygon.get().len();
                            view! {
                                <div class="nogo-floating-pill">
                                    <span class="nogo-pill-icon"><IconPolygon /></span>
                                    <span>{format!("Click vertices ({count} pts)")}</span>
                                    <button
                                        disabled=move || state.draft_polygon.get().len() < 3
                                        on:click=move |_| {
                                            let pts = state.draft_polygon.get_untracked();
                                            if pts.len() >= 3 {
                                                state.push_history();
                                                state.nogo_polygons.update(|list| list.push(NogoPolygon { points: pts }));
                                                state.draft_polygon.set(Vec::new());
                                                state.draw_mode.set(DrawMode::Waypoint);
                                            }
                                        }
                                    >"Finish"</button>
                                    <button on:click=move |_| {
                                        state.draft_polygon.set(Vec::new());
                                        state.draw_mode.set(DrawMode::Waypoint);
                                    }>"Cancel"</button>
                                </div>
                            }
                        })}

                        // Floating street-photo inspection pill when StreetPhoto draw mode is active
                        {move || (state.draw_mode.get() == DrawMode::StreetPhoto).then(|| view! {
                            <div class="nogo-floating-pill">
                                <span class="nogo-pill-icon"><IconCamera /></span>
                                <span>"Click map or route to inspect Panoramax street photo"</span>
                                <button on:click=move |_| state.draw_mode.set(DrawMode::Waypoint)>"Done"</button>
                            </div>
                        })}

                        // Floating Round trip Generator popover
                        {move || state.roundtrip_open.get().then(|| view! {
                            <div class="roundtrip-popover">
                                <div class="roundtrip-head">
                                    <strong>"Round trip"</strong>
                                    <button class="gpx-ref-close" aria-label="Close round trip" on:click=move |_| state.roundtrip_open.set(false)>"×"</button>
                                </div>
                                <p class="hint-sub" style="margin:0 0 8px;">"Start at point A or the center of the map."</p>
                                <div class="roundtrip-fields">
                                    <label>
                                        <span>"Radius (km)"</span>
                                        <input
                                            type="number"
                                            min="0.5"
                                            max="100"
                                            step="0.5"
                                            prop:value=move || format!("{:.1}", state.roundtrip_radius_km.get())
                                            on:change=move |ev| {
                                                if let Ok(v) = event_target_value(&ev).parse::<f64>()
                                                    && v.is_finite()
                                                {
                                                    state.roundtrip_radius_km.set(v.clamp(0.5, 100.0));
                                                }
                                            }
                                        />
                                    </label>
                                    <label>
                                        <span>"Bearing (°)"</span>
                                        <input
                                            type="number"
                                            min="0"
                                            max="359"
                                            step="15"
                                            prop:value=move || format!("{:.0}", state.roundtrip_dir_deg.get())
                                            on:change=move |ev| {
                                                if let Ok(v) = event_target_value(&ev).parse::<f64>()
                                                    && v.is_finite()
                                                {
                                                    state.roundtrip_dir_deg.set(v.rem_euclid(360.0));
                                                }
                                            }
                                        />
                                    </label>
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
                                </div>
                                <button class="primary" style="width:100%;margin-top:8px;" on:click=generate_roundtrip>
                                    "Generate route"
                                </button>
                            </div>
                        })}

                        // Imported GPX / multi-parcours status pill
                        {move || {
                            let segs = state.parcours_segments.get();
                            if state.riding() || segs.is_empty() {
                                return None;
                            }
                            if segs.len() == 1 {
                                let seg = segs[0].clone();
                                let pt_count = seg.points.len();
                                let coords_for_route = seg.coords();
                                Some(view! {
                                    <div class="gpx-ref-pill">
                                        <span class="gpx-ref-dot" style=format!("background:{};", seg.color)></span>
                                        <span class="gpx-ref-name">{format!("{} ({pt_count} pts)", seg.name)}</span>
                                        <button
                                            class="gpx-ref-btn"
                                            title="Create waypoints sampled from this GPX track"
                                            on:click=move |_| {
                                                if state.active_leg.get_untracked().is_some() {
                                                    state.exit_free_leg(true);
                                                }
                                                state.skip_next_route_calc.set(false);
                                                state.push_history();
                                                state.waypoints.set(sample_gpx_waypoints(&coords_for_route, 8));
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
                                            on:click=move |_| state.clear_parcours()
                                        >"×"</button>
                                    </div>
                                }.into_any())
                            } else {
                                let legs = state.free_legs.get();
                                let totals = compute_race_totals(&segs, &legs);
                                Some(view! {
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
                                            on:click=move |_| state.clear_parcours()
                                        >"×"</button>
                                    </div>
                                }.into_any())
                            }
                        }}

                        {move || state.gpx_dragging.get().then(|| view! {
                            <div class="gpx-drop-overlay">
                                <div class="gpx-drop-card">
                                    <IconUpload />
                                    <span>"Drop GPX parcours files or .rd5 tiles here"</span>
                                </div>
                            </div>
                        })}

                        {move || state.loading.get().then(|| view! {
                            <div class="map-loading-pill" role="status">
                                <span class="spinner"></span>
                                "Computing route…"
                            </div>
                        })}

                        {move || state.error.get().map(|err| {
                            let missing_tile = extract_missing_segment(&err).map(ToOwned::to_owned);
                            view! {
                                <div class="map-error-toast" role="alert">
                                    <span class="map-error-msg">{err}</span>
                                    {missing_tile.map(|_| view! {
                                        <button
                                            class="map-error-action"
                                            title="Show installed .rd5 tile boundaries on the map"
                                            on:click=move |_| map_bridge::show_segments_overlay()
                                        >
                                            <IconLayers />
                                            <span>"Show tiles"</span>
                                        </button>
                                    })}
                                    <button
                                        class="map-error-dismiss"
                                        aria-label="Dismiss error"
                                        on:click=move |_| state.error.set(None)
                                    >"×"</button>
                                </div>
                            }
                        })}
                    </div>

                    <ElevationChart state=state tools_open=tools_open>
                        <RouteStats state=state />
                    </ElevationChart>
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

            <ProfileEditorModal state=state wasm_store=wasm_store />
            <PhotoLightboxModal state=state />
        </div>
    }
}

#[component]
fn ShareButton(state: UiState) -> impl IntoView {
    let copy_seq = RwSignal::new(0u64);
    let copy_share_link = move |_| {
        if let Some(win) = web_sys::window()
            && let Ok(href) = win.location().href()
        {
            let clipboard = win.navigator().clipboard();
            if clipboard.is_undefined() || clipboard.is_null() {
                state.error.set(Some("Copy the link from your browser’s address bar.".into()));
                return;
            }
            spawn_local(async move {
                if JsFuture::from(clipboard.write_text(&href)).await.is_err() {
                    state.error.set(Some("Copy the link from your browser’s address bar.".into()));
                    return;
                }
                let seq = copy_seq.try_get_untracked().unwrap_or(0) + 1;
                let _ = copy_seq.try_set(seq);
                state.link_copied.set(true);
                set_timeout(
                    move || {
                        if copy_seq.try_get_untracked() == Some(seq) {
                            state.link_copied.set(false);
                        }
                    },
                    std::time::Duration::from_millis(1800),
                );
            });
        }
    };

    view! {
        <button
            class="nav-share-btn" aria-label="Copy route link"
            class:copied=move || state.link_copied.get()
            title="Copy shareable route link"
            on:click=copy_share_link
        >
            {move || if state.link_copied.get() {
                view! { <IconCheck /> <span>"Copied"</span> }.into_any()
            } else {
                view! { <IconShare /> <span>"Share"</span> }.into_any()
            }}
        </button>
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
}
