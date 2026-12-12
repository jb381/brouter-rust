//! Live `.brf` profile editor modal uploading custom profiles to `POST /brouter/profile`
//! (or validating locally in browser WASM mode) and caching applied source separately from drafts.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::upload_custom_profile;
use crate::state::{EngineBackend, UiState};
use crate::wasm_engine::{WasmRouterStore, validate_profile_locally};

#[component]
pub fn ProfileEditorModal(
    state: UiState,
    wasm_store: StoredValue<WasmRouterStore, LocalStorage>,
) -> impl IntoView {
    let close_editor = move || {
        state.editor_seq.update(|s| *s += 1);
        state.editor_open.set(false);
    };

    let apply_custom = move |_| {
        let seq = state.editor_seq.get_untracked() + 1;
        state.editor_seq.set(seq);
        let src = state.editor_source.get();
        let backend = state.engine_backend.get_untracked();

        if backend == EngineBackend::LocalWasm {
            match validate_profile_locally(&src) {
                Ok(()) => {
                    let local_id = format!("custom_local_{seq}");
                    wasm_store
                        .update_value(|s| s.cache_profile_source(local_id.clone(), src.clone()));
                    state.custom_profile_id.set(Some(local_id.clone()));
                    state
                        .editor_status
                        .set(Some(format!("Applied offline custom profile: {local_id}")));
                    state.editor_open.set(false);
                }
                Err(e) => {
                    state.editor_status.set(Some(format!("Compile error: {e}")));
                }
            }
            return;
        }

        state.editor_status.set(Some("Compiling & uploading...".into()));
        spawn_local(async move {
            match upload_custom_profile(&src).await {
                Ok(id) => {
                    if state.editor_seq.get_untracked() == seq && state.editor_open.get_untracked() {
                        wasm_store
                            .update_value(|s| s.cache_profile_source(id.clone(), src.clone()));
                        state.custom_profile_id.set(Some(id.clone()));
                        state
                            .editor_status
                            .set(Some(format!("Applied custom profile: {id}")));
                        state.editor_open.set(false);
                    }
                }
                Err(e) => {
                    if state.editor_seq.get_untracked() == seq && state.editor_open.get_untracked() {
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
                    close_editor();
                }
            }>
                <div class="editor-modal" role="dialog" aria-modal="true" aria-label="Profile editor">
                    <div class="card-title">
                        <span>{format!("Profile editor · {}.brf", state.active_profile_name())}</span>
                        <button on:click=move |_| close_editor()>"Close"</button>
                    </div>
                    <textarea autofocus=true aria-label="Profile source" spellcheck="false"
                        prop:value=move || state.editor_source.get()
                        on:input=move |ev| {
                            state.editor_seq.update(|s| *s += 1);
                            state.editor_source.set(event_target_value(&ev));
                        }
                    />
                    {move || state.editor_status.get().map(|st| view! {
                        <div style="font-size:12px; font-weight:600; color:#b45309;">{st}</div>
                    })}
                    <div class="btn-row" style="justify-content:flex-end;">
                        <button on:click=move |_| close_editor()>"Cancel"</button>
                        <button class="primary" on:click=apply_custom>"Compile and apply"</button>
                    </div>
                </div>
            </div>
        })}
    }
}
