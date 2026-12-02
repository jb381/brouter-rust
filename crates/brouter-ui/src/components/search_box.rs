//! Floating map address & coordinate search control (OSM Photon + Nominatim fallback + offline `lat, lon`).

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::api::{SearchResult, WaypointPt, search_places};
use crate::components::icons::{IconClose, IconMapPin, IconPlus, IconSearch};
use crate::map_bridge;
use crate::state::UiState;

#[component]
pub fn SearchBox(state: UiState) -> impl IntoView {
    let query = RwSignal::new(String::new());
    let results = RwSignal::new(Vec::<SearchResult>::new());
    let searching = RwSignal::new(false);
    let search_err = RwSignal::new(None::<String>);
    let open = RwSignal::new(false);
    let seq = RwSignal::new(0u64);

    let run_search = move || {
        let q = query.get_untracked();
        let trimmed = q.trim().to_owned();
        let cur = seq.get_untracked() + 1;
        seq.set(cur);

        if trimmed.is_empty() {
            results.set(Vec::new());
            search_err.set(None);
            open.set(false);
            searching.set(false);
            return;
        }

        searching.set(true);
        search_err.set(None);
        open.set(true);

        spawn_local(async move {
            let res = search_places(&trimmed).await;
            if seq.get_untracked() != cur {
                return;
            }
            searching.set(false);
            match res {
                Ok(list) => {
                    if list.is_empty() {
                        search_err.set(Some("No matching places found.".to_owned()));
                    }
                    results.set(list);
                }
                Err(e) => {
                    results.set(Vec::new());
                    search_err.set(Some(e));
                }
            }
        });
    };

    let on_keydown = move |ev: KeyboardEvent| {
        if ev.key() == "Enter" {
            ev.prevent_default();
            run_search();
        } else if ev.key() == "Escape" {
            open.set(false);
        }
    };

    let clear_search = move |_| {
        seq.update(|s| *s += 1);
        query.set(String::new());
        results.set(Vec::new());
        search_err.set(None);
        searching.set(false);
        open.set(false);
    };

    view! {
        <div class="map-search-box" on:click=|ev| ev.stop_propagation()>
            <div class="search-input-row">
                <span class="search-leading-icon"><IconSearch /></span>
                <input
                    type="text"
                    class="search-input"
                    placeholder="Search address, city, or lat, lon…"
                    aria-label="Search address or coordinates"
                    prop:value=move || query.get()
                    on:input=move |ev| {
                        let v = event_target_value(&ev);
                        if v.trim().is_empty() {
                            results.set(Vec::new());
                            search_err.set(None);
                            open.set(false);
                        }
                        query.set(v);
                    }
                    on:keydown=on_keydown
                />
                {move || (!query.get().is_empty()).then(|| view! {
                    <button
                        type="button"
                        class="search-icon-btn"
                        title="Clear search"
                        on:click=clear_search
                    >
                        <IconClose />
                    </button>
                })}
                <button
                    type="button"
                    class="search-go-btn"
                    title="Search address"
                    on:click=move |_| run_search()
                >
                    {move || if searching.get() {
                        view! { <span class="spinner spinner-dark"></span> }.into_any()
                    } else {
                        view! { "Go" }.into_any()
                    }}
                </button>
            </div>

            {move || open.get().then(|| {
                let items = results.get();
                let err = search_err.get();
                let is_loading = searching.get();
                let add_label = match state.waypoints.get().len() {
                    0 => "Start",
                    1 => "Dest",
                    _ => "Via",
                };
                view! {
                    <div class="search-dropdown">
                        {is_loading.then(|| view! {
                            <div class="search-status">"Searching OpenStreetMap…"</div>
                        })}
                        {err.map(|msg| view! {
                            <div class="search-status search-err">{msg}</div>
                        })}
                        {items.into_iter().map(|item| {
                            let lon = item.lon;
                            let lat = item.lat;
                            let title = item.title.clone();
                            let subtitle = item.subtitle.clone();
                            view! {
                                <div class="search-result-row">
                                    <button
                                        type="button"
                                        class="search-result-main"
                                        title="Center map here"
                                        on:click=move |_| {
                                            map_bridge::pan_to_zoom(lon, lat, 13);
                                            open.set(false);
                                        }
                                    >
                                        <span class="search-pin-icon"><IconMapPin /></span>
                                        <span class="search-result-text">
                                            <span class="search-result-title">{title}</span>
                                            {(!subtitle.is_empty()).then(|| view! {
                                                <span class="search-result-sub">{subtitle}</span>
                                            })}
                                        </span>
                                    </button>
                                    <button
                                        type="button"
                                        class="search-add-btn"
                                        title="Add as route waypoint"
                                        on:click=move |_| {
                                            state.push_history();
                                            state.waypoints.update(|v| v.push(WaypointPt::new(lon, lat)));
                                            map_bridge::pan_to_zoom(lon, lat, 13);
                                            open.set(false);
                                        }
                                    >
                                        <IconPlus />
                                        <span>{add_label}</span>
                                    </button>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                }
            })}
        </div>
    }
}
