//! Flat linear bytecode VM for compiled BRouter `.brf` expression contexts.
//!
//! Compiles an AST expression list (`&[Expr]`) into a compact, cache-friendly sequence
//! of 16-byte `Instr` values with inline `u64` bitmasks, inline `f32` constants, and
//! relative forward jump offsets using short-circuit boolean jump threading.

use crate::ast::{BinOp, Expr};
use crate::error::{ExprError, Result};
use crate::lookup::LookupTable;

/// Compact comparison operator used by fused var-vs-const branch superinstructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CmpOp {
    Eq,
    Gt,
    Lt,
}

#[inline(always)]
fn eval_cmp(lhs: f32, op: CmpOp, rhs: f32) -> bool {
    match op {
        CmpOp::Eq => lhs == rhs,
        CmpOp::Gt => lhs > rhs,
        CmpOp::Lt => lhs < rhs,
    }
}

/// Compact <=16-byte VM instruction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Instr {
    /// Push a literal `f32` constant onto the operand stack.
    PushConst(f32),
    /// Load local/global variable `vars[idx]` onto the stack.
    LoadVar(u32),
    /// Pop top of stack and store into `vars[idx]`.
    StoreVar(u32),
    /// Store top of stack into `vars[idx]` without popping (only for manual nested `Assign`).
    DupStoreVar(u32),
    /// Store a constant directly into `vars[idx]` without touching the operand stack.
    StoreConst {
        var_idx: u32,
        value: f32,
    },
    /// Load foreign variable `foreign_vars.get(idx).unwrap_or(0.0)` onto the stack.
    LoadForeign(u32),
    /// Evaluate numeric lookup `v:<name>` (`lookups.lookup_numeric_value(lookup_data, idx)`).
    VarGet(u32),
    /// Fast branchless `u64` bitmask tag lookup (`(val as u32) < 64 && (mask >> val) & 1 != 0`).
    LookupMask {
        name_idx: u32,
        mask: u64,
    },
    /// Tag lookup with fallback table for value indices `>= 64`.
    LookupOverflow(u32),
    /// Fused `LookupMask` + `JumpIfZero`: skip `rel` instructions if lookup does NOT match.
    JumpIfLookupFalse {
        name_idx: u16,
        rel: u32,
        mask: u64,
    },
    /// Fused `LookupMask` + `JumpIfNonZero`: skip `rel` instructions if lookup DOES match.
    JumpIfLookupTrue {
        name_idx: u16,
        rel: u32,
        mask: u64,
    },
    /// Fused `LoadVar` + `JumpIfZero`: skip `rel` instructions if `vars[var_idx] == 0.0`.
    JumpIfVarZero {
        var_idx: u16,
        rel: u32,
    },
    /// Fused `LoadVar` + `JumpIfNonZero`: skip `rel` instructions if `vars[var_idx] != 0.0`.
    JumpIfVarNonZero {
        var_idx: u16,
        rel: u32,
    },
    /// Fused `LoadVar` + `PushConst` + `Eq`/`Gt`/`Lt` + `JumpIfZero`: skip `rel` if comparison is false (incl. `NaN`).
    JumpIfVarCmpConstFalse {
        op: CmpOp,
        var_idx: u16,
        rel: u32,
        value: f32,
    },
    /// Fused `LoadVar` + `PushConst` + `Eq`/`Gt`/`Lt` + `JumpIfNonZero`: skip `rel` if comparison is true (excl. `NaN`).
    JumpIfVarCmpConstTrue {
        op: CmpOp,
        var_idx: u16,
        rel: u32,
        value: f32,
    },
    /// Fused `PushConst(c)` + `Add`: `top += c`.
    AddConst(f32),
    /// Fused `PushConst(c)` + `Mul`: `top *= c`.
    MulConst(f32),
    /// Logical negation: `if top == 0.0 { 1.0 } else { 0.0 }` (NaN -> 0.0, -0.0 -> 1.0).
    Not,
    /// Canonical boolean conversion: `if top != 0.0 { 1.0 } else { 0.0 }` (NaN -> 1.0, -0.0 -> +0.0).
    ToBool,
    /// Binary arithmetic / comparison / boolean ops (pop `v2`, update `v1` in-place).
    Add,
    Sub,
    Mul,
    Div,
    Max,
    Min,
    Eq,
    Gt,
    Lt,
    Xor,
    /// Unconditional forward jump: `pc += rel`.
    Jump(u32),
    /// Pop condition; if `cond == 0.0` (including `-0.0`, excluding `NaN`), `pc += rel`.
    JumpIfZero(u32),
    /// Pop condition; if `cond != 0.0` (including `NaN`, excluding `±0.0`), `pc += rel`.
    JumpIfNonZero(u32),
    /// Short-circuit `And`: if `top == 0.0`, canonicalize top to `+0.0` and `pc += rel`; else pop.
    AndShortCircuit(u32),
    /// Short-circuit `Or`: if `top != 0.0`, replace top with `1.0` and `pc += rel`; else pop.
    OrShortCircuit(u32),
    /// Discard top of stack (for non-`Assign` top-level expressions).
    Pop,
}

const _: () = assert!(std::mem::size_of::<Instr>() <= 16);

/// Immutable, flat linear bytecode program for one expression context (`way` or `node`).
#[derive(Debug, Clone, Default)]
pub struct BytecodeProgram {
    pub code: Vec<Instr>,
    /// Direction-dependent inverse-pass slice for `---context:way` (when `!reads_previous_vars`).
    /// `Some(empty)` means the way program does not depend on `reversedirection` at all.
    pub rev_code: Option<Vec<Instr>>,
    overflows: Vec<OverflowLookup>,
    pub max_stack: usize,
    pub uses_foreign_vars: bool,
}

#[derive(Debug, Clone)]
struct OverflowLookup {
    name_idx: usize,
    mask: u64,
    values: Box<[i32]>,
}

impl BytecodeProgram {
    /// Compiles a list of top-level AST expressions into flat linear bytecode.
    pub fn compile(profile_name: &str, expressions: &[Expr]) -> Result<Self> {
        Self::compile_inner(profile_name, expressions, false)
    }

