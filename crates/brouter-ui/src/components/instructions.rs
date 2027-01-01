//! Offline routing: where routes are calculated, loaded `.rd5` files and data tables.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::SegmentInfo;
use crate::state::{EngineBackend, UiState};
use crate::wasm_client::{
    WasmRouterClient, file_list_to_vec, format_file_size, load_rd5_files_into_wasm,
};
use crate::wasm_engine::{MAX_WASM_TILES_BYTES, WARN_WASM_TILES_BYTES};

const PAGE_SIZE: usize = 150;

#[component]
pub(crate) fn LoadMoreBar(
    visible_count: RwSignal<usize>,
    total: Signal<usize>,
    #[prop(default = PAGE_SIZE)] page_size: usize,
) -> impl IntoView {
    move || {
        let total = total.get();
        let limit = visible_count.get().min(total);
        (limit < total).then(|| view! {
            <div class="btn-row" style="margin-top:8px;">
                <button on:click=move |_| visible_count.update(|n| *n += page_size)>
                    {format!("Show more (+{})", (total - limit).min(page_size))}
                </button>
                <button on:click=move |_| visible_count.set(total)>
                    {format!("Show all ({total})")}
                </button>
            </div>
        })
    }
}

#[component]
fn SegmentTable(
    name_heading: &'static str,
    segments: RwSignal<Vec<SegmentInfo>>,
    #[prop(optional)] margin_top: bool,
    #[prop(optional)] on_remove: Option<Callback<String>>,
) -> impl IntoView {
    let removable = on_remove.is_some();
    let visible_segments = RwSignal::new(PAGE_SIZE);
    Effect::new(move |_| {
        segments.track();
        visible_segments.set(PAGE_SIZE);
    });
    let total = Memo::new(move |_| segments.read().len());
    view! {
        <table
            class="data-table"
            style=if margin_top { "margin-top:8px;" } else { "" }
            hidden=move || total.get() == 0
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
                {move || {
                    let limit = visible_segments.get().min(total.get());
                    segments.with(|segs| {
                        segs.iter().take(limit).map(|s| {
                            let size_str = format_file_size(s.size_bytes);
                            let name = s.name.clone();
                            let bounds = format!(
                                "{}..{}°E, {}..{}°N",
                                s.min_lon, s.max_lon, s.min_lat, s.max_lat
                            );
                            view! {
                                <tr>
                                    <td class="mono">{name.clone()}</td>
                                    <td style="font-size:11px;">{bounds}</td>
                                    <td style="text-align:right; white-space:nowrap;">{size_str}</td>
                                    {on_remove.map(|cb| {
                                        let name_for_btn = name.clone();
                                        let aria = format!("Remove {name_for_btn}");
                                        view! {
                                            <td style="text-align:right; width:24px;">
                                                <button
                                                    class="icon-btn"
                                                    title="Remove file"
                                                    aria-label=aria
                                                    on:click=move |_| cb.run(name_for_btn.clone())
                                                >"×"</button>
                                            </td>
                                        }
                                    })}
                                </tr>
                            }
                        }).collect_view()
                    })
                }}
            </tbody>
        </table>
        <LoadMoreBar visible_count=visible_segments total=total.into() />
    }
}

