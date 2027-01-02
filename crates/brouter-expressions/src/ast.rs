//! Expression AST and constant-folding optimizer matching `btools.expressions.BExpression`.

use crate::error::{ExprError, Result};
use crate::lookup::LookupTable;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Or,
    Xor,
    And,
    Add,
    Sub,
    Mul,
    Div,
    Max,
    Min,
    Eq,
    Gt,
    Lt,
}

impl BinOp {
    pub fn from_token(tok: &str) -> Option<Self> {
        Some(match tok {
            "or" => Self::Or,
            "xor" => Self::Xor,
            "and" => Self::And,
            "add" => Self::Add,
            "sub" => Self::Sub,
            "multiply" => Self::Mul,
            "divide" => Self::Div,
            "max" => Self::Max,
            "min" => Self::Min,
            "equal" => Self::Eq,
            "greater" => Self::Gt,
            "lesser" => Self::Lt,
            _ => return None,
        })
    }

    #[inline]
    fn apply(self, v1: f32, v2: f32) -> f32 {
        match self {
            Self::Or => if v1 != 0.0 || v2 != 0.0 { 1.0 } else { 0.0 },
            Self::Xor => if (v1 != 0.0) ^ (v2 != 0.0) { 1.0 } else { 0.0 },
            Self::And => if v1 != 0.0 && v2 != 0.0 { 1.0 } else { 0.0 },
            Self::Add => v1 + v2,
            Self::Sub => v1 - v2,
            Self::Mul => v1 * v2,
            Self::Div => if v2 == 0.0 { f32::INFINITY } else { v1 / v2 },
            Self::Max => if v1 > v2 { v1 } else { v2 },
            Self::Min => if v1 < v2 { v1 } else { v2 },
            Self::Eq => if v1 == v2 { 1.0 } else { 0.0 },
            Self::Gt => if v1 > v2 { 1.0 } else { 0.0 },
            Self::Lt => if v1 < v2 { 1.0 } else { 0.0 },
        }
    }
}

#[derive(Debug, Clone)]
pub enum Expr {
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Switch {
        cond: Box<Expr>,
        then_br: Box<Expr>,
        else_br: Box<Expr>,
    },
    Assign {
        var_idx: usize,
        value: Box<Expr>,
    },
    Lookup {
        name_idx: usize,
        mask: u64,
        overflow: Option<Box<[i32]>>,
    },
    Number(f32),
    Variable(usize),
    ForeignVariable(usize),
    VariableGet(Option<usize>),
}

impl Expr {
    #[inline]
    pub fn as_number(&self) -> Option<f32> {
        match *self {
            Expr::Number(v) => Some(v),
            _ => None,
        }
    }

    /// Evaluates this expression against local `vars`, `lookup_data`, and optional `foreign_vars`.
    #[inline]
    pub fn evaluate(
        &self,
        vars: &mut [f32],
        lookup_data: &[i32],
        lookups: &LookupTable,
        foreign_vars: Option<&[f32]>,
    ) -> f32 {
        match self {
            Expr::Binary(BinOp::Or, a, b) => {
                if a.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0
                    || b.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0
                {
                    1.0
                } else {
                    0.0
                }
            }
            Expr::Binary(BinOp::And, a, b) => {
                if a.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0
                    && b.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0
                {
                    1.0
                } else {
                    0.0
                }
            }
            Expr::Binary(op, a, b) => {
                let v1 = a.evaluate(vars, lookup_data, lookups, foreign_vars);
                let v2 = b.evaluate(vars, lookup_data, lookups, foreign_vars);
                op.apply(v1, v2)
            }
            Expr::Not(a) => {
                if a.evaluate(vars, lookup_data, lookups, foreign_vars) == 0.0 {
                    1.0
                } else {
                    0.0
                }
            }
            Expr::Switch {
                cond,
                then_br,
                else_br,
            } => {
                if cond.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0 {
                    then_br.evaluate(vars, lookup_data, lookups, foreign_vars)
                } else {
                    else_br.evaluate(vars, lookup_data, lookups, foreign_vars)
                }
            }
            Expr::Assign { var_idx, value } => {
                let v = value.evaluate(vars, lookup_data, lookups, foreign_vars);
                vars[*var_idx] = v;
                v
            }
            Expr::Lookup {
                name_idx,
                mask,
                overflow,
            } => {
                let v = lookup_data[*name_idx];
                let u = v as u32;
                let hit = if u < 64 {
                    ((mask >> u) & 1) != 0
                } else if let Some(extra) = overflow {
                    extra.contains(&v)
                } else {
                    false
                };
                if hit { 1.0 } else { 0.0 }
            }
            Expr::Number(n) => *n,
            Expr::Variable(idx) => vars[*idx],
            Expr::ForeignVariable(idx) => foreign_vars
                .and_then(|fv| fv.get(*idx).copied())
                .unwrap_or(0.0),
            Expr::VariableGet(name_idx) => match *name_idx {
                Some(idx) => lookups.lookup_numeric_value(lookup_data, idx),
                None => f32::NAN,
            },
        }
    }

