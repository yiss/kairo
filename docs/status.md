# Feature status

Last updated: 2026-12-28

Automated suite: **138 workspace tests** passing; `cargo check --workspace --all-targets` and `cargo clippy --workspace --all-targets` clean.

Status labels used below:

- **Verified (PS5 · PSN)** — exercised against a physical PS5 over the internet.
- **Tested (automated)** — covered by unit/integration tests, chiaki-derived vectors, or the mock console.
- **Implemented** — code exists and builds, but has not been verified on physical hardware or live services.
- **Partial / Not implemented** — see notes.

## Feature matrix

### Connection and protocol

| Feature | Status | Evidence / notes |
|---|---|---|
| Discovery and wake-up (LAN, PS4/PS5) | Tested (automated) | Packet/response unit tests. Real LAN broadcast and wake-up not verified on hardware. |
| Local PIN registration (PS4/PS5, aeropause/account id) | Tested (automated) | Payload and response unit tests with chiaki vectors. Real console registration pending. |
| Session-init and RP-Version negotiation | Verified (PS5 · PSN) | Mock session test; PS5 accepted the session over PSN. |
| CTRL channel (RPCrypt, session id, login PIN, heartbeat, feature enable) | Verified (PS5 · PSN) | Mock session test; live PS5 CTRL worked. `KEYBOARD_ENABLE` (`0x0d`) crashes PS5 Remote Play (`0x80108b15`) and is disabled on PS5. |
| Senkusha MTU/RTT probe (UDP 9297) | Verified (PS5 · PSN) | Loopback/mock test; live PS5 measured MTU 1454/1454, RTT ≈ 48 ms. |
| Takion handshake, BIG, BANG, STREAMINFO | Verified (PS5 · PSN) | Unit tests and mock flow; live PS5 negotiated BANG v12 and STREAMINFO. |
| Encrypted video/audio packets (GKCrypt, AV v7/v9) | Verified (PS5 · PSN) | 24 real-console AV packets in tests; live PS5 H.264/Opus stream received and decrypted. |
| FEC recovery (Cauchy Reed-Solomon) | Tested (automated) | 64 real-console FEC frames in tests; IDR-on-FEC-failure covered by receiver tests. |
| Video reorder queue, frame assembly, IDR requests, corrupt reports | Tested (automated) | Unit tests and mock session; live PS5 session decoded with 0 lost video frames. |
| Feedback state/history (PS button, sticks, triggers, touch) | Verified (PS5 · PSN) | Unit tests; PS-button feedback opened the PS5 Control Center. |
| Heartbeats and clean disconnect | Verified (PS5 · PSN) | Mock session and live PS5 8-second session. |

### PSN remote play

| Feature | Status | Evidence / notes |
|---|---|---|
| PSN OAuth login/refresh, DUID, 8-byte account id | Verified (PS5 · PSN) | Unit tests; live OAuth login and token refresh. |
| PSN device list | Verified (PS5 · PSN) | Unit tests; live `kairo psn devices`. |
| Push-notification WebSocket and session create/start | Verified (PS5 · PSN) | Loopback/mock tests; live PS5 session created and started. PS4 wake-up path implemented, unverified live. |
| OFFER/ACCEPT/RESULT exchange and 88-byte hole punching | Verified (PS5 · PSN) | Loopback punch tests; live control and data holes punched. |
| NAT traversal: UPnP IGD + STUN + allocation probing + port guessing | Tested (automated) | UPnP description parsing, STUN mock server and candidate selection tests. Only the tested network was verified live; other NAT types remain unverified. IPv4-only. `KAIRO_PSN_FORCE_PORT_GUESSING=1` forces port guessing. |
| RUDP registration, session-init and CTRL | Verified (PS5 · PSN) | Loopback RUDP tests; live PSN registration, session-init and CTRL over RUDP. |
| PSN auto-registration (no local `kairo.json`) | Verified (PS5 · PSN) | Console returns fresh registration keys over RUDP during the PSN session. |
| Console login PIN relay over RUDP | Tested (automated) | Mock session test; live PS5 session did not prompt. |
| Session cooldown and rest-mode wake handling | Verified (PS5 · PSN) | ~20–30 s cooldown needed between PSN sessions; wake retries implemented. |

### Media pipeline

| Feature | Status | Evidence / notes |
|---|---|---|
| FFmpeg H.264 decode | Verified (PS5 · PSN) | 467/467 frames decoded at 1920×1080 (~58 fps) with 0 errors in the live 8-second session. |
| FFmpeg H.265/HEVC decode | Tested (automated) | libx265-encoded HEVC test frame; real PS5 H.265 stream not tested. |
| Hardware video decode (VAAPI/CUDA/VDPAU/D3D11VA/DXVA2/VideoToolbox) | Implemented | Setup path compiled; macOS logs `VideoToolbox`; sustained throughput on real PS5 not benchmarked. `KAIRO_FFMPEG_HW=0` forces software. |
| OpenH264 fallback decoder | Tested (automated) | Mock console and client tests. |
| Opus decode and packet-loss concealment | Verified (PS5 · PSN) | Unit tests; 793/793 Opus frames decoded (380,640 samples/channel) live. |
| Audio output (`cpal`) and jitter buffer | Partial | Ring buffer and null-sink fallback tested; 80 ms jitter prefill for PSN. Audible device playout not independently verified. |
| CPU upscaling (Bilinear/Bicubic/Lanczos3, `fast_image_resize`) | Tested (automated) | Unit tests for filters, dimensions and gradients; CLI mock benchmark. |
| Frame generation (Blend / Motion) | Tested (automated) | Unit tests for midpoint blending and motion-compensated half-motion; real-PS5 4K120 smoothness pending. |
| macOS Metal GPU pipeline + zero-copy NV12 `surface` | Tested (automated) | Metal device tests and mock 4K120 run (~6 ms GPU per source frame on Apple M3 Pro). Real PS5 4K120 pending. `KAIRO_GPU=0` forces CPU. |
| Linux/Windows GPU upscaling/frame generation | Not implemented | Uses CPU `fast_image_resize` + `RenderImage` fallback; wgpu/D3D11 path planned. |
| Zero-copy hardware decode (keep GPU YUV surfaces) | Not implemented | Hardware frames are downloaded to CPU RGBA before presentation. |
| HDR metadata/tone mapping | Partial | Headers parsed; output uses FFmpeg's default YUV→RGBA conversion. |

