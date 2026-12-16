//! Ultra-cycling Multi-GPX Mandatory Parcours & In-Between Free-Leg Planner panel.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::{
    build_route_url, fetch_profile_source, fetch_route, trigger_blob_download,
};
use crate::components::icons::{
    IconChevronDown, IconChevronUp, IconDownload, IconEye, IconEyeOff, IconFit, IconFlag,
    IconLock, IconPlus, IconReverse, IconUpload,
};
use crate::components::sidebar::{
    ProfilePicker, format_distance, format_duration, format_thousands,
};
use crate::map_bridge;
use crate::parcours::{
    FreeLegKey, SavedFreeLeg, collect_race_fit_coords_json, compute_race_totals,
    export_free_leg_gpx, export_stitched_race_gpx, natural_filename_cmp, parse_gpx_track,
    sanitize_filename,
};
use crate::state::{EngineBackend, SidebarTab, UiState};
use crate::wasm_engine::WasmRouterStore;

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
                    state.add_parcours_segment(parsed, name);
                    added_count += 1;
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        if added_count > 0 {
            let segs = state.parcours_segments.get_untracked();
            let legs = state.free_legs.get_untracked();
            if let Some(fit_json) = collect_race_fit_coords_json(&segs, &legs) {
                map_bridge::fit_route(&fit_json);
            }
            if open_tab_when_multi && (batch_len > 1 || segs.len() > 1) {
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
    wasm_store: StoredValue<WasmRouterStore, LocalStorage>,
) -> impl IntoView {
    let gpx_add_ref = NodeRef::<leptos::html::Input>::new();
    let batch_status = RwSignal::new(None::<String>);

    let route_legs_batch = move |only_unrouted: bool| {
        state.snapshot_active_leg();
        let segs = state.parcours_segments.get_untracked();
        if segs.len() < 2 {
            return;
        }
        let existing_legs = state.free_legs.get_untracked();
        let nogos = state.nogos.get_untracked();
        let polys = state.nogo_polygons.get_untracked();
        let default_profile = state.selected_profile.get_untracked();
        let default_custom = state.custom_profile_id.get_untracked();
        let default_overrides = state.param_overrides.get_untracked();
        let backend = state.engine_backend.get_untracked();

        // Build target list of legs to compute
        let mut jobs = Vec::new();
        for (idx, pair) in segs.windows(2).enumerate() {
            let key: FreeLegKey = (pair[0].id, pair[1].id);
            let existing = existing_legs.get(&key).cloned();
            if only_unrouted && existing.as_ref().is_some_and(|l| l.route.is_some()) {
                continue;
            }
            if let (Some(start), Some(end)) = (pair[0].end_coord(), pair[1].start_coord()) {
                let leg = existing.unwrap_or_else(|| {
                    SavedFreeLeg::new(
                        default_profile.clone(),
                        default_custom.clone(),
                        default_overrides.clone(),
                    )
                });
                jobs.push((idx + 1, key, pair[0].name.clone(), pair[1].name.clone(), start, end, leg));
            }
        }
        if jobs.is_empty() {
            return;
        }

        let batch_gen = state.batch_route_gen.get_untracked() + 1;
        state.batch_route_gen.set(batch_gen);
        state.batch_routing_legs.set(true);
        state.error.set(None);
        let total_jobs = jobs.len();

        spawn_local(async move {
            let mut failed = 0usize;
            for (done_idx, (leg_num, key, _from_name, _to_name, start, end, mut leg)) in
                jobs.into_iter().enumerate()
            {
                if state.batch_route_gen.get_untracked() != batch_gen {
                    return;
                }
                batch_status.set(Some(format!(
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
                            3,
                        );
                        fetch_route(&url, None).await
                    }
                    EngineBackend::LocalWasm => {
                        let source_res = if let Some(cached) =
                            wasm_store.with_value(|s| s.resolve_profile_source(&prof))
                        {
                            Ok(cached)
                        } else {
                            match fetch_profile_source(&prof).await {
                                Ok(src) => {
                                    wasm_store.update_value(|s| {
                                        s.cache_profile_source(prof.clone(), src.clone())
                                    });
                                    Ok(src)
                                }
                                Err(e) => Err(format!(
                                    "Profile `{prof}` unavailable offline ({e})"
                                )),
                            }
                        };
                        source_res.and_then(|src| {
                            wasm_store.with_value(|s| {
                                s.route_local(
                                    &wpts,
                                    &nogos,
                                    &polys,
                                    &src,
                                    &leg.param_overrides,
                                    leg.alternative_idx,
                                    None,
                                )
                                .map(|b| b.route)
                            })
                        })
                    }
                };

                if state.batch_route_gen.get_untracked() != batch_gen {
                    return;
                }

                match result {
                    Ok(route) => {
                        leg.route = Some(route.clone());
                        leg.error = None;
                        state.free_legs.update(|map| {
                            map.insert(key, leg);
                        });
                        if state.active_leg.get_untracked() == Some(key) {
                            state.route.set(Some(route));
                            state.error.set(None);
                        }
                    }
                    Err(err) => {
                        failed += 1;
                        leg.route = None;
                        leg.error = Some(err);
                        state.free_legs.update(|map| {
                            map.insert(key, leg);
                        });
                    }
                }
            }

            if state.batch_route_gen.get_untracked() != batch_gen {
                return;
            }
            state.batch_routing_legs.set(false);
            batch_status.set(None);

            let segs_now = state.parcours_segments.get_untracked();
            let legs_now = state.free_legs.get_untracked();
            if let Some(fit_json) = collect_race_fit_coords_json(&segs_now, &legs_now) {
                map_bridge::fit_route(&fit_json);
            }
            if failed > 0 {
                state.error.set(Some(format!(
                    "{failed} free leg(s) could not be routed — check leg error details or installed .rd5 tiles."
                )));
            }
        });
    };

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
                        let mut vec = Vec::with_capacity(files.length() as usize);
                        for i in 0..files.length() {
                            if let Some(f) = files.get(i) {
                                vec.push(f);
                            }
                        }
                        import_gpx_files(vec, state, false);
                        input.set_value("");
                    }
                }
            />

            {move || {
                let segs = state.parcours_segments.get();
                let legs_map = state.free_legs.get();
                let active_leg = state.active_leg.get();
                let is_batch = state.batch_routing_legs.get();

                if segs.is_empty() {
                    return view! {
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
                    }.into_any();
                }

                let totals = compute_race_totals(&segs, &legs_map);
                let has_unrouted = totals.routed_legs < totals.total_legs;
                let has_any_legs = totals.total_legs > 0;
                let seg_count = segs.len();

                view! {
                    <div class="parcours-body">
                        <div class="subcard race-overview-card">
                            <div class="subcard-header">
                                <span class="subcard-title">"Race overview"</span>
                                <span class="race-progress-pill" class:complete=has_any_legs && !has_unrouted>
                                    {if has_any_legs {
                                        format!("{}/{} legs routed", totals.routed_legs, totals.total_legs)
                                    } else {
                                        "Add 1+ more GPX for legs".to_owned()
                                    }}
                                </span>
                            </div>

                            <div class="stats-grid">
                                <div class="stat-box">
                                    <div class="label">"Total distance"</div>
                                    <div class="val">{format_distance(totals.total_distance_m())}</div>
                                    <div class="stat-sub">
                                        {format!(
                                            "{} fixed · {} free",
                                            format_distance(totals.mandatory_distance_m),
                                            format_distance(totals.free_distance_m)
                                        )}
                                    </div>
                                </div>
                                <div class="stat-box">
                                    <div class="label">"Total ascent"</div>
                                    <div class="val">{format!("+{} m", format_thousands(totals.total_ascent_m()))}</div>
                                    <div class="stat-sub">
                                        {if totals.free_time_s > 0 {
                                            format!("Free legs ~{}", format_duration(totals.free_time_s))
                                        } else {
                                            format!("+{} m mandatory", format_thousands(totals.mandatory_ascent_m))
                                        }}
                                    </div>
                                </div>
                            </div>

                            {move || batch_status.get().map(|msg| view! {
                                <div class="batch-status-row">
                                    <span class="spinner"></span>
                                    <span>{msg}</span>
                                    <button
                                        class="btn-compact"
                                        on:click=move |_| {
                                            state.batch_route_gen.update(|g| *g += 1);
                                            state.batch_routing_legs.set(false);
                                            batch_status.set(None);
                                        }
                                    >"Cancel"</button>
                                </div>
                            })}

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
                                {has_any_legs.then(|| {
                                    let label = if has_unrouted {
                                        "Route all legs"
                                    } else {
                                        "Re-route all"
                                    };
                                    view! {
                                        <button
                                            class="primary"
                                            disabled=is_batch
                                            on:click=move |_| route_legs_batch(has_unrouted)
                                        >
                                            <span>{label}</span>
                                        </button>
                                    }
                                })}
                                <button
                                    title="Zoom map to fit all parcours segments and routed legs"
                                    on:click=move |_| {
                                        let s = state.parcours_segments.get_untracked();
                                        let l = state.free_legs.get_untracked();
                                        if let Some(json) = collect_race_fit_coords_json(&s, &l) {
                                            state.reveal_map();
                                            map_bridge::fit_route(&json);
                                        }
                                    }
                                >
                                    <IconFit />
                                    <span>"Fit all"</span>
                                </button>
                                <button
                                    class="danger"
                                    title="Remove all parcours segments and planned free legs"
                                    on:click=move |_| {
                                        batch_status.set(None);
                                        state.clear_parcours();
                                    }
                                >
                                    <span>"Clear all"</span>
                                </button>
                            </div>

                            <button
                                class="btn-link full-race-export-btn"
                                title="Download a single stitched GPX combining mandatory parcours and routed free legs"
                                on:click=move |_| {
                                    state.snapshot_active_leg();
                                    let s = state.parcours_segments.get_untracked();
                                    let l = state.free_legs.get_untracked();
                                    let gpx = export_stitched_race_gpx("Full Race Route", &s, &l);
                                    trigger_blob_download(
                                        "full-race-route.gpx",
                                        "application/gpx+xml",
                                        &gpx,
                                    );
                                }
                            >
                                <IconDownload />
                                <span>
                                    {if has_any_legs && has_unrouted {
                                        format!(
                                            "Export stitched Race GPX ({}/{} legs)",
                                            totals.routed_legs, totals.total_legs
                                        )
                                    } else {
                                        "Export stitched Race GPX".to_owned()
                                    }}
                                </span>
                            </button>
                        </div>

                        <div class="parcours-timeline">
                            {segs.iter().enumerate().map(|(idx, seg)| {
                                let num = idx + 1;
                                let seg_color = seg.color;
                                let seg_name = seg.name.clone();
                                let seg_dist = seg.distance_m;
                                let seg_asc = seg.ascent_m;
                                let seg_pts_len = seg.points.len();
                                let seg_visible = seg.visible;
                                let is_last_seg = idx + 1 >= seg_count;
                                let seg_fit_coords: Vec<[f64; 2]> = seg.points.iter().map(|p| [p.lon, p.lat]).collect();
                                let seg_fit_json = serde_json::to_string(&seg_fit_coords).unwrap_or_else(|_| "[]".to_owned());

                                // Build optional Free Leg card immediately after this segment
                                let next_leg_view = segs.get(idx + 1).map(|next_seg| {
                                    let key: FreeLegKey = (seg.id, next_seg.id);
                                    let leg_num = idx + 1;
                                    let from_name = seg.name.clone();
                                    let to_name = next_seg.name.clone();
                                    let is_active = active_leg == Some(key);
                                    let saved = legs_map.get(&key).cloned();
                                    let active_route_opt = if is_active {
                                        state.route.get().or_else(|| saved.as_ref().and_then(|s| s.route.clone()))
                                    } else {
                                        saved.as_ref().and_then(|s| s.route.clone())
                                    };
                                    let leg_error = if is_active {
                                        state.error.get().or_else(|| saved.as_ref().and_then(|s| s.error.clone()))
                                    } else {
                                        saved.as_ref().and_then(|s| s.error.clone())
                                    };
                                    let leg_profile = if is_active {
                                        state.active_profile_name()
                                    } else {
                                        saved
                                            .as_ref()
                                            .map(|s| s.effective_profile().to_owned())
                                            .unwrap_or_default()
                                    };
                                    let via_count = if is_active {
                                        state.waypoints.read().len().saturating_sub(2)
                                    } else {
                                        saved.as_ref().map_or(0, |s| s.via_waypoints.len())
                                    };
                                    let has_saved_data = saved.is_some();

                                    let route_for_dl = active_route_opt.clone();
                                    let from_for_dl = from_name.clone();
                                    let to_for_dl = to_name.clone();
                                    let fit_leg_coords = active_route_opt
                                        .as_ref()
                                        .map(|r| r.coords_json.clone());

                                    let status_text = if is_active && state.loading.get() {
                                        "Routing…"
                                    } else if is_active {
                                        "Editing"
                                    } else if active_route_opt.is_some() {
                                        "Routed"
                                    } else if leg_error.is_some() {
                                        "Error"
                                    } else {
                                        "Unplanned"
                                    };

                                    let status_cls = if is_active {
                                        "leg-badge editing"
                                    } else if active_route_opt.is_some() {
                                        "leg-badge routed"
                                    } else if leg_error.is_some() {
                                        "leg-badge error"
                                    } else {
                                        "leg-badge unplanned"
                                    };

                                    let from_anchor_label = format!("P{num} End");
                                    let to_anchor_label = format!("P{} Start", num + 1);

                                    view! {
                                        <div class="free-leg-card" class:active=is_active class:routed=active_route_opt.is_some()>
                                            <div class="free-leg-head">
                                                <div class="free-leg-title-col">
                                                    <div class="free-leg-title-row">
                                                        <span class="free-leg-name">{format!("Free Leg {leg_num}")}</span>
                                                        <span class=status_cls>{status_text}</span>
                                                    </div>
                                                    <div class="free-leg-sub">
                                                        {format!("P{num} End → P{} Start", num + 1)}
                                                    </div>
                                                </div>
                                                <div class="free-leg-btns">
                                                    {if is_active {
                                                        view! {
                                                            <button
                                                                class="btn-compact primary"
                                                                on:click=move |_| state.exit_free_leg(true)
                                                            >"Done"</button>
                                                        }.into_any()
                                                    } else {
                                                        let label = if active_route_opt.is_some() { "Edit" } else { "Plan" };
                                                        view! {
                                                            <button
                                                                class="btn-compact"
                                                                class:primary=active_route_opt.is_none()
                                                                on:click=move |_| {
                                                                    if let Some((start, end)) = state.select_free_leg(key) {
                                                                        let bounds_json = serde_json::to_string(&[[start.0, start.1], [end.0, end.1]])
                                                                            .unwrap_or_else(|_| "[]".to_owned());
                                                                        map_bridge::fit_route(&bounds_json);
                                                                    }
                                                                }
                                                            >{label}</button>
                                                        }.into_any()
                                                    }}
                                                    {route_for_dl.map(|route_dl| {
                                                        let fname = format!(
                                                            "leg-{}-{}-to-{}.gpx",
                                                            leg_num,
                                                            sanitize_filename(&from_for_dl),
                                                            sanitize_filename(&to_for_dl)
                                                        );
                                                        let f_name = from_for_dl.clone();
                                                        let t_name = to_for_dl.clone();
                                                        view! {
                                                            <button
                                                                class="btn-compact"
                                                                title="Download this free leg as GPX"
                                                                on:click=move |_| {
                                                                    let gpx = export_free_leg_gpx(leg_num, &f_name, &t_name, &route_dl);
                                                                    trigger_blob_download(&fname, "application/gpx+xml", &gpx);
                                                                }
                                                            >
                                                                <IconDownload />
                                                                <span>"GPX"</span>
                                                            </button>
                                                        }
                                                    })}
                                                    {has_saved_data.then(|| view! {
                                                        <button
                                                            class="icon-del"
                                                            title="Clear saved route and via-points for this leg"
                                                            on:click=move |_| state.reset_free_leg(key)
                                                        >"×"</button>
                                                    })}
                                                </div>
                                            </div>

                                            {active_route_opt.as_ref().map(|r| view! {
                                                <div class="free-leg-metrics">
                                                    <span><strong>{format_distance(r.distance_m)}</strong></span>
                                                    <span>"·"</span>
                                                    <span>{format!("+{} m", format_thousands(r.filtered_ascend_m))}</span>
                                                    <span>"·"</span>
                                                    <span>{format_duration(r.total_time_s)}</span>
                                                    {(!leg_profile.is_empty()).then(|| view! {
                                                        <span>"·"</span>
                                                        <span class="leg-prof-chip">{leg_profile.clone()}</span>
                                                    })}
                                                    {(via_count > 0).then(|| view! {
                                                        <span>"·"</span>
                                                        <span>{format!("{via_count} via")}</span>
                                                    })}
                                                </div>
                                            })}

                                            {leg_error.map(|err| view! {
                                                <div class="leg-error-msg">{err}</div>
                                            })}

                                            {is_active.then(|| {
                                                let wpts_now = state.waypoints.get();
                                                let wlen = wpts_now.len();
                                                let fit_opt = fit_leg_coords.clone();
                                                view! {
                                                    <div class="active-leg-editor">
                                                        <ProfilePicker state=state />

                                                        <div class="nav-alt-group" role="group" aria-label="Leg Route Alternatives">
                                                            {(0u8..=3).map(|alt_i| {
                                                                let label = if alt_i == 0 { "Main".to_owned() } else { format!("Alt {alt_i}") };
                                                                view! {
                                                                    <button
                                                                        class="nav-alt-btn"
                                                                        class:active=move || state.alternative_idx.get() == alt_i
                                                                        on:click=move |_| state.alternative_idx.set(alt_i)
                                                                    >{label}</button>
                                                                }
                                                            }).collect_view()}
                                                        </div>

                                                        <div class="leg-wpt-list">
                                                            {wpts_now.into_iter().enumerate().map(|(wi, wp)| {
                                                                let is_start = wi == 0;
                                                                let is_end = wi + 1 == wlen;
                                                                let is_direct = wp.direct;
                                                                let anchor_text = if is_start {
                                                                    Some(from_anchor_label.clone())
                                                                } else if is_end {
                                                                    Some(to_anchor_label.clone())
                                                                } else {
                                                                    None
                                                                };
                                                                view! {
                                                                    <div class="leg-wpt-row" class:locked=is_start || is_end>
                                                                        <button
                                                                            class="wpt-jump"
                                                                            title="Center map on point"
                                                                            on:click=move |_| {
                                                                                state.reveal_map();
                                                                                map_bridge::pan_to(wp.lon, wp.lat);
                                                                            }
                                                                        >
                                                                            {if let Some(lbl) = anchor_text {
                                                                                let cls = if is_start { "leg-anchor-pill start" } else { "leg-anchor-pill end" };
                                                                                view! {
                                                                                    <span class=cls>
                                                                                        <IconLock />
                                                                                        <span>{lbl}</span>
                                                                                    </span>
                                                                                }.into_any()
                                                                            } else {
                                                                                view! {
                                                                                    <span class="wpt-dot via">{wi}</span>
                                                                                }.into_any()
                                                                            }}
                                                                            <span class="mono">{format!("{:.4}, {:.4}", wp.lat, wp.lon)}</span>
                                                                        </button>
                                                                        {(!is_end).then(|| view! {
                                                                            <button
                                                                                class="wpt-direct-btn"
                                                                                class:active=is_direct
                                                                                title="Toggle direct beeline to next point"
                                                                                on:click=move |_| {
                                                                                    state.push_history();
                                                                                    state.waypoints.update(|list| {
                                                                                        if let Some(item) = list.get_mut(wi) {
                                                                                            item.direct = !item.direct;
                                                                                        }
                                                                                    });
                                                                                }
                                                                            >{if is_direct { "Direct" } else { "Route" }}</button>
                                                                        })}
                                                                        {(!is_start && !is_end).then(|| view! {
                                                                            <button
                                                                                class="icon-del"
                                                                                title="Remove via-point"
                                                                                on:click=move |_| {
                                                                                    state.push_history();
                                                                                    state.waypoints.update(|list| {
                                                                                        if wi > 0 && wi + 1 < list.len() {
                                                                                            list.remove(wi);
                                                                                        }
                                                                                    });
                                                                                }
                                                                            >"×"</button>
                                                                        })}
                                                                    </div>
                                                                }
                                                            }).collect_view()}
                                                        </div>

                                                        <div class="active-leg-foot">
                                                            <span class="hint-sub">"Click map or route line to add via-points."</span>
                                                            {fit_opt.map(|cj| view! {
                                                                <button
                                                                    class="btn-compact"
                                                                    on:click=move |_| {
                                                                        state.reveal_map();
                                                                        map_bridge::fit_route(&cj);
                                                                    }
                                                                >"Fit leg"</button>
                                                            })}
                                                        </div>
                                                    </div>
                                                }
                                            })}
                                        </div>
                                    }
                                });

                                view! {
                                    <div class="parcours-group">
                                        <div class="parcours-card" class:hidden-seg=!seg_visible>
                                            <div class="parcours-card-main">
                                                <button
                                                    class="parcours-jump"
                                                    title="Zoom map to this mandatory parcours segment"
                                                    on:click=move |_| {
                                                        state.reveal_map();
                                                        map_bridge::fit_route(&seg_fit_json);
                                                    }
                                                >
                                                    <span class="parcours-badge" style=format!("background:{seg_color};")>
                                                        {format!("P{num}")}
                                                    </span>
                                                    <div class="parcours-info">
                                                        <span class="parcours-name">{seg_name}</span>
                                                        <span class="parcours-meta">
                                                            {if seg_asc > 0 {
                                                                format!(
                                                                    "{} · +{} m · {} pts",
                                                                    format_distance(seg_dist),
                                                                    format_thousands(seg_asc),
                                                                    seg_pts_len
                                                                )
                                                            } else {
                                                                format!(
                                                                    "{} · {} pts",
                                                                    format_distance(seg_dist),
                                                                    seg_pts_len
                                                                )
                                                            }}
                                                        </span>
                                                    </div>
                                                </button>
                                                <div class="parcours-seg-controls">
                                                    <button
                                                        class="seg-icon-btn"
                                                        title=if seg_visible { "Hide segment on map" } else { "Show segment on map" }
                                                        aria-label=if seg_visible { "Hide segment" } else { "Show segment" }
                                                        on:click=move |_| state.toggle_parcours_visibility(idx)
                                                    >
                                                        {if seg_visible {
                                                            view! { <IconEye /> }.into_any()
                                                        } else {
                                                            view! { <IconEyeOff /> }.into_any()
                                                        }}
                                                    </button>
                                                    <button
                                                        class="seg-icon-btn"
                                                        title="Reverse parcours direction (swap start & end)"
                                                        aria-label="Reverse parcours direction"
                                                        on:click=move |_| state.reverse_parcours_segment(idx)
                                                    >
                                                        <IconReverse />
                                                    </button>
                                                    <button
                                                        class="seg-icon-btn"
                                                        title="Move segment earlier"
                                                        aria-label="Move segment up"
                                                        disabled=idx == 0
                                                        on:click=move |_| state.move_parcours_segment(idx, -1)
                                                    >
                                                        <IconChevronUp />
                                                    </button>
                                                    <button
                                                        class="seg-icon-btn"
                                                        title="Move segment later"
                                                        aria-label="Move segment down"
                                                        disabled=is_last_seg
                                                        on:click=move |_| state.move_parcours_segment(idx, 1)
                                                    >
                                                        <IconChevronDown />
                                                    </button>
                                                    <button
                                                        class="icon-del"
                                                        title="Remove parcours segment"
                                                        aria-label="Remove parcours segment"
                                                        on:click=move |_| state.remove_parcours_segment(idx)
                                                    >"×"</button>
                                                </div>
                                            </div>
                                        </div>

                                        {next_leg_view}
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    </div>
                }.into_any()
            }}
        </div>
    }
}
