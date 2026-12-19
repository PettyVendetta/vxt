//! Typed value entry: the text that reads back to a value, and the shared field that takes it.
//!
//! Double-click a value to type it: the field opens over the value with its text selected, Enter
//! sets the value read from the text, Escape or a click elsewhere cancels.

#![allow(
    dead_code,
    reason = "the controls that use these arrive in the following tasks"
)]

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

/// The stored field, whichever key it belongs to.
fn stored(ctx: &egui::Context) -> Option<Entry> {
    ctx.memory(|m| m.data.get_temp::<Option<Entry>>(egui::Id::new(ENTRY)))
        .flatten()
}

/// Whether the shared field is open for `key`.
pub(crate) fn is_open(ctx: &egui::Context, key: egui::Id) -> bool {
    stored(ctx).is_some_and(|e| e.key == key)
}

/// `resp.clicked()` with Alt (Option) held: the reset gesture.
pub(crate) fn alt_clicked(ui: &egui::Ui, resp: &egui::Response) -> bool {
    resp.clicked() && ui.input(|i| i.modifiers.alt)
}

/// `resp.clicked()` without Alt, and not the second click of a double-click.
pub(crate) fn plain_clicked(ui: &egui::Ui, resp: &egui::Response) -> bool {
    resp.clicked() && !resp.double_clicked() && !ui.input(|i| i.modifiers.alt)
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
    let layer = egui::LayerId::new(egui::Order::Foreground, key.with(ENTRY));
    let mut field_ui = ui.new_child(egui::UiBuilder::new().layer_id(layer).max_rect(field));
    field_ui
        .painter()
        .rect_filled(field.expand(2.0), CornerRadius::same(3), theme::VOID);
    let edit_id = key.with((ENTRY, "edit"));
    let before = e.text.clone();
    let resp = field_ui.put(
        field,
        egui::TextEdit::singleline(&mut e.text)
            .id(edit_id)
            .font(FontId::monospace(16.0))
            .text_color(if e.bad { BAD } else { theme::INK })
            .horizontal_align(egui::Align::Center)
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
    let escape = ui.input(|i| i.key_pressed(egui::Key::Escape));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::card::{Param, vc1::params as vc1p, vc2::params as vc2p};
    use crate::native_ui::{ActivePicker, NativeUiState};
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

    /// Every card `Param` of the VC-1 editor's parameter tables.
    const VC1: &[Param] = &[
        vc1p::STRUCTURE,
        vc1p::P_COARSE,
        vc1p::P_FINE,
        vc1p::P_KEYFOLLOW,
        vc1p::P_LFO_MODE,
        vc1p::P_ENV_MODE,
        vc1p::P_BENDER_MODE,
        vc1p::P_WAVE,
        vc1p::P_PCM,
        vc1p::P_PW,
        vc1p::P_PW_VELO,
        vc1p::P_PW_LFO_SEL,
        vc1p::P_PW_LFO_DEPTH,
        vc1p::P_PW_AFT,
        vc1p::P_CUTOFF,
        vc1p::P_RESO,
        vc1p::P_TVF_KF,
        vc1p::P_TVF_BIAS_PT,
        vc1p::P_TVF_BIAS_LV,
        vc1p::P_TVF_ENV_DEPTH,
        vc1p::P_TVF_ENV_VELO,
        vc1p::P_TVF_DEPTH_KF,
        vc1p::P_TVF_TIME_KF,
        vc1p::P_TVF_SUSTAIN,
        vc1p::P_TVF_END,
        vc1p::P_TVF_LFO_SEL,
        vc1p::P_TVF_LFO_DEPTH,
        vc1p::P_TVF_AFT,
        vc1p::P_LEVEL,
        vc1p::P_VELO,
        vc1p::P_TVA_BIAS_PT,
        vc1p::P_TVA_BIAS_LV,
        vc1p::P_TVA_SUSTAIN,
        vc1p::P_TVA_END,
        vc1p::P_TVA_VELO_FOLLOW,
        vc1p::P_TVA_TIME_KF,
        vc1p::P_TVA_LFO_SEL,
        vc1p::P_TVA_LFO_DEPTH,
        vc1p::P_TVA_AFT,
        vc1p::C_STRUCTURE,
        vc1p::C_PENV_VELO,
        vc1p::C_PENV_TIME_KF,
        vc1p::C_PENV_SUSTAIN,
        vc1p::C_PENV_END,
        vc1p::C_PITCH_LFO_DEPTH,
        vc1p::C_LEVER,
        vc1p::C_AFT,
        vc1p::C_LFO1_WAVE,
        vc1p::C_LFO1_RATE,
        vc1p::C_LFO1_DELAY,
        vc1p::C_LFO1_SYNC,
        vc1p::C_EQ_LOW_FREQ,
        vc1p::C_EQ_LOW_GAIN,
        vc1p::C_EQ_HIGH_FREQ,
        vc1p::C_EQ_HIGH_Q,
        vc1p::C_EQ_HIGH_GAIN,
        vc1p::C_CHORUS_TYPE,
        vc1p::C_CHORUS_RATE,
        vc1p::C_CHORUS_DEPTH,
        vc1p::C_CHORUS_BALANCE,
        vc1p::C_PARTIAL_MUTE,
        vc1p::C_PARTIAL_BALANCE,
        vc1p::K_KEY_MODE,
        vc1p::K_SPLIT,
        vc1p::K_PORTA_MODE,
        vc1p::K_HOLD_MODE,
        vc1p::K_U_SHIFT,
        vc1p::K_L_SHIFT,
        vc1p::K_U_FINE,
        vc1p::K_L_FINE,
        vc1p::K_BENDER_RANGE,
        vc1p::K_AFT_BEND,
        vc1p::K_PORTA_TIME,
        vc1p::K_OUTPUT_MODE,
        vc1p::K_REVERB_TYPE,
        vc1p::K_REVERB_BAL,
        vc1p::K_TOTAL_VOL,
        vc1p::K_TONE_BAL,
        vc1p::K_CHASE_MODE,
        vc1p::K_CHASE_LEVEL,
        vc1p::K_CHASE_TIME,
        vc1p::K_CHASE_SW,
        vc1p::K_PORTA_SW,
    ];
    /// Every card `Param` of the VC-2 editor's parameter tables.
    const VC2: &[Param] = &[
        vc2p::ALGORITHM,
        vc2p::MFX_SW,
        vc2p::CHO_SW,
        vc2p::REV_SW,
        vc2p::MFX_TYPE,
        vc2p::MFX_LEVEL,
        vc2p::MFX_CHO_SEND,
        vc2p::MFX_REV_SEND,
        vc2p::CHO_TYPE,
        vc2p::CHO_LEVEL,
        vc2p::CHO_REV_SEND,
        vc2p::REV_TYPE,
        vc2p::REV_LEVEL,
        vc2p::PORTA_SW,
        vc2p::PORTA_MODE,
        vc2p::PORTA_TYPE,
        vc2p::PORTA_TIME,
        vc2p::MONO_POLY,
        vc2p::BENDER_RANGE,
        vc2p::GLIDE_TIME,
        vc2p::VIB_TYPE,
        vc2p::VIB_RATE,
        vc2p::GROWL_SW,
        vc2p::GROWL_INTENSITY,
        vc2p::GROWL_SPEED,
        vc2p::GROWL_INTENSITY_MOD,
        vc2p::GROWL_SPEED_MOD,
        vc2p::EQ1_FREQ,
        vc2p::EQ1_Q,
        vc2p::EQ1_GAIN,
        vc2p::EQ2_FREQ,
        vc2p::EQ2_Q,
        vc2p::EQ2_GAIN,
        vc2p::TVA_LEVEL,
        vc2p::TVA_VELO,
        vc2p::TVA_ATTACK,
        vc2p::TVA_ATTACK_VELO,
        vc2p::TVA_RELEASE,
        vc2p::TVA_PAN,
        vc2p::MOD_KEY_MODE,
        vc2p::MOD_PITCH,
        vc2p::MOD_TIME,
        vc2p::MOD_FORMANT,
        vc2p::MOD_SYNC,
        vc2p::MOD_LEVEL,
        vc2p::MOD_PITCH_DEPTH,
        vc2p::MOD_TIME_DEPTH,
        vc2p::MOD_FORMANT_DEPTH,
        vc2p::MOD_LEVEL_DEPTH,
        vc2p::VOC_NATURAL,
        vc2p::VOC_NATURAL_REVERB,
        vc2p::VOC_LEVEL,
        vc2p::VOC_ATTACK,
        vc2p::VOC_RELEASE,
        vc2p::VOC_AUTO_NOTE_ON,
        vc2p::VOC_HOLD,
        vc2p::VOC_UNVOICE_DETECT,
        vc2p::VOC_UNVOICE_LEVEL,
        vc2p::VOC_FORMANT_TYPE,
        vc2p::VOC_TONE,
    ];

    #[test]
    fn every_card_label_reads_back() {
        for p in VC1.iter().chain(VC2) {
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
    }

    impl Screen {
        fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            Self { ctx, time: 0.0 }
        }

        fn frame(
            &mut self,
            key: egui::Id,
            events: Vec<Event>,
            modifiers: Modifiers,
            open: Option<&str>,
            read: &dyn Fn(&str) -> Option<i32>,
        ) -> Option<i32> {
            let raw = RawInput {
                time: Some(self.time),
                modifiers,
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(640.0, 480.0))),
                ..RawInput::default()
            };
            self.time += 0.05;
            let open = open.map(str::to_owned);
            let mut picked = None;
            let _ = self.ctx.run(raw, |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    picked = entry(ui, key, open.clone(), field_at(), read);
                });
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
    fn escape_in_the_field_leaves_an_open_picker_open() {
        let st = NativeUiState {
            picker: Some(ActivePicker::MfxType),
            ..NativeUiState::default()
        };
        let mut s = Screen::new();
        let k = field_key();
        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        assert!(is_open(&s.ctx, k));
        s.frame(
            k,
            vec![key_press(Key::Escape)],
            Modifiers::NONE,
            None,
            &plain_read,
        );
        assert!(!is_open(&s.ctx, k), "the field closes");
        assert_eq!(
            st.picker,
            Some(ActivePicker::MfxType),
            "the picker is unchanged"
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