    /// Compiles a `way` context, optionally computing a sound inverse-pass slice containing
    /// only statements affected by lookup slot 0 (`reversedirection`).
    pub fn compile_way(
        profile_name: &str,
        expressions: &[Expr],
        enable_rev_slice: bool,
    ) -> Result<Self> {
        Self::compile_inner(profile_name, expressions, enable_rev_slice)
    }

    fn compile_inner(
        profile_name: &str,
        expressions: &[Expr],
        enable_rev_slice: bool,
    ) -> Result<Self> {
        let mut compiler = Compiler {
            profile_name,
            code: Vec::with_capacity(expressions.len() * 4),
            overflows: Vec::new(),
            max_stack: 0,
            uses_foreign_vars: false,
        };
        for expr in expressions {
            compiler.compile_stmt(expr)?;
        }
        let main_code = std::mem::take(&mut compiler.code);
        let rev_code = if enable_rev_slice && let Some(indices) = compute_rev_slice(expressions) {
            if indices.is_empty() {
                Some(Vec::new())
            } else {
                compiler.code.reserve(indices.len() * 4);
                for idx in indices {
                    compiler.compile_stmt(&expressions[idx])?;
                }
                Some(std::mem::take(&mut compiler.code))
            }
        } else {
            None
        };
        Ok(Self {
            code: main_code,
            rev_code,
            overflows: compiler.overflows,
            max_stack: compiler.max_stack,
            uses_foreign_vars: compiler.uses_foreign_vars,
        })
    }

    /// Executes this bytecode program against `vars`, `lookup_data`, `lookups`, and optional `foreign_vars`,
    /// reusing the caller's `scratch` operand stack with zero per-call allocation or zero-fill.
    #[inline]
    pub fn execute(
        &self,
        vars: &mut [f32],
        lookup_data: &[i32],
        lookups: &LookupTable,
        foreign_vars: Option<&[f32]>,
        scratch: &mut Vec<f32>,
    ) {
        self.execute_slice(
            self.code.as_slice(),
            vars,
            lookup_data,
            lookups,
            foreign_vars,
            scratch,
        );
    }

    /// Executes the precomputed direction-dependent inverse-pass slice (or `code` when absent).
    ///
    /// Precondition: `vars` must still hold the result of a full [`Self::execute`] run on the
    /// same `lookup_data` with slot 0 (`reversedirection`) equal to `0`.
    #[inline]
    pub fn execute_rev(
        &self,
        vars: &mut [f32],
        lookup_data: &[i32],
        lookups: &LookupTable,
        foreign_vars: Option<&[f32]>,
        scratch: &mut Vec<f32>,
    ) {
        let code = self.rev_code.as_deref().unwrap_or(self.code.as_slice());
        self.execute_slice(code, vars, lookup_data, lookups, foreign_vars, scratch);
    }

