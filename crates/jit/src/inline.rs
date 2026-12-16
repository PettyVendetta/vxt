//! Inline code for the common SH-4 instructions: moves, integer ALU, compares, shifts, stack and
//! displacement loads and stores, the branches with their delay slots, and single-precision FPU
//! arithmetic, compares, moves and conversions.
//!
//! Every inline step has the same effect as [`sh4::Cpu::step_at`] on that step: the registers,
//! the T bit, FPU registers and FPUL, memory, `pc`, `cur_pc`, `in_slot`, `retired`, and the run
//! totals (`cycles`, `steps`, `last_pc`) all end with the values the interpreter gives. A memory
//! access is inline only when the address is aligned and lies in a RAM bank, and a store only when
//! its page holds no compiled code. These checks come before any effect of the step, so when one
//! fails the step runs through the helper from the start, as it would have without inlining.
//! Anything else (MMIO, flash, P4, misalignment, exceptions, double precision, system and other
//! instructions) is the helper.
//!
//! The block key fixes FPSCR.PR, SZ, FR and DN, and SR.FD, so the FPU code is specialised at
//! compile time for the visible register bank, single precision, the FMOV transfer size and the
//! denormal flush. With SZ = 1 the FMOV family moves register pairs (`DRn`, or `XDn` for an odd
//! register number) and its memory forms are one 8-byte access, inline only when the address is
//! 8-byte aligned.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Ieee32;
use cranelift_codegen::ir::{Block, FuncRef, InstBuilder, MemFlagsData, Type, Value, types};
use cranelift_frontend::{FunctionBuilder, Variable};
use sh4::cpu::jit_layout as cpu_off;
use sh4::decode::{Op, d4, decode, m, n, s8imm, s12, u8imm};
use std::mem::offset_of;

use crate::Key;
use crate::discover::StepInfo;
use crate::footprint::Footprint;
use crate::regcache::{Consts, Reg, RegCache};
use crate::runtime::BlockCtx;

/// What the block key lets the inline code assume about the CPU.
#[derive(Clone, Copy, Debug)]
#[allow(clippy::struct_excessive_bools, reason = "one flag per key bit the code depends on")]
pub struct Mode {
    /// The visible FR bank (FPSCR.FR).
    pub bank: usize,
    /// FPU instructions may run inline: FPU enabled and single precision (FPSCR.PR = 0). This
    /// covers the FMOV family with either transfer size.
    pub fpu: bool,
    /// FPSCR.SZ: the FMOV family moves 64-bit register pairs (DRn/XDn) and its memory forms
    /// access 8 bytes.
    pub fmov_pairs: bool,
    /// FPSCR.DN: denormal inputs and results are flushed to zero.
    pub dn: bool,
    /// SR.FD: the FPU is disabled (FPU instructions raise).
    pub fd: bool,
    /// SR.MD: privileged mode (privileged instructions do not raise).
    pub md: bool,
}

impl Mode {
    /// The mode of a block key.
    #[must_use]
    pub fn of(key: Key) -> Self {
        let bits = key.bits();
        let (pr, sz, fr, fd) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
        Self {
            bank: usize::from(fr),
            fpu: !fd && !pr,
            fmov_pairs: sz,
            dn: bits & 0x40 != 0,
            fd,
            md: bits & 0x20 != 0,
        }
    }
}

/// What an inline step does.
#[derive(Clone, Copy, Debug)]
pub enum Plan {
    /// One instruction that is not a branch.
    Simple(Op),
    /// A branch: non-delayed (`slot == None`), or delayed with the slot's instruction.
    Branch { op: Op, slot: Option<Op> },
}

/// Integer instructions without a memory access that the inline emitter handles.
const fn is_int_simple(op: Op) -> bool {
    matches!(
        op,
        Op::Nop
            | Op::MovRR
            | Op::MovI
            | Op::AddI
            | Op::Add
            | Op::Sub
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Not
            | Op::Tst
            | Op::CmpEq
            | Op::CmpEqI
            | Op::CmpHi
            | Op::CmpGe
            | Op::CmpGt
            | Op::CmpPz
            | Op::CmpPl
            | Op::Shll
            | Op::Shlr
            | Op::Shar
            | Op::Shll2
            | Op::Shll8
            | Op::Shlr2
            | Op::Shlr8
            | Op::Dt
            | Op::ExtsB
            | Op::ExtsW
            | Op::ExtuB
            | Op::ExtuW
            | Op::SwapB
            | Op::SwapW
            | Op::Xtrct
            | Op::AndI
            | Op::OrI
            | Op::XorI
            | Op::Mova
            | Op::Shad
            | Op::Shld
    )
}

/// Integer instructions with one memory access (inline when the access is plain RAM): the longword
/// forms, the byte and word forms, the R0-indexed and GBR-relative forms, and the system-register
/// `.L` moves that touch MACH, MACL, GBR.
const fn is_int_mem(op: Op) -> bool {
    matches!(
        op,
        Op::MovLPc
            | Op::MovWPc
            | Op::MovLLoad
            | Op::MovLStore
            | Op::MovLPush
            | Op::MovLPop
            | Op::LdsLPr
            | Op::StsLPr
            | Op::MovLLoadDisp
            | Op::MovLStoreDisp
            | Op::MovLLoadR0
            | Op::MovLStoreR0
            | Op::MovLLoadGbr
            | Op::MovLStoreGbr
            | Op::MovBLoad
            | Op::MovWLoad
            | Op::MovBLoadDisp
            | Op::MovWLoadDisp
            | Op::MovBLoadR0
            | Op::MovWLoadR0
            | Op::MovBLoadGbr
            | Op::MovWLoadGbr
            | Op::MovBStore
            | Op::MovWStore
            | Op::MovBStoreDisp
            | Op::MovWStoreDisp
            | Op::MovBStoreR0
            | Op::MovWStoreR0
            | Op::MovBStoreGbr
            | Op::MovWStoreGbr
            | Op::MovBPush
            | Op::MovWPush
            | Op::MovBPop
            | Op::MovWPop
            | Op::LdsLMach
            | Op::LdsLMacl
            | Op::StsLMach
            | Op::StsLMacl
            | Op::LdcLGbr
            | Op::StcLGbr
    )
}

/// Memory forms of the system moves that only exist in privileged mode (user mode raises).
const fn is_priv_mem(op: Op) -> bool {
    matches!(
        op,
        Op::LdcLSsr
            | Op::LdcLSpc
            | Op::LdcLVbr
            | Op::LdcLDbr
            | Op::StcLSsr
            | Op::StcLSpc
            | Op::StcLVbr
            | Op::StcLDbr
            | Op::StcLSgr
    )
}

/// FPSCR and FPUL memory and register forms. They are FPU instructions, so they raise when SR.FD is set.
const fn is_fpu_sys(op: Op) -> bool {
    matches!(op, Op::LdsFpscr | Op::StsFpscr | Op::LdsLFpscr | Op::StsLFpscr | Op::LdsLFpul | Op::StsLFpul)
}

/// FPU instructions without a memory access, in single precision with the FPU enabled.
const fn is_fpu_simple(op: Op) -> bool {
    matches!(
        op,
        Op::Fadd
            | Op::Fsub
            | Op::Fmul
            | Op::Fdiv
            | Op::Fmac
            | Op::FcmpEq
            | Op::FcmpGt
            | Op::Fabs
            | Op::Fneg
            | Op::Fldi0
            | Op::Fldi1
            | Op::Flds
            | Op::Fsts
            | Op::Float
            | Op::Ftrc
            | Op::LdsFpul
            | Op::StsFpul
    )
}

/// FMOV-family memory instructions: 4-byte accesses with FPSCR.SZ = 0, 8-byte with SZ = 1.
const fn is_fpu_mem(op: Op) -> bool {
    matches!(op, Op::FmovLoad | Op::FmovStore | Op::FmovPop | Op::FmovPush | Op::FmovLoadR0 | Op::FmovStoreR0)
}

/// Whether the inline emitter runs `op` in this mode.
fn supported(op: Op, mode: Mode) -> bool {
    is_int_simple(op)
        || is_int_mem(op)
        || (mode.md && (is_priv_mem(op) || op == Op::StcSr))
        || (!mode.fd && is_fpu_sys(op))
        || (mode.fpu && is_fpu_simple(op))
        || (mode.fpu && (is_fpu_mem(op) || op == Op::Fmov))
}

/// Plan for a step, or `None` when the helper must run it.
#[must_use]
pub fn plan(step: StepInfo, key: Key) -> Option<Plan> {
    let mode = Mode::of(key);
    let op = decode(step.raw);
    // FRCHG and FSCHG toggle FPSCR in memory and do not depend on the FPU mode. In a FD block
    // they raise the FPU-disabled exception, which the helper gives.
    if matches!(op, Op::Frchg | Op::Fschg) {
        return (!key.fpu_disabled()).then_some(Plan::Simple(op));
    }
    if supported(op, mode) {
        return Some(Plan::Simple(op));
    }
    // A delay slot that writes FPSCR changes the key of the block's successor, so it stays a
    // helper step (the block ends after it, as it does for the step itself).
    let slot_ok = |slot: Op| supported(slot, mode) && !matches!(slot, Op::LdsFpscr | Op::LdsLFpscr);
    match op {
        Op::Bt | Op::Bf => Some(Plan::Branch { op, slot: None }),
        Op::BtS | Op::BfS | Op::Bra | Op::Bsr | Op::Jmp | Op::Jsr | Op::Rts => {
            let slot = decode(step.slot);
            slot_ok(slot).then_some(Plan::Branch { op, slot: Some(slot) })
        }
        _ => None,
    }
}

