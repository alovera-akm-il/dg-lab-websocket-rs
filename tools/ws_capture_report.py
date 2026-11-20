#!/usr/bin/env python3
"""Reads a tcpdump/Wireshark .pcap of this program's traffic and reports every WebSocket connection:
the HTTP upgrade request and the server's answer, every WebSocket frame in order (client frames are unmasked), and how
each connection ended. It needs nothing but Python 3, and it reads plain ws:// traffic (not wss://).

    sudo tcpdump -i any -nn -s 0 -U -w capture.pcap 'tcp port 4000'
    python3 tools/ws_capture_report.py capture.pcap [--port 4000]
"""
import argparse, json, struct, sys
from collections import defaultdict

OPCODES = {0: "continuation", 1: "text", 2: "binary", 8: "CLOSE", 9: "ping", 10: "pong"}


def read_pcap(path):
    data = open(path, "rb").read()
    magic = data[:4]
    if magic in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1"):
        endian, nano = "<", magic == b"\x4d\x3c\xb2\xa1"
    elif magic in (b"\xa1\xb2\xc3\xd4", b"\xa1\xb2\x3c\x4d"):
        endian, nano = ">", magic == b"\xa1\xb2\x3c\x4d"
    else:
        sys.exit("not a classic .pcap file (pcapng is not supported: save as pcap, or capture with tcpdump)")
    link = struct.unpack(endian + "I", data[20:24])[0]
    pos, packets = 24, []
    while pos + 16 <= len(data):
        sec, frac, caplen, _ = struct.unpack(endian + "IIII", data[pos:pos + 16])
        pos += 16
        packets.append((sec + frac / (1e9 if nano else 1e6), link, data[pos:pos + caplen]))
        pos += caplen
    return packets


def strip_link(link, pkt):
    if link == 113:  # Linux cooked v1
        return pkt[16:], struct.unpack(">H", pkt[14:16])[0]
    if link == 276:  # Linux cooked v2
        return pkt[20:], struct.unpack(">H", pkt[0:2])[0]
    if link == 1:  # Ethernet
        t = struct.unpack(">H", pkt[12:14])[0]
        return pkt[14:], t
    if link in (0, 108):  # BSD loopback / null
        return pkt[4:], 0x0800
    return None, None


def parse_tcp(link, pkt):
    ip, proto = strip_link(link, pkt)
    if ip is None or not ip:
        return None
    ver = ip[0] >> 4
    if ver == 4 and proto in (0x0800, 0):
        ihl = (ip[0] & 15) * 4
        if ip[9] != 6:
            return None
        src, dst, tcp = ".".join(map(str, ip[12:16])), ".".join(map(str, ip[16:20])), ip[ihl:]
    elif ver == 6:
        if ip[6] != 6:
            return None
        src, dst, tcp = ":".join("%02x%02x" % (ip[8 + i], ip[9 + i]) for i in range(0, 16, 2)), ":".join("%02x%02x" % (ip[24 + i], ip[25 + i]) for i in range(0, 16, 2)), ip[40:]
    else:
        return None
    sport, dport, seq, ack = struct.unpack(">HHII", tcp[:12])
    off, flags = (tcp[12] >> 4) * 4, tcp[13]
    return src, sport, dst, dport, seq, flags, tcp[off:]


class Dir:
    def __init__(self):
        self.segs, self.isn, self.events = {}, None, []

    def add(self, ts, seq, flags, payload):
        if flags & 2:
            self.isn = seq + 1
        if flags & 1:
            self.events.append((ts, "FIN"))
        if flags & 4:
            self.events.append((ts, "RST"))
        if payload:
            self.segs.setdefault(seq, (ts, payload))

    def stream(self):
        """Bytes in order, and (offset, timestamp) marks for each segment."""
        out, marks = bytearray(), []
        if not self.segs:
            return bytes(out), marks
        nxt = self.isn if self.isn is not None else min(self.segs)
        for seq in sorted(self.segs):
            ts, p = self.segs[seq]
            if seq + len(p) <= nxt:
                continue
            if seq > nxt:
                out += b"\x00" * min(seq - nxt, 0)  # a gap means a lost packet; stop rather than invent data
                break
            marks.append((len(out), ts))
            out += p[nxt - seq:]
            nxt = seq + len(p)
        return bytes(out), marks


