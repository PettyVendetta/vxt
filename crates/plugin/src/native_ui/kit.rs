//! Shared widget kit for the HD editor: value rings, big numerals, spaced labels, segment
//! selectors, capsule toggles and line-graph wells.
//!
//! Colours come from `theme` only. Drag and scroll conventions: a drag maps the
//! value linearly over about 130 px (520 px with Shift), a scroll step moves by one, a double-click
//! opens a field to type the value, Alt-click resets to the caller's default, and a changed value is
//! reported as `Some(new_value)`.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "kit geometry and normalized value math operate on small screen pixel coordinates"
)]

use std::f32::consts::PI;

use nih_plug_egui::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Painter, Pos2, Rect, Response, Sense, Shape, Stroke, StrokeKind, Vec2,
};

use vxt_engine::synth_state::EnvState;

use super::random::AMOUNT_DEFAULT;
use super::theme::{self, font_mono, font_ui_bold};
use super::typed;

/// Ring arc start (bottom-left, 135°) and sweep (270°), in screen coordinates (+Y down).
const RING_START: f32 = 0.75 * PI;
const RING_SWEEP: f32 = 1.50 * PI;

/// Diameter of a value ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingSize {
    /// 64 px, for the E1–E8 controls on HOME.
    Large,
    /// 44 px, for dense rows.
    Small,
    /// 20 px, for the MATRIX rows: no number or caption inside; the page writes its value beside it.
    Mini,
}

impl RingSize {
    #[must_use]
    pub const fn diameter(self) -> f32 {
        match self {
            Self::Large => 64.0,
            Self::Small => 44.0,
            Self::Mini => 20.0,
        }
    }

    /// Height a ring slot needs: the circle, a gap and the caption line under it.
    #[must_use]
    pub const fn slot_height(self) -> f32 {
        match self {
            Self::Large | Self::Small => self.diameter() + 16.0,
            Self::Mini => self.diameter(),
        }
    }

    const fn value_font(self) -> f32 {
        match self {
            Self::Large => 17.0,
            Self::Small => 13.0,
            Self::Mini => 9.0,
        }
    }
}

/// What a value ring edits and how it is shown.
pub struct RingSpec<'a> {
    /// Tiny spaced caption under the ring.
    pub label: &'a str,
    pub value: i32,
    pub min: i32,
    pub max: i32,
    pub default: i32,
    /// Prefix positive values with `+` (bipolar parameters).
    pub signed: bool,
    /// The rect the typed-value field centres on; `None` centres it on the ring.
    pub entry_at: Option<Rect>,
}

/// A 1 px circle with a white dot riding the ring at the value's angle (-135°…+135°), the value in
/// mono numerals in the middle and a tiny spaced label under it. While dragged, the dot and the arc
/// from the start angle to the dot turn orange.
///
/// `rect` is the slot: the ring sits centred at its top, the label under it. Returns `Some(new)`
/// when the user drags, scrolls, types or resets the value. Double-click to type, Alt-click to reset.
pub fn value_ring(ui: &mut egui::Ui, id_salt: &str, rect: Rect, size: RingSize, spec: &RingSpec<'_>) -> Option<i32> {
    let signed = spec.signed;
    value_ring_with(ui, id_salt, rect, size, spec, &|v| if signed && v > 0 { format!("+{v}") } else { v.to_string() })
}

/// [`value_ring`] with the value in the middle written by `text` (a note name, a word, a unit), for
/// values whose raw number means nothing to a player.
pub fn value_ring_with(
    ui: &mut egui::Ui,
    id_salt: &str,
    rect: Rect,
    size: RingSize,
    spec: &RingSpec<'_>,
    text: &dyn Fn(i32) -> String,
) -> Option<i32> {
    let dia = size.diameter();
    let center = Pos2::new(rect.center().x, rect.top() + dia * 0.5);
    let circle = Rect::from_center_size(center, Vec2::splat(dia));
    let id = ui.id().with(("kit_ring", id_salt));
    let response = ui.interact(circle, id, Sense::click_and_drag());
    let key = typing_key(ui, id_salt);

    let span = (spec.max - spec.min).max(1) as f32;
    let mut next: Option<i32> = None;

    if typed::alt_clicked(ui, &response) {
        let clamped = spec.default.clamp(spec.min, spec.max);
        if clamped != spec.value {
            next = Some(clamped);
        }
    } else if !response.double_clicked() && !typed::is_open(ui.ctx(), key) {
        // The fractional value accumulates in egui memory so small drags add up.
        let acc_id = id.with("acc");
        if response.drag_started() {
            ui.ctx().data_mut(|m| m.insert_temp(acc_id, spec.value as f32));
        }
        if response.dragged() {
            let delta = response.drag_delta();
            let fine = ui.input(|i| i.modifiers.shift);
            let pixels_full = if fine { 520.0 } else { 130.0 };
            let dv = (delta.x * 0.5 - delta.y) * (span / pixels_full);
            let mut acc: f32 = ui.ctx().data_mut(|m| m.get_temp(acc_id).unwrap_or(spec.value as f32));
            acc = (acc + dv).clamp(spec.min as f32, spec.max as f32);
            ui.ctx().data_mut(|m| m.insert_temp(acc_id, acc));
            let rounded = acc.round() as i32;
            if rounded != spec.value {
                next = Some(rounded);
            }
        }
        if response.hovered() {
            let scroll = ui.input_mut(|i| {
                let s = i.smooth_scroll_delta.y;
                if s.abs() > 0.01 {
                    i.smooth_scroll_delta.y = 0.0;
                }
                s
            });
            if scroll.abs() > 0.5 {
                let step = if scroll > 0.0 { 1 } else { -1 };
                let stepped = (spec.value + step).clamp(spec.min, spec.max);
                if stepped != spec.value {
                    next = Some(stepped);
                }
            }
        }
    }

    // Double-click opens the field over the ring with the value as shown; Enter sets what it reads.
    let double_clicked = response.double_clicked() && !ui.input(|i| i.modifiers.alt);
    let open = double_clicked.then(|| text(spec.value));
    let read = |t: &str| typed::read(t, spec.min, spec.max, text);
    if let Some(v) = typed::entry(ui, key, open, spec.entry_at.unwrap_or(circle), &read) {
        next = Some(v);
    }
    let editing = typed::is_open(ui.ctx(), key);

    let shown = next.unwrap_or(spec.value).clamp(spec.min, spec.max);
    let norm = ((shown - spec.min) as f32 / span).clamp(0.0, 1.0);
    let dragging = response.dragged();
    let active = response.hovered() || dragging;
    let r = dia * 0.5 - 1.0;
    let angle = RING_START + norm * RING_SWEEP;

    let painter = ui.painter();
    painter.circle_stroke(center, r, Stroke::new(1.0_f32, if active { theme::INK_SEC } else { theme::HAIRLINE_HI }));
    if dragging && angle - RING_START > 0.02 {
        let segs = ((angle - RING_START) / RING_SWEEP * 40.0).ceil().max(2.0) as usize;
        painter.add(Shape::line(arc_points(center, r, RING_START, angle, segs), Stroke::new(1.5_f32, theme::ACCENT)));
    }
    let dot = center + Vec2::new(angle.cos(), angle.sin()) * r;
    painter.circle_filled(dot, 2.5, if dragging { theme::ACCENT } else { theme::INK });

    if size != RingSize::Mini {
        if !editing {
            let text = text(shown);
            // Longer words step the size down so they stay inside the ring.
            let chars = text.chars().count().max(1) as f32;
            let font_size = size.value_font().min(dia * 0.62 / (chars * 0.6));
            painter.text(
                center,
                Align2::CENTER_CENTER,
                text,
                font_mono(painter, font_size),
                if dragging { theme::ACCENT } else { theme::INK },
            );
        }
        let _ = spaced_label(
            painter,
            Pos2::new(rect.center().x, center.y + dia * 0.5 + 8.0),
            Align2::CENTER_CENTER,
            spec.label,
            7.5,
            1.2,
            if active { theme::INK } else { theme::INK_SEC },
        );
    }

    next
}

