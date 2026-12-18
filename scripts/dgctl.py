#!/usr/bin/env python3
"""dgctl: control the Coyote console from a terminal.

It talks to the running web server over the same WebSocket the web page uses, so it can do everything the page can.
It needs nothing but Python 3.8 or newer (the WebSocket client is built in).

    dgctl.py status
    dgctl.py level A 30
    dgctl.py add A TIDE 60 --level +6
    dgctl.py play
    dgctl.py stop
    dgctl.py backoff                    (also `defer` and `cooldown`: ease the channels off for a while; `end-early` ends it)
    dgctl.py --detect                   (the devices the apps report as connected)
    dgctl.py boxes                      (with more than one box; `--box box-2` says which one a command is for)
    dgctl.py paw                        (the Pawprints, the wireless buttons; `paw rule add ...` makes a rule for one)

`dgctl.py manual` prints the full manual (scripts/README.md). `dgctl.py <command> --help` explains one command.
"""
import argparse
import base64
import hashlib
import json
import os
import re
import socket
import ssl
import struct
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

DEFAULT_URL = "http://127.0.0.1:4000"
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

# A single command may not raise a level by more than this without --yes. Stop is always allowed.
BIG_RAISE = 30

# The most one tap on a phone button may change a level by (src/buttons.rs).
MAX_BUTTON_STEP = 5

# Backoff, Defer and Cooldown (src/hold.rs). A later one replaces an earlier one, not the other way round.
HOLD_NAME = {"defer": "Defer", "cooldown": "Cooldown", "backoff": "Backoff"}
HOLD_RANK = {"defer": 1, "cooldown": 2, "backoff": 3}
HOLD_THEN = {"base": "straight to base", "next": "straight to the next item", "finished": "the playlist is finished"}
MAX_DEFER_AMOUNT, MAX_DEFER_SECS, COOLDOWN_SECS = 50, 120, (90, 120, 180)

# The server's limits on durations, in seconds (src/model.rs).
MIN_ITEM, MAX_ITEM, MAX_OVERRIDE, MAX_SESSION = 5, 1800, 600, 8 * 3600

EXIT_OK, EXIT_FAILED, EXIT_USAGE, EXIT_NO_SERVER = 0, 1, 2, 3


class Usage(Exception):
    """The command line is wrong."""


# After a level change, watch the channel this long to see that it stayed where it was set (see verify_levels).
VERIFY_SECS = 2.5


class Refused(Exception):
    """A safe reason not to send the command."""


class WSError(Exception):
    """The WebSocket connection failed or closed."""


# ---------------------------------------------------------------------------------------------------------------------
# A small WebSocket client (RFC 6455): handshake, masked text frames out, text frames in, ping/pong, close.
# ---------------------------------------------------------------------------------------------------------------------


class WebSocket:
    def __init__(self, url, timeout=5.0):
        u = urllib.parse.urlparse(url)
        secure = u.scheme in ("wss", "https")
        host = u.hostname
        if not host:
            raise WSError("no host in %r" % url)
        port = u.port or (443 if secure else 80)
        try:
            raw = socket.create_connection((host, port), timeout)
        except OSError as e:
            raise WSError("cannot connect to %s:%d (%s)" % (host, port, e)) from e
        self.sock = ssl.create_default_context().wrap_socket(raw, server_hostname=host) if secure else raw
        self.buf = b""
        key = base64.b64encode(os.urandom(16)).decode()
        path = (u.path or "/") + ("?" + u.query if u.query else "")
        request = (
            "GET %s HTTP/1.1\r\nHost: %s:%d\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            "Sec-WebSocket-Key: %s\r\nSec-WebSocket-Version: 13\r\nUser-Agent: dgctl\r\n\r\n" % (path, host, port, key)
        )
        self.sock.sendall(request.encode())
        head = self._read_until(b"\r\n\r\n", timeout)
        lines = head.decode("latin-1").split("\r\n")
        if " 101 " not in lines[0]:
            raise WSError("the server did not accept the WebSocket: %s" % lines[0])
        accept = {k.lower(): v.strip() for k, v in (l.split(":", 1) for l in lines[1:] if ":" in l)}.get("sec-websocket-accept")
        expected = base64.b64encode(hashlib.sha1((key + WS_GUID).encode()).digest()).decode()
        if accept != expected:
            raise WSError("the server's WebSocket handshake answer was wrong")

    def _read_until(self, marker, timeout):
        self.sock.settimeout(timeout)
        while marker not in self.buf:
            try:
                chunk = self.sock.recv(65536)
            except socket.timeout:
                raise WSError("timed out waiting for the server")
            if not chunk:
                raise WSError("the server closed the connection")
            self.buf += chunk
        i = self.buf.index(marker) + len(marker)
        head, self.buf = self.buf[:i], self.buf[i:]
        return head

    def send_text(self, text):
        self._send_frame(0x1, text.encode("utf-8"))

    def _send_frame(self, opcode, payload):
        n = len(payload)
        head = bytes([0x80 | opcode])
        if n < 126:
            head += bytes([0x80 | n])
        elif n < 65536:
            head += bytes([0x80 | 126]) + struct.pack(">H", n)
        else:
            head += bytes([0x80 | 127]) + struct.pack(">Q", n)
        mask = os.urandom(4)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        try:
            self.sock.sendall(head + mask + masked)
        except OSError as e:
            raise WSError("connection lost while sending (%s)" % e) from e

    def _take_frame(self):
        """One complete frame from the buffer, or None if more bytes are needed. Nothing is consumed until it is whole."""
        b = self.buf
        if len(b) < 2:
            return None
        fin, opcode = bool(b[0] & 0x80), b[0] & 0x0F
        masked, n, pos = bool(b[1] & 0x80), b[1] & 0x7F, 2
        if n == 126:
            if len(b) < 4:
                return None
            n, pos = struct.unpack(">H", b[2:4])[0], 4
        elif n == 127:
            if len(b) < 10:
                return None
            n, pos = struct.unpack(">Q", b[2:10])[0], 10
        mask = b""
        if masked:
            if len(b) < pos + 4:
                return None
            mask, pos = b[pos:pos + 4], pos + 4
        if len(b) < pos + n:
            return None
        payload = b[pos:pos + n]
        if masked:
            payload = bytes(c ^ mask[i % 4] for i, c in enumerate(payload))
        self.buf = b[pos + n:]
        return fin, opcode, payload

    def recv_text(self, timeout):
        """The next text message, or None if none arrives within `timeout` seconds."""
        deadline = time.monotonic() + timeout
        message, started = b"", False
        while True:
            frame = self._take_frame()
            if frame is None:
                left = deadline - time.monotonic()
                if left <= 0:
                    return None
                self.sock.settimeout(left)
                try:
                    chunk = self.sock.recv(65536)
                except socket.timeout:
                    return None
                except OSError as e:
                    raise WSError("connection lost (%s)" % e) from e
                if not chunk:
                    raise WSError("the server closed the connection")
                self.buf += chunk
                continue
            fin, opcode, payload = frame
            if opcode == 0x9:  # ping: answer so the server keeps the connection
                self._send_frame(0xA, payload)
            elif opcode == 0xA:
                pass
            elif opcode == 0x8:
                raise WSError("the server closed the connection")
            elif opcode in (0x1, 0x0):
                message += payload
                started = True
                if fin:
                    return message.decode("utf-8", "replace")
            elif started:
                continue

    def close(self):
        try:
            self._send_frame(0x8, struct.pack(">H", 1000))
        except WSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


# ---------------------------------------------------------------------------------------------------------------------
# Parsing what a person types
# ---------------------------------------------------------------------------------------------------------------------


def parse_duration(text):
    """Seconds from '90', '90s', '5m', '1h30m', '1:30' (m:ss) or '1:02:03' (h:mm:ss). 'off' and 'none' mean 0."""
    t = str(text).strip().lower()
    if t in ("off", "none", "until-stopped", "forever", "0"):
        return 0
    if ":" in t:
        parts = t.split(":")
        if not all(p.isdigit() for p in parts) or len(parts) > 3:
            raise Usage("cannot read the time %r (try 90, 90s, 5m, 1h30m or 1:30)" % text)
        total = 0
        for p in parts:
            total = total * 60 + int(p)
        return total
    m = re.fullmatch(r"(?:(\d+)h)?(?:(\d+)m)?(?:(\d+)s?)?", t)
    if not t or not m or not any(m.groups()):
        raise Usage("cannot read the time %r (try 90, 90s, 5m, 1h30m or 1:30)" % text)
    h, mi, s = (int(x) if x else 0 for x in m.groups())
    return h * 3600 + mi * 60 + s


def parse_level(text):
    """A level relative to the base: '+6', '-4', '6', 'base' (0)."""
    t = str(text).strip().lower()
    if t in ("base", "same", "none"):
        return 0
    try:
        return int(t)
    except ValueError:
        raise Usage("cannot read the level %r (try +6, -4 or base)" % text)


def parse_channels(text):
    t = str(text).strip().upper()
    if t in ("A", "B"):
        return [t]
    if t in ("AB", "BA", "BOTH", "ALL"):
        return ["A", "B"]
    raise Usage("the channel must be A, B or both, not %r" % text)


def one_channel(text):
    ch = parse_channels(text)
    if len(ch) != 1:
        raise Usage("this command needs one channel, A or B")
    return ch[0]


def chsel(channels):
    return "AB" if len(channels) == 2 else channels[0]


def norm(s):
    return re.sub(r"[^a-z0-9]", "", s.lower())


def resolve_waveform(waves, text):
    """The waveform whose id or name is `text` (ignoring case, spaces and underscores), or a unique start of one."""
    want = norm(text)
    exact = [w for w in waves if want in (norm(w["id"]), norm(w["name"]))]
    if len(exact) == 1:
        return exact[0]
    starts = [w for w in waves if norm(w["id"]).startswith(want) or norm(w["name"]).startswith(want)]
    if len(starts) == 1:
        return starts[0]
    if starts:
        raise Usage("%r matches more than one waveform: %s" % (text, ", ".join(w["name"] for w in starts)))
    raise Usage("no waveform called %r. `dgctl.py waveforms` lists them." % text)


def fmt_time(seconds):
    s = max(0, int(round(seconds)))
    h, m, sec = s // 3600, s % 3600 // 60, s % 60
    return "%d:%02d:%02d" % (h, m, sec) if h else "%d:%02d" % (m, sec)


def fmt_len(seconds):
    return "until stopped" if not seconds else fmt_time(seconds)


# What the box reports about a channel's output circuit (props.channelAStatus / channelBStatus).
CIRCUIT = {0: "no output", 1: "open circuit", 2: "normal", 3: "output fault", 4: "blocked"}


def circuit_text(channel):
    """The channel's circuit status in words, or None when the box has not reported one."""
    code = channel.get("circuit")
    return None if code is None else CIRCUIT.get(code, "status %s" % code)


def limit_text(channel, ceiling):
    """What the app says about a channel's own limits: a cap below the max intensity, muted, overheated."""
    lim = channel.get("limit")
    if not lim:
        return ""
    out = ""
    if lim.get("cap") is not None and lim["cap"] < ceiling:
        out += ", app limit %d" % lim["cap"]
        if lim.get("comfort") is not None:
            out += " (comfort %d)" % lim["comfort"]
    if lim.get("muted"):
        out += ", muted"
    if lim.get("overheat"):
        out += ", overheated (held at %s%%)" % lim.get("overheatPercent")
    return out


def fmt_progress(session):
    if not session["length"]:
        return "%s so far, no length limit" % fmt_time(session["elapsed"])
    return "%s of %s" % (fmt_time(session["elapsed"]), fmt_time(session["length"]))


def canon(names, wanted):
    """The saved name that matches `wanted` ignoring case, or None."""
    return next((n for n in names if n.lower() == wanted.strip().lower()), None)


def fmt_level(v):
    return "base" if v == 0 else ("%+d" % v)


def clamp(v, lo, hi):
    return max(lo, min(hi, v))


# ---------------------------------------------------------------------------------------------------------------------
# The connection to the server, and what it tells us
# ---------------------------------------------------------------------------------------------------------------------


# Commands that are about one box's playlists, channels or overrides. `--box` names the box they are for.
BOX_CMDS = {"play", "pause", "halt", "next", "prev", "jump", "mode", "add", "remove", "move", "update", "clear", "save", "load",
            "override", "cancelOverride", "intensity", "bump"}


