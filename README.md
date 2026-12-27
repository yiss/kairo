<div align="center">
  <img src="docs/assets/kairo-logo.svg" alt="Kairo" width="560" />
</div>

<p align="center">
  <strong>PlayStation Remote Play for PS4 and PS5 — implemented from scratch in Rust, with a native GPUI desktop app that looks and feels like the iPad app.</strong>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-2024%20%C2%B7%201.85%2B-orange?style=flat-square&logo=rust" alt="Rust 2024, 1.85+" />
  <img src="https://img.shields.io/badge/license-AGPL--3.0--or-later-blue?style=flat-square" alt="License: AGPL-3.0-or-later" />
  <img src="https://img.shields.io/badge/platform-Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-lightgrey?style=flat-square" alt="Platforms: Linux, macOS, Windows" />
  <img src="https://img.shields.io/badge/tests-127%20workspace%20%2B%201%20GPUI-brightgreen?style=flat-square" alt="Tests: 127 workspace + 1 GPUI" />
  <img src="https://img.shields.io/badge/status-hardware%20bring--up-yellow?style=flat-square" alt="Status: hardware bring-up" />
</p>

<p align="center">
  <a href="#highlights">Highlights</a> •
  <a href="#quick-start">Quick start</a> •
  <a href="#ps4--ps5-usage">PS4 / PS5 usage</a> •
  <a href="#psn-remote-play">PSN remote play</a> •
  <a href="#desktop-app">Desktop app</a> •
  <a href="#workspace">Workspace</a> •
  <a href="#status--roadmap">Status &amp; roadmap</a>
</p>

![Kairo streaming from the mock console with the touch controller overlay](docs/screenshots/stream-native.png)