def ts_at(marks, off):
    t = marks[0][1] if marks else 0
    for o, ts in marks:
        if o <= off:
            t = ts
    return t


def split_http(buf):
    i = buf.find(b"\r\n\r\n")
    if i < 0:
        return None, buf
    head = buf[:i].decode("latin-1").split("\r\n")
    return head, buf[i + 4:]


def frames(buf, masked):
    pos = 0
    while pos + 2 <= len(buf):
        b0, b1 = buf[pos], buf[pos + 1]
        ln, hdr = b1 & 0x7F, 2
        if ln == 126:
            if pos + 4 > len(buf): return
            ln, hdr = struct.unpack(">H", buf[pos + 2:pos + 4])[0], 4
        elif ln == 127:
            if pos + 10 > len(buf): return
            ln, hdr = struct.unpack(">Q", buf[pos + 2:pos + 10])[0], 10
        mk = b""
        if b1 & 0x80:
            mk, hdr = buf[pos + hdr:pos + hdr + 4], hdr + 4
        if pos + hdr + ln > len(buf):
            return
        pl = buf[pos + hdr:pos + hdr + ln]
        if mk:
            pl = bytes(c ^ mk[i % 4] for i, c in enumerate(pl))
        yield pos, b0 & 0x0F, bool(b0 & 0x80), pl
        pos += hdr + ln


