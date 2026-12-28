//! Flat linear bytecode VM for compiled BRouter `.brf` expression contexts.
//!
//! Compiles an AST expression list (`&[Expr]`) into a compact, cache-friendly sequence
//! of 16-byte `Instr` values with inline `u64` bitmasks, inline `f32` constants, and
//! relative forward jump offsets using short-circuit boolean jump threading.

use crate::ast::{BinOp, Expr};
use crate::error::{ExprError, Result};
use crate::lookup::LookupTable;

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
        Ok(Self {
            code: compiler.code,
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
        if scratch.len() < self.max_stack {
            scratch.resize(self.max_stack, 0.0);
        }
        let stack = scratch.as_mut_slice();
        let code = self.code.as_slice();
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
            | Instr::JumpIfLookupTrue { rel: r, .. } => *r = rel,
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

/// Returns true when threading `expr` directly via conditional jumps eliminates stack traffic.
fn is_branch_friendly_cond(expr: &Expr) -> bool {
    match expr {
        Expr::Lookup { overflow: None, .. } => true,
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
