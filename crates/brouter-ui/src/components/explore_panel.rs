//! Explore & Data Enrichment sidebar panel + Photo Lightbox modal:
//! - OpenStreetMap POIs via Overpass API (corridor & viewport search, via-point insert, GPX pinning)
//! - Route weather & headwind/tailwind forecast via Open-Meteo + offline solar daylight warnings
//! - Geotagged scenic & street-level photos via Wikimedia Commons & Panoramax

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::components::icons::{
    IconCamera, IconClose, IconCompass, IconMapPin, IconPin, IconSun, IconWind,
};
use crate::components::sidebar::format_distance;
use crate::enrichment::{
    PoiCategory, build_overpass_bbox_query, build_overpass_corridor_query, count_pois_by_category,
    evaluate_daylight, fetch_overpass_pois, fetch_panoramax_photos, fetch_route_weather,
    fetch_wikimedia_photos, format_datetime_local_input, format_hhmm_local,
    in_europe_mirror_region, parse_datetime_local_input, sample_route_coords, wmo_weather_label,
};
use crate::map_bridge;
use crate::state::{DrawMode, ExploreSection, UiState};

const MAX_VIEWPORT_BBOX_DEG_SQ: f64 = 0.45;

/// Fetches Panoramax street-level photos around a single clicked map point and opens the first match.
pub fn inspect_street_photo_at(state: UiState, lon: f64, lat: f64) {
    let seq = state.photo_seq.get_untracked() + 1;
    state.photo_seq.set(seq);
    state.photo_loading.set(true);
    state.photo_error.set(None);
    let route_pts = state.route.get_untracked().map(|r| r.points);

    spawn_local(async move {
        let res = fetch_panoramax_photos(&[(lat, lon)], 0.0025, 10, route_pts.as_deref()).await;
        if state.photo_seq.get_untracked() != seq {
            return;
        }
        state.photo_loading.set(false);
        match res {
            Ok(items) if items.is_empty() => {
                state.photo_error.set(Some(
                    "No Panoramax street-level photos found within ~250 m of this spot.".to_owned(),
                ));
            }
            Ok(items) => {
                let first_id = items.first().map(|p| p.id.clone());
                state.replace_photos(items);
                if state.draw_mode.get_untracked() == DrawMode::StreetPhoto {
                    state.selected_photo_id.set(first_id);
                }
            }
            Err(e) => {
                state.photo_error.set(Some(e));
            }
        }
    });
}

