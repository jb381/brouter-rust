//! `.brf` profile parser, constant optimizer, and `%param%` metadata extractor.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use brouter_util::FastBuildHasher;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::ast::{BinOp, Expr};
use crate::error::{ExprError, Result};
use crate::lookup::{CrossingClassLookup, LookupMetadata, LookupTable};
use crate::vm::BytecodeProgram;

const CONTEXT_TAG: &str = "---context:";
const MODEL_TAG: &str = "---model:";

/// Built-in way variable names (exact order matching `BExpressionContextWay.buildInVariables`).
pub const WAY_BUILTIN_VARS: &[&str] = &[
    "costfactor",
    "turncost",
    "uphillcostfactor",
    "downhillcostfactor",
    "initialcost",
    "nodeaccessgranted",
    "initialclassifier",
    "trafficsourcedensity",
    "istrafficbackbone",
    "priorityclassifier",
    "classifiermask",
    "maxspeed",
    "uphillcost",
    "downhillcost",
    "uphillcutoff",
    "downhillcutoff",
    "uphillmaxslope",
    "downhillmaxslope",
    "uphillmaxslopecost",
    "downhillmaxslopecost",
    "minspeed",
    "maxspeed_explicit",
];

/// Built-in node variable names (`initialcost` plus kinematic `maxspeed`).
pub const NODE_BUILTIN_VARS: &[&str] = &["initialcost", "maxspeed"];

/// Parameter type declared in `# %param% | description | type` comments inside `.brf` profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "lowercase"))]
pub enum ParamType {
    Boolean,
    Number,
    Choice { options: Vec<(String, String)> },
}

/// UI-friendly parameter metadata extracted from `.brf` comments.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ProfileParamMeta {
    pub name: String,
    pub description: String,
    pub default_value: f32,
    pub param_type: ParamType,
}

/// Immutable compiled program for one context (`way` or `node`), `Send + Sync`.
#[derive(Debug, Clone)]
pub struct CompiledContext {
    pub context: String,
    pub expressions: Vec<Expr>,
    /// Flat linear bytecode lowered from `expressions`.
    pub program: BytecodeProgram,
    pub var_names: HashMap<String, usize>,
    pub total_vars: usize,
    pub min_write_idx: usize,
    /// Initial values for read-only global variables (`0..min_write_idx`).
    pub initial_global_vars: Vec<f32>,
    /// Indices into `vars` for built-in + foreign-referenced output variables.
    pub output_var_indices: Vec<Option<usize>>,
    /// Which lookup indices in `LookupTable` are referenced after constant folding.
    pub lookup_idx_used: Vec<bool>,
    /// Pairs of `(lookup_name_idx, lookup_value_idx)` parsed from `# ... noStartWay` comments.
    pub no_start_ways: Vec<(usize, usize)>,
    /// Maximum lookup key index present in `no_start_ways` (for early-stop decoding in `check_start_way`).
    pub max_no_start_key: usize,
    pub expression_node_count: usize,
    /// Sorted, deduplicated indices into foreign context outputs (`way:*`) referenced after constant folding.
    pub foreign_var_indices: Vec<usize>,
    /// True if a variable reads its previous evaluation's value before its first assignment.
    pub(crate) reads_previous_vars: bool,
}

/// Roughly what the allocator needs on top of a short string's text.
const STRING_OVERHEAD: usize = 32;

fn params_memory_bytes(params: &Vec<ProfileParamMeta>) -> usize {
    let options = |param: &ProfileParamMeta| match &param.param_type {
        ParamType::Choice { options } => {
            options.capacity() * size_of::<(String, String)>() + options.len() * 2 * STRING_OVERHEAD
        }
        _ => 0,
    };
    params.capacity() * size_of::<ProfileParamMeta>()
        + params.iter().map(|p| 2 * STRING_OVERHEAD + options(p)).sum::<usize>()
}

impl CompiledContext {
    /// Roughly how much memory it takes, without the text of names.
    fn memory_bytes(&self) -> usize {
        // Measured: 50 to 115 bytes per part of an expression.
        const BYTES_PER_NODE: usize = 128;
        // A map keeps at least an eighth of its places free.
        const BYTES_PER_PLACE: usize = (size_of::<(String, usize)>() + 1) * 8 / 7 + 1;
        self.expression_node_count * BYTES_PER_NODE
            + self.var_names.capacity() * BYTES_PER_PLACE
            + self.var_names.len() * STRING_OVERHEAD
            + self.initial_global_vars.capacity() * size_of::<f32>()
    }

    pub fn global_var(&self, name: &str, default: f32) -> f32 {
        match self.var_names.get(name).copied() {
            Some(idx) if idx < self.initial_global_vars.len() => self.initial_global_vars[idx],
            _ => default,
        }
    }

