use thiserror::Error;

#[derive(Debug, Error)]
pub enum MapAccessError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("utility codec error: {0}")]
    Util(#[from] brouter_util::UtilError),

    #[error("tile codec error: {0}")]
    Codec(#[from] brouter_codec::CodecError),

    #[error("datafile {0} not found")]
    DatafileNotFound(String),

    #[error("lookup version mismatch (old rd5?): lookups.dat={expected} {file}={found}")]
    LookupVersionMismatch {
        file: String,
        expected: i16,
        found: i16,
    },

    #[error("checksum error in {file}: {detail}")]
    Checksum { file: String, detail: String },

    #[error("unsupported legacy rd5 format in {0}")]
    UnsupportedFormat(String),

    #[error("corrupt rd5 file {file}: {detail}")]
    CorruptFile { file: String, detail: String },
}

pub type Result<T> = std::result::Result<T, MapAccessError>;
