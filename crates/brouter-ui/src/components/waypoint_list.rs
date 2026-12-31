//! Shared stop list for the route planner and the free-leg editor.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, PointerEvent};

use crate::components::icons::{IconChevronDown, IconChevronUp, IconLock};
use crate::components::search_box::SearchBox;
use crate::map_bridge;
use crate::state::UiState;

#[derive(Clone, Copy)]
struct Drag {
    pointer: i32,
    from: usize,
    // A finger on the name scrolls the list. It drags a stop only by its circle.
    grabbed: bool,
    x: i32,
    y: i32,
    moved: bool,
}

fn row_at(x: i32, y: i32) -> Option<usize> {
    document()
        .element_from_point(x as f32, y as f32)?
        .closest("[data-waypoint]")
        .ok()??
        .get_attribute("data-waypoint")?
        .parse()
        .ok()
}

// Keep scrolling a long list even while the pointer is stationary at its edge.
fn scroll_drag(drag: StoredValue<Option<Drag>>, target: RwSignal<Option<usize>>, panel: Element) {
    request_animation_frame(move || {
        let Some(active) = drag.try_get_value().flatten().filter(|d| d.moved) else {
            return;
        };
        let bounds = panel.get_bounding_client_rect();
        let y = f64::from(active.y);
        if f64::from(active.x) >= bounds.left() && f64::from(active.x) <= bounds.right() {
            let step = if y < bounds.top() + 32.0 {
                -7
            } else if y > bounds.bottom() - 32.0 {
                7
            } else {
                0
            };
            if step != 0 {
                panel.set_scroll_top(panel.scroll_top() + step);
                let next = row_at(active.x, active.y);
                if target.try_get_untracked().flatten() != next {
                    let _ = target.try_set(next);
                }
            }
        }
        scroll_drag(drag, target, panel);
    });
}

