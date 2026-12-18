# web/

The browser UI for the Coyote console. The Rust server embeds and serves this folder; a fake backend (`?mock`) shows the design with no server.

## Running it

The Rust server serves this folder (embedded in the release binary; read from disk in a debug build, so edits show on reload). Open the address it prints.

**The design preview** is the same page with fake data and no server: add `?mock` to the address (`http://<address>/?mock`). A bar at the bottom flips between the connection states and speeds up the clocks. It can also be served by any static file server, for example `python3 -m http.server --directory web`, then open it with `?mock`; the page must be served over HTTP because it loads `data/waveforms.json`.

Keyboard: `Esc` stops all output, `Space` starts or pauses the session.

## Layout

| Path | What it is |
| --- | --- |
| `index.html` | Page markup and the inline SVG icon sprite |
| `css/app.css` | Tokens (light and dark), layout, components. Sits on top of Bootstrap. |
| `js/app.js` | UI. Renders from a state object and sends commands. Knows nothing about the transport. |
| `js/holds.js` | Backoff, Defer and Cooldown: the panel under Session, the pinned "End early" bar, and what the page shows of a held channel |
| `js/backend-ws.js` | The real backend: a WebSocket to the server at `/ui/ws`, with reconnecting and an offline banner |
| `js/pawprint.js` | The Pawprint chip, rail card and sheet (pairing and live readings). Appears only when the server sends a `pawprints` message |
| `js/pawprint-rules.js` | The rules list and editor, the Safety tab, the on/off switch, the rules panel under Override, and the draggable limit lines |
| `js/mock-backend.js` | The fake backend for the design preview (`?mock`). Not used otherwise. |
| `js/mock-pawprint.js` | Pretend Pawprints for the design preview. Not used otherwise. |
| `js/waveform.js` | Decodes waveform frames and draws their intensity as SVG paths |
| `data/waveforms.json` | The 24 built-in Coyote waveforms (see licensing note below) |
| `mock/qr.svg` | A sample pairing QR code. The real server generates this per session. |

## Backend contract

`app.js` expects `window.Backend` with the calls below. Both `backend-ws.js` and `mock-backend.js` provide them. `send` returns `false` when there is no connection, so the page can say a command was not sent.

