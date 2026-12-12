//! Reactive Leptos signals and undo/redo history for the BRouter Web UI.

use std::collections::HashMap;

use leptos::prelude::*;

use crate::api::{ComputedRoute, NogoCircle, NogoPolygon, ProfileSummary, SegmentInfo, WaypointPt};
use crate::wasm_engine::LocalExports;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawMode {
    Waypoint,
    Nogo,
    NogoPolygon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineBackend {
    Server,
    LocalWasm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarTab {
    Profile,
    Waypoints,
    Turns,
    Data,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteColorMode {
    Classic,
    Slope,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistorySnapshot {
    pub waypoints: Vec<WaypointPt>,
    pub nogos: Vec<NogoCircle>,
    pub nogo_polygons: Vec<NogoPolygon>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceTrack {
    pub name: String,
    pub coords: Vec<(f64, f64)>,
}

const MAX_HISTORY: usize = 50;

#[derive(Clone, Copy)]
pub struct UiState {
    pub profiles: RwSignal<Vec<ProfileSummary>>,
    pub segments: RwSignal<Vec<SegmentInfo>>,
    pub local_segments: RwSignal<Vec<SegmentInfo>>,
    pub engine_backend: RwSignal<EngineBackend>,
    pub local_exports: RwSignal<Option<LocalExports>>,
    pub wasm_upload_gen: RwSignal<u64>,
    pub backend_user_gen: RwSignal<u64>,
    pub skip_next_route_calc: RwSignal<bool>,
    pub selected_profile: RwSignal<String>,
    pub custom_profile_id: RwSignal<Option<String>>,
    pub param_overrides: RwSignal<HashMap<String, String>>,
    pub alternative_idx: RwSignal<u8>,
    pub waypoints: RwSignal<Vec<WaypointPt>>,
    pub nogos: RwSignal<Vec<NogoCircle>>,
    pub nogo_polygons: RwSignal<Vec<NogoPolygon>>,
    pub draft_polygon: RwSignal<Vec<(f64, f64)>>,
    pub nogo_radius_m: RwSignal<f64>,
    pub draw_mode: RwSignal<DrawMode>,
    pub roundtrip_open: RwSignal<bool>,
    pub roundtrip_radius_km: RwSignal<f64>,
    pub roundtrip_dir_deg: RwSignal<f64>,
    pub roundtrip_points: RwSignal<usize>,
    pub sidebar_tab: RwSignal<SidebarTab>,
    pub sidebar_open: RwSignal<bool>,
    pub elevation_open: RwSignal<bool>,
    pub route_color_mode: RwSignal<RouteColorMode>,
    pub route: RwSignal<Option<ComputedRoute>>,
    pub loading: RwSignal<bool>,
    pub error: RwSignal<Option<String>>,
    pub hovered_point_idx: RwSignal<Option<usize>>,
    pub editor_open: RwSignal<bool>,
    pub editor_source: RwSignal<String>,
    pub editor_status: RwSignal<Option<String>>,
    pub editor_seq: RwSignal<u64>,
    pub map_view: RwSignal<Option<(u8, f64, f64)>>,
    pub undo_stack: RwSignal<Vec<HistorySnapshot>>,
    pub redo_stack: RwSignal<Vec<HistorySnapshot>>,
    pub reference_track: RwSignal<Option<ReferenceTrack>>,
    pub link_copied: RwSignal<bool>,
    pub gpx_dragging: RwSignal<bool>,
}

impl UiState {
    pub fn new() -> Self {
        Self {
            profiles: RwSignal::new(Vec::new()),
            segments: RwSignal::new(Vec::new()),
            local_segments: RwSignal::new(Vec::new()),
            engine_backend: RwSignal::new(EngineBackend::Server),
            local_exports: RwSignal::new(None),
            wasm_upload_gen: RwSignal::new(0),
            backend_user_gen: RwSignal::new(0),
            skip_next_route_calc: RwSignal::new(false),
            selected_profile: RwSignal::new("trekking".to_owned()),
            custom_profile_id: RwSignal::new(None),
            param_overrides: RwSignal::new(HashMap::new()),
            alternative_idx: RwSignal::new(0),
            waypoints: RwSignal::new(Vec::new()),
            nogos: RwSignal::new(Vec::new()),
            nogo_polygons: RwSignal::new(Vec::new()),
            draft_polygon: RwSignal::new(Vec::new()),
            nogo_radius_m: RwSignal::new(80.0),
            draw_mode: RwSignal::new(DrawMode::Waypoint),
            roundtrip_open: RwSignal::new(false),
            roundtrip_radius_km: RwSignal::new(5.0),
            roundtrip_dir_deg: RwSignal::new(45.0),
            roundtrip_points: RwSignal::new(5),
            sidebar_tab: RwSignal::new(SidebarTab::Waypoints),
            sidebar_open: RwSignal::new(true),
            elevation_open: RwSignal::new(true),
            route_color_mode: RwSignal::new(RouteColorMode::Slope),
            route: RwSignal::new(None),
            loading: RwSignal::new(false),
            error: RwSignal::new(None),
            hovered_point_idx: RwSignal::new(None),
            editor_open: RwSignal::new(false),
            editor_source: RwSignal::new(String::new()),
            editor_status: RwSignal::new(None),
            editor_seq: RwSignal::new(0),
            map_view: RwSignal::new(None),
            undo_stack: RwSignal::new(Vec::new()),
            redo_stack: RwSignal::new(Vec::new()),
            reference_track: RwSignal::new(None),
            link_copied: RwSignal::new(false),
            gpx_dragging: RwSignal::new(false),
        }
    }

    /// On narrow screens the planner covers the map instead of sitting beside it.
    pub fn reveal_map(&self) {
        if let Some(win) = web_sys::window()
            && let Ok(width) = win.inner_width()
            && width.as_f64().is_some_and(|px| px <= 768.0)
        {
            self.sidebar_open.set(false);
        }
    }

    pub fn active_profile_name(&self) -> String {
        self.custom_profile_id
            .get()
            .unwrap_or_else(|| self.selected_profile.get())
    }

    /// Saves the current waypoints & nogos onto the undo stack before a mutation.
    pub fn push_history(&self) {
        let snap = HistorySnapshot {
            waypoints: self.waypoints.get_untracked(),
            nogos: self.nogos.get_untracked(),
            nogo_polygons: self.nogo_polygons.get_untracked(),
        };
        self.undo_stack.update(|stack| {
            if stack.last() == Some(&snap) {
                return;
            }
            stack.push(snap);
            if stack.len() > MAX_HISTORY {
                stack.remove(0);
            }
        });
        self.redo_stack.update(|stack| stack.clear());
    }

    pub fn undo(&self) {
        let mut popped = None;
        self.undo_stack.update(|stack| {
            popped = stack.pop();
        });
        if let Some(prev) = popped {
            let current = HistorySnapshot {
                waypoints: self.waypoints.get_untracked(),
                nogos: self.nogos.get_untracked(),
                nogo_polygons: self.nogo_polygons.get_untracked(),
            };
            self.redo_stack.update(|stack| {
                stack.push(current);
                if stack.len() > MAX_HISTORY {
                    stack.remove(0);
                }
            });
            self.waypoints.set(prev.waypoints);
            self.nogos.set(prev.nogos);
            self.nogo_polygons.set(prev.nogo_polygons);
        }
    }

    pub fn redo(&self) {
        let mut popped = None;
        self.redo_stack.update(|stack| {
            popped = stack.pop();
        });
        if let Some(next) = popped {
            let current = HistorySnapshot {
                waypoints: self.waypoints.get_untracked(),
                nogos: self.nogos.get_untracked(),
                nogo_polygons: self.nogo_polygons.get_untracked(),
            };
            self.undo_stack.update(|stack| {
                stack.push(current);
                if stack.len() > MAX_HISTORY {
                    stack.remove(0);
                }
            });
            self.waypoints.set(next.waypoints);
            self.nogos.set(next.nogos);
            self.nogo_polygons.set(next.nogo_polygons);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leptos::reactive::owner::Owner;

    #[test]
    fn undo_redo_history_round_trip_dedup_branch_and_cap() {
        let owner = Owner::new();
        owner.with(|| {
            let state = UiState::new();

            // Active profile prefers custom_profile_id over selected_profile
            assert_eq!(state.active_profile_name(), "trekking");
            state.custom_profile_id.set(Some("custom_42".to_owned()));
            assert_eq!(state.active_profile_name(), "custom_42");
            state.custom_profile_id.set(None);
            state.selected_profile.set("fastbike".to_owned());
            assert_eq!(state.active_profile_name(), "fastbike");

            // Push duplicate snapshots -> deduplicated
            state.push_history();
            state.push_history();
            assert_eq!(state.undo_stack.get_untracked().len(), 1);

            // Mutate waypoints + nogos + polygons
            state.waypoints.set(vec![WaypointPt::new(8.68, 50.11)]);
            state.push_history();
            state.waypoints.set(vec![
                WaypointPt::new(8.68, 50.11),
                WaypointPt::new(8.65, 50.12),
            ]);
            state.nogos.set(vec![NogoCircle {
                lon: 8.66,
                lat: 50.11,
                radius: 100.0,
            }]);
            assert_eq!(state.undo_stack.get_untracked().len(), 2);

            // Undo restores previous state and populates redo
            state.undo();
            assert_eq!(state.waypoints.get_untracked().len(), 1);
            assert!(state.nogos.get_untracked().is_empty());
            assert_eq!(state.redo_stack.get_untracked().len(), 1);

            // Redo restores the 2-waypoint + nogo state
            state.redo();
            assert_eq!(state.waypoints.get_untracked().len(), 2);
            assert_eq!(state.nogos.get_untracked().len(), 1);
            assert!(state.redo_stack.get_untracked().is_empty());

            // Undo then push_history clears redo branch
            state.undo();
            assert_eq!(state.redo_stack.get_untracked().len(), 1);
            state.waypoints.set(vec![WaypointPt::new(9.0, 49.0)]);
            state.push_history();
            assert!(state.redo_stack.get_untracked().is_empty());

            // Cap at MAX_HISTORY (50)
            for i in 0..70 {
                state
                    .waypoints
                    .set(vec![WaypointPt::new(8.0 + f64::from(i) * 0.01, 50.0)]);
                state.push_history();
            }
            assert_eq!(state.undo_stack.get_untracked().len(), MAX_HISTORY);
        });
    }
}
