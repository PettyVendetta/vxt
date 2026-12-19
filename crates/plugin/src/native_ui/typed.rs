//! Typed value entry: the text that reads back to a value, and the shared field that takes it.
//!
//! Double-click a value to type it: the field opens over the value with its text selected, Enter
//! sets the value read from the text, Escape or a click elsewhere cancels.

use std::time::Duration;

use nih_plug_egui::egui::{self, Color32, CornerRadius, FontId, Rect, vec2};

use super::theme;

/// The id of the one value-entry field's state in egui's temp memory.
const ENTRY: &str = "value-entry";
/// The text colour of a field whose text reads nothing.
const BAD: Color32 = Color32::from_rgb(0xff, 0x6b, 0x6b);

/// Reads typed text back as a value in `lo..=hi`, the inverse of the display `label`. One rule for
/// every format: exact label, then a number (whole-number labels, then labels ending in a number,
/// nearest wins, so out-of-range input clamps), then a unique label prefix.
#[must_use]
pub(crate) fn read(text: &str, lo: i32, hi: i32, label: &dyn Fn(i32) -> String) -> Option<i32> {
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_uppercase()
    };
    let typed = norm(text.trim().trim_end_matches('%'));
    if typed.is_empty() {
        return None;
    }
    let labels: Vec<(i32, String)> = (lo..=hi).map(|v| (v, norm(&label(v)))).collect();
    if let Some((v, _)) = labels.iter().find(|(_, l)| *l == typed) {
        return Some(*v);
    }
    if let Ok(x) = typed.replace(' ', "").parse::<f64>()
        && x.is_finite()
    {
        // A label with a decimal point is a decimal, compared unrounded; any other label's
        // number is compared with the typed number rounded.
        fn whole(l: &str) -> Option<i32> {
            l.parse::<i32>().ok()
        }
        fn tail(l: &str) -> Option<i32> {
            let start = l.rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
            l[start..].parse::<i32>().ok()
        }
        // The number a label stands for: a decimal label's value, else the number `digits` reads.
        let key = |l: &str, digits: fn(&str) -> Option<i32>| match l.parse::<f64>() {
            Ok(k) if l.contains('.') => Some((k, true)),
            _ => digits(l).map(|k| (f64::from(k), false)),
        };
        for digits in [
            whole as fn(&str) -> Option<i32>,
            tail as fn(&str) -> Option<i32>,
        ] {
            let nearest = labels
                .iter()
                .filter_map(|(v, l)| key(l, digits).map(|(k, decimal)| (*v, k, decimal)))
                .min_by(|a, b| {
                    let (na, nb) = (
                        if a.2 { x } else { x.round() },
                        if b.2 { x } else { x.round() },
                    );
                    (na - a.1).abs().total_cmp(&(nb - b.1).abs())
                });
            if let Some((v, _, _)) = nearest {
                return Some(v);
            }
        }
        return None;
    }
    let mut starts = labels.iter().filter(|(_, l)| l.starts_with(&typed));
    match (starts.next(), starts.next()) {
        (Some((v, _)), None) => Some(*v),
        _ => None,
    }
}

/// The value being typed in: one field at a time, in egui temp memory under [`ENTRY`].
#[derive(Clone)]
struct Entry {
    key: egui::Id,
    text: String,
    /// The last Enter read nothing: red until the text is edited.
    bad: bool,
    /// Has yet to take focus: losing focus does not close it this frame.
    fresh: bool,
}

/// Where the open field was last drawn, kept for the tests that place it.
#[cfg(test)]
const FIELD_RECT: &str = "value-entry-field";

/// The rect the open field was drawn at.
#[cfg(test)]
pub(crate) fn field_rect(ctx: &egui::Context) -> Option<Rect> {
    ctx.data(|m| m.get_temp(egui::Id::new(FIELD_RECT)))
}

/// The stored field, whichever key it belongs to.
fn stored(ctx: &egui::Context) -> Option<Entry> {
    ctx.memory(|m| m.data.get_temp::<Option<Entry>>(egui::Id::new(ENTRY)))
        .flatten()
}

/// Whether the shared field is open for `key`.
pub(crate) fn is_open(ctx: &egui::Context, key: egui::Id) -> bool {
    stored(ctx).is_some_and(|e| e.key == key)
}

