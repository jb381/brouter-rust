//! Settings of the selected profile: name, explanation, control and default.

use leptos::prelude::*;

use crate::api::{ParamType, ProfileParamMeta};
use crate::state::UiState;

/// Turns a script name such as `uphillcost` or `maxSpeed` into words.
fn setting_label(name: &str) -> String {
    match name {
        "S_C_x" => return "Air drag".to_owned(),
        "C_r" => return "Rolling resistance".to_owned(),
        _ => {}
    }
    let mut label = String::with_capacity(name.len() + 4);
    let mut after_lowercase = false;
    for c in name.replace("hillc", "hill_c").chars() {
        if label.is_empty() {
            label.push(c.to_ascii_uppercase());
        } else if c == '_' {
            label.push(' ');
        } else if after_lowercase && c.is_ascii_uppercase() {
            label.push(' ');
            label.push(c.to_ascii_lowercase());
        } else {
            label.push(c);
        }
        after_lowercase = c.is_ascii_lowercase();
    }
    label
}

/// The default the way the control writes it, so both can be compared.
fn control_default(meta: &ProfileParamMeta) -> String {
    match &meta.param_type {
        // Routes are requested with style 3 unless this setting is changed.
        ParamType::Choice { .. } if meta.name == "turnInstructionMode" => "3".to_owned(),
        ParamType::Choice { options } => options
            .iter()
            .find(|(value, _)| value.parse() == Ok(meta.default_value))
            .map_or_else(
                || meta.default_value.to_string(),
                |(value, _)| value.clone(),
            ),
        ParamType::Boolean | ParamType::Number => meta.default_value.to_string(),
    }
}

#[component]
pub fn ProfileSettings(state: UiState, params: Vec<ProfileParamMeta>) -> impl IntoView {
    view! {
        <div class="subcard">
            <div class="subcard-header">
                <span class="subcard-title">"Settings"</span>
                {move || (!state.param_overrides.read().is_empty()).then(|| view! {
                    <button on:click=move |_| state.param_overrides.update(|m| m.clear())>"Reset all"</button>
                })}
            </div>
            <div class="params-list">
                {params.into_iter().enumerate().map(|(index, meta)| view! {
                    <ProfileSetting state=state index=index meta=meta />
                }).collect_view()}
            </div>
        </div>
    }
}

#[component]
fn ProfileSetting(state: UiState, index: usize, meta: ProfileParamMeta) -> impl IntoView {
    let row = NodeRef::<leptos::html::Div>::new();
    let id = format!("profile-setting-{index}");
    let name_id = format!("{id}-name");
    let hint_id = format!("{id}-hint");
    let default_id = format!("{id}-default");
    let described_by = format!("{hint_id} {default_id}");
    let label = setting_label(&meta.name);

    let default = control_default(&meta);
    let default_text = match &meta.param_type {
        ParamType::Boolean if meta.default_value == 0.0 => "off".to_owned(),
        ParamType::Boolean => "on".to_owned(),
        ParamType::Number => default.clone(),
        ParamType::Choice { options } => options
            .iter()
            .find(|(value, _)| *value == default)
            .map_or_else(|| default.clone(), |(_, text)| text.clone()),
    };
    let name = StoredValue::new(meta.name.clone());
    let set = move |value: Option<String>| {
        state.param_overrides.update(|m| {
            match value {
                Some(value) => m.insert(name.get_value(), value),
                None => m.remove(&name.get_value()),
            };
        });
    };
    let fallback = default.clone();
    let value = move || {
        state
            .param_overrides
            .with(|m| name.with_value(|n| m.get(n).cloned()))
            .unwrap_or_else(|| fallback.clone())
    };
    let current = value.clone();
    let default_number = default.parse::<f32>().ok();
    let changed = Memo::new(move |_| current().parse::<f32>().ok() != default_number);

    let has_long_option = matches!(&meta.param_type, ParamType::Choice { options }
        if options.iter().any(|(_, text)| text.chars().count() > 34));

    let control = match meta.param_type {
        ParamType::Boolean => view! {
            <input
                id=id.clone()
                type="checkbox"
                aria-labelledby=name_id.clone()
                aria-describedby=described_by
                prop:checked=move || value().parse().unwrap_or(meta.default_value) != 0.0
                on:change=move |ev| {
                    set(Some(if event_target_checked(&ev) { "1" } else { "0" }.to_owned()));
                }
            />
        }
        .into_any(),
        ParamType::Number => view! {
            <input
                id=id.clone()
                type="number"
                step="any"
                aria-labelledby=name_id.clone()
                aria-describedby=described_by
                prop:value=value
                on:change=move |ev| {
                    let raw = event_target_value(&ev);
                    let trimmed = raw.trim();
                    let valid = trimmed.parse::<f64>().is_ok_and(f64::is_finite);
                    set(valid.then(|| trimmed.to_owned()));
                }
            />
        }
        .into_any(),
        ParamType::Choice { options } => view! {
            <select
                id=id.clone()
                class:long=has_long_option
                aria-labelledby=name_id.clone()
                aria-describedby=described_by
                prop:value=value.clone()
                on:change=move |ev| set(Some(event_target_value(&ev)))
            >
                {options.into_iter().map(|(option, text)| {
                    let current = value.clone();
                    let selected = option.clone();
                    view! {
                        <option value=option selected=move || current() == selected>{text}</option>
                    }
                }).collect_view()}
            </select>
        }
        .into_any(),
    };

    let reset_label = format!("Reset {label}");
    view! {
        <div class="param-item" node_ref=row tabindex="-1">
            <label for=id>
                <span id=name_id>{label}</span>
                <small>
                    <span id=hint_id>{meta.description}</span>" "<code class="mono">{meta.name}</code>
                </small>
            </label>
            {control}
            {move || changed.get().then(|| view! {
                <div class="param-default">
                    <span id=default_id.clone()>{format!("Default: {default_text}")}</span>
                    <button
                        class="btn-compact"
                        aria-label=reset_label.clone()
                        on:click=move |_| {
                            // The button goes away: keep the keyboard position on this setting.
                            if let Some(row) = row.get_untracked() {
                                let _ = row.focus();
                            }
                            set(None);
                        }
                    >"Reset"</button>
                </div>
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_names_become_readable_labels() {
        for (name, label) in [
            ("consider_elevation", "Consider elevation"),
            ("base_uphillcost", "Base uphill cost"),
            ("downhillcutoff", "Downhill cutoff"),
            ("turnInstructionMode", "Turn instruction mode"),
            ("SAC_scale_limit", "SAC scale limit"),
            ("no_wrong oneway", "No wrong oneway"),
            ("S_C_x", "Air drag"),
        ] {
            assert_eq!(setting_label(name), label);
        }
    }

    #[test]
    fn default_matches_the_option_with_the_same_number() {
        let choice = |name: &str, default_value| ProfileParamMeta {
            name: name.to_owned(),
            description: String::new(),
            default_value,
            param_type: ParamType::Choice {
                options: ["0.0", "0.1", "1", "3"]
                    .map(|v| (v.to_owned(), v.to_owned()))
                    .to_vec(),
            },
        };
        assert_eq!(control_default(&choice("consider_traffic", 0.1)), "0.1");
        assert_eq!(control_default(&choice("consider_traffic", 0.0)), "0.0");
        assert_eq!(control_default(&choice("turnInstructionMode", 1.0)), "3");
    }
}