/// The key of a ring's typed-value field: the same one [`value_ring_with`] uses for `id_salt`.
fn typing_key(ui: &egui::Ui, id_salt: &str) -> egui::Id {
    ui.id().with(("kit_ring", id_salt)).with("typed")
}

/// Whether the ring `id_salt` is being typed into. Its value is then not drawn beside the ring.
#[must_use]
pub fn ring_typing(ui: &egui::Ui, id_salt: &str) -> bool {
    typed::is_open(ui.ctx(), typing_key(ui, id_salt))
}

/// A ring that does not exist for this effect or patch: the outline in hairline with a dim dash
/// inside, the same size and place as a live ring so that rows keep their rhythm.
pub fn empty_ring(painter: &Painter, slot: Rect, size: RingSize) {
    let dia = size.diameter();
    let center = Pos2::new(slot.center().x, slot.top() + dia * 0.5);
    painter.circle_stroke(center, dia * 0.5 - 1.0, Stroke::new(1.0_f32, theme::HAIRLINE));
    painter.text(center, Align2::CENTER_CENTER, "—", font_mono(painter, size.value_font()), theme::INK_MUTED);
}

/// Big mono numeral (use 64–96 px for hero values). Returns the drawn rect so a caller can place a
/// unit or label beside it.
#[must_use]
pub fn big_numeral(painter: &Painter, pos: Pos2, align: Align2, text: &str, size: f32, color: Color32) -> Rect {
    painter.text(pos, align, text, font_mono(painter, size), color)
}

/// The rect a numeral drawn as `text` at `pos` with `align`, in `size`-point mono, covers.
#[must_use]
pub(crate) fn numeral_rect(painter: &Painter, pos: Pos2, align: Align2, text: &str, size: f32) -> Rect {
    let galley = painter.layout_no_wrap(text.to_owned(), font_mono(painter, size), Color32::WHITE);
    align.anchor_size(pos, galley.size())
}

/// The rect `text` takes drawn in `font` at `pos` with `align`: the rect a typed field centres on.
#[must_use]
pub fn text_rect(painter: &Painter, pos: Pos2, align: Align2, text: &str, font: FontId) -> Rect {
    let galley = painter.layout_no_wrap(text.to_owned(), font, Color32::WHITE);
    align.anchor_size(pos, galley.size())
}

/// The rect [`spaced_label`] takes drawn with `text` at `pos` and `align`, letter spacing included.
#[must_use]
pub fn spaced_rect(painter: &Painter, pos: Pos2, align: Align2, text: &str, size: f32, spacing: f32) -> Rect {
    let font = font_mono(painter, size);
    let width = spaced_width(painter, &font, text, spacing);
    let height = painter.layout_no_wrap(text.to_owned(), font, Color32::WHITE).size().y;
    align.anchor_size(pos, nih_plug_egui::egui::vec2(width, height))
}

/// Tiny uppercase label with letter spacing, drawn per character (egui has no tracking).
/// `spacing` is the extra gap in points between characters. Returns the drawn width.
#[must_use]
pub fn spaced_label(painter: &Painter, pos: Pos2, align: Align2, text: &str, size: f32, spacing: f32, color: Color32) -> f32 {
    let font = font_mono(painter, size);
    let width = spaced_width(painter, &font, text, spacing);
    let x_factor = match align.x() {
        Align::Min => 0.0,
        Align::Center => 0.5,
        Align::Max => 1.0,
    };
    let mut x = pos.x - width * x_factor;
    let anchor = Align2([Align::Min, align.y()]);
    for c in text.chars() {
        let glyph_w = painter.fonts(|f| f.glyph_width(&font, c));
        painter.text(Pos2::new(x, pos.y), anchor, c.to_string(), font.clone(), color);
        x += glyph_w + spacing;
    }
    width
}

/// Width in points of `text` in `font` with no extra spacing.
#[must_use]
pub fn text_width(painter: &Painter, font: &FontId, text: &str) -> f32 {
    painter.fonts(|f| text.chars().map(|c| f.glyph_width(font, c)).sum())
}

fn spaced_width(painter: &Painter, font: &FontId, text: &str, spacing: f32) -> f32 {
    let n = text.chars().count();
    text_width(painter, font, text) + spacing * n.saturating_sub(1) as f32
}

/// Gap between the options of a segment selector.
pub const SEGMENT_GAP: f32 = 14.0;

/// Width of a segment selector with these options (for laying out the row around it).
#[must_use]
pub fn segment_width(painter: &Painter, options: &[&str], size: f32) -> f32 {
    let font = font_mono(painter, size);
    let words: f32 = options.iter().map(|o| spaced_width(painter, &font, o, 1.0)).sum();
    words + SEGMENT_GAP * options.len().saturating_sub(1) as f32
}

