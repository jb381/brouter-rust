//! Reactive Leptos signals, undo/redo history, and multi-GPX parcours / free-leg state
//! for the BRouter Web UI.

use std::collections::HashMap;

use leptos::prelude::*;

use crate::api::{ComputedRoute, NogoCircle, NogoPolygon, ProfileSummary, SegmentInfo, WaypointPt};
use crate::parcours::{
    FreeLegKey, ParcoursSegment, ParsedGpxTrack, SavedFreeLeg, parcours_color_for_index,
};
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
    Parcours,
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
    pub parcours_segments: RwSignal<Vec<ParcoursSegment>>,
    pub next_parcours_id: RwSignal<u64>,
    pub free_legs: RwSignal<HashMap<FreeLegKey, SavedFreeLeg>>,
    pub active_leg: RwSignal<Option<FreeLegKey>>,
    pub batch_routing_legs: RwSignal<bool>,
    pub batch_route_gen: RwSignal<u64>,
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
            sidebar_open: RwSignal::new(false),
            elevation_open: RwSignal::new(false),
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
            parcours_segments: RwSignal::new(Vec::new()),
            next_parcours_id: RwSignal::new(1),
            free_legs: RwSignal::new(HashMap::new()),
            active_leg: RwSignal::new(None),
            batch_routing_legs: RwSignal::new(false),
            batch_route_gen: RwSignal::new(0),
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

    /// Appends a parsed GPX track as a new mandatory parcours segment with a distinct color.
    pub fn add_parcours_segment(&self, parsed: ParsedGpxTrack, filename: String) -> u64 {
        let id = self.next_parcours_id.get_untracked();
        self.next_parcours_id.set(id + 1);
        let color = parcours_color_for_index((id as usize).saturating_sub(1));
        let seg = ParcoursSegment {
            id,
            name: parsed.name,
            filename,
            points: parsed.points,
            distance_m: parsed.distance_m,
            ascent_m: parsed.ascent_m,
            descent_m: parsed.descent_m,
            color,
            visible: true,
        };
        self.parcours_segments.update(|list| list.push(seg));
        id
    }

    /// Snapshots the currently active free leg's editor parameters back into `free_legs`.
    pub fn snapshot_active_leg(&self) {
        let Some(key) = self.active_leg.get_untracked() else {
            return;
        };
        let wpts = self.waypoints.get_untracked();
        let profile = self.selected_profile.get_untracked();
        let custom_profile_id = self.custom_profile_id.get_untracked();
        let param_overrides = self.param_overrides.get_untracked();
        let alternative_idx = self.alternative_idx.get_untracked();
        let route = self.route.get_untracked();
        let err = self.error.get_untracked();

        self.free_legs.update(|legs| {
            let entry = legs.entry(key).or_insert_with(|| {
                SavedFreeLeg::new(
                    profile.clone(),
                    custom_profile_id.clone(),
                    param_overrides.clone(),
                )
            });
            entry.update_from_editor_waypoints(&wpts);
            entry.profile = profile;
            entry.custom_profile_id = custom_profile_id;
            entry.param_overrides = param_overrides;
            entry.alternative_idx = alternative_idx;
            if route.is_some() {
                entry.route = route;
                entry.error = None;
            } else if err.is_some() {
                entry.error = err;
            }
        });
    }

    /// Returns `(from_seg_end, to_seg_start)` for a consecutive parcours pair.
    pub fn leg_anchor_coords(&self, key: FreeLegKey) -> Option<((f64, f64), (f64, f64))> {
        let segs = self.parcours_segments.get_untracked();
        let pair = segs.windows(2).find(|w| (w[0].id, w[1].id) == key)?;
        Some((pair[0].end_coord()?, pair[1].start_coord()?))
    }

    /// Activates a free leg between two consecutive mandatory parcours segments for live editing.
    /// Returns the leg's anchor endpoints if the leg exists and was activated.
    pub fn select_free_leg(&self, key: FreeLegKey) -> Option<((f64, f64), (f64, f64))> {
        if self.active_leg.get_untracked() == Some(key) {
            return self.leg_anchor_coords(key);
        }
        let (start, end) = self.leg_anchor_coords(key)?;

        // Cancel any running batch route operation and persist the outgoing active leg
        self.batch_route_gen.update(|g| *g += 1);
        self.batch_routing_legs.set(false);
        self.snapshot_active_leg();

        let existing = self.free_legs.get_untracked().get(&key).cloned();
        let leg = existing.unwrap_or_else(|| {
            SavedFreeLeg::new(
                self.selected_profile.get_untracked(),
                self.custom_profile_id.get_untracked(),
                self.param_overrides.get_untracked(),
            )
        });
        let wpts = leg.build_waypoints(start, end);

        self.free_legs.update(|legs| {
            legs.entry(key).or_insert_with(|| leg.clone());
        });

        self.undo_stack.update(|s| s.clear());
        self.redo_stack.update(|s| s.clear());
        self.roundtrip_open.set(false);
        self.active_leg.set(Some(key));
        self.selected_profile.set(leg.profile);
        self.custom_profile_id.set(leg.custom_profile_id);
        self.param_overrides.set(leg.param_overrides);
        self.alternative_idx.set(leg.alternative_idx);
        self.error.set(None);
        self.waypoints.set(wpts);
        Some((start, end))
    }

    /// Exits active free-leg editing while keeping all planned legs persisted and visible on the map.
    pub fn exit_free_leg(&self, save_current: bool) {
        if save_current {
            self.snapshot_active_leg();
        }
        self.active_leg.set(None);
        self.undo_stack.update(|s| s.clear());
        self.redo_stack.update(|s| s.clear());
        self.waypoints.set(Vec::new());
        self.route.set(None);
        self.local_exports.set(None);
        self.error.set(None);
    }

    /// Resets a free leg's saved route and via-points back to unplanned state.
    pub fn reset_free_leg(&self, key: FreeLegKey) {
        if self.active_leg.get_untracked() == Some(key) {
            self.exit_free_leg(false);
        }
        self.free_legs.update(|legs| {
            legs.remove(&key);
        });
    }

    /// Inserts a waypoint cleanly: appends in normal planner mode, or inserts as a via-point
    /// right before the locked end anchor when editing a free leg.
    pub fn add_waypoint_point(&self, lon: f64, lat: f64) {
        self.push_history();
        let locked = self.active_leg.get_untracked().is_some();
        self.waypoints.update(|v| {
            if locked && v.len() >= 2 {
                let pos = v.len() - 1;
                v.insert(pos, WaypointPt::new(lon, lat));
            } else {
                v.push(WaypointPt::new(lon, lat));
            }
        });
    }

    /// Toggles visibility of the parcours segment at `idx`.
    pub fn toggle_parcours_visibility(&self, idx: usize) {
        self.parcours_segments.update(|list| {
            if let Some(seg) = list.get_mut(idx) {
                seg.visible = !seg.visible;
            }
        });
    }

    /// Moves parcours segment at `idx` by `delta` (`-1` up, `+1` down).
    pub fn move_parcours_segment(&self, idx: usize, delta: isize) {
        let len = self.parcours_segments.get_untracked().len();
        let target = idx as isize + delta;
        if idx >= len || target < 0 || (target as usize) >= len {
            return;
        }
        self.batch_route_gen.update(|g| *g += 1);
        self.batch_routing_legs.set(false);
        self.snapshot_active_leg();

        self.parcours_segments.update(|list| {
            list.swap(idx, target as usize);
        });

        if let Some(active) = self.active_leg.get_untracked()
            && self.leg_anchor_coords(active).is_none()
        {
            self.exit_free_leg(false);
        }
    }

    /// Reverses the direction of the parcours segment at `idx` and refreshes any affected legs.
    pub fn reverse_parcours_segment(&self, idx: usize) {
        self.batch_route_gen.update(|g| *g += 1);
        self.batch_routing_legs.set(false);

        let mut seg_id = None;
        self.parcours_segments.update(|list| {
            if let Some(seg) = list.get_mut(idx) {
                seg.reverse_direction();
                seg_id = Some(seg.id);
            }
        });
        let Some(id) = seg_id else {
            return;
        };

        // Invalidate cached routes for legs adjacent to the reversed segment
        self.free_legs.update(|legs| {
            for (&(from_id, to_id), leg) in legs.iter_mut() {
                if from_id == id || to_id == id {
                    leg.route = None;
                    leg.error = None;
                }
            }
        });

        // If the currently active leg touches this segment, update its anchor coordinates immediately
        if let Some(active @ (from_id, to_id)) = self.active_leg.get_untracked()
            && (from_id == id || to_id == id)
            && let Some((start, end)) = self.leg_anchor_coords(active)
        {
            self.waypoints.update(|wpts| {
                if wpts.len() >= 2 {
                    wpts[0].lon = start.0;
                    wpts[0].lat = start.1;
                    let last = wpts.len() - 1;
                    wpts[last].lon = end.0;
                    wpts[last].lat = end.1;
                }
            });
        }
    }

    /// Removes the parcours segment at `idx` and cleans up legs referencing it.
    pub fn remove_parcours_segment(&self, idx: usize) {
        self.batch_route_gen.update(|g| *g += 1);
        self.batch_routing_legs.set(false);

        let mut removed_id = None;
        self.parcours_segments.update(|list| {
            if idx < list.len() {
                removed_id = Some(list.remove(idx).id);
            }
        });
        let Some(id) = removed_id else {
            return;
        };

        if let Some((from_id, to_id)) = self.active_leg.get_untracked()
            && (from_id == id || to_id == id)
        {
            self.exit_free_leg(false);
        }

        self.free_legs.update(|legs| {
            legs.retain(|&(from_id, to_id), _| from_id != id && to_id != id);
        });
    }

    /// Clears all imported parcours segments and planned free legs.
    pub fn clear_parcours(&self) {
        self.batch_route_gen.update(|g| *g += 1);
        self.batch_routing_legs.set(false);
        if self.active_leg.get_untracked().is_some() {
            self.exit_free_leg(false);
        }
        self.parcours_segments.set(Vec::new());
        self.free_legs.update(|legs| legs.clear());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parcours::GpxTrackPoint;
    use leptos::reactive::owner::Owner;

    fn mk_parsed(name: &str, pts: &[(f64, f64)]) -> ParsedGpxTrack {
        ParsedGpxTrack {
            name: name.to_owned(),
            points: pts
                .iter()
                .map(|&(lon, lat)| GpxTrackPoint {
                    lon,
                    lat,
                    ele: Some(100.0),
                })
                .collect(),
            distance_m: 1000,
            ascent_m: 50,
            descent_m: 10,
        }
    }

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

    #[test]
    fn parcours_free_leg_lifecycle_anchors_via_insert_and_reorder() {
        let owner = Owner::new();
        owner.with(|| {
            let state = UiState::new();
            let id1 = state.add_parcours_segment(
                mk_parsed("Start", &[(16.37, 48.20), (16.30, 48.18)]),
                "01.gpx".into(),
            );
            let id2 = state.add_parcours_segment(
                mk_parsed("Peak 1", &[(10.45, 46.52), (10.50, 46.55)]),
                "02.gpx".into(),
            );
            let id3 = state.add_parcours_segment(
                mk_parsed("Finish", &[(7.26, 43.70), (7.27, 43.69)]),
                "03.gpx".into(),
            );

            // Select Leg 1 (id1.end -> id2.start)
            assert!(state.select_free_leg((id1, id2)).is_some());
            assert_eq!(state.active_leg.get_untracked(), Some((id1, id2)));
            let wpts = state.waypoints.get_untracked();
            assert_eq!(wpts.len(), 2);
            assert_eq!((wpts[0].lon, wpts[0].lat), (16.30, 48.18));
            assert_eq!((wpts[1].lon, wpts[1].lat), (10.45, 46.52));

            // Adding a waypoint while editing a free leg inserts it as a via-point before the end anchor
            state.add_waypoint_point(13.0, 47.2);
            let wpts = state.waypoints.get_untracked();
            assert_eq!(wpts.len(), 3);
            assert_eq!((wpts[1].lon, wpts[1].lat), (13.0, 47.2));
            assert_eq!((wpts[2].lon, wpts[2].lat), (10.45, 46.52));

            // Switch to Leg 2 -> Leg 1 via-point is persisted
            assert!(state.select_free_leg((id2, id3)).is_some());
            assert_eq!(state.active_leg.get_untracked(), Some((id2, id3)));
            let saved_leg1 = state.free_legs.get_untracked().get(&(id1, id2)).cloned().unwrap();
            assert_eq!(saved_leg1.via_waypoints.len(), 1);
            assert_eq!(saved_leg1.via_waypoints[0].lon, 13.0);

            // Reversing segment 2 updates active Leg 2 start anchor from (10.50, 46.55) to (10.45, 46.52)
            state.reverse_parcours_segment(1);
            let wpts_after_rev = state.waypoints.get_untracked();
            assert_eq!((wpts_after_rev[0].lon, wpts_after_rev[0].lat), (10.45, 46.52));

            // Moving segment 2 up breaks adjacency of (id2, id3) -> exits active leg cleanly
            state.move_parcours_segment(1, -1);
            assert_eq!(state.active_leg.get_untracked(), None);
            assert!(state.waypoints.get_untracked().is_empty());

            // Deleting a segment cleans up legs referencing it
            state.remove_parcours_segment(0);
            assert_eq!(state.parcours_segments.get_untracked().len(), 2);
        });
    }
}
