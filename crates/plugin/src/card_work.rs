//! The card work in the plugin state (`card-work`): one saved record per V-Card (VC-1 and VC-2),
//! kept in the project apart from the machine delta, as the work copy is (see `work_copy`).
//!
//! The field text is one line per card, `name=base64`, with the name `vc1` or `vc2`, the lines in
//! name order and joined with `\n`, no trailing newline. A line the store does not own is kept
//! byte-for-byte and sorted by what comes before its `=` (or by the whole line when it has none),
//! so a later version can write names this build does not know and they survive a save.
//!
//! A card's line that does not decode, or decodes to the other card's model, is kept as the host
//! gave it and the card is pinned: the record cannot be read, so the plugin must not write the
//! card's work over it. [`CardWorkState::keep`] refuses a pinned card, and
//! [`CardWorkState::unpin_if_held`] unpins a card only once the machine holds the record it keeps
//! ([`CardWorkState::unpin_record`] also does, for a start whose delta restored).
//! The pin of a card with a record is saved with it (`CardWork::pinned`), so it holds when the
//! project is opened again.
//!
//! The store is only a store: nothing here reads the engine, and the host save never waits for it.
//! The text is cached and rebuilt whenever a line changes.
//!
//! **Restore.** A card engine's start may write the card's record back into it (see
//! [`Hub::card_started`]): a V-Card switch to the card does, and so does a start for the host that
//! did not use its delta (`RestoreReport::Fresh`, or none was given). A start whose delta restored
//! does not: that machine is the truth, so the record is unpinned and the next read replaces it.
//! Until a restore has answered, no capture of the machine is kept either (see
//! `Hub::capture_current`): a save in between keeps the delta from before, so a reopen does not
//! restore the fresh card's delta and skip the record. The decision is made
//! on the refresher once the engine is ready ([`Hub::tend_card_restore`]); it pins the record and
//! sends `FlowRequest::RestoreCard`, which the engine runs under the load mute. Whatever the answer,
//! the record stays pinned until a later read holds it, so a restore that did not finish never lets
//! a fresh card's read replace the saved work. Until the restore has answered, no read is taken of
//! the card. The editor's SETUP shows what happened ([`Hub::restore_note`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nih_plug::params::persist::PersistentField;
use vxt_engine::card_sysex::Model;
use vxt_engine::disk::DiskError;
#[cfg(not(test))]
use vxt_engine::flow::FlowRequest;
use vxt_engine::flow::{FlowReply, FlowResult};
use vxt_engine::{CardImage, CardMode, CardRead, CardWork, RestoreReport, StateError};

use crate::hub::{EngineView, Hub, Owner, Start};
use crate::preset::PRESET_TIMEOUT;
use crate::state::{BUSY_RETRY, FAILED_RETRY, decode_base64, encode_base64};
use crate::work_copy::LOAD_FIELDS;

/// The cards that keep a record: the card, the name of its line in the field text, and the model
/// its record must be. The index into this table is the slot the store keeps the card's state in.
const CARDS: [(CardMode, &str, Model); 2] = [
    (CardMode::Vc1, "vc1", Model::Vc1),
    (CardMode::Vc2, "vc2", Model::Vc2),
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The slot of `card` in [`CARDS`], or `None` for a card that keeps no record (the V-Synth).
fn slot_of(card: CardMode) -> Option<usize> {
    CARDS.iter().position(|&(c, _, _)| c == card)
}

/// One line of the saved text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Line {
    /// What the line sorts by: the text before its `=`, or the whole line when it has none.
    key: String,
    /// The line as saved.
    text: String,
    /// The slot of the card whose line this is; `None` for a line the store does not own.
    card: Option<usize>,
}

/// The store's contents. Its lines are kept in key order, and `text` is their join.
#[derive(Debug, Default)]
struct Inner {
    /// The lines, in key order (a stable sort, so equal keys keep the order the host gave them).
    lines: Vec<Line>,
    /// The saved text: the lines joined with `\n`. Rebuilt by [`Inner::rebuild`].
    text: String,
    /// The decoded record of each card, by slot.
    records: [Option<CardWork>; 2],
    /// Whether each card is pinned, by slot.
    pinned: [bool; 2],
}

impl Inner {
    /// Sort the lines by key and rebuild the text from them.
    fn rebuild(&mut self) {
        self.lines.sort_by(|a, b| a.key.cmp(&b.key));
        self.text = self
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }

    /// Write the line of the card in `slot` from its record, as `name=base64`, in place of the line
    /// it has or as a new one. Nothing happens for a card with no record.
    fn write_line(&mut self, slot: usize) {
        let Some(record) = &self.records[slot] else { return };
        let name = CARDS[slot].1;
        let text = format!("{name}={}", encode_base64(&record.encode()));
        match self.lines.iter_mut().find(|l| l.card == Some(slot)) {
            Some(line) => line.text = text,
            None => self.lines.push(Line {
                key: name.to_owned(),
                text,
                card: Some(slot),
            }),
        }
        self.rebuild();
    }

    /// The store the host's text gives: each card's line that decodes to the card's model sets
    /// its record, and any other line of a card pins it. The first line of a card is the card's;
    /// a later line with the same name is kept as a line the store does not own.
    fn from_host(text: &str) -> Self {
        let mut inner = Self::default();
        if text.is_empty() {
            return inner;
        }
        for line in text.split('\n') {
            let card = line.split_once('=').and_then(|(name, value)| {
                let slot = CARDS.iter().position(|&(_, n, _)| n == name)?;
                if inner.lines.iter().any(|l| l.card == Some(slot)) {
                    return None;
                }
                let model = CARDS[slot].2;
                match decode_record(value, model) {
                    Some(work) => {
                        inner.pinned[slot] = work.pinned;
                        inner.records[slot] = Some(work);
                    }
                    None => inner.pinned[slot] = true,
                }
                Some(slot)
            });
            let key = line.split_once('=').map_or(line, |(name, _)| name);
            inner.lines.push(Line {
                key: key.to_owned(),
                text: line.to_owned(),
                card,
            });
        }
        inner.rebuild();
        inner
    }
}

/// The record a card's line holds, when its value decodes to a record of `model`.
fn decode_record(value: &str, model: Model) -> Option<CardWork> {
    let bytes = decode_base64(value).ok()?;
    CardWork::decode(&bytes)
        .ok()
        .filter(|work| work.model == model)
}

/// The card work the hub holds: one record and one pin per card, and the saved text they make.
#[derive(Default)]
pub struct CardWorkState {
    inner: Mutex<Inner>,
    /// When the host last set the field, for the host load that follows (see
    /// [`CardWorkState::settle_host_load`]).
    set_at: Mutex<Option<Instant>>,
}

impl CardWorkState {
    /// The saved text: one `name=base64` line per card that has one, in name order. Never waits
    /// on the engine.
    #[must_use]
    pub fn text(&self) -> String {
        lock(&self.inner).text.clone()
    }

    /// Replace everything with the store the host's text gives (see [`Inner::from_host`]). Empty
    /// text clears every record and pin. Noted as set for the host load it belongs to.
    pub fn set_from_host(&self, text: &str) {
        *lock(&self.inner) = Inner::from_host(text);
        *lock(&self.set_at) = Some(Instant::now());
    }

    /// A host load's `machine-state` is being set at `now`. The host sets a state's fields in key
    /// order, in one call, so a project that has a `card-work` field set it just before (within
    /// [`LOAD_FIELDS`]). When it did not, the project has none, and the store is cleared (records,
    /// pins and lines it does not own): the records of the project before must not be restored
    /// into this one. Called before the load starts its engine, so the restore decision of that
    /// start sees the cleared store. The note is taken either way: each load is decided once.
    pub(crate) fn settle_host_load(&self, now: Instant) {
        let set = lock(&self.set_at).take();
        if set.is_none_or(|at| now.saturating_duration_since(at) >= LOAD_FIELDS) {
            *lock(&self.inner) = Inner::default();
        }
    }

