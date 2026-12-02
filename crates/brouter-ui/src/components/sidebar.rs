//! Collapsible right-hand tabbed sidebar matching BRouter-web's Profile / Waypoints / Turns / Data panels.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{ParamType, build_route_url, fetch_profile_source};
use crate::components::icons::{IconBan, IconClose, IconDownload, IconReverse};
use crate::components::instructions::{DataTab, TurnsTab};
use crate::map_bridge;
use crate::state::{SidebarTab, UiState};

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
pub fn Sidebar(state: UiState) -> impl IntoView {
    let open_editor = move |_| {
        let name = state.active_profile_name();
        let seq = state.editor_seq.get_untracked() + 1;
        state.editor_seq.set(seq);
        state.editor_open.set(true);
        state.editor_status.set(Some("Loading profile...".into()));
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

    view! {
        <aside class="sidebar" class:sidebar-open=move || state.sidebar_open.get()>
            <div class="sidebar-tabs">
                <button
                    class:active-tab=move || state.sidebar_tab.get() == SidebarTab::Profile
                    on:click=move |_| state.sidebar_tab.set(SidebarTab::Profile)
                >"Profile"</button>
                <button
                    class:active-tab=move || state.sidebar_tab.get() == SidebarTab::Waypoints
                    on:click=move |_| state.sidebar_tab.set(SidebarTab::Waypoints)
                >{move || format!("Points ({})", state.waypoints.get().len())}</button>
                <button
                    class:active-tab=move || state.sidebar_tab.get() == SidebarTab::Turns
                    on:click=move |_| state.sidebar_tab.set(SidebarTab::Turns)
                >{move || match state.route.get() {
                    Some(r) => format!("Turns ({})", r.voice_hints.len()),
                    None => "Turns".to_owned(),
                }}</button>
                <button
                    class:active-tab=move || state.sidebar_tab.get() == SidebarTab::Data
                    on:click=move |_| state.sidebar_tab.set(SidebarTab::Data)
                >"Data"</button>
                <button
                    class="sidebar-close-btn"
                    title="Hide side panel"
                    on:click=move |_| {
                        state.sidebar_open.set(false);
                        map_bridge::invalidate_size();
                    }
                ><IconClose /></button>
            </div>

            <div class="sidebar-scroll">
                {move || state.error.get().map(|err| view! {
                    <div class="error-banner">{err}</div>
                })}

                {move || match state.sidebar_tab.get() {
                    SidebarTab::Profile => view! {
                        <div class="tab-section">
                            <div class="subcard">
                                <div class="subcard-header">
                                    <span class="subcard-title">"Custom Profile Script"</span>
                                    <button class="primary" on:click=open_editor>"Edit .brf"</button>
                                </div>
                                <div class="btn-row mobile-alt-row">
                                    {(0u8..=3).map(|idx| {
                                        let label = if idx == 0 { "Original".to_owned() } else { format!("Alt {idx}") };
                                        view! {
                                            <button
                                                class:primary=move || state.alternative_idx.get() == idx
                                                on:click=move |_| state.alternative_idx.set(idx)
                                            >{label}</button>
                                        }
                                    }).collect_view()}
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
                                            {move || format!("Using built-in profile \"{}.brf\". Tweak parameters below or edit the full .brf script.", state.selected_profile.get())}
                                        </p>
                                    }.into_any(),
                                }}
                            </div>

                            {move || state.route.get().map(|r| {
                                let wpts = state.waypoints.get();
                                let nogos = state.nogos.get();
                                let prof = state.active_profile_name();
                                let ov = state.param_overrides.get();
                                let alt = state.alternative_idx.get();
                                let gpx_url = build_route_url(&wpts, &nogos, &prof, &ov, alt, "gpx", 3);
                                let json_url = build_route_url(&wpts, &nogos, &prof, &ov, alt, "geojson", 3);
                                let kml_url = build_route_url(&wpts, &nogos, &prof, &ov, alt, "kml", 0);
                                let csv_url = build_route_url(&wpts, &nogos, &prof, &ov, alt, "csv", 0);
                                let coords_fit = r.coords_json.clone();

                                view! {
                                    <div class="subcard">
                                        <div class="subcard-header">
                                            <span class="subcard-title">"Route Summary"</span>
                                            <button on:click=move |_| map_bridge::fit_route(&coords_fit)>"Fit Map"</button>
                                        </div>
                                        <div class="stats-grid">
                                            <div class="stat-box">
                                                <div class="label">"Distance"</div>
                                                <div class="val">{format_distance(r.distance_m)}</div>
                                            </div>
                                            <div class="stat-box">
                                                <div class="label">"Travel Time"</div>
                                                <div class="val">{format_duration(r.total_time_s)}</div>
                                            </div>
                                            <div class="stat-box">
                                                <div class="label">"Filtered Ascent"</div>
                                                <div class="val">{format!("+{} m", format_thousands(r.filtered_ascend_m))}</div>
                                            </div>
                                            <div class="stat-box">
                                                <div class="label">"Cost / Energy"</div>
                                                <div class="val">{format!("{} · {:.2} kWh", format_thousands(r.cost), f64::from(r.total_energy_j) / 3_600_000.0)}</div>
                                            </div>
                                        </div>
                                        <div class="btn-row">
                                            <a class="btn-link" href=gpx_url download="route.gpx"><IconDownload />"GPX"</a>
                                            <a class="btn-link" href=json_url download="route.geojson"><IconDownload />"GeoJSON"</a>
                                            <a class="btn-link" href=kml_url download="route.kml"><IconDownload />"KML"</a>
                                            <a class="btn-link" href=csv_url download="route.csv"><IconDownload />"CSV"</a>
                                        </div>
                                    </div>
                                }
                            })}

                            {move || active_meta().filter(|m| !m.params.is_empty()).map(|meta| {
                                view! {
                                    <div class="subcard">
                                        <div class="subcard-header">
                                            <span class="subcard-title">"Profile Parameters"</span>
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
                        <div class="tab-section">
                            <div class="subcard">
                                <div class="subcard-header">
                                    <span class="subcard-title">
                                        {move || format!("Waypoints ({})", state.waypoints.get().len())}
                                    </span>
                                    <div class="btn-row">
                                        <button on:click=move |_| state.waypoints.update(|v| v.reverse())>
                                            <IconReverse />
                                            <span>"Reverse"</span>
                                        </button>
                                        <button
                                            class="danger"
                                            on:click=move |_| {
                                                state.waypoints.set(Vec::new());
                                                state.route.set(None);
                                                state.error.set(None);
                                            }
                                        >"Clear"</button>
                                    </div>
                                </div>
                                {move || {
                                    let wpts = state.waypoints.get();
                                    if wpts.is_empty() {
                                        return view! {
                                            <p class="hint-sub">"Click anywhere on the map to place Start (A), Via, and Destination (B) markers."</p>
                                        }.into_any();
                                    }
                                    let len = wpts.len();
                                    view! {
                                        <div class="wpt-list">
                                            {wpts.into_iter().enumerate().map(|(i, wp)| {
                                                let (tag, badge_cls) = if i == 0 {
                                                    ("A".to_owned(), "wpt-dot start")
                                                } else if i + 1 == len {
                                                    ("B".to_owned(), "wpt-dot end")
                                                } else {
                                                    (format!("{i}"), "wpt-dot via")
                                                };
                                                view! {
                                                    <div class="wpt-row">
                                                        <button
                                                            class="wpt-jump"
                                                            title="Center map on waypoint"
                                                            on:click=move |_| map_bridge::pan_to(wp.lon, wp.lat)
                                                        >
                                                            <span class=badge_cls>{tag}</span>
                                                            <span class="mono">{format!("{:.5}, {:.5}", wp.lon, wp.lat)}</span>
                                                        </button>
                                                        <button
                                                            class="icon-del"
                                                            title="Remove waypoint"
                                                            on:click=move |_| {
                                                                state.waypoints.update(|list| {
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

                            <div class="subcard">
                                <div class="subcard-header">
                                    <span class="subcard-title">
                                        {move || format!("No-Go Areas ({})", state.nogos.get().len())}
                                    </span>
                                    <button
                                        class="danger"
                                        on:click=move |_| state.nogos.set(Vec::new())
                                    >"Clear Nogos"</button>
                                </div>
                                <div class="param-item" style="margin-bottom:6px;">
                                    <label>"Default nogo radius (m)"</label>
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
                                            <p class="hint-sub">"Select the No-Go Circle tool on the left map toolbar to place avoidance zones."</p>
                                        }.into_any();
                                    }
                                    view! {
                                        <div class="wpt-list">
                                            {nogos.into_iter().enumerate().map(|(i, n)| view! {
                                                <div class="wpt-row nogo-row">
                                                    <button
                                                        class="wpt-jump"
                                                        on:click=move |_| map_bridge::pan_to(n.lon, n.lat)
                                                    >
                                                        <span class="nogo-row-icon"><IconBan /></span>
                                                        <span class="mono">{format!("{:.4}, {:.4} ({:.0} m)", n.lon, n.lat, n.radius)}</span>
                                                    </button>
                                                    <button
                                                        class="icon-del"
                                                        title="Remove nogo"
                                                        on:click=move |_| {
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
                        </div>
                    }.into_any(),

                    SidebarTab::Turns => view! { <TurnsTab state=state /> }.into_any(),
                    SidebarTab::Data => view! { <DataTab state=state /> }.into_any(),
                }}
            </div>
        </aside>
    }
}
