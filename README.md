<div align="center">
  <img src="docs/assets/kairo-featured.svg" alt="Kairo — PlayStation Remote Play in Rust" width="100%" />
</div>

<p align="center">
  <strong>PlayStation Remote Play for PS4 and PS5 — written from scratch in Rust, with a native GPUI desktop app.</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-2024%20%C2%B7%201.85%2B-orange?style=flat-square&logo=rust" alt="Rust 2024, 1.85+" />
  <img src="https://img.shields.io/badge/license-AGPL--3.0--or-later-blue?style=flat-square" alt="License: AGPL-3.0-or-later" />
  <img src="https://img.shields.io/badge/tests-138%20workspace-brightgreen?style=flat-square" alt="Tests: 138 workspace" />
  <img src="https://img.shields.io/badge/PS5%20over%20PSN-verified-brightgreen?style=flat-square" alt="PS5 over PSN verified" />
</p>

Kairo is a low-latency PS4/PS5 Remote Play client and protocol implementation in Rust. It targets 1080p60 H.264 streaming with optional 4K 120 Hz presentation (upscaling + frame generation), supports LAN and PSN remote play, and includes a `kairo` CLI, a `kairo-desktop` GPUI app styled after the iPad PS Remote Play app, and an in-process mock PS4 for demos and tests.

> [!NOTE]
> **Verified against a physical PS5 over PSN** (2026-12-27): hole punching, Senkusha, Takion/BANG, 1920×1080 H.264 video (467/467 frames), Opus audio (793/793 frames) and PS-button input. LAN/PS4 paths, audible `cpal` playout, physical gamepads and real-PS5 4K120 are still being validated. See the [feature status matrix](docs/status.md) and the [device testing guide](docs/device-testing.md).

## Technology Stack

- **Rust 1.85+ (edition 2024)**, Cargo workspace
- **GPUI 0.3** desktop UI (X11/Wayland on Linux, macOS, Windows)
- **Media:** FFmpeg (`ffmpeg-next`) H.264/H.265 with VAAPI/CUDA/VDPAU/D3D11VA/DXVA2/VideoToolbox, OpenH264 fallback, `opus1` Opus decode, `cpal` audio output, `fast_image_resize` CPU upscaling, macOS Metal compute pipeline for GPU upscaling/frame generation
- **Protocol/crypto:** RustCrypto (`aes`, `aes-gcm`, `k256`), `ureq`/`rustls`, `tungstenite`, `gilrs`, `clap`, `crossbeam-channel`

## Architecture

```text
kairo-core ──┬── kairo-crypto ──┐
             ├── kairo-media ───┼── kairo-protocol ── kairo-client ──┬── kairo-gpui ── kairo-desktop
             └──────────────────┘                                  ├── kairo-cli
                                                                   └── kairo-mock
```

`kairo-protocol` is synchronous and transport-agnostic; `kairo-client` owns all I/O and threading (session manager, CTRL thread, UDP stream thread, Senkusha probe, PSN hole-punch/RUDP flow). `kairo-media` and the UI consume decoded frames and events. Full threading, PSN flow and latency budget: [docs/architecture.md](docs/architecture.md); wire protocol: [docs/protocol.md](docs/protocol.md).

## Getting Started

**Prerequisites:** Rust 1.85+; on Linux install FFmpeg, ALSA, udev, clang and GPUI libraries:

```bash
sudo apt install libavcodec-dev libavutil-dev libavformat-dev libswscale-dev \
    libasound2-dev libudev-dev clang libclang-dev \
    libxkbcommon-dev libwayland-dev libx11-dev libfontconfig-dev libfreetype-dev
```

Build and try it without a console:

```bash
cargo build -p kairo-cli -p kairo-desktop

# Terminal 1: mock PS4 console
cargo run -p kairo-cli -- mock-console --frames 0

# Terminal 2: stream, decode video/audio and print stats
cargo run -p kairo-cli -- stream 127.0.0.1 \
    --regist-key 11111111111111111111111111111111 \
    --morning    22222222222222222222222222222222 \
    --pin 12345678 --decode

# Desktop app against the mock console
cargo run -p kairo-desktop -- --demo
```

**Real console (LAN):**

```bash
kairo discover --ps5
kairo register <console-ip> --pin <8-digit-pin> --target ps5 \
    --account-id "<base64 8-byte PSN account id>" --save kairo.json
kairo stream --config kairo.json --decode
```

**PSN remote play** (no LAN needed; auto-registers over RUDP):

```bash
kairo psn login --save psn.json --open
kairo psn devices --config psn.json
kairo psn stream --decode
kairo psn stream --duid <console-duid> --decode
kairo psn stream --psn-console "Living Room" --decode
```

`kairo psn stream` defaults to `--psn-config psn.json`. In the desktop app use **PSN Remote Play → Log in to PSN**, or pass `--psn-config psn.json [--duid <duid>]`. Stream Settings switches Native / 1440p / 4K 120 Hz, filter, frame generation, HUD and touch overlay; see [docs/DESIGN.md](docs/DESIGN.md).

