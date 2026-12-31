//! Place names for stops, kept apart from `WaypointPt` so that a name never changes a route,
//! a link or a saved race leg.

use std::collections::VecDeque;

use leptos::prelude::*;
use serde::{Deserialize, Serialize};
use wasm_bindgen_futures::spawn_local;

use crate::api::reverse_place;
use crate::state::{EngineBackend, UiState};
use crate::wasm_client::sleep_ms;

/// More than any plan holds. The oldest name goes first, its stop then shows coordinates.
const MAX_NAMES: usize = 500;
/// A lookup waits until no further stop was placed or dragged for this long.
const SETTLE_MS: i32 = 400;
/// With the settle time, requests to the public server stay at least a second apart.
const PAUSE_MS: i32 = 600;

pub type StopKey = (i64, i64);

/// Links carry six decimals, so a stop keeps its name when it comes back from one.
pub fn stop_key(lon: f64, lat: f64) -> StopKey {
    ((lon * 1e6).round() as i64, (lat * 1e6).round() as i64)
}

#[derive(Default, Serialize, Deserialize)]
pub struct StopNames(VecDeque<(StopKey, String)>);

impl StopNames {
    pub fn get(&self, lon: f64, lat: f64) -> Option<&str> {
        let key = stop_key(lon, lat);
        self.0.iter().find(|(k, _)| *k == key).map(|(_, name)| name.as_str())
    }

    pub fn insert(&mut self, lon: f64, lat: f64, name: String) {
        let key = stop_key(lon, lat);
        self.0.retain(|(k, _)| *k != key);
        if self.0.len() == MAX_NAMES {
            self.0.pop_front();
        }
        self.0.push_back((key, name));
    }
}

#[derive(Default)]
pub struct StopLookups {
    waiting: VecDeque<(f64, f64)>,
    running: bool,
}

/// Finds a name for a stop the person just placed or dragged on the map. Every failure is
/// silent, the stop then keeps its coordinates.
pub fn look_up_stop(state: UiState, lon: f64, lat: f64) {
    if state.engine_backend.get_untracked() != EngineBackend::Server {
        return;
    }
    let was_running = state.stop_lookups.try_update_value(|lookups| {
        lookups.waiting.push_back((lon, lat));
        std::mem::replace(&mut lookups.running, true)
    });
    if was_running != Some(false) {
        return;
    }
    spawn_local(async move {
        while let Some((lon, lat)) = next_lookup(state).await {
            if let Some(name) = reverse_place(lon, lat).await {
                state.name_stop(lon, lat, name);
            }
            sleep_ms(PAUSE_MS).await;
        }
    });
}

/// Waits for a quiet moment and returns the next stop that still needs a name.
async fn next_lookup(state: UiState) -> Option<(f64, f64)> {
    let waiting = move || {
        state.stop_lookups.try_with_value(|lookups| lookups.waiting.len()).unwrap_or(0)
    };
    loop {
        let before = waiting();
        sleep_ms(SETTLE_MS).await;
        if waiting() == before {
            break;
        }
    }
    let online = state.engine_backend.try_get_untracked() == Some(EngineBackend::Server);
    state.stop_lookups.try_update_value(|lookups| {
        while let Some((lon, lat)) = lookups.waiting.pop_front() {
            // It may have been moved or removed again in the meantime.
            let on_map = state.waypoints.with_untracked(|stops| {
                stops.iter().any(|stop| stop.lon == lon && stop.lat == lat)
            });
            let named = state.stop_names.with_untracked(|names| names.get(lon, lat).is_some());
            if online && on_map && !named {
                return Some((lon, lat));
            }
        }
        lookups.running = false;
        None
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_coordinates_and_stay_bounded() {
        let mut names = StopNames::default();
        names.insert(8.6821, 50.1109, "Römer".into());
        assert_eq!(names.get(8.682_100_4, 50.110_899_6), Some("Römer"));
        assert_eq!(names.get(8.682_102, 50.1109), None);

        names.insert(8.6821, 50.1109, "Paulskirche".into());
        assert_eq!(names.get(8.6821, 50.1109), Some("Paulskirche"));

        for i in 0..MAX_NAMES {
            names.insert(i as f64 / 1000.0, 1.0, i.to_string());
        }
        assert_eq!(names.0.len(), MAX_NAMES);
        assert_eq!(names.get(8.6821, 50.1109), None);
        assert_eq!(names.get(0.499, 1.0), Some("499"));
    }
}
