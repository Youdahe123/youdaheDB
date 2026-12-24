// Shortcut names as this system writes them: ⌘K on a Mac, Ctrl+K elsewhere.
// The source text uses the Mac names; `YKeys.fix` rewrites them for display.
// The handlers take either key (metaKey || ctrlKey).
(function () {
  'use strict';
  function fix(s) { return s.replace(/⌘↵/g, 'Ctrl+Enter').replace(/⌘/g, 'Ctrl+'); }
  var mac = typeof navigator === 'undefined' || /Mac/.test(navigator.platform || navigator.userAgent);
  window.YKeys = { mac: mac, fix: mac ? String : fix, other: fix };
  if (mac) return;
  // what index.html already shows (this script runs after it)
  document.querySelectorAll('.app [title]').forEach(function (el) { el.title = fix(el.title); });
  document.querySelectorAll('.app kbd, .app .meta').forEach(function (el) {
    if (!el.children.length) el.textContent = fix(el.textContent);
  });
})();
