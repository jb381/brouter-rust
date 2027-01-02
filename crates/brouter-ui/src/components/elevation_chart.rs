//! Interactive BRouter-web style elevation profile chart with slope coloring,
//! crisp HTML axis/tooltip overlays (zero SVG text distortion), and map hover, click and range selection.

use std::fmt::Write as _;
use std::ops::Index;

use brouter_core::OutputFormat;
use brouter_core::climbs::{Category, Climb};
use leptos::ev;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, KeyboardEvent, PointerEvent};

use crate::api::{RoutePoint, slope_color, tag_display_name, track_index};
use crate::components::export_panel::DownloadButton;
use crate::components::icons::{
    IconChevronDown, IconChevronUp, IconElevation, IconGrid, IconMapPin, IconSun,
};
use crate::components::sidebar::{format_distance, format_duration, format_thousands};
use crate::components::squadrats_panel::upgrades;
use crate::map_bridge;
use crate::state::{ExploreSection, RouteColorMode, SidebarTab, UiState};
use crate::wasm_client::WasmRouterClient;

fn elevation_bounds(points: &[RoutePoint]) -> Option<(f64, f64)> {
    elevation_bounds_iter(points.iter())
}

fn elevation_bounds_iter<'a>(points: impl Iterator<Item = &'a RoutePoint>) -> Option<(f64, f64)> {
    let mut min_e = f64::INFINITY;
    let mut max_e = f64::NEG_INFINITY;
    for p in points {
        if let Some(e) = p.ele {
            min_e = min_e.min(e);
            max_e = max_e.max(e);
        }
    }
    min_e.is_finite().then_some((min_e, max_e))
}

/// Borrowed view over a route elevation profile with optional interpolated start/end edges,
/// avoiding cloning the zoomed interior slice.
struct VisibleProfile<'a> {
    start: Option<RoutePoint>,
    middle: &'a [RoutePoint],
    end: Option<RoutePoint>,
}

impl<'a> VisibleProfile<'a> {
    fn full(points: &'a [RoutePoint]) -> Self {
        Self {
            start: None,
            middle: points,
            end: None,
        }
    }

    fn len(&self) -> usize {
        usize::from(self.start.is_some()) + self.middle.len() + usize::from(self.end.is_some())
    }

    fn elevation_bounds(&self) -> Option<(f64, f64)> {
        elevation_bounds_iter(
            self.start
                .iter()
                .chain(self.middle.iter())
                .chain(self.end.iter()),
        )
    }

    /// Keep the low and high point of each bucket in track order. A fixed
    /// stride can skip a whole summit between adjacent rendered vertices.
    fn sample_indices(&self) -> Vec<usize> {
        const LIMIT: usize = 450;
        let len = self.len();
        if len <= LIMIT {
            return (0..len).collect();
        }
        let mut indices = Vec::with_capacity(LIMIT);
        indices.push(0);
        let last = len - 1;
        let step = (last - 1).div_ceil((LIMIT - 2) / 2);
        for start in (1..last).step_by(step) {
            let (mut low, mut high) = (start, start);
            for i in start + 1..(start + step).min(last) {
                if self[i].ele < self[low].ele {
                    low = i;
                } else if self[i].ele > self[high].ele {
                    high = i;
                }
            }
            indices.push(low.min(high));
            if low != high {
                indices.push(low.max(high));
            }
        }
        indices.push(last);
        indices
    }
}

impl Index<usize> for VisibleProfile<'_> {
    type Output = RoutePoint;

    fn index(&self, index: usize) -> &Self::Output {
        if let Some(ref start) = self.start {
            if index == 0 {
                return start;
            }
            let mid_idx = index - 1;
            if mid_idx < self.middle.len() {
                return &self.middle[mid_idx];
            }
            return self.end.as_ref().expect("index within VisibleProfile len");
        }
        if index < self.middle.len() {
            &self.middle[index]
        } else {
            self.end.as_ref().expect("index within VisibleProfile len")
        }
    }
}

/// Elevation and grade summary for a selected distance range.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SelectionStats {
    dist_m: f64,
    gain_m: f64,
    loss_m: f64,
    avg_grade_pct: f64,
    max_grade_pct: f64,
    has_ele: bool,
}

fn zero_safe_grade(pct: f64) -> f64 {
    if pct.abs() < 0.05 { 0.0 } else { pct }
}

fn format_selection_summary(stats: SelectionStats) -> String {
    let loss_rounded = stats.loss_m.round() as i32;
    let loss = if loss_rounded == 0 {
        "0 m".to_owned()
    } else {
        format!("-{loss_rounded} m")
    };
    format!(
        "+{:.0} m · {loss} · avg {:.1}% · max {:.1}%",
        stats.gain_m,
        zero_safe_grade(stats.avg_grade_pct),
        zero_safe_grade(stats.max_grade_pct),
    )
}

fn compute_selection_stats(points: &[RoutePoint], start: f64, end: f64) -> Option<SelectionStats> {
    if points.len() < 2 || start.partial_cmp(&end) != Some(std::cmp::Ordering::Less) {
        return None;
    }
    let profile = visible_profile(points, start, end);
    let len = profile.len();
    if len < 2 {
        return None;
    }
    // Match BRouter's 10 m hysteresis buffer (`recalc_stats_with_filter` in brouter-core)
    // so full-route selection gain agrees with the header's filtered Ascent.
    const ELE_FILTER_M: f64 = 10.0;
    let dist_m = end - start;
    let mut gain_m = 0.0f64;
    let mut loss_m = 0.0f64;
    let mut up_buf = 0.0f64;
    let mut down_buf = 0.0f64;
    let mut max_grade_pct = 0.0f64;
    let mut has_ele = false;
    for i in 0..len {
        let g = profile[i].grade_pct;
        if g.abs() > max_grade_pct.abs() {
            max_grade_pct = g;
        }
        if i > 0
            && let (Some(e0), Some(e1)) = (profile[i - 1].ele, profile[i].ele)
        {
            has_ele = true;
            let de = e1 - e0;
            up_buf += de;
            if up_buf > 0.0 {
                gain_m += up_buf;
                up_buf = 0.0;
            } else if up_buf < -ELE_FILTER_M {
                up_buf = -ELE_FILTER_M;
            }
            down_buf -= de;
            if down_buf > 0.0 {
                loss_m += down_buf;
                down_buf = 0.0;
            } else if down_buf < -ELE_FILTER_M {
                down_buf = -ELE_FILTER_M;
            }
        }
    }
    let avg_grade_pct = match (profile[0].ele, profile[len - 1].ele) {
        (Some(e0), Some(e1)) if dist_m > 0.0 => zero_safe_grade((e1 - e0) / dist_m * 100.0),
        _ => 0.0,
    };
    Some(SelectionStats {
        dist_m,
        gain_m,
        loss_m,
        avg_grade_pct,
        max_grade_pct: zero_safe_grade(max_grade_pct),
        has_ele,
    })
}

