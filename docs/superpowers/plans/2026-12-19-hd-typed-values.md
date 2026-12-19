# Typed values in the HD skin — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Double-click any HD value to type it, Alt-click to reset it, exactly as the Bluebox value-entry handout describes.

**Architecture:** A new module `native_ui/typed.rs` holds the reader (`read`, a port of the handout's
`reference/parse.rs`) and the one shared field (`entry`, a port of `reference/entry.rs`). Every HD
control calls `entry` with its own label function; Alt-click replaces double-click as the reset
gesture everywhere. The editor states keep the loaded patch (`reference`) so Alt-click on a patch
parameter returns to its loaded value.

**Tech Stack:** Rust 2024, egui 0.31.1 (via `nih_plug_egui`), headless egui tests (`Context::run` with
synthetic `RawInput` events, as in the `native_ui/mod.rs` tests).

**Spec:** `docs/superpowers/specs/2026-12-19-hd-typed-values-design.md`. The handout it names
(`HANDOUT.md`, `reference/parse.rs`, `reference/entry.rs`) is outside the repo; the controller gives
implementers its path. Never commit it.

## Global Constraints

- The handout wins over this plan; the one addition is the decimal rule (spec, "Reading the text").
- Field: centred on the value, at least 76 × 30 points, mono 16 pt, centred text, `char_limit(16)`,
  foreground layer, filled with `theme::VOID`, opens focused with the displayed text all selected,
  one field at a time, state `{ key, text, bad, fresh }` in egui temp memory under one fixed id.
- Enter + text that reads: set, close. Enter + text that reads nothing: red `#ff6b6b`, stays open and
  focused. Escape or focus lost: close, value unchanged.
- Double-click never resets. Alt-click resets and does nothing else (no list opens).
- A typed value is sent once, as one edit; nothing is sent while the field is open.
- HD skin only, except the XT INPUT/VOLUME knobs' reset moving to Alt-click (shared `gain::interact`).
- No logging in release builds; diagnostics only behind `cfg!(any(debug_assertions, feature = "profiling"))`.
- Build from `crates/plugin` with
  `T=/Users/nikitagriaznov/.rustup/toolchains/stable-aarch64-apple-darwin/bin; PATH=$T:$PATH RUSTC=$T/rustc $T/cargo …`.
  Gates: `cargo test --lib`, `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets`,
  `cargo clippy --lib --tests -- -D warnings`.
- Commits: author Nikita Griaznov <17167893+ngriaznov@users.noreply.github.com>, no AI attribution,
  no `--amend`, branch `hd-typed-values`.

## Review Focus

1. Escape in an open field closes only the field, not a picker or the sound browser — test in Task 1.
2. An engine sync that changes the value while the field is open keeps the field and its text — test
   in Task 2.
3. Double-clicking a list name leaves no list open, and Alt-click on it opens none — tests in Task 6.
4. A typed card value during a RANDOM run goes through `CardUiState::set` like a drag (no new path) —
   checked in review of Task 2.
5. Alt-click after editing returns the loaded value, not the factory default — test in Task 4.

---

### Task 1: The reader and the shared field

**Files:**
- Create: `crates/plugin/src/native_ui/typed.rs`
- Modify: `crates/plugin/src/native_ui/mod.rs` (`pub(crate) mod typed;`)

**Interfaces (produced):**
- `pub(crate) fn read(text: &str, lo: i32, hi: i32, label: &dyn Fn(i32) -> String) -> Option<i32>`
- `pub(crate) fn entry(ui: &mut egui::Ui, key: egui::Id, open: Option<String>, at: Rect, read: &dyn Fn(&str) -> Option<i32>) -> Option<i32>`
  — `open` is the displayed text on the double-click frame; returns the value on the frame Enter reads one.
- `pub(crate) fn is_open(ctx: &egui::Context, key: egui::Id) -> bool`
- `pub(crate) fn alt_clicked(ui: &egui::Ui, resp: &egui::Response) -> bool` — `resp.clicked()` with Alt held.
- `pub(crate) fn plain_clicked(ui: &egui::Ui, resp: &egui::Response) -> bool` — `resp.clicked()`, Alt
  not held, and not a double-click.

- [ ] **Step 1: Write the failing reader tests** in `typed.rs`:

