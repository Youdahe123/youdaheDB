/* sdk.js — the one place that decides how the site tells people to install
   the SDKs. Until the youdahedb names are claimed on PyPI and npm, every
   install line points at the wheel and tgz on the GitHub release of the
   current version. Flip REGISTRIES to true once both are published.

   Markup: <code data-install="py|js"></code> gets the command, a
   [data-install-copy="py|js"] button copies it, [data-sdk-file="whl|tgz"]
   links get the release asset, and [data-registries="on|off"] blocks show
   only in that mode. beta/test.mjs checks that the registry commands appear
   in no web file while this is false. */
(function () {
  'use strict';
  var REGISTRIES = false;
  var FALLBACK_VERSION = '0.1.5';
  var REPO = 'https://github.com/Youdahe123/youdaheDB';
  var NAME = 'youdahedb';

  function asset(v, kind) {
    var file = kind === 'whl' ? NAME + '-' + v + '-py3-none-any.whl' : NAME + '-' + v + '.tgz';
    return REPO + '/releases/download/v' + v + '/' + file;
  }
  function commands(v) {
    return REGISTRIES
      ? { py: 'pip install ' + NAME, js: 'npm i ' + NAME }
      : { py: 'pip install ' + asset(v, 'whl'), js: 'npm i ' + asset(v, 'tgz') };
  }
  function paint(v) {
    var c = commands(v);
    document.querySelectorAll('[data-install]').forEach(function (el) {
      el.textContent = c[el.dataset.install] || '';
    });
    document.querySelectorAll('[data-install-copy]').forEach(function (el) {
      el.dataset.copy = c[el.dataset.installCopy] || '';
    });
    document.querySelectorAll('[data-sdk-file]').forEach(function (el) {
      el.href = asset(v, el.dataset.sdkFile);
    });
    document.querySelectorAll('[data-sdk-version]').forEach(function (el) {
      el.textContent = 'v' + v;
    });
    document.querySelectorAll('[data-registries]').forEach(function (el) {
      el.hidden = (el.dataset.registries === 'on') !== REGISTRIES;
    });
  }
  window.YDBSdk = { REGISTRIES: REGISTRIES, commands: commands, asset: asset };

  function boot() {
    paint(FALLBACK_VERSION);
    // The live version is a server setting (the admin's Releases card).
    fetch('/api/beta/release')
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (r) {
        if (r && /^[0-9A-Za-z.-]{1,40}$/.test(r.version)) paint(r.version);
      })
      .catch(function () {});
  }
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', boot);
  else boot();
})();
