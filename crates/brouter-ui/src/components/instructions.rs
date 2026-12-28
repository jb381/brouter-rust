//! Road segments / Data tables and routing engine backend controls.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::SegmentInfo;
use crate::components::icons::IconCpu;
use crate::state::{EngineBackend, UiState};
use crate::wasm_client::{WasmRouterClient, file_list_to_vec, load_rd5_files_into_wasm};
use crate::wasm_engine::{MAX_WASM_TILES_BYTES, WARN_WASM_TILES_BYTES};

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
    #[prop(optional)] on_remove: Option<Callback<String>>,
) -> impl IntoView {
    let removable = on_remove.is_some();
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
                    {removable.then(|| view! { <th></th> })}
                </tr>
            </thead>
            <tbody>
                {move || segments.get().into_iter().map(|s| {
                    let size_str = if s.size_bytes >= 1_048_576 {
                        format!("{:.1} MB", s.size_bytes as f64 / 1_048_576.0)
                    } else {
                        format!("{:.1} KB", s.size_bytes as f64 / 1024.0)
                    };
                    let tile_name = s.name.clone();
                    view! {
                        <tr>
                            <td class="mono">{s.name}</td>
                            <td style="font-size:11px;">{format!("{}..{}°E, {}..{}°N", s.min_lon, s.max_lon, s.min_lat, s.max_lat)}</td>
                            <td style="text-align:right; white-space:nowrap;">{size_str}</td>
                            {on_remove.map(|cb| {
                                let name_for_btn = tile_name.clone();
                                let aria = format!("Remove {tile_name}");
                                view! {
                                    <td style="text-align:right; width:24px;">
                                        <button
                                            class="icon-btn"
                                            title="Remove tile"
                                            aria-label=aria
                                            on:click=move |_| cb.run(name_for_btn.clone())
                                        >"×"</button>
                                    </td>
                                }
                            })}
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
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
) -> impl IntoView {
    let visible_rows = RwSignal::new(PAGE_SIZE);
    let wasm_status = RwSignal::new(None::<String>);
    let rd5_input_ref = NodeRef::<leptos::html::Input>::new();

    Effect::new(move |_| {
        let _ = state.route.get();
        visible_rows.set(PAGE_SIZE);
    });

    let load_rd5_files = move |files: web_sys::FileList| {
        load_rd5_files_into_wasm(
            file_list_to_vec(&files),
            state,
            wasm_client.with_value(Clone::clone),
            Some(wasm_status),
        );
    };

    let remove_local_tile = Callback::new(move |name: String| {
        let op_gen = state.wasm_upload_gen.get_untracked();
        let client = wasm_client.with_value(Clone::clone);
        let removed_name = name.clone();
        spawn_local(async move {
            let (segs, _) = client.remove_segment(name).await;
            // A "Clear tiles" bump supersedes this removal; ignore its stale tile list.
            if state.wasm_upload_gen.get_untracked() != op_gen {
                return;
            }
            state.local_segments.set(segs);
            wasm_status.set(Some(format!("Removed {removed_name} from browser WASM memory.")));
        });
    });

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
                                let epoch = state.wasm_upload_gen.get_untracked() + 1;
                                state.wasm_upload_gen.set(epoch);
                                wasm_client.with_value(|c| c.clear_segments(epoch));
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
                {move || {
                    let segs = state.local_segments.get();
                    if segs.is_empty() {
                        return None;
                    }
                    let total_bytes: u64 = segs.iter().fold(0u64, |a, s| a.saturating_add(s.size_bytes));
                    let used_mb = total_bytes as f64 / 1_048_576.0;
                    let limit_mb = MAX_WASM_TILES_BYTES as f64 / 1_048_576.0;
                    let warn = total_bytes > WARN_WASM_TILES_BYTES;
                    Some(view! {
                        <p class="hint-sub" style=if warn { "margin-top:4px; color:#b45309; font-weight:600;" } else { "margin-top:4px;" }>
                            {format!("Browser WASM tile memory: {used_mb:.1} / {limit_mb:.0} MB")}
                        </p>
                    })
                }}
                <SegmentTable
                    name_heading="Local WASM Tile"
                    segments=state.local_segments
                    margin_top=true
                    on_remove=remove_local_tile
                />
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
