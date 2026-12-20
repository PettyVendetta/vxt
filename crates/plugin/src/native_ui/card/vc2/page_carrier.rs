//! CARRIER page: `OSC 1  OSC 2  GROWL` selects the carrier part. An oscillator shows its formant
//! style as the hero word (a click steps it), its sub segment, then value rings in two rows; OSC 2
//! adds its switch, coarse and fine tune. GROWL has its switch, intensity and speed and their mod
//! depths. Portamento, glide, bender and vibrato sit in a quieter row along the bottom.

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Vec2};

use super::params::{self, Osc};
use crate::native_ui::card::{self, CardUiState};
use crate::native_ui::kit::{self, RingSize};
use crate::native_ui::theme;
use crate::native_ui::NativeAction;

/// Draw the CARRIER page inside `rect`.
pub(super) fn draw(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let top = rect.top();
    let selected = st.vc2.carrier;
    if let Some(i) = kit::segment(ui, "vc2_carrier_sel", Pos2::new(rect.left(), top + 8.0), &["OSC 1", "OSC 2", "GROWL"], selected, zerosize_ui::Type::SEGMENT) {
        st.vc2.carrier = i;
    }
    match selected {
        0 => oscillator(ui, rect, st, actions, &params::OSC1, false),
        1 => oscillator(ui, rect, st, actions, &params::OSC2, true),
        _ => growl(ui, rect, st, actions),
    }
    quiet_row(ui, rect, st, actions);
}

/// One oscillator: formant style hero, sub segment, two rows of rings.
fn oscillator(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, osc: &Osc, two: bool) {
    let painter = ui.painter().clone();
    let (left, top) = (rect.left(), rect.top());
    let id = if two { "osc2" } else { "osc1" };

    let _ = kit::spaced_label(&painter, Pos2::new(left, top + 44.0), Align2::LEFT_CENTER, "FORMANT STYLE", 7.5, 1.2, theme::INK_SEC);
    super::hero_word(ui, &format!("{id}_style"), Pos2::new(left, top + 84.0), 40.0, st, actions, &osc.style);

    let sub_x = left + 340.0;
    let _ = kit::spaced_label(&painter, Pos2::new(sub_x, top + 44.0), Align2::LEFT_CENTER, "SUB", 7.5, 1.2, theme::INK_SEC);
    card::words(ui, &format!("{id}_sub"), Pos2::new(sub_x, top + 84.0), zerosize_ui::Type::SEGMENT, st, actions, &osc.sub);

    if let Some(sw) = osc.switch {
        let r = Rect::from_min_size(Pos2::new(rect.right() - 72.0, top + 40.0), Vec2::new(72.0, 16.0));
        card::switch(ui, "osc2_sw", r, "ON", st, actions, &sw);
    }

    let row1 = [
        ("FORMANT", osc.formant),
        ("FORMANT KF", osc.formant_kf),
        ("DETUNE", osc.detune),
        ("PW", osc.pw),
        ("SUB LEVEL", osc.sub_level),
        ("LEVEL", osc.level),
    ];
    super::ring_grid(ui, &format!("{id}_r1"), Pos2::new(left, top + 124.0), rect.width(), 6, RingSize::Small, st, actions, &row1);

    let mut row2 = vec![
        ("PAN", osc.pan),
        ("GLIDE", osc.glide),
        ("VIBRATO", osc.vib),
        (if two { "COARSE" } else { "OCTAVE" }, osc.tune),
    ];
    if let Some(fine) = osc.fine {
        row2.push(("FINE", fine));
    }
    super::ring_grid(ui, &format!("{id}_r2"), Pos2::new(left, top + 200.0), rect.width(), 6, RingSize::Small, st, actions, &row2);
}

/// GROWL: the switch, intensity and speed as large rings, and their mod depths beside them.
fn growl(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let (left, top) = (rect.left(), rect.top());
    let _ = kit::spaced_label(&painter, Pos2::new(left, top + 44.0), Align2::LEFT_CENTER, "GROWL", 7.5, 1.2, theme::INK_SEC);
    let sw = Rect::from_min_size(Pos2::new(left, top + 52.0), Vec2::new(88.0, 20.0));
    card::switch(ui, "growl_sw", sw, "ON", st, actions, &params::GROWL_SW);
    let items = [
        ("INTENSITY", params::GROWL_INTENSITY),
        ("SPEED", params::GROWL_SPEED),
        ("INTENSITY MOD", params::GROWL_INTENSITY_MOD),
        ("SPEED MOD", params::GROWL_SPEED_MOD),
    ];
    super::ring_grid(ui, "growl_r", Pos2::new(left, top + 104.0), rect.width(), 4, RingSize::Large, st, actions, &items);
}

/// Portamento switch and its two segments, then the portamento, bender, glide and vibrato rings in
/// a quieter row along the bottom of every CARRIER page.
fn quiet_row(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let (left, top) = (rect.left(), rect.top());
    let y = top + 284.0;
    let sw = Rect::from_min_size(Pos2::new(left, y - 8.0), Vec2::new(64.0, 16.0));
    card::switch(ui, "porta_sw", sw, "PORTA", st, actions, &params::PORTA_SW);
    let mode_w = card::words(ui, "porta_mode", Pos2::new(left + 84.0, y), zerosize_ui::Type::SEGMENT, st, actions, &params::PORTA_MODE);
    card::words(ui, "porta_type", Pos2::new(left + 84.0 + mode_w + 20.0, y), zerosize_ui::Type::SEGMENT, st, actions, &params::PORTA_TYPE);
    let items = [
        ("PORTA TIME", params::PORTA_TIME),
        ("BENDER", params::BENDER_RANGE),
        ("GLIDE TIME", params::GLIDE_TIME),
        ("VIB TYPE", params::VIB_TYPE),
        ("VIB RATE", params::VIB_RATE),
    ];
    super::ring_grid(ui, "quiet_r", Pos2::new(left, top + 304.0), rect.width(), 5, RingSize::Small, st, actions, &items);
}
