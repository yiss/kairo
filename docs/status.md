# Status & verification

See [device-testing.md](device-testing.md) for the hardware bring-up checklist.

Current automated suite: **138 workspace tests**, all passing; `cargo check --workspace --all-targets` and `cargo clippy --workspace --all-targets` are clean. The shared gamepad mapping test lives in `kairo-client` so the CLI and desktop app exercise the same code.

## Verified by automated tests

| Area | Evidence |
|---|---|
| RPCrypt bright/ambassador derivation (PS4 pre-10, PS4 ≥ 10), IV generation, registration init, CFB roundtrip | unit tests with chiaki vectors (`kairo-crypto`) |
| GKCrypt key stream, encrypt/decrypt (low and >2³² key positions), GMAC key derivation, key-state resolution | unit tests with chiaki vectors (`kairo-crypto`) |
| ECDH public key, signature, shared secret | unit test with chiaki's ECDH vector (`kairo-crypto`) |
| Cauchy RS FEC decode | 64 real console frames (`kairo-crypto/tests/fec_vectors.rs`) |
| AV v9 packet parsing + GKCrypt decryption | 24 real console video packets (`kairo-protocol/tests/av_vectors.rs`) |
| v7 AV header roundtrip, v9 test vector, INIT/INIT_ACK/COOKIE_ACK, message framing, DATA/DATA_ACK builders | unit tests (`kairo-protocol::takion`) |
| Discovery packets/responses, session-init request/response, registration payload/response, CTRL handshake and messages, LaunchSpec JSON, feedback formatting, protobuf codec, bitstream SPS/slice parsing, frame processor (FEC success/failure), video/audio receivers, reorder queue | unit tests (`kairo-protocol`) |
| RUDP framing with sub-messages, INIT/COOKIE handshake, CTRL message resend buffer, cumulative ACK | `kairo-protocol::rudp` tests over two loopback UDP sockets |
| PSN remote play: OAuth URL + redirect code parsing, 8-byte account id, DUID, device-list JSON, REST payloads, STUN XOR-MAPPED-ADDRESS, malformed `localPeerAddr` OFFER parsing, session message roundtrip, double-base64 `customData1`, 88-byte candidate pairing packet, candidate punching + selection, HTTP-over-RUDP session request, UPnP gateway description parsing | `kairo-client::psn`, `kairo-client::psn_holepunch`, `kairo-client::upnp`, `kairo-protocol::regist` tests (loopback UDP/RUDP + local mock STUN server) |
| Senkusha probe: UDP 9297 handshake, protocol negotiation, BIG/BANG, RTT pings, inbound/outbound MTU binary search | `kairo-client/tests/senkusha.rs` against the mock Senkusha responder (MTU in/out 1454, RTT > 0) |
| Opus decoding to PCM, packet-loss concealment, audio output ring buffer, null fallback | unit tests (`kairo-media::audio`, `kairo-media::audio_out`) |
| FFmpeg backend: H.264 and H.265/HEVC decode to RGBA (HEVC access unit encoded with libx265) | `kairo-media` tests with `--features ffmpeg` |
| Gamepad mapping merge (keyboard + gamepad) | `kairo-gpui::gamepad` test |
| Full client flow: session-init → CTRL PIN → session id → Senkusha probe → Takion handshake → BIG/BANG/STREAMINFO → encrypted video/audio → H.264 decode → Opus decode → disconnect | `kairo-client/tests/mock_session.rs` against `kairo-mock` |
| CLI stream against mock console (manual run) | frames decoded, 6/6 Opus packets decoded (2880 samples/channel, peak 6229), Senkusha MTU in/out 1454, clean disconnect |
| 4K upscaling (`kairo_media::upscale`) | unit tests: solid colour preserved for all filters, 1080p→4K gradient monotonic, 1440p/4K dimensions |
| 120 Hz frame generation (`kairo_media::framegen`) | unit tests: Blend midpoint averaging, Motion-compensated half-motion placement of a translating square, mode cycling/parsing, invalid-frame rejection |
| Metal GPU pipeline (`kairo_media::metal`, macOS) | unit tests on a real Metal device: full-range BT.601 NV12 conversion, 1080p upscaling + Blend midpoint (black/white → ~128 luma), Motion-compensated half-motion placement of a translating square; manual 4K120 mock run reports `Metal · Apple M3 Pro` with ~6 ms GPU time per source frame |
| Gamepad + touch merge (`kairo_client::gamepad`) | unit tests: keyboard/gamepad button+axis+trigger merge, touch contact preservation and id-conflict reassignment |
| Adaptive trigger packet parsing (`kairo_client::TriggerEffects`) | unit test for the 25-byte Takion `TRIGGER_EFFECTS` payload layout |
| CLI presentation benchmark | `kairo stream` against `kairo-mock` with `--decode --output 4k --framegen motion`: GPU path reports `gpu≈6.4 ms` per source frame (Metal, Apple M3 Pro) and output 3840×2160; `KAIRO_GPU=0` exercises the CPU fallback |
| GPUI desktop app (iPad Remote Play design) | built and run under Xvfb + lavapipe: last-console, choose-console, searching, controller-help, PIN, streaming, centered Stream Settings modal, 4K 120 Hz mode; screenshots in `docs/screenshots/` |

## Verified against physical PS5 hardware (2026-12-27)

A real PS5 was reached over the internet through PSN (remote network, not same LAN):

