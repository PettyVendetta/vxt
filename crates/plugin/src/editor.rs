//! The editor: the host window for the plugin's two skins, wired to the engine.
//!
//! The skin is chosen in SETUP and saved with the plugin state, and kept for new instances (see
//! `crate::settings`):
//! - the HD screen, drawn in `crate::panels::hd`, which fills the whole window;
//! - the hardware-copy panel, drawn in `crate::panels::xt` over its own faceplate
//!   (`skin::xt_chassis`), with the original 320 x 240 LCD in its screen.
//!
//! This module holds the state both skins read and write, and the helpers they share: the screen
//! (loading view, native synth UI or firmware LCD, with pen touch), the switch, dial and knob
//! input, the readouts, and the SETUP and BANK popovers.
//!
//! The LCD shows the framebuffer the engine publishes while the editor is open and takes touch. Until
//! the engine is ready and its first picture has arrived, the LCD shows a loading screen instead.
//! Switches send presses (press on mouse down, release on mouse up). The LCD skin's VALUE wheel sends
//! dial detents; its edit knobs send their values. The HD face has no value wheel: its editor drives
//! every value from its own on-screen UI. SETUP opens the package, backlight and engine numbers.

use std::any::Any;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use nih_plug::prelude::{Editor, GuiContext, ParamSetter, ParentWindowHandle};
use nih_plug_egui::egui::{
    self, Align2, Color32, ColorImage, Pos2, Rect, RichText, Sense, Shape, TextureHandle, TextureOptions, Vec2,
};
use crate::buffer::Buffer;
use vxt_engine::controllers::Controller;
use vxt_engine::p00::{self, P00Error, FILE_LEN};
use vxt_engine::{CardMode, PanelInput, Stats, Status, Switch, SynthCatalog, ENGINE_RATE};

use crate::config;
use crate::controller::{self, ControllerEdit};
use crate::gain::{self, Gain, GainEdit};
use crate::hub::{Hub, Snapshot};
use crate::native_ui::bg3d::{Bg3d, BgParams, BgView};
use crate::native_ui::card::CardUiState;
use crate::native_ui::{self, kit, theme, NativeAction, NativeUiState};
use crate::settings::Change;
use crate::skin::layout::{self, Area, Backlight, SkinMode};
use crate::skin::{self, Readouts};
use crate::VxtParams;

mod sounds;

/// LCD size in pixels, as the engine's default framebuffer.
pub const LCD_WIDTH: usize = 320;
pub const LCD_HEIGHT: usize = 240;
/// The last LCD column and row, as the float bounds the pen position is clamped to.
pub(crate) const LCD_MAX_X: f32 = 319.0;
pub(crate) const LCD_MAX_Y: f32 = 239.0;

/// The analog channels of the front-panel model (`machine::panel::ANALOG_CHANNELS`).
const ADC_CHANNELS: usize = 32;
/// The channel the system OS waits for at boot (`machine::panel::BOOT_CHANNEL`). Kept at its
/// power-on value.
const ADC_BOOT_CHANNEL: usize = 0x0B;
/// Power-on value of every other analog channel (`machine::panel`'s reset value).
const ADC_RESET: u16 = 0x200;
/// Largest 10-bit analog value.
const ADC_MAX: u16 = 0x3FF;

/// The edit knobs the engine takes, numbered 0..8 (the panel's encoders 1 to 8).
pub(crate) const KNOB_COUNT: usize = 8;
/// Largest knob value (7 bits).
pub(crate) const KNOB_MAX: u8 = 127;
/// Value a knob starts at. Nothing is sent until a knob is turned.
const KNOB_START: u8 = 64;
/// Pixels of drag (or points of scroll) per knob step.
const KNOB_STEP: f32 = 2.0;
/// Pixels of drag, or points of scroll, per value step of the dial.
pub(crate) const DIAL_STEP: f32 = 8.0;
/// Most dial steps one frame may send, so a fast fling cannot queue seconds of taps.
const DIAL_STEPS_PER_FRAME: f32 = 16.0;

/// The switches of the BANK popover's NUM keys, 1 to 10.
pub(crate) const NUM_SWITCHES: [Switch; 10] = [
    Switch::Num1,
    Switch::Num2,
    Switch::Num3,
    Switch::Num4,
    Switch::Num5,
    Switch::Num6,
    Switch::Num7,
    Switch::Num8,
    Switch::Num9,
    Switch::Num10,
];

const BG: Color32 = Color32::from_rgb(0x17, 0x19, 0x1d);
const PANEL: Color32 = Color32::from_rgb(0x22, 0x25, 0x2b);

/// The package file dialog's future. `Send` so the editor state can cross threads.
type PickFuture = Pin<Box<dyn Future<Output = Option<rfd::FileHandle>> + Send>>;
/// The several-file dialog's future (LOAD PROJECT lets the user pick a whole project at once).
type PickManyFuture = Pin<Box<dyn Future<Output = Option<Vec<rfd::FileHandle>>> + Send>>;

/// Editor state. Kept by the plugin's editor for as long as the plugin lives, so the controls
/// keep their values between openings.
pub struct State {
    pub(crate) hub: Arc<Hub>,
    pub(crate) params: Arc<VxtParams>,
    /// The backlight colour, saved in the plugin state.
    pub(crate) backlight: Backlight,
    /// Visual skin mode (`Hd` native studio synth UI or `Lcd` original 320×240 LCD), saved in plugin state.
    pub(crate) skin: SkinMode,
    /// Active V-Card OS (`V-Synth 2.0`, `VC-1 D-50`, or `VC-2 Vocal Designer`), saved in plugin state.
    pub(crate) card: CardMode,
    /// Whether the SETUP and BANK popovers are open.
    pub(crate) setup_open: bool,
    pub(crate) bank_open: bool,
    /// The original 320×240 LCD texture of the current window. Recreated by [`build`].
    pub(crate) lcd: Option<TextureHandle>,
    /// The framebuffer last uploaded to `lcd`.
    pub(crate) lcd_shown: Vec<u32>,
    /// Native interactive studio synth UI state (used in `SkinMode::Hd` on V-Synth 2.0).
    pub(crate) native_ui: NativeUiState,
    /// The VC-1 / VC-2 native editors' state (the card image and their pages).
    pub(crate) card_ui: CardUiState,
    /// The 3D background behind the native editors (see [`bg3d_frame`]).
    pub(crate) bg3d: Bg3d,
    /// Static 512-patch + PCM waveform catalog from the running engine.
    pub(crate) catalog: Option<Arc<SynthCatalog>>,
    /// Analog channel values the sliders show.
    pub(crate) adc: [u16; ADC_CHANNELS],
    /// Engine generation the panel state was last sent to.
    pub(crate) adc_generation: u64,
    /// The pen on the LCD: whether a press started there, and the pixel last sent.
    pub(crate) pen_active: bool,
    pub(crate) pen: Option<(u16, u16)>,
    /// The switch whose button is held down, if any.
    pub(crate) held_switch: Option<Switch>,
    /// Dial drag or scroll not yet turned into steps, and the dial's net steps (for the dimple).
    pub(crate) dial_drag: f32,
    pub(crate) dial_turn: i32,
    /// The edit knobs' values (0..=127, shown on the encoder pointers), and each knob's drag or
    /// scroll not yet turned into steps.
    pub(crate) knobs: [u8; KNOB_COUNT],
    pub(crate) knob_drag: [f32; KNOB_COUNT],
    /// Stats at the last rate sample, and the rates derived from the two.
    pub(crate) last_stats: Option<(Instant, Stats)>,
    pub(crate) speed: Option<f64>,
    pub(crate) cpu_load: Option<f64>,
    /// The JIT compile backlog's tracker, and the percent it shows while one is on screen.
    pub(crate) backlog: crate::compile_backlog::Backlog,
    pub(crate) compiling: Option<f32>,
    /// The package file dialog while it is open. Polled once per frame, never blocked on.
    pub(crate) pending_pick: Arc<Mutex<Option<PickFuture>>>,
    /// The SOUNDS tab's samples, presets, projects, PC card and reset.
    sounds: sounds::Sounds,
    /// A window scale the user settled on (by the grip or a skin switch) and asked the host for,
    /// kept for new instances once the window has it (see [`keep_settled_scale`]).
    pub(crate) settled_scale: Option<(SkinMode, f32)>,
    /// Level knob gestures made this frame, applied through the host in [`update`].
    pub(crate) gain_edits: Vec<GainEdit>,
    /// Controller gestures made this frame (the MATRIX strip), applied through the host in [`update`].
    pub(crate) controller_edits: Vec<ControllerEdit>,
    /// The output copy's read position for the HD ANALYZER page, and the buffer its reads append to.
    /// The buffer is allocated once, at the size of the copy.
    pub(crate) analyzer_cursor: u64,
    pub(crate) analyzer_scratch: Vec<[f32; 2]>,
    /// The card whose ANALYZER page the previous frame drained, or `None` when that frame drew none.
    /// A frame that drains after one that did not (or for another card) first skips the frames the
    /// copy holds, so the analysis starts from the newest.
    analyzer_drained: Option<CardMode>,
}

impl State {
    /// State for an editor of `hub`'s engine, with the panel at its power-on values.
    #[must_use]
    pub fn new(hub: Arc<Hub>, params: Arc<VxtParams>) -> Self {
        let mut adc = [ADC_RESET; ADC_CHANNELS];
        adc[ADC_BOOT_CHANNEL] = 0;
        let Saved { backlight, skin, card } = Saved::read(&params, &hub);
        hub.set_hd_wanted(skin == SkinMode::Hd);
        hub.forget_analog_sent();
        let bg3d = Bg3d::new(params.bg3d.load(Ordering::Relaxed));
        Self {
            hub,
            params,
            bg3d,
            backlight,
            skin,
            card,
            setup_open: false,
            bank_open: false,
            lcd: None,
            lcd_shown: Vec::new(),
            native_ui: NativeUiState::default(),
            card_ui: CardUiState::default(),
            catalog: None,
            adc,
            adc_generation: 0,
            pen_active: false,
            pen: None,
            held_switch: None,
            dial_drag: 0.0,
            dial_turn: 0,
            knobs: [KNOB_START; KNOB_COUNT],
            knob_drag: [0.0; KNOB_COUNT],
            last_stats: None,
            speed: None,
            cpu_load: None,
            backlog: crate::compile_backlog::Backlog::default(),
            compiling: None,
            pending_pick: Arc::new(Mutex::new(None)),
            sounds: sounds::Sounds::default(),
            settled_scale: None,
            gain_edits: Vec::new(),
            controller_edits: Vec::new(),
            analyzer_cursor: 0,
            analyzer_scratch: Vec::with_capacity(crate::analyzer::tap::CAPACITY),
            analyzer_drained: None,
        }
    }

    /// The LCD as the texture data the editor uploads: `0x00RRGGBB` pixels to opaque colours. A
    /// short framebuffer is padded with black.
    #[must_use]
    pub fn lcd_image(framebuffer: &[u32]) -> ColorImage {
        let pixels = (0..LCD_WIDTH * LCD_HEIGHT)
            .map(|i| {
                let [_, r, g, b] = framebuffer.get(i).copied().unwrap_or(0).to_be_bytes();
                Color32::from_rgb(r, g, b)
            })
            .collect();
        ColorImage { size: [LCD_WIDTH, LCD_HEIGHT], pixels }
    }
}

/// The settings the plugin state carries for the editor: backlight, skin and card.
struct Saved {
    backlight: Backlight,
    skin: SkinMode,
    card: CardMode,
}

impl Saved {
    /// Read them from `params`, with the defaults (and the engine's card) for missing ones.
    fn read(params: &VxtParams, hub: &Hub) -> Self {
        let backlight = params
            .backlight
            .lock()
            .ok()
            .and_then(|name| Backlight::from_name(&name))
            .unwrap_or_default();
        let skin = params
            .skin
            .lock()
            .ok()
            .and_then(|name| SkinMode::from_name(&name))
            .unwrap_or_default();
        let card = params
            .card
            .lock()
            .ok()
            .and_then(|name| CardMode::from_name(&name))
            .unwrap_or_else(|| hub.card());
        Self { backlight, skin, card }
    }
}

/// Window construction, run each time the editor opens. Takes the saved settings, sets the theme
/// and the fonts and creates the LCD texture.
pub fn build(ctx: &egui::Context, state: &mut State) {
    // The host may have loaded a saved state since the editor was made (the editor is made with
    // the plugin, before the host restores a project), and the window was sized for that state's
    // skin: take the saved settings again, so the skin drawn is the one the window is sized for.
    let Saved { backlight, skin, card } = Saved::read(&state.params, &state.hub);
    state.backlight = backlight;
    state.skin = skin;
    state.card = card;
    // The UI kit's skin sets the widgets' colours and egui's own visuals (text fields, selection);
    // the panels keep their own grounds.
    native_ui::theme::SKIN.install(ctx);
    ctx.style_mut(|style| {
        style.visuals.panel_fill = BG;
        style.visuals.window_fill = PANEL;
    });
    ctx.set_fonts(skin::fonts());
    crate::window_scale::configure(ctx);
    let black = ColorImage::new([LCD_WIDTH, LCD_HEIGHT], Color32::BLACK);
    state.lcd = Some(ctx.load_texture("vxt-lcd", black, TextureOptions::NEAREST));
    state.lcd_shown.clear();
    state.native_ui.reset();
    state.card_ui.reset();
    // The state outlives the window, so the analysis last drawn may be old: the first frame drawn
    // here restarts it rather than showing the holds of the last session.
    state.analyzer_drained = None;
    // The window's context is new: the old background scene's objects went with the old one.
    state.bg3d.forget_gl();
    state.catalog = None;
    state.hub.set_hd_wanted(state.skin == SkinMode::Hd);
}

/// Per-frame update: the host's repaint loop calls this with the window's context.
pub fn update(ctx: &egui::Context, setter: &ParamSetter, state: &mut State) {
    draw(ctx, state);
    gain::apply(setter, &state.params, &mut state.gain_edits);
    controller::apply(setter, &state.params, &mut state.controller_edits);
}

