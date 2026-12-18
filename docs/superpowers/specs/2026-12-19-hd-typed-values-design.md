# Typed values in the HD skin

## Intent

A player should be able to set any value in the HD skin exactly by typing it, instead of dragging or
scrolling until it lands. Double-click a value, type, press Enter.

Editing must work the same way as in Bluebox (zerosize-audio/bluebox, `Cx::entry` and
`table::parse`), which has the same UI. Where this document and Bluebox differ, Bluebox wins, except
for the one addition marked below.

## Goals

- Double-click opens typing on every HD control that shows a value:
  - value rings (E1–E8 on HOME; OSC, FILTER, AMP, FX, MATRIX pages; the VC card pages), including
    rings that show words or note names, `kit::value_ring` and `kit::value_ring_with`, and the card
    rings bound through `card::ring`;
  - the amp envelope numbers, `page_amp::drag_value` (`big_value`, `readout`);
  - the AMOUNT slider, `kit::amount_slider`;
  - the status line's ZONE, BPM and OCT (`native_ui/mod.rs`), and the VC-2 status line's ALGO and BPM;
  - the patch number on HOME (001–512) and the wave number on OSC.
- Alt-click (Option-click on macOS) resets, as in Reaper and Bluebox. It replaces today's
  double-click reset.
  - A patch parameter returns to the value it has in the loaded patch: the state the editor adopted
    when that patch (or card program) loaded.
  - BPM returns to 120.0, AMOUNT to its default, OCT to +0. ZONE, ALGO, the patch number and the wave
    number have no reset.

## Non-goals

- The XT skin: panel knobs, VALUE dial and LCD keep working as they do.
- The sound browser's INTO box: it is already an egui number field you can type into.

## How it works (as in Bluebox)

- **The field.** A small framed text box centred on the value, at least 76 points wide and 30 tall, in
  the mono font, on top of everything, with the value's text selected. One field is open at a time:
  opening another closes the first.
- **Enter** reads the text. If it picks a value, the value is set and the field closes. If it picks
  nothing, the text turns red and the field stays open until the text changes.
- **Escape, or a click elsewhere,** closes the field and leaves the value as it was.
- **Reading the text.** Spaces are collapsed, case is ignored and a trailing `%` is dropped. Then:
  1. text that reads exactly as one of the control's labels picks that value;
  2. a number picks the value whose label is that number (`+5`, `-12`, `40`), else the value whose
     label ends in it (`5` finds `WAVE 5`, `3` finds `Z03`); a number past the ends picks the nearest
     such value;
  3. otherwise text that begins exactly one label picks it (`tri` picks TRI); text that begins
     several labels, or none, picks nothing.
- **Addition for decimals (not in Bluebox, which has none).** Labels with a decimal point (BPM
  `128.5`) compare as decimals in rule 2; Bluebox rounds the typed number to a whole one, which is
  the same for whole-number labels.
- **While typing,** drag and scroll on that control are off, and a double-click on a control whose
  single click opens a list leaves the list closed.
- **Writes.** A typed value goes out exactly as a drag to the same value would: same messages, same
  undo and RANDOM rules.

## Approaches

- **Bluebox's field (chosen):** the same field and rules as Bluebox, for one way of editing across the
  plugins.
- An unframed field exactly the size of the value, closing on bad text and setting on click-away. This
  was the first design here; it was dropped to match Bluebox.
- egui's `DragValue` everywhere. Least code, but replaces the custom rings and their feel. Ruled out.

## Left to the builder

- The field's colours follow the HD theme (`theme`), with Bluebox's red for text that picks nothing.
- No logging: the plugin's release builds log nothing.