    #[inline]
    pub fn is_lookup_idx_used(&self, idx: usize) -> bool {
        self.lookup_idx_used.get(idx).copied().unwrap_or(false)
    }

    pub fn output_var_index(&mut self, name: &str) -> Result<usize> {
        let Some(&idx) = self.var_names.get(name) else {
            return Err(ExprError::Parse {
                profile: self.context.clone(),
                line: 0,
                message: format!("unknown output variable: {name}"),
            });
        };
        if idx < self.min_write_idx {
            return Err(ExprError::Parse {
                profile: self.context.clone(),
                line: 0,
                message: format!("bad access to global variable: {name}"),
            });
        }
        if let Some(pos) = self.output_var_indices.iter().position(|&o| o == Some(idx)) {
            return Ok(pos);
        }
        let pos = self.output_var_indices.len();
        self.output_var_indices.push(Some(idx));
        Ok(pos)
    }
}

/// Complete, immutable, `Send + Sync` compiled `.brf` profile ready for concurrent routing.
#[derive(Debug)]
pub struct CompiledProfile {
    pub name: String,
    pub lookups: Arc<LookupMetadata>,
    pub model_class: Option<String>,
    pub way: CompiledContext,
    pub node: CompiledContext,
    /// True iff the compiled `node` program references at least one `way:<var>` foreign variable.
    pub node_uses_way_outputs: bool,
    pub declared_params: Vec<ProfileParamMeta>,
    /// Pre-resolved `estimated_crossing_class` lookup table for zero-alloc A* crossing checks.
    pub crossing_class_lookup: Option<CrossingClassLookup>,
    memory_bytes: usize,
    pub(crate) way_eval_cache: Arc<std::sync::RwLock<crate::eval::SharedWayCache>>,
    pub(crate) shared_full: std::sync::atomic::AtomicBool,
}

