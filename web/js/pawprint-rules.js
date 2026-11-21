/* Pawprint rules: the rules list and editor, the Safety tab, the switch in the left column, the panel under Override, and the limit
 * lines on the live charts that can be dragged. It sits on pawprint.js (window.PawUI) and does nothing if that is missing.
 *
 * A rule is {id, name, on, src, when:{mode, span, combine, conds:[...]}, then:{type,...}, to:{box, ch}, lim:{cool, max, dry}}, the same
 * JSON the server keeps. The server runs the rules; this only edits them. Every action is a command the page could send, so every cap
 * and the Stop button still apply (docs/RESEARCH.md, section 6.16).
 *
 * Commands to the server: pawArm {on}, pawCap {value}, pawLoss {mode}, pawRuleSave {rule}, pawRuleDelete {id}, pawRuleToggle {id,on},
 *   pawRuleTry {id}. The list message carries rules (each with `rt`: active, fired, lastAgo), armed, cap, onLoss and log.
 */
(function ($) {
  'use strict';
  var UI = window.PawUI;
  if (!UI) return;

  var boxes = [];                 // [{key, name}] from the console's state
  var waves = [{ id: 'SHADE', name: 'Shade' }, { id: 'TIDE', name: 'Tide' }, { id: 'PULSE', name: 'Pulse' }, { id: 'HEARTBEAT', name: 'Heartbeat' }, { id: 'RIPPLE', name: 'Ripple' }];
  var ed = null;                  // the rule being edited
  var edOrig = null;              // what it was when the editor opened, for Revert
  var liveT = null;               // the pending live save
  var drag = null;                // a limit line being dragged
  var memo = {};
  var AXN = ['X', 'Y', 'Z'];

  var TYPES = [['press', 'Button pressed'], ['hold', 'Button held'], ['multi', 'Button pressed several times'], ['shake', 'Shaken'], ['still', 'Not moved for a while'], ['posture', 'Tilted'], ['volt', 'Voltage input out of range'], ['chance', 'Button pressed, by chance']];
  var ACTS = [
    ['stop', 'Stop everything', 'Stop and go', 'Every level to 0, like the Stop button'],
    ['pause', 'Pause playlists', 'Stop and go', 'Keeps the position'],
    ['play', 'Play playlists', 'Stop and go', 'Resume'],
    ['next', 'Next item', 'Stop and go', 'Skip ahead in the playlist'],
    ['prev', 'Previous item', 'Stop and go', 'Go back one'],
    ['session', 'Start or pause the session', 'Stop and go', 'The timed session'],
    ['override', 'Temporary change', 'Temporary', 'Add or remove for a few seconds, then hand back'],
    ['follow', 'Strength follows the reading', 'Temporary', 'While it lasts, the more the reading, the more it adds'],
    ['cancelov', 'Cancel the temporary change', 'Temporary', 'Hand the channel back at once'],
    ['bump', 'Change the base level', 'Permanent', 'Raise or lower it, and it stays'],
    ['ramp', 'Creep the base level', 'Permanent', 'A step every few seconds while it lasts, up to a limit']
  ];
  var NOBOX = { stop: 1, session: 1 };

  function esc(s) { return UI.esc(s); }
  function memoized(key, val, fn) { var s = JSON.stringify(val); if (memo[key] === s) return; memo[key] = s; fn(); }
  function copy(o) { return JSON.parse(JSON.stringify(o)); }
  function clamp(v, a, b) { return Math.max(a, Math.min(b, v)); }
  function boxName(k) { var b = boxes.filter(function (x) { return x.key === k; })[0]; return b ? b.name : k; }
  function sign(v) { return (v > 0 ? '+' : '') + v; }
  // What a rule looks like on the page, without the numbers that tick on every message (how long ago it fired): a part of the page is
  // only built again when something shows differently, or a click that straddles the rebuild is lost.
  function shown(rules) {
    return rules.map(function (r) { return $.extend({}, r, { rt: r.rt && { active: r.rt.active, fired: r.rt.fired, stack: r.rt.stack, flash: r.rt.lastAgo != null && r.rt.lastAgo < 1 } }); });
  }
  function clockOf(at) { var d = new Date(at * 1000); return ('0' + d.getHours()).slice(-2) + ':' + ('0' + d.getMinutes()).slice(-2) + ':' + ('0' + d.getSeconds()).slice(-2); }

  // ---------- words ----------
  function who(to) { return (to.box === 'all' ? 'every box' : boxName(to.box)) + ', ' + (to.ch === 'AB' ? 'both channels' : 'channel ' + to.ch); }
  function axText(c) {
    var on = c.ax.map(function (a, i) { return { a: a, i: i }; }).filter(function (o) { return o.a.on; });
    if (!on.length) return 'it is tilted (no axis chosen)';
    if (on.length === 3 && on.every(function (o) { return o.a.dir === 'out'; })) return 'it is tilted outside its resting position';
    return 'it is tilted: ' + on.map(function (o) { return AXN[o.i] + ' ' + ({ out: 'outside ' + o.a.lo + ' to ' + o.a.hi, above: 'above ' + o.a.hi, below: 'below ' + o.a.lo })[o.a.dir || 'out']; }).join(', ');
  }
  function condText(c) {
    switch (c.type) {
      case 'press': return 'the button is pressed';
      case 'hold': return 'the button is held for ' + c.n + ' s';
      case 'multi': return 'the button is pressed ' + c.n + ' times within ' + c.within + ' s';
      case 'shake': return 'it is shaken above ' + c.thr + (c.hold ? ' for ' + (+c.hold).toFixed(1) + ' s' : '');
      case 'still': return 'it has not moved (below ' + c.thr + ') for ' + c.secs + ' s';
      case 'posture': return axText(c);
      case 'volt': return 'the voltage input leaves ' + c.lo + ' to ' + c.hi;
      case 'chance': return 'the button is pressed and a ' + c.p + ' in 100 chance comes up';
    }
    return '';
  }
  function actText(a, to) {
    switch (a.type) {
      case 'stop': return 'stop everything';
      case 'pause': return 'pause the playlists on ' + who(to);
      case 'play': return 'play the playlists on ' + who(to);
      case 'next': return 'skip to the next item on ' + who(to);
      case 'prev': return 'go back one item on ' + who(to);
      case 'session': return 'start or pause the session';
      case 'override': return 'change ' + who(to) + ' by ' + sign(a.delta) + ' for ' + a.dur + ' s (' + waveName(a.wf) + ')' + (a.stack !== false ? ', adding up when the same kind of trigger repeats' : '');
      case 'follow': return 'add ' + a.min + ' to ' + a.max + ' to ' + who(to) + ', following the reading, while it lasts';
      case 'cancelov': return 'cancel the temporary change on ' + who(to);
      case 'bump': return 'change the base level of ' + who(to) + ' by ' + sign(a.delta) + (a.stack !== false ? ', adding up when the same kind of trigger repeats' : ', once');
      case 'ramp': return 'add ' + a.delta + ' to the base level of ' + who(to) + ' every ' + a.every + ' s while it lasts, up to +' + a.upto + (a.stack !== false ? '' : ', once');
    }
    return '';
  }
  function waveName(id) { var w = waves.filter(function (x) { return x.id === id; })[0]; return w ? w.name : id; }
  function sentence(r) {
    var list = UI.list(), d = list && UI.byId(r.src), many = list && list.pawprints.length > 1;
    var from = many ? 'On ' + (d ? d.name : 'a Pawprint that was forgotten') + ', w' : 'W';
    var t = from + 'hen ' + r.when.conds.map(condText).join(r.when.mode === 'any' ? ', or ' : ', and ');
    if (r.when.conds.length > 1 && r.when.span) t += ', held together for at least ' + r.when.span + ' s';
    t += ', ' + actText(r.then, r.to);
    if (r.then.type === 'follow' && r.when.conds.length > 1) t += ' (using the ' + (r.when.combine === 'avg' ? 'average' : 'largest') + ' reading)';
    t += '.';
    var l = [];
    if (r.lim.cool) l.push('At most once every ' + r.lim.cool + ' s');
    if (r.lim.max) l.push((l.length ? 'no' : 'No') + ' more than ' + r.lim.max + ' times');
    return t + (l.length ? ' ' + l.join(', ') + '.' : '');
  }

  // ---------- the switch, and the panel on the main page ----------
  function railHtml(list) {
    return '<div class="form-check form-switch mt-3 d-flex align-items-center gap-2 ps-0"><input class="form-check-input ms-0" type="checkbox" role="switch" id="pawArmSw"' + (list.armed ? ' checked' : '') + '><label for="pawArmSw" style="font-weight:600">Pawprint rules are on</label></div>' +
      '<p class="fine" style="margin:6px 0 0">They start off every time the console starts. They add at most +' + list.cap + ' to a channel, and Stop and the max intensity still win.</p>';
  }

  function stateOf(r, list) {
    var d = UI.byId(r.src);
    if (!d) return ['forgotten', ''];
    if (!UI.up(d) && r.on) return ['waiting', ''];
    if (r.rt && r.rt.active) return ['active', 'active'];
    if (!r.on) return ['off', ''];
    return [r.lim.dry ? 'dry run' : 'ready', r.lim.dry ? 'dry' : ''];
  }

  function renderPanel(list) {
    var $p = $('#pawPanel');
    if (!list.pawprints.length && !list.rules.length) { $p.prop('hidden', true); return; }
    memoized('panel', [shown(list.rules), list.armed, list.log.slice(0, 3), list.pawprints.map(function (d) { return [d.id, d.status]; }), boxes], function () {
      var lost = list.pawprints.some(function (d) { return d.status === 'lost'; }) ? list.log.filter(function (x) { return x.kind === 'lost'; })[0] : null;
      var on = list.rules.filter(function (r) { return r.on; }).length;
      var rows = list.rules.map(function (r) {
        var st = stateOf(r, list);
        return '<div class="paw-mini' + (r.on ? '' : ' off') + '" data-pr-id="' + r.id + '"><div class="form-check form-switch ps-0 m-0"><input class="form-check-input ms-0" type="checkbox" role="switch" data-pr-toggle aria-label="Use ' + esc(r.name) + '"' + (r.on ? ' checked' : '') + '></div><div style="min-width:0"><b>' + esc(r.name) + '</b><div class="fine">' + esc(sentence(r)) + '</div></div><span class="paw-state ' + st[1] + '">' + st[0] + '</span></div>';
      }).join('');
      var recent = list.log.slice(0, 3).map(function (x) { return '<div class="k-' + x.kind + '"><time>' + clockOf(x.at) + '</time><span>' + esc(x.text) + '</span></div>'; }).join('');
      $p.prop('hidden', false).html((lost ? '<div class="paw-lost">' + esc(lost.text) + '</div>' : '') +
        '<div class="paw-panel-head"><div><h2 id="pawPanelTitle">Pawprint rules</h2><p class="fine" style="margin:2px 0 0">' + (list.rules.length ? on + ' of ' + list.rules.length + ' on. ' : '') + 'Each watches a Pawprint and uses the same commands as the buttons on this page, so every cap and Stop still applies.' + (list.armed ? '' : ' <b>Rules are switched off:</b> they only log what they would do.') + '</p></div><div class="d-flex gap-2"><button type="button" class="btn btn-quiet btn-sm" data-paw-open="rules">' + (list.rules.length ? 'Edit rules' : 'Make a rule') + '</button><button type="button" class="btn btn-ink btn-sm" data-paw-open="live">Live readings</button></div></div>' +
        (rows ? '<div class="paw-mini-list">' + rows + '</div>' : '<div class="paw-mini-list"><p class="fine" style="margin:10px 0 6px">No rules yet. A rule turns a press, a shake or a tilt into something on this page.</p></div>') +
        (recent ? '<div class="paw-log paw-log-mini">' + recent + '</div>' : ''));
    });
  }

  // ---------- the sheet: rules, safety, log ----------
  function renderSheet(list) {
    memoized('rules', [shown(list.rules), list.pawprints.map(function (d) { return [d.id, d.name, d.status]; }), boxes], function () {
      var rows = list.rules.map(function (r) {
        var st = stateOf(r, list), flash = r.rt && r.rt.lastAgo != null && r.rt.lastAgo < 1;
        return '<div class="paw-rule' + (r.on ? '' : ' off') + (flash ? ' fired' : '') + '" data-pr-id="' + r.id + '"><div class="form-check form-switch ps-0 m-0 pt-1"><input class="form-check-input ms-0" type="checkbox" role="switch" data-pr-toggle aria-label="Use ' + esc(r.name) + '"' + (r.on ? ' checked' : '') + '></div>' +
          '<div style="min-width:0"><div class="paw-rule-name">' + esc(r.name) + '</div><p class="paw-rule-sent">' + esc(sentence(r)) + '</p><div class="paw-rule-meta"><span class="paw-state ' + st[1] + '">' + st[0] + '</span>' + (r.lim.dry ? '<span class="paw-state dry">dry run</span>' : '') + (r.rt && r.rt.stack ? '<span class="paw-state active">' + (r.rt.stack.permanent ? 'added ' + sign(r.rt.stack.total) + ' in ' + r.rt.stack.layers + ' step' + (r.rt.stack.layers === 1 ? '' : 's') : 'stacked ' + r.rt.stack.layers + ' deep, ' + sign(r.rt.stack.total)) + '</span>' : '') + (r.when.conds.length > 1 ? '<span class="paw-state">' + r.when.conds.length + ' conditions, ' + (r.when.mode === 'any' ? 'any of them' : 'all of them') + '</span>' : '') + '<span class="fine">fired ' + (r.rt ? r.rt.fired : 0) + ' time' + (r.rt && r.rt.fired === 1 ? '' : 's') + '</span></div></div>' +
          '<div class="paw-rule-acts"><button type="button" class="btn btn-quiet btn-sm" data-pr-try title="Run it once as a dry run: nothing is sent">Try</button><button type="button" class="btn btn-quiet btn-sm" data-pr-edit>Edit</button></div></div>';
      }).join('');
      $('#pawRules').html('<div class="paw-tools"><div class="grow"><b>Rules</b><div class="fine">Each rule watches one Pawprint for one or more conditions and does one thing. They use the console\'s own commands, so every cap and Stop still applies.</div></div><button type="button" class="btn btn-ink" data-pr-new>New rule</button></div>' +
        (rows || '<div class="paw-empty"><b>No rules yet.</b><br>Make one to turn a press, a shake or a tilt into something on the console.</div>'));
    });
    memoized('safety', [list.armed, list.cap, list.onLoss], function () {
      $('#pawSafety').html('<div class="paw-head"><h2 style="font-size:17px">Safety</h2></div>' +
        '<div class="form-check form-switch mt-3 d-flex align-items-center gap-2 ps-0"><input class="form-check-input ms-0" type="checkbox" role="switch" id="pawArmSw2"' + (list.armed ? ' checked' : '') + '><label for="pawArmSw2" style="font-weight:600">Pawprint rules are on</label></div>' +
        '<p class="fine" style="margin:6px 0 0">They start off every time the console starts, and a Pawprint that connects by itself never switches them on. Off means the Pawprints are only watched and rules log what they would have done.</p>' +
        '<div class="paw-fld"><label for="pawLoss">If the link to a Pawprint drops</label><select class="form-select" id="pawLoss" style="max-width:420px"><option value="stop"' + (list.onLoss === 'stop' ? ' selected' : '') + '>Stop everything</option><option value="keep"' + (list.onLoss === 'keep' ? ' selected' : '') + '>Keep going, hand back what its rules added</option><option value="lower"' + (list.onLoss === 'lower' ? ' selected' : '') + '>Lower every channel by 10</option></select><p class="fine" style="margin:6px 0 0">It applies to a Pawprint that has rules. A link counts as down after a second of silence, once the system confirms it.</p></div>' +
        '<div class="paw-fld"><label for="pawCap">The most a Pawprint may add to a channel</label><div class="row2" style="max-width:420px"><input type="range" id="pawCap" min="0" max="100" value="' + list.cap + '"><input type="number" class="form-control" id="pawCapN" min="0" max="100" value="' + list.cap + '" style="width:80px" aria-label="Most a Pawprint may add"></div><p class="fine" style="margin:6px 0 0">This is saved with your Pawprint settings, and it is also the range of the Change slider in a rule. It is the total for all rules and every layer of a stack, on each channel: with +20 for each shake and a limit of 40, the second shake makes +40 and a third stays at +40. A reduction is never limited. The max intensity and the Stop button still win.</p></div>');
    });
    memoized('log', list.log, function () {
      $('#pawLogPane').html('<div class="paw-head"><h2 style="font-size:17px">What the Pawprints did</h2></div><div class="paw-log mt-2">' + (list.log.length ? list.log.map(function (x) { return '<div class="k-' + x.kind + '"><time>' + clockOf(x.at) + '</time><span>' + esc(x.text) + '</span></div>'; }).join('') : '<p class="fine" style="margin:8px 0 0">Nothing yet.</p>') + '</div>');
    });
  }

  // ---------- the editor ----------
  function cond(k) {
    var base = { press: {}, hold: { n: 2 }, multi: { n: 3, within: 2 }, shake: { thr: 90, hold: 0.2 }, still: { thr: 4, secs: 60 }, volt: { lo: 60, hi: 100 }, chance: { p: 30 },
      posture: { ax: [{ on: true, dir: 'out', lo: -19, hi: 21 }, { on: true, dir: 'out', lo: -21, hi: 19 }, { on: true, dir: 'out', lo: 46, hi: 86 }] } };
    return $.extend({ type: k }, copy(base[k]));
  }
  var ACT_DEFAULTS = { stop: {}, pause: {}, play: {}, next: {}, prev: {}, session: {}, override: { delta: 8, dur: 6, wf: 'SHADE', stack: true }, follow: { min: 0, max: 25 }, cancelov: {}, bump: { delta: 2, stack: true }, ramp: { delta: 1, every: 2, upto: 10, stack: true } };

  function openEditor(rule) {
    var list = UI.list();
    ed = rule ? copy(rule) : { id: 0, name: 'New rule', on: true, src: UI.sel() || (list.pawprints[0] || {}).id, when: { mode: 'all', span: 0, combine: 'max', conds: [cond('press')] }, then: $.extend({ type: 'override' }, ACT_DEFAULTS.override), to: { box: (boxes[0] || {}).key || 'all', ch: 'AB' }, lim: { cool: 0, max: 0, dry: true } };
    delete ed.rt;
    edOrig = ed.id ? copy(ed) : null;
    renderEditor();
    $('#pawEditor').addClass('open').attr('aria-hidden', 'false');
  }
  // An edit to a rule that exists is sent a moment after the last change, and the server applies it to the running rule at once.
  function liveNote() {
    var list = UI.list() || {};
    if (!ed) return '';
    if (!ed.id) return 'This is a new rule. Create it to start using it.';
    if (!list.armed) return 'Rules are switched off, so nothing is sent. Changes are still kept.';
    return ed.lim.dry ? 'Dry run: changes apply at once to what it logs.' : 'Live: changes apply to this rule at once.';
  }
  function say(t) { $('#prLive').text(t); }
  function live() {
    if (!ed || !ed.id) return;
    clearTimeout(liveT);
    say('Applying...');
    liveT = setTimeout(function () { liveT = null; if (ed && ed.id) { saveRule(ed); say('Applied ' + clockOf(Date.now() / 1000)); } }, 250);
  }
  function flush() { if (liveT) { clearTimeout(liveT); liveT = null; if (ed && ed.id) saveRule(ed); } }
  function closeEditor() { flush(); ed = null; edOrig = null; $('#pawEditor').removeClass('open').attr('aria-hidden', 'true'); }

  function slider(id, label, min, max, val, unit, step) {
    return '<div class="paw-fld"><label for="' + id + '">' + label + '</label><div class="row2"><input type="range" id="' + id + '" min="' + min + '" max="' + max + '" step="' + (step || 1) + '" value="' + val + '"><span class="val" id="' + id + 'V">' + val + (unit || '') + '</span></div></div>';
  }
  function condFields(c, i) {
    var p = 'prc' + i + '_';
    switch (c.type) {
      case 'hold': return slider(p + 'n', 'Hold for', 1, 10, c.n, ' s');
      case 'multi': return slider(p + 'n', 'Presses', 2, 6, c.n, '') + slider(p + 'within', 'Within', 1, 5, c.within, ' s');
      case 'chance': return slider(p + 'p', 'Chance on each press', 5, 95, c.p, ' in 100', 5);
      case 'shake': return slider(p + 'thr', 'Fire above this movement (the dashed line on the Live readings chart)', 5, 126, c.thr, '') + '<p class="fine" style="margin:6px 0 0">Movement is one number for the whole Pawprint, with no direction. Gentle shakes read about 60, medium about 100, hard 127.</p>' + slider(p + 'hold', 'It has to stay above for', 0, 1, c.hold || 0, ' s', 0.1);
      case 'still': return slider(p + 'thr', 'Counts as still below', 1, 20, c.thr, '') + slider(p + 'secs', 'For at least', 5, 300, c.secs, ' s', 5);
      case 'posture':
        return '<div class="paw-fld"><div class="lbl">Tilt, per axis</div>' + c.ax.map(function (a, k) {
          return '<div class="paw-ax"><label class="form-check m-0 d-flex gap-2 align-items-center"><input type="checkbox" class="form-check-input mt-0" id="' + p + 'on' + k + '"' + (a.on ? ' checked' : '') + '> ' + AXN[k] + '</label><select class="form-select" id="' + p + 'dir' + k + '" aria-label="' + AXN[k] + ' direction"><option value="out"' + (a.dir === 'out' ? ' selected' : '') + '>outside the range</option><option value="above"' + (a.dir === 'above' ? ' selected' : '') + '>above the top only</option><option value="below"' + (a.dir === 'below' ? ' selected' : '') + '>below the bottom only</option></select><input type="number" class="form-control" id="' + p + 'lo' + k + '" value="' + a.lo + '" aria-label="' + AXN[k] + ' bottom"><input type="number" class="form-control" id="' + p + 'hi' + k + '" value="' + a.hi + '" aria-label="' + AXN[k] + ' top"></div>';
        }).join('') + '<p class="fine" style="margin:8px 0 0">Bottom and top are in the Pawprint\'s own angle units. It fires when any ticked axis does what its choice says. Drag the lines on the Live readings chart to fine tune.</p><button type="button" class="btn btn-quiet btn-sm mt-2" data-pr-rest="' + i + '">Set the resting position from the Pawprint now</button></div>';
      case 'volt': return '<p class="paw-note" style="margin-top:12px">Experimental on the Pawprint itself. Nothing plugged in reads about 80.</p>' + slider(p + 'vlo', 'Allowed from', 0, 250, c.lo, '') + slider(p + 'vhi', 'to', 5, 255, c.hi, '');
    }
    return '';
  }
  // how far a Change slider goes: the Pawprint limit (a reduction has no limit, but the same range is plenty)
  function reach(cur) { var c = (UI.list() || {}).cap; return Math.max(10, c == null ? 25 : c, Math.abs(cur || 0)); }
  function stackSwitch(a, note) {
    return '<div class="form-check form-switch d-flex align-items-center gap-2 ps-0 mt-3"><input class="form-check-input ms-0" type="checkbox" role="switch" id="pra_stack"' + (a.stack !== false ? ' checked' : '') + '><label for="pra_stack">Stack repeats</label></div><p class="fine" style="margin:6px 0 0">' + note + '</p>';
  }
  function actFields(a) {
    var wf = '<div class="paw-fld"><label for="pra_wf">Waveform</label><select class="form-select" id="pra_wf">' + waves.map(function (w) { return '<option value="' + esc(w.id) + '"' + (a.wf === w.id ? ' selected' : '') + '>' + esc(w.name) + '</option>'; }).join('') + '</select></div>';
    switch (a.type) {
      case 'override': return slider('pra_delta', 'Change (up to the Pawprint limit, set in Safety)', -reach(a.delta), reach(a.delta), a.delta, '') + slider('pra_dur', 'For', 1, 60, a.dur, ' s') + wf +
stackSwitch(a, 'When the same kind of trigger fires again while this is still running, the new change is added on top and the time starts again. A different kind of trigger replaces it. The total never passes the Pawprint limit.');
      case 'follow': return slider('pra_min', 'Extra strength just past the limit', 0, 30, a.min, '') + slider('pra_max', 'Extra strength at the furthest reading', 1, 40, a.max, '') + '<p class="fine" style="margin:6px 0 0">While the rule lasts, the console sends short temporary changes that follow the reading, and hands them back when it ends.</p>';
      case 'bump': return slider('pra_delta', 'Change the base level by (up to the Pawprint limit, set in Safety)', -reach(a.delta), reach(a.delta), a.delta, '') + stackSwitch(a, 'Each repeat of the same kind of trigger adds the change again, up to the Pawprint limit. Other kinds of trigger add their own on top, and the limit is the most all of them can add to a channel. Switched off, a repeat adds nothing once this rule\'s change is in, until the channel is back at 0.');
      case 'ramp': return slider('pra_delta', 'Add', 1, 5, a.delta, '') + slider('pra_every', 'every', 1, 30, a.every, ' s') + slider('pra_upto', 'up to', 1, Math.max(10, reach(a.upto)), a.upto, '') + stackSwitch(a, 'A repeat of the same trigger carries on creeping from where it got to, up to the limit. Switched off, it creeps only once until the channel is back at 0.');
    }
    return '';
  }

  function renderEditor() {
    var r = ed, list = UI.list(), wh = r.when, many = wh.conds.length > 1, grp = {};
    ACTS.forEach(function (a) { (grp[a[2]] = grp[a[2]] || []).push(a); });
    var needBox = !NOBOX[r.then.type];
    var conds = wh.conds.map(function (c, i) {
      return '<div class="paw-cond"><div class="paw-cond-head"><select class="form-select" id="prc' + i + '_type" aria-label="Condition ' + (i + 1) + '">' + TYPES.map(function (t) { return '<option value="' + t[0] + '"' + (c.type === t[0] ? ' selected' : '') + '>' + t[1] + '</option>'; }).join('') + '</select>' + (many ? '<button type="button" class="btn btn-quiet btn-icon" data-pr-rm="' + i + '" aria-label="Remove this condition"><svg class="icon" aria-hidden="true"><use href="#i-x"/></svg></button>' : '') + '</div>' + condFields(c, i) + '</div>';
    }).join('<div class="paw-join">' + (wh.mode === 'any' ? 'or' : 'and') + '</div>');
    var boxOpts = '<option value="all"' + (r.to.box === 'all' ? ' selected' : '') + '>Every box</option>' + boxes.map(function (b) { return '<option value="' + esc(b.key) + '"' + (r.to.box === b.key ? ' selected' : '') + '>' + esc(b.name) + '</option>'; }).join('');
    $('#pawEditor').html('<div class="paw-drawer-head"><h2>' + (r.id ? 'Edit rule' : 'New rule') + '</h2><button type="button" class="btn btn-quiet btn-icon" data-pr-close aria-label="Close"><svg class="icon" aria-hidden="true"><use href="#i-x"/></svg></button></div>' +
      '<div class="paw-drawer-body"><div class="paw-fld"><label for="prr_name">Name</label><input class="form-control" id="prr_name" maxlength="60" value="' + esc(r.name) + '"></div>' +
      '<div class="paw-sentence" id="prSent">' + esc(sentence(r)) + '</div>' +
      '<div class="paw-grp">1. When' + (list.pawprints.length > 1 ? ', from <select class="form-select d-inline-block" style="width:auto" id="prr_src" aria-label="Which Pawprint">' + list.pawprints.map(function (d) { return '<option value="' + esc(d.id) + '"' + (d.id === r.src ? ' selected' : '') + '>' + esc(d.name) + '</option>'; }).join('') + '</select>' : '') + '</div>' + conds +
      '<button type="button" class="btn btn-quiet btn-sm mt-3" data-pr-add>Add another condition</button>' +
      (many ? '<div class="paw-fld"><div class="lbl">The rule is on when</div><div class="seg" id="prr_mode"><button type="button" data-pr-mode="all" class="' + (wh.mode !== 'any' ? 'on' : '') + '">All of them</button><button type="button" data-pr-mode="any" class="' + (wh.mode === 'any' ? 'on' : '') + '">Any of them</button></div></div>' + slider('prr_span', 'They have to hold together for at least', 0, 5, wh.span || 0, ' s', 0.5) : '') +
      (many && r.then.type === 'follow' ? '<div class="paw-fld"><label for="prr_comb">Strength follows</label><select class="form-select" id="prr_comb"><option value="max"' + (wh.combine !== 'avg' ? ' selected' : '') + '>the largest reading</option><option value="avg"' + (wh.combine === 'avg' ? ' selected' : '') + '>the average reading</option></select></div>' : '') +
      '<div class="paw-grp">2. Do</div>' + Object.keys(grp).map(function (g) { return '<div class="fine" style="margin:10px 0 4px"><b>' + g + '</b></div><div class="paw-opts">' + grp[g].map(function (a) { return '<button type="button" class="paw-opt' + (r.then.type === a[0] ? ' on' : '') + '" data-pr-then="' + a[0] + '">' + a[1] + '<small>' + a[3] + '</small></button>'; }).join('') + '</div>'; }).join('') + actFields(r.then) +
      (needBox ? '<div class="paw-grp">3. On</div><div class="paw-fld" style="margin-top:6px"><div class="row2"><select class="form-select" id="prr_box" style="width:auto" aria-label="Which box">' + boxOpts + '</select><div class="seg" id="prr_ch">' + ['A', 'B', 'AB'].map(function (c) { return '<button type="button" data-pr-ch="' + c + '" class="' + (r.to.ch === c ? 'on' : '') + '">' + (c === 'AB' ? 'Both' : c) + '</button>'; }).join('') + '</div></div></div>' : '') +
      '<div class="paw-grp">' + (needBox ? '4' : '3') + '. Limits</div>' + slider('prr_cool', 'At most once every', 0, 120, r.lim.cool, ' s', 5) + slider('prr_max', 'No more than (0 means no limit)', 0, 20, r.lim.max, ' times') +
      '<div class="form-check form-switch d-flex align-items-center gap-2 ps-0 mt-3"><input class="form-check-input ms-0" type="checkbox" role="switch" id="prr_dry"' + (r.lim.dry ? ' checked' : '') + '><label for="prr_dry">Dry run: log what it would do, send nothing</label></div></div>' +
      '<div class="paw-drawer-foot">' + (r.id ? '<button type="button" class="btn btn-ink" data-pr-close>Done</button><button type="button" class="btn btn-quiet" data-pr-revert title="Put it back as it was when you opened it">Revert</button><span class="fine" id="prLive" aria-live="polite" style="margin-left:6px">' + esc(liveNote()) + '</span>'
        : '<button type="button" class="btn btn-ink" data-pr-save>Create rule</button><button type="button" class="btn btn-quiet" data-pr-close>Cancel</button><span class="fine" id="prLive" style="margin-left:6px">' + esc(liveNote()) + '</span>') +
      '<span style="flex:1"></span>' + (r.id ? '<button type="button" class="btn btn-quiet" style="color:var(--stop)" data-pr-del>Delete</button>' : '') + '</div>');
  }
  function edUpdate() { $('#prSent').text(sentence(ed)); }

  function condField(i, key, el) {
    var c = ed.when.conds[i], m, v = el.type === 'checkbox' ? el.checked : el.tagName === 'SELECT' ? el.value : (el.type === 'range' || el.type === 'number') ? +el.value : el.value;
    if ((m = /^(on|dir|lo|hi)(\d)$/.exec(key))) { c.ax[+m[2]][m[1]] = v; if (m[1] === 'dir' || m[1] === 'on') renderEditor(); return; }
    if (key === 'vlo') c.lo = v; else if (key === 'vhi') c.hi = v; else c[key] = v;
    var $v = $('#' + el.id + 'V');
    if ($v.length) { var unit = { n: c.type === 'multi' ? '' : ' s', within: ' s', hold: ' s', secs: ' s', p: ' in 100' }[key] || ''; $v.text((key === 'hold' ? (+v).toFixed(1) : v) + unit); }
  }

  function payload(r) { var o = copy(r); delete o.rt; return o; }
  function saveRule(r) { UI.send('pawRuleSave', { rule: payload(r) }); }

  // ---------- limit lines on the live charts ----------
  function handles() {
    var list = UI.list(), hs = [];
    if (!list) return hs;
    list.rules.forEach(function (r) {
      if (r.src !== UI.sel()) return;
      var rule = drag && drag.rule.id === r.id ? drag.rule : r;
      rule.when.conds.forEach(function (w) {
        if (w.type === 'shake' || w.type === 'still') hs.push({ k: 'a', rule: rule, cond: w, get: function () { return w.thr; }, set: function (v) { w.thr = clamp(Math.round(v), 1, 126); } });
        if (w.type === 'volt') {
          hs.push({ k: 'v', rule: rule, cond: w, get: function () { return w.hi; }, set: function (v) { w.hi = clamp(Math.round(v), w.lo + 4, 255); } });
          hs.push({ k: 'v', rule: rule, cond: w, get: function () { return w.lo; }, set: function (v) { w.lo = clamp(Math.round(v), 0, w.hi - 4); } });
        }
        if (w.type === 'posture') ['x', 'y', 'z'].forEach(function (k, i) {
          var a = w.ax[i]; if (!a.on) return;
          if (a.dir !== 'below') hs.push({ k: k, rule: rule, cond: w, get: function () { return a.hi; }, set: function (v) { a.hi = clamp(Math.round(v), a.dir === 'above' ? -126 : a.lo + 4, 126); } });
          if (a.dir !== 'above') hs.push({ k: k, rule: rule, cond: w, get: function () { return a.lo; }, set: function (v) { a.lo = clamp(Math.round(v), -126, a.dir === 'below' ? 126 : a.hi - 4); } });
        });
      });
    });
    return hs;
  }
  function drawLimits(c, g, W, H, Y) {
    var hs = handles().filter(function (h) { return h.k === g.k; }), x = ({ x: 0, y: 1, z: 2 })[g.k];
    var list = UI.list();
    // zones first, so the lines sit on top
    list.rules.forEach(function (r0) {
      if (r0.src !== UI.sel()) return;
      var r = drag && drag.rule.id === r0.id ? drag.rule : r0;
      r.when.conds.forEach(function (w) {
        if (g.k === 'a' && w.type === 'shake') { c.fillStyle = 'rgba(242,166,80,.10)'; c.fillRect(0, 0, W, Y(w.thr)); }
        if (g.k === 'a' && w.type === 'still') { c.fillStyle = 'rgba(76,195,204,.10)'; c.fillRect(0, Y(w.thr), W, H - Y(w.thr)); }
        if (g.k === 'v' && w.type === 'volt') { c.fillStyle = 'rgba(201,160,255,.12)'; c.fillRect(0, Y(w.hi), W, Y(w.lo) - Y(w.hi)); }
        if (x != null && w.type === 'posture' && w.ax[x].on) { var a = w.ax[x], top = a.dir === 'below' ? 127 : a.hi, bot = a.dir === 'above' ? -128 : a.lo; c.fillStyle = 'rgba(255,255,255,.07)'; c.fillRect(0, Y(top), W, Y(bot) - Y(top)); }
      });
    });
    hs.forEach(function (h) {
      var y = Math.round(Y(h.get())) + 0.5;
      c.strokeStyle = '#f2a650'; c.fillStyle = '#f2a650'; c.lineWidth = 1.2; c.globalAlpha = h.rule.on ? 1 : 0.45;
      c.setLineDash([5, 4]); c.beginPath(); c.moveTo(0, y); c.lineTo(W, y); c.stroke(); c.setLineDash([]);
      c.fillRect(W - 14, y - 5, 10, 10); c.globalAlpha = 1;
    });
  }
  function pickHandle(cv, k, ev) {
    var rc = cv.getBoundingClientRect(), y = ev.clientY - rc.top, g = UI.sigs.filter(function (s) { return s.k === k; })[0], best = null, bd = 10;
    handles().filter(function (h) { return h.k === k; }).forEach(function (h) { var hy = rc.height - 3 - (h.get() - g.min) / (g.max - g.min) * (rc.height - 8); if (Math.abs(hy - y) < bd) { bd = Math.abs(hy - y); best = h; } });
    return best;
  }
  $(document).on('pointerdown', '.paw-sig canvas', function (ev) {
    var k = this.id.replace('pawCv-', ''), h = pickHandle(this, k, ev.originalEvent);
    if (!h) return;
    drag = { rule: copy(h.rule), k: k, cv: this, idx: handles().filter(function (x) { return x.k === k; }).indexOf(h), moved: false };
    // re-pick against the copy, which is what moves
    var again = handles().filter(function (x) { return x.k === k; }); drag.h = again[drag.idx] || again[0];
    this.setPointerCapture(ev.originalEvent.pointerId); ev.preventDefault();
  });
  $(document).on('pointermove', '.paw-sig canvas', function (ev) {
    var e = ev.originalEvent;
    if (!drag) { this.style.cursor = pickHandle(this, this.id.replace('pawCv-', ''), e) ? 'ns-resize' : 'default'; return; }
    var rc = drag.cv.getBoundingClientRect(), g = UI.sigs.filter(function (s) { return s.k === drag.k; })[0], f = 1 - (e.clientY - rc.top - 3) / (rc.height - 8);
    drag.h.set(g.min + clamp(f, 0, 1) * (g.max - g.min)); drag.moved = true; UI.requestDraw();
  });
  $(document).on('pointerup', function () {
    if (!drag) return;
    var d = drag; drag = null;
    if (d.moved) { saveRule(d.rule); if (ed && ed.id === d.rule.id) { clearTimeout(liveT); liveT = null; ed = payload(d.rule); renderEditor(); } }
    UI.requestDraw();
  });

  // ---------- clicks ----------
  function ruleOf(el) { var id = +$(el).closest('[data-pr-id]').attr('data-pr-id'); return UI.list().rules.filter(function (r) { return r.id === id; })[0]; }
  $(document).on('change', '#pawArmSw, #pawArmSw2', function () { UI.send('pawArm', { on: this.checked }); });
  $(document).on('change', '[data-pr-toggle]', function () { var r = ruleOf(this); if (r) UI.send('pawRuleToggle', { id: r.id, on: this.checked }); });
  $(document).on('change', '#pawLoss', function () { UI.send('pawLoss', { mode: this.value }); });
  $(document).on('input', '#pawCap', function () { $('#pawCapN').val(this.value); });
  $(document).on('change', '#pawCap', function () { UI.send('pawCap', { value: +this.value }); });
  $(document).on('change', '#pawCapN', function () { var v = clamp(Math.round(+this.value || 0), 0, 100); this.value = v; $('#pawCap').val(v); UI.send('pawCap', { value: v }); });
  $(document).on('click', '[data-pr-new]', function () { openEditor(null); });
  $(document).on('click', '[data-pr-edit]', function () { var r = ruleOf(this); if (r) openEditor(r); });
  $(document).on('click', '[data-pr-try]', function () { var r = ruleOf(this); if (r) UI.send('pawRuleTry', { id: r.id }); });
  $(document).on('click', '[data-pr-close]', closeEditor);
  $(document).on('click', '[data-pr-add]', function () { ed.when.conds.push(cond('press')); renderEditor(); live(); });
  $(document).on('click', '[data-pr-rm]', function () { ed.when.conds.splice(+$(this).attr('data-pr-rm'), 1); renderEditor(); live(); });
  $(document).on('click', '[data-pr-mode]', function () { ed.when.mode = $(this).attr('data-pr-mode'); renderEditor(); live(); });
  $(document).on('click', '[data-pr-ch]', function () { ed.to.ch = $(this).attr('data-pr-ch'); renderEditor(); live(); });
  $(document).on('click', '[data-pr-then]', function () { var k = $(this).attr('data-pr-then'); ed.then = $.extend({ type: k }, copy(ACT_DEFAULTS[k])); renderEditor(); live(); });
  $(document).on('click', '[data-pr-save]', function () { saveRule(ed); ed = null; closeEditor(); });
  $(document).on('click', '[data-pr-revert]', function () { if (!ed || !edOrig) return; clearTimeout(liveT); liveT = null; ed = copy(edOrig); saveRule(ed); renderEditor(); say('Reverted'); });
  $(document).on('click', '[data-pr-del]', function () { var id = ed && ed.id; clearTimeout(liveT); liveT = null; if (id) UI.send('pawRuleDelete', { id: id }); closeEditor(); });
  $(document).on('click', '[data-pr-rest]', function () {
    var h = UI.hist(), i = +$(this).attr('data-pr-rest'), c = ed.when.conds[i];
    if (!h || !h.x.length) return;
    [h.x, h.y, h.z].forEach(function (a, k) { var v = a[a.length - 1]; c.ax[k].lo = Math.max(-126, v - 20); c.ax[k].hi = Math.min(126, v + 20); });
    renderEditor(); live();
  });
  $(document).on('change input', '#pawEditor [id]', function (ev) {
    if (!ed) return;
    var id = this.id, m;
    if (ev.type === 'input' && !(this.type === 'range' || this.type === 'number' || this.type === 'text')) return;
    if ((m = /^prc(\d+)_(.+)$/.exec(id))) {
      if (m[2] === 'type') { ed.when.conds[+m[1]] = cond(this.value); renderEditor(); live(); return; }
      condField(+m[1], m[2], this); edUpdate(); live(); return;
    }
    var v = this.type === 'checkbox' ? this.checked : this.type === 'range' || this.type === 'number' ? +this.value : this.value, a = ed.then, $v = $('#' + id + 'V');
    if (id === 'prr_name') ed.name = v;
    else if (id === 'prr_src') ed.src = v;
    else if (id === 'prr_box') ed.to.box = v;
    else if (id === 'prr_comb') ed.when.combine = v;
    else if (id === 'prr_span') { ed.when.span = v; $v.text(v + ' s'); }
    else if (id === 'prr_cool') { ed.lim.cool = v; $v.text(v + ' s'); }
    else if (id === 'prr_max') { ed.lim.max = v; $v.text(v + ' times'); }
    else if (id === 'prr_dry') { ed.lim.dry = v; }
    else if (id === 'pra_wf') a.wf = v;
    else if (/^pra_/.test(id)) { a[id.slice(4)] = v; $v.text(v + (({ dur: ' s', every: ' s' })[id.slice(4)] || '')); }
    edUpdate(); live();
  });
  // Esc closes the editor first: the page's own Esc means Stop, and Bootstrap's would close the sheet under it
  window.addEventListener('keydown', function (e) { if (e.key === 'Escape' && ed) { closeEditor(); e.stopImmediatePropagation(); e.preventDefault(); } }, true);

  // ---------- what the console tells us ----------
  UI.bus.subscribe(function (msg) {
    if (msg.t === 'state' && msg.state && msg.state.boxes) {
      var b = msg.state.boxes.map(function (x) { return { key: x.key, name: x.name }; });
      if (JSON.stringify(b) !== JSON.stringify(boxes)) { boxes = b; memo = {}; UI.redraw(); }
    }
  });
  if (window.PawMock) boxes = [{ key: 'box-1', name: 'Box 1' }];
  $.getJSON('data/waveforms.json').done(function (l) { if (l && l.length) { waves = l.map(function (w) { return { id: w.id, name: w.name }; }); memo = {}; } });

  window.PawRules = { railHtml: railHtml, renderPanel: renderPanel, renderSheet: renderSheet, drawLimits: drawLimits };
})(jQuery);