/// Draw one frame. Public so a test can run it without a window.
pub fn draw(ctx: &egui::Context, state: &mut State) {
    keep_settled_scale(state);
    resend_panel_state(state);
    poll_choose_package(ctx, state);
    sounds::poll(ctx, state);
    refresh_lcd(ctx, state);
    sample_rates(state);
    let snap = state.hub.snapshot();
    crate::window_scale::apply_zoom(ctx, &state.params.editor_state, state.skin);

    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(BG)).show(ctx, |ui| {
        // The panel at its design size, centred: the whole window unless the host left the window
        // another shape (a refused resize), when the spare space stays background.
        let area = crate::window_scale::panel_rect(ui.max_rect(), crate::editor_size(state.skin));
        let mut panel_ui = ui.new_child(egui::UiBuilder::new().max_rect(area));
        panel_ui.set_clip_rect(area);
        panel(&mut panel_ui, state, &snap);
        if let Some(scale) = crate::window_scale::resize_grip(ui, &state.params.editor_state, state.skin) {
            state.settled_scale = Some((state.skin, scale));
        }
    });
    setup_overlay(ctx, state, &snap);
    bank_window(ctx, state);
}

/// Whether SETUP is a window this frame: on the LCD skin only. On the HD skin it is the page in the
/// screen (see [`screen_area`]).
fn setup_window_shown(state: &State) -> bool {
    state.skin == SkinMode::Lcd && state.setup_open
}

/// SETUP's window, when it is shown (see [`setup_window_shown`]).
fn setup_overlay(ctx: &egui::Context, state: &mut State, snap: &Snapshot) {
    if setup_window_shown(state) {
        setup_window(ctx, state, snap);
    }
}

/// Send the panel state to the engine when the engine has been replaced. A new engine boots with
/// the panel at power-on values, so the sliders' values are sent again.
fn resend_panel_state(state: &mut State) {
    let generation = state.hub.generation();
    if generation == state.adc_generation {
        return;
    }
    state.adc_generation = generation;
    // The new engine's picture is not the old one: the loading screen shows until it arrives.
    state.lcd_shown.clear();
    state.native_ui.reset();
    state.card_ui.reset();
    state.catalog = None;
    for (ch, &value) in state.adc.iter().enumerate() {
        if ch != ADC_BOOT_CHANNEL {
            send_analog(&state.hub, ch, value);
        }
    }
}

/// Send one analog channel to the panel model. Channels are 0..32, so the conversion always fits.
fn send_analog(hub: &Hub, ch: usize, value: u16) {
    if let Ok(ch) = u8::try_from(ch) {
        hub.panel_input(PanelInput::Analog { ch, value });
    }
}

/// Sync live native synth state + 512-patch catalog, and upload the original 320×240 VRAM LCD
/// texture whenever the LCD skin or a V-Card (VC-1 / VC-2) is active.
fn refresh_lcd(ctx: &egui::Context, state: &mut State) {
    adopt_hub_card(state);
    // Every frame: the hub call takes the slot lock and the catalog mutex only to clone an `Arc`.
    // The engine publishes a new catalog after a flow or a disk operation.
    if let Some(catalog) = state.hub.synth_catalog()
        && !state.catalog.as_ref().is_some_and(|held| Arc::ptr_eq(held, &catalog))
    {
        state.catalog = Some(catalog);
    }
    let incoming = state.hub.synth_state(state.native_ui.engine_generation);
    let pointer_down = ctx.input(|i| i.pointer.any_down());
    state.native_ui.sync_from_engine(incoming, pointer_down);
    state.native_ui.audio_muted = state.hub.mute_acknowledged();
    state.native_ui.sysex_queued = state.hub.sysex_queued();
    if state.card != CardMode::VSynth {
        let image = state.hub.card_image(state.card_ui.engine_generation).filter(|image| image.card() == state.card);
        state.card_ui.sync_from_engine(image, pointer_down);
        if let Some(names) = state.hub.card_patch_names(state.card_ui.names_generation).filter(|n| n.card() == state.card) {
            state.card_ui.names_generation = names.generation;
            state.card_ui.names = Some(names);
        }
    }
    state.card_ui.audio_muted = state.hub.mute_acknowledged();
    state.card_ui.sysex_queued = state.hub.sysex_queued();

    if !shows_native_ui(state) {
        let Some(framebuffer) = state.hub.framebuffer() else {
            return;
        };
        if framebuffer == state.lcd_shown {
            return;
        }
        let image = State::lcd_image(&framebuffer);
        match state.lcd.as_mut() {
            Some(texture) => texture.set(image, TextureOptions::NEAREST),
            None => state.lcd = Some(ctx.load_texture("vxt-lcd", image, TextureOptions::NEAREST)),
        }
        state.lcd_shown = framebuffer;
    }
}

/// Adopt the hub's V-Card when it changed under the editor, as when a project with another card is
/// loaded. The V-Card selector sets the hub first, so for it this finds nothing to do.
fn adopt_hub_card(state: &mut State) {
    let card = state.hub.card();
    if card == state.card {
        return;
    }
    state.card = card;
    state.native_ui.reset();
    state.card_ui.reset();
    state.lcd_shown.clear();
}

/// Speed and CPU load, sampled from the engine's counters about twice a second.
#[allow(clippy::cast_precision_loss, reason = "counters stay far below 2^52 in a session")]
fn sample_rates(state: &mut State) {
    let snap = state.hub.snapshot();
    // Only a running engine shows the backlog: while it boots, the loading screen already says
    // what it is compiling.
    if let (Some(Status::Ready { .. }), Some(counts)) = (&snap.status, snap.stats) {
        state.compiling = state.backlog.step(counts.jit_pending, counts.jit_compiled, Instant::now());
    } else {
        state.backlog.reset();
        state.compiling = None;
    }
    let Some(now_stats) = snap.stats else {
        state.last_stats = None;
        state.speed = None;
        state.cpu_load = None;
        return;
    };
    let now = Instant::now();
    match state.last_stats {
        Some((at, prev)) => {
            let wall = now.duration_since(at).as_secs_f64();
            if wall >= 0.5 {
                let frames = now_stats.produced_frames.saturating_sub(prev.produced_frames);
                let busy = now_stats.worker_busy_nanos.saturating_sub(prev.worker_busy_nanos);
                state.speed = Some(frames as f64 / ENGINE_RATE / wall);
                state.cpu_load = Some(busy as f64 / 1e9 / wall);
                state.last_stats = Some((now, now_stats));
            }
        }
        None => state.last_stats = Some((now, now_stats)),
    }
}

/// Width of the SETUP popover's content, and of the BANK popover's five key columns.
const POPOVER_WIDTH: f32 = 420.0;
/// Where the SETUP popover's top edge sits below the top of the window, and the space its frame
/// margins, header and rule take above the body.
const SETUP_TOP: f32 = 48.0;
const SETUP_CHROME: f32 = 36.0 + 22.0 + 24.0;
const BANK_WIDTH: f32 = 5.0 * 56.0 + 4.0 * 8.0;
/// The label column of a SETUP row, the gap after it, and the control column that is left.
const LABEL_WIDTH: f32 = 96.0;
const ROW_GAP: f32 = 14.0;
const CONTROL_WIDTH: f32 = POPOVER_WIDTH - LABEL_WIDTH - ROW_GAP;
/// Status dot colours: ready, busy and error. With no package the dot is muted.
const DOT_READY: Color32 = Color32::from_rgb(0x5A, 0xA4, 0x2F);
const DOT_BUSY: Color32 = Color32::from_rgb(0xE0, 0x9A, 0x2A);
const DOT_ERROR: Color32 = Color32::from_rgb(0xE0, 0x36, 0x2A);

/// The status text and dot colour for a snapshot (shown in the SETUP popover).
fn status_pill(snap: &Snapshot, compiling: Option<f32>) -> (String, Color32) {
    if let Some(error) = &snap.error {
        return (format!("Error: {error}"), DOT_ERROR);
    }
    match &snap.status {
        None if snap.package.is_none() => ("No package".into(), theme::INK_MUTED),
        None | Some(Status::Starting) => ("Starting".into(), DOT_BUSY),
        Some(Status::LoadingSnapshot) => ("Loading snapshot".into(), DOT_BUSY),
        Some(Status::Booting { percent }) => (format!("Booting {percent:.0}%"), DOT_BUSY),
        Some(Status::Compiling { percent }) => (format!("Compiling {percent:.0}%"), DOT_BUSY),
        Some(Status::Ready { .. }) => match compiling {
            Some(percent) => (format!("Compiling {percent:.0}%"), DOT_BUSY),
            None => ("Ready".into(), DOT_READY),
        },
        Some(Status::Failed(message)) => (format!("Error: {message}"), DOT_ERROR),
    }
}

/// The status row: a dot in the state's colour, then the status text. Text too long for the row is
/// cut short, and the full text shows on hover.
fn status_line(ui: &mut egui::Ui, text: &str, dot: Color32) {
    let font = theme::font_ui(ui.painter(), 12.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 16.0), Sense::hover());
    let painter = ui.painter();
    painter.circle_filled(Pos2::new(rect.left() + 3.0, rect.center().y), 3.0, dot);
    let shown = kit::ellipsize(painter, &font, text, rect.width() - 14.0);
    painter.text(Pos2::new(rect.left() + 14.0, rect.center().y), Align2::LEFT_CENTER, &shown, font, theme::INK);
    if shown != text {
        response.on_hover_text(text);
    }
}

pub(crate) fn area_rect(origin: Pos2, area: Area) -> Rect {
    Rect::from_min_size(origin + Vec2::new(area.x, area.y), Vec2::new(area.w, area.h))
}

/// An interaction over `area` of the panel, with an id made from `salt`.
pub(crate) fn hit(ui: &mut egui::Ui, origin: Pos2, area: Area, salt: impl std::hash::Hash) -> egui::Response {
    let id = ui.id().with(salt);
    ui.interact(area_rect(origin, area), id, Sense::click_and_drag())
}

/// The whole panel for the current skin. Each skin owns its layout, painting and input in
/// `crate::panels`; they share the screen, switch, dial and knob helpers in this module.
fn panel(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    match state.skin {
        SkinMode::Hd => crate::panels::hd::panel(ui, state, snap),
        SkinMode::Lcd => crate::panels::xt::panel(ui, state, snap),
    }
}

/// Whether `rect` shows a native HD editor this frame: the HD skin, and live state in for the card
/// that runs (the V-Synth editor, or the VC-1 / VC-2 editor once the card's image is complete).
pub(crate) fn shows_native_ui(state: &State) -> bool {
    state.skin == SkinMode::Hd
        && match state.card {
            CardMode::VSynth => state.native_ui.has_state,
            card => state.card_ui.has_state && state.card_ui.model().map(vxt_engine::card_sysex::Model::card) == Some(card),
        }
}

/// The screen inside `rect`, for any skin: the loading view until the engine's first picture is
/// in, then the native HD synth UI ([`shows_native_ui`]) or the firmware's 320×240 LCD scaled to
/// `rect` with pen touch and scroll-to-dial. Dispatches the native UI's actions.
pub(crate) fn screen_area(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot, rect: Rect) {
    let use_native_hd = shows_native_ui(state);
    let has_picture = use_native_hd || !state.lcd_shown.is_empty();
    let loading = skin::loading_of(snap, has_picture);

    // The HD ANALYZER page reads the output on each frame it is drawn live. Any other frame reads
    // nothing, and the copy stops once the last lease runs out.
    if analyzer_drains(state, use_native_hd && loading.is_none()) {
        drain_analyzer(ui.ctx(), state);
    } else {
        state.analyzer_drained = None;
    }

    // SETUP on the HD skin is a page over whatever the screen shows, and the pen goes to the
    // firmware only while its LCD is visible.
    let setup_page_on_hd = state.skin == SkinMode::Hd && state.setup_open;
    if !use_native_hd && loading.is_none() && !setup_page_on_hd {
        let lcd = ui.interact(rect, ui.id().with("lcd"), Sense::click_and_drag());
        update_pen(ui, state, &lcd, rect);
    } else if state.pen_active {
        // The LCD is covered (SETUP, an editor or the loading view): lift a pen still held on it.
        release_pen(state);
    }

    if use_native_hd {
        let engine = engine_info(state, snap);
        state.native_ui.engine = engine.clone();
        state.card_ui.engine = engine;
    }

    // While SETUP is open no picker opens on the screen around it.
    state.native_ui.overlays_locked = state.setup_open;
    let mut native_actions = Vec::new();
    // Where SETUP's page goes, when it is the screen's page, and whether it carries its own title
    // (no editor's navigation line names it).
    let mut setup_body = None;
    let mut setup_titled = false;
    match &loading {
        None if use_native_hd && state.card == CardMode::VSynth => {
            let painted_3d = bg3d_frame(ui, state, rect);
            let (actions, body) = native_ui::draw(ui, rect, &mut state.native_ui, state.catalog.as_deref(), !painted_3d, state.setup_open);
            native_actions = actions;
            setup_body = state.setup_open.then_some(body);
        }
        None if use_native_hd => {
            let painted_3d = bg3d_frame(ui, state, rect);
            let (actions, body) = native_ui::card::draw(ui, rect, &mut state.card_ui, !painted_3d, state.setup_open);
            native_actions = actions;
            setup_body = state.setup_open.then_some(body);
        }
        _ if setup_page_on_hd => {
            // Over the loading view or the firmware's LCD: an opaque page under the floating keys.
            free_bg3d(ui, state, rect);
            ui.painter().rect_filled(rect, egui::CornerRadius::ZERO, theme::VOID);
            setup_body = Some(crate::panels::hd::page_body(rect));
            setup_titled = true;
        }
        Some(view) => {
            free_bg3d(ui, state, rect);
            skin::draw_loading(ui.painter(), rect, view, state.backlight);
        }
        None => {
            free_bg3d(ui, state, rect);
            draw_lcd(ui.painter(), state, rect);
        }
    }
    // The editor's actions belong to the screen it drew this frame: they go out before the page can
    // change the card or the skin.
    dispatch(state, native_actions);
    if let Some(body) = setup_body {
        setup_page(ui, state, snap, body, setup_titled);
    }
}

/// SETUP's sections as the HD screen's page: a scrolling column in `body`, as wide as the popover.
/// `titled` puts the window's SETUP header and close key above them, for a page no navigation line
/// names (over the loading view or the firmware's LCD).
fn setup_page(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot, body: Rect, titled: bool) {
    let mut page = ui.new_child(egui::UiBuilder::new().max_rect(body));
    page.set_clip_rect(body);
    popover_style(&mut page);
    egui::ScrollArea::vertical()
        .id_salt("setup_page")
        .auto_shrink([false, false])
        .max_height(body.height())
        .show(&mut page, |ui| {
            ui.set_width(POPOVER_WIDTH);
            if titled {
                if popover_header(ui, "SETUP") {
                    set_setup_open(state, false);
                }
                rule(ui);
            }
            setup_sections(ui, state, snap);
        });
}

