//! `.brf` profile parser, constant optimizer, and `%param%` metadata extractor.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::ast::Expr;
use crate::error::{ExprError, Result};
use crate::lookup::{LookupMetadata, LookupTable};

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
    pub expression_node_count: usize,
}

impl CompiledContext {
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

    pub fn set_all_tags_used(&mut self) {
        self.lookup_idx_used.fill(true);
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
#[derive(Debug, Clone)]
pub struct CompiledProfile {
    pub name: String,
    pub lookups: Arc<LookupMetadata>,
    pub model_class: Option<String>,
    pub way: CompiledContext,
    pub node: CompiledContext,
    pub declared_params: Vec<ProfileParamMeta>,
}

impl CompiledProfile {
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
        let (mut way_ctx, model_class) = parse_context_with_global(
            name,
            source,
            "way",
            &lookups.way,
            WAY_BUILTIN_VARS,
            key_values,
            None,
            skip_constant_optimization,
        )?;

        let (node_ctx, node_model) = parse_context_with_global(
            name,
            source,
            "node",
            &lookups.node,
            NODE_BUILTIN_VARS,
            key_values,
            Some(&mut way_ctx),
            skip_constant_optimization,
        )?;

        let declared_params = extract_profile_params(source, &way_ctx);

        Ok(Self {
            name: name.to_owned(),
            lookups,
            model_class: model_class.or(node_model),
            way: way_ctx,
            node: node_ctx,
            declared_params,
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

struct Tokenizer<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    line: usize,
    target_context: String,
    in_our_context: bool,
    model_class: Option<String>,
    comments: Vec<String>,
}

impl<'a> Tokenizer<'a> {
    fn new(src: &'a str, target_context: &str) -> Self {
        Self {
            chars: src.chars().peekable(),
            line: 1,
            target_context: target_context.to_owned(),
            in_our_context: false,
            model_class: None,
            comments: Vec::new(),
        }
    }

    fn next_raw_token(&mut self) -> Option<String> {
        let mut sb = String::new();
        let mut in_comment = false;
        let mut comment = String::new();

        for c in self.chars.by_ref() {
            if c == '\n' {
                self.line += 1;
            }
            if in_comment {
                if c == '\r' || c == '\n' {
                    in_comment = false;
                    self.comments.push(std::mem::take(&mut comment));
                } else {
                    comment.push(c);
                }
                continue;
            }
            if c.is_whitespace() {
                if !sb.is_empty() {
                    return Some(sb);
                }
                continue;
            }
            if c == '#' && sb.is_empty() {
                in_comment = true;
            } else {
                sb.push(c);
            }
        }
        if in_comment && !comment.is_empty() {
            self.comments.push(comment);
        }
        if sb.is_empty() { None } else { Some(sb) }
    }

    fn next_token(&mut self) -> Option<String> {
        while let Some(tok) = self.next_raw_token() {
            if let Some(ctx) = tok.strip_prefix(CONTEXT_TAG) {
                self.in_our_context = ctx == self.target_context;
            } else if let Some(model) = tok.strip_prefix(MODEL_TAG) {
                self.model_class = Some(model.trim().to_owned());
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
    var_names: HashMap<String, usize>,
    last_assigned: Vec<Option<(Expr, bool)>>, // (expr, do_not_change)
    min_write_idx: usize,
    foreign: Option<&'f mut CompiledContext>,
    skip_const_opt: bool,
    lookup_idx_used: Vec<bool>,
    expression_node_count: usize,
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
        self.var_names.insert(name.to_owned(), idx);
        self.last_assigned.push(None);
        Some(idx)
    }

    fn parse_expr(&mut self, level: usize, optional_token: Option<&str>) -> Result<Option<Expr>> {
        if level > 256 {
            return Err(self.err("expression nesting depth exceeds limit (256)"));
        }
        let Some(mut expr) = self.parse_raw(level, optional_token)? else {
            return Ok(None);
        };

        if let Expr::Assign { var_idx, mut value } = expr {
            if let Some((prev_expr, true)) = self.last_assigned[var_idx].clone() {
                value = Box::new(prev_expr);
                self.last_assigned[var_idx] = Some((*value.clone(), false));
            } else {
                self.last_assigned[var_idx] = Some((*value.clone(), false));
            }
            expr = Expr::Assign { var_idx, value };
        } else if !self.skip_const_opt {
            if let Expr::Variable(vidx) = expr {
                if let Some((Expr::Number(n), _)) = self.last_assigned.get(vidx).and_then(|o| o.as_ref()) {
                    expr = Expr::Number(*n);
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
        if tok.as_deref() != Some(expected) {
            return Err(self.err(format!(
                "unexpected token: {:?}, expected: '{expected}'",
                tok
            )));
        }
        Ok(())
    }

    fn parse_raw(&mut self, level: usize, optional_token: Option<&str>) -> Result<Option<Expr>> {
        let mut brackets = false;
        let mut op = self.tokenizer.next_token();
        if optional_token.is_some() && op.as_deref() == optional_token {
            op = self.tokenizer.next_token();
        }
        if op.as_deref() == Some("(") {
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

        let expr = match operator.as_str() {
            "switch" => {
                let cond = self.parse_required(level + 1, None)?;
                let then_br = self.parse_required(level + 1, None)?;
                let else_br = self.parse_required(level + 1, None)?;
                Expr::Switch {
                    cond: Box::new(cond),
                    then_br: Box::new(then_br),
                    else_br: Box::new(else_br),
                }
            }
            "if" => {
                let cond = self.parse_required(level + 1, None)?;
                self.check_expected("then")?;
                let then_br = self.parse_required(level + 1, None)?;
                self.check_expected("else")?;
                let else_br = self.parse_required(level + 1, None)?;
                Expr::Switch {
                    cond: Box::new(cond),
                    then_br: Box::new(then_br),
                    else_br: Box::new(else_br),
                }
            }
            "or" => Expr::Or(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "xor" => Expr::Xor(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "and" => Expr::And(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "add" => Expr::Add(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "sub" => Expr::Sub(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "multiply" => Expr::Mul(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "divide" => Expr::Div(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "max" => Expr::Max(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "min" => Expr::Min(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "equal" => Expr::Eq(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "greater" => Expr::Gt(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "lesser" => Expr::Lt(
                Box::new(self.parse_required(level + 1, None)?),
                Box::new(self.parse_required(level + 1, None)?),
            ),
            "not" => Expr::Not(Box::new(self.parse_required(level + 1, None)?)),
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
                    return Err(self.err(format!(
                        "cannot assign context-prefixed variable: {var}"
                    )));
                }
                let var_idx = self.get_or_create_var(&var, true).unwrap();
                if var_idx < self.min_write_idx {
                    return Err(self.err(format!("cannot assign to readonly variable '{var}'")));
                }
                let value = self.parse_required(level + 1, Some("="))?;
                Expr::Assign {
                    var_idx,
                    value: Box::new(value),
                }
            }
            other => {
                if let Some((name, values)) = other.split_once('=') {
                    let name_idx = self
                        .lookups
                        .name_idx(name)
                        .ok_or_else(|| self.err(format!("unknown lookup name: {name}")))?;
                    let mut value_indices = Vec::new();
                    let parts: Vec<&str> = values.split('|').filter(|s| !s.is_empty()).collect();
                    if parts.is_empty() {
                        let vidx = self.lookups.value_idx(name_idx, "").ok_or_else(|| {
                            self.err(format!("unknown empty lookup value for '{name}'"))
                        })?;
                        value_indices.push(vidx as i32);
                    } else {
                        for p in parts {
                            let vidx = self.lookups.value_idx(name_idx, p).ok_or_else(|| {
                                self.err(format!("unknown lookup value '{p}' for '{name}'"))
                            })?;
                            value_indices.push(vidx as i32);
                        }
                    }
                    Expr::Lookup {
                        name_idx,
                        value_indices,
                    }
                } else if let Some(vname) = other.strip_prefix("v:") {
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

    fn parse_required(&mut self, level: usize, optional_token: Option<&str>) -> Result<Expr> {
        self.parse_expr(level, optional_token)?
            .ok_or_else(|| self.err("unexpected end of file"))
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_context_with_global(
    profile_name: &str,
    source: &str,
    context: &str,
    lookups: &LookupTable,
    builtin_vars: &[&str],
    key_values: &HashMap<String, String>,
    foreign: Option<&mut CompiledContext>,
    skip_const_opt: bool,
) -> Result<(CompiledContext, Option<String>)> {
    // 1. Parse and evaluate `---context:global` (read-only base variables)
    let mut state = ParserState {
        profile_name,
        tokenizer: Tokenizer::new(source, "global"),
        lookups,
        var_names: HashMap::new(),
        last_assigned: Vec::new(),
        min_write_idx: 0,
        foreign: None,
        skip_const_opt,
        lookup_idx_used: vec![false; lookups.len()],
        expression_node_count: 0,
    };

    let mut global_exprs = Vec::new();
    for (k, v) in key_values {
        let parsed_val: f32 = if v == "true" {
            1.0
        } else if v == "false" {
            0.0
        } else {
            v.parse().map_err(|_| ExprError::Parse {
                profile: profile_name.to_owned(),
                line: 0,
                message: format!("invalid override value '{v}' for '{k}'"),
            })?
        };
        let var_idx = state.get_or_create_var(k, true).unwrap();
        let num_expr = Expr::Number(parsed_val);
        state.last_assigned[var_idx] = Some((num_expr.clone(), true));
        global_exprs.push(Expr::Assign {
            var_idx,
            value: Box::new(num_expr),
        });
    }

    while let Some(e) = state.parse_expr(0, None)? {
        global_exprs.push(e);
    }
    let global_model = state.tokenizer.model_class.clone();

    // Evaluate global expressions once to obtain immutable global variable values.
    let mut global_vars = vec![0.0f32; state.var_names.len()];
    let dummy_ld = lookups.new_lookup_data();
    for e in &global_exprs {
        e.evaluate(&mut global_vars, &dummy_ld, lookups, None);
    }

    // Parse any `noStartWay` comments from global section if `check_start_way` == 1.0
    let mut no_start_ways = Vec::new();
    let check_start_enabled = state
        .var_names
        .get("check_start_way")
        .and_then(|&idx| global_vars.get(idx))
        .is_some_and(|&v| v == 1.0);
    if check_start_enabled {
        for c in &state.tokenizer.comments {
            if no_start_ways.is_empty() && c.contains("noStartWay") {
                parse_no_start_way_comment(c, lookups, &mut no_start_ways);
            }
        }
    }

    // 2. Parse actual context (`way` or `node`)
    let min_write_idx = global_vars.len();
    // Freeze global values as constants in last_assigned if optimization is enabled
    let mut last_assigned = state.last_assigned;
    if !skip_const_opt {
        for (i, &val) in global_vars.iter().enumerate() {
            last_assigned[i] = Some((Expr::Number(val), false));
        }
    }

    let mut ctx_state = ParserState {
        profile_name,
        tokenizer: Tokenizer::new(source, context),
        lookups,
        var_names: state.var_names,
        last_assigned,
        min_write_idx,
        foreign,
        skip_const_opt,
        lookup_idx_used: vec![false; lookups.len()],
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
    if check_start_enabled && no_start_ways.is_empty() {
        for c in &ctx_state.tokenizer.comments {
            if no_start_ways.is_empty() && c.contains("noStartWay") {
                parse_no_start_way_comment(c, lookups, &mut no_start_ways);
            }
        }
    }

    let output_var_indices = builtin_vars
        .iter()
        .map(|&name| ctx_state.var_names.get(name).copied())
        .collect();

    let model_class = global_model.or(ctx_state.tokenizer.model_class);

    Ok((
        CompiledContext {
            context: context.to_owned(),
            expressions,
            total_vars: ctx_state.var_names.len(),
            var_names: ctx_state.var_names,
            min_write_idx,
            initial_global_vars: global_vars,
            output_var_indices,
            lookup_idx_used: ctx_state.lookup_idx_used,
            no_start_ways,
            expression_node_count: ctx_state.expression_node_count,
        },
        model_class,
    ))
}

fn parse_java_float(s: &str) -> std::result::Result<f32, std::num::ParseFloatError> {
    let trimmed = s.trim();
    let stripped = trimmed
        .strip_suffix(['f', 'F', 'd', 'D'])
        .unwrap_or(trimmed);
    stripped.parse::<f32>()
}

fn parse_no_start_way_comment(
    comment: &str,
    lookups: &LookupTable,
    out: &mut Vec<(usize, usize)>,
) {
    let parts: Vec<&str> = comment.trim().split('|').collect();
    if parts.len() != 4 {
        return;
    }
    let Some((_, rhs)) = parts[3].split_once('=') else {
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
    let mut seen = HashMap::<String, usize>::new();

    for line in source.lines() {
        let Some((_, comment)) = line.split_once('#') else {
            continue;
        };
        let parts: Vec<&str> = comment.split('|').map(str::trim).collect();
        if parts.len() < 3 {
            continue;
        }
        let name_tok = parts[0];
        if !(name_tok.starts_with('%') && name_tok.ends_with('%') && name_tok.len() > 2) {
            continue;
        }
        let name = name_tok[1..name_tok.len() - 1].to_owned();
        if seen.contains_key(&name) {
            continue;
        }
        let description = parts[1].to_owned();
        let type_str = parts[2];
        let param_type = if type_str.eq_ignore_ascii_case("boolean") {
            ParamType::Boolean
        } else if type_str.starts_with('[') && type_str.ends_with(']') {
            let inner = &type_str[1..type_str.len() - 1];
            let options = inner
                .split(',')
                .filter_map(|item| {
                    let (k, v) = item.trim().split_once('=')?;
                    Some((k.trim().to_owned(), v.trim().to_owned()))
                })
                .collect();
            ParamType::Choice { options }
        } else {
            ParamType::Number
        };
        let default_value = way_ctx.global_var(&name, 0.0);
        seen.insert(name.clone(), params.len());
        params.push(ProfileParamMeta {
            name,
            description,
            default_value,
            param_type,
        });
    }
    params
}
