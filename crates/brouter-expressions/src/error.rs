use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExprError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid lookups.dat: {0}")]
    InvalidLookups(String),

    #[error("profile parse error in '{profile}' at line {line}: {message}")]
    Parse {
        profile: String,
        line: usize,
        message: String,
    },

    #[error("profile '{profile}' missing expressions for context '{context}'")]
    MissingContext { profile: String, context: String },

    #[error("unknown lookup name: {0}")]
    UnknownLookupName(String),

    #[error("unknown lookup value '{value}' for key '{name}'")]
    UnknownLookupValue { name: String, value: String },

    #[error("division by zero in expression")]
    DivisionByZero,
}

pub type Result<T> = std::result::Result<T, ExprError>;
