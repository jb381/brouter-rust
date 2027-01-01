//! Live `.brf` profile editor modal uploading custom profiles to `POST /brouter/profile`
//! (or validating locally in browser WASM mode) and caching applied source separately from drafts.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::upload_custom_profile;
use crate::state::{EngineBackend, UiState};
use crate::wasm_client::WasmRouterClient;
use crate::wasm_engine::validate_profile_locally;

#[component]
pub fn ProfileEditorModal(
    state: UiState,
    wasm_client: StoredValue<WasmRouterClient, LocalStorage>,
) -> impl IntoView {
    let uploading = RwSignal::new(false);
    let close_editor = move || {
        state.editor_seq.update(|s| *s += 1);
        uploading.set(false);
        state.editor_open.set(false);
    };

    let source_input = NodeRef::<leptos::html::Textarea>::new();
    Effect::new(move |_| {
        if let Some(input) = source_input.get() {
            // Esc and Back also close the editor from outside, even during an upload.
            uploading.set(false);
            let _ = input.focus();
        }
    });

    let apply_custom = move |_| {
        let seq = state.editor_seq.get_untracked() + 1;
        state.editor_seq.set(seq);
        let src = state.editor_source.get();
        let backend = state.engine_backend.get_untracked();

        if backend == EngineBackend::LocalWasm {
            match validate_profile_locally(&src) {
                Ok(()) => {
                    let local_id = format!("custom_local_{seq}");
                    wasm_client
                        .with_value(|c| c.cache_profile_source(local_id.clone(), src.clone()));
                    state.custom_profile_id.set(Some(local_id.clone()));
                    state
                        .editor_status
                        .set(Some(format!("Applied offline custom profile: {local_id}")));
                    uploading.set(false);
                    state.editor_open.set(false);
                }
                Err(e) => {
                    state.editor_status.set(Some(format!("Compile error: {e}")));
                }
            }
            return;
        }

        uploading.set(true);
        state.editor_status.set(Some("Compiling & uploading...".into()));
        spawn_local(async move {
            match upload_custom_profile(&src).await {
                Ok(id) => {
                    // A re-uploaded profile can change the route behind an existing URL.
                    state.clear_route_cache();
                    if state.editor_seq.get_untracked() == seq && state.editor_open.get_untracked() {
                        wasm_client
                            .with_value(|c| c.cache_profile_source(id.clone(), src.clone()));
                        state.custom_profile_id.set(Some(id.clone()));
                        state
                            .editor_status
                            .set(Some(format!("Applied custom profile: {id}")));
                        uploading.set(false);
                        state.editor_open.set(false);
                    }
                }
                Err(e) => {
                    if state.editor_seq.get_untracked() == seq && state.editor_open.get_untracked() {
                        uploading.set(false);
                        state.editor_status.set(Some(format!("Compile error: {e}")));
                    }
                }
            }
        });
    };

    view! {
        {move || state.editor_open.get().then(|| view! {
            <div class="editor-overlay" on:keydown=move |ev| {
                if ev.key() == "Escape" {
                    ev.prevent_default();
                    ev.stop_propagation();
                    close_editor();
                }
            }>
                <div class="editor-modal" role="dialog" aria-modal="true" aria-label="Profile editor">
                    <div class="card-title">
                        <span>{format!("Profile editor · {}.brf", state.active_profile_name())}</span>
                        <button on:click=move |_| close_editor()>"Close"</button>
                    </div>
                    <textarea node_ref=source_input aria-label="Profile source" spellcheck="false"
                        prop:value=move || state.editor_source.get()
                        on:input=move |ev| {
                            state.editor_seq.update(|s| *s += 1);
                            uploading.set(false);
                            state.editor_status.set(None);
                            state.editor_source.set(event_target_value(&ev));
                        }
                    />
                    {move || state.editor_status.get().map(|st| view! {
                        <div style="font-size:12px; font-weight:600; color:var(--warn);">{st}</div>
                    })}
                    <div class="btn-row" style="justify-content:flex-end;">
                        <button on:click=move |_| close_editor()>"Cancel"</button>
                        <button class="primary"
                            // Empty while the source loads, and still empty if that fails.
                            disabled=move || uploading.get() || state.editor_source.read().trim().is_empty()
                            on:click=apply_custom
                        >"Compile and apply"</button>
                    </div>
                </div>
            </div>
        })}
    }
}