/// Segment selector: options in a row (`1  2  MOD`), the selected one in orange, the rest grey.
/// `origin` is the left end of the baseline centre. Returns `Some(index)` when a different option
/// is clicked.
pub fn segment(ui: &mut egui::Ui, id_salt: &str, origin: Pos2, options: &[&str], selected: usize, size: f32) -> Option<usize> {
    let font = font_mono(ui.painter(), size);
    let pad = 4.0_f32;
    let mut x = origin.x;
    let mut picked = None;
    for (i, &label) in options.iter().enumerate() {
        let w = spaced_width(ui.painter(), &font, label, 1.0);
        let hit = Rect::from_min_max(Pos2::new(x - pad, origin.y - size), Pos2::new(x + w + pad, origin.y + size));
        let resp = ui.interact(hit, ui.id().with(("kit_seg", id_salt, i)), Sense::click());
        let is_sel = i == selected;
        let color = if is_sel {
            theme::ACCENT
        } else if resp.hovered() {
            theme::INK
        } else {
            theme::INK_SEC
        };
        let _ = spaced_label(ui.painter(), Pos2::new(x, origin.y), Align2::LEFT_CENTER, label, size, 1.0, color);
        if resp.clicked() && !is_sel {
            picked = Some(i);
        }
        x += w + SEGMENT_GAP;
    }
    picked
}

/// Outline capsule toggle. On: ink caption with a dot at the left end. Off: muted caption. Returns
/// `true` when clicked (the caller flips its own state).
pub fn toggle(ui: &mut egui::Ui, id_salt: &str, rect: Rect, label: &str, on: bool) -> bool {
    let resp = ui.interact(rect, ui.id().with(("kit_toggle", id_salt)), Sense::click());
    let hot = resp.hovered();
    let painter = ui.painter();
    let radius = CornerRadius::same((rect.height() * 0.5).round().clamp(0.0, 255.0) as u8);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, if hot { theme::INK_SEC } else { theme::HAIRLINE_HI }),
        StrokeKind::Inside,
    );
    let text_x = rect.left() + if on { 16.0 } else { 9.0 };
    if on {
        painter.circle_filled(Pos2::new(rect.left() + 8.0, rect.center().y), 2.2, theme::INK);
    }
    let color = if on {
        theme::INK
    } else if hot {
        theme::INK_SEC
    } else {
        theme::INK_MUTED
    };
    let _ = spaced_label(painter, Pos2::new(text_x, rect.center().y), Align2::LEFT_CENTER, label, 7.5, 0.6, color);
    resp.clicked()
}

/// Outlined push button with a spaced caption, centred in `rect`. A disabled button keeps its outline
/// and caption muted and does not react. Returns `true` when clicked.
pub fn outline_button(ui: &mut egui::Ui, id_salt: &str, rect: Rect, label: &str, enabled: bool) -> bool {
    let resp = ui.interact(rect, ui.id().with(("kit_button", id_salt)), if enabled { Sense::click() } else { Sense::hover() });
    let hot = enabled && resp.hovered();
    let painter = ui.painter();
    let stroke = if hot { theme::INK_SEC } else { theme::HAIRLINE_HI };
    painter.rect_stroke(rect, CornerRadius::same(2), Stroke::new(1.0_f32, stroke), StrokeKind::Inside);
    let color = if !enabled {
        theme::INK_MUTED
    } else if hot {
        theme::INK_SEC
    } else {
        theme::INK
    };
    let _ = spaced_label(painter, rect.center(), Align2::CENTER_CENTER, label, 7.5, 1.0, color);
    enabled && resp.clicked()
}

/// `value` (`0.0..=1.0`) as the slider shows it: `25%`.
#[must_use]
fn amount_text(value: f32) -> String {
    format!("{}%", (clamp_unit(value) * 100.0).round() as u32)
}

fn clamp_unit(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

/// The percent accumulator after a drag of `dx` points over a track `track_w` points wide: the whole
/// track is 0–100 %, and the result stays in that range.
#[must_use]
fn drag_percent(acc: f32, dx: f32, track_w: f32) -> f32 {
    if track_w > 0.0 { (acc + dx * 100.0 / track_w).clamp(0.0, 100.0) } else { acc }
}

/// `value` moved by `steps` whole percent, rounded to a whole percent first and kept in `0.0..=1.0`.
#[must_use]
fn step_percent(value: f32, steps: f32) -> f32 {
    ((clamp_unit(value) * 100.0).round() + steps).clamp(0.0, 100.0) / 100.0
}

/// Amount slider for a `0.0..=1.0` fraction, drawn like the FX level bar: a 2 px TRACK line with an
/// ACCENT fill, and the value as `25%` in mono 9.5 pt at the right end of `rect`. A drag maps the
/// track onto 0–100 % and keeps the sub-percent remainder in egui memory, as the BPM readout does; a
/// scroll step moves by one percent. A double-click on the `NN%` readout opens the typed-value field
/// over the drawn percentage (`0..=100`, a `%` is optional); a double-click on the track does nothing.
/// Alt-click resets to `default`. Returns `true` when `value` changed.
pub(crate) fn amount_slider(ui: &mut egui::Ui, id: egui::Id, rect: Rect, value: &mut f32, default: f32) -> bool {
    let painter = ui.painter().clone();
    let font = font_mono(&painter, 9.5);
    // The track stops short of a `100%` reserve, so it does not move as the text changes width.
    let reserve = text_width(&painter, &font, "100%");
    let mid = rect.center().y;
    let track = Rect::from_min_max(Pos2::new(rect.left(), mid - 1.0), Pos2::new(rect.right() - reserve - 8.0, mid + 1.0));
    let readout = Rect::from_min_max(Pos2::new(rect.right() - reserve, rect.top()), rect.right_bottom());
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    let key = id.with("typed");
    let acc_id = id.with("acc");
    let before = *value;
    let on_readout = resp.interact_pointer_pos().is_some_and(|p| readout.contains(p));
    let double_clicked = resp.double_clicked() && on_readout && !ui.input(|i| i.modifiers.alt);
    if typed::alt_clicked(ui, &resp) {
        *value = clamp_unit(default);
    } else if !double_clicked && !typed::is_open(ui.ctx(), key) {
        if resp.drag_started() {
            ui.ctx().data_mut(|m| m.insert_temp(acc_id, clamp_unit(*value) * 100.0));
        }
        if resp.dragged() {
            let acc: f32 = ui.ctx().data_mut(|m| m.get_temp(acc_id)).unwrap_or(clamp_unit(*value) * 100.0);
            let acc = drag_percent(acc, resp.drag_delta().x, track.width());
            ui.ctx().data_mut(|m| m.insert_temp(acc_id, acc));
            *value = acc / 100.0;
        }
        if resp.hovered() {
            let scroll = ui.input_mut(|i| {
                let s = i.smooth_scroll_delta.y;
                if s.abs() > 0.01 {
                    i.smooth_scroll_delta.y = 0.0;
                }
                s
            });
            if scroll.abs() > 0.5 {
                *value = step_percent(*value, if scroll > 0.0 { 1.0 } else { -1.0 });
            }
        }
    }

    let shown = amount_text(*value);
    let at = numeral_rect(&painter, Pos2::new(rect.right(), mid), Align2::RIGHT_CENTER, &shown, 9.5);
    let open = double_clicked.then_some(shown);
    let read = |t: &str| typed::read(t, 0, 100, &|v| v.to_string());
    if let Some(v) = typed::entry(ui, key, open, at, &read) {
        *value = clamp_unit(v as f32 / 100.0);
    }
    let editing = typed::is_open(ui.ctx(), key);

    let hot = resp.hovered() || resp.dragged();
    let painter = ui.painter();
    painter.rect_filled(track, CornerRadius::ZERO, theme::TRACK);
    let fill = Rect::from_min_size(track.min, Vec2::new(track.width() * clamp_unit(*value), track.height()));
    painter.rect_filled(fill, CornerRadius::ZERO, theme::ACCENT);
    let color = if hot { theme::ACCENT } else { theme::INK };
    if !editing {
        painter.text(Pos2::new(rect.right(), mid), Align2::RIGHT_CENTER, amount_text(*value), font, color);
    }
    value.to_bits() != before.to_bits()
}

/// Width of the RANDOM button, wide enough for its progress caption; and of UNDO.
const RANDOM_W: f32 = 112.0;
const UNDO_W: f32 = 48.0;

/// What the RANDOM/UNDO row shows.
pub(crate) struct RandomControls<'a> {
    /// `RANDOM` or the progress caption.
    pub caption: &'a str,
    /// `Some` while a run is in progress: the 2 px ACCENT bar along RANDOM's bottom edge.
    pub fraction: Option<f32>,
    /// The `MUTED` tag 20 px above RANDOM.
    pub muted: bool,
    pub can_roll: bool,
    pub can_undo: bool,
}