    /// Returns true if this expression is guaranteed to evaluate to `0.0` or `1.0`.
    fn is_boolean(&self) -> bool {
        match self {
            Expr::Lookup { .. } | Expr::Not(_) => true,
            Expr::Binary(
                BinOp::Or | BinOp::Xor | BinOp::And | BinOp::Eq | BinOp::Gt | BinOp::Lt,
                _,
                _,
            ) => true,
            Expr::Number(v) => *v == 0.0 || *v == 1.0,
            Expr::Switch {
                then_br, else_br, ..
            } => then_br.is_boolean() && else_br.is_boolean(),
            _ => false,
        }
    }

    /// Returns true if this expression is guaranteed to evaluate to exact `+0.0f32` or `+1.0f32`
    /// (never `-0.0`, `NaN`, or other numbers).
    fn is_canonical_boolean(&self) -> bool {
        match self {
            Expr::Lookup { .. } | Expr::Not(_) => true,
            Expr::Binary(
                BinOp::Or | BinOp::Xor | BinOp::And | BinOp::Eq | BinOp::Gt | BinOp::Lt,
                _,
                _,
            ) => true,
            Expr::Number(v) => v.to_bits() == 0.0f32.to_bits() || v.to_bits() == 1.0f32.to_bits(),
            Expr::Switch {
                then_br, else_br, ..
            } => then_br.is_canonical_boolean() && else_br.is_canonical_boolean(),
            _ => false,
        }
    }

