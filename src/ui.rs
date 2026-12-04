// The settings window (GPUI). GPUI owns the main thread; the tray's hidden
// window lives on the same thread and is pumped by GPUI's message loop.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use crossbeam_channel::Sender;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::component::searchable_list::SearchableListItem;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Disableable as _, Icon, Sizable, Size, Theme};
use gpui_kit::*;

use crate::audio::device::DeviceWatch;
use crate::autostart;
use crate::controls::{self, Choice};
use crate::engine::EngineCommand;
use crate::tray::{self, TrayEvent, TrayState};
use crate::tray_menu;
use std::sync::atomic::{AtomicBool, Ordering};

// The icons the window draws beyond gpui-component's default set.
gpui_kit::assets::icon_assets!(ExtraIcons, [Volume2, ArrowRightFromLine, Users, Monitor]);

/// Set by the tray menu's Partner line: the window scrolls to the Partner card when it shows.
pub(crate) static SHOW_PARTNER: AtomicBool = AtomicBool::new(false);

struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(svg) = voice_svg(path) {
            return Ok(Some(Cow::Borrowed(svg.as_bytes())));
        }
        if let Some(stroke) = path.strip_prefix("wave/") {
            return Ok(Some(Cow::Owned(wave_svg(stroke).into_bytes())));
        }
        match ExtraIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut all = ExtraIcons.list(path)?;
        all.extend(gpui_kit::assets::Assets.list(path)?);
        Ok(all)
    }
}

impl SearchableListItem for Choice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.name.clone().into()
    }

    fn value(&self) -> &String {
        &self.id
    }
}

/// Colours for the light and dark settings window.
pub(crate) struct Palette {
    pub(crate) ground: u32,
    pub(crate) frame: u32,
    pub(crate) card: u32,
    pub(crate) border: u32,
    pub(crate) text: u32,
    pub(crate) sub: u32,
    pub(crate) muted: u32,
    pub(crate) field: u32,
    pub(crate) pop: u32,
    pub(crate) chip: u32,
    pub(crate) track: u32,
    pub(crate) dash: u32,
    pub(crate) hover: u32,
    pub(crate) accent: u32,
    /// The raw "Mic in" meter, and errors.
    pub(crate) raw: u32,
    pub(crate) bad: u32,
}

const LIGHT: Palette = Palette {
    ground: 0xF3F4F6, frame: 0xD5D8DD, card: 0xFFFFFF, border: 0xE3E5E9, text: 0x1B1D21, sub: 0x5A606A,
    muted: 0x6B717B, field: 0xFAFAFB, pop: 0xFFFFFF, chip: 0xF1F2F4, track: 0xDCDFE4, dash: 0xC9CDD3,
    hover: 0xEEF0F2, accent: 0x0F7B6C, raw: 0x7C8592, bad: 0xC4321C,
};

const DARK: Palette = Palette {
    ground: 0x1C1E22, frame: 0x34383F, card: 0x25282D, border: 0x33373E, text: 0xECEEF1, sub: 0xA4AAB3,
    muted: 0x9097A1, field: 0x1E2025, pop: 0x2C3036, chip: 0x2F3339, track: 0x3A3F46, dash: 0x4A5058,
    hover: 0x353A41, accent: 0x2BB3A1, raw: 0x8B93A0, bad: 0xF07167,
};

pub(crate) fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

pub(crate) fn palette(cx: &App) -> &'static Palette {
    if Theme::global(cx).is_dark() { &DARK } else { &LIGHT }
}

/// Applies the theme for Windows' current light or dark setting.
pub(crate) fn apply_theme(window: &mut Window, cx: &mut App) {
    Theme::sync_system_appearance(Some(window), cx);
    let p = palette(cx);
    Theme::update(cx, |t| {
        let k = &mut t.colors;
        k.background = c(p.ground);
        k.foreground = c(p.text);
        k.border = c(p.border);
        k.input = c(p.border);
        k.ring = c(p.accent);
        k.primary = c(p.accent);
        k.primary_hover = c(p.accent);
        k.primary_active = c(p.accent);
        k.primary_foreground = c(0xFFFFFF);
        // Filled buttons (Update, Accept) use white text on the accent colour.
        k.button_primary = c(p.accent);
        k.button_primary_hover = c(p.accent).opacity(0.88);
        k.button_primary_active = c(p.accent).opacity(0.76);
        k.button_primary_foreground = c(0xFFFFFF);
        k.muted = c(p.chip);
        k.muted_foreground = c(p.sub);
        k.popover = c(p.pop);
        k.popover_foreground = c(p.text);
        k.accent = c(p.hover);
        k.accent_foreground = c(p.text);
        k.list = c(p.pop);
        k.list_hover = c(p.hover);
        k.list_active = c(p.hover);
        k.list_active_border = c(p.hover);
        k.switch = c(p.track);
        k.switch_thumb = c(0xFFFFFF);
        k.secondary = c(p.card);
        k.secondary_hover = c(p.hover);
        k.secondary_active = c(p.hover);
        k.secondary_foreground = c(p.text);
        k.title_bar = c(p.ground);
        k.title_bar_border = c(p.ground);
        k.window_border = c(p.frame);
    });
}