def show(pl, op):
    if op == 8:
        return "code=%d reason=%r" % (struct.unpack(">H", pl[:2])[0], pl[2:].decode("utf-8", "replace")) if len(pl) >= 2 else "(no code)"
    if op in (9, 10):
        return "%d bytes" % len(pl)
    s = pl.decode("utf-8", "replace")
    try:
        j = json.loads(s)
        s = json.dumps(j, separators=(",", ":"))
    except Exception:
        pass
    return s if len(s) <= 200 else s[:200] + "... (%d bytes)" % len(pl)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("pcap")
    ap.add_argument("--port", type=int, default=4000)
    ap.add_argument("--all-frames", action="store_true", help="show every frame, including repeated pulse data")
    a = ap.parse_args()

    flows = {}
    t_first = None
    for ts, link, pkt in read_pcap(a.pcap):
        t = parse_tcp(link, pkt)
        if not t:
            continue
        src, sport, dst, dport, seq, flags, payload = t
        if dport != a.port and sport != a.port:
            continue
        t_first = t_first or ts
        c2s = dport == a.port
        key = (src, sport, dst, dport) if c2s else (dst, dport, src, sport)
        f = flows.setdefault(key, {"c2s": Dir(), "s2c": Dir(), "first": ts, "last": ts, "syn": None})
        f["c2s" if c2s else "s2c"].add(ts, seq, flags, payload)
        f["last"] = ts
        if flags & 2 and c2s and not flags & 16:
            f["syn"] = ts

    if not flows:
        print("No traffic on port %d in this capture." % a.port)
        return
    t0 = t_first
    rel = lambda ts: "+%7.2fs" % (ts - t0)
    rows, details = [], []
    for (csrc, cport, ssrc, sport), f in sorted(flows.items(), key=lambda kv: kv[1]["first"]):
        cs, cmarks = f["c2s"].stream()
        ss, smarks = f["s2c"].stream()
        req, crest = split_http(cs)
        resp, srest = split_http(ss)
        reqline = req[0] if req else "(the connection began before the capture, so its handshake was not recorded)"
        status = resp[0] if resp else "(no response)"
        hdrs = {h.split(":", 1)[0].lower(): h.split(":", 1)[1].strip() for h in (req or [])[1:] if ":" in h}
        is_ws = hdrs.get("upgrade", "").lower() == "websocket"
        c_hdr, s_hdr = len(cs) - len(crest), len(ss) - len(srest)   # frame offsets start after the HTTP header
        c_frames = list(frames(crest, True)) if is_ws and resp and " 101 " in resp[0] else []
        s_frames = list(frames(srest, False)) if is_ws and resp and " 101 " in resp[0] else []
        ends = sorted([(ts, "client", k) for ts, k in f["c2s"].events] + [(ts, "server", k) for ts, k in f["s2c"].events])
        endtxt = ", ".join("%s %s at %s" % (who, k, rel(ts)) for ts, who, k in ends) or "still open at the end of the capture"
        closes = [(ts_at(cmarks, o + c_hdr), "client", show(pl, op)) for o, op, fin, pl in c_frames if op == 8] + [(ts_at(smarks, o + s_hdr), "server", show(pl, op)) for o, op, fin, pl in s_frames if op == 8]
        path = reqline.split(" ")[1] if req and len(reqline.split(" ")) > 1 else "(began earlier)"
        rows.append((rel(f["first"]), "%s:%d" % (csrc, cport), path[:44], status.replace("HTTP/1.1 ", "")[:24], "%.1fs" % (f["last"] - f["first"]), len(c_frames) + len(s_frames)))
        d = ["", "=" * 100, "connection %s:%d -> %s:%d   opened %s" % (csrc, cport, ssrc, sport, rel(f["first"])), "=" * 100,
             "request : " + reqline]
        for h in ("host", "upgrade", "sec-websocket-version", "sec-websocket-protocol", "sec-websocket-extensions", "origin", "user-agent"):
            if h in hdrs:
                d.append("           %s: %s" % (h, hdrs[h]))
        d.append("response: " + status)
        if resp:
            for h in resp[1:]:
                if h.lower().startswith(("sec-websocket", "content-type", "content-length")):
                    d.append("           " + h)
        if is_ws and resp and " 101 " not in resp[0]:
            d.append("  >>> the server REFUSED the websocket upgrade: %s" % resp[0])
        events = []
        shown = defaultdict(int)
        for o, op, fin, pl in c_frames:
            events.append((ts_at(cmarks, o + c_hdr), "client -> server", op, pl))
        for o, op, fin, pl in s_frames:
            events.append((ts_at(smarks, o + s_hdr), "server -> client", op, pl))
        for ts, who, op, pl in sorted(events, key=lambda e: e[0]):
            label = OPCODES.get(op, "op%d" % op)
            summary = show(pl, op)
            # pulse data is dull and long: show the first of each kind and count the rest
            kind = ("pulse" if '"t":0' in summary and '"v":[' in summary else None)
            if kind and not a.all_frames:
                shown[kind] += 1
                if shown[kind] > 2:
                    continue
            d.append("  %s  %s  %-6s %s" % (rel(ts), who, label, summary))
        for kind, n in shown.items():
            if n > 2 and not a.all_frames:
                d.append("  ... and %d more %s frames (use --all-frames)" % (n - 2, kind))
        d.append("ended   : " + endtxt)
        for ts, who, txt in closes:
            d.append("closing : the %s sent a CLOSE frame, %s, at %s" % (who, txt, rel(ts)))
        if not is_ws and req:
            d.append("(an ordinary HTTP request, not a websocket)")
        details.append("\n".join(d))

    print("Capture: %d connection(s) on port %d, starting %s\n" % (len(flows), a.port, "at the first packet"))
    print("%-9s %-24s %-44s %-24s %-8s %s" % ("opened", "client", "path", "answer", "lasted", "ws frames"))
    for r in rows:
        print("%-9s %-24s %-44s %-24s %-8s %s" % r)
    print("\n".join(details))


if __name__ == "__main__":
    main()
