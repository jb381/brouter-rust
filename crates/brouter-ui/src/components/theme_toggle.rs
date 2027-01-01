//! Button that switches between light and dark mode.
//! The theme itself is kept by the script in `index.html`, which sets it before the first paint.

use js_sys::{Function, Reflect};
use leptos::prelude::*;
use wasm_bindgen::{JsCast, JsValue};

use crate::components::icons::{IconMoon, IconSun};

fn is_dark() -> bool {
    document()
        .document_element()
        .and_then(|root| root.get_attribute("data-theme"))
        .is_some_and(|theme| theme == "dark")
}

fn toggle_theme() {
    let toggle = Reflect::get(&window(), &JsValue::from_str("__brouterToggleTheme"));
    if let Some(toggle) = toggle.ok().and_then(|f| f.dyn_into::<Function>().ok()) {
        let _ = toggle.call0(&JsValue::UNDEFINED);
    }
}

#[component]
pub fn ThemeToggle() -> impl IntoView {
    let dark = RwSignal::new(is_dark());
    // Also fires when the system or another tab changes the theme.
    let listener = window_event_listener_untyped("themechange", move |_| dark.set(is_dark()));
    on_cleanup(move || listener.remove());
    let label = move || if dark.get() { "Switch to light mode" } else { "Switch to dark mode" };

    view! {
        <button class="theme-toggle" title=label aria-label=label on:click=move |_| toggle_theme()>
            {move || if dark.get() { view! { <IconSun /> }.into_any() } else { view! { <IconMoon /> }.into_any() }}
        </button>
    }
}
