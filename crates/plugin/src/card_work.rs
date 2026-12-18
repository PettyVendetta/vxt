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
//! [`CardWorkState::unpin_if_held`] unpins a card only once the machine holds the record it keeps.
//!
//! The store is only a store: nothing here reads the engine, and the host save never waits for it.
//! The text is cached and rebuilt whenever a line changes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nih_plug::params::persist::PersistentField;
use vxt_engine::card_sysex::Model;
#[cfg(test)]
use vxt_engine::CardImage;
use vxt_engine::{CardMode, CardRead, CardWork, StateError};

use crate::hub::Hub;
use crate::preset::PRESET_TIMEOUT;
use crate::state::{BUSY_RETRY, FAILED_RETRY, decode_base64, encode_base64};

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
                    Some(work) => inner.records[slot] = Some(work),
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
}

impl CardWorkState {
    /// The saved text: one `name=base64` line per card that has one, in name order. Never waits
    /// on the engine.
    #[must_use]
    pub fn text(&self) -> String {
        lock(&self.inner).text.clone()
    }

    /// Replace everything with the store the host's text gives (see [`Inner::from_host`]). Empty
    /// text clears every record and pin.
    pub fn set_from_host(&self, text: &str) {
        *lock(&self.inner) = Inner::from_host(text);
    }

    /// The decoded record of `card`, if it has one. `None` for the V-Synth, which keeps none.
    #[allow(dead_code, reason = "the restore and unpin of a later task use it")]
    #[must_use]
    pub fn record(&self, card: CardMode) -> Option<CardWork> {
        let slot = slot_of(card)?;
        lock(&self.inner).records[slot].clone()
    }

    /// Keep `read` as the record of `card` and write its line. Returns `false`, changing nothing,
    /// when `card` keeps no record, when `read` is another card's, or while the card is pinned:
    /// a pinned card's line is what the host gave, and it is not replaced.
    pub fn keep(&self, card: CardMode, read: CardWork) -> bool {
        let Some(slot) = slot_of(card) else {
            return false;
        };
        let (_, name, model) = CARDS[slot];
        if read.model != model {
            return false;
        }
        let mut inner = lock(&self.inner);
        if inner.pinned[slot] {
            return false;
        }
        let text = format!("{name}={}", encode_base64(&read.encode()));
        match inner.lines.iter_mut().find(|l| l.card == Some(slot)) {
            Some(line) => line.text = text,
            None => inner.lines.push(Line {
                key: name.to_owned(),
                text,
                card: Some(slot),
            }),
        }
        inner.records[slot] = Some(read);
        inner.rebuild();
        true
    }

    /// Pin `card`: [`keep`](Self::keep) changes nothing for it until [`unpin_if_held`](Self::unpin_if_held)
    /// unpins it. Nothing happens for a card that keeps no record.
    #[allow(dead_code, reason = "the restore and unpin of a later task use it")]
    pub fn pin(&self, card: CardMode) {
        if let Some(slot) = slot_of(card) {
            lock(&self.inner).pinned[slot] = true;
        }
    }

    /// Unpin `card` and return `true`, when it has a decoded record that `read` holds (see
    /// [`CardWork::holds`]): the machine has the work the record keeps, so a later keep may replace
    /// it. Otherwise the pin stays, and so does a card whose host line did not decode, which has no
    /// record to be held. `read` must be a read of the card; another card's returns `false`.
    #[allow(dead_code, reason = "the restore and unpin of a later task use it")]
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
    /// When the engine last answered busy, and when a read last failed.
    last_busy: Mutex<Option<Instant>>,
    last_failed: Mutex<Option<Instant>>,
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

impl Hub {
    /// One card read, on the refresher and never while parked. Asked when the running card is a
    /// V-Card and a read is due ([`SavedState::card_due`](crate::state::SavedState::card_due): the
    /// changes and timing a preset read uses), when the last read differed from the one before it,
    /// or after a full capture was kept. A read is kept as the card's record
    /// ([`CardWorkState::keep`]); a card that is pinned keeps nothing, and is not asked again until
    /// a new change is due. Busy and failed answers hold the next read back for `BUSY_RETRY` and
    /// `FAILED_RETRY`, and the read's change stays due.
    pub(crate) fn tend_card_work(&self, now: Instant) {
        let state = &self.card_read;
        let within = |at: &Mutex<Option<Instant>>, wait: Duration| {
            lock(at).is_some_and(|at| now.saturating_duration_since(at) < wait)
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
        // stays due, and it is read once they are over.
        if self.rebuild_pending() || self.host_load_starting() {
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
                // A pinned card keeps nothing and is not read again until something new is due.
                let kept = self.card_work.keep(card, work);
                state.confirm.store(kept && !agrees, Ordering::Relaxed);
            }
            // No card to read (the V-Synth, or tables the engine did not verify at its start).
            Ok(None) => {
                state.confirm.store(false, Ordering::Relaxed);
                *lock(&state.last) = None;
            }
            Err(StateError::Busy) => {
                *lock(&state.last_busy) = Some(now);
                self.saved.card_read_failed(taken);
            }
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    log::warn!("VXT Emulator: no card read ({e}); the last one is kept");
                }
                *lock(&state.last_failed) = Some(now);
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
        let deadline = Instant::now() + PRESET_TIMEOUT;
        let Some(_turn) = self.saved.hold_turn_until(deadline) else {
            return;
        };
        let epoch = self.work.epoch();
        let left = deadline.saturating_duration_since(Instant::now());
        let Some((Ok(Some(read)), generation)) = self.ask_card(left) else {
            return;
        };
        let work = self.with_edit_buffer(card, read.work);
        if self.engine_card() == Some(card) && self.capture_current(epoch, generation) {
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
    /// has none to read): the image must be the card's own and complete, and its linear bytes
    /// whole. Otherwise the edit buffer stays as the read had it.
    fn with_edit_buffer(&self, card: CardMode, mut work: CardWork) -> CardWork {
        if work.edit_buffer.is_some() {
            return work;
        }
        #[cfg(test)]
        let image = lock(&self.card_read.image).clone();
        #[cfg(not(test))]
        let image = self.card_image(0);
        work.edit_buffer = image
            .filter(|image| image.card() == card && image.is_complete())
            .and_then(|image| image.bytes_at(0, work.model.image_len()).map(<[u8]>::to_vec));
        work
    }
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

    #[test]
    fn pinned_record_is_not_replaced() {
        let kept = record(Model::Vc2, 2, 0x77);
        let state = CardWorkState::default();
        state.set_from_host(&line("vc2", &kept));
        state.pin(CardMode::Vc2);
        assert!(!state.keep(CardMode::Vc2, record(Model::Vc2, 2, 0x88)));
        assert_eq!(state.record(CardMode::Vc2), Some(kept));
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
        assert_eq!(kept.edit_buffer, Some(vec![0x66; model.image_len()]));

        *lock(&hub.card_read.image) = Some(image(model, 0x77, 10));
        assert_eq!(hub.with_edit_buffer(CardMode::Vc2, record(model, 1, 0x55)).edit_buffer, None, "incomplete");
        *lock(&hub.card_read.image) = Some(image(Model::Vc1, 0x77, Model::Vc1.image_len()));
        assert_eq!(hub.with_edit_buffer(CardMode::Vc2, record(model, 1, 0x55)).edit_buffer, None, "another card's");
        *lock(&hub.card_read.image) = None;
        assert_eq!(hub.with_edit_buffer(CardMode::Vc2, record(model, 1, 0x55)).edit_buffer, None, "no image");
    }
}
