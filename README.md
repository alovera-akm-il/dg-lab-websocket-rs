# Coyote console

A web console for the DG-LAB Coyote 3.0, driven through the DG-LAB 4 app's socket control (the V4 protocol). One program, written in Rust:

- serves the web page,
- runs the V4 relay that the phone's app connects to (a port of `dglab-websocket-server`),
- acts as the controller: it plays your playlists to the box, steers its levels, and runs overrides and timed sessions.

```text
Browser  <--http/ws-->  this program (port 4000)  <--ws-->  DG-LAB app  <--Bluetooth-->  Coyote 3.0
```

For personal use at home. The design is in [docs/DESIGN.md](docs/DESIGN.md) and the research behind it in [docs/RESEARCH.md](docs/RESEARCH.md).

## Run it

```bash
cargo run --release
```

Then open the address it prints (`http://<your wifi address>:4000/`), put your phone on the same Wi-Fi, and in the DG-LAB app open **Socket control** and scan the QR code on the page. When the box is connected, the page says so.

The release binary is self-contained: the page and its assets are built into it.

To pair the app from outside your home instead, put the console on your tailnet and switch the pairing card to **Tailscale** (see [Remote access over Tailscale](#remote-access-over-tailscale)).

### Options

Everything has a default, and settings are saved in `~/.config/dg-lab-websocket/config.json`. Flags apply to that run only and are never written back.

| Flag | Meaning |
| --- | --- |
| `--config-dir <path>` | Where everything is saved (default `$XDG_CONFIG_HOME/dg-lab-websocket`, else `~/.config/dg-lab-websocket`) |
| `--port <n>` | Port (default 4000) |
| `--bind <addr>` | Address to listen on; repeat for several. `wifi` is the Wi-Fi interface's address. Default: `wifi` and `127.0.0.1` |
| `--public-host <host>` | The host the app should connect to, if it is not the Wi-Fi address |
| `--relay-url <url>` | Use another V4 relay instead of the built-in one |
| `--max-intensity <n>` | Highest level the controller will ask for, 1 to 200, for this run |
| `--override-mode temp\|step` | How overrides change the level (see below) |
| `--log-dir <path>` | Where the log files go (default `~/.logs/dg-lab-websocket`) |
| `--no-bluetooth` | Do not look for or connect to Pawprints |
| `--sim-pawprint` | Use two simulated Pawprints instead of Bluetooth, to try the page without the hardware |

Set `RUST_LOG=debug` for more detail (in the terminal and the log files).

## Remote access over Tailscale

If the console is put on your tailnet with `tailscale serve` (for example `https://host.tailnet.ts.net:4000/`, forwarding to `127.0.0.1:4000`), the DG-LAB app can be paired through Tailscale as well, from outside your home. The **Wi-Fi | Tailscale** toggle at the top of the pairing card (also **Settings, Remote access**, or `dgctl.py remote on`) makes the pairing code and address give that address, `wss://host.tailnet.ts.net:4000/v4?tid=...`, instead of the Wi-Fi one; choosing Wi-Fi gives the Wi-Fi address again. The phone needs the Tailscale app, signed in to the same tailnet.

- **It only changes the pairing code.** The console opens no new listener and does not set Tailscale up. The page is reached at the same Serve address as before.
- **The address is found by asking Tailscale.** The console runs `tailscale serve status --json` and takes the entry whose `/` forwards to its own port (checked again every minute while the switch is on). If there is none, the page says so and shows the command that adds one (`tailscale serve --bg --https=4000 http://127.0.0.1:4000`); the code stays on the Wi-Fi address until there is. If the console cannot run `tailscale` (for example it runs as a service that cannot see it), put the address in `config.json` instead: `"remoteUrl": "https://host.tailnet.ts.net:4000"`.
- **It does not disconnect anything.** An app that is already paired stays paired when the switch changes; only a new scan uses the new address.
- **Saved.** The switch is kept in `config.json` (`"remote"`), so it is as you left it after a restart. It is not offered with `--relay-url`.
- **The QR code follows the switch.** The image and the address under it are always the same code. A code scanned over Wi-Fi keeps pointing at the Wi-Fi address, so after switching, scan the one on the page now. A code from before a restart no longer works at all (see "If a connection fails").

**Setting it up, once:**

1. Make sure Tailscale is running on this computer and on the phone, signed in to the same tailnet.
2. Publish the console on the tailnet: `tailscale serve --bg --https=4000 http://127.0.0.1:4000` (use your own port if you run with `--port`). Check it with `tailscale serve status`.
3. Switch it on, any of three ways: the **Tailscale** button on the pairing card, **Settings, Remote access**, or `python3 scripts/dgctl.py remote on`. The page and `dgctl.py remote` show the address the code now gives, for example `veda-terminal.ermine-fiordland.ts.net:4000`.
4. In the DG-LAB app, open **Socket control** and scan the new QR code.

`dgctl.py remote` shows the state without changing it, and `remote off` goes back to the Wi-Fi address. Two keys in `config.json` belong to this (`remote` is normally set from the page, not by hand):

```json
{ "remote": true, "remoteUrl": "https://host.tailnet.ts.net:4000" }
```

`remoteUrl` is optional: it names the address outright and the console does not run `tailscale` at all. Use it only when the console cannot run `tailscale` (see above) or you want a different address.

## Logs

The program logs to the terminal and to files in **`~/.logs/dg-lab-websocket/`** (private to you, mode 0700, files 0600). Each connection, refusal and warning is recorded with its time (UTC), so a problem from yesterday is still there to read.

- **They rotate and never grow without limit.** One file is written at a time and a new one is started when it reaches 20 MB. The oldest files are deleted so that all of them together **never take more than 500 MB**. That includes logs from earlier runs, which are trimmed when the program starts.
- Files are named `dg-lab-YYYYMMDD-HHMMSS-NN.log` (UTC), so they sort in time order. Only files with that name are ever counted or deleted; anything else you put in the directory is left alone.
- To change the sizes, put this in `~/.config/dg-lab-websocket/config.json` (megabytes; a file is always at most half the total):

  ```json
  "log": { "maxTotalMb": 500, "maxFileMb": 20 }
  ```

- If the log directory cannot be used, the program says so once and carries on logging to the terminal only. A failing disk can never stop it.

## If a connection fails

The program logs every connection and every refusal, to the terminal and to the log files (see Logs above), so they tell you what happened. `RUST_LOG=debug` adds detail.

| You see | Meaning |
| --- | --- |
| **No `websocket from ...` line when the phone scans** | The phone never reached the program. Check it is on the same Wi-Fi as the computer, that the router is not isolating Wi-Fi clients ("AP isolation" or "guest network"), and that the address under the QR code is the computer's current Wi-Fi address. If the address changed (the router gave a new one), restart the program. |
| `app client ... rejected: controller ... not found` | The QR code is from an earlier run. Each start, and each reconnect to the relay, makes a new pairing code. Scan the one on the page now. |
| `websocket from ... at <path> (with a tid, so an app; ...)` followed by no `app attached` | It connected, but the app then went away. The app's own message is the useful part; note what it says. |
| `404: ... asked for <path>` | Something asked for a page that does not exist. Harmless for a favicon, otherwise check the address. |
| The pairing card says **No Tailscale Serve entry forwards to this console** (or the code stays on the Wi-Fi address after you chose Tailscale) | The console asked `tailscale serve status --json` and found nothing that forwards to its port, or could not run `tailscale`. Run the command the page shows (`tailscale serve --bg --https=4000 http://127.0.0.1:4000`), or put the address in `config.json` as `remoteUrl`. The check repeats every minute while the switch is on. |
| The phone cannot connect after you chose Tailscale | Check the phone's Tailscale is on and in the same tailnet, open the page's own Serve address on the phone's browser (if that fails, it is Tailscale, not this program), and scan the code that is on the page now. |
| The page shows a red **Lost the connection** bar | The page's own socket dropped. It reconnects by itself every few seconds. If the program is still running, the address you opened it at may not be one it listens on (it listens on the Wi-Fi address and `127.0.0.1` by default; add others with `--bind`). |

The relay accepts an app on any path (`/v4`, `/v4/`, `/`, ...), because the V4 protocol allows any, and a path that does not match the program's own would otherwise be a silent 404.

## What you can do

- **Two playlists, one per channel.** Items have a duration and a level relative to the channel's base level. Each playlist plays once, loops, or shuffles.
- **Sessions.** Run both playlists together for a set length, or until stopped. Start, pause, resume, stop.
- **Overrides.** Temporarily add to or remove from a channel's level for a set time, once or repeating. The playlist waits and resumes.
- **Save and reload** playlists, sessions and override presets.
- **Backoff, Defer and Cooldown.** Three buttons under the session that ease every box off without touching the playlist. Item timers and the session clock keep running, and each channel is released when its own item ends.
  - **Backoff** turns the channels off at once for 60 s, then goes straight back to base, and the item that is playing stays at base until it ends. If the item ends first, Backoff ends with it, but the channel is always off for at least 10 s.
  - **Defer** drops each channel to 20 below the level it is at when pressed (or a set amount from 0 to 50, below or above it) for 60 s (1 to 120 s), then climbs back to the item's level along an S-shaped curve over 30 s. It never goes below 0, and pressing it again starts its time again without stepping further.
  - **Cooldown** holds at base (never raising a channel that is lower) for 90, 120 or 180 s, then climbs back the same way.

  Backoff outranks Cooldown, which outranks Defer. While a channel is held nothing raises it: not the sliders or `+` buttons, not an override, a phone button or a Pawprint rule, and a turn up of the wheel on the box is brought back down. Lowering still works. The Defer and Cooldown settings can be changed while one is running and apply at once; they are saved in `config.json` and with a saved session. A large **End early** button stays pinned to the bottom of the screen while anything is held (for a Backoff, after the first 10 s). The page and `dgctl.py` (`backoff`, `defer`, `cooldown`, `end-early`, `holds`) have these; the phone buttons and Pawprint rules cannot press them yet.
- **Several boxes.** If the app shows more than one box (a Coyote 3.0 and a 2.0 have been seen together on one phone), each gets a card in the left column with its own name, battery and channel levels, and its own Stop. A switcher above the session shows one box at a time in the session tiles, scope, override and playlists, and the other boxes get a one-line status under the tiles. Stop and the session reach every box; override can go to the box shown or to all. Boxes are named Box 1, Box 2 and so on (rename them in Settings), and their names and playlists are kept when the program restarts: a box is found again by the ID the app gives it. A Coyote 2.0 takes a different frame format, so the program converts the waveforms for it (they have not been felt on a real 2.0). A box is **added** when it connects to the DG-LAB app, and can be **forgotten** from Settings once it is not connected (its name, ID and playlists go; a connected box would only come back, so it must be disconnected in the app first; keys such as `box-2` are never reused). A saved session that uses **more than one box cannot be loaded unless all of them are connected**: the page, `dgctl.py` and the server each say which box is missing and load nothing; a session that uses one box loads whatever else is connected, and one that uses a box you have forgotten cannot be loaded. Not yet: an "in use" switch, one playlist following another, a choice of what happens when a box drops (the others always carry on), phone buttons for any box but the first. Saved sessions hold every box. Design: `docs/RESEARCH.md` section 6.15, with mockups and a working prototype in `mockups/`.
- **Settings.** Max intensity (default 200), theme, and Remote access (the same Wi-Fi | Tailscale choice as on the pairing card).
- **Pair over Wi-Fi or Tailscale.** The pairing card has a **Wi-Fi | Tailscale** toggle; the QR code and the address under it follow it (see [Remote access over Tailscale](#remote-access-over-tailscale)).
- **Phone buttons.** The DG-LAB app has ten buttons on its socket screen. Tapping one tells this program its number (0 to 9), and what each one does is up to you: stop everything, pause or resume, next or previous item, a small level step (at most 5), run a saved override preset, cancel overrides, start, pause or stop the session. Set them in **Settings, Phone buttons** (or with `dgctl.py button`); they are saved in `config.json`. Every tap is shown on the page and logged. Stop works without a box; the rest need one, and every level is still limited by the max intensity.
- **App health.** The program pings the app every few seconds and the page shows how quickly it answers ("App answers in 24 ms"), or "App not responding for 9 s" if the phone has gone quiet (asleep, or off the Wi-Fi). It is information only: nothing is paused because of it.
- **Box status.** The page shows the battery (or "not reported" when the app sends 0, which it does when it has not read it) and, beside each channel, what the box reports about its output circuit: Normal, Open circuit (an electrode is off or a lead is unplugged), Output fault, Blocked, or No output. It also shows each channel's limits from the app: a cap lower than the max intensity (with the comfort and absolute limits), muted, and overheated. The page keeps levels within that cap. It is information only; nothing is stopped because of it. It comes from the box, and a real box has been seen sending it.

Loading never starts anything, and nothing saved can restore an intensity.

## Safety

This drives a device that delivers electric current to a body. Read this once.

- **Stop is always on screen** (red, top right, also the `Esc` key). It clears both channels' queues on the box, sets both channels to 0 and cancels everything, except that a running Backoff keeps counting its minute, so nothing can raise the channels until it is over. If the page has lost its connection to the server it says so and does not pretend the command was sent.
- **The server clamps every level** to 0 and the max intensity, and for each channel to the limit the app reports for it (`intensityMax`, from the app's comfort and absolute limits), whichever is lower. The page is never trusted. The box also has its own soft limit, which Bluetooth sets and V4 does not report; the lowest of them applies.
- **Base levels are saved only in a session, and only when you load one.** Starting the program, connecting the box or loading a playlist never changes the output. When the box connects, its current level is adopted as the base, and a turn of the wheel on the box is adopted too, never fought. **Clear** in the session panel (or `dgctl.py session clear`) is the opposite of loading: it stops playback, empties every playlist on every box and unloads the session, but leaves the base levels and the length alone and deletes nothing saved (the page asks first if the content is not saved). A **saved session** keeps, for every channel of every connected box, the base level, the playlist and its play order, and the session length. **Loading it sets all of those**, so the box's level is steered to the saved one at once; it is held to each channel's limit (the max intensity, or the app's own limit if lower), and nothing plays until you start the session. The page asks first if a load would raise a level by more than 30 (as `dgctl.py` does with `--yes`), or throw away work that is not saved. A box that is not connected when you save has no level kept for it, and one that is not connected when you load gets its playlists but no level. Sessions saved before levels were kept load their playlists and length and leave the levels alone; the list marks them "No levels saved", loading one says so, and once you have set the levels, **Save changes and levels to …** in Saved sessions (or `dgctl.py session save <name>`) adds them.
- **There is no password.** Anyone on your Wi-Fi who can reach the port can drive the box. That is a deliberate choice for a private home network; if the machine is reachable from elsewhere (a VPN, for example), think before adding that address to `bind`. (Pairing through Tailscale does not change this: it only changes which address the pairing code gives.)
- **The first time, go slowly.** The things only the box can answer are listed below. Try overrides at a small change first.

## Saved files

Everything lives in `~/.config/dg-lab-websocket/` (private to you, mode 0700, files 0600):

| Path | What |
| --- | --- |
| `config.json` | Settings, UI preferences (including the remote access switch, `remote`, and the optional `remoteUrl`), what the phone's buttons do, and the index of saved files (name and file slug) |
| `playlists/*.json` | One saved playlist per file |
| `sessions/*.json` | One saved session per file |
| `overrides/*.json` | One override preset per file |
| `workspace.json` | Where you left off: the playlists, session length and the known boxes. Restored stopped, never with a level |
| `pawprints.json` | The Pawprints you have paired: Bluetooth address, your name for each, and whether it connects by itself |

(The logs are kept separately, in `~/.logs/dg-lab-websocket/`.)

Files are plain JSON, so you can copy, back up or edit them. One dropped in by hand is picked up the next time the program starts. A file that cannot be read is skipped and left exactly as it is.

## Pawprints

A Pawprint is DG-LAB's wireless button: it senses presses, movement and tilt. The console connects to Pawprints itself over Bluetooth (not through the DG-LAB app), keeps the ones you have paired, shows their live readings, and runs **rules** that turn those readings into things on the console.

- **Pair one.** Switch it on and hold its button until the three lights alternate white and blue. Click the **Pawprint** chip in the top bar, open the **Pawprints** tab, choose **Look for Pawprints**, then **Pair and save**. A Pawprint talks to one program at a time, so disconnect it in the DG-LAB app first.
- **Saved by address.** Every Pawprint advertises the same name, so each is saved by its Bluetooth address, with a name you give it and a **Connect by itself** switch. A saved one is looked for every few seconds and connects when it switches on. **Identify** flashes its lights so you can tell which is which.
- **Live readings.** The **Live readings** tab shows the button, movement (one number, no direction), the three tilt angles and the voltage input, ten times a second, for the last 30 seconds.
- **Rules.** A rule watches one Pawprint for one or more conditions and does one thing. Conditions: button pressed, held, or pressed several times; shaken above a level; not moved for a while; tilted (per axis: outside a range, above the top only, or below the bottom only); the voltage input out of range; a press with a chance of P in 100. Join several with **all of them** or **any of them**, optionally held together for a time. Actions: stop everything; pause, play, next or previous; start or pause the session; a **temporary change** (an override); **strength follows the reading**; cancel the temporary change; change the base level; **creep** the base level. Make them in the **Rules** tab, see them in the panel under Override, and drag the dashed limit lines on the **Live readings** charts to change a limit.
- **Rules are safe by design.** Every action is a command the page could send, so every cap and the Stop button still apply. **Rules start off every time the console starts** (the switch is in the left column) and a Pawprint that connects by itself never switches them on; off means they only log what they would do. A new rule starts as a **dry run**. The Pawprints may add at most a set amount to a channel in total (default +25; reductions are never limited). Each rule can have a cooldown and a maximum number of times.
- **If the link drops** the page says so and the console looks for it again. A link is counted as down after a second of silence once the system confirms it. If that Pawprint has rules, the console does what you chose in the **Safety** tab: stop everything (the default), keep going and hand back what its rules added, or lower every channel by 10.

It needs BlueZ (the `bluetooth` service) on the computer that runs the console, and building with Bluetooth needs the D-Bus development files (`libdbus-1-dev` on Debian and Ubuntu). To build without it: `cargo build --no-default-features`. `--sim-pawprint` shows the whole page without hardware.

## Control it from a terminal

`scripts/dgctl.py` does everything the page does, from the command line: levels, playlists, sessions, overrides, saved files, the emergency stop, and the Pawprints (pairing, live readings, and making and editing rules: `dgctl.py paw`). It is a single Python file with no dependencies.

```bash
python3 scripts/dgctl.py --detect      # which devices are connected
python3 scripts/dgctl.py status
python3 scripts/dgctl.py level A 10
python3 scripts/dgctl.py add A tide 1m && python3 scripts/dgctl.py play A
python3 scripts/dgctl.py stop
python3 scripts/dgctl.py remote on     # pairing code gives the Tailscale address (off: the Wi-Fi one)
```

It refuses to send anything the box cannot act on, and a single command cannot raise a level by more than 30 without `--yes`. After `level` it keeps watching the channel for a few seconds, and lowers it back (exit code 1) if it climbs above what you asked for. The manual is [scripts/README.md](scripts/README.md) (or `dgctl.py manual`).

## Running it as a service

To have the console running all the time, as a systemd **user** service (no root, started at login or at boot, restarted if it ever dies):

```bash
scripts/service/install.sh              # builds the release program, installs it, starts it
scripts/service/install.sh --linger     # also start it at boot and keep it running when you are logged out
```

This puts the program in `~/.local/bin`, writes `~/.config/systemd/user/dg-lab-websocket.service`, enables it and starts it. Your settings, playlists and sessions stay where they always were (`~/.config/dg-lab-websocket/`), so the service and a console you start by hand see the same things. Run the script again after pulling changes to update: it replaces the program and restarts the service. `--help` lists the options (`--port`, `--no-start`, `--no-wait`, `--prefix`, `--name`, `--dry-run`, and `-- <program arguments>` such as `-- --max-intensity 100`).

```bash
systemctl --user status dg-lab-websocket       # is it running?
systemctl --user restart dg-lab-websocket
systemctl --user stop dg-lab-websocket
journalctl --user -u dg-lab-websocket -f       # what it prints (it also keeps its own rotating log files)
scripts/service/uninstall.sh                   # stop it and remove the service and the program; keeps your data
scripts/service/uninstall.sh --purge           # ... and delete settings, sessions and logs too (asks you to type DELETE)
```

Things to know:

- **Tailscale and the service.** The service finds the Tailscale address by running `tailscale`, which must be on its `PATH`. If it is not (the page says it could not run `tailscale`), set `remoteUrl` in `config.json` and `systemctl --user restart dg-lab-websocket`. The remote switch is saved, so it is as you left it after a restart; only a new scan is needed.
- **One program per port.** If a console is already running on the port (a terminal running `cargo run`, say), the installer says so and leaves the service installed but not started; stop that one, then `systemctl --user start dg-lab-websocket`.
- **It waits for the Wi-Fi.** The program reads the Wi-Fi address once, when it starts, and puts it in the pairing code. At login or boot the Wi-Fi may not be up yet, so the service first waits (up to 60 seconds, and not at all on a machine with no Wi-Fi) for a wireless interface to have an address, then starts regardless. `--no-wait` turns that off.
- **Stopping it saves where you left off.** `systemctl stop` sends the program SIGTERM, which it now handles like Ctrl-C: the playlists and boxes are saved first. A crash is restarted after 5 seconds, and a start that keeps failing is given up on after five tries in two minutes instead of looping.
- **The box is not stopped by the service stopping.** The box carries on with what it already has for a couple of seconds, then goes quiet, and keeps its level. Use Stop on the page (or `dgctl.py stop`) first if you want it at 0.
- The service runs with `NoNewPrivileges`; the rest of systemd's sandboxing is left off because it needs user namespaces, which some systems restrict.
- `scripts/service/test_service.sh` tests the scripts in a temporary home with a fake `systemctl`, so it touches nothing on your machine.

## Trying it without the box

A simulated DG-LAB app is included. It checks every frame against the hardware's limits, applies level steps with a soft limit, and prints what the box receives:

```bash
cargo run --release                                   # in one terminal
cargo run --example sim_app -- "ws://192.168.1.133:4000/v4?tid=XXXXXXXX"   # in another
```

Run it twice with different IDs to try two boxes: `sim_app <url> slot=IDzSTKAL` and `sim_app <url> 2.0 slot=VPHsTkik` (the second is a Coyote 2.0).

Use the pairing address shown under the QR code on the page. The design preview, with fake data and no server, is the same page with `?mock` added to its address.

## Tests

```bash
cargo test
```

296 tests: the playback schedule (frame by frame, no gaps or overlaps), level steering and its safety rules, overrides in both modes, Backoff, Defer and Cooldown, sessions, persistence, the relay's protocol behaviour, and the whole server running in one process against the simulated app, including a 3.0 and a 2.0 at once. See `docs/RESEARCH.md` section 6.11.

## Not yet verified on a real box

These are the things the documents do not settle (see `docs/RESEARCH.md`, section 7):

1. Does the app's temporary-intensity command accept a **negative** amount, and does the level return afterwards? If not, use `--override-mode step`.
2. How the app and box behave when a level step would pass the box's **soft limit**.
3. How closely the page's play position tracks the box (the schedule assumes about two seconds of queue).
4. Whether the app sends `custom.action` for its buttons, and which numbers (the older docs say 0 to 4 are channel A's and 5 to 9 channel B's). Every tap is logged as `Phone button N: ...`, so the first test shows it.

## Layout

| Path | What |
| --- | --- |
| `src/relay.rs` | The V4 relay |
| `src/remote.rs` | Remote access: finding the Tailscale Serve address the pairing code gives (and `tests/remote.rs`, which tests it with the whole server running) |
| `src/engine.rs` | Playlists, sessions, overrides, level steering, the schedule of pulses |
| `src/hold.rs` | Backoff, Defer and Cooldown: their timing, settings and the climb back |
| `src/buttons.rs` | What the app's ten buttons do |
| `src/controller.rs` | The controller's connection to a relay |
| `src/web.rs` | The page, the QR code and the live feed |
| `src/config.rs`, `src/store.rs` | `config.json`, the saved files, `workspace.json` |
| `src/logging.rs` | The rotating log files |
| `src/protocol.rs`, `src/wave.rs`, `src/model.rs` | Device messages, the 24 waveforms, shared types |
| `src/sim.rs`, `examples/sim_app.rs` | The simulated app |
| `src/pawprint/` | Pawprints: the Bluetooth link, decoding, the saved list, the manager, and a simulator |
| `scripts/` | `dgctl.py`, the terminal control, with its manual and tests; `service/`, the scripts that install the console as a systemd user service |
| `web/` | The page: Bootstrap, jQuery and the font are vendored, so it works offline |
| `docs/` | `DESIGN.md` and `RESEARCH.md` |
| `mockups/` | Design mockups, opened in a browser: several boxes (`multibox.html`, `multibox-live.html`), and the Pawprint (`pawprint.html`, `pawprint-console.html`, and `multibox-pawprint.html`, the console page with Pawprint rules, which is the plan for the next step) |

## Licence

The code is MIT (see `LICENSE`). The waveform tables in `web/data/waveforms.json` are derived from `dglab-kit` (GPL-3.0) and are included for personal, non-commercial use only; see `docs/RESEARCH.md`, section 5.
