//! The arm64 emitter of the hand-written backend, and its entry stub.
//!
//! Every guest register lives in a host register (see `regmap`). Where an instruction cannot take an
//! operand as it is (a constant that does not encode, for example), a scratch register is borrowed:
//! pushed to the stack, used, and popped, so no value the caller holds is lost.

// dynasm! expands each dynamic operand into `let _dyn_reg: u8 = expr.into();` and similar
// statements carrying our spans, which these lints flag; register code uses one-letter operand names.
#![allow(
    clippy::used_underscore_binding,
    clippy::useless_conversion,
    clippy::unnecessary_semicolon,
    clippy::many_single_char_names,
    reason = "dynasm! expansions and register-level operand names"
)]

use dynasmrt::aarch64::{Aarch64Relocation, encode_logical_immediate_32bit, encode_logical_immediate_64bit};
use dynasmrt::{DynasmApi, DynasmLabelApi, VecAssembler, dynasm};
use sh4::cpu::jit_layout as cpu_off;

use super::emit::{
    Alu, CTX_CODE_BITS, CTX_CPU, CTX_CYCLES, CTX_ENTRY, CTX_HELPER, CTX_RAM_MAP, CTX_STEPS, CTX_WRITE_MAP, Cond, Emit,
    FBin, Label, Un, V, V64,
};
use super::regmap::{CPU, CTX, CYCLES, FPSCR, FPSCR_FR_SHIFT, FR, Gr, Home, RAM_MAP, SCRATCH, SR, STEPS, fr_home, home};
use crate::runtime::{RAM_MAP_CODE, RAM_MAP_INVALID};

macro_rules! a64 {
    ($ops:expr ; $($t:tt)*) => {
        dynasm!($ops ; .arch aarch64 ; $($t)*)
    };
}

/// Emit a conditional instruction for each [`Cond`]: `$body` gets the condition token.
macro_rules! by_cond {
    ($c:expr, $mac:ident) => {
        match $c {
            Cond::Eq => $mac!(eq),
            Cond::Ne => $mac!(ne),
            Cond::Ult => $mac!(lo),
            Cond::Ule => $mac!(ls),
            Cond::Ugt => $mac!(hi),
            Cond::Uge => $mac!(hs),
            Cond::Slt => $mac!(lt),
            Cond::Sle => $mac!(le),
            Cond::Sgt => $mac!(gt),
            Cond::Sge => $mac!(ge),
        }
    };
}

/// A resolved operand: a host register or a constant.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    R(u8),
    I(u32),
}

/// The out-of-line part of a store's RAM check (see [`Emit::access`]), placed after the fragment:
/// entered at `at` when the write map's test fails, it jumps to `miss` unless only the chunk's
/// code flag was set and the address's own page holds no compiled code, in which case it clears
/// the flag in the pointer and returns to `back`.
struct CodeCheck {
    at: Label,
    back: Label,
    miss: Label,
    width: u8,
    /// The register holding the guest address (32 bits).
    addr: u8,
}

/// An out-of-line FP fix-up, placed after the fragment: entered at `at` when an FP result is a
/// NaN, it puts the interpreter's NaN in place of the host's and returns to `back`.
enum FpFix {
    /// FADD or FMUL: the result in `s0` becomes the first NaN of `a` (`FRn`) and `b` (`FRm`),
    /// quieted, when either is one.
    FirstNan { at: Label, back: Label, a: u8, b: u8 },
    /// FMAC: the sum in `d0` becomes the first NaN of `FR0` (`fr0`, widened again into `d3`), `d1`
    /// (`FRm`) and `d2` (`FRn`), when any is one.
    Fmac { at: Label, back: Label, fr0: u8 },
}

/// The arm64 fragment emitter.
pub(crate) struct A64 {
    ops: VecAssembler<Aarch64Relocation>,
    fr_bank: u8,
    err: Option<String>,
    code_checks: Vec<CodeCheck>,
    fp_fixes: Vec<FpFix>,
}

impl A64 {
    pub(crate) fn new() -> Self {
        Self { ops: VecAssembler::new(0), fr_bank: 0, err: None, code_checks: Vec::new(), fp_fixes: Vec::new() }
    }

    /// The vector register of `FRn` (visible bank). Every FR register is pinned on arm64.
    fn fr(&mut self, n: u8) -> u8 {
        if let Home::Host(v) = fr_home(n) {
            v
        } else {
            self.fail(format!("FR{n} has a memory home, which the arm64 emitter does not support"));
            16
        }
    }

    /// Store the pinned FR registers to the row `cpu.fpscr` selects. Uses `t` as a temporary.
    fn store_fr(&mut self, t: u8) {
        self.fr_row(t);
        for n in (0..16u8).step_by(2) {
            if let (Home::Host(a), Home::Host(b)) = (fr_home(n), fr_home(n + 1)) {
                a64!(self.ops ; stp S(a), S(b), [X(t), 4 * i32::from(n)]);
            }
        }
    }

    /// Load the pinned FR registers from the row `cpu.fpscr` selects. Uses `t` as a temporary.
    fn load_fr(&mut self, t: u8) {
        self.fr_row(t);
        for n in (0..16u8).step_by(2) {
            if let (Home::Host(a), Home::Host(b)) = (fr_home(n), fr_home(n + 1)) {
                a64!(self.ops ; ldp S(a), S(b), [X(t), 4 * i32::from(n)]);
            }
        }
    }

