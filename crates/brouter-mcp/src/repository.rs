//! Profile storage abstraction shared between `brouter-mcp` and `brouter-server`.

use std::collections::HashMap;
use std::sync::Arc;

use brouter_expressions::{CompiledProfile, ProfileParamMeta};
use schemars::JsonSchema;
use serde::Serialize;
use thiserror::Error;

/// Errors returned by [`ProfileRepository`] operations.
#[derive(Debug, Error)]
pub enum ProfileRepoError {
    #[error("profile not found: {0}")]
    NotFound(String),

    #[error("invalid profile name: {0}")]
    InvalidName(String),

    #[error("profile too large: {0}")]
    TooLarge(String),

    #[error("profile compilation error: {0}")]
    Compile(String),

    #[error("I/O error: {0}")]
    Io(String),
}

/// Public profile summary exposed via MCP tools and resources.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProfileInfo {
    /// Profile identifier without `.brf` extension (e.g. `trekking`, `gravel`, `car-vario`).
    pub name: String,
    /// Cost model class (`StdModel`, `KinematicModel`, or `KinematicNoCostModel`).
    pub model: String,
    /// Whether the profile sets `validForBikes`.
    pub valid_for_bikes: bool,
    /// Whether the profile sets `validForCars`.
    pub valid_for_cars: bool,
    /// Whether the profile sets `validForFoot`.
    pub valid_for_foot: bool,
    /// Tunable `%param%` variables parsed from `.brf` comments.
    pub params: Vec<ProfileParamInfo>,
}

/// Tunable parameter metadata extracted from a `.brf` profile.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProfileParamInfo {
    pub name: String,
    pub description: String,
    pub default_value: f32,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<ProfileChoiceOption>>,
}

/// One labeled choice option for a `choice`-typed `.brf` parameter.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProfileChoiceOption {
    pub value: String,
    pub label: String,
}

impl From<&ProfileParamMeta> for ProfileParamInfo {
    fn from(meta: &ProfileParamMeta) -> Self {
        use brouter_expressions::ParamType;
        match &meta.param_type {
            ParamType::Boolean => Self {
                name: meta.name.clone(),
                description: meta.description.clone(),
                default_value: meta.default_value,
                kind: "boolean".to_owned(),
                choices: None,
            },
            ParamType::Number => Self {
                name: meta.name.clone(),
                description: meta.description.clone(),
                default_value: meta.default_value,
                kind: "number".to_owned(),
                choices: None,
            },
            ParamType::Choice { options } => Self {
                name: meta.name.clone(),
                description: meta.description.clone(),
                default_value: meta.default_value,
                kind: "choice".to_owned(),
                choices: Some(
                    options
                        .iter()
                        .map(|(v, l)| ProfileChoiceOption {
                            value: v.clone(),
                            label: l.clone(),
                        })
                        .collect(),
                ),
            },
        }
    }
}

/// Thread-safe profile registry abstraction implemented by `brouter-server::ProfileStore`.
pub trait ProfileRepository: Send + Sync + std::fmt::Debug {
    fn list_profiles(&self) -> Result<Vec<ProfileInfo>, ProfileRepoError>;
    fn read_source(&self, name: &str) -> Result<String, ProfileRepoError>;
    fn get_compiled(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<Arc<CompiledProfile>, ProfileRepoError>;
    fn validate_only(&self, source: &str) -> Result<ProfileInfo, ProfileRepoError>;
    fn upload_custom(
        &self,
        existing_id: Option<&str>,
        source: &str,
    ) -> Result<(String, ProfileInfo), ProfileRepoError>;
}
