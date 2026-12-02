//! Root Leptos `<App />` with BRouter-web inspired dark top navbar, full-bleed Leaflet map,
//! URL hash permalinks, AbortController request cancellation, undo/redo, click-to-insert via-points,
//! drag-and-drop GPX overlay, collapsible right tabbed panel, and bottom elevation drawer.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::{
    NogoCircle, NogoPolygon, PermalinkState, ProfileSummary, WaypointPt, build_roundtrip_url,
    build_route_url, extract_missing_segment, fetch_profile_source, fetch_profiles, fetch_route,
    fetch_segments, find_via_insert_index, format_permalink_hash, parse_gpx_coords,
    parse_permalink_hash, parse_roundtrip_geojson, reverse_waypoints, trigger_blob_download,
};
use crate::components::elevation_chart::ElevationChart;
use crate::components::icons::{
    BrandLogo, IconBan, IconBike, IconCar, IconCheck, IconCompass, IconDownload, IconElevation,
    IconFit, IconFoot, IconLayers, IconLoop, IconMapPin, IconPanelRight, IconPolygon, IconRedo,
    IconReverse, IconShare, IconTrash, IconUndo, IconUpload,
};
use crate::components::profile_editor::ProfileEditorModal;
use crate::components::search_box::SearchBox;
use crate::components::sidebar::{Sidebar, format_distance, format_duration, format_thousands};
use crate::map_bridge;
use crate::state::{DrawMode, EngineBackend, ReferenceTrack, RouteColorMode, UiState};
use crate::wasm_engine::WasmRouterStore;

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

fn offline_fallback_profiles() -> Vec<ProfileSummary> {
    [
        ("trekking", true, false, false),
        ("fastbike", true, false, false),
        ("gravel", true, false, false),
        ("mtb", true, false, false),
        ("shortest", true, true, true),
    ]
    .into_iter()
    .map(|(name, bike, car, foot)| ProfileSummary {
        name: name.to_owned(),
        model: String::new(),
        valid_for_bikes: bike,
        valid_for_cars: car,
        valid_for_foot: foot,
        params: Vec::new(),
    })
    .collect()
}