/// The AMOUNT label and slider, RANDOM (112 px) and UNDO (48 px) ending at `right`, centred on `cy`.
/// Widget ids are `"{id}_amount"`, `"{id}_random"`, `"{id}_undo"`. Returns (RANDOM clicked, UNDO clicked).
pub(crate) fn random_controls(
    ui: &mut egui::Ui,
    id: &str,
    x: f32,
    right: f32,
    cy: f32,
    amount: &mut f32,
    c: &RandomControls<'_>,
) -> (bool, bool) {
    let undo_r = Rect::from_min_max(Pos2::new(right - UNDO_W, cy - 9.0), Pos2::new(right, cy + 9.0));
    let random_r = Rect::from_min_max(Pos2::new(undo_r.left() - 6.0 - RANDOM_W, cy - 9.0), Pos2::new(undo_r.left() - 6.0, cy + 9.0));

    let aw = spaced_label(ui.painter(), Pos2::new(x, cy), Align2::LEFT_CENTER, "AMOUNT", 7.5, 1.0, theme::INK_SEC);
    let slider_r = Rect::from_min_max(Pos2::new(x + aw + 8.0, cy - 8.0), Pos2::new(random_r.left() - 12.0, cy + 8.0));
    let _ = amount_slider(ui, ui.id().with(format!("{id}_amount")), slider_r, amount, AMOUNT_DEFAULT);

    if c.muted {
        // On the category line, above RANDOM: the slider keeps its width while the output is muted.
        let _ = spaced_label(ui.painter(), Pos2::new(random_r.left(), cy - 20.0), Align2::LEFT_CENTER, "MUTED", 7.5, 1.0, theme::ACCENT);
    }
    let random = outline_button(ui, &format!("{id}_random"), random_r, c.caption, c.can_roll);
    if let Some(fraction) = c.fraction {
        let fill = Rect::from_min_size(
            Pos2::new(random_r.left(), random_r.bottom() - 2.0),
            Vec2::new(random_r.width() * fraction.clamp(0.0, 1.0), 2.0),
        );
        ui.painter().rect_filled(fill, 0.0, theme::ACCENT);
    }
    let undo = outline_button(ui, &format!("{id}_undo"), undo_r, "UNDO", c.can_undo);
    (random, undo)
}

/// Line-graph well: dotted grid, a white 1.5 px polyline and optional draggable nodes.
///
/// Points are normalized to the well: `x` 0 (left) to 1 (right), `y` 0 (bottom) to 1 (top).
/// `nodes` are drawn as white dots (orange while dragged). Returns `Some((index, new_point))` for
/// the node being dragged this frame, with the point in the same normalized space.
pub fn line_graph(ui: &mut egui::Ui, id_salt: &str, rect: Rect, line: &[Pos2], nodes: &[Pos2]) -> Option<(usize, Pos2)> {
    let to_screen = |p: Pos2| {
        Pos2::new(
            rect.left() + p.x.clamp(0.0, 1.0) * rect.width(),
            rect.bottom() - p.y.clamp(0.0, 1.0) * rect.height(),
        )
    };

    let mut changed = None;
    let mut responses: Vec<(Pos2, Response)> = Vec::with_capacity(nodes.len());
    for (i, &n) in nodes.iter().enumerate() {
        let sp = to_screen(n);
        let resp = ui.interact(Rect::from_center_size(sp, Vec2::splat(16.0)), ui.id().with(("kit_node", id_salt, i)), Sense::drag());
        if resp.dragged()
            && let Some(ptr) = ui.input(|inp| inp.pointer.interact_pos())
        {
            changed = Some((
                i,
                Pos2::new(
                    ((ptr.x - rect.left()) / rect.width()).clamp(0.0, 1.0),
                    ((rect.bottom() - ptr.y) / rect.height()).clamp(0.0, 1.0),
                ),
            ));
        }
        responses.push((sp, resp));
    }

    let painter = ui.painter();
    for i in 1..8 {
        for j in 1..4 {
            let p = Pos2::new(rect.left() + rect.width() * (i as f32 / 8.0), rect.top() + rect.height() * (j as f32 / 4.0));
            painter.circle_filled(p, 0.6, theme::GRID);
        }
    }
    if line.len() >= 2 {
        let pts: Vec<Pos2> = line.iter().map(|&p| to_screen(p)).collect();
        painter.add(Shape::line(pts, Stroke::new(1.5_f32, theme::INK)));
    }
    for (sp, resp) in &responses {
        if resp.dragged() {
            painter.circle_filled(*sp, 3.2, theme::ACCENT);
        } else {
            painter.circle_filled(*sp, 2.4, theme::INK);
        }
    }

    changed
}

/// Minimum width of an attack, decay or release segment, as a fraction of the well.
const ENV_MIN_SEG: f32 = 0.07;
/// Width of the sustain plateau, as a fraction of the well (fixed).
const ENV_HOLD: f32 = 0.14;
/// Width added per full-scale (127) value on top of the minimum, so that three full segments and
/// the plateau fill the well exactly.
const ENV_SCALE: f32 = (1.0 - ENV_HOLD - 3.0 * ENV_MIN_SEG) / 3.0;

