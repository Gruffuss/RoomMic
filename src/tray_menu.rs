// The tray icon's right-click menu, drawn by GPUI.
// The menu is a borderless topmost window of exactly its own size; a submenu opens
// as a second such window beside it, without taking focus. Both close when focus
// leaves them, on Escape, or once an item is picked.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::Sender;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::controls::{self, Choice};
use crate::engine::EngineCommand;
use crate::tray::{TrayEvent, TrayState};
use crate::ui::{self, Palette, c};

const MENU_W: f32 = 260.;
const PAD: f32 = 4.;
const ROW_H: f32 = 30.;
const SEP_H: f32 = 9.;
const FLY_W: f32 = 300.;
const GAP: f32 = 2.;
/// Open | Microphone, Speaker, Output | Partner | Echo cancellation, Noise suppression, Auto volume
/// | Start with Windows | Help, Exit; one more row ("Update to …") while a newer release exists.
const MENU_ROWS: f32 = 11.;
const MENU_H: f32 = 2. * PAD + MENU_ROWS * ROW_H + 5. * SEP_H;

const GITHUB_URL: &str = "https://github.com/Gruffuss/RoomMic";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sub {
    Mic,
    Speaker,
    Output,
    Noise,
    Help,
}

struct Snapshot {
    mics: Vec<Choice>,
    speakers: Vec<Choice>,
    outputs: Vec<Choice>,
    mic: Option<String>,
    speaker: Option<String>,
    output: Option<String>,
    aec: bool,
    auto_volume: bool,
    noises: Vec<Choice>,
    noise: Option<String>,
    autostart: bool,
    partner: crate::partner::PartnerState,
    /// The newer release's tag, once a check found one.
    update: Option<String>,
}

impl Snapshot {
    fn read(state: &Mutex<TrayState>) -> Self {
        let autostart = crate::autostart::is_autostart_enabled();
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
            noises: controls::noise_choices(),
            noise: Some(st.noise.to_string()),
            autostart,
            partner: st.partner.clone(),
            update: crate::update::AVAILABLE.lock().unwrap().clone(),
        }
    }

    /// The flyout's rows: (name, checked). Empty means "No devices found".
    fn entries(&self, sub: Sub) -> Vec<(String, bool)> {
        let (items, current) = match sub {
            Sub::Mic => (&self.mics, &self.mic),
            Sub::Speaker => (&self.speakers, &self.speaker),
            Sub::Output => (&self.outputs, &self.output),
            Sub::Noise => (&self.noises, &self.noise),
            Sub::Help => {
                return vec![("GitHub".into(), false)];
            }
        };
        items.iter().map(|ch| (ch.name.clone(), current.as_deref() == Some(ch.id.as_str()))).collect()
    }
}

/// What the two windows share.
struct Shared {
    state: Arc<Mutex<TrayState>>,
    cmd_tx: Sender<EngineCommand>,
    snap: Snapshot,
}

pub struct TrayMenu {
    shared: Arc<Shared>,
    events: async_channel::Sender<TrayEvent>,
    /// The menu's top-left on screen and the work area it must stay in.
    origin: Point<Pixels>,
    area: Bounds<Pixels>,
    fly: Option<(Sub, WindowHandle<Flyout>)>,
    had_focus: bool,
    focus: FocusHandle,
    _activation: Subscription,
}

pub struct Flyout {
    shared: Arc<Shared>,
    sub: Sub,
    menu: WindowHandle<TrayMenu>,
    _activation: Subscription,
}

fn row(id: impl Into<ElementId>, p: &'static Palette) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .h(px(ROW_H))
        .px(px(10.))
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(c(p.hover)))
}

fn check_col(on: bool, p: &Palette) -> Div {
    div()
        .w(px(20.))
        .flex_none()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c(p.accent))
        .when(on, |d| d.child("✓"))
}

fn separator(p: &Palette) -> Div {
    div().h(px(1.)).flex_none().my(px(4.)).bg(c(p.border))
}

fn panel(p: &Palette) -> Div {
    div()
        .size_full()
        .flex()
        .flex_col()
        .p(px(PAD))
        .bg(c(p.pop))
        .text_size(px(13.))
        .text_color(c(p.text))
}

