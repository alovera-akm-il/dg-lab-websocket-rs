#!/usr/bin/env python3
"""Builds mockups/full-page.html: the console page as web/ has it, running on its design-preview backend, with
Backoff, Defer and Cooldown added (full-page.js). One self-contained file; nothing under web/ is changed.
Bootstrap, jQuery and the font come from public CDNs. Every patch must match exactly once, so a change to web/
that would break the mockup stops the build."""
import json
import pathlib
import re
import urllib.parse

ROOT = pathlib.Path(__file__).resolve().parent.parent
WEB = ROOT / "web"
read = lambda p: (WEB / p).read_text()


def patch(text, old, new):
    assert text.count(old) == 1, f"expected exactly one of: {old!r} ({text.count(old)} found)"
    return text.replace(old, new)


def inline(js):
    assert "</script" not in js.lower()
    return "<script>\n" + js + "\n</script>\n"


# ---------- the preview backend, taught about the three buttons ----------
mock = read("js/mock-backend.js")
mock = patch(mock, "'coyote-mock-saved-v3'", "'coyote-mock-holds-saved'")
mock = patch(mock, "'coyote-mock-config-v1'", "'coyote-mock-holds-config'")

# the sample playlist: 30, 15, 5 and 10 minutes, with A at 20, 75, 90 and 20
items = lambda lv: "[" + ", ".join(f"item('{wf}', {d}, {l})" for wf, d, l in
                                   zip(["BREATHING", "TIDE", "HEARTBEAT", "PULSE"], [1800, 900, 300, 600], lv)) + "]"
start = mock.index("  state.playlists.A = newPlaylist(")
end = mock.index("  // ---------- helpers ----------")
mock = (mock[:start]
        + f"  state.playlists.A = newPlaylist('once', 'playing', 1, 60, {items([0, 55, 70, 0])});\n"
        + f"  state.playlists.B = newPlaylist('once', 'playing', 1, 60, {items([0, 40, 55, 0])});\n\n"
        + mock[end:])
mock = patch(mock, "base: 18, level: 18, target: 18", "base: 20, level: 75, target: 75")
mock = patch(mock, "base: 12, level: 12, target: 12", "base: 15, level: 55, target: 55")
mock = patch(mock, "length: 1800,                // seconds", "length: 3600,                // seconds")
mock = patch(mock, "elapsed: 312", "elapsed: 1860")
sample = lambda lv: "{ mode: 'once', base: %d, items: [%s] }" % (lv[0], ", ".join(
    f"{{ wf: '{wf}', dur: {d}, level: {l} }}" for wf, d, l in
    zip(["BREATHING", "TIDE", "HEARTBEAT", "PULSE"], [1800, 900, 300, 600], lv[1])))
mock = patch(mock, "      sessions: [\n", "      sessions: [\n        { name: 'Endurance sample', length: 3600, A: "
             + sample((20, [0, 55, 70, 0])) + ", B: " + sample((15, [0, 40, 55, 0])) + " },\n")

qr = ('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 240 240"><rect width="240" height="240" fill="#fff"/>'
      '<rect x="8" y="8" width="224" height="224" fill="none" stroke="#888" stroke-dasharray="8 6"/>'
      '<text x="120" y="126" text-anchor="middle" font-family="sans-serif" font-size="18" fill="#555">Sample code</text></svg>')
mock = patch(mock, "url: 'ws://192.168.1.133:4000/v4?tid=9f3a21c4'", "url: 'ws://192.168.1.20:4000/v4?tid=00000000'")
mock = patch(mock, "qr: 'mock/qr.svg'", "qr: 'data:image/svg+xml," + urllib.parse.quote(qr) + "'")
mock = patch(mock, "ip: '192.168.1.133'", "ip: '192.168.1.20'")

mock = patch(mock, "    // A held playlist keeps its item,",
             "    if (it && window.Hold.atBase(ch, it.id)) return c.base;\n    // A held playlist keeps its item,")
mock = patch(mock, "if (state.link !== 'ready') return 0;\n    if (o",
             "if (state.link !== 'ready') return 0;\n    var hv = window.Hold.output(ch);\n    if (hv !== null) return hv;\n    if (o")
mock = patch(mock, "    return { busy: busy, advanced: advanced };",
             "    if (window.Hold.advance(dt)) advanced = busy = true;\n    if (window.Hold.active()) busy = true;\n    return { busy: busy, advanced: advanced };")
mock = patch(mock, "    stopAll: function () {",
             "    holdPress: function (a) {\n      if (state.link !== 'ready') return;\n      CHS.forEach(function (ch) { if (window.Hold.takes(ch, a.kind)) { cancelOverride(ch); window.Hold.press(ch, a.kind); } });\n    },\n"
             "    holdEnd: function () { window.Hold.end(); },\n    holdChanged: function () {},\n\n    stopAll: function () {")
