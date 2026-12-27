//! `kairo`: command-line client for PlayStation Remote Play.
//!
//! Subcommands: `discover`, `wakeup`, `register`, `probe`, `stream`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use kairo_client::{
    AudioEvent, ConnectConfig, Credentials, Event, ProbeResult, Session, VideoEvent,
};
use kairo_core::{Button, Codec, ControllerState, Target, VideoProfile};
use kairo_media::{FrameGenMode, OutputMode, OutputResolution, ScaleFilter};
use kairo_protocol::discovery;
use kairo_protocol::regist::RegistIdentity;
use kairo_protocol::session::{SessionOutcome, application_reason_string};

#[derive(Parser)]
#[command(
    name = "kairo",
    version,
    about = "PlayStation Remote Play command-line client"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// Discover PS4/PS5 consoles on the local network via UDP broadcast.
    Discover {
        /// How long to listen for responses (seconds).
        #[arg(long, default_value_t = 3)]
        timeout: u64,
        /// Search for PS5 consoles (port 9302, protocol 00030010) instead of PS4.
        #[arg(long)]
        ps5: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Send a wake-up packet to a console in rest mode.
    Wakeup {
        host: String,
        /// Wake-up credential (decimal or 0x-prefixed hex). Defaults to the
        /// first 8 bytes of the regist key from --config.
        #[arg(long)]
        credential: Option<String>,
        /// Credentials file written by `register --save`.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Use the PS5 discovery port/protocol.
        #[arg(long)]
        ps5: bool,
    },
    /// Register with a console using the 8-digit PIN shown on screen.
    Register {
        host: String,
        /// The 8-digit PIN displayed by the console.
        #[arg(long)]
        pin: String,
        /// Base64-encoded 8-byte PSN account id (required for PS4 >= 10 / PS5).
        #[arg(long)]
        account_id: Option<String>,
        /// PSN online id (pre-10 PS4 only).
        #[arg(long)]
        online_id: Option<String>,
        /// Target: ps4, ps5, ps4-8, ps4-9, ps4-10, ps5-1.
        #[arg(long, default_value = "ps4-10")]
        target: String,
        /// Save the resulting credentials to this JSON file.
        #[arg(long)]
        save: Option<PathBuf>,
    },
    /// Probe whether a console accepts a session (no PIN required).
    Probe {
        host: String,
        #[arg(long)]
        config: Option<PathBuf>,
        /// Registration key as hex (32 chars).
        #[arg(long)]
        regist_key: Option<String>,
        /// Target: ps4, ps5, ps4-8, ps4-9, ps4-10, ps5-1.
        #[arg(long)]
        target: Option<String>,
    },
    /// Log in to PlayStation Network (OAuth redirect URL flow) and save
    /// tokens + the 8-byte PSN account id for PSN remote play.
    PsnLogin {
        /// Where to save the PSN credentials (tokens, DUID, account id).
        #[arg(long, default_value = "psn.json")]
        save: PathBuf,
        /// Reuse the DUID from this existing psn.json, if present.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Open the PSN login page in the system browser.
        #[arg(long)]
        open: bool,
        /// Redirect URL copied from the browser after logging in (skips the prompt).
        #[arg(long)]
        redirect: Option<String>,
    },
    /// List PSN consoles available for remote play.
    PsnDevices {
        /// PSN credentials file written by `psn-login`.
        #[arg(long, default_value = "psn.json")]
        config: PathBuf,
        /// Console generation: ps5 (default) or ps4.
        #[arg(long, default_value = "ps5")]
        console_type: String,
    },
    /// Run a mock PS4 console on the standard ports (for demos and UI tests).
    MockConsole {
        /// PIN the mock console expects.
        #[arg(long, default_value = "12345678")]
        pin: String,
        /// Number of H.264 test frames to send after connecting.
        #[arg(long, default_value_t = 300)]
        frames: usize,
    },
    /// Connect to a console and stream video/audio.
    Stream {
        /// Console address; overrides the value in --config.
        host: Option<String>,
        /// Credentials file written by `register --save`.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Registration key as hex (if no --config).
        #[arg(long)]
        regist_key: Option<String>,
        /// Long-term RP-Key ("morning") as hex (if no --config).
        #[arg(long)]
        morning: Option<String>,
        /// Target: ps4, ps5, ps4-8, ps4-9, ps4-10, ps5-1.
        #[arg(long)]
        target: Option<String>,
        /// Resolution: 360p, 540p, 720p, 1080p.
        #[arg(long, default_value = "1080p")]
        resolution: String,
        /// Frame rate: 30 or 60.
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Bitrate in kbit/s (default depends on resolution).
        #[arg(long)]
        bitrate: Option<u32>,
        /// Codec: h264 (default) or h265 (PS5 only; decoding not implemented).
        #[arg(long, default_value = "h264")]
        codec: String,
        /// Answer the console's PIN request with this PIN (otherwise prompt).
        #[arg(long)]
        pin: Option<String>,
        /// Stop after this many seconds (0 = until disconnected).
        #[arg(long, default_value_t = 0)]
        duration: u64,
        /// Stop after receiving this many video frames.
        #[arg(long)]
        max_frames: Option<u64>,
        /// Decode video with OpenH264 (otherwise frames are only counted).
        #[arg(long)]
        decode: bool,
        /// Dump received H.264 access units (Annex-B) to this file.
        #[arg(long)]
        dump: Option<PathBuf>,
        /// Seconds between statistics lines.
        #[arg(long, default_value_t = 1)]
        stats_interval: u64,
        /// Do not enable DualSense features.
        #[arg(long)]
        no_dualsense: bool,
        /// Do not enable keyboard support.
        #[arg(long)]
        no_keyboard: bool,
        /// PSN credentials file (psn.json) to connect via PSN remote play.
        #[arg(long)]
        psn_config: Option<PathBuf>,
        /// Console DUID (hex) for PSN remote play (overrides --psn-console lookup).
        #[arg(long)]
        duid: Option<String>,
        /// Select a PSN console by name substring or index from the device list.
        #[arg(long)]
        psn_console: Option<String>,
        /// Send a short PS-button press/release sequence after connecting.
        #[arg(long, hide = true)]
        input_test: bool,
        /// Forward a physical gamepad (gilrs) to the console while streaming.
        #[arg(long)]
        gamepad: bool,
        /// Presentation output resolution for decoded frames: native, 1080p, 1440p, 4k.
        #[arg(long, default_value = "native")]
        output: String,
        /// Frame generation mode for 120 Hz presentation: off, blend, motion.
        #[arg(long, default_value = "off")]
        framegen: String,
    },
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Discover { timeout, ps5, json } => cmd_discover(timeout, ps5, json),
        Commands::Wakeup {
            host,
            credential,
            config,
            ps5,
        } => cmd_wakeup(&host, credential, config, ps5),
        Commands::Register {
            host,
            pin,
            account_id,
            online_id,
            target,
            save,
        } => cmd_register(&host, &pin, account_id, online_id, &target, save),
        Commands::Probe {
            host,
            config,
            regist_key,
            target,
        } => cmd_probe(&host, config, regist_key, target),
        Commands::PsnLogin {
            save,
            config,
            open,
            redirect,
        } => cmd_psn_login(save, config, open, redirect),
        Commands::PsnDevices {
            config,
            console_type,
        } => cmd_psn_devices(config, &console_type),
        Commands::MockConsole { pin, frames } => cmd_mock_console(&pin, frames),
        Commands::Stream {
            host,
            config,
            regist_key,
            morning,
            target,
            resolution,
            fps,
            bitrate,
            codec,
            pin,
            duration,
            max_frames,
            decode,
            dump,
            stats_interval,
            no_dualsense,
            no_keyboard,
            psn_config,
            duid,
            psn_console,
            input_test,
            gamepad,
            output,
            framegen,
        } => cmd_stream(StreamArgs {
            host,
            config,
            regist_key,
            morning,
            target,
            resolution,
            fps,
            bitrate,
            codec,
            pin,
            duration,
            max_frames,
            decode,
            dump,
            stats_interval,
            no_dualsense,
            no_keyboard,
            psn_config,
            duid,
            psn_console,
            input_test,
            gamepad,
            output,
            framegen,
        }),
    }
}

