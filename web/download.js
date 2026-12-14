(function () {
'use strict';

var REPO = 'Youdahe123/youdaheDB';
var RELEASES = 'https://api.github.com/repos/' + REPO + '/releases/latest';
var APP_TARGETS = [
  { suffix: '-aarch64-apple-darwin.dmg', label: 'macOS · Apple silicon', os: 'mac' },
  { suffix: '-x86_64-apple-darwin.dmg', label: 'macOS · Intel', os: 'mac' },
  { suffix: '-x86_64-unknown-linux-gnu.AppImage', label: 'Linux · x86_64', os: 'linux' },
  { suffix: '-x86_64-pc-windows-msvc.msi', label: 'Windows · x86_64', os: 'windows' }
];
var SERVER_TARGETS = [
  { suffix: '-aarch64-apple-darwin.tar.gz', label: 'macOS · Apple silicon' },
  { suffix: '-x86_64-apple-darwin.tar.gz', label: 'macOS · Intel' },
  { suffix: '-x86_64-unknown-linux-musl.tar.gz', label: 'Linux · x86_64' },
  { suffix: '-aarch64-unknown-linux-musl.tar.gz', label: 'Linux · ARM64' },
  { suffix: '-x86_64-pc-windows-msvc.zip', label: 'Windows · x86_64' }
];

function platform() {
  var name = navigator.userAgentData && navigator.userAgentData.platform
    ? navigator.userAgentData.platform
    : navigator.platform || navigator.userAgent;
  name = name.toLowerCase();
  if (/win/.test(name)) return 'windows';
  if (/mac|iphone|ipad/.test(name)) return 'mac';
  if (/linux|x11/.test(name)) return 'linux';
  return 'other';
}

function architecture() {
  if (!navigator.userAgentData || !navigator.userAgentData.getHighEntropyValues) {
    return Promise.resolve(null);
  }
  return navigator.userAgentData.getHighEntropyValues(['architecture'])
    .then(function (values) {
      return values.architecture === 'arm' ? 'aarch64' : 'x86_64';
    })
    .catch(function () { return null; });
}

function assetEnding(assets, suffix) {
  return assets.find(function (asset) { return asset.name.endsWith(suffix); });
}

function checksums(assets) {
  var hashes = new Map();
  assets.forEach(function (asset) {
    if (asset.digest && asset.digest.indexOf('sha256:') === 0) {
      hashes.set(asset.name, asset.digest.slice('sha256:'.length));
    }
  });
  var sums = assetEnding(assets, 'SHA256SUMS');
  var missing = assets.some(function (asset) {
    return asset !== sums && !hashes.has(asset.name);
  });
  if (!missing || !sums) {
    return Promise.resolve(hashes);
  }
  return fetch(sums.browser_download_url)
    .then(function (response) {
      if (!response.ok) throw new Error('checksums unavailable');
      return response.text();
    })
    .then(function (body) {
      body.split(/\r?\n/).forEach(function (line) {
        var match = line.match(/^([a-f0-9]{64})\s+\*?(.+)$/i);
        if (match && !hashes.has(match[2])) hashes.set(match[2], match[1]);
      });
      return hashes;
    })
    .catch(function () { return hashes; });
}

function element(tag, className, text) {
  var node = document.createElement(tag);
  if (className) node.className = className;
  if (text) node.textContent = text;
  return node;
}

function card(container, asset, label, hashes) {
  var item = element('article', 'download-item');
  item.appendChild(element('div', 'label', asset.name));
  item.appendChild(element('h3', '', label));
  var link = element('a', 'btn primary', 'Download');
  link.href = asset.browser_download_url;
  link.setAttribute('rel', 'noopener');
  item.appendChild(link);

  var hash = hashes.get(asset.name);
  if (hash) {
    item.appendChild(element('span', 'checksum', 'SHA-256  ' + hash));
  } else {
    var sums = element('a', 'checksum', 'View SHA256SUMS');
    sums.href = 'https://github.com/' + REPO + '/releases/latest/download/SHA256SUMS';
    sums.target = '_blank';
    sums.rel = 'noopener';
    item.appendChild(sums);
  }
  container.appendChild(item);
}

function empty(container, message) {
  container.appendChild(element('p', 'lede', message));
}

function load() {
  var status = document.getElementById('release-status');
  var appDownloads = document.getElementById('app-downloads');
  var serverDownloads = document.getElementById('server-downloads');
  var windowsNote = document.getElementById('windows-note');
  var os = platform();

  fetch(RELEASES, { headers: { Accept: 'application/vnd.github+json' } })
    .then(function (response) {
      if (response.status === 404) throw new Error('No stable release has been published yet.');
      if (!response.ok) throw new Error('Could not load the latest release.');
      return response.json();
    })
    .then(function (release) {
      return checksums(release.assets || []).then(function (hashes) {
        status.replaceChildren();
        status.appendChild(document.createTextNode('Latest release: '));
        var version = element('a', '', release.tag_name);
        version.href = release.html_url;
        version.target = '_blank';
        version.rel = 'noopener';
        status.appendChild(version);

        var appEntries = APP_TARGETS.map(function (target) {
          return { target: target, asset: assetEnding(release.assets, target.suffix) };
        }).filter(function (entry) { return entry.asset; });
        if (os === 'mac') {
          architecture().then(function (arch) {
            appEntries.sort(function (a, b) {
              return Number(b.target.suffix.indexOf(arch || 'aarch64') > -1) -
                Number(a.target.suffix.indexOf(arch || 'aarch64') > -1);
            });
            renderApps(appEntries, os, hashes, appDownloads, windowsNote);
          });
        } else {
          renderApps(appEntries, os, hashes, appDownloads, windowsNote);
        }

        var serverEntries = SERVER_TARGETS.map(function (target) {
          return { target: target, asset: assetEnding(release.assets, target.suffix) };
        }).filter(function (entry) { return entry.asset; });
        serverEntries.forEach(function (entry) {
          card(serverDownloads, entry.asset, entry.target.label, hashes);
        });
        if (!serverEntries.length) empty(serverDownloads, 'Server archives are not attached to this release.');
      });
    })
    .catch(function (error) {
      status.textContent = error.message + ' Check the release page for updates.';
      var releases = element('a', '', 'View GitHub Releases');
      releases.href = 'https://github.com/' + REPO + '/releases';
      releases.target = '_blank';
      releases.rel = 'noopener';
      status.appendChild(document.createTextNode(' '));
      status.appendChild(releases);
      empty(appDownloads, 'Installers will appear here when the first release is published.');
      empty(serverDownloads, 'Server archives will appear here when the first release is published.');
    });
}

function renderApps(entries, os, hashes, container, windowsNote) {
  var matching = entries.filter(function (entry) { return entry.target.os === os; });
  var shown = matching.length ? matching : entries;
  shown.forEach(function (entry) {
    card(container, entry.asset, entry.target.label, hashes);
  });
  if (!shown.length) empty(container, 'No desktop installer is attached to the latest release.');
  windowsNote.classList.toggle('hidden', os !== 'windows' || matching.length > 0);
}

load();
})();