mock = patch(mock, "  root.Backend = {", "  window.Hold.attach(state, plainTarget);\n\n  root.Backend = {")

# ---------- the page's own code, told where the levels now come from ----------
app = read("js/app.js")
app = patch(app, "var sent = Backend.send(cmd, arg) !== false;",
            "var sent = Backend.send(cmd, arg);\n    if (sent === 'refused') return false;\n    sent = sent !== false;")
app = patch(app, "return anyPlaying() || anyOverride() || sessionRunning(); }",
            "return anyPlaying() || anyOverride() || sessionRunning() || window.Hold.active(); }")
app = patch(app, "ampScale(effLevel(ch, it)), key: 'pl' + loc.i",
            "ampScale(window.Hold.at(ch, o, effLevel(ch, it))), key: 'pl' + loc.i")
app = patch(app, "status = p.status === 'playing' ? 'Playing at ' + effLevel(ch, it) : p.status === 'paused' ? 'Paused' : 'Stopped';",
            "status = window.Hold.label(ch) || (p.status === 'playing' ? 'Playing at ' + effLevel(ch, it) : p.status === 'paused' ? 'Paused' : 'Stopped');")
app = patch(app, "      $c.find('[data-level]').text(c.base);\n      $c.find('[data-set]').text(cap);",
            "      cap = window.Hold.label(ch) || cap;\n      $c.find('[data-level]').text(c.base);\n      $c.find('[data-set]').text(cap);")
app = patch(app, "$('#btnOvSend').prop('disabled', ovf.box === 'all' ? !anyReady : notReady);",
            "$('#btnOvSend').prop('disabled', ovf.box === 'all' ? !anyReady : notReady);\n    window.Hold.lock();")
app = patch(app, "    if (!/[?&]mock\\b/.test(location.search)) { $('#mockbar').remove(); $('body').css('padding-bottom', 0); }\n", "")
waves = "$.Deferred().resolve(window.WAVEFORMS).promise()"
app = patch(app, "$.getJSON('data/waveforms.json')", waves)
rules = patch(read("js/pawprint-rules.js"), "$.getJSON('data/waveforms.json')", waves)

# ---------- the page ----------
html = read("index.html")
css, n = re.subn(r"@font-face \{.*?\}\n", "", read("css/app.css"), count=1, flags=re.S)
assert n == 1 and "url(" not in css

EXTRA_CSS = """
/* mockup: the Backoff, Defer and Cooldown panel */
.holds [hidden] { display: none !important; }
.hold-body { padding: 14px 24px 16px; }
.hold-dock { position: fixed; left: 12px; right: 12px; bottom: 62px; max-width: 900px; margin: 0 auto; z-index: 1025; display: flex; align-items: center; gap: 14px; padding: 12px; background: var(--surface); border: 3px solid var(--caution); border-radius: var(--r-panel); box-shadow: 0 14px 36px -10px rgba(0,0,0,.55); }
.hold-dock[hidden], .hold-dock [hidden] { display: none !important; }
.hold-rows { flex: 1; min-width: 0; display: grid; gap: 8px; }
.hold-row { display: flex; align-items: center; gap: 12px; }
.hold-left { font-size: 30px; line-height: 1; min-width: 2.4em; }
.hold-text { font-weight: 560; min-width: 0; line-height: 1.35; }
.hold-end { font: inherit; font-size: 21px; font-weight: 700; min-height: 68px; min-width: 240px; padding: 0 22px; border: 0; border-radius: 14px; background: var(--caution); color: #fff; }
:root[data-bs-theme="dark"] .hold-end { color: #201001; }
.hold-end:hover:not(:disabled) { filter: brightness(1.08); }
.hold-end:disabled { background: var(--sunk); color: var(--ink-2); border: 2px dashed var(--caution); }
body.holding { padding-bottom: 250px; }
body.holding .toast-zone { bottom: 220px; }
@media (max-width: 600px) { .hold-dock { flex-direction: column; align-items: stretch; gap: 10px; padding: 10px; } .hold-left { font-size: 24px; } .hold-text { font-size: 13px; } .hold-end { min-width: 0; min-height: 56px; } body.holding { padding-bottom: 320px; } }
.hold-acts { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 10px; align-items: start; }
.act { font: inherit; color: var(--ink); background: var(--surface); border: 2px solid var(--line-strong); border-radius: 16px; width: 100%; min-height: 68px; }
.act strong { font-size: 21px; font-weight: 660; font-stretch: 88%; }
.act:hover:not(:disabled) { border-color: var(--ink); background: var(--sunk); }
.act:disabled { opacity: 0.4; }
.act[data-on="true"] { border-color: var(--caution); background: color-mix(in srgb, var(--caution) 14%, var(--surface)); }
.chip { display: block; width: fit-content; margin: 6px auto 0; font-size: 12.5px; font-weight: 650; padding: 2px 10px; border-radius: 99px; border: 1.5px solid var(--line-strong); }
.chip[data-side="above"] { border-color: var(--caution); background: color-mix(in srgb, var(--caution) 16%, transparent); }
.tipw { position: relative; display: block; }
.tip { position: absolute; bottom: calc(100% + 8px); left: 50%; transform: translateX(-50%); width: max-content; max-width: min(250px, 70vw); padding: 8px 11px; border-radius: 9px; background: var(--ink); color: var(--paper); font-size: 13px; line-height: 1.4; text-align: center; pointer-events: none; visibility: hidden; z-index: 10; }
.tipw:first-child .tip { left: 0; transform: none; }
.tipw:last-child .tip { left: auto; right: 0; transform: none; }
.tipw:has(:focus-visible) .tip { visibility: visible; }
@media (hover: hover) { .tipw:hover .tip { visibility: visible; } }
#holdHelp, #holdHelpText { display: none; }
#holdHelpText { margin: 0; }
#holdHelpText dt { font-size: 13px; font-weight: 650; margin-top: 8px; }
#holdHelpText dd { font-size: 13px; color: var(--ink-2); margin: 0; }
@media (hover: none), (max-width: 600px) { #holdHelp { display: inline-flex; margin-top: 10px; } #holdHelpText:not([hidden]) { display: block; } }
.hold-set { border-top: 1px solid var(--line); padding-top: 14px; grid-template-columns: repeat(auto-fit, minmax(175px, 1fr)); }
.hold-set .seg button { white-space: nowrap; }
.hold-foot { padding: 4px 24px 20px; }
@media (max-width: 991.98px) { #holds { order: 1; } }
@media (max-width: 767.98px) { .hold-body { padding: 12px 18px 14px; } .hold-foot { padding: 4px 18px 18px; } .act strong { font-size: 18px; } }
"""

