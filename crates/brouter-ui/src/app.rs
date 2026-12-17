//! Root Leptos `<App />` with planner navigation, full-bleed Leaflet map,
//! URL hash permalinks, AbortController request cancellation, undo/redo, click-to-insert via-points,
//! drag-and-drop GPX overlay, collapsible planner, and bottom elevation drawer.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::{
    NogoCircle, NogoPolygon, PermalinkState, ProfileSummary, WaypointPt, append_pois_to_url,
    build_roundtrip_url, build_route_url, extract_missing_segment, fetch_profile_source,
    fetch_profiles, fetch_route, fetch_segments, find_via_insert_index, format_permalink_hash,
    parse_permalink_hash, parse_roundtrip_geojson, trigger_blob_download,
};
use crate::components::elevation_chart::ElevationChart;
use crate::components::explore_panel::{PhotoLightboxModal, inspect_street_photo_at};
use crate::components::icons::{
    IconBan, IconCamera, IconCheck, IconDownload, IconFit, IconLayers, IconLoop, IconMapPin,
    IconPolygon, IconRedo, IconRoute, IconSettings, IconShare, IconTrash, IconUndo, IconUpload,
};
use crate::components::parcours_panel::import_gpx_files;
use crate::components::profile_editor::ProfileEditorModal;
use crate::components::search_box::SearchBox;
use crate::components::sidebar::{Sidebar, format_distance, format_duration, format_thousands};
use crate::map_bridge;
use crate::parcours::{SavedFreeLeg, compute_race_totals};
use crate::state::{DrawMode, EngineBackend, RouteColorMode, SidebarTab, UiState};
use crate::wasm_engine::WasmRouterStore;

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

/// Curated profiles exposed in the web application (ordered by default preference).
pub const WEB_PROFILES: &[&str] = &["tretvieh", "fastbike", "gravel"];

fn filter_web_profiles(list: Vec<ProfileSummary>) -> Vec<ProfileSummary> {
    WEB_PROFILES
        .iter()
        .filter_map(|&wanted| list.iter().find(|p| p.name == wanted).cloned())
        .collect()
}

fn offline_fallback_profiles() -> Vec<ProfileSummary> {
    WEB_PROFILES
        .iter()
        .map(|&name| ProfileSummary {
            name: name.to_owned(),
            model: String::new(),
            valid_for_bikes: true,
            valid_for_cars: false,
            valid_for_foot: false,
            params: Vec::new(),
        })
        .collect()
}

