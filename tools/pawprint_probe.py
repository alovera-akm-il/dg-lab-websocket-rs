#!/usr/bin/env python3
"""pawprint_probe: look at a DG-LAB Pawprint over Bluetooth and print what it says, to see what data is available.

It finds a Pawprint (name 47L120300 or 47L120100, or the service 0x180C), connects, sends the "no trigger" command the
vendor says must follow a connection, switches on the raw sensor report (button, acceleration, X/Y/Z angles, external
voltage, every 100 ms) and prints each message decoded. Press the button and tilt it while it runs. Nothing is written
except the Pawprint's own commands 0x50 (mode and colour), and it only ever talks to a device that looks like a Pawprint:
never a Coyote, which delivers current.

    python3 tools/pawprint_probe.py                # find one, listen for 20 seconds
    python3 tools/pawprint_probe.py --seconds 60   # listen longer
    python3 tools/pawprint_probe.py --test events  # try the event modes: press/release, motion, random reaction (see below)
    python3 tools/pawprint_probe.py --scan-only    # just say what is in range
    python3 tools/pawprint_probe.py --signal 30    # a live signal-strength meter for 30 seconds, no connection
    python3 tools/pawprint_probe.py --log run.csv  # also write every reading and message to a CSV file
    python3 tools/pawprint_probe.py --selftest     # test the decoding, no Bluetooth needed

The Pawprint talks to one device at a time and stops advertising while the DG-LAB app holds it, so disconnect or forget it
in the app first, then hold its button until the three shoulder lights alternate white and blue. Needs `bleak`
(pip install bleak). The protocol is in docs/RESEARCH.md section 6.14 (the vendor's paw-prints/README.md).
"""
import argparse
import asyncio
import csv
import os
import sys
import time

SERVICE = "0000180c-0000-1000-8000-00805f9b34fb"
WRITE = "0000150a-0000-1000-8000-00805f9b34fb"
NOTIFY = "0000150b-0000-1000-8000-00805f9b34fb"
PAWPRINT_NAMES = ("47L120300", "47L120100")     # V1.1, and V1.0 (which the app updates to V1.1)
NOT_A_PAWPRINT = ("47L121000", "D-LAB")        # a Coyote 3.0 and a Coyote 2.0: never touched
COLOURS = {0: "off", 1: "yellow", 2: "red", 3: "purple", 4: "blue", 5: "cyan", 6: "green", 7: "white"}


# ---------------------------------------------------------------------------------------------------------------------
# What to send
# ---------------------------------------------------------------------------------------------------------------------

def command_50(colour, mode, settings=b""):
    """0x50, the indicator colour (1 to 6), then 15 bytes: the trigger mode and its 14 bytes of settings."""
    body = bytes([mode]) + settings
    return bytes([0x50, colour]) + body + bytes(15 - len(body))


# ---- the event modes (vendor layouts, docs/RESEARCH.md section 6.14)
def press_release_mode(event=20, release=False, rate=10, dec_deact=0, dec_rate=10, inc_act=20):
    """Mode 05 with press (or release) detection only. The parameter jumps by inc_act when it fires and rises at `rate` while held."""
    packed = 0x80 if release else 0x00                      # bit 7: release; bit 6: acceleration (not used); then the two debounces
    return command_50(1, 0x05, bytes([event, packed, rate, dec_deact, dec_rate, inc_act, 0x00]))


def motion_mode(event=10, above=40, mapping=100, below=False, on_debounce=0, off_debounce=0):
    """Mode 05 with acceleration detection only: the event fires when the overall acceleration is above `above` (or below it, with
    below=True). The debounces are 0 to 7 tenths of a second."""
    packed = (on_debounce << 3) | off_debounce
    return command_50(1, 0x05, bytes([0x00, packed, 0, 0, 0, 0, event, 0x00 if below else 0x01, above >> 8, above & 255, 0, 0, 0, mapping]))


def voltage_mode(event, pull_up, low, high, mapping):
    """Mode 0F: the event fires while the voltage input is outside the target range (bytes `low` to `high`; the vendor's scale is
    0 to 2.1 V over 0 to 255 as round(b / 8) * 0.07). pull_up 0: the internal pull-up is on (high level), 1: off (high impedance)."""
    return command_50(1, 0x0F, bytes([event, pull_up, low, high, mapping]))


def bursts(reports, floor=6, gap=2):
    """The peak acceleration of each burst of movement in D0 reports (data[4]): a burst is a run of readings of `floor` or more,
    with up to `gap` quiet readings inside it."""
    peaks, cur, quiet = [], 0, 0
    for r in reports:
        if len(r) < 9 or r[0] != 0xD0:
            continue
        a = r[4]
        if a >= floor:
            cur, quiet = max(cur, a), 0
        elif cur:
            quiet += 1
            if quiet > gap:
                peaks.append(cur)
                cur, quiet = 0, 0
    if cur:
        peaks.append(cur)
    return peaks


def threshold_between(peaks, weaker=3):
    """A threshold that the weakest `weaker` bursts should stay under and the rest should pass (the middle of the gap), or None."""
    if len(peaks) <= weaker:
        return None
    srt = sorted(peaks)
    return (srt[weaker - 1] + srt[weaker]) // 2


def angle_mode(ranges, event=5, mapping=100, on_debounce=3, off_debounce=6):
    """Mode 05 with angle detection only (packed bit 6): the event fires when X, Y or Z is outside its (lower, upper) range."""
    packed = 0x40 | (on_debounce << 3) | off_debounce
    body = bytes([0x00, packed, 0, 0, 0, 0, event]) + b"".join(bytes([lo & 255, hi & 255]) for lo, hi in ranges) + bytes([mapping])
    return command_50(1, 0x05, body)


def ranges_around(rest, margin=20):
    """A lower and upper bound per axis around the resting angles, kept clear of the -128 and 127 values that mean something else."""
    return [(max(-127, a - margin), min(126, a + margin)) for a in rest]


