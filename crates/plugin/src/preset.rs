//! The preset: the selected patch, the edit buffer and the changed user slots, kept in the
//! `preset` persisted field so that a project reopens on the patch it was saved with.
//!
//! The full capture (`machine-state`, see `state`) is taken only once nothing plays. A synth that
//! plays for a long time, or a host that never stops its transport, can change its patch and never
//! be captured, so a project saved then would reopen on the older patch. The preset closes that
//! gap with a light read of the patch memory (`vxt_engine::StateRequester::request_preset`): the
//! selected patch number, the edit buffer and the user slots, copied between two chunks of audio
//! in well under a millisecond, with no pause and no samples. It is read after each change, even
//! while notes are held, and every full capture also writes it from its own patch part, so it is
//! never older than the delta.
//!
//! The preset is not a substitute for the capture. It holds no engine state, no samples and no
//! disk, so it cannot restore a sound by itself; the capture still does that, once nothing plays.
//! What the preset adds is the patch the user is on.
//!
//! A read is due a second after the last change, or three seconds after the first change not yet
//! read, whichever comes first (see `SavedState::preset_due`). A busy engine is asked again after
//! `BUSY_RETRY`, a failed one after `FAILED_RETRY`. A read that changed the stored preset is read
//! again one tick later, and so on until two reads in a row agree, because a read can land while
//! the OS is halfway through writing a patch. Each read is kept under the rules of a capture (see
//! `Hub::capture_current`): the same work-copy epoch and engine, no reset or host load in progress,
//! no rebuild pending, and only on the V-Synth OS.
//!
//! A host load sets the saved text as it was given and clears the preset first (see
//! `Hub::load_machine_state`), so the text stands until a read replaces it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use nih_plug::params::persist::PersistentField;
use vxt_engine::{CardMode, PatchPart, PresetRead, StateError, WorkCopy};

use crate::hub::Hub;
use crate::state::{BUSY_RETRY, FAILED_RETRY, decode_base64, encode_base64};

/// How long a preset read may wait for the engine. The copy takes well under a millisecond, so a
/// read that waits this long is stalled. Only the refresher waits for it, never a host callback.
pub(crate) const PRESET_TIMEOUT: Duration = Duration::from_millis(500);

/// A preset apply in progress: what it has to write and where it stands. Nothing sets it yet.
#[allow(dead_code, reason = "the preset apply that fills it comes in a later change")]
pub(crate) struct Pending;

/// The preset's state, kept by the hub. The text is the field's saved text; `current` is the same
/// preset decoded, once a read or a set gave one.
#[derive(Default)]
pub(crate) struct PresetState {
    /// The text the field saves; shared, so a save takes it without copying.
    text: Mutex<Arc<String>>,
    /// The preset as a copy record (no samples), or `None` when there is none or it did not decode.
    current: Mutex<Option<WorkCopy>>,
    /// Set when the last read changed the stored preset: the next read confirms it.
    confirm: AtomicBool,
    /// The patch inputs at which a preset apply last wrote the machine; a read is not kept until
    /// another input comes (see `Hub::keep_preset`).
    frozen: Mutex<Option<u64>>,
    /// When the engine last answered busy, and when a read last failed.
    last_busy: Mutex<Option<Instant>>,
    last_failed: Mutex<Option<Instant>>,
    /// The apply that is still to write the machine, if any.
    #[allow(dead_code, reason = "the preset apply that fills it comes in a later change")]
    pending: Mutex<Option<Pending>>,
    /// What a finished apply moved, as the epoch it moved at and the sample numbers it moved.
    #[allow(dead_code, reason = "the preset apply that fills it comes in a later change")]
    moved: Mutex<Option<(u64, BTreeMap<u16, u16>)>>,
    /// The engine's answer to every read, instead of a ready engine (tests only).
    #[cfg(test)]
    pub(crate) stand_in: Mutex<Option<Result<Option<PresetRead>, StateError>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PresetState {
    /// The saved text (empty for no preset). Only clones a pointer.
    pub(crate) fn text(&self) -> Arc<String> {
        Arc::clone(&lock(&self.text))
    }

    /// No preset: empty text, nothing decoded, no apply pending or frozen, and nothing to confirm.
    /// Locked in the order `current`, `text`, `frozen`, `pending`, as every other user takes them.
    pub(crate) fn clear(&self) {
        let mut current = lock(&self.current);
        let mut text = lock(&self.text);
        let mut frozen = lock(&self.frozen);
        let mut pending = lock(&self.pending);
        *current = None;
        *text = Arc::default();
        *frozen = None;
        *pending = None;
        self.confirm.store(false, Ordering::Relaxed);
    }
}

/// The preset of a patch part: the selected patch, the edit buffer, its edited mark and the
/// changed user slots. Its samples are left out, and it is not pinned: a read does not look at
/// samples, and nothing is rebuilt from a preset.
pub(crate) fn preset_from_part(part: &PatchPart) -> WorkCopy {
    WorkCopy {
        current_patch: part.current_patch,
        edit_buffer: part.edit_buffer,
        edited: part.edited,
        project_saved: false,
        pinned: false,
        slots: part.slots.clone(),
        samples: Vec::new(),
    }
}

/// Whether two presets hold the same patch work: the selected patch, the whole edit buffer and
/// the changed slots. The edited mark is not compared, so a read that differs only in it does not
/// ask for a confirming read.
pub(crate) fn same_preset(a: &WorkCopy, b: &WorkCopy) -> bool {
    a.current_patch == b.current_patch && a.edit_buffer == b.edit_buffer && a.slots == b.slots
}

/// The persisted `preset` field: base64 text of the preset (empty for none). See the module docs.
pub struct PresetField {
    hub: Arc<Hub>,
}

impl PresetField {
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }
}

