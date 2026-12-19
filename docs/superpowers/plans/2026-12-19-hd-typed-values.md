# Typed values in the HD skin — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Double-click any HD value to type it, Alt-click to reset it, working exactly as Bluebox does.

**Architecture:** A new module `native_ui/typed.rs` holds the text reader (`read`) and the one shared
field (`entry`), ported from Bluebox's `table::parse` and `Cx::entry`. Every HD control calls `entry`
with its own labels; Alt-click replaces double-click as the reset gesture. The editor states keep a
copy of the loaded patch (`reference`) so Alt-click on a patch parameter returns to its loaded value.

**Tech Stack:** Rust 2024, egui 0.31.1 (via `nih_plug_egui`), headless egui tests (`Context::run` with
synthetic `RawInput` events, as in `native_ui/mod.rs` tests).

**Spec:** `docs/superpowers/specs/2026-12-19-hd-typed-values-design.md`

## Global Constraints

- Behaviour matches Bluebox (`zerosize-audio/bluebox`, `crates/bluebox/src/editor.rs` `Cx::entry`,
  `crates/bluebox/src/table.rs` `parse`) except the decimal addition in the spec.
- Field: centred on the value, at least 76 points wide, 30 tall, mono font, on a foreground layer,
  text selected on open, one field open at a time.
- Enter + text that picks a value: set and close. Enter + text that picks nothing: text red, field stays.
  Escape or click elsewhere: close, value unchanged.
- Alt-click (Option-click) resets; double-click never resets any more.
- HD skin only; the XT skin is untouched.
- No logging in release builds; diagnostics only behind `cfg!(any(debug_assertions, feature = "profiling"))`.
- Build commands run from `crates/plugin` with
  `T=/Users/nikitagriaznov/.rustup/toolchains/stable-aarch64-apple-darwin/bin; PATH=$T:$PATH RUSTC=$T/rustc $T/cargo …`.
  Gates: `cargo test --lib` and `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets`, plus
  `cargo clippy --lib --tests` clean for touched files.
- Commits: author Nikita Griaznov <17167893+ngriaznov@users.noreply.github.com>, no AI attribution
  lines, no `--amend`, branch `hd-typed-values`.

## Review Focus

1. Escape while a field is open closes only the field (not a picker or the sound browser) — test in Task 1.
2. A field stays open across engine syncs: a changed value while typing does not close it or change
   its text — test in Task 2.
3. Double-click on the OSC wave name types instead of opening the PCM picker — test in Task 5.
4. A typed value on a card ring during a RANDOM run follows `CardUiState::set`'s existing rule (no
   new bypass) — checked in review of Task 2, no new code path.
5. Alt-click on a ring after its patch was edited returns the loaded value, not the factory default —
   test in Task 4.

---

### Task 1: The reader and the shared field

**Files:**
- Create: `crates/plugin/src/native_ui/typed.rs`
- Modify: `crates/plugin/src/native_ui/mod.rs` (add `pub(crate) mod typed;`)

**Interfaces:**
- Produces:
  - `pub(crate) fn read(text: &str, lo: i32, hi: i32, label: &dyn Fn(i32) -> String) -> Option<i32>`
  - `pub(crate) fn entry(ui: &mut egui::Ui, key: egui::Id, open: Option<String>, at: Rect, read: &dyn Fn(&str) -> Option<i32>) -> Option<i32>`
    — `open` is the value's text on the frame of a double-click; returns the picked value on the
    frame Enter picks one.
  - `pub(crate) fn is_open(ctx: &egui::Context, key: egui::Id) -> bool`
  - `pub(crate) fn alt_clicked(ui: &egui::Ui, resp: &egui::Response) -> bool` — `resp.clicked()` with Alt held.

- [ ] **Step 1: Write the failing reader tests** in `typed.rs`'s test module:

```rust
fn plain(v: i32) -> String { v.to_string() }
fn signed64(v: i32) -> String { let d = v - 64; if d > 0 { format!("+{d}") } else { d.to_string() } }
fn bpm(v: i32) -> String { format!("{:.1}", v as f32 / 10.0) }
fn zone(v: i32) -> String { format!("Z{:02}", v + 1) }
fn words(v: i32) -> String { ["SAW", "SQUARE", "TRI", "SINE"][v as usize].to_owned() }

#[test]
fn exact_labels_and_numbers_read_as_shown() {
    assert_eq!(read("64", 0, 127, &plain), Some(64));
    assert_eq!(read(" 200 ", 0, 127, &plain), Some(127));
    assert_eq!(read("-5", 0, 127, &plain), Some(0));
    assert_eq!(read("+7", 0, 127, &signed64), Some(71));
    assert_eq!(read("7", 0, 127, &signed64), Some(71));
    assert_eq!(read("-7", 0, 127, &signed64), Some(57));
    assert_eq!(read("25%", 0, 100, &plain), Some(25));
}

#[test]
fn a_number_finds_the_label_ending_in_it() {
    assert_eq!(read("Z03", 0, 15, &zone), Some(2));
    assert_eq!(read("3", 0, 15, &zone), Some(2));
    assert_eq!(read("40", 0, 15, &zone), Some(15));
}

#[test]
fn decimal_labels_compare_as_decimals() {
    assert_eq!(read("128.5", 200, 2500, &bpm), Some(1285));
    assert_eq!(read("128", 200, 2500, &bpm), Some(1280));
    assert_eq!(read("300", 200, 2500, &bpm), Some(2500));
    assert_eq!(read("5", 200, 2500, &bpm), Some(200));
}

#[test]
fn names_read_by_a_unique_beginning() {
    assert_eq!(read("tri", 0, 3, &words), Some(2));
    assert_eq!(read("Saw", 0, 3, &words), Some(0));
    assert_eq!(read("s", 0, 3, &words), None, "SAW, SQUARE and SINE all begin with S");
    assert_eq!(read("loud", 0, 3, &words), None);
    assert_eq!(read("", 0, 3, &words), None);
}

#[test]
fn note_names_read_exactly() {
    let note = |v: i32| crate::native_ui::card::Show::Note(24).text(v);
    assert_eq!(read("c#2", 0, 127, &note), Some(13));
    assert_eq!(read("C#2", 0, 127, &note), Some(13));
}
```

- [ ] **Step 2: Run** `cargo test --lib native_ui::typed` — expect a compile failure (`read` missing).

- [ ] **Step 3: Implement `read`** by Bluebox's three rules (spec, "Reading the text"): normalise both
  sides (collapse whitespace, uppercase, drop one trailing `%`); rule 1 exact; rule 2 when the typed
  text parses as a finite `f64`: first labels that parse whole as a number, then labels' trailing
  digit runs, nearest by absolute difference, first on ties; rule 3 a unique `starts_with`.
  Whole-number labels compare against the typed number rounded, decimal labels against it unrounded.

- [ ] **Step 4: Write the failing field tests** (headless; a helper runs `entry` in a `CentralPanel`
  on a 640×480 screen with `time` advancing 0.05 s a frame and a given `egui::Modifiers`):
  - `enter_sets_a_value_and_closes`: open with `"64"`, a frame with `Event::Text("100")` (the
    selection is replaced), a frame with Enter → returns `Some(100)`; `is_open` is false after.
  - `text_that_picks_nothing_stays_red_and_open`: type `"loud"`, Enter → `None`, `is_open` true, and
    the drawn text for `"loud"` has Bluebox's red `Color32::from_rgb(0xff, 0x6b, 0x6b)`.
  - `escape_and_click_elsewhere_close_without_a_value`: Escape → `None` and closed; reopen, press and
    release the pointer 200 points away → `None` and closed.
  - `opening_a_second_field_closes_the_first`: open key A, then open key B → `is_open(A)` false.

- [ ] **Step 5: Implement `entry`, `is_open`, `alt_clicked`** as Bluebox's `Cx::entry`: one
  `Option<Entry { key, text, bad, fresh }>` in egui temp memory under a fixed id; field rect
  `Rect::from_center_size(at.center(), vec2(at.width().max(76.0), 30.0))` on `egui::Order::Foreground`;
  filled with `theme::ELEVATED`; `TextEdit::singleline` framed, mono 16 pt, centred, `char_limit(16)`,
  text `theme::INK` or the red when `bad`; while `fresh`, select all with `TextEditState` +
  `CCursorRange::two` and request focus; Enter is `resp.lost_focus() && key_pressed(Enter)`; close on
  Escape, or on loss of focus when not `fresh`.

- [ ] **Step 6: Run** `cargo test --lib native_ui::typed` — all pass.

