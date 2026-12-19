# HD ANALYZER page — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An ANALYZER page in every HD editor showing the plugin's live output: spectrum (FFT curve or 1/3-octave bars), L/R meters, oscilloscope, phase and readouts, laid out like the K5000RS reference.

**Architecture:** The audio thread copies its final output into a fixed lock-free buffer (`analyzer::tap::Tap`, owned by `Hub`) only while the editor holds a short lease. Each editor frame, the shown editor drains every new sample into its `analyzer::analysis::Analyzer`, which does all the analysis (rustfft spectrum, band filters, meters, scope, correlation) with time-based ballistics. `native_ui::page_analyzer` draws it and is shared by the V-Synth, VC-1 and VC-2 editors.

**Tech Stack:** Rust 2024, nih-plug, egui 0.31.1, `rustfft` (new), headless egui tests and PNG previews.

**Spec:** `docs/superpowers/specs/2026-12-19-hd-analyzer-design.md`. References outside the repo (never commit):
`/private/tmp/claude-502/s/411482763361/scratchpad/handoff-analyzer/reference-k5000rs-analyzer.png` (look and layout),
`/private/tmp/claude-502/s/411482763361/scratchpad/handoff-analyzer/analyzer-handoff/render.py` and `HANDOFF.md` (signal processing).

## Global Constraints

- Audio thread: no locks, waits or allocation (it runs under `assert_process_allocs`); no work beyond one atomic check while no lease is held.
- A stall never shows stale or invented values as live.
- No logging in release builds; diagnostics only behind `cfg!(any(debug_assertions, feature = "profiling"))`.
- FFT size 4096 below 66 kHz, 8192 below 132 kHz, 16384 above; subtitle shows the size in use.
- Scope span 640 samples × `max(1, round(rate / 48000))`; its label shows the span in ms (`{:.1} MS`).
- Copy buffer sized once at `Hub` creation for at least 1.4 s at 192 kHz; never reallocated.
- Ballistics per 1/60 s, applied by elapsed time: spectrum and bands rise 65 %, fall 18 %; peak hold −0.35 dB; meter RMS release 12 %; peak dot −0.4 dB; subtitle RMS smoothing 0.9/0.1; correlation 0.92/0.08; scope scale decay 3 %, floor 0.25.
- Colours from `native_ui/theme.rs` by role: line/values → `INK`, labels → `INK_SEC`, dim → `INK_MUTED`, borders/tracks → `HAIRLINE_HI`, grid dots → `GRID`, accent → `ACCENT`. Shapes, weights, spacing and letter-spaced mono labels follow the reference.
- Build from `crates/plugin` with `T=/Users/nikitagriaznov/.rustup/toolchains/stable-aarch64-apple-darwin/bin; PATH=$T:$PATH RUSTC=$T/rustc $T/cargo …`.
  Gates: `cargo test --lib`, `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets`, no clippy findings in added lines (main already fails clippy in untouched files).
- Commits: author Nikita Griaznov <17167893+ngriaznov@users.noreply.github.com>, no AI attribution, no `--amend`, branch `hd-analyzer`. No push, no merge: the user sees a screenshot first.

## Review Focus

1. The editor stalls longer than the buffer: the read is dropped, never torn — test in Task 1.
2. The page is left, frozen, or the editor closes: copying stops once the lease runs out — test in Task 1.
3. The host changes sample rate while the page is open: analysis restarts at the new FFT size — test in Task 2.
4. NaN or infinite output samples: every displayed value stays finite — test in Task 2.
5. One-sample and 8192-sample host blocks: every sample arrives once, in order — test in Task 1.

---

### Task 1: The copy buffer

