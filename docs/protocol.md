# Remote Play protocol notes

These notes summarise the wire protocol as implemented in this workspace. The
reference behaviour was taken from chiaki-ng's `lib/src` (AGPL-3.0); module
docs in the crates point at the specific source files.

## Ports and channels

| Channel | Transport | Port | Purpose |
|---|---|---|---|
| Discovery | UDP broadcast | 987 (PS4), 9302 (PS5) | `SRCH` / `WAKEUP` datagrams |
| Session-init | TCP | 9295 | `GET /sie/{ps4,ps5}/rp/sess/init` (pre-10 PS4: `/sce/rp/session`) |
| Registration | TCP | 9295 | `POST .../sess/rgst` with 8-digit PIN |
| CTRL | TCP | 9295 | Encrypted control channel (session id, PIN, heartbeats) |
| Stream (Takion) | UDP | 9296 | Handshake, protobuf data channel, video/audio, feedback |
| Senkusha | UDP | 9297 | MTU/RTT probe (implemented; falls back to 1454 / 1 ms) |

Discovery response codes: `200` = ready, `620` = standby. Target selection
uses `device-discovery-protocol-version` (`00030010` = PS5) and
`system-version` (e.g. `8050001` → PS5 1.0, `8000000` → PS4 10.0, `7000000` →
PS4 9.0, lower → PS4 8.0).

## Targets and RP-Version

| Target | RP-Version | Takion version |
|---|---|---|
| PS4 8.0 | `8.0` | 9 |
| PS4 9.0 | `9.0` | 9 |
| PS4 10.0 | `10.0` | 9 |
| PS5 1.0 | `1.0` | 12 |

If a session request fails with `RP-Application-Reason` `0x80108b11`
(RP-Version) or `0x80108bff` (unknown) and reports a different `RP-Version`,
the request is retried with the reported target (a bogus `5.0` maps to PS4
9.0). Other reasons: `0x80108b09` registration failed, `0x80108b02` invalid
PSN id, `0x80108b10` already in use, `0x80108b15` crashed.

## Cryptography

### RPCrypt (`kairo-crypto::rpcrypt`)

AES-128-CFB128. Two 16-byte values are derived from the console's 16-byte
`RP-Nonce` and the long-term `RP-Key` ("morning"):

- `bright` — the AES key
- `ambassador` — HMAC input for per-packet IVs

Derivation uses target-specific tables (PS4 < 10 has a closed-form variant;
PS4 ≥ 10 and PS5 index 0x70-byte tables by `nonce[0] >> 3` and
`nonce[7] >> 3`). For registration the tables are indexed by bytes taken
from the payload prefix (`0x41 & 0x1f = 1`, `0x41 >> 3 = 8`) and the PIN is
XORed into the key.

```
IV(counter) = HMAC-SHA256(hmac_key[target], ambassador || counter_be)[..16]
```

HMAC keys differ for PS4 < 10, PS4 ≥ 10 and PS5. Packet counters are 64-bit
and independent per direction (CTRL uses counter 0 for the first header
field and increments per encrypted payload; LaunchSpec uses counter 0).

### Registration payload

`0x1e0` bytes of `'A'` with two aeropause halves patched in at `0xc7..0xcf`
and `0x191..0x199` (PS4 ≥ 10 / PS5) or a 16-byte aeropause at `0x11c`
(PS4 < 10), followed by an RPCrypt-encrypted inner header:

```
Client-Type: <client type>\r\nNp-AccountId: <base64 8 bytes>\r\n
```

The response body is an RPCrypt-encrypted (counter 0) header block with
`PS4/PS5-RegistKey` (16 bytes hex), `RP-Key` (16 bytes hex), `PS4/PS5-Mac`,
`RP-KeyType` and the nickname. The wake-up credential is the first 8 bytes of
the regist key as a big-endian `u64`.

### ECDH and GKCrypt (`kairo-crypto::ecdh`, `gkcrypt`)

The stream handshake uses ephemeral secp256k1 keys. Each side sends its
uncompressed public key (65 bytes) and `HMAC-SHA256(handshake_key, pubkey)`
(32 bytes). The shared secret is the 32-byte X coordinate.

Both stream directions use GKCrypt:

- Key/IV: `HMAC-SHA256(ecdh_secret, [1, index, 0] || handshake_key || [1, 0])`
  split into `key_base` (16) and `iv` (16). `index` is 2 for client→console
  and 3 for console→client.
- Encryption: AES-128-CTR with a *little-endian* 16-byte counter block
  (`iv + key_pos / 16`) and AES-ECB of that block as keystream.
- GMAC: AES-128-GCM with a 16-byte nonce `iv + key_pos/16`, AAD-only and a
  4-byte tag. The GMAC key is refreshed every 45000 key positions.
- Key positions advance by `n + n % 16` for `n` bytes of data payload (or
  the full packet size for DATA_ACK/congestion, payload + 16 for feedback).