## Project Structure

```text
crates/kairo-core       Shared types, sequence arithmetic, errors
crates/kairo-crypto     RPCrypt, GKCrypt, ECDH, Cauchy Reed-Solomon FEC
crates/kairo-protocol   Discovery, session, registration, CTRL, Takion, receivers, feedback, RUDP
crates/kairo-client     Threaded session manager, stream/CTRL threads, Senkusha, PSN/STUN/UPnP
crates/kairo-media      Video/audio decode, audio output, upscaling, frame generation, Metal pipeline
crates/kairo-mock       In-process mock PS4 console
crates/kairo-gpui       GPUI views, iPad design system, touch overlay, gamepad input
apps/kairo-cli          kairo command-line tool
apps/kairo-desktop      kairo-desktop GPUI application
docs/                   Architecture, protocol, design, status, device testing, screenshots, demos
```

## Key Features

- **Protocol from scratch** — discovery/wake-up, PIN registration, encrypted CTRL, Senkusha MTU/RTT probe, Takion/BIG/BANG/STREAMINFO, GKCrypt AV packets, FEC recovery, reorder queue, IDR requests, heartbeats, feedback history.
- **PSN remote play** — OAuth login, device list, push WebSocket, session create/start/wake, OFFER/ACCEPT, UPnP/STUN NAT traversal, 88-byte hole punching, RUDP registration/session-init/CTRL, console PIN relay.
- **Media** — FFmpeg H.264/H.265 with hardware acceleration, OpenH264 fallback, `opus1` decode + `cpal` output, CPU/Metal 4K upscaling, Blend/Motion frame generation to 120 Hz, zero-copy NV12 `CVPixelBuffer` presentation on macOS.
- **Input** — keyboard mapping, `gilrs` gamepads + rumble (`--gamepad` in CLI too), haptic-to-rumble fallback, adaptive-trigger parsing, touch-controller overlay using the Zacksly PS5 outline assets.
- **Desktop UI** — iPad PS Remote Play look (white pill CTAs, iOS blue, HarmonyOS Sans), PSN login/device screens, centered Stream Settings modal, performance HUD in the top bar, demo mode.
- **Demos & screenshots** — recordings in [docs/demos](docs/demos/README.md), screenshots in [docs/screenshots](docs/screenshots/).

## Development Workflow

```bash
cargo fmt --all
cargo clippy --workspace --all-targets
cargo test -p kairo-core -p kairo-crypto -p kairo-protocol -p kairo-client \
    -p kairo-media -p kairo-mock -p kairo-cli
cargo test -p kairo-media --features ffmpeg
cargo test -p kairo-gpui --lib
```

Keep changes focused, run fmt/clippy/tests before pushing, and put hardware findings or protocol notes in `docs/`. Never commit `psn.json`, `kairo.json`, `kairo.toml`, captures or logs (they are gitignored).

## Coding Standards

- Rust 2024 formatting (`cargo fmt`) and warning-free `cargo clippy --workspace --all-targets`.
- Protocol constants and algorithms follow the chiaki-ng reference; keep `kairo-protocol` synchronous and I/O-free.
- Redact credentials/keys from logs and `Debug` output; log under `kairo::*` targets.
- UI changes follow the tokens in [docs/DESIGN.md](docs/DESIGN.md); update screenshots with `scripts/gui-demo.sh` when visuals change.

## Testing

138 workspace tests cover crypto vectors from chiaki-ng, 64 FEC frames, 24 encrypted AV packets, protocol codecs, Senkusha, RUDP, PSN/STUN/UPnP, Opus/audio ring buffer, FFmpeg H.264/H.265, upscaling, frame generation, Metal (macOS) and a full mock-console session. The desktop app is verified under Xvfb; physical PS5-over-PSN results are in [docs/status.md](docs/status.md).

## Contributing

Issues and pull requests are welcome. Include reproduction steps, logs (`RUST_LOG=info,kairo=debug`) and, for protocol issues, whether the mock console reproduces it. Do not post live tokens, keys, DUIDs or captures publicly. See [docs/device-testing.md](docs/device-testing.md) for hardware test guidance.

## License

**AGPL-3.0-or-later** — see [LICENSE](LICENSE). Protocol work references [chiaki-ng](https://github.com/chiaki-ng/chiaki-ng). Touch overlay controls use [PS5 Button Icons and Controls](https://zacksly.itch.io/ps5-button-icons-and-controls) by Zacksly (CC BY 3.0; modifications noted in [`crates/kairo-gpui/assets/overlay/ATTRIBUTION.txt`](crates/kairo-gpui/assets/overlay/ATTRIBUTION.txt)). "PlayStation", "PS4" and "PS5" are Sony Interactive Entertainment trademarks; this project is not affiliated with or endorsed by Sony.
