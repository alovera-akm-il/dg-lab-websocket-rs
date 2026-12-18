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
- [Backoff, Defer and Cooldown](#backoff-defer-and-cooldown)
- [Several boxes](#several-boxes)
- [Pawprints and their rules](#pawprints-and-their-rules)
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
dgctl.py backoff                      # both channels off for 60 s, on every box (also: defer, cooldown, end-early)
dgctl.py stop                         # EMERGENCY STOP
dgctl.py --detect                     # which devices are connected (exits 1 if none)
dgctl.py boxes                        # with more than one box: which are there (then use --box, see Several boxes)
dgctl.py paw                          # the Pawprints (wireless buttons): which are connected, and whether their rules are on
dgctl.py remote on                    # pairing code gives the Tailscale address (remote off: the Wi-Fi one; remote: show which)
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

- **`stop` is always allowed and needs nothing.** It sets every channel of every box to 0, stops every playlist and the session, cancels overrides, and clears what the boxes have queued (`stop --box <key>` does that for one box only). It works even when no box is connected. Put it where you can type it fast. It ends a Defer or Cooldown too; a Backoff keeps counting its minute, and `stop` says so.
- **Nothing raises a held channel.** While [Backoff, Defer or Cooldown](#backoff-defer-and-cooldown) holds a channel, `level` upwards, `override` and `preset run` are refused (`... is held by Backoff (0:42 left) ... Nothing was sent.`). Lowering still works.
- **Nothing is sent when the box is not ready.** `play`, `level`, `override` and `session start` check first and say `needs the box ... Nothing was sent.`
- **A level is watched after it is set.** `level` keeps an eye on the channel for a few seconds and lowers it back, with a warning and exit code 1, if it climbs above what you asked for (see [Levels](#levels)).
- **Big raises need `--yes`.** A single command that raises a level (or an override) by more than **30** is refused with an explanation. Check the number, and add `--yes` (or `-y`) if you mean it. Lowering never needs it. This catches typos like `level A 80` when you meant `8`. The same goes for ending a Backoff early when base is more than 30 (it jumps straight back), for a `defer` set to go above the current level, and for moving a running Defer up.
- **The server's own limits still apply.** It clamps every level to 0 and the max intensity (default 200, change with `max`), and for each channel to the limit the app reports for it, whichever is lower; `status` shows an app limit when it is below the max. The box has its own soft limit as well, which the lowest of these respects.
- **Loading never starts anything.** `load` and `session load` leave things stopped. A playlist holds no level; a **session** does: `session load` sets the base level of every channel of every connected box that the session has one for, held to the channel's limit. A load that would raise a level by more than 30 is refused unless you add `--yes`, like any other big raise, and says which channel.
- **Pawprint rules start off, and `stop` does not switch them off.** A rule can change levels, so the switch (`paw arm`) is off every time the server starts, and a new rule is a **dry run** (it logs what it would do and sends nothing) until you give it `--live`. What the rules may add to a channel is capped by `paw limit` (default +25, at most 100, all rules and every layer of a stack together; a reduction is never limited), and the max intensity and each channel's own limit still apply on top. The console's `stop` sets everything to 0 but a rule can fire again after it: **`paw arm off` is how you stop the rules.** See [Pawprints and their rules](#pawprints-and-their-rules).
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
| `paw` | The Pawprints, and whether their rules are on. `status` ends with a `Pawprints` line too (only when the server has any saved or any rule). See [Pawprints and their rules](#pawprints-and-their-rules). |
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
| `level ... --verify SECONDS` / `--no-verify` | How long to keep watching the level after it shows (default 2.5 s), or not to. See below. |
| `max [N]` | Show, or set, the max intensity (1 to 200). It is saved, and a channel above it is lowered. |
| `stop` | **Emergency stop** (see Safety). |

The server moves the box's level one step at a time and the printed line confirms the *base* you asked for. `status` shows the output while it catches up.

**`level` watches what it set.** The box can only be told "add N" (there is no "set to N"), so a server that sends a step twice leaves the channel above what you asked for, and it can look right for a moment first (seen on a real box: set 50, got 100; the server now guards against it, and this is the second line of defence, which also covers an older server). After the level shows, `level` keeps watching for 2.5 seconds (`--verify SECONDS` to change, `--no-verify` to skip; `level both` watches both channels together). If a channel has gone **above** what you asked for, it prints `WARNING: Channel A settled at 100, above the 50 you asked for ...` on stderr, lowers it back to the level you asked for, and exits **1**. It only ever lowers, and only to your number: if something else raises the same channel in those seconds (a phone button, a Pawprint rule, the wheel on the box), `level` will lower it too, so use `--no-verify` when you expect that. A channel that ends up *below* what you set is only noted (`Note: ...`), and a channel held by Backoff, Defer or Cooldown is not checked.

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
| `remote [on\|off]` | Show, or switch, remote access: the pairing code gives the Tailscale Serve address instead of the Wi-Fi one. With no argument it shows the state and the address in use. `on` waits up to 10 s for the address to be found and prints it and the page's address; if it cannot be found it prints why (no Serve entry, `tailscale` could not be run) and exits 1, leaving the code on the Wi-Fi address. `off` goes back to Wi-Fi. Both are saved. It is refused (exit 1) on a server that does not offer it (`--relay-url`, or one older than this). Example: `dgctl.py remote on && dgctl.py remote`. Setting up Tailscale Serve is in the main README. |
| `prefs [--theme T] [--lib-dur D]` | Show them, or set the theme and the default length for new items. |

### Anything else

| Command | What it does |
| --- | --- |
| `raw '<json>'` | Send any command in the page's own format, for example `raw '{"cmd":"bump","arg":{"ch":"A","delta":2}}'`. Add `--json-out` to print the state afterwards. No safety checks are applied to it. |
| `manual` | Print this manual. |

## Backoff, Defer and Cooldown

Three buttons that ease a channel off for a while without touching its playlist. Item timers and the session clock keep running, and each channel is released when its own item ends. The server does the holding and the timing; these commands only press the buttons.

```bash
dgctl.py backoff                       # off for 60 s, then straight to base until the item ends
dgctl.py defer                         # below (or above) the level each channel is at now, for a while, then 30 s back
dgctl.py cooldown                      # down to base for a while, then 30 s back
dgctl.py end-early                     # end whatever can be ended now
dgctl.py holds                         # what Defer and Cooldown are set to, and what is held
dgctl.py holds --below 15 --defer-time 90 --cooldown-time 3m
dgctl.py --box box-2 backoff           # one box only
```

| Command | What it does |
| --- | --- |
| `backoff` | Both channels to 0 for 60 s, then straight to base, and the item playing stays at base until it ends. If the item ends first the Backoff ends with it, but a channel is always off for at least 10 s. Nothing about it can be set. |
| `defer` | Each channel goes a set amount below (or above) the level it is at when pressed, never under 0, for a set time, then climbs back to the item's level along an S-shaped curve over 30 s. Pressing it again starts its time again without stepping further. It says what level each channel goes to. |
| `cooldown` | Each channel goes down to base (one already lower stays put) for a set time, then climbs back the same way. |
| `end-early` | A Defer or Cooldown starts its 30 s climb now. A Backoff that has been off for 10 s goes straight to base. It acts on every box, so it takes no `--box`. |
| `holds` | Shows the settings and every held channel. |
| `holds --below N` or `--above N` | How far a Defer goes from the current level, 0 to 50 (default 20 below). |
| `holds --defer-time T` | How long a Defer lasts, 1 to 120 seconds (default 60). |
| `holds --cooldown-time T` | How long a Cooldown lasts: 90, 120 or 180 seconds (default 90). |

- **Every box, unless you say.** Like the buttons on the page, `backoff`, `defer` and `cooldown` act on every connected box. `--box <key>` narrows them to one. (Most other commands act on the first box when you leave it out.)
- **Backoff outranks Cooldown, which outranks Defer.** A weaker button cannot replace a stronger one: if it would hold nothing it is refused, and if only some channels are stronger it says which were left as they were.
- **Settings apply at once**, including to a Defer or Cooldown that is running. They are saved in `config.json` and with a saved session, so `session load` brings them back.
- Pressing one cancels any override on the channels it holds.
- `status` shows a line under each held channel, with the time left and what follows, and `watch` counts it down. A channel at base after a Backoff says so.
- The server does not keep holds across a restart.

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

Left out, `--box` is the **first** box, so every command works as it did with one. `status` lists the boxes and says which one the commands act on. `stop`, the `session` commands (start, pause, stop, save, load, clear) and `max` are about everything, not one box. So are `backoff`, `defer` and `cooldown` when `--box` is left out, and `end-early` and `holds` always. Only the phone buttons use the first box. A 2.0 takes its own frame format and the program converts the waveforms for it, so you never need to think about that here.

## Pawprints and their rules

A **Pawprint** is DG-LAB's small wireless button. It senses a press, how much it is moved, and three tilt angles. The console connects to it over Bluetooth, shows its live readings, and can run **rules** that turn those into commands: "when it is shaken, add 10 to channel A for 8 seconds", "when it is pressed three times, stop". Every action a rule takes is a command the page could send, so every cap and Stop still applies. `dgctl.py paw` does everything the page's Pawprint panel does. It needs a server that has Pawprint support (`paw` says so if not).

```bash
dgctl.py paw                                # the Pawprints, the switch, the limit, what happens if a link drops
dgctl.py paw scan                           # look for one that is switched on: hold its button until the lights alternate white and blue
dgctl.py paw pair 18:24:13:02:64:18         # save it (it then connects by itself whenever it is switched on)
dgctl.py paw rename "Pawprint 1" Left wrist
dgctl.py paw live                           # its readings, until Ctrl-C
dgctl.py paw rule add "Shake up" --when shake:90/0.2 --do override:+10/8s --channel A --cooldown 0
dgctl.py paw rule set 1 --do override:+15/8s --live    # an edit applies at once, even while the rule is running
dgctl.py paw limit 40                       # the most the Pawprints may add to a channel
dgctl.py paw arm on                         # switch the rules on (they are off every time the server starts)
dgctl.py paw arm off                        # ...and off: this is how you stop the rules
```

A Pawprint is named by its name, its Bluetooth address, or a part of either that fits only one (`paw live main`, `paw identify 60:87`). When only one is saved you can leave it out. Every Pawprint is called `47L120300` by the hardware, so the console saves each by its address and gives it a name you can change.

| Command | What it does |
| --- | --- |
| `paw` or `paw list [--json]` | The saved Pawprints (name, address, connected or not, battery, signal), whether the rules are on, the limit and the link-loss policy. |
| `paw scan` | Looks for Pawprints that are switched on and not saved, for a few seconds, and prints each with its signal. A Pawprint already saved is marked. |
| `paw pair <address>` | Saves a Pawprint, named `Pawprint 1`, `2`... It connects by itself from then on. |
| `paw connect [p] [--wait S]` | Connects now (waits up to 20 s). `paw disconnect [p]` disconnects and keeps it disconnected until `connect`. `paw forget [p]` removes it. |
| `paw rename <p> <name>` | Renames it (saved). |
| `paw auto <p> on\|off` | Whether it connects by itself when switched on. |
| `paw identify [p]` | Flashes its lights white for two seconds, to tell which one it is. Needs it connected. |
| `paw live [p] [--seconds S] [--every S]` | Prints its readings: button, movement (one number with no direction, tops out at 127), the tilt angles x, y, z, and the voltage input. At most one line every 0.25 s. |
| `paw arm on\|off` | The switch for rules. Off, they only log what they would do. **Off every time the server starts**, and a Pawprint connecting by itself never switches it on. Switching off also hands back anything a stack was holding. |
| `paw limit [N]` | Shows or sets the most the Pawprints may add to a channel, 0 to 100 (default 25). It is saved with the Pawprint settings, and it is the range of the page's Change slider. It holds the total of all rules and every layer of a stack; lowering it brings a running stack down at once. A reduction is never limited. |
| `paw loss [stop\|keep\|lower]` | What happens when the link to a Pawprint that has rules drops: stop everything (default), keep going and hand back what its rules added, or lower every channel by 10. |
| `paw log [-n N]` | What the Pawprints and their rules did, oldest first. The server keeps the last 60. |
| `paw rules [--json]` | Every rule, with its number, state, how often it fired, any stack it is holding, and its words. |
| `paw rule add <name> ...` | Makes a rule. See below. |
| `paw rule set <n> ...` | Changes a rule. It applies at once, even while the rule is running. |
| `paw rule show <n>` | One rule in words and as JSON. `on`, `off`, `delete` and `try` do what they say; `try` runs it once as a dry run and shows what it would have done. |

### Making a rule

A rule has a **trigger** (`--when`), an **action** (`--do`) and what it is for (`--channel`, and `--box` for another box than the first). New rules are a **dry run** until `--live`.

| `--when` | The Pawprint is... |
| --- | --- |
| `press` | pressed (once, as it goes down) |
| `hold:2` | held for 2 s |
| `multi:3/2` | pressed 3 times within 2 s |
| `shake:90/0.2` | moving above 90 (1 to 126) for 0.2 s (the time is optional) |
| `still:4/60` | moving below 4 for 60 s |
| `tilt:x=-19..21,z<46` | tilted: per axis, `x=lo..hi` fires outside that range, `x>21` above, `x<-19` below. Axes you leave out are ignored. `paw live` shows the angles. |
| `volt:60..100` | giving a voltage input outside the range (experimental on the Pawprint itself) |
| `chance:30` | pressed, and a 30 in 100 chance comes up |

Give `--when` more than once to combine triggers: all of them must hold (`--any` for any of them), together for `--span` seconds. A press beside other triggers counts for one second.

| `--do` | The console... |
| --- | --- |
| `stop` | does what the Stop button does |
| `pause`, `play`, `next`, `prev` | does that to the playlists of the box and channel the rule is for |
| `session` | starts the session, or pauses it if it is running |
| `override:+8/6s/TIDE` | adds 8 for 6 s with a waveform (default SHADE). A temporary change |
| `follow:0..25` | while the trigger lasts, adds 0 to 25 extra, following the reading (just past the limit to the furthest) |
| `cancel` | cancels the temporary change on that channel |
| `bump:+2` | changes the base level by 2, and it stays |
| `ramp:+1/2s/10` | adds 1 to the base level every 2 s while the trigger lasts, up to +10 |

**Stacking.** For `override`, `bump` and `ramp`, a repeat of the **same kind of trigger** adds to what it already did, and the total is held to the limit (`paw limit`). A temporary change **adds the new change and starts its time again for the whole stack**: with +20 for each shake and a limit of 40, the second shake makes +40, for the full duration again, and a third stays at +40. A base-level change adds again on each repeat up to the limit; `ramp` carries on creeping from where it got to. The kind of trigger is the kinds in `--when`: two shake rules stack with each other, but a press rule never joins a shake rule's stack, and a temporary change from a different kind **replaces** the stack, as an override always replaced the one before it. `--no-stack` turns stacking off for a rule: a repeat replaces a temporary change, and a base-level change or a ramp adds once and then nothing, until the channel is back at 0. If you set an override of your own on a channel, stacking there stops and yours wins. **A rule's cooldown still applies**, so repeats only stack if `--cooldown` is short or 0.

| Option | |
| --- | --- |
| `--from <p>` | The Pawprint the rule listens to (default: the only one). |
| `--channel A\|B\|both` | The channel the action is for (default both). `--box <key>` names the box (default the first). |
| `--cooldown S` | At most once every S seconds. `--max N`: no more than N times (0 = no limit). |
| `--any`, `--all`, `--span S`, `--combine max\|avg` | How several triggers join, how long they hold together, and which reading `follow` takes. |
| `--no-stack`, `--stack` | Stacking off or on (see above). `set` keeps what the rule had unless you say. |
| `--live`, `--dry` | The rule acts, or only logs. `--live` is what takes a new rule out of its dry run. |
| `--name <name>` | `set`: a new name. |

```bash
dgctl.py paw rule add "Panic stop" --when multi:3/2 --do stop                 # three presses in 2 s: stop
dgctl.py paw rule add "Stand up" --when tilt:z<46 --do pause --channel both    # laid down, pause
dgctl.py paw rule add "Harder" --when shake:90/0.2 --do override:+20/10s --cooldown 0 --live
dgctl.py paw limit 40 && dgctl.py paw arm on                                   # two shakes in 10 s make +40
dgctl.py paw rule set 3 --cooldown 5                                           # tune it while it runs
dgctl.py paw rule try 3                                                        # what would it do?
dgctl.py paw rules
```

If the server refuses a rule (a trigger with no conditions, no Pawprint to listen to) the command prints its reason and exits with 1. The server also cleans rules up (every number is brought into range), so `paw rules` can show slightly different numbers from the ones you typed.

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
| Backoff, Defer, Cooldown | `backoff`, `defer`, `cooldown` |
| End early (the bar at the bottom) | `end-early` |
| Defer's side, amount and time, and Cooldown's time | `holds --below`, `--above`, `--defer-time`, `--cooldown-time` |
| The countdowns and what follows | `holds`, `status`, `watch` |
| Pawprints: look, pair, connect, disconnect, forget, rename, connect by itself, identify | `paw scan`, `paw pair`, `paw connect`, `paw disconnect`, `paw forget`, `paw rename`, `paw auto`, `paw identify` |
| Pawprint live readings | `paw live` |
| Pawprint rules: the switch, the limit, the link-loss choice (Safety tab) | `paw arm`, `paw limit`, `paw loss` |
| Pawprint rules: make, edit (applies live), switch, try, delete | `paw rule add`, `paw rule set`, `paw rule on`, `paw rule off`, `paw rule try`, `paw rule delete` |
| What the Pawprints did (the log), the rules in words | `paw log`, `paw rules` |
| Max intensity | `max` |
| Theme, default item length | `theme`, `prefs` |
| Pairing card Wi-Fi \| Tailscale toggle, Settings, Remote access | `remote [on\|off]` |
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
| 1 | Not done: the box is not ready, `--detect` found no device, a safety check refused, the name was not found, the server did not show the change in time, or `level` found the channel had gone above what you asked for and lowered it back |
| 2 | The command line was wrong (the message says how) |
| 3 | Could not connect to the server, or the connection was lost |

## Troubleshooting

| You see | Meaning |
| --- | --- |
| `Cannot reach the server at ...` | The server is not running, or the address or port is different. Use `--url` or `DGLAB_URL`. |
| `... needs the box, and no app is connected. Nothing was sent.` | The phone's app has not paired. Scan the QR code on the page. |
| `... the app is connected but the box is not.` | The app is paired but the box is not connected to the app over Bluetooth. |
| `Remote access is on, but there is no address yet: No Tailscale Serve entry forwards to this console ...` (exit 1) | `tailscale serve status` shows no entry forwarding to the console's port. Run the command in the message (`tailscale serve --bg --https=<port> http://127.0.0.1:<port>`), or set `remoteUrl` in `config.json`. The code stays on the Wi-Fi address meanwhile. |
| `this server does not offer remote access (it was started with --relay-url, or it is an older version).` | The console was started with `--relay-url`, or is older than this. Update it: run `scripts/service/install.sh` again. |
| `this server does not report Pawprints` | The server is older than the Pawprint support. Update it. |
| `paw scan` finds nothing | The Pawprint is not advertising: hold its button until the three lights alternate white and blue, keep it near the computer, and disconnect it in the DG-LAB app first (a Pawprint talks to one program at a time). |
| `paw connect` keeps trying | It has to be switched on and in range. A link that drops often is usually a weak signal: `paw list` shows the signal and any missed readings. |
| `The rule was not saved: ...` (printed by `paw rule add` or `set`) | The server's reason: a rule needs one to six triggers and a Pawprint that is saved. |
| `Sent, but the server's state did not change as expected.` | The server did not apply it. Run `status`, and check the server's terminal or its log in `~/.logs/dg-lab-websocket/`. Try a longer `--timeout` if the box is slow to answer. |
| `WARNING: Channel A settled at 100, above the 50 you asked for ...` (exit 1) | The server stepped the level up more than once. `level` lowered it back to 50 (the next line says `is back at 50`). If it says it is still above, lower it with `stop` or `level A 50`. Update the server (`scripts/service/install.sh --build`) if it was installed before 2026-12-18; if it still happens on a current server, that is a bug to look into. |
| `would raise the level by N at once ... --yes` | The safety check on big raises. Check the number. |
| `... channel A is held by Backoff (0:42 left), so nothing can raise it yet.` | Wait, or `end-early`. |
| `Defer cannot replace Cooldown, which is holding every channel.` | A stronger button is in effect. `end-early` it first, or let it run. |
| `a Backoff is off at least 10 s: it can be ended in ...` | A Backoff cannot be ended in its first 10 seconds. |
| `this server has no Backoff, Defer or Cooldown` | The server is older than the three buttons. Update it: run `scripts/service/install.sh` again. |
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

The Pawprint commands use two more kinds of message on the same socket: `{"t":"pawprints", ...}` (the saved Pawprints, the rules, the switch, the limit, the link-loss choice and the log, sent whenever any of them changes) and `{"t":"paw","id","s":[button, movement, x, y, z, voltage]}` (a live reading, ten a second, sent only while a page or `paw live` is connected), and the commands `pawScan`, `pawPair`, `pawConnect`, `pawDisconnect`, `pawForget`, `pawRename`, `pawAuto`, `pawIdentify`, `pawArm`, `pawCap`, `pawLoss`, `pawRuleSave`, `pawRuleDelete`, `pawRuleToggle` and `pawRuleTry`. `paw rule add` builds the same rule JSON the page does and waits for the server's list to show it; `raw` can send any of them.

## Tests

```bash
python3 scripts/test_dgctl.py
```

They run against a small fake console started inside the test, so they need no server and no box. They cover the parsers, the WebSocket client (frames in tiny pieces, large messages, ping), every safety check (nothing is sent when it should not be), the commands, and that every command the page can send is reachable from here. With a fake console that has two boxes, they check that `--box` names the box in commands and that the checks read that box, that `stop` and `stop --box` reach the right boxes, `boxes` and `rename`, and that an unknown box is refused before anything is sent. They also cover `--detect` and `detect --json` (with devices, with none, and against a server that does not list them), forgetting a box (and refusing a connected one), sessions that hold every box's levels and playlists, the refusal of a multi-box session when a box is missing or was forgotten, the `--yes` check on a load that raises a level a lot, sessions without levels, and `session clear`. For the Pawprint commands the fake console also holds a Pawprint list and rules, and the tests check what each command sends and says: scanning and pairing (and refusing a bad address before sending), naming a Pawprint by a part of its name or address, connecting, disconnecting and forgetting, the switch, the limit (and refusing one out of range), the link-loss choice, a server without Pawprints, reading every trigger and action word, making a rule as a dry run with the right box, channel and limits, refusing an incomplete one before anything is sent, showing the server's reason when it refuses one, editing only what was named (and keeping the stacking choice), listing rules in words with their stacks, and switching, trying and deleting them. For Backoff, Defer and Cooldown they check that each button holds every box unless `--box` names one, that a weaker button cannot replace a stronger one, that nothing is sent to raise a held channel while lowering still works, `end-early` before and after a Backoff's first 10 seconds, the `--yes` checks, the settings and their ranges, and what `status` and `stop` say. 98 tests.