#[component]
pub fn App() -> impl IntoView {
    let state = UiState::new();
    let tools_open = RwSignal::new(false);
    let wasm_store = StoredValue::new_local(WasmRouterStore::new());
    let request_seq = RwSignal::new(0u64);
    let active_abort = StoredValue::new_local(Option::<web_sys::AbortController>::None);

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

    // Global keyboard shortcuts: Ctrl/Cmd+Z for Undo, Ctrl/Cmd+Shift+Z or Ctrl+Y for Redo
    Effect::new(move |_| {
        let Some(win) = web_sys::window() else {
            return;
        };
        let cb = Closure::<dyn Fn(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
            if ev.key() == "Escape" {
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
                    tools_open.set(false);
                    return;
                }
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
            if !mod_key || state.draw_mode.get_untracked() == DrawMode::Locked {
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
        let _ = win.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref());
        cb.forget();
    });

    // Fetch profiles & installed .rd5 segments on startup (falls back to embedded profiles offline)
    Effect::new(move |_| {
        let preferred = permalink_profile.clone();
        spawn_local(async move {
            match fetch_profiles().await {
                Ok(list) if !list.is_empty() => {
                    let filtered = filter_web_profiles(list);
                    let catalog = if filtered.is_empty() {
                        offline_fallback_profiles()
                    } else {
                        filtered
                    };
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
            move |lon, lat| match state.draw_mode.get_untracked() {
                DrawMode::Locked => {}
                DrawMode::Waypoint => {
                    state.add_waypoint_point(lon, lat);
                }
                DrawMode::Nogo => {
                    state.push_history();
                    let radius = state.nogo_radius_m.get_untracked();
                    state
                        .nogos
                        .update(|v| v.push(NogoCircle { lon, lat, radius }));
                }
                DrawMode::NogoPolygon => {
                    state.draft_polygon.update(|v| v.push((lon, lat)));
                }
                DrawMode::StreetPhoto => {
                    inspect_street_photo_at(state, lon, lat);
                }
            },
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
            move |lon, lat| match state.draw_mode.get_untracked() {
                DrawMode::Locked => {}
                DrawMode::Waypoint => {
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
                }
                DrawMode::Nogo => {
                    state.push_history();
                    let radius = state.nogo_radius_m.get_untracked();
                    state
                        .nogos
                        .update(|v| v.push(NogoCircle { lon, lat, radius }));
                }
                DrawMode::NogoPolygon => {
                    state.draft_polygon.update(|v| v.push((lon, lat)));
                }
                DrawMode::StreetPhoto => {
                    inspect_street_photo_at(state, lon, lat);
                }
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
        map_bridge::register_enrichment_callbacks(
            move |lon, lat| {
                state.insert_via_point_smart(lon, lat);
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
            state.draw_mode.get() == DrawMode::Locked,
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
        let photos = state.photos.get();
        map_bridge::sync_photos(&photos);
    });
    Effect::new(move |_| {
        let report = state.weather_report.get();
        let tz = state.tz_offset_east_min.get();
        map_bridge::sync_weather(report.as_ref(), tz);
    });
    // A successful reroute replaces Some(route) directly. All projected
    // distances and wind bearings belong to the previous geometry.
    Effect::new(move |_| {
        if state.route.read().is_none() && state.draw_mode.get_untracked() == DrawMode::Locked {
            state.draw_mode.set(DrawMode::Waypoint);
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
        let route = state.route.get();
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
        let _local_segs = state.local_segments.get();

        // Skip redundant recalculation immediately after committing a freshly generated roundtrip
        if state.skip_next_route_calc.get_untracked() {
            state.skip_next_route_calc.set(false);
            return;
        }

        // Abort any previous in-flight HTTP request so server cancels worker immediately
        active_abort.update_value(|prev| {
            if let Some(ctrl) = prev.take() {
                ctrl.abort();
            }
        });

        let seq = request_seq.get_untracked() + 1;
        request_seq.set(seq);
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
                active_abort.set_value(controller);
                state.loading.set(true);

                spawn_local(async move {
                    let res = fetch_route(&url, signal.as_ref()).await;
                    if request_seq.get_untracked() != seq {
                        return;
                    }
                    active_abort.set_value(None);
                    state.loading.set(false);
                    match res {
                        Ok(route) => {
                            state.error.set(None);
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
                });
            }
            EngineBackend::LocalWasm => {
                state.loading.set(true);
                spawn_local(async move {
                    let source_res = if let Some(cached) =
                        wasm_store.with_value(|s| s.resolve_profile_source(&prof))
                    {
                        Ok(cached)
                    } else {
                        match fetch_profile_source(&prof).await {
                            Ok(src) => {
                                wasm_store
                                    .update_value(|s| s.cache_profile_source(prof.clone(), src.clone()));
                                Ok(src)
                            }
                            Err(e) => Err(format!(
                                "Profile `{prof}` is not embedded for offline WASM mode and could not be fetched ({e}). Switch to tretvieh/fastbike/gravel."
                            )),
                        }
                    };
                    if request_seq.get_untracked() != seq {
                        return;
                    }
                    let res = source_res.and_then(|src| {
                        wasm_store.with_value(|s| {
                            s.route_local(&wpts, &nogos, &polys, &src, &ov, alt, None)
                        })
                    });
                    state.loading.set(false);
                    match res {
                        Ok(bundle) => {
                            state.error.set(None);
                            state.local_exports.set(Some(bundle.exports));
                            if let Some(key) = active_leg_key {
                                let r_clone = bundle.route.clone();
                                state.free_legs.update(|legs| {
                                    if let Some(entry) = legs.get_mut(&key) {
                                        entry.route = Some(r_clone);
                                        entry.error = None;
                                    }
                                });
                            }
                            state.route.set(Some(bundle.route));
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
                });
            }
        }
    });

    let load_dropped_files = move |files: web_sys::FileList| {
        let mut rd5_files = Vec::new();
        let mut gpx_files = Vec::new();
        for i in 0..files.length() {
            if let Some(file) = files.get(i) {
                if file.name().to_ascii_lowercase().ends_with(".rd5") {
                    rd5_files.push(file);
                } else {
                    gpx_files.push(file);
                }
            }
        }

        if !rd5_files.is_empty() {
            let upload_gen = state.wasm_upload_gen.get_untracked();
            let backend_gen = state.backend_user_gen.get_untracked();
            spawn_local(async move {
                let mut loaded_any = false;
                for file in rd5_files {
                    let name = file.name();
                    let Ok(buf) = JsFuture::from(file.array_buffer()).await else {
                        state
                            .error
                            .set(Some(format!("Could not read .rd5 file {name}")));
                        continue;
                    };
                    if state.wasm_upload_gen.get_untracked() != upload_gen {
                        return;
                    }
                    let bytes = js_sys::Uint8Array::new(&buf).to_vec();
                    let mut res = Err(String::new());
                    wasm_store.update_value(|s| {
                        res = s.insert_rd5(&name, bytes);
                    });
                    match res {
                        Ok(_) => loaded_any = true,
                        Err(e) => state.error.set(Some(e)),
                    }
                }
                if loaded_any && state.wasm_upload_gen.get_untracked() == upload_gen {
                    let segs = wasm_store.with_value(|s| s.list_segments());
                    state.local_segments.set(segs);
                    if state.backend_user_gen.get_untracked() == backend_gen {
                        state.engine_backend.set(EngineBackend::LocalWasm);
                    }
                    state.error.set(None);
                }
            });
        }

        if !gpx_files.is_empty() {
            import_gpx_files(gpx_files, state, true);
        }
    };

    let generate_roundtrip = move |_| {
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

        active_abort.update_value(|prev| {
            if let Some(ctrl) = prev.take() {
                ctrl.abort();
            }
        });
        let seq = request_seq.get_untracked() + 1;
        request_seq.set(seq);
        state.loading.set(true);
        state.error.set(None);

        match backend {
            EngineBackend::Server => {
                let url = build_roundtrip_url(
                    &start, radius_km, dir_deg, loop_pts, &nogos, &polys, &prof, &ov, alt,
                );
                let controller = web_sys::AbortController::new().ok();
                let signal = controller.as_ref().map(|c| c.signal());
                active_abort.set_value(controller);
                spawn_local(async move {
                    let mut req = gloo_net::http::Request::get(&url);
                    if let Some(sig) = signal.as_ref() {
                        req = req.abort_signal(Some(sig));
                    }
                    let res = async {
                        let resp = req.send().await.map_err(|e| format!("network error: {e}"))?;
                        let text = resp.text().await.map_err(|e| format!("read error: {e}"))?;
                        if !resp.ok() {
                            return Err(text.trim().to_owned());
                        }
                        parse_roundtrip_geojson(&text)
                    }
                    .await;
                    if request_seq.get_untracked() != seq {
                        return;
                    }
                    active_abort.set_value(None);
                    state.loading.set(false);
                    match res {
                        Ok((route, wpts)) => {
                            state.error.set(None);
                            let coords_fit = route.coords_json.clone();
                            state.local_exports.set(None);
                            state.route.set(Some(route));
                            if wpts.len() >= 2 {
                                state.push_history();
                                state.skip_next_route_calc.set(true);
                                state.waypoints.set(wpts);
                            }
                            map_bridge::fit_route(&coords_fit);
                            state.roundtrip_open.set(false);
                        }
                        Err(e) => state.error.set(Some(e)),
                    }
                });
            }
            EngineBackend::LocalWasm => {
                spawn_local(async move {
                    let source_res = if let Some(cached) =
                        wasm_store.with_value(|s| s.resolve_profile_source(&prof))
                    {
                        Ok(cached)
                    } else {
                        match fetch_profile_source(&prof).await {
                            Ok(src) => {
                                wasm_store
                                    .update_value(|s| s.cache_profile_source(prof.clone(), src.clone()));
                                Ok(src)
                            }
                            Err(e) => Err(e),
                        }
                    };
                    if request_seq.get_untracked() != seq {
                        return;
                    }
                    let res = source_res.and_then(|src| {
                        wasm_store.with_value(|s| {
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
                    });
                    state.loading.set(false);
                    match res {
                        Ok(bundle) => {
                            let coords_fit = bundle.route.coords_json.clone();
                            state.error.set(None);
                            state.local_exports.set(Some(bundle.exports));
                            state.route.set(Some(bundle.route));
                            if let Some(loop_wpts) = bundle.loop_waypoints {
                                state.push_history();
                                state.skip_next_route_calc.set(true);
                                state.waypoints.set(loop_wpts);
                            }
                            map_bridge::fit_route(&coords_fit);
                            state.roundtrip_open.set(false);
                        }
                        Err(e) => state.error.set(Some(e)),
                    }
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
                    {move || state.route.read().is_none().then(|| view! { <ShareButton state=state /> })}
                </Sidebar>
                <main class="main-pane" inert=move || state.ride_tab.get().is_some()>
                    <div
                        class="map-wrap"
                        on:dragover=move |ev: web_sys::DragEvent| {
                            ev.prevent_default();
                            if !state.gpx_dragging.get_untracked() {
                                state.gpx_dragging.set(true);
                            }
                        }
                        on:dragleave=move |_| {
                            state.gpx_dragging.set(false);
                        }
                        on:drop=move |ev: web_sys::DragEvent| {
                            ev.prevent_default();
                            state.gpx_dragging.set(false);
                            if let Some(dt) = ev.data_transfer()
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

                        // Floating address & coordinate search control (Photon + Nominatim + offline lat,lon)
                        <div class="map-search">
                            <button class="planner-launch" node_ref=planner_launch aria-label="Open planner"
                                aria-controls="planner" aria-expanded=move || state.sidebar_open.get().to_string()
                                hidden=move || state.sidebar_open.get()
                                on:click=move |_| state.sidebar_open.set(true)
                            >
                                <img src="assets/mark.svg" width="38" height="31" alt="BRouter.rs" />
                                "Planner"
                                <IconRoute />
                            </button>
                            <SearchBox state=state />
                        </div>

                        <div class="map-history" role="group" aria-label="History"
                            hidden=move || state.draw_mode.get() == DrawMode::Locked || (state.undo_stack.read().is_empty() && state.redo_stack.read().is_empty())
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
                            hidden=move || state.draw_mode.get() != DrawMode::Locked
                            on:click=fit_route
                        ><IconFit />"Fit route"</button>

                        // On phones, keep the same tools in a labelled list. Dismissing it
                        // by tapping outside must not drop a waypoint on the map.
                        <div class="tools-backdrop" hidden=move || !tools_open.get()
                            on:click=move |_| tools_open.set(false)
                        ></div>
                        <button hidden=move || state.draw_mode.get() == DrawMode::Locked class="tools-toggle" aria-controls="map-tools"
                            aria-expanded=move || tools_open.get().to_string()
                            on:click=move |_| tools_open.update(|open| *open = !*open)
                        ><IconSettings />"Tools"</button>
                        <div hidden=move || state.draw_mode.get() == DrawMode::Locked class="map-toolbar" id="map-tools" role="group" aria-label="Map tools"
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
                                aria-label="Plan a round trip"
                                on:click=move |_| {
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
                                    if state.active_leg.get_untracked().is_some() {
                                        state.waypoints.update(|v| {
                                            if v.len() > 2 {
                                                let end = v.pop().unwrap();
                                                v.truncate(1);
                                                v.push(end);
                                            }
                                        });
                                        state.nogos.set(Vec::new());
                                        state.nogo_polygons.set(Vec::new());
                                        state.draft_polygon.set(Vec::new());
                                    } else {
                                        state.waypoints.set(Vec::new());
                                        state.nogos.set(Vec::new());
                                        state.nogo_polygons.set(Vec::new());
                                        state.draft_polygon.set(Vec::new());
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
                            if segs.is_empty() {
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
                        <RouteActions state=state />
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
                state.link_copied.set(true);
                let win_clone = win.clone();
                let cb = Closure::once(move || {
                    state.link_copied.set(false);
                });
                let _ = win_clone
                    .set_timeout_with_callback_and_timeout_and_arguments_0(
                        cb.as_ref().unchecked_ref(),
                        1800,
                    );
                cb.forget();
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

#[component]
fn RouteActions(state: UiState) -> impl IntoView {
    view! {
        {move || state.route.with(|route| route.as_ref().map(|r| {
            let wpts = state.waypoints.get();
            let nogos = state.nogos.get();
            let polys = state.nogo_polygons.get();
            let prof = state.active_profile_name();
            let ov = state.param_overrides.get();
            let alt = state.alternative_idx.get();
            let is_local = state.engine_backend.get() == EngineBackend::LocalWasm;
            let pinned = state.pinned_pois.get();
            let gpx_url = append_pois_to_url(
                build_route_url(&wpts, &nogos, &polys, &prof, &ov, alt, "gpx", 3),
                &pinned,
            );
            view! {
                <div class="nav-stats">
                    <span class="nav-stat-strong"><small>"Distance"</small>{format_distance(r.distance_m)}</span>
                    <span class="nav-duration"><small>"Est. time"</small>{format_duration(r.total_time_s)}</span>
                    <span class="nav-ascent"><small>"Ascent"</small>{format!("+{} m", format_thousands(r.filtered_ascend_m))}</span>
                    {if is_local {
                        view! {
                            <button
                                class="nav-export-btn"
                                title="Download GPX track (Offline WASM)"
                                on:click=move |_| {
                                    if let Some(exp) = state.local_exports.get_untracked() {
                                        let pois = state.pinned_pois.get_untracked();
                                        trigger_blob_download("route.gpx", "application/gpx+xml", &exp.gpx_with_pois(&pois));
                                    }
                                }
                            >
                                <IconDownload />
                                <span>"GPX"</span>
                            </button>
                        }.into_any()
                    } else {
                        view! {
                            <a class="nav-export-btn" href=gpx_url download="route.gpx" title="Download GPX track">
                                <IconDownload />
                                <span>"GPX"</span>
                            </a>
                        }.into_any()
                    }}
                </div>
            }
        }))}
        <ShareButton state=state />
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
            "vm-forum-liegerad-schnell",
            "vm-forum-velomobil-schnell",
        ]
        .into_iter()
        .map(|name| ProfileSummary {
            name: name.to_owned(),
            model: "StdModel".into(),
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
        assert_eq!(filtered, vec!["tretvieh", "fastbike", "gravel"]);
    }
}
