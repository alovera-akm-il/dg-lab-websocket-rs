/* The design preview's pretend Pawprints (`?mock`): the same messages the real server sends, from two simulated Pawprints, so the
 * Pawprint parts of the page can be reviewed without a server or the hardware. Not used otherwise.
 *
 * PawMock.subscribe(fn) and PawMock.send(cmd, arg), like Backend. The Pawprint commands are understood and the rest are ignored.
 */
(function (root) {
  'use strict';
  var subs = [];
  function emit(m) { subs.forEach(function (f) { f(m); }); }
  var devs = [
    { id: '18:24:13:02:60:87', name: 'Pawprint 1', model: '47L120300', auto: true, status: 'connected', battery: 60, rssi: -72, reports: 0, missed: 0, seenAgo: 0, error: null },
    { id: '18:24:13:02:5F:C1', name: 'Leg strap', model: '47L120300', auto: true, status: 'waiting', battery: null, rssi: null, reports: 0, missed: 0, seenAgo: 86400, error: null }
  ];
  var scan = { running: false, found: [] };
  var P1 = '18:24:13:02:60:87';
  var rules = [
    { id: 1, name: 'Panic stop', on: true, src: P1, when: { mode: 'all', span: 0, combine: 'max', conds: [{ type: 'multi', n: 3, within: 2 }] }, then: { type: 'stop' }, to: { box: 'all', ch: 'AB' }, lim: { cool: 0, max: 0, dry: false }, rt: { active: false, fired: 0, lastAgo: null } },
    { id: 2, name: 'Hard shake bump', on: true, src: P1, when: { mode: 'all', span: 0, combine: 'max', conds: [{ type: 'shake', thr: 90, hold: 0.2 }] }, then: { type: 'override', delta: 10, dur: 8, wf: 'SHADE' }, to: { box: 'box-1', ch: 'AB' }, lim: { cool: 20, max: 0, dry: true }, rt: { active: false, fired: 0, lastAgo: null } },
    { id: 3, name: 'Tilt to turn up', on: false, src: P1, when: { mode: 'all', span: 0, combine: 'max', conds: [{ type: 'posture', ax: [{ on: true, dir: 'out', lo: -19, hi: 21 }, { on: true, dir: 'out', lo: -21, hi: 19 }, { on: true, dir: 'out', lo: 46, hi: 86 }] }] }, then: { type: 'follow', min: 0, max: 25 }, to: { box: 'box-1', ch: 'A' }, lim: { cool: 0, max: 0, dry: false }, rt: { active: false, fired: 0, lastAgo: null } }
  ];
  var armed = false, cap = 25, onLoss = 'stop', nextRule = 4, log = [{ at: Math.floor(Date.now() / 1000), kind: 'info', text: 'Design preview: rules here are only listed, they do not act' }];
  var found = [{ addr: '18:24:13:02:71:0A', rssi: -74 }, { addr: '18:24:13:02:90:2E', rssi: -88 }];
  var n = 2, t = 0;
  function snap() { emit({ t: 'pawprints', backend: 'simulator', pawprints: JSON.parse(JSON.stringify(devs)), scan: JSON.parse(JSON.stringify(scan)), note: null, rules: JSON.parse(JSON.stringify(rules)), armed: armed, cap: cap, onLoss: onLoss, console: true, log: log.slice(0, 60) }); }
  function note(kind, text) { log.unshift({ at: Math.floor(Date.now() / 1000), kind: kind, text: text }); }
  function dev(id) { return devs.filter(function (d) { return d.id === id; })[0]; }

  root.PawMock = {
    subscribe: function (fn) { subs.push(fn); setTimeout(snap, 50); },
    send: function (cmd, a) {
      a = a || {};
      var d = dev(a.id);
      if (cmd === 'pawScan') { scan = { running: true, found: [] }; snap(); setTimeout(function () { scan = { running: false, found: found.slice() }; snap(); }, 1200); }
      else if (cmd === 'pawPair') {
        var f = found.filter(function (x) { return x.addr === a.addr; })[0]; if (!f) return true;
        found = found.filter(function (x) { return x !== f; }); scan.found = found.slice(); n += 1;
        devs.push({ id: f.addr, name: 'Pawprint ' + n, model: '47L120300', auto: true, status: 'connecting', battery: null, rssi: f.rssi, reports: 0, missed: 0, seenAgo: 0, error: null });
        snap(); setTimeout(function () { var x = dev(f.addr); if (x) { x.status = 'connected'; x.battery = 70; snap(); } }, 1200);
      }
      else if (cmd === 'pawConnect' && d) { d.status = 'connecting'; snap(); setTimeout(function () { d.status = 'connected'; d.battery = d.battery || 80; d.rssi = -74; snap(); }, 1000); }
      else if (cmd === 'pawDisconnect' && d) { d.status = 'seen'; snap(); }
      else if (cmd === 'pawForget' && d) { devs.splice(devs.indexOf(d), 1); snap(); }
      else if (cmd === 'pawRename' && d) { d.name = a.name; snap(); }
      else if (cmd === 'pawAuto' && d) { d.auto = !!a.on; snap(); }
      else if (cmd === 'pawArm') { armed = !!a.on; note(armed ? 'ok' : 'dry', armed ? 'Pawprint rules switched on' : 'Pawprint rules switched off: they only log what they would do'); snap(); }
      else if (cmd === 'pawCap') { cap = Math.max(0, Math.min(100, a.value | 0)); snap(); }
      else if (cmd === 'pawLoss') { onLoss = a.mode; snap(); }
      else if (cmd === 'pawRuleSave' && a.rule) {
        var r = JSON.parse(JSON.stringify(a.rule)), i = rules.map(function (x) { return x.id; }).indexOf(r.id);
        if (i < 0) { r.id = nextRule++; r.rt = { active: false, fired: 0, lastAgo: null }; rules.push(r); } else { r.rt = rules[i].rt; rules[i] = r; }
        snap();
      }
      else if (cmd === 'pawRuleDelete') { rules = rules.filter(function (x) { return x.id !== a.id; }); snap(); }
      else if (cmd === 'pawRuleToggle') { rules.forEach(function (x) { if (x.id === a.id) x.on = !!a.on; }); snap(); }
      else if (cmd === 'pawRuleTry') { rules.forEach(function (x) { if (x.id === a.id) note('dry', x.name + ': would act (tried as a dry run, nothing sent)'); }); snap(); }
      return true;
    }
  };

  // ten readings a second from each connected Pawprint: a slow tilt, and a shake now and then
  setInterval(function () {
    t += 1;
    devs.forEach(function (d) {
      if (d.status !== 'connected') return;
      d.reports += 1;
      var shake = (t % 110) < 6;
      emit({ t: 'paw', id: d.id, s: [(t % 150) < 8 ? 1 : 0, shake ? 60 + Math.round(Math.random() * 60) : Math.random() < 0.2 ? 1 : 0, Math.round(1 + 18 * Math.sin(t / 40)), -1, Math.round(66 + 6 * Math.cos(t / 25)), 80] });
    });
  }, 100);
  setInterval(snap, 2000);
})(window);
