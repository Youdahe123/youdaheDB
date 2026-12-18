import { roles, sources } from "./beta-options.mjs";

const $ = (id) => document.getElementById(id);
const view = $("screen");
const arrow =
  '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" aria-hidden="true"><path d="M4 12h15m-6-6 6 6-6 6"/></svg>';
const button = (label) =>
  '<button class="btn primary" type="submit">' + label + arrow + "</button>";
const action = (id, label) =>
  '<button type="button" id="' + id + '">' + label + "</button>";
const steps = [
  "Your project",
  "Discovery",
  "Download",
];
let state = {},
  draft = {};
function showError(message) {
  $("error").hidden = !message;
  $("error").textContent = message || "";
}
async function request(route, body) {
  const response = await fetch(
    "/api/beta/" + route,
    body === undefined
      ? { cache: "no-store" }
      : {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
        },
  );
  const result = await response.json().catch(() => ({}));
  if (!response.ok) {
    if (response.status === 401) {
      draft = {};
      state = await request("session");
      render();
    }
    throw new Error(
      result.error || "The sandbox is unavailable. Please try again.",
    );
  }
  return result;
}
function handle(form, run) {
  form.onsubmit = async (e) => {
    e.preventDefault();
    const submit = form.querySelector("[type=submit]");
    if (submit.disabled) return;
    showError("");
    const values = Object.fromEntries(new FormData(form));
    submit.disabled = true;
    try {
      await run(values);
    } catch (e) {
      showError(e.message);
    } finally {
      submit.disabled = false;
    }
  };
}
function stage(index, title, copy, contents) {
  showError("");
  $("progress").innerHTML =
    steps
      .map((_, i) => '<b class="' + (i <= index ? "done" : "") + '"></b>')
      .join("") +
    "<span>" +
    steps[index] +
    " · " +
    (index + 1) +
    " / " + steps.length + "</span>";
  view.innerHTML =
    '<div class="beta-intro"><h1 tabindex="-1">' + title + "</h1><p>" + copy + '</p></div><div class="fields">' + contents + '</div>';
  view.querySelector("h1").focus({ preventScroll: true });
}
function reset() {
  request("logout", {})
    .then((result) => {
      state = result;
      draft = {};
      render();
    })
    .catch((e) => showError(e.message));
}
function options(name, labels) {
  return (
    '<div class="options">' +
    labels
      .map(
        (label) =>
          '<label><input type="radio" name="' +
          name +
          '" value="' +
          label +
          '" required ' +
          (draft[name] === label ? "checked" : "") +
          "><span>" +
          label +
          "</span></label>",
      )
      .join("") +
    "</div>"
  );
}
function project() {
  stage(
    0,
    "What will you build?",
    "Tell us about your role and your first project with youdaheDB.",
    "<form><fieldset><legend>Which best describes you?</legend>" +
      options("role", roles) +
      '</fieldset><label for="project">What are you looking to build?</label><textarea id="project" name="project" maxlength="500" rows="3" required placeholder="A local knowledge graph for my notes…"></textarea>' +
      button("Continue") +
      '</form><div class="actions">' +
      action("exit", "Sign out") +
      "</div>",
  );
  $("project").value = draft.project || "";
  $("exit").onclick = reset;
  handle(view.querySelector("form"), (values) => {
    if (!values.project.trim())
      throw new Error("Tell us what you plan to build.");
    Object.assign(draft, values);
    discovery();
  });
}
function discovery() {
  stage(
    1,
    "One last question",
    "Where did you first hear about youdaheDB?",
    "<form><fieldset><legend>Choose one</legend>" +
      options("source", sources) +
      "</fieldset>" +
      button("Finish onboarding") +
      '</form><div class="actions">' +
      action("back", "← Back") +
      action("exit", "Sign out") +
      "</div>",
  );
  $("back").onclick = () => {
    Object.assign(
      draft,
      Object.fromEntries(new FormData(view.querySelector("form"))),
    );
    project();
  };
  $("exit").onclick = reset;
  handle(view.querySelector("form"), async (values) => {
    state = await request("complete", { ...draft, ...values });
    draft = {};
    render();
  });
}
function ready() {
  stage(
    2,
    "Welcome to the private beta.",
    "You’re one of the first people testing youdaheDB. Try a project on your Mac and let us know how it goes.",
    '<div class="summary"><img src="/apple-touch-icon.png" alt=""><div><strong>youdaheDB Desktop</strong><span id="build">macOS only · Apple silicon</span></div></div><a class="btn primary" id="download" href="/api/beta/installer" download>Download for Mac <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" aria-hidden="true"><path d="M12 3v12m-5-5 5 5 5-5M4 16v4h16v-4"/></svg></a><p class="help">Open the .dmg and drag youdaheDB to Applications.<br>This early build isn’t notarized, so macOS blocks the first open. <button type="button" class="link" id="open-steps">How to open it</button>. Keep a backup of your data.</p><div class="actions"><a href="/console.html">Open sandbox ↗</a><a class="link" href="/feedback.html?from=download">Send feedback ↗</a>' +
      action("exit", "Sign out") +
      "</div>",
  );
  $("exit").onclick = reset;
  $("open-steps").onclick = openSteps;
  // The live beta build is a server setting; show its version and size.
  let release = null;
  fetch("/api/beta/release")
    .then((r) => (r.ok ? r.json() : null))
    .then((r) => {
      if (!r || !/^[\w.-]{1,40}$/.test(r.version)) return;
      release = r;
      const mb = r.size ? " · " + (r.size / 1e6).toFixed(1) + " MB" : "";
      if ($("build")) $("build").textContent = "v" + r.version + " · macOS only · Apple silicon" + mb;
    })
    .catch(() => {});
  $("download").onclick = async (e) => {
    e.preventDefault();
    const link = e.currentTarget;
    if (link.ariaBusy === "true") return;
    link.ariaBusy = "true";
    showError("");
    try {
      const response = await fetch(link.href, { cache: "no-store" });
      if (response.status === 401) {
        state = await request("session");
        render();
        throw new Error("Please sign in again to download.");
      }
      if (!response.ok)
        throw new Error(
          "The installer is unavailable. Please try again later.",
        );
      const a = document.createElement("a");
      a.href = URL.createObjectURL(await response.blob());
      // The server names the file after the live version.
      a.download =
        response.headers.get("content-disposition")?.match(/filename="([\w.-]+)"/)?.[1] ||
        "youdaheDB-" + (release?.version || "beta") + "-arm64.dmg";
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 60000);
      openSteps();
    } catch (e) {
      showError(e.message);
    } finally {
      link.ariaBusy = "false";
    }
  };
}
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
      "<p>This beta isn’t notarized by Apple yet, so macOS blocks the first open. You only do this once.</p>" +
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
function render() {
  if (state.step === "project") project();
  else if (state.step === "ready") ready();
  else location.replace("/access.html?next=console.html");
}
// An invite email links to /download.html?code=YDB-…: sign in with it here,
// and drop it from the address bar first so it isn't kept in history.
const linkCode = new URLSearchParams(location.search).get("code");
if (linkCode) {
  const params = new URLSearchParams(location.search);
  params.delete("code");
  history.replaceState(
    null,
    "",
    location.pathname + (params.size ? "?" + params : "") + location.hash,
  );
}
async function init() {
  try {
    if (linkCode) {
      try {
        state = await request("code", { code: linkCode });
      } catch {
        // Show the error beside the code form on the sign-in page.
        location.replace(
          "/access.html?next=console.html&code=" + encodeURIComponent(linkCode),
        );
        return;
      }
    } else state = await request("session");
    render();
  } catch (e) {
    view.innerHTML =
      '<h1>Sandbox unavailable</h1><p>We couldn’t open your beta session.</p><button class="btn primary" id="retry">Try again</button>';
    $("retry").onclick = init;
  }
}
init();
