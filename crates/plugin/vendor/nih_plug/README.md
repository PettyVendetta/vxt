# nih_plug, vendored

nih-plug's `nih_plug` crate at rev `de421011f41a6d10fc8c7a6084e4f4dee0143683`, with one fix: the CLAP
and VST3 wrappers stop at the number of buses the host passed when they collect auxiliary inputs and
outputs. Upstream compares with `>` (and the VST3 input loop with the output count), so a host that
passes fewer input buses than the layout declares made the wrapper read past the host's bus array
and crash in `process`. The `[workspace]` and `[profile]` sections are removed and
`nih_plug_derive` comes from the same git rev, and `src/lib.rs` starts with `#![allow(warnings)]`, so
its upstream warnings stay capped as they were when the crate came from git. Everything else is unchanged.