#[component]
pub fn App() -> impl IntoView {
    let state = UiState::new();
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
    if let Some(view) = initial_permalink.map_view {
        state.map_view.set(Some(view));
    }

    // Start with sidebar collapsed on narrow mobile screens so map is immediately full-screen
    if let Some(win) = web_sys::window()
        && let Ok(w) = win.inner_width()
        && w.as_f64().is_some_and(|px| px <= 768.0)
    {
        state.sidebar_open.set(false);
    }

    // Global keyboard shortcuts: Ctrl/Cmd+Z for Undo, Ctrl/Cmd+Shift+Z or Ctrl+Y for Redo
    Effect::new(move |_| {
        let Some(win) = web_sys::window() else {
            return;
        };
        let cb = Closure::<dyn Fn(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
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
            if !mod_key {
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
                    if let Some(ref linked) = preferred {
                        if !list.iter().any(|p| p.name == *linked) {
                            // Keep linked custom/non-catalog profile active instead of silently rewriting it
                            state.custom_profile_id.set(Some(linked.clone()));
                        }
                    } else if !list.iter().any(|p| p.name == "trekking")
                        && let Some(first) = list.first()
                    {
                        state.selected_profile.set(first.name.clone());
                    }
                    state.profiles.set(list);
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
    let init_view = initial_permalink
        .map_view
        .map(|(z, lat, lon)| (lat, lon, z));
    Effect::new(move |_| {
        map_bridge::init_map(
            "brouter-map",
            move |lon, lat| match state.draw_mode.get_untracked() {
                DrawMode::Waypoint => {
                    state.push_history();
                    state.waypoints.update(|v| v.push(WaypointPt::new(lon, lat)));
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
            },
            move |idx, lon, lat| {
                state.push_history();
                state.waypoints.update(|v| {
                    if let Some(wp) = v.get_mut(idx) {
                        wp.lon = lon;
                        wp.lat = lat;
                    }
                });
            },
            move |idx| {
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
            },
            move |zoom, lat, lon| {
                state.map_view.set(Some((zoom, lat, lon)));
            },
            init_view,
        );
    });

    // Sync waypoints, nogos, polygons, active segments, and reference track to Leaflet
    Effect::new(move |_| {
        let wpts = state.waypoints.get();
        map_bridge::sync_waypoints(&wpts);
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
    Effect::new(move |_| match state.reference_track.get() {
        Some(track) => map_bridge::sync_reference_track(&track.coords, true),
        None => map_bridge::sync_reference_track(&[], false),
    });

    // Sync URL hash permalink cleanly via history.replaceState (serializing active custom profile ID too)
    Effect::new(move |_| {
        let hash = format_permalink_hash(&PermalinkState {
            map_view: state.map_view.get(),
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
                            state.route.set(Some(route));
                        }
                        Err(err) => {
                            state.route.set(None);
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
                                "Profile `{prof}` is not embedded for offline WASM mode and could not be fetched ({e}). Switch to trekking/fastbike/gravel/mtb/shortest."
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
                            state.route.set(Some(bundle.route));
                        }
                        Err(err) => {
                            state.route.set(None);
                            state.local_exports.set(None);
                            state.error.set(Some(err));
                        }
                    }
                });
            }
        }
    });

    let load_dropped_file = move |file: web_sys::File| {
        let name = file.name();
        if name.to_ascii_lowercase().ends_with(".rd5") {
            let upload_gen = state.wasm_upload_gen.get_untracked();
            let backend_gen = state.backend_user_gen.get_untracked();
            spawn_local(async move {
                let Ok(buf) = JsFuture::from(file.array_buffer()).await else {
                    state
                        .error
                        .set(Some(format!("Could not read .rd5 file {name}")));
                    return;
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
                    Ok(_) => {
                        let segs = wasm_store.with_value(|s| s.list_segments());
                        state.local_segments.set(segs);
                        if state.backend_user_gen.get_untracked() == backend_gen {
                            state.engine_backend.set(EngineBackend::LocalWasm);
                        }
                        state.error.set(None);
                    }
                    Err(e) => state.error.set(Some(e)),
                }
            });
            return;
        }
        spawn_local(async move {
            let Ok(val) = JsFuture::from(file.text()).await else {
                state
                    .error
                    .set(Some(format!("Could not read GPX file {name}")));
                return;
            };
            let Some(text) = val.as_string() else {
                return;
            };
            let coords = parse_gpx_coords(&text);
            if coords.len() < 2 {
                state.error.set(Some(format!(
                    "No GPX track/route points found in {name}"
                )));
                return;
            }
            state.error.set(None);
            state
                .reference_track
                .set(Some(ReferenceTrack { name, coords }));
        });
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
            .unwrap_or_else(|| WaypointPt::new(8.68, 50.05));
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

    let copy_share_link = move |_| {
        if let Some(win) = web_sys::window()
            && let Ok(href) = win.location().href()
        {
            let clipboard = win.navigator().clipboard();
            let _ = clipboard.write_text(&href);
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
        }
    };

    let gpx_input_ref = NodeRef::<leptos::html::Input>::new();

    view! {
        <div class="app-shell">
            // Classic BRouter-web compact dark top navbar with crisp geometric brand mark
            <header class="topbar">
                <div class="topbar-left">
                    <div class="brand-lockup">
                        <BrandLogo />
                        <span class="brand-name">"BRouter"</span>
                        <span class="brand-sub">".rs"</span>
                    </div>

                    <div class="nav-profile-wrap">
                        <span class="nav-profile-icon">
                            {move || {
                                let sel = state.selected_profile.get();
                                let meta = state.profiles.get().into_iter().find(|p| p.name == sel);
                                match meta {
                                    Some(p) if p.valid_for_bikes => view! { <IconBike /> }.into_any(),
                                    Some(p) if p.valid_for_cars => view! { <IconCar /> }.into_any(),
                                    Some(p) if p.valid_for_foot => view! { <IconFoot /> }.into_any(),
                                    _ => view! { <IconCompass /> }.into_any(),
                                }
                            }}
                        </span>
                        <select
                            class="nav-profile-select"
                            aria-label="Routing Profile"
                            prop:value=move || state.selected_profile.get()
                            on:change=move |ev| {
                                let v = event_target_value(&ev);
                                state.selected_profile.set(v);
                                state.custom_profile_id.set(None);
                                state.param_overrides.update(|m| m.clear());
                            }
                        >
                            <For
                                each=move || state.profiles.get()
                                key=|p| p.name.clone()
                                children=move |p| {
                                    let mode = if p.valid_for_bikes {
                                        "Bike"
                                    } else if p.valid_for_cars {
                                        "Car"
                                    } else if p.valid_for_foot {
                                        "Foot"
                                    } else {
                                        "Other"
                                    };
                                    let label = format!("{} ({mode})", p.name);
                                    let val = p.name.clone();
                                    let val_sel = p.name.clone();
                                    view! {
                                        <option
                                            value=val
                                            selected=move || state.selected_profile.get() == val_sel
                                        >{label}</option>
                                    }
                                }
                            />
                        </select>
                    </div>

                    <div class="nav-alt-group" role="group" aria-label="Alternative Route">
                        {(0u8..=3).map(|idx| {
                            let label = if idx == 0 { "Original".to_owned() } else { format!("Alt {idx}") };
                            view! {
                                <button
                                    class="nav-alt-btn"
                                    class:active=move || state.alternative_idx.get() == idx
                                    on:click=move |_| state.alternative_idx.set(idx)
                                >{label}</button>
                            }
                        }).collect_view()}
                    </div>
                </div>

                <div class="topbar-right">
                    {move || state.loading.get().then(|| view! {
                        <span class="nav-spinner-pill">
                            <span class="spinner"></span>
                            "Routing…"
                        </span>
                    })}

                    {move || state.route.get().map(|r| {
                        let wpts = state.waypoints.get();
                        let nogos = state.nogos.get();
                        let polys = state.nogo_polygons.get();
                        let prof = state.active_profile_name();
                        let ov = state.param_overrides.get();
                        let alt = state.alternative_idx.get();
                        let is_local = state.engine_backend.get() == EngineBackend::LocalWasm;
                        let gpx_url = build_route_url(&wpts, &nogos, &polys, &prof, &ov, alt, "gpx", 3);
                        view! {
                            <div class="nav-stats">
                                <span class="nav-stat-strong">{format_distance(r.distance_m)}</span>
                                <span class="nav-sep">"·"</span>
                                <span>{format_duration(r.total_time_s)}</span>
                                <span class="nav-sep">"·"</span>
                                <span>{format!("↗ +{} m", format_thousands(r.filtered_ascend_m))}</span>
                                {if is_local {
                                    view! {
                                        <button
                                            class="nav-export-btn"
                                            title="Download GPX track (Offline WASM)"
                                            on:click=move |_| {
                                                if let Some(exp) = state.local_exports.get_untracked() {
                                                    trigger_blob_download("route.gpx", "application/gpx+xml", &exp.gpx());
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
                    })}

                    <button
                        class="nav-share-btn"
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

                    <button
                        class="nav-panel-btn"
                        class:active=move || state.sidebar_open.get()
                        on:click=move |_| {
                            state.sidebar_open.update(|o| *o = !*o);
                            map_bridge::invalidate_size();
                        }
                    >
                        <IconPanelRight />
                        <span>"Panels"</span>
                    </button>
                </div>
            </header>

            // Main workspace: full-bleed map + bottom elevation drawer + collapsible right sidebar
            <div class="workspace">
                <main class="main-pane">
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
                                && let Some(file) = files.get(0)
                            {
                                load_dropped_file(file);
                            }
                        }
                    >
                        <div id="brouter-map"></div>

                        // Hidden file input for GPX reference import button
                        <input
                            type="file"
                            accept=".gpx,.rd5,application/gpx+xml,text/xml"
                            style="display:none"
                            node_ref=gpx_input_ref
                            on:change=move |ev| {
                                if let Some(target) = ev.target()
                                    && let Some(input) = target.dyn_ref::<web_sys::HtmlInputElement>()
                                    && let Some(files) = input.files()
                                    && let Some(file) = files.get(0)
                                {
                                    load_dropped_file(file);
                                    input.set_value("");
                                }
                            }
                        />

                        // Floating address & coordinate search control (Photon + Nominatim + offline lat,lon)
                        <SearchBox state=state />

                        // Floating left-edge vertical Leaflet-style toolbar with pure Rust SVG icons
                        <div class="map-toolbar">
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.draw_mode.get() == DrawMode::Waypoint
                                title="Draw Waypoints (click map to add, click route line to insert via-point)"
                                on:click=move |_| state.draw_mode.set(DrawMode::Waypoint)
                            ><IconMapPin /></button>
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.draw_mode.get() == DrawMode::Nogo
                                title="Draw No-Go Circle (click map to block)"
                                on:click=move |_| state.draw_mode.set(DrawMode::Nogo)
                            ><IconBan /></button>
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.draw_mode.get() == DrawMode::NogoPolygon
                                title="Draw No-Go Polygon (click vertices on map)"
                                on:click=move |_| {
                                    state.draft_polygon.set(Vec::new());
                                    state.draw_mode.set(DrawMode::NogoPolygon);
                                }
                            ><IconPolygon /></button>
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.roundtrip_open.get()
                                title="Generate Roundtrip Loop"
                                on:click=move |_| state.roundtrip_open.update(|o| *o = !*o)
                            ><IconLoop /></button>
                            <div class="tool-divider"></div>
                            <button
                                class="tool-btn"
                                title="Undo (Ctrl+Z)"
                                disabled=move || state.undo_stack.get().is_empty()
                                on:click=move |_| state.undo()
                            ><IconUndo /></button>
                            <button
                                class="tool-btn"
                                title="Redo (Ctrl+Shift+Z)"
                                disabled=move || state.redo_stack.get().is_empty()
                                on:click=move |_| state.redo()
                            ><IconRedo /></button>
                            <div class="tool-divider"></div>
                            <button
                                class="tool-btn"
                                title="Reverse route"
                                on:click=move |_| {
                                    state.push_history();
                                    state.waypoints.update(|v| reverse_waypoints(v));
                                }
                            ><IconReverse /></button>
                            <button
                                class="tool-btn"
                                title="Zoom to fit route"
                                on:click=move |_| {
                                    if let Some(r) = state.route.get_untracked() {
                                        map_bridge::fit_route(&r.coords_json);
                                    }
                                }
                            ><IconFit /></button>
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.elevation_open.get()
                                title="Toggle elevation profile"
                                on:click=move |_| {
                                    state.elevation_open.update(|o| *o = !*o);
                                    map_bridge::invalidate_size();
                                }
                            ><IconElevation /></button>
                            <button
                                class="tool-btn"
                                class:tool-active=move || state.reference_track.get().is_some()
                                title="Import GPX overlay or local .rd5 tile (or drag & drop onto map)"
                                on:click=move |_| {
                                    if let Some(el) = gpx_input_ref.get() {
                                        el.click();
                                    }
                                }
                            ><IconUpload /></button>
                            <div class="tool-divider"></div>
                            <button
                                class="tool-btn tool-danger"
                                title="Clear waypoints & nogos"
                                on:click=move |_| {
                                    state.push_history();
                                    state.waypoints.set(Vec::new());
                                    state.nogos.set(Vec::new());
                                    state.nogo_polygons.set(Vec::new());
                                    state.draft_polygon.set(Vec::new());
                                    state.route.set(None);
                                    state.local_exports.set(None);
                                    state.error.set(None);
                                }
                            ><IconTrash /></button>
                        </div>

                        // Floating compact Nogo radius pill when Nogo tool is active
                        {move || (state.draw_mode.get() == DrawMode::Nogo).then(|| view! {
                            <div class="nogo-floating-pill">
                                <span class="nogo-pill-icon"><IconBan /></span>
                                <span>"Click map to place nogo · Radius:"</span>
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

                        // Floating Roundtrip Loop Generator popover
                        {move || state.roundtrip_open.get().then(|| view! {
                            <div class="roundtrip-popover" on:click=|ev| ev.stop_propagation()>
                                <div class="roundtrip-head">
                                    <strong>"Roundtrip Loop"</strong>
                                    <button class="gpx-ref-close" on:click=move |_| state.roundtrip_open.set(false)>"×"</button>
                                </div>
                                <p class="hint-sub" style="margin:0 0 8px;">"Starts at waypoint A (or map center)."</p>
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
                                        <span>"Shape pts"</span>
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
                                    "Generate Loop"
                                </button>
                            </div>
                        })}

                        // Imported GPX reference track pill
                        {move || state.reference_track.get().map(|track| {
                            let pt_count = track.coords.len();
                            let coords_for_route = track.coords.clone();
                            view! {
                                <div class="gpx-ref-pill">
                                    <span class="gpx-ref-dot"></span>
                                    <span class="gpx-ref-name">{format!("{} ({pt_count} pts)", track.name)}</span>
                                    <button
                                        class="gpx-ref-btn"
                                        title="Create waypoints sampled from this GPX track"
                                        on:click=move |_| {
                                            state.push_history();
                                            state.waypoints.set(sample_gpx_waypoints(&coords_for_route, 8));
                                        }
                                    >"Route"</button>
                                    <button
                                        class="gpx-ref-close"
                                        title="Remove reference overlay"
                                        on:click=move |_| state.reference_track.set(None)
                                    >"×"</button>
                                </div>
                            }
                        })}

                        {move || state.gpx_dragging.get().then(|| view! {
                            <div class="gpx-drop-overlay">
                                <div class="gpx-drop-card">
                                    <IconUpload />
                                    <span>"Drop .gpx file to overlay reference track"</span>
                                </div>
                            </div>
                        })}

                        {move || state.loading.get().then(|| view! {
                            <div class="map-loading-pill">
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

                    <ElevationChart state=state />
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

                <Sidebar state=state wasm_store=wasm_store />
            </div>

            <ProfileEditorModal state=state wasm_store=wasm_store />
        </div>
    }
}
