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
| Present (macOS GPUI `surface`) | < 1 frame | Zero-copy NV12 `CVPixelBuffer` → Metal texture (no CPU readback); Linux/Windows fall back to `RenderImage` upload |
| Upscale 1080p → 4K (optional) | ~2–6 ms GPU on macOS Metal; 8–40 ms CPU fallback | Metal separable Nearest/Bilinear/Bicubic/Lanczos3 compute shaders; CPU fallback uses `fast_image_resize`; frame generation adds one extra upscale per source frame for 120 Hz output |
| Frame generation (optional) | GPU motion/blend on macOS; ~0.3–2 ms CPU fallback | Metal compute luma downsample + 8×8 block motion search (480-px luma plane, ±4 px) + midpoint/convert shaders; CPU fallback is the same algorithm in Rust |

The client never adds a fixed playout delay for video. Audio uses an 8-frame
(≈80 ms) jitter prefill and a 64-slot reorder buffer so PSN RTT/jitter does
not cause idle-audio cutoffs.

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

### 4K 120 Hz output + frame generation

The console streams at most 1080p60, so 4K/120 is a presentation feature:

1. The pump thread decodes the access unit with FFmpeg/OpenH264 (RGBA).
   FFmpeg selects VideoToolbox / VAAPI / D3D11VA / CUDA hardware decode when
   available; the decoded frame is still downloaded to CPU RGBA for upload.
2. The pump queues `[midpoint, real frame]` (or just the real frame when
   framegen is off) and drains the queue on an 8.33 ms tick, so the output is
   paced at 120 Hz without bursting. The queue is bounded to 4 frames to keep
   latency low.
3. **macOS Metal GPU path (default):** `kairo_media::MetalVideoProcessor`
   uploads the source frame once to a shared RGBA texture and runs compute
   shaders on the GPU:
   - `luma_downsample` + `motion_estimate` build 8×8 block motion vectors on
     a luma plane ≤480 px wide (±4 px search, half-motion offsets).
   - `midpoint` synthesises the Blend or Motion-compensated midpoint at
     source resolution (falling back to plain blending for unreliable blocks).
   - `scale_horizontal` + `scale_vertical` perform separable
     Nearest/Bilinear/Bicubic/Lanczos3 upscaling (6 taps per axis for
     Lanczos3) into an intermediate RGBA texture.
   - `convert_nv12` converts to full-range BT.601 NV12 directly into the two
     planes of an IOSurface-backed `CVPixelBuffer` from a `CVPixelBufferPool`.
   The pump publishes the `CVPixelBuffer`; the UI renders it with GPUI's
   `surface(...)` element, which samples the NV12 planes through
   `CVMetalTextureCache` in GPUI's Metal renderer with no CPU readback or
   RGBA copy. Measured on an Apple M3 Pro (1280×720 → 4K Motion, two outputs
   per source frame): ~6 ms GPU time per source frame, comfortably inside
   the 16.6 ms source-frame budget for 120 Hz output.
4. **CPU fallback (non-macOS or `KAIRO_GPU=0`):**
   `kairo_media::FrameGenerator` synthesises the midpoint in Rust and
   `kairo_media::Upscaler` resamples each presented frame with
   `fast_image_resize` (Bilinear/Bicubic/Lanczos3 SIMD kernels). Frames are
   published as RGBA and uploaded by the UI as a `RenderImage`.
5. The UI repaints on an 8 ms (125 Hz) tick. The HUD reports source/output
   resolution, fps, decode time, GPU backend + GPU time (or CPU
   upscale/framegen times), and generated-frame count.

The 4K 120 Hz preset enables `Motion` framegen by default; Stream Settings
can cycle Off → Blend → Motion, and the CLI exposes the same path with
`--output 4k --framegen motion` for benchmarking. The remaining GPU gap is
the decode download: keeping VideoToolbox/VAAPI/D3D11VA surfaces on the GPU
would remove the CPU `swscale`/upload step, and Linux/Windows need a
cross-platform GPU path (wgpu/D3D11) to match macOS.

### Media backends

- **Video** (`kairo-media::ffmpeg_dec`): FFmpeg decodes H.264 and H.265/HEVC.
  Hardware acceleration is configured before opening the codec: on Linux it
  tries VAAPI → CUDA/NVDEC → VDPAU, on Windows D3D11VA → DXVA2 → CUDA, on
  macOS VideoToolbox. Hardware frames are downloaded with
  `av_hwframe_transfer_data` and converted to RGBA with `swscale`; if no
  device is available the decoder silently runs in software. Set
  `KAIRO_FFMPEG_HW=0` to force software. Without the `ffmpeg` Cargo feature the
  OpenH264 software H.264 decoder is used instead.
- **GPU presentation** (`kairo-media::metal`, macOS): Metal compute pipeline
  for motion estimation, frame generation, separable upscaling and NV12
  conversion into IOSurface `CVPixelBuffer`s; GPUI's `surface` element samples
  them zero-copy on the same Metal device. Set `KAIRO_GPU=0` to force the CPU
  `RenderImage` path; non-macOS builds always use the CPU path.
- **Audio** (`kairo-media::audio_out`): decoded Opus PCM is buffered in a
  bounded (~1.5 s) ring buffer and played through the default `cpal` output
  device (ALSA/PipeWire/PulseAudio, WASAPI, CoreAudio). Underruns are
  zero-filled; if no output device exists the sink falls back to a null sink
  and logs a warning.
- **Input** (`kairo-client::gamepad`, shared by `kairo-gpui` and the CLI):
  `gilrs` maps DualSense/DualShock/XInput buttons, D-pad, analog sticks (with
  0.12 deadzone, Y inverted for Remote Play) and triggers to
  `ControllerState`. Keyboard, gamepad and on-screen overlay input are merged; touch contacts
  are preserved with conflict-free ids. Console rumble requests are forwarded
  to the pad through `gilrs` force feedback. DualSense haptics frames are
  mapped to a rumble fallback, and adaptive-trigger packets are parsed and
  exposed as `Event::TriggerEffects` (native HID output is still pending).

### Planned latency improvements

- Zero-copy decode: keep hardware-decoded surfaces (VideoToolbox
  `CVPixelBuffer`, VAAPI/D3D11VA textures) on the GPU instead of downloading
  to CPU RGBA and re-uploading; the Metal shaders can sample the decoded YUV
  planes directly.
- Cross-platform GPU path (wgpu/D3D11) for Linux/Windows upscaling and frame
  generation; macOS already uses Metal + GPUI `surface`.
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
  buffer, upscaling, Blend/Motion frame generation, and (with `--features
  ffmpeg`) FFmpeg H.264 decoding of an OpenH264-encoded checkerboard plus
  H.265/HEVC decoding of a libx265 encoded frame.
- **PSN remote play**: `kairo-protocol::rudp` tests the RUDP framing,
  INIT/COOKIE handshake, CTRL retransmission and cumulative ACKs over two
  loopback UDP sockets; `kairo-client::psn` tests DUID generation, PSN
  device-list parsing, REST payload builders and STUN binding against a local
  mock STUN server; `kairo-client::psn_holepunch` tests candidate pairing and
  loopback punching; `kairo-client::upnp` tests gateway description parsing.
- **Gamepad/input**: `kairo-client::gamepad` unit-tests keyboard+gamepad and touch-contact merges; `TriggerEffects::parse` tests the adaptive-trigger payload.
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
