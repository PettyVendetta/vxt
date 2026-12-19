# ANALYZER page in the HD skin

## Intent

A player checks their mix while playing: what the plugin outputs, its spectrum, its levels, its
waveform and its stereo image, without leaving the plugin. It also looks good in demo recordings,
which is where the idea came from. Accuracy of what it shows comes first, the look second.

Two references, both kept outside the repo:
- **Look and layout:** the K5000RS ANALYZER page the user supplied
  (`/private/tmp/claude-502/s/411482763361/scratchpad/handoff-analyzer/reference-k5000rs-analyzer.png`).
  Its 4:3 page matches the HD screen's 640 × 480, so the layout follows it closely. Ours should look
  similar.
- **Signal processing:** the Bluebox analyzer overlay (`analyzer-handoff/HANDOFF.md` and `render.py`
  in the same folder).

## Goals

- A new page, ANALYZER, in the HD navigation line of every HD editor: V-Synth, VC-1 and VC-2, in both
  the instrument and the VXT Emulator FX plugin. It sits last among the pages, before SETUP.
- It shows the plugin's final output: the audio the host receives, after the output level and mute.
- Contents, top to bottom, as in the reference:
  - **Control row:** tabs `1/3-OCT` and `FFT` (active one underlined in the accent); input choice
    `IN` `L+R` `L` `R` (which signal the spectrum, the bands and the scope show; the meters always
    show both); `SR 44.1K` (the host's rate); a `RESET PEAKS` button (clears the peak-hold line, the
    band holds and the meters' peak dots); a `LIVE` pill (a click freezes the display, the dot goes
    hollow; another click goes live again from the newest audio).
  - **Title and subtitle:** `SPECTRUM`, then `FFT 4096 · HANN · RMS -31.4 DB · PEAK -17.1` with live
    values (`1/3-OCT · RMS … · PEAK …` on the bands tab).
  - **Spectrum box:** dotted grid, dB labels −6, −24, −48, −72 inside the left edge, frequency labels
    `20 HZ 50 100 200 500 1K 2K 5K 10K 20K` under it, on a log axis over −84 to −6 dB. FFT tab: a 2 pt
    curve with a faint fill, a dim peak-hold line, and a dashed marker on the strongest point between
    40 Hz and 12 kHz with its frequency above the box in the accent. 1/3-OCT tab: 31 bars, 20 Hz–20 kHz,
    from real 1/3-octave band filters run on the editor's copy of the audio, so the low bands are as
    accurate as the high ones (user's choice), each with a peak-hold tick and the same rise, fall and
    hold rates as the curve.
  - **Meters:** L and R full width, each a thin track with a thick RMS fill, a peak dot that turns to
    the accent above −6 dB, and its RMS at the right (`-29.8 DB`); ticks −60, −40, −24, −12, −6, 0
    below, on the handoff's 1.6-exponent scale.
  - **Oscilloscope:** a divider, `OSCILLOSCOPE` with the span at the right (`14.5 MS`), a framed box
    with a dotted grid, centre line, trace and an accent trigger dot.
  - **Footer:** `TRIG` `RISE` `FALL` (trigger edge, selectable), `PHASE` as a bar from −1 to +1 filled
    from the centre to the correlation, then `L -29.8`, `R -31.3`, `CORR +0.77`.
- Signal processing as in the handoff, with its per-frame rates turned into rates per second (the HD
  editor repaints about 30 times a second, not 60): spectrum rise 65 % and fall 18 % per 1/60 s,
  peak hold −0.35 dB per 1/60 s, meter RMS release 12 % per 1/60 s, peak dot −0.4 dB per 1/60 s,
  subtitle RMS over 200 ms smoothed 0.9/0.1, correlation over 200 ms smoothed 0.92/0.08, ±1/7-octave
  power averaging over 220 points, +3 dB/octave tilt (FFT only; band levels need none), 7-point
  smoothing, scope trigger on a 24-tap low-passed copy, 9-tap trace smoothing, scope scale floor 0.25
  decaying 3 % per 1/60 s.
- Peaks are exact: every output sample is seen, none is skipped between frames.

## Non-goals

- The video overlay itself (fades, masks, Resolve placement, ProRes): that stays a Bluebox tool.
- Analyzing the input, or a chosen part of the signal chain.
- Settings beyond the reference's controls (no FFT size, range or slope choices).
- Saving the page's choices (tab, input, trigger edge) with the project.
- The XT (LCD) skin.

## Anti-goals

- Anything that changes playback: no locks, waits or allocation on the audio thread, and no extra
  work there while the page is not shown or is frozen.
- Numbers that look right but are not: a stall must never show stale or invented values as live.
- Logging in release builds.

## Constraints

- The audio thread already runs under `assert_process_allocs`.
- New dependency: `rustfft` (chosen by the user).
- Colours and fonts from the HD theme (`native_ui/theme.rs`), my call: the reference is dark ink on
  light grey with a red accent; the HD skin is light ink on near-black with its orange accent, so
  each reference role maps to the HD theme's role (ink, secondary ink, muted ink, hairlines, grid,
  accent). Shapes, weights, spacing and letter-spaced mono labels follow the reference.
