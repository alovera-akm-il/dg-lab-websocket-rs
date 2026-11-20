/* The real backend: a WebSocket to the server at /ui/ws.
 *
 * It implements the same two calls as the design preview's mock (see README.md):
 *   Backend.subscribe(fn)   fn gets {t:'state', state} and {t:'tick', ...} from the server, plus {t:'offline'} and
 *                           {t:'online'} when the connection drops and comes back
 *   Backend.send(cmd, arg)  sends {cmd, arg}; returns false if there is no connection, so the page can say so
 *
 * The server sends the full state as soon as the socket opens, so there is no initial snapshot to request.
 */
(function (root) {
  'use strict';

  var subs = [];
  var ws = null;
  var online = false;
  var delay = 500;

  function emit(msg) { subs.forEach(function (fn) { fn(msg); }); }

  function connect() {
    var proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    ws = new WebSocket(proto + '//' + location.host + '/ui/ws');
    ws.onopen = function () {
      delay = 500;
      online = true;
      emit({ t: 'online' });
    };
    ws.onmessage = function (e) {
      var msg;
      try { msg = JSON.parse(e.data); } catch (err) { return; }
      emit(msg);
    };
    ws.onclose = function () {
      if (online) { online = false; emit({ t: 'offline' }); }
      setTimeout(connect, delay);
      delay = Math.min(delay * 2, 5000);
    };
    ws.onerror = function () { try { ws.close(); } catch (err) {} };
  }

  root.Backend = {
    subscribe: function (fn) { subs.push(fn); },
    send: function (cmd, arg) {
      if (!ws || ws.readyState !== 1) return false;
      ws.send(JSON.stringify({ cmd: cmd, arg: arg || {} }));
      return true;
    }
  };

  connect();
})(window);
