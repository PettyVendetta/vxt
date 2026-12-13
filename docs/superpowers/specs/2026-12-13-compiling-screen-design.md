# Compiling screen on a full JIT compile

## Intent

On the first start after an install or an emulator update, the code cache holds nothing for this
build, so about 22k warm-up blocks compile in the background after the engine reports Ready. For
4–7 s on a quiet machine, and up to about 50 s on a busy one, notes play late and with dropouts.
Users read this as "the synth makes no sound". The start should instead say that it is compiling,
stay silent, and play cleanly once it is done.

## Goals

- A start that has to compile most of the warm list shows "Compiling" with a percentage and stays
  silent until the compile is done.
- A start where the cache supplies most of the warm list (a partial compile) looks and plays exactly
  as today: no screen, no extra wait.

## Non-goals and anti-goals

- No screen for compiles that happen later while playing.
- No change to the code cache, its key or what the warm list contains.
- Anti-goal: the start must never hang. A compile that stops making progress lets the start go on.
- Anti-goal: release builds log nothing (the rule for all release code).

## Approaches

- **A. Hold the start until the compile is done (chosen).** The worker waits in warm-up for the
  compile queue to drain before it reports Ready, and reports a new `Compiling` status meanwhile.
  The output stays muted by the start's existing mute, and the editor shows its existing loading
  screen. The emulator is not running yet, so the compile threads get the whole CPU.
- **B. Start muted and unmute when the queue drains.** The emulator runs on the interpreter while
  it competes with the compilers, so the compile takes longer, dropouts are counted that nobody
  hears, and a new mute path is needed.
- **C. Show the screen and let the synth play through.** Rejected by the user: silent until done.

## Design

**Engine (`crates/engine`).**

- `Status` gains `Compiling { percent: f32 }`, set between warm-up and `Ready`.
- In `warm::warm_up`, after `precompile` and the existing `CACHE_WAIT` for cache installs, count the
  compile jobs still queued (the JIT's in-flight jobs minus its cache installs). It is a full
  compile when that count is at least half of the warm list's entry points. Only then:
  - report `Compiling { percent: 0 }`, then wait for compiles while updating the percentage
    (done / queued at the start of the wait);
  - stop waiting when no job is in flight, when `stop` is set, or when no job has finished for
    `COMPILE_STALL_START` (5 s).
- The JIT gets a helper that waits for and installs finished jobs with a bounded poll, like
  `wait_installs`, and reports how many are still in flight.
- Cards other than the V-Synth card skip warm-up today and so never show the screen.

**Editor (`crates/plugin`).**

- `skin::Loading` gains `Compiling(f32)`. The loading screen's line reads
  `Compiling for this computer… 63%`, with the same fraction bar as booting.
- The status strip's state word reads `COMPILING…` with the busy LED; the SETUP status pill reads
  `Compiling 63%`.
- While the loading screen shows, the screen takes no input, as during boot today. Panel controls
  behave as during boot.

**Behaviour around it.**

- Silence: the start's existing mute stays held until Ready.
- Notes sent while compiling are dropped, as during boot.
- An offline render waits, as it waits for boot.
- Two instances opened at once on an empty cache: the one that holds the cache's lock shows the screen; the other opens the cache read-only and starts as before.

## Left to the builder

- The JIT helper's name and signature, and how the percentage reaches `Shared` (a callback or a
  status set from the loop in `warm_up`).
- Tests: the full/partial rule as a pure function, the percentage, the stall exit, and the new
  strings in `loading_of`, `state_of` and `status_pill`.