impl Clone for CompiledProfile {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            lookups: Arc::clone(&self.lookups),
            model_class: self.model_class.clone(),
            way: self.way.clone(),
            node: self.node.clone(),
            node_uses_way_outputs: self.node_uses_way_outputs,
            declared_params: self.declared_params.clone(),
            crossing_class_lookup: self.crossing_class_lookup.clone(),
            memory_bytes: self.memory_bytes,
            way_eval_cache: Arc::new(std::sync::RwLock::new(
                crate::eval::SharedWayCache::default(),
            )),
            shared_full: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl CompiledProfile {
    /// Whether evaluating a way or node can depend on the ones evaluated before it, because the
    /// profile reads a variable before assigning it.
    pub fn depends_on_order(&self) -> bool {
        self.way.reads_previous_vars || self.node.reads_previous_vars
    }

    /// Roughly how much memory the compiled profile takes, without the shared ratings of ways.
    pub fn memory_bytes(&self) -> usize {
        self.memory_bytes
    }

    pub fn from_file(
        path: impl AsRef<Path>,
        lookups: Arc<LookupMetadata>,
        key_values: &HashMap<String, String>,
    ) -> Result<Self> {
        let path_ref = path.as_ref();
        let name = path_ref
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("profile")
            .to_owned();
        let source = std::fs::read_to_string(path_ref)?;
        Self::compile(&name, &source, lookups, key_values, false)
    }

    pub fn compile(
        name: &str,
        source: &str,
        lookups: Arc<LookupMetadata>,
        key_values: &HashMap<String, String>,
        skip_constant_optimization: bool,
    ) -> Result<Self> {
        // Share global assignments unless they resolve names against the context's tag table.
        let global = parse_global_context(
            name,
            source,
            &lookups.way,
            key_values,
            skip_constant_optimization,
        )?;

        let (mut way_ctx, way_model) = parse_context_from_global(
            name,
            source,
            "way",
            &lookups.way,
            WAY_BUILTIN_VARS,
            &global,
            None,
            skip_constant_optimization,
        )?;

        let node_global = if global.uses_lookups {
            Some(parse_global_context(
                name,
                source,
                &lookups.node,
                key_values,
                skip_constant_optimization,
            )?)
        } else {
            None
        };
        let (node_ctx, node_model) = parse_context_from_global(
            name,
            source,
            "node",
            &lookups.node,
            NODE_BUILTIN_VARS,
            node_global.as_ref().unwrap_or(&global),
            Some(&mut way_ctx),
            skip_constant_optimization,
        )?;

        let node_uses_way_outputs = node_ctx.program.uses_foreign_vars;
        let declared_params = extract_profile_params(source, &way_ctx);
        let crossing_class_lookup = lookups.node.resolve_crossing_class_lookup();
        // Names, descriptions and lists of tag values are copied up to four times.
        let memory_bytes = 1_024
            + 4 * source.len()
            + [&way_ctx, &node_ctx].map(CompiledContext::memory_bytes).iter().sum::<usize>()
            + params_memory_bytes(&declared_params);

        Ok(Self {
            name: name.to_owned(),
            lookups,
            model_class: global.model_class.or(way_model).or(node_model),
            way: way_ctx,
            node: node_ctx,
            node_uses_way_outputs,
            declared_params,
            crossing_class_lookup,
            memory_bytes,
            way_eval_cache: Arc::new(std::sync::RwLock::new(
                crate::eval::SharedWayCache::default(),
            )),
            shared_full: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Reads a variable from the global section (stored in `way.initial_global_vars`).
    #[inline]
    pub fn global_var(&self, name: &str, default: f32) -> f32 {
        self.way.global_var(name, default)
    }

    #[inline]
    pub fn global_bool(&self, name: &str, default: bool) -> bool {
        self.global_var(name, if default { 1.0 } else { 0.0 }) != 0.0
    }
}

/// Zero-allocation slice-borrowing tokenizer over a `.brf` source string.
struct Tokenizer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    target_context: &'a str,
    in_our_context: bool,
    model_class: Option<&'a str>,
}

impl<'a> Tokenizer<'a> {
    fn new(src: &'a str, target_context: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            target_context,
            in_our_context: false,
            model_class: None,
        }
    }

    #[inline]
    fn next_raw_token(&mut self) -> Option<&'a str> {
        let bytes = self.bytes;
        let len = bytes.len();

        while self.pos < len {
            let b = bytes[self.pos];
            if b < 128 {
                if b == b'#' {
                    self.pos += 1;
                    while self.pos < len {
                        let cb = bytes[self.pos];
                        self.pos += 1;
                        if cb == b'\n' {
                            self.line += 1;
                            break;
                        }
                        if cb == b'\r' {
                            break;
                        }
                    }
                    continue;
                }
                if b.is_ascii_whitespace() || b == 0x0B {
                    if b == b'\n' {
                        self.line += 1;
                    }
                    self.pos += 1;
                    continue;
                }
            } else {
                let ch = self.src[self.pos..].chars().next()?;
                if ch.is_whitespace() {
                    self.pos += ch.len_utf8();
                    continue;
                }
            }

            let start = self.pos;
            while self.pos < len {
                let tb = bytes[self.pos];
                if tb < 128 {
                    if tb == b'#' || tb.is_ascii_whitespace() || tb == 0x0B {
                        break;
                    }
                    self.pos += 1;
                } else {
                    let ch = self.src[self.pos..].chars().next()?;
                    if ch.is_whitespace() {
                        break;
                    }
                    self.pos += ch.len_utf8();
                }
            }
            return Some(&self.src[start..self.pos]);
        }
        None
    }

    #[inline]
    fn next_token(&mut self) -> Option<&'a str> {
        while let Some(tok) = self.next_raw_token() {
            if let Some(ctx) = tok.strip_prefix(CONTEXT_TAG) {
                self.in_our_context = ctx == self.target_context;
            } else if let Some(model) = tok.strip_prefix(MODEL_TAG) {
                self.model_class = Some(model.trim());
            } else if self.in_our_context {
                return Some(tok);
            }
        }
        None
    }
}

struct ParserState<'a, 'f> {
    profile_name: &'a str,
    tokenizer: Tokenizer<'a>,
    lookups: &'a LookupTable,
    var_names: HashMap<String, usize, FastBuildHasher>,
    /// Tracks constant numeric assignments as `(value, do_not_change)`.
    /// Non-constant expressions store `None`, avoiding deep AST clones.
    last_assigned: Vec<Option<(f32, bool)>>,
    min_write_idx: usize,
    /// True if any declared variable could shadow `true`, `false`, or a numeric literal.
    has_literal_shadow: bool,
    foreign: Option<&'f mut CompiledContext>,
    skip_const_opt: bool,
    lookup_idx_used: Vec<bool>,
    uses_lookups: bool,
    expression_node_count: usize,
}

#[inline]
fn could_shadow_literal(name: &str) -> bool {
    name == "true"
        || name == "false"
        || matches!(
            name.as_bytes().first(),
            Some(b'0'..=b'9' | b'-' | b'+' | b'.')
        )
}

impl<'a, 'f> ParserState<'a, 'f> {
    fn err(&self, msg: impl Into<String>) -> ExprError {
        ExprError::Parse {
            profile: self.profile_name.to_owned(),
            line: self.tokenizer.line,
            message: msg.into(),
        }
    }

    fn get_or_create_var(&mut self, name: &str, create: bool) -> Option<usize> {
        if let Some(&idx) = self.var_names.get(name) {
            return Some(idx);
        }
        if !create {
            return None;
        }
        let idx = self.var_names.len();
        if could_shadow_literal(name) {
            self.has_literal_shadow = true;
        }
        self.var_names.insert(name.to_owned(), idx);
        self.last_assigned.push(None);
        Some(idx)
    }

