//! Shared setup, display controls and route projections for Explore and the map.

use leptos::prelude::*;

use crate::components::icons::{IconFit, IconGrid, IconLock, IconRefresh, IconUpload};
use crate::components::sidebar::format_thousands;
use crate::map_bridge;
use crate::squadrats::{
    LayerTrophies, SquadratsGridMode, SquadratsRouteImpact, SquadratsSource, ZOOM_SQUADRAT,
    ZOOM_SQUADRATINHO, disconnect_squadrats, import_squadrats_file, sync_squadrats_uid,
};
use crate::state::{ExploreSection, SidebarTab, UiState};

#[component]
fn Notices(state: UiState) -> impl IntoView {
    view! {
        {move || state.squadrats_status.get().map(|message| view! {
            <p class="explore-notice" role="status">{message}</p>
        })}
        {move || state.squadrats_error.get().map(|message| view! {
            <p class="explore-notice explore-notice-err" role="alert">{message}</p>
        })}
    }
}

#[component]
fn SyncForm(state: UiState) -> impl IntoView {
    let input = NodeRef::<leptos::html::Input>::new();
    view! {
        <form class="sq-sync" on:submit=move |ev| {
            ev.prevent_default();
            if !state.squadrats_loading.get_untracked() && let Some(field) = input.get() {
                sync_squadrats_uid(state, &field.value(), false);
            }
        }>
            <input node_ref=input type="text" required autocomplete="off" spellcheck="false"
                aria-label="Squadrats UID or URL" placeholder="Squadrats UID or URL" />
            <button type="submit" class="primary" disabled=move || state.squadrats_loading.get()>"Sync"</button>
        </form>
    }
}

#[component]
fn SourceButton(state: UiState, #[prop(optional)] refresh: bool) -> impl IntoView {
    let picker = NodeRef::<leptos::html::Input>::new();
    let active_uid = move || {
        state
            .squadrats_dataset
            .with(|ds| match &ds.as_ref()?.source {
                SquadratsSource::AnonymousUid(id) => Some(id.clone()),
                SquadratsSource::ImportedFile(_) => None,
            })
    };
    view! {
        <input hidden type="file" accept=".geojson,.kml" node_ref=picker on:change=move |_| {
            if let Some(input) = picker.get() && let Some(file) = input.files().and_then(|list| list.get(0)) {
                input.set_value("");
                import_squadrats_file(state, file, false);
            }
        } />
        <button class:btn-compact=refresh disabled=move || state.squadrats_loading.get()
            title=move || if refresh && active_uid().is_some() {
                "Sync latest tiles"
            } else {
                "Choose a Squadrats export"
            }
            on:click=move |_| {
                let uid = state.squadrats_dataset.with_untracked(|ds| match &ds.as_ref()?.source {
                    SquadratsSource::AnonymousUid(id) => Some(id.clone()),
                    SquadratsSource::ImportedFile(_) => None,
                });
                if refresh && let Some(id) = uid {
                    sync_squadrats_uid(state, &id, true);
                } else if let Some(input) = picker.get() {
                    input.click();
                }
            }>
            {move || if !refresh {
                view! { <IconUpload />"Import .geojson / .kml" }.into_any()
            } else if active_uid().is_some() {
                view! { <IconRefresh />"Refresh" }.into_any()
            } else {
                view! { <IconUpload />"Replace file" }.into_any()
            }}
        </button>
    }
}

#[component]
fn Setup(state: UiState) -> impl IntoView {
    view! {
        <div class="subcard sq-setup">
            <SyncForm state=state />
            <p class="hint-sub">"Copy your Squadrats map link or the UID after /map/ in its address."</p>
            <SourceButton state=state />
        </div>
    }
}

#[component]
fn Visibility(state: UiState) -> impl IntoView {
    view! {
        <label class="sq-visible">
            "Show on map"
            <input type="checkbox" class="sq-switch" role="switch"
                prop:checked=move || state.squadrats_prefs.read().visible
                on:change=move |ev| state.squadrats_prefs.update(|p| p.visible = event_target_checked(&ev)) />
        </label>
    }
}

