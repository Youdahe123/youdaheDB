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
    '<div class="summary"><img src="/apple-touch-icon.png" alt=""><div><strong>youdaheDB Desktop</strong><span>v0.1.0 · macOS only · Apple silicon</span></div></div><a class="btn primary" id="download" href="/api/beta/installer" download>Download for Mac <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" aria-hidden="true"><path d="M12 3v12m-5-5 5 5 5-5M4 16v4h16v-4"/></svg></a><p class="help">Open the .dmg and drag youdaheDB to Applications.<br>This early build isn’t notarized: if macOS says it’s damaged, <a href="/home.html#mac-damaged">here’s the fix</a>. Keep a backup of your data.</p><div class="actions"><a href="/console.html">Open sandbox ↗</a><a class="link" href="mailto:hello@youdahedb.dev?subject=Desktop%20beta%20feedback">Send feedback ↗</a>' +
      action("exit", "Sign out") +
      "</div>",
  );
  $("exit").onclick = reset;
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
      a.download = "youdaheDB-0.1.0-arm64.dmg";
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 60000);
    } catch (e) {
      showError(e.message);
    } finally {
      link.ariaBusy = "false";
    }
  };
}
function render() {
  if (state.step === "project") project();
  else if (state.step === "ready") ready();
  else location.replace("/access.html?next=console.html");
}
async function init() {
  try {
    state = await request("session");
    render();
  } catch (e) {
    view.innerHTML =
      '<h1>Sandbox unavailable</h1><p>We couldn’t open your beta session.</p><button class="btn primary" id="retry">Try again</button>';
    $("retry").onclick = init;
  }
}
init();
