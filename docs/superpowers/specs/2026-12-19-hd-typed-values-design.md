# Typed values in the HD skin

## Intent

A player should be able to set any value in the HD skin exactly by typing it, instead of dragging or
scrolling until it lands. Double-click a value, type, press Enter.

Editing must work the same way as in Bluebox, which has the same UI. The source of truth is the
Bluebox value-entry handout (`HANDOUT.md`, `reference/parse.rs`, `reference/entry.rs`; kept outside
the repo). Where this document and the handout differ, the handout wins, except for the one addition
marked below.

## Gestures: one meaning per gesture

| Gesture | Effect |
|---|---|
| Drag | Adjust (Shift = fine) |
| Scroll | One step |
| Click | The control's own action (open a list, step a chevron) |
| Double-click | Open a text field over the value, with the value selected |
| Alt/Option-click | Reset to the control's default; nothing else (no list opens) |

Double-click never resets. Every double-click reset moves to Alt-click in the same change. Gestures
that aren't about values keep their meaning: the resize grip's double-click still returns to the
default size.

## Goals

Double-click opens typing on every HD value, number or name:

- value rings (E1–E8 on HOME; OSC, FILTER, AMP, FX, MATRIX pages; the VC card pages), word and note
  rings included, and on the value written beside MATRIX's small rings;
- the amp envelope numbers and the FX levels (`page_amp::big_value`, `readout`);
- the AMOUNT slider's `NN%` readout;
- the status line's ZONE, BPM, OCT and the IN/OUT level rings; the VC-2 status line's ALGO and BPM;
- the patch number on HOME;
- names chosen from a list: the OSC wave name, the FX type names, MATRIX sources and destinations. A
  double-click there types a name and leaves the list closed.

Alt-click resets every one of these that has a default: rings, envelope numbers, FX levels, AMOUNT,
BPM (120.0), OCT (+0), IN/OUT (0 dB). ZONE, ALGO, the patch number and the list names have none.

## Non-goals

- Typing in the XT skin. The one XT change is that its INPUT/VOLUME knobs reset on Alt-click instead
  of double-click, because they share their code with HD's IN/OUT rings.
- Segment selectors and on/off switches: every choice is already on screen.
- The sound browser's INTO box: it is already an egui number field you can type into.

## The field (handout §2)

- One shared field, open for one value at a time, kept in egui temp memory as `{ key, text, bad, fresh }`.
- Centred over the value, at least 76 × 30 points, mono 16 pt, centred text, on a foreground layer,
  on the HD page background (`theme::VOID`) so the value underneath is hidden.
- It opens focused with the value's text exactly as displayed, all selected.

| Key / event | Result |
|---|---|
| Enter, text reads | Set the value, close |
| Enter, text doesn't read | Stay open and focused; text red until edited |
| Escape | Close, value unchanged |
| Click elsewhere / focus lost | Close, value unchanged |
| Double-click another value | Its field replaces this one |
| Page switched | Closes the next time its control draws |

A typed value is sent once, as one edit: one SysEx (or one Begin/Set/End for IN/OUT and MATRIX
controllers). Nothing is sent while the field is open.

## Reading the text (handout §3)

One rule for every control, by searching the control's own labels; no per-parameter code.

1. Normalise: trim, drop one trailing `%`, collapse whitespace, upper-case. Empty reads nothing.
2. Exact label wins.
3. A number (`+5`, `-12`, `12.6`, `1e2`) is rounded, then matched to labels that are whole numbers,
   nearest first (so out-of-range input clamps), else to the number labels end in (`WAVE 5`, `Z03`),
   nearest first.
4. Otherwise exactly one label starting with the text wins (`tri`). Several or none read nothing.

**Addition (not in the handout):** labels with a decimal point (BPM `128.5`, IN/OUT `-3.0`) compare
with the typed number unrounded.

## Approaches

- **The handout's field and rules (chosen):** one way of editing across the plugins.
- An unframed field the size of the value that set on click-away: the first design here, dropped to
  match Bluebox.
- egui's `DragValue` everywhere: replaces the custom rings and their feel. Ruled out.

## Left to the builder

- Press-to-set handling (handout §4) only if a control turns out to set its value on press; HD's
  sliders and rings move relative to the drag, so none is expected.
- Every hint, tooltip and doc comment that names a gesture is updated (handout §6).
- No logging: the plugin's release builds log nothing.