/// Draws the 3D background over `rect` behind a native HD editor, when it is on, and returns
/// whether it painted (the editor then skips its opaque backdrop). Off, it frees the GL resources
/// it still holds. The switch is read from the parameters each frame, since another window may
/// have changed it.
fn bg3d_frame(ui: &egui::Ui, state: &mut State, rect: Rect) -> bool {
    state.bg3d.set_enabled(state.params.bg3d.load(Ordering::Relaxed));
    if !state.bg3d.is_visible() {
        free_bg3d(ui, state, rect);
        return false;
    }
    state.bg3d.set_view(bg_view(state));
    state.bg3d.set_params(BgParams {
        cutoff: native_ui::page_filter::bg_cutoff(&state.native_ui),
        ..BgParams::default()
    });
    let width = rect.width().max(1.0);
    let height = rect.height().max(1.0);
    match ui.ctx().input(|input| input.pointer.hover_pos()) {
        Some(p) => state.bg3d.set_pointer((p.x - rect.left()) / width * 2.0 - 1.0, (p.y - rect.top()) / height * 2.0 - 1.0),
        None => state.bg3d.set_pointer(0.0, 0.0),
    }
    state.bg3d.step_realtime();
    ui.painter().add(Shape::Callback(state.bg3d.paint_callback(rect)));
    ui.ctx().request_repaint_after(Duration::from_millis(33));
    true
}

/// Frees the 3D background's GL resources over `rect`, if it still holds any: a screen that does
/// not show it, or the background being switched off.
fn free_bg3d(ui: &egui::Ui, state: &State, rect: Rect) {
    if state.bg3d.has_gl_resources() {
        ui.painter().add(Shape::Callback(state.bg3d.release_callback(rect)));
    }
}

/// How far the output copy is leased ahead on each read, in seconds. The copy stops if the page reads
/// nothing for this long.
const ANALYZER_LEASE_S: f32 = 0.5;

/// Whether the native HD editor draws its ANALYZER page live this frame, so the output is read: the
/// editor is shown over a picture (`native_hd`), SETUP is closed, and the shown editor's page is
/// ANALYZER and live.
pub(crate) fn analyzer_drains(state: &State, native_hd: bool) -> bool {
    let (on_analyzer, live) = if state.card == CardMode::VSynth {
        (state.native_ui.page == native_ui::Page::Analyzer, state.native_ui.analyzer_page.live)
    } else {
        let page = if state.card == CardMode::Vc1 { state.card_ui.vc1.page } else { state.card_ui.vc2.page };
        (page == native_ui::card::ANALYZER_PAGE, state.card_ui.analyzer_page.live)
    };
    native_hd && !state.setup_open && on_analyzer && live
}

/// Renews the output copy's lease, then feeds the shown editor's analyzer with the frames since the
/// last read and advances it by the frame's time. The first frame after one that drained nothing (or
/// that drained another card) reads the copy once more and discards those frames, so the analysis
/// starts from the newest frame.
fn drain_analyzer(ctx: &egui::Context, state: &mut State) {
    let card = state.card;
    let analyzer = if card == CardMode::VSynth { &mut state.native_ui.analyzer } else { &mut state.card_ui.analyzer };
    let tap = &state.hub.analyzer;
    if state.analyzer_drained != Some(card) {
        tap.renew_lease(ANALYZER_LEASE_S);
        state.analyzer_scratch.clear();
        let _ = tap.read_since(&mut state.analyzer_cursor, &mut state.analyzer_scratch);
        // Going live starts the analysis afresh, not from the audio the page last saw.
        analyzer.restart();
    }
    tap.renew_lease(ANALYZER_LEASE_S);
    state.analyzer_scratch.clear();
    let read = tap.read_since(&mut state.analyzer_cursor, &mut state.analyzer_scratch);
    analyzer.feed(&state.analyzer_scratch, read);
    analyzer.advance(ctx.input(|i| i.stable_dt));
    state.analyzer_drained = Some(card);
    ctx.request_repaint_after(std::time::Duration::from_millis(33));
}

/// The page the 3D background frames: SETUP, the card editor's page, or the V-Synth editor's page.
fn bg_view(state: &State) -> BgView {
    if state.setup_open {
        return BgView::Setup;
    }
    if state.card != CardMode::VSynth {
        return BgView::Card;
    }
    match state.native_ui.page {
        native_ui::Page::Home | native_ui::Page::Analyzer => BgView::Home,
        native_ui::Page::Patches => BgView::Patches,
        native_ui::Page::Osc => BgView::Osc,
        native_ui::Page::Filter => BgView::Filter,
        native_ui::Page::Amp => BgView::Amp,
        native_ui::Page::Fx => BgView::Fx,
        native_ui::Page::Matrix => BgView::Matrix,
    }
}

/// Carry out the native editors' actions: MIDI to the engine, the LCD skin, SETUP and
/// all notes off.
pub(crate) fn dispatch(state: &mut State, actions: Vec<NativeAction>) {
    for action in actions {
        match action {
            NativeAction::MidiRaw(bytes) => {
                state.hub.send_midi_raw(bytes);
            }
            NativeAction::SwitchToLcd => set_skin_mode(state, SkinMode::Lcd),
            NativeAction::ToggleSetup => toggle_setup(state),
            NativeAction::SetSetup(open) => set_setup_open(state, open),
            NativeAction::Panic => state.hub.request_all_notes_off(),
            NativeAction::HoldMute => state.hub.extend_mute(Duration::from_millis(500)),
            NativeAction::RestartMuteCap => state.hub.restart_mute_cap(),
            NativeAction::ReleaseMute => state.hub.release_mute(),
            NativeAction::Gain(edit) => state.gain_edits.push(edit),
            NativeAction::Controller(edit) => state.controller_edits.push(edit),
        }
    }
}

/// The engine's light and readouts for the screen's SETUP key.
pub(crate) fn engine_info(state: &State, snap: &Snapshot) -> native_ui::EngineInfo {
    let (led, word) = skin::state_of(snap, state.compiling);
    let r = readouts(state, snap, word);
    let light = match led {
        skin::Led::Idle => native_ui::EngineLight::Idle,
        skin::Led::Busy => native_ui::EngineLight::Busy,
        skin::Led::Ready => native_ui::EngineLight::Ready,
        skin::Led::Warn => native_ui::EngineLight::Warn,
    };
    native_ui::EngineInfo {
        light,
        summary: format!(
            "{}  ·  speed {}  ·  drop-outs {}  ·  latency {}{}",
            r.state,
            r.speed,
            r.dropouts,
            r.latency,
            if r.latency_note.is_some() { " (raised after drop-outs)" } else { "" }
        ),
        levels: [gain::level(&state.params, Gain::Input), gain::level(&state.params, Gain::Output)],
        controllers: Controller::ALL.map(|c| u8::try_from(controller::param(&state.params, c).value().clamp(0, 127)).unwrap_or(0)),
        compiling: state.compiling,
    }
}

pub(crate) fn set_skin_mode(state: &mut State, mode: SkinMode) {
    if state.skin == mode {
        return;
    }
    // The new skin keeps the zoom the window has against the old skin's default, so a window at
    // its default opens the other skin at that skin's default (the two defaults differ).
    let scale = crate::window_scale::current_scale(&state.params.editor_state, state.skin)
        / crate::window_scale::default_scale(state.skin)
        * crate::window_scale::default_scale(mode);
    state.skin = mode;
    if let Ok(mut saved) = state.params.skin.lock() {
        mode.name().clone_into(&mut saved);
    }
    state.params.settings.remember(Change::Skin(mode));
    state.hub.set_hd_wanted(mode == SkinMode::Hd);
    if mode == SkinMode::Lcd {
        state.lcd_shown.clear();
    }
    let (min, max) = crate::window_scale::scale_range(crate::editor_size(mode));
    let scale = scale.clamp(min, max);
    state.params.editor_state.set_requested_size(crate::window_scale::scaled_size(crate::editor_size(mode), scale));
    state.settled_scale = Some((mode, scale));
}

/// Keep the scale the user last settled on for new instances, if the window has it now. The host
/// answers a size request before the editor draws again (the editor loop in `nih_plug_egui` asks
/// it first thing in each pass, and keeps the new size only when the host agrees), so at the next
/// draw the window is at the asked size or the host refused it; then nothing is kept. A host that
/// agrees but makes the window another size can't be told apart.
fn keep_settled_scale(state: &mut State) {
    if let Some((skin, scale)) = state.settled_scale.take()
        && state.params.editor_state.size() == crate::window_scale::scaled_size(crate::editor_size(skin), scale)
    {
        state.params.settings.remember(Change::Scale(skin, scale));
    }
}

/// The status strip's readouts for a snapshot.
pub(crate) fn readouts(state: &State, snap: &Snapshot, word: &'static str) -> Readouts {
    let ready = matches!(snap.status, Some(Status::Ready { .. }));
    let speed = match state.speed.filter(|_| ready) {
        Some(s) => format!("{s:.1}\u{00D7}"),
        None => "\u{2013}".into(),
    };
    let dropouts = snap.stats.map_or(0, |s| s.underrun_calls);
    let (latency, latency_note) = latency_readout(state.hub.latency_ms(), snap.stats.as_ref());
    Readouts { state: word, speed, dropouts: dropouts.to_string(), latency, latency_note }
}

/// The LATENCY readout for the latency reported to the host (`reported_ms`, the BUFFER setting's)
/// and the engine's counters: the latency the audio has now, and while that is more than the
/// reported one, a note on why. After drop-outs the engine keeps extra frames queued for a while,
/// and for a moment around saving the state it queues some ahead for the pause; the host is not
/// told (a latency change makes hosts restart the plugin), so they are shown here.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "a fill is a few thousand frames")]
fn latency_readout(reported_ms: f32, stats: Option<&Stats>) -> (String, Option<String>) {
    use std::fmt::Write as _;
    let extra = stats.map_or(0, |s| s.fill_live.saturating_sub(s.fill_setting));
    if extra == 0 {
        return (format!("{reported_ms:.1} ms"), None);
    }
    let ms = |frames: usize| (frames as f64 * 1000.0 / ENGINE_RATE) as f32;
    let saving = stats.map_or(0, |s| s.fill_boost).min(extra);
    let dropouts = extra - saving;
    let mut note = format!("{reported_ms:.1} ms reported to the host");
    if dropouts > 0 {
        let _ = write!(
            note,
            ", plus {:.1} ms the engine keeps queued after drop-outs. It returns to the BUFFER setting \
             once they stop: within seconds after a single drop-out, more slowly while they keep coming",
            ms(dropouts)
        );
    }
    if saving > 0 {
        let _ = write!(
            note,
            ", plus {:.1} ms queued ahead while the state is saved, so the host plays on through the \
             pause. It is gone within a second",
            ms(saving)
        );
    }
    note.push('.');
    (format!("{:.1} ms", reported_ms + ms(extra)), Some(note))
}

/// The original 320×240 VRAM LCD texture on the screen area (used in `SkinMode::Lcd` and when a
/// V-Card such as VC-1 D-50 or VC-2 Vocal Designer is booted).
pub(crate) fn draw_lcd(painter: &egui::Painter, state: &State, rect: Rect) {
    if let Some(texture) = state.lcd.as_ref() {
        painter.image(
            texture.id(),
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        if state.skin == SkinMode::Lcd {
            skin::draw_lcd_glass_overlay(painter, rect);
        }
    }
}

/// The LCD pixel under a screen offset `offset` (logical points) on a screen `extent` points long
/// showing `pixels` LCD pixels, clamped to the LCD.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..size before the cast")]
fn lcd_pixel(offset: f32, extent: f32, pixels: usize, max: f32) -> u16 {
    #[allow(clippy::cast_precision_loss, reason = "the LCD is 320 x 240")]
    let per_point = pixels as f32 / extent.max(1.0);
    (offset * per_point).floor().clamp(0.0, max) as u16
}

/// Send the pen to the engine: down at the pixel under the pointer while the press started on the
/// LCD, moved as the pointer moves, and lifted on release. Also forwards mouse-wheel scrolling
/// while hovering the LCD to the VALUE dial so any selected onscreen knob or slider can be adjusted
/// directly under the cursor. Only changes are sent.
#[allow(
    clippy::cast_possible_truncation,
    reason = "dial steps are clamped to +-DIAL_STEPS_PER_FRAME before the cast"
)]
pub(crate) fn update_pen(ui: &egui::Ui, state: &mut State, response: &egui::Response, lcd_rect: Rect) {
    if response.hovered() {
        let scroll = ui.input_mut(|i| std::mem::replace(&mut i.smooth_scroll_delta, Vec2::ZERO));
        if scroll.y != 0.0 {
            state.dial_drag += scroll.y;
            let steps = (state.dial_drag / DIAL_STEP).trunc().clamp(-DIAL_STEPS_PER_FRAME, DIAL_STEPS_PER_FRAME);
            if steps != 0.0 {
                state.dial_drag -= steps * DIAL_STEP;
                state.hub.panel_input(PanelInput::Dial { steps: steps as i8 });
                state.dial_turn += steps as i32;
            }
        }
    }
    let (held, pointer) = ui.input(|i| (i.pointer.primary_down(), i.pointer.interact_pos()));
    if !held {
        if state.pen_active {
            release_pen(state);
        }
        return;
    }
    if !state.pen_active && !response.is_pointer_button_down_on() {
        return;
    }
    let Some(pos) = pointer else {
        return;
    };
    state.pen_active = true;
    let x = lcd_pixel(pos.x - lcd_rect.left(), lcd_rect.width(), LCD_WIDTH, LCD_MAX_X);
    let y = lcd_pixel(pos.y - lcd_rect.top(), lcd_rect.height(), LCD_HEIGHT, LCD_MAX_Y);
    if state.pen != Some((x, y)) {
        state.pen = Some((x, y));
        state.hub.panel_input(PanelInput::Touch { x, y, down: true });
    }
}

/// Press or release a switch on the engine. Only one switch is held at a time: pressing another
/// releases the first. Repeat keys keep repeating while held.
pub(crate) fn sync_switch(state: &mut State, switch: Switch, down: bool) {
    if down {
        if state.held_switch != Some(switch) {
            if let Some(previous) = state.held_switch.take() {
                state.hub.panel_input(PanelInput::Switch { switch: previous, down: false });
            }
            state.held_switch = Some(switch);
            state.hub.panel_input(PanelInput::Switch { switch, down: true });
        }
    } else if state.held_switch == Some(switch) {
        state.held_switch = None;
        state.hub.panel_input(PanelInput::Switch { switch, down: false });
    }
}

