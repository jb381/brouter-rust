//! Live `.brf` profile editor modal uploading custom profiles to `POST /brouter/profile`.

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::upload_custom_profile;
use crate::state::UiState;

#[component]
pub fn ProfileEditorModal(state: UiState) -> impl IntoView {
    let close_editor = move |_| {
        state.editor_seq.update(|s| *s += 1);
        state.editor_open.set(false);
    };

    let apply_custom = move |_| {
        let seq = state.editor_seq.get_untracked() + 1;
        state.editor_seq.set(seq);
        let src = state.editor_source.get();
        state.editor_status.set(Some("Compiling & uploading...".into()));
        spawn_local(async move {
            match upload_custom_profile(&src).await {
                Ok(id) => {
                    if state.editor_seq.get_untracked() == seq && state.editor_open.get_untracked() {
                        state.custom_profile_id.set(Some(id.clone()));
                        state.editor_status.set(Some(format!("Applied custom profile: {id}")));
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
            <div class="editor-overlay">
                <div class="editor-modal">
                    <div class="card-title">
                        <span>{format!("Profile Editor — {}.brf", state.active_profile_name())}</span>
                        <button on:click=close_editor>"Close"</button>
                    </div>
                    <textarea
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
                        <button on:click=close_editor>"Cancel"</button>
                        <button class="primary" on:click=apply_custom>"Compile & Apply"</button>
                    </div>
                </div>
            </div>
        })}
    }
}
