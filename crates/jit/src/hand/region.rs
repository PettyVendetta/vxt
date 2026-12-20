//! Code generation of a region for the hand-written backend: one fragment with a head per unit.
//!
//! The control flow follows `codegen` rule for rule (see its module docs): a unit runs its steps,
//! then continues in a native loop, along a region edge, or through the link table (a chain), or
//! leaves the run. Every head is an entry of its own (the region's aliases enter at theirs), and
//! the guest registers stay in their host registers across all of it.
//!
//! Steps that [`lower::hand_plan`] accepts are emitted inline; the others are one helper call each
//! (`Emit::call_helper`), which runs the interpreter's step on the state in memory. An inline load
//! or store whose access is not plain RAM jumps out of line, where the whole step runs on the helper
//! from its state before the step and the run leaves.
//!
//! **Run state.** The run counters live in host registers. The CPU's `pc`, `cur_pc`, `in_slot` and
//! the context's `last_pc` live in memory, but inline steps defer them, as `inline::MetaState` does:
//! [`St`] holds the cycles and steps not yet added to the counters and, after an inline step, the
//! values of the four fields at compile time ([`Meta::Known`]). A unit head, a native loop's head and
//! every helper call see them materialized (memory exact); an exit stores them; a chain stores
//! `pc` and `last_pc` but leaves `cur_pc` and `in_slot` to the successor's first step (which always
//! sets both), and the path that does not chain stores them.
//!
//! **Budgets.** Region edges, native loop passes and chains enter only while `cycles + margin <
//! cycle_limit` and `steps + their steps <= step_limit` (`codegen::entry_margin`); native loops and
//! chains also leave when the target's stop bit is set. In exact timing every step after a unit's
//! first leaves before it runs when its worst case would reach the cycle limit
//! (`codegen::emit_step_fits`).

use std::cell::Cell;
use std::mem::{offset_of, size_of};

use sh4::cpu::{jit_layout as cpu_off, sr};
use sh4::decode::{Op, decode, n};

use super::HandCode;
use super::emit::{
    Alu, CTX_CHAINS, CTX_CYCLE_LIMIT, CTX_LAST_PC, CTX_LINK_HITS, CTX_LINKS, CTX_STEP_LIMIT, CTX_STOPS, Cond, Emit,
    HostEmitter, Label, V, V64,
};
use super::lower::{self, Target, hand_plan};
use super::lower_mem;
use super::regmap::Gr;
use crate::codegen::{SITE_EDGE, SITE_EXIT, SITE_UNIT, entry_margin, may_chain_after, step_cycles, unit_loop_head};
use crate::discover::StepInfo;
use crate::inline::{Mode, Plan, branch_target};
use crate::region::Region;
use crate::runtime::{Link, STOP_BITS};
use crate::{DIRECT_SLOTS, Key};

/// Alignment of a fragment in the arena.
const ALIGN: usize = 16;

// The chain scales a slot index by 16 to reach its link.
const _: () = assert!(size_of::<Link>() == 16);

const PC: i32 = cpu_off::PC as i32;
const CUR_PC: i32 = cpu_off::CUR_PC as i32;
const IN_SLOT: i32 = cpu_off::IN_SLOT as i32;
const SR: i32 = cpu_off::SR as i32;

/// Where the next PC is after an inline step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pc {
    /// Known at compile time, not stored yet.
    Const(u32),
    /// Already in `cpu.pc` (a branch target read at run time).
    Mem,
}

/// Where `pc`, `cur_pc`, `in_slot` and `last_pc` are (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Meta {
    /// Memory holds all four.
    Mem,
    /// The values after the last inline step, not stored yet (`pc` may be, see [`Pc`]).
    Known { next: Pc, cur_pc: u32, in_slot: bool, last_pc: u32 },
}

/// The deferred run state at a point of the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct St {
    /// Cycles not yet added to the cycle counter.
    cycles: u32,
    /// Steps not yet added to the step counter.
    steps: u32,
    meta: Meta,
}

impl St {
    /// Everything in its home: the state at a unit's head and after a helper step.
    const SETTLED: St = St { cycles: 0, steps: 0, meta: Meta::Mem };

    /// After one more step of `cycles` cycles that leaves `meta`.
    fn then(self, cycles: u32, meta: Meta) -> St {
        St { cycles: self.cycles + cycles, steps: self.steps + 1, meta }
    }

    /// The next PC when it is known at compile time.
    fn const_pc(self) -> Option<u32> {
        match self.meta {
            Meta::Known { next: Pc::Const(pc), .. } => Some(pc),
            _ => None,
        }
    }
}

/// The state after a step at `pc` that does not branch (or a branch that is not taken).
fn straight(pc: u32) -> Meta {
    Meta::Known { next: Pc::Const(pc.wrapping_add(2)), cur_pc: pc, in_slot: false, last_pc: pc }
}

