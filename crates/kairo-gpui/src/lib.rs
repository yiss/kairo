//! GPUI user interface for the Remote Play desktop client.
//!
//! [`app::PsrpApp`] is the root view. It talks to the network through a
//! "pump" thread that owns the [`kairo_client::Session`], decodes video with
//! `kairo-media` and publishes the newest frame and statistics into a small
//! shared state that the UI polls on a 16 ms timer. Keeping the UI thread
//! free of blocking work is what keeps input and rendering responsive while
//! the stream runs at 1080p60.

pub mod app;
pub mod gamepad;

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender, select, unbounded};
use kairo_client::{ConnectConfig, Event, Session, VideoEvent};
use kairo_core::{AudioHeader, ControllerState};
use kairo_media::{OutputMode, Upscaler, VideoDecoder, VideoFrame};
use kairo_protocol::receiver::VideoProfileHeader;

pub use app::PsrpApp;

/// Options passed from the desktop binary / CLI arguments.
#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    /// Console address to preselect (overrides the credentials file).
    pub host: Option<String>,
    /// Credentials JSON (defaults to `kairo.json` in the working directory).
    pub config: Option<std::path::PathBuf>,
    /// PIN to answer the console's PIN prompt with automatically.
    pub pin: Option<String>,
    /// Connect immediately on startup.
    pub auto_connect: bool,
    /// Start the built-in mock console and connect to it (UI demo without hardware).
    pub demo: bool,
    /// Show the PIN dialog instead of auto-answering with `--pin` (for demos/tests).
    pub ask_pin: bool,
    /// PSN credentials file (psn.json) to connect via PSN remote play.
    pub psn_config: Option<std::path::PathBuf>,
    /// Console DUID for PSN remote play (optional; otherwise the first PSN console is used).
    pub psn_duid: Option<String>,
}

/// Commands from the UI to the pump thread.
#[derive(Debug, Clone)]
pub enum PumpCmd {
    Pin(String),
    ControllerState(ControllerState),
    Stop,
}

/// Rolling statistics shown in the stream overlay.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub video_frames: u64,
    pub decoded_frames: u64,
    pub lost_frames: u64,
    pub fec_recovered: u64,
    pub audio_frames: u64,
    pub width: u32,
    pub height: u32,
    /// Smoothed frames per second (1 s window).
    pub fps: f32,
    /// Smoothed video bitrate in Mbit/s (1 s window).
    pub mbps: f32,
    /// Average decode time per frame in milliseconds (1 s window).
    pub decode_ms: f32,
    /// Source (decoded stream) resolution.
    pub source_width: u32,
    pub source_height: u32,
    /// Presented resolution after upscaling.
    pub output_width: u32,
    pub output_height: u32,
    /// Average upscale time per frame in milliseconds (1 s window).
    pub upscale_ms: f32,
    pub target_bitrate: Option<u32>,
    pub rtt_ms: Option<f64>,
    pub loss: Option<u64>,
}

/// State shared between the pump thread and the UI.
#[derive(Debug, Default)]
pub struct SharedStreamState {
    /// Newest decoded frame; taken by the UI (`take`) for upload.
    pub frame: Option<VideoFrame>,
    pub frame_seq: u64,
    pub stats: Stats,
    /// `Some(incorrect)` while the console waits for the login PIN.
    pub pin_prompt: Option<bool>,
    pub connected: bool,
    pub session_id: String,
    pub profiles: Vec<VideoProfileHeader>,
    pub audio: Option<AudioHeader>,
    /// Backend description of the opened audio output (e.g. "cpal · …" or "null (…)").
    pub audio_backend: Option<String>,
    /// Decoded PCM samples per channel written to the audio sink.
    pub audio_samples: u64,
    /// Peak absolute sample value of the decoded audio (sanity check).
    pub audio_peak: i16,
    /// Latest rumble request from the console (left, right; 0..=255).
    pub rumble: (u8, u8),
    /// Set once the session ended; cleared when a new connection starts.
    pub disconnected_reason: Option<String>,
    /// Presentation mode (target resolution + filter). Written by the UI,
    /// read by the pump on every frame.
    pub output: OutputMode,
}

/// Spawn the session/decoder pump thread. Returns the command channel for it.
pub fn spawn_pump(config: ConnectConfig, shared: Arc<Mutex<SharedStreamState>>) -> Sender<PumpCmd> {
    let (cmd_tx, cmd_rx) = unbounded::<PumpCmd>();
    let codec = config.video_profile.codec;
    let _ = thread::Builder::new().name("kairo-pump".into()).spawn(move || {
        pump_main(config, codec, shared, cmd_rx);
    });
    cmd_tx
}

