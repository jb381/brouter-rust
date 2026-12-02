use thiserror::Error;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("utility codec error: {0}")]
    Util(#[from] brouter_util::UtilError),

    #[error("corrupt micro-cache: {0}")]
    CorruptData(String),

    #[error("self-referencing internal link at node index {0}")]
    SelfReference(usize),

    #[error("invalid noisy bit count: {0}")]
    InvalidNoisyBits(u32),
}

pub type Result<T> = std::result::Result<T, CodecError>;
