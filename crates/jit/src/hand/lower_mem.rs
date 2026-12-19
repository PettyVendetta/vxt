//! The loads and stores the hand-written backend emits inline: the integer memory instructions
//! `inline::plan` runs inline (`inline::is_int_mem`, and `inline::is_priv_mem` in privileged mode),
//! with the semantics of `inline::effect` and the interpreter. The FPU ones (`lower_fp`) are
//! emitted through the same entry points.
//!
//! Each instruction is emitted in two parts. [`check`] computes the guest address and runs the RAM
//! check ([`Emit::access`]): it changes no guest state, and when the access is not plain RAM it
//! jumps to the step's miss label, where the region runs the whole step on the helper from its
//! state before the step. [`effect`] then makes the access through the host pointer the check left
//! in `S(2)` and updates the registers. A delayed branch emits its own part (the target, PR) between
//! the two, so a slot that misses finds the step untouched, as in `inline.rs`.
//!
//! The literal-pool loads of a region's unit read a constant where the unit's pool holds one
//! ([`pool_value`]), as `inline.rs`'s `set_pool` does.

use std::collections::HashMap;
use std::mem::offset_of;

use sh4::decode::{Op, d4, m, n, u8imm};

use super::emit::{Alu, Emit, Label, V};
use super::lower_fp;
use super::regmap::Gr;
use crate::inline::{Mode, is_int_mem, is_priv_mem, mem_width};

/// Whether `op` is one of the memory instructions this module emits (in privileged mode, for the
/// privileged system moves: [`super::lowered`] decides), its own or, through `lower_fp`, an FPU one.
pub(crate) const fn is_mem(op: Op) -> bool {
    is_int_mem(op) || is_priv_mem(op) || lower_fp::is_mem(op)
}

/// The `Cpu` field a system-register memory move reads or writes.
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

const GBR: i32 = offset_of!(sh4::Cpu, gbr) as i32;

/// The address of a PC-relative load at `pc`.
fn pc_relative(op: Op, pc: u32, raw: u16) -> u32 {
    if op == Op::MovLPc {
        (pc & !3).wrapping_add(4).wrapping_add(u8imm(raw) * 4)
    } else {
        pc.wrapping_add(4).wrapping_add(u8imm(raw) * 2)
    }
}

/// The literal-pool value a `MOV.L @(disp,PC),Rn` or `MOV.W @(disp,PC),Rn` at `pc` reads, when the
/// unit's `pool` holds it (the region re-checks the pool at install and drops itself when the page is
/// written).
pub(crate) fn pool_value(pool: &HashMap<(u32, u8), u32>, op: Op, pc: u32, raw: u16) -> Option<u32> {
    match op {
        Op::MovLPc => pool.get(&(pc_relative(op, pc, raw), 4)).copied(),
        Op::MovWPc => pool.get(&(pc_relative(op, pc, raw), 2)).copied(),
        _ => None,
    }
}

/// `R0 + r`, `r + k` or the like into `S(1)`.
fn sum(e: &mut impl Emit, a: V, b: V) -> V {
    e.alu(Alu::Add, V::S(1), a, b);
    V::S(1)
}

/// `base + disp`: `base` itself when `disp` is zero, else the sum in `S(1)`.
fn offset(e: &mut impl Emit, base: V, disp: i32) -> V {
    if disp == 0 { base } else { sum(e, base, V::Imm(disp as u32)) }
}

/// The RAM check of the memory instruction `op` (raw `raw` at `pc`): its address (computed into
/// `S(1)` where it is not a register), then [`Emit::access`], which jumps to `miss` when the access
/// is not plain RAM and otherwise leaves the host pointer in `S(2)`. Nothing of the guest state
/// changes. The FPU memory instructions go to `lower_fp::check`, in `mode`.
pub(crate) fn check(e: &mut impl Emit, op: Op, raw: u16, pc: u32, mode: Mode, miss: Label) {
    if lower_fp::is_mem(op) {
        return lower_fp::check(e, op, raw, mode, miss);
    }
    let rn = V::G(Gr::R(n(raw) as u8));
    let rm = V::G(Gr::R(m(raw) as u8));
    let r0 = V::G(Gr::R(0));
    let w = mem_width(op);
    let disp = (d4(raw) * u32::from(w)) as i32;
    let (addr, write) = match op {
        Op::MovLPc | Op::MovWPc => (V::Imm(pc_relative(op, pc, raw)), false),
        Op::MovBLoad | Op::MovWLoad | Op::MovLLoad | Op::MovBPop | Op::MovWPop | Op::MovLPop => (rm, false),
        Op::MovBLoadDisp | Op::MovWLoadDisp | Op::MovLLoadDisp => (offset(e, rm, disp), false),
        Op::MovBLoadR0 | Op::MovWLoadR0 | Op::MovLLoadR0 => (sum(e, r0, rm), false),
        Op::MovBStore | Op::MovWStore | Op::MovLStore => (rn, true),
        Op::MovLStoreDisp => (offset(e, rn, disp), true),
        // MOV.B and MOV.W R0,@(disp,Rn) keep Rn in the m field.
        Op::MovBStoreDisp | Op::MovWStoreDisp => (offset(e, rm, disp), true),
        Op::MovBStoreR0 | Op::MovWStoreR0 | Op::MovLStoreR0 => (sum(e, r0, rn), true),
        Op::MovBLoadGbr
        | Op::MovWLoadGbr
        | Op::MovLLoadGbr
        | Op::MovBStoreGbr
        | Op::MovWStoreGbr
        | Op::MovLStoreGbr => {
            e.load_cpu(V::S(1), GBR);
            let write = matches!(op, Op::MovBStoreGbr | Op::MovWStoreGbr | Op::MovLStoreGbr);
            (offset(e, V::S(1), (u8imm(raw) * u32::from(w)) as i32), write)
        }
        Op::MovBPush | Op::MovWPush | Op::MovLPush | Op::StsLPr => (offset(e, rn, -i32::from(w)), true),
        Op::LdsLPr
        | Op::LdsLMach
        | Op::LdsLMacl
        | Op::LdcLGbr
        | Op::LdcLSsr
        | Op::LdcLSpc
        | Op::LdcLVbr
        | Op::LdcLDbr => (rn, false),
        Op::StsLMach
        | Op::StsLMacl
        | Op::StcLGbr
        | Op::StcLSsr
        | Op::StcLSpc
        | Op::StcLVbr
        | Op::StcLDbr
        | Op::StcLSgr => (offset(e, rn, -4), true),
        _ => unreachable!("{op:?} is not a memory instruction lower_mem emits"),
    };
    e.access(w, write, addr, miss);
}

