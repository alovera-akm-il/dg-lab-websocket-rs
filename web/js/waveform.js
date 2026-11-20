/* Decoding and drawing helpers for Coyote 3.0 waveform frames.
 *
 * A frame is 16 hex characters = 8 bytes: four frequency bytes, then four intensity bytes.
 * It covers 100 ms, so each frequency/intensity pair covers 25 ms (see docs/RESEARCH.md, section 4.3).
 */
(function (root) {
  'use strict';

  var SLOTS_PER_SEC = 40; // one slot = one 25 ms pair

  function decode(frames) {
    var n = frames.length;
    var freq = new Uint8Array(n * 4);
    var inten = new Float32Array(n * 4);
    for (var f = 0; f < n; f++) {
      var hex = frames[f];
      for (var i = 0; i < 4; i++) {
        freq[f * 4 + i] = parseInt(hex.substr(i * 2, 2), 16);
        // Valid intensity is 0..100; anything above is a "mute this channel" marker, so clamp for drawing.
        inten[f * 4 + i] = Math.min(100, parseInt(hex.substr(8 + i * 2, 2), 16)) / 100;
      }
    }
    return { freq: freq, inten: inten };
  }

  /** Adds decoded samples and the loop length (seconds) to each waveform. */
  function load(list) {
    list.forEach(function (wf) {
      var d = decode(wf.frames);
      wf.freq = d.freq;
      wf.inten = d.inten;
      wf.loop = wf.frames.length / 10;
    });
    return list;
  }

  /** Intensity (0..1) of waveform `wf` at `t` seconds from its start, looping. */
  function at(wf, t) {
    var n = wf.inten.length;
    var i = Math.floor(t * SLOTS_PER_SEC) % n;
    return wf.inten[i < 0 ? i + n : i];
  }

  /**
   * SVG path (viewBox 0 0 cols h) of the waveform's intensity across `seconds`, looping as needed.
   * Each column is the mean of four samples so dense loops read as texture instead of aliasing.
   */
  function area(wf, seconds, cols, h, scale) {
    var d = 'M0 ' + h, amp = scale == null ? 1 : scale;   // `scale` (0..1) shrinks the heights, to show a lower level
    for (var c = 0; c < cols; c++) {
      var sum = 0;
      for (var k = 0; k < 4; k++) sum += at(wf, ((c + (k + 0.5) / 4) / cols) * seconds);
      var y = h - (sum / 4) * h * amp;
      d += 'V' + (Math.round(y * 10) / 10) + 'H' + (c + 1);
    }
    return d + 'V' + h + 'Z';
  }

  root.Wave = { SLOTS_PER_SEC: SLOTS_PER_SEC, load: load, at: at, area: area };
})(window);
