//! Foreground ride progress. Positions stay in memory and never become waypoints.

use crate::api::{ComputedRoute, RoutePoint, VoiceHintItem};
use crate::components::icons::{IconDirections, TurnArrow};
use crate::components::sidebar::{format_distance, format_duration, format_thousands};
use crate::enrichment::PoiCategory;
use crate::map_bridge;
use crate::state::{DrawMode, SidebarTab, UiState};
use leptos::prelude::*;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Gps {
    Off,
    Waiting,
    Denied,
    Unavailable,
    Weak,
    Away(i32),
    OnRoute { along: f64, climb_left: i32 },
}

impl Gps {
    fn watching(self) -> bool {
        !matches!(self, Self::Off | Self::Denied | Self::Unavailable)
    }
}

// Project onto segments, not just vertices. A rider halfway along a long straight
// can be hundreds of metres from either endpoint. Prefer continuity at crossings.
fn locate(points: &[RoutePoint], lon: f64, lat: f64, last: Option<f64>, ascend: i32) -> Gps {
    if points.len() < 2 {
        return Gps::Unavailable;
    }
    let x_scale = 111_195.0 * lat.to_radians().cos();
    let mut best = f64::INFINITY;
    let mut along = 0.0;
    let mut offset = f64::INFINITY;
    let mut gain = 0.0;
    let mut climbed = 0.0;
    for pair in points.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let x = (a.lon - lon) * x_scale;
        let y = (a.lat - lat) * 111_195.0;
        let dx = (b.lon - a.lon) * x_scale;
        let dy = (b.lat - a.lat) * 111_195.0;
        let rise = a.ele.zip(b.ele).map_or(0.0, |(a, b)| (b - a).max(0.0));
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 0.0 {
            (-(x * dx + y * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let dist = ((x + t * dx).powi(2) + (y + t * dy).powi(2)).sqrt();
        let pos = a.cum_dist_m + t * (b.cum_dist_m - a.cum_dist_m);
        let score = dist + last.map_or(0.0, |prev| ((prev - pos).abs() * 0.05).min(20.0));
        if score < best {
            best = score;
            offset = dist;
            along = pos;
            climbed = gain + t * rise;
        }
        gain += rise;
    }
    // A fix beyond the end of the line also projects onto its last point.
    // Only show arrival when the rider is actually near the destination.
    let near_end = points.last().is_some_and(|p| p.cum_dist_m - along < 12.0);
    if offset > 80.0 || (near_end && offset > 25.0) {
        return Gps::Away(offset.round() as i32);
    }
    if near_end && let Some(end) = points.last() {
        return Gps::OnRoute {
            along: end.cum_dist_m,
            climb_left: 0,
        };
    }
    // Scale the raw elevation profile to the route engine's filtered ascent.
    let climb_left = if gain > 0.0 {
        (f64::from(ascend) * (1.0 - climbed / gain)).round() as i32
    } else {
        0
    };
    Gps::OnRoute { along, climb_left }
}

pub fn register(state: UiState) {
    let last = std::cell::Cell::new(None);
    map_bridge::register_gps(move |status, lon, lat, accuracy| {
        let current = state.gps.get_untracked();
        if !current.watching() || state.draw_mode.get_untracked() != DrawMode::Ride {
            return;
        }
        if current == Gps::Waiting {
            last.set(None);
        }
        let gps = match status.as_str() {
            "denied" => Gps::Denied,
            "weak" => Gps::Weak,
            "fix" if accuracy <= 60.0 => {
                let route = state.route.read_untracked();
                let Some(route) = route.as_ref() else { return };
                locate(&route.points, lon, lat, last.get(), route.filtered_ascend_m)
            }
            "fix" => Gps::Weak,
            _ => Gps::Unavailable,
        };
        if let Gps::OnRoute { along, .. } = gps {
            last.set(Some(along));
        }
        state.gps.set(gps);
    });
}

fn next_turn<'a>(
    points: &[RoutePoint],
    hints: &'a [VoiceHintItem],
    along: f64,
) -> Option<(usize, &'a VoiceHintItem, f64)> {
    hints.iter().enumerate().find_map(|(i, h)| {
        let distance = points.get(h.index_in_track)?.cum_dist_m - along;
        (distance > 0.0).then_some((i, h, distance))
    })
}

fn length(route: &ComputedRoute) -> f64 {
    route.points.last().map_or(0.0, |p| p.cum_dist_m)
}

pub fn open_directions(state: UiState) {
    if let Gps::OnRoute { along, .. } = state.gps.get_untracked()
        && let Some(route) = state.route.read_untracked().as_ref()
    {
        state
            .selected_turn
            .set(next_turn(&route.points, &route.voice_hints, along).map(|(i, _, _)| i));
    }
    state.open_ride_panel(SidebarTab::Turns);
}

#[component]
pub fn RideBanner(state: UiState) -> impl IntoView {
    let cue = move || {
        let route = state.route.read();
        let route = route.as_ref()?;
        let (along, preview) = match state.gps.get() {
            Gps::Off => (0.0, true),
            Gps::OnRoute { along, .. } => (along, false),
            Gps::Waiting => return Some((None, "Finding location…".into(), "GPS".into())),
            Gps::Denied => {
                return Some((
                    None,
                    "Location blocked".into(),
                    "Allow access in browser".into(),
                ));
            }
            Gps::Unavailable => return Some((None, "GPS unavailable".into(), "Try again".into())),
            Gps::Weak => return Some((None, "Weak GPS signal".into(), "Waiting for a fix".into())),
            Gps::Away(m) => {
                return Some((
                    None,
                    "Off route".into(),
                    format!("{} away", format_distance(m)),
                ));
            }
        };
        let left = (length(route) - along).max(0.0);
        if !preview && left == 0.0 {
            return Some((Some(100), "Destination".into(), "Arrived".into()));
        }
        let (cmd, instruction, meters) = next_turn(&route.points, &route.voice_hints, along)
            .map_or((100, "Destination".to_string(), left), |(_, hint, d)| {
                (hint.cmd_idx, hint.label(), d)
            });
        let dist = format_distance(meters.round() as i32);
        Some((
            Some(cmd),
            instruction,
            if preview {
                format!("Preview · {dist}")
            } else {
                format!("In {dist}")
            },
        ))
    };
    view! {
        <div class="ride-banner">
            <button class="ride-cue" on:click=move |_| open_directions(state)>
                {move || cue().map(|(cmd, label, detail)| view! {
                    {cmd.map(|cmd| view! { <TurnArrow cmd_idx=cmd /> })}
                    <span><small>{detail}</small><strong>{label}</strong></span>
                })}
            </button>
            <button class="gps-toggle" aria-pressed=move || state.gps.get().watching().to_string()
                on:click=move |_| {
                    let start = !state.gps.get_untracked().watching();
                    state.gps.set(if start { Gps::Waiting } else { Gps::Off });
                    map_bridge::watch_location(start);
                }
            >{move || if state.gps.get().watching() { "Stop GPS" } else { "Start GPS" }}</button>
        </div>
    }
}

#[component]
pub fn RouteStats(state: UiState) -> impl IntoView {
    view! {
        {move || state.route.read().as_ref().map(|route| {
            let progress = match state.gps.get() {
                Gps::OnRoute { along, climb_left } => Some((along, climb_left)),
                _ => None,
            };
            let (distance, time, climb) = if let Some((along, climb)) = progress {
                let total = length(route).max(1.0);
                let percent = (along / total * 100.0).floor() as i32;
                ((total - along).max(0.0).round() as i32, format!("{percent}%"), climb)
            } else {
                (route.distance_m, format_duration(route.total_time_s), route.filtered_ascend_m)
            };
            view! {
                <div class="nav-stats">
                    <span>
                        <small>{if progress.is_some() { "Remaining" } else { "Distance" }}</small>
                        <strong class="nav-stat-strong">{format_distance(distance)}</strong>
                    </span>
                    <span class="nav-duration">
                        <small>{if progress.is_some() { "Complete" } else { "Est. time" }}</small>
                        {time}
                    </span>
                    <span class="nav-ascent">
                        <small>{if progress.is_some() { "Climb left" } else { "Ascent" }}</small>
                        {format!("+{} m", format_thousands(climb))}
                    </span>
                </div>
            }
        })}
    }
}

#[component]
pub fn NextStop(state: UiState) -> impl IntoView {
    view! {
        {move || {
            let Gps::OnRoute { along, .. } = state.gps.get() else { return None };
            let pois = state.pois.read();
            let pinned = state.pinned_pois.read();
            let route = state.route.read();
            let radius = f64::from(state.poi_corridor_m.get());
            let is_stop = |cat: PoiCategory| {
                matches!(cat, PoiCategory::Water | PoiCategory::Cafe | PoiCategory::FoodShop | PoiCategory::Bike)
            };
            let mut best: Option<(f64, f64, f64, i32, String)> = None;
            let mut consider = |dist_ahead: f64, lon: f64, lat: f64, off_m: f64, cat: PoiCategory, name: &str| {
                if dist_ahead > 0.0 && best.as_ref().is_none_or(|b| dist_ahead < b.0) {
                    best = Some((
                        dist_ahead,
                        lon,
                        lat,
                        off_m.round() as i32,
                        format!("{} · {name}", cat.short_label()),
                    ));
                }
            };
            for p in pois.iter() {
                if is_stop(p.category)
                    && let Some(off) = p.off_route_m.filter(|&o| o <= radius)
                    && let Some(rd) = p.route_dist_m
                {
                    consider(rd - along, p.lon, p.lat, off, p.category, &p.name);
                }
            }
            if let Some(route_ref) = route.as_ref() {
                for pin in pinned.iter() {
                    if is_stop(pin.category)
                        && let Some(proj) = crate::enrichment::project_onto_route(&route_ref.points, pin.lon, pin.lat)
                        && proj.off_route_m <= radius
                    {
                        consider(
                            proj.cum_dist_m - along,
                            pin.lon,
                            pin.lat,
                            proj.off_route_m,
                            pin.category,
                            &pin.name,
                        );
                    }
                }
            }
            let (d, lon, lat, offset, name) = best?;
            Some(view! {
                <button class="next-stop" on:click=move |_| map_bridge::pan_to_zoom(lon,lat,16)>
                    <IconDirections /> <strong>{format_distance(d.round() as i32)}</strong>
                    <span>{name}</span>
                    {(offset > 30).then(|| view! { <small>{format!("{} off route", format_distance(offset))}</small> })}
                </button>
            })
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn point(lon: f64, cum_dist_m: f64, ele: f64) -> RoutePoint {
        RoutePoint {
            lon,
            lat: 0.0,
            ele: Some(ele),
            cum_dist_m,
            grade_pct: 0.0,
        }
    }
    #[test]
    fn progress_interpolates_long_segments_and_rejects_distant_fixes() {
        let pts = [
            point(0., 0., 0.),
            point(0.01, 1112., 100.),
            point(0.02, 2224., 50.),
        ];
        assert_eq!(
            locate(&pts, 0.005, 0., None, 80),
            Gps::OnRoute {
                along: 556.,
                climb_left: 40
            }
        );
        assert!(matches!(locate(&pts, 0.005, 0.003, None, 80), Gps::Away(_)));
        assert!(matches!(locate(&pts, 0.0205, 0., None, 80), Gps::Away(_)));
        assert_eq!(
            locate(&pts, 0.01995, 0., None, 80),
            Gps::OnRoute {
                along: 2224.,
                climb_left: 0
            }
        );
        let hints = [1, 2].map(|index_in_track| VoiceHintItem {
            index_in_track,
            cmd_idx: 2,
            exit: 0,
        });
        assert_eq!(next_turn(&pts, &hints, 1112.).unwrap().0, 1);
        assert!(next_turn(&pts, &hints, 2224.).is_none());
    }
    #[test]
    fn out_and_back_uses_previous_progress_to_choose_the_return_leg() {
        let pts = [
            point(0., 0., 0.),
            point(0.01, 1112., 0.),
            point(0., 2224., 0.),
        ];
        assert_eq!(
            locate(&pts, 0.005, 0., Some(1650.), 0),
            Gps::OnRoute {
                along: 1668.,
                climb_left: 0
            }
        );
    }

    #[test]
    fn locate_handles_fewer_than_two_points_without_infinity_saturation() {
        assert_eq!(locate(&[], 8.68, 50.11, None, 0), Gps::Unavailable);
        assert_eq!(
            locate(&[point(8.68, 0.0, 100.0)], 8.68, 50.11, None, 0),
            Gps::Unavailable
        );
    }
}
