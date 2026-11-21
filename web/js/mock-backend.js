/* Stand-in for the Rust server, so the page can be designed and clicked through on its own.
 *
 * The real backend will expose the same two calls over a WebSocket:
 *   Backend.subscribe(fn)      fn receives {t:'state', state} and {t:'tick', clockRate, session, playlists, overrides}
 *   Backend.send(cmd, arg)     fire-and-forget commands
 * and the same state shape, so app.js does not change when this file is swapped out.
 *
 * Model:
 *   - Each channel (A, B) has a base level, set by the person.
 *   - Each channel has its own playlist. Items carry a level *relative to the base*, so the output while an item
 *     plays is clamp(base + item.level, 0, ceiling). Playlists run once, loop, or shuffle.
 *   - A session runs both playlists for a length (or until stopped). It saves the item levels and, per channel, the base level.
 *   - A channel can run an override on top of all that: it holds the playlist and temporarily adds or removes an
 *     amount (+ or -) from the channel's level, then hands the channel back.
 *   - Settings (the max intensity) and UI preferences live in config.json; saved playlists, sessions and override
 *     presets are one file each. Here all of that is localStorage; on the server it is ~/.config/dg-lab-websocket/.
 *     config.json also holds an index of the saved names and their file slugs, which the mock mirrors in state.config.
 */