#[component]
pub fn ExplorePanel(state: UiState, photos_only: bool) -> impl IntoView {
    let search_pois_along_route = move |_| {
        let cats = state.poi_categories.get_untracked();
        if cats.is_empty() {
            state
                .poi_error
                .set(Some("Select at least one POI category first.".to_owned()));
            return;
        }
        let Some(route) = state.route.get_untracked() else {
            state
                .poi_error
                .set(Some("Plan a route first to search POIs along it.".to_owned()));
            return;
        };
        let radius = state.poi_corridor_m.get_untracked();
        let Some(query) = build_overpass_corridor_query(&cats, &route.points, radius) else {
            state
                .poi_error
                .set(Some("Route is too short to build a POI corridor query.".to_owned()));
            return;
        };
        let seq = state.poi_seq.get_untracked() + 1;
        state.poi_seq.set(seq);
        state.poi_loading.set(true);
        state.poi_error.set(None);
        state.poi_status.set(None);

        spawn_local(async move {
            let regional = route.points.iter().all(|p| in_europe_mirror_region(p.lat, p.lon));
            let res = fetch_overpass_pois(&query, &cats, Some(&route.points), regional).await;
            if state.poi_seq.get_untracked() != seq {
                return;
            }
            state.poi_loading.set(false);
            match res {
                Ok(found) => {
                    let count = found.len();
                    state.pois.set(found);
                    state.poi_status.set(Some(if count == 0 {
                        format!("No matching OSM POIs found within {radius} m of this route.")
                    } else {
                        format!("Found {count} OSM POIs within {radius} m of route.")
                    }));
                }
                Err(e) => {
                    state.poi_error.set(Some(e));
                }
            }
        });
    };

    let search_pois_in_area = move |_| {
        let cats = state.poi_categories.get_untracked();
        if cats.is_empty() {
            state
                .poi_error
                .set(Some("Select at least one POI category first.".to_owned()));
            return;
        }
        let Some(bounds) = map_bridge::get_map_bounds() else {
            state
                .poi_error
                .set(Some("Map viewport is not ready yet.".to_owned()));
            return;
        };
        if bounds.area_deg_sq() > MAX_VIEWPORT_BBOX_DEG_SQ {
            state.poi_error.set(Some(
                "Zoom in closer (around zoom 12+) before searching the visible map area."
                    .to_owned(),
            ));
            return;
        }
        let Some(query) = build_overpass_bbox_query(&cats, bounds) else {
            state
                .poi_error
                .set(Some("Invalid map viewport bounds.".to_owned()));
            return;
        };
        let route_pts = state.route.get_untracked().map(|r| r.points);
        let seq = state.poi_seq.get_untracked() + 1;
        state.poi_seq.set(seq);
        state.poi_loading.set(true);
        state.poi_error.set(None);
        state.poi_status.set(None);

        spawn_local(async move {
            let regional = in_europe_mirror_region(bounds.south, bounds.west)
                && in_europe_mirror_region(bounds.north, bounds.east);
            let res = fetch_overpass_pois(&query, &cats, route_pts.as_deref(), regional).await;
            if state.poi_seq.get_untracked() != seq {
                return;
            }
            state.poi_loading.set(false);
            match res {
                Ok(found) => {
                    let count = found.len();
                    state.pois.set(found);
                    state.poi_status.set(Some(if count == 0 {
                        "No matching OSM POIs found in this map view.".to_owned()
                    } else {
                        format!("Found {count} OSM POIs in current map area.")
                    }));
                }
                Err(e) => {
                    state.poi_error.set(Some(e));
                }
            }
        });
    };

    let load_weather = move |_| {
        let Some(route) = state.route.get_untracked() else {
            state
                .weather_error
                .set(Some("Plan a route first to check weather & wind.".to_owned()));
            return;
        };
        let dep = state.departure_utc_secs.get_untracked();
        let seq = state.weather_seq.get_untracked() + 1;
        state.weather_seq.set(seq);
        state.weather_loading.set(true);
        state.weather_error.set(None);

        spawn_local(async move {
            let res = fetch_route_weather(&route, dep).await;
            if state.weather_seq.get_untracked() != seq {
                return;
            }
            state.weather_loading.set(false);
            match res {
                Ok(report) => {
                    state.weather_report.set(Some(report));
                }
                Err(e) => {
                    state.weather_error.set(Some(e));
                }
            }
        });
    };

    let load_wikimedia = move |_| {
        let route = state.route.get_untracked();
        let anchors: Vec<(f64, f64)> = if let Some(ref r) = route {
            sample_route_coords(&r.points, 4)
        } else if let Some(b) = map_bridge::get_map_bounds() {
            let (lon, lat) = b.center();
            vec![(lat, lon)]
        } else if let Some((_, lat, lon)) = state.map_view.get_untracked() {
            vec![(lat, lon)]
        } else {
            Vec::new()
        };
        if anchors.is_empty() {
            state
                .photo_error
                .set(Some("Move the map or plan a route first.".to_owned()));
            return;
        }
        let seq = state.photo_seq.get_untracked() + 1;
        state.photo_seq.set(seq);
        state.photo_loading.set(true);
        state.photo_error.set(None);
        let route_pts = route.map(|r| r.points);

        spawn_local(async move {
            let res = fetch_wikimedia_photos(&anchors, 2_500, route_pts.as_deref()).await;
            if state.photo_seq.get_untracked() != seq {
                return;
            }
            state.photo_loading.set(false);
            match res {
                Ok(items) if items.is_empty() => {
                    state.replace_photos(Vec::new());
                    state
                        .photo_error
                        .set(Some("No geotagged Wikimedia Commons photos found nearby.".to_owned()));
                }
                Ok(items) => {
                    state.replace_photos(items);
                }
                Err(e) => {
                    state.photo_error.set(Some(e));
                }
            }
        });
    };

    let load_panoramax = move |_| {
        let route = state.route.get_untracked();
        let (anchors, half_deg): (Vec<(f64, f64)>, f64) = if let Some(ref r) = route {
            (sample_route_coords(&r.points, 4), 0.008)
        } else if let Some(b) = map_bridge::get_map_bounds() {
            let (lon, lat) = b.center();
            (vec![(lat, lon)], 0.012)
        } else if let Some((_, lat, lon)) = state.map_view.get_untracked() {
            (vec![(lat, lon)], 0.012)
        } else {
            (Vec::new(), 0.01)
        };
        if anchors.is_empty() {
            state
                .photo_error
                .set(Some("Move the map or plan a route first.".to_owned()));
            return;
        }
        let seq = state.photo_seq.get_untracked() + 1;
        state.photo_seq.set(seq);
        state.photo_loading.set(true);
        state.photo_error.set(None);
        let route_pts = route.map(|r| r.points);

        spawn_local(async move {
            let res = fetch_panoramax_photos(&anchors, half_deg, 8, route_pts.as_deref()).await;
            if state.photo_seq.get_untracked() != seq {
                return;
            }
            state.photo_loading.set(false);
            match res {
                Ok(items) if items.is_empty() => {
                    state.replace_photos(Vec::new());
                    state.photo_error.set(Some(
                        "No Panoramax street-level imagery found here yet. Try Wikimedia scenic photos."
                            .to_owned(),
                    ));
                }
                Ok(items) => {
                    state.replace_photos(items);
                }
                Err(e) => {
                    state.photo_error.set(Some(e));
                }
            }
        });
    };

    view! {
        <div class="tab-section explore-tab">
            <div hidden=photos_only class="explore-switch" role="group" aria-label="Explore">
                {[
                    (ExploreSection::Places, "Places"),
                    (ExploreSection::Weather, "Weather"),
                ].into_iter().map(|(section, label)| view! {
                    <button aria-pressed=move || (state.explore_section.get() == section).to_string()
                        on:click=move |_| state.explore_section.set(section)
                    >{label}</button>
                }).collect_view()}
            </div>
            // ----------------------------------------------------------------
            // 1. OpenStreetMap POIs (Overpass API)
            // ----------------------------------------------------------------
            <div class="subcard explore-card" hidden=move || photos_only || state.explore_section.get() != ExploreSection::Places>
                <div class="subcard-header">
                    <span class="subcard-title explore-section-head">
                        <IconMapPin />
                        <span>"Find a stop"</span>
                        <span class="hint-sub">"OpenStreetMap"</span>
                    </span>
                    {move || (!state.pois.read().is_empty()).then(|| view! {
                        <button
                            class="btn-compact"
                            on:click=move |_| state.clear_pois()
                        >"Clear"</button>
                    })}
                </div>

                <div class="poi-chip-grid" role="group" aria-label="POI categories">
                    {PoiCategory::ALL.into_iter().map(|cat| {
                        let dot_style = format!("background:{};", cat.color());
                        view! {
                            <button
                                class="poi-chip"
                                class:active=move || state.poi_categories.get().contains(&cat)
                                aria-pressed=move || state.poi_categories.get().contains(&cat).to_string()
                                on:click=move |_| state.toggle_poi_category(cat)
                            >
                                <span class="poi-chip-dot" style=dot_style></span>
                                <span>{cat.label()}</span>
                                {move || {
                                    let counts = count_pois_by_category(&state.pois.get());
                                    counts.get(&cat).copied().filter(|&n| n > 0).map(|n| view! {
                                        <span class="poi-chip-count">{n}</span>
                                    })
                                }}
                            </button>
                        }
                    }).collect_view()}
                </div>

                <fieldset class="explore-radius" hidden=move || state.route.read().is_none()>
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
                        disabled=move || state.poi_loading.get() || state.loading.get() || state.route.read().is_none()
                        title="Find selected POIs along the computed route corridor"
                        on:click=search_pois_along_route
                    >
                        {move || if state.poi_loading.get() { "Searching…" } else { "Along route" }}
                    </button>
                    <button
                        class="explore-btn"
                        disabled=move || state.poi_loading.get()
                        title="Search selected POIs in the current map viewport"
                        on:click=search_pois_in_area
                    >"This area"</button>
                </div>

                {move || state.poi_error.get().map(|err| view! {
                    <div class="explore-notice explore-notice-err">{err}</div>
                })}
                {move || state.poi_status.get().map(|msg| view! {
                    <div class="explore-notice">{msg}</div>
                })}

                // Pinned POIs for GPX / GeoJSON / KML export
                {move || {
                    let pinned = state.pinned_pois.get();
                    (!pinned.is_empty()).then(|| view! {
                        <div class="pinned-pois-box" hidden=move || state.riding()>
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
                                    let dot_style = format!("background:{};", pin.category.color());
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
                                                <span class="poi-chip-dot" style=dot_style></span>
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

                // Discovered POI results
                {move || {
                    let pois = state.pois.get();
                    let pinned = state.pinned_pois.get();
                    (!pois.is_empty()).then(|| view! {
                        <div class="poi-results-list" role="list" aria-label="Discovered POIs">
                            {pois.into_iter().map(|poi| {
                                let is_pinned = pinned.iter().any(|p| p.id == poi.id);
                                let poi_id_pin = poi.id.clone();
                                let dot_style = format!("background:{};", poi.category.color());
                                let lon = poi.lon;
                                let lat = poi.lat;
                                let km_tag = poi.route_dist_m.map(|d| format!("km {:.1}", d / 1000.0));
                                let detour_tag = poi.off_route_m.map(|d| format!("±{}", format_distance(d.round() as i32)));
                                let sub_line = [poi.detail.clone(), poi.opening_hours.clone()]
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
                                            <span class="poi-badge" style=dot_style>{poi.category.badge_char()}</span>
                                            <span class="poi-item-body">
                                                <span class="poi-item-title-row">
                                                    <span class="poi-item-name">{poi.name}</span>
                                                    {km_tag.map(|k| view! {
                                                        <span class="poi-item-km">{k}</span>
                                                    })}
                                                </span>
                                                {(!sub_line.is_empty()).then(|| view! {
                                                    <span class="poi-item-sub">{sub_line}</span>
                                                })}
                                                {detour_tag.map(|dt| view! {
                                                    <span class="poi-item-detour">{format!("Off route {dt}")}</span>
                                                })}
                                            </span>
                                        </button>
                                        <div class="poi-item-actions" hidden=move || state.riding()>
                                            <button
                                                class="btn-compact"
                                                title="Insert this POI as a via-point along the route"
                                                on:click=move |_| state.insert_via_point_smart(lon, lat)
                                            >"+ Via"</button>
                                            <button
                                                class="btn-compact"
                                                class:poi-pinned-btn=is_pinned
                                                title="Include this POI as a waypoint in GPX/GeoJSON/KML exports"
                                                on:click=move |_| state.toggle_pin_poi_by_id(&poi_id_pin)
                                            >{if is_pinned { "Pinned" } else { "Pin" }}</button>
                                        </div>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    })
                }}
            </div>

            // ----------------------------------------------------------------
            // 2. Weather, Headwind/Tailwind & Offline Daylight (Open-Meteo)
            // ----------------------------------------------------------------
            <div class="subcard explore-card" hidden=move || photos_only || state.explore_section.get() != ExploreSection::Weather>
                <div class="subcard-header">
                    <span class="subcard-title explore-section-head">
                        <IconWind />
                        <span>"Weather, wind & daylight"</span>
                    </span>
                    {move || state.weather_report.read().is_some().then(|| view! {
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
                                if let Some(ts) = parse_datetime_local_input(&raw, tz) {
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
                    let route = state.route.get()?;
                    let last = route.points.last()?;
                    let dep = state.departure_utc_secs.get();
                    let tz = state.tz_offset_east_min.get();
                    let dl = evaluate_daylight(dep, route.total_time_s, route.points.first()?, last);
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

                // Open-Meteo Forecast Summary & Checkpoints
                {move || {
                    let report = state.weather_report.get()?;
                    let tz = state.tz_offset_east_min.get();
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
                    let wind_style = format!("color:{};", wind_kind.color());

                    Some(view! {
                        <div class="weather-report-wrap">
                            <div class="weather-summary-grid">
                                <div class="stat-box">
                                    <div class="label">"Temperature"</div>
                                    <div class="val">{format!("{:.0}° – {:.0}°C", report.min_temp_c, report.max_temp_c)}</div>
                                </div>
                                <div class="stat-box">
                                    <div class="label">"Max rain"</div>
                                    <div class="val">{format!("{}%", report.max_precip_prob_pct)}</div>
                                </div>
                                <div class="stat-box weather-wind-box">
                                    <div class="label">"Avg wind effect"</div>
                                    <div class="val" style=wind_style>{wind_summary}</div>
                                </div>
                            </div>
                            <div class="weather-checkpoints">
                                {report.checkpoints.into_iter().map(|cp| {
                                    let eta = format_hhmm_local(cp.eta_utc_secs, tz);
                                    let cond = wmo_weather_label(cp.weather_code);
                                    let wcol = format!("color:{};", cp.wind_effect.kind.color());
                                    let lat = cp.lat;
                                    let lon = cp.lon;
                                    view! {
                                        <button
                                            class="weather-cp-row"
                                            on:click=move |_| {
                                                state.reveal_map();
                                                map_bridge::pan_to(lon, lat);
                                            }
                                        >
                                            <span class="weather-cp-km">{format!("km {:.0}", cp.dist_m / 1000.0)}</span>
                                            <span class="weather-cp-eta">{eta}</span>
                                            <span class="weather-cp-cond">{format!("{:.0}°C · {cond}", cp.temp_c)}</span>
                                            <span class="weather-cp-rain">{format!("{}%", cp.precip_prob_pct)}</span>
                                            <span class="weather-cp-wind" style=wcol>
                                                {format!("{} {:.0}", cp.wind_effect.kind.label(), cp.wind_speed_kmh)}
                                            </span>
                                        </button>
                                    }
                                }).collect_view()}
                            </div>
                            <p class="explore-attrib">
                                "Forecast via "
                                <a href="https://open-meteo.com/" target="_blank" rel="noopener noreferrer">"Open-Meteo"</a>
                                " (CC BY 4.0)."
                            </p>
                        </div>
                    })
                }}

                {move || state.route.read().is_none().then(|| view! {
                    <p class="hint-sub">"Plan a route to see sunset margins, rain risk, and headwind/tailwind along your ride."</p>
                })}
            </div>

            // ----------------------------------------------------------------
            // 3. Geotagged Photos & Street Previews (Wikimedia + Panoramax)
            // ----------------------------------------------------------------
            <div class="subcard explore-card" hidden=!photos_only>
                <div class="subcard-header">
                    <span class="subcard-title explore-section-head">
                        <IconCamera />
                        <span>"Photos & street preview"</span>
                    </span>
                    {move || (!state.photos.read().is_empty()).then(|| view! {
                        <button
                            class="btn-compact"
                            on:click=move |_| state.clear_photos()
                        >"Clear"</button>
                    })}
                </div>
                <p class="hint-sub">
                    "Check road surfaces or browse nearby landmarks."
                </p>

                <div class="explore-action-row photo-action-row">
                    <button
                        class="explore-btn"
                        disabled=move || state.photo_loading.get()
                        on:click=load_panoramax
                    >
                        {move || if state.photo_loading.get() { "Loading…" } else { "Panoramax" }}
                    </button>
                    <button
                        class="explore-btn"
                        disabled=move || state.photo_loading.get()
                        on:click=load_wikimedia
                    >"Wikimedia"</button>
                    <button
                        class="explore-btn"
                        disabled=move || state.draw_mode.get() == DrawMode::Ride
                        class:primary=move || state.draw_mode.get() == DrawMode::StreetPhoto
                        title="Click any spot on the map to inspect the nearest Panoramax street-level photo"
                        on:click=move |_| {
                            let next = if state.draw_mode.get_untracked() == DrawMode::StreetPhoto {
                                DrawMode::Waypoint
                            } else {
                                DrawMode::StreetPhoto
                            };
                            state.roundtrip_open.set(false);
                            state.draw_mode.set(next);
                            if next == DrawMode::StreetPhoto {
                                state.reveal_map();
                            }
                        }
                    >
                        <IconCompass />
                        <span>{move || if state.draw_mode.get() == DrawMode::StreetPhoto { "Picking…" } else { "Pick on map" }}</span>
                    </button>
                </div>

                {move || state.photo_error.get().map(|err| view! {
                    <div class="explore-notice explore-notice-err">{err}</div>
                })}

                {move || {
                    let photos = state.photos.get();
                    (!photos.is_empty()).then(|| view! {
                        <div class="photo-grid">
                            {photos.into_iter().map(|ph| {
                                let id_click = ph.id.clone();
                                let lat = ph.lat;
                                let lon = ph.lon;
                                let badge_style = format!("background:{};", ph.source.color());
                                let km_tag = ph.route_dist_m.map(|d| format!("km {:.1}", d / 1000.0));
                                view! {
                                    <button
                                        class="photo-card"
                                        on:click=move |_| {
                                            state.selected_photo_id.set(Some(id_click.clone()));
                                            map_bridge::pan_to(lon, lat);
                                        }
                                    >
                                        <div class="photo-card-thumb-wrap">
                                            <img src=ph.thumb_url alt=ph.title.clone() loading="lazy" />
                                            <span class="photo-card-badge" style=badge_style>{ph.source.label()}</span>
                                            {km_tag.map(|k| view! {
                                                <span class="photo-card-km">{k}</span>
                                            })}
                                        </div>
                                        <span class="photo-card-title">{ph.title}</span>
                                    </button>
                                }
                            }).collect_view()}
                        </div>
                    })
                }}
            </div>
        </div>
    }
}

/// Lightbox modal for inspecting Panoramax street-level and Wikimedia Commons photos at full size.
#[component]
pub fn PhotoLightboxModal(state: UiState) -> impl IntoView {
    view! {
        {move || {
            let sel_id = state.selected_photo_id.get()?;
            let photos = state.photos.get();
            let idx = photos.iter().position(|p| p.id == sel_id)?;
            let photo = photos[idx].clone();
            let total = photos.len();
            let prev_id = if idx > 0 { Some(photos[idx - 1].id.clone()) } else { None };
            let next_id = if idx + 1 < total { Some(photos[idx + 1].id.clone()) } else { None };
            let lat = photo.lat;
            let lon = photo.lon;
            let badge_style = format!("background:{};", photo.source.color());

            Some(view! {
                <div
                    class="editor-overlay photo-lightbox-backdrop"
                    role="dialog"
                    aria-modal="true"
                    aria-label="Photo preview"
                    on:click=move |ev| {
                        if ev.target() == ev.current_target() {
                            state.selected_photo_id.set(None);
                        }
                    }
                >
                    <div class="editor-modal photo-lightbox-card">
                        <div class="card-title">
                            <div class="photo-lightbox-head-title">
                                <span class="photo-card-badge" style=badge_style>{photo.source.label()}</span>
                                <strong>{photo.title.clone()}</strong>
                            </div>
                            <button
                                class="icon-del"
                                aria-label="Close photo preview"
                                on:click=move |ev| {
                                    ev.stop_propagation();
                                    state.selected_photo_id.set(None);
                                }
                            ><IconClose /></button>
                        </div>
                        <div class="photo-lightbox-body">
                            <img src=photo.full_url alt=photo.title.clone() />
                        </div>
                        <div class="photo-lightbox-meta">
                            <span>
                                {format!(
                                    "{}/{total}{}{}",
                                    idx + 1,
                                    photo.captured_at.as_ref().map(|d| format!(" · {d}")).unwrap_or_default(),
                                    photo.attribution.as_ref().map(|a| format!(" · {a}")).unwrap_or_default(),
                                )}
                            </span>
                            <div class="btn-row">
                                {prev_id.map(|pid| view! {
                                    <button
                                        class="btn-compact"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            state.selected_photo_id.set(Some(pid.clone()));
                                        }
                                    >"← Prev"</button>
                                })}
                                {next_id.map(|nid| view! {
                                    <button
                                        class="btn-compact"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            state.selected_photo_id.set(Some(nid.clone()));
                                        }
                                    >"Next →"</button>
                                })}
                                <button
                                    class="btn-compact"
                                    on:click=move |ev| {
                                        ev.stop_propagation();
                                        state.selected_photo_id.set(None);
                                        state.reveal_map();
                                        map_bridge::pan_to_zoom(lon, lat, 16);
                                    }
                                >"Center map"</button>
                                <a
                                    class="btn-link btn-compact"
                                    href=photo.page_url
                                    target="_blank"
                                    rel="noopener noreferrer"
                                >"Open source"</a>
                            </div>
                        </div>
                    </div>
                </div>
            })
        }}
    }
}
