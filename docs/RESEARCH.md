# Research: DG-LAB Coyote 3.0 controller over the v4 socket protocol

Date: 2026-11-19. Status: research only, no implementation yet.

Goal: a Rust web server on port 4000, reachable over the Wi-Fi interface. The user scans a QR code with the DG-LAB 4 app, then builds and controls a playlist of waveforms on a Coyote 3.0 e-stim box. The web UI uses vendored Bootstrap and jQuery and has a clean design.

"Estim 3.0 box" is read as the DG-LAB Coyote 3.0 (device type `COYOTE_030`, BLE name `47L121000`).

## 1. Sources read

All of these are local checkouts under `/home/amouroug/dglab/`.

| Source | What it gave us |
| --- | --- |
| `dglab-websocket-server/v4-server.ts` and `README.md` | Reference relay implementation (Bun/TS). Our Rust relay should port it. |
| `dglab-kit/src/socket/v4/{index,rpc,client,types}.ts` | The controller side of v4: RPC envelope, `device.op`, device and event model. |
| `dglab-kit/README.md`, "V4 Protocol Reference" | The authoritative wire spec. |
| `dglab-kit/src/waveform/coyote.ts` | 24 built-in Coyote waveforms as hex frames. |
| `dglab-bluetooth-protocol/coyote/v3/README.md` | BLE-level meaning of the frame bytes and intensity limits. |
| `dglab-websocket-simple/socket/QA/*` | Confirms the app accepts plain `ws://` as well as `wss://`. |
| `dglab-bluetooth-protocol/paw-prints/README.md` and `extvoltageinput/README.md` | The Pawprint button's Bluetooth protocol (6.14). |
| `dglab-bluetooth-protocol/coyote/v2/README.md` and `coyote/README.md` | The Coyote 2.0's pulse format and how it relates to 3.0's (6.15). |
| `dglab-websocket-simple/socket/DG_WAVES_V2_V3_simple.js` | The same waveforms as 2.0 and 3.0 frames, used to check the conversion (6.15). |

## 2. Topology

```
Browser UI ──http/ws──► Rust server :4000 ◄──ws── DG-LAB 4 app ──BLE──► Coyote 3.0
                         ├─ web UI + static assets
                         ├─ v4 relay  (/v4)
                         └─ built-in controller (a v4 client of its own relay)
```

The v4 relay (`v4-server.ts`) is a dumb router. We are the *controller* (third-party side). The phone app is the *client* ("被控方", the controlled side). Names are confusing in the source, so use these terms consistently:

- **controller**: connects with no `tid`. Gets `hello{clientId}`. That ID is the pairing ID.
- **app client**: connects with `?tid=<controllerId>` (alias `targetId`).

### 2.1 Relay behaviour to port from `v4-server.ts`