fn pump_main(
    config: ConnectConfig,
    codec: kairo_core::Codec,
    shared: Arc<Mutex<SharedStreamState>>,
    cmd_rx: Receiver<PumpCmd>,
) {
    let session = match Session::connect(config) {
        Ok(s) => s,
        Err(e) => {
            let mut s = shared.lock().unwrap();
            s.disconnected_reason = Some(format!("connect failed: {e}"));
            return;
        }
    };
    let mut decoder: Option<Box<dyn VideoDecoder>> = kairo_media::default_decoder(codec).ok();
    let mut audio_decoder: Option<kairo_media::audio::AudioDecoder> = None;
    let mut audio_sink: Option<Box<dyn kairo_media::audio::AudioSink>> = None;
    let mut connected_at: Option<Instant> = None;
    let mut rate_window = Instant::now();
    let mut window_frames = 0u64;
    let mut window_bytes = 0u64;
    let mut window_decode_time = std::time::Duration::ZERO;
    let mut window_decoded = 0u64;
    let mut window_upscale_time = std::time::Duration::ZERO;
    let mut upscaler = Upscaler::new(OutputMode::native());

    loop {
        select! {
            recv(session.events()) -> ev => {
                let Ok(event) = ev else { break };
                match event {
                    Event::PinRequest { incorrect } => {
                        shared.lock().unwrap().pin_prompt = Some(incorrect);
                    }
                    Event::Connected { session_id, video_profiles, audio_header } => {
                        let mut s = shared.lock().unwrap();
                        s.connected = true;
                        s.session_id = session_id;
                        s.profiles = video_profiles;
                        s.audio = Some(audio_header);
                        s.pin_prompt = None;
                        // Set up Opus decoding + the system audio output for
                        // the negotiated audio format.
                        match kairo_media::audio::AudioDecoder::new(audio_header.rate, audio_header.channels) {
                            Ok(dec) => {
                                let (sink, backend) = kairo_media::audio_out::open_default_output(audio_header.rate, audio_header.channels as u16);
                                s.audio_backend = Some(backend);
                                audio_decoder = Some(dec);
                                audio_sink = Some(sink);
                            }
                            Err(e) => {
                                log::warn!(target: "kairo::audio", "Opus decoder unavailable: {e}");
                                s.audio_backend = Some(format!("unavailable ({e})"));
                            }
                        }
                        connected_at = Some(Instant::now());
                        rate_window = Instant::now();
                        window_frames = 0;
                        window_bytes = 0;
                        window_decode_time = std::time::Duration::ZERO;
                        window_decoded = 0;
                        window_upscale_time = std::time::Duration::ZERO;
                    }
                    Event::Video(v) => match v {
                        VideoEvent::ProfileSwitched { header, .. } => {
                            if let Some(d) = decoder.as_mut() {
                                d.reset();
                                let _ = d.decode(&header);
                            }
                        }
                        VideoEvent::Frame { data, fec_recovered, frames_lost, .. } => {
                            window_frames += 1;
                            window_bytes += data.len() as u64;
                            {
                                let mut s = shared.lock().unwrap();
                                s.stats.video_frames += 1;
                                s.stats.lost_frames += frames_lost.max(0) as u64;
                                if fec_recovered {
                                    s.stats.fec_recovered += 1;
                                }
                            }
                            if let Some(d) = decoder.as_mut() {
                                let t = Instant::now();
                                match d.decode(&data) {
                                    Ok(Some(frame)) => {
                                        let elapsed = t.elapsed();
                                        window_decode_time += elapsed;
                                        window_decoded += 1;
                                        // Upscale to the configured output resolution
                                        // (4K 120 Hz mode) before publishing the frame.
                                        let target = shared.lock().unwrap().output;
                                        if upscaler.mode() != target {
                                            upscaler.set_mode(target);
                                        }
                                        let (src_w, src_h) = (frame.width, frame.height);
                                        let t_up = Instant::now();
                                        let presented = match upscaler.upscale(&frame) {
                                            Some(Ok(upscaled)) => upscaled,
                                            _ => frame,
                                        };
                                        window_upscale_time += t_up.elapsed();
                                        let mut s = shared.lock().unwrap();
                                        s.stats.source_width = src_w;
                                        s.stats.source_height = src_h;
                                        s.stats.width = presented.width;
                                        s.stats.height = presented.height;
                                        s.frame = Some(presented);
                                        s.frame_seq = s.frame_seq.wrapping_add(1);
                                        s.stats.decoded_frames += 1;
                                    }
                                    Ok(None) => {}
                                    Err(_) => {}
                                }
                            }
                            // Once per second: publish smoothed rates.
                            let now = Instant::now();
                            let dt = now.duration_since(rate_window).as_secs_f32();
                            if dt >= 1.0 {
                                let mut s = shared.lock().unwrap();
                                s.stats.fps = window_frames as f32 / dt;
                                s.stats.mbps = window_bytes as f32 * 8.0 / dt / 1_000_000.0;
                                s.stats.decode_ms = if window_decoded > 0 {
                                    window_decode_time.as_secs_f32() * 1000.0 / window_decoded as f32
                                } else {
                                    0.0
                                };
                                s.stats.upscale_ms = if window_decoded > 0 {
                                    window_upscale_time.as_secs_f32() * 1000.0 / window_decoded as f32
                                } else {
                                    0.0
                                };
                                drop(s);
                                rate_window = now;
                                window_frames = 0;
                                window_bytes = 0;
                                window_decode_time = std::time::Duration::ZERO;
                                window_decoded = 0;
                                window_upscale_time = std::time::Duration::ZERO;
                            }
                        }
                        _ => {}
                    },
                    Event::Audio(a) => match a {
                        kairo_client::AudioEvent::Frame { data, .. } => {
                            shared.lock().unwrap().stats.audio_frames += 1;
                            if let Some(dec) = audio_decoder.as_mut() {
                                match dec.decode_vec(&data) {
                                    Ok(pcm) => {
                                        if let Some(sink) = audio_sink.as_mut() {
                                            sink.write(&pcm, dec.sample_rate(), dec.channels());
                                        }
                                        let mut s = shared.lock().unwrap();
                                        s.audio_samples += (pcm.len() / dec.channels().max(1) as usize) as u64;
                                        let peak = pcm.iter().map(|v| v.abs()).max().unwrap_or(0);
                                        s.audio_peak = s.audio_peak.max(peak);
                                    }
                                    Err(e) => {
                                        log::warn!(target: "kairo::audio", "Opus decode error: {e}");
                                    }
                                }
                            }
                        }
                        kairo_client::AudioEvent::Conceal { .. } => {
                            if let Some(dec) = audio_decoder.as_mut() {
                                let mut out = vec![0i16; dec.max_samples_per_channel() * dec.channels() as usize];
                                if let Ok(n) = dec.conceal(&mut out) {
                                    out.truncate(n * dec.channels() as usize);
                                    if let Some(sink) = audio_sink.as_mut() {
                                        sink.write(&out, dec.sample_rate(), dec.channels());
                                    }
                                }
                            }
                        }
                    },
                    Event::ConnectionQuality(q) => {
                        let mut s = shared.lock().unwrap();
                        s.stats.target_bitrate = q.target_bitrate;
                        s.stats.rtt_ms = q.rtt;
                        s.stats.loss = q.loss;
                    }
                    Event::Disconnected { reason } => {
                        let mut s = shared.lock().unwrap();
                        s.connected = false;
                        s.rumble = (0, 0);
                        s.pin_prompt = None;
                        s.disconnected_reason = Some(reason);
                        break;
                    }
                    Event::Rumble { left, right, .. } => {
                        shared.lock().unwrap().rumble = (left, right);
                    }
                    Event::Haptics { .. } => {}
                }
            }
            recv(cmd_rx) -> cmd => match cmd {
                Ok(PumpCmd::Pin(pin)) => session.send_pin(pin),
                Ok(PumpCmd::ControllerState(state)) => session.set_controller_state(state),
                Ok(PumpCmd::Stop) => {
                    session.stop();
                }
                Err(_) => {
                    // UI dropped: stop the session and exit.
                    session.stop();
                    break;
                }
            }
        }
    }

    let mut s = shared.lock().unwrap();
    s.connected = false;
    s.pin_prompt = None;
    if s.disconnected_reason.is_none() {
        s.disconnected_reason = Some(if connected_at.is_some() { "Session ended".into() } else { "Connection failed".into() });
    }
}