    fn parse_expr(&mut self, level: usize, optional_token: Option<&str>) -> Result<Option<Expr>> {
        self.parse_expr_inner(level, optional_token, !self.skip_const_opt)
    }

    fn parse_expr_inner(
        &mut self,
        level: usize,
        optional_token: Option<&str>,
        allow_simplify: bool,
    ) -> Result<Option<Expr>> {
        if level > 256 {
            return Err(self.err("expression nesting depth exceeds limit (256)"));
        }
        let Some(mut expr) = self.parse_raw(level, optional_token, allow_simplify)? else {
            return Ok(None);
        };

        if let Expr::Assign { var_idx, mut value } = expr {
            if let Some((prev_val, true)) = self.last_assigned[var_idx] {
                value = Box::new(Expr::Number(prev_val));
                self.last_assigned[var_idx] = Some((prev_val, false));
            } else {
                self.last_assigned[var_idx] = value.as_number().map(|n| (n, false));
            }
            expr = Expr::Assign { var_idx, value };
        } else if allow_simplify {
            if let Expr::Variable(vidx) = expr {
                if let Some((n, _)) = self.last_assigned.get(vidx).copied().flatten() {
                    expr = Expr::Number(n);
                }
            } else {
                expr = expr.simplify()?;
            }
        }

        if level == 0 {
            let count = expr.mark_lookups_used(&mut self.lookup_idx_used);
            self.expression_node_count += count;
        }
        Ok(Some(expr))
    }

    fn check_expected(&mut self, expected: &str) -> Result<()> {
        let tok = self.tokenizer.next_token();
        if tok != Some(expected) {
            return Err(self.err(format!(
                "unexpected token: {:?}, expected: '{expected}'",
                tok
            )));
        }
        Ok(())
    }

