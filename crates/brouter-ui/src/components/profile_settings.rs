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

/// Reads a setting the way the routing profiles do, where a link may also say `true` or `false`.
fn setting_number(value: &str) -> Option<f32> {
    match value.trim() {
        "true" => Some(1.0),
        "false" => Some(0.0),
        number => number.parse().ok().filter(|n: &f32| n.is_finite()),
    }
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
    let default_number = setting_number(&default);
    let set = move |value: Option<String>| {
        // The default needs no entry, neither in the link nor for "Reset all". An edited script
        // can have other defaults than the ones shown here, so there every value is sent.
        let edited = state.custom_profile_id.with_untracked(Option::is_some);
        state.param_overrides.update(|m| {
            match value.filter(|value| edited || setting_number(value) != default_number) {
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
    let number = Memo::new(move |_| setting_number(&current()));
    let changed = Memo::new(move |_| number.get() != default_number);

    let has_long_option = matches!(&meta.param_type, ParamType::Choice { options }
        if options.iter().any(|(_, text)| text.chars().count() > 34));

    let control = match meta.param_type {
        ParamType::Boolean => view! {
            <input
                id=id.clone()
                type="checkbox"
                aria-labelledby=name_id.clone()
                aria-describedby=described_by
                prop:checked=move || number.get().unwrap_or(meta.default_value) != 0.0
                on:change=move |ev| {
                    set(Some(if event_target_checked(&ev) { "1" } else { "0" }.to_owned()));
                }
            />
        }
        .into_any(),
        ParamType::Number => {
            let used = value.clone();
            view! {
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
                    set(setting_number(trimmed).map(|_| trimmed.to_owned()));
                    // An entry that cannot be used must not stay in the field.
                    event_target::<web_sys::HtmlInputElement>(&ev).set_value(&untrack(&used));
                }
            />
            }
        }
        .into_any(),
        ParamType::Choice { options } => {
            let values: Vec<_> = options.iter().map(|(value, _)| value.clone()).collect();
            // A link may write the number of an option in another way, such as 0 for 0.0.
            let current = Memo::new(move |_| {
                let number = number.get();
                values
                    .iter()
                    .find(|value| number.is_some() && setting_number(value) == number)
                    .cloned()
                    .unwrap_or_else(&value)
            });
            view! {
            <select
                id=id.clone()
                class:long=has_long_option
                aria-labelledby=name_id.clone()
                aria-describedby=described_by
                prop:value=current
                on:change=move |ev| set(Some(event_target_value(&ev)))
            >
                {options.into_iter().map(|(option, text)| {
                    let selected = option.clone();
                    view! {
                        <option value=option selected=move || current.read() == selected>{text}</option>
                    }
                }).collect_view()}
            </select>
            }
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
    fn settings_are_read_like_the_routing_profiles_read_them() {
        for (value, number) in [
            ("true", Some(1.0)),
            ("false", Some(0.0)),
            (" 0.10 ", Some(0.1)),
            ("1e40", None),
            ("NaN", None),
            ("", None),
        ] {
            assert_eq!(setting_number(value), number, "{value}");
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
