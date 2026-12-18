#!/usr/bin/env python3
"""Tests for dgctl.py. They need no server and no box: a small fake console runs inside the test.

    python3 scripts/test_dgctl.py
"""
import base64
import contextlib
import hashlib
import io
import json
import os
import socket
import struct
import sys
import threading
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import dgctl  # noqa: E402

WAVES = [
    {"id": "TIDE", "name": "Tide", "frames": [[10, 10, 10, 10, 0, 0, 0, 0]] * 10},
    {"id": "AIR_WAVES", "name": "Air Waves", "frames": [[10, 10, 10, 10, 0, 0, 0, 0]] * 13},
    {"id": "SHADE", "name": "Shade", "frames": [[10, 10, 10, 10, 50, 50, 50, 50]] * 2},
    {"id": "RHYTHM", "name": "Rhythm", "frames": [[10, 10, 10, 10, 0, 0, 0, 0]] * 13},
    {"id": "RHYTHM_2", "name": "Rhythm 2", "frames": [[10, 10, 10, 10, 0, 0, 0, 0]] * 13},
]


def playlist(items=None):
    return {"name": None, "dirty": False, "held": False, "mode": "loop", "status": "stopped", "index": 0, "cursor": 0,
            "order": [], "nextOrder": [], "pos": 0, "items": items or []}


def make_state(link="ready"):
    return {
        "link": link, "device": {"name": "Coyote 3.0", "slotId": "slot-0", "battery": 80},
        "app": {"clientId": "x", "ping": {"ms": 24, "avg": 28, "max": 61, "silent": None}},
        "buttons": [None] * 10, "phone": {"press": None},
        "remote": {"supported": True, "on": False, "active": False, "host": None, "page": None, "note": None},
        "limits": {"ceiling": 200, "hardware": 200}, "prefs": {"theme": "system", "libDur": 30, "ovForm": {}},
        "channels": {c: {"base": 0, "level": 0, "target": 0, "circuit": None, "cap": 200, "limit": None, "hold": None, "atBase": False, "deferTo": 0} for c in "AB"},
        "holdSettings": {"dir": "below", "amount": 20, "dur": 60, "cool": 90},
        "saved": {"playlists": [], "sessions": [], "overrides": []},
        "session": {"name": None, "dirty": False, "length": 1800, "status": "stopped", "elapsed": 0},
        "playlists": {"A": playlist(), "B": playlist()},
        "overrides": {"A": None, "B": None},
        "config": {"dir": "/x", "library": []},
    }


A1, A2 = "18:24:13:02:64:18", "18:24:13:02:60:87"


def make_paw():
    """What the server sends about Pawprints: one saved and connected, and a rule."""
    return {"t": "pawprints", "backend": "simulator", "note": None, "armed": False, "cap": 25, "onLoss": "stop", "console": True,
            "scan": {"running": False, "found": []},
            "pawprints": [{"id": A1, "name": "Main Paw", "model": "47L120300", "auto": True, "status": "connected", "battery": 100, "rssi": None, "reports": 120, "missed": 0, "seenAgo": 0, "error": None}],
            "rules": [], "log": []}


FOUND = [{"addr": A2, "rssi": -62}, {"addr": A1, "rssi": -70}]


def make_multi_state():
    """Two boxes: the first is also the top-level state, as the server sends it."""
    s = make_state()
    first = {"key": "box-1", "name": "Box 1", "type": "COYOTE_030", "label": "Coyote 3.0", "connected": True, "ids": ["IDzSTKAL"], "app": "x",
             "device": s["device"], "channels": s["channels"], "playlists": s["playlists"], "overrides": s["overrides"]}
    second = {"key": "box-2", "name": "Box 2", "type": "COYOTE_020", "label": "Coyote 2.0", "connected": True, "ids": ["VPHsTkik"], "app": "x",
              "device": {"name": "Coyote 2.0", "slotId": "VPHsTkik", "battery": 64},
              "channels": {c: {"base": 0, "level": 0, "target": 0, "circuit": None, "cap": 120, "limit": None, "hold": None, "atBase": False, "deferTo": 0} for c in "AB"},
              "playlists": {"A": playlist(), "B": playlist()}, "overrides": {"A": None, "B": None}}
    s["boxes"] = [first, second]
    s["devices"] = [
        {"app": "x", "slotId": "IDzSTKAL", "name": "COYOTE", "type": "COYOTE_030", "label": "Coyote 3.0", "box": "box-1", "battery": 82},
        {"app": "x", "slotId": "VPHsTkik", "name": "COYOTE", "type": "COYOTE_020", "label": "Coyote 2.0", "box": "box-2", "battery": None},
        {"app": "y", "slotId": "OPo1", "name": "Opossum", "type": "OVC_1", "label": None, "box": None, "battery": 50},
    ]
    return s


def make_hold(kind, **kw):
    """A held channel, as the server reports it."""
    h = {"kind": kind, "phase": "hold", "free": False, "elapsed": 0, "left": {"backoff": 60, "defer": 60, "cooldown": 90}[kind],
         "endIn": 10 if kind == "backoff" else 0, "then": "base" if kind == "backoff" else "climb", "canEnd": kind != "backoff",
         "output": 0, "from": 0, "to": 0}
    h.update(kw)
    return h


# ---------------------------------------------------------------------------------------------------------------------
# A fake console: the HTTP waveform list, and a WebSocket that holds a state and applies a few commands to it.
# ---------------------------------------------------------------------------------------------------------------------

def frame(opcode, payload, fin=True, chunks=None):
    n = len(payload)
    head = bytes([(0x80 if fin else 0) | opcode])
    head += bytes([n]) if n < 126 else (bytes([126]) + struct.pack(">H", n) if n < 65536 else bytes([127]) + struct.pack(">Q", n))
    return head + payload


dgctl.VERIFY_SECS = 0.3   # the real default is longer; the tests do not need to wait for it