/// What the window shows, read from the shared state; compared to skip redraws.
#[derive(Clone, PartialEq)]
struct Snapshot {
    mics: Vec<Choice>,
    speakers: Vec<Choice>,
    outputs: Vec<Choice>,
    mic: Option<String>,
    speaker: Option<String>,
    output: Option<String>,
    aec: bool,
    auto_volume: bool,
    noise: Option<String>,
    mic_active: bool,
    autostart: bool,
    /// Set while the output is the USB/IP microphone.
    usb: Option<UsbStatus>,
    partner: crate::partner::PartnerState,
    update: controls::UpdateStatus,
    /// The newer release's tag, once a check found one.
    available: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum UsbStatus {
    NotInstalled,
    Waiting,
    Connected,
}

impl UsbStatus {
    fn read() -> Self {
        use crate::usbip_mic::CONNECTED;
        if !crate::install::usbip_exe().is_file() {
            UsbStatus::NotInstalled
        } else if CONNECTED.load(Ordering::Relaxed) {
            UsbStatus::Connected
        } else {
            UsbStatus::Waiting
        }
    }
}

impl Snapshot {
    fn read(state: &Mutex<TrayState>) -> Self {
        let autostart = autostart::is_autostart_enabled();
        let st = state.lock().unwrap();
        Snapshot {
            mics: controls::mic_choices(&st),
            speakers: controls::speaker_choices(&st),
            outputs: controls::output_choices(&st),
            mic: st.preferred_mic_id.clone(),
            speaker: st.preferred_speaker_id.clone(),
            output: st.preferred_output_id.clone(),
            aec: st.aec_enabled,
            auto_volume: st.auto_volume,
            noise: Some(st.noise.to_string()),
            mic_active: st.mic_active,
            autostart,
            usb: (st.preferred_output_id.as_deref() == Some(crate::usbip_mic::OUTPUT_ID)).then(UsbStatus::read),
            partner: st.partner.clone(),
            update: controls::UPDATE.lock().unwrap().clone(),
            available: crate::update::AVAILABLE.lock().unwrap().clone(),
        }
    }
}

type DeviceSelect = Entity<SelectState<Vec<Choice>>>;

const FLOOR_DB: f32 = -60.;
/// The meters' frame time (60 a second) and how often their dB numbers change.
const FRAME: Duration = Duration::from_millis(16);
const NUMBER_FRAMES: u32 = 30;

/// The two level meters, in a view of their own: their 60 frames a second
/// notify only this entity.
struct Meters {
    /// Bar levels in dB: jump up to each peak, fall 60 dB a second.
    bars: [f32; 2],
    /// The loudest bar level since the numbers last changed, and the numbers shown.
    held: [f32; 2],
    numbers: [f32; 2],
    active: bool,
    frames: u32,
    last: std::time::Instant,
}

impl Meters {
    fn new() -> Self {
        Meters { bars: [FLOOR_DB; 2], held: [FLOOR_DB; 2], numbers: [FLOOR_DB; 2], active: false, frames: 0, last: std::time::Instant::now() }
    }

    /// One frame: takes the engine's peaks; true when the meters moved.
    fn tick(&mut self) -> bool {
        let (mic, out) = crate::live::take_peaks();
        let before = (self.bars, self.numbers);
        // Timers can fire late, so the fall follows the clock, not the frame count.
        let fall = 60. * std::mem::replace(&mut self.last, std::time::Instant::now()).elapsed().as_secs_f32();
        for (i, peak) in [mic, out].into_iter().enumerate() {
            let target = (20. * peak.max(1e-6).log10()).max(FLOOR_DB);
            let bar = &mut self.bars[i];
            *bar = if target > *bar { target } else { (*bar - fall).max(target) };
            self.held[i] = self.held[i].max(*bar);
        }
        self.frames += 1;
        if self.frames % NUMBER_FRAMES == 0 {
            self.numbers = self.held;
            self.held = self.bars;
        }
        // Sub-pixel moves are not worth a frame: the bars are about 380 px wide.
        let moved = |a: [f32; 2], b: [f32; 2]| a.iter().zip(b).any(|(x, y)| (x - y).abs() > 0.1);
        moved(before.0, self.bars) || before.1 != self.numbers
    }
}

impl Render for Meters {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        v_flex()
            .gap(px(12.))
            .child(meter("Mic in", self.bars[0], self.numbers[0], self.active, p.raw, p))
            .child(meter("Clean out", self.bars[1], self.numbers[1], self.active, p.accent, p))
    }
}