fn popup_options(origin: Point<Pixels>, size: Size<Pixels>, focus: bool, cx: &App) -> WindowOptions {
    let display = cx.displays().into_iter().find(|d| d.bounds().contains(&origin));
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, size))),
        titlebar: None,
        kind: WindowKind::PopUp,
        is_resizable: false,
        is_minimizable: false,
        is_movable: false,
        focus,
        show: true,
        display_id: display.map(|d| d.id()),
        ..Default::default()
    }
}

/// Closes the menu and its flyout once neither has focus. Runs a moment after a
/// focus change, so focus moving from the menu to its flyout (a click in it) is not a close.
fn schedule_focus_check(menu: WindowHandle<TrayMenu>, cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_millis(30)).await;
        let _ = menu.update(cx, |this, window, cx| {
            let fly_active = this
                .fly
                .as_ref()
                .and_then(|(_, f)| f.update(cx, |_, w, _| w.is_window_active()).ok())
                .unwrap_or(false);
            if window.is_window_active() {
                this.had_focus = true;
            } else if this.had_focus && !fly_active {
                this.close_all(window, cx);
            }
        });
    })
    .detach();
}

impl TrayMenu {
    fn close_fly(&mut self, cx: &mut App) {
        if let Some((_, f)) = self.fly.take() {
            let _ = f.update(cx, |_, w, _| w.remove_window());
        }
    }

    pub fn close_all(&mut self, window: &mut Window, cx: &mut App) {
        self.close_fly(cx);
        window.remove_window();
    }

    /// Opens `sub`'s flyout beside the row whose top is `row_y` inside the menu.
    fn open_fly(&mut self, sub: Sub, row_y: f32, menu: WindowHandle<TrayMenu>, cx: &mut App) {
        if self.fly.as_ref().is_some_and(|(s, _)| *s == sub) {
            return;
        }
        self.close_fly(cx);
        let rows = self.shared.snap.entries(sub).len().max(1);
        let h = 2. * PAD + rows as f32 * ROW_H;
        let (ox, oy) = (f32::from(self.origin.x), f32::from(self.origin.y));
        let left = f32::from(self.area.origin.x);
        let top = f32::from(self.area.origin.y);
        let bottom = top + f32::from(self.area.size.height);
        // Left of the menu (the tray sits at the right), unless there is no room there.
        let x = if ox - GAP - FLY_W >= left { ox - GAP - FLY_W } else { ox + MENU_W + GAP };
        let y = (oy + row_y - PAD).min(bottom - h).max(top);
        let options = popup_options(point(px(x), px(y)), size(px(FLY_W), px(h)), false, cx);
        let shared = self.shared.clone();
        let opened = cx.open_window(options, |window, cx| {
            cx.new(|cx| Flyout {
                shared,
                sub,
                menu,
                _activation: cx.observe_window_activation(window, move |_, window, cx| {
                    // A flyout whose menu is gone closes itself.
                    if menu.update(cx, |_, _, _| ()).is_err() {
                        window.remove_window();
                    } else {
                        schedule_focus_check(menu, cx);
                    }
                }),
            })
        });
        match opened {
            Ok(f) => self.fly = Some((sub, f)),
            Err(e) => eprintln!("[error] tray submenu: {:#}", e),
        }
    }
}

