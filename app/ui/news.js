// What's new: a popup shown once after an update, when the intro ends and
// before its walkthrough. A new install never sees it (everything is new
// there); ⌘K → What's new opens it again.
//
// For a release with news, change `version`, `items` and `ask` here. A release
// without any leaves them: whoever skipped a version still gets its news.
(function () {
  'use strict';
  var NEWS = {
    version: '0.1.9',
    title: 'youdaheDB is on Windows',
    items: [
      { h: 'The Windows app is here (beta)', p: 'The same database, screens and SDKs, on 64-bit Windows 10 and 11. Know someone on Windows? Send them to youdahedb.dev.' },
      { h: 'Safer after a crash', p: 'We fixed rare cases where a crash, a power cut or a failed disk write could lose saved data or stop a database from opening.' },
      { h: 'New collections show up in Data', p: 'Save your first document from code, then open Data: its collection is there, with no restart.' }
    ],
    // one question about this release, answered in the app (ask.js)
    ask: 'Did installing or updating give you any trouble?'
  };
  var SEEN = 'youdahedb.news.seen';
  // Any of these was saved by an earlier launch, so this isn't a new install.
  // youdahedb.news.seen itself exists only from 0.1.9 on.
  var USED = ['youdahedb.tutorial.shown', 'youdahedb.update.last', 'youdahedb.query.text'];

  // Called once at startup, before anything else is saved: is there news to
  // show on this launch? A new install is marked as having seen it.
  function pending(store) {
    if (store(SEEN) === NEWS.version) return false;
    if (store(SEEN) || USED.some(function (k) { return store(k); })) return true;
    store(SEEN, NEWS.version);
    return false;
  }

  window.YNews = {
    news: NEWS,
    pending: pending,
    // api: { store, answer(question, then) }
    mount: function (api) {
      var $ = function (id) { return document.getElementById(id); };
      var box = $('news'), due = pending(api.store), after = null, back = null;
      $('news-v').textContent = 'What’s new in ' + NEWS.version;
      $('news-h').textContent = NEWS.title;
      NEWS.items.forEach(function (it) {
        var li = document.createElement('li'), b = document.createElement('b'), p = document.createElement('p');
        b.textContent = it.h;
        p.textContent = it.p;
        li.append(b, p);
        $('news-list').append(li);
      });
      $('news-ask').textContent = NEWS.ask;
      function show(then) {
        after = then || null;
        back = document.activeElement;
        document.querySelector('.app').setAttribute('inert', '');
        box.hidden = false;
        $('news-ok').focus({ preventScroll: true });
      }
      function close() {
        if (box.hidden) return;
        due = false;
        api.store(SEEN, NEWS.version);
        box.hidden = true;
        document.querySelector('.app').removeAttribute('inert');
        var f = after;
        after = null;
        if (f) f(); else if (back && back.focus) back.focus({ preventScroll: true });
      }
      $('news-ok').onclick = close;
      // what was to follow waits until the answer's card closes too
      $('news-fb').onclick = function () {
        var f = after;
        after = null;
        close();
        api.answer(NEWS.ask, f);
      };
      document.addEventListener('keydown', function (e) {
        if (!box.hidden && e.key === 'Escape') { e.preventDefault(); close(); }
      });
      return {
        // after the intro: shows unseen news and runs `then` once it closes;
        // false when there is none
        first: function (then) { if (!due) return false; show(then); return true; },
        show: function () { show(); },
        open: function () { return !box.hidden; }
      };
    }
  };
})();
