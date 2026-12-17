//! Collapsible tabbed sidebar matching BRouter-web's Profile / Waypoints / Turns / Data panels.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    ParamType, TagShare, append_pois_to_url, build_route_url, fetch_profile_source,
    reverse_waypoints, trigger_blob_download,
};
use crate::components::explore_panel::ExplorePanel;
use crate::components::icons::{
    BrandLogo, IconArrow, IconBan, IconBike, IconCar, IconClose, IconCompass, IconDatabase,
    IconDirections, IconDownload, IconFlag, IconFoot, IconLock, IconPanelLeft, IconPolygon,
    IconReverse, IconRoute, IconSettings,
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
    let bar_items = items.clone();
    view! {
        <div class="breakdown-block">
            <div class="breakdown-title">{title}</div>
            <div class="breakdown-bar" role="img" aria-label=title>
                {bar_items.into_iter().map(|it| {
                    let w = format!("{:.2}%", it.percent.max(0.5));
                    let style = format!("width:{w}; background:{};", it.color);
                    let tip = format!("{}: {:.1}% ({})", it.label, it.percent, format_distance(it.distance_m));
                    view! { <div class="breakdown-seg" style=style title=tip></div> }
                }).collect_view()}
            </div>
            <div class="breakdown-legend">
                {items.into_iter().map(|it| {
                    let dot_style = format!("background:{};", it.color);
                    view! {
                        <span class="breakdown-pill" title=format_distance(it.distance_m)>
                            <span class="breakdown-dot" style=dot_style></span>
                            <span>{format!("{} {:.0}%", it.label, it.percent)}</span>
                        </span>
                    }
                }).collect_view()}
            </div>
        </div>
    }
    .into_any()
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
    let scroll = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        let tab = active_tab();
        state.explore_section.track();
        if state.sidebar_open.get() && let Some(panel) = scroll.get() {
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
                    (SidebarTab::Waypoints, "Planner"),
                    (SidebarTab::Explore, "Explore"),
                    (SidebarTab::Parcours, "Parcours"),
                    (SidebarTab::Profile, "Profile"),
                    (SidebarTab::Turns, "Directions"),
                    (SidebarTab::Data, "Data"),
                ].into_iter().map(|(tab, name)| view! {
                    <button
                        class:current=move || state.sidebar_tab.get() == tab
                        aria-pressed=move || (state.sidebar_tab.get() == tab).to_string()
                        on:click=move |_| {
                            if state.sidebar_tab.get_untracked() != tab {
                                state.sidebar_tab.set(tab);
                            }
                        }
                    >
                        {match tab {
                            SidebarTab::Waypoints => view! { <IconRoute /> }.into_any(),
                            SidebarTab::Explore => view! { <IconCompass /> }.into_any(),
                            SidebarTab::Parcours => view! { <IconFlag /> }.into_any(),
                            SidebarTab::Profile => view! { <IconSettings /> }.into_any(),
                            SidebarTab::Turns => view! { <IconDirections /> }.into_any(),
                            SidebarTab::Data => view! { <IconDatabase /> }.into_any(),
                        }}
                        {name}
                        {(tab == SidebarTab::Parcours).then_some(move || {
                            let count = state.parcours_segments.read().len();
                            (count > 0).then(|| view! {
                                <span class="tab-count-badge">{count}</span>
                            })
                        })}
                        {(tab == SidebarTab::Explore).then_some(move || {
                            let count = state.pinned_pois.read().len();
                            (count > 0).then(|| view! {
                                <span class="tab-count-badge">{count}</span>
                            })
                        })}
                    </button>
                }).collect_view()}
            </nav>

            <div class="planner-heading">
                <h1>{move || match active_tab() {
                    SidebarTab::Waypoints => "Route planner",
                    SidebarTab::Explore if state.ride_tab.get().is_some() => "Along the route",
                    SidebarTab::Explore => "Explore & enrich",
                    SidebarTab::Parcours => "Parcours & race",
                    SidebarTab::Profile => "Routing profile",
                    SidebarTab::Turns => "Directions",
                    SidebarTab::Data => "Routing data",
                }}</h1>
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
                                                let pname = pm.name.clone();
                                                let pdesc = if pm.description.is_empty() { pm.name.clone() } else { pm.description.clone() };
                                                let default_val = pm.default_value;
                                                match pm.param_type {
                                                    ParamType::Boolean => {
                                                        let p_check = pname.clone();
                                                        let p_change = pname.clone();
                                                        view! {
                                                            <div class="param-item">
                                                                <label title=pdesc.clone()>{pm.name.clone()}</label>
                                                                <input
                                                                    type="checkbox"
                                                                    prop:checked=move || {
                                                                        state.param_overrides.get()
                                                                            .get(&p_check)
                                                                            .and_then(|s| s.parse::<f32>().ok())
                                                                            .unwrap_or(default_val) != 0.0
                                                                    }
                                                                    on:change=move |ev| {
                                                                        let checked = event_target_checked(&ev);
                                                                        let val = if checked { "1" } else { "0" }.to_owned();
                                                                        state.param_overrides.update(|m| {
                                                                            m.insert(p_change.clone(), val);
                                                                        });
                                                                    }
                                                                />
                                                            </div>
                                                        }.into_any()
                                                    }
                                                    ParamType::Number => {
                                                        let p_val = pname.clone();
                                                        let p_change = pname.clone();
                                                        view! {
                                                            <div class="param-item">
                                                                <label title=pdesc.clone()>{pm.name.clone()}</label>
                                                                <input
                                                                    type="number"
                                                                    step="any"
                                                                    prop:value=move || {
                                                                        state.param_overrides.get()
                                                                            .get(&p_val)
                                                                            .cloned()
                                                                            .unwrap_or_else(|| format!("{default_val}"))
                                                                    }
                                                                    on:change=move |ev| {
                                                                        let v = event_target_value(&ev);
                                                                        state.param_overrides.update(|m| {
                                                                            m.insert(p_change.clone(), v);
                                                                        });
                                                                    }
                                                                />
                                                            </div>
                                                        }.into_any()
                                                    }
                                                    ParamType::Choice { options } => {
                                                        let p_val = pname.clone();
                                                        let p_change = pname.clone();
                                                        let ui_default = if pname == "turnInstructionMode" {
                                                            "3".to_owned()
                                                        } else {
                                                            format!("{}", default_val as i32)
                                                        };
                                                        view! {
                                                            <div class="param-item">
                                                                <label title=pdesc.clone()>{pm.name.clone()}</label>
                                                                <select
                                                                    prop:value=move || {
                                                                        state.param_overrides.get()
                                                                            .get(&p_val)
                                                                            .cloned()
                                                                            .unwrap_or_else(|| ui_default.clone())
                                                                    }
                                                                    on:change=move |ev| {
                                                                        let v = event_target_value(&ev);
                                                                        state.param_overrides.update(|m| {
                                                                            m.insert(p_change.clone(), v);
                                                                        });
                                                                    }
                                                                >
                                                                    {options.into_iter().map(|(val, desc)| {
                                                                        let val_sel = val.clone();
                                                                        let p_opt = pname.clone();
                                                                        let opt_default = if pname == "turnInstructionMode" {
                                                                            "3".to_owned()
                                                                        } else {
                                                                            format!("{}", default_val as i32)
                                                                        };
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
                                                            </div>
                                                        }.into_any()
                                                    }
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
                            <div class="subcard">
                                <span class="field-title">"Routing profile"</span>
                                <ProfilePicker state=state />
                            </div>
                            <div class="subcard stops">
                                <div class="subcard-header">
                                    <span class="field-title">"Waypoints"</span>
                                    <div class="btn-row">
                                        <button
                                            title="Reverse route"
                                            disabled=move || state.waypoints.read().len() < 2 || state.active_leg.get().is_some()
                                            on:click=move |_| {
                                                state.push_history();
                                                state.waypoints.update(|v| reverse_waypoints(v));
                                            }
                                        ><IconReverse />"Reverse"</button>
                                        {move || {
                                            let is_locked = state.active_leg.get().is_some();
                                            let len = state.waypoints.read().len();
                                            if is_locked {
                                                (len > 2).then(|| view! {
                                                    <button class="clear-stops" on:click=move |_| {
                                                        state.push_history();
                                                        state.waypoints.update(|v| {
                                                            if v.len() > 2 {
                                                                let end = v.pop().unwrap();
                                                                v.truncate(1);
                                                                v.push(end);
                                                            }
                                                        });
                                                    }>"Clear vias"</button>
                                                }).into_any()
                                            } else {
                                                (len > 0).then(|| view! {
                                                    <button class="clear-stops" on:click=move |_| {
                                                        state.push_history();
                                                        state.waypoints.set(Vec::new());
                                                        state.error.set(None);
                                                    }>"Clear"</button>
                                                }).into_any()
                                            }
                                        }}
                                    </div>
                                </div>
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
                                                                title="Toggle direct beeline leg to next waypoint"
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
                                    if state.draw_mode.get() == DrawMode::Locked {
                                        "Pins are locked. Select Unlock on the map to move them."
                                    } else if state.active_leg.get().is_some() {
                                        "Endpoints are anchored to the mandatory parcours. Click the map or route to insert via-points."
                                    } else {
                                        match state.waypoints.read().len() {
                                            0 => "Search or click the map to set your start.",
                                            1 => "Choose your destination to calculate a route.",
                                            _ => "Click the route to add a stop. Drag a pin to move it.",
                                        }
                                    }
                                }}</p>
                            </div>
                            <div class="subcard">
                                <span class="field-title">"Route alternatives"</span>
                                <div class="nav-alt-group" role="group" aria-label="Alternative Route">
                                    {(0u8..=3).map(|idx| {
                                        let label = if idx == 0 { "Main route".to_owned() } else { format!("Alt {idx}") };
                                        view! {
                                            <button
                                                class="nav-alt-btn"
                                                class:active=move || state.alternative_idx.get() == idx
                                                on:click=move |_| state.alternative_idx.set(idx)
                                            >{label}</button>
                                        }
                                    }).collect_view()}
                                </div>
                            </div>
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
                            {move || state.route.get().map(|r| {
                                let wpts = state.waypoints.get();
                                let nogos = state.nogos.get();
                                let polys = state.nogo_polygons.get();
                                let prof = state.active_profile_name();
                                let ov = state.param_overrides.get();
                                let alt = state.alternative_idx.get();
                                let is_local = state.engine_backend.get() == EngineBackend::LocalWasm;
                                let pinned = state.pinned_pois.get();
                                let gpx_url = append_pois_to_url(
                                    build_route_url(&wpts, &nogos, &polys, &prof, &ov, alt, "gpx", 3),
                                    &pinned,
                                );
                                let json_url = append_pois_to_url(
                                    build_route_url(&wpts, &nogos, &polys, &prof, &ov, alt, "geojson", 3),
                                    &pinned,
                                );
                                let kml_url = append_pois_to_url(
                                    build_route_url(&wpts, &nogos, &polys, &prof, &ov, alt, "kml", 0),
                                    &pinned,
                                );
                                let csv_url = build_route_url(&wpts, &nogos, &polys, &prof, &ov, alt, "csv", 0);
                                let coords_fit = r.coords_json.clone();
                                let hw_shares = r.highway_breakdown.clone();
                                let sf_shares = r.surface_breakdown.clone();

                                view! {
                                    <div class="subcard route-summary">
                                        <div class="subcard-header">
                                            <span class="subcard-title">"Route summary"</span>
                                            <button on:click=move |_| {
                                                state.reveal_map();
                                                map_bridge::fit_route(&coords_fit);
                                            }>"Fit to map"</button>
                                        </div>
                                        <div class="stats-grid">
                                            <div class="stat-box">
                                                <div class="label">"Distance"</div>
                                                <div class="val">{format_distance(r.distance_m)}</div>
                                            </div>
                                            <div class="stat-box">
                                                <div class="label">"Travel time"</div>
                                                <div class="val">{format_duration(r.total_time_s)}</div>
                                            </div>
                                            <div class="stat-box">
                                                <div class="label">"Ascent"</div>
                                                <div class="val">{format!("+{} m", format_thousands(r.filtered_ascend_m))}</div>
                                            </div>
                                            <div class="stat-box">
                                                <div class="label">"Cost / energy"</div>
                                                <div class="val">{format!("{} · {:.2} kWh", format_thousands(r.cost), f64::from(r.total_energy_j) / 3_600_000.0)}</div>
                                            </div>
                                        </div>
                                        <BreakdownBar title="Road types" items=hw_shares />
                                        <BreakdownBar title="Surfaces" items=sf_shares />
                                        {if is_local {
                                            view! {
                                                <div class="download-grid">
                                                    <button class="btn-link" on:click=move |_| {
                                                        if let Some(exp) = state.local_exports.get_untracked() {
                                                            let pois = state.pinned_pois.get_untracked();
                                                            trigger_blob_download("route.gpx", "application/gpx+xml", &exp.gpx_with_pois(&pois));
                                                        }
                                                    }><IconDownload />"GPX"</button>
                                                    <button class="btn-link" on:click=move |_| {
                                                        if let Some(exp) = state.local_exports.get_untracked() {
                                                            let pois = state.pinned_pois.get_untracked();
                                                            trigger_blob_download("route.geojson", "application/geo+json", &exp.geojson_with_pois(&pois));
                                                        }
                                                    }><IconDownload />"GeoJSON"</button>
                                                    <button class="btn-link" on:click=move |_| {
                                                        if let Some(exp) = state.local_exports.get_untracked() {
                                                            let pois = state.pinned_pois.get_untracked();
                                                            trigger_blob_download("route.kml", "application/vnd.google-earth.kml+xml", &exp.kml_with_pois(&pois));
                                                        }
                                                    }><IconDownload />"KML"</button>
                                                    <button class="btn-link" on:click=move |_| {
                                                        if let Some(exp) = state.local_exports.get_untracked() {
                                                            trigger_blob_download("route.csv", "text/tab-separated-values", &exp.csv());
                                                        }
                                                    }><IconDownload />"CSV"</button>
                                                </div>
                                            }.into_any()
                                        } else {
                                            view! {
                                                <div class="download-grid">
                                                    <a class="btn-link" href=gpx_url download="route.gpx"><IconDownload />"GPX"</a>
                                                    <a class="btn-link" href=json_url download="route.geojson"><IconDownload />"GeoJSON"</a>
                                                    <a class="btn-link" href=kml_url download="route.kml"><IconDownload />"KML"</a>
                                                    <a class="btn-link" href=csv_url download="route.csv"><IconDownload />"CSV"</a>
                                                </div>
                                            }.into_any()
                                        }}
                                    </div>
                                }
                            })}
                            <button class="loop-card" hidden=move || state.route.read().is_some()
                                on:click=move |_| {
                                    state.draw_mode.set(DrawMode::Waypoint);
                                    state.roundtrip_open.set(true);
                                    state.reveal_map();
                                }
                            >
                                <strong>"Plan a round trip"</strong>
                                <span>"Generate a loop" <IconArrow /></span>
                            </button>
                        </div>
                    }.into_any(),

                    SidebarTab::Explore => view! { <ExplorePanel state=state /> }.into_any(),
                    SidebarTab::Parcours => view! { <ParcoursPanel state=state wasm_store=wasm_store /> }.into_any(),
                    SidebarTab::Turns => view! { <TurnsTab state=state /> }.into_any(),
                    SidebarTab::Data => view! { <DataTab state=state wasm_store=wasm_store /> }.into_any(),
                }}
            </div>
            <button class="back-to-map" on:click=move |_| state.sidebar_open.set(false)>
                <IconRoute />"Back to map"
            </button>
            <VersionFooter />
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
