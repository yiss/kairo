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
  <img src="https://img.shields.io/badge/tests-138%20workspace-brightgreen?style=flat-square" alt="Tests: 138 workspace" />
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
> **Hardware bring-up in progress.** The protocol core is tested against real console packet vectors from [chiaki-ng](https://github.com/chiaki-ng/chiaki-ng) and an in-process mock console, and has now been validated end-to-end against a physical PS5 over PSN for a 1080p60 H.264/Opus session and PS-button input (see [Hardware validation notes](#hardware-validation-notes)). The macOS desktop app now uses a Metal GPU pipeline for 4K 120 Hz upscaling, frame generation and zero-copy NV12 presentation (with a CPU fallback). Real-PS5 4K120 smoothness, hardware-decode benchmarking, physical gamepads, PS4/LAN paths, and other NAT types are still being validated. See [docs/status.md](docs/status.md) and the [device testing checklist](docs/device-testing.md).

## Highlights

- **Low-latency streaming** — targets 1080p60 H.264 with a single-threaded UDP hot path, a 16 ms video reorder window, immediate IDR requests on FEC failure, and no fixed video playout delay.
- **PS4 + PS5 protocol from scratch** — discovery, wake-up, PIN registration, encrypted CTRL channel, Senkusha MTU/RTT probing, Takion handshake, FEC frame recovery, audio/video receivers, feedback state and history tail resends.
- **PSN remote play** — OAuth redirect login, PSN device list, push-notification WebSocket, session create/start/wake-up, OFFER/ACCEPT candidate exchange, UPnP IGD port mapping, STUN allocation probing and port guessing, 88-byte UDP hole punching, SCE RUDP control/data channels, then Senkusha and streaming over the punched socket.
- **Real media pipeline** — FFmpeg H.264/H.265 decode with VAAPI/CUDA/VDPAU/D3D11VA/DXVA2/VideoToolbox hardware acceleration, OpenH264 fallback, pure-Rust Opus decode (`opus1`), `cpal` audio output with an 80 ms jitter buffer, 120 Hz presentation pacing, and **frame generation** (fast Blend or block-motion-compensated Motion interpolation) to synthesise 120 Hz output from the 60 fps stream. On macOS a **Metal GPU pipeline** runs luma/motion estimation, midpoint generation, separable Bilinear/Bicubic/Lanczos3 upscaling and BT.601 NV12 conversion into IOSurface-backed `CVPixelBuffer`s, presented zero-copy through GPUI's `surface` element; other platforms (and `KAIRO_GPU=0`) use the CPU `fast_image_resize` + `RenderImage` path.
- **Input** — keyboard mapping, `gilrs` physical gamepads in both the desktop app and CLI (`--gamepad`; DualSense/DualShock/XInput, rumble via force feedback), keyboard PS/touchpad shortcuts, haptic-to-rumble fallback, adaptive-trigger packet parsing, and an interactive touch-controller overlay built from the actual [Zacksly PS5 outline assets](https://zacksly.itch.io/ps5-button-icons-and-controls).
- **Native GPUI desktop app** — iPad PS Remote Play visual language (white pill CTAs, iOS blue links, dark cards, HarmonyOS Sans, Stream Settings modal), PSN login/device screens, centered performance HUD, and a full mock-console demo mode.
- **Testable without a console** — 138 workspace tests, chiaki-derived crypto/FEC/AV vectors, loopback RUDP/STUN tests, frame-generation/upscaling tests, and an in-process mock PS4 that streams a generated sunset scene.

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

`kairo stream` also supports `--resolution 360p|540p|720p|1080p`, `--fps 30|60`, `--bitrate`, `--pin`, `--duration`, `--max-frames`, `--dump`, `--no-dualsense`, `--no-keyboard` (protocol keyboard is always off on PS5), `--gamepad` (forward a physical controller), and presentation testing flags `--output native|1080p|1440p|4k` and `--framegen off|blend|motion`.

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

## Hardware validation notes

### Real PS5 over PSN (2026-12-27)

- **PSN remote play over the internet succeeded** against a physical PS5: control and data hole punching, Senkusha probing (MTU 1454/1454, RTT ≈ 48 ms), Takion handshake, `BANG` v12, and `STREAMINFO`.
- **Video/audio verified**: 467/467 H.264 video frames decoded with 0 errors (~58 fps, 1920×1080) and 793/793 Opus audio frames decoded (380,640 samples/channel) in an 8-second session. PS-button input sent via feedback history opened the console's Control Center.
- **PS5 bring-up caveats**:
  - CTRL `0x0d` (`KEYBOARD_ENABLE`) makes the PS5 treat the session as an early switch-to-stream request and crash Remote Play (`0x80108b15`); it is disabled by default and in the desktop app.
  - The `BIG` LaunchSpec uses chiaki-ng's zero-buffer RPCrypt keystream + XOR encryption.
  - Using the console's real `SESSION_ID` (rather than the generated fallback) avoids console crashes.
  - Allow a short cooldown (~20–30 s) between PSN sessions; immediately reconnecting can time out during data hole punching while the console is still tearing down the previous session.
  - On macOS with the Application Firewall enabled, allow `kairo-desktop` (System Settings → Network → Firewall → Options, or `socketfilterfw --add`/`--unblockapp`). Otherwise incoming UDP hole-punch packets are dropped even though the console OFFER arrives, and the control hole punch times out.
  - Waking a PS5 from rest over PSN can take tens of seconds. Kairo retries the PSN session (control + CTRL + data punch) while the console wakes; `KAIRO_PSN_PUNCH_TIMEOUT_SECS` / `KAIRO_PSN_DATA_PUNCH_TIMEOUT_SECS` can override the timeouts.
  - The console may keep its Remote Play data UDP socket bound to the client's previous local data port. Kairo saves the last successful data port to `~/.config/kairo/psn_data_port` and reuses it on later sessions (override with `KAIRO_DATA_PORT_FILE`).
  - Audio uses an 80 ms jitter prefill and a 64-frame reorder buffer so PSN latency/jitter does not cause idle-audio cutoffs (the earlier 30 ms prefill matched the cutoff issue also seen in Asobi).
- **Asobi audio cutoff observation**: during the same real-console/network session, the official Asobi client exhibited intermittent audio buffer/sound cutoffs. Kairo's receive/decode path reported no lost or concealed audio frames in its verified 8-second session (793/793 Opus frames), though audible `cpal` playout was not verified in that headless CLI run. This points to a client/playout or network-jitter issue rather than a missing console audio stream; compare the desktop `cpal` path with Asobi on the same network before drawing further conclusions.
- **Secrets**: no tokens, keys, console DUIDs, session IDs, public IP addresses, or packet captures are stored in this repository. `psn.json`, `kairo.json`, `kairo.toml`, `.env*`, `*.h264`, `*.opus`, `*.pcap`, `*.pcapng`, `*.wav`, `*.mov`, and `*.log` are gitignored.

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

The UI follows the iPad PS Remote Play design (tokens and screen specs in [docs/DESIGN.md](docs/DESIGN.md)): last-console screen, console picker, searching animation, controller help, PIN keypad, PSN login modal, centered Stream Settings modal, and the iPad bottom toolbar. The performance HUD (fps, bitrate, output resolution, decode time, and the active GPU backend/time when available) is centered in the top black bar. `KAIRO_GPU=0` disables the Metal pipeline and forces the CPU fallback.

| Shortcut | Action |
|---|---|
| `1` / `2` / `3` | Native / 1440p / 4K 120 Hz output |
| `F` | Cycle upscale filter (Bilinear → Bicubic → Lanczos3) |
| `B` | Cycle frame generation (Off → Blend → Motion) |
| `P` / `V` | Hold PS / Touchpad |
| `G` | Toggle Stream Settings modal |
| `H` / `O` | Toggle HUD / touch-controller overlay |
| `M` | Toggle microphone mute |
| `F1` | Controller help |
| `Enter` / `←` `→` / `Esc` | Connect or choose / select console / back or close modal |

The touch-controller overlay uses the real white outline SVGs from Zacksly's **PS5 Button Icons and Controls** pack (CC BY 3.0) in the PS Remote Play iPad layout: L1/L2 and R1/R2 shoulder pairs, D-pad petals, outlined face buttons, double-ring analog sticks with a draggable knob. Controls are intentionally small and faint over the video; pressed controls light up iOS blue.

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

### Demo recordings

Recorded from the real GPUI app on macOS against the built-in mock console:

- [Home / console picker / controller help / PSN flow](docs/demos/demo-home.mp4)
- [PIN entry and stream start](docs/demos/demo-pin.mp4)
- [4K 120 Hz with Motion frame generation + settings](docs/demos/demo-stream-4k120.mp4)
- [Touch controller overlay interactions](docs/demos/demo-controller.mp4)
- [Actual PS5 stream over PSN (personal info blurred)](docs/demos/demo-ps5-actual.mp4)
- [Full flow: PSN authentication UI → saved session/device list → actual PS5 stream (sensitive info blurred)](docs/demos/demo-full-flow.mp4)

## Workspace

| Crate | What it does |
|---|---|
| `crates/kairo-core` | Shared types (`Target`, `VideoProfile`, `Codec`, `ControllerState`), sequence arithmetic, errors |
| `crates/kairo-crypto` | RPCrypt (AES-128-CFB), GKCrypt (AES-CTR + GMAC), ECDH (secp256k1), Cauchy Reed-Solomon FEC |
| `crates/kairo-protocol` | Discovery/wake-up, session setup, registration, CTRL, LaunchSpec, protobuf (`tkproto`), Takion codec, frame processor, AV receivers, bitstream parser, feedback, SCE RUDP |
| `crates/kairo-client` | Threaded client: session manager, CTRL thread, stream thread, Senkusha probe, PSN OAuth/REST, hole punching, UPnP/STUN, RUDP session flow, `gilrs` gamepad monitor/merge |
| `crates/kairo-media` | FFmpeg H.264/H.265 + hardware acceleration, OpenH264 fallback, Opus decode, `cpal` audio output, CPU 4K upscaling + 120 Hz frame generation, and the macOS Metal GPU pipeline (motion estimation, framegen, separable scaling, NV12 `CVPixelBuffer` output) |
| `crates/kairo-mock` | In-process mock PS4 console (protocol, Senkusha responder, encrypted H.264/Opus stream) |
| `crates/kairo-gpui` | GPUI views, iPad design system, Stream Settings modal, touch overlay, HUD, keyboard + `gilrs` gamepad input, 120 Hz framegen pacing |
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

**Verified by automated tests:** 138 workspace tests, chiaki-ng crypto/FEC/AV vectors, full client flow against `kairo-mock` (session-init → CTRL PIN → Senkusha → Takion → encrypted video/audio → H.264 + Opus decode → disconnect), loopback RUDP/STUN/hole-punch tests, FFmpeg H.264/H.265 decode tests, CPU 4K upscale + Blend/Motion frame-generation tests, macOS Metal pipeline tests (full-range NV12 conversion, upscaling + Blend midpoint, Motion-compensated half-motion), gamepad/touch merge tests, and GPUI UI screenshots under Xvfb.

**Verified on real hardware:** PS5 over PSN (remote network) — hole punching, Senkusha, Takion/BANG/STREAMINFO, 1080p60 H.264 decode, Opus audio decode, and PS-button feedback input (opened the console Control Center). See [Hardware validation notes](#hardware-validation-notes).

**Not yet verified on hardware:** PS4 and LAN paths, hardware-decode throughput (VideoToolbox is selected on macOS), audible `cpal` playout, physical gamepad/haptics/adaptive triggers, H.265 streams, real-PS5 4K120 display smoothness/latency, sustained long-run stability, and other NAT types. PSN is IPv4-only.

**Not implemented / partial:**

- macOS Metal GPU upscaling/framegen/presentation is implemented; Linux and Windows still use the CPU `fast_image_resize` + `RenderImage` path (a wgpu/D3D11 GPU path is planned).
- Hardware decode still downloads the decoded surface to CPU RGBA (`swscale`) before uploading to the GPU; keeping VideoToolbox/VAAPI/D3D11VA surfaces on the GPU is the next zero-copy step.
- Keyboard input forwarding (CTRL keyboard messages are parsed and logged; protocol keyboard is intentionally disabled on PS5 because of the `0x80108b15` crash).
- Native DualSense HID haptics/adaptive-trigger output: haptics frames are received and mapped to a rumble fallback, and adaptive-trigger packets are parsed/exposed, but are not yet forwarded through a DualSense HID backend.
- HDR metadata handling for H.265/HDR streams.

**Roadmap:**

1. Validate the PS4 (fw ≥ 10) and LAN paths, hardware decode, and H.265 streams.
2. Validate PSN remote play across more NAT types and add graceful PSN session teardown/cooldown handling.
3. Keep hardware-decoded surfaces on the GPU (zero-copy VideoToolbox/VAAPI/D3D11VA) and add a wgpu GPU upscaling/framegen path for Linux/Windows.
4. Input and polish: native DualSense HID haptics/adaptive triggers, audio device selection, adaptive bitrate, reconnection, packaging.

See [docs/device-testing.md](docs/device-testing.md) for the first hardware bring-up checklist and what logs/pcaps to capture, and [docs/status.md](docs/status.md) for the full verification matrix.

## Credits

- **Protocol reference:** [chiaki-ng](https://github.com/chiaki-ng/chiaki-ng) (AGPL-3.0-only-OpenSSL). Kairo is an independent Rust implementation; protocol constants, RP key tables and algorithms ported from chiaki, along with test vectors generated from its test suite, are distributed under **AGPL-3.0-or-later** (see [LICENSE](LICENSE)).
- **Touch overlay controls:** [PS5 Button Icons and Controls](https://zacksly.itch.io/ps5-button-icons-and-controls) by **Zacksly**, licensed under **CC BY 3.0**. The outline SVGs were modified (glass fills added, active D-pad petals extracted, stick rings derived); see [`crates/kairo-gpui/assets/overlay/ATTRIBUTION.txt`](crates/kairo-gpui/assets/overlay/ATTRIBUTION.txt).
- **Icons:** iPad Remote Play icons traced locally with Potrace (`scripts/trace_icons.py`); small UI glyphs from [Solar](https://icons.d2studio.dev/).
- **Fonts:** HarmonyOS Sans (Huawei).

"PlayStation", "PS4" and "PS5" are trademarks of Sony Interactive Entertainment. This project is not affiliated with or endorsed by Sony.
