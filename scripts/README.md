# dgctl: control the Coyote console from a terminal

`dgctl.py` does everything the web page does, from the command line. It talks to the running server over the same WebSocket the page uses, so the page and the terminal always agree: change something in one and the other shows it at once.

It needs only **Python 3.8 or newer**. There is nothing to install; the WebSocket client is built in.

```bash
python3 scripts/dgctl.py status
```

Read this once: the commands drive a device that delivers electric current to a body. Start low, and keep `stop` in mind (see [Safety](#safety)).

## Contents

- [Quick start](#quick-start)
- [Connecting](#connecting)
- [Safety](#safety)
- [Writing times, levels and names](#writing-times-levels-and-names)
- [Commands](#commands)
- [Several boxes](#several-boxes)
- [Everything the page can do](#everything-the-page-can-do)
- [Using it in scripts](#using-it-in-scripts)
- [Exit codes](#exit-codes)
- [Troubleshooting](#troubleshooting)
- [How it works](#how-it-works)
- [Tests](#tests)

## Quick start

The server must be running and the phone's app paired (the page shows **ready**). Then:

```bash
dgctl.py status                       # what is going on
dgctl.py level both 10                # base level 10 on both channels
dgctl.py add A tide 1m                # add the waveform Tide for one minute to channel A's playlist
dgctl.py add A "air waves" 90s --level +4
dgctl.py mode A loop
dgctl.py play A                       # start channel A
dgctl.py override A +10 8             # for 8 seconds, add 10 to channel A's level
dgctl.py stop                         # EMERGENCY STOP
dgctl.py --detect                     # which devices are connected (exits 1 if none)
dgctl.py boxes                        # with more than one box: which are there (then use --box, see Several boxes)
```

Add an alias or put the folder on your `PATH` if you like: `alias dgctl='python3 ~/dg-lab-websocket-rs/scripts/dgctl.py'`. The examples below assume `dgctl.py` is runnable (`chmod +x` is already done, so `./scripts/dgctl.py status` works too).

Each command sends what you asked for, **waits for the server's state to show it happened**, and prints one line saying what changed. If the state does not change it says so and exits with 1, so you are never told something worked when it did not.

## Connecting

By default it connects to `http://127.0.0.1:4000`, the server on the same computer. To reach it elsewhere:

| How | Example |
| --- | --- |
| `--url` (before or after the command) | `dgctl.py --url http://192.168.1.133:4000 status` |
| `DGLAB_URL` environment variable | `export DGLAB_URL=http://192.168.1.133:4000` |

`--timeout <seconds>` (default 3) is how long a command waits for the change to show up.

The server listens on the Wi-Fi address and `127.0.0.1` by default, so from another computer on your network use the Wi-Fi address that the server prints. From outside the house, use your VPN. There is no password (see the main README).

## Safety

- **`stop` is always allowed and needs nothing.** It sets every channel of every box to 0, stops every playlist and the session, cancels overrides, and clears what the boxes have queued (`stop --box <key>` does that for one box only). It works even when no box is connected. Put it where you can type it fast.
- **Nothing is sent when the box is not ready.** `play`, `level`, `override` and `session start` check first and say `needs the box ... Nothing was sent.`
- **Big raises need `--yes`.** A single command that raises a level (or an override) by more than **30** is refused with an explanation. Check the number, and add `--yes` (or `-y`) if you mean it. Lowering never needs it. This catches typos like `level A 80` when you meant `8`.
- **The server's own limits still apply.** It clamps every level to 0 and the max intensity (default 200, change with `max`), and for each channel to the limit the app reports for it, whichever is lower; `status` shows an app limit when it is below the max. The box has its own soft limit as well, which the lowest of these respects.
- **Loading never starts anything.** `load` and `session load` leave things stopped. A playlist holds no level; a **session** does: `session load` sets the base level of every channel of every connected box that the session has one for, held to the channel's limit. A load that would raise a level by more than 30 is refused unless you add `--yes`, like any other big raise, and says which channel.
- **Base levels follow the box.** When a box connects, its current level becomes the base, so a freshly connected box is never jerked to a stored value.

## Writing times, levels and names

**Times** (item lengths, override lengths, session length, `--every`):

| You write | Means |
| --- | --- |
| `90` or `90s` | 90 seconds |
| `5m` | 5 minutes |
| `1h30m` | 1 hour 30 minutes |
| `1:30` | 1 minute 30 seconds (`m:ss`) |
| `1:02:03` | 1 hour 2 minutes 3 seconds (`h:mm:ss`) |
| `off` | no length (only for `session length`: run until stopped) |

Limits, the same as the page: an item lasts 5 seconds to 30 minutes, an override 1 to 600 seconds, a session up to 8 hours or until stopped.

**Levels.** `level` takes an absolute number (`30`) or a change (`+5`, `-5`). An item's `--level` and an override's change are *relative to the channel's base level*: `+6`, `-4`, or `base` for the same as the base. The output is always the base plus that, kept between 0 and the max.

**Channels** are `A`, `B` or `both` (not case sensitive). Commands that take a channel and are optional default to both.

**Waveforms** are matched by id or name, ignoring case, spaces and underscores: `tide`, `TIDE`, `"air waves"` and `AIR_WAVES` all work, and so does a start that is unique (`air`). If a name matches more than one waveform you are told which. `dgctl.py waveforms` lists them.

**Item numbers** start at 1, as on the page.

**Saved names** (playlists, sessions, presets) are matched ignoring case. Quote names with spaces: `load A "Evening routine"`.

## Commands

`dgctl.py <command> --help` explains any one of them. Options such as `--yes`, `--url` and `--timeout` work before or after the command name.

### Looking

| Command | What it does |
| --- | --- |
| `detect` (or `--detect`) | The devices the apps report as connected over Bluetooth, one line each. Sends nothing; exits 1 if there are none. `detect --json` prints them as JSON. See [Finding out what is connected](#finding-out-what-is-connected). |
| `status` | The box (with more than one, a `Boxes` line listing them and a `Showing` line saying which one the rest is about), how quickly the app answers (or "not responding for N s"), max, each channel (base, output, the box's circuit status, what is playing), overrides and the session. `--full` also lists every playlist item. `--json` prints the server's whole state as JSON. |
| `watch` | Live one-line progress that refreshes until Ctrl-C. Piped, it prints a new line when something changes. |
| `playlist [A\|B\|both]` | The items of a playlist with the level each one outputs. `>` marks the one playing. |
| `waveforms` | The 24 built-in waveforms (id, name, how long one repeat is). |
| `saved` | Saved playlists, sessions and override presets. |

The **circuit status** on each channel line is what the box reports about that channel's output: `no output`, `open circuit` (an electrode is off, a lead is unplugged or there is no contact), `normal`, `output fault` or `blocked`. It is shown only when the box has reported one, and it is information, not a warning: nothing is stopped because of it.

### Finding out what is connected

`dgctl.py --detect` (or `dgctl.py detect`) asks which devices the DG-LAB apps report as connected over Bluetooth, and sends nothing:

```
$ dgctl.py --detect
2 devices connected through 1 app:
  box-1 Box 1        COYOTE (Coyote 3.0)    ID IDzSTKAL   app 8030bfcb   battery not reported
  box-2 Box 2        COYOTE (Coyote 2.0)    ID VPHsTkik   app 8030bfcb   battery not reported
```

Each line is one device:

| Column | Meaning |
| --- | --- |
| box key and name | The box this program drives it as (`box-1`, and the name you gave it). A dash for a device this program cannot drive, which is listed too, with "not driven by this program" beside its type (an Opossum vibration controller, say). |
| name and type | What the app calls it (a real box is named `COYOTE` whatever its model) and what it is: Coyote 3.0 or 2.0, or the raw type for anything else. |
| ID | The ID the app gave it. The program finds a box again by this ID after a restart, so it is what to look for in the log. |
| app | Which phone's app it is connected through, when there are several. |
| battery | A percentage, or "not reported" when the app has not read it (it sends 0 until it does). |

Only devices that are connected over Bluetooth are listed. A box the program has met before but that is not connected now is not (use `boxes` for those). With nothing connected it says why, either no app is connected or the app has no device, and exits with code **1**; with at least one it exits **0**. That makes it a test a script can use, for example to wait for a box (see Using it in scripts).

`dgctl.py detect --json` prints the same list as JSON, one object per device with `app`, `slotId`, `name`, `type`, `label`, `box` (the box key, or null) and `battery`. `--detect` is a flag, so it takes no command after it; for JSON use the `detect` command.

### Levels

| Command | What it does |
| --- | --- |
| `level <ch> <N>` | Set the base level, for example `level A 20` or `level both 0`. |
| `level <ch> +N` / `-N` | Change it by an amount, for example `level B -5`. |
| `max [N]` | Show, or set, the max intensity (1 to 200). It is saved, and a channel above it is lowered. |
| `stop` | **Emergency stop** (see Safety). |

The server moves the box's level one step at a time and the printed line confirms the *base* you asked for. `status` shows the output while it catches up.

### Playing

Playlist commands take a channel, and default to `both`.

| Command | What it does |
| --- | --- |
| `play [ch]` | Start or resume. Needs the box. |
| `pause [ch]` | Pause where it is. |
| `halt [ch]` | Stop and go back to the start. |
| `next [ch]` / `prev [ch]` | Next item; previous item (or the start of this one). |
| `jump <ch> <n>` | Play item *n* now. |
| `mode <ch> once\|loop\|shuffle` | The play order. |

### Editing a playlist

| Command | What it does |
| --- | --- |
| `add <ch> <waveform> <duration> [--level +N]` | Add an item. `add both tide 1m` adds it to both playlists. |
| `set <ch> <n> [--dur T] [--level +N]` | Change an item's length and/or level. |
| `move <ch> <n> <to>` | Move item *n* to position *to*. |
| `remove <ch> <n>` | Remove item *n*. |
| `clear <ch>` | Empty the playlist (it stops). |

### Saved playlists

| Command | What it does |
| --- | --- |
| `save <A\|B> <name>` | Save the channel's playlist under a name (an existing name is replaced). |
| `load <A\|B> <name>` | Load a saved playlist onto the channel. It stays stopped: use `play`. |
| `delete playlist <name>` | Delete a saved playlist. |

### Sessions

A session runs every playlist on every box together for a set length, or until stopped. The clock pauses while an override holds a channel that is the only thing playing.

| Command | What it does |
| --- | --- |
| `session start` | Start (or resume) every playlist and the clock. Needs a box. |
| `session pause` | Pause every playlist. |
| `session stop` | Stop every playlist and rewind the clock. |
| `session length <T>` | Set the length, for example `session length 45m` or `session length off`. |
| `session save <name>` / `session load <name>` | Save the session: for every channel of every box, the base level, the playlist and its play order, and the length. Or load one: it sets all of those and stays stopped. A load that raises a level by more than 30 needs `--yes`. With one box a session holds its two channels; with more, each box's. A session saved before levels were kept holds none: `saved` marks it "no levels saved", `session load` says the levels were left as they were, and `session save <same name>` after setting them adds the levels. **A session that uses more than one box is refused unless every one of those boxes is connected** (it says which is missing and sends nothing); `saved` marks such sessions. |
| `session clear` | Clear the loaded content: playback stops, every playlist on every box is emptied, overrides are cancelled, and no session is loaded any more. Base levels and the session length are left as they are, and nothing saved is deleted. |
| `session status` | Name, state and clock. |
| `delete session <name>` | Delete a saved session. |

**What a saved session holds.** For every channel of every box that was connected when you saved it: the base level, the playlist and its play order. Plus the session length. `--box` does not matter to a session: it is always every box. A session saved before levels were kept holds none: `saved` marks it `no levels saved`, `session load` says the levels were left as they were, and `session save <same name>` after setting them adds the levels.

**Loading.**
- It sets the playlists, the length and the levels, and starts nothing. Each level is held to the channel's limit. If that would raise a level by more than 30 it is refused without `--yes`, and the message says which channel and from what to what.
- **A session that uses more than one box needs all of them connected.** It uses the boxes that have something to play in it. If one is not connected (or was forgotten), the load is refused with a message such as `"Evening" uses 2 boxes (Box 1 and Box 2), and Box 2 is not connected, so it was not loaded`, and nothing is changed. A session that uses one box loads whatever else is connected, and even with nothing connected, to get a playlist ready. `saved` marks the ones that cannot be loaded now.
- A session finds its boxes by their keys, so a box you forgot is not replaced by a new one in an old session: set the new box up and save the session again.

**Clearing.** `session clear` is the opposite of loading: playback stops, every playlist on every box is emptied, overrides are cancelled and no session is loaded any more. Base levels and the length stay, and nothing saved is deleted. It asks nothing, because it is a command you typed; the page asks first when the content is unsaved.

### Overrides

An override temporarily adds to or takes from a channel's level for a time, then the level returns and the playlist carries on from where it was.

```bash
dgctl.py override A +10 8                           # +10 for 8 seconds
dgctl.py override both -5 20 --wave tide            # -5 for 20 seconds with the Tide waveform
dgctl.py override A +8 5 --every 45s --times 6      # 5 seconds, every 45 seconds, 6 times
dgctl.py override A +8 5 --every 45s                # ... until cancelled
dgctl.py override-cancel A
```

| Command | What it does |
| --- | --- |
| `override <ch> <±N> <duration>` | Run one. `--wave <waveform>` (default Shade, a steady output), `--every <T>` repeat (the time between starts, longer than the override), `--times <n>` how many runs (needs `--every`). Needs the box. |
| `override-cancel [ch]` | Cancel an override (default both). |
| `preset list` | Saved override presets. |
| `preset save <name> [ch] [±N] [duration]` | Save one: `preset save Pulse A +8 5 --every 20s --times 2`. It does not run it. |
| `preset run <name> [ch]` | Run a saved one, on its own channel or on `ch`. |
| `delete preset <name>` | Delete one. |

### Phone buttons

The DG-LAB app has ten buttons on its socket screen. Tapping one tells the server its number, 0 to 9, and nothing else; what each one does is yours to choose. (The older protocol docs say 0 to 4 are channel A's five buttons and 5 to 9 channel B's. Tap one on the phone and the page says which number it was.) The choice is saved in `config.json`, and the page's **Settings, Phone buttons** shows the same list.

```bash
dgctl.py buttons                       # what each one does now
dgctl.py button 0 stop                 # the stop button on the phone
dgctl.py button 1 level A +2           # raise channel A's base level by 2
dgctl.py button 2 level both -5
dgctl.py button 3 toggle both          # pause, or resume if nothing is playing
dgctl.py button 4 next A
dgctl.py button 5 override Pulse       # run the saved override preset "Pulse"
dgctl.py button 6 session-toggle
dgctl.py button 1 none                 # clear it
```

| Command | What it does |
| --- | --- |
| `buttons` | List what the ten buttons do. |
| `button <n> none` | Clear button *n*. |
| `button <n> stop` | Stop everything. Works without a box. |
| `button <n> toggle\|next\|prev [ch]` | Pause or resume, next item, previous item (default both channels). |
| `button <n> level <ch> <±N>` | Change the base level by a step of 1 to 5. Never goes above the max intensity. |
| `button <n> override <preset>` | Run a saved override preset. |
| `button <n> cancel-override [ch]` | Cancel overrides. |
| `button <n> session-toggle` / `session-stop` | Start or pause the session; stop it. |

Everything except stop needs the box, and the phone's tap says so if there is none. Nothing is assigned until you choose.

### Preferences

| Command | What it does |
| --- | --- |
| `theme system\|light\|dark` | The page's theme (saved, and shared by every device that opens the page). |
| `prefs [--theme T] [--lib-dur D]` | Show them, or set the theme and the default length for new items. |

### Anything else

| Command | What it does |
| --- | --- |
| `raw '<json>'` | Send any command in the page's own format, for example `raw '{"cmd":"bump","arg":{"ch":"A","delta":2}}'`. Add `--json-out` to print the state afterwards. No safety checks are applied to it. |
| `manual` | Print this manual. |

## Several boxes

When the app shows more than one box (a Coyote 3.0 and a 2.0, for example), each is a **box** with a key (`box-1`, `box-2`, in the order they first connected), a name you can change, and its own two channels, levels, playlists and overrides.

```bash
dgctl.py boxes                         # key, name, type, connected or not, the ID the app gave it, levels
dgctl.py rename box-2 Left leg         # names are kept when the program restarts
dgctl.py forget box-2                  # remove a box that is not connected, with its playlists
dgctl.py --box box-2 level A 20        # --box says which box a command is for (before or after the command name)
dgctl.py level B 15 --box box-2
dgctl.py --box box-2 add A tide 1:00
dgctl.py --box all play                # every box, for the commands that name a box and a channel, such as play, pause, halt, mode, add, clear and override
dgctl.py stop --box box-2              # stop that box only; the others carry on
dgctl.py stop                          # stop every box
```

A box is **added** when it connects to the DG-LAB app, and **removed** with `forget` once it is not connected. A connected box cannot be forgotten (it would only come back): `forget` says so and sends nothing, and you disconnect it in the app first. The first box is whichever is first in `boxes`, so forgetting the first one makes the next one the first. Keys (`box-2`) are never reused.

Left out, `--box` is the **first** box, so every command works as it did with one. `status` lists the boxes and says which one the commands act on. `stop`, the `session` commands (start, pause, stop, save, load, clear) and `max` are about everything, not one box. Only the phone buttons use the first box. A 2.0 takes its own frame format and the program converts the waveforms for it, so you never need to think about that here.

## Everything the page can do

Each action in the page and the command that does it:

| On the page | Command |
| --- | --- |
| Stop | `stop` |
| Stop one box (the Stop on a box's card) | `stop --box <key>` |
| Which box the playlists, session tiles and override are showing | `--box <key>` |
| Name a box (Settings) | `rename <key> <name>`; `boxes` lists them |
| Forget a box that is not connected (Settings) | `forget <key>` |
| Channel level (slider, fields, +/-) | `level` |
| Play, pause, stop (rewind), next, previous, click an item to jump | `play`, `pause`, `halt`, `next`, `prev`, `jump` |
| Play once / loop / shuffle | `mode` |
| Add a waveform to a playlist | `add` |
| Change an item's length or level | `set` |
| Drag an item | `move` |
| Remove an item, clear the playlist | `remove`, `clear` |
| Save, load and delete a playlist | `save`, `load`, `delete playlist` |
| Session start, pause, stop | `session start`, `session pause`, `session stop` |
| Session length | `session length` |
| Clear the session (the Clear button beside Saved sessions) | `session clear` |
| Save, load and delete a session | `session save`, `session load`, `delete session` |
| Override: send, cancel | `override`, `override-cancel` |
| Override presets: save, delete, use | `preset save`, `delete preset`, `preset run` |
| Phone buttons (Settings) | `buttons`, `button` |
| Max intensity | `max` |
| Theme, default item length | `theme`, `prefs` |
| See the state | `status`, `watch`, `playlist`, `saved` |
| See which devices are connected | `detect`, `--detect` |

The page's remembered override form (the last values typed into it) is the only thing without its own command; it is a convenience of the page. `raw` can set it.

## Using it in scripts

Commands exit with 0 on success, so they chain with `&&`. A timed routine in a shell script:

```bash
#!/usr/bin/env bash
set -e
dgctl=~/dg-lab-websocket-rs/scripts/dgctl.py

$dgctl stop
$dgctl clear both
$dgctl add A tide 2m
$dgctl add A "air waves" 3m --level +4
$dgctl mode A once
$dgctl level A 12
$dgctl play A
sleep 150
$dgctl override A +6 10
```

Notes for scripts:

- To wait for a box before doing anything: `until dgctl.py --detect >/dev/null; do sleep 2; done`.
- A script is not watching. Put `trap 'python3 .../dgctl.py stop' EXIT INT TERM` at the top if a failure should stop the output.
- `status --json` gives the full state for `jq`: `dgctl.py status --json | jq '.channels.A.level'`.
- Use `--yes` deliberately and sparingly. Without it, a script that asks for a big jump fails safely instead.
- `watch` prints a new line whenever something changes when its output is piped, so `dgctl.py watch | tee session.log` makes a record.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Done, and the state showed it |
| 1 | Not done: the box is not ready, `--detect` found no device, a safety check refused, the name was not found, or the server did not show the change in time |
| 2 | The command line was wrong (the message says how) |
| 3 | Could not connect to the server, or the connection was lost |

## Troubleshooting

| You see | Meaning |
| --- | --- |
| `Cannot reach the server at ...` | The server is not running, or the address or port is different. Use `--url` or `DGLAB_URL`. |
| `... needs the box, and no app is connected. Nothing was sent.` | The phone's app has not paired. Scan the QR code on the page. |
| `... the app is connected but the box is not.` | The app is paired but the box is not connected to the app over Bluetooth. |
| `Sent, but the server's state did not change as expected.` | The server did not apply it. Run `status`, and check the server's terminal or its log in `~/.logs/dg-lab-websocket/`. Try a longer `--timeout` if the box is slow to answer. |
| `would raise the level by N at once ... --yes` | The safety check on big raises. Check the number. |
| A level looks lower than you set | The box has its own soft limit, or the max intensity is lower. `status` shows both. |
| `there is no box 'box-9'. The boxes are: box-1, box-2.` | `--box`, `rename` or `forget` was given a key that does not exist. `boxes` lists them. |
| `This server does not report boxes.` | An older server that knows of one box. Everything works without `--box`. |
| `Box 2 is connected, so it cannot be removed ... Nothing was sent.` | `forget` only removes a box that is not connected, because a connected one would come back. Disconnect it in the DG-LAB app first. |
| `"X" uses 2 boxes (...), and Box 2 is not connected, so it was not loaded.` | A session that uses several boxes needs all of them connected. Connect the missing one in the app and load it again. |
| `"X" uses Box 2, which this program no longer has.` | The box was forgotten. Set up the replacement and save the session again. |
| `Loaded ... It holds no levels` / `[no levels saved ...]` in `saved` | A session saved before levels were kept. Set the levels, then `session save "<name>"`. |
| `No devices connected (no app is connected).` | `--detect` found nothing: the app is not paired, or (`the app is connected, but no device is connected to it over Bluetooth`) the box is off or not connected to the app. Exit code 1. |

## How it works

The page and `dgctl.py` use the same interface: a WebSocket at `/ui/ws` on the server. The server pushes its whole state when anything changes (and small clock ticks), and accepts commands as `{"cmd": ..., "arg": {...}}`. `dgctl.py` connects, waits for the first state, sends your command, then reads updates until the state satisfies what the command should have caused, or the timeout passes. It does not drive the box itself; the server's engine does, so it behaves exactly as if you had used the page.

With more than one box the state has a `boxes` list as well, and `dgctl.py` points the single-box fields (`channels`, `playlists`, `overrides`, `device`) at the box you chose (the first, unless `--box` names another), so every command's check reads that box; `--box` is also added to the commands about a playlist, a channel or an override. `--detect` reads the state's `devices` list, which has every device the apps report as connected, driven or not.

The WebSocket client is about 100 lines of the standard library (RFC 6455: handshake check, masked frames, ping and pong, close, frames that arrive in pieces). The waveform list comes from `GET /data/waveforms.json`.

## Tests

```bash
python3 scripts/test_dgctl.py
```

They run against a small fake console started inside the test, so they need no server and no box. They cover the parsers, the WebSocket client (frames in tiny pieces, large messages, ping), every safety check (nothing is sent when it should not be), the commands, and that every command the page can send is reachable from here. With a fake console that has two boxes, they check that `--box` names the box in commands and that the checks read that box, that `stop` and `stop --box` reach the right boxes, `boxes` and `rename`, and that an unknown box is refused before anything is sent. They also cover `--detect` and `detect --json` (with devices, with none, and against a server that does not list them), forgetting a box (and refusing a connected one), sessions that hold every box's levels and playlists, the refusal of a multi-box session when a box is missing or was forgotten, the `--yes` check on a load that raises a level a lot, sessions without levels, and `session clear`. 65 tests.