#[component]
pub fn WaypointList(
    state: UiState,
    #[prop(optional)] leg_number: Option<Signal<usize>>,
) -> impl IntoView {
    let drag = StoredValue::new(None::<Drag>);
    let source = RwSignal::new(None::<usize>);
    let target = RwSignal::new(None::<usize>);
    let leg = leg_number.is_some();
    let active_leg = Memo::new(move |_| state.active_leg.get());

    // Rebuilt whenever a stop changes. A race leg ends at a fixed point, and that row goes
    // after the field for new stops.
    let rows = move |after_field: bool| {
        drag.set_value(None);
        source.set(None);
        target.set(None);
        let points = state.waypoints.get();
        let len = points.len();
        let movable = state.movable_waypoints();
        let locked = active_leg.get().is_some();

        let start = move |ev: PointerEvent, from| {
            if !ev.is_primary() || ev.button() != 0 || drag.get_value().is_some() {
                return;
            }
            if let Some(button) = ev
                .current_target()
                .and_then(|el| el.dyn_into::<Element>().ok())
                && button.set_pointer_capture(ev.pointer_id()).is_ok()
            {
                drag.set_value(Some(Drag {
                    pointer: ev.pointer_id(),
                    from,
                    grabbed: ev.pointer_type() != "touch"
                        || ev
                            .target()
                            .and_then(|el| el.dyn_into::<Element>().ok())
                            .is_some_and(|el| el.matches(".wpt-dot").unwrap_or(false)),
                    x: ev.client_x(),
                    y: ev.client_y(),
                    moved: false,
                }));
            }
        };
        let update = move |ev: PointerEvent| {
            let Some(mut active) = drag.get_value().filter(|d| d.pointer == ev.pointer_id()) else {
                return;
            };
            let (x, y) = (ev.client_x(), ev.client_y());
            if !active.moved {
                if active.x.abs_diff(x).max(active.y.abs_diff(y)) < 5 {
                    return;
                }
                if !active.grabbed {
                    drag.set_value(None);
                    return;
                }
                active.moved = true;
                source.set(Some(active.from));
                if let Ok(Some(panel)) = document().query_selector("#planner .sidebar-scroll") {
                    scroll_drag(drag, target, panel);
                }
            }
            active.x = x;
            active.y = y;
            drag.set_value(Some(active));
            let next = row_at(x, y);
            if target.get_untracked() != next {
                target.set(next);
            }
        };
        let finish = move |ev: PointerEvent, commit: bool| {
            let Some(active) = drag.get_value().filter(|d| d.pointer == ev.pointer_id()) else {
                return;
            };
            drag.set_value(None);
            source.set(None);
            target.set(None);
            if commit && let Some(to) = row_at(ev.client_x(), ev.client_y()) {
                if active.moved {
                    state.move_waypoint(active.from, to);
                } else if to == active.from {
                    // Mobile browsers can suppress the click immediately after a swipe.
                    center_waypoint(state, to);
                }
            }
        };

        view! {
            <>
                {points.into_iter().enumerate().filter(|(i, _)| (locked && i + 1 == len) == after_field).map(|(i, wp)| {
                    let first = i == 0;
                    let last = i + 1 == len;
                    let fixed = locked && (first || last);
                    let can_move = movable.len() > 1 && movable.contains(&i);
                    let badge = if first { "A".to_string() } else if last { "B".to_string() } else { i.to_string() };
                    let precision = if leg { 4 } else { 5 };
                    let coords = StoredValue::new(format!("{:.precision$}, {:.precision$}", wp.lat, wp.lon));
                    let direct = wp.direct;
                    // A name can arrive later. It must not rebuild the list under a drag or the focus.
                    let name = Memo::new(move |_| {
                        state.stop_names.read().get(wp.lon, wp.lat).map(ToOwned::to_owned)
                    });
                    let spoken = Memo::new({
                        let badge = badge.clone();
                        move |_| format!("stop {badge}, {}", name.get().unwrap_or_else(|| coords.get_value()))
                    });
                    let jump_hint = if can_move { "Drag to reorder or tap to center the map" } else { "Center map on stop" };
                    let (start_idx, end_idx) = (movable.start, movable.end);
                    let move_stop = move |to: usize, event: web_sys::MouseEvent| {
                        state.move_waypoint(i, to);
                        if event.detail() == 0 {
                            focus_moved_stop(to, to < i, to == start_idx || to + 1 == end_idx);
                        }
                    };
                    view! {
                        <div class=if leg { "leg-wpt-row" } else { "wpt-row" }
                            class:locked=fixed data-waypoint=i
                            class:wpt-dragging=move || source.get() == Some(i)
                            data-drop=move || match (source.get(), target.get()) {
                                (Some(from), Some(to)) if can_move && to == i && from != to =>
                                    Some(if from < to { "after" } else { "before" }),
                                _ => None,
                            }
                        >
                            <button class="wpt-jump" class:reorderable=can_move
                                title=move || match name.get() {
                                    Some(name) => format!("{name}\n{}\n{jump_hint}", coords.get_value()),
                                    None => jump_hint.to_owned(),
                                }
                                on:pointerdown=move |ev| if can_move { start(ev, i); }
                                on:pointermove=update
                                on:pointerup=move |ev| finish(ev, true)
                                on:pointercancel=move |ev| finish(ev, false)
                                on:lostpointercapture=move |ev| finish(ev, false)
                                // The planner may have closed on pointerup. Don't send a
                                // synthetic click to the map now underneath the finger.
                                on:touchend=move |ev| {
                                    if can_move && ev.cancelable() {
                                        ev.prevent_default();
                                    }
                                }
                                on:click=move |ev| {
                                    // Keyboard activation and fixed points have no drag gesture.
                                    if ev.detail() == 0 || !can_move {
                                        center_waypoint(state, i);
                                    }
                                }
                            >
                                {if let Some(number) = leg_number.filter(|_| first || last) {
                                    view! {
                                        <span class=if first { "leg-anchor-pill start" } else { "leg-anchor-pill end" }>
                                            <IconLock />
                                            <span>{move || {
                                                let number = number.get();
                                                if first { format!("P{number} End") } else { format!("P{} Start", number + 1) }
                                            }}</span>
                                        </span>
                                    }.into_any()
                                } else {
                                    view! {
                                        <span class="wpt-dot" class:start=first class:end=last && !first class:via=!first && !last>{badge}</span>
                                    }.into_any()
                                }}
                                {move || match name.get() {
                                    Some(name) => view! { <span class="wpt-name">{name}</span> }.into_any(),
                                    None => view! { <span class="mono">{coords.get_value()}</span> }.into_any(),
                                }}
                            </button>
                            {(!last).then(|| view! {
                                <button class="wpt-direct-btn" class:active=direct aria-pressed=direct.to_string()
                                    title=if direct {
                                        "Straight line to the next stop. Click to follow roads and paths."
                                    } else {
                                        "Follows roads and paths to the next stop. Click for a straight line."
                                    }
                                    on:click=move |_| {
                                        state.push_history();
                                        state.waypoints.update(|list| {
                                            if let Some(w) = list.get_mut(i) {
                                                w.direct = !direct;
                                            }
                                        });
                                    }
                                >{if direct { "Direct" } else { "Route" }}</button>
                            })}
                            {can_move.then(|| view! {
                                <span class="wpt-move">
                                    <button class="move-up" title="Move stop up" aria-label=move || format!("Move {} up", spoken.get())
                                        disabled=i == start_idx
                                        on:click=move |ev| move_stop(i.saturating_sub(1), ev)>
                                        <IconChevronUp />
                                    </button>
                                    <button class="move-down" title="Move stop down" aria-label=move || format!("Move {} down", spoken.get())
                                        disabled=i + 1 == end_idx
                                        on:click=move |ev| move_stop(i + 1, ev)>
                                        <IconChevronDown />
                                    </button>
                                </span>
                            })}
                            {(!fixed).then(|| view! {
                                <button class="icon-del" title="Remove stop"
                                    aria-label=move || format!("Remove {}", spoken.get())
                                    on:click=move |_| {
                                        state.push_history();
                                        state.waypoints.update(|list| {
                                            if i < list.len() {
                                                list.remove(i);
                                            }
                                        });
                                    }
                                >"×"</button>
                            })}
                            {(fixed && !leg).then(|| view! {
                                <span class="wpt-lock-icon" title="Anchored to mandatory parcours"><IconLock /></span>
                            })}
                        </div>
                    }
                }).collect_view()}
            </>
        }
    };

    let empty = Memo::new(move |_| state.waypoints.read().is_empty());
    // The fields stay when the stops change, so typed text and open results are not lost.
    // Opening or leaving a race leg starts with new ones.
    move || {
        let locked = active_leg.get().is_some();
        let next = Memo::new(move |_| if !locked && state.waypoints.read().len() < 2 { "B" } else { "+" });
        view! {
            <div class=if leg { "leg-wpt-list" } else { "wpt-list" }>
                {move || rows(false)}
                {move || (!locked && empty.get()).then(|| view! { <SearchBox state=state stop="A" /> })}
                <SearchBox state=state stop=next />
                {locked.then_some(move || rows(true))}
            </div>
        }
    }
}

fn center_waypoint(state: UiState, index: usize) {
    if let Some(point) = state.waypoints.read_untracked().get(index) {
        state.reveal_map();
        map_bridge::pan_to(point.lon, point.lat);
    }
}

// The list is rebuilt after a move. Keep keyboard focus on the same stop.
fn focus_moved_stop(to: usize, up: bool, at_edge: bool) {
    request_animation_frame(move || {
        let button = if at_edge {
            "button:enabled"
        } else if up {
            ".move-up"
        } else {
            ".move-down"
        };
        let selector = format!("[data-waypoint='{to}'] .wpt-move {button}");
        if let Ok(Some(button)) = document().query_selector(&selector)
            && let Ok(button) = button.dyn_into::<web_sys::HtmlElement>()
        {
            let _ = button.focus();
        }
    });
}