    #[inline(always)]
    fn execute_slice(
        &self,
        code: &[Instr],
        vars: &mut [f32],
        lookup_data: &[i32],
        lookups: &LookupTable,
        foreign_vars: Option<&[f32]>,
        scratch: &mut Vec<f32>,
    ) {
        if scratch.len() < self.max_stack {
            scratch.resize(self.max_stack, 0.0);
        }
        let stack = scratch.as_mut_slice();
        let overflows = self.overflows.as_slice();
        let mut pc = 0usize;
        let mut sp = 0usize;

        while pc < code.len() {
            let instr = code[pc];
            pc += 1;
            match instr {
                Instr::PushConst(v) => {
                    stack[sp] = v;
                    sp += 1;
                }
                Instr::LoadVar(idx) => {
                    stack[sp] = vars[idx as usize];
                    sp += 1;
                }
                Instr::StoreVar(idx) => {
                    sp -= 1;
                    vars[idx as usize] = stack[sp];
                }
                Instr::DupStoreVar(idx) => {
                    vars[idx as usize] = stack[sp - 1];
                }
                Instr::StoreConst { var_idx, value } => {
                    vars[var_idx as usize] = value;
                }
                Instr::LoadForeign(idx) => {
                    stack[sp] = foreign_vars
                        .and_then(|fv| fv.get(idx as usize).copied())
                        .unwrap_or(0.0);
                    sp += 1;
                }
                Instr::VarGet(idx) => {
                    stack[sp] = lookups.lookup_numeric_value(lookup_data, idx as usize);
                    sp += 1;
                }
                Instr::LookupMask { name_idx, mask } => {
                    let u = lookup_data[name_idx as usize] as u32;
                    stack[sp] = if u < 64 && ((mask >> u) & 1) != 0 {
                        1.0
                    } else {
                        0.0
                    };
                    sp += 1;
                }
                Instr::LookupOverflow(idx) => {
                    let lookup = &overflows[idx as usize];
                    let v = lookup_data[lookup.name_idx];
                    let u = v as u32;
                    let hit = if u < 64 {
                        ((lookup.mask >> u) & 1) != 0
                    } else {
                        lookup.values.contains(&v)
                    };
                    stack[sp] = if hit { 1.0 } else { 0.0 };
                    sp += 1;
                }
                Instr::JumpIfLookupFalse {
                    name_idx,
                    rel,
                    mask,
                } => {
                    let u = lookup_data[name_idx as usize] as u32;
                    if u >= 64 || ((mask >> u) & 1) == 0 {
                        pc += rel as usize;
                    }
                }
                Instr::JumpIfLookupTrue {
                    name_idx,
                    rel,
                    mask,
                } => {
                    let u = lookup_data[name_idx as usize] as u32;
                    if u < 64 && ((mask >> u) & 1) != 0 {
                        pc += rel as usize;
                    }
                }
                Instr::JumpIfVarZero { var_idx, rel } => {
                    if vars[var_idx as usize] == 0.0 {
                        pc += rel as usize;
                    }
                }
                Instr::JumpIfVarNonZero { var_idx, rel } => {
                    if vars[var_idx as usize] != 0.0 {
                        pc += rel as usize;
                    }
                }
                Instr::JumpIfVarCmpConstFalse {
                    op,
                    var_idx,
                    rel,
                    value,
                } => {
                    if !eval_cmp(vars[var_idx as usize], op, value) {
                        pc += rel as usize;
                    }
                }
                Instr::JumpIfVarCmpConstTrue {
                    op,
                    var_idx,
                    rel,
                    value,
                } => {
                    if eval_cmp(vars[var_idx as usize], op, value) {
                        pc += rel as usize;
                    }
                }
                Instr::AddConst(c) => {
                    stack[sp - 1] += c;
                }
                Instr::MulConst(c) => {
                    stack[sp - 1] *= c;
                }
                Instr::Not => {
                    let top = &mut stack[sp - 1];
                    *top = if *top == 0.0 { 1.0 } else { 0.0 };
                }
                Instr::ToBool => {
                    let top = &mut stack[sp - 1];
                    *top = if *top != 0.0 { 1.0 } else { 0.0 };
                }
                Instr::Add => {
                    sp -= 1;
                    let v2 = stack[sp];
                    stack[sp - 1] += v2;
                }
                Instr::Sub => {
                    sp -= 1;
                    let v2 = stack[sp];
                    stack[sp - 1] -= v2;
                }
                Instr::Mul => {
                    sp -= 1;
                    let v2 = stack[sp];
                    stack[sp - 1] *= v2;
                }
                Instr::Div => {
                    sp -= 1;
                    let v2 = stack[sp];
                    let slot = &mut stack[sp - 1];
                    *slot = if v2 == 0.0 { f32::INFINITY } else { *slot / v2 };
                }
                Instr::Max => {
                    sp -= 1;
                    let v2 = stack[sp];
                    let slot = &mut stack[sp - 1];
                    *slot = if *slot > v2 { *slot } else { v2 };
                }
                Instr::Min => {
                    sp -= 1;
                    let v2 = stack[sp];
                    let slot = &mut stack[sp - 1];
                    *slot = if *slot < v2 { *slot } else { v2 };
                }
                Instr::Eq => {
                    sp -= 1;
                    let v2 = stack[sp];
                    let slot = &mut stack[sp - 1];
                    *slot = if *slot == v2 { 1.0 } else { 0.0 };
                }
                Instr::Gt => {
                    sp -= 1;
                    let v2 = stack[sp];
                    let slot = &mut stack[sp - 1];
                    *slot = if *slot > v2 { 1.0 } else { 0.0 };
                }
                Instr::Lt => {
                    sp -= 1;
                    let v2 = stack[sp];
                    let slot = &mut stack[sp - 1];
                    *slot = if *slot < v2 { 1.0 } else { 0.0 };
                }
                Instr::Xor => {
                    sp -= 1;
                    let v2 = stack[sp];
                    let slot = &mut stack[sp - 1];
                    *slot = if (*slot != 0.0) ^ (v2 != 0.0) {
                        1.0
                    } else {
                        0.0
                    };
                }
                Instr::Jump(rel) => {
                    pc += rel as usize;
                }
                Instr::JumpIfZero(rel) => {
                    sp -= 1;
                    if stack[sp] == 0.0 {
                        pc += rel as usize;
                    }
                }
                Instr::JumpIfNonZero(rel) => {
                    sp -= 1;
                    if stack[sp] != 0.0 {
                        pc += rel as usize;
                    }
                }
                Instr::AndShortCircuit(rel) => {
                    let top = &mut stack[sp - 1];
                    if *top == 0.0 {
                        *top = 0.0; // canonicalize -0.0 -> +0.0
                        pc += rel as usize;
                    } else {
                        sp -= 1;
                    }
                }
                Instr::OrShortCircuit(rel) => {
                    let top = &mut stack[sp - 1];
                    if *top != 0.0 {
                        *top = 1.0;
                        pc += rel as usize;
                    } else {
                        sp -= 1;
                    }
                }
                Instr::Pop => {
                    sp -= 1;
                }
            }
        }
    }
}

struct Compiler<'a> {
    profile_name: &'a str,
    code: Vec<Instr>,
    overflows: Vec<OverflowLookup>,
    max_stack: usize,
    uses_foreign_vars: bool,
}

impl<'a> Compiler<'a> {
    fn err(&self, msg: impl Into<String>) -> ExprError {
        ExprError::Parse {
            profile: self.profile_name.to_owned(),
            line: 0,
            message: msg.into(),
        }
    }

    #[inline]
    fn note_depth(&mut self, depth: usize) {
        if depth > self.max_stack {
            self.max_stack = depth;
        }
    }

    fn u32_idx(&self, val: usize, kind: &str) -> Result<u32> {
        u32::try_from(val).map_err(|_| self.err(format!("{kind} index {val} exceeds u32::MAX")))
    }

    fn intern_overflow(&mut self, name_idx: usize, mask: u64, values: &[i32]) -> Result<u32> {
        if let Some(pos) = self.overflows.iter().position(|lookup| {
            lookup.name_idx == name_idx && lookup.mask == mask && lookup.values.as_ref() == values
        }) {
            return self.u32_idx(pos, "lookup overflow");
        }
        let pos = self.overflows.len();
        self.overflows.push(OverflowLookup {
            name_idx,
            mask,
            values: values.into(),
        });
        self.u32_idx(pos, "lookup overflow")
    }

    fn patch_rel(&mut self, jump_idx: usize) -> Result<()> {
        let target = self.code.len();
        let rel = u32::try_from(
            target
                .checked_sub(jump_idx + 1)
                .ok_or_else(|| self.err("invalid backward jump target in bytecode compiler"))?,
        )
        .map_err(|_| self.err("bytecode jump offset exceeds u32::MAX"))?;
        match &mut self.code[jump_idx] {
            Instr::Jump(r)
            | Instr::JumpIfZero(r)
            | Instr::JumpIfNonZero(r)
            | Instr::AndShortCircuit(r)
            | Instr::OrShortCircuit(r)
            | Instr::JumpIfLookupFalse { rel: r, .. }
            | Instr::JumpIfLookupTrue { rel: r, .. }
            | Instr::JumpIfVarZero { rel: r, .. }
            | Instr::JumpIfVarNonZero { rel: r, .. }
            | Instr::JumpIfVarCmpConstFalse { rel: r, .. }
            | Instr::JumpIfVarCmpConstTrue { rel: r, .. } => *r = rel,
            _ => unreachable!("patch_rel called on non-jump instruction"),
        }
        Ok(())
    }

