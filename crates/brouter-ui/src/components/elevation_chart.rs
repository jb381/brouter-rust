//! Interactive BRouter-web style elevation profile chart with slope coloring,
//! crisp HTML axis/tooltip overlays (zero SVG text distortion), and map hover/click sync.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, MouseEvent};

use crate::api::slope_color;
use crate::components::icons::{IconDirections, IconElevation, IconLock, IconMapPin, IconSun};
use crate::map_bridge;
use crate::state::{DrawMode, ExploreSection, RouteColorMode, SidebarTab, UiState};

#[component]
pub fn ElevationChart(
    state: UiState,
    tools_open: RwSignal<bool>,
    children: Children,
) -> impl IntoView {
    const W: f64 = 1000.0;
    const H: f64 = 120.0;
    const PAD_T: f64 = 8.0;
    const PAD_B: f64 = 4.0;

    let locked = move || state.draw_mode.get() == DrawMode::Locked;
    let open_explore = move |section| {
        tools_open.set(false);
        state.explore_section.set(section);
        state.open_ride_panel(SidebarTab::Explore);
    };

    view! {
        <section hidden=move || state.route.read().is_none() class="elevation-drawer" class:elevation-collapsed=move || !state.elevation_open.get()>
            <div class="elevation-header">
                <div class="elevation-header-left" role="group" aria-label="Route tools">
                    <button class="ride-shortcut" aria-controls="planner" on:click=move |_| {
                        tools_open.set(false);
                        state.open_ride_panel(SidebarTab::Turns);
                    }><IconDirections />"Turns"</button>
                    <button class="ride-shortcut" aria-controls="planner"
                        on:click=move |_| open_explore(ExploreSection::Places)
                    ><IconMapPin />"Places"</button>
                    <button class="ride-shortcut" aria-controls="planner"
                        on:click=move |_| open_explore(ExploreSection::Weather)
                    ><IconSun />"Weather"</button>
                    <button
                        class="ele-collapse-btn"
                        title="Toggle elevation profile"
                        aria-expanded=move || state.elevation_open.get().to_string()
                        on:click=move |_| {
                            tools_open.set(false);
                            state.elevation_open.update(|o| *o = !*o);
                            map_bridge::invalidate_size();
                        }
                    >
                        <IconElevation />
                        "Elevation"
                    </button>
                    <button class="pin-lock"
                        aria-pressed=move || locked().to_string()
                        title="Prevent taps and drags from changing waypoints"
                        on:click=move |_| {
                            tools_open.set(false);
                            state.roundtrip_open.set(false);
                            state.draw_mode.set(if locked() { DrawMode::Waypoint } else { DrawMode::Locked });
                        }
                    ><IconLock />{move || if locked() { "Unlock" } else { "Lock pins" }}</button>
                    {move || state.route.read().as_ref().and_then(|r| {
                        let mut min_e = f64::INFINITY;
                        let mut max_e = f64::NEG_INFINITY;
                        for p in &r.points {
                            if let Some(e) = p.ele {
                                min_e = min_e.min(e);
                                max_e = max_e.max(e);
                            }
                        }
                        min_e.is_finite().then(|| view! {
                            <span class="ele-range-badge">
                                {format!("{min_e:.0} m – {max_e:.0} m")}
                            </span>
                        })
                    })}
                    {move || state.weather_report.get().map(|rep| {
                        let kind = rep.overall_wind_kind();
                        let style = format!("color:{}; border-color:{}33;", kind.color(), kind.color());
                        view! {
                            <span class="ele-weather-badge" style=style title="Route weather & average wind effect">
                                {format!(
                                    "{:.0}–{:.0}°C · {}% rain · {}",
                                    rep.min_temp_c,
                                    rep.max_temp_c,
                                    rep.max_precip_prob_pct,
                                    kind.label(),
                                )}
                            </span>
                        }
                    })}
                </div>

                <div class="elevation-header-right">
                    <div class="slope-legend" title="Terrain gradient (%)">
                        <span class="legend-chip"><i style="background:#15803d;"></i>"-6%"</span>
                        <span class="legend-chip"><i style="background:#22c55e;"></i>"-2%"</span>
                        <span class="legend-chip"><i style="background:#2563eb;"></i>"0%"</span>
                        <span class="legend-chip"><i style="background:#eab308;"></i>"+3%"</span>
                        <span class="legend-chip"><i style="background:#f97316;"></i>"+6%"</span>
                        <span class="legend-chip"><i style="background:#dc2626;"></i>"+8%+"</span>
                    </div>
                    <div class="seg-toggle" title="Route line color mode on map">
                        <button
                            class:active=move || state.route_color_mode.get() == RouteColorMode::Slope
                            on:click=move |_| state.route_color_mode.set(RouteColorMode::Slope)
                        >"Slope"</button>
                        <button
                            class:active=move || state.route_color_mode.get() == RouteColorMode::Classic
                            on:click=move |_| state.route_color_mode.set(RouteColorMode::Classic)
                        >"Blue"</button>
                    </div>
                </div>
                <div class="route-actions">{children()}</div>
            </div>

            {move || state.elevation_open.get().then(|| {
                let Some(route) = state.route.get() else {
                    return view! {
                        <div class="elevation-empty">
                            "Click two or more points on the map to plan a route and inspect its elevation & slope profile."
                        </div>
                    }.into_any();
                };

                let pts = route.points;
                if pts.len() < 2 {
                    return view! { <div class="elevation-empty">"Not enough trackpoints."</div> }.into_any();
                }

                let max_dist = pts.last().map_or(1.0, |p| p.cum_dist_m).max(1.0);
                let mut min_ele = f64::INFINITY;
                let mut max_ele = f64::NEG_INFINITY;
                for p in &pts {
                    if let Some(e) = p.ele {
                        min_ele = min_ele.min(e);
                        max_ele = max_ele.max(e);
                    }
                }
                if !min_ele.is_finite() {
                    return view! {
                        <div class="elevation-empty">"No elevation data available for this route."</div>
                    }.into_any();
                }

                let span = (max_ele - min_ele).max(10.0);
                let plot_h = H - PAD_T - PAD_B;
                let bottom_y = PAD_T + plot_h;
                let mid_ele = (min_ele + max_ele) * 0.5;

                // Downsample rendered SVG vertices to <= 450 buckets for instant 60fps rendering on 600 km routes
                let n = pts.len();
                let step = (n / 450).max(1);
                let mut sample_idx: Vec<usize> = (0..n).step_by(step).collect();
                if *sample_idx.last().unwrap() != n - 1 {
                    sample_idx.push(n - 1);
                }

                let mut area_pts = String::with_capacity(sample_idx.len() * 14 + 32);
                let mut colored_runs: Vec<(&'static str, String)> = Vec::new();
                for (si, &pi) in sample_idx.iter().enumerate() {
                    let p = &pts[pi];
                    let x = (p.cum_dist_m / max_dist) * W;
                    let e = p.ele.unwrap_or(min_ele);
                    let y = PAD_T + (1.0 - (e - min_ele) / span) * plot_h;
                    if si > 0 {
                        area_pts.push(' ');
                    }
                    area_pts.push_str(&format!("{x:.1},{y:.1}"));

                    if si > 0 {
                        let prev = &pts[sample_idx[si - 1]];
                        let px = (prev.cum_dist_m / max_dist) * W;
                        let pe = prev.ele.unwrap_or(min_ele);
                        let py = PAD_T + (1.0 - (pe - min_ele) / span) * plot_h;
                        let col = slope_color((prev.grade_pct + p.grade_pct) * 0.5);
                        if let Some((last_col, path_str)) = colored_runs.last_mut()
                            && *last_col == col
                        {
                            path_str.push_str(&format!(" L{x:.1},{y:.1}"));
                        } else {
                            colored_runs.push((col, format!("M{px:.1},{py:.1} L{x:.1},{y:.1}")));
                        }
                    }
                }
                area_pts.push_str(&format!(" {W:.1},{bottom_y:.1} 0.0,{bottom_y:.1}"));

                let find_nearest = {
                    let pts_ref = pts.clone();
                    move |ev: &MouseEvent| -> Option<usize> {
                        let target = ev.current_target()?;
                        let el = target.dyn_into::<Element>().ok()?;
                        let rect = el.get_bounding_client_rect();
                        if rect.width() <= 0.0 {
                            return None;
                        }
                        let frac = ((f64::from(ev.client_x()) - rect.left()) / rect.width()).clamp(0.0, 1.0);
                        let target_dist = frac * max_dist;
                        let idx = match pts_ref.binary_search_by(|p| {
                            p.cum_dist_m
                                .partial_cmp(&target_dist)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        }) {
                            Ok(i) => i,
                            Err(0) => 0,
                            Err(i) if i >= pts_ref.len() => pts_ref.len() - 1,
                            Err(i) => {
                                let d_prev = (target_dist - pts_ref[i - 1].cum_dist_m).abs();
                                let d_next = (pts_ref[i].cum_dist_m - target_dist).abs();
                                if d_prev <= d_next { i - 1 } else { i }
                            }
                        };
                        Some(idx)
                    }
                };

                let find_move = find_nearest.clone();
                let on_mouse_move = move |ev: MouseEvent| {
                    if let Some(idx) = find_move(&ev) {
                        state.hovered_point_idx.set(Some(idx));
                    }
                };

                let pts_click = pts.clone();
                let on_click = move |ev: MouseEvent| {
                    if let Some(idx) = find_nearest(&ev)
                        && let Some(pt) = pts_click.get(idx)
                    {
                        map_bridge::pan_to(pt.lon, pt.lat);
                    }
                };

                let on_mouse_leave = move |_| {
                    state.hovered_point_idx.set(None);
                };

                let pts_hover = pts.clone();
                let hover_overlay = move || {
                    let idx = state.hovered_point_idx.get()?;
                    let pt = pts_hover.get(idx)?;
                    let x_pct = (pt.cum_dist_m / max_dist * 100.0).clamp(0.0, 100.0);
                    let e = pt.ele.unwrap_or(min_ele);
                    let y_pct = ((PAD_T + (1.0 - (e - min_ele) / span) * plot_h) / H * 100.0)
                        .clamp(0.0, 100.0);
                    let dist_str = if pt.cum_dist_m >= 1000.0 {
                        format!("{:.2} km", pt.cum_dist_m / 1000.0)
                    } else {
                        format!("{:.0} m", pt.cum_dist_m)
                    };
                    let ele_str = format!("{e:.0} m");
                    let grade_str = format!("{:+.1}%", pt.grade_pct);
                    let grade_col = if pt.grade_pct <= -6.0 {
                        "#4ade80"
                    } else if pt.grade_pct <= -2.0 {
                        "#86efac"
                    } else if pt.grade_pct < 2.0 {
                        "#60a5fa"
                    } else if pt.grade_pct < 5.0 {
                        "#fde047"
                    } else if pt.grade_pct < 8.0 {
                        "#fb923c"
                    } else {
                        "#f87171"
                    };
                    let flip_left = x_pct > 75.0;
                    let tip_style = if flip_left {
                        format!("right: {:.2}%;", 100.0 - x_pct + 1.2)
                    } else {
                        format!("left: {:.2}%;", x_pct + 1.2)
                    };
                    Some(view! {
                        <div class="ele-crosshair" style=format!("left:{x_pct:.3}%;")></div>
                        <div class="ele-dot" style=format!("left:{x_pct:.3}%; top:{y_pct:.3}%;")></div>
                        <div class="ele-tooltip" style=tip_style>
                            <strong>{dist_str}</strong>
                            <span>" · "</span>
                            <span>{ele_str}</span>
                            <span>" · "</span>
                            <span style=format!("color:{grade_col}; font-weight:700;")>{grade_str}</span>
                        </div>
                    })
                };

                let km_total = max_dist / 1000.0;
                let ticks: Vec<String> = (0..=4)
                    .map(|k| {
                        let d = km_total * f64::from(k) / 4.0;
                        if km_total < 5.0 {
                            format!("{d:.2} km")
                        } else if km_total < 50.0 {
                            format!("{d:.1} km")
                        } else {
                            format!("{d:.0} km")
                        }
                    })
                    .collect();

                view! {
                    <div class="elevation-chart-wrap">
                        <div class="ele-yaxis">
                            <span>{format!("{max_ele:.0} m")}</span>
                            <span>{format!("{mid_ele:.0} m")}</span>
                            <span>{format!("{min_ele:.0} m")}</span>
                        </div>
                        <div class="ele-plot-col">
                            <div
                                class="ele-plot-area"
                                on:mousemove=on_mouse_move
                                on:mouseleave=on_mouse_leave
                                on:click=on_click
                            >
                                <svg
                                    class="elevation-svg"
                                    viewBox=format!("0 0 {W} {H}")
                                    preserveAspectRatio="none"
                                >
                                    <defs>
                                        <linearGradient id="eleFill" x1="0" y1="0" x2="0" y2="1">
                                            <stop offset="0%" stop-color="#315bee" stop-opacity="0.32" />
                                            <stop offset="100%" stop-color="#315bee" stop-opacity="0.03" />
                                        </linearGradient>
                                    </defs>
                                    <line x1="0" y1=PAD_T x2=W y2=PAD_T stroke="#e2e8f0" stroke-width="1" vector-effect="non-scaling-stroke" />
                                    <line x1="0" y1={PAD_T + plot_h * 0.5} x2=W y2={PAD_T + plot_h * 0.5} stroke="#e2e8f0" stroke-width="1" stroke-dasharray="4 4" vector-effect="non-scaling-stroke" />
                                    <line x1="0" y1=bottom_y x2=W y2=bottom_y stroke="#cbd5e1" stroke-width="1" vector-effect="non-scaling-stroke" />
                                    <polygon points=area_pts fill="url(#eleFill)" />
                                    {colored_runs.into_iter().map(|(col, d)| view! {
                                        <path
                                            d=d
                                            fill="none"
                                            stroke=col
                                            stroke-width="2.4"
                                            stroke-linejoin="round"
                                            stroke-linecap="round"
                                            vector-effect="non-scaling-stroke"
                                        />
                                    }).collect_view()}
                                </svg>
                                {hover_overlay}
                            </div>
                            <div class="ele-xaxis">
                                {ticks.into_iter().map(|t| view! { <span>{t}</span> }).collect_view()}
                            </div>
                        </div>
                    </div>
                }.into_any()
            })}
        </section>
    }
}