/// Include interpolated endpoints while borrowing the interior slice so a zoomed selection
/// never clones the full track and offscreen peaks do not affect its vertical scale.
fn visible_profile(points: &[RoutePoint], start: f64, end: f64) -> VisibleProfile<'_> {
    let edge = |distance| {
        let index = track_index(points, distance);
        let mut point = points[index as usize].clone();
        let fraction = index.fract();
        if fraction > 0.0 {
            let next = &points[index as usize + 1];
            point.ele = point.ele.zip(next.ele).map(|(a, b)| a + fraction * (b - a));
            point.grade_pct += fraction * (next.grade_pct - point.grade_pct);
        }
        point.cum_dist_m = distance;
        point
    };
    let first = points.partition_point(|p| p.cum_dist_m <= start);
    let last = points.partition_point(|p| p.cum_dist_m < end);
    let middle = if first <= last {
        &points[first..last]
    } else {
        &[]
    };
    VisibleProfile {
        start: Some(edge(start)),
        middle,
        end: Some(edge(end)),
    }
}

/// Movement in px that still counts as a click or tap. A finger is less steady than a mouse.
const CLICK_SLOP: u32 = 5;
const TAP_SLOP: u32 = 8;

#[derive(Clone, Copy)]
struct Drag {
    pointer_id: i32,
    start_x: i32,
    start_y: i32,
    start_m: f64,
    moved: bool,
}

fn plot_distance(ev: &PointerEvent, start: f64, end: f64) -> Option<(Element, f64)> {
    let el = ev.current_target()?.dyn_into::<Element>().ok()?;
    let rect = el.get_bounding_client_rect();
    if rect.width() <= 0.0 {
        return None;
    }
    let frac = ((f64::from(ev.client_x()) - rect.left()) / rect.width()).clamp(0.0, 1.0);
    Some((el, start + frac * (end - start)))
}

#[derive(Clone, Copy, PartialEq)]
struct Selection {
    start: f64,
    end: f64,
    climb: Option<usize>,
}

#[derive(Clone, Copy)]
enum PendingPointerUpdate {
    Hover(usize),
    Selection {
        start: f64,
        end: f64,
        start_idx: f64,
        end_idx: f64,
    },
}

/// Distance, height, grade and climb at a track point, for the tooltip and screen readers.
fn point_reading(
    climbs: &[Climb],
    pt: &RoutePoint,
    height_m: f64,
) -> (String, String, String, Option<String>) {
    let distance = if pt.cum_dist_m >= 1000.0 {
        format!("{:.2} km", pt.cum_dist_m / 1000.0)
    } else {
        format!("{:.0} m", pt.cum_dist_m)
    };
    let i = climbs.partition_point(|c| c.end_m < pt.cum_dist_m);
    let climb = climbs
        .get(i)
        .filter(|c| c.start_m <= pt.cum_dist_m)
        .map(|c| format!("Climb {} · {}", i + 1, category_label(c.category)));
    let grade = format!("{:+.1}%", pt.grade_pct);
    (distance, format!("{height_m:.0} m"), grade, climb)
}

/// The point itself, or the closest one inside the visible section. None if it has no points.
fn visible_index(points: &[RoutePoint], index: usize, window: (f64, f64)) -> Option<usize> {
    let first = points.partition_point(|p| p.cum_dist_m < window.0);
    let end = points.partition_point(|p| p.cum_dist_m <= window.1);
    (first < end).then(|| index.clamp(first, end - 1))
}

/// The next track point in arrow-key direction, at least one point further and
/// inside the visible section.
fn step_index(
    points: &[RoutePoint],
    from: usize,
    step_m: f64,
    window: (f64, f64),
) -> Option<usize> {
    let near = track_index(points, points[from].cum_dist_m + step_m).round() as usize;
    let next = if step_m > 0.0 {
        near.max(from + 1)
    } else {
        near.min(from.saturating_sub(1))
    };
    visible_index(points, next, window)
}

fn category_label(category: Category) -> &'static str {
    match category {
        Category::Four => "Cat 4",
        Category::Three => "Cat 3",
        Category::Two => "Cat 2",
        Category::One => "Cat 1",
        Category::HorsCategorie => "HC",
    }
}

