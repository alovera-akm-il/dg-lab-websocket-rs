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
  - `slotState` (Coyote): `hasDevice`, `markLight`, and per channel (`channelA`, `channelB`) `isMuted`, `warmUpScale`, `intensityMax` (the current maximum, from the comfort limit), the comfort and absolute limits, an overheat flag with its percentage, and the adaptive-increase settings. The controller merges these but does not use or show them yet.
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
- **Saved sessions** are `{name, length, A: {mode, items: [{wf, dur, level}]}, B: {...}}`, one file each in `~/.config/dg-lab-websocket/sessions/`, with the same "edited" tracking, confirm-before-replace and loading-never-starts rules.
- **Base levels are deliberately not saved** in playlists or sessions, so loading one can never start output at a stored intensity: the person always sets the base.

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

## 7. Open questions

Resolved:

1. ~~License for the waveform data~~: personal use only (section 5).
2. ~~Default intensity ceiling~~: 200, saved in `config.json` and changed from the web page (6.5, 6.10).
3. ~~UI access control~~: none. Open on the home Wi-Fi; outside access needs a VPN to the machine (6.5).
4. ~~Binding~~: the Wi-Fi address and loopback by default; extra addresses (such as Tailscale) go in `bind` on purpose (6.5).
5. ~~Per-item intensity~~: items carry a level relative to the channel's base level (6.9).
6. ~~Other devices~~: Coyote 3.0 only for now.
7. ~~Highest supported number~~: 200 per channel, with the box's own soft limit on top, and no documented pulse-queue limit (4.3, point 7).
9. ~~Level steps between items~~: they jump, no ramp (6.9).
10. ~~Session clock during overrides~~: it pauses only when nothing else is playing (6.9).
11. ~~Where UI preferences live~~: in `config.json` (6.10).

Still open (needs the box):

8. **Temporary intensity, negative values.** The override is decided as add or remove (+ or -). Verify on the box that `SetTempIntensity` accepts a **negative** `v`, that the reported `intensityA/B` reflects it, and that the level returns afterwards. If not, use `overrideMode: "step"` (6.8). Test with a small change first.
12. **Soft-limit behaviour.** How the app and box behave when a step would pass the box's soft limit (does the level stop at the limit, and does `device.op` still report success?). The controller is designed to accept the reported level either way (4.3, point 7).

## 8. State of this repo

Implemented: the relay, the engine, the controller connection, the web layer, persistence, the simulated app, and the page, with 89 passing tests and zero compiler or clippy warnings. The release binary (about 7 MB) serves the page from its embedded copy. See `README.md` for how to run it.

Not done, and needing the box: the three checks listed in section 7 (items 8 and 12) and in the README. Everything else in section 7 is decided.
