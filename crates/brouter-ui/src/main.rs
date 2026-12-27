//! Entrypoint for the Leptos CSR WASM app.

mod api;
mod app;
mod components;
mod enrichment;
mod map_bridge;
mod parcours;
mod squadrats;
mod state;
mod wasm_engine;

use app::App;
use leptos::mount::mount_to_body;

fn main() {
    console_error_panic_hook::set_once();
    mount_to_body(App);
}