/// Field offsets of the context and the CPU, as the generated code uses them.
mod off {
    use super::{BlockCtx, offset_of};

    pub const CTX_CYCLES: i32 = offset_of!(BlockCtx, cycles) as i32;
    pub const CTX_STEPS: i32 = offset_of!(BlockCtx, steps) as i32;
    pub const CTX_LAST_PC: i32 = offset_of!(BlockCtx, last_pc) as i32;
    pub const FPSCR: i32 = offset_of!(sh4::Cpu, fpscr) as i32;
}

/// The run state a block keeps in Cranelift variables: the run's totals (`cycles`, `steps`,
/// `last_pc` in the context) and the CPU's PC / slot fields. Straight-line inline steps defer
/// updates in [`InlineEmitter`]'s pending state and materialize them into these variables only at
/// control-flow merges, helper calls, and exits. `Cpu::retired` is accounted in `runtime::execute`.
#[derive(Clone, Copy)]
pub struct Vars {
    /// Cycles of the completed steps of the run (`BlockCtx::cycles`).
    pub cycles: Variable,
    /// Completed steps of the run (`BlockCtx::steps`).
    pub steps: Variable,
    /// PC of the last completed step (`BlockCtx::last_pc`).
    pub last_pc: Variable,
    /// `Cpu::pc`.
    pub pc: Variable,
    /// `Cpu::cur_pc`.
    pub cur_pc: Variable,
    /// `Cpu::in_slot`.
    pub in_slot: Variable,
}

/// Where the next PC lives when a step's metadata is known at compile time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcVal {
    /// Known compile-time constant PC.
    Const(u32),
    /// Held in [`Vars::pc`].
    Var,
}

/// Where `pc`, `last_pc`, `cur_pc` and `in_slot` currently live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaState {
    /// Memory already holds the exact `last_pc`, `cur_pc`, `in_slot` and `pc` (at entry before any
    /// inline step has completed, or right after a non-exiting helper call).
    Unchanged,
    /// Known from the most recently completed inline step; not yet written to [`Vars`] or memory.
    Known { next_pc: PcVal, cur_pc: u32, in_slot: bool, last_pc: u32 },
    /// Live in [`Vars`] (at merge points: loop heads, region unit heads, after `BT/S`/`BF/S`).
    InVars,
}

impl Vars {
    /// Declare the variables in `b`. Call once per block, before any use.
    pub fn declare(b: &mut FunctionBuilder) -> Self {
        Self {
            cycles: b.declare_var(types::I64),
            steps: b.declare_var(types::I64),
            last_pc: b.declare_var(types::I32),
            pc: b.declare_var(types::I32),
            cur_pc: b.declare_var(types::I32),
            in_slot: b.declare_var(types::I8),
        }
    }

    /// Load `cycles` and `steps` from `ctx` (always needed at function entry).
    pub fn load_counts(self, b: &mut FunctionBuilder, ctx: Value) {
        let trusted = MemFlagsData::trusted();
        let v = b.ins().load(types::I64, trusted, ctx, off::CTX_CYCLES);
        b.def_var(self.cycles, v);
        let v = b.ins().load(types::I64, trusted, ctx, off::CTX_STEPS);
        b.def_var(self.steps, v);
    }

    /// Load the metadata fields (`last_pc`, `cur_pc`, `in_slot`, and optionally `pc`) from memory.
    pub fn load_meta(self, b: &mut FunctionBuilder, ctx: Value, cpu: Value, const_pc: Option<u32>) {
        let trusted = MemFlagsData::trusted();
        let v = b.ins().load(types::I32, trusted, ctx, off::CTX_LAST_PC);
        b.def_var(self.last_pc, v);
        let v = match const_pc {
            Some(pc) => b.ins().iconst(types::I32, i64::from(pc)),
            None => b.ins().load(types::I32, trusted, cpu, cpu_off::PC as i32),
        };
        b.def_var(self.pc, v);
        let v = b.ins().load(types::I32, trusted, cpu, cpu_off::CUR_PC as i32);
        b.def_var(self.cur_pc, v);
        let v = b.ins().load(types::I8, trusted, cpu, cpu_off::IN_SLOT as i32);
        b.def_var(self.in_slot, v);
    }
}

/// A memory access of an inline step: the guest address and whether it is a store.
#[derive(Clone, Copy)]
struct Access {
    addr: Value,
    write: bool,
    /// Bytes accessed: 1, 2 or 4, or 8 for the FMOV family with FPSCR.SZ = 1 (two longwords).
    width: u8,
}

/// Emits the inline code for the steps of one block; the helper handles the rest.
pub struct InlineEmitter {
    /// The block's run state variables.
    pub vars: Vars,
    /// The step helper, called for steps the inline code does not handle.
    pub helper: FuncRef,
    /// The block's key: it fixes the FPU mode and the register bank.
    pub key: Key,
    /// The cached guest registers (see [`RegCache`]).
    pub regs: RegCache,
    /// Shared cold tail block `(pc: I32)` that invokes `helper(ctx, pc)` and returns 0. Created
    /// lazily on the first inline memory slow path so pure-ALU blocks stay leaf functions.
    pub slow_call: Option<Block>,
    /// Deferred cycle delta since `vars.cycles`.
    pub pending_cycles: u64,
    /// Deferred step delta since `vars.steps`.
    pub pending_steps: u64,
    /// Where `pc`, `last_pc`, `cur_pc` and `in_slot` currently live.
    pub meta: MetaState,
}

impl InlineEmitter {
    /// Current run cycles (`vars.cycles + pending_cycles`).
    pub fn current_cycles(&self, b: &mut FunctionBuilder) -> Value {
        let c = b.use_var(self.vars.cycles);
        if self.pending_cycles == 0 { c } else { b.ins().iadd_imm_u(c, self.pending_cycles as i64) }
    }

    /// Current run steps (`vars.steps + pending_steps`).
    pub fn current_steps(&self, b: &mut FunctionBuilder) -> Value {
        let s = b.use_var(self.vars.steps);
        if self.pending_steps == 0 { s } else { b.ins().iadd_imm_u(s, self.pending_steps as i64) }
    }

    /// Current next PC as `(Some(const_pc), value)` when known at compile time, else `(None, value)`.
    pub fn current_pc(&self, b: &mut FunctionBuilder) -> (Option<u32>, Value) {
        match self.meta {
            MetaState::Known { next_pc: PcVal::Const(pc), .. } => {
                (Some(pc), b.ins().iconst(types::I32, i64::from(pc)))
            }
            MetaState::Known { next_pc: PcVal::Var, .. } | MetaState::InVars => (None, b.use_var(self.vars.pc)),
            MetaState::Unchanged => {
                let pc = b.ins().load(types::I32, MemFlagsData::trusted(), self.regs.k.cpu, cpu_off::PC as i32);
                (None, pc)
            }
        }
    }

    /// Materialize pending deltas and metadata into [`Vars`] (for merge points: loop heads, region
    /// edges, conditional delayed branches).
    pub fn materialize(&mut self, b: &mut FunctionBuilder, ctx: Value) {
        if self.pending_cycles != 0 {
            let c = self.current_cycles(b);
            b.def_var(self.vars.cycles, c);
            self.pending_cycles = 0;
        }
        if self.pending_steps != 0 {
            let s = self.current_steps(b);
            b.def_var(self.vars.steps, s);
            self.pending_steps = 0;
        }
        match self.meta {
            MetaState::InVars => {}
            MetaState::Unchanged => {
                self.vars.load_meta(b, ctx, self.regs.k.cpu, None);
                self.meta = MetaState::InVars;
            }
            MetaState::Known { next_pc, cur_pc, in_slot, last_pc } => {
                if let PcVal::Const(pc) = next_pc {
                    let v = b.ins().iconst(types::I32, i64::from(pc));
                    b.def_var(self.vars.pc, v);
                }
                let cur = b.ins().iconst(types::I32, i64::from(cur_pc));
                b.def_var(self.vars.cur_pc, cur);
                let slot = b.ins().iconst(types::I8, i64::from(in_slot));
                b.def_var(self.vars.in_slot, slot);
                let last = b.ins().iconst(types::I32, i64::from(last_pc));
                b.def_var(self.vars.last_pc, last);
                self.meta = MetaState::InVars;
            }
        }
    }

