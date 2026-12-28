//! Main-thread async client for the dedicated `brouter-worker` Web Worker with:
//! - Lazy worker boot (zero cold-boot overhead for Server API users)
//! - Zero-copy transferable `ArrayBuffer` `.rd5` uploads
//! - Single-slot latest-wins route coalescing so rapid waypoint drags never pile up stale routes
//! - Graceful fallback to inline `WasmRouterStore` if Web Workers are unavailable or fail to initialize

use std::cell::RefCell;
use std::collections::HashMap;
#[cfg(target_arch = "wasm32")]
use std::future::Future;
#[cfg(target_arch = "wasm32")]
use std::pin::Pin;
use std::rc::Rc;
#[cfg(target_arch = "wasm32")]
use std::task::{Context, Poll, Waker};

use brouter_core::OutputFormat;
use leptos::prelude::{GetUntracked, Set};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::{
    ComputedRoute, NogoCircle, NogoPolygon, SegmentInfo, WaypointPt, fetch_profile_source,
};
use crate::enrichment::PinnedPoi;
use crate::state::{EngineBackend, UiState};
use crate::wasm_engine::{LocalExports, WasmRouterStore, embedded_profile_source};
use crate::worker_protocol::InsertRd5Reply;

#[cfg(target_arch = "wasm32")]
use crate::worker_protocol::{
    ExportFormatWire, ExportPoi, RouteReply, WorkerRequest, WorkerResponse,
};

/// Handle to a lazily formatted local WASM route export (either stored in the worker or inline fallback).
#[derive(Debug, Clone)]
pub enum LocalExportHandle {
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    Worker { session: u64, export_id: u64 },
    Inline(LocalExports),
}

/// Result of a local route/roundtrip RPC.
#[derive(Debug, Clone)]
pub struct LocalRouteResult {
    pub route: ComputedRoute,
    pub exports: LocalExportHandle,
    pub loop_waypoints: Option<Vec<WaypointPt>>,
}

/// Outcome of an interactive route request that may be superseded by a newer drag/edit.
#[derive(Debug, Clone)]
pub enum RouteCallOutcome {
    Completed(Result<Box<LocalRouteResult>, String>),
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct LocalRouteArgs {
    pub waypoints: Vec<WaypointPt>,
    pub nogos: Vec<NogoCircle>,
    pub nogo_polygons: Vec<NogoPolygon>,
    pub profile_source: String,
    pub overrides: HashMap<String, String>,
    pub alternative_idx: u8,
    pub roundtrip: Option<(f64, f64, usize)>,
}

/// Minimal zero-dependency single-threaded oneshot channel for bridging Worker callbacks to `async`.
#[cfg(target_arch = "wasm32")]
struct OneShotState<T> {
    value: Option<T>,
    waker: Option<Waker>,
}

#[cfg(target_arch = "wasm32")]
struct OneShotSender<T>(Rc<RefCell<OneShotState<T>>>);

#[cfg(target_arch = "wasm32")]
impl<T> OneShotSender<T> {
    fn send(self, val: T) {
        let mut st = self.0.borrow_mut();
        st.value = Some(val);
        if let Some(w) = st.waker.take() {
            w.wake();
        }
    }
}

#[cfg(target_arch = "wasm32")]
struct OneShotReceiver<T>(Rc<RefCell<OneShotState<T>>>);

#[cfg(target_arch = "wasm32")]
impl<T> Future for OneShotReceiver<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut st = self.0.borrow_mut();
        if let Some(val) = st.value.take() {
            Poll::Ready(val)
        } else {
            st.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn oneshot<T>() -> (OneShotSender<T>, OneShotReceiver<T>) {
    let shared = Rc::new(RefCell::new(OneShotState {
        value: None,
        waker: None,
    }));
    (OneShotSender(Rc::clone(&shared)), OneShotReceiver(shared))
}

#[cfg(target_arch = "wasm32")]
struct WorkerHandle {
    worker: web_sys::Worker,
    _onmessage: wasm_bindgen::closure::Closure<dyn FnMut(web_sys::MessageEvent)>,
    _onerror: wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
}

#[cfg(target_arch = "wasm32")]
impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.worker.set_onmessage(None);
        self.worker.set_onerror(None);
        self.worker.terminate();
    }
}