    fn parse_raw(
        &mut self,
        level: usize,
        optional_token: Option<&str>,
        allow_simplify: bool,
    ) -> Result<Option<Expr>> {
        let mut brackets = false;
        let mut op = self.tokenizer.next_token();
        if optional_token.is_some() && op == optional_token {
            op = self.tokenizer.next_token();
        }
        if op == Some("(") {
            brackets = true;
            op = self.tokenizer.next_token();
        }
        let Some(operator) = op else {
            return if level == 0 {
                Ok(None)
            } else {
                Err(self.err("unexpected end of file"))
            };
        };

        if level == 0 && operator != "assign" {
            return Err(self.err(format!(
                "operator '{operator}' is invalid on toplevel (only 'assign' allowed)"
            )));
        }

        let expr = match operator {
            "switch" => {
                let cond = self.parse_required(level + 1, None, allow_simplify)?;
                let (opt_then, opt_else) = match cond.as_number() {
                    Some(v) if allow_simplify => (v != 0.0, v == 0.0),
                    _ => (allow_simplify, allow_simplify),
                };
                let then_br = self.parse_required(level + 1, None, opt_then)?;
                let else_br = self.parse_required(level + 1, None, opt_else)?;
                Expr::Switch {
                    cond: Box::new(cond),
                    then_br: Box::new(then_br),
                    else_br: Box::new(else_br),
                }
            }
            "if" => {
                let cond = self.parse_required(level + 1, None, allow_simplify)?;
                let (opt_then, opt_else) = match cond.as_number() {
                    Some(v) if allow_simplify => (v != 0.0, v == 0.0),
                    _ => (allow_simplify, allow_simplify),
                };
                self.check_expected("then")?;
                let then_br = self.parse_required(level + 1, None, opt_then)?;
                self.check_expected("else")?;
                let else_br = self.parse_required(level + 1, None, opt_else)?;
                Expr::Switch {
                    cond: Box::new(cond),
                    then_br: Box::new(then_br),
                    else_br: Box::new(else_br),
                }
            }
            tok if BinOp::from_token(tok).is_some() => {
                let op = BinOp::from_token(tok).unwrap();
                let lhs = self.parse_required(level + 1, None, allow_simplify)?;
                let rhs_simplify = match (op, lhs.as_number()) {
                    (BinOp::And, Some(0.0)) if allow_simplify => false,
                    (BinOp::Or, Some(v)) if allow_simplify && v != 0.0 => false,
                    _ => allow_simplify,
                };
                let rhs = self.parse_required(level + 1, None, rhs_simplify)?;
                Expr::Binary(op, Box::new(lhs), Box::new(rhs))
            }
            "not" => Expr::Not(Box::new(self.parse_required(
                level + 1,
                None,
                allow_simplify,
            )?)),
            "assign" => {
                if level > 0 {
                    return Err(self.err("assign operator within expression"));
                }
                let var = self
                    .tokenizer
                    .next_token()
                    .ok_or_else(|| self.err("unexpected end of file after 'assign'"))?;
                if var.contains('=') {
                    return Err(self.err(format!("variable name cannot contain '=': {var}")));
                }
                if var.contains(':') {
                    return Err(self.err(format!("cannot assign context-prefixed variable: {var}")));
                }
                let var_idx = self.get_or_create_var(var, true).unwrap();
                if var_idx < self.min_write_idx {
                    return Err(self.err(format!("cannot assign to readonly variable '{var}'")));
                }
                let value = self.parse_required(level + 1, Some("="), allow_simplify)?;
                Expr::Assign {
                    var_idx,
                    value: Box::new(value),
                }
            }
            other => {
                if let Some((name, values)) = other.split_once('=') {
                    self.uses_lookups = true;
                    let name_idx = self
                        .lookups
                        .name_idx(name)
                        .ok_or_else(|| self.err(format!("unknown lookup name: {name}")))?;
                    let mut mask = 0u64;
                    let mut overflow: Option<Vec<i32>> = None;
                    for p in values.split('|') {
                        let vidx = self.lookups.value_idx(name_idx, p).ok_or_else(|| {
                            if p.is_empty() {
                                self.err(format!("unknown empty lookup value for '{name}'"))
                            } else {
                                self.err(format!("unknown lookup value '{p}' for '{name}'"))
                            }
                        })?;
                        if vidx < 64 {
                            mask |= 1u64 << vidx;
                        } else {
                            let vec = overflow.get_or_insert_with(Vec::new);
                            let idx_i32 = vidx as i32;
                            if !vec.contains(&idx_i32) {
                                vec.push(idx_i32);
                            }
                        }
                    }
                    Expr::Lookup {
                        name_idx,
                        mask,
                        overflow: overflow.map(Vec::into_boxed_slice),
                    }
                } else if let Some(vname) = other.strip_prefix("v:") {
                    self.uses_lookups = true;
                    // Preserve unresolved lookup names through constant folding (matches Java)
                    Expr::VariableGet(self.lookups.name_idx(vname))
                } else if let Some((ctx_name, var_name)) = other.split_once(':') {
                    let Some(foreign) = self.foreign.as_deref_mut() else {
                        return Err(self.err(format!("unknown foreign context: {ctx_name}")));
                    };
                    if foreign.context != ctx_name {
                        return Err(self.err(format!("unknown foreign context: {ctx_name}")));
                    }
                    let fidx = foreign.output_var_index(var_name)?;
                    Expr::ForeignVariable(fidx)
                } else if !self.has_literal_shadow && other == "true" {
                    Expr::Number(1.0)
                } else if !self.has_literal_shadow && other == "false" {
                    Expr::Number(0.0)
                } else if !self.has_literal_shadow
                    && matches!(
                        other.as_bytes().first(),
                        Some(b'0'..=b'9' | b'-' | b'+' | b'.')
                    )
                    && let Ok(num) = parse_java_float(other)
                {
                    Expr::Number(num)
                } else if let Some(vidx) = self.get_or_create_var(other, false) {
                    Expr::Variable(vidx)
                } else if other == "true" {
                    Expr::Number(1.0)
                } else if other == "false" {
                    Expr::Number(0.0)
                } else if let Ok(num) = parse_java_float(other) {
                    Expr::Number(num)
                } else {
                    return Err(self.err(format!("unknown expression: {other}")));
                }
            }
        };

        if brackets {
            self.check_expected(")")?;
        }
        Ok(Some(expr))
    }

    fn parse_required(
        &mut self,
        level: usize,
        optional_token: Option<&str>,
        allow_simplify: bool,
    ) -> Result<Expr> {
        self.parse_expr_inner(level, optional_token, allow_simplify)?
            .ok_or_else(|| self.err("unexpected end of file"))
    }
}

struct ParsedGlobal {
    var_names: HashMap<String, usize, FastBuildHasher>,
    global_vars: Vec<f32>,
    last_assigned: Vec<Option<(f32, bool)>>,
    min_write_idx: usize,
    has_literal_shadow: bool,
    model_class: Option<String>,
    check_start_enabled: bool,
    uses_lookups: bool,
}