/// Code placed after the units, out of the hot path.
enum Cold {
    /// Store `st` and leave the run.
    Exit { at: Label, st: St },
    /// Store `st` (the state before the step at `pc`) and `cpu.pc = pc`, run that step on the
    /// helper and leave the run, whatever the helper returns.
    Helper { at: Label, st: St, pc: u32 },
}

/// The state of one emission of a region.
struct Gen<'a> {
    e: HostEmitter,
    region: &'a Region,
    /// The head of each unit.
    heads: Vec<Label>,
    /// Leaves the run.
    out: Label,
    /// The chain threshold (see `codegen::compile_region_code`).
    hot: Option<u64>,
    /// The entry margin of the timing mode; zero is block timing, which also leaves out the per-step
    /// cycle checks.
    margin: u32,
    /// Base address of the profile counters, or zero.
    counters: u64,
    /// The kind of each counter site so far: the units first, then edges and exits in emission order.
    kinds: Vec<u8>,
    cold: Vec<Cold>,
    /// Runs the step at `cpu.pc` on the helper and leaves the run: the shared end of every
    /// [`Cold::Helper`].
    slow_tail: Label,
}

/// Generate the fragment of `region` (see the module docs). Unit 0's head is at offset 0.
///
/// `hot`, when set, makes a chain into a block that reaches that many chain attempts leave for the
/// dispatcher instead, which may then make the block a region. `profile` adds the counters, as
/// absolute addresses in the code (profile code is never saved), and counts the run's in-code
/// chains in `BlockCtx::chains`. `block_timing` selects the timing mode.
///
/// # Errors
/// Fails if the emitter cannot encode the fragment.
pub(crate) fn compile(
    region: &Region,
    hot: Option<u64>,
    profile: bool,
    block_timing: bool,
) -> Result<HandCode, String> {
    let margin = u32::try_from(entry_margin(block_timing)).map_err(|e| e.to_string())?;
    let code = generate(region, hot, margin, 0)?;
    if !profile {
        return Ok(code);
    }
    // The counters' address is compiled in: emit again with it. The array lives in the code's
    // entry, which owns it.
    let counters: Box<[Cell<u64>]> = (0..code.kinds.len()).map(|_| Cell::new(0)).collect();
    let base = counters.as_ptr().expose_provenance() as u64;
    let again = generate(region, hot, margin, base)?;
    if again.kinds != code.kinds {
        return Err("the counter sites differ between emissions".to_owned());
    }
    Ok(HandCode { counters, ..again })
}

/// One emission, with the counters at `counters` (zero: none).
fn generate(
    region: &Region,
    hot: Option<u64>,
    margin: u32,
    counters: u64,
) -> Result<HandCode, String> {
    let mut e = HostEmitter::new();
    let heads = (0..region.units.len()).map(|_| e.label()).collect();
    let out = e.label();
    let slow_tail = e.label();
    let mut g = Gen {
        e,
        region,
        heads,
        out,
        hot,
        margin,
        counters,
        kinds: vec![SITE_UNIT; region.units.len()],
        cold: Vec::new(),
        slow_tail,
    };
    let mut offsets = Vec::with_capacity(region.units.len());
    for u in 0..region.units.len() {
        offsets.push(g.e.offset());
        g.unit(u);
    }
    let mut helpers = false;
    for cold in std::mem::take(&mut g.cold) {
        match cold {
            Cold::Exit { at, mut st } => {
                g.e.bind(at);
                g.materialize(&mut st);
                g.e.leave();
            }
            Cold::Helper { at, mut st, pc } => {
                // The helper needs `cpu.pc` at the step; materializing stores it when it is known.
                let stored = st.const_pc() == Some(pc);
                g.e.bind(at);
                g.materialize(&mut st);
                if !stored {
                    g.e.store_cpu(PC, V::Imm(pc));
                }
                g.e.jump(g.slow_tail);
                helpers = true;
            }
        }
    }
    if helpers {
        g.e.bind(g.slow_tail);
        g.e.call_helper_at_cpu_pc();
        g.e.leave();
    }
    g.e.bind(g.out);
    g.e.leave();
    let Gen { e, kinds, .. } = g;
    Ok(HandCode { bytes: e.finish()?, align: ALIGN, kinds, heads: offsets, counters: Box::new([]) })
}