class Console:
    def __init__(self, base_url, timeout=3.0, box=None):
        self.timeout = timeout
        self.box_key = box
        base_url = base_url.rstrip("/")
        u = urllib.parse.urlparse(base_url if "://" in base_url else "http://" + base_url)
        self.root = urllib.parse.urlunparse(u)
        ws_url = urllib.parse.urlunparse(("wss" if u.scheme == "https" else "ws", u.netloc, "/ui/ws", "", "", ""))
        self.ws = WebSocket(ws_url, timeout=max(timeout, 5.0))
        self.state = None
        self.paw = None             # the last `pawprints` message: the saved Pawprints, the rules, the log (None if the server has none)
        self.paw_live = {}          # Pawprint address -> (when it arrived, its last reading)
        deadline = time.monotonic() + max(timeout, 5.0)
        while self.state is None and time.monotonic() < deadline:
            self.pump(0.5)
        if self.state is None:
            raise WSError("connected, but the server sent no state")
        if box not in (None, "all"):
            keys = [b["key"] for b in self.state.get("boxes") or []]
            if box not in keys:
                raise Usage("there is no box %r. %s" % (box, ("The boxes are: %s." % ", ".join(keys)) if keys else "This server does not report boxes."))

    # -- state -------------------------------------------------------------------------------------------------------
    def pump(self, wait):
        """Reads one message and folds it into the state. True if one arrived."""
        text = self.ws.recv_text(wait)
        if text is None:
            return False
        try:
            m = json.loads(text)
        except ValueError:
            return True
        if m.get("t") == "pawprints":
            self.paw = m
        elif m.get("t") == "paw":
            self.paw_live[m.get("id")] = (time.monotonic(), m.get("s"))
        elif m.get("t") == "state":
            self.state = m["state"]
            self._adopt()
        elif m.get("t") == "tick" and self.state:
            if m.get("boxes") and self.state.get("boxes"):
                for tb in m["boxes"]:
                    b = next((x for x in self.state["boxes"] if x["key"] == tb["key"]), None)
                    if b is None:
                        continue
                    for ch in ("A", "B"):
                        for k in ("index", "cursor", "order", "nextOrder", "pos", "status"):
                            if k in tb["playlists"][ch]:
                                b["playlists"][ch][k] = tb["playlists"][ch][k]
                        b["overrides"][ch] = tb["overrides"][ch]
                        if "holds" in tb:
                            b["channels"][ch]["hold"] = tb["holds"][ch]
            else:
                for ch in ("A", "B"):
                    for k in ("index", "cursor", "order", "nextOrder", "pos", "status"):
                        if k in m["playlists"][ch]:
                            self.state["playlists"][ch][k] = m["playlists"][ch][k]
                    self.state["overrides"][ch] = m["overrides"][ch]
                    if "holds" in m:
                        self.state["channels"][ch]["hold"] = m["holds"][ch]
            self.state["session"]["status"] = m["session"]["status"]
            self.state["session"]["elapsed"] = m["session"]["elapsed"]
        return True

    def _adopt(self):
        """Points the single-box fields of the state at the chosen box (the first, unless --box names another), so every
        command below, which reads `state["channels"]` and the rest, works on that box. `link` becomes that box's."""
        s = self.state
        boxes = s.get("boxes")
        if not boxes:
            return
        key = self.box_key if self.box_key not in (None, "all") else boxes[0]["key"]
        b = next((x for x in boxes if x["key"] == key), boxes[0])
        s["serverLink"] = s["link"]
        for k in ("channels", "playlists", "overrides", "device"):
            s[k] = b[k]
        s["link"] = "ready" if b["connected"] else ("attached" if s["serverLink"] == "ready" else s["serverLink"])

    def wait_for(self, predicate, timeout=None):
        """Reads until `predicate(state)` is true. False if it never became true in time."""
        end = time.monotonic() + (self.timeout if timeout is None else timeout)
        while True:
            if predicate(self.state):
                return True
            left = end - time.monotonic()
            if left <= 0:
                return False
            self.pump(min(left, 0.25))

    def wait_paw(self, predicate, timeout=None):
        """Like wait_for, for the Pawprint list (`predicate` is given it; it is None until the server has sent one)."""
        end = time.monotonic() + (self.timeout if timeout is None else timeout)
        while True:
            if self.paw is not None and predicate(self.paw):
                return True
            left = end - time.monotonic()
            if left <= 0:
                return False
            self.pump(min(left, 0.25))

    def settle(self, seconds=0.35):
        """Takes in whatever the server sends in the next moment (so the state is up to date after a command)."""
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            self.pump(max(0.01, end - time.monotonic()))

    def send(self, cmd, arg=None):
        arg = dict(arg or {})
        if self.box_key and cmd in BOX_CMDS and "box" not in arg:
            arg["box"] = self.box_key
        self.ws.send_text(json.dumps({"cmd": cmd, "arg": arg}))

    def close(self):
        self.ws.close()

    # -- facts about the state ---------------------------------------------------------------------------------------
    @property
    def ready(self):
        return self.state["link"] == "ready"

    @property
    def max_level(self):
        return self.state["limits"]["ceiling"]

    def cap(self, ch):
        """The most channel `ch` can be at: the max intensity, or the app's own limit if that is lower."""
        return self.state["channels"][ch].get("cap", self.max_level)

    def base(self, ch):
        return self.state["channels"][ch]["base"]

    def playlist(self, ch):
        return self.state["playlists"][ch]

    def require_box(self, what):
        if not self.ready:
            link = {"waiting": "no app is connected", "attached": "the app is connected but the box is not"}.get(self.state["link"], self.state["link"])
            raise Refused("%s needs the box, and %s. Nothing was sent." % (what, link))

    def waveforms(self):
        try:
            with urllib.request.urlopen(self.root + "/data/waveforms.json", timeout=5) as r:
                return json.load(r)
        except (urllib.error.URLError, OSError, ValueError) as e:
            raise Refused("could not read the waveform list from the server (%s)" % e)


# ---------------------------------------------------------------------------------------------------------------------
# Showing the state
# ---------------------------------------------------------------------------------------------------------------------


def effective(con, ch, item):
    return clamp(con.base(ch) + item["level"], 0, con.max_level)


def describe_playlist(con, ch):
    p = con.playlist(ch)
    if not p["items"]:
        return ["    (empty)"]
    rows = []
    for i, it in enumerate(p["items"]):
        playing = p["status"] != "stopped" and i == p["index"]
        mark = {"playing": ">", "paused": "|"}.get(p["status"], " ") if playing else " "
        rows.append("   %s %2d  %-14s %6s  level %-5s (output %d)" % (mark, i + 1, wave_name(it["wf"]), fmt_time(it["dur"]), fmt_level(it["level"]), effective(con, ch, it)))
    return rows


_WAVE_NAMES = {}


def wave_name(wf):
    return _WAVE_NAMES.get(wf, wf.replace("_", " ").title())


def hold_text(hold):
    """What a button is doing to a channel, from the server's numbers. The server does all the timing."""
    name, left = HOLD_NAME.get(hold["kind"], hold["kind"]), fmt_time(hold["left"])
    after = HOLD_THEN.get(hold["then"])
    if hold["kind"] == "backoff":
        return "%s: off, %s left, then %s" % (name, left, after)
    if hold["phase"] == "ramp":
        return "%s: going back, at %d, %s left%s" % (name, hold["output"], left, (", then " + after) if after else " (up to %d)" % hold["to"])
    then = ", then 30 s back" if hold["then"] == "climb" else " until the item ends, then %s" % after
    return "%s: at %d, %s left%s" % (name, hold["output"], left, then)


def settings_text(h):
    return "Defer %d %s the current level for %s; Cooldown %d s at base" % (h["amount"], h["dir"], fmt_time(h["dur"]), h["cool"])


def status_lines(con):
    s = con.state
    lines = []
    link = {"waiting": "waiting for the app", "attached": "app connected, no box yet", "ready": "ready"}[s["link"]]
    dev = s["device"]
    box = "%s, %s" % (dev["name"], link) if s["link"] == "ready" else link
    if s["link"] == "ready":
        box += ", battery %s%%" % dev["battery"] if dev.get("battery") is not None else ", battery not reported"
    boxes = s.get("boxes") or []
    if len(boxes) > 1:
        shown = next((b for b in boxes if b["device"] is dev), boxes[0])
        lines.append("Boxes     " + "; ".join("%s \"%s\" (%s, %s)" % (b["key"], b["name"], b["label"], "connected" if b["connected"] else "not connected") for b in boxes))
        lines.append("Showing   %s \"%s\". The commands act on it; choose another with --box." % (shown["key"], shown["name"]))
    lines.append("Box       %s" % box)
    ping = (s.get("app") or {}).get("ping") or {}
    if ping.get("silent") is not None:
        lines.append("App       not responding for %d s" % ping["silent"])
    elif ping.get("ms") is not None:
        lines.append("App       answers in %d ms (average %d, slowest %d)" % (ping["ms"], ping["avg"], ping["max"]))
    lines.append("Max       %d (the highest level the server will ask for; the box allows %d)" % (s["limits"]["ceiling"], s["limits"]["hardware"]))
    for ch in ("A", "B"):
        c, p, o = s["channels"][ch], s["playlists"][ch], s["overrides"][ch]
        out = "base %d, output %d" % (c["base"], c["level"])
        if s["link"] == "ready" and circuit_text(c):
            out += ", circuit " + circuit_text(c)
        if s["link"] == "ready":
            out += limit_text(c, s["limits"]["ceiling"])
        items = p["items"]
        now = ""
        if items and p["status"] != "stopped":
            it = items[p["index"]]
            now = "%s %s (item %d of %d) %s of %s" % (p["status"], wave_name(it["wf"]), p["cursor"] + 1, len(items), fmt_time(p["pos"]), fmt_time(it["dur"]))
            if p["held"]:
                now += ", held by an override"
        elif items:
            now = "stopped"
        else:
            now = "empty"
        lines.append("Channel %s  %s   %s" % (ch, out, now))
        if c.get("hold"):
            lines.append("           " + hold_text(c["hold"]))
        elif c.get("atBase") and items and p["status"] != "stopped":
            lines.append("           held at base, %d, until this item ends (after a Backoff)" % c["base"])
        if items:
            tag = (" \"%s\"%s" % (p["name"], " (edited)" if p["dirty"] else "")) if p["name"] else " (not saved)"
            lines.append("           playlist%s, plays %s: %d item%s" % (tag, {"once": "once", "loop": "in a loop", "shuffle": "shuffled"}[p["mode"]], len(items), "" if len(items) == 1 else "s"))
        if o:
            if o["phase"] == "active":
                lines.append("           override %+d running, %s of %s" % (o["delta"], fmt_time(o["elapsed"]), fmt_time(o["dur"])))
            else:
                lines.append("           override %+d waiting, next in %s" % (o["delta"], fmt_time(o["nextIn"])))
    se = s["session"]
    name = (" \"%s\"%s" % (se["name"], " (edited)" if se["dirty"] else "")) if se["name"] else ""
    lines.append("Session   %s%s, %s" % (se["status"], name, fmt_progress(se)))
    pw = getattr(con, "paw", None)
    if pw and (pw.get("pawprints") or pw.get("rules")):
        up = [d for d in pw["pawprints"] if d["status"] == "connected"]
        lines.append("Pawprints %d of %d connected%s; rules %s (%d, the Pawprints may add at most +%d)" % (
            len(up), len(pw["pawprints"]), (": " + ", ".join(d["name"] for d in up)) if up else "", "ON" if pw["armed"] else "off", len(pw["rules"]), pw["cap"]))
    return lines


def print_status(con, full=False):
    for line in status_lines(con):
        print(line)
    if full:
        for ch in ("A", "B"):
            if con.playlist(ch)["items"]:
                print("\nChannel %s playlist:" % ch)
                print("\n".join(describe_playlist(con, ch)))


# ---------------------------------------------------------------------------------------------------------------------
# Commands. Each sends what it should, waits for the server's state to show the change, and says what happened.
# ---------------------------------------------------------------------------------------------------------------------


class Result:
    def __init__(self):
        self.ok = True

    def done(self, con, cmd, arg, expect, success, failure=None, settle=0.0):
        """Sends a command and waits for the state to satisfy `expect`. `settle` first takes in what the server sends in
        that many seconds, for a command whose effect may already look true in the state before it (loading a session
        with the name of the one already loaded)."""
        con.send(cmd, arg)
        if settle:
            con.settle(settle)
        if con.wait_for(expect):
            print(success)
        else:
            self.ok = False
            print(failure or "Sent, but the server's state did not change as expected. The server may have ignored it.")
        return self.ok


def guard_raise(args, what, amount):
    if amount > BIG_RAISE and not args.yes:
        raise Refused("%s would raise the level by %d at once, which is more than %d. Check the number, then add --yes if you mean it." % (what, amount, BIG_RAISE))


def cmd_status(con, args):
    if args.json:
        print(json.dumps(con.state, indent=2))
    else:
        print_status(con, full=args.full)
    return EXIT_OK


def cmd_watch(con, args):
    tty = sys.stdout.isatty()
    last, last_print = None, 0.0
    try:
        while True:
            con.pump(0.5)
            s = con.state
            parts = []
            boxes = s.get("boxes") or [None]
            for bx in boxes:
                src = bx or s
                for ch in ("A", "B"):
                    p, c, o = src["playlists"][ch], src["channels"][ch], src["overrides"][ch]
                    it = p["items"][p["index"]] if p["items"] and p["status"] != "stopped" else None
                    what = "%s %s %s/%s" % (p["status"], wave_name(it["wf"]), fmt_time(p["pos"]), fmt_time(it["dur"])) if it else ("empty" if not p["items"] else "stopped")
                    up = (bx["connected"] if bx else s["link"] == "ready")
                    label = ("%s " % bx["name"] if bx and len(boxes) > 1 else "") + ch
                    h = c.get("hold")
                    held = " [%s %s]" % (HOLD_NAME.get(h["kind"], h["kind"]), fmt_time(h["left"])) if h else (" [at base]" if c.get("atBase") and it else "")
                    parts.append("%s: out %d%s %s%s%s" % (label, c["level"], " (%s)" % circuit_text(c) if circuit_text(c) and up else "", what if up else "not connected", " [override %+d]" % o["delta"] if o and o["phase"] == "active" else "", held))
            se = s["session"]
            line = "%s | session %s %s | %s" % (" | ".join(parts), se["status"], fmt_progress(se).replace(" of ", "/").replace(", no length limit", ""), s["link"])
            now = time.monotonic()
            if tty:
                sys.stdout.write("\r\033[K" + line)
                sys.stdout.flush()
            elif line != last and now - last_print >= 1.0:
                print(time.strftime("%H:%M:%S ") + line, flush=True)
                last, last_print = line, now
    except KeyboardInterrupt:
        if tty:
            print()
        return EXIT_OK


def _box_stopped(b):
    return b["channels"]["A"]["base"] == 0 and b["channels"]["B"]["base"] == 0 and not b["overrides"]["A"] and not b["overrides"]["B"] and all(b["playlists"][c]["status"] == "stopped" for c in "AB")


def note_backoff(con):
    """Stop ends every button but a Backoff, which keeps counting: say so, since the level will not take a raise yet."""
    for where, hold in held_channels(con, "all" if con.box_key in (None, "all") else con.box_key):
        if hold["kind"] == "backoff":
            print("Backoff keeps counting on %s: %s left, and nothing can raise it until then." % (where, fmt_time(hold["left"])))


def cmd_stop(con, args):
    r = Result()
    if con.box_key not in (None, "all"):
        box = next(b for b in con.state["boxes"] if b["key"] == con.box_key)
        ok = r.done(con, "stopBox", {"box": con.box_key}, lambda s: _box_stopped(next(b for b in s["boxes"] if b["key"] == con.box_key)),
                    "Stopped %s. Its channels are at 0, its playlists are stopped and its overrides are cancelled. The other boxes carry on." % box["name"])
        note_backoff(con)
        return EXIT_OK if ok else EXIT_FAILED
    ok = r.done(con, "stopAll", {}, lambda s: s["session"]["status"] == "stopped" and all(_box_stopped(b) for b in (s.get("boxes") or [s])),
                "Stopped. Every channel is at 0, the session and playlists are stopped, and overrides are cancelled.")
    note_backoff(con)
    return EXIT_OK if ok else EXIT_FAILED


def detected_devices(con):
    """Every device the apps report as connected over Bluetooth. A server that does not list them gets them from its boxes."""
    s = con.state
    if s.get("devices") is not None:
        return s["devices"]
    boxes = s.get("boxes") or []
    if boxes:
        return [{"app": b.get("app"), "slotId": (b.get("ids") or [""])[-1], "name": b["name"], "type": b["type"], "label": b["label"], "box": b["key"],
                 "battery": (b.get("device") or {}).get("battery")} for b in boxes if b["connected"]]
    if s["link"] == "ready":     # a server that knows of one box
        d = s["device"]
        return [{"app": (s.get("app") or {}).get("clientId"), "slotId": d.get("slotId", ""), "name": d["name"], "type": "COYOTE_030", "label": d["name"], "box": "box-1", "battery": d.get("battery")}]
    return []


