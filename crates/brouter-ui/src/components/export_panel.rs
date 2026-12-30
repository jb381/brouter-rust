//! Route downloads, the shareable link and manual GPX imports. Destinations receive no route
//! data in the link.

use brouter_core::format::export_filename;
use brouter_core::{OutputFormat, TurnInstructionMode};
use leptos::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::{append_pois_to_url, build_route_url, fetch_route_text, trigger_blob_download};
use crate::components::icons::{
    IconCheck, IconDownload, IconExternalLink, IconMapPin, IconShare,
};
use crate::parcours::{PinPlacement, export_course_gpx};
use crate::state::{EngineBackend, UiState};
use crate::wasm_client::WasmRouterClient;

const OTHER_FORMATS: [(&str, OutputFormat); 3] = [
    ("GeoJSON", OutputFormat::GeoJson),
    ("KML", OutputFormat::Kml),
    ("CSV", OutputFormat::Csv),
];

const IMPORTS: [(&str, &str, &str, &str); 3] = [
    (
        "garmin",
        "Garmin Connect",
        "Courses → Import · Markers on route",
        "https://connect.garmin.com/app/courses",
    ),
    (
        "komoot",
        "komoot",
        "Import to Plan a Route",
        "https://www.komoot.com/upload",
    ),
    (
        "strava",
        "Strava",
        "Upload GPX · Subscription required",
        "https://www.strava.com/maps/create",
    ),
];

fn export_url(state: UiState, format: OutputFormat, include_gpx_turns: bool) -> String {
    // A zero default also prevents profile overrides from adding GPX turn waypoints.
    let timode = match format {
        OutputFormat::GeoJson => 3,
        OutputFormat::Gpx if include_gpx_turns => 3,
        _ => 0,
    };
    let url = build_route_url(
        &state.waypoints.read(),
        &state.nogos.read(),
        &state.nogo_polygons.read(),
        &state.active_profile_name(),
        &state.param_overrides.read(),
        state.alternative_idx.get(),
        format.extension(),
        timode,
    );
    if format == OutputFormat::Csv {
        url
    } else {
        append_pois_to_url(url, &state.pinned_pois.read())
    }
}

/// The route on the map matches the stops. It does not while a newer one is being calculated.
fn route_ready(state: UiState) -> bool {
    state.route.read().is_some() && !state.loading.get()
}

fn can_include_turns(state: UiState) -> bool {
    state
        .param_overrides
        .read()
        .get("turnInstructionMode")
        .and_then(|v| v.parse().ok())
        .map_or(
            TurnInstructionMode::OsmAndStyle,
            TurnInstructionMode::from_code,
        )
        .writes_gpx_waypoints()
}

fn filename(state: UiState, format: OutputFormat, variant: Option<&str>) -> String {
    let profile = state.active_profile_name();
    export_filename(
        profile.strip_suffix(".brf").unwrap_or(&profile),
        state.route.read().as_ref().map_or(0, |r| r.distance_m),
        state.alternative_idx.get(),
        format,
        variant,
    )
}

/// Downloads a GPX that always omits turn cues, even when the standard GPX includes them.
fn download_course(state: UiState, variant: &str, placement: PinPlacement) {
    if let Some(route) = state.route.read_untracked().as_ref() {
        let title = format!(
            "brouter_{}_{}",
            untrack(|| state.active_profile_name()),
            state.alternative_idx.get_untracked(),
        );
        let gpx = export_course_gpx(
            &title,
            route,
            &state.pinned_pois.read_untracked(),
            placement,
        );
        let name = untrack(|| filename(state, OutputFormat::Gpx, Some(variant)));
        trigger_blob_download(&name, OutputFormat::Gpx.mime_type(true), &gpx);
    }
}

/// Saves the route in one format. Reports a failed export instead of saving an error page.
#[component]
pub fn DownloadButton(
    state: UiState,
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
    format: OutputFormat,
    #[prop(into)] label: Signal<&'static str>,
    #[prop(optional)] name: Option<&'static str>,
    #[prop(optional)] class: &'static str,
) -> impl IntoView {
    let busy = RwSignal::new(false);
    let ready = move || {
        route_ready(state)
            && (state.engine_backend.get() == EngineBackend::Server
                || state.local_exports.read().is_some())
    };
    let download = move |_| {
        if busy.get_untracked() {
            return;
        }
        let (name, url, turns) = untrack(|| {
            let turns = format == OutputFormat::Gpx
                && can_include_turns(state)
                && state.include_gpx_turns.get();
            (
                filename(state, format, turns.then_some("turns")),
                export_url(state, format, turns),
                turns,
            )
        });
        let local = state.local_exports.get_untracked();
        let pois = state.pinned_pois.get_untracked();
        let client = wasm_client.with_value(Clone::clone);
        busy.set(true);
        state.error.set(None);
        spawn_local(async move {
            let result = match local {
                Some(handle) => client.export_local(&handle, format, &pois, turns).await,
                None => fetch_route_text(&url, None).await,
            };
            let _ = busy.try_set(false);
            match result {
                Ok(contents) => trigger_blob_download(&name, format.mime_type(true), &contents),
                Err(err) => state.error.set(Some(err)),
            }
        });
    };
    view! {
        <button class=class aria-label=name title=name aria-busy=move || busy.get().to_string()
            disabled=move || !ready() on:click=download
        >
            {move || if busy.get() || state.loading.get() {
                view! { <span class="spinner"></span> }.into_any()
            } else {
                view! { <IconDownload /> }.into_any()
            }}
            {move || label.get()}
        </button>
    }
}

