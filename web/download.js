// The public download page. Every button submits the email form to its own
// /api/download/:platform, so it works before (and without) this script.
const $ = (id) => document.getElementById(id);
// Old invite emails link here with ?code=…; nothing needs it now, so drop it
// from the address bar and history.
{
  const q = new URLSearchParams(location.search);
  if (q.has("code")) {
    q.delete("code");
    history.replaceState(null, "", location.pathname + (q.size ? "?" + q : "") + location.hash);
  }
}
const REPO = "https://github.com/Youdahe123/youdaheDB";
const LABEL = {
  "mac-arm": "Download for Mac (Apple silicon)",
  "mac-intel": "Download for Mac (Intel)",
  linux: "Download for Linux (AppImage)",
  windows: "Download for Windows (beta)",
};
const SHORT = { "mac-arm": "Mac (Apple silicon)", "mac-intel": "Intel Mac", linux: "Linux (AppImage)", windows: "Windows (beta)" };
const EXT = { linux: ".AppImage", windows: ".msi" };
const mb = (b) => (b ? (b / 1e6).toFixed(1) + " MB" : "");

// Apple silicon vs Intel can't be told apart reliably, so a Mac (or anything
// unknown) gets Apple silicon first; a Linux desktop gets the AppImage first,
// and a Windows PC the .msi once the release is known to have one.
function detect() {
  const p = (navigator.userAgentData?.platform || navigator.platform || "") + " " + navigator.userAgent;
  if (/android|cros/i.test(p)) return "mac-arm";
  if (/windows|win32|win64/i.test(p)) return "windows";
  if (/linux|x11/i.test(p)) return "linux";
  return "mac-arm";
}
const main = $("dl-main");
function lead(platform) {
  const was = main.dataset.platform;
  if (platform === was) return;
  // The detected platform takes the big button; the one it replaces moves down.
  const alt = $("dl-alts").querySelector('[data-platform="' + platform + '"]');
  alt.dataset.platform = was;
  alt.setAttribute("formaction", "/api/download/" + was);
  alt.firstChild.textContent = SHORT[was];
  alt.querySelector("[data-size]").dataset.size = was;
  main.dataset.platform = platform;
  main.setAttribute("formaction", "/api/download/" + platform);
  $("dl-main-label").textContent = LABEL[platform];
  notes(platform);
}
// The first-run help for one platform. The Mac lines stay for Linux too.
function notes(platform) {
  $("dl-help").hidden = platform === "windows";
  $("dl-linux").hidden = platform !== "linux";
  $("dl-windows").hidden = platform !== "windows";
}
const here = detect();
if (here !== "windows") lead(here);

let sizes = {};
function paintSizes() {
  const p = main.dataset.platform;
  $("dl-main-size").textContent = (EXT[p] || ".dmg") + (sizes[p] ? " · " + mb(sizes[p]) : "");
  document.querySelectorAll("[data-size]").forEach((el) => {
    const s = sizes[el.dataset.size];
    el.textContent = s ? " · " + mb(s) : "";
  });
}
paintSizes();
// Version and sizes come from the server; without them the buttons still work.
fetch("/api/beta/release")
  .then((r) => (r.ok ? r.json() : null))
  .then((r) => {
    if (!r || !/^[0-9A-Za-z.-]{1,40}$/.test(r.version)) return;
    sizes = r.sizes || { "mac-arm": r.size };
    $("dl-version").textContent = "v" + r.version + " · Mac · " + (sizes.windows ? "Windows · " : "") + "Linux";
    $("dl-all").href = REPO + "/releases/download/v" + r.version + "/SHA256SUMS";
    // Its button is hidden until a release with an .msi is current.
    if (sizes.windows) {
      $("dl-alts").querySelector('[data-platform="windows"]').hidden = false;
      if (here === "windows") lead("windows");
    }
    paintSizes();
  })
  .catch(() => {});

// The form's own submit starts the download; the page stays. The email is
// remembered in this browser for the next version. On a Mac, show how to get
// past Gatekeeper while it runs.
const EMAIL = "ydb-email";
try {
  $("email").value ||= localStorage.getItem(EMAIL) || "";
} catch {}
$("dl-form").addEventListener("submit", (e) => {
  try {
    localStorage.setItem(EMAIL, $("email").value.trim());
  } catch {}
  const platform = (e.submitter || main).dataset.platform;
  if (platform.startsWith("mac")) setTimeout(openSteps, 400);
  else notes(platform);
});
$("open-steps").onclick = openSteps;
// Install lines and their copy text come from sdk.js; read at click time.
document.querySelectorAll("[data-install-copy]").forEach((b) => {
  b.onclick = async () => {
    try {
      await navigator.clipboard.writeText(b.dataset.copy);
      b.textContent = "Copied";
    } catch {
      getSelection().selectAllChildren(b.previousElementSibling);
      b.textContent = "Press ⌘C";
    }
    setTimeout(() => (b.textContent = "Copy"), 2000);
  };
});

// The app can't warn about this itself: macOS blocks it before any of its
// code runs. So the steps show here, as the download starts.
const fixCommand = "xattr -dr com.apple.quarantine /Applications/youdaheDB.app";
function openSteps() {
  let d = $("open-dialog");
  if (!d) {
    d = document.createElement("dialog");
    d.id = "open-dialog";
    d.className = "open-dialog";
    d.setAttribute("aria-labelledby", "open-title");
    d.innerHTML =
      '<h2 id="open-title">One more step to open youdaheDB</h2>' +
      "<p>This build isn’t notarized by Apple yet, so macOS blocks the first open. You only do this once.</p>" +
      "<ol>" +
      "<li>Open the downloaded <b>.dmg</b> and drag <b>youdaheDB</b> into <b>Applications</b>.</li>" +
      "<li>In Applications, double-click <b>youdaheDB</b>. macOS says it can’t verify the app: click <b>Done</b>, not Move to Trash.</li>" +
      "<li>Open <b>System Settings → Privacy &amp; Security</b>. Scroll down to <b>Security</b>, where it says “youdaheDB was blocked to protect your Mac”, and click <b>Open Anyway</b>.</li>" +
      "<li>Click <b>Open Anyway</b> again and confirm with Touch ID or your password. youdaheDB opens, and opens normally from then on.</li>" +
      "</ol>" +
      "<p class=\"aside\">On macOS 14 Sonoma or earlier: Control-click youdaheDB in Applications, choose <b>Open</b>, then <b>Open</b> again.</p>" +
      "<p class=\"aside\">If macOS instead says <b>“youdaheDB is damaged and can’t be opened”</b>, there’s no button that gets past it. Click <b>Cancel</b>, open <b>Terminal</b>, paste this line and press Return, then open youdaheDB again:</p>" +
      '<div class="cmd"><code>' + fixCommand + '</code><button type="button" id="copy-fix">Copy</button></div>' +
      '<form method="dialog"><button class="btn primary" value="ok" autofocus>Got it</button></form>';
    document.body.append(d);
    $("copy-fix").onclick = async (e) => {
      const b = e.currentTarget;
      try {
        await navigator.clipboard.writeText(fixCommand);
        b.textContent = "Copied";
      } catch {
        getSelection().selectAllChildren(d.querySelector(".cmd code"));
        b.textContent = "Press ⌘C";
      }
      setTimeout(() => (b.textContent = "Copy"), 2000);
    };
  }
  if (!d.open) d.showModal();
}
