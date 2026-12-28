//! Desktop client entry point.
//!
//! ```text
//! kairo-desktop [--host <addr>] [--config <kairo.json>] [--pin <8 digits>] [--auto-connect] [--demo]
//! ```
//!
//! Without arguments the app opens on the console-list screen and looks for
//! `kairo.json` (written by `kairo register ... --save kairo.json`) in the
//! current directory.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    App, AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size,
};
use gpui_platform::application;
use kairo_gpui::{Assets, LaunchOptions, PsrpApp};

fn parse_args() -> LaunchOptions {
    let mut opts = LaunchOptions::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => opts.host = args.next(),
            "--config" => opts.config = args.next().map(PathBuf::from),
            "--pin" => opts.pin = args.next(),
            "--auto-connect" => opts.auto_connect = true,
            "--demo" => opts.demo = true,
            "--ask-pin" => opts.ask_pin = true,
            "--psn-config" => opts.psn_config = args.next().map(PathBuf::from),
            "--duid" => opts.psn_duid = args.next(),
            "--help" | "-h" => {
                println!(
                    "kairo-desktop [--host <addr>] [--config <kairo.json>] [--pin <8 digits>] [--auto-connect] [--demo] [--ask-pin] [--psn-config psn.json] [--duid <console-duid>]"
                );
                std::process::exit(0);
            }
            other => eprintln!("ignoring unknown argument: {other}"),
        }
    }
    if opts.auto_connect && opts.host.is_none() && opts.config.is_none() {
        // Still useful: connects to the host stored in ./kairo.json.
    }
    opts
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let options = parse_args();
    application().with_assets(Assets).run(move |cx: &mut App| {
        // Bundled HarmonyOS Sans (Regular / Medium / Bold).
        kairo_gpui::load_fonts(cx);
        let bounds = Bounds::centered(None, size(px(1600.0), px(1000.0)), cx);
        let options = options.clone();
        let icon = image::load_from_memory(include_bytes!("../assets/icon.png"))
            .map(|img| Arc::new(img.to_rgba8()))
            .ok();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    appears_transparent: true,
                    ..Default::default()
                }),
                icon,
                ..Default::default()
            },
            move |window, cx| {
                window.set_window_title("Kairo");
                cx.new(|cx| PsrpApp::new(window, cx, options.clone()))
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