    /// The out-of-line part of an FP result fix-up (see [`FpFix`]).
    fn fp_fix(&mut self, f: &FpFix) {
        match *f {
            FpFix::FirstNan { at, back, a, b } => {
                let (pick_a, pick_b, quiet) = (self.label(), self.label(), self.label());
                self.bind(at);
                a64!(self.ops
                    ; fcmp S(a), S(a)
                    ; b.vs =>pick_a
                    ; fcmp S(b), S(b)
                    ; b.vs =>pick_b
                    ; b =>back
                    ; =>pick_a
                    ; fmov W(SCRATCH[0]), S(a)
                    ; b =>quiet
                    ; =>pick_b
                    ; fmov W(SCRATCH[0]), S(b)
                    ; =>quiet
                    ; orr WSP(SCRATCH[0]), W(SCRATCH[0]), 0x0040_0000
                    ; fmov s0, W(SCRATCH[0])
                    ; b =>back
                );
            }
            FpFix::Fmac { at, back, fr0 } => {
                let (take3, take1, take2) = (self.label(), self.label(), self.label());
                self.bind(at);
                a64!(self.ops
                    ; fcvt d3, S(fr0)
                    ; fcmp d3, d3
                    ; b.vs =>take3
                    ; fcmp d1, d1
                    ; b.vs =>take1
                    ; fcmp d2, d2
                    ; b.vs =>take2
                    ; b =>back
                    ; =>take3
                    ; fmov d0, d3
                    ; b =>back
                    ; =>take1
                    ; fmov d0, d1
                    ; b =>back
                    ; =>take2
                    ; fmov d0, d2
                    ; b =>back
                );
            }
        }
    }

    fn fail(&mut self, what: String) {
        self.err.get_or_insert(what);
    }

    fn op(&mut self, v: V) -> Op {
        match v {
            V::G(g) => {
                if let Home::Host(r) = home(g) {
                    Op::R(r)
                } else {
                    self.fail(format!("{g:?} has a memory home, which the arm64 emitter does not support"));
                    Op::R(SCRATCH[0])
                }
            }
            V::S(n) => {
                if let Some(&r) = SCRATCH.get(usize::from(n)) {
                    Op::R(r)
                } else {
                    self.fail(format!("no scratch register S({n})"));
                    Op::R(SCRATCH[0])
                }
            }
            V::Imm(x) => Op::I(x),
        }
    }

    /// The register of a source operand that must be a register (not a constant).
    fn src(&mut self, v: V) -> u8 {
        if let Op::R(r) = self.op(v) {
            r
        } else {
            self.fail(format!("constant source {v:?} where a register is needed"));
            SCRATCH[0]
        }
    }

    /// The register of a destination operand.
    fn dst(&mut self, v: V) -> u8 {
        if let Op::R(r) = self.op(v) {
            r
        } else {
            self.fail(format!("constant destination {v:?}"));
            SCRATCH[0]
        }
    }

    /// The register of a 64-bit scratch operand.
    fn scratch64(&mut self, v: V) -> u8 {
        if let V::S(_) = v {
            self.dst(v)
        } else {
            self.fail(format!("64-bit operand {v:?} is not a scratch register"));
            SCRATCH[0]
        }
    }