- AV payloads are encrypted starting at `key_pos + 16`.

### FEC (`kairo-crypto::fec`)

Video frames are Cauchy Reed-Solomon coded over GF(2^8) (polynomial `0x11d`).
Coding matrix: `C[i][j] = 1 / (i XOR (m + j))`. Decoding solves the k×k
system of surviving rows (data rows are the identity matrix), recovering up
to `m` erasures. Validated against 64 real console test cases.

## Session and CTRL flow

1. **Session-init** over TCP: headers `RP-Registkey` (hex, trimmed at the
   first NUL), `Rp-Version`, `User-Agent: remoteplay Windows`. Success gives
   `RP-Nonce` (base64, 16 bytes).
2. **CTRL handshake** over a second TCP connection: `GET .../sess/ctrl` with
   `RP-Auth` (RPCrypt(regist_key, 0)), `RP-Did` (RPCrypt(did, 1)),
   `RP-OSType` (RPCrypt("Win10.0.0\0", 2)), `RP-StartBitrate`
   (RPCrypt(0000, 3)), and on PS5 `RP-StreamingType` (RPCrypt(u32 LE 1/2/3
   for AVC/HEVC/HDR, 4)) plus `RP-PadProcNo: 3`. Local counters start at 4
   (PS4) or 5 (PS5).
3. **CTRL messages**: `[len u32 BE][type u16 BE][0u16][payload]`; non-empty
   payloads are RPCrypt-encrypted with independent local/remote counters
   (empty payloads, e.g. heartbeats, are not encrypted and do not advance the
   counter).

| Type | Direction | Meaning |
|---|---|---|
| `0x4` / `0x8004` | C→P / P→C | login PIN request / reply (ASCII PIN) |
| `0x5` | P→C | login state (0 success, 1 PIN incorrect) |
| `0x33` | P→C | session id: `0x4a` marker + 24..79 alphanumeric chars |
| `0xfe` / `0x1fe` | P→C / C→P | heartbeat request / reply |
| `0x13`, `0x11` | C→P | DualSense feature enable |
| `0xd`, `0x20` | C→P | keyboard enable / toggle |
| `0x36` | C→P | microphone mute toggle |
| `0x910` | C→P | display devices |
| `0x34` | P→C | switch-to-stream ack (PSN/RUDP path only) |

After the session id, the client sends `enable_features` (DualSense, keyboard,
two mic toggles, display devices) and proceeds to the stream.

## Takion stream (UDP 9296)

### Handshake

`CONTROL` packets: `[type 0][16-byte message header][payload]` where the
header is `tag u32 BE | gmac 4 | key_pos u32 BE | chunk_type u8 | flags u8 |
payload_size u16 BE` and `payload_size = payload_data_size + 4`.

1. Client sends `INIT` with its tag, `a_rwnd = 0x19000`, 100/100 streams and
   `initial_seq = tag_local`.
2. Console answers `INIT_ACK` with its tag, window/streams, and a 32-byte
   cookie.
3. Client sends `COOKIE`; console answers `COOKIE_ACK`.

Messages from a peer carry the *receiver's* tag. After the handshake the
client's `tag_remote` is the console's tag and is used as the initial
sequence number for data messages.

### BIG / BANG / STREAMINFO

- Client sends `BIG` (protobuf `TakionMessage` type 0): client version,
  session id, base64(RPCrypt(LaunchSpec JSON + NUL, counter 0)), four zero
  bytes for `encrypted_key`, ECDH public key and signature. The protobuf is
  split into DATA messages (channel 1): the first has a 9-byte data header,
  continuations have an 8-byte header; all but the last have flags 0, the
  last flags 1. Fragments are sized with `mtu - 26` (first) and `mtu - 25`
  where `mtu = min(mtu_in, mtu_out) - 50`.
- The LaunchSpec carries resolution, fps, bitrate, codec, MTU/RTT and the
  base64 `handshakeKey` (16 random bytes).
- Console answers `BANG` with its ECDH key/signature; both sides derive the
  shared secret and install GKCrypt. From here on every packet with a GMAC
  slot is authenticated; AV payloads are decrypted.
- Console sends `STREAMINFO`: video resolutions with SPS/PPS headers and the
  14-byte audio header. Client replies with `STREAMINFOACK` (channel 9),
  `CONTROLLERCONNECTION` (channel 1, DualSense=6 / DualShock4=2) and a
  microphone `STREAMINFO` announcing 1 channel, 16-bit, 48 kHz, 480 samples.
- Heartbeats (protobuf type 3) are sent on channel 1 every second.

DATA messages are acknowledged with `DATA_ACK` carrying the cumulative
sequence number. Out-of-order/lost handling is left to the console.

### Data messages