/// The text of the open field, whichever ring or control opened it.
#[cfg(test)]
pub(crate) fn open_text(ctx: &egui::Context) -> Option<String> {
    stored(ctx).map(|e| e.text)
}

/// `resp.clicked()` with Alt (Option) held: the reset gesture.
pub(crate) fn alt_clicked(ui: &egui::Ui, resp: &egui::Response) -> bool {
    resp.clicked() && ui.input(|i| i.modifiers.alt)
}

/// `resp.clicked()` without Alt, and not the second click of a double-click.
pub(crate) fn plain_clicked(ui: &egui::Ui, resp: &egui::Response) -> bool {
    resp.clicked() && !resp.double_clicked() && !ui.input(|i| i.modifiers.alt)
}

/// How long a plain click on a list name waits for a second click. A second click inside it makes
/// the two a double-click, which types the value instead of opening the list.
const LIST_DELAY: f64 = 0.3;

/// How late a pending list may still open. Past this the pending open is dropped, not opened: a page
/// switch, a SETUP lock or missed frames must not open a list long after the click.
const LIST_EXPIRY: f64 = LIST_DELAY + 0.2;

/// The egui temp memory slot of the list name whose list is pending: its id and when its click came.
const LIST_PENDING: &str = "list-pending";

/// What a name or caption does this frame.
pub(crate) struct NameEntry {
    /// The value Enter read, if it read one.
    pub value: Option<i32>,
    /// Whether the name's list opens on this frame.
    pub list_opens: bool,
    /// Whether the name's typed-value field is open: the name is then not drawn.
    pub editing: bool,
}

/// A name or caption that takes a typed value, and for a list name the list too: a double-click opens the
/// field over `at`, the rect of the drawn text, with `shown` as its text. Nothing is sent on the
/// double-click frame. `read` reads the typed text back. A plain click on a list name schedules its list
/// (see [`list_opens`]).
pub(crate) fn name_entry(
    ui: &mut egui::Ui,
    resp: &egui::Response,
    at: Rect,
    shown: &str,
    read: &dyn Fn(&str) -> Option<i32>,
    list: bool,
) -> NameEntry {
    let key = resp.id.with("typed");
    let list_opens = list && list_opens(ui, resp, key);
    let open = (resp.double_clicked() && !ui.input(|i| i.modifiers.alt)).then(|| shown.to_owned());
    let value = entry(ui, key, open, at, read);
    NameEntry { value, list_opens, editing: is_open(ui.ctx(), key) }
}

/// Whether the list of the list name `resp` opens on this frame. A list picker covers the whole body,
/// so a list opened on the first click would take the second. A plain click therefore only schedules
/// the list for [`LIST_DELAY`] later, and asks for the frame. A double-click cancels the schedule, and
/// Alt-click never schedules it. A due list does not open while the name's field `key` is open, and a
/// pending open more than [`LIST_EXPIRY`] late is dropped.
fn list_opens(ui: &egui::Ui, resp: &egui::Response, key: egui::Id) -> bool {
    let slot = egui::Id::new(LIST_PENDING);
    let now = ui.input(|i| i.time);
    let pending = ui.memory(|m| m.data.get_temp::<Option<(egui::Id, f64)>>(slot)).flatten();
    let mine = pending.filter(|(id, _)| *id == resp.id);
    if resp.double_clicked() {
        if mine.is_some() {
            ui.memory_mut(|m| m.data.insert_temp(slot, None::<(egui::Id, f64)>));
        }
        return false;
    }
    if plain_clicked(ui, resp) {
        ui.memory_mut(|m| m.data.insert_temp(slot, Some((resp.id, now))));
        ui.ctx().request_repaint_after(Duration::from_secs_f64(LIST_DELAY));
        return false;
    }
    let Some((_, since)) = mine else {
        return false;
    };
    let waited = now - since;
    if waited < LIST_DELAY {
        ui.ctx().request_repaint_after(Duration::from_secs_f64(LIST_DELAY - waited));
        return false;
    }
    ui.memory_mut(|m| m.data.insert_temp(slot, None::<(egui::Id, f64)>));
    waited < LIST_EXPIRY && !is_open(ui.ctx(), key)
}