- PSN OAuth login/refresh, push-notification WebSocket, session create/start, OFFER/ACCEPT/RESULT exchange, control and data hole punching.
- Senkusha probe over the punched data socket: MTU 1454/1454, RTT ≈ 48 ms.
- Takion handshake, `BIG`, `BANG` v12, `STREAMINFO`, encrypted H.264 video and Opus audio.
- 8-second session: 467/467 video frames received and decoded with 0 errors (1920×1080, ~58 fps); 793/793 Opus audio frames decoded (380,640 samples/channel).
- PS-button feedback input delivered to the console; the captured stream showed the PS5 Control Center overlay opening.

Known bring-up findings are documented in the README hardware notes: CTRL `KEYBOARD_ENABLE` (`0x0d`) crashes PS5 Remote Play (`0x80108b15`) and is disabled; `BIG` LaunchSpec uses chiaki-ng's zero-buffer RPCrypt keystream + XOR; the console's real `SESSION_ID` is used; allow ~20–30 s between PSN sessions while the console tears down the previous one. The official Asobi client showed intermittent audio buffer/sound cutoffs on the same console/network; Kairo's receive/decode path reported no lost/concealed audio frames, but audible `cpal` output was not verified in that CLI run.

## Implemented but not yet verified against physical hardware

- PS4 and LAN session-init/CTRL/registration/stream paths (PS5 over PSN is
  verified; LAN discovery/wake-up and PS4-specific behaviour still need
  hardware validation).
- Discovery/wake-up on real LANs (broadcast addresses, firewall behaviour).
- H.265 streams on real PS5 hardware.
- Hardware video decode throughput: the FFmpeg `get_format`/`av_hwdevice_ctx_create`
  path is compiled and macOS logs `FFmpeg decoder ready for H264
  (VideoToolbox)`, but sustained decode throughput/latency on real PS5 1080p60
  has not been benchmarked; H.265 decoding was verified end to end with a
  libx265-encoded frame; no PS5 H.265 stream was available to test against.
- macOS Metal GPU pipeline: verified on the built-in mock console (720p60 →
  4K120 Motion, full-range colours and motion placement checked by unit
  tests); real-PS5 4K120 smoothness/latency is still pending.
- Audio output: the `cpal` backend compiles and falls back cleanly to a null
  sink in headless environments; audible device playout has not been
  independently verified.
- Gamepad input: `gilrs` mapping and the keyboard/gamepad merge are tested,
  but no physical controller is attached in this environment.
- 1080p60 sustained throughput, end-to-end latency, and long-run stability
  on real hardware.

## PSN remote play (verified live, remaining limitations)

- **PSN remote play end to end** was validated against a physical PS5 over the
  internet on 2026-12-27 (see the hardware section above). The CLI path
  (`kairo psn-login`, `kairo psn-devices`, `kairo stream --psn-config
  psn.json [--duid ...]`) covers OAuth refresh, push notifications, session
  create/start, OFFER/ACCEPT/RESULT, STUN/UPnP candidates, 88-byte hole
  punching, RUDP registration/session-init/CTRL, Senkusha and streaming. NAT
  traversal beyond the tested network, PS4 wake-up, and graceful session
  teardown/cooldown handling remain to be hardened.
- NAT traversal implements UPnP IGD port mapping (SSDP discovery + SOAP
  AddPortMapping/GetExternalIPAddress/DeletePortMapping) with STUN fallback,
  including chiaki-ng's sequential-allocation prediction (8 extra STUN
  candidates) and random-allocation port guessing (75 candidates + up to 250
  low-TTL probing sockets). Remaining limitations: IPv4-only (PlayStation
  itself only supports IPv4 for remote play); `KAIRO_PSN_FORCE_PORT_GUESSING=1`
  is available for port-rewriting NATs; PS4 wake-up is implemented from
  chiaki's payload flow but unverified live.
- Desktop PSN UI: the home screen has a "PSN Remote Play" entry with a
  "Log in to PSN" screen and login modal (login URL, Open Browser, Copy URL,
  Paste from Clipboard/typing, Create Token) and a PSN console list; selecting
  a console connects through the same PSN session manager path.

## Not implemented / partial

- Linux/Windows GPU upscaling/framegen: macOS uses the Metal pipeline and
  GPUI zero-copy NV12 `surface`, while Linux/Windows still use the CPU
  `fast_image_resize` + `RenderImage` fallback (wgpu/D3D11 path planned).
- Zero-copy hardware decode: VideoToolbox/VAAPI/D3D11VA frames are still
  downloaded to CPU RGBA before GPU upload; sampling decoded YUV surfaces
  directly on the GPU is the next step.
- Keyboard input forwarding (CTRL keyboard messages are parsed and logged;
  protocol keyboard is intentionally disabled on PS5 because of the
  `0x80108b15` crash).
- Native DualSense HID haptics/adaptive-trigger output: haptics frames are
  received and mapped to a rumble fallback, and adaptive-trigger packets are
  parsed/exposed, but not yet sent to a DualSense HID backend.
- HDR metadata handling for H.265/HDR streams (headers are parsed; output is
  tone-mapped only by whatever FFmpeg's default YUV→RGBA conversion does).

## Roadmap (suggested order)

1. **Remaining hardware bring-up**: PS4 (fw ≥ 10), LAN discovery/wake-up,
   hardware video decode, H.265 streams, and audible `cpal` playout.
2. **PSN hardening**: more NAT types, graceful session teardown/cooldown, and
   long-run stability.
3. **Zero-copy decode + cross-platform GPU**: keep VideoToolbox/VAAPI/D3D11VA
   surfaces on the GPU and add a wgpu/D3D11 GPU upscaling/framegen path for
   Linux/Windows (macOS Metal + GPUI `surface` is done).
4. **Input/polish**: native DualSense HID haptics/adaptive triggers, audio
   device selection, adaptive bitrate using ConnectionQuality reports,
   reconnection, packaging/installers.
