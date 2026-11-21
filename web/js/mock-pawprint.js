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
  var found = [{ addr: '18:24:13:02:71:0A', rssi: -74 }, { addr: '18:24:13:02:90:2E', rssi: -88 }];
  var n = 2, t = 0;
  function snap() { emit({ t: 'pawprints', backend: 'simulator', pawprints: JSON.parse(JSON.stringify(devs)), scan: JSON.parse(JSON.stringify(scan)), note: null }); }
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