fn cmd_mock_console(pin: &str, frames: usize) -> Result<(), Box<dyn std::error::Error>> {
    let cfg = kairo_mock::MockConfig {
        pin: pin.to_string(),
        frames,
        ..Default::default()
    };
    println!("Starting mock PS4 console on TCP 9295 / UDP 9296 ...");
    println!(
        "  regist key: {}",
        kairo_crypto::hex_encode(&cfg.regist_key)
    );
    println!("  morning:    {}", kairo_crypto::hex_encode(&cfg.morning));
    println!("  PIN:        {}", cfg.pin);
    println!("Connect with:");
    println!(
        "  kairo stream 127.0.0.1 --regist-key {} --morning {} --pin {} --decode",
        kairo_crypto::hex_encode(&cfg.regist_key),
        kairo_crypto::hex_encode(&cfg.morning),
        cfg.pin
    );
    println!("Press Ctrl+C to stop.");
    let mock = kairo_mock::MockConsole::start(cfg)?;
    loop {
        std::thread::sleep(Duration::from_secs(3600));
        let _ = &mock;
    }
}

fn parse_target(s: &str) -> Result<Target, String> {
    match s.to_ascii_lowercase().replace('_', "-").as_str() {
        "ps4" | "ps4-10" | "10" | "10.0" => Ok(Target::Ps4_10),
        "ps4-9" | "9" | "9.0" => Ok(Target::Ps4_9),
        "ps4-8" | "8" | "8.0" => Ok(Target::Ps4_8),
        "ps5" | "ps5-1" | "1" | "1.0" => Ok(Target::Ps5_1),
        other => Err(format!(
            "unknown target '{other}' (use ps4, ps5, ps4-8, ps4-9, ps4-10, ps5-1)"
        )),
    }
}

fn target_name(t: Target) -> &'static str {
    match t {
        Target::Ps4Unknown => "ps4-unknown",
        Target::Ps4_8 => "ps4-8",
        Target::Ps4_9 => "ps4-9",
        Target::Ps4_10 => "ps4-10",
        Target::Ps5Unknown => "ps5-unknown",
        Target::Ps5_1 => "ps5-1",
    }
}

fn parse_hex16(s: &str, what: &str) -> Result<[u8; 16], Box<dyn std::error::Error>> {
    let bytes = kairo_crypto::hex_decode(s.trim()).map_err(|_| format!("{what}: invalid hex"))?;
    bytes
        .try_into()
        .map_err(|_| format!("{what}: expected 16 bytes (32 hex characters)").into())
}

fn load_credentials(path: &PathBuf) -> Result<Credentials, Box<dyn std::error::Error>> {
    let text = std::fs::read_to_string(path)?;
    let creds: Credentials = serde_json::from_str(&text)?;
    Ok(creds)
}