fn climb_picker<F: Fn() + Copy + 'static>(
    climbs: &[Climb],
    state: UiState,
    selection: RwSignal<Option<Selection>>,
    selection_announcement: RwSignal<String>,
    zoom: RwSignal<Option<(f64, f64)>>,
    cancel_pointer_raf: F,
) -> impl IntoView + use<F> {
    let count = climbs.len();
    // Dragging a custom range shouldn't update every climb card on every move.
    let active = Memo::new(move |_| selection.get().and_then(|s| s.climb));
    let buttons = StoredValue::new(
        (0..count)
            .map(|_| NodeRef::<leptos::html::Button>::new())
            .collect::<Vec<_>>(),
    );
    let select = move |index: usize| {
        let route = state.route.read_untracked();
        let Some(route) = route.as_ref() else { return };
        let Some(climb) = route.climbs.get(index) else {
            return;
        };
        cancel_pointer_raf();
        if zoom
            .get_untracked()
            .is_some_and(|(start, end)| climb.start_m < start || climb.end_m > end)
        {
            zoom.set(None);
        }
        state.hovered_point_idx.set(None);
        selection.set(Some(Selection {
            start: climb.start_m,
            end: climb.end_m,
            climb: Some(index),
        }));
        if let Some(stats) = compute_selection_stats(&route.points, climb.start_m, climb.end_m) {
            let msg = if stats.has_ele {
                format!(
                    "Selected {}: {}",
                    format_distance(stats.dist_m.round() as i32),
                    format_selection_summary(stats),
                )
            } else {
                format!("Selected {}", format_distance(stats.dist_m.round() as i32))
            };
            selection_announcement.set(msg);
        }
        map_bridge::set_route_selection(
            track_index(&route.points, climb.start_m),
            track_index(&route.points, climb.end_m),
            true,
        );
        if let Some(button) = buttons.with_value(|refs| refs[index].get_untracked()) {
            button.scroll_into_view();
        }
    };
    let cards = climbs
        .iter()
        .enumerate()
        .map(|(i, climb)| {
            let button = buttons.with_value(|refs| refs[i]);
            let category = category_label(climb.category);
            let start = format_distance(climb.start_m.round() as i32);
            let stats = format!(
                "{} · +{:.0} m · {:.1}%",
                format_distance(climb.length_m().round() as i32),
                climb.rise_m,
                climb.grade_pct()
            );
            let label = format!(
                "Climb {} of {count}, {category}, starts at {start}, {stats}",
                i + 1
            );
            view! {
                <button class="climb-card" node_ref=button
                    data-category=category
                    aria-pressed=move || (active.get() == Some(i)).to_string()
                    aria-label=label
                    on:click=move |_| select(i)>
                    <span class="climb-category">{category}</span>
                    <span class="climb-start">{format!("at {start}")}</span>
                    <span class="climb-stats">{stats}</span>
                </button>
            }
        })
        .collect_view();

    let step = move |forward: bool| {
        let index = active.get_untracked();
        select(if forward {
            index.map_or(0, |i| (i + 1) % count)
        } else {
            index.map_or(count - 1, |i| (i + count - 1) % count)
        });
    };
    view! {
        <div class="climb-picker" role="group" aria-label="Classified climbs">
            <div class="climb-count" aria-live="polite" aria-atomic="true">
                <strong>{if count == 1 { "Climb" } else { "Climbs" }}</strong>
                <span>{move || active.get().map_or_else(
                    || count.to_string(), |i| format!("{} / {count}", i + 1)
                )}</span>
            </div>
            <button class="climb-step" hidden=count == 1 aria-label="Previous climb" on:click=move |_| step(false)>
                <IconChevronDown />
            </button>
            <div class="climb-list">{cards}</div>
            <button class="climb-step" hidden=count == 1 aria-label="Next climb" on:click=move |_| step(true)>
                <IconChevronUp />
            </button>
        </div>
    }
}

