# Testing with a real PS4 / PS5

This checklist is for the first hardware bring-up session. Run with debug logs
so protocol deviations are visible:

```bash
export RUST_LOG=info,kairo=debug
```

## 1. LAN path

1. On the console enable Remote Play (PS5: *Settings → System → Remote Play*;
   PS4: *Settings → Remote Play Connection Settings*), and enable waking from
   rest mode if needed.
2. Discover: `kairo discover` (PS4) / `kairo discover --ps5`.
3. Register with the 8-digit PIN shown under *Link Device* (PS5) or *Add
   Device* (PS4):
   ```bash
   kairo register <console-ip> --pin <8 digits> \
       --account-id "<base64 8-byte PSN account id>" --save kairo.json
   ```
   For PS5 / PS4 ≥ 10 obtain the account id with `kairo psn-login` (it prints
   `Account-ID`).
4. Stream and decode:
   ```bash
   kairo stream --config kairo.json --decode
   # 1080p60 H.264, or try H.265 on PS5:
   kairo stream --config kairo.json --codec h265 --decode
   ```
   Answer the console login PIN prompt (or pass `--pin`).
5. Desktop: `kairo-desktop --config kairo.json` (or `--auto-connect`). If the
   GPU supports VAAPI/D3D11VA/VideoToolbox, the log should say
   `FFmpeg decoder ready for H264 (VAAPI)` (or similar) instead of
   `(software)`; force software with `KAIRO_FFMPEG_HW=0` for comparison.
6. Check the log for `Senkusha: MTU in ... / out ..., RTT ...` (the mock
   fallback is 1454 / 1 ms if the probe fails).

## 2. PSN remote play path

1. Log in to PSN:
   ```bash
   kairo psn-login --save psn.json --open
   ```
   Paste the redirect URL back into the terminal (or in the desktop app use
   **PSN Remote Play → Log in to PSN**).
2. Register the console locally once (step 1.3 above; use the account id
   printed by `kairo psn-login`).
3. Switch the client to a different network (e.g. phone hotspot) so the
   console is not discovered locally.
4. List PSN consoles and connect:
   ```bash
   kairo psn-devices --config psn.json
   kairo stream --config kairo.json --psn-config psn.json --decode
   ```
   or in the desktop app: **PSN Remote Play** → select the console.
5. Expected debug logs: `UPnP gateway found ...` or `STUN mapped address ...`
   with increment/random info, `control hole punched`, `PSN registration
   succeeded`, `CTRL connected via PSN RUDP`, `data hole punched`,
   `console switched to stream connection`.
6. If the connection fails on a NAT type, try `KAIRO_PSN_FORCE_PORT_GUESSING=1`
   (port-rewriting NATs) and capture the log + a pcap on UDP 9296/9297 and
   the ephemeral punched ports.

## 3. What to capture if something fails

- Full `RUST_LOG=debug` log from the client (redact tokens/keys if sharing).
- `kairo.json` without the secret keys, and `kairo psn-devices` output.
- A packet capture (`tcpdump`/Wireshark) of TCP 9295 and UDP 9296/9297 (LAN)
  or the punched UDP ports (PSN).
- Console generation, firmware/RP-Version, NAT/router model, and whether UPnP
  is enabled.