- The page body is the HD screen's body (about 592 × 400 points under the status line and above the
  navigation line); the reference's status and navigation lines are the HD skin's own.

## Approaches

- **A copy buffer, analysis in the editor (chosen).** The audio thread copies each output block into
  a fixed buffer of about 1.4 s without waiting or allocating, and only while the page is shown. Each
  frame the editor reads every sample since its last frame and does all the analysis.
- Meters computed on the audio thread, the spectrum in the editor: meters would run even while the
  editor stalls, at the price of steady per-sample work during all playback. Not needed: the copy
  buffer already gives exact peaks.
- A hand-written FFT instead of `rustfft`: no new dependency, more code to own. Not chosen.

## Decided

- **Copy buffer:** single writer (the audio thread), single reader (the editor), fixed size of at
  least 1.4 s at the highest supported sample rate, stereo `f32`. The editor turns copying on while the
  ANALYZER page is shown and live, and off when it leaves the page, freezes it or the editor closes.
- **Sample rates (my call):** the FFT size follows the host's rate so a bin stays about 11.7 Hz wide:
  4096 at 44.1/48 kHz, 8192 at 88.2/96 kHz, 16384 at 176.4/192 kHz; the subtitle shows the size in
  use. The copy buffer is sized once, when the plugin is created, for 1.4 s at 192 kHz, so a rate
  change never reallocates it. Windows given in time (meters, RMS, correlation) are converted to
  samples at the current rate. The scope shows 640 samples at 44.1/48 kHz and a whole multiple of 640
  at higher rates (1280 at 96 kHz, 2560 at 192 kHz); its label shows the span in ms. The audio
  thread publishes the rate with the samples; when it changes, the editor restarts its analysis.
- **Which audio the spectrum shows (my call):** the newest FFT-sized window of samples; meters and
  scope are not delayed to match it.
- **Falling behind:** if the editor falls further behind than the buffer holds, it drops what it
  missed, starts again from the newest audio, and the meters' peaks restart from that point.
- **Silence:** while the page is shown and live and no audio arrives, the display decays as the rates
  above say, to the floor.
- **Frozen:** the display holds exactly what it showed; going live restarts from the newest audio.
- **Screenshot before merge (user's requirement):** once built, a screenshot of the page showing real
  audio goes to the user, and nothing merges until they have seen it.
- **Layout** (the body, following the reference):

```
 1/3-OCT  FFT          IN  L+R  L  R      SR 44.1K       [RESET PEAKS]  ( • LIVE )
 SPECTRUM
 FFT 4096 · HANN · RMS -31.4 DB · PEAK -17.1                    2.0K
 ┌────────────────────────────────────────────────────────────────¦───────────┐
 │-6  ·     ·     ·     ·     ·     ·     ·     ·     ·     ·    ¦  ·     ·  │
 │-24                                                             ¦           │
 │-48              _____/‾‾‾‾‾‾‾\______/‾‾‾‾‾\___________/‾‾‾‾‾‾‾‾‾\____      │
 │-72 ____________/                                                   \_/\_  │
 └────────────────────────────────────────────────────────────────────────────┘
 20 HZ   50   100   200    500   1K   2K     5K   10K   20K
 L  ━━━━━━━━━━━━━━━━━━━━━──────────●───────────────────────────────  -29.8 DB
 R  ━━━━━━━━━━━━━━━━━━──────────●──────────────────────────────────  -31.3 DB
    -60        -40               -24          -12      -6        0
 ─────────────────────────────────────────────────────────────────────────────
 OSCILLOSCOPE                                                         14.5 MS
 ┌────────────────────────────────────────────────────────────────────────────┐
 │  ∿∿∿∿∿∿∿●∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿  │
 └────────────────────────────────────────────────────────────────────────────┘
 TRIG  RISE  FALL          PHASE [░░░░░███████░]      L -29.8   R -31.3   CORR +0.77
```

## Left to the builder

- Exact positions and sizes, in the HD theme's fonts, scaled from the reference.
- The copy buffer's form (a ring of atomics, or a lock-free ring), as long as the audio thread never
  waits or allocates.
- Where the analysis state lives (per editor instance).
