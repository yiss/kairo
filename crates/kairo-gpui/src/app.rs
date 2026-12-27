//! The root GPUI view: PS Remote Play (iPad) style console picker, PIN keypad,
//! stream view, touch-controller overlay and settings sheets.
//!
//! Design language extracted from the iPad PS Remote Play app: an almost-black
//! canvas, centered minimal flows, white pill primary buttons, iOS-blue text
//! links, dark rounded modal cards and translucent controls over the stream.
//! Tokens live in [`tokens`]; icons are bundled SVGs served through
//! [`crate::Assets`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, unbounded};
#[cfg(target_os = "macos")]
use gpui::surface;
use gpui::{
    App, Context, Div, ElementId, FocusHandle, Focusable, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, Render, RenderImage, SharedString,
    Stateful, Task, Transformation, Window, div, img, prelude::*, px, radians, relative, rgb, rgba,
    svg,
};
use kairo_client::{ConnectConfig, Credentials};
use kairo_core::{Button, ControllerState, Target, VideoProfile};
use kairo_media::{FrameGenMode, OutputMode, OutputResolution};
use kairo_protocol::discovery::{self, DiscoveryHost, HostState};

use crate::gamepad::{GamepadMonitor, merge as merge_controller};
use crate::{LaunchOptions, PumpCmd, SharedStreamState, Stats, spawn_pump};

/// Design tokens extracted from the PS Remote Play iPad screenshots.
mod tokens {
    // Surfaces
    /// App canvas: near-black with a hint of blue (sampled from the iPad
    /// home/searching screens).
    pub const BG: u32 = 0x0B0B0D;
    /// Pure black for stream letterbox and the bottom toolbar.
    pub const BG_PURE: u32 = 0x000000;
    /// Modal cards, settings sheets ("Using Your Controller" card).
    pub const SURFACE: u32 = 0x1C1C1E;
    /// Circular console buttons and secondary controls.
    pub const SURFACE_2: u32 = 0x2C2C2E;
    /// Pressed states, chips, segmented-control tracks.
    pub const SURFACE_3: u32 = 0x3A3A3C;
    pub const HAIRLINE: u32 = 0xFFFFFF14;
    // Text
    pub const TEXT: u32 = 0xFFFFFF;
    /// ~60 % white: centered instructions and body copy.
    pub const TEXT_SECONDARY: u32 = 0x98989F;
    /// ~35 % white: captions and disabled labels.
    pub const TEXT_TERTIARY: u32 = 0x636366;
    /// Top-bar glyph tint.
    pub const ICON: u32 = 0x8E8E93;
    // Accent (iOS dark-mode system blue)
    pub const ACCENT: u32 = 0x0A84FF;
    pub const ACCENT_HOVER: u32 = 0x409CFF;
    pub const ACCENT_SOFT: u32 = 0x0A84FF26;
    // White pill primary button
    pub const PILL_BG: u32 = 0xFFFFFF;
    pub const PILL_BG_HOVER: u32 = 0xF2F2F7;
    pub const PILL_TEXT: u32 = 0x000000;
    // Status
    pub const SUCCESS: u32 = 0x30D158;
    pub const WARNING: u32 = 0xFFD60A;
    pub const DANGER: u32 = 0xFF453A;
    pub const DANGER_SOFT: u32 = 0x3A1D1B;
    // Glass HUD / overlay
    pub const GLASS_MUTED: u32 = 0x98989F;
}

use tokens::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewState {
    Home,
    Connecting,
    Streaming,
}

/// Screens of the iPad-style home flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HomeScreen {
    /// "Select the last console you connected to, or find other connections."
    LastConsole,
    /// "Which do you want to connect to?" (PS5 / PS4 circles)
    ChooseConsole,
    /// "Searching for connections nearby..." animation + discovered consoles.
    Searching,
    /// PSN remote play: login / PSN console list.
    Psn,
}

// ---------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------

fn icon(path: &'static str, size: u32, color: u32) -> impl IntoElement {
    svg()
        .path(path)
        .size(px(size as f32))
        .text_color(rgb(color))
}

fn icon_button(
    id: impl Into<ElementId>,
    path: &'static str,
    size: u32,
    color: u32,
) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(34.))
        .rounded(px(17.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.bg(rgba(0xFFFFFF14)))
        .child(icon(path, size, color))
}

/// Render one of the bundled Zacksly PS5 outline assets with a soft layered
/// glow behind the crisp line art (white at rest, iOS blue when pressed).
fn overlay_art_rot(
    path: &'static str,
    glow_path: &'static str,
    size: f32,
    active: bool,
    rotation: Option<f32>,
) -> Div {
    let (c1, c2, c3, main) = if active {
        (0x66B8FF08, 0x66B8FF12, 0x66B8FF22, 0x9AD2FF99)
    } else {
        (0xFFFFFF05, 0xFFFFFF0A, 0xFFFFFF14, 0xFFFFFF4D)
    };
    let g1 = size * 0.026;
    let g2 = size * 0.015;
    let g3 = size * 0.007;
    let layer = |p: &'static str, left: f32, top: f32, s: f32, color: u32| -> gpui::Svg {
        let svg = svg()
            .path(p)
            .absolute()
            .left(px(left))
            .top(px(top))
            .size(px(s))
            .text_color(rgba(color));
        match rotation {
            Some(angle) => svg.with_transformation(Transformation::rotate(radians(angle))),
            None => svg,
        }
    };
    div()
        .relative()
        .size(px(size))
        .child(layer(glow_path, -g1, -g1, size + g1 * 2.0, c1))
        .child(layer(glow_path, -g2, -g2, size + g2 * 2.0, c2))
        .child(layer(glow_path, -g3, -g3, size + g3 * 2.0, c3))
        .child(layer(path, 0., 0., size, main))
}

fn overlay_art(path: &'static str, glow_path: &'static str, size: f32, active: bool) -> Div {
    overlay_art_rot(path, glow_path, size, active, None)
}

/// Shoulder control using the actual Zacksly asset (shape + label) rotated as
/// a whole so the text follows the same direction.
fn shoulder_art(
    left: f32,
    top: f32,
    size: f32,
    path: &'static str,
    glow_path: &'static str,
    active: bool,
    angle_deg: f32,
) -> Div {
    div()
        .absolute()
        .left(px(left))
        .top(px(top))
        .child(overlay_art_rot(
            path,
            glow_path,
            size,
            active,
            Some(angle_deg.to_radians()),
        ))
}

fn dot(color: u32) -> Div {
    div()
        .size(px(8.))
        .rounded_full()
        .bg(rgb(color))
        .flex_shrink_0()
}

/// White pill primary button (the main CTA style of the iPad app).
fn white_pill(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .w(px(300.))
        .h(px(44.))
        .rounded(px(22.))
        .bg(rgb(PILL_BG))
        .text_color(rgb(PILL_TEXT))
        .text_size(px(16.))
        .font_weight(FontWeight::BOLD)
        .cursor_pointer()
        .hover(|s| s.bg(rgb(PILL_BG_HOVER)))
        .child(label.into())
}

/// Blue text link ("Other Connections", "Cancel", ...).
fn blue_link(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded(px(8.))
        .text_size(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(ACCENT))
        .cursor_pointer()
        .hover(|s| s.text_color(rgb(ACCENT_HOVER)))
        .child(label.into())
}

fn pill(text: impl Into<SharedString>, bg: u32, fg: u32) -> Div {
    div()
        .px_2()
        .py_1()
        .rounded(px(8.))
        .bg(rgb(bg))
        .text_size(px(10.))
        .text_color(rgb(fg))
        .font_weight(FontWeight::MEDIUM)
        .child(text.into())
}

fn keycap(label: impl Into<SharedString>) -> Div {
    div()
        .px_2()
        .py_1()
        .rounded(px(6.))
        .bg(rgb(SURFACE_3))
        .text_size(px(10.))
        .text_color(rgb(TEXT))
        .font_weight(FontWeight::MEDIUM)
        .child(label.into())
}

/// Small translucent metric chip used in the stream HUD.
fn hud_chip(icon_path: &'static str, value: String, accent: bool) -> Div {
    let icon_color = if accent { ACCENT_HOVER } else { GLASS_MUTED };
    let value_color = if accent { 0x7CC4FF } else { TEXT };
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_1()
        .child(icon(icon_path, 12, icon_color))
        .child(
            div()
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(value_color))
                .child(value),
        )
}

fn hud_sep() -> Div {
    div()
        .w(px(1.))
        .h(px(14.))
        .bg(rgba(0xFFFFFF1F))
        .flex_shrink_0()
}

/// iOS-style switch: a pill track with a wide white pill knob, blue when on.
fn toggle_switch(on: bool) -> Div {
    // Compact version of the reference switch: pill track with a wide white
    // pill knob that nearly fills the track height.
    div()
        .w(px(42.))
        .h(px(20.))
        .rounded(px(10.))
        .bg(if on { rgb(ACCENT) } else { rgb(0x636366) })
        .flex()
        .items_center()
        .flex_shrink_0()
        .child(
            div()
                .w(px(24.))
                .h(px(16.))
                .rounded(px(8.))
                .bg(rgb(WHITE_SAFE))
                .border_1()
                .border_color(rgba(0x00000014))
                .ml(px(if on { 16. } else { 2. })),
        )
}

const WHITE_SAFE: u32 = 0xFFFFFF;

fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("open", &[])];
    #[cfg(target_os = "windows")]
    let candidates: &[(&str, &[&str])] = &[("cmd", &["/C", "start", ""])];
    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates: &[(&str, &[&str])] = &[("xdg-open", &[])];
    for (cmd, prefix) in candidates {
        let mut c = std::process::Command::new(cmd);
        c.args(*prefix).arg(url);
        if c.spawn().is_ok() {
            return;
        }
    }
}

fn target_label(target: Target) -> &'static str {
    match target {
        Target::Ps4Unknown => "PS4",
        Target::Ps4_8 => "PS4 · RP 8.0",
        Target::Ps4_9 => "PS4 · RP 9.0",
        Target::Ps4_10 => "PS4 · RP 10.0",
        Target::Ps5Unknown => "PS5",
        Target::Ps5_1 => "PS5 · RP 1.0",
    }
}

fn console_label(target: Target) -> &'static str {
    if target.is_ps5() { "PS5" } else { "PS4" }
}

/// Display name shown on the last-console pill, e.g. "PS4-Living Room".
fn last_console_label(creds: &Credentials) -> String {
    let nickname = creds.nickname.clone().unwrap_or_else(|| "Console".into());
    format!("{}-{}", console_label(creds.target), nickname)
}

type ViewAction = fn(&mut PsrpApp, &mut Context<PsrpApp>);