- [ ] **Step 7: Commit** `git add crates/plugin/src/native_ui/typed.rs crates/plugin/src/native_ui/mod.rs`,
  message: "Add the HD typed-value field and reader, as in Bluebox".

### Task 2: Rings type values; Alt-click resets

**Files:**
- Modify: `crates/plugin/src/native_ui/kit.rs` (`RingSpec`, `value_ring_with`, module doc lines 1–6)
- Modify: every `RingSpec { … }` site: `page_fx.rs:282,299`, `page_matrix.rs:193,330`,
  `page_osc.rs:676,709,824`, `page_home.rs:341`, `page_filter.rs:353,373`, `page_amp.rs:379,384,395`,
  `card/mod.rs:278`
- Modify: `crates/plugin/src/native_ui/page_matrix.rs` (Mini rings' field position; skip drawing the
  value beside a ring while its field is open)

**Interfaces:**
- Consumes: `typed::{entry, is_open, alt_clicked, read}`.
- Produces: `RingSpec` gains `pub entry_at: Option<Rect>` — where the field centres (`None`: the
  ring's circle). `value_ring_with` returns `Some(v)` for a typed value as for a drag. The ring's field
  key is `ui.id().with(("kit_ring", id_salt)).with("typed")`, exposed as
  `pub(crate) fn ring_typing(ui: &egui::Ui, id_salt: &str) -> bool`.

- [ ] **Step 1: Write failing kit tests** (headless, a Small ring at a known rect):
  - `double_clicking_a_ring_types_its_value`: double-click the ring centre → no `Some` that frame and
    the field shows the ring's text; type `"100"` + Enter → `Some(100)`.
  - `double_click_no_longer_resets`: value 10, default 64, double-click → never `Some(64)`.
  - `alt_click_resets_a_ring`: value 10, default 64, a click with `Modifiers::ALT` → `Some(64)`; a
    plain click → `None`.
  - `a_word_ring_takes_a_name`: `value_ring_with` over `["OFF","ON"]` text, double-click, type `"on"`
    + Enter → `Some(1)`.
  - `a_ring_field_survives_an_engine_sync`: open the field, run frames with a changed `spec.value` →
    the field is still open with the typed text.

- [ ] **Step 2: Run** `cargo test --lib native_ui::kit` — the new tests fail.

- [ ] **Step 3: Implement.** In `value_ring_with`: `typed::alt_clicked` → `Some(default)` when it
  differs; `response.double_clicked()` → `typed::entry` with `open = Some(text(spec.value))`,
  `at = spec.entry_at.unwrap_or(circle)`, reader `typed::read(t, min, max, text)`; while
  `typed::is_open`, skip drag, scroll and the centre text. Add `entry_at: None` to every site except
  MATRIX's two, which pass the rect of the value drawn beside the ring and skip drawing it while
  `ring_typing` is true. Update kit's module doc to "double-click types a value, Alt-click resets".

- [ ] **Step 4: Run** `cargo test --lib` — all pass.

- [ ] **Step 5: Commit** "Type values into HD rings and reset them with Alt-click".

### Task 3: Envelope numbers and AMOUNT

**Files:**
- Modify: `crates/plugin/src/native_ui/page_amp.rs` (`Drag`, `drag_value`, `big_value`, `readout`)
- Modify: `crates/plugin/src/native_ui/kit.rs` (`amount_slider`)

**Interfaces:**
- `Drag` gains `pub double_clicked: bool`. `drag_value` resets on `typed::alt_clicked`, not on a
  double-click. `big_value` and `readout` open `typed::entry` over the drawn numeral on
  `double_clicked`, with labels as they draw them.
- `amount_slider` opens the field over its `NN%` text on a double-click of that text, with labels
  `0..=100` as plain numbers; Alt-click resets to `default`.

- [ ] **Step 1: Write failing tests**: in `page_amp` tests `typing_an_envelope_number_sets_it`
  (`readout` with range `(-63, 63)`, type `"-12"` → `Some(-12)`) and
  `alt_click_resets_an_envelope_number`; in kit tests `typing_the_amount_sets_a_percentage` (type
  `"35%"` → value `0.35`) and `alt_click_resets_the_amount` (→ `AMOUNT_DEFAULT`).
- [ ] **Step 2: Run** `cargo test --lib native_ui` — the new tests fail.
- [ ] **Step 3: Implement** per the Interfaces block.
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** "Type envelope numbers and the random amount".

### Task 4: Alt-click returns to the loaded patch

**Files:**
- Modify: `crates/plugin/src/native_ui/mod.rs` (`NativeUiState`, `sync_from_engine_at`, `reset`)
- Modify: `crates/plugin/src/native_ui/card/mod.rs` (`CardUiState`, `sync_from_engine_at`,
  `program_change`, `reset`, `ring`)
- Modify: the V-Synth `RingSpec` sites from Task 2 and the envelope calls in `page_amp.rs`

**Interfaces:**
- `NativeUiState` gains `reference: Option<SynthState>` and
  `pub(crate) fn stored(&self) -> &SynthState` (the reference, else `local`). The reference is a clone
  of the state adopted when `patch_changed` is true in `sync_from_engine_at`; `reset` clears it.
- `CardUiState` gains `reference: Vec<u8>` and `reference_after: Option<u64>`. `program_change` sets
  `reference_after = Some(self.engine_generation)`. The image adopted on `first`, or the first adopted
  image whose generation is above `reference_after`, becomes `reference`. `card::ring` resets to the
  reference byte at `p.offset` clamped to `p.min..=p.max`, else `p.default`.
- Rule for V-Synth sites: a value that is a field of `SynthState` takes its reset value from the same
  field of `state.stored()`; anything else (MATRIX controller rings, AMOUNT) keeps its default.

- [ ] **Step 1: Write failing tests**: `the_reference_is_the_state_a_patch_loaded_with` (sync patch 3,
  then a settled sync of patch 3 with another value → `stored()` keeps the first state; sync patch 4
  → `stored()` is patch 4's); the card equivalent around `program_change`; and a page-level test in
  the `mod.rs` tests: scroll a HOME E-ring away from its loaded value, Alt-click it → the emitted
  message carries the loaded value.
- [ ] **Step 2: Run** `cargo test --lib native_ui` — the new tests fail.
- [ ] **Step 3: Implement** per the Interfaces block.
- [ ] **Step 4: Run** `cargo test --lib` — all pass.
- [ ] **Step 5: Commit** "Reset HD values with Alt-click to the loaded patch".

### Task 5: Status lines, patch number and wave

**Files:**
- Modify: `crates/plugin/src/native_ui/mod.rs` (`stepper_item`, ZONE, BPM, OCT)
- Modify: `crates/plugin/src/native_ui/card/vc2/mod.rs` (`status_stepper`, ALGO, BPM)
- Modify: `crates/plugin/src/native_ui/page_home.rs` (patch number), `page_osc.rs` (wave name)

**Interfaces:**
- `stepper_item` and `status_stepper` return
  `Stepper { step: i32, end: f32, value: Rect, double_clicked: bool, alt_clicked: bool }`, with the
  value area sensing clicks. Callers open `typed::entry` over `value`.
- Labels and resets: ZONE `Z{:02}` over 0..=15, no reset; OCT `{:+}` over -3..=3, reset +0; ALGO
  `{:02}` of `algo + 1` over 0..=11, no reset; main BPM `{:.1}` of x10 over 200..=2500 and VC-2 BPM
  over `params::TEMPO_RANGE`, reset 1200; patch `{:03}` of `n + 1` over 0..=511 → `select_patch`;
  wave: the name row takes the double-click, labels `"{name} {number as the caption shows it}"`
  (analog over `ANALOG_WAVES`, PCM over 0..=511 with `pcm_name`), and a double-click does not open the
  PCM picker.

- [ ] **Step 1: Write failing page-level tests** in the `mod.rs` tests: `typing_bpm_sets_the_tempo`
  (type `"128.5"` → `local.tempo_x10 == 1285`), `alt_click_resets_bpm_to_120`,
  `typing_a_zone_selects_it` (`"3"` → `active_zone == 2`), `typing_a_patch_number_selects_it` (`"7"`
  → a patch select for 6), `double_clicking_the_wave_name_types_and_opens_no_picker`; in the
  `card/vc2` tests `typing_algo_sets_it` (`"5"` → algorithm 4).
- [ ] **Step 2: Run** `cargo test --lib native_ui` — the new tests fail.
- [ ] **Step 3: Implement** per the Interfaces block.
- [ ] **Step 4: Run** `cargo test --lib` and `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets` — clean.
- [ ] **Step 5: Commit** "Type status-line values, the patch number and the wave".
