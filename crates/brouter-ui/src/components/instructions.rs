//! Road segments / Data tables and routing engine backend controls.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::SegmentInfo;
use crate::components::icons::IconCpu;
use crate::enrichment::{fetch_poi_index_status, format_relative_age};
use crate::state::{EngineBackend, UiState};
use crate::wasm_engine::{WasmRouterStore, file_list_to_vec, load_rd5_files_into_wasm};

const PAGE_SIZE: usize = 150;

#[component]
fn LoadMoreBar(visible_count: RwSignal<usize>, limit: usize, total: usize) -> impl IntoView {
    (limit < total).then(|| view! {
        <div class="btn-row" style="margin-top:8px;">
            <button on:click=move |_| visible_count.update(|n| *n += PAGE_SIZE)>
                {format!("Show more (+{})", (total - limit).min(PAGE_SIZE))}
            </button>
            <button on:click=move |_| visible_count.set(total)>
                {format!("Show all ({total})")}
            </button>
        </div>
    })
}

#[component]
fn SegmentTable(
    name_heading: &'static str,
    segments: RwSignal<Vec<SegmentInfo>>,
    #[prop(optional)] margin_top: bool,
) -> impl IntoView {
    view! {
        <table
            class="data-table"
            style=if margin_top { "margin-top:8px;" } else { "" }
            hidden=move || segments.read().is_empty()
        >
            <thead>
                <tr>
                    <th>{name_heading}</th>
                    <th>"Bounds"</th>
                    <th style="text-align:right;">"Size"</th>
                </tr>
            </thead>
            <tbody>
                {move || segments.get().into_iter().map(|s| {
                    let size_str = if s.size_bytes >= 1_048_576 {
                        format!("{:.1} MB", s.size_bytes as f64 / 1_048_576.0)
                    } else {
                        format!("{:.1} KB", s.size_bytes as f64 / 1024.0)
                    };
                    view! {
                        <tr>
                            <td class="mono">{s.name}</td>
                            <td style="font-size:11px;">{format!("{}..{}°E, {}..{}°N", s.min_lon, s.max_lon, s.min_lat, s.max_lat)}</td>
                            <td style="text-align:right; white-space:nowrap;">{size_str}</td>
                        </tr>
                    }
                }).collect_view()}
            </tbody>
        </table>
    }
}

