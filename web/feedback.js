// Feedback page. Loaded as a plain script in <head>, so the theme is set
// before paint; everything else waits for the DOM. No inline scripts.
(function () {
  try {
    var saved = localStorage.getItem("ydb-theme");
    var light = saved
      ? saved === "light"
      : matchMedia("(prefers-color-scheme: light)").matches;
    document.documentElement.className = light ? "light" : "";
  } catch (e) {}
})();

document.addEventListener("DOMContentLoaded", function () {
  var $ = function (id) {
    return document.getElementById(id);
  };

  var toggle = $("theme-toggle");
  var isLight = document.documentElement.classList.contains("light");
  function apply(light) {
    isLight = light;
    document.documentElement.classList.toggle("light", light);
    document.body.classList.toggle("light", light);
    toggle.textContent = light ? "Dark" : "Light";
    toggle.setAttribute("aria-pressed", String(light));
    window.dispatchEvent(new CustomEvent("themechange"));
  }
  apply(isLight);
  toggle.addEventListener("click", function () {
    apply(!isLight);
    try {
      localStorage.setItem("ydb-theme", isLight ? "light" : "dark");
    } catch (e) {}
  });

  var form = $("feedback");
  var error = $("error");
  function showError(message) {
    error.hidden = !message;
    error.textContent = message || "";
  }
  var from = new URLSearchParams(location.search).get("from");
  form.addEventListener("submit", async function (e) {
    e.preventDefault();
    var submit = form.querySelector("[type=submit]");
    if (submit.disabled) return;
    var values = Object.fromEntries(new FormData(form));
    if (!values.kind) return showError("Pick what kind of feedback this is.");
    if (!values.message.trim()) return showError("Write a message first.");
    if (values.email && !$("email").checkValidity())
      return showError("That email address doesn't look right.");
    showError("");
    var body = { kind: values.kind, message: values.message };
    if (values.email.trim()) body.email = values.email.trim();
    if (from) body.page = from.slice(0, 200);
    submit.disabled = true;
    try {
      var response = await fetch("/api/beta/feedback", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      var result = await response.json().catch(function () {
        return {};
      });
      if (response.status === 413)
        throw new Error("That message is too long. Please shorten it.");
      if (!response.ok || !result.ok)
        throw new Error(
          result.error || "Feedback couldn't be sent. Please try again.",
        );
      $("screen").innerHTML =
        '<div class="beta-intro"><h1 tabindex="-1">Thanks, got it.</h1><p>Your feedback went straight to the team. If you left an email, we may write back.</p></div>' +
        '<div class="fields"><div class="actions"><a href="/download.html">Back to download</a><button type="button" id="again">Send more</button></div></div>';
      $("screen").querySelector("h1").focus({ preventScroll: true });
      $("again").onclick = function () {
        location.reload();
      };
    } catch (err) {
      showError(err.message);
    } finally {
      submit.disabled = false;
    }
  });
});