(function (root) {
  'use strict';

  var CHS = ['A', 'B'];
  var STORE_KEY = 'coyote-mock-saved-v3';
  var CONFIG_KEY = 'coyote-mock-config-v1';
  var HARDWARE_MAX = 200;                    // the Coyote 3.0's highest channel intensity
  var subs = [];
  var lastTick = performance.now();
  var seq = 0;
  var uid = function () { return 'i' + (++seq) + Math.random().toString(36).slice(2, 5); };
  var item = function (wf, dur, level) { return { id: uid(), wf: wf, dur: dur, level: level || 0 }; };

  function loadSaved() {
    try {
      var raw = localStorage.getItem(STORE_KEY);
      if (raw) return JSON.parse(raw);
    } catch (e) {}
    var pl = function (name, mode, items) { return { name: name, mode: mode, items: items.map(function (i) { return { wf: i[0], dur: i[1], level: i[2] }; }) }; };
    return {
      playlists: [
        pl('Warm-up', 'once', [['BREATHING', 30, 0], ['TIDE', 45, 4], ['CLIMB', 30, 6]]),
        pl('Slow build', 'loop', [['CLIMB', 40, 0], ['PULSE', 30, 5], ['TIDE', 60, 8]]),
        pl('Heartbeat set', 'shuffle', [['HEARTBEAT', 60, 0], ['RHYTHM', 45, -3], ['AIR_WAVES', 45, 3]])
      ],
      sessions: [
        {
          name: 'Evening routine', length: 1800,
          A: { mode: 'loop', items: [{ wf: 'BREATHING', dur: 60, level: 0 }, { wf: 'TIDE', dur: 120, level: 5 }, { wf: 'HEARTBEAT', dur: 90, level: -3 }] },
          B: { mode: 'shuffle', items: [{ wf: 'CLIMB', dur: 90, level: 0 }, { wf: 'RHYTHM', dur: 60, level: 4 }] }
        },
        {
          name: 'Short test', length: 600,
          A: { mode: 'once', items: [{ wf: 'TIDE', dur: 60, level: 0 }, { wf: 'PULSE', dur: 45, level: 6 }] },
          B: { mode: 'once', items: [] }
        }
      ],
      overrides: [
        { name: 'Quick surge', ch: 'AB', delta: 15, dur: 5, wf: 'SHADE', every: 0, times: 0 },
        { name: 'Reminder tap', ch: 'A', delta: 10, dur: 3, wf: 'BUBBLE', every: 45, times: 0 },
        { name: 'Ease off', ch: 'AB', delta: -10, dur: 20, wf: 'SHADE', every: 0, times: 0 }
      ]
    };
  }
  function persist() { try { localStorage.setItem(STORE_KEY, JSON.stringify(state.saved)); } catch (e) {} }

  // config.json: the max intensity and the UI preferences (so they follow you across devices)
  function loadConfig() {
    var d = {
      maxIntensity: HARDWARE_MAX,
      buttons: [null, null, null, null, null, null, null, null, null, null],
      prefs: { theme: 'system', libDur: 30, ovForm: { ch: 'AB', delta: 15, dur: 5, wf: 'SHADE', repeat: false, every: 30, times: 0 } }
    };
    try {
      var c = JSON.parse(localStorage.getItem(CONFIG_KEY));
      if (c) { d.maxIntensity = clamp(Math.round(c.maxIntensity) || HARDWARE_MAX, 1, HARDWARE_MAX); Object.assign(d.prefs, c.prefs || {}); if (Array.isArray(c.buttons) && c.buttons.length === 10) d.buttons = c.buttons; }
    } catch (e) {}
    return d;
  }
  function persistConfig() {
    try { localStorage.setItem(CONFIG_KEY, JSON.stringify({ maxIntensity: state.limits.ceiling, prefs: state.prefs, buttons: state.buttons })); } catch (e) {}
  }
  /** What config.json keeps for easy loading: each saved item's name and the slug its file is named after. */
  function slugify(name) { return String(name).toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '') || 'untitled'; }
  function libraryIndex() {
    var out = {};
    ['playlists', 'sessions', 'overrides'].forEach(function (kind) {
      var used = {};
      out[kind] = state.saved[kind].map(function (it) {
        var slug = slugify(it.name), n = 1, base = slug;
        while (used[slug]) slug = base + '-' + (++n);
        used[slug] = true;
        return { name: it.name, slug: slug };
      });
    });
    return out;
  }

  function newPlaylist(mode, status, cursorIdx, pos, items) {
    var p = { name: null, dirty: false, held: false, done: false, mode: mode, status: status, index: 0, cursor: 0, pos: pos, order: [], nextOrder: [], items: items };
    rebuild(p, items[cursorIdx] && items[cursorIdx].id);
    return p;
  }

  var config = loadConfig();

  var state = {
    link: 'ready',                 // waiting | attached | ready
    clockRate: 1,                  // preview only: lets the clocks run faster than real time
    pairing: {
      url: 'ws://192.168.1.133:4000/v4?tid=9f3a21c4',
      qr: 'mock/qr.svg',
      controllerId: '9f3a21c4',
      iface: 'wlp0s20f3',
      ip: '192.168.1.133'
    },
    // Preview the app's answers with ?mock&ping=slow or ?mock&ping=silent
    app: { clientId: 'c41e7b08', ping: previewPing() },
    buttons: config.buttons,
    phone: { press: null },
    device: { name: 'Coyote 3.0', slotId: 'slot-0', battery: new URLSearchParams(location.search).get('battery') === '0' ? null : 82 },
    limits: { ceiling: config.maxIntensity, hardware: HARDWARE_MAX },   // ceiling is saved in config.json and editable in the UI
    prefs: config.prefs,
    // base: what the person set. level: what the box reports. target: what the controller is steering the box toward.
    channels: { A: { base: 18, level: 18, target: 18, circuit: 2, limit: previewLimit('A') }, B: { base: 12, level: 12, target: 12, circuit: 2, limit: previewLimit('B') } },
    saved: loadSaved(),
    session: {
      name: null,                  // saved session this was loaded from or saved as
      dirty: false,                // edited since
      length: 1800,                // seconds; 0 = until stopped
      status: 'running',           // stopped | running | paused | finished
      elapsed: 312
    },
    playlists: { A: null, B: null },
    // null, or { wf, delta, dur, every, times, runIndex, phase: 'active' | 'waiting', elapsed, nextIn }; delta is + or - on the level
    overrides: { A: null, B: null }
  };
  state.playlists.A = newPlaylist('loop', 'playing', 1, 12.4, [item('BREATHING', 45, 0), item('TIDE', 60, 6), item('HEARTBEAT', 30, -4), item('PULSE', 30, 10)]);
  state.playlists.B = newPlaylist('shuffle', 'playing', 0, 31, [item('CLIMB', 40, 0), item('RHYTHM', 30, 4), item('AIR_WAVES', 45, -2)]);

  // ---------- helpers ----------
  function snapshot() {
    advanceClocks();
    var s = JSON.parse(JSON.stringify(state));
    CHS.forEach(function (ch) {
      var l = s.channels[ch].limit;
      s.channels[ch].cap = l && l.cap != null ? Math.min(l.cap, s.limits.ceiling) : s.limits.ceiling;
    });
    s.config = { dir: '~/.config/dg-lab-websocket', library: libraryIndex() };
    return s;
  }
  function emit(msg) { subs.forEach(function (fn) { fn(msg); }); }
  function emitState() { emit({ t: 'state', state: snapshot() }); }
  function emitTick() {
    var playlists = {}, overrides = {};
    CHS.forEach(function (ch) {
      var p = state.playlists[ch];
      playlists[ch] = { index: p.index, cursor: p.cursor, order: p.order, nextOrder: p.nextOrder, pos: p.pos, status: p.status };
      overrides[ch] = state.overrides[ch] ? JSON.parse(JSON.stringify(state.overrides[ch])) : null;
    });
    emit({ t: 'tick', clockRate: state.clockRate, session: { status: state.session.status, elapsed: state.session.elapsed }, playlists: playlists, overrides: overrides });
  }
  function clamp(v, lo, hi) { return Math.max(lo, Math.min(hi, v)); }
  function indexOfId(p, id) { return p.items.findIndex(function (it) { return it.id === id; }); }
  function findSaved(kind, name) {
    var n = String(name || '').trim().toLowerCase();
    return state.saved[kind].find(function (s) { return s.name.toLowerCase() === n; }) || null;
  }
  /** Channels a command applies to: 'A', 'B', or both when omitted or 'AB'. */
  function targets(a) { return !a.ch || a.ch === 'AB' ? CHS : [a.ch]; }
  function eachTarget(a, fn) { targets(a).forEach(function (ch) { fn(state.playlists[ch], ch); }); }
  function curId(p) { return p.items[p.index] && p.items[p.index].id; }

  // ---------- play order: once / loop / shuffle ----------
  function identity(n) { var o = []; for (var i = 0; i < n; i++) o.push(i); return o; }
  function shuffled(a) {
    for (var i = a.length - 1; i > 0; i--) { var j = Math.floor(Math.random() * (i + 1)); var t = a[i]; a[i] = a[j]; a[j] = t; }
    return a;
  }
  /** One pass through the items in the playlist's mode; a shuffled pass never starts with the item that just ended. */
  function cycleOrder(p, avoidFirst) {
    var n = p.items.length, o = p.mode === 'shuffle' ? shuffled(identity(n)) : identity(n);
    if (p.mode === 'shuffle' && n > 1 && o[0] === avoidFirst) { var k = 1 + Math.floor(Math.random() * (n - 1)); var t = o[0]; o[0] = o[k]; o[k] = t; }
    return o;
  }
  /** Recomputes the play order after the items or mode change, keeping `keepId` as the current item. */
  function rebuild(p, keepId) {
    var n = p.items.length;
    if (!n) { p.order = []; p.nextOrder = []; p.cursor = 0; p.index = 0; return; }
    var cur = indexOfId(p, keepId);
    if (cur < 0) cur = Math.min(p.index || 0, n - 1);
    if (p.mode === 'shuffle') { p.order = [cur].concat(shuffled(identity(n).filter(function (i) { return i !== cur; }))); p.cursor = 0; }
    else { p.order = identity(n); p.cursor = cur; }
    p.nextOrder = p.mode === 'once' ? [] : cycleOrder(p, p.order[p.order.length - 1]);
    p.index = p.order[p.cursor];
  }
  function setCursor(p, c) { p.cursor = c; p.index = p.order[c]; p.pos = 0; }
  /** Moves to the next item; false when a "once" playlist has played everything. */
  function advance(p) {
    if (p.cursor + 1 < p.order.length) { setCursor(p, p.cursor + 1); return true; }
    if (p.mode === 'once') return false;
    p.order = p.nextOrder.length ? p.nextOrder : cycleOrder(p, -1);
    p.nextOrder = cycleOrder(p, p.order[p.order.length - 1]);
    setCursor(p, 0);
    return true;
  }
  /** Back to the start, stopped. A shuffled playlist starts from a fresh random order. */
  function restart(p) {
    var n = p.items.length;
    p.status = 'stopped'; p.pos = 0; p.done = false;
    if (!n) { p.order = []; p.nextOrder = []; p.cursor = 0; p.index = 0; return; }
    p.order = p.mode === 'shuffle' ? shuffled(identity(n)) : identity(n);
    p.cursor = 0; p.index = p.order[0];
    p.nextOrder = p.mode === 'once' ? [] : cycleOrder(p, p.order[p.order.length - 1]);
  }

  // ---------- levels ----------
  /** What the channel would output with no override: the base, plus the playing item's level. */
  function plainTarget(ch) {
    var c = state.channels[ch], p = state.playlists[ch], it = p.items[p.index];
    // A held playlist keeps its item, so an override adds to or removes from the level it was at.
    if ((p.status === 'playing' || p.held) && it) return clamp(c.base + it.level, 0, state.limits.ceiling);
    return c.base;
  }
  /** What the box should be steering toward right now. */
  function effTarget(ch) {
    var o = state.overrides[ch];
    if (state.link !== 'ready') return 0;
    if (o && o.phase === 'active') return clamp(plainTarget(ch) + o.delta, 0, state.limits.ceiling);
    return plainTarget(ch);
  }

  // ---------- dirty tracking ----------
  function sameItems(a, b) {
    return a.length === b.length && a.every(function (it, i) { return it.wf === b[i].wf && it.dur === b[i].dur && (it.level || 0) === (b[i].level || 0); });
  }
  function refreshDirty() {
    CHS.forEach(function (ch) {
      var p = state.playlists[ch];
      if (!p.name) { p.dirty = false; return; }
      var s = findSaved('playlists', p.name);
      if (!s) { p.name = null; p.dirty = false; return; }
      p.dirty = s.mode !== p.mode || !sameItems(s.items, p.items);
    });
    var se = state.session;
    if (!se.name) { se.dirty = false; return; }
    var ss = findSaved('sessions', se.name);
    if (!ss) { se.name = null; se.dirty = false; return; }
    se.dirty = ss.length !== se.length || CHS.some(function (ch) {
      var p = state.playlists[ch];
      return ss[ch].mode !== p.mode || !sameItems(ss[ch].items, p.items);
    });
  }
  function snapPlaylist(p) { return { mode: p.mode, items: p.items.map(function (it) { return { wf: it.wf, dur: it.dur, level: it.level || 0 }; }) }; }
  function fill(p, snap) {
    restart(p);
    p.items = snap.items.map(function (it) { return item(it.wf, it.dur, it.level); });
    p.mode = snap.mode;
    restart(p);
  }

  // ---------- overrides ----------
  function startRun(ch) {
    var o = state.overrides[ch];
    o.phase = 'active'; o.elapsed = 0; o.nextIn = 0;
    state.playlists[ch].held = true;
  }
  function cancelOverride(ch) {
    state.playlists[ch].held = false;
    state.overrides[ch] = null;
  }

  // ---------- session ----------
  function endSession() {
    state.session.status = 'finished';
    if (state.session.length) state.session.elapsed = Math.min(state.session.elapsed, state.session.length);
    CHS.forEach(function (ch) { restart(state.playlists[ch]); cancelOverride(ch); });
  }

  var commands = {
    // ----- per-channel transport -----
    play: function (a) {
      if (state.link !== 'ready') return;
      eachTarget(a, function (p) { if (p.items.length) { if (p.status === 'stopped') p.done = false; p.status = 'playing'; } });
    },
    pause: function (a) { eachTarget(a, function (p) { if (p.status === 'playing') p.status = 'paused'; }); },
    halt: function (a) { eachTarget(a, restart); },
    next: function (a) {
      eachTarget(a, function (p) { if (p.items.length && !advance(p)) { restart(p); p.done = true; } });
    },
    prev: function (a) {
      eachTarget(a, function (p) {
        if (!p.items.length) return;
        if (p.pos > 3 || p.cursor === 0) {
          if (p.pos <= 3 && p.cursor === 0 && p.mode === 'loop') { setCursor(p, p.order.length - 1); return; }
          p.pos = 0; return;
        }
        setCursor(p, p.cursor - 1);
      });
    },
    jump: function (a) {
      var p = state.playlists[a.ch];
      if (state.link !== 'ready' || a.index < 0 || a.index >= p.items.length) return;
      rebuild(p, p.items[a.index].id); p.pos = 0; p.status = 'playing'; p.done = false;
    },
    mode: function (a) {
      eachTarget(a, function (p) { p.mode = a.mode; rebuild(p, curId(p)); });
    },

    // ----- editing -----
    add: function (a) {
      eachTarget(a, function (p) {
        var it = item(a.wf, clamp(a.dur, 5, 1800), clamp(Math.round(a.level || 0), -state.limits.ceiling, state.limits.ceiling));
        var keep = curId(p);
        p.items.push(it);
        rebuild(p, keep || it.id);
      });
    },
    remove: function (a) {
      var p = state.playlists[a.ch], i = indexOfId(p, a.id);
      if (i < 0) return;
      var wasCurrent = i === p.index, keep = curId(p);
      p.items.splice(i, 1);
      if (!p.items.length) { restart(p); return; }
      if (wasCurrent) { p.pos = 0; keep = p.items[Math.min(i, p.items.length - 1)].id; }
      rebuild(p, keep);
    },
    move: function (a) {
      var p = state.playlists[a.ch], from = indexOfId(p, a.id);
      if (from < 0) return;
      var keep = curId(p), to = clamp(a.to, 0, p.items.length - 1);
      p.items.splice(to, 0, p.items.splice(from, 1)[0]);
      rebuild(p, keep);
    },
    update: function (a) {
      var p = state.playlists[a.ch], i = indexOfId(p, a.id);
      if (i < 0) return;
      var it = p.items[i];
      if (a.dur != null) { it.dur = clamp(a.dur, 5, 1800); if (i === p.index) p.pos = Math.min(p.pos, it.dur - 0.1); }
      if (a.level != null) it.level = clamp(Math.round(a.level), -state.limits.ceiling, state.limits.ceiling);
    },
    clear: function (a) { eachTarget(a, function (p) { p.items = []; restart(p); }); },
    clearSession: function () {
      CHS.forEach(function (ch) { cancelOverride(ch); state.playlists[ch].items = []; restart(state.playlists[ch]); state.playlists[ch].name = null; });
      state.session.name = null; state.session.status = 'stopped'; state.session.elapsed = 0;
    },

    // ----- saved playlists -----
    save: function (a) {
      var name = String(a.name || '').trim().slice(0, 40), p = state.playlists[a.ch];
      if (!name || !p.items.length) return;
      var entry = Object.assign({ name: name }, snapPlaylist(p));
      var old = findSaved('playlists', name);
      if (old) state.saved.playlists[state.saved.playlists.indexOf(old)] = entry; else state.saved.playlists.push(entry);
      p.name = name;
      persist();
    },
    load: function (a) {
      var s = findSaved('playlists', a.name), p = state.playlists[a.ch];
      if (!s) return;
      fill(p, s);                                 // loading never starts output; press play when ready
      p.name = s.name;
    },

    // ----- sessions -----
    sessionLength: function (a) { state.session.length = clamp(Math.round(a.length), 0, 8 * 3600); },
    sessionStart: function () {
      var se = state.session;
      if (state.link !== 'ready' || !CHS.some(function (ch) { return state.playlists[ch].items.length; })) return;
      if (se.status === 'stopped' || se.status === 'finished') {
        se.elapsed = 0;
        CHS.forEach(function (ch) { var p = state.playlists[ch]; restart(p); if (p.items.length) p.status = 'playing'; });
      } else {
        CHS.forEach(function (ch) { var p = state.playlists[ch]; if (p.status === 'paused') p.status = 'playing'; });
      }
      se.status = 'running';
    },
    sessionPause: function () {
      if (state.session.status !== 'running') return;
      state.session.status = 'paused';
      CHS.forEach(function (ch) { var p = state.playlists[ch]; if (p.status === 'playing') p.status = 'paused'; });
    },
    sessionStop: function () {
      state.session.status = 'stopped'; state.session.elapsed = 0;
      CHS.forEach(function (ch) { restart(state.playlists[ch]); });
    },
    saveSession: function (a) {
      var name = String(a.name || '').trim().slice(0, 40);
      if (!name || !CHS.some(function (ch) { return state.playlists[ch].items.length; })) return;
      // a session keeps each channel's base level too
      var snap = function (ch) { var p = snapPlaylist(state.playlists[ch]); p.base = state.channels[ch].base; return p; };
      var entry = { name: name, length: state.session.length, A: snap('A'), B: snap('B') };
      var old = findSaved('sessions', name);
      if (old) state.saved.sessions[state.saved.sessions.indexOf(old)] = entry; else state.saved.sessions.push(entry);
      state.session.name = name;
      persist();
    },
    loadSession: function (a) {
      var s = findSaved('sessions', a.name);
      if (!s) return;
      CHS.forEach(function (ch) {
        cancelOverride(ch); fill(state.playlists[ch], s[ch]); state.playlists[ch].name = null;
        if (s[ch].base != null) state.channels[ch].base = Math.min(s[ch].base, state.channels[ch].cap);
      });
      state.session.length = s.length; state.session.name = s.name;
      state.session.status = 'stopped'; state.session.elapsed = 0;   // loading never starts output
    },
    deleteSaved: function (a) {
      var list = state.saved[a.kind], s = findSaved(a.kind, a.name);
      if (!s) return;
      list.splice(list.indexOf(s), 1);
      persist();
    },

    // ----- overrides -----
    override: function (a) {
      if (state.link !== 'ready') return;
      var dur = clamp(Math.round(a.dur), 1, 600);
      var every = a.every > 0 ? Math.min(3600, Math.max(Math.round(a.every), dur + 1)) : 0;
      targets(a).forEach(function (ch) {
        if (state.overrides[ch]) cancelOverride(ch);
        state.overrides[ch] = {
          wf: a.wf, delta: clamp(Math.round(a.delta), -state.limits.ceiling, state.limits.ceiling), dur: dur,
          every: every, times: every ? clamp(Math.round(a.times) || 0, 0, 99) : 0,
          runIndex: 1, phase: 'active', elapsed: 0, nextIn: 0
        };
        startRun(ch);
      });
    },
    cancelOverride: function (a) { targets(a).forEach(function (ch) { if (state.overrides[ch]) cancelOverride(ch); }); },
    saveOverride: function (a) {
      var name = String(a.name || '').trim().slice(0, 40);
      if (!name) return;
      var entry = {
        name: name, ch: a.ch || 'AB', delta: clamp(Math.round(a.delta), -state.limits.ceiling, state.limits.ceiling),
        dur: clamp(Math.round(a.dur), 1, 600), wf: a.wf, every: a.every > 0 ? a.every : 0, times: a.every > 0 ? (a.times || 0) : 0
      };
      var old = findSaved('overrides', name);
      if (old) state.saved.overrides[state.saved.overrides.indexOf(old)] = entry; else state.saved.overrides.push(entry);
      persist();
    },

    // ----- base level (what the person sets; item levels are relative to it) -----
    intensity: function (a) {
      if (state.link !== 'ready' || state.overrides[a.ch]) return;
      state.channels[a.ch].base = clamp(Math.round(a.target), 0, state.limits.ceiling);
    },
    bump: function (a) {
      if (state.link !== 'ready' || state.overrides[a.ch]) return;
      var c = state.channels[a.ch];
      c.base = clamp(c.base + a.delta, 0, state.limits.ceiling);
    },
    // ----- settings and preferences (config.json) -----
    setButton: function (a) {
      if (a.n >= 0 && a.n < 10) { state.buttons[a.n] = a.action || null; persistConfig(); }
    },
    setCeiling: function (a) {
      var v = clamp(Math.round(a.value), 1, HARDWARE_MAX);
      state.limits.ceiling = v;
      CHS.forEach(function (ch) {                        // lowering the ceiling lowers anything above it at once
        var c = state.channels[ch];
        c.base = Math.min(c.base, v);
        state.playlists[ch].items.forEach(function (it) { it.level = clamp(it.level, -v, v); });
      });
      persistConfig();
    },
    setPrefs: function (a) {
      Object.keys(a).forEach(function (k) { if (k in state.prefs) state.prefs[k] = a[k]; });
      persistConfig();
    },

    stopAll: function () {
      commands.sessionStop();
      CHS.forEach(function (ch) {
        cancelOverride(ch);
        state.channels[ch].base = 0; state.channels[ch].target = 0; state.channels[ch].level = 0;
      });
    },

    // preview-only controls
    setLink: function (a) {
      state.link = a.link;
      if (a.link !== 'ready') {
        commands.sessionStop();
        CHS.forEach(function (ch) { cancelOverride(ch); state.channels[ch].level = 0; });
      } else if (state.channels.A.base === 0 && state.channels.B.base === 0) {
        state.channels.A.base = 18; state.channels.B.base = 12;
      }
      state.device.battery = a.link === 'ready' ? 82 : null;
    },
    setSpeed: function (a) { state.clockRate = a.n; }
  };

  // Level changes jump: when the target changes (an item boundary, the base level, an override), the box goes straight
  // there, as the real controller will by sending the whole difference as one AddIntensity. No ramp.
  setInterval(function () {
    var changed = false;
    CHS.forEach(function (ch) {
      var c = state.channels[ch], t = effTarget(ch);
      if (c.target !== t) { c.target = t; changed = true; }
      if (c.level !== c.target) { c.level = c.target; changed = true; }
      // What the box would report for the output circuit. Preview a state with ?mock&circuitA=open (open, fault, blocked, none).
      var forced = { none: 0, open: 1, fault: 3, blocked: 4 }[new URLSearchParams(location.search).get('circuit' + ch)];
      var circuit = forced != null ? forced : (c.level > 0 ? 2 : 0);
      if (c.circuit !== circuit) { c.circuit = circuit; changed = true; }
    });
    if (changed) emitState();
  }, 120);

  // Clocks: each playlist, each override and the session advance on their own.
  /**
   * Brings every clock up to the present moment. It runs before anything is sent and before any command is applied, so a
   * state message never carries clocks that are a quarter of a second old (which made the scope jump backwards).
   */
  function advanceClocks() {
    var now = performance.now();
    var dt = (now - lastTick) / 1000 * state.clockRate;
    lastTick = now;
    var advanced = false, busy = false, se = state.session;

    CHS.forEach(function (ch) {
      var o = state.overrides[ch], p = state.playlists[ch];
      if (o) {
        busy = true;
        if (o.phase === 'active') {
          o.elapsed += dt;
          if (o.elapsed >= o.dur) {
            p.held = false;
            if (o.every && (!o.times || o.runIndex < o.times)) { o.phase = 'waiting'; o.nextIn = o.every - o.dur; o.elapsed = 0; }
            else state.overrides[ch] = null;
            advanced = true;
          }
        } else {
          o.nextIn -= dt;
          if (o.nextIn <= 0) { o.runIndex++; startRun(ch); advanced = true; }
        }
      }
      if (p.held || p.status !== 'playing' || !p.items.length) return;
      busy = true;
      p.pos += dt;
      while (p.items[p.index] && p.pos >= p.items[p.index].dur) {
        var over = p.pos - p.items[p.index].dur;
        advanced = true;
        if (!advance(p)) { restart(p); p.done = true; break; }
        p.pos = over;
      }
    });

    // The session clock pauses while an override holds a channel and no other playlist is playing, so it keeps running
    // as long as something is still advancing. (Waiting between the runs of a repeating override holds nothing.)
    var anyHeld = CHS.some(function (ch) { return state.playlists[ch].held; });
    var anyAdvancing = CHS.some(function (ch) { var p = state.playlists[ch]; return p.items.length && p.status === 'playing' && !p.held; });
    var onHold = anyHeld && !anyAdvancing;
    if (se.status === 'running' && !onHold) {
      busy = true;
      se.elapsed += dt;
      var allStopped = CHS.every(function (ch) { var p = state.playlists[ch]; return !p.items.length || p.status === 'stopped'; });
      if ((se.length > 0 && se.elapsed >= se.length) || allStopped) { endSession(); advanced = true; }
    }

    return { busy: busy, advanced: advanced };
  }
  setInterval(function () {
    var r = advanceClocks();
    if (!r.busy) return;
    if (r.advanced) emitState(); else emitTick();
  }, 250);

  // Preview what the app reports for a channel with ?mock&limitA=100, &mutedB=1 or &overheatA=60
  function previewLimit(ch) {
    var q = new URLSearchParams(location.search), cap = +q.get('limit' + ch) || 200, hot = +q.get('overheat' + ch) || 0;
    return { cap: cap, absolute: cap, comfort: Math.round(cap * 0.8), muted: q.get('muted' + ch) === '1', overheat: hot > 0, overheatPercent: hot, warmUp: 0 };
  }

  function previewPing() {
    var m = new URLSearchParams(location.search).get('ping');
    if (m === 'silent') return { ms: null, avg: null, max: null, silent: 9 };
    if (m === 'slow') return { ms: 380, avg: 310, max: 520, silent: null };
    return { ms: 24, avg: 28, max: 61, silent: null };
  }

  // The app's ten buttons: what each does is saved in config.json; a tap runs the same commands the page would send.
  function tapButton(n) {
    var a = state.buttons[n], text, ok = true, ready = state.link === 'ready';
    var both = function (sel) { return sel === 'AB' ? ['A', 'B'] : [sel]; };
    if (!a) { text = 'Phone button ' + n + ' pressed, with nothing assigned to it'; ok = false; }
    else if (a.do !== 'stop' && a.do !== 'cancelOverride' && a.do !== 'sessionStop' && !ready) { text = 'Phone button ' + n + ': ' + a.do + ' (not done: no box is connected)'; ok = false; }
    else {
      advanceClocks();
      var chs = a.ch ? both(a.ch) : [];
      if (a.do === 'stop') commands.stopAll({});
      else if (a.do === 'toggle') commands[chs.some(function (c) { return state.playlists[c].status === 'playing'; }) ? 'pause' : 'play']({ ch: a.ch });
      else if (a.do === 'next' || a.do === 'prev' || a.do === 'cancelOverride') commands[a.do]({ ch: a.ch });
      else if (a.do === 'level') chs.forEach(function (c) { commands.bump({ ch: c, delta: a.delta }); });
      else if (a.do === 'override') {
        var o = state.saved.overrides.filter(function (x) { return x.name.toLowerCase() === String(a.preset).toLowerCase(); })[0];
        if (o) commands.override({ ch: o.ch, delta: o.delta, dur: o.dur, wf: o.wf, every: o.every, times: o.times }); else ok = false;
      }
      else if (a.do === 'sessionToggle') commands[state.session.status === 'running' ? 'sessionPause' : 'sessionStart']({});
      else if (a.do === 'sessionStop') commands.sessionStop({});
      text = 'Phone button ' + n + ': ' + a.do + (ok ? '' : ' (not done)');
    }
    state.phone.press = { seq: (state.phone.press ? state.phone.press.seq : 0) + 1, button: n, text: text, ok: ok };
    refreshDirty();
    emitState();
  }

  root.Backend = {
    press: tapButton,
    subscribe: function (fn) { subs.push(fn); fn({ t: 'state', state: snapshot() }); },
    send: function (cmd, arg) {
      var fn = commands[cmd];
      if (!fn) { console.warn('mock backend: unknown command', cmd); return; }
      advanceClocks();
      fn(arg || {});
      refreshDirty();
      emitState();
    }
  };
})(window);
