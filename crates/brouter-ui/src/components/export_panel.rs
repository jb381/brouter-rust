//! Route downloads and manual GPX imports. Destinations receive no route data in the link.

use brouter_core::format::export_filename;
use brouter_core::{OutputFormat, TurnInstructionMode};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{append_pois_to_url, build_route_url, trigger_blob_download};
use crate::components::icons::{IconDownload, IconExternalLink, IconMapPin};
use crate::parcours::{PinPlacement, export_course_gpx};
use crate::state::{EngineBackend, UiState};
use crate::wasm_client::WasmRouterClient;

const FORMATS: [(&str, OutputFormat); 4] = [
    ("GPX", OutputFormat::Gpx),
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

fn download_local(
    state: UiState,
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
    format: OutputFormat,
    include_gpx_turns: bool,
    filename: String,
) {
    let Some(handle) = state.local_exports.read_untracked().clone() else {
        return;
    };
    let pois = state.pinned_pois.get_untracked();
    let client = wasm_client.with_value(Clone::clone);
    spawn_local(async move {
        match client
            .export_local(&handle, format, &pois, include_gpx_turns)
            .await
        {
            Ok(contents) => trigger_blob_download(&filename, format.mime_type(true), &contents),
            Err(err) => state.error.set(Some(err)),
        }
    });
}

fn download_course(state: UiState, filename: &str, placement: PinPlacement) {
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
        trigger_blob_download(filename, OutputFormat::Gpx.mime_type(true), &gpx);
    }
}

#[component]
pub fn ExportPanel(
    state: UiState,
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
    distance_m: i32,
    include_gpx_turns: RwSignal<bool>,
) -> impl IntoView {
    let pin_count = move || state.pinned_pois.read().len();
    let local = move || state.engine_backend.get() == EngineBackend::LocalWasm;
    let can_include_turns = move || {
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
    };
    let include_turns = move || can_include_turns() && include_gpx_turns.get();
    let filename = move |format, variant: Option<&str>| {
        let profile = state.active_profile_name();
        export_filename(
            profile.strip_suffix(".brf").unwrap_or(&profile),
            distance_m,
            state.alternative_idx.get(),
            format,
            variant,
        )
    };
    let standard_filename = move |format| {
        let turns = format == OutputFormat::Gpx && include_turns();
        filename(format, turns.then_some("turns"))
    };
    // These courses always omit turn cues, even when the standalone GPX includes them.
    let course = move |variant: &str, placement| {
        let name = untrack(|| filename(OutputFormat::Gpx, Some(variant)));
        download_course(state, &name, placement);
    };

    view! {
        <section class="subcard" aria-label="Export route">
            <h2 class="subcard-title">"Export route"</h2>
            <div class="download-grid">
                {FORMATS.into_iter().map(|(label, format)| {
                    move || if local() {
                        view! {
                            <button class="btn-link" on:click=move |_| {
                                let name = untrack(|| standard_filename(format));
                                download_local(state, wasm_client, format, include_turns(), name);
                            }><IconDownload />{label}</button>
                        }.into_any()
                    } else {
                        view! {
                            <a class="btn-link"
                                href=move || export_url(state, format, format == OutputFormat::Gpx && include_turns())
                                download=move || standard_filename(format)
                            ><IconDownload />{label}</a>
                        }.into_any()
                    }
                }).collect_view()}
            </div>
            <label class="gpx-turns">
                <input type="checkbox" prop:checked=include_turns disabled=move || !can_include_turns()
                    on:change=move |ev| include_gpx_turns.set(event_target_checked(&ev)) />
                <span>"Include turn instructions in GPX"
                    <small>{move || if can_include_turns() {
                        "Applies to standard GPX only."
                    } else {
                        "Turn waypoints are off in Advanced profile."
                    }}</small>
                </span>
            </label>
            <button class="on-route-gpx" disabled=move || pin_count() == 0
                aria-describedby="on-route-gpx-hint"
                on:click=move |_| course("pins", PinPlacement::OnRoute)>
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
        <section class="subcard" aria-label="Export to another app">
            <h2 class="subcard-title">"Export to another app"</h2>
            <p class="hint-sub">"Choose an app to download a GPX with your pins and no turn cues. Import the file in the new tab."</p>
            <div class="export-destinations">
                {IMPORTS.into_iter().map(|(service, name, step, url)| view! {
                    <a class="app-export" href=url target="_blank" rel="noopener noreferrer"
                        on:click=move |_| {
                            let placement = if service == "garmin" {
                                PinPlacement::OnRoute
                            } else {
                                PinPlacement::Original
                            };
                            course(service, placement);
                        }>
                        <img src=format!("assets/export/{service}.png") alt="" width="40" height="40" />
                        <span>{name}<small>{step}</small></span>
                        <IconExternalLink />
                    </a>
                }).collect_view()}
            </div>
        </section>
    }
}