**Files:**
- Modify: `crates/plugin/Cargo.toml` (`rustfft = "6"` in `[dependencies]`, used from Task 2)
- Create: `crates/plugin/src/analyzer/mod.rs`, `crates/plugin/src/analyzer/tap.rs`
- Modify: `crates/plugin/src/lib.rs` (`mod analyzer;`; `initialize` publishes the rate; `process` writes after the output-gain loop, ~line 675)
- Modify: `crates/plugin/src/hub.rs` (`pub(crate) analyzer: analyzer::tap::Tap`, built in `Hub::new`)

**Interfaces (produced):**
- `pub(crate) struct Tap` — `Box<[AtomicU32]>` of `2 * CAPACITY` (f32 bits, interleaved L R), `pub(crate) const CAPACITY: usize = 1 << 19` frames, `AtomicU64` frames written, `AtomicU32` rate (f32 bits), `AtomicU64` lease end (in frames-written units).
- `pub(crate) fn new() -> Self`; `pub(crate) fn set_rate(&self, hz: f32)`
- `pub(crate) fn write(&self, frames: &[[f32; 2]])` — returns at once unless frames written < lease end; stores samples Relaxed, then the count with Release; stops at the lease end.
- `pub(crate) fn renew_lease(&self, seconds: f32)` — lease end = frames written + seconds × rate. The editor passes 0.5.
- `pub(crate) fn read_since(&self, cursor: &mut u64, out: &mut Vec<[f32; 2]>) -> Read` — appends every frame from `*cursor` to the newest, then re-reads the count and drops any frame the writer may have overwritten during the copy.
- `pub(crate) enum Read { Fresh { rate: f32 }, Overrun { rate: f32 } }` — `Overrun` when the cursor fell more than `CAPACITY` behind or frames were dropped: `out` gets only certainly intact frames, the cursor ends at the newest.

- [ ] **Step 1: Write failing tests** in `tap.rs`: `frames_arrive_once_in_order` (writes of 1, 7, 8192 and 3 frames under a lease → one `read_since` returns all, in order); `nothing_is_copied_without_a_lease`; `the_lease_runs_out` (lease 0.5 s at 48 kHz, write 30 000 frames → exactly the first 24 000 arrive); `a_reader_lapped_gets_an_overrun_and_intact_frames` (write `CAPACITY + 1000` frames each carrying its own index → `Overrun`, every frame read equals its index); `writing_does_not_allocate` (`assert_no_alloc::assert_no_alloc(|| tap.write(&block))`, set up as other tests in the crate do).
- [ ] **Step 2: Run** `cargo test --lib analyzer::tap` — fails to compile.
- [ ] **Step 3: Implement** per Interfaces; wire `Hub`, `initialize` (`hub.analyzer.set_rate(buffer_config.sample_rate)`) and `process` (`self.hub.analyzer.write(&self.scratch[..n])` after the gain loop).
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** "Copy the output for the analyzer while the editor holds a lease".

### Task 2: Spectrum, meters, scope and correlation

**Files:**
- Create: `crates/plugin/src/analyzer/analysis.rs`

