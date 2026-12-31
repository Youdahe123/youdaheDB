// One question, in a small card at the bottom right: "What are you using
// youdaheDB for?" Shown once ever, after a few queries that worked or on a
// later day. Nothing is sent unless Send is pressed (feedback.rs). The What's
// new popup opens the same card with its own question.
(function () {
  'use strict';
  var USE = 'What are you using youdaheDB for?';
  var DONE = 'youdahedb.ask.done', DAY = 'youdahedb.ask.day', RUNS = 'youdahedb.ask.runs';
  var ENOUGH = 3;

  // Is it time? Remembers the first day it was asked.
  function due(store, today) {
    if (store(DONE)) return false;
    if (!store(DAY)) store(DAY, today);
    return store(DAY) !== today || (+store(RUNS) || 0) >= ENOUGH;
  }

  window.YAsk = {
    due: due,
    // api: { store, send(question, message, email) -> Promise, busy() }
    mount: function (api) {
      var $ = function (id) { return document.getElementById(id); };
      var box = $('askcard'), question = '', shown = false, timer = 0, after = null;
      function open(q, then) {
        clearTimeout(timer);
        after = then || null;
        question = q;
        shown = true;
        $('askcard-q').textContent = q;
        $('askcard-form').hidden = false;
        $('askcard-msg').value = '';
        $('askcard-note').textContent = '';
        $('askcard-send').disabled = false;
        box.hidden = false;
      }
      function close() {
        clearTimeout(timer);
        box.hidden = true;
        var f = after;
        after = null;
        if (f) f();
      }
      function maybe() {
        if (shown || api.busy() || !due(api.store, new Date().toDateString())) return;
        // once ever, even if the app quits before it's answered
        api.store(DONE, '1');
        open(USE);
      }
      $('askcard-x').onclick = close;
      box.addEventListener('keydown', function (e) {
        if (e.key === 'Escape') { e.preventDefault(); close(); }
      });
      $('askcard-form').onsubmit = function (e) {
        e.preventDefault();
        var asked = question, text = $('askcard-msg').value, note = $('askcard-note');
        if ($('askcard-send').disabled) return;
        if (!text.trim()) { note.textContent = 'Write something first.'; return; }
        if (!$('askcard-email').checkValidity()) { note.textContent = 'That email doesn’t look right.'; return; }
        $('askcard-send').disabled = true;
        note.textContent = 'Sending…';
        api.send(asked, text, $('askcard-email').value).then(function () {
          if (question !== asked) return;
          $('askcard-form').hidden = true;
          $('askcard-q').textContent = 'Thanks, got it. Every answer gets read.';
          timer = setTimeout(close, 4000);
        }, function (err) {
          $('askcard-send').disabled = false;
          note.textContent = String(err && err.message || err);
        });
      };
      setInterval(maybe, 60000);
      return {
        ran: function () {
          if (api.store(DONE)) return;
          api.store(RUNS, String((+api.store(RUNS) || 0) + 1));
          maybe();
        },
        // `then` runs once the card closes
        open: function (q, then) { open(q, then); $('askcard-msg').focus({ preventScroll: true }); }
      };
    }
  };
})();
