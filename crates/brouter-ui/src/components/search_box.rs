//! Floating map address & coordinate search control (OSM Photon + Nominatim fallback + offline `lat, lon`).

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::api::{SearchResult, search_places};
use crate::components::icons::{IconArrow, IconClose, IconMapPin, IconPlus, IconSearch};
use crate::map_bridge;
use crate::state::UiState;

#[component]
pub fn SearchBox(
    state: UiState,
    #[prop(optional)] stop: Option<&'static str>,
    #[prop(optional)] input_ref: NodeRef<leptos::html::Input>,
) -> impl IntoView {
    let placeholder = match stop {
        Some("A") => "Choose a starting point",
        Some("B") => "Choose a destination",
        Some(_) => "Add a stop",
        None => "Search places or coordinates",
    };
    let waiting_for_start = move || stop == Some("B") && state.waypoints.read().is_empty();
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

        results.set(Vec::new());
        searching.set(true);
        search_err.set(None);
        open.set(true);

        spawn_local(async move {
            let res = search_places(&trimmed).await;
            if seq.try_get_untracked() != Some(cur) {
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
            if stop.is_some() {
                reveal_results();
            }
        });
    };

    let on_keydown = move |ev: KeyboardEvent| {
        if ev.key() == "Enter" {
            ev.prevent_default();
            run_search();
        } else if ev.key() == "Escape" && open.get_untracked() {
            ev.prevent_default();
            ev.stop_propagation();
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

    let add_stop = move |place: &SearchResult| {
        if let Some(name) = &place.stop_name {
            state.name_stop(place.lon, place.lat, name.clone());
        }
        state.add_waypoint_point(place.lon, place.lat);
    };

    view! {
        <div class=if stop.is_some() { "stop-search" } else { "map-search-box" } class:stop-add=stop == Some("+")>
            <div class="search-input-row">
                {match stop {
                    Some("+") => view! { <span class="search-leading-icon"><IconPlus /></span> }.into_any(),
                    Some(tag) => view! { <span class="wpt-dot" class:start=tag=="A" class:end=tag=="B">{tag}</span> }.into_any(),
                    None => view! { <span class="search-leading-icon"><IconSearch /></span> }.into_any(),
                }}
                <input
                    type="text"
                    class="search-input"
                    node_ref=input_ref
                    placeholder=if stop.is_some() { placeholder } else { "Search the map" }
                    aria-label=placeholder
                    title=stop.is_none().then_some("Search the map (/ with map focused)")
                    aria-keyshortcuts=stop.is_none().then_some("/")
                    disabled=waiting_for_start
                    enterkeyhint="search"
                    prop:value=move || query.get()
                    on:input=move |ev| {
                        let v = event_target_value(&ev);
                        seq.update(|s| *s += 1);
                        searching.set(false);
                        open.set(false);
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
                    class="search-go-btn" disabled=move || query.read().trim().is_empty()
                    title="Search address"
                    on:click=move |_| run_search()
                >
                    {move || if searching.get() {
                        view! { <span class="spinner spinner-dark"></span> }.into_any()
                    } else {
                        view! { <IconArrow /> }.into_any()
                    }}
                </button>
            </div>

            {move || open.get().then(|| {
                let items = results.get();
                let err = search_err.get();
                let is_loading = searching.get();
                let add_label = match state.waypoints.read().len() {
                    0 => "Start",
                    1 => "End",
                    _ => "Add",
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
                            let place = item.clone();
                            view! {
                                <div class="search-result-row">
                                    <button
                                        type="button"
                                        class="search-result-main"
                                        title=if stop.is_some() { "Set waypoint" } else { "Center map here" }
                                        on:click=move |ev| {
                                            open.set(false);
                                            if stop.is_none() {
                                                query.set(String::new());
                                            }
                                            map_bridge::pan_to_zoom(lon, lat, 13);
                                            if stop == Some("B") {
                                                state.reveal_map();
                                            }
                                            if stop.is_some() {
                                                add_stop(&item);
                                                if stop == Some("+") {
                                                    focus_next_field(&ev);
                                                }
                                            }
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
                                        class="search-add-btn" hidden=stop.is_some()
                                        title="Add as route waypoint"
                                        on:click=move |_| {
                                            add_stop(&place);
                                            map_bridge::pan_to_zoom(lon, lat, 13);
                                            query.set(String::new());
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

// Below a long list the results can open outside the visible part of the planner.
fn reveal_results() {
    request_animation_frame(|| {
        if let Ok(Some(results)) = document().query_selector(".stop-search .search-dropdown") {
            let options = web_sys::ScrollIntoViewOptions::new();
            options.set_block(web_sys::ScrollLogicalPosition::Nearest);
            results.scroll_into_view_with_scroll_into_view_options(&options);
        }
    });
}

// The list is rebuilt with an empty field. Keep typing there, but do not bring up the
// on-screen keyboard again: it would cover the stop that was just added.
fn focus_next_field(ev: &web_sys::MouseEvent) {
    let touch = ev
        .dyn_ref::<web_sys::PointerEvent>()
        .is_some_and(|ev| ev.pointer_type() == "touch");
    if touch {
        return;
    }
    request_animation_frame(|| {
        if let Ok(Some(input)) = document().query_selector(".stop-add input")
            && let Ok(input) = input.dyn_into::<web_sys::HtmlElement>()
        {
            let _ = input.focus();
        }
    });
}