A DATA chunk payload starts with `seq u32 BE | channel u16 | 0u16 |
data_type u8` followed by data. Data types: 0 protobuf, 7 rumble
(`[unknown, left, right]`), 9 pad info, 11 trigger effects. Multi-chunk
protobuf messages are reassembled using the chunk flags (bit 0 = last).

Protobuf messages used: `BIG(0)`, `BANG(1)`, `INFO(2)`, `HEARTBEAT(3)`,
`CORRUPTFRAME(5)`, `DISCONNECT(8)`, `SENKUSHA(12)`, `STREAMINFO(13)`,
`STREAMINFOACK(14)`, `CONNECTIONQUALITY(16)`, `CONTROLLERCONNECTION(21)`,
`IDRREQUEST(25)`, `TAKIONPROTOCOLREQUEST(31)` / `ACK(32)`. The schema is
`tkproto.TakionMessage` (chiaki-ng `lib/protobuf/takion.proto`).

### AV packets

`buf[0] & 0xf`: 2 = video, 3 = audio. `(buf[0] >> 4) & 1` signals NALU info
structs. Fields (v9/v12): `packet_index u16`, `frame_index u16`, packed
dword (video: `unit_index(11) | (total-1)(11) | fec(10)`; audio:
`unit_index(8) | (total-1)(8) | unit_size(8) | fec_count(4) |
source_count(4)`), `codec u8` (audio = 5), `key_pos u32` (low word; the high
word is reconstructed by `KeyState`), then a video section (3 bytes:
`word_at_0x18`, `adaptive_stream_index = byte >> 5`) or an audio byte, an
optional 3-byte NALU-info block and, for v12 audio, a haptics flag byte
(`0x02` = haptics). Header sizes: video 0x17, audio 0x12 (v9) / 0x13 (v12),
plus the leading type byte.

### Video frames

A frame has `total - fec` source units and `fec` FEC units. Each source unit
starts with a `u16 BE` padding value; the NAL data is the unit minus that
padding (at least the 2 length bytes). Missing source units are recovered
from FEC; the resulting Annex-B access unit is handed to the decoder.

The video receiver tracks 16 reference frames, parses the slice header to
distinguish I and P slices and the reference index (H.264/H.265 bitstream
parser), requests an IDR when FEC fails, and reports corrupt frame ranges.
Video AV packets pass through a 64-entry reorder queue keyed by
`packet_index`; if the head is missing for more than 16 ms the queue skips
to the first buffered packet.

### Audio

Audio packets carry 1..n Opus units per frame. A small jitter buffer (8
slots, prefill 3) reorders frames, delivers them in sequence and emits
concealment events for gaps when newer audio is buffered.

### Feedback (client → console)

- **Feedback state** (packet type 6): `[type][seq u16][count-1 u8][key_pos
  u32][gmac 4][payload]`. The payload is 0x19 bytes (v9) or 0x1c (v12):
  `0xa0`, gyro (3 × u16 LE, ±30 → 0..0xffff), accel (3 × u16 LE, ±5),
  compressed orientation quaternion (u32 LE), sticks (4 × i16 BE), and for
  v12 `00 00 01`. Sent when sticks/motion change, at most every 200 ms.
- **Feedback history** (packet type 1): same 12-byte header, payload is a
  concatenation of 2–5 byte events, newest first. Buttons: `80 <code>
  [state]`; touch: `d0/c0 id x y`; analog L2/R2 use codes `86`/`87` with the
  trigger value. Each event takes the next history sequence number; the
  packet carries the newest event's number and the event count. After the
  newest packet the same packet is repeated at +20/50/100/200 ms.
- Feedback packets encrypt their payload at `key_pos + 16`, write the key
  position at offset 4 and the GMAC at offset 8 (they do not use the generic
  packet MAC layout).

## Known deviations / shortcuts in this implementation

- **Senkusha** runs on UDP 9297 for LAN sessions and over the punched data
  socket for PSN sessions; MTU/RTT fall back to 1454 / 1 ms if probing fails.
- **PSN remote play** is implemented (push notifications, OFFER/ACCEPT,
  STUN/UPnP, 88-byte hole punching, RUDP registration/session-init/CTRL) and
  has been validated against a physical PS5 over the internet.
- **Keyboard channel** (`CTRL 0x0d`) is intentionally disabled: a real PS5
  treats it as an early switch-to-stream request and crashes Remote Play
  (`0x80108b15`). Local keyboard/gamepad input is sent as feedback packets.
- **H.265** can be requested (PS5 `RP-StreamingType`) and decoded through the
  FFmpeg backend; HDR metadata handling is still partial.
- **Opus audio** is decoded to PCM with `opus1` and sent to `cpal`/the CLI
  statistics path.
- **LaunchSpec (`BIG`)** follows chiaki-ng's encryption: encrypt a zero buffer
  with RPCrypt counter 0 and XOR the JSON plaintext into the keystream.