#[component]
pub fn DataTab(
    state: UiState,
    wasm_store: StoredValue<WasmRouterStore, LocalStorage>,
) -> impl IntoView {
    let visible_rows = RwSignal::new(PAGE_SIZE);
    let wasm_status = RwSignal::new(None::<String>);
    let poi_status_loading = RwSignal::new(false);
    let poi_status_err = RwSignal::new(None::<String>);
    let rd5_input_ref = NodeRef::<leptos::html::Input>::new();

    // Lazily inspect `/api/pois/status` only when the user actually opens the Data tab
    // (never on initial page load so scale-to-zero Cloud Run instances are not woken unnecessarily).
    let refresh_poi_status = move || {
        poi_status_loading.set(true);
        poi_status_err.set(None);
        spawn_local(async move {
            match fetch_poi_index_status().await {
                Ok(status) => state.poi_index_status.set(Some(status)),
                Err(e) => poi_status_err.set(Some(e)),
            }
            poi_status_loading.set(false);
        });
    };
    if state.poi_index_status.get_untracked().is_none() {
        refresh_poi_status();
    }

    Effect::new(move |_| {
        let _ = state.route.get();
        visible_rows.set(PAGE_SIZE);
    });

    let load_rd5_files = move |files: web_sys::FileList| {
        load_rd5_files_into_wasm(file_list_to_vec(&files), state, wasm_store, Some(wasm_status));
    };

    view! {
        <div class="tab-section">
            <div class="subcard">
                <div class="subcard-header">
                    <span class="subcard-title" style="display:inline-flex;align-items:center;gap:6px;">
                        <IconCpu />
                        <span>"Routing engine"</span>
                    </span>
                </div>
                <div class="wasm-mode-toggle" role="group" aria-label="Routing Engine Backend">
                    <button
                        class:active=move || state.engine_backend.get() == EngineBackend::Server
                        on:click=move |_| {
                            state.backend_user_gen.update(|g| *g += 1);
                            state.engine_backend.set(EngineBackend::Server);
                        }
                    >"Server API"</button>
                    <button
                        class:active=move || state.engine_backend.get() == EngineBackend::LocalWasm
                        on:click=move |_| {
                            state.backend_user_gen.update(|g| *g += 1);
                            state.engine_backend.set(EngineBackend::LocalWasm);
                        }
                    >"Local (WASM)"</button>
                </div>
                <p class="hint-sub" style="margin:6px 0;">
                    {move || match state.engine_backend.get() {
                        EngineBackend::Server => "Routes are calculated by the BRouter server.",
                        EngineBackend::LocalWasm => "Routes are calculated in this browser using your local .rd5 tiles.",
                    }}
                </p>
                <input
                    type="file"
                    accept=".rd5"
                    multiple=true
                    style="display:none"
                    node_ref=rd5_input_ref
                    on:change=move |ev| {
                        if let Some(target) = ev.target()
                            && let Some(input) = target.dyn_ref::<web_sys::HtmlInputElement>()
                            && let Some(files) = input.files()
                        {
                            load_rd5_files(files);
                            input.set_value("");
                        }
                    }
                />
                <div class="btn-row">
                    <button
                        class="primary"
                        on:click=move |_| {
                            if let Some(el) = rd5_input_ref.get() {
                                el.click();
                            }
                        }
                    >"Load .rd5 tiles"</button>
                    {move || (!state.local_segments.get().is_empty()).then(|| view! {
                        <button
                            class="danger"
                            on:click=move |_| {
                                state.wasm_upload_gen.update(|g| *g += 1);
                                wasm_store.update_value(|s| s.clear_segments());
                                state.local_segments.set(Vec::new());
                                state.local_exports.set(None);
                                wasm_status.set(Some("Cleared local WASM tiles.".to_owned()));
                            }
                        >"Clear tiles"</button>
                    })}
                </div>
                {move || wasm_status.get().map(|msg| view! {
                    <p class="hint-sub" style="margin-top:6px;">{msg}</p>
                })}
                <SegmentTable name_heading="Local WASM Tile" segments=state.local_segments margin_top=true />
            </div>

            <div class="subcard" style="margin-top:10px;">
                <div class="subcard-header">
                    <span class="subcard-title">"Server POI index"</span>
                    <button
                        class="btn-compact"
                        disabled=move || poi_status_loading.get()
                        on:click=move |_| refresh_poi_status()
                    >{move || if poi_status_loading.get() { "Checking…" } else { "Refresh" }}</button>
                </div>
                {move || {
                    if let Some(err) = poi_status_err.get() {
                        return view! {
                            <p class="hint-sub">{format!("Server POI index unavailable ({err}). Explore Places uses live OpenStreetMap APIs.")}</p>
                        }.into_any();
                    }
                    let Some(st) = state.poi_index_status.get() else {
                        return view! {
                            <p class="hint-sub">"Checking server POI index…"</p>
                        }.into_any();
                    };
                    if st.enabled && st.available {
                        let now_secs = (js_sys::Date::now() / 1000.0).floor().max(0.0) as u64;
                        let age = st
                            .source_timestamp
                            .or(st.built_at)
                            .map(|ts| format_relative_age(ts, now_secs))
                            .unwrap_or_else(|| "unknown".to_owned());
                        let rel = st.release.unwrap_or_else(|| "active".to_owned());
                        view! {
                            <div class="poi-index-summary">
                                <div class="poi-provenance-row">
                                    <span>"Status"</span>
                                    <span class="poi-index-active">"Active (hybrid fallback enabled)"</span>
                                </div>
                                <div class="poi-provenance-row">
                                    <span>"Release"</span>
                                    <span>{format!("{rel} · updated {age}")}</span>
                                </div>
                                <div class="poi-provenance-row">
                                    <span>"Indexed tiles"</span>
                                    <span>{format!("{} ({} with POIs, {} verified empty)", st.tile_count, st.present_tile_count, st.empty_tile_count)}</span>
                                </div>
                                <div class="poi-provenance-row">
                                    <span>"Indexed places"</span>
                                    <span>{st.total_records.to_string()}</span>
                                </div>
                            </div>
                        }.into_any()
                    } else {
                        view! {
                            <p class="hint-sub">
                                "No local POI release installed on this server yet. Explore Places automatically queries live OpenStreetMap (Postpass / Overpass)."
                            </p>
                        }.into_any()
                    }
                }}
            </div>

            <div class="subcard" style="margin-top:10px;">
                <div class="subcard-title">
                    {move || format!("Server tiles ({})", state.segments.get().len())}
                </div>
                <p class="hint-sub" style="margin-bottom:6px;">
                    "Choose “Installed .rd5 Segments” in map layers to see tile boundaries."
                </p>
                <SegmentTable name_heading="Segment" segments=state.segments />
            </div>

            {move || {
                let Some(route) = state.route.get() else {
                    return view! {
                        <div class="empty-hint" style="margin-top:10px;">
                            "Plan a route to see road segments and tags."
                        </div>
                    }.into_any();
                };

                let total = route.message_rows.len();
                let limit = visible_rows.get().min(total);
                let rows = route.message_rows.into_iter().take(limit).collect::<Vec<_>>();
                view! {
                    <div class="subcard" style="margin-top:10px;">
                        <div class="subcard-title">
                            {format!("Road segments ({limit} / {total})")}
                        </div>
                        <table class="data-table">
                            <thead>
                                <tr>
                                    <th style="text-align:right;">"Dist"</th>
                                    <th>"OSM Way Tags"</th>
                                </tr>
                            </thead>
                            <tbody>
                                {rows.into_iter().map(|cols| {
                                    let dist = cols
                                        .get(3)
                                        .map(|s| s.trim())
                                        .filter(|s| !s.is_empty())
                                        .map_or_else(String::new, |s| format!("{s} m"));
                                    let tags = cols.get(9).cloned().unwrap_or_default();
                                    view! {
                                        <tr>
                                            <td style="text-align:right; white-space:nowrap;">{dist}</td>
                                            <td class="mono way-tags-cell">{tags}</td>
                                        </tr>
                                    }
                                }).collect_view()}
                            </tbody>
                        </table>
                        <LoadMoreBar visible_count=visible_rows limit=limit total=total />
                    </div>
                }.into_any()
            }}
        </div>
    }
}
