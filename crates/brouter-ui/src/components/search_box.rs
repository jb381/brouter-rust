//! Floating map address & coordinate search control (OSM Photon + Nominatim fallback + offline `lat, lon`).

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::api::{SearchResult, WaypointPt, search_places, stop_bounds};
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
            let res = search_places(&trimmed, state.public_view.get_untracked()).await;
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
        // Enter also confirms a word typed with an input method. Safari then only sets the code.
        if ev.is_composing() || ev.key_code() == 229 {
            return;
        }
        let Some(field) = input_ref.get_untracked() else {
            return;
        };
        let from = event_target::<web_sys::Element>(&ev);
        match ev.key().as_str() {
            "Enter" if from == **field => {
                ev.prevent_default();
                // A held key must not pick a place the person has not seen yet.
                if ev.repeat() || searching.get_untracked() {
                    return;
                }
                match first_result(&field) {
                    Some(result) => result.click(),
                    None => run_search(),
                }
            }
            "Escape" if open.get_untracked() => {
                ev.prevent_default();
                ev.stop_propagation();
                let _ = field.focus();
                seq.update(|s| *s += 1);
                searching.set(false);
                open.set(false);
            }
            key @ ("ArrowDown" | "ArrowUp") => {
                if let Some(next) = next_result(&field, &from, key == "ArrowDown") {
                    ev.prevent_default();
                    let _ = next.focus();
                }
            }
            _ => {}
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
        show_stops(&state.waypoints.read_untracked());
    };

    view! {
        <div class=if stop.is_some() { "stop-search" } else { "map-search-box" } class:stop-add=stop == Some("+")
            on:keydown=on_keydown
        >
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
                    <div class="search-dropdown" role="group" aria-label="Search results">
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
                                        title=if stop.is_some() { "Use as stop" } else { "Center map here" }
                                        on:click=move |ev| {
                                            open.set(false);
                                            if stop.is_none() {
                                                query.set(String::new());
                                                if ev.detail() == 0
                                                    && let Some(field) = input_ref.get_untracked()
                                                {
                                                    let _ = field.focus();
                                                }
                                            }
                                            if stop == Some("B") {
                                                state.reveal_map();
                                            }
                                            if stop.is_some() {
                                                add_stop(&item);
                                                focus_next_field(&ev);
                                            } else {
                                                map_bridge::pan_to_zoom(lon, lat, 13);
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
                                        title="Add as stop"
                                        on:click=move |_| {
                                            add_stop(&place);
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
            <span class="visually-hidden" role="status">{move || {
                if !open.get() {
                    return String::new();
                }
                if searching.get() {
                    return "Searching…".to_owned();
                }
                let list = results.read();
                match list.first() {
                    None => search_err.get().unwrap_or_default(),
                    Some(first) => format!(
                        "Places found: {}. Press Enter for {} or use the arrow keys.",
                        list.len(),
                        first.stop_name.as_ref().unwrap_or(&first.title)
                    ),
                }
            }}</span>
        </div>
    }
}

/// Goes close to the only stop. Moves for further ones only if a stop is out of view.
fn show_stops(stops: &[WaypointPt]) {
    if let [stop] = stops {
        map_bridge::pan_to_zoom(stop.lon, stop.lat, 13);
    } else if let Some((w, s, e, n)) = stop_bounds(stops)
        && !map_bridge::get_map_bounds()
            .is_some_and(|v| v.west <= w && v.south <= s && e <= v.east && n <= v.north)
    {
        // Room for the search bar above and for the route summary, which opens later and
        // makes the map lower.
        let height = n - s;
        map_bridge::fit_geo_bounds(w, s - 0.08 * height, e, n + 0.2 * height);
    }
}

fn result_in(parent: &web_sys::Element) -> Option<web_sys::HtmlElement> {
    parent.query_selector(".search-result-main").ok()??.dyn_into().ok()
}

fn first_result(field: &web_sys::Element) -> Option<web_sys::HtmlElement> {
    result_in(&field.closest(".stop-search, .map-search-box").ok()??)
}

/// Where an arrow key leads. Up from the first result goes back to the field.
fn next_result(
    field: &web_sys::HtmlElement,
    from: &web_sys::Element,
    down: bool,
) -> Option<web_sys::HtmlElement> {
    match from.closest(".search-result-row").ok()? {
        None if down => first_result(field),
        None => None,
        Some(row) if down => result_in(&row.next_element_sibling()?),
        Some(row) => match row.previous_element_sibling() {
            Some(row) => result_in(&row),
            None => Some(field.clone()),
        },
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
    if !touch && !touch_device() {
        focus_stop_field();
    }
}

/// Whether fingers are the main way to point. WebKit can report a tap's click as a mouse.
pub fn touch_device() -> bool {
    window()
        .match_media("(pointer: coarse)")
        .ok()
        .flatten()
        .is_some_and(|query| query.matches())
}

/// Puts the focus in the first stop field that can be used.
pub fn focus_stop_field() {
    request_animation_frame(|| {
        if let Ok(Some(input)) = document().query_selector(".stop-search input:enabled")
            && let Ok(input) = input.dyn_into::<web_sys::HtmlElement>()
        {
            let _ = input.focus();
        }
    });
}