/// The dimple's angle: one wheel step is [`layout::DEGREES_PER_STEP`].
#[allow(clippy::cast_precision_loss, reason = "the turn is a few detents; far below 2^24")]
pub(crate) fn dimple_degrees(turn: i32) -> f32 {
    turn as f32 * layout::DEGREES_PER_STEP
}

/// The value dial. Dragging right or up, or scrolling up, turns it one detent per [`DIAL_STEP`] pixels
/// or points; dragging left or down, or scrolling down, turns it the other way. Each detent is one
/// encoder packet, so the patch number moves by one per detent.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, reason = "the step count is clamped to +-DIAL_STEPS_PER_FRAME before the cast; the turn is small")]
pub(crate) fn turn_dial(ui: &mut egui::Ui, state: &mut State, response: &egui::Response) {
    if response.dragged() {
        let d = response.drag_delta();
        state.dial_drag += d.x - d.y;
    }
    if response.hovered() {
        let scroll = ui.input_mut(|i| std::mem::replace(&mut i.smooth_scroll_delta, Vec2::ZERO));
        state.dial_drag += scroll.y;
    }
    if response.drag_stopped() {
        state.dial_drag = 0.0;
    }
    let steps = (state.dial_drag / DIAL_STEP).trunc().clamp(-DIAL_STEPS_PER_FRAME, DIAL_STEPS_PER_FRAME);
    if steps != 0.0 {
        state.dial_drag -= steps * DIAL_STEP;
        state.hub.panel_input(PanelInput::Dial { steps: steps as i8 });
        state.dial_turn += steps as i32;
    }
}

/// Edit knob `knob` (0..8, the panel's knob `knob + 1`). Dragging up or right, or scrolling up, turns
/// it up; the value is 0..=127 and a packet is sent only when it changes.
#[allow(clippy::cast_possible_truncation, reason = "the knob index is below KNOB_COUNT, which fits in u8")]
pub(crate) fn turn_knob(ui: &mut egui::Ui, state: &mut State, knob: usize, response: &egui::Response) {
    if response.dragged() {
        let d = response.drag_delta();
        state.knob_drag[knob] += d.x - d.y;
    }
    if response.hovered() {
        let scroll = ui.input_mut(|i| std::mem::replace(&mut i.smooth_scroll_delta, Vec2::ZERO));
        state.knob_drag[knob] += scroll.y;
    }
    if response.drag_stopped() {
        state.knob_drag[knob] = 0.0;
    }
    let steps = (state.knob_drag[knob] / KNOB_STEP).trunc().clamp(-64.0, 64.0);
    if steps != 0.0 {
        state.knob_drag[knob] -= steps * KNOB_STEP;
        let value = knob_after(state.knobs[knob], steps as i32);
        if value != state.knobs[knob] {
            state.knobs[knob] = value;
            state.hub.panel_input(PanelInput::Knob { knob: knob as u8, value });
        }
    }
}

/// The knob value `steps` steps from `value`, kept to the 7-bit range.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=KNOB_MAX before the cast")]
fn knob_after(value: u8, steps: i32) -> u8 {
    (i32::from(value) + steps).clamp(0, i32::from(KNOB_MAX)) as u8
}

/// The frame of the SETUP and BANK popovers: an elevated panel with a hairline edge and a shadow.
fn popover_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(theme::ELEVATED)
        .stroke(egui::Stroke::new(1.0_f32, theme::HAIRLINE_HI))
        .corner_radius(6)
        .inner_margin(18)
        .shadow(egui::Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(160) })
}

/// The popovers' look, set on their own Ui so the rest of the editor keeps its style.
fn popover_style(ui: &mut egui::Ui) {
    let body = theme::font_ui(ui.painter(), 12.0);
    let button = theme::font_ui(ui.painter(), 11.0);
    let small = theme::font_ui(ui.painter(), 10.0);
    let style = ui.style_mut();
    style.text_styles.insert(egui::TextStyle::Body, body);
    style.text_styles.insert(egui::TextStyle::Button, button);
    style.text_styles.insert(egui::TextStyle::Small, small);
    let visuals = &mut style.visuals;
    visuals.extreme_bg_color = theme::VOID;
    visuals.selection.bg_fill = theme::ACCENT;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, theme::INK);
    visuals.text_cursor.stroke = egui::Stroke::new(1.5_f32, theme::ACCENT);
    visuals.slider_trailing_fill = true;
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, theme::INK);
    let rest = &mut visuals.widgets.inactive;
    rest.bg_fill = theme::TRACK;
    rest.weak_bg_fill = theme::TRACK;
    rest.bg_stroke = egui::Stroke::new(1.0_f32, theme::HAIRLINE_HI);
    rest.fg_stroke = egui::Stroke::new(1.0_f32, theme::INK_SEC);
    rest.corner_radius = egui::CornerRadius::same(4);
    let hot = &mut visuals.widgets.hovered;
    hot.bg_fill = theme::HOVER;
    hot.weak_bg_fill = theme::HOVER;
    hot.bg_stroke = egui::Stroke::new(1.0_f32, theme::INK_SEC);
    hot.fg_stroke = egui::Stroke::new(1.0_f32, theme::INK);
    hot.corner_radius = egui::CornerRadius::same(4);
    let pressed = &mut visuals.widgets.active;
    pressed.bg_fill = theme::HOVER;
    pressed.weak_bg_fill = theme::HOVER;
    pressed.bg_stroke = egui::Stroke::new(1.0_f32, theme::INK_SEC);
    pressed.fg_stroke = egui::Stroke::new(1.0_f32, theme::INK);
    pressed.corner_radius = egui::CornerRadius::same(4);
}

/// A popover header: the title in spaced caps at the left and a close cross at the right. Returns
/// `true` when the cross is clicked.
fn popover_header(ui: &mut egui::Ui, title: &str) -> bool {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::hover());
    let close = Rect::from_center_size(Pos2::new(rect.right() - 8.0, rect.center().y), Vec2::splat(20.0));
    let response = ui.interact(close, ui.id().with(("popover_close", title)), Sense::click());
    let painter = ui.painter();
    let _ = kit::spaced_label(painter, Pos2::new(rect.left(), rect.center().y), Align2::LEFT_CENTER, title, 11.0, 1.5, theme::INK);
    let color = if response.hovered() { theme::INK } else { theme::INK_SEC };
    let c = close.center();
    let r = 4.5;
    painter.line_segment([c + Vec2::new(-r, -r), c + Vec2::new(r, r)], egui::Stroke::new(1.2_f32, color));
    painter.line_segment([c + Vec2::new(r, -r), c + Vec2::new(-r, r)], egui::Stroke::new(1.2_f32, color));
    response.clicked()
}

/// A 1 px hairline across the popover, with 12 pt above and below.
fn rule(ui: &mut egui::Ui) {
    ui.add_space(12.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, theme::HAIRLINE);
    ui.add_space(12.0);
}

/// A SETUP row: the section name in spaced caps in the label column, the controls to its right.
fn row(ui: &mut egui::Ui, name: &str, controls: impl FnOnce(&mut egui::Ui)) {
    let top = ui.cursor().top();
    let left = ui.cursor().left();
    ui.horizontal_top(|ui| {
        ui.add_space(LABEL_WIDTH + ROW_GAP - ui.spacing().item_spacing.x);
        ui.vertical(|ui| {
            ui.set_width(CONTROL_WIDTH);
            controls(ui);
        });
    });
    let _ = kit::spaced_label(ui.painter(), Pos2::new(left, top + 5.0), Align2::LEFT_TOP, name, 9.0, 1.2, theme::INK_MUTED);
}

/// Width of an outline button for `label`: its spaced caps caption and the padding round it.
#[allow(clippy::cast_precision_loss, reason = "a caption is a few dozen characters at most")]
fn outline_width(painter: &egui::Painter, label: &str) -> f32 {
    let font = skin::geist_mono(painter, 9.0);
    kit::text_width(painter, &font, label) + label.chars().count().saturating_sub(1) as f32 + 24.0
}

/// An outline capsule button with a spaced caps caption. Returns `true` when clicked.
fn outline_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    let size = Vec2::new(outline_width(ui.painter(), label), 20.0);
    let (rect, response) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let hot = enabled && response.hovered();
    let painter = ui.painter();
    let stroke = if hot { theme::INK_SEC } else { theme::HAIRLINE_HI };
    painter.rect_stroke(rect, egui::CornerRadius::same(10), egui::Stroke::new(1.0_f32, stroke), egui::StrokeKind::Inside);
    let color = if !enabled {
        theme::INK_MUTED
    } else if hot {
        theme::INK
    } else {
        theme::INK_SEC
    };
    let _ = kit::spaced_label(painter, rect.center(), Align2::CENTER_CENTER, label, 9.0, 1.0, color);
    enabled && response.clicked()
}

/// A segment selector in the control column. Returns the index of an option newly picked.
fn segment_row(ui: &mut egui::Ui, id_salt: &str, labels: &[String], selected: usize) -> Option<usize> {
    let options: Vec<&str> = labels.iter().map(String::as_str).collect();
    let size = if kit::segment_width(ui.painter(), &options, zerosize_ui::Type::SEGMENT) <= CONTROL_WIDTH {
        zerosize_ui::Type::SEGMENT
    } else {
        zerosize_ui::Type::SUBLABEL
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(CONTROL_WIDTH, 20.0), Sense::hover());
    kit::segment(ui, id_salt, rect.left_center(), &options, selected, size)
}

/// One engine readout: a spaced caption above the value. The hover text, if any, shows on the value.
fn readout(ui: &mut egui::Ui, caption: &str, value: &str, hover: Option<String>) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::hover());
    let painter = ui.painter();
    let _ = kit::spaced_label(painter, rect.left_top(), Align2::LEFT_TOP, caption, 8.0, 1.2, theme::INK_MUTED);
    painter.text(rect.left_top() + Vec2::new(0.0, 13.0), Align2::LEFT_TOP, value, skin::geist_mono(painter, 13.0), theme::INK);
    if let Some(hover) = hover {
        response.on_hover_text(hover);
    }
}

/// The SETUP popover: a status header over the four sections (GENERAL, SOUNDS, DISPLAY, ENGINE).
fn setup_window(ctx: &egui::Context, state: &mut State, snap: &Snapshot) {
    let mut open = state.setup_open;
    egui::Window::new("Setup")
        .title_bar(false)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .frame(popover_frame())
        .constrain_to(ctx.screen_rect())
        .default_height(ctx.screen_rect().height() - SETUP_TOP)
        .anchor(Align2::CENTER_TOP, Vec2::new(0.0, SETUP_TOP))
        .show(ctx, |ui| {
            popover_style(ui);
            ui.set_width(POPOVER_WIDTH);
            setup_contents(ui, state, snap);
        });
    // Closed by its window (or already closed): the menus inside it do not come back with it.
    if !open {
        set_setup_open(state, false);
    }
}

/// Open or close SETUP. Opening it closes every other overlay (the screen's pickers, BANK), and
/// none opens while it is open (see `NativeUiState::overlays_locked`). Closing it closes the SOUNDS
/// tab's menus, which live inside it. Pending file dialogs are left alone.
pub(crate) fn set_setup_open(state: &mut State, open: bool) {
    if open {
        state.native_ui.close_overlays();
        state.bank_open = false;
    } else {
        state.sounds.close_menus();
    }
    state.setup_open = open;
}

/// The SETUP key: open SETUP if it is closed, close it if it is open.
pub(crate) fn toggle_setup(state: &mut State) {
    set_setup_open(state, !state.setup_open);
}

/// The PACKAGE row: the file name and CHOOSE.
fn package_section(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    row(ui, "PACKAGE", |ui| {
        ui.allocate_ui_with_layout(Vec2::new(CONTROL_WIDTH, 20.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            let picking = lock_pick(state).is_some();
            let label = if picking { "CHOOSING\u{2026}" } else { "CHOOSE\u{2026}" };
            let name = snap.package.as_deref().and_then(Path::file_name).map_or_else(
                || "No package chosen".to_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            let font = theme::font_ui(ui.painter(), 12.0);
            let room = CONTROL_WIDTH - outline_width(ui.painter(), label) - 10.0;
            let shown = kit::ellipsize(ui.painter(), &font, &name, room);
            let width = kit::text_width(ui.painter(), &font, &shown);
            let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
            ui.painter().text(rect.left_center(), Align2::LEFT_CENTER, &shown, font, theme::INK);
            if let Some(path) = &snap.package {
                response.on_hover_text(path.display().to_string());
            }
            ui.add_space(10.0);
            if outline_button(ui, label, !picking) {
                start_choose_package(state);
            }
        });
    });
}

/// The ENGINE row: speed, CPU load, dropouts and latency.
fn engine_section(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    let ready = matches!(snap.status, Some(Status::Ready { .. }));
    let speed = match state.speed.filter(|_| ready) {
        Some(s) => format!("{s:.2}\u{00D7}"),
        None => "\u{2013}".into(),
    };
    let load = match state.cpu_load.filter(|_| ready) {
        Some(l) => format!("{:.0}%", l * 100.0),
        None => "\u{2013}".into(),
    };
    let (dropouts, frames) = snap.stats.map_or((0, 0), |s| (s.underrun_calls, s.underrun_frames));
    let (latency, latency_note) = latency_readout(state.hub.latency_ms(), snap.stats.as_ref());
    row(ui, "ENGINE", |ui| {
        ui.columns(4, |cols| {
            readout(&mut cols[0], "SPEED", &speed, None);
            readout(&mut cols[1], "CPU", &load, None);
            readout(&mut cols[2], "DROPOUTS", &dropouts.to_string(), Some(format!("{frames} frames")));
            readout(&mut cols[3], "LATENCY", &latency, latency_note);
        });
    });
}

fn setup_contents(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    if popover_header(ui, "SETUP") {
        set_setup_open(state, false);
    }
    rule(ui);
    // The body fills the window below its header and scrolls when it is taller (the analog
    // channels open): the window's top edge sits at `SETUP_TOP`, and the frame, header and rule take
    // `SETUP_CHROME` more.
    let body_max = (ui.ctx().screen_rect().height() - SETUP_TOP - SETUP_CHROME).max(120.0);
    egui::ScrollArea::vertical().id_salt("setup_scroll").max_height(body_max).show(ui, |ui| {
        ui.set_width(POPOVER_WIDTH);
        setup_sections(ui, state, snap);
    });
}

/// The SETUP settings as one list: the status line, then GENERAL, SOUNDS, DISPLAY and ENGINE, each
/// under its heading, with a rule between sections.
pub(crate) fn setup_sections(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    let (text, dot) = status_pill(snap, state.compiling);
    status_line(ui, &text, dot);
    if let Some(note) = state.hub.restore_note() {
        ui.add_space(6.0);
        ui.label(RichText::new(note).font(theme::font_ui(ui.painter(), 11.0)).color(theme::INK_SEC));
    }
    rule(ui);

    section_heading(ui, "GENERAL");
    general_tab(ui, state, snap);
    rule(ui);

    section_heading(ui, "SOUNDS");
    sounds_tab(ui, state, snap);
    rule(ui);

    section_heading(ui, "DISPLAY");
    display_tab(ui, state);
    rule(ui);

    section_heading(ui, "ENGINE");
    engine_tab(ui, state, snap);
}

/// A section's title: spaced caps in the ink colour, 14 pt above and 6 pt below.
fn section_heading(ui: &mut egui::Ui, title: &str) {
    ui.add_space(14.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 14.0), Sense::hover());
    let _ = kit::spaced_label(ui.painter(), rect.left_top(), Align2::LEFT_TOP, title, 11.0, 1.5, theme::INK);
    ui.add_space(6.0);
}

