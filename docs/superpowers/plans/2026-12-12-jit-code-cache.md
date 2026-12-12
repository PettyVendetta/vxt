# JIT Code Cache Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Save the machine code of compiled SH-4 blocks in a file next to the boot snapshot and install it on later starts instead of compiling, so warm-up takes well under a second after the first start.

**Architecture:** The compile path is split into "generate bytes + relocations" and "define them" (`define_function_bytes`), so the same bytes can be saved and later defined without Cranelift's backend. A memory-mapped, append-only file (`crates/jit/src/code_cache.rs`) holds one entry per block with its guest steps; the JIT installs an entry only when the steps it discovers now equal the saved ones, through a new job kind on the existing compile threads. The engine opens the file per package and card mode and waits (at most 2 s) for the warm list's installs before reporting ready.

**Tech Stack:** Rust 2024 (MSRV 1.97), Cranelift 0.138 (`cranelift-jit`, `cranelift-module`), `memmap2` 0.9, std `File::try_lock`.

**Spec:** `docs/superpowers/specs/2026-12-12-jit-code-cache-design.md` (read its "Rulings" section; they bind this plan).

## Global Constraints

- Exactness: a saved block is installed only when the steps discovered from live memory now equal the saved steps exactly (pc, opcode, delayed flag, slot of every step), and `steps_match` still runs at install. Audio with and without the cache must be identical.
- Machine code installed from a compile must be byte-identical to what the same compile produced before this change (the existing `sh4-jit` differential tests stay green unchanged).
- Profiling builds (`profile == true`) never read or write the cache.
- Only the live engine's asynchronous compiles write. The scripted-session fork, the synchronous `--jit-sync` path, tools and tests that do not attach a cache never write.
- Nothing on the audio thread or the emulation thread touches the disk: the emulation thread only reads the in-memory index; entry bytes are read from the map on compile threads; appends happen on one writer thread fed by a bounded channel, and a full channel drops the record.
- The writer thread uses the existing `background_qos()` of `crates/jit/src/worker.rs`. No other thread scheduling changes anywhere.
- Size cap: 256 MB per file (`MAX_FILE_BYTES = 256 << 20`); past it, appends stop.
- File name: `<hash>[-vc1|-vc2]-v<SNAPSHOT_VERSION>-jit-c<CODE_FORMAT>-<code key as 16 hex digits>.code` in the engine's cache dir; lock file is the same name plus `.lock`.
- New dependency allowed: `memmap2 = "0.9"` in `crates/jit/Cargo.toml` only (already 0.9.12 in `Cargo.lock`). No other new crates.
- No Roland data (OS, snapshots, keys files, cache files, traces) in the repository or test fixtures. Real-OS tests read `VSYNTH_XT_ZIP` / `VSYNTH_XT_CACHE` at run time and print a skip note without them (pattern of `crates/engine/tests/clock.rs`).
- Every failure reading or writing the cache degrades to "compile as today", silently; nothing is shown to the user.
- Commits on branch `jit-code-cache`, plain one-line messages, no AI attribution of any kind, no push.
- Checks before each commit: `cargo fmt --check`, `cargo clippy -p <crate> --all-targets -- -D warnings` for every crate touched (workspace lints are pedantic).

## Review Focus

1. Two plugin instances on the same OS package in one DAW project: the second opens the file read-only (lock held by the first), installs from it, never writes, and both play. Pinned by Task 2 `a_second_open_is_read_only`.
2. The plugin is removed or the DAW quits while records are queued: the engine stops without hanging and the file stays readable; a half-written last entry is cut on the next writable open. Pinned by Task 2 `dropping_finishes_queued_appends` and `a_torn_tail_is_cut_before_appending`.
3. A restored project whose RAM code differs from the saved blocks (another OS state, user samples, a patched OS): those blocks compile and are never installed. Pinned by Task 3 `changed_guest_code_compiles_instead`.
4. An unwritable cache folder (permissions, full disk, Windows refusing to truncate a file another process maps): the plugin runs and installs what it can read, and writing is switched off for the session. Pinned by Task 2 `an_unwritable_folder_gives_a_read_only_cache`.
5. A build with changed code generation opens a cache written by an older build: the code key differs, the old file is ignored and removed. Pinned by Task 2 `the_code_key_changes_with_block_timing` and Task 4 `stale_code_files_are_removed`.

