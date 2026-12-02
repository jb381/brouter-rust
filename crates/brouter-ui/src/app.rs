//! Root Leptos `<App />` with BRouter-web inspired dark top navbar, full-bleed Leaflet map,
//! URL hash permalinks, AbortController request cancellation, undo/redo, click-to-insert via-points,
//! drag-and-drop GPX overlay, collapsible right tabbed panel, and bottom elevation drawer.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::{
    NogoCircle, PermalinkState, WaypointPt, build_route_url, extract_missing_segment,
    fetch_profiles, fetch_route, fetch_segments, find_via_insert_index, format_permalink_hash,
    parse_gpx_coords, parse_permalink_hash,
};
use crate::components::elevation_chart::ElevationChart;
use crate::components::icons::{
    BrandLogo, IconBan, IconBike, IconCar, IconCheck, IconCompass, IconDownload, IconElevation,
    IconFit, IconFoot, IconLayers, IconMapPin, IconPanelRight, IconRedo, IconReverse, IconShare,
    IconTrash, IconUndo, IconUpload,
};
use crate::components::profile_editor::ProfileEditorModal;
use crate::components::search_box::SearchBox;
use crate::components::sidebar::{Sidebar, format_distance, format_duration, format_thousands};
use crate::map_bridge;
use crate::state::{DrawMode, ReferenceTrack, RouteColorMode, UiState};

fn sample_gpx_waypoints(coords: &[(f64, f64)], max_pts: usize) -> Vec<WaypointPt> {
    if coords.is_empty() {
        return Vec::new();
    }
    if coords.len() <= max_pts {
        return coords
            .iter()
            .map(|&(lon, lat)| WaypointPt { lon, lat })
            .collect();
    }
    let steps = max_pts.saturating_sub(1).max(1);
    let mut out = Vec::with_capacity(max_pts);
    for i in 0..max_pts {
        let idx = i * (coords.len() - 1) / steps;
        let (lon, lat) = coords[idx];
        out.push(WaypointPt { lon, lat });
    }
    out
}

#[component]
pub fn App() -> impl IntoView {
    let state = UiState::new();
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
    if let Some(prof) = initial_permalink.profile {
        state.selected_profile.set(prof);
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

    // Fetch profiles & installed .rd5 segments on startup
    Effect::new(move |_| {
        let preferred = permalink_profile.clone();
        spawn_local(async move {
            if let Ok(list) = fetch_profiles().await {
                let wanted = preferred.as_deref().unwrap_or("trekking");
                if !list.iter().any(|p| p.name == wanted)
                    && let Some(first) = list.first()
                {
                    state.selected_profile.set(first.name.clone());
                }
                state.profiles.set(list);
            }
            if let Ok(segs) = fetch_segments().await {
                map_bridge::sync_segments(&segs);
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
            move |lon, lat| {
                state.push_history();
                match state.draw_mode.get_untracked() {
                    DrawMode::Waypoint => {
                        state.waypoints.update(|v| v.push(WaypointPt { lon, lat }));
                    }
                    DrawMode::Nogo => {
                        let radius = state.nogo_radius_m.get_untracked();
                        state
                            .nogos
                            .update(|v| v.push(NogoCircle { lon, lat, radius }));
                    }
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
            move |lon, lat| {
                // Click on route line inserts a via-point into the matching leg
                let wpts = state.waypoints.get_untracked();
                let insert_at = match state.route.get_untracked() {
                    Some(ref r) => find_via_insert_index(&wpts, &r.points, lon, lat),
                    None => wpts.len().saturating_sub(1),
                };
                state.push_history();
                state.waypoints.update(|v| {
                    let pos = insert_at.min(v.len());
                    v.insert(pos, WaypointPt { lon, lat });
                });
            },
            move |zoom, lat, lon| {
                state.map_view.set(Some((zoom, lat, lon)));
            },
            init_view,
        );
    });

    // Sync waypoints, nogos, and reference track to Leaflet
    Effect::new(move |_| {
        let wpts = state.waypoints.get();
        map_bridge::sync_waypoints(&wpts);
    });
    Effect::new(move |_| {
        let nogos = state.nogos.get();
        map_bridge::sync_nogos(&nogos);
    });
    Effect::new(move |_| match state.reference_track.get() {
        Some(track) => map_bridge::sync_reference_track(&track.coords, true),
        None => map_bridge::sync_reference_track(&[], false),
    });

    // Sync URL hash permalink cleanly via history.replaceState
    Effect::new(move |_| {
        let hash = format_permalink_hash(&PermalinkState {
            map_view: state.map_view.get(),
            waypoints: state.waypoints.get(),
            nogos: state.nogos.get(),
            profile: Some(state.selected_profile.get()),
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

    // Reactive route computation with real AbortController cancellation
    Effect::new(move |_| {
        let wpts = state.waypoints.get();
        let nogos = state.nogos.get();
        let prof = state.active_profile_name();
        let ov = state.param_overrides.get();
        let alt = state.alternative_idx.get();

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
            state.error.set(None);
            return;
        }

        let url = build_route_url(&wpts, &nogos, &prof, &ov, alt, "geojson", 3);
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
    });

    let load_gpx_file = move |file: web_sys::File| {
        let name = file.name();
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
                        let prof = state.active_profile_name();
                        let ov = state.param_overrides.get();
                        let alt = state.alternative_idx.get();
                        let gpx_url = build_route_url(&wpts, &nogos, &prof, &ov, alt, "gpx", 3);
                        view! {
                            <div class="nav-stats">
                                <span class="nav-stat-strong">{format_distance(r.distance_m)}</span>
                                <span class="nav-sep">"·"</span>
                                <span>{format_duration(r.total_time_s)}</span>
                                <span class="nav-sep">"·"</span>
                                <span>{format!("↗ +{} m", format_thousands(r.filtered_ascend_m))}</span>
                                <a class="nav-export-btn" href=gpx_url download="route.gpx" title="Download GPX track">
                                    <IconDownload />
                                    <span>"GPX"</span>
                                </a>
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
                                load_gpx_file(file);
                            }
                        }
                    >
                        <div id="brouter-map"></div>

                        // Hidden file input for GPX reference import button
                        <input
                            type="file"
                            accept=".gpx,application/gpx+xml,text/xml"
                            style="display:none"
                            node_ref=gpx_input_ref
                            on:change=move |ev| {
                                if let Some(target) = ev.target()
                                    && let Some(input) = target.dyn_ref::<web_sys::HtmlInputElement>()
                                    && let Some(files) = input.files()
                                    && let Some(file) = files.get(0)
                                {
                                    load_gpx_file(file);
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
                                    state.waypoints.update(|v| v.reverse());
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
                                title="Import GPX reference overlay (or drag & drop .gpx onto map)"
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
                                    state.route.set(None);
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

                <Sidebar state=state />
            </div>

            <ProfileEditorModal state=state />
        </div>
    }
}