/// Root view of the desktop app.
pub struct PsrpApp {
    focus_handle: FocusHandle,
    options: LaunchOptions,
    credentials: Option<Credentials>,
    shared: Arc<Mutex<SharedStreamState>>,
    pump_cmd: Option<crossbeam_channel::Sender<PumpCmd>>,
    state: ViewState,
    screen: HomeScreen,
    hosts: Vec<DiscoveryHost>,
    discovering: bool,
    discover_rx: Option<Receiver<DiscoveryHost>>,
    /// Filter used by the current search (`Some(true)` = PS5, `Some(false)` = PS4).
    discover_filter: Option<bool>,
    manual_host: String,
    status: String,
    /// Last connection failure / disconnect reason shown on the last-console screen.
    notice: Option<String>,
    stats: Stats,
    audio_backend: String,
    audio_samples: u64,
    audio_peak: i16,
    rumble: (u8, u8),
    haptic_rumble: (u8, u8),
    session_id: String,
    frame_size: (u32, u32),
    // Overlays
    show_pin: bool,
    pin_buffer: String,
    pin_incorrect: bool,
    show_controller_help: bool,
    show_settings: bool,
    show_stream_settings: bool,
    show_hud: bool,
    show_overlay: bool,
    mic_muted: bool,
    /// Animation counter driving the searching dots.
    anim: u64,
    /// Selected console generation on the "Which do you want to connect to?" screen.
    choose_ps5: bool,
    /// Show the keyboard-selection ring on the console picker (hidden for mouse use).
    choose_kbd_nav: bool,
    // PSN remote play
    psn_path: PathBuf,
    psn_creds: Option<kairo_client::psn::PsnCredentials>,
    psn_devices: Vec<kairo_client::psn::PsnDevice>,
    psn_status: String,
    psn_error: Option<String>,
    show_psn_login: bool,
    psn_login_url: String,
    psn_redirect_input: String,
    psn_selected: Option<(String, kairo_client::psn::PsnConsoleType)>,
    /// On-screen controller overlay state (mouse/touch input).
    overlay_buttons: u32,
    overlay_left: (i16, i16),
    overlay_right: (i16, i16),
    /// Active stick drag: (stick 0=left / 1=right, start window x, start window y).
    overlay_drag: Option<(u8, f32, f32)>,
    // Video
    last_frame_seq: u64,
    render_image: Option<Arc<RenderImage>>,
    /// Latest GPU-produced NV12 frame presented through GPUI's surface element.
    #[cfg(target_os = "macos")]
    gpu_frame: Option<Arc<kairo_media::MetalFrame>>,
    /// Presentation mode (Native / 1440p / 4K 120 Hz + resampling filter).
    output_mode: OutputMode,
    // Input
    held_keys: HashMap<String, Instant>,
    keyboard_controller: ControllerState,
    gamepad: GamepadMonitor,
    controller: ControllerState,
    last_sent_controller: ControllerState,
    _task: Option<Task<()>>,
    /// Kept alive in demo mode so the mock console keeps running.
    _mock_console: Option<kairo_mock::MockConsole>,
}

impl Focusable for PsrpApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl PsrpApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, mut options: LaunchOptions) -> Self {
        let config_path: PathBuf = options
            .config
            .clone()
            .unwrap_or_else(|| PathBuf::from("kairo.json"));
        let mut credentials = std::fs::read_to_string(&config_path)
            .ok()
            .and_then(|text| serde_json::from_str::<Credentials>(&text).ok());
        let mut mock_console = None;
        if options.demo {
            // Demo mode: run the in-process mock console and offer it as the
            // last console on the home screen (use --auto-connect to skip).
            let mock_cfg = kairo_mock::MockConfig {
                frames: 0,
                width: 1280,
                height: 720,
                ..Default::default()
            };
            match kairo_mock::MockConsole::start(mock_cfg.clone()) {
                Ok(mock) => {
                    credentials = Some(Credentials {
                        target: mock_cfg.target,
                        host: "127.0.0.1".into(),
                        rp_regist_key: mock_cfg.regist_key,
                        rp_key: mock_cfg.morning,
                        server_mac: None,
                        nickname: Some("Living Room".into()),
                    });
                    options.host = Some("127.0.0.1".into());
                    options.pin = Some(mock_cfg.pin.clone());
                    mock_console = Some(mock);
                }
                Err(e) => {
                    eprintln!("demo mode: could not start mock console: {e}");
                }
            }
        }
        let manual_host = options.host.clone().unwrap_or_default();
        let status = if credentials.is_some() {
            "Ready".to_string()
        } else {
            format!(
                "No credentials loaded ({}). Register first: kairo register <host> --pin <pin> --account-id <base64> --save kairo.json",
                config_path.display()
            )
        };

        let psn_path = options
            .psn_config
            .clone()
            .unwrap_or_else(|| PathBuf::from("psn.json"));
        let psn_creds: Option<kairo_client::psn::PsnCredentials> =
            std::fs::read_to_string(&psn_path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok());

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let shared = Arc::new(Mutex::new(SharedStreamState::default()));
        let mut this = Self {
            focus_handle,
            options,
            credentials,
            shared,
            pump_cmd: None,
            state: ViewState::Home,
            screen: HomeScreen::LastConsole,
            hosts: Vec::new(),
            discovering: false,
            discover_rx: None,
            discover_filter: None,
            manual_host,
            status,
            notice: None,
            stats: Stats::default(),
            audio_backend: String::new(),
            audio_samples: 0,
            audio_peak: 0,
            rumble: (0, 0),
            haptic_rumble: (0, 0),
            session_id: String::new(),
            frame_size: (0, 0),
            show_pin: false,
            pin_buffer: String::new(),
            pin_incorrect: false,
            show_controller_help: false,
            show_settings: false,
            show_stream_settings: false,
            show_hud: true,
            show_overlay: true,
            mic_muted: true,
            anim: 0,
            choose_ps5: true,
            choose_kbd_nav: false,
            psn_path,
            psn_creds,
            psn_devices: Vec::new(),
            psn_status: String::new(),
            psn_error: None,
            show_psn_login: false,
            psn_login_url: String::new(),
            psn_redirect_input: String::new(),
            psn_selected: None,
            overlay_buttons: 0,
            overlay_left: (0, 0),
            overlay_right: (0, 0),
            overlay_drag: None,
            last_frame_seq: 0,
            render_image: None,
            #[cfg(target_os = "macos")]
            gpu_frame: None,
            output_mode: OutputMode::native(),
            held_keys: HashMap::new(),
            keyboard_controller: ControllerState::idle(),
            gamepad: GamepadMonitor::start(),
            controller: ControllerState::idle(),
            last_sent_controller: ControllerState::idle(),
            _task: None,
            _mock_console: mock_console,
        };