/// `field` moved, without resizing, the least it takes to lie inside `bounds`.
fn move_inside(field: Rect, bounds: Rect) -> Rect {
    let shift = |lo: f32, hi: f32, bound_lo: f32, bound_hi: f32| {
        if lo < bound_lo {
            bound_lo - lo
        } else if hi > bound_hi {
            bound_hi - hi
        } else {
            0.0
        }
    };
    let dx = shift(field.left(), field.right(), bounds.left(), bounds.right());
    let dy = shift(field.top(), field.bottom(), bounds.top(), bounds.bottom());
    field.translate(vec2(dx, dy))
}

/// Draws the shared field over `at` while it is open for `key`, and returns the value Enter read.
/// `open` is the text to open with (the value as displayed) on the double-click frame. Bad text
/// stays open and red; Escape or a click elsewhere closes it without a value.
pub(crate) fn entry(
    ui: &mut egui::Ui,
    key: egui::Id,
    open: Option<String>,
    at: Rect,
    read: &dyn Fn(&str) -> Option<i32>,
) -> Option<i32> {
    let slot = egui::Id::new(ENTRY);
    let mut state = ui
        .memory(|m| m.data.get_temp::<Option<Entry>>(slot))
        .flatten();
    if let Some(text) = open {
        state = Some(Entry {
            key,
            text,
            bad: false,
            fresh: true,
        });
    }
    let mut e = state.filter(|e| e.key == key)?;

    let field = Rect::from_center_size(at.center(), vec2(at.width().max(76.0), 30.0));
    let screen = ui.ctx().screen_rect();
    let clip = ui.clip_rect();
    let field = move_inside(field, if screen.area() > clip.area() { screen } else { clip });
    #[cfg(test)]
    ui.ctx().data_mut(|m| m.insert_temp(egui::Id::new(FIELD_RECT), field));
    let layer = egui::LayerId::new(egui::Order::Foreground, key.with(ENTRY));
    let mut field_ui = ui.new_child(egui::UiBuilder::new().layer_id(layer).max_rect(field));
    field_ui
        .painter()
        .rect_filled(field.expand(2.0), CornerRadius::same(3), theme::VOID);
    // Gray selection, and the focus frame in gray too, for this field only.
    field_ui.visuals_mut().selection.bg_fill = theme::INK_MUTED;
    field_ui.visuals_mut().selection.stroke = egui::Stroke::new(1.0_f32, theme::INK_MUTED);
    let edit_id = key.with((ENTRY, "edit"));
    let before = e.text.clone();
    let resp = field_ui.put(
        field,
        egui::TextEdit::singleline(&mut e.text)
            .id(edit_id)
            .font(FontId::monospace(16.0))
            .text_color(if e.bad { BAD } else { theme::INK })
            .horizontal_align(egui::Align::Center)
            .vertical_align(egui::Align::Center)
            .min_size(field.size())
            .char_limit(16)
            .frame(true),
    );
    if e.text != before {
        e.bad = false;
    }
    let was_fresh = e.fresh;
    if e.fresh {
        // Select all, so the first typed character replaces the value.
        if let Some(mut st) = egui::text_edit::TextEditState::load(ui.ctx(), edit_id) {
            st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(e.text.chars().count()),
            )));
            st.store(ui.ctx(), edit_id);
        }
        resp.request_focus();
        e.fresh = false;
    }
    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    // Taken here, so nothing drawn after the field sees the Escape that closes it.
    let escape = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let (mut picked, mut keep) = (None, true);
    if enter {
        picked = read(&e.text);
        if picked.is_some() {
            keep = false;
        } else {
            e.bad = true;
            e.fresh = true; // focus the field again next frame
        }
    } else if escape || (!was_fresh && !resp.has_focus()) {
        keep = false;
    }
    ui.memory_mut(|m| m.data.insert_temp(slot, keep.then_some(e)));
    picked
}

/// Test harness: drives egui a frame at a time (640 × 480, 0.05 s a frame, so two clicks land inside
/// egui's double-click window) and builds the pointer and key events the tests send.
#[cfg(test)]
pub(crate) mod harness {
    use nih_plug_egui::egui::{self, CentralPanel, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, vec2};

    pub(crate) struct Screen {
        pub(crate) ctx: egui::Context,
        time: f64,
    }

    impl Screen {
        pub(crate) fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            Self { ctx, time: 0.0 }
        }

