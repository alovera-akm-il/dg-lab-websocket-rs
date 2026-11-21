#!/usr/bin/env python3
"""dgctl: control the Coyote console from a terminal.

It talks to the running web server over the same WebSocket the web page uses, so it can do everything the page can.
It needs nothing but Python 3.8 or newer (the WebSocket client is built in).

    dgctl.py status
    dgctl.py level A 30
    dgctl.py add A TIDE 60 --level +6
    dgctl.py play
    dgctl.py stop
    dgctl.py --detect                   (the devices the apps report as connected)
    dgctl.py boxes                      (with more than one box; `--box box-2` says which one a command is for)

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

# The server's limits on durations, in seconds (src/model.rs).
MIN_ITEM, MAX_ITEM, MAX_OVERRIDE, MAX_SESSION = 5, 1800, 600, 8 * 3600

EXIT_OK, EXIT_FAILED, EXIT_USAGE, EXIT_NO_SERVER = 0, 1, 2, 3


class Usage(Exception):
    """The command line is wrong."""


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
        if m.get("t") == "state":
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
            else:
                for ch in ("A", "B"):
                    for k in ("index", "cursor", "order", "nextOrder", "pos", "status"):
                        if k in m["playlists"][ch]:
                            self.state["playlists"][ch][k] = m["playlists"][ch][k]
                    self.state["overrides"][ch] = m["overrides"][ch]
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
                    parts.append("%s: out %d%s %s%s" % (label, c["level"], " (%s)" % circuit_text(c) if circuit_text(c) and up else "", what if up else "not connected", " [override %+d]" % o["delta"] if o and o["phase"] == "active" else ""))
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


def cmd_stop(con, args):
    r = Result()
    if con.box_key not in (None, "all"):
        box = next(b for b in con.state["boxes"] if b["key"] == con.box_key)
        ok = r.done(con, "stopBox", {"box": con.box_key}, lambda s: _box_stopped(next(b for b in s["boxes"] if b["key"] == con.box_key)),
                    "Stopped %s. Its channels are at 0, its playlists are stopped and its overrides are cancelled. The other boxes carry on." % box["name"])
        return EXIT_OK if ok else EXIT_FAILED
    ok = r.done(con, "stopAll", {}, lambda s: s["session"]["status"] == "stopped" and all(_box_stopped(b) for b in (s.get("boxes") or [s])),
                "Stopped. Every channel is at 0, the session and playlists are stopped, and overrides are cancelled.")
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


def cmd_level(con, args):
    con.require_box("Setting a level")
    r = Result()
    relative = args.value.strip()[:1] in "+-" and len(args.value.strip()) > 1
    amount = parse_level(args.value)
    for ch in parse_channels(args.channel):
        before = con.base(ch)
        if relative:
            target = clamp(before + amount, 0, con.cap(ch))
            guard_raise(args, "Channel %s %+d" % (ch, amount), target - before)
            r.done(con, "bump", {"ch": ch, "delta": amount}, lambda s, ch=ch, t=target: s["channels"][ch]["base"] == t, "Channel %s base level %d, was %d." % (ch, target, before))
        else:
            if amount < 0:
                raise Usage("a level cannot be negative (use +5 or -5 to change it by an amount)")
            target = min(amount, con.cap(ch))
            guard_raise(args, "Channel %s to %d" % (ch, amount), target - before)
            note = " (channel %s is limited to %d, so that is as far as it goes)" % (ch, con.cap(ch)) if amount > con.cap(ch) else ""
            r.done(con, "intensity", {"ch": ch, "target": amount}, lambda s, ch=ch, t=target: s["channels"][ch]["base"] == t, "Channel %s base level %d, was %d.%s" % (ch, target, before, note))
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
# The command line
# ---------------------------------------------------------------------------------------------------------------------

CH_HELP = "A, B or both"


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
    sp = add("prefs", cmd_prefs, "show or set the page preferences (theme, default item length)")
    sp.add_argument("--theme", choices=["system", "light", "dark"])
    sp.add_argument("--lib-dur", help="default duration for new items, for example 45s")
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