    /// Store the run state to `ctx` and `cpu`. When `full` is false (chaining into another block),
    /// `cpu.cur_pc` and `cpu.in_slot` are deferred to [`Self::store_tail_meta`] on the no-chain
    /// exit, because the chained block's first step always overwrites them before returning.
    /// Returns `(cycles, steps, const_pc, pc_val)`.
    pub fn store_state(&self, b: &mut FunctionBuilder, ctx: Value, full: bool) -> (Value, Value, Option<u32>, Value) {
        let trusted = MemFlagsData::trusted();
        let cpu = self.regs.k.cpu;
        let cycles = self.current_cycles(b);
        let steps = self.current_steps(b);
        let (const_pc, pc_val) = self.current_pc(b);
        if self.meta == MetaState::Unchanged && self.pending_cycles == 0 && self.pending_steps == 0 {
            // Memory already holds every field; nothing to store.
            return (cycles, steps, const_pc, pc_val);
        }
        b.ins().store(trusted, cycles, ctx, off::CTX_CYCLES);
        b.ins().store(trusted, steps, ctx, off::CTX_STEPS);
        match self.meta {
            MetaState::Unchanged => {}
            MetaState::Known { cur_pc, in_slot, last_pc, .. } => {
                let last = b.ins().iconst(types::I32, i64::from(last_pc));
                b.ins().store(trusted, last, ctx, off::CTX_LAST_PC);
                b.ins().store(trusted, pc_val, cpu, cpu_off::PC as i32);
                if full {
                    let cur = b.ins().iconst(types::I32, i64::from(cur_pc));
                    b.ins().store(trusted, cur, cpu, cpu_off::CUR_PC as i32);
                    let slot = b.ins().iconst(types::I8, i64::from(in_slot));
                    b.ins().store(trusted, slot, cpu, cpu_off::IN_SLOT as i32);
                }
            }
            MetaState::InVars => {
                let last = b.use_var(self.vars.last_pc);
                b.ins().store(trusted, last, ctx, off::CTX_LAST_PC);
                b.ins().store(trusted, pc_val, cpu, cpu_off::PC as i32);
                if full {
                    let cur = b.use_var(self.vars.cur_pc);
                    b.ins().store(trusted, cur, cpu, cpu_off::CUR_PC as i32);
                    let slot = b.use_var(self.vars.in_slot);
                    b.ins().store(trusted, slot, cpu, cpu_off::IN_SLOT as i32);
                }
            }
        }
        (cycles, steps, const_pc, pc_val)
    }

    /// Store `cpu.cur_pc` and `cpu.in_slot` on the no-chain path (when `store_state(..., false)`
    /// omitted them).
    pub fn store_tail_meta(&self, b: &mut FunctionBuilder) {
        let trusted = MemFlagsData::trusted();
        let cpu = self.regs.k.cpu;
        match self.meta {
            MetaState::Unchanged => {}
            MetaState::Known { cur_pc, in_slot, .. } => {
                let cur = b.ins().iconst(types::I32, i64::from(cur_pc));
                b.ins().store(trusted, cur, cpu, cpu_off::CUR_PC as i32);
                let slot = b.ins().iconst(types::I8, i64::from(in_slot));
                b.ins().store(trusted, slot, cpu, cpu_off::IN_SLOT as i32);
            }
            MetaState::InVars => {
                let cur = b.use_var(self.vars.cur_pc);
                b.ins().store(trusted, cur, cpu, cpu_off::CUR_PC as i32);
                let slot = b.use_var(self.vars.in_slot);
                b.ins().store(trusted, slot, cpu, cpu_off::IN_SLOT as i32);
            }
        }
    }

    /// Get or create the shared cold tail block `(pc: I32)` for memory slow paths.
    fn slow_call_block(&mut self, b: &mut FunctionBuilder) -> Block {
        if let Some(blk) = self.slow_call {
            return blk;
        }
        let blk = b.create_block();
        b.append_block_param(blk, types::I32);
        b.set_cold_block(blk);
        self.slow_call = Some(blk);
        blk
    }

    /// Emit the body of a cold memory slow path: flush all dirty registers, write the pre-step
    /// run state to memory, and jump to the shared `slow_call(step_pc)` tail (which runs
    /// `jit_step` and returns 0 without rejoining the hot path).
    fn emit_slow_tail(&mut self, b: &mut FunctionBuilder, ctx: Value, slow: Block, step_pc: u32) {
        let slow_call = self.slow_call_block(b);
        let cur = b.current_block().expect("hot block active");
        b.switch_to_block(slow);
        self.regs.flush(b);
        let _ = self.store_state(b, ctx, true);
        let pc_val = b.ins().iconst(types::I32, i64::from(step_pc));
        b.ins().jump(slow_call, &[pc_val.into()]);
        b.switch_to_block(cur);
    }

    /// Emit one step. Inline steps never exit on their fast path (a failed memory check takes a
    /// non-rejoining cold tail exit); non-inline helper steps branch to a cold exit block if
    /// `jit_step` signals exit.
    pub fn emit(&mut self, b: &mut FunctionBuilder, ctx: Value, step: StepInfo, is_last: bool) {
        let mode = Mode::of(self.key);
        let fp = Footprint::of_step(step, self.key);
        let Some(plan) = plan(step, self.key) else {
            self.emit_helper_step(b, ctx, step.pc, fp, is_last);
            return;
        };
        let next_pc = step.pc.wrapping_add(2);
        match plan {
            Plan::Simple(op) => {
                let access = mem_access(b, &mut self.regs, op, step.pc, step.raw, mode);
                let ptr = access.map(|acc| {
                    let slow = b.create_block();
                    b.set_cold_block(slow);
                    let ptr = check_ram(b, self.regs.k, acc, slow);
                    self.emit_slow_tail(b, ctx, slow, step.pc);
                    ptr
                });
                effect(b, &mut self.regs, op, step.raw, step.pc, ptr, mode);
                self.pending_cycles += 1;
                self.pending_steps += 1;
                self.meta = MetaState::Known {
                    next_pc: PcVal::Const(next_pc),
                    cur_pc: step.pc,
                    in_slot: false,
                    last_pc: step.pc,
                };
            }
            Plan::Branch { op, slot: None } => {
                // BT/BF at the end of a unit: taken jumps to the target, not taken falls through.
                let t = t_bit(b, &mut self.regs);
                let taken = if op == Op::Bt { t } else { b.ins().bxor_imm_u(t, 1) };
                let target = b.ins().iconst(types::I32, i64::from(branch_target(step.pc, step.raw, false)));
                let fall = b.ins().iconst(types::I32, i64::from(next_pc));
                let pc_next = b.ins().select(taken, target, fall);
                b.def_var(self.vars.pc, pc_next);
                self.pending_cycles += 1;
                self.pending_steps += 1;
                self.meta = MetaState::Known {
                    next_pc: PcVal::Var,
                    cur_pc: step.pc,
                    in_slot: false,
                    last_pc: step.pc,
                };
            }
            Plan::Branch { op: op @ (Op::BtS | Op::BfS), slot: Some(slot) } => {
                self.emit_cond_slot(b, ctx, step, op, slot, mode);
            }
            Plan::Branch { op, slot: Some(slot) } => {
                // Unconditional delayed branch. Its target is read before the slot runs.
                let slot_pc = next_pc;
                let slot_access = mem_access(b, &mut self.regs, slot, slot_pc, step.slot, mode);
                let ptr = slot_access.map(|acc| {
                    let slow = b.create_block();
                    b.set_cold_block(slow);
                    let ptr = check_ram(b, self.regs.k, acc, slow);
                    self.emit_slow_tail(b, ctx, slow, step.pc);
                    ptr
                });
                let const_target = match op {
                    Op::Bra | Op::Bsr => Some(branch_target(step.pc, step.raw, true)),
                    _ => None,
                };
                let target = if const_target.is_none() {
                    Some(unconditional_target(b, &mut self.regs, op, step.pc, step.raw))
                } else {
                    None
                };
                if matches!(op, Op::Bsr | Op::Jsr) {
                    let link = b.ins().iconst(types::I32, i64::from(step.pc.wrapping_add(4)));
                    self.regs.set(b, Reg::PR, link);
                }
                effect(b, &mut self.regs, slot, step.slot, slot_pc, ptr, mode);
                self.pending_cycles += 2;
                self.pending_steps += 1;
                let next_pc = match (const_target, target) {
                    (Some(c), _) => PcVal::Const(c),
                    (None, Some(v)) => {
                        b.def_var(self.vars.pc, v);
                        PcVal::Var
                    }
                    _ => unreachable!(),
                };
                self.meta = MetaState::Known {
                    next_pc,
                    cur_pc: slot_pc,
                    in_slot: true,
                    last_pc: step.pc,
                };
            }
        }
    }

    /// Emit a non-inline step via `jit_step`. If `jit_step` signals exit, a cold exit block
    /// flushes only the remaining dirty registers (those outside `fp`) and returns 0 without
    /// touching `ctx`/`cpu` run state (already written by `jit_step`).
    fn emit_helper_step(&mut self, b: &mut FunctionBuilder, ctx: Value, pc: u32, fp: Footprint, is_last: bool) {
        let flush_mask = fp.read | fp.write;
        self.regs.flush_regs(b, flush_mask);
        let _ = self.store_state(b, ctx, true);
        let pc_val = b.ins().iconst(types::I32, i64::from(pc));
        let call = b.ins().call(self.helper, &[ctx, pc_val]);
        let packed = b.inst_results(call)[0];
        let leave = b.ins().band_imm_u(packed, 1);
        let exit_blk = b.create_block();
        b.set_cold_block(exit_blk);
        let cont = b.create_block();
        b.ins().brif(leave, exit_blk, &[], cont, &[]);

        b.switch_to_block(exit_blk);
        self.regs.flush_regs(b, !flush_mask);
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().return_(&[zero]);

        b.switch_to_block(cont);
        self.vars.load_counts(b, ctx);
        self.pending_cycles = 0;
        self.pending_steps = 0;
        if is_last {
            self.vars.load_meta(b, ctx, self.regs.k.cpu, None);
            self.meta = MetaState::InVars;
        } else {
            self.meta = MetaState::Unchanged;
        }
        self.regs.reload_regs(b, fp.write);
        self.regs.forget(fp.write);
    }

