//! The current error, with the actions that can solve it.

use leptos::prelude::*;

use crate::api::{extract_missing_segment, is_retryable_error};
use crate::components::icons::IconLayers;
use crate::map_bridge;
use crate::state::{EngineBackend, UiState};

/// Sits both on the map and in the planner. The style sheet shows the one in the
/// planner where the planner covers the map, and otherwise the one on the map.
#[component]
pub fn ErrorMessage(state: UiState, class: &'static str) -> impl IntoView {
    move || {
        state.error.get().map(|err| {
            let missing_tile = extract_missing_segment(&err).is_some();
            let missing_file = err.contains(".rd5")
                && state.engine_backend.get_untracked() == EngineBackend::LocalWasm;
            let can_retry = is_retryable_error(&err)
                && state.route.read_untracked().is_none()
                && state.waypoints.read_untracked().len() >= 2;
            view! {
                <div class=class role="alert">
                    <span class="map-error-msg">{err}</span>
                    {missing_file.then(|| view! {
                        <button class="map-error-action" on:click=move |_| state.open_offline_panel()>
                            "Offline routing"
                        </button>
                    })}
                    {missing_tile.then(|| view! {
                        <button
                            class="map-error-action"
                            title="Show installed .rd5 tile boundaries on the map"
                            on:click=move |_| {
                                state.reveal_map();
                                map_bridge::show_segments_overlay();
                            }
                        >
                            <IconLayers />
                            <span>"Show tiles"</span>
                        </button>
                    })}
                    {can_retry.then(|| view! {
                        <button class="map-error-action"
                            on:click=move |_| {
                                state.error.set(None);
                                state.waypoints.notify();
                            }
                        >"Retry"</button>
                    })}
                    <button
                        class="map-error-dismiss"
                        aria-label="Dismiss error"
                        on:click=move |_| state.error.set(None)
                    >"×"</button>
                </div>
            }
        })
    }
}
