# JIT code cache: save compiled SH-4 blocks next to the boot snapshot

Status: design, for approval. Branch `jit-code-cache` (not on main).

## Why

Every time the plugin starts it compiles the same ~40,000 SH-4 blocks again. Until each one is
compiled it runs interpreted, which is too slow to keep up: today's build drops 45,000–100,000
frames (1–2 s of audio) in the first seconds of a new sound and grows its buffer to ride it out,
so note timing drifts (29–109 ms at the LOWEST setting). The low-latency direction (one fixed,
small queue, no BUFFER setting) can only work if nothing compiles while playing. The spike shows
the shape: waiting for the warm-up compiles before reporting ready gives a fixed 7–13 ms from key
to sound and no warm-up gaps, but the wait is 6–8 s per start.

The user's goal: "so plugin is snappy afterwards" — after the first start, starting is quick and
nothing that ran before is compiled again.

## Goals

- On every start after the first, the warm-list blocks compiled in earlier sessions are installed
  from disk instead of compiled, and the engine reports ready only once those installs are done
  (bounded wait, see "Rulings" below). Waiting for *compiles* stays with the low-latency work.
- Blocks compiled during play are added to the cache, so a sound used once never compiles again.
- Exactness: an installed block is the same machine code a fresh compile would produce from the
  same guest bytes, and is only installed when the guest bytes match. Audio output with and
  without the cache is byte-identical (the project's rule: every speed-up must stay exact).
- Works for today's buffered engine as well as the low-latency mode; it lands on main on its own.

## Non-goals

- The ESP DSP JIT (`crates/esp-jit`). It compiles 0–4 programs every two seconds during play and
  none in bulk at start (perf.log `dsp_compiles`); not worth a format yet.
- Multi-unit regions (`Region::form`). They are off in production (`REGION_HOT = 0`); entries
  are single blocks (`Region::single`), the live shape.
- Sharing a cache between machines or shipping one. It is per user, per computer.
- The first start after installing, after an update, or on a new OS package still compiles
  everything (the warm-wait covers that start).

## Anti-goals

- Any chance of running code that does not match the guest bytes it is installed for.
- Any effect on playback from writing the cache (rule: state saves never touch playback; the same
  holds for this file).
- Roland data in the repository or in test fixtures. The cache holds compiled host code plus the
  guest opcodes each block was compiled from; it lives only in the user's cache folder, like the
  snapshot.

## Measurements (spike branch `spike/in-callback`, commit dbacb14)

Probe over the real warm-up set (17,707 scripted + 22,226 learned entry points = 39,933 blocks,
live single-block shape), one thread, optimised build with debug assertions off:

| Per block | Total | p50 | p99 | max |
|---|---|---|---|---|
| discover from live memory | 33 ms | 0.7 µs | 2.5 µs | 32 µs |
| hash the guest opcodes | 1.5 ms | 0.0 µs | 0.2 µs | 1.8 µs |
| **compile (Cranelift)** | **28,831 ms** | 422 µs | 3,679 µs | 27,749 µs |
| install saved bytes (`define_function_bytes`) | 20 ms | 0.2 µs | 2.5 µs | 43 µs |
| new module per 256 blocks | 1.6 ms | | | |
| finalize (make executable), per 256 blocks | 17 ms | | | |
| **load path in total** | **73 ms** | | | |

- 85.7 MB of machine code (about 2.1 KB per block), 194,110 relocations, all to one symbol (the
  step helper `jit_step`).
- Compiling the same block twice gave identical bytes and relocations for all 39,933 blocks.
- Not measured yet: reading the file (85–100 MB), and the engine's own path end to end.

So loading is about 400 times cheaper than compiling; the start-up wait should drop from 6–8 s
to well under a second plus the file read.

## Approaches considered

1. **Save the machine code and its relocations (chosen).** Cranelift already compiles to bytes
   plus relocation records and installs them with `Module::define_function_bytes`; cranelift-jit's
   own `define_function` is exactly that. Saving them and installing later skips all of Cranelift.
   Measured above.
2. **Keep only the entry list and compile faster** (more threads at start, cheaper optimisation
   level). Still 29 s of CPU per start spread over threads, and still compiles during play for
   anything not on the list. Rejected: does not meet "snappy afterwards".
3. **Save Cranelift IR and recompile from it.** The cost is in Cranelift's backend, not in building
   the IR. Rejected.
4. **Skip the per-block check for pages untouched since the snapshot.** Not needed: the check costs
   35 ms for the whole set. Kept as a fallback only if the end-to-end load turns out slow.

## Design

### Where the work happens (fits the existing async JIT)

Today (docs/jit.md, "Asynchronous compilation"): the emulation thread discovers a block, marks its
pages as code pages and sends a `Region` to the compile worker, which owns the only Cranelift
module; the worker compiles (`worker::build`) and returns the function address; the emulation
thread installs it only if `steps_match` still holds.

With the cache:

- **Compile** stays where it is, but `worker::build` compiles to bytes + relocations
  (`ctx.compile` → `compiled_code()`), defines them with `define_function_bytes` (the same thing
  cranelift-jit does internally), and also hands `(region, bytes, alignment, relocations)` to the
  cache writer. Machine code installed is identical to today's.
- **Load**: a new job kind for the worker, `Install { region, bytes, alignment, relocations }`, is
  defined with `define_function_bytes` + finalize instead of compiled. It returns through the same
  `Done` path, so install, `steps_match`, invalidation, cancellation by id and module flush all
  work unchanged.
- **At start**, `warm::warm_up` reads the cache file once. For each entry it runs `discover` on the
  live machine for `(pc, key)`, compares the discovered steps with the entry's saved steps
  (exact opcodes and delay slots, the same comparison as `steps_match`), and on a match queues an
  `Install` job; on a mismatch or no entry it queues a compile as today. The scripted and learned
  lists still decide which blocks are warmed; the cache only changes how each is produced.
- **During play**, a block requested by the live JIT is looked up in the in-memory index of the
  cache first (`(pc, key)` → file offset); a match is installed, otherwise compiled.

### What an entry holds

`pc: u32`, `key: u8`, the block's guest steps exactly as `steps_match` compares them (opcode and
delay-slot halfwords; dozens of bytes), code alignment, code bytes, relocations (offset, kind,
target, addend), and a checksum over the entry. The steps are stored, not just hashed, so a match
is exact (no hash collision can install wrong code).