    /// BT/S and BF/S: when taken, the branch and its slot run in this step (2 cycles); when not
    /// taken, the step is the branch alone (1 cycle) and the slot is the next step. A failed slot
    /// memory check takes the cold tail exit with the pre-step state so `jit_step` runs the whole
    /// step from the start.
    fn emit_cond_slot(&mut self, b: &mut FunctionBuilder, ctx: Value, step: StepInfo, op: Op, slot: Op, mode: Mode) {
        let t = t_bit(b, &mut self.regs);
        let taken_flag = if op == Op::BtS { t } else { b.ins().bxor_imm_u(t, 1) };
        let taken = b.create_block();
        let not_taken = b.create_block();
        let end = b.create_block();
        b.ins().brif(taken_flag, taken, &[], not_taken, &[]);

        let before_unflushed = self.regs.unflushed_mask();
        let saved_cyc = self.pending_cycles;
        let saved_stp = self.pending_steps;
        let saved_meta = self.meta;

        b.switch_to_block(taken);
        let slot_pc = step.pc.wrapping_add(2);
        let access = mem_access(b, &mut self.regs, slot, slot_pc, step.slot, mode);
        let ptr = access.map(|acc| {
            let slow = b.create_block();
            b.set_cold_block(slow);
            let ptr = check_ram(b, self.regs.k, acc, slow);
            self.emit_slow_tail(b, ctx, slow, step.pc);
            ptr
        });
        effect(b, &mut self.regs, slot, step.slot, slot_pc, ptr, mode);
        let cyc = b.use_var(self.vars.cycles);
        let cyc = b.ins().iadd_imm_u(cyc, (saved_cyc + 2) as i64);
        b.def_var(self.vars.cycles, cyc);
        let stp = b.use_var(self.vars.steps);
        let stp = b.ins().iadd_imm_u(stp, (saved_stp + 1) as i64);
        b.def_var(self.vars.steps, stp);
        let target = b.ins().iconst(types::I32, i64::from(branch_target(step.pc, step.raw, false)));
        b.def_var(self.vars.pc, target);
        let cur = b.ins().iconst(types::I32, i64::from(slot_pc));
        b.def_var(self.vars.cur_pc, cur);
        let sl = b.ins().iconst(types::I8, 1);
        b.def_var(self.vars.in_slot, sl);
        let last = b.ins().iconst(types::I32, i64::from(step.pc));
        b.def_var(self.vars.last_pc, last);
        let taken_mask = self.regs.unflushed_mask();
        b.ins().jump(end, &[]);

        b.switch_to_block(not_taken);
        self.regs.set_unflushed_mask(before_unflushed);
        let _ = saved_meta;
        let cyc = b.use_var(self.vars.cycles);
        let cyc = b.ins().iadd_imm_u(cyc, (saved_cyc + 1) as i64);
        b.def_var(self.vars.cycles, cyc);
        let stp = b.use_var(self.vars.steps);
        let stp = b.ins().iadd_imm_u(stp, (saved_stp + 1) as i64);
        b.def_var(self.vars.steps, stp);
        let next = b.ins().iconst(types::I32, i64::from(slot_pc));
        b.def_var(self.vars.pc, next);
        let cur = b.ins().iconst(types::I32, i64::from(step.pc));
        b.def_var(self.vars.cur_pc, cur);
        let sl = b.ins().iconst(types::I8, 0);
        b.def_var(self.vars.in_slot, sl);
        let last = b.ins().iconst(types::I32, i64::from(step.pc));
        b.def_var(self.vars.last_pc, last);
        b.ins().jump(end, &[]);

        b.switch_to_block(end);
        self.regs.set_unflushed_mask(taken_mask & before_unflushed);
        self.pending_cycles = 0;
        self.pending_steps = 0;
        self.meta = MetaState::InVars;
    }
}

/// The branch target of a PC-relative branch: `pc + 4 + disp * 2` for BT/BF/S forms and
/// `pc + 4 + disp12 * 2` for BRA/BSR (delayed), both relative to the branch's own PC.
pub(crate) const fn branch_target(pc: u32, raw: u16, long: bool) -> u32 {
    if long {
        pc.wrapping_add(4).wrapping_add(s12(raw).wrapping_mul(2))
    } else {
        pc.wrapping_add(4).wrapping_add(s8imm(raw).wrapping_mul(2))
    }
}

/// The T bit as a 0/1 `i32` value.
fn t_bit(b: &mut FunctionBuilder, rc: &mut RegCache) -> Value {
    rc.get(b, Reg::T)
}

/// The target of an unconditional delayed branch, read before the slot runs.
fn unconditional_target(b: &mut FunctionBuilder, rc: &mut RegCache, op: Op, pc: u32, raw: u16) -> Value {
    match op {
        Op::Bra | Op::Bsr => b.ins().iconst(types::I32, i64::from(branch_target(pc, raw, true))),
        Op::Jmp | Op::Jsr => reg(b, rc, n(raw)),
        Op::Rts => rc.get(b, Reg::PR),
        _ => unreachable!("not an unconditional delayed branch: {op:?}"),
    }
}

/// Bytes a memory operation of `op` accesses with FPSCR.SZ = 0: 1, 2 or 4. With SZ = 1 the FMOV
/// family accesses 8 (see `mem_access`).
const fn mem_width(op: Op) -> u8 {
    match op {
        Op::MovBLoad
        | Op::MovBLoadDisp
        | Op::MovBLoadR0
        | Op::MovBLoadGbr
        | Op::MovBStore
        | Op::MovBStoreDisp
        | Op::MovBStoreR0
        | Op::MovBStoreGbr
        | Op::MovBPush
        | Op::MovBPop => 1,
        Op::MovWPc
        | Op::MovWLoad
        | Op::MovWLoadDisp
        | Op::MovWLoadR0
        | Op::MovWLoadGbr
        | Op::MovWStore
        | Op::MovWStoreDisp
        | Op::MovWStoreR0
        | Op::MovWStoreGbr
        | Op::MovWPush
        | Op::MovWPop => 2,
        _ => 4,
    }
}

/// The Cranelift integer type of a `width`-byte memory value (1, 2 or 4). The 8-byte FMOV
/// accesses are two I32 words and never ask for a type here.
const fn mem_ty(width: u8) -> Type {
    match width {
        1 => types::I8,
        2 => types::I16,
        4 => types::I32,
        _ => panic!("no integer memory type for this width"),
    }
}

/// Load a `width`-byte value from `ptr`, sign-extended to I32.
fn load_sx(b: &mut FunctionBuilder, ptr: Value, width: u8) -> Value {
    let v = b.ins().load(mem_ty(width), MemFlagsData::trusted(), ptr, 0);
    if width == 4 { v } else { b.ins().sextend(types::I32, v) }
}

/// Store the low `width` bytes of the I32 value `v` to `ptr`.
fn store_w(b: &mut FunctionBuilder, ptr: Value, width: u8, v: Value) {
    let x = if width == 4 { v } else { b.ins().ireduce(mem_ty(width), v) };
    b.ins().store(MemFlagsData::trusted(), x, ptr, 0);
}

/// The address `GBR + offset`, with GBR read from the CPU (GBR is not cached).
fn gbr_addr(b: &mut FunctionBuilder, rc: &RegCache, offset: i64) -> Value {
    let gbr = b.ins().load(types::I32, MemFlagsData::trusted(), rc.k.cpu, offset_of!(sh4::Cpu, gbr) as i32);
    b.ins().iadd_imm_u(gbr, offset)
}

/// Offset in `Cpu` of the field a memory-form system move reads or writes.
fn sys_field(op: Op) -> i32 {
    (match op {
        Op::LdcLGbr | Op::StcLGbr => offset_of!(sh4::Cpu, gbr),
        Op::LdcLVbr | Op::StcLVbr => offset_of!(sh4::Cpu, vbr),
        Op::LdcLSsr | Op::StcLSsr => offset_of!(sh4::Cpu, ssr),
        Op::LdcLSpc | Op::StcLSpc => offset_of!(sh4::Cpu, spc),
        Op::LdcLDbr | Op::StcLDbr => offset_of!(sh4::Cpu, dbr),
        Op::StcLSgr => offset_of!(sh4::Cpu, sgr),
        Op::LdsLMach | Op::StsLMach => offset_of!(sh4::Cpu, mach),
        Op::LdsLMacl | Op::StsLMacl => offset_of!(sh4::Cpu, macl),
        _ => unreachable!("not a system memory move: {op:?}"),
    }) as i32
}