> [!WARNING]
> **Early-stage project / hardware bring-up.** The protocol core is tested against real console packet vectors from [chiaki-ng](https://github.com/chiaki-ng/chiaki-ng) and an in-process mock console, and the desktop UI is verified under Xvfb. It has **not yet been validated against physical PS4/PS5 hardware, real GPUs/audio devices/gamepads, or a live PSN account**. See [docs/status.md](docs/status.md) and the [device testing checklist](docs/device-testing.md).

## Highlights

- **Low-latency streaming** — targets 1080p60 H.264 with a single-threaded UDP hot path, a 16 ms video reorder window, immediate IDR requests on FEC failure, and no fixed video playout delay.
- **PS4 + PS5 protocol from scratch** — discovery, wake-up, PIN registration, encrypted CTRL channel, Senkusha MTU/RTT probing, Takion handshake, FEC frame recovery, audio/video receivers, feedback state and history tail resends.
- **PSN remote play** — OAuth redirect login, PSN device list, push-notification WebSocket, session create/start/wake-up, OFFER/ACCEPT candidate exchange, UPnP IGD port mapping, STUN allocation probing and port guessing, 88-byte UDP hole punching, SCE RUDP control/data channels, then Senkusha and streaming over the punched socket.
- **Real media pipeline** — FFmpeg H.264/H.265 decode with VAAPI/CUDA/VDPAU/D3D11VA/DXVA2/VideoToolbox hardware acceleration, OpenH264 fallback, pure-Rust Opus decode (`opus1`), `cpal` audio output with a bounded jitter buffer, and CPU 4K upscaling (Bilinear/Bicubic/Lanczos3) with 120 Hz presentation pacing.
- **Input** — keyboard mapping, `gilrs` physical gamepads (DualSense/DualShock/XInput, rumble via force feedback), and an interactive touch-controller overlay built from the actual [Zacksly PS5 outline assets](https://zacksly.itch.io/ps5-button-icons-and-controls).
- **Native GPUI desktop app** — iPad PS Remote Play visual language (white pill CTAs, iOS blue links, dark cards, HarmonyOS Sans, Stream Settings modal), PSN login/device screens, centered performance HUD, and a full mock-console demo mode.
- **Testable without a console** — 127 workspace tests + 1 GPUI test, chiaki-derived crypto/FEC/AV vectors, loopback RUDP/STUN tests, and an in-process mock PS4 that streams a generated sunset scene.

## Quick start

### Prerequisites

- **Rust 1.85+** with the stable toolchain (edition 2024).
- **Linux** system libraries for FFmpeg, audio, gamepads and GPUI:

  ```bash
  sudo apt install libavcodec-dev libavutil-dev libavformat-dev libswscale-dev \
      libasound2-dev libudev-dev clang libclang-dev \
      libxkbcommon-dev libwayland-dev libx11-dev libfontconfig-dev libfreetype-dev
  ```

  A Wayland or X11 session with Vulkan is required for the desktop app. If fontconfig development files are missing, build with `RUST_FONTCONFIG_DLOPEN=1` so fontconfig is loaded at runtime.
- **macOS / Windows**: standard platform SDKs are sufficient.

> [!NOTE]
> Without FFmpeg, remove the `ffmpeg` feature from `kairo-gpui`/`kairo-cli`'s `kairo-media` dependency to fall back to the bundled OpenH264 decoder (H.264 only).

### Build and test

```bash
# CLI + desktop app
cargo build -p kairo-cli -p kairo-desktop

# Core workspace tests (no GUI toolchain needed)
cargo test -p kairo-core -p kairo-crypto -p kairo-protocol -p kairo-client \
    -p kairo-media -p kairo-mock -p kairo-cli

# FFmpeg H.264/H.265 decode tests
cargo test -p kairo-media --features ffmpeg

# GPUI gamepad/input test
cargo test -p kairo-gpui --lib
```

### Try it without a console

Terminal 1 starts the built-in mock PS4:

```bash
cargo run -p kairo-cli -- mock-console --frames 0
```

Terminal 2 connects, decodes video + Opus audio, and prints live statistics:

```bash
cargo run -p kairo-cli -- stream 127.0.0.1 \
    --regist-key 11111111111111111111111111111111 \
    --morning    22222222222222222222222222222222 \
    --pin 12345678 --decode
```

Or launch the desktop app against the mock console:

```bash
cargo run -p kairo-desktop -- --demo
# --auto-connect skips the home screen; --ask-pin shows the PIN dialog
```

## PS4 / PS5 usage

Enable Remote Play on the console first (PS5: *Settings → System → Remote Play*; PS4: *Settings → Remote Play Connection Settings*).

```bash
# 1. Find consoles on the local network (UDP broadcast on 987/9302)
kairo discover            # PS4
kairo discover --ps5      # PS5

# 2. Pair once with the 8-digit PIN shown on screen
kairo register 192.168.1.50 --pin 12345678 \
    --account-id "<base64 8-byte PSN account id>" --save kairo.json

# 3. Stream 1080p60 and decode (answer the console login PIN prompt)
kairo stream --config kairo.json --decode
kairo stream --config kairo.json --codec h265 --decode   # PS5

# 4. Wake a console from rest mode
kairo wakeup 192.168.1.50 --config kairo.json
```

> [!IMPORTANT]
> PS4 firmware ≥ 10 and PS5 require the **8-byte PSN account id** (base64). `kairo psn-login` prints it as `Account-ID`. Pre-10 PS4 accepts `--online-id` instead. Registration is local and only needs to be done once.

`kairo stream` also supports `--resolution 360p|540p|720p|1080p`, `--fps 30|60`, `--bitrate`, `--pin`, `--duration`, `--max-frames`, `--dump`, `--no-dualsense` and `--no-keyboard`.

## PSN remote play

Play over the internet through PSN hole punching and SCE RUDP:

```bash
# 1. Log in via the PSN OAuth redirect URL; saves tokens, DUID and account id
kairo psn-login --save psn.json --open

# 2. List consoles linked to your PSN account
kairo psn-devices --config psn.json

# 3. Stream over PSN — Kairo auto-registers the console over the punched RUDP
#    channel and receives fresh console keys, so no local kairo.json is needed
kairo stream --psn-config psn.json --decode
kairo stream --psn-config psn.json --duid <console-duid> --decode
kairo stream --psn-config psn.json --psn-console "Living Room" --decode
```

> [!NOTE]
> If PSN auto-registration is blocked (for example a 4-digit console PIN on your PSN account), register the console locally once with the 8-digit PIN and pass `--config kairo.json` alongside `--psn-config psn.json`.

The client opens the PSN push-notification WebSocket, creates and starts a remote play session, discovers its public UDP address via UPnP IGD or STUN (with NAT allocation probing and port guessing), exchanges OFFER/ACCEPT candidates, punches control and data holes with 88-byte pairing packets, runs registration/session-init/CTRL over RUDP (including the console login PIN), then runs Senkusha and the Takion stream over the punched data socket. Set `KAIRO_PSN_FORCE_PORT_GUESSING=1` for port-rewriting NATs.

In the desktop app, choose **PSN Remote Play** on the home screen → **Log in to PSN** (opens the login URL, paste the redirect URL, create token) → pick a console from the list.

## Desktop app

```bash
# Real console (defaults to ./kairo.json; or pass --config)
cargo run -p kairo-desktop -- --config kairo.json

# Mock-console demo
cargo run -p kairo-desktop -- --demo

# Connect over PSN
cargo run -p kairo-desktop -- --config kairo.json --psn-config psn.json \
    --duid <console-duid> --auto-connect
```

The UI follows the iPad PS Remote Play design (tokens and screen specs in [docs/DESIGN.md](docs/DESIGN.md)): last-console screen, console picker, searching animation, controller help, PIN keypad, PSN login modal, centered Stream Settings modal, and the iPad bottom toolbar. The performance HUD (fps, bitrate, output resolution, decode time) is centered in the top black bar.

| Shortcut | Action |
|---|---|
| `1` / `2` / `3` | Native / 1440p / 4K 120 Hz output |
| `F` | Cycle upscale filter (Bilinear → Bicubic → Lanczos3) |
| `G` | Toggle Stream Settings modal |
| `H` / `O` | Toggle HUD / touch-controller overlay |
| `M` | Toggle microphone mute |
| `F1` | Controller help |
| `Enter` / `←` `→` / `Esc` | Connect or choose / select console / back or close modal |

The touch-controller overlay uses the real white outline SVGs from Zacksly's **PS5 Button Icons and Controls** pack (CC BY 3.0) in the PS Remote Play iPad layout: L1/L2 and R1/R2 shoulder pairs, D-pad petals, outlined face buttons, and double-ring analog sticks with a draggable knob. Controls are intentionally small and faint over the video; pressed controls light up iOS blue.

### Screenshots

Captured from the real GPUI app under Xvfb with software Vulkan (Mesa lavapipe); see `scripts/gui-demo.sh`.

| Last console | Choose console |
|---|---|
| ![Last console](docs/screenshots/home.png) | ![Choose console](docs/screenshots/choose.png) |

| PSN Remote Play | PSN login modal |
|---|---|
| ![PSN Remote Play](docs/screenshots/psn-login.png) | ![PSN login modal](docs/screenshots/psn-login-modal.png) |

| PIN entry | Using Your Controller |
|---|---|
| ![PIN entry](docs/screenshots/pin.png) | ![Using Your Controller](docs/screenshots/controller-help.png) |

| Stream Settings modal | 4K 120 Hz output |
|---|---|
| ![Stream Settings](docs/screenshots/stream-settings.png) | ![4K 120 Hz](docs/screenshots/stream-4k120.png) |

## Workspace

| Crate | What it does |
|---|---|
| `crates/kairo-core` | Shared types (`Target`, `VideoProfile`, `Codec`, `ControllerState`), sequence arithmetic, errors |
| `crates/kairo-crypto` | RPCrypt (AES-128-CFB), GKCrypt (AES-CTR + GMAC), ECDH (secp256k1), Cauchy Reed-Solomon FEC |
| `crates/kairo-protocol` | Discovery/wake-up, session setup, registration, CTRL, LaunchSpec, protobuf (`tkproto`), Takion codec, frame processor, AV receivers, bitstream parser, feedback, SCE RUDP |
| `crates/kairo-client` | Threaded client: session manager, CTRL thread, stream thread, Senkusha probe, PSN OAuth/REST, hole punching, UPnP/STUN, RUDP session flow |
| `crates/kairo-media` | FFmpeg H.264/H.265 + hardware acceleration, OpenH264 fallback, Opus decode, `cpal` audio output, 4K upscaling |
| `crates/kairo-mock` | In-process mock PS4 console (protocol, Senkusha responder, encrypted H.264/Opus stream) |
| `crates/kairo-gpui` | GPUI views, iPad design system, Stream Settings modal, touch overlay, HUD, keyboard + `gilrs` gamepad input |
| `apps/kairo-cli` | `kairo` command-line tool (`discover`, `wakeup`, `register`, `probe`, `psn-login`, `psn-devices`, `stream`, `mock-console`) |
| `apps/kairo-desktop` | `kairo-desktop` GPUI application |

```text
             kairo-core  (types, sequence arithmetic, errors)
            /     |      \
    kairo-crypto  |    kairo-media (FFmpeg / OpenH264 / Opus / cpal / upscale)
         \       |       /
          kairo-protocol  (wire formats, receivers, feedback)
                 |
            kairo-client  (threads, channels, Session API)
            /     |      \
    kairo-gpui  kairo-cli  kairo-mock (test/demo console)
         |
    kairo-desktop
```

`kairo-protocol` is transport-agnostic and synchronous; all I/O and threading live in `kairo-client`. The stream thread owns the UDP socket, crypt contexts and receivers so there are no locks on the packet hot path. See [docs/architecture.md](docs/architecture.md) for the threading model, PSN flow and latency budget, and [docs/protocol.md](docs/protocol.md) for the wire protocol.

## Status & roadmap

**Verified by automated tests:** 127 workspace tests + 1 GPUI gamepad test, chiaki-ng crypto/FEC/AV vectors, full client flow against `kairo-mock` (session-init → CTRL PIN → Senkusha → Takion → encrypted video/audio → H.264 + Opus decode → disconnect), loopback RUDP/STUN/hole-punch tests, FFmpeg H.264/H.265 decode tests, and GPUI UI screenshots under Xvfb.

**Not yet verified on hardware:** physical PS4/PS5 session/registration/stream, hardware video decode, audible `cpal` playout, physical gamepad input, sustained 1080p60 latency, and live PSN remote play (including UPnP/port-guessing paths on different NATs). PSN is IPv4-only.

**Not implemented / partial:**

- Zero-copy GPU video presentation in GPUI (4K upscaling runs on the CPU; 4K120 needs a GPU shader path or a fast CPU).
- Keyboard input forwarding (CTRL keyboard messages are parsed and logged).
- DualSense haptics/adaptive trigger output beyond basic rumble.
- HDR metadata handling for H.265/HDR streams.

**Roadmap:**

1. Hardware bring-up with a PS4 (fw ≥ 10) and PS5; validate discovery, registration, CTRL PIN, Senkusha, streaming, H.264/H.265 and hardware decode.
2. Validate PSN remote play against a live account and console across NAT types.
3. Custom GPUI element uploading NV12/I420 planes and converting in a shader for true 4K120.
4. Input and polish: DualSense haptics/adaptive triggers, audio device selection, adaptive bitrate, reconnection, packaging.

See [docs/device-testing.md](docs/device-testing.md) for the first hardware bring-up checklist and what logs/pcaps to capture, and [docs/status.md](docs/status.md) for the full verification matrix.

## Credits

- **Protocol reference:** [chiaki-ng](https://github.com/chiaki-ng/chiaki-ng) (AGPL-3.0-only-OpenSSL). Kairo is an independent Rust implementation; protocol constants, RP key tables and algorithms ported from chiaki, along with test vectors generated from its test suite, are distributed under **AGPL-3.0-or-later** (see [LICENSE](LICENSE)).
- **Touch overlay controls:** [PS5 Button Icons and Controls](https://zacksly.itch.io/ps5-button-icons-and-controls) by **Zacksly**, licensed under **CC BY 3.0**. The outline SVGs were modified (glass fills added, active D-pad petals extracted, stick rings derived); see [`crates/kairo-gpui/assets/overlay/ATTRIBUTION.txt`](crates/kairo-gpui/assets/overlay/ATTRIBUTION.txt).
- **Icons:** iPad Remote Play icons traced locally with Potrace (`scripts/trace_icons.py`); small UI glyphs from [Solar](https://icons.d2studio.dev/).
- **Fonts:** HarmonyOS Sans (Huawei).

"PlayStation", "PS4" and "PS5" are trademarks of Sony Interactive Entertainment. This project is not affiliated with or endorsed by Sony.