Relocations are accepted only if every target is the step helper symbol and every kind is one the
host's Cranelift emits for it; anything else rejects the entry. That is the whole patch surface:
release code has no other absolute address (the profile-counter address at `codegen.rs:543`
exists only in profiling builds, which do not use the cache).

### The file

- One file per cache key in the existing cache folder, next to the snapshot:
  `<package-hash>-v<snapshot-version>[-<card-mode>]-jit-<format>-<code-key>.code`.
- **Code key**: a hash over everything that changes the machine code for the same guest bytes:
  this crate's code-format version constant (bumped by hand when codegen changes), the emulator
  version, the Cranelift version, the target triple and the ISA's enabled CPU features, and the
  codegen options that reach the code (optimisation level, chain-hot threshold, block-timing mode).
  Profiling builds never read or write the cache.
- **Append-only**: a header (magic, format, code key), then entries one after another. New blocks
  are appended; a torn last entry (crash mid-write) fails its checksum and is ignored.
- **Compaction**: on start, if the file holds more than 1.5 times the entries it has unique
  `(pc, key, steps)`, or exceeds the size cap, it is rewritten to a temporary file and renamed,
  in the background, after the engine is ready.
- **Size cap**: 256 MB (the measured warm set is 86 MB). Past the cap, appends stop; compaction
  keeps the entries of the scripted and learned lists first.

### Writing

A dedicated low-priority thread (the same class the state-delta threads use, `qos::UTILITY`)
receives compiled blocks over a bounded channel and appends them in batches. If the channel is
full the block is simply not cached this time. Nothing in the audio path or the emulation thread
waits on disk. The cache is opened for appending by one engine at a time (a lock file next to it);
a second instance in the same DAW reads it but does not write.