/// What the Live card's details show: queues and recent events.
#[derive(Default)]
struct Live {
    buffers: [usize; 3],
    events: Vec<crate::live::Event>,
    details: bool,
}

fn meter(label: &'static str, bar_db: f32, number_db: f32, active: bool, fill: u32, p: &Palette) -> Div {
    let frac = if active { (bar_db - FLOOR_DB) / -FLOOR_DB } else { 0. };
    v_flex()
        .gap(px(6.))
        .child(
            h_flex()
                .text_size(px(13.))
                .child(div().flex_1().child(label))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(p.sub))
                        .child(if active { format!("{} dB", number_db.round() as i32) } else { "idle".into() }),
                ),
        )
        .child(
            div()
                .h(px(8.))
                .rounded(px(4.))
                .bg(c(p.track))
                .overflow_hidden()
                .child(div().h_full().w(relative(frac)).rounded(px(4.)).bg(c(fill))),
        )
}

pub struct SettingsWindow {
    state: Arc<Mutex<TrayState>>,
    cmd_tx: Sender<EngineCommand>,
    snap: Snapshot,
    mic: DeviceSelect,
    speaker: DeviceSelect,
    output: DeviceSelect,
    noise: DeviceSelect,
    devices_changed: Arc<AtomicBool>,
    live: Live,
    meters: Entity<Meters>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

fn new_select(items: &[Choice], selected: &Option<String>, window: &mut Window, cx: &mut App) -> DeviceSelect {
    cx.new(|cx| {
        let mut s = SelectState::new(items.to_vec(), None, window, cx);
        if let Some(id) = selected {
            s.set_selected_value(id, window, cx);
        }
        s
    })
}

fn sync_select(select: &DeviceSelect, items: &[Choice], selected: &Option<String>, window: &mut Window, cx: &mut App) {
    select.update(cx, |s, cx| {
        s.set_items(items.to_vec(), window, cx);
        if let Some(id) = selected {
            s.set_selected_value(id, window, cx);
        }
    });
}

impl SettingsWindow {
    fn new(
        state: Arc<Mutex<TrayState>>,
        cmd_tx: Sender<EngineCommand>,
        devices_changed: Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        apply_theme(window, cx);
        controls::refresh_devices(&state);
        let snap = Snapshot::read(&state);
        let mic = new_select(&snap.mics, &snap.mic, window, cx);
        let speaker = new_select(&snap.speakers, &snap.speaker, window, cx);
        let output = new_select(&snap.outputs, &snap.output, window, cx);
        let noise = new_select(&controls::noise_choices(), &snap.noise, window, cx);

        type Pick = fn(&Sender<EngineCommand>, String);
        type Current = fn(&Snapshot) -> &Option<String>;
        let mut subs = vec![cx.observe_window_appearance(window, |_, window, cx| apply_theme(window, cx))];
        for (select, pick, current) in [
            (&mic, controls::select_mic as Pick, (|s: &Snapshot| &s.mic) as Current),
            (&speaker, controls::select_speaker as Pick, (|s: &Snapshot| &s.speaker) as Current),
            (&output, controls::select_output as Pick, (|s: &Snapshot| &s.output) as Current),
            (&noise, controls::select_noise as Pick, (|s: &Snapshot| &s.noise) as Current),
        ] {
            subs.push(cx.subscribe_in(select, window, move |this, _, event: &SelectEvent<Vec<Choice>>, _, _| {
                let SelectEvent::Confirm(Some(id)) = event else { return };
                // Re-picking the current device would restart its pipeline and reset the AEC.
                if current(&this.snap).as_ref() != Some(id) {
                    pick(&this.cmd_tx, id.clone());
                }
            }));
        }

        // Meters: 60 frames a second while the window exists, notifying only their view.
        let meters = cx.new(|_| Meters { active: snap.mic_active, ..Meters::new() });
        let weak = meters.downgrade();
        cx.spawn_in(window, async move |_, cx| loop {
            cx.background_executor().timer(FRAME).await;
            if weak.update(cx, |m, cx| if m.tick() { cx.notify() }).is_err() {
                break;
            }
        })
        .detach();

        // Details: the queues as the most seen in each second, and the events.
        cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let r = this.update(cx, |this, cx| {
                let buffers = crate::live::take_queues_ms();
                let events = if this.live.details { crate::live::events() } else { Vec::new() };
                if (buffers, &events) != (this.live.buffers, &this.live.events) && this.live.details {
                    cx.notify();
                }
                this.live.buffers = buffers;
                this.live.events = events;
            });
            if r.is_err() {
                break;
            }
        })
        .detach();

