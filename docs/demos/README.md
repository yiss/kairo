# Kairo desktop demo recordings

Recorded on macOS against the built-in mock console (`kairo-desktop --demo`).
The videos are 1600×1024 H.264 MP4 captures of the real GPUI app (captured at
the Retina window resolution and downscaled for sharing). `demo-stream-4k120.mp4`
includes app-decoded audio (the mock console's 440 Hz test tone), recorded via
`KAIRO_RECORD_AUDIO=/path/audio.wav` and muxed with the screen capture.
`demo-ps5-actual.mp4` and `demo-full-flow.mp4` now include the real PS5 audio
captured with `KAIRO_RECORD_AUDIO` and muxed into the videos. The macOS native
titlebar is hidden; recordings were made from an empty working directory so no
local `psn.json` credentials are shown.

| File | What it shows |
|---|---|
| [`demo-home.mp4`](demo-home.mp4) | Home/last-console flow → choose console → searching → controller help → logged-out PSN screen. |
| [`demo-pin.mp4`](demo-pin.mp4) | `--demo --auto-connect --ask-pin`: PIN keypad, entering the 8-digit PIN, connecting and starting the stream. |
| [`demo-stream-4k120.mp4`](demo-stream-4k120.mp4) | Streaming the mock console, opening Stream Settings, selecting **4K 120Hz** (auto-enables Motion frame generation), then interacting with the touch controller overlay. HUD shows `3840×2160 · 120 Hz · FG`. |
| [`demo-controller.mp4`](demo-controller.mp4) | Touch-controller overlay interactions: face buttons, analog stick drags and PS button. |
| [`demo-ps5-actual.mp4`](demo-ps5-actual.mp4) | Actual PS5 Remote Play stream over PSN in the Kairo desktop app. Personal/sensitive regions are blurred (profile avatar/name, friends list, activity/messages cards, and the Kairo session ID). |
| [`demo-full-flow.mp4`](demo-full-flow.mp4) | Full-flow demo: home → PSN Remote Play → PSN login/authentication modal → saved PSN session/device list → actual PS5 stream. Sensitive fields (login URL, account id, console name, PS5 profile/friends/messages, session ID) are blurred. The auth UI and PS5 stream are joined with a short crossfade. |