- Path: the reference server accepts upgrades only on exactly `PREFIX` (default `/`) and answers anything else with 404. **Ours accepts the relay on any path** (except the page's own `/ui/ws`), because the protocol allows any path and the kit's own example is `/v4/?tid=` with a trailing slash; a stricter rule turns a harmless difference in how the app writes the address into a silent failure. Every upgrade, and every refusal, is logged.
- `hello` frame: sent to every connection on open, with a random 4-byte hex `clientId`, unique in-process.
- Attach: an app client with an unknown `tid` gets `error{code:controller_not_found}` and is closed with **4001**. On success the app gets `controller_attached{clientId}` and the controller gets `client_attached{clientId}`.
- Routing: only `type:"message"` frames are relayed.
  - Controller → app: `{type:message, clientId:<app>, data}` is delivered as `{type:message, data}`.
    - A missing `clientId` returns `error{bad_request}`.
    - An unknown or closed app returns `error{client_not_found, clientId}`.
  - App → controller: `{type:message, data}` is delivered as `{type:message, clientId:<app>, data}`.
- Disconnects:
  - App disconnect: the controller gets `client_disconnected`. If that was the last app, the idle timer restarts.
  - Controller disconnect: each app gets `controller_disconnected` and is closed with **4000**.
- Idle timeout: a controller with no apps for `IDLE_TIMEOUT` (default 300 s) gets `idle_timeout` and is closed with **4002**.
- Liveness:
  - Native WS ping every 10 s. A connection is dropped after 3 missed pongs.
  - `{type:heartbeat}` broadcast every 30 s.
  - The client frame `{type:ping}` gets `{type:pong, ts}`. A client `{type:pong}` is swallowed.
- The relay never parses `data`.

### 2.2 Why embed the relay instead of using a public one

The public relay (`wss://trex.dungeon-lab.cn/v4`) would send stimulation commands through a third party and needs internet. An embedded relay keeps everything on the LAN. The built-in controller should still be a real v4 client that dials a configurable relay URL. The default is the embedded relay on loopback, with a `--relay-url` override. That keeps the controller testable against any relay.

## 3. Pairing and QR code

The app scans a QR code that encodes:

```
https://dungeon-lab.cn/s/?v=1&action=socket&url=<urlencode(ws://<wifi-ip>:4000/v4?tid=<controllerId>)>
```

- The query parameter is `tid`, not `targetId`.
- The app accepts `ws://` (the vendor QA says "both ws and wss are valid"). The README also uses `ws://127.0.0.1:9998` for local development.
- `wss://` is only needed for public deployments or HTTPS pages. Our own UI is plain HTTP, so there is no mixed-content problem.
- The URL host must be the **Wi-Fi interface IP**, not `localhost` and not Tailscale.
  - This machine has `wlp0s20f3` at `192.168.1.133/24`, plus `lo` and `tailscale0` (`100.65.26.72`).
  - Detect the interface from `/sys/class/net/*/wireless`, with the `wl*` name prefix as fallback.
  - Allow a `--public-host` override.
- Generate the QR server-side as SVG with the `qrcode` crate. That avoids a third vendored JS library.
- Old-style prefix `https://www.dungeon-lab.com/app-download.php#DGLAB-SOCKET#<ws-url>` is the v3 format. Don't use it.

## 4. Controller protocol (inside `message.data`)

Envelope, one request in flight per `reqId`:

```json
{ "t": "req", "reqId": "7", "m": "device.op", "data": { ... } }
{ "t": "resp", "reqId": "7", "result": { ... } }
{ "t": "resp", "reqId": "7", "error": "slot_not_found" }
{ "t": "ev", "ev": "devices.snapshot" }
```

### 4.1 Device discovery

- On `controller_attached` the app sends `devices.snapshot` unprompted.
- Later updates: `devices.patch{added[], removed[]}` and `slots.patch{slots:[{slotId, props, slotState}]}`.
  - `slots.patch` is a *diff*, so deep-merge it into the cache by `slotId`.
- `devices.get` is the explicit refresh.
- Device fields:
  - `slotId`, `name`, `type` (`COYOTE_030` for us).
  - `props`: `power` (battery %), `intensityA`, `intensityB`, `connectState`, `version`, `label`. `COYOTE_030` also has `channelAStatus` and `channelBStatus` (the output circuit of each channel: 0 no output or too low to detect, 1 open circuit, 2 normal, 3 output fault, 4 output blocked) and `updateValue`. Source: the "V4 device props / slotState field reference" in `dglab-kit/README.md`. The page and `dgctl.py status` show the circuit status (display only, no warnings). **Not yet seen from a real box.**
  - `slotState` (Coyote): `hasDevice`, `markLight`, and per channel (`channelA`, `channelB`) `isMuted`, `warmUpScale`, `intensityMax` (the current maximum, from the comfort limit), the comfort and absolute limits, an overheat flag with its percentage, and the adaptive-increase settings. The controller uses `intensityMax` as a per-channel cap and shows the limits, mute and overheat (6.13).
  - There is no contact-quality or impedance reading anywhere in V4 or in the Coyote 3.0 Bluetooth protocol; the circuit status above is the only electrode-related signal.
  - `slotState`: `hasDevice` (is BLE connected), `markLight`.
- Only act on devices where `slotState.hasDevice` is true.

### 4.2 `device.op` fields

Common fields: `s` slotId, `c` channel (0 = A, 1 = B), `t` action, `p` priority (0..2, default 1), `d` duration in ms (default 0), `im` replace same-kind tasks.

| `t` | Action | `v` | Lifetime |
| --- | --- | --- | --- |
| 0 | AppendPulseData | `string[]` of hex frames (or `number[][]`) | continuous |
| 3 | AddIntensity | signed delta | one-shot |
| 4 | SetTempIntensity | value, with `d` | continuous, resets to 0 at end |
| 7 | SetIntensity | **must be 0** | one-shot |

`device.op.clear` takes `{}`, `{s}` or `{s, c}`. `c` without `s` is `invalid_params`.

### 4.3 Things that shape the design

1. **There is no absolute "set intensity to N".** `SetIntensity` only accepts `0`. For any other level the controller must send `AddIntensity` with `delta = target − current`. That needs the live `props.intensityA/B` from `slots.patch`, a convergence loop (one request in flight per channel, re-evaluate on each ack or patch), and a server-side clamp to a safety ceiling. See "Safety" below.
2. **`device.op` replies only when the task ends.** The response arrives on completion, clear, replace or disconnect. It is not an ack of queuing. For pulses, never await the reply to decide what to send next. Use `reason` (`completed`, `cleared`, `replaced`, `cancelled`) only as telemetry. One-shot intensity tasks finish within a tick, so their reply works as an ack.
3. **Pulse tasks queue in order** per (device, channel, type, priority). The app consumes one frame per ~100 ms tick. A task also ends when its frames are exhausted, or at `d` ms if `d > 0`. So the controller can keep a short look-ahead queued and get gapless transitions.
4. **Clear is the pause/stop primitive.** `device.op.clear{s,c}` drops everything queued, and the cleared tasks each get a `cleared` reply.
5. **Frame format (`ver` omitted or 3):** each frame is 8 bytes as 16 hex chars: 4 frequency bytes then 4 intensity bytes, 100 ms in total (25 ms per pair).
   - Frequency byte: 10..240. Intensity byte: 0..100.
   - Any out-of-range value on a channel makes the device discard all four pairs of that frame.
   - Input frequency 10..1000 maps to the byte as: 10..100 → same; 101..600 → `(f−100)/5+100`; 601..1000 → `(f−600)/10+200`.
   - Example: `0A0A0A0A00000000` is 10 ms period ×4 at intensity 0.
6. **`reqId`** must be unique among pending requests per app client (`duplicate_request_id` otherwise). A monotonically increasing counter is fine.
7. **Limits.** The highest channel intensity the Coyote 3.0 supports is **200**: the BLE spec gives 0 to 200 for both a channel's intensity and its setting, and treats an out-of-range setting as 0, so no single `AddIntensity` step may exceed 200 (our steps never do, since the max intensity is at most 200).
   - The box also keeps a persistent **soft limit** (0 to 200 per channel) that channel intensity can never exceed. The V4 device `props` do not list it (the app's comfort and absolute limits and `intensityMax` are in `slotState`, but they are the app's limits, not this one), so the controller cannot read the box's own value. If a level does not reach its target after a step, treat that as the box's limit: stop retrying and show the level the box reports.
   - The sources state **no limit on the length of a pulse queue**. The controller never depends on one: about 2 s of playlist frames are queued, and override waveforms are sent in 10 s chunks.
   - Per frame: pulse frequency byte 10 to 240 (input 10 to 1000), pulse intensity byte 0 to 100.

### 4.4 Errors

`duplicate_request_id`, `invalid_params`, `slot_not_found`, `invalid_operate`, `method_not_found`, `internal_error`.

## 5. Waveform library

- `dglab-kit/src/waveform/coyote.ts` holds 24 named waveforms (EXTRUSTION, BUBBLE, RHYTHM, AIR_WAVES, DANCE, CLIMB, SHADE, PULSE, BREATHING, TIDE, PULSATING, QUICK_RUB, GRADUALRUB, HEARTBEAT, COMPRESS, RHYTHMIC, GRAINY, BOUNCY, RIPPLE, RAINFALL, TEMPO_TAP, SIGNAL, TEASE_1, TEASE_2). Each has a `cn`/`en` label and `raw: string[]` of 16-char hex frames, 2 to ~20 frames each (0.2 to 2 s loops).
- They are loop segments. Playing for N seconds means repeating or truncating the frame list to `N × 10` frames.
- Plan: extract the table to a JSON file once (script) and embed it with `include_str!`.
- **License:** `dglab-kit` is **GPL-3.0**; this repo is **MIT**. Decision (2026-11-19): the waveform tables are copied into `web/data/waveforms.json` for **personal, non-commercial use only**. If this repo is ever published or used commercially, revisit: relicense to GPL-3.0, or replace the tables with original waveforms (the frame format is documented in the BLE spec). The extraction dropped the source typos "Extrustion" and "GradualRub" in the display names (ids unchanged).
- UI nicety: the frames carry enough data to draw a small intensity-over-time sparkline per waveform for the library picker.

## 6. Design

### 6.1 Crates

- `axum` (HTTP + WebSocket) on `tokio`.
- `tokio-tungstenite` for the controller's v4 client connection.
- `serde` and `serde_json`.
- `qrcode` for SVG.
- `rust-embed` to bake the vendored assets into one binary.
- `clap` for flags.
- `tracing` for logs.
- The crate registry is reachable (crates.io and npm both return 200).

### 6.2 Modules

- `relay`: port of `v4-server.ts`.
- `controller`: v4 client with an RPC table, a device cache, an intensity convergence loop and the pulse scheduler.
- `playlist`: the playhead and transport state.
- `web`: static files, `/api/qr.svg`, `/api/waveforms`, and a UI WebSocket.
- `net`: Wi-Fi interface detection.

### 6.3 Playlist player

- **Two independent playlists, one per channel (A and B).** Item = `{id, waveform, duration_s, level}`, where `level` is relative to the channel's base level (see 6.9). Each playlist has its own play order (once, loop or shuffle), status, cursor and position. This matches the hardware (two independent pulse generators) and the protocol (pulse tasks queue per device and channel), so the scheduler runs one clock per channel and the channels can drift freely. Adding a waveform can target A, B, or both (a copy in each list).
- The player is clock-driven, not response-driven.
  - A ~100 ms timer advances the playhead.
  - The scheduler keeps about 2 s of frames queued ahead of the playhead, sent as ~1 s segments per channel (`AppendPulseData`, `d = segment ms`, `p = 1`).
  - Next/previous: clear, then refill from the new position.
- Transport, per channel: play, pause, stop, next, previous, jump to item, and the play order (once, loop, shuffle). The session controls (6.9) start, pause and stop both channels together. Pause and stop clear only that channel (`device.op.clear` with `{s, c}`).
  - Pause = `device.op.clear` for the affected channels, remembering the position.
  - Resume = refill from that position (waveforms are periodic, so a sub-second offset is inaudible).
  - Stop = clear and reset to the start.
- Persist the playlist to a JSON file under `$XDG_DATA_HOME/dg-lab-rs/` so it survives restarts.

### 6.4 UI

- Bootstrap 5.3 and jQuery 3.x vendored under `assets/vendor/`, with pinned versions and license files kept alongside.
- A single page with a Bootstrap grid and a responsive layout (it should work on a phone as well as a desktop).
  - **Connection card**: status, the QR code, the pairing URL, the Wi-Fi interface and IP, and the connected app and device list (battery, A/B intensity).
  - **Base level card**: per-channel base level (slider, ± buttons, what the box is outputting now, and the ceiling) and a prominent **Stop** button.
  - **Session panel**: session name, length, saved-sessions menu and start/pause/stop with a progress clock; one now-playing block per channel (title, level, time, progress); and a shared scope that draws both channels' upcoming waveforms, scaled by the level each will be output at.
  - **Playlist panel per channel (A and B)**: its own transport, play order (once, loop, shuffle), clear and add; rows with reorder, level, duration and remove; "add" from a waveform library with previews, targeting A, B or both.
- Transport: one UI WebSocket carrying JSON state snapshots down and commands up.

### 6.5 Safety (hardware that delivers electric current)

- A **server-enforced max intensity** (`maxIntensity`). The default is **200**, the hardware's highest (decided). It is saved in `config.json` and changed from the web page (Settings), with an explicit save button. Every level the controller sends, whether base, item or override, is clamped to it on the server and never trusted from the browser. Lowering it lowers any channel's base level that is above it at once, and the dialog says so before saving. The box's own soft limit (set in the DG-LAB app) applies on top; see 4.3, point 7.
- An always-visible **Stop** control: clear all tasks and `SetIntensity 0` on both channels.
- On controller disconnect or app detach, do nothing stateful on the device (the app owns the box). On re-attach, never auto-resume: start paused with intensity unchanged and show it.
- **No authentication, by decision.** The server listens on the home Wi-Fi (the Wi-Fi address and loopback). Anyone on the Wi-Fi who can reach port 4000 can drive the box. This is accepted: the network is private, and outside access needs a VPN to the machine. The README states the risk plainly. If the machine is ever reachable from elsewhere (for example over Tailscale), that is a reason to add the Tailscale address to `bind` on purpose, not by default.

### 6.6 Testing without hardware

- A simulated app client (an example binary or test fixture) that connects with `tid`, sends `devices.snapshot`, honours `device.op` and `device.op.clear`, emits `slots.patch`, and replies like the real app.
- Relay unit tests for the close codes, routing and error frames.
- A scheduler test that checks no gap and no overlap in queued frames across item boundaries, pause/resume, and clear.
- Browser check of the UI against the simulator.
- Real-device validation can only be done by the user (phone app plus box).

### 6.7 Saved playlists

- One shared library of named, **per-channel** playlists: `{name, loop, items: [{wf, dur}]}`. A playlist saved from channel A can be loaded onto B. Names are unique, case-insensitively; saving under an existing name replaces it.
- Commands: `save {ch, name}`, `load {ch, name}`, `deleteSaved {kind, name}`.
- Stored one file per playlist in `~/.config/dg-lab-websocket/playlists/` (see 6.10), written atomically (temp file, then rename). The mockup uses `localStorage` for the same shape.
- Items store waveform **ids**, not frames, so files stay small and survive edits to the waveform table. Unknown ids are dropped on load, with a warning.
- Each channel's playlist tracks `name` (what it was loaded from or saved as) and `dirty` (edited since). The UI shows "Warm-up (edited)" and offers "Save changes to Warm-up".
- **Loading never starts output.** It clears that channel's pulse queue, replaces the list and leaves it stopped, so the person presses play. The UI asks first if loading would discard unsaved work.

### 6.8 Overrides

An override interrupts a channel's playlist for a set time and **temporarily adds to or removes from the channel's level** (+ or -), then hands the channel back.

- Parameters: channels (A, B or both), **change** (a signed amount, from minus the max intensity to plus it), duration (1 to 600 s), waveform (default Shade, a steady output), and an optional repeat: start again every N seconds (at least duration + 1), for a number of runs or until cancelled. Repeating gives the "intermittent" behaviour.
- **Level.** While a run is active the channel outputs `clamp(level it was at + change, 0, max intensity)`, where "level it was at" is the base level plus the level of the playlist item that was playing when the run started (just the base if nothing was playing). The playlist is held, so that item stays put. Example: base 18, item +6, override +15 gives 39; override -10 gives 14; at base 5, an override of -40 gives 0.
- State is per channel (`overrides.A`, `overrides.B`): one override per channel; sending a new one replaces it. Cancel works per channel, and the global Stop cancels everything and sets both channels to 0.
- **The playlist is held, not skipped.** Its position freezes during a run and resumes afterwards, so a 60 s item that is overridden twice for 10 s still gets its full 60 s of playlist time. The scope draws this: override segments are outlined and labelled, and the playlist appears pushed later.
- While an override owns a channel, that channel's manual level controls are locked.
- Safety: the result is clamped to 0 and the max intensity on the server, not just in the browser. Presets load into the form and never fire on their own, so nothing triggers by a stray tap. Override presets are one file each in `overrides/` (see 6.10).
- **Proposed protocol mapping.** At run start: clear the channel's queued pulses, remember the playlist position, then send `SetTempIntensity` (`t:4`, `v: change` with its sign, `d: duration_ms`) plus `AppendPulseData` (`t:0`, the chosen waveform repeated to cover the duration, in chunks of at most 10 s, same overall `d`). When the run's clock ends, refill the playlist from the held position.
  - Why `SetTempIntensity`: the kit's README calls it a temporary value that the app resets to 0 when the task ends, which reads as an offset added on top of the channel's level. That is exactly the decided behaviour, and it fails safe, because the app reverts it when the task ends or the controller disconnects, so a crashed server cannot leave a raised level behind.
  - Still to verify on the box (open question 8): that a **negative** `v` is accepted, and that `intensityA/B` reflects the temporary change and returns afterwards.
  - Fallback, `overrideMode: "step"` in `config.json`: send `AddIntensity` by the clamped change at the start, and by the exact reverse of what was actually applied (read back from the reported level) at the end and on cancel. It works whatever `SetTempIntensity` does, but it is riskier because the reverse step must be sent.
- Do not rely on priority (`p`) to preempt the playlist: the spec says tasks of different priorities are scheduled independently, not preemptively.

### 6.9 Levels, play order and sessions

- **Base level and item level.** Each channel has a base level, set by the person with the slider or buttons. Each playlist item has a signed `level` relative to that base: "Base", "+6", "-4". While an item plays, the output is `clamp(base + item.level, 0, ceiling)`. Turning the base up or down moves every item with it. An override adds to or removes from that level (the base plus the held item's level), see 6.8.
- **Controller effect.** The `AddIntensity` convergence loop (4.3, point 1) steers toward the *effective* level, which changes when the play cursor crosses into a new item and when the base changes. Pulse frames are queued about 2 s ahead of the play cursor, but an intensity change acts on the box immediately, so the level step is timed from the play-cursor clock rather than from when frames were sent. Expect a misalignment of a few hundred milliseconds (network plus the app's tick). **Level steps jump** (decided): the controller sends the whole difference as a single `AddIntensity` at the boundary, with no ramp and no step limit.
- **Play order.** Per playlist: *once* (play through, then stop), *loop* (in order, repeating) or *shuffle* (each pass is a random permutation that does not start with the item that just ended, when there is more than one item). The next pass is chosen ahead of time so the scheduler can queue frames across the boundary. Editing the list while it plays keeps the current item and reshuffles the rest.
- **Session.** A session runs both playlists together for a *length* (0 means until stopped).
  - Start (from stopped or finished) restarts both playlists from the beginning and starts the clock; pause and resume act on both playlists and the clock; stop returns everything to the start.
  - It ends when the length is reached, or when every non-empty playlist has finished (all "once" playlists done). On end: playback stops, overrides are cancelled, base levels are unchanged.
  - **The session clock pauses while an override holds a channel and no other playlist is playing** (decided), and resumes when something is playing again. If an override holds only one channel while the other keeps playing, the clock **keeps running**. So the clock stops when both channels are overridden, or when the overridden channel is the only one with anything playing. Waiting between the runs of a repeating override holds nothing, so it does not pause the clock. The page shows "On hold for an override" while the clock is paused.
  - Playing a channel from its own transport does not start the session clock.
- **Saved sessions** are `{name, length, A: {mode, items: [{wf, dur, level}], base}, B: {...}, boxes: [{key, name, A: {...}, B: {...}}]}`, one file each in `~/.config/dg-lab-websocket/sessions/`, with the same "edited" tracking, confirm-before-replace and loading-never-starts rules. `A` and `B` are the first box's (as older versions wrote them); `boxes` holds the others, and each is matched to the box with the same key when the session is loaded (one the program does not know is skipped, with a warning in the log).
- **Clearing the session** (`clearSession`; the Clear button in the session panel; `dgctl.py session clear`) is the opposite of loading: playback stops and each box's queue is cleared, every playlist on every box is emptied, overrides are cancelled, and the session is no longer "the saved session X". Saved files are not deleted. Base levels (they belong to the boxes, and clearing is not Stop) and the session length are left alone. The page asks first only when the content is not saved as a session, or has been edited, as loading does.
- **Base levels are not saved in playlists, but are in sessions** (decided 2026-11-20, at the user's request: "loading a session will load base values, playlist, duration for all channels"). This replaces the earlier rule that nothing saved holds a level. The safeguards that keep the intent of the old rule: (1) loading never starts output, so a level alone stimulates nothing; (2) every loaded level is clamped to the channel's cap (the max intensity, or the app's own limit, whichever is lower) and so can never be above what the person could set; (3) the page asks first when a load raises a level by more than 30, and `dgctl.py` refuses without `--yes`, the same threshold as any other raise; (4) a base is saved only for a box that is connected (a disconnected box has no level of its own to keep), and applied only to a box that is connected, because a box that connects takes its own level as the base anyway; (5) a session without a `base` (saved before this) loads its playlists and length and leaves the levels alone. `state.session.levels` says whether the saved copy of the loaded session holds any level (false for one saved before levels were kept, null if the session is not saved); the page uses it to say honestly what a load did and to offer "Save changes and levels to …", because such a session is never "edited" for lacking a level and would otherwise offer no way to add one. The saved base is part of what "edited" means, but only when the saved session has one, so an old session is never shown as edited for lack of it. Playlists on their own still hold no level.

### 6.10 Storage and preferences

Everything the app remembers lives in one directory: **`~/.config/dg-lab-websocket/`**.

- Location: `$XDG_CONFIG_HOME/dg-lab-websocket/` when that variable is set, otherwise `~/.config/dg-lab-websocket/`. A `--config-dir` flag overrides both. The server creates it on first run with mode `0700`; files are `0600`, because they describe personal usage.
- **`config.json`: settings, preferences and the index of saved files.**
  - *Settings:* port (`4000`), bind addresses (default: the Wi-Fi address and loopback), **`maxIntensity` (default 200, edited in the web page)**, `idleTimeoutSecs`, `overrideMode` (`"temp"` or `"step"`, see 6.8), `relayUrl` and `publicHost` (both default `null`).
  - *UI preferences (`prefs`), shared by every device that opens the page:* `theme` (`"system"`, `"light"` or `"dark"`), the last-used library duration, and the override form values.
  - *Library index (`library`):* for every saved playlist, session and override preset, its `name` and its file `slug`. The file is `<slug>.json` in the matching directory. The app loads saved items from this index without scanning the directories, and menus list them in index order.
  - Precedence for settings: command-line flag, then environment variable, then `config.json`, then the built-in default. A flag never rewrites the file.
  - Saving or deleting a saved item updates its file and the index together (the index is written atomically, so they cannot disagree after a crash). At start-up the index is reconciled with the directories: a listed file that is missing is dropped with a warning, and a valid `.json` file that is not listed (for example one you copied in by hand) is added at the end.
  - The max intensity is changed in Settings and written to `config.json` when you press "Save max intensity". It applies immediately, with no restart.
- **`playlists/`: saved playlists, one file each** (6.7), for example `playlists/warm-up.json`.
- **`sessions/`: saved sessions, one file each** (6.9), for example `sessions/evening-routine.json`.
- **`overrides/`: override presets, one file each** (6.8). You did not name a place for these, so I followed the same pattern.
- **How the per-item files work:**
  - The file name is a slug of the name (lowercase letters, digits and hyphens). If two names slug to the same thing, the second gets `-2`. The real name is stored *inside* the file as `"name"`, and lookups use that name, case-insensitively, so renaming a file by hand does not rename the playlist.
  - Each file holds one item and a `"version"`, so you can copy, back up, share or hand-edit them.
  - Saving writes only that item's file. Deleting removes only that item's file.
- **`workspace.json`: where you left off.** Both channels' playlists (items, levels, play order, loaded name), the session length and name, and the override form values. On start-up everything is restored **stopped**.
- **Never stored:** base levels, and anything that is running (playback, session clock, overrides). A restart can never resume output or restore an intensity.
- Every file has a `"version"` field so it can be migrated later.
- Writes are atomic (write a temp file, then rename) and debounced by about 500 ms, and `config.json` and `workspace.json` keep the previous version as `<file>.bak`. Only `*.json` files in the directories are read. A file that fails to parse is skipped with a logged warning and left exactly as it is, so the rest still load and nothing is overwritten. If `config.json` itself fails to parse it is renamed to `config.json.corrupt-<timestamp>` and the server starts with defaults.
- The page keeps a copy of the theme in the browser's own storage, only so the page does not flash the wrong theme while it loads. `config.json` is the source of truth.

### 6.11 Implementation notes

**Shape.** One library plus a thin binary. `main.rs` reads the config, finds the Wi-Fi address, listens, and starts three things: the relay, the engine, and the controller's connection (our own client of our own relay on loopback, or of `--relay-url`). The engine is a single task that owns all state; everything reaches it as a message and time is passed in, so tests run minutes of playback instantly. It publishes two kinds of message to the page: `state` (when something changed) and `tick` (about four a second while anything is playing). Every message carries clocks as of the moment it is sent.

**Playback.** Each channel has a play cursor (what the page shows) and a send cursor (how far frames have been sent). Frames are queued about 2 s ahead of the play cursor, in one-second segments, so a transition never waits on the network. The play order is a pair of passes (the current one and the next), so loop and shuffle share one mechanism and the next pass is known in time to queue frames across the boundary. Pause, stop, next, previous, jump and any edit that changes what plays clear the channel's queue on the box and send again from the play cursor.

**Level steering** (the part with safety consequences):

- One step at a time. After a level step, nothing more is sent until the box's reported level has changed, or the app has answered and 600 ms have passed (the box is capped), or the app never answered (the level is then treated as unknown). Sending a second step from a stale level would overshoot, and the box only stops that at 200, not at our max intensity. A test holds the box's report back to prove it.
- Steps are only sent when *we* change the goal (the base level, an item boundary, an override). A level that drifts because someone turned the wheel is adopted as the new base, not corrected.
- After three steps toward one goal the box is taken to be capping the level, and the controller stops pushing and shows the level the box reports.
- Connecting adopts the box's level as the base, so connecting never changes the output.
- While the app holds an override's temporary change, steering for that channel is suspended; otherwise it would undo the override.

**Configuration.** The engine keeps two copies of the settings: what is in effect this run (including command-line flags) and what `config.json` holds. Only the second is written back, so a flag never ends up in the file. This was a bug once, found by looking at the file after a real run; there is a test for it.

**Diagnosability.** Every WebSocket upgrade is logged with its peer address, path and whether it carried a `tid`, and so is every refusal (a stale pairing id, a bad handshake, a 404). The page's own socket is pinged every 15 s so an idle connection is not cut by a router or proxy. This came from a report that the connection kept failing: the first finding was that a connection at any path other than `/v4` was refused with nothing in the log.

**Logging.** Logs go to the terminal and to rotating files in `~/.logs/dg-lab-websocket/` (a place chosen by the user, separate from the config directory). The rotation is a small writer of our own, `src/logging.rs`, because the usual crate (`tracing-appender`) rotates by time and limits the *number* of files, which cannot give a hard total. Rules: one file is written at a time and rotated when it would pass `maxFileMb` (default 20); the oldest files are deleted until the closed ones fit in `maxTotalMb - maxFileMb`, so the directory never holds more than `maxTotalMb` (default 500, counted as 500,000,000 bytes so it can never exceed 500 MB under either meaning of "MB"), including logs from earlier runs, which are trimmed at start-up. Names are `dg-lab-YYYYMMDD-HHMMSS-NN.log` in UTC, so name order is time order, and only files with that pattern are touched. Lines are never split across files, a single over-long line is cut, a write error is reported once and never stops the program, and the directory and files are private (0700 and 0600). The terminal logger is installed first so config warnings show; the file logger is added once the config has been read (a `reload` layer). One bug came out of the tests: reusing the lowest free `-NN` after pruning could sort a newer file before an older survivor from the same second, so the counter is now one more than the highest in that second.

**Page.** The page's `send()` reports whether a command really went out, and success messages are shown only for commands that did. With the server down, Stop used to say "Stopped"; it now says it was not sent.

**Tests** (`cargo test`, 106):

- `engine_tests.rs`: a simulated box answers the engine's messages, with options to cap its level, hold its report back, or fall silent. Checks the frame stream against the waveform table frame by frame, level steps at boundaries, overrides (add, remove, clamping, repeating, cancelling, step mode), the session clock rule, stop, loss of the box, saving and restoring, and that flags are not persisted.
- `tests/relay.rs`: the relay's behaviour over real sockets (routing, error frames, close codes 4000, 4001 and 4002, several apps, heartbeats).
- `tests/e2e.rs`: the whole server in one process with the simulated app and a WebSocket client standing in for the browser: assets, QR code, playing, levels, overrides, stop, max intensity, saving, losing and regaining the app.
- Unit tests for the waveform table (every frame is valid for the hardware), config, storage, protocol builders and QR link.

The simulated app (`src/sim.rs`) is also a way to use the page without the box (`examples/sim_app.rs`).

**Checked live** with the release binary and the simulated app: pairing, playing, per-item levels, overrides, Stop, saving and restoring across a restart (the page showed its offline banner, reconnected by itself, and found everything restored and stopped), and file permissions.

### 6.13 What the app says about each channel (`slotState`) 

Seen from a real box (a `COYOTE_030` named `COYOTE`) on connecting, with nothing playing:

- `props`: `power` 0, `version` 0, `label` 0, `updateValue` "0", `channelAStatus` 0, `channelBStatus` 0. The zeros in `power`, `version` and `label` together suggest the app had not read the box's device information, so a `power` of 0 is **not a battery reading**. No `power` update arrived afterwards. The page shows "Battery not reported by the app" for 0 and a bar for any other value.
- `slotState.channelA` / `channelB`: `intensityMax` (A 100, B 200), `isMuted` false, `warmUpScale` 0, and `comfortLimit` with `mode` "complex", `absoluteMax` (A 100, B 200), `comfortMax` (A 80, B 100), `autoIncr` false, `autoIncrMax` 20, `autoIncrScope` 3, `overheat` false, `overheatPercent` 0, `totalIncr` 0. Also `hasDevice` true and `markLight` "yellow".

Decisions:

- **Each channel's cap is the lower of the server's max intensity and the app's `intensityMax`** for it. It applies to the base level, `bump`, items (the output level), overrides and level steering, so a channel the app limits to 100 is never asked for more. A report of 0 is read as "not known" (a cap of 0 would make the channel unusable). When the cap comes down (the limit is changed in the app), a base above it comes down to it.
- The state carries `channels.X.cap` (the effective cap) and `channels.X.limit` (`cap`, `absolute`, `comfort`, `muted`, `overheat`, `overheatPercent`, `warmUp`, or null if the app sends nothing). The page shows a line under a channel only when the app's cap is below the max intensity, or the channel is muted or overheated. `dgctl.py status` shows the same.
- `warmUpScale` is carried but not interpreted: the docs call it a cold-start factor "typically 0 to 1" and a box at rest reports 0, so what it does to the output is not known.

### 6.12 Phone buttons and pinging the app

**Phone buttons (`custom.action`).** The app sends `{"t":"ev","ev":"custom.action","action":N}`, N an integer 0 to 9, when a button on its socket screen is tapped. It carries nothing else: no release, no long press, no state, and the app gives the numbers no meaning. The older V2 docs say 0 to 4 are channel A's five buttons and 5 to 9 channel B's; the V4 docs only say "0 to 9", so that mapping is unconfirmed and the page says so. Decisions:

- Each button is bound to an action by the user, in **Settings** (and `dgctl.py button`), saved in `config.json` as `buttons`: ten entries, each `null` or an object tagged `do`: `stop`, `toggle`, `next`, `prev` (with `ch`), `level` (`ch`, `delta`), `override` (`preset`), `cancelOverride` (`ch`), `sessionToggle`, `sessionStop`. Nothing is bound by default. One bad entry in the file empties that button only; it does not discard the file.
- A **level step is at most 5** (clamped when saved), and the normal clamp to the max intensity still applies. A channel held by an override is left alone, as with the page's own level buttons.
- An action runs as the same command the page sends, so every existing rule applies. **Stop works without a box**; everything else needs one, and says so if there is none.
- The server records the last tap in the state (`phone.press`: a sequence number, the button, a sentence, whether it did something) so the page can announce it once; it is also logged. A tap on an unassigned button is announced as such, which is how the user finds out which number a physical button sends.

**Ping.** `ping` is an RPC to the app (`{"t":"req","m":"ping"}`); the answer's `result` is the app's own timestamp. The server sends one every 3 s while an app is attached and times the reply: `app.ping` in the state has the latest round trip (`ms`), the average and maximum of the last ten (`avg`, `max`), and `silent`, the number of seconds since the last reply once that reaches 6. Why: the relay only drops a dead socket after three missed 10 s pongs, so a phone that has gone to sleep or lost its Wi-Fi looks connected for about half a minute, while the box's queue runs dry within about 2 s. Decision: **display only**; nothing is paused or stopped because of it. The count restarts when the app attaches or leaves.

Not yet seen against a real app: whether `custom.action` is sent in V4 and with which numbers, and whether the app answers `ping` while its screen is off.

### 6.14 The Pawprint wireless button (research and mockups only)

Source: `dglab-bluetooth-protocol/paw-prints/README.md` (protocol V1.1) and its `extvoltageinput/README.md`. Mockups: `mockups/pawprint.html` (five screens; no code in `src/` or `web/` changed).

**What it is.** A Bluetooth button with a press sensor, an accelerometer (overall acceleration, and X/Y/Z angles) and an external voltage input, three shoulder lights, and a battery. It is paired to the phone app, which turns what it senses into "accessory interactions", the most useful being **Temporary Intensity Change → By Param**.

**Bluetooth (GATT).** Service `0x180C`; write commands to `0x150A` (up to 20 bytes); notifications on `0x150B`. Base UUID `0000xxxx-0000-1000-8000-00805f9b34fb`. The name is `47L120300` for V1.1 (`47L120100` is V1.0, which the app updates to V1.1). It is discoverable when the three lights alternate white and blue (hold the button after power-on). A `50` command must be sent straight after connecting, or the Pawprint disconnects; start with no trigger (`0x00`).

**Commands** (all written to `0x150A`):

| Command | Bytes | Does |
| --- | --- | --- |
| `50` | `50` + colour (1) + trigger settings (15) | Sets the main indicator colour (`01`–`06`) and one trigger mode. |
| `5F` | `5F` | Resets the mode's parameter to 0. Active/inactive states are not touched. |
| `60` | `60` | Measures the X/Y/Z angle ranges: 3 s green (get in position), 10 s yellow (hold still), then an `F1` message with the result. Stops the current trigger mode while it runs. |
| `70` | `70` + colour, or `70` + colour 1 + colour 2 + speed (`01` slow, `02` fast, `03` stop) | Sets the shoulder lights. Colours: 0 off, 1 yellow, 2 red, 3 purple, 4 blue, 5 cyan, 6 green, 7 white. |

**Trigger modes** (first byte of the 15 settings; one mode at a time, except that press/release and motion run together in `05`):

- `00` none.
- `03` **Random reaction.** The lights turn green after a random delay (two 2-byte bounds, seconds); the wearer must press within the reaction time (2 bytes, seconds) or the event fires and the lights flash red.
- `04` **Probability.** Up to six (event, probability) pairs per press, probability 0–200 meaning 0–100 % in half-percents, total capped at 200 (the excess is taken from the last pair first), then a cooldown (2 bytes, seconds) that counts even when nothing fired.
- `0F` **External voltage.** CC1 of the USB-C port is the input, 0–2.1 V in 0.07 V steps, ±5 %, hardware limit 3.0 V. Pull-up setting `0` (high level: 10 kΩ to 3.3 V, 4.8 kΩ to ground, about 1.07 V open) or `1` (high impedance, needs an external source). The event fires when the voltage is outside the target range. The vendor calls this experimental, says not to charge while using it, and recommends designs that switch between two states.
- `05` **Press/release and motion.** Press or release (one event ID), plus either acceleration (above or below a threshold of 0–400, direction not distinguished) or angle (a lower and an upper bound per axis, −128 to 127, with the sentinel rules for "only above" and "only below"). Debounce 0–0.7 s for turning on and for turning off.
- `D0` **Raw sensor data.** Every 100 ms: colour, sequence, button, acceleration, X, Y, Z angles, external voltage. Meant for custom trigger logic.

Every event has an **ID from 1 to 24** and a **parameter from 0 to 255**: how far over the line the reading is. The parameter can jump on activation, rise at a set rate while active (an encoded time to go from 0 to 255: 1–60 s, then 61–120 meaning 1–60 min), fall on deactivation, and then fall at a set rate. If several conditions give the same result, the app uses the largest parameter.

**Messages** (notifications on `0x150B`): `51` after a `50` or a battery change (colour, device type `03`, battery); `5A` event on (colour, event ID, parameter); `5B` event off; `5C` parameter changed; `D0` raw reading; `F1` angle ranges from `60` (signed 16-bit values, divide by 2, clamp to −128..127).

**Two ways it could reach this program.**

- **Route A, through the app.** The app already pairs and runs these interactions. But the V4 device types in `dglab-kit` are `COYOTE_020`, `COYOTE_030`, `BMTR_1` (Civet) and `OVC_1` (Opossum); there is no Pawprint type and no V4 event for its readings, so nothing in the documents says the app tells a controller about it. The only thing that could reach us is the app's own output (a level change on the box) which we already see in `props`. Free test: pair a Pawprint in the app, reconnect, and read the log: `log_device` (6.13) prints every device and property the app announces. If something new shows up, route A may work without any new protocol.
- **Route B, direct Bluetooth from the server.** Documented and complete. The server would connect to the Pawprint itself, send `50` with a trigger mode, and run rules on the `5A`/`5B`/`5C` messages: an event runs an action the program already has (override, level step, next, stop, session). Constraints: the machine needs Bluetooth; a Pawprint talks to one central at a time, so it is paired to the server **or** the app, not both (assumed from how BLE accessories normally work; the documents do not say); Web Bluetooth in the browser does not fit, since it needs a secure context (localhost works, the Wi-Fi address does not) and a tab kept open. In Rust, `btleplug` is the usual choice.

**Decisions made for the mockups (not built).**

- Route B is the one to build; route A is a free check to do first.
- A Pawprint can only ask for things the page can already do, through the same commands, so every cap, step limit and Stop rule stays in force. A separate limit says how much a Pawprint rule may add in total.
- A wireless **Stop** is the main use. If the Bluetooth link drops, the default is to stop everything (the user can pick "keep going" or "lower the level").
- Raw-sensor rules (button held plus tilt, say) are named in the mockup and not designed.

**Open (needs a Pawprint):** whether the app shows the Pawprint to a controller at all (route A); whether a paired Pawprint can be shared between the app and the server; how reliable the angle and acceleration triggers are for a given posture.

### 6.15 Several boxes at once, and the Coyote 2.0 (research and design, nothing built)

Sources: `dglab-kit/README.md` (V4 device model), `dglab-kit/src/socket/base/types.ts`, `dglab-bluetooth-protocol/coyote/v2/README.md`, `.../coyote/README.md` ("Understanding Pulses"), and `dglab-websocket-simple/socket/DG_WAVES_V2_V3_simple.js` (the same 16 waveforms in both V2 and V3 frames).

**What the protocol already allows.**

- V4 was built for several devices: an app announces a list of devices, each with its own `slotId`, and **every `device.op` names the `slotId` it is for**. Devices arrive and leave by `devices.snapshot`, `devices.patch.added/removed` and `slots.patch`, and "no additional connection command is needed for the slot".
- The relay already accepts **several apps on one controller** (section 2.1, `tests/relay.rs`). So two phones can scan the same QR code, or one phone can expose two boxes.
- `COYOTE_020` is a listed device type, with the same `props` (`power`, `intensityA/B`, `connectState`) and the same `slotState` (`channelA/B`, `intensityMax`, `comfortLimit`, `hasDevice`) as the 3.0. It lacks `channelAStatus`/`channelBStatus` (no circuit status) and `updateValue`.
- **Not documented, and so unverified:** whether the DG-LAB 4 app really holds two boxes at once, and how it announces a 2.0.

**What this program assumes today (single box).** `Engine.active` is one `(client, slot)`; `find_active` takes the first `COYOTE_030` with `hasDevice`; `chans`, `lists` and `ovs` are arrays of two indexed by channel (about 100 places use `Ch`); the state sent to the page, `workspace.json`, the commands and `dgctl.py` all have a single A and a single B; `protocol.rs` names only `COYOTE_030`; frames are always V3.

**Coyote 2.0 differences.**

| | Coyote 3.0 | Coyote 2.0 |
| --- | --- | --- |
| V4 type | `COYOTE_030` | `COYOTE_020` |
| Pulse frame in `device.op` (`t:0`) | `[a1..a4, b1..b4]`, 8 bytes per 100 ms, no `ver` | 3 bytes per 100 ms, **`ver: 2`** |
| Meaning | Four 25 ms steps of (frequency, intensity) for each of A and B | One (X, Y, Z) for the channel, valid for 100 ms: X pulses in X ms, then Y ms idle, pulse width Z × 5 µs; X 0–31, Y 0–1023, Z 0–31 |
| Intensity of a pulse | 0–100 | 0–20 (about 1/5) |
| Channel level range | 0–200 | 0–200 shown in the app (the box's own scale is 0–2047 in steps of 7) |
| Circuit status | `channelAStatus`/`channelBStatus` | none |

The 3 bytes of a V2 frame are the 24-bit word the box takes over Bluetooth, **little-endian**: bits 4–0 X, bits 14–5 Y, bits 19–15 Z. Checked against the vendor's own pairs: V2 `210102` is X=1, Y=9, Z=4 and its V3 twin is frequency 10 (so X+Y=10) at intensity 20.

**Converting our V3 frames to V2.** We hold every waveform as V3 frames, so a 2.0 needs a conversion at send time. Rule, checked against the 693 frame pairs in `DG_WAVES_V2_V3_simple.js` (672 of them not silent):

- **Intensity:** `Z = floor(intensity × 20 / 100)`. All 672 non-silent frames match.
- **Frequency:** undo V3's compression (a value up to 100 is itself; 101–200 means 100 + 5 × (v − 100) ms; 201–240 means 600 + 10 × (v − 200) ms) to get the period F in milliseconds, then `Y = F − X`. This holds for 668 of the 672; the other four are one waveform at F = 100 where the vendor writes Y = 97 instead of 95 (2 ms). X is not one rule in the vendor's data: some waveforms use X = 1 throughout, others the recommended `X ≈ sqrt(F / 1000) × 15`. Built in `src/pulse2.rs` with the recommended formula **rounded down**, at least 1 (rounding down matched the vendor's X on 370 of the 672 non-silent frames, rounding to nearest on 79). That is a guess about feel, not a match: the vendor's own X is not one rule. The tests compare against 26 of the vendor's pairs for Z and for X + Y, not for X. `protocol::pulse_v2` builds the `device.op` task (`ver: 2`). Neither is used by the engine yet.
- **One frame per 100 ms:** V3 has four steps per 100 ms and V2 has one, so take their mean frequency and mean intensity (the vendor's pairs have the same value in all four steps, so this loses nothing for them). A V3 frame of all zeros becomes `000000`.
- **Silence:** the official V2 data sends `000000` for a rest; we do the same.

The vendor's V2 pairs cover only 16 waveforms, and the built-in 24 are V3 only, so a 2.0 gets converted waveforms, which have never been felt on one. They will be a reasonable approximation, not identical to the app's own.

**Design for several boxes.**

- **A "lane" is one channel of one box** (the word is used only in this section and in the code; the page says "channel", as in "Box 1 channel A"). Replace the fixed pair (A, B) with lanes `(box, channel)`. Each lane has what a channel has now: base level, level, playlist, play state, override. The cap, battery, circuit and the V2/V3 frame type belong to the box.
- **A box is a `(client, slotId)`.** The engine keeps a list of boxes found, instead of one `active`. Each has a name the user can edit; the default is "Box 1", "Box 2" and so on, in the order they were first seen (the app's own name, "COYOTE", is the same for every box, so it is shown but not used), the app's name and type, and an "in use" switch, so a box that is connected but not wanted is left alone.
- **Identity.** The hardware gives us nothing that tells two boxes apart except the `slotId` the app assigns. On the real 3.0 the app announced `slotId` `IDzSTKAL` (eight letters and digits, so apparently generated), `name` `COYOTE`, and `label`, `version` and `power` all 0 (see 6.13); the name is the same for every box and the other fields are empty. Neither Bluetooth protocol document defines a serial number or ID characteristic: the 3.0's Bluetooth name `47L121000` and the 2.0's `D-LAB ESTIM01` are model names, shared by every unit. A Bluetooth address exists between the phone and the box, but V4 does not pass it on. Only one app session has been seen, so whether `slotId` survives restarting the app or the box is **not known**. Design to work either way: remember each box's name and settings by `slotId`; a `slotId` not seen before is shown as a new box and asked about (screen 2 of the mockups), with the choice "this is Box 1" so a changed ID reattaches the old settings; if exactly one box of a type is missing and one new box of that type appears, offer that match first. The ID is shown beside each box so the user can tell them apart.
- **Saved boxes.** A list of boxes ever used is kept in `boxes.json` in the config directory (written atomically like the other files). Each entry has our own key (`box-1`, `box-2`, never reused), the name, the type, the IDs the app has given it (a list, newest last, so a changed ID adds to it), "in use", the follow setting and the box's own max, and when it was last seen. Per-box playlists in `workspace.json` are filed under our key, not the app's ID, so renaming a box or a new ID does not lose them. A saved box that is not connected is shown dimmed and can be forgotten (which also drops its saved playlists after a confirmation). A box that announces a known ID is that box; an unknown ID is asked about (see above). The page and `dgctl.py` (`boxes`, `box forget`) both read and change this list. The check that settles it costs nothing: restart the DG-LAB app (and then the box) and compare the `device ...` line in the log.
- **Sessions and Stop are global.** Stop clears every lane of every box (a `device.op.clear` per box and channel, as now). The session clock runs all lanes. A per-box stop is a button on each box.
- **Linking is the thing that keeps this usable.** Two boxes give four lanes and four playlists; most uses want "both boxes do the same thing". Each lane has a **follow** setting: its own playlist, or "same as lane X" (it plays X's items, with its own level offset). The default for a second box is to follow the first, so nothing changes for one box.
- **Per-box caps.** The server's max intensity stays one global ceiling; each box adds the app's own limit as today (6.13). A 2.0 and a 3.0 may differ, and that is shown per box.
- **Persistence.** `workspace.json` goes to version 2: `boxes: { <key>: { A, B } }`, with version 1 read as one box. `config.json` gains `boxes` (names, in use, follow). One file stays one file.
- **Commands.** Every command that names a channel can take a `box` (omitted means the first box in use, so the page and `dgctl.py` as written keep working). `dgctl.py` gets `--box`, a `boxes` command, and `status` lists every box.
- **Page.** The channel cards become a row of boxes, each with A and B, a header with name, type and battery, and the circuit/limit lines. One box looks exactly as it does today. The playlist area gets a box switcher. A mockup is needed before building.
- **Phone buttons and Pawprint events** act on "the first box" by default, or a named box.

**Status: boxes are built through the engine, the page and `dgctl.py`. What a real app shows is now known.**

Seen on a real iPhone app (log of 2026-11-20): **one app announced both a Coyote 3.0 (`IDzSTKAL`) and a Coyote 2.0 (`VPHsTkik`) at once**, both named `COYOTE`, as two devices in one `devices.snapshot`. The 3.0's ID was the same in a session from three hours earlier, so it looks stable across restarts of the app and the program (two sessions; a longer test is still worth doing). The 2.0 reports `COYOTE_020`, no `channelAStatus` or `channelBStatus` or `updateValue` (as predicted), and `intensityMax` of 100 for channel A and 200 for B. That answers open questions 13 and, in part, 14. Not yet seen: a 2.0 actually playing, so whether it takes `ver: 2` frames and how the converted waveforms feel are unchecked.

Built (179 tests, including 15 with several simulated boxes, one end-to-end test with a real relay and two simulated phones, and 8 more for `dgctl.py`):

- `Engine` keeps a list of boxes. Each has a key (`box-1`, `box-2`, in the order they first connect), a name, a kind, where it is reached (its app and slot) and the IDs the app has given it; its two channels each have their own level, playlist and override. Every channel-level function takes a lane (box and channel) instead of a channel.
- Any `COYOTE_030` or `COYOTE_020` the apps expose with `hasDevice` true is a box. Which box a device is: the one that has had its ID before; else the first box if it has never connected (it holds the saved playlists); else the only known box, if it is not connected and is the same kind (a new ID is taken to be the same box, as it always was); else a new box. With two or more boxes known, an unknown ID is a new box, never guessed to be a missing one.
- A 2.0 gets its frames converted (`pulse2`) and marked `ver: 2`; a 3.0's tasks are unchanged. Frames, level steps, clears and overrides go to the app that owns each box, so boxes on two phones each answer to their own.
- Commands that name a channel take an optional `"box": "box-2"` (or `"all"` where it makes sense: play, pause, halt, next, prev, mode, add, clear, override, cancelOverride). Left out, it is the first box. `stopBox` stops one box; `renameBox` renames one. An unknown box is ignored.
- Stop and the session reach every box. A box dropping stops that box only; the session goes on while any box is connected. A box that comes back stays stopped until it is told to play.
- `workspace.json` also holds `boxes` (key, name, kind, IDs and playlists of every box, the first included, whose playlists are still also the top-level `A` and `B`), so names and playlists are kept across a restart and a box finds its own again by ID.
- **Boxes are added and removed while the program runs.** A box is added when a device the program can drive connects (above); `forgetBox` removes one that is **not connected**, with its playlists (a connected box would only reconnect, so it is refused with a message: "disconnect it in the DG-LAB app first"). The boxes after it move up, and what refers to a box by place (a level step waiting for its answer) is renumbered. The last box is never left out: forgetting it makes a new, empty one that takes the next box to connect. Keys are never reused: `next_box` is kept in `workspace.json` and carried on from the highest key seen, so a saved session cannot silently bind to a different box that took a forgotten box's key.
- **A session that uses several boxes needs them all.** A saved session says which box its top-level `A` and `B` belong to (`box_key`, absent in older sessions, where it is the first box) and holds the others in `boxes`. It *uses* the boxes that have something to play in it. Loading is refused, with a message and nothing changed, when (1) a used box is not known (it was forgotten: always), or (2) more than one box is used and any of them is not connected. A session that uses one box loads whatever else is connected (and even with nothing connected, to get a playlist ready, as before). The refusal is the server's, shown once on the page through `state.notice` (`seq`, `text`); the page and `dgctl.py` check first so they can say so without asking about anything else, and the saved-sessions list shows "Needs Box 2 connected" or "Needs Box 2, which was removed". Because a session matches boxes by key, a replacement box (a new key) does not take a forgotten box's place in an old session; a session is saved again once the new box is set up.
- The state also has `devices`: every device the apps report as connected over Bluetooth, driven or not (app, slot ID, name, type, label, the box key or null, battery). `dgctl.py --detect` prints it.
- The state has `boxes` (key, name, type, label, connected, app, ids, device, channels, playlists, overrides) and the top-level `device`, `channels`, `playlists` and `overrides` are still the first box's. Ticks have `boxes` too.
- **The page** keeps one *viewed* box. `adopt` points `state.channels`, `playlists`, `overrides` and `device` at it, so the session tiles, scope, override and playlists work unchanged, and `send` adds `box` to every command about a playlist, channel or override. With more than one box the rail has a card for each (name, type, battery, a Stop for that box, a slider per channel with its circuit and limit), a switcher chooses the viewed box (kept in `localStorage`), the other boxes get a status line under the session tiles, override has a Boxes choice (the box shown, or all), the library says which box it adds to, and Settings lists the boxes with a field to rename each. With one box the page is as it was. The design preview (`?mock`) knows of one box and still works. Checked in a real browser against the real server with two simulated phones (a 3.0 and a 2.0): 17 interaction checks.
- **`dgctl.py`** has `--box`, `boxes`, `rename` and `stop --box`; its checks read the chosen box. 47 tests.
- The simulated app takes a slot ID and a kind (`SimState::with_box`; `cargo run --example sim_app -- <url> 2.0 slot=K3vQm9Tw`) and checks a 2.0's frames.

Not built yet:

- The page does not show the 4-tile session or one scope for all boxes at once (one box at a time, with the others summarised), and there is no "Try a waveform on this box" test for a 2.0.
- The phone buttons use the first box. (Saved sessions hold every box, with base levels: see 6.9.)
- No "in use" switch (to ignore a connected box), no follow, no "It is Box 1 again" question (a new ID is a new box when two or more are known), and no choice of what happens when a box drops (it is always "keep the others going"). One ping check (for the first app) rather than one per phone.
- The 2.0's waveforms and X choice are untried on a real box (section 7, item 15).

**Prototype.** `mockups/multibox-live.html` is the real console's markup and styles with a simulated backend: playing, following, overrides, adding a box, a box dropping and returning with the same or a new ID, saved boxes and settings all work, so the flow can be tried before anything is built. Open it in a browser; `?boxes=2` starts with both boxes, and the bar at the bottom stands in for the boxes and phones. It is a design aid, not a second implementation: its rules (for example that a follower copies its leader's item and level but not its overrides) are proposals to try.

**Cost.** Mostly the engine (about 100 places that use `Ch`, plus the state JSON and tests), then the page, `dgctl.py` and storage. No new dependency. About the size of the phone-buttons and slotState work together, and it should be built in steps: (1) make the code "lane-shaped" with one box and prove nothing changed (every existing test must pass without being edited); (2) the 2.0 frame converter, as its own tested module, with the simulated app able to pose as a 2.0; (3) two boxes in the engine, in the simulated app first; (4) page and `dgctl.py`.

**Risks.** The app may not expose two boxes (then only two phones would work, or nothing); a 2.0 reached through the app may not take `ver: 2` frames as the docs say; converted waveforms feel different; the box's own slot identity may be unstable. All four need real hardware, and none can be settled by tests.

**Safety.** Two boxes mean two people or two bodies; the program cannot know which. Each box keeps its own cap, and Stop must be one control that reaches every box. A box that has not reported its limit is held to the global ceiling, as now.

## 7. Open questions

Resolved:

1. ~~License for the waveform data~~: personal use only (section 5).
2. ~~Default intensity ceiling~~: 200, saved in `config.json` and changed from the web page (6.5, 6.10).
3. ~~UI access control~~: none. Open on the home Wi-Fi; outside access needs a VPN to the machine (6.5).
4. ~~Binding~~: the Wi-Fi address and loopback by default; extra addresses (such as Tailscale) go in `bind` on purpose (6.5).
5. ~~Per-item intensity~~: items carry a level relative to the channel's base level (6.9).
6. ~~Other devices~~: Coyote 3.0 only for now. Reopened: several boxes and the 2.0 are worked out in 6.15, the Pawprint in 6.14.
7. ~~Highest supported number~~: 200 per channel, with the box's own soft limit on top, and no documented pulse-queue limit (4.3, point 7).
9. ~~Level steps between items~~: they jump, no ramp (6.9).
10. ~~Session clock during overrides~~: it pauses only when nothing else is playing (6.9).
11. ~~Where UI preferences live~~: in `config.json` (6.10).

Still open (needs the box):

8. **Temporary intensity, negative values.** The override is decided as add or remove (+ or -). Verify on the box that `SetTempIntensity` accepts a **negative** `v`, that the reported `intensityA/B` reflects it, and that the level returns afterwards. If not, use `overrideMode: "step"` (6.8). Test with a small change first.
12. **Soft-limit behaviour.** How the app and box behave when a step would pass the box's soft limit (does the level stop at the limit, and does `device.op` still report success?). The controller is designed to accept the reported level either way (4.3, point 7).
13. ~~**Two boxes in the app.**~~ Yes: one iPhone app announced a 3.0 and a 2.0 together as two slots in one `devices.snapshot` (6.15). Two phones on one QR code also work in the engine and the simulated app, but were not needed.
14. **A 2.0 over V4.** Seen: it announces as `COYOTE_020`, named `COYOTE`, without the circuit status properties, and slot IDs repeated across two sessions. Not yet seen: whether it takes `ver: 2` frames and plays them (6.15), and whether IDs stay the same over weeks and a phone change.
15. **Waveforms converted for a 2.0.** Whether the converted V3 waveforms feel right on a 2.0, and which X (pulses per burst) to use (6.15).
16. **Pawprint.** Whether the app tells a controller about a paired Pawprint (route A), and whether one Pawprint can be shared between the app and this program (6.14).

## 8. State of this repo

Implemented: the relay, the engine, the controller connection, the web layer, persistence, the simulated app, and the page, with 89 passing tests and zero compiler or clippy warnings. The release binary (about 7 MB) serves the page from its embedded copy. See `README.md` for how to run it.

Not done, and needing the box: the three checks listed in section 7 (items 8 and 12) and in the README. Everything else in section 7 is decided.