/// The access of the memory instruction `op` through the pointer [`check`] left in `S(2)`, and its
/// register updates, as `inline::effect` gives them: a load writes its destination (a post-increment
/// `@Rm+` load into Rm itself keeps the loaded value), a pre-decrement store stores the old value
/// first. Every scratch register but `S(3)` may change. The FPU memory instructions go to
/// `lower_fp::effect`, in `mode`.
pub(crate) fn effect(e: &mut impl Emit, op: Op, raw: u16, mode: Mode) {
    if lower_fp::is_mem(op) {
        return lower_fp::effect(e, op, raw, mode);
    }
    let (ni, mi) = (n(raw) as u8, m(raw) as u8);
    let rn = V::G(Gr::R(ni));
    let rm = V::G(Gr::R(mi));
    let r0 = V::G(Gr::R(0));
    let w = mem_width(op);
    let step = V::Imm(u32::from(w));
    match op {
        Op::MovLPc
        | Op::MovWPc
        | Op::MovBLoad
        | Op::MovWLoad
        | Op::MovLLoad
        | Op::MovBLoadR0
        | Op::MovWLoadR0
        | Op::MovLLoadR0
        | Op::MovLLoadDisp => e.load_ptr(w, true, rn),
        Op::MovBLoadDisp | Op::MovWLoadDisp | Op::MovBLoadGbr | Op::MovWLoadGbr | Op::MovLLoadGbr => {
            e.load_ptr(w, true, r0);
        }
        Op::MovBPop | Op::MovWPop | Op::MovLPop => {
            e.load_ptr(w, true, rn);
            if ni != mi {
                e.alu(Alu::Add, rm, rm, step);
            }
        }
        Op::MovBStore
        | Op::MovWStore
        | Op::MovLStore
        | Op::MovLStoreDisp
        | Op::MovBStoreR0
        | Op::MovWStoreR0
        | Op::MovLStoreR0 => e.store_ptr(w, rm),
        Op::MovBStoreDisp | Op::MovWStoreDisp | Op::MovBStoreGbr | Op::MovWStoreGbr | Op::MovLStoreGbr => {
            e.store_ptr(w, r0);
        }
        Op::MovBPush | Op::MovWPush | Op::MovLPush => {
            e.store_ptr(w, rm);
            e.alu(Alu::Sub, rn, rn, step);
        }
        Op::LdsLPr => {
            e.load_ptr(4, false, V::G(Gr::Pr));
            e.alu(Alu::Add, rn, rn, step);
        }
        Op::StsLPr => {
            e.store_ptr(4, V::G(Gr::Pr));
            e.alu(Alu::Sub, rn, rn, step);
        }
        Op::LdsLMach | Op::LdsLMacl | Op::LdcLGbr | Op::LdcLSsr | Op::LdcLSpc | Op::LdcLVbr | Op::LdcLDbr => {
            e.load_ptr(4, false, V::S(0));
            e.store_cpu(sys_field(op), V::S(0));
            e.alu(Alu::Add, rn, rn, step);
        }
        Op::StsLMach
        | Op::StsLMacl
        | Op::StcLGbr
        | Op::StcLSsr
        | Op::StcLSpc
        | Op::StcLVbr
        | Op::StcLDbr
        | Op::StcLSgr => {
            e.load_cpu(V::S(0), sys_field(op));
            e.store_ptr(4, V::S(0));
            e.alu(Alu::Sub, rn, rn, step);
        }
        _ => unreachable!("{op:?} is not a memory instruction lower_mem emits"),
    }
}

/// The whole memory instruction `op` (raw `raw` at `pc`, in `mode`): [`check`], then [`effect`].
pub(crate) fn emit(e: &mut impl Emit, op: Op, raw: u16, pc: u32, mode: Mode, miss: Label) {
    check(e, op, raw, pc, mode, miss);
    effect(e, op, raw, mode);
}
