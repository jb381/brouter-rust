//! Library root for the BRouter Leptos CSR Web UI (`brouter-ui`) and its dedicated
//! Web Worker routing engine (`brouter-worker`).

mod api;
mod app;
mod components;
mod enrichment;
mod last_used;
mod map_bridge;
mod parcours;
mod place_query;
mod round_trip;
mod route_cache;
mod squadrats;
mod state;
mod stop_names;
mod wasm_client;
mod wasm_engine;
mod worker_protocol;

/// Tells the startup script that a failure from here on is not a failed download.
#[cfg(target_arch = "wasm32")]
fn set_mounting(mounting: bool) {
    let _ = js_sys::Reflect::set(
        &js_sys::global(),
        &wasm_bindgen::JsValue::from_str("__brouterMounting"),
        &wasm_bindgen::JsValue::from_bool(mounting),
    );
}

/// Entrypoint for the main Leptos CSR Web UI (`brouter-ui`).
pub fn run_app() {
    console_error_panic_hook::set_once();
    // The static HTML shell paints while the WASM bundle downloads. Apply the loaded
    // stylesheets and remove it in the same task as mounting so there is no flash or
    // input interception; keeping them media="print" avoids fetching the web font early.
    // The shell goes last: if mounting panics, it still shows the error.
    #[cfg(target_arch = "wasm32")]
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        for id in ["boot-css-leaflet", "boot-css-app"] {
            if let Some(link) = doc.get_element_by_id(id) {
                let _ = link.set_attribute("media", "all");
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    set_mounting(true);
    leptos::mount::mount_to_body(app::App);
    #[cfg(target_arch = "wasm32")]
    {
        set_mounting(false);
        if let Some(shell) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id("boot-shell"))
        {
            shell.remove();
        }
    }
}

/// Entrypoint for the dedicated Web Worker (`brouter-worker`).
#[cfg(target_arch = "wasm32")]
pub fn run_worker() {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use wasm_bindgen::JsCast;
    use wasm_bindgen::closure::Closure;

    use crate::wasm_engine::{LocalExports, WasmRouterStore};
    use crate::worker_protocol::{RouteReply, WorkerRequest, WorkerResponse};

    const MAX_RETAINED_EXPORTS: usize = 128;
    const MAX_RETAINED_EXPORT_NODES: usize = 500_000;

    struct WorkerState {
        store: WasmRouterStore,
        next_export_id: u64,
        exports: VecDeque<(u64, usize, LocalExports)>,
        last_clear_epoch: u64,
    }

    impl WorkerState {
        fn new() -> Self {
            Self {
                store: WasmRouterStore::new(),
                next_export_id: 1,
                exports: VecDeque::new(),
                last_clear_epoch: 0,
            }
        }

        fn store_exports(&mut self, exp: LocalExports) -> u64 {
            let id = self.next_export_id;
            self.next_export_id = self.next_export_id.wrapping_add(1).max(1);
            let nodes = exp.node_count();
            self.exports.push_back((id, nodes, exp));
            loop {
                let total_nodes: usize = self.exports.iter().map(|(_, n, _)| *n).sum();
                if self.exports.len() <= MAX_RETAINED_EXPORTS
                    && (self.exports.len() <= 1 || total_nodes <= MAX_RETAINED_EXPORT_NODES)
                {
                    break;
                }
                self.exports.pop_front();
            }
            id
        }

        fn find_exports(&self, id: u64) -> Option<&LocalExports> {
            self.exports
                .iter()
                .find(|(k, _, _)| *k == id)
                .map(|(_, _, v)| v)
        }
    }

    fn post_response(scope: &web_sys::DedicatedWorkerGlobalScope, resp: &WorkerResponse) {
        if let Ok(json) = serde_json::to_string(resp) {
            let _ = scope.post_message(&wasm_bindgen::JsValue::from_str(&json));
        }
    }

    console_error_panic_hook::set_once();

    let Ok(scope) = js_sys::global().dyn_into::<web_sys::DedicatedWorkerGlobalScope>() else {
        return;
    };

    let state = Rc::new(RefCell::new(WorkerState::new()));
    let scope_for_msg = scope.clone();

    let onmessage = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
        move |ev: web_sys::MessageEvent| {
            let data = ev.data();
            let (header_str, transferred_buf) = if let Some(s) = data.as_string() {
                (s, None)
            } else {
                let header = js_sys::Reflect::get(&data, &wasm_bindgen::JsValue::from_str("header"))
                    .ok()
                    .and_then(|v| v.as_string());
                let buf = js_sys::Reflect::get(&data, &wasm_bindgen::JsValue::from_str("buffer"))
                    .ok()
                    .and_then(|v| v.dyn_into::<js_sys::ArrayBuffer>().ok());
                let Some(h) = header else {
                    return;
                };
                (h, buf)
            };

            let Ok(req) = serde_json::from_str::<WorkerRequest>(&header_str) else {
                return;
            };

            let mut st = state.borrow_mut();
            match req {
                WorkerRequest::InsertRd5 {
                    id,
                    filename,
                    upload_epoch,
                } => {
                    let result = if upload_epoch < st.last_clear_epoch {
                        Err("Upload was cancelled because local tiles were cleared.".to_owned())
                    } else {
                        match transferred_buf {
                            Some(array_buf) => {
                                let incoming_len = u64::from(array_buf.byte_length());
                                // Validate canonical filename and memory budget BEFORE allocating in WASM memory.
                                match st.store.validate_and_check_budget(&filename, incoming_len) {
                                    Ok(_) => {
                                        let bytes = js_sys::Uint8Array::new(&array_buf).to_vec();
                                        st.store.insert_rd5_with_reply(&filename, bytes)
                                    }
                                    Err(e) => Err(e),
                                }
                            }
                            None => {
                                Err(format!("missing transferred ArrayBuffer for `{filename}`"))
                            }
                        }
                    };
                    post_response(&scope_for_msg, &WorkerResponse::InsertRd5 { id, result });
                }
                WorkerRequest::RemoveSegment { id, name } => {
                    st.store.remove_segment(&name);
                    let segments = st.store.list_segments();
                    let total_bytes = st.store.total_segment_bytes();
                    post_response(
                        &scope_for_msg,
                        &WorkerResponse::Segments {
                            id,
                            segments,
                            total_bytes,
                        },
                    );
                }
                WorkerRequest::ClearSegments { id, upload_epoch } => {
                    st.last_clear_epoch = st.last_clear_epoch.max(upload_epoch);
                    st.store.clear_segments();
                    st.exports.clear();
                    post_response(
                        &scope_for_msg,
                        &WorkerResponse::Segments {
                            id,
                            segments: Vec::new(),
                            total_bytes: 0,
                        },
                    );
                }
                WorkerRequest::Route {
                    id,
                    waypoints,
                    nogos,
                    nogo_polygons,
                    profile_source,
                    overrides,
                    alternative_idx,
                    roundtrip,
                    preview,
                } => {
                    let result = st
                        .store
                        .route_local(
                            &waypoints,
                            &nogos,
                            &nogo_polygons,
                            &profile_source,
                            &overrides,
                            alternative_idx,
                            roundtrip,
                        )
                        .map(|bundle| {
                            let export_id = if preview {
                                0
                            } else {
                                st.store_exports(bundle.exports)
                            };
                            Box::new(RouteReply {
                                route: bundle.route,
                                export_id,
                                loop_waypoints: bundle.loop_waypoints,
                            })
                        });
                    post_response(&scope_for_msg, &WorkerResponse::Route { id, result });
                }
                WorkerRequest::Export {
                    id,
                    export_id,
                    format,
                    pois,
                    include_gpx_turns,
                } => {
                    let result = match st.find_exports(export_id) {
                        Some(exp) => Ok(exp.export_wire(format, &pois, include_gpx_turns)),
                        None => Err(
                            "Route export cache expired; recalculate the route to export again."
                                .to_owned(),
                        ),
                    };
                    post_response(&scope_for_msg, &WorkerResponse::Export { id, result });
                }
            }
        },
    );

    scope.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    onmessage.forget();

    post_response(&scope, &WorkerResponse::Ready);
}

/// No-op worker entrypoint on native targets (so `cargo clippy --all-targets` compiles cleanly).
#[cfg(not(target_arch = "wasm32"))]
pub fn run_worker() {}