fn cmd_discover(timeout: u64, ps5: bool, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut hosts: BTreeMap<String, discovery::DiscoveryHost> = BTreeMap::new();
    eprintln!(
        "Searching for {} consoles for {timeout}s ...",
        if ps5 { "PS5" } else { "PS4" }
    );
    discovery::discover_with(Duration::from_secs(timeout), ps5, |host| {
        let key = host
            .host_id
            .clone()
            .unwrap_or_else(|| host.addr.map(|a| a.to_string()).unwrap_or_default());
        hosts.insert(key, host);
    })?;
    if json {
        let arr: Vec<serde_json::Value> = hosts
            .values()
            .map(|h| {
                serde_json::json!({
                    "addr": h.addr.map(|a| a.to_string()),
                    "state": h.state_str(),
                    "is_ps5": h.is_ps5(),
                    "target": target_name(h.target()),
                    "host_id": h.host_id,
                    "host_name": h.host_name,
                    "host_type": h.host_type,
                    "system_version": h.system_version,
                    "host_request_port": h.host_request_port,
                    "running_app_titleid": h.running_app_titleid,
                    "running_app_name": h.running_app_name,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&arr)?);
    } else if hosts.is_empty() {
        println!(
            "No consoles found. (Consoles must be on the same LAN and have Remote Play enabled.)"
        );
    } else {
        for h in hosts.values() {
            println!(
                "{:<22} {:<8} {:<6} {:<10} name={:<20} id={}",
                h.addr.map(|a| a.to_string()).unwrap_or_default(),
                h.state_str(),
                if h.is_ps5() { "PS5" } else { "PS4" },
                target_name(h.target()),
                h.host_name.clone().unwrap_or_default(),
                h.host_id.clone().unwrap_or_default()
            );
            if let Some(app) = &h.running_app_name {
                println!(
                    "    running: {} ({})",
                    app,
                    h.running_app_titleid.clone().unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}

fn cmd_wakeup(
    host: &str,
    credential: Option<String>,
    config: Option<PathBuf>,
    mut ps5: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let creds = match config {
        Some(path) => Some(load_credentials(&path)?),
        None => None,
    };
    let credential = match credential {
        Some(s) => {
            let s = s.trim();
            if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16)?
            } else {
                s.parse::<u64>()?
            }
        }
        None => {
            let creds = creds
                .as_ref()
                .ok_or("wakeup needs --credential or --config")?;
            ps5 = creds.target.is_ps5();
            creds.wakeup_credential()
        }
    };
    discovery::wakeup(host, ps5, credential)?;
    println!("Wake-up packet sent to {host} (credential {credential:#x})");
    Ok(())
}

fn cmd_register(
    host: &str,
    pin: &str,
    account_id: Option<String>,
    online_id: Option<String>,
    target: &str,
    save: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    use base64::Engine;
    let target = parse_target(target).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    let pin: u32 = pin.trim().parse().map_err(|_| "PIN must be 8 digits")?;
    let account_bytes: Option<[u8; 8]> = match &account_id {
        Some(b64) => {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|_| "account id must be valid base64")?;
            Some(
                decoded
                    .try_into()
                    .map_err(|_| "account id must decode to exactly 8 bytes")?,
            )
        }
        None => None,
    };
    let identity = match (&account_bytes, &online_id) {
        (Some(bytes), _) => RegistIdentity::AccountId(bytes),
        (None, Some(online)) => RegistIdentity::OnlineId(online),
        (None, None) => {
            return Err("registration needs --account-id <base64 8 bytes> (PS4 >= 10 / PS5) or --online-id (pre-10 PS4)".into());
        }
    };
    let registered = kairo_client::register(host, target, pin, identity)?;
    println!("Registration successful!");
    println!("  target:      {}", target_name(registered.target));
    println!(
        "  regist key:  {}",
        kairo_crypto::hex_encode(&registered.rp_regist_key)
    );
    println!(
        "  rp key:      {}",
        kairo_crypto::hex_encode(&registered.rp_key)
    );
    println!(
        "  console MAC: {}",
        kairo_crypto::hex_encode(&registered.server_mac)
    );
    if let Some(nick) = &registered.server_nickname {
        println!("  nickname:    {nick}");
    }
    if let Some(path) = save {
        let creds = Credentials {
            target: registered.target,
            host: host.to_string(),
            rp_regist_key: registered.rp_regist_key,
            rp_key: registered.rp_key,
            server_mac: Some(registered.server_mac),
            nickname: registered.server_nickname.clone(),
        };
        std::fs::write(&path, serde_json::to_string_pretty(&creds)? + "\n")?;
        println!("Credentials saved to {}", path.display());
    }
    Ok(())
}

fn cmd_probe(
    host: &str,
    config: Option<PathBuf>,
    regist_key: Option<String>,
    target: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let creds = match config {
        Some(path) => Some(load_credentials(&path)?),
        None => None,
    };
    let target = match target {
        Some(t) => parse_target(&t).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?,
        None => creds.as_ref().map(|c| c.target).unwrap_or(Target::Ps4_10),
    };
    let key: Vec<u8> = match regist_key {
        Some(hex) => kairo_crypto::hex_decode(hex.trim()).map_err(|_| "invalid regist key hex")?,
        None => creds
            .as_ref()
            .ok_or("probe needs --regist-key or --config")?
            .rp_regist_key
            .to_vec(),
    };
    print_probe_result(&kairo_client::probe_session(host, target, &key)?);
    Ok(())
}

fn print_probe_result(result: &ProbeResult) {
    match &result.outcome {
        SessionOutcome::Accepted { .. } => {
            println!(
                "Session accepted by {} console (target {}).",
                if result.target.is_ps5() { "PS5" } else { "PS4" },
                target_name(result.target)
            );
            println!("The console is ready for Remote Play.");
        }
        SessionOutcome::VersionMismatch { target, rp_version } => {
            println!(
                "RP-Version mismatch: console reports {rp_version} (target {})",
                target_name(*target)
            );
        }
        SessionOutcome::Rejected { reason, message } => {
            println!(
                "Session rejected: {message} ({reason:#x}; {})",
                application_reason_string(*reason)
            );
        }
    }
}

fn parse_psn_console_type(s: &str) -> Result<kairo_client::psn::PsnConsoleType, String> {
    match s.to_ascii_lowercase().as_str() {
        "ps5" | "5" => Ok(kairo_client::psn::PsnConsoleType::Ps5),
        "ps4" | "4" => Ok(kairo_client::psn::PsnConsoleType::Ps4),
        other => Err(format!("unknown console type '{other}' (use ps4 or ps5)")),
    }
}

fn load_psn_credentials(
    path: &PathBuf,
) -> Result<kairo_client::psn::PsnCredentials, Box<dyn std::error::Error>> {
    let text = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&text)?)
}

fn save_psn_credentials(
    path: &PathBuf,
    creds: &kairo_client::psn::PsnCredentials,
) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::write(path, serde_json::to_string_pretty(creds)?)?;
    Ok(())
}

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
    eprintln!("Could not launch a browser; open the URL above manually.");
}

