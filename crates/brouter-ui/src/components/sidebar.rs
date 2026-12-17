//! Planner navigation, advanced tools and focused panels for use on the road.

use brouter_core::OutputFormat;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    ParamType, TagShare, append_pois_to_url, build_route_url, fetch_profile_source,
    reverse_waypoints, trigger_blob_download,
};
use crate::components::explore_panel::ExplorePanel;
use crate::components::icons::{
    BrandLogo, IconArrow, IconBan, IconBike, IconCamera, IconCar, IconChevronDown, IconChevronUp,
    IconClose, IconCompass, IconDatabase, IconDownload, IconFlag, IconFoot, IconLock, IconLoop,
    IconPanelLeft, IconPolygon, IconReverse, IconRoute, IconSettings,
};
use crate::components::instructions::{DataTab, TurnsTab};
use crate::components::parcours_panel::ParcoursPanel;
use crate::components::search_box::SearchBox;
use crate::components::version_footer::VersionFooter;
use crate::map_bridge;
use crate::state::{DrawMode, EngineBackend, SidebarTab, UiState};
use crate::wasm_engine::WasmRouterStore;

pub fn format_duration(secs: i32) -> String {
    let s = secs.max(0);
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let rem = s % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {rem:02}s")
    } else {
        format!("{rem}s")
    }
}

pub fn format_distance(meters: i32) -> String {
    if meters >= 100_000 {
        format!("{:.1} km", f64::from(meters) / 1000.0)
    } else if meters >= 1000 {
        format!("{:.2} km", f64::from(meters) / 1000.0)
    } else {
        format!("{meters} m")
    }
}