        // Re-read the shared state while the window exists; ends when it closes.
        cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(500)).await;
            if this.update_in(cx, |this, window, cx| this.refresh(window, cx)).is_err() {
                break;
            }
        })
        .detach();

        SettingsWindow { state, cmd_tx, snap, mic, speaker, output, noise, devices_changed, live: Live::default(), meters, scroll: ScrollHandle::new(), _subscriptions: subs }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.devices_changed.swap(false, Ordering::Relaxed) {
            controls::refresh_devices(&self.state);
        }
        let now = Snapshot::read(&self.state);
        if now == self.snap {
            return;
        }
        if (&now.mics, &now.mic) != (&self.snap.mics, &self.snap.mic) {
            sync_select(&self.mic, &now.mics, &now.mic, window, cx);
        }
        if (&now.speakers, &now.speaker) != (&self.snap.speakers, &self.snap.speaker) {
            sync_select(&self.speaker, &now.speakers, &now.speaker, window, cx);
        }
        if (&now.outputs, &now.output) != (&self.snap.outputs, &self.snap.output) {
            sync_select(&self.output, &now.outputs, &now.output, window, cx);
        }
        if now.noise != self.snap.noise {
            sync_select(&self.noise, &controls::noise_choices(), &now.noise, window, cx);
        }
        if now.mic_active != self.snap.mic_active {
            let active = now.mic_active;
            self.meters.update(cx, |m, cx| {
                m.active = active;
                cx.notify();
            });
        }
        self.snap = now;
        cx.notify();
    }
}

/// The RoomMic wave mark: five rounded bars (24-unit box, bars 4 apart, heights 4/10/16/10/4 plus caps).
// The app mark: five rounded bars on a 24-unit grid. Drawn as an SVG so it
// stays centred at small sizes (bars laid out as divs snapped unevenly).
fn wave_svg(stroke: &str) -> String {
    let bars: String = [(4, 4), (8, 10), (12, 16), (16, 10), (20, 4)]
        .map(|(x, h)| format!(r#"<line x1="{x}" y1="{}" x2="{x}" y2="{}"/>"#, 12 - h / 2, 12 + h / 2))
        .concat();
    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="black" stroke-width="{stroke}" stroke-linecap="round">{bars}</svg>"#)
}

/// The Voice card's two icons, drawn for the canvas (no Lucide icon matches them).
fn voice_svg(path: &str) -> Option<&'static str> {
    Some(match path {
        "voice/noise.svg" => r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="black" stroke-width="2" stroke-linecap="round"><path d="M2 12c2-3 3-3 5 0s3 3 5 0 3-3 5 0 3 3 5 0"/><path d="M3 4l18 16"/></svg>"#,
        "voice/auto.svg" => r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="black" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M4 9v6h4l5 4V5L8 9H4z"/><path d="M17 9l3-3M20 9V6h-3"/></svg>"#,
        _ => return None,
    })
}

/// A Voice card row: icon chip, title over a grey line, then the control.
fn voice_row(first: bool, icon: &'static str, title: &'static str, sub: &'static str, p: &Palette) -> Div {
    h_flex()
        .gap(px(12.))
        .px(px(14.))
        .py(px(11.))
        .when(!first, |d| d.border_t_1().border_color(c(p.border)))
        .child(
            div()
                .size(px(30.))
                .flex_none()
                .rounded(px(8.))
                .bg(c(p.chip))
                .flex()
                .items_center()
                .justify_center()
                .child(svg().path(icon).size(px(16.)).text_color(c(p.sub))),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_size(px(13.)).child(title))
                .child(div().mt(px(2.)).text_size(px(12.)).line_height(relative(1.4)).text_color(c(p.sub)).child(sub)),
        )
}

/// `stroke` is in pixels at `box_px`; the SVG is cached per path.
fn wave(box_px: f32, stroke: f32, color: Hsla) -> Svg {
    svg().path(format!("wave/{}", stroke * 24. / box_px)).size(px(box_px)).flex_none().text_color(color)
}

fn card(p: &Palette) -> Div {
    v_flex().bg(c(p.card)).border_1().border_color(c(p.border)).rounded(px(12.))
}

fn section(title: &'static str, p: &Palette) -> Div {
    v_flex().gap(px(8.)).child(
        div().pl(px(2.)).text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(c(p.sub)).child(title),
    )
}

