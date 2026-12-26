# Status & verification

See [device-testing.md](device-testing.md) for the hardware bring-up checklist.

Current automated suite: **127 workspace tests + 1 GPUI gamepad test**, all passing; `cargo check --workspace` is clean.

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
| GPUI desktop app (iPad Remote Play design) | built and run under Xvfb + lavapipe: last-console, choose-console, searching, controller-help, PIN, streaming, centered Stream Settings modal, 4K 120 Hz mode; screenshots in `docs/screenshots/` |

## Implemented but not yet verified against physical hardware

- Session-init, CTRL, registration and stream exchange with a real PS4/PS5.
  The code follows chiaki-ng's behaviour and passes the mock, but real
  consoles have quirks (timing, extra messages, RP-Version negotiation) that
  only hardware testing can confirm.
- Registration against a real console (aeropause fields, account id handling,
  response parsing).
- Discovery/wake-up on real LANs (broadcast addresses, firewall behaviour).
- Feedback packets accepted by a real console (sequence numbering, tail
  resends).
- Senkusha probe against physical hardware (the client implementation and mock
  responder are tested, but real consoles may time out or reject particular
  MTU sizes on some networks).
- Hardware video decode: the FFmpeg `get_format`/`av_hwdevice_ctx_create`
  VAAPI/CUDA/VDPAU/D3D11VA/DXVA2/VideoToolbox path is compiled, but this
  container has no GPU so it only exercised the software fallback. H.265
  decoding was verified end to end with a libx265-encoded frame; no PS5 H.265
  stream was available to test against.
- Audio output: the `cpal` backend compiles and falls back cleanly to a null
  sink in this headless container; real device playout was not audible here.
- Gamepad input: `gilrs` mapping and the keyboard/gamepad merge are tested,
  but no physical controller is attached in this environment.
- 1080p60 sustained throughput, end-to-end latency, and long-run stability
  on real hardware.

## Implemented but not verified live (PSN remote play)

- **PSN remote play end to end** is implemented in `kairo-client` and exposed
  through the CLI (`kairo psn-login`, `kairo psn-devices`,
  `kairo stream --psn-config psn.json [--duid ...]`): OAuth redirect login and
  account-id lookup, push-notification WebSocket, PSN session create/start
  (PS5) or wake-up (PS4), OFFER/ACCEPT/RESULT exchange, STUN-based candidate
  gathering, 88-byte UDP hole-punch probing, RUDP registration, session-init
  and CTRL over RUDP, console login PIN over RUDP, Senkusha and stream over
  the punched data socket. Unit/integration tests cover the protocol pieces
  and loopback punching, but no live PSN account or console was available to
  validate the cloud flow here.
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

- Zero-copy GPU video presentation in GPUI (4K upscaling runs on the CPU;
  4K120 needs a GPU shader path or a fast CPU).
- Keyboard input forwarding (CTRL keyboard messages are parsed and logged).
- DualSense haptics/adaptive trigger output beyond packet parsing; basic
  rumble (`Event::Rumble`) is forwarded to the gamepad through `gilrs` force
  feedback.
- HDR metadata handling for H.265/HDR streams (headers are parsed; output is
  tone-mapped only by whatever FFmpeg's default YUV→RGBA conversion does).

## Roadmap (suggested order)

1. **Hardware bring-up** with a PS4 (fw ≥ 10) and PS5: validate discovery,
   registration, session, CTRL PIN, Senkusha, stream, FFmpeg H.264/H.265 and
   hardware decode on real GPUs; capture logs/pcap for any deviations.
2. **PSN remote play validation**: validate against a real PSN account and
   console (including UPnP and port-guessing paths on different NAT types).
3. **Zero-copy GPU path in GPUI**: custom element that uploads NV12/I420
   planes and converts in a shader.
4. **Input/polish**: touchpad and DualSense haptics/adaptive triggers, audio
   device selection, adaptive bitrate using ConnectionQuality reports,
   reconnection, packaging/installers.
