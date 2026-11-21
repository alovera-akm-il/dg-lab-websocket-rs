/* Pawprints: the wireless buttons. A chip in the top bar, a card in the left column, and a sheet with the live readings and with
 * pairing. It only appears when the server says it has Pawprint support (it sends a `pawprints` message), so a build without it
 * looks exactly as before.
 *
 * Messages from the server: {t:'pawprints', backend, pawprints:[{id,name,model,auto,status,battery,rssi,reports,missed,seenAgo,error}],
 *   scan:{running,found:[{addr,rssi}]}, note}   and   {t:'paw', id, s:[button, movement, x, y, z, voltage]}  (ten a second).
 * Commands to the server: pawScan, pawPair {addr}, pawConnect {id}, pawDisconnect {id}, pawForget {id}, pawRename {id,name},
 *   pawAuto {id,on}, pawIdentify {id}.
 * Rules come next (docs/RESEARCH.md, section 6.16); nothing here can change a level on a box.
 */
(function ($) {
  'use strict';

  var bus = window.PawMock || window.Backend;
  if (!bus) return;

  var HIST = 300;                 // 30 s of readings
  var list = null;                // the latest `pawprints` message
  var hist = {};                  // by id: {b, a, x, y, z, v}
  var sel = null;                 // the Pawprint the live charts show
  var tab = 'live';
  var memo = {};
  var forgetArmed = null, renaming = null, drawQueued = false;

  var STATUS = { connected: 'connected', connecting: 'connecting...', lost: 'link lost', seen: 'switched on, not connecting', waiting: 'waiting for it: switch it on' };
  var SIGS = [
    { k: 'b', cls: 's-btn', title: 'Button', min: 0, max: 1, color: '--scope-B', fmt: function (v) { return v ? 'pressed' : 'up'; } },
    { k: 'a', cls: 's-acc', title: 'Movement', min: 0, max: 127, color: '--scope-A', note: 'one number, no direction; tops out at 127', fmt: function (v) { return v; } },
    { k: 'x', cls: 's-x', title: 'Tilt X', min: -128, max: 127, color: '--scope-A', fmt: function (v) { return v; } },
    { k: 'y', cls: 's-y', title: 'Tilt Y', min: -128, max: 127, color: '--scope-B', fmt: function (v) { return v; } },
    { k: 'z', cls: 's-z', title: 'Tilt Z', min: -128, max: 127, color: '--scope-A', fmt: function (v) { return v; } },
    { k: 'v', cls: 's-v', title: 'Voltage input', min: 0, max: 255, color: '--scope-ink', note: 'nothing plugged in reads about 80', fmt: function (v) { return v; } }
  ];

  function esc(s) { return $('<div>').text(s).html(); }
  function send(cmd, arg) { return bus.send(cmd, arg || {}); }
  function memoized(key, val, fn) { var s = JSON.stringify(val); if (memo[key] === s) return; memo[key] = s; fn(); }
  function up(d) { return d.status === 'connected'; }
  function byId(id) { return list && list.pawprints.filter(function (d) { return d.id === id; })[0]; }
  function sheetOpen() { return $('#pawSheet').hasClass('show'); }

  function bars(rssi) {
    if (rssi == null) return '';
    var n = rssi > -70 ? 4 : rssi > -78 ? 3 : rssi > -86 ? 2 : 1;
    var h = '<span class="paw-bars' + (n < 3 ? ' weak' : '') + '" role="img" aria-label="signal ' + n + ' of 4">';
    for (var i = 1; i <= 4; i++) h += '<i class="' + (i <= n ? 'on' : '') + '" style="height:' + (4 + i * 3) + 'px"></i>';
    return h + '</span>';
  }
  function dotColor(d) {
    return up(d) ? 'var(--ok)' : d.status === 'connecting' || d.status === 'seen' ? 'var(--caution)' : d.status === 'lost' ? 'var(--stop)' : 'var(--line-strong)';
  }
  function ago(s) {
    if (s == null) return 'not seen yet';
    if (s < 5) return 'just now';
    if (s < 90) return s + ' s ago';
    if (s < 5400) return Math.round(s / 60) + ' min ago';
    return Math.round(s / 3600) + ' h ago';
  }

  // ---------- the chip and the left column ----------
  function renderChip() {
    var $c = $('#btnPaw'), n = list.pawprints.filter(up).length, lost = list.pawprints.filter(function (d) { return d.status === 'lost'; });
    var one = list.pawprints.filter(up)[0], trying = list.pawprints.some(function (d) { return d.status === 'connecting'; });
    var txt = lost.length ? lost[0].name + ' lost' : n === 1 ? one.name + (one.battery != null ? ', ' + one.battery + '%' : '') : n > 1 ? n + ' Pawprints' : trying ? 'Connecting...' : list.pawprints.length ? 'Waiting for ' + list.pawprints[0].name : 'Pair a Pawprint';
    if (n && !list.armed && list.rules.some(function (r) { return r.on; })) txt += ', rules off';
    $c.prop('hidden', false).attr('data-state', lost.length ? 'lost' : n ? 'up' : trying ? 'trying' : 'none').find('.txt').text(txt);
  }

  function rowHtml(d) {
    return '<button type="button" class="paw-row' + (d.id === sel ? ' is-sel' : '') + '" data-paw-sel="' + esc(d.id) + '"><span class="dot" style="background:' + dotColor(d) + '"></span><span class="grow"><b>' + esc(d.name) + '</b><span class="fine">' +
      (STATUS[d.status] || d.status) + (up(d) && d.battery != null ? ', battery ' + d.battery + '%' : '') + '</span></span>' + (up(d) ? bars(d.rssi) : '') + '</button>';
  }

  function renderRail() {
    var n = list.pawprints.filter(up).length;
    $('#pawRail').prop('hidden', false).html(
      '<div class="paw-head"><h2 id="pawRailTitle">Pawprints</h2><span class="grow"></span><span class="fine">' + (list.pawprints.length ? n + ' of ' + list.pawprints.length + ' connected' : 'none paired') + '</span></div>' +
      '<div class="paw-list">' + (list.pawprints.map(rowHtml).join('') || '<p class="fine" style="margin:6px 0 0">A Pawprint is a wireless button that senses presses, movement and tilt. Pair one to see its readings here.</p>') + '</div>' +
      (window.PawRules && list.pawprints.length ? window.PawRules.railHtml(list) : '') +
      '<div class="d-flex gap-2 mt-3 flex-wrap">' + (list.pawprints.length ? '<button type="button" class="btn btn-quiet btn-sm" data-paw-open="live">Live readings</button><button type="button" class="btn btn-quiet btn-sm" data-paw-open="rules">Rules</button>' : '') + '<button type="button" class="btn btn-quiet btn-sm" data-paw-open="manage">' + (list.pawprints.length ? 'Add or manage' : 'Pair a Pawprint') + '</button></div>');
  }

  // ---------- the sheet ----------
  var PANES = { live: '#pawLive', rules: '#pawRules', manage: '#pawManage', safety: '#pawSafety' };
  function renderTabs() {
    var n = list ? list.rules.filter(function (r) { return r.on; }).length : 0;
    $('#pawTabs').html([['live', 'Live readings'], ['rules', 'Rules' + (list && list.rules.length ? ' <span class="fine">' + n + '</span>' : '')], ['manage', 'Pawprints'], ['safety', 'Safety']].map(function (t) { return '<button type="button" role="tab" data-paw-tab="' + t[0] + '" class="' + (tab === t[0] ? 'on' : '') + '" aria-selected="' + (tab === t[0]) + '">' + t[1] + '</button>'; }).join(''));
    Object.keys(PANES).forEach(function (k) { $(PANES[k]).prop('hidden', tab !== k); });
  }

  function buildLive() {
    $('#pawLive').html(
      '<div class="paw-tools"><div class="grow"><b>Live from <select class="form-select d-inline-block" style="width:auto;font-weight:600" id="pawSel" aria-label="Which Pawprint"></select></b>' +
      '<div class="fine">Ten readings a second, the last 30 seconds. Movement is one number for the whole Pawprint; each tilt angle is separate.</div></div>' +
      '<button type="button" class="btn btn-quiet btn-sm" id="pawIdentify" title="Flash its lights white for two seconds">Identify</button></div>' +
      SIGS.map(function (g) { return '<div class="paw-sig ' + g.cls + '"><div class="paw-sig-top"><b>' + g.title + '</b>' + (g.note ? '<span class="note">' + g.note + '</span>' : '') + '<span class="val" id="pawVal-' + g.k + '"></span></div><canvas id="pawCv-' + g.k + '" role="img" aria-label="' + g.title + ' over the last 30 seconds"></canvas></div>'; }).join(''));
  }
  function renderLiveHeader() {
    var $s = $('#pawSel'), opts = list.pawprints.map(function (d) { return '<option value="' + esc(d.id) + '"' + (d.id === sel ? ' selected' : '') + '>' + esc(d.name) + (up(d) ? '' : ' (not connected)') + '</option>'; }).join('');
    if ($s.data('opts') !== opts) { $s.data('opts', opts).html(opts); }
    $('#pawIdentify').prop('disabled', !(byId(sel) && up(byId(sel))));
  }

  function manageHtml() {
    var saved = list.pawprints.map(function (d) {
      var name = renaming === d.id
        ? '<div class="d-flex gap-2"><input type="text" class="form-control" style="max-width:220px" id="pawName" maxlength="40" value="' + esc(d.name) + '" aria-label="Name"><button type="button" class="btn btn-ink btn-sm" data-paw-act="saveName" data-id="' + esc(d.id) + '">Save</button></div>'
        : '<b>' + esc(d.name) + '</b> <span class="tag">' + esc(d.model) + '</span>';
      var main = up(d) ? '<button type="button" class="btn btn-quiet btn-sm" data-paw-act="disconnect" data-id="' + esc(d.id) + '">Disconnect</button><button type="button" class="btn btn-quiet btn-sm" data-paw-act="identify" data-id="' + esc(d.id) + '">Identify</button>'
        : d.status === 'connecting' ? '' : '<button type="button" class="btn btn-ink btn-sm" data-paw-act="connect" data-id="' + esc(d.id) + '">Connect now</button>';
      return '<div class="paw-item"><span class="dot" style="background:' + dotColor(d) + '"></span><div class="grow">' + name + '<div class="fine">' + (STATUS[d.status] || d.status) +
        (up(d) ? (d.rssi != null ? ', ' + d.rssi + ' dBm' : '') + (d.battery != null ? ', battery ' + d.battery + '%' : '') + (d.missed ? ', ' + d.missed + ' of ' + (d.reports + d.missed) + ' readings missed' : '') : ', last seen ' + ago(d.seenAgo)) +
        '. Address ' + esc(d.id) + (d.error && !up(d) ? '. ' + esc(d.error) : '') + (d.status === 'lost' ? '. It stopped answering. It reconnects by itself once it advertises again; if its lights are off, press its button.' : '') + '</div></div>' +
        '<div class="form-check form-switch ps-0 m-0 d-flex align-items-center gap-2"><input class="form-check-input ms-0" type="checkbox" role="switch" id="pawAuto-' + esc(d.id) + '" data-paw-auto="' + esc(d.id) + '"' + (d.auto ? ' checked' : '') + '><label for="pawAuto-' + esc(d.id) + '" class="fine" style="margin:0;white-space:nowrap">Connect by itself</label></div>' +
        main + '<button type="button" class="btn btn-quiet btn-sm" data-paw-act="rename" data-id="' + esc(d.id) + '">Rename</button>' +
        '<button type="button" class="btn btn-quiet btn-sm" data-paw-act="forget" data-id="' + esc(d.id) + '"' + (forgetArmed === d.id ? ' style="color:var(--stop)"' : '') + '>' + (forgetArmed === d.id ? 'Really forget?' : 'Forget') + '</button></div>';
    }).join('');
    var found = list.scan.found.map(function (f) {
      return '<div class="paw-item"><div class="grow"><b>47L120300</b> <span class="tag">new</span><div class="fine">' + bars(f.rssi) + ' &nbsp;' + (f.rssi != null ? f.rssi + ' dBm, ' : '') + 'address ' + esc(f.addr) + (f.rssi != null && f.rssi < -85 ? '. Weak: move it closer or it may drop.' : '') + '</div></div><button type="button" class="btn btn-ink btn-sm" data-paw-act="pair" data-id="' + esc(f.addr) + '">Pair and save</button></div>';
    }).join('');
    return '<div class="paw-head"><h2 style="font-size:17px">Saved Pawprints</h2><span class="grow"></span><span class="fine">' + (list.backend === 'simulator' ? 'Simulated Pawprints' : 'Watching for them in the background') + '</span></div>' +
      '<p class="fine" style="margin:6px 0 10px">Every Pawprint is called 47L120300, so each is saved by its Bluetooth address and given your own name. A saved one connects by itself when it switches on.</p>' +
      (list.note ? '<div class="paw-note bad">' + esc(list.note) + '</div>' : '') +
      '<div class="paw-saved">' + (saved || '<div class="paw-item"><span class="fine">None paired yet.</span></div>') + '</div>' +
      '<div class="paw-note">If a saved Pawprint does not connect within about 10 seconds of switching on, hold its button until the three lights alternate white and blue. A Pawprint talks to one program at a time, so disconnect it in the DG-LAB app first.</div>' +
      '<div class="paw-head" style="margin-top:26px"><h2 style="font-size:17px">Add another Pawprint</h2></div>' +
      '<ol class="paw-steps"><li>Switch it on and <b>hold its button</b> until the three lights alternate white and blue.</li><li>Keep it in the same room as this computer. A wall costs a lot of signal.</li><li>Look for Pawprints, then choose Pair and save.</li></ol>' +
      '<div class="d-flex gap-2 my-3 align-items-center"><button type="button" class="btn btn-ink" data-paw-act="scan">' + (list.scan.running ? 'Looking...' : 'Look for Pawprints') + '</button></div>' +
      (found ? '<div class="paw-saved">' + found + '</div>' : '');
  }

  function renderSheet() {
    if (!list) return;
    memoized('tabs', tab, renderTabs);
    if (!$('#pawLive .paw-sig').length) buildLive();
    renderLiveHeader();
    if (window.PawRules) window.PawRules.renderSheet(list);
    if (renaming && document.activeElement && document.activeElement.id === 'pawName') return;     // never redraw under someone typing a name
    memoized('manage', [list, forgetArmed, renaming], function () { $('#pawManage').html(manageHtml()); if (renaming) $('#pawName').trigger('focus').trigger('select'); });
  }

  function renderAll() {
    if (!list) return;
    var ids = list.pawprints.map(function (d) { return d.id; });
    if (!sel || ids.indexOf(sel) < 0) sel = (list.pawprints.filter(up)[0] || list.pawprints[0] || {}).id || null;
    memoized('chip', [list.pawprints.map(function (d) { return [d.name, d.status, d.battery]; }), list.armed, list.rules.map(function (r) { return r.on; })], renderChip);
    memoized('rail', [list.pawprints.map(function (d) { return [d.id, d.name, d.status, d.battery, d.rssi]; }), sel, list.armed, list.cap, list.rules.length], renderRail);
    if (window.PawRules) window.PawRules.renderPanel(list);
    if (sheetOpen()) renderSheet();
    requestDraw();
  }

  // ---------- the live charts ----------
  function css(name) { return getComputedStyle(document.documentElement).getPropertyValue(name).trim() || '#9ab'; }
  function requestDraw() { if (drawQueued) return; drawQueued = true; requestAnimationFrame(function () { drawQueued = false; draw(); }); }
  function draw() {
    if (!sheetOpen() || tab !== 'live') return;
    var h = hist[sel], d = byId(sel);
    SIGS.forEach(function (g) {
      var cv = document.getElementById('pawCv-' + g.k); if (!cv) return;
      var dpr = window.devicePixelRatio || 1, W = cv.clientWidth, H = cv.clientHeight;
      if (cv.width !== Math.round(W * dpr) || cv.height !== Math.round(H * dpr)) { cv.width = Math.round(W * dpr); cv.height = Math.round(H * dpr); }
      var c = cv.getContext('2d'); c.setTransform(dpr, 0, 0, dpr, 0, 0); c.clearRect(0, 0, W, H);
      var Y = function (v) { return H - 3 - (v - g.min) / (g.max - g.min) * (H - 8); };
      c.strokeStyle = 'rgba(255,255,255,.07)'; c.lineWidth = 1;
      for (var i = 1; i < 4; i++) { var gy = Math.round(H * i / 4) + 0.5; c.beginPath(); c.moveTo(0, gy); c.lineTo(W, gy); c.stroke(); }
      if (window.PawRules && list) window.PawRules.drawLimits(c, g, W, H, Y);
      var data = h ? h[g.k] : [];
      c.strokeStyle = css(g.color); c.lineWidth = 1.6; c.beginPath();
      var step = W / (HIST - 1), x0 = W - (data.length - 1) * step;
      data.forEach(function (v, j) {
        var x = x0 + j * step;
        if (g.k === 'b') { if (!j) c.moveTo(x, Y(v)); else { c.lineTo(x, Y(data[j - 1])); c.lineTo(x, Y(v)); } }
        else if (!j) c.moveTo(x, Y(v)); else c.lineTo(x, Y(v));
      });
      c.stroke();
      var live = d && up(d);
      if (!live) { c.fillStyle = 'rgba(0,0,0,.5)'; c.fillRect(0, 0, W, H); c.fillStyle = '#fff'; c.font = '13px sans-serif'; c.fillText(d ? (STATUS[d.status] || d.status) : 'No Pawprint paired', 12, H / 2 + 4); }
      $('#pawVal-' + g.k).text(data.length && live ? g.fmt(data[data.length - 1]) : '');
    });
  }

  // ---------- messages and clicks ----------
  function onMessage(msg) {
    if (msg.t === 'pawprints') { list = msg; if (renaming && !byId(renaming)) renaming = null; renderAll(); return; }
    if (msg.t === 'paw') {
      var h = hist[msg.id] || (hist[msg.id] = { b: [], a: [], x: [], y: [], z: [], v: [] }), s = msg.s;
      ['b', 'a', 'x', 'y', 'z', 'v'].forEach(function (k, i) { h[k].push(s[i]); if (h[k].length > HIST) h[k].shift(); });
      if (msg.id === sel) requestDraw();
    }
  }

  function openSheet(which) {
    if (which) tab = which;
    memo.tabs = null; memo.manage = null;
    renderSheet();
    bootstrap.Offcanvas.getOrCreateInstance($('#pawSheet')[0]).show();
  }

  window.PawUI = {
    send: send, esc: esc, byId: byId, up: up, bus: bus,
    list: function () { return list; },
    sel: function () { return sel; },
    redraw: function () { memo.rail = null; memo.chip = null; renderAll(); },
    requestDraw: requestDraw,
    openSheet: function (t) { openSheet(t); },
    sigs: SIGS,
    hist: function () { return hist[sel]; }
  };

  // listen at once: the server sends the list as the socket opens, which can be before the page has finished loading
  bus.subscribe(onMessage);

  $(function () {
    renderTabs();
    $('#btnPaw').on('click', function () { openSheet(list && list.pawprints.length ? 'live' : 'manage'); });
    $('#pawSheet').on('shown.bs.offcanvas', function () { renderSheet(); requestDraw(); });
    $(document).on('click', '[data-paw-open]', function () { openSheet($(this).data('paw-open')); });
    $(document).on('click', '[data-paw-sel]', function () { sel = String($(this).attr('data-paw-sel')); memo.rail = null; renderAll(); });
    $('#pawTabs').on('click', '[data-paw-tab]', function () { tab = $(this).data('paw-tab'); memo.tabs = null; renderSheet(); requestDraw(); });
    $('#pawLive').on('change', '#pawSel', function () { sel = this.value; memo.rail = null; renderAll(); });
    $('#pawLive').on('click', '#pawIdentify', function () { if (sel) send('pawIdentify', { id: sel }); });
    $('#pawManage').on('change', '[data-paw-auto]', function () { send('pawAuto', { id: $(this).attr('data-paw-auto'), on: this.checked }); });
    $('#pawManage').on('keydown', '#pawName', function (e) { if (e.key === 'Enter') { $('[data-paw-act="saveName"]').trigger('click'); } });
    $('#pawManage').on('click', '[data-paw-act]', function () {
      var act = $(this).data('paw-act'), id = $(this).attr('data-id');
      if (act === 'scan') send('pawScan');
      else if (act === 'pair') send('pawPair', { addr: id });
      else if (act === 'connect') send('pawConnect', { id: id });
      else if (act === 'disconnect') send('pawDisconnect', { id: id });
      else if (act === 'identify') send('pawIdentify', { id: id });
      else if (act === 'rename') { renaming = id; memo.manage = null; renderSheet(); }
      else if (act === 'saveName') { var nm = ($('#pawName').val() || '').trim(); if (nm) send('pawRename', { id: id, name: nm }); renaming = null; memo.manage = null; renderSheet(); }
      else if (act === 'forget') {
        if (forgetArmed === id) { send('pawForget', { id: id }); forgetArmed = null; }
        else { forgetArmed = id; setTimeout(function () { if (forgetArmed === id) { forgetArmed = null; memo.manage = null; renderSheet(); } }, 4000); }
        memo.manage = null; renderSheet();
      }
    });
  });
})(jQuery);
