# Remote Play desktop design system

The desktop UI follows the look and feel of the iPad **PS Remote Play** app:
an almost-black canvas, centered minimal flows, white pill primary buttons,
iOS-blue text links, dark rounded modal cards and translucent controls over
the stream. Desktop ergonomics (keyboard navigation, mouse/touch-capable
virtual controller, hover states, explicit shortcut hints) are layered on top
without changing the visual language. Guidance was also checked with the
`ui-skills` CLI (`ibelick/baseline-ui`, `emilkowalski/emil-design-eng`).

## Tokens extracted from the iPad screenshots

All tokens live in `crates/kairo-gpui/src/app.rs` (`mod tokens`).

| Token | Value | Use |
|---|---|---|
| `BG` | `#0B0B0D` | App canvas (sampled from the home/searching screens) |
| `BG_PURE` | `#000000` | Stream letterbox and bottom toolbar |
| `SURFACE` | `#1C1C1E` | Modal cards, settings sheets ("Using Your Controller") |
| `SURFACE_2` | `#2C2C2E` | Circular console buttons, keypad keys, segmented track |
| `SURFACE_3` | `#3A3A3C` | Pressed states, hovered circular buttons, chips |
| `HAIRLINE` | `#FFFFFF14` | Card border |
| `TEXT` | `#FFFFFF` | Headings, button labels, active values |
| `TEXT_SECONDARY` | `#98989F` | Centered instructions, body copy (~60 % white) |
| `TEXT_TERTIARY` | `#636366` | Captions, desktop shortcut hints (~35 % white) |
| `ICON` | `#8E8E93` | Top-bar glyphs |
| `ACCENT` / `ACCENT_HOVER` | `#0A84FF` / `#409CFF` | Blue links ("Other Connections", "Cancel", "Change"), active toggle, keyboard selection ring |
| `ACCENT_SOFT` | `#0A84FF26` | Active PIN slot fill |
| `PILL_BG` / `PILL_BG_HOVER` / `PILL_TEXT` | `#FFFFFF` / `#F2F2F7` / `#000000` | White pill primary buttons |
| `SUCCESS` / `WARNING` / `DANGER` | `#30D158` / `#FFD60A` / `#FF453A` | Status dot, warning, errors |
| `DANGER_SOFT` | `#3A1D1B` | Error banner / PIN error row |
| Touch-overlay glass | SVG assets tinted white at ~30% (`#FFFFFF4D`) with blue active state (`#9AD2FF99`) over layered glow; faint fill baked into the overlay SVGs | Frosted-glass Zacksly PS5 outline controls on the touch-controller overlay |

Only the iOS blue is saturated; everything else is neutral so the video and
the white pill primary action own the attention.

## Typography

- **HarmonyOS Sans** (Huawei, `assets/fonts/HarmonyOS_Sans_{Regular,Medium,Bold}.ttf`,
  loaded at startup via `kairo_gpui::load_fonts`) stands in for SF Pro.
- Scale: modal/hero titles 22–24 px Bold, pill buttons 20 px Bold, centered
  instructions 18–19 px Medium (white while searching, secondary otherwise),
  body copy 15 px / 23 px line height, captions and shortcut hints 11–13 px.
- Numbers in the HUD and settings use tabular-friendly values so digits do not
  reflow the row.

## Iconography

The iPad icons are isolated from the reference screenshots, traced with
Potrace into smooth Bézier paths (see `scripts/trace_icons.py`) and bundled in
`crates/kairo-gpui/assets/icons/*.svg`; `kairo_gpui::Assets` serves them to GPUI
and they use `fill="currentColor"` so the UI tints them.

| Asset | Source in the iPad app |
|---|---|
| `gamepad-outline.svg` | Home screen center glyph (outline controller with two dots) |
| `gamepad-top.svg` | Top-right filled controller glyph |
| `gear-outline.svg` | Top-right / bottom-bar settings cog |
| `console-ps5.svg`, `console-ps4.svg` | "Which do you want to connect to?" circles |
| `chevron-left.svg` | Back button on sub-screens |
| `tablet.svg` | Searching animation device |
| `remote-play-left.svg`, `remote-play-right.svg` | Bottom-bar Remote Play glyphs (with signal rays) |
| `ps-badge.svg`, `ps-logo.svg` | PlayStation badge (bottom bar) and PS glyph (overlay) |
| `mic-mute.svg`, `close.svg` | Bottom-bar mute and disconnect |
| `controller-illustration.svg` | "Using Your Controller" two-tone illustration with callouts 0/1 |