fn device_row(first: bool, icon: IconName, label: &'static str, select: &DeviceSelect, shown: String, p: &Palette) -> Div {
    h_flex()
        .gap(px(12.))
        .px(px(14.))
        .py(px(11.))
        .when(!first, |d| d.border_t_1().border_color(c(p.border)))
        .child(
            div()
                .size(px(30.))
                .flex_none()
                .rounded(px(8.))
                .bg(c(p.chip))
                .text_color(c(p.sub))
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon).size(px(16.))),
        )
        .child(div().w(px(86.)).flex_none().text_size(px(13.)).child(label))
        .child(div().flex_1().min_w_0().child(Select::new(select).placeholder(shown).bg(c(p.field))))
}

impl Render for SettingsWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        if SHOW_PARTNER.swap(false, Ordering::Relaxed) {
            // The body's children: echo card, Voice, Live, Devices, Partner.
            self.scroll.scroll_to_item(4);
        }
        let s = &self.snap;
        let (line, tile_bg, tile_fg) = if s.aec {
            ("On. Discord hears you without the echo from your speakers.", c(p.accent), c(0xFFFFFF))
        } else {
            ("Off. Discord hears your raw mic, echo included.", c(p.chip), c(p.sub))
        };
        let (dot, status) = if s.mic_active {
            (c(p.accent), "Mic in use: an app is recording from RoomMic")
        } else {
            (c(p.dash), "Idle: nothing is recording, mic released")
        };

        // Own title bar: mark, title and close; closing leaves RoomMic in the tray.
        let control = |id: &'static str, area: WindowControlArea, icon: IconName, close: bool| {
            div()
                .id(id)
                .w(px(46.))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .window_control_area(area)
                .hover(move |s| if close { s.bg(c(0xC42B1C)).text_color(c(0xFFFFFF)) } else { s.bg(c(p.hover)) })
                .child(Icon::new(icon).size(px(12.)))
        };
        let title_bar = h_flex()
            .h(px(40.))
            .flex_none()
            .child(
                h_flex()
                    .flex_1()
                    .h_full()
                    .pl(px(18.))
                    .gap(px(10.))
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                    div()
                        .size(px(20.))
                        .rounded(px(6.))
                        .bg(c(p.accent))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(wave(14., 1.4, c(0xFFFFFF))),
                )
                    .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child("RoomMic")),
            )
            .child(control("close", WindowControlArea::Close, IconName::Close, true));

        let echo = card(p).p(px(16.)).gap(px(12.)).child(
            h_flex()
                .gap(px(14.))
                .child(
                    div()
                        .size(px(44.))
                        .flex_none()
                        .rounded(px(12.))
                        .bg(tile_bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(wave(24., 2., tile_fg)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).child("Echo cancellation"))
                        .child(div().text_size(px(13.)).line_height(relative(1.4)).text_color(c(p.sub)).child(line)),
                )
                .child(
                    Switch::new("aec")
                        .checked(s.aec)
                        .with_size(Size::Large)
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            controls::set_aec(&this.cmd_tx, *on);
                            this.state.lock().unwrap().aec_enabled = *on;
                            this.snap.aec = *on;
                            cx.notify();
                        })),
                ),
        )
        .child(
            h_flex()
                .gap(px(8.))
                .pt(px(12.))
                .border_t_1()
                .border_color(c(p.border))
                .text_size(px(12.))
                .text_color(c(p.sub))
                .child(div().size(px(8.)).flex_none().rounded(px(4.)).bg(dot))
                .child(status),
        );

        let live = &self.live;
        let live_card = section("Live", p).child(
            card(p)
                .p(px(14.))
                .gap(px(12.))
                .child(self.meters.clone())
                .child(
                    h_flex()
                        .id("details")
                        .gap(px(6.))
                        .h(px(28.))
                        .px(px(4.))
                        .ml(px(-4.))
                        .rounded(px(6.))
                        .text_size(px(12.))
                        .text_color(c(p.sub))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(p.hover)))
                        .child(Icon::new(if live.details { IconName::ChevronDown } else { IconName::ChevronRight }).size(px(12.)))
                        .child("Details")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.live.details = !this.live.details;
                            this.live.events = if this.live.details { crate::live::events() } else { Vec::new() };
                            cx.notify();
                        })),
                )
                .when(live.details, |card| {
                    let shown = |ms: usize| if s.mic_active { format!("{ms} ms") } else { "–".into() };
                    card.child(
                        v_flex()
                            .gap(px(10.))
                            .pt(px(10.))
                            .border_t_1()
                            .border_color(c(p.border))
                            .child(h_flex().gap(px(8.)).children(
                                ["Mic queue", "Speaker queue", "Output queue"].into_iter().zip(live.buffers).map(|(label, ms)| {
                                    v_flex()
                                        .flex_1()
                                        .gap(px(2.))
                                        .px(px(10.))
                                        .py(px(8.))
                                        .rounded(px(8.))
                                        .bg(c(p.chip))
                                        .child(div().text_size(px(11.)).text_color(c(p.sub)).child(label))
                                        .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(shown(ms)))
                                }),
                            ))
                            .child(
                                v_flex()
                                    .gap(px(4.))
                                    .when(live.events.is_empty(), |list| {
                                        list.child(div().text_size(px(12.)).text_color(c(p.muted)).child("No events yet"))
                                    })
                                    .children(live.events.iter().map(|e| {
                                        h_flex()
                                            .gap(px(10.))
                                            .text_size(px(12.))
                                            .line_height(relative(1.4))
                                            .child(div().flex_none().text_color(c(p.muted)).child(e.time.clone()))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_color(c(if e.error { p.bad } else { p.text }))
                                                    .child(e.text.clone()),
                                            )
                                    })),
                            ),
                    )
                }),
        );

        // Voice: what is done to your voice after the cancellers.
        let voice = section("Voice", p).child(
            card(p)
                .child(
                    voice_row(true, "voice/noise.svg", "Noise suppression", "Removes steady hiss and hum.", p)
                        .child(div().w(px(132.)).flex_none().child(Select::new(&self.noise).bg(c(p.field)))),
                )
                .child(
                    voice_row(
                        false,
                        "voice/auto.svg",
                        "Auto volume",
                        "Lifts quiet speech and stops loud speech from clipping. In a quiet room it also lifts the hiss.",
                        p,
                    )
                    .child(Switch::new("auto_volume").checked(s.auto_volume).on_click(cx.listener(|this, on: &bool, _, cx| {
                        controls::set_auto_volume(&this.cmd_tx, &this.state, *on);
                        this.snap.auto_volume = *on;
                        cx.notify();
                    }))),
                ),
        );

        let devices = section("Devices", p).child(
            card(p)
                .child(device_row(true, IconName::Mic, "Microphone", &self.mic, controls::selected_label(&s.mics, s.mic.as_deref()), p))
                .child(device_row(false, IconName::Volume2, "Speaker", &self.speaker, controls::selected_label(&s.speakers, s.speaker.as_deref()), p))
                .child(device_row(false, IconName::ArrowRightFromLine, "Output", &self.output, controls::selected_label(&s.outputs, s.output.as_deref()), p))
                .when_some(s.usb, |card, usb| {
                    let (dot, text) = match usb {
                        UsbStatus::Connected => (p.accent, "USB mic connected as Microphone (RoomMic)."),
                        UsbStatus::Waiting => (0xD99A1E, "Connecting the USB mic to Windows…"),
                        UsbStatus::NotInstalled => (0xC4321C, "USB mic driver is missing. Reinstall RoomMic to restore it."),
                    };
                    card.child(
                        h_flex()
                            .gap(px(12.))
                            .px(px(14.))
                            .py(px(11.))
                            .border_t_1()
                            .border_color(c(p.border))
                            .text_size(px(12.))
                            .line_height(relative(1.4))
                            .text_color(c(p.sub))
                            .child(
                                div()
                                    .w(px(30.))
                                    .flex_none()
                                    .flex()
                                    .justify_center()
                                    .child(div().size(px(8.)).rounded(px(4.)).bg(c(dot))),
                            )
                            .child(div().flex_1().min_w_0().child(text))
                    )
                }),
        );

        let partner_row = |first: bool, icon: IconName, on: bool, title: String, sub: Option<(u32, &'static str)>| {
            h_flex()
                .gap(px(12.))
                .px(px(14.))
                .py(px(11.))
                .when(!first, |d| d.border_t_1().border_color(c(p.border)))
                .child(
                    div()
                        .size(px(30.))
                        .flex_none()
                        .rounded(px(8.))
                        .bg(c(if on { p.accent } else { p.chip }))
                        .text_color(c(if on { 0xFFFFFF } else { p.sub }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(icon).size(px(16.))),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_size(px(13.)).overflow_hidden().text_ellipsis().whitespace_nowrap().child(title))
                        .when_some(sub, |col, (dot, text)| {
                            col.child(
                                h_flex()
                                    .gap(px(6.))
                                    .mt(px(2.))
                                    .text_size(px(12.))
                                    .line_height(relative(1.4))
                                    .text_color(c(p.sub))
                                    .when(dot != 0, |r| r.child(div().size(px(8.)).flex_none().rounded(px(4.)).bg(c(dot))))
                                    .child(text),
                            )
                        }),
                )
        };
        let button = |id: SharedString, label: &'static str| Button::new(id).label(label).outline().with_size(Size::Small);
        const WAIT: u32 = 0xD99A1E;
        use crate::partner::PartnerState;
        let partner = section("Partner", p).child(card(p).map(|card| match &s.partner {
            PartnerState::Paired { name, online } => card.child(
                partner_row(
                    true,
                    IconName::Users,
                    *online,
                    format!("Paired with {name}"),
                    Some(if *online {
                        (p.accent, "Linked: their voice is removed from your mic")
                    } else {
                        (WAIT, "Offline: RoomMic is not running there")
                    }),
                )
                .child(button("unpair".into(), "Unpair").on_click(cx.listener(|this, _, _, _| controls::unpair(&this.cmd_tx)))),
            ),
            PartnerState::NotPaired { asked_by: Some((id, name)), .. } => {
                let id = *id;
                card.child(
                    partner_row(true, IconName::Users, false, format!("{name} wants to pair"), Some((0, "Each mic will remove the other person’s voice.")))
                        .child(button("decline".into(), "Decline").on_click(cx.listener(|this, _, _, _| controls::decline_pair(&this.cmd_tx))))
                        .child(
                            Button::new("accept")
                                .label("Accept")
                                .primary()
                                .with_size(Size::Small)
                                .on_click(cx.listener(move |this, _, _, _| controls::accept_pair(&this.cmd_tx, id))),
                        ),
                )
            }
            PartnerState::NotPaired { asking: Some((_, name)), .. } => card.child(
                partner_row(true, IconName::Monitor, false, format!("Asked {name} to pair"), Some((WAIT, "Waiting for them to accept…")))
                    .child(button("cancel".into(), "Cancel").on_click(cx.listener(|this, _, _, _| controls::cancel_pair(&this.cmd_tx)))),
            ),
            PartnerState::NotPaired { found, .. } if found.is_empty() => card.child(partner_row(
                true,
                IconName::Users,
                false,
                "No partner found".into(),
                Some((0, "Start RoomMic on the other PC on this network.")),
            )),
            PartnerState::NotPaired { found, .. } => card.children(found.iter().enumerate().map(|(i, (id, name))| {
                let id = *id;
                partner_row(i == 0, IconName::Monitor, false, name.clone(), None).child(
                    button(SharedString::from(format!("pair-{id}")), "Pair")
                        .on_click(cx.listener(move |this, _, _, _| controls::pair_with(&this.cmd_tx, id))),
                )
            })),
        }));

        let start_row = h_flex()
                .gap(px(12.))
                .px(px(14.))
                .py(px(12.))
                .child(div().flex_1().text_size(px(13.)).child("Start with Windows"))
                .child(Switch::new("autostart").checked(s.autostart).on_click(cx.listener(
                    |this, _: &bool, _, cx| {
                        this.snap.autostart = controls::toggle_autostart();
                        cx.notify();
                    },
                )));
        use controls::UpdateStatus;
        const VERSION: &str = concat!("RoomMic ", env!("CARGO_PKG_VERSION"));
        let restarts = "RoomMic restarts by itself after the update.";
        let (title, dot, sub, label, primary, enabled): (String, u32, String, &str, bool, bool) =
            match (&s.update, &s.available) {
                (UpdateStatus::Checking, _) => (VERSION.into(), WAIT, "Checking for updates…".into(), "Check for updates", false, false),
                (UpdateStatus::Downloading, tag) => {
                    (format!("Downloading {}…", tag.as_deref().unwrap_or("")), WAIT, restarts.into(), "Update", true, false)
                }
                (UpdateStatus::Failed(why), tag) => (
                    tag.as_ref().map_or(VERSION.into(), |t| format!("Update available: {t}")),
                    p.bad,
                    why.clone(),
                    "Try again",
                    false,
                    true,
                ),
                (UpdateStatus::Idle(_), Some(tag)) => (
                    format!("Update available: {tag}"),
                    p.accent,
                    format!("You have {}. {restarts}", env!("CARGO_PKG_VERSION")),
                    "Update",
                    true,
                    true,
                ),
                (UpdateStatus::Idle(when), None) => (
                    VERSION.into(),
                    p.accent,
                    match when {
                        Some(t) => format!("Up to date, checked at {t}"),
                        None if crate::install::running_installed() => "Checked at start and once a day".into(),
                        None => "Not checked yet".into(),
                    },
                    "Check for updates",
                    false,
                    true,
                ),
            };
        let install = s.available.is_some();
        let general = section("General", p).child(
            card(p).child(start_row).child(
                h_flex()
                    .gap(px(12.))
                    .px(px(14.))
                    .py(px(11.))
                    .border_t_1()
                    .border_color(c(p.border))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_size(px(13.)).child(title))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .mt(px(2.))
                                    .text_size(px(12.))
                                    .text_color(c(p.sub))
                                    .child(div().size(px(8.)).flex_none().rounded(px(4.)).bg(c(dot)))
                                    .child(div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(sub)),
                            ),
                    )
                    .child(
                        Button::new("update")
                            .label(label)
                            .with_size(Size::Small)
                            .when(primary, |b| b.primary())
                            .when(!primary, |b| b.outline())
                            .disabled(!enabled)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if install { controls::install_update() } else { controls::check_for_update() }
                                this.snap.update = controls::UPDATE.lock().unwrap().clone();
                                cx.notify();
                            })),
                    ),
            ),
        );

        let footer = h_flex()
            .gap(px(12.))
            .child(div().flex_1())
            .child(Button::new("exit").label("Exit").outline().on_click(cx.listener(|this, _, _, cx| {
                let _ = this.cmd_tx.send(EngineCommand::Shutdown);
                cx.quit();
            })));

        v_flex()
            .size_full()
            .bg(c(p.ground))
            .text_color(c(p.text))
            .child(title_bar)
            .child(
                v_flex()
                    .id("body")
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap(px(14.))
                    .pt(px(6.))
                    .px(px(18.))
                    .pb(px(18.))
                    .child(echo)
                    .child(voice)
                    .child(live_card)
                    .child(devices)
                    .child(partner)
                    .child(general)
                    .child(div().flex_1())
                    .child(footer),
            )
    }
}

