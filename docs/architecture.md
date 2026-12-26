# Architecture

## Crate graph

```
            kairo-core  (types, seq arithmetic, errors)
           /     |      \
   kairo-crypto  |    kairo-media (OpenH264 -> RGBA)
        \       |       /
         kairo-protocol  (wire formats, receivers, feedback)
                |
           kairo-client  (threads, channels, Session API)
           /     |      \
   kairo-gpui  kairo-cli  kairo-mock (test/demo console)
        |
   kairo-desktop
```

`kairo-protocol` is transport-agnostic and synchronous; all I/O and threading
live in `kairo-client`. `kairo-media` and the UI only ever see decoded frames
and high-level events.

## Client threading model

```
                 ┌──────────────────────────── Session (app handle) ───────────────────────────┐
                 │  events: Receiver<Event>                         commands: Sender<Command>     │
                 └───────────────▲───────────────────────────────────────────┬──────────────────┘
                                 │                                           │
                     ┌───────────┴────────────┐                   ┌──────────▼──────────┐
                     │  session manager thread│  relay loop       │   UI / CLI thread   │
                     └───┬───────────────▲────┘                   └─────────────────────┘
        CtrlCommand      │               │ CtrlEvent (session id, PIN request, failure)
        ┌────────────────▼───┐      ┌────┴─────────────────┐
        │  CTRL thread       │      │  stream thread       │
        │  TCP 9295, RPCrypt │      │  UDP 9296, Takion,   │
        │  PIN, heartbeats   │      │  GKCrypt, receivers, │
        └────────────────────┘      │  feedback, heartbeat │
                                    └──────────┬───────────┘
                                               │ Event::Video/Audio/...
                                               ▼
                                    app channel (Receiver<Event>)
```

1. **Session manager** performs the session-init request (retrying on
   RP-Version mismatch), starts the CTRL thread, waits for the session id
   while relaying PIN prompts to the application, then runs the blocking
   **Senkusha** probe on UDP 9297 (`crates/kairo-client/src/senkusha.rs`) to
   measure RTT and inbound/outbound MTU before starting the stream thread.
   On probe failure it falls back to the configured MTU/RTT; on success
   `min(mtu_in, mtu_out)` and the measured RTT are passed into `StreamParams`
   and advertised in the LaunchSpec. It forwards `Command::Pin` /
   `Command::ControllerState` / `Stop` and tears everything down when either
   thread ends.
2. **CTRL thread** owns the encrypted TCP control connection. It replies to
   heartbeats, forwards PIN requests, validates the session id (falling back
   to a generated id), sends the feature-enable sequence and then stays
   alive handling console messages.
3. **Stream thread** owns everything about UDP 9296: the Takion handshake,
   BIG fragmentation, BANG verification and GKCrypt setup, STREAMINFO
   handling, AV parsing/decryption, the video reorder queue, video/audio
   receivers, feedback state/history packets and heartbeats. Owning the
   crypt contexts and receivers in one thread removes all locking from the
   packet hot path.
4. **Application** consumes `Event`s. `kairo-cli stream` decodes inline;
   `kairo-gpui` runs a pump thread that decodes video and Opus audio, writes
   PCM to the `cpal` output stream and publishes the newest video frame plus
   statistics into a small shared state polled by the UI at 125 Hz. A
   `gilrs` gamepad monitor thread publishes physical controller state, which
   the UI merges with keyboard and on-screen overlay input before sending
   `ControllerState` commands to the pump.

Channel use is deliberately simple: `crossbeam-channel` unbounded queues for
events and commands, with back-pressure handled by consumers (the pump and
CLI drain as fast as frames arrive).

## PSN remote play path

When `ConnectConfig.psn` is set, the session manager replaces the local TCP
setup with the PSN remote play flow (`kairo-client::psn_holepunch`):

1. **PSN login** (`kairo psn-login`): open the OAuth URL with a generated
   client DUID, paste the redirect URL, exchange the code for access/refresh
   tokens, fetch `user_id` and derive the 8-byte little-endian account id.
2. **Hole-punch session**: connect the push-notification WebSocket
   (`wss://<fqdn>/np/pushNotification`, `np-pushpacket`), POST
   `remotePlaySessions`, wait for `remotePlaySession:created` +
   `members:created`, start the session (PS5 `remotePlay` command or PS4
   wake-up) and wait for the console member + `customData1`.
