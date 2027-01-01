//! Explore & Data Enrichment sidebar panel:
//! - OpenStreetMap POIs via Geofabrik Postpass with Overpass fallback (corridor & viewport search, via-point insert, GPX pinning)
//! - Route weather & headwind/tailwind forecast via Open-Meteo + offline solar daylight warnings

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::components::icons::{
    IconBasket, IconBike, IconChevronDown, IconCoffee, IconDroplet, IconGrid, IconMapPin,
    IconPin, IconShelter, IconSun, IconTent, IconTrain, IconWind,
};
use crate::components::instructions::LoadMoreBar;
use crate::components::sidebar::format_distance;
use crate::components::squadrats_panel::SquadratsPanel;
use crate::enrichment::{
    FoundPlaces, PoiCategory, PoiSearch, PoiSearchScope, WindKind, build_weather_samples,
    count_pois_by_category, evaluate_daylight, fetch_osm_pois, fetch_route_weather,
    format_datetime_local_input, format_hhmm_local, parse_datetime_local_input, wmo_weather_label,
};
use crate::map_bridge;
use crate::state::{ExploreSection, UiState, tz_offset_east_min_at};

const MAX_VIEWPORT_BBOX_DEG_SQ: f64 = 0.85;
const POI_PAGE_SIZE: usize = 50;

fn run_poi_search(state: UiState, search: PoiSearch) {
    let area = search.scope.area_label();
    state.poi_search.set(Some(search.clone()));
    let seq = state.poi_seq.get_untracked() + 1;
    state.poi_seq.set(seq);
    state.poi_loading.set(true);
    state.poi_error.set(None);
    state.poi_status.set(Some(format!("Searching for places {area}…")));

    spawn_local(async move {
        let res = fetch_osm_pois(&search.scope, &search.categories, || {
            // A route edit or Clear can invalidate the search between providers.
            if state.poi_seq.get_untracked() != seq {
                return false;
            }
            state.poi_status.set(Some("Trying another OpenStreetMap server…".to_owned()));
            true
        }).await;
        if state.poi_seq.get_untracked() != seq {
            return;
        }
        state.poi_loading.set(false);
        match res {
            Ok(pois) => {
                state.poi_found.set(Some(FoundPlaces { search, pois }));
                state.show_found_places();
            }
            Err(e) => {
                state.poi_status.set(None);
                state.poi_error.set(Some(e));
            }
        }
    });
}

/// Runs the same search for the current route.
fn repeat_poi_search(state: UiState, mut search: PoiSearch) {
    let current = state.route.get_untracked();
    match &mut search.scope {
        PoiSearchScope::Corridor { route, .. } => {
            let Some(current) = current else { return };
            *route = current;
        }
        PoiSearchScope::Viewport { route, .. } => *route = current,
    }
    run_poi_search(state, search);
}

#[component]
fn StopIcon(category: PoiCategory) -> impl IntoView {
    let icon = match category {
        PoiCategory::Bike => IconBike().into_any(),
        PoiCategory::Water => IconDroplet().into_any(),
        PoiCategory::FoodShop => IconBasket().into_any(),
        PoiCategory::Lodging => IconTent().into_any(),
        PoiCategory::Cafe => IconCoffee().into_any(),
        PoiCategory::Transport => IconTrain().into_any(),
        PoiCategory::Shelter => IconShelter().into_any(),
    };
    view! { <span class="stop-icon tint" style=format!("--tint:{};", category.color())>{icon}</span> }
}