fn cmd_psn_login(
    save: PathBuf,
    config: Option<PathBuf>,
    open: bool,
    redirect: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Reuse the DUID from an existing psn.json so the OAuth token is bound to
    // the same client device.
    let existing_path = config.as_ref().unwrap_or(&save);
    let existing = std::fs::read_to_string(existing_path)
        .ok()
        .and_then(|t| serde_json::from_str::<kairo_client::psn::PsnCredentials>(&t).ok());
    let duid = match existing {
        Some(c) if !c.duid.is_empty() => c.duid,
        _ => kairo_client::psn::generate_client_duid()?,
    };
    let url = kairo_client::psn::psn_login_url(&duid);
    println!("PSN Remote Play login");
    println!("1. Open this URL in a browser and sign in to your PSN account:\n");
    println!("{url}\n");
    println!("2. After the page shows \"redirect\", copy the full URL from the address bar.\n");
    if open {
        open_in_browser(&url);
    }
    let redirect_url = match redirect {
        Some(r) => r,
        None => {
            eprint!("Paste the redirect URL: ");
            std::io::stderr().flush()?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            line.trim().to_string()
        }
    };
    if redirect_url.is_empty() {
        return Err("no redirect URL provided".into());
    }
    println!("Exchanging authorization code for PSN tokens ...");
    let creds = kairo_client::psn::login_with_redirect(&redirect_url, &duid)?;
    save_psn_credentials(&save, &creds)?;
    println!("PSN login successful.");
    println!("  DUID:       {}", creds.duid);
    println!("  Account-ID: {}", creds.account_id);
    println!("  Saved to:   {}", save.display());
    println!();
    println!("Next steps:");
    println!("  1. Register the console locally with the 8-digit PIN shown under");
    println!("     PS5: Settings -> System -> Remote Play -> Link Device");
    println!("     PS4: Settings -> Remote Play Connection Settings -> Add Device");
    println!(
        "     kairo register <console-ip> --pin <8 digits> --account-id {} --save kairo.json",
        creds.account_id
    );
    println!("  2. Connect over the internet with:");
    println!("     kairo psn-devices --config {}", save.display());
    println!(
        "     kairo stream --config kairo.json --psn-config {} --duid <console-duid> --decode",
        save.display()
    );
    Ok(())
}

fn cmd_psn_devices(config: PathBuf, console_type: &str) -> Result<(), Box<dyn std::error::Error>> {
    let console_type = parse_psn_console_type(console_type)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    let creds = load_psn_credentials(&config)?;
    let mut client = kairo_client::psn::PsnClient::new(creds);
    client.refresh_if_needed();
    let devices = client.list_devices(console_type)?;
    if devices.is_empty() {
        println!("No consoles found for this PSN account.");
        return Ok(());
    }
    println!(
        "{} console(s) for PSN account {}:",
        devices.len(),
        client.creds.account_id
    );
    for (i, d) in devices.iter().enumerate() {
        println!(
            "  [{}] {}  duid={}  remotePlay={}",
            i,
            d.name,
            d.duid,
            if d.remote_play_enabled {
                "enabled"
            } else {
                "disabled"
            }
        );
    }
    // Persist a refreshed token if needed.
    save_psn_credentials(&config, &client.creds)?;
    Ok(())
}

struct StreamArgs {
    host: Option<String>,
    config: Option<PathBuf>,
    regist_key: Option<String>,
    morning: Option<String>,
    target: Option<String>,
    resolution: String,
    fps: u32,
    bitrate: Option<u32>,
    codec: String,
    pin: Option<String>,
    duration: u64,
    max_frames: Option<u64>,
    decode: bool,
    dump: Option<PathBuf>,
    stats_interval: u64,
    no_dualsense: bool,
    no_keyboard: bool,
    psn_config: Option<PathBuf>,
    duid: Option<String>,
    psn_console: Option<String>,
    input_test: bool,
    gamepad: bool,
    output: String,
    framegen: String,
}

fn resolution_preset(name: &str) -> Result<(u32, u32, u32), String> {
    match name.to_ascii_lowercase().as_str() {
        "360p" => Ok((640, 360, 2000)),
        "540p" => Ok((960, 540, 6000)),
        "720p" => Ok((1280, 720, 10000)),
        "1080p" => Ok((1920, 1080, 15000)),
        other => Err(format!(
            "unknown resolution '{other}' (use 360p, 540p, 720p, 1080p)"
        )),
    }
}