#[cfg(target_arch = "wasm32")]
enum BackendState {
    Uninitialized,
    Starting {
        handle: WorkerHandle,
        waiters: Vec<OneShotSender<bool>>,
    },
    Ready {
        handle: WorkerHandle,
    },
    Fallback(WasmRouterStore),
}

#[cfg(target_arch = "wasm32")]
enum PendingReply {
    InsertRd5(OneShotSender<Result<InsertRd5Reply, String>>),
    Segments(OneShotSender<(Vec<SegmentInfo>, u64)>),
    Route(OneShotSender<RouteCallOutcome>),
    Export(OneShotSender<Result<String, String>>),
}

#[cfg(target_arch = "wasm32")]
struct QueuedRoute {
    args: LocalRouteArgs,
    tx: OneShotSender<RouteCallOutcome>,
}

struct ClientInner {
    profile_sources: HashMap<String, String>,
    #[cfg(target_arch = "wasm32")]
    next_id: u64,
    /// Monotonic worker session id so restored export handles from a terminated worker
    /// can never resolve against a fresh worker's reused export ids.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    session_id: u64,
    /// Latest clear-tiles upload epoch, used to reject superseded uploads in inline fallback.
    clear_epoch: u64,
    /// Optional UI callback invoked when an already-ready worker fails mid-session.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    failure_callback: Option<Rc<dyn Fn(String)>>,
    #[cfg(target_arch = "wasm32")]
    backend: BackendState,
    #[cfg(target_arch = "wasm32")]
    pending: HashMap<u64, PendingReply>,
    #[cfg(target_arch = "wasm32")]
    in_flight_interactive_route: Option<u64>,
    #[cfg(target_arch = "wasm32")]
    queued_interactive_route: Option<QueuedRoute>,
    #[cfg(not(target_arch = "wasm32"))]
    fallback_store: WasmRouterStore,
}

/// Async client managing communication with `brouter-worker` (or inline fallback).
/// Cheaply `Clone`d across Leptos components and callbacks.
#[derive(Clone)]
pub struct WasmRouterClient {
    inner: Rc<RefCell<ClientInner>>,
}