/// Width of an attack, decay or release segment for a `0..=127` value.
fn seg_width(v: u8) -> f32 {
    ENV_MIN_SEG + ENV_SCALE * f32::from(v.min(127)) / 127.0
}

/// The `0..=127` value whose segment is `w` wide (the inverse of [`seg_width`], clamped).
fn seg_value(w: f32) -> u8 {
    ((w - ENV_MIN_SEG) / ENV_SCALE * 127.0).round().clamp(0.0, 127.0) as u8
}

/// Node x positions of an envelope in well units: attack top, decay end, plateau end.
fn env_stops(e: EnvState) -> (f32, f32, f32) {
    let ax = seg_width(e.attack);
    let dx = ax + seg_width(e.decay);
    (ax, dx, dx + ENV_HOLD)
}

/// Polyline and draggable nodes of an envelope in normalized well coordinates (`x` 0 left to 1
/// right, `y` 0 bottom to 1 top). Attack, decay and release each take a minimum width plus a share
/// that grows with the value; the sustain plateau takes a fixed width. The line starts at the
/// bottom left and, after the release, runs flat along the bottom to the right edge, so it always
/// spans the whole well. Nodes are attack (top), decay/sustain and release (bottom).
#[must_use]
pub fn env_points(e: EnvState) -> (Vec<Pos2>, Vec<Pos2>) {
    let (ax, dx, hx) = env_stops(e);
    let rx = hx + seg_width(e.release);
    let s = f32::from(e.sustain.min(127)) / 127.0;
    let line = vec![Pos2::ZERO, Pos2::new(ax, 1.0), Pos2::new(dx, s), Pos2::new(hx, s), Pos2::new(rx, 0.0), Pos2::new(1.0, 0.0)];
    let nodes = vec![Pos2::new(ax, 1.0), Pos2::new(dx, s), Pos2::new(rx, 0.0)];
    (line, nodes)
}

/// The envelope after dragging `node` (0 attack, 1 decay and sustain, 2 release) to the normalized
/// point `p`. Pure, so the mapping can be tested without a UI.
#[must_use]
pub fn env_drag(e: EnvState, node: usize, p: Pos2) -> EnvState {
    let (ax, _, hx) = env_stops(e);
    let mut out = e;
    match node {
        0 => out.attack = seg_value(p.x),
        1 => {
            out.decay = seg_value(p.x - ax);
            out.sustain = (p.y.clamp(0.0, 1.0) * 127.0).round() as u8;
        }
        _ => out.release = seg_value(p.x - hx),
    }
    out
}

/// Envelope line graph with draggable nodes. Returns the envelope after a drag this frame (the
/// caller compares it with `e` and writes the fields that changed).
pub fn env_graph(ui: &mut egui::Ui, id_salt: &str, rect: Rect, e: EnvState) -> Option<EnvState> {
    let (line, nodes) = env_points(e);
    let (node, p) = line_graph(ui, id_salt, rect, &line, &nodes)?;
    Some(env_drag(e, node, p))
}

