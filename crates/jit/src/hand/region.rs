//! Code generation of a region for the hand-written backend.
//!
//! Every step is one call to the step helper (`jit_step`, through [`Emit::call_helper`]): the
//! helper runs the interpreter's step and keeps `cpu.pc`, `cpu.cur_pc`, `cpu.in_slot`,
//! `ctx.cycles`, `ctx.steps` and `ctx.last_pc` current, so the fragment stores nothing of its own
//! when it leaves. A unit is left (back to the entry stub, which ends the run):
//!
//! * when a step's exit bit is set (a device access, a code-page write, an exception),
//! * in exact timing, before a step after the first whose worst-case end does not come strictly
//!   before the cycle limit (`cycles + step_cycles >= cycle_limit`, as `codegen::emit_step_fits`),
//!   exactly as after the previous step,
//! * after a branch in the middle of the unit whose PC is not the next step's (a taken side exit),
//! * at the unit's end.
//!
//! The fragment's entry checks nothing: as with the Cranelift backend, the dispatcher checks the
//! entry budget before a run. Each unit's head is an entry of its own (the region's aliases).

use sh4::cpu::jit_layout as cpu_off;
use sh4::decode::{Op, decode};

use super::HandCode;
use super::emit::{Alu, CTX_CYCLE_LIMIT, Cond, Emit, HostEmitter, V, V64};
use crate::discover::StepInfo;
use crate::region::Region;

/// Alignment of a fragment in the arena.
const ALIGN: usize = 16;

/// The most cycles `step` can take: 2 for a delayed branch with its slot, else 1 (the
/// conservative per-step check of exact timing, as `codegen::step_cycles`).
fn step_cycles(step: StepInfo) -> u32 {
    if step.delayed { 2 } else { 1 }
}

/// Whether `step` may leave the CPU's PC anywhere other than the next instruction: a delayed
/// branch (with its slot) or a non-delayed conditional branch.
fn may_branch(step: StepInfo) -> bool {
    step.delayed || matches!(decode(step.raw), Op::Bt | Op::Bf)
}

/// Generate the fragment of `region` (see the module docs). Unit 0's head is at offset 0.
///
/// `hot` and `profile` take effect with in-code chaining and profile counters, which this
/// backend does not emit yet: the fragment never chains, so it counts no chain attempts and has
/// no counter sites. `block_timing` leaves out the per-step cycle checks.
///
/// # Errors
/// Fails if the emitter cannot encode the fragment.
pub(crate) fn compile(region: &Region, hot: Option<u64>, profile: bool, block_timing: bool) -> Result<HandCode, String> {
    let _ = (hot, profile);
    let mut e = HostEmitter::new();
    let out = e.label();
    let mut heads = Vec::with_capacity(region.units.len());
    for (u, unit) in region.units.iter().enumerate() {
        heads.push(e.offset());
        let len = unit.steps.len();
        for (i, &step) in unit.steps.iter().enumerate() {
            e.set_fr_bank((unit.keys[i].bits() >> 2) & 1);
            if i > 0 && !block_timing {
                e.add64(V::S(0), V64::Cycles, step_cycles(step));
                e.load_ctx64(V::S(1), CTX_CYCLE_LIMIT);
                e.branch64(Cond::Uge, V64::S(0), V64::S(1), out);
            }
            e.call_helper(step.pc);
            e.alu(Alu::And, V::S(0), V::S(0), V::Imm(1));
            e.branch(Cond::Ne, V::S(0), V::Imm(0), out);
            if i + 1 < len && may_branch(step) {
                e.load_cpu(V::S(0), cpu_off::PC as i32);
                e.branch(Cond::Ne, V::S(0), V::Imm(unit.steps[i + 1].pc), out);
            }
        }
        // The last unit falls through to `out`.
        if u + 1 < region.units.len() {
            e.jump(out);
        }
    }
    e.bind(out);
    e.leave();
    let bytes = e.finish()?;
    Ok(HandCode { bytes, align: ALIGN, kinds: Vec::new(), heads })
}