        /// One frame with `events`; `draw` draws into the frame's root `Ui` and returns what it sent.
        pub(crate) fn frame<T: Default>(&mut self, events: Vec<Event>, modifiers: Modifiers, mut draw: impl FnMut(&mut egui::Ui) -> T) -> T {
            let raw = RawInput {
                time: Some(self.time),
                modifiers,
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(640.0, 480.0))),
                ..RawInput::default()
            };
            self.time += 0.05;
            let mut sent = T::default();
            let _ = self.ctx.run(raw, |ctx| {
                CentralPanel::default().show(ctx, |ui| sent = draw(ui));
            });
            sent
        }
    }

    /// Press and release at `pos` with `modifiers` held.
    pub(crate) fn click(pos: Pos2, modifiers: Modifiers) -> Vec<Event> {
        let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers };
        vec![Event::PointerMoved(pos), button(true), button(false)]
    }

    pub(crate) fn text(s: &str) -> Event {
        Event::Text(s.to_owned())
    }

    pub(crate) fn enter() -> Event {
        Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::card::{vc1::params as vc1p, vc2::params as vc2p};
    use nih_plug_egui::egui::{CentralPanel, Event, Key, Modifiers, PointerButton, Pos2, RawInput};

    fn plain(v: i32) -> String {
        v.to_string()
    }
    fn signed64(v: i32) -> String {
        let d = v - 64;
        if d > 0 {
            format!("+{d}")
        } else {
            d.to_string()
        }
    }
    fn bpm(v: i32) -> String {
        format!("{:.1}", v as f32 / 10.0)
    }
    fn db(v: i32) -> String {
        format!("{:+.1}", v as f32 / 10.0).replace("+0.0", "0.0")
    }
    fn zone(v: i32) -> String {
        format!("Z{:02}", v + 1)
    }
    fn words(v: i32) -> String {
        ["SAW", "SAW/TRI", "TRI", "SINE"][v as usize].to_owned()
    }

    #[test]
    fn numbers_read_as_the_value_shown() {
        assert_eq!(read("64", 0, 127, &plain), Some(64));
        assert_eq!(read(" 200 ", 0, 127, &plain), Some(127));
        assert_eq!(read("-5", 0, 127, &plain), Some(0));
        assert_eq!(read("+7", 0, 127, &signed64), Some(71));
        assert_eq!(read("7", 0, 127, &signed64), Some(71));
        assert_eq!(read("6.6", 0, 127, &signed64), Some(71));
        assert_eq!(read("1e2", 0, 127, &plain), Some(100));
        assert_eq!(read("35%", 0, 100, &plain), Some(35));
    }

    #[test]
    fn a_number_finds_the_label_ending_in_it() {
        assert_eq!(read("3", 0, 15, &zone), Some(2));
        assert_eq!(read("z03", 0, 15, &zone), Some(2));
        assert_eq!(read("40", 0, 15, &zone), Some(15));
    }

    #[test]
    fn decimal_labels_compare_as_decimals() {
        assert_eq!(read("128.5", 200, 2500, &bpm), Some(1285));
        assert_eq!(read("128", 200, 2500, &bpm), Some(1280));
        assert_eq!(read("300", 200, 2500, &bpm), Some(2500));
        assert_eq!(read("-3.5", -120, 120, &db), Some(-35));
        assert_eq!(read("0", -120, 120, &db), Some(0));
    }

    #[test]
    fn names_read_by_a_unique_beginning() {
        assert_eq!(read("tri", 0, 3, &words), Some(2));
        assert_eq!(read("saw", 0, 3, &words), Some(0), "exact beats prefix");
        assert_eq!(read("s", 0, 3, &words), None, "SAW, SAW/TRI and SINE");
        assert_eq!(read("loud", 0, 3, &words), None);
        assert_eq!(read("  ", 0, 3, &words), None);
    }

    #[test]
    fn every_card_label_reads_back() {
        for p in vc1p::all().into_iter().chain(vc2p::all()) {
            let (lo, hi) = (i32::from(p.min), i32::from(p.max));
            let label = |v: i32| p.show.text(v);
            for v in lo..=hi {
                let text = label(v);
                let first = (lo..=hi).find(|&w| label(w) == text);
                assert_eq!(read(&text, lo, hi, &label), first, "{text:?}");
                assert_eq!(
                    read(&text.to_lowercase(), lo, hi, &label),
                    first,
                    "{text:?} in lower case"
                );
            }
        }
    }

    fn field_key() -> egui::Id {
        egui::Id::new("test-field")
    }

    fn field_at() -> Rect {
        Rect::from_min_size(Pos2::new(200.0, 200.0), vec2(60.0, 30.0))
    }

    /// Drives `entry` one frame at a time on a 640×480 screen, advancing the time by 0.05 s a frame.
    struct Screen {
        ctx: egui::Context,
        time: f64,
        /// The last frame's output, for the tests that read what was painted.
        last: Option<egui::FullOutput>,
    }

    impl Screen {
        fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            Self { ctx, time: 0.0, last: None }
        }

        /// One frame with `events`; `body` draws into the frame's root `Ui`.
        fn run(
            &mut self,
            events: Vec<Event>,
            modifiers: Modifiers,
            mut body: impl FnMut(&mut egui::Ui),
        ) {
            let raw = RawInput {
                time: Some(self.time),
                modifiers,
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(640.0, 480.0))),
                ..RawInput::default()
            };
            self.time += 0.05;
            self.last = Some(self.ctx.run(raw, |ctx| {
                CentralPanel::default().show(ctx, |ui| body(ui));
            }));
        }

        /// One frame with the field for `key`, opened with `open` if given; returns the value entered.
        fn frame(
            &mut self,
            key: egui::Id,
            events: Vec<Event>,
            modifiers: Modifiers,
            open: Option<&str>,
            read: &dyn Fn(&str) -> Option<i32>,
        ) -> Option<i32> {
            let open = open.map(str::to_owned);
            let mut picked = None;
            self.run(events, modifiers, |ui| {
                picked = entry(ui, key, open.clone(), field_at(), read);
            });
            picked
        }
    }

    fn stored_bad(ctx: &egui::Context) -> bool {
        stored(ctx).is_some_and(|e| e.bad)
    }

    fn text(s: &str) -> Event {
        Event::Text(s.to_owned())
    }

    fn key_press(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn click_at(pos: Pos2) -> [Event; 3] {
        [
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ]
    }

    fn plain_read(t: &str) -> Option<i32> {
        read(t, 0, 127, &plain)
    }

    /// A field opened over a value near the top edge is moved down to lie on the screen, not cut off.
    #[test]
    fn a_field_opened_at_the_top_edge_lies_on_screen() {
        let mut s = Screen::new();
        let k = field_key();
        let top = Rect::from_min_size(Pos2::new(200.0, 8.0), vec2(60.0, 8.0));
        s.run(vec![], Modifiers::NONE, |ui| {
            entry(ui, k, Some("64".to_owned()), top, &plain_read);
        });
        let field = field_rect(&s.ctx).expect("the field is drawn");
        assert!(field.top() >= 0.0, "the field is cut off at the top: {field:?}");
        assert!(Rect::from_min_size(Pos2::ZERO, vec2(640.0, 480.0)).contains_rect(field));
    }

    #[test]
    fn enter_sets_a_value_and_closes() {
        let mut s = Screen::new();
        let k = field_key();
        assert_eq!(
            s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read),
            None
        );
        assert_eq!(
            s.frame(k, vec![text("100")], Modifiers::NONE, None, &plain_read),
            None
        );
        assert_eq!(
            s.frame(
                k,
                vec![key_press(Key::Enter)],
                Modifiers::NONE,
                None,
                &plain_read
            ),
            Some(100)
        );
        assert!(!is_open(&s.ctx, k), "the field closes");
    }

    #[test]
    fn text_that_reads_nothing_turns_red_and_stays() {
        let mut s = Screen::new();
        let k = field_key();
        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        s.frame(k, vec![text("loud")], Modifiers::NONE, None, &plain_read);
        assert_eq!(
            s.frame(
                k,
                vec![key_press(Key::Enter)],
                Modifiers::NONE,
                None,
                &plain_read
            ),
            None
        );
        assert!(is_open(&s.ctx, k), "the field stays open");
        assert!(stored_bad(&s.ctx), "the text is red");
        s.frame(k, vec![], Modifiers::NONE, None, &plain_read); // focus returns to the field
        s.frame(k, vec![text("x")], Modifiers::NONE, None, &plain_read);
        assert!(!stored_bad(&s.ctx), "editing the text clears the red");
    }

    #[test]
    fn escape_and_click_elsewhere_close_without_a_value() {
        let mut s = Screen::new();
        let k = field_key();
        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        assert!(is_open(&s.ctx, k), "the double-click opens the field");
        assert_eq!(
            s.frame(
                k,
                vec![key_press(Key::Escape)],
                Modifiers::NONE,
                None,
                &plain_read
            ),
            None
        );
        assert!(!is_open(&s.ctx, k), "Escape closes the field");

        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        assert!(is_open(&s.ctx, k), "the double-click opens the field");
        let far = Pos2::new(field_at().center().x + 200.0, field_at().center().y);
        let events = click_at(far).to_vec();
        assert_eq!(s.frame(k, events, Modifiers::NONE, None, &plain_read), None);
        assert!(!is_open(&s.ctx, k), "a click elsewhere closes the field");
    }

    #[test]
    fn escape_in_the_field_is_consumed_so_later_handlers_do_not_see_it() {
        let mut s = Screen::new();
        let k = field_key();
        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        assert!(is_open(&s.ctx, k));
        let (mut picked, mut escape_after) = (Some(0), true);
        s.run(vec![key_press(Key::Escape)], Modifiers::NONE, |ui| {
            picked = entry(ui, k, None, field_at(), &plain_read);
            escape_after = ui.input(|i| i.key_pressed(Key::Escape));
        });
        assert_eq!(picked, None, "Escape takes no value");
        assert!(!is_open(&s.ctx, k), "the field closes");
        assert!(
            !escape_after,
            "a handler drawn after the field sees no Escape"
        );
    }

    /// Every text shape in a frame's output, including those nested in `Shape::Vec`.
    fn text_shapes(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::TextShape>) {
        match shape {
            egui::epaint::Shape::Text(t) => out.push(t.clone()),
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| text_shapes(s, out)),
            _ => {}
        }
    }

    /// Opens the field on "64" and draws one more frame, so the text is drawn fully selected.
    fn open_selected_64(s: &mut Screen) -> Vec<egui::epaint::TextShape> {
        let k = field_key();
        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        s.frame(k, vec![], Modifiers::NONE, None, &plain_read);
        let mut texts = Vec::new();
        for clipped in &s.last.as_ref().expect("a frame was drawn").shapes {
            text_shapes(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn the_open_field_centres_its_text_vertically() {
        let mut s = Screen::new();
        let texts = open_selected_64(&mut s);
        let value = texts
            .iter()
            .find(|t| t.galley.job.text == "64")
            .expect("the open field draws the value");
        let field = field_rect(&s.ctx).expect("the field is drawn");
        let text_centre = value.visual_bounding_rect().center().y;
        assert!(
            (text_centre - field.center().y).abs() <= 1.5,
            "the text centre is {text_centre}, the field centre is {}",
            field.center().y
        );
    }

    #[test]
    fn the_open_field_selects_in_gray() {
        let mut s = Screen::new();
        let texts = open_selected_64(&mut s);
        let value = texts
            .iter()
            .find(|t| t.galley.job.text == "64")
            .expect("the open field draws the value");
        let colours: Vec<Color32> = value
            .galley
            .rows
            .iter()
            .flat_map(|row| row.visuals.mesh.vertices.iter().map(|v| v.color))
            .collect();
        assert!(
            colours.contains(&theme::INK_MUTED),
            "no gray selection is painted"
        );
        assert!(
            !colours.contains(&egui::Visuals::dark().selection.bg_fill),
            "the default blue selection is painted"
        );
    }

    #[test]
    fn opening_a_second_field_closes_the_first() {
        let mut s = Screen::new();
        let (first, second) = (egui::Id::new("first"), egui::Id::new("second"));
        s.frame(first, vec![], Modifiers::NONE, Some("1"), &plain_read);
        assert!(is_open(&s.ctx, first));
        s.frame(second, vec![], Modifiers::NONE, Some("2"), &plain_read);
        assert!(!is_open(&s.ctx, first), "the first field closed");
        assert!(is_open(&s.ctx, second));
    }
}