def cmd_detect(con, args):
    devs = detected_devices(con)
    if args.json:
        print(json.dumps(devs, indent=2))
        return EXIT_OK if devs else EXIT_FAILED
    if not devs:
        link = con.state.get("serverLink") or con.state["link"]
        why = {"waiting": "no app is connected", "attached": "the app is connected, but no device is connected to it over Bluetooth"}.get(link, "none is reported")
        print("No devices connected (%s)." % why)
        return EXIT_FAILED
    names = {b["key"]: b["name"] for b in con.state.get("boxes") or []}
    apps = len({d.get("app") for d in devs})
    print("%d device%s connected through %d app%s:" % (len(devs), "" if len(devs) == 1 else "s", apps, "" if apps == 1 else "s"))
    for d in devs:
        kind = d.get("label") or ("%s, not driven by this program" % d["type"])
        bat = "battery %s%%" % d["battery"] if d.get("battery") is not None else "battery not reported"
        who = "%s %s" % (d["box"], names.get(d["box"], "")) if d.get("box") else "-"
        print("  %-18s %-34s ID %-10s app %-10s %s" % (who.strip(), (kind if d["name"] == kind else "%s (%s)" % (d["name"], kind)), d["slotId"], d.get("app") or "?", bat))
    return EXIT_OK


def cmd_boxes(con, args):
    boxes = con.state.get("boxes") or []
    if args.json:
        print(json.dumps(boxes, indent=2))
        return EXIT_OK
    if not boxes:
        print("This server does not report boxes.")
        return EXIT_OK
    for b in boxes:
        bits = ["%s %s" % (c, "base %d, output %d" % (b["channels"][c]["base"], b["channels"][c]["level"])) for c in "AB"]
        print("%-6s  %-14s %-11s %-14s %s   %s" % (b["key"], b["name"], b["label"], "connected" if b["connected"] else "not connected", ("ID " + b["ids"][-1]) if b.get("ids") else "no ID yet", "  ".join(bits)))
    return EXIT_OK


def cmd_forget(con, args):
    boxes = con.state.get("boxes") or []
    keys = [b["key"] for b in boxes]
    if args.key not in keys:
        raise Usage("there is no box %r. %s" % (args.key, ("The boxes are: %s." % ", ".join(keys)) if keys else "This server does not report boxes."))
    box = next(b for b in boxes if b["key"] == args.key)
    if box["connected"]:
        raise Refused("%s is connected, so it cannot be removed: it would only come back. Disconnect it in the DG-LAB app first. Nothing was sent." % box["name"])
    r = Result()
    ok = r.done(con, "forgetBox", {"box": args.key}, lambda s: args.key not in [b["key"] for b in s.get("boxes") or []], "Forgot %s. Its name, ID and playlists are removed; a saved session that uses it can no longer be loaded." % box["name"])
    return EXIT_OK if ok else EXIT_FAILED


def cmd_rename(con, args):
    keys = [b["key"] for b in con.state.get("boxes") or []]
    if args.key not in keys:
        raise Usage("there is no box %r. %s" % (args.key, ("The boxes are: %s." % ", ".join(keys)) if keys else "This server does not report boxes."))
    name = " ".join(args.name).strip()[:24]
    if not name:
        raise Usage("give the box a name")
    r = Result()
    ok = r.done(con, "renameBox", {"box": args.key, "name": name}, lambda s: next(b for b in s["boxes"] if b["key"] == args.key)["name"] == name, "%s is now called %s." % (args.key, name))
    return EXIT_OK if ok else EXIT_FAILED


def box_list(con, key):
    """(key, name, channels) for the boxes a command is for: "all", one by key, or (None) the first."""
    boxes = con.state.get("boxes")
    if not boxes:
        return [(None, None, con.state["channels"])]
    if key != "all":
        boxes = [next((b for b in boxes if b["key"] == key), boxes[0])]
    return [(b["key"], b["name"], b["channels"]) for b in boxes]


def channel_label(con, name, ch):
    return ("%s channel %s" % (name, ch)) if len(con.state.get("boxes") or []) > 1 else "channel %s" % ch


def held_channels(con, key, chans="AB"):
    """(what, hold) for every channel a button is holding, among the boxes a command is for."""
    return [(channel_label(con, name, ch), channels[ch]["hold"])
            for _, name, channels in box_list(con, key) for ch in chans if channels[ch].get("hold")]


def refuse_if_held(con, chans, what):
    """The server will not raise a held channel, nor put an override on one. Say so instead of sending."""
    held = held_channels(con, con.box_key, chans)
    if held:
        where, hold = held[0]
        raise Refused("%s is not possible: %s is held by %s (%s left), so nothing can raise it yet. Nothing was sent."
                      % (what, where, HOLD_NAME.get(hold["kind"], hold["kind"]), fmt_time(hold["left"])))


def verify_levels(con, r, args, checks):
    """The safety net behind `level`: a level is a relative step on the box (there is no "set to N"), so a server that
    sends a step twice (it did, when the box's report was late) leaves the channel above what was asked for, and it can
    look right for a moment first. So after the change, watch for a few seconds, and if a channel has gone above its
    target, lower it back to the target and say so. Only ever lowers, and only to the level that was asked for."""
    if args.no_verify or not checks:
        return
    con.settle(args.verify)
    for ch, target in checks:
        now = con.base(ch)
        if now == target:
            continue
        if held_channels(con, con.box_key, ch):
            continue                          # a Backoff, Defer or Cooldown is moving it on purpose
        label = "Channel %s" % ch
        if now > target:
            r.ok = False
            print("WARNING: %s settled at %d, above the %d you asked for (the server stepped it up twice?). Lowering it back to %d."
                  % (label, now, target, target), file=sys.stderr)
            con.send("intensity", {"ch": ch, "target": target})
            if con.wait_for(lambda s, ch=ch, t=target: con.base(ch) <= t):
                print("%s is back at %d." % (label, con.base(ch)))
            else:
                print("%s is still at %d: lower it with the Stop button or `dgctl.py level %s %d`." % (label, con.base(ch), ch, target), file=sys.stderr)
        else:
            print("Note: %s is at %d now, below the %d it was set to (turned down on the box, or the box is holding it there)." % (label, now, target))


def cmd_level(con, args):
    con.require_box("Setting a level")
    r = Result()
    relative = args.value.strip()[:1] in "+-" and len(args.value.strip()) > 1
    amount = parse_level(args.value)
    checks = []
    for ch in parse_channels(args.channel):
        before = con.base(ch)
        if relative:
            target = clamp(before + amount, 0, con.cap(ch))
            if amount > 0:
                refuse_if_held(con, ch, "Raising a level")
            guard_raise(args, "Channel %s %+d" % (ch, amount), target - before)
            ok = r.done(con, "bump", {"ch": ch, "delta": amount}, lambda s, ch=ch, t=target: s["channels"][ch]["base"] == t, "Channel %s base level %d, was %d." % (ch, target, before))
        else:
            if amount < 0:
                raise Usage("a level cannot be negative (use +5 or -5 to change it by an amount)")
            target = min(amount, con.cap(ch))
            if target > before:
                refuse_if_held(con, ch, "Raising a level")
            guard_raise(args, "Channel %s to %d" % (ch, amount), target - before)
            note = " (channel %s is limited to %d, so that is as far as it goes)" % (ch, con.cap(ch)) if amount > con.cap(ch) else ""
            ok = r.done(con, "intensity", {"ch": ch, "target": amount}, lambda s, ch=ch, t=target: s["channels"][ch]["base"] == t, "Channel %s base level %d, was %d.%s" % (ch, target, before, note))
        if ok:
            checks.append((ch, target))
    verify_levels(con, r, args, checks)
    return EXIT_OK if r.ok else EXIT_FAILED


def transport(name, command, expect, verb):
    def run(con, args):
        if command in ("play",):
            con.require_box("Playing")
        r = Result()
        chans = parse_channels(args.channel)
        arg = {"ch": chsel(chans)}
        r.done(con, command, arg, lambda s: all(expect(s["playlists"][c]) for c in chans if s["playlists"][c]["items"] or command == "halt"), "%s %s." % (verb, "both channels" if len(chans) == 2 else "channel " + chans[0]))
        return EXIT_OK if r.ok else EXIT_FAILED
    return run


cmd_play = transport("play", "play", lambda p: p["status"] == "playing", "Playing")
cmd_pause = transport("pause", "pause", lambda p: p["status"] in ("paused", "stopped"), "Paused")
cmd_halt = transport("halt", "halt", lambda p: p["status"] == "stopped" and p["pos"] == 0, "Stopped and rewound")


def cmd_skip(direction):
    def run(con, args):
        r = Result()
        for ch in parse_channels(args.channel):
            p = con.playlist(ch)
            if not p["items"]:
                print("Channel %s is empty." % ch)
                continue
            before = (p["cursor"], p["pos"], p["status"])
            r.done(con, direction, {"ch": ch}, lambda s, ch=ch, b=before: (s["playlists"][ch]["cursor"], s["playlists"][ch]["pos"], s["playlists"][ch]["status"]) != b, "Channel %s: %s item." % (ch, "next" if direction == "next" else "previous"))
        return EXIT_OK if r.ok else EXIT_FAILED
    return run


def cmd_jump(con, args):
    con.require_box("Jumping to an item")
    ch = one_channel(args.channel)
    n = len(con.playlist(ch)["items"])
    if not 1 <= args.position <= n:
        raise Usage("channel %s has %d items; the position must be 1 to %d" % (ch, n, n))
    r = Result()
    r.done(con, "jump", {"ch": ch, "index": args.position - 1}, lambda s: s["playlists"][ch]["index"] == args.position - 1 and s["playlists"][ch]["status"] == "playing", "Channel %s playing item %d." % (ch, args.position))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_mode(con, args):
    chans = parse_channels(args.channel)
    r = Result()
    r.done(con, "mode", {"ch": chsel(chans), "mode": args.mode}, lambda s: all(s["playlists"][c]["mode"] == args.mode for c in chans), "%s now %s." % ("Both channels" if len(chans) == 2 else "Channel " + chans[0], {"once": "play once", "loop": "loop", "shuffle": "shuffle"}[args.mode]))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_playlist(con, args):
    for ch in parse_channels(args.channel):
        p = con.playlist(ch)
        tag = ("\"%s\"%s" % (p["name"], " (edited)" if p["dirty"] else "")) if p["name"] else "not saved"
        print("Channel %s playlist, %s, plays %s, base level %d" % (ch, tag, p["mode"], con.base(ch)))
        print("\n".join(describe_playlist(con, ch)))
    return EXIT_OK