### Input and desktop app

| Feature | Status | Evidence / notes |
|---|---|---|
| Keyboard mapping and PS/Touchpad shortcuts | Tested (automated) | Desktop keyboard input works; CTRL keyboard forwarding is disabled on PS5 due to the `0x80108b15` crash. |
| Physical gamepad mapping (`gilrs`) and rumble | Tested (automated) | Keyboard + gamepad merge tests; CLI `--gamepad`; physical controller not attached during testing. |
| Haptics-to-rumble fallback and adaptive-trigger parsing | Tested (automated) | 25-byte `TRIGGER_EFFECTS` parsing test; native DualSense HID output not implemented. |
| Touch-controller overlay (Zacksly PS5 assets) | Verified (UI) | Exercised under Xvfb and in macOS demo recordings; real touch device not tested. |
| GPUI desktop app (iPad Remote Play UI, PSN login, Stream Settings, HUD, 4K120) | Verified (PS5 · PSN) | Screenshots under Xvfb; live PS5-over-PSN session and full-flow demo recorded on macOS. |
| CLI (`discover`, `wakeup`, `register`, `probe`, `psn login|devices|stream`, `stream`, `mock-console`) | Verified (PS5 · PSN) | Mock tests for local flow; live PSN login/devices/stream against PS5. |
| Mock PS4 console | Tested (automated) | Used by tests and demos. |
| App icon and logo assets | Complete | SVG/PNG/ICO/ICNS in `apps/kairo-desktop/assets/`; window icon wired on X11. |

## Verified on physical PS5 over PSN (2026-12-27)

A real PS5 was reached over the internet from a different network (no LAN access):

- PSN OAuth login/refresh, push WebSocket, session create/start, OFFER/ACCEPT/RESULT, control and data hole punching.
- Senkusha: MTU 1454/1454, RTT ≈ 48 ms.
- Takion handshake, `BIG`, `BANG` v12, `STREAMINFO`, encrypted H.264 video and Opus audio.
- 8-second session: 467/467 video frames decoded with 0 errors (1920×1080, ~58 fps); 793/793 Opus frames decoded.
- PS-button feedback delivered; console showed the Control Center overlay.
- Full-flow desktop demo recorded on macOS, including PSN login/device UI and live PS5 stream.

### PS5 bring-up findings

- CTRL `KEYBOARD_ENABLE` (`0x0d`) makes PS5 treat the session as an early stream switch and crash Remote Play (`0x80108b15`); disabled by default on PS5.
- `BIG` LaunchSpec uses chiaki-ng's zero-buffer RPCrypt keystream + XOR encryption.
- Use the console's real `SESSION_ID` instead of the generated fallback.
- Allow ~20–30 s between PSN sessions; immediate reconnect can time out during data hole punching.
- macOS Application Firewall must allow `kairo-desktop` or incoming UDP hole-punch packets are dropped.
- Waking from rest over PSN can take tens of seconds; timeouts are configurable via `KAIRO_PSN_PUNCH_TIMEOUT_SECS` / `KAIRO_PSN_DATA_PUNCH_TIMEOUT_SECS`.
- The console may reuse the previous data UDP port; Kairo persists it to `~/.config/kairo/psn_data_port` (`KAIRO_DATA_PORT_FILE` overrides).
- Audio uses an 80 ms jitter prefill and 64-frame reorder buffer. Asobi showed intermittent audio cutoffs on the same network; Kairo reported no lost/concealed audio frames, but audible `cpal` playout was not verified in the headless CLI run.

## Not yet verified on hardware

- PS4 sessions (fw ≥ 10), LAN discovery/wake-up and local PIN registration against a physical console.
- Real PS5 H.265 streams.
- Hardware video decode throughput and latency.
- Real-PS5 4K120 Metal smoothness/latency.
- Audible `cpal` audio output on a real output device.
- Physical gamepads and touch hardware.
- 1080p60 long-run stability and end-to-end latency measurements.
- PSN remote play on NAT types other than the tested network.

## Not implemented / partial

- Linux/Windows GPU upscaling and frame generation (CPU fallback today).
- Zero-copy hardware decode (GPU YUV surfaces kept on GPU).
- Keyboard input forwarding (parsed/logged; disabled on PS5 because of `0x80108b15`).
- Native DualSense HID haptics and adaptive triggers (rumble fallback only).
- HDR metadata tone mapping.

## Roadmap

1. **Remaining hardware bring-up**: PS4, LAN discovery/wake-up, local registration, hardware decode, real PS5 H.265, audible `cpal` playout.
2. **PSN hardening**: more NAT types, graceful teardown/cooldown, long-run stability.
3. **Zero-copy decode + cross-platform GPU**: keep VideoToolbox/VAAPI/D3D11VA surfaces on GPU; add wgpu/D3D11 upscaling/frame generation for Linux/Windows.
4. **Input/polish**: native DualSense HID haptics/adaptive triggers, audio device selection, adaptive bitrate, reconnection, packaging/installers.