    /// The decoded record of `card`, if it has one. `None` for the V-Synth, which keeps none.
    #[must_use]
    pub fn record(&self, card: CardMode) -> Option<CardWork> {
        let slot = slot_of(card)?;
        lock(&self.inner).records[slot].clone()
    }

    /// Whether `card` has a decoded record (without copying it, as [`record`](Self::record) does).
    #[must_use]
    pub fn has_record(&self, card: CardMode) -> bool {
        slot_of(card).is_some_and(|slot| lock(&self.inner).records[slot].is_some())
    }

    /// Keep `read` as the record of `card` and write its line. Returns `false`, changing nothing,
    /// when `card` keeps no record, when `read` is another card's, or while the card is pinned:
    /// a pinned card's line is what the host gave, and it is not replaced.
    pub fn keep(&self, card: CardMode, read: CardWork) -> bool {
        let Some(slot) = slot_of(card) else {
            return false;
        };
        if read.model != CARDS[slot].2 {
            return false;
        }
        let mut inner = lock(&self.inner);
        if inner.pinned[slot] {
            return false;
        }
        inner.records[slot] = Some(CardWork { pinned: false, ..read });
        inner.write_line(slot);
        true
    }

    /// Pin `card`: [`keep`](Self::keep) changes nothing for it until [`unpin_if_held`](Self::unpin_if_held)
    /// unpins it. A card with a record has its line written again with the record marked pinned
    /// (once: a record marked already is left as it is), so the pin holds in the saved project. A
    /// card whose line did not decode keeps the line as the host gave it. Nothing happens for a card
    /// that keeps no record. Encodes the record: on the refresher, never on a host callback.
    pub fn pin(&self, card: CardMode) {
        let Some(slot) = slot_of(card) else { return };
        let mut inner = lock(&self.inner);
        inner.pinned[slot] = true;
        if let Some(record) = inner.records[slot].as_mut().filter(|r| !r.pinned) {
            record.pinned = true;
            inner.write_line(slot);
        }
    }

    /// Whether `card` is pinned (see [`pin`](Self::pin)) (tests only).
    #[cfg(test)]
    #[must_use]
    pub fn is_pinned(&self, card: CardMode) -> bool {
        slot_of(card).is_some_and(|slot| lock(&self.inner).pinned[slot])
    }

    /// Unpin `card` when it has a decoded record, and write its line again unmarked: a start whose
    /// delta restored makes the machine the truth (see [`Hub::tend_card_restore_from`]), so the
    /// next read replaces the record. A card whose line did not decode has no record and stays
    /// pinned; so does one with no line.
    pub fn unpin_record(&self, card: CardMode) {
        let Some(slot) = slot_of(card) else { return };
        let mut inner = lock(&self.inner);
        let Some(marked) = inner.records[slot].as_ref().map(|r| r.pinned) else { return };
        inner.pinned[slot] = false;
        if marked {
            if let Some(record) = inner.records[slot].as_mut() {
                record.pinned = false;
            }
            inner.write_line(slot);
        }
    }

    /// Unpin `card` and return `true`, when it has a decoded record that `read` holds (see
    /// [`CardWork::holds`]): the machine has the work the record keeps, so a later keep may replace
    /// it. A record marked pinned has its line written again unmarked. Otherwise the pin stays, and
    /// so does a card whose host line did not decode, which has no record to be held. `read` must be
    /// a read of the card; another card's returns `false`.
    pub fn unpin_if_held(&self, card: CardMode, read: &CardWork) -> bool {
        let Some(slot) = slot_of(card) else {
            return false;
        };
        if read.model != CARDS[slot].2 {
            return false;
        }
        let mut inner = lock(&self.inner);
        let held = inner.records[slot]
            .as_ref()
            .is_some_and(|record| read.holds(record));
        if held {
            inner.pinned[slot] = false;
            if let Some(record) = inner.records[slot].as_mut().filter(|r| r.pinned) {
                record.pinned = false;
                inner.write_line(slot);
            }
        }
        held
    }
}

/// The card read's own bookkeeping, kept by the hub apart from the preset read's, so a busy card
/// read never holds a V-Synth preset read back and the reverse.
#[derive(Default)]
pub(crate) struct CardReadState {
    /// Set when the last read differed from the one before it, or a full capture was kept: the
    /// next read confirms it. Two reads in a row that agree end the run.
    confirm: AtomicBool,
    /// The last read kept, with the generation of the engine it came from.
    last: Mutex<Option<(u64, CardWork)>>,
    /// When the engine last answered busy, and when a read last failed, with the generation of the
    /// engine that answered: only that engine's next read waits for them, so a card switched to is
    /// read as soon as its change is due.
    last_busy: Mutex<Option<(u64, Instant)>>,
    last_failed: Mutex<Option<(u64, Instant)>>,
    /// The engine's answer to every read, instead of a ready engine (tests only).
    #[cfg(test)]
    pub(crate) stand_in: Mutex<Option<Result<Option<CardRead>, StateError>>>,
    /// The card's image, instead of the engine's (tests only).
    #[cfg(test)]
    pub(crate) image: Mutex<Option<CardImage>>,
    /// How many reads were asked of the engine (tests only).
    #[cfg(test)]
    pub(crate) asked: std::sync::atomic::AtomicUsize,
}

/// The least time left for the last read of a card being left ([`Hub::keep_last_card_read`]): with
/// less, the read is not asked.
const LAST_READ_MIN: Duration = Duration::from_millis(50);

/// The SETUP note when the card OS's tables were not where the engine expected them at its start.
const TABLES_NOTE: &str = "VC card work could not be read on this card OS; the saved patches are kept.";

/// The name the editor shows for `card`.
fn card_name(card: CardMode) -> &'static str {
    match card {
        CardMode::Vc1 => "VC-1",
        CardMode::Vc2 => "VC-2",
        CardMode::VSynth => "V-Synth",
    }
}

/// Where the restore of a card's record stands, for the engine of a generation. Each engine start
/// sets it ([`Hub::card_started`]), so it follows the newest engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RestorePhase {
    /// No restore is due.
    #[default]
    Idle,
    /// The engine of `generation` was started on `card` for `why`, and the project held a record
    /// for the card: the decision waits for the engine to be ready, and for its restore report.
    Started { generation: u64, card: CardMode, why: Start },
    /// `FlowRequest::RestoreCard` was sent to the engine of `generation`; its answer is to come.
    Running { generation: u64, card: CardMode },
}

/// The restore of a card's record, kept by the hub: its phase and the note of its outcome, for the
/// engine of a generation.
#[derive(Default)]
pub(crate) struct CardRestoreState {
    phase: Mutex<RestorePhase>,
    note: Mutex<Option<(u64, String)>>,
    /// The records sent to the engine, instead of a `RestoreCard` flow (tests only).
    #[cfg(test)]
    pub(crate) sent: Mutex<Vec<CardWork>>,
}

impl Hub {
    /// The engine of `generation` was started on `card`, for `why`: a restore of the card's record
    /// is armed when the card keeps one, the project holds it, and the start is a V-Card switch or
    /// one for the host (whose report, once ready, says whether its delta restored). Any other
    /// start, and a start on the V-Synth, arms none. A start a newer one has replaced records
    /// nothing, as in [`Hub::work_started`]: checked under the phase's lock, and a start records
    /// only after its generation is bumped.
    pub(crate) fn card_started(&self, generation: u64, card: CardMode, why: Start) {
        let mut phase = lock(&self.card_restore.phase);
        if generation != self.generation() {
            return;
        }
        let armed = matches!(why, Start::Card | Start::Host) && self.card_work.has_record(card);
        *phase = if armed { RestorePhase::Started { generation, card, why } } else { RestorePhase::Idle };
    }