def check_item_dur(dur):
    if not MIN_ITEM <= dur <= MAX_ITEM:
        raise Usage("an item lasts %d seconds to %d minutes" % (MIN_ITEM, MAX_ITEM // 60))


def cmd_add(con, args):
    waves = con.waveforms()
    for w in waves:
        _WAVE_NAMES[w["id"]] = w["name"]
    w = resolve_waveform(waves, args.waveform)
    dur = parse_duration(args.duration)
    check_item_dur(dur)
    chans = parse_channels(args.channel)
    level = parse_level(args.level)
    r = Result()
    before = {c: len(con.playlist(c)["items"]) for c in chans}
    r.done(con, "add", {"ch": chsel(chans), "wf": w["id"], "dur": dur, "level": level}, lambda s: all(len(s["playlists"][c]["items"]) == before[c] + 1 for c in chans),
           "Added %s for %s at level %s to %s." % (w["name"], fmt_time(dur), fmt_level(level), "both channels" if len(chans) == 2 else "channel " + chans[0]))
    return EXIT_OK if r.ok else EXIT_FAILED


def item_at(con, ch, position):
    items = con.playlist(ch)["items"]
    if not 1 <= position <= len(items):
        raise Usage("channel %s has %d items; the position must be 1 to %d" % (ch, len(items), len(items)) if items else "channel %s is empty" % ch)
    return items[position - 1]


def cmd_remove(con, args):
    ch = one_channel(args.channel)
    it = item_at(con, ch, args.position)
    n = len(con.playlist(ch)["items"])
    r = Result()
    r.done(con, "remove", {"ch": ch, "id": it["id"]}, lambda s: len(s["playlists"][ch]["items"]) == n - 1, "Removed item %d from channel %s." % (args.position, ch))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_move(con, args):
    ch = one_channel(args.channel)
    it = item_at(con, ch, args.position)
    n = len(con.playlist(ch)["items"])
    if not 1 <= args.to <= n:
        raise Usage("the new position must be 1 to %d" % n)
    r = Result()
    r.done(con, "move", {"ch": ch, "id": it["id"], "to": args.to - 1}, lambda s: s["playlists"][ch]["items"][args.to - 1]["id"] == it["id"], "Moved item %d to position %d on channel %s." % (args.position, args.to, ch))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_set(con, args):
    ch = one_channel(args.channel)
    it = item_at(con, ch, args.position)
    arg, bits = {"ch": ch, "id": it["id"]}, []
    if args.dur is not None:
        arg["dur"] = parse_duration(args.dur)
        check_item_dur(arg["dur"])
        bits.append("duration %s" % fmt_time(arg["dur"]))
    if args.level is not None:
        arg["level"] = parse_level(args.level)
        if arg["level"] > it["level"]:
            guard_raise(args, "Item %d on channel %s" % (args.position, ch), arg["level"] - it["level"])
        bits.append("level %s" % fmt_level(arg["level"]))
    if len(arg) == 2:
        raise Usage("nothing to change: give --dur and/or --level")
    r = Result()

    def ok(s):
        cur = s["playlists"][ch]["items"]
        i = next((k for k, x in enumerate(cur) if x["id"] == it["id"]), None)
        return i is not None and all(cur[i][k] == v for k, v in (("dur", arg.get("dur")), ("level", arg.get("level"))) if v is not None)
    r.done(con, "update", arg, ok, "Item %d on channel %s: %s." % (args.position, ch, ", ".join(bits)))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_clear(con, args):
    chans = parse_channels(args.channel)
    r = Result()
    r.done(con, "clear", {"ch": chsel(chans)}, lambda s: all(not s["playlists"][c]["items"] for c in chans), "Cleared %s." % ("both playlists" if len(chans) == 2 else "channel %s playlist" % chans[0]))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_waveforms(con, args):
    for w in con.waveforms():
        print("%-12s %-14s repeats every %.1f s" % (w["id"], w["name"], len(w["frames"]) / 10))
    return EXIT_OK


# ---- saved playlists, sessions and presets ----

def join_names(names):
    return names[0] if len(names) < 2 else ", ".join(names[:-1]) + " and " + names[-1]


def session_needs(con, saved):
    """Why a saved session cannot be loaded now, or "". It uses the boxes that have something to play in it. One the program
    no longer has (it was forgotten) always stops it; with more than one box used, every one must also be connected."""
    boxes = {b["key"]: b for b in con.state.get("boxes") or []}
    first = saved.get("box") or (next(iter(boxes)) if boxes else "box-1")
    entries = [(first, saved)] + [(x["key"], x) for x in saved.get("boxes") or []]
    def name(key, entry):
        return boxes[key]["name"] if key in boxes else entry.get("name", key)
    used = [(k, name(k, e)) for k, e in entries if e["A"]["items"] or e["B"]["items"]]
    if boxes:
        gone = [n for k, n in used if k not in boxes]
        off = [n for k, n in used if k in boxes and not boxes[k]["connected"]] if len(used) >= 2 else []
    else:                                            # a server that knows of one box
        gone, off = [], []
    if gone:
        return "\"%s\" uses %s, which this program no longer has. It was not loaded." % (saved["name"], join_names(gone))
    if off:
        return "\"%s\" uses %d boxes (%s), and %s %s not connected, so it was not loaded. Connect %s in the DG-LAB app and load it again." % (
            saved["name"], len(used), join_names([n for _, n in used]), join_names(off), "is" if len(off) == 1 else "are", "it" if len(off) == 1 else "them")
    return ""


def describe_session(x):
    """What a saved session holds: each channel's items and base level, box by box."""
    def chans(b):
        return ", ".join("%s %d item%s%s" % (c, len(b[c]["items"]), "" if len(b[c]["items"]) == 1 else "s", (" at level %d" % b[c]["base"]) if b[c].get("base") is not None else "") for c in "AB")
    return "; ".join([chans(x)] + ["%s: %s" % (b["name"], chans(b)) for b in x.get("boxes") or []])


def session_holds_levels(saved):
    """Whether a saved session has any base level. One saved before levels were kept has none."""
    entries = [saved] + list(saved.get("boxes") or [])
    return any(e[c].get("base") is not None for e in entries for c in "AB")


def session_levels(con, saved):
    """(what, from, to) for every channel a saved session sets a level on, for the boxes that are connected now."""
    boxes = con.state.get("boxes")
    out = []
    if not boxes:                                   # a server that knows of one box
        if con.ready:
            for ch in "AB":
                if saved[ch].get("base") is not None:
                    out.append(("channel %s" % ch, con.base(ch), min(saved[ch]["base"], con.cap(ch))))
        return out
    entries = [(boxes[0]["key"], saved)] + [(x["key"], x) for x in saved.get("boxes") or []]
    for key, sb in entries:
        b = next((x for x in boxes if x["key"] == key), None)
        if b is None or not b["connected"]:
            continue
        for ch in "AB":
            if sb[ch].get("base") is not None:
                what = ("%s channel %s" % (b["name"], ch)) if len(boxes) > 1 else "channel %s" % ch
                out.append((what, b["channels"][ch]["base"], min(sb[ch]["base"], b["channels"][ch]["cap"])))
    return out


def cmd_saved(con, args):
    sv = con.state["saved"]
    print("Playlists:")
    for p in sv["playlists"] or []:
        print("  %-24s %d items, plays %s" % (p["name"], len(p["items"]), p["mode"]))
    if not sv["playlists"]:
        print("  (none)")
    print("Sessions:")
    for x in sv["sessions"] or []:
        need = session_needs(con, x)
        print("  %-24s %s, %s%s%s" % (x["name"], fmt_len(x["length"]), describe_session(x), "" if session_holds_levels(x) else "   [no levels saved: save it again to keep them]", "   [cannot be loaded now: %s]" % need.split(" It was not loaded.")[0].split(", so it was not loaded.")[0].replace("\"%s\" " % x["name"], "") if need else ""))
    if not sv["sessions"]:
        print("  (none)")
    print("Override presets:")
    for o in sv["overrides"] or []:
        print("  %-24s %s %+d for %s%s" % (o["name"], o["ch"], o["delta"], fmt_time(o["dur"]), (", every %s%s" % (fmt_time(o["every"]), ", %d runs" % o["times"] if o["times"] else ", until cancelled")) if o["every"] else ""))
    if not sv["overrides"]:
        print("  (none)")
    return EXIT_OK


def cmd_save(con, args):
    ch = one_channel(args.channel)
    if not con.playlist(ch)["items"]:
        raise Refused("channel %s is empty, so there is nothing to save" % ch)
    r = Result()
    r.done(con, "save", {"ch": ch, "name": args.name}, lambda s: s["playlists"][ch]["name"] is not None and s["playlists"][ch]["name"].lower() == args.name.strip().lower() and not s["playlists"][ch]["dirty"], "Saved channel %s as \"%s\"." % (ch, args.name))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_load(con, args):
    ch = one_channel(args.channel)
    names = [p["name"] for p in con.state["saved"]["playlists"]]
    name = canon(names, args.name)
    if name is None:
        raise Refused("no saved playlist called \"%s\". Saved: %s" % (args.name, ", ".join(names) or "(none)"))
    r = Result()
    r.done(con, "load", {"ch": ch, "name": name}, lambda s: s["playlists"][ch]["name"] == name and s["playlists"][ch]["status"] == "stopped",
           "Loaded \"%s\" on channel %s. It is stopped: use `play` to start it." % (name, ch))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_delete(con, args):
    kind = {"playlist": "playlists", "session": "sessions", "preset": "overrides"}[args.kind]
    have = [x["name"] for x in con.state["saved"][kind]]
    name = canon(have, args.name)
    if name is None:
        raise Refused("no saved %s called \"%s\". Saved: %s" % (args.kind, args.name, ", ".join(have) or "(none)"))
    r = Result()
    r.done(con, "deleteSaved", {"kind": kind, "name": name}, lambda s: name not in [x["name"] for x in s["saved"][kind]], "Deleted the saved %s \"%s\"." % (args.kind, name))
    return EXIT_OK if r.ok else EXIT_FAILED


# ---- sessions ----

def cmd_session(con, args):
    a = args.action
    r = Result()
    if a == "status":
        se = con.state["session"]
        name = (" \"%s\"%s" % (se["name"], " (edited)" if se["dirty"] else "")) if se["name"] else ""
        print("Session%s: %s, %s" % (name, se["status"], fmt_progress(se)))
        return EXIT_OK
    if a == "start":
        con.require_box("Starting a session")
        r.done(con, "sessionStart", {}, lambda s: s["session"]["status"] == "running", "Session running.")
    elif a == "pause":
        r.done(con, "sessionPause", {}, lambda s: s["session"]["status"] == "paused", "Session paused.")
    elif a == "stop":
        r.done(con, "sessionStop", {}, lambda s: s["session"]["status"] == "stopped", "Session stopped and rewound.")
    elif a == "clear":
        r.done(con, "clearSession", {}, lambda s: s["session"]["name"] is None and s["session"]["status"] == "stopped"
               and all(not b["playlists"][c]["items"] for b in (s.get("boxes") or [s]) for c in "AB"),
               "Cleared. Every playlist is empty, playback and overrides are stopped, and no session is loaded. Levels and the length are as they were; saved files are untouched.")
    elif a == "length":
        if args.value is None:
            raise Usage("give a length, for example `session length 30m` or `session length off`")
        secs = parse_duration(args.value)
        r.done(con, "sessionLength", {"length": secs}, lambda s: s["session"]["length"] == min(secs, MAX_SESSION), "Session length %s." % fmt_len(secs))
    elif a in ("save", "load"):
        if not args.value:
            raise Usage("give a name, for example `session %s \"Evening routine\"`" % a)
        if a == "save":
            if all(not b["playlists"][c]["items"] for b in (con.state.get("boxes") or [con.state]) for c in "AB"):
                raise Refused("every playlist is empty, so there is nothing to save")
            r.done(con, "saveSession", {"name": args.value}, lambda s: s["session"]["name"] is not None and s["session"]["name"].lower() == args.value.lower() and not s["session"]["dirty"],
                   "Saved the session as \"%s\": the base level, playlist and play order of every channel, and the length." % args.value)
        else:
            names = [x["name"] for x in con.state["saved"]["sessions"]]
            name = canon(names, args.value)
            if name is None:
                raise Refused("no saved session called \"%s\". Saved: %s" % (args.value, ", ".join(names) or "(none)"))
            saved = next(x for x in con.state["saved"]["sessions"] if x["name"] == name)
            need = session_needs(con, saved)
            if need:
                raise Refused(need + " Nothing was sent.")
            for what, before, after in session_levels(con, saved):
                guard_raise(args, "Loading \"%s\" would set %s to %d, and it" % (name, what, after), after - before)
            holds = session_holds_levels(saved)
            r.done(con, "loadSession", {"name": name}, lambda s: s["session"]["name"] == name and s["session"]["status"] == "stopped",
                   ("Loaded the session \"%s\": the base levels, playlists and length are set. It is stopped: use `session start` to run it." % name) if holds else
                   ("Loaded the session \"%s\": the playlists and length are set. It holds no levels (it was saved before levels were kept), so the levels are as they were: set them, then `session save \"%s\"` to keep them. It is stopped: use `session start` to run it." % (name, name)), settle=0.35)
    return EXIT_OK if r.ok else EXIT_FAILED


# ---- overrides ----

def override_args(con, args):
    waves = con.waveforms()
    w = resolve_waveform(waves, args.wave)
    chans = parse_channels(args.channel)
    delta = parse_level(args.change)
    dur = parse_duration(args.duration)
    if not 1 <= dur <= MAX_OVERRIDE:
        raise Usage("an override lasts 1 to %d seconds" % MAX_OVERRIDE)
    every = parse_duration(args.every) if args.every else 0
    if every and not dur < every <= 3600:
        raise Usage("--every must be longer than the override itself (%s) and at most an hour" % fmt_time(dur))
    if args.times and not every:
        raise Usage("--times only makes sense with --every")
    return w, chans, delta, dur, every, args.times or 0


def cmd_override(con, args):
    con.require_box("An override")
    w, chans, delta, dur, every, times = override_args(con, args)
    refuse_if_held(con, chans, "An override")
    if delta > 0:
        guard_raise(args, "An override of %+d" % delta, delta)
    r = Result()
    arg = {"ch": chsel(chans), "delta": delta, "dur": dur, "wf": w["id"], "every": every, "times": times}
    what = "%+d for %s on %s with %s" % (delta, fmt_time(dur), "both channels" if len(chans) == 2 else "channel " + chans[0], w["name"])
    if every:
        what += ", again every %s%s" % (fmt_time(every), (", %d runs" % times) if times else " until cancelled")
    r.done(con, "override", arg, lambda s: all(s["overrides"][c] is not None for c in chans), "Override %s." % what)
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_override_cancel(con, args):
    chans = parse_channels(args.channel)
    r = Result()
    r.done(con, "cancelOverride", {"ch": chsel(chans)}, lambda s: all(s["overrides"][c] is None for c in chans), "Override cancelled on %s." % ("both channels" if len(chans) == 2 else "channel " + chans[0]))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_preset(con, args):
    if args.action == "list":
        return cmd_saved(con, args)
    if args.action == "delete":
        args.kind = "preset"
        return cmd_delete(con, args)
    if args.action == "run":
        con.require_box("An override")
        found = [o for o in con.state["saved"]["overrides"] if o["name"].lower() == args.name.strip().lower()]
        if not found:
            names = ", ".join(o["name"] for o in con.state["saved"]["overrides"]) or "(none)"
            raise Refused("no override preset called \"%s\". Saved: %s" % (args.name, names))
        o = found[0]
        chans = parse_channels(args.channel) if args.channel_given else parse_channels(o["ch"])
        refuse_if_held(con, chans, "An override")
        if o["delta"] > 0:
            guard_raise(args, "The preset \"%s\" (%+d)" % (o["name"], o["delta"]), o["delta"])
        r = Result()
        arg = {"ch": chsel(chans), "delta": o["delta"], "dur": o["dur"], "wf": o["wf"], "every": o["every"], "times": o["times"]}
        r.done(con, "override", arg, lambda s: all(s["overrides"][c] is not None for c in chans), "Running the preset \"%s\": %+d for %s on %s." % (o["name"], o["delta"], fmt_time(o["dur"]), "both channels" if len(chans) == 2 else "channel " + chans[0]))
        return EXIT_OK if r.ok else EXIT_FAILED
    w, chans, delta, dur, every, times = override_args(con, args)
    r = Result()
    arg = {"name": args.name, "ch": chsel(chans), "delta": delta, "dur": dur, "wf": w["id"], "every": every, "times": times}
    r.done(con, "saveOverride", arg, lambda s: args.name.lower() in [o["name"].lower() for o in s["saved"]["overrides"]], "Saved the override preset \"%s\". It is not run: use `override` to run one." % args.name)
    return EXIT_OK if r.ok else EXIT_FAILED


# ---- Backoff, Defer and Cooldown ----

def cmd_hold(kind):
    def run(con, args):
        name = HOLD_NAME[kind]
        key = con.box_key or "all"          # as on the page: every box, unless --box names one
        boxes = con.state.get("boxes") or []
        chosen = box_list(con, key)
        up = [(k, n, c) for k, n, c in chosen if (con.ready if k is None else next(b for b in boxes if b["key"] == k)["connected"])]
        if not up:
            raise Refused("%s needs a connected box, and there is none. Nothing was sent." % name)
        take, kept = [], []                 # channels it will hold, and those a stronger button keeps
        for k, n, channels in up:
            for ch in "AB":
                h = channels[ch].get("hold")
                if h and HOLD_RANK[h["kind"]] > HOLD_RANK[kind]:
                    kept.append((channel_label(con, n, ch), h["kind"]))
                else:
                    take.append((k, n, ch, channels[ch]))
        if not take:
            raise Refused("%s cannot replace %s, which is holding every channel. Nothing was sent." % (name, HOLD_NAME[kept[0][1]]))
        cfg = con.state.get("holdSettings")
        if cfg is None:
            raise Refused("this server has no Backoff, Defer or Cooldown (it is older than they are). Nothing was sent.")
        if kind == "defer" and cfg["dir"] == "above":
            for _, n, ch, c in take:
                guard_raise(args, "Defer on %s" % channel_label(con, n, ch), c.get("deferTo", 0) - c["level"])

        def held(s):
            for k, _, ch, _ in take:
                channels = s["channels"] if k is None else next(b for b in s["boxes"] if b["key"] == k)["channels"]
                h = channels[ch].get("hold")
                if not h or h["kind"] != kind or h["phase"] != "hold":
                    return False
            return True

        levels = ", ".join("%s to %d" % (channel_label(con, n, ch), c.get("deferTo", 0)) for _, n, ch, c in take)
        what = {"backoff": "Backoff: off for 60 s, then straight to base until the item ends.",
                "defer": "Defer: %s for %s, then 30 s back." % (levels, fmt_time(cfg["dur"])),
                "cooldown": "Cooldown: down to base for %d s, then 30 s back." % cfg["cool"]}[kind]
        r = Result()
        r.done(con, "holdPress", {"kind": kind, "box": key}, held, what, settle=0.35)
        for where, other in kept:
            print("Left as it was: %s is held by %s." % (where, HOLD_NAME[other]))
        return EXIT_OK if r.ok else EXIT_FAILED
    return run


cmd_backoff, cmd_defer, cmd_cooldown = cmd_hold("backoff"), cmd_hold("defer"), cmd_hold("cooldown")


def cmd_end_early(con, args):
    if con.box_key not in (None, "all"):
        raise Usage("`end-early` acts on every box; leave --box out")
    held = [(k, n, ch, c) for k, n, channels in box_list(con, "all") for ch in "AB" for c in [channels[ch]] if c.get("hold")]
    if not held:
        raise Refused("nothing is held, so there is nothing to end. Nothing was sent.")
    open_ = [x for x in held if x[3]["hold"]["canEnd"]]
    if not open_:
        waits = [x[3]["hold"]["endIn"] for x in held if x[3]["hold"]["kind"] == "backoff"]
        if waits:
            raise Refused("a Backoff is off at least 10 s: it can be ended in %s. Nothing was sent." % fmt_time(min(waits)))
        raise Refused("it is already on its way back. Nothing was sent.")
    # ending a Backoff puts the channel straight back to base, which is a raise made at once
    for _, n, ch, c in open_:
        if c["hold"]["kind"] == "backoff":
            guard_raise(args, "Ending the Backoff on %s" % channel_label(con, n, ch), c["base"] - c["level"])

    def ended(s):
        for k, _, ch, c in open_:
            channels = s["channels"] if k is None else next(b for b in s["boxes"] if b["key"] == k)["channels"]
            h = channels[ch].get("hold")
            if h and (c["hold"]["kind"] == "backoff" or h["phase"] != "ramp"):
                return False
        return True

    said = []
    for _, n, ch, c in open_:
        where, kind = channel_label(con, n, ch), c["hold"]["kind"]
        said.append("%s on %s ended: %s" % (HOLD_NAME[kind], where, "straight to base" if kind == "backoff" else "climbing back over 30 s"))
    r = Result()
    r.done(con, "holdEnd", {}, ended, "; ".join(said) + ".")
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_holds(con, args):
    cfg = con.state.get("holdSettings")
    if cfg is None:
        raise Refused("this server has no Backoff, Defer or Cooldown (it is older than they are). Nothing was sent.")
    arg = {}
    for side in ("below", "above"):
        amount = getattr(args, side)
        if amount is not None:
            if not 0 <= amount <= MAX_DEFER_AMOUNT:
                raise Usage("--%s must be 0 to %d" % (side, MAX_DEFER_AMOUNT))
            arg["dir"], arg["amount"] = side, amount
    if args.defer_time is not None:
        arg["dur"] = parse_duration(args.defer_time)
        if not 1 <= arg["dur"] <= MAX_DEFER_SECS:
            raise Usage("a Defer lasts 1 to %d seconds" % MAX_DEFER_SECS)
    if args.cooldown_time is not None:
        arg["cool"] = parse_duration(args.cooldown_time)
        if arg["cool"] not in COOLDOWN_SECS:
            raise Usage("a Cooldown lasts %s seconds" % ", ".join(map(str, COOLDOWN_SECS)))
    held = held_channels(con, "all")
    if not arg:
        print(settings_text(cfg) + ". Backoff is fixed: off for 60 s.")
        for where, hold in held:
            print("%s: %s" % (where[0].upper() + where[1:], hold_text(hold)))
        return EXIT_OK
    # a change applies to a running Defer at once, so moving it up is a raise
    signed = lambda h: h["amount"] if h["dir"] == "above" else -h["amount"]
    if any(h["kind"] == "defer" and h["phase"] == "hold" for _, h in held):
        guard_raise(args, "This change to a running Defer", signed(dict(cfg, **arg)) - signed(cfg))
    want = dict(cfg, **arg)
    r = Result()
    r.done(con, "setHolds", arg, lambda s: s["holdSettings"] == want, "Saved: %s." % settings_text(want))
    return EXIT_OK if r.ok else EXIT_FAILED


# ---- settings, raw, manual ----

def describe_button(a):
    """A phone button's action in words, as the server words it."""
    if not a:
        return "nothing"
    who = {"A": "channel A", "B": "channel B", "AB": "both channels"}.get(a.get("ch"), "")
    return {
        "stop": "stop everything",
        "toggle": "pause or resume " + who,
        "next": "next item on " + who,
        "prev": "previous item on " + who,
        "level": "%s %+d" % (who, a.get("delta", 0)),
        "override": 'override preset "%s"' % a.get("preset", ""),
        "cancelOverride": "cancel overrides on " + who,
        "sessionToggle": "start or pause the session",
        "sessionStop": "stop the session",
    }.get(a.get("do"), str(a))


def cmd_buttons(con, args):
    print("The app's ten buttons (the app sends only the number; 0-4 are probably channel A's, 5-9 channel B's):")
    for n, a in enumerate(con.state["buttons"]):
        print("  %d  %s" % (n, describe_button(a)))
    return EXIT_OK


# How the `button` command names its actions, and whether each takes a channel.
BUTTON_ACTIONS = {"stop": "stop", "toggle": "toggle", "next": "next", "prev": "prev", "level": "level", "override": "override",
                  "cancel-override": "cancelOverride", "session-toggle": "sessionToggle", "session-stop": "sessionStop"}
BUTTON_WITH_CHANNEL = ("toggle", "next", "prev", "cancelOverride")


def button_action(con, words):
    """The action for `button <n> <words...>`, or None for `none`."""
    if not words or words[0] == "none":
        return None
    name = BUTTON_ACTIONS.get(words[0].lower())
    if name is None:
        raise Usage("unknown button action %r. Use one of: none, %s" % (words[0], ", ".join(BUTTON_ACTIONS)))
    rest = words[1:]
    if name in ("stop", "sessionToggle", "sessionStop"):
        if rest:
            raise Usage("%s takes nothing more" % words[0])
        return {"do": name}
    if name in BUTTON_WITH_CHANNEL:
        if len(rest) > 1:
            raise Usage("%s takes a channel (A, B or both)" % words[0])
        return {"do": name, "ch": chsel(parse_channels(rest[0] if rest else "both"))}
    if name == "level":
        if len(rest) != 2:
            raise Usage("level takes a channel and a step, for example `button 3 level A +2`")
        step = parse_level(rest[1])
        if step == 0 or abs(step) > MAX_BUTTON_STEP:
            raise Usage("a button step is 1 to %d, up or down" % MAX_BUTTON_STEP)
        return {"do": "level", "ch": chsel(parse_channels(rest[0])), "delta": step}
    # override
    if not rest:
        raise Usage("override takes the name of a saved preset (see `preset list`)")
    names = [o["name"] for o in con.state["saved"]["overrides"]]
    name_ = canon(names, " ".join(rest))
    if name_ is None:
        raise Refused('no override preset called "%s". Saved: %s' % (" ".join(rest), ", ".join(names) or "(none)"))
    return {"do": "override", "preset": name_}


def cmd_button(con, args):
    if not 0 <= args.n <= 9:
        raise Usage("the buttons are numbered 0 to 9")
    action = button_action(con, args.action)
    r = Result()
    r.done(con, "setButton", {"n": args.n, "action": action}, lambda s: s["buttons"][args.n] == action,
           "Button %d is now: %s." % (args.n, describe_button(action)))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_max(con, args):
    if args.value is None:
        print("Max intensity %d (the box allows %d)." % (con.max_level, con.state["limits"]["hardware"]))
        return EXIT_OK
    v = args.value
    if not 1 <= v <= con.state["limits"]["hardware"]:
        raise Usage("the max must be 1 to %d" % con.state["limits"]["hardware"])
    r = Result()
    lowers = [c for c in "AB" if con.base(c) > v]
    r.done(con, "setCeiling", {"value": v}, lambda s: s["limits"]["ceiling"] == v, "Max intensity %d.%s" % (v, " Channel %s was above it and has been lowered." % " and ".join(lowers) if lowers else ""))
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_theme(con, args):
    r = Result()
    r.done(con, "setPrefs", {"theme": args.theme}, lambda s: s["prefs"]["theme"] == args.theme, "Theme %s (it applies to every device that opens the page)." % args.theme)
    return EXIT_OK if r.ok else EXIT_FAILED


def remote_lines(r):
    """What the server says about remote access, as lines to print."""
    if not r.get("on"):
        return ["Remote access is off: the pairing code gives the Wi-Fi address."]
    if r.get("active"):
        return ["Remote access is on: the pairing code gives %s." % r["host"], "The page is at %s on any device on your Tailscale network." % r["page"]]
    return ["Remote access is on, but there is no address yet: %s" % (r.get("note") or "still looking for it.")]


def cmd_remote(con, args):
    r = con.state.get("remote") or {}
    if not r.get("supported"):
        raise Refused("this server does not offer remote access (it was started with --relay-url, or it is an older version).")
    if args.mode is None:
        print("\n".join(remote_lines(r)))
        return EXIT_OK
    on = args.mode == "on"
    res = Result()
    res.done(con, "setRemote", {"on": on}, lambda s: s["remote"]["on"] == on, "Remote access switched %s." % args.mode)
    if on and res.ok:
        # the address is looked for after the switch goes on, so wait for what it found
        con.wait_for(lambda s: s["remote"]["active"] or s["remote"]["note"], timeout=10)
    print("\n".join(remote_lines(con.state["remote"])))
    return EXIT_OK if res.ok and (not on or con.state["remote"]["active"]) else EXIT_FAILED


def cmd_prefs(con, args):
    arg = {}
    if args.theme:
        arg["theme"] = args.theme
    if args.lib_dur is not None:
        arg["libDur"] = parse_duration(args.lib_dur)
    pf = con.state["prefs"]
    if not arg:
        print("Theme %s. New playlist items default to %s." % (pf["theme"], fmt_time(pf["libDur"])))
        return EXIT_OK
    r = Result()
    r.done(con, "setPrefs", arg, lambda s: s["prefs"]["theme"] == arg.get("theme", s["prefs"]["theme"]) and s["prefs"]["libDur"] == clamp(arg.get("libDur", s["prefs"]["libDur"]), MIN_ITEM, MAX_ITEM), "Saved the preferences (they apply to every device that opens the page).")
    return EXIT_OK if r.ok else EXIT_FAILED


def cmd_raw(con, args):
    try:
        obj = json.loads(args.json)
    except ValueError as e:
        raise Usage("that is not valid JSON (%s)" % e)
    if not isinstance(obj, dict) or "cmd" not in obj:
        raise Usage('give an object like {"cmd": "play", "arg": {"ch": "A"}}')
    con.send(obj["cmd"], obj.get("arg") or {})
    con.settle(0.6)
    print("Sent %s." % obj["cmd"])
    if args.json_out:
        print(json.dumps(con.state, indent=2))
    return EXIT_OK


def cmd_manual(con, args):
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "README.md")
    try:
        with open(path, encoding="utf-8") as f:
            sys.stdout.write(f.read())
    except OSError:
        print("The manual is scripts/README.md next to this script (not found at %s)." % path)
        return EXIT_FAILED
    return EXIT_OK


# ---------------------------------------------------------------------------------------------------------------------
# Pawprints: the wireless buttons, and the rules that turn what they sense into commands
# ---------------------------------------------------------------------------------------------------------------------

PAW_STATUS = {"connected": "connected", "connecting": "connecting...", "lost": "link lost", "seen": "switched on, not connecting", "waiting": "waiting for it: switch it on"}
LOSS_TEXT = {"stop": "stop everything", "keep": "keep going and hand back what its rules added", "lower": "lower every channel by 10"}
PAW_CAP_MAX = 100


def paw_state(con, wait=2.0):
    """The Pawprint list the server sent, waiting a moment for it."""
    if con.paw is None:
        con.wait_paw(lambda p: True, wait)
    if con.paw is None:
        raise Refused("this server does not report Pawprints (it is older than the Pawprint support). Nothing was sent.")
    return con.paw


def find_paw(con, text):
    """The saved Pawprint named `text`: its address, its name, or a part of either that fits only one. Without a name, the only one."""
    paws = paw_state(con)["pawprints"]
    if text is None:
        if len(paws) == 1:
            return paws[0]
        raise Usage("name the Pawprint (%s)" % ", ".join(d["name"] for d in paws) if paws else "no Pawprint is saved yet; `paw scan` and `paw pair` add one")
    t = text.strip().lower()
    exact = [d for d in paws if t in (d["id"].lower(), d["name"].lower())]
    if exact:
        return exact[0]
    bare = t.replace(":", "").replace("-", "")
    part = [d for d in paws if t in d["name"].lower() or (bare and bare in d["id"].lower().replace(":", ""))]
    if len(part) == 1:
        return part[0]
    if part:
        raise Usage("%r fits more than one Pawprint: %s" % (text, ", ".join(d["name"] for d in part)))
    raise Usage("no saved Pawprint is called %r. %s" % (text, ("They are: %s." % ", ".join("%s (%s)" % (d["name"], d["id"]) for d in paws)) if paws else "None is saved yet."))


def paw_done(con, cmd, arg, expect, success, failure=None):
    """Sends a Pawprint command and waits for the list to show it. The exit code."""
    con.send(cmd, arg)
    if con.wait_paw(expect):
        if success:
            print(success)
        return EXIT_OK
    print(failure or "Sent, but the server's Pawprint list did not change as expected. The server may have ignored it.")
    return EXIT_FAILED


def paw_line(d):
    s = PAW_STATUS.get(d["status"], d["status"])
    if d["status"] == "connected":
        s += (", battery %d%%" % d["battery"]) if d.get("battery") is not None else ""
        if d.get("rssi") is not None:
            s += ", %d dBm" % d["rssi"]
        if d.get("missed"):
            s += ", %d of %d readings missed" % (d["missed"], d["reports"] + d["missed"])
    elif d.get("seenAgo") is not None:
        s += ", last seen %s ago" % fmt_time(d["seenAgo"])
    if d.get("error") and d["status"] != "connected":
        s += " (%s)" % d["error"]
    return "%s  %s  %s%s" % (d["name"], d["id"], s, "" if d.get("auto", True) else "  [does not connect by itself]")


def cmd_paw_list(con, args):
    pw = paw_state(con)
    if args.json:
        print(json.dumps({k: pw[k] for k in ("pawprints", "rules", "armed", "cap", "onLoss", "log")}, indent=2))
        return EXIT_OK
    if pw["pawprints"]:
        print("Pawprints")
        for d in pw["pawprints"]:
            print("  " + paw_line(d))
    else:
        print("No Pawprint is saved. Hold its button until the lights alternate white and blue, then `paw scan` and `paw pair <address>`.")
    print("Rules     %s. %d rule%s." % ("ON: they act on the boxes" if pw["armed"] else "OFF: they only log what they would do (`paw arm on` switches them on)", len(pw["rules"]), "" if len(pw["rules"]) == 1 else "s"))
    print("Limit     the Pawprints may add at most +%d to a channel, all rules together" % pw["cap"])
    print("If a link drops: %s" % LOSS_TEXT.get(pw["onLoss"], pw["onLoss"]))
    if pw.get("note"):
        print("Note      %s" % pw["note"])
    return EXIT_OK


def cmd_paw_scan(con, args):
    paw_state(con)
    con.send("pawScan", {})
    start, seen = time.monotonic(), False
    while time.monotonic() - start < 12:
        con.pump(0.25)
        run = con.paw["scan"]["running"]
        seen = seen or run
        if (seen and not run) or (not seen and time.monotonic() - start > 3):
            break
    found = con.paw["scan"]["found"]
    saved = {d["id"] for d in con.paw["pawprints"]}
    if not found:
        print("No new Pawprint heard. Hold its button until the three lights alternate white and blue, keep it near this computer, and disconnect it in the DG-LAB app first.")
        return EXIT_FAILED
    for f in found:
        print("%s  %s%s" % (f["addr"], ("%d dBm" % f["rssi"]) if f.get("rssi") is not None else "signal not reported", "  (already saved)" if f["addr"] in saved else "  (new: `paw pair %s`)" % f["addr"]))
    return EXIT_OK


def cmd_paw_pair(con, args):
    paw_state(con)
    addr = args.address.strip().upper().replace("-", ":")
    if not re.fullmatch(r"([0-9A-F]{2}:){5}[0-9A-F]{2}", addr):
        raise Usage("%r is not a Bluetooth address (like 18:24:13:02:64:18; `paw scan` shows them)" % args.address)
    code = paw_done(con, "pawPair", {"addr": addr}, lambda p: any(d["id"] == addr for d in p["pawprints"]), "", "Sent, but the Pawprint was not saved.")
    if code == EXIT_OK:
        d = next(d for d in con.paw["pawprints"] if d["id"] == addr)
        print("Saved %s as \"%s\". It connects by itself when it is switched on (`paw auto` changes that)." % (addr, d["name"]))
    return code


def cmd_paw_connect(con, args):
    d = find_paw(con, args.pawprint)
    code = paw_done(con, "pawConnect", {"id": d["id"]}, lambda p: any(x["id"] == d["id"] and x["status"] in ("connecting", "connected") for x in p["pawprints"]), "", "Sent, but it did not start connecting.")
    if code != EXIT_OK:
        return code
    if con.wait_paw(lambda p: any(x["id"] == d["id"] and x["status"] == "connected" for x in p["pawprints"]), timeout=args.wait):
        print("%s is connected." % d["name"])
        return EXIT_OK
    print("%s is trying to connect. It has to be switched on (hold its button until the lights alternate white and blue) and in range." % d["name"])
    return EXIT_FAILED


def cmd_paw_disconnect(con, args):
    d = find_paw(con, args.pawprint)
    return paw_done(con, "pawDisconnect", {"id": d["id"]}, lambda p: any(x["id"] == d["id"] and x["status"] not in ("connected", "connecting") for x in p["pawprints"]),
                    "%s disconnected. It stays disconnected until you `paw connect` it." % d["name"])


def cmd_paw_forget(con, args):
    d = find_paw(con, args.pawprint)
    users = [r for r in con.paw["rules"] if r["src"] == d["id"]]
    code = paw_done(con, "pawForget", {"id": d["id"]}, lambda p: not any(x["id"] == d["id"] for x in p["pawprints"]),
                    "Forgot %s.%s" % (d["name"], (" Its %d rule%s now listen%s to another Pawprint, or cannot be saved until one is paired." % (len(users), "" if len(users) == 1 else "s", "s" if len(users) == 1 else "")) if users else ""))
    return code


def cmd_paw_rename(con, args):
    d = find_paw(con, args.pawprint)
    name = " ".join(args.name).strip()
    if not name:
        raise Usage("give the new name")
    return paw_done(con, "pawRename", {"id": d["id"], "name": name}, lambda p: any(x["id"] == d["id"] and x["name"] == name[:40] for x in p["pawprints"]), "Renamed to \"%s\"." % name[:40])


def cmd_paw_auto(con, args):
    d = find_paw(con, args.pawprint)
    on = args.state == "on"
    return paw_done(con, "pawAuto", {"id": d["id"], "on": on}, lambda p: any(x["id"] == d["id"] and x["auto"] == on for x in p["pawprints"]),
                    "%s %s connect by itself." % (d["name"], "will" if on else "will not"))


def cmd_paw_identify(con, args):
    d = find_paw(con, args.pawprint)
    if d["status"] != "connected":
        raise Refused("%s is not connected (%s). Nothing was sent." % (d["name"], PAW_STATUS.get(d["status"], d["status"])))
    con.send("pawIdentify", {"id": d["id"]})
    con.settle(0.3)
    print("%s is flashing its lights white for two seconds." % d["name"])
    return EXIT_OK


def cmd_paw_live(con, args):
    d = find_paw(con, args.pawprint)
    if d["status"] != "connected":
        raise Refused("%s is not connected (%s)." % (d["name"], PAW_STATUS.get(d["status"], d["status"])))
    print("Live from %s (Ctrl-C to stop). Movement is one number with no direction (tops out at 127); x, y and z are the tilt angles." % d["name"])
    print("button  movement    x    y    z  volt")
    start, last, seen = time.monotonic(), 0.0, None
    try:
        while not args.seconds or time.monotonic() - start < args.seconds:
            con.pump(0.1)
            got = con.paw_live.get(d["id"])
            now = time.monotonic()
            if got and got[0] != seen and now - last >= args.every:
                seen, last = got[0], now
                b, a, x, y, z, v = got[1]
                print("%-7s %8d %4d %4d %4d %5d" % ("PRESSED" if b else "up", a, x, y, z, v), flush=True)
        return EXIT_OK
    except KeyboardInterrupt:
        return EXIT_OK


def cmd_paw_arm(con, args):
    on = args.state == "on"
    code = paw_done(con, "pawArm", {"on": on}, lambda p: p["armed"] == on,
                    ("Pawprint rules are ON. They act on the boxes now, adding at most +%d to a channel. The console's `stop` does not switch them off: `paw arm off` does." % paw_state(con)["cap"]) if on
                    else "Pawprint rules are off. They only log what they would do. Anything a stacked change was holding was handed back.")
    return code


def cmd_paw_limit(con, args):
    pw = paw_state(con)
    if args.value is None:
        print("The Pawprints may add at most +%d to a channel (all rules and every layer of a stack together; a reduction is never limited)." % pw["cap"])
        return EXIT_OK
    v = args.value
    if not 0 <= v <= PAW_CAP_MAX:
        raise Usage("the limit is 0 to %d" % PAW_CAP_MAX)
    return paw_done(con, "pawCap", {"value": v}, lambda p: p["cap"] == v,
                    "The Pawprints may now add at most +%d to a channel. It is saved with the Pawprint settings; a stack that was over it was brought down." % v)


def cmd_paw_loss(con, args):
    pw = paw_state(con)
    if args.mode is None:
        print("If the link to a Pawprint that has rules drops: %s." % LOSS_TEXT.get(pw["onLoss"], pw["onLoss"]))
        return EXIT_OK
    return paw_done(con, "pawLoss", {"mode": args.mode}, lambda p: p["onLoss"] == args.mode, "If the link to a Pawprint that has rules drops: %s." % LOSS_TEXT[args.mode])


def cmd_paw_log(con, args):
    pw = paw_state(con)
    rows = list(reversed(pw["log"][: max(1, args.n)]))
    if not rows:
        print("Nothing yet.")
    for r in rows:
        print("%s  %-7s %s" % (time.strftime("%H:%M:%S", time.localtime(r["at"])), r["kind"], r["text"]))
    return EXIT_OK


# ---- rules: the same wording as the page ----

def _box_name(con, key):
    for b in (con.state.get("boxes") or []):
        if b["key"] == key:
            return b["name"]
    return key


def _who(con, to):
    return "%s, %s" % ("every box" if to["box"] == "all" else _box_name(con, to["box"]), "both channels" if to["ch"] == "AB" else "channel " + to["ch"])


def _num(v):
    return ("%g" % v) if isinstance(v, float) else str(v)


def cond_text(c):
    t = c["type"]
    if t == "press":
        return "the button is pressed"
    if t == "hold":
        return "the button is held for %s s" % _num(c["n"])
    if t == "multi":
        return "the button is pressed %d times within %s s" % (c["n"], _num(c["within"]))
    if t == "shake":
        return "it is shaken above %d%s" % (c["thr"], (" for %.1f s" % c["hold"]) if c.get("hold") else "")
    if t == "still":
        return "it has not moved (below %d) for %s s" % (c["thr"], _num(c["secs"]))
    if t == "posture":
        on = [(i, a) for i, a in enumerate(c["ax"]) if a["on"]]
        if not on:
            return "it is tilted (no axis chosen)"
        if len(on) == 3 and all(a["dir"] == "out" for _, a in on):
            return "it is tilted outside its resting position"
        return "it is tilted: " + ", ".join("%s %s" % ("XYZ"[i], {"out": "outside %d to %d" % (a["lo"], a["hi"]), "above": "above %d" % a["hi"], "below": "below %d" % a["lo"]}[a["dir"]]) for i, a in on)
    if t == "volt":
        return "the voltage input leaves %d to %d" % (c["lo"], c["hi"])
    if t == "chance":
        return "the button is pressed and a %d in 100 chance comes up" % c["p"]
    return t


def act_text(con, a, to):
    t, who = a["type"], _who(con, to)
    sign = lambda d: ("+%d" % d) if d > 0 else str(d)
    if t == "stop":
        return "stop everything"
    if t in ("pause", "play"):
        return "%s the playlists on %s" % (t, who)
    if t == "next":
        return "skip to the next item on " + who
    if t == "prev":
        return "go back one item on " + who
    if t == "session":
        return "start or pause the session"
    if t == "override":
        return "change %s by %s for %s s (%s)%s" % (who, sign(a["delta"]), _num(a["dur"]), a["wf"], ", adding up when the same kind of trigger repeats" if a.get("stack", True) else "")
    if t == "follow":
        return "add %d to %d to %s, following the reading, while it lasts" % (a["min"], a["max"], who)
    if t == "cancelov":
        return "cancel the temporary change on " + who
    if t == "bump":
        return "change the base level of %s by %s%s" % (who, sign(a["delta"]), ", adding up when the same kind of trigger repeats" if a.get("stack", True) else ", once")
    if t == "ramp":
        return "add %d to the base level of %s every %s s while it lasts, up to +%d%s" % (a["delta"], who, _num(a["every"]), a["upto"], "" if a.get("stack", True) else ", once")
    return t


def rule_sentence(con, r):
    pw = con.paw
    d = next((x for x in pw["pawprints"] if x["id"] == r["src"]), None)
    many = len(pw["pawprints"]) > 1
    t = ("On %s, w" % (d["name"] if d else "a Pawprint that was forgotten") if many else "W") + "hen " + (", or " if r["when"]["mode"] == "any" else ", and ").join(cond_text(c) for c in r["when"]["conds"])
    if len(r["when"]["conds"]) > 1 and r["when"].get("span"):
        t += ", held together for at least %s s" % _num(r["when"]["span"])
    t += ", " + act_text(con, r["then"], r["to"])
    if r["then"]["type"] == "follow" and len(r["when"]["conds"]) > 1:
        t += " (using the %s reading)" % ("average" if r["when"].get("combine") == "avg" else "largest")
    t += "."
    lim = r.get("lim") or {}
    extra = []
    if lim.get("cool"):
        extra.append("At most once every %s s" % _num(lim["cool"]))
    if lim.get("max"):
        extra.append(("no" if extra else "No") + " more than %d times" % lim["max"])
    return t + ((" " + ", ".join(extra) + ".") if extra else "")


def rule_state(con, r):
    pw = con.paw
    if not any(d["id"] == r["src"] for d in pw["pawprints"]):
        return "its Pawprint was forgotten"
    if not r["on"]:
        return "off"
    if (r.get("rt") or {}).get("active"):
        return "active"
    return "dry run" if r["lim"].get("dry") else "ready"


def cmd_paw_rules(con, args):
    pw = paw_state(con)
    if args.json:
        print(json.dumps(pw["rules"], indent=2))
        return EXIT_OK
    if not pw["rules"]:
        print("No rules. `paw rule add \"Name\" --when shake:90 --do override:+8/6s` makes one (see `paw rule add --help`).")
        return EXIT_OK
    for r in pw["rules"]:
        rt = r.get("rt") or {}
        stack = rt.get("stack")
        state = rule_state(con, r)
        print("#%d  %s  [%s%s, fired %d time%s%s]" % (r["id"], r["name"], state, ", dry run" if r["lim"].get("dry") and state != "dry run" else "", rt.get("fired", 0), "" if rt.get("fired") == 1 else "s",
                                                      (", " + ("added %+d in %d steps" if stack.get("permanent") else "stacked %d deep, %+d") % ((stack["total"], stack["layers"]) if stack.get("permanent") else (stack["layers"], stack["total"]))) if stack else ""))
        print("    " + rule_sentence(con, r))
    return EXIT_OK


# ---- the rule words: --when and --do ----

def _secs(text, what):
    t = str(text).strip().lower().rstrip("s")
    try:
        return float(t)
    except ValueError:
        raise Usage("cannot read %s %r (a number of seconds, like 2 or 0.5s)" % (what, text))


def _whole(v):
    return int(v) if float(v) == int(v) else v


def _ints(text, n, what, spec):
    parts = str(text).split("/")
    if len(parts) > n:
        raise Usage("%s takes at most %d values (%s)" % (what, n, spec))
    return parts


TILT = re.compile(r"([xyz])\s*(?:=\s*(-?\d+)\s*\.\.\s*(-?\d+)|>\s*(-?\d+)|<\s*(-?\d+))")


def parse_cond(text):
    """A trigger from `--when`: press, hold:2, multi:3/2, shake:90/0.2, still:4/60, tilt:x=-19..21,z<46, volt:60..100, chance:30."""
    kind, _, rest = str(text).strip().partition(":")
    kind, rest = kind.lower(), rest.strip()
    if kind == "press":
        return {"type": "press"}
    if kind == "hold":
        return {"type": "hold", "n": _whole(_secs(rest or "2", "how long to hold"))}
    if kind == "multi":
        a = _ints(rest or "3/2", 2, "multi", "multi:3/2 is 3 presses within 2 s")
        return {"type": "multi", "n": int(a[0]), "within": _whole(_secs(a[1] if len(a) > 1 else "2", "the time"))}
    if kind == "shake":
        a = _ints(rest or "90", 2, "shake", "shake:90/0.2 is above 90 for 0.2 s")
        try:
            thr = int(a[0])
        except ValueError:
            raise Usage("shake needs a movement number from 1 to 126, like shake:90")
        return {"type": "shake", "thr": thr, "hold": _secs(a[1], "the time") if len(a) > 1 else 0}
    if kind == "still":
        a = _ints(rest or "4/60", 2, "still", "still:4/60 is below 4 for 60 s")
        return {"type": "still", "thr": int(a[0]), "secs": _whole(_secs(a[1] if len(a) > 1 else "60", "the time"))}
    if kind == "tilt":
        ax = [{"on": False, "dir": "out", "lo": -19, "hi": 21}, {"on": False, "dir": "out", "lo": -21, "hi": 19}, {"on": False, "dir": "out", "lo": 46, "hi": 86}]
        parts = [p for p in re.split(r"[,\s]+", rest) if p]
        if not parts:
            raise Usage("tilt needs an axis, like tilt:x=-19..21,y=-21..19,z=46..86 (outside the range) or tilt:z<46 (below) or tilt:x>21 (above)")
        for p in parts:
            m = TILT.fullmatch(p)
            if not m:
                raise Usage("cannot read the tilt %r (x=-19..21 means outside that range, x>21 above, x<-19 below)" % p)
            a = ax["xyz".index(m.group(1))]
            a["on"] = True
            if m.group(2) is not None:
                a.update(dir="out", lo=int(m.group(2)), hi=int(m.group(3)))
            elif m.group(4) is not None:
                a.update(dir="above", hi=int(m.group(4)), lo=-126)
            else:
                a.update(dir="below", lo=int(m.group(5)), hi=126)
        return {"type": "posture", "ax": ax}
    if kind == "volt":
        m = re.fullmatch(r"(\d+)\s*\.\.\s*(\d+)", rest or "60..100")
        if not m:
            raise Usage("volt needs a range, like volt:60..100")
        return {"type": "volt", "lo": int(m.group(1)), "hi": int(m.group(2))}
    if kind == "chance":
        return {"type": "chance", "p": int(rest or "30")}
    raise Usage("unknown trigger %r. The triggers are press, hold:2, multi:3/2, shake:90/0.2, still:4/60, tilt:x=-19..21, volt:60..100 and chance:30." % kind)


def parse_act(con, text, stack):
    """What a rule does, from `--do`: stop, pause, play, next, prev, session, cancel, override:+8/6s/TIDE, follow:0..25, bump:+2, ramp:+1/2s/10."""
    kind, _, rest = str(text).strip().partition(":")
    kind, rest = kind.lower(), rest.strip()
    simple = {"stop", "pause", "play", "next", "prev", "session"}
    if kind in simple:
        return {"type": kind}
    if kind in ("cancel", "cancelov", "cancel-override"):
        return {"type": "cancelov"}
    if kind == "override":
        a = rest.split("/")
        if not rest or len(a) > 3:
            raise Usage("override needs a change and a time: override:+8/6s or override:-5/10s/TIDE")
        wf = resolve_waveform(con.waveforms(), a[2])["id"] if len(a) > 2 else "SHADE"
        dur = parse_duration(a[1]) if len(a) > 1 else 6
        if not 1 <= dur <= MAX_OVERRIDE:
            raise Usage("an override lasts 1 to %d seconds" % MAX_OVERRIDE)
        return {"type": "override", "delta": parse_level(a[0]), "dur": dur, "wf": wf, "stack": stack}
    if kind == "follow":
        m = re.fullmatch(r"(\d+)\s*\.\.\s*(\d+)", rest or "0..25")
        if not m:
            raise Usage("follow needs a range of extra strength, like follow:0..25")
        return {"type": "follow", "min": int(m.group(1)), "max": int(m.group(2))}
    if kind == "bump":
        return {"type": "bump", "delta": parse_level(rest or "+2"), "stack": stack}
    if kind == "ramp":
        a = (rest or "+1/2s/10").split("/")
        if len(a) != 3:
            raise Usage("ramp needs a step, how often, and a limit: ramp:+1/2s/10 (add 1 every 2 s, up to +10)")
        return {"type": "ramp", "delta": parse_level(a[0]), "every": parse_duration(a[1]), "upto": int(a[2]), "stack": stack}
    raise Usage("unknown action %r. They are stop, pause, play, next, prev, session, cancel, override:+8/6s/TIDE, follow:0..25, bump:+2 and ramp:+1/2s/10." % kind)


def _opts_given(args):
    return any(getattr(args, k, None) not in (None, False) for k in ("src", "when", "any", "span", "combine", "do", "channel", "cooldown", "max_times", "no_stack", "stack", "live", "dry", "name_opt"))


def _log_top(con):
    return [(r["at"], r["text"]) for r in con.paw["log"][:5]]


def _blocked_since(con, before):
    seen = set(before)
    return [r["text"] for r in con.paw["log"] if r["kind"] == "blocked" and (r["at"], r["text"]) not in seen]


def paw_rule_save(con, args):
    pw = paw_state(con)
    adding = args.action == "add"
    old = None
    if adding:
        if not args.ref:
            raise Usage("give the rule a name: paw rule add \"Panic stop\" --when multi:3/2 --do stop")
        if not args.when or not args.do:
            raise Usage("a rule needs --when (what the Pawprint does) and --do (what the console does about it)")
        if not pw["pawprints"]:
            raise Refused("no Pawprint is saved for the rule to listen to. `paw scan` and `paw pair` first. Nothing was sent.")
        rule = {"id": 0, "name": args.ref, "on": True, "src": None, "when": {"mode": "all", "span": 0, "combine": "max", "conds": []}, "then": None,
                "to": {"box": None, "ch": "AB"}, "lim": {"cool": 0, "max": 0, "dry": True}}
    else:
        try:
            rid = int(args.ref)
        except (TypeError, ValueError):
            raise Usage("give the rule's number: paw rule set 3 --cooldown 5 (`paw rules` lists them)")
        old = next((r for r in pw["rules"] if r["id"] == rid), None)
        if old is None:
            raise Usage("there is no rule %d. `paw rules` lists them." % rid)
        rule = json.loads(json.dumps({k: v for k, v in old.items() if k != "rt"}))
    # a repeat adds up unless asked not to; an edit that does not mention it keeps what the rule had
    stack = False if args.no_stack else (True if args.stack else (old["then"].get("stack", True) if old else True))
    if args.name_opt:
        rule["name"] = args.name_opt
    if args.src or rule["src"] is None:
        rule["src"] = find_paw(con, args.src)["id"]
    if args.when:
        rule["when"]["conds"] = [parse_cond(w) for w in args.when]
    if args.any:
        rule["when"]["mode"] = "any"
    if args.all_:
        rule["when"]["mode"] = "all"
    if args.span is not None:
        rule["when"]["span"] = args.span
    if args.combine:
        rule["when"]["combine"] = args.combine
    if args.do:
        rule["then"] = parse_act(con, args.do, stack)
    elif args.no_stack or args.stack:
        if rule["then"]["type"] in ("override", "bump", "ramp"):
            rule["then"]["stack"] = stack
        else:
            raise Usage("stacking is for a temporary change (override), a base-level change (bump) and creeping (ramp), not %s" % rule["then"]["type"])
    if args.channel:
        rule["to"]["ch"] = chsel(parse_channels(args.channel))
    boxes = [b["key"] for b in (con.state.get("boxes") or [])]
    want_box = getattr(args, "box", None)
    if want_box:
        rule["to"]["box"] = want_box
    elif rule["to"]["box"] is None:
        rule["to"]["box"] = boxes[0] if boxes else "all"
    if args.cooldown is not None:
        rule["lim"]["cool"] = _secs(args.cooldown, "the cooldown")
    if args.max_times is not None:
        rule["lim"]["max"] = args.max_times
    if args.live:
        rule["lim"]["dry"] = False
    if args.dry:
        rule["lim"]["dry"] = True
    if rule["then"] and rule["then"]["type"] in ("override", "bump") and rule["then"]["delta"] > PAW_CAP_MAX:
        raise Usage("a change of more than %d is not allowed" % PAW_CAP_MAX)
    before_log, before_ids = _log_top(con), {r["id"] for r in pw["rules"]}
    before = json.dumps(old and {k: v for k, v in old.items() if k not in ("rt",)}, sort_keys=True)
    con.send("pawRuleSave", {"rule": rule})
    if adding:
        ok = con.wait_paw(lambda p: any(r["id"] not in before_ids for r in p["rules"]))
        saved = next((r for r in con.paw["rules"] if r["id"] not in before_ids), None)
    else:
        ok = con.wait_paw(lambda p: json.dumps({k: v for k, v in next((r for r in p["rules"] if r["id"] == old["id"]), {}).items() if k != "rt"}, sort_keys=True) != before)
        saved = next((r for r in con.paw["rules"] if r["id"] == old["id"]), None)
    if not ok or saved is None:
        why = _blocked_since(con, before_log)
        if not adding and not why and saved is not None:
            print("Rule %d is already like that. Nothing changed." % saved["id"])
            return EXIT_OK
        print(why[0] if why else "Sent, but the rule did not change as expected. The server may have refused it.")
        return EXIT_FAILED
    print("Rule %d \"%s\" %s." % (saved["id"], saved["name"], "saved" if adding else "updated (it applies at once, even while it is running)"))
    print("  " + rule_sentence(con, saved))
    if saved["lim"].get("dry"):
        print("  It is a dry run: it logs what it would do and sends nothing. `paw rule set %d --live` makes it act." % saved["id"])
    if not con.paw["armed"]:
        print("  Pawprint rules are switched off, so no rule acts yet. `paw arm on` switches them on.")
    return EXIT_OK


def cmd_paw_rule(con, args):
    pw = paw_state(con)
    if args.action in ("add", "set"):
        return paw_rule_save(con, args)
    if _opts_given(args):
        raise Usage("those options are for `paw rule add` and `paw rule set`")
    try:
        rid = int(args.ref)
    except (TypeError, ValueError):
        raise Usage("give the rule's number: paw rule %s 3 (`paw rules` lists them)" % args.action)
    r = next((x for x in pw["rules"] if x["id"] == rid), None)
    if r is None:
        raise Usage("there is no rule %d. `paw rules` lists them." % rid)
    if args.action == "show":
        print("#%d  %s  [%s]" % (r["id"], r["name"], rule_state(con, r)))
        print("    " + rule_sentence(con, r))
        print(json.dumps({k: v for k, v in r.items() if k != "rt"}, indent=2))
        return EXIT_OK
    if args.action in ("on", "off"):
        on = args.action == "on"
        return paw_done(con, "pawRuleToggle", {"id": rid, "on": on}, lambda p: any(x["id"] == rid and x["on"] == on for x in p["rules"]),
                        "Rule %d \"%s\" is %s.%s" % (rid, r["name"], "on" if on else "off", "" if not on or pw["armed"] else " Pawprint rules are switched off, so it only logs (`paw arm on`)."))
    if args.action == "delete":
        return paw_done(con, "pawRuleDelete", {"id": rid}, lambda p: not any(x["id"] == rid for x in p["rules"]), "Deleted rule %d \"%s\". What it was holding was handed back." % (rid, r["name"]))
    if args.action == "try":
        before = _log_top(con)
        con.send("pawRuleTry", {"id": rid})
        if con.wait_paw(lambda p: _log_top_of(p) != before):
            print(con.paw["log"][0]["text"])
            return EXIT_OK
        print("Sent, but nothing was logged.")
        return EXIT_FAILED
    raise Usage("unknown rule action %r" % args.action)


def _log_top_of(p):
    return [(r["at"], r["text"]) for r in p["log"][:5]]


PAW_ACTIONS = {
    "list": cmd_paw_list, "scan": cmd_paw_scan, "pair": cmd_paw_pair, "connect": cmd_paw_connect, "disconnect": cmd_paw_disconnect, "forget": cmd_paw_forget,
    "rename": cmd_paw_rename, "auto": cmd_paw_auto, "identify": cmd_paw_identify, "live": cmd_paw_live, "arm": cmd_paw_arm, "limit": cmd_paw_limit,
    "loss": cmd_paw_loss, "log": cmd_paw_log, "rules": cmd_paw_rules, "rule": cmd_paw_rule,
}


def cmd_paw(con, args):
    if not hasattr(args, "json"):
        args.json = False
    return PAW_ACTIONS[getattr(args, "paw_cmd", None) or "list"](con, args)


# ---------------------------------------------------------------------------------------------------------------------
# The command line
# ---------------------------------------------------------------------------------------------------------------------

CH_HELP = "A, B or both"

RULE_HELP = """--when (what the Pawprint does):
  press                      the button is pressed
  hold:2                     held for 2 s
  multi:3/2                  pressed 3 times within 2 s
  shake:90/0.2               movement above 90 (1 to 126) for 0.2 s
  still:4/60                 movement below 4 for 60 s
  tilt:x=-19..21,z<46        per axis: x=lo..hi is outside the range, x>21 above, x<-19 below
  volt:60..100               the voltage input leaves the range
  chance:30                  a press, and a 30 in 100 chance

--do (what the console does):
  stop | pause | play | next | prev | session | cancel
  override:+8/6s/TIDE        add 8 for 6 s with a waveform (default SHADE)
  follow:0..25               strength follows the reading, 0 to 25 extra, while it lasts
  bump:+2                    change the base level by 2
  ramp:+1/2s/10              add 1 to the base level every 2 s, up to +10

examples:
  dgctl.py paw rule add "Panic stop" --when multi:3/2 --do stop
  dgctl.py paw rule add "Shake up" --when shake:90 --do override:+10/8s --channel A --cooldown 0 --live
  dgctl.py paw rule set 2 --do override:+15/8s                # an edit applies at once, even while it runs"""


def build_parser():
    p = argparse.ArgumentParser(
        prog="dgctl.py",
        description="Control the Coyote console from a terminal. Run `dgctl.py manual` for the full manual.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=__doc__.split("\n\n", 1)[1] if "\n\n" in __doc__ else "",
    )
    p.add_argument("--url", default=os.environ.get("DGLAB_URL", DEFAULT_URL), help="the server (default %s, or $DGLAB_URL)" % DEFAULT_URL)
    p.add_argument("--timeout", type=float, default=3.0, help="seconds to wait for the server to show a change (default 3)")
    p.add_argument("--yes", "-y", action="store_true", help="allow a single command to raise a level by more than %d" % BIG_RAISE)
    p.add_argument("--detect", action="store_true", help="list the connected devices and exit (the same as the `detect` command)")
    p.add_argument("--box", default=None, help="the box a command is for, by key (see `boxes`); default the first; `all` for every box where that makes sense")
    # The same options after the command name, so `level A 80 --yes` works as well as `--yes level A 80`.
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--url", default=argparse.SUPPRESS, help=argparse.SUPPRESS)
    common.add_argument("--timeout", type=float, default=argparse.SUPPRESS, help=argparse.SUPPRESS)
    common.add_argument("--yes", "-y", action="store_true", default=argparse.SUPPRESS, help=argparse.SUPPRESS)
    common.add_argument("--box", default=argparse.SUPPRESS, help=argparse.SUPPRESS)
    sub = p.add_subparsers(dest="command", metavar="command")

    def add(name, fn, help_, **kw):
        sp = sub.add_parser(name, help=help_, description=help_, parents=[common], **kw)
        sp.set_defaults(fn=fn)
        return sp

    def ch_arg(sp, default=None, help_=CH_HELP):
        sp.add_argument("channel", nargs="?" if default else None, default=default, help=help_)

    sp = add("status", cmd_status, "show the box, levels, playlists, session and overrides")
    sp.add_argument("--json", action="store_true", help="print the server's whole state as JSON")
    sp.add_argument("--full", action="store_true", help="also list every playlist item")
    add("watch", cmd_watch, "show live progress until Ctrl-C")
    add("stop", cmd_stop, "EMERGENCY STOP: every channel to 0, everything stopped, overrides cancelled (with --box, that box only)")
    add("backoff", cmd_backoff, "Backoff: every channel off for 60 s, then straight to base until the item ends (with --box, that box only)")
    add("defer", cmd_defer, "Defer: every channel a set amount from its current level for a set time, then 30 s back (see `holds`; --box for one box)")
    add("cooldown", cmd_cooldown, "Cooldown: every channel down to base for a set time, then 30 s back (see `holds`; --box for one box)")
    add("end-early", cmd_end_early, "end early whatever Backoff, Defer or Cooldown is holding, on every box")
    sp = add("holds", cmd_holds, "show or set what Defer and Cooldown do, and what is being held")
    side = sp.add_mutually_exclusive_group()
    side.add_argument("--below", type=int, help="Defer goes this far below the current level (0 to %d)" % MAX_DEFER_AMOUNT)
    side.add_argument("--above", type=int, help="Defer goes this far above it")
    sp.add_argument("--defer-time", help="how long a Defer lasts: 1 to %d seconds" % MAX_DEFER_SECS)
    sp.add_argument("--cooldown-time", help="how long a Cooldown lasts: %s" % ", ".join(map(str, COOLDOWN_SECS)))
    sp = add("detect", cmd_detect, "list the devices the apps report as connected, driven by this program or not (`--detect` does the same)")
    sp.add_argument("--json", action="store_true", help="print them as JSON")
    sp = add("boxes", cmd_boxes, "list the boxes: key, name, type, whether connected, the ID the app gave it, levels")
    sp.add_argument("--json", action="store_true", help="print them as JSON")
    sp = add("forget", cmd_forget, "remove a box that is not connected, with its playlists (a box is added when it connects to the app)")
    sp.add_argument("key", help="the box's key, such as box-2 (see `boxes`)")
    sp = add("rename", cmd_rename, "give a box a name, for example `rename box-2 Left leg`")
    sp.add_argument("key", help="the box's key, such as box-2 (see `boxes`)")
    sp.add_argument("name", nargs="+", help="the new name")

    sp = add("level", cmd_level, "set a channel's base level, or change it with +N or -N")
    ch_arg(sp)
    sp.add_argument("value", help="30 sets it; +5 or -5 changes it")
    sp.add_argument("--verify", type=float, default=VERIFY_SECS, metavar="SECONDS", help="how long to watch the level after changing it (default %(default)s); if it went above what you asked for, it is lowered back and the exit code is 1")
    sp.add_argument("--no-verify", action="store_true", help="return as soon as the level shows, without watching it")

    for name, fn, h in (("play", cmd_play, "start or resume playlists (needs the box)"), ("pause", cmd_pause, "pause playlists"), ("halt", cmd_halt, "stop playlists and return to the start"),
                        ("next", cmd_skip("next"), "skip to the next item"), ("prev", cmd_skip("prev"), "go to the previous item (or the start of this one)")):
        sp = add(name, fn, h)
        ch_arg(sp, default="both")

    sp = add("jump", cmd_jump, "play item N of a playlist")
    ch_arg(sp)
    sp.add_argument("position", type=int, help="item number, starting at 1")
    sp = add("mode", cmd_mode, "set the play order: once, loop or shuffle")
    ch_arg(sp)
    sp.add_argument("mode", choices=["once", "loop", "shuffle"])

    sp = add("playlist", cmd_playlist, "list a playlist's items")
    ch_arg(sp, default="both")
    sp = add("add", cmd_add, "add a waveform to a playlist")
    ch_arg(sp)
    sp.add_argument("waveform", help="id or name (see `waveforms`), for example TIDE or \"air waves\"")
    sp.add_argument("duration", help="how long it plays: 60, 90s, 5m, 1:30")
    sp.add_argument("--level", default="base", help="level relative to the base level: +6, -4 or base (default)")
    sp = add("remove", cmd_remove, "remove item N from a playlist")
    ch_arg(sp)
    sp.add_argument("position", type=int, help="item number, starting at 1")
    sp = add("move", cmd_move, "move item N to a new position")
    ch_arg(sp)
    sp.add_argument("position", type=int)
    sp.add_argument("to", type=int, help="the new position, starting at 1")
    sp = add("set", cmd_set, "change an item's duration and/or level")
    ch_arg(sp)
    sp.add_argument("position", type=int)
    sp.add_argument("--dur", help="new duration")
    sp.add_argument("--level", help="new level relative to the base level")
    sp = add("clear", cmd_clear, "empty a playlist")
    ch_arg(sp)
    add("waveforms", cmd_waveforms, "list the built-in waveforms")

    add("saved", cmd_saved, "list saved playlists, sessions and override presets")
    sp = add("save", cmd_save, "save a channel's playlist under a name")
    ch_arg(sp)
    sp.add_argument("name")
    sp = add("load", cmd_load, "load a saved playlist onto a channel (it stays stopped)")
    ch_arg(sp)
    sp.add_argument("name")
    sp = add("delete", cmd_delete, "delete a saved playlist, session or preset")
    sp.add_argument("kind", choices=["playlist", "session", "preset"])
    sp.add_argument("name")

    sp = add("session", cmd_session, "start, pause, stop, size, save, load or clear the session")
    sp.add_argument("action", choices=["status", "start", "pause", "stop", "length", "save", "load", "clear"])
    sp.add_argument("value", nargs="?", help="a length (30m, 1h, off) or a name")

    def ov_opts(sp):
        sp.add_argument("--wave", default="SHADE", help="waveform to play during it (default SHADE, a steady output)")
        sp.add_argument("--every", help="start again this often (for example 45s); the time between starts")
        sp.add_argument("--times", type=int, help="how many runs in all (default: until cancelled)")

    sp = add("override", cmd_override, "temporarily add to or remove from a channel's level")
    ch_arg(sp)
    sp.add_argument("change", help="+15 adds 15, -10 removes 10")
    sp.add_argument("duration", help="how long: 5, 5s, 1m")
    ov_opts(sp)
    sp = add("override-cancel", cmd_override_cancel, "cancel an override")
    ch_arg(sp, default="both")
    sp = add("preset", cmd_preset, "list, save or delete override presets")
    sp.add_argument("action", choices=["list", "save", "delete", "run"])
    sp.add_argument("name", nargs="?")
    sp.add_argument("channel", nargs="?", default=None, help="for save: A, B or both (default both); for run: overrides the preset's channel")
    sp.add_argument("change", nargs="?", default="+15")
    sp.add_argument("duration", nargs="?", default="5")
    ov_opts(sp)

    add("buttons", cmd_buttons, "list what the app's ten buttons do")
    sp = add("button", cmd_button, "set what one of the app's ten buttons does",
             epilog="actions: none | stop | toggle [ch] | next [ch] | prev [ch] | level <ch> <+N|-N> | override <preset> | cancel-override [ch] | session-toggle | session-stop")
    sp.add_argument("n", type=int, help="the button's number, 0 to 9")
    sp.add_argument("action", nargs="*", help="what it does, for example: level A +2")
    sp = add("max", cmd_max, "show or set the max intensity")
    sp.add_argument("value", nargs="?", type=int)
    sp = add("theme", cmd_theme, "set the page's theme")
    sp.add_argument("theme", choices=["system", "light", "dark"])
    sp = add("remote", cmd_remote, "show, or switch on or off, remote access: the pairing code gives the Tailscale address instead of the Wi-Fi one")
    sp.add_argument("mode", nargs="?", choices=["on", "off"])
    sp = add("prefs", cmd_prefs, "show or set the page preferences (theme, default item length)")
    sp.add_argument("--theme", choices=["system", "light", "dark"])
    sp.add_argument("--lib-dur", help="default duration for new items, for example 45s")
    # ---- Pawprints ----
    sp = add("paw", cmd_paw, "Pawprints, the wireless buttons: pair them, watch them, and make rules that turn a press, a shake or a tilt into commands (`paw --help`)",
             epilog="`paw` alone lists them. Rules start as a dry run and the switch is off every time the server starts: `paw arm on` switches them on.")
    pw = sp.add_subparsers(dest="paw_cmd", metavar="action")

    def padd(name, help_, **kw):
        q = pw.add_parser(name, help=help_, description=help_, parents=[common], **kw)
        return q

    def paw_arg(q, required=False):
        q.add_argument("pawprint", nargs=None if required else "?", help="its name or address, or a part of either (not needed when only one is saved)")

    q = padd("list", "the saved Pawprints, whether they are connected, and the state of the rules")
    q.add_argument("--json", action="store_true", help="print the Pawprints, rules and log as JSON")
    padd("scan", "look for Pawprints that are switched on and not saved (hold the button until the lights alternate white and blue)")
    q = padd("pair", "save a Pawprint that `scan` found; it then connects by itself whenever it is switched on")
    q.add_argument("address", help="its Bluetooth address, like 18:24:13:02:64:18")
    q = padd("connect", "connect to a saved Pawprint now")
    paw_arg(q)
    q.add_argument("--wait", type=float, default=20.0, help="seconds to wait for it to connect (default 20)")
    q = padd("disconnect", "disconnect it, and keep it disconnected until `connect`")
    paw_arg(q)
    q = padd("forget", "remove a saved Pawprint")
    paw_arg(q)
    q = padd("rename", "give a Pawprint a name, for example `paw rename \"Pawprint 1\" Left wrist`")
    paw_arg(q, required=True)
    q.add_argument("name", nargs="+")
    q = padd("auto", "whether a saved Pawprint connects by itself when it is switched on")
    paw_arg(q, required=True)
    q.add_argument("state", choices=["on", "off"])
    q = padd("identify", "flash its lights white for two seconds, to tell which one it is")
    paw_arg(q)
    q = padd("live", "print its live readings: button, movement, tilt angles and the voltage input, until Ctrl-C")
    paw_arg(q)
    q.add_argument("--seconds", type=float, default=0, help="stop after this long (default: until Ctrl-C)")
    q.add_argument("--every", type=float, default=0.25, help="print at most one line this often, in seconds (default 0.25)")
    q = padd("arm", "switch Pawprint rules on or off. They start off every time the server starts")
    q.add_argument("state", choices=["on", "off"])
    q = padd("limit", "show or set the most the Pawprints may add to a channel (0 to %d, saved; default 25)" % PAW_CAP_MAX)
    q.add_argument("value", nargs="?", type=int)
    q = padd("loss", "show or set what happens when the link to a Pawprint with rules drops: stop, keep or lower")
    q.add_argument("mode", nargs="?", choices=["stop", "keep", "lower"])
    q = padd("log", "what the Pawprints and their rules did")
    q.add_argument("-n", type=int, default=15, help="how many rows (default 15; the server keeps 60)")
    q = padd("rules", "list the rules, each in words")
    q.add_argument("--json", action="store_true", help="print them as JSON")
    q = padd("rule", "add, change, switch, try or delete a rule (`paw rule add --help` lists the --when and --do words)",
             formatter_class=argparse.RawDescriptionHelpFormatter, epilog=RULE_HELP)
    q.add_argument("action", choices=["add", "set", "show", "on", "off", "delete", "try"])
    q.add_argument("ref", nargs="?", help="add: the new rule's name; the others: its number (see `paw rules`)")
    q.add_argument("--name", dest="name_opt", help="set: a new name")
    q.add_argument("--from", dest="src", help="the Pawprint it listens to (default: the only one)")
    q.add_argument("--when", action="append", help="a trigger; give it more than once to combine them (see below)")
    q.add_argument("--any", action="store_true", help="the rule is on when ANY trigger holds (default: all of them)")
    q.add_argument("--all", dest="all_", action="store_true", help="set: back to ALL triggers")
    q.add_argument("--span", type=float, help="triggers have to hold together this many seconds (0 to 10)")
    q.add_argument("--combine", choices=["max", "avg"], help="for `follow` with several triggers: the largest reading or the average")
    q.add_argument("--do", help="what the console does (see below)")
    q.add_argument("--channel", help="the channel the action is for: A, B or both (default both)")
    q.add_argument("--cooldown", help="at most once every this many seconds (default none). Repeats that should stack need a short one")
    q.add_argument("--max", dest="max_times", type=int, help="no more than this many times (0 = no limit)")
    q.add_argument("--no-stack", dest="no_stack", action="store_true", help="a repeat does not add to the change (override, bump and ramp)")
    q.add_argument("--stack", action="store_true", help="set: a repeat adds to the change again")
    q.add_argument("--live", action="store_true", help="the rule acts (new rules are a dry run: they log what they would do)")
    q.add_argument("--dry", action="store_true", help="set: make it a dry run again")

    sp = add("raw", cmd_raw, "send any command as JSON, for example '{\"cmd\":\"play\",\"arg\":{\"ch\":\"A\"}}'")
    sp.add_argument("json")
    sp.add_argument("--json-out", action="store_true", help="print the state afterwards")
    add("manual", cmd_manual, "print the manual")
    return p


def main(argv=None):
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as e:
        return EXIT_OK if e.code in (0, None) else EXIT_USAGE
    if args.detect:
        if args.command:
            print("dgctl.py: --detect takes no command; to list devices as JSON use `detect --json`", file=sys.stderr)
            return EXIT_USAGE
        args.command, args.fn, args.json = "detect", cmd_detect, False
    if not args.command:
        parser.print_help()
        return EXIT_USAGE
    if args.command == "manual":
        return cmd_manual(None, args)
    if args.command == "preset":
        args.channel_given = args.channel is not None
        args.channel = args.channel or "both"
    if args.command in ("preset",) and args.action in ("save", "delete", "run") and not args.name:
        print("dgctl.py: error: give the preset a name", file=sys.stderr)
        return EXIT_USAGE
    try:
        con = Console(args.url, timeout=args.timeout, box=getattr(args, 'box', None))
    except Usage as e:
        print('dgctl.py: %s' % e, file=sys.stderr)
        return EXIT_USAGE
    except WSError as e:
        print("Cannot reach the server at %s: %s\nIs it running? Use --url if it is somewhere else." % (args.url, e), file=sys.stderr)
        return EXIT_NO_SERVER
    try:
        con.settle(0.15)
        try:
            for w in con.waveforms():
                _WAVE_NAMES[w["id"]] = w["name"]
        except Refused:
            pass
        return args.fn(con, args)
    except Usage as e:
        print("dgctl.py: %s" % e, file=sys.stderr)
        return EXIT_USAGE
    except Refused as e:
        print(str(e), file=sys.stderr)
        return EXIT_FAILED
    except WSError as e:
        print("Lost the connection to the server: %s" % e, file=sys.stderr)
        return EXIT_NO_SERVER
    except KeyboardInterrupt:
        return EXIT_FAILED
    finally:
        con.close()


if __name__ == "__main__":
    sys.exit(main())