impl Render for TrayMenu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let s = &self.shared.snap;
        let me: WindowHandle<TrayMenu> = window.window_handle().downcast().expect("menu window");
        let open_sub = self.fly.as_ref().map(|(sub, _)| *sub);

        let hover = |sub: Option<Sub>, row_y: f32| {
            cx.listener(move |_: &mut TrayMenu, hovered: &bool, _, cx| {
                if !*hovered {
                    return;
                }
                // Opening another window from inside this one's update waits for the next effect cycle.
                let entity = cx.entity();
                cx.defer(move |cx| {
                    entity.update(cx, |this, cx| {
                        match sub {
                            Some(sub) => this.open_fly(sub, row_y, me, cx),
                            None => this.close_fly(cx),
                        }
                        cx.notify();
                    });
                });
            })
        };
        let sub_row = |id: &'static str, label: SharedString, sub: Sub, row_y: f32| {
            row(id, p)
                .pl(px(30.))
                .when(open_sub == Some(sub), |d| d.bg(c(p.hover)))
                .child(div().flex_1().child(label))
                .child(div().text_color(c(p.sub)).child("›"))
                .on_hover(hover(Some(sub), row_y))
        };
        // A row's top inside the menu, from the rows and separators above it.
        let y = |rows: f32, seps: f32| PAD + rows * ROW_H + seps * SEP_H;

        panel(p)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    this.close_all(window, cx);
                }
            }))
            .child(
                row("open", p)
                    .pl(px(30.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Open RoomMic")
                    .on_hover(hover(None, 0.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let _ = this.events.try_send(TrayEvent::Open);
                        this.close_all(window, cx);
                    })),
            )
            .child(separator(p))
            .child(sub_row("mic", "Microphone".into(), Sub::Mic, y(1., 1.)))
            .child(sub_row("speaker", "Speaker (loopback)".into(), Sub::Speaker, y(2., 1.)))
            .child(sub_row("output", "Output".into(), Sub::Output, y(3., 1.)))
            .child(separator(p))
            .child({
                // Who you are paired with and whether their RoomMic is linked; opens the window at the Partner card.
                let (name, status) = match &s.partner {
                    crate::partner::PartnerState::Paired { name, online } => {
                        (name.as_str(), Some(if *online { (p.accent, "linked") } else { (0xD99A1E, "offline") }))
                    }
                    _ => ("none", None),
                };
                row("partner", p)
                    .pl(px(30.))
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(format!("Partner: {name}")))
                    .when_some(status, |r, (dot, text)| {
                        r.child(div().size(px(8.)).flex_none().rounded(px(4.)).bg(c(dot)))
                            .child(div().text_size(px(12.)).text_color(c(p.sub)).child(text))
                    })
                    .on_hover(hover(None, 0.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        ui::SHOW_PARTNER.store(true, std::sync::atomic::Ordering::Relaxed);
                        let _ = this.events.try_send(TrayEvent::Open);
                        this.close_all(window, cx);
                    }))
            })
            .child(separator(p))
            .child(
                row("aec", p)
                    .child(check_col(s.aec, p))
                    .child("Echo cancellation")
                    .on_hover(hover(None, 0.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let on = !this.shared.snap.aec;
                        controls::set_aec(&this.shared.cmd_tx, on);
                        this.shared.state.lock().unwrap().aec_enabled = on;
                        this.close_all(window, cx);
                    })),
            )
            .child({
                let level = controls::selected_label(&s.noises, s.noise.as_deref());
                sub_row("noise", format!("Noise suppression: {level}").into(), Sub::Noise, y(6., 3.))
            })
            .child(
                row("auto_volume", p)
                    .child(check_col(s.auto_volume, p))
                    .child("Auto volume")
                    .on_hover(hover(None, 0.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        controls::set_auto_volume(&this.shared.cmd_tx, &this.shared.state, !this.shared.snap.auto_volume);
                        this.close_all(window, cx);
                    })),
            )
            .child(separator(p))
            .child(
                row("autostart", p)
                    .child(check_col(s.autostart, p))
                    .child("Start with Windows")
                    .on_hover(hover(None, 0.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        controls::toggle_autostart();
                        this.close_all(window, cx);
                    })),
            )
            .child(separator(p))
            .when_some(s.update.clone(), |m, tag| {
                m.child(
                    row("update", p)
                        .pl(px(30.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(p.accent))
                        .child(format!("Update to {tag}"))
                        .on_hover(hover(None, 0.))
                        .on_click(cx.listener(|this, _, window, cx| {
                            controls::install_update();
                            this.close_all(window, cx);
                        })),
                )
            })
            .child(sub_row("help", "Help".into(), Sub::Help, y(9. + s.update.is_some() as u8 as f32, 5.)))
            .child(
                row("exit", p)
                    .pl(px(30.))
                    .child("Exit")
                    .on_hover(hover(None, 0.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let _ = this.shared.cmd_tx.send(EngineCommand::Shutdown);
                        cx.quit();
                    })),
            )
    }
}

