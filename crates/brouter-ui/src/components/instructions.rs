//! Paginated Turn-by-Turn Instructions and Road segments / Data tables
//! (renders instantaneously even on 500+ km routes with thousands of turns).

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::components::icons::{IconCpu, IconDirections, TurnArrow};
use crate::map_bridge;
use crate::state::{EngineBackend, UiState};
use crate::wasm_engine::WasmRouterStore;

const PAGE_SIZE: usize = 150;

#[component]
pub fn TurnsTab(state: UiState) -> impl IntoView {
    // Restore the page containing the last turn inspected, even on a long route.
    let page_end = state.selected_turn.get_untracked().unwrap_or(0) / PAGE_SIZE + 1;
    let visible_count = RwSignal::new(page_end * PAGE_SIZE);
    Effect::watch(
        move || state.route.track(),
        move |_, _, _| visible_count.set(PAGE_SIZE),
        false,
    );

    view! {
        {move || {
            let Some(route) = state.route.get() else {
                return view! {
                    <div class="empty-hint">
                        <IconDirections />
                        <strong>"No directions yet"</strong>
                        "Add a start and destination to see each turn."
                        <button on:click=move |_| state.sidebar_tab.set(crate::state::SidebarTab::Waypoints)>"Open planner"</button>
                    </div>
                }.into_any();
            };

            let total = route.voice_hints.len();
            let limit = visible_count.get().min(total);
            let pts = route.points;

            if total == 0 {
                return view! {
                    <div class="empty-hint">
                        "No turn instructions generated (check turnInstructionMode in Profile parameters)."
                    </div>
                }.into_any();
            }

            let hints = route.voice_hints.into_iter().take(limit).collect::<Vec<_>>();
            view! {
                <div class="tab-section">
                    <div class="section-meta">
                        <span>{format!("{limit} of {total} turns")}</span>
                        <span class="hint-sub">"Select a turn to locate it"</span>
                    </div>
                    <table class="data-table turns-table">
                        <thead>
                            <tr>
                                <th style="width:28px;">""</th>
                                <th>"Instruction"</th>
                                <th style="text-align:right;">"Dist"</th>
                                <th style="text-align:right;">"Angle"</th>
                            </tr>
                        </thead>
                        <tbody>
                            {hints.into_iter().enumerate().map(|(turn, h)| {
                                let idx = h.index_in_track;
                                let pt_pos = pts.get(idx).map(|p| (p.lon, p.lat));
                                let dist_str = if h.dist_m >= 1000.0 {
                                    format!("{:.1} km", h.dist_m / 1000.0)
                                } else {
                                    format!("{:.0} m", h.dist_m)
                                };
                                view! {
                                    <tr
                                        class="clickable-row"
                                        class:selected-turn=move || state.selected_turn.get() == Some(turn)
                                        on:mouseenter=move |_| state.hovered_point_idx.set(Some(idx))
                                        on:mouseleave=move |_| state.hovered_point_idx.set(None)
                                    >
                                        <td class="turn-icon"><TurnArrow cmd_idx=h.cmd_idx /></td>
                                        <td>
                                            <button class="turn-jump" on:click=move |_| {
                                                if let Some((lon, lat)) = pt_pos {
                                                    state.selected_turn.set(Some(turn));
                                                    state.hovered_point_idx.set(Some(idx));
                                                    state.reveal_map();
                                                    map_bridge::pan_to_zoom(lon, lat, 16);
                                                }
                                            }>{h.label()}</button>
                                        </td>
                                        <td style="text-align:right; white-space:nowrap;">{dist_str}</td>
                                        <td style="text-align:right; color:var(--muted);">{format!("{}°", h.angle)}</td>
                                    </tr>
                                }
                            }).collect_view()}
                        </tbody>
                    </table>
                    {(limit < total).then(|| view! {
                        <div class="btn-row" style="margin-top:8px;">
                            <button on:click=move |_| visible_count.update(|n| *n += PAGE_SIZE)>
                                {format!("Show more (+{})", (total - limit).min(PAGE_SIZE))}
                            </button>
                            <button on:click=move |_| visible_count.set(total)>
                                {format!("Show all ({total})")}
                            </button>
                        </div>
                    })}
                </div>
            }.into_any()
        }}
    }
}