3. **Control hole**: bind a UDP socket, try UPnP IGD port mapping (SSDP
   discovery + SOAP `AddPortMapping`/`GetExternalIPAddress`), otherwise probe
   STUN from up to four servers to learn the public address and whether the
   NAT allocates ports sequentially or randomly (sequential: advertise 8
   predicted STUN candidates; random/forced: advertise 75 guessed ports and
   open up to 250 low-TTL probing sockets). Send our OFFER with candidates,
   wait for the console OFFER (ACK it), wait for our RESULT, probe all console
   candidates with 88-byte pairing packets (responding to their REQs), send
   ACCEPT and wait for the console ACCEPT.
4. **RUDP control channel**: wrap the punched control socket in `Rudp`,
   register over RUDP with PSN RPCrypt (`customData1`/`data1`/`data2`), send
   the session-init HTTP request over RUDP, and start the CTRL thread on the
   same RUDP channel. CTRL messages are carried as RUDP CTRL frames; the
   console login PIN is sent the same way.
5. **Data hole + stream**: repeat the OFFER/ACCEPT/pairing exchange on a new
   socket, run Senkusha over the connected data socket, send the RUDP
   switch-to-stream-connection message, wait for the console CTRL
   acknowledgement, then run the Takion stream thread over the punched data
   socket.

## Stream data path (per packet)

```
UDP recv (2 ms timeout)
  └─ verify GMAC (GKCrypt remote) + commit key position
       ├─ CONTROL → parse message → DATA/DATA_ACK → protobuf decode → state machine
       │                                   └─ send DATA_ACK
       ├─ VIDEO/AUDIO → parse AV header (KeyState) → decrypt payload (key_pos + 16)
       │       ├─ video: reorder queue (64, 16 ms gap timeout)
       │       │     └─ VideoReceiver: units → FEC → frame → bitstream slice check
       │       │           └─ Event::Video(Frame)  → decoder thread
       │       └─ audio: AudioReceiver jitter buffer → Event::Audio
       │                 └─ Opus decode (opus1) → cpal audio output (bounded ring buffer)
       └─ timers: heartbeat (1 s), feedback state (≤200 ms), history tail resends
```

## Latency budget (LAN, 1080p60)

| Stage | Typical | Notes |
|---|---|---|
| Console encode + network | — | outside our control; wired LAN strongly recommended |
| UDP recv → GMAC verify → decrypt | < 0.1 ms | RustCrypto AES-NI / GHASH via `aes`/`aes-gcm` |
| Reorder wait | 0–16 ms | only when packets arrive out of order; skips gaps after 16 ms |
| Frame assembly + FEC | < 0.5 ms | FEC only on loss |
| Video decode (H.264/H.265) | 1–6 ms | FFmpeg backend with VAAPI/D3D11VA/VideoToolbox/CUDA/NVDEC when available, otherwise software; OpenH264 remains as a non-FFmpeg fallback |
| RGBA conversion | 1–3 ms | `swscale` bilinear (FFmpeg) or OpenH264's SIMD converter |
| Present (GPUI `RenderImage`) | < 1 frame | CPU→GPU upload; zero-copy GPU YUV path planned |
| Upscale 1080p → 4K (optional) | 8–40 ms CPU | `fast_image_resize` Bilinear/Bicubic/Lanczos3; should move to a GPU shader for 4K120 |

The client never adds a fixed playout delay for video. Audio uses a 3-frame
(≈30 ms) jitter prefill to keep playback smooth.

### Techniques used for low latency

- Connected UDP socket, 2 ms receive timeout, all timers driven from the same
  loop (no extra wakeup threads for heartbeat/feedback).
- `TCP_NODELAY` on both TCP channels.
- Frames are flushed as soon as all source units are present (or FEC units
  allow recovery); no waiting for the next frame.
- On FEC failure the receiver requests an IDR immediately instead of waiting
  for the next keyframe interval.
- Decode happens on a dedicated thread; the UI only takes the newest frame
  (dropping stale ones by design, since `SharedStreamState::frame` is a
  single slot).
- Release profile: thin LTO, one codegen unit; dev builds optimize all
  dependencies.

### 4K 120 Hz output

The console streams at most 1080p60, so 4K/120 is a presentation feature:

1. The pump thread decodes the access unit with OpenH264 (RGBA).
2. If the selected output mode is 1440p or 4K, `kairo_media::Upscaler` resamples the
   frame with the chosen separable filter (Bilinear / Bicubic / Lanczos3;
   SIMD kernels from `fast_image_resize`).
3. The upscaled frame is published to the UI, which uploads it as a
   `RenderImage` and repaints on an 8 ms (125 Hz) tick, so a 60 fps stream is
   presented with 120 Hz pacing (each source frame shown twice).