/// Memory access of an instruction, if it has one; its address from the registers and the FPU
/// bank as they are before the instruction. `pc` is the instruction's own PC (PC-relative forms).
/// With FPSCR.SZ = 1 an FMOV memory form is one 8-byte access (the push and pop step Rn/Rm by 8).
fn mem_access(b: &mut FunctionBuilder, rc: &mut RegCache, op: Op, pc: u32, raw: u16, mode: Mode) -> Option<Access> {
    let (ni, mi) = (n(raw), m(raw));
    let width = if mode.fmov_pairs && is_fpu_mem(op) { 8 } else { mem_width(op) };
    let imm = u8imm(raw);
    // GBR forms scale the displacement by the access width; the R0 forms are not scaled.
    let scaled = i64::from(imm) * i64::from(width);
    let disp = i64::from(d4(raw)) * i64::from(width);
    let (addr, write) = match op {
        Op::MovLPc => {
            let a = (pc & !3).wrapping_add(4).wrapping_add(imm * 4);
            (b.ins().iconst(types::I32, i64::from(a)), false)
        }
        Op::MovWPc => {
            let a = pc.wrapping_add(4).wrapping_add(imm * 2);
            (b.ins().iconst(types::I32, i64::from(a)), false)
        }
        Op::MovLLoad | Op::MovBLoad | Op::MovWLoad | Op::MovLPop | Op::MovBPop | Op::MovWPop | Op::FmovPop | Op::FmovLoad => {
            (reg(b, rc, mi), false)
        }
        Op::MovLLoadDisp | Op::MovBLoadDisp | Op::MovWLoadDisp => {
            let base = reg(b, rc, mi);
            (b.ins().iadd_imm_u(base, disp), false)
        }
        Op::MovLLoadR0 | Op::MovBLoadR0 | Op::MovWLoadR0 | Op::FmovLoadR0 => {
            let r0 = reg(b, rc, 0);
            let rm = reg(b, rc, mi);
            (b.ins().iadd(r0, rm), false)
        }
        Op::MovLLoadGbr | Op::MovBLoadGbr | Op::MovWLoadGbr => (gbr_addr(b, rc, scaled), false),
        Op::MovLStore | Op::MovBStore | Op::MovWStore | Op::FmovStore => (reg(b, rc, ni), true),
        Op::MovLStoreDisp => {
            let base = reg(b, rc, ni);
            (b.ins().iadd_imm_u(base, disp), true)
        }
        Op::MovBStoreDisp | Op::MovWStoreDisp => {
            let base = reg(b, rc, mi);
            (b.ins().iadd_imm_u(base, disp), true)
        }
        Op::MovLStoreR0 | Op::MovBStoreR0 | Op::MovWStoreR0 | Op::FmovStoreR0 => {
            let r0 = reg(b, rc, 0);
            let rn = reg(b, rc, ni);
            (b.ins().iadd(r0, rn), true)
        }
        Op::MovLStoreGbr | Op::MovBStoreGbr | Op::MovWStoreGbr => (gbr_addr(b, rc, scaled), true),
        Op::MovLPush | Op::MovBPush | Op::MovWPush | Op::StsLPr | Op::FmovPush => {
            let base = reg(b, rc, ni);
            (b.ins().iadd_imm_u(base, -i64::from(width)), true)
        }
        Op::LdsLPr
        | Op::LdsLMach
        | Op::LdsLMacl
        | Op::LdcLGbr
        | Op::LdsLFpul
        | Op::LdsLFpscr
        | Op::LdcLSsr
        | Op::LdcLSpc
        | Op::LdcLVbr
        | Op::LdcLDbr => (reg(b, rc, ni), false),
        Op::StsLMach
        | Op::StsLMacl
        | Op::StcLGbr
        | Op::StcLSsr
        | Op::StcLSpc
        | Op::StcLVbr
        | Op::StcLDbr
        | Op::StcLSgr
        | Op::StsLFpul
        | Op::StsLFpscr => {
            let base = reg(b, rc, ni);
            (b.ins().iadd_imm_u(base, -4), true)
        }
        _ => return None,
    };
    Some(Access { addr, write, width })
}

/// Check that an access is aligned, lies in a RAM bank, and (for a store) that its page holds no
/// compiled code. Leaves the builder in the block where the access may proceed, and returns the
/// host pointer of the access. Any failed check branches to `slow`.
///
/// Alignment is to the access width, 8 bytes for the 8-byte FMOV forms (the interpreter checks
/// only 4 per longword: a 4-aligned address that is not 8-aligned goes to the helper, which is
/// exact). An 8-aligned 8-byte access lies in one 16 MiB chunk and one 4 KiB page, so the one
/// RAM-map entry and the one code-page bit below cover both of its longwords.
///
/// The bank is found in the run's RAM map (`BlockCtx::ram_map`, whose entries are the function's
/// invariant `k.ram_map`): one load from the 16 MiB chunk of the address. A null entry (P4, a chunk
/// that is not RAM, or a part of a bank that is not a whole chunk) fails the check, and the helper
/// then does the access exactly as the interpreter does. The code-page bitmap is also an entry
/// invariant (`k`), not reloaded per access.
fn check_ram(b: &mut FunctionBuilder, k: Consts, access: Access, slow: Block) -> Value {
    let trusted = MemFlagsData::trusted();
    let addr = access.addr;
    let chunk = b.ins().ushr_imm_u(addr, 24);
    let chunk = b.ins().uextend(types::I64, chunk);
    let entry = b.ins().ishl_imm_u(chunk, 3);
    let entry = b.ins().iadd(k.ram_map, entry);
    let host = b.ins().load(types::I64, trusted, entry, 0);
    let within = b.ins().band_imm_u(addr, 0x00FF_FFFF);
    let within = b.ins().uextend(types::I64, within);
    let ptr = b.ins().iadd(host, within);

    // Two branches rather than one test of both: a null entry, then (for a word, longword or
    // 8-byte pair) the alignment. A byte is always aligned.
    let proceed = b.create_block();
    if access.width > 1 {
        let aligned_check = b.create_block();
        b.ins().brif(host, aligned_check, &[], slow, &[]);
        b.switch_to_block(aligned_check);
        let low = b.ins().band_imm_u(addr, i64::from(access.width) - 1);
        let aligned = b.ins().icmp_imm_u(IntCC::Equal, low, 0);
        b.ins().brif(aligned, proceed, &[], slow, &[]);
    } else {
        b.ins().brif(host, proceed, &[], slow, &[]);
    }
    b.switch_to_block(proceed);
    if access.write {
        // The code-page bit of the access's page must be clear.
        let phys = b.ins().band_imm_u(addr, 0x1FFF_FFFF);
        let word = b.ins().ushr_imm_u(phys, 18);
        let word64 = b.ins().uextend(types::I64, word);
        let byte = b.ins().ishl_imm_u(word64, 3);
        let slot_addr = b.ins().iadd(k.code_bits, byte);
        let word_val = b.ins().load(types::I64, trusted, slot_addr, 0);
        let shift = b.ins().ushr_imm_u(phys, 12);
        let shift = b.ins().band_imm_u(shift, 63);
        let shift64 = b.ins().uextend(types::I64, shift);
        let shifted = b.ins().ushr(word_val, shift64);
        let code = b.ins().band_imm_u(shifted, 1);
        let clean = b.create_block();
        b.ins().brif(code, slow, &[], clean, &[]);
        b.switch_to_block(clean);
    }
    ptr
}

/// Read guest register `i`.
fn reg(b: &mut FunctionBuilder, rc: &mut RegCache, i: usize) -> Value {
    rc.get(b, Reg::r(i))
}

/// Write guest register `i`.
fn set_reg(b: &mut FunctionBuilder, rc: &mut RegCache, i: usize, v: Value) {
    rc.set(b, Reg::r(i), v);
}

/// Raw bits of FR`i` in `bank`.
fn load_fr(b: &mut FunctionBuilder, rc: &mut RegCache, bank: usize, i: usize) -> Value {
    rc.get(b, Reg::fr(bank, i))
}

/// Store raw bits to FR`i` in `bank`, whose value is not known to be unaffected by the flush.
fn store_fr(b: &mut FunctionBuilder, rc: &mut RegCache, bank: usize, i: usize, v: Value) {
    rc.set(b, Reg::fr(bank, i), v);
    rc.set_unflushed(Reg::fr(bank, i), false);
}

/// Toggle the FPSCR bit `bit` in memory (FRCHG, FSCHG). FPSCR is not cached: it is read only by
/// the helpers and by the key, which the block does not change inside a step.
fn toggle_fpscr(b: &mut FunctionBuilder, cpu: Value, bit: u32) {
    let v = b.ins().load(types::I32, MemFlagsData::trusted(), cpu, off::FPSCR);
    let v = b.ins().bxor_imm_u(v, i64::from(bit));
    b.ins().store(MemFlagsData::trusted(), v, cpu, off::FPSCR);
}

/// Set the T bit from an `i32` holding 0 or 1.
fn set_t(b: &mut FunctionBuilder, rc: &mut RegCache, t: Value) {
    rc.set(b, Reg::T, t);
}

/// Set the T bit from a comparison result (`i8`, 0 or 1).
fn set_t_cond(b: &mut FunctionBuilder, rc: &mut RegCache, cond: Value) {
    let t = b.ins().uextend(types::I32, cond);
    set_t(b, rc, t);
}

