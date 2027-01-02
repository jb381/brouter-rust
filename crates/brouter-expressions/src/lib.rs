//! BRouter `lookups.dat` metadata and `.brf` profile expression compiler & evaluator.

pub mod ast;
pub mod error;
pub mod eval;
pub mod lookup;
pub mod parser;
pub mod vm;

pub use error::{ExprError, Result};
pub use eval::{ElevationDivs, NodeBuiltins, NodeEvaluator, WayBuiltins, WayEvaluator};
pub use lookup::{CrossingClassLookup, LookupMetadata, LookupTable, LookupValue};
pub use parser::{
    CompiledContext, CompiledProfile, ParamType, ProfileParamMeta,
};
pub use vm::{BytecodeProgram, CmpOp, Instr};