    fn patch_all(&mut self, jumps: &[usize]) -> Result<()> {
        for &j in jumps {
            self.patch_rel(j)?;
        }
        Ok(())
    }

    fn compile_stmt(&mut self, expr: &Expr) -> Result<()> {
        match expr {
            Expr::Assign { var_idx, value } => {
                let vidx = self.u32_idx(*var_idx, "variable")?;
                if let Expr::Number(n) = **value {
                    self.code.push(Instr::StoreConst {
                        var_idx: vidx,
                        value: n,
                    });
                } else {
                    self.compile_expr(value, 0)?;
                    self.code.push(Instr::StoreVar(vidx));
                }
            }
            other => {
                self.compile_expr(other, 0)?;
                self.code.push(Instr::Pop);
            }
        }
        Ok(())
    }

    /// Emits jumps appended to `false_jumps` whenever `cond` evaluates to falsy (`== 0.0`),
    /// falling through when `cond` is truthy (`!= 0.0`, including `NaN`). Leaves stack depth unchanged.
    fn compile_jump_if_false(
        &mut self,
        cond: &Expr,
        depth: usize,
        false_jumps: &mut Vec<usize>,
    ) -> Result<()> {
        match cond {
            Expr::Lookup {
                name_idx,
                mask,
                overflow: None,
            } if u16::try_from(*name_idx).is_ok() => {
                let j = self.code.len();
                self.code.push(Instr::JumpIfLookupFalse {
                    name_idx: *name_idx as u16,
                    rel: 0,
                    mask: *mask,
                });
                false_jumps.push(j);
            }
            Expr::Variable(var_idx) if u16::try_from(*var_idx).is_ok() => {
                let j = self.code.len();
                self.code.push(Instr::JumpIfVarZero {
                    var_idx: *var_idx as u16,
                    rel: 0,
                });
                false_jumps.push(j);
            }
            Expr::Binary(op @ (BinOp::Eq | BinOp::Gt | BinOp::Lt), a, b)
                if let Some((cmp_op, var_idx, value)) = match_var_cmp_const(*op, a, b) =>
            {
                let j = self.code.len();
                self.code.push(Instr::JumpIfVarCmpConstFalse {
                    op: cmp_op,
                    var_idx,
                    rel: 0,
                    value,
                });
                false_jumps.push(j);
            }
            Expr::Not(inner) => {
                self.compile_jump_if_true(inner, depth, false_jumps)?;
            }
            Expr::Binary(BinOp::And, a, b) => {
                self.compile_jump_if_false(a, depth, false_jumps)?;
                self.compile_jump_if_false(b, depth, false_jumps)?;
            }
            Expr::Binary(BinOp::Or, a, b) => {
                let mut true_jumps = Vec::new();
                self.compile_jump_if_true(a, depth, &mut true_jumps)?;
                self.compile_jump_if_false(b, depth, false_jumps)?;
                self.patch_all(&true_jumps)?;
            }
            _ => {
                self.compile_expr(cond, depth)?;
                let j = self.code.len();
                self.code.push(Instr::JumpIfZero(0));
                false_jumps.push(j);
            }
        }
        Ok(())
    }

    /// Emits jumps appended to `true_jumps` whenever `cond` evaluates to truthy (`!= 0.0`, including `NaN`),
    /// falling through when `cond` is falsy (`== 0.0`). Leaves stack depth unchanged.
    fn compile_jump_if_true(
        &mut self,
        cond: &Expr,
        depth: usize,
        true_jumps: &mut Vec<usize>,
    ) -> Result<()> {
        match cond {
            Expr::Lookup {
                name_idx,
                mask,
                overflow: None,
            } if u16::try_from(*name_idx).is_ok() => {
                let j = self.code.len();
                self.code.push(Instr::JumpIfLookupTrue {
                    name_idx: *name_idx as u16,
                    rel: 0,
                    mask: *mask,
                });
                true_jumps.push(j);
            }
            Expr::Variable(var_idx) if u16::try_from(*var_idx).is_ok() => {
                let j = self.code.len();
                self.code.push(Instr::JumpIfVarNonZero {
                    var_idx: *var_idx as u16,
                    rel: 0,
                });
                true_jumps.push(j);
            }
            Expr::Binary(op @ (BinOp::Eq | BinOp::Gt | BinOp::Lt), a, b)
                if let Some((cmp_op, var_idx, value)) = match_var_cmp_const(*op, a, b) =>
            {
                let j = self.code.len();
                self.code.push(Instr::JumpIfVarCmpConstTrue {
                    op: cmp_op,
                    var_idx,
                    rel: 0,
                    value,
                });
                true_jumps.push(j);
            }
            Expr::Not(inner) => {
                self.compile_jump_if_false(inner, depth, true_jumps)?;
            }
            Expr::Binary(BinOp::Or, a, b) => {
                self.compile_jump_if_true(a, depth, true_jumps)?;
                self.compile_jump_if_true(b, depth, true_jumps)?;
            }
            Expr::Binary(BinOp::And, a, b) => {
                let mut false_jumps = Vec::new();
                self.compile_jump_if_false(a, depth, &mut false_jumps)?;
                self.compile_jump_if_true(b, depth, true_jumps)?;
                self.patch_all(&false_jumps)?;
            }
            _ => {
                self.compile_expr(cond, depth)?;
                let j = self.code.len();
                self.code.push(Instr::JumpIfNonZero(0));
                true_jumps.push(j);
            }
        }
        Ok(())
    }