/// Whether the host hardware flushes subnormals on `FPSCR.DN = 1` runs (`FPCR.FZ` on aarch64,
/// `MXCSR.FTZ|DAZ` on x86_64), eliminating software `flush_f32` sequences in generated code.
pub(crate) const HW_DN_FLUSH: bool = cfg!(any(target_arch = "aarch64", target_arch = "x86_64"));

/// Apply FPSCR.DN to an f32 value: with DN set, a denormal (0 < |x| < 2^-126) becomes the zero of
/// its sign. DN is part of the block key, so the caller decides whether this applies at compile
/// time. The product of a denormal and +0 is the signed zero and no other value changes: a zero
/// is already its own signed zero, a NaN fails the comparison (it is unordered) and an infinity
/// is not below the smallest normal. The whole flush stays in FP registers.
#[cfg_attr(any(target_arch = "aarch64", target_arch = "x86_64"), allow(dead_code, reason = "used on hosts without hardware DN flush"))]
fn flush_f32(b: &mut FunctionBuilder, x: Value) -> Value {
    let mag = b.ins().fabs(x);
    let tiny = b.ins().f32const(Ieee32::with_float(f32::MIN_POSITIVE));
    let small = b.ins().fcmp(FloatCC::LessThan, mag, tiny);
    let zero = b.ins().f32const(Ieee32::with_float(0.0));
    let signed_zero = b.ins().fmul(x, zero);
    b.ins().select(small, signed_zero, x)
}

/// FR`i` of `bank` as f32 after the DN flush (the operand the interpreter reads). A value known to
/// be unaffected by the flush is used as it is (see `RegCache::is_unflushed`). On hosts with
/// [`HW_DN_FLUSH`], the FP hardware flushes subnormal inputs automatically when `DN = 1`.
fn fr_in(b: &mut FunctionBuilder, rc: &mut RegCache, bank: usize, i: usize, dn: bool) -> Value {
    let reg = Reg::fr(bank, i);
    let x = rc.get_f32(b, reg);
    if dn && !HW_DN_FLUSH && !rc.is_unflushed(reg) { flush_f32(b, x) } else { x }
}

/// The f32 result of an operation after the DN flush: the value the interpreter stores.
fn result_f32(b: &mut FunctionBuilder, dn: bool, r: Value) -> Value {
    if dn && !HW_DN_FLUSH { flush_f32(b, r) } else { r }
}

/// Store an f32 value to FR`i` of `bank`, and record whether the flush leaves it unchanged.
fn store_fr_f32(b: &mut FunctionBuilder, rc: &mut RegCache, bank: usize, i: usize, v: Value, unflushed: bool) {
    rc.set_f32(b, Reg::fr(bank, i), v);
    rc.set_unflushed(Reg::fr(bank, i), unflushed);
}

/// The register a 64-bit FMOV transfer (FPSCR.SZ = 1) names as register number `i`: the bank and
/// the index of the pair's high word. An even `i` is `DRi` of the visible `bank`, an odd `i` is
/// `XD(i - 1)` of the other bank; the low word is the next index.
const fn pair(bank: usize, i: usize) -> (usize, usize) {
    (bank ^ (i & 1), i & !1)
}

/// The register part of an FMOV load from `ptr` into register number `i`: `FRi` (SZ = 0), or the
/// pair `i` names (SZ = 1, high word first). Returns the bytes read.
fn fmov_load(b: &mut FunctionBuilder, rc: &mut RegCache, mode: Mode, i: usize, ptr: Value) -> i64 {
    let trusted = MemFlagsData::trusted();
    if mode.fmov_pairs {
        let (pb, pi) = pair(mode.bank, i);
        let hi = b.ins().load(types::F32, trusted, ptr, 0);
        let lo = b.ins().load(types::F32, trusted, ptr, 4);
        store_fr_f32(b, rc, pb, pi, hi, false);
        store_fr_f32(b, rc, pb, pi + 1, lo, false);
        8
    } else {
        let v = b.ins().load(types::F32, trusted, ptr, 0);
        store_fr_f32(b, rc, mode.bank, i, v, false);
        4
    }
}

/// The memory part of an FMOV store of register number `i` to `ptr`: `FRi` (SZ = 0), or the pair
/// `i` names (SZ = 1, high word at `ptr`, low word after it). Returns the bytes written.
fn fmov_store(b: &mut FunctionBuilder, rc: &mut RegCache, mode: Mode, i: usize, ptr: Value) -> i64 {
    let trusted = MemFlagsData::trusted();
    if mode.fmov_pairs {
        let (pb, pi) = pair(mode.bank, i);
        let hi = rc.get_f32(b, Reg::fr(pb, pi));
        let lo = rc.get_f32(b, Reg::fr(pb, pi + 1));
        b.ins().store(trusted, hi, ptr, 0);
        b.ins().store(trusted, lo, ptr, 4);
        8
    } else {
        let v = rc.get_f32(b, Reg::fr(mode.bank, i));
        b.ins().store(trusted, v, ptr, 0);
        4
    }
}