/// Embedded SVG icons (Solar bold set from icons.d2studio.dev, served via the
/// Iconify API) exposed to GPUI through its [`gpui::AssetSource`] mechanism.
pub struct Assets;

impl gpui::AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        let bytes: Option<&'static [u8]> = match path {
            "icons/alt-arrow-right-bold.svg" => Some(include_bytes!("../assets/icons/alt-arrow-right-bold.svg")),
            "icons/arrow-right-bold.svg" => Some(include_bytes!("../assets/icons/arrow-right-bold.svg")),
            "icons/bolt-bold.svg" => Some(include_bytes!("../assets/icons/bolt-bold.svg")),
            "icons/check-circle-bold.svg" => Some(include_bytes!("../assets/icons/check-circle-bold.svg")),
            "icons/chevron-left.svg" => Some(include_bytes!("../assets/icons/chevron-left.svg")),
            "icons/close-circle-bold.svg" => Some(include_bytes!("../assets/icons/close-circle-bold.svg")),
            "icons/close.svg" => Some(include_bytes!("../assets/icons/close.svg")),
            "icons/console-ps4.svg" => Some(include_bytes!("../assets/icons/console-ps4.svg")),
            "icons/console-ps5.svg" => Some(include_bytes!("../assets/icons/console-ps5.svg")),
            "icons/controller-illustration.svg" => Some(include_bytes!("../assets/icons/controller-illustration.svg")),
            "icons/cpu-bold.svg" => Some(include_bytes!("../assets/icons/cpu-bold.svg")),
            "icons/display-bold.svg" => Some(include_bytes!("../assets/icons/display-bold.svg")),
            "icons/download-bold.svg" => Some(include_bytes!("../assets/icons/download-bold.svg")),
            "icons/full-screen-bold.svg" => Some(include_bytes!("../assets/icons/full-screen-bold.svg")),
            "icons/gamepad-bold.svg" => Some(include_bytes!("../assets/icons/gamepad-bold.svg")),
            "icons/gamepad-outline.svg" => Some(include_bytes!("../assets/icons/gamepad-outline.svg")),
            "icons/gamepad-top.svg" => Some(include_bytes!("../assets/icons/gamepad-top.svg")),
            "icons/gear-outline.svg" => Some(include_bytes!("../assets/icons/gear-outline.svg")),
            "icons/home-2-bold.svg" => Some(include_bytes!("../assets/icons/home-2-bold.svg")),
            "icons/info-circle-bold.svg" => Some(include_bytes!("../assets/icons/info-circle-bold.svg")),
            "icons/keyboard-bold.svg" => Some(include_bytes!("../assets/icons/keyboard-bold.svg")),
            "icons/link-bold.svg" => Some(include_bytes!("../assets/icons/link-bold.svg")),
            "icons/lock-bold.svg" => Some(include_bytes!("../assets/icons/lock-bold.svg")),
            "icons/magic-wand-bold.svg" => Some(include_bytes!("../assets/icons/magic-wand-bold.svg")),
            "icons/mic-mute.svg" => Some(include_bytes!("../assets/icons/mic-mute.svg")),
            "icons/mouse-bold.svg" => Some(include_bytes!("../assets/icons/mouse-bold.svg")),
            "icons/pause-bold.svg" => Some(include_bytes!("../assets/icons/pause-bold.svg")),
            "icons/play-bold.svg" => Some(include_bytes!("../assets/icons/play-bold.svg")),
            "icons/power-bold.svg" => Some(include_bytes!("../assets/icons/power-bold.svg")),
            "icons/ps-badge.svg" => Some(include_bytes!("../assets/icons/ps-badge.svg")),
            "icons/ps-logo.svg" => Some(include_bytes!("../assets/icons/ps-logo.svg")),
            "icons/radar-bold.svg" => Some(include_bytes!("../assets/icons/radar-bold.svg")),
            "icons/refresh-bold.svg" => Some(include_bytes!("../assets/icons/refresh-bold.svg")),
            "icons/remote-play-left.svg" => Some(include_bytes!("../assets/icons/remote-play-left.svg")),
            "icons/remote-play-right.svg" => Some(include_bytes!("../assets/icons/remote-play-right.svg")),
            "icons/settings-bold.svg" => Some(include_bytes!("../assets/icons/settings-bold.svg")),
            "icons/signal-bold.svg" => Some(include_bytes!("../assets/icons/signal-bold.svg")),
            "icons/stopwatch-bold.svg" => Some(include_bytes!("../assets/icons/stopwatch-bold.svg")),
            "icons/tablet.svg" => Some(include_bytes!("../assets/icons/tablet.svg")),
            "icons/tv-bold.svg" => Some(include_bytes!("../assets/icons/tv-bold.svg")),
            "icons/video-frame-bold.svg" => Some(include_bytes!("../assets/icons/video-frame-bold.svg")),
            "icons/volume-loud-bold.svg" => Some(include_bytes!("../assets/icons/volume-loud-bold.svg")),
            "icons/wi-fi-router-bold.svg" => Some(include_bytes!("../assets/icons/wi-fi-router-bold.svg")),
            // PS5 touch-overlay controls from Zacksly's "PS5 Button Icons and Controls"
            // (CC BY 3.0, see assets/overlay/ATTRIBUTION.txt).
            "overlay/circle.svg" => Some(include_bytes!("../assets/overlay/circle.svg")),
            "overlay/cross.svg" => Some(include_bytes!("../assets/overlay/cross.svg")),
            "overlay/dpad-down-active.svg" => Some(include_bytes!("../assets/overlay/dpad-down-active.svg")),
            "overlay/dpad-left-active.svg" => Some(include_bytes!("../assets/overlay/dpad-left-active.svg")),
            "overlay/dpad-right-active.svg" => Some(include_bytes!("../assets/overlay/dpad-right-active.svg")),
            "overlay/dpad-up-active.svg" => Some(include_bytes!("../assets/overlay/dpad-up-active.svg")),
            "overlay/dpad.svg" => Some(include_bytes!("../assets/overlay/dpad.svg")),
            "overlay/glow-l1.svg" => Some(include_bytes!("../assets/overlay/glow-l1.svg")),
            "overlay/glow-l2.svg" => Some(include_bytes!("../assets/overlay/glow-l2.svg")),
            "overlay/glow-r1.svg" => Some(include_bytes!("../assets/overlay/glow-r1.svg")),
            "overlay/glow-r2.svg" => Some(include_bytes!("../assets/overlay/glow-r2.svg")),
            "overlay/glow-triangle.svg" => Some(include_bytes!("../assets/overlay/glow-triangle.svg")),
            "overlay/glow-square.svg" => Some(include_bytes!("../assets/overlay/glow-square.svg")),
            "overlay/glow-circle.svg" => Some(include_bytes!("../assets/overlay/glow-circle.svg")),
            "overlay/glow-cross.svg" => Some(include_bytes!("../assets/overlay/glow-cross.svg")),
            "overlay/glow-dpad.svg" => Some(include_bytes!("../assets/overlay/glow-dpad.svg")),
            "overlay/glow-stick-ring.svg" => Some(include_bytes!("../assets/overlay/glow-stick-ring.svg")),
            "overlay/glow-stick-knob.svg" => Some(include_bytes!("../assets/overlay/glow-stick-knob.svg")),
            "overlay/l1.svg" => Some(include_bytes!("../assets/overlay/l1.svg")),
            "overlay/l2.svg" => Some(include_bytes!("../assets/overlay/l2.svg")),
            "overlay/r1.svg" => Some(include_bytes!("../assets/overlay/r1.svg")),
            "overlay/r2.svg" => Some(include_bytes!("../assets/overlay/r2.svg")),
            "overlay/square.svg" => Some(include_bytes!("../assets/overlay/square.svg")),
            "overlay/stick-knob.svg" => Some(include_bytes!("../assets/overlay/stick-knob.svg")),
            "overlay/stick-ring.svg" => Some(include_bytes!("../assets/overlay/stick-ring.svg")),
            "overlay/triangle.svg" => Some(include_bytes!("../assets/overlay/triangle.svg")),
            _ => None,
        };
        Ok(bytes.map(std::borrow::Cow::Borrowed))
    }

    fn list(&self, _path: &str) -> gpui::Result<Vec<gpui::SharedString>> {
        Ok(Vec::new())
    }
}

/// Register the bundled HarmonyOS Sans weights (Regular, Medium, Bold) with
/// GPUI's text system. Call once before opening the window.
pub fn load_fonts(cx: &gpui::App) {
    use std::borrow::Cow;
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/HarmonyOS_Sans_Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/HarmonyOS_Sans_Medium.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/HarmonyOS_Sans_Bold.ttf")),
    ];
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        log::warn!("failed to load HarmonyOS Sans: {e}");
    }
}
