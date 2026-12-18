# Coyote console: design

The UI was designed and tested as a clickable mockup in `web/` (run with `?mock`). This document records the decisions behind it so the real server and any later change stay consistent. Protocol and hardware findings are in `RESEARCH.md`.

## What it is

A personal tool, used at home on the local Wi-Fi, to drive a DG-LAB Coyote 3.0 through the DG-LAB 4 app's socket control. The jobs, in order of importance:

1. Pair the app quickly (scan a QR code).
2. Set a safe level, and **stop instantly**.
3. Run playlists of waveforms, one per channel, optionally as a timed session.
4. Interrupt a channel briefly (an override) without losing the playlist.
5. Save and reload playlists, sessions and override presets.

## Model

- **Two channels, A and B**, each with its own **playlist**, **base level** and optional **override**.
- **Base level**: set by the person with the slider or buttons. Not saved with a playlist. A saved *session* keeps it, and loading the session sets it (held to the channel's limit; a big raise asks first).
- **Item**: a waveform, a duration and a **level relative to the base** ("Base", "+6", "-4"). Output while it plays is `clamp(base + item level, 0, max intensity)`.
- **Play order** per playlist: once, loop or shuffle.
- **Session**: both playlists run together for a length (or until stopped). Start, pause, resume, stop. The clock pauses only when an override holds a channel and nothing else is playing.
- **Override**: temporarily add to or remove from a channel's level (+ or -) for a time, optionally repeating. The playlist is held and resumes where it left off.
- **Max intensity**: default 200, editable in Settings, saved in `config.json`.
- **Holds** (Backoff, Defer, Cooldown): each replaces a channel's output for a while and leaves the base level and playlist as they are, so there is something to go back to. They outrank each other in that order, last until their time or the channel's item ends, and are described in `src/hold.rs`.

## Rules that must hold

- **Loading never starts output.** Loading a playlist or session leaves everything stopped.
- **Only a session can restore an intensity.** A playlist never holds a level. A session holds each connected box's base levels, and loading it sets them, clamped to each channel's cap, with a confirmation when one rises by more than 30. Loading still never starts output.
- **Replacing unsaved work asks first.** Loading over a playlist or session that is unsaved or edited shows a confirm dialog.
- **Stop is always visible** (header, red, `Esc`). It stops the session and playback, cancels overrides and sets both base levels to 0.
- **Presets load into the form and never fire.** An override only runs when "Send override" is pressed.
- **Levels jump** at item boundaries. The one ramp is the 30 s climb back after a Defer or Cooldown, and an item boundary cuts it short with a jump.
- **Nothing raises a held channel.** Lowering is always allowed. Stop ends every hold except a Backoff, which keeps counting.
- **The server clamps everything** to 0 and the max intensity. The browser is never trusted.
- **Delete takes two presses**; saving over an existing name says "Replace".
- Space starts or pauses the session. Neither key does anything while a dialog or menu is open.

## Layout

Desktop (two columns, rail 320 to 380 px):

- **Rail:** device (name, battery, show pairing code), or pairing (a **Wi-Fi | Tailscale** toggle, QR, steps, address, "waiting for the app") until an app attaches; then **base level** per channel. The toggle is a two-button segmented control; when Tailscale is chosen but no address was found, a one-line note says why and the code stays on Wi-Fi.
- **Workspace, top to bottom:** **Session** (name, length, saved sessions, one now-playing block per channel, the scope, start/pause/stop and a progress clock), **Override**, then **Channel A playlist** and **Channel B playlist**.

Phone (single column): session, base level, override, playlists, then device or pairing. While pairing is the job it comes first. Rows stack into three lines (name, strip, steppers) on phones and in the narrow two-column range (992 to 1279 px).

Overlays: waveform **library** (offcanvas), **Settings**, **Save** and **Confirm** dialogs, and a toast. The pairing states are *waiting for the app*, *app connected, no box*, and *box ready*.

## The scope

Shows 2 s of past and 8 s of future for both channels, scrolling past a fixed playhead.

- Heights show the level each channel will actually output, drawn against the highest level currently in play (never below 20), so shapes stay readable at any max intensity.
- Item boundaries are dashed lines labelled with the next waveform.
- Override segments are outlined in white and labelled "Override +N" or "Override -N", with the playlist drawn pushed later by the override's length.
- Everything on a lane scrolls together. The held playlist's past side follows the override clock (this was a bug once; see the measurements in the history).
- Clock values from the server must be current at the moment each message is sent.

## Visual design

- **Colour:** cool mint-grey paper, one ink, and two channel colours used everywhere a channel appears (badges, readouts, sliders, progress, active rows). Red is for Stop only. Dark mode lifts the channel colours.

  | Token | Light | Dark |
  | --- | --- | --- |
  | paper / surface / sunk | `#E9EFED` / `#F7FAF9` / `#EDF2F0` | `#0B161A` / `#12232A` / `#0E1C21` |
  | ink / ink-2 | `#16252B` / `#4A5D63` | `#E4EEEC` / `#97ADB1` |
  | line / line-strong | `#D2DDDB` / `#B4C4C1` | `#23393C` / `#33504F` |
  | channel A / B | `#0B7A83` / `#B3620A` | `#4CC3CC` / `#F2A650` |
  | stop / ok / focus | `#C42B38` / `#2F9E62` / `#1F6FDB` | `#E5484D` / `#52C98A` / `#6EA8FF` |

  The scope has its own dark ground (`#0F1D22`, `#081216` in dark mode) in both themes.
- **Type:** Bricolage Grotesque (variable: weight 200 to 800, width 75 to 100), vendored so it works offline. Display text and numerals use a condensed width (75 to 92 percent); numerals are tabular. Sentence case everywhere: no all-caps labels, no mono labels, no arrows or decorative separators in text.
- **Components:** Bootstrap 5.3 for reboot, buttons, dropdowns, dialogs, offcanvas, toast and switch, re-skinned through its CSS variables; jQuery 3.7. Icons are an inline SVG sprite.
- **Motion:** only motion that answers an action or conveys state (the scope, the playing-bars indicator, a waiting spinner). `prefers-reduced-motion` is respected.
- **Accessibility:** visible keyboard focus, labelled controls, 44 px touch targets for the main controls, contrast checked in both themes, no horizontal scroll at phone width.

## Copy

Plain words, active voice, sentence case. A control says what it does and keeps its name through the flow ("Start session", then "Pause session"). Errors and empty states say what to do next. Examples: "Your playlist is empty", "Replace the channel A playlist?", "The session clock is paused while an override runs."

## Remote access

One setting, two controls (the pairing card and Settings), one rule: it changes only which address the pairing code and QR give, never what the console listens on. It is off by default and kept in `config.json`. The page and the QR always show the same code, and a failure is said once, in plain words with the command that fixes it, not repeated. See `RESEARCH.md`, 6.17.

## Things the page stores

Nothing important. Everything persistent lives on the server in `~/.config/dg-lab-websocket/` (see `RESEARCH.md`, 6.10). The browser keeps only a copy of the theme so the page does not flash while it loads.

## Pawprints

The wireless button is built in steps (`docs/RESEARCH.md`, section 6.16, and the mockups `mockups/pawprint-console.html` and `mockups/multibox-pawprint.html`). Built: pairing, saved Pawprints that connect by themselves, live readings, and rules, in a chip in the top bar, a card in the left column, a panel under Override and a sheet. Rules turn readings into the same commands the page sends, so every cap and the Stop button still apply; they have an on/off switch that starts off, a limit on what the Pawprints may add, and a choice of what happens if a link drops. Not built: the reaction test and lighting the Pawprint's lights, and a rule for which override wins when the person's and a Pawprint's meet (today a new override replaces the running one).