fn prompt_pin(incorrect: bool) -> Result<String, Box<dyn std::error::Error>> {
    if incorrect {
        eprintln!("The PIN was incorrect. Please try again.");
    }
    eprint!("Enter the 8-digit PIN shown on the console: ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    let stdin = std::io::stdin();
    let _interactive = stdin.is_terminal();
    let n = stdin.read_line(&mut line)?;
    if n == 0 {
        return Err("no PIN provided on stdin".into());
    }
    Ok(line.trim().to_string())
}

fn cmd_stream(args: StreamArgs) -> Result<(), Box<dyn std::error::Error>> {
    let _ = args.no_keyboard; // kept for CLI compatibility; protocol keyboard is always off
    let creds = match &args.config {
        Some(path) => Some(load_credentials(path)?),
        None => None,
    };
    let psn_mode = args.psn_config.is_some();
    let host = match (&args.host, &creds) {
        (Some(h), _) => h.clone(),
        (None, Some(c)) => c.host.clone(),
        (None, None) if psn_mode => String::new(),
        (None, None) => return Err("stream needs a host argument or --config".into()),
    };
    let (regist_key, morning, mut target) = match (&creds, &args.regist_key, &args.morning) {
        (Some(c), None, None) => (c.rp_regist_key, c.rp_key, c.target),
        (_, Some(k), Some(m)) => (
            parse_hex16(k, "regist key")?,
            parse_hex16(m, "morning")?,
            Target::Ps4_10,
        ),
        // PSN remote play auto-registers over the punched RUDP channel and
        // receives fresh console keys in the registration response, so no
        // local kairo.json / regist keys are required.
        (None, None, None) if psn_mode => ([0u8; 16], [0u8; 16], Target::Ps5_1),
        _ => return Err("stream needs --config, or both --regist-key and --morning".into()),
    };
    if let Some(t) = &args.target {
        target = parse_target(t).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    }

    let (width, height, default_bitrate) = resolution_preset(&args.resolution)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    let codec = match args.codec.to_ascii_lowercase().as_str() {
        "h264" | "avc" => Codec::H264,
        "h265" | "hevc" => Codec::H265,
        other => return Err(format!("unknown codec '{other}'").into()),
    };
    // H.265 decoding is handled by the FFmpeg backend (enabled for this CLI).
    let profile = VideoProfile {
        width,
        height,
        max_fps: args.fps,
        bitrate: args.bitrate.unwrap_or(default_bitrate),
        codec,
    };
    let output_resolution = match args.output.to_ascii_lowercase().as_str() {
        "native" | "source" => OutputResolution::Native,
        "1080p" | "hd" => OutputResolution::Hd1080,
        "1440p" | "qhd" => OutputResolution::Qhd1440,
        "4k" | "2160p" | "uhd" => OutputResolution::Uhd4k,
        other => {
            return Err(format!("unknown output '{other}' (use native, 1080p, 1440p, 4k)").into());
        }
    };
    let framegen_mode = FrameGenMode::parse(&args.framegen).ok_or_else(|| {
        format!(
            "unknown framegen '{}' (use off, blend, motion)",
            args.framegen
        )
    })?;

    let cfg = ConnectConfig {
        host: host.clone(),
        target,
        regist_key,
        morning,
        video_profile: profile,
        enable_dualsense: target.is_ps5() && !args.no_dualsense,
        // CTRL 0x0d (KEYBOARD_ENABLE) makes the PS5 treat it as an early
        // switch-to-stream request and crash Remote Play (0x80108b15), so the
        // protocol-level keyboard channel is always disabled. Local keyboard
        // and gamepad input use feedback packets instead.
        enable_keyboard: false,
        enable_idr_on_fec_failure: true,
        mtu: 1454,
        rtt_ms: 1,
        connect_timeout: Duration::from_secs(5),
        psn: None,
    };
    let mut cfg = cfg;
    if let Some(psn_path) = &args.psn_config {
        let mut psn_creds = load_psn_credentials(psn_path)?;
        let console_type = if target.is_ps5() {
            kairo_client::psn::PsnConsoleType::Ps5
        } else {
            kairo_client::psn::PsnConsoleType::Ps4
        };
        let console_duid = match &args.duid {
            Some(d) => d.trim().to_ascii_lowercase(),
            None => {
                let mut client = kairo_client::psn::PsnClient::new(psn_creds.clone());
                client.refresh_if_needed();
                let devices = client.list_devices(console_type)?;
                psn_creds = client.creds.clone();
                save_psn_credentials(psn_path, &psn_creds)?;
                let selected = match &args.psn_console {
                    Some(sel) => {
                        if let Ok(idx) = sel.parse::<usize>() {
                            devices.get(idx).cloned()
                        } else {
                            devices
                                .iter()
                                .find(|d| d.name.to_lowercase().contains(&sel.to_lowercase()))
                                .cloned()
                        }
                    }
                    None => devices
                        .iter()
                        .find(|d| d.remote_play_enabled)
                        .cloned()
                        .or_else(|| devices.first().cloned()),
                };
                let Some(dev) = selected else {
                    return Err(
                        "no matching console in the PSN device list (use --duid <duid>)".into(),
                    );
                };
                println!("Selected PSN console: {} ({})", dev.name, dev.duid);
                dev.duid
            }
        };
        cfg.psn = Some(kairo_client::PsnConnectConfig {
            credentials: psn_creds,
            console_duid,
            console_type,
        });
    }

    if cfg.psn.is_some() {
        println!(
            "Connecting over PSN remote play as {} ({}), requesting {}x{}@{} {} kbit/s {} ...",
            target_name(target),
            if target.is_ps5() { "PS5" } else { "PS4" },
            width,
            height,
            args.fps,
            profile.bitrate,
            codec.name()
        );
    } else {
        println!(
            "Connecting to {host} as {} ({}), requesting {}x{}@{} {} kbit/s {} ...",
            target_name(target),
            if target.is_ps5() { "PS5" } else { "PS4" },
            width,
            height,
            args.fps,
            profile.bitrate,
            codec.name()
        );
    }

    let session = Session::connect(cfg)?;

    let gamepad_stop = Arc::new(AtomicBool::new(false));
    let mut gamepad_monitor: Option<Arc<kairo_client::gamepad::GamepadMonitor>> = None;
    if args.gamepad {
        let monitor = Arc::new(kairo_client::gamepad::GamepadMonitor::start());
        gamepad_monitor = Some(Arc::clone(&monitor));
        let cmd_tx = session.commands().clone();
        let stop = Arc::clone(&gamepad_stop);
        let monitor_thread = Arc::clone(&monitor);
        let _ = std::thread::Builder::new()
            .name("kairo-cli-gamepad".into())
            .spawn(move || {
                let mut last = ControllerState::idle();
                let mut was_connected = false;
                while !stop.load(Ordering::SeqCst) {
                    let snap = monitor_thread.snapshot();
                    if snap.connected != was_connected {
                        was_connected = snap.connected;
                        if was_connected {
                            println!("Gamepad connected: {}", snap.name);
                        } else {
                            println!("Gamepad disconnected");
                        }
                    }
                    if snap.state != last {
                        last = snap.state.clone();
                        let _ = cmd_tx.send(kairo_client::Command::ControllerState(last.clone()));
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            });
    }

    let mut dump_writer = match &args.dump {
        Some(path) => Some(BufWriter::new(File::create(path)?)),
        None => None,
    };
    let mut decoder: Option<Box<dyn kairo_media::VideoDecoder>> = None;

    let mut connected_at: Option<Instant> = None;
    let mut last_stats = Instant::now();
    let mut frames: u64 = 0;
    let mut frame_bytes: u64 = 0;
    let mut interval_frames: u64 = 0;
    let mut interval_bytes: u64 = 0;
    let mut frames_lost: u64 = 0;
    let mut fec_recovered: u64 = 0;
    let mut corrupt_reports: u64 = 0;
    let mut idr_requests: u64 = 0;
    let mut fec_failures: u64 = 0;
    let mut audio_frames: u64 = 0;
    let mut audio_concealed: u64 = 0;
    let mut audio_decoder: Option<kairo_media::audio::AudioDecoder> = None;
    let mut audio_decoded_packets: u64 = 0;
    let mut audio_decoded_samples: u64 = 0;
    let mut audio_peak: i16 = 0;
    let mut decoded_frames: u64 = 0;
    let mut decode_errors: u64 = 0;
    let mut decode_time = Duration::ZERO;
    let mut last_frame_size = (0u32, 0u32);
    let mut presented_size = (0u32, 0u32);
    let mut generated_frames: u64 = 0;
    let mut framegen_time = Duration::ZERO;
    let mut upscale_time = Duration::ZERO;
    let mut upscaler = kairo_media::Upscaler::new(OutputMode {
        resolution: output_resolution,
        filter: ScaleFilter::Lanczos3,
        framegen: framegen_mode,
    });
    let mut framegen = kairo_media::FrameGenerator::new(framegen_mode);
    let mut prev_frame: Option<kairo_media::VideoFrame> = None;
    let mut gpu_time = Duration::ZERO;
    #[cfg(target_os = "macos")]
    let mut gpu_active = false;
    #[cfg(not(target_os = "macos"))]
    let gpu_active = false;
    #[cfg(target_os = "macos")]
    let mut gpu_processor = if args.decode
        && (output_resolution != OutputResolution::Native || framegen_mode.is_enabled())
        && std::env::var("KAIRO_GPU").map(|v| v != "0").unwrap_or(true)
    {
        match kairo_media::MetalVideoProcessor::new() {
            Ok(processor) => {
                eprintln!("GPU pipeline: Metal ({})", processor.device_name());
                gpu_active = true;
                Some(processor)
            }
            Err(e) => {
                eprintln!("warning: Metal GPU pipeline unavailable ({e}); using CPU path");
                None
            }
        }
    } else {
        None
    };
    let mut pin_attempts = 0u32;
    let mut stopping = false;
    let mut input_test_stage = 0u8;

    while let Some(event) = session.recv() {
        match event {
            Event::PinRequest { incorrect } => {
                if stopping {
                    continue;
                }
                let pin = if let Some(pin) = &args.pin {
                    if incorrect || pin_attempts > 0 {
                        eprintln!("The PIN was rejected by the console.");
                        session.stop();
                        stopping = true;
                        continue;
                    }
                    pin.clone()
                } else {
                    match prompt_pin(incorrect) {
                        Ok(p) => p,
                        Err(e) => {
                            eprintln!("{e}");
                            session.stop();
                            stopping = true;
                            continue;
                        }
                    }
                };
                pin_attempts += 1;
                eprintln!("Sending PIN ...");
                session.send_pin(pin);
            }
            Event::Connected {
                session_id,
                video_profiles,
                audio_header,
            } => {
                connected_at = Some(Instant::now());
                last_stats = Instant::now();
                println!("Connected! session id: {session_id}");
                println!(
                    "  video profiles: {}",
                    video_profiles
                        .iter()
                        .map(|p| format!(
                            "{}x{} ({} byte header)",
                            p.width,
                            p.height,
                            p.header.len()
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                println!(
                    "  audio: {} ch, {} bit, {} Hz, frame size {}",
                    audio_header.channels,
                    audio_header.bits,
                    audio_header.rate,
                    audio_header.frame_size
                );
                match kairo_media::audio::AudioDecoder::new(
                    audio_header.rate,
                    audio_header.channels,
                ) {
                    Ok(d) => audio_decoder = Some(d),
                    Err(e) => eprintln!("warning: Opus decoder unavailable: {e}"),
                }
                if args.decode {
                    match kairo_media::default_decoder(codec) {
                        Ok(d) => decoder = Some(d),
                        Err(e) => {
                            eprintln!("warning: decoder unavailable: {e}");
                        }
                    }
                }
            }
            Event::Video(v) => match v {
                VideoEvent::ProfileSwitched {
                    profile_index,
                    header,
                } => {
                    println!(
                        "Video profile switched to #{profile_index} ({} byte SPS/PPS header)",
                        header.len()
                    );
                    if let Some(w) = dump_writer.as_mut() {
                        w.write_all(&header)?;
                    }
                    if let Some(d) = decoder.as_mut() {
                        d.reset();
                        let _ = d.decode(&header);
                    }
                }
                VideoEvent::Frame {
                    frame_index,
                    data,
                    fec_recovered: recovered,
                    frames_lost: lost,
                } => {
                    frames += 1;
                    interval_frames += 1;
                    frame_bytes += data.len() as u64;
                    interval_bytes += data.len() as u64;
                    frames_lost += lost.max(0) as u64;
                    if recovered {
                        fec_recovered += 1;
                    }
                    if let Some(w) = dump_writer.as_mut() {
                        w.write_all(&data)?;
                    }
                    if let Some(d) = decoder.as_mut() {
                        let t = Instant::now();
                        match d.decode(&data) {
                            Ok(Some(frame)) => {
                                decoded_frames += 1;
                                last_frame_size = (frame.width, frame.height);
                                let mut used_gpu = false;
                                #[cfg(target_os = "macos")]
                                if let Some(processor) = gpu_processor.as_mut() {
                                    let mode = OutputMode {
                                        resolution: output_resolution,
                                        filter: ScaleFilter::Lanczos3,
                                        framegen: framegen_mode,
                                    };
                                    let t_gpu = Instant::now();
                                    match processor.process(&frame, mode) {
                                        Ok(frames) => {
                                            gpu_time += t_gpu.elapsed();
                                            for presented in frames {
                                                if presented.generated {
                                                    generated_frames += 1;
                                                }
                                                presented_size =
                                                    (presented.width, presented.height);
                                            }
                                            used_gpu = true;
                                        }
                                        Err(e) => {
                                            eprintln!(
                                                "GPU process error: {e}; falling back to CPU"
                                            );
                                            gpu_processor = None;
                                            gpu_active = false;
                                        }
                                    }
                                }
                                if !used_gpu {
                                    if framegen_mode.is_enabled()
                                        && let Some(prev) = prev_frame.as_ref()
                                    {
                                        let t_fg = Instant::now();
                                        if let Ok(Some(mid)) = framegen.generate(prev, &frame) {
                                            framegen_time += t_fg.elapsed();
                                            generated_frames += 1;
                                            let t_up = Instant::now();
                                            let _ = upscaler.upscale(&mid);
                                            upscale_time += t_up.elapsed();
                                        }
                                    }
                                    let t_up = Instant::now();
                                    let presented = upscaler.upscale(&frame);
                                    upscale_time += t_up.elapsed();
                                    presented_size = match presented {
                                        Some(Ok(p)) => (p.width, p.height),
                                        _ => last_frame_size,
                                    };
                                    if framegen_mode.is_enabled() {
                                        prev_frame = Some(frame);
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                decode_errors += 1;
                                if decode_errors <= 5 {
                                    eprintln!("decode error at frame {frame_index}: {e}");
                                }
                            }
                        }
                        decode_time += t.elapsed();
                    }
                    if let Some(max) = args.max_frames
                        && frames >= max
                        && !stopping
                    {
                        stopping = true;
                        session.stop();
                    }
                }
                VideoEvent::CorruptFrames { .. } => corrupt_reports += 1,
                VideoEvent::RequestIdr { .. } => idr_requests += 1,
                VideoEvent::FecFailure { .. } => fec_failures += 1,
            },
            Event::Audio(a) => match a {
                AudioEvent::Frame { data, .. } => {
                    audio_frames += 1;
                    if let Some(dec) = audio_decoder.as_mut() {
                        match dec.decode_vec(&data) {
                            Ok(pcm) => {
                                audio_decoded_packets += 1;
                                audio_decoded_samples +=
                                    (pcm.len() / dec.channels() as usize) as u64;
                                for s in &pcm {
                                    audio_peak = audio_peak.max(s.abs());
                                }
                            }
                            Err(e) => {
                                if audio_decoded_packets < 3 {
                                    eprintln!("audio decode error: {e}");
                                }
                            }
                        }
                    }
                }
                AudioEvent::Conceal { .. } => audio_concealed += 1,
            },
            Event::Haptics { .. } => {}
            Event::Rumble { left, right, .. } => {
                log::debug!("rumble left={left} right={right}");
                if let Some(monitor) = &gamepad_monitor {
                    monitor.set_rumble(left, right);
                }
            }
            Event::TriggerEffects(effects) => {
                log::debug!(
                    "adaptive trigger effects: left type {:#x} right type {:#x}",
                    effects.type_left,
                    effects.type_right
                );
            }
            Event::ConnectionQuality(q) => {
                println!(
                    "Connection quality: target_bitrate={:?} kbit/s rtt={:?} ms loss={:?}",
                    q.target_bitrate, q.rtt, q.loss
                );
            }
            Event::Disconnected { reason } => {
                println!("Disconnected: {reason}");
                break;
            }
        }

        // Periodic statistics + duration limit.
        if let Some(start) = connected_at {
            let now = Instant::now();
            let elapsed_total = now.duration_since(start);
            if args.input_test && !stopping {
                let secs = elapsed_total.as_secs_f64();
                if input_test_stage == 0 && secs >= 2.0 {
                    let mut state = ControllerState::idle();
                    state.set_pressed(Button::Ps, true);
                    session.set_controller_state(state);
                    println!("input-test: PS pressed");
                    input_test_stage = 1;
                } else if input_test_stage == 1 && secs >= 2.4 {
                    session.set_controller_state(ControllerState::idle());
                    println!("input-test: PS released");
                    input_test_stage = 2;
                } else if input_test_stage == 2 && secs >= 5.0 {
                    let mut state = ControllerState::idle();
                    state.set_pressed(Button::Ps, true);
                    session.set_controller_state(state);
                    println!("input-test: PS pressed (2)");
                    input_test_stage = 3;
                } else if input_test_stage == 3 && secs >= 5.4 {
                    session.set_controller_state(ControllerState::idle());
                    println!("input-test: PS released (2)");
                    input_test_stage = 4;
                }
            }
            if !stopping && args.duration > 0 && elapsed_total >= Duration::from_secs(args.duration)
            {
                stopping = true;
                session.stop();
            }
            let interval = Duration::from_secs(args.stats_interval.max(1));
            if now.duration_since(last_stats) >= interval && !stopping {
                let dt = now.duration_since(last_stats).as_secs_f64();
                let fps = interval_frames as f64 / dt;
                let mbps = interval_bytes as f64 * 8.0 / dt / 1_000_000.0;
                let mut line = format!(
                    "[{:6.1}s] {:.1} fps, {:.2} Mbit/s, frames={} lost={} fec={} audio={}/{}",
                    elapsed_total.as_secs_f64(),
                    fps,
                    mbps,
                    frames,
                    frames_lost,
                    fec_recovered,
                    audio_frames,
                    audio_concealed
                );
                if args.decode {
                    let avg_ms = if decoded_frames > 0 {
                        decode_time.as_secs_f64() * 1000.0 / decoded_frames as f64
                    } else {
                        0.0
                    };
                    line.push_str(&format!(
                        ", decoded={} err={} avg={:.2}ms {}x{}",
                        decoded_frames, decode_errors, avg_ms, last_frame_size.0, last_frame_size.1
                    ));
                    if output_resolution != OutputResolution::Native || framegen_mode.is_enabled() {
                        let avg_up = if decoded_frames > 0 {
                            upscale_time.as_secs_f64() * 1000.0 / decoded_frames as f64
                        } else {
                            0.0
                        };
                        let avg_fg = if generated_frames > 0 {
                            framegen_time.as_secs_f64() * 1000.0 / generated_frames as f64
                        } else {
                            0.0
                        };
                        if gpu_active {
                            let avg_gpu = if decoded_frames > 0 {
                                gpu_time.as_secs_f64() * 1000.0 / decoded_frames as f64
                            } else {
                                0.0
                            };
                            line.push_str(&format!(
                                ", out={}x{} gen={} gpu={:.2}ms",
                                presented_size.0, presented_size.1, generated_frames, avg_gpu
                            ));
                        } else {
                            line.push_str(&format!(
                                ", out={}x{} gen={} fg={:.2}ms up={:.2}ms",
                                presented_size.0,
                                presented_size.1,
                                generated_frames,
                                avg_fg,
                                avg_up
                            ));
                        }
                    }
                }
                println!("{line}");
                last_stats = now;
                interval_frames = 0;
                interval_bytes = 0;
            }
        }
    }

    if let Some(w) = dump_writer.as_mut() {
        w.flush()?;
    }
    gamepad_stop.store(true, Ordering::SeqCst);
    if let Some(monitor) = &gamepad_monitor {
        monitor.set_rumble(0, 0);
    }
    println!("--- summary ---");
    println!(
        "frames received: {frames} ({:.2} MiB)",
        frame_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "frames lost: {frames_lost}, FEC recovered frames: {fec_recovered}, FEC failures: {fec_failures}"
    );
    println!("corrupt-frame reports: {corrupt_reports}, IDR requests: {idr_requests}");
    println!(
        "audio frames: {audio_frames} (concealed {audio_concealed}), decoded: {audio_decoded_packets} packets / {audio_decoded_samples} samples per channel, peak {audio_peak}"
    );
    if args.decode {
        let avg_ms = if decoded_frames > 0 {
            decode_time.as_secs_f64() * 1000.0 / decoded_frames as f64
        } else {
            0.0
        };
        println!(
            "decoded frames: {decoded_frames}, decode errors: {decode_errors}, avg decode: {avg_ms:.2} ms"
        );
    }
    if let Some(start) = connected_at {
        let total = start.elapsed().as_secs_f64();
        println!(
            "average rate: {:.1} fps, {:.2} Mbit/s over {:.1}s",
            frames as f64 / total.max(0.001),
            frame_bytes as f64 * 8.0 / total.max(0.001) / 1_000_000.0,
            total
        );
        Ok(())
    } else {
        Err("never connected".into())
    }
}
