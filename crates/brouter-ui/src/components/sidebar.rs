//! Planner navigation, advanced tools and focused panels for use on the road.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::PointerEvent;

use crate::api::{ParamType, TagShare, fetch_profile_source, reverse_waypoints};
use crate::components::explore_panel::ExplorePanel;
use crate::components::export_panel::ExportPanel;
use crate::components::icons::{
    BrandLogo, IconArrow, IconBan, IconBike, IconCar, IconClose, IconCompass,
    IconDatabase, IconFlag, IconFoot, IconLoop, IconPanelLeft, IconPolygon,
    IconReverse, IconRoute, IconSettings,
};
use crate::components::instructions::DataTab;
use crate::components::parcours_panel::ParcoursPanel;
use crate::components::version_footer::VersionFooter;
use crate::components::waypoint_list::WaypointList;
use crate::map_bridge;
use crate::state::{DrawMode, EngineBackend, SidebarTab, UiState};
use crate::wasm_client::WasmRouterClient;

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

/// Plain words for OSM tag values that are hard to understand.
fn tag_name(value: &str) -> String {
    match value {
        "unspecified" => "unknown".to_owned(),
        "unclassified" => "minor road".to_owned(),
        "sett" => "flat cobbles".to_owned(),
        _ => value.replace(['_', ':'], " "),
    }
}