    /// Push a scratch register that is none of `avoid` and return it; [`A64::give_back`] pops it.
    fn borrow(&mut self, avoid: &[u8]) -> u8 {
        let t = SCRATCH.iter().copied().find(|r| !avoid.contains(r)).unwrap_or(SCRATCH[0]);
        a64!(self.ops ; str X(t), [sp, #-16]!);
        t
    }

    fn give_back(&mut self, t: u8) {
        a64!(self.ops ; ldr X(t), [sp], #16);
    }

    /// `d = v` (32-bit).
    fn mov_imm(&mut self, d: u8, v: u32) {
        let (lo, hi) = (v & 0xFFFF, v >> 16);
        if hi == 0 {
            a64!(self.ops ; movz W(d), lo);
        } else if lo == 0 {
            a64!(self.ops ; movz W(d), hi, lsl #16);
        } else if hi == 0xFFFF {
            a64!(self.ops ; movn W(d), !lo & 0xFFFF);
        } else {
            a64!(self.ops ; movz W(d), lo ; movk W(d), hi, lsl #16);
        }
    }

    fn mov_reg(&mut self, d: u8, s: u8) {
        if d != s {
            a64!(self.ops ; mov W(d), W(s));
        }
    }

    /// `d = a op b` on registers.
    fn rrr(&mut self, op: Alu, d: u8, a: u8, b: u8) {
        match op {
            Alu::Add => a64!(self.ops ; add W(d), W(a), W(b)),
            Alu::Sub => a64!(self.ops ; sub W(d), W(a), W(b)),
            Alu::And => a64!(self.ops ; and W(d), W(a), W(b)),
            Alu::Or => a64!(self.ops ; orr W(d), W(a), W(b)),
            Alu::Xor => a64!(self.ops ; eor W(d), W(a), W(b)),
            Alu::Shl => a64!(self.ops ; lslv W(d), W(a), W(b)),
            Alu::Shr => a64!(self.ops ; lsrv W(d), W(a), W(b)),
            Alu::Sar => a64!(self.ops ; asrv W(d), W(a), W(b)),
            Alu::Ror => a64!(self.ops ; rorv W(d), W(a), W(b)),
            Alu::Mul => a64!(self.ops ; mul W(d), W(a), W(b)),
        }
    }

    /// `d = a op y` through a register holding `y`.
    fn via_reg(&mut self, op: Alu, d: u8, a: u8, y: u32) {
        if d == a {
            let t = self.borrow(&[d]);
            self.mov_imm(t, y);
            self.rrr(op, d, a, t);
            self.give_back(t);
        } else {
            self.mov_imm(d, y);
            self.rrr(op, d, a, d);
        }
    }

    /// `d = a + k` with a 64-bit (`wide`) or 32-bit add, using the immediate forms when `k` fits.
    fn add_imm(&mut self, d: u8, a: u8, k: u32, wide: bool) -> bool {
        let n = k.wrapping_neg();
        // A 12-bit immediate, optionally shifted left by 12.
        let high = |x: u32| x.trailing_zeros() >= 12 && x < 1 << 24;
        match wide {
            false if k < 4096 => a64!(self.ops ; add WSP(d), WSP(a), k),
            false if n < 4096 => a64!(self.ops ; sub WSP(d), WSP(a), n),
            false if high(k) => a64!(self.ops ; add WSP(d), WSP(a), k >> 12, lsl #12),
            false if high(n) => a64!(self.ops ; sub WSP(d), WSP(a), n >> 12, lsl #12),
            true if k < 4096 => a64!(self.ops ; add XSP(d), XSP(a), k),
            true if high(k) => a64!(self.ops ; add XSP(d), XSP(a), k >> 12, lsl #12),
            _ => return false,
        }
        true
    }

    /// `d = a op y`.
    fn rri(&mut self, op: Alu, d: u8, a: u8, y: u32) {
        match op {
            Alu::Add | Alu::Sub => {
                let k = if op == Alu::Add { y } else { y.wrapping_neg() };
                if !self.add_imm(d, a, k, false) {
                    self.via_reg(op, d, a, y);
                }
            }
            Alu::And if y == 0 => a64!(self.ops ; mov W(d), wzr),
            Alu::And if y == u32::MAX => self.mov_reg(d, a),
            Alu::Or | Alu::Xor if y == 0 => self.mov_reg(d, a),
            Alu::Or if y == u32::MAX => a64!(self.ops ; movn W(d), 0),
            Alu::Xor if y == u32::MAX => a64!(self.ops ; mvn W(d), W(a)),
            Alu::And | Alu::Or | Alu::Xor if encode_logical_immediate_32bit(y).is_none() => self.via_reg(op, d, a, y),
            Alu::And => a64!(self.ops ; and WSP(d), W(a), y),
            Alu::Or => a64!(self.ops ; orr WSP(d), W(a), y),
            Alu::Xor => a64!(self.ops ; eor WSP(d), W(a), y),
            Alu::Shl | Alu::Shr | Alu::Sar | Alu::Ror if y.trailing_zeros() >= 5 => self.mov_reg(d, a),
            Alu::Shl => a64!(self.ops ; lsl W(d), W(a), y & 31),
            Alu::Shr => a64!(self.ops ; lsr W(d), W(a), y & 31),
            Alu::Sar => a64!(self.ops ; asr W(d), W(a), y & 31),
            Alu::Ror => a64!(self.ops ; ror W(d), W(a), y & 31),
            Alu::Mul => self.via_reg(op, d, a, y),
        }
    }

    /// Set the flags for `a ? b` (32-bit). Returns the condition to test, or the answer when both
    /// operands are constants.
    fn cmp(&mut self, c: Cond, a: V, b: V) -> Result<Cond, bool> {
        let (a, b) = (self.op(a), self.op(b));
        let (c, ra, b) = match (a, b) {
            (Op::I(x), Op::I(y)) => return Err(c.eval(x, y)),
            (Op::I(x), Op::R(rb)) => (c.swap(), rb, Op::I(x)),
            (Op::R(ra), b) => (c, ra, b),
        };
        match b {
            Op::R(rb) => a64!(self.ops ; cmp W(ra), W(rb)),
            Op::I(y) if y < 4096 => a64!(self.ops ; cmp WSP(ra), y),
            Op::I(y) if y.wrapping_neg() < 4096 => a64!(self.ops ; cmn WSP(ra), y.wrapping_neg()),
            Op::I(y) => {
                let t = self.borrow(&[ra]);
                self.mov_imm(t, y);
                a64!(self.ops ; cmp W(ra), W(t));
                self.give_back(t);
            }
        }
        Ok(c)
    }

    fn op64(&mut self, v: V64) -> Op {
        match v {
            V64::Cycles => Op::R(CYCLES),
            V64::Steps => Op::R(STEPS),
            V64::S(n) => Op::R(self.scratch64(V::S(n))),
            V64::Imm(x) => Op::I(x),
        }
    }

    /// Set the flags for `a ? b` (64-bit), as [`A64::cmp`].
    fn cmp64(&mut self, c: Cond, a: V64, b: V64) -> Result<Cond, bool> {
        let (a, b) = (self.op64(a), self.op64(b));
        let (c, ra, b) = match (a, b) {
            (Op::I(x), Op::I(y)) => return Err(c.eval64(u64::from(x), u64::from(y), i64::from(x), i64::from(y))),
            (Op::I(x), Op::R(rb)) => (c.swap(), rb, Op::I(x)),
            (Op::R(ra), b) => (c, ra, b),
        };
        match b {
            Op::R(rb) => a64!(self.ops ; cmp X(ra), X(rb)),
            Op::I(y) if y < 4096 => a64!(self.ops ; cmp XSP(ra), y),
            Op::I(y) => {
                let t = self.borrow(&[ra]);
                self.mov_imm(t, y);
                a64!(self.ops ; cmp X(ra), X(t));
                self.give_back(t);
            }
        }
        Ok(c)
    }

    fn branch_on(&mut self, c: Result<Cond, bool>, l: Label) {
        match c {
            Err(true) => self.jump(l),
            Err(false) => {}
            Ok(c) => {
                macro_rules! b {
                    ($cc:ident) => {
                        a64!(self.ops ; b.$cc =>l)
                    };
                }
                by_cond!(c, b);
            }
        }
    }

    /// Check that `off` is a valid scaled unsigned offset for an access of `size` bytes.
    fn offset_ok(&mut self, off: i32, size: i32) -> bool {
        let ok = off >= 0 && off % size == 0 && off / size < 4096;
        if !ok {
            self.fail(format!("offset {off} does not encode for a {size}-byte access"));
        }
        ok
    }

    /// `d = *(base + off)` (32-bit).
    fn load32(&mut self, d: V, base: u8, off: i32) {
        let d = self.dst(d);
        if self.offset_ok(off, 4) {
            a64!(self.ops ; ldr W(d), [XSP(base), off as u32]);
        }
    }

    /// `*(base + off) = s` (32-bit, or 8-bit when `byte`).
    fn store_narrow(&mut self, base: u8, off: i32, s: V, byte: bool) {
        if !self.offset_ok(off, if byte { 1 } else { 4 }) {
            return;
        }
        let (r, borrowed) = match self.op(s) {
            Op::R(r) => (r, false),
            Op::I(0) => (31, false),
            Op::I(x) => {
                let t = self.borrow(&[]);
                self.mov_imm(t, x);
                (t, true)
            }
        };
        if byte {
            a64!(self.ops ; strb W(r), [XSP(base), off as u32]);
        } else {
            a64!(self.ops ; str W(r), [XSP(base), off as u32]);
        }
        if borrowed {
            self.give_back(r);
        }
    }

    /// Point scratch register `t` at the visible row of `Cpu::fr` (`cpu.fpscr` selects it now).
    #[allow(
        clippy::eq_op,
        clippy::absurd_extreme_comparisons,
        reason = "dynasm!'s range checks of the constant ubfx operands"
    )]
    fn fr_row(&mut self, t: u8) {
        a64!(self.ops
            ; ldr W(t), [XSP(CPU), FPSCR as u32]
            ; ubfx W(t), W(t), FPSCR_FR_SHIFT, 1
            ; add X(t), X(CPU), X(t), lsl #6
        );
        if !self.add_imm(t, t, FR as u32, true) {
            self.fail(format!("Cpu::fr offset {FR} does not encode"));
        }
    }

    /// Store every pinned guest register to `Cpu` (T into `sr`, FR into the row `cpu.fpscr` selects).
    /// Uses `t` as a temporary.
    fn store_guest(&mut self, t: u8) {
        for g in Gr::ALL {
            match (g, home(g)) {
                (Gr::T, Home::Host(r)) => a64!(self.ops
                    ; ldr W(t), [XSP(CPU), SR as u32]
                    ; bfi W(t), W(r), 0, 1
                    ; str W(t), [XSP(CPU), SR as u32]
                ),
                (_, Home::Host(r)) => a64!(self.ops ; str W(r), [XSP(CPU), g.cpu_off() as u32]),
                (_, Home::Cpu(_)) => {}
            }
        }
        self.store_fr(t);
    }

    /// Load every pinned guest register from `Cpu` (T from `sr`, FR from the row `cpu.fpscr`
    /// selects). Uses `t` as a temporary.
    fn load_guest(&mut self, t: u8) {
        for g in Gr::ALL {
            match (g, home(g)) {
                (Gr::T, Home::Host(r)) => a64!(self.ops
                    ; ldr W(r), [XSP(CPU), SR as u32]
                    ; and WSP(r), W(r), 1
                ),
                (_, Home::Host(r)) => a64!(self.ops ; ldr W(r), [XSP(CPU), g.cpu_off() as u32]),
                (_, Home::Cpu(_)) => {}
            }
        }
        self.load_fr(t);
    }

    fn store_counters(&mut self) {
        a64!(self.ops
            ; str X(CYCLES), [XSP(CTX), CTX_CYCLES as u32]
            ; str X(STEPS), [XSP(CTX), CTX_STEPS as u32]
        );
    }

    fn load_counters(&mut self) {
        a64!(self.ops
            ; ldr X(CYCLES), [XSP(CTX), CTX_CYCLES as u32]
            ; ldr X(STEPS), [XSP(CTX), CTX_STEPS as u32]
        );
    }

    fn add_counter(&mut self, r: u8, n: u32) {
        if !self.add_imm(r, r, n, true) {
            let t = self.borrow(&[]);
            self.mov_imm(t, n);
            a64!(self.ops ; add X(r), X(r), X(t));
            self.give_back(t);
        }
    }

    /// `tst X(r), mask` for a 64-bit mask that is a logical immediate.
    fn test64(&mut self, r: u8, mask: u64) {
        if encode_logical_immediate_64bit(mask).is_some() {
            a64!(self.ops ; tst X(r), mask);
        } else {
            self.fail(format!("mask {mask:#x} is not a logical immediate"));
        }
    }

    /// The helper call of [`Emit::call_helper`]: the step's PC is `pc`, or the one in `cpu.pc`.
    fn helper(&mut self, pc: Option<u32>) {
        self.store_guest(SCRATCH[0]);
        self.store_counters();
        a64!(self.ops ; mov x0, X(CTX));
        match pc {
            Some(pc) => self.mov_imm(SCRATCH[1], pc),
            None => a64!(self.ops ; ldr W(SCRATCH[1]), [XSP(CPU), cpu_off::PC as u32]),
        }
        a64!(self.ops
            ; ldr X(SCRATCH[2]), [XSP(CTX), CTX_HELPER as u32]
            ; str x30, [sp, #-16]!
            ; blr X(SCRATCH[2])
            ; ldr x30, [sp], #16
        );
        self.load_counters();
        self.load_guest(SCRATCH[1]);
    }

    /// The out-of-line part of a store check (see [`CodeCheck`]). The pointer is in `S(2)`; the
    /// physical page `(addr & 0x1FFF_FFFF) >> 12` is bit `page & 7` of byte `page >> 3` of the
    /// little-endian `code_bits` words.
    #[allow(
        clippy::eq_op,
        clippy::absurd_extreme_comparisons,
        reason = "dynasm!'s range checks of the constant ubfx operands"
    )]
    fn code_check(&mut self, c: &CodeCheck) {
        let (s0, s1, p) = (SCRATCH[0], SCRATCH[1], SCRATCH[2]);
        let (miss, back, a) = (c.miss, c.back, c.addr);
        self.bind(c.at);
        self.test64(p, RAM_MAP_INVALID | u64::from(c.width - 1));
        a64!(self.ops
            ; b.ne =>miss
            ; ubfx W(s0), W(a), 12, 17
            ; ldr X(s1), [XSP(CTX), CTX_CODE_BITS as u32]
            ; add X(s1), X(s1), X(s0), lsr #3
            ; ldrb W(s1), [XSP(s1)]
            ; and WSP(s0), W(s0), 7
            ; lsr W(s1), W(s1), W(s0)
            ; tst W(s1), 1
            ; b.ne =>miss
            ; and XSP(p), X(p), !RAM_MAP_CODE
            ; b =>back
        );
    }

    /// The entry stub (see `stubs`): a `BlockFn` that saves the callee-saved registers, loads the
    /// pinned state, calls `ctx.entry`, stores the pinned state back and returns 0.
    pub(crate) fn entry_stub() -> Result<Vec<u8>, String> {
        let mut e = Self::new();
        a64!(e.ops
            ; stp x29, x30, [sp, #-96]!
            ; mov x29, sp
            ; stp x19, x20, [sp, #16]
            ; stp x21, x22, [sp, #32]
            ; stp x23, x24, [sp, #48]
            ; stp x25, x26, [sp, #64]
            ; stp x27, x28, [sp, #80]
            ; mov X(CTX), x0
            ; ldr X(CPU), [XSP(CTX), CTX_CPU as u32]
            ; ldr X(RAM_MAP), [XSP(CTX), CTX_RAM_MAP as u32]
        );
        e.load_counters();
        e.load_guest(SCRATCH[0]);
        a64!(e.ops
            ; ldr x0, [XSP(CTX), CTX_ENTRY as u32]
            ; blr x0
        );
        e.store_guest(SCRATCH[0]);
        e.store_counters();
        a64!(e.ops
            ; ldp x19, x20, [sp, #16]
            ; ldp x21, x22, [sp, #32]
            ; ldp x23, x24, [sp, #48]
            ; ldp x25, x26, [sp, #64]
            ; ldp x27, x28, [sp, #80]
            ; ldp x29, x30, [sp], #96
            ; mov x0, xzr
            ; ret
        );
        e.finish()
    }
}

impl Emit for A64 {
    fn label(&mut self) -> Label {
        self.ops.new_dynamic_label()
    }

    fn bind(&mut self, l: Label) {
        a64!(self.ops ; =>l);
    }

    fn jump(&mut self, l: Label) {
        a64!(self.ops ; b =>l);
    }

    fn branch(&mut self, c: Cond, a: V, b: V, l: Label) {
        let c = self.cmp(c, a, b);
        self.branch_on(c, l);
    }

    fn branch64(&mut self, c: Cond, a: V64, b: V64, l: Label) {
        let c = self.cmp64(c, a, b);
        self.branch_on(c, l);
    }

    fn mov(&mut self, dst: V, src: V) {
        let d = self.dst(dst);
        match self.op(src) {
            Op::R(s) => self.mov_reg(d, s),
            Op::I(x) => self.mov_imm(d, x),
        }
    }

    fn alu(&mut self, op: Alu, dst: V, a: V, b: V) {
        let d = self.dst(dst);
        match (self.op(a), self.op(b)) {
            (Op::I(x), Op::I(y)) => self.mov_imm(d, op.eval(x, y)),
            (Op::R(ra), Op::R(rb)) => self.rrr(op, d, ra, rb),
            (Op::R(ra), Op::I(y)) => self.rri(op, d, ra, y),
            (Op::I(x), Op::R(rb)) if op.commutes() => self.rri(op, d, rb, x),
            (Op::I(x), Op::R(rb)) if d != rb => {
                self.mov_imm(d, x);
                self.rrr(op, d, d, rb);
            }
            (Op::I(x), Op::R(rb)) => {
                let t = self.borrow(&[d]);
                self.mov_imm(t, x);
                self.rrr(op, d, t, rb);
                self.give_back(t);
            }
        }
    }

    #[allow(
        clippy::eq_op,
        clippy::absurd_extreme_comparisons,
        reason = "dynasm!'s range checks of the constant bitfield operands"
    )]
    fn un(&mut self, op: Un, dst: V, src: V) {
        let d = self.dst(dst);
        let s = match self.op(src) {
            Op::R(s) => s,
            Op::I(x) => return self.mov_imm(d, op.eval(x)),
        };
        match op {
            Un::Not => a64!(self.ops ; mvn W(d), W(s)),
            Un::Neg => a64!(self.ops ; neg W(d), W(s)),
            Un::ExtsB => a64!(self.ops ; sxtb W(d), W(s)),
            Un::ExtsW => a64!(self.ops ; sxth W(d), W(s)),
            Un::ExtuB => a64!(self.ops ; uxtb W(d), W(s)),
            Un::ExtuW => a64!(self.ops ; uxth W(d), W(s)),
            // The high halfword stays; bits 0..8 and 8..16 exchange.
            Un::SwapB if d != s => {
                self.mov_reg(d, s);
                a64!(self.ops
                    ; bfxil W(d), W(s), 8, 8
                    ; bfi W(d), W(s), 8, 8
                );
            }
            Un::SwapB => {
                let t = self.borrow(&[d]);
                a64!(self.ops
                    ; rev16 W(t), W(d)
                    ; bfxil W(d), W(t), 0, 16
                );
                self.give_back(t);
            }
        }
    }

    fn mul_wide(&mut self, signed: bool, a: V, b: V) {
        if matches!(a, V::S(_)) || matches!(b, V::S(_)) {
            self.fail(format!("mul_wide of scratch operands {a:?} {b:?}"));
            return;
        }
        let (lo, hi) = (SCRATCH[0], SCRATCH[1]);
        let ra = match self.op(a) {
            Op::R(r) => r,
            Op::I(x) => {
                self.mov_imm(hi, x);
                hi
            }
        };
        let rb = match self.op(b) {
            Op::R(r) => r,
            Op::I(y) => {
                self.mov_imm(SCRATCH[2], y);
                SCRATCH[2]
            }
        };
        if signed {
            a64!(self.ops ; smull X(lo), W(ra), W(rb));
        } else {
            a64!(self.ops ; umull X(lo), W(ra), W(rb));
        }
        a64!(self.ops ; lsr X(hi), X(lo), 32);
    }

    fn in_memory(&self, v: V) -> bool {
        matches!(v, V::G(g) if matches!(home(g), Home::Cpu(_)))
    }

    fn set_cond(&mut self, c: Cond, dst: V, a: V, b: V) {
        let d = self.dst(dst);
        match self.cmp(c, a, b) {
            Err(hit) => self.mov_imm(d, u32::from(hit)),
            Ok(c) => {
                macro_rules! cset {
                    ($cc:ident) => {
                        a64!(self.ops ; cset W(d), $cc)
                    };
                }
                by_cond!(c, cset);
            }
        }
    }

    fn load_ctx(&mut self, dst: V, off: i32) {
        self.load32(dst, CTX, off);
    }

    fn store_ctx(&mut self, off: i32, src: V) {
        self.store_narrow(CTX, off, src, false);
    }

    fn load_ctx64(&mut self, dst: V, off: i32) {
        let d = self.scratch64(dst);
        if self.offset_ok(off, 8) {
            a64!(self.ops ; ldr X(d), [XSP(CTX), off as u32]);
        }
    }

    fn store_ctx64(&mut self, off: i32, src: V) {
        if !self.offset_ok(off, 8) {
            return;
        }
        match src {
            V::Imm(0) => a64!(self.ops ; str xzr, [XSP(CTX), off as u32]),
            V::Imm(x) => {
                let t = self.borrow(&[]);
                self.mov_imm(t, x);
                a64!(self.ops ; str X(t), [XSP(CTX), off as u32]);
                self.give_back(t);
            }
            _ => {
                let s = self.scratch64(src);
                a64!(self.ops ; str X(s), [XSP(CTX), off as u32]);
            }
        }
    }

    fn load_cpu(&mut self, dst: V, off: i32) {
        self.load32(dst, CPU, off);
    }

    fn store_cpu(&mut self, off: i32, src: V) {
        self.store_narrow(CPU, off, src, false);
    }

    fn store_cpu8(&mut self, off: i32, src: V) {
        self.store_narrow(CPU, off, src, true);
    }

    fn set_fr_bank(&mut self, bank: u8) {
        self.fr_bank = bank & 1;
    }

    fn fr_bits(&mut self, dst: V, n: u8) {
        match fr_home(n) {
            Home::Host(v) => {
                let d = self.dst(dst);
                a64!(self.ops ; fmov W(d), S(v));
            }
            Home::Cpu(off) => self.load32(dst, CPU, FR + 64 * i32::from(self.fr_bank) + off),
        }
    }

    fn set_fr_bits(&mut self, n: u8, src: V) {
        match fr_home(n) {
            Home::Host(v) => match self.op(src) {
                Op::R(s) => a64!(self.ops ; fmov S(v), W(s)),
                Op::I(x) => {
                    let t = self.borrow(&[]);
                    self.mov_imm(t, x);
                    a64!(self.ops ; fmov S(v), W(t));
                    self.give_back(t);
                }
            },
            Home::Cpu(off) => self.store_narrow(CPU, FR + 64 * i32::from(self.fr_bank) + off, src, false),
        }
    }

    fn fbin(&mut self, op: FBin, n: u8, m: u8) {
        let (a, b) = (self.fr(n), self.fr(m));
        match op {
            FBin::Add => a64!(self.ops ; fadd s0, S(a), S(b)),
            FBin::Sub => a64!(self.ops ; fsub s0, S(a), S(b)),
            FBin::Mul => a64!(self.ops ; fmul s0, S(a), S(b)),
            FBin::Div => a64!(self.ops ; fdiv s0, S(a), S(b)),
        }
        if matches!(op, FBin::Add | FBin::Mul) {
            let (at, back) = (self.label(), self.label());
            a64!(self.ops
                ; fcmp s0, s0
                ; b.vs =>at
            );
            self.bind(back);
            self.fp_fixes.push(FpFix::FirstNan { at, back, a, b });
        }
        a64!(self.ops ; fmov S(a), s0);
    }

    fn fmac(&mut self, n: u8, m: u8) {
        let (fr0, b, c) = (self.fr(0), self.fr(m), self.fr(n));
        let (at, back) = (self.label(), self.label());
        a64!(self.ops
            ; fcvt d0, S(fr0)
            ; fcvt d1, S(b)
            ; fmul d0, d0, d1
            ; fcvt d2, S(c)
            ; fadd d0, d0, d2
            ; fcmp d0, d0
            ; b.vs =>at
        );
        self.bind(back);
        a64!(self.ops ; fcvt S(c), d0);
        self.fp_fixes.push(FpFix::Fmac { at, back, fr0 });
    }

    fn fcmp(&mut self, gt: bool, n: u8, m: u8) {
        let (a, b) = (self.fr(n), self.fr(m));
        let t = self.dst(V::G(Gr::T));
        a64!(self.ops ; fcmp S(a), S(b));
        if gt {
            a64!(self.ops ; cset W(t), gt);
        } else {
            a64!(self.ops ; cset W(t), eq);
        }
    }

    fn float(&mut self, n: u8) {
        let d = self.fr(n);
        let fpul = self.src(V::G(Gr::Fpul));
        a64!(self.ops ; scvtf S(d), W(fpul));
    }

    fn ftrc(&mut self, n: u8) {
        let a = self.fr(n);
        let fpul = self.dst(V::G(Gr::Fpul));
        let (s0, s1) = (SCRATCH[0], SCRATCH[1]);
        // fcvtzs saturates and gives 0 for a NaN, which the SH-4 maps to 0x8000_0000.
        a64!(self.ops
            ; fcvtzs W(s0), S(a)
            ; fcmp S(a), S(a)
            ; movz W(s1), 0x8000, lsl #16
            ; csel W(fpul), W(s1), W(s0), vs
        );
    }

    fn spill_fr(&mut self) {
        self.store_fr(SCRATCH[1]);
    }

    fn reload_fr(&mut self) {
        self.load_fr(SCRATCH[1]);
    }

    fn add64(&mut self, dst: V, a: V64, k: u32) {
        let d = self.scratch64(dst);
        let r = match self.op64(a) {
            Op::R(r) => r,
            Op::I(x) => {
                self.mov_imm(d, x);
                d
            }
        };
        if self.add_imm(d, r, k, true) {
            return;
        }
        if d == r {
            let t = self.borrow(&[d]);
            self.mov_imm(t, k);
            a64!(self.ops ; add X(d), X(d), X(t));
            self.give_back(t);
        } else {
            self.mov_imm(d, k);
            a64!(self.ops ; add X(d), X(r), X(d));
        }
    }

    fn add_index64(&mut self, dst: V, base: V64, idx: V, shift: u8) {
        let d = self.scratch64(dst);
        let b = match self.op64(base) {
            Op::R(b) => b,
            Op::I(_) => {
                self.fail(format!("constant base {base:?}"));
                return;
            }
        };
        if shift > 4 {
            self.fail(format!("index shift {shift}"));
            return;
        }
        let shift = u32::from(shift);
        match self.op(idx) {
            Op::R(i) => a64!(self.ops ; add XSP(d), XSP(b), W(i), uxtw shift),
            Op::I(x) => {
                let t = if d == b { self.borrow(&[d]) } else { d };
                self.mov_imm(t, x);
                a64!(self.ops ; add XSP(d), XSP(b), W(t), uxtw shift);
                if t != d {
                    self.give_back(t);
                }
            }
        }
    }

    fn mov64(&mut self, dst: V, k: u64) {
        let d = self.scratch64(dst);
        let half = |i: u32| ((k >> (16 * i)) & 0xFFFF) as u32;
        a64!(self.ops ; movz X(d), half(0));
        for i in 1..4 {
            if half(i) != 0 {
                let h = half(i);
                match i {
                    1 => a64!(self.ops ; movk X(d), h, lsl #16),
                    2 => a64!(self.ops ; movk X(d), h, lsl #32),
                    _ => a64!(self.ops ; movk X(d), h, lsl #48),
                }
            }
        }
    }

    fn load_mem(&mut self, width: u8, dst: V, base: V, off: i32) {
        let d = self.scratch64(dst);
        let b = self.scratch64(base);
        let size = i32::from(width);
        if !matches!(width, 1 | 4 | 8) || off < 0 {
            self.fail(format!("load of {width} bytes at offset {off}"));
            return;
        }
        // The address in `a`: `base` itself when the offset encodes, else `base + off` in `d`.
        let (a, off) = if off % size == 0 && off / size < 4096 {
            (b, off as u32)
        } else {
            if !self.add_imm(d, b, off as u32, true) {
                let t = self.borrow(&[d, b]);
                self.mov_imm(t, off as u32);
                a64!(self.ops ; add X(d), X(b), X(t));
                self.give_back(t);
            }
            (d, 0)
        };
        match width {
            1 => a64!(self.ops ; ldrb W(d), [XSP(a), off]),
            4 => a64!(self.ops ; ldr W(d), [XSP(a), off]),
            _ => a64!(self.ops ; ldr X(d), [XSP(a), off]),
        }
    }

    fn store_mem64(&mut self, base: V, off: i32, src: V) {
        let b = self.scratch64(base);
        let s = self.scratch64(src);
        if off < 0 {
            self.fail(format!("store at offset {off}"));
            return;
        }
        if off % 8 == 0 && off / 8 < 4096 {
            a64!(self.ops ; str X(s), [XSP(b), off as u32]);
        } else {
            let t = self.borrow(&[b, s]);
            self.mov_imm(t, off as u32);
            a64!(self.ops ; add X(t), X(b), X(t) ; str X(s), [X(t)]);
            self.give_back(t);
        }
    }

    fn add_cycles(&mut self, n: u32) {
        self.add_counter(CYCLES, n);
    }

    fn add_steps(&mut self, n: u32) {
        self.add_counter(STEPS, n);
    }

    fn call_helper(&mut self, pc: u32) {
        self.helper(Some(pc));
    }

    fn call_helper_at_cpu_pc(&mut self) {
        self.helper(None);
    }

    fn access(&mut self, width: u8, write: bool, addr: V, miss: Label) {
        if !matches!(width, 1 | 2 | 4 | 8) {
            self.fail(format!("access of {width} bytes"));
            return;
        }
        let (s0, s1, p) = (SCRATCH[0], SCRATCH[1], SCRATCH[2]);
        // The address stays in `a` (a guest register or S(1)) for the out-of-line page check.
        let a = match self.op(addr) {
            Op::R(r) if r == s0 || r == p => {
                self.mov_reg(s1, r);
                s1
            }
            Op::R(r) => r,
            Op::I(x) => {
                self.mov_imm(s1, x);
                s1
            }
        };
        let none = 0u32;
        if write {
            a64!(self.ops
                ; ldr X(p), [XSP(CTX), CTX_WRITE_MAP as u32]
                ; lsr W(s0), W(a), 20
                ; ldr X(p), [XSP(p), X(s0), lsl #3]
                ; add XSP(p), XSP(p), W(a), uxtw none
            );
            self.test64(p, RAM_MAP_INVALID | RAM_MAP_CODE | u64::from(width - 1));
            let (at, back) = (self.label(), self.label());
            a64!(self.ops ; b.ne =>at);
            self.bind(back);
            self.code_checks.push(CodeCheck { at, back, miss, width, addr: a });
        } else {
            a64!(self.ops
                ; lsr W(s0), W(a), 24
                ; ldr X(p), [XSP(RAM_MAP), X(s0), lsl #3]
                ; add XSP(p), XSP(p), W(a), uxtw none
            );
            self.test64(p, RAM_MAP_INVALID | u64::from(width - 1));
            a64!(self.ops ; b.ne =>miss);
        }
    }

    fn load_ptr(&mut self, width: u8, signed: bool, dst: V) {
        let d = self.dst(dst);
        let p = SCRATCH[2];
        if d == p {
            self.fail(format!("load into the pointer register {dst:?}"));
            return;
        }
        match (width, signed) {
            (1, true) => a64!(self.ops ; ldrsb W(d), [XSP(p)]),
            (1, false) => a64!(self.ops ; ldrb W(d), [XSP(p)]),
            (2, true) => a64!(self.ops ; ldrsh W(d), [XSP(p)]),
            (2, false) => a64!(self.ops ; ldrh W(d), [XSP(p)]),
            (4, _) => a64!(self.ops ; ldr W(d), [XSP(p)]),
            _ => self.fail(format!("load of {width} bytes")),
        }
    }

    fn store_ptr(&mut self, width: u8, val: V) {
        let p = SCRATCH[2];
        let r = match self.op(val) {
            Op::R(r) if r == p => {
                self.fail(format!("store of the pointer register {val:?}"));
                return;
            }
            Op::R(r) => r,
            Op::I(0) => 31,
            Op::I(x) => {
                self.mov_imm(SCRATCH[0], x);
                SCRATCH[0]
            }
        };
        match width {
            1 => a64!(self.ops ; strb W(r), [XSP(p)]),
            2 => a64!(self.ops ; strh W(r), [XSP(p)]),
            4 => a64!(self.ops ; str W(r), [XSP(p)]),
            _ => self.fail(format!("store of {width} bytes")),
        }
    }

    fn leave(&mut self) {
        a64!(self.ops ; ret);
    }

    fn jump_to(&mut self, target: V) {
        let r = self.scratch64(target);
        a64!(self.ops ; br X(r));
    }

    fn offset(&self) -> usize {
        self.ops.offset().0
    }

    fn finish(mut self) -> Result<Vec<u8>, String> {
        for c in std::mem::take(&mut self.code_checks) {
            self.code_check(&c);
        }
        for f in std::mem::take(&mut self.fp_fixes) {
            self.fp_fix(&f);
        }
        if let Some(err) = self.err {
            return Err(err);
        }
        self.ops.finalize().map_err(|e| format!("arm64 assembly failed: {e}"))
    }
}
