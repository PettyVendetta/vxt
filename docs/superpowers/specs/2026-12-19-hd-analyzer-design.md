# ANALYZER page in the HD skin

## Intent

A player checks their mix while playing: what the plugin outputs, its spectrum, its levels, its
waveform and its stereo image, without leaving the plugin. It also looks good in demo recordings,
which is where the idea came from: the Bluebox analyzer overlay (`analyzer-handoff/HANDOFF.md` and
`render.py`, kept outside the repo). Accuracy of what it shows comes first; the handoff's look second.

## Goals

- A new page, ANALYZER, in the HD navigation line of every HD editor: V-Synth, VC-1 and VC-2, in both
  the instrument and the VXT Emulator FX plugin. It sits last among the pages, before SETUP.
- It shows the plugin's final output: the audio the host receives, after the output level and mute.
- Contents, as in the handoff:
  - **Spectrum:** 4096-point FFT with a Hann window, 20 Hz–20 kHz on a log axis, −84 to −6 dB. A 2 pt
    curve with a faint fill, a dim peak-hold line, and a dashed marker on the strongest point between
    40 Hz and 12 kHz with its frequency in orange. Two tabs: FFT (the curve) and 1/3-OCT (31 bars,
    20 Hz–20 kHz, from real 1/3-octave band filters run on the editor's copy of the audio, so the low
    bands are as accurate as the high ones; user's choice). Each bar shows its band's level with the
    same rise, fall and peak-hold rates as the curve.
  - **Subtitle:** `FFT 4096 · HANN · +3 DB/OCT · RMS -14.0 DB · PEAK -4.8`, with live values.
  - **Meters:** L and R, each a track with an RMS fill and a peak dot that turns orange above −6 dB;
    ticks at −60, −40, −24, −12, −6, 0 on the handoff's 1.6-exponent scale.
  - **Oscilloscope:** about 13 ms of L+R, triggered on the rising zero crossing, with a centre line and
    an orange trigger dot.
  - **Readouts:** L and R levels, stereo correlation; the header shows the host's sample rate.
- Signal processing as in the handoff, with its per-frame rates turned into rates per second (the HD
  editor repaints about 30 times a second, not 60): spectrum rise 65 % and fall 18 % per 1/60 s,
  peak hold −21 dB/s, meter RMS release 12 % per 1/60 s, peak dot −24 dB/s, subtitle RMS over 200 ms,
  correlation over 200 ms, ±1/7-octave power averaging over 220 points, +3 dB/octave tilt, 7-point
  smoothing, scope trigger on a 24-tap low-passed copy, 9-tap trace smoothing, scope scale floor 0.25
  decaying 3 % per 1/60 s.
- Peaks are exact: every output sample is seen, none is skipped between frames.

## Non-goals

- The video overlay itself (fades, masks, Resolve placement, ProRes): that stays a Bluebox tool.
- Analyzing the input, or a chosen part of the signal chain.
- Settings (FFT size, range, slope): the page has none beyond the two tabs.
- The XT (LCD) skin.

## Anti-goals

- Anything that changes playback: no locks, waits or allocation on the audio thread, and no extra
  work there while the page is not shown.
- Numbers that look right but are not: a stall must never show stale or invented values as live.
- Logging in release builds.

## Constraints

- The audio thread already runs under `assert_process_allocs`.
- New dependency: `rustfft` (chosen by the user).
- Colours and fonts from the HD theme (`native_ui/theme.rs`): VXT's ink, hairlines and orange accent
  stand in for the handoff's Bluebox palette, role for role.
- The HD body is 592 × 400 points, landscape; the handoff's panel is portrait, so the layout is
  rearranged, keeping its sections.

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
  ANALYZER page is shown and off when it leaves the page or the editor closes.
- **Sample rates (my call):** the FFT size follows the host's rate so a bin stays about 11.7 Hz wide:
  4096 at 44.1/48 kHz, 8192 at 88.2/96 kHz, 16384 at 176.4/192 kHz; the subtitle shows the size in
  use. The copy buffer is sized once, when the plugin is created, for 1.4 s at 192 kHz, so a rate
  change never reallocates it. Windows given in time (scope, meters, RMS, correlation) are converted
  to samples at the current rate. The audio thread publishes the rate with the samples; when it
  changes, the editor restarts its analysis.
- **Which audio the spectrum shows (my call):** the newest FFT-sized window of samples; meters and
  scope are not delayed to match it.
- **Falling behind:** if the editor falls further behind than the buffer holds, it drops what it
  missed, starts again from the newest audio, and the meters' peaks restart from that point.
- **Silence:** while the page is shown and no audio arrives (transport stopped, engine loading), the
  display decays as the rates above say, to the floor.
- **Screenshot before merge (user's requirement):** once built, a screenshot of the page showing real
  audio goes to the user, and nothing merges until they have seen it.
- **Layout** (592 × 400, my proposal):

```
 SPECTRUM                                FFT  1/3-OCT        SR 48K
 FFT 4096 · HANN · +3 DB/OCT · RMS -14.0 DB · PEAK -4.8
 ┌──────────────────────────────────────────────────────────────────┐
 │ · · · · · · · · · · · · · · · · ¦ 2.1K · · · · · · · · · · · · · │
 │           ___/\__        _______¦/\___                          │
 │ · · ·__/·       ·\_·__/· · · · ¦ · ·  \__ · · · · · · · · · · · │
 └──────────────────────────────────────────────────────────────────┘
 20 HZ           200             2K                           20K
 L ━━━━━━━━━━━━━━━━━━━━━━━━━●        OSCILLOSCOPE              13 MS
 R ━━━━━━━━━━━━━━━━━━━━━━━●          ∿∿∿∿∿∿∿∿∿∿∿∿●∿∿∿∿∿∿∿∿∿∿∿∿∿∿∿
   -60  -40  -24  -12  -6  0         ─────────────────────────────
 L -11.9        R -12.4        CORR +0.93        TRIG RISE · CH L+R
```

## Left to the builder

- Exact positions and sizes within that layout, in the HD theme's fonts.
- The copy buffer's form (a ring of atomics, or a lock-free ring), as long as the audio thread never
  waits or allocates.
- Where the analysis state lives (per editor instance).