impl PersistentField<'_, String> for PresetField {
    fn set(&self, text: String) {
        let state = &self.hub.preset;
        if text.trim().is_empty() {
            state.clear();
            return;
        }
        // Kept as the host gave it, whether or not it decodes: an unreadable preset is saved again
        // as it is, and only ignored here.
        let decoded = decode_base64(&text)
            .and_then(|bytes| WorkCopy::decode(&bytes).map_err(|e| e.to_string()));
        let mut current = lock(&state.current);
        match decoded {
            Ok(copy) => *current = Some(copy),
            Err(error) => {
                *current = None;
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: the saved preset is unreadable ({error}); kept");
                }
            }
        }
        *lock(&state.text) = Arc::new(text);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        // Never waits: the text was encoded by the refresher, or kept as the host gave it.
        let text = self.hub.preset.text();
        f(&text)
    }
}

impl Hub {
    /// Whether a preset apply is still to write the machine. None runs yet, so this is `false`.
    fn preset_apply_pending(&self) -> bool {
        lock(&self.preset.pending).is_some()
    }

    /// Keep `part`, read at the work copy's `epoch` from the engine of `generation`, as the
    /// preset. Nothing is kept unless the same rules as a capture hold (see
    /// [`Hub::capture_current`]), the engine runs the V-Synth OS, and no preset apply is pending.
    /// A part an apply has just written, and no patch input has come since (`frozen`), is not
    /// kept either. Returns whether the stored preset changed.
    pub(crate) fn keep_preset(&self, part: &PatchPart, epoch: u64, generation: u64) -> bool {
        if self.preset_apply_pending()
            || self.engine_card() != Some(CardMode::VSynth)
            || !self.capture_current(epoch, generation)
        {
            return false;
        }
        let inputs = self.saved.patch_inputs();
        let copy = preset_from_part(part);
        let text = encode_base64(&copy.encode());
        let state = &self.preset;
        // Under the locks the preset is stored with, and the epoch checked again under them: a
        // clear or a host load since `epoch` keeps nothing (its clear takes the same locks).
        let mut current = lock(&state.current);
        let mut saved = lock(&state.text);
        let mut frozen = lock(&state.frozen);
        if self.work.epoch() != epoch || *frozen == Some(inputs) {
            return false;
        }
        *frozen = None;
        let changed = current.as_ref().is_none_or(|old| !same_preset(old, &copy));
        *current = Some(copy);
        *saved = Arc::new(text);
        changed
    }

