//! Ultra-cycling Multi-GPX Mandatory Parcours & In-Between Free-Leg Planner panel.

use std::sync::Arc;

use brouter_core::OutputFormat;
use brouter_core::format::export_filename;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::{build_route_url, fetch_route, trigger_blob_download};
use crate::components::icons::{
    IconChevronDown, IconChevronUp, IconDownload, IconEye, IconEyeOff, IconFit, IconFlag,
    IconPlus, IconReverse, IconUpload,
};
use crate::components::sidebar::{
    AlternativesSelector, ProfilePicker, format_distance, format_duration, format_thousands,
};
use crate::components::waypoint_list::WaypointList;
use crate::map_bridge;
use crate::parcours::{
    FreeLegKey, SavedFreeLeg, collect_race_fit_bounds, compute_race_totals,
    export_free_leg_gpx, export_stitched_race_gpx, natural_filename_cmp, parse_gpx_track,
};
use crate::state::{EngineBackend, SidebarTab, UiState};
use crate::wasm_client::{LocalRouteArgs, WasmRouterClient, file_list_to_vec};

/// Imports one or more `.gpx` files in deterministic natural-filename order as mandatory parcours segments.
pub fn import_gpx_files(mut gpx_files: Vec<web_sys::File>, state: UiState, open_tab_when_multi: bool) {
    if gpx_files.is_empty() {
        return;
    }
    gpx_files.sort_by(|a, b| natural_filename_cmp(&a.name(), &b.name()));
    let batch_len = gpx_files.len();

    spawn_local(async move {
        let mut added_count = 0usize;
        let mut last_err: Option<String> = None;

        for file in gpx_files {
            let name = file.name();
            let Ok(val) = JsFuture::from(file.text()).await else {
                last_err = Some(format!("Could not read GPX file {name}"));
                continue;
            };
            let Some(text) = val.as_string() else {
                continue;
            };
            match parse_gpx_track(&text, &name) {
                Ok(parsed) => {
                    state.add_parcours_segment(parsed);
                    added_count += 1;
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        if added_count > 0 {
            let (fit_bounds, segs_len) = state.parcours_segments.with_untracked(|segs| {
                let fit = state
                    .free_legs
                    .with_untracked(|legs| collect_race_fit_bounds(segs, legs));
                (fit, segs.len())
            });
            if let Some((w, s, e, n)) = fit_bounds {
                map_bridge::fit_geo_bounds(w, s, e, n);
            }
            if open_tab_when_multi && (batch_len > 1 || segs_len > 1) {
                state.sidebar_tab.set(SidebarTab::Parcours);
                state.sidebar_open.set(true);
            }
            if last_err.is_none() {
                state.error.set(None);
            }
        }
        if let Some(err) = last_err {
            state.error.set(Some(err));
        }
    });
}

#[component]
pub fn ParcoursPanel(
    state: UiState,
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
) -> impl IntoView {
    let gpx_add_ref = NodeRef::<leptos::html::Input>::new();
    let batch_status = state.batch_status;

    let route_legs_batch = move |only_unrouted: bool| {
        state.snapshot_active_leg();
        let nogos = state.nogos.get_untracked();
        let polys = state.nogo_polygons.get_untracked();
        let default_profile = state.selected_profile.get_untracked();
        let default_custom = state.custom_profile_id.get_untracked();
        let default_overrides = state.param_overrides.get_untracked();
        let backend = state.engine_backend.get_untracked();

        // Build target list of legs to compute without cloning all segments/free-legs maps
        let jobs = state.parcours_segments.with_untracked(|segs| {
            if segs.len() < 2 {
                return Vec::new();
            }
            state.free_legs.with_untracked(|existing_legs| {
                let mut jobs = Vec::new();
                for (idx, pair) in segs.windows(2).enumerate() {
                    let key: FreeLegKey = (pair[0].id, pair[1].id);
                    let existing = existing_legs.get(&key);
                    if only_unrouted && existing.is_some_and(|l| l.route.is_some()) {
                        continue;
                    }
                    if let (Some(start), Some(end)) = (pair[0].end_coord(), pair[1].start_coord()) {
                        let leg = existing.cloned().unwrap_or_else(|| {
                            SavedFreeLeg::new(
                                default_profile.clone(),
                                default_custom.clone(),
                                default_overrides.clone(),
                            )
                        });
                        jobs.push((idx + 1, key, start, end, leg));
                    }
                }
                jobs
            })
        });
        if jobs.is_empty() {
            return;
        }

        state.cancel_batch_routing();
        state.cancel_active_route();
        state.loading.set(false);
        let batch_gen = state.batch_route_gen.get_untracked();
        state.batch_routing_legs.set(true);
        state.error.set(None);
        let total_jobs = jobs.len();

        spawn_local(async move {
            let mut failed = 0usize;
            for (done_idx, (leg_num, key, start, end, mut leg)) in
                jobs.into_iter().enumerate()
            {
                if state.batch_route_gen.get_untracked() != batch_gen {
                    return;
                }
                let _ = batch_status.try_set(Some(format!(
                    "Routing Leg {leg_num} ({}/{total_jobs})…",
                    done_idx + 1
                )));
                let wpts = leg.build_waypoints(start, end);
                let prof = leg.effective_profile().to_owned();

                let result = match backend {
                    EngineBackend::Server => {
                        let url = build_route_url(
                            &wpts,
                            &nogos,
                            &polys,
                            &prof,
                            &leg.param_overrides,
                            leg.alternative_idx,
                            "geojson",
                            0,
                        );
                        let controller = web_sys::AbortController::new().ok();
                        let signal = controller.as_ref().map(|c| c.signal());
                        let _ = state.batch_abort.try_set_value(controller);
                        let res = fetch_route(&url, signal.as_ref()).await.map(|route| (route, None));
                        if state.batch_route_gen.get_untracked() == batch_gen {
                            let _ = state.batch_abort.try_set_value(None);
                        }
                        res
                    }
                    EngineBackend::LocalWasm => {
                        let client = wasm_client.with_value(Clone::clone);
                        match client.resolve_or_fetch_profile_source(&prof).await {
                            Ok(src) => client
                                .route_batch(LocalRouteArgs {
                                    waypoints: wpts,
                                    nogos: nogos.clone(),
                                    nogo_polygons: polys.clone(),
                                    profile_source: src,
                                    overrides: leg.param_overrides.clone(),
                                    alternative_idx: leg.alternative_idx,
                                    roundtrip: None,
                                    preview: false,
                                })
                                .await
                                .map(|b| (b.route, Some(b.exports))),
                            Err(e) => Err(e),
                        }
                    }
                };

                if state.batch_route_gen.get_untracked() != batch_gen {
                    return;
                }

                match result {
                    Ok((route, exports)) => {
                        let route = Arc::new(route);
                        leg.set_route(Arc::clone(&route));
                        state.free_legs.update(|map| {
                            map.insert(key, leg);
                        });
                        if state.active_leg.get_untracked() == Some(key) {
                            state.local_exports.set(exports);
                            state.route.set(Some(route));
                            state.error.set(None);
                        }
                    }
                    Err(err) => {
                        failed += 1;
                        leg.clear_route();
                        leg.error = Some(err.clone());
                        state.free_legs.update(|map| {
                            map.insert(key, leg);
                        });
                        // Otherwise the next snapshot would save the old route again.
                        if state.active_leg.get_untracked() == Some(key) {
                            // Tells a failed route from a removed one, which clears the places.
                            state.error.set(Some(err));
                            state.local_exports.set(None);
                            state.route.set(None);
                        }
                    }
                }
            }

            if state.batch_route_gen.get_untracked() != batch_gen {
                return;
            }
            let _ = state.batch_abort.try_set_value(None);
            state.batch_routing_legs.set(false);
            let _ = batch_status.try_set(None);

            let fit_bounds = state.parcours_segments.with_untracked(|segs_now| {
                state
                    .free_legs
                    .with_untracked(|legs_now| collect_race_fit_bounds(segs_now, legs_now))
            });
            if let Some((w, s, e, n)) = fit_bounds {
                map_bridge::fit_geo_bounds(w, s, e, n);
            }
            if failed > 0 {
                state.error.set(Some(format!(
                    "{failed} free leg(s) could not be routed. See the error on each leg."
                )));
            }
        });
    };

    let batch_running = Memo::new(move |_| batch_status.read().is_some());
    let has_segments = Memo::new(move |_| !state.parcours_segments.read().is_empty());
    let totals = Memo::new(move |_| {
        state.parcours_segments.with(|segs| {
            state
                .free_legs
                .with(|legs| compute_race_totals(segs, legs))
        })
    });
    let segment_ids = Memo::new(move |_| {
        state
            .parcours_segments
            .with(|segs| segs.iter().map(|s| s.id).collect::<Vec<u64>>())
    });

    view! {
        <div class="tab-section parcours-tab">
            <input
                type="file"
                accept=".gpx,application/gpx+xml,text/xml"
                multiple=true
                style="display:none"
                node_ref=gpx_add_ref
                on:change=move |ev| {
                    if let Some(target) = ev.target()
                        && let Some(input) = target.dyn_ref::<web_sys::HtmlInputElement>()
                        && let Some(files) = input.files()
                    {
                        import_gpx_files(file_list_to_vec(&files), state, false);
                        input.set_value("");
                    }
                }
            />

            {move || if !has_segments.get() {
                view! {
                    <div class="empty-hint parcours-empty">
                        <IconFlag />
                        <strong>"Ultra-cycling parcours planner"</strong>
                        <p>
                            "Import your race’s mandatory parcours GPX files (e.g. Startparcour, Peak 1, Peak 2, Finish) and plan the free routing legs in between."
                        </p>
                        <button
                            class="primary"
                            on:click=move |_| {
                                if let Some(el) = gpx_add_ref.get() {
                                    el.click();
                                }
                            }
                        >
                            <IconUpload />
                            <span>"Import GPX parcours"</span>
                        </button>
                        <span class="hint-sub">"Select multiple .gpx files at once or drag & drop them onto the map."</span>
                    </div>
                }.into_any()
            } else {
                view! {
                    <div class="parcours-body">
                        <div class="subcard race-overview-card">
                            <div class="subcard-header">
                                <span class="subcard-title">"Race overview"</span>
                                <span
                                    class="race-progress-pill"
                                    class:complete=move || totals.with(|t| t.total_legs > 0 && t.routed_legs >= t.total_legs)
                                >
                                    {move || totals.with(|t| {
                                        if t.total_legs > 0 {
                                            format!("{}/{} legs routed", t.routed_legs, t.total_legs)
                                        } else {
                                            "Add 1+ more GPX for legs".to_owned()
                                        }
                                    })}
                                </span>
                            </div>

                            <div class="stats-grid">
                                <div class="stat-box">
                                    <div class="label">"Total distance"</div>
                                    <div class="val">{move || totals.with(|t| format_distance(t.total_distance_m()))}</div>
                                    <div class="stat-sub">
                                        {move || totals.with(|t| format!(
                                            "{} fixed · {} free",
                                            format_distance(t.mandatory_distance_m),
                                            format_distance(t.free_distance_m)
                                        ))}
                                    </div>
                                </div>
                                <div class="stat-box">
                                    <div class="label">"Total ascent"</div>
                                    <div class="val">{move || totals.with(|t| format!("+{} m", format_thousands(t.total_ascent_m())))}</div>
                                    <div class="stat-sub">
                                        {move || totals.with(|t| {
                                            if t.free_time_s > 0 {
                                                format!("Free legs ~{}", format_duration(t.free_time_s))
                                            } else {
                                                format!("+{} m mandatory", format_thousands(t.mandatory_ascent_m))
                                            }
                                        })}
                                    </div>
                                </div>
                            </div>

                            <div class="race-status" role="status" aria-atomic="false">
                                {move || batch_running.get().then(|| view! {
                                    <div class="batch-status-row">
                                        <span class="spinner"></span>
                                        <span>{move || batch_status.get()}</span>
                                        <button
                                            class="btn-compact"
                                            on:click=move |_| state.cancel_batch_routing()
                                        >"Cancel"</button>
                                    </div>
                                })}
                            </div>

                            <div class="parcours-actions-grid">
                                <button
                                    on:click=move |_| {
                                        if let Some(el) = gpx_add_ref.get() {
                                            el.click();
                                        }
                                    }
                                >
                                    <IconPlus />
                                    <span>"Add GPX"</span>
                                </button>
                                {move || totals.with(|t| t.total_legs > 0).then(|| view! {
                                    <button
                                        class="primary"
                                        disabled=move || state.batch_routing_legs.get()
                                        on:click=move |_| {
                                            let only_unrouted = totals.with_untracked(|t| t.routed_legs < t.total_legs);
                                            route_legs_batch(only_unrouted);
                                        }
                                    >
                                        <span>{move || totals.with(|t| {
                                            if t.routed_legs < t.total_legs {
                                                "Route all legs"
                                            } else {
                                                "Re-route all"
                                            }
                                        })}</span>
                                    </button>
                                })}
                                <button
                                    title="Zoom map to fit all parcours segments and routed legs"
                                    on:click=move |_| {
                                        let bounds = state.parcours_segments.with_untracked(|s| {
                                            state.free_legs.with_untracked(|l| collect_race_fit_bounds(s, l))
                                        });
                                        if let Some((w, s, e, n)) = bounds {
                                            state.reveal_map();
                                            map_bridge::fit_geo_bounds(w, s, e, n);
                                        }
                                    }
                                >
                                    <IconFit />
                                    <span>"Fit all"</span>
                                </button>
                                <button
                                    class="danger"
                                    title="Remove all parcours segments and planned free legs"
                                    on:click=move |_| state.clear_parcours()
                                >
                                    <span>"Clear all"</span>
                                </button>
                            </div>

                            <button
                                class="btn-link full-race-export-btn"
                                title="Download a single stitched GPX combining mandatory parcours and routed free legs"
                                on:click=move |_| {
                                    state.snapshot_active_leg();
                                    let (gpx, distance) = state.parcours_segments.with_untracked(|s| {
                                        state.free_legs.with_untracked(|l| {
                                            (
                                                export_stitched_race_gpx("Full Race Route", s, l),
                                                compute_race_totals(s, l).total_distance_m(),
                                            )
                                        })
                                    });
                                    let name = export_filename("race", distance, 0, OutputFormat::Gpx, None);
                                    trigger_blob_download(&name, "application/gpx+xml", &gpx);
                                }
                            >
                                <IconDownload />
                                <span>
                                    {move || totals.with(|t| {
                                        if t.total_legs > 0 && t.routed_legs < t.total_legs {
                                            format!(
                                                "Export stitched Race GPX ({}/{} legs)",
                                                t.routed_legs, t.total_legs
                                            )
                                        } else {
                                            "Export stitched Race GPX".to_owned()
                                        }
                                    })}
                                </span>
                            </button>
                        </div>

                        <div class="parcours-timeline">
                            <For
                                each=move || segment_ids.get()
                                key=|id| *id
                                children=move |seg_id| view! {
                                    <ParcoursGroup state=state seg_id=seg_id />
                                }
                            />
                        </div>
                    </div>
                }.into_any()
            }}
            <ParcoursUndo state=state />
        </div>
    }
}

/// Says what was just removed from the race plan and offers to bring it back.
#[component]
pub fn ParcoursUndo(state: UiState, #[prop(optional)] on_map: bool) -> impl IntoView {
    let what = Memo::new(move |_| state.removed_parcours.read().last().map(|r| r.what.clone()));
    let shown = move || {
        // The map offers it only while the planner does not.
        !on_map
            || state.parcours_segments.read().is_empty()
                && !(state.sidebar_open.get()
                    && state.ride_tab.get().is_none()
                    && state.sidebar_tab.get() == SidebarTab::Parcours)
    };
    let (row, name, undo, close) = if on_map {
        ("gpx-ref-pill", "gpx-ref-name", "gpx-ref-btn", "gpx-ref-close")
    } else {
        ("batch-status-row", "parcours-undo-name", "btn-compact", "icon-del")
    };
    // The buttons disappear when they are used. Without this the keyboard would start over.
    let region = NodeRef::<leptos::html::Div>::new();
    let keep_focus = move || {
        if let Some(el) = region.get_untracked() {
            let _ = el.focus();
        }
    };
    view! {
        <div node_ref=region tabindex="-1" class:race-status=!on_map class:parcours-undo=!on_map role="status">
            {move || what.get().filter(|_| shown()).map(|what| view! {
                <div class=row>
                    <span class=name>{what}</span>
                    <button class=undo
                        on:click=move |_| {
                            keep_focus();
                            state.undo_parcours_removal();
                        }
                    >"Undo"</button>
                    <button class=close title="Dismiss" aria-label="Dismiss"
                        on:click=move |_| {
                            keep_focus();
                            state.removed_parcours.set(Vec::new());
                        }
                    >"×"</button>
                </div>
            })}
        </div>
    }
}

#[derive(Clone, PartialEq)]
struct SegmentCardInfo {
    idx: usize,
    seg_count: usize,
    color: &'static str,
    name: String,
    distance_m: i32,
    ascent_m: i32,
    points_len: usize,
    visible: bool,
}

#[component]
fn ParcoursGroup(state: UiState, seg_id: u64) -> impl IntoView {
    let seg_info = Memo::new(move |_| {
        state.parcours_segments.with(|segs| {
            let idx = segs.iter().position(|s| s.id == seg_id)?;
            let seg = &segs[idx];
            Some(SegmentCardInfo {
                idx,
                seg_count: segs.len(),
                color: seg.color,
                name: seg.name.clone(),
                distance_m: seg.distance_m,
                ascent_m: seg.ascent_m,
                points_len: seg.points.len(),
                visible: seg.visible,
            })
        })
    });
    let next_leg_key = Memo::new(move |_| {
        state.parcours_segments.with(|segs| {
            let idx = segs.iter().position(|s| s.id == seg_id)?;
            let next = segs.get(idx + 1)?;
            Some((seg_id, next.id))
        })
    });
    let current_idx = move || {
        state
            .parcours_segments
            .with_untracked(|segs| segs.iter().position(|s| s.id == seg_id))
    };

    view! {
        <div class="parcours-group">
            {move || seg_info.get().map(|info| {
                let num = info.idx + 1;
                let is_last_seg = info.idx + 1 >= info.seg_count;
                let meta_text = if info.ascent_m > 0 {
                    format!(
                        "{} · +{} m · {} pts",
                        format_distance(info.distance_m),
                        format_thousands(info.ascent_m),
                        info.points_len
                    )
                } else {
                    format!(
                        "{} · {} pts",
                        format_distance(info.distance_m),
                        info.points_len
                    )
                };
                let label = format!("P{num} {}", info.name);
                let remove_label = format!("Remove {label}");
                view! {
                    <div class="parcours-card" class:hidden-seg=!info.visible>
                        <div class="parcours-card-main">
                            <button
                                class="parcours-jump"
                                title="Zoom map to this mandatory parcours segment"
                                on:click=move |_| {
                                    let bounds = state.parcours_segments.with_untracked(|segs| {
                                        segs.iter()
                                            .find(|s| s.id == seg_id)
                                            .and_then(|s| s.geo_bounds())
                                    });
                                    if let Some((w, s, e, n)) = bounds {
                                        state.reveal_map();
                                        map_bridge::fit_geo_bounds(w, s, e, n);
                                    }
                                }
                            >
                                <span class="parcours-badge" style=format!("background:{};", info.color)>
                                    {format!("P{num}")}
                                </span>
                                <div class="parcours-info">
                                    <span class="parcours-name">{info.name}</span>
                                    <span class="parcours-meta">
                                        {(!info.visible).then(|| view! { <strong>"Hidden"</strong> " · " })}
                                        {meta_text}
                                    </span>
                                </div>
                            </button>
                            <div class="parcours-seg-controls">
                                <button
                                    class="seg-icon-btn"
                                    title=format!("{} {label} on map", if info.visible { "Hide" } else { "Show" })
                                    on:click=move |_| {
                                        if let Some(idx) = current_idx() {
                                            state.toggle_parcours_visibility(idx);
                                        }
                                    }
                                >
                                    {if info.visible {
                                        view! { <IconEye /> }.into_any()
                                    } else {
                                        view! { <IconEyeOff /> }.into_any()
                                    }}
                                </button>
                                <button
                                    class="seg-icon-btn"
                                    title=format!("Reverse direction of {label}")
                                    on:click=move |_| {
                                        if let Some(idx) = current_idx() {
                                            state.reverse_parcours_segment(idx);
                                        }
                                    }
                                >
                                    <IconReverse />
                                </button>
                                <button
                                    class="seg-icon-btn"
                                    title=format!("Move {label} earlier")
                                    disabled=info.idx == 0
                                    on:click=move |_| {
                                        if let Some(idx) = current_idx() {
                                            state.move_parcours_segment(idx, -1);
                                        }
                                    }
                                >
                                    <IconChevronUp />
                                </button>
                                <button
                                    class="seg-icon-btn"
                                    title=format!("Move {label} later")
                                    disabled=is_last_seg
                                    on:click=move |_| {
                                        if let Some(idx) = current_idx() {
                                            state.move_parcours_segment(idx, 1);
                                        }
                                    }
                                >
                                    <IconChevronDown />
                                </button>
                                <button
                                    class="icon-del"
                                    title=remove_label.clone()
                                    aria-label=remove_label
                                    on:click=move |_| {
                                        if let Some(idx) = current_idx() {
                                            state.remove_parcours_segment(idx);
                                        }
                                    }
                                >"×"</button>
                            </div>
                        </div>
                    </div>
                }
            })}

            {move || next_leg_key.get().map(|key| view! {
                <FreeLegCard state=state key=key />
            })}
        </div>
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FreeLegPos {
    leg_num: usize,
    from_name: String,
    to_name: String,
}

#[derive(Clone, PartialEq, Eq)]
struct FreeLegSummary {
    has_route: bool,
    distance_m: i32,
    filtered_ascend_m: i32,
    total_time_s: i32,
    error: Option<String>,
    profile: String,
    via_count: usize,
    has_saved_data: bool,
    is_loading: bool,
}

#[component]
fn FreeLegCard(state: UiState, key: FreeLegKey) -> impl IntoView {
    let is_active = Memo::new(move |_| state.active_leg.get() == Some(key));
    let leg_pos = Memo::new(move |_| {
        state.parcours_segments.with(|segs| {
            let idx = segs.windows(2).position(|w| (w[0].id, w[1].id) == key)?;
            Some(FreeLegPos {
                leg_num: idx + 1,
                from_name: segs[idx].name.clone(),
                to_name: segs[idx + 1].name.clone(),
            })
        })
    });
    let summary = Memo::new(move |_| {
        let active = is_active.get();
        if active {
            let is_loading = state.loading.get();
            let profile = state.active_profile_name();
            let via_count = state.waypoints.read().len().saturating_sub(2);
            let (has_saved_data, saved_metrics, saved_err) = state.free_legs.with(|legs| {
                match legs.get(&key) {
                    Some(s) => (
                        true,
                        s.route
                            .as_ref()
                            .map(|r| (r.distance_m, r.filtered_ascend_m, r.total_time_s)),
                        s.error.clone(),
                    ),
                    None => (false, None, None),
                }
            });
            let live_metrics = state.route.with(|r| {
                r.as_ref()
                    .map(|r| (r.distance_m, r.filtered_ascend_m, r.total_time_s))
            });
            let metrics = live_metrics.or(saved_metrics);
            FreeLegSummary {
                has_route: metrics.is_some(),
                distance_m: metrics.map_or(0, |m| m.0),
                filtered_ascend_m: metrics.map_or(0, |m| m.1),
                total_time_s: metrics.map_or(0, |m| m.2),
                error: saved_err,
                profile,
                via_count,
                has_saved_data,
                is_loading,
            }
        } else {
            state.free_legs.with(|legs| match legs.get(&key) {
                Some(s) => {
                    let metrics = s
                        .route
                        .as_ref()
                        .map(|r| (r.distance_m, r.filtered_ascend_m, r.total_time_s));
                    FreeLegSummary {
                        has_route: metrics.is_some(),
                        distance_m: metrics.map_or(0, |m| m.0),
                        filtered_ascend_m: metrics.map_or(0, |m| m.1),
                        total_time_s: metrics.map_or(0, |m| m.2),
                        error: s.error.clone(),
                        profile: s.effective_profile().to_owned(),
                        via_count: s.via_waypoints.len(),
                        has_saved_data: true,
                        is_loading: false,
                    }
                }
                None => FreeLegSummary {
                    has_route: false,
                    distance_m: 0,
                    filtered_ascend_m: 0,
                    total_time_s: 0,
                    error: None,
                    profile: String::new(),
                    via_count: 0,
                    has_saved_data: false,
                    is_loading: false,
                },
            })
        }
    });

    let has_route = Memo::new(move |_| summary.with(|s| s.has_route));
    let has_saved_data = Memo::new(move |_| summary.with(|s| s.has_saved_data));

    let download_leg_gpx = move |_| {
        let Some(pos) = leg_pos.get_untracked() else {
            return;
        };
        let active_now = state.active_leg.get_untracked() == Some(key);
        let route_and_alt = if active_now {
            let alt = state.alternative_idx.get_untracked();
            let route = state.route.get_untracked().or_else(|| {
                state
                    .free_legs
                    .with_untracked(|legs| legs.get(&key).and_then(|s| s.route.clone()))
            });
            route.map(|r| (r, alt))
        } else {
            state.free_legs.with_untracked(|legs| {
                legs.get(&key)
                    .and_then(|s| s.route.as_ref().map(|r| (Arc::clone(r), s.alternative_idx)))
            })
        };
        if let Some((route_dl, alt)) = route_and_alt {
            let fname = export_filename(
                &format!(
                    "race-leg-{:02}-{}-to-{}",
                    pos.leg_num, pos.from_name, pos.to_name
                ),
                route_dl.distance_m,
                alt,
                OutputFormat::Gpx,
                None,
            );
            let gpx = export_free_leg_gpx(pos.leg_num, &pos.from_name, &pos.to_name, &route_dl);
            trigger_blob_download(&fname, "application/gpx+xml", &gpx);
        }
    };

    let fit_active_leg = move |_| {
        let active_now = state.active_leg.get_untracked() == Some(key);
        let bounds = if active_now {
            state
                .route
                .with_untracked(|r| r.as_ref().and_then(|r| r.geo_bounds()))
                .or_else(|| {
                    state.free_legs.with_untracked(|legs| {
                        legs.get(&key)
                            .and_then(|s| s.route.as_ref().and_then(|r| r.geo_bounds()))
                    })
                })
        } else {
            state.free_legs.with_untracked(|legs| {
                legs.get(&key)
                    .and_then(|s| s.route.as_ref().and_then(|r| r.geo_bounds()))
            })
        };
        if let Some((w, s, e, n)) = bounds {
            state.reveal_map();
            map_bridge::fit_geo_bounds(w, s, e, n);
        }
    };

    let leg_num = Memo::new(move |_| leg_pos.with(|p| p.as_ref().map_or(1, |p| p.leg_num)));

    view! {
        <div
            class="free-leg-card"
            role="group"
            aria-label=move || format!("Free leg {}", leg_num.get())
            class:active=move || is_active.get()
            class:routed=move || has_route.get()
        >
            <div class="free-leg-head">
                <div class="free-leg-title-col">
                    <div class="free-leg-title-row">
                        <span class="free-leg-name">
                            {move || format!("Free Leg {}", leg_num.get())}
                        </span>
                        <span class=move || {
                            if is_active.get() {
                                "leg-badge editing"
                            } else if has_route.get() {
                                "leg-badge routed"
                            } else if summary.with(|s| s.error.is_some()) {
                                "leg-badge error"
                            } else {
                                "leg-badge unplanned"
                            }
                        }>
                            {move || {
                                let active = is_active.get();
                                summary.with(|s| {
                                    if active && s.is_loading {
                                        "Routing…"
                                    } else if active {
                                        "Editing"
                                    } else if s.has_route {
                                        "Routed"
                                    } else if s.error.is_some() {
                                        "Error"
                                    } else {
                                        "Unplanned"
                                    }
                                })
                            }}
                        </span>
                    </div>
                    <div class="free-leg-sub">
                        {move || {
                            let num = leg_num.get();
                            format!("P{num} End → P{} Start", num + 1)
                        }}
                    </div>
                </div>
                <div class="free-leg-btns">
                    {move || if is_active.get() {
                        view! {
                            <button
                                class="btn-compact primary"
                                on:click=move |_| state.exit_free_leg(true)
                            >"Done"</button>
                        }.into_any()
                    } else {
                        view! {
                            <button
                                class="btn-compact"
                                class:primary=move || !has_route.get()
                                on:click=move |_| {
                                    if let Some((start, end)) = state.select_free_leg(key) {
                                        map_bridge::fit_geo_bounds(
                                            start.0.min(end.0),
                                            start.1.min(end.1),
                                            start.0.max(end.0),
                                            start.1.max(end.1),
                                        );
                                    }
                                }
                            >{move || if has_route.get() { "Edit" } else { "Plan" }}</button>
                        }.into_any()
                    }}
                    {move || has_route.get().then(|| view! {
                        <button
                            class="btn-compact"
                            title="Download this free leg as GPX"
                            on:click=download_leg_gpx
                        >
                            <IconDownload />
                            <span>"GPX"</span>
                        </button>
                    })}
                    {move || has_saved_data.get().then(|| view! {
                        <button
                            class="icon-del"
                            title="Clear saved route and via-points for this leg"
                            aria-label=move || format!("Clear free leg {}", leg_num.get())
                            on:click=move |_| state.reset_free_leg(key)
                        >"×"</button>
                    })}
                </div>
            </div>

            {move || {
                let s = summary.get();
                s.has_route.then(|| view! {
                    <div class="free-leg-metrics">
                        <span><strong>{format_distance(s.distance_m)}</strong></span>
                        <span>"·"</span>
                        <span>{format!("+{} m", format_thousands(s.filtered_ascend_m))}</span>
                        <span>"·"</span>
                        <span>{format_duration(s.total_time_s)}</span>
                        {(!s.profile.is_empty()).then(|| view! {
                            <span>"·"</span>
                            <span class="leg-prof-chip">{s.profile}</span>
                        })}
                        {(s.via_count > 0).then(|| view! {
                            <span>"·"</span>
                            <span>{format!("{} via", s.via_count)}</span>
                        })}
                    </div>
                })
            }}

            // The open leg's error is already shown as the current error.
            {move || summary.with(|s| s.error.clone()).filter(|err| !is_active.get() || state.error.read().as_ref() != Some(err)).map(|err| view! {
                <div class="leg-error-msg">{err}</div>
            })}

            {move || is_active.get().then(|| {
                view! {
                    <div class="active-leg-editor">
                        <ProfilePicker state=state />
                        <AlternativesSelector state=state aria_label="Leg Route Alternatives" main_label="Main" />

                        <WaypointList state=state leg_number=Signal::from(leg_num) />

                        <div class="active-leg-foot">
                            <span class="hint-sub">"Click map or route line to add via-points."</span>
                            {move || has_route.get().then(|| view! {
                                <button
                                    class="btn-compact"
                                    on:click=fit_active_leg
                                >"Fit leg"</button>
                            })}
                        </div>
                    </div>
                }
            })}
        </div>
    }
}