        // 125 Hz UI tick: enough headroom for 120 Hz presentation pacing.
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                    break;
                }
            }
        });
        this._task = Some(task);

        if this.options.auto_connect {
            this.connect(cx);
        }
        this
    }

    // -----------------------------------------------------------------
    // Actions
    // -----------------------------------------------------------------

    fn start_discovery(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = unbounded::<DiscoveryHost>();
        let filter = self.discover_filter;
        let variants: Vec<bool> = match filter {
            Some(v) => vec![v],
            None => vec![false, true],
        };
        for ps5 in variants {
            let tx = tx.clone();
            let _ = std::thread::Builder::new()
                .name(
                    if ps5 {
                        "kairo-disc-ps5"
                    } else {
                        "kairo-disc-ps4"
                    }
                    .into(),
                )
                .spawn(move || {
                    let _ = discovery::discover_with(Duration::from_secs(3), ps5, |host| {
                        let _ = tx.send(host);
                    });
                });
        }
        if self.options.demo {
            // The mock console cannot bind UDP 987 without privileges, so in
            // demo mode inject a synthetic discovery result after a short
            // delay to make the search flow demonstrable end to end.
            let tx = tx.clone();
            let ps5 = filter.unwrap_or(false);
            let _ = std::thread::Builder::new()
                .name("kairo-demo-disc".into())
                .spawn(move || {
                    std::thread::sleep(Duration::from_millis(900));
                    let host = DiscoveryHost {
                        addr: Some("127.0.0.1:9295".parse().unwrap()),
                        state: Some(HostState::Ready),
                        system_version: Some("08000001".into()),
                        device_discovery_protocol_version: Some(
                            if ps5 { "00030010" } else { "00020020" }.into(),
                        ),
                        host_request_port: 9295,
                        host_name: Some("Living Room".into()),
                        host_type: Some(if ps5 { "PS5" } else { "PS4" }.into()),
                        host_id: Some("0011223344556677".into()),
                        running_app_titleid: None,
                        running_app_name: None,
                    };
                    let _ = tx.send(host);
                });
        }
        drop(tx);
        self.discover_rx = Some(rx);
        self.discovering = true;
        self.hosts.clear();
        self.status = "Searching the local network for consoles ...".into();
        cx.notify();
    }

    fn open_choose_console(&mut self, cx: &mut Context<Self>) {
        self.discovering = false;
        self.discover_rx = None;
        self.hosts.clear();
        self.screen = HomeScreen::ChooseConsole;
        cx.notify();
    }

    fn start_search(&mut self, ps5: bool, cx: &mut Context<Self>) {
        self.discover_filter = Some(ps5);
        self.screen = HomeScreen::Searching;
        self.start_discovery(cx);
    }

    fn cancel_search(&mut self, cx: &mut Context<Self>) {
        self.discover_rx = None;
        self.discovering = false;
        self.hosts.clear();
        self.screen = HomeScreen::ChooseConsole;
        cx.notify();
    }

    fn back_to_last(&mut self, cx: &mut Context<Self>) {
        self.discover_rx = None;
        self.discovering = false;
        self.hosts.clear();
        self.screen = HomeScreen::LastConsole;
        cx.notify();
    }

    fn open_psn_screen(&mut self, cx: &mut Context<Self>) {
        self.screen = HomeScreen::Psn;
        self.psn_error = None;
        if self.psn_creds.is_some() {
            self.refresh_psn_devices(cx);
        }
        cx.notify();
    }

    fn open_psn_login(&mut self, cx: &mut Context<Self>) {
        let duid = self
            .psn_creds
            .as_ref()
            .map(|c| c.duid.clone())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| kairo_client::psn::generate_client_duid().unwrap_or_default());
        self.psn_login_url = kairo_client::psn::psn_login_url(&duid);
        self.psn_redirect_input.clear();
        self.psn_error = None;
        self.show_psn_login = true;
        cx.notify();
    }

    fn refresh_psn_devices(&mut self, cx: &mut Context<Self>) {
        self.psn_error = None;
        let Some(creds) = self.psn_creds.clone() else {
            return;
        };
        self.psn_status = "Looking for PSN consoles...".into();
        let mut client = kairo_client::psn::PsnClient::new(creds);
        client.refresh_if_needed();
        let mut devices = Vec::new();
        match client.list_devices(kairo_client::psn::PsnConsoleType::Ps5) {
            Ok(d) => devices.extend(d),
            Err(e) => self.psn_error = Some(format!("PSN device list failed: {e}")),
        }
        if devices.is_empty() {
            if let Ok(d) = client.list_devices(kairo_client::psn::PsnConsoleType::Ps4) {
                devices.extend(d);
            }
        }
        if let Ok(text) = serde_json::to_string_pretty(&client.creds) {
            let _ = std::fs::write(&self.psn_path, text);
        }
        self.psn_creds = Some(client.creds.clone());
        self.psn_devices = devices;
        self.psn_status = if self.psn_devices.is_empty() {
            "No PSN consoles found for this account.".into()
        } else {
            format!("Found {} PSN console(s).", self.psn_devices.len())
        };
        cx.notify();
    }

    fn submit_psn_login(&mut self, cx: &mut Context<Self>) {
        let redirect = self.psn_redirect_input.trim().to_string();
        if redirect.is_empty() {
            self.psn_error = Some("Paste the redirect URL from your browser first.".into());
            cx.notify();
            return;
        }
        let duid = self
            .psn_creds
            .as_ref()
            .map(|c| c.duid.clone())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| kairo_client::psn::generate_client_duid().unwrap_or_default());
        match kairo_client::psn::login_with_redirect(&redirect, &duid) {
            Ok(creds) => {
                if let Ok(text) = serde_json::to_string_pretty(&creds) {
                    if let Err(e) = std::fs::write(&self.psn_path, text) {
                        self.psn_error =
                            Some(format!("cannot save {}: {e}", self.psn_path.display()));
                        cx.notify();
                        return;
                    }
                }
                self.psn_creds = Some(creds);
                self.show_psn_login = false;
                self.psn_redirect_input.clear();
                self.psn_error = None;
                self.refresh_psn_devices(cx);
            }
            Err(e) => {
                self.psn_error = Some(format!("PSN login failed: {e}"));
                cx.notify();
            }
        }
    }

    fn connect_psn_device(
        &mut self,
        duid: String,
        console_type: kairo_client::psn::PsnConsoleType,
        cx: &mut Context<Self>,
    ) {
        self.psn_selected = Some((duid, console_type));
        self.connect(cx);
    }

    fn paste_psn_redirect(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.psn_redirect_input = text.trim().to_string();
            self.psn_error = None;
            cx.notify();
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let psn_mode = self.options.psn_config.is_some();
        let creds = match self.credentials.clone() {
            Some(c) => c,
            None if psn_mode => Credentials {
                target: Target::Ps5_1,
                host: String::new(),
                rp_regist_key: [0u8; 16],
                rp_key: [0u8; 16],
                server_mac: None,
                nickname: None,
            },
            None => {
                self.notice = Some(
                    "No credentials loaded. Run `kairo register ... --save kairo.json` first."
                        .into(),
                );
                self.show_settings = true;
                cx.notify();
                return;
            }
        };
        let host = if self.manual_host.trim().is_empty() {
            creds.host.clone()
        } else {
            self.manual_host.trim().to_string()
        };
        if host.is_empty() && !psn_mode {
            self.notice = Some("No console address: discover a console or pass --host.".into());
            cx.notify();
            return;
        }
        let mut cfg = ConnectConfig::from_credentials(&creds);
        cfg.host = host.clone();
        if let (Some((duid, console_type)), Some(psn_creds)) =
            (self.psn_selected.clone(), self.psn_creds.clone())
        {
            cfg.psn = Some(kairo_client::PsnConnectConfig {
                credentials: psn_creds,
                console_duid: duid,
                console_type,
            });
        } else if let Some(psn_path) = &self.options.psn_config {
            let result = (|| -> std::result::Result<(), String> {
                let text = std::fs::read_to_string(psn_path)
                    .map_err(|e| format!("cannot read {}: {e}", psn_path.display()))?;
                let psn_creds: kairo_client::psn::PsnCredentials =
                    serde_json::from_str(&text).map_err(|e| format!("invalid psn.json: {e}"))?;
                let console_type = if creds.target.is_ps5() {
                    kairo_client::psn::PsnConsoleType::Ps5
                } else {
                    kairo_client::psn::PsnConsoleType::Ps4
                };
                let console_duid = match &self.options.psn_duid {
                    Some(d) => d.trim().to_ascii_lowercase(),
                    None => {
                        let mut client = kairo_client::psn::PsnClient::new(psn_creds.clone());
                        client.refresh_if_needed();
                        let devices = client
                            .list_devices(console_type)
                            .map_err(|e| format!("PSN device list failed: {e}"))?;
                        devices
                            .iter()
                            .find(|d| d.remote_play_enabled)
                            .or_else(|| devices.first())
                            .map(|d| d.duid.clone())
                            .ok_or_else(|| "no PSN console found for this account".to_string())?
                    }
                };
                cfg.psn = Some(kairo_client::PsnConnectConfig {
                    credentials: psn_creds,
                    console_duid,
                    console_type,
                });
                Ok(())
            })();
            if let Err(e) = result {
                self.notice = Some(e.clone());
                self.status = e;
                cx.notify();
                return;
            }
        }
        // The headline target of this project: 1080p60 H.264 at 15 Mbit/s.
        cfg.video_profile = VideoProfile::default();
        cfg.enable_dualsense = creds.target.is_ps5();
        // CTRL 0x0d (KEYBOARD_ENABLE) makes a real PS5 treat the session as an
        // early switch-to-stream request and crash Remote Play (0x80108b15).
        // Keyboard/gamepad mapping below uses feedback packets instead.
        cfg.enable_keyboard = false;
        cfg.enable_idr_on_fec_failure = true;

        {
            let mut shared = self.shared.lock().unwrap();
            *shared = SharedStreamState::default();
            shared.output = self.output_mode;
        }
        self.pump_cmd = Some(spawn_pump(cfg, self.shared.clone()));
        self.state = ViewState::Connecting;
        self.screen = HomeScreen::LastConsole;
        self.notice = None;
        self.status = format!("Connecting to {host} ...");
        self.show_pin = false;
        self.show_settings = false;
        self.show_stream_settings = false;
        self.show_controller_help = false;
        self.pin_buffer.clear();
        self.pin_incorrect = false;
        self.render_image = None;
        #[cfg(target_os = "macos")]
        {
            self.gpu_frame = None;
        }
        self.last_frame_seq = 0;
        self.frame_size = (0, 0);
        self.stats = Stats::default();
        self.held_keys.clear();
        self.keyboard_controller = ControllerState::idle();
        self.controller = ControllerState::idle();
        self.last_sent_controller = ControllerState::idle();
        self.overlay_buttons = 0;
        self.overlay_left = (0, 0);
        self.overlay_right = (0, 0);
        self.overlay_drag = None;
        cx.notify();
    }

    fn disconnect(&mut self) {
        if let Some(cmd) = &self.pump_cmd {
            let _ = cmd.send(PumpCmd::Stop);
        }
        self.status = "Disconnecting ...".into();
    }

    fn set_output_resolution(&mut self, resolution: OutputResolution, cx: &mut Context<Self>) {
        self.output_mode.resolution = resolution;
        // The 4K 120 Hz preset enables motion-compensated frame generation by
        // default; the user can still cycle it off in Stream Settings.
        if resolution == OutputResolution::Uhd4k && self.output_mode.framegen == FrameGenMode::Off {
            self.output_mode.framegen = FrameGenMode::Motion;
        }
        self.shared.lock().unwrap().output = self.output_mode;
        cx.notify();
    }

    fn cycle_output_filter(&mut self, cx: &mut Context<Self>) {
        self.output_mode.filter = self.output_mode.filter.next();
        self.shared.lock().unwrap().output = self.output_mode;
        cx.notify();
    }

    fn cycle_framegen(&mut self, cx: &mut Context<Self>) {
        self.output_mode.framegen = self.output_mode.framegen.next();
        self.shared.lock().unwrap().output = self.output_mode;
        cx.notify();
    }

    /// Briefly press a virtual button (e.g. the PS logo in the bottom bar).
    fn pulse_button(&self, button: Button) {
        let Some(cmd) = self.pump_cmd.clone() else {
            return;
        };
        let mut state = self.controller.clone();
        state.set_pressed(button, true);
        let _ = cmd.send(PumpCmd::ControllerState(state.clone()));
        let mut release = state;
        release.set_pressed(button, false);
        let _ = std::thread::Builder::new()
            .name("kairo-pulse".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(120));
                let _ = cmd.send(PumpCmd::ControllerState(release));
            });
    }

    fn submit_pin(&mut self, cx: &mut Context<Self>) {
        if self.pin_buffer.is_empty() {
            return;
        }
        if let Some(cmd) = &self.pump_cmd {
            let _ = cmd.send(PumpCmd::Pin(self.pin_buffer.clone()));
            self.show_pin = false;
            self.pin_buffer.clear();
            self.status = "Verifying PIN ...".into();
        }
        cx.notify();
    }

    fn push_pin_digit(&mut self, digit: &str, cx: &mut Context<Self>) {
        if self.pin_buffer.len() < 8 {
            self.pin_buffer.push_str(digit);
        }
        cx.notify();
    }

    // -----------------------------------------------------------------
    // Input
    // -----------------------------------------------------------------

    fn handle_key(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.to_ascii_lowercase();
        if self.show_psn_login {
            if key == "escape" {
                self.show_psn_login = false;
                cx.notify();
            } else if key == "enter" || key == "return" {
                self.submit_psn_login(cx);
            } else if key == "backspace" {
                self.psn_redirect_input.pop();
                cx.notify();
            } else if key == "v"
                && (event.keystroke.modifiers.control || event.keystroke.modifiers.platform)
            {
                self.paste_psn_redirect(cx);
            } else if let Some(ch) = event
                .keystroke
                .key_char
                .as_ref()
                .filter(|c| !c.chars().any(|ch| ch.is_control()))
            {
                self.psn_redirect_input.push_str(ch);
                self.psn_error = None;
                cx.notify();
            } else if key.len() == 1 && key.as_bytes()[0].is_ascii_graphic() {
                self.psn_redirect_input.push_str(&key);
                self.psn_error = None;
                cx.notify();
            }
            return;
        }
        if self.show_controller_help {
            if matches!(key.as_str(), "escape" | "enter" | "return") {
                self.show_controller_help = false;
                cx.notify();
            }
            return;
        }
        if self.show_settings || self.show_stream_settings {
            if key == "escape" {
                self.show_settings = false;
                self.show_stream_settings = false;
                cx.notify();
            }
            return;
        }
        if self.show_pin {
            if key.len() == 1 && key.as_bytes()[0].is_ascii_digit() {
                self.push_pin_digit(&key, cx);
            } else if key == "backspace" {
                self.pin_buffer.pop();
                cx.notify();
            } else if key == "enter" || key == "return" {
                self.submit_pin(cx);
            }
            return;
        }
        if self.state != ViewState::Streaming {
            match self.screen {
                HomeScreen::LastConsole => {
                    if matches!(key.as_str(), "enter" | "return" | " ") {
                        if self.credentials.is_some() {
                            self.connect(cx);
                        } else {
                            self.open_choose_console(cx);
                        }
                    } else if key == "f1" || key == "?" {
                        self.show_controller_help = true;
                        cx.notify();
                    }
                }
                HomeScreen::ChooseConsole => match key.as_str() {
                    "escape" => self.back_to_last(cx),
                    "left" | "a" => {
                        self.choose_ps5 = true;
                        self.choose_kbd_nav = true;
                        cx.notify();
                    }
                    "right" | "d" => {
                        self.choose_ps5 = false;
                        self.choose_kbd_nav = true;
                        cx.notify();
                    }
                    "enter" | "return" | " " => self.start_search(self.choose_ps5, cx),
                    "f1" | "?" => {
                        self.show_controller_help = true;
                        cx.notify();
                    }
                    _ => {}
                },
                HomeScreen::Psn => {
                    if key == "escape" {
                        self.back_to_last(cx);
                    } else if matches!(key.as_str(), "enter" | "return") {
                        if self.psn_creds.is_some() {
                            self.refresh_psn_devices(cx);
                        } else {
                            self.open_psn_login(cx);
                        }
                    } else if key == "f1" || key == "?" {
                        self.show_controller_help = true;
                        cx.notify();
                    }
                }
                HomeScreen::Searching => {
                    if key == "escape" {
                        self.cancel_search(cx);
                    } else if matches!(key.as_str(), "enter" | "return") {
                        if self.discovering || self.discover_rx.is_some() {
                            // Still searching; wait for results.
                        } else if let Some(addr) = self.hosts.first().and_then(|h| h.addr) {
                            self.manual_host = addr.to_string();
                            self.connect(cx);
                        } else if let Some(ps5) = self.discover_filter {
                            self.start_search(ps5, cx);
                        }
                    } else if key == "f1" || key == "?" {
                        self.show_controller_help = true;
                        cx.notify();
                    }
                }
            }
            return;
        }
        match key.as_str() {
            "escape" => {
                self.disconnect();
                cx.notify();
                return;
            }
            "f1" => {
                self.show_controller_help = true;
                cx.notify();
                return;
            }
            "g" => {
                self.show_stream_settings = !self.show_stream_settings;
                cx.notify();
                return;
            }
            "h" => {
                self.show_hud = !self.show_hud;
                cx.notify();
                return;
            }
            "o" => {
                self.show_overlay = !self.show_overlay;
                cx.notify();
                return;
            }
            "f" => {
                self.cycle_output_filter(cx);
                return;
            }
            "b" => {
                self.cycle_framegen(cx);
                return;
            }
            "1" => {
                self.set_output_resolution(OutputResolution::Native, cx);
                return;
            }
            "2" => {
                self.set_output_resolution(OutputResolution::Qhd1440, cx);
                return;
            }
            "3" => {
                self.set_output_resolution(OutputResolution::Uhd4k, cx);
                return;
            }
            "m" => {
                self.mic_muted = !self.mic_muted;
                cx.notify();
                return;
            }
            _ => {}
        }
        let is_game_key = matches!(
            key.as_str(),
            "up" | "down"
                | "left"
                | "right"
                | "enter"
                | "backspace"
                | "q"
                | "e"
                | "r"
                | "t"
                | "w"
                | "a"
                | "s"
                | "d"
                | "i"
                | "j"
                | "k"
                | "l"
                | "z"
                | "x"
                | "p"
                | "v"
        );
        if is_game_key {
            // Repeated key-down events refresh the timestamp so held keys
            // stay pressed; the tick releases keys that stopped repeating.
            self.held_keys.insert(key, Instant::now());
            self.update_controller(cx);
        }
    }

    fn release_stale_keys(&mut self, cx: &mut Context<Self>) {
        if self.held_keys.is_empty() {
            return;
        }
        let before = self.held_keys.len();
        self.held_keys
            .retain(|_, t| t.elapsed() < Duration::from_millis(180));
        if self.held_keys.len() != before {
            self.update_controller(cx);
        }
    }

    fn update_controller(&mut self, _cx: &mut Context<Self>) {
        let mut state = ControllerState::idle();
        for key in self.held_keys.keys() {
            match key.as_str() {
                "up" => state.set_pressed(Button::DpadUp, true),
                "down" => state.set_pressed(Button::DpadDown, true),
                "left" => state.set_pressed(Button::DpadLeft, true),
                "right" => state.set_pressed(Button::DpadRight, true),
                "enter" => state.set_pressed(Button::Cross, true),
                "backspace" => state.set_pressed(Button::Moon, true),
                "q" => state.set_pressed(Button::L1, true),
                "e" => state.set_pressed(Button::R1, true),
                "r" => state.set_pressed(Button::Options, true),
                "t" => state.set_pressed(Button::Share, true),
                "p" => state.set_pressed(Button::Ps, true),
                "v" => state.set_pressed(Button::Touchpad, true),
                "z" => {
                    state.set_pressed(Button::L2, true);
                    state.l2_state = 255;
                }
                "x" => {
                    state.set_pressed(Button::R2, true);
                    state.r2_state = 255;
                }
                "w" => state.left_y = 30000,
                "s" => state.left_y = -30000,
                "a" => state.left_x = -30000,
                "d" => state.left_x = 30000,
                "i" => state.right_y = 30000,
                "k" => state.right_y = -30000,
                "j" => state.right_x = -30000,
                "l" => state.right_x = 30000,
                _ => {}
            }
        }
        self.keyboard_controller = state;
        self.sync_controller();
    }

    /// Merge keyboard + gamepad input and forward changes to the stream pump.
    fn sync_controller(&mut self) {
        let pad = self.gamepad.snapshot();
        let mut overlay = ControllerState::idle();
        overlay.buttons = self.overlay_buttons;
        overlay.left_x = self.overlay_left.0;
        overlay.left_y = self.overlay_left.1;
        overlay.right_x = self.overlay_right.0;
        overlay.right_y = self.overlay_right.1;
        if self.overlay_buttons & (Button::L2 as u32) != 0 {
            overlay.l2_state = 255;
        }
        if self.overlay_buttons & (Button::R2 as u32) != 0 {
            overlay.r2_state = 255;
        }
        let state = merge_controller(
            &merge_controller(&self.keyboard_controller, &pad.state),
            &overlay,
        );
        self.controller = state.clone();
        if state != self.last_sent_controller {
            if let Some(cmd) = &self.pump_cmd {
                let _ = cmd.send(PumpCmd::ControllerState(state.clone()));
            }
            self.last_sent_controller = state;
        }
    }

    /// Press an on-screen controller button (mouse/touch).
    fn press_overlay(&mut self, button: Button, cx: &mut Context<Self>) {
        self.overlay_buttons |= button as u32;
        self.sync_controller();
        cx.notify();
    }

    /// Release an on-screen controller button.
    fn release_overlay(&mut self, button: Button, cx: &mut Context<Self>) {
        self.overlay_buttons &= !(button as u32);
        self.sync_controller();
        cx.notify();
    }

    /// Update an on-screen analog stick while dragging.
    fn drag_overlay_stick(&mut self, stick: u8, dx: f32, dy: f32) {
        // 64 px of travel reaches full deflection.
        let nx = (dx / 64.0).clamp(-1.0, 1.0);
        let ny = (dy / 64.0).clamp(-1.0, 1.0);
        let vx = (nx * 32767.0) as i16;
        let vy = (-ny * 32767.0) as i16;
        if stick == 0 {
            self.overlay_left = (vx, vy);
        } else {
            self.overlay_right = (vx, vy);
        }
        self.sync_controller();
    }

    /// Finish an active on-screen stick drag and centre the stick.
    fn end_overlay_stick_drag(&mut self, cx: &mut Context<Self>) {
        if let Some((stick, _, _)) = self.overlay_drag.take() {
            if stick == 0 {
                self.overlay_left = (0, 0);
            } else {
                self.overlay_right = (0, 0);
            }
            self.sync_controller();
            cx.notify();
        }
    }

    // -----------------------------------------------------------------
    // Periodic tick
    // -----------------------------------------------------------------

    fn tick(&mut self, cx: &mut Context<Self>) {
        self.anim = self.anim.wrapping_add(1);

        // Discovery results.
        if let Some(rx) = &self.discover_rx {
            let mut closed = false;
            loop {
                match rx.try_recv() {
                    Ok(host) => {
                        if let Some(existing) = self.hosts.iter_mut().find(|h| {
                            h.host_id == host.host_id && h.host_id.is_some()
                                || h.addr == host.addr && h.addr.is_some()
                        }) {
                            *existing = host;
                        } else {
                            self.hosts.push(host);
                        }
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => break,
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                }
            }
            if closed {
                self.discover_rx = None;
                self.discovering = false;
                if self.state == ViewState::Home {
                    self.status = if self.hosts.is_empty() {
                        "No consoles found nearby.".into()
                    } else {
                        format!("Found {} console(s).", self.hosts.len())
                    };
                }
            }
        }

        // Shared state snapshot + newest frame.
        let mut new_frame = None;
        #[cfg(target_os = "macos")]
        let mut new_gpu_frame = None;
        let (
            stats,
            connected,
            session_id,
            pin_prompt,
            disconnected,
            audio_backend,
            audio_samples,
            audio_peak,
            rumble,
            haptic_rumble,
        ) = {
            let mut s = self.shared.lock().unwrap();
            if s.frame_seq != self.last_frame_seq {
                self.last_frame_seq = s.frame_seq;
                new_frame = s.frame.take();
                #[cfg(target_os = "macos")]
                {
                    new_gpu_frame = s.gpu_frame.take();
                }
            }
            (
                s.stats.clone(),
                s.connected,
                s.session_id.clone(),
                s.pin_prompt,
                s.disconnected_reason.take(),
                s.audio_backend.clone().unwrap_or_default(),
                s.audio_samples,
                s.audio_peak,
                s.rumble,
                s.haptic_rumble,
            )
        };
        self.stats = stats;
        self.audio_backend = audio_backend;
        self.audio_samples = audio_samples;
        self.audio_peak = audio_peak;
        self.haptic_rumble = haptic_rumble;
        let combined_rumble = (rumble.0.max(haptic_rumble.0), rumble.1.max(haptic_rumble.1));
        if combined_rumble != self.rumble {
            self.rumble = combined_rumble;
            self.gamepad
                .set_rumble(combined_rumble.0, combined_rumble.1);
        }
        if connected && !session_id.is_empty() {
            self.session_id = session_id;
        }

        #[cfg(target_os = "macos")]
        let handled_gpu_frame = if let Some(gpu_frame) = new_gpu_frame {
            self.frame_size = (gpu_frame.width, gpu_frame.height);
            self.gpu_frame = Some(gpu_frame);
            self.render_image = None;
            true
        } else {
            false
        };
        #[cfg(not(target_os = "macos"))]
        let handled_gpu_frame = false;
        if !handled_gpu_frame && let Some(frame) = new_frame {
            let (w, h) = (frame.width, frame.height);
            let mut rgba_bytes = frame.rgba;
            if rgba_bytes.len() == (w as usize) * (h as usize) * 4 {
                // GPUI's RenderImage expects BGRA bytes; the video frame is
                // opaque RGBA, so a simple R/B swap is sufficient.
                for px in rgba_bytes.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                if let Some(buffer) = image::RgbaImage::from_raw(w, h, rgba_bytes) {
                    let render = RenderImage::new([image::Frame::new(buffer)]);
                    self.render_image = Some(Arc::new(render));
                    self.frame_size = (w, h);
                }
            }
        }

        match self.state {
            ViewState::Connecting => {
                if connected {
                    self.state = ViewState::Streaming;
                    self.status = "Connected".into();
                    self.show_pin = false;
                    self.pin_incorrect = false;
                    self.show_stream_settings = false;
                } else if let Some(reason) = disconnected {
                    self.state = ViewState::Home;
                    self.screen = HomeScreen::LastConsole;
                    self.notice = Some(reason.clone());
                    self.status = reason;
                    self.pump_cmd = None;
                    self.show_pin = false;
                } else if let Some(incorrect) = pin_prompt {
                    if !self.show_pin {
                        self.pin_incorrect = incorrect;
                        if !incorrect
                            && !self.options.ask_pin
                            && let Some(pin) = self.options.pin.clone()
                        {
                            // Answer automatically with the PIN from the CLI.
                            if let Some(cmd) = &self.pump_cmd {
                                let _ = cmd.send(PumpCmd::Pin(pin));
                                self.status = "Verifying PIN ...".into();
                            }
                        } else {
                            self.show_pin = true;
                            self.pin_buffer.clear();
                            self.status = "The console requests the login PIN.".into();
                        }
                    }
                }
            }
            ViewState::Streaming => {
                if let Some(reason) = disconnected {
                    self.state = ViewState::Home;
                    self.screen = HomeScreen::LastConsole;
                    self.notice = Some(reason.clone());
                    self.status = reason;
                    self.pump_cmd = None;
                    self.show_pin = false;
                    self.show_stream_settings = false;
                    self.show_controller_help = false;
                }
            }
            ViewState::Home => {
                if connected {
                    self.state = ViewState::Streaming;
                    self.status = "Connected".into();
                } else if let Some(reason) = disconnected {
                    self.notice = Some(reason.clone());
                    self.status = reason;
                    self.pump_cmd = None;
                }
            }
        }

        self.release_stale_keys(cx);
        self.sync_controller();
        // Always repaint: the 125 Hz tick keeps 120 Hz frame-generation
        // presentation paced and updates statistics/animations.
        cx.notify();
    }

    // -----------------------------------------------------------------
    // Rendering: home flow
    // -----------------------------------------------------------------

    fn render_home_top_bar(&self, cx: &mut Context<Self>) -> Div {
        let left: Div = if self.screen == HomeScreen::LastConsole {
            div()
        } else {
            div().flex().items_center().child(div().w(px(70.))).child(
                icon_button("back", "icons/chevron-left.svg", 22, TEXT).on_click(cx.listener(
                    |this, _, _, cx| {
                        if this.screen == HomeScreen::Searching {
                            this.cancel_search(cx);
                        } else {
                            this.back_to_last(cx);
                        }
                    },
                )),
            )
        };
        div()
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(72.))
            .px(px(24.))
            .flex_shrink_0()
            .child(left)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        icon_button("help", "icons/gamepad-top.svg", 21, ICON).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.show_controller_help = true;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        icon_button("home-settings", "icons/gear-outline.svg", 20, ICON).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.show_settings = true;
                                cx.notify();
                            }),
                        ),
                    ),
            )
    }

    fn render_last_console(&mut self, cx: &mut Context<Self>) -> Div {
        let (instruction, pill_label, pill_id, pill_action): (
            String,
            String,
            &'static str,
            ViewAction,
        ) = match &self.credentials {
            Some(creds) => (
                "Select the last console you connected to, or find other connections.".into(),
                last_console_label(creds),
                "connect-last",
                |this, cx| this.connect(cx),
            ),
            None => (
                "No console has been paired yet.".into(),
                "Choose Console".into(),
                "choose-console",
                |this, cx| this.open_choose_console(cx),
            ),
        };
        let link_label = if self.credentials.is_some() {
            "Other Connections"
        } else {
            "Setup Instructions"
        };
        let link_action: ViewAction = if self.credentials.is_some() {
            |this, cx| this.open_choose_console(cx)
        } else {
            |this, cx| {
                this.show_settings = true;
                cx.notify();
            }
        };

        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .flex_1()
            .w_full()
            .child(
                div()
                    .text_size(px(15.))
                    .text_color(rgb(TEXT_SECONDARY))
                    .child(instruction),
            )
            .child(
                div()
                    .mt(px(30.))
                    .child(icon("icons/gamepad-outline.svg", 46, 0xE5E5EA)),
            )
            .child(
                div().mt(px(26.)).child(
                    white_pill(pill_id, pill_label)
                        .on_click(cx.listener(move |this, _, _, cx| pill_action(this, cx))),
                ),
            )
            .child(
                div().mt(px(12.)).child(
                    blue_link("other-connections", link_label)
                        .on_click(cx.listener(move |this, _, _, cx| link_action(this, cx))),
                ),
            );
        if self.credentials.is_some()
            || self.psn_creds.is_some()
            || self.options.psn_config.is_some()
        {
            col = col.child(
                div().mt(px(6.)).child(
                    blue_link("psn-remote", "PSN Remote Play")
                        .on_click(cx.listener(|this, _, _, cx| this.open_psn_screen(cx))),
                ),
            );
        }
        let hint = if self.credentials.is_some() {
            "Enter  Connect     F1  Controller help"
        } else {
            "Enter  Choose console     F1  Controller help"
        };
        col = col.child(
            div()
                .mt(px(40.))
                .text_size(px(12.))
                .text_color(rgb(TEXT_TERTIARY))
                .child(hint),
        );
        if let Some(notice) = &self.notice {
            col = col.child(
                div()
                    .mt(px(20.))
                    .max_w(px(620.))
                    .px_4()
                    .py_2()
                    .rounded(px(12.))
                    .bg(rgb(DANGER_SOFT))
                    .text_size(px(14.))
                    .text_color(rgb(0xFF9A93))
                    .child(notice.clone()),
            );
        }
        col
    }

    fn render_choose_console(&mut self, cx: &mut Context<Self>) -> Div {
        let circle = |id: &'static str,
                      icon_path: &'static str,
                      label: &'static str,
                      ps5: bool,
                      selected: bool|
         -> Stateful<Div> {
            div()
                .id(id)
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .child(
                    div()
                        .size(px(96.))
                        .rounded(px(48.))
                        .bg(rgb(SURFACE_2))
                        .border_2()
                        .border_color(if selected {
                            rgb(ACCENT)
                        } else {
                            rgba(0x00000000)
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(rgb(SURFACE_3)))
                        .child(icon(icon_path, 46, TEXT)),
                )
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(TEXT))
                        .child(label),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.start_search(ps5, cx)))
        };

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .flex_1()
            .w_full()
            .child(
                div()
                    .text_size(px(15.))
                    .text_color(rgb(TEXT_SECONDARY))
                    .child("Which do you want to connect to?"),
            )
            .child(
                div()
                    .mt(px(40.))
                    .flex()
                    .items_center()
                    .gap(px(44.))
                    .child(circle(
                        "choose-ps5",
                        "icons/console-ps5.svg",
                        "PS5",
                        true,
                        self.choose_kbd_nav && self.choose_ps5,
                    ))
                    .child(circle(
                        "choose-ps4",
                        "icons/console-ps4.svg",
                        "PS4",
                        false,
                        self.choose_kbd_nav && !self.choose_ps5,
                    )),
            )
            .child(
                div()
                    .mt(px(32.))
                    .text_size(px(11.))
                    .text_color(rgb(TEXT_TERTIARY))
                    .child("← →  Select     Enter  Connect     Esc  Back"),
            )
    }

    fn render_psn_screen(&mut self, cx: &mut Context<Self>) -> Div {
        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .flex_1()
            .w_full();

        let Some(creds) = self.psn_creds.clone() else {
            col = col
                .child(div().text_size(px(16.)).font_weight(FontWeight::MEDIUM).text_color(rgb(TEXT)).child("Connect over the Internet"))
                .child(div().mt(px(36.)).child(icon("icons/remote-play-left.svg", 42, 0xE5E5EA)))
                .child(
                    div()
                        .mt(px(20.))
                        .max_w(px(460.))
                        .text_size(px(13.))
                        .line_height(px(19.))
                        .text_color(rgb(TEXT_SECONDARY))
                        .child("Sign in with your PlayStation Network account to find your consoles and connect through PSN hole punching. The console must be registered locally first (PS5: Link Device / PS4: Add Device PIN)."),
                )
                .child(
                    div().mt(px(22.)).child(
                        white_pill("psn-login", "Log in to PSN").on_click(cx.listener(|this, _, _, cx| this.open_psn_login(cx))),
                    ),
                )
                .child(
                    div().mt(px(10.)).child(
                        blue_link("psn-back", "Back").on_click(cx.listener(|this, _, _, cx| this.back_to_last(cx))),
                    ),
                );
            if let Some(err) = &self.psn_error {
                col = col.child(
                    div()
                        .mt(px(22.))
                        .max_w(px(620.))
                        .px_4()
                        .py_2()
                        .rounded(px(12.))
                        .bg(rgb(DANGER_SOFT))
                        .text_size(px(14.))
                        .text_color(rgb(0xFF9A93))
                        .child(err.clone()),
                );
            }
            return col;
        };

        col = col
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(TEXT))
                    .child("PSN Remote Play"),
            )
            .child(
                div()
                    .mt(px(10.))
                    .text_size(px(13.))
                    .text_color(rgb(TEXT_TERTIARY))
                    .child(format!("Signed in · Account {}", creds.account_id)),
            );

        if self.psn_devices.is_empty() {
            col = col
                .child(
                    div()
                        .mt(px(32.))
                        .child(icon("icons/console-ps5.svg", 44, 0xE5E5EA)),
                )
                .child(
                    div()
                        .mt(px(22.))
                        .text_size(px(15.))
                        .text_color(rgb(TEXT_SECONDARY))
                        .child(if self.psn_status.is_empty() {
                            "No PSN consoles found for this account.".to_string()
                        } else {
                            self.psn_status.clone()
                        }),
                );
        } else {
            let mut list = div().mt(px(30.)).flex().flex_col().items_center().gap_3();
            for (i, dev) in self.psn_devices.iter().enumerate() {
                let label = format!(
                    "{}-{}",
                    console_label(
                        if dev.console_type == kairo_client::psn::PsnConsoleType::Ps5 {
                            Target::Ps5_1
                        } else {
                            Target::Ps4_10
                        }
                    ),
                    dev.name
                );
                let duid = dev.duid.clone();
                let ctype = dev.console_type;
                list = list.child(white_pill(("psn-device", i), label).on_click(cx.listener(
                    move |this, _, _, cx| this.connect_psn_device(duid.clone(), ctype, cx),
                )));
            }
            col = col.child(list);
        }

        col = col
            .child(
                div()
                    .mt(px(22.))
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        blue_link("psn-refresh", "Refresh")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_psn_devices(cx))),
                    )
                    .child(
                        blue_link("psn-switch", "Switch Account")
                            .on_click(cx.listener(|this, _, _, cx| this.open_psn_login(cx))),
                    )
                    .child(
                        blue_link("psn-back", "Back")
                            .on_click(cx.listener(|this, _, _, cx| this.back_to_last(cx))),
                    ),
            )
            .child(
                div()
                    .mt(px(16.))
                    .text_size(px(11.))
                    .text_color(rgb(TEXT_TERTIARY))
                    .child("Enter  Refresh     Esc  Back"),
            );
        if let Some(err) = &self.psn_error {
            col = col.child(
                div()
                    .mt(px(20.))
                    .max_w(px(620.))
                    .px_4()
                    .py_2()
                    .rounded(px(12.))
                    .bg(rgb(DANGER_SOFT))
                    .text_size(px(14.))
                    .text_color(rgb(0xFF9A93))
                    .child(err.clone()),
            );
        }
        col
    }

    fn render_searching(&mut self, cx: &mut Context<Self>) -> Div {
        let ps5 = self.discover_filter.unwrap_or(false);
        let console_icon = if ps5 {
            "icons/console-ps5.svg"
        } else {
            "icons/console-ps4.svg"
        };
        let searching = self.discovering || self.discover_rx.is_some();

        let dots = (0..3usize).map(|i| {
            let active = ((self.anim / 12) % 3) as usize == i;
            div()
                .size(px(10.))
                .rounded_full()
                .bg(rgb(if active { 0xB8B8BE } else { 0x545458 }))
        });

        let heading = if searching {
            "Searching for connections nearby..."
        } else if self.hosts.is_empty() {
            "No consoles found nearby."
        } else {
            "Select a console to connect."
        };

        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .flex_1()
            .w_full()
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(if searching { TEXT } else { TEXT_SECONDARY }))
                    .child(heading),
            );

        if searching || self.hosts.is_empty() {
            col = col.child(
                div()
                    .mt(px(64.))
                    .flex()
                    .items_center()
                    .gap(px(20.))
                    .child(icon("icons/tablet.svg", 34, TEXT))
                    .child(div().flex().items_center().gap(px(18.)).children(dots))
                    .child(icon(console_icon, 34, TEXT)),
            );
        }

        if !self.hosts.is_empty() {
            let mut list = div()
                .mt(px(if searching { 44. } else { 36. }))
                .flex()
                .flex_col()
                .items_center()
                .gap_3();
            for (i, h) in self.hosts.iter().enumerate() {
                let name = h.host_name.clone().unwrap_or_else(|| "Console".into());
                let generation = if h.is_ps5() { "PS5" } else { "PS4" };
                let addr = h.addr.map(|a| a.to_string()).unwrap_or_default();
                list = list.child(
                    white_pill(("search-host", i), format!("{generation}-{name}")).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.manual_host = addr.clone();
                            this.connect(cx);
                        }),
                    ),
                );
            }
            col = col.child(list);
        }

        let link = if searching {
            blue_link("search-cancel", "Cancel")
                .on_click(cx.listener(|this, _, _, cx| this.cancel_search(cx)))
        } else {
            blue_link("search-again", "Search Again").on_click(cx.listener(
                move |this, _, _, cx| {
                    this.discover_filter = Some(ps5);
                    this.start_discovery(cx);
                },
            ))
        };
        let hint = if searching {
            "Esc  Cancel"
        } else if self.hosts.is_empty() {
            "Enter  Search again     Esc  Back"
        } else {
            "Enter  Connect     Esc  Back"
        };
        col.child(div().mt(px(if searching { 64. } else { 28. })).child(link))
            .child(
                div()
                    .mt(px(20.))
                    .text_size(px(11.))
                    .text_color(rgb(TEXT_TERTIARY))
                    .child(hint),
            )
    }

    // -----------------------------------------------------------------
    // Rendering: modals
    // -----------------------------------------------------------------

    fn render_psn_login_modal(&mut self, cx: &mut Context<Self>) -> Div {
        let small_pill = |id: &'static str, label: &'static str| -> Stateful<Div> {
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded(px(999.))
                .bg(rgb(SURFACE_2))
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(TEXT))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(SURFACE_3)))
                .child(label)
        };
        let redirect_display = if self.psn_redirect_input.is_empty() {
            "Paste redirect URL here ...".to_string()
        } else if self.psn_redirect_input.chars().count() > 78 {
            let tail: String = self
                .psn_redirect_input
                .chars()
                .rev()
                .take(74)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("…{tail}")
        } else {
            self.psn_redirect_input.clone()
        };
        let mut card = div()
            .flex()
            .flex_col()
            .gap_3()
            .w(relative(0.92))
            .max_w(px(540.))
            .p(px(24.))
            .rounded(px(20.))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgba(HAIRLINE))
            .child(div().text_size(px(19.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("Log in to PSN"))
            .child(
                div()
                    .text_size(px(13.))
                    .line_height(px(19.))
                    .text_color(rgb(TEXT_SECONDARY))
                    .child("1. Open the PSN login page and sign in.  2. When the page shows \"redirect\", copy the full URL from the address bar and paste it below."),
            )
            .child(
                div()
                    .p_2()
                    .rounded(px(12.))
                    .bg(rgb(BG))
                    .border_1()
                    .border_color(rgba(HAIRLINE))
                    .w_full()
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(rgb(ACCENT_HOVER))
                    .child(self.psn_login_url.clone()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(small_pill("psn-open-browser", "Open Browser").on_click(cx.listener(|this, _, _, cx| {
                        open_in_browser(&this.psn_login_url);
                        cx.notify();
                    })))
                    .child(small_pill("psn-copy-url", "Copy URL").on_click(cx.listener(|this, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(this.psn_login_url.clone()));
                        cx.notify();
                    }))),
            )
            .child(
                div()
                    .id("psn-redirect-input")
                    .w_full()
                    .min_h(px(38.))
                    .px(px(12.))
                    .py_1()
                    .rounded(px(999.))
                    .overflow_hidden()
                    .bg(rgb(BG))
                    .border_1()
                    .border_color(rgb(ACCENT))
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .text_color(if self.psn_redirect_input.is_empty() { rgb(TEXT_TERTIARY) } else { rgb(TEXT) })
                    .child(redirect_display)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.paste_psn_redirect(cx);
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(small_pill("psn-paste", "Paste from Clipboard").on_click(cx.listener(|this, _, _, cx| this.paste_psn_redirect(cx))))
                    .child(div().text_size(px(10.)).text_color(rgb(TEXT_TERTIARY)).child("or click the box and type / Ctrl+V")),
            );
        if let Some(err) = &self.psn_error {
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(px(12.))
                    .bg(rgb(DANGER_SOFT))
                    .text_size(px(14.))
                    .text_color(rgb(0xFF9A93))
                    .child(icon("icons/close-circle-bold.svg", 16, DANGER))
                    .child(err.clone()),
            );
        }
        card = card.child(
            div()
                .mt(px(4.))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    white_pill("psn-create-token", "Create Token")
                        .w(px(200.))
                        .h(px(38.))
                        .text_size(px(14.))
                        .on_click(cx.listener(|this, _, _, cx| this.submit_psn_login(cx))),
                )
                .child(
                    blue_link("psn-login-cancel", "Cancel").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.show_psn_login = false;
                            this.psn_error = None;
                            cx.notify();
                        },
                    )),
                ),
        );
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000B4))
            .occlude()
            .child(card)
    }

    fn render_controller_help(&mut self, cx: &mut Context<Self>) -> Div {
        let bullet = |text: &'static str| -> Div {
            div()
                .flex()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .w(px(8.))
                        .flex_shrink_0()
                        .text_size(px(13.))
                        .line_height(px(19.))
                        .text_color(rgb(TEXT_SECONDARY))
                        .child("•"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(13.))
                        .line_height(px(19.))
                        .text_color(rgb(TEXT_SECONDARY))
                        .child(text),
                )
        };
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000B4))
            .occlude()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .w(relative(0.92))
                    .max_w(px(620.))
                    .px(px(36.))
                    .py(px(22.))
                    .rounded(px(20.))
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgba(HAIRLINE))
                    .child(div().text_size(px(19.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("Using Your Controller"))
                    .child(
                        div().mt(px(10.)).flex().items_center().justify_center().child(
                            svg()
                                .path("icons/controller-illustration.svg")
                                .w(px(250.))
                                .h(px(170.))
                                .text_color(rgb(TEXT)),
                        ),
                    )
                    .child(
                        div()
                            .w_full()
                            .mt(px(4.))
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .line_height(px(19.))
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child("To pair your controller, press and hold the Create button or the SHARE button and the PS button until the light bar starts blinking. While the light bar is blinking, go to the Bluetooth settings of this device and select your controller. If the light bar is lit, your controller is connected."),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_size(px(13.)).line_height(px(19.)).text_color(rgb(TEXT_SECONDARY)).child("You can use the following controllers:"))
                                    .child(bullet("DualSense wireless controller"))
                                    .child(bullet("DualSense Edge wireless controller"))
                                    .child(bullet("DUALSHOCK 4 wireless controller")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_size(px(13.)).line_height(px(19.)).text_color(rgb(TEXT_SECONDARY)).child("Hints"))
                                    .child(bullet("If you've already paired your controller, turn on the Bluetooth function of this device, and then press the PS button on your controller."))
                                    .child(bullet("If you've used your controller with another device, go to the Bluetooth settings and connect it to this device again.")),
                            )
                            .child({
                                let pad = self.gamepad.snapshot();
                                let note = if pad.connected {
                                    format!("Connected on this PC: {}", pad.name)
                                } else {
                                    "On this PC, a connected gamepad is detected automatically while streaming.".to_string()
                                };
                                div().text_size(px(11.)).text_color(rgb(TEXT_TERTIARY)).child(note)
                            }),
                    )
                    .child(
                        div().mt(px(14.)).child(
                            white_pill("controller-ok", "OK").h(px(40.)).on_click(cx.listener(|this, _, _, cx| {
                                this.show_controller_help = false;
                                cx.notify();
                            })),
                        ),
                    ),
            )
    }

    fn render_home_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let mut card = div()
            .flex()
            .flex_col()
            .gap_4()
            .w(relative(0.92))
            .max_w(px(540.))
            .p(px(26.))
            .rounded(px(20.))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgba(HAIRLINE))
            .child(
                div()
                    .text_size(px(19.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(TEXT))
                    .child("Settings"),
            );

        // Console section
        let mut console_section = div().flex().flex_col().gap_2();
        if let Some(creds) = &self.credentials {
            let row = |label: &'static str, value: String| -> Div {
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .py_1()
                    .border_b_1()
                    .border_color(rgba(HAIRLINE))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(TEXT))
                            .child(value),
                    )
            };
            let pad = self.gamepad.snapshot();
            let controller_value = if pad.connected {
                pad.name.clone()
            } else {
                "Keyboard (no gamepad detected)".into()
            };
            console_section = console_section
                .child(row("Console", last_console_label(creds)))
                .child(row("Address", creds.host.clone()))
                .child(row("Target", target_label(creds.target).to_string()))
                .child(row("Controller", controller_value));
        } else {
            console_section = console_section
                .child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(19.))
                        .text_color(rgb(TEXT_SECONDARY))
                        .child("Pair once with the PIN shown on your console, then start this app in the same folder as kairo.json:"),
                )
                .child(
                    div()
                        .p_2()
                        .rounded(px(10.))
                        .bg(rgb(BG))
                        .border_1()
                        .border_color(rgba(HAIRLINE))
                        .text_size(px(11.))
                        .text_color(rgb(ACCENT_HOVER))
                        .child("kairo register <console-ip> --pin <8 digits> \\\n  --account-id <base64> --save kairo.json"),
                );
        }
        card = card.child(console_section);

        // Stream section
        let profile = VideoProfile::default();
        card = card.child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(TEXT_TERTIARY)).child("STREAM"))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(pill(format!("{}×{}", profile.width, profile.height), SURFACE_2, TEXT))
                        .child(pill(format!("{} fps", profile.max_fps), SURFACE_2, TEXT))
                        .child(pill(profile.codec.name(), SURFACE_2, TEXT))
                        .child(pill(format!("{} Mbit/s", profile.bitrate / 1000), SURFACE_2, TEXT)),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(TEXT_SECONDARY))
                        .child("4K 120 Hz upscaling + frame generation · Opus 48 kHz stereo · Senkusha MTU/RTT probe"),
                ),
        );

        // Controls section
        let control_row = |keys: &[&'static str], label: &'static str| -> Div {
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .children(keys.iter().map(|k| keycap(*k))),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgb(TEXT_SECONDARY))
                        .child(label),
                )
        };
        let left_controls = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT_TERTIARY))
                    .child("CONTROLS"),
            )
            .child(control_row(&["Arrows"], "D-pad"))
            .child(control_row(&["Enter", "Backspace"], "Cross / Circle"))
            .child(control_row(&["Q", "E"], "L1 / R1"))
            .child(control_row(&["W", "A", "S", "D"], "Left stick"))
            .child(control_row(&["I", "J", "K", "L"], "Right stick"))
            .child(control_row(&["Z", "X"], "L2 / R2"))
            .child(control_row(&["P", "V"], "PS / Touchpad"))
            .child(control_row(&["Esc"], "Disconnect"));
        let right_controls = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT_TERTIARY))
                    .child("STREAM SHORTCUTS"),
            )
            .child(control_row(&["1", "2", "3"], "Native / 1440p / 4K 120Hz"))
            .child(control_row(&["F", "B"], "Upscale filter / framegen"))
            .child(control_row(&["G"], "Stream settings"))
            .child(control_row(&["H", "O"], "HUD / Touch overlay"))
            .child(control_row(&["M"], "Mute microphone"))
            .child(control_row(&["F1"], "Controller help"));
        card = card.child(
            div()
                .flex()
                .items_start()
                .gap_4()
                .child(div().flex_1().min_w(px(0.)).child(left_controls))
                .child(div().flex_1().min_w(px(0.)).child(right_controls)),
        );

        card = card.child(
            div().flex().justify_center().child(
                white_pill("settings-done", "Done")
                    .w(px(200.))
                    .h(px(38.))
                    .text_size(px(14.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_settings = false;
                        cx.notify();
                    })),
            ),
        );

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000B4))
            .occlude()
            .child(card)
    }

    // -----------------------------------------------------------------
    // Rendering: streaming
    // -----------------------------------------------------------------

    fn render_touch_overlay(&mut self, cx: &mut Context<Self>) -> Div {
        let is_down = |b: Button| self.overlay_buttons & (b as u32) != 0;
        let (left_stick, right_stick) = (self.overlay_left, self.overlay_right);

        // Positioned Zacksly SVG art (non-interactive; tight hit areas below).
        let art = |left: f32,
                   top: f32,
                   size: f32,
                   path: &'static str,
                   glow: &'static str,
                   active: bool|
         -> Div {
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .child(overlay_art(path, glow, size, active))
        };

        // Tight interactive hit area for a control.
        let hit =
            |id: &'static str, left: f32, top: f32, w: f32, h: f32, b: Button| -> Stateful<Div> {
                div()
                    .id(id)
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(w))
                    .h(px(h))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.press_overlay(b, cx)),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.release_overlay(b, cx)),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.release_overlay(b, cx)),
                    )
            };

        let stick_art = |left: f32, top: f32, size: f32, sx: i16, sy: i16| -> Div {
            let active = sx != 0 || sy != 0;
            let dx = sx as f32 / 32767.0 * 18.0;
            let dy = -sy as f32 / 32767.0 * 18.0;
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .child(overlay_art(
                    "overlay/stick-ring.svg",
                    "overlay/glow-stick-ring.svg",
                    size,
                    false,
                ))
                .child(div().absolute().left(px(dx)).top(px(dy)).child(overlay_art(
                    "overlay/stick-knob.svg",
                    "overlay/glow-stick-knob.svg",
                    size,
                    active,
                )))
        };

        let drag_move = cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
            if ev.pressed_button == Some(MouseButton::Left)
                && let Some((stick, sx, sy)) = this.overlay_drag
            {
                let dx = ev.position.x.as_f32() - sx;
                let dy = ev.position.y.as_f32() - sy;
                this.drag_overlay_stick(stick, dx, dy);
                cx.notify();
            }
        });
        let drag_end = cx.listener(|this, _: &MouseUpEvent, _, cx| {
            this.end_overlay_stick_drag(cx);
        });
        let drag_end_out = cx.listener(|this, _: &MouseUpEvent, _, cx| {
            this.end_overlay_stick_drag(cx);
        });
        let stick_hit =
            |id: &'static str, left: f32, top: f32, size: f32, idx: u8| -> Stateful<Div> {
                div()
                    .id(id)
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .size(px(size))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            this.overlay_drag =
                                Some((idx, ev.position.x.as_f32(), ev.position.y.as_f32()));
                            cx.notify();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.end_overlay_stick_drag(cx)),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.end_overlay_stick_drag(cx)),
                    )
            };

        let mut root = div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .on_mouse_move(drag_move)
            .on_mouse_up(MouseButton::Left, drag_end)
            .on_mouse_up_out(MouseButton::Left, drag_end_out)
            // Shoulders: actual Zacksly L1/L2/R1/R2 assets, inclined 45° with
            // the label following the shape. The pair is stacked along the 45°
            // tilt axis with a ~2px gap between L1/L2 and R1/R2; bumpers are
            // drawn on top of the triggers.
            .child(shoulder_art(
                97.,
                347.,
                160.,
                "overlay/l2.svg",
                "overlay/glow-l2.svg",
                is_down(Button::L2),
                -45.,
            ))
            .child(shoulder_art(
                1353.,
                347.,
                160.,
                "overlay/r2.svg",
                "overlay/glow-r2.svg",
                is_down(Button::R2),
                45.,
            ))
            .child(shoulder_art(
                58.,
                308.,
                124.,
                "overlay/l1.svg",
                "overlay/glow-l1.svg",
                is_down(Button::L1),
                -45.,
            ))
            .child(shoulder_art(
                1423.,
                302.,
                135.,
                "overlay/r1.svg",
                "overlay/glow-r1.svg",
                is_down(Button::R1),
                45.,
            ))
            // D-pad: Zacksly D-Pad asset + blue active-petal overlay per direction
            .child(art(
                15.,
                515.,
                250.,
                "overlay/dpad.svg",
                "overlay/glow-dpad.svg",
                false,
            ));
        for (b, path) in [
            (Button::DpadUp, "overlay/dpad-up-active.svg"),
            (Button::DpadDown, "overlay/dpad-down-active.svg"),
            (Button::DpadLeft, "overlay/dpad-left-active.svg"),
            (Button::DpadRight, "overlay/dpad-right-active.svg"),
        ] {
            if is_down(b) {
                root = root.child(art(15., 515., 250., path, path, true));
            }
        }
        // Face buttons: actual Zacksly Triangle / Square / Circle / Cross assets
        root.child(art(
            1398.,
            512.,
            104.,
            "overlay/triangle.svg",
            "overlay/glow-triangle.svg",
            is_down(Button::Pyramid),
        ))
        .child(art(
            1322.,
            588.,
            104.,
            "overlay/square.svg",
            "overlay/glow-square.svg",
            is_down(Button::Box),
        ))
        .child(art(
            1474.,
            588.,
            104.,
            "overlay/circle.svg",
            "overlay/glow-circle.svg",
            is_down(Button::Moon),
        ))
        .child(art(
            1398.,
            664.,
            104.,
            "overlay/cross.svg",
            "overlay/glow-cross.svg",
            is_down(Button::Cross),
        ))
        // Analog sticks (ring + draggable knob)
        .child(stick_art(167., 717., 136., left_stick.0, left_stick.1))
        .child(stick_art(1287., 717., 136., right_stick.0, right_stick.1))
        // Tight hit areas (after the art so they sit on top)
        .child(hit("ov-l2", 112., 362., 130., 130., Button::L2))
        .child(hit("ov-r2", 1368., 362., 130., 130., Button::R2))
        .child(hit("ov-l1", 70., 320., 100., 100., Button::L1))
        .child(hit("ov-r1", 1440., 319., 100., 100., Button::R1))
        .child(hit("ov-up", 106., 550., 68., 78., Button::DpadUp))
        .child(hit("ov-down", 106., 652., 68., 78., Button::DpadDown))
        .child(hit("ov-left", 55., 606., 78., 68., Button::DpadLeft))
        .child(hit("ov-right", 152., 606., 78., 68., Button::DpadRight))
        .child(hit("ov-triangle", 1413., 527., 74., 74., Button::Pyramid))
        .child(hit("ov-square", 1337., 603., 74., 74., Button::Box))
        .child(hit("ov-circle", 1489., 603., 74., 74., Button::Moon))
        .child(hit("ov-cross", 1413., 679., 74., 74., Button::Cross))
        .child(stick_hit("ov-lstick", 185., 735., 100., 0))
        .child(stick_hit("ov-rstick", 1305., 735., 100., 1))
    }

    fn render_stream_settings(&mut self, cx: &mut Context<Self>) -> Div {
        let current = self.output_mode;
        let options = [
            ("seg-native", "Native", OutputResolution::Native),
            ("seg-1440", "1440p", OutputResolution::Qhd1440),
            ("seg-4k", "4K 120Hz", OutputResolution::Uhd4k),
        ];
        // PS design system segmented control: a near-black pill track with a
        // lighter gray pill behind the selected tab and bold white labels.
        let segments = options.into_iter().map(|(id, label, res)| {
            let active = current.resolution == res;
            div()
                .id(id)
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .py_1()
                .rounded(px(999.))
                .bg(if active {
                    rgb(0x3A3A3C)
                } else {
                    rgba(0x00000000)
                })
                .text_color(rgb(TEXT))
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .cursor_pointer()
                .hover(move |s| if active { s } else { s.bg(rgba(0xFFFFFF0F)) })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| this.set_output_resolution(res, cx)))
        });

        let toggle_row = |id: &'static str, label: &'static str, on: bool| -> Stateful<Div> {
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_between()
                .w_full()
                .cursor_pointer()
                .child(div().text_size(px(12.)).text_color(rgb(TEXT)).child(label))
                .child(toggle_switch(on))
        };

        let s = &self.stats;
        let stats_line = if s.width > 0 {
            let mut line = format!(
                "{}×{} → {}×{} · {:.1} fps · decode {:.1} ms",
                s.source_width, s.source_height, s.width, s.height, s.fps, s.decode_ms
            );
            if let Some(backend) = &s.gpu_backend {
                line.push_str(&format!(" · {backend} {:.1} ms", s.gpu_ms));
            } else {
                line.push_str(&format!(" · upscale {:.1} ms", s.upscale_ms));
            }
            if s.generated_frames > 0 {
                if s.gpu_backend.is_some() {
                    line.push_str(&format!(" · FG ({} gen)", s.generated_frames));
                } else {
                    line.push_str(&format!(
                        " · FG {:.1} ms ({} gen)",
                        s.framegen_ms, s.generated_frames
                    ));
                }
            }
            line
        } else {
            "Waiting for video ...".to_string()
        };

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000B4))
            .occlude()
            .child(
                div()
            .flex()
            .flex_col()
            .gap_3()
            .w(relative(0.92))
            .max_w(px(380.))
            .p(px(20.))
            .rounded(px(20.))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgba(HAIRLINE))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(17.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("Stream Settings"))
                    .child(
                        icon_button("stream-settings-close", "icons/close.svg", 14, ICON)
                            .size(px(26.))
                            .rounded(px(13.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_stream_settings = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_size(px(10.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(TEXT_TERTIARY)).child("OUTPUT"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .p_1()
                            .rounded(px(999.))
                            .bg(rgb(0x060607))
                            .border_1()
                            .border_color(rgba(0xFFFFFF0A))
                            .children(segments),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_size(px(10.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(TEXT_TERTIARY)).child("UPSCALE FILTER"))
                    .child(
                        div()
                            .id("stream-filter")
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_2()
                            .py_1()
                            .rounded(px(10.))
                            .bg(rgb(SURFACE_2))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(SURFACE_3)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(icon("icons/magic-wand-bold.svg", 13, TEXT_SECONDARY))
                                    .child(div().text_size(px(12.)).text_color(rgb(TEXT)).child(current.filter.label())),
                            )
                            .child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(ACCENT)).child("Change"))
                            .on_click(cx.listener(|this, _, _, cx| this.cycle_output_filter(cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_size(px(10.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(TEXT_TERTIARY)).child("FRAME GENERATION (120 Hz)"))
                    .child(
                        div()
                            .id("stream-framegen")
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_2()
                            .py_1()
                            .rounded(px(10.))
                            .bg(rgb(SURFACE_2))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(SURFACE_3)))
                            .child(div().text_size(px(12.)).text_color(rgb(TEXT)).child(current.framegen.label()))
                            .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(ACCENT)).child("Cycle"))
                            .on_click(cx.listener(|this, _, _, cx| this.cycle_framegen(cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(toggle_row("toggle-hud", "Performance overlay", self.show_hud).on_click(cx.listener(|this, _, _, cx| {
                        this.show_hud = !this.show_hud;
                        cx.notify();
                    })))
                    .child(toggle_row("toggle-overlay", "Touch controller overlay", self.show_overlay).on_click(cx.listener(|this, _, _, cx| {
                        this.show_overlay = !this.show_overlay;
                        cx.notify();
                    }))),
            )
            .child(
                div()
                    .p_2()
                    .rounded(px(10.))
                    .bg(rgb(BG))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_size(px(10.))
                    .line_height(px(15.))
                    .text_color(rgb(TEXT_SECONDARY))
                    .child(stats_line)
                    .child({
                        let pad = self.gamepad.snapshot();
                        let text = if pad.connected {
                            format!("Controller: {}", pad.name)
                        } else {
                            "Controller: keyboard / mouse (no gamepad detected)".to_string()
                        };
                        div().text_color(rgb(TEXT_TERTIARY)).child(text)
                    })
                    .child({
                        let backend = if self.audio_backend.is_empty() { "audio: —".to_string() } else { format!("audio: {}", self.audio_backend) };
                        div()
                            .text_color(rgb(TEXT_TERTIARY))
                            .child(format!("{backend} · {} samples/ch · peak {}", self.audio_samples, self.audio_peak))
                    }),
            )
            .child(
                div()
                    .text_size(px(9.))
                    .line_height(px(13.))
                    .text_color(rgb(TEXT_TERTIARY))
                    .child("Desktop: drag the on-screen sticks or click buttons. Keys: G settings · H HUD · O overlay · F filter · B framegen · 1/2/3 output · M mute · P PS · V touchpad · F1 help · Esc disconnect."),
            )
            .child(
                div().flex().justify_center().child(
                    white_pill("stream-settings-done", "Done").w_full().h(px(36.)).text_size(px(13.)).on_click(cx.listener(|this, _, _, cx| {
                        this.show_stream_settings = false;
                        cx.notify();
                    })),
                ),
            )
            )
    }

    fn render_streaming(&mut self, cx: &mut Context<Self>) -> Div {
        let s = &self.stats;
        let upscaled = s.width > 0 && (s.width != s.source_width || s.height != s.source_height);
        let output_label = if s.width > 0 {
            if upscaled {
                if self.output_mode.framegen.is_enabled() {
                    format!("{}×{} · 120 Hz · FG", s.width, s.height)
                } else {
                    format!("{}×{} · 120 Hz", s.width, s.height)
                }
            } else if self.output_mode.framegen.is_enabled() {
                format!("{}×{} · 120 Hz · FG", s.width, s.height)
            } else {
                format!("{}×{} · native", s.width, s.height)
            }
        } else {
            "—".to_string()
        };

        // Performance HUD lives in the top black bar, centred.
        let hud = if self.show_hud {
            let hud = div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .child(hud_chip(
                    "icons/bolt-bold.svg",
                    format!("{:.1} fps", s.fps),
                    false,
                ))
                .child(hud_sep())
                .child(hud_chip(
                    "icons/download-bold.svg",
                    format!("{:.2} Mbit/s", s.mbps),
                    false,
                ))
                .child(hud_sep())
                .child(hud_chip("icons/display-bold.svg", output_label, upscaled))
                .child(hud_sep())
                .child(hud_chip(
                    "icons/cpu-bold.svg",
                    format!("{:.1} ms", s.decode_ms),
                    false,
                ));
            if let Some(backend) = &s.gpu_backend {
                let label = backend.split('·').next().unwrap_or("GPU").trim();
                hud.child(hud_sep()).child(hud_chip(
                    "icons/cpu-bold.svg",
                    format!("{label} {:.1} ms", s.gpu_ms),
                    false,
                ))
            } else {
                hud
            }
        } else {
            div()
        };

        // ---- top strip: session title + centred HUD + help ------------------
        let top = div()
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .h(px(42.))
            .px(px(14.))
            .flex_shrink_0()
            .bg(rgb(BG_PURE))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .child(div().w(px(56.)))
                    .child(dot(if self.stats.fps > 1.0 {
                        SUCCESS
                    } else {
                        WARNING
                    }))
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(TEXT_TERTIARY))
                            .child(if self.session_id.is_empty() {
                                "Remote Play".to_string()
                            } else {
                                format!(
                                    "Remote Play · {}",
                                    self.session_id.chars().take(10).collect::<String>()
                                )
                            }),
                    ),
            )
            .child(div().flex().items_center().gap_1().child(
                icon_button("stream-help", "icons/gamepad-top.svg", 18, ICON).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.show_controller_help = true;
                        cx.notify();
                    }),
                ),
            ))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(hud),
            );

        // ---- video layer ---------------------------------------------------
        #[cfg(target_os = "macos")]
        let gpu_video = self.gpu_frame.as_ref().map(|frame| {
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    surface(frame.clone_buffer())
                        .object_fit(ObjectFit::Contain)
                        .size_full(),
                )
        });
        #[cfg(not(target_os = "macos"))]
        let gpu_video: Option<Div> = None;
        let video = if let Some(video) = gpu_video {
            video
        } else {
            match &self.render_image {
                Some(image) => div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        img(image.clone())
                            .object_fit(ObjectFit::Contain)
                            .size_full(),
                    ),
                None => div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .child(icon("icons/refresh-bold.svg", 28, TEXT_SECONDARY))
                    .child(
                        div()
                            .text_size(px(14.))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child("Waiting for the first video frame ..."),
                    ),
            }
        };

        let overlay = if self.show_overlay {
            self.render_touch_overlay(cx)
        } else {
            div()
        };
        let settings_panel = if self.show_stream_settings {
            self.render_stream_settings(cx)
        } else {
            div()
        };

        // ---- bottom toolbar (iPad Remote Play chrome) ----------------------
        let bottom = div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(56.))
            .px(px(16.))
            .flex_shrink_0()
            .bg(rgb(BG_PURE))
            .child(
                icon_button("bar-gear", "icons/gear-outline.svg", 18, TEXT_SECONDARY).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.show_stream_settings = !this.show_stream_settings;
                        cx.notify();
                    }),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(24.))
                    .child(icon("icons/remote-play-left.svg", 22, 0xB8B8BE))
                    .child(
                        div()
                            .id("bar-ps")
                            .size(px(34.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgba(0xFFFFFF14)))
                            .child(icon("icons/ps-badge.svg", 22, 0xB8B8BE))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pulse_button(Button::Ps);
                                cx.notify();
                            })),
                    )
                    .child(icon("icons/remote-play-right.svg", 22, 0xB8B8BE)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        icon_button(
                            "bar-mic",
                            "icons/mic-mute.svg",
                            17,
                            if self.mic_muted { ICON } else { TEXT },
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mic_muted = !this.mic_muted;
                            cx.notify();
                        })),
                    )
                    .child(
                        icon_button("bar-close", "icons/close.svg", 17, ICON).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.disconnect();
                                cx.notify();
                            }),
                        ),
                    ),
            );

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG_PURE))
            .child(top)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .overflow_hidden()
                    .bg(rgb(BG_PURE))
                    .child(video)
                    .child(overlay),
            )
            .child(bottom)
            .child(settings_panel)
    }

    fn render_pin_overlay(&mut self, cx: &mut Context<Self>) -> Div {
        // Eight PIN slots, filled from the left.
        let slots = (0..8usize).map(|i| {
            let filled = i < self.pin_buffer.len();
            let next = i == self.pin_buffer.len();
            let mut slot = div()
                .size(px(34.))
                .h(px(40.))
                .rounded(px(10.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(18.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(if filled { "•" } else { "" });
            slot = if next {
                slot.bg(rgba(ACCENT_SOFT))
                    .border_2()
                    .border_color(rgb(ACCENT))
                    .text_color(rgb(TEXT))
            } else if filled {
                slot.bg(rgb(SURFACE_2))
                    .border_1()
                    .border_color(rgb(0x48484A))
                    .text_color(rgb(TEXT))
            } else {
                slot.bg(rgb(SURFACE_2))
                    .border_1()
                    .border_color(rgb(0x3A3A3C))
                    .text_color(rgb(TEXT_TERTIARY))
            };
            slot
        });

        // Keypad: 1..9, Clear, 0, OK.
        let mut keys: Vec<Stateful<Div>> = Vec::new();
        for digit in ["1", "2", "3", "4", "5", "6", "7", "8", "9"] {
            let d = digit.to_string();
            keys.push(
                div()
                    .id(SharedString::from(format!("pin-{digit}")))
                    .size(px(56.))
                    .h(px(40.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(10.))
                    .bg(rgb(SURFACE_2))
                    .text_size(px(17.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(TEXT))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(SURFACE_3)))
                    .child(digit)
                    .on_click(cx.listener(move |this, _, _, cx| this.push_pin_digit(&d, cx))),
            );
        }
        keys.push(
            div()
                .id("pin-clear")
                .size(px(56.))
                .h(px(40.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(10.))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(ACCENT))
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xFFFFFF10)))
                .child("Clear")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.pin_buffer.clear();
                    cx.notify();
                })),
        );
        keys.push(
            div()
                .id("pin-0")
                .size(px(56.))
                .h(px(40.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(10.))
                .bg(rgb(SURFACE_2))
                .text_size(px(17.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(TEXT))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(SURFACE_3)))
                .child("0")
                .on_click(cx.listener(|this, _, _, cx| this.push_pin_digit("0", cx))),
        );
        keys.push(
            div()
                .id("pin-ok")
                .size(px(56.))
                .h(px(40.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(20.))
                .bg(rgb(PILL_BG))
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(PILL_TEXT))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(PILL_BG_HOVER)))
                .child("OK")
                .on_click(cx.listener(|this, _, _, cx| this.submit_pin(cx))),
        );

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000C8))
            .occlude()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .w(relative(0.92))
                    .max_w(px(360.))
                    .p(px(24.))
                    .rounded(px(20.))
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgba(HAIRLINE))
                    .child(icon("icons/lock-bold.svg", 30, TEXT))
                    .child(div().text_size(px(19.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("Enter your PIN"))
                    .child(
                        div()
                            .text_size(px(13.))
                            .line_height(px(19.))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child("Find the 8-digit code on your console's screen and enter it below."),
                    )
                    .child(div().flex().items_center().gap_2().children(slots))
                    .child(if self.pin_incorrect {
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .rounded(px(12.))
                            .bg(rgb(DANGER_SOFT))
                            .text_size(px(14.))
                            .text_color(rgb(0xFF9A93))
                            .child(icon("icons/close-circle-bold.svg", 16, DANGER))
                            .child("That PIN didn't work. Please try again.")
                    } else {
                        div().h(px(0.))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_center()
                            .gap_2()
                            .w(px(56. * 3. + 16.))
                            .children(keys),
                    )
                    .child(div().text_size(px(10.)).text_color(rgb(TEXT_TERTIARY)).child("You can also type the digits and press Enter.")),
            )
    }
}

impl Render for PsrpApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state;
        let mut root = div()
            .id("kairo-root")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .text_size(px(14.))
            .font_family("HarmonyOS Sans")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key));
        root = match state {
            ViewState::Home | ViewState::Connecting => {
                let mut home = div()
                    .flex()
                    .flex_col()
                    .size_full()
                    .bg(rgb(BG))
                    .child(self.render_home_top_bar(cx));
                let body = match self.screen {
                    HomeScreen::LastConsole => self.render_last_console(cx),
                    HomeScreen::ChooseConsole => self.render_choose_console(cx),
                    HomeScreen::Searching => self.render_searching(cx),
                    HomeScreen::Psn => self.render_psn_screen(cx),
                };
                home = home.child(body);
                root.child(home)
            }
            ViewState::Streaming => root.child(self.render_streaming(cx)),
        };
        if self.show_pin {
            root = root.child(self.render_pin_overlay(cx));
        }
        if self.show_settings {
            root = root.child(self.render_home_settings(cx));
        }
        if self.show_controller_help {
            root = root.child(self.render_controller_help(cx));
        }
        if self.show_psn_login {
            root = root.child(self.render_psn_login_modal(cx));
        }
        root
    }
}