    /// Constant-collapsing pass matching `BExpression.tryCollapse` + `tryEvaluateConstant`.
    pub fn simplify(self) -> Result<Self> {
        let collapsed = match self {
            Expr::Binary(BinOp::Or, a, b) => match (a.as_number(), b.as_number()) {
                (Some(v), _) if v != 0.0 => Expr::Number(1.0),
                (_, Some(v)) if v != 0.0 => Expr::Number(1.0),
                (Some(v), _) if v == 0.0 && b.is_boolean() => *b,
                (_, Some(v)) if v == 0.0 && a.is_boolean() => *a,
                _ => Expr::Binary(BinOp::Or, a, b),
            },
            Expr::Binary(BinOp::And, a, b) => match (a.as_number(), b.as_number()) {
                (Some(0.0), _) | (_, Some(0.0)) => Expr::Number(0.0),
                (Some(v), _) if v != 0.0 && b.is_boolean() => *b,
                (_, Some(v)) if v != 0.0 && a.is_boolean() => *a,
                _ => Expr::Binary(BinOp::And, a, b),
            },
            Expr::Binary(BinOp::Add, a, b) => match (a.as_number(), b.as_number()) {
                (Some(0.0), _) => *b,
                (_, Some(0.0)) => *a,
                _ => Expr::Binary(BinOp::Add, a, b),
            },
            Expr::Binary(BinOp::Sub, a, b) => match b.as_number() {
                // Strictly +0.0: (-0.0) - (-0.0) == +0.0, not -0.0.
                Some(v) if v.to_bits() == 0.0f32.to_bits() => *a,
                _ => Expr::Binary(BinOp::Sub, a, b),
            },
            Expr::Binary(BinOp::Mul, a, b) => match (a.as_number(), b.as_number()) {
                (Some(1.0), _) => *b,
                (_, Some(1.0)) => *a,
                _ => Expr::Binary(BinOp::Mul, a, b),
            },
            Expr::Not(inner) => match *inner {
                Expr::Not(x) if x.is_canonical_boolean() => *x,
                other => Expr::Not(Box::new(other)),
            },
            Expr::Switch {
                cond,
                then_br,
                else_br,
            } => match cond.as_number() {
                Some(v) => if v == 0.0 { *else_br } else { *then_br },
                None => Expr::Switch {
                    cond,
                    then_br,
                    else_br,
                },
            },
            other => other,
        };

        match &collapsed {
            Expr::Not(a) => {
                if let Some(v) = a.as_number() {
                    return Ok(Expr::Number(if v == 0.0 { 1.0 } else { 0.0 }));
                }
            }
            Expr::Binary(op, a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    if *op == BinOp::Div && v2 == 0.0 {
                        return Err(ExprError::DivisionByZero);
                    }
                    return Ok(Expr::Number(op.apply(v1, v2)));
                }
            }
            _ => {}
        }
        Ok(collapsed)
    }

    /// Marks all lookup indices still referenced in this (post-optimization) AST.
    pub fn mark_lookups_used(&self, used: &mut [bool]) -> usize {
        match self {
            Expr::Lookup { name_idx, .. } => {
                if let Some(slot) = used.get_mut(*name_idx) {
                    *slot = true;
                }
                1
            }
            Expr::VariableGet(maybe_idx) => {
                if let Some(idx) = *maybe_idx
                    && let Some(slot) = used.get_mut(idx)
                {
                    *slot = true;
                }
                1
            }
            Expr::Not(a) | Expr::Assign { value: a, .. } => 1 + a.mark_lookups_used(used),
            Expr::Binary(_, a, b) => 1 + a.mark_lookups_used(used) + b.mark_lookups_used(used),
            Expr::Switch {
                cond,
                then_br,
                else_br,
            } => {
                1 + cond.mark_lookups_used(used)
                    + then_br.mark_lookups_used(used)
                    + else_br.mark_lookups_used(used)
            }
            Expr::Number(_) | Expr::Variable(_) | Expr::ForeignVariable(_) => 1,
        }
    }

    /// Collects all `Expr::ForeignVariable(idx)` indices still referenced in this (post-optimization) AST.
    pub(crate) fn collect_foreign_vars(&self, out: &mut Vec<usize>) {
        match self {
            Expr::ForeignVariable(idx) => out.push(*idx),
            Expr::Not(a) | Expr::Assign { value: a, .. } => a.collect_foreign_vars(out),
            Expr::Binary(_, a, b) => {
                a.collect_foreign_vars(out);
                b.collect_foreign_vars(out);
            }
            Expr::Switch {
                cond,
                then_br,
                else_br,
            } => {
                cond.collect_foreign_vars(out);
                then_br.collect_foreign_vars(out);
                else_br.collect_foreign_vars(out);
            }
            Expr::Lookup { .. } | Expr::Number(_) | Expr::Variable(_) | Expr::VariableGet(_) => {}
        }
    }

    pub(crate) fn reads_variable(&self, index: usize) -> bool {
        match self {
            Expr::Variable(i) => *i == index,
            Expr::Not(a) | Expr::Assign { value: a, .. } => a.reads_variable(index),
            Expr::Binary(_, a, b) => a.reads_variable(index) || b.reads_variable(index),
            Expr::Switch {
                cond,
                then_br,
                else_br,
            } => {
                cond.reads_variable(index)
                    || then_br.reads_variable(index)
                    || else_br.reads_variable(index)
            }
            Expr::Lookup { .. }
            | Expr::Number(_)
            | Expr::ForeignVariable(_)
            | Expr::VariableGet(_) => false,
        }
    }
}