#[component]
pub fn ElevationChart(
    state: UiState,
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
    tools_open: RwSignal<bool>,
) -> impl IntoView {
    const W: f64 = 1000.0;
    const H: f64 = 120.0;
    const PAD_T: f64 = 8.0;
    const PAD_B: f64 = 4.0;

    let drag = StoredValue::new(None::<Drag>);
    let selection = RwSignal::new(None::<Selection>);
    let selection_announcement = RwSignal::new(String::new());
    let announce_selection = move |points: &[RoutePoint], start: f64, end: f64| {
        if let Some(stats) = compute_selection_stats(points, start, end) {
            let dist = format_distance(stats.dist_m.round() as i32);
            let msg = if stats.has_ele {
                format!("Selected {dist}: {}", format_selection_summary(stats))
            } else {
                format!("Selected {dist}")
            };
            let _ = selection_announcement.try_set(msg);
        }
    };
    let pending_pointer = StoredValue::new_local(None::<PendingPointerUpdate>);
    let pointer_raf = StoredValue::new_local(
        None::<leptos::leptos_dom::helpers::AnimationFrameRequestHandle>,
    );
    let set_hovered = move |next: Option<usize>| {
        if state.hovered_point_idx.try_get_untracked() != Some(next) {
            let _ = state.hovered_point_idx.try_set(next);
        }
    };
    let cancel_pointer_raf = move || {
        let _ = pointer_raf.try_update_value(|h| {
            if let Some(handle) = h.take() {
                handle.cancel();
            }
        });
        let _ = pending_pointer.try_set_value(None);
    };
    let apply_pointer_update = move |update: PendingPointerUpdate| match update {
        PendingPointerUpdate::Hover(idx) => set_hovered(Some(idx)),
        PendingPointerUpdate::Selection {
            start,
            end,
            start_idx,
            end_idx,
        } => {
            set_hovered(None);
            let next_sel = (start < end).then_some(Selection {
                start,
                end,
                climb: None,
            });
            if selection.try_get_untracked() != Some(next_sel) {
                let _ = selection.try_set(next_sel);
            }
            map_bridge::set_route_selection(start_idx, end_idx, false);
        }
    };
    let schedule_pointer_update = move |update: PendingPointerUpdate| {
        let _ = pending_pointer.try_set_value(Some(update));
        let has_raf = pointer_raf.try_with_value(Option::is_some).unwrap_or(false);
        if !has_raf {
            if let Ok(handle) = request_animation_frame_with_handle(move || {
                let _ = pointer_raf.try_set_value(None);
                if let Some(next) = pending_pointer.try_update_value(Option::take).flatten() {
                    apply_pointer_update(next);
                }
            }) {
                let _ = pointer_raf.try_set_value(Some(handle));
            } else if let Some(next) = pending_pointer.try_update_value(Option::take).flatten() {
                apply_pointer_update(next);
            }
        }
    };
    let clear_selection = move || {
        cancel_pointer_raf();
        drag.set_value(None);
        if selection.try_get_untracked() != Some(None) {
            let _ = selection.try_set(None);
        }
        if selection_announcement.try_with_untracked(String::is_empty) == Some(false) {
            let _ = selection_announcement.try_set(String::new());
        }
        map_bridge::set_route_selection(0.0, 0.0, false);
    };
    Effect::new(move |_| {
        state.route.track();
        state.elevation_open.track();
        clear_selection();
        set_hovered(None);
    });
    let escape = window_event_listener(ev::keydown, move |ev| {
        if ev.key() == "Escape"
            && !ev.default_prevented()
            && !state.editor_open.get_untracked()
            && !tools_open.get_untracked()
            && !state.roundtrip_open.get_untracked()
            && !state.squadrats_popover_open.get_untracked()
        {
            clear_selection();
            set_hovered(None);
        }
    });
    on_cleanup(move || {
        escape.remove();
        cancel_pointer_raf();
    });

    let open_explore = move |section| {
        tools_open.set(false);
        state.squadrats_popover_open.set(false);
        state.explore_section.set(section);
        state.open_ride_panel(SidebarTab::Explore);
    };

    view! {
        <section hidden=move || state.route.read().is_none() class="elevation-drawer" class:elevation-collapsed=move || !state.elevation_open.get()>
            <span class="visually-hidden" role="status" aria-live="polite">
                {move || selection_announcement.get()}
            </span>
            <div class="elevation-header">
                <div class="elevation-header-left" role="group" aria-label="Route tools">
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
                    {move || state.squadrats_route_impact.with(|impact| {
                        let imp = impact.as_ref()?;
                        let n = imp.new_z14.len();
                        let m = imp.new_z17.len();
                        let mut title = format!("Squadrats on this route · +{n} Squadrats");
                        let mut label = format!("+{n}");
                        if imp.crossed_z17 > 0 {
                            let _ = write!(title, " · +{m} Squadratinhos");
                            let _ = write!(label, " · +{m}");
                        }
                        if !imp.has_any_new() {
                            label = "0 new".to_owned();
                        }
                        let chips = upgrades(imp);
                        for (zoom, gain) in &chips {
                            let _ = write!(title, " · {zoom} {gain}");
                        }
                        Some(view! {
                            <button class="ele-squadrats-badge" class:sq-quiet=!imp.has_any_new()
                                aria-controls="planner" aria-label=title.clone() title=title
                                on:click=move |_| open_explore(ExploreSection::Squadrats)>
                                <IconGrid /><span>{label}</span>
                                {chips.into_iter().next().map(|(zoom, gain)| view! {
                                    <b><small>{zoom}" "</small>{gain}</b>
                                })}
                            </button>
                        })
                    })}
                    {move || state.route.read().as_ref().and_then(|r| {
                        elevation_bounds(&r.points).map(|(min_e, max_e)| view! {
                            <span class="ele-range-badge">
                                {format!("{min_e:.0} m – {max_e:.0} m")}
                            </span>
                        })
                    })}
                    {move || state.weather_report.with(|rep_opt| rep_opt.as_ref().filter(|_| state.weather_is_current()).map(|rep| {
                        let kind = rep.overall_wind_kind();
                        let style = format!("--tint:{};", kind.color());
                        let text = format!(
                            "{:.0}–{:.0}°C · {}% rain · {}",
                            rep.min_temp_c,
                            rep.max_temp_c,
                            rep.max_precip_prob_pct,
                            kind.label(),
                        );
                        view! {
                            <span class="ele-weather-badge tint" style=style title="Route weather & average wind effect">
                                {text}
                            </span>
                        }
                    }))}
                </div>

                <div class="elevation-header-right">
                    <div class="slope-legend" class:is-hidden=move || state.route_color_mode.get() != RouteColorMode::Slope title="Terrain gradient (%)">
                        <span class="legend-chip"><i style="background:#15803d;"></i>"-6%"</span>
                        <span class="legend-chip"><i style="background:#22c55e;"></i>"-2%"</span>
                        <span class="legend-chip"><i style="background:#2563eb;"></i>"0%"</span>
                        <span class="legend-chip"><i style="background:#eab308;"></i>"+2%"</span>
                        <span class="legend-chip"><i style="background:#f97316;"></i>"+5%"</span>
                        <span class="legend-chip"><i style="background:#dc2626;"></i>"+8%+"</span>
                    </div>
                    <div class="seg-toggle" role="group" aria-label="Route line color" title="Route line color mode on map">
                        <button
                            class:active=move || state.route_color_mode.get() == RouteColorMode::Slope
                            aria-pressed=move || (state.route_color_mode.get() == RouteColorMode::Slope).to_string()
                            on:click=move |_| state.route_color_mode.set(RouteColorMode::Slope)
                        >"Slope"</button>
                        <button
                            class:active=move || state.route_color_mode.get() == RouteColorMode::Surface
                            aria-pressed=move || (state.route_color_mode.get() == RouteColorMode::Surface).to_string()
                            on:click=move |_| state.route_color_mode.set(RouteColorMode::Surface)
                        >"Surface"</button>
                        <button
                            class:active=move || state.route_color_mode.get() == RouteColorMode::RoadType
                            aria-pressed=move || (state.route_color_mode.get() == RouteColorMode::RoadType).to_string()
                            on:click=move |_| state.route_color_mode.set(RouteColorMode::RoadType)
                        >"Road"</button>
                        <button
                            class:active=move || state.route_color_mode.get() == RouteColorMode::Classic
                            aria-pressed=move || (state.route_color_mode.get() == RouteColorMode::Classic).to_string()
                            on:click=move |_| state.route_color_mode.set(RouteColorMode::Classic)
                        >"Blue"</button>
                    </div>
                </div>
                <div class="route-actions">
                    {move || state.route.read().as_ref().map(|route| view! {
                        <div class="nav-stats" aria-busy=move || state.loading.get().to_string()>
                            <span>
                                <small>"Distance"</small>
                                <strong class="nav-stat-strong">{format_distance(route.distance_m)}</strong>
                            </span>
                            <span class="nav-duration">
                                <small>"Est. time"</small>
                                {format_duration(route.total_time_s)}
                            </span>
                            <span class="nav-ascent">
                                <small>"Ascent"</small>
                                {format!("+{} m", format_thousands(route.filtered_ascend_m))}
                            </span>
                        </div>
                    })}
                    <DownloadButton state=state wasm_client=wasm_client format=OutputFormat::Gpx
                        label="GPX" name="Download GPX" class="bar-gpx" />
                </div>
            </div>

            {move || state.elevation_open.get().then(|| {
                let route = state.route.read();
                let Some(route) = route.as_ref() else {
                    return view! {
                        <div class="elevation-empty">
                            "Click two or more points on the map to plan a route and inspect its elevation & slope profile."
                        </div>
                    }.into_any();
                };

                let pts = &route.points;
                if pts.len() < 2 {
                    return view! { <div class="elevation-empty">"Not enough trackpoints."</div> }.into_any();
                }

                let max_dist = pts.last().map_or(1.0, |p| p.cum_dist_m).max(1.0);
                let Some(bounds) = elevation_bounds(pts) else {
                    return view! {
                        <div class="elevation-empty">"No elevation data available for this route."</div>
                    }.into_any();
                };

                let zoom = RwSignal::new(None::<(f64, f64)>);
                let picker = (!route.climbs.is_empty())
                    .then(|| climb_picker(&route.climbs, state, selection, selection_announcement, zoom, cancel_pointer_raf));

                let chart = move || {
                    let route = state.route.read_untracked();
                    let route = route.as_ref()?;
                    let window = zoom.get();
                    let (start_m, end_m) = window.unwrap_or((0.0, max_dist));
                    let width_m = end_m - start_m;
                    let fraction = move |m| (m - start_m) / width_m;
                    let points = window.map_or_else(
                        || VisibleProfile::full(route.points.as_slice()),
                        |(start, end)| visible_profile(&route.points, start, end),
                    );
                    let (min_ele, max_ele) = window.and_then(|_| points.elevation_bounds()).unwrap_or(bounds);
                    let span = (max_ele - min_ele).max(10.0);
                    let plot_h = H - PAD_T - PAD_B;
                    let bottom_y = PAD_T + plot_h;
                    let axis_top = if window.is_some() { min_ele + span } else { max_ele };
                    let mid_ele = (min_ele + axis_top) * 0.5;

                    let sample_idx = points.sample_indices();

                    let mut area_pts = String::with_capacity(sample_idx.len() * 14 + 32);
                    let mut colored_runs: Vec<(&'static str, String)> = Vec::new();
                    for (si, &pi) in sample_idx.iter().enumerate() {
                        let p = &points[pi];
                        let x = fraction(p.cum_dist_m) * W;
                        let e = p.ele.unwrap_or(min_ele);
                        let y = PAD_T + (1.0 - (e - min_ele) / span) * plot_h;
                        if si > 0 {
                            area_pts.push(' ');
                        }
                        let _ = write!(area_pts, "{x:.1},{y:.1}");

                        if si > 0 {
                            let prev = &points[sample_idx[si - 1]];
                            let px = fraction(prev.cum_dist_m) * W;
                            let pe = prev.ele.unwrap_or(min_ele);
                            let py = PAD_T + (1.0 - (pe - min_ele) / span) * plot_h;
                            let col = slope_color((prev.grade_pct + p.grade_pct) * 0.5);
                            if let Some((last_col, path_str)) = colored_runs.last_mut()
                                && *last_col == col
                            {
                                let _ = write!(path_str, " L{x:.1},{y:.1}");
                            } else {
                                let mut path_str = String::with_capacity(64);
                                let _ = write!(path_str, "M{px:.1},{py:.1} L{x:.1},{y:.1}");
                                colored_runs.push((col, path_str));
                            }
                        }
                    }
                    let _ = write!(area_pts, " {W:.1},{bottom_y:.1} 0.0,{bottom_y:.1}");

                    let start_drag = move |ev: PointerEvent| {
                        if !ev.is_primary() || ev.button() != 0 || drag.get_value().is_some() {
                            return;
                        }
                        if let Some((el, start_m)) = plot_distance(&ev, start_m, end_m)
                            && el.set_pointer_capture(ev.pointer_id()).is_ok()
                        {
                            drag.set_value(Some(Drag {
                                pointer_id: ev.pointer_id(),
                                start_x: ev.client_x(),
                                start_y: ev.client_y(),
                                start_m,
                                moved: false,
                            }));
                        }
                    };

                    let update_pointer = move |ev: PointerEvent, finished: bool| {
                        if !ev.is_primary() {
                            return;
                        }
                        let Some((el, distance)) = plot_distance(&ev, start_m, end_m) else { return };
                        let route = state.route.read_untracked();
                        let Some(route) = route.as_ref() else { return };
                        let points = &route.points;
                        let nearest = || track_index(points, distance).round() as usize;
                        let touch = ev.pointer_type() == "touch";
                        let Some(mut active) = drag.get_value() else {
                            if !finished && !touch {
                                schedule_pointer_update(PendingPointerUpdate::Hover(nearest()));
                            }
                            return;
                        };
                        if active.pointer_id != ev.pointer_id() {
                            return;
                        }

                        // Ignore a little hand movement on taps. Once a drag starts,
                        // returning to the anchor must never trigger click-to-pan.
                        let dx = ev.client_x().abs_diff(active.start_x);
                        let dy = ev.client_y().abs_diff(active.start_y);
                        let slop = if touch { TAP_SLOP } else { CLICK_SLOP };
                        if touch && !active.moved && dy >= slop && dy > dx {
                            // A vertical swipe scrolls. It neither selects nor taps.
                            drag.set_value(None);
                            return;
                        }
                        active.moved |= dx >= slop;
                        drag.set_value((!finished).then_some(active));
                        if active.moved {
                            let start = active.start_m.min(distance);
                            let end = active.start_m.max(distance);
                            let start_idx = track_index(points, start);
                            let end_idx = track_index(points, end);
                            if finished {
                                cancel_pointer_raf();
                                set_hovered(None);
                                selection.set((start < end).then_some(Selection {
                                    start,
                                    end,
                                    climb: None,
                                }));
                                announce_selection(points, start, end);
                                map_bridge::set_route_selection(start_idx, end_idx, true);
                            } else {
                                schedule_pointer_update(PendingPointerUpdate::Selection {
                                    start,
                                    end,
                                    start_idx,
                                    end_idx,
                                });
                            }
                        } else if finished && let Some(pt) = points.get(nearest()) {
                            let shown = touch && state.hovered_point_idx.get_untracked()
                                .and_then(|idx| points.get(idx))
                                .is_some_and(|p| {
                                    let px = (p.cum_dist_m - distance).abs() / width_m
                                        * el.get_bounding_client_rect().width();
                                    px < 12.0
                                });
                            clear_selection();
                            if shown {
                                set_hovered(None);
                                return;
                            }
                            if touch {
                                set_hovered(visible_index(points, nearest(), (start_m, end_m)));
                            }
                            map_bridge::pan_to(pt.lon, pt.lat);
                        }
                    };

                    let cancel_drag = move |ev: PointerEvent| {
                        let Some(active) = drag.get_value().filter(|d| d.pointer_id == ev.pointer_id()) else {
                            return;
                        };
                        // The browser took over a swipe that never became a selection.
                        drag.set_value(None);
                        if active.moved {
                            clear_selection();
                            set_hovered(None);
                        }
                    };

                    let move_by_key = move |ev: KeyboardEvent| {
                        if ev.ctrl_key() || ev.meta_key() || ev.alt_key() || drag.get_value().is_some() {
                            return;
                        }
                        let step = width_m / if ev.shift_key() { 10.0 } else { 100.0 };
                        let step = match ev.key().as_str() {
                            "ArrowRight" | "ArrowUp" => step,
                            "ArrowLeft" | "ArrowDown" => -step,
                            "PageUp" => width_m / 10.0,
                            "PageDown" => -width_m / 10.0,
                            "Home" => -max_dist,
                            "End" => max_dist,
                            _ => return,
                        };
                        ev.prevent_default();
                        let route = state.route.read_untracked();
                        let Some(route) = route.as_ref() else { return };
                        let from = state.hovered_point_idx.get_untracked()
                            .filter(|idx| *idx < route.points.len())
                            .unwrap_or(0);
                        set_hovered(step_index(&route.points, from, step, (start_m, end_m)));
                    };

                    let spans = route.climbs.iter().filter_map(|c| {
                        let start = c.start_m.max(start_m);
                        let end = c.end_m.min(end_m);
                        if start >= end {
                            return None;
                        }
                        Some(view! {
                            <div class="climb-span" data-category=category_label(c.category) style=format!(
                                "left:{:.3}%; width:{:.3}%;",
                                fraction(start) * 100.0,
                                (end - start) / width_m * 100.0,
                            )></div>
                        })
                    }).collect_view();
                    let tag_spans = move || {
                        let tag = state.highlighted_tag.get()?;
                        let route = state.route.read_untracked();
                        let route = route.as_ref()?;
                        let color = route
                            .breakdown(tag.0)
                            .iter()
                            .find(|b| b.label == tag.1)
                            .map_or("#94a3b8", |b| b.color.as_ref());
                        let items = route.highlight_distance_spans(tag.0, &tag.1);
                        Some(
                            items
                                .into_iter()
                                .filter_map(|(s, e)| {
                                    let start = s.max(start_m);
                                    let end = e.min(end_m);
                                    if start >= end {
                                        return None;
                                    }
                                    Some(view! {
                                        <div class="tag-span" style=format!(
                                            "left:{:.3}%; width:{:.3}%; --tint:{color};",
                                            fraction(start) * 100.0,
                                            (end - start) / width_m * 100.0,
                                        )></div>
                                    })
                                })
                                .collect_view(),
                        )
                    };
                    let shown_m = move || {
                        let idx = state.hovered_point_idx.get()?;
                        state.route.read_untracked().as_ref()?.points.get(idx).map(|p| p.cum_dist_m)
                    };
                    let span_tags = |route: &crate::api::ComputedRoute, dist_m: f64| -> Option<String> {
                        let sp = route.span_at_distance(dist_m)?;
                        let parts: Vec<String> = [sp.surface.as_str(), sp.highway.as_str()]
                            .into_iter()
                            .filter(|v| !v.is_empty() && *v != "unspecified")
                            .map(tag_display_name)
                            .collect();
                        (!parts.is_empty()).then(|| parts.join(" · "))
                    };
                    let shown_text = move || {
                        let idx = state.hovered_point_idx.get();
                        let route = state.route.read_untracked();
                        let Some((route, pt)) = route.as_ref()
                            .and_then(|r| Some((r, r.points.get(idx?)?)))
                        else {
                            return "No point selected".to_owned();
                        };
                        let (distance, height, grade, climb) =
                            point_reading(&route.climbs, pt, pt.ele.unwrap_or(min_ele));
                        let climb = climb.map(|c| format!(", {c}")).unwrap_or_default();
                        let tags = span_tags(route, pt.cum_dist_m)
                            .map(|t| format!(", {t}"))
                            .unwrap_or_default();
                        format!("{distance}, height {height}, grade {grade}{climb}{tags}")
                    };
                    let hover_overlay = move || {
                        let idx = state.hovered_point_idx.get()?;
                        let route = state.route.read_untracked();
                        let route = route.as_ref()?;
                        let pt = route.points.get(idx)?;
                        if window.is_some() && !(start_m..=end_m).contains(&pt.cum_dist_m) {
                            return None;
                        }
                        let x_pct = (fraction(pt.cum_dist_m) * 100.0).clamp(0.0, 100.0);
                        let e = pt.ele.unwrap_or(min_ele);
                        let y_pct = ((PAD_T + (1.0 - (e - min_ele) / span) * plot_h) / H * 100.0)
                            .clamp(0.0, 100.0);
                        let (dist_str, ele_str, grade_str, climb) = point_reading(&route.climbs, pt, e);
                        let tags = span_tags(route, pt.cum_dist_m);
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
                        Some(view! {
                            <div class="ele-crosshair" style=format!("left:{x_pct:.3}%;")></div>
                            <div class="ele-dot" style=format!("left:{x_pct:.3}%; top:{y_pct:.3}%;")></div>
                            <div class="ele-tooltip" class:flip={x_pct > 50.0} class:below={y_pct < 50.0} style=format!("--x:{x_pct:.2}%;")>
                                <strong>{dist_str}</strong>
                                <span>" · "</span>
                                <span>{ele_str}</span>
                                <span>" · "</span>
                                <span style=format!("color:{grade_col}; font-weight:700;")>{grade_str}</span>
                                {tags.map(|t| view! { <small class="ele-tag-hint">{t}</small> })}
                                <small class="ele-drag-hint">{climb.unwrap_or_else(|| "Drag to select a section".to_owned())}</small>
                            </div>
                        })
                    };

                    let km_span = width_m / 1000.0;
                    let ticks: Vec<String> = (0..=4)
                        .map(|k| {
                            let d = (start_m + width_m * f64::from(k) / 4.0) / 1000.0;
                            if km_span < 0.05 && window.is_some() {
                                format!("{:.0} m", d * 1000.0)
                            } else if km_span < 5.0 {
                                format!("{d:.2} km")
                            } else if km_span < 50.0 {
                                format!("{d:.1} km")
                            } else {
                                format!("{d:.0} km")
                            }
                        })
                        .collect();

                    let zoomable = move |s: Selection| s.end - s.start >= 1.0
                        && (s.start > start_m || s.end < end_m);
                    let change_zoom = move |range| {
                        clear_selection();
                        set_hovered(None);
                        zoom.set(range);
                    };
                    let zoom_to_selection = move || {
                        if let Some(s) = selection.get_untracked().filter(|s| zoomable(*s)) {
                            change_zoom(Some((s.start, s.end)));
                        }
                    };
                    Some(view! {
                        <div class="elevation-chart-wrap">
                            <div class="ele-yaxis">
                                <span>{format!("{axis_top:.0} m")}</span>
                                <span>{format!("{mid_ele:.0} m")}</span>
                                <span>{format!("{min_ele:.0} m")}</span>
                            </div>
                            <div class="ele-plot-col">
                                <div
                                    class="ele-plot-area"
                                    role="slider"
                                    tabindex="0"
                                    aria-label="Point on the elevation profile"
                                    aria-valuemin=format!("{start_m:.0}")
                                    aria-valuemax=format!("{end_m:.0}")
                                    aria-valuenow=move || format!("{:.0}", shown_m().unwrap_or(start_m))
                                    aria-valuetext=shown_text
                                    on:keydown=move_by_key
                                    on:pointerdown=start_drag
                                    on:pointermove=move |ev| update_pointer(ev, false)
                                    on:pointerup=move |ev| update_pointer(ev, true)
                                    on:pointercancel=cancel_drag
                                    on:lostpointercapture=cancel_drag
                                    on:pointerleave=move |ev| {
                                        // Lifting a finger also "leaves" the plot. Keep the tapped point.
                                        if ev.pointer_type() == "touch" {
                                            return;
                                        }
                                        if drag.get_value().is_none() {
                                            cancel_pointer_raf();
                                        }
                                        set_hovered(None);
                                    }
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
                                        <line x1="0" y1=PAD_T x2=W y2=PAD_T stroke-width="1" vector-effect="non-scaling-stroke" />
                                        <line x1="0" y1={PAD_T + plot_h * 0.5} x2=W y2={PAD_T + plot_h * 0.5} stroke-width="1" stroke-dasharray="4 4" vector-effect="non-scaling-stroke" />
                                        <line x1="0" y1=bottom_y x2=W y2=bottom_y stroke-width="1" vector-effect="non-scaling-stroke" />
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
                                    {spans}
                                    {tag_spans}
                                    {move || selection.get().map(|Selection { start, end, .. }| view! {
                                        <div class="ele-selection" style=format!(
                                            "left:{:.3}%; width:{:.3}%;",
                                            fraction(start) * 100.0,
                                            (end - start) / width_m * 100.0,
                                        )></div>
                                    })}
                                    {hover_overlay}
                                </div>
                                <div class="ele-xaxis" class:has-actions=move || window.is_some() || selection.get().is_some()>
                                    {ticks.into_iter().map(|t| view! { <span>{t}</span> }).collect_view()}
                                    <div class="ele-axis-actions">
                                        {move || selection.get().and_then(|Selection { start, end, .. }| {
                                            let route = state.route.read_untracked();
                                            let stats = compute_selection_stats(&route.as_ref()?.points, start, end)?;
                                            if !stats.has_ele {
                                                return None;
                                            }
                                            Some(view! {
                                                <span class="ele-selection-stats">
                                                    {format_selection_summary(stats)}
                                                </span>
                                            })
                                        })}
                                        <button
                                            class="ele-zoom"
                                            hidden=move || !selection.get().is_some_and(zoomable)
                                            aria-label="Zoom to selection"
                                            // A swipe can suppress the click on the next tap.
                                            on:pointerup=move |ev: PointerEvent| {
                                                if ev.is_primary() && ev.pointer_type() == "touch" {
                                                    zoom_to_selection();
                                                }
                                            }
                                            on:click=move |_| zoom_to_selection()
                                        >"Zoom"</button>
                                        <button
                                            class="ele-clear"
                                            hidden=move || selection.get().is_none()
                                            title="Clear selection (Esc)"
                                            // Browsers can suppress the click immediately after a swipe.
                                            on:pointerup=move |ev: PointerEvent| {
                                                if ev.is_primary() && ev.pointer_type() == "touch" {
                                                    clear_selection();
                                                }
                                            }
                                            on:click=move |_| clear_selection()
                                        >
                                            <span class="ele-selection-distance" class:zoomed=window.is_some()>{move || selection.get().map(|Selection { start, end, .. }| {
                                                format_distance((end - start).round() as i32)
                                            })}" · "</span>
                                            "Clear ×"
                                        </button>
                                        <button class="ele-zoom" hidden=window.is_none()
                                            on:pointerup=move |ev: PointerEvent| {
                                                if ev.is_primary() && ev.pointer_type() == "touch" {
                                                    change_zoom(None);
                                                }
                                            }
                                            on:click=move |_| change_zoom(None)
                                        >"Full route"</button>
                                    </div>
                                </div>
                            </div>
                        </div>
                    })
                };
                view! { {picker} {chart} }.into_any()
            })}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_profiles_keep_peaks_and_valleys_in_route_order() {
        let mut points = vec![
            RoutePoint {
                lon: 0.0,
                lat: 0.0,
                ele: Some(200.0),
                cum_dist_m: 0.0,
                grade_pct: 0.0,
            };
            10_000
        ];
        points[37].ele = Some(350.0);
        points[38].ele = Some(100.0);
        let indices = VisibleProfile::full(&points).sample_indices();
        assert!(indices.len() <= 450);
        assert_eq!(&indices[..3], &[0, 37, 38]);
        assert_eq!(indices.last(), Some(&9999));
        assert!(indices.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn zoom_between_sparse_points_limits_elevation_to_visible_section() {
        let points =
            [(0.0, 100.0), (1000.0, 300.0), (2000.0, 800.0)].map(|(cum_dist_m, ele)| RoutePoint {
                lon: 0.0,
                lat: 0.0,
                ele: Some(ele),
                cum_dist_m,
                grade_pct: 0.0,
            });
        let profile = visible_profile(&points, 250.0, 750.0);
        assert_eq!(profile.len(), 2);
        assert_eq!(profile[0].cum_dist_m, 250.0);
        assert_eq!(profile[1].cum_dist_m, 750.0);
        assert_eq!(profile.elevation_bounds(), Some((150.0, 250.0)));
    }

    #[test]
    fn zoomed_visible_profile_borrows_interior_slice_and_samples_peaks() {
        let mut points: Vec<RoutePoint> = (0..2000)
            .map(|i| RoutePoint {
                lon: 0.0,
                lat: 0.0,
                ele: Some(200.0),
                cum_dist_m: i as f64 * 10.0,
                grade_pct: 0.0,
            })
            .collect();
        points[500].ele = Some(420.0);
        points[501].ele = Some(120.0);
        let profile = visible_profile(&points, 1005.0, 15005.0);
        assert_eq!(profile.middle.len(), 1400);
        assert_eq!(profile.len(), 1402);
        assert_eq!(profile.elevation_bounds(), Some((120.0, 420.0)));
        let indices = profile.sample_indices();
        assert!(indices.len() <= 450);
        assert!(indices.iter().any(|&i| profile[i].ele == Some(420.0)));
        assert!(indices.iter().any(|&i| profile[i].ele == Some(120.0)));
    }

    #[test]
    fn arrow_keys_always_move_and_stay_in_the_visible_section() {
        let points = [0.0, 10.0, 10.0, 500.0, 1000.0].map(|cum_dist_m| RoutePoint {
            lon: 0.0,
            lat: 0.0,
            ele: None,
            cum_dist_m,
            grade_pct: 0.0,
        });
        let full = (0.0, 1000.0);
        assert_eq!(step_index(&points, 0, 1.0, full), Some(1));
        assert_eq!(step_index(&points, 1, 1.0, full), Some(2));
        assert_eq!(step_index(&points, 3, -1.0, full), Some(2));
        assert_eq!(step_index(&points, 0, -1.0, full), Some(0));
        assert_eq!(step_index(&points, 0, 1000.0, full), Some(4));
        assert_eq!(step_index(&points, 4, 1.0, full), Some(4));
        // A zoomed section keeps the point inside it.
        assert_eq!(step_index(&points, 0, 1.0, (5.0, 600.0)), Some(1));
        assert_eq!(step_index(&points, 3, 1.0, (5.0, 600.0)), Some(3));
        assert_eq!(step_index(&points, 3, 1.0, (5.0, 6.0)), None);
    }

    #[test]
    fn selection_uses_distance_between_vertices_and_skips_duplicate_points() {
        let points = [0.0, 10.0, 10.0, 110.0].map(|cum_dist_m| RoutePoint {
            lon: 0.0,
            lat: 0.0,
            ele: None,
            cum_dist_m,
            grade_pct: 0.0,
        });
        assert_eq!(track_index(&points, 0.0), 0.0);
        assert_eq!(track_index(&points, 10.0), 1.0);
        assert_eq!(track_index(&points, 35.0), 2.25);
        assert_eq!(track_index(&points, 110.0), 3.0);
    }

    #[test]
    fn selection_stats_interpolate_edges_and_track_gain_loss_and_grade() {
        let points = [
            (0.0, 100.0, 4.0),
            (500.0, 150.0, 10.0),
            (1000.0, 120.0, -6.0),
            (1500.0, 170.0, 8.0),
        ]
        .map(|(cum_dist_m, ele, grade_pct)| RoutePoint {
            lon: 0.0,
            lat: 0.0,
            ele: Some(ele),
            cum_dist_m,
            grade_pct,
        });
        let stats = compute_selection_stats(&points, 250.0, 1250.0).unwrap();
        assert_eq!(stats.dist_m, 1000.0);
        assert!(stats.has_ele);
        // Start interpolated = 125 m; 500 = 150 (+25); 1000 = 120 (-30, 10 m buffer => 20 loss);
        // end = 145 (+25, 10 m buffer => 15 gain)
        assert!((stats.gain_m - 40.0).abs() < 1e-6);
        assert!((stats.loss_m - 20.0).abs() < 1e-6);
        assert!((stats.avg_grade_pct - 2.0).abs() < 1e-6);
        assert!((stats.max_grade_pct - 10.0).abs() < 1e-6);
        assert!(compute_selection_stats(&points, 500.0, 500.0).is_none());

        // Flat 4 m oscillation does not accumulate spurious gain or loss.
        let flat: Vec<RoutePoint> = (0..20)
            .map(|i| RoutePoint {
                lon: 0.0,
                lat: 0.0,
                ele: Some(if i % 2 == 0 { 100.0 } else { 104.0 }),
                cum_dist_m: i as f64 * 100.0,
                grade_pct: if i == 0 { -0.02 } else { 0.0 },
            })
            .collect();
        let flat_stats = compute_selection_stats(&flat, 0.0, 1900.0).unwrap();
        assert!((flat_stats.gain_m - 4.0).abs() < 1e-6);
        assert!(flat_stats.loss_m.abs() < 1e-6);
        assert_eq!(format_selection_summary(flat_stats), "+4 m · 0 m · avg 0.2% · max 0.0%");

        // Zero-safe formatting suppresses -0.0% and -0 m.
        let tiny_down = SelectionStats {
            dist_m: 1000.0,
            gain_m: 0.0,
            loss_m: 0.2,
            avg_grade_pct: -0.02,
            max_grade_pct: -0.04,
            has_ele: true,
        };
        assert_eq!(format_selection_summary(tiny_down), "+0 m · 0 m · avg 0.0% · max 0.0%");
    }
}
