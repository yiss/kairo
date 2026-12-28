# Device testing

Run with debug logs so protocol deviations are visible:

```bash
export RUST_LOG=info,kairo=debug
```

> **Status:** PSN remote play has been verified against a physical PS5 over the internet (1080p60 H.264/Opus + PS-button input). See [status.md](status.md) for the full feature matrix and bring-up findings. LAN/PS4 paths and hardware decode/audio/gamepad are still pending.

## 1. PSN remote play (works without LAN access)

1. On the PS5 enable **Settings → System → Remote Play → Enable Remote Play** and sign in to the PSN account you will use.
2. Log in to PSN:
   ```bash
   kairo psn login --save psn.json --open
   ```
   Paste the redirect URL back (or in the desktop app use **PSN Remote Play → Log in to PSN**).
3. List consoles linked to the account:
   ```bash
   kairo psn devices --config psn.json
   ```
4. Connect (auto-registers the console over the punched RUDP channel; no local `kairo.json` needed):
   ```bash
   kairo psn stream --decode
   kairo psn stream --duid <console-duid> --decode
   kairo psn stream --psn-console "Living Room" --decode
   ```
   If PSN auto-registration is blocked (e.g. a 4-digit console PIN on the account), pair locally once with the 8-digit PIN and use `kairo psn stream --config kairo.json --decode` (or `kairo stream --config kairo.json --psn-config psn.json --decode`).
5. Expected debug lines: `UPnP gateway found ...` or `STUN mapped address ...`, `control hole punched`, `PSN registration succeeded`, `CTRL connected via PSN RUDP`, `data hole punched`, `console switched to stream connection`.
6. Leave ~20–30 s between sessions while the PS5 tears down the previous Remote Play session. Waking from rest can take tens of seconds; override timeouts with `KAIRO_PSN_PUNCH_TIMEOUT_SECS` / `KAIRO_PSN_DATA_PUNCH_TIMEOUT_SECS`.
7. On macOS allow `kairo-desktop` through the Application Firewall (System Settings → Network → Firewall → Options), otherwise incoming UDP hole-punch packets are dropped.
8. For NAT issues try `KAIRO_PSN_FORCE_PORT_GUESSING=1` (port-rewriting NATs).
9. On Unix, `KAIRO_UDP_FDS` accepts inherited pre-bound UDP file descriptors for the PSN control/data sockets (test launchers).
10. When comparing audio with Asobi, note Asobi showed intermittent audio cutoffs on the tested network; capture the Kairo desktop audio backend line and `audio_samples`/peak stats alongside any dropout.

## 2. LAN path (PS4 / PS5)

1. Enable Remote Play on the console (PS5: *Settings → System → Remote Play*; PS4: *Settings → Remote Play Connection Settings*) and rest-mode wake if needed.
2. Discover: `kairo discover` (PS4) / `kairo discover --ps5`.
3. Register with the 8-digit PIN shown under *Link Device* (PS5) / *Add Device* (PS4):
   ```bash
   kairo register <console-ip> --pin <8 digits> --target ps5 \
       --account-id "<base64 8-byte PSN account id>" --save kairo.json
   ```
   Get the account id from `kairo psn login` (`Account-ID`). Use `--target ps4` for PS4 (pre-10 firmware accepts `--online-id`).
4. Stream and decode:
   ```bash
   kairo stream --config kairo.json --decode
   kairo stream --config kairo.json --codec h265 --decode   # PS5
   ```
   Answer the console login PIN prompt or pass `--pin`.
5. Desktop:
   ```bash
   kairo-desktop --config kairo.json
   ```
   Hardware decode logs `FFmpeg decoder ready for H264 (VAAPI|CUDA|VideoToolbox|...)`; force software with `KAIRO_FFMPEG_HW=0`. On macOS the log should say `Metal GPU pipeline ready (Apple ...)`; force CPU with `KAIRO_GPU=0`. Press `3` for 4K120 (Motion frame generation auto-enabled; cycle with `B` or Stream Settings).
6. Physical controller: `kairo stream ... --gamepad` or the desktop app. Keyboard `P`/`V` hold PS/Touchpad. Adaptive-trigger and haptics frames log at debug level.
7. Presentation benchmark without a display:
   ```bash
   kairo stream --config kairo.json --decode --output 4k --framegen motion
   ```
   Reports generated-frame count and upscale/framegen timings (Metal `gpu=...ms` on macOS).
8. Check the log for `Senkusha: MTU in ... / out ..., RTT ...` (fallback 1454 / 1 ms if the probe fails).

## 3. What to capture if something fails

- Full `RUST_LOG=debug` log (redact tokens/keys).
- `kairo psn devices` output; `kairo.json` without secret keys if relevant.
- Packet capture (`tcpdump`/Wireshark) of TCP 9295 and UDP 9296/9297 (LAN) or the punched UDP ports (PSN).
- Console generation, firmware/RP-Version, NAT/router model, and whether UPnP is enabled.