/// Chevron of `size` centred at `c`: `dir` `-1` points left, `1` right, anything else down.
pub fn draw_chevron(painter: &Painter, c: Pos2, size: f32, dir: i8, color: Color32) {
    let pts = match dir {
        -1 => vec![
            Pos2::new(c.x - size * 0.55, c.y),
            Pos2::new(c.x + size * 0.45, c.y - size * 0.65),
            Pos2::new(c.x + size * 0.45, c.y + size * 0.65),
        ],
        1 => vec![
            Pos2::new(c.x + size * 0.55, c.y),
            Pos2::new(c.x - size * 0.45, c.y - size * 0.65),
            Pos2::new(c.x - size * 0.45, c.y + size * 0.65),
        ],
        _ => vec![
            Pos2::new(c.x, c.y + size * 0.5),
            Pos2::new(c.x - size * 0.65, c.y - size * 0.4),
            Pos2::new(c.x + size * 0.65, c.y - size * 0.4),
        ],
    };
    painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

fn arc_points(center: Pos2, radius: f32, start: f32, end: f32, segments: usize) -> Vec<Pos2> {
    let n = segments.max(2);
    (0..=n)
        .map(|i| {
            let a = start + (i as f32 / n as f32) * (end - start);
            Pos2::new(center.x + radius * a.cos(), center.y + radius * a.sin())
        })
        .collect()
}

/// Left x of each label in a justified ("space-between") row: the first starts at `left`, the last
/// ends at `right`, and the gaps between neighbours are equal. A single label is centred.
#[must_use]
fn nav_positions(widths: &[f32], left: f32, right: f32) -> Vec<f32> {
    match widths {
        [] => Vec::new(),
        [only] => vec![left + ((right - left) - only) * 0.5],
        _ => {
            let total: f32 = widths.iter().sum();
            let gap = (right - left - total) / (widths.len() - 1) as f32;
            let mut x = left;
            widths
                .iter()
                .map(|w| {
                    let at = x;
                    x += w + gap;
                    at
                })
                .collect()
        }
    }
}

/// The navigation line: `labels` spread edge to edge inside `margin` on each side, with a hairline
/// on the top edge of `rect`. The active label is ink with an orange dot above it, the rest grey
/// (ink while hovered). Returns `Some(index)` when a label other than `active` is clicked.
///
/// Each label's click area runs from the midpoint of the gap on its left to the midpoint of the gap
/// on its right (the row's ends reach `rect`'s edges), so there are no dead zones.
pub fn nav_line(ui: &mut egui::Ui, id_salt: &str, rect: Rect, labels: &[&str], active: usize, margin: f32) -> Option<usize> {
    let painter = ui.painter().clone();
    painter.line_segment([rect.left_top(), rect.right_top()], Stroke::new(1.0_f32, theme::HAIRLINE));
    let font = font_mono(&painter, 9.0);
    let widths: Vec<f32> = labels.iter().map(|label| spaced_width(&painter, &font, label, 2.0)).collect();
    let xs = nav_positions(&widths, rect.left() + margin, rect.right() - margin);
    let mut picked = None;
    for (i, label) in labels.iter().enumerate() {
        let (x, w) = (xs[i], widths[i]);
        let lo = if i == 0 { rect.left() } else { (xs[i - 1] + widths[i - 1] + x) * 0.5 };
        let hi = if i + 1 == labels.len() { rect.right() } else { (x + w + xs[i + 1]) * 0.5 };
        let hit = Rect::from_min_max(Pos2::new(lo, rect.top() + 1.0), Pos2::new(hi, rect.bottom()));
        let resp = ui.interact(hit, ui.id().with((id_salt, i)), Sense::click());
        let is_active = i == active;
        let color = if is_active || resp.hovered() { theme::INK } else { theme::INK_SEC };
        let _ = spaced_label(&painter, Pos2::new(x, rect.top() + 26.0), Align2::LEFT_CENTER, label, 9.0, 2.0, color);
        if is_active {
            painter.circle_filled(Pos2::new(x + w * 0.5, rect.top() + 8.0), 2.5, theme::ACCENT);
        }
        if resp.clicked() && !is_active {
            picked = Some(i);
        }
    }
    picked
}

/// Whether the labels of a navigation line `width` wide fit with `margin` at each end, as `nav_line`
/// sets them (9 pt, 2 pt letter spacing), and with at least 12 pt between neighbours.
#[cfg(test)]
pub(crate) fn nav_labels_fit(labels: &[&str], width: f32, margin: f32) -> bool {
    const MIN_GAP: f32 = 12.0;
    let ctx = nih_plug_egui::egui::Context::default();
    ctx.set_fonts(crate::skin::fonts());
    let mut fits = false;
    let _ = ctx.run(nih_plug_egui::egui::RawInput::default(), |ctx| {
        nih_plug_egui::egui::CentralPanel::default().show(ctx, |ui| {
            let painter = ui.painter();
            let font = font_mono(painter, 9.0);
            let total: f32 = labels.iter().map(|label| spaced_width(painter, &font, label, 2.0)).sum();
            let gaps = MIN_GAP * labels.len().saturating_sub(1) as f32;
            fits = total + gaps <= width - 2.0 * margin;
        });
    });
    fits
}

/// Patch list columns and rows: 4 × 16 cells per page.
const PATCH_COLS: usize = 4;
const PATCH_ROWS: usize = 16;
/// Gap between one column's name and the next column's number.
const PATCH_COL_GAP: f32 = 12.0;
/// Gap between a patch number and its name.
const PATCH_NUM_GAP: f32 = 8.0;

/// A patch list: `entries` (number label, name) in 4 × 16 cells across `grid`, entry `k` in cell
/// `k`. A `None` name draws a dash. `loaded` is the entry drawn in ACCENT; a hovered cell lights up
/// with a faint background. Returns the hovered and the clicked entry index.
pub fn patch_list(ui: &mut egui::Ui, id_salt: &str, grid: Rect, entries: &[(String, Option<String>)], loaded: Option<usize>) -> (Option<usize>, Option<usize>) {
    let cell_w = grid.width() / PATCH_COLS as f32;
    let cell_h = grid.height() / PATCH_ROWS as f32;
    let painter = ui.painter().clone();
    let num_font = font_mono(&painter, 11.0);
    let name_font = theme::font_ui(&painter, 12.0);

    let mut hovered = None;
    let mut clicked = None;
    for (k, (number, name)) in entries.iter().enumerate() {
        let (row, col) = (k / PATCH_COLS, k % PATCH_COLS);
        let cell = Rect::from_min_size(Pos2::new(grid.left() + col as f32 * cell_w, grid.top() + row as f32 * cell_h), Vec2::new(cell_w, cell_h));
        let resp = ui.interact(cell, ui.id().with((id_salt, k)), Sense::click());
        let is_loaded = loaded == Some(k);
        if resp.hovered() {
            hovered = Some(k);
            painter.rect_filled(cell, CornerRadius::same(2), theme::with_alpha(theme::INK, 10));
        }

        let number_color = if is_loaded { theme::ACCENT } else { theme::INK_SEC };
        painter.text(Pos2::new(cell.left(), cell.center().y), Align2::LEFT_CENTER, number, num_font.clone(), number_color);
        let name_x = cell.left() + text_width(&painter, &num_font, number) + PATCH_NUM_GAP;
        let (text, color) = match name {
            Some(name) => {
                let max_w = cell.right() - PATCH_COL_GAP - name_x;
                let color = if is_loaded {
                    theme::ACCENT
                } else if resp.hovered() {
                    theme::INK
                } else {
                    theme::INK_SEC
                };
                (ellipsize(&painter, &name_font, name, max_w), color)
            }
            None => ("—".to_owned(), theme::INK_MUTED),
        };
        painter.text(Pos2::new(name_x, cell.center().y), Align2::LEFT_CENTER, text, name_font.clone(), color);

        if resp.clicked() {
            clicked = Some(k);
        }
    }
    (hovered, clicked)
}

/// `text` as it fits in `max_w` in `font`: cut short and ended with "…" when it is too wide.
#[must_use]
pub fn ellipsize(painter: &Painter, font: &FontId, text: &str, max_w: f32) -> String {
    let width = |s: &str| text_width(painter, font, s);
    if width(text) <= max_w {
        return text.to_owned();
    }
    let mut shown = text.to_owned();
    while !shown.is_empty() && width(&format!("{shown}…")) > max_w {
        shown.pop();
    }
    format!("{shown}…")
}

/// The name at the largest size from `max` down to `min` that fits `max_w`; ellipsised if still too
/// wide. Returns the text and the size.
#[must_use]
pub fn fit_name(painter: &Painter, text: &str, max_w: f32, max: f32, min: f32) -> (String, f32) {
    let width = |s: &str, size: f32| text_width(painter, &font_ui_bold(painter, size), s);
    let mut shown = text.to_owned();
    let mut size = max;
    if width(&shown, size) > max_w {
        size = (max * max_w / width(&shown, max)).clamp(min, max);
    }
    if width(&shown, size) > max_w {
        while !shown.is_empty() && width(&format!("{shown}…"), size) > max_w {
            shown.pop();
        }
        shown.push('…');
    }
    (shown, size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nih_plug_egui::egui::{CentralPanel, Event, Key, Modifiers, PointerButton, RawInput};

    fn env(a: u8, d: u8, s: u8, r: u8) -> EnvState {
        EnvState { attack: a, decay: d, sustain: s, release: r }
    }

    fn spec(value: i32, min: i32, max: i32, default: i32) -> RingSpec<'static> {
        RingSpec { label: "", value, min, max, default, signed: false, entry_at: None }
    }

    fn plain(v: i32) -> String {
        v.to_string()
    }

    fn on_off(v: i32) -> String {
        ["OFF", "ON"][v as usize].to_owned()
    }

    fn ring_rect() -> Rect {
        Rect::from_min_size(Pos2::new(200.0, 100.0), Vec2::new(120.0, 80.0))
    }

    fn ring_centre() -> Pos2 {
        Pos2::new(ring_rect().center().x, ring_rect().top() + RingSize::Large.diameter() * 0.5)
    }

    fn text(s: &str) -> Event {
        Event::Text(s.to_owned())
    }

    fn enter() -> Event {
        Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }

    /// Press and release on the ring centre, in one frame.
    fn click() -> Vec<Event> {
        let pos = ring_centre();
        let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        vec![Event::PointerMoved(pos), button(true), button(false)]
    }

    /// Drives one ring on a 640 × 480 screen, advancing the time 0.05 s a frame so two clicks land
    /// inside egui's double-click window.
    struct Screen {
        ctx: egui::Context,
        time: f64,
        typing: bool,
    }

    impl Screen {
        fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            Self { ctx, time: 0.0, typing: false }
        }

        /// One frame of the ring `"test_ring"` showing `spec`; returns the value the ring took.
        fn frame(&mut self, events: Vec<Event>, modifiers: Modifiers, spec: &RingSpec<'_>, text: &dyn Fn(i32) -> String) -> Option<i32> {
            let mut picked = None;
            let mut typing = false;
            self.run(events, modifiers, |ui| {
                picked = value_ring_with(ui, "test_ring", ring_rect(), RingSize::Large, spec, text);
                typing = ring_typing(ui, "test_ring");
            });
            self.typing = typing;
            picked
        }

        /// One frame with `events`, `draw` drawing into the frame's root `Ui`.
        fn run(&mut self, events: Vec<Event>, modifiers: Modifiers, mut draw: impl FnMut(&mut egui::Ui)) {
            let raw = RawInput {
                time: Some(self.time),
                modifiers,
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)),
                ..RawInput::default()
            };
            self.time += 0.05;
            let _ = self.ctx.run(raw, |ctx| {
                CentralPanel::default().show(ctx, |ui| draw(ui));
            });
        }

        /// Two clicks on the ring, the second one a double-click; returns the value the second took.
        fn double_click(&mut self, spec: &RingSpec<'_>, text: &dyn Fn(i32) -> String) -> Option<i32> {
            self.frame(click(), Modifiers::NONE, spec, text);
            self.frame(click(), Modifiers::NONE, spec, text)
        }
    }

    #[test]
    fn double_clicking_a_ring_sends_nothing_and_types() {
        let mut s = Screen::new();
        let shown = spec(90, 0, 127, 64);
        assert_eq!(s.double_click(&shown, &plain), None, "the double-click sends no value");
        assert!(s.typing, "the double-click opens the field");
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("90"), "the field shows the ring's text");
        s.frame(vec![text("42")], Modifiers::NONE, &shown, &plain);
        assert_eq!(s.frame(vec![enter()], Modifiers::NONE, &shown, &plain), Some(42));
        assert!(!s.typing, "Enter closes the field");
    }

    #[test]
    fn typing_past_the_range_clamps_to_the_maximum() {
        let mut s = Screen::new();
        let shown = spec(90, 0, 127, 64);
        s.double_click(&shown, &plain);
        s.frame(vec![text("1000")], Modifiers::NONE, &shown, &plain);
        assert_eq!(s.frame(vec![enter()], Modifiers::NONE, &shown, &plain), Some(127));
    }

    #[test]
    fn a_plain_click_does_not_reset_and_alt_click_does() {
        let mut s = Screen::new();
        let shown = spec(90, 0, 127, 64);
        assert_eq!(s.frame(click(), Modifiers::NONE, &shown, &plain), None, "a plain click leaves the value");
        for _ in 0..8 {
            s.frame(vec![], Modifiers::NONE, &shown, &plain); // past the double-click window
        }
        let alt = Modifiers::ALT;
        let alt_click = {
            let pos = ring_centre();
            let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: alt };
            vec![Event::PointerMoved(pos), button(true), button(false)]
        };
        assert_eq!(s.frame(alt_click, alt, &shown, &plain), Some(64), "Alt-click resets to the default");
    }

    /// Press and release on the ring centre with Alt held.
    fn alt_click() -> Vec<Event> {
        let pos = ring_centre();
        let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::ALT };
        vec![Event::PointerMoved(pos), button(true), button(false)]
    }

    /// Two quick Alt-clicks reset the ring twice and open no field: the second is a double-click
    /// that must not open one.
    #[test]
    fn two_alt_clicks_on_a_ring_reset_it_and_leave_the_field_closed() {
        let mut s = Screen::new();
        s.frame(vec![], Modifiers::NONE, &spec(90, 0, 127, 64), &plain); // lays the ring out
        assert_eq!(s.frame(alt_click(), Modifiers::ALT, &spec(90, 0, 127, 64), &plain), Some(64));
        assert_eq!(s.frame(alt_click(), Modifiers::ALT, &spec(64, 0, 127, 64), &plain), None, "already at the default");
        assert!(!s.typing, "the second Alt-click opens no field");
    }

    /// The AMOUNT slider under test: its track and `NN%` readout.
    fn amount_rect() -> Rect {
        Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(200.0, 16.0))
    }

    fn amount_id() -> egui::Id {
        egui::Id::new("amount")
    }

    fn amount_frame(s: &mut Screen, events: Vec<Event>, modifiers: Modifiers, value: &mut f32) {
        s.run(events, modifiers, |ui| {
            amount_slider(ui, amount_id(), amount_rect(), value, AMOUNT_DEFAULT);
        });
    }

    /// A point on the `NN%` readout, at the slider's right end.
    fn readout_point() -> Pos2 {
        Pos2::new(amount_rect().right() - 4.0, amount_rect().center().y)
    }

    #[test]
    fn typing_the_amount_sets_a_percentage() {
        let mut s = Screen::new();
        let mut value = 0.6;
        amount_frame(&mut s, vec![], Modifiers::NONE, &mut value); // lays the slider out
        amount_frame(&mut s, click_at(readout_point()), Modifiers::NONE, &mut value);
        amount_frame(&mut s, click_at(readout_point()), Modifiers::NONE, &mut value);
        assert_eq!(value, 0.6, "the double-click sends nothing");
        amount_frame(&mut s, vec![text("35%")], Modifiers::NONE, &mut value);
        amount_frame(&mut s, vec![enter()], Modifiers::NONE, &mut value);
        assert!((value - 0.35).abs() < 1e-6, "typed 35% sets 0.35, got {value}");
    }

    /// A double-click on the track, away from the readout, opens no field.
    #[test]
    fn double_clicking_the_amount_track_does_not_open_the_field() {
        let mut s = Screen::new();
        let mut value = 0.6;
        let track = Pos2::new(amount_rect().left() + 40.0, amount_rect().center().y);
        amount_frame(&mut s, vec![], Modifiers::NONE, &mut value); // lays the slider out
        amount_frame(&mut s, click_at(track), Modifiers::NONE, &mut value);
        amount_frame(&mut s, click_at(track), Modifiers::NONE, &mut value);
        assert_eq!(typed::open_text(&s.ctx), None, "no field opens on the track");
    }

    /// Opens the readout's field, then drags inside it: nothing is sent and the field stays open.
    #[test]
    fn dragging_the_amount_while_its_field_is_open_sends_nothing() {
        let mut s = Screen::new();
        let mut value = 0.6;
        amount_frame(&mut s, vec![], Modifiers::NONE, &mut value); // lays the slider out
        amount_frame(&mut s, click_at(readout_point()), Modifiers::NONE, &mut value);
        amount_frame(&mut s, click_at(readout_point()), Modifiers::NONE, &mut value);
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("60%"), "the field is open");
        let inside = typed::field_rect(&s.ctx).expect("the field is open").center();
        let press = Event::PointerButton { pos: inside, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE };
        amount_frame(&mut s, vec![Event::PointerMoved(inside), press], Modifiers::NONE, &mut value);
        for dx in [-30.0, -60.0, -90.0] {
            amount_frame(&mut s, vec![Event::PointerMoved(Pos2::new(inside.x + dx, inside.y))], Modifiers::NONE, &mut value);
        }
        assert_eq!(value, 0.6, "a drag sends nothing while the field is open");
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("60%"), "the field stays open");
    }

    #[test]
    fn alt_click_resets_the_amount() {
        let mut s = Screen::new();
        let mut value = 0.8;
        amount_frame(&mut s, vec![], Modifiers::NONE, &mut value); // lays the slider out
        amount_frame(&mut s, click_at_with(amount_rect().center(), Modifiers::ALT), Modifiers::ALT, &mut value);
        assert_eq!(value, AMOUNT_DEFAULT);
    }

    /// Press and release at `pos`, with no modifier held.
    fn click_at(pos: Pos2) -> Vec<Event> {
        click_at_with(pos, Modifiers::NONE)
    }

    /// Press and release at `pos` with `modifiers` held.
    fn click_at_with(pos: Pos2, modifiers: Modifiers) -> Vec<Event> {
        let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers };
        vec![Event::PointerMoved(pos), button(true), button(false)]
    }

    #[test]
    fn a_word_ring_takes_a_name() {
        let mut s = Screen::new();
        let shown = spec(0, 0, 1, 0);
        s.double_click(&shown, &on_off);
        s.frame(vec![text("on")], Modifiers::NONE, &shown, &on_off);
        assert_eq!(s.frame(vec![enter()], Modifiers::NONE, &shown, &on_off), Some(1));
    }

    #[test]
    fn a_ring_field_survives_a_changed_value() {
        let mut s = Screen::new();
        s.double_click(&spec(42, 0, 127, 64), &plain);
        s.frame(vec![text("7")], Modifiers::NONE, &spec(10, 0, 127, 64), &plain);
        assert!(s.typing, "the field stays open");
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("7"), "with the typed text");
        s.frame(vec![], Modifiers::NONE, &spec(11, 0, 127, 64), &plain);
        assert!(s.typing, "and still open on the next frame");
        assert_eq!(typed::open_text(&s.ctx).as_deref(), Some("7"));
    }

    /// The line starts at the bottom left and reaches the right edge at zero, whatever the times.
    #[test]
    fn the_envelope_line_spans_the_whole_well() {
        for e in [env(0, 0, 0, 0), env(127, 127, 127, 127), env(14, 62, 94, 52), env(0, 127, 64, 0)] {
            let (line, _) = env_points(e);
            assert_eq!(line.first().copied(), Some(Pos2::ZERO));
            assert_eq!(line.last().copied(), Some(Pos2::new(1.0, 0.0)), "{e:?}");
        }
    }

    /// Short times still get a visible segment: the decay node never sits on the attack node.
    #[test]
    fn short_segments_keep_a_minimum_width() {
        let (_, nodes) = env_points(env(0, 0, 127, 0));
        assert!(nodes[1].x - nodes[0].x >= ENV_MIN_SEG - 1e-6, "decay node {:?} attack node {:?}", nodes[1], nodes[0]);
        assert!(nodes[2].x - nodes[1].x >= ENV_HOLD - 1e-6, "release node sits after the plateau");
    }

    #[test]
    fn nav_labels_justify_between_the_margins_with_equal_gaps() {
        let xs = nav_positions(&[30.0, 50.0, 20.0], 24.0, 616.0);
        assert!((xs[0] - 24.0).abs() < 1e-4, "first label starts at the left margin: {xs:?}");
        assert!((xs[2] + 20.0 - 616.0).abs() < 1e-4, "last label ends at the right margin: {xs:?}");
        let gap_a = xs[1] - (xs[0] + 30.0);
        let gap_b = xs[2] - (xs[1] + 50.0);
        assert!((gap_a - gap_b).abs() < 1e-4, "gaps differ: {gap_a} vs {gap_b}");
    }

    #[test]
    fn amount_text_rounds_and_clamps_to_a_percent() {
        assert_eq!(amount_text(0.25), "25%");
        assert_eq!(amount_text(0.2549), "25%");
        assert_eq!(amount_text(0.0), "0%");
        assert_eq!(amount_text(1.0), "100%");
        assert_eq!(amount_text(1.7), "100%");
        assert_eq!(amount_text(-0.3), "0%");
    }

    /// A drag past either end of the track stops at 0 % and 100 %; inside it the value follows the
    /// pointer, one percent per 1 % of the track's width.
    #[test]
    fn amount_drag_is_clamped_to_the_track() {
        assert_eq!(drag_percent(25.0, 1000.0, 200.0), 100.0);
        assert_eq!(drag_percent(25.0, -1000.0, 200.0), 0.0);
        assert!((drag_percent(25.0, 10.0, 200.0) - 30.0).abs() < 1e-4);
        assert_eq!(drag_percent(25.0, 10.0, 0.0), 25.0, "a zero-width track changes nothing");
    }

    #[test]
    fn amount_steps_are_whole_percent_and_clamped() {
        assert!((step_percent(0.25, 1.0) - 0.26).abs() < 1e-6);
        assert!((step_percent(0.2549, -1.0) - 0.24).abs() < 1e-6, "rounds to 25 % first");
        assert_eq!(step_percent(1.0, 1.0), 1.0);
        assert_eq!(step_percent(0.0, -1.0), 0.0);
    }

    #[test]
    fn a_single_nav_label_is_centred() {
        let xs = nav_positions(&[40.0], 24.0, 616.0);
        assert!((xs[0] - 300.0).abs() < 1e-4, "{xs:?}");
    }

    #[test]
    fn nav_line_draws_headlessly_on_a_640_wide_rect() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                let rect = Rect::from_min_size(Pos2::new(0.0, 440.0), Vec2::new(640.0, 40.0));
                assert_eq!(nav_line(ui, "test_nav", rect, &["HOME", "PATCHES", "OSC"], 0, 24.0), None);
            });
        });
    }
}
