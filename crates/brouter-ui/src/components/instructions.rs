//! Paginated Turn-by-Turn Instructions and Way Segments / Data tables
//! (renders instantaneously even on 500+ km routes with thousands of turns).

use leptos::prelude::*;

use crate::components::icons::TurnArrow;
use crate::map_bridge;
use crate::state::UiState;

const PAGE_SIZE: usize = 150;

#[component]
pub fn TurnsTab(state: UiState) -> impl IntoView {
    let visible_count = RwSignal::new(PAGE_SIZE);

    Effect::new(move |_| {
        let _ = state.route.get();
        visible_count.set(PAGE_SIZE);
    });

    view! {
        {move || {
            let Some(route) = state.route.get() else {
                return view! {
                    <div class="empty-hint">
                        "Compute a route to inspect turn-by-turn navigation instructions."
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
                        <span>{format!("Showing {limit} of {total} turn instructions")}</span>
                        <span class="hint-sub">"Click row to pan map"</span>
                    </div>
                    <table class="data-table">
                        <thead>
                            <tr>
                                <th style="width:28px;">""</th>
                                <th>"Instruction"</th>
                                <th style="text-align:right;">"Dist"</th>
                                <th style="text-align:right;">"Angle"</th>
                            </tr>
                        </thead>
                        <tbody>
                            {hints.into_iter().map(|h| {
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
                                        on:mouseenter=move |_| state.hovered_point_idx.set(Some(idx))
                                        on:mouseleave=move |_| state.hovered_point_idx.set(None)
                                        on:click=move |_| {
                                            if let Some((lon, lat)) = pt_pos {
                                                state.hovered_point_idx.set(Some(idx));
                                                map_bridge::pan_to(lon, lat);
                                            }
                                        }
                                    >
                                        <td class="turn-icon"><TurnArrow cmd_idx=h.cmd_idx /></td>
                                        <td>{h.label()}</td>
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
pub fn DataTab(state: UiState) -> impl IntoView {
    let visible_rows = RwSignal::new(PAGE_SIZE);

    Effect::new(move |_| {
        let _ = state.route.get();
        visible_rows.set(PAGE_SIZE);
    });

    view! {
        <div class="tab-section">
            <div class="subcard">
                <div class="subcard-title">
                    {move || format!("Installed .rd5 Segments ({})", state.segments.get().len())}
                </div>
                <p class="hint-sub" style="margin-bottom:6px;">
                    "Toggle \"Installed .rd5 Segments\" in the top-right map Layers control to show tile boundaries."
                </p>
                <table class="data-table">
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
                            "Compute a route to inspect OSM way tags and per-segment costs."
                        </div>
                    }.into_any();
                };

                let total = route.message_rows.len();
                let limit = visible_rows.get().min(total);
                let rows = route.message_rows.into_iter().take(limit).collect::<Vec<_>>();
                view! {
                    <div class="subcard" style="margin-top:10px;">
                        <div class="subcard-title">
                            {format!("Way Segments ({limit} / {total})")}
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