---

### Task 1: Compile to bytes, define from bytes

**Files:**
- Modify: `crates/jit/src/codegen.rs` (`compile_region`, around line 183)
- Modify: `crates/jit/src/worker.rs` (`build`, line ~39)
- Create: `crates/jit/src/saved.rs`
- Modify: `crates/jit/src/lib.rs` (add `mod saved;`, `pub use` of the public types)
- Test: `crates/jit/src/saved.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces (codegen.rs):
  - `pub struct BlockCode { pub func: FuncId, pub counters: Box<[Cell<u64>]>, pub kinds: Vec<u8>, pub bytes: Vec<u8>, pub alignment: u64, pub relocs: Vec<ModuleReloc> }`
  - `pub fn compile_region_code(module: &mut JITModule, helper: FuncId, name: &str, region: &Region, hot: Option<u64>, profile: bool, block_timing: bool) -> Result<BlockCode, String>`: declares `name` (Local, `block_signature`), runs both emissions and their check exactly as `compile_region` does today, then `ctx.compile` and takes bytes, alignment (`buffer.min_alignment`) and relocations (`ModuleReloc::from_mach_reloc`). Does not define. (The spike's version is at `spike/in-callback` commit `dbacb14`, `crates/jit/src/codegen.rs`; reuse it.)
  - `compile_region` keeps its signature and `Compiled` result; it becomes `compile_region_code` followed by `module.define_function_bytes(code.func, code.alignment, &code.bytes, &code.relocs)`.
- Produces (saved.rs):
  - `#[repr(u8)] pub enum RelocKind { Abs8 = 1 }` with `pub fn from_cranelift(r: Reloc) -> Option<Self>`, `pub fn to_cranelift(self) -> Reloc`, `pub fn from_u8(b: u8) -> Option<Self>`. The allow-list is exactly the kinds a call to `jit_step` produces on the host; if a test on this host finds another kind, add it here and say so in the report.
  - `pub struct SavedReloc { pub offset: u32, pub kind: RelocKind, pub addend: i64 }`
  - `pub struct SavedCode { pub alignment: u64, pub bytes: Vec<u8>, pub relocs: Vec<SavedReloc> }`
  - `pub fn to_saved(code: &BlockCode, helper: FuncId) -> Option<SavedCode>`: `None` when any relocation targets anything but `helper`, or its kind is not in `RelocKind`.
  - `pub(crate) fn define_saved(module: &mut JITModule, helper: FuncId, name: &str, code: &SavedCode) -> Result<FuncId, String>`: declares `name` like a compile does, rebuilds each `ModuleReloc` with the target `helper` resolves to in *this* module, calls `define_function_bytes`. Does not finalize.
- Produces (worker.rs): `build` gains `keep: bool` and returns `Result<(Built, Option<SavedCode>), String>`; the `SavedCode` is `to_saved(..)` of the compiled code when `keep` is true (Task 3 uses it).

- [ ] **Step 1: Write the failing tests** in `saved.rs`, using the programs of `alu_loop_matches_interpreter` and `delayed_branch_and_subroutine_match_interpreter` (`crates/jit/src/tests.rs`), turned into a `Region` with `Region::single(pc, key, discover(..))` over a `TestBus`:

```rust
#[test]
fn compiling_twice_gives_the_same_code() {
    // Two fresh modules (codegen::new_module), same region, block_timing true, profile false.
    assert_eq!(a.bytes, b.bytes);
    assert_eq!(a.alignment, b.alignment);
    assert_eq!(relocs_as_tuples(&a), relocs_as_tuples(&b)); // (offset, kind, addend)
}

#[test]
fn saved_relocations_all_target_the_helper() {
    let saved = to_saved(&code, helper).expect("every relocation is a helper call");
    assert_eq!(saved.relocs.len(), code.relocs.len());
    assert!(!saved.relocs.is_empty());
}

#[test]
fn relocations_to_other_targets_are_not_saved() {
    // Same code, one relocation's target replaced by another declared function's id.
    assert!(to_saved(&tampered, helper).is_none());
}

#[test]
fn defined_saved_code_equals_the_compiled_function() {
    // Module A: compile_region (defines) + finalize. Module B (fresh): define_saved(to_saved(..)) + finalize.
    // Both patch the same jit_step address, so the finalized bytes are equal.
    assert_eq!(finalized_bytes(&a, fa, len), finalized_bytes(&b, fb, len));
}
```

