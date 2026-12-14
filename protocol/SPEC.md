# PS HID Bridge – Protocol v1

This document describes the UDP packets between the desktop app and the board. There are three implementations:

- firmware in C (`firmware/src/core/`)
- desktop core in Rust (`desktop/core/src/protocol.rs`)
- Python reference (`protocol/tools/pshb_proto.py`)

All three are checked against the shared test vectors in `protocol/vectors/`.

A walk-through in plain words (what goes when, and what happens when something goes wrong) is in [docs/protocol.md](../docs/protocol.md).

## Overview

- Transport: UDP over IPv4; the board listens on port **45045** (configurable in the web interface; a change restarts the board).
- Every packet is encrypted and authenticated with **ChaCha20-Poly1305** (RFC 8439) and a **pre-shared key** (256 bit).
- All numbers are **little endian**.
- The board silently drops packets with a bad tag, an old counter or a foreign sender IP, and only counts them. For a wrong session it answers with a session hint at most every 100 ms (see "Processing on the board").

## Packet layout

| Offset | Size | Field | Content |
|---|---|---|---|
| 0 | 1 | version | `0x01` |
| 1 | 1 | type | see below |
| 2 | 8 | counter | u64, sender's sequence number |
| 10 | n | payload | encrypted, length depends on the type |
| 10+n | 16 | tag | Poly1305 |

The first 10 bytes (version, type, counter) are not encrypted but enter the tag as **associated data**, so they cannot be changed without the check failing.

| Type | Name | Direction | Payload | Packet length |
|---|---|---|---|---|
| `0x01` | INPUT | app → board | 23 B | 49 B |
| `0x02` | HEARTBEAT | app → board | 23 B | 49 B |
| `0x03` | PING | app → board | 12 B | 38 B |
| `0x04` | PONG | board → app | 49 B | 75 B |
| `0x05` | PING_TIMED | app → board | 12 B | 38 B |
| `0x06` | PONG_TIMED | board → app | 65 B | 91 B |
| `0x07` | MOVED | board → app | 16 B | 42 B |

### Nonce

The 12-byte nonce is built from the direction and the counter:

| Offset | Size | Content |
|---|---|---|
| 0 | 4 | direction, u32: `1` = app → board, `2` = board → app |
| 4 | 8 | counter from the header, u64 |

Both directions use the same key. Because the direction is part of the nonce, app and board nonces can never collide.

**A nonce must never be used twice with the same key.** Therefore:

- **App:** counter = `max(last + 1, current Unix time in µs, floor stored at start)`. A new floor `counter + 60 s` is saved before the counter gets within 30 s of the stored one, so the counter stays unique across app restarts and clocks that are set back. The counter file is locked while a program uses it, and so is the key itself for the whole PC (an abstract Unix socket named after a hash of the key), so two programs on the same PC (GUI and CLI, also of different users) cannot send with the same key at once. If the floor cannot be saved (disk full, read-only), the app shows it and tries again every second.
- **Board:** the counter starts at a random value from the TRNG on every boot (limited to 62 bits) and counts up.
- **One sending PC per key at a time:** the app's counter comes from the clock, so two PCs sending with the same key at the same time could pick the same counter, i.e. the same nonce. The board would refuse the second packet as a replay, but both would be on the network. Switch the bridge off on one PC before using it on another (the locks only cover programs on the same PC).

## Payloads

### INPUT and HEARTBEAT (23 bytes)

| Offset | Size | Field | Content |
|---|---|---|---|
| 0 | 8 | session_id | u64, the board's session (from PONG) |
| 8 | 1 | flags | bit 0 = RELEASE_ALL: release everything, ignore the other fields |
| 9 | 1 | mods | modifier bits as in the HID keyboard report (bit 0 = left Ctrl … bit 7 = right GUI) |
| 10 | 6 | keys | up to 6 pressed keys, HID usage page 0x07, unused = 0; with more than 6 keys all six = `0x01` (ErrorRollOver) |
| 16 | 1 | buttons | mouse buttons: bit 0 left, 1 right, 2 middle, 3 back, 4 forward |
| 17 | 2 | dx | i16, relative mouse motion |
| 19 | 2 | dy | i16 |
| 21 | 1 | wheel | i8, vertical wheel |
| 22 | 1 | pan | i8, horizontal wheel |