- `subscribe(fn)`: `fn` gets `{t:'state', state}` on any change and `{t:'tick', clockRate, session, playlists:{A, B}, overrides:{A, B}, holds:{A, B}}` as the clocks move.
- **Clock values must be current.** Every message, `state` as well as `tick`, carries the clocks (`pos`, `elapsed`, `nextIn`) as of the moment it is sent, not as of the last tick. The page extrapolates from the moment it *receives* a message, so a stale value makes the scope jump (the mock did this until a `state` message sent between ticks carried clocks up to 250 ms old).
- `send(cmd, arg)`: commands
  - Per channel (`ch` is `'A'`, `'B'`, or omitted/`'AB'` for both): `play`, `pause`, `halt`, `next`, `prev`, `mode {mode: 'once' | 'loop' | 'shuffle'}`, `add {wf, dur, level}`, `clear`, `cancelOverride`.
  - Per item (`ch` plus an item `id` or `index`): `jump`, `remove`, `move`, `update {dur?, level?}`.
  - Several boxes: the commands about a channel or a playlist also take `box` (a key such as `box-2`; left out, the first box; `'all'` for every box where that makes sense). And `stopBox {box}`, `renameBox {box, name}`, `forgetBox {box}`.
  - Base level (`ch`): `intensity {target}`, `bump {delta}`.
  - Session: `sessionStart`, `sessionPause`, `sessionStop`, `sessionLength {length}` (seconds, `0` = until stopped).
  - Saved library: `save {ch, name}`, `load {ch, name}`, `saveSession {name}`, `loadSession {name}`, `saveOverride {name, ...params}`, `deleteSaved {kind, name}`. `clearSession` empties every playlist and forgets the loaded session.
  - `override {ch, delta, dur, wf, every, times}`: `delta` is the signed amount added to (+) or removed from (-) the channel's level for `dur` seconds. `every` and `times` are `0` for a one-off; `times: 0` with `every > 0` repeats until cancelled.
  - Settings and preferences (saved in `config.json`): `setCeiling {value}` (the max intensity, 1 to 200), `setRemote {on}` (see [Remote access](#remote-access)), `setPrefs {theme?, libDur?, ovForm?}` and `setButton {n, action}` (what one of the phone app's ten buttons does).
  - `stopAll`: stops the session and playback, cancels overrides and sets both base levels to 0.
  - `holdPress`, `holdEnd`, `setHolds`: see [Backoff, Defer and Cooldown](#backoff-defer-and-cooldown).

State, in short:

- `channels.A/.B`: `{base, level, target, hold, atBase, deferTo}`. `base` is what the person set, `level` what the box reports, `target` what the controller is steering toward (base plus the playing item's level, plus or minus an override's change, unless the channel is held). `hold`, `atBase` and `deferTo` are described under [Backoff, Defer and Cooldown](#backoff-defer-and-cooldown).
- `boxes`: one entry for each box, with its own `channels`, `playlists`, `overrides` and `device`. The top-level ones are the first box's. A `tick` has `boxes` too.
- `playlists.A/.B`: `{items, mode, status, index, cursor, order, nextOrder, pos, name, dirty, held}`. Items are `{id, wf, dur, level}`; the list they are in decides the channel, and `level` is relative to the channel's base. `order` is the play order for the current pass (item indexes) and `nextOrder` the next pass; `cursor` is the position in `order`. `name` is the saved playlist it came from, `dirty` means edited since, `held` means an override is running on that channel.
- `session`: `{name, dirty, length, status: 'stopped' | 'running' | 'paused' | 'finished', elapsed}`.
- `overrides.A/.B`: `null` or `{wf, delta, dur, every, times, runIndex, phase: 'active' | 'waiting', elapsed, nextIn}`.
- `limits`: `{ceiling, hardware}`. `ceiling` is the max intensity (default 200, edited in Settings); `hardware` is the box's highest, 200.
- `holdSettings`: `{dir, amount, dur, cool}`, see [Backoff, Defer and Cooldown](#backoff-defer-and-cooldown).
- `prefs`: `{theme: 'system' | 'light' | 'dark', libDur, ovForm}`, saved in `config.json` so they follow you across devices.
- `config`: `{dir, library: {playlists, sessions, overrides}}`, where each library entry is `{name, slug}`. This mirrors the index `config.json` keeps of the saved files, and Settings lists it.
- `saved`: `{playlists: [{name, mode, items:[{wf, dur, level}]}], sessions: [{name, length, A:{mode, items}, B:{mode, items}}], overrides: [{name, ch, delta, dur, wf, every, times}]}`. The mock keeps it in `localStorage`; the server keeps it as one JSON file per item in `~/.config/dg-lab-websocket/playlists/`, `sessions/` and `overrides/` (see `docs/RESEARCH.md`, section 6.10).

## Backoff, Defer and Cooldown

`js/holds.js` draws the panel under Session, the pinned "End early" bar, and what the rest of the page shows of a held channel. The server does the holding and all the timing (`src/hold.rs`); the page shows what it was last sent, and only draws the scope's curve on between messages, as it does for a playlist.

**To the server**

| Command | What it does |
| --- | --- |
| `holdPress {kind: 'backoff' \| 'defer' \| 'cooldown', box?}` | Holds both channels of a box; `box: 'all'` (what the page sends) for every box. A channel held by a stronger button is left alone (Backoff, then Cooldown, then Defer). It cancels the override on the channels it holds. A box that is not connected is skipped. |
| `holdEnd {}` | Ends early whatever can be ended, on every box: a Defer or Cooldown starts its climb; a Backoff at least 10 s old goes straight to base. |
| `setHolds {dir?: 'below' \| 'above', amount?, dur?, cool?}` | Changes only what is given, applies to a running hold at once, and is saved. `amount` is held to 0 to 50, `dur` to 1 to 120 s, and `cool` is 90, 120 or 180 (anything else becomes 90). |

**From the server**

- `holdSettings`: `{dir, amount, dur, cool}`, saved in `config.json` and with a saved session.
- `channels.A/.B.hold`: `null`, or `{kind, phase: 'hold' | 'ramp', elapsed, left, endIn, then, canEnd, output, from, to, free}`. `elapsed` and `left` are seconds in and left of this step; `then` is what follows (`base`, `climb`, `level` when the climb is what is running, or `next` / `finished` when the item ends first); `endIn` is the seconds until a Backoff can be ended early; `output` is the level the hold asks for now; `from` and `to` are the two ends of the climb; `free` marks a Backoff that a Stop has been through. A `tick` carries the holds as `holds: {A, B}`, for each box as well.
- `channels.A/.B.atBase`: the item playing stays at base, after a Backoff has run its time.
- `channels.A/.B.deferTo`: where a Defer pressed now would put the channel, which the panel shows before you press.

**While a channel is held** the server raises nothing on it: `intensity` or `bump` upwards and `override` are refused (a `notice` says why), and a turn up of the wheel on the box is brought back down. The page greys out the channel's `+` buttons and Send override to match. `stopAll` ends a Defer or Cooldown but not a Backoff. An item ending releases a Defer or Cooldown at once, and a Backoff once the channel has been off for 10 s.

`js/mock-backend.js` behaves the same way, so the buttons can be tried with `?mock`. `scripts/dgctl.py` sends the same three commands from a terminal.

## Remote access

`setRemote {on}` makes the pairing code give the address the console is served at over Tailscale instead of the Wi-Fi one (see the main README). The page has it twice, as the Wi-Fi | Tailscale toggle on the pairing card and as a switch in Settings; both show the same state. The server finds that address itself and says what it found:

- `remote`: `{supported, on, active, host, page, note}`. `supported` is false when the run cannot offer it (`--relay-url`), and the page hides the switch. `on` is the switch (saved in `config.json`). `active` is true once an address has been found; until then `note` says why not (no Serve entry, Tailscale not running...) and the pairing code stays on Wi-Fi. `host` is `host.tailnet.ts.net:4000` and `page` the page's address.
- `pairing`: `{url, qr, controllerId, iface, ip, via}`. `via` is `'wifi'` or `'tailscale'`. For `'tailscale'`, `ip` is the host and `iface` is empty. `url` and the QR code always match.

The page's pieces: `#pairVia` (two buttons, `data-via="wifi"` and `"tailscale"`, on the pairing card; the selected one has class `on` and `aria-pressed`) with the note `#pairViaNote` (shown when it is on but no address was found), the step text `#pairStep1`, and in Settings the switch `#setRemote` with `#setRemoteInfo` inside `#setRemoteSec` (hidden unless `supported`). Both controls send `setRemote`; if the send fails they put themselves back.

**The QR image.** `pairing.qr` is `/api/qr.svg?tid=<controllerId>&v=<hash of the pairing url>`. The `v` value changes whenever the code does, so the browser fetches the new image instead of showing the old one from its cache; the server draws the QR from the code it is currently showing, whatever `tid` says. Anything that builds its own `pairing.qr` (a mock, a test) should do the same.

The mock keeps the same shape; add `?tailscale=missing` to see the "no address" answer. Its QR is a fixed sample (`mock/qr.svg`), so it cannot show the cache problem; check that against a real server.

## Vendored libraries

Everything is local, so the page works with no internet access on the LAN.

| Library | Version | License | Files |
| --- | --- | --- | --- |
| Bootstrap | 5.3.8 | MIT | `vendor/bootstrap/` |
| jQuery | 3.7.1 | MIT | `vendor/jquery/` |
| Bricolage Grotesque (variable, Latin) | 5.2.10 via Fontsource | SIL OFL 1.1 | `vendor/fonts/` |

Source-map comments were stripped from the minified files so browsers do not request missing `.map` files.

## Licensing note

`data/waveforms.json` is derived from `dglab-kit` (GPL-3.0). It is included for personal, non-commercial use. See `docs/RESEARCH.md`, section 5.

## Pawprint messages

`pawprint.js` listens beside `app.js` (which ignores messages other than `state`, `tick`, `online` and `offline`).

- From the server: `{t:'pawprints', backend, pawprints:[{id, name, model, auto, status, battery, rssi, reports, missed, seenAgo, error}], scan:{running, found:[{addr, rssi}]}, note}` whenever the list changes and every two seconds; `status` is `connected`, `connecting`, `lost`, `seen` or `waiting`. And `{t:'paw', id, s:[button, movement, x, y, z, voltage]}`, ten a second for each connected Pawprint.
- To the server: `pawScan`, `pawPair {addr}`, `pawConnect {id}`, `pawDisconnect {id}`, `pawForget {id}`, `pawRename {id, name}`, `pawAuto {id, on}`, `pawIdentify {id}`. The `id` is the Bluetooth address.
- Rules (`js/pawprint-rules.js`): the list message also carries `rules` (each rule as saved, plus `rt: {active, fired, lastAgo}`), `armed`, `cap`, `onLoss` and `log: [{at, kind, text}]`. Commands: `pawArm {on}`, `pawCap {value}`, `pawLoss {mode: stop|keep|lower}`, `pawRuleSave {rule}` (id 0 for a new one), `pawRuleDelete {id}`, `pawRuleToggle {id, on}`, `pawRuleTry {id}`. A rule is `{id, name, on, src, when:{mode, span, combine, conds}, then:{type,...}, to:{box, ch}, lim:{cool, max, dry}}`.
- A server with no Pawprint support (`--no-bluetooth`) sends none of this, and the page shows nothing for them.