    /// Compiles `expr` starting at current stack height `depth`, leaving exactly 1 value on the stack (`depth + 1`).
    fn compile_expr(&mut self, expr: &Expr, depth: usize) -> Result<()> {
        match expr {
            Expr::Number(n) => {
                self.note_depth(depth + 1);
                self.code.push(Instr::PushConst(*n));
            }
            Expr::Variable(idx) => {
                self.note_depth(depth + 1);
                let vidx = self.u32_idx(*idx, "variable")?;
                self.code.push(Instr::LoadVar(vidx));
            }
            Expr::ForeignVariable(idx) => {
                self.uses_foreign_vars = true;
                self.note_depth(depth + 1);
                let fidx = self.u32_idx(*idx, "foreign variable")?;
                self.code.push(Instr::LoadForeign(fidx));
            }
            Expr::VariableGet(maybe_idx) => {
                self.note_depth(depth + 1);
                match *maybe_idx {
                    Some(idx) => {
                        let nidx = self.u32_idx(idx, "lookup")?;
                        self.code.push(Instr::VarGet(nidx));
                    }
                    None => self.code.push(Instr::PushConst(f32::NAN)),
                }
            }
            Expr::Lookup {
                name_idx,
                mask,
                overflow,
            } => {
                self.note_depth(depth + 1);
                match overflow {
                    None => {
                        let name_idx = self.u32_idx(*name_idx, "lookup")?;
                        self.code.push(Instr::LookupMask {
                            name_idx,
                            mask: *mask,
                        });
                    }
                    Some(extra) => {
                        let idx = self.intern_overflow(*name_idx, *mask, extra)?;
                        self.code.push(Instr::LookupOverflow(idx));
                    }
                }
            }
            Expr::Not(a) => {
                self.compile_expr(a, depth)?;
                self.code.push(Instr::Not);
            }
            Expr::Assign { var_idx, value } => {
                // Only reachable if a nested Assign AST is constructed manually outside the parser.
                let vidx = self.u32_idx(*var_idx, "variable")?;
                self.compile_expr(value, depth)?;
                self.code.push(Instr::DupStoreVar(vidx));
            }
            Expr::Binary(BinOp::And, a, b) => {
                if is_branch_friendly_cond(a) {
                    let mut false_jumps = Vec::new();
                    self.compile_jump_if_false(a, depth, &mut false_jumps)?;
                    self.compile_expr(b, depth)?;
                    if !produces_canonical_bool(b) {
                        self.code.push(Instr::ToBool);
                    }
                    let jmp_end = self.code.len();
                    self.code.push(Instr::Jump(0));
                    self.patch_all(&false_jumps)?;
                    self.note_depth(depth + 1);
                    self.code.push(Instr::PushConst(0.0));
                    self.patch_rel(jmp_end)?;
                } else {
                    self.compile_expr(a, depth)?;
                    let jmp_idx = self.code.len();
                    self.code.push(Instr::AndShortCircuit(0));
                    self.compile_expr(b, depth)?;
                    if !produces_canonical_bool(b) {
                        self.code.push(Instr::ToBool);
                    }
                    self.patch_rel(jmp_idx)?;
                }
            }
            Expr::Binary(BinOp::Or, a, b) => {
                if is_branch_friendly_cond(a) {
                    let mut true_jumps = Vec::new();
                    self.compile_jump_if_true(a, depth, &mut true_jumps)?;
                    self.compile_expr(b, depth)?;
                    if !produces_canonical_bool(b) {
                        self.code.push(Instr::ToBool);
                    }
                    let jmp_end = self.code.len();
                    self.code.push(Instr::Jump(0));
                    self.patch_all(&true_jumps)?;
                    self.note_depth(depth + 1);
                    self.code.push(Instr::PushConst(1.0));
                    self.patch_rel(jmp_end)?;
                } else {
                    self.compile_expr(a, depth)?;
                    let jmp_idx = self.code.len();
                    self.code.push(Instr::OrShortCircuit(0));
                    self.compile_expr(b, depth)?;
                    if !produces_canonical_bool(b) {
                        self.code.push(Instr::ToBool);
                    }
                    self.patch_rel(jmp_idx)?;
                }
            }
            Expr::Binary(BinOp::Add, a, b) if let Expr::Number(c) = **b => {
                self.compile_expr(a, depth)?;
                self.code.push(Instr::AddConst(c));
            }
            Expr::Binary(BinOp::Add, a, b)
                if let Expr::Number(c) = **a
                    && !c.is_nan() =>
            {
                self.compile_expr(b, depth)?;
                self.code.push(Instr::AddConst(c));
            }
            Expr::Binary(BinOp::Mul, a, b) if let Expr::Number(c) = **b => {
                self.compile_expr(a, depth)?;
                self.code.push(Instr::MulConst(c));
            }
            Expr::Binary(BinOp::Mul, a, b)
                if let Expr::Number(c) = **a
                    && !c.is_nan() =>
            {
                self.compile_expr(b, depth)?;
                self.code.push(Instr::MulConst(c));
            }
            Expr::Binary(op, a, b) => {
                self.compile_expr(a, depth)?;
                self.compile_expr(b, depth + 1)?;
                let instr = match op {
                    BinOp::Add => Instr::Add,
                    BinOp::Sub => Instr::Sub,
                    BinOp::Mul => Instr::Mul,
                    BinOp::Div => Instr::Div,
                    BinOp::Max => Instr::Max,
                    BinOp::Min => Instr::Min,
                    BinOp::Eq => Instr::Eq,
                    BinOp::Gt => Instr::Gt,
                    BinOp::Lt => Instr::Lt,
                    BinOp::Xor => Instr::Xor,
                    BinOp::And | BinOp::Or => unreachable!(),
                };
                self.code.push(instr);
            }
            Expr::Switch {
                cond,
                then_br,
                else_br,
            } => {
                let mut false_jumps = Vec::new();
                self.compile_jump_if_false(cond, depth, &mut false_jumps)?;
                self.compile_expr(then_br, depth)?;
                let jmp_end = self.code.len();
                self.code.push(Instr::Jump(0));
                self.patch_all(&false_jumps)?;
                self.compile_expr(else_br, depth)?;
                self.patch_rel(jmp_end)?;
            }
        }
        Ok(())
    }
}

