use thiserror::Error;

/// Errors produced by low-level utility decoders and filters.
#[derive(Debug, Error)]
pub enum UtilError {
    #[error("unexpected end of buffer: needed {needed} bytes, {remaining} remaining")]
    UnexpectedEof { needed: usize, remaining: usize },

    #[error("bit stream out of bounds at bit position {pos}")]
    BitStreamOutOfBounds { pos: usize },

    #[error("varint overflow while decoding")]
    VarintOverflow,

    #[error("reduced median filter: insufficient weight to remove ({requested} > {available})")]
    InsufficientFilterWeight { requested: f64, available: f64 },

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, UtilError>;
