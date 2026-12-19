//! The SH-4 instructions the hand-written backend emits inline, with the semantics of `inline.rs`
//! and the interpreter. So far: the branches (BT, BF, BT/S, BF/S, BRA, BSR, BRAF, BSRF, JMP, JSR,
//! RTS) and NOP, which is also the only delay slot that keeps a delayed branch inline. Every other
//! step runs on the helper (see `region`).
//!
//! The run state a step leaves (PC, `cur_pc`, `in_slot`, the counters) is the region's business:
//! these functions emit only the step's effect on the guest registers, and for a delayed branch
//! with a target read at run time, the target into `cpu.pc`.

use sh4::cpu::jit_layout as cpu_off;
use sh4::decode::{Op, n};

use super::emit::{Alu, Emit, V};
use super::lowered;
use super::regmap::Gr;
use crate::Key;
use crate::discover::StepInfo;
use crate::inline::{Mode, Plan, branch_target, plan};

/// The plan of `step` under `key` when this backend emits it inline: `inline::plan`'s, when
/// [`lowered`] accepts every instruction in it (the branch and its slot). `None` sends the step to
/// the helper.
pub(crate) fn hand_plan(step: StepInfo, key: Key) -> Option<Plan> {
    let mode = Mode::of(key);
    let p = plan(step, key)?;
    let ok = match p {
        Plan::Simple(op) => lowered(op, mode),
        Plan::Branch { op, slot } => lowered(op, mode) && slot.is_none_or(|s| lowered(s, mode)),
    };
    ok.then_some(p)
}

/// Emit the effect of the non-branch instruction `op` (raw `raw` at `pc`) on the guest state.
/// Only instructions [`lowered`] accepts reach here, and every one of them has an arm below (the
/// branches are emitted by the region's control flow, never here): widening `lowered` without
/// an arm here panics when the guest code is compiled instead of emitting nothing.
pub(crate) fn simple(e: &mut impl Emit, op: Op, raw: u16, pc: u32) {
    let _ = (e, raw, pc);
    match op {
        Op::Nop => {}
        Op::Bt | Op::Bf | Op::BtS | Op::BfS | Op::Bra | Op::Bsr | Op::Braf | Op::Bsrf | Op::Jmp | Op::Jsr | Op::Rts => {
            unreachable!("{op:?} is a branch: the region emits it, not lower::simple")
        }
        _ => unreachable!("{op:?} is not lowered: lower::simple has no arm for it"),
    }
}

/// Where an unconditional delayed branch leaves the next PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// A PC known at compile time (BRA, BSR).
    Const(u32),
    /// Read at run time and already stored in `cpu.pc` (BRAF, BSRF, JMP, JSR, RTS).
    InCpu,
}

/// Emit an unconditional delayed branch `op` with its slot `slot` (the step `step`): the target is
/// read first (a register target goes to `cpu.pc` before the slot runs, as the interpreter reads
/// it before the slot), then a call sets PR to the return point, then the slot runs.
///
/// A slot whose own inline check fails must run the whole step on the helper from its start, so
/// it must store `cpu.pc = step.pc` first (memory slots are not lowered yet).
pub(crate) fn delayed(e: &mut impl Emit, step: StepInfo, op: Op, slot: Op) -> Target {
    let pc = step.pc;
    let rn = V::G(Gr::R(n(step.raw) as u8));
    let pc_off = cpu_off::PC as i32;
    let target = match op {
        Op::Bra | Op::Bsr => Target::Const(branch_target(pc, step.raw, true)),
        Op::Braf | Op::Bsrf => {
            e.alu(Alu::Add, V::S(0), rn, V::Imm(pc.wrapping_add(4)));
            e.store_cpu(pc_off, V::S(0));
            Target::InCpu
        }
        Op::Jmp | Op::Jsr => {
            e.store_cpu(pc_off, rn);
            Target::InCpu
        }
        Op::Rts => {
            e.store_cpu(pc_off, V::G(Gr::Pr));
            Target::InCpu
        }
        _ => unreachable!("not an unconditional delayed branch: {op:?}"),
    };
    if matches!(op, Op::Bsr | Op::Jsr | Op::Bsrf) {
        e.mov(V::G(Gr::Pr), V::Imm(pc.wrapping_add(4)));
    }
    simple(e, slot, step.slot, pc.wrapping_add(2));
    target
}
