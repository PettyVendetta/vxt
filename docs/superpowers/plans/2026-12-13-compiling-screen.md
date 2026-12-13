# Compiling Screen Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** On a start that has to compile most of the JIT warm list, hold the start silent with a "Compiling" loading screen until the compile is done.

**Architecture:** The JIT gets a bounded drain helper. The engine gets a `Status::Compiling { percent }` and, in `warm::warm_up`, waits on the compile queue when the code cache supplied less than half of the warm list. The editor shows the new status on its existing loading screen, status strip and SETUP pill.

**Tech Stack:** Rust 2024; crates `sh4-jit` (crates/jit), `vxt-engine` (crates/engine), the plugin (crates/plugin, its own lock file); egui.

**Spec:** `docs/superpowers/specs/2026-12-13-compiling-screen-design.md`

## Global Constraints

- Release builds log nothing: any diagnostic goes behind `cfg!(any(debug_assertions, feature = "profiling"))`.
- No Claude/AI attribution in commits, code or comments; commit messages are one plain sentence.
- Full compile: the compile jobs still queued after the `CACHE_WAIT` are at least half of the warm list's entry points.
- Stall exit: `COMPILE_STALL_START` = 5 s with no job finished.
- Copy, exact: loading line `Compiling for this computer… {percent:.0}%`; state word `COMPILING…`; SETUP pill `Compiling {percent:.0}%` (the ellipsis is `\u{2026}`, as the existing strings write it).
- Ruling: the wait runs only when a code cache is in use (`jit.has_code_cache()`). Without one the cache never fills, so every start would wait; such starts behave as today.

## Review Focus

1. Partial compile (the learned list added a few hundred blocks): no screen, no wait — `is_full_compile` test in Task 3.
2. A compile job that never comes back: the start goes on 5 s after the last finished job — stall test in Task 3.
3. The instance is closed or reloaded during the compile (`stop` set): the wait ends within one poll (50 ms) — the loop checks `stop` before each drain (Task 3, reviewed in code).
4. More jobs in flight than at the start of the wait: the percentage stays at 0, never negative — test in Task 3.
5. A percentage arriving above 100 or below 0: the loading view clamps it — test in Task 2.

---

### Task 1: JIT drain helper

**Files:**
- Modify: `crates/jit/src/lib.rs` (next to `wait_installs`, ~line 533)
- Test: `crates/jit/src/tests.rs` (next to `wait_installs_returns_when_saved_blocks_are_in`, ~line 2655)

**Interfaces:**
- Produces: `pub fn drain_for<B: Bus>(&mut self, bus: &mut B, budget: Duration) -> usize` on `Jit`: handles finished jobs (via `accept`, as `wait_installs` does, polling the worker in steps of at most 10 ms) until none is in flight or `budget` passes; returns `self.pending_jobs()`. Returns 0 at once with nothing in flight or without an async worker.

- [ ] **Step 1: Write the failing tests** in `crates/jit/src/tests.rs`:
  - `drain_for_installs_compiled_blocks`: build the program and keys as `wait_installs_returns_when_saved_blocks_are_in` does, but with no code cache attached; `jit.set_async(true)`, `jit.set_hot_after(1)`, look every key up; then loop `jit.drain_for(&mut host.bus, Duration::from_millis(100))` until it returns 0 or 10 s pass. Assert `jit.pending_jobs() == 0` and `jit.stats.async_installs > 0`.
  - `drain_for_returns_at_once_when_idle`: a fresh async `Jit` with nothing looked up; `let t = Instant::now(); assert_eq!(jit.drain_for(&mut host.bus, Duration::from_secs(1)), 0); assert!(t.elapsed() < Duration::from_millis(100));`
- [ ] **Step 2: Run** `cargo test --release -p sh4-jit -- drain_for` — expect a compile error (`drain_for` not found).
- [ ] **Step 3: Implement `drain_for`** in `crates/jit/src/lib.rs` with a doc comment in the style of `wait_installs`.
- [ ] **Step 4: Run** `cargo test --release -p sh4-jit -- drain_for wait_installs` — expect all pass.
- [ ] **Step 5: Commit** `git commit -am "Let the JIT drain finished compiles for a bounded time"`

### Task 2: The Compiling status and its screen

**Files:**
- Modify: `crates/engine/src/engine.rs` (`enum Status`, ~line 208)
- Modify: `crates/plugin/src/skin/mod.rs` (`state_of` ~line 82, `Loading` ~line 150, `loading_of` ~line 166, `Loading::bar`/`line` ~line 195, tests ~line 295)
- Modify: `crates/plugin/src/editor.rs` (`status_pill` ~line 433, its test ~line 1972)

**Interfaces:**
- Produces: `Status::Compiling { percent: f32 }` (doc: "Compiling the warm-up blocks the code cache did not hold; `percent` of them done. Only on a full compile."), placed after `LoadingSnapshot`. `skin::Loading::Compiling(f32)`.