/// GENERAL: the package, the V-Card, DAW sync.
fn general_tab(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    package_section(ui, state, snap);
    rule(ui);

    row(ui, "V-CARD", |ui| {
        let labels: Vec<String> = CardMode::ALL.iter().map(|card| card.label().to_uppercase()).collect();
        let selected = CardMode::ALL.iter().position(|&card| card == state.card).unwrap_or(0);
        if let Some(i) = segment_row(ui, "card", &labels, selected) {
            choose_card(state, CardMode::ALL[i]);
        }
    });
    ui.add_space(10.0);

    row(ui, "DAW SYNC", |ui| {
        let on = daw_sync_on(&state.params);
        let labels = ["ON".to_owned(), "OFF".to_owned()];
        if let Some(i) = segment_row(ui, "daw_sync", &labels, usize::from(!on)) {
            choose_daw_sync(&state.params, i == 0);
        }
    });
}

/// SOUNDS: the samples, presets, projects, PC card, memory and reset.
fn sounds_tab(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    sounds::rows(ui, state, snap);
}

/// DISPLAY: the skin and the backlight.
fn display_tab(ui: &mut egui::Ui, state: &mut State) {
    row(ui, "SKIN", |ui| {
        let labels: Vec<String> = SkinMode::ALL.iter().map(|mode| mode.label().to_uppercase()).collect();
        let selected = SkinMode::ALL.iter().position(|&mode| mode == state.skin).unwrap_or(0);
        if let Some(i) = segment_row(ui, "skin", &labels, selected) {
            set_skin_mode(state, SkinMode::ALL[i]);
        }
    });
    ui.add_space(10.0);

    row(ui, "BACKLIGHT", |ui| {
        const COLOURS: [Backlight; 3] = [Backlight::Red, Backlight::Amber, Backlight::Green];
        let labels: Vec<String> = COLOURS.iter().map(|colour| colour.name().to_uppercase()).collect();
        let selected = COLOURS.iter().position(|&colour| colour == state.backlight).unwrap_or(0);
        if let Some(i) = segment_row(ui, "backlight", &labels, selected) {
            choose_backlight(state, COLOURS[i]);
        }
    });
    ui.add_space(10.0);

    if state.skin == SkinMode::Hd {
        row(ui, "3D BACKGROUND", |ui| {
            let labels = ["OFF".to_owned(), "ON".to_owned()];
            let on = state.params.bg3d.load(Ordering::Relaxed);
            if let Some(i) = segment_row(ui, "bg3d", &labels, usize::from(on)) {
                choose_bg3d(state, i == 1);
            }
        });
        ui.add_space(10.0);
    }
}

/// ENGINE: the buffer, the engine's numbers and the analog channels.
fn engine_tab(ui: &mut egui::Ui, state: &mut State, snap: &Snapshot) {
    row(ui, "BUFFER", |ui| {
        let labels: Vec<String> = Buffer::ALL.iter().map(|b| b.name().to_uppercase()).collect();
        let selected = Buffer::ALL.iter().position(|&b| b == state.params.buffer.get()).unwrap_or(0);
        if let Some(i) = segment_row(ui, "buffer", &labels, selected) {
            choose_buffer(&state.params, Buffer::ALL[i]);
        }
    });
    ui.add_space(10.0);

    engine_section(ui, state, snap);
    rule(ui);
    adc_section(ui, state);
}

/// The user's V-CARD: the editor of that card shows at once, and its name is saved with the project.
fn choose_card(state: &mut State, card: CardMode) {
    if state.card == card {
        return;
    }
    state.card = card;
    if let Ok(mut saved) = state.params.card.lock() {
        state.card.name().clone_into(&mut saved);
    }
    state.native_ui.reset();
    state.card_ui.reset();
    state.lcd_shown.clear();
    state.hub.set_card(state.card);
}

/// The user's backlight: shown, saved with the project and kept for new instances.
fn choose_backlight(state: &mut State, backlight: Backlight) {
    if state.backlight == backlight {
        return;
    }
    state.backlight = backlight;
    if let Ok(mut saved) = state.params.backlight.lock() {
        backlight.name().clone_into(&mut saved);
    }
    state.params.settings.remember(Change::Backlight(backlight));
}

/// The user's 3D BACKGROUND: shown at once, kept for the instance and for new instances. Not saved
/// with the project.
fn choose_bg3d(state: &mut State, on: bool) {
    state.params.bg3d.store(on, Ordering::Relaxed);
    state.bg3d.set_enabled(on);
    state.params.settings.remember(Change::Bg3d(on));
}

/// The user's BUFFER: saved with the project, applied by the next block and kept for new instances.
fn choose_buffer(params: &VxtParams, buffer: Buffer) {
    params.buffer.choose(buffer);
    params.settings.remember(Change::Buffer(buffer));
}

/// The user's DAW SYNC: saved with the project and kept for new instances.
fn choose_daw_sync(params: &VxtParams, on: bool) {
    if let Ok(mut saved) = params.daw_sync.lock() {
        (if on { "on" } else { "off" }).clone_into(&mut saved);
    }
    params.settings.remember(Change::DawSync(on));
}

/// Whether DAW SYNC is on: the saved setting, on unless it says `off`.
fn daw_sync_on(params: &VxtParams) -> bool {
    params.daw_sync.lock().map_or(true, |name| name.as_str() != "off")
}

/// The BANK popover: BANK down and up, and NUM 1 to 10 (the palette keys).
fn bank_window(ctx: &egui::Context, state: &mut State) {
    let mut open = state.bank_open;
    egui::Window::new("Bank")
        .title_bar(false)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .frame(popover_frame())
        .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-20.0, -20.0))
        .show(ctx, |ui| {
            popover_style(ui);
            ui.set_width(BANK_WIDTH);
            if popover_header(ui, "BANK") {
                state.bank_open = false;
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                popover_switch(ui, state, "BANK \u{25BC}", Switch::BankDown, "BANK down: bank down by 10 patches.");
                popover_switch(ui, state, "BANK \u{25B2}", Switch::BankUp, "BANK up: bank up by 10 patches.");
            });
            ui.add_space(8.0);
            let caption = RichText::new("NUM 1 TO 10 (PALETTE PAGE)").font(theme::font_ui(ui.painter(), 10.0)).color(theme::INK_SEC);
            ui.label(caption);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for (i, switch) in NUM_SWITCHES.into_iter().enumerate() {
                    let label = if i == 9 { "0".to_owned() } else { (i + 1).to_string() };
                    popover_switch(ui, state, &label, switch, "Loads the patch shown on this tile of the PALETTE page.");
                }
            });
        });
    // BANK never shows over SETUP: SETUP closes it when it opens, and it stays closed meanwhile.
    state.bank_open = state.bank_open && open && !state.setup_open;
}

/// A popover key that sends a switch while it is held.
fn popover_switch(ui: &mut egui::Ui, state: &mut State, label: &str, switch: Switch, hint: &str) {
    let response = ui.add(egui::Button::new(label).min_size(Vec2::new(56.0, 30.0)));
    sync_switch(state, switch, response.is_pointer_button_down_on());
    response.on_hover_text(hint);
}

/// The open flag of the analog channels. It lives in the egui context, so it is kept between frames
/// and the preview can open the section.
const ADC_OPEN_ID: &str = "setup_adc_open";

/// The analog channels, collapsed by default. A heading row opens and closes them; each slider sends
/// its value to the panel model.
fn adc_section(ui: &mut egui::Ui, state: &mut State) {
    let open_id = egui::Id::new(ADC_OPEN_ID);
    let was_open = ui.ctx().data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(POPOVER_WIDTH, 22.0), Sense::click());
    let open = was_open != response.clicked();
    ui.ctx().data_mut(|d| d.insert_temp(open_id, open));
    if open && !was_open {
        // Opening the section brings it into view in the scrolling body.
        ui.scroll_to_rect(rect, Some(egui::Align::TOP));
    }

    let painter = ui.painter().clone();
    let color = if response.hovered() { theme::INK } else { theme::INK_SEC };
    let _ = kit::spaced_label(
        &painter,
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        "ANALOG CHANNELS (RAW 10-BIT ADC)",
        9.0,
        1.2,
        color,
    );
    let dir = i8::from(!open);
    kit::draw_chevron(&painter, Pos2::new(rect.right() - 8.0, rect.center().y), dir, color);
    if !open {
        return;
    }

    ui.add_space(8.0);
    let note = "Values the panel model reports to the system OS. The function of each channel is not mapped yet.";
    ui.label(RichText::new(note).font(theme::font_ui(ui.painter(), 10.0)).color(theme::INK_SEC));
    ui.add_space(8.0);
    egui::Grid::new("adc-grid").num_columns(4).spacing([10.0, 6.0]).show(ui, |ui| {
        for ch in 0..ADC_CHANNELS {
            let boot = ch == ADC_BOOT_CHANNEL;
            let caption = format!("ch {ch:02} {:>4}", state.adc[ch]);
            let caption = RichText::new(caption).font(skin::geist_mono(ui.painter(), 9.0)).color(theme::INK_SEC);
            let slider = egui::Slider::new(&mut state.adc[ch], 0..=ADC_MAX).text(caption).show_value(false);
            let response = ui.scope(|ui| {
                // The handle's radius is a fraction of the slider's height, and the height is at least
                // the Body text row, so the Body style shrinks too. Nothing else in this scope uses Body.
                let body = theme::font_ui(ui.painter(), 8.0);
                ui.spacing_mut().slider_width = 32.0;
                ui.spacing_mut().slider_rail_height = 3.0;
                ui.spacing_mut().interact_size.y = 12.0;
                let style = ui.style_mut();
                style.text_styles.insert(egui::TextStyle::Body, body);
                let visuals = &mut style.visuals;
                visuals.handle_shape = egui::style::HandleShape::Circle;
                // The rail and an idle handle share the inactive fill, so both take the ink colour.
                let ink = if boot { theme::INK_MUTED } else { theme::INK };
                for w in [&mut visuals.widgets.inactive, &mut visuals.widgets.hovered, &mut visuals.widgets.active] {
                    w.bg_fill = ink;
                    w.fg_stroke = egui::Stroke::NONE;
                }
                ui.add_enabled(!boot, slider)
            });
            let response = response.inner;
            let response = if boot {
                response.on_disabled_hover_text("Boot channel: the system OS waits for it, so it stays at 0.")
            } else {
                response
            };
            if response.changed() {
                send_analog(&state.hub, ch, state.adc[ch]);
            }
            if ch % 4 == 3 {
                ui.end_row();
            }
        }
    });
}

/// Start the package file dialog. It is asynchronous: the future is polled once per frame by
/// [`poll_choose_package`], so no nested event loop runs inside the egui draw callback (a modal
/// `NSOpenPanel` there re-enters baseview and panics with `RefCell already borrowed`).
fn start_choose_package(state: &mut State) {
    open_dialog(&state.pending_pick, || {
        Box::pin(
            rfd::AsyncFileDialog::new()
                .set_title("Choose your V-Synth XT OS package")
                .add_filter("V-Synth OS package (ZIP)", &["zip"])
                .pick_file(),
        )
    });
}

/// Open a file dialog and put its future in `slot`, to be polled once per frame. `make` builds the
/// future, so it runs where the dialog must be created.
/// On macOS the dialog is opened from the main queue after the current frame: in hosts whose app loop
/// is not a running `NSApplication` (VCV Rack), rfd falls back to a blocking `runModal`, and running it
/// inside baseview's draw callback re-enters the view, which aborts the host.
#[cfg(target_os = "macos")]
fn open_dialog<T: Send + 'static>(slot: &Arc<Mutex<Option<T>>>, make: impl FnOnce() -> T + Send + 'static) {
    let slot = Arc::clone(slot);
    dispatch2::DispatchQueue::main().exec_async(move || {
        let future = make();
        *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(future);
    });
}

/// Open a file dialog and put its future in `slot`, to be polled once per frame. See the macOS version.
/// Here the future is made right away, inside the frame, because making it cannot re-enter the window:
/// on Windows rfd builds and shows the dialog on a thread of its own, with no owner window (no
/// `set_parent`), so no modal loop runs on this thread; on Linux the xdg-portal future does nothing until
/// polled and then talks to the portal (or a zenity process) over D-Bus, and the X11 baseview owns its
/// handler outright, so nothing can re-enter it.
#[cfg(not(target_os = "macos"))]
fn open_dialog<T: Send + 'static>(slot: &Arc<Mutex<Option<T>>>, make: impl FnOnce() -> T + Send + 'static) {
    let future = make();
    *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(future);
}

/// The pending dialog slot. A poisoned lock still holds a valid slot, so its contents are used.
fn lock_pick(state: &State) -> std::sync::MutexGuard<'_, Option<PickFuture>> {
    state.pending_pick.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Poll the open file dialog without blocking. A finished dialog with a choice applies it.