**Interfaces:**
- Consumes: `tap::Read`.
- `pub(crate) enum Input { Both, Left, Right }` (default `Both` = L+R mean); `pub(crate) enum Edge { Rise, Fall }` (default `Rise`).
- `pub(crate) struct Analyzer` with:
  - `pub(crate) fn feed(&mut self, frames: &[[f32; 2]], read: tap::Read)` — appends to its own history (enough for the FFT, 200 ms and the scope's look-around of 1200 samples × the scope multiple each side); a new rate restarts everything; `Overrun` restarts the meters' peaks.
  - `pub(crate) fn advance(&mut self, dt: f32)` — recomputes the display from the history and applies ballistics for `dt` (clamped to 0..=0.1 s). A coefficient `c` per 1/60 s becomes `1 - (1 - c).powf(dt * 60.0)`; a dB step per 1/60 s becomes `step * dt * 60.0`. If no frames arrived since the last `advance`, it first feeds `dt` seconds of silence.
  - `pub(crate) fn set_input(&mut self, Input)`, `pub(crate) fn set_edge(&mut self, Edge)`, `pub(crate) fn reset_peaks(&mut self)` (hold line, band holds and meter peak dots drop to the current values), `pub(crate) fn input(&self) -> Input`, `pub(crate) fn edge(&self) -> Edge`.
  - `pub(crate) fn view(&self) -> &View` with `pub struct View { rate: f32, fft_size: usize, curve: [f32; 220], hold: [f32; 220], marker: Option<(usize, f32)> /* point index, Hz */, rms_db: f32, peak_db: f32, meters: [Meter; 2], corr: f32, scope: [f32; 500], trigger: f32 /* 0..1 across */, scope_ms: f32 }`, `pub struct Meter { rms_db: f32, peak_db: f32 }` (fields `pub(crate)`).
- Algorithm as `render.py` `spectrum_db` and `render`, on the chosen input: Hann window over the newest `fft_size` samples, `|X| / (N/4)` power, ±1/7-octave averaging at 220 log points 20 Hz–20 kHz (interpolate a point whose band holds no bin), `+3 dB × log2(f/1000)` tilt, 7-point moving average, clamp −84..−6 dB; marker = strongest point between 40 Hz and 12 kHz if above −72 dB. Meters (always L and R): RMS over the newest 800 samples at 48 kHz (scaled by rate), peak = largest |sample| among frames fed since the last `advance`; `rms_db` over 200 ms of the chosen input; `peak_db` = the larger meter peak; correlation over 200 ms (1.0 when either side is silent). Scope on the chosen input: span per Global Constraints, trigger on the `Edge` zero crossing nearest the newest-minus-span point in a 24-tap low-passed copy, 9-tap smoothing, 500 points, scale floor 0.25. Non-finite input samples count as 0.

- [ ] **Step 1: Write failing tests** in `analysis.rs` (feed whole seconds, `advance(1.0 / 60.0)` repeatedly to settle):
  - `a_full_scale_sine_peaks_at_zero_and_reads_rms_minus_three` (1 kHz both channels → meter peaks within 0.05 dB of 0, RMS within 0.1 dB of −3.01);
  - `the_marker_finds_the_tone` (2 kHz → marker Hz within 3 % of 2000);
  - `correlation_reads_plus_and_minus_one` (L = R → > 0.99; L = −R → < −0.99);
  - `the_input_choice_picks_the_channel` (sine on L only, silence on R: `Input::Right` → curve all at −84; `Input::Left` → marker found);
  - `silence_decays_to_the_floor` (sine, then 5 s of `advance` with no frames → curve all −84);
  - `fft_size_and_scope_span_follow_the_rate` (44.1 k → 4096 and `scope_ms` ≈ 14.5; 96 k → 8192 and ≈ 13.3; 192 k → 16384);
  - `a_rate_change_restarts_the_analysis` (48 k sine, then 96 k silence → `rate == 96000`, curve at −84 after one `advance`);
  - `non_finite_samples_stay_finite` (NaN, ±inf → every `View` number finite);
  - `ballistics_follow_time_not_frames` (from the floor, one `advance(2/60)` equals two `advance(1/60)` within 0.01 dB);
  - `reset_peaks_drops_the_holds` (loud then quiet sine → hold above curve; `reset_peaks` → hold equals curve);
  - `the_trigger_edge_is_honoured` (sine: `Rise` → trace rising at the trigger point; `Fall` → falling).
- [ ] **Step 2: Run** `cargo test --lib analyzer::analysis` — fails.
- [ ] **Step 3: Implement** with `rustfft::FftPlanner` (plan once per size; buffers allocated once per rate, never per frame).
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** "Analyze the output: spectrum, meters, scope and correlation".

### Task 3: 1/3-octave band filters

**Files:**
- Create: `crates/plugin/src/analyzer/bands.rs`
- Modify: `crates/plugin/src/analyzer/analysis.rs` (`Analyzer` runs `Bands` on every fed frame of the chosen input; `View` gains `bands: [f32; 31]`, `band_hold: [f32; 31]`)

**Interfaces:**
- `pub(crate) const CENTRES: [f32; 31]` — nominal 20, 25, 31.5, 40, 50, 63, 80, 100, 125, 160, 200, 250, 315, 400, 500, 630, 800, 1000, 1250, 1600, 2000, 2500, 3150, 4000, 5000, 6300, 8000, 10000, 12500, 16000, 20000 Hz; filters use the exact centres `1000 × 10^(k/10)`, k = −17..=13.
- `pub(crate) struct Bands` — per band two cascaded RBJ band-pass biquads (constant 0 dB peak gain, Q = 4.318); `new(rate: f32)`, `process(&mut self, x: f32)`, `take_levels_db(&mut self) -> [f32; 31]` (RMS dB per band since the last call; −120 when nothing was processed). A band whose upper edge (`centre × 2^(1/6)`) is above 0.45 × rate reads −120. No tilt.
- `View.bands` and `band_hold` use the spectrum's rise, fall and hold rates, clamped to −84..−6 dB; `reset_peaks` drops `band_hold` too.

- [ ] **Step 1: Write failing tests**: `a_tone_lights_its_own_band` (1 kHz at 48 kHz → the 1000 Hz band within 1 dB of −3.01; the 500 Hz and 2000 Hz bands ≥ 20 dB lower); `the_low_bands_are_accurate` (25 Hz → the 25 Hz band within 1 dB of −3.01 and ≥ 6 dB above the 20 and 31.5 Hz bands); `bands_above_nyquist_read_the_floor` (44 100 → the 20 kHz band −120); `bars_follow_the_spectrum_ballistics` (through `Analyzer`, a step from silence rises 65 % of the way in 1/60 s).
- [ ] **Step 2: Run** `cargo test --lib analyzer::bands` — fails.
- [ ] **Step 3: Implement** per Interfaces.
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** "Measure 1/3-octave bands with real band filters".

### Task 4: The page

**Files:**
- Create: `crates/plugin/src/native_ui/page_analyzer.rs`
- Modify: `crates/plugin/src/native_ui/mod.rs` (`pub(crate) mod page_analyzer;`; preview test)

**Interfaces:**
- `pub(crate) enum Tab { Fft, Thirds }` (default `Fft`).
- `pub(crate) struct PageState { pub(crate) tab: Tab, pub(crate) live: bool /* default true */ }`.
- `pub(crate) fn draw(ui: &mut egui::Ui, rect: Rect, analyzer: &mut Analyzer, page: &mut PageState)` — the design's layout inside `rect` (the page body), from the reference image:
  - control row: `1/3-OCT` `FFT` tabs (active INK with an ACCENT underline, inactive INK_MUTED); `IN` `L+R` `L` `R` (`analyzer.set_input`); `SR` + rate (`44.1K`, `48K`, `88.2K`, `96K`, `192K`: one decimal only when not whole); `RESET PEAKS` button (`analyzer.reset_peaks()`); `LIVE` pill with an ACCENT dot, hollow when frozen (toggles `page.live`);
  - `SPECTRUM` title; subtitle `FFT {size} · HANN · RMS {rms:.1} DB · PEAK {peak:.1}` (FFT tab) or `1/3-OCT · RMS {rms:.1} DB · PEAK {peak:.1}`;
  - spectrum box: dotted grid, dB labels −6 −24 −48 −72 inside the left edge, frequency labels `20 HZ` `50` `100` `200` `500` `1K` `2K` `5K` `10K` `20K`; FFT tab: 2 pt curve, fill (INK at alpha 26), dim 1 pt hold line, dashed marker with its label above the box in ACCENT (`{:.1}K` from 1 kHz, else `{:.0} HZ`); 1/3-OCT tab: 31 bars with hold ticks;
  - meters L and R full width: thin track, thick RMS fill, peak dot (ACCENT above −6 dB), `{rms:.1} DB` at the right; ticks −60 −40 −24 −12 −6 0 at `((db + 60) / 60)^1.6`;
  - divider; `OSCILLOSCOPE` with `{scope_ms:.1} MS` at the right; framed box, dotted grid, centre line, trace, ACCENT trigger dot;
  - footer: `TRIG` `RISE` `FALL` (`analyzer.set_edge`, active underlined); `PHASE` bar −1..+1 filled from the centre to `corr`; `L {:.1}`, `R {:.1}`, `CORR {:+.2}`.
  Uses the existing `kit` text helpers (`spaced_label`, `font_mono`, `font_ui_bold`).

- [ ] **Step 1: Write failing tests** in `page_analyzer.rs` (headless, 592 × 400 rect): `clicking_1_3_oct_switches_the_tab`; `clicking_l_picks_the_left_input`; `clicking_fall_sets_the_edge`; `reset_peaks_drops_the_holds`; `clicking_live_freezes_and_unfreezes`; `an_empty_view_draws_without_panicking`; `rate_labels` (44100 → `44.1K`, 48000 → `48K`, 192000 → `192K`). Add `native_ui_analyzer.png` and `native_ui_analyzer_thirds.png` to `render_native_ui_previews` in the `native_ui/mod.rs` tests, fed with 2 s of a 110 Hz saw plus a 2.2 kHz sine at −12 dB.
- [ ] **Step 2: Run** `cargo test --lib native_ui::page_analyzer` — fails.
- [ ] **Step 3: Implement** per Interfaces.
- [ ] **Step 4: Run** `cargo test --lib`, then `NATIVE_UI_OUT=/private/tmp/claude-502/s/411482763361/scratchpad/analyzer-previews cargo test --lib render_native_ui_previews -- --ignored`; put the two PNG paths in the report.
- [ ] **Step 5: Commit** "Draw the ANALYZER page".

### Task 5: The page in every HD editor

**Files:**
- Modify: `crates/plugin/src/native_ui/mod.rs` (`Page::Analyzer` last in `Page::ALL` (8 pages), label `ANALYZER`; `nav_labels` / `nav_line_with_setup` take 8 pages; `SETUP_ITEM = 8`; dispatch to `page_analyzer::draw`; `NativeUiState` gains `pub analyzer: Analyzer`, `pub analyzer_page: PageState`)
- Modify: `crates/plugin/src/native_ui/card/mod.rs` (`CardUiState` gains the same two fields), `card/vc1/mod.rs` and `card/vc2/mod.rs` (`PAGES` gains `"ANALYZER"` as the 8th; index 7 draws `page_analyzer::draw`)
- Modify: `crates/plugin/src/editor.rs` (each HD frame whose shown page is ANALYZER and live, on whichever editor is shown: `hub.analyzer.renew_lease(0.5)`, `hub.analyzer.read_since(&mut cursor, &mut scratch)`, `analyzer.feed`, `analyzer.advance(ctx.input(|i| i.stable_dt))`; when frozen, none of these; on going live the cursor jumps to the newest frame first; the scratch `Vec` and cursor live in the editor state, allocated once)

- [ ] **Step 1: Write failing tests**: the three nav-fit tests (`native_ui/mod.rs:1457`, `card/vc1/mod.rs:269`, `card/vc2/mod.rs:365`) cover 8 pages + SETUP and still pass; `clicking_analyzer_shows_the_page` (V-Synth: click the ANALYZER nav item → `state.page == Page::Analyzer`); `setup_is_the_ninth_item` (`nav_click(8, false)` opens SETUP); a VC-2 test that its 8th nav item selects page 7 and draws without panicking.
- [ ] **Step 2: Run** `cargo test --lib` — new tests fail.
- [ ] **Step 3: Implement** per Files.
- [ ] **Step 4: Run** `cargo test --lib` and `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets` — clean; build the plugin bundle as the README describes.
- [ ] **Step 5: Commit** "Add the ANALYZER page to every HD editor".