def median_angles(reports):
    """The middle X, Y and Z of the D0 reports (data[5:8], signed bytes), or None if there are none."""
    rows = [(signed(r[5]), signed(r[6]), signed(r[7])) for r in reports if len(r) >= 9 and r[0] == 0xD0]
    return None if not rows else tuple(sorted(c)[len(c) // 2] for c in zip(*rows))


# the four parameter bytes of the random-reaction test, in the order they are sent. The vendor's layout reads them as
# [rate while active, decrease on deactivation, decrease rate, increase on activation]; its example reads them as
# [rate, increase on activation, decrease on deactivation, decrease rate]. With these values the first event's parameter
# is 200 under the layout and 80 under the example, and after pressing it is 120 or 50.
REACTION_BYTES = (0, 80, 30, 200)


def reaction_mode(event=7, delay=(2, 3), reaction=5, params=REACTION_BYTES):
    """Mode 03: the lights go green after 2 to 3 s; if the button is not pressed within 5 s the event fires and they go red."""
    body = bytes([event]) + delay[0].to_bytes(2, "big") + delay[1].to_bytes(2, "big") + reaction.to_bytes(2, "big") + bytes(params) + bytes(3)
    return command_50(1, 0x03, body)


def which_order(events):
    """From the first 5A and the first 5C after it, which byte order of the random-reaction test the Pawprint follows."""
    on = next((e for e in events if e[0] == 0x5A), None)
    if on is None:
        return "no event fired, so the order is not known"
    after = next((e for e in events if e[0] == 0x5C and events.index(e) > events.index(on)), None)
    p_on = on[3]
    if p_on == 200:
        return "event parameter %d: the vendor's LAYOUT order (rate, decrease on deactivation, decrease rate, increase on activation)%s" % (p_on, "" if after is None else ", and the next parameter reported was %d (120 expected)" % after[3])
    if p_on == 80:
        return "event parameter %d: the vendor's EXAMPLE order (rate, increase on activation, decrease on deactivation, decrease rate)%s" % (p_on, "" if after is None else ", and the next parameter reported was %d (50 expected)" % after[3])
    return "event parameter %d: neither order (200 or 80 expected), so the bytes mean something else" % p_on


NO_TRIGGER = command_50(1, 0x00)
RAW_SENSOR = command_50(1, 0xD0, b"\x01")           # D0 mode: report every sensor every 100 ms


# ---------------------------------------------------------------------------------------------------------------------
# What it says
# ---------------------------------------------------------------------------------------------------------------------

def signed(b):
    return b - 256 if b > 127 else b


def volts_of(b):
    """The vendor's scale for the external voltage input: 0 to 255 is 0 to 2.1 V, as round(b / 8) * 0.07 up to 232, then 2.1. The
    documents give it for the trigger's target range; that the raw report uses the same scale is assumed."""
    return int(b / 8 + 0.5) * 0.07 if b <= 232 else 2.1


def decode(data):
    """One notification as a sentence. Formats are the vendor's (docs/RESEARCH.md, section 6.14)."""
    if not data:
        return "(empty)"
    h, n = data[0], len(data)
    if h == 0x51 and n >= 4:
        return "51 status: indicator %s, device type 0x%02X%s, battery %d%%" % (COLOURS.get(data[1], data[1]), data[2], " (Pawprint V1.1)" if data[2] == 3 else "", data[3])
    if h == 0x5A and n >= 4:
        return "5A event ON: indicator %s, event %d, parameter %d" % (COLOURS.get(data[1], data[1]), data[2], data[3])
    if h == 0x5B and n >= 3:
        return "5B event OFF: indicator %s, event %d" % (COLOURS.get(data[1], data[1]), data[2])
    if h == 0x5C and n >= 4:
        return "5C parameter changed: indicator %s, event %d, parameter %d" % (COLOURS.get(data[1], data[1]), data[2], data[3])
    if h == 0xD0 and n >= 9:
        volts = volts_of(data[8])
        return "D0 raw: seq %3d  button %-8s accel %3d  angle X %4d Y %4d Z %4d  voltage byte %3d (about %.2f V, if the report uses the vendor's 0 to 2.1 V scale)" % (
            data[2], "PRESSED" if data[3] else "released", data[4], signed(data[5]), signed(data[6]), signed(data[7]), data[8], volts)
    if h == 0xF1 and n >= 14:
        rng = [tuple(max(-128, min(127, int.from_bytes(data[2 + i * 4 + j * 2:4 + i * 4 + j * 2], "big", signed=True) // 2)) for j in range(2)) for i in range(3)]
        return "F1 angle ranges: X %s  Y %s  Z %s" % tuple(rng)
    return "unknown message (%d bytes): %s" % (n, data.hex(" "))


def selftest():
    """The vendor's own formats, checked against hand-made messages."""
    checks = []

    def ok(name, cond, extra=""):
        checks.append(cond)
        print(("PASS " if cond else "FAIL ") + name + ("" if cond or not extra else "  :: " + str(extra)))

    ok("no-trigger command is 17 bytes, 0x50 first", len(NO_TRIGGER) == 17 and NO_TRIGGER[0] == 0x50 and NO_TRIGGER[2] == 0)
    ok("raw-sensor command is 50 01 D0 01 and zeros", RAW_SENSOR.hex() == "5001d001" + "00" * 13)
    ok("the random-reaction example is 17 bytes", len(bytes.fromhex("50010307001E0032000A14143214000000")) == 17)
    ok("51 status", decode(bytes([0x51, 1, 3, 90])) == "51 status: indicator yellow, device type 0x03 (Pawprint V1.1), battery 90%")
    ok("5A event on", decode(bytes([0x5A, 2, 7, 128])) == "5A event ON: indicator red, event 7, parameter 128")
    ok("5B event off", decode(bytes([0x5B, 2, 7])) == "5B event OFF: indicator red, event 7")
    ok("5C parameter", decode(bytes([0x5C, 6, 20, 5])) == "5C parameter changed: indicator green, event 20, parameter 5")
    d = decode(bytes([0xD0, 1, 12, 1, 40, 0xF6, 20, 0x80, 100]))
    ok("D0 raw: button, signed angles, voltage", "button PRESSED" in d and "X  -10" in d and "Y   20" in d and "Z -128" in d and "voltage byte 100 (about 0.91 V" in d, d)
    ok("the voltage formula caps at 2.1 V", abs(volts_of(240) - 2.1) < 1e-9)
    ok("0x98 is 1.33 V and 0xD0 is 1.82 V (the vendor's example)", abs(volts_of(0x98) - 1.33) < 1e-9 and abs(volts_of(0xD0) - 1.82) < 1e-9)
    ok("F1 ranges are signed, halved and clamped", decode(bytes([0xF1, 0x61, 0, 20, 0xFF, 0xEC, 0, 0, 0, 0, 0, 0, 0, 0])).startswith("F1 angle ranges: X (10, -10)"))
    ok("an unknown header is shown, not hidden", decode(bytes([0x99, 1, 2])).startswith("unknown message"))
    ok("a Coyote's name is refused", is_pawprint("47L121000", []) is False and is_pawprint("D-LAB ESTIM01", []) is False)
    ok("a Pawprint's name, or its service, is accepted", is_pawprint("47L120300", []) and is_pawprint(None, [SERVICE]))
    lk = Link()
    for i, q in enumerate([250, 251, 252, 253, 254, 255, 0, 1, 2]):          # the numbers wrap round after 255
        lk.add(q, now=i * 0.1)
    ok("a run of sequence numbers, even across the wrap, misses nothing", lk.missed == 0 and lk.received == 9, lk.summary())
    lk = Link()
    for i, q in enumerate([10, 11, 14, 15, 18]):
        lk.add(q, now=i * 0.1)
    ok("missing numbers are counted as missed reports", lk.missed == 4 and lk.received == 5, lk.summary())
    ok("a link with no reports says so", Link().summary() == "no raw reports, so no link quality")
    ok("press/release command is 17 bytes with the event, no debounce, and no motion", press_release_mode().hex() == "50010514000a000a1400" + "00" * 7, press_release_mode().hex())
    ok("a release trigger sets the top bit", press_release_mode(release=True)[4] == 0x80)
    ok("the vendor's press/release example bytes are what the layout gives", press_release_mode(20, True, 20, 50, 20, 20)[5:9].hex() == "14321414")
    ok("angle command is the vendor's example 3", angle_mode([(10, 50), (20, 30), (40, 60)], 5, 120).hex() == "500105" "00" "5e" "00000000" "05" "0a32141e283c" "78", angle_mode([(10, 50), (20, 30), (40, 60)], 5, 120).hex())
    ok("ranges stay clear of the sentinel values", ranges_around((-125, 0, 120), 20) == [(-127, -105), (-20, 20), (100, 126)], ranges_around((-125, 0, 120), 20))
    ok("voltage command is the vendor's example", voltage_mode(7, 0, 0x98, 0xD0, 0x58).hex() == "50010f070098d058" + "00" * 9, voltage_mode(7, 0, 0x98, 0xD0, 0x58).hex())
    ok("below-mode motion command flips the direction byte and sets debounce", motion_mode(below=True, above=3, on_debounce=3, off_debounce=6)[10] == 0x00 and motion_mode(below=True, on_debounce=3, off_debounce=6)[4] == 0x1E, motion_mode(below=True, above=3).hex())
    d0 = lambda a: bytes([0xD0, 1, 0, 0, a, 0, 0, 0, 0])
    ok("bursts: three shakes with quiet readings between", bursts([d0(a) for a in (0, 0, 9, 30, 12, 0, 0, 0, 0, 20, 8, 0, 0, 0, 0, 60, 0)]) == [30, 20, 60], bursts([d0(a) for a in (0, 0, 9, 30, 12, 0, 0, 0, 0, 20, 8, 0, 0, 0, 0, 60, 0)]))
    ok("bursts: a short dip inside a shake does not split it", bursts([d0(a) for a in (10, 0, 40, 0, 0, 25, 0, 0, 0, 0)]) == [40])
    ok("threshold goes between the third and fourth weakest", threshold_between([10, 12, 14, 30, 33, 60, 62, 70, 71]) == 22 and threshold_between([1, 2, 3]) is None)
    ok("median angles from D0 reports", median_angles([bytes([0xD0, 1, i, 0, 0, 5, 250, 20, 80]) for i in range(5)]) == (5, -6, 20))
    ok("motion command: accel event 10, above 40, mapping 100", motion_mode().hex() == "5001050000" + "00000000" + "0a" + "010028000000" + "64" and len(motion_mode()) == 17, motion_mode().hex())
    ok("random-reaction command: 30 to 50 s example bytes", reaction_mode(7, (30, 50), 10, (0x14, 0x14, 0x32, 0x14)).hex() == "50010307001e0032000a14143214000000", reaction_mode(7, (30, 50), 10, (0x14, 0x14, 0x32, 0x14)).hex())
    ok("order analysis: layout", which_order([(0x5A, 1, 7, 200), (0x5C, 1, 7, 120)]).startswith("event parameter 200: the vendor's LAYOUT"))
    ok("order analysis: example", which_order([(0x5A, 1, 7, 80), (0x5C, 1, 7, 50)]).startswith("event parameter 80: the vendor's EXAMPLE"))
    ok("order analysis: neither, and nothing", "neither" in which_order([(0x5A, 1, 7, 33)]) and "no event" in which_order([]))
    sig = Signal()
    for v in (-60, -70, None, -50):
        sig.add(v)
    ok("signal summary ignores gaps and gives weakest, average and strongest", sig.summary() == "signal 3 readings, weakest -70 dBm, average -60 dBm, strongest -50 dBm", sig.summary())
    ok("no readings says so", Signal().summary() == "no signal readings")
    ok("the meter runs from empty at -100 to full at -30", bar(-100).count("#") == 0 and bar(-30).count("#") == 30 and bar(-65).count("#") == 15 and bar(-10).count("#") == 30)
    objs = {"/org/bluez/hci0/dev_AA": {"org.bluez.Device1": {"Address": "AA:BB:CC:DD:EE:FF", "RSSI": -63}},
            "/org/bluez/hci0/dev_BB": {"org.bluez.Device1": {"Address": "11:22:33:44:55:66"}}, "/org/bluez/hci0": {"org.bluez.Adapter1": {}}}
    ok("RSSI is found by address, in any case", rssi_in(objs, "aa:bb:cc:dd:ee:ff") == -63)
    ok("a device with no RSSI gives None, as does an unknown one", rssi_in(objs, "11:22:33:44:55:66") is None and rssi_in(objs, "00:00:00:00:00:00") is None)
    import os, tempfile
    path = os.path.join(tempfile.mkdtemp(), "t.csv")
    lg = Log(path)
    lg.write("adv", -61)
    lg.write("msg", -60, bytes([0x5A, 1, 7, 128]), "5A event ON")
    lg.close()
    rows = list(csv.reader(open(path)))
    ok("the CSV log has a header and a row for each reading", rows[0] == ["time", "source", "rssi_dbm", "bytes_hex", "decoded"] and len(rows) == 3 and rows[2][3] == "5a 01 07 80", rows)
    print("\n%d of %d passed" % (sum(checks), len(checks)))
    return all(checks)


def is_pawprint(name, uuids):
    if name and name.startswith(NOT_A_PAWPRINT):
        return False
    return bool(name and name in PAWPRINT_NAMES) or SERVICE in [u.lower() for u in uuids or []]


# ---------------------------------------------------------------------------------------------------------------------
# Signal strength
# ---------------------------------------------------------------------------------------------------------------------

class Signal:
    """Signal strength readings (RSSI, dBm: closer to 0 is stronger; about -40 is next to the computer, -80 is poor)."""

    def __init__(self):
        self.values = []

    def add(self, rssi):
        if rssi is not None:
            self.values.append(int(rssi))

    def summary(self):
        if not self.values:
            return "no signal readings"
        v = self.values
        return "signal %d readings, weakest %d dBm, average %.0f dBm, strongest %d dBm" % (len(v), min(v), sum(v) / len(v), max(v))


class Link:
    """Link quality while connected, from the raw reports' sequence numbers (0 to 255, then round again, one per report). BlueZ
    gives no signal strength for a connected device, but a report that never arrived leaves a gap in the numbers."""

    def __init__(self):
        self.last = None
        self.received = 0
        self.missed = 0
        self.first_time = None
        self.last_time = None

    def add(self, seq, now=None):
        now = time.monotonic() if now is None else now
        if self.last is not None:
            self.missed += (seq - self.last - 1) % 256
        self.last = seq
        self.received += 1
        self.first_time = now if self.first_time is None else self.first_time
        self.last_time = now

    def summary(self):
        if not self.received:
            return "no raw reports, so no link quality"
        span = (self.last_time - self.first_time) or 1e-9
        rate = (self.received - 1) / span if self.received > 1 else 0.0
        return "link: %d raw reports, %d missed (%.1f%%), about %.1f per second (the Pawprint sends 10)" % (
            self.received, self.missed, 100.0 * self.missed / (self.received + self.missed), rate)


def bar(rssi, width=30):
    """-100 dBm is an empty bar and -30 dBm a full one."""
    n = max(0, min(width, round((rssi + 100) / 70 * width)))
    return "[" + "#" * n + "." * (width - n) + "]"


def rssi_in(objects, address):
    """The RSSI BlueZ has for the device with this address, from its object list (ObjectManager.GetManagedObjects), or None."""
    for props in objects.values():
        dev = props.get("org.bluez.Device1")
        if dev and str(dev.get("Address", "")).lower() == address.lower() and "RSSI" in dev:
            return int(dev["RSSI"])
    return None


def bluez_rssi(address):
    """What BlueZ says the signal strength of a device is now, or None. BlueZ keeps this fresh while it is scanning; for a
    connected device it may give nothing, which is reported as such rather than guessed."""
    try:
        import dbus
        bus = dbus.SystemBus()
        mgr = dbus.Interface(bus.get_object("org.bluez", "/"), "org.freedesktop.DBus.ObjectManager")
        return rssi_in(mgr.GetManagedObjects(), address)
    except Exception:
        return None


class Log:
    """An optional CSV file: when, what (adv, link or msg), the signal, and the bytes."""

    def __init__(self, path):
        self.f = open(path, "w", newline="") if path else None
        self.w = csv.writer(self.f) if self.f else None
        if self.w:
            self.w.writerow(["time", "source", "rssi_dbm", "bytes_hex", "decoded"])

    def write(self, source, rssi="", data=b"", decoded=""):
        if self.w:
            self.w.writerow([time.strftime("%Y-%m-%dT%H:%M:%S"), source, rssi, data.hex(" "), decoded])
            self.f.flush()

    def close(self):
        if self.f:
            self.f.close()


# ---------------------------------------------------------------------------------------------------------------------
# Bluetooth
# ---------------------------------------------------------------------------------------------------------------------

async def find(bleak, seconds, address, signal=None, log=None):
    found = {}

    def seen(device, adv):
        match = (address and device.address.lower() == address.lower()) or (not address and is_pawprint(adv.local_name or device.name, adv.service_uuids))
        if match:
            found[device.address] = (device, adv)
            if signal is not None:
                signal.add(adv.rssi)
            if log is not None:
                log.write("adv", adv.rssi)

    async with bleak.BleakScanner(detection_callback=seen):
        end = asyncio.get_event_loop().time() + seconds
        while asyncio.get_event_loop().time() < end and not found:
            await asyncio.sleep(0.3)
    return list(found.values())


async def watch_signal(bleak, seconds, address, log):
    """A live signal-strength meter for the Pawprint (or the --address), without connecting. Move it nearer and further."""
    sig, last = Signal(), {"t": 0.0, "v": None}

    def seen(device, adv):
        match = (address and device.address.lower() == address.lower()) or (not address and is_pawprint(adv.local_name or device.name, adv.service_uuids))
        if not match:
            return
        sig.add(adv.rssi)
        log.write("adv", adv.rssi)
        now = time.monotonic()
        if adv.rssi != last["v"] or now - last["t"] > 2:
            last["t"], last["v"] = now, adv.rssi
            print("  %s  %4d dBm  %s" % (time.strftime("%H:%M:%S"), adv.rssi, bar(adv.rssi)))

    print("Watching the signal for %d s (the Pawprint must be advertising: lights alternating white and blue)..." % seconds)
    async with bleak.BleakScanner(detection_callback=seen):
        await asyncio.sleep(seconds)
    print(sig.summary())
    return 0 if sig.values else 1


async def main():
    ap = argparse.ArgumentParser(description="Look at a DG-LAB Pawprint over Bluetooth and print what it says.")
    ap.add_argument("--seconds", type=float, default=20, help="how long to listen after connecting (default 20)")
    ap.add_argument("--find", type=float, default=15, help="how long to look for it (default 15)")
    ap.add_argument("--address", help="connect to this Bluetooth address (it must still look like a Pawprint once connected)")
    ap.add_argument("--scan-only", action="store_true", help="say what is in range and stop")
    ap.add_argument("--no-raw", action="store_true", help="do not switch on the raw sensor report; listen for events only")
    ap.add_argument("--signal", type=float, metavar="SECONDS", help="show a live signal-strength meter for this long, without connecting")
    ap.add_argument("--log", metavar="FILE", help="also write every signal reading and message to this CSV file")
    ap.add_argument("--test", choices=["events"], help="try the event modes in turn: press and release, motion, random reaction")
    ap.add_argument("--wait-file", metavar="FILE", help="with --phase angle, wait until this file exists before recording the resting posture (so the person can get into position first)")
    ap.add_argument("--from-config", type=int, default=0, metavar="N", help="with --phase voltage, skip the first N target ranges (to resume after a dropped link)")
    ap.add_argument("--phase", choices=["press", "longpress", "motion", "angle", "accel", "accel2", "accel3", "debounce", "release", "voltage", "reaction"], help="with --test events, run only this one (a connection that drops is easier to retry that way)")
    ap.add_argument("--selftest", action="store_true", help="test the decoding, with no Bluetooth")
    args = ap.parse_args()
    if args.selftest:
        return 0 if selftest() else 1
    try:
        import bleak
    except ImportError:
        print("This needs the bleak library: pip install bleak", file=sys.stderr)
        return 2

    log = Log(args.log)
    if args.signal:
        return await watch_signal(bleak, args.signal, args.address, log)
    signal = Signal()
    print("Looking for a Pawprint for up to %d s (hold its button until the lights alternate white and blue)..." % args.find)
    devices = await find(bleak, args.find, args.address, signal, log)
    if not devices:
        print("No Pawprint in range. It will not show while the DG-LAB app holds it: disconnect or forget it there first.")
        return 1
    for d, adv in devices:
        print("Found %s  name %r  signal %s dBm %s  services %s" % (d.address, adv.local_name or d.name, adv.rssi, bar(adv.rssi) if adv.rssi is not None else "", adv.service_uuids))
    if args.scan_only:
        return 0
    device = devices[0][0]

    got = []
    got_t = []

    current = {"rssi": None}
    link = Link()

    def on_notify(_char, data):
        got.append(bytes(data))
        got_t.append(time.monotonic())
        text = decode(bytes(data))
        if len(data) >= 9 and data[0] == 0xD0:
            link.add(data[2])
        sig_text = "  (%d dBm)" % current["rssi"] if current["rssi"] is not None else ""
        print("  <- %s   [%s]%s" % (text, bytes(data).hex(" "), sig_text))
        log.write("msg", current["rssi"] if current["rssi"] is not None else "", bytes(data), text)

    async def poll_signal():
        """Once a second, the signal strength BlueZ has for the connected Pawprint, if it has one."""
        said = False
        while True:
            r = bluez_rssi(device.address)
            if r is not None:
                current["rssi"] = r
                signal.add(r)
                log.write("link", r)
                if not said or r != getattr(poll_signal, "last", None):
                    print("  signal %4d dBm  %s" % (r, bar(r)))
                poll_signal.last, said = r, True
            elif not said and time.monotonic() - t0 > 3:
                print("  (BlueZ gives no signal strength for a connected device; only the strength heard while looking is available)")
                said = True
            await asyncio.sleep(1.0)

    t0 = time.monotonic()

    print("Connecting to %s ..." % device.address)
    gone = asyncio.Event()
    t_connected = {"t": None}

    def on_disconnect(_client):
        if t_connected["t"] is None:
            # BlueZ can report a disconnect while the connection is still being made (most likely left over from the previous
            # run's disconnect). If the connection really failed, connecting raises; otherwise the link is up.
            print("  (ignored a disconnect reported before the connection was made)")
            return
        if not gone.is_set():
            gone.set()
            when = time.monotonic() - t_connected["t"] if t_connected["t"] else 0
            last = got[-1].hex(" ") if got else "none"
            print("  !! DISCONNECTED after %.1f s connected (last message: %s)" % (when, last))

    async with bleak.BleakClient(device, timeout=20, disconnected_callback=on_disconnect) as client:
        t_connected["t"] = time.monotonic()
        names = {c.uuid.lower() for s in client.services for c in s.characteristics}
        print("Services:")
        for s in client.services:
            print("  %s" % s.uuid)
            for c in s.characteristics:
                print("      %s  %s" % (c.uuid, ",".join(c.properties)))
        if WRITE not in names or NOTIFY not in names:
            print("This does not have the Pawprint's characteristics (0x150A and 0x150B), so nothing is sent to it.", file=sys.stderr)
            return 1
        poller = asyncio.ensure_future(poll_signal())
        # Turning notifications on can fail the first time ("Unlikely Error"): try again, then send the vendor's required first
        # command (a 50) before trying once more, and say what happened if it still will not work.
        started = False
        for attempt in range(1, 5):
            try:
                await client.start_notify(NOTIFY, on_notify)
                started = True
                break
            except bleak.exc.BleakError as e:
                print("  could not turn notifications on (attempt %d): %s" % (attempt, e))
                if attempt == 2:
                    print("  -> 50 no trigger first, then trying again")
                    try:
                        await client.write_gatt_char(WRITE, NO_TRIGGER, response=False)
                    except bleak.exc.BleakError as e2:
                        print("  the write failed too: %s" % e2)
                await asyncio.sleep(0.8)
        if not started:
            print("Notifications would not turn on, so nothing can be read from this Pawprint. It may be held by another device, or need pairing first.", file=sys.stderr)
            poller.cancel()
            return 1
        # the vendor: send a 50 command at once after connecting, or the Pawprint may disconnect
        print("  -> 50 no trigger:  %s" % NO_TRIGGER.hex(" "))
        await client.write_gatt_char(WRITE, NO_TRIGGER, response=False)
        await asyncio.sleep(1.0)
        if args.test == "events":
            async def put(data):
                try:
                    await client.write_gatt_char(WRITE, data, response=False)
                    return True
                except bleak.exc.BleakError as e:
                    print("  (write failed, the link is gone: %s)" % e)
                    return False

            async def phase(title, instruction, command, seconds):
                print("\n=== %s ===\n%s" % (title, instruction))
                start = len(got)
                if gone.is_set():
                    print("  (skipped: not connected)")
                    return []
                print("  -> %s" % command.hex(" "))
                if await put(command):
                    try:
                        await asyncio.wait_for(gone.wait(), timeout=seconds)
                    except asyncio.TimeoutError:
                        pass
                    if not gone.is_set():
                        await put(NO_TRIGGER)
                        await asyncio.sleep(0.7)
                events = [tuple(g) for g in got[start:] if g and g[0] in (0x5A, 0x5B, 0x5C)]
                print("  %s: %d event messages (%s)" % (title, len(events), ", ".join(sorted({"%02X" % e[0] for e in events})) or "none"))
                return events
            ev1 = ev2 = ev3 = ev4 = []
            if args.phase in (None, "press"):
                ev1 = await phase("press and release", "PRESS and RELEASE the button several times, a second or two apart. Do not hold it down for long.", press_release_mode(), 22)
            if args.phase == "longpress":
                print("\nWatching whether a long press drops the link; the line below says when it does.")
                ev1 = await phase("long press", "HOLD the button down for about 10 seconds, release, wait 5 seconds, then HOLD it for 20 seconds.", press_release_mode(), 50)
                print("RESULT, long press: link %s" % ("DROPPED during the test" if gone.is_set() else "held through both long presses"))
            if args.phase in (None, "motion"):
                ev2 = await phase("motion", "SHAKE it firmly a few times, with a pause between, then tilt it slowly.", motion_mode(), 22)
            async def wait_go(step, what):
                """With --wait-file F: wait until the file F (step 1), F2 (step 2), F3 (step 3) exists."""
                if not args.wait_file:
                    return
                path = args.wait_file + ("" if step == 1 else str(step))
                print("WAITING-FOR-GO-%d: %s Waiting for the file %s" % (step, what, path))
                sys.stdout.flush()
                while not os.path.exists(path) and not gone.is_set():
                    await asyncio.sleep(0.3)
                if not os.path.exists(path):
                    print("LINK LOST while waiting for the go-ahead, so this test is cancelled")
                else:
                    print("GO-%d RECEIVED" % step)
                sys.stdout.flush()
            async def say(text):
                """Speak a cue (the person is watching the Pawprint, not the screen); also printed. Silent if no speech is available."""
                print("  CUE: %s" % text)
                sys.stdout.flush()
                try:
                    await asyncio.create_subprocess_exec("spd-say", text, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL)
                except OSError:
                    pass

            async def guided(steps, lead=4.0):
                """Run (label, spoken cue, seconds) steps in order, speaking each. Returns (label, start, end) in monotonic time."""
                t_first = time.monotonic()      # events that arrive as the command is applied, before the first cue, count for the first step
                await say("Get ready")
                await asyncio.sleep(lead)
                slots = []
                for label, cue, seconds, *stop in steps:
                    t = t_first if not slots else time.monotonic()
                    await say(cue)
                    if stop:                      # (seconds after which to say stop, what to say)
                        await asyncio.sleep(stop[0][0])
                        await say(stop[0][1])
                        await asyncio.sleep(seconds - stop[0][0])
                    else:
                        await asyncio.sleep(seconds)
                    slots.append((label, t, time.monotonic()))
                await say("Done")
                return slots

            def in_slot(times, items, slot, late=0.8):
                """The items whose arrival time falls in the slot (a little late is allowed for the reply)."""
                return [x for t, x in zip(times, items) if slot[1] <= t < slot[2] + late]

            if args.phase == "accel3":
                await wait_go(1, "reading the trigger's own acceleration value. Put it down on a surface and leave it still, then follow the voice.")
                print("\n=== accel3: with threshold 0 and mapping range 255 the event parameter IS the trigger's reading ===")
                n0 = len(got)
                if await put(motion_mode(above=0, mapping=255)):
                    slots = await guided([("still", "put it down and keep it still", 8.0), ("slow", "pick it up and move it slowly", 6.0), ("still 2", "put it down and keep it still", 6.0), ("tilt", "tilt it slowly without shaking", 6.0), ("hard", "shake it hard", 5.0)], lead=2.5)
                    await put(NO_TRIGGER)
                    await asyncio.sleep(0.7)
                    msgs, mt = got[n0:], got_t[n0:]
                    for sl in slots:
                        vals = [m[3] for m in in_slot(mt, msgs, sl, late=0.3) if m and m[0] in (0x5A, 0x5C)]
                        print("  %-8s trigger reading: %s" % (sl[0], ("min %d, max %d, %d reports: %s" % (min(vals), max(vals), len(vals), vals[:24])) if vals else "no reports (it did not fire)"))
                print("RESULT, accel3: done")
            if args.phase == "voltage":
                await wait_go(1, "the voltage trigger, with NOTHING plugged into the USB-C port. No action is needed from you; leave it on a table.")
                print("\n=== voltage: nothing connected, idle reading about byte 80 in raw reports ===")
                before = len(got)
                if await put(RAW_SENSOR):
                    await asyncio.sleep(3.5)
                idle = [r[8] for r in got[before:] if len(r) >= 9 and r[0] == 0xD0]
                print("  raw voltage byte, trigger off: %s" % (("min %d, max %d, most common %d" % (min(idle), max(idle), max(set(idle), key=idle.count))) if idle else "no reports"))
                configs = [("pull-up on,  target 60 to 100 (should contain the idle reading)", 0, 60, 100), ("pull-up on,  target 0 to 50 (idle above it)", 0, 0, 50),
                           ("pull-up on,  target 110 to 200 (idle below it)", 0, 110, 200), ("pull-up on,  target 70 to 90", 0, 70, 90),
                           ("pull-up OFF, target 60 to 100", 1, 60, 100), ("pull-up OFF, target 0 to 10", 1, 0, 10)]
                for name, pull, lo, hi in configs[args.from_config:]:
                    n0 = len(got)
                    if not await put(voltage_mode(7, pull, lo, hi, 50)):
                        break
                    await asyncio.sleep(5.0)
                    ev = [m for m in got[n0:] if m and m[0] in (0x5A, 0x5B, 0x5C)]
                    on = [m[3] for m in ev if m[0] == 0x5A]
                    ch = [m[3] for m in ev if m[0] == 0x5C]
                    print("  %-62s 5A %s  5C %s  5B %d" % (name, on or "none", ch[:10] or "none", sum(1 for m in ev if m[0] == 0x5B)))
                await put(NO_TRIGGER)
                print("RESULT, voltage: done")
            if args.phase == "release":
                await wait_go(1, "the release trigger. At each call press the button and HOLD it, and let go only when the voice says release. Hold it ready.")
                print("\n=== release: the press/release trigger set to fire on RELEASE (event 20) ===")
                n0 = len(got)
                if await put(press_release_mode(release=True)):
                    steps = [("short %d" % n, "press and hold the button", 5.0, (2.5, "release now")) for n in (1, 2, 3)] + [("long", "press and hold the button", 10.0, (7.0, "release now"))]
                    slots = await guided(steps, lead=2.5)
                    await put(NO_TRIGGER)
                    await asyncio.sleep(0.7)
                    for sl, st in zip(slots, steps):
                        rel = st[3][0]
                        evs = [(t - sl[1], m) for t, m in zip(got_t[n0:], got[n0:]) if m and m[0] in (0x5A, 0x5B, 0x5C) and sl[1] <= t < sl[2] + 0.8]
                        txt = ", ".join("%.1fs %s%s" % (dt, {0x5A: "5A", 0x5B: "5B", 0x5C: "5C"}[m[0]], (" p%d" % m[3]) if m[0] != 0x5B else "") for dt, m in evs)
                        first_on = next((dt for dt, m in evs if m[0] == 0x5A), None)
                        verdict = "no event" if first_on is None else ("fired AFTER the release cue (at %.1fs, release cued at %.1fs)" % (first_on, rel) if first_on >= rel else "fired BEFORE the release cue, so on the press")
                        print("  %-8s %s  ->  %s" % (sl[0], verdict, txt or "nothing"))
                print("RESULT, release: done")
            if args.phase in ("accel2", "debounce"):
                async def run_cfg(cmd, steps, lead=2.5):
                    n0 = len(got)
                    if not await put(cmd):
                        return None
                    slots = await guided(steps, lead=lead)
                    await put(NO_TRIGGER)
                    await asyncio.sleep(0.7)
                    return slots, got[n0:], got_t[n0:]

                def counts(res, sl):
                    msgs, mt = res[1], res[2]
                    inside = [m for m in in_slot(mt, msgs, sl) if m and m[0] in (0x5A, 0x5B)]
                    return sum(1 for m in inside if m[0] == 0x5A), sum(1 for m in inside if m[0] == 0x5B)

                if args.phase == "accel2":
                    await wait_go(1, "step 1 of 2, the 'below' trigger at three thresholds. Put it down on a surface. A voice will say when to keep it still and when to move it.")
                    print("\n=== accel2 step 1: 'below' at thresholds 10, 40 and 100 (no debounce) ===")
                    good = 0
                    for thr in (10, 40, 100):
                        res = await run_cfg(motion_mode(above=thr, below=True), [("still", "put it down and keep it still", 5.0), ("moving", "pick it up and move it about", 4.0)])
                        if res is None:
                            break
                        on, off = counts(res, res[0][0])
                        on2, off2 = counts(res, res[0][1])
                        good += on > 0
                        print("  below %-3d  still: %d on, %d off   moving: %d on, %d off" % (thr, on, off, on2, off2))
                    print("RESULT, accel2 below: fired while still at %d of 3 thresholds" % good)
                await wait_go(1 if args.phase == "debounce" else 2, "the debounce test: five configurations, three calls each. At each call shake it ONCE, hard, and stop when the voice says so. Hold it ready.")
                print("\n=== debounce: threshold 84 above, ONE hard shake per call, three calls per configuration ===")
                hard = [("hard %d" % n, "shake once, hard, now", 4.5, (1.0, "and stop")) for n in (1, 2, 3)]
                for on_d, off_d in ((0, 0), (0, 3), (3, 0), (3, 3), (0, 7)):
                    res = await run_cfg(motion_mode(above=84, on_debounce=on_d, off_debounce=off_d), hard)
                    if res is None:
                        break
                    per = [counts(res, sl)[0] for sl in res[0]]
                    print("  debounce on %.1f s / off %.1f s: 5A per shake %s (total %d)" % (on_d / 10, off_d / 10, per, sum(per)))
                print("RESULT, accel2 debounce: done")
            if args.phase == "accel":
                shakes = [("gentle %d" % n, "gentle shake", 4.0) for n in (1, 2, 3)] + [("medium %d" % n, "medium shake", 4.0) for n in (1, 2, 3)] + [("hard %d" % n, "hard shake", 4.0) for n in (1, 2, 3)]
                await wait_go(1, "step 1 of 3, measuring your shakes. A voice will tell you each shake: gentle, medium or hard, 4 seconds apart. Hold it ready.")
                print("\n=== accel step 1: measuring ===")
                before = len(got)
                if await put(RAW_SENSOR):
                    slots = await guided(shakes)
                    print("  per-shake peak of the acceleration byte:")
                    peaks = []
                    for sl in slots:
                        vals = [r[4] for r in in_slot(got_t[before:], got[before:], sl) if len(r) >= 9 and r[0] == 0xD0]
                        peaks.append(max(vals) if vals else 0)
                        print("    %-9s peak %3d" % (sl[0], peaks[-1]))
                    thr = threshold_between(peaks)
                    if thr is None:
                        print("  RESULT, accel: too few shakes registered, no threshold can be chosen; stopping")
                    else:
                        print("  threshold chosen between the 3 weakest and the rest: %d" % thr)
                        await wait_go(2, "step 2 of 3, the retest with the trigger on, same voice cues. Hold it ready.")
                        n_before = len(got)
                        if await put(motion_mode(above=thr)):
                            slots2 = await guided(shakes)
                            await put(NO_TRIGGER)
                            await asyncio.sleep(0.7)
                            msgs, mt = got[n_before:], got_t[n_before:]
                            print("  retest, trigger above %d (a shake is expected to fire when its step 1 peak was above %d):" % (thr, thr))
                            right = 0
                            for sl, pk in zip(slots2, peaks):
                                on = [m[3] for m in in_slot(mt, msgs, sl) if m and m[0] == 0x5A]
                                want = pk > thr
                                right += (bool(on) == want)
                                print("    %-9s step-1 peak %3d  expected %-9s fired %-3s %s" % (sl[0], pk, "to fire" if want else "not fire", "yes" if on else "no", ("parameter %s" % on) if on else ""))
                            print("RESULT, accel retest: %d of %d shakes behaved as the first measurement predicted" % (right, len(slots2)))
                        await wait_go(3, "step 3 of 3, the 'below' trigger. A voice will say when to keep it still and when to pick it up and move it.")
                        n_before = len(got)
                        if await put(motion_mode(above=3, below=True, on_debounce=3, off_debounce=3)):
                            moves = [("still 1", "put it down and keep it still", 6.0), ("moving 1", "pick it up and move it about", 4.0), ("still 2", "put it down and keep it still", 6.0), ("moving 2", "pick it up and move it about", 4.0)]
                            slots3 = await guided(moves)
                            await put(NO_TRIGGER)
                            await asyncio.sleep(0.7)
                            msgs, mt = got[n_before:], got_t[n_before:]
                            print("  'below 3' trigger (expected: 5A during the still steps, 5B soon after the moving steps begin):")
                            good = 0
                            for sl in slots3:
                                kinds = sorted({"5A" if m[0] == 0x5A else "5B" for m in in_slot(mt, msgs, sl) if m and m[0] in (0x5A, 0x5B)})
                                want = "5A" if sl[0].startswith("still") else "5B"
                                good += want in kinds
                                print("    %-9s messages: %-10s expected %s" % (sl[0], ", ".join(kinds) or "none", want))
                            print("RESULT, accel below 3: %d of %d steps showed the expected event" % (good, len(slots3)))
            if args.phase == "angle":
                print("\n=== angle: finding the resting posture ===\nPut the Pawprint in the posture you want to count as 'normal' and HOLD IT STILL for 5 seconds.")
                if args.wait_file:
                    print("WAITING-FOR-GO: connected; get into position, then say so. Waiting for the file %s" % args.wait_file)
                    sys.stdout.flush()
                    while not os.path.exists(args.wait_file) and not gone.is_set():
                        await asyncio.sleep(0.3)
                    print("RECORDING-RESTING-ANGLES: hold still now for 5 seconds")
                    sys.stdout.flush()
                before = len(got)
                if await put(RAW_SENSOR):
                    await asyncio.sleep(5.5)
                rest = median_angles(got[before:])
                if rest is None:
                    print("  no D0 reports arrived, so the resting posture is not known; stopping")
                else:
                    ranges = ranges_around(rest)
                    print("  resting angles X %d Y %d Z %d; the allowed ranges are X %s, Y %s, Z %s" % (rest + tuple(ranges)))
                    ev4 = await phase("angle", "Keep it STILL for 5 seconds (no event expected). Then TILT it well over to one side and hold it for 3 seconds, put it back, wait 3 seconds, and tilt it a different way. Repeat once more.", angle_mode(ranges), 40)
                    print("RESULT, angle: %s" % ("fired %d time(s), cleared %d time(s)" % (sum(1 for e in ev4 if e[0] == 0x5A), sum(1 for e in ev4 if e[0] == 0x5B)) if any(e[0] == 0x5A for e in ev4) else "never fired"))
            if args.phase in (None, "reaction"):
                print("\nThe random-reaction test: when the lights go GREEN, do NOT press. When they go RED, press the button once to clear it. It repeats.")
                ev3 = await phase("random reaction", "Lights green: leave it alone. Lights red: press once. Let it run through two or three rounds.", reaction_mode(), 45)
            if ev3:
                print("\nRESULT, random-reaction byte order: " + which_order(ev3))
            if ev1:
                print("RESULT, press/release: %s" % ("press gave 5A, release gave 5B" if any(e[0] == 0x5A for e in ev1) and any(e[0] == 0x5B for e in ev1) else "did not see both 5A and 5B"))
            if ev2:
                print("RESULT, motion: %s" % ("fired %d time(s)" % sum(1 for e in ev2 if e[0] == 0x5A) if any(e[0] == 0x5A for e in ev2) else "never fired at the threshold of 40"))
        else:
            if not args.no_raw:
                print("  -> 50 raw sensor reports (D0):  %s" % RAW_SENSOR.hex(" "))
                await client.write_gatt_char(WRITE, RAW_SENSOR, response=False)
            print("Listening for %d s. Press the button, tilt it, shake it..." % args.seconds)
            await asyncio.sleep(args.seconds)
        if not gone.is_set():
            print("  -> 50 no trigger again, then disconnecting")
            try:
                await client.write_gatt_char(WRITE, NO_TRIGGER, response=False)
                await asyncio.sleep(0.5)
                await client.stop_notify(NOTIFY)
            except bleak.exc.BleakError:
                pass
        poller.cancel()
    log.close()
    print(signal.summary())
    print(link.summary())
    kinds = sorted({g[0] for g in got})
    print("\nGot %d messages; kinds seen: %s" % (len(got), ", ".join("0x%02X" % k for k in kinds) or "none"))
    return 0 if got else 1


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