### Failure handling

Any problem reading the file (missing, wrong magic, wrong code key, bad checksum, read error)
means: ignore the cache, or the bad entry, and compile as today. A write error stops writing for
the session. Nothing is shown to the user; perf.log gets one line with installed / compiled /
rejected counts.

## Tests

- Unit (no Roland data): an entry round-trips; a corrupt byte, a wrong code key and a torn tail are
  rejected; relocations to any other target are rejected; steps that differ by one halfword do not
  match.
- JIT (synthetic guest code, as the existing JIT tests): a block installed from saved bytes runs
  with the same results as the compiled one; saved bytes equal a fresh compile's bytes.
- Real OS (opt-in via `VSYNTH_XT_ZIP`, not in CI): two engine starts on a fresh cache folder; the
  second installs at least 95% of the warm list from the cache, reports ready faster, and renders
  the same audio, byte for byte, as a run with the cache off, for a scripted session.

## Rulings (after the builder check; calls made by the designer, open to the user's correction)

1. **Ready waits for installs, not compiles.** `warm_up` queues `Install` jobs for every warm-list
   entry whose saved steps match, plus compiles for the rest, as today. The worker reports when the
   install jobs it was given are done; the engine reports ready once they are, or after 2 s,
   whichever is first (the stop flag still ends the wait). Compiles queued at start do not hold
   ready: that stays the low-latency project's warm-wait. On a first start (no file) there are no
   installs, so ready is as today. The real-OS test measures "ready faster" on that basis.
2. **Eager set = the warm lists; everything else is lazy.** Only scripted + learned entries are
   installed at start (about 40k blocks today, below `MAX_LIVE` = 65,536). Any other block found in
   the file's index is installed on its first lookup instead of compiled. The learned list stays:
   it still decides the eager set.
3. **The file is memory-mapped read-only, and only the compile worker reads entry bytes.** The
   emulation thread keeps the in-memory index `(pc, key) → (offset, saved steps)`; it compares
   steps (no disk access) and sends an `Install { offset, len }` job; the worker copies the bytes
   from the map. Page faults land on the worker, never on the emulation or audio thread. Several
   instances map the same file and share its pages. `memmap2` (already in the dependency tree,
   0.9.12) becomes a direct dependency of `crates/jit`. Compaction writes a new file and renames
   it, so a mapped old file stays valid until the next start.
4. **A cache hit ignores tiering.** The index check comes before the `hot_after` check in
   `Jit::lookup`: an installable block is installed on first use (production `hot_after` is 1
   anyway).
5. **Block-timing mode.** The engine sets the mode once for play (`worker.rs` sets it false only
   while booting); the file is for the play mode's setting, which is part of the code key. Compiles
   made under the other mode are not written. After a module flush (cache full), blocks come back
   through the index lazily. `Install` jobs are cancelled by id like compiles.
6. **Only the live engine's async compiles write.** The hook is in the async worker's build path.
   The scripted session's fork, the synchronous `--jit-sync` path, tools and tests do not write.
7. **Hosts.** macOS arm64, Windows x86_64 and Linux x86_64 all ship. The relocation allow-list is
   per target (the kinds Cranelift 0.138 emits for a call to `jit_step` there); unit tests cover the
   host they run on and CI runs them on all three.
8. **Relocation targets are stored by name.** A saved relocation names the symbol (`jit_step`); on
   install it is mapped to the fresh module's import id. Installed functions get unique names per
   module, as compiles do today.
9. **Disk use.** Each file is capped at 256 MB; there is one per OS package and card mode (V-Synth,
   VC-1, VC-2), so at most 768 MB next to snapshots of 60–90 MB each.

## Left to the builder

- The exact serialisation (fixed-width little-endian records are enough; no new dependency needed).
- How the in-memory index is built (a `HashMap<(u32, u8), Vec<offset>>` read at start is fine).
- Batch sizes for installs and appends.
- Whether `Install` jobs are batched to one finalize per batch (the probe finalised per 256).