The Solar bold icons from [icons.d2studio.dev](https://icons.d2studio.dev/)
are still bundled for the performance HUD and small settings affordances.

> **QuiverAI note:** the supplied `sk_test_…` key is a QuiverAI *sandbox* key.
> It never reaches a model: `/v1/svgs/vectorizations` returned the deterministic
> "SANDBOX RESULT" placeholder (marked `data-quiverai-sandbox="true"`). The
> icons were therefore traced locally from the isolated screenshot crops with
> Potrace; `scripts/trace_icons.py` can also call QuiverAI with a production
> key and refuses sandbox-marked output.

## Screens

- **Last console** (`home.png`): top-right gamepad/help + gear; centered
  instruction, outline controller, large white pill with the saved console
  (`PS4-Living Room` in the demo), blue "Other Connections" link, and a subtle
  desktop shortcut hint (`Enter Connect · F1 Controller help`).
- **Choose console** (`choose.png`): back chevron, "Which do you want to
  connect to?", two 134 px dark circular buttons with the PS5/PS4 icons and
  labels, desktop hint (`← → Select · Enter Connect · Esc Back`). A blue ring
  appears around the keyboard-selected circle only after arrow keys are used.
- **Searching** (`searching.png`): back chevron, white "Searching for
  connections nearby…", device icon + three animated dots + console icon, blue
  "Cancel" link. After discovery finishes, found consoles appear as white
  pills with a blue "Search Again" link.
- **Using Your Controller** (`controller-help.png`): scrim + `#1C1C1E` card
  with the traced DualSense illustration (callouts 0/1), pairing instructions,
  bullet lists, Hints, a live "connected gamepad" note and a white "OK" pill.
- **Settings** (gear on home): card with console info, stream profile chips,
  and a two-column controls / stream-shortcut reference.
- **PIN dialog** (`pin.png`): scrim + dark card, lock icon, 8 slot boxes
  (active slot has a blue border and soft blue fill), 3×4 keypad with blue
  "Clear" link and white "OK" pill, inline error row; keyboard entry works.
- **PSN Remote Play** (`psn-login.png`): entry from the last-console screen;
  explains the PSN login + console auto-registration flow and offers a white
  "Log in to PSN" pill. Once signed in it lists PSN consoles as white pills
  with Refresh / Switch Account / Back blue links.
- **PSN login modal** (`psn-login-modal.png`): centered card with the
  generated login URL, Open Browser / Copy URL pills, redirect URL input box
  (click to paste from clipboard or type / Ctrl+V), Paste from Clipboard,
  inline error row, white "Create Token" pill and blue "Cancel" link.
- **Streaming** (`stream-native.png`, `stream-settings.png`, `stream-4k120.png`):
  black letterbox, video (zero-copy GPU NV12 surface on macOS), compact glass HUD centred in the top black bar (fps, bitrate, output mode, decode time, and GPU backend/time when active), and the iPad bottom
  toolbar: settings cog on the left;
  Remote Play glyph, PlayStation badge and second Remote Play glyph centered;
  mute and X (disconnect) on the right. The top-right gamepad/gear open the
  controller help and the **centered Stream Settings modal** (Output segmented
  control Native/1440p/4K 120Hz, upscale filter, frame-generation mode
  (Off/Blend/Motion), iOS-style pill toggles for the performance and
  touch-controller overlays, audio/controller status, GPU/CPU presentation
  stats, shortcut hints, white "Done" pill).
- **Toggles** (`toggle_switch`): compact 52×24 pill track with a wide 30×20
  white pill knob inset 2 px (matching the reference switch proportions);
  on = iOS blue `#0A84FF`, off = medium gray `#636366`.
- **Segmented control / tabs** (PS design system): near-black pill track
  (`#060607`, 1 px `#FFFFFF0A` border, 4 px padding) with a `#3A3A3C` pill
  behind the selected segment and bold white labels (`text_size 14`, Bold) for
  both selected and unselected tabs; hover adds a faint white tint to
  unselected tabs.

## Desktop accommodations

The iPad UI is touch-first, so the desktop build adds:

- **Keyboard navigation**: `Enter` connects / chooses / reconnects, `←/→`
  select PS5/PS4, `Esc` goes back or closes modals (and disconnects while
  streaming), `F1` opens controller help.
- **Stream shortcuts**: `1/2/3` select Native / 1440p / 4K 120Hz, `F` cycles
  the upscale filter, `B` cycles frame generation (Off/Blend/Motion), `G`
  toggles the Stream Settings modal, `H` toggles the HUD, `O` toggles the
  touch-controller overlay, `M` toggles mute, `P` holds PS, `V` holds
  Touchpad, `Esc` disconnects.
- **Touch controller overlay** (touch devices; toggle in Stream Settings):
  uses the actual white outline SVG assets from Zacksly's **PS5 Button Icons
  and Controls** pack (CC BY 3.0, `crates/kairo-gpui/assets/overlay/`,
  attribution in `ATTRIBUTION.txt`): shoulder pairs inclined 45° with labels
  following the shape, stacked along the tilt axis with a small gap (L1 above-
  left of L2, R1 above-right of R2), bumpers layered on top; D-pad petals with
  solid direction triangles and
  per-direction active overlays; outlined circle face buttons (△ □ ○ ✕); and
  concentric double-ring analog sticks with a draggable inner knob. Controls
  are kept small and faint so they barely cover the video; pressed controls
  light up iOS blue. Every control is press-and-hold / draggable with touch
  or mouse and merged with keyboard and physical gamepad input (`gilrs`).
  Touchpad/Create/Options are intentionally not drawn in the overlay;
  keyboard shortcuts remain available.
- **Responsive cards**: modals use `w(relative(0.92)).max_w(...)` so they fit
  smaller desktop windows instead of assuming tablet width.
- **Hover/cursor feedback** on every clickable surface; subtle shortcut hints
  in tertiary text on the home flow and in the settings sheets.