/// The register-and-T effect of an instruction (no pc, cycle or count updates). `ptr` is the host
/// pointer of its memory access, when it has one.
#[allow(clippy::too_many_lines, reason = "one arm per instruction, which is the table")]
#[allow(clippy::many_single_char_names, reason = "the emitter's short local names")]
fn effect(b: &mut FunctionBuilder, rc: &mut RegCache, op: Op, raw: u16, pc: u32, ptr: Option<Value>, mode: Mode) {
    let (ni, mi) = (n(raw), m(raw));
    let trusted = MemFlagsData::trusted();
    let bank = mode.bank;
    let dn = mode.dn;
    let cpu = rc.k.cpu;
    let host = || ptr.expect("memory op has a host pointer");
    match op {
        Op::Nop => {}
        Op::MovRR => {
            let v = reg(b, rc, mi);
            set_reg(b, rc, ni, v);
        }
        Op::MovI => {
            let v = b.ins().iconst(types::I32, i64::from(s8imm(raw)));
            set_reg(b, rc, ni, v);
        }
        Op::AddI => {
            let v = reg(b, rc, ni);
            let k = b.ins().iconst(types::I32, i64::from(s8imm(raw)));
            let v = b.ins().iadd(v, k);
            set_reg(b, rc, ni, v);
        }
        Op::Add | Op::Sub | Op::And | Op::Or | Op::Xor => {
            let a = reg(b, rc, ni);
            let c = reg(b, rc, mi);
            let v = match op {
                Op::Add => b.ins().iadd(a, c),
                Op::Sub => b.ins().isub(a, c),
                Op::And => b.ins().band(a, c),
                Op::Or => b.ins().bor(a, c),
                _ => b.ins().bxor(a, c),
            };
            set_reg(b, rc, ni, v);
        }
        Op::Not => {
            let c = reg(b, rc, mi);
            let v = b.ins().bnot(c);
            set_reg(b, rc, ni, v);
        }
        Op::ExtsB | Op::ExtsW => {
            let v = reg(b, rc, mi);
            let bits = if op == Op::ExtsB { 24 } else { 16 };
            let s = b.ins().ishl_imm_u(v, bits);
            let r = b.ins().sshr_imm_u(s, bits);
            set_reg(b, rc, ni, r);
        }
        Op::ExtuB => {
            let v = reg(b, rc, mi);
            let r = b.ins().band_imm_u(v, 0xFF);
            set_reg(b, rc, ni, r);
        }
        Op::ExtuW => {
            let v = reg(b, rc, mi);
            let r = b.ins().band_imm_u(v, 0xFFFF);
            set_reg(b, rc, ni, r);
        }
        Op::SwapB => {
            // Rn = Rm with its two low bytes exchanged.
            let v = reg(b, rc, mi);
            let hi = b.ins().band_imm_u(v, 0xFFFF_0000);
            let lo = b.ins().band_imm_u(v, 0xFF);
            let lo = b.ins().ishl_imm_u(lo, 8);
            let mid = b.ins().ushr_imm_u(v, 8);
            let mid = b.ins().band_imm_u(mid, 0xFF);
            let hi = b.ins().bor(hi, lo);
            let r = b.ins().bor(hi, mid);
            set_reg(b, rc, ni, r);
        }
        Op::SwapW => {
            // Rn = Rm rotated by 16 bits.
            let v = reg(b, rc, mi);
            let up = b.ins().ishl_imm_u(v, 16);
            let down = b.ins().ushr_imm_u(v, 16);
            let r = b.ins().bor(up, down);
            set_reg(b, rc, ni, r);
        }
        Op::Xtrct => {
            // Rn = the middle 32 bits of Rm:Rn.
            let m_v = reg(b, rc, mi);
            let n_v = reg(b, rc, ni);
            let up = b.ins().ishl_imm_u(m_v, 16);
            let down = b.ins().ushr_imm_u(n_v, 16);
            let r = b.ins().bor(up, down);
            set_reg(b, rc, ni, r);
        }
        Op::AndI | Op::OrI | Op::XorI => {
            // R0 op zero-extended imm8.
            let a = reg(b, rc, 0);
            let k = i64::from(u8imm(raw));
            let r = match op {
                Op::AndI => b.ins().band_imm_u(a, k),
                Op::OrI => b.ins().bor_imm_u(a, k),
                _ => b.ins().bxor_imm_u(a, k),
            };
            set_reg(b, rc, 0, r);
        }
        Op::Dt => {
            let v = reg(b, rc, ni);
            let v = b.ins().iadd_imm_u(v, -1);
            set_reg(b, rc, ni, v);
            let zero = b.ins().icmp_imm_u(IntCC::Equal, v, 0);
            set_t_cond(b, rc, zero);
        }
        Op::Tst => {
            let a = reg(b, rc, ni);
            let c = reg(b, rc, mi);
            let and = b.ins().band(a, c);
            let zero = b.ins().icmp_imm_u(IntCC::Equal, and, 0);
            set_t_cond(b, rc, zero);
        }
        Op::CmpEq | Op::CmpHi | Op::CmpGe | Op::CmpGt => {
            let a = reg(b, rc, ni);
            let c = reg(b, rc, mi);
            let cc = match op {
                Op::CmpEq => IntCC::Equal,
                Op::CmpHi => IntCC::UnsignedGreaterThan,
                Op::CmpGe => IntCC::SignedGreaterThanOrEqual,
                _ => IntCC::SignedGreaterThan,
            };
            let cond = b.ins().icmp(cc, a, c);
            set_t_cond(b, rc, cond);
        }
        Op::CmpEqI => {
            let a = reg(b, rc, 0);
            let k = b.ins().iconst(types::I32, i64::from(s8imm(raw)));
            let cond = b.ins().icmp(IntCC::Equal, a, k);
            set_t_cond(b, rc, cond);
        }
        Op::CmpPz | Op::CmpPl => {
            let a = reg(b, rc, ni);
            let zero = b.ins().iconst(types::I32, 0);
            let cc = if op == Op::CmpPz { IntCC::SignedGreaterThanOrEqual } else { IntCC::SignedGreaterThan };
            let cond = b.ins().icmp(cc, a, zero);
            set_t_cond(b, rc, cond);
        }
        Op::Shll | Op::Shlr | Op::Shar => {
            let v = reg(b, rc, ni);
            let (t, r) = match op {
                Op::Shll => (b.ins().ushr_imm_u(v, 31), b.ins().ishl_imm_u(v, 1)),
                Op::Shlr => (b.ins().band_imm_u(v, 1), b.ins().ushr_imm_u(v, 1)),
                _ => (b.ins().band_imm_u(v, 1), b.ins().sshr_imm_u(v, 1)),
            };
            set_t(b, rc, t);
            set_reg(b, rc, ni, r);
        }
        Op::Shll2 | Op::Shll8 | Op::Shlr2 | Op::Shlr8 => {
            let v = reg(b, rc, ni);
            let r = match op {
                Op::Shll2 => b.ins().ishl_imm_u(v, 2),
                Op::Shll8 => b.ins().ishl_imm_u(v, 8),
                Op::Shlr2 => b.ins().ushr_imm_u(v, 2),
                _ => b.ins().ushr_imm_u(v, 8),
            };
            set_reg(b, rc, ni, r);
        }
        Op::MovLPc | Op::MovLLoad | Op::MovLLoadDisp | Op::MovLLoadR0 => {
            let v = b.ins().load(types::I32, trusted, host(), 0);
            set_reg(b, rc, ni, v);
        }
        Op::MovLPop => {
            let v = b.ins().load(types::I32, trusted, host(), 0);
            if ni != mi {
                let a = reg(b, rc, mi);
                let a = b.ins().iadd_imm_u(a, 4);
                set_reg(b, rc, mi, a);
            }
            set_reg(b, rc, ni, v);
        }
        Op::MovLStore | Op::MovLStoreDisp => {
            let v = reg(b, rc, mi);
            b.ins().store(trusted, v, host(), 0);
        }
        Op::MovLPush => {
            let v = reg(b, rc, mi);
            b.ins().store(trusted, v, host(), 0);
            let base = reg(b, rc, ni);
            let addr = b.ins().iadd_imm_u(base, -4);
            set_reg(b, rc, ni, addr);
        }
        Op::LdsLPr => {
            let base = reg(b, rc, ni);
            let v = b.ins().load(types::I32, trusted, host(), 0);
            let next = b.ins().iadd_imm_u(base, 4);
            set_reg(b, rc, ni, next);
            rc.set(b, Reg::PR, v);
        }
        Op::StsLPr => {
            let v = rc.get(b, Reg::PR);
            b.ins().store(trusted, v, host(), 0);
            let base = reg(b, rc, ni);
            let addr = b.ins().iadd_imm_u(base, -4);
            set_reg(b, rc, ni, addr);
        }
        Op::Fadd | Op::Fsub | Op::Fmul | Op::Fdiv => {
            // One IEEE single operation on the flushed operands, then the flushed result: the
            // interpreter's `Cpu::binary` with PR = 0 (FDIV included: x / 0, 0 / 0 and the NaN
            // results come from the same host operation).
            let a = fr_in(b, rc, bank, ni, dn);
            let c = fr_in(b, rc, bank, mi, dn);
            let r = match op {
                Op::Fadd => b.ins().fadd(a, c),
                Op::Fsub => b.ins().fsub(a, c),
                Op::Fdiv => b.ins().fdiv(a, c),
                _ => b.ins().fmul(a, c),
            };
            let r = result_f32(b, dn, r);
            store_fr_f32(b, rc, bank, ni, r, dn);
        }
        Op::Fmac => {
            // FRn = FR0 * FRm + FRn, the product and sum in f64 and then rounded to f32, as the
            // interpreter computes it. The product of two finite f32s is exact in f64 (48 <= 53
            // significand bits, no overflow/underflow), so `fma(a, c, acc)` is bit-identical to
            // `a * c + acc` for all non-NaN results, and the cold NaN fix-up selects the first NaN.
            let a = fr_in(b, rc, bank, 0, dn);
            let c = fr_in(b, rc, bank, mi, dn);
            let acc = fr_in(b, rc, bank, ni, dn);
            let a = b.ins().fpromote(types::F64, a);
            let c = b.ins().fpromote(types::F64, c);
            let acc = b.ins().fpromote(types::F64, acc);
            let sum = b.ins().fma(a, c, acc);
            let fix = b.create_block();
            let join = b.create_block();
            b.append_block_param(join, types::F64);
            b.set_cold_block(fix);
            let nan = b.ins().fcmp(FloatCC::Unordered, sum, sum);
            b.ins().brif(nan, fix, &[], join, &[sum.into()]);
            b.switch_to_block(fix);
            let c_nan = b.ins().fcmp(FloatCC::Unordered, acc, acc);
            let pick = b.ins().select(c_nan, acc, sum);
            let m_nan = b.ins().fcmp(FloatCC::Unordered, c, c);
            let pick = b.ins().select(m_nan, c, pick);
            let a_nan = b.ins().fcmp(FloatCC::Unordered, a, a);
            let pick = b.ins().select(a_nan, a, pick);
            b.ins().jump(join, &[pick.into()]);
            b.switch_to_block(join);
            let sum = b.block_params(join)[0];
            let r = b.ins().fdemote(types::F32, sum);
            let r = result_f32(b, dn, r);
            store_fr_f32(b, rc, bank, ni, r, dn);
        }
        Op::FcmpEq | Op::FcmpGt => {
            let a = fr_in(b, rc, bank, ni, dn);
            let c = fr_in(b, rc, bank, mi, dn);
            let cc = if op == Op::FcmpEq { FloatCC::Equal } else { FloatCC::GreaterThan };
            let cond = b.ins().fcmp(cc, a, c);
            set_t_cond(b, rc, cond);
        }
        Op::Fabs => {
            // Clearing the sign keeps the exponent, so the value's flush fact is kept. fabs and fneg
            // change only the sign bit, NaN payloads included.
            let unflushed = rc.is_unflushed(Reg::fr(bank, ni));
            let x = rc.get_f32(b, Reg::fr(bank, ni));
            let y = b.ins().fabs(x);
            store_fr_f32(b, rc, bank, ni, y, unflushed);
        }
        Op::Fneg => {
            let unflushed = rc.is_unflushed(Reg::fr(bank, ni));
            let x = rc.get_f32(b, Reg::fr(bank, ni));
            let y = b.ins().fneg(x);
            store_fr_f32(b, rc, bank, ni, y, unflushed);
        }
        Op::Fldi0 => {
            let zero = b.ins().f32const(Ieee32::with_float(0.0));
            store_fr_f32(b, rc, bank, ni, zero, true);
        }
        Op::Fldi1 => {
            let one = b.ins().f32const(Ieee32::with_float(1.0));
            store_fr_f32(b, rc, bank, ni, one, true);
        }
        Op::Flds => {
            let bits = load_fr(b, rc, bank, ni);
            rc.set(b, Reg::FPUL, bits);
        }
        Op::Fsts => {
            let fpul = rc.get(b, Reg::FPUL);
            store_fr(b, rc, bank, ni, fpul);
        }
        Op::Fmov if mode.fmov_pairs => {
            // Pair m to pair n, both words read before either is written. A raw bit copy through
            // the f32 view, as the 32-bit FMOV below: the cache holds FR values as f32 variables,
            // and a move of an f32 value never changes its bits (no arithmetic, NaN payloads
            // kept), so no bitcast is needed. Each word keeps its own flush fact.
            let (sb, si) = pair(bank, mi);
            let (db, di) = pair(bank, ni);
            let words: [(Value, bool); 2] = std::array::from_fn(|w| {
                let reg = Reg::fr(sb, si + w);
                (rc.get_f32(b, reg), rc.is_unflushed(reg))
            });
            for (w, (x, unflushed)) in words.into_iter().enumerate() {
                store_fr_f32(b, rc, db, di + w, x, unflushed);
            }
        }
        Op::Fmov => {
            let unflushed = rc.is_unflushed(Reg::fr(bank, mi));
            let x = rc.get_f32(b, Reg::fr(bank, mi));
            store_fr_f32(b, rc, bank, ni, x, unflushed);
        }
        Op::Float => {
            // Every i32 is exact in f64, so direct i32 -> f32 matches `(f64::from(i32)) as f32`
            // bit for bit and never produces a subnormal.
            let fpul = rc.get(b, Reg::FPUL);
            let r = b.ins().fcvt_from_sint(types::F32, fpul);
            store_fr_f32(b, rc, bank, ni, r, true);
        }
        Op::Ftrc => {
            // Saturating truncation; NaN gives 0x8000_0000 (the SH-4 integer indefinite).
            // Subnormals truncate to 0 regardless of DN, and finite f32 values are exact in f64.
            let x = rc.get_f32(b, Reg::fr(bank, ni));
            let nan = b.ins().fcmp(FloatCC::Unordered, x, x);
            let sat = b.ins().fcvt_to_sint_sat(types::I32, x);
            let indefinite = b.ins().iconst(types::I32, i64::from(0x8000_0000u32));
            let value = b.ins().select(nan, indefinite, sat);
            rc.set(b, Reg::FPUL, value);
        }
        Op::LdsFpul => {
            let v = reg(b, rc, ni);
            rc.set(b, Reg::FPUL, v);
        }
        Op::StsFpul => {
            let v = rc.get(b, Reg::FPUL);
            set_reg(b, rc, ni, v);
        }
        Op::FmovLoad | Op::FmovLoadR0 | Op::FmovPop => {
            // The bytes go straight into the FR registers' f32 values (no bit move). With SZ = 1
            // the longword at the address is the pair's high word and the next one its low word.
            let width = fmov_load(b, rc, mode, ni, host());
            if op == Op::FmovPop {
                let a = reg(b, rc, mi);
                let a = b.ins().iadd_imm_u(a, width);
                set_reg(b, rc, mi, a);
            }
        }
        Op::FmovStore | Op::FmovStoreR0 | Op::FmovPush => {
            let width = fmov_store(b, rc, mode, mi, host());
            if op == Op::FmovPush {
                let base = reg(b, rc, ni);
                let addr = b.ins().iadd_imm_u(base, -width);
                set_reg(b, rc, ni, addr);
            }
        }
        Op::MovBLoad | Op::MovWLoad | Op::MovBLoadR0 | Op::MovWLoadR0 | Op::MovWPc => {
            let v = load_sx(b, host(), mem_width(op));
            set_reg(b, rc, ni, v);
        }
        Op::MovBLoadDisp | Op::MovWLoadDisp | Op::MovBLoadGbr | Op::MovWLoadGbr => {
            let v = load_sx(b, host(), mem_width(op));
            set_reg(b, rc, 0, v);
        }
        Op::MovLLoadGbr => {
            let v = b.ins().load(types::I32, trusted, host(), 0);
            set_reg(b, rc, 0, v);
        }
        Op::MovBPop | Op::MovWPop => {
            let w = mem_width(op);
            let v = load_sx(b, host(), w);
            if ni != mi {
                let a = reg(b, rc, mi);
                let a = b.ins().iadd_imm_u(a, i64::from(w));
                set_reg(b, rc, mi, a);
            }
            set_reg(b, rc, ni, v);
        }
        Op::MovBStore | Op::MovWStore | Op::MovBStoreR0 | Op::MovWStoreR0 | Op::MovLStoreR0 => {
            let v = reg(b, rc, mi);
            store_w(b, host(), mem_width(op), v);
        }
        Op::MovBStoreDisp | Op::MovWStoreDisp | Op::MovBStoreGbr | Op::MovWStoreGbr | Op::MovLStoreGbr => {
            let v = reg(b, rc, 0);
            store_w(b, host(), mem_width(op), v);
        }
        Op::MovBPush | Op::MovWPush => {
            let w = mem_width(op);
            let v = reg(b, rc, mi);
            store_w(b, host(), w, v);
            let base = reg(b, rc, ni);
            let addr = b.ins().iadd_imm_u(base, -i64::from(w));
            set_reg(b, rc, ni, addr);
        }
        Op::Mova => {
            let a = (pc & !3).wrapping_add(4).wrapping_add(u8imm(raw) * 4);
            let v = b.ins().iconst(types::I32, i64::from(a));
            set_reg(b, rc, 0, v);
        }
        Op::Shad | Op::Shld => {
            // The count is the low five bits of Rm, its sign selects the direction. Left: v << k.
            // Right by 32 - k, written as (v >> 1) >> (31 - k), which is 32 - k for k = 1..31 and
            // the sign fill (SHAD) or zero (SHLD) for k = 0.
            let v = reg(b, rc, ni);
            let s = reg(b, rc, mi);
            let k = b.ins().band_imm_u(s, 31);
            let left = b.ins().ishl(v, k);
            let rk = b.ins().bxor_imm_u(k, 31);
            let half = if op == Op::Shad { b.ins().sshr_imm_u(v, 1) } else { b.ins().ushr_imm_u(v, 1) };
            let right = if op == Op::Shad { b.ins().sshr(half, rk) } else { b.ins().ushr(half, rk) };
            let negative = b.ins().icmp_imm_u(IntCC::SignedLessThan, s, 0);
            let r = b.ins().select(negative, right, left);
            set_reg(b, rc, ni, r);
        }
        Op::StcSr => {
            // T is cached: the SR in memory may hold a stale T bit.
            let sr = b.ins().load(types::I32, trusted, cpu, cpu_off::SR as i32);
            let sr = b.ins().band_imm_u(sr, !1i64 & 0xFFFF_FFFF);
            let t = rc.get(b, Reg::T);
            let v = b.ins().bor(sr, t);
            set_reg(b, rc, ni, v);
        }
        Op::LdcLGbr | Op::LdcLVbr | Op::LdcLSsr | Op::LdcLSpc | Op::LdcLDbr | Op::LdsLMach | Op::LdsLMacl => {
            let v = b.ins().load(types::I32, trusted, host(), 0);
            b.ins().store(trusted, v, cpu, sys_field(op));
            let base = reg(b, rc, ni);
            let next = b.ins().iadd_imm_u(base, 4);
            set_reg(b, rc, ni, next);
        }
        Op::StcLGbr | Op::StcLVbr | Op::StcLSsr | Op::StcLSpc | Op::StcLDbr | Op::StcLSgr | Op::StsLMach | Op::StsLMacl => {
            let v = b.ins().load(types::I32, trusted, cpu, sys_field(op));
            b.ins().store(trusted, v, host(), 0);
            let base = reg(b, rc, ni);
            let next = b.ins().iadd_imm_u(base, -4);
            set_reg(b, rc, ni, next);
        }
        Op::LdsLFpul => {
            let v = b.ins().load(types::I32, trusted, host(), 0);
            rc.set(b, Reg::FPUL, v);
            let base = reg(b, rc, ni);
            let next = b.ins().iadd_imm_u(base, 4);
            set_reg(b, rc, ni, next);
        }
        Op::StsLFpul => {
            let v = rc.get(b, Reg::FPUL);
            b.ins().store(trusted, v, host(), 0);
            let base = reg(b, rc, ni);
            let next = b.ins().iadd_imm_u(base, -4);
            set_reg(b, rc, ni, next);
        }
        Op::LdsFpscr => {
            let v = reg(b, rc, ni);
            let v = b.ins().band_imm_u(v, i64::from(sh4::cpu::fpscr::VALID));
            b.ins().store(trusted, v, cpu, off::FPSCR);
        }
        Op::StsFpscr => {
            let v = b.ins().load(types::I32, trusted, cpu, off::FPSCR);
            set_reg(b, rc, ni, v);
        }
        Op::LdsLFpscr => {
            let v = b.ins().load(types::I32, trusted, host(), 0);
            let v = b.ins().band_imm_u(v, i64::from(sh4::cpu::fpscr::VALID));
            b.ins().store(trusted, v, cpu, off::FPSCR);
            let base = reg(b, rc, ni);
            let next = b.ins().iadd_imm_u(base, 4);
            set_reg(b, rc, ni, next);
        }
        Op::StsLFpscr => {
            let v = b.ins().load(types::I32, trusted, cpu, off::FPSCR);
            b.ins().store(trusted, v, host(), 0);
            let base = reg(b, rc, ni);
            let next = b.ins().iadd_imm_u(base, -4);
            set_reg(b, rc, ni, next);
        }
        Op::Frchg => toggle_fpscr(b, cpu, sh4::cpu::fpscr::FR),
        Op::Fschg => toggle_fpscr(b, cpu, sh4::cpu::fpscr::SZ),
        _ => unreachable!("no inline effect for {op:?} at {pc:08x}"),
    }
}