class FakeConsole:
    def __init__(self, link="ready", chunked=False, ping=False, pad=0, multi=False, paw=True):
        self.state = make_multi_state() if multi else make_state(link)
        self.paw = make_paw() if paw else None
        self.pending_scan = False
        self.next_rule = 1
        self.late_extra = 0         # a server that steps a level up again a moment after it was set (the bug being guarded against)
        self.received = []          # commands the client sent, as {"cmd","arg"}
        self.chunked, self.ping, self.pad = chunked, ping, pad
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(5)
        self.port = self.sock.getsockname()[1]
        self.url = "http://127.0.0.1:%d" % self.port
        self.stop = False
        threading.Thread(target=self.serve, daemon=True).start()

    def close(self):
        self.stop = True
        self.sock.close()

    def serve(self):
        while not self.stop:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self.handle, args=(conn,), daemon=True).start()

    def handle(self, conn):
        try:
            buf = b""
            while b"\r\n\r\n" not in buf:
                buf += conn.recv(4096)
            head = buf.split(b"\r\n\r\n")[0].decode()
            buf = buf.split(b"\r\n\r\n", 1)[1]
            lines = head.split("\r\n")
            if "/ui/ws" not in lines[0]:
                body = json.dumps(WAVES).encode()
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: %d\r\nConnection: close\r\n\r\n" % len(body) + body)
                conn.close()
                return
            key = next(l.split(":", 1)[1].strip() for l in lines if l.lower().startswith("sec-websocket-key"))
            accept = base64.b64encode(hashlib.sha1((key + dgctl.WS_GUID).encode()).digest()).decode()
            conn.sendall(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: %s\r\n\r\n" % accept).encode())
            if self.ping:
                conn.sendall(frame(0x9, b"hi"))
            self.push(conn)
            while True:
                while True:
                    got = self.take(buf)
                    if got is None:
                        break
                    op, payload, buf = got
                    if op == 0x8:
                        return
                    if op == 0x1:
                        msg = json.loads(payload)
                        self.received.append(msg)
                        self.apply(msg["cmd"], msg["arg"])
                        self.push(conn)
                        if self.late_extra and msg["cmd"] in ("bump", "intensity"):
                            self.after_step(conn, msg["arg"]["ch"])
                        if self.pending_scan:
                            self.pending_scan = False
                            self.paw["scan"] = {"running": False, "found": FOUND}
                            self.push(conn)
                data = conn.recv(4096)
                if not data:
                    return
                buf += data
        except OSError:
            pass
        finally:
            conn.close()

    def after_step(self, conn, ch):
        def again():
            time.sleep(0.1)
            c = self.state["channels"][ch]
            c["base"] = min(c["cap"], c["base"] + self.late_extra)
            try:
                self.push(conn)
            except OSError:
                pass
        threading.Thread(target=again, daemon=True).start()

    @staticmethod
    def take(buf):
        if len(buf) < 2:
            return None
        n, pos = buf[1] & 0x7F, 2
        if n == 126:
            if len(buf) < 4:
                return None
            n, pos = struct.unpack(">H", buf[2:4])[0], 4
        if len(buf) < pos + 4 + n:
            return None
        mask = buf[pos:pos + 4]
        payload = bytes(b ^ mask[i % 4] for i, b in enumerate(buf[pos + 4:pos + 4 + n]))
        return buf[0] & 0x0F, payload, buf[pos + 4 + n:]

    def push(self, conn):
        st = dict(self.state)
        msg = {"t": "state", "state": st}
        if self.pad:
            msg["pad"] = "x" * self.pad
        data = frame(0x1, json.dumps(msg).encode())
        if self.paw is not None:
            data += frame(0x1, json.dumps(self.paw).encode())
        if self.chunked:
            for i in range(0, len(data), 7):
                conn.sendall(data[i:i + 7])
        else:
            conn.sendall(data)

    def target(self, arg):
        """The box a command is for: the one it names, else the first (the top level, when the server knows of one box)."""
        boxes = self.state.get("boxes")
        if not boxes:
            return self.state
        return next((b for b in boxes if b["key"] == arg.get("box")), boxes[0])

    def log(self, kind, text):
        self.paw["log"].insert(0, {"at": 1700000000 + len(self.paw["log"]), "kind": kind, "text": text})

    def apply_paw(self, cmd, arg):
        p = self.paw
        dev = lambda: next((d for d in p["pawprints"] if d["id"] == arg.get("id")), None)
        if cmd == "pawScan":
            p["scan"] = {"running": True, "found": []}
            self.pending_scan = True
        elif cmd == "pawPair":
            if not any(d["id"] == arg["addr"] for d in p["pawprints"]):
                p["pawprints"].append({"id": arg["addr"], "name": "Pawprint %d" % (len(p["pawprints"]) + 1), "model": "47L120300", "auto": True, "status": "connecting", "battery": None, "rssi": None, "reports": 0, "missed": 0, "seenAgo": None, "error": None})
        elif cmd == "pawConnect":
            dev()["status"] = "connected"
        elif cmd == "pawDisconnect":
            dev()["status"] = "seen"
        elif cmd == "pawForget":
            p["pawprints"] = [d for d in p["pawprints"] if d["id"] != arg["id"]]
        elif cmd == "pawRename":
            dev()["name"] = arg["name"][:40]
        elif cmd == "pawAuto":
            dev()["auto"] = arg["on"]
        elif cmd == "pawArm":
            p["armed"] = arg["on"]
        elif cmd == "pawCap":
            p["cap"] = max(0, min(100, arg["value"]))
        elif cmd == "pawLoss":
            p["onLoss"] = arg["mode"]
        elif cmd == "pawRuleSave":
            r = dict(arg["rule"])
            if not p["pawprints"]:
                return self.log("blocked", "The rule was not saved: there is no paired Pawprint for it to listen to")
            if not r["when"]["conds"]:
                return self.log("blocked", "The rule was not saved: a rule needs between one and six conditions")
            old = next((x for x in p["rules"] if x["id"] == r.get("id") and r.get("id")), None)
            if old:
                r["on"], r["rt"] = old["on"], old["rt"]
                p["rules"][p["rules"].index(old)] = r
            else:
                r["id"], r["rt"] = self.next_rule, {"active": False, "fired": 0, "lastAgo": None, "stack": None}
                self.next_rule += 1
                r["on"] = True
                p["rules"].append(r)
        elif cmd == "pawRuleToggle":
            next(x for x in p["rules"] if x["id"] == arg["id"])["on"] = arg["on"]
        elif cmd == "pawRuleDelete":
            p["rules"] = [x for x in p["rules"] if x["id"] != arg["id"]]
        elif cmd == "pawRuleTry":
            r = next(x for x in p["rules"] if x["id"] == arg["id"])
            self.log("dry", "%s: would do it (tried as a dry run, nothing sent)" % r["name"])

    def apply(self, cmd, arg):
        if cmd.startswith("paw") and self.paw is not None:
            return self.apply_paw(cmd, arg)
        s = self.target(arg)
        if cmd == "holdPress":
            rank = {"defer": 1, "cooldown": 2, "backoff": 3}
            boxes = self.state.get("boxes") or [self.state]
            for b in (boxes if arg.get("box") == "all" else [s]):
                for c in b["channels"].values():
                    if b.get("connected", True) and not (c["hold"] and rank[c["hold"]["kind"]] > rank[arg["kind"]]):
                        c["hold"] = make_hold(arg["kind"])
        elif cmd == "holdEnd":
            for b in (self.state.get("boxes") or [self.state]):
                for c in b["channels"].values():
                    h = c["hold"]
                    if h and h["canEnd"] and h["kind"] == "backoff":
                        c["hold"], c["level"] = None, c["base"]
                    elif h and h["canEnd"]:
                        h.update(phase="ramp", canEnd=False, then="level")
        elif cmd == "setHolds":
            self.state["holdSettings"].update(arg)
        elif cmd == "stopBox":
            for c in "AB":
                s["channels"][c]["base"] = 0
                s["playlists"][c]["status"] = "stopped"
                s["overrides"][c] = None
        elif cmd == "saveSession":
            boxes = self.state.get("boxes") or [self.state]
            ch = lambda b, c: {"mode": b["playlists"][c]["mode"], "items": list(b["playlists"][c]["items"]), "base": b["channels"][c]["base"]}
            entry = {"name": arg["name"], "length": self.state["session"]["length"], "box": boxes[0].get("key"), "A": ch(boxes[0], "A"), "B": ch(boxes[0], "B"),
                     "boxes": [{"key": b["key"], "name": b["name"], "A": ch(b, "A"), "B": ch(b, "B")} for b in boxes[1:]]}
            self.state["saved"]["sessions"] = [x for x in self.state["saved"]["sessions"] if x["name"] != arg["name"]] + [entry]
            self.state["session"]["name"], self.state["session"]["dirty"] = arg["name"], False
        elif cmd == "loadSession":
            sv = next(x for x in self.state["saved"]["sessions"] if x["name"] == arg["name"])
            boxes = self.state.get("boxes") or [self.state]
            for b, sb in [(boxes[0], sv)] + [(next(x for x in boxes if x["key"] == y["key"]), y) for y in sv.get("boxes") or []]:
                for c in "AB":
                    b["playlists"][c]["items"] = list(sb[c]["items"])
                    if sb[c].get("base") is not None and b.get("connected", True):
                        b["channels"][c]["base"] = min(sb[c]["base"], b["channels"][c]["cap"])
            self.state["session"].update(name=arg["name"], status="stopped", length=sv["length"], dirty=False)
        elif cmd == "clearSession":
            for b in (self.state.get("boxes") or [self.state]):
                for c in "AB":
                    b["playlists"][c]["items"] = []
                    b["playlists"][c]["status"] = "stopped"
                    b["overrides"][c] = None
            self.state["session"].update(name=None, status="stopped", dirty=False)
        elif cmd == "forgetBox":
            self.state["boxes"] = [b for b in self.state["boxes"] if b["key"] != arg["box"]]
        elif cmd == "renameBox":
            s["name"] = arg["name"]
        elif cmd == "bump":
            ch = s["channels"][arg["ch"]]
            ch["base"] = max(0, min(ch["cap"], ch["base"] + arg["delta"]))
        elif cmd == "intensity":
            s["channels"][arg["ch"]]["base"] = max(0, min(s["channels"][arg["ch"]]["cap"], arg["target"]))
        elif cmd == "stopAll":
            for b in (self.state.get("boxes") or [self.state]):
                for c in "AB":
                    b["channels"][c]["base"] = 0
                    b["playlists"][c]["status"] = "stopped"
        elif cmd == "add":
            for c in ("AB" if arg["ch"] == "AB" else arg["ch"]):
                n = len(s["playlists"][c]["items"])
                s["playlists"][c]["items"].append({"id": "i%d" % n, "wf": arg["wf"], "dur": arg["dur"], "level": arg["level"]})
        elif cmd == "play":
            for c in ("AB" if arg["ch"] == "AB" else arg["ch"]):
                s["playlists"][c]["status"] = "playing"
        elif cmd == "setButton":
            self.state["buttons"][arg["n"]] = arg["action"]
        elif cmd == "setCeiling":
            self.state["limits"]["ceiling"] = arg["value"]
        elif cmd == "setRemote":
            r = self.state["remote"]
            found = getattr(self, "serve_entry", True)
            r["on"] = arg["on"]
            r["active"] = arg["on"] and found
            r["host"] = "veda-terminal.ermine-fiordland.ts.net:4000" if r["active"] else None
            r["page"] = "https://veda-terminal.ermine-fiordland.ts.net:4000/" if r["active"] else None
            r["note"] = "No Tailscale Serve entry forwards to this console (port 4000)." if arg["on"] and not found else None
        elif cmd == "override":
            for c in ("AB" if arg["ch"] == "AB" else arg["ch"]):
                s["overrides"][c] = {"wf": arg["wf"], "delta": arg["delta"], "dur": arg["dur"], "every": arg["every"], "times": arg["times"], "runIndex": 0, "phase": "active", "elapsed": 0, "nextIn": 0}


def run(argv, console):
    """Runs dgctl against the fake console. Returns (exit code, stdout, stderr)."""
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = dgctl.main(["--url", console.url, "--timeout", "1"] + argv)
    return code, out.getvalue(), err.getvalue()


# ---------------------------------------------------------------------------------------------------------------------


class Parsing(unittest.TestCase):
    def test_durations(self):
        for text, secs in (("90", 90), ("90s", 90), ("5m", 300), ("1h30m", 5400), ("1:30", 90), ("1:02:03", 3723), ("2m30s", 150), ("off", 0), ("0", 0)):
            self.assertEqual(dgctl.parse_duration(text), secs, text)

    def test_bad_durations(self):
        for text in ("", "abc", "1:x", "5x", "1:2:3:4", "m"):
            with self.assertRaises(dgctl.Usage, msg=text):
                dgctl.parse_duration(text)

    def test_levels(self):
        self.assertEqual(dgctl.parse_level("+6"), 6)
        self.assertEqual(dgctl.parse_level("-4"), -4)
        self.assertEqual(dgctl.parse_level("base"), 0)
        with self.assertRaises(dgctl.Usage):
            dgctl.parse_level("lots")

    def test_channels(self):
        self.assertEqual(dgctl.parse_channels("a"), ["A"])
        self.assertEqual(dgctl.parse_channels("both"), ["A", "B"])
        self.assertEqual(dgctl.chsel(["A", "B"]), "AB")
        with self.assertRaises(dgctl.Usage):
            dgctl.parse_channels("C")
        with self.assertRaises(dgctl.Usage):
            dgctl.one_channel("both")

    def test_waveform_names(self):
        self.assertEqual(dgctl.resolve_waveform(WAVES, "tide")["id"], "TIDE")
        self.assertEqual(dgctl.resolve_waveform(WAVES, "air waves")["id"], "AIR_WAVES")
        self.assertEqual(dgctl.resolve_waveform(WAVES, "AIR_WAVES")["id"], "AIR_WAVES")
        self.assertEqual(dgctl.resolve_waveform(WAVES, "air")["id"], "AIR_WAVES")       # a unique start
        self.assertEqual(dgctl.resolve_waveform(WAVES, "rhythm")["id"], "RHYTHM")       # an exact name beats a longer one
        with self.assertRaises(dgctl.Usage):
            dgctl.resolve_waveform(WAVES, "xyz")
        with self.assertRaises(dgctl.Usage):
            dgctl.resolve_waveform(WAVES, "r")                                         # Rhythm, Rhythm 2

    def test_time_text(self):
        self.assertEqual(dgctl.fmt_time(75), "1:15")
        self.assertEqual(dgctl.fmt_time(3725), "1:02:05")
        self.assertEqual(dgctl.fmt_len(0), "until stopped")


class Client(unittest.TestCase):
    def test_frames_in_tiny_pieces(self):
        c = FakeConsole(chunked=True)
        self.addCleanup(c.close)
        code, out, _ = run(["status"], c)
        self.assertEqual(code, 0)
        self.assertIn("Coyote 3.0, ready", out)

    def test_big_messages(self):
        c = FakeConsole(pad=100000)
        self.addCleanup(c.close)
        self.assertEqual(run(["status"], c)[0], 0)

    def test_ping_is_answered(self):
        c = FakeConsole(ping=True)
        self.addCleanup(c.close)
        self.assertEqual(run(["status"], c)[0], 0)

    def test_server_down(self):
        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
        s.close()
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = dgctl.main(["--url", "http://127.0.0.1:%d" % port, "status"])
        self.assertEqual(code, dgctl.EXIT_NO_SERVER)
        self.assertIn("Cannot reach the server", err.getvalue())


class Commands(unittest.TestCase):
    def setUp(self):
        self.c = FakeConsole()
        self.addCleanup(self.c.close)

    def sent(self):
        return self.c.received

    def test_level_absolute_and_relative(self):
        self.assertEqual(run(["level", "A", "20"], self.c)[0], 0)
        code, out, _ = run(["level", "A", "+5"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("base level 25, was 20", out)
        self.assertEqual([m["cmd"] for m in self.sent()], ["intensity", "bump"])
        self.assertEqual(self.sent()[1]["arg"], {"ch": "A", "delta": 5})

    def test_a_level_that_climbs_again_after_it_showed_is_lowered_back(self):
        self.c.late_extra = 50                     # set 50, and a moment later the server has added 50 more
        code, out, err = run(["level", "A", "50", "--yes"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("settled at 100, above the 50 you asked for", err)
        self.assertIn("is back at 50", out)
        self.assertEqual(self.c.state["channels"]["A"]["base"], 50)
        self.assertEqual([m["arg"] for m in self.sent() if m["cmd"] == "intensity"], [{"ch": "A", "target": 50}, {"ch": "A", "target": 50}])

    def test_a_relative_change_that_doubles_is_lowered_to_what_was_asked(self):
        self.c.state["channels"]["A"]["base"] = 15
        self.c.late_extra = 5
        code, _, err = run(["level", "A", "+5"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("settled at 25, above the 20", err)
        self.assertEqual(self.c.state["channels"]["A"]["base"], 20)

    def test_the_safety_net_only_ever_lowers(self):
        self.c.state["channels"]["A"]["base"] = 20
        self.c.late_extra = -10                    # something turns it down after the change: say so, do not push it back up
        code, out, _ = run(["level", "A", "30"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("below the 30", out)
        self.assertEqual([m["cmd"] for m in self.sent()], ["intensity"])

    def test_a_level_that_stays_put_prints_nothing_extra_and_no_verify_skips_the_watch(self):
        code, out, err = run(["level", "A", "20"], self.c)
        self.assertEqual((code, err), (0, ""))
        self.assertEqual(out.strip().splitlines(), ["Channel A base level 20, was 0."])
        self.c.late_extra = 50
        code, _, err = run(["level", "A", "30", "--no-verify"], self.c)
        self.assertEqual((code, err), (0, ""))

    def test_both_channels_are_watched_together(self):
        self.c.late_extra = 10
        code, _, err = run(["level", "both", "10"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("Channel A settled at 20", err)
        self.assertIn("Channel B settled at 20", err)
        self.assertEqual([self.c.state["channels"][c]["base"] for c in "AB"], [10, 10])

    def test_big_raise_needs_yes_and_sends_nothing(self):
        code, _, err = run(["level", "A", "80"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("--yes", err)
        self.assertEqual(self.sent(), [])
        self.assertEqual(run(["level", "A", "80", "--yes"], self.c)[0], 0)
        self.assertEqual(self.c.state["channels"]["A"]["base"], 80)

    def test_lowering_never_needs_yes(self):
        self.c.state["channels"]["A"]["base"] = 150
        self.assertEqual(run(["level", "A", "10"], self.c)[0], 0)

    def test_level_over_max_is_clamped_and_said(self):
        self.c.state["limits"]["ceiling"] = 50
        self.c.state["channels"]["A"]["cap"] = 50    # the server's cap for a channel is the max or the app's limit, whichever is lower
        code, out, _ = run(["level", "A", "70", "--yes"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("limited to 50", out)

    def test_minus_is_a_relative_change(self):
        self.c.state["channels"]["A"]["base"] = 20
        self.assertEqual(run(["level", "A", "-5"], self.c)[0], 0)
        self.assertEqual(self.sent()[0]["cmd"], "bump")
        self.assertEqual(self.c.state["channels"]["A"]["base"], 15)

    def test_needs_box(self):
        self.c.state["link"] = "waiting"
        for argv in (["play"], ["level", "A", "5"], ["override", "A", "+5", "5"], ["session", "start"]):
            code, _, err = run(argv, self.c)
            self.assertEqual(code, dgctl.EXIT_FAILED, argv)
            self.assertIn("Nothing was sent", err)
        self.assertEqual(self.sent(), [])

    def test_stop_works_without_the_box(self):
        self.c.state["link"] = "waiting"
        self.c.state["channels"]["A"]["base"] = 30
        code, out, _ = run(["stop"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("Stopped", out)
        self.assertEqual(self.sent()[0]["cmd"], "stopAll")

    def test_add_play_and_playlist(self):
        self.assertEqual(run(["add", "A", "air", "1:30", "--level", "+4"], self.c)[0], 0)
        self.assertEqual(self.sent()[0]["arg"], {"ch": "A", "wf": "AIR_WAVES", "dur": 90, "level": 4})
        self.assertEqual(run(["play", "A"], self.c)[0], 0)
        code, out, _ = run(["playlist", "A"], self.c)
        self.assertIn("Air Waves", out)
        self.assertIn("level +4", out)

    def test_add_to_both_is_one_command(self):
        self.assertEqual(run(["add", "both", "tide", "60"], self.c)[0], 0)
        self.assertEqual(len(self.sent()), 1)
        self.assertEqual(self.sent()[0]["arg"]["ch"], "AB")

    def test_add_checks_before_sending(self):
        self.assertEqual(run(["add", "A", "tide", "2"], self.c)[0], dgctl.EXIT_USAGE)
        self.assertEqual(run(["add", "A", "tide", "2h"], self.c)[0], dgctl.EXIT_USAGE)
        self.assertEqual(run(["add", "A", "nope", "30"], self.c)[0], dgctl.EXIT_USAGE)
        self.assertEqual(self.sent(), [])

    def test_position_out_of_range(self):
        code, _, err = run(["jump", "A", "1"], self.c)
        self.assertEqual(code, dgctl.EXIT_USAGE)
        self.assertEqual(self.sent(), [])

    def test_unconfirmed_command_is_reported_as_failed(self):
        # a server that ignores a command: `mode` is not applied by the fake
        code, out, _ = run(["mode", "A", "shuffle"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("did not change", out)

    def test_override_guard_and_send(self):
        self.assertEqual(run(["override", "A", "+40", "5"], self.c)[0], dgctl.EXIT_FAILED)
        self.assertEqual(self.sent(), [])
        code, out, _ = run(["override", "A", "-10", "5", "--every", "30s", "--times", "3"], self.c)
        self.assertEqual(code, 0)
        self.assertEqual(self.sent()[0]["arg"], {"ch": "A", "delta": -10, "dur": 5, "wf": "SHADE", "every": 30, "times": 3})

    def test_override_rules(self):
        self.assertEqual(run(["override", "A", "+5", "5", "--every", "5"], self.c)[0], dgctl.EXIT_USAGE)   # every shorter than the run
        self.assertEqual(run(["override", "A", "+5", "5", "--times", "3"], self.c)[0], dgctl.EXIT_USAGE)    # times without every
        self.assertEqual(run(["override", "A", "+5", "20m"], self.c)[0], dgctl.EXIT_USAGE)                  # too long

    def test_max(self):
        code, out, _ = run(["max"], self.c)
        self.assertIn("200", out)
        self.assertEqual(run(["max", "120"], self.c)[0], 0)
        self.assertEqual(run(["max", "250"], self.c)[0], dgctl.EXIT_USAGE)

    def test_remote_shows_switches_on_and_off(self):
        code, out, _ = run(["remote"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("Remote access is off", out)
        code, out, _ = run(["remote", "on"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("pairing code gives veda-terminal.ermine-fiordland.ts.net:4000", out)
        self.assertEqual(self.sent()[-1], {"cmd": "setRemote", "arg": {"on": True}})
        code, out, _ = run(["remote", "off"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("Wi-Fi address", out)

    def test_remote_on_with_no_address_says_why_and_fails(self):
        self.c.serve_entry = False
        code, out, _ = run(["remote", "on"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("No Tailscale Serve entry", out)

    def test_remote_is_refused_when_the_server_does_not_offer_it(self):
        self.c.state["remote"]["supported"] = False
        code, _, err = run(["remote", "on"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertEqual(self.sent(), [])

    def test_load_unknown_name_lists_what_exists(self):
        self.c.state["saved"]["playlists"] = [{"name": "Evening", "mode": "loop", "items": []}]
        code, _, err = run(["load", "A", "nope"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("Evening", err)

    def test_raw(self):
        self.assertEqual(run(["raw", '{"cmd":"bump","arg":{"ch":"B","delta":2}}'], self.c)[0], 0)
        self.assertEqual(self.c.state["channels"]["B"]["base"], 2)
        self.assertEqual(run(["raw", "not json"], self.c)[0], dgctl.EXIT_USAGE)
        self.assertEqual(run(["raw", '{"arg":{}}'], self.c)[0], dgctl.EXIT_USAGE)

    def test_status_shows_each_channels_circuit(self):
        self.c.state["channels"]["A"]["circuit"] = 2
        self.c.state["channels"]["B"]["circuit"] = 1
        code, out, _ = run(["status"], self.c)
        self.assertIn("Channel A  base 0, output 0, circuit normal", out)
        self.assertIn("Channel B  base 0, output 0, circuit open circuit", out)

    def test_status_says_nothing_about_a_circuit_the_box_has_not_reported(self):
        code, out, _ = run(["status"], self.c)
        self.assertNotIn("circuit", out)

    def test_status_shows_what_the_app_says_about_each_channels_limits(self):
        self.c.state["channels"]["A"]["limit"] = {"cap": 100, "absolute": 100, "comfort": 80, "muted": False, "overheat": False}
        self.c.state["channels"]["B"]["limit"] = {"cap": 200, "absolute": 200, "comfort": 100, "muted": True, "overheat": True, "overheatPercent": 60}
        out = run(["status"], self.c)[1]
        self.assertIn("app limit 100 (comfort 80)", out)
        self.assertNotIn("app limit 200", out, "no limit to mention when it is the same as the max")
        self.assertIn("muted, overheated (held at 60%)", out)

    def test_battery_not_reported(self):
        self.c.state["device"]["battery"] = None
        self.assertIn("battery not reported", run(["status"], self.c)[1])

    def test_level_stops_at_the_apps_limit_for_that_channel(self):
        self.c.state["channels"]["A"]["cap"] = 100
        code, out, _ = run(["level", "A", "150", "--yes"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("channel A is limited to 100", out)
        self.assertEqual(self.c.state["channels"]["A"]["base"], 100)
        self.assertEqual(run(["level", "B", "150", "--yes"], self.c)[0], 0)
        self.assertEqual(self.c.state["channels"]["B"]["base"], 150)

    def test_status_shows_how_the_app_answers(self):
        self.assertIn("App       answers in 24 ms (average 28, slowest 61)", run(["status"], self.c)[1])
        self.c.state["app"]["ping"] = {"ms": None, "avg": None, "max": None, "silent": 9}
        self.assertIn("App       not responding for 9 s", run(["status"], self.c)[1])

    def test_phone_buttons_can_be_set_listed_and_cleared(self):
        self.assertEqual(run(["button", "1", "level", "A", "+2"], self.c)[0], 0)
        self.assertEqual(self.sent()[0], {"cmd": "setButton", "arg": {"n": 1, "action": {"do": "level", "ch": "A", "delta": 2}}})
        self.assertEqual(run(["button", "0", "stop"], self.c)[0], 0)
        self.assertEqual(run(["button", "2", "toggle"], self.c)[0], 0)
        self.assertEqual(self.c.state["buttons"][2], {"do": "toggle", "ch": "AB"}, "no channel means both")
        self.assertEqual(run(["button", "3", "next", "b"], self.c)[0], 0)
        code, out, _ = run(["buttons"], self.c)
        self.assertIn("0  stop everything", out)
        self.assertIn("1  channel A +2", out)
        self.assertIn("2  pause or resume both channels", out)
        self.assertEqual(run(["button", "1", "none"], self.c)[0], 0)
        self.assertIsNone(self.c.state["buttons"][1])

    def test_phone_button_checks_happen_before_anything_is_sent(self):
        for argv in (["button", "10", "stop"], ["button", "1", "level", "A", "+6"], ["button", "1", "level", "A", "0"], ["button", "1", "level", "A"],
                     ["button", "1", "explode"], ["button", "1", "stop", "now"], ["button", "1", "next", "C"]):
            self.assertEqual(run(argv, self.c)[0], dgctl.EXIT_USAGE, argv)
        self.assertEqual(self.sent(), [])

    def test_override_button_needs_a_saved_preset(self):
        code, _, err = run(["button", "4", "override", "Pulse"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("no override preset", err)
        self.c.state["saved"]["overrides"] = [{"name": "Pulse", "ch": "A", "delta": 8, "dur": 5, "wf": "SHADE", "every": 0, "times": 0}]
        self.assertEqual(run(["button", "4", "override", "pulse"], self.c)[0], 0)
        self.assertEqual(self.c.state["buttons"][4], {"do": "override", "preset": "Pulse"}, "the saved spelling is used")

    def test_status_json(self):
        code, out, _ = run(["status", "--json"], self.c)
        self.assertEqual(json.loads(out)["link"], "ready")

    def test_manual_prints(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = dgctl.main(["manual"])
        self.assertEqual(code, 0)
        self.assertIn("dgctl", out.getvalue())


class Coverage(unittest.TestCase):
    """Every command the page can send has a command here."""

    PAGE_COMMANDS = {
        "play", "pause", "halt", "next", "prev", "jump", "mode", "add", "remove", "move", "update", "clear", "save", "load",
        "saveSession", "loadSession", "saveOverride", "deleteSaved", "sessionStart", "sessionPause", "sessionStop",
        "sessionLength", "override", "cancelOverride", "intensity", "bump", "stopAll", "setCeiling", "setRemote", "setPrefs", "setButton",
        "pawScan", "pawPair", "pawConnect", "pawDisconnect", "pawForget", "pawRename", "pawAuto", "pawIdentify", "pawArm", "pawCap", "pawLoss",
        "pawRuleSave", "pawRuleDelete", "pawRuleToggle", "pawRuleTry", "holdPress", "holdEnd", "setHolds",
    }

    def test_every_page_command_is_reachable(self):
        with open(dgctl.__file__, encoding="utf-8") as f:
            src = f.read()
        for cmd in self.PAGE_COMMANDS:
            self.assertTrue('"%s"' % cmd in src, "dgctl.py never sends %s" % cmd)


class Holds(unittest.TestCase):
    """Backoff, Defer and Cooldown."""

    def setUp(self):
        self.c = FakeConsole()
        self.addCleanup(self.c.close)
        self.chans = self.c.state["channels"]

    def sent(self):
        return [(m["cmd"], m["arg"]) for m in self.c.received]

    def test_each_button_holds_every_channel(self):
        for command, said in (("defer", "for 1:00, then 30 s back"), ("cooldown", "down to base for 90 s"), ("backoff", "off for 60 s")):
            code, out, err = run([command], self.c)
            self.assertEqual(code, 0, err)
            self.assertIn(said, out)
            self.assertEqual(self.sent()[-1], ("holdPress", {"kind": command, "box": "all"}))
        self.assertEqual({c["hold"]["kind"] for c in self.chans.values()}, {"backoff"})

    def test_a_weaker_button_cannot_replace_a_stronger_one(self):
        self.chans["A"]["hold"], self.chans["B"]["hold"] = make_hold("backoff"), make_hold("backoff")
        code, _, err = run(["defer"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("cannot replace Backoff", err)
        self.assertEqual(self.sent(), [])
        self.chans["B"]["hold"] = None
        code, out, _ = run(["cooldown"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("Left as it was: channel A is held by Backoff", out)

    def test_a_button_needs_a_connected_box(self):
        c = FakeConsole(link="waiting")
        self.addCleanup(c.close)
        code, _, err = run(["backoff"], c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("needs a connected box", err)
        self.assertEqual(c.received, [])

    def test_box_holds_that_box_only(self):
        c = FakeConsole(multi=True)
        self.addCleanup(c.close)
        self.assertEqual(run(["--box", "box-2", "backoff"], c)[0], 0)
        self.assertEqual(c.received[-1]["arg"], {"kind": "backoff", "box": "box-2"})
        self.assertIsNone(c.state["boxes"][0]["channels"]["A"]["hold"])
        self.assertEqual(c.state["boxes"][1]["channels"]["A"]["hold"]["kind"], "backoff")
        # a connected second box is enough when the first is not
        c.state["boxes"][0]["connected"] = False
        for ch in c.state["boxes"][1]["channels"].values():
            ch["hold"] = None
        self.assertEqual(run(["cooldown"], c)[0], 0)

    def test_nothing_raises_a_held_channel_and_lowering_still_works(self):
        self.chans["A"].update(base=40, level=0, hold=make_hold("backoff", left=42))
        for argv in (["level", "A", "+5"], ["level", "A", "45"], ["override", "A", "+5", "8"], ["override", "both", "-5", "8"]):
            code, _, err = run(argv, self.c)
            self.assertEqual(code, dgctl.EXIT_FAILED, argv)
            self.assertIn("held by Backoff (0:42 left)", err)
        self.assertEqual(self.sent(), [])
        self.assertEqual(run(["level", "A", "-5"], self.c)[0], 0)
        self.assertEqual(run(["level", "B", "+5"], self.c)[0], 0)

    def test_defer_above_is_a_raise_and_a_big_one_needs_yes(self):
        self.c.state["holdSettings"]["dir"] = "above"
        self.chans["A"].update(level=10, deferTo=60)
        code, _, err = run(["defer"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("--yes", err)
        self.assertEqual(self.sent(), [])
        self.assertEqual(run(["defer", "--yes"], self.c)[0], 0)

    def test_end_early(self):
        code, _, err = run(["end-early"], self.c)
        self.assertIn("nothing is held", err)
        self.chans["A"]["hold"] = make_hold("backoff", endIn=7)
        code, _, err = run(["end-early"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("can be ended in 0:07", err)
        self.assertEqual(self.sent(), [])
        self.chans["A"]["hold"] = make_hold("cooldown")
        code, out, _ = run(["end-early"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("climbing back over 30 s", out)
        code, _, err = run(["end-early"], self.c)
        self.assertIn("already on its way back", err)

    def test_ending_a_backoff_that_jumps_a_long_way_needs_yes(self):
        self.chans["A"].update(base=50, level=0, hold=make_hold("backoff", canEnd=True, endIn=0))
        code, _, err = run(["end-early"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("--yes", err)
        self.assertEqual(self.sent(), [])
        code, out, _ = run(["end-early", "--yes"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("straight to base", out)

    def test_holds_shows_and_sets_the_settings(self):
        code, out, _ = run(["holds"], self.c)
        self.assertIn("Defer 20 below the current level for 1:00; Cooldown 90 s at base", out)
        self.assertEqual(self.sent(), [])
        code, out, _ = run(["holds", "--above", "5", "--defer-time", "90", "--cooldown-time", "2m"], self.c)
        self.assertEqual(code, 0)
        self.assertEqual(self.sent(), [("setHolds", {"dir": "above", "amount": 5, "dur": 90, "cool": 120})])
        self.assertIn("Defer 5 above the current level for 1:30; Cooldown 120 s", out)

    def test_settings_out_of_range_are_refused_before_sending(self):
        for argv in (["--below", "51"], ["--defer-time", "3m"], ["--cooldown-time", "100"], ["--below", "5", "--above", "5"]):
            self.assertEqual(run(["holds"] + argv, self.c)[0], dgctl.EXIT_USAGE, argv)
        self.assertEqual(self.sent(), [])

    def test_moving_a_running_defer_far_up_needs_yes(self):
        self.chans["A"]["hold"] = make_hold("defer")
        code, _, err = run(["holds", "--above", "20"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("--yes", err)
        self.assertEqual(self.sent(), [])
        self.assertEqual(run(["holds", "--above", "20", "--yes"], self.c)[0], 0)

    def test_status_shows_what_is_held_and_stop_says_a_backoff_keeps_counting(self):
        self.chans["A"]["hold"] = make_hold("backoff", left=42)
        self.chans["B"]["hold"] = make_hold("defer", output=15, left=30)
        _, out, _ = run(["status"], self.c)
        self.assertIn("Backoff: off, 0:42 left, then straight to base", out)
        self.assertIn("Defer: at 15, 0:30 left, then 30 s back", out)
        _, out, _ = run(["stop"], self.c)
        self.assertIn("Backoff keeps counting on channel A: 0:42 left", out)


class SeveralBoxes(unittest.TestCase):
    def setUp(self):
        self.c = FakeConsole(multi=True)
        self.addCleanup(self.c.close)

    def test_status_lists_the_boxes_and_says_which_one_commands_act_on(self):
        code, out, _ = run(["status"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("box-1 \"Box 1\" (Coyote 3.0, connected)", out)
        self.assertIn("box-2 \"Box 2\" (Coyote 2.0, connected)", out)
        self.assertIn("Showing   box-1", out)
        code, out, _ = run(["--box", "box-2", "status"], self.c)
        self.assertIn("Showing   box-2", out)
        self.assertIn("Coyote 2.0, ready", out)

    def test_without_box_a_command_names_none_and_acts_on_the_first(self):
        self.assertEqual(run(["level", "A", "10"], self.c)[0], 0)
        self.assertEqual(self.c.received[0]["arg"], {"ch": "A", "target": 10})
        self.assertEqual(self.c.state["boxes"][0]["channels"]["A"]["base"], 10)

    def test_box_names_the_box_in_commands_and_the_checks_read_that_box(self):
        code, out, _ = run(["level", "A", "20", "--box", "box-2"], self.c)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.c.received[0]["arg"], {"ch": "A", "target": 20, "box": "box-2"})
        self.assertEqual(self.c.state["boxes"][1]["channels"]["A"]["base"], 20)
        self.assertEqual(self.c.state["boxes"][0]["channels"]["A"]["base"], 0)
        self.assertEqual(run(["--box", "box-2", "add", "A", "tide", "30"], self.c)[0], 0)
        self.assertEqual(self.c.state["boxes"][1]["playlists"]["A"]["items"][0]["wf"], "TIDE")
        self.assertEqual(self.c.state["boxes"][0]["playlists"]["A"]["items"], [])

    def test_the_cap_is_the_chosen_boxs(self):
        code, out, _ = run(["--box", "box-2", "level", "A", "150", "--yes"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("limited to 120", out)

    def test_an_unknown_box_is_refused_before_anything_is_sent(self):
        code, _, err = run(["--box", "box-9", "level", "A", "5"], self.c)
        self.assertEqual(code, dgctl.EXIT_USAGE)
        self.assertIn("box-1, box-2", err)
        self.assertEqual(self.c.received, [])

    def test_stop_everything_and_stop_one_box(self):
        self.c.state["boxes"][0]["channels"]["A"]["base"] = 30
        self.c.state["boxes"][1]["channels"]["A"]["base"] = 40
        code, out, _ = run(["stop", "--box", "box-2"], self.c)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.c.received[0], {"cmd": "stopBox", "arg": {"box": "box-2"}})
        self.assertEqual(self.c.state["boxes"][1]["channels"]["A"]["base"], 0)
        self.assertEqual(self.c.state["boxes"][0]["channels"]["A"]["base"], 30, "the other box carries on")
        code, out, _ = run(["stop"], self.c)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.c.received[1]["cmd"], "stopAll")
        self.assertEqual(self.c.state["boxes"][0]["channels"]["A"]["base"], 0)

    def test_boxes_lists_them_and_rename_changes_a_name(self):
        code, out, _ = run(["boxes"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("box-2", out)
        self.assertIn("ID VPHsTkik", out)
        code, out, _ = run(["rename", "box-2", "Left", "leg"], self.c)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.c.received[0], {"cmd": "renameBox", "arg": {"box": "box-2", "name": "Left leg"}})
        self.assertIn("Left leg", run(["boxes"], self.c)[1])
        self.assertEqual(run(["rename", "box-9", "x"], self.c)[0], dgctl.EXIT_USAGE)

    def test_a_server_that_knows_of_one_box_still_works(self):
        c = FakeConsole()
        self.addCleanup(c.close)
        self.assertEqual(run(["boxes"], c)[0], 0)
        self.assertIn("does not report boxes", run(["boxes"], c)[1])
        self.assertEqual(run(["--box", "box-1", "status"], c)[0], dgctl.EXIT_USAGE)


class Detect(unittest.TestCase):
    def test_detect_lists_every_connected_device_and_says_what_it_is(self):
        c = FakeConsole(multi=True)
        self.addCleanup(c.close)
        code, out, _ = run(["--detect"], c)
        self.assertEqual(code, 0)
        self.assertIn("3 devices connected through 2 apps", out)
        self.assertIn("box-1 Box 1", out)
        self.assertIn("Coyote 3.0", out)
        self.assertIn("ID VPHsTkik", out)
        self.assertIn("battery 82%", out)
        self.assertIn("battery not reported", out)
        self.assertIn("OVC_1, not driven by this program", out)
        self.assertEqual(c.received, [], "detecting sends nothing")

    def test_the_command_and_json_forms(self):
        c = FakeConsole(multi=True)
        self.addCleanup(c.close)
        self.assertEqual(run(["detect"], c)[0], 0)
        code, out, _ = run(["detect", "--json"], c)
        self.assertEqual(code, 0)
        self.assertEqual([d["slotId"] for d in json.loads(out)], ["IDzSTKAL", "VPHsTkik", "OPo1"])

    def test_nothing_connected_says_why_and_exits_1(self):
        c = FakeConsole(link="waiting", multi=False)
        self.addCleanup(c.close)
        code, out, _ = run(["--detect"], c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("no app is connected", out)
        c.state["link"] = "attached"
        code, out, _ = run(["--detect"], c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("no device is connected to it over Bluetooth", out)
        self.assertEqual(run(["detect", "--json"], c)[1].strip(), "[]")

    def test_a_server_that_does_not_list_devices_still_answers(self):
        c = FakeConsole()                 # one box, no `devices` or `boxes`
        self.addCleanup(c.close)
        code, out, _ = run(["--detect"], c)
        self.assertEqual(code, 0)
        self.assertIn("1 device connected through 1 app", out)

    def test_detect_with_a_command_is_refused(self):
        c = FakeConsole()
        self.addCleanup(c.close)
        code, _, err = run(["--detect", "status"], c)
        self.assertEqual(code, dgctl.EXIT_USAGE)
        self.assertIn("takes no command", err)


class Sessions(unittest.TestCase):
    def setUp(self):
        self.c = FakeConsole(multi=True)
        self.addCleanup(self.c.close)

    def test_a_session_keeps_every_boxs_levels_playlists_and_the_length(self):
        run(["--box", "box-1", "add", "A", "tide", "1m"], self.c)
        run(["--box", "box-2", "add", "B", "air", "30"], self.c)
        run(["--box", "box-1", "level", "A", "20"], self.c)
        run(["--box", "box-2", "level", "B", "15"], self.c)
        code, out, _ = run(["session", "save", "Evening"], self.c)
        self.assertEqual(code, 0, out)
        self.assertIn("base level, playlist and play order of every channel", out)
        saved = self.c.state["saved"]["sessions"][0]
        self.assertEqual((saved["A"]["base"], saved["boxes"][0]["B"]["base"]), (20, 15))
        code, out, _ = run(["saved"], self.c)
        self.assertIn("A 1 item at level 20", out)
        self.assertIn("Box 2: A 0 items at level 0, B 1 item at level 15", out)

    def test_loading_sets_the_levels_and_playlists_of_every_box(self):
        run(["--box", "box-1", "add", "A", "tide", "1m"], self.c)
        run(["--box", "box-2", "add", "B", "air", "30"], self.c)
        run(["--box", "box-2", "level", "B", "15"], self.c)
        run(["session", "save", "Evening"], self.c)
        run(["--box", "box-2", "level", "B", "0"], self.c)
        run(["--box", "box-2", "clear", "B"], self.c)
        code, out, _ = run(["session", "load", "evening"], self.c)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.c.state["boxes"][1]["channels"]["B"]["base"], 15)
        self.assertEqual(len(self.c.state["boxes"][1]["playlists"]["B"]["items"]), 1)
        self.assertIn("base levels, playlists and length are set", out)

    def test_a_load_that_raises_a_level_by_a_lot_needs_yes_and_sends_nothing(self):
        run(["--box", "box-1", "add", "A", "tide", "1m"], self.c)
        run(["level", "A", "60", "--yes"], self.c)
        run(["session", "save", "Strong"], self.c)
        run(["level", "A", "0"], self.c)
        self.c.received.clear()
        code, _, err = run(["session", "load", "Strong"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("--yes", err)
        self.assertIn("Box 1 channel A to 60", err)
        self.assertEqual(self.c.received, [])
        self.assertEqual(run(["session", "load", "Strong", "--yes"], self.c)[0], 0)
        self.assertEqual(self.c.state["boxes"][0]["channels"]["A"]["base"], 60)

    def test_a_session_without_levels_says_so_when_loaded_and_in_the_list(self):
        run(["--box", "box-1", "add", "A", "tide", "1m"], self.c)
        self.c.state["saved"]["sessions"].append({"name": "Old", "length": 600, "A": {"mode": "loop", "items": [{"wf": "TIDE", "dur": 60, "level": 0}]}, "B": {"mode": "loop", "items": []}})
        self.assertIn("no levels saved", run(["saved"], self.c)[1])
        code, out, _ = run(["session", "load", "Old"], self.c)
        self.assertEqual(code, 0, out)
        self.assertIn("holds no levels", out)
        self.assertIn("session save", out)

    def test_a_load_that_lowers_or_raises_a_little_needs_no_yes(self):
        run(["--box", "box-1", "add", "A", "tide", "1m"], self.c)
        run(["level", "A", "20"], self.c)
        run(["session", "save", "Small"], self.c)
        run(["level", "A", "0"], self.c)
        self.assertEqual(run(["session", "load", "Small"], self.c)[0], 0)

    def test_nothing_to_save_when_every_playlist_is_empty(self):
        code, _, err = run(["session", "save", "Empty"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("every playlist is empty", err)


class RemovingBoxes(unittest.TestCase):
    def setUp(self):
        self.c = FakeConsole(multi=True)
        self.addCleanup(self.c.close)

    def two_box_session(self):
        run(["--box", "box-1", "add", "A", "tide", "1m"], self.c)
        run(["--box", "box-2", "add", "B", "air", "30"], self.c)
        self.assertEqual(run(["session", "save", "Both"], self.c)[0], 0)
        run(["--box", "box-1", "clear", "A"], self.c)
        self.c.received.clear()

    def test_a_box_that_is_not_connected_can_be_forgotten(self):
        self.c.state["boxes"][1]["connected"] = False
        code, out, _ = run(["forget", "box-2"], self.c)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.c.received[0], {"cmd": "forgetBox", "arg": {"box": "box-2"}})
        self.assertEqual([b["key"] for b in self.c.state["boxes"]], ["box-1"])

    def test_a_connected_box_is_refused_before_anything_is_sent(self):
        code, _, err = run(["forget", "box-2"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("is connected", err)
        self.assertEqual(self.c.received, [])
        self.assertEqual(run(["forget", "box-9"], self.c)[0], dgctl.EXIT_USAGE)

    def test_a_session_using_two_boxes_is_refused_with_only_one_connected(self):
        self.two_box_session()
        self.c.state["boxes"][1]["connected"] = False
        code, _, err = run(["session", "load", "Both"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("uses 2 boxes (Box 1 and Box 2), and Box 2 is not connected", err)
        self.assertEqual(self.c.received, [], "nothing was sent")
        self.assertIn("cannot be loaded now: uses 2 boxes", run(["saved"], self.c)[1])
        self.c.state["boxes"][1]["connected"] = True
        self.assertEqual(run(["session", "load", "Both"], self.c)[0], 0)

    def test_a_session_using_one_box_loads_with_the_other_disconnected(self):
        run(["--box", "box-1", "add", "A", "tide", "1m"], self.c)
        run(["session", "save", "Solo"], self.c)
        self.c.state["boxes"][1]["connected"] = False
        self.assertEqual(run(["session", "load", "Solo"], self.c)[0], 0)

    def test_a_session_using_a_forgotten_box_is_refused(self):
        self.two_box_session()
        self.c.state["boxes"][1]["connected"] = False
        run(["forget", "box-2"], self.c)
        code, _, err = run(["session", "load", "Both"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("uses Box 2, which this program no longer has", err)


class ClearingTheSession(unittest.TestCase):
    def test_session_clear_empties_every_box_and_unloads_the_session(self):
        c = FakeConsole(multi=True)
        self.addCleanup(c.close)
        run(["--box", "box-1", "add", "A", "tide", "1m"], c)
        run(["--box", "box-2", "add", "B", "air", "30"], c)
        run(["level", "A", "20"], c)
        run(["session", "save", "Both"], c)
        code, out, _ = run(["session", "clear"], c)
        self.assertEqual(code, 0, out)
        self.assertIn("no session is loaded", out)
        self.assertIn("Levels and the length are as they were", out)
        self.assertEqual(c.received[-1], {"cmd": "clearSession", "arg": {}})
        self.assertTrue(all(not b["playlists"][ch]["items"] for b in c.state["boxes"] for ch in "AB"))
        self.assertIsNone(c.state["session"]["name"])
        self.assertEqual(c.state["boxes"][0]["channels"]["A"]["base"], 20)
        self.assertEqual(len(c.state["saved"]["sessions"]), 1, "the saved session is kept")

    def test_it_works_with_one_box_and_when_nothing_is_loaded(self):
        c = FakeConsole()
        self.addCleanup(c.close)
        self.assertEqual(run(["session", "clear"], c)[0], 0)


class PawprintParsing(unittest.TestCase):
    def test_triggers(self):
        pc = dgctl.parse_cond
        self.assertEqual(pc("press"), {"type": "press"})
        self.assertEqual(pc("hold:3"), {"type": "hold", "n": 3})
        self.assertEqual(pc("multi:3/2s"), {"type": "multi", "n": 3, "within": 2})
        self.assertEqual(pc("shake:90"), {"type": "shake", "thr": 90, "hold": 0})
        self.assertEqual(pc("shake:90/0.2"), {"type": "shake", "thr": 90, "hold": 0.2})
        self.assertEqual(pc("still:4/60"), {"type": "still", "thr": 4, "secs": 60})
        self.assertEqual(pc("volt:60..100"), {"type": "volt", "lo": 60, "hi": 100})
        self.assertEqual(pc("chance:30"), {"type": "chance", "p": 30})

    def test_a_tilt_is_per_axis_and_each_axis_says_which_way(self):
        c = dgctl.parse_cond("tilt:x=-19..21,z<46")
        x, y, z = c["ax"]
        self.assertEqual((x["on"], x["dir"], x["lo"], x["hi"]), (True, "out", -19, 21))
        self.assertFalse(y["on"])
        self.assertEqual((z["on"], z["dir"], z["lo"]), (True, "below", 46))
        up = dgctl.parse_cond("tilt:x>21")["ax"][0]
        self.assertEqual((up["dir"], up["hi"]), ("above", 21))

    def test_bad_triggers_are_refused(self):
        for text in ("flap", "tilt", "tilt:q=1..2", "volt:60", "shake:fast", "hold:long", "multi:1/2/3"):
            with self.assertRaises(dgctl.Usage, msg=text):
                dgctl.parse_cond(text)

    def test_actions(self):
        class Con:
            def waveforms(self):
                return WAVES
        a = lambda text, stack=True: dgctl.parse_act(Con(), text, stack)
        self.assertEqual(a("stop"), {"type": "stop"})
        self.assertEqual(a("cancel"), {"type": "cancelov"})
        self.assertEqual(a("override:+8/6s/tide"), {"type": "override", "delta": 8, "dur": 6, "wf": "TIDE", "stack": True})
        self.assertEqual(a("override:-5/10", False), {"type": "override", "delta": -5, "dur": 10, "wf": "SHADE", "stack": False})
        self.assertEqual(a("follow:0..25"), {"type": "follow", "min": 0, "max": 25})
        self.assertEqual(a("bump:+2"), {"type": "bump", "delta": 2, "stack": True})
        self.assertEqual(a("ramp:+1/2s/10"), {"type": "ramp", "delta": 1, "every": 2, "upto": 10, "stack": True})
        for text in ("explode", "override", "override:+8/0", "ramp:+1", "follow:x"):
            with self.assertRaises(dgctl.Usage, msg=text):
                a(text)


class Pawprints(unittest.TestCase):
    def setUp(self):
        self.c = FakeConsole()
        self.addCleanup(self.c.close)

    def paw_cmds(self):
        return [m["cmd"] for m in self.c.received if m["cmd"].startswith("paw")]

    def test_status_has_a_pawprint_line(self):
        code, out, _ = run(["status"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("Pawprints 1 of 1 connected: Main Paw; rules off (0, the Pawprints may add at most +25)", out)

    def test_paw_lists_them_and_the_switch_and_the_limit(self):
        code, out, _ = run(["paw"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("Main Paw  " + A1 + "  connected, battery 100%", out)
        self.assertIn("OFF: they only log what they would do", out)
        self.assertIn("at most +25 to a channel", out)
        self.assertIn("If a link drops: stop everything", out)
        self.assertEqual(self.paw_cmds(), [], "listing sends nothing")
        data = json.loads(run(["paw", "list", "--json"], self.c)[1])
        self.assertEqual(data["cap"], 25)

    def test_scan_shows_what_it_found_and_how_to_pair_it(self):
        code, out, _ = run(["paw", "scan"], self.c)
        self.assertEqual(code, 0, out)
        self.assertIn("%s  -62 dBm  (new: `paw pair %s`)" % (A2, A2), out)
        self.assertIn("%s  -70 dBm  (already saved)" % A1, out)

    def test_pair_saves_it_and_a_bad_address_is_refused_before_sending(self):
        code, out, _ = run(["paw", "pair", A2.lower()], self.c)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.c.received[-1], {"cmd": "pawPair", "arg": {"addr": A2}})
        self.assertIn('Saved %s as "Pawprint 2"' % A2, out)
        n = len(self.c.received)
        code, _, err = run(["paw", "pair", "nonsense"], self.c)
        self.assertEqual(code, dgctl.EXIT_USAGE)
        self.assertEqual(len(self.c.received), n)

    def test_a_pawprint_is_named_by_name_address_or_a_part_of_one_or_not_at_all(self):
        run(["paw", "pair", A2], self.c)
        self.assertEqual(run(["paw", "rename", "main", "Left", "wrist"], self.c)[0], 0)
        self.assertEqual(self.c.received[-1], {"cmd": "pawRename", "arg": {"id": A1, "name": "Left wrist"}})
        self.assertEqual(run(["paw", "auto", "60:87", "off"], self.c)[0], 0)
        self.assertEqual(self.c.received[-1], {"cmd": "pawAuto", "arg": {"id": A2, "on": False}})
        code, _, err = run(["paw", "identify"], self.c)           # two saved: it has to be named
        self.assertEqual(code, dgctl.EXIT_USAGE)
        self.assertIn("name the Pawprint", err)
        code, _, err = run(["paw", "identify", "zzz"], self.c)
        self.assertEqual(code, dgctl.EXIT_USAGE)
        self.assertIn("no saved Pawprint is called", err)

    def test_connect_disconnect_forget_identify(self):
        self.assertEqual(run(["paw", "disconnect"], self.c)[0], 0)
        self.assertEqual(self.c.paw["pawprints"][0]["status"], "seen")
        code, _, err = run(["paw", "identify"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("is not connected", err)
        self.assertNotIn("pawIdentify", self.paw_cmds())
        code, out, _ = run(["paw", "connect"], self.c)
        self.assertEqual(code, 0, out)
        self.assertIn("is connected", out)
        self.assertEqual(run(["paw", "identify"], self.c)[0], 0)
        self.assertEqual(self.c.received[-1], {"cmd": "pawIdentify", "arg": {"id": A1}})
        self.assertEqual(run(["paw", "forget"], self.c)[0], 0)
        self.assertEqual(self.c.paw["pawprints"], [])

    def test_the_switch_the_limit_and_the_loss_policy(self):
        code, out, _ = run(["paw", "arm", "on"], self.c)
        self.assertEqual(code, 0, out)
        self.assertTrue(self.c.paw["armed"])
        self.assertIn("The console's `stop` does not switch them off", out)
        self.assertEqual(run(["paw", "arm", "off"], self.c)[0], 0)
        self.assertFalse(self.c.paw["armed"])
        self.assertIn("at most +25", run(["paw", "limit"], self.c)[1])
        code, out, _ = run(["paw", "limit", "40"], self.c)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.c.paw["cap"], 40)
        n = len(self.c.received)
        self.assertEqual(run(["paw", "limit", "150"], self.c)[0], dgctl.EXIT_USAGE)
        self.assertEqual(len(self.c.received), n, "nothing sent for a limit out of range")
        self.assertEqual(run(["paw", "loss", "keep"], self.c)[0], 0)
        self.assertEqual(self.c.paw["onLoss"], "keep")
        self.assertIn("keep going", run(["paw", "loss"], self.c)[1])

    def test_a_server_without_pawprints_says_so_and_sends_nothing(self):
        c = FakeConsole(paw=False)
        self.addCleanup(c.close)
        code, _, err = run(["paw", "arm", "on"], c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("does not report Pawprints", err)
        self.assertEqual([m for m in c.received if m["cmd"].startswith("paw")], [])
        self.assertNotIn("Pawprints", run(["status"], c)[1])


class PawprintRules(unittest.TestCase):
    def setUp(self):
        self.c = FakeConsole(multi=True)
        self.addCleanup(self.c.close)

    def saved(self):
        return [m["arg"]["rule"] for m in self.c.received if m["cmd"] == "pawRuleSave"]

    def test_a_rule_is_added_as_a_dry_run_that_listens_to_the_only_pawprint_and_acts_on_the_first_box(self):
        code, out, _ = run(["paw", "rule", "add", "Shake up", "--when", "shake:90/0.2", "--do", "override:+10/8s/tide", "--channel", "A"], self.c)
        self.assertEqual(code, 0, out)
        r = self.saved()[0]
        self.assertEqual((r["name"], r["src"], r["to"], r["lim"]), ("Shake up", A1, {"box": "box-1", "ch": "A"}, {"cool": 0, "max": 0, "dry": True}))
        self.assertEqual(r["when"]["conds"], [{"type": "shake", "thr": 90, "hold": 0.2}])
        self.assertEqual(r["then"], {"type": "override", "delta": 10, "dur": 8, "wf": "TIDE", "stack": True})
        self.assertIn('Rule 1 "Shake up" saved.', out)
        self.assertIn("adding up when the same kind of trigger repeats", out)
        self.assertIn("It is a dry run", out)
        self.assertIn("Pawprint rules are switched off", out)

    def test_options_set_the_box_the_cooldown_the_limits_and_whether_it_acts_or_stacks(self):
        code, out, _ = run(["--box", "box-2", "paw", "rule", "add", "Up", "--when", "press", "--when", "shake:60", "--any", "--span", "1", "--do", "bump:+3",
                            "--cooldown", "5", "--max", "10", "--no-stack", "--live"], self.c)
        self.assertEqual(code, 0, out)
        r = self.saved()[0]
        self.assertEqual(r["to"]["box"], "box-2")
        self.assertEqual((r["when"]["mode"], r["when"]["span"], len(r["when"]["conds"])), ("any", 1.0, 2))
        self.assertEqual(r["then"], {"type": "bump", "delta": 3, "stack": False})
        self.assertEqual((r["lim"]["cool"], r["lim"]["max"], r["lim"]["dry"]), (5.0, 10, False))
        self.assertNotIn("It is a dry run", out)
        self.assertIn("once", out)

    def test_a_rule_that_is_incomplete_or_cannot_be_understood_is_refused_before_sending(self):
        n = len(self.c.received)
        for argv in (["add", "X"], ["add", "X", "--when", "press"], ["add", "X", "--when", "flap", "--do", "stop"], ["add", "X", "--when", "press", "--do", "explode"],
                     ["add", "X", "--when", "press", "--do", "override:+5/0"], ["add"]):
            code, _, err = run(["paw", "rule"] + argv, self.c)
            self.assertEqual(code, dgctl.EXIT_USAGE, argv)
        self.assertEqual(len(self.c.received), n)

    def test_the_servers_reason_is_shown_when_it_refuses_a_rule(self):
        self.c.paw["pawprints"] = []
        code, _, err = run(["paw", "rule", "add", "X", "--when", "press", "--do", "stop"], self.c)
        self.assertEqual(code, dgctl.EXIT_FAILED)
        self.assertIn("no Pawprint is saved", err)

    def test_an_edit_changes_only_what_it_names_and_keeps_the_rest(self):
        run(["paw", "rule", "add", "Up", "--when", "shake:90", "--do", "override:+10/8s", "--no-stack", "--cooldown", "30"], self.c)
        code, out, _ = run(["paw", "rule", "set", "1", "--cooldown", "0"], self.c)
        self.assertEqual(code, 0, out)
        r = self.saved()[1]
        self.assertEqual(r["id"], 1)
        self.assertEqual(r["lim"]["cool"], 0.0)
        self.assertEqual(r["then"]["delta"], 10)
        self.assertIn("updated (it applies at once", out)
        # a new action keeps the choice about stacking unless it is changed
        run(["paw", "rule", "set", "1", "--do", "override:+15/8s"], self.c)
        self.assertEqual(self.saved()[2]["then"], {"type": "override", "delta": 15, "dur": 8, "wf": "SHADE", "stack": False})
        run(["paw", "rule", "set", "1", "--stack"], self.c)
        self.assertEqual(self.saved()[3]["then"]["stack"], True)
        run(["paw", "rule", "set", "1", "--live"], self.c)
        self.assertEqual(self.saved()[4]["lim"]["dry"], False)
        code, out, _ = run(["paw", "rule", "set", "1", "--live"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("already like that", out)

    def test_stacking_is_not_for_every_action(self):
        run(["paw", "rule", "add", "Stop", "--when", "multi:3/2", "--do", "stop"], self.c)
        n = len(self.c.received)
        code, _, err = run(["paw", "rule", "set", "1", "--no-stack"], self.c)
        self.assertEqual(code, dgctl.EXIT_USAGE)
        self.assertIn("stacking is for", err)
        self.assertEqual(len(self.c.received), n)

    def test_rules_are_listed_in_words_switched_tried_and_deleted(self):
        run(["paw", "rule", "add", "Panic stop", "--when", "multi:3/2", "--do", "stop"], self.c)
        code, out, _ = run(["paw", "rules"], self.c)
        self.assertEqual(code, 0)
        self.assertIn("#1  Panic stop  [dry run, fired 0 times]", out)
        self.assertIn("When the button is pressed 3 times within 2 s, stop everything.", out)
        self.assertEqual(run(["paw", "rule", "off", "1"], self.c)[0], 0)
        self.assertFalse(self.c.paw["rules"][0]["on"])
        self.assertIn("[off, dry run,", run(["paw", "rules"], self.c)[1])
        self.assertEqual(run(["paw", "rule", "on", "1"], self.c)[0], 0)
        code, out, _ = run(["paw", "rule", "try", "1"], self.c)
        self.assertEqual(code, 0, out)
        self.assertIn("tried as a dry run, nothing sent", out)
        code, out, _ = run(["paw", "log"], self.c)
        self.assertIn("would do it", out)
        self.assertEqual(run(["paw", "rule", "delete", "1"], self.c)[0], 0)
        self.assertEqual(self.c.paw["rules"], [])
        code, _, err = run(["paw", "rule", "delete", "7"], self.c)
        self.assertEqual(code, dgctl.EXIT_USAGE)
        self.assertIn("there is no rule 7", err)

    def test_options_belong_to_add_and_set_only(self):
        run(["paw", "rule", "add", "Up", "--when", "press", "--do", "stop"], self.c)
        code, _, err = run(["paw", "rule", "on", "1", "--cooldown", "5"], self.c)
        self.assertEqual(code, dgctl.EXIT_USAGE)

    def test_rules_show_what_stacking_has_done(self):
        run(["paw", "rule", "add", "Up", "--when", "shake:90", "--do", "override:+10/8s"], self.c)
        self.c.paw["rules"][0]["rt"].update(fired=3, stack={"layers": 3, "total": 30})
        self.assertIn("fired 3 times, stacked 3 deep, +30", run(["paw", "rules"], self.c)[1])
        self.c.paw["rules"][0]["rt"].update(stack={"layers": 2, "total": 8, "permanent": True})
        self.assertIn("added +8 in 2 steps", run(["paw", "rules"], self.c)[1])


if __name__ == "__main__":
    unittest.main(verbosity=1)