#[component]
fn DisplayControls(state: UiState, #[prop(optional)] compact: bool) -> impl IntoView {
    use SquadratsGridMode::{Auto, Both, Squadratinhos, Squadrats};
    let prefs = state.squadrats_prefs;
    let percent = move || (prefs.read().opacity * 100.0).round() as u8;
    let mode_button = move |mode: SquadratsGridMode| {
        let label = if compact && matches!(mode, Squadrats | Squadratinhos) {
            mode.as_js_str()
        } else {
            mode.label()
        };
        view! {
            <button title=mode.label() aria-pressed=move || (prefs.read().grid_mode == mode).to_string()
                on:click=move |_| prefs.update(|p| p.grid_mode = mode)>{label}</button>
        }
    };
    macro_rules! layer {
        ($field:ident, $name:literal, $short:literal, $style:literal) => {
            view! {
                <label class=$style title=$name>
                    <input type="checkbox" class="sq-switch" role="switch"
                        prop:checked=move || prefs.read().$field
                        on:change=move |ev| prefs.update(|p| p.$field = event_target_checked(&ev)) />
                    {if compact { $short } else { $name }}
                </label>
            }
        };
    }
    view! {
        <div class="sq-modes" role="group" aria-label="Grid mode">
            {[Auto, Squadrats, Squadratinhos, Both].into_iter().map(mode_button).collect_view()}
        </div>
        <label class="sq-opacity">
            "Opacity"
            <input type="range" min="5" max="85" step="1" prop:value=percent
                aria-label="Squadrats opacity"
                on:input=move |ev| {
                    if let Ok(value) = event_target_value(&ev).parse::<f64>() {
                        prefs.update(|p| p.opacity = value / 100.0);
                    }
                } />
            <span>{percent}"%"</span>
        </label>
        <div class="sq-layers" class:sq-pills=compact>
            {layer!(show_grid, "Grid lines", "Grid", "sq-grid")}
            {layer!(show_yard, "Yard boundary", "Yard", "sq-yard")}
            {layer!(show_uber, "Übersquadrat", "Über", "sq-uber")}
            {layer!(show_targets, "Yard 1-tile targets", "Targets", "sq-targets")}
            {layer!(show_route_new, "New route tiles", "Route", "sq-route")}
        </div>
    }
}

pub(super) fn upgrades(impact: &SquadratsRouteImpact) -> Vec<(&'static str, String)> {
    let mut chips = Vec::new();
    if impact.has_trophy_upgrade() {
        for (zoom, yard, before, after) in [
            (
                "z14",
                impact.z14_yard_gain,
                impact.z14_uber_before,
                impact.z14_uber_after,
            ),
            (
                "z17",
                impact.z17_yard_gain,
                impact.z17_uber_before,
                impact.z17_uber_after,
            ),
        ] {
            if yard > 0 {
                chips.push((zoom, format!("Yard +{yard}")));
            }
            if after > before {
                chips.push((zoom, format!("Über {before}→{after}")));
            }
        }
    }
    chips
}

#[component]
fn RouteImpact(state: UiState) -> impl IntoView {
    move || {
        state.squadrats_route_impact.with(|impact| {
            let imp = impact.as_ref()?;
            let fine = imp.crossed_z17 > 0;
            Some(view! {
                <section class="sq-impact" class:sq-quiet=!imp.has_any_new()>
                    <h3>"On this route"</h3>
                    {if imp.has_any_new() {
                        view! {
                            <div class="sq-counts">
                                <span><strong>{format!("+{}", imp.new_z14.len())}</strong>" Squadrats"</span>
                                {fine.then(|| view! {
                                    <span><strong>{format!("+{}", imp.new_z17.len())}</strong>" Squadratinhos"</span>
                                })}
                            </div>
                            <div class="sq-upgrades">
                                {upgrades(imp).into_iter().map(|(zoom, gain)| view! { <span>{zoom}" "{gain}</span> }).collect_view()}
                            </div>
                        }.into_any()
                    } else {
                        view! { <p>"No new tiles on this route"</p> }.into_any()
                    }}
                </section>
            })
        })
    }
}