- [ ] **Step 2: Run them, expect compile errors** (`compile_region_code`, `to_saved`, `define_saved` missing).
Run: `cargo test -p sh4-jit saved::`

- [ ] **Step 3: Implement** `compile_region_code`, the new `compile_region`, `saved.rs`, and `build(.., keep)` (callers pass `false` for now).

- [ ] **Step 4: Run the new tests and the whole crate.**
Run: `cargo test -p sh4-jit` and `cargo test --release -p sh4-jit`
Expected: all pass, including every existing differential test (the compile path now goes through `define_function_bytes`).

- [ ] **Step 5: Commit**
`git commit -m "Compile JIT blocks to bytes and define them from bytes"`

---

### Task 2: The code cache file

**Files:**
- Create: `crates/jit/src/code_cache.rs`
- Create: `crates/jit/build.rs`
- Modify: `crates/jit/Cargo.toml` (`memmap2 = "0.9"`), `crates/jit/src/lib.rs` (`pub mod code_cache;`)
- Test: `crates/jit/src/code_cache.rs` (`#[cfg(test)] mod tests`, temp dirs under `std::env::temp_dir()` with unique names)

**Interfaces:**
- Consumes: `SavedCode`, `SavedReloc`, `RelocKind` (Task 1); `StepInfo` (`discover.rs`), `Key` (`lib.rs`).
- Produces:
  - `pub const CODE_FORMAT: u32 = 1;` `pub const MAX_FILE_BYTES: u64 = 256 << 20;` `pub const CRANELIFT_VERSION: &str = "0.138.0";`
  - `#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub struct CodeKey(pub u64);` and `pub fn code_key(block_timing: bool) -> Result<CodeKey, String>`: FNV-1a 64 over, in order: `CODE_FORMAT`, `env!("SH4_JIT_SOURCE_HASH")`, `CRANELIFT_VERSION`, the ISA's triple and its flags as text (from `codegen::new_module()`'s `module.isa()`), `"opt_level=speed"`, `block_timing`.
  - `build.rs`: FNV-1a 64 over the contents of every `.rs` file under `crates/jit/src` and `crates/sh4/src` (sorted by relative path, path bytes included), emitted as `cargo:rustc-env=SH4_JIT_SOURCE_HASH=<16 hex>`, with `cargo:rerun-if-changed` on both directories. (This replaces the spec's "emulator version" in the key: every crate version here is 0.1.0, and the source hash changes whenever code generation can.)
  - `pub struct Record { pub pc: u32, pub key: Key, pub steps: Vec<StepInfo>, pub code: SavedCode }`
  - `pub struct CodeCache` with:
    - `pub fn open(path: &Path, key: CodeKey, block_timing: bool) -> CodeCache` — never fails: any error gives an empty, read-only cache.
    - `pub fn block_timing(&self) -> bool`, `pub fn len(&self) -> usize`, `pub fn is_empty(&self) -> bool`, `pub fn is_writable(&self) -> bool`
    - `pub fn contains(&self, pc: u32, key: Key) -> bool`
    - `pub fn find(&self, pc: u32, key: Key, steps: &[StepInfo]) -> Option<SavedEntry>`
    - `pub(crate) fn sink(&self) -> Option<SyncSender<Record>>` (None when read-only)
    - `Drop`: closes the channel and joins the writer, which appends what is queued first.
  - `#[derive(Clone)] pub struct SavedEntry { map: Arc<Mmap>, offset: usize }` with `pub fn code(&self) -> Option<SavedCode>` (parses the entry's code part; `None` if malformed).

**Decisions (from the spec, made concrete):**
- Layout, little-endian. Header (32 bytes): `b"VXTJITC1"`, `CODE_FORMAT: u32`, `0u32`, `key: u64`, `0u64`. Entry: `len: u32` (bytes after this field), body = `pc: u32, key: u8, 0u8, n_steps: u16, n_steps × (pc: u32, raw: u16, slot: u16, delayed: u8), alignment: u32, code_len: u32, code bytes, n_relocs: u32, n_relocs × (offset: u32, kind: u8, addend: i64)`, then `checksum: u64` = FNV-1a 64 of the body.
- Open: map the file read-only (`memmap2::Mmap`), check the header, then scan entries from the start; scanning stops at the first entry that is short, out of bounds or fails its checksum (a torn or corrupt tail). Index: `HashMap<(u32, Key), Vec<(usize /*offset*/, Box<[StepInfo]>)>>`, later entries first in each vector.
- Writing: try `File::try_lock` (std, exclusive) on `<path>.lock`, kept open for the cache's life. Without the lock the cache is read-only. With it: if the header is wrong (or the file is missing), recreate the file with a fresh header; if the scan stopped before the end, drop the map, `set_len` to the last good entry, map again. Any error there switches writing off for the session (on Windows `set_len` fails while another process maps the file; that is expected).
- One writer thread (`sh4-jit-cache-writer`, `background_qos()`), fed by `sync_channel::<Record>(1024)`; it appends in batches with one `write_all` per batch and stops appending (drops records) once the file would exceed `MAX_FILE_BYTES`. A write error stops writing for the session. No fsync.

- [ ] **Step 1: Write the failing tests:**

```rust
#[test] fn records_round_trip()                       // append 3 via sink, drop, reopen: len()==3, find() returns each, code() equals what was sent
#[test] fn steps_differing_by_one_halfword_do_not_match() // contains()==true, find(.., changed steps)==None
#[test] fn scanning_stops_at_a_corrupt_entry()        // flip one code byte of entry 2 of 3 on disk: reopen, len()==1
#[test] fn a_torn_tail_is_cut_before_appending()      // truncate the file mid-entry 3, reopen writable, append 1: next reopen len()==3
#[test] fn a_different_code_key_ignores_the_file()    // reopen with CodeKey(other): len()==0
#[test] fn a_second_open_is_read_only()               // first open holds the lock: second.is_writable()==false, second.len()==first's entries
#[test] fn appends_stop_at_the_cap()                  // a test-only cap (constructor `open_with_cap`, cfg(test)) of 2 entries' size: 5 sent, 2 kept
#[test] fn an_unwritable_folder_gives_a_read_only_cache() // path in a missing folder: is_writable()==false, len()==0, no panic
#[test] fn dropping_finishes_queued_appends()         // send 200 records, drop at once: reopen len()==200
#[test] fn the_code_key_changes_with_block_timing()   // code_key(true) != code_key(false); both Ok on this host
#[test] fn cranelift_version_matches_the_lock_file()  // read ../../Cargo.lock: cranelift-codegen's version == CRANELIFT_VERSION
```

- [ ] **Step 2: Run them, expect compile errors.**
Run: `cargo test -p sh4-jit code_cache::`

- [ ] **Step 3: Implement** `build.rs`, `code_cache.rs` and the `Cargo.toml` line.

- [ ] **Step 4: Run.** `cargo test -p sh4-jit code_cache::` — all pass; then `cargo test -p sh4-jit`.

- [ ] **Step 5: Commit** `git commit -m "Add the JIT code cache file: memory-mapped, append-only, locked for one writer"`

---

### Task 3: The JIT installs from the cache and feeds it

**Files:**
- Modify: `crates/jit/src/lib.rs` (`Jit`, `Stats` line 132, `lookup` line 536, `request_async` line 602, `accept` line 656, new methods)
- Modify: `crates/jit/src/worker.rs` (`Job`, `Done`, `serve`, `Worker::recv_timeout`)
- Test: `crates/jit/src/tests.rs`

**Interfaces:**
- Consumes: `CodeCache`, `SavedEntry`, `Record`, `CodeKey` (Task 2); `build(.., keep)`, `define_saved` (Task 1).
- Produces:
  - `pub fn attach_code_cache(&mut self, cache: CodeCache)` on `Jit`. The cache is used only while `!self.profile && cache.block_timing() == self.block_timing` and the worker is running.
  - `pub fn wait_installs<B: Bus>(&mut self, bus: &mut B, timeout: Duration, stop: &AtomicBool) -> bool`: handles finished jobs as `wait_pending` does until no cache-install job is in flight (true), or the timeout passes or `stop` is set (false).
  - `pub fn warm_installs_in_flight(&self) -> usize` (tests and the engine's log).
  - `Stats` gains `pub cache_installs: u64` (installed from the cache), `pub cache_rejects: u64` (an entry existed for `(pc, key)` but its steps differed, or its bytes were malformed), `pub cache_saved: u64` (records handed to the writer), `pub cache_dropped: u64` (writer channel full).
  - `worker::Job` becomes `{ id: u64, region: Region, source: Source }` with `pub(crate) enum Source { Compile { profile: bool, block_timing: bool, save: Option<SyncSender<Record>> }, Saved(SavedEntry) }`; `Done` gains `from_cache: bool`, `saved: bool`, `dropped: bool`. `Worker::recv_timeout(&self, d: Duration) -> Option<Done>`.

**Decisions:**
- `request_async` order: pending/covered check → failed check → if the cache `contains(pc, key)`, skip `tier_up` (spec ruling 4) else `tier_up` as today → discover → if `find(pc, key, &steps)` is `Some(entry)`, submit `Source::Saved(entry)`; else (counting `cache_rejects` when `contains` was true) submit `Source::Compile` with `save` = the cache's sink when the cache is usable. Everything else in `request_async` (pages, covered, pending, `MAX_LIVE` flush) is unchanged.
- `serve`: `Source::Saved` → `define_saved` + `finalize_definitions` + `get_finalized_function`, `Built` with empty counters and kinds; a malformed entry gives `Err`, which `accept` already turns into a failed block (it stays interpreted for the session) and counts as a `cache_rejects`. `Source::Compile` with `save: Some(tx)` → `build(.., keep: true)`, and on `Some(code)` build a `Record` from the region's unit 0 and `try_send` it, reporting `saved` / `dropped` on the `Done` (the worker cannot touch `Stats`).
- `accept` installs exactly as today (same id check, same `steps_match`); `from_cache`, `saved` and `dropped` only pick the counters.

- [ ] **Step 1: Write the failing tests** in `tests.rs`, reusing `start_state`, `run_jit_async`, `run_interpreter` and the `alu_loop` / `delayed_branch_and_subroutine` programs; each uses a fresh temp cache file:

```rust
#[test]
fn cached_code_matches_the_interpreter() {
    // Run 1: async Jit + attach_code_cache(open(path, key, block_timing)), run_jit_async N steps, drop the Jit.
    // Run 2: new async Jit + the same file, same program from the same start state.
    assert_eq!(cpu_after_run2, cpu_after_interpreter);   // registers, pc, sr, memory
    assert!(jit2.stats.cache_installs > 0);
    assert_eq!(jit2.stats.async_installs, jit2.stats.cache_installs); // nothing compiled again
}

#[test]
fn changed_guest_code_compiles_instead() {
    // Run 2 changes one opcode of the loop body (same pc layout) before starting.
    assert_eq!(cpu_after_run2, cpu_after_interpreter_on_changed_program);
    assert!(jit2.stats.cache_rejects > 0);
}

#[test]
fn a_cache_hit_ignores_tiering() {
    // Run 2 with set_hot_after(50): every block run 1 cached is requested on its first lookup.
    assert_eq!(jit2.stats.cache_installs, jit1.stats.cache_saved);
}

#[test]
fn profiling_never_uses_the_cache() {
    // Run 2 with profiling on: cache_installs == 0, cache_saved == 0, the file length is unchanged.
}

#[test]
fn wait_installs_returns_when_saved_blocks_are_in() {
    // Run 2: lookups of run 1's block keys (as warm::precompile does), then
    // wait_installs(.., Duration::from_secs(2), &AtomicBool::new(false)) == true and warm_installs_in_flight() == 0.
}
```

- [ ] **Step 2: Run, expect compile errors.** `cargo test -p sh4-jit cache`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** `cargo test -p sh4-jit` and `cargo test --release -p sh4-jit` — all pass.
- [ ] **Step 5: Commit** `git commit -m "Install JIT blocks from the code cache and save new compiles to it"`

---

### Task 4: The engine opens the cache

**Files:**
- Modify: `crates/engine/src/cache.rs` (path helpers next to `snapshot_path_for`, line ~45)
- Modify: `crates/engine/src/worker.rs` (before `crate::warm::warm_up`, line ~154)
- Modify: `crates/engine/src/engine.rs` (`Options`: `pub jit_code_cache: bool`, default `true`)
- Test: `crates/engine/src/cache.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `sh4_jit::code_cache::{CodeCache, CodeKey, code_key, CODE_FORMAT}`, `Jit::attach_code_cache` (Tasks 2–3).
- Produces:
  - `pub fn code_cache_path(cache_dir: &Path, hash: &str, card: CardMode, key: CodeKey) -> PathBuf` → `<hash>[-vc1|-vc2]-v<SNAPSHOT_VERSION>-jit-c<CODE_FORMAT>-<key:016x>.code`.
  - `pub fn remove_stale_code_caches(cache_dir: &Path, hash: &str, card: CardMode, keep: &Path)`: deletes the other `.code` files (and their `.lock`) of the same hash and card; every error ignored.
  - `fn attach_code_cache(m: &mut Machine, config: &Config, hash: &str)` in `worker.rs`: when `options.jit_code_cache` and the machine's JIT is asynchronous, computes the key for the JIT's block-timing mode, opens the cache, calls `remove_stale_code_caches` when the cache `is_writable()`, and attaches it. Called for every card mode, right after `prepare`/`resume` and before `warm_up`.
- The scripted session's fork (`warm::record`, from `warm::entry_points`) must not carry the cache: check how it builds its machine's JIT; if the fork shares or clones the live `Jit`, it must leave the cache out. Add a test that pins it if the fork goes through a function you can call without the OS (otherwise state in the report how it is guaranteed).

- [ ] **Step 1: Write the failing tests:**

```rust
#[test] fn code_cache_path_names_card_and_key()
// VSynth: "abc-v7-jit-c1-00000000000000ff.code"; Vc1: "abc-vc1-v7-jit-c1-…"; Vc2 likewise (build the expectations from machine::SNAPSHOT_VERSION and CODE_FORMAT)
#[test] fn stale_code_files_are_removed()
// temp dir with the kept file, an older key of the same hash/card (+ .lock), another card's file, another hash's file: only the older key's two files go
```

- [ ] **Step 2: Run, expect compile errors.** `cargo test -p vxt-engine --lib cache::`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** `cargo test -p vxt-engine --lib` — all pass.
- [ ] **Step 5: Commit** `git commit -m "Open the JIT code cache next to the boot snapshot"`

---

### Task 5: Ready waits for installs; counters; real-OS check

**Files:**
- Modify: `crates/engine/src/warm.rs` (`warm_up`, line ~210)
- Modify: `crates/engine/src/shared.rs` (line ~76), `crates/engine/src/engine.rs` (stats struct, line ~257 and ~472), `crates/engine/src/worker.rs` (line ~1175)
- Modify: `crates/plugin/src/state.rs` (`engine_line`, line ~1287)
- Create: `crates/engine/tests/jit_code_cache.rs`

**Interfaces:**
- Consumes: `Jit::wait_installs`, `Stats::cache_installs` (Task 3); `code_cache_path` (Task 4).
- Produces: `shared.jit_cached: AtomicU64`, `shared.jit_warm_entries: AtomicU64`; engine stats fields `jit_cached`, `jit_warm_entries`; the perf.log engine line gains ` jit_cached=+{}` right after `total={}`.

**Decisions:** `warm_up` stores the warm list's length in `jit_warm_entries`, and after `precompile` calls `wait_installs(board, Duration::from_secs(2), stop)` when a cache is attached. Compiles are not waited for. `jit_cached` is published beside `jit_compiled` from `jit.stats.cache_installs`.

- [ ] **Step 1: Write the plugin unit test and the real-OS tests:**

```rust
// crates/plugin/src/state.rs tests
#[test] fn engine_line_reports_cached_blocks() // stats with jit_cached 5 → 12: line contains "jit_cached=+7"

// crates/engine/tests/jit_code_cache.rs — skips with a note unless VSYNTH_XT_ZIP and VSYNTH_XT_CACHE are set.
// Copies the boot snapshot and the *-jit-hot64.keys / *-jit-learned.keys files from VSYNTH_XT_CACHE into a fresh temp dir.
#[test] fn second_start_installs_from_the_cache() {
    // Start 1: Engine::start, wait_ready, play 3 s of the engine, stop. The code file exists.
    // Start 2: wait_ready.
    assert!(stats2.jit_cached as f64 >= 0.95 * stats2.jit_warm_entries as f64);
    assert!(ready2_elapsed < ready1_elapsed);
}
#[test] fn cached_code_renders_the_same_audio() {
    // Machine level, as clock.rs `machine()`: A = snapshot + async JIT, no cache; B = snapshot + async JIT + the
    // cache written by a first run in this test. Same note-on/off at the same cycles, 10 s emulated each.
    assert_eq!(samples_a, samples_b);
    assert!(b_jit.stats.cache_installs > 0);
}
```

- [ ] **Step 2: Run the plugin test, expect failure.** `cd crates/plugin && cargo test --lib engine_line_reports_cached_blocks`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** `cargo test -p vxt-engine --lib`; `cd crates/plugin && cargo test --lib`; then the real-OS tests:
`VSYNTH_XT_ZIP=/Users/nikitagriaznov/Downloads/vsynth/xt-download/VSYNTHXTv202.zip VSYNTH_XT_CACHE="/Users/nikitagriaznov/Library/Application Support/VXT Emulator/cache" CARGO_PROFILE_TEST_OPT_LEVEL=3 CARGO_PROFILE_TEST_DEBUG_ASSERTIONS=false nice -n 19 cargo test -p vxt-engine --test jit_code_cache -- --nocapture`
Expected: both pass; the report quotes the ready times of both starts and the cached / warm counts. The user's cache folder is only read.
- [ ] **Step 5: Commit** `git commit -m "Report ready once cached warm-up blocks are installed, and log cached installs"`

---

### Task 6: Compaction

**Files:**
- Modify: `crates/jit/src/code_cache.rs`
- Modify: `crates/engine/src/worker.rs` (after `Status::Ready`)

**Interfaces:**
- Produces: `pub fn needs_compaction(&self) -> bool` (writable, and entries > 1.5 × distinct `(pc, key, steps)` or file size ≥ `MAX_FILE_BYTES`); `pub fn compact_in_background(&self, keep_first: HashSet<(u32, Key)>)`.

**Decisions:** The writer thread does the work (no new thread): it writes `<path>.new` with one copy of each distinct `(pc, key, steps)` (latest wins), the `keep_first` entries before the rest, stopping at `MAX_FILE_BYTES`. `CodeCache::open`, when it holds the lock and before mapping, renames a `<path>.new` with a valid header over `<path>`; if the rename fails (Windows, another process maps the file) it leaves both and tries next time. The engine calls `compact_in_background` with the warm list after reporting ready, only when `needs_compaction()`.

- [ ] **Step 1: Write the failing tests:**

```rust
#[test] fn compaction_keeps_one_copy_of_each_block()          // same record sent 3×, 2 distinct: compact, reopen twice → len()==2
#[test] fn compaction_keeps_warm_entries_first_at_the_cap()   // test cap of 2 entries, 4 distinct, keep_first = {#3, #4}: after the swap find(#3), find(#4) are Some
#[test] fn the_compacted_file_replaces_the_old_one_at_next_open() // .new exists after drop; next writable open removes it and sees the compacted content
```

- [ ] **Step 2: Run, expect compile errors.** `cargo test -p sh4-jit code_cache::`
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** `cargo test -p sh4-jit`; `cargo test -p vxt-engine --lib`.
- [ ] **Step 5: Commit** `git commit -m "Compact the JIT code cache in the background"`