pub fn format_thousands(n: i32) -> String {
    let s = n.abs().to_string();
    let mut out = String::with_capacity(s.len() + 4);
    if n < 0 {
        out.push('-');
    }
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[component]
fn BreakdownBar(title: &'static str, items: Vec<TagShare>) -> impl IntoView {
    if items.is_empty() {
        return view! { <div style="display:none"></div> }.into_any();
    }
    view! {
        <div class="breakdown-block">
            <div class="breakdown-title">{title}</div>
            <div class="breakdown-bar" role="img" aria-label=title>
                {items.iter().map(|it| {
                    let w = format!("{:.2}%", it.percent.max(0.5));
                    let style = format!("width:{w}; background:{};", it.color);
                    let tip = format!("{}: {:.1}% ({})", it.label, it.percent, format_distance(it.distance_m));
                    view! { <div class="breakdown-seg" style=style title=tip></div> }
                }).collect_view()}
            </div>
            <div class="breakdown-legend">
                {items.into_iter().map(|it| {
                    let dot_style = format!("background:{};", it.color);
                    let label = it.label.replace(['_', ':'], " ");
                    let share = if it.percent < 1.0 {
                        "<1%".to_owned()
                    } else {
                        format!("{:.0}%", it.percent)
                    };
                    view! {
                        <span class="breakdown-pill" title=format_distance(it.distance_m)>
                            <span class="breakdown-dot" style=dot_style></span>
                            <span>{format!("{label} {share}")}</span>
                        </span>
                    }
                }).collect_view()}
            </div>
        </div>
    }
    .into_any()
}

pub fn route_export_url(
    state: UiState,
    format: &str,
    timode: i32,
    include_pois: bool,
) -> String {
    let url = build_route_url(
        &state.waypoints.get(),
        &state.nogos.get(),
        &state.nogo_polygons.get(),
        &state.active_profile_name(),
        &state.param_overrides.get(),
        state.alternative_idx.get(),
        format,
        timode,
    );
    if include_pois {
        append_pois_to_url(url, &state.pinned_pois.get())
    } else {
        url
    }
}

pub fn download_local_route(
    state: UiState,
    filename: &str,
    mime: &str,
    fmt: OutputFormat,
    include_pois: bool,
) {
    if let Some(exp) = state.local_exports.get_untracked() {
        let pois = if include_pois {
            state.pinned_pois.get_untracked()
        } else {
            Vec::new()
        };
        trigger_blob_download(filename, mime, &exp.export(fmt, &pois));
    }
}

#[component]
pub fn AlternativesSelector(
    state: UiState,
    aria_label: &'static str,
    main_label: &'static str,
) -> impl IntoView {
    view! {
        <div class="nav-alt-group" role="group" aria-label=aria_label>
            {(0u8..=3).map(|idx| {
                let label = if idx == 0 { main_label.to_owned() } else { format!("Alt {idx}") };
                view! {
                    <button
                        class="nav-alt-btn"
                        class:active=move || state.alternative_idx.get() == idx
                        aria-pressed=move || (state.alternative_idx.get() == idx).to_string()
                        on:click=move |_| state.alternative_idx.set(idx)
                    >{label}</button>
                }
            }).collect_view()}
        </div>
    }
}

#[component]
pub fn ProfilePicker(state: UiState) -> impl IntoView {
    view! {
        <div class="nav-profile-wrap">
            <span class="nav-profile-icon">
                {move || {
                    let sel = state.selected_profile.get();
                    let meta = state.profiles.get().into_iter().find(|p| p.name == sel);
                    match meta {
                        Some(p) if p.valid_for_bikes => view! { <IconBike /> }.into_any(),
                        Some(p) if p.valid_for_cars => view! { <IconCar /> }.into_any(),
                        Some(p) if p.valid_for_foot => view! { <IconFoot /> }.into_any(),
                        _ => view! { <IconCompass /> }.into_any(),
                    }
                }}
            </span>
            <select
                class="nav-profile-select"
                aria-label="Routing Profile"
                prop:value=move || state.selected_profile.get()
                on:change=move |ev| {
                    let v = event_target_value(&ev);
                    state.selected_profile.set(v);
                    state.custom_profile_id.set(None);
                    state.param_overrides.update(|m| m.clear());
                }
            >
                <For
                    each=move || state.profiles.get()
                    key=|p| p.name.clone()
                    children=move |p| {
                        let mode = if p.valid_for_bikes {
                            "Bike"
                        } else if p.valid_for_cars {
                            "Car"
                        } else if p.valid_for_foot {
                            "Foot"
                        } else {
                            "Other"
                        };
                        let mut name = p.name.replace(['-', '_'], " ");
                        if let Some(first) = name.get_mut(..1) {
                            first.make_ascii_uppercase();
                        }
                        let label = format!("{name} · {mode}");
                        let val = p.name.clone();
                        let val_sel = p.name.clone();
                        view! {
                            <option
                                value=val
                                selected=move || state.selected_profile.get() == val_sel
                            >{label}</option>
                        }
                    }
                />
            </select>
        </div>
    }
}

#[component]
pub fn WaypointMoveButtons(state: UiState, index: usize) -> impl IntoView {
    let movable = state.movable_waypoints();
    let (start, end) = (movable.start, movable.end);
    let move_stop = move |delta, event: web_sys::MouseEvent| {
        let Some(target) = state.move_waypoint(index, delta) else {
            return;
        };
        // The list is rebuilt after a move. Keep keyboard focus on the same stop.
        if event.detail() == 0 {
            request_animation_frame(move || {
                let button = if target == start || target + 1 == end {
                    "button:enabled"
                } else if delta < 0 {
                    ".move-up"
                } else {
                    ".move-down"
                };
                let selector = format!("[data-waypoint='{target}'] {button}");
                if let Ok(Some(button)) = document().query_selector(&selector)
                    && let Ok(button) = button.dyn_into::<web_sys::HtmlElement>()
                {
                    let _ = button.focus();
                }
            });
        }
    };
    (movable.len() > 1 && movable.contains(&index)).then(|| {
        view! {
            <span class="wpt-move" data-waypoint=index>
                <button class="move-up" title="Move waypoint up" disabled=index == start
                    on:click=move |ev| move_stop(-1, ev)>
                    <IconChevronUp />
                </button>
                <button class="move-down" title="Move waypoint down" disabled=index + 1 == end
                    on:click=move |ev| move_stop(1, ev)>
                    <IconChevronDown />
                </button>
            </span>
        }
    })
}

#[component]
fn WaypointActions(state: UiState) -> impl IntoView {
    let locked = move || state.active_leg.get().is_some();
    let count = move || state.waypoints.read().len();
    view! {
        <div class="waypoint-actions">
            <button title="Reverse route" hidden=move || locked() || count() < 2
                on:click=move |_| {
                    state.push_history();
                    state.waypoints.update(|v| reverse_waypoints(v));
                }
            ><IconReverse />"Reverse"</button>
            <button class="clear-stops" hidden=move || count() == 0 || (locked() && count() <= 2)
                on:click=move |_| {
                    state.push_history();
                    if locked() {
                        state.clear_intermediate_vias();
                    } else {
                        state.waypoints.set(Vec::new());
                        state.error.set(None);
                    }
                }
            >{move || if locked() { "Clear vias" } else { "Clear" }}</button>
        </div>
    }
}

#[component]
pub fn Sidebar(
    state: UiState,
    wasm_store: StoredValue<WasmRouterStore, LocalStorage>,
    close_ref: NodeRef<leptos::html::Button>,
    children: Children,
) -> impl IntoView {
    let open_editor = move |_| {
        let name = state.active_profile_name();
        let seq = state.editor_seq.get_untracked() + 1;
        state.editor_seq.set(seq);
        state.editor_open.set(true);
        if state.engine_backend.get_untracked() == EngineBackend::LocalWasm
            && let Some(src) = wasm_store.with_value(|store| store.resolve_profile_source(&name))
        {
            state.editor_source.set(src);
            state.editor_status.set(None);
            return;
        }
        state.editor_source.set(String::new());
        state.editor_status.set(Some("Loading profile…".into()));
        spawn_local(async move {
            match fetch_profile_source(&name).await {
                Ok(src) => {
                    if state.editor_seq.get_untracked() == seq && state.editor_open.get_untracked() {
                        state.editor_source.set(src);
                        state.editor_status.set(None);
                    }
                }
                Err(e) => {
                    if state.editor_seq.get_untracked() == seq && state.editor_open.get_untracked() {
                        state.editor_status.set(Some(format!("Load error: {e}")));
                    }
                }
            }
        });
    };

    let active_meta = move || {
        let sel = state.selected_profile.get();
        state.profiles.get().into_iter().find(|p| p.name == sel)
    };

    // A ride shortcut temporarily replaces the panel without changing the planner tab.
    let active_tab = move || {
        state
            .ride_tab
            .get()
            .unwrap_or_else(|| state.sidebar_tab.get())
    };
    // A More link disappears when its panel replaces the menu. Move focus
    // inside that panel so Escape and keyboard navigation keep working.
    let heading = NodeRef::<leptos::html::H1>::new();
    Effect::watch(
        move || state.sidebar_tab.get(),
        move |tab, _, _| {
            if state.sidebar_open.get_untracked()
                && !matches!(
                    tab,
                    SidebarTab::Waypoints
                        | SidebarTab::Explore
                        | SidebarTab::Turns
                        | SidebarTab::More
                )
                && let Some(title) = heading.get_untracked()
            {
                let _ = title.focus();
            }
        },
        false,
    );
    let scroll = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        let tab = active_tab();
        state.explore_section.track();
        if state.sidebar_open.get()
            && let Some(panel) = scroll.get()
        {
            if tab == SidebarTab::Turns
                && let Ok(Some(row)) = panel.query_selector(".selected-turn")
            {
                row.scroll_into_view();
            } else {
                panel.set_scroll_top(0);
            }
        }
    });

    view! {
        <aside id="planner" class="sidebar"
            class:ride-panel=move || state.ride_tab.get().is_some()
            class:sidebar-open=move || state.sidebar_open.get()
            on:keydown=move |ev| {
                if ev.key() == "Escape"
                    && !ev.default_prevented()
                    && state.selected_photo_id.get_untracked().is_none()
                    && state.draw_mode.get_untracked() != DrawMode::StreetPhoto
                {
                    state.sidebar_open.set(false);
                }
            }
        >
            <header class="planner-header">
                <button class="sidebar-close-btn" node_ref=close_ref title="Close panel"
                    on:click=move |_| state.sidebar_open.set(false)
                ><IconPanelLeft /><IconClose /></button>
                <BrandLogo />
                {children()}
            </header>
            <nav class="tabs" aria-label="Planner">
                {[
                    (SidebarTab::Waypoints, "Plan"),
                    (SidebarTab::Explore, "Explore"),
                    (SidebarTab::Turns, "Ride"),
                    (SidebarTab::More, "More"),
                ].into_iter().map(|(tab, name)| {
                    let current = move || match state.sidebar_tab.get() {
                        SidebarTab::Waypoints | SidebarTab::Explore | SidebarTab::Turns => state.sidebar_tab.get() == tab,
                        _ => tab == SidebarTab::More,
                    };
                    view! {
                        <button class:current=current aria-pressed=move || current().to_string()
                            on:click=move |_| state.sidebar_tab.set(tab)>
                            {name}
                        </button>
                    }
                }).collect_view()}
            </nav>

            <div class="planner-heading">
                <h1 node_ref=heading tabindex="-1">{move || match active_tab() {
                    SidebarTab::Waypoints => "Route planner",
                    SidebarTab::Explore if state.ride_tab.get().is_some() => "Along the route",
                    SidebarTab::Explore => "Explore",
                    SidebarTab::Parcours => "Parcours & race",
                    SidebarTab::Profile => "Advanced profile",
                    SidebarTab::Turns => "Directions",
                    SidebarTab::Data => "Routing data",
                    SidebarTab::More => "More",
                    SidebarTab::Photos => "Photos",
                    SidebarTab::About => "About",
                }}</h1>
                {move || (active_tab() == SidebarTab::Waypoints).then(|| view! {
                    <WaypointActions state=state />
                })}
            </div>

            <div class="sidebar-scroll" node_ref=scroll>
                {move || state.error.get().map(|err| view! {
                    <div class="error-banner">{err}</div>
                })}

                {move || match active_tab() {
                    SidebarTab::Profile => view! {
                        <div class="tab-section">
                            <ProfilePicker state=state />
                            <div class="subcard">
                                <div class="subcard-header">
                                    <span class="subcard-title">"Profile script"</span>
                                    <button class="primary" on:click=open_editor>"Edit .brf"</button>
                                </div>
                                {move || match state.custom_profile_id.get() {
                                    Some(cid) => view! {
                                        <div class="custom-badge-row">
                                            <span class="mono">{format!("Active: {cid}")}</span>
                                            <button on:click=move |_| state.custom_profile_id.set(None)>"Reset"</button>
                                        </div>
                                    }.into_any(),
                                    None => view! {
                                        <p class="hint-sub">
                                            {move || format!("Edit {}.brf to customize how routes are calculated.", state.selected_profile.get())}
                                        </p>
                                    }.into_any(),
                                }}
                            </div>

                            {move || active_meta().filter(|m| !m.params.is_empty()).map(|meta| {
                                view! {
                                    <div class="subcard">
                                        <div class="subcard-header">
                                            <span class="subcard-title">"Parameters"</span>
                                            {move || (!state.param_overrides.get().is_empty()).then(|| view! {
                                                <button on:click=move |_| state.param_overrides.update(|m| m.clear())>"Reset"</button>
                                            })}
                                        </div>
                                        <div class="params-list">
                                            {meta.params.into_iter().map(|pm| {
                                                let pname = pm.name;
                                                let pdesc = if pm.description.is_empty() { pname.clone() } else { pm.description };
                                                let default_val = pm.default_value;
                                                let p_read = pname.clone();
                                                let p_write = pname.clone();
                                                let set_val = move |val: String| {
                                                    state.param_overrides.update(|m| {
                                                        m.insert(p_write.clone(), val);
                                                    });
                                                };
                                                let control = match pm.param_type {
                                                    ParamType::Boolean => view! {
                                                        <input
                                                            type="checkbox"
                                                            prop:checked=move || {
                                                                state.param_overrides.get()
                                                                    .get(&p_read)
                                                                    .and_then(|s| s.parse::<f32>().ok())
                                                                    .unwrap_or(default_val) != 0.0
                                                            }
                                                            on:change=move |ev| {
                                                                set_val(if event_target_checked(&ev) { "1" } else { "0" }.to_owned());
                                                            }
                                                        />
                                                    }.into_any(),
                                                    ParamType::Number => view! {
                                                        <input
                                                            type="number"
                                                            step="any"
                                                            prop:value=move || {
                                                                state.param_overrides.get()
                                                                    .get(&p_read)
                                                                    .cloned()
                                                                    .unwrap_or_else(|| format!("{default_val}"))
                                                            }
                                                            on:change=move |ev| set_val(event_target_value(&ev))
                                                        />
                                                    }.into_any(),
                                                    ParamType::Choice { options } => {
                                                        let ui_default = if pname == "turnInstructionMode" {
                                                            "3".to_owned()
                                                        } else {
                                                            format!("{}", default_val as i32)
                                                        };
                                                        let ui_def_sel = ui_default.clone();
                                                        let p_opt_base = pname.clone();
                                                        view! {
                                                            <select
                                                                prop:value=move || {
                                                                    state.param_overrides.get()
                                                                        .get(&p_read)
                                                                        .cloned()
                                                                        .unwrap_or_else(|| ui_def_sel.clone())
                                                                }
                                                                on:change=move |ev| set_val(event_target_value(&ev))
                                                            >
                                                                {options.into_iter().map(|(val, desc)| {
                                                                    let val_sel = val.clone();
                                                                    let p_opt = p_opt_base.clone();
                                                                    let opt_default = ui_default.clone();
                                                                    view! {
                                                                        <option
                                                                            value=val
                                                                            selected=move || {
                                                                                state.param_overrides.get()
                                                                                    .get(&p_opt)
                                                                                    .cloned()
                                                                                    .unwrap_or_else(|| opt_default.clone())
                                                                                    == val_sel
                                                                            }
                                                                        >{desc}</option>
                                                                    }
                                                                }).collect_view()}
                                                            </select>
                                                        }.into_any()
                                                    }
                                                };
                                                view! {
                                                    <div class="param-item">
                                                        <label title=pdesc>{pname}</label>
                                                        {control}
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    </div>
                                }
                            })}
                        </div>
                    }.into_any(),

                    SidebarTab::Waypoints => view! {
                        <div class="tab-section route-tab">
                            {move || state.active_leg.get().and_then(|(from_id, to_id)| {
                                let segs = state.parcours_segments.get();
                                let leg_idx = segs.windows(2).position(|w| w[0].id == from_id && w[1].id == to_id)?;
                                let from_name = segs[leg_idx].name.clone();
                                let to_name = segs[leg_idx + 1].name.clone();
                                Some(view! {
                                    <div class="active-leg-banner">
                                        <div class="active-leg-banner-text">
                                            <strong>{format!("Editing Free Leg {}", leg_idx + 1)}</strong>
                                            <span>{format!("{from_name} → {to_name}")}</span>
                                        </div>
                                        <div class="btn-row">
                                            <button class="btn-compact" on:click=move |_| state.sidebar_tab.set(SidebarTab::Parcours)>"Parcours"</button>
                                            <button class="btn-compact primary" on:click=move |_| state.exit_free_leg(true)>"Done"</button>
                                        </div>
                                    </div>
                                })
                            })}
                            <div class="subcard stops" role="group" aria-label="Waypoints">
                                {move || {
                                    let wpts = state.waypoints.get();
                                    let len = wpts.len();
                                    let is_locked = state.active_leg.get().is_some();
                                    view! {
                                        <div class="wpt-list">
                                            {wpts.into_iter().enumerate().map(|(i, wp)| {
                                                let is_start = i == 0;
                                                let is_last = i + 1 == len;
                                                let is_locked_end = is_locked && (is_start || is_last);
                                                let (tag, badge_cls) = if is_start {
                                                    ("A".to_owned(), "wpt-dot start")
                                                } else if is_last {
                                                    ("B".to_owned(), "wpt-dot end")
                                                } else {
                                                    (format!("{i}"), "wpt-dot via")
                                                };
                                                let is_direct = wp.direct;
                                                view! {
                                                    <div class="wpt-row">
                                                        <button
                                                            class="wpt-jump"
                                                            title="Center map on waypoint (latitude, longitude)"
                                                            on:click=move |_| {
                                                                state.reveal_map();
                                                                map_bridge::pan_to(wp.lon, wp.lat);
                                                            }
                                                        >
                                                            <span class=badge_cls>{tag}</span>
                                                            <span class="mono">{format!("{:.5}, {:.5}", wp.lat, wp.lon)}</span>
                                                        </button>
                                                        {(!is_last).then(|| view! {
                                                            <button
                                                                class="wpt-direct-btn"
                                                                class:active=is_direct
                                                                aria-pressed=is_direct.to_string()
                                                                title="Use a straight line to the next waypoint"
                                                                on:click=move |_| {
                                                                    state.push_history();
                                                                    state.waypoints.update(|list| {
                                                                        if let Some(item) = list.get_mut(i) {
                                                                            item.direct = !item.direct;
                                                                        }
                                                                    });
                                                                }
                                                            >{if is_direct { "Direct" } else { "Route" }}</button>
                                                        })}
                                                        <WaypointMoveButtons state=state index=i />
                                                        {if is_locked_end {
                                                            view! {
                                                                <span class="wpt-lock-icon" title="Anchored to mandatory parcours">
                                                                    <IconLock />
                                                                </span>
                                                            }.into_any()
                                                        } else {
                                                            view! {
                                                                <button
                                                                    class="icon-del"
                                                                    title="Remove waypoint"
                                                                    on:click=move |_| {
                                                                        state.push_history();
                                                                        state.waypoints.update(|list| {
                                                                            if i < list.len() {
                                                                                list.remove(i);
                                                                            }
                                                                        });
                                                                    }
                                                                >"×"</button>
                                                            }.into_any()
                                                        }}
                                                    </div>
                                                }
                                            }).collect_view()}
                                            {(!is_locked && len == 0).then(|| view! {
                                                <SearchBox state=state stop="A" />
                                            })}
                                            {(!is_locked && len < 2).then(|| view! {
                                                <SearchBox state=state stop="B" />
                                            })}
                                        </div>
                                    }
                                }}
                                <p class="hint-sub">{move || {
                                    if state.active_leg.get().is_some() {
                                        "Endpoints are fixed to the parcours."
                                    } else {
                                        match state.waypoints.read().len() {
                                            0 => "Search or tap the map to start.",
                                            1 => "Search or tap the map for your destination.",
                                            _ => "Tap the route to add a stop.",
                                        }
                                    }
                                }}</p>
                            </div>
                            <div class="profile-row">
                                <span class="field-title">"Routing profile"</span>
                                <ProfilePicker state=state />
                            </div>
                            <div hidden=move || state.waypoints.read().len() < 2 && state.alternative_idx.get() == 0>
                                <AlternativesSelector state=state aria_label="Alternative Route" main_label="Main route" />
                            </div>
                            <button class="roundtrip-link" hidden=move || { state.waypoints.read().len() >= 2 }
                                on:click=move |_| {
                                    state.draw_mode.set(DrawMode::Waypoint);
                                    state.roundtrip_open.set(true);
                                    state.reveal_map();
                                }
                            >
                                <IconLoop />"Create round trip"<IconArrow />
                            </button>
                            <details class="avoid">
                                <summary><IconBan />{move || {
                                    let count = state.nogos.read().len() + state.nogo_polygons.read().len();
                                    if count > 0 { format!("Avoid areas ({count})") } else { "Avoid areas".to_owned() }
                                }}</summary>
                                <div class="subcard">
                                    <div class="subcard-header">
                                        <span class="subcard-title">
                                            {move || format!("Circles ({})", state.nogos.get().len())}
                                        </span>
                                        <button
                                            class="danger"
                                            disabled=move || state.nogos.read().is_empty()
                                            on:click=move |_| {
                                                state.push_history();
                                                state.nogos.set(Vec::new());
                                            }
                                        >"Clear"</button>
                                    </div>
                                    <div class="param-item" style="margin-bottom:6px;">
                                        <label>"Radius (m)"</label>
                                        <input
                                            type="number"
                                            min="10"
                                            max="50000"
                                            step="10"
                                            prop:value=move || format!("{:.0}", state.nogo_radius_m.get())
                                            on:change=move |ev| {
                                                if let Ok(r) = event_target_value(&ev).parse::<f64>() {
                                                    state.nogo_radius_m.set(r.clamp(10.0, 50_000.0));
                                                }
                                            }
                                        />
                                    </div>
                                    {move || {
                                        let nogos = state.nogos.get();
                                        if nogos.is_empty() {
                                            return view! {
                                                <p class="hint-sub">"Use the circle tool on the map to mark an area to avoid."</p>
                                            }.into_any();
                                        }
                                        view! {
                                            <div class="wpt-list">
                                                {nogos.into_iter().enumerate().map(|(i, n)| view! {
                                                    <div class="wpt-row nogo-row">
                                                        <button
                                                            class="wpt-jump"
                                                            on:click=move |_| {
                                                                state.reveal_map();
                                                                map_bridge::pan_to(n.lon, n.lat);
                                                            }
                                                        >
                                                            <span class="nogo-row-icon"><IconBan /></span>
                                                            <span class="mono">{format!("{:.4}, {:.4} ({:.0} m)", n.lat, n.lon, n.radius)}</span>
                                                        </button>
                                                        <button
                                                            class="icon-del"
                                                            title="Remove nogo"
                                                            on:click=move |_| {
                                                                state.push_history();
                                                                state.nogos.update(|list| {
                                                                    if i < list.len() {
                                                                        list.remove(i);
                                                                    }
                                                                });
                                                            }
                                                        >"×"</button>
                                                    </div>
                                                }).collect_view()}
                                            </div>
                                        }.into_any()
                                    }}
                                </div>

                                <div class="subcard">
                                    <div class="subcard-header">
                                        <span class="subcard-title">
                                            {move || format!("Polygons ({})", state.nogo_polygons.get().len())}
                                        </span>
                                        <button
                                            class="danger"
                                            disabled=move || state.nogo_polygons.read().is_empty() && state.draft_polygon.read().is_empty()
                                            on:click=move |_| {
                                                state.push_history();
                                                state.nogo_polygons.set(Vec::new());
                                                state.draft_polygon.set(Vec::new());
                                            }
                                        >"Clear"</button>
                                    </div>
                                    {move || {
                                        let polys = state.nogo_polygons.get();
                                        if polys.is_empty() {
                                            return view! {
                                                <p class="hint-sub">"Use the polygon tool to draw a custom boundary."</p>
                                            }.into_any();
                                        }
                                        view! {
                                            <div class="wpt-list">
                                                {polys.into_iter().enumerate().map(|(i, p)| {
                                                    let count = p.points.len();
                                                    let centroid = if count > 0 {
                                                        let (sx, sy) = p.points.iter().fold((0.0, 0.0), |(ax, ay), &(x, y)| (ax + x, ay + y));
                                                        Some((sx / count as f64, sy / count as f64))
                                                    } else {
                                                        None
                                                    };
                                                    view! {
                                                        <div class="wpt-row nogo-row">
                                                            <button
                                                                class="wpt-jump"
                                                                on:click=move |_| {
                                                                    if let Some((lon, lat)) = centroid {
                                                                        state.reveal_map();
                                                                        map_bridge::pan_to(lon, lat);
                                                                    }
                                                                }
                                                            >
                                                                <span class="nogo-row-icon"><IconPolygon /></span>
                                                                <span class="mono">{format!("Polygon #{} ({count} vertices)", i + 1)}</span>
                                                            </button>
                                                            <button
                                                                class="icon-del"
                                                                title="Remove polygon"
                                                                on:click=move |_| {
                                                                    state.push_history();
                                                                    state.nogo_polygons.update(|list| {
                                                                        if i < list.len() {
                                                                            list.remove(i);
                                                                        }
                                                                    });
                                                                }
                                                            >"×"</button>
                                                        </div>
                                                    }
                                                }).collect_view()}
                                            </div>
                                        }.into_any()
                                    }}
                                </div>
                            </details>
                            {move || state.route.read().as_ref().map(|r| view! {
                                <div class="subcard route-summary">
                                    <BreakdownBar title="Road types" items=r.highway_breakdown.clone() />
                                    <BreakdownBar title="Surfaces" items=r.surface_breakdown.clone() />
                                </div>
                            })}
                        </div>
                    }.into_any(),

                    SidebarTab::More => view! {
                        <div class="tab-section more-tab">
                            <div class="more-links">
                                <button on:click=move |_| state.sidebar_tab.set(SidebarTab::Parcours)>
                                    <IconFlag />"Parcours & race"<IconArrow />
                                </button>
                                <button on:click=move |_| state.sidebar_tab.set(SidebarTab::Data)>
                                    <IconDatabase />"Offline maps & data"<IconArrow />
                                </button>
                                <button on:click=move |_| state.sidebar_tab.set(SidebarTab::Profile)>
                                    <IconSettings />"Advanced profile"<IconArrow />
                                </button>
                                <button on:click=move |_| state.sidebar_tab.set(SidebarTab::Photos)>
                                    <IconCamera />"Photos & street preview"<IconArrow />
                                </button>
                                <button on:click=move |_| state.sidebar_tab.set(SidebarTab::About)>
                                    <IconCompass />"About"<IconArrow />
                                </button>
                            </div>
                            {move || state.route.read().as_ref().map(|_| {
                                const EXPORTS: &[(&str, &str, &str, &str, OutputFormat, i32, bool)] = &[
                                    ("GPX", "gpx", "route.gpx", "application/gpx+xml", OutputFormat::Gpx, 3, true),
                                    ("GeoJSON", "geojson", "route.geojson", "application/geo+json", OutputFormat::GeoJson, 3, true),
                                    ("KML", "kml", "route.kml", "application/vnd.google-earth.kml+xml", OutputFormat::Kml, 0, true),
                                    ("CSV", "csv", "route.csv", "text/tab-separated-values", OutputFormat::Csv, 0, false),
                                ];
                                let is_local = state.engine_backend.get() == EngineBackend::LocalWasm;
                                view! {
                                    <div class="subcard">
                                        <span class="subcard-title">"Export route"</span>
                                        <div class="download-grid">
                                            {EXPORTS.iter().map(|&(label, query_fmt, fname, mime, out_fmt, timode, include_pois)| {
                                                if is_local {
                                                    view! {
                                                        <button class="btn-link" on:click=move |_| {
                                                            download_local_route(state, fname, mime, out_fmt, include_pois);
                                                        }><IconDownload />{label}</button>
                                                    }.into_any()
                                                } else {
                                                    let href = route_export_url(state, query_fmt, timode, include_pois);
                                                    view! {
                                                        <a class="btn-link" href=href download=fname><IconDownload />{label}</a>
                                                    }.into_any()
                                                }
                                            }).collect_view()}
                                        </div>
                                    </div>
                                }
                            })}
                        </div>
                    }.into_any(),
                    SidebarTab::About => view! {
                        <div class="tab-section about-tab">
                            <BrandLogo />
                            <VersionFooter />
                        </div>
                    }.into_any(),
                    SidebarTab::Photos => view! { <ExplorePanel state=state photos_only=true /> }.into_any(),
                    SidebarTab::Explore => view! { <ExplorePanel state=state photos_only=false /> }.into_any(),
                    SidebarTab::Parcours => view! { <ParcoursPanel state=state wasm_store=wasm_store /> }.into_any(),
                    SidebarTab::Turns => view! {
                        <button class="primary start-ride" hidden=move || state.route.read().is_none() || state.ride_tab.get().is_some()
                            disabled=move || state.loading.get()
                            on:click=move |_| state.start_ride()><IconBike />"Start ride"</button>
                        <TurnsTab state=state />
                    }.into_any(),
                    SidebarTab::Data => view! { <DataTab state=state wasm_store=wasm_store /> }.into_any(),
                }}
            </div>
            <button class="back-to-map" on:click=move |_| state.sidebar_open.set(false)>
                <IconRoute />"Back to map"
            </button>
        </aside>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_duration_handles_seconds_minutes_hours_and_negatives() {
        assert_eq!(format_duration(-10), "0s");
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(59), "59s");
        assert_eq!(format_duration(60), "1m 00s");
        assert_eq!(format_duration(125), "2m 05s");
        assert_eq!(format_duration(3600), "1h 00m");
        assert_eq!(format_duration(3665), "1h 01m");
        assert_eq!(format_duration(36_000), "10h 00m");
    }

    #[test]
    fn format_distance_scales_meters_to_kilometers() {
        assert_eq!(format_distance(0), "0 m");
        assert_eq!(format_distance(999), "999 m");
        assert_eq!(format_distance(1000), "1.00 km");
        assert_eq!(format_distance(12_345), "12.35 km");
        assert_eq!(format_distance(100_000), "100.0 km");
        assert_eq!(format_distance(254_600), "254.6 km");
    }

    #[test]
    fn format_thousands_inserts_commas_and_preserves_sign() {
        assert_eq!(format_thousands(0), "0");
        assert_eq!(format_thousands(999), "999");
        assert_eq!(format_thousands(1000), "1,000");
        assert_eq!(format_thousands(12_345), "12,345");
        assert_eq!(format_thousands(1_234_567), "1,234,567");
        assert_eq!(format_thousands(-42_500), "-42,500");
    }
}