/// While the dialog is open the frame is asked to repaint, so the poll keeps running.
fn poll_choose_package(ctx: &egui::Context, state: &mut State) {
    let mut slot = lock_pick(state);
    let Some(future) = slot.as_mut() else {
        return;
    };
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(picked) => {
            *slot = None;
            drop(slot);
            if let Some(handle) = picked {
                apply_package(state, handle.path());
            }
        }
        Poll::Pending => {
            drop(slot);
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// Save the package path in the plugin state and restart the engine on it. The path also becomes
/// the default for new instances (`config.txt`), because the state only lives in this project.
fn apply_package(state: &mut State, path: &Path) {
    if let Ok(mut saved) = state.params.package_path.lock() {
        *saved = path.to_string_lossy().into_owned();
    }
    // A tiny write on this thread, no worker, so nothing outlives the plugin's `Drop`. A failure
    // or a path the file can't hold (`#`, edge spaces) is not the user's problem: this instance
    // keeps the path in its state either way.
    if let Some(dir) = config::app_support_dir() {
        match config::save_package(&dir, path) {
            Ok(true) => {}
            Ok(false) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    nih_plug::nih_log!("package path can't be stored in config.txt, kept in this instance only");
                }
            }
            Err(e) => {
                if cfg!(any(debug_assertions, feature = "profiling")) {
                    nih_plug::nih_log!("could not save the package path to config.txt: {e}");
                }
            }
        }
    }
    state.hub.set_package(path);
}

/// Read one `.p00` file's body whatever its name (for a load into a slot the user picks), with the
/// errors of [`read_p00`].
fn read_p00_body(path: &Path) -> Result<Vec<u8>, String> {
    let (name, bytes) = read_p00_bytes(path)?;
    p00::parse_body(&bytes).map_err(|error| format!("{name}: {error}"))
}

/// A `.p00` file's name and bytes; a file larger than a patch is refused without being read whole.
fn read_p00_bytes(path: &Path) -> Result<(String, Vec<u8>), String> {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let oversized = std::fs::metadata(path).is_ok_and(|meta| meta.len() > 2 * FILE_LEN as u64);
    if oversized {
        return Err(format!("{name}: {}", P00Error::WrongSize));
    }
    let bytes = std::fs::read(path).map_err(|error| format!("{name}: {error}"))?;
    Ok((name, bytes))
}

/// Wraps the egui editor so the engine publishes its framebuffer only while a window is open, and
/// pins the window to the persisted skin's panel size.
pub struct Monitor {
    inner: Box<dyn Editor>,
    hub: Arc<Hub>,
    params: Arc<VxtParams>,
}

impl Monitor {
    #[must_use]
    pub fn new(inner: Box<dyn Editor>, hub: Arc<Hub>, params: Arc<VxtParams>) -> Self {
        Self { inner, hub, params }
    }
}

impl Editor for Monitor {
    fn spawn(&self, parent: ParentWindowHandle, context: Arc<dyn GuiContext>) -> Box<dyn Any + Send> {
        // The window opens at the size the inner editor reads from its state, so pin that first.
        crate::pin_persisted_editor_size(&self.params);
        let window = self.inner.spawn(parent, context);
        self.hub.set_framebuffer_wanted(true);
        Box::new(OpenWindow { _window: window, hub: Arc::clone(&self.hub) })
    }

    /// The panel's size for the current skin, in logical points: the requested size while the host
    /// is being asked to resize, the pinned size otherwise. A host asks for it before `spawn`, so
    /// the persisted size is pinned here too (as `spawn` does), unless the window is open: then
    /// the size is the open window's, and is left alone.
    fn size(&self) -> (u32, u32) {
        if !self.params.editor_state.is_open() {
            crate::pin_persisted_editor_size(&self.params);
        }
        self.inner.size()
    }

    /// On macOS the system scales the window, so the host's scale factor is refused: a stored
    /// factor would make the window open at a multiple of the panel's size. Elsewhere it is passed
    /// on, and the window and the host both use physical pixels as the editor describes.
    fn set_scale_factor(&self, factor: f32) -> bool {
        if cfg!(target_os = "macos") {
            return false;
        }
        self.inner.set_scale_factor(factor)
    }

    fn param_value_changed(&self, id: &str, normalized_value: f32) {
        self.inner.param_value_changed(id, normalized_value);
    }

    fn param_modulation_changed(&self, id: &str, modulation_offset: f32) {
        self.inner.param_modulation_changed(id, modulation_offset);
    }

    fn param_values_changed(&self) {
        self.inner.param_values_changed();
    }
}

/// The open window. Dropping it turns the framebuffer publishing off.
struct OpenWindow {
    _window: Box<dyn Any + Send>,
    hub: Arc<Hub>,
}

impl Drop for OpenWindow {
    fn drop(&mut self) {
        self.hub.set_framebuffer_wanted(false);
        // Closing the panel is a natural point to save: take the state now, off this thread.
        self.hub.save_soon();
    }
}