```rust
fn plain(v: i32) -> String { v.to_string() }
fn signed64(v: i32) -> String { let d = v - 64; if d > 0 { format!("+{d}") } else { d.to_string() } }
fn bpm(v: i32) -> String { format!("{:.1}", v as f32 / 10.0) }
fn db(v: i32) -> String { format!("{:+.1}", v as f32 / 10.0).replace("+0.0", "0.0") }
fn zone(v: i32) -> String { format!("Z{:02}", v + 1) }
fn words(v: i32) -> String { ["SAW", "SAW/TRI", "TRI", "SINE"][v as usize].to_owned() }

#[test]
fn numbers_read_as_the_value_shown() {
    assert_eq!(read("64", 0, 127, &plain), Some(64));
    assert_eq!(read(" 200 ", 0, 127, &plain), Some(127));
    assert_eq!(read("-5", 0, 127, &plain), Some(0));
    assert_eq!(read("+7", 0, 127, &signed64), Some(71));
    assert_eq!(read("7", 0, 127, &signed64), Some(71));
    assert_eq!(read("6.6", 0, 127, &signed64), Some(71));
    assert_eq!(read("1e2", 0, 127, &plain), Some(100));
    assert_eq!(read("35%", 0, 100, &plain), Some(35));
}

#[test]
fn a_number_finds_the_label_ending_in_it() {
    assert_eq!(read("3", 0, 15, &zone), Some(2));
    assert_eq!(read("z03", 0, 15, &zone), Some(2));
    assert_eq!(read("40", 0, 15, &zone), Some(15));
}

#[test]
fn decimal_labels_compare_as_decimals() {
    assert_eq!(read("128.5", 200, 2500, &bpm), Some(1285));
    assert_eq!(read("128", 200, 2500, &bpm), Some(1280));
    assert_eq!(read("300", 200, 2500, &bpm), Some(2500));
    assert_eq!(read("-3.5", -120, 120, &db), Some(-35));
    assert_eq!(read("0", -120, 120, &db), Some(0));
}

#[test]
fn names_read_by_a_unique_beginning() {
    assert_eq!(read("tri", 0, 3, &words), Some(2));
    assert_eq!(read("saw", 0, 3, &words), Some(0), "exact beats prefix");
    assert_eq!(read("s", 0, 3, &words), None, "SAW, SAW/TRI and SINE");
    assert_eq!(read("loud", 0, 3, &words), None);
    assert_eq!(read("  ", 0, 3, &words), None);
}
```

  Add `every_card_label_reads_back`: for every card `Param` (VC-1 and VC-2 tables), each value's
  `p.show.text(v)` label, and its lower-case form, read back to the first value with that label.
  Expose the tables the card pages pass to `ring_row` as `pub(crate) const` slices if they are not.

- [ ] **Step 2: Run** `cargo test --lib native_ui::typed` — fails to compile (`read` missing).
- [ ] **Step 3: Implement `read`** as `reference/parse.rs`, with `label` in place of `format(fmt, v)`,
  plus the decimal rule: in the number branch a label that contains `.` and parses as `f64` compares
  with the typed number unrounded; other labels compare with it rounded.
- [ ] **Step 4: Write the failing field tests** (helper: runs `entry` in a `CentralPanel` on a
  640×480 screen, `time` +0.05 s a frame, given `Modifiers`):
  - `enter_sets_a_value_and_closes`: open with `"64"`, `Event::Text("100")`, Enter → `Some(100)`, closed.
  - `text_that_reads_nothing_turns_red_and_stays`: `"loud"` + Enter → `None`, open, text red; a
    further `Event::Text("x")` frame → no longer red.
  - `escape_and_click_elsewhere_close_without_a_value`: Escape → `None`, closed; reopen, press and
    release 200 points away → `None`, closed.
  - `escape_in_the_field_leaves_an_open_picker_open`: `NativeUiState` with
    `picker = Some(ActivePicker::MfxType)`, a field open, Escape → field closed, `picker` unchanged.
  - `opening_a_second_field_closes_the_first`.
- [ ] **Step 5: Implement `entry`, `is_open`, `alt_clicked`, `plain_clicked`** as `reference/entry.rs`
  (`Cx::entry`, `Cx::alt`), with `theme::VOID` for its `BG` and `theme::INK` for `INK`.
- [ ] **Step 6: Run** `cargo test --lib native_ui::typed` — all pass.
- [ ] **Step 7: Commit** "Add the HD typed-value field and reader".

### Task 2: Rings

**Files:**
- Modify: `crates/plugin/src/native_ui/kit.rs` (`RingSpec`, `value_ring_with`, module doc lines 1–6)
- Modify: every `RingSpec { … }` site: `page_fx.rs:282,299`, `page_matrix.rs:193,330`,
  `page_osc.rs:676,709,824`, `page_home.rs:341`, `page_filter.rs:353,373`, `page_amp.rs:379,384,395`,
  `card/mod.rs:278`; doc comments `page_matrix.rs:186,206`, `card/mod.rs:274`