impl Flyout {
    fn pick(&mut self, ix: usize, cx: &mut App) {
        let s = &self.shared.snap;
        let tx = &self.shared.cmd_tx;
        let choose = |items: &[Choice], current: &Option<String>, select: fn(&Sender<EngineCommand>, String)| {
            if let Some(ch) = items.get(ix) {
                // Re-picking the current device would restart its pipeline and reset the AEC.
                if current.as_deref() != Some(ch.id.as_str()) {
                    select(tx, ch.id.clone());
                }
            }
        };
        match self.sub {
            Sub::Mic => choose(&s.mics, &s.mic, controls::select_mic),
            Sub::Speaker => choose(&s.speakers, &s.speaker, controls::select_speaker),
            Sub::Output => choose(&s.outputs, &s.output, controls::select_output),
            Sub::Noise => choose(&s.noises, &s.noise, controls::select_noise),
            Sub::Help => cx.open_url(GITHUB_URL),
        }
    }
}

impl Render for Flyout {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let entries = self.shared.snap.entries(self.sub);
        panel(p)
            .when(entries.is_empty(), |d| {
                d.child(div().flex().items_center().h(px(ROW_H)).px(px(8.)).text_color(c(p.muted)).child("No devices found"))
            })
            .children(entries.into_iter().enumerate().map(|(ix, (name, on))| {
                row(("fly", ix), p)
                    .px(px(8.))
                    .rounded(px(6.))
                    .gap(px(8.))
                    .when(on, |d| d.bg(c(p.hover)))
                    .child(
                        div()
                            .w(px(14.))
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(p.accent))
                            .when(on, |d| d.child("✓")),
                    )
                    .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(name))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick(ix, cx);
                        // Closing removes this very window, so it waits for the next effect cycle.
                        let menu = this.menu;
                        cx.defer(move |cx| {
                            let _ = menu.update(cx, |menu, window, cx| menu.close_all(window, cx));
                        });
                    }))
            }))
    }
}

/// Opens the menu up and to the left of `cursor` (logical pixels of the monitor under it).
pub fn open(
    cx: &mut App,
    cursor: Point<Pixels>,
    state: Arc<Mutex<TrayState>>,
    cmd_tx: Sender<EngineCommand>,
    events: async_channel::Sender<TrayEvent>,
) -> Option<WindowHandle<TrayMenu>> {
    controls::refresh_devices(&state);
    let snap = Snapshot::read(&state);
    let display = cx
        .displays()
        .into_iter()
        .find(|d| d.bounds().contains(&cursor))
        .or_else(|| cx.primary_display())?;
    let area = display.visible_bounds();
    let (left, top) = (f32::from(area.origin.x), f32::from(area.origin.y));
    let (right, bottom) = (left + f32::from(area.size.width), top + f32::from(area.size.height));
    let x = (f32::from(cursor.x) - MENU_W).min(right - MENU_W).max(left);
    let menu_h = MENU_H + if snap.update.is_some() { ROW_H } else { 0. };
    let y = (f32::from(cursor.y) - menu_h).min(bottom - menu_h).max(top);
    let origin = point(px(x), px(y));

    let shared = Arc::new(Shared { state, cmd_tx, snap });
    let options = popup_options(origin, size(px(MENU_W), px(menu_h)), true, cx);
    let opened = cx.open_window(options, |window, cx| {
        ui::apply_theme(window, cx);
        cx.new(|cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            let me: WindowHandle<TrayMenu> = window.window_handle().downcast().expect("menu window");
            TrayMenu {
                shared,
                events,
                origin,
                area,
                fly: None,
                had_focus: false,
                focus,
                _activation: cx.observe_window_activation(window, move |_, _, cx| schedule_focus_check(me, cx)),
            }
        })
    });
    match opened {
        Ok(handle) => {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
            Some(handle)
        }
        Err(e) => {
            eprintln!("[error] tray menu: {:#}", e);
            None
        }
    }
}