/// Matches `var op const` or commuted `const op var` (preserving IEEE-754 and NaN semantics).
fn match_var_cmp_const(op: BinOp, a: &Expr, b: &Expr) -> Option<(CmpOp, u16, f32)> {
    let (var_idx, cmp_op, value) = match (op, a, b) {
        (BinOp::Eq, Expr::Variable(v), Expr::Number(c))
        | (BinOp::Eq, Expr::Number(c), Expr::Variable(v)) => (*v, CmpOp::Eq, *c),
        (BinOp::Gt, Expr::Variable(v), Expr::Number(c))
        | (BinOp::Lt, Expr::Number(c), Expr::Variable(v)) => (*v, CmpOp::Gt, *c),
        (BinOp::Lt, Expr::Variable(v), Expr::Number(c))
        | (BinOp::Gt, Expr::Number(c), Expr::Variable(v)) => (*v, CmpOp::Lt, *c),
        _ => return None,
    };
    Some((cmp_op, u16::try_from(var_idx).ok()?, value))
}

/// Computes the exact subset of top-level `Assign` statements required to re-evaluate
/// a `way` context for `reversedirection=2` after a full forward pass (`reversedirection=0`).
///
/// Returns `None` if slicing is unsafe or would retain every statement.
/// Returns `Some(vec![])` if the program is completely independent of lookup slot 0.
fn compute_rev_slice(expressions: &[Expr]) -> Option<Vec<usize>> {
    fn collect_reads(
        expr: &Expr,
        reads_slot0: &mut bool,
        reads: &mut Vec<usize>,
        has_nested_assign: &mut bool,
    ) {
        match expr {
            Expr::Lookup { name_idx: 0, .. } | Expr::VariableGet(Some(0)) => {
                *reads_slot0 = true;
            }
            Expr::Variable(v) => reads.push(*v),
            Expr::Not(a) => collect_reads(a, reads_slot0, reads, has_nested_assign),
            Expr::Binary(_, a, b) => {
                collect_reads(a, reads_slot0, reads, has_nested_assign);
                collect_reads(b, reads_slot0, reads, has_nested_assign);
            }
            Expr::Switch {
                cond,
                then_br,
                else_br,
            } => {
                collect_reads(cond, reads_slot0, reads, has_nested_assign);
                collect_reads(then_br, reads_slot0, reads, has_nested_assign);
                collect_reads(else_br, reads_slot0, reads, has_nested_assign);
            }
            Expr::Assign { .. } => *has_nested_assign = true,
            Expr::Lookup { .. }
            | Expr::VariableGet(_)
            | Expr::Number(_)
            | Expr::ForeignVariable(_) => {}
        }
    }

    let n = expressions.len();
    let mut writes = Vec::with_capacity(n);
    let mut reads_slot0 = Vec::with_capacity(n);
    let mut read_ranges = Vec::with_capacity(n);
    let mut all_reads = Vec::new();
    let mut max_var = 0usize;

    for expr in expressions {
        let Expr::Assign { var_idx, value } = expr else {
            return None;
        };
        let start = all_reads.len();
        let mut s0 = false;
        let mut nested = false;
        collect_reads(value, &mut s0, &mut all_reads, &mut nested);
        if nested {
            return None;
        }
        all_reads[start..].sort_unstable();
        let mut unique_len = 0usize;
        for r in start..all_reads.len() {
            if unique_len == 0 || all_reads[start + unique_len - 1] != all_reads[r] {
                all_reads[start + unique_len] = all_reads[r];
                unique_len += 1;
            }
        }
        all_reads.truncate(start + unique_len);
        max_var = max_var.max(*var_idx + 1);
        for &v in &all_reads[start..] {
            max_var = max_var.max(v + 1);
        }
        writes.push(*var_idx);
        reads_slot0.push(s0);
        read_ranges.push(start..all_reads.len());
    }

    let mut first_write = vec![None::<usize>; max_var];
    let mut last_write = vec![None::<usize>; max_var];
    for (i, &w) in writes.iter().enumerate() {
        if first_write[w].is_none() {
            first_write[w] = Some(i);
        }
        last_write[w] = Some(i);
    }

    // Soundness guard: if any statement reads a written variable before its first write,
    // the program depends on state from a previous evaluation.
    for (i, range) in read_ranges.iter().enumerate() {
        for &v in &all_reads[range.clone()] {
            if let Some(fw) = first_write[v]
                && fw >= i
            {
                return None;
            }
        }
    }

    // Fixed-point closure under:
    //   1. Seed: reads lookup slot 0 -> include stmt and taint its LHS.
    //   2. Propagation: reads a tainted var OR writes a tainted var -> include stmt and taint its LHS.
    //   3. No killed reads: an included stmt reads untainted var `u` written later -> taint `u`.
    let mut in_slice = vec![false; n];
    let mut tainted = vec![false; max_var];
    let mut changed = false;
    for i in 0..n {
        if reads_slot0[i] {
            in_slice[i] = true;
            tainted[writes[i]] = true;
            changed = true;
        }
    }
    const MAX_REV_SLICE_PASSES: usize = 16;
    let mut passes = 0usize;
    while changed {
        passes += 1;
        if passes > MAX_REV_SLICE_PASSES {
            return None;
        }
        changed = false;
        for i in 0..n {
            if !in_slice[i] {
                let w = writes[i];
                if tainted[w] || all_reads[read_ranges[i].clone()].iter().any(|&v| tainted[v]) {
                    in_slice[i] = true;
                    tainted[w] = true;
                    changed = true;
                }
            }
            if in_slice[i] {
                for &v in &all_reads[read_ranges[i].clone()] {
                    if !tainted[v] && last_write[v].is_some_and(|lw| lw > i) {
                        tainted[v] = true;
                        changed = true;
                    }
                }
            }
        }
    }

    let indices: Vec<usize> = in_slice
        .iter()
        .enumerate()
        .filter_map(|(i, &keep)| keep.then_some(i))
        .collect();
    if indices.len() == n {
        None
    } else {
        Some(indices)
    }
}