#[component]
fn RouteLink(state: UiState) -> impl IntoView {
    let copy_seq = RwSignal::new(0u64);
    let copied = RwSignal::new(false);
    let copy_link = move |_| {
        if let Some(win) = web_sys::window()
            && let Ok(href) = win.location().href()
        {
            let clipboard = win.navigator().clipboard();
            if clipboard.is_undefined() || clipboard.is_null() {
                state.error.set(Some("Copy the link from your browser’s address bar.".into()));
                return;
            }
            spawn_local(async move {
                if JsFuture::from(clipboard.write_text(&href)).await.is_err() {
                    state.error.set(Some("Copy the link from your browser’s address bar.".into()));
                    return;
                }
                let seq = copy_seq.try_get_untracked().unwrap_or(0) + 1;
                let _ = copy_seq.try_set(seq);
                let _ = copied.try_set(true);
                set_timeout(
                    move || {
                        if copy_seq.try_get_untracked() == Some(seq) {
                            let _ = copied.try_set(false);
                        }
                    },
                    std::time::Duration::from_millis(1800),
                );
            });
        }
    };
    let left_out = move || {
        let mut parts = Vec::new();
        if !state.pinned_pois.read().is_empty() {
            parts.push("pinned places");
        }
        if !state.parcours_segments.read().is_empty() {
            parts.push("imported GPX tracks");
        }
        // Edited without the server, so nobody else can load it.
        if state.custom_profile_id.read().as_ref().is_some_and(|id| id.starts_with("custom_local_")) {
            parts.push("edited profile");
        }
        (!parts.is_empty()).then(|| parts.join(" or "))
    };

    view! {
        <section class="subcard" aria-label="Share route">
            <button class="copy-link" class:copied=move || copied.get() on:click=copy_link>
                {move || if copied.get() {
                    view! { <IconCheck />"Link copied" }.into_any()
                } else {
                    view! { <IconShare />"Copy route link" }.into_any()
                }}
            </button>
            <span class="visually-hidden" role="status">
                {move || copied.get().then_some("Link copied")}
            </span>
            {move || left_out().map(|parts| view! {
                <p class="hint-sub">{format!("The link does not include your {parts}.")}</p>
            })}
        </section>
    }
}

#[component]
pub fn ExportPanel(
    state: UiState,
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
) -> impl IntoView {
    let pin_count = move || state.pinned_pois.read().len();
    let include_turns = move || can_include_turns(state) && state.include_gpx_turns.get();
    let missing_route = move || {
        (state.route.read().is_none() && !state.loading.get()).then(|| {
            if state.waypoints.read().len() < 2 {
                "Set a start and a destination in Plan to download a route."
            } else {
                "The route could not be calculated. Change the stops in Plan or try again."
            }
        })
    };

    view! {
        <div class="tab-section export-tab">
            <section class="subcard" aria-label="Export route">
                {move || missing_route().map(|text| view! { <p>{text}</p> })}
                <DownloadButton state=state wasm_client=wasm_client format=OutputFormat::Gpx class="primary"
                    label=Signal::derive(move || {
                        if state.loading.get() { "Calculating route…" } else { "Download GPX" }
                    }) />
                <label class="gpx-turns">
                    <input type="checkbox" prop:checked=include_turns disabled=move || !can_include_turns(state)
                        on:change=move |ev| state.include_gpx_turns.set(event_target_checked(&ev)) />
                    <span>"Include turn instructions"
                        {move || (!can_include_turns(state)).then(|| view! {
                            <small>"Turn waypoints are off in Advanced profile."</small>
                        })}
                    </span>
                </label>
                <button class="on-route-gpx" disabled=move || pin_count() == 0 || !route_ready(state)
                    aria-describedby="on-route-gpx-hint"
                    on:click=move |_| download_course(state, "pins", PinPlacement::OnRoute)>
                    <IconMapPin />
                    "GPX with pins on route"
                    <IconDownload />
                </button>
                <p class="hint-sub" id="on-route-gpx-hint">
                    {move || match pin_count() {
                        0 => "Pin places in Explore to add course points.".to_owned(),
                        1 => "1 pin on the track. No detours or turn cues.".to_owned(),
                        count => format!("{count} pins on the track. No detours or turn cues."),
                    }}
                </p>
            </section>
            <RouteLink state=state />
            <section class="subcard" aria-label="Send to another app">
                <h2 class="subcard-title">"Send to another app"</h2>
                <p class="hint-sub">"Choose an app to download a GPX with your pins and no turn cues. Import the file in the new tab."</p>
                <div class="export-destinations">
                    {IMPORTS.into_iter().map(|(service, name, step, url)| view! {
                        // Without a route there is no `href`, so the link opens nothing.
                        <a class="app-export" target="_blank" rel="noopener noreferrer" role="link"
                            href=move || route_ready(state).then_some(url)
                            aria-disabled=move || (!route_ready(state)).to_string()
                            on:click=move |_| {
                                if !untrack(|| route_ready(state)) {
                                    return;
                                }
                                let placement = if service == "garmin" {
                                    PinPlacement::OnRoute
                                } else {
                                    PinPlacement::Original
                                };
                                download_course(state, service, placement);
                            }>
                            <img src=format!("assets/export/{service}.png") alt="" width="40" height="40" />
                            <span>{name}<small>{step}</small></span>
                            <IconExternalLink />
                        </a>
                    }).collect_view()}
                </div>
            </section>
            <section class="subcard" aria-label="Other formats">
                <h2 class="subcard-title">"Other formats"</h2>
                <div class="download-grid">
                    {OTHER_FORMATS.into_iter().map(|(label, format)| view! {
                        <DownloadButton state=state wasm_client=wasm_client format=format label=label />
                    }).collect_view()}
                </div>
            </section>
        </div>
    }
}
