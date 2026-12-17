// Beta admin console. Plain DOM, no libraries. Every value from the server is
// rendered as text (textContent / text nodes), never parsed as HTML.
"use strict";
(() => {
  const $ = (id) => document.getElementById(id);
  const SVGNS = "http://www.w3.org/2000/svg";
  const VIEWS = ["overview", "people", "waitlist", "feedback", "activity"];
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
    feedback: "Sent feedback",
    logout: "Signed out",
    admin_login: "Admin signed in",
    admin_login_fail: "Admin sign-in failed",
    admin_logout: "Admin signed out",
    admin_revoke: "Code revoked",
    admin_restore: "Code restored",
    admin_feedback: "Feedback triaged",
  };
  const USER_TYPES = Object.keys(EVENT).filter((t) => !t.startsWith("admin_")).join(",");
  const level = (t) =>
    t === "code_fail" || t === "admin_login_fail" ? "WARN" : t.startsWith("admin_") ? "ADMIN" : "INFO";
  const tone = (t) =>
    t === "code_signin" || t === "email_verify"
      ? "t1"
      : t === "survey_complete"
        ? "t2"
        : t === "installer_download"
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
    wl: { filter: "all", sort: { key: "joined", dir: -1 } },
    fb: { kind: "", status: "" },
    ev: { group: "all", rows: [], more: false, key: "" },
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
    latest: () => api("events?limit=8&type=" + USER_TYPES),
    people: () => api("people"),
    waitlist: () => api("waitlist"),
    feedback: () => api("feedback"),
    events: () => api("events?limit=100" + (groupTypes() ? "&type=" + groupTypes() : "")),
  };
  const needs = {
    overview: ["overview", "timeseries", "latest"],
    people: ["overview", "people"],
    waitlist: ["overview", "waitlist"],
    feedback: ["overview", "feedback"],
    activity: ["overview", "events"],
  };

  async function load(view = st.view, keys = needs[view]) {
    if (document.body.classList.contains("out")) return;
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
      document.visibilityState === "visible" ? "auto-refresh 30 s" : "auto-refresh paused";
    const rest = st.expires - nowS();
    $("st-session").textContent = st.expires ? "session " + left(rest) : "";
    if (st.expires && rest <= 0) signedOut("Your session expired. Sign in again.");
  }

  // ── session ──
  function signedOut(message = "") {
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
      $("login-err").textContent = "Paste the token first.";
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
    let member = null;
    try {
      member = m ? decodeURIComponent(m) : null;
    } catch {}
    return { view: VIEWS.includes(v) ? v : "overview", member: v === "people" ? member : null };
  }
  function route() {
    if (document.body.classList.contains("out")) return;
    const { view, member } = parse();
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
      view === "overview" ? "Find a person" : view === "activity" ? "Filter loaded events" : "Filter " + view;
    const was = st.member;
    st.member = member;
    if (member) renderDrawer();
    else if (was) closeDrawer();
    renderSide();
    if (changed) load(view);
    else render(view);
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
      e.key === "ArrowRight" ? (i + 1) % 5 : e.key === "ArrowLeft" ? (i + 4) % 5 : e.key === "Home" ? 0 : e.key === "End" ? 4 : -1;
    if (j < 0) return;
    e.preventDefault();
    go("#" + VIEWS[j]);
    $("t-" + VIEWS[j]).focus();
  });
  $("refresh").addEventListener("click", () => load());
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
    } else if (e.key === "r" && !typing && !e.metaKey && !e.ctrlKey && !e.altKey) load();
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
  function plot({ label, items, draw, describe, axis = "x" }) {
    const live = h("p", { class: "sr", "aria-live": "polite" });
    const box = h("div", {
      class: "plot",
      tabindex: 0,
      role: "group",
      "data-fk": "plot:" + label,
      "aria-label": label + (axis === "x" ? ". Use the left and right arrow keys to read each day." : ". Use the arrow keys to read each step."),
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
    box.addEventListener("focus", () => move(cursor >= 0 ? cursor : items - 1));
    box.addEventListener("blur", () => {
      cursor = -1;
      geom?.highlight(-1);
      hideTip();
    });
    box.addEventListener("keydown", (e) => {
      const fwd = axis === "x" ? "ArrowRight" : "ArrowDown",
        back = axis === "x" ? "ArrowLeft" : "ArrowUp";
      const j =
        e.key === fwd ? Math.min(items - 1, cursor + 1) : e.key === back ? Math.max(0, cursor - 1) : e.key === "Home" ? 0 : e.key === "End" ? items - 1 : null;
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
  function stackChart({ label, days, series, mode = "bars", emptyText, unit = "" }) {
    const nDays = days.length;
    const totals = days.map((_, i) => series.reduce((a, x) => a + x.values[i], 0));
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
          svg.append(s("text", { class: "ax y", x: L - 6, y: y(v) + 3.5 }, v));
        }
        for (let i = nDays - 1; i >= 0; i -= 7) {
          const x = Math.min(W - R - 18, Math.max(L + 18, cx(i)));
          svg.append(s("text", { class: "ax", x, y: H - 5, "text-anchor": "middle" }, day(days[i])));
        }
        const hov = s("rect", { class: "hov", y: T, height: H - T - B, width: band, x: -999 });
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
          highlight: (i) => hov.setAttribute("x", i < 0 ? -999 : L + band * i),
          at: (i) => ({ x: cx(i), y: y(totals[i]) }),
        };
      },
      describe(i) {
        const parts = series.filter((x) => x.values[i]).map((x) => x.values[i] + " " + x.name.toLowerCase());
        return {
          lines: [
            h("b", null, day(days[i])),
            ...series.map((x) => h("div", null, h("i", { class: "k" + x.key }), x.name + "  " + x.values[i])),
            h("div", null, "Total  " + totals[i] + unit),
          ],
          text: day(days[i]) + ": " + (parts.length ? parts.join(", ") : "none") + ". Total " + totals[i] + unit + ".",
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
        const x0 = 92,
          x1 = W - 96;
        const hov = s("rect", { class: "hov", x: 0, width: W, height: rowH, y: -999 });
        svg.append(hov);
        funnel.forEach((f, i) => {
          const y = i * rowH + 2;
          svg.append(s("text", { class: "fun-l", x: 0, y: y + 19 }, f.label));
          svg.append(s("rect", { class: "fun-t", x: x0, y: y + 9, width: Math.max(0, x1 - x0), height: 12 }));
          if (f.count)
            svg.append(s("rect", { class: "fun-b", x: x0, y: y + 9, width: Math.max(2, ((x1 - x0) * f.count) / max), height: 12 }));
          svg.append(s("text", { class: "fun-v", x: W - 50, y: y + 19 }, n(f.count)));
          svg.append(s("text", { class: "fun-r", x: W, y: y + 19 }, i ? pct(f.rate) : ""));
          const hit = s("rect", { class: "hit", x: 0, y, width: W, height: rowH });
          hit.addEventListener("mousemove", (e) => onMove(i, e));
          svg.append(hit);
        });
        return {
          highlight: (i) => hov.setAttribute("y", i < 0 ? -999 : i * rowH + 2),
          at: (i) => ({ x: x0 + ((x1 - x0) * (funnel[i].count ?? 0)) / max, y: i * rowH + 10 }),
        };
      },
      describe(i) {
        const f = funnel[i];
        const lines = [h("b", null, f.label + "  " + n(f.count))];
        let text = f.label + ": " + n(f.count);
        if (i && f.rate != null) {
          lines.push(h("div", null, pct(f.rate) + " of " + funnel[i - 1].label.toLowerCase()));
          text += ", " + pct(f.rate) + " of " + funnel[i - 1].label.toLowerCase();
        }
        if (i > 1 && funnel[1].count)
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
      feedback: sum("feedback"),
      other: sum("email_start", "feedback", "logout"),
      fails: sum("code_fail"),
    };
  }
  function renderOverview() {
    const o = st.data.overview,
      ts = st.data.timeseries;
    // KPIs
    if (o) {
      const k = o.kpi;
      const sr = ts ? seriesOf(ts) : null;
      const week = (x) => [signed(x.last) + " this week", h("em", null, " · " + signed(x.prev) + " prev")];
      const clickDelta =
        k.clickRate.then == null
          ? "new this week"
          : signed(Math.round((k.clickRate.value - k.clickRate.then) * 100)) + " pts vs 7 d ago";
      const tiles = [
        ["Invited", n(k.invited.value), week(k.invited), h("div", { class: "sub" }, o.codes.revoked + " revoked")],
        ["Click rate", pct(k.clickRate.value), clickDelta, h("div", { class: "sub" }, n(k.signedIn.value) + " of " + n(k.invited.value) + " signed in")],
        ["Signed in", n(k.signedIn.value), week(k.signedIn), sr ? sparkline(sr.signins) : null],
        ["Downloaded", n(k.downloaded.value), week(k.downloaded), sr ? sparkline(sr.downloads) : null],
        ["Active 7 d", n(k.active7.value), signed(k.active7.value - k.active7.prev) + " vs prev 7 d", h("div", { class: "sub" }, n(o.active.live) + " live now")],
        ["Feedback new", n(k.feedbackNew.value), [signed(k.feedbackNew.last) + " received", h("em", null, " · " + signed(k.feedbackNew.prev) + " prev")], sr ? sparkline(sr.feedback) : null],
      ];
      fill(
        $("kpis"),
        tiles.map(([label, value, delta, extra]) =>
          h("div", { class: "kpi" }, h("h2", null, label, h("b", null, value)), h("div", { class: "d" }, delta), extra),
        ),
      );
    } else if (st.errors.overview) fill($("kpis"), failure(st.errors.overview));
    else fill($("kpis"), Array.from({ length: 6 }, () => h("div", { class: "kpi" }, h("div", { class: "sk sk-line" }), h("div", { class: "sk sk-line" }))));

    // Funnel + health
    state("overview", $("funnel"), (o) => {
      $("funnel-meta").textContent = "count · % of previous step";
      fill(
        $("funnel"),
        h(
          "figure",
          { class: "fig" },
          funnelChart(o.funnel),
          tableFallback("Beta funnel", ["Step", "People", "Of previous"], o.funnel.map((f, i) => [f.label, n(f.count), i ? pct(f.rate) : "—"])),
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

  // ── waitlist ──
  function renderWaitlist() {
    const body = $("wl-body");
    state("waitlist", body, (d) => {
      const f = st.wl.filter;
      const q = st.q.waitlist || "";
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
    ["download", "Downloads", "installer_download"],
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

  // ── sidebar ──
  function renderSide() {
    const o = st.data.overview;
    const item = (tag, props, dot, label, right) =>
      h(tag, { class: "it", ...props }, h("i", { class: "dot " + dot, "aria-hidden": "true" }), label, h("span", { class: "r" }, right ?? ""));
    const counts = {
      overview: "",
      people: o ? n(o.funnel[1].count) : "",
      waitlist: o ? n(o.funnel[0].count) : "",
      feedback: o ? (o.feedback.new ? o.feedback.new + " new" : n(o.feedback.total)) : "",
      activity: o ? n(o.active.d1) + " today" : "",
    };
    fill(
      $("tree-views"),
      VIEWS.map((v) =>
        item(
          "a",
          { href: "#" + v, class: "it" + (v === st.view ? " sel" : ""), "aria-current": v === st.view ? "page" : null },
          v === st.view ? "inf" : "fol",
          v[0].toUpperCase() + v.slice(1),
          counts[v],
        ),
      ),
    );
    if (!o) {
      fill($("tree-funnel"), h("div", { class: "it" }, st.errors.overview ? "Unavailable" : "Loading…"));
      fill($("tree-health"));
      return;
    }
    fill(
      $("tree-funnel"),
      o.funnel.map((f, i) => item("div", null, f.count == null ? "bad" : "fol", f.label, f.count == null ? "—" : n(f.count) + (i ? " · " + pct(f.rate) : ""))),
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
    ({ overview: renderOverview, people: renderPeople, waitlist: renderWaitlist, feedback: renderFeedback, activity: renderActivity })[view]();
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
