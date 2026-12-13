/* Backoff, Defer and Cooldown: the panel, the pinned "End early" bar, and what the rest of the page asks about a held
 * channel. The server does the holding and all the timing (src/hold.rs): the countdowns, levels and "End early" here are
 * what it last sent. Only the scope runs a curve on between messages, as it does for the playlist, to draw it smoothly.
 *
 *   state.holdSettings                 { dir: 'below' | 'above', amount, dur, cool }
 *   box.channels.A/.B.hold             null, or { kind, phase: 'hold' | 'ramp', elapsed, left, endIn, then, canEnd, output, from,
 *                                                to, free }
 *   box.channels.A/.B.atBase           the item that is playing stays at base, after a Backoff has run its time
 *   box.channels.A/.B.deferTo          where a Defer pressed now would put the channel
 */
(function (root, $) {
  'use strict';

  var CHS = ['A', 'B'], NAME = { backoff: 'Backoff', defer: 'Defer', cooldown: 'Cooldown' }, RANK = { defer: 1, cooldown: 2, backoff: 3 };
  var RAMP = 30;               // only for drawing the climb ahead on the scope
  var THEN = { base: 'straight to base', next: 'straight to the next item', finished: 'the playlist is finished' };
  var page = null;             // { state(), send(cmd, arg), rate(), pos(ch), viewed() }
  var past = {}, clock = 0, last = null;
  var asked = {}, askedAt = 0;  // settings sent and not yet reported back

  // ---------- levels and times ----------
  function clamp(v, lo, hi) { return Math.max(lo, Math.min(hi, v)); }
  function climb(from, to, t) {
    var f = function (z) { return 1 / (1 + Math.exp(-z)); };
    var x = clamp(t / RAMP, 0, 1);
    return Math.round(from + (to - from) * (f(10 * (x - 0.5)) - f(-5)) / (f(5) - f(-5)));
  }
  /** The settings as the server has them, or as just asked for: a report that left before the latest tap must not undo it. */
  function settings() {
    var now = page.state().holdSettings;
    Object.keys(asked).forEach(function (k) { if (now[k] === asked[k] || performance.now() - askedAt > 1500) delete asked[k]; });
    return $.extend({}, now, asked);
  }
  function hold(box, ch) { return box.channels[ch].hold || null; }
  function item(box, ch) { var p = box.playlists[ch], it = p.items[p.index]; return p.status !== 'stopped' && it ? it : null; }
  /** For the scope: seconds until the viewed box's item ends (never, if nothing is moving), and since a hold was sent. */
  function toEnd(box, ch) { var it = item(box, ch); return it && box.playlists[ch].status === 'playing' ? it.dur - page.pos(ch) : Infinity; }
  function since(h) { return (performance.now() - h.at) / 1000 * page.rate(); }
  function mmss(s) { s = Math.max(0, Math.ceil(s)); return Math.floor(s / 60) + ':' + ('0' + (s % 60)).slice(-2); }

  // ---------- what the rest of the page asks ----------
  /** Stamps a hold that has just arrived, so the scope can draw it on from there. */
  function stamp(h) { if (h) h.at = performance.now(); return h || null; }
  function any() {
    var s = page && page.state();
    return !!s && s.boxes.some(function (b) { return CHS.some(function (ch) { return !!hold(b, ch); }); });
  }
  function heldBy(box, ch) { var h = hold(box, ch); return h ? NAME[h.kind] : null; }
  /** The channel's status while a button, or what it left behind, decides its level. Null otherwise. */
  function label(box, ch) {
    var h = hold(box, ch), c = box.channels[ch];
    if (!h) return c.atBase && item(box, ch) ? 'Held at base, ' + c.base : null;
    return (h.phase === 'ramp' ? 'Going back, at ' : NAME[h.kind] + ', at ') + h.output;
  }
  /** The level the scope should draw `o` seconds from now on the viewed box, where the playlist alone would give `level`. */
  function at(ch, o, level) {
    var box = page.viewed(), c = box.channels[ch], h = hold(box, ch);
    if (o < 0) {
      var h0 = past[box.key + ch] || [];
      for (var i = h0.length - 1; i >= 0; i--) if (h0[i].t <= clock + o) return h0[i].v === null ? level : h0[i].v;
      return level;
    }
    var end = toEnd(box, ch);
    if (!h) return c.atBase && o < end ? c.base : level;
    var run = since(h), left = h.left - run;
    if (h.kind === 'backoff') {
      if (o < left) return 0;
      return h.then === 'base' && o < end ? c.base : level;
    }
    if (o >= end) return level;
    if (h.phase === 'ramp') return climb(h.from, level, h.elapsed + run + o);
    return o < left ? h.output : climb(h.output, level, o - left);
  }
  /** Greys out what would raise a held channel. Runs after the page has set what can be pressed. */
  function lock(overrideChannels, overrideEveryBox) {
    var box = page.viewed(), boxes = overrideEveryBox ? page.state().boxes : [box];
    CHS.forEach(function (ch) {
      if (hold(box, ch)) $('.chan[data-ch="' + ch + '"] [data-bump]').filter(function () { return +$(this).data('bump') > 0; }).prop('disabled', true);
    });
    if (boxes.some(function (b) { return overrideChannels.some(function (ch) { return !!hold(b, ch); }); })) $('#btnOvSend').prop('disabled', true);
  }

  // ---------- the panel and the bar ----------
  function set(el, text) { if (el.textContent !== text) el.textContent = text; }
  /** Notes what the viewed box is at, so the scope's past shows the holds that were in effect. */
  function record() {
    var now = performance.now(), box = page.viewed();
    if (last !== null) clock += (now - last) / 1000 * page.rate();
    last = now;
    CHS.forEach(function (ch) {
      var k = box.key + ch, c = box.channels[ch], list = past[k] = past[k] || [];
      list.push({ t: clock, v: c.hold || c.atBase ? c.level : null });
      while (list.length && list[0].t < clock - 30) list.shift();
    });
  }
  function rowText(box, ch) {
    var h = hold(box, ch), s = settings(), text;
    if (h.kind === 'backoff') {
      text = 'Backoff: off, then ' + THEN[h.then];
    } else if (h.phase === 'ramp') {
      text = NAME[h.kind] + ': going back, at ' + h.output + (h.then === 'level' ? ' of ' + h.to : ', then ' + THEN[h.then]);
    } else {
      text = NAME[h.kind] + ': at ' + h.output + (h.kind === 'defer' ? ' (' + s.amount + ' ' + s.dir + ')' : '') +
        (h.then === 'climb' ? ', then 30 s back' : ', until the item ends, then ' + THEN[h.then]);
    }
    return { left: mmss(h.left), text: text };
  }
  function paintBar() {
    var s = page.state(), held = [];
    s.boxes.forEach(function (b) { CHS.forEach(function (ch) { if (hold(b, ch)) held.push({ box: b, ch: ch, hold: hold(b, ch) }); }); });
    $('#holdStatus').prop('hidden', !held.length);
    $('body').toggleClass('holding', !!held.length);
    var $rows = $('#holdRows'), key = held.map(function (x) { return x.box.key + x.ch; }).join(' ');
    if ($rows.data('key') !== key) {
      $rows.data('key', key).html(held.map(function (x) {
        return '<div class="hold-row" data-ch="' + x.ch + '"><span class="chan-badge" aria-hidden="true">' + x.ch + '</span><span class="num hold-left"></span><span class="hold-text"></span></div>';
      }).join(''));
    }
    held.forEach(function (x, i) {
      var r = rowText(x.box, x.ch), $r = $rows.children().eq(i);
      set($r.find('.hold-left')[0], r.left);
      set($r.find('.hold-text')[0], (s.multi ? x.box.name + ' ' : '') + r.text);
    });
    // named after what it ends and, for a Backoff that is not yet ten seconds old, counting down to when it can be used
    var open = held.filter(function (x) { return x.hold.canEnd; });
    var waiting = held.filter(function (x) { return x.hold.kind === 'backoff' && !x.hold.canEnd; });
    var one = open.length && open.every(function (x) { return x.hold.kind === open[0].hold.kind; });
    $('#holdEnd').prop('hidden', !open.length && !waiting.length).prop('disabled', !open.length);
    set($('#holdEnd')[0], open.length ? (one ? 'End ' + NAME[open[0].hold.kind] + ' early' : 'End early')
      : waiting.length ? 'End early in ' + mmss(Math.min.apply(null, waiting.map(function (x) { return x.hold.endIn; }))) : '');
  }
  function paint() {
    var s = page && page.state();
    if (!s || !s.holdSettings) return;
    record();
    var cfg = settings(), box = page.viewed(), up = s.boxes.filter(function (b) { return b.connected; });
    var target = function (ch) { return box.channels[ch].deferTo; };
    var side = cfg.amount + ' ' + cfg.dir;
    var tips = {
      backoff: 'Off for 60 s, then straight to base, and the item stays at base until it ends. If the item ends first, Backoff ends with it. You can end it early. It is always off for at least 10 s.',
      defer: 'A to ' + target('A') + ', B to ' + target('B') + ' (' + side + ' where each is now) for ' + mmss(cfg.dur) + ', then back to the item’s level over 30 s.',
      cooldown: 'Down to base for ' + cfg.cool + ' s, then back to the item’s level over 30 s.'
    };
    var help = '';
    $('#holds .act').each(function () {
      var k = this.dataset.hold;
      var lanes = up.reduce(function (a, b) { return a.concat(CHS.map(function (ch) { return hold(b, ch); })); }, []);
      var blocked = lanes.length && lanes.every(function (h) { return h && RANK[h.kind] > RANK[k]; });
      this.disabled = !up.length || !!blocked;
      this.dataset.on = lanes.some(function (h) { return h && h.kind === k; });
      set($('#tip-' + k)[0], tips[k]);
      help += '<dt>' + NAME[k] + '</dt><dd>' + tips[k] + '</dd>';
    });
    var $help = $('#holdHelpText');
    if ($help.data('text') !== help) $help.data('text', help).html(help);
    set($('#holdSide')[0], side + ' current');
    $('#holdSide').attr('data-side', cfg.dir);
    $('#holdEvery').prop('hidden', !s.multi);
    $('#hsDir button').each(function () { $(this).toggleClass('on', this.dataset.v === cfg.dir); });
    $('#hsCool button').each(function () { $(this).toggleClass('on', +this.dataset.v === cfg.cool); });
    set($('#hsAmt span')[0], String(cfg.amount));
    set($('#hsDur span')[0], mmss(cfg.dur));
    var isDefault = cfg.dir === 'below' && cfg.amount === 20 && cfg.dur === 60;
    set($('#holdSummary')[0], 'Defer sets A to ' + target('A') + ' and B to ' + target('B') + ' for ' + mmss(cfg.dur) + ', ' + side + ' where each channel is now' +
      (isDefault ? ' (the default)' : '') + '. Changes here apply at once, including to a Defer or Cooldown that is running. Backoff is fixed at 60 s, with at least 10 s off before it can end.');
    paintBar();
  }

  /** Defer's time: single seconds when short, then 5 s steps, then 15 s. */
  function stepDur(v, dir) { var s = dir > 0 ? (v < 10 ? 1 : v < 60 ? 5 : 15) : (v <= 10 ? 1 : v <= 60 ? 5 : 15); return clamp(v + dir * s, 1, 120); }
  /** Shows a new setting at once, so a second press steps on from it, and sends it. */
  function change(patch) {
    if (!page.state()) return;
    $.extend(asked, patch);
    askedAt = performance.now();
    page.send('setHolds', patch);
    paint();
  }

  function bind() {
    var $p = $('#holds');
    $p.on('click', '.act', function () { page.send('holdPress', { kind: this.dataset.hold, box: 'all' }); });
    $('#holdEnd').on('click', function () { page.send('holdEnd', {}); });
    $('#holdHelp').on('click', function () {
      var $t = $('#holdHelpText');
      $t.prop('hidden', !$t.prop('hidden'));
      this.setAttribute('aria-expanded', !$t.prop('hidden'));
    });
    $('#hsDir').on('click', 'button', function () { change({ dir: this.dataset.v }); });
    $('#hsCool').on('click', 'button', function () { change({ cool: +this.dataset.v }); });
    $('#hsAmt').on('click', 'button', function (e) { change({ amount: clamp(settings().amount + (+this.dataset.dir) * (e.shiftKey ? 5 : 1), 0, 50) }); });
    $('#hsDur').on('click', 'button', function () { change({ dur: stepDur(settings().dur, +this.dataset.dir) }); });
  }

  root.Holds = {
    init: function (p) { page = p; bind(); },
    stamp: stamp, any: any, heldBy: heldBy, label: label, at: at, lock: lock, paint: paint
  };
})(window, jQuery);