fn trophy_column(
    state: UiState,
    layer: &LayerTrophies,
    zoom: u8,
    locked: bool,
) -> impl IntoView + use<> {
    let fine = zoom == ZOOM_SQUADRATINHO;
    let name = if fine { "Squadratinhos" } else { "Squadrats" };
    let title = if fine {
        "Zoom to Übersquadratinho"
    } else {
        "Zoom to Übersquadrat"
    };
    view! {
        <section>
            <h4>{name}<small>{format!("z{zoom}")}</small></h4>
            {if locked {
                view! { <p class="sq-locked"><IconLock />"Locked on Squadrats"</p> }.into_any()
            } else {
                view! {
                    <strong>{format_thousands(layer.total as i32)}</strong>
                    <div>"Total"</div>
                    <div class="sq-metric">"Yard"<b>{format_thousands(layer.yard_size as i32)}</b></div>
                    {layer.uber.map(|square| view! {
                        <button title=title aria-label=format!("{title}, {} by {}", square.size, square.size)
                            on:click=move |_| {
                                let (west, south, east, north) = square.geo_bounds(zoom);
                                state.squadrats_prefs.update(|p| {
                                    p.visible = true;
                                    p.show_uber = true;
                                    p.grid_mode = if fine { SquadratsGridMode::Squadratinhos } else { SquadratsGridMode::Squadrats };
                                });
                                state.reveal_map();
                                map_bridge::fit_geo_bounds(west, south, east, north);
                            }>
                            <IconFit />{format!("{}×{}", square.size, square.size)}
                        </button>
                    })}
                }.into_any()
            }}
        </section>
    }
}

#[component]
pub fn SquadratsPanel(state: UiState) -> impl IntoView {
    view! {
        <div class="sq-panel">
            {move || state.squadrats_dataset.with(|dataset| {
                let Some(ds) = dataset else {
                    return view! {
                        <div class="subcard">
                            <h2 class="subcard-title">"Explore new tiles"</h2>
                            <p class="hint-sub">"See where you’ve ridden and how your next route could grow your Yard and Übersquadrat."</p>
                            <Setup state=state />
                            <Notices state=state />
                        </div>
                    }.into_any();
                };
                view! {
                    <div class="subcard">
                        <div class="subcard-header">
                            <h2 class="subcard-title">{ds.source.label()}</h2>
                            <Visibility state=state />
                        </div>
                        <div class="btn-row">
                            <SourceButton state=state refresh=true />
                            <button class="btn-compact danger" on:click=move |_| disconnect_squadrats(state)>"Disconnect"</button>
                        </div>
                        <Notices state=state />
                    </div>
                    <RouteImpact state=state />
                    <div class="subcard">
                        <h3 class="subcard-title">"Trophies"</h3>
                        <div class="sq-trophies">
                            {trophy_column(state, &ds.z14, ZOOM_SQUADRAT, false)}
                            {trophy_column(state, &ds.z17, ZOOM_SQUADRATINHO, ds.z17_locked)}
                        </div>
                        <p class="hint-sub">"Select a square to see your Übersquadrat on the map."</p>
                    </div>
                    <div class="subcard">
                        <h3 class="subcard-title">"Map layers"</h3>
                        <DisplayControls state=state />
                    </div>
                    <details>
                        <summary>"Switch account / Import file"</summary>
                        <Setup state=state />
                    </details>
                }.into_any()
            })}
        </div>
    }
}

#[component]
pub fn SquadratsPopover(state: UiState) -> impl IntoView {
    let loaded = move || state.squadrats_dataset.read().is_some();
    let close_ref = NodeRef::<leptos::html::Button>::new();
    Effect::new(move |_| {
        if let Some(btn) = close_ref.get() {
            let _ = btn.focus();
        }
    });
    let explore = move |_| {
        state.squadrats_popover_open.set(false);
        state.explore_section.set(ExploreSection::Squadrats);
        state.sidebar_tab.set(SidebarTab::Explore);
        state.sidebar_open.set(true);
    };
    view! {
        <section class="squadrats-popover" id="squadrats-popover" aria-label="Squadrats overlay">
            <div class="roundtrip-head">
                <strong><IconGrid />"Squadrats"</strong>
                <button class="gpx-ref-close" node_ref=close_ref aria-label="Close Squadrats" on:click=move |_| state.squadrats_popover_open.set(false)>"×"</button>
            </div>
            {move || if loaded() {
                view! {
                    <Visibility state=state />
                    <DisplayControls state=state compact=true />
                }.into_any()
            } else {
                view! {
                    <p class="hint-sub">"Sync your visited tiles to see what this route adds."</p>
                    <SyncForm state=state />
                }.into_any()
            }}
            <Notices state=state />
            <div class="sq-links">
                {move || loaded().then(|| view! { <SourceButton state=state refresh=true /> })}
                <button on:click=explore>{move || if loaded() { "Trophies & stats →" } else { "Open in Explore" }}</button>
            </div>
        </section>
    }
}
