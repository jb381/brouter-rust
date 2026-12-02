//! Expression AST and constant-folding optimizer matching `btools.expressions.BExpression`.

use crate::lookup::LookupTable;

#[derive(Debug, Clone)]
pub enum Expr {
    Or(Box<Expr>, Box<Expr>),
    Xor(Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Div(Box<Expr>, Box<Expr>),
    Max(Box<Expr>, Box<Expr>),
    Min(Box<Expr>, Box<Expr>),
    Eq(Box<Expr>, Box<Expr>),
    Gt(Box<Expr>, Box<Expr>),
    Lt(Box<Expr>, Box<Expr>),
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
        value_indices: Vec<i32>,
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
            Expr::Or(a, b) => {
                if a.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0
                    || b.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0
                {
                    1.0
                } else {
                    0.0
                }
            }
            Expr::Xor(a, b) => {
                let va = a.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0;
                let vb = b.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0;
                if va ^ vb { 1.0 } else { 0.0 }
            }
            Expr::And(a, b) => {
                if a.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0
                    && b.evaluate(vars, lookup_data, lookups, foreign_vars) != 0.0
                {
                    1.0
                } else {
                    0.0
                }
            }
            Expr::Not(a) => {
                if a.evaluate(vars, lookup_data, lookups, foreign_vars) == 0.0 {
                    1.0
                } else {
                    0.0
                }
            }
            Expr::Add(a, b) => {
                a.evaluate(vars, lookup_data, lookups, foreign_vars)
                    + b.evaluate(vars, lookup_data, lookups, foreign_vars)
            }
            Expr::Sub(a, b) => {
                a.evaluate(vars, lookup_data, lookups, foreign_vars)
                    - b.evaluate(vars, lookup_data, lookups, foreign_vars)
            }
            Expr::Mul(a, b) => {
                a.evaluate(vars, lookup_data, lookups, foreign_vars)
                    * b.evaluate(vars, lookup_data, lookups, foreign_vars)
            }
            Expr::Div(a, b) => {
                let lhs = a.evaluate(vars, lookup_data, lookups, foreign_vars);
                let rhs = b.evaluate(vars, lookup_data, lookups, foreign_vars);
                if rhs == 0.0 {
                    f32::INFINITY
                } else {
                    lhs / rhs
                }
            }
            Expr::Max(a, b) => {
                let v1 = a.evaluate(vars, lookup_data, lookups, foreign_vars);
                let v2 = b.evaluate(vars, lookup_data, lookups, foreign_vars);
                if v1 > v2 { v1 } else { v2 }
            }
            Expr::Min(a, b) => {
                let v1 = a.evaluate(vars, lookup_data, lookups, foreign_vars);
                let v2 = b.evaluate(vars, lookup_data, lookups, foreign_vars);
                if v1 < v2 { v1 } else { v2 }
            }
            Expr::Eq(a, b) => {
                if a.evaluate(vars, lookup_data, lookups, foreign_vars)
                    == b.evaluate(vars, lookup_data, lookups, foreign_vars)
                {
                    1.0
                } else {
                    0.0
                }
            }
            Expr::Gt(a, b) => {
                if a.evaluate(vars, lookup_data, lookups, foreign_vars)
                    > b.evaluate(vars, lookup_data, lookups, foreign_vars)
                {
                    1.0
                } else {
                    0.0
                }
            }
            Expr::Lt(a, b) => {
                if a.evaluate(vars, lookup_data, lookups, foreign_vars)
                    < b.evaluate(vars, lookup_data, lookups, foreign_vars)
                {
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
                value_indices,
            } => {
                let cur = lookup_data[*name_idx];
                if value_indices.contains(&cur) {
                    1.0
                } else {
                    0.0
                }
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

    /// Constant-collapsing pass matching `BExpression.tryCollapse` + `tryEvaluateConstant`.
    pub fn simplify(self) -> crate::error::Result<Self> {
        let collapsed = match self {
            Expr::Or(a, b) => match (a.as_number(), b.as_number()) {
                (Some(v), _) => {
                    if v != 0.0 {
                        Expr::Number(v)
                    } else {
                        *b
                    }
                }
                (_, Some(v)) => {
                    if v != 0.0 {
                        Expr::Number(v)
                    } else {
                        *a
                    }
                }
                _ => Expr::Or(a, b),
            },
            Expr::And(a, b) => match (a.as_number(), b.as_number()) {
                (Some(v), _) => {
                    if v == 0.0 {
                        Expr::Number(0.0)
                    } else {
                        *b
                    }
                }
                (_, Some(v)) => {
                    if v == 0.0 {
                        Expr::Number(0.0)
                    } else {
                        *a
                    }
                }
                _ => Expr::And(a, b),
            },
            Expr::Add(a, b) => match (a.as_number(), b.as_number()) {
                (Some(0.0), _) => *b,
                (_, Some(0.0)) => *a,
                _ => Expr::Add(a, b),
            },
            Expr::Switch {
                cond,
                then_br,
                else_br,
            } => match cond.as_number() {
                Some(v) => {
                    if v == 0.0 {
                        *else_br
                    } else {
                        *then_br
                    }
                }
                None => Expr::Switch {
                    cond,
                    then_br,
                    else_br,
                },
            },
            other => other,
        };

        // Constant evaluation when all operands are Number
        match &collapsed {
            Expr::Not(a) => {
                if let Some(v) = a.as_number() {
                    return Ok(Expr::Number(if v == 0.0 { 1.0 } else { 0.0 }));
                }
            }
            Expr::Or(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(if v1 != 0.0 || v2 != 0.0 { 1.0 } else { 0.0 }));
                }
            }
            Expr::Xor(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(if (v1 != 0.0) ^ (v2 != 0.0) { 1.0 } else { 0.0 }));
                }
            }
            Expr::And(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(if v1 != 0.0 && v2 != 0.0 { 1.0 } else { 0.0 }));
                }
            }
            Expr::Add(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(v1 + v2));
                }
            }
            Expr::Sub(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(v1 - v2));
                }
            }
            Expr::Mul(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(v1 * v2));
                }
            }
            Expr::Div(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    if v2 == 0.0 {
                        return Err(crate::error::ExprError::DivisionByZero);
                    }
                    return Ok(Expr::Number(v1 / v2));
                }
            }
            Expr::Max(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(if v1 > v2 { v1 } else { v2 }));
                }
            }
            Expr::Min(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(if v1 < v2 { v1 } else { v2 }));
                }
            }
            Expr::Eq(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(if v1 == v2 { 1.0 } else { 0.0 }));
                }
            }
            Expr::Gt(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(if v1 > v2 { 1.0 } else { 0.0 }));
                }
            }
            Expr::Lt(a, b) => {
                if let (Some(v1), Some(v2)) = (a.as_number(), b.as_number()) {
                    return Ok(Expr::Number(if v1 < v2 { 1.0 } else { 0.0 }));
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
                if let Some(idx) = *maybe_idx {
                    if let Some(slot) = used.get_mut(idx) {
                        *slot = true;
                    }
                }
                1
            }
            Expr::Not(a) | Expr::Assign { value: a, .. } => 1 + a.mark_lookups_used(used),
            Expr::Or(a, b)
            | Expr::Xor(a, b)
            | Expr::And(a, b)
            | Expr::Add(a, b)
            | Expr::Sub(a, b)
            | Expr::Mul(a, b)
            | Expr::Div(a, b)
            | Expr::Max(a, b)
            | Expr::Min(a, b)
            | Expr::Eq(a, b)
            | Expr::Gt(a, b)
            | Expr::Lt(a, b) => 1 + a.mark_lookups_used(used) + b.mark_lookups_used(used),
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
}