    /// One preset read, on the refresher and never while parked. Asked when a change is due
    /// ([`SavedState::preset_due`](crate::state::SavedState::preset_due)) or when the last read
    /// changed the preset (to confirm it on the next tick). A read is kept by
    /// [`Hub::keep_preset`]. Busy and failed answers hold the next read back for `BUSY_RETRY` and
    /// `FAILED_RETRY`, and a failed read's change stays due.
    pub(crate) fn read_preset(&self, now: Instant) {
        let state = &self.preset;
        // A busy or failed answer holds the next read back for its retry time.
        let within = |at: &Mutex<Option<Instant>>, wait: Duration| {
            lock(at).is_some_and(|at| now.saturating_duration_since(at) < wait)
        };
        if within(&state.last_busy, BUSY_RETRY) || within(&state.last_failed, FAILED_RETRY) {
            return;
        }
        let due = self.saved.preset_due(now);
        if !due && !state.confirm.load(Ordering::Relaxed) {
            return;
        }
        // The refresh turn: a capture and a preset read never ask the engine at once.
        let _turn = self.saved.hold_turn();
        // Taken only once the read is asked, so a read held back keeps its change due.
        let taken = if due { self.saved.begin_preset_read() } else { 0 };
        let epoch = self.work.epoch();
        let Some((answer, generation)) = self.ask_preset() else {
            self.saved.preset_read_failed(taken);
            return;
        };
        match answer {
            Ok(Some(read)) => {
                let changed = self.keep_preset(&read.part, epoch, generation);
                state.confirm.store(changed, Ordering::Relaxed);
            }
            // No preset to confirm (not the V-Synth OS): later ticks ask only when a change is due.
            Ok(None) => state.confirm.store(false, Ordering::Relaxed),
            Err(StateError::Busy) => {
                *lock(&state.last_busy) = Some(now);
                self.saved.preset_read_failed(taken);
            }
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: no preset read ({e}); the last one is kept");
                }
                *lock(&state.last_failed) = Some(now);
                self.saved.preset_read_failed(taken);
            }
        }
    }

    /// The engine's answer to a preset read, with the generation of the engine asked. `None` when
    /// no engine is ready.
    fn ask_preset(&self) -> Option<(Result<Option<PresetRead>, StateError>, u64)> {
        #[cfg(test)]
        if let Some(answer) = lock(&self.preset.stand_in).clone() {
            return Some((answer, self.generation()));
        }
        let (requester, generation) = self.ready_requester()?;
        Some((requester.request_preset(PRESET_TIMEOUT), generation))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use vxt_engine::p00::BODY_LEN;

    use super::*;
    use crate::hub::tests::MISSING;
    use crate::state::{Change, MachineState, SETTLE};

    fn part(current_patch: u16, edit: u8, slots: Vec<(u16, [u8; BODY_LEN])>) -> PatchPart {
        PatchPart {
            current_patch,
            edit_buffer: [edit; BODY_LEN],
            edited: true,
            project_saved: false,
            slots,
            samples: Vec::new(),
        }
    }

    fn read(part: PatchPart) -> PresetRead {
        PresetRead { part, boot_slots: Vec::new(), copy: Duration::ZERO }
    }

    /// A hub whose engine runs the V-Synth OS. The engine never boots (its package is missing),
    /// so reads are answered by `stand_in` and the card is what the engine was started with.
    fn vsynth_hub() -> Arc<Hub> {
        let hub = Arc::new(Hub::new());
        hub.ensure_package_and_card(Path::new(MISSING), CardMode::VSynth);
        hub
    }

    fn answer(hub: &Hub, answer: Result<Option<PresetRead>, StateError>) {
        *lock(&hub.preset.stand_in) = Some(answer);
    }

    fn decoded(text: &str) -> WorkCopy {
        WorkCopy::decode(&decode_base64(text).expect("base64")).expect("a preset record")
    }

    fn stored(hub: &Hub) -> WorkCopy {
        decoded(&hub.preset.text())
    }

    /// A change while a note is held and the synth plays: the read still happens, a settle after
    /// the change, and the text is the selected patch read.
    #[test]
    fn a_change_while_notes_play_is_read_into_the_preset() {
        let hub = vsynth_hub();
        hub.saved.note_midi(&[0x90, 60, 100]);
        hub.saved.note_midi(&[0xC0, 7]);
        assert_eq!(hub.saved.held_notes(), 1, "a note is held");
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        hub.read_preset(Instant::now() + SETTLE);
        assert_eq!(stored(&hub).current_patch, 7);
    }

    /// A read that changes the preset is confirmed by a second read one tick later: the identical
    /// second read clears the confirmation and leaves the text as it is.
    #[test]
    fn a_differing_read_is_confirmed_on_the_next_tick() {
        let hub = vsynth_hub();
        hub.saved.note_change(Change::Edit);
        let due = Instant::now() + SETTLE;
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        hub.read_preset(due);
        assert!(hub.preset.confirm.load(Ordering::Relaxed), "a changed read is confirmed");
        let first = hub.preset.text();
        hub.read_preset(due + Duration::from_millis(500));
        assert!(!hub.preset.confirm.load(Ordering::Relaxed), "an identical read agrees");
        assert_eq!(*hub.preset.text(), *first, "the text is unchanged");
    }

    /// An engine that has no preset ends a confirmation: no further read is asked for it, until a
    /// change is due.
    #[test]
    fn a_read_without_a_preset_ends_the_confirmation() {
        let hub = vsynth_hub();
        hub.saved.note_change(Change::Edit);
        let due = Instant::now() + SETTLE;
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        hub.read_preset(due);
        answer(&hub, Ok(None));
        hub.read_preset(due + Duration::from_millis(500));
        assert!(!hub.preset.confirm.load(Ordering::Relaxed), "no preset, nothing to confirm");
        answer(&hub, Ok(Some(read(part(9, 4, Vec::new())))));
        hub.read_preset(due + Duration::from_secs(2));
        assert_eq!(stored(&hub).current_patch, 7, "no read is asked for while nothing is due");
    }

    /// A busy engine is not asked again before `BUSY_RETRY`; after it, the change is read.
    #[test]
    fn a_busy_engine_is_asked_again_after_busy_retry() {
        let hub = vsynth_hub();
        hub.saved.note_change(Change::Patch);
        let due = Instant::now() + SETTLE;
        answer(&hub, Err(StateError::Busy));
        hub.read_preset(due);
        answer(&hub, Ok(Some(read(part(7, 4, Vec::new())))));
        hub.read_preset(due + Duration::from_secs(1));
        assert!(hub.preset.text().is_empty(), "not asked again before the retry");
        hub.read_preset(due + BUSY_RETRY);
        assert_eq!(stored(&hub).current_patch, 7, "asked again after the retry");
    }

    /// A full capture also writes the preset, from the patch part it read.
    #[test]
    fn a_full_capture_also_writes_the_preset() {
        let hub = vsynth_hub();
        let patch = part(9, 3, vec![(16, [5; BODY_LEN])]);
        let epoch = hub.work.epoch();
        let generation = hub.generation();
        assert!(hub.keep_capture(&[1, 2, 3], Some(&patch), epoch, generation));
        assert_eq!(*lock(&hub.preset.current), Some(preset_from_part(&patch)));
    }

    /// A host load of a new machine state clears the preset: the saved text is empty again.
    #[test]
    fn a_new_host_state_clears_the_preset() {
        let hub = Arc::new(Hub::new());
        hub.set_package(Path::new(MISSING));
        let text = encode_base64(&preset_from_part(&part(7, 4, Vec::new())).encode());
        PresetField::new(Arc::clone(&hub)).set(text);
        assert!(!hub.preset.text().is_empty(), "the preset is set");
        MachineState::new(Arc::clone(&hub)).set(encode_base64(&[7u8; 32]));
        assert!(hub.preset.text().is_empty(), "the new state clears it");
        assert!(lock(&hub.preset.current).is_none());
    }

    /// Text that does not decode is kept as the host gave it and ignored.
    #[test]
    fn unreadable_preset_text_is_kept_and_ignored() {
        let hub = Arc::new(Hub::new());
        let field = PresetField::new(Arc::clone(&hub));
        field.set("@@not base64".to_owned());
        assert_eq!(field.map(String::clone), "@@not base64");
        assert!(lock(&hub.preset.current).is_none());
    }

    /// The text the host gives is the text it reads back, and it decodes to the same preset.
    #[test]
    fn the_preset_field_round_trips() {
        let hub = Arc::new(Hub::new());
        let copy = preset_from_part(&part(7, 4, vec![(16, [5; BODY_LEN])]));
        let text = encode_base64(&copy.encode());
        let field = PresetField::new(Arc::clone(&hub));
        field.set(text.clone());
        assert_eq!(field.map(String::clone), text);
        assert_eq!(*lock(&hub.preset.current), Some(copy));
    }
}
