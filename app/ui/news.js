// What's new: a popup shown once after an update, when the intro ends and
// before its walkthrough. A new install never sees it (everything is new
// there); ⌘K → What's new opens it again.
//
// For a release with news, change `version`, `items` and `ask` here. A release
// without any leaves them: whoever skipped a version still gets its news.
(function () {
  'use strict';
  var NEWS = {
    version: '0.1.10',
    title: 'Backups, faster bulk writes, clearer errors',
    items: [
      { h: 'Back up and restore', p: 'Copy a whole database to a folder, check it, and restore it. It’s a command of the standalone server; the app has no button for it. See docs/backup.md on GitHub.' },
      { h: 'Write a lot at once', p: 'Send up to 10,000 writes in one batch from Python, TypeScript or Rust. All of them are saved, or none.' },
      { h: 'SQL errors show you where', p: 'Query marks the word an error is about, like a misspelled column. Errors about the whole statement mark nothing.' },
      { h: 'Cancel really stops a SELECT', p: 'The server stops reading too, instead of finishing in the background. Writes always finish.' },
      { h: 'You hear about updates sooner', p: 'The app now checks each time it opens. To check yourself, press ⌘K and choose Check for updates now.' }
    ],
    // one question about this release, answered in the app (ask.js)
    ask: 'What should youdaheDB do next?'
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