4. The HUD reports source resolution, output resolution, active filter and
   the measured upscale time so the cost is visible.

The upscale runs on the CPU today; the GPU shader path (NV12/I420 texture
sampled with a Lanczos/bicubic kernel) is the main remaining latency win for
4K output.

### Media backends

- **Video** (`kairo-media::ffmpeg_dec`): FFmpeg decodes H.264 and H.265/HEVC.
  Hardware acceleration is configured before opening the codec: on Linux it
  tries VAAPI → CUDA/NVDEC → VDPAU, on Windows D3D11VA → DXVA2 → CUDA, on
  macOS VideoToolbox. Hardware frames are downloaded with
  `av_hwframe_transfer_data` and converted to RGBA with `swscale`; if no
  device is available the decoder silently runs in software. Set
  `KAIRO_FFMPEG_HW=0` to force software. Without the `ffmpeg` Cargo feature the
  OpenH264 software H.264 decoder is used instead.
- **Audio** (`kairo-media::audio_out`): decoded Opus PCM is buffered in a
  bounded (~1.5 s) ring buffer and played through the default `cpal` output
  device (ALSA/PipeWire/PulseAudio, WASAPI, CoreAudio). Underruns are
  zero-filled; if no output device exists the sink falls back to a null sink
  and logs a warning.
- **Input** (`kairo-gpui::gamepad`): `gilrs` maps DualSense/DualShock/XInput
  buttons, D-pad, analog sticks (with 0.12 deadzone, Y inverted for Remote
  Play) and triggers to `ControllerState`. Keyboard and on-screen overlay
  input are merged with the gamepad state; console rumble requests are
  forwarded to the pad through `gilrs` force feedback.

### Planned latency improvements

- Zero-copy GPU video: upload NV12/I420 planes to a texture and convert in a
  shader, avoiding the RGBA copy through `RenderImage`. GPUI's renderer is
  wgpu-based; the natural path is a custom element/surface that owns the
  texture, or an upstream `RenderImage` YUV variant.
- Optional adaptive jitter-buffer tuning for audio playout.

## Testing strategy

- **Unit tests** for crypto (RPCrypt/GKCrypt/ECDH vectors from chiaki),
  protocol codecs, feedback, bitstream parsing, receivers, reorder queue.
- **Real console vectors**: 64 FEC test cases (`kairo-crypto/tests/fec_vectors.rs`)
  and 24 encrypted video packets (`kairo-protocol/tests/av_vectors.rs`),
  generated by `scripts/gen_fec_vectors.py` and `scripts/gen_av_vectors.py`.
- **Senkusha**: `kairo-client/tests/senkusha.rs` runs the real UDP 9297 probe
  against the mock console's Senkusha responder and asserts the measured MTU
  and RTT; the mock session test also exercises it through the session
  manager.
- **Media**: `kairo-media` unit tests cover Opus roundtrip/PLC, the audio ring
  buffer, upscaling, and (with `--features ffmpeg`) FFmpeg H.264 decoding of
  an OpenH264-encoded checkerboard plus H.265/HEVC decoding of a libx265
  encoded frame.
- **PSN remote play**: `kairo-protocol::rudp` tests the RUDP framing,
  INIT/COOKIE handshake, CTRL retransmission and cumulative ACKs over two
  loopback UDP sockets; `kairo-client::psn` tests DUID generation, PSN
  device-list parsing, REST payload builders and STUN binding against a local
  mock STUN server; `kairo-client::psn_holepunch` tests candidate pairing and
  loopback punching; `kairo-client::upnp` tests gateway description parsing.
- **Gamepad**: `kairo-gpui::gamepad` unit-tests the keyboard+gamepad merge.
- **End-to-end**: `kairo-client/tests/mock_session.rs` runs the real client
  against `kairo-mock`, covering session-init, CTRL + PIN, Senkusha, Takion
  handshake, BIG/BANG/STREAMINFO, encrypted video and audio packets, OpenH264
  decoding, Opus decoding to PCM and console-initiated disconnect.
- **Manual demo**: `kairo mock-console` + `kairo stream --decode`, or
  `kairo-desktop --demo`.

## Security notes

- Session keys and credentials are never logged (`Debug` impls redact them).
- The login PIN is sent only over the RPCrypt-encrypted CTRL channel.
- ECDH public keys are verified against the handshake HMAC on both sides
  (the mock validates the client's signature; the client validates BANG).
- The protocol itself is legacy and not designed for hostile networks; treat
  LAN discovery/registration as trusted-LAN features.
