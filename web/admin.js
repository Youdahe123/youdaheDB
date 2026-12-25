// Beta admin console. Plain DOM, no libraries. Every value from the server is
// rendered as text (textContent / text nodes), never parsed as HTML.
"use strict";
(() => {
  const $ = (id) => document.getElementById(id);
  const SVGNS = "http://www.w3.org/2000/svg";
  const VIEWS = ["overview", "people", "downloads", "feedback", "activity", "traffic"];
  // Cloudflare numbers are cached for 5 minutes on the server; poll no faster.
  const SLOW = { traffic: 300000, traffic7: 300000 };
  const REFRESH = 30000;

  // ── DOM builders ──
  function build(el, props, kids) {
    for (const [k, v] of Object.entries(props || {})) {
      if (v == null || v === false) continue;
      if (k === "class") el.setAttribute("class", v);
      else if (k === "text") el.textContent = String(v);
      else if (k.startsWith("on") && typeof v === "function") el.addEventListener(k.slice(2), v);
      else el.setAttribute(k, v === true ? "" : String(v));
    }
    for (const kid of kids.flat(Infinity)) {
      if (kid == null || kid === false) continue;
      el.append(kid instanceof Node ? kid : document.createTextNode(String(kid)));
    }
    return el;
  }
  const h = (tag, props, ...kids) => build(document.createElement(tag), props, kids);
  const s = (tag, props, ...kids) => build(document.createElementNS(SVGNS, tag), props, kids);
  const fill = (el, ...kids) => {
    el.replaceChildren();
    return build(el, null, kids);
  };

  // ── formatting ──
  const nowS = () => Date.now() / 1000 + st.skew;
  const n = (v) => (v == null ? "—" : Number(v).toLocaleString("en-US"));
  const pct = (r) => (r == null ? "—" : (r * 100).toFixed(r > 0 && r < 0.1 ? 1 : 0) + "%");
  const compact = (v) =>
    v >= 1e6 ? +(v / 1e6).toFixed(1) + "M" : v >= 1e4 ? +(v / 1e3).toFixed(0) + "k" : v >= 1e3 ? +(v / 1e3).toFixed(1) + "k" : String(v);
  function bytes(b) {
    if (b == null) return "—";
    const u = ["B", "KB", "MB", "GB", "TB"];
    let i = 0;
    while (b >= 1000 && i < u.length - 1) (b /= 1000), i++;
    return (b >= 100 || !i ? Math.round(b) : b.toFixed(1)) + " " + u[i];
  }
  const signed = (v) => (v > 0 ? "+" : v < 0 ? "−" : "±") + Math.abs(v);
  const stamp = (t) =>
    t == null
      ? "—"
      : new Date(t * 1000).toLocaleString("en-US", {
          month: "short",
          day: "numeric",
          hour: "2-digit",
          minute: "2-digit",
          hour12: false,
        });
  const clock = (ms) =>
    new Date(ms).toLocaleTimeString("en-US", { hour12: false });
  function ago(t) {
    if (t == null) return "—";
    const d = Math.max(0, nowS() - t);
    if (d < 60) return "just now";
    if (d < 3600) return Math.floor(d / 60) + " min ago";
    if (d < 86400) return Math.floor(d / 3600) + " h ago";
    if (d < 86400 * 45) return Math.floor(d / 86400) + " d ago";
    return stamp(t);
  }
  const day = (iso) =>
    new Date(iso + "T00:00:00Z").toLocaleDateString("en-US", {
      month: "short",
      day: "numeric",
      timeZone: "UTC",
    });
  function left(seconds) {
    if (seconds <= 0) return "expired";
    const hrs = Math.floor(seconds / 3600),
      min = Math.floor((seconds % 3600) / 60);
    return (hrs ? hrs + " h " : "") + min + " min";
  }

  const EVENT = {
    code_signin: "Signed in with code",
    code_fail: "Code rejected",
    email_start: "Asked for an email code",
    email_verify: "Signed in by email",
    survey_complete: "Finished the survey",
    installer_download: "Downloaded the installer",
    download: "Public download",
    feedback: "Sent feedback",
    logout: "Signed out",
    admin_login: "Admin signed in",
    admin_login_fail: "Admin sign-in failed",
    admin_logout: "Admin signed out",
    admin_revoke: "Code revoked",
    admin_restore: "Code restored",
    admin_feedback: "Feedback triaged",
    admin_release: "Released to beta",
  };
  const USER_TYPES = Object.keys(EVENT).filter((t) => !t.startsWith("admin_")).join(",");
  const level = (t) =>
    t === "code_fail" || t === "admin_login_fail" ? "WARN" : t.startsWith("admin_") ? "ADMIN" : "INFO";
  const tone = (t) =>
    t === "code_signin" || t === "email_verify"
      ? "t1"
      : t === "survey_complete"
        ? "t2"
        : t === "installer_download" || t === "download"
          ? "t3"
          : level(t) === "WARN"
            ? "tw"
            : "";
  const STATUS = ["invited", "clicked", "surveyed", "downloaded", "active"];
  const statusPill = {
    invited: "hollow",
    clicked: "info",
    surveyed: "s2",
    downloaded: "s3",
    active: "good",
  };
  const statusHelp = {
    invited: "Has a code, hasn't signed in",
    clicked: "Signed in, survey not done",
    surveyed: "Survey done, no download yet",
    downloaded: "Downloaded the installer",
    active: "Downloaded, then came back this week",
  };
  const pill = (text, cls = "", title) => h("span", { class: "pill " + cls, title }, text);

  // ── state ──
  const st = {
    view: "overview",
    member: null,
    data: {},
    errors: {},
    seq: {},
    updated: 0,
    failed: false,
    expires: 0,
    skew: 0,
    q: {},
    people: { filter: "all", sort: { key: "lastSeen", dir: -1 } },
    wl: { filter: "all", sort: { key: "joined", dir: -1 }, open: false },
    dl: { days: 30, sort: { key: "date", dir: -1 } },
    fb: { kind: "", status: "" },
    ev: { group: "all", rows: [], more: false, key: "" },
    tr: { days: 7, sel: null },
    rel: { sel: null, allowPre: false },
    fetched: {},
    timer: 0,
  };

  // ── API ──
  class Http extends Error {
    constructor(status, message) {
      super(message);
      this.status = status;
    }
  }
  async function api(path, body) {
    let r;
    try {
      r = await fetch("/api/admin/" + path, {
        method: body ? "POST" : "GET",
        headers: body ? { "Content-Type": "application/json" } : {},
        body: body ? JSON.stringify(body) : undefined,
        credentials: "same-origin",
        cache: "no-store",
      });
    } catch {
      throw new Http(0, "Can't reach the server. Check the connection and retry.");
    }
    let data = null;
    try {
      data = await r.json();
    } catch {}
    if (r.status === 401 && path !== "login") {
      if (!document.body.classList.contains("out")) signedOut("Your session ended. Sign in again.");
      throw new Http(401, data?.error || "Please sign in.");
    }
    if (!r.ok) throw new Http(r.status, data?.error || "Request failed (" + r.status + ").");
    return data;
  }

  const sources = {
    overview: () => api("overview"),
    timeseries: () => api("timeseries?days=30"),
    latest: () => api("events?limit=8&type=" + USER_TYPES + ",admin_release"),
    releases: () => api("releases"),
    people: () => api("people"),
    waitlist: () => api("waitlist"),
    downloads: () => api("downloads?days=" + st.dl.days),
    feedback: () => api("feedback"),
    events: () => api("events?limit=100" + (groupTypes() ? "&type=" + groupTypes() : "")),
    traffic: () => api("traffic?days=" + st.tr.days),
    traffic7: () => api("traffic?days=7"),
  };
  const needs = {
    overview: ["releases", "overview", "timeseries", "latest", "traffic7"],
    people: ["overview", "people"],
    downloads: ["overview", "downloads"],
    feedback: ["overview", "feedback"],
    activity: ["overview", "events"],
    traffic: ["overview", "traffic"],
  };

  // The old waitlist (Supabase) loads only while its disclosure is open.
  const need = (view) => (view === "people" && st.wl.open ? [...needs.people, "waitlist"] : needs[view]);
  async function load(view = st.view, keys = need(view), force = false) {
    if (document.body.classList.contains("out")) return;
    if (!force)
      keys = keys.filter((k) => !(SLOW[k] && st.data[k] && Date.now() - (st.fetched[k] || 0) < SLOW[k]));
    if (keys.some((k) => !st.data[k])) keepFocus(() => render(view));
    $("refresh").disabled = true;
    let failed = false;
    await Promise.all(
      keys.map(async (key) => {
        const seq = (st.seq[key] = (st.seq[key] || 0) + 1);
        try {
          const data = await sources[key]();
          if (seq !== st.seq[key]) return;
          if (key === "events") mergeEvents(data);
          st.data[key] = data;
          st.fetched[key] = Date.now();
          delete st.errors[key];
        } catch (e) {
          if (seq !== st.seq[key] || e.status === 401) return;
          st.errors[key] = e.message;
          failed = true;
        }
      }),
    );
    if (document.body.classList.contains("out")) return;
    $("refresh").disabled = false;
    st.updated = Date.now();
    st.failed = failed;
    stampUpdated();
    keepFocus(() => {
      renderSide();
      render(st.view);
    });
    if (st.member && st.view === "people") renderDrawer();
  }
  // Re-rendering replaces nodes; put keyboard focus back on the same control.
  function keepFocus(fn) {
    const a = document.activeElement;
    const key = a?.closest?.("[data-fk]")?.dataset.fk;
    const id = !key && a?.id && a !== document.body ? a.id : null;
    fn();
    if (!a || document.contains(a)) return;
    const next = key
      ? document.querySelector('[data-fk="' + CSS.escape(key) + '"]')
      : id && document.getElementById(id);
    next?.focus({ preventScroll: true });
  }
  function stampUpdated() {
    const t = st.updated ? "updated " + clock(st.updated) : "";
    $("updated").textContent = t + (st.failed ? " · last refresh failed" : "");
    $("st-upd").textContent = t;
    $("st-auto").textContent =
      document.visibilityState !== "visible" ? "auto-refresh paused" : st.view === "traffic" ? "auto-refresh 5 min" : "auto-refresh 30 s";
    const rest = st.expires - nowS();
    $("st-session").textContent = st.expires ? "session " + left(rest) : "";
    if (st.expires && rest <= 0) signedOut("Your session expired. Sign in again.");
  }

  // ── session ──
  function signedOut(message = "") {
    // No session: show the password form here. The access-code box on
    // /access.html signs in too and comes back.
    document.body.classList.add("out");
    clearInterval(st.timer);
    st.data = {};
    st.errors = {};
    st.expires = 0;
    for (const id of ["act", "side", "dash", "searchbox"]) $(id).hidden = true;
    $("drawer").hidden = true;
    $("login").hidden = false;
    $("login-err").textContent = message;
    $("crumb").textContent = "— beta · sign in";
    $("st-session").textContent = "";
    $("st-upd").textContent = "";
    $("st-auto").textContent = "";
    $("token").focus();
  }
  function signedIn(session) {
    st.expires = session.expires;
    st.skew = session.now ? session.now - Date.now() / 1000 : 0;
    document.body.classList.remove("out");
    for (const id of ["act", "side", "dash", "searchbox"]) $(id).hidden = false;
    $("login").hidden = true;
    clearInterval(st.timer);
    st.timer = setInterval(() => {
      stampUpdated();
      if (document.visibilityState === "visible") load();
    }, REFRESH);
    route();
  }
  $("login-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const token = $("token").value.trim();
    if (!token) {
      $("login-err").textContent = "Enter the admin password first.";
      return;
    }
    $("login-btn").disabled = true;
    $("login-err").textContent = "";
    try {
      await api("login", { token });
      $("token").value = "";
      signedIn(await api("session"));
    } catch (err) {
      $("login-err").textContent = err.message;
      $("token").select();
    } finally {
      $("login-btn").disabled = false;
    }
  });
  $("logout").addEventListener("click", async () => {
    try {
      await api("logout", {});
    } catch {}
    signedOut("Signed out.");
  });

  // ── routing ──
  function parse() {
    const [v, m] = location.hash.slice(1).split("/");
    if (v === "releases") return { view: "overview", member: null, release: true };
    // The waitlist tab became the "Old waitlist" section of People.
    if (v === "waitlist") return { view: "people", member: null, waitlist: true };
    let member = null;
    try {
      member = m ? decodeURIComponent(m) : null;
    } catch {}
    return { view: VIEWS.includes(v) ? v : "overview", member: v === "people" ? member : null };
  }
  function route() {
    if (document.body.classList.contains("out")) return;
    const { view, member, release, waitlist } = parse();
    if (waitlist) {
      st.wl.open = true;
      $("oldwl").open = true;
      history.replaceState(null, "", "#people");
    }
    const changed = view !== st.view || !st.routed;
    st.routed = true;
    st.view = view;
    for (const b of document.querySelectorAll("[role=tab]")) {
      const on = b.dataset.view === view;
      b.setAttribute("aria-selected", on);
      b.tabIndex = on ? 0 : -1;
    }
    for (const a of document.querySelectorAll(".act a"))
      a.classList.toggle("on", a.dataset.view === view), a.toggleAttribute("aria-current", a.dataset.view === view);
    for (const v of document.querySelectorAll(".view")) v.classList.toggle("on", v.id === "v-" + view);
    $("crumb").textContent = "— beta · " + view;
    $("crumb-view").textContent = view;
    document.title = view[0].toUpperCase() + view.slice(1) + " · Admin · youdaheDB beta";
    $("search").value = st.q[view] || "";
    $("search").placeholder =
      view === "overview" ? "Find a person" : view === "activity" ? "Filter loaded events" : view === "traffic" ? "Filter countries and paths" : view === "downloads" ? "Filter versions, countries and releases" : "Filter " + view;
    const was = st.member;
    st.member = member;
    if (member) renderDrawer();
    else if (was) closeDrawer();
    renderSide();
    if (changed) load(view);
    else render(view);
    if (waitlist) requestAnimationFrame(() => $("oldwl").scrollIntoView({ block: "start" }));
    if (release)
      requestAnimationFrame(() => {
        $("rel-card").scrollIntoView({ block: "start" });
        $("rel-card").focus({ preventScroll: true });
      });
  }
  window.addEventListener("hashchange", route);
  const go = (hash) => {
    if (location.hash !== hash) location.hash = hash;
  };

  // tabs: arrow keys move between them
  $("tabs").addEventListener("click", (e) => {
    const b = e.target.closest("[role=tab]");
    if (b) go("#" + b.dataset.view);
  });
  $("tabs").addEventListener("keydown", (e) => {
    const i = VIEWS.indexOf(st.view);
    const j =
      e.key === "ArrowRight" ? (i + 1) % VIEWS.length : e.key === "ArrowLeft" ? (i + VIEWS.length - 1) % VIEWS.length : e.key === "Home" ? 0 : e.key === "End" ? VIEWS.length - 1 : -1;
    if (j < 0) return;
    e.preventDefault();
    go("#" + VIEWS[j]);
    $("t-" + VIEWS[j]).focus();
  });
  $("refresh").addEventListener("click", () => load(st.view, need(st.view), true));
  for (const g of document.querySelectorAll(".grp"))
    g.addEventListener("click", () =>
      g.setAttribute("aria-expanded", g.getAttribute("aria-expanded") === "false"),
    );
  document.addEventListener("visibilitychange", () => {
    stampUpdated();
    if (document.visibilityState === "visible" && !document.body.classList.contains("out") && Date.now() - st.updated > REFRESH)
      load();
  });
  document.addEventListener("keydown", (e) => {
    if (document.body.classList.contains("out")) return;
    const typing = /^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement?.tagName);
    if ((e.key === "k" && (e.metaKey || e.ctrlKey)) || (e.key === "/" && !typing)) {
      e.preventDefault();
      $("search").focus();
      $("search").select();
    } else if (e.key === "Escape") {
      if (document.activeElement === $("search") && $("search").value) {
        $("search").value = "";
        $("search").dispatchEvent(new Event("input"));
      } else if (st.member) go("#people");
    } else if (e.key === "r" && !typing && !e.metaKey && !e.ctrlKey && !e.altKey) load(st.view, need(st.view), true);
  });
  $("search").addEventListener("input", () => {
    const v = $("search").value.slice(0, 100);
    if (st.view === "overview" && v) {
      st.q.people = v;
      go("#people");
      return;
    }
    st.q[st.view] = v;
    render(st.view);
  });
  const matches = (q, ...fields) => {
    if (!q) return true;
    const needle = q.trim().toLowerCase();
    return fields.some((f) => f != null && String(f).toLowerCase().includes(needle));
  };

  // ── shared states ──
  function skeleton(lines = 6, block = false) {
    return h(
      "div",
      { "aria-busy": "true", "aria-label": "Loading" },
      block ? h("div", { class: "sk sk-block" }) : null,
      Array.from({ length: lines }, (_, i) => {
        const el = h("div", { class: "sk sk-line" });
        el.style.width = 40 + ((i * 37) % 50) + "%";
        return el;
      }),
    );
  }
  function failure(message, retry = () => load()) {
    return h(
      "div",
      { class: "stbox err", role: "alert" },
      h("h3", null, h("i", { "aria-hidden": "true" }), "Couldn't load this"),
      h("p", { text: message }),
      h("button", { type: "button", class: "btn", onclick: retry }, "Retry"),
    );
  }
  const empty = (text) => h("p", { class: "empty", text });
  // Data, a stale-data note, a failure or a skeleton, in that order.
  function state(key, host, draw, lines) {
    if (st.data[key]) return draw(st.data[key]);
    if (st.errors[key]) return fill(host, failure(st.errors[key]));
    fill(host, skeleton(lines));
  }

  // ── tooltip ──
  const tip = $("tip");
  function showTip(kids, x, y) {
    fill(tip, kids);
    tip.style.display = "block";
    const w = tip.offsetWidth,
      ht = tip.offsetHeight;
    tip.style.left = Math.max(6, Math.min(innerWidth - w - 6, x + 14)) + "px";
    tip.style.top = Math.max(6, Math.min(innerHeight - ht - 6, y - ht - 10)) + "px";
  }
  const hideTip = () => (tip.style.display = "none");

  // ── charts ──
  function nice(max) {
    if (!(max > 0)) return { top: 4, step: 1 };
    for (const m of [1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000, 2000, 5000, 10000]) {
      if (Math.ceil(max / m) <= 4) return { top: Math.ceil(max / m) * m, step: m };
    }
    const m = Math.pow(10, Math.ceil(Math.log10(max / 4)));
    return { top: Math.ceil(max / m) * m, step: m };
  }
  // A focusable plot: hover or arrow keys move a cursor over its items; the
  // cursor shows a tooltip and reads the same text to screen readers.
  function plot({ label, items, draw, describe, axis = "x", onEnter }) {
    const live = h("p", { class: "sr", "aria-live": "polite" });
    const box = h("div", {
      class: "plot",
      tabindex: 0,
      role: "group",
      "data-fk": "plot:" + label,
      "aria-label":
        label +
        (axis === "x" ? ". Use the left and right arrow keys to read each day." : axis === "map" ? ". Use the arrow keys to read each country, Enter to select it." : ". Use the arrow keys to read each step."),
    });
    let cursor = -1,
      geom = null;
    function redraw() {
      const width = Math.max(240, Math.floor(box.clientWidth || box.parentElement?.clientWidth || 600));
      if (box._w === width && box.firstChild) return;
      box._w = width;
      const svg = s("svg", { "aria-hidden": "true", focusable: "false" });
      geom = draw(svg, width, (i, e) => move(i, e));
      fill(box, svg);
      if (cursor >= 0) mark(cursor);
    }
    function mark(i) {
      geom?.highlight(i);
    }
    function move(i, e) {
      cursor = i;
      mark(i);
      const { lines, text } = describe(i);
      const r = box.getBoundingClientRect();
      const at = geom.at(i);
      showTip(lines, e?.clientX ?? r.left + at.x, e?.clientY ?? r.top + at.y);
      if (!e) live.textContent = text;
    }
    box.addEventListener("mouseleave", () => {
      if (document.activeElement !== box) (cursor = -1), geom?.highlight(-1);
      hideTip();
    });
    box.addEventListener("focus", () => move(cursor >= 0 ? cursor : axis === "map" ? 0 : items - 1));
    box.addEventListener("blur", () => {
      cursor = -1;
      geom?.highlight(-1);
      hideTip();
    });
    box.addEventListener("keydown", (e) => {
      const fwd = axis === "y" ? "ArrowDown" : "ArrowRight",
        back = axis === "y" ? "ArrowUp" : "ArrowLeft";
      if (axis === "map" && (e.key === "ArrowDown" || e.key === "ArrowUp")) {
        e.preventDefault();
        return move(e.key === "ArrowDown" ? Math.min(items - 1, cursor + 1) : Math.max(0, cursor - 1));
      }
      const j =
        e.key === fwd ? Math.min(items - 1, cursor + 1) : e.key === back ? Math.max(0, cursor - 1) : e.key === "Home" ? 0 : e.key === "End" ? items - 1 : null;
      if ((e.key === "Enter" || e.key === " ") && onEnter && cursor >= 0) {
        e.preventDefault();
        return onEnter(cursor);
      }
      if (j == null) return;
      e.preventDefault();
      move(j);
    });
    const ro = new ResizeObserver(() => (box.isConnected ? redraw() : ro.disconnect()));
    ro.observe(box);
    requestAnimationFrame(redraw);
    return [box, live];
  }
  function tableFallback(caption, head, rows, note) {
    return h(
      "details",
      { class: "fallback" },
      h("summary", null, "Show as table"),
      h(
        "div",
        { class: "tw" },
        h(
          "table",
          { class: "results" },
          h("caption", { class: "sr", text: caption }),
          h("thead", null, h("tr", null, head.map((c, i) => h("th", { scope: "col", class: i ? "num" : null }, c)))),
          h(
            "tbody",
            null,
            rows.length
              ? rows.map((r) => h("tr", null, r.map((c, i) => (i ? h("td", { class: "num" }, c) : h("th", { scope: "row" }, c)))))
              : h("tr", null, h("td", { colspan: head.length }, "No rows.")),
          ),
        ),
      ),
      note ? h("p", { class: "sr", text: note }) : null,
    );
  }
  const legend = (series) =>
    h(
      "div",
      { class: "legend", "aria-hidden": "true" },
      series.map((x) => h("span", null, h("i", { class: "k" + x.key }), x.name)),
    );

  // Stacked daily bars, or a stacked cumulative area.
  function stackChart({ label, days, series, mode = "bars", emptyText, unit = "", fmt = (v) => v }) {
    const nDays = days.length;
    const totals = days.map((_, i) =>
      mode === "lines" ? Math.max(0, ...series.map((x) => x.values[i])) : series.reduce((a, x) => a + x.values[i], 0),
    );
    const H = 150,
      T = 8,
      B = 20,
      L = 30,
      R = 8;
    const [box, live] = plot({
      label,
      items: nDays,
      draw(svg, W, onMove) {
        const { top, step } = nice(Math.max(0, ...totals));
        const band = (W - L - R) / nDays;
        const y = (v) => T + (H - T - B) * (1 - v / top);
        const cx = (i) => L + band * (i + 0.5);
        svg.setAttribute("viewBox", "0 0 " + W + " " + H);
        svg.setAttribute("height", H);
        for (let v = 0; v <= top; v += step) {
          svg.append(s("line", { class: v ? "grid" : "base", x1: L, x2: W - R, y1: y(v), y2: y(v) }));
          svg.append(s("text", { class: "ax y", x: L - 6, y: y(v) + 3.5 }, compact(v)));
        }
        const every = nDays <= 10 ? (band >= 46 ? 1 : 2) : 7;
        for (let i = nDays - 1; i >= 0; i -= every) {
          const x = Math.min(W - R - 18, Math.max(L + 18, cx(i)));
          svg.append(s("text", { class: "ax", x, y: H - 5, "text-anchor": "middle" }, day(days[i])));
        }
        const hov = s("rect", { class: "hov", y: T, height: H - T - B, width: band, x: L, visibility: "hidden" });
        svg.append(hov);
        if (mode === "bars") {
          const bw = Math.max(2, Math.min(18, band * 0.62));
          days.forEach((_, i) => {
            let acc = 0;
            for (const x of series) {
              const v = x.values[i];
              if (!v) continue;
              svg.append(
                s("rect", { class: "s" + x.key, x: cx(i) - bw / 2, width: bw, y: y(acc + v), height: Math.max(1, y(acc) - y(acc + v)) }),
              );
              acc += v;
            }
          });
        } else if (mode === "lines") {
          const pts = (p) => p.map(([a, b]) => a.toFixed(1) + "," + b.toFixed(1)).join(" ");
          series.forEach((x, k) => {
            const line = x.values.map((v, i) => [cx(i), y(v)]);
            if (!k) svg.append(s("polygon", { class: "a" + x.key, points: pts([...line, [cx(nDays - 1), y(0)], [cx(0), y(0)]]) }));
            svg.append(s("polyline", { class: "ln l" + x.key, points: pts(line) }));
          });
        } else {
          const base = new Array(nDays).fill(0);
          for (const x of series) {
            const topPts = x.values.map((v, i) => [cx(i), y(base[i] + v)]);
            const botPts = base.map((b, i) => [cx(i), y(b)]).reverse();
            const pts = (p) => p.map(([a, b]) => a.toFixed(1) + "," + b.toFixed(1)).join(" ");
            svg.append(s("polygon", { class: "a" + x.key, points: pts([...topPts, ...botPts]) }));
            svg.append(s("polyline", { class: "ln l" + x.key, points: pts(topPts) }));
            x.values.forEach((v, i) => (base[i] += v));
          }
        }
        if (!totals.some(Boolean))
          svg.append(s("text", { class: "empty-t", x: (L + W - R) / 2, y: (T + H - B) / 2 }, emptyText));
        days.forEach((_, i) => {
          const hit = s("rect", { class: "hit", x: L + band * i, y: T, width: band, height: H - T - B });
          hit.addEventListener("mousemove", (e) => onMove(i, e));
          svg.append(hit);
        });
        return {
          highlight: (i) => {
            hov.setAttribute("visibility", i < 0 ? "hidden" : "visible");
            if (i >= 0) hov.setAttribute("x", L + band * i);
          },
          at: (i) => ({ x: cx(i), y: y(totals[i]) }),
        };
      },
      describe(i) {
        const parts = series.filter((x) => x.values[i]).map((x) => fmt(x.values[i]) + " " + x.name.toLowerCase());
        return {
          lines: [
            h("b", null, day(days[i])),
            ...series.map((x) => h("div", null, h("i", { class: "k" + x.key }), x.name + "  " + fmt(x.values[i]))),
            mode === "lines" ? null : h("div", null, "Total  " + totals[i] + unit),
          ],
          text: day(days[i]) + ": " + (parts.length ? parts.join(", ") : "none") + (mode === "lines" ? "." : ". Total " + totals[i] + unit + "."),
        };
      },
    });
    return [legend(series), box, live];
  }

  function sparkline(values) {
    const max = Math.max(1, ...values);
    const pts = values.map((v, i) => [(i / Math.max(1, values.length - 1)) * 100, 28 - (v / max) * 25]);
    const line = pts.map(([x, y]) => x.toFixed(2) + "," + y.toFixed(2)).join(" ");
    return s(
      "svg",
      { viewBox: "0 0 100 30", preserveAspectRatio: "none", "aria-hidden": "true" },
      s("polygon", { class: "spark-a", points: "0,30 " + line + " 100,30" }),
      s("polyline", { class: "spark", points: line, "vector-effect": "non-scaling-stroke" }),
    );
  }

  function funnelChart(funnel) {
    const counts = funnel.map((f) => f.count ?? 0);
    const max = Math.max(1, ...counts);
    const rowH = 30;
    const H = funnel.length * rowH + 4;
    const [box, live] = plot({
      label: "Beta funnel: " + funnel.map((f) => f.label + " " + n(f.count)).join(", "),
      items: funnel.length,
      axis: "y",
      draw(svg, W, onMove) {
        svg.setAttribute("viewBox", "0 0 " + W + " " + H);
        svg.setAttribute("height", H);
        const x0 = 110,
          x1 = W - 96;
        const hov = s("rect", { class: "hov", x: 0, width: W, height: rowH, y: 0, visibility: "hidden" });
        svg.append(hov);
        funnel.forEach((f, i) => {
          const y = i * rowH + 2;
          svg.append(s("text", { class: "fun-l", x: 0, y: y + 19 }, f.label));
          svg.append(s("rect", { class: "fun-t", x: x0, y: y + 9, width: Math.max(0, x1 - x0), height: 12 }));
          if (f.count)
            svg.append(s("rect", { class: "fun-b", x: x0, y: y + 9, width: Math.max(2, ((x1 - x0) * f.count) / max), height: 12 }));
          svg.append(s("text", { class: "fun-v", x: W - 50, y: y + 19 }, n(f.count)));
          svg.append(s("text", { class: "fun-r", x: W, y: y + 19 }, i && !f.separate ? pct(f.rate) : ""));
          const hit = s("rect", { class: "hit", x: 0, y, width: W, height: rowH });
          hit.addEventListener("mousemove", (e) => onMove(i, e));
          svg.append(hit);
        });
        return {
          highlight: (i) => {
            hov.setAttribute("visibility", i < 0 ? "hidden" : "visible");
            if (i >= 0) hov.setAttribute("y", i * rowH + 2);
          },
          at: (i) => ({ x: x0 + ((x1 - x0) * (funnel[i].count ?? 0)) / max, y: i * rowH + 10 }),
        };
      },
      describe(i) {
        const f = funnel[i];
        const lines = [h("b", null, f.label + "  " + n(f.count))];
        let text = f.label + ": " + n(f.count);
        if (f.separate) lines.push(h("div", null, "Anonymous, not part of the invite funnel"));
        if (i && f.rate != null) {
          lines.push(h("div", null, pct(f.rate) + " of " + funnel[i - 1].label.toLowerCase()));
          text += ", " + pct(f.rate) + " of " + funnel[i - 1].label.toLowerCase();
        }
        if (i > 1 && !f.separate && funnel[1].count)
          lines.push(h("div", null, pct((f.count ?? 0) / funnel[1].count) + " of invited"));
        if (f.count == null) lines.push(h("div", null, "Supabase unavailable"));
        return { lines, text };
      },
    });
    return [box, live];
  }

  // ── overview ──
  function seriesOf(ts) {
    const ev = ts.events || {};
    const z = ts.days.map(() => 0);
    const sum = (...types) => z.map((_, i) => types.reduce((a, t) => a + (ev[t]?.[i] || 0), 0));
    return {
      signins: sum("code_signin", "email_verify"),
      surveys: sum("survey_complete"),
      downloads: sum("installer_download"),
      public: sum("download"),
      feedback: sum("feedback"),
      other: sum("email_start", "feedback", "logout"),
      fails: sum("code_fail"),
    };
  }
  function renderOverview() {
    renderRelease();
    const o = st.data.overview,
      ts = st.data.timeseries;
    // KPIs
    if (o) {
      const k = o.kpi;
      const sr = ts ? seriesOf(ts) : null;
      const week = (x) => [signed(x.last) + " this week", h("em", null, " · " + signed(x.prev) + " prev")];
      const tiles = [
        ["Invited", n(k.invited.value), week(k.invited), h("div", { class: "sub" }, o.codes.revoked + " revoked")],
        ["Public downloads", n(k.publicDownloads.value), week(k.publicDownloads), sr ? sparkline(sr.public) : null, "#downloads"],
        ["Signed in", n(k.signedIn.value), week(k.signedIn), sr ? sparkline(sr.signins) : null],
        ["Downloaded", n(k.downloaded.value), week(k.downloaded), sr ? sparkline(sr.downloads) : null],
        ["Active 7 d", n(k.active7.value), signed(k.active7.value - k.active7.prev) + " vs prev 7 d", h("div", { class: "sub" }, n(o.active.live) + " live now")],
        ["Feedback new", n(k.feedbackNew.value), [signed(k.feedbackNew.last) + " received", h("em", null, " · " + signed(k.feedbackNew.prev) + " prev")], sr ? sparkline(sr.feedback) : null],
        ...trafficTiles(),
      ];
      fill(
        $("kpis"),
        tiles.map(([label, value, delta, extra, href]) =>
          h(
            href ? "a" : "div",
            { class: href ? "kpi go" : "kpi", href, title: href ? "Open the Downloads view" : null },
            h("h2", null, label, h("b", null, value)),
            h("div", { class: "d" }, delta),
            extra,
          ),
        ),
      );
    } else if (st.errors.overview) fill($("kpis"), failure(st.errors.overview));
    else fill($("kpis"), Array.from({ length: 8 }, () => h("div", { class: "kpi" }, h("div", { class: "sk sk-line" }), h("div", { class: "sk sk-line" }))));

    // Funnel + health
    state("overview", $("funnel"), (o) => {
      $("funnel-meta").textContent = "count · % of previous step";
      fill(
        $("funnel"),
        h(
          "figure",
          { class: "fig" },
          funnelChart(o.funnel),
          tableFallback("Beta funnel", ["Step", "People", "Of previous"], o.funnel.map((f, i) => [f.label, n(f.count), i && !f.separate ? pct(f.rate) : "—"])),
          h(
            "div",
            { class: "kv" },
            h("span", null, "Click rate · signed in ÷ invited"),
            h("b", null, pct(o.rates.click)),
            h("span", null, "Survey rate · survey done ÷ signed in"),
            h("b", null, pct(o.rates.survey)),
            h("span", null, "Download rate · downloaded ÷ survey done"),
            h("b", null, pct(o.rates.download)),
            h("span", null, "Invited ÷ waitlist"),
            h("b", null, pct(o.funnel[1].rate)),
          ),
          o.waitlistAvailable ? null : h("p", { class: "empty" }, "The waitlist count needs Supabase, which didn't answer. The other steps are current."),
        ),
      );
    });
    state("overview", $("health"), (o) => {
      const base = Math.max(1, o.funnel[1].count);
      const row = (label, value, frac, cls) => [
        h("span", null, label),
        h("b", { class: cls }, value),
        frac == null ? null : meter(frac),
      ];
      fill(
        $("health"),
        h(
          "div",
          { class: "kv" },
          h("span", { class: "note" }, "Share of the " + n(o.funnel[1].count) + " invited"),
          h("b"),
          row("Active in the last 24 h", n(o.active.d1), o.active.d1 / base),
          row("Active in the last 7 d", n(o.active.d7), o.active.d7 / base),
          row("Active in the last 30 d", n(o.active.d30), o.active.d30 / base),
          row("Signed-in sessions open now", n(o.active.live)),
          row(
            "Rejected codes, last 24 h",
            o.codeFails24h.count ? n(o.codeFails24h.count) + " from " + n(o.codeFails24h.sources) + " IP" + (o.codeFails24h.sources === 1 ? "" : "s") : "0",
            null,
            o.codeFails24h.count >= 10 ? "warn" : null,
          ),
        ),
        h("div", { class: "section-h" }, "Feedback by kind · " + n(o.feedback.total) + " total"),
        h(
          "div",
          { class: "kv" },
          Object.entries(o.feedback.byKind).map(([kind, c]) => row(kind[0].toUpperCase() + kind.slice(1), n(c), o.feedback.total ? c / o.feedback.total : 0)),
        ),
      );
    });

    // Charts
    state("timeseries", $("ev-chart"), (ts) => {
      const sr = seriesOf(ts);
      const series = [
        { name: "Sign-ins", key: "1", values: sr.signins },
        { name: "Surveys", key: "2", values: sr.surveys },
        { name: "Downloads", key: "3", values: sr.downloads },
        { name: "Other", key: "4", values: sr.other },
        { name: "Rejected codes", key: "w", values: sr.fails },
      ];
      const rows = ts.days
        .map((d, i) => [day(d), ...series.map((x) => x.values[i])])
        .filter((r) => r.slice(1).some(Boolean))
        .reverse();
      fill(
        $("ev-chart"),
        h(
          "figure",
          { class: "fig" },
          stackChart({
            label: "Events per day for the last 30 days, stacked by type",
            days: ts.days,
            series,
            emptyText: "No beta events in the last 30 days",
            unit: " events",
          }),
          tableFallback("Events per day", ["Day (UTC)", ...series.map((x) => x.name)], rows, "Days with no events are left out."),
        ),
      );
    }, 2);
    state("timeseries", $("wl-chart"), (ts) => {
      const w = ts.signups;
      if (!w) {
        fill($("wl-chart"), failure("The waitlist lives in Supabase, which didn't answer. Retry in a moment."));
        return;
      }
      const totals = Object.entries(w.bySource).map(([src, v]) => [src, v.reduce((a, b) => a + b, 0) + (w.beforeBySource[src] || 0)]);
      for (const [src, c] of Object.entries(w.beforeBySource)) if (!w.bySource[src]) totals.push([src, c]);
      totals.sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]));
      const top = totals.slice(0, 3).map(([src]) => src);
      const daily = (src) => w.bySource[src] || ts.days.map(() => 0);
      const cum = (vals, start) => {
        let acc = start;
        return vals.map((v) => (acc += v));
      };
      const series = top.map((src, i) => ({ name: src, key: String(i + 1), values: cum(daily(src), w.beforeBySource[src] || 0) }));
      const rest = totals.slice(3).map(([src]) => src);
      if (rest.length)
        series.push({
          name: "Other sources",
          key: "4",
          values: cum(
            ts.days.map((_, i) => rest.reduce((a, src) => a + (daily(src)[i] || 0), 0)),
            rest.reduce((a, src) => a + (w.beforeBySource[src] || 0), 0),
          ),
        });
      const total = ts.days.map((_, i) => series.reduce((a, x) => a + x.values[i], 0));
      const joined = ts.days.map((_, i) => Object.values(w.bySource).reduce((a, v) => a + v[i], 0));
      $("wl-meta").textContent = n(w.total) + " total · " + signed(joined.reduce((a, b) => a + b, 0)) + " in 30 d";
      fill(
        $("wl-chart"),
        h(
          "figure",
          { class: "fig" },
          stackChart({
            label: "Waitlist size over the last 30 days, stacked by source",
            days: ts.days,
            series,
            mode: "area",
            emptyText: "Nobody on the waitlist yet",
            unit: " on the list",
          }),
          tableFallback(
            "Waitlist growth",
            ["Day (UTC)", "Joined", "On the list"],
            ts.days.map((d, i) => [day(d), joined[i], total[i]]).filter((r) => r[1]).reverse(),
            "Only days with new signups are listed.",
          ),
        ),
      );
    }, 2);
    state("timeseries", $("dl-chart"), (ts) => {
      const d = ts.downloads || {};
      const zero = ts.days.map(() => 0);
      const series = [
        { name: "Mac (Apple silicon)", key: "1", values: d["mac-arm"] || zero },
        { name: "Mac (Intel)", key: "2", values: d["mac-intel"] || zero },
        { name: "Linux", key: "3", values: d.linux || zero },
        { name: "Windows", key: "5", values: d.windows || zero },
      ];
      const total = series.reduce((a, x) => a + x.values.reduce((p, q) => p + q, 0), 0);
      $("dl-meta").textContent = n(total) + " in 30 d · UTC";
      fill(
        $("dl-chart"),
        h(
          "figure",
          { class: "fig" },
          stackChart({
            label: "Public downloads per day for the last 30 days, stacked by platform",
            days: ts.days,
            series,
            emptyText: "No public downloads in the last 30 days",
            unit: " downloads",
          }),
          tableFallback(
            "Public downloads per day",
            ["Day (UTC)", ...series.map((x) => x.name)],
            ts.days.map((day_, i) => [day(day_), ...series.map((x) => x.values[i])]).filter((r) => r.slice(1).some(Boolean)).reverse(),
            "Days with no downloads are left out.",
          ),
        ),
      );
    }, 2);
    state("overview", $("dl-where"), (o) => {
      const dl = o.downloads;
      const names = (() => {
        try {
          return new Intl.DisplayNames(["en"], { type: "region" });
        } catch {
          return null;
        }
      })();
      const nameOf = (code) => {
        try {
          return names?.of(code) || code;
        } catch {
          return code;
        }
      };
      const share = (c) => (dl.total ? c / dl.total : 0);
      const row = (label, c) => [h("span", null, label), h("b", null, n(c) + " · " + pct(share(c))), meter(share(c))];
      if (!dl.total) return fill($("dl-where"), empty("No public downloads yet. They appear here as people use the download page."));
      fill(
        $("dl-where"),
        h(
          "div",
          { class: "kv" },
          row("Mac (Apple silicon)", dl.byPlatform["mac-arm"] ?? 0),
          row("Mac (Intel)", dl.byPlatform["mac-intel"] ?? 0),
          row("Linux (AppImage)", dl.byPlatform.linux ?? 0),
          row("Windows", dl.byPlatform.windows ?? 0),
        ),
        h("div", { class: "section-h" }, "By country · " + n(dl.byCountry.length) + (dl.byCountry.length === 1 ? " country" : " countries")),
        h(
          "div",
          { class: "kv" },
          dl.byCountry.slice(0, 12).map((c) => row(nameOf(c.code) + " · " + c.code, c.n)),
          dl.byCountry.length > 12 ? row("Other countries", dl.byCountry.slice(12).reduce((a, c) => a + c.n, 0)) : null,
          dl.unknownCountry ? row("Unknown", dl.unknownCountry) : null,
        ),
      );
    });
    state("latest", $("latest"), (ev) => fill($("latest"), ev.rows.length ? ev.rows.map(logLine) : empty("No activity yet. Events appear here as people use their codes.")), 4);
  }
  function meter(frac) {
    const i = h("i");
    i.style.width = Math.round(Math.max(0, Math.min(1, frac)) * 100) + "%";
    return h("div", { class: "meter", "aria-hidden": "true" }, i);
  }
  function logLine(e) {
    const who = e.email || (e.member ? e.member : e.type.startsWith("admin_") ? "admin" : "anonymous");
    return h(
      "div",
      { class: "ln-r" },
      h("span", { class: "ts", title: new Date(e.at * 1000).toISOString() }, stamp(e.at)),
      h("span", { class: "ty " + level(e.type) }, e.type),
      h("span", { class: "who" }, who),
      h("span", { class: "src" }, (EVENT[e.type] || e.type) + (e.detail ? " — " + e.detail : "")),
    );
  }

  // ── sortable table ──
  function table({ caption, cols, rows, sort, onSort, onOpen, selected, rowLabel }) {
    const sorted = [...rows].sort((a, b) => {
      const col = cols.find((c) => c.key === sort.key);
      const va = col.sort ? col.sort(a) : a[col.key],
        vb = col.sort ? col.sort(b) : b[col.key];
      if (va == null && vb == null) return 0;
      if (va == null) return 1;
      if (vb == null) return -1;
      return (typeof va === "string" ? va.localeCompare(vb) : va - vb) * sort.dir;
    });
    return h(
      "div",
      { class: "tw" },
      h(
        "table",
        { class: "flows" },
        h("caption", { class: "sr", text: caption }),
        h(
          "thead",
          null,
          h(
            "tr",
            null,
            cols.map((c) =>
              h(
                "th",
                { scope: "col", class: c.num ? "num" : null, "aria-sort": sort.key === c.key ? (sort.dir > 0 ? "ascending" : "descending") : null },
                h(
                  "button",
                  { type: "button", "data-fk": "sort:" + caption + ":" + c.key, onclick: () => onSort(c.key) },
                  c.label,
                  h("span", { class: "ar", "aria-hidden": "true" }, sort.key === c.key ? (sort.dir > 0 ? "▴" : "▾") : ""),
                ),
              ),
            ),
          ),
        ),
        h(
          "tbody",
          null,
          sorted.map((r) => {
            const tr = h(
              "tr",
              onOpen
                ? {
                    class: "row" + (selected && selected === r.member ? " sel" : ""),
                    tabindex: 0,
                    "aria-label": rowLabel?.(r),
                    "data-member": r.member,
                    "data-fk": "row:" + r.member,
                    onclick: () => onOpen(r),
                    onkeydown: (e) => {
                      if (e.key === "Enter" || e.key === " ") {
                        e.preventDefault();
                        onOpen(r);
                      }
                    },
                  }
                : null,
              cols.map((c) => h("td", { class: c.cls || (c.num ? "num" : null) }, c.cell ? c.cell(r) : r[c.key] ?? "—")),
            );
            return tr;
          }),
        ),
      ),
    );
  }
  const toggleSort = (state, key, firstDir = -1) => {
    state.sort = state.sort.key === key ? { key, dir: -state.sort.dir } : { key, dir: firstDir };
  };
  function chips(host, options, current, onPick) {
    fill(
      host,
      options.map(([value, label, count]) =>
        h(
          "button",
          { type: "button", class: "chip", "data-fk": "chip:" + host.id + ":" + value, "aria-pressed": String(value === current), onclick: () => onPick(value) },
          label,
          count == null ? null : h("span", { class: "n" }, count),
        ),
      ),
    );
  }

  // ── people ──
  function renderPeople() {
    if (st.wl.open) renderWaitlist();
    const body = $("people-body");
    state("people", body, (d) => {
      const q = st.q.people || "";
      const f = st.people.filter;
      const count = (fn) => d.rows.filter(fn).length;
      chips(
        $("people-chips"),
        [
          ["all", "All", d.rows.length],
          ...STATUS.map((x) => [x, x[0].toUpperCase() + x.slice(1), count((r) => r.status === x)]),
          ["revoked", "Revoked", count((r) => r.code === "revoked")],
        ],
        f,
        (v) => {
          st.people.filter = v;
          renderPeople();
        },
      );
      const rows = d.rows.filter(
        (r) =>
          (f === "all" || (f === "revoked" ? r.code === "revoked" : r.status === f)) &&
          matches(q, r.email, r.status, r.survey?.role, r.survey?.source, r.survey?.project),
      );
      $("people-meta").textContent = rows.length + " of " + d.rows.length + " invited";
      if (!d.rows.length)
        return fill(body, empty("Nobody has a code yet. Issue codes with the sender script, then they show up here."));
      if (!rows.length) return fill(body, empty("No one matches this filter."));
      fill(
        body,
        table({
          caption: "Invited people. Select a row to see their timeline.",
          rows,
          sort: st.people.sort,
          selected: st.member,
          onSort: (k) => {
            toggleSort(st.people, k, k === "email" || k === "role" || k === "source" ? 1 : -1);
            renderPeople();
          },
          onOpen: (r) => go("#people/" + encodeURIComponent(r.member)),
          rowLabel: (r) => r.email + ", " + r.status + ". Open details.",
          cols: [
            { key: "email", label: "Email" },
            { key: "status", label: "Status", sort: (r) => STATUS.indexOf(r.status), cell: (r) => pill(r.status, statusPill[r.status], statusHelp[r.status]) },
            { key: "invited", label: "Invited", cls: "dim", cell: (r) => stamp(r.invited) },
            { key: "firstSignin", label: "First sign-in", cls: "dim", cell: (r) => stamp(r.firstSignin) },
            { key: "lastSeen", label: "Last seen", cell: (r) => h("span", { title: stamp(r.lastSeen) }, ago(r.lastSeen)) },
            { key: "role", label: "Role", sort: (r) => r.survey?.role, cell: (r) => r.survey?.role ?? "—" },
            { key: "source", label: "Source", sort: (r) => r.survey?.source, cell: (r) => r.survey?.source ?? "—" },
            { key: "downloads", label: "Downloads", num: true },
            { key: "feedback", label: "Feedback", num: true },
            { key: "code", label: "Code", cell: (r) => (r.code === "revoked" ? pill("revoked", "crit") : pill("valid", "good")) },
          ],
        }),
      );
    });
  }

  // ── drawer ──
  let opener = null;
  async function renderDrawer() {
    const d = $("drawer");
    const member = st.member;
    if (d.hidden) {
      opener = document.activeElement;
      d.hidden = false;
      d.focus();
    }
    const p = st.data.people?.rows.find((r) => r.member === member);
    const bodyEl = $("d-body");
    $("d-title").textContent = "Person";
    if (!p) {
      $("d-state").textContent = "";
      if (st.data.people) fill(bodyEl, empty("No invited person with that id."));
      else if (st.errors.people) fill(bodyEl, failure(st.errors.people));
      else fill(bodyEl, skeleton(8));
      return;
    }
    for (const tr of document.querySelectorAll("tr.row")) tr.classList.toggle("sel", tr.dataset.member === member);
    $("d-state").textContent = p.status;
    const key = "person:" + member;
    if (!d._key || d._key !== key || !d._events) {
      d._key = key;
      d._events = null;
      d._err = null;
      d._confirm = null;
    }
    draw();
    try {
      const ev = await api("events?limit=200&member=" + encodeURIComponent(member));
      if (st.member !== member) return;
      d._events = ev.rows;
      d._err = null;
    } catch (e) {
      if (st.member !== member || e.status === 401) return;
      d._err = e.message;
    }
    draw();

    function draw() {
      keepFocus(paint);
    }
    function paint() {
      const p = st.data.people?.rows.find((r) => r.member === member);
      if (!p || st.member !== member) return;
      const kv = (label, value) => [h("span", null, label), h("b", null, value)];
      const revoked = p.code === "revoked";
      const confirm = d._confirm;
      fill(
        bodyEl,
        h(
          "div",
          { class: "who-h" },
          h("h3", { id: "d-name" }, p.email),
          h("div", { class: "role" }, p.member),
        ),
        h(
          "div",
          { class: "kv" },
          h("span", null, "Status"),
          h("b", null, pill(p.status, statusPill[p.status], statusHelp[p.status])),
          h("span", null, "Access code"),
          h("b", null, revoked ? pill("revoked", "crit") : pill("valid", "good")),
          kv("Invited", stamp(p.invited)),
          kv("First sign-in", stamp(p.firstSignin)),
          kv("Last seen", ago(p.lastSeen)),
          kv("Downloads", n(p.downloads)),
          kv("Feedback sent", n(p.feedback)),
          kv("Rejected code tries", n(p.fails)),
        ),
        h("div", { class: "section-h" }, "Survey"),
        p.survey
          ? [
              h("div", { class: "kv" }, kv("Role", p.survey.role), kv("Found us via", p.survey.source), kv("Answered", stamp(p.survey.at))),
              h("div", { class: "quote" }, p.survey.project),
            ]
          : empty("Not answered yet."),
        h("div", { class: "section-h" }, "Timeline"),
        d._err
          ? failure(d._err, () => renderDrawer())
          : !d._events
            ? skeleton(4)
            : d._events.length
              ? h(
                  "ol",
                  { class: "tl", "aria-label": "Events, newest first" },
                  [...d._events]
                    .sort((a, b) => b.at - a.at || b.id - a.id)
                    .map((e) =>
                      h(
                        "li",
                        { class: tone(e.type) },
                        h("i", { "aria-hidden": "true" }),
                        h("div", null, h("b", null, EVENT[e.type] || e.type), e.detail ? " · " + e.detail : "", h("span", null, stamp(e.at) + " · " + ago(e.at))),
                      ),
                    ),
                )
              : empty("No events recorded for this person yet."),
        confirm
          ? h(
              "div",
              { class: "prop", role: "alertdialog", "aria-labelledby": "c-t", "aria-describedby": "c-b" },
              h("div", { class: "ph" }, h("b", { id: "c-t" }, revoked ? "Restore access code" : "Revoke access code"), h("span", { class: "state" }, confirm.busy ? "working" : "confirm")),
              h(
                "div",
                { class: "pb", id: "c-b" },
                revoked
                  ? p.email + " can sign in with their code again."
                  : p.email + " can no longer sign in with their code, and any open session ends now. You can restore it later.",
                confirm.error ? h("div", { class: "err-t", role: "alert" }, confirm.error) : null,
              ),
              h(
                "div",
                { class: "pf" },
                h("button", { type: "button", class: revoked ? "btn pri" : "btn danger", id: "c-yes", disabled: confirm.busy, onclick: act }, revoked ? "Restore code" : "Revoke code"),
                h("button", { type: "button", class: "btn", disabled: confirm.busy, onclick: () => ((d._confirm = null), draw(), $("c-ask")?.focus()) }, "Cancel"),
              ),
            )
          : h(
              "div",
              { class: "actions" },
              h(
                "button",
                { type: "button", class: revoked ? "btn" : "btn danger", id: "c-ask", onclick: () => ((d._confirm = {}), draw(), $("c-yes")?.focus()) },
                revoked ? "Restore access code…" : "Revoke access code…",
              ),
            ),
      );
    }
    async function act() {
      const p = st.data.people?.rows.find((r) => r.member === member);
      d._confirm = { busy: true };
      draw();
      try {
        await api(p.code === "revoked" ? "codes/restore" : "codes/revoke", { member });
        d._confirm = null;
        d._events = null;
        await load("people", ["overview", "people"]);
      } catch (e) {
        if (e.status === 401) return;
        d._confirm = { error: e.message };
        draw();
      }
    }
  }
  function closeDrawer() {
    const d = $("drawer");
    if (d.hidden) return;
    d.hidden = true;
    d._key = null;
    hideTip();
    for (const tr of document.querySelectorAll("tr.row.sel")) tr.classList.remove("sel");
    const back = opener && document.contains(opener) ? opener : document.querySelector("tr.row");
    back?.focus();
    opener = null;
  }
  $("d-close").addEventListener("click", () => go("#people"));

  // ── old waitlist (under People) ──
  $("oldwl").addEventListener("toggle", () => {
    st.wl.open = $("oldwl").open;
    if (st.wl.open && st.view === "people") {
      if (st.data.waitlist) renderWaitlist();
      load("people", ["waitlist"]);
    }
  });
  function renderWaitlist() {
    const body = $("wl-body");
    state("waitlist", body, (d) => {
      const f = st.wl.filter;
      const q = st.q.people || "";
      const count = (fn) => d.rows.filter(fn).length;
      const pick = {
        all: () => true,
        invited: (r) => r.invited,
        waiting: (r) => !r.invited,
        late: (r) => !r.beforeCutoff,
      };
      chips(
        $("wl-chips"),
        [
          ["all", "All", d.total],
          ["invited", "Invited", d.invited],
          ["waiting", "Not invited", d.total - d.invited],
          ["late", "After cutoff", d.total - d.beforeCutoff],
        ],
        f,
        (v) => {
          st.wl.filter = v;
          renderWaitlist();
        },
      );
      const rows = d.rows.filter((r) => pick[f](r) && matches(q, r.email, r.source));
      $("wl-count").textContent = rows.length + " of " + d.total;
      // Sources pane
      const pending = count((r) => r.beforeCutoff && !r.invited);
      $("src-meta").textContent = d.bySource.length + " sources";
      fill(
        $("wl-sources"),
        h(
          "div",
          { class: "kv" },
          h("span", null, "On the waitlist"),
          h("b", null, n(d.total)),
          h("span", null, "Joined before the cutoff"),
          h("b", null, n(d.beforeCutoff)),
          h("span", null, "Invited"),
          h("b", null, n(d.invited)),
          h("span", null, "In the cohort, not invited"),
          h("b", { class: pending ? "warn" : null }, n(pending)),
          h("span", null, "Cutoff"),
          h("b", null, stamp(d.cutoff)),
        ),
        h("div", { class: "section-h" }, "By source"),
        d.bySource.length
          ? h(
              "div",
              { class: "kv" },
              d.bySource.map((x) => [
                h("span", null, x.source),
                h("b", { title: x.invited + " invited" }, n(x.n) + " · " + Math.round((x.n / d.total) * 100) + "%"),
                meter(x.n / d.total),
              ]),
            )
          : empty("No sources yet."),
      );
      if (!d.rows.length) return fill(body, empty("The waitlist is empty."));
      if (!rows.length) return fill(body, empty("No one matches this filter."));
      fill(
        body,
        table({
          caption: "Waitlist",
          rows,
          sort: st.wl.sort,
          onSort: (k) => {
            toggleSort(st.wl, k, k === "email" || k === "source" ? 1 : -1);
            renderWaitlist();
          },
          cols: [
            { key: "email", label: "Email" },
            { key: "source", label: "Source", cls: "dim" },
            { key: "joined", label: "Joined", cell: (r) => stamp(r.joined) },
            { key: "invited", label: "Invited", sort: (r) => +r.invited, cell: (r) => (r.invited ? pill("invited", "good") : pill("not invited", "hollow")) },
            { key: "beforeCutoff", label: "Cohort", sort: (r) => +r.beforeCutoff, cell: (r) => (r.beforeCutoff ? "before cutoff" : pill("after cutoff", "warn")) },
          ],
        }),
      );
    });
  }

  // ── downloads ──
  const PLATFORM = { "mac-arm": "Mac (Apple silicon)", "mac-intel": "Mac (Intel)", linux: "Linux (AppImage)", windows: "Windows", other: "Other" };
  const PKEY = { "mac-arm": "1", "mac-intel": "2", linux: "3", windows: "5", other: "4" };
  // "+12 · +8% vs prev 7 d", or plain words when there's nothing to compare.
  const change = (w, span) =>
    w.prev
      ? [signed(w.change), h("em", null, " · " + signed(Math.round((w.change / w.prev) * 100)) + "% vs prev " + span)]
      : [signed(w.change), h("em", null, " · none the " + span + " before")];
  function renderDownloads() {
    const body = $("dl-body");
    chips(
      $("dl-range"),
      [7, 30, 90].map((d) => [d, d + " d"]),
      st.dl.days,
      (v) => {
        if (v === st.dl.days) return;
        st.dl.days = v;
        delete st.data.downloads;
        delete st.errors.downloads;
        load("downloads", ["downloads"], true);
      },
    );
    $("dl-view-meta").textContent = "";
    state("downloads", body, (d) => drawDownloads(body, d), 8);
  }
  function drawDownloads(body, d) {
    const T = d.totals,
      X = d.external || {};
    const span = d.days + " d";
    const q = st.q.downloads || "";
    const per = (v, days) => (v / days).toFixed(v / days < 10 ? 1 : 0) + " a day";
    const sub = (text) => h("div", { class: "sub" }, h("span", { class: "el", title: text || null }, text));
    const na = (src, what) => (src?.pending ? "stats not available yet" : src?.reason ? "unavailable" : what);
    const gh = X.github,
      npm = X.npm,
      pypi = X.pypi;
    const windowTotal = d.series.days.map((_, i) => Object.values(d.series.byPlatform).reduce((a, v) => a + v[i], 0));
    $("dl-view-meta").textContent = n(d.window.total) + " in " + span + " · UTC";
    const tiles = [
      ["Downloads, all time", n(T.allTime.value), T.allTime.since ? ["since ", h("em", null, stamp(T.allTime.since))] : "none yet", sparkline(windowTotal)],
      ["Last 30 d", n(T.d30.value), change(T.d30, "30 d"), sub(per(T.d30.value, 30))],
      ["Last 7 d", n(T.d7.value), change(T.d7, "7 d"), sub(per(T.d7.value, 7))],
      ["Last 24 h", n(T.d1.value), change(T.d1, "24 h"), sub(d.recent[0] ? "last one " + ago(d.recent[0].at) : "none yet")],
      [
        "App downloads, GitHub",
        gh?.available ? n(gh.app) : "—",
        gh?.available ? [n(gh.total) + " all files"] : na(gh),
        sub(gh?.available ? ".dmg, .AppImage, .msi · " + n(gh.releaseCount) + " releases" : gh?.reason || ""),
      ],
      [
        "pip installs, 30 d",
        pypi?.available ? n(pypi.lastMonth) : "—",
        pypi?.available ? [n(pypi.lastWeek) + " in 7 d", h("em", null, " · " + n(pypi.lastDay) + " today")] : na(pypi),
        sub(pypi?.available ? "pypistats.org" : pypi?.pending ? "PyPI counts after a day or two" : pypi?.reason || ""),
      ],
      [
        "npm installs, 30 d",
        npm?.available ? n(npm.lastMonth) : "—",
        npm?.available ? [n(npm.lastWeek) + " in 7 d"] : na(npm),
        sub(npm?.available ? "api.npmjs.org" : npm?.pending ? "npm counts after a day or two" : npm?.reason || ""),
      ],
    ];
    const series = [...Object.keys(PLATFORM)]
      .filter((p) => d.series.byPlatform[p])
      .map((p) => ({ name: PLATFORM[p], key: PKEY[p], values: d.series.byPlatform[p] }));
    const share = (rows, label, count) =>
      rows.length
        ? h(
            "div",
            { class: "kv" },
            rows.map((r) => [
              h("span", null, label(r)),
              h("b", null, n(r[count]) + " · " + pct(r.share)),
              meter(r.share),
            ]),
          )
        : empty("No downloads in the last " + span + ".");
    const versions = d.byVersion.filter((v) => matches(q, v.version));
    const countries = d.byCountry.filter((c) => matches(q, c.name, c.code));
    const releases = gh?.available ? gh.releases.filter((r) => matches(q, r.tag)) : [];
    const recent = d.recent.filter((r) => matches(q, r.platform, PLATFORM[r.platform], r.version, r.country, r.countryName));
    const pane = (id, title, meta, ...kids) =>
      h("section", { class: "pane", "aria-labelledby": id }, h("div", { class: "pane-h" }, h("span", { class: "lbl", id }, title), h("span", null, meta)), kids);
    fill(
      body,
      h("div", { class: "kpis k7" }, tiles.map(([label, value, delta, extra]) => h("div", { class: "kpi" }, h("h2", null, label, h("b", null, value)), h("div", { class: "d" }, delta), extra))),
      h(
        "section",
        { class: "panel", "aria-labelledby": "h-dlday" },
        h("div", { class: "pane-h" }, h("span", { class: "lbl", id: "h-dlday" }, "Downloads per day"), h("span", null, "by platform · last " + span + " · UTC")),
        h(
          "figure",
          { class: "fig" },
          stackChart({
            label: "Site downloads per day for the last " + span + ", stacked by platform",
            days: d.series.days,
            series,
            emptyText: "No downloads in the last " + span,
            unit: " downloads",
          }),
          tableFallback(
            "Site downloads per day",
            ["Day (UTC)", ...series.map((x) => x.name)],
            d.series.days.map((x, i) => [day(x), ...series.map((s_) => s_.values[i])]).filter((r) => r.slice(1).some(Boolean)).reverse(),
            "Days with no downloads are left out.",
          ),
        ),
      ),
      h(
        "div",
        { class: "grid3" },
        pane("h-dlp", "Platform", n(d.window.total) + " · " + span, d.window.total ? share(d.byPlatform, (r) => PLATFORM[r.platform], "count") : empty("No downloads in the last " + span + ".")),
        pane("h-dlv", "Version", d.byVersion.length + (d.byVersion.length === 1 ? " version" : " versions"), versions.length || !d.byVersion.length ? share(versions, (r) => (r.version === "unknown" ? "Unknown" : "v" + r.version), "count") : empty("No version matches the filter.")),
        pane(
          "h-dlc",
          "Top countries",
          n(d.window.countries) + (d.window.countries === 1 ? " country" : " countries"),
          countries.length || !d.byCountry.length
            ? share(countries, (r) => (r.code ? r.name + " · " + r.code : r.other ? r.name + " · " + r.countries : r.name), "count")
            : empty("No country matches the filter."),
        ),
      ),
      h(
        "section",
        { class: "panel", "aria-labelledby": "h-ghr" },
        h(
          "div",
          { class: "pane-h" },
          h("span", { class: "lbl", id: "h-ghr" }, "Releases on GitHub"),
          h("span", null, gh?.available ? "asset downloads · last " + Math.min(10, gh.releaseCount) + " releases · checked " + ago(gh.fetchedAt) : "asset downloads"),
        ),
        !gh?.available
          ? notYet("GitHub release numbers aren't available", gh?.reason || "Not loaded.")
          : !gh.releases.length
            ? empty("No releases on GitHub yet.")
            : !releases.length
              ? empty("No release matches the filter.")
              : table({
                  caption: "Download counts per GitHub release. App: .dmg, .AppImage and .msi. Server: .tar.gz and .zip. SDK: .whl and .tgz. Checksums and docs aren't counted.",
                  rows: releases,
                  sort: st.dl.sort,
                  onSort: (k) => {
                    toggleSort(st.dl, k, k === "tag" ? 1 : -1);
                    render("downloads");
                  },
                  cols: [
                    { key: "tag", label: "Release", cell: (r) => (r.url ? link(r.url, r.tag) : r.tag) },
                    { key: "date", label: "Published", cls: "dim", sort: (r) => Date.parse(r.date) || 0, cell: (r) => (r.date ? stamp(Date.parse(r.date) / 1000) : "—") },
                    { key: "app", label: "App", num: true, cell: (r) => n(r.app) },
                    { key: "server", label: "Server", num: true, cell: (r) => n(r.server) },
                    { key: "sdk", label: "SDK files", num: true, cell: (r) => n(r.sdk) },
                    { key: "total", label: "Total", num: true, cell: (r) => n(r.total) },
                  ],
                }),
      ),
      h(
        "section",
        { class: "panel", "aria-labelledby": "h-dlr" },
        h("div", { class: "ptabs" }, h("b", { id: "h-dlr" }, "Recent downloads"), h("span", { class: "sp" }), h("span", { class: "meta" }, "last " + d.recent.length + " · anonymous")),
        h(
          "div",
          { class: "logs" },
          !d.recent.length
            ? empty("No downloads yet. They appear here as people use the download page.")
            : !recent.length
              ? empty("No download matches the filter.")
              : recent.map((r) =>
                  h(
                    "div",
                    { class: "ln-r" },
                    h("span", { class: "ts", title: new Date(r.at * 1000).toISOString() }, stamp(r.at)),
                    h("span", { class: "ty" }, "download"),
                    h("span", { class: "who" }, PLATFORM[r.platform]),
                    h("span", { class: "src" }, (r.version ? "v" + r.version : "unknown version") + " · " + (r.country ? r.countryName + " (" + r.country + ")" : "unknown country")),
                  ),
                ),
        ),
      ),
    );
  }
  // A calm "not yet / unavailable" box, not an error: the rest still works.
  function notYet(title, text) {
    return h("div", { class: "stbox" }, h("h3", null, h("i", { "aria-hidden": "true" }), title), h("p", { text }));
  }

  // ── feedback ──
  const kindPill = { bug: "crit", idea: "info", praise: "good", other: "" };
  function renderFeedback() {
    const body = $("fb-body");
    state("feedback", body, (d) => {
      const { kind, status } = st.fb;
      const q = st.q.feedback || "";
      const by = (fn) => d.rows.filter(fn).length;
      chips(
        $("fb-kind"),
        [["", "All kinds", d.rows.length], ...["bug", "idea", "praise", "other"].map((k) => [k, k[0].toUpperCase() + k.slice(1), by((r) => r.kind === k)])],
        kind,
        (v) => ((st.fb.kind = v), renderFeedback()),
      );
      chips(
        $("fb-status"),
        [["", "Any status", null], ...["new", "seen", "done"].map((x) => [x, x[0].toUpperCase() + x.slice(1), by((r) => r.status === x)])],
        status,
        (v) => ((st.fb.status = v), renderFeedback()),
      );
      const rows = d.rows.filter(
        (r) => (!kind || r.kind === kind) && (!status || r.status === status) && matches(q, r.email, r.message, r.page, r.kind),
      );
      $("fb-meta").textContent = rows.length + " of " + d.rows.length;
      if (!d.rows.length) return fill(body, empty("No feedback yet. The form lives at /feedback.html and in the app."));
      if (!rows.length) return fill(body, empty("Nothing matches these filters."));
      fill(
        body,
        h(
          "ul",
          { class: "inbox" },
          rows.map((r) =>
            h(
              "li",
              { class: "fb st-" + r.status },
              h(
                "div",
                { class: "fh" },
                pill(r.kind, kindPill[r.kind]),
                pill(r.status, r.status === "new" ? "info" : r.status === "done" ? "good" : "hollow"),
                h("span", { class: "from" }, r.email || "anonymous"),
                r.page ? h("span", null, "on " + r.page) : null,
                h("span", { title: stamp(r.created) }, ago(r.created)),
              ),
              h("p", null, r.message),
              h(
                "div",
                { class: "btnrow" },
                ["seen", "done", "new"]
                  .filter((x) => x !== r.status)
                  .map((x) =>
                    h("button", { type: "button", class: "btn sm", "data-fk": "fb:" + r.id + ":" + x, onclick: () => triage(r, x) }, "Mark " + x),
                  ),
                r._err ? h("span", { class: "err-t", role: "alert" }, r._err) : null,
              ),
            ),
          ),
        ),
      );
    });
  }
  async function triage(row, status) {
    const was = row.status;
    row.status = status;
    row._err = null;
    renderFeedback();
    try {
      await api("feedback/status", { id: row.id, status });
      load("feedback", ["overview"]);
    } catch (e) {
      if (e.status === 401) return;
      row.status = was;
      row._err = e.message;
      renderFeedback();
    }
  }

  // ── activity ──
  const GROUPS = [
    ["all", "All", ""],
    ["signin", "Sign-ins", "code_signin,email_verify,email_start"],
    ["fail", "Rejected", "code_fail,admin_login_fail"],
    ["survey", "Surveys", "survey_complete"],
    ["download", "Downloads", "installer_download,download"],
    ["feedback", "Feedback", "feedback"],
    ["logout", "Sign-outs", "logout"],
    ["admin", "Admin", "admin"],
  ];
  const groupTypes = () => GROUPS.find((g) => g[0] === st.ev.group)[2];
  function mergeEvents(page) {
    const ev = st.ev;
    if (ev.key !== st.ev.group) {
      ev.key = st.ev.group;
      ev.rows = page.rows;
      ev.more = page.more;
      return;
    }
    const top = ev.rows[0];
    const fresh = top ? page.rows.filter((r) => r.at > top.at || (r.at === top.at && r.id > top.id)) : page.rows;
    // A gap between the new page and what's shown: start over.
    if (fresh.length === page.rows.length && ev.rows.length) {
      ev.rows = page.rows;
      ev.more = page.more;
    } else ev.rows = [...fresh, ...ev.rows];
  }
  function renderActivity() {
    const body = $("ev-body");
    chips(
      $("ev-chips"),
      GROUPS.map(([k, label]) => [k, label, null]),
      st.ev.group,
      (v) => {
        st.ev.group = v;
        st.ev.key = "";
        st.ev.rows = [];
        delete st.data.events;
        load("activity", ["events"]);
      },
    );
    state("events", body, () => {
      const q = st.q.activity || "";
      const rows = st.ev.rows.filter((e) => matches(q, e.email, e.member, e.type, e.detail, EVENT[e.type]));
      if (!st.ev.rows.length) return fill(body, empty(st.ev.group === "all" ? "No events yet." : "No events of this type yet."));
      fill(
        body,
        h("div", { class: "logs", role: "log", "aria-label": "Beta events, newest first" }, rows.length ? rows.map(logLine) : empty("Nothing loaded matches the filter.")),
        st.ev.more
          ? h(
              "div",
              { class: "more" },
              h("button", { type: "button", class: "btn", onclick: older }, "Load older events"),
            )
          : h("p", { class: "empty" }, "That's the beginning of the log."),
      );
    }, 10);
  }
  async function older(e) {
    const btn = e.currentTarget;
    btn.disabled = true;
    const tail = st.ev.rows.at(-1);
    const last = tail ? tail.at + "." + tail.id : "";
    const group = st.ev.group;
    try {
      const page = await api("events?limit=100&before=" + last + (groupTypes() ? "&type=" + groupTypes() : ""));
      if (group !== st.ev.group) return;
      st.ev.rows = [...st.ev.rows, ...page.rows];
      st.ev.more = page.more;
      renderActivity();
    } catch (err) {
      if (err.status === 401) return;
      btn.disabled = false;
      btn.textContent = "Couldn't load. Retry";
    }
  }

  // ── releases ──
  const mb = (b) => (b == null ? "—" : (b / 1e6).toFixed(1) + " MB");
  const iso = (t) => (t ? Math.floor(Date.parse(t) / 1000) : null);
  // A tiny Markdown subset for GitHub release notes: headings, bullets, bold,
  // inline code and https links, all built as DOM nodes.
  function md(text) {
    const out = [];
    let ul = null,
      para = null;
    for (const raw of String(text || "").split(/\r?\n/)) {
      const line = raw.trimEnd();
      let m;
      if (!line.trim()) {
        ul = para = null;
        continue;
      }
      if ((m = line.match(/^#{1,6}\s+(.*)$/))) {
        ul = para = null;
        out.push(h("h4", { class: "md-h" }, inline(m[1])));
      } else if ((m = line.match(/^\s*[*-]\s+(.*)$/))) {
        para = null;
        if (!ul) out.push((ul = h("ul")));
        ul.append(h("li", null, inline(m[1])));
      } else {
        ul = null;
        if (!para) out.push((para = h("p")));
        else para.append(" ");
        para.append(...inline(line.trim()));
      }
    }
    return h("div", { class: "md" }, out.length ? out : h("p", { class: "dim" }, "No release notes."));
  }
  function inline(text) {
    const nodes = [];
    const re = /\*\*([^*]+)\*\*|`([^`]+)`|\[([^\]]+)\]\((https:\/\/[^)\s]+)\)|(https:\/\/[^\s<>()]+)/g;
    let last = 0,
      m;
    while ((m = re.exec(text))) {
      if (m.index > last) nodes.push(text.slice(last, m.index));
      if (m[1] != null) nodes.push(h("strong", null, m[1]));
      else if (m[2] != null) nodes.push(h("code", null, m[2]));
      else {
        let url = m[4] || m[5],
          tail = "";
        if (m[5]) {
          const t = url.match(/[.,;:!?]+$/);
          if (t) (tail = t[0]), (url = url.slice(0, -tail.length));
        }
        nodes.push(link(url, m[3]), tail);
      }
      last = re.lastIndex;
    }
    if (last < text.length) nodes.push(text.slice(last));
    return nodes;
  }
  function link(url, text) {
    let u;
    try {
      u = new URL(url);
    } catch {
      return text || url;
    }
    if (u.protocol !== "https:") return text || url;
    let label = text;
    if (!label) {
      const pr = u.pathname.match(/^\/[\w.-]+\/[\w.-]+\/(?:pull|issues)\/(\d+)$/);
      const cmp = u.pathname.match(/\/compare\/(.+)$/);
      label = pr ? "#" + pr[1] : cmp ? decodeURIComponent(cmp[1]) : u.host + u.pathname;
    }
    return h("a", { href: u.href, target: "_blank", rel: "noopener noreferrer" }, label);
  }
  // Numbers first; a pre-release sorts before its release.
  function vcmp(a, b) {
    const [ma, pa = ""] = String(a).split(/-(.*)/),
      [mb2, pb = ""] = String(b).split(/-(.*)/);
    const x = ma.split(".").map(Number),
      y = mb2.split(".").map(Number);
    for (let i = 0; i < 3; i++) if ((x[i] || 0) !== (y[i] || 0)) return (x[i] || 0) - (y[i] || 0);
    return pa === pb ? 0 : !pa ? 1 : !pb ? -1 : pa.localeCompare(pb);
  }

  function renderRelease() {
    const host = $("rel-card");
    state(
      "releases",
      host,
      (d) => {
        const cur = d.current;
        const curGh = d.releases.find((r) => r.version === cur.version);
        const sel = d.releases.find((r) => r.tag === st.rel.sel) || null;
        const kv = (label, value) => [h("span", null, label), h("b", null, value)];
        fill(
          host,
          h(
            "div",
            { class: "relgrid" },
            h(
              "section",
              { class: "pane rel-cur", "aria-labelledby": "h-rel" },
              h("div", { class: "pane-h" }, h("span", { class: "lbl", id: "h-rel" }, "Release"), h("span", null, "what beta users download")),
              h(
                "div",
                { class: "rel-head" },
                h("h2", null, "Current version ", h("b", null, "v" + cur.version)),
                pill("Live for beta users", "good"),
              ),
              h(
                "div",
                { class: "kv" },
                kv("Released to beta", cur.fallback ? "built in (migration 0004 not run)" : stamp(cur.releasedAt)),
                kv("Download size", mb(cur.size)),
                kv("Published on GitHub", curGh?.publishedAt ? stamp(iso(curGh.publishedAt)) : "—"),
                kv("SHA-256", h("span", { title: cur.sha256 }, (cur.sha256 || "").slice(0, 12) + "…")),
              ),
              h("div", { class: "notes-box" }, md(curGh?.notes ?? "")),
            ),
            h(
              "section",
              { class: "pane rel-list", "aria-labelledby": "h-vers" },
              h("div", { class: "pane-h" }, h("span", { class: "lbl", id: "h-vers" }, "Past versions"), h("span", null, d.releases.length + " on GitHub")),
              d.githubError ? h("p", { class: "empty" }, d.githubError) : null,
              d.releases.length
                ? h(
                    "ol",
                    { class: "vlist", "aria-label": "Versions, newest first" },
                    d.releases.map((r) =>
                      h(
                        "li",
                        null,
                        h(
                          "button",
                          {
                            type: "button",
                            class: "vrow" + (r.tag === st.rel.sel ? " sel" : ""),
                            "aria-pressed": String(r.tag === st.rel.sel),
                            "data-fk": "ver:" + r.tag,
                            onclick: () => {
                              st.rel.sel = r.tag === st.rel.sel ? null : r.tag;
                              st.rel.allowPre = false;
                              keepFocus(renderRelease);
                            },
                          },
                          h("span", { class: "vv" }, "v" + r.version),
                          h("span", { class: "vd" }, r.publishedAt ? stamp(iso(r.publishedAt)).split(",")[0] : ""),
                          h(
                            "span",
                            { class: "vb" },
                            r.isCurrent ? pill("Live", "good") : null,
                            r.prerelease ? pill("pre-release", "warn") : null,
                            !r.dmg ? pill("no Mac build", "hollow") : null,
                            r.wasReleasedToBeta && !r.isCurrent ? pill("was live", "") : null,
                          ),
                        ),
                      ),
                    ),
                  )
                : empty("No releases found."),
            ),
            h(
              "section",
              { class: "pane rel-detail", "aria-labelledby": "h-rd", "aria-live": "polite" },
              h("div", { class: "pane-h" }, h("span", { class: "lbl", id: "h-rd" }, "Version"), h("span", null, sel ? sel.tag : "")),
              sel ? detail(sel, cur) : empty("Select a version to read its notes and release it to beta."),
            ),
          ),
        );
      },
      4,
    );
  }
  function detail(r, cur) {
    const older = vcmp(r.version, cur.version) < 0;
    const blocked = !r.dmg || (r.prerelease && !st.rel.allowPre);
    const label = older ? "Roll back beta to v" + r.version : "Release v" + r.version + " to beta";
    return h(
      "div",
      { class: "rd" },
      h("h3", null, r.name),
      h(
        "div",
        { class: "role" },
        [r.publishedAt ? "published " + stamp(iso(r.publishedAt)) : null, r.dmg ? "Mac installer " + mb(r.dmg.size) : "no Mac installer"]
          .filter(Boolean)
          .join(" · "),
        r.htmlUrl ? [" · ", link(r.htmlUrl, "GitHub ↗")] : null,
      ),
      h("div", { class: "notes-box" }, md(r.notes)),
      r.isCurrent
        ? h("div", { class: "actions" }, pill("Live", "good"), h("span", { class: "dim" }, " Beta users download this version now."))
        : h(
            "div",
            { class: "actions" },
            r.prerelease
              ? h(
                  "label",
                  { class: "chk" },
                  h("input", {
                    type: "checkbox",
                    id: "allow-pre",
                    checked: st.rel.allowPre,
                    onchange: (e) => {
                      st.rel.allowPre = e.target.checked;
                      keepFocus(renderRelease);
                    },
                  }),
                  "Allow pre-release",
                )
              : null,
            h("button", { type: "button", class: "btn pri", id: "rel-go", disabled: blocked, onclick: () => confirmRelease(r, cur) }, label),
            !r.dmg ? h("p", { class: "dim" }, "This release has no Mac (Apple silicon) installer, so it can't go to beta.") : null,
          ),
    );
  }

  const STEPS = [
    ["downloading", "Downloading from GitHub"],
    ["verifying", "Verifying against SHA256SUMS"],
    ["uploading", "Uploading to the installer store"],
    ["live", "Live for beta users"],
  ];
  function confirmRelease(r, cur) {
    const dlg = $("rel-dialog");
    const opener = document.activeElement;
    const marks = {};
    let busy = false;
    const stepList = h(
      "ol",
      { class: "steps", hidden: true },
      STEPS.map(([k, text]) => {
        const state = h("em", null, "waiting");
        marks[k] = { li: h("li", { class: "wait" }, h("i", { "aria-hidden": "true" }), text, state), state };
        return marks[k].li;
      }),
    );
    const msg = h("p", { class: "err-t", role: "alert", hidden: true });
    const cancel = h("button", { type: "button", class: "btn", onclick: () => dlg.close() }, "Cancel");
    const go = h("button", { type: "button", class: "btn pri", onclick: run }, "Release");
    fill(
      dlg,
      h("div", { class: "dlg-h" }, h("b", { id: "dlg-t" }, (vcmp(r.version, cur.version) < 0 ? "Roll back" : "Release") + " v" + r.version + " to beta?")),
      h(
        "div",
        { class: "dlg-b", id: "dlg-b" },
        h("p", null, "Beta users will download v" + r.version + " (" + mb(r.dmg.size) + ") instead of v" + cur.version + ". The file is verified against SHA256SUMS."),
        r.prerelease ? h("p", { class: "dim" }, "This is a pre-release.") : null,
        stepList,
        msg,
      ),
      h("div", { class: "dlg-f" }, cancel, go),
    );
    dlg.oncancel = (e) => busy && e.preventDefault();
    dlg.onclose = () => opener && document.contains(opener) && opener.focus();
    dlg.showModal();
    go.focus();
    function mark(k, cls, word) {
      marks[k].li.className = cls;
      marks[k].state.textContent = word;
    }
    async function run() {
      busy = true;
      go.disabled = cancel.disabled = true;
      stepList.hidden = false;
      msg.hidden = true;
      let at = null,
        result = null,
        failure = null;
      const reach = (k, extra) => {
        const i = STEPS.findIndex((s) => s[0] === k);
        STEPS.forEach(([key], j) => {
          if (j < i && marks[key].li.className !== "skip") mark(key, "done", "done");
        });
        if (extra?.skipped) mark(k, "skip", "already stored");
        else mark(k, k === "live" ? "done" : "run", k === "live" ? "done" : "in progress");
        at = k;
      };
      try {
        const res = await fetch("/api/admin/releases/publish", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ tag: r.tag, allowPrerelease: !!st.rel.allowPre }),
          credentials: "same-origin",
          cache: "no-store",
        });
        if (res.status === 401) {
          busy = false;
          dlg.close();
          return signedOut("Your session ended. Sign in again.");
        }
        if (!res.ok || !res.body) {
          let data = null;
          try {
            data = await res.json();
          } catch {}
          throw new Error(data?.error || "Release failed (" + res.status + ").");
        }
        const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
        let buf = "";
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          buf += value;
          let nl;
          while ((nl = buf.indexOf("\n")) >= 0) {
            const line = buf.slice(0, nl).trim();
            buf = buf.slice(nl + 1);
            if (!line) continue;
            const ev = JSON.parse(line);
            if (ev.step) reach(ev.step, ev);
            else if (ev.done) result = ev;
            else if (ev.error) failure = ev.error;
          }
        }
        if (failure) throw new Error(failure);
        if (!result) throw new Error("The release didn't finish. Check the current version before retrying.");
      } catch (e) {
        busy = false;
        if (at) mark(at, "fail", "failed");
        msg.textContent = e.message;
        msg.hidden = false;
        cancel.disabled = false;
        cancel.textContent = "Close";
        go.remove();
        toast("Release failed: " + e.message, "crit");
        return;
      }
      busy = false;
      dlg.close();
      toast("v" + result.current.version + " is live for beta users" + (result.uploaded ? "." : " (installer was already stored)."), "good");
      load("overview", ["releases", "latest", "overview"], true);
    }
  }
  let toastTimer = 0;
  function toast(text, tone) {
    const t = $("toast");
    fill(t, h("i", { class: tone, "aria-hidden": "true" }), text);
    t.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => (t.hidden = true), 7000);
  }

  // ── traffic ──
  const rel = (cur, prev) =>
    prev == null ? "no earlier data" : !prev ? (cur ? "new" : "±0") : signed(Math.round(((cur - prev) / prev) * 100)) + "% vs prev";
  const pts = (cur, prev) =>
    cur == null || prev == null ? "no earlier data" : signed(Math.round((cur - prev) * 1000) / 10) + " pts vs prev";
  function trafficTiles() {
    const t = st.data.traffic7;
    const tile = (label, value, delta, extra) => [label, value, delta, extra];
    if (!t || !t.configured || t.error) {
      const why = !t
        ? st.errors.traffic7
          ? "unavailable"
          : "loading…"
        : !t.configured
          ? h("a", { href: "#traffic" }, "Connect Cloudflare")
          : "Cloudflare error";
      return [tile("Visitors 7 d", "—", why, h("div", { class: "sub" })), tile("Requests 7 d", "—", why, h("div", { class: "sub" }))];
    }
    return [
      tile("Visitors 7 d", compact(t.totals.visitors), rel(t.totals.visitors, t.prev?.visitors), sparkline(t.daily.map((d) => d.visitors))),
      tile("Requests 7 d", compact(t.totals.requests), rel(t.totals.requests, t.prev?.requests), sparkline(t.daily.map((d) => d.requests))),
    ];
  }

  // Natural Earth projection (Šavrič et al.), in radians.
  function project(lon, lat) {
    const l = (lon * Math.PI) / 180,
      p = (lat * Math.PI) / 180,
      p2 = p * p,
      p4 = p2 * p2;
    return [
      l * (0.8707 - 0.131979 * p2 + p4 * (-0.013791 + p4 * (0.003971 * p2 - 0.001529 * p4))),
      p * (1.007226 + p2 * (0.015085 + p4 * (-0.044475 + 0.028874 * p2 - 0.005916 * p4))),
    ];
  }
  let world = null;
  async function loadWorld() {
    if (world) return world;
    const doc = await (await fetch("admin-world.json", { cache: "force-cache" })).json();
    const arcs = doc.arcs.map((flat) => {
      const out = [];
      let x = 0,
        y = 0;
      for (let i = 0; i < flat.length; i += 2) {
        x += flat[i];
        y += flat[i + 1];
        const [px, py] = project(x / 10, y / 10);
        out.push([px, -py]);
      }
      return out;
    });
    let minX = Infinity,
      minY = Infinity,
      maxX = -Infinity,
      maxY = -Infinity;
    for (const a of arcs)
      for (const [x, y] of a) {
        if (x < minX) minX = x;
        if (x > maxX) maxX = x;
        if (y < minY) minY = y;
        if (y > maxY) maxY = y;
      }
    const k = 1000 / (maxX - minX);
    const inline = (flat) => {
      const out = [];
      for (let i = 0, x = 0, y = 0; i < flat.length; i += 2) {
        x += flat[i];
        y += flat[i + 1];
        const [px, py] = project(x / 10, y / 10);
        out.push([px, -py]);
      }
      return out;
    };
    const ring = (ids) => {
      const pts = [];
      if (!Array.isArray(ids)) pts.push(...inline(ids.c));
      else
        for (const id of ids) {
          const a = id < 0 ? [...arcs[~id]].reverse() : arcs[id];
          pts.push(...(pts.length ? a.slice(1) : a));
        }
      return "M" + pts.map(([x, y]) => ((x - minX) * k).toFixed(1) + "," + ((y - minY) * k).toFixed(1)).join("L") + "Z";
    };
    world = {
      width: 1000,
      height: Math.round((maxY - minY) * k),
      shapes: doc.countries.map(([code, name, polys]) => ({ code, name, d: polys.map((p) => p.map(ring).join("")).join("") })),
    };
    return world;
  }

  function renderTraffic() {
    const body = $("tr-body");
    chips(
      $("tr-range"),
      [
        [7, "7 d"],
        [30, "30 d"],
      ],
      st.tr.days,
      (v) => {
        if (v === st.tr.days) return;
        st.tr.days = v;
        delete st.data.traffic;
        delete st.errors.traffic;
        load("traffic", ["traffic"], true);
      },
    );
    $("tr-meta").textContent = "";
    state(
      "traffic",
      body,
      (t) => {
        if (!t.configured) return fill(body, setupCard());
        if (t.error)
          return fill(
            body,
            h(
              "div",
              { class: "stbox err", role: "alert" },
              h("h3", null, h("i", { "aria-hidden": "true" }), "Cloudflare didn't return traffic"),
              h("p", { text: t.error }),
              h("p", null, "Check that CF_API_TOKEN has Zone · Analytics · Read on youdahedb.dev and that CF_ZONE_ID matches."),
              h("button", { type: "button", class: "btn", onclick: () => load("traffic", ["traffic"], true) }, "Retry"),
            ),
          );
        drawTraffic(body, t);
      },
      8,
    );
  }
  function setupCard() {
    const step = (...kids) => h("li", null, kids);
    return h(
      "div",
      { class: "prop setup" },
      h("div", { class: "ph" }, h("b", null, "Connect Cloudflare"), h("span", { class: "state" }, "not configured")),
      h(
        "div",
        { class: "pb" },
        h("p", null, "Traffic comes from Cloudflare's analytics API. Add a read-only token and the zone id, then deploy."),
        h(
          "ol",
          null,
          step("dash.cloudflare.com → My Profile → API Tokens → Create Token → Custom. Permissions: ", h("code", null, "Zone · Analytics · Read"), " (add ", h("code", null, "Account · Account Analytics · Read"), " for Worker stats), zone youdahedb.dev."),
          step(h("code", null, "npx wrangler secret put CF_API_TOKEN")),
          step("Copy the Zone ID from the youdahedb.dev overview page into ", h("code", null, "CF_ZONE_ID"), " in wrangler.jsonc vars (it isn't secret). Optional: ", h("code", null, "CF_ACCOUNT_ID"), " for Worker stats."),
        ),
      ),
    );
  }
  function drawTraffic(body, t) {
    const T = t.totals,
      P = t.prev;
    const range = t.days + " d";
    const win = t.statusWindow === "24h" ? "last 24 h" : "last " + range;
    $("tr-meta").textContent =
      (t.source === "adaptive" ? "paths and status: last " + (t.coverageHours ?? 24) + " h" : "daily totals only") +
      " · Cloudflare " +
      clock(Date.parse(t.updatedAt)) +
      ", cached 5 min";
    const daily = t.daily;
    const ratio = (num, den) => daily.map((d) => (d[den] ? d[num] / d[den] : 0));
    const tiles = [
      ["Unique visitors", compact(T.visitors), rel(T.visitors, P?.visitors), daily.map((d) => d.visitors), "Sum of daily uniques"],
      ["Requests", compact(T.requests), rel(T.requests, P?.requests), daily.map((d) => d.requests)],
      ["Page views", compact(T.pageViews), rel(T.pageViews, P?.pageViews), daily.map((d) => d.pageViews)],
      ["Bandwidth", bytes(T.bytes), rel(T.bytes, P?.bytes), daily.map((d) => d.bytes)],
      ["Cache hit", pct(T.cacheRatio), pts(T.cacheRatio, P?.cacheRatio), ratio("cached", "requests")],
      ["Threats blocked", n(T.threats), rel(T.threats, P?.threats), daily.map((d) => d.threats)],
      ["4xx/5xx rate", pct(T.errorRate), pts(T.errorRate, P?.errorRate), daily.map((d) => (d.requests ? (d.s4xx + d.s5xx) / d.requests : 0))],
    ];
    const q = st.q.traffic || "";
    const countries = t.countries.filter((c) => matches(q, c.code, c.name));
    const sel = t.countries.find((c) => (c.code || c.name) === st.tr.sel) || null;
    const max = Math.max(1, ...t.countries.map((c) => c.requests));
    const share = (v) => (T.requests ? v / T.requests : 0);

    // The country list beside the map; a selection narrows it to one.
    const listHost = h("div", { class: "clist" });
    function drawList() {
      const s = t.countries.find((c) => (c.code || c.name) === st.tr.sel) || null;
      const rows = s ? [s] : countries;
      fill(
        listHost,
        s
          ? h(
              "div",
              { class: "kv" },
              h("span", null, "Requests"),
              h("b", null, n(s.requests)),
              h("span", null, "Share"),
              h("b", null, pct(share(s.requests))),
              h("span", null, "Threats"),
              h("b", null, n(s.threats)),
              h("span", null, "Visits, last 24 h"),
              h("b", null, s.visits24h == null ? "—" : n(s.visits24h)),
            )
          : null,
        rows.length
          ? h(
              "ol",
              { class: "crank", "aria-label": "Countries by requests" },
              rows.map((c) => {
                const key = c.code || c.name;
                const bar = h("i");
                bar.style.width = Math.max(1, (c.requests / max) * 100) + "%";
                return h(
                  "li",
                  null,
                  h(
                    "button",
                    {
                      type: "button",
                      class: "crow" + (key === st.tr.sel ? " sel" : ""),
                      "aria-pressed": String(key === st.tr.sel),
                      "data-fk": "country:" + key,
                      onclick: () => select(key),
                    },
                    h("span", { class: "cc" }, c.code || "··"),
                    h("span", { class: "cn" }, c.name),
                    h("span", { class: "cv" }, n(c.requests)),
                    h("span", { class: "cp" }, pct(share(c.requests))),
                    h("span", { class: "cb", "aria-hidden": "true" }, bar),
                  ),
                );
              }),
            )
          : empty(t.countries.length ? "No country matches the filter." : "No requests in this range."),
        s ? h("div", { class: "actions" }, h("button", { type: "button", class: "btn sm", onclick: () => select(null) }, "Show all countries")) : null,
      );
    }
    let paintMap = () => {};
    function select(key) {
      st.tr.sel = key && key !== st.tr.sel ? key : null;
      $("tr-sel").textContent = st.tr.sel ? t.countries.find((c) => (c.code || c.name) === st.tr.sel)?.name ?? "" : n(t.countries.length) + " countries";
      keepFocus(() => {
        drawList();
        paintMap();
      });
    }

    // Map: five log-scaled steps of the house blue; no data stays neutral.
    const mapHost = h("div", { class: "maphost" }, h("div", { class: "sk sk-block" }));
    const byCode = new Map(t.countries.filter((c) => c.code).map((c) => [c.code, c]));
    const step = (v) => (v > 0 ? Math.max(1, Math.min(5, Math.ceil((Math.log(v + 1) / Math.log(max + 1)) * 5))) : 0);
    const bounds = [1, 2, 3, 4, 5].map((k) => Math.max(1, Math.round(Math.exp((Math.log(max + 1) * (k - 1)) / 5))));
    loadWorld()
      .then((w) => {
        const ranked = t.countries.filter((c) => c.code && w.shapes.some((s) => s.code === c.code));
        const off = t.countries.length - ranked.length;
        const [box, live] = plot({
          label: "Map of requests by country, last " + range,
          items: Math.max(1, ranked.length),
          axis: "map",
          onEnter: (i) => ranked[i] && select(ranked[i].code),
          draw(svg, W, onMove) {
            svg.setAttribute("viewBox", "0 0 " + w.width + " " + w.height);
            svg.setAttribute("height", Math.round((W * w.height) / w.width));
            const paths = new Map();
            for (const shape of w.shapes) {
              const c = byCode.get(shape.code);
              const path = s("path", { d: shape.d, class: "cty c" + step(c?.requests || 0), "vector-effect": "non-scaling-stroke" });
              path.addEventListener("mousemove", (e) => {
                const i = ranked.findIndex((r) => r.code === shape.code);
                if (i >= 0) onMove(i, e);
                else {
                  hover(shape.code);
                  showTip([h("b", null, shape.name), h("div", null, "No requests in the last " + range)], e.clientX, e.clientY);
                }
              });
              path.addEventListener("click", () => c && select(shape.code));
              svg.append(path);
              if (!paths.has(shape.code)) paths.set(shape.code, []);
              paths.get(shape.code).push(path);
            }
            let hov = null;
            function hover(code) {
              if (code === hov) return;
              for (const p of paths.get(hov) || []) p.classList.remove("hov-c");
              hov = code;
              for (const p of paths.get(code) || []) {
                p.classList.add("hov-c");
                p.parentNode.append(p);
              }
            }
            paintMap = () => {
              for (const [code, ps] of paths) for (const p of ps) p.classList.toggle("sel-c", code === st.tr.sel);
              for (const p of paths.get(st.tr.sel) || []) p.parentNode.append(p);
            };
            paintMap();
            return {
              highlight: (i) => hover(i < 0 ? null : ranked[i]?.code),
              at: (i) => {
                const el = paths.get(ranked[i]?.code)?.[0];
                if (!el) return { x: 0, y: 0 };
                const b = el.getBBox(),
                  sc = W / w.width;
                return { x: (b.x + b.width / 2) * sc, y: (b.y + b.height / 2) * sc };
              },
            };
          },
          describe(i) {
            const c = ranked[i];
            if (!c) return { lines: [h("b", null, "No country data")], text: "No country data." };
            const lines = [
              h("b", null, c.name + "  " + c.code),
              h("div", null, "Requests  " + n(c.requests)),
              h("div", null, "Share  " + pct(share(c.requests))),
            ];
            if (c.visits24h != null) lines.push(h("div", null, "Visits 24 h  " + n(c.visits24h)));
            if (c.threats) lines.push(h("div", null, "Threats  " + n(c.threats)));
            return { lines, text: c.name + ": " + n(c.requests) + " requests, " + pct(share(c.requests)) + " of all." };
          },
        });
        fill(
          mapHost,
          box,
          live,
          h(
            "div",
            { class: "mlegend", "aria-hidden": "true" },
            h("span", null, "Requests"),
            h("span", { class: "sw c0" }),
            h("span", null, "0"),
            bounds.map((b, k) => [h("span", { class: "sw c" + (k + 1) }), h("span", null, compact(b) + (k === 4 ? "+" : ""))]),
            off ? h("span", { class: "off" }, n(off) + " not on the map (too small or unknown)") : null,
          ),
        );
      })
      .catch(() => fill(mapHost, empty("The map didn't load. The country list and table below have the same numbers.")));

    const lines = [
      { name: "Requests", key: "1", values: daily.map((d) => d.requests) },
      { name: "Page views", key: "3", values: daily.map((d) => d.pageViews) },
      { name: "Visitors", key: "2", values: daily.map((d) => d.visitors) },
    ];
    const statusTotal = Object.values(t.statusClasses || {}).reduce((a, b) => a + b, 0);
    const statusLabel = { "2xx": "Success 2xx", "3xx": "Redirect 3xx", "4xx": "Client error 4xx", "5xx": "Server error 5xx", other: "Other" };
    const paths = (t.topPaths || []).filter((p) => matches(q, p.path));
    const maxPath = Math.max(1, ...paths.map((p) => p.requests));

    fill(
      body,
      t.notes?.length ? h("div", { class: "notes", role: "note" }, t.notes.map((x) => h("p", null, h("i", { "aria-hidden": "true" }), x))) : null,
      h(
        "div",
        { class: "kpis k7" },
        tiles.map(([label, value, delta, series, title]) =>
          h("div", { class: "kpi", title }, h("h2", null, label, h("b", null, value)), h("div", { class: "d" }, delta), sparkline(series)),
        ),
      ),
      h(
        "div",
        { class: "mapgrid" },
        h(
          "section",
          { class: "pane", "aria-labelledby": "h-map" },
          h("div", { class: "pane-h" }, h("span", { class: "lbl", id: "h-map" }, "Requests by country"), h("span", null, "last " + range + " · log scale")),
          h("figure", { class: "fig" }, mapHost),
          tableFallback(
            "Requests by country",
            ["Country", "Code", "Requests", "Share", "Threats"],
            t.countries.map((c) => [c.name, c.code || "—", n(c.requests), pct(share(c.requests)), n(c.threats)]),
          ),
        ),
        h(
          "section",
          { class: "pane cpane", "aria-labelledby": "h-cl" },
          h("div", { class: "pane-h" }, h("span", { class: "lbl", id: "h-cl" }, "Countries"), h("span", { id: "tr-sel" }, sel ? sel.name : n(t.countries.length) + " countries")),
          listHost,
        ),
      ),
      h(
        "div",
        { class: "grid2" },
        h(
          "section",
          { class: "pane", "aria-labelledby": "h-day" },
          h("div", { class: "pane-h" }, h("span", { class: "lbl", id: "h-day" }, "Per day"), h("span", null, range + " · UTC")),
          h(
            "figure",
            { class: "fig" },
            stackChart({ label: "Requests, page views and visitors per day, last " + range, days: daily.map((d) => d.date), series: lines, mode: "lines", emptyText: "No traffic in this range", fmt: n }),
            tableFallback("Traffic per day", ["Day (UTC)", "Requests", "Page views", "Visitors"], [...daily].reverse().map((d) => [day(d.date), n(d.requests), n(d.pageViews), n(d.visitors)])),
          ),
        ),
        h(
          "section",
          { class: "pane", "aria-labelledby": "h-st" },
          h("div", { class: "pane-h" }, h("span", { class: "lbl", id: "h-st" }, "Status"), h("span", null, win)),
          statusTotal
            ? h(
                "div",
                { class: "kv" },
                ["2xx", "3xx", "4xx", "5xx", "other"]
                  .filter((k) => t.statusClasses[k] || k !== "other")
                  .map((k) => [
                    h("span", null, statusLabel[k]),
                    h("b", { class: k === "5xx" && t.statusClasses[k] ? "warn" : null }, n(t.statusClasses[k] || 0) + " · " + pct((t.statusClasses[k] || 0) / statusTotal)),
                    meter((t.statusClasses[k] || 0) / statusTotal),
                  ]),
              )
            : empty("No requests in this window."),
          h("div", { class: "section-h" }, "Top paths · last " + (t.coverageHours ?? 24) + " h"),
          t.topPaths == null
            ? empty("Top paths need Cloudflare's detailed (adaptive) analytics, which this zone didn't return.")
            : paths.length
              ? h(
                  "div",
                  { class: "kv paths" },
                  paths.map((p) => [h("span", { class: "mono" }, p.path), h("b", null, n(p.requests)), meter(p.requests / maxPath)]),
                )
              : empty(q ? "No path matches the filter." : "No requests in the last 24 h."),
        ),
      ),
      t.workers
        ? h(
            "section",
            { class: "pane wk", "aria-labelledby": "h-wk" },
            h("div", { class: "pane-h" }, h("span", { class: "lbl", id: "h-wk" }, "Worker · youdahedb"), h("span", null, "last " + range)),
            h(
              "div",
              { class: "kv kv4" },
              h("span", null, "Invocations"),
              h("b", null, n(t.workers.requests)),
              h("span", null, "Errors"),
              h("b", { class: t.workers.errors ? "warn" : null }, n(t.workers.errors) + " · " + pct(t.workers.errorRate)),
              h("span", null, "Subrequests"),
              h("b", null, n(t.workers.subrequests)),
              h("span", null, "CPU p50 · p99 (worst day)"),
              h("b", null, (t.workers.cpuP50 ?? 0).toFixed(1) + " ms · " + t.workers.cpuP99.toFixed(1) + " ms"),
            ),
          )
        : null,
    );
    drawList();
  }

  // ── sidebar ──
  function renderSide() {
    const o = st.data.overview;
    const item = (tag, props, dot, label, right) =>
      h(tag, { class: "it", ...props }, h("i", { class: "dot " + dot, "aria-hidden": "true" }), label, h("span", { class: "r" }, right ?? ""));
    const counts = {
      overview: "",
      people: o ? n(o.funnel[1].count) : "",
      downloads: o ? n(o.downloads.total) : "",
      feedback: o ? (o.feedback.new ? o.feedback.new + " new" : n(o.feedback.total)) : "",
      activity: o ? n(o.active.d1) + " today" : "",
      traffic: st.data.traffic7?.configured === false ? "setup" : st.data.traffic7?.totals ? compact(st.data.traffic7.totals.requests) + " 7 d" : "",
    };
    const rel = st.data.releases?.current;
    fill(
      $("tree-views"),
      VIEWS.map((v) => [
        item(
          "a",
          { href: "#" + v, class: "it" + (v === st.view ? " sel" : ""), "aria-current": v === st.view ? "page" : null },
          v === st.view ? "inf" : "fol",
          v[0].toUpperCase() + v.slice(1),
          counts[v],
        ),
        v === "overview" ? item("a", { href: "#releases", title: "The release card on the overview" }, rel ? "ok" : "fol", "Releases", rel ? "v" + rel.version + " live" : "") : null,
      ]),
    );
    if (!o) {
      fill($("tree-funnel"), h("div", { class: "it" }, st.errors.overview ? "Unavailable" : "Loading…"));
      fill($("tree-health"));
      return;
    }
    fill(
      $("tree-funnel"),
      o.funnel.map((f, i) => item("div", null, f.count == null ? "bad" : "fol", f.label, f.count == null ? "—" : n(f.count) + (i && !f.separate ? " · " + pct(f.rate) : ""))),
    );
    const fails = o.codeFails24h.count;
    fill(
      $("tree-health"),
      item("div", { title: "The Supabase waitlist lookup" }, o.waitlistAvailable ? "ok" : "bad", "Waitlist source", o.waitlistAvailable ? "ok" : "down"),
      item("div", null, o.active.live ? "ok" : "fol", "Open sessions", n(o.active.live)),
      item("div", null, fails >= 10 ? "wn" : "ok", "Rejected codes 24 h", n(fails)),
    );
    const badge = $("fb-badge");
    badge.hidden = !o.feedback.new;
    badge.textContent = o.feedback.new > 99 ? "99+" : o.feedback.new;
    badge.parentElement.setAttribute("aria-label", "Feedback" + (o.feedback.new ? ", " + o.feedback.new + " new" : ""));
  }

  function render(view) {
    if (view !== st.view) return;
    ({ overview: renderOverview, people: renderPeople, downloads: renderDownloads, feedback: renderFeedback, activity: renderActivity, traffic: renderTraffic })[view]();
  }

  // ── boot ──
  (async () => {
    try {
      const session = await api("session");
      if (session.signedIn) signedIn(session);
      else signedOut("");
    } catch (e) {
      if (e.status === 401) return signedOut("");
      signedOut(e.status === 503 ? e.message : "Can't check the session: " + e.message);
      if (e.status === 503) $("login-btn").disabled = true;
    }
  })();
})();
