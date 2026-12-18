/* Coyote console UI. Renders from a state object and sends commands; knows nothing about the transport.
 *
 *   state.channels.A/.B     base level (set by the person), level (reported by the box), target
 *   state.playlists.A/.B    items with a level relative to the base, play mode (once / loop / shuffle), play order
 *   state.session           length, status and elapsed time of the run that drives both playlists
 *   state.overrides.A/.B    an interruption running or scheduled on that channel; it adds or removes (+ or -) from the level
 *   state.limits            the max intensity (editable in Settings, saved in config.json)
 *   state.prefs             UI preferences saved in config.json: theme, last-used library duration, override form
 *   state.config            where things are saved and the index of saved names and file slugs
 *   state.saved             saved playlists, sessions and override presets
 *   state.boxes             every box (key, name, type, connected, channels, playlists, overrides, device). The page shows one
 *                           at a time, the "viewed" box: state.channels, .playlists, .overrides and .device are that box's,
 *                           so everything below that knows of one box works on it unchanged (see `adopt`). Commands name it.
 */
(function ($, Wave, Backend) {
  'use strict';

  var CHS = ['A', 'B'];
  var reduceMotion = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches;
  var WF = [];                 // waveform library
  var wfById = {};
  var state = null;
  // Clocks are interpolated between server ticks; these remember when each value was received.
  var anchor = { A: { pos: 0, at: 0 }, B: { pos: 0, at: 0 }, ov: { A: 0, B: 0 }, sess: { elapsed: 0, at: 0 }, rate: 1 };
  var sig = {};                // last rendered signature per section, to skip redundant re-renders
  var lib = { id: null, dur: 30, ch: 'AB', level: 0 };   // waveform library selection
  var DUR_PRESETS = [15, 30, 60, 120, 300];
  var saveCtx = null;          // what the save dialog is saving: { kind: 'playlists' | 'sessions' | 'overrides', ch }
  var confirmGo = null;
  var viewKey = null;          // the box the page is showing; kept in localStorage so a reload shows the same one
  try { viewKey = localStorage.getItem('viewBox'); } catch (e) {}
  var BOX_CMDS = 'play pause halt next prev jump mode add remove move update clear save load override cancelOverride intensity bump'.split(' ');

  // The override form lives in the browser, not on the server: nothing is sent until "Send override".
  var ovf = { box: 'view', ch: 'AB', delta: 15, dur: 5, wf: 'SHADE', repeat: false, every: 30, times: 0 };
  var prefsApplied = false;    // the first state seeds the forms from saved preferences; after that the page owns them
  var prefsTimer = null;
  var setMax = null;           // the max intensity being edited in Settings, not saved until the button is pressed

  // ---------- small helpers ----------
  function clamp(v, lo, hi) { return Math.max(lo, Math.min(hi, v)); }
  function fmt(s) {
    s = Math.max(0, Math.round(s));
    return Math.floor(s / 60) + ':' + ('0' + (s % 60)).slice(-2);
  }
  /** Long clock for sessions: 1:05:30 */
  function fmtClock(s) {
    s = Math.max(0, Math.round(s));
    var h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = s % 60;
    return h ? h + ':' + ('0' + m).slice(-2) + ':' + ('0' + r).slice(-2) : m + ':' + ('0' + r).slice(-2);
  }
  function fmtLong(s) {
    s = Math.round(s);
    var h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = s % 60;
    if (h) return h + ' h' + (m ? ' ' + m + ' min' : '');
    return m ? (m + ' min' + (r ? ' ' + r + ' s' : '')) : (r + ' s');
  }
  function fmtSessLen(sec) { return sec ? fmtLong(sec) : 'Until stopped'; }
  /** A signed amount: "+10", "−5". */
  function fmtDelta(v) { return (v < 0 ? '\u2212' : '+') + Math.abs(v); }
  /** A level relative to the base: "Base", "+6", "−4". */
  function fmtLevel(v) { return v === 0 ? 'Base' : (v > 0 ? '+' : '−') + Math.abs(v); }
  function count(n) { return n + (n === 1 ? ' item' : ' items'); }
  function esc(s) { return $('<div>').text(s).html(); }
  function who(ch) { return ch === 'AB' ? 'A and B' : ch; }
  var MODE_LABEL = { once: 'plays once', loop: 'loops', shuffle: 'shuffles' };
  function toast(msg) {
    $('#toastBody').text(msg);
    bootstrap.Toast.getOrCreateInstance(document.getElementById('toast')).show();
  }
  var lastOfflineToast = 0;
  function send(cmd, arg) {
    // the real backend returns false when there is no connection; the mock returns nothing
    // a command about a playlist, a channel or an override is for the box being shown unless it says otherwise
    if (state && viewKey && BOX_CMDS.indexOf(cmd) >= 0) arg = $.extend({ box: viewKey }, arg);
    var sent = Backend.send(cmd, arg) !== false;
    if (!sent && Date.now() - lastOfflineToast > 3000) {
      lastOfflineToast = Date.now();
      toast('Not connected to the server. That was not sent.');
    }
    return sent;
  }
  /** Sends a command and says it worked only if it was actually sent. */
  function sendThen(cmd, arg, message) {
    if (send(cmd, arg)) toast(message);
  }
  function update(key, val, fn) {
    var s = JSON.stringify(val);
    if (sig[key] === s) return;
    sig[key] = s;
    fn();
  }
  function itemStepFor(dur, dir) {
    var step = dur < 60 || (dur === 60 && dir < 0) ? 5 : 15;
    return step * dir;
  }
  // ---------- boxes ----------
  function boxesOf(s) {
    if (s.boxes && s.boxes.length) return s.boxes;
    // a server (or the design preview) that knows of one box
    return [{ key: 'box-1', name: 'Box 1', type: 'COYOTE_030', label: 'Coyote 3.0', connected: s.link === 'ready', ids: [], app: null, device: s.device, channels: s.channels, playlists: s.playlists, overrides: s.overrides }];
  }
  /** Points the single-box fields at the box being shown. `link` becomes that box's: ready only if it is connected. */
  function adopt(s) {
    s.serverLink = s.link;
    s.boxes = boxesOf(s);
    var b = s.boxes.filter(function (x) { return x.key === viewKey; })[0] || s.boxes[0];
    viewKey = b.key;
    s.channels = b.channels; s.playlists = b.playlists; s.overrides = b.overrides; s.device = b.device;
    s.link = b.connected ? 'ready' : (s.serverLink === 'ready' ? 'attached' : s.serverLink);
    s.multi = s.boxes.length > 1;
  }
  function viewBox() { return state.boxes.filter(function (b) { return b.key === viewKey; })[0] || state.boxes[0]; }
  function boxByKey(k) { return state.boxes.filter(function (b) { return b.key === k; })[0]; }
  function is2(b) { return b.type === 'COYOTE_020'; }
  function laneName(ch) { return (state.multi ? viewBox().name + ' channel ' : 'Channel ') + ch; }
  function setView(key) {
    if (!state || key === viewKey || !boxByKey(key)) return;
    viewKey = key;
    try { localStorage.setItem('viewBox', key); } catch (e) {}
    adopt(state);
    var now = performance.now();
    CHS.forEach(function (ch) { anchor[ch] = { pos: pl(ch).pos, at: now }; anchor.ov[ch] = now; });
    sig = {};
    renderState(now);
  }

  function pl(ch) { return state.playlists[ch]; }
  function ceiling() { return state ? state.limits.ceiling : 60; }
  function base(ch) { return state.channels[ch].base; }
  function currentItem(ch) { var p = pl(ch); return p.items[p.index] || null; }
  /** What a channel outputs while `it` plays: the base level plus the item's own level, within the ceiling. */
  function effLevel(ch, it) { return clamp(base(ch) + (it.level || 0), 0, capOf(ch)); }
  /** The most a channel can be at: the max intensity, or the app's own limit for it if that is lower. */
  function capOf(ch) { return state ? state.channels[ch].cap : 60; }
  /**
   * The highest level currently in play on either channel (never below 20). Strips and the scope draw heights against
   * this, not against the max intensity, so shapes stay readable when the max is 200 and the levels in use are small.
   */
  var vmax = 20;
  function refreshViewMax() {
    var m = 20;
    CHS.forEach(function (ch) {
      pl(ch).items.forEach(function (it) { m = Math.max(m, effLevel(ch, it)); });
      var o = state.overrides[ch], it = currentItem(ch);
      if (o) m = Math.max(m, clamp((it ? effLevel(ch, it) : base(ch)) + o.delta, 0, capOf(ch)));
    });
    vmax = m;
  }
  /** Bar height (0..1) for a level in the strips and the scope. Kept above zero so low levels stay visible. */
  function ampScale(level) { return level <= 0 ? 0 : 0.3 + 0.7 * Math.min(1, level / vmax); }
  function anyPlaying() { return CHS.some(function (ch) { return pl(ch).status === 'playing'; }); }
  function anyOverride() { return CHS.some(function (ch) { return !!state.overrides[ch]; }); }
  function sessionRunning() { return state.session.status === 'running'; }
  function busy() { return anyPlaying() || anyOverride() || sessionRunning() || Holds.any(); }
  function nextIndex(ch) {
    var p = pl(ch);
    if (p.cursor + 1 < p.order.length) return p.order[p.cursor + 1];
    if (p.mode !== 'once' && p.nextOrder.length) return p.nextOrder[0];
    return null;
  }

  /** Where a channel's playlist is now. A playlist on hold for an override does not advance. */
  function currentPos(ch) {
    var p = pl(ch), it = currentItem(ch);
    if (!it) return 0;
    var v = p.status === 'playing' && !p.held
      ? anchor[ch].pos + (performance.now() - anchor[ch].at) / 1000 * anchor.rate
      : p.pos;
    return clamp(v, 0, it.dur);
  }
  /** The channel's override with its clock brought up to date, or null. */
  function ovNow(ch) {
    var o = state.overrides[ch];
    if (!o) return null;
    var dt = (performance.now() - anchor.ov[ch]) / 1000 * anchor.rate;
    return {
      o: o,
      elapsed: o.phase === 'active' ? Math.min(o.dur, o.elapsed + dt) : 0,
      nextIn: o.phase === 'waiting' ? Math.max(0, o.nextIn - dt) : 0
    };
  }
  /**
   * True while an override holds a channel and no other playlist is playing: the session clock stands still.
   * If another channel is still playing, the clock keeps running.
   */
  function sessionOnHold() {
    var anyHeld = CHS.some(function (ch) { return pl(ch).held; });
    var anyAdvancing = CHS.some(function (ch) { var p = pl(ch); return p.items.length && p.status === 'playing' && !p.held; });
    return anyHeld && !anyAdvancing;
  }
  function sessElapsed() {
    var s = state.session;
    if (s.status !== 'running' || sessionOnHold()) return s.elapsed;
    var e = anchor.sess.elapsed + (performance.now() - anchor.sess.at) / 1000 * anchor.rate;
    return s.length ? Math.min(e, s.length) : e;
  }

  // ---------- theme ----------
  /** The theme preference ('system', 'light' or 'dark') lives in config.json; localStorage only caches it so the page does not flash. */
  var themePref = 'system';
  var darkQuery = window.matchMedia ? matchMedia('(prefers-color-scheme: dark)') : null;
  function effectiveTheme() { return themePref === 'system' ? (darkQuery && darkQuery.matches ? 'dark' : 'light') : themePref; }
  function applyTheme() {
    var t = effectiveTheme();
    document.documentElement.setAttribute('data-bs-theme', t);
    try { localStorage.setItem('theme', themePref); } catch (e) {}
    $('#btnTheme').attr('aria-label', t === 'dark' ? 'Switch to light theme' : 'Switch to dark theme')
      .find('use').attr('href', t === 'dark' ? '#i-sun' : '#i-moon');
    $('#setTheme button').each(function () { $(this).toggleClass('on', $(this).data('theme') === themePref); });
    refreshScopeColors();
    requestDraw();
  }
  function setPrefs(p) { send('setPrefs', p); }
  /** Remembers the last-used library duration and override form in config.json, shortly after the last change. */
  function savePrefs() {
    clearTimeout(prefsTimer);
    prefsTimer = setTimeout(function () { var form = $.extend({}, ovf); delete form.box; setPrefs({ libDur: lib.dur, ovForm: form }); }, 400);
  }

  // ---------- playlist panels (one per channel, built once) ----------
  function panelHtml(ch) {
    var tbtn = function (t, icon, label) {
      return '<button type="button" class="btn ' + (t === 'play' ? 'btn-ink' : 'btn-quiet') + ' btn-sm-icon" data-t="' + t + '" aria-label="' + label + ' on channel ' + ch + '" title="' + label + '"><svg class="icon" aria-hidden="true"><use href="#' + icon + '"/></svg></button>';
    };
    var mbtn = function (m, label) { return '<button type="button" data-mode="' + m + '">' + label + '</button>'; };
    return '' +
      '<section class="panel plist" id="plist-' + ch + '" data-ch="' + ch + '" aria-labelledby="plTitle-' + ch + '">' +
        '<div class="plist-head">' +
          '<div class="plist-id">' +
            '<span class="chan-badge" aria-hidden="true">' + ch + '</span>' +
            '<div><h2 id="plTitle-' + ch + '">Channel ' + ch + ' playlist</h2><p class="fine pl-summary">No items</p></div>' +
          '</div>' +
          '<div class="plist-actions">' +
            '<div class="dropdown saved-menu" data-kind="playlists" data-ch="' + ch + '"></div>' +
            '<button type="button" class="btn btn-quiet btn-sm btn-clear">Clear</button>' +
            '<button type="button" class="btn btn-ink btn-sm btn-add" data-bs-toggle="offcanvas" data-bs-target="#library" aria-controls="library"><svg class="icon" aria-hidden="true"><use href="#i-plus"/></svg><span>Add waveform</span></button>' +
          '</div>' +
        '</div>' +
        '<div class="pl-bar">' +
          '<div class="pl-transport" role="group" aria-label="Channel ' + ch + ' transport">' +
            tbtn('prev', 'i-prev', 'Previous item') + tbtn('play', 'i-play', 'Play') + tbtn('next', 'i-next', 'Next item') + tbtn('halt', 'i-stop', 'Stop and return to the start') +
          '</div>' +
          '<div class="seg mode-seg" role="group" aria-label="Play order for channel ' + ch + '">' + mbtn('once', 'Once') + mbtn('loop', 'Loop') + mbtn('shuffle', 'Shuffle') + '</div>' +
        '</div>' +
        '<ol class="pl-list"></ol>' +
        '<div class="pl-empty" hidden>' +
          '<p><strong>Channel ' + ch + ' has no waveforms.</strong></p>' +
          '<p>Pick waveforms from the library, or load a saved playlist.</p>' +
          '<button type="button" class="btn btn-ink btn-add" data-bs-toggle="offcanvas" data-bs-target="#library"><svg class="icon" aria-hidden="true"><use href="#i-plus"/></svg><span>Add waveform</span></button>' +
        '</div>' +
      '</section>';
  }

  // ---------- link / pairing / device ----------
  function renderLink() {
    var s = state, txt, up = s.boxes.filter(function (b) { return b.connected; });
    document.body.setAttribute('data-link', s.serverLink);
    if (s.serverLink === 'ready') txt = up.length === 1 ? up[0].name + ' connected' : up.length + ' boxes connected';
    else if (s.serverLink === 'attached') txt = 'App connected, waiting for the box';
    else txt = 'Waiting for the app';
    if (s.serverLink === 'ready' && !s.multi) txt = s.device.name + ' connected';
    $('#linkStatus .txt').text(txt);

    $('#output').prop('hidden', s.multi);
    if (s.multi) {
      $('#deviceTitle').text('DG-LAB app');
      $('#deviceSub').text('App ' + s.app.clientId + ', ' + up.length + ' of ' + s.boxes.length + ' boxes connected');
      $('#battery').prop('hidden', true);
      $('#batteryNone').prop('hidden', true);
      renderPing();
      return;
    }
    $('#deviceTitle').text(s.link === 'ready' ? s.device.name : 'No box yet');
    $('#deviceSub').text(s.link === 'ready'
      ? 'Connected through app ' + s.app.clientId
      : 'App ' + s.app.clientId + ' is connected. In the app, connect to the box over Bluetooth.');
    renderPing();
    var haveBattery = s.link === 'ready' && s.device.battery != null;
    $('#battery').prop('hidden', !haveBattery);
    $('#batteryNone').prop('hidden', s.link !== 'ready' || haveBattery);
    if (haveBattery) {
      $('#batteryFill').css('width', s.device.battery + '%');
      $('#batteryTxt').text(s.device.battery + '%');
    }
  }

  /** How quickly the app answers, and whether it has stopped answering. */
  function renderPing() {
    var pg = state.app.ping, $p = $('#appPing');
    var show = state.serverLink !== 'waiting' && pg && (pg.silent != null || pg.ms != null);
    $p.prop('hidden', !show);
    if (!show) return;
    var st = 'normal', txt, tip = '';
    if (pg.silent != null) { st = 'fault'; txt = 'App not responding for ' + pg.silent + ' s'; tip = 'The app has not answered a ping. The phone may have gone to sleep or lost its Wi-Fi.'; }
    else {
      txt = 'App answers in ' + pg.ms + ' ms';
      if (pg.ms >= 300) st = 'open';
      tip = 'Round trip to the app on the phone. Average ' + pg.avg + ' ms, slowest ' + pg.max + ' ms over the last replies.';
    }
    $('#appPingDot').attr({ 'data-state': st, title: tip });
    $('#appPingTxt').text(txt);
  }

  // ---------- the phone's buttons ----------
  var BTN_TYPES = [
    ['', 'Nothing'], ['stop', 'Stop everything'], ['toggle', 'Pause or resume'], ['next', 'Next item'], ['prev', 'Previous item'],
    ['level', 'Change the level'], ['override', 'Run an override preset'], ['cancelOverride', 'Cancel overrides'],
    ['sessionToggle', 'Start or pause the session'], ['sessionStop', 'Stop the session']
  ];
  var BTN_CH = ['toggle', 'next', 'prev', 'level', 'cancelOverride'];
  var BTN_STEPS = [-5, -4, -3, -2, -1, 1, 2, 3, 4, 5];
  var lastPressSeq = null;
  var lastNoticeSeq = null;

  function opts(list, cur) {
    return list.map(function (o) { return '<option value="' + esc(o[0]) + '"' + (String(o[0]) === String(cur) ? ' selected' : '') + '>' + esc(o[1]) + '</option>'; }).join('');
  }
  function renderButtons() {
    var presets = state.saved.overrides.map(function (o) { return o.name; });
    $('#btnMap').html(state.buttons.map(function (a, n) {
      var type = a ? a.do : '', row = '<li data-n="' + n + '"><span class="bm-n">' + n + '</span><div class="bm-opts">';
      row += '<select class="form-select form-select-sm bm-do" aria-label="Button ' + n + ' does">' + opts(BTN_TYPES, type) + '</select>';
      if (BTN_CH.indexOf(type) >= 0) row += '<select class="form-select form-select-sm bm-ch" aria-label="Button ' + n + ' channel">' + opts([['A', 'Channel A'], ['B', 'Channel B'], ['AB', 'Both']], a.ch) + '</select>';
      if (type === 'level') row += '<select class="form-select form-select-sm bm-delta" aria-label="Button ' + n + ' step">' + opts(BTN_STEPS.map(function (d) { return [d, (d > 0 ? '+' : '\u2212') + Math.abs(d)]; }), a.delta) + '</select>';
      if (type === 'override') {
        var cur = presets.indexOf(a.preset) >= 0 ? a.preset : '';
        row += presets.length
          ? '<select class="form-select form-select-sm bm-preset" aria-label="Button ' + n + ' preset">' + (cur ? '' : '<option value="" selected>Choose a preset</option>') + opts(presets.map(function (p) { return [p, p]; }), cur) + '</select>'
          : '<span class="fine">No override presets saved yet.</span>';
      }
      return row + '</div></li>';
    }).join(''));
  }
  /** Reads one row's selects back into an action. */
  function buttonAction($li) {
    var t = $li.find('.bm-do').val();
    if (!t) return null;
    var a = { do: t }, ch = $li.find('.bm-ch').val();
    if (BTN_CH.indexOf(t) >= 0) a.ch = ch || 'A';
    if (t === 'level') a.delta = +($li.find('.bm-delta').val() || 1);
    if (t === 'override') { a.preset = $li.find('.bm-preset').val() || (state.saved.overrides[0] || {}).name; if (!a.preset) return null; }
    return a;
  }
  /** Shows a message the server wants shown, once (why something was not done). Not on the first state after a reload. */
  function announceNotice() {
    var n = state.notice;
    if (!n) { if (lastNoticeSeq === null) lastNoticeSeq = 0; return; }
    if (lastNoticeSeq !== null && n.seq !== lastNoticeSeq) toast(n.text);
    lastNoticeSeq = n.seq;
  }
  /** Announces a tap on one of the app's buttons, once. */
  function announcePress() {
    var p = state.phone && state.phone.press;
    if (!p) { if (lastPressSeq === null) lastPressSeq = 0; return; }
    if (lastPressSeq !== null && p.seq !== lastPressSeq) {
      toast(p.text);
      var $li = $('#btnMap li[data-n="' + p.button + '"]').addClass('hit');
      setTimeout(function () { $li.removeClass('hit'); }, 1200);
    }
    lastPressSeq = p.seq;
  }

  /** What can be pressed right now: transport needs a box and items; levels are locked while an override owns the channel. */
  function syncControls() {
    var notReady = state.link !== 'ready', allEmpty = true, anyReady = state.serverLink === 'ready';
    state.boxes.forEach(function (b) { CHS.forEach(function (ch) { if (b.playlists[ch].items.length) allEmpty = false; }); });
    CHS.forEach(function (ch) {
      var empty = !pl(ch).items.length, overridden = !!state.overrides[ch];
      $('#plist-' + ch + ' .pl-transport button').prop('disabled', notReady || empty);
      $('.chan[data-ch="' + ch + '"]').toggleClass('is-overridden', overridden)
        .find('input.level, [data-bump]').prop('disabled', notReady || overridden);
    });
    $('#btnPlay,#btnHalt').prop('disabled', !anyReady || allEmpty);
    $('#btnOvSend').prop('disabled', ovf.box === 'all' ? !anyReady : notReady);
    Holds.lock(ovf.ch === 'AB' ? CHS : [ovf.ch], ovf.box === 'all');
  }

  function renderPairing() {
    var p = state.pairing;
    $('#qrImg').attr('src', p.qr);
    $('#pairUrl').val(p.url);
    var port = '';
    try { port = new URL(p.url.replace(/^ws/, 'http')).port; } catch (e) {}
    $('#pairNet').text(p.via === 'tailscale' ? 'Through Tailscale, at ' + p.ip + '.' : p.iface ? 'Wi-Fi ' + p.iface + ' at ' + p.ip + (port ? ', port ' + port : '') + '.' : 'Address ' + p.ip + (port ? ', port ' + port : '') + '.');
    $('#pairStep1').text(p.via === 'tailscale' ? 'Put your phone on your Tailscale network: the Tailscale app on, signed in to the same account as this computer.' : 'Put your phone on the same Wi-Fi as this computer.');
  }

  /** The remote access switch in Settings: hidden when this run cannot offer it, and says what it is doing when it is on. */
  function renderRemote() {
    var r = state.remote || { supported: false };
    $('#setRemoteSec').prop('hidden', !r.supported);
    if (!r.supported) return;
    $('#setRemote').prop('checked', r.on);
    var info = !r.on ? 'Off. The pairing code gives the Wi-Fi address.' : r.active ? 'On. The pairing code gives ' + r.host + '. The page is at ' + r.page + ' on any device on your Tailscale network.' : (r.note || 'Looking for the Tailscale address.');
    $('#setRemoteInfo').text(info).toggleClass('set-warn', r.on && !r.active && !!r.note);
  }

  /** The Wi-Fi | Tailscale choice on the pairing card: what the code and address give. Shows what was asked for, and says so when
   *  Tailscale was asked for but there is no address yet (the code is still the Wi-Fi one then). */
  function renderPairVia() {
    var r = state.remote || { supported: false };
    $('#pairViaBox').prop('hidden', !r.supported);
    if (!r.supported) return;
    $('#pairVia button').each(function () {
      var on = ($(this).data('via') === 'tailscale') === !!r.on;
      $(this).toggleClass('on', on).attr('aria-pressed', on ? 'true' : 'false');
    });
    var wait = r.on && !r.active;
    $('#pairViaNote').prop('hidden', !wait).text(wait ? 'The code is still the Wi-Fi address. ' + (r.note || 'Looking for the Tailscale address.') : '');
  }

  // ---------- base level ----------
  /** What the box says about each channel's output circuit (props.channelAStatus / channelBStatus). */
  var CIRCUIT = {
    0: ['none', 'No output', 'The box detects no output on this channel, or it is too low to detect.'],
    1: ['open', 'Open circuit', 'The circuit is not closed: an electrode is off, a lead is unplugged or there is no contact.'],
    2: ['normal', 'Normal', 'The output circuit is normal.'],
    3: ['fault', 'Output fault', 'The box reports an output fault on this channel.'],
    4: ['blocked', 'Blocked', 'The box has blocked this channel\'s output.']
  };
  function renderCircuit($c, code, ready) {
    var info = ready && code != null ? CIRCUIT[code] : null, $e = $c.find('[data-circuit]');
    $e.prop('hidden', !info);
    if (!info) return;
    $e.attr({ 'data-state': info[0], title: info[2] }).find('span').text(info[1]);
  }

  /** What the app says about a channel's own limits: a cap below the max intensity, muted, overheated. */
  function renderLimit($c, c, ready) {
    var l = c.limit, bits = [];
    if (ready === undefined) ready = state.link === 'ready';
    if (ready && l) {
      if (l.cap != null && l.cap < state.limits.ceiling) {
        bits.push('The app limits this channel to ' + l.cap + (l.comfort != null && l.absolute != null ? ' (comfort limit ' + l.comfort + ', absolute limit ' + l.absolute + ')' : '') + '.');
      }
      if (l.muted) bits.push('Muted in the app.');
      if (l.overheat) bits.push('Overheated: the app holds the output at ' + (l.overheatPercent != null ? l.overheatPercent + '%' : 'a reduced level') + '.');
    }
    $c.find('[data-limit]').prop('hidden', !bits.length).text(bits.join(' '));
  }

  function renderOutput() {
    var lim = state.limits;
    $('#ceilingNote').html('Playlist items add to or remove from this base. Output never goes above the max intensity of ' + lim.ceiling + '. <button type="button" class="link-btn" data-bs-toggle="modal" data-bs-target="#settingsModal">Change it in Settings</button>.');
    CHS.forEach(function (ch) {
      var c = state.channels[ch], o = state.overrides[ch], p = pl(ch), it = currentItem(ch);
      var $c = $('.chan[data-ch="' + ch + '"]'), $r = $c.find('input.level'), cap = '';
      if (o && o.phase === 'active') cap = 'Override ' + fmtDelta(o.delta) + ', output now ' + c.level;
      else if (p.status === 'playing' && !p.held && it) cap = 'Output now ' + c.level + (it.level ? ', ' + fmtLevel(it.level) + ' from base' : '');
      cap = Holds.label(viewBox(), ch) || cap;
      $c.find('[data-level]').text(c.base);
      $c.find('[data-set]').text(cap);
      renderCircuit($c, c.circuit, state.link === 'ready');
      renderLimit($c, c);
      $r.attr('max', c.cap);
      if (!$r.is(':active') && document.activeElement !== $r[0]) $r.val(c.base);
      setFill($r);
    });
  }
  // ---------- several boxes: a card for each, and which one is shown ----------
  function laneHtml(b, ch) {
    var c = b.channels[ch], nm = esc(b.name) + ' channel ' + ch;
    return '<div class="lane" data-box="' + esc(b.key) + '" data-ch="' + ch + '">' +
      '<span class="chan-badge" aria-hidden="true">' + ch + '</span>' +
      '<output class="num" data-level aria-label="' + nm + ' level">0</output>' +
      '<input type="range" class="level" min="0" max="' + c.cap + '" step="1" value="0" aria-label="' + nm + ' target level">' +
      '<div class="lane-sub"><span class="circuit" data-circuit hidden><i aria-hidden="true"></i><span></span></span>' +
      (is2(b) ? '<span class="fine">Circuit not reported by the 2.0</span>' : '') +
      '<span class="fine" data-limit hidden></span><span class="fine" data-set></span></div></div>';
  }
  function renderBoxes() {
    $('#boxes').prop('hidden', !state.multi);
    if (!state.multi) { $('#boxes').empty(); return; }
    $('#boxes').html(state.boxes.map(function (b) {
      return '<section class="rail-sec box-sec" data-box="' + esc(b.key) + '" aria-label="' + esc(b.name) + '">' +
        '<div class="box-head"><div class="grow"><h2><button type="button" data-view="' + esc(b.key) + '" title="Show ' + esc(b.name) + ' in the playlists and session tiles">' + esc(b.name) + '</button>' +
        '<span class="tag' + (is2(b) ? ' t2' : '') + '">' + esc(b.label || b.type) + '</span></h2><p class="fine" data-sub></p></div>' +
        '<button type="button" class="btn btn-stop btn-sm" data-act="stopbox" title="Stop ' + esc(b.name) + ' only"><svg class="icon" aria-hidden="true"><use href="#i-stop"/></svg><span>Stop</span></button></div>' +
        '<div class="box-meta" data-battery hidden><div class="battery"><div class="battery-bar"><i></i></div><span></span></div></div>' +
        CHS.map(function (ch) { return laneHtml(b, ch); }).join('') + '</section>';
    }).join(''));
    paintBoxes();
  }
  function paintBoxes() {
    if (!state.multi) return;
    state.boxes.forEach(function (b) {
      var $s = $('#boxes .box-sec[data-box="' + b.key + '"]'), bat = b.device && b.device.battery;
      $s.toggleClass('is-shown', b.key === viewKey).toggleClass('is-down', !b.connected);
      $s.find('[data-sub]').text(b.connected ? (b.key === viewKey ? 'Shown in the playlists and session tiles. ' : '') + 'App ' + (b.app || '') : 'Not connected. Nothing is sent to it.');
      $s.find('[data-act="stopbox"]').prop('hidden', !b.connected);
      $s.find('[data-battery]').prop('hidden', !b.connected || bat == null);
      if (b.connected && bat != null) { $s.find('.battery-bar i').css('width', bat + '%'); $s.find('.battery span').text(bat + '%'); }
      CHS.forEach(function (ch) {
        var c = b.channels[ch], o = b.overrides[ch], p = b.playlists[ch], it = p.items[p.index], cap = '';
        var $l = $s.find('.lane[data-ch="' + ch + '"]'), $r = $l.find('input.level');
        if (o && o.phase === 'active') cap = 'Override ' + fmtDelta(o.delta) + ', output now ' + c.level;
        else if (p.status === 'playing' && !p.held && it) cap = 'Output now ' + c.level + (it.level ? ', ' + fmtLevel(it.level) + ' from base' : '');
        $l.toggleClass('is-down', !b.connected).toggleClass('is-overridden', !!o);
        cap = Holds.label(b, ch) || cap;
        $l.find('[data-level]').text(c.base);
        $l.find('[data-set]').text(cap);
        renderCircuit($l, c.circuit, b.connected);
        renderLimit($l, c, b.connected);
        $r.attr('max', c.cap).prop('disabled', !b.connected || !!o);
        if (!$r.is(':active') && document.activeElement !== $r[0]) $r.val(c.base);
        setFill($r);
      });
    });
  }
  function renderBoxBar() {
    $('#boxBar').prop('hidden', !state.multi);
    if (!state.multi) return;
    $('#boxSeg').html(state.boxes.map(function (b) {
      return '<button type="button" data-view="' + esc(b.key) + '"' + (b.key === viewKey ? ' class="on"' : '') + '>' + esc(b.name) + (is2(b) ? ' (2.0)' : '') + (b.connected ? '' : ' (not connected)') + '</button>';
    }).join(''));
    $('#boxBarNote').text('The session tiles, scope, override and playlists below are for ' + viewBox().name + '. Stop and the session reach every box.');
  }
  /** One line for each box that is not the one shown: what each of its channels is doing. Click one to show it. */
  function paintOther() {
    var others = state.multi ? state.boxes.filter(function (b) { return b.key !== viewKey; }) : [];
    var html = others.map(function (b) {
      var bits = CHS.map(function (ch) {
        var p = b.playlists[ch], o = b.overrides[ch], it = p.items[p.index], wf = it && wfById[it.wf], t;
        if (!b.connected) t = 'not connected';
        else if (o && o.phase === 'active') t = 'override ' + fmtDelta(o.delta);
        else if (wf && p.status !== 'stopped') t = wf.name + (p.status === 'paused' ? ' (paused)' : '');
        else t = p.items.length ? 'stopped' : 'nothing queued';
        if (b.connected && Holds.heldBy(b, ch)) t += ' (' + Holds.heldBy(b, ch) + ')';
        return ch + ': ' + esc(t);
      });
      return '<button type="button" class="other-row" data-view="' + esc(b.key) + '" title="Show ' + esc(b.name) + '"><b>' + esc(b.name) + '</b><span class="fine">' + bits.join(' &middot; ') + '</span></button>';
    }).join('');
    var $o = $('#otherBoxes');
    $o.prop('hidden', !others.length);
    if ($o.data('html') !== html) { $o.data('html', html).html(html); }
  }

  function setFill($r) {
    var max = +$r.attr('max') || 1;
    $r.css('--fill', (100 * $r.val() / max) + '%');
  }

  // ---------- playlists ----------
  function renderList(ch) {
    var p = pl(ch), items = p.items, $panel = $('#plist-' + ch);
    var total = items.reduce(function (a, it) { return a + it.dur; }, 0);
    $panel.find('.plist-id h2').text(laneName(ch) + ' playlist');
    var counts = items.length ? count(items.length) + ', ' + fmtLong(total) : 'No items';
    var tag = p.name ? '<span class="pl-loaded">' + esc(p.name) + '</span>' + (p.dirty ? ' (edited)' : '') + '. ' : (items.length ? 'Not saved. ' : '');
    $panel.find('.pl-summary').html(tag + counts);
    $panel.find('.mode-seg button').each(function () { $(this).toggleClass('on', $(this).data('mode') === p.mode); });
    $panel.find('.btn-clear').prop('disabled', !items.length);
    $panel.find('.pl-empty').prop('hidden', !!items.length);
    $panel.find('.pl-list').prop('hidden', !items.length);
    $panel.find('[data-t="play"]')
      .attr('aria-label', (p.status === 'playing' ? 'Pause' : 'Play') + ' on channel ' + ch)
      .attr('title', p.status === 'playing' ? 'Pause' : 'Play')
      .find('use').attr('href', p.status === 'playing' ? '#i-pause' : '#i-play');

    var html = items.map(function (it, i) {
      var wf = wfById[it.wf];
      if (!wf) return '';
      var eff = effLevel(ch, it);
      var active = p.status !== 'stopped' && i === p.index;
      var cls = 'pl-row' + (active ? ' is-active' : '') + (active && p.status === 'playing' && !p.held ? ' is-playing' : '') + (active && (p.status === 'paused' || (p.status === 'playing' && p.held)) ? ' is-paused' : '');
      return '' +
        '<li class="' + cls + '" data-id="' + it.id + '" data-index="' + i + '">' +
          '<div class="pl-order">' +
            '<button type="button" class="pl-move" data-act="up" aria-label="Move ' + esc(wf.name) + ' up"' + (i === 0 ? ' disabled' : '') + '><svg class="icon" aria-hidden="true"><use href="#i-up"/></svg></button>' +
            '<button type="button" class="pl-grip" aria-label="Drag to reorder ' + esc(wf.name) + '"><svg class="icon" aria-hidden="true"><use href="#i-grip"/></svg></button>' +
            '<button type="button" class="pl-move" data-act="down" aria-label="Move ' + esc(wf.name) + ' down"' + (i === items.length - 1 ? ' disabled' : '') + '><svg class="icon" aria-hidden="true"><use href="#i-down"/></svg></button>' +
          '</div>' +
          '<button type="button" class="pl-idx" data-act="play" aria-label="Play ' + esc(wf.name) + ' on channel ' + ch + '">' +
            '<span class="n">' + (i + 1) + '</span>' +
            '<svg class="icon ico-play" aria-hidden="true"><use href="#i-play"/></svg>' +
            '<svg class="icon ico-pause" aria-hidden="true"><use href="#i-pause"/></svg>' +
            '<span class="eq" aria-hidden="true"><i></i><i></i><i></i></span>' +
          '</button>' +
          '<div class="pl-name"><strong>' + esc(wf.name) + '</strong><span class="pl-meta">Level ' + eff + ', ' + wf.loop.toFixed(1) + ' s loop' + (is2(viewBox()) ? ', converted for the 2.0' : '') + '</span></div>' +
          '<div class="pl-strip"><svg viewBox="0 0 240 32" preserveAspectRatio="none" aria-hidden="true"><path d="' + Wave.area(wf, it.dur, 240, 32, ampScale(eff)) + '"/></svg><i class="pl-prog"></i></div>' +
          '<div class="pl-steps">' +
          '<div class="dur lvl" role="group" aria-label="Level of ' + esc(wf.name) + ' relative to the base level" title="Level relative to the base level. Shift-click changes it by 5.">' +
            '<button type="button" data-act="lvl" data-dir="-1" aria-label="Lower">&minus;</button>' +
            '<span>' + fmtLevel(it.level || 0) + '</span>' +
            '<button type="button" data-act="lvl" data-dir="1" aria-label="Higher">+</button>' +
          '</div>' +
          '<div class="dur" role="group" aria-label="Duration of ' + esc(wf.name) + '">' +
            '<button type="button" data-act="dur" data-dir="-1" aria-label="Shorter">&minus;</button>' +
            '<span>' + fmt(it.dur) + '</span>' +
            '<button type="button" data-act="dur" data-dir="1" aria-label="Longer">+</button>' +
          '</div>' +
          '</div>' +
          '<button type="button" class="pl-del" data-act="del" aria-label="Remove ' + esc(wf.name) + '"><svg class="icon" aria-hidden="true"><use href="#i-x"/></svg></button>' +
        '</li>';
    }).join('');
    $panel.find('.pl-list').html(html);
    updateProgress();
  }

  // ---------- saved playlists, sessions and override presets (one dropdown component) ----------
  var KIND_LABEL = { playlists: 'Saved playlists', sessions: 'Saved sessions', overrides: 'Presets' };
  var KIND_NOUN = { playlists: 'playlist', sessions: 'session', overrides: 'preset' };

  function savedMeta(kind, s) {
    if (kind === 'playlists') {
      var total = s.items.reduce(function (a, it) { return a + it.dur; }, 0);
      return count(s.items.length) + ', ' + fmtLong(total) + ', ' + MODE_LABEL[s.mode];
    }
    if (kind === 'sessions') {
      var boxes = sessionBoxes(s), many = boxes.length > 1;
      var holds = boxes.some(function (b) { return b.A.base != null || b.B.base != null; });
      return fmtSessLen(s.length) + '. ' + (holds ? '' : 'No levels saved. ') + boxes.map(function (b) {
        return (many ? b.name + ': ' : '') + CHS.map(function (ch) { return ch + ' ' + count(b[ch].items.length) + (b[ch].base != null ? ' at ' + b[ch].base : ''); }).join(', ') + '.';
      }).join(' ');
    }
    var t = (s.ch === 'AB' ? 'A+B' : s.ch) + ' ' + fmtDelta(s.delta) + ' for ' + fmt(s.dur);
    if (s.every) t += ', every ' + fmt(s.every) + (s.times ? ', ' + s.times + ' runs' : ', until cancelled');
    return t;
  }

  /** The boxes of a saved session with their channels. The session's own A and B belong to the box named by `box`. */
  function sessionBoxes(s) {
    var named = function (key, saved) { var b = boxByKey(key); return b ? b.name : (saved || key); };
    var key = s.box || state.boxes[0].key;
    return [{ key: key, name: named(key), A: s.A, B: s.B }].concat((s.boxes || []).map(function (b) { return { key: b.key, name: named(b.key, b.name), A: b.A, B: b.B }; }));
  }
  function joinNames(n) { return n.length < 2 ? n.join('') : n.slice(0, -1).join(', ') + ' and ' + n[n.length - 1]; }
  /**
   * The boxes a saved session cannot be loaded without. It uses the boxes that have something to play in it. One that is
   * not known (it was forgotten) always stops it; with more than one box used, every one must also be connected.
   */
  function sessionNeeds(saved) {
    var used = sessionBoxes(saved).filter(function (b) { return b.A.items.length || b.B.items.length; });
    var gone = used.filter(function (b) { return !boxByKey(b.key); }).map(function (b) { return b.name; });
    var off = used.length >= 2 ? used.filter(function (b) { return boxByKey(b.key) && !boxByKey(b.key).connected; }).map(function (b) { return b.name; }) : [];
    var all = used.map(function (b) { return b.name; }), text = '';
    if (gone.length) text = '\u201c' + saved.name + '\u201d uses ' + joinNames(gone) + ', which this program no longer has. It was not loaded.';
    else if (off.length) text = '\u201c' + saved.name + '\u201d uses ' + all.length + ' boxes (' + joinNames(all) + '), and ' + joinNames(off) + (off.length === 1 ? ' is' : ' are') + ' not connected, so it was not loaded. Connect ' + (off.length === 1 ? 'it' : 'them') + ' in the DG-LAB app and load it again.';
    return { gone: gone, off: off, text: text };
  }
  var BIG_RAISE = 30;   // a load that raises a level by more than this asks first, as dgctl does
  /** What loading this session would raise by more than BIG_RAISE, as sentences, for the boxes that are connected. */
  function sessionRaises(saved) {
    var out = [];
    sessionBoxes(saved).forEach(function (sb) {
      var b = boxByKey(sb.key);
      if (!b || !b.connected) return;
      CHS.forEach(function (ch) {
        var to = sb[ch].base == null ? null : Math.min(sb[ch].base, b.channels[ch].cap), from = b.channels[ch].base;
        if (to != null && to - from > BIG_RAISE) out.push((state.multi ? b.name + ' channel ' : 'channel ') + ch + ' from ' + from + ' to ' + to);
      });
    });
    return out;
  }

  /** The saved thing this dropdown is attached to: the channel's playlist, or the session. */
  function ownerOf(kind, ch) { return kind === 'playlists' ? pl(ch) : kind === 'sessions' ? state.session : null; }
  function ownerEmpty(kind, ch) {
    if (kind === 'playlists') return !pl(ch).items.length;
    if (kind === 'sessions') return !state.boxes.some(function (b) { return CHS.some(function (c) { return b.playlists[c].items.length; }); });
    return false;
  }

  function menuHtml(kind, ch) {
    var list = state.saved[kind], owner = ownerOf(kind, ch);
    var items = list.length ? list.map(function (s) {
      var current = owner && owner.name === s.name, need = kind === 'sessions' ? sessionNeeds(s) : null;
      return '<div class="sm-item' + (current ? ' is-current' : '') + (need && need.text ? ' is-blocked' : '') + '">' +
        '<button type="button" class="sm-load" data-name="' + esc(s.name) + '"><span class="sm-name">' + esc(s.name) + (current ? ' <svg class="icon" aria-hidden="true"><use href="#i-check"/></svg>' : '') + '</span><span class="sm-meta">' + esc(savedMeta(kind, s)) + '</span>' + (need && need.text ? '<span class="sm-meta sm-need">' + esc(need.gone.length ? 'Needs ' + joinNames(need.gone) + ', which was removed.' : 'Needs ' + joinNames(need.off) + ' connected.') + '</span>' : '') + '</button>' +
        '<button type="button" class="sm-del" data-name="' + esc(s.name) + '" aria-label="Delete ' + esc(s.name) + '"><svg class="icon" aria-hidden="true"><use href="#i-x"/></svg></button>' +
        '</div>';
    }).join('') : '<p class="sm-empty fine">Nothing saved yet.</p>';
    var actions = '';
    if (owner && owner.name && (owner.dirty || owner.levels === false)) actions += '<button type="button" class="dropdown-item sm-update">' + (owner.levels === false ? 'Save changes and levels to' : 'Save changes to') + ' &ldquo;' + esc(owner.name) + '&rdquo;</button>';
    var saveLabel = kind === 'overrides' ? 'Save current settings&hellip;' : 'Save as new ' + KIND_NOUN[kind] + '&hellip;';
    actions += '<button type="button" class="dropdown-item sm-saveas"' + (ownerEmpty(kind, ch) ? ' disabled' : '') + '>' + saveLabel + '</button>';
    return '<button type="button" class="btn btn-quiet btn-sm dropdown-toggle" data-bs-toggle="dropdown" data-bs-auto-close="outside" aria-expanded="false"><svg class="icon" aria-hidden="true"><use href="#i-bookmark"/></svg><span>' + KIND_LABEL[kind] + '</span></button>' +
      '<div class="dropdown-menu dropdown-menu-end"><div class="sm-list">' + items + '</div><div class="dropdown-divider"></div>' + actions + '</div>';
  }

  function renderMenus() {
    $('.saved-menu').each(function () {
      var $m = $(this);
      $m.html(menuHtml($m.data('kind'), $m.data('ch')));
    });
  }
  function closeMenu(el) {
    var t = $(el).closest('.saved-menu').find('.dropdown-toggle')[0];
    if (t) bootstrap.Dropdown.getOrCreateInstance(t).hide();
  }
  function findSaved(kind, name) {
    var n = String(name || '').trim().toLowerCase();
    return state.saved[kind].filter(function (s) { return s.name.toLowerCase() === n; })[0] || null;
  }

  function askConfirm(title, body, goLabel, onGo) {
    $('#confirmTitle').text(title); $('#confirmBody').text(body); $('#btnConfirmGo').text(goLabel);
    confirmGo = onGo;
    bootstrap.Modal.getOrCreateInstance(document.getElementById('confirmModal')).show();
  }

  /** Loading replaces the channel's list, so ask first when that would throw away work that is not saved. */
  function loadPlaylist(ch, name) {
    var p = pl(ch), go = function () { sendThen('load', { ch: ch, name: name }, 'Loaded ' + name + ' on channel ' + ch + '. Press play to start it.'); };
    if (!p.items.length || (p.name && !p.dirty)) { go(); return; }
    var lost = p.name ? 'Your edits to ' + p.name + ' have not been saved.' : 'The ' + p.items.length + ' items on channel ' + ch + ' are not saved.';
    askConfirm('Replace the channel ' + ch + ' playlist?', lost + (p.status !== 'stopped' ? ' Playback on channel ' + ch + ' will stop.' : ''), 'Replace', go);
  }
  /**
   * Loading a session sets the base level, playlist and play order of every channel it holds, and the length. It starts
   * nothing. Ask first when that would throw away work that is not saved, or raise a level by a lot.
   */
  function loadSession(name) {
    var saved = findSaved('sessions', name), s = state.session;
    var need = saved && sessionNeeds(saved);
    if (need && need.text) { toast(need.text); return; }   // the server refuses too; this says so without asking about anything else first
    var have = state.boxes.some(function (b) { return CHS.some(function (ch) { return b.playlists[ch].items.length; }); });
    var holds = saved && sessionBoxes(saved).some(function (b) { return b.A.base != null || b.B.base != null; });
    var go = function () {
      sendThen('loadSession', { name: name }, holds ? 'Loaded ' + name + ': the base levels, playlists and length are set. Press Start session when you are ready.'
        : 'Loaded ' + name + ': the playlists and length are set. It holds no levels (it was saved before levels were kept), so the levels are as they were. Set them, then Save changes and levels in Saved sessions.');
    };
    var notes = [], raises = saved ? sessionRaises(saved) : [];
    if (have && !(s.name && !s.dirty)) notes.push(s.name ? 'Your edits to ' + s.name + ' have not been saved.' : 'The current playlists are not saved as a session.');
    if (raises.length) notes.push('Loading it raises ' + raises.join(', ') + '. Nothing plays until you start the session.');
    if (!notes.length) { go(); return; }
    if (s.status === 'running' || s.status === 'paused') notes.push('The session will stop.');
    askConfirm(raises.length ? 'Load this session?' : 'Replace the playlists?', notes.join(' '), raises.length ? 'Load' : 'Replace', go);
  }

  function openSave(kind, ch) {
    saveCtx = { kind: kind, ch: ch };
    var owner = ownerOf(kind, ch);
    $('#saveTitle').text(kind === 'playlists' ? 'Save channel ' + ch + ' playlist' : kind === 'sessions' ? 'Save session' : 'Save override preset');
    $('#saveName').val(owner && owner.name ? owner.name : '');
    updateSaveHint();
    bootstrap.Modal.getOrCreateInstance(document.getElementById('saveModal')).show();
  }
  function updateSaveHint() {
    if (!saveCtx) return;
    var name = $('#saveName').val().trim(), exists = name && findSaved(saveCtx.kind, name);
    var what = saveCtx.kind === 'sessions' ? 'Keeps the base level, playlist and play order of every channel, and the length. Levels are kept for the boxes that are connected.' : '';
    $('#saveHint').text(exists ? 'A ' + KIND_NOUN[saveCtx.kind] + ' with this name exists. Saving replaces it.' + (what ? ' ' + what : '') : what);
    $('#btnSaveGo').text(exists ? 'Replace' : 'Save').prop('disabled', !name);
  }

  function useOverridePreset(s) {
    ovf = { ch: s.ch, delta: s.delta, dur: s.dur, wf: s.wf, repeat: s.every > 0, every: s.every || ovf.every, times: s.times || 0 };
    renderOvForm(); savePrefs();
    toast('Loaded preset ' + s.name + '. Press Send override to run it.');
  }

  // ---------- override form ----------
  function stepDur(v, dir) { var s = dir > 0 ? (v < 10 ? 1 : v < 60 ? 5 : 15) : (v <= 10 ? 1 : v <= 60 ? 5 : 15); return clamp(v + dir * s, 1, 600); }
  function stepEvery(v, dir, min) { var s = dir > 0 ? (v < 60 ? 5 : 15) : (v <= 60 ? 5 : 15); return clamp(v + dir * s, min, 3600); }
  /** Session length in seconds: 0 means until stopped. Steps of 5 min, then 15, then 30. */
  function stepSess(v, dir) {
    var m = v / 60, s = dir > 0 ? (m < 60 ? 5 : m < 180 ? 15 : 30) : (m <= 60 ? 5 : m <= 180 ? 15 : 30);
    return clamp(m + dir * s, 0, 480) * 60;
  }

  /** Fills a slider's track from zero to its value, so a negative value fills leftwards. */
  function setSignedFill($r) {
    var min = +$r.attr('min'), max = +$r.attr('max'), v = +$r.val(), span = (max - min) || 1;
    var zero = 100 * (0 - min) / span, at = 100 * (v - min) / span;
    $r.css({ '--a': Math.min(zero, at) + '%', '--b': Math.max(zero, at) + '%' });
  }
  function ovChanged() { renderOvForm(); savePrefs(); }

  function renderOvForm() {
    var cap = ceiling();
    ovf.delta = clamp(ovf.delta, -cap, cap);
    if (ovf.every < ovf.dur + 1) ovf.every = ovf.dur + 1;
    $('#ovSeg button').each(function () { $(this).toggleClass('on', $(this).data('ch') === ovf.ch); });
    $('#ovBoxField').prop('hidden', !state.multi);
    if (state.multi) {
      $('#ovBoxSeg').html('<button type="button" data-ovbox="view"' + (ovf.box !== 'all' ? ' class="on"' : '') + '>' + esc(viewBox().name) + '</button><button type="button" data-ovbox="all"' + (ovf.box === 'all' ? ' class="on"' : '') + '>All boxes</button>');
    }
    $('.ov-strength').attr('data-ch', ovf.ch === 'AB' ? '' : ovf.ch);
    var $s = $('#ovStrength').attr({ min: -cap, max: cap }).val(ovf.delta);
    setSignedFill($s);
    $('#ovStrengthNum').text(fmtDelta(ovf.delta));
    $('#ovDur span').text(fmt(ovf.dur));
    $('#ovWave').val(ovf.wf);
    $('#ovRepeat').prop('checked', ovf.repeat);
    $('#ovRepeatOpts').prop('hidden', !ovf.repeat);
    $('#ovEvery span').text(fmt(ovf.every));
    $('#ovTimes span').text(ovf.times ? ovf.times : 'Until cancelled');
    var what = ovf.delta > 0 ? 'Adds ' + ovf.delta + ' to ' : ovf.delta < 0 ? 'Removes ' + Math.abs(ovf.delta) + ' from ' : 'Keeps the level the same on ';
    var text = what + who(ovf.ch) + (state.multi ? (ovf.box === 'all' ? ' on every box' : ' on ' + viewBox().name) : '') + ' for ' + fmt(ovf.dur);
    if (ovf.repeat) text += ', starting again every ' + fmt(ovf.every) + (ovf.times ? ', ' + ovf.times + ' runs in all' : ', until cancelled');
    $('#ovSummary').text(text + '. The level stays between 0 and the max intensity.');
  }

  function ovParams() {
    return { box: state.multi && ovf.box === 'all' ? 'all' : undefined, ch: ovf.ch, delta: ovf.delta, dur: ovf.dur, wf: ovf.wf, every: ovf.repeat ? ovf.every : 0, times: ovf.repeat ? ovf.times : 0 };
  }

  /** One status line per channel that has an override running or scheduled. */
  function paintOvActive() {
    var any = false;
    CHS.forEach(function (ch) {
      var v = ovNow(ch), $li = $('#ovActive li[data-ch="' + ch + '"]');
      $li.prop('hidden', !v);
      if (!v) return;
      any = true;
      var o = v.o, run = o.every ? ' Run ' + (o.phase === 'active' ? o.runIndex : o.runIndex + 1) + (o.times ? ' of ' + o.times : '') + '.' : '';
      $li.find('.ov-active-text').text(o.phase === 'active'
        ? 'Overriding with ' + fmtDelta(o.delta) + ', ' + fmt(o.dur - v.elapsed) + ' left.' + run
        : 'Next override ' + fmtDelta(o.delta) + ' in ' + fmt(v.nextIn) + '.' + run);
    });
    $('#ovActive').prop('hidden', !any);
  }

  // ---------- session ----------
  function renderSession() {
    var s = state.session, a = state.boxes.reduce(function (n, bx) { return n + bx.playlists.A.items.length; }, 0), b = state.boxes.reduce(function (n, bx) { return n + bx.playlists.B.items.length; }, 0);
    var tag = s.name ? '<span class="pl-loaded">' + esc(s.name) + '</span>' + (s.dirty ? ' (edited)' : '') + '. ' : (a || b ? 'Not saved. ' : '');
    $('#sessSummary').html(tag + state.boxes.map(function (bx) {
      return (state.multi ? esc(bx.name) + ': ' : '') + 'A has ' + count(bx.playlists.A.items.length) + ', B has ' + count(bx.playlists.B.items.length) + '.';
    }).join(' '));
    $('#sessLen span').text(fmtSessLen(s.length));
    $('#btnSessClear').prop('disabled', !a && !b && !s.name);   // nothing loaded, nothing to clear
    var label = s.status === 'running' ? 'Pause session' : s.status === 'paused' ? 'Resume session' : 'Start session';
    $('#btnPlay span').text(label);
    $('#btnPlay use').attr('href', s.status === 'running' ? '#i-pause' : '#i-play');
    updateProgress();
    requestDraw();
  }

  function paintSession() {
    var s = state.session, len = s.length, e = len ? Math.min(sessElapsed(), len) : sessElapsed();
    var hold = s.status === 'running' && sessionOnHold();
    var status = hold ? 'On hold for an override' : { running: 'Running', paused: 'Paused', finished: 'Finished', stopped: 'Not started' }[s.status];
    $('#sessStatus').text(status);
    $('#sessClock').text(len ? fmtClock(e) + ' of ' + fmtClock(len) : fmtClock(e));
    $('#sessBar').css('width', (len ? 100 * Math.min(1, e / len) : 0) + '%');
    var note;
    if (state.serverLink !== 'ready') note = 'Pair the app and connect the box to start a session.';
    else if (s.status === 'finished') note = 'The session reached its length and playback stopped.';
    else if (hold) note = 'The session clock is paused while an override runs. ' + (len ? fmtClock(Math.max(0, len - e)) + ' left.' : '');
    else if (s.status === 'running' || s.status === 'paused') note = len ? fmtClock(Math.max(0, len - e)) + ' left.' : 'Runs until you stop it.';
    else if (state.multi) note = (len ? 'Runs every playlist on every box for ' + fmtLong(len) + ', then stops.' : 'Runs every playlist on every box until you stop it.');
    else note = len ? 'Runs both playlists for ' + fmtLong(len) + ', then stops.' : 'Runs both playlists until you stop it.';
    $('#npNote').text(note);
  }

  // ---------- now playing ----------
  /** Text and progress for one channel's block. While an override runs, the block shows the override instead. */
  function paintNow(ch) {
    var p = pl(ch), it = currentItem(ch), wf = it && wfById[it.wf], $n = $('.now-ch[data-ch="' + ch + '"]'), v = ovNow(ch);
    var status, title, meta, time, pct = 0;
    if (v && v.o.phase === 'active') {
      status = 'Override ' + fmtDelta(v.o.delta);
      title = wfById[v.o.wf].name;
      meta = p.items.length ? 'The playlist is on hold and resumes in ' + fmt(v.o.dur - v.elapsed) + '.' : 'No playlist is loaded on this channel.';
      time = fmt(v.elapsed) + ' of ' + fmt(v.o.dur);
      pct = 100 * v.elapsed / v.o.dur;
    } else if (!it) {
      status = Holds.label(viewBox(), ch) || 'Empty'; title = 'Nothing queued'; meta = 'Add a waveform to channel ' + ch + '.'; time = '0:00';
      if (v) meta += ' Override in ' + fmt(v.nextIn) + '.';
    } else {
      var pos = currentPos(ch), ni = nextIndex(ch);
      status = Holds.label(viewBox(), ch) || (p.status === 'playing' ? 'Playing at ' + effLevel(ch, it) : p.status === 'paused' ? 'Paused' : 'Stopped');
      title = wf.name;
      meta = 'Item ' + (p.cursor + 1) + ' of ' + p.items.length + (p.mode === 'shuffle' ? ', shuffled' : '') + '. ' +
        (ni === null ? 'Last item.' : ni === p.index ? 'Repeats this item.' : 'Next: ' + wfById[p.items[ni].wf].name + '.');
      if (v) meta += ' Override in ' + fmt(v.nextIn) + '.';
      time = fmt(pos) + ' of ' + fmt(it.dur);
      pct = 100 * pos / it.dur;
      $('#plist-' + ch + ' .pl-row.is-active .pl-prog').css('width', pct + '%');
    }
    $n.toggleClass('is-override', !!(v && v.o.phase === 'active'));
    $n.find('.now-status').text(status);
    $n.find('.now-title').text(title);
    $n.find('.now-meta').text(meta);
    $n.find('.now-time').text(time);
    $n.find('.bar i').css('width', pct + '%');
  }

  function updateProgress() {
    CHS.forEach(paintNow);
    paintOther();
    paintBoxes();
    paintOvActive();
    paintSession();
    Holds.paint();
  }

  // ---------- scope ----------
  var cv = null, ctx = null, scopeColors = null, drawQueued = false;
  var PAST = 2, FUTURE = 8;

  function refreshScopeColors() {
    var cs = getComputedStyle(document.documentElement);
    scopeColors = {
      bg: cs.getPropertyValue('--scope-bg').trim(), grid: cs.getPropertyValue('--scope-grid').trim(),
      A: cs.getPropertyValue('--scope-A').trim(), B: cs.getPropertyValue('--scope-B').trim(),
      ink: cs.getPropertyValue('--scope-ink').trim()
    };
  }

  /**
   * Which item of channel `ch`, and how far into it, is `offset` seconds from now, following the play order.
   * Past the end of the known order it assumes the next pass repeats. Null past the end of a "once" playlist.
   */
  function locate(ch, offset, pos) {
    var p = pl(ch), items = p.items, t = pos + offset, guard = 0, c, list;
    if (!items.length) return null;
    if (t >= 0) {
      list = p.order; c = p.cursor;
      for (;;) {
        var idx = list[c];
        if (idx == null) return null;
        if (t < items[idx].dur) return { i: idx, t: t };
        t -= items[idx].dur; c++;
        if (c >= list.length) {
          if (p.mode === 'once') return null;
          list = p.nextOrder.length ? p.nextOrder : p.order; c = 0;
        }
        if (++guard > 500) return null;
      }
    }
    if (p.status === 'stopped') return null;   // nothing has played yet, so there is no past to show
    c = p.cursor;
    for (;;) {
      c--;
      if (c < 0) { if (p.mode === 'once') return null; c = p.order.length - 1; }
      var j = p.order[c];
      t += items[j].dur;
      if (t >= 0) return { i: j, t: t };
      if (++guard > 500) return null;
    }
  }

  /**
   * What channel `ch` outputs `o` seconds from now: an override run if one covers that moment, otherwise the playlist.
   * The playlist is on hold during overrides, so each finished run pushes the playlist later by its length.
   * Heights are scaled by the level that will actually be output.
   */
  function valueAt(ch, o, pos, v) {
    var ov = v && v.o, held = 0;
    if (ov) {
      var every = ov.every || 0, start = ov.phase === 'active' ? -v.elapsed : v.nextIn;
      var runs = ov.times ? (ov.phase === 'active' ? ov.times - ov.runIndex + 1 : ov.times - ov.runIndex) : 40;
      for (var k = 0; k < Math.min(runs, 40); k++) {
        var s = start + k * every, e = s + ov.dur;
        if (k > 0 && !every) break;
        if (s > o) break;
        if (o < e) {
          // the level the playlist will be at when this run starts, plus or minus the override's change
          var lc = locate(ch, Math.max(s, 0) - held, pos), at = lc ? pl(ch).items[lc.i] : currentItem(ch);
          var lvl = clamp((at ? effLevel(ch, at) : base(ch)) + ov.delta, 0, capOf(ch));
          return { v: Wave.at(wfById[ov.wf], o - s) * ampScale(lvl), key: 'ov' + k, label: 'Override ' + fmtDelta(ov.delta), ov: true };
        }
        held += e - Math.max(s, 0);
      }
    }
    // Before the active run began the playlist was still playing, and its position is frozen at the moment the run
    // started. Time since then is (o - start), so that side of the lane has to keep scrolling with the override clock.
    if (ov && ov.phase === 'active' && o < -v.elapsed) held = -v.elapsed;
    var loc = locate(ch, o - held, pos);
    if (!loc) return { v: 0, key: null };
    var it = pl(ch).items[loc.i];
    return { v: Wave.at(wfById[it.wf], loc.t) * ampScale(Holds.at(ch, o, effLevel(ch, it))), key: 'pl' + loc.i, label: wfById[it.wf].name, ov: false };
  }

  function requestDraw() {
    if (drawQueued) return;
    drawQueued = true;
    requestAnimationFrame(function () { drawQueued = false; drawScope(); });
  }

  function drawScope() {
    if (!cv || !state) return;
    var dpr = window.devicePixelRatio || 1;
    var W = cv.clientWidth, H = cv.clientHeight;
    if (cv.width !== Math.round(W * dpr) || cv.height !== Math.round(H * dpr)) { cv.width = Math.round(W * dpr); cv.height = Math.round(H * dpr); }
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    if (!scopeColors) refreshScopeColors();
    var C = scopeColors;
    var pxPerSec = W / (PAST + FUTURE), playX = PAST * pxPerSec;

    ctx.fillStyle = C.bg; ctx.fillRect(0, 0, W, H);

    // one-second grid, anchored to the playhead
    ctx.strokeStyle = C.grid; ctx.lineWidth = 1; ctx.beginPath();
    for (var o = -PAST - 1; o < FUTURE + 1; o++) {
      var gx = Math.round(playX + o * pxPerSec) + 0.5;
      if (gx > 0 && gx < W) { ctx.moveTo(gx, 0); ctx.lineTo(gx, H); }
    }
    ctx.stroke();

    var lanePad = 14, laneGap = 16, laneH = (H - lanePad * 2 - laneGap) / 2;
    ctx.font = '600 11px ' + getComputedStyle(document.body).fontFamily; ctx.textBaseline = 'top';

    CHS.forEach(function (ch, li) {
      var top = lanePad + li * (laneH + laneGap), base0 = top + laneH, color = C[ch], amp = laneH - 4;
      var pos = currentPos(ch), v = ovNow(ch), empty = !pl(ch).items.length && !v;
      var pts = [], flags = [], bounds = [], lastKey = null, seen = false;
      for (var x = 0; x <= W; x += 2) {
        var r = valueAt(ch, (x - playX) / pxPerSec, pos, v);
        if (r.key !== lastKey) { if (seen && r.key) bounds.push({ x: x, name: r.label, ov: r.ov }); lastKey = r.key; }
        if (r.key) seen = true;
        pts.push(x, base0 - r.v * amp); flags.push(!!r.ov);
      }
      function path() {
        ctx.beginPath(); ctx.moveTo(0, base0);
        for (var k = 0; k < pts.length; k += 2) ctx.lineTo(pts[k], pts[k + 1]);
        ctx.lineTo(W, base0); ctx.closePath();
      }
      // filled area; the past half is dimmed
      ctx.save(); ctx.beginPath(); ctx.rect(0, 0, playX, H); ctx.clip(); ctx.globalAlpha = 0.32; ctx.fillStyle = color; path(); ctx.fill(); ctx.restore();
      ctx.save(); ctx.beginPath(); ctx.rect(playX, 0, W - playX, H); ctx.clip(); ctx.globalAlpha = 0.88; ctx.fillStyle = color; path(); ctx.fill(); ctx.restore();
      // override runs get a white outline so they read as different from the playlist
      ctx.strokeStyle = '#ffffff'; ctx.lineWidth = 1.5; ctx.beginPath();
      for (var j = 0; j < flags.length; j++) {
        if (!flags[j]) continue;
        if (j === 0 || !flags[j - 1]) ctx.moveTo(pts[j * 2], pts[j * 2 + 1]); else ctx.lineTo(pts[j * 2], pts[j * 2 + 1]);
      }
      ctx.stroke();
      // baseline: dashed when this channel has nothing queued
      ctx.strokeStyle = color; ctx.globalAlpha = empty ? 0.5 : 0.9; ctx.lineWidth = 1.5;
      ctx.setLineDash(empty ? [4, 5] : []); ctx.beginPath(); ctx.moveTo(0, base0 + 0.75); ctx.lineTo(W, base0 + 0.75); ctx.stroke();
      ctx.setLineDash([]); ctx.globalAlpha = 1;
      // where something new starts on this channel, with its name
      bounds.forEach(function (b) {
        ctx.strokeStyle = C.ink; ctx.globalAlpha = 0.5; ctx.setLineDash([3, 4]); ctx.beginPath(); ctx.moveTo(b.x + 0.5, top - 4); ctx.lineTo(b.x + 0.5, base0); ctx.stroke();
        ctx.setLineDash([]); ctx.globalAlpha = 0.95; ctx.fillStyle = b.ov ? '#ffffff' : C.ink; ctx.fillText(b.name, b.x + 6, top - 3); ctx.globalAlpha = 1;
      });
    });

    // playhead
    var playing = busy();
    ctx.strokeStyle = '#ffffff'; ctx.lineWidth = 2; ctx.globalAlpha = playing ? 1 : 0.6;
    ctx.beginPath(); ctx.moveTo(playX, 0); ctx.lineTo(playX, H); ctx.stroke(); ctx.globalAlpha = 1;

    if (playing) {
      if (reduceMotion) setTimeout(requestDraw, 500); else requestDraw();
    }
  }

  // ---------- settings ----------
  /** The max intensity being edited, with a plain warning if saving it would lower a channel that is above it. */
  function paintSetMax() {
    var hw = state.limits.hardware, cur = state.limits.ceiling;
    setMax = clamp(setMax, 1, hw);
    $('#setMax').attr('max', hw).val(setMax); setFill($('#setMax'));
    $('#setMaxNum').text(setMax);
    var drops = CHS.filter(function (ch) { return base(ch) > setMax; }).map(function (ch) { return 'Channel ' + ch + ' is at ' + base(ch) + ' and will drop to ' + setMax + '.'; });
    $('#setMaxWarn').text(drops.join(' '));
    $('#btnSetMax').prop('disabled', setMax === cur);
  }
  function renderBoxSettings() {
    $('#setBoxes').prop('hidden', false);
    $('#setBoxList').html(state.boxes.map(function (b) {
      var id = b.ids && b.ids.length ? b.ids[b.ids.length - 1] : null;
      return '<div class="bx-card" data-box="' + esc(b.key) + '"><div class="bx-row">' +
        '<input class="form-control form-control-sm" value="' + esc(b.name) + '" maxlength="24" aria-label="Name of ' + esc(b.name) + '">' +
        '<span class="tag' + (is2(b) ? ' t2' : '') + '">' + esc(b.label || b.type) + '</span></div>' +
        '<p class="fine">' + (id ? 'Box ID <code>' + esc(id) + '</code>' + (b.ids.length > 1 ? ' (earlier: ' + b.ids.slice(0, -1).map(esc).join(', ') + ')' : '') + '. ' : '') + (b.connected ? 'Connected.' : 'Not connected.') + '</p>' +
        '<div class="bx-row"><button type="button" class="btn btn-quiet btn-sm" data-act="forget"' + (b.connected ? ' disabled title="A connected box would only come back. Disconnect it in the DG-LAB app first."' : '') + '>Forget this box</button></div></div>';
    }).join(''));
  }
  function renderSettings() {
    var c = state.config, lib0 = c.library, n = lib0.playlists.length + lib0.sessions.length + lib0.overrides.length;
    $('#setStoreDir').text('Everything is saved in ' + c.dir + '. Settings and preferences are in config.json, which also keeps the list of saved files below so they load quickly.');
    $('#setStoreSummary').text('Saved files (' + n + ')');
    var section = function (title, dir, items) {
      if (!items.length) return '';
      return '<p class="set-kind">' + title + '</p><ul class="set-list">' + items.map(function (it) {
        return '<li><code>' + dir + '/' + esc(it.slug) + '.json</code><span>' + esc(it.name) + '</span></li>';
      }).join('') + '</ul>';
    };
    $('#setStoreList').html(section('Playlists', 'playlists', lib0.playlists) + section('Sessions', 'sessions', lib0.sessions) + section('Override presets', 'overrides', lib0.overrides) || '<p class="fine">Nothing saved yet.</p>');
    if ($('#settingsModal').hasClass('show')) paintSetMax();
  }

  // ---------- waveform library ----------
  function renderLibrary(filter) {
    var f = (filter || '').trim().toLowerCase();
    var list = WF.filter(function (w) { return !f || w.name.toLowerCase().indexOf(f) >= 0; });
    $('#libNone').prop('hidden', !!list.length);
    $('#libGrid').html(list.map(function (w) {
      var win = Math.min(8.2, Math.max(2, w.loop));   // show a couple of seconds, or the whole loop if longer
      return '<button type="button" class="wf-tile" role="option" data-id="' + w.id + '" aria-selected="' + (lib.id === w.id) + '">' +
        '<span class="spark"><svg viewBox="0 0 120 24" preserveAspectRatio="none" aria-hidden="true"><path d="' + Wave.area(w, win, 120, 24) + '"/></svg></span>' +
        '<strong>' + esc(w.name) + '</strong><small>Repeats every ' + w.loop.toFixed(1) + ' s</small></button>';
    }).join(''));
  }
  function renderLibFoot() {
    var w = lib.id && wfById[lib.id];
    var multi = state && state.multi;
    $('#libTitle').text('Waveform library' + (multi ? ' for ' + viewBox().name : ''));
    $('#libPick').toggleClass('is-empty', !w).text(w
      ? w.name + ' for ' + fmtLong(lib.dur) + ' on ' + (lib.ch === 'AB' ? 'both channels' : 'channel ' + lib.ch) + (multi ? ' of ' + viewBox().name : '') + ', ' + (lib.level ? fmtLevel(lib.level).toLowerCase() + ' from the base level' : 'at the base level')
      : 'Select a waveform to add it.');
    $('#btnLibAdd').prop('disabled', !w);
    $('#libLevel span').text(fmtLevel(lib.level));
    $('#durChips button').each(function () { $(this).toggleClass('on', +$(this).data('dur') === lib.dur); });
    $('#libSeg button').each(function () { $(this).toggleClass('on', $(this).data('ch') === lib.ch); });
  }

  // ---------- events ----------
  function bind() {
    $('#btnTheme').on('click', function () { setPrefs({ theme: effectiveTheme() === 'dark' ? 'light' : 'dark' }); });
    if (darkQuery && darkQuery.addEventListener) darkQuery.addEventListener('change', function () { if (themePref === 'system') applyTheme(); });
    $('#btnStopAll').on('click', function () { sendThen('stopAll', {}, state && state.multi ? 'Stopped. Every box is at 0 and overrides are cancelled.' : 'Stopped. Both base levels are at 0 and overrides are cancelled.'); });
    $('#btnShowPair').on('click', function () {
      var open = $('body').toggleClass('pair-open').hasClass('pair-open');
      $(this).text(open ? 'Hide pairing code' : 'Show pairing code');
    });
    $('#btnCopy').on('click', function () {
      var url = $('#pairUrl').val();
      var done = function () { toast('Pairing address copied'); };
      if (navigator.clipboard && window.isSecureContext) navigator.clipboard.writeText(url).then(done, function () { $('#pairUrl').trigger('select'); });
      else { $('#pairUrl').trigger('select'); try { document.execCommand('copy'); done(); } catch (e) {} }
    });

    // session
    $('#btnPlay').on('click', function () { send(sessionRunning() ? 'sessionPause' : 'sessionStart'); });
    $('#btnHalt').on('click', function () { send('sessionStop'); });
    // Clear: every playlist on every box emptied and the session unloaded. Base levels and the length are left alone.
    $('#btnSessClear').on('click', function () {
      var s = state.session, have = state.boxes.some(function (b) { return CHS.some(function (ch) { return b.playlists[ch].items.length; }); });
      var go = function () { sendThen('clearSession', {}, 'Session cleared: every playlist is empty and nothing is loaded. Levels are as they were.'); };
      if (have && !(s.name && !s.dirty)) {
        var lost = s.name ? 'Your edits to ' + s.name + ' have not been saved.' : 'The current playlists are not saved as a session.';
        askConfirm('Clear the session?', lost + (s.status === 'running' || s.status === 'paused' ? ' The session will stop.' : '') + ' Base levels stay as they are.', 'Clear', go);
      } else go();
    });
    $('#sessLen').on('click', 'button', function () { send('sessionLength', { length: stepSess(state.session.length, +$(this).data('dir')) }); });

    // base level
    /** A held channel's slider goes down but not up. */
    var keepDown = function ($r, box, ch) {
      if (box && Holds.heldBy(box, ch) && +$r.val() > box.channels[ch].base) $r.val(box.channels[ch].base);
    };
    var lastSent = 0;
    $('#output .level').on('input', function () {
      var $r = $(this), ch = $r.closest('.chan').data('ch');
      keepDown($r, viewBox(), ch);
      setFill($r);
      var now = Date.now();
      if (now - lastSent > 120) { lastSent = now; send('intensity', { ch: ch, target: +$r.val() }); }
    }).on('change', function () {
      var $r = $(this); send('intensity', { ch: $r.closest('.chan').data('ch'), target: +$r.val() });
    });
    $('#output').on('click', '[data-bump]', function () {
      send('bump', { ch: $(this).closest('.chan').data('ch'), delta: +$(this).data('bump') });
    });

    // several boxes
    $(document).on('click', '[data-view]', function () { setView($(this).data('view')); });
    $('#boxes').on('click', '[data-act="stopbox"]', function () {
      var key = $(this).closest('[data-box]').data('box');
      sendThen('stopBox', { box: key }, boxByKey(key).name + ' stopped. Its channels are at 0.');
    });
    var lastBoxSent = 0;
    $('#boxes').on('input', '.level', function () {
      var $r = $(this), $l = $r.closest('.lane');
      keepDown($r, boxByKey($l.data('box')), $l.data('ch'));
      var v = +$r.val();
      setFill($r);
      $l.find('[data-level]').text(v);
      var now = Date.now();
      if (now - lastBoxSent > 120) { lastBoxSent = now; send('intensity', { box: $l.data('box'), ch: $l.data('ch'), target: v }); }
    }).on('change', '.level', function () {
      var $r = $(this), $l = $r.closest('.lane');
      send('intensity', { box: $l.data('box'), ch: $l.data('ch'), target: +$r.val() });
    });
    $('#ovBoxSeg').on('click', 'button', function () { ovf.box = $(this).data('ovbox') === 'all' ? 'all' : 'view'; ovChanged(); syncControls(); });
    $('#setBoxList').on('click', '[data-act="forget"]', function () {
      var key = $(this).closest('[data-box]').data('box'), b = boxByKey(key);
      if (!b || b.connected) return;
      bootstrap.Modal.getOrCreateInstance(document.getElementById('settingsModal')).hide();
      setTimeout(function () {
        askConfirm('Forget ' + b.name + '?', 'Its name, ID and playlists are removed, and a saved session that uses it can no longer be loaded. If it connects again it will be a new box. This cannot be undone.', 'Forget', function () { sendThen('forgetBox', { box: key }, b.name + ' forgotten.'); });
      }, 250);
    });
    $('#setBoxList').on('change', 'input', function () {
      var key = $(this).closest('[data-box]').data('box'), name = $.trim(this.value);
      if (!name) { this.value = boxByKey(key).name; return; }
      send('renameBox', { box: key, name: name });
    });

    // override form
    $('#ovSeg').on('click', 'button', function () { ovf.ch = $(this).data('ch'); ovChanged(); syncControls(); });
    $('#ovStrength').on('input', function () { ovf.delta = +this.value; ovChanged(); });
    $('#override').on('click', '[data-ovbump]', function () { ovf.delta = clamp(ovf.delta + (+$(this).data('ovbump')), -ceiling(), ceiling()); ovChanged(); });
    $('#ovDur').on('click', 'button', function () { ovf.dur = stepDur(ovf.dur, +$(this).data('dir')); ovChanged(); });
    $('#ovWave').on('change', function () { ovf.wf = this.value; ovChanged(); });
    $('#ovRepeat').on('change', function () { ovf.repeat = this.checked; ovChanged(); });
    $('#ovEvery').on('click', 'button', function () { ovf.every = stepEvery(ovf.every, +$(this).data('dir'), ovf.dur + 1); ovChanged(); });
    $('#ovTimes').on('click', 'button', function () { ovf.times = clamp(ovf.times + (+$(this).data('dir')), 0, 99); ovChanged(); });
    $('#btnOvSend').on('click', function () {
      sendThen('override', ovParams(), 'Override sent to ' + who(ovf.ch));
    });
    $('#ovActive').on('click', '[data-cancel]', function () {
      var ch = $(this).closest('li').data('ch');
      sendThen('cancelOverride', { ch: ch }, 'Override cancelled on channel ' + ch);
    });

    // per-channel playlist panels
    var $lists = $('#playlists');
    var chOf = function (el) { return $(el).closest('.plist').data('ch'); };

    $lists.on('click', '.pl-transport [data-t]', function () {
      var ch = chOf(this), t = $(this).data('t');
      if (t === 'play') send(pl(ch).status === 'playing' ? 'pause' : 'play', { ch: ch });
      else send(t, { ch: ch });
    });
    $lists.on('click', '.mode-seg button', function () { send('mode', { ch: chOf(this), mode: $(this).data('mode') }); });
    $lists.on('click', '.btn-clear', function () { var ch = chOf(this); sendThen('clear', { ch: ch }, 'Channel ' + ch + ' playlist cleared'); });
    $lists.on('click', '.btn-add', function () { lib.ch = chOf(this); renderLibFoot(); });

    $lists.on('click', '.pl-list [data-act]', function (e) {
      var $b = $(this), $row = $b.closest('.pl-row'), ch = chOf(this), id = $row.data('id'), idx = +$row.data('index');
      var p = pl(ch), it = p.items[idx];
      switch ($b.data('act')) {
        case 'play':
          if (p.status !== 'stopped' && idx === p.index) send(p.status === 'playing' ? 'pause' : 'play', { ch: ch });
          else send('jump', { ch: ch, index: idx });
          break;
        case 'del': send('remove', { ch: ch, id: id }); break;
        case 'up': send('move', { ch: ch, id: id, to: idx - 1 }); break;
        case 'down': send('move', { ch: ch, id: id, to: idx + 1 }); break;
        case 'dur': send('update', { ch: ch, id: id, dur: it.dur + itemStepFor(it.dur, +$b.data('dir')) }); break;
        case 'lvl': send('update', { ch: ch, id: id, level: clamp((it.level || 0) + (+$b.data('dir')) * (e.shiftKey ? 5 : 1), -ceiling(), ceiling()) }); break;
      }
    });

    // drag to reorder within a playlist (pointer devices; touch uses the up/down buttons)
    var drag = null;   // { ch, id }
    $lists.on('mousedown', '.pl-grip', function () { $(this).closest('.pl-row').attr('draggable', 'true'); })
      .on('mouseup mouseleave', '.pl-grip', function () { if (!drag) $(this).closest('.pl-row').removeAttr('draggable'); })
      .on('dragstart', '.pl-row', function (e) {
        drag = { ch: chOf(this), id: $(this).data('id') }; $(this).addClass('dragging');
        e.originalEvent.dataTransfer.effectAllowed = 'move';
        e.originalEvent.dataTransfer.setData('text/plain', drag.id);
      })
      .on('dragover', '.pl-row', function (e) {
        if (!drag || chOf(this) !== drag.ch) return;
        e.preventDefault();
        var r = this.getBoundingClientRect(), before = e.originalEvent.clientY < r.top + r.height / 2;
        $('.pl-row').removeClass('drop-before drop-after');
        $(this).addClass(before ? 'drop-before' : 'drop-after');
      })
      .on('drop', '.pl-row', function (e) {
        if (!drag || chOf(this) !== drag.ch) return;
        e.preventDefault();
        var items = pl(drag.ch).items, from = items.findIndex(function (i) { return i.id === drag.id; });
        var to = +$(this).data('index'), r = this.getBoundingClientRect();
        if (e.originalEvent.clientY >= r.top + r.height / 2) to++;
        if (from < to) to--;
        if (to !== from) send('move', { ch: drag.ch, id: drag.id, to: to });
      })
      .on('dragend', '.pl-row', function () {
        drag = null; $('.pl-row').removeClass('dragging drop-before drop-after').removeAttr('draggable');
      });

    // saved playlists, sessions and presets
    var $doc = $(document);
    $doc.on('click', '.saved-menu .sm-load', function () {
      var $m = $(this).closest('.saved-menu'), kind = $m.data('kind'), name = $(this).data('name');
      closeMenu(this);
      if (kind === 'playlists') loadPlaylist($m.data('ch'), name);
      else if (kind === 'sessions') loadSession(name);
      else useOverridePreset(findSaved('overrides', name));
    });
    $doc.on('click', '.saved-menu .sm-del', function () {
      var $b = $(this), kind = $b.closest('.saved-menu').data('kind'), name = $b.data('name');
      if (!$b.hasClass('confirm')) {
        // first press asks, second press deletes; it relaxes back after a few seconds
        $b.addClass('confirm').text('Delete?');
        setTimeout(function () { if ($b.closest('body').length) $b.removeClass('confirm').html('<svg class="icon" aria-hidden="true"><use href="#i-x"/></svg>'); }, 3500);
        return;
      }
      sendThen('deleteSaved', { kind: kind, name: name }, 'Deleted ' + name);
    });
    $doc.on('click', '.saved-menu .sm-saveas', function () {
      var $m = $(this).closest('.saved-menu');
      closeMenu(this); openSave($m.data('kind'), $m.data('ch'));
    });
    $doc.on('click', '.saved-menu .sm-update', function () {
      var $m = $(this).closest('.saved-menu'), kind = $m.data('kind'), owner = ownerOf(kind, $m.data('ch'));
      closeMenu(this);
      var ok = kind === 'playlists' ? send('save', { ch: $m.data('ch'), name: owner.name }) : send('saveSession', { name: owner.name });
      if (ok) toast('Saved changes to ' + owner.name);
    });

    $('#saveName').on('input', updateSaveHint);
    $('#saveModal')[0].addEventListener('shown.bs.modal', function () { $('#saveName').trigger('focus').trigger('select'); });
    $('#saveForm').on('submit', function (e) {
      e.preventDefault();
      var name = $('#saveName').val().trim();
      if (!name || !saveCtx) return;
      var saved;
      if (saveCtx.kind === 'playlists') saved = send('save', { ch: saveCtx.ch, name: name });
      else if (saveCtx.kind === 'sessions') saved = send('saveSession', { name: name });
      else { var prm = ovParams(); prm.name = name; saved = send('saveOverride', prm); }
      if (!saved) return; // keep the dialog open: nothing was saved
      bootstrap.Modal.getOrCreateInstance(document.getElementById('saveModal')).hide();
      toast('Saved ' + name);
    });
    $('#btnConfirmGo').on('click', function () {
      bootstrap.Modal.getOrCreateInstance(document.getElementById('confirmModal')).hide();
      if (confirmGo) { var go = confirmGo; confirmGo = null; go(); }
    });

    // settings
    document.getElementById('settingsModal').addEventListener('show.bs.modal', function () { setMax = state.limits.ceiling; paintSetMax(); });
    $('#setMax').on('input', function () { setMax = +this.value; paintSetMax(); });
    $('#settingsModal').on('click', '[data-maxbump]', function () { setMax = clamp(setMax + (+$(this).data('maxbump')), 1, state.limits.hardware); paintSetMax(); });
    $('#btnMap').on('change', 'select', function () {
      var $li = $(this).closest('li');
      if ($li.find('.bm-do').val() === 'override' && !state.saved.overrides.length) { toast('Save an override preset first.'); renderButtons(); return; }
      send('setButton', { n: +$li.data('n'), action: buttonAction($li) });
    });
    $('#mockbar').on('click', '[data-mock-press]', function () { if (Backend.press) Backend.press(+$(this).data('mock-press')); });
    $('#btnSetMax').on('click', function () { sendThen('setCeiling', { value: setMax }, 'Max intensity saved: ' + setMax); });
    $('#setTheme').on('click', 'button', function () { setPrefs({ theme: $(this).data('theme') }); });
    $('#pairVia').on('click', 'button', function () {
      var on = $(this).data('via') === 'tailscale';
      if (!send('setRemote', { on: on })) renderPairVia();
    });
    $('#setRemote').on('change', function () {
      // the switch shows what the server says, so one that was not sent goes back
      if (!send('setRemote', { on: this.checked })) renderRemote();
    });

    // waveform library
    document.getElementById('library').addEventListener('shown.bs.offcanvas', function () { $('#libSearch').trigger('focus'); });
    $('#libSearch').on('input', function () { renderLibrary(this.value); });
    $('#libGrid').on('click', '.wf-tile', function () {
      lib.id = $(this).data('id');
      $('#libGrid .wf-tile').attr('aria-selected', 'false'); $(this).attr('aria-selected', 'true');
      renderLibFoot();
    });
    $('#durChips').on('click', 'button', function () { lib.dur = +$(this).data('dur'); renderLibFoot(); savePrefs(); });
    $('#libSeg').on('click', 'button', function () { lib.ch = $(this).data('ch'); renderLibFoot(); });
    $('#libLevel').on('click', 'button', function (e) { lib.level = clamp(lib.level + (+$(this).data('dir')) * (e.shiftKey ? 5 : 1), -ceiling(), ceiling()); renderLibFoot(); });
    $('#btnLibAdd').on('click', function () {
      sendThen('add', { wf: lib.id, dur: lib.dur, level: lib.level, ch: lib.ch },
        'Added ' + wfById[lib.id].name + (lib.ch === 'AB' ? ' to both playlists' : ' to the channel ' + lib.ch + ' playlist'));
    });

    // keyboard: Esc stops everything, Space starts or pauses the session (unless a dialog or menu is open)
    $(document).on('keydown', function (e) {
      var tag = (e.target.tagName || '').toLowerCase();
      var covered = $('.offcanvas.show').length || $('.modal.show').length || $('.dropdown-menu.show').length;
      if (e.key === 'Escape' && !covered) { $('#btnStopAll').trigger('click'); }
      else if (e.key === ' ' && !covered && !/^(input|button|select|textarea|a)$/.test(tag) && state && state.link === 'ready') {
        e.preventDefault(); $('#btnPlay').trigger('click');
      }
    });
    $(window).on('resize', requestDraw);
    document.addEventListener('visibilitychange', function () { if (!document.hidden) requestDraw(); });

    // design-preview bar
    $('#mockbar').on('click', '[data-mock-link]', function () { send('setLink', { link: $(this).data('mock-link') }); });
    $('#mockbar').on('click', '[data-mock-speed]', function () { send('setSpeed', { n: +$(this).data('mock-speed') }); });
  }

  // ---------- state intake ----------
  function onMessage(msg) {
    var now = performance.now();
    if (msg.t === 'offline') { $('#offline').prop('hidden', false); return; }
    if (msg.t === 'online') { $('#offline').prop('hidden', true); return; }
    if (msg.t === 'tick') {
      if (!state) return;
      if (msg.boxes) {
        msg.boxes.forEach(function (tb) {
          var b = boxByKey(tb.key);
          if (!b) return;
          CHS.forEach(function (ch) {
            var t = tb.playlists[ch], p = b.playlists[ch];
            p.index = t.index; p.cursor = t.cursor; p.order = t.order; p.nextOrder = t.nextOrder; p.pos = t.pos; p.status = t.status;
            b.overrides[ch] = tb.overrides[ch];
            if (tb.holds) b.channels[ch].hold = Holds.stamp(tb.holds[ch]);
            if (b.key === viewKey) { anchor[ch] = { pos: t.pos, at: now }; anchor.ov[ch] = now; }
          });
        });
      } else {
        CHS.forEach(function (ch) {
          var t = msg.playlists[ch], p = pl(ch);
          p.index = t.index; p.cursor = t.cursor; p.order = t.order; p.nextOrder = t.nextOrder; p.pos = t.pos; p.status = t.status;
          anchor[ch] = { pos: t.pos, at: now };
          state.overrides[ch] = msg.overrides[ch]; anchor.ov[ch] = now;
          if (msg.holds) state.channels[ch].hold = Holds.stamp(msg.holds[ch]);
        });
      }
      state.session.status = msg.session.status; state.session.elapsed = msg.session.elapsed;
      anchor.sess = { elapsed: msg.session.elapsed, at: now };
      anchor.rate = msg.clockRate || 1;
      updateProgress();
      return;
    }
    if (msg.t !== 'state') return;       // other parts of the page (the Pawprints) have messages of their own
    state = msg.state;
    adopt(state);
    state.boxes.forEach(function (b) { CHS.forEach(function (ch) { Holds.stamp(b.channels[ch].hold); }); });
    renderState(now);
  }

  /** Draws the page from `state`. Runs for every state message, and when another box is chosen. */
  function renderState(now) {
    refreshViewMax();
    CHS.forEach(function (ch) { anchor[ch] = { pos: pl(ch).pos, at: now }; anchor.ov[ch] = now; });
    anchor.sess = { elapsed: state.session.elapsed, at: now };
    anchor.rate = state.clockRate || 1;

    update('link', [state.serverLink, state.link, state.device, state.app, viewKey, state.boxes.map(function (b) { return [b.key, b.name, b.connected, b.device && b.device.battery]; })], renderLink);
    update('boxes', state.boxes.map(function (b) { return [b.key, b.name, b.type, b.connected, b.app, CHS.map(function (ch) { return b.channels[ch].cap; })]; }).concat([viewKey]), renderBoxes);
    update('boxbar', [state.boxes.map(function (b) { return [b.key, b.name, b.type, b.connected]; }), viewKey], renderBoxBar);
    update('boxset', state.boxes.map(function (b) { return [b.key, b.name, b.type, b.connected, b.ids]; }), renderBoxSettings);
    update('pair', state.pairing, renderPairing);
    update('remote', state.remote, function () { renderRemote(); renderPairVia(); });
    update('out', [state.channels, state.limits, state.link, CHS.map(function (ch) { var o = state.overrides[ch], p = pl(ch); return [o && o.phase === 'active' ? o.delta : null, p.status, p.held, p.index]; })], renderOutput);
    CHS.forEach(function (ch) {
      var p = pl(ch);
      update('list-' + ch, [p.items, p.index, p.status, p.mode, p.name, p.dirty, p.held, base(ch), state.limits.ceiling, capOf(ch), vmax, viewKey, state.multi, viewBox().type], function () { renderList(ch); });
    });
    update('menus', [state.saved, state.session.name, state.session.dirty, state.boxes.map(function (bx) { return CHS.map(function (ch) { var p = bx.playlists[ch]; return [p.name, p.dirty, p.items.length]; }); }), state.boxes.map(function (bx) { return bx.key + bx.name + bx.connected; })], renderMenus);
    update('session', [state.session.name, state.session.dirty, state.session.length, state.session.status, state.multi, viewKey, state.boxes.map(function (bx) { return CHS.map(function (ch) { return bx.playlists[ch].items.length; }); }), state.boxes.map(function (bx) { return bx.name; })], renderSession);
    if (!prefsApplied) {      // first state: seed the forms from the preferences saved in config.json
      prefsApplied = true;
      var pf = state.prefs;
      if (pf.ovForm && wfById[pf.ovForm.wf]) ovf = $.extend({}, ovf, pf.ovForm, { box: 'view' });
      if (pf.libDur) lib.dur = pf.libDur;
    }
    renderLibFoot();
    update('theme', state.prefs.theme, function () { themePref = state.prefs.theme; applyTheme(); });
    update('settings', [state.limits, state.config], renderSettings);
    update('buttons', [state.buttons, state.saved.overrides.map(function (o) { return o.name; })], renderButtons);
    announcePress();
    announceNotice();
    if ($('#settingsModal').hasClass('show')) paintSetMax();   // the drop warning follows the base levels while the dialog is open
    update('ovceil', [state.limits.ceiling, prefsApplied, state.multi, viewKey, ovf.box], renderOvForm);
    updateProgress();
    requestDraw();
    syncControls();
    $('#mockbar [data-mock-link]').each(function () { $(this).toggleClass('active', $(this).data('mock-link') === state.serverLink); });
    $('#mockbar [data-mock-speed]').each(function () { $(this).toggleClass('active', +$(this).data('mock-speed') === (state.clockRate || 1)); });
  }

  // ---------- boot ----------
  $(function () {
    cv = document.getElementById('scope'); ctx = cv.getContext('2d');
    var t = document.documentElement.getAttribute('data-bs-theme');
    $('#btnTheme').attr('aria-label', t === 'dark' ? 'Switch to light theme' : 'Switch to dark theme').find('use').attr('href', t === 'dark' ? '#i-sun' : '#i-moon');

    $('#playlists').html(CHS.map(panelHtml).join(''));
    $('#durChips').html(DUR_PRESETS.map(function (d) { return '<button type="button" data-dur="' + d + '">' + fmt(d) + '</button>'; }).join(''));
    if (!/[?&]mock\b/.test(location.search)) { $('#mockbar').remove(); $('body').css('padding-bottom', 0); }

    $.getJSON('data/waveforms.json').done(function (list) {
      WF = Wave.load(list);
      WF.forEach(function (w) { wfById[w.id] = w; });
      $('#ovWave').html(WF.map(function (w) { return '<option value="' + w.id + '">' + esc(w.name + (w.id === 'SHADE' ? ' (steady)' : '')) + '</option>'; }).join(''));
      if (!wfById[ovf.wf]) ovf.wf = 'SHADE';
      renderLibrary(); renderLibFoot(); bind();
      Holds.init({
        state: function () { return state; }, send: send, rate: function () { return anchor.rate; }, viewed: viewBox,
        pos: currentPos
      });
      Backend.subscribe(onMessage);
      setInterval(function () { if (state && busy()) updateProgress(); }, 200);
    }).fail(function () {
      $('#npNote').text('Could not load data/waveforms.json. Serve this folder over HTTP instead of opening the file directly.');
    });
  });
})(jQuery, window.Wave, window.Backend);