- [ ] **Step 1: Write the failing tests.** In `skin/mod.rs` tests, using the existing `snap` helper:
  ```rust
  let compiling = snap(Some(Status::Compiling { percent: 63.4 }), Some("a.zip"), None);
  assert_eq!(loading_of(&compiling, false), Some(Loading::Compiling(63.4)));
  assert_eq!(loading_of(&compiling, true), Some(Loading::Compiling(63.4)));
  assert_eq!(state_of(&compiling), (Led::Busy, "COMPILING\u{2026}"));
  assert_eq!(Loading::Compiling(63.4).line(), "Compiling for this computer\u{2026} 63%");
  assert_eq!(Loading::Compiling(63.4).bar(), Bar::Fraction(0.634));
  assert_eq!(loading_of(&snap(Some(Status::Compiling { percent: 140.0 }), Some("a.zip"), None), false), Some(Loading::Compiling(100.0)));
  assert_eq!(loading_of(&snap(Some(Status::Compiling { percent: -3.0 }), Some("a.zip"), None), false), Some(Loading::Compiling(0.0)));
  ```
  In `editor.rs`, next to the `Booting 42%` assertion: a snapshot with `Status::Compiling { percent: 63.4 }` gives `status_pill(..).0 == "Compiling 63%"`.
- [ ] **Step 2: Run** `cd crates/plugin && cargo test --lib skin:: status_pill` — expect compile errors (no `Compiling` variant).
- [ ] **Step 3: Implement** the variant and the four match arms (`loading_of` clamps to 0–100 like `Booting`; `bar` is `Fraction(percent / 100.0)`; `state_of` is `Led::Busy`; `status_pill` is `DOT_BUSY`). Fix any other non-exhaustive `Status` match the compiler reports in either crate the same way as `Booting`.
- [ ] **Step 4: Run** `cargo test -p vxt-engine --lib` at the repo root and `cd crates/plugin && cargo test --lib` — expect all pass.
- [ ] **Step 5: Commit** `git commit -am "Show a Compiling status on the loading screen, the status strip and SETUP"`

### Task 3: Wait for a full compile at start

**Files:**
- Modify: `crates/engine/src/warm.rs` (`warm_up` ~line 218, tests at the end)
- Modify: `CHANGELOG.md` (`## Unreleased` → `### New`)

**Interfaces:**
- Consumes: `Jit::drain_for` (Task 1), `Jit::pending_jobs`, `Jit::warm_installs_in_flight`, `Jit::has_code_cache`; `Status::Compiling { percent }` (Task 2); `Shared::set_status`.
- Produces (crate-private, in `warm.rs`):
  - `const COMPILE_STALL_START: Duration = Duration::from_secs(5);`
  - `fn is_full_compile(compiles: usize, entries: usize) -> bool` — `entries > 0 && compiles * 2 >= entries`.
  - `struct CompileWait { total: usize, progress: Instant, left: usize }` with `fn new(total: usize, now: Instant) -> Self` and `fn step(&mut self, left: usize, now: Instant) -> Option<f32>`: `None` when `left == 0` or no job finished (fewer `left` than the last step) for `COMPILE_STALL_START`; otherwise `Some(percent)` with percent `= 100 * (total - min(left, total)) / total` (0 when `total == 0`).

- [ ] **Step 1: Write the failing tests** in `warm.rs` tests:
  ```rust
  #[test]
  fn full_compile_needs_half_the_warm_list() {
      assert!(is_full_compile(11_000, 22_000));
      assert!(!is_full_compile(10_999, 22_000));
      assert!(!is_full_compile(300, 22_000));
      assert!(!is_full_compile(0, 0));
  }
  #[test]
  fn compile_wait_reports_progress_until_done() {
      let t0 = Instant::now();
      let mut w = CompileWait::new(200, t0);
      assert_eq!(w.step(150, t0 + Duration::from_secs(1)), Some(25.0));
      assert_eq!(w.step(250, t0 + Duration::from_secs(2)), Some(0.0));
      assert_eq!(w.step(0, t0 + Duration::from_secs(3)), None);
  }
  #[test]
  fn compile_wait_gives_up_after_a_stall() {
      let t0 = Instant::now();
      let mut w = CompileWait::new(100, t0);
      assert_eq!(w.step(80, t0 + Duration::from_secs(1)), Some(20.0));
      assert_eq!(w.step(80, t0 + Duration::from_millis(5_900)), Some(20.0));
      assert_eq!(w.step(80, t0 + Duration::from_secs(6)), None);
  }
  ```
- [ ] **Step 2: Run** `cargo test -p vxt-engine --lib warm::` — expect compile errors.
- [ ] **Step 3: Implement** the three items, then the wait in `warm_up`, inside the existing `if let Some(jit) = … .filter(|jit| jit.has_code_cache())` block, right after `wait_installs`:
  - `compiles = jit.pending_jobs().saturating_sub(jit.warm_installs_in_flight())`; if `is_full_compile(compiles, keys.len())`: `shared.set_status(Status::Compiling { percent: 0.0 })`, `let mut wait = CompileWait::new(jit.pending_jobs(), Instant::now())`, then loop: break if `stop` is set; `let left = jit.drain_for(board, Duration::from_millis(50))`; `match wait.step(left, Instant::now())` — `Some(p)` sets `Status::Compiling { percent: p }`, `None` breaks.
  - Extend the existing `VXT_WARM_LOG` line (already behind the cfg gate) with whether it waited and for how long; add no other output.
  - Update the `warm_up` doc comment: it also waits for a full compile (link `is_full_compile`, `COMPILE_STALL_START`).
- [ ] **Step 4: Add to `CHANGELOG.md`** under `## Unreleased` → `### New`, as one sentence: `The first start after an install or update shows Compiling and stays silent until the compiled code is ready.`
- [ ] **Step 5: Run** `cargo test -p vxt-engine --lib` and `cargo clippy -p vxt-engine --all-targets -- -D warnings` at the repo root — expect pass and no warnings.
- [ ] **Step 6: Commit** `git commit -am "Hold a start that compiles most of the warm list silent on a Compiling screen"`