fn open(
    cx: &mut App,
    state: Arc<Mutex<TrayState>>,
    cmd_tx: Sender<EngineCommand>,
    devices_changed: Arc<AtomicBool>,
) -> Option<AnyWindowHandle> {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(440.), px(960.)), cx))),
        titlebar: Some(TitlebarOptions {
            title: Some("RoomMic".into()),
            appears_transparent: true,
            traffic_light_position: None,
        }),
        is_resizable: false,
        is_minimizable: false,
        app_owns_titlebar_drag: true,
        ..Default::default()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| SettingsWindow::new(state, cmd_tx, devices_changed, window, cx))
    }) {
        Ok((handle, _)) => Some(handle),
        Err(e) => {
            eprintln!("[error] settings window: {:#}", e);
            None
        }
    }
}

/// Runs GPUI's application loop on this thread until Exit; the tray lives inside it.
pub fn run(state: Arc<Mutex<TrayState>>, cmd_tx: Sender<EngineCommand>) -> Result<()> {
    let (events_tx, events_rx) = async_channel::unbounded::<TrayEvent>();
    let app = gpui_kit::application().with_assets(AppAssets).with_quit_mode(QuitMode::Explicit);
    tray::install(cmd_tx.clone(), events_tx.clone())?;
    let watch = DeviceWatch::start()
        .map_err(|e| eprintln!("[warn] device change notifications unavailable: {:#}", e))
        .ok();
    let devices_changed = watch.as_ref().map_or_else(|| Arc::new(AtomicBool::new(false)), |w| w.changed.clone());

    app.run(move |cx| {
        gpui_kit::init(cx);
        // The tray icon shows the engine's state; it changes on Pause/Resume and the echo switch.
        let icon_state = state.clone();
        cx.spawn(async move |cx| {
            let mut shown = None;
            loop {
                let now = {
                    let st = icon_state.lock().unwrap();
                    (st.mic_active, st.aec_enabled)
                };
                if shown != Some(now) {
                    tray::show_state(now.0, now.1);
                    shown = Some(now);
                }
                cx.background_executor().timer(Duration::from_millis(300)).await;
            }
        })
        .detach();
        cx.spawn(async move |cx| {
            let mut settings: Option<AnyWindowHandle> = None;
            let mut menu: Option<WindowHandle<tray_menu::TrayMenu>> = None;
            while let Ok(event) = events_rx.recv().await {
                // Any tray click closes an open menu first.
                if let Some(m) = menu.take() {
                    let _ = m.update(cx, |m, win, cx| m.close_all(win, cx));
                }
                match event {
                    TrayEvent::Open => {
                        let focused = settings
                            .and_then(|w| {
                                w.update(cx, |_, win, _| {
                                    win.activate_window();
                                    win.refresh();
                                })
                                .ok()
                            })
                            .is_some();
                        if !focused {
                            settings = cx.update(|cx| open(cx, state.clone(), cmd_tx.clone(), devices_changed.clone()));
                        }
                    }
                    TrayEvent::Quit => {
                        let _ = cmd_tx.send(EngineCommand::Shutdown);
                        let _ = cx.update(|cx| cx.quit());
                    }
                    TrayEvent::Menu { x, y } => {
                        menu = cx.update(|cx| {
                            tray_menu::open(cx, point(px(x), px(y)), state.clone(), cmd_tx.clone(), events_tx.clone())
                        });
                    }
                }
            }
        })
        .detach();
    });

    drop(watch);
    tray::uninstall();
    Ok(())
}