**Interfaces:**
- `RingSpec` gains `pub entry_at: Option<Rect>` — the rect the field centres on (`None`: the ring).
- `value_ring_with` returns `Some(v)` for a typed value as for a drag; Alt-click returns
  `Some(default)` when it differs; double-click opens `typed::entry` with the ring's text; while its
  field is open, drag, scroll and the centre text are off. Field key:
  `ui.id().with(("kit_ring", id_salt)).with("typed")`, exposed as
  `pub(crate) fn ring_typing(ui: &egui::Ui, id_salt: &str) -> bool`.
- MATRIX's two Mini-ring sites pass the rect of the value they draw beside the ring as `entry_at`
  and skip drawing that value while `ring_typing`. All other sites pass `None`.

- [ ] **Step 1: Write failing kit tests**: `double_clicking_a_ring_sends_nothing_and_types` (no `Some`
  on the double-click frame; field shows the ring's text; `"42"` + Enter → `Some(42)`; `"1000"` →
  `Some(max)`); `a_plain_click_does_not_reset_and_alt_click_does`; `a_word_ring_takes_a_name`
  (`["OFF","ON"]`, `"on"` → `Some(1)`); `a_ring_field_survives_a_changed_value` (field open, frames
  with another `spec.value` → still open with the typed text).
- [ ] **Step 2: Run** `cargo test --lib native_ui::kit` — new tests fail.
- [ ] **Step 3: Implement** per Interfaces; update the doc comments named above to "double-click to
  type, Alt-click to reset".
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** "Type values into HD rings; Alt-click resets them".

### Task 3: Envelope numbers, FX levels and AMOUNT

**Files:**
- Modify: `crates/plugin/src/native_ui/page_amp.rs` (`Drag`, `drag_value` and its doc at 193,
  `big_value`, `readout`)
- Modify: `crates/plugin/src/native_ui/kit.rs` (`amount_slider` and its doc at 356)

**Interfaces:**
- `Drag` gains `pub double_clicked: bool`. `drag_value` resets on `typed::alt_clicked` only.
  `big_value` and `readout` open `typed::entry` over the drawn numeral, labels as they draw them.
- `amount_slider`: double-click on its `NN%` readout opens the field, labels `0..=100` plain; Alt-click
  resets to `default`.

- [ ] **Step 1: Write failing tests**: `typing_an_envelope_number_sets_it` (`readout`, range
  `(-63, 63)`, `"-12"` → `Some(-12)`), `alt_click_resets_an_envelope_number`,
  `typing_the_amount_sets_a_percentage` (`"35%"` → `0.35`), `alt_click_resets_the_amount`
  (→ `AMOUNT_DEFAULT`).
- [ ] **Step 2: Run** `cargo test --lib native_ui` — new tests fail.
- [ ] **Step 3: Implement** per Interfaces.
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** "Type envelope numbers, FX levels and the random amount".

### Task 4: Alt-click returns to the loaded patch

**Files:**
- Modify: `crates/plugin/src/native_ui/mod.rs` (`NativeUiState`, `sync_from_engine_at`, `reset`)
- Modify: `crates/plugin/src/native_ui/card/mod.rs` (`CardUiState`, `sync_from_engine_at`,
  `program_change`, `reset`, `ring`)
- Modify: the V-Synth `RingSpec` sites and the `page_amp.rs` envelope calls

**Interfaces:**
- `NativeUiState` gains `reference: Option<SynthState>` and `pub(crate) fn stored(&self) -> &SynthState`
  (the reference, else `local`). It is a clone of the state adopted when `patch_changed` is true in
  `sync_from_engine_at`; `reset` clears it.
- `CardUiState` gains `reference: Vec<u8>` and `reference_after: Option<u64>`. `program_change` sets
  `reference_after = Some(self.engine_generation)`. The image adopted on `first`, or the first image
  adopted with a generation above `reference_after`, becomes `reference`. `card::ring` resets to the
  reference byte at `p.offset` clamped to `p.min..=p.max`, else `p.default`.
- A V-Synth value that is a field of `SynthState` takes its reset from the same field of
  `state.stored()`; MATRIX controller rings and AMOUNT keep their fixed defaults.