fn parse_global_context(
    profile_name: &str,
    source: &str,
    lookups: &LookupTable,
    key_values: &HashMap<String, String>,
    skip_const_opt: bool,
) -> Result<ParsedGlobal> {
    let mut state = ParserState {
        profile_name,
        tokenizer: Tokenizer::new(source, "global"),
        lookups,
        var_names: HashMap::with_capacity_and_hasher(64, FastBuildHasher),
        last_assigned: Vec::with_capacity(64),
        min_write_idx: 0,
        has_literal_shadow: false,
        foreign: None,
        skip_const_opt,
        lookup_idx_used: vec![false; lookups.len()],
        uses_lookups: false,
        expression_node_count: 0,
    };

    let mut global_exprs = Vec::new();
    for (k, v) in key_values {
        let parsed_val: f32 = if v == "true" {
            1.0
        } else if v == "false" {
            0.0
        } else {
            let num: f32 = v.parse().map_err(|_| ExprError::Parse {
                profile: profile_name.to_owned(),
                line: 0,
                message: format!("invalid override value '{v}' for '{k}'"),
            })?;
            if !num.is_finite() {
                return Err(ExprError::Parse {
                    profile: profile_name.to_owned(),
                    line: 0,
                    message: format!("non-finite override value '{v}' for '{k}'"),
                });
            }
            num
        };
        let var_idx = state.get_or_create_var(k, true).unwrap();
        state.last_assigned[var_idx] = Some((parsed_val, true));
        global_exprs.push(Expr::Assign {
            var_idx,
            value: Box::new(Expr::Number(parsed_val)),
        });
    }

    while let Some(e) = state.parse_expr(0, None)? {
        global_exprs.push(e);
    }
    let model_class = state.tokenizer.model_class.map(str::to_owned);

    // Evaluate global expressions once to obtain immutable global variable values.
    let mut global_vars = vec![0.0f32; state.var_names.len()];
    let dummy_ld = if state.uses_lookups {
        lookups.new_lookup_data()
    } else {
        Vec::new()
    };
    for e in &global_exprs {
        e.evaluate(&mut global_vars, &dummy_ld, lookups, None);
    }

    let check_start_enabled = state
        .var_names
        .get("check_start_way")
        .and_then(|&idx| global_vars.get(idx))
        .is_some_and(|&v| v == 1.0);

    let min_write_idx = global_vars.len();
    let mut last_assigned = state.last_assigned;
    if !skip_const_opt {
        for (i, &val) in global_vars.iter().enumerate() {
            last_assigned[i] = Some((val, false));
        }
    }

    Ok(ParsedGlobal {
        var_names: state.var_names,
        global_vars,
        last_assigned,
        min_write_idx,
        has_literal_shadow: state.has_literal_shadow,
        model_class,
        check_start_enabled,
        uses_lookups: state.uses_lookups,
    })
}

#[allow(clippy::too_many_arguments)]
fn parse_context_from_global(
    profile_name: &str,
    source: &str,
    context: &str,
    lookups: &LookupTable,
    builtin_vars: &[&str],
    global: &ParsedGlobal,
    foreign: Option<&mut CompiledContext>,
    skip_const_opt: bool,
) -> Result<(CompiledContext, Option<String>)> {
    let mut ctx_state = ParserState {
        profile_name,
        tokenizer: Tokenizer::new(source, context),
        lookups,
        var_names: global.var_names.clone(),
        last_assigned: global.last_assigned.clone(),
        min_write_idx: global.min_write_idx,
        has_literal_shadow: global.has_literal_shadow,
        foreign,
        skip_const_opt,
        lookup_idx_used: vec![false; lookups.len()],
        uses_lookups: false,
        expression_node_count: 0,
    };

    let mut expressions = Vec::new();
    while let Some(e) = ctx_state.parse_expr(0, None)? {
        expressions.push(e);
    }
    if expressions.is_empty() {
        return Err(ExprError::MissingContext {
            profile: profile_name.to_owned(),
            context: context.to_owned(),
        });
    }

    // Only scan source comments for `noStartWay` when `check_start_way == 1.0`.
    let mut no_start_ways = Vec::new();
    if global.check_start_enabled {
        collect_no_start_ways(source, lookups, &mut no_start_ways);
    }
    let max_no_start_key = no_start_ways.iter().map(|&(k, _)| k).max().unwrap_or(0);

    for &(nidx, _) in &no_start_ways {
        if let Some(slot) = ctx_state.lookup_idx_used.get_mut(nidx) {
            *slot = true;
        }
    }
    if context == "way"
        && let Some(incline_idx) = lookups.name_idx("incline")
        && let Some(slot) = ctx_state.lookup_idx_used.get_mut(incline_idx)
    {
        *slot = true;
    }

    let output_var_indices = builtin_vars
        .iter()
        .map(|&name| ctx_state.var_names.get(name).copied())
        .collect();

    let mut foreign_var_indices = Vec::new();
    for expr in &expressions {
        expr.collect_foreign_vars(&mut foreign_var_indices);
    }
    foreign_var_indices.sort_unstable();
    foreign_var_indices.dedup();

    // The parser introduces a local variable at its first assignment. Only that
    // assignment can read a value left behind by a previous evaluation.
    let mut assigned = vec![false; ctx_state.var_names.len()];
    let reads_previous_vars = expressions.iter().any(|expr| {
        let Expr::Assign { var_idx, value } = expr else {
            return false;
        };
        let is_first_assignment = !std::mem::replace(&mut assigned[*var_idx], true);
        is_first_assignment && value.reads_variable(*var_idx)
    });

    let program = if context == "way" {
        BytecodeProgram::compile_way(profile_name, &expressions, !reads_previous_vars)?
    } else {
        BytecodeProgram::compile(profile_name, &expressions)?
    };
    let model_class = ctx_state.tokenizer.model_class.map(str::to_owned);
    let total_vars = ctx_state.var_names.len();
    let var_names: HashMap<String, usize> = ctx_state.var_names.into_iter().collect();

    Ok((
        CompiledContext {
            context: context.to_owned(),
            expressions,
            program,
            total_vars,
            var_names,
            min_write_idx: global.min_write_idx,
            initial_global_vars: global.global_vars.clone(),
            output_var_indices,
            lookup_idx_used: ctx_state.lookup_idx_used,
            no_start_ways,
            max_no_start_key,
            expression_node_count: ctx_state.expression_node_count,
            foreign_var_indices,
            reads_previous_vars,
        },
        model_class,
    ))
}