html = patch(html, '<link rel="stylesheet" href="vendor/bootstrap/bootstrap.min.css">',
             '<link rel="stylesheet" href="https://cdnjs.cloudflare.com/ajax/libs/bootstrap/5.3.8/css/bootstrap.min.css">\n'
             '  <link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Bricolage+Grotesque:opsz,wdth,wght@12..96,75..100,200..800&display=swap">')
html = patch(html, '<link rel="stylesheet" href="css/app.css">', "<style>\n" + css + EXTRA_CSS + "  </style>")
html = patch(html, "<title>Coyote console</title>",
             "<title>Coyote console with Backoff, Defer and Cooldown</title>\n  <meta name=\"claude:search\" content=\"A clickable mockup of "
             "the whole Coyote console page with three added buttons, Backoff, Defer and Cooldown, and their live settings. It runs on "
             "sample data in the browser and is not connected to anything.\">")

# the preview bar says what this is, and keeps only the clock speed
a = html.index('<div class="mockbar" id="mockbar">')
b = html.index('<script src="vendor/jquery/jquery.min.js">')
html = (html[:a]
        + '<div class="mockbar" id="mockbar">\n  <span>Mockup, not connected to a box. Clock speed</span>\n'
        + '  <div class="btn-group btn-group-sm" role="group" aria-label="Clock speed">\n'
        + "".join(f'    <button type="button" class="btn btn-quiet" data-mock-speed="{n}">{n}&times;</button>\n' for n in (1, 5, 20))
        + "  </div>\n</div>\n\n" + html[b:])

waveforms = json.dumps(json.loads(read("data/waveforms.json")), separators=(",", ":"))
scripts = ('<script src="https://cdnjs.cloudflare.com/ajax/libs/jquery/3.7.1/jquery.min.js"></script>\n'
           '<script src="https://cdnjs.cloudflare.com/ajax/libs/bootstrap/5.3.8/js/bootstrap.bundle.min.js"></script>\n'
           + inline("window.WAVEFORMS = " + waveforms + ";")
           + inline(read("js/waveform.js"))
           + inline((ROOT / "mockups/full-page.js").read_text())
           + inline(mock)
           + inline("window.Hold.wrap(window.Backend);")
           + inline(app)
           + inline(read("js/mock-pawprint.js"))
           + inline(read("js/pawprint.js"))
           + inline(rules))
a = html.index('<script src="vendor/jquery/jquery.min.js">')
last = '<script src="js/pawprint-rules.js"></script>\n'
b = html.index(last) + len(last)
html = html[:a] + scripts + html[b:]
assert 'src="js/' not in html and 'href="vendor/' not in html

out = ROOT / "mockups/full-page.html"
out.write_text(html)
print(out, len(html.encode()), "bytes")