    /// Whether a card's restore is armed or running, its answer still to come. Meanwhile no card
    /// read is taken: the machine does not hold the saved work yet.
    pub(crate) fn card_restore_pending(&self) -> bool {
        *lock(&self.card_restore.phase) != RestorePhase::Idle
    }

    /// The refresher's work on the card's restore, each tick and never while parked: take the
    /// answer of a running restore ([`Hub::finish_card_restore`]), or decide an armed one once its
    /// engine is ready.
    pub(crate) fn tend_card_restore(&self) {
        self.tend_card_restore_from(self.engine_view());
    }

    /// [`Hub::tend_card_restore`] from `view`, one engine's generation, card and report read
    /// together. Only the engine the phase waits for decides. A start for the host whose delta
    /// restored restores nothing: the delta wins, the card's record is unpinned, and the next read
    /// replaces it. Otherwise
    /// the record is pinned and sent as `FlowRequest::RestoreCard`; when it cannot be sent (the
    /// engine went), the restore ends and the record stays pinned.
    pub(crate) fn tend_card_restore_from(&self, view: EngineView) {
        let mut phase = lock(&self.card_restore.phase);
        let (generation, card, why) = match *phase {
            RestorePhase::Idle => return,
            RestorePhase::Running { .. } => {
                drop(phase);
                // The hub's own flows: on a card engine only the restore sends one (the V-Synth
                // rebuild runs on the V-Synth OS), and the answers of each engine are its own.
                if let Some(result) = self.take_flow(Owner::Hub) {
                    self.finish_card_restore(result);
                }
                return;
            }
            RestorePhase::Started { generation, card, why } => (generation, card, why),
        };
        if view.generation != generation {
            return;
        }
        let Some(report) = view.report else { return };
        if view.card != Some(card) {
            *phase = RestorePhase::Idle;
            return;
        }
        if why == Start::Host && report == RestoreReport::Restored {
            // The delta wins: a record saved pinned (a restore that did not finish) is released,
            // so the next read replaces it instead of the record coming back at a later switch.
            *phase = RestorePhase::Idle;
            drop(phase);
            self.card_work.unpin_record(card);
            return;
        }
        // The record as it is now: a host load since the start may have cleared it.
        let Some(record) = self.card_work.record(card) else {
            *phase = RestorePhase::Idle;
            return;
        };
        // The decision pins the record, in the saved text too: a restore that fails, stops part
        // way or never ends leaves it pinned in the project.
        self.card_work.pin(card);
        let record = CardWork { pinned: true, ..record };
        *phase = RestorePhase::Running { generation, card };
        drop(phase);
        if self.send_card_restore(generation, record).is_none() {
            let mut phase = lock(&self.card_restore.phase);
            if *phase == (RestorePhase::Running { generation, card }) {
                *phase = RestorePhase::Idle;
            }
        }
    }

    /// Send `record` as `FlowRequest::RestoreCard` to the engine of `generation`; the generation it
    /// went to, or `None` when that engine is not the one running (see [`Hub::send_flow`]).
    #[cfg(not(test))]
    fn send_card_restore(&self, generation: u64, record: CardWork) -> Option<u64> {
        self.send_flow(Owner::Hub, Some(generation), None, FlowRequest::RestoreCard(Box::new(record)))
    }

    /// [`Hub::send_card_restore`] as the engine would take it, keeping the record (tests only).
    #[cfg(test)]
    fn send_card_restore(&self, generation: u64, record: CardWork) -> Option<u64> {
        lock(&self.card_restore.sent).push(record);
        (self.generation() == generation).then_some(generation)
    }