#[component]
pub fn DataTab(
    state: UiState,
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
) -> impl IntoView {
    let visible_rows = RwSignal::new(PAGE_SIZE);
    let wasm_status = state.wasm_status;
    let rd5_input_ref = NodeRef::<leptos::html::Input>::new();

    Effect::new(move |_| {
        state.route.track();
        visible_rows.set(PAGE_SIZE);
    });
    let road_row_total = Memo::new(move |_| {
        state
            .route
            .with(|r| r.as_ref().map_or(0, |route| route.message_rows.len()))
    });

    let load_rd5_files = move |files: web_sys::FileList| {
        load_rd5_files_into_wasm(
            file_list_to_vec(&files),
            state,
            wasm_client.with_value(Clone::clone),
        );
    };

    let remove_local_tile = Callback::new(move |name: String| {
        let op_gen = state.wasm_upload_gen.get_untracked();
        let client = wasm_client.with_value(Clone::clone);
        let removed_name = name.clone();
        spawn_local(async move {
            let (segs, _) = client.remove_segment(name).await;
            // A "Remove all files" bump supersedes this removal; ignore its stale tile list.
            if state.wasm_upload_gen.get_untracked() != op_gen {
                return;
            }
            state.local_segments.set(segs);
            state.local_files_rev.update(|rev| *rev += 1);
            wasm_status.set(Some(format!("Removed {removed_name}.")));
        });
    });

    view! {
        <div class="tab-section offline-tab">
            <div class="subcard">
                <p>"Load .rd5 files to calculate routes without a connection. The map pictures and the place search still need one, and reloading the page removes the files."</p>
                <p class="hint-sub">
                    "Get the files for your area from "
                    <a href="https://brouter.de/brouter/segments4/" target="_blank" rel="noopener noreferrer">"brouter.de"</a>
                    ". E5_N50.rd5 covers 5° to 10° east and 50° to 55° north."
                </p>
                <span class="field-title">"Calculate routes"</span>
                <div class="wasm-mode-toggle" role="group" aria-label="Calculate routes">
                    {[(EngineBackend::Server, "Online"), (EngineBackend::LocalWasm, "On this device")]
                        .into_iter()
                        .map(|(backend, label)| {
                            let active = move || state.engine_backend.get() == backend;
                            view! {
                                <button class:active=active aria-pressed=move || active().to_string()
                                    on:click=move |_| {
                                        state.backend_user_gen.update(|g| *g += 1);
                                        // It may say who calculated the routes until now.
                                        state.wasm_status.set(None);
                                        state.engine_backend.set(backend);
                                    }
                                >{label}</button>
                            }
                        })
                        .collect_view()}
                </div>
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
                    >"Load .rd5 files"</button>
                    {move || (!state.local_segments.read().is_empty()).then(|| view! {
                        <button
                            class="danger"
                            on:click=move |_| {
                                let epoch = state.wasm_upload_gen.get_untracked() + 1;
                                state.wasm_upload_gen.set(epoch);
                                wasm_client.with_value(|c| c.clear_segments(epoch));
                                state.local_segments.set(Vec::new());
                                state.local_files_rev.update(|rev| *rev += 1);
                                state.local_exports.set(None);
                                wasm_status.set(Some("Removed all files.".to_owned()));
                            }
                        >"Remove all files"</button>
                    })}
                </div>
                <p class="offline-status" role="status">{move || wasm_status.get()}</p>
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
                        <p class="hint-sub" style=if warn { "margin-top:4px; color:var(--warn); font-weight:600;" } else { "margin-top:4px;" }>
                            {format!("{used_mb:.1} of {limit_mb:.0} MB used")}
                        </p>
                    })
                }}
                <SegmentTable
                    name_heading="Loaded file"
                    segments=state.local_segments
                    margin_top=true
                    on_remove=remove_local_tile
                />
            </div>

            <details class="data-details">
                <summary>"Technical details"</summary>
                <div class="subcard">
                    <div class="subcard-title">
                        {move || format!("Files on the server ({})", state.segments.read().len())}
                    </div>
                    <p class="hint-sub" style="margin-bottom:6px;">
                        "Choose “Installed .rd5 Segments” in map layers to see tile boundaries."
                    </p>
                    <SegmentTable name_heading="File" segments=state.segments />
                </div>

                {move || {
                    let limit_req = visible_rows.get();
                    let rendered = state.route.with(|route_opt| {
                        let route = route_opt.as_ref()?;
                        let total = route.message_rows.len();
                        let limit = limit_req.min(total);
                        let rows = route
                            .message_rows
                            .iter()
                            .take(limit)
                            .map(|cols| {
                                let dist = cols
                                    .get(3)
                                    .map(|s| s.trim())
                                    .filter(|s| !s.is_empty())
                                    .map_or_else(String::new, |s| format!("{s} m"));
                                let tags = cols.get(9).cloned().unwrap_or_default();
                                (dist, tags)
                            })
                            .collect::<Vec<_>>();
                        Some((limit, total, rows))
                    });
                    let Some((limit, total, rows)) = rendered else {
                        return view! {
                            <div class="empty-hint" style="margin-top:10px;">
                                "Plan a route to see road segments and tags."
                            </div>
                        }.into_any();
                    };

                    view! {
                        <div class="subcard">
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
                                    {rows.into_iter().map(|(dist, tags)| view! {
                                        <tr>
                                            <td style="text-align:right; white-space:nowrap;">{dist}</td>
                                            <td class="mono way-tags-cell">{tags}</td>
                                        </tr>
                                    }).collect_view()}
                                </tbody>
                            </table>
                            <LoadMoreBar visible_count=visible_rows total=road_row_total.into() />
                        </div>
                    }.into_any()
                }}
            </details>
        </div>
    }
}