/// Returns true when threading `expr` directly via conditional jumps eliminates stack traffic.
fn is_branch_friendly_cond(expr: &Expr) -> bool {
    match expr {
        Expr::Lookup { overflow: None, .. } => true,
        Expr::Variable(vidx) => u16::try_from(*vidx).is_ok(),
        Expr::Binary(op @ (BinOp::Eq | BinOp::Gt | BinOp::Lt), a, b) => {
            match_var_cmp_const(*op, a, b).is_some()
        }
        Expr::Not(inner) => is_branch_friendly_cond(inner),
        Expr::Binary(BinOp::And | BinOp::Or, a, b) => {
            is_branch_friendly_cond(a) || is_branch_friendly_cond(b)
        }
        _ => false,
    }
}

/// Returns true iff `expr` is guaranteed to leave exact `+0.0f32` or `+1.0f32` (never `-0.0`, `NaN`, or other numbers).
fn produces_canonical_bool(expr: &Expr) -> bool {
    match expr {
        Expr::Lookup { .. } | Expr::Not(_) => true,
        Expr::Binary(
            BinOp::Or | BinOp::Xor | BinOp::And | BinOp::Eq | BinOp::Gt | BinOp::Lt,
            _,
            _,
        ) => true,
        Expr::Number(v) => v.to_bits() == 0.0f32.to_bits() || v.to_bits() == 1.0f32.to_bits(),
        Expr::Switch {
            then_br, else_br, ..
        } => produces_canonical_bool(then_br) && produces_canonical_bool(else_br),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lookup::LookupMetadata;
    use crate::parser::CompiledProfile;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn superinstructions_emitted_and_exact_with_nan_and_neg_zero() {
        assert!(std::mem::size_of::<Instr>() <= 16);
        let lookups = Arc::new(
            LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap(),
        );
        let src = "\
---context:global
assign k = 3.0
---context:way
assign flag = switch highway=primary 1 0
assign nan_v = v:missing_tag_for_nan
assign nz = switch highway=motorway 1.0 -0.0
assign b1 = if flag then 10 else 20
assign b2 = if ( equal flag 1 ) then 1 else 2
assign b3 = if ( equal 1 flag ) then 3 else 4
assign b4 = if ( greater 5.0 nan_v ) then 1 else 2
assign b5 = if ( lesser nan_v 5.0 ) then 1 else 2
assign b6 = if ( equal nan_v 0.0 ) then 1 else 2
assign b7 = if ( greater nz 0.0 ) then 1 else 2
assign b8 = if ( lesser 0.0 nz ) then 1 else 2
assign b9 = if ( equal nz 0.0 ) then 1 else 2
assign b10 = if ( not ( greater flag 0.5 ) ) then 1 else 2
assign b11 = if ( not ( lesser 0.5 flag ) ) then 1 else 2
assign a1 = add 2.0 flag
assign a2 = add flag 2.0
assign m1 = multiply 4.0 flag
assign m2 = multiply flag 4.0
assign m3 = multiply 1.0 nz
assign s1 = sub nz 0.0
assign s2 = sub nz -0.0
assign costfactor = add b1 add b2 add b3 add b4 add b5 add b6 add b7 add b8 add b9 add b10 add b11 add a1 add a2 add m1 add m2 m3
---context:node
assign initialcost = 0
";
        let prof = CompiledProfile::compile("super", src, Arc::clone(&lookups), &HashMap::new(), false)
            .unwrap();
        let code = &prof.way.program.code;
        assert!(code.iter().any(|i| matches!(i, Instr::JumpIfVarZero { .. })));
        assert!(code.iter().any(|i| matches!(i, Instr::JumpIfVarCmpConstFalse { .. })));
        assert!(code.iter().any(|i| matches!(i, Instr::JumpIfVarCmpConstTrue { .. })));
        assert!(code.iter().any(|i| matches!(i, Instr::AddConst(_))));
        assert!(code.iter().any(|i| matches!(i, Instr::MulConst(_))));

        // Compare bit-for-bit against AST reference across highway variants
        for hw in ["primary", "cycleway", "motorway"] {
            let mut ld = lookups.way.new_lookup_data();
            lookups.way.add_tag_to_data("highway", hw, &mut ld);
            let mut v_ast = vec![0.0f32; prof.way.total_vars];
            v_ast[..prof.way.initial_global_vars.len()]
                .copy_from_slice(&prof.way.initial_global_vars);
            let mut v_vm = v_ast.clone();
            for expr in &prof.way.expressions {
                expr.evaluate(&mut v_ast, &ld, &lookups.way, None);
            }
            prof.way
                .program
                .execute(&mut v_vm, &ld, &lookups.way, None, &mut Vec::new());
            for (name, &idx) in &prof.way.var_names {
                assert_eq!(
                    v_ast[idx].to_bits(),
                    v_vm[idx].to_bits(),
                    "hw={hw} var={name}: ast={} vm={}",
                    v_ast[idx],
                    v_vm[idx]
                );
            }
        }
    }

    #[test]
    fn ast_simplify_ieee754_edge_cases() {
        // Mul(1.0, x) -> x preserves -0.0 and NaN
        let nz_mul = Expr::Binary(
            BinOp::Mul,
            Box::new(Expr::Number(1.0)),
            Box::new(Expr::Variable(0)),
        )
        .simplify()
        .unwrap();
        assert!(matches!(nz_mul, Expr::Variable(0)));

        // Mul(0.0, x) must NOT fold
        let z_mul = Expr::Binary(
            BinOp::Mul,
            Box::new(Expr::Number(0.0)),
            Box::new(Expr::Variable(0)),
        )
        .simplify()
        .unwrap();
        assert!(matches!(z_mul, Expr::Binary(BinOp::Mul, _, _)));

        // Sub(x, +0.0) -> x
        let sub_pz = Expr::Binary(
            BinOp::Sub,
            Box::new(Expr::Variable(0)),
            Box::new(Expr::Number(0.0)),
        )
        .simplify()
        .unwrap();
        assert!(matches!(sub_pz, Expr::Variable(0)));

        // Sub(x, -0.0) must NOT fold because (-0.0) - (-0.0) == +0.0
        let sub_nz = Expr::Binary(
            BinOp::Sub,
            Box::new(Expr::Variable(0)),
            Box::new(Expr::Number(-0.0)),
        )
        .simplify()
        .unwrap();
        assert!(matches!(sub_nz, Expr::Binary(BinOp::Sub, _, _)));

        // Not(Not(x)) folds for canonical boolean and NOT for Variable or -0.0
        let nn_lookup = Expr::Not(Box::new(Expr::Not(Box::new(Expr::Lookup {
            name_idx: 1,
            mask: 2,
            overflow: None,
        }))))
        .simplify()
        .unwrap();
        assert!(matches!(nn_lookup, Expr::Lookup { .. }));

        let nn_nz = Expr::Not(Box::new(Expr::Not(Box::new(Expr::Number(-0.0)))))
            .simplify()
            .unwrap();
        assert!(matches!(nn_nz, Expr::Not(_)));

        let nn_var = Expr::Not(Box::new(Expr::Not(Box::new(Expr::Variable(0)))))
            .simplify()
            .unwrap();
        assert!(matches!(nn_var, Expr::Not(_)));

        // Or(false, Mul(1.0, switch cond 1 -0.0)) must NOT fold to the switch and leak -0.0
        let lookups = Arc::new(
            LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap(),
        );
        let src = "\
---context:way
assign costfactor = or false multiply 1 switch highway=track 1 -0.0
---context:node
assign initialcost = 0
";
        let prof = CompiledProfile::compile("or_neg_zero", src, Arc::clone(&lookups), &HashMap::new(), false)
            .unwrap();
        let mut ld = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
        let mut vars = vec![0.0f32; prof.way.total_vars];
        prof.way
            .program
            .execute(&mut vars, &ld, &lookups.way, None, &mut Vec::new());
        let cf_idx = prof.way.var_names["costfactor"];
        assert_eq!(vars[cf_idx].to_bits(), 0.0f32.to_bits());
    }

    #[test]
    fn rev_slice_soundness_and_reduction_on_real_profiles() {
        let lookups = Arc::new(
            LookupMetadata::from_file("../../fixtures/profiles2/lookups.dat").unwrap(),
        );

        // 1. Direction-independent profile -> empty rev slice
        let indep_src = "\
---context:way
assign costfactor = switch highway=primary 2.0 1.0
---context:node
assign initialcost = 0
";
        let indep = CompiledProfile::compile(
            "indep",
            indep_src,
            Arc::clone(&lookups),
            &HashMap::new(),
            false,
        )
        .unwrap();
        assert_eq!(indep.way.program.rev_code.as_deref(), Some(&[][..]));

        // 2. Subtle killed-read soundness case: `a` is read by tainted stmt 1 and overwritten by stmt 3
        let killed_src = "\
---context:way
assign a = 5
assign b = switch ( and reversedirection=yes highway=primary ) 10 a
assign c = b
assign a = 99
assign costfactor = add c 1
---context:node
assign initialcost = 0
";
        let killed = CompiledProfile::compile(
            "killed",
            killed_src,
            Arc::clone(&lookups),
            &HashMap::new(),
            false,
        )
        .unwrap();
        let mut ld = lookups.way.new_lookup_data();
        lookups.way.add_tag_to_data("highway", "cycleway", &mut ld);
        let mut vars_sliced = vec![0.0f32; killed.way.total_vars];
        let mut vars_full = vec![0.0f32; killed.way.total_vars];
        let mut scratch = Vec::new();
        killed
            .way
            .program
            .execute(&mut vars_sliced, &ld, &lookups.way, None, &mut scratch);
        ld[0] = 2;
        killed
            .way
            .program
            .execute_rev(&mut vars_sliced, &ld, &lookups.way, None, &mut scratch);
        killed
            .way
            .program
            .execute(&mut vars_full, &ld, &lookups.way, None, &mut scratch);
        assert_eq!(vars_sliced, vars_full);

        // 3. Real profiles should achieve meaningful inverse-pass instruction reduction
        for name in ["trekking", "tretvieh", "vibepacking", "mtb"] {
            let prof = CompiledProfile::from_file(
                format!("../../fixtures/profiles2/{name}.brf"),
                Arc::clone(&lookups),
                &HashMap::new(),
            )
            .unwrap();
            let full_len = prof.way.program.code.len();
            let rev_len = prof
                .way
                .program
                .rev_code
                .as_ref()
                .map_or(full_len, Vec::len);
            assert!(
                rev_len < full_len,
                "expected rev_code < code for {name}: rev={rev_len} full={full_len}"
            );
        }

        // 4. Reverse-taint chain > 16 hops must hit pass cap and fall back cleanly to full program
        //    (keep an untainted statement so `rev_code.is_none()` proves the cap fired, not full inclusion).
        let mut chain_src = String::from("---context:way\nassign unused = 42\n");
        const HOPS: usize = 24;
        // Initialize with a non-constant lookup so constant propagation cannot erase the chain.
        for i in 0..=HOPS {
            chain_src.push_str(&format!("assign v{i} = highway=track\n"));
        }
        for i in 0..HOPS {
            chain_src.push_str(&format!("assign v{i} = v{}\n", i + 1));
        }
        chain_src.push_str(&format!("assign v{HOPS} = reversedirection=yes\n"));
        chain_src.push_str("assign costfactor = add v0 1\n---context:node\nassign initialcost = 0\n");
        let chain = CompiledProfile::compile(
            "rev_chain",
            &chain_src,
            Arc::clone(&lookups),
            &HashMap::new(),
            false,
        )
        .unwrap();
        assert!(chain.way.program.rev_code.is_none());
    }
}