fn short_distance(meters: i32) -> String {
    if meters >= 1000 {
        format!("{:.1} km", f64::from(meters) / 1000.0)
    } else {
        format!("{meters} m")
    }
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
                    let tip = format!("{}: {:.1}% ({})", tag_name(&it.label), it.percent, short_distance(it.distance_m));
                    view! { <div class="breakdown-seg" style=style title=tip></div> }
                }).collect_view()}
            </div>
            // Safari hides a list without bullets from VoiceOver unless the role says so.
            <ul class="breakdown-legend" role="list">
                {items.into_iter().map(|it| {
                    let dot_style = format!("background:{};", it.color);
                    let distance = short_distance(it.distance_m);
                    let share = if it.percent < 1.0 {
                        "<1%".to_owned()
                    } else {
                        format!("{:.0}%", it.percent)
                    };
                    view! {
                        <li class="breakdown-item">
                            <span class="breakdown-dot" style=dot_style></span>
                            <span class="breakdown-name">{tag_name(&it.label)}</span>
                            <span>{distance}", "{share}</span>
                        </li>
                    }
                }).collect_view()}
            </ul>
        </div>
    }
    .into_any()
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
                        on:click=move |_| {
                            if state.alternative_idx.get_untracked() != idx {
                                state.alternative_idx.set(idx);
                            }
                        }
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
                    let mode = state.selected_profile.with(|sel| {
                        state.profiles.with(|profiles| {
                            profiles.iter().find(|p| p.name == *sel).map(|p| {
                                (p.valid_for_bikes, p.valid_for_cars, p.valid_for_foot)
                            })
                        })
                    });
                    match mode {
                        Some((true, _, _)) => view! { <IconBike /> }.into_any(),
                        Some((_, true, _)) => view! { <IconCar /> }.into_any(),
                        Some((_, _, true)) => view! { <IconFoot /> }.into_any(),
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
fn SidebarResizeHandle(
    width: RwSignal<Option<i32>>,
    panel: NodeRef<leptos::html::Aside>,
) -> impl IntoView {
    const MIN: i32 = 352;
    const MAX: i32 = 480;
    const STEP: i32 = 16;

    let default_width = RwSignal::new(MIN);
    let update_default_width = move || {
        if let Some(px) = web_sys::window().and_then(|win| win.inner_width().ok()?.as_f64()) {
            // Match the default responsive width in style.css.
            default_width.set((px * 0.28).round().clamp(f64::from(MIN), 388.0) as i32);
        }
    };
    update_default_width();
    let resize = window_event_listener(leptos::ev::resize, move |_| update_default_width());
    on_cleanup(move || resize.remove());

    let handle = NodeRef::<leptos::html::Div>::new();
    let drag = RwSignal::new(None::<(i32, i32, i32)>);
    let pending_width = StoredValue::new_local(None::<i32>);
    let raf_handle = StoredValue::new_local(None::<leptos::leptos_dom::helpers::AnimationFrameRequestHandle>);
    let set_width = move |px: i32| {
        let clamped = px.clamp(MIN, MAX);
        if width.try_get_untracked() != Some(Some(clamped)) {
            let _ = width.try_set(Some(clamped));
        }
    };
    let cancel_raf = move || {
        let _ = raf_handle.try_update_value(|h| {
            if let Some(handle) = h.take() {
                handle.cancel();
            }
        });
    };
    let finish_drag = move |ev: PointerEvent| {
        if drag.get_untracked().is_some_and(|(id, _, _)| id == ev.pointer_id()) {
            cancel_raf();
            if let Some(px) = pending_width.try_update_value(Option::take).flatten() {
                set_width(px);
            }
            drag.set(None);
        }
    };
    on_cleanup(move || {
        cancel_raf();
        let _ = pending_width.try_set_value(None);
    });

    view! {
        <div class="sidebar-resize" node_ref=handle role="separator" tabindex="0"
            class:dragging=move || drag.get().is_some()
            aria-label="Resize planner" aria-controls="planner" aria-orientation="vertical"
            aria-valuemin=MIN aria-valuemax=MAX
            aria-valuenow=move || width.get().unwrap_or_else(|| default_width.get())
            on:pointerdown=move |ev: PointerEvent| {
                if ev.is_primary() && ev.button() == 0
                    && let (Some(handle), Some(panel)) = (handle.get(), panel.get())
                    && handle.set_pointer_capture(ev.pointer_id()).is_ok()
                {
                    drag.set(Some((ev.pointer_id(), ev.client_x(), panel.offset_width())));
                }
            }
            on:pointermove=move |ev: PointerEvent| {
                if let Some((id, start_x, start_width)) = drag.get_untracked()
                    && ev.pointer_id() == id
                {
                    let next = (start_width + ev.client_x() - start_x).clamp(MIN, MAX);
                    let _ = pending_width.try_set_value(Some(next));
                    let has_raf = raf_handle.try_with_value(Option::is_some).unwrap_or(false);
                    if !has_raf {
                        if let Ok(handle) = request_animation_frame_with_handle(move || {
                            let _ = raf_handle.try_set_value(None);
                            if let Some(px) = pending_width.try_update_value(Option::take).flatten() {
                                set_width(px);
                            }
                        }) {
                            let _ = raf_handle.try_set_value(Some(handle));
                        } else {
                            let _ = pending_width.try_set_value(None);
                            set_width(next);
                        }
                    }
                }
            }
            on:pointerup=finish_drag
            on:pointercancel=finish_drag
            on:lostpointercapture=finish_drag
            on:keydown=move |ev| {
                let current = width.get_untracked().unwrap_or_else(|| default_width.get_untracked());
                let next = match ev.key().as_str() {
                    "ArrowLeft" => current - STEP,
                    "ArrowRight" => current + STEP,
                    "Home" => MIN,
                    "End" => MAX,
                    _ => return,
                };
                ev.prevent_default();
                cancel_raf();
                let _ = pending_width.try_set_value(None);
                set_width(next);
            }
        ></div>
    }
}

#[component]
pub fn Sidebar(
    state: UiState,
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
    close_ref: NodeRef<leptos::html::Button>,
    children: Children,
) -> impl IntoView {
    let panel = NodeRef::<leptos::html::Aside>::new();
    let width = RwSignal::new(None::<i32>);
    let include_gpx_turns = RwSignal::new(false);
    let edit_button = NodeRef::<leptos::html::Button>::new();
    // The panel is inert while the editor is open, which drops focus. Return it on close.
    Effect::watch(
        move || state.editor_open.get(),
        move |open, _, _| {
            if !open {
                request_animation_frame(move || {
                    if let Some(button) = edit_button.try_get_untracked().flatten() {
                        let _ = button.focus();
                    }
                });
            }
        },
        false,
    );
    let open_editor = move |_| {
        let name = state.active_profile_name();
        let seq = state.editor_seq.get_untracked() + 1;
        state.editor_seq.set(seq);
        state.editor_open.set(true);
        if state.engine_backend.get_untracked() == EngineBackend::LocalWasm
            && let Some(src) = wasm_client.with_value(|c| c.resolve_profile_source(&name))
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
        state.selected_profile.with(|sel| {
            state
                .profiles
                .with(|profiles| profiles.iter().find(|p| p.name == *sel).cloned())
        })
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
                    SidebarTab::Waypoints | SidebarTab::Explore | SidebarTab::More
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
        let _ = active_tab();
        state.explore_section.track();
        if state.sidebar_open.get()
            && let Some(panel) = scroll.get()
        {
            panel.set_scroll_top(0);
        }
    });

    view! {
        <aside id="planner" class="sidebar" node_ref=panel
            style=move || width.get().map(|px| format!("--planner-width: {px}px")).unwrap_or_default()
            class:ride-panel=move || state.ride_tab.get().is_some()
            class:sidebar-open=move || state.sidebar_open.get()
            on:keydown=move |ev| {
                if ev.key() == "Escape"
                    && !ev.default_prevented()
                    && state.sidebar_open.get_untracked()
                    && !state.editor_open.get_untracked()
                {
                    ev.prevent_default();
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
                    (SidebarTab::More, "More"),
                ].into_iter().map(|(tab, name)| {
                    let current = move || match state.sidebar_tab.get() {
                        SidebarTab::Waypoints | SidebarTab::Explore => state.sidebar_tab.get() == tab,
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
                    SidebarTab::Data => "Routing data",
                    SidebarTab::More => "More",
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
                                    <button class="primary" node_ref=edit_button on:click=open_editor>"Edit .brf"</button>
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
                                            {move || (!state.param_overrides.read().is_empty()).then(|| view! {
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
                                                                state.param_overrides.with(|m| {
                                                                    m.get(&p_read)
                                                                        .and_then(|s| s.parse::<f32>().ok())
                                                                        .unwrap_or(default_val)
                                                                        != 0.0
                                                                })
                                                            }
                                                            on:change=move |ev| {
                                                                set_val(if event_target_checked(&ev) { "1" } else { "0" }.to_owned());
                                                            }
                                                        />
                                                    }.into_any(),
                                                    ParamType::Number => {
                                                        let p_write_num = pname.clone();
                                                        view! {
                                                            <input
                                                                type="number"
                                                                step="any"
                                                                prop:value=move || {
                                                                    state.param_overrides.with(|m| {
                                                                        m.get(&p_read)
                                                                            .cloned()
                                                                            .unwrap_or_else(|| format!("{default_val}"))
                                                                    })
                                                                }
                                                                on:change=move |ev| {
                                                                    let raw = event_target_value(&ev);
                                                                    let trimmed = raw.trim();
                                                                    let valid = !trimmed.is_empty()
                                                                        && trimmed.parse::<f64>().is_ok_and(f64::is_finite);
                                                                    state.param_overrides.update(|m| {
                                                                        if valid {
                                                                            m.insert(p_write_num.clone(), trimmed.to_owned());
                                                                        } else {
                                                                            m.remove(&p_write_num);
                                                                        }
                                                                    });
                                                                }
                                                            />
                                                        }.into_any()
                                                    }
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
                                                                    state.param_overrides.with(|m| {
                                                                        m.get(&p_read)
                                                                            .cloned()
                                                                            .unwrap_or_else(|| ui_def_sel.clone())
                                                                    })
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
                                                                                state.param_overrides.with(|m| {
                                                                                    m.get(&p_opt)
                                                                                        .map(String::as_str)
                                                                                        .unwrap_or(opt_default.as_str())
                                                                                        == val_sel.as_str()
                                                                                })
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
                                let (leg_idx, from_name, to_name) = state.parcours_segments.with(|segs| {
                                    let leg_idx = segs.windows(2).position(|w| w[0].id == from_id && w[1].id == to_id)?;
                                    Some((leg_idx, segs[leg_idx].name.clone(), segs[leg_idx + 1].name.clone()))
                                })?;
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
                                <WaypointList state=state />
                                <p class="hint-sub">{move || {
                                    if state.active_leg.get().is_some() {
                                        "Endpoints are fixed to the parcours."
                                    } else {
                                        match state.waypoints.read().len() {
                                            0 => "Search or tap the map to start.",
                                            1 => "Search or tap the map for your destination.",
                                            _ => "Drag stops to reorder. Tap the route to add one.",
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
                                // Keep circles from existing permalinks removable.
                                <div class="subcard" hidden=move || state.nogos.read().is_empty()>
                                    <div class="subcard-header">
                                        <span class="subcard-title">
                                            {move || format!("Circles ({})", state.nogos.read().len())}
                                        </span>
                                        <button
                                            class="danger"
                                            on:click=move |_| {
                                                state.push_history();
                                                state.nogos.set(Vec::new());
                                            }
                                        >"Clear"</button>
                                    </div>
                                    <div class="wpt-list">
                                        {move || state.nogos.with(|nogos| nogos.iter().enumerate().map(|(i, n)| {
                                            let (lon, lat, radius) = (n.lon, n.lat, n.radius);
                                            view! {
                                                <div class="wpt-row nogo-row">
                                                    <button
                                                        class="wpt-jump"
                                                        on:click=move |_| {
                                                            state.reveal_map();
                                                            map_bridge::pan_to(lon, lat);
                                                        }
                                                    >
                                                        <span class="nogo-row-icon"><IconBan /></span>
                                                        <span class="mono">{format!("{lat:.4}, {lon:.4} ({radius:.0} m)")}</span>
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
                                            }
                                        }).collect_view())}
                                    </div>
                                </div>

                                <div class="subcard">
                                    <div class="subcard-header">
                                        <span class="subcard-title">
                                            {move || format!("Polygons ({})", state.nogo_polygons.read().len())}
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
                                    {move || state.nogo_polygons.with(|polys| {
                                        if polys.is_empty() {
                                            return view! {
                                                <p class="hint-sub">"Use the polygon tool to draw a custom boundary."</p>
                                            }.into_any();
                                        }
                                        view! {
                                            <div class="wpt-list">
                                                {polys.iter().enumerate().map(|(i, p)| {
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
                                    })}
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
                            {move || state.route.read().as_ref().filter(|_| !state.loading.get()).map(|r| view! {
                                <ExportPanel state=state wasm_client=wasm_client distance_m=r.distance_m include_gpx_turns=include_gpx_turns />
                            })}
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
                                <button on:click=move |_| state.sidebar_tab.set(SidebarTab::About)>
                                    <IconCompass />"About"<IconArrow />
                                </button>
                            </div>
                        </div>
                    }.into_any(),
                    SidebarTab::About => view! {
                        <div class="tab-section about-tab">
                            <BrandLogo />
                            <p>"Built with <3 by jb381"</p>
                            <VersionFooter />
                        </div>
                    }.into_any(),
                    SidebarTab::Explore => view! { <ExplorePanel state=state /> }.into_any(),
                    SidebarTab::Parcours => view! { <ParcoursPanel state=state wasm_client=wasm_client /> }.into_any(),
                    SidebarTab::Data => view! { <DataTab state=state wasm_client=wasm_client /> }.into_any(),
                }}
            </div>
            <button class="back-to-map" on:click=move |_| state.sidebar_open.set(false)>
                <IconRoute />"Back to map"
            </button>
            <SidebarResizeHandle width=width panel=panel />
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
