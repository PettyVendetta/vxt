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

use std::sync::{Arc, Mutex, MutexGuard};

use nih_plug::params::persist::PersistentField;
use vxt_engine::card_sysex::Model;
use vxt_engine::{CardMode, CardWork};

use crate::hub::Hub;
use crate::state::{decode_base64, encode_base64};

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

// The record, keep, pin and unpin methods are the store's interface for the refresher and the
// engine, which come in later tasks; until then only the field's set and text use them.
#[allow(
    dead_code,
    reason = "the refresher and the engine use the record store from the next tasks"
)]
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
    pub fn pin(&self, card: CardMode) {
        if let Some(slot) = slot_of(card) {
            lock(&self.inner).pinned[slot] = true;
        }
    }

    /// Unpin `card` and return `true`, when it has a decoded record that `read` holds (see
    /// [`CardWork::holds`]): the machine has the work the record keeps, so a later keep may replace
    /// it. Otherwise the pin stays, and so does a card whose host line did not decode, which has no
    /// record to be held. `read` must be a read of the card; another card's returns `false`.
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
}
