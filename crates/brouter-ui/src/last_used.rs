//! Remembers the last map area and profile in `localStorage` for visits without a link.
//! Blocked, full or broken storage only means that nothing is remembered.

use crate::api::{PermalinkState, format_permalink_hash, parse_permalink_hash};
use crate::wasm_engine::embedded_profile_source;

const VIEW_KEY: &str = "brouter_last_view";
const PROFILE_KEY: &str = "brouter_last_profile";

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn load(key: &str) -> Option<String> {
    storage()?.get_item(key).ok().flatten()
}

fn save(key: &str, value: &str) {
    if let Some(storage) = storage() {
        let _ = storage.set_item(key, value);
    }
}

/// The last map area as `(zoom, lat, lon)`.
pub fn view() -> Option<(u8, f64, f64)> {
    parse_permalink_hash(&load(VIEW_KEY)?).map_view
}

pub fn save_view(map_view: Option<(u8, f64, f64)>) {
    let link = PermalinkState { map_view, ..Default::default() };
    save(VIEW_KEY, &format_permalink_hash(&link));
}

/// The last profile chosen in the menu, unless it has been removed since.
pub fn profile() -> Option<String> {
    load(PROFILE_KEY).filter(|name| embedded_profile_source(name).is_some())
}

pub fn save_profile(name: &str) {
    save(PROFILE_KEY, name);
}