- [ ] **Step 1: Write failing tests**: `the_reference_is_the_state_a_patch_loaded_with` (sync patch 3;
  settled sync of patch 3 with another value → `stored()` unchanged; sync patch 4 → patch 4's); the
  card equivalent around `program_change`; page level: scroll a HOME E-ring off its loaded value,
  Alt-click it → the emitted message carries the loaded value.
- [ ] **Step 2: Run** `cargo test --lib native_ui` — new tests fail.
- [ ] **Step 3: Implement** per Interfaces.
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** "Reset HD values with Alt-click to the loaded patch".

### Task 5: Status lines and the patch number

**Files:**
- Modify: `crates/plugin/src/native_ui/mod.rs` (`stepper_item`, ZONE, BPM, OCT, `level_rings` and its
  doc at 735 and tooltip at 765)
- Modify: `crates/plugin/src/gain.rs` (`interact`, doc at 126), `crates/plugin/src/panels/xt.rs` (doc at 163)
- Modify: `crates/plugin/src/native_ui/card/vc2/mod.rs` (`status_stepper`, ALGO, BPM)
- Modify: `crates/plugin/src/native_ui/page_home.rs` (patch number)

**Interfaces:**
- `stepper_item` and `status_stepper` return
  `Stepper { step: i32, end: f32, value: Rect, double_clicked: bool, alt_clicked: bool }`; the value
  area senses clicks. Callers open `typed::entry` over `value`.
- Labels, ranges, resets: ZONE `Z{:02}` of `z + 1` over 0..=15, none; OCT `{:+}` over -3..=3, +0;
  ALGO `{:02}` of `algo + 1` over 0..=11, none; BPM `{:.1}` of x10 over 200..=2500 (VC-2:
  `params::TEMPO_RANGE`), 1200; patch `{:03}` of `n + 1` over 0..=511 → `select_patch`, none.
- `gain::interact` resets on Alt-click instead of double-click (both skins). HD's `level_rings` opens
  the field on a double-click of the cell: values -120..=120 tenths of a dB, labels the parameter's
  own text (`{:+.1}`, `0.0` for zero), sent as `GainEdit::Begin`, `Set`, `End`. Tooltip:
  `"{label} {text} · drag or scroll, double-click to type, Alt-click for 0 dB"`.

- [ ] **Step 1: Write failing tests** in the `mod.rs` tests: `typing_bpm_sets_the_tempo` (`"128.5"` →
  `local.tempo_x10 == 1285`), `alt_click_resets_bpm_to_120`, `typing_a_zone_selects_it` (`"3"` →
  `active_zone == 2`), `typing_a_patch_number_selects_it` (`"7"` → a select of patch 6),
  `typing_an_output_level_sends_one_gesture` (`"-3.5"` → exactly Begin, Set(-3.5 dB normalized), End),
  `alt_click_resets_the_output_level`; in `card/vc2` tests `typing_algo_sets_it` (`"5"` → algorithm 4).
- [ ] **Step 2: Run** `cargo test --lib` — new tests fail.
- [ ] **Step 3: Implement** per Interfaces.
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** "Type status-line values and the patch number; Alt-click resets levels".

### Task 6: Names chosen from lists, and the last hints

**Files:**
- Modify: `crates/plugin/src/native_ui/page_osc.rs` (wave name and caption)
- Modify: `crates/plugin/src/native_ui/page_fx.rs` (type name)
- Modify: `crates/plugin/src/native_ui/page_matrix.rs` (`source_cell`, `dest_cell`)

**Interfaces:**
- Each name opens `typed::entry` on a double-click; its list opens only on `typed::plain_clicked`, and
  stays closed while the name's field is open.
- Labels: OSC wave name — `ANALOG_WAVES[v]` over the analog range, `pcm_name(v, catalog)` over
  0..=511; OSC caption (made double-clickable) — `WAVE {:02}` of `v + 1` for analog, `WAVE {:03}` of
  `v` for PCM, the number as the caption shows it; FX type — `col.names[v]` for all three FX; MATRIX
  source and destination — the label's `short` (`matrix_labels::source(v)` / `dest(v)`) over
  `SOURCES` / `DESTS`. Writes go through the code a list pick uses (the wave writers,
  `apply(…, Field::Type, v)`, the picker's matrix write).

- [ ] **Step 1: Write failing tests** in the `mod.rs` tests: `typing_a_matrix_source_sets_it_and_opens_no_list`
  (double-click slot 0's source, `"cc07"` + Enter → source 7 written, `picker == None`),
  `alt_click_on_a_matrix_destination_opens_no_list`, `typing_a_wave_number_on_the_caption_selects_it`
  (PCM, `"5"` → `wave_num == 5`), `double_clicking_the_pcm_wave_name_types_and_opens_no_picker`,
  `typing_an_fx_type_name_selects_it`.
- [ ] **Step 2: Run** `cargo test --lib` — new tests fail.
- [ ] **Step 3: Implement** per Interfaces.
- [ ] **Step 4: Run** `grep -rni "double.click" crates/plugin/src | grep -v vendor` — every remaining
  mention is about typing or the resize grip (`window_scale.rs`).
- [ ] **Step 5: Run** `cargo test --lib`, `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets`,
  `cargo clippy --lib --tests -- -D warnings` — clean.
- [ ] **Step 6: Commit** "Type names chosen from lists".