fn collect_no_start_ways(source: &str, lookups: &LookupTable, out: &mut Vec<(usize, usize)>) {
    // Split on both `\n` and bare `\r` to match `Tokenizer` comment termination exactly.
    for line in source.split(['\n', '\r']) {
        let Some((_, comment)) = line.split_once('#') else {
            continue;
        };
        if comment.contains("noStartWay") {
            parse_no_start_way_comment(comment, lookups, out);
            if !out.is_empty() {
                return;
            }
        }
    }
}

fn parse_java_float(s: &str) -> std::result::Result<f32, std::num::ParseFloatError> {
    let trimmed = s.trim();
    let stripped = trimmed
        .strip_suffix(['f', 'F', 'd', 'D'])
        .unwrap_or(trimmed);
    stripped.parse::<f32>()
}

fn parse_no_start_way_comment(comment: &str, lookups: &LookupTable, out: &mut Vec<(usize, usize)>) {
    let mut parts = comment.trim().split('|');
    let (Some(_), Some(_), Some(_), Some(field4), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return;
    };
    let Some((_, rhs)) = field4.split_once('=') else {
        return;
    };
    for pair in rhs.trim().split(';') {
        let Some((name, val)) = pair.split_once(',') else {
            continue;
        };
        let Some(nidx) = lookups.name_idx(name.trim()) else {
            break;
        };
        if let Some(vidx) = lookups.value_idx(nidx, val.trim()) {
            out.push((nidx, vidx));
        }
    }
}