impl Gen<'_> {
    /// A new counter site of `kind`; returns its index.
    fn site(&mut self, kind: u8) -> usize {
        self.kinds.push(kind);
        self.kinds.len() - 1
    }

    /// Add one to counter `site` when profiling. Uses `S(1)` and `S(2)`.
    fn bump(&mut self, site: usize) {
        if self.counters == 0 {
            return;
        }
        self.e.mov64(V::S(2), self.counters + 8 * site as u64);
        self.e.load_mem(8, V::S(1), V::S(2), 0);
        self.e.add64(V::S(1), V64::S(1), 1);
        self.e.store_mem64(V::S(2), 0, V::S(1));
    }

    /// Add the deferred cycles and steps to the counters.
    fn settle_counts(&mut self, st: &mut St) {
        if st.cycles != 0 {
            self.e.add_cycles(st.cycles);
        }
        if st.steps != 0 {
            self.e.add_steps(st.steps);
        }
        st.cycles = 0;
        st.steps = 0;
    }

    /// Store the run state: the counters always; with known meta `last_pc` and `pc`, and with
    /// `full` also `cur_pc` and `in_slot`. The meta stays as it is, for [`Gen::store_tail_meta`].
    fn store_state(&mut self, st: &mut St, full: bool) {
        self.settle_counts(st);
        if let Meta::Known { next, cur_pc, in_slot, last_pc } = st.meta {
            self.e.store_ctx(CTX_LAST_PC, V::Imm(last_pc));
            if let Pc::Const(pc) = next {
                self.e.store_cpu(PC, V::Imm(pc));
            }
            if full {
                self.e.store_cpu(CUR_PC, V::Imm(cur_pc));
                self.e.store_cpu8(IN_SLOT, V::Imm(u32::from(in_slot)));
            }
        }
    }

    /// Store `cur_pc` and `in_slot`, which `store_state(.., false)` left out.
    fn store_tail_meta(&mut self, st: St) {
        if let Meta::Known { cur_pc, in_slot, .. } = st.meta {
            self.e.store_cpu(CUR_PC, V::Imm(cur_pc));
            self.e.store_cpu8(IN_SLOT, V::Imm(u32::from(in_slot)));
        }
    }

    /// Store everything: the state of a merge point (a head) and of every exit.
    fn materialize(&mut self, st: &mut St) {
        self.store_state(st, true);
        st.meta = Meta::Mem;
    }

    /// A label that runs the step at `pc` on the helper from `st`, the state before it, and leaves
    /// the run: where an inline step goes when it cannot finish inline.
    fn slow(&mut self, st: St, pc: u32) -> Label {
        let at = self.e.label();
        self.cold.push(Cold::Helper { at, st, pc });
        at
    }

    /// Emit the non-branch instruction `op` (raw `raw` at `pc`) of unit `u` inline in `mode`, from
    /// the state `st` before its step (which a memory miss runs on the helper from the step at
    /// `step_pc`).
    #[allow(clippy::too_many_arguments, reason = "the step's facts, one value each")]
    fn inline_op(&mut self, u: usize, st: St, step_pc: u32, op: Op, raw: u16, pc: u32, mode: Mode) {
        let pool = &self.region.units[u].pool;
        if let Some(v) = lower_mem::pool_value(pool, op, pc, raw) {
            self.e.mov(V::G(Gr::R(n(raw) as u8)), V::Imm(v));
        } else if lower_mem::is_mem(op) {
            let miss = self.slow(st, step_pc);
            lower_mem::emit(&mut self.e, op, raw, pc, mode, miss);
        } else {
            lower::simple(&mut self.e, op, raw, pc, mode);
        }
    }

    /// A label that stores `st` and leaves the run.
    fn exit_to(&mut self, st: St) -> Label {
        if st == St::SETTLED {
            return self.out;
        }
        let at = self.e.label();
        self.cold.push(Cold::Exit { at, st });
        at
    }

    /// Jump to `fail` unless `cycles + extra < cycle_limit`. Uses `S(0)` and `S(2)`.
    fn cycles_fit(&mut self, extra: u32, fail: Label) {
        self.e.load_ctx64(V::S(2), CTX_CYCLE_LIMIT);
        if extra == 0 {
            self.e.branch64(Cond::Uge, V64::Cycles, V64::S(2), fail);
        } else {
            self.e.add64(V::S(0), V64::Cycles, extra);
            self.e.branch64(Cond::Uge, V64::S(0), V64::S(2), fail);
        }
    }

    /// Jump to `fail` unless `steps + extra <= step_limit`. Uses `S(0)` and `S(2)`.
    fn steps_fit(&mut self, extra: u32, fail: Label) {
        self.e.add64(V::S(0), V64::Steps, extra);
        self.e.load_ctx64(V::S(2), CTX_STEP_LIMIT);
        self.e.branch64(Cond::Ugt, V64::S(0), V64::S(2), fail);
    }

    /// Emit unit `u`: its steps, then its end (a native loop, region edges, or a chain or exit).
    fn unit(&mut self, u: usize) {
        let region = self.region;
        let unit = &region.units[u];
        let steps = &unit.steps;
        let len = steps.len();
        self.e.bind(self.heads[u]);
        self.bump(u);
        let mut st = St::SETTLED;
        let cur = unit.end;
        let last = steps[len - 1];
        let loop_head = unit_loop_head(unit);
        let mut loop_label = None;
        for (i, &step) in steps.iter().enumerate() {
            if loop_head == Some(i) {
                if i == 0 {
                    loop_label = Some(self.heads[u]);
                } else {
                    self.materialize(&mut st);
                    let l = self.e.label();
                    self.e.bind(l);
                    loop_label = Some(l);
                }
            }
            if i > 0 && self.margin > 0 {
                // Exact timing: the step runs only when it ends strictly before the cycle limit;
                // otherwise the run leaves here, exactly as after step `i - 1`.
                self.step_fits(st, step);
            }
            let key = unit.keys[i];
            self.e.set_fr_bank((key.bits() >> 2) & 1);
            let op = decode(step.raw);
            if i + 1 < len && matches!(op, Op::Bt | Op::Bf) {
                self.side_branch(&mut st, step, op, key);
            } else if i + 1 == len
                && may_chain_after(step)
                && let Some(Plan::Branch { op: br @ (Op::Bt | Op::Bf | Op::BtS | Op::BfS), slot }) =
                    hand_plan(step, key)
            {
                self.conditional_end(st, u, step, key, br, slot, loop_head, loop_label);
                return;
            } else if i + 1 == len && !step.delayed && op == Op::LdcSr && Mode::of(key).md {
                self.ldc_sr_fast(&mut st, step);
            } else {
                self.step(&mut st, u, step, key);
            }
        }
        if !may_chain_after(last) || (decode(last.raw) == Op::LdcSr && !Mode::of(cur).md) {
            self.materialize(&mut st);
            self.e.leave();
            return;
        }
        self.finish_unit_exit(st, u, loop_head, loop_label);
    }

    /// The exact-timing check before a step after a unit's first: leave with `st` when the step's
    /// worst case would reach the cycle limit. Uses `S(0)` and `S(1)`.
    fn step_fits(&mut self, st: St, step: StepInfo) {
        let worst = st.cycles + step_cycles(step) as u32;
        self.e.add64(V::S(0), V64::Cycles, worst);
        self.e.load_ctx64(V::S(1), CTX_CYCLE_LIMIT);
        let exit = self.exit_to(st);
        self.e.branch64(Cond::Uge, V64::S(0), V64::S(1), exit);
    }

    /// One step of unit `u` that is neither a side exit nor a unit's conditional end.
    fn step(&mut self, st: &mut St, u: usize, step: StepInfo, key: Key) {
        match hand_plan(step, key) {
            Some(Plan::Simple(op)) => {
                self.inline_op(u, *st, step.pc, op, step.raw, step.pc, Mode::of(key));
                *st = st.then(1, straight(step.pc));
            }
            Some(Plan::Branch { op, slot: Some(slot) }) if !matches!(op, Op::BtS | Op::BfS) => {
                let miss = lower_mem::is_mem(slot).then(|| self.slow(*st, step.pc));
                let next = match lower::delayed(&mut self.e, step, op, slot, Mode::of(key), miss) {
                    Target::Const(pc) => Pc::Const(pc),
                    Target::InCpu => Pc::Mem,
                };
                let slot_pc = step.pc.wrapping_add(2);
                *st = st.then(2, Meta::Known { next, cur_pc: slot_pc, in_slot: true, last_pc: step.pc });
            }
            // A conditional branch reaches here only where `unit` does not split it, which it does
            // wherever one can be inline: the helper is always exact.
            _ => self.helper_step(st, step.pc),
        }
    }

    /// Run the step at `pc` on the helper: memory exact before, the counters and every pinned
    /// register reloaded after; the run leaves when the helper says so.
    fn helper_step(&mut self, st: &mut St, pc: u32) {
        self.materialize(st);
        self.e.call_helper(pc);
        self.e.alu(Alu::And, V::S(0), V::S(0), V::Imm(1));
        self.e.branch(Cond::Ne, V::S(0), V::Imm(0), self.out);
        *st = St::SETTLED;
    }

    /// Jump to `l` when the branch `op` (BT, BF, BT/S or BF/S) is not taken.
    fn unless_taken(&mut self, op: Op, l: Label) {
        let c = if matches!(op, Op::Bt | Op::BtS) { Cond::Eq } else { Cond::Ne };
        self.e.branch(c, V::G(Gr::T), V::Imm(0), l);
    }

    /// A BT or BF in the middle of a unit. Taken, the state is set for the target: a region edge
    /// when the target is a unit of the region, otherwise the run chains or leaves under `key`. Not
    /// taken, the unit goes on.
    fn side_branch(&mut self, st: &mut St, step: StepInfo, op: Op, key: Key) {
        let cont = self.e.label();
        self.unless_taken(op, cont);
        let target = branch_target(step.pc, step.raw, false);
        let mut taken =
            st.then(1, Meta::Known { next: Pc::Const(target), cur_pc: step.pc, in_slot: false, last_pc: step.pc });
        if let Some(t) = self.region.target(target, key) {
            self.materialize(&mut taken);
            let fail = self.e.label();
            self.edge(t, None, fail);
            self.e.bind(fail);
        }
        self.leave_chain(taken, key);
        self.e.bind(cont);
        *st = st.then(1, straight(step.pc));
    }

    /// A conditional branch (BT, BF, BT/S, BF/S) at the end of unit `u`: both sides have a PC known
    /// at compile time, and each goes on to the loop-back, region edge and chain tests of the end.
    #[allow(clippy::too_many_arguments, reason = "the unit's end, one value each")]
    fn conditional_end(
        &mut self,
        st: St,
        u: usize,
        step: StepInfo,
        key: Key,
        op: Op,
        slot: Option<Op>,
        loop_head: Option<usize>,
        loop_label: Option<Label>,
    ) {
        let not_taken = self.e.label();
        self.unless_taken(op, not_taken);
        let target = branch_target(step.pc, step.raw, false);
        let taken = if let Some(slot) = slot {
            // The slot runs on the taken side only; a memory miss there runs the whole step on the
            // helper from the state before it.
            let slot_pc = step.pc.wrapping_add(2);
            let mode = Mode::of(key);
            if lower_mem::is_mem(slot) {
                let miss = self.slow(st, step.pc);
                lower_mem::emit(&mut self.e, slot, step.slot, slot_pc, mode, miss);
            } else {
                lower::simple(&mut self.e, slot, step.slot, slot_pc, mode);
            }
            st.then(2, Meta::Known { next: Pc::Const(target), cur_pc: slot_pc, in_slot: true, last_pc: step.pc })
        } else {
            st.then(1, Meta::Known { next: Pc::Const(target), cur_pc: step.pc, in_slot: false, last_pc: step.pc })
        };
        self.finish_unit_exit(taken, u, loop_head, loop_label);
        self.e.bind(not_taken);
        self.finish_unit_exit(st.then(1, straight(step.pc)), u, loop_head, loop_label);
    }

    /// The end of a path through unit `u`: the native loop back, the region edges, then the chain
    /// or the exit. Always ends in a jump.
    fn finish_unit_exit(&mut self, mut st: St, u: usize, loop_head: Option<usize>, loop_label: Option<Label>) {
        let region = self.region;
        let unit = &region.units[u];
        let cur = unit.end;
        let const_pc = st.const_pc();
        if let (Some(j), Some(head)) = (loop_head, loop_label)
            && (const_pc.is_none() || const_pc == Some(unit.steps[j].pc))
        {
            let no_loop = self.e.label();
            let pass = (unit.steps.len() - j) as u32;
            self.loop_back(st, unit.steps[j].pc, pass, head, no_loop);
            self.e.bind(no_loop);
        }
        if let Some(pc) = const_pc {
            if let Some(t) = region.target(pc, cur) {
                self.materialize(&mut st);
                let fail = self.e.label();
                self.edge(t, None, fail);
                self.e.bind(fail);
            }
        } else {
            let mut materialized = false;
            for pc in region.end_candidates(u) {
                let Some(t) = region.target(pc, cur) else {
                    continue;
                };
                if !materialized {
                    self.materialize(&mut st);
                    materialized = true;
                }
                let fail = self.e.label();
                self.edge(t, Some(pc), fail);
                self.e.bind(fail);
            }
        }
        self.leave_chain(st, cur);
    }

    /// The native loop test at the end of a unit: when the CPU's PC is `target` (the start of the
    /// loop's head step), the pass of `pass` steps fits both budgets of the run and `target` is not
    /// a stop, store the state and jump to `head`; otherwise jump to `no_loop` with `st` untouched.
    fn loop_back(&mut self, st: St, target: u32, pass: u32, head: Label, no_loop: Label) {
        if st.const_pc() != Some(target) {
            self.e.load_cpu(V::S(0), PC);
            self.e.branch(Cond::Ne, V::S(0), V::Imm(target), no_loop);
        }
        self.cycles_fit(st.cycles + self.margin, no_loop);
        self.steps_fit(st.steps + pass, no_loop);
        self.stop_test(Some(target), no_loop);
        let mut taken = st;
        self.materialize(&mut taken);
        self.e.jump(head);
    }

    /// The test of a region edge to unit `t` (with the state materialized): when `pc` is given the
    /// CPU's PC must be it, and the unit must fit both budgets of the run. Taken, jump to the unit's
    /// head; otherwise to `fail`. Region edges have no stop test.
    fn edge(&mut self, t: usize, pc: Option<u32>, fail: Label) {
        let site = self.site(SITE_EDGE);
        if let Some(pc) = pc {
            self.e.load_cpu(V::S(0), PC);
            self.e.branch(Cond::Ne, V::S(0), V::Imm(pc), fail);
        }
        self.cycles_fit(self.margin, fail);
        let unit_steps = self.region.units[t].steps.len() as u32;
        self.steps_fit(unit_steps, fail);
        self.bump(site);
        self.e.jump(self.heads[t]);
    }

    /// Leave the unit for the CPU's PC under `key`: store the run state, chain to the linked block
    /// when the budgets allow, otherwise store the rest and leave the run.
    fn leave_chain(&mut self, mut st: St, key: Key) {
        self.store_state(&mut st, false);
        let site = self.site(SITE_EXIT);
        self.bump(site);
        let no_chain = self.e.label();
        self.chain(key, st.const_pc(), no_chain);
        self.e.bind(no_chain);
        self.store_tail_meta(st);
        self.e.leave();
    }

    /// Jump to `stop` when the stop bit of the PC (`pc`, or `cpu.pc` when `None`) is set: bit
    /// `(pc >> 1) & (STOP_BITS - 1)` of `BlockCtx::stops`. Uses `S(0)` to `S(2)`.
    fn stop_test(&mut self, pc: Option<u32>, stop: Label) {
        let e = &mut self.e;
        if let Some(pc) = pc {
            let bit = (pc >> 1) & (STOP_BITS as u32 - 1);
            e.load_ctx64(V::S(1), CTX_STOPS);
            e.load_mem(1, V::S(1), V::S(1), (bit >> 3) as i32);
            e.alu(Alu::And, V::S(1), V::S(1), V::Imm(1 << (bit & 7)));
            e.branch(Cond::Ne, V::S(1), V::Imm(0), stop);
        } else {
            e.load_cpu(V::S(0), PC);
            e.alu(Alu::Shr, V::S(0), V::S(0), V::Imm(1));
            e.alu(Alu::And, V::S(0), V::S(0), V::Imm(STOP_BITS as u32 - 1));
            e.alu(Alu::Shr, V::S(2), V::S(0), V::Imm(3));
            e.load_ctx64(V::S(1), CTX_STOPS);
            e.add_index64(V::S(1), V64::S(1), V::S(2), 0);
            e.load_mem(1, V::S(2), V::S(1), 0);
            e.alu(Alu::And, V::S(1), V::S(0), V::Imm(7));
            e.alu(Alu::Shr, V::S(2), V::S(2), V::S(1));
            e.alu(Alu::And, V::S(2), V::S(2), V::Imm(1));
            e.branch(Cond::Ne, V::S(2), V::Imm(0), stop);
        }
    }

    /// The chain: the stop test of the PC, the slot `((pc >> 1) ^ (pc >> 13) ^ key) & (DIRECT_SLOTS -
    /// 1)`, its chain-attempt counter when `hot` is set (reaching `hot` leaves), then the link must
    /// be the block at the PC under `key`, linked, with `cycles + margin < cycle_limit` and `steps +
    /// its steps <= step_limit`: jump to it. Anything else jumps to `no_chain`. `pc` is the CPU's
    /// PC when known at compile time; otherwise it is read from `cpu.pc`, where the state is stored.
    fn chain(&mut self, key: Key, pc: Option<u32>, no_chain: Label) {
        let k = u32::from(key.bits());
        self.stop_test(pc, no_chain);
        // The link's address goes to S(1).
        if let Some(pc) = pc {
            let slot = ((pc >> 1) ^ (pc >> 13) ^ k) & (DIRECT_SLOTS as u32 - 1);
            if let Some(hot) = self.hot {
                self.e.load_ctx64(V::S(2), CTX_LINK_HITS);
                self.e.add64(V::S(2), V64::S(2), 8 * slot);
                self.count_attempt(hot, no_chain);
            }
            self.cycles_fit(self.margin, no_chain);
            self.e.load_ctx64(V::S(1), CTX_LINKS);
            self.e.add64(V::S(1), V64::S(1), 16 * slot);
            self.e.load_mem(4, V::S(2), V::S(1), offset_of!(Link, pc) as i32);
            self.e.branch(Cond::Ne, V::S(2), V::Imm(pc), no_chain);
        } else {
            let e = &mut self.e;
            e.load_cpu(V::S(0), PC);
            e.alu(Alu::Shr, V::S(1), V::S(0), V::Imm(1));
            e.alu(Alu::Shr, V::S(2), V::S(0), V::Imm(13));
            e.alu(Alu::Xor, V::S(1), V::S(1), V::S(2));
            e.alu(Alu::Xor, V::S(1), V::S(1), V::Imm(k));
            e.alu(Alu::And, V::S(1), V::S(1), V::Imm(DIRECT_SLOTS as u32 - 1));
            if let Some(hot) = self.hot {
                self.e.load_ctx64(V::S(2), CTX_LINK_HITS);
                self.e.add_index64(V::S(2), V64::S(2), V::S(1), 3);
                self.count_attempt(hot, no_chain);
            }
            self.cycles_fit(self.margin, no_chain);
            let e = &mut self.e;
            e.load_ctx64(V::S(2), CTX_LINKS);
            e.add_index64(V::S(1), V64::S(2), V::S(1), 4);
            e.load_cpu(V::S(0), PC);
            e.load_mem(4, V::S(2), V::S(1), offset_of!(Link, pc) as i32);
            e.branch(Cond::Ne, V::S(2), V::S(0), no_chain);
        }
        // The key in bits 0..8 of `key_steps`, the block's steps above.
        self.e.load_mem(4, V::S(2), V::S(1), offset_of!(Link, key_steps) as i32);
        self.e.alu(Alu::And, V::S(0), V::S(2), V::Imm(0xFF));
        self.e.branch(Cond::Ne, V::S(0), V::Imm(k), no_chain);
        self.e.alu(Alu::Shr, V::S(2), V::S(2), V::Imm(8));
        self.e.add_index64(V::S(0), V64::Steps, V::S(2), 0);
        self.e.load_ctx64(V::S(2), CTX_STEP_LIMIT);
        self.e.branch64(Cond::Ugt, V64::S(0), V64::S(2), no_chain);
        self.e.load_mem(8, V::S(0), V::S(1), offset_of!(Link, func) as i32);
        self.e.branch64(Cond::Eq, V64::S(0), V64::Imm(0), no_chain);
        if self.counters != 0 {
            self.e.load_ctx64(V::S(1), CTX_CHAINS);
            self.e.add64(V::S(1), V64::S(1), 1);
            self.e.store_ctx64(CTX_CHAINS, V::S(1));
        }
        self.e.jump_to(V::S(0));
    }

    /// Add one to the chain-attempt counter at the address in `S(2)`, and jump to `no_chain` when it
    /// reaches `hot`. Uses `S(0)` and `S(2)`.
    fn count_attempt(&mut self, hot: u64, no_chain: Label) {
        let e = &mut self.e;
        e.load_mem(8, V::S(0), V::S(2), 0);
        e.add64(V::S(0), V64::S(0), 1);
        e.store_mem64(V::S(2), 0, V::S(0));
        if let Ok(h) = u32::try_from(hot) {
            e.branch64(Cond::Eq, V64::S(0), V64::Imm(h), no_chain);
        } else {
            e.mov64(V::S(2), hot);
            e.branch64(Cond::Eq, V64::S(0), V64::S(2), no_chain);
        }
    }

    /// `LDC Rm,SR` as the last, non-delayed step of a unit in privileged mode (see
    /// `inline::InlineEmitter::emit_ldc_sr_fast`): when MD, RB, BL and FD keep their values, SR and
    /// T take the new value inline and the unit ends as usual, except that a lower IMASK leaves the
    /// run (the dispatcher checks interrupts again). Any change of those bits runs the step on the
    /// helper from its start and leaves the run.
    fn ldc_sr_fast(&mut self, st: &mut St, step: StepInfo) {
        let rm = V::G(Gr::R(n(step.raw) as u8));
        let slow = self.slow(*st, step.pc);
        let e = &mut self.e;
        e.alu(Alu::And, V::S(0), rm, V::Imm(sr::VALID));
        e.load_cpu(V::S(1), SR);
        e.alu(Alu::Xor, V::S(2), V::S(1), V::S(0));
        e.alu(Alu::And, V::S(2), V::S(2), V::Imm(sr::MD | sr::RB | sr::BL | sr::FD));
        e.branch(Cond::Ne, V::S(2), V::Imm(0), slow);
        e.store_cpu(SR, V::S(0));
        e.alu(Alu::And, V::G(Gr::T), V::S(0), V::Imm(1));
        *st = st.then(1, straight(step.pc));
        let e = &mut self.e;
        e.alu(Alu::And, V::S(1), V::S(1), V::Imm(sr::IMASK));
        e.alu(Alu::And, V::S(0), V::S(0), V::Imm(sr::IMASK));
        let unmasked = self.exit_to(*st);
        self.e.branch(Cond::Ult, V::S(0), V::S(1), unmasked);
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use sh4::cpu::{fpscr, sr};

    use super::{compile, hand_plan};
    use crate::Key;
    use crate::discover::StepInfo;
    use crate::region::Region;

    /// Whether the A64 instruction word `w` is a fused multiply-add of any form: FMADD, FMSUB,
    /// FNMADD and FNMSUB (scalar, any precision), and FMLA and FMLS on single or double precision
    /// (vector, and by element, vector or scalar).
    fn is_fused(w: u32) -> bool {
        w & 0xFF00_0000 == 0x1F00_0000 || w & 0xBF20_FC00 == 0x0E20_CC00 || w & 0xAF00_B400 == 0x0F00_1000
    }

    /// The emitted code of a block holding every FPU instruction the hand backend lowers, FMAC on
    /// two register sets among them, contains no fused multiply-add, in every FPSCR mode the
    /// instructions are inline in. FMAC must round twice (f64 product, f64 sum, then f32); a fused
    /// f64 multiply-add gives the same bits as the twice-rounded sum on the runtime test's operands,
    /// so this static check is what rules it out.
    #[test]
    fn emitted_fp_code_has_no_fused_multiply_add() {
        // The scanner knows the forms: fmadd s0,s1,s2,s3; fmadd d; fmsub; fnmadd; fnmsub;
        // fmla v0.4s; fmls v0.4s; fmla v0.4s by element; fmls by element; fmla s0 by element.
        for w in [
            0x1F02_0C20,
            0x1F42_0C20,
            0x1F02_8C20,
            0x1F22_0C20,
            0x1F22_8C20,
            0x4E22_CC20,
            0x4EA2_CC20,
            0x4F82_1020,
            0x4F82_5020,
            0x5F82_1020,
        ] {
            assert!(is_fused(w), "{w:#010x}");
        }
        // ... and not the unfused ones FMAC uses: fadd s, fmul s, fmul d, fadd d, fcvt d,s, fcvt s,d.
        for w in [0x1E22_2820, 0x1E22_0820, 0x1E61_0800, 0x1E62_2800, 0x1E22_C020, 0x1E62_4000] {
            assert!(!is_fused(w), "{w:#010x}");
        }
        let raws: [u16; 26] = [
            0xF120, // fadd fr2,fr1
            0xF121, // fsub
            0xF122, // fmul
            0xF123, // fdiv
            0xF21E, // fmac fr0,fr1,fr2
            0xFEDE, // fmac fr0,fr13,fr14
            0xF124, // fcmp/eq
            0xF125, // fcmp/gt
            0xF15D, // fabs fr1
            0xF14D, // fneg fr1
            0xF12D, // float fpul,fr1
            0xF13D, // ftrc fr1,fpul
            0xF18D, // fldi0 fr1
            0xF19D, // fldi1 fr1
            0xF11D, // flds fr1,fpul
            0xF10D, // fsts fpul,fr1
            0xF12C, // fmov fr2,fr1
            0x415A, // lds r1,fpul
            0x015A, // sts fpul,r1
            0x016A, // sts fpscr,r1
            0xF148, // fmov.s @r4,fr1
            0xF14A, // fmov.s fr4,@r1
            0xFBFD, // frchg
            0xF3FD, // fschg
            0xF3FD, // fschg
            0xFBFD, // frchg
        ];
        for f in [0, fpscr::DN, fpscr::FR, fpscr::SZ, fpscr::DN | fpscr::FR | fpscr::SZ] {
            let key = Key::of(sr::MD, f);
            let mut steps: Vec<StepInfo> = raws
                .iter()
                .enumerate()
                .map(|(i, &raw)| StepInfo { pc: 0x0001_0000 + 2 * i as u32, raw, delayed: false, slot: 0 })
                .collect();
            steps.push(StepInfo { pc: 0x0001_0000 + 2 * raws.len() as u32, raw: 0xAFFE, delayed: true, slot: 0x0009 });
            let region = Region::single(0x0001_0000, key, steps.clone());
            for (step, &k) in steps.iter().zip(&region.units[0].keys) {
                assert!(hand_plan(*step, k).is_some(), "{:04x} is not inline with FPSCR {f:#x}", step.raw);
            }
            let code = compile(&region, None, false, false).expect("the block compiles");
            let words: Vec<u32> = code.bytes.as_chunks::<4>().0.iter().map(|&c| u32::from_le_bytes(c)).collect();
            let fused: Vec<String> = words.iter().filter(|&&w| is_fused(w)).map(|w| format!("{w:#010x}")).collect();
            assert!(fused.is_empty(), "fused multiply-adds with FPSCR {f:#x}: {fused:?}");
            // FMAC's f64 multiply (fmul d0, d0, d1) is there: the scan saw the FP code.
            assert!(words.contains(&0x1E61_0800), "no FMAC in the code with FPSCR {f:#x}");
        }
    }
}