#[component]
pub fn DataTab(
    state: UiState,
    wasm_store: StoredValue<WasmRouterStore, LocalStorage>,
) -> impl IntoView {
    let visible_rows = RwSignal::new(PAGE_SIZE);
    let wasm_status = RwSignal::new(None::<String>);
    let rd5_input_ref = NodeRef::<leptos::html::Input>::new();

    Effect::new(move |_| {
        let _ = state.route.get();
        visible_rows.set(PAGE_SIZE);
    });

    let load_rd5_files = move |files: web_sys::FileList| {
        let count = files.length();
        if count == 0 {
            return;
        }
        let mut file_vec = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Some(f) = files.get(i) {
                file_vec.push(f);
            }
        }
        let upload_gen = state.wasm_upload_gen.get_untracked();
        let backend_gen = state.backend_user_gen.get_untracked();
        wasm_status.set(Some(format!("Loading {} .rd5 file(s)...", file_vec.len())));
        spawn_local(async move {
            let mut loaded = 0usize;
            let mut last_err = None;
            for file in file_vec {
                let name = file.name();
                match JsFuture::from(file.array_buffer()).await {
                    Ok(buf) => {
                        if state.wasm_upload_gen.get_untracked() != upload_gen {
                            return;
                        }
                        let bytes = js_sys::Uint8Array::new(&buf).to_vec();
                        let mut res = Err(String::new());
                        wasm_store.update_value(|store| {
                            res = store.insert_rd5(&name, bytes);
                        });
                        match res {
                            Ok(_) => loaded += 1,
                            Err(e) => last_err = Some(e),
                        }
                    }
                    Err(_) => {
                        last_err = Some(format!("Failed reading file `{name}`"));
                    }
                }
            }
            if state.wasm_upload_gen.get_untracked() != upload_gen {
                return;
            }
            let segs = wasm_store.with_value(|s| s.list_segments());
            state.local_segments.set(segs);
            if loaded > 0 && state.backend_user_gen.get_untracked() == backend_gen {
                state.engine_backend.set(EngineBackend::LocalWasm);
            }
            if let Some(err) = last_err {
                wasm_status.set(Some(format!("Loaded {loaded}; error: {err}")));
            } else {
                wasm_status.set(Some(format!(
                    "Loaded {loaded} .rd5 tile(s) into browser WASM memory."
                )));
            }
        });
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
                {move || {
                    let local = state.local_segments.get();
                    (!local.is_empty()).then(|| view! {
                        <table class="data-table" style="margin-top:8px;">
                            <thead>
                                <tr>
                                    <th>"Local WASM Tile"</th>
                                    <th>"Bounds"</th>
                                    <th style="text-align:right;">"Size"</th>
                                </tr>
                            </thead>
                            <tbody>
                                {local.into_iter().map(|s| {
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
                    })
                }}
            </div>

            <div class="subcard" style="margin-top:10px;">
                <div class="subcard-title">
                    {move || format!("Server tiles ({})", state.segments.get().len())}
                </div>
                <p class="hint-sub" style="margin-bottom:6px;">
                    "Choose “Installed .rd5 Segments” in map layers to see tile boundaries."
                </p>
                <table class="data-table" hidden=move || state.segments.read().is_empty()>
                    <thead>
                        <tr>
                            <th>"Segment"</th>
                            <th>"Bounds"</th>
                            <th style="text-align:right;">"Size"</th>
                        </tr>
                    </thead>
                    <tbody>
                        {move || state.segments.get().into_iter().map(|s| {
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
            </div>

            {move || {
                let Some(route) = state.route.get() else {
                    return view! {
                        <div class="empty-hint" style="margin-top:10px;">
                            "Road tags and segment costs appear here after you plan a route."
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
                                    <th style="text-align:right;">"Cost/km"</th>
                                    <th>"OSM Way Tags"</th>
                                </tr>
                            </thead>
                            <tbody>
                                {rows.into_iter().map(|cols| {
                                    let dist = cols.get(3).cloned().unwrap_or_default();
                                    let cpk = cols.get(4).cloned().unwrap_or_default();
                                    let tags = cols.get(9).cloned().unwrap_or_default();
                                    view! {
                                        <tr>
                                            <td style="text-align:right; white-space:nowrap;">{format!("{dist} m")}</td>
                                            <td style="text-align:right; white-space:nowrap;">{cpk}</td>
                                            <td class="mono way-tags-cell">{tags}</td>
                                        </tr>
                                    }
                                }).collect_view()}
                            </tbody>
                        </table>
                        {(limit < total).then(|| view! {
                            <div class="btn-row" style="margin-top:8px;">
                                <button on:click=move |_| visible_rows.update(|n| *n += PAGE_SIZE)>
                                    {format!("Show more (+{})", (total - limit).min(PAGE_SIZE))}
                                </button>
                                <button on:click=move |_| visible_rows.set(total)>
                                    {format!("Show all ({total})")}
                                </button>
                            </div>
                        })}
                    </div>
                }.into_any()
            }}
        </div>
    }
}