    /// The restore's answer: whatever it is, the record stays pinned until a later read holds it
    /// (see [`Hub::tend_card_work`]), and the card is read at the next tick to find out. Notes what
    /// happened.
    pub(crate) fn finish_card_restore(&self, result: FlowResult) {
        let (generation, card) = {
            let mut phase = lock(&self.card_restore.phase);
            let RestorePhase::Running { generation, card } = *phase else { return };
            *phase = RestorePhase::Idle;
            (generation, card)
        };
        self.card_read.confirm.store(true, Ordering::Relaxed);
        let name = card_name(card);
        let note = match result {
            Ok(FlowReply::CardRestored(done)) => {
                let patches = if done.entries == 1 { "patch" } else { "patches" };
                format!("Restored the saved {name} patches: {} changed {patches}.", done.entries)
            }
            // The card OS's tables were not verified at the engine's start: the record is the card's.
            Err(DiskError::NotThisCard) => TABLES_NOTE.to_owned(),
            other => {
                let why = match other {
                    Err(e) => e.to_string(),
                    Ok(reply) => format!("unexpected answer {reply:?}"),
                };
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: the {name} card work could not be restored: {why}");
                }
                format!("The saved {name} patches could not be restored ({why}); they are kept.")
            }
        };
        self.note_card_restore(generation, note);
    }

    /// Keep `note` as the card restore's note for the engine of `generation`.
    fn note_card_restore(&self, generation: u64, note: String) {
        *lock(&self.card_restore.note) = Some((generation, note));
    }

    /// The card restore's note for the running engine, if it has one.
    pub(crate) fn card_restore_note(&self) -> Option<String> {
        let generation = self.generation();
        lock(&self.card_restore.note).as_ref().filter(|(g, _)| *g == generation).map(|(_, note)| note.clone())
    }

    /// One card read, on the refresher and never while parked. Asked when the running card is a
    /// V-Card and a read is due ([`SavedState::card_due`](crate::state::SavedState::card_due): the
    /// changes and timing a preset read uses), when the last read differed from the one before it,
    /// or after a full capture was kept. A read is kept as the card's record
    /// ([`CardWorkState::keep`]); a card that is pinned keeps nothing, and is not asked again until
    /// a new change is due. Busy and failed answers hold the next read back for `BUSY_RETRY` and
    /// `FAILED_RETRY`, and the read's change stays due.
    pub(crate) fn tend_card_work(&self, now: Instant) {
        let state = &self.card_read;
        let generation = self.generation();
        let within = |at: &Mutex<Option<(u64, Instant)>>, wait: Duration| {
            lock(at).is_some_and(|(g, at)| g == generation && now.saturating_duration_since(at) < wait)
        };
        if within(&state.last_busy, BUSY_RETRY) || within(&state.last_failed, FAILED_RETRY) {
            return;
        }
        let Some(card) = self.engine_card().filter(|&card| slot_of(card).is_some()) else {
            return;
        };
        let due = self.saved.card_due(now);
        if !due && !state.confirm.load(Ordering::Relaxed) {
            return;
        }
        // A read that would be refused while a rebuild or a host load runs is not asked: its change
        // stays due, and it is read once they are over. So is a read before the card's restore has
        // answered: the machine does not hold the saved work yet.
        if self.rebuild_pending() || self.host_load_starting() || self.card_restore_pending() {
            return;
        }
        // The refresh turn: a capture and a read never ask the engine at once.
        let _turn = self.saved.hold_turn();
        let taken = if due { self.saved.begin_card_read() } else { 0 };
        let epoch = self.work.epoch();
        let Some((answer, generation)) = self.ask_card(PRESET_TIMEOUT) else {
            self.saved.card_read_failed(taken);
            return;
        };
        match answer {
            Ok(Some(read)) => {
                let work = self.with_edit_buffer(card, read.work);
                if self.engine_card() != Some(card) || !self.capture_current(epoch, generation) {
                    // Put back, so the read is due again; confirmed by the next read.
                    state.confirm.store(true, Ordering::Relaxed);
                    self.saved.card_read_failed(taken);
                    return;
                }
                let mut last = lock(&state.last);
                let agrees = last.as_ref().is_some_and(|(g, old)| *g == generation && *old == work);
                *last = Some((generation, work.clone()));
                drop(last);
                // A pinned card keeps nothing and is not read again until something new is due,
                // unless the machine holds its record again (a restore that brought it back).
                self.card_work.unpin_if_held(card, &work);
                let kept = self.card_work.keep(card, work);
                state.confirm.store(kept && !agrees, Ordering::Relaxed);
            }
            // No card to read: the card OS's tables were not where the engine expected them at its
            // start (another package). A record of the card is kept as it is, and pinned.
            Ok(None) => {
                state.confirm.store(false, Ordering::Relaxed);
                *lock(&state.last) = None;
                if self.card_work.has_record(card) {
                    self.card_work.pin(card);
                    self.note_card_restore(generation, TABLES_NOTE.to_owned());
                }
            }
            Err(StateError::Busy) => {
                *lock(&state.last_busy) = Some((generation, now));
                self.saved.card_read_failed(taken);
            }
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: no card read ({e}); the last one is kept");
                }
                *lock(&state.last_failed) = Some((generation, now));
                self.saved.card_read_failed(taken);
            }
        }
    }

    /// A full capture was kept: the card's patch work is read once after it (see
    /// [`Hub::tend_card_work`]). Nothing for a machine that runs no V-Card.
    pub(crate) fn note_card_capture(&self) {
        if self.engine_card().is_some_and(|card| slot_of(card).is_some()) {
            self.card_read.confirm.store(true, Ordering::Relaxed);
        }
    }

    /// Keep one last read of the card the running engine holds, for a switch to another card
    /// ([`Hub::set_card`]): the card's work is kept as of the moment it is left. The editor's
    /// thread calls it, never the audio thread, and it takes no longer than [`PRESET_TIMEOUT`]
    /// altogether, the wait for the refresh turn included. A busy, failed or late answer keeps
    /// nothing, and the switch goes on. Nothing is read when the engine is the V-Synth or has no
    /// requester ready.
    pub(crate) fn keep_last_card_read(&self) {
        let Some(card) = self.engine_card().filter(|&card| slot_of(card).is_some()) else {
            return;
        };
        // A card whose restore has not answered does not hold the saved work: nothing to keep.
        if self.card_restore_pending() {
            return;
        }
        let deadline = Instant::now() + PRESET_TIMEOUT;
        let Some(_turn) = self.saved.hold_turn_until(deadline) else {
            return;
        };
        let epoch = self.work.epoch();
        let left = deadline.saturating_duration_since(Instant::now());
        // Too little time for the engine to reach a chunk boundary: the read would only time out.
        if left < LAST_READ_MIN {
            return;
        }
        let Some((Ok(Some(read)), generation)) = self.ask_card(left) else {
            return;
        };
        let work = self.with_edit_buffer(card, read.work);
        if self.engine_card() == Some(card) && self.capture_current(epoch, generation) {
            self.card_work.unpin_if_held(card, &work);
            let _ = self.card_work.keep(card, work);
        }
    }

    /// The engine's answer to a card read, with the generation of the engine asked. `None` when no
    /// engine is ready.
    fn ask_card(&self, timeout: Duration) -> Option<(Result<Option<CardRead>, StateError>, u64)> {
        #[cfg(test)]
        if let Some(answer) = lock(&self.card_read.stand_in).clone() {
            self.card_read.asked.fetch_add(1, Ordering::Relaxed);
            return Some((answer, self.generation()));
        }
        let (requester, generation) = self.ready_requester()?;
        Some((requester.request_card(timeout), generation))
    }

    /// `work`, with its edit buffer filled from the card's image when the read had none (the VC-2
    /// has none to read): the image must be the card's own and complete (see [`linear_image`]).
    /// Otherwise the edit buffer stays as the read had it.
    fn with_edit_buffer(&self, card: CardMode, mut work: CardWork) -> CardWork {
        if work.edit_buffer.is_some() {
            return work;
        }
        #[cfg(test)]
        let image = lock(&self.card_read.image).clone();
        #[cfg(not(test))]
        let image = self.card_image(0);
        work.edit_buffer = image.filter(|image| image.card() == card).and_then(|image| linear_image(&image, work.model));
        work
    }
}

/// The card's temporary area as the record keeps its edit buffer: a linear image of
/// [`Model::image_len`] bytes, each block's bytes from `image` and the bytes between blocks zero.
/// The VC-2's blocks leave gaps that no `DT1` fills, so the image never holds those bytes; a restore
/// sends the blocks only. `None` until every block has arrived.
fn linear_image(image: &CardImage, model: Model) -> Option<Vec<u8>> {
    let mut bytes = vec![0; model.image_len()];
    for block in model.blocks() {
        bytes[block.offset..block.offset + block.len].copy_from_slice(image.bytes_at(block.offset, block.len)?);
    }
    Some(bytes)
}

/// The `card-work` persisted field: the saved text of [`CardWorkState`].
pub struct CardWorkField {
    hub: Arc<Hub>,
}

impl CardWorkField {
    #[must_use]
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }
}