#[component]
pub fn ExplorePanel(state: UiState) -> impl IntoView {
    let picker_open = RwSignal::new(false);
    let picker_button = NodeRef::<leptos::html::Button>::new();
    let visible_pois = RwSignal::new(POI_PAGE_SIZE);
    Effect::new(move |_| {
        state.poi_found.track();
        visible_pois.set(POI_PAGE_SIZE);
    });
    let no_categories = move || state.poi_categories.read().is_empty();
    let counts = Memo::new(move |_| count_pois_by_category(&state.pois.read()));
    let pinned_ids = Memo::new(move |_| {
        state
            .pinned_pois
            .with(|pins| pins.iter().map(|p| p.id.clone()).collect::<HashSet<String>>())
    });
    let poi_count = Memo::new(move |_| state.pois.read().len());
    let has_pois = Memo::new(move |_| poi_count.get() > 0);
    // Rows stay mounted when the route changes, so the keyboard focus and scroll position survive.
    let poi_distances = Memo::new(move |_| {
        state.pois.with(|pois| {
            pois.iter()
                .map(|poi| (poi.id.clone(), (poi.route_dist_m, poi.off_route_m)))
                .collect::<HashMap<_, _>>()
        })
    });
    let poi_outdated = Memo::new(move |_| state.outdated_poi_search().is_some());
    let weather_current = Memo::new(move |_| state.weather_is_current());
    let visible_poi_slice = Memo::new(move |_| {
        let limit = visible_pois.get();
        state
            .pois
            .with(|pois| pois.iter().take(limit).cloned().collect::<Vec<_>>())
    });
    let start_search = move |scope| {
        picker_open.set(false);
        let categories = state.poi_categories.get_untracked();
        run_poi_search(state, PoiSearch { scope, categories });
    };
    let search_pois_along_route = move |_| {
        let Some(route) = state.route.get_untracked().filter(|route| route.points.len() >= 2) else {
            state.poi_error.set(Some("Plan a route first to search along it.".to_owned()));
            return;
        };
        start_search(PoiSearchScope::Corridor {
            route,
            radius_m: state.poi_corridor_m.get_untracked(),
        });
    };

    let search_pois_in_area = move |_| {
        let Some(bounds) = map_bridge::get_map_bounds().filter(|b| b.is_valid()) else {
            state.poi_error.set(Some("Map viewport is not ready yet.".to_owned()));
            return;
        };
        if bounds.area_deg_sq() > MAX_VIEWPORT_BBOX_DEG_SQ {
            state.poi_status.set(None);
            state.poi_search.set(None);
            state.poi_error.set(Some("Zoom in to search a smaller map area.".to_owned()));
            return;
        }
        start_search(PoiSearchScope::Viewport {
            bounds,
            route: state.route.get_untracked(),
        });
    };

    let load_weather = move |_| {
        let dep = state.departure_utc_secs.get_untracked();
        let Some(route) = state.route.get_untracked() else {
            state
                .weather_error
                .set(Some("Plan a route first to check weather & wind.".to_owned()));
            return;
        };
        let samples = build_weather_samples(&route, dep, 6);
        let seq = state.weather_seq.get_untracked() + 1;
        state.weather_seq.set(seq);
        state.weather_loading.set(true);
        state.weather_error.set(None);

        spawn_local(async move {
            let res = fetch_route_weather(&samples).await;
            if state.weather_seq.get_untracked() != seq {
                return;
            }
            state.weather_loading.set(false);
            match res {
                Ok(report) => {
                    state.weather_route.set(Some(route));
                    state.weather_report.set(Some(report));
                }
                Err(e) => state.weather_error.set(Some(e)),
            }
        });
    };

    view! {
        <div class="tab-section explore-tab">
            <div class="explore-switch" role="group" aria-label="Explore">
                {[
                    (ExploreSection::Places, "Places"),
                    (ExploreSection::Weather, "Weather"),
                    (ExploreSection::Squadrats, "Squadrats"),
                ].into_iter().map(|(section, label)| view! {
                    <button aria-pressed=move || (state.explore_section.get() == section).to_string()
                        on:click=move |_| {
                            picker_open.set(false);
                            state.explore_section.set(section);
                        }
                    >
                        {match section {
                            ExploreSection::Places => IconMapPin().into_any(),
                            ExploreSection::Weather => IconSun().into_any(),
                            ExploreSection::Squadrats => IconGrid().into_any(),
                        }}
                        {label}
                    </button>
                }).collect_view()}
            </div>
            {move || (state.explore_section.get() == ExploreSection::Squadrats)
                .then(|| view! { <SquadratsPanel state=state /> })}
            // 1. OpenStreetMap POIs
            // ----------------------------------------------------------------
            <div class="subcard explore-card" hidden=move || state.explore_section.get() != ExploreSection::Places>
                <div class="subcard-header">
                    <span class="subcard-title">"Find a stop"</span>
                    {move || (!state.pois.read().is_empty()
                        || state.poi_error.read().is_some()
                        || state.poi_status.read().is_some()
                        || poi_outdated.get()).then(|| view! {
                        <button
                            class="btn-compact"
                            on:click=move |_| state.clear_pois()
                        >"Clear"</button>
                    })}
                </div>

                <div class="stop-picker" on:keydown=move |ev| {
                    if ev.key() == "Escape" && picker_open.get_untracked() {
                        ev.prevent_default();
                        picker_open.set(false);
                        if let Some(button) = picker_button.get_untracked() {
                            let _ = button.focus();
                        }
                    }
                }>
                    <button class="stop-toggle" node_ref=picker_button
                        aria-expanded=move || picker_open.get().to_string()
                        aria-controls="stop-types"
                        title=move || {
                            state.poi_categories.read().iter()
                                .map(|cat| cat.label()).collect::<Vec<_>>().join(", ")
                        }
                        on:click=move |_| picker_open.update(|open| *open = !*open)
                    >
                        <span class="stop-preview">
                            {move || {
                                let selected = state.poi_categories.read();
                                PoiCategory::ALL.into_iter()
                                    .filter(|cat| selected.contains(cat))
                                    .map(|cat| view! { <StopIcon category=cat /> })
                                    .collect_view()
                            }}
                        </span>
                        {move || match state.poi_categories.read().as_slice() {
                            [] => "Choose stop types".to_owned(),
                            [cat] => cat.label().to_owned(),
                            cats => format!("{} stop types", cats.len()),
                        }}
                        <IconChevronDown />
                    </button>
                    <div id="stop-types" role="group" aria-label="Stop types" hidden=move || !picker_open.get()>
                        {PoiCategory::ALL.into_iter().map(|cat| view! {
                            <label class="stop-option">
                                <StopIcon category=cat />
                                {cat.label()}
                                <span class="stop-count">{move || counts.read().get(&cat).copied()}</span>
                                <input type="checkbox"
                                    disabled=move || state.poi_loading.get()
                                    prop:checked=move || state.poi_categories.read().contains(&cat)
                                    on:change=move |_| state.toggle_poi_category(cat)
                                />
                            </label>
                        }).collect_view()}
                    </div>
                </div>

                <fieldset class="explore-radius" disabled=move || state.poi_loading.get() hidden=move || state.route.read().is_none()>
                    <legend>"Distance from route"</legend>
                    <div class="explore-radius-options">
                        {[(100, "100 m"), (250, "250 m"), (500, "500 m"), (1000, "1 km"), (2000, "2 km")]
                            .into_iter().map(|(radius, label)| view! {
                                <label>
                                    <input
                                        type="radio"
                                        name="poi-corridor-radius"
                                        value=radius.to_string()
                                        prop:checked=move || state.poi_corridor_m.get() == radius
                                        on:change=move |_| state.poi_corridor_m.set(radius)
                                    />
                                    {label}
                                </label>
                            }).collect_view()}
                    </div>
                </fieldset>

                <div class="explore-action-row">
                    <button
                        class="primary explore-btn"
                        hidden=move || state.route.read().is_none()
                        disabled=move || no_categories() || state.poi_loading.get() || state.loading.get()
                        title="Find selected POIs along the computed route corridor"
                        on:click=search_pois_along_route
                    >"Along route"</button>
                    <button
                        class="explore-btn"
                        class:primary=move || state.route.read().is_none()
                        disabled=move || no_categories() || state.poi_loading.get()
                        title="Search selected POIs in the current map viewport"
                        on:click=search_pois_in_area
                    >{move || if state.route.read().is_some() { "This area" } else { "Search this area" }}</button>
                </div>

                {move || state.poi_error.get().map(|err| view! {
                    <div class="explore-notice explore-notice-err">
                        <span>{err}</span>
                        {state.poi_search.get().map(|search| view! {
                            <button class="btn-compact" disabled=move || state.loading.get()
                                on:click=move |_| repeat_poi_search(state, search.clone())
                            >"Try again"</button>
                        })}
                    </div>
                })}
                {move || (poi_outdated.get() && !state.poi_loading.get() && state.poi_error.read().is_none()).then(|| view! {
                    <div class="explore-notice" role="status">
                        <span>"Route changed. Search again to find places on new sections."</span>
                        <button class="btn-compact" disabled=move || state.loading.get()
                            on:click=move |_| {
                                if let Some(search) = untrack(|| state.outdated_poi_search()) {
                                    repeat_poi_search(state, search);
                                }
                            }
                        >"Search again"</button>
                    </div>
                })}
                {move || state.poi_status.get().map(|msg| view! {
                    <div class="explore-notice" role="status">{msg}</div>
                })}

                // Pinned POIs for GPX / GeoJSON / KML export
                {move || {
                    let pinned = state.pinned_pois.get();
                    (!pinned.is_empty()).then(|| view! {
                        <div class="pinned-pois-box">
                            <div class="pinned-pois-head">
                                <span class="field-title">
                                    <IconPin />
                                    {format!(" Pinned for GPX ({})", pinned.len())}
                                </span>
                                <button
                                    class="btn-compact"
                                    on:click=move |_| state.pinned_pois.set(Vec::new())
                                >"Clear pins"</button>
                            </div>
                            <div class="pinned-pois-list">
                                {pinned.into_iter().map(|pin| {
                                    let id_del = pin.id.clone();
                                    view! {
                                        <div class="pinned-poi-row">
                                            <button
                                                class="wpt-jump"
                                                title="Center map on pinned POI"
                                                on:click=move |_| {
                                                    state.reveal_map();
                                                    map_bridge::pan_to_zoom(pin.lon, pin.lat, 15);
                                                }
                                            >
                                                <StopIcon category=pin.category />
                                                <span class="pinned-poi-name">{pin.name}</span>
                                            </button>
                                            <button
                                                class="icon-del"
                                                title="Remove pinned POI"
                                                on:click=move |_| state.unpin_poi(&id_del)
                                            >"×"</button>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        </div>
                    })
                }}

                // Discovered POI results (paginated with fine-grained pin reactivity)
                {move || has_pois.get().then(|| view! {
                    <div class="poi-results-list" role="list" aria-label="Discovered POIs">
                        <For
                            each=move || visible_poi_slice.get()
                            // Rows capture these fields when mounted. A fresh search can
                            // return the same OSM ID with different details or distances.
                            key=|poi| (
                                poi.id.clone(),
                                poi.category,
                                poi.name.clone(),
                                poi.lon.to_bits(),
                                poi.lat.to_bits(),
                                poi.detail.clone(),
                                poi.opening_hours.clone(),
                            )
                            children=move |poi| {
                                let poi_id_check = poi.id.clone();
                                let poi_id_pin = poi.id.clone();
                                let poi_name = poi.name.clone();
                                let stop_name = poi.name.clone();
                                let is_pinned = Memo::new(move |_| {
                                    pinned_ids.with(|set| set.contains(&poi_id_check))
                                });
                                let lon = poi.lon;
                                let lat = poi.lat;
                                let poi_id = poi.id.clone();
                                let distances = Memo::new(move |_| {
                                    poi_distances.with(|all| all.get(&poi_id).copied().unwrap_or_default())
                                });
                                let sub_line = [poi.detail.as_deref(), poi.opening_hours.as_deref()]
                                    .into_iter()
                                    .flatten()
                                    .collect::<Vec<_>>()
                                    .join(" · ");
                                view! {
                                    <div class="poi-item" role="listitem">
                                        <button
                                            class="poi-item-main"
                                            on:click=move |_| {
                                                state.reveal_map();
                                                map_bridge::pan_to_zoom(lon, lat, 15);
                                            }
                                        >
                                            <StopIcon category=poi.category />
                                            <span class="poi-item-body">
                                                <span class="poi-item-title-row">
                                                    <span class="poi-item-name">{poi_name}</span>
                                                    {move || distances.get().0.map(|d| view! {
                                                        <span class="poi-item-km">{format!("km {:.1}", d / 1000.0)}</span>
                                                    })}
                                                </span>
                                                {(!sub_line.is_empty()).then(|| view! {
                                                    <span class="poi-item-sub">{sub_line}</span>
                                                })}
                                                {move || distances.get().1.map(|d| view! {
                                                    <span class="poi-item-detour">
                                                        {format!("Off route ±{}", format_distance(d.round() as i32))}
                                                    </span>
                                                })}
                                            </span>
                                        </button>
                                        <div class="poi-item-actions">
                                            <button
                                                class="btn-compact"
                                                title="Insert this POI as a via-point along the route"
                                                on:click=move |_| {
                                                    state.name_stop(lon, lat, stop_name.clone());
                                                    state.insert_via_point_smart(lon, lat);
                                                }
                                            >"+ Via"</button>
                                            <button
                                                class="btn-compact"
                                                class:poi-pinned-btn=move || is_pinned.get()
                                                title="Include this POI as a waypoint in GPX/GeoJSON/KML exports"
                                                on:click=move |_| state.toggle_pin_poi_by_id(&poi_id_pin)
                                            >{move || if is_pinned.get() { "Pinned" } else { "Pin" }}</button>
                                        </div>
                                    </div>
                                }
                            }
                        />
                    </div>
                    <LoadMoreBar visible_count=visible_pois total=poi_count.into() page_size=POI_PAGE_SIZE />
                })}
            </div>

            // ----------------------------------------------------------------
            // 2. Weather, Headwind/Tailwind & Offline Daylight (Open-Meteo)
            // ----------------------------------------------------------------
            <div class="subcard explore-card" hidden=move || state.explore_section.get() != ExploreSection::Weather>
                <div class="subcard-header">
                    <span class="subcard-title explore-section-head">
                        <IconWind />
                        <span>"Weather, wind & daylight"</span>
                    </span>
                    {move || (state.weather_report.read().is_some()
                        || state.weather_error.read().is_some()).then(|| view! {
                        <button
                            class="btn-compact"
                            on:click=move |_| state.clear_weather()
                        >"Clear"</button>
                    })}
                </div>

                <div class="weather-controls">
                    <label class="weather-dep-label">
                        <span class="field-title">"Departure"</span>
                        <input
                            type="datetime-local"
                            class="weather-datetime-input"
                            aria-label="Departure time"
                            prop:value=move || {
                                format_datetime_local_input(
                                    state.departure_utc_secs.get(),
                                    state.tz_offset_east_min.get(),
                                )
                            }
                            on:change=move |ev| {
                                let raw = event_target_value(&ev);
                                let tz = state.tz_offset_east_min.get_untracked();
                                state.clear_weather();
                                // Interpret the time with the offset in force on the chosen day.
                                let local = parse_datetime_local_input(&raw, tz)
                                    .map(tz_offset_east_min_at)
                                    .and_then(|tz| Some((tz, parse_datetime_local_input(&raw, tz)?)));
                                if let Some((tz, ts)) = local {
                                    state.tz_offset_east_min.set(tz);
                                    state.departure_utc_secs.set(ts);
                                } else {
                                    state.departure_utc_secs.notify();
                                }
                            }
                        />
                    </label>
                    <button
                        class="primary explore-btn"
                        disabled=move || state.weather_loading.get() || state.loading.get() || state.route.read().is_none()
                        on:click=load_weather
                    >
                        {move || if state.weather_loading.get() { "Loading…" } else { "Check forecast" }}
                    </button>
                </div>

                // Instant offline daylight / sunset check whenever a route exists
                {move || {
                    let dep = state.departure_utc_secs.get();
                    let tz = state.tz_offset_east_min.get();
                    let dl = state.route.with(|r| {
                        let route = r.as_ref()?;
                        let first = route.points.first()?;
                        let last = route.points.last()?;
                        Some(evaluate_daylight(dep, route.total_time_s, first, last))
                    })?;
                    let start_str = format_hhmm_local(dl.departure_utc_secs, tz);
                    let eta_str = format_hhmm_local(dl.eta_utc_secs, tz);
                    let sunset_str = dl.sunset_utc_secs.map(|s| format_hhmm_local(s, tz));
                    let sunrise_str = dl.sunrise_utc_secs.map(|s| format_hhmm_local(s, tz));
                    let warn = dl.polar_night || dl.starts_before_sunrise || dl.finishes_after_sunset
                        || dl.sunset_margin_min.is_some_and(|m| m < 45);
                    let badge = if dl.polar_night {
                        "Polar night — lights required".to_owned()
                    } else if dl.polar_day {
                        "Midnight sun — full daylight".to_owned()
                    } else if dl.starts_before_sunrise && dl.finishes_after_sunset {
                        "Starts before sunrise and ends after sunset — bring lights".to_owned()
                    } else if dl.starts_before_sunrise {
                        "Starts before sunrise — bring lights".to_owned()
                    } else if let Some(margin) = dl.sunset_margin_min {
                        if margin < 0 {
                            format!("{} min after sunset — bring lights", margin.abs())
                        } else if margin < 45 {
                            format!("Only {margin} min before sunset")
                        } else {
                            let h = margin / 60;
                            let m = margin % 60;
                            if h > 0 {
                                format!("{h}h {m:02}m daylight buffer")
                            } else {
                                format!("{m}m daylight buffer")
                            }
                        }
                    } else {
                        String::new()
                    };

                    Some(view! {
                        <div class="daylight-card" class:daylight-warn=warn>
                            <div class="daylight-row">
                                <span class="daylight-title"><IconSun />{format!(" {start_str} → ETA {eta_str}")}</span>
                                {sunset_str.map(|ss| view! {
                                    <span class="daylight-sun">
                                        {match sunrise_str {
                                            Some(sr) => format!("☀ {sr} – {ss}"),
                                            None => format!("Sunset {ss}"),
                                        }}
                                    </span>
                                })}
                            </div>
                            {(!badge.is_empty()).then(|| view! {
                                <div class="daylight-badge">{badge}</div>
                            })}
                        </div>
                    })
                }}

                {move || state.weather_error.get().map(|err| view! {
                    <div class="explore-notice explore-notice-err">{err}</div>
                })}

                {move || (state.weather_report.read().is_some() && !weather_current.get()).then(|| view! {
                    <div class="explore-notice" role="status">
                        <span>"Route changed. This forecast is for the previous route."</span>
                        <button class="btn-compact"
                            disabled=move || state.weather_loading.get() || state.loading.get() || state.route.read().is_none()
                            on:click=load_weather
                        >"Refresh"</button>
                    </div>
                })}

                // Open-Meteo Forecast Summary & Checkpoints
                {move || {
                    // Green and red wind only while it is true for the route on the map.
                    let current = weather_current.get();
                    let wind_color = |kind: WindKind| {
                        if current { format!("--tint:{};", kind.color()) } else { String::new() }
                    };
                    let tz = state.tz_offset_east_min.get();
                    state.weather_report.with(|report_opt| {
                        let report = report_opt.as_ref()?;
                        let wind_kind = report.overall_wind_kind();
                        let wind_summary = if report.avg_wind_speed_kmh < 5.0 {
                            format!("Calm ({:.0} km/h)", report.avg_wind_speed_kmh)
                        } else if report.avg_tailwind_kmh >= 3.0 {
                            format!("Tailwind +{:.0} km/h", report.avg_tailwind_kmh)
                        } else if report.avg_tailwind_kmh <= -3.0 {
                            format!("Headwind {:.0} km/h", report.avg_tailwind_kmh.abs())
                        } else {
                            format!("Crosswind {:.0} km/h", report.avg_wind_speed_kmh)
                        };
                        let wind_style = wind_color(wind_kind);
                        let temp_str = format!("{:.0}° – {:.0}°C", report.min_temp_c, report.max_temp_c);
                        let rain_str = format!("{}%", report.max_precip_prob_pct);
                        let checkpoints_view = report.checkpoints.iter().map(|cp| {
                            let eta = format_hhmm_local(cp.eta_utc_secs, tz);
                            let cond = wmo_weather_label(cp.weather_code);
                            let wcol = wind_color(cp.wind_effect.kind);
                            let lat = cp.lat;
                            let lon = cp.lon;
                            let km_str = format!("km {:.0}", cp.dist_m / 1000.0);
                            let cond_str = format!("{:.0}°C · {cond}", cp.temp_c);
                            let cp_rain = format!("{}%", cp.precip_prob_pct);
                            let cp_wind = format!("{} {:.0}", cp.wind_effect.kind.label(), cp.wind_speed_kmh);
                            view! {
                                <button
                                    class="weather-cp-row"
                                    on:click=move |_| {
                                        state.reveal_map();
                                        map_bridge::pan_to(lon, lat);
                                    }
                                >
                                    <span class="weather-cp-km">{km_str}</span>
                                    <span class="weather-cp-eta">{eta}</span>
                                    <span class="weather-cp-cond">{cond_str}</span>
                                    <span class="weather-cp-rain">{cp_rain}</span>
                                    <span class="weather-cp-wind tint" style=wcol>
                                        {cp_wind}
                                    </span>
                                </button>
                            }
                        }).collect_view();

                        Some(view! {
                            <div class="weather-report-wrap">
                                <div class="weather-summary-grid">
                                    <div class="stat-box">
                                        <div class="label">"Temperature"</div>
                                        <div class="val">{temp_str}</div>
                                    </div>
                                    <div class="stat-box">
                                        <div class="label">"Max rain"</div>
                                        <div class="val">{rain_str}</div>
                                    </div>
                                    <div class="stat-box weather-wind-box">
                                        <div class="label">"Avg wind effect"</div>
                                        <div class="val tint" style=wind_style>{wind_summary}</div>
                                    </div>
                                </div>
                                <div class="weather-checkpoints">
                                    {checkpoints_view}
                                </div>
                                <p class="explore-attrib">
                                    "Forecast via "
                                    <a href="https://open-meteo.com/" target="_blank" rel="noopener noreferrer">"Open-Meteo"</a>
                                    " (CC BY 4.0)."
                                </p>
                            </div>
                        })
                    })
                }}

                {move || state.route.read().is_none().then(|| view! {
                    <p class="hint-sub">"Plan a route to see sunset margins, rain risk, and headwind/tailwind along your ride."</p>
                })}
            </div>
        </div>
    }
}