/// Extracts BRouter-Web `%param% | Description | type` declarations from a `.brf` file.
fn extract_profile_params(source: &str, way_ctx: &CompiledContext) -> Vec<ProfileParamMeta> {
    let mut params = Vec::new();
    let mut seen: HashSet<&str, FastBuildHasher> = HashSet::with_hasher(FastBuildHasher);

    for line in source.lines() {
        let Some((_, comment)) = line.split_once('#') else {
            continue;
        };
        let mut parts = comment.splitn(3, '|');
        let Some(p0) = parts.next().map(str::trim) else {
            continue;
        };
        let Some(p1) = parts.next().map(str::trim) else {
            continue;
        };
        let Some(p2) = parts.next().map(str::trim) else {
            continue;
        };
        if !(p0.starts_with('%') && p0.ends_with('%') && p0.len() > 2) {
            continue;
        }
        let name_str = &p0[1..p0.len() - 1];
        if !seen.insert(name_str) {
            continue;
        }
        let param_type = if let Some(rest) = p2.strip_prefix('[')
            && let Some((inner, _)) = rest.split_once(']')
        {
            let sep = if inner.contains('|') { '|' } else { ',' };
            let options = inner
                .split(sep)
                .filter_map(|item| {
                    let item = item.trim();
                    if item.is_empty() {
                        return None;
                    }
                    if let Some((k, v)) = item.split_once('=') {
                        Some((k.trim().to_owned(), v.trim().to_owned()))
                    } else {
                        Some((item.to_owned(), item.to_owned()))
                    }
                })
                .collect();
            ParamType::Choice { options }
        } else {
            let type_str = p2.split('|').next().unwrap_or("").trim();
            if type_str.eq_ignore_ascii_case("boolean") {
                ParamType::Boolean
            } else {
                ParamType::Number
            }
        };
        let default_value = way_ctx.global_var(name_str, 0.0);
        params.push(ProfileParamMeta {
            name: name_str.to_owned(),
            description: p1.to_owned(),
            default_value,
            param_type,
        });
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skating_pipe_choice_params_and_vm_forum_no_wrong_oneway() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let skating = CompiledProfile::from_file(
            "../../fixtures/profiles2/skating.brf",
            Arc::clone(&lookups),
            &HashMap::new(),
        )
        .unwrap();
        let ts = skating
            .declared_params
            .iter()
            .find(|p| p.name == "traffic_sensitivity")
            .expect("traffic_sensitivity param");
        match &ts.param_type {
            ParamType::Choice { options } => {
                assert_eq!(options.len(), 4);
                assert_eq!(options[0].0, "1");
                assert_eq!(options[3].0, "4");
            }
            other => panic!("expected Choice, got {other:?}"),
        }

        for name in [
            "vm-forum-liegerad-schnell.brf",
            "vm-forum-velomobil-schnell.brf",
        ] {
            let prof = CompiledProfile::from_file(
                format!("../../fixtures/profiles2/{name}"),
                Arc::clone(&lookups),
                &HashMap::new(),
            )
            .unwrap();
            assert!(
                prof.declared_params
                    .iter()
                    .any(|p| p.name == "no_wrong_oneway"),
                "{name} should declare no_wrong_oneway"
            );
        }
    }

    #[test]
    fn rejects_non_finite_overrides() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let src = "---context:global\nassign x = 1\n---context:way\nassign costfactor = x\n---context:node\nassign initialcost = 0\n";
        for bad in ["NaN", "inf", "-inf"] {
            let mut ov = HashMap::new();
            ov.insert("x".to_owned(), bad.to_owned());
            let err = CompiledProfile::compile("bad_ov", src, Arc::clone(&lookups), &ov, false)
                .expect_err("non-finite override must be rejected");
            assert!(
                err.to_string().contains("non-finite"),
                "unexpected err: {err}"
            );
        }
    }

    #[test]
    fn tokenizer_tracks_exact_lines_and_inline_comments() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let src =
            "---context:way\nassign costfactor = 1#inline comment\nassign bad = unknown_tok\n";
        let err = CompiledProfile::compile("lines", src, lookups, &HashMap::new(), false)
            .expect_err("expected parse error");
        match err {
            ExprError::Parse { line, .. } => assert_eq!(line, 3, "expected line 3, got {line}"),
            other => panic!("expected Parse error, got {other:?}"),
        }
    }

    #[test]
    fn extract_profile_params_handles_trailing_pipe_and_commas_in_pipe_choices() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let src = "\
---context:global
assign flag = 0 # %flag% | desc | boolean | extra
assign pick = 1 # %pick% | desc | [1=A, B|2=C, D] | note
---context:way
assign costfactor = 1
---context:node
assign initialcost = 0
";
        let prof = CompiledProfile::compile("params_edge", src, lookups, &HashMap::new(), false)
            .expect("compile profile");
        let flag = prof
            .declared_params
            .iter()
            .find(|p| p.name == "flag")
            .expect("flag param");
        assert_eq!(flag.param_type, ParamType::Boolean);

        let pick = prof
            .declared_params
            .iter()
            .find(|p| p.name == "pick")
            .expect("pick param");
        match &pick.param_type {
            ParamType::Choice { options } => {
                assert_eq!(
                    options,
                    &vec![
                        ("1".to_owned(), "A, B".to_owned()),
                        ("2".to_owned(), "C, D".to_owned()),
                    ]
                );
            }
            other => panic!("expected Choice, got {other:?}"),
        }
    }

    #[test]
    fn dead_boolean_short_circuit_and_metadata_lookup_retention() {
        let lookups =
            Arc::new(LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap());
        let src = "\
---context:global
assign check_start_way = true
# %noStartWay% | avoid motorways | string | tag=highway,motorway
---context:way
assign dead_and = and 0 ( divide 1 0 )
assign dead_or = or 1 ( divide 1 0 )
assign costfactor = add 1 dead_and
---context:node
assign initialcost = 0
";
        let prof = CompiledProfile::compile(
            "short_circuit_meta",
            src,
            Arc::clone(&lookups),
            &HashMap::new(),
            false,
        )
        .expect("dead short-circuit branch must not fail with DivisionByZero");
        let hw_idx = lookups.way.name_idx("highway").expect("highway lookup");
        let inc_idx = lookups.way.name_idx("incline").expect("incline lookup");
        assert!(
            prof.way.is_lookup_idx_used(hw_idx),
            "noStartWay lookup key must remain retained during tile decoding"
        );
        assert!(
            prof.way.is_lookup_idx_used(inc_idx),
            "incline lookup key must remain retained for post_elevation_check"
        );
    }
}
