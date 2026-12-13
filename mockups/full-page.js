/* Mockup only: Backoff, Defer and Cooldown added to the console's design preview. Nothing here reaches a box.
 * build-full-page.py puts this in front of web/js/mock-backend.js, which plays the part of the server. */
(function (root, $) {
  'use strict';

  var CHS = ['A', 'B'], NAME = { backoff: 'Backoff', defer: 'Defer', cooldown: 'Cooldown' }, RANK = { defer: 1, cooldown: 2, backoff: 3 };
  var BACKOFF = 60, MIN_OFF = 10, RAMP = 30, KEY = 'coyote-mock-holds-v1';
  var DEFAULTS = { dir: 'below', amount: 20, dur: 60, cool: 90 };
  var S = null, plain = null;          // the preview backend's state, and what a channel would output with no button in effect
  var hold = { A: null, B: null };     // each channel is released on its own, when its own item ends
  var after = { A: null, B: null };    // the item that stays at base once a Backoff's lockout has run out
  var seen = { A: { id: null, pos: 0 }, B: { id: null, pos: 0 } };
  var past = { A: [], B: [] }, clock = 0;

  var stored = null;
  try { stored = JSON.parse(localStorage.getItem(KEY)); } catch (e) {}
  var cfg = $.extend({}, DEFAULTS, stored && stored.cfg), bySession = (stored && stored.sessions) || {};
  function persist() { try { localStorage.setItem(KEY, JSON.stringify({ cfg: cfg, sessions: bySession })); } catch (e) {} }

  // ---------- levels ----------
  function clamp(v, lo, hi) { return Math.max(lo, Math.min(hi, v)); }
  function item(ch) { var p = S.playlists[ch], it = p.items[p.index]; return p.status !== 'stopped' && it ? it : null; }
  function toEnd(ch) { var it = item(ch); return it ? it.dur - S.playlists[ch].pos : Infinity; }
  function base(ch) { return S.channels[ch].base; }
  function cap(ch) { var l = S.channels[ch].limit; return l && l.cap != null ? Math.min(l.cap, S.limits.ceiling) : S.limits.ceiling; }
  function deferTarget(ch) { return clamp(base(ch) + (cfg.dir === 'above' ? cfg.amount : -cfg.amount), 0, cap(ch)); }
  function length(kind) { return kind === 'backoff' ? BACKOFF : kind === 'defer' ? cfg.dur : cfg.cool; }
  /** The level a button keeps a channel at. Read from the settings each time, so a change applies at once. */
  function held(ch, x) {
    if (x.kind === 'backoff') return 0;
    var v = x.kind === 'defer' ? deferTarget(ch) : Math.min(x.level, base(ch));
    return S.playlists[ch].status === 'paused' ? Math.min(v, base(ch)) : v;
  }
  function sigmoid(x) {
    var f = function (z) { return 1 / (1 + Math.exp(-z)); };
    return (f(10 * (x - 0.5)) - f(-5)) / (f(5) - f(-5));
  }
  function climb(from, to, t) { return Math.round(from + (to - from) * sigmoid(clamp(t / RAMP, 0, 1))); }
  function output(ch) {
    var x = hold[ch];
    if (!x) return null;
    return x.phase === 'ramp' ? clamp(climb(x.from, plain(ch), x.elapsed), 0, cap(ch)) : held(ch, x);
  }

  // ---------- time ----------
  /** `dt` seconds of the preview's clock. True if something ended or changed step. */
  function advance(dt) {
    var changed = false;
    clock += dt;
    CHS.forEach(function (ch) {
      var it = item(ch), id = it ? it.id : null, pos = S.playlists[ch].pos, was = seen[ch];
      var ended = was.id !== null && (id !== was.id || pos < was.pos - 0.5);
      seen[ch] = { id: id, pos: pos };
      past[ch].push({ t: clock, v: S.channels[ch].level });
      while (past[ch].length && past[ch][0].t < clock - 30) past[ch].shift();
      if (ended) { after[ch] = null; changed = true; }
      var x = hold[ch];
      if (!x) return;
      x.elapsed += dt;
      if (ended && !x.free) {
        if (x.kind === 'backoff') x.itemOver = true;
        else { hold[ch] = null; return; }
      }
      if (x.kind === 'backoff') {
        // an item ending ends the lockout, but never before the minimum off time
        if (x.itemOver && x.elapsed >= MIN_OFF) { hold[ch] = null; changed = true; }
        else if (x.elapsed >= BACKOFF) { hold[ch] = null; after[ch] = x.free || x.itemOver ? null : id; changed = true; }
        return;
      }
      if (x.phase === 'hold' && x.elapsed >= length(x.kind)) { x.from = held(ch, x); x.elapsed -= length(x.kind); x.phase = 'ramp'; changed = true; }
      if (x.phase === 'ramp' && x.elapsed >= RAMP) { hold[ch] = null; changed = true; }
    });
    return changed;
  }
  /** Seconds of off time a Backoff has left on a channel. */
  function offLeft(ch) {
    var x = hold[ch];
    if (x.free) return BACKOFF - x.elapsed;
    if (x.itemOver) return MIN_OFF - x.elapsed;
    return Math.min(BACKOFF - x.elapsed, Math.max(toEnd(ch), MIN_OFF - x.elapsed));
  }

  // ---------- buttons ----------
  function takes(ch, kind) { return !hold[ch] || RANK[hold[ch].kind] <= RANK[kind]; }
  function press(ch, kind) {
    hold[ch] = { kind: kind, phase: 'hold', elapsed: 0, level: Math.min(S.channels[ch].level, base(ch)), from: 0, free: false, itemOver: false };
    after[ch] = null;
  }
  /** End early: a Defer or Cooldown starts its climb back. A Backoff ends straight at base, once it has been off for 10 s. */
  function canEnd(x) { return !!x && (x.kind === 'backoff' ? x.elapsed >= MIN_OFF : x.phase === 'hold'); }
  function endEarly() {
    CHS.forEach(function (ch) {
      var x = hold[ch];
      if (!canEnd(x)) return;
      if (x.kind === 'backoff') { hold[ch] = null; after[ch] = !x.free && item(ch) ? item(ch).id : null; }
      else { x.from = held(ch, x); x.phase = 'ramp'; x.elapsed = 0; }
    });
  }
  /** Stop: everything ends, except that a Backoff's lockout keeps counting, with no item left to cut it short. */
  function halt() {
    CHS.forEach(function (ch) {
      var x = hold[ch];
      if (x && x.kind === 'backoff') { x.free = true; x.itemOver = false; } else hold[ch] = null;
      after[ch] = null;
      seen[ch] = { id: null, pos: 0 };
    });
  }

  // ---------- what the rest of the page asks ----------
  function atBase(ch, id) { return after[ch] === id; }
  function active() { return !!(hold.A || hold.B); }
  function label(ch) {
    var x = hold[ch];
    if (!x) return item(ch) && after[ch] === item(ch).id ? 'Held at base, ' + base(ch) : null;
    var v = output(ch);
    return x.phase === 'ramp' ? 'Going back, at ' + v : NAME[x.kind] + ', at ' + v;
  }
  /** The level the scope should draw `o` seconds from now, where `level` is what the playlist alone would give. */
  function at(ch, o, level) {
    if (o < 0) {
      for (var i = past[ch].length - 1; i >= 0; i--) if (past[ch][i].t <= clock + o) return past[ch][i].v;
      return level;
    }
    var x = hold[ch], end = toEnd(ch), it = item(ch);
    if (!x) return it && after[ch] === it.id && o < end ? base(ch) : level;
    if (x.kind === 'backoff') {
      var off = offLeft(ch);
      if (o < off) return 0;
      return off < end && o < end && !x.free && !x.itemOver ? base(ch) : level;
    }
    if (o >= end) return level;
    var left = x.phase === 'hold' ? length(x.kind) - x.elapsed : 0;
    if (x.phase === 'hold' && o < left) return held(ch, x);
    return climb(x.phase === 'hold' ? held(ch, x) : x.from, level, x.phase === 'hold' ? o - left : x.elapsed + o);
  }
  function toast(text) {
    $('#toastBody').text(text);
    root.bootstrap.Toast.getOrCreateInstance(document.getElementById('toast')).show();
  }
  /** While a button holds a channel, nothing else may raise it. */
  function refused(cmd, arg) {
    var chs = !arg.ch || arg.ch === 'AB' ? CHS : [arg.ch];
    var ch = chs.filter(function (c) { return hold[c]; })[0];
    if (!ch) return null;
    var raising = (cmd === 'intensity' && arg.target > base(ch)) || (cmd === 'bump' && arg.delta > 0) || cmd === 'override';
    return raising ? 'Channel ' + ch + ' is held by ' + NAME[hold[ch].kind] + ', so nothing can raise it yet.' : null;
  }
  function wrap(backend) {
    var send = backend.send;
    backend.send = function (cmd, arg) {
      arg = arg || {};
      var why = refused(cmd, arg);
      if (why) { toast(why); return 'refused'; }
      if (cmd === 'stopAll' || cmd === 'sessionStop') halt();
      var sent = send.call(backend, cmd, arg);
      // a saved session keeps the Defer and Cooldown settings
      var name = String(arg.name || '').trim().toLowerCase();
      if (cmd === 'saveSession' && name) { bySession[name] = $.extend({}, cfg); persist(); }
      if (cmd === 'loadSession' && bySession[name]) { cfg = $.extend({}, bySession[name]); persist(); }
      return sent;
    };
  }
  /** Greys out the controls that would raise a held channel, and puts back only what this greyed. */
  function lock() {
    var set = function ($el, on) {
      if (on) $el.prop('disabled', true).data('heldLock', true);
      else if ($el.data('heldLock')) $el.prop('disabled', false).removeData('heldLock');
    };
    CHS.forEach(function (ch) { set($('.chan[data-ch="' + ch + '"] [data-bump]').filter(function () { return +$(this).data('bump') > 0; }), !!hold[ch]); });
    var ov = $('#ovSeg button.on').data('ch') || 'AB';
    set($('#btnOvSend'), !!((ov !== 'B' && hold.A) || (ov !== 'A' && hold.B)));
  }

  root.Hold = {
    attach: function (state, plainTarget) { S = state; plain = plainTarget; },
    advance: advance, output: output, atBase: atBase, active: active, label: label, at: at, lock: lock, wrap: wrap,
    takes: takes, press: press, end: endEarly
  };

  // ---------- the panel ----------
  function mmss(s) { s = Math.max(0, Math.ceil(s)); return Math.floor(s / 60) + ':' + ('0' + (s % 60)).slice(-2); }
  function side() { return cfg.amount + ' ' + cfg.dir + ' base'; }
  function send(cmd, arg) { root.Backend.send(cmd, arg || {}); paint(); }

  var HTML =
    '<section class="panel holds" id="holds" aria-labelledby="holdsTitle">' +
      '<div class="ov-head"><div><h2 id="holdsTitle">Backoff, Defer and Cooldown</h2>' +
        '<p class="fine">Ease off without touching the playlist. Item timers and the session clock keep running, and each channel is released when its item ends.</p></div></div>' +
      '<div class="hold-body">' +
        '<div class="hold-acts">' +
          ['backoff', 'defer', 'cooldown'].map(function (k) {
            return '<span class="tipw"><button type="button" class="act" data-hold="' + k + '" aria-describedby="tip-' + k + '"><strong>' + NAME[k] + '</strong></button><span class="tip" role="tooltip" id="tip-' + k + '"></span>' + (k === 'defer' ? '<span class="chip" id="holdSide"></span>' : '') + '</span>';
          }).join('') +
        '</div>' +
        '<button type="button" class="btn btn-quiet btn-sm" id="holdHelp" aria-expanded="false">What do these do?</button>' +
        '<dl id="holdHelpText" hidden></dl>' +
      '</div>' +
      '<div class="ov-grid hold-set">' +
        '<div class="ov-field"><span class="ov-label" id="hsDirL">Defer goes</span><div class="seg" id="hsDir" role="group" aria-labelledby="hsDirL"><button type="button" data-v="below">Below base</button><button type="button" data-v="above">Above base</button></div></div>' +
        '<div class="ov-field"><span class="ov-label" id="hsAmtL">By</span><div class="dur" id="hsAmt" role="group" aria-labelledby="hsAmtL"><button type="button" data-dir="-1" aria-label="Less">&minus;</button><span></span><button type="button" data-dir="1" aria-label="More">+</button></div></div>' +
        '<div class="ov-field"><span class="ov-label" id="hsDurL">Defer lasts</span><div class="dur" id="hsDur" role="group" aria-labelledby="hsDurL"><button type="button" data-dir="-1" aria-label="Shorter">&minus;</button><span></span><button type="button" data-dir="1" aria-label="Longer">+</button></div></div>' +
        '<div class="ov-field"><span class="ov-label" id="hsCoolL">Cooldown lasts</span><div class="seg" id="hsCool" role="group" aria-labelledby="hsCoolL"><button type="button" data-v="90">90 s</button><button type="button" data-v="120">120 s</button><button type="button" data-v="180">180 s</button></div></div>' +
      '</div>' +
      '<p class="fine hold-foot" id="holdSummary"></p>' +
    '</section>';

  var DOCK =
    '<div class="hold-dock" id="holdStatus" hidden>' +
      '<div class="hold-rows" role="status">' +
        CHS.map(function (ch) { return '<div class="hold-row" data-ch="' + ch + '"><span class="chan-badge" aria-hidden="true">' + ch + '</span><span class="num hold-left"></span><span class="hold-text"></span></div>'; }).join('') +
      '</div>' +
      '<button type="button" class="hold-end" id="holdEnd">End early</button>' +
    '</div>';

  function set(el, text) { if (el.textContent !== text) el.textContent = text; }
  function paint() {
    var $p = $('#holds');
    if (!S || !$p.length) return;
    var ready = S.link === 'ready';
    var tips = {
      backoff: 'Off for 60 s, then straight to base, and the item stays at base until it ends. If the item ends first, Backoff ends with it. You can end it early. It is always off for at least 10 s.',
      defer: 'A to ' + deferTarget('A') + ', B to ' + deferTarget('B') + ' (' + side() + ') for ' + mmss(cfg.dur) + ', then back to the item’s level over 30 s.',
      cooldown: 'Down to base for ' + cfg.cool + ' s, then back to the item’s level over 30 s.'
    };
    var help = '';
    $p.find('.act').each(function () {
      var k = this.dataset.hold, blocked = !takes('A', k) && !takes('B', k);
      this.disabled = !ready || blocked;
      this.dataset.on = !!((hold.A && hold.A.kind === k) || (hold.B && hold.B.kind === k));
      set($p.find('#tip-' + k)[0], tips[k]);
      help += '<dt>' + NAME[k] + '</dt><dd>' + tips[k] + '</dd>';
    });
    var $help = $('#holdHelpText');
    if ($help.data('text') !== help) $help.data('text', help).html(help);
    set($('#holdSide')[0], side());
    $('#holdSide').attr('data-side', cfg.dir);

    $('#holdStatus').prop('hidden', !active());
    $('body').toggleClass('holding', active());
    CHS.forEach(function (ch) {
      var x = hold[ch], $r = $('#holdStatus .hold-row[data-ch="' + ch + '"]');
      $r.prop('hidden', !x);
      if (!x) return;
      var pl = S.playlists[ch], more = pl.mode !== 'once' || pl.cursor + 1 < pl.order.length;
      var next = more ? 'straight to the next item' : 'the playlist is finished';
      var left, text;
      if (x.kind === 'backoff') {
        left = offLeft(ch);
        var cut = !x.free && (x.itemOver || left < BACKOFF - x.elapsed - 0.01);
        text = 'Backoff: off, then ' + (cut ? next : 'straight to base');
      } else if (x.phase === 'ramp') {
        left = Math.min(RAMP - x.elapsed, toEnd(ch));
        text = NAME[x.kind] + ': going back, at ' + output(ch) + (toEnd(ch) < RAMP - x.elapsed ? ', then ' + next : ' of ' + plain(ch));
      } else {
        var whole = length(x.kind) - x.elapsed;
        left = Math.min(whole, toEnd(ch));
        text = NAME[x.kind] + ': at ' + held(ch, x) + (x.kind === 'defer' ? ' (' + side() + ')' : '') + (toEnd(ch) < whole ? ', until the item ends, then ' + next : ', then 30 s back');
      }
      set($r.find('.hold-left')[0], mmss(left));
      set($r.find('.hold-text')[0], text);
    });
    // the button: named after what it ends, and for a Backoff, counting down to when it can be used
    var open = CHS.map(function (ch) { return hold[ch]; }).filter(canEnd);
    var waiting = CHS.map(function (ch) { return hold[ch]; }).filter(function (x) { return x && x.kind === 'backoff' && !canEnd(x); });
    var kinds = open.map(function (x) { return x.kind; });
    var one = kinds.length && kinds.every(function (k) { return k === kinds[0]; });
    $('#holdEnd').prop('hidden', !open.length && !waiting.length).prop('disabled', !open.length);
    set($('#holdEnd')[0], open.length ? (one ? 'End ' + NAME[kinds[0]] + ' early' : 'End early')
      : waiting.length ? 'End early in ' + mmss(MIN_OFF - Math.max.apply(null, waiting.map(function (x) { return x.elapsed; }))) : '');

    $('#hsDir button').each(function () { $(this).toggleClass('on', this.dataset.v === cfg.dir); });
    $('#hsCool button').each(function () { $(this).toggleClass('on', +this.dataset.v === cfg.cool); });
    set($('#hsAmt span')[0], String(cfg.amount));
    set($('#hsDur span')[0], mmss(cfg.dur));
    var isDefault = Object.keys(DEFAULTS).every(function (k) { return k === 'cool' || cfg[k] === DEFAULTS[k]; });
    set($('#holdSummary')[0], 'Defer sets A to ' + deferTarget('A') + ' and B to ' + deferTarget('B') + ' for ' + mmss(cfg.dur) + (isDefault ? ' (the default)' : '') +
      '. Changes here apply at once, including to a Defer or Cooldown that is running. Backoff is fixed at 60 s, with at least 10 s off before it can end.');
    lock();
  }

  /** Defer's time: single seconds when short, then 5 s steps, then 15 s. */
  function stepDur(v, dir) { var s = dir > 0 ? (v < 10 ? 1 : v < 60 ? 5 : 15) : (v <= 10 ? 1 : v <= 60 ? 5 : 15); return clamp(v + dir * s, 1, 120); }
  function changed() { persist(); send('holdChanged'); }

  $(function () {
    $('#nowPlaying').after(HTML);
    $('body').append(DOCK);
    var $p = $('#holds');
    $p.on('click', '.act', function () { send('holdPress', { kind: this.dataset.hold }); });
    $('#holdEnd').on('click', function () { send('holdEnd'); });
    $p.on('click', '#holdHelp', function () {
      var $t = $('#holdHelpText');
      $t.prop('hidden', !$t.prop('hidden'));
      this.setAttribute('aria-expanded', !$t.prop('hidden'));
    });
    $('#hsDir').on('click', 'button', function () { cfg.dir = this.dataset.v; changed(); });
    $('#hsCool').on('click', 'button', function () { cfg.cool = +this.dataset.v; changed(); });
    $('#hsAmt').on('click', 'button', function (e) { cfg.amount = clamp(cfg.amount + (+this.dataset.dir) * (e.shiftKey ? 5 : 1), 0, 50); changed(); });
    $('#hsDur').on('click', 'button', function () { cfg.dur = stepDur(cfg.dur, +this.dataset.dir); changed(); });
    setInterval(paint, 100);
    paint();
  });
})(window, jQuery);
