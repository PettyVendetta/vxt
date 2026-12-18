# Typed values in the HD skin

## Intent

A player should be able to set any number in the HD skin exactly by typing it, instead of dragging or
scrolling until it lands. Double-click a control that shows a number, type, press Enter.

## Goals

- Double-click opens typing on every HD control that shows a number or a note name:
  - value rings (E1–E8 on HOME; OSC, FILTER, AMP, FX, MATRIX pages; the VC card pages), `kit::value_ring`
    and `kit::value_ring_with`, including the card rings bound through `card::ring`;
  - the amp envelope numbers, `page_amp::drag_value`;
  - the AMOUNT slider, `kit::amount_slider`;
  - the BPM readouts in the main status line (`native_ui/mod.rs`) and the VC-2 status line;
  - the VC-2 ALGO stepper, `card/vc2::status_stepper`;
  - the patch number on HOME (001–512) and the wave number on OSC.
- Alt-click (Option-click on macOS) resets to the default, as in Reaper. It replaces today's
  double-click reset on rings, envelope numbers and AMOUNT.

## Non-goals

- The XT skin: panel knobs, VALUE dial and LCD keep working as they do.
- Rings that show words (`Show::Words`, e.g. OFF/ON, wave names): no typing. A double-click does
  nothing there; drag, scroll and Alt-click still work.
- The sound browser's INTO box: it is already an egui number field you can type into.

## Anti-goals

- Nothing may cover a neighbouring control: no pop-ups.
- The HD look must not change while not typing.

## Approaches

- **Edit in place (chosen).** The value text turns into a text field at the same spot, in the same font,
  with the current value selected. One shared helper serves every control.
- Small pop-up field above the control. Uniform and a little simpler, but covers neighbours in dense
  rows (MATRIX, amp envelope) and reads as an add-on. Not chosen.
- egui's `DragValue` everywhere. Least code, but replaces the custom rings and their feel. Ruled out.

## How it works (decided)

- **Where the field sits.** Inside the ring on Large and Small rings; over the number written beside a
  Mini ring on MATRIX; over the number itself for BPM, ALGO, patch and wave.
- **What you type is what the control shows.** Signed values with or without `+`, 1-based numbers as
  shown, note names (`C#2`), percent with or without `%`, BPM with one decimal. The raw value is never
  shown.
- **Reading the text.** Trim spaces and ignore case. A value whose shown text matches exactly wins.
  Otherwise, if the text is a number, take the value whose shown number is nearest. Rings shown by a
  function (`Show::Text`, e.g. `+1.2` or the VC-1 bias notes) follow the same rule.
- **Range.** A number past either end sets that end.
- **Finishing.** Enter or clicking away sets the value. Escape cancels. Text that matches nothing
  leaves the value unchanged.
- **While typing.** Drag and scroll on that control are off; the field takes the keys the way the
  picker filter and patch search fields already do.
- **Writes.** A typed value goes out exactly as a drag to the same value would: same messages, same
  undo and RANDOM rules.

## Left to the builder (my calls, open to correction)

- Alt-click on BPM resets to 120.0. ALGO, patch and wave have no default, so Alt-click does nothing on
  them.
- Note names are accepted as shown (sharps). Flats are not.
- The field's exact styling (underline, cursor colour) follows the HD theme.
- No logging: the plugin's release builds log nothing.