/// Lift the pen from the firmware's LCD.
fn release_pen(state: &mut State) {
    state.pen_active = false;
    state.pen = None;
    state.hub.panel_input(PanelInput::Touch { x: 0, y: 0, down: false });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latency_readout_shows_what_the_engine_added_after_drop_outs() {
        assert_eq!(latency_readout(23.5, None), ("23.5 ms".to_string(), None));
        let at_setting = Stats { fill_setting: 1024, fill_live: 1024, ..Stats::default() };
        assert_eq!(latency_readout(23.5, Some(&at_setting)), ("23.5 ms".to_string(), None));
        // 441 frames more than the setting are 10 ms at 44.1 kHz.
        let raised = Stats { fill_setting: 1024, fill_live: 1465, ..Stats::default() };
        let (text, note) = latency_readout(23.5, Some(&raised));
        assert_eq!(text, "33.5 ms");
        let note = note.expect("explained");
        assert!(note.contains("23.5 ms reported") && note.contains("10.0 ms"), "{note}");
        assert!(note.contains("drop-outs") && !note.contains("saved"), "{note}");
        // Queued ahead for a capture's pause: said so, not blamed on drop-outs.
        let saving = Stats { fill_setting: 1024, fill_live: 1465, fill_boost: 441, ..Stats::default() };
        let (text, note) = latency_readout(23.5, Some(&saving));
        assert_eq!(text, "33.5 ms");
        let note = note.expect("explained");
        assert!(note.contains("10.0 ms queued ahead while the state is saved") && !note.contains("drop-outs"), "{note}");
    }

    #[test]
    fn the_analyzer_drains_only_while_shown_and_live() {
        use crate::native_ui::card::ANALYZER_PAGE;
        use crate::native_ui::Page;
        let mut st = state();
        assert!(!analyzer_drains(&st, true), "the V-Synth editor opens on HOME");
        st.native_ui.page = Page::Analyzer;
        assert!(analyzer_drains(&st, true), "ANALYZER is shown and live");
        assert!(!analyzer_drains(&st, false), "no native picture: nothing is drawn");
        st.setup_open = true;
        assert!(!analyzer_drains(&st, true), "SETUP covers the page");
        st.setup_open = false;
        st.native_ui.analyzer_page.live = false;
        assert!(!analyzer_drains(&st, true), "a frozen page reads nothing");
        st.native_ui.analyzer_page.live = true;
        st.card = CardMode::Vc2;
        assert!(!analyzer_drains(&st, true), "VC-2 is shown on its HOME page, not ANALYZER");
        st.card_ui.vc2.page = ANALYZER_PAGE;
        assert!(analyzer_drains(&st, true), "VC-2's ANALYZER page is shown and live");
        st.card_ui.analyzer_page.live = false;
        assert!(!analyzer_drains(&st, true), "a frozen card page reads nothing");
    }

    /// `n` frames of a 1 kHz tone at `amp`, from frame `*at` on, which advances past them.
    #[allow(clippy::cast_precision_loss, reason = "test frame counts stay far below 2^24, where f32 is exact")]
    fn tone_frames(at: &mut usize, n: usize, amp: f32) -> Vec<[f32; 2]> {
        let rate = 48_000.0_f32;
        let frames = (0..n)
            .map(|i| {
                let t = (*at + i) as f32 / rate;
                let s = amp * (std::f32::consts::TAU * 1000.0 * t).sin();
                [s, s]
            })
            .collect();
        *at += n;
        frames
    }

    /// One editor frame with no audio thread: drains the output copy into the shown analyzer.
    fn drain_frame(st: &mut State) {
        let ctx = nih_plug_egui::egui::Context::default();
        let raw = nih_plug_egui::egui::RawInput { predicted_dt: 1.0 / 60.0, ..Default::default() };
        let _ = ctx.run(raw, |ctx| drain_analyzer(ctx, st));
    }

    /// Going live restarts the analysis from the newest audio. The frames the copy held while the page
    /// was away are not fed, the holds and peaks of the earlier live session fall to the floor, frames
    /// written after entry reach the analyzer, and once a frame drains nothing the copy stops at the
    /// lease's end.
    #[test]
    fn going_live_restarts_the_analysis_from_the_newest_audio() {
        let mut st = state();
        st.hub.analyzer.set_rate(48_000.0);
        let mut at = 0;
        // A live session: two seconds of a loud tone, one 1/60 s block per frame.
        for _ in 0..120 {
            st.hub.analyzer.write(&tone_frames(&mut at, 800, 0.5));
            drain_frame(&mut st);
        }
        assert!(st.native_ui.analyzer.view().hold.iter().any(|&db| db > -20.0), "the live session held the tone");

        // Away from the page no frame drains. The lease still covers the next 0.5 s the copy takes.
        st.analyzer_drained = None;
        for _ in 0..30 {
            st.hub.analyzer.write(&tone_frames(&mut at, 800, 0.5));
        }

        // Back on the page: the frames written meanwhile do not reach the analyzer.
        drain_frame(&mut st);
        let view = st.native_ui.analyzer.view();
        assert!(view.hold.iter().all(|&db| db < -60.0), "the holds fell to the floor on entry");
        assert!(view.curve.iter().all(|&db| db < -60.0), "the spectrum fell to the floor on entry");
        assert!(view.meters.iter().all(|m| m.peak_db < -100.0), "the meter peaks fell to the floor on entry");

        // Frames written after entry reach the analyzer.
        for _ in 0..30 {
            st.hub.analyzer.write(&tone_frames(&mut at, 800, 0.5));
            drain_frame(&mut st);
        }
        let rms = st.native_ui.analyzer.view().meters[0].rms_db;
        assert!(rms > -20.0, "frames after entry reach the analyzer: {rms} dB");

        // Away again: the last drain renewed the lease 0.5 s ahead, so the copy takes exactly that
        // much and stops at the lease end. The block that follows the end is dropped whole, and its
        // mark sits at the end, so the reader gets an overrun and no frame from before the cut.
        st.analyzer_drained = None;
        let start = st.analyzer_cursor;
        let mut cursor = start;
        let mut out = Vec::new();
        st.hub.analyzer.write(&tone_frames(&mut at, 24_000, 0.5));
        st.hub.analyzer.write(&tone_frames(&mut at, 24_000, 0.5));
        assert!(matches!(
            st.hub.analyzer.read_since(&mut cursor, &mut out),
            crate::analyzer::tap::Read::Overrun { .. }
        ));
        assert!(out.is_empty(), "no frame from before the lease's end");
        assert_eq!(cursor, start + 24_000, "the copy took exactly 0.5 s");
        st.hub.analyzer.write(&tone_frames(&mut at, 24_000, 0.5));
        st.hub.analyzer.read_since(&mut cursor, &mut out);
        assert!(out.is_empty(), "a write past the lease copies nothing");
        assert_eq!(cursor, start + 24_000, "the cursor does not move past the lease's end");
    }

    /// Reopening the editor starts the analysis afresh: the window's build clears the drain flag, so
    /// the first frame after it restarts the analysis instead of showing the holds of the last session.
    #[test]
    fn reopening_the_editor_does_not_show_the_old_analysis() {
        let ctx = nih_plug_egui::egui::Context::default();
        let mut st = state();
        st.hub.analyzer.set_rate(48_000.0);
        let mut at = 0;
        for _ in 0..120 {
            st.hub.analyzer.write(&tone_frames(&mut at, 800, 0.5));
            drain_frame(&mut st);
        }
        assert!(st.native_ui.analyzer.view().hold.iter().any(|&db| db > -20.0), "the session held the tone");

        // The editor window closes and reopens: its build runs, and no frame drains meanwhile.
        build(&ctx, &mut st);
        drain_frame(&mut st);
        let view = st.native_ui.analyzer.view();
        assert!(view.hold.iter().all(|&db| db < -60.0), "the holds of the old session fell to the floor on reopening");
        assert!(view.curve.iter().all(|&db| db < -60.0), "the spectrum of the old session fell to the floor on reopening");
    }

    pub(super) fn state() -> State {
        let hub = Arc::new(Hub::new());
        let params = VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: std::sync::Mutex::new(String::new()),
            backlight: std::sync::Mutex::new(String::new()),
            skin: std::sync::Mutex::new(String::new()),
            buffer: crate::buffer::BufferField::new(Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            bg3d: std::sync::atomic::AtomicBool::new(true),
            card: crate::state::CardField::new(Arc::clone(&hub)),
            pc_card: crate::state::PcCardField::new(Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(Arc::clone(&hub)),
            preset: crate::preset::PresetField::new(Arc::clone(&hub)),
            work_copy: crate::work_copy::WorkCopyField::new(Arc::clone(&hub)),
            card_work: crate::card_work::CardWorkField::new(Arc::clone(&hub)),
            settings: crate::settings::Global::default(),
        };
        State::new(hub, Arc::new(params))
    }

    /// SETUP opening closes the screen's wave picker and BANK, by either of its keys (the screen's
    /// SETUP key and the XT panel's); closing and opening it again brings neither back.
    #[test]
    fn opening_setup_closes_the_other_overlays() {
        let mut s = state();
        s.native_ui.picker = Some(native_ui::ActivePicker::PcmWave { osc2: false });
        s.bank_open = true;
        dispatch(&mut s, vec![NativeAction::ToggleSetup]);
        assert!(s.setup_open);
        assert_eq!(s.native_ui.picker, None, "the sample selector closed");
        assert!(!s.bank_open, "BANK closed");
        dispatch(&mut s, vec![NativeAction::ToggleSetup]);
        assert!(!s.setup_open);
        assert_eq!(s.native_ui.picker, None);

        s.native_ui.picker = Some(native_ui::ActivePicker::MatrixDest { slot: 2, second: true });
        toggle_setup(&mut s);
        assert!(s.setup_open && s.native_ui.picker.is_none(), "the XT panel's SETUP key closes it too");
    }

    /// While SETUP is open the screen is drawn with its overlays locked, so no picker opens (see
    /// `native_ui::tests::no_picker_opens_while_setup_is_open`), and BANK stays closed.
    #[test]
    fn while_setup_is_open_no_overlay_opens() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut s = state();
        let snap = s.hub.snapshot();
        let screen = Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS);
        let frame = |s: &mut State| {
            let raw = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| screen_area(ui, s, &snap, screen));
                bank_window(ctx, s);
            });
        };
        toggle_setup(&mut s);
        s.bank_open = true;
        frame(&mut s);
        assert!(s.native_ui.overlays_locked, "the screen is told SETUP is open");
        assert!(!s.bank_open, "BANK does not open over SETUP");
        s.native_ui.open_picker(native_ui::ActivePicker::PcmWave { osc2: true });
        assert_eq!(s.native_ui.picker, None);

        toggle_setup(&mut s);
        frame(&mut s);
        assert!(!s.native_ui.overlays_locked);
        s.native_ui.open_picker(native_ui::ActivePicker::PcmWave { osc2: true });
        assert_eq!(s.native_ui.picker, Some(native_ui::ActivePicker::PcmWave { osc2: true }), "SETUP closed: pickers open again");
    }

    /// Issue #2: on macOS the dialog must not be created inside the frame (`make` would attach a sheet
    /// or run `runModal` inside baseview's draw callback). `make` goes to the main queue and never runs
    /// during `open_dialog`, so the slot is still empty when it returns.
    #[cfg(target_os = "macos")]
    #[test]
    fn open_dialog_does_not_make_the_dialog_inside_the_frame_on_macos() {
        use std::cell::Cell;
        use std::sync::atomic::{AtomicBool, Ordering};

        thread_local! {
            /// True on this thread while `open_dialog` runs.
            static IN_CALL: Cell<bool> = const { Cell::new(false) };
        }
        let made_inside = Arc::new(AtomicBool::new(false));
        let slot: Arc<Mutex<Option<u32>>> = Arc::default();
        let flag = Arc::clone(&made_inside);
        IN_CALL.set(true);
        open_dialog(&slot, move || {
            flag.store(IN_CALL.get(), Ordering::SeqCst);
            1
        });
        IN_CALL.set(false);
        assert!(!made_inside.load(Ordering::SeqCst), "make ran inside open_dialog");
        // The test harness never runs the main queue, so the block is still waiting.
        assert!(slot.lock().unwrap().is_none());
    }

    /// Off macOS, making the dialog cannot re-enter the window (see `open_dialog`), so it is made
    /// right away and the slot is filled when `open_dialog` returns.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn open_dialog_makes_the_dialog_right_away_off_macos() {
        let slot: Arc<Mutex<Option<u32>>> = Arc::default();
        open_dialog(&slot, || 1);
        assert_eq!(*slot.lock().unwrap(), Some(1));
    }

    /// An inner editor that reports its state's size, as `nih_plug_egui` does with no resize pending.
    struct ReportsState(Arc<nih_plug_egui::EguiState>);

    impl Editor for ReportsState {
        fn spawn(&self, _: ParentWindowHandle, _: Arc<dyn GuiContext>) -> Box<dyn std::any::Any + Send> {
            Box::new(())
        }
        fn size(&self) -> (u32, u32) {
            self.0.size()
        }
        fn set_scale_factor(&self, _: f32) -> bool {
            true
        }
        fn param_value_changed(&self, _: &str, _: f32) {}
        fn param_modulation_changed(&self, _: &str, _: f32) {}
        fn param_values_changed(&self) {}
    }

    /// A monitor over an editor whose persisted size is `size`, for an unset (HD) skin.
    fn monitor_with_size(size: (u32, u32)) -> Monitor {
        let hub = Arc::new(Hub::new());
        let params = Arc::new(VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: std::sync::Mutex::new(String::new()),
            backlight: std::sync::Mutex::new(String::new()),
            skin: std::sync::Mutex::new(String::new()),
            buffer: crate::buffer::BufferField::new(Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            bg3d: std::sync::atomic::AtomicBool::new(true),
            card: crate::state::CardField::new(Arc::clone(&hub)),
            pc_card: crate::state::PcCardField::new(Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(size.0, size.1),
            machine_state: crate::state::MachineState::new(Arc::clone(&hub)),
            preset: crate::preset::PresetField::new(Arc::clone(&hub)),
            work_copy: crate::work_copy::WorkCopyField::new(Arc::clone(&hub)),
            card_work: crate::card_work::CardWorkField::new(Arc::clone(&hub)),
            settings: crate::settings::Global::default(),
        });
        let inner = ReportsState(Arc::clone(&params.editor_state));
        Monitor::new(Box::new(inner), hub, params)
    }

    #[test]
    fn a_host_asking_for_the_size_before_spawn_gets_the_pinned_size() {
        // A project saved by an older build (1040 x 606) opens at the HD skin's default size.
        let monitor = monitor_with_size((1040, 606));
        assert_eq!(monitor.size(), crate::default_editor_size(crate::skin::layout::SkinMode::Hd));
        // A saved size that is the skin's panel at a scale in range is kept.
        let kept = crate::window_scale::scaled_size(crate::EDITOR_SIZE, 0.75);
        assert_eq!(monitor_with_size(kept).size(), kept);
    }

    #[test]
    fn knob_values_step_and_stop_at_the_ends_of_the_range() {
        assert_eq!(knob_after(64, 1), 65);
        assert_eq!(knob_after(64, -3), 61);
        assert_eq!(knob_after(126, 5), KNOB_MAX);
        assert_eq!(knob_after(2, -9), 0);
        assert_eq!(knob_after(KNOB_START, 0), KNOB_START);
    }

    #[test]
    fn dimple_turns_twelve_degrees_per_detent() {
        assert!(dimple_degrees(0).abs() < 1e-6);
        assert!((dimple_degrees(1) - 12.0).abs() < 1e-6);
        assert!((dimple_degrees(-2) + 24.0).abs() < 1e-6);
    }

    #[test]
    fn lcd_pixels_are_rgb_from_the_framebuffer_word() {
        let mut fb = vec![0u32; LCD_WIDTH * LCD_HEIGHT];
        fb[0] = 0x00FF_8000;
        fb[LCD_WIDTH * LCD_HEIGHT - 1] = 0x0012_3456;
        let image = State::lcd_image(&fb);
        assert_eq!(image.size, [LCD_WIDTH, LCD_HEIGHT]);
        assert_eq!(image.pixels[0], Color32::from_rgb(255, 128, 0));
        assert_eq!(image.pixels[LCD_WIDTH * LCD_HEIGHT - 1], Color32::from_rgb(0x12, 0x34, 0x56));
    }

    #[test]
    fn short_framebuffer_is_padded_with_black() {
        let image = State::lcd_image(&[0x00FF_FFFF]);
        assert_eq!(image.pixels[0], Color32::WHITE);
        assert_eq!(image.pixels[1], Color32::BLACK);
        assert_eq!(image.pixels.len(), LCD_WIDTH * LCD_HEIGHT);
    }

    /// An editor that opens again starts its panel at the power-on values and resends them to the
    /// engine: each channel's first value is its position, not a move, so the resend logs no edit.
    #[test]
    fn a_reopened_editor_resend_is_not_an_edit() {
        let first = state();
        let hub = Arc::clone(&first.hub);
        let params = Arc::clone(&first.params);
        hub.panel_input(vxt_engine::PanelInput::Analog { ch: 3, value: ADC_RESET });
        hub.panel_input(vxt_engine::PanelInput::Analog { ch: 3, value: 600 });
        let mut second = State::new(Arc::clone(&hub), params);
        // The resend runs for a new engine generation.
        second.adc_generation = hub.generation().wrapping_add(1);
        let before = hub.saved.patch_inputs();
        resend_panel_state(&mut second);
        assert_eq!(hub.saved.patch_inputs(), before, "the resend of a reopened editor is not an edit");
    }

    #[test]
    fn power_on_panel_values_match_the_model() {
        let s = state();
        assert_eq!(s.adc[ADC_BOOT_CHANNEL], 0);
        assert!(s.adc.iter().enumerate().all(|(ch, &v)| ch == ADC_BOOT_CHANNEL || v == ADC_RESET));
    }

    /// The text under `shape`, in paint order.
    fn walk_text(shape: &Shape, out: &mut String) {
        match shape {
            Shape::Text(text) => out.push_str(text.galley.text()),
            Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk_text(shape, out)),
            _ => {}
        }
    }

    /// The text SETUP's sections paint, in order, from a headless frame.
    fn setup_text(s: &mut State) -> String {
        let snap = Snapshot { package: None, status: None, error: None, stats: None };
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| setup_sections(ui, s, &snap));
        });
        let mut text = String::new();
        output.shapes.iter().for_each(|clipped| walk_text(&clipped.shape, &mut text));
        text
    }

    /// The text of one headless frame over a 640 × 480 window, drawn by `paint`. Two passes run, as
    /// the window does: a window is sized on its first pass and shows on the second.
    fn frame_text(s: &mut State, mut paint: impl FnMut(&egui::Context, &mut State, &Snapshot)) -> String {
        let snap = s.hub.snapshot();
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)),
            ..egui::RawInput::default()
        };
        let mut frame = |ctx: &egui::Context| paint(ctx, s, &snap);
        let _ = ctx.run(raw.clone(), &mut frame);
        let output = ctx.run(raw, &mut frame);
        let mut text = String::new();
        output.shapes.iter().for_each(|clipped| walk_text(&clipped.shape, &mut text));
        text
    }

    /// The window as the editor draws it: the screen, and SETUP's window over it.
    fn paint_screen(ctx: &egui::Context, s: &mut State, snap: &Snapshot) {
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
            let screen = ui.max_rect();
            screen_area(ui, s, snap, screen);
        });
    }

    /// Opening SETUP by its own action, and a click on a page while it is open, which closes it and
    /// selects the page.
    #[test]
    fn setup_opens_and_closes_by_its_action_and_a_page_click_closes_it() {
        let mut s = state();
        dispatch(&mut s, vec![NativeAction::SetSetup(true)]);
        assert!(s.setup_open);
        dispatch(&mut s, vec![NativeAction::SetSetup(false)]);
        assert!(!s.setup_open);

        dispatch(&mut s, vec![NativeAction::SetSetup(true)]);
        let (page, action) = native_ui::nav_click(2, true);
        assert_eq!(page, Some(2), "the page clicked is selected");
        dispatch(&mut s, action.into_iter().collect());
        assert!(!s.setup_open, "the page click closed SETUP");
    }

    /// SETUP is a window on the LCD skin and a page of the screen on the HD skin.
    #[test]
    fn setup_is_a_window_on_the_lcd_skin_and_a_page_on_the_hd_skin() {
        let mut s = state();
        s.setup_open = true;
        assert_eq!(s.skin, SkinMode::Hd);
        assert!(!setup_window_shown(&s));
        let window = frame_text(&mut s, setup_overlay);
        assert!(!window.contains("GENERAL"), "HD: no Setup window");
        let page = frame_text(&mut s, paint_screen);
        assert!(page.contains("GENERAL") && page.contains("ENGINE"), "HD: the sections are the page");

        s.skin = SkinMode::Lcd;
        assert!(setup_window_shown(&s));
        let window = frame_text(&mut s, setup_overlay);
        assert!(window.contains("GENERAL"), "LCD: the Setup window");
    }

    /// Over the loading view (no package yet) the gear opens SETUP's page, which then shows PACKAGE.
    #[test]
    fn over_the_loading_view_the_gear_shows_the_setup_page() {
        let mut s = state();
        assert_eq!(s.skin, SkinMode::Hd);
        let before = frame_text(&mut s, paint_screen);
        assert!(!before.contains("GENERAL"), "no SETUP page before the gear");
        dispatch(&mut s, vec![NativeAction::ToggleSetup]);
        let after = frame_text(&mut s, paint_screen);
        assert!(after.contains("PACKAGE"), "the page shows the package row");
    }

    /// Choosing another V-CARD while the page is open keeps SETUP open.
    #[test]
    fn choosing_another_card_keeps_setup_open() {
        let mut s = state();
        s.setup_open = true;
        choose_card(&mut s, CardMode::Vc1);
        assert_eq!(s.card, CardMode::Vc1);
        assert!(s.setup_open);
    }

    /// Choosing the LCD skin while the page is open keeps SETUP open, and the next frame draws its window.
    #[test]
    fn choosing_the_lcd_skin_keeps_setup_open_and_its_window_shows() {
        let mut s = state();
        s.setup_open = true;
        set_skin_mode(&mut s, SkinMode::Lcd);
        assert!(s.setup_open);
        let text = frame_text(&mut s, setup_overlay);
        assert!(text.contains("GENERAL"), "the next frame draws the Setup window");
    }

    #[test]
    fn setup_sections_show_the_four_headings_in_order() {
        let mut s = state();
        assert_eq!(s.skin, SkinMode::Hd, "the 3D BACKGROUND row shows on the HD skin");
        let text = setup_text(&mut s);
        let at: Vec<usize> = ["GENERAL", "SOUNDS", "DISPLAY", "ENGINE"]
            .into_iter()
            .map(|heading| text.find(heading).unwrap_or_else(|| panic!("{heading} is not painted")))
            .collect();
        assert!(at.windows(2).all(|pair| pair[0] < pair[1]), "headings out of order: {at:?}");
        for row in ["PACKAGE", "SKIN", "3D BACKGROUND", "BUFFER"] {
            assert_eq!(text.matches(row).count(), 1, "{row} is painted once");
        }
    }

    /// The text the DISPLAY tab paints, in order, from a headless frame.
    fn display_text(s: &mut State) -> String {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| display_tab(ui, s));
        });
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    /// The 3D BACKGROUND row is offered on the HD skin only.
    #[test]
    fn the_display_tab_offers_the_3d_background_on_the_hd_skin_only() {
        let mut s = state();
        assert_eq!(s.skin, SkinMode::Hd);
        assert!(display_text(&mut s).contains("3D BACKGROUND"), "HD skin");
        s.skin = SkinMode::Lcd;
        assert!(!display_text(&mut s).contains("3D BACKGROUND"), "LCD skin");
    }

    /// Choosing OFF or ON in DISPLAY switches the 3D background live, and the parameter the
    /// windows read follows it.
    #[test]
    fn choosing_the_3d_background_switches_it_live() {
        let mut s = state();
        assert!(s.params.bg3d.load(Ordering::Relaxed), "on by default");
        assert!(s.bg3d.is_visible() && s.bg3d.needs_repaint());

        choose_bg3d(&mut s, false);
        assert!(!s.params.bg3d.load(Ordering::Relaxed));
        assert!(!s.bg3d.is_visible() && !s.bg3d.needs_repaint());

        choose_bg3d(&mut s, true);
        assert!(s.params.bg3d.load(Ordering::Relaxed));
        assert!(s.bg3d.is_visible() && s.bg3d.needs_repaint());
    }

    /// The background frames the SETUP page, the card editor's page or the V-Synth editor's page.
    #[test]
    fn the_3d_background_follows_the_page_on_screen() {
        let mut s = state();
        assert_eq!(bg_view(&s), BgView::Home);
        s.native_ui.page = native_ui::Page::Filter;
        assert_eq!(bg_view(&s), BgView::Filter);
        s.setup_open = true;
        assert_eq!(bg_view(&s), BgView::Setup);
        s.setup_open = false;
        s.card = CardMode::Vc1;
        assert_eq!(bg_view(&s), BgView::Card);
    }

    #[test]
    fn backlight_is_restored_from_the_saved_setting() {
        let hub = Arc::new(Hub::new());
        let card = crate::state::CardField::new(Arc::clone(&hub));
        *card.lock().expect("the card name is not poisoned") = "vc1".into();
        let params = VxtParams {
            input_gain: crate::gain::input_param(),
            output_gain: crate::gain::output_param(),
            c1: crate::controller::int_param(vxt_engine::controllers::Controller::C1),
            c2: crate::controller::int_param(vxt_engine::controllers::Controller::C2),
            pad_x: crate::controller::int_param(vxt_engine::controllers::Controller::PadX),
            pad_y: crate::controller::int_param(vxt_engine::controllers::Controller::PadY),
            beam: crate::controller::int_param(vxt_engine::controllers::Controller::Beam),
            package_path: std::sync::Mutex::new(String::new()),
            backlight: std::sync::Mutex::new("green".into()),
            skin: std::sync::Mutex::new("lcd".into()),
            buffer: crate::buffer::BufferField::new(Arc::clone(&hub)),
            daw_sync: std::sync::Mutex::new(String::new()),
            bg3d: std::sync::atomic::AtomicBool::new(true),
            card,
            pc_card: crate::state::PcCardField::new(Arc::clone(&hub)),
            editor_state: nih_plug_egui::EguiState::from_size(crate::EDITOR_SIZE.0, crate::EDITOR_SIZE.1),
            machine_state: crate::state::MachineState::new(Arc::clone(&hub)),
            preset: crate::preset::PresetField::new(Arc::clone(&hub)),
            work_copy: crate::work_copy::WorkCopyField::new(Arc::clone(&hub)),
            card_work: crate::card_work::CardWorkField::new(Arc::clone(&hub)),
            settings: crate::settings::Global::default(),
        };
        let s = State::new(hub, Arc::new(params));
        assert_eq!(s.backlight, Backlight::Green);
        assert_eq!(s.skin, SkinMode::Lcd);
        assert_eq!(s.card, CardMode::Vc1);
        assert_eq!(state().backlight, Backlight::Red);
        assert_eq!(state().skin, SkinMode::Hd);
        assert_eq!(state().card, CardMode::VSynth);
    }

    /// A setting the user changes in SETUP is kept for new instances, key by key.
    #[test]
    fn a_user_change_writes_the_global_settings() {
        use crate::settings::{Global, Settings};
        let dir = crate::settings::tests::TempDir::new("user-change");
        let plugin = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));
        let mut s = State::new(Arc::clone(&plugin.hub), Arc::clone(&plugin.params));
        let other = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));

        set_skin_mode(&mut s, SkinMode::Lcd);
        assert_eq!(Settings::load(Some(&dir.0)).skin, SkinMode::Lcd);
        choose_backlight(&mut s, Backlight::Amber);
        assert_eq!(s.params.backlight.lock().expect("not poisoned").as_str(), "amber");
        choose_daw_sync(&s.params, false);
        assert!(!daw_sync_on(&s.params));
        choose_buffer(&s.params, Buffer::Lowest);
        s.params.settings.remember(Change::Scale(SkinMode::Lcd, 1.25));

        let saved = Settings::load(Some(&dir.0));
        assert_eq!(saved.skin, SkinMode::Lcd);
        assert_eq!(saved.backlight, Backlight::Amber);
        assert!(!saved.daw_sync);
        assert_eq!(saved.buffer, Buffer::Lowest);
        assert!((saved.scale_lcd - 1.25).abs() < 1e-3);

        // The next instance starts from them; one already open keeps its own.
        let next = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));
        assert_eq!(crate::persisted_skin(&next.params), SkinMode::Lcd);
        assert_eq!(next.params.buffer.get(), Buffer::Lowest);
        assert_eq!(next.params.editor_state.size(), crate::window_scale::scaled_size(crate::editor_size(SkinMode::Lcd), 1.25));
        assert_eq!(crate::persisted_skin(&other.params), SkinMode::Hd);
        assert_eq!(other.params.buffer.get(), Buffer::DEFAULT);
        assert!(daw_sync_on(&other.params));
    }

    /// A skin switch keeps the new skin's scale for new instances once the host has made the
    /// window that size, and nothing when the host refuses it.
    #[test]
    fn a_skin_switch_keeps_the_scale_the_window_reaches() {
        use crate::settings::{Global, Settings};
        use crate::window_scale::{default_scale, scaled_size};
        use nih_plug::params::persist::PersistentField;
        let dir = crate::settings::tests::TempDir::new("switch-scale");
        let plugin = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));
        let mut s = State::new(Arc::clone(&plugin.hub), Arc::clone(&plugin.params));
        let host_accepts = |s: &State, size: (u32, u32)| {
            let state = Arc::into_inner(nih_plug_egui::EguiState::from_size(size.0, size.1)).expect("unshared");
            <Arc<nih_plug_egui::EguiState> as PersistentField<'_, _>>::set(&s.params.editor_state, state);
        };

        // HD at 75 %, then LCD: the window goes to LCD at 120 % of its default zoom, as HD is.
        host_accepts(&s, scaled_size(crate::EDITOR_SIZE, 0.75));
        set_skin_mode(&mut s, SkinMode::Lcd);
        let lcd = 0.75 / default_scale(SkinMode::Hd) * default_scale(SkinMode::Lcd);
        let lcd_size = scaled_size(crate::editor_size(SkinMode::Lcd), lcd);
        host_accepts(&s, lcd_size);
        keep_settled_scale(&mut s);
        let saved = Settings::load(Some(&dir.0));
        assert_eq!(saved.skin, SkinMode::Lcd);
        assert_eq!(scaled_size(crate::editor_size(SkinMode::Lcd), saved.scale_lcd), lcd_size);
        let next = crate::VxtEmulator::with_settings(Global::load(Some(dir.0.clone())));
        assert_eq!(next.params.editor_state.size(), lcd_size, "a new instance opens at that size");

        // The host refuses the switch back to HD: no HD scale is kept.
        set_skin_mode(&mut s, SkinMode::Hd);
        keep_settled_scale(&mut s);
        assert!((Settings::load(Some(&dir.0)).scale_hd - Settings::default().scale_hd).abs() < 1e-6);
        assert!(s.settled_scale.is_none());
    }

    /// The editor is made with the plugin, before the host restores a project: opening the window
    /// takes the restored skin, backlight and card, so the skin drawn is the one the window was
    /// sized for.
    #[test]
    fn opening_the_window_takes_the_settings_the_host_restored() {
        let mut s = state();
        assert_eq!(s.skin, SkinMode::Hd);
        "lcd".clone_into(&mut s.params.skin.lock().expect("not poisoned"));
        "green".clone_into(&mut s.params.backlight.lock().expect("not poisoned"));
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| build(ctx, &mut s));
        assert_eq!(s.skin, SkinMode::Lcd);
        assert_eq!(s.backlight, Backlight::Green);
    }

    #[test]
    fn one_headless_frame_runs_and_uploads_the_panel() {
        let ctx = egui::Context::default();
        let mut s = state();
        let mut built = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            if !built {
                build(ctx, &mut s);
                built = true;
            }
            draw(ctx, &mut s);
        });
        // No engine runs in this test, so the LCD keeps the black texture that `build` made.
        let lcd = s.lcd.as_ref().expect("build creates the LCD texture");
        assert_eq!(lcd.size(), [LCD_WIDTH, LCD_HEIGHT]);
        assert!(s.lcd_shown.is_empty());
    }

    #[test]
    fn pill_text_for_a_missing_package_and_errors() {
        let none = Snapshot { package: None, status: None, error: None, stats: None };
        assert_eq!(status_pill(&none, None).0, "No package");
        let failed = Snapshot {
            package: None,
            status: Some(Status::Failed("bad zip".into())),
            error: None,
            stats: None,
        };
        assert_eq!(status_pill(&failed, None).0, "Error: bad zip");
        let booting = Snapshot {
            package: None,
            status: Some(Status::Booting { percent: 42.4 }),
            error: None,
            stats: None,
        };
        assert_eq!(status_pill(&booting, None).0, "Booting 42%");
        let compiling = Snapshot {
            package: None,
            status: Some(Status::Compiling { percent: 63.4 }),
            error: None,
            stats: None,
        };
        assert_eq!(status_pill(&compiling, None).0, "Compiling 63%");
    }

    #[test]
    fn pill_shows_the_backlog_percent_once_the_engine_is_ready() {
        let ready = Snapshot {
            package: None,
            status: Some(Status::Ready { from_cache: true, elapsed: std::time::Duration::ZERO }),
            error: None,
            stats: None,
        };
        assert_eq!(status_pill(&ready, None), ("Ready".into(), DOT_READY));
        assert_eq!(status_pill(&ready, Some(42.0)), ("Compiling 42%".into(), DOT_BUSY));
    }

    /// A `.p00`-shaped file of `len` bytes with the header fields `p00::parse` checks.
    pub(super) fn p00_bytes(len: usize) -> Vec<u8> {
        let mut bytes = vec![0x5A; len];
        bytes[2..6].copy_from_slice(b"SVD0");
        bytes[16..24].copy_from_slice(b"PATaKATE");
        bytes[28..32].copy_from_slice(&[0x00, 0x00, 0x14, 0xFA]);
        bytes
    }

    /// Renders the SETUP window over the HD screen size, closed analog section and open, to
    /// `$NATIVE_UI_OUT/setup.png` and `$NATIVE_UI_OUT/setup_adc.png` for visual inspection.
    #[test]
    #[ignore = "writes PNG previews to $NATIVE_UI_OUT for visual inspection"]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "preview sizes are small")]
    fn render_setup_preview() {
        let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
            eprintln!("NATIVE_UI_OUT is not set: no setup previews written");
            return;
        };
        let out_dir = std::path::PathBuf::from(out);
        std::fs::create_dir_all(&out_dir).expect("create preview directory");
        let size = Vec2::new(crate::EDITOR_SIZE.0 as f32, crate::EDITOR_SIZE.1 as f32);
        let snap = Snapshot {
            package: Some(std::path::PathBuf::from("/Users/example/Downloads/V-Synth XT OS 1.2.zip")),
            status: Some(Status::Ready { from_cache: true, elapsed: Duration::from_millis(900) }),
            error: None,
            stats: None,
        };
        let mut state = state();
        state.setup_open = true;
        state.speed = Some(1.0);
        state.cpu_load = Some(0.42);

        // The analog channels open on a taller canvas, so the section shows whole (in the plugin's
        // 480 pt window it scrolls).
        for (name, adc_open, canvas) in [("setup.png", false, size), ("setup_adc.png", true, Vec2::new(size.x, 760.0))] {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            ctx.data_mut(|d| d.insert_temp(egui::Id::new(ADC_OPEN_ID), adc_open));
            let mut atlas = crate::native_ui::tests::Atlas::default();
            let (rgba, w, h) = crate::native_ui::tests::render_view(&ctx, &mut atlas, canvas, 2.0, &mut |ui, screen| {
                ui.painter().rect_filled(screen, 0.0, theme::VOID);
                setup_window(ui.ctx(), &mut state, &snap);
            });
            crate::native_ui::tests::write_png(&out_dir.join(name), w as u32, h as u32, &rgba);
        }
    }

    /// Render the SETUP page at 2x to `$NATIVE_UI_OUT`: over the V-Synth editor, over the VC-2
    /// editor and over the loading view (no package), each without the 3D background.
    #[test]
    #[ignore = "writes PNG previews to $NATIVE_UI_OUT for visual inspection"]
    fn render_setup_page_previews() {
        use crate::native_ui::tests::{Atlas, render_screen, write_png};
        let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
            eprintln!("NATIVE_UI_OUT is not set: no preview written");
            return;
        };
        let dir = std::path::PathBuf::from(out);
        std::fs::create_dir_all(&dir).expect("create preview directory");
        let snap = Snapshot { package: None, status: None, error: None, stats: None };
        let render = |name: &str, paint: &mut dyn FnMut(&mut egui::Ui, Rect)| {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            let rgba = render_screen(&ctx, &mut Atlas::default(), paint);
            write_png(&dir.join(name), 1280, 960, &rgba);
        };

        let mut s = state();
        let (synth, catalog) = crate::native_ui::tests::sample_state();
        s.native_ui = synth;
        s.setup_open = true;
        render("setup_vsynth.png", &mut |ui, screen| {
            let (_, body) = crate::native_ui::draw(ui, screen, &mut s.native_ui, Some(&catalog), true, true);
            setup_page(ui, &mut s, &snap, body, false);
        });

        let mut s = state();
        s.card_ui = crate::native_ui::card::sample_state(vxt_engine::card_sysex::Model::Vc2, |i| (i % 100) as u8);
        s.setup_open = true;
        render("setup_vc2.png", &mut |ui, screen| {
            let (_, body) = crate::native_ui::card::draw(ui, screen, &mut s.card_ui, true, true);
            setup_page(ui, &mut s, &snap, body, false);
        });

        let mut s = state();
        s.setup_open = true;
        render("setup_loading.png", &mut |ui, _| crate::panels::hd::panel(ui, &mut s, &snap));

        // The whole list at once, in a screen tall enough not to scroll.
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let (rgba, w, h) = crate::native_ui::tests::render_view(&ctx, &mut Atlas::default(), Vec2::new(640.0, 1200.0), 2.0, &mut |ui, screen| {
            ui.painter().rect_filled(screen, 0.0, theme::VOID);
            setup_page(ui, &mut s, &snap, screen.shrink(24.0), false);
        });
        write_png(&dir.join("setup_full.png"), w as u32, h as u32, &rgba);
    }
}