impl PersistentField<'_, String> for CardWorkField {
    fn set(&self, text: String) {
        self.hub.card_work.set_from_host(&text);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        // Never waits: the text is cached in the store.
        let text = self.hub.card_work.text();
        f(&text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vxt_engine::card_tables::entry_len;

    /// A record of `model` with one changed entry at `index`, filled with `fill`.
    fn record(model: Model, index: u16, fill: u8) -> CardWork {
        CardWork {
            model,
            selected: None,
            edit_buffer: None,
            entries: vec![(index, vec![fill; entry_len(model)])],
            pinned: false,
        }
    }

    /// The field text line for `work`, `name=base64`.
    fn line(name: &str, work: &CardWork) -> String {
        format!("{name}={}", encode_base64(&work.encode()))
    }

    #[test]
    fn missing_field_means_no_records() {
        let state = CardWorkState::default();
        assert_eq!(state.record(CardMode::Vc2), None);
        assert_eq!(state.text(), "");
    }

    #[test]
    fn records_of_other_cards_are_kept_as_given() {
        let vc1 = record(Model::Vc1, 3, 0x11);
        let vc2 = record(Model::Vc2, 7, 0x22);
        let a = line("vc1", &vc1);
        let state = CardWorkState::default();
        state.set_from_host(&format!("{a}\n{}", line("vc2", &vc2)));

        let x = record(Model::Vc2, 9, 0x33);
        assert!(state.keep(CardMode::Vc2, x.clone()));

        let text = state.text();
        let (first, second) = text.split_once('\n').expect("two lines");
        assert_eq!(first, a, "the vc1 line is byte-identical");
        assert_eq!(second, line("vc2", &x));
        assert_eq!(state.record(CardMode::Vc2), Some(x));
    }

    #[test]
    fn undecodable_record_is_kept_and_pinned() {
        let state = CardWorkState::default();
        state.set_from_host("vc2=!!!");
        assert!(!state.keep(CardMode::Vc2, record(Model::Vc2, 1, 0x44)));
        assert_eq!(state.text(), "vc2=!!!");
        assert_eq!(state.record(CardMode::Vc2), None);
    }

    #[test]
    fn model_mismatch_is_kept_and_pinned() {
        let vc1 = record(Model::Vc1, 1, 0x55);
        let state = CardWorkState::default();
        state.set_from_host(&line("vc2", &vc1));
        assert_eq!(
            state.record(CardMode::Vc2),
            None,
            "a VC-1 record is not the VC-2 card's"
        );
        assert!(!state.keep(CardMode::Vc2, record(Model::Vc2, 1, 0x66)));
        assert_eq!(state.text(), line("vc2", &vc1));
    }

    /// A pinned record is not replaced, and its line says it is pinned, so the pin holds when the
    /// project is opened again; a read that holds it unpins it in the line too.
    #[test]
    fn pinned_record_is_not_replaced() {
        let kept = record(Model::Vc2, 2, 0x77);
        let state = CardWorkState::default();
        state.set_from_host(&line("vc2", &kept));
        state.pin(CardMode::Vc2);
        assert!(!state.keep(CardMode::Vc2, record(Model::Vc2, 2, 0x88)));
        let pinned = CardWork { pinned: true, ..kept.clone() };
        assert_eq!(state.record(CardMode::Vc2), Some(pinned.clone()));
        assert_eq!(state.text(), line("vc2", &pinned), "pinned in the saved text");

        let reopened = CardWorkState::default();
        reopened.set_from_host(&state.text());
        assert!(reopened.is_pinned(CardMode::Vc2), "pinned again when the project opens");
        assert!(!reopened.keep(CardMode::Vc2, record(Model::Vc2, 2, 0x88)));
        assert!(reopened.unpin_if_held(CardMode::Vc2, &kept));
        assert_eq!(reopened.text(), line("vc2", &kept), "unpinned in the saved text");
    }

    #[test]
    fn unpin_when_the_machine_holds_the_record() {
        let kept = record(Model::Vc2, 4, 0x99);
        let state = CardWorkState::default();
        state.set_from_host(&line("vc2", &kept));
        state.pin(CardMode::Vc2);

        let elsewhere = record(Model::Vc2, 4, 0xAA);
        assert!(
            !state.unpin_if_held(CardMode::Vc2, &elsewhere),
            "other bytes are not held"
        );
        assert!(
            !state.keep(CardMode::Vc2, record(Model::Vc2, 4, 0xBB)),
            "still pinned"
        );

        let mut machine = kept.clone();
        machine.entries.push((9, vec![0; entry_len(Model::Vc2)]));
        assert!(state.unpin_if_held(CardMode::Vc2, &machine));
        assert!(
            state.keep(CardMode::Vc2, record(Model::Vc2, 5, 0xCC)),
            "unpinned"
        );
    }

    #[test]
    fn undecoded_line_stays_pinned_after_unpin_attempt() {
        let state = CardWorkState::default();
        state.set_from_host("vc2=!!!");
        assert!(!state.unpin_if_held(CardMode::Vc2, &record(Model::Vc2, 1, 0)));
        assert!(!state.keep(CardMode::Vc2, record(Model::Vc2, 1, 0)));
    }

    #[test]
    fn unknown_lines_are_kept_in_name_order() {
        let vc2 = record(Model::Vc2, 1, 0xDD);
        let state = CardWorkState::default();
        state.set_from_host(&format!("zz=1\nvc2={}\nnote", encode_base64(&vc2.encode())));
        assert_eq!(
            state.text(),
            format!("note\nvc2={}\nzz=1", encode_base64(&vc2.encode()))
        );

        assert!(state.keep(CardMode::Vc2, record(Model::Vc2, 2, 0xEE)));
        assert!(
            state.text().ends_with("\nzz=1"),
            "the unknown names stay in order"
        );
        assert!(state.text().starts_with("note\nvc2="));
    }

    #[test]
    fn vsynth_keeps_no_record() {
        let state = CardWorkState::default();
        assert!(!state.keep(CardMode::VSynth, record(Model::Vc1, 0, 0)));
        assert_eq!(state.record(CardMode::VSynth), None);
        state.pin(CardMode::VSynth);
        assert_eq!(state.text(), "");
    }

    #[test]
    fn empty_text_clears_everything() {
        let state = CardWorkState::default();
        state.set_from_host(&line("vc1", &record(Model::Vc1, 0, 1)));
        state.pin(CardMode::Vc1);
        state.set_from_host("");
        assert_eq!(state.text(), "");
        assert_eq!(state.record(CardMode::Vc1), None);
        assert!(
            state.keep(CardMode::Vc1, record(Model::Vc1, 0, 2)),
            "unpinned by the clear"
        );
    }

    // The card read's tests use the test engine pattern of `preset`: the engine never boots (its
    // package is missing), so reads are answered by `stand_in` and the card is the one it started
    // with.

    use std::path::Path;

    use vxt_engine::card_sysex::Dt1;

    use crate::hub::tests::MISSING;
    use crate::state::{Change, SETTLE};

    fn card_hub(card: CardMode) -> Arc<Hub> {
        let hub = Arc::new(Hub::new());
        hub.ensure_package_and_card(Path::new(MISSING), card);
        let until = Instant::now() + Duration::from_secs(10);
        while hub.loading() {
            assert!(Instant::now() < until, "the engine start did not release its mute");
            std::thread::sleep(Duration::from_millis(5));
        }
        hub
    }

    fn answer(hub: &Hub, answer: Result<Option<CardRead>, StateError>) {
        *lock(&hub.card_read.stand_in) = Some(answer);
    }

    fn card_read(work: CardWork) -> Result<Option<CardRead>, StateError> {
        Ok(Some(CardRead { work, copy: Duration::ZERO }))
    }

    fn asked(hub: &Hub) -> usize {
        hub.card_read.asked.load(Ordering::Relaxed)
    }

    /// A change that a preset read is due for makes a card read due a settle later, and not
    /// before; the read is kept as the card's record.
    #[test]
    fn card_read_due_after_a_sysex_change() {
        let hub = card_hub(CardMode::Vc1);
        let work = record(Model::Vc1, 3, 0x11);
        answer(&hub, card_read(work.clone()));
        hub.tend_card_work(Instant::now() + SETTLE);
        assert_eq!(asked(&hub), 0, "nothing changed, nothing asked");
        hub.saved.note_change(Change::SysEx);
        hub.tend_card_work(Instant::now());
        assert_eq!(asked(&hub), 0, "not settled yet");
        hub.tend_card_work(Instant::now() + SETTLE);
        assert_eq!(asked(&hub), 1);
        assert_eq!(hub.card_work.record(CardMode::Vc1), Some(work));
    }

    /// A read that differs from the one before is confirmed by another; two in a row that agree
    /// end the run.
    #[test]
    fn reads_go_on_until_two_agree() {
        let hub = card_hub(CardMode::Vc1);
        hub.saved.note_change(Change::Edit);
        let due = Instant::now() + SETTLE;
        answer(&hub, card_read(record(Model::Vc1, 3, 0x11)));
        hub.tend_card_work(due);
        hub.tend_card_work(due + Duration::from_millis(500));
        assert_eq!(asked(&hub), 2, "the first read is confirmed");
        hub.tend_card_work(due + Duration::from_secs(1));
        assert_eq!(asked(&hub), 2, "two reads agreed: no more");
        answer(&hub, card_read(record(Model::Vc1, 3, 0x22)));
        hub.tend_card_work(due + Duration::from_secs(2));
        assert_eq!(asked(&hub), 2, "nothing due");
    }

    /// A busy engine is not asked again before `BUSY_RETRY`; after it, the change is read.
    #[test]
    fn busy_engine_is_asked_again_after_busy_retry() {
        let hub = card_hub(CardMode::Vc2);
        hub.saved.note_change(Change::Patch);
        let due = Instant::now() + SETTLE;
        answer(&hub, Err(StateError::Busy));
        hub.tend_card_work(due);
        assert_eq!(asked(&hub), 1);
        let work = record(Model::Vc2, 5, 0x33);
        answer(&hub, card_read(work.clone()));
        hub.tend_card_work(due + Duration::from_secs(1));
        assert_eq!(asked(&hub), 1, "not asked again before the retry");
        hub.tend_card_work(due + BUSY_RETRY);
        assert_eq!(asked(&hub), 2);
        assert_eq!(hub.card_work.record(CardMode::Vc2), Some(work));
    }

    /// A busy card read leaves the preset read's change due, and a preset read leaves the card's.
    #[test]
    fn card_read_and_preset_read_take_their_changes_apart() {
        let hub = card_hub(CardMode::Vc1);
        hub.saved.note_change(Change::Edit);
        let due = Instant::now() + SETTLE;
        assert_ne!(hub.saved.begin_card_read(), 0);
        assert!(hub.saved.preset_due(due), "the card's take left the preset's change due");
        hub.saved.note_change(Change::Edit);
        let _ = hub.saved.begin_preset_read();
        assert!(hub.saved.card_due(Instant::now() + SETTLE), "the preset's take left the card's change due");
    }

    /// A V-Synth engine is asked for no card read.
    #[test]
    fn vsynth_engine_takes_no_card_read() {
        let hub = card_hub(CardMode::VSynth);
        hub.saved.note_change(Change::SysEx);
        answer(&hub, card_read(record(Model::Vc1, 3, 0x11)));
        hub.tend_card_work(Instant::now() + SETTLE);
        hub.keep_last_card_read();
        assert_eq!(asked(&hub), 0);
        assert_eq!(hub.card_work.text(), "");
    }

    /// A switch from a V-Card reads it once more and keeps the read; a busy answer keeps nothing
    /// and the switch still goes through.
    #[test]
    fn switch_takes_a_last_read_of_the_card_left() {
        let hub = card_hub(CardMode::Vc1);
        let work = record(Model::Vc1, 9, 0x44);
        answer(&hub, card_read(work.clone()));
        hub.set_card(CardMode::Vc2);
        assert_eq!(asked(&hub), 1);
        assert_eq!(hub.card_work.record(CardMode::Vc1), Some(work.clone()));
        assert_eq!(hub.card(), CardMode::Vc2, "the switch went ahead");

        let hub = card_hub(CardMode::Vc1);
        answer(&hub, Err(StateError::Busy));
        hub.set_card(CardMode::Vc2);
        assert_eq!(asked(&hub), 1);
        assert_eq!(hub.card_work.text(), "", "a busy read keeps nothing");
        assert_eq!(hub.card(), CardMode::Vc2, "and the switch went ahead");
    }

    /// The linear image of `model`, every byte `fill`.
    fn image(model: Model, fill: u8, len: usize) -> CardImage {
        let mut image = CardImage::new(model);
        image.apply(&Dt1 { model, addr: model.address_of(0), data: vec![fill; len] });
        image
    }

    /// A read with no edit buffer (the VC-2's) takes the card's image when it is the card's own
    /// and complete, and stays without one otherwise.
    #[test]
    fn edit_buffer_falls_back_to_the_card_image() {
        let hub = card_hub(CardMode::Vc2);
        let model = Model::Vc2;
        answer(&hub, card_read(record(model, 1, 0x55)));

        *lock(&hub.card_read.image) = Some(image(model, 0x66, model.image_len()));
        hub.saved.note_change(Change::Edit);
        hub.tend_card_work(Instant::now() + SETTLE);
        let kept = hub.card_work.record(CardMode::Vc2).expect("a record");
        let mut want = vec![0; model.image_len()];
        for block in model.blocks() {
            want[block.offset..block.offset + block.len].fill(0x66);
        }
        assert_eq!(kept.edit_buffer, Some(want), "the blocks' bytes, the gaps between them zero");

        *lock(&hub.card_read.image) = Some(image(model, 0x77, 10));
        assert_eq!(hub.with_edit_buffer(CardMode::Vc2, record(model, 1, 0x55)).edit_buffer, None, "incomplete");
        *lock(&hub.card_read.image) = Some(image(Model::Vc1, 0x77, Model::Vc1.image_len()));
        assert_eq!(hub.with_edit_buffer(CardMode::Vc2, record(model, 1, 0x55)).edit_buffer, None, "another card's");
        *lock(&hub.card_read.image) = None;
        assert_eq!(hub.with_edit_buffer(CardMode::Vc2, record(model, 1, 0x55)).edit_buffer, None, "no image");
    }

    /// The VC-2's temporary area has gaps between its blocks, which no `DT1` fills: the edit buffer
    /// taken from its image is every block's bytes, the gaps zero, as the card's dump fills it.
    #[test]
    fn edit_buffer_from_an_image_with_gaps_between_blocks() {
        let hub = card_hub(CardMode::Vc2);
        let model = Model::Vc2;
        let mut image = CardImage::new(model);
        let mut want = vec![0; model.image_len()];
        for (block, fill) in model.blocks().iter().zip(0x10u8..) {
            image.apply(&Dt1 { model, addr: model.address_of(block.offset), data: vec![fill; block.len] });
            want[block.offset..block.offset + block.len].fill(fill);
        }
        assert!(image.is_complete());
        *lock(&hub.card_read.image) = Some(image);
        assert_eq!(hub.with_edit_buffer(CardMode::Vc2, record(model, 1, 0x55)).edit_buffer, Some(want));
        hub.stop();
    }

    /// The card read's retry waits belong to the engine that answered: a failed read on one card
    /// does not hold back the first read of the card switched to.
    #[test]
    fn retry_stamps_do_not_cross_an_engine_switch() {
        let hub = card_hub(CardMode::Vc1);
        hub.saved.note_change(Change::Edit);
        let due = Instant::now() + SETTLE;
        answer(&hub, Err(StateError::Failed("no chunk boundary".into())));
        hub.tend_card_work(due);
        assert_eq!(asked(&hub), 1);
        hub.tend_card_work(due + Duration::from_secs(1));
        assert_eq!(asked(&hub), 1, "the same engine waits for FAILED_RETRY");

        hub.set_card(CardMode::Vc2);
        assert_eq!(asked(&hub), 2, "the last read of the card left");
        let work = record(Model::Vc2, 6, 0x31);
        answer(&hub, card_read(work.clone()));
        hub.saved.note_change(Change::Edit);
        hub.tend_card_work(Instant::now() + SETTLE);
        assert_eq!(asked(&hub), 3, "the new card is read as soon as its change is due");
        assert_eq!(hub.card_work.record(CardMode::Vc2), Some(work));
    }

    /// The last read of a card being left is not asked when the wait for the refresh turn left
    /// under `LAST_READ_MIN` of its `PRESET_TIMEOUT`: the read could only time out.
    #[test]
    fn a_last_read_with_too_little_time_left_is_not_asked() {
        let hub = card_hub(CardMode::Vc1);
        answer(&hub, card_read(record(Model::Vc1, 9, 0x44)));
        let (held, holding) = std::sync::mpsc::channel();
        let holder = {
            let hub = Arc::clone(&hub);
            std::thread::spawn(move || {
                let _turn = hub.saved.hold_turn();
                held.send(()).expect("the test waits");
                std::thread::sleep(PRESET_TIMEOUT - Duration::from_millis(20));
            })
        };
        holding.recv().expect("the turn is held");
        hub.keep_last_card_read();
        holder.join().expect("the holder ends");
        assert_eq!(asked(&hub), 0, "not asked with too little time left");
        assert_eq!(hub.card_work.text(), "");
    }

    // The restore of a card's record. The engine never becomes ready here, so the decision is
    // given the view of a ready engine, and the restore's answer is planted as the engine's.

    use vxt_engine::RestoreReport;
    use vxt_engine::disk::DiskError;
    use vxt_engine::flow::CardRestore;

    /// A hub whose project holds the field `text`, its engine started for the host on `card`.
    fn project_hub(card: CardMode, text: &str) -> Arc<Hub> {
        let hub = Arc::new(Hub::new());
        hub.card_work.set_from_host(text);
        hub.ensure_package_and_card(Path::new(MISSING), card);
        let until = Instant::now() + Duration::from_secs(10);
        while hub.loading() {
            assert!(Instant::now() < until, "the engine start did not release its mute");
            std::thread::sleep(Duration::from_millis(5));
        }
        hub
    }

    /// The running engine, ready on `card` with `report`.
    fn ready(hub: &Hub, card: CardMode, report: RestoreReport) -> EngineView {
        EngineView { generation: hub.generation(), card: Some(card), report: Some(report) }
    }

    fn sent(hub: &Hub) -> Vec<CardWork> {
        lock(&hub.card_restore.sent).clone()
    }

    /// The restore's answer, taken as the engine's on the next tend.
    fn answered(hub: &Hub, result: FlowResult) {
        hub.plant_flow_answer(Owner::Hub, result);
        hub.tend_card_restore();
    }

    #[allow(clippy::unnecessary_wraps, reason = "the flow's result, as `finish_card_restore` takes it")]
    fn restored(entries: usize) -> FlowResult {
        Ok(FlowReply::CardRestored(CardRestore { entries, selected: true, edit_buffer: true }))
    }

    /// The VC-2's saved work: one changed patch.
    fn vc2_work() -> CardWork {
        record(Model::Vc2, 4, 0x21)
    }

    /// A switch to a card whose record the project holds restores it once the engine is ready:
    /// the record is pinned and sent. Until the answer, no read of the fresh card is taken; after
    /// it, the record stays pinned until a read holds it. A switch to a card with no record, or to
    /// the V-Synth, arms nothing.
    #[test]
    fn card_switch_arms_a_card_restore() {
        let saved = vc2_work();
        let hub = project_hub(CardMode::Vc1, &line("vc2", &saved));
        assert!(!hub.card_restore_pending(), "the VC-1 has no record");
        hub.set_card(CardMode::Vc2);
        assert!(hub.card_restore_pending(), "armed by the switch");
        hub.tend_card_restore_from(EngineView { report: None, ..ready(&hub, CardMode::Vc2, RestoreReport::NotRequested) });
        assert!(sent(&hub).is_empty(), "the engine is not ready yet");

        answer(&hub, card_read(record(Model::Vc2, 4, 0x99)));
        hub.saved.note_change(Change::Edit);
        hub.tend_card_work(Instant::now() + SETTLE);
        assert_eq!(asked(&hub), 0, "the fresh card is not read before its restore");

        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::NotRequested));
        assert_eq!(sent(&hub), [CardWork { pinned: true, ..saved.clone() }], "the record is sent");
        assert!(hub.card_work.is_pinned(CardMode::Vc2));
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::NotRequested));
        assert_eq!(sent(&hub).len(), 1, "sent once");

        answered(&hub, restored(1));
        assert!(!hub.card_restore_pending());
        assert_eq!(
            hub.restore_note_with(Some(RestoreReport::NotRequested)).as_deref(),
            Some("Restored the saved VC-2 patches: 1 changed patch.")
        );
        assert!(hub.card_work.is_pinned(CardMode::Vc2), "pinned until a read holds the record");
        let mut machine = saved.clone();
        machine.entries.push((9, vec![0x10; entry_len(Model::Vc2)]));
        answer(&hub, card_read(machine.clone()));
        hub.tend_card_work(Instant::now());
        assert_eq!(asked(&hub), 1, "the answer has the restored card read at the next tick");
        assert!(!hub.card_work.is_pinned(CardMode::Vc2), "the machine holds the record");
        assert_eq!(hub.card_work.record(CardMode::Vc2), Some(machine), "and the read is kept");
        hub.stop();

        for (to, what) in [(CardMode::Vc1, "a card with no record"), (CardMode::VSynth, "the V-Synth")] {
            let hub = project_hub(CardMode::Vc2, &line("vc2", &saved));
            hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::Restored));
            hub.set_card(to);
            assert!(!hub.card_restore_pending(), "{what}");
            hub.stop();
        }
    }

    /// A start for the host that did not use its delta (it did not restore, or there was none)
    /// restores the card's record, and the note says both.
    #[test]
    fn fresh_host_start_arms_a_card_restore() {
        let fresh = RestoreReport::Fresh("snapshot format version 9, this build is version 8".into());
        for report in [fresh.clone(), RestoreReport::NotRequested] {
            let hub = project_hub(CardMode::Vc2, &line("vc2", &vc2_work()));
            assert!(hub.card_restore_pending(), "{report:?}");
            hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, report.clone()));
            assert_eq!(sent(&hub).len(), 1, "{report:?}");
            assert!(!hub.card_work.keep(CardMode::Vc2, record(Model::Vc2, 4, 0x55)), "{report:?}: pinned");
            hub.stop();
        }
        let hub = project_hub(CardMode::Vc2, &line("vc2", &vc2_work()));
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, fresh.clone()));
        answered(&hub, restored(1));
        assert_eq!(
            hub.restore_note_with(Some(fresh)).as_deref(),
            Some(
                "Saved state not used: snapshot format version 9, this build is version 8. Started fresh. Restored the \
                 saved VC-2 patches: 1 changed patch."
            )
        );
        hub.stop();
    }

    /// A start for the host whose delta restored arms nothing: the delta wins, and the next read
    /// replaces the record. Nor does choosing another package.
    #[test]
    fn restored_delta_arms_nothing() {
        let hub = project_hub(CardMode::Vc2, &line("vc2", &vc2_work()));
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::Restored));
        assert!(!hub.card_restore_pending());
        assert!(sent(&hub).is_empty());
        assert!(!hub.card_work.is_pinned(CardMode::Vc2));
        let machine = record(Model::Vc2, 5, 0x66);
        answer(&hub, card_read(machine.clone()));
        hub.saved.note_change(Change::Edit);
        hub.tend_card_work(Instant::now() + SETTLE);
        assert_eq!(hub.card_work.record(CardMode::Vc2), Some(machine), "the read replaces the record");
        assert_eq!(hub.restore_note_with(Some(RestoreReport::Restored)), None);

        hub.set_package(Path::new(MISSING));
        assert!(!hub.card_restore_pending(), "a package change");
        hub.stop();
    }

    /// A host save while the restore runs saves the record pinned, not the fresh card's; so does
    /// one after a restore whose read does not hold the record yet. The project opened again keeps
    /// the pin until its start decides, and a fresh start restores the record again.
    #[test]
    fn save_during_card_restore_keeps_the_pinned_record() {
        let saved = vc2_work();
        let hub = project_hub(CardMode::Vc1, &line("vc2", &saved));
        hub.set_card(CardMode::Vc2);
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::NotRequested));
        let field = CardWorkField::new(Arc::clone(&hub));
        let pinned = line("vc2", &CardWork { pinned: true, ..saved.clone() });
        assert_eq!(field.map(String::clone), pinned, "saved while the restore runs");

        answer(&hub, card_read(record(Model::Vc2, 4, 0x77)));
        hub.saved.note_change(Change::Edit);
        hub.tend_card_work(Instant::now() + SETTLE);
        assert_eq!(asked(&hub), 0, "no read while the restore runs");
        answered(&hub, Err(DiskError::CardNotLoaded));
        assert!(
            hub.restore_note_with(Some(RestoreReport::NotRequested)).is_some_and(|n| n.ends_with("; they are kept.")),
            "a note says the restore did not finish"
        );
        hub.saved.note_change(Change::Edit);
        hub.tend_card_work(Instant::now() + SETTLE);
        assert_eq!(asked(&hub), 1, "read after the answer");
        assert_eq!(field.map(String::clone), pinned, "a read that does not hold the record keeps nothing");
        hub.stop();

        let hub = project_hub(CardMode::Vc2, &pinned);
        assert!(hub.card_work.is_pinned(CardMode::Vc2), "pinned when the project opens");
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::NotRequested));
        assert_eq!(sent(&hub), [CardWork { pinned: true, ..saved }], "restored again");
        hub.stop();
    }

    /// A start for the host whose delta restored releases a record saved pinned (a restore that
    /// did not finish): the delta wins, and the next read replaces the record. A line that did not
    /// decode has no record and stays pinned.
    #[test]
    fn restored_delta_unpins_the_running_cards_record() {
        let saved = vc2_work();
        let hub = project_hub(CardMode::Vc2, &line("vc2", &CardWork { pinned: true, ..saved.clone() }));
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::Restored));
        assert!(!hub.card_work.is_pinned(CardMode::Vc2));
        assert_eq!(hub.card_work.text(), line("vc2", &saved), "unpinned in the saved text");
        let machine = record(Model::Vc2, 4, 0x77);
        answer(&hub, card_read(machine.clone()));
        hub.saved.note_change(Change::Edit);
        hub.tend_card_work(Instant::now() + SETTLE);
        assert_eq!(hub.card_work.record(CardMode::Vc2), Some(machine), "the read replaces the record");
        hub.stop();

        let hub = project_hub(CardMode::Vc2, "vc2=!!!");
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::Restored));
        assert!(hub.card_work.is_pinned(CardMode::Vc2), "no record: the line stays pinned");
        assert!(!hub.card_work.keep(CardMode::Vc2, record(Model::Vc2, 4, 0x77)));
        assert_eq!(hub.card_work.text(), "vc2=!!!");
        hub.stop();
    }

    /// No capture of the machine is kept while a card restore is pending: a save then keeps the
    /// delta from before, so a reopen starts the card fresh and restores its record. Once the
    /// restore answered, captures are kept again.
    #[test]
    fn no_capture_is_kept_while_a_card_restore_is_pending() {
        let hub = project_hub(CardMode::Vc1, &line("vc2", &vc2_work()));
        hub.set_card(CardMode::Vc2);
        let before = hub.saved_state_text();
        *lock(&hub.saved.stand_in) = Some(vec![9u8; 32]);
        hub.saved.note_change(Change::Other);
        hub.run_refresh(Instant::now());
        assert_eq!(hub.saved_state_text(), before, "armed: not kept");
        assert!(!hub.capture_current(hub.work.epoch(), hub.generation()));
        let outcome = hub.take_delta_from(hub.work.epoch(), hub.generation(), || panic!("the engine is not asked"));
        assert_eq!(outcome, crate::state::Refresh::Busy, "asked again once the restore answered");

        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::NotRequested));
        hub.saved.note_change(Change::Other);
        hub.run_refresh(Instant::now());
        assert_eq!(hub.saved_state_text(), before, "running: not kept");

        answered(&hub, restored(1));
        hub.saved.note_change(Change::Other);
        hub.run_refresh(Instant::now());
        assert_eq!(*hub.saved_state_text(), encode_base64(&[9u8; 32]), "kept once the restore answered");
        hub.stop();
    }

    /// A card OS whose tables were not verified at the engine's start (another package) refuses
    /// the restore: the record is kept as it is and pinned, and the note says so. A start whose
    /// delta restored finds it out at the first read. With no record there is no note.
    #[test]
    fn failed_table_check_keeps_the_record_pinned() {
        let saved = vc2_work();
        let hub = project_hub(CardMode::Vc1, &line("vc2", &saved));
        hub.set_card(CardMode::Vc2);
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::NotRequested));
        answered(&hub, Err(DiskError::NotThisCard));
        assert_eq!(hub.restore_note_with(Some(RestoreReport::NotRequested)).as_deref(), Some(TABLES_NOTE));
        assert!(!hub.card_work.keep(CardMode::Vc2, record(Model::Vc2, 4, 0x55)), "pinned");
        assert_eq!(hub.card_work.text(), line("vc2", &CardWork { pinned: true, ..saved.clone() }));
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::NotRequested));
        assert_eq!(sent(&hub).len(), 1, "a refused restore is not sent again");
        hub.stop();

        let hub = project_hub(CardMode::Vc2, &line("vc2", &saved));
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::Restored));
        answer(&hub, Ok(None));
        hub.saved.note_change(Change::Edit);
        hub.tend_card_work(Instant::now() + SETTLE);
        assert!(hub.card_work.is_pinned(CardMode::Vc2));
        assert_eq!(hub.card_work.record(CardMode::Vc2), Some(CardWork { pinned: true, ..saved }));
        assert_eq!(hub.restore_note_with(Some(RestoreReport::Restored)).as_deref(), Some(TABLES_NOTE));
        hub.stop();

        let hub = card_hub(CardMode::Vc2);
        answer(&hub, Ok(None));
        hub.saved.note_change(Change::Edit);
        hub.tend_card_work(Instant::now() + SETTLE);
        assert_eq!(hub.restore_note_with(Some(RestoreReport::Restored)), None, "no record, no note");
        hub.stop();
    }

    /// The host loads a state with `fields` set as it would set them: `card-work` (when given)
    /// sorts before `machine-state`, so it comes first. The machine state differs from the running
    /// one, so the engine restarts for the host.
    fn host_load(hub: &Arc<Hub>, card_work: Option<&str>) {
        if let Some(text) = card_work {
            CardWorkField::new(Arc::clone(hub)).set(text.to_owned());
        }
        crate::state::MachineState::new(Arc::clone(hub)).set(encode_base64(&[7u8; 32]));
    }

    /// A host load of a project without a `card-work` field leaves no card records, pins or other
    /// lines of the project before, and its engine start arms no restore.
    #[test]
    fn a_host_load_without_card_work_clears_the_records() {
        let pinned = CardWork { pinned: true, ..vc2_work() };
        let hub = project_hub(CardMode::Vc2, &format!("{}\nzz=1", line("vc2", &pinned)));
        assert!(hub.card_restore_pending(), "the project before armed its restore");
        // The project before was set longer ago than one load's fields take.
        std::thread::sleep(LOAD_FIELDS);
        let generation = hub.generation();
        host_load(&hub, None);
        assert!(hub.generation() > generation, "the load restarted the engine");
        assert_eq!(hub.card_work.record(CardMode::Vc2), None);
        assert_eq!(hub.card_work.text(), "", "the other lines go too");
        assert!(!hub.card_work.is_pinned(CardMode::Vc2));
        assert!(!hub.card_restore_pending(), "nothing to restore");
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::NotRequested));
        assert!(sent(&hub).is_empty());
        hub.stop();
    }

    /// The same load with a `card-work` field keeps the project's records, and its start arms the
    /// restore of the running card's.
    #[test]
    fn a_host_load_with_card_work_keeps_it() {
        let hub = project_hub(CardMode::Vc2, &line("vc2", &record(Model::Vc2, 1, 0x01)));
        std::thread::sleep(LOAD_FIELDS);
        let text = line("vc2", &vc2_work());
        host_load(&hub, Some(&text));
        assert_eq!(hub.card_work.record(CardMode::Vc2), Some(vc2_work()));
        assert_eq!(hub.card_work.text(), text);
        assert!(hub.card_restore_pending());
        hub.tend_card_restore_from(ready(&hub, CardMode::Vc2, RestoreReport::Fresh("another package".into())));
        assert_eq!(sent(&hub), [CardWork { pinned: true, ..vc2_work() }]);
        hub.stop();
    }
}