impl Default for WasmRouterClient {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmRouterClient {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(ClientInner {
                profile_sources: HashMap::new(),
                #[cfg(target_arch = "wasm32")]
                next_id: 1,
                session_id: 0,
                clear_epoch: 0,
                failure_callback: None,
                #[cfg(target_arch = "wasm32")]
                backend: BackendState::Uninitialized,
                #[cfg(target_arch = "wasm32")]
                pending: HashMap::new(),
                #[cfg(target_arch = "wasm32")]
                in_flight_interactive_route: None,
                #[cfg(target_arch = "wasm32")]
                queued_interactive_route: None,
                #[cfg(not(target_arch = "wasm32"))]
                fallback_store: WasmRouterStore::new(),
            })),
        }
    }

    /// Registers a callback invoked when an already-initialized worker crashes mid-session
    /// (used by the UI to clear stale tile/export state).
    pub fn set_failure_callback(&self, cb: impl Fn(String) + 'static) {
        self.inner.borrow_mut().failure_callback = Some(Rc::new(cb));
    }

    /// Caches a fetched or custom `.brf` profile source for offline reuse.
    pub fn cache_profile_source(&self, name: impl Into<String>, source: String) {
        self.inner
            .borrow_mut()
            .profile_sources
            .insert(name.into(), source);
    }

    /// Resolves a profile source from the in-memory cache or embedded built-in profiles.
    pub fn resolve_profile_source(&self, name: &str) -> Option<String> {
        let inner = self.inner.borrow();
        inner
            .profile_sources
            .get(name)
            .cloned()
            .or_else(|| embedded_profile_source(name).map(ToOwned::to_owned))
    }

    /// Resolves a profile's `.brf` source from the local cache or embedded built-ins,
    /// falling back to fetching and caching it from the server.
    pub async fn resolve_or_fetch_profile_source(&self, prof: &str) -> Result<String, String> {
        if let Some(cached) = self.resolve_profile_source(prof) {
            return Ok(cached);
        }
        match fetch_profile_source(prof).await {
            Ok(src) => {
                self.cache_profile_source(prof.to_owned(), src.clone());
                Ok(src)
            }
            Err(e) => Err(format!(
                "Profile `{prof}` is not embedded for offline WASM mode and could not be fetched ({e}). Switch to one of the built-in profiles in the planner."
            )),
        }
    }

    /// Cancels any queued (not yet started) interactive route request so stale drags never run.
    pub fn cancel_queued_route(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            let queued = self.inner.borrow_mut().queued_interactive_route.take();
            if let Some(q) = queued {
                q.tx.send(RouteCallOutcome::Cancelled);
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn next_req_id(inner: &mut ClientInner) -> u64 {
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1).max(1);
        id
    }

    /// Lazily boots the Web Worker; returns `true` if Worker is ready, `false` if inline fallback is active.
    #[cfg(target_arch = "wasm32")]
    async fn ensure_backend(&self) -> bool {
        use wasm_bindgen::JsCast;
        use wasm_bindgen::closure::Closure;

        let waiter = {
            let mut inner = self.inner.borrow_mut();
            match &mut inner.backend {
                BackendState::Ready { .. } => return true,
                BackendState::Fallback(_) => return false,
                BackendState::Starting { waiters, .. } => {
                    let (tx, rx) = oneshot();
                    waiters.push(tx);
                    Some(rx)
                }
                BackendState::Uninitialized => match web_sys::Worker::new("/worker-loader.js") {
                    Ok(worker) => {
                        let weak_msg = Rc::downgrade(&self.inner);
                        let onmessage = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
                            move |ev: web_sys::MessageEvent| {
                                let Some(rc) = weak_msg.upgrade() else {
                                    return;
                                };
                                let Some(text) = ev.data().as_string() else {
                                    return;
                                };
                                let Ok(resp) = serde_json::from_str::<WorkerResponse>(&text) else {
                                    return;
                                };
                                handle_worker_response(&rc, resp);
                            },
                        );

                        let weak_err = Rc::downgrade(&self.inner);
                        let onerror = Closure::<dyn FnMut(web_sys::Event)>::new(
                            move |ev: web_sys::Event| {
                                ev.prevent_default();
                                let Some(rc) = weak_err.upgrade() else {
                                    return;
                                };
                                // Script-load failures fire a plain Event without `.message`,
                                // while runtime errors fire an ErrorEvent. Handle both safely.
                                let detail = ev
                                    .dyn_into::<web_sys::ErrorEvent>()
                                    .ok()
                                    .map(|err| err.message())
                                    .filter(|msg| !msg.is_empty())
                                    .unwrap_or_else(|| "Web Worker error".to_owned());
                                handle_worker_failure(&rc, &detail);
                            },
                        );

                        worker.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
                        worker.set_onerror(Some(onerror.as_ref().unchecked_ref()));

                        let (tx, rx) = oneshot();
                        inner.session_id = inner.session_id.wrapping_add(1).max(1);
                        let session = inner.session_id;
                        inner.backend = BackendState::Starting {
                            handle: WorkerHandle {
                                worker,
                                _onmessage: onmessage,
                                _onerror: onerror,
                            },
                            waiters: vec![tx],
                        };
                        // Guard against a worker that neither posts Ready nor fires an error.
                        let weak_timeout = Rc::downgrade(&self.inner);
                        spawn_local(async move {
                            sleep_ms(10_000).await;
                            if let Some(rc) = weak_timeout.upgrade() {
                                let still_starting = {
                                    let inner = rc.borrow();
                                    inner.session_id == session
                                        && matches!(&inner.backend, BackendState::Starting { .. })
                                };
                                if still_starting {
                                    handle_worker_failure(&rc, "Web Worker startup timed out");
                                }
                            }
                        });
                        Some(rx)
                    }
                    Err(_) => {
                        inner.backend = BackendState::Fallback(WasmRouterStore::new());
                        None
                    }
                },
            }
        };

        match waiter {
            Some(rx) => rx.await,
            None => false,
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn post_json(worker: &web_sys::Worker, req: &WorkerRequest) -> Result<(), String> {
        let json = serde_json::to_string(req).map_err(|e| format!("worker serialize error: {e}"))?;
        worker
            .post_message(&wasm_bindgen::JsValue::from_str(&json))
            .map_err(|e| format!("worker postMessage failed: {e:?}"))
    }

    #[cfg(target_arch = "wasm32")]
    fn post_rd5_transfer(
        worker: &web_sys::Worker,
        id: u64,
        filename: String,
        upload_epoch: u64,
        buffer: js_sys::ArrayBuffer,
    ) -> Result<(), String> {
        let header = serde_json::to_string(&WorkerRequest::InsertRd5 {
            id,
            filename,
            upload_epoch,
        })
        .map_err(|e| format!("worker serialize error: {e}"))?;
        let envelope = js_sys::Object::new();
        js_sys::Reflect::set(
            &envelope,
            &wasm_bindgen::JsValue::from_str("header"),
            &wasm_bindgen::JsValue::from_str(&header),
        )
        .map_err(|e| format!("worker envelope error: {e:?}"))?;
        js_sys::Reflect::set(
            &envelope,
            &wasm_bindgen::JsValue::from_str("buffer"),
            &buffer,
        )
        .map_err(|e| format!("worker envelope error: {e:?}"))?;
        let transfer = js_sys::Array::of1(&buffer);
        worker
            .post_message_with_transfer(&envelope, &transfer)
            .map_err(|e| format!("worker postMessage transfer failed: {e:?}"))
    }

    /// Transfers an `.rd5` `ArrayBuffer` into the worker (zero-copy across threads) for CRC32
    /// validation and storage. Falls back to inline store if workers are unavailable.
    #[cfg(target_arch = "wasm32")]
    pub async fn insert_rd5_buffer(
        &self,
        filename: String,
        upload_epoch: u64,
        buffer: js_sys::ArrayBuffer,
    ) -> Result<InsertRd5Reply, String> {
        if self.ensure_backend().await {
            let (tx, rx) = oneshot();
            let send_res = {
                let mut inner = self.inner.borrow_mut();
                let id = Self::next_req_id(&mut inner);
                if let BackendState::Ready { handle } = &inner.backend {
                    let res = Self::post_rd5_transfer(
                        &handle.worker,
                        id,
                        filename,
                        upload_epoch,
                        buffer,
                    );
                    if res.is_ok() {
                        inner.pending.insert(id, PendingReply::InsertRd5(tx));
                    }
                    res
                } else {
                    Err("Local WASM worker is not ready".to_owned())
                }
            };
            send_res?;
            rx.await
        } else {
            yield_to_paint().await;
            let mut inner = self.inner.borrow_mut();
            if upload_epoch < inner.clear_epoch {
                return Err("Upload was superseded by a clear-tiles action.".to_owned());
            }
            let BackendState::Fallback(store) = &mut inner.backend else {
                return Err("Local WASM fallback unavailable".to_owned());
            };
            store.validate_and_check_budget(&filename, u64::from(buffer.byte_length()))?;
            let bytes = js_sys::Uint8Array::new(&buffer).to_vec();
            let out = store.insert_rd5(&filename, bytes)?;
            let segments = store.list_segments();
            Ok(InsertRd5Reply {
                info: out.info,
                total_bytes: out.total_bytes,
                memory_warning: out.memory_warning,
                segments,
            })
        }
    }

    /// Removes a single `.rd5` tile from worker (or inline fallback) memory and returns the updated tile list.
    pub async fn remove_segment(&self, name: String) -> (Vec<SegmentInfo>, u64) {
        #[cfg(target_arch = "wasm32")]
        {
            if self.ensure_backend().await {
                let (tx, rx) = oneshot();
                let sent = {
                    let mut inner = self.inner.borrow_mut();
                    let id = Self::next_req_id(&mut inner);
                    if let BackendState::Ready { handle } = &inner.backend
                        && Self::post_json(&handle.worker, &WorkerRequest::RemoveSegment { id, name }).is_ok()
                    {
                        inner.pending.insert(id, PendingReply::Segments(tx));
                        true
                    } else {
                        false
                    }
                };
                if sent {
                    return rx.await;
                }
                return (Vec::new(), 0);
            }
            let mut inner = self.inner.borrow_mut();
            if let BackendState::Fallback(store) = &mut inner.backend {
                store.remove_segment(&name);
                return (store.list_segments(), store.total_segment_bytes());
            }
            (Vec::new(), 0)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut inner = self.inner.borrow_mut();
            inner.fallback_store.remove_segment(&name);
            (
                inner.fallback_store.list_segments(),
                inner.fallback_store.total_segment_bytes(),
            )
        }
    }

    /// Clears all `.rd5` tiles from worker (or inline fallback) memory.
    /// `upload_epoch` prevents any already-dispatched older upload from landing after the clear.
    pub fn clear_segments(&self, upload_epoch: u64) {
        self.cancel_queued_route();
        #[cfg(target_arch = "wasm32")]
        {
            let mut inner = self.inner.borrow_mut();
            inner.clear_epoch = inner.clear_epoch.max(upload_epoch);
            let id = Self::next_req_id(&mut inner);
            let req = WorkerRequest::ClearSegments { id, upload_epoch };
            match &mut inner.backend {
                BackendState::Ready { handle } => {
                    let _ = Self::post_json(&handle.worker, &req);
                }
                BackendState::Starting { handle, .. } => {
                    let _ = Self::post_json(&handle.worker, &req);
                }
                BackendState::Fallback(store) => {
                    store.clear_segments();
                }
                BackendState::Uninitialized => {}
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut inner = self.inner.borrow_mut();
            inner.clear_epoch = inner.clear_epoch.max(upload_epoch);
            inner.fallback_store.clear_segments();
        }
    }

    /// Executes an interactive local route or roundtrip with single-slot latest-wins coalescing
    /// so rapid drags drop stale queued routes instead of piling up in the worker queue.
    pub async fn route_interactive(&self, args: LocalRouteArgs) -> RouteCallOutcome {
        #[cfg(target_arch = "wasm32")]
        {
            if self.ensure_backend().await {
                let (tx, rx) = oneshot();
                {
                    let mut inner = self.inner.borrow_mut();
                    if inner.in_flight_interactive_route.is_some() {
                        // Replace any previously queued route and cancel it immediately.
                        if let Some(prev) = inner.queued_interactive_route.replace(QueuedRoute { args, tx }) {
                            prev.tx.send(RouteCallOutcome::Cancelled);
                        }
                    } else {
                        dispatch_interactive_route(&mut inner, args, tx);
                    }
                }
                return rx.await;
            }

            // Inline fallback: yield a frame first so the loading spinner can paint.
            yield_to_paint().await;
            let mut inner = self.inner.borrow_mut();
            let BackendState::Fallback(store) = &mut inner.backend else {
                return RouteCallOutcome::Completed(Err("Local WASM engine unavailable".to_owned()));
            };
            RouteCallOutcome::Completed(run_inline_route(store, &args).map(Box::new))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut inner = self.inner.borrow_mut();
            RouteCallOutcome::Completed(
                run_inline_route(&mut inner.fallback_store, &args).map(Box::new),
            )
        }
    }

    /// Executes a non-coalesced local route for sequential batch parcours leg routing.
    pub async fn route_batch(&self, args: LocalRouteArgs) -> Result<LocalRouteResult, String> {
        #[cfg(target_arch = "wasm32")]
        {
            if self.ensure_backend().await {
                let (tx, rx) = oneshot();
                let send_res = {
                    let mut inner = self.inner.borrow_mut();
                    let id = Self::next_req_id(&mut inner);
                    if let BackendState::Ready { handle } = &inner.backend {
                        let req = WorkerRequest::Route {
                            id,
                            waypoints: args.waypoints,
                            nogos: args.nogos,
                            nogo_polygons: args.nogo_polygons,
                            profile_source: args.profile_source,
                            overrides: args.overrides,
                            alternative_idx: args.alternative_idx,
                            roundtrip: args.roundtrip,
                        };
                        let res = Self::post_json(&handle.worker, &req);
                        if res.is_ok() {
                            inner.pending.insert(id, PendingReply::Route(tx));
                        }
                        res
                    } else {
                        Err("Local WASM worker is not ready".to_owned())
                    }
                };
                send_res?;
                return match rx.await {
                    RouteCallOutcome::Completed(res) => res.map(|b| *b),
                    RouteCallOutcome::Cancelled => Err("Route cancelled".to_owned()),
                };
            }
            yield_to_paint().await;
            let mut inner = self.inner.borrow_mut();
            let BackendState::Fallback(store) = &mut inner.backend else {
                return Err("Local WASM engine unavailable".to_owned());
            };
            run_inline_route(store, &args)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut inner = self.inner.borrow_mut();
            run_inline_route(&mut inner.fallback_store, &args)
        }
    }

    /// Lazily formats a local route export (GPX/GeoJSON/KML/CSV) inside the worker or inline fallback.
    pub async fn export_local(
        &self,
        handle: &LocalExportHandle,
        format: OutputFormat,
        pois: &[PinnedPoi],
        include_gpx_turns: bool,
    ) -> Result<String, String> {
        match handle {
            LocalExportHandle::Inline(exports) => {
                Ok(exports.export(format, pois, include_gpx_turns))
            }
            LocalExportHandle::Worker { session, export_id } => {
                #[cfg(target_arch = "wasm32")]
                {
                    let (session, export_id) = (*session, *export_id);
                    let wire_pois: Vec<ExportPoi> = pois
                        .iter()
                        .map(|p| ExportPoi {
                            name: p.sanitized_wire_name(),
                            lon: p.lon,
                            lat: p.lat,
                        })
                        .collect();
                    let (tx, rx) = oneshot();
                    let send_res = {
                        let mut inner = self.inner.borrow_mut();
                        let id = Self::next_req_id(&mut inner);
                        if inner.session_id != session {
                            Err("Route export expired after the WASM worker restarted; recalculate the route to export again."
                                .to_owned())
                        } else if let BackendState::Ready { handle } = &inner.backend {
                            let req = WorkerRequest::Export {
                                id,
                                export_id,
                                format: ExportFormatWire::from(format),
                                pois: wire_pois,
                                include_gpx_turns,
                            };
                            let res = Self::post_json(&handle.worker, &req);
                            if res.is_ok() {
                                inner.pending.insert(id, PendingReply::Export(tx));
                            }
                            res
                        } else {
                            Err("Local WASM worker is not running; recalculate route to export."
                                .to_owned())
                        }
                    };
                    send_res?;
                    rx.await
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let _ = (session, export_id, format, pois, include_gpx_turns);
                    Err("Worker export handle is unavailable outside wasm32".to_owned())
                }
            }
        }
    }
}

fn run_inline_route(
    store: &mut WasmRouterStore,
    args: &LocalRouteArgs,
) -> Result<LocalRouteResult, String> {
    store
        .route_local(
            &args.waypoints,
            &args.nogos,
            &args.nogo_polygons,
            &args.profile_source,
            &args.overrides,
            args.alternative_idx,
            args.roundtrip,
        )
        .map(|b| LocalRouteResult {
            route: b.route,
            exports: LocalExportHandle::Inline(b.exports),
            loop_waypoints: b.loop_waypoints,
        })
}

#[cfg(target_arch = "wasm32")]
fn dispatch_interactive_route(
    inner: &mut ClientInner,
    args: LocalRouteArgs,
    tx: OneShotSender<RouteCallOutcome>,
) {
    let id = WasmRouterClient::next_req_id(inner);
    let send_res = if let BackendState::Ready { handle } = &inner.backend {
        let req = WorkerRequest::Route {
            id,
            waypoints: args.waypoints,
            nogos: args.nogos,
            nogo_polygons: args.nogo_polygons,
            profile_source: args.profile_source,
            overrides: args.overrides,
            alternative_idx: args.alternative_idx,
            roundtrip: args.roundtrip,
        };
        WasmRouterClient::post_json(&handle.worker, &req)
    } else {
        Err("Local WASM worker is not ready".to_owned())
    };
    match send_res {
        Ok(()) => {
            inner.in_flight_interactive_route = Some(id);
            inner.pending.insert(id, PendingReply::Route(tx));
        }
        Err(e) => {
            tx.send(RouteCallOutcome::Completed(Err(e)));
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn handle_worker_response(rc: &Rc<RefCell<ClientInner>>, resp: WorkerResponse) {
    match resp {
        WorkerResponse::Ready => {
            let waiters = {
                let mut inner = rc.borrow_mut();
                let prev = std::mem::replace(&mut inner.backend, BackendState::Uninitialized);
                match prev {
                    BackendState::Starting { handle, waiters } => {
                        inner.backend = BackendState::Ready { handle };
                        waiters
                    }
                    other => {
                        inner.backend = other;
                        Vec::new()
                    }
                }
            };
            for w in waiters {
                w.send(true);
            }
        }
        WorkerResponse::InitError { error } => {
            handle_worker_failure(rc, &error);
        }
        WorkerResponse::InsertRd5 { id, result } => {
            let pending = rc.borrow_mut().pending.remove(&id);
            if let Some(PendingReply::InsertRd5(tx)) = pending {
                tx.send(result);
            }
        }
        WorkerResponse::Segments {
            id,
            segments,
            total_bytes,
        } => {
            let pending = rc.borrow_mut().pending.remove(&id);
            if let Some(PendingReply::Segments(tx)) = pending {
                tx.send((segments, total_bytes));
            }
        }
        WorkerResponse::Route { id, result } => {
            let (pending, session) = {
                let mut inner = rc.borrow_mut();
                let pending = inner.pending.remove(&id);
                let session = inner.session_id;
                if inner.in_flight_interactive_route == Some(id) {
                    inner.in_flight_interactive_route = None;
                    if let Some(q) = inner.queued_interactive_route.take() {
                        dispatch_interactive_route(&mut inner, q.args, q.tx);
                    }
                }
                (pending, session)
            };
            if let Some(PendingReply::Route(tx)) = pending {
                let mapped = result.map(|r: RouteReply| {
                    Box::new(LocalRouteResult {
                        route: r.route,
                        exports: LocalExportHandle::Worker {
                            session,
                            export_id: r.export_id,
                        },
                        loop_waypoints: r.loop_waypoints,
                    })
                });
                tx.send(RouteCallOutcome::Completed(mapped));
            }
        }
        WorkerResponse::Export { id, result } => {
            let pending = rc.borrow_mut().pending.remove(&id);
            if let Some(PendingReply::Export(tx)) = pending {
                tx.send(result);
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn handle_worker_failure(rc: &Rc<RefCell<ClientInner>>, detail: &str) {
    let (startup_waiters, pending_all, queued, lost_worker_cb) = {
        let mut inner = rc.borrow_mut();
        let cb = inner.failure_callback.clone();
        let prev = std::mem::replace(&mut inner.backend, BackendState::Uninitialized);
        let mut notify_lost = false;
        let waiters = match prev {
            BackendState::Starting { waiters, .. } => {
                // Worker failed during startup -> fall back cleanly to inline WASM store.
                inner.backend = BackendState::Fallback(WasmRouterStore::new());
                waiters
            }
            BackendState::Ready { .. } => {
                // Worker crashed mid-session -> invalidate session/export handles and
                // reset so the next action can spawn a fresh worker.
                inner.backend = BackendState::Uninitialized;
                inner.session_id = inner.session_id.wrapping_add(1).max(1);
                notify_lost = true;
                Vec::new()
            }
            other => {
                inner.backend = other;
                Vec::new()
            }
        };
        inner.in_flight_interactive_route = None;
        let queued = inner.queued_interactive_route.take();
        let pending_all: Vec<PendingReply> = inner.pending.drain().map(|(_, v)| v).collect();
        (waiters, pending_all, queued, notify_lost.then_some(cb).flatten())
    };

    for w in startup_waiters {
        w.send(false);
    }
    if let Some(cb) = lost_worker_cb {
        cb(detail.to_owned());
    }
    let err_msg = format!("Local WASM worker failed ({detail}).");
    for p in pending_all {
        match p {
            PendingReply::InsertRd5(tx) => tx.send(Err(err_msg.clone())),
            PendingReply::Segments(tx) => tx.send((Vec::new(), 0)),
            PendingReply::Route(tx) => tx.send(RouteCallOutcome::Completed(Err(err_msg.clone()))),
            PendingReply::Export(tx) => tx.send(Err(err_msg.clone())),
        }
    }
    if let Some(q) = queued {
        q.tx.send(RouteCallOutcome::Completed(Err(err_msg)));
    }
}

/// Resolves after `ms` milliseconds via a browser macrotask timer.
#[cfg(target_arch = "wasm32")]
async fn sleep_ms(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        if let Some(win) = web_sys::window() {
            let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        } else {
            let _ = resolve.call0(&wasm_bindgen::JsValue::UNDEFINED);
        }
    });
    let _ = JsFuture::from(promise).await;
}

/// Yields to the browser event loop (macrotask via `setTimeout(0)`) so DOM updates like the
/// loading spinner can paint before inline fallback work runs.
#[cfg(target_arch = "wasm32")]
async fn yield_to_paint() {
    sleep_ms(0).await;
}

/// Converts a browser `FileList` into a `Vec<web_sys::File>`.
pub fn file_list_to_vec(files: &web_sys::FileList) -> Vec<web_sys::File> {
    (0..files.length()).filter_map(|i| files.get(i)).collect()
}

/// Reads `.rd5` files and transfers their `ArrayBuffer`s zero-copy into the dedicated Web Worker
/// for CRC32 integrity validation and storage, updating `local_segments` and auto-switching to
/// `EngineBackend::LocalWasm` unless the user manually toggled backend.
pub fn load_rd5_files_into_wasm(
    rd5_files: Vec<web_sys::File>,
    state: UiState,
    wasm_client: WasmRouterClient,
    status_out: Option<leptos::prelude::RwSignal<Option<String>>>,
) {
    if rd5_files.is_empty() {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = &wasm_client;
    state.wasm_status.set(None);
    let upload_gen = state.wasm_upload_gen.get_untracked();
    let backend_gen = state.backend_user_gen.get_untracked();
    if let Some(sig) = status_out {
        sig.try_set(Some(format!(
            "Loading & verifying {} .rd5 file(s) in background…",
            rd5_files.len()
        )));
    }
    spawn_local(async move {
        let mut loaded = 0usize;
        let mut last_err = None;
        let mut last_warn: Option<String> = None;
        let mut latest_segments: Option<Vec<SegmentInfo>> = None;

        for file in rd5_files {
            let name = file.name();
            let buffer = JsFuture::from(file.array_buffer()).await;
            if state.wasm_upload_gen.get_untracked() != upload_gen {
                return;
            }
            match buffer {
                Ok(buf_val) => {
                    #[cfg(target_arch = "wasm32")]
                    let res = {
                        use wasm_bindgen::JsCast;
                        match buf_val.dyn_into::<js_sys::ArrayBuffer>() {
                            Ok(array_buf) => {
                                wasm_client
                                    .insert_rd5_buffer(name.clone(), upload_gen, array_buf)
                                    .await
                            }
                            Err(_) => Err(format!("Could not read .rd5 buffer for {name}")),
                        }
                    };
                    #[cfg(not(target_arch = "wasm32"))]
                    let res: Result<InsertRd5Reply, String> = {
                        let _ = buf_val;
                        Err("WASM upload requires wasm32 target".to_owned())
                    };

                    if state.wasm_upload_gen.get_untracked() != upload_gen {
                        // A "Clear tiles" happened while this file was validating in the worker.
                        // The clear's epoch/request already prevents stale tiles from reappearing;
                        // just discard this superseded upload result.
                        return;
                    }

                    match res {
                        Ok(reply) => {
                            loaded += 1;
                            latest_segments = Some(reply.segments);
                            if let Some(w) = reply.memory_warning {
                                last_warn = Some(w);
                            }
                        }
                        Err(e) => {
                            if status_out.is_none() {
                                state.error.set(Some(e.clone()));
                            }
                            last_err = Some(e);
                        }
                    }
                }
                Err(_) => {
                    let msg = format!("Could not read .rd5 file {name}");
                    if status_out.is_none() {
                        state.error.set(Some(msg.clone()));
                    }
                    last_err = Some(msg);
                }
            }
        }
        if state.wasm_upload_gen.get_untracked() != upload_gen {
            return;
        }
        if loaded > 0 || status_out.is_some() {
            if let Some(segs) = latest_segments {
                state.local_segments.set(segs);
            }
            if loaded > 0 && state.backend_user_gen.get_untracked() == backend_gen {
                state.engine_backend.set(EngineBackend::LocalWasm);
            }
            if status_out.is_none() && loaded > 0 && last_err.is_none() {
                state.error.set(None);
            }
        }
        if let Some(sig) = status_out {
            let msg = match (last_err, last_warn) {
                (Some(err), _) => format!("Loaded {loaded}; error: {err}"),
                (None, Some(warn)) => {
                    format!("Loaded {loaded} .rd5 tile(s) into browser WASM memory. {warn}")
                }
                (None, None) => format!("Loaded {loaded} .rd5 tile(s) into browser WASM memory."),
            };
            sig.try_set(Some(msg));
        }
    });
}