- Keyboard and mouse buttons are **absolute state**: every packet contains all keys currently pressed, so a lost packet is corrected by the next one. Every distinct state is sent (and reported over USB) in order, so even a key tap shorter than a millisecond arrives. Within limits:
  - The app keeps up to 64 states waiting to be sent; beyond that it drops the oldest. States from before it knows the board's session are not sent (the first packet of a session carries the current state).
  - The board keeps up to 8 states each for the keyboard and the mouse buttons until the host fetches them; when full, the newest waiting entry is overwritten.
  - Keyboard and mouse are separate USB interfaces: a key change and a button change keep their own order, not their order relative to each other.
- Motion and wheels are **relative**: the board adds them up and passes them on through the USB reports; what does not fit into one report goes into the next. It drops what it has summed up when it releases everything (failsafe, `RELEASE_ALL`, USB disconnected or suspended), and its sum stops at four full reports per axis (±4 × 32767), so a host that stops fetching does not get all of it at once later. Motion in a packet that the app's network stack refuses (send buffer full) is lost.
- HEARTBEAT has the same layout. The app sends it while the bridge is active and nothing else was sent for 50 ms. It carries the full key state and `dx = dy = wheel = pan = 0`.

### PING (12 bytes)

| Offset | Size | Field | Content |
|---|---|---|---|
| 0 | 8 | t_app_us | u64, app's send time (any monotonic clock) |
| 8 | 4 | seq | u32, sequence number |

PING does not need a session id; the app learns the session from the answer.

### PONG (49 bytes)

| Offset | Size | Field | Content |
|---|---|---|---|
| 0 | 8 | t_app_us | echo from PING (0 for a session hint, see below) |
| 8 | 4 | seq | echo from PING |
| 12 | 8 | session_id | the board's current session |
| 20 | 4 | fw_version | `0xMMmmpppp`: major (8 bit), minor (8 bit), patch (16 bit, the number of commits since MAJOR.MINOR changed) |
| 24 | 4 | uptime_ms | time since boot |
| 28 | 1 | status | bit 0 USB connected, bit 1 USB suspended, bit 2 failsafe active, bit 3 no partition table (firmware updates overwrite the running firmware, no fallback slot), bit 4 the board answers PING_TIMED, bit 7 unencrypted debug firmware |
| 29 | 4 | rx_ok | valid packets |
| 33 | 4 | rx_auth_fail | bad tag or no key set |
| 37 | 4 | rx_replay | counter not greater than the last one, or wrong session |
| 41 | 4 | rx_filtered | foreign sender IP |
| 45 | 4 | rx_malformed | wrong length, version or unknown type |

### PING_TIMED and PONG_TIMED (one-way time)

PING_TIMED has the layout of PING; the board answers it with PONG_TIMED, which is a PONG (49 bytes, same fields) followed by two time stamps of the board's clock, in microseconds since it started:

| Offset | Size | Field | Content |
|---|---|---|---|
| 0 | 49 | | as PONG |
| 49 | 8 | board_rx_us | u64, when the PING arrived (the network chip's interrupt) |
| 57 | 8 | board_tx_us | u64, when the answer was built (just before it is encrypted and sent) |

With them the app can take the board's processing time (`board_tx_us - board_rx_us`) out of the round trip and estimate the one-way time app → board, which input packets take. Board and app have no common clock; the app estimates the offset between the two clocks (and its drift) from the fastest answers, assuming that those took equally long in both directions. Encrypting and sending the answer after `board_tx_us` (some 20–30 µs on the board) counts as network time on the way back.

Only boards that set status bit 4 in their PONGs answer PING_TIMED; the app sends it only to them (older boards count an unknown type as malformed). Everything a PONG does, a PONG_TIMED does as well (session, connection, round trip).

### MOVED (16 bytes)

The board's address is about to change: its DHCP server gave it another one (a renewal with another address, or a new lease after a NAK while the old address is still in use). Before it switches, the board tells the app, unasked, **from the old address and the input port**: the app's socket takes packets only from the address it sends to, and a firewall on the PC lets them in as answers.

| Offset | Size | Field | Content |
|---|---|---|---|
| 0 | 8 | session_id | the board's current session |
| 8 | 4 | ip | the new IPv4 address, a.b.c.d in this order |
| 12 | 2 | udp_port | u16, the input port (unchanged) |
| 14 | 2 | reserved | 0 |

- It goes to the sender (IP and port) of the last packet that passed the tag check, if that came within the last 30 s; without such an app the board switches without a word. It is sealed like a PONG, with the next value of the board's counter.
- Twice in a row (one may be lost), then once more from the new address: the network chip asks the PC for its MAC address first (ARP), so the PC knows at once where the new address is (its own request may have reached the board before the switch). The app ignores the repeats.
- The board waits at most 20 ms for this before it takes the new address. Without the old address (the lease ended, the link was down, a conflict) there is nothing to send from: the app looks for the board itself (see "Behaviour of the app").

## Processing on the board

For every received packet the board checks, in this order:

1. Length at least header + tag, version `0x01`, type INPUT, HEARTBEAT, PING or PING_TIMED (the board's own types, PONG, PONG_TIMED and MOVED, are refused), length matches the type. Otherwise `rx_malformed`.
2. Sender IP inside the allowed address or subnet (if a sender filter is configured, e.g. `192.168.1.20` or `192.168.1.0/24`). Otherwise `rx_filtered`.
3. `counter > last valid counter`. Otherwise `rx_replay`. This check is cheap and therefore comes before the cryptography.
4. Verify the tag and decrypt. Otherwise `rx_auth_fail`.
5. Only now: `last valid counter = counter`, and the sender (IP and port) is where a MOVED would go. A forged packet can therefore neither push the counter up nor redirect a MOVED.
6. INPUT/HEARTBEAT: `session_id` must match the current session. Otherwise `rx_replay`; at most every 100 ms (one limit for all senders together) the board answers with a PONG with `t_app_us = seq = 0` as a **session hint**, so the app learns at once that the session changed. A hint is always a plain PONG, also for a sender that uses PING_TIMED.
7. PING: PONG to the sender (IP and port of the received packet); PING_TIMED: PONG_TIMED. If the network chip is still sending the previous answer, the new one is dropped; the next ping gets one.

The board creates a new **session id** from the TRNG on every boot. After a restart every previously recorded input packet is worthless, even though the board's own counter starts over.

## Failsafe

- If no valid INPUT or HEARTBEAT arrives for **250 ms**, the board releases all keys and mouse buttons (status bit 2).
- The same happens when the PlayStation disconnects the USB port or puts it into rest mode.
- The next valid packet restores the state.
- A `RELEASE_ALL` counts as valid input: status bit 2 is clear for the 250 ms after it, then the failsafe sets it again (nothing is pressed either way).

## Behaviour of the app

1. Send PING every 250 ms until a PONG arrives; take the `session_id` from it.
2. Send an INPUT on every change, on average at most one per 0.8 ms (three in a row are allowed). A 1000 Hz mouse is never held back that way, also not when its clock runs a little fast or key changes come in between; with exactly one per millisecond, one key change during continuous motion would make every mouse report after it wait. Motion that has to wait is summed up; whatever does not fit into i16 (i8 for the wheels) goes into the next packet.
3. While the bridge is active: HEARTBEAT if no INPUT or HEARTBEAT was sent for 50 ms (pings do not count).
4. PING every second (every 200 ms while the latency view is open); PING_TIMED instead once a PONG has status bit 4, as long as the last PONG is less than 2 s old. If the `session_id` in a PONG changes, use the new one from now on and send the full state again.
5. When deactivating, on "release all" and when closing: INPUT with `RELEASE_ALL`, once.

A PONG counts only if it opens with the key and its `t_app_us` is from the last 2 s (and not in the future); other authentic PONGs are counted as stale. The app is "connected" while the last PONG that counted is less than 3 s old. A session hint does not switch the session by itself (it answers no ping, so a recorded one could be replayed): when it names another session, the app pings at once (at most every 5 ms), and the answer switches the session.

**The board moves.** A MOVED counts only if it opens with the key, names the current session and its counter is higher than that of every PONG or MOVED of this session that counted before (the board's counter only rises within a session, so a recorded MOVED never counts again). Then the app sends to the new address at once and pings there; the bridge stays as it is (on stays on, the state is the same). Without a notice, the app looks for the board when it has not answered for 1.5 s (bridge on or off), round after round without a pause until it answers again:

1. Discovery (below) for the board's MAC address, learned from the board's discovery answer once it answered with the key. The desktop app asks the network all the time anyway (round after round, see Discovery) and finds the board in that list the moment it answers at its new address; `pshb-cli` asks in each round itself, and the first matching answer ends the wait.
2. Its name, if it is set up under one (e.g. `ps-hid-bridge-96c33d.local`), looked up at most once a second. An address from a name is only a candidate: DNS and mDNS caches may still give the old address. The old address is skipped, any other must answer discovery with the board's MAC address.

After a switch the board has 3 s to answer a ping there, else the search goes on.

## Unencrypted debug mode (version 0)

Only the debug image `ps-hid-bridge-plain.uf2` and the simulator with `--plaintext` accept packets with version `0x00`. They have the same header and payloads, but no encryption and no tag. Counter and session are not checked in this mode (the sender filter is). Answers are also sent as version 0. Status bit 7 shows this mode.

## Firmware update with the key

Besides the web interface (login), the app and `pshb-cli` can install firmware over HTTP (port 80) by proving that they know the pre-shared key. BLAKE2b-256 with a key, as in RFC 7693 (`crypto_blake2b_keyed` in Monocypher, `hashlib.blake2b(key=…, digest_size=32)` in Python):

- `K_ota = BLAKE2b-256(key = PSK, message = "pshb-ota-key-v1")`: its own key, so the packet key is used for nothing else.
- `GET /api/ota/challenge` (no login) returns `{"nonce": "<32 hex digits>"}`: 16 random bytes, valid for 60 seconds and for one upload or signed request. The board keeps the last four, so several programs (the app, `pshb-cli`, an update) can each use their own; firmware before 1.0.30 kept only the last one. When all four are taken, a new one replaces the oldest of those the same address asked for (from 1.0.58), so a program asking again and again cannot push out another's. Without a key on the board the answer is 403.
- `POST /api/ota` with the UF2 file as body and these headers (each MAC/hash as 64 hex digits):
  - `X-PSHB-Nonce: <32 hex digits>`: the challenge used. Without it the board takes the newest one (older clients).
  - `X-PSHB-CRC32: <hex>`
  - `X-PSHB-OTA-Hash`: `H = BLAKE2b-256(body)` (no key)
  - `X-PSHB-OTA-Auth2`: `BLAKE2b-256(key = K_ota, message = "pshb-ota-v2" || nonce || length of the body (u32 LE) || H)`
  - `X-PSHB-OTA-Auth`: `BLAKE2b-256(key = K_ota, message = "pshb-ota-v1" || nonce || length of the body (u32 LE) || body)`. This is the old signature; firmware before 1.0.9 checks only this one, newer firmware ignores it. Clients send it as long as such boards may be around.
- The board checks `X-PSHB-OTA-Auth2` (in constant time) **before anything is written to the flash**; a right signature uses up the challenge. (Firmware before 1.0.58 used it up also when the signature was wrong, so anyone in the network could take the app's challenge away.) A challenge it does not know (any more) gives 403 "Challenge missing or expired": fetch a new one and try again. An upload refused before its body has arrived gets its answer all the same: the board reads the rest of the body and throws it away. A wrong signature gives 403 "Signature does not match"; a request with only `X-PSHB-OTA-Auth` gives 403 "Please update the app". While the data is written to the inactive slot, the board hashes it and compares the result with `X-PSHB-OTA-Hash` before anything is activated (403 "The file does not match its signature"). Then the usual checks follow (CRC, UF2 contents), and the board restarts into the new firmware as with an upload from the web interface.

The signature covers the whole file through its hash, not only the CRC (a CRC can be forged), and the challenge makes a recorded upload worthless (no downgrade by replaying it). Checking it before writing matters: firmware before 1.0.9 checked the old signature only after the whole file, so anyone in the network could write a file into the flash (refused afterwards, but written). Whoever knows the key can install firmware, which is why the key never leaves the PC and the board's web interface.

## Signed requests (status, diagnostics, clock)

The app reads the board's status and latency diagnostics and sets its clock speeds with the key instead of the web password, over the same HTTP interface:

- A fresh challenge (`GET /api/ota/challenge`, as above; valid for one signed request or upload, 60 seconds).
- The request carries `X-PSHB-Auth: <64 hex digits>` = `BLAKE2b-256(key = K_ota, message = "pshb-req-v1" || nonce || method || " " || path || "\n" || body)` (method `GET` or `POST`, the path without query, the body as sent; empty for GET), and `X-PSHB-Nonce` as for an upload. POST requests also carry `X-PSHB: 1` like every POST. Other methods are refused (405) before a challenge is used up.
- Allowed with a signature: `GET /api/status`, `GET /api/diag`, `POST /api/diag/reset`, `POST /api/clock`, `POST /api/name`. Anything else answers 403 "Not allowed with a signature": password, key, network settings and firmware keep their own ways in. A wrong signature or a used-up challenge answers 403.

Clock speeds:

- `GET /api/clock` (no login, nothing secret): `{"cpu_mhz": 150|200, "spi_fast": bool, "cpu_hz": …, "spi_hz": …, "cpu_fell_back": bool, "spi_fast_failed": bool}` -- the setting and what runs. `cpu_fell_back`: 200 MHz is set, but the last start at 200 MHz did not get through its trial (the board restarted by itself within 10 s), so it runs at 150 MHz and the setting is back at 150. `spi_fast_failed`: the fast SPI clock failed its self-test at start.
- `POST /api/clock` (logged in or signed) with `{"cpu_mhz": 150|200, "spi_fast": bool}` (both optional): answers `{"ok": true, "reboot": bool}`; on a change the board stores it and restarts. 200 MHz is beyond the RP2350's rating. The SPI clock follows the CPU clock: standard 25 MHz; fast 37.5 MHz at 150 MHz and 33.3 MHz at 200 MHz.

Board name:

- `POST /api/name` (logged in or signed) with `{"name": "…"}`: the name shown in the app, the search and the web interface. At most 31 bytes of UTF-8 after spaces at either end are removed, no control characters; `""` = the default name `ps-hid-bridge-xxxxxx`. Answers `{"ok": true, "name": …, "hostname": …}`, 400 with the reason otherwise. Takes effect at once, no restart.
- The **network name** follows from it: lower-case letters and digits, `ä ö ü ß` as `ae oe ue ss`, everything else one `-`, no `-` at either end, at most 31 characters; the default name if nothing is left ("Wohnzimmer PS5" → `wohnzimmer-ps5`). The board sends it to the router as DHCP host name (option 12, at once with a lease renewal) and accepts it as `Host`, besides its default name.
- `GET /api/status` carries `name` (as shown), `name_set` (a name of its own), `default_name`, `hostname` (the network name) and `local_name`: the mDNS name it answers to right now (`<network name>.local`, the default one after a conflict; `""` while it checks the name or when both are taken). The app keeps that name instead of the address in its settings once it leads to the board on the PC.

## Host header

Against DNS rebinding (a web page whose name is pointed at the board's address would otherwise be the board's origin in the browser), the board answers 421 to every request whose `Host` is neither an IPv4 or IPv6 address (with or without port), nor `localhost`, nor its default name `ps-hid-bridge-xxxxxx`, nor its network name (the name it registers with DHCP, see "Board name"). The name may be followed only by a domain for the local network: `.local`, `.lan`, `.home`, `.home.arpa`, `.internal`, `.intranet`, `.corp`, `.localdomain`, `.fritz.box` or `.speedport.ip` (case ignored, also with a final dot), e.g. `ps-hid-bridge-a1b2c3.fritz.box`; under any domain, a page's own name (`<name>.attacker.example`) would get in. The 421 answer does not name the board. A request without `Host` is accepted. Clients address the board by its IP address.

## Discovery

So the app finds boards without knowing their address or key, the board answers a search request on its own UDP port **45046** (fixed, independent of the input port). Neither request nor answer is encrypted: anyone in the network learns what the answer holds (see [docs/security.md](../docs/security.md)).

Request, exactly 64 bytes (to a broadcast address or to one address):

| Offset | Size | Field | Content |
|---|---|---|---|
| 0 | 8 | magic | `PSHBDISC` (ASCII) |
| 8 | 1 | version | `0x01` |
| 9 | 1 | type | `0x01` (request) |
| 10 | 54 | zero | |

Answer, 64 bytes, unicast to the sender's address and port:

| Offset | Size | Field | Content |
|---|---|---|---|
| 0 | 8 | magic | `PSHBDISC` |
| 8 | 1 | version | `0x01` |
| 9 | 1 | type | `0x02` (answer) |
| 10 | 1 | flags | bit 0 a key is set, bit 1 static IP address, bit 2 no partition table |
| 11 | 1 | zero | |
| 12 | 6 | mac | the board's MAC address |
| 18 | 2 | udp_port | u16, the input port (45045 unless changed) |
| 20 | 4 | fw_version | u32, `0xMMmmpppp` as in a PONG |
| 24 | 32 | name | UTF-8, NUL-padded: the name the board was given, else `ps-hid-bridge-` and the last three MAC bytes in lower-case hex |
| 56 | 8 | zero | |

Rules:

- Only requests of exactly 64 bytes with this magic, version and type are answered: the answer is never larger than the request (no amplification).
- At most 16 answers per second; further requests are dropped.
- The board answers once it has an address (DHCP or static). Firmware before this feature does not answer.
- The app sends the request to 255.255.255.255, to the broadcast address of each of its IPv4 networks and, in networks of up to 512 addresses, to every address once more. A firewall on the PC (ufw, firewalld) drops answers to a broadcast, which it cannot match to a request it let out; it lets in answers to a request to that address. The desktop app asks all the time, on a thread of its own: one round after the other without a pause (each listens 1 s for answers), to the broadcast addresses, and every 30 s to every address of the small networks too (each address that does not exist costs an ARP request, so not every round). A board that has not answered for 5 s leaves its list. The app keeps the MAC address of the board it uses and finds it in that list when the board no longer answers at its address and did not say where it went (MOVED): see "Behaviour of the app". A running bridge then sends to the new address and stays on.

## Test vectors

`protocol/vectors/v1.json` is generated by `protocol/tools/gen_vectors.py` with fixed keys and counters:

- `aead_rfc8439`: the test vector from RFC 8439, section 2.8.2. It proves that the libraries implement the standard construction.
- `packets`: valid packets of all types and directions, with the decoded fields.
- `invalid`: packets that must fail to open: wrong tag, wrong key, wrong direction, modified header, too short.

`make test` checks that the committed file matches the generator and that C, Rust and Python process all vectors identically.
