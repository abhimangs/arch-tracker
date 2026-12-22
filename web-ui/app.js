"use strict";
// arch-tracker dashboard. Plain JS, no build step. Every string from the tracker (titles, hosts,
// app names) is escaped before it touches the DOM: page titles are untrusted input.

(() => {
  const TOKEN = document.querySelector('meta[name="csrf"]').content;
  const root = document.documentElement;
  const view = document.getElementById("view");
  const railLive = document.getElementById("now");
  const noticesEl = document.getElementById("notices");
  // One listener for the whole notices area: the buttons are re-rendered on every status.
  noticesEl.addEventListener("click", (e) => {
    const lim = e.target.closest("[data-hidelimit]");
    if (lim) {
      // Hidden until that limit resets.
      localStorage.setItem("hide-limit:" + lim.dataset.hidelimit, "1");
      return renderNotices();
    }
    if (!e.target.closest("#hideext")) return;
    localStorage.setItem("hide-ext-notice", String(Date.now() + 7 * 86400000));
    renderNotices();
  });
  const shell = document.getElementById("shell");
  const NB = "\u00a0";
  let status = null;
  let clockOffset = 0; // server clock minus ours, from each status
  let firstRibbon = true;
  let refreshTimer = null; // the one periodic page refresh; route() clears it
  let currentDay = null;
  let currentPage = "";
  // Bumped on every navigation. A render that awaited something checks it afterwards and drops
  // its result if the user has moved on, so a slow reply can't overwrite a newer page.
  let renderGen = 0;
  const stale = (gen) => gen !== renderGen;
  const openRows = new Set();
  // Settings the pages need (time format, goals…), loaded once and refreshed after saving.
  let settings = null;
  const prefs = () => (settings && settings.config) || { dashboard: {}, insights: {}, categories: [] };

  // ---------- helpers ----------

  const esc = (v) =>
    String(v ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
  const pad = (n, w = 2) => String(n).padStart(w, "0");
  const ymd = (d) => `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
  const parseYmd = (s) => {
    const [y, m, d] = s.split("-").map(Number);
    return new Date(y, m - 1, d);
  };
  const addDays = (s, n) => {
    const d = parseYmd(s);
    d.setDate(d.getDate() + n);
    return ymd(d);
  };
  const today = () => ymd(new Date());
  const twelve = () => prefs().dashboard.time_format === "12h";
  // Clock times: "14:03", "14:03:12", and with milliseconds in a dimmer span.
  function clock(ms, withSecs = false) {
    const d = new Date(ms);
    let h = d.getHours();
    const tail = withSecs ? `:${pad(d.getMinutes())}:${pad(d.getSeconds())}` : `:${pad(d.getMinutes())}`;
    if (!twelve()) return pad(h) + tail;
    const ap = h < 12 ? "am" : "pm";
    h = h % 12 || 12;
    return `${h}${tail}${NB}${ap}`;
  }
  const clockMs = (ms) => `${esc(clock(ms, true))}<span class="ms">.${pad(new Date(ms).getMilliseconds(), 3)}</span>`;
  const hm = (ms) => clock(ms);
  // "14:00" from the server's hour marks, shown in the chosen clock.
  const hourLabel = (label) => {
    if (!twelve()) return label;
    const h = Number(label.slice(0, 2));
    return `${h % 12 || 12}${NB}${h < 12 || h === 24 ? "am" : "pm"}`;
  };
  const dayLabel = (s, opts) =>
    parseYmd(s).toLocaleDateString(undefined, opts || { weekday: "long", day: "numeric", month: "long" });
  const rawColor = (c) => (/^#[0-9a-fA-F]{3,8}$/.test(c || "") ? c : "#6b7392");
  const cap = (s) => s.charAt(0).toUpperCase() + s.slice(1);
  const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;
  const projName = (p) => String(p || "").replace(/\/+$/, "").split("/").pop() || p;

  function dur(secs) {
    secs = Math.max(0, Math.round(secs || 0));
    if (secs < 60) return `${secs}${NB}s`;
    const h = Math.floor(secs / 3600);
    const m = Math.floor(secs / 60) % 60;
    if (h === 0) return `${m}${NB}m`;
    return `${h}${NB}h ${pad(m)}${NB}m`;
  }
  // Exact length, for sessions: "1 h 02 m 07 s", "4 m 12.418 s".
  function durExact(ms) {
    ms = Math.max(0, Math.round(ms || 0));
    const h = Math.floor(ms / 3600000);
    const m = Math.floor(ms / 60000) % 60;
    const s = Math.floor(ms / 1000) % 60;
    if (h) return `${h}${NB}h ${pad(m)}${NB}m ${pad(s)}${NB}s`;
    if (m) return `${m}${NB}m ${pad(s)}.${pad(ms % 1000, 3)}${NB}s`;
    return `${s}.${pad(ms % 1000, 3)}${NB}s`;
  }
  function durBig(secs) {
    secs = Math.max(0, Math.round(secs || 0));
    const h = Math.floor(secs / 3600);
    const m = Math.floor(secs / 60) % 60;
    if (h === 0) return `${m}<small>m</small>`;
    return `${h}<small>h</small>${pad(m)}<small>m</small>`;
  }
  // A stopwatch: "1:02:07" or "02:07", with milliseconds when asked.
  function stopwatch(ms, withMs) {
    ms = Math.max(0, ms);
    const h = Math.floor(ms / 3600000);
    const m = Math.floor(ms / 60000) % 60;
    const s = Math.floor(ms / 1000) % 60;
    const main = h ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
    return withMs ? `${main}<span class="ms">.${pad(Math.floor(ms % 1000), 3)}</span>` : main;
  }
  const serverNow = () => Date.now() + clockOffset;

  // ---------- theme ----------
  // <html> carries the look (data-theme/palette/dark/accent/theme-cats/density/motion, filled in
  // by the server so there is no flash). themes.css maps it to colours; this code only switches
  // attributes.
  const CAT_SLOTS = ["ai", "development", "social", "video", "messaging", "music", "meetings", "productivity", "learning", "system", "browsing", "other"];
  const catByColor = new Map();
  const learnCats = (list) => {
    for (const c of list || []) if (c && c.name && c.color) catByColor.set(String(c.color).toLowerCase(), c.name);
  };
  const slotFor = (name) => {
    const s = String(name || "").toLowerCase();
    if (CAT_SLOTS.includes(s)) return s;
    let h = 0;
    for (const ch of s) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
    return `x${(h % 4) + 1}`;
  };
  const themedCats = () => root.dataset.themeCats === "on" && root.dataset.palette !== "aizome";
  // A category colour: the palette's slot when "follow theme" is on, else the colour from Settings.
  const safeColor = (c, name) => {
    const hex = rawColor(c);
    if (!themedCats()) return hex;
    const n = name || catByColor.get(hex.toLowerCase());
    return n ? `var(--cat-${slotFor(n)})` : hex;
  };
  const FLAVOR = { black: "Black", paper: "Paper", mocha: "Mocha", macchiato: "Macchiato", frappe: "Frappé", main: "Main", moon: "Moon", night: "Night", latte: "Latte", dawn: "Dawn", fog: "Fog" };
  const look = () => ({
    theme: root.dataset.theme,
    palette: root.dataset.palette,
    dark_flavor: root.dataset.dark,
    accent: root.dataset.accent,
    theme_categories: root.dataset.themeCats === "on",
  });
  const applyLook = (l) => {
    root.dataset.theme = l.theme;
    root.dataset.palette = l.palette;
    root.dataset.dark = l.dark_flavor;
    root.dataset.accent = l.accent;
    root.dataset.themeCats = l.theme_categories ? "on" : "off";
  };
  const motionOK = () =>
    root.dataset.motion === "full" || (root.dataset.motion !== "reduced" && !matchMedia("(prefers-reduced-motion: reduce)").matches);
  // Popovers grow from their trigger; pages settle in. Both short, both skipped for reduced motion.
  function popIn(el) {
    if (motionOK()) el.animate([{ opacity: 0, transform: "scale(0.97)" }, { opacity: 1, transform: "scale(1)" }], { duration: 160, easing: "cubic-bezier(0.23, 1, 0.32, 1)" });
  }
  let enterNext = false;
  function paint(html) {
    view.innerHTML = html;
    if (enterNext) {
      enterNext = false;
      if (motionOK()) view.animate([{ opacity: 0, transform: "translateY(6px)" }, { opacity: 1, transform: "none" }], { duration: 200, easing: "cubic-bezier(0.23, 1, 0.32, 1)" });
    }
  }

  // ---------- requests ----------

  // The session cookie is gone (deleted key, cleared cookies): reload to show the locked page.
  let reloading = false;
  function signedOut(r) {
    if (r.status === 401 && !reloading) {
      reloading = true;
      location.reload();
    }
  }

  async function get(path) {
    const r = await fetch(path, { headers: { accept: "application/json" } });
    signedOut(r);
    const body = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(body.error || `The tracker answered ${r.status}.`);
    return body;
  }

  async function send(method, path, data) {
    const r = await fetch(path, {
      method,
      headers: { "content-type": "application/json", "x-arch-tracker-token": TOKEN },
      body: JSON.stringify(data ?? {}),
    });
    signedOut(r);
    const body = await r.json().catch(() => ({}));
    if (!r.ok) {
      const err = new Error(body.error || `The tracker answered ${r.status}.`);
      err.field = body.field;
      err.status = r.status;
      throw err;
    }
    return body;
  }

  async function loadSettings() {
    settings = await get("/api/settings");
    learnCats(settings.config.categories);
    return settings;
  }

  // A selector that finds the focused element again after a redraw.
  function focusKey() {
    const a = document.activeElement;
    if (!a || !view.contains(a)) return null;
    if (a.id) return `#${CSS.escape(a.id)}`;
    const row = a.closest("[data-id]");
    return row ? `[data-id="${CSS.escape(row.dataset.id)}"] button` : null;
  }

  const errorHtml = (e) =>
    `<p class="empty">Couldn't load this page: ${esc(e.message)}. Check that the tracker is running (systemctl --user status arch-tracker, or without systemd: arch-tracker daemon), then reload.</p>`;

  function head(title, meta = "", actions = "") {
    return `<div class="page-head"><div class="titles"><h1>${title}</h1>${meta ? `<span class="meta">${meta}</span>` : ""}</div>${actions ? `<div class="actions">${actions}</div>` : ""}</div>`;
  }
  function panel(title, body, opts = {}) {
    const aside = opts.href ? `<a class="aside" href="${opts.href}">${esc(opts.aside || "More")}</a>` : opts.aside ? `<span class="aside">${esc(opts.aside)}</span>` : "";
    return `<section class="panel ${opts.w || ""}"><header><h2>${esc(title)}</h2>${aside}</header>${opts.sub ? `<p class="sub">${esc(opts.sub)}</p>` : ""}${body}</section>`;
  }
  function dayNav(date, base) {
    const isToday = date === today();
    return `<button class="btn" type="button" data-go="${addDays(date, -1)}" data-base="${base}" aria-label="Previous day">Previous</button>
      ${isToday ? "" : `<button class="btn" type="button" data-go="${today()}" data-base="${base}">Today</button>`}
      <button class="btn" type="button" data-go="${addDays(date, 1)}" data-base="${base}" ${isToday ? "disabled" : ""} aria-label="Next day">Next</button>`;
  }
  function bindDayNav() {
    view.querySelectorAll("[data-go]").forEach((b) =>
      b.addEventListener("click", () => {
        const go = b.dataset.go;
        const base = b.dataset.base;
        location.hash = go === today() ? `#/${base}` : `#/${base === "today" ? "day" : base}/${go}`;
      }),
    );
  }

  // ---------- shared pieces ----------

  // One-click rules: the ⋯ menu on rows. Apps, sites and terminal programs take a category or a
  // "don't record" rule; projects take a rename or "not a project". Viewers get no menu, and private
  // and hidden rows have no single app or site behind them, so they get none either.
  const RULE_TARGET = { app: "app", site: "site", prog: "program" };
  const canRule = (key) => !(status && status.viewer) && key !== "(private)" && key !== "hidden";
  function ruleButton(rule, key, name, cat) {
    return `<button type="button" class="rowmenu" data-rule="${rule}" data-key="${esc(key)}" data-name="${esc(name)}" data-cat="${esc(cat || "")}" aria-haspopup="menu" aria-label="Rules for ${esc(name)}">⋯</button>`;
  }

  function rowHtml(r, top, prefix, opts = {}) {
    const c = safeColor(r.color);
    const w = (x) => `${((x / top) * 100).toFixed(2)}%`;
    const titles = opts.noTitles ? [] : (r.titles || []).filter((t) => t.title);
    const id = `${prefix}:${r.key}`;
    const open = openRows.has(id);
    let name = r.name || r.key;
    let detail = "";
    if (opts.program) {
      const parts = r.key.split("\u001f");
      name = parts[0];
      detail = parts[1] ? `in ${projName(parts[1])}` : "";
    } else if (r.visible && r.total < r.visible) {
      detail = `${dur(r.visible)} beside other windows`;
    }
    // Sites say which browsers their time came from, once there is more than one.
    const linked = (r.browsers || []).filter((b) => browserById.has(b));
    const tags = (prefix === "site" || prefix === "tsite") && linked.length && knownBrowsers().length > 1
      ? `<span class="btags" title="${esc(linked.map(browserName).join(", "))}">${linked.map((b) => browserIcon(b, "mini")).join("")}</span>`
      : "";
    return `<li class="row" data-id="${esc(id)}" data-open="${open}">
      <button class="rh" type="button" ${titles.length ? `aria-expanded="${open}"` : ""}>
        <span class="rn"><i class="sw" style="--c:${c}"></i><span>${esc(name)}</span>${tags}${detail ? `<em>${esc(detail)}</em>` : ""}</span>
        <span class="rc">${esc(r.category)}</span>
        <span class="rd">${dur(r.total)}</span>
        <span class="rb" aria-hidden="true"><i style="--w:${w(r.active)};--c:${c}"></i><i class="p" style="--w:${w(r.passive)};--c:${c}"></i><i class="k" style="--w:${w(r.call)};--c:${c}"></i></span>
      </button>
      ${RULE_TARGET[prefix] && canRule(r.key) ? ruleButton(prefix, r.key, name, r.category) : ""}
      ${titles.length ? `<div class="rx"><div><ul class="titles">${titles.map((t) => `<li><span>${esc(t.title)}</span><span>${dur(t.secs)}</span></li>`).join("")}</ul></div></div>` : ""}
    </li>`;
  }

  function rowsHtml(list, prefix, opts = {}) {
    const max = opts.max ?? 8;
    list = (list || []).filter((r) => r.total > 0 || (opts.withVisible && r.visible > 0));
    if (!list.length) return `<p class="empty">${esc(opts.empty || "Nothing yet.")}</p>`;
    const top = Math.max(...list.map((r) => r.total), 1);
    const rest = list.length - max;
    return `<ol class="rows">${list.slice(0, max).map((r) => rowHtml(r, top, prefix, opts)).join("")}</ol>${
      rest > 0 && opts.moreLink ? `<p class="more">${rest} more in <a href="${opts.moreLink}">${esc(opts.moreLabel || "Apps and sites")}</a>.</p>` : ""
    }`;
  }

  // Categories, with each one's daily limit (from Settings) when it has one.
  function catsHtml(list, opts = {}) {
    list = (list || []).filter((c) => c.total > 0);
    if (!list.length) return `<p class="empty">No screen time yet.</p>`;
    const total = list.reduce((a, c) => a + c.total, 0) || 1;
    const limits = Object.fromEntries((prefs().categories || []).map((c) => [c.name, (c.goal_mins || 0) * 60]));
    const seg = list.map((c) => `<i style="--w:${((c.total / total) * 100).toFixed(2)}%;--c:${safeColor(c.color, c.name)}" title="${esc(c.name)}"></i>`).join("");
    const items = list
      .map((c) => {
        const lim = opts.limits !== false ? limits[c.name] : 0;
        const bar = lim
          ? `<span class="lim" data-over="${c.total > lim}" title="Limit ${dur(lim)}"><i style="--w:${Math.min(100, (c.total / lim) * 100).toFixed(1)}%;--c:${safeColor(c.color, c.name)}"></i></span>`
          : "";
        const of = lim ? ` <span class="d">of ${dur(lim)}</span>` : "";
        return `<li><span class="cn"><i class="sw" style="--c:${safeColor(c.color, c.name)}"></i><span>${esc(c.name)}</span></span><span class="d">${Math.round((c.total / total) * 100)}%</span><span>${dur(c.total)}${of}</span>${bar}</li>`;
      })
      .join("");
    return `<div class="stack" aria-hidden="true">${seg}</div><ul class="plain cats">${items}</ul>`;
  }

  function agentsHtml(list, empty) {
    list = (list || []).filter((a) => a.focus > 0 || a.busy > 0);
    if (!list.length) return `<p class="empty">${esc(empty)}</p>`;
    const top = Math.max(...list.map((a) => Math.max(a.focus, a.busy)), 1);
    const w = (x) => `${((x / top) * 100).toFixed(2)}%`;
    return list
      .map(
        (a) => `<div class="agent">
        <div class="who"><span>${esc(a.name || a.tool)}</span><em>${esc(a.project ? projName(a.project) : "no project")}</em></div>
        <div class="pair">
          <span>You</span><span class="rb"><i style="--w:${w(a.focus)};--c:var(--text)"></i></span><span class="v">${dur(a.focus)}</span>
          <span>Agent</span><span class="rb"><i style="--w:${w(a.busy)};--c:var(--agent, #b49be8)"></i></span><span class="v">${dur(a.busy)}</span>
        </div>
      </div>`,
      )
      .join("");
  }

  function plainHtml(list, empty, opts = {}) {
    list = (list || []).filter((x) => x.secs > 0);
    if (!list.length) return `<p class="empty">${esc(empty)}</p>`;
    return `<ul class="plain">${list
      .slice(0, opts.max ?? 8)
      .map((x) => `<li><span>${esc(x.name)} <span class="d">${esc(x.detail || "")}</span></span><span>${dur(x.secs)}</span></li>`)
      .join("")}</ul>`;
  }

  // Coding per project: editor and terminal time you focused, and time an agent worked on it.
  function projectsHtml(list, opts = {}) {
    list = (list || []).filter((p) => p.total > 0 || p.agent_busy > 0);
    if (!list.length) return `<p class="empty">${esc(opts.empty || "No coding yet.")}</p>`;
    const top = Math.max(...list.map((p) => Math.max(p.total, p.agent_busy)), 1);
    const w = (x) => `${((x / top) * 100).toFixed(2)}%`;
    return list
      .slice(0, opts.max ?? 50)
      .map((p) => {
        const tools = [...(p.editors || []), ...(p.programs || [])].sort((a, b) => b.secs - a.secs).slice(0, 5);
        const spark = opts.days ? sparkHtml(opts.days, p.key) : "";
        return `<div class="proj" data-id="proj:${esc(p.key)}">${canRule(p.key) ? ruleButton("project", p.key, p.name, "") : ""}
          <div class="top"><b title="${esc(p.key)}">${esc(p.name)}</b><span>${dur(p.total)}</span></div>
          <div class="split" aria-hidden="true"><i class="e" style="--w:${w(p.editor)}"></i><i class="t" style="--w:${w(p.terminal)}"></i></div>
          ${p.agent_busy ? `<div class="split" aria-hidden="true"><i class="a" style="--w:${w(p.agent_busy)}"></i></div>` : ""}
          <div class="meta"><span>Editor <b>${dur(p.editor)}</b></span><span>Terminal <b>${dur(p.terminal)}</b></span>${p.agent_busy ? `<span>Agents worked <b>${dur(p.agent_busy)}</b></span>` : ""}${
            tools.length ? `<span>${tools.map((t) => esc(t.title)).join(", ")}</span>` : ""
          }</div>
          ${spark}
        </div>`;
      })
      .join("");
  }
  function sparkHtml(days, key) {
    const vals = days.map((d) => ((d.projects || []).find((p) => p.key === key) || {}).total || 0);
    const max = Math.max(...vals, 1);
    return `<div class="spark" aria-hidden="true">${vals
      .map((v, i) => (v ? `<i style="--h:${Math.max(8, (v / max) * 100).toFixed(1)}%" title="${esc(dayLabel(days[i].date, { weekday: "short", day: "numeric", month: "short" }))}: ${dur(v)}"></i>` : '<i class="z"></i>'))
      .join("")}</div>`;
  }

  // ---------- the day chart ----------

  const STATE_CLASS = { active: "a", passive: "p", call: "k", idle: "i", excluded: "x" };
  const STATE_WORD = { active: "active", passive: "watching", call: "in a call", idle: "idle, not counted", excluded: "locked, asleep or paused", "": "nothing recorded" };

  function ribbonHtml(d, isToday) {
    const span = d.end_ms - d.start_ms;
    const bars = d.timeline
      .map((b, i) => {
        const cls = STATE_CLASS[b.state] || "e";
        const counted = cls === "a" || cls === "p" || cls === "k";
        const h = counted ? Math.max(7, Math.min(100, (b.counted / 300) * 100)) : 0;
        return `<i class="${cls}" data-i="${i}" style="--h:${h.toFixed(1)}%;--c:${safeColor(b.color, b.category)};--n:${i}"></i>`;
      })
      .join("");
    let needle = "";
    if (isToday) {
      const pct = ((serverNow() - d.start_ms) / span) * 100;
      if (pct >= 0 && pct <= 100) needle = `<span class="needle" style="left:${pct.toFixed(2)}%" title="Now"></span>`;
    }
    // Labels come from the server's local-clock hours: a day when the clocks change has 23 or 25.
    const marks = d.hours && d.hours.length ? d.hours : Array.from({ length: 24 }, (_, h) => ({ start_ms: d.start_ms + h * 3600000, label: `${pad(h)}:00` }));
    const seen = new Set();
    const hours = marks
      .filter((h) => /^\d\d:00$/.test(h.label) && Number(h.label.slice(0, 2)) % 3 === 0 && !seen.has(h.label) && seen.add(h.label))
      .map((h) => `<span style="left:${(((h.start_ms - d.start_ms) / span) * 100).toFixed(3)}%">${esc(hourLabel(h.label))}</span>`);
    hours.push(`<span style="left:100%">${twelve() ? "12" + NB + "am" : "24:00"}</span>`);
    const label = `Day chart: ${dur(d.totals.screen)} on screen, in five-minute bars.`;
    const rise = firstRibbon && motionOK() ? " rise" : "";
    firstRibbon = false;
    return `<div class="ribbon${rise}" id="ribbon" role="slider" tabindex="0" aria-label="${esc(label)} Use the arrow keys to read each bar." aria-valuemin="0" aria-valuemax="${d.timeline.length - 1}" aria-valuenow="0">${bars}${needle}</div>
      <div class="hours" aria-hidden="true">${hours.join("")}</div>
      <p class="readout" id="readout" aria-live="polite">Point at a bar, or focus the chart and use the arrow keys, to see what you were doing.</p>`;
  }

  function bindRibbon(d) {
    const rib = document.getElementById("ribbon");
    const out = document.getElementById("readout");
    if (!rib || !out) return;
    const idle = out.textContent;
    let last = null;
    const show = (i) => {
      const b = d.timeline[i];
      if (!b) return;
      if (last) last.classList.remove("hover");
      last = rib.children[i];
      last.classList.add("hover");
      const what = b.app
        ? `<span>${esc(b.app)}</span>${b.detail ? `<span>${esc(b.detail)}</span>` : ""}<span>${dur(b.counted)} counted</span>`
        : "";
      out.innerHTML = `<b>${hm(b.start_ms)} to ${hm(b.start_ms + 300000)}</b>${what}<span>${esc(STATE_WORD[b.state] ?? "")}</span>`;
    };
    rib.addEventListener("pointermove", (e) => {
      const t = e.target.closest("i[data-i]");
      if (t) show(Number(t.dataset.i));
    });
    // Keyboard: arrows step through five-minute bars, Home/End jump; the readout is announced.
    let cur = null;
    rib.addEventListener("keydown", (e) => {
      const n = d.timeline.length;
      if (!n) return;
      const nowIdx = Math.min(n - 1, Math.max(0, Math.floor((serverNow() - d.start_ms) / 300000)));
      const from = cur ?? nowIdx;
      const to = { ArrowLeft: from - 1, ArrowRight: from + 1, Home: 0, End: n - 1, PageUp: from - 12, PageDown: from + 12 }[e.key];
      if (to === undefined) return;
      e.preventDefault();
      cur = Math.max(0, Math.min(n - 1, to));
      rib.setAttribute("aria-valuenow", String(cur));
      show(cur);
      rib.setAttribute("aria-valuetext", out.textContent);
    });
    const reset = () => {
      if (last) last.classList.remove("hover");
      last = null;
      out.textContent = idle;
    };
    rib.addEventListener("blur", () => {
      cur = null;
      reset();
    });
    rib.addEventListener("pointerleave", () => {
      if (document.activeElement !== rib) reset();
    });
  }

  function bindRows(root) {
    root.addEventListener("click", (e) => {
      const btn = e.target.closest(".rh[aria-expanded]");
      if (btn) {
        const row = btn.closest(".row");
        const open = row.dataset.open !== "true";
        row.dataset.open = String(open);
        btn.setAttribute("aria-expanded", String(open));
        if (open) openRows.add(row.dataset.id);
        else openRows.delete(row.dataset.id);
        return;
      }
      const s = e.target.closest(".sess[aria-expanded]");
      if (s) {
        const open = s.getAttribute("aria-expanded") !== "true";
        s.setAttribute("aria-expanded", String(open));
        if (open) openRows.add(s.dataset.id);
        else openRows.delete(s.dataset.id);
      }
    });
  }

  // ---------- live state ----------

  function stateOf(s) {
    if (!s) return ["", "Connecting"];
    if (s.viewer) return ["paused", "Read-only view"];
    if (s.paused) return ["paused", s.paused_until_ms ? `Paused until ${hm(s.paused_until_ms)}` : "Paused"];
    if (s.suspended) return ["locked", "Asleep"];
    if (s.locked) return ["locked", "Locked"];
    if (s.idle && s.idle.input_idle && (s.media_visible || []).length) return ["watching", "Watching"];
    if (s.mic) return ["call", "In a call"];
    if (s.idle && s.idle.input_idle) return ["idle", "No input"];
    return ["active", "Active"];
  }

  // What the focused window shows, in words: [app, title, details[]].
  function focusParts(f) {
    if (!f) return ["Nothing in focus", "", []];
    const details = [];
    let title = f.title || "";
    if (f.private) {
      details.push("Private window");
      title = "";
    } else if (f.host) details.push(f.host);
    if (f.program) {
      details.push(f.project ? `${f.program} in ${projName(f.project)}` : f.program);
      title = "";
    }
    return [f.app_name || f.app, title, details];
  }

  // Elements with data-since show a running stopwatch from that time; data-ms adds milliseconds.
  // It sleeps until a shown value changes: the next second, or 1/15 s while milliseconds show.
  // (A frame-by-frame loop cost the browser a few percent of a core for a clock.)
  const MS_STEP = 66;
  let ticker = 0;
  function startTicker() {
    clearTimeout(ticker);
    ticker = setTimeout(tick, 0);
  }
  function tick() {
    ticker = 0;
    const els = document.querySelectorAll("[data-since]");
    if (!els.length || document.hidden) return;
    const now = serverNow();
    const showMs = prefs().dashboard.show_ms !== false;
    let next = 1000;
    for (const el of els) {
      const ms = el.dataset.ms === "1" && showMs;
      const run = now - Number(el.dataset.since);
      const v = stopwatch(run, ms);
      if (el._v !== v) {
        el.innerHTML = v;
        el._v = v;
      }
      next = Math.min(next, ms ? MS_STEP : 1000 - (((run % 1000) + 1000) % 1000));
    }
    ticker = setTimeout(tick, next + 4);
  }

  // ---------- Now ----------

  function heroHtml(s) {
    const [st, label] = stateOf(s);
    const f = s.focus;
    const [app, title, details] = focusParts(f);
    const idle = s.idle && s.idle.input_idle && s.idle_since_ms;
    const clock = f
      ? `<div class="clock"><span>On this window</span><div class="timer" data-since="${s.focus_since_ms}" data-ms="1"></div>
         <span>In ${esc(app)} for <b class="timer small" data-since="${s.app_since_ms}"></b></span></div>`
      : idle
        ? `<div class="clock"><span>No input for</span><div class="timer" data-since="${s.idle_since_ms}" data-ms="1"></div></div>`
        : "";
    return `<section class="hero" aria-label="In focus now">
      <div class="who">
        <span class="state" data-s="${st}">${esc(label)}</span>
        <div class="app">${esc(app)}</div>
        ${title ? `<div class="title" title="${esc(title)}">${esc(title)}</div>` : ""}
        ${details.length ? `<div class="detail">${details.map((d) => `<span>${esc(d)}</span>`).join("")}</div>` : ""}
      </div>
      ${clock}
    </section>`;
  }

  function nowPanels(s) {
    const subj = (x) => {
      const [a, t, d] = focusParts(x);
      return `<span class="n">${esc(a)}<em>${esc(d.join(", ") || t)}</em></span>`;
    };
    const visible = (s.visible || []).length
      ? `<ul class="list">${s.visible.map((v) => `<li>${subj(v)}</li>`).join("")}</ul>`
      : '<p class="empty">Only the focused window is on screen.</p>';
    const terms = (s.terminals || []).length
      ? `<ul class="list">${s.terminals
          .map((t) => `<li><span class="n">${esc(t.program || "shell")}<em>${esc(t.project ? projName(t.project) : "")}</em></span>${t.source === "kitty" ? "" : '<span class="v" title="Read from running processes; kitty reports it exactly">estimated</span>'}</li>`)
          .join("")}</ul>`
      : '<p class="empty">No terminal on screen.</p>';
    const agents = (s.agents || []).length
      ? `<ul class="list">${s.agents
          .map((a) => `<li><span class="n">${esc(a.subject.app_name)}<em>${esc(projName(a.subject.project) || "")}</em></span><span class="v"><span class="pill" data-on="${a.busy}">${a.busy ? "Working" : "Waiting"}</span> ${a.cpu_percent.toFixed(1)}% CPU</span></li>`)
          .join("")}</ul>`
      : '<p class="empty">No AI agent is running.</p>';
    const players = (s.players || []).filter((p) => p.playing || p.title);
    const media = players.length || (s.background_audio || []).length
      ? `<ul class="list">${players
          .map((p) => `<li><span class="n">${esc(p.name)}<em>${esc(p.title || p.host || "")}</em></span><span class="v"><span class="pill" data-on="${p.playing}">${p.playing ? "Playing" : "Paused"}</span></span></li>`)
          .join("")}${(s.background_audio || [])
          .map((b) => `<li>${subj(b)}<span class="v">in the background</span></li>`)
          .join("")}</ul>`
      : '<p class="empty">Nothing is playing.</p>';
    const idle = s.idle || {};
    const facts = `<dl class="facts">
      <dt>Input</dt><dd>${idle.input_idle ? (s.idle_since_ms ? `none for <span data-since="${s.idle_since_ms}"></span>` : "none") : "active"}</dd>
      <dt>Microphone</dt><dd>${s.mic ? "in use" : "off"}</dd>
      <dt>Screen</dt><dd>${s.locked ? "locked" : "unlocked"}</dd>
      <dt>Screen kept on</dt><dd>${idle.inhibited ? "yes, by an app (a video or a call)" : "no"}</dd>
      <dt>Tracking</dt><dd>${s.paused ? (s.paused_until_ms ? `paused until ${hm(s.paused_until_ms)}` : "paused") : "on"}</dd>
    </dl>`;
    const src = s.sources || {};
    const ext = src.browser_extension || [];
    const browsers = ext.length || src.plasma_browser_integration
      ? `<ul class="list">${ext
          .map((e) => `<li><span class="n">${e.app ? `<a href="${browserHash(e.app, "1")}">${esc(e.name || "Browser")}</a>` : esc(e.name || "Browser")}<em>${plural(e.windows, "window")}, ${plural(e.tabs, "tab")}</em></span><span class="v"><span class="pill" data-on="${e.alive}">${e.alive ? "Extension connected" : "Extension silent"}</span></span></li>`)
          .join("")}${src.plasma_browser_integration && !ext.some((e) => e.alive) ? `<li><span class="n">Plasma Browser Integration<em>${plural(src.plasma_browser_integration.tabs, "tab")}</em></span><span class="v">used without the extension</span></li>` : ""}</ul>`
      : '<p class="empty">No browser extension is connected.</p>';
    const running = (s.running || []).length
      ? `<div class="tags">${s.running.map((r) => `<span>${esc(r)}</span>`).join("")}</div>`
      : '<p class="empty">Nothing else is running.</p>';
    const u = s.usage || {};
    const health = `<dl class="facts">
      <dt>Memory</dt><dd>${u.rss_bytes ? `${(u.rss_bytes / 1048576).toFixed(1)} MB` : "…"}</dd>
      <dt>CPU</dt><dd>${u.cpu_percent != null ? `${u.cpu_percent.toFixed(1)}% of one core` : "…"}</dd>
      <dt>Windows</dt><dd>${src.kwin ? `${plural(src.kwin.windows, "window")} seen, ${src.kwin.ok ? "up to date" : src.kwin.waiting ? "none reported yet" : "out of date"}` : "unknown"}</dd>
      <dt>Idle detection</dt><dd>${src.idle && src.idle.ok ? "working" : esc((src.idle && src.idle.error) || "not available")}</dd>
      <dt>Lock and sleep</dt><dd>${src.logind && src.logind.ok ? "working" : "not available"}</dd>
      <dt>Started</dt><dd>${s.started_ms ? esc(hm(s.started_ms)) : "–"}</dd>
      <dt>Version</dt><dd>${esc(s.version || "")}</dd>
    </dl>`;
    // Panels with nothing to show fold into one quiet line at the bottom, so the page shows
    // what is going on instead of a wall of empty cards.
    const cards = [
      ["Beside it", visible, { w: "w4", aside: `${(s.visible || []).length} visible`, sub: "Other windows you can see. Visible time, not screen time." }],
      ["Terminals", terms, { w: "w4" }],
      ["AI agents", agents, { w: "w4" }],
      ["Media", media, { w: "w4" }],
      ["Input and session", facts, { w: "w4" }],
      ["Browsers", browsers, { w: "w4", sub: "Where tab names and sites come from." }],
    ];
    const isEmpty = (body) => body.startsWith('<p class="empty">');
    const quiet = cards.filter(([, b]) => isEmpty(b)).map(([, b]) => b.replace(/<[^>]+>/g, "").replace(/\.$/, ""));
    const shown = cards.filter(([, b]) => !isEmpty(b));
    shown.push(["Tracker", health, { w: "w4", sub: "The tracker itself." }]);
    // Three small cards to a row; Running apps takes what the last row leaves, or a row of its own.
    const left = (3 - (shown.length % 3)) % 3;
    return [
      ...shown.map(([t, b, o]) => panel(t, b, o)),
      panel("Running apps", running, { w: left ? `w${left * 4}` : "w12", aside: `${(s.running || []).length} open`, sub: "Open, even in the tray. Never counted as use." }),
      quiet.length ? `<p class="quiet">${quiet.map(esc).join(" · ")}</p>` : "",
    ].join("");
  }

  let nowKey = "";
  function renderNow(force) {
    if (currentPage !== "now" || !status) return;
    const hero = document.getElementById("nowhero");
    const grid = document.getElementById("nowgrid");
    if (!hero || !grid) return;
    // Redraw only when something shown changed (the status also carries clocks).
    const { now_ms, server_ms, ...rest } = status;
    const key = JSON.stringify(rest);
    if (!force && key === nowKey) return;
    nowKey = key;
    hero.innerHTML = heroHtml(status);
    grid.innerHTML = nowPanels(status);
    startTicker();
  }

  async function loadNowDay(gen) {
    const box = document.getElementById("nowday");
    if (!box) return;
    let d;
    try {
      d = await get(`/api/day?date=${today()}`);
    } catch {
      return;
    }
    if (stale(gen)) return;
    const t = d.totals;
    const st = d.stats || {};
    box.innerHTML = `<div class="figures">
      <div><span>On screen today</span><b>${dur(t.screen)}</b></div>
      <div><span>Active</span><b>${dur(t.active)}</b></div>
      <div><span>Sessions</span><b>${st.sessions ?? 0}</b></div>
      <div><span>Deep work</span><b>${dur(st.deep_work)}</b></div>
      <div><span>App switches</span><b>${st.switches ?? 0}</b></div>
      <div><span>Agents worked</span><b>${dur(t.agent_busy)}</b></div>
    </div>`;
  }

  function pageNow(gen) {
    nowKey = "";
    paint(head("Now", "Live: updates the moment your focus changes.", '<a class="btn" href="#/timeline">Timeline</a>') + '<div id="nowhero"></div><div class="grid" id="nowgrid"></div><div id="nowday"></div>');
    renderNow(true);
    loadNowDay(gen);
    refreshTimer = setInterval(() => !document.hidden && loadNowDay(renderGen), 60000);
  }

  // ---------- Today ----------

  function nowStripHtml(s) {
    if (!s || s.viewer) return "";
    const [st, label] = stateOf(s);
    const [app, title, details] = focusParts(s.focus);
    const line = [...details, title].filter(Boolean).join(", ");
    return `<a class="nowstrip" href="#/now" id="nowstrip"><span class="state" data-s="${st}">${esc(label)}</span>
      <span class="what"><b>${esc(app)}</b>${line ? `<span>${esc(line)}</span>` : ""}</span>
      ${s.focus ? `<span class="timer small" data-since="${s.focus_since_ms}" data-ms="1"></span>` : ""}</a>`;
  }
  function renderNowStrip() {
    const el = document.getElementById("nowstrip");
    if (!el || !status) return;
    const html = nowStripHtml(status);
    const tmp = document.createElement("div");
    tmp.innerHTML = html;
    const next = tmp.firstElementChild;
    if (next && el.outerHTML !== next.outerHTML) el.replaceWith(next);
    startTicker();
  }

  function kpisHtml(d) {
    const t = d.totals;
    const st = d.stats || {};
    const goal = st.goal_secs || 0;
    const goalBar = goal
      ? `<div class="goal" data-over="${t.screen > goal}" title="Daily goal ${dur(goal)}"><i style="--w:${Math.min(100, (t.screen / goal) * 100).toFixed(1)}%"></i></div><em>${t.screen > goal ? `${dur(t.screen - goal)} over` : `${dur(goal - t.screen)} left`} of your ${dur(goal)} goal</em>`
      : "";
    const first = st.first_ms ? hm(st.first_ms) : "–";
    const last = st.last_ms ? `until ${hm(st.last_ms)}` : "";
    return `<div class="kpis">
      <div class="kpi lead"><span>On screen</span><b>${durBig(t.screen)}</b>${goalBar}</div>
      <div class="kpi"><span>Active</span><b>${dur(t.active)}</b></div>
      <div class="kpi"><span>Watching</span><b>${dur(t.passive)}</b></div>
      <div class="kpi"><span>Calls</span><b>${dur(t.call)}</b></div>
      <div class="kpi"><span>Sessions</span><b>${st.sessions ?? 0}</b><em>${st.switches ?? 0} app switches</em></div>
      <div class="kpi"><span>Deep work</span><b>${dur(st.deep_work)}</b><em>${st.deep_sessions ?? 0} ${st.deep_sessions === 1 ? "stretch" : "stretches"}</em></div>
      <div class="kpi"><span>First activity</span><b>${first}</b><em>${last}</em></div>
    </div>`;
  }

  function focusFacts(d) {
    const st = d.stats || {};
    if (!st.sessions) return '<p class="empty">No sessions yet.</p>';
    return `<dl class="facts">
      <dt>Longest stretch</dt><dd>${dur(st.longest)}${st.longest_app ? `, mostly in ${esc(st.longest_app)}` : ""}</dd>
      <dt>Average session</dt><dd>${dur(st.avg_session)}</dd>
      <dt>Busiest hour</dt><dd>${st.peak_hour ? esc(hourLabel(st.peak_hour)) : "–"}</dd>
      <dt>First activity</dt><dd>${st.first_ms ? clock(st.first_ms, true) : "–"}</dd>
      <dt>Last activity</dt><dd>${st.last_ms ? clock(st.last_ms, true) : "–"}</dd>
      <dt>Visible beside focus</dt><dd>${dur(d.totals.visible)}</dd>
      <dt>Background audio</dt><dd>${dur(d.totals.background_audio)}</dd>
    </dl>`;
  }

  async function pageDay(date, quiet, gen) {
    currentDay = date;
    const isToday = date === today();
    let d;
    try {
      d = await get(`/api/day?date=${encodeURIComponent(date)}`);
    } catch (e) {
      if (!stale(gen) && !quiet) paint(errorHtml(e));
      return;
    }
    if (stale(gen) || currentDay !== date) return;
    learnCats(d.categories);
    const usedNames = new Set(d.apps.filter((a) => a.total >= 60).map((a) => a.name));
    const unused = d.running.filter((r) => !usedNames.has(r.name));
    const t = d.totals;
    const y = window.scrollY;
    const keep = focusKey();
    const title = isToday ? "Today" : esc(dayLabel(date, { weekday: "long" }));
    paint(`
      ${head(title, esc(dayLabel(date, { day: "numeric", month: "long", year: "numeric" })), dayNav(date, "today"))}
      ${isToday ? nowStripHtml(status) : ""}
      ${kpisHtml(d)}
      <section class="panel w12" aria-label="The day in five-minute bars">
        <header><h2>Your day</h2><div class="legend">
          <span><i class="key"></i>Active<b>${dur(t.active)}</b></span>
          <span><i class="key p"></i>Watching<b>${dur(t.passive)}</b></span>
          <span><i class="key c"></i>Calls<b>${dur(t.call)}</b></span>
          <span><i class="key i"></i>Idle<b>${dur(t.idle_removed)}</b></span>
        </div></header>
        ${ribbonHtml(d, isToday)}
      </section>
      ${t.screen === 0 ? `<p class="empty">${isToday ? "Nothing counted yet today. This page fills in as you work." : "Nothing was recorded on this day."}</p>` : ""}
      <div class="grid">
        ${panel("Categories", catsHtml(d.categories), { w: "w5" })}
        ${panel("Apps", rowsHtml(d.apps, "app", { moreLink: "#/apps/1", empty: "No apps used yet." }), { w: "w7", href: "#/apps/1", aside: "All apps" })}
        ${panel("Sites", rowsHtml(d.sites, "site", { moreLink: "#/apps/1", empty: "No browsing yet." }), { w: "w7", sub: "Each subdomain is its own row. Open one to see page titles." })}
        ${panel("Projects", projectsHtml(d.projects, { max: 6, empty: "No coding yet today." }), { w: "w5", href: `#/projects/1`, aside: "All projects" })}
        ${panel("Focus", focusFacts(d), { w: "w4", href: isToday ? "#/timeline" : `#/timeline/${date}`, aside: "Sessions" })}
        ${panel("AI agents", agentsHtml(d.agents, "No AI agents ran on this day."), { w: "w4", sub: "You: time their terminal had your focus. Agent: time it worked, wherever you were." })}
        ${panel("In the terminal", rowsHtml(d.programs, "prog", { program: true, noTitles: true, max: 6, empty: "No terminal programs yet." }), { w: "w4" })}
        ${panel("Background listening", plainHtml(d.background_audio, "Nothing played in the background."), { w: "w6", sub: "Audio while you looked at something else. Not screen time." })}
        ${panel("Running, not used", plainHtml(unused, "Every running app was used.", { max: 12 }), { w: "w6", sub: "Open in the background or tray, never counted as screen time." })}
      </div>`);
    if (quiet) window.scrollTo(0, y);
    bindRibbon(d);
    bindDayNav();
    startTicker();
    if (keep) view.querySelector(keep)?.focus({ preventScroll: true });
    if (isToday && !quiet) {
      clearInterval(refreshTimer);
      refreshTimer = setInterval(refreshToday, 60000);
    }
  }

  function refreshToday() {
    if (document.hidden || !currentDay) return;
    // Past midnight the page for "today" is yesterday's: route again to show the new day.
    if (currentDay !== today()) route();
    else if (currentPage === "today") pageDay(currentDay, true, renderGen);
    else if (currentPage === "timeline") pageTimeline(currentDay, true, renderGen);
  }

  // ---------- Timeline ----------

  let tlFilter = "all";
  let tlQuery = "";
  let tlShort = false; // sessions under 10 s are hidden unless asked for
  let tlBrowser = ""; // only this browser's sessions, when set
  const SHORT_SECS = 10;
  const TL_FILTERS = [
    ["all", "All"],
    ["app", "Apps"],
    ["site", "Sites"],
    ["code", "Coding"],
  ];
  function tlMatch(s) {
    if (!tlShort && s.counted < SHORT_SECS) return false;
    if (tlBrowser && s.browser !== tlBrowser) return false;
    if (tlFilter === "app" && s.kind !== "app") return false;
    if (tlFilter === "site" && s.kind !== "site") return false;
    if (tlFilter === "code" && s.kind !== "terminal" && s.kind !== "editor") return false;
    if (!tlQuery) return true;
    const q = tlQuery.toLowerCase();
    return [s.app_name, s.detail, s.title, s.project, s.category].some((x) => String(x || "").toLowerCase().includes(q));
  }
  function sessHtml(s) {
    const id = `sess:${s.start_ms}`;
    const open = openRows.has(id);
    const c = safeColor(s.color, s.category);
    const tot = Math.max(1, s.counted);
    const w = (x) => `${((x / tot) * 100).toFixed(2)}%`;
    const line = [s.detail, s.project ? `project ${s.project}` : "", s.title].filter(Boolean).join(", ");
    return `<button type="button" class="sess" data-id="${esc(id)}" aria-expanded="${open}" style="--c:${c}">
        <span class="t">${clockMs(s.start_ms)} <span class="to">to</span> ${clockMs(s.end_ms)}</span>
        <span class="w"><b>${s.browser ? browserIcon(s.browser, "mini") : s.kind === "terminal" && AGENT_MARK[s.detail] ? agentIcon(s.detail, "mini") : ""}${esc(s.app_name)}</b>${line ? `<span>${esc(line)}</span>` : ""}</span>
        <span class="d">${dur(s.counted)}</span>
        <span class="mix" aria-hidden="true"><i style="--w:${w(s.active)};--c:${c}"></i><i class="p" style="--w:${w(s.passive)};--c:${c}"></i><i class="k" style="--w:${w(s.call)};--c:${c}"></i></span>
      </button>
      <div class="sess-x"><div><dl class="facts">
        <dt>Started</dt><dd>${clockMs(s.start_ms)}</dd>
        <dt>Ended</dt><dd>${clockMs(s.end_ms)}</dd>
        <dt>From first to last</dt><dd>${durExact(s.end_ms - s.start_ms)}</dd>
        <dt>Counted</dt><dd>${dur(s.counted)}: active ${dur(s.active)}, watching ${dur(s.passive)}, calls ${dur(s.call)}</dd>
        <dt>Category</dt><dd>${esc(s.category || "Other")}</dd>
        ${s.project ? `<dt>Project</dt><dd>${esc(s.project)}</dd>` : ""}
        ${s.title ? `<dt>Window</dt><dd>${esc(s.title)}</dd>` : ""}
      </dl></div></div>`;
  }
  function tlListHtml(d) {
    const all = d.sessions || [];
    const list = all.filter(tlMatch);
    const short = all.filter((s) => s.counted < SHORT_SECS).length;
    const note = document.getElementById("tlnote");
    if (note) note.textContent = !tlShort && short ? `${short} sessions under ${SHORT_SECS} seconds are hidden.` : "";
    if (!list.length) return `<p class="empty">${all.length ? "No session matches." : "No sessions on this day."}</p>`;
    const groups = new Map();
    for (const s of list) {
      const h = new Date(s.start_ms);
      h.setMinutes(0, 0, 0);
      const k = h.getTime();
      if (!groups.has(k)) groups.set(k, []);
      groups.get(k).push(s);
    }
    return [...groups.entries()]
      .map(([k, ss]) => `<div class="tl-hour"><span>${esc(hm(k))}</span><span>${dur(ss.reduce((a, s) => a + s.counted, 0))}</span></div>${ss.map(sessHtml).join("")}`)
      .join("");
  }
  let tlDay = null;
  async function pageTimeline(date, quiet, gen) {
    currentDay = date;
    const isToday = date === today();
    let d;
    try {
      d = await get(`/api/day?date=${encodeURIComponent(date)}`);
    } catch (e) {
      if (!stale(gen) && !quiet) paint(errorHtml(e));
      return;
    }
    if (stale(gen) || currentDay !== date) return;
    tlDay = d;
    learnCats(d.categories);
    const dayBrowsers = [...new Set((d.sessions || []).map((s) => s.browser).filter((b) => browserById.has(b)))];
    if (!dayBrowsers.includes(tlBrowser)) tlBrowser = "";
    const st = d.stats || {};
    const y = window.scrollY;
    const keep = focusKey();
    paint(`
      ${head("Timeline", esc(dayLabel(date, { weekday: "long", day: "numeric", month: "long" })), dayNav(date, "timeline"))}
      <div class="figures">
        <div><span>Sessions</span><b>${st.sessions ?? 0}</b></div>
        <div><span>On screen</span><b>${dur(d.totals.screen)}</b></div>
        <div><span>Deep work</span><b>${dur(st.deep_work)}</b></div>
        <div><span>Longest stretch</span><b>${dur(st.longest)}</b></div>
        <div><span>App switches</span><b>${st.switches ?? 0}</b></div>
      </div>
      <div class="tl-tools">
        <div class="chips" role="group" aria-label="Show">${TL_FILTERS.map(([v, l]) => `<button type="button" class="chip" data-tl="${v}" aria-pressed="${tlFilter === v}">${l}</button>`).join("")}
          <button type="button" class="chip" id="tlshort" aria-pressed="${tlShort}">Short ones</button>
          ${dayBrowsers.map((b) => `<button type="button" class="chip bchip" data-tlb="${esc(b)}" aria-pressed="${tlBrowser === b}" title="Only ${esc(browserName(b))}">${browserIcon(b, "mini")}${esc(browserName(b))}</button>`).join("")}</div>
        <input type="search" id="tlq" placeholder="Search apps, sites, titles" value="${esc(tlQuery)}" aria-label="Search sessions">
      </div>
      <p class="sub">Each row is a stretch on one app, site or project, timed to the millisecond. Breaks under ${dur(prefs().insights.session_gap_secs || 60)} don't split a session. <span id="tlnote"></span></p>
      <div class="tl" id="tl"></div>`);
    document.getElementById("tl").innerHTML = tlListHtml(d);
    if (quiet) window.scrollTo(0, y);
    bindDayNav();
    view.querySelectorAll("[data-tl]").forEach((b) =>
      b.addEventListener("click", () => {
        tlFilter = b.dataset.tl;
        view.querySelectorAll("[data-tl]").forEach((x) => x.setAttribute("aria-pressed", String(x === b)));
        document.getElementById("tl").innerHTML = tlListHtml(tlDay);
      }),
    );
    view.querySelectorAll("[data-tlb]").forEach((b) =>
      b.addEventListener("click", () => {
        tlBrowser = tlBrowser === b.dataset.tlb ? "" : b.dataset.tlb;
        view.querySelectorAll("[data-tlb]").forEach((x) => x.setAttribute("aria-pressed", String(x.dataset.tlb === tlBrowser)));
        document.getElementById("tl").innerHTML = tlListHtml(tlDay);
      }),
    );
    document.getElementById("tlshort").addEventListener("click", (e) => {
      tlShort = !tlShort;
      e.currentTarget.setAttribute("aria-pressed", String(tlShort));
      document.getElementById("tl").innerHTML = tlListHtml(tlDay);
    });
    document.getElementById("tlq").addEventListener("input", (e) => {
      tlQuery = e.target.value.trim();
      document.getElementById("tl").innerHTML = tlListHtml(tlDay);
    });
    if (keep) view.querySelector(keep)?.focus({ preventScroll: true });
    if (isToday && !quiet) {
      clearInterval(refreshTimer);
      refreshTimer = setInterval(refreshToday, 60000);
    }
  }

  // ---------- browsers ----------

  // Every browser the extension connected from or that has site history (from /api/browsers),
  // most used first; the sidebar lists them under Browsers.
  let browserList = [];
  const browserById = new Map();
  const ALL_ID = "all";
  const UNKNOWN_ID = "unknown";
  const GROUP_NAME = { browser: "Browser pages", local: "Local", unknown: "Tab not known", private: "Private windows" };
  const ICON_ALL =
    '<svg class="ico %c" viewBox="0 0 24 24" aria-hidden="true"><rect x="3.5" y="5" width="17" height="14" rx="3"/><path d="M3.5 9.5h17"/><circle cx="6.6" cy="7.25" r=".5"/><circle cx="8.7" cy="7.25" r=".5"/></svg>';
  const ICON_GLOBE =
    '<svg class="ico %c" viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="8.5"/><path d="M3.5 12h17M12 3.5c2.6 2.4 3.9 5.2 3.9 8.5s-1.3 6.1-3.9 8.5c-2.6-2.4-3.9-5.2-3.9-8.5S9.4 5.9 12 3.5z"/></svg>';
  const noIcon = new Set();
  function browserName(id) {
    if (id === ALL_ID) return "All browsers";
    const b = browserById.get(id);
    return b ? b.name : id === UNKNOWN_ID ? "Unknown browser" : id;
  }
  // The browser's own icon (from the icon theme); its first letter when it has none.
  function browserIcon(id, cls = "") {
    if (id === ALL_ID) return ICON_ALL.replace("%c", cls);
    if (id === UNKNOWN_ID) return ICON_GLOBE.replace("%c", cls);
    const letter = esc((browserName(id).match(/[a-z0-9]/i) || ["?"])[0].toUpperCase());
    if (noIcon.has(id)) return '<span class="bico letter ' + cls + '" aria-hidden="true">' + letter + "</span>";
    return '<img class="bico ' + cls + '" src="/api/icon/' + encodeURIComponent(id) + '" alt="" decoding="async" data-bid="' + esc(id) + '" data-letter="' + letter + '">';
  }
  document.addEventListener(
    "error",
    (e) => {
      const img = e.target;
      if (!(img instanceof HTMLImageElement) || !img.classList.contains("bico")) return;
      noIcon.add(img.dataset.bid);
      const s = document.createElement("span");
      s.className = img.className + " letter";
      s.setAttribute("aria-hidden", "true");
      s.textContent = img.dataset.letter || "?";
      img.replaceWith(s);
    },
    true,
  );
  const knownBrowsers = () => browserList;
  const browserHash = (id, n, date) => "#/browser/" + encodeURIComponent(id) + "/" + (n || "1") + (date && date !== today() ? "/" + date : "");

  async function loadBrowsers() {
    const first = !browserList.length;
    try {
      browserList = await get("/api/browsers");
    } catch {
      return;
    }
    browserById.clear();
    for (const b of browserList) browserById.set(b.id, b);
    renderBrowserNav();
    // Pages drawn before the list arrived show browser names and icons once it is here.
    if (first && browserList.length && ["today", "apps", "trends", "timeline"].includes(currentPage)) route(true);
  }

  function connectedBrowsers() {
    const ext = (status && status.sources && status.sources.browser_extension) || [];
    return new Set(ext.filter((e) => e.alive && e.app).map((e) => e.app));
  }

  // The sidebar's Browsers group: All browsers first, then each browser with today's time and a
  // dot that is lit while its extension is connected.
  const navBrowsers = document.getElementById("navbrowsers");
  const navBHead = document.getElementById("navbhead");
  const navBList = document.getElementById("navblist");
  function setBrowsersOpen(open) {
    navBHead.setAttribute("aria-expanded", String(open));
    navBList.hidden = !open;
    localStorage.setItem("rail-browsers", open ? "" : "closed");
    requestAnimationFrame(moveGlide);
  }
  navBHead.addEventListener("click", () => setBrowsersOpen(navBHead.getAttribute("aria-expanded") !== "true"));
  if (localStorage.getItem("rail-browsers") === "closed") {
    navBHead.setAttribute("aria-expanded", "false");
    navBList.hidden = true;
  }
  let navKey = "";
  function renderBrowserNav() {
    const shown = browserList.filter((b) => !b.hidden);
    const on = connectedBrowsers();
    const key = JSON.stringify([shown.map((b) => [b.id, b.name, b.today, b.linked]), [...on]]);
    if (key === navKey) return;
    navKey = key;
    navBrowsers.hidden = !shown.length;
    const link = (id, name, secs, dot) =>
      '<a href="' + browserHash(id, "1") + '" data-route="browser:' + esc(id) + '" title="' + esc(name) + '"><span class="bwrap">' + browserIcon(id) + dot + "</span><span>" + esc(name) + "</span>" +
      (secs ? '<em class="bt">' + dur(secs) + "</em>" : "") + "</a>";
    const dot = (b) => (b.linked || on.has(b.id) ? '<i class="bdot" data-on="' + on.has(b.id) + '" title="' + (on.has(b.id) ? "Extension connected" : "Extension not connected") + '"></i>' : "");
    const total = shown.reduce((a, b) => a + b.today, 0);
    navBList.innerHTML = (shown.length > 1 ? link(ALL_ID, "All browsers", total, "") : "") + shown.map((b) => link(b.id, b.name, b.today, dot(b))).join("");
    markNav();
    requestAnimationFrame(moveGlide);
  }

  // ---------- a browser's page ----------

  let bState = null; // { id, n, date, r, d }
  let bView = "order"; // visits in order (the log) or by site
  let bShort = false;
  let bQuery = "";
  let bAllSites = false;

  const titlesHtml = (list) => {
    const t = (list || []).filter((x) => x.title);
    return t.length ? '<ul class="titles">' + t.map((x) => "<li><span>" + esc(x.title) + "</span><span>" + dur(x.secs) + "</span></li>").join("") + "</ul>" : "";
  };
  // When in the day a site was used: 24 bars, one per hour.
  function hoursStrip(hours, c) {
    const max = Math.max(...(hours || []), 0);
    if (!max) return "";
    return (
      '<span class="hstrip" aria-hidden="true" style="--c:' + c + '">' +
      hours.map((v, i) => "<i" + (v ? ' style="--h:' + Math.max(14, (v / max) * 100).toFixed(0) + '%"' : ' class="z"') + ' title="' + esc(hourLabel(pad(i) + ":00")) + ": " + dur(v) + '"></i>').join("") +
      "</span>"
    );
  }
  function treeRow(o) {
    const open = openRows.has(o.id);
    const w = (x) => ((x / o.top) * 100).toFixed(2) + "%";
    const vis = o.visible && o.total < o.visible ? dur(o.visible) + " beside other windows" : "";
    const note = [o.detail, vis].filter(Boolean).join(", ");
    return (
      '<li class="row" data-id="' + esc(o.id) + '" data-open="' + open + '"><button class="rh" type="button" ' + (o.inner ? 'aria-expanded="' + open + '"' : "") + ">" +
      '<span class="rn"><i class="sw" style="--c:' + o.c + '"></i><span>' + esc(o.name) + "</span>" + (o.tags || "") + (note ? "<em>" + esc(note) + "</em>" : "") + "</span>" +
      '<span class="rc">' + (o.strip || "") + "<span>" + esc(o.cat || "") + "</span></span>" +
      '<span class="rd">' + dur(o.total) + "</span>" +
      '<span class="rb" aria-hidden="true"><i style="--w:' + w(o.active) + ";--c:" + o.c + '"></i><i class="p" style="--w:' + w(o.passive) + ";--c:" + o.c + '"></i><i class="k" style="--w:' + w(o.call) + ";--c:" + o.c + '"></i></span>' +
      "</button>" + (o.rule || "") + (o.inner ? '<div class="rx"><div>' + o.inner + "</div></div>" : "") + "</li>"
    );
  }
  const groupKey = (group, domain, host) => (group === "site" ? "d:" + (domain || host) : "g:" + group);
  const groupName = (group, domain, host) => (group === "site" ? domain || host : GROUP_NAME[group] || group);
  // Sites by domain (youtube.com holds music.youtube.com and www.youtube.com); the browser's own
  // pages, local servers and unnamed tabs in groups of their own.
  function siteGroups(sites) {
    const groups = new Map();
    for (const s of sites || []) {
      if (!(s.total > 0 || s.visible > 0)) continue;
      const g = s.group || "site";
      const k = groupKey(g, s.domain, s.host);
      if (!groups.has(k)) groups.set(k, { key: k, group: g, name: groupName(g, s.domain, s.host), total: 0, visible: 0, active: 0, passive: 0, call: 0, app_secs: 0, hours: new Array(24).fill(0), hosts: [], cats: new Map() });
      const x = groups.get(k);
      x.total += s.total;
      x.visible += s.visible;
      x.active += s.active;
      x.passive += s.passive;
      x.call += s.call;
      x.app_secs += s.app_secs || 0;
      (s.hours || []).forEach((v, i) => (x.hours[i] += v));
      x.hosts.push(s);
      const c = s.category + "\u001f" + s.color;
      x.cats.set(c, (x.cats.get(c) || 0) + s.total + s.visible / 1000);
    }
    return [...groups.values()]
      .map((x) => {
        const [category, color] = [...x.cats.entries()].sort((a, b) => b[1] - a[1])[0][0].split("\u001f");
        return { ...x, category, color };
      })
      .sort((a, b) => b.total - a.total || b.visible - a.visible || a.name.localeCompare(b.name));
  }
  const appTag = (secs) => (secs ? '<em class="tag">installed app</em>' : "");
  function sitesTreeHtml(sites, bid) {
    const groups = siteGroups(sites);
    if (!groups.length) return '<p class="empty">No browsing in this period.</p>';
    const max = bAllSites ? groups.length : 40;
    const top = Math.max(...groups.map((g) => g.total), 1);
    const rows = groups.slice(0, max).map((g) => {
      const c = safeColor(g.color, g.category);
      const rule = g.group === "site" && canRule(g.name) ? ruleButton("site", g.name, g.name, g.category) : "";
      const one = g.hosts.length === 1 ? g.hosts[0] : null;
      let inner;
      let detail = "";
      if (one) {
        if (one.host && one.host !== g.name) detail = one.host;
        inner = titlesHtml(one.titles);
      } else {
        detail = plural(g.hosts.length, g.group === "site" ? "subdomain" : "page");
        const subTop = Math.max(...g.hosts.map((h) => h.total), 1);
        inner =
          '<ol class="rows sub">' +
          g.hosts
            .map((h) => {
              const hc = safeColor(h.color, h.category);
              return treeRow({
                id: "bhost:" + bid + ":" + h.host, name: h.host || GROUP_NAME.unknown, tags: appTag(h.app_secs), c: hc, cat: h.category, total: h.total, visible: h.visible,
                active: h.active, passive: h.passive, call: h.call, top: subTop, strip: hoursStrip(h.hours, hc), inner: titlesHtml(h.titles),
                rule: h.host && g.group !== "unknown" && canRule(h.host) ? ruleButton("site", h.host, h.host, h.category) : "",
              });
            })
            .join("") +
          "</ol>";
      }
      return treeRow({ id: "bsite:" + bid + ":" + g.key, name: g.name, detail, tags: appTag(g.app_secs), c, cat: g.category, total: g.total, visible: g.visible, active: g.active, passive: g.passive, call: g.call, top, strip: hoursStrip(g.hours, c), inner, rule });
    });
    const rest = groups.length - max;
    return '<ol class="rows">' + rows.join("") + "</ol>" + (rest > 0 ? '<p class="more"><button type="button" class="btn ghost" id="ballsites">Show all ' + groups.length + " sites</button></p>" : "");
  }
  function timeBars(values, labels) {
    const max = Math.max(...values, 0);
    if (!max) return '<p class="empty">Nothing in this period.</p>';
    return (
      '<div class="cbars tbars" aria-hidden="true">' + values.map((v, i) => '<i style="--h:' + (v ? Math.max(2, (v / max) * 100).toFixed(1) : 0) + '%" title="' + esc(labels[i]) + ": " + dur(v) + '"></i>').join("") +
      '</div><div class="cbars-x"><span>' + esc(labels[0]) + "</span><span>top " + dur(max) + "</span><span>" + esc(labels[labels.length - 1]) + "</span></div>"
    );
  }
  function sharesHtml(list, n) {
    list = (list || []).filter((b) => b.total > 0 || b.visible > 0);
    if (!list.length) return '<p class="empty">No browsing in this period.</p>';
    const top = Math.max(...list.map((b) => b.total), 1);
    const sum = list.reduce((a, b) => a + b.total, 0) || 1;
    return (
      '<ol class="rows">' +
      list
        .map(
          (b) =>
            '<li class="row"><a class="rh" href="' + browserHash(b.id, n) + '"><span class="rn">' + browserIcon(b.id) + "<span>" + esc(b.name) + "</span>" + (b.visible > b.total ? "<em>" + dur(b.visible) + " beside other windows</em>" : "") +
            '</span><span class="rc">' + Math.round((b.total / sum) * 100) + '%</span><span class="rd">' + dur(b.total) + '</span><span class="rb" aria-hidden="true"><i style="--w:' + ((b.total / top) * 100).toFixed(2) + '%;--c:var(--shu)"></i></span></a></li>',
        )
        .join("") +
      "</ol>"
    );
  }
  function whenLabel(ms) {
    const d = ymd(new Date(ms));
    return d === today() ? "at " + hm(ms) : dayLabel(d, { day: "numeric", month: "short" }) + ", " + hm(ms);
  }
  // Live: is its extension connected, how much is open, and the tab in front of you.
  function browserLiveHtml(id) {
    const s = status;
    if (id === UNKNOWN_ID) return '<p class="sub">Time that older versions of arch-tracker could not tie to a browser, mostly background audio. Nothing new is filed here.</p>';
    if (s && s.viewer) return "";
    const ext = ((s && s.sources && s.sources.browser_extension) || []).filter((e) => e.app && (id === ALL_ID || e.app === id));
    const alive = ext.filter((e) => e.alive);
    const b = browserById.get(id);
    const ids = id === ALL_ID ? new Set(browserList.map((x) => x.id)) : new Set([id]);
    const f = s && s.focus;
    const parts = [];
    parts.push(alive.length ? '<span class="pill" data-on="true">Extension connected</span>' : '<span class="pill">' + (ext.length ? "Extension silent" : "Extension not connected") + "</span>");
    if (alive.length) {
      const wins = alive.reduce((a, e) => a + (e.windows || 0), 0);
      const tabs = alive.reduce((a, e) => a + (e.tabs || 0), 0);
      parts.push("<span>" + plural(wins, "window") + " and " + plural(tabs, "tab") + " open" + (id === ALL_ID && alive.length > 1 ? " in " + plural(alive.length, "browser") : "") + "</span>");
    } else if (b && b.last_ms) parts.push("<span>Last connected " + esc(whenLabel(b.last_ms)) + "</span>");
    if (f && ids.has(f.app)) {
      const what = f.private ? "a private window" : f.host || f.app_name;
      parts.push('<span class="now-on">Now on <b>' + esc(what) + "</b>" + (f.title && !f.private ? " <em>" + esc(f.title) + "</em>" : "") + ' <span class="clock" data-since="' + s.focus_since_ms + '"></span></span>');
    }
    return '<div class="blive">' + parts.join("") + "</div>";
  }
  function renderBrowserLive() {
    const el = document.getElementById("blive");
    if (!el || !bState) return;
    const html = browserLiveHtml(bState.id);
    if (el._h !== html) {
      el._h = html;
      el.innerHTML = html;
      startTicker();
    }
  }

  // What came before or after a visit, in words.
  function neighborText(x, from) {
    let t;
    if (x.kind === "site") t = x.detail === "Private window" ? "a private window" : x.detail;
    else if (x.kind === "terminal") t = x.app_name + " (" + x.detail + (x.project ? " in " + projName(x.project) : "") + ")";
    else t = x.project ? x.app_name + " (" + projName(x.project) + ")" : x.app_name;
    if (x.browser && x.browser !== from) t += " in " + browserName(x.browser);
    return t;
  }
  function ctxHtml(v, gapMs) {
    const b = v.before;
    const a = v.after;
    const before = b ? "from " + esc(neighborText(b, v.browser)) + (b.gap_ms > gapMs ? ", after " + dur(b.gap_ms / 1000) + " away" : "") : "first of the day";
    const after = a ? "then " + esc(neighborText(a, v.browser)) + (a.gap_ms > gapMs ? ", " + dur(a.gap_ms / 1000) + " later" : "") : "last of the day";
    return before + " → " + after;
  }
  const neighborFull = (x, from) => neighborText(x, from) + (x.title && x.kind !== "terminal" ? ": " + x.title : "");
  function visitMatch(v) {
    if (!bShort && v.counted < SHORT_SECS) return false;
    if (!bQuery) return true;
    const q = bQuery.toLowerCase();
    const around = [v.before, v.after].filter(Boolean).flatMap((x) => [x.app_name, x.detail, x.title, x.project]);
    return [v.host, v.domain, v.title, v.category, browserName(v.browser), ...around].some((x) => String(x || "").toLowerCase().includes(q));
  }
  const visitName = (v) => (v.private ? "Private window" : v.host || GROUP_NAME.unknown);
  function visitHtml(v, gapMs) {
    const id = "visit:" + v.browser + ":" + v.start_ms;
    const open = openRows.has(id);
    const c = safeColor(v.color, v.category);
    const tot = Math.max(1, v.counted);
    const w = (x) => ((x / tot) * 100).toFixed(2) + "%";
    const all = bState.id === ALL_ID;
    const where = [v.web_app ? "installed app" : "", all ? browserName(v.browser) : ""].filter(Boolean).join(", ");
    const side = (x, word) => (x ? esc(neighborFull(x, v.browser)) + (x.gap_ms ? ", " + durExact(x.gap_ms) + " " + word : word === "earlier" ? ", right before" : ", right after") : word === "earlier" ? "Nothing earlier today" : "Nothing later today");
    return (
      '<button type="button" class="sess visit" data-id="' + esc(id) + '" aria-expanded="' + open + '" style="--c:' + c + '">' +
      '<span class="t">' + clockMs(v.start_ms) + ' <span class="to">to</span> ' + clockMs(v.end_ms) + "</span>" +
      '<span class="w"><b>' + (all ? browserIcon(v.browser, "mini") : "") + esc(visitName(v)) + (where ? " <em>" + esc(where) + "</em>" : "") + "</b>" + (v.title ? "<span>" + esc(v.title) + "</span>" : "") + '<span class="ctx">' + ctxHtml(v, gapMs) + "</span></span>" +
      '<span class="d">' + dur(v.counted) + "</span>" +
      '<span class="mix" aria-hidden="true"><i style="--w:' + w(v.active) + ";--c:" + c + '"></i><i class="p" style="--w:' + w(v.passive) + ";--c:" + c + '"></i><i class="k" style="--w:' + w(v.call) + ";--c:" + c + '"></i></span>' +
      '</button><div class="sess-x"><div><dl class="facts">' +
      "<dt>Started</dt><dd>" + clockMs(v.start_ms) + "</dd><dt>Ended</dt><dd>" + clockMs(v.end_ms) + "</dd>" +
      "<dt>From first to last</dt><dd>" + durExact(v.end_ms - v.start_ms) + "</dd>" +
      "<dt>Counted</dt><dd>" + dur(v.counted) + ": active " + dur(v.active) + ", watching " + dur(v.passive) + ", calls " + dur(v.call) + "</dd>" +
      "<dt>Site</dt><dd>" + esc(groupName(v.private ? "private" : v.group, v.domain, v.host)) + "</dd>" +
      "<dt>Category</dt><dd>" + esc(v.category || "Other") + "</dd>" +
      (all ? "<dt>Browser</dt><dd>" + esc(browserName(v.browser)) + "</dd>" : "") +
      "<dt>Before</dt><dd>" + side(v.before, "earlier") + "</dd><dt>After</dt><dd>" + side(v.after, "later") + "</dd>" +
      "</dl></div></div>"
    );
  }
  function visitsListHtml() {
    const d = bState.d;
    const all = d.visits || [];
    const list = all.filter(visitMatch);
    const short = all.filter((v) => v.counted < SHORT_SECS).length;
    const note = document.getElementById("bnote");
    if (note) note.textContent = !bShort && short ? short + " visits under " + SHORT_SECS + " seconds are hidden." : "";
    if (!list.length) return '<p class="empty">' + (all.length ? "No visit matches." : "No visits on this day.") + "</p>";
    const gap = d.session_gap_ms || 60000;
    if (bView === "site") return visitsBySiteHtml(list, gap);
    const groups = new Map();
    for (const v of list) {
      const h = new Date(v.start_ms);
      h.setMinutes(0, 0, 0);
      const k = h.getTime();
      if (!groups.has(k)) groups.set(k, []);
      groups.get(k).push(v);
    }
    return (
      '<div class="tl">' +
      [...groups.entries()].map(([k, vs]) => '<div class="tl-hour"><span>' + esc(hm(k)) + "</span><span>" + dur(vs.reduce((a, v) => a + v.counted, 0)) + "</span></div>" + vs.map((v) => visitHtml(v, gap)).join("")).join("") +
      "</div>"
    );
  }
  function visitsBySiteHtml(list, gap) {
    const groups = new Map();
    for (const v of list) {
      const g = v.private ? "private" : v.group;
      const k = groupKey(g, v.domain, v.host);
      if (!groups.has(k)) groups.set(k, { k, name: groupName(g, v.domain, v.host), visits: [], counted: 0, active: 0, passive: 0, call: 0, color: v.color, category: v.category });
      const x = groups.get(k);
      x.visits.push(v);
      x.counted += v.counted;
      x.active += v.active;
      x.passive += v.passive;
      x.call += v.call;
    }
    const hours = new Map();
    for (const s of bState.d.sites || []) {
      const k = groupKey(s.group, s.domain, s.host);
      const h = hours.get(k) || new Array(24).fill(0);
      (s.hours || []).forEach((v, i) => (h[i] += v));
      hours.set(k, h);
    }
    const gs = [...groups.values()].sort((a, b) => b.counted - a.counted);
    const top = Math.max(...gs.map((g) => g.counted), 1);
    return (
      '<ol class="rows">' +
      gs
        .map((g) => {
          const c = safeColor(g.color, g.category);
          const inner =
            '<ol class="vl">' +
            g.visits
              .map(
                (v) =>
                  '<li><span class="t">' + clockMs(v.start_ms) + ' <span class="to">to</span> ' + clockMs(v.end_ms) + '</span><span class="w"><b>' + (bState.id === ALL_ID ? browserIcon(v.browser, "mini") : "") + esc(visitName(v)) + "</b>" +
                  (v.title ? "<span>" + esc(v.title) + "</span>" : "") + '<span class="ctx">' + ctxHtml(v, gap) + '</span></span><span class="d">' + dur(v.counted) + "</span></li>",
              )
              .join("") +
            "</ol>";
          return treeRow({ id: "bvsite:" + bState.id + ":" + g.k, name: g.name, detail: plural(g.visits.length, "visit"), c, cat: g.category, total: g.counted, active: g.active, passive: g.passive, call: g.call, top, strip: hoursStrip(hours.get(g.k), c), inner });
        })
        .join("") +
      "</ol>"
    );
  }
  function redrawVisits() {
    const el = document.getElementById("vlist");
    if (el && bState) el.innerHTML = visitsListHtml();
  }
  function rangeLabel(n) {
    if (n === "1") return "Today";
    return n === "365" ? "The last 12 months" : "The last " + n + " days";
  }

  async function loadBrowserRange(id, n) {
    const to = today();
    const from = n === "1" ? to : addDays(to, -(Number(n) - 1));
    return get("/api/browser?id=" + encodeURIComponent(id) + "&from=" + from + "&to=" + to);
  }

  async function pageBrowser(id, n, date, gen, quiet) {
    const enc = encodeURIComponent(id);
    const reuse = !quiet && bState && bState.id === id && bState.n === n && bState.r;
    if (!reuse && !quiet) {
      paint(head(browserIcon(id, "big") + esc(browserName(id)), esc(rangeLabel(n)), rangeBar(n)) + '<p class="empty">Loading…</p>');
      bindRange("browser/" + enc);
    }
    let r;
    let d;
    try {
      [r, d] = await Promise.all([reuse ? bState.r : loadBrowserRange(id, n), get("/api/browser/day?id=" + enc + "&date=" + date)]);
    } catch (e) {
      if (!stale(gen) && !quiet) paint(errorHtml(e));
      return;
    }
    if (stale(gen)) return;
    if (!bState || bState.id !== id) bAllSites = false;
    bState = { id, n, date, r, d };
    learnCats(r.categories);
    const y = window.scrollY;
    const keep = focusKey();
    const nSites = (r.sites || []).filter((s) => s.host && s.total > 0).length;
    const isAll = id === ALL_ID;
    const hourLabels = [...Array(24).keys()].map((h) => hourLabel(pad(h) + ":00"));
    const chart = n === "1" ? timeBars(r.hours, hourLabels) : timeBars(r.days.map((x) => x.total), r.days.map((x) => dayLabel(x.date, { day: "numeric", month: "short" })));
    const busiest = r.hours.indexOf(Math.max(...r.hours));
    const audio = (r.audio || []).map((a) => ({ name: a.name, detail: "", secs: a.secs }));
    const share = r.total ? Math.round((r.private / r.total) * 100) : 0;
    const name = isAll ? "All browsers" : r.name;
    paint(
      head(browserIcon(id, "big") + esc(name), esc(rangeLabel(n)), rangeBar(n)) +
        '<div id="blive"></div>' +
        '<div class="figures">' +
        "<div><span>On screen</span><b>" + dur(r.total) + "</b></div>" +
        "<div><span>Beside other windows</span><b>" + dur(r.visible) + "</b></div>" +
        "<div><span>Sites</span><b>" + nSites + "</b></div>" +
        (n === "1" ? "<div><span>Visits</span><b>" + (d.visits || []).length + "</b></div>" : "<div><span>Days used</span><b>" + r.days_used + " of " + r.days.length + "</b></div>") +
        "<div><span>Background audio</span><b>" + dur(r.background_audio) + "</b></div>" +
        "<div><span>Private windows</span><b>" + dur(r.private) + "</b></div>" +
        "</div>" +
        '<div class="bcols"><div class="bcol l">' +
        (isAll ? panel("Browsers", sharesHtml(r.browsers, n), { sub: "Screen time in each browser. Open one for its own page." }) : "") +
        panel("Sites", sitesTreeHtml(r.sites, id), { aside: plural(nSites, "site"), sub: "Grouped by site. Open one for its subdomains, and a subdomain for its page titles. The bars show the hours of the day it was used." }) +
        '</div><div class="bcol r">' +
        panel(n === "1" ? "By hour" : "By day", chart, { sub: busiest >= 0 && r.hours[busiest] ? "Busiest hour: " + hourLabels[busiest] + "." : "" }) +
        panel("Categories", catsHtml(r.categories, { limits: false })) +
        panel("Background audio", plainHtml(audio, "Nothing played in the background.", { max: 10 }), { sub: "Tabs that played sound while something else was on screen. Not screen time." }) +
        panel("Private windows", '<p class="bigfig">' + dur(r.private) + (share ? ' <span class="d">' + share + "% of the time here</span>" : "") + '</p><p class="sub">Private windows count as time only: never a site, a title or audio.</p>') +
        "</div></div>" +
        visitsSectionHtml(),
    );
    renderBrowserLive();
    bindRange("browser/" + enc);
    bindVisits();
    if (quiet || reuse) window.scrollTo(0, y);
    if (keep) view.querySelector(keep)?.focus({ preventScroll: true });
    startTicker();
    clearInterval(refreshTimer);
    refreshTimer = n === "1" || date === today() ? setInterval(() => !document.hidden && pageBrowser(id, n, date, renderGen, true), 60000) : null;
  }

  function visitsSectionHtml() {
    const { date, d } = bState;
    const isToday = date === today();
    return (
      '<section class="panel visits" id="visits"><header><h2>Visits ' + esc(isToday ? "today" : "on " + dayLabel(date, { weekday: "long", day: "numeric", month: "long" })) + '</h2><div class="actions">' +
      '<button class="btn" type="button" data-vgo="' + addDays(date, -1) + '" aria-label="Previous day">Previous</button>' +
      (isToday ? "" : '<button class="btn" type="button" data-vgo="' + today() + '">Today</button>') +
      '<button class="btn" type="button" data-vgo="' + addDays(date, 1) + '" ' + (isToday ? "disabled" : "") + ' aria-label="Next day">Next</button></div></header>' +
      '<p class="sub">Each visit is one stretch on a site, timed to the millisecond, with what came right before and after it. Breaks under ' + dur((d.session_gap_ms || 60000) / 1000) + " don't split a visit.</p>" +
      '<div class="tl-tools"><div class="seg" role="group" aria-label="Show visits">' +
      [["order", "In order"], ["site", "By site"]].map(([v, l]) => '<button type="button" data-bv="' + v + '" aria-pressed="' + (bView === v) + '">' + l + "</button>").join("") +
      '</div><div class="chips"><button type="button" class="chip" id="bshort" aria-pressed="' + bShort + '">Short ones</button></div>' +
      '<input type="search" id="bq" placeholder="Search sites, titles, before and after" value="' + esc(bQuery) + '" aria-label="Search visits"></div>' +
      '<p class="sub" id="bnote"></p><div id="vlist">' + visitsListHtml() + "</div></section>"
    );
  }

  function bindVisits() {
    view.querySelectorAll("[data-vgo]").forEach((b) => b.addEventListener("click", () => (location.hash = browserHash(bState.id, bState.n, b.dataset.vgo))));
    view.querySelectorAll("[data-bv]").forEach((b) =>
      b.addEventListener("click", () => {
        bView = b.dataset.bv;
        view.querySelectorAll("[data-bv]").forEach((x) => x.setAttribute("aria-pressed", String(x === b)));
        redrawVisits();
      }),
    );
    document.getElementById("bshort").addEventListener("click", (e) => {
      bShort = !bShort;
      e.currentTarget.setAttribute("aria-pressed", String(bShort));
      redrawVisits();
    });
    document.getElementById("bq").addEventListener("input", (e) => {
      bQuery = e.target.value.trim();
      redrawVisits();
    });
    document.getElementById("ballsites")?.addEventListener("click", () => {
      bAllSites = true;
      pageBrowser(bState.id, bState.n, bState.date, renderGen, true);
    });
  }

  // ---------- AI agents ----------

  // Claude Code, Codex, Hermes and opencode (when installed or seen), from /api/agents: the sidebar lists them
  // under AI agents, each with a page like a browser's.
  let agentList = [];
  const agentById = new Map();
  const AGENT_ALL = "all";
  const AGENT_MARK = { claude: "CC", codex: "CX", hermes: "H", opencode: "OC" };
  const AGENT_NAME = { claude: "Claude Code", codex: "Codex", hermes: "Hermes", opencode: "opencode" };
  // The marks of Claude Code, Codex, Hermes Agent and opencode, from Lobe Icons (MIT, © LobeHub).
  // The marks belong to Anthropic, OpenAI, Nous Research and SST.
  const AGENT_LOGO = {
    opencode: "<path d=\"M16 6H8v12h8V6zm4 16H4V2h16v20z\"></path>",
    claude: "<path fill-rule=\"evenodd\" clip-rule=\"evenodd\" d=\"M20.998 10.949H24v3.102h-3v3.028h-1.487V20H18v-2.921h-1.487V20H15v-2.921H9V20H7.488v-2.921H6V20H4.487v-2.921H3V14.05H0V10.95h3V5h17.998v5.949zM6 10.949h1.488V8.102H6v2.847zm10.51 0H18V8.102h-1.49v2.847z\"/>",
    codex: "<path fill-rule=\"evenodd\" clip-rule=\"evenodd\" d=\"M8.086.457a6.105 6.105 0 013.046-.415c1.333.153 2.521.72 3.564 1.7a.117.117 0 00.107.029c1.408-.346 2.762-.224 4.061.366l.063.03.154.076c1.357.703 2.33 1.77 2.918 3.198.278.679.418 1.388.421 2.126a5.655 5.655 0 01-.18 1.631.167.167 0 00.04.155 5.982 5.982 0 011.578 2.891c.385 1.901-.01 3.615-1.183 5.14l-.182.22a6.063 6.063 0 01-2.934 1.851.162.162 0 00-.108.102c-.255.736-.511 1.364-.987 1.992-1.199 1.582-2.962 2.462-4.948 2.451-1.583-.008-2.986-.587-4.21-1.736a.145.145 0 00-.14-.032c-.518.167-1.04.191-1.604.185a5.924 5.924 0 01-2.595-.622 6.058 6.058 0 01-2.146-1.781c-.203-.269-.404-.522-.551-.821a7.74 7.74 0 01-.495-1.283 6.11 6.11 0 01-.017-3.064.166.166 0 00.008-.074.115.115 0 00-.037-.064 5.958 5.958 0 01-1.38-2.202 5.196 5.196 0 01-.333-1.589 6.915 6.915 0 01.188-2.132c.45-1.484 1.309-2.648 2.577-3.493.282-.188.55-.334.802-.438.286-.12.573-.22.861-.304a.129.129 0 00.087-.087A6.016 6.016 0 015.635 2.31C6.315 1.464 7.132.846 8.086.457zm-.804 7.85a.848.848 0 00-1.473.842l1.694 2.965-1.688 2.848a.849.849 0 001.46.864l1.94-3.272a.849.849 0 00.007-.854l-1.94-3.393zm5.446 6.24a.849.849 0 000 1.695h4.848a.849.849 0 000-1.696h-4.848z\"/>",
    hermes: "<path d=\"M5.938 12.835c.127-.039.285.02.373.143.028.038.036.092.046.14.003.014-.02.033-.04.05-.124-.098-.24-.194-.354-.291-.011-.01-.016-.027-.025-.042zM8.396 9.412c.195-.032.39-.06.588-.05a.54.54 0 01.148.026c.202.071.402.147.601.224.028.01.05.036.075.055l-.013.027a9.203 9.203 0 01-.26-.089c-.115-.038-.213-.077-.315-.098-.25-.05-.25-.046-.292-.014l.574.144c.275.139.55.276.823.417.042.022.09.057.107.098.026.06.063.076.117.072.066-.006.132-.017.213-.027l-.04.086c.051.08.142.02.216.064-.074.13-.247.09-.334.199l.061.074-.12.087c0 .106-.038.168-.306.243l.026.085-.196.042.07.124h-.25l-.007.137c-.081-.01-.161-.018-.244-.027l-.053.123c-.027-.008-.052-.011-.073-.023-.067-.038-.128-.056-.195.006-.019.017-.063.014-.093.008-.026-.006-.05-.029-.07-.042-.11.095-.11.095-.208.003-.057.046-.12.074-.186.011-.063.027-.123-.02-.178-.014-.07.007-.097-.035-.133-.07l-.13.033c-.013-.236-.194-.19-.34-.203.005-.072.05-.092.095-.094a.474.474 0 01.159.022c.164.05.32.12.496.138.203.021.405.029.601-.015.265-.059.52-.149.707-.365.049-.056.083-.127.117-.195.019-.038.02-.084-.02-.116a1.397 1.397 0 00-.382-.217c.024.12-.031.182-.115.221 0 .014-.004.025 0 .03.08.115.084.16-.007.267a1.39 1.39 0 01-.218.211.477.477 0 01-.641-.05 1.36 1.36 0 01-.133-.152c-.078-.107-.076-.108-.033-.236-.165-.08-.128-.226-.104-.364.008-.05.028-.096.049-.163-.04.014-.067.017-.087.032a.897.897 0 00-.316.357c-.007.016-.01.034-.02.047-.012.015-.034.038-.045.035-.02-.006-.037-.027-.05-.045-.008-.012-.007-.032-.012-.057h-.126l.053-.172a14.82 14.82 0 00-.039-.049l.11-.284c-.06.026-.091.044-.124.051-.03.007-.064 0-.095 0 0-.031-.01-.07.004-.092.149-.22.305-.428.593-.476z\"></path><path d=\"M8.06 10.788c-.003-.038-.004-.075.037-.062.016.006.034.048.028.067-.01.04-.038.032-.064-.005z\"></path><path clip-rule=\"evenodd\" d=\"M11.981.009c.226-.012.453-.011.679 0 .247.01.495.024.74.062.401.064.798.157 1.19.273.463.138.92.299 1.356.511a7.31 7.31 0 012.948 2.642c.292.469.536.963.739 1.479.219.556.446 1.11.623 1.683.204.654.329 1.326.458 1.997.097.504.182 1.01.29 1.511.156.722.329 1.44.494 2.16.186.812.4 1.615.63 2.415.102.355.193.713.282 1.072.11.436.202.876.254 1.323.031.278.066.557.073.837a7.56 7.56 0 01-.017.88c-.037.413-.1.818-.226 1.212a5.017 5.017 0 01-.915 1.649l-.13.156.018.023c.043-.023.088-.041.127-.068.2-.138.373-.307.531-.49.4-.46.721-.973.975-1.529a3.59 3.59 0 00.325-1.72c-.024-.424-.097-.834-.3-1.213-.013-.027-.015-.06-.03-.121.05.035.082.048.101.072.107.13.22.258.315.398.33.494.46 1.052.486 1.64a3.75 3.75 0 01-.47 1.97c-.36.655-.887 1.14-1.526 1.506-.193.111-.394.21-.595.308-.157.078-.248.211-.318.365a.522.522 0 00-.033.406.359.359 0 01.013.139c-.005.077-.077.155-.14.162-.054.006-.125-.043-.15-.116a1.206 1.206 0 01-.06-.233c-.04-.314-.155-.6-.308-.87a3.906 3.906 0 00-.73-.91 2.129 2.129 0 00-.897-.524 4.093 4.093 0 00-.692-.131c-.075-.008-.15-.04-.22.01.18.06.363.11.538.18.434.173.82.43 1.18.728.308.255.58.543.794.884.098.155.186.315.227.496.027.123.042.25.067.375.013.062-.002.109-.053.144-.047.033-.122.034-.163-.01a.455.455 0 01-.08-.14c-.03-.073-.038-.159-.078-.225a7.314 7.314 0 00-1.423-1.664c-.16-.137-.329-.26-.537-.323-.376-.114-.753-.203-1.15-.154-.213.025-.427.032-.64.053a1.6 1.6 0 00-.736.278 5.14 5.14 0 00-.834.72c-.329.342-.642.699-.955 1.055-.136.155-.264.319-.314.531a5.227 5.227 0 00-.012.051.096.096 0 01-.09.076h-.31c-.046 0-.082-.048-.072-.094.023-.108.045-.216.07-.324.075-.325.19-.635.368-.917.024-.039.04-.088.104-.08l.01.049.027.077c.28-.435.571-.834.996-1.135.283-.204.584-.378.89-.55a.196.196 0 00-.098-.002c-.162.043-.325.084-.485.134-.402.124-.764.33-1.11.566-.147.1-.298.193-.414.333a7.314 7.314 0 00-1.07 1.767.845.845 0 00-.04.12.075.075 0 01-.072.056h-.494c-.04 0-.062-.051-.036-.082.123-.14.246-.282.377-.415.275-.281.58-.532.777-.884.027-.048.063-.09.095-.135.238-.333.54-.607.818-.902.082-.086.175-.16.26-.24.029-.027.053-.057.079-.085l-.018-.025-.135.041c-.034.017-.07.031-.102.05-.248.144-.494.292-.743.433-.408.23-.825.439-1.209.711-.281.2-.591.358-.889.533-.02.012-.044.015-.08.028-.015-.135.143-.201.108-.336-.033.014-.064.02-.085.038-.111.096-.227.19-.328.296-.148.157-.284.325-.425.488-.125.143-.25.286-.373.431A.153.153 0 019.89 24H8.762a.316.316 0 00.016-.042c.028-.09.085-.172.083-.28-.091-.018-.162.001-.212.077a4.45 4.45 0 00-.136.215c-.01.016-.024.03-.042.03h-.093c-.019 0-.029-.022-.017-.037.071-.088.14-.178.209-.268.001-.002-.006-.012-.012-.024-.014.004-.03.006-.045.013-.176.09-.352.181-.527.274a.363.363 0 01-.168.042H5.202c-.026 0-.039-.036-.019-.053.21-.178.402-.374.558-.605.335-.496.538-1.047.667-1.629.004-.02-.003-.043-.006-.091-.037.048-.059.072-.076.1a1.943 1.943 0 01-.334.415c-.28.258-.59.448-.983.464-.297.012-.588 0-.865-.127-.46-.21-.722-.57-.794-1.072-.025-.17-.017-.171-.182-.219A3.513 3.513 0 011.97 20.6a2.286 2.286 0 01-.808-1.13 3.569 3.569 0 01-.16-1.245c.002-.034.016-.067.024-.1.032.023.046.043.05.066.033.153.059.308.096.46.086.355.257.664.516.92.258.256.571.419.91.532.358.118.717.138 1.07-.016a1.89 1.89 0 00.621-.452c.328-.348.533-.76.648-1.223.009-.034.005-.071.007-.11-.015.006-.026.006-.03.011-.031.05-.064.1-.093.152-.284.502-.679.887-1.196 1.135-.351.17-.718.255-1.11.159a1.607 1.607 0 01-.971-.64 2.006 2.006 0 01-.368-.924 2.903 2.903 0 01.02-.886c.05-.439.466-1.17.742-1.271-.02.063-.035.112-.053.16-.043.116-.097.227-.13.345a1.901 1.901 0 00-.05.82c.033.212.09.416.204.6.147.236.346.407.62.465.11.023.225.014.338.018a.576.576 0 00.386-.131c.164-.128.282-.292.366-.481.168-.375.24-.777.309-1.179.05-.296.093-.594.133-.893.039-.281.071-.563.104-.845.026-.232.048-.464.074-.696.024-.228.052-.455.076-.683.024-.227.047-.455.069-.683.013-.14.022-.28.034-.42l.037-.417c.022-.25.041-.5.065-.748.008-.082-.02-.132-.09-.177a2.46 2.46 0 01-.492-.418c-.1-.109-.188-.228-.282-.342-.035-.042-.056-.097-.116-.118a2.084 2.084 0 00.275.597c.06.092.131.176.196.265.063.086.182.115.234.226-.028.003-.046.01-.06.006a4.74 4.74 0 01-.22-.057 2.71 2.71 0 01-1.287-.819c-.435-.487-.656-1.076-.71-1.723a5.206 5.206 0 01.014-1.06c.072-.602.22-1.186.45-1.745.155-.376.338-.741.526-1.102.205-.393.466-.75.765-1.076.512-.559 1.104-1.024 1.726-1.448.717-.49 1.478-.898 2.277-1.233C8.244.828 8.767.632 9.31.494c.655-.166 1.31-.33 1.982-.415.229-.03.458-.058.688-.07zm-1.847 22.82c-.07.06-.147.111-.207.18-.238.27-.464.549-.668.869l-.044.108a.177.177 0 00.093-.057c.174-.19.351-.378.519-.574.104-.122.195-.255.288-.386.024-.034.03-.08.046-.12l-.027-.02zm1.65-3.695a5.51 5.51 0 00-.653.593l-.37.386a.963.963 0 01-.377.25 1.372 1.372 0 01-.467.09c-.044 0-.087.006-.151.012.028.058.043.097.064.131.15.242.301.482.45.724.136.22.276.438.399.666.068.125.105.267.156.404.077.027.14-.018.202-.048.29-.135.579-.274.867-.412.213-.101.437-.186.636-.31.347-.215.68-.455 1.018-.685.015-.01.026-.028.042-.046-.023-.019-.038-.037-.056-.044-.287-.111-.527-.3-.77-.482a5.319 5.319 0 01-.506-.42 1.757 1.757 0 01-.41-.653c-.019-.049-.045-.095-.075-.156zm-5.847.264c-.06.096-.097.194-.132.293a3.38 3.38 0 01-.555 1.01c-.2.25-.455.412-.762.493-.23.06-.464.076-.7.07-.048-.002-.097.002-.158.005.016.04.021.066.035.085.1.145.23.246.4.295.157.046.316.034.498.023.181-.037.343-.115.485-.234.238-.199.402-.454.536-.732.175-.363.264-.751.342-1.144.01-.053.008-.11.011-.164zm14.945-4.586c.008.029.016.057.027.107.024.155.051.31.072.464.03.219.067.437.078.657.017.344.027.689-.014 1.033-.037.315-.063.633-.116.946a6.153 6.153 0 01-.46 1.518c-.008.018-.01.039-.02.082.047-.03.077-.042.098-.064.085-.083.17-.167.248-.255.271-.305.458-.66.596-1.043.18-.498.228-1.011.145-1.531-.103-.65-.33-1.263-.597-1.881a9.055 9.055 0 00-.024-.055l-.033.022zM5.797 8.29a.26.26 0 00.018.153c.124.251.25.501.379.75.025.049.066.09.03.163-.284.06-.578.119-.88.255.059.038.097.06.132.087.042.032.112.058.09.12-.01.033-.075.048-.117.072.017.01.043.021.067.036.166.102.33.207.447.368.138.192.229.404.188.644-.079.469-.306.85-.69 1.132-.054.04-.106.083-.161.122a.243.243 0 00-.103.245.77.77 0 00.055.195c.083.196.22.35.375.492.083.076.159.164.222.257a.37.37 0 01.025.377c-.023.05-.05.099-.076.148-.03.06-.028.111.022.162.041.042.08.089.112.138.038.058.078.079.147.05a.486.486 0 01.333-.006c.16.046.302.126.444.21.13.077.264.149.4.219.067.035.14.05.219.026.071-.022.124.01.145.076.02.064-.003.108-.074.139-.07.03-.137.063-.209.088-.1.035-.201.073-.314.077-.013-.107.11-.088.127-.159-.206-.126-.643-.145-.801-.034.063.112.035.21-.096.313-.13-.1-.025-.202.002-.3a.209.209 0 00-.249.17c-.015.101.067.216.178.224.108.007.218-.005.326-.012.06-.005.12-.027.199 0-.103.123-.248.127-.357.19.002.05.07.086.019.131-.053.048-.095-.001-.132-.03-.08-.063-.16-.126-.231-.197a.474.474 0 01-.157-.311.52.52 0 00-.043-.172c-.032-.074-.032-.137.033-.19-.018-.03-.028-.053-.045-.072a1.222 1.222 0 01-.196-.369c-.053-.137-.046-.264.048-.381.024-.03.05-.06.064-.095a.664.664 0 00.047-.168c.017-.165-.064-.287-.182-.387-.186-.156-.36-.322-.46-.551-.005-.011-.024-.017-.037-.026-.011.017-.024.027-.025.038-.019.185-.045.37-.052.557-.014.377.058.743.162 1.104.118.41.289.798.488 1.173.267.502.537 1.002.812 1.5.055.098.13.189.208.27.198.202.452.272.724.273.202 0 .404-.006.605-.026.295-.03.59-.073.884-.113.183-.025.365-.057.548-.08.21-.026.38.073.522.21.16.156.305.327.447.5.22.265.397.56.554.867.05.098.07.1.147.03.13-.121.26-.242.394-.36.067-.059.088-.12.067-.213a3.535 3.535 0 01-.085-.796c.002-.157.006-.314.018-.471.015-.224.03-.45.06-.672a59.114 59.114 0 01.362-2.298c.087-.493.182-.984.268-1.477.06-.347.118-.694.162-1.043.034-.273.055-.55.063-.825.011-.332.003-.665.002-.998 0-.077.004-.155-.01-.23-.028-.142-.01-.155-.162-.19a5.826 5.826 0 00-.607-.107c-.146-.018-.207-.053-.221-.19-.006-.049-.025-.098-.041-.146-.009-.025-.024-.048-.046-.09l-.025.264c-.009.096-.029.116-.127.115-.055 0-.11-.008-.164-.008-.476 0-.952-.008-1.426.032-.095.008-.173-.015-.226-.103-.04-.066-.088-.126-.134-.186-.063-.084-.086-.093-.182-.06-.195.068-.388.138-.582.21a2.71 2.71 0 00-.675.394.986.986 0 01-.323.168c-.033.01-.07.008-.127.013.02-.066.024-.114.047-.15.064-.105.135-.205.205-.306.023-.033.049-.063.073-.095l-.015-.023-.201.037c-.146.04-.296.07-.437.122-.148.053-.266.023-.386-.072a3.623 3.623 0 01-.733-.786l-.093-.132zm8.592 8.963l-.147.09c-.22.134-.44.266-.659.402-.093.058-.184.12-.27.188-.085.07-.124.161-.072.272.047.1.093.2.147.294.047.08.124.138.213.147.11.01.228.012.336-.012.217-.05.372-.205.528-.357a.291.291 0 00.087-.308c-.046-.18-.079-.365-.118-.547-.011-.052-.027-.103-.045-.169zm-.257-2.409c-.12.291-.205.597-.325.91-.151.433-.294.87-.435 1.323.036-.01.054-.01.067-.018.261-.16.522-.324.785-.484.054-.033.071-.078.065-.138-.012-.13-.024-.262-.034-.393l-.068-.886c-.008-.103-.02-.206-.029-.31-.009 0-.017-.002-.026-.004zm3.081-8.13l.099.285c.08.231.159.463.24.714l.58 1.952c.187.63.372 1.262.558 1.893.114.382.235.762.343 1.146.072.257.126.519.186.799.044.206.087.413.127.64.034.106.023.226.077.325l.025-.006-.068-.362c-.038-.206-.077-.412-.113-.638-.015-.07-.029-.141-.046-.211-.095-.396-.177-.796-.29-1.187-.196-.685-.413-1.364-.618-2.046-.165-.549-.322-1.1-.488-1.648-.069-.227-.15-.45-.226-.695l-.117-.336c-.037-.107-.075-.216-.115-.322-.04-.106-.084-.21-.127-.314a7.558 7.558 0 01-.027.01zM6.225 14.304c-.063-.001-.115.014-.134.083a.35.35 0 00.41.012 4.533 4.533 0 00-.276-.095zM5.23 11.98c-.026-.027-.057-.048-.075.002-.012.032-.007.07-.01.113.082-.037.082-.037.085-.115zm.062-1.189a.135.135 0 00-.088.056.197.197 0 00-.025.11c.005.152.01.306.026.457a.751.751 0 00.066.218c.061.136.157.167.288.101.055-.027.06-.054.025-.11a4.52 4.52 0 01-.129-.211c-.015-.068-.066-.131-.033-.207.04-.09-.076-.116-.074-.19V10.874c-.003-.038-.006-.087-.056-.083zm-.017-.968a.867.867 0 00-.467.127c-.076.045-.084.07-.05.158.034.087.07.173.115.254.064.117.09.125.21.077a.657.657 0 01.336-.053c.202.022.357.136.504.264l.092.077c.007-.006.014-.013.022-.018-.019-.105-.035-.226-.149-.264-.157-.053-.324-.075-.508-.117l-.24-.005c.24-.169.452-.044.687.009-.063-.115-.153-.147-.23-.193-.082-.05-.17-.092-.25-.144-.06-.037-.12-.08-.072-.172zm10.233.325c-.23-.01-.427.08-.608.211-.034.026-.06.065-.105.117.087.026.15.046.232.065.044-.015.088-.03.13-.046.306-.114.61-.115.904.031.126.063.237.04.366-.005-.02-.031-.03-.054-.045-.071a.986.986 0 00-.448-.273c-.14-.044-.284-.024-.426-.03zM7.99 6.483a.308.308 0 00.002.133c.08.321.156.643.242.962.104.387.27.75.456 1.103.02.037.061.08.098.087a.404.404 0 00.253-.051l-.472-.84c-.23-.448-.405-.92-.579-1.394zM10.397.497c-.2-.008-.405.004-.603.034-.236.035-.47.087-.7.152-.287.08-.569.18-.852.273-.04.013-.074.038-.11.058.028.014.05.018.07.014.287-.068.58-.085.873-.09.134-.002.269.009.402.025.19.024.382.048.57.09.456.104.874.3 1.265.556.464.306.888.66 1.257 1.078.205.232.395.475.56.739.17.274.315.561.449.856.273.601.456 1.232.6 1.876.04.173.07.348.1.524.017.104.065.167.17.19.122.028.2.105.22.251-.003.102-.06.174-.129.24a1.065 1.065 0 00-.268.358.164.164 0 00.083-.039c.08-.086.162-.172.235-.265a.56.56 0 00.13-.333c.009-.05.022-.1.024-.15.007-.124-.017-.15-.143-.168-.025-.004-.049-.014-.073-.015-.082-.007-.125-.063-.137-.131-.033-.198-.004-.355.247-.408.086-.018.174-.03.26-.042.158-.023.315-.053.473-.067.14-.012.19.033.226.167.008.029.018.057.021.087.019.179-.008.225-.141.288-.027.013-.055.024-.078.042a.148.148 0 00-.051.067c-.039.144.073.382.206.445l.673.32c.023.011.05.015.075.023l.018-.026c-.015-.008-.032-.013-.044-.024a2.27 2.27 0 00-.544-.32 4.898 4.898 0 00-.173-.075.203.203 0 01-.126-.191c-.003-.085.045-.154.128-.187l.059-.025c.099-.044.118-.076.112-.187a.384.384 0 00-.008-.063c-.067-.294-.123-.59-.205-.88a9.478 9.478 0 00-.826-2.036 7.465 7.465 0 00-1.39-1.805 4.536 4.536 0 00-1.177-.824 3.656 3.656 0 00-1.016-.328 6.155 6.155 0 00-.712-.074zm6.719 5.955c.01.014.018.028.038.034l-.022-.044-.016.01zM4.103 3.917a.062.062 0 01-.03.012.455.455 0 01-.04.039c-.01.01-.02.02-.045.04l-.363.354c-.088.085-.17.178-.266.253-.284.22-.425.53-.544.855a.132.132 0 00-.007.071c.013.055.033.108.052.168l.074.026c-.017.056-.03.105-.047.152-.058.164-.118.327-.175.491-.005.015.008.036.019.077.08-.175.158-.33.225-.489.228-.544.484-1.074.819-1.561.09-.133.182-.266.283-.401.004-.006.007-.013.022-.03.001-.016.003-.032.015-.04l.008-.017zm12.976 2.408a.023.023 0 01.009.019.073.073 0 00-.006.01.188.188 0 00.007.02l.018.022c.002-.007.007-.016.005-.021-.003-.01-.012-.018-.02-.038a1.331 1.331 0 01-.013-.012zM4.199 4.48c-.003.004-.008.008-.027.014-.005.013-.011.025-.031.047a2.085 2.085 0 01-.124.167c-.048.07-.116.055-.181.041-.134-.028-.228.016-.287.143-.089.187-.187.37-.273.56-.049.108-.11.216-.118.36.081.003.154.007.228.008h.228a2.563 2.563 0 01-.079.264c-.01.052-.022.103-.033.155l.02.004c.018-.046.037-.092.067-.153.066-.142.13-.285.2-.426.02-.04.034-.1.116-.092 0 .043.004.084 0 .124-.005.045-.017.09-.028.143.141.043.086.174.115.269.102-.022.104-.195.248-.144v.205l.017.002.439-1.059c-.13 0-.246-.02-.358.033-.024.011-.058-.001-.108-.004.075-.15.139-.278.211-.417a.128.128 0 01.025-.036c0-.015-.001-.03.008-.038l.006-.02c-.005.006-.01.011-.028.017-.004.012-.009.024-.026.045a.085.085 0 01-.032.033c-.123.157-.09.164-.258.106-.079-.027-.078-.028-.047-.144.028-.046.056-.093.098-.15 0-.016-.001-.032.007-.042L4.2 4.48zm2.073-.67c-.003.006-.007.011-.027.016-.094.125-.194.246-.28.377-.155.238-.301.481-.451.723-.14.224-.345.368-.575.481-.017.008-.04.006-.079.011.012-.059.016-.109.033-.153a6.076 6.076 0 01.229-.518l-.007-.02a.138.138 0 01-.035.025c-.028.05-.055.1-.093.164-.26.424-.443.817-.442.95.024.004.048.011.073.013.177.013.188.007.26-.165.03-.07.077-.12.147-.15l.175-.07c.044-.018.085-.057.146-.032.003.05-.01.11.014.145.042.062.044.125.047.193.002.049.017.098.026.147.029-.034.039-.065.05-.097.142-.39.277-.782.428-1.17.1-.256.22-.504.33-.756.013-.03.013-.067.03-.092V3.81zm3.987-.34c0 .045.01.084.021.123.042.16.094.318.124.48.024.133.023.27.028.406 0 .033-.019.067-.032.11-.094-.058-.047-.158-.106-.215h-.125c-.015.072-.01.152-.046.2-.066.085-.155.154-.236.227-.043.038-.078.018-.103-.025l-.046-.087c-.065.035-.117.069-.172.093-.116.051-.235.095-.35.147-.085.038-.09.053-.07.147.014.075.034.148.047.223.013.072.05.109.123.124.233.05.462.115.657.265.058-.102.058-.102.168-.151.03-.014.06-.03.092-.042.08-.03.115-.017.15.06.023.048.041.098.066.158.06-.14-.042-.267.017-.416.157.18.24.39.375.567a.235.235 0 00.022-.098c.002-.124 0-.247.002-.371 0-.034.013-.067.02-.1l.032-.003c.11.155.13.354.226.52a3.036 3.036 0 00-.01-.392c-.004-.045 0-.074.05-.088.08.036.116.14.215.158-.03-.275-.423-1.137-.798-1.635-.114-.127-.2-.28-.34-.386zm-2.667.696c-.019.034-.03.05-.037.067-.061.185-.125.37-.18.556-.031.105-.087.169-.195.19-.09.019-.178.052-.268.073-.038.009-.089.015-.118-.003-.024-.016-.025-.069-.036-.106-.064.076-.082.087-.17.047-.133-.062-.262-.135-.393-.201-.048-.025-.093-.063-.17-.03-.043.12-.091.25-.137.382-.099.28-.087.242.095.453.046.048.102.03.154.023.054-.009.106-.03.16-.036.13-.013.26-.08.367-.015.204-.064.387-.122.571-.178.05-.015.089.005.114.054.022.042.034.093.082.121.038-.056-.013-.128.063-.178l.14.241-.042-1.46zm.278.358c-.096-.01-.107.01-.11.108-.002.038-.003.078.002.115.03.2.099.386.174.57.002.006.012.01.022.015l.078-.05c.052.036.081.088.153.088.205-.002.41.014.616.012.099-.001.158.042.205.12.018.03.024.077.088.066l-.08-.394c-.05-.195-.085-.395-.172-.589-.057.057-.114.068-.18.046a.72.72 0 00-.135-.028c-.22-.028-.44-.059-.66-.08zm10.254-1.727c.089.163.155.316.139.491-.016.168.026.342-.044.516-.047-.033-.088-.082-.112-.075-.117.035-.164-.057-.227-.115a4.772 4.772 0 01-.286-.29l-.104-.113a4.856 4.856 0 01-.023.019c.035.046.07.093.11.156.04.064.084.127.122.193.034.058.065.118.031.205-.082-.01-.164-.019-.246-.032-.06-.01-.101 0-.124.07-.031.098-.037.096-.15.09.02.042.036.08.057.116.041.074.03.138-.03.196-.06.06-.118.122-.178.181a.175.175 0 01-.185.046c-.222-.061-.447-.113-.67-.174-.032-.009-.063-.04-.086-.068-.03-.04-.052-.087-.08-.13-.044-.07-.09-.138-.136-.207a.18.18 0 00-.014.105c.012.127.03.253.035.38.005.1-.024.12-.121.104-.104-.017-.206-.04-.31-.058-.064-.012-.131-.028-.202.03l.081.208c.09 0 .166-.01.237.002a.819.819 0 01.458.251c.078.083.154.168.241.26l.018-.005c-.004-.006-.008-.013-.01-.04.014-.056-.062-.118.018-.178.031.03.064.057.088.09.058.078.111.159.169.257l.089.141.024-.013a2093.819 2093.819 0 01-.427-.934c.055.007.083.007.108.016.193.07.385.142.577.216.074.028.147.06.219.094.062.028.112.018.157-.033.05-.056.102-.112.154-.167.05-.051.095-.046.132.014.016.025.026.053.04.08.071.138.143.277.217.433l.159.308.025-.011c-.044-.106-.07-.218-.138-.334-.057-.182-.168-.346-.206-.545.136.034.362.326.567.732l.057.074.018-.011a1.563 1.563 0 01-.052-.127c-.046-.145-.097-.29-.136-.436-.022-.083-.036-.173.022-.26l.109.058-.026-.207.027-.016c.022.02.05.036.065.06.073.108.143.22.215.33.01.016.029.029.043.043-.036-.217-.2-.38-.229-.626l.155.112c.014-.166.012-.319.042-.465.032-.158-.023-.297-.063-.445.024.004.036.006.055.025.092.124.183.249.277.371.02.027.05.047.069.087l.04.063.019-.015a.293.293 0 01-.053-.082 27.922 27.922 0 01-.332-.49c-.221-.311-.363-.467-.485-.521zm-6.57.327c-.003.161.092.275.069.415l-.368.087c.09.139.032.237-.052.331-.05.057-.092.122-.143.178-.037.04-.046.078-.018.126l.16.275c.029.048.072.066.128.064.076-.003.152 0 .228-.001.116-.003.216.022.275.137.006.014.02.024.044.052.004-.059-.003-.098.01-.13.016-.04.04-.099.072-.108.084-.023.173-.024.26-.03.013-.001.027.018.04.029l.071.065c.019-.11-.082-.198-.024-.31l.126.04c-.026-.123-.07-.245-.071-.366 0-.123.051-.243.115-.36.107.062.16.156.234.253.183.265.36.533.494.834.165-.078.27.068.407.088-.003-.106-.133-.441-.197-.492a.142.142 0 00-.102-.028c-.06.011-.119.039-.191.063-.025-.039-.056-.078-.077-.122a3.936 3.936 0 00-.473-.783c-.076-.094-.16-.182-.228-.26l-.391.285c-.049.035-.094.03-.132-.017l-.169-.207c-.025-.03-.053-.059-.097-.108z\"></path>",
  };
  const ICON_AGENTS =
    '<svg class="ico %c" viewBox="0 0 24 24" aria-hidden="true"><rect x="4.5" y="8" width="15" height="11.5" rx="3.5"/><path d="M12 4v4M9.3 13.3h.01M14.7 13.3h.01M9.8 16.4h4.4"/></svg>';
  function agentName(id) {
    if (id === AGENT_ALL) return "All agents";
    const a = agentById.get(id);
    return a ? a.name : AGENT_NAME[id] || id;
  }
  function agentIcon(id, cls = "") {
    if (id === AGENT_ALL) return ICON_AGENTS.replace("%c", cls);
    if (AGENT_LOGO[id])
      return '<svg class="bico logo ' + cls + '" data-agent="' + esc(id) + '" viewBox="0 0 24 24" fill-rule="evenodd" aria-hidden="true">' + AGENT_LOGO[id] + "</svg>";
    const mark = AGENT_MARK[id] || (agentName(id).match(/[a-z0-9]/i) || ["?"])[0].toUpperCase();
    return '<span class="bico letter mono ' + cls + '" data-agent="' + esc(id) + '" aria-hidden="true">' + esc(mark) + "</span>";
  }
  const agentHash = (id, n, date) => "#/agent/" + encodeURIComponent(id) + "/" + (n || "1") + (date && date !== today() ? "/" + date : "");
  const AGENT_RANGES = [
    ["1", "Today"],
    ["7", "7 days"],
    ["30", "30 days"],
    ["365", "12 months"],
    ["all", "All time"],
  ];

  async function loadAgents() {
    try {
      agentList = await get("/api/agents");
    } catch {
      return;
    }
    agentById.clear();
    for (const a of agentList) agentById.set(a.id, a);
    renderAgentNav();
  }

  // The agents running now (status), for one agent or all of them.
  function liveAgents(id) {
    return ((status && status.agents) || []).filter((a) => id === AGENT_ALL || a.subject.program === id);
  }

  const navAgents = document.getElementById("navagents");
  const navAHead = document.getElementById("navahead");
  const navAList = document.getElementById("navalist");
  function setAgentsOpen(open) {
    navAHead.setAttribute("aria-expanded", String(open));
    navAList.hidden = !open;
    localStorage.setItem("rail-agents", open ? "" : "closed");
    requestAnimationFrame(moveGlide);
  }
  navAHead.addEventListener("click", () => setAgentsOpen(navAHead.getAttribute("aria-expanded") !== "true"));
  if (localStorage.getItem("rail-agents") === "closed") {
    navAHead.setAttribute("aria-expanded", "false");
    navAList.hidden = true;
  }
  let agentNavKey = "";
  function renderAgentNav() {
    const live = (id) => liveAgents(id);
    const key = JSON.stringify([agentList.map((a) => [a.id, a.name, a.today_busy]), agentList.map((a) => live(a.id).map((x) => x.busy))]);
    if (key === agentNavKey) return;
    agentNavKey = key;
    navAgents.hidden = !agentList.length;
    const link = (id, name, secs, dot) =>
      '<a href="' + agentHash(id, "1") + '" data-route="agent:' + esc(id) + '" title="' + esc(name) + '"><span class="bwrap">' + agentIcon(id) + dot + "</span><span>" + esc(name) + "</span>" +
      (secs ? '<em class="bt" title="Worked today">' + dur(secs) + "</em>" : "") + "</a>";
    const dot = (id) => {
      const l = live(id);
      if (!l.length) return "";
      const busy = l.some((a) => a.busy);
      return '<i class="bdot" data-on="' + busy + '" title="' + (busy ? "Working now" : "Running, waiting") + '"></i>';
    };
    const total = agentList.reduce((a, x) => a + x.today_busy, 0);
    navAList.innerHTML = (agentList.length > 1 ? link(AGENT_ALL, "All agents", total, "") : "") + agentList.map((a) => link(a.id, a.name, a.today_busy, dot(a.id))).join("");
    markNav();
    requestAnimationFrame(moveGlide);
  }

  // ---------- an agent's page ----------

  let aState = null; // { id, n, date, r, d, cc, costKind }
  let aView = "sessions";

  function agentLiveHtml(id) {
    const s = status;
    if (s && s.viewer) return "";
    const list = liveAgents(id);
    if (!list.length) return '<div class="blive"><span class="pill">Not running</span></div>';
    const busy = list.filter((a) => a.busy).length;
    const where = [...new Set(list.map((a) => projName(a.subject.project)).filter(Boolean))];
    const cpu = list.reduce((x, a) => x + (a.cpu_percent || 0), 0);
    return (
      '<div class="blive"><span class="pill" data-on="' + (busy > 0) + '">' + (busy ? (busy > 1 ? busy + " working" : "Working") : "Waiting") + "</span>" +
      "<span>" + plural(list.length, "session") + " open" + (id === AGENT_ALL ? " (" + [...new Set(list.map((a) => agentName(a.subject.program)))].map(esc).join(", ") + ")" : "") + "</span>" +
      (where.length ? "<span>in <b>" + where.map(esc).join("</b>, <b>") + "</b></span>" : "") +
      "<span>" + cpu.toFixed(1) + "% CPU</span></div>"
    );
  }
  function renderAgentLive() {
    const el = document.getElementById("alive");
    if (!el || !aState) return;
    const html = agentLiveHtml(aState.id);
    if (el._h !== html) {
      el._h = html;
      el.innerHTML = html;
    }
  }

  // Worked (the agent's colour) and watched (yours), side by side per hour or day.
  // Bars per hour or day: the time it worked and the time you watched it, and with turns (Codex's
  // own records) a third bar first.
  function dualBars(worked, watched, labels, turns) {
    const max = Math.max(...worked, ...watched, ...(turns || []), 0);
    if (!max) return '<p class="empty">Nothing in this period.</p>';
    const h = (v) => (v ? Math.max(2, (v / max) * 100).toFixed(1) : 0);
    return (
      '<div class="dbars' + (turns ? " three" : "") + '" aria-hidden="true">' +
      worked
        .map(
          (w, i) =>
            '<span title="' + esc(labels[i]) + (turns ? ": its turns " + dur(turns[i]) + ", seen working " : ": worked ") + dur(w) + ", you " + dur(watched[i]) + '">' +
            (turns ? '<i class="t" style="--h:' + h(turns[i]) + '%"></i>' : "") +
            '<i class="w" style="--h:' + h(w) + '%"></i><i class="y" style="--h:' + h(watched[i]) + '%"></i></span>',
        )
        .join("") +
      '</div><div class="cbars-x"><span>' + esc(labels[0]) + "</span><span>top " + dur(max) + "</span><span>" + esc(labels[labels.length - 1]) + "</span></div>" +
      '<div class="legend dlegend">' + (turns ? '<span><i class="key t"></i>Its turns</span><span><i class="key w"></i>Seen working</span>' : '<span><i class="key w"></i>It worked</span>') + '<span><i class="key y"></i>You watched</span></div>'
    );
  }

  // Per project: the time it worked there and the time you watched it.
  function agentProjectsHtml(list, isAll) {
    list = (list || []).filter((p) => p.busy > 0 || p.focus > 0);
    if (!list.length) return '<p class="empty">No agent work in this period.</p>';
    const top = Math.max(...list.map((p) => Math.max(p.busy, p.focus)), 1);
    const w = (x) => ((x / top) * 100).toFixed(2) + "%";
    return (
      '<ol class="rows">' +
      list
        .slice(0, 40)
        .map((p) => {
          const name = p.project ? projName(p.project) : "No project";
          return (
            '<li class="row"><div class="rh">' +
            '<span class="rn">' + (isAll ? agentIcon(p.tool, "mini") : "") + "<span title=\"" + esc(p.project || "") + '">' + esc(name) + "</span>" + (isAll ? "<em>" + esc(agentName(p.tool)) + "</em>" : "") + "</span>" +
            '<span class="rc">you ' + dur(p.focus) + '</span><span class="rd">' + dur(p.busy) + "</span>" +
            '<span class="rb two" aria-hidden="true"><i class="w" style="--w:' + w(p.busy) + '"></i></span><span class="rb two y" aria-hidden="true"><i style="--w:' + w(p.focus) + '"></i></span>' +
            "</div></li>"
          );
        })
        .join("") +
      "</ol>"
    );
  }
  function agentSharesHtml(list, n) {
    list = (list || []).filter((a) => a.busy > 0 || a.focus > 0);
    if (!list.length) return '<p class="empty">No agent work in this period.</p>';
    const top = Math.max(...list.map((a) => a.busy), 1);
    return (
      '<ol class="rows">' +
      list
        .map(
          (a) =>
            '<li class="row"><a class="rh" href="' + agentHash(a.tool, n) + '"><span class="rn">' + agentIcon(a.tool) + "<span>" + esc(agentName(a.tool)) + "</span><em>you watched " + dur(a.focus) + "</em></span>" +
            '<span class="rc"></span><span class="rd">' + dur(a.busy) + '</span><span class="rb" aria-hidden="true"><i style="--w:' + ((a.busy / top) * 100).toFixed(2) + '%;--c:var(--agent)"></i></span></a></li>',
        )
        .join("") +
      "</ol>"
    );
  }

  // The plan's usage limits as Codex last reported them.
  function limitsHtml(l) {
    if (!l || !(l.windows || []).length) return "";
    const name = (m) => (m === 300 ? "5-hour limit" : m === 10080 ? "Weekly limit" : dur(m * 60) + " limit");
    const rows = l.windows
      .map((w) => {
        const past = w.resets_ms && w.resets_ms <= Date.now();
        const pct = past ? 0 : Math.max(0, Math.min(100, w.used_percent));
        const reset = w.resets_ms ? (past ? "reset " : "resets ") + whenLabel(w.resets_ms) : "";
        return '<li><span>' + esc(name(w.minutes)) + ' <span class="d">' + esc(reset) + "</span></span><span>" + Math.round(pct) + '% used</span><span class="rb" aria-hidden="true"><i style="--w:' + pct.toFixed(1) + "%;--c:" + (pct >= 90 ? "var(--bad)" : pct >= 70 ? "var(--warn)" : "var(--text)") + '"></i></span></li>';
      })
      .join("");
    const reset = l.windows.some((w) => w.resets_ms && w.resets_ms <= Date.now());
    return '<ul class="plain costs limits">' + rows + '</ul><p class="sub">' + (l.plan ? esc(cap(l.plan)) + " plan, as" : "As") + " Codex last reported it, " + esc(whenLabel(l.at_ms)) + (reset ? "; a limit that has reset since starts again from 0%" : "") + ".</p>";
  }

  // The plan you pay for against the same use at API prices, with a picker that saves your plan.
  function planHtml(p, cost, agent) {
    const opts =
      '<option value="">No plan</option>' +
      p.options.map((o) => '<option value="' + esc(o.id) + '"' + (o.id === p.chosen ? " selected" : "") + ">" + esc(o.name) + ", " + money(o.usd_month) + " a month</option>").join("");
    let html = '<label class="planpick"><span>Your plan</span><select id="planpick" data-agent="' + esc(agent) + '">' + opts + '</select></label><p class="msg" id="planmsg" role="status"></p>';
    if (p.chosen && p.cost > 0) {
      const x = cost / p.cost;
      html +=
        '<dl class="facts cc-facts"><dt>At API prices</dt><dd><b>' + money(cost) + "</b></dd><dt>Your plan for " + plural(p.days, "day") + "</dt><dd>" + money(p.cost) + "</dd><dt>That is</dt><dd><b>" +
        (x >= 10 ? Math.round(x) : x.toFixed(1)) + "×</b> what you pay</dd></dl>";
      if (p.detected) html += '<p class="sub">Codex reports this plan; pick yours if it differs.</p>';
    } else {
      html += '<p class="sub">Pick the plan you pay for to see what it is worth against API prices.</p>';
    }
    return html + '<p class="sub">Monthly list prices of ' + esc(dayLabel(p.as_of, { day: "numeric", month: "short", year: "numeric" })) + ", without annual discounts, for the days in this period.</p>";
  }

  function agentSessionsHtml(list, gap) {
    const all = aState.id === AGENT_ALL;
    if (!list.length) return '<p class="empty">You did not have its terminal in front of you on this day.</p>';
    return (
      '<div class="tl">' +
      list
        .map((s) => {
          const id = "asess:" + s.tool + ":" + s.start_ms;
          const tot = Math.max(1, s.counted);
          const w = (x) => ((x / tot) * 100).toFixed(2) + "%";
          const v = { ...s, browser: "" };
          return (
            '<div class="sess visit" data-id="' + esc(id) + '" style="--c:var(--agent)"><span class="t">' + clockMs(s.start_ms) + ' <span class="to">to</span> ' + clockMs(s.end_ms) + "</span>" +
            '<span class="w"><b>' + (all ? agentIcon(s.tool, "mini") : "") + esc(s.project || "No project") + (all ? " <em>" + esc(agentName(s.tool)) + "</em>" : "") + '</b><span class="ctx">' + ctxHtml(v, gap) + "</span></span>" +
            '<span class="d">' + dur(s.counted) + '</span><span class="mix" aria-hidden="true"><i style="--w:' + w(s.active) + ';--c:var(--agent)"></i><i class="p" style="--w:' + w(s.passive) + ';--c:var(--agent)"></i><i class="k" style="--w:' + w(s.call) + ';--c:var(--agent)"></i></span></div>'
          );
        })
        .join("") +
      "</div>"
    );
  }
  function stretchesHtml(list) {
    const all = aState.id === AGENT_ALL;
    if (!list.length) return '<p class="empty">It did no work on this day.</p>';
    const top = Math.max(...list.map((s) => s.end_ms - s.start_ms), 1);
    return (
      '<div class="tl">' +
      list
        .map((s) => {
          const len = s.end_ms - s.start_ms;
          return (
            '<div class="sess visit" style="--c:var(--agent)"><span class="t">' + clockMs(s.start_ms) + ' <span class="to">to</span> ' + clockMs(s.end_ms) + "</span>" +
            '<span class="w"><b>' + (all ? agentIcon(s.tool, "mini") : "") + esc(s.project ? projName(s.project) : "No project") + (all ? " <em>" + esc(agentName(s.tool)) + "</em>" : "") + "</b>" + (s.project ? '<span class="ctx">' + esc(s.project) + "</span>" : "") + "</span>" +
            '<span class="d">' + durExact(len) + '</span><span class="mix" aria-hidden="true"><i style="--w:' + ((len / top) * 100).toFixed(2) + '%;--c:var(--agent)"></i></span></div>'
          );
        })
        .join("") +
      "</div>"
    );
  }
  function agentDaySectionHtml() {
    const { date, d } = aState;
    const isToday = date === today();
    const body = aView === "work" ? stretchesHtml(d.stretches || []) : agentSessionsHtml(d.sessions || [], d.session_gap_ms || 60000);
    return (
      '<section class="panel visits" id="aday"><header><h2>' + esc(isToday ? "Today" : dayLabel(date, { weekday: "long", day: "numeric", month: "long" })) + '</h2><div class="actions">' +
      '<button class="btn" type="button" data-ago="' + addDays(date, -1) + '" aria-label="Previous day">Previous</button>' +
      (isToday ? "" : '<button class="btn" type="button" data-ago="' + today() + '">Today</button>') +
      '<button class="btn" type="button" data-ago="' + addDays(date, 1) + '" ' + (isToday ? "disabled" : "") + ' aria-label="Next day">Next</button></div></header>' +
      '<div class="tl-tools"><div class="seg" role="group" aria-label="Show">' +
      [["sessions", "Your sessions (" + (d.sessions || []).length + ")"], ["work", "Its work (" + (d.stretches || []).length + ")"]].map(([v, l]) => '<button type="button" data-av="' + v + '" aria-pressed="' + (aView === v) + '">' + l + "</button>").join("") +
      '</div></div><div id="alist">' + body + "</div></section>"
    );
  }

  // ---------- Claude Code: usage and Clawd ----------

  // Claude Code's page has two tabs: its usage, and Clawd (the overlay) with all his settings.
  const claudeTabs = (on) =>
    '<nav class="tabs" aria-label="Claude Code">' +
    [
      ["usage", "Usage", agentHash("claude", "1")],
      ["clawd", "Clawd", "#/agent/claude/clawd"],
    ]
      .map(([k, l, href]) => '<a href="' + href + '"' + (k === on ? ' aria-current="page"' : "") + ">" + l + "</a>")
      .join("") +
    "</nav>";
  const agentHead = (id, n) =>
    head(agentIcon(id, "big") + esc(agentName(id)), esc(rangeLabel(n)), rangeBar(n, AGENT_RANGES)) + (id === "claude" ? claudeTabs("usage") : id === "codex" ? codexTabs("usage") : "");

  // Clawd's states, each with a picture of its own. Those that suit a state come first in its list.
  const CLAWD_STATES = [
    ["working", "Working", "While Claude works on your prompt."],
    ["waiting", "Needs you", "A permission, an answer or a dialog waits for you."],
    ["done", "Done", "Its turn finished, until you look at that session."],
    ["idle", "Asleep", "Open and seen, nothing happening."],
    ["limit", "Waiting for the usage limit", "Its turn ran into your usage limit: until the limit resets or Claude goes on."],
    ["agent", "A subagent at work", "The small Clawds below him, one for each subagent."],
    ["agent_done", "A subagent done", "A subagent that finished, for a moment before it goes."],
  ];
  const CLAWD_WORK = ["working-building", "working-typing", "working-thinking", "working-tool-calling", "working-debugger", "working-deploying", "working-testing", "working-reviewing", "working-juggling", "working-carrying", "working-pushing", "working-merging", "working-pairing", "working-conducting", "working-sweeping", "working-rubber-duck", "working-firefighting", "working-wizard", "coding", "crafting", "studying", "reading", "painting", "lifting", "running", "chef", "gardening", "music"];
  const CLAWD_DONE = ["celebrating", "trophy", "clapping", "happy", "dancing", "star", "flexing", "cool", "rocket", "shipping", "200", "201", "204", "new-year", "birthday", "king", "superhero", "laughing", "smile", "love", "money", "rainbow", "magic", "mindblown"];
  const CLAWD_SUITS = {
    working: CLAWD_WORK,
    waiting: ["working-beacon", "notification", "mail", "waving", "peeking", "hopeful", "working-oncall", "confused", "working-confused", "surprised", "idea", "401", "403", "shrug", "praying", "telescope"],
    done: CLAWD_DONE,
    idle: ["sleeping", "yawning", "meditating", "idle-living", "bored", "coffee", "static-base", "reading", "fishing", "camping", "yoga", "umbrella", "winter", "snow", "gaming", "photography"],
    limit: ["working-rollback", "504", "429", "408", "time-travel", "loading", "battery-low", "charging", "coffee", "bored", "yawning", "503", "disconnected"],
    agent: CLAWD_WORK,
    agent_done: CLAWD_DONE,
  };
  const HTTP_NAMES = { 200: "OK", 201: "Created", 204: "No content", 301: "Moved", 400: "Bad request", 401: "Unauthorized", 402: "Payment required", 403: "Forbidden", 404: "Not found", 408: "Timeout", 410: "Gone", 418: "Teapot", 429: "Too many requests", 451: "Unavailable", 500: "Server error", 502: "Bad gateway", 503: "Unavailable", 504: "Gateway timeout" };
  const clawdName = (n) => (/^\d+$/.test(n) ? (n + " " + (HTTP_NAMES[n] || "")).trim() : cap(String(n).replace(/-/g, " ")));
  // Previews show what the overlay shows: the part of each picture around Clawd (draw.rs AREA).
  const clawdImg = (n, lazy) => '<img src="/clawd/' + encodeURIComponent(n) + '.svg#svgView(viewBox(-4,-6,29,23))" alt=""' + (lazy ? ' loading="lazy"' : "") + ' decoding="async">';
  const clawdButton = (k, label, n) =>
    '<button type="button" class="cpick" data-pick="' + k + '" aria-haspopup="dialog" aria-expanded="false" aria-label="' + esc(label + ": " + clawdName(n) + ". Change") + '">' + clawdImg(n) + "<span>" + esc(clawdName(n)) + '</span><i aria-hidden="true"></i></button>';

  async function pageClawd(gen) {
    const top = head(agentIcon("claude", "big") + esc(agentName("claude"))) + claudeTabs("clawd");
    paint(top + '<p class="empty">Loading…</p>');
    let s;
    let names;
    try {
      const [loaded, list] = await Promise.all([loadSettings(), get("/api/clawd")]);
      s = loaded;
      names = list.pictures || [];
    } catch (e) {
      if (!stale(gen)) paint(errorHtml(e));
      return;
    }
    if (stale(gen)) return;
    const ov = s.config.overlay;
    const pic = (k) => (ov.pictures || {})[k] || "";
    const $ = (id) => document.getElementById(id);
    paint(
      top +
        '<div class="grid clawd">' +
        panel(
          "Clawd",
          field("Overlay", "Clawd stays on top of every window while a Claude Code or Codex session is open, and hides while a fullscreen one is in front. Click him to jump to that session's tab; drag him anywhere; scroll over him to resize him. His × hides him until you show him again here or from the tray menu.", check("ovon", ov.enabled !== false, "Show Clawd while Claude Code runs")) +
            '<div class="nsub" id="ovsub">' +
            field("Sessions", "With several sessions open: one Clawd for the session that wants you most, or one Clawd each.", select("ovlayout", ov.layout || "single", [["single", "One Clawd for all sessions"], ["stack", "One Clawd per session"]])) +
            field("Size", "His height on screen.", '<div class="inline"><input type="range" id="ovsize" min="24" max="256" step="4" value="' + esc(ov.size ?? 64) + '"><span class="unit" id="ovsizev">' + esc(ov.size ?? 64) + " px</span></div>") +
            field("Label", "The project and what Claude is doing, beside him.", select("ovlabels", ov.labels || "hover", [["hover", "When the pointer is on him"], ["always", "Always"], ["never", "Never"]])) +
            field("Smoothness", "The most frames per second while he moves (a third asleep or waiting for the usage limit). Fewer are drawn when needed to keep the whole app under 0.2 % of one core.", num("ovfps", ov.fps ?? 15, "frames per second", 5, 60)) +
            "</div>" +
            field("Where he is", "He hangs from the corner nearest to him and stays exactly where you leave him.", '<div class="inline"><button type="button" class="btn" id="ovshow">Show him again</button><button type="button" class="btn" id="ovreset">Back to the top right</button></div>') +
            '<p class="msg" id="ovmsg" role="status"></p>',
          { w: "w5", sub: "Changes apply at once." },
        ) +
        panel(
          "Animations",
          '<div class="cpicks">' +
            CLAWD_STATES.map(([k, label, hint]) => '<div class="field"><span class="flabel">' + esc(label) + '<span class="hint">' + esc(hint) + "</span></span><div>" + clawdButton(k, label, pic(k)) + "</div></div>").join("") +
            '</div><div class="cpanel" id="cpanel" popover></div>',
          { w: "w7", sub: names.length + " animations, each playing as it will on screen. Pick one for each state; Clawd changes at once." },
        ) +
        panel(
          "Codex sessions",
          '<p class="ptext">Codex sessions show Clawd with Codex\'s mark, or a Codex pet you pick. <a href="#/agent/codex/pet">Pick a pet on Codex → Pet</a>.</p>',
          { w: "w12" },
        ) +
        "</div>" +
        '<p class="foot">Clawd follows the status Claude Code itself keeps for each session (in ~/.claude/sessions) and for each subagent: nothing to install. Waiting for the usage limit comes from the end of the session\'s transcript, where Claude Code notes the limit and when it resets; nothing else there is read. Clawd is the Claude Code mascot; these animated pictures are fan-made (clawd-pet, MIT).</p>',
    );
    const msg = $("ovmsg");
    const say = (text, kind = "") => {
      msg.textContent = text;
      msg.dataset.kind = kind;
    };
    // Every change applies at once: the saved config as it is now, with this one change.
    const save = async (change, done = "Saved.") => {
      try {
        const next = structuredClone((await get("/api/settings")).config);
        change(next.overlay);
        await send("PUT", "/api/settings", { config: next });
        settings.config = next;
        say(done);
        return true;
      } catch (err) {
        say(err.message, "error");
        return false;
      }
    };
    const sync = () => {
      const on = $("ovon").checked;
      $("ovsub").dataset.off = String(!on);
      $("ovsub").querySelectorAll("input, select").forEach((x) => (x.disabled = !on));
    };
    sync();
    $("ovon").addEventListener("change", () => {
      sync();
      const on = $("ovon").checked;
      save((o) => (o.enabled = on), on ? "On." : "Off: Clawd stays away until you switch him on again.");
    });
    $("ovlayout").addEventListener("change", () => save((o) => (o.layout = $("ovlayout").value)));
    $("ovlabels").addEventListener("change", () => save((o) => (o.labels = $("ovlabels").value)));
    $("ovfps").addEventListener("change", () => {
      const v = Math.round(Number($("ovfps").value));
      if (!(v >= 5 && v <= 60)) return say("Frames per second must be between 5 and 60.", "error");
      save((o) => (o.fps = v));
    });
    // The size applies (and is saved) when the slider is let go, like a scroll over Clawd.
    $("ovsize").addEventListener("input", () => ($("ovsizev").textContent = $("ovsize").value + " px"));
    $("ovsize").addEventListener("change", async () => {
      try {
        await send("POST", "/api/overlay", { action: "size", size: Number($("ovsize").value) });
        say("Saved.");
      } catch (err) {
        say(err.message, "error");
      }
    });
    const act = async (action, done) => {
      try {
        await send("POST", "/api/overlay", { action });
        say(done);
      } catch (err) {
        say(err.message, "error");
      }
    };
    $("ovshow").disabled = !(status && status.overlay && status.overlay.hidden);
    $("ovshow").addEventListener("click", () => act("show", "Shown (he appears while a Claude session is open)."));
    $("ovreset").addEventListener("click", () => act("reset", "Back in the top-right corner."));

    // The picker: one panel under the state's button, its pictures playing, the suited ones first.
    const pop = $("cpanel");
    let picking = null;
    const draw = (k) => {
      const label = CLAWD_STATES.find(([x]) => x === k)[1];
      const cur = pic(k);
      const suits = (CLAWD_SUITS[k] || []).filter((x) => names.includes(x));
      const tile = (x) => '<button type="button" class="ctile" data-name="' + esc(x) + '" aria-pressed="' + (x === cur) + '">' + clawdImg(x, true) + "<span>" + esc(clawdName(x)) + "</span></button>";
      pop.setAttribute("aria-label", "Animations for " + label);
      pop.innerHTML =
        '<div class="cpanel-head"><b>' + esc(label) + '</b><input type="search" id="csearch" placeholder="Search ' + names.length + ' animations" aria-label="Search the animations" autocomplete="off"></div>' +
        '<div class="cpanel-body">' +
        (suits.length ? '<h3 class="csec">Suited to this</h3><div class="cgrid">' + suits.map(tile).join("") + "</div>" : "") +
        '<h3 class="csec">All ' + names.length + '</h3><div class="cgrid">' + names.map(tile).join("") + "</div>" +
        '<p class="cnone" hidden>No animation by that name.</p></div>';
    };
    const open = (b) => {
      const k = b.dataset.pick;
      if (pop.matches(":popover-open") && picking === k) return pop.hidePopover();
      picking = k;
      view.querySelectorAll(".cpick").forEach((x) => {
        x.style.anchorName = "";
        x.setAttribute("aria-expanded", "false");
      });
      b.style.anchorName = "--cpick";
      b.setAttribute("aria-expanded", "true");
      draw(k);
      if (!pop.matches(":popover-open")) pop.showPopover();
      $("csearch").focus();
    };
    view.querySelector(".cpicks").addEventListener("click", (e) => {
      const b = e.target.closest(".cpick");
      if (b) open(b);
    });
    pop.addEventListener("toggle", (e) => {
      if (e.newState === "closed") view.querySelectorAll(".cpick").forEach((x) => x.setAttribute("aria-expanded", "false"));
    });
    pop.addEventListener("input", (e) => {
      if (e.target.id !== "csearch") return;
      const q = e.target.value.trim().toLowerCase();
      let any = false;
      pop.querySelectorAll(".ctile").forEach((t) => {
        const hit = !q || t.dataset.name.includes(q) || clawdName(t.dataset.name).toLowerCase().includes(q);
        t.hidden = !hit;
        any = any || hit;
      });
      pop.querySelectorAll(".csec").forEach((h) => (h.hidden = ![...h.nextElementSibling.children].some((t) => !t.hidden)));
      pop.querySelector(".cnone").hidden = any;
    });
    pop.addEventListener("click", async (e) => {
      const t = e.target.closest(".ctile");
      if (!t || !picking) return;
      const k = picking;
      const name = t.dataset.name;
      const label = CLAWD_STATES.find(([x]) => x === k)[1];
      pop.hidePopover();
      if (await save((o) => (o.pictures = { ...o.pictures, [k]: name }), label + ": " + clawdName(name) + ".")) {
        ov.pictures = { ...ov.pictures, [k]: name };
        view.querySelector('.cpick[data-pick="' + k + '"]').outerHTML = clawdButton(k, label, name);
        view.querySelector('.cpick[data-pick="' + k + '"]').focus();
      }
    });

  }

  // Codex's page has two tabs: its usage, and its pet on the overlay.
  const codexTabs = (on) =>
    '<nav class="tabs" aria-label="Codex">' +
    [
      ["usage", "Usage", agentHash("codex", "1")],
      ["pet", "Pet", "#/agent/codex/pet"],
    ]
      .map(([k, l, href]) => '<a href="' + href + '"' + (k === on ? ' aria-current="page"' : "") + ">" + l + "</a>")
      .join("") +
    "</nav>";

  // A pet's animation from its sheet (8 frames across; 9 or 11 rows of 192 x 208 frames): the row
  // Codex plays for a state, at a height in px.
  const PET_MOODS = [
    ["idle", "Idle", 0, 6, 1100],
    ["working", "Working", 7, 6, 820],
    ["needs", "Needs you", 3, 4, 700],
    ["done", "Done", 4, 5, 840],
    ["failed", "Stopped on an error", 5, 8, 1220],
  ];
  // A URL as a quoted CSS url('...') inside a style attribute: what would end the string (a
  // quote, a backslash, a line break) is percent-encoded before the HTML escaping, which the
  // attribute undoes before CSS reads it.
  const cssUrl = (src) => String(src).replace(/['"\\\n\r\f]/g, (c) => "%" + c.charCodeAt(0).toString(16).padStart(2, "0").toUpperCase());
  const petAnim = (src, mood, h) => {
    const [, , row, frames, ms] = PET_MOODS.find((m) => m[0] === mood) || PET_MOODS[0];
    const w = Math.round((h * 192) / 208);
    return (
      '<span class="pframe" style="width:' + w + "px;height:" + h + "px;--pw:" + w + "px;--pn:" + frames + ";--pms:" + ms + "ms;background-image:url('" + esc(cssUrl(src)) + "');background-size:" + 8 * w + "px auto;background-position-y:" + -row * h + 'px" data-frames="' + frames + '"></span>'
    );
  };

  async function pageCodexPet(gen) {
    const top = head(agentIcon("codex", "big") + esc(agentName("codex"))) + codexTabs("pet");
    paint(top + '<p class="empty">Loading…</p>');
    let s;
    try {
      s = await loadSettings();
    } catch (e) {
      if (!stale(gen)) paint(errorHtml(e));
      return;
    }
    if (stale(gen)) return;
    const working = (s.config.overlay.pictures || {}).working || "";
    const $ = (id) => document.getElementById(id);
    paint(
      top +
        '<div class="grid">' +
        panel("On Clawd", '<div class="pmoods" id="pmoods"></div>', { w: "w12", sub: "A Codex session on the overlay plays its pet: these are the moves it makes." }) +
        panel(
          "Your pets",
          '<div class="pets" id="pets"><p class="empty">Loading…</p></div>' + '<p class="msg" id="petmsg" role="status"></p>',
          { w: "w12", sub: "The pets in ~/.codex/pets, each playing as it works. Pick one, and every Codex session on Clawd plays it; Codex's own app picks from the same pets in its settings." },
        ) +
        panel(
          "Find more",
          '<form class="petfind" id="petfind"><input type="search" id="petq" placeholder="Find a pet in the community gallery" aria-label="Find a pet in the community gallery" autocomplete="off"><button type="submit" class="btn">Search</button></form>' +
            '<div class="pets" id="petres"></div>' +
            '<p class="msg" id="petfmsg" role="status"></p>',
          { w: "w12", sub: "The community gallery, petdex.dev: reached only when you search. Installing puts the pet in ~/.codex/pets." },
        ) +
        "</div>",
    );
    const say = (id, text, kind = "") => {
      $(id).textContent = text;
      $(id).dataset.kind = kind;
    };
    const save = async (name, done) => {
      try {
        const next = structuredClone((await get("/api/settings")).config);
        next.overlay.codex_pet = name;
        await send("PUT", "/api/settings", { config: next });
        say("petmsg", done);
        return true;
      } catch (err) {
        say("petmsg", err.message, "error");
        return false;
      }
    };
    const sheetOf = (name) => "/codex/pets/" + encodeURIComponent(name) + "/sheet";
    const showMoods = (name, shown) => {
      $("pmoods").innerHTML = name
        ? PET_MOODS.map(([k, label]) => '<div class="pmood">' + petAnim(sheetOf(name), k, 96) + "<span>" + esc(label) + "</span></div>").join("") + '<p class="ptext">' + esc(shown) + "</p>"
        : '<div class="pmood"><span class="pframe clawd big">' + clawdImg(working, false) + "</span><span>Clawd with Codex's mark</span></div>";
    };
    const loadPets = async () => {
      let r;
      try {
        r = await get("/api/codex/pets");
      } catch (e) {
        $("pets").innerHTML = '<p class="empty">' + esc(e.message) + "</p>";
        return;
      }
      if (stale(gen)) return;
      const chosen = r.chosen || "";
      const tile = (name, shown, face) => '<button type="button" class="ptile" data-pet="' + esc(name) + '" data-shown="' + esc(shown) + '" aria-pressed="' + (name === chosen) + '">' + face + "<span>" + esc(shown) + "</span></button>";
      const pets = r.pets || [];
      $("pets").innerHTML =
        tile("", "Clawd with Codex's mark", '<span class="pframe clawd">' + clawdImg(working, false) + "</span>") +
        pets.map((p) => tile(p.name, p.shown, petAnim(sheetOf(p.name), "working", 64))).join("");
      const on = pets.find((p) => p.name === chosen);
      showMoods(on ? on.name : "", on ? on.shown : "");
    };
    loadPets();
    $("pets").addEventListener("click", async (e) => {
      const t = e.target.closest(".ptile");
      if (!t) return;
      const name = t.dataset.pet;
      if (await save(name, name ? "Codex sessions play " + t.dataset.shown + "." : "Codex sessions show Clawd with Codex's mark.")) loadPets();
    });
    $("petfind").addEventListener("submit", async (e) => {
      e.preventDefault();
      const q = $("petq").value.trim();
      say("petfmsg", "Searching the gallery…");
      let r;
      try {
        r = await get("/api/codex/petdex?q=" + encodeURIComponent(q));
      } catch (err) {
        return say("petfmsg", err.message, "error");
      }
      if (stale(gen)) return;
      const hits = r.pets || [];
      say("petfmsg", hits.length ? hits.length + " of the gallery's " + r.total + " pets" + (q ? ' for "' + q + '"' : "") + "." : "No pet by that name.");
      $("petres").innerHTML = hits
        .map((p) => '<div class="ptile">' + petAnim(p.sprite, "working", 64) + "<span>" + esc(p.name) + (p.kind ? " <i>" + esc(p.kind) + "</i>" : "") + '</span><button type="button" class="btn" data-install="' + esc(p.slug) + '">Install</button></div>')
        .join("");
    });
    $("petres").addEventListener("click", async (e) => {
      const b = e.target.closest("[data-install]");
      if (!b) return;
      b.disabled = true;
      say("petfmsg", "Installing…");
      try {
        await send("POST", "/api/codex/pets/install", { slug: b.dataset.install });
        say("petfmsg", "Installed: it's in Your pets now.");
        loadPets();
      } catch (err) {
        say("petfmsg", err.message, "error");
      } finally {
        b.disabled = false;
      }
    });
  }

  async function pageAgent(id, n, date, gen, quiet) {
    const enc = encodeURIComponent(id);
    const isAll = id === AGENT_ALL;
    const to = today();
    const from = n === "1" ? to : n === "all" ? addDays(to, -1199) : addDays(to, -(Number(n) - 1));
    const entry = agentById.get(id);
    const costKind = entry ? entry.cost : null;
    const reuse = !quiet && aState && aState.id === id && aState.n === n && aState.r;
    if (!reuse && !quiet) {
      paint(agentHead(id, n) + '<p class="empty">Loading…</p>');
      bindRange("agent/" + enc);
    }
    let r;
    let d;
    let cc;
    try {
      [r, d, cc] = await Promise.all([
        reuse ? aState.r : get("/api/agent?id=" + enc + "&from=" + from + "&to=" + to),
        get("/api/agent/day?id=" + enc + "&date=" + date),
        reuse ? aState.cc : costKind ? get("/api/" + costKind + "?from=" + from + "&to=" + to).catch(() => null) : null,
      ]);
    } catch (e) {
      if (!stale(gen) && !quiet) paint(errorHtml(e));
      return;
    }
    if (stale(gen)) return;
    aState = { id, n, date, r, d, cc, costKind };
    const y = window.scrollY;
    const hourLabels = [...Array(24).keys()].map((h) => hourLabel(pad(h) + ":00"));
    let days = r.days || [];
    let turnDays = r.turns ? r.turns.days : null;
    if (n === "all") {
      const first = days.findIndex((x, i) => x.busy + x.focus + (turnDays ? turnDays[i] : 0) > 0);
      days = first >= 0 ? days.slice(first) : days.slice(-30);
      if (turnDays) turnDays = first >= 0 ? turnDays.slice(first) : turnDays.slice(-30);
    }
    const chart =
      n === "1"
        ? dualBars(r.busy_hours, r.focus_hours, hourLabels, r.turns && r.turns.hours)
        : dualBars(
            days.map((x) => x.busy),
            days.map((x) => x.focus),
            days.map((x) => dayLabel(x.date, { day: "numeric", month: "short" })),
            turnDays,
          );
    const nProjects = new Set((r.projects || []).filter((p) => p.busy + p.focus > 0).map((p) => p.project)).size;
    let costFigs = "";
    let costLeft = "";
    let costRight = "";
    let foot = "";
    if (cc) {
      const t = cc.tokens;
      const all = t.input + t.output + t.cache_write + t.cache_read;
      const context = t.input + t.cache_write + t.cache_read;
      const shortDate = (x) => dayLabel(x, { day: "numeric", month: "short", year: "numeric" });
      // Cost per hour of work counts only days with both: the logs reach back before the tracker
      // was installed (or saw the agent), and that cost has no work time to divide by.
      // Codex's own turn times where it has them, else the time the tracker saw it working.
      const busyOn = new Map(days.map((x, i) => [x.date, turnDays ? turnDays[i] : x.busy]));
      if (n === "1" && !busyOn.size) busyOn.set(to, r.turns ? r.turns.total : r.busy);
      let paid = 0;
      let worked = 0;
      for (const x of cc.days || []) {
        const b = busyOn.get(x.date) || 0;
        if (x.cost > 0 && b > 0) {
          paid += x.cost;
          worked += b;
        }
      }
      const perHour = worked >= 600 && paid > 0 ? paid / (worked / 3600) : 0;
      costFigs =
        (cc.estimated && cc.estimated.cost > 0.005
          ? '<div title="Includes use from conversations whose logs Codex has removed, estimated from the token totals it keeps"><span>At API prices, ' + money(cc.estimated.cost) + " of it estimated</span><b>" + money(cc.cost) + "</b></div>"
          : "<div><span>At API prices</span><b>" + money(cc.cost) + "</b></div>") +
        (cc.earlier ? "<div><span>With the estimate before " + esc(dayLabel(addDays(cc.earlier.until, 1), { day: "numeric", month: "short" })) + "</span><b>about " + money(cc.cost + cc.earlier.cost) + "</b></div>" : "") +
        (perHour ? '<div title="The cost on days the tracker saw it work, divided by that work"><span>Per hour of work</span><b>' + money(perHour) + "</b></div>" : "") +
        "<div><span>Tokens, " + (context ? Math.round((t.cache_read / context) * 100) : 0) + "% from the cache</span><b>" + tokens(all) + "</b></div>";
      let bars;
      if (n === "1") bars = costBars(cc.hourly, hourLabels, "No requests today.");
      else {
        const start = n === "all" ? (cc.days[0] || {}).date || to : from;
        const by = Object.fromEntries(cc.days.map((x) => [x.date, x.cost]));
        const dates = [];
        for (let x = start; x <= to; x = addDays(x, 1)) dates.push(x);
        bars = costBars(dates.map((x) => by[x] || 0), dates.map((x) => dayLabel(x, { day: "numeric", month: "short" })), "No requests in this period.");
      }
      costLeft = panel(n === "1" ? "Cost per hour" : "Cost per day", bars) + panel("By project", costRows(cc.projects, "No requests in this period."));
      costRight =
        (cc.plan ? panel("Plan value", planHtml(cc.plan, cc.cost, costKind)) : "") +
        (cc.limits ? panel("Plan limits", limitsHtml(cc.limits)) : "") +
        panel("Where the cost goes", kindRows(cc)) +
        panel("By model", costRows(cc.models, "No requests in this period.")) +
        (cc.earlier
          ? panel(
              "Before " + dayLabel(addDays(cc.earlier.until, 1), { day: "numeric", month: "short" }) + ", estimated",
              '<dl class="facts cc-facts"><dt>At API prices</dt><dd><b>about ' + money(cc.earlier.cost) + "</b></dd><dt>Tokens</dt><dd>about " + tokens(cc.earlier.tokens) + "</dd><dt>From</dt><dd>" + esc(shortDate(cc.earlier.from)) + " to " + esc(shortDate(cc.earlier.until)) + "</dd></dl>",
              { sub: "Claude Code deletes transcripts after 30 days; its own statistics still count that use. This estimate prices it like your later use." },
            )
          : "");
      foot =
        costKind === "opencode"
          ? "Counted from opencode's own database in ~/.local/share/opencode, only read, never changed; prompts and replies are not kept. Each model is priced at its maker's list price of " + esc(shortDate(cc.prices_as_of)) + " (Claude, OpenAI, DeepSeek and GLM models are built in), whichever service ran it; free and stealth models cost nothing and show as free."
          : costKind === "hermes"
          ? "Counted from Hermes Agent's own database in ~/.hermes, only read, never changed; prompts and replies are not kept. Hermes counts tokens per session and model, so each count is spread over the time it was used. Built-in list prices of " + esc(shortDate(cc.prices_as_of)) + " cover Claude and OpenAI models."
          : costKind === "codex"
          ? "Counted from Codex's own logs in ~/.codex, only read, never changed; prompts and replies are not kept. OpenAI's list prices of " + esc(shortDate(cc.prices_as_of)) + " are built in: the standard tier, without batch, promotional or other discounts, and the long-context rate for prompts over 272K tokens." +
            (cc.estimated && cc.estimated.tokens
              ? " Codex has removed the logs of " + plural(cc.estimated.conversations, "older conversation") + "; their " + tokens(cc.estimated.tokens) + " tokens come from the totals Codex keeps for each conversation, split like your logged responses and spread over the conversation's turns, so that part is an estimate."
              : "")
          : "Counted from Claude Code's own logs in ~/.claude, only read, never changed; prompts and replies are not kept. Anthropic's prices of " + esc(shortDate(cc.prices_as_of)) + " are built in. On a Pro or Max plan you pay the plan instead.";
      if (cc.unpriced.length) foot += " No price for " + cc.unpriced.map(esc).join(", ") + ": add one in config.toml under [agents.prices].";
    }
    paint(
      agentHead(id, n) +
        '<div id="alive"></div>' +
        (cc && cc.reading ? '<p class="note">Reading the history for the first time: the totals grow for a moment.</p>' : "") +
        '<div class="figures">' +
        (r.turns
          ? '<div title="From Codex\'s own record of its turns"><span>Its turns</span><b>' + dur(r.turns.total) + '</b></div><div title="What the tracker saw running"><span>Seen working</span><b>' + dur(r.busy) + "</b></div>"
          : "<div><span>It worked</span><b>" + dur(r.busy) + "</b></div>") +
        "<div><span>You watched it</span><b>" + dur(r.focus) + "</b></div>" +
        (cc
          ? costFigs
          : "<div><span>Projects</span><b>" + nProjects + "</b></div>" +
            (n === "1" ? "<div><span>Your sessions</span><b>" + (d.sessions || []).length + "</b></div>" : "<div><span>Days used</span><b>" + r.days_used + " of " + (n === "all" ? days.length : r.days.length) + "</b></div>")) +
        "</div>" +
        '<div class="bcols"><div class="bcol l">' +
        (isAll ? panel("Agents", agentSharesHtml(r.agents, n)) : "") +
        panel("Projects", agentProjectsHtml(r.projects, isAll), { aside: plural(nProjects, "project") }) +
        costLeft +
        '</div><div class="bcol r">' +
        panel(n === "1" ? "By hour" : "By day", chart) +
        costRight +
        "</div></div>" +
        agentDaySectionHtml() +
        (foot ? '<p class="sub cc-foot">' + foot + "</p>" : ""),
    );
    renderAgentLive();
    bindRange("agent/" + enc);
    bindAgentDay();
    if (quiet || reuse) window.scrollTo(0, y);
    startTicker();
    clearInterval(refreshTimer);
    refreshTimer = n === "1" || date === today() ? setInterval(() => !document.hidden && pageAgent(id, n, date, renderGen, true), 60000) : null;
  }

  function bindAgentDay() {
    const pick = document.getElementById("planpick");
    if (pick)
      pick.addEventListener("change", async () => {
        pick.disabled = true;
        try {
          await send("POST", "/api/plan", { agent: pick.dataset.agent, plan: pick.value });
          await loadSettings().catch(() => null);
          if (aState) aState.cc = null;
          pageAgent(aState.id, aState.n, aState.date, renderGen, true);
        } catch (e) {
          pick.disabled = false;
          const m = document.getElementById("planmsg");
          if (m) m.textContent = e.message;
        }
      });
    view.querySelectorAll("[data-ago]").forEach((b) => b.addEventListener("click", () => (location.hash = agentHash(aState.id, aState.n, b.dataset.ago))));
    view.querySelectorAll("[data-av]").forEach((b) =>
      b.addEventListener("click", () => {
        aView = b.dataset.av;
        view.querySelectorAll("[data-av]").forEach((x) => x.setAttribute("aria-pressed", String(x === b)));
        const el = document.getElementById("alist");
        const d = aState.d;
        if (el) el.innerHTML = aView === "work" ? stretchesHtml(d.stretches || []) : agentSessionsHtml(d.sessions || [], d.session_gap_ms || 60000);
      }),
    );
  }

  // ---------- ranges ----------

  const RANGES = [
    ["1", "Today"],
    ["7", "7 days"],
    ["30", "30 days"],
    ["365", "12 months"],
  ];
  function rangeBar(current, ranges = RANGES) {
    return `<div class="seg" role="group" aria-label="Period">${ranges
      .map(([v, label]) => `<button type="button" data-range="${v}" aria-pressed="${v === current}">${label}</button>`)
      .join("")}</div>`;
  }
  function bindRange(page) {
    view.querySelectorAll("[data-range]").forEach((b) =>
      b.addEventListener("click", () => (location.hash = `#/${page}/${b.dataset.range}`)),
    );
  }
  async function loadRange(n) {
    const to = today();
    if (n === "1") {
      const d = await get(`/api/day?date=${to}`);
      return { ...d, days: [{ date: to, totals: d.totals, categories: d.categories, projects: d.projects }] };
    }
    const from = addDays(to, -(Number(n) - 1));
    return get(`/api/range?from=${from}&to=${to}`);
  }
  const loading = (title, n, ranges) => head(title, "", rangeBar(n, ranges)) + '<p class="empty">Loading…</p>';

  async function pageApps(n, gen) {
    paint(loading("Apps and sites", n));
    bindRange("apps");
    let r;
    try {
      r = await loadRange(n);
    } catch (e) {
      if (!stale(gen)) paint(errorHtml(e));
      return;
    }
    if (stale(gen)) return;
    paint(`${head("Apps and sites", "Screen time is focus time. A second number, when shown, is time a window sat beside others.", rangeBar(n))}
      <div class="grid">
        ${panel("Apps", rowsHtml(r.apps, "app", { max: 60, withVisible: true, empty: "No apps in this period." }), { w: "w6" })}
        ${panel("Sites", rowsHtml(r.sites, "site", { max: 60, withVisible: true, empty: "No browsing in this period." }), { w: "w6" })}
        ${panel("In the terminal", rowsHtml(r.programs, "prog", { max: 40, program: true, noTitles: true, empty: "No terminal programs in this period." }), { w: "w6" })}
        ${panel("Categories", catsHtml(r.categories, { limits: n === "1" }), { w: "w6" })}
      </div>`);
    bindRange("apps");
  }

  async function pageProjects(n, gen) {
    paint(loading("Projects", n));
    bindRange("projects");
    let r;
    try {
      r = await loadRange(n);
    } catch (e) {
      if (!stale(gen)) paint(errorHtml(e));
      return;
    }
    if (stale(gen)) return;
    const list = r.projects || [];
    const sum = (k) => list.reduce((a, p) => a + (p[k] || 0), 0);
    paint(`${head("Projects", "Coding time from your terminals, code editors and AI agents.", rangeBar(n))}
      <div class="figures">
        <div><span>Coding</span><b>${dur(sum("total"))}</b></div>
        <div><span>In editors</span><b>${dur(sum("editor"))}</b></div>
        <div><span>In terminals</span><b>${dur(sum("terminal"))}</b></div>
        <div><span>Agents worked</span><b>${dur(sum("agent_busy"))}</b></div>
        <div><span>Projects</span><b>${list.length}</b></div>
      </div>
      <div class="key-row"><span><i style="background:var(--cat-development, #6f9ee8)"></i>Editor</span><span><i style="background:var(--cat-ai, #b49be8)"></i>Terminal</span><span><i style="background:var(--agent, #b49be8);opacity:0.6"></i>Agent working</span></div>
      <section class="panel w12">${projectsHtml(list, {
        days: n === "1" ? null : r.days,
        empty: "No coding in this period. Projects come from git folders your terminals are in and from code editor window titles (VS Code, Cursor, Zed, JetBrains…). The editor list is in Settings.",
      })}</section>`);
    bindRange("projects");
  }

  // Claude Code's cost at API prices (Agents page).
  const money = (x) => (!x ? "$0" : x < 0.01 ? "<$0.01" : x < 1000 ? `$${x.toFixed(2)}` : `$${Math.round(x).toLocaleString("en-US")}`);
  const tokens = (n) => (n >= 1e9 ? `${(n / 1e9).toFixed(1)}B` : n >= 1e6 ? `${(n / 1e6).toFixed(1)}M` : n >= 1e3 ? `${(n / 1e3).toFixed(1)}K` : String(n));
  function costRows(list, empty) {
    list = (list || []).filter((r) => r.requests > 0 || r.cost > 0);
    if (!list.length) return `<p class="empty">${esc(empty)}</p>`;
    const top = Math.max(...list.map((r) => r.cost), 1e-9);
    return `<ul class="plain costs">${list
      .slice(0, 15)
      .map((r) => {
        const t = r.tokens;
        const all = t.input + t.output + t.cache_write + t.cache_read;
        const what = r.estimated || !r.requests ? `about ${tokens(all)} tokens, estimated` : `${r.requests.toLocaleString("en-US")} requests · ${tokens(all)} tokens`;
        return `<li><span>${esc(r.name)} <span class="d">${what}</span></span><span>${r.free ? '<span class="d">free</span>' : r.priced ? money(r.cost) : `${money(r.cost)} <span class="d">+ unpriced</span>`}</span><span class="rb" aria-hidden="true"><i style="--w:${((r.cost / top) * 100).toFixed(2)}%;--c:var(--agent, #b49be8)"></i></span></li>`;
      })
      .join("")}</ul>`;
  }
  // ---------- Claude Code ----------

  const CC_RANGES = [...RANGES, ["all", "All time"]];
  // Bars with a date (or hour) under each end and the top value beside them.
  function costBars(values, labels, empty = "No requests in this period.") {
    const max = Math.max(...values, 0);
    if (!max) return '<p class="empty">' + esc(empty) + "</p>";
    return `<div class="cbars" aria-hidden="true">${values
      .map((v, i) => `<i style="--h:${v ? Math.max(2, (v / max) * 100).toFixed(1) : 0}%" title="${esc(labels[i])}: ${money(v)}"></i>`)
      .join("")}</div><div class="cbars-x"><span>${esc(labels[0])}</span><span>top ${money(max)}</span><span>${esc(labels[labels.length - 1])}</span></div>`;
  }
  const kindRows = (cc) => {
    const t = cc.tokens;
    const c = cc.cost_by;
    const rows = [
      ["Cache reads", "Context Claude Code sends again, read from the cache", t.cache_read, c.cache_read],
      ["Cache writes", "Context stored in the cache for later requests", t.cache_write, c.cache_write],
      ["Output", "What Claude writes, thinking included", t.output, c.output],
      ["Input", "New context outside the cache", t.input, c.input],
    ];
    if (cc.web_searches) rows.push(["Web searches", `${cc.web_searches.toLocaleString("en-US")} searches`, 0, c.web_search]);
    const top = Math.max(...rows.map((r) => r[3]), 1e-9);
    // A kind of token this agent never used (Codex writes no cache) is left out.
    return `<ul class="plain costs">${rows
      .filter(([name, , tok, cost]) => tok || cost || name === "Input")
      .map(([name, hint, tok, cost]) => `<li><span>${esc(name)} <span class="d">${tok ? `${tokens(tok)} tokens` : esc(hint)}</span></span><span>${money(cost)} <span class="d">${cc.cost ? Math.round((cost / cc.cost) * 100) : 0}%</span></span><span class="rb" aria-hidden="true"><i style="--w:${((cost / top) * 100).toFixed(2)}%;--c:var(--agent, #b49be8)"></i></span></li>`)
      .join("")}</ul>`;
  };

  // ---------- trends ----------

  function stackedChart(days, cats) {
    const W = 960;
    const H = 260;
    const top = 16;
    const bottom = 26;
    const left = 40;
    const max = Math.max(3600, ...days.map((d) => d.totals.screen));
    const stepH = max > 10 * 3600 ? 4 : max > 4 * 3600 ? 2 : 1;
    const yMax = Math.ceil(max / 3600 / stepH) * stepH * 3600;
    const y = (s) => H - bottom - (s / yMax) * (H - top - bottom);
    const bw = (W - left) / days.length;
    const order = cats.map((c) => c.name);
    learnCats(cats);
    const color = Object.fromEntries(cats.map((c) => [c.name, safeColor(c.color, c.name)]));
    let svg = "";
    for (let h = 0; h <= yMax / 3600; h += stepH) {
      svg += `<line class="grid" x1="${left}" x2="${W}" y1="${y(h * 3600)}" y2="${y(h * 3600)}"/><text x="${left - 8}" y="${y(h * 3600) + 4}" text-anchor="end">${h}h</text>`;
    }
    days.forEach((d, i) => {
      const x = left + i * bw + bw * 0.18;
      const w = bw * 0.64;
      let acc = 0;
      const byName = Object.fromEntries((d.categories || []).map((c) => [c.name, c.total]));
      for (const name of order) {
        const v = byName[name] || 0;
        if (!v) continue;
        const y1 = y(acc + v);
        const y0 = y(acc);
        svg += `<rect x="${x.toFixed(1)}" y="${y1.toFixed(1)}" width="${w.toFixed(1)}" height="${Math.max(0, y0 - y1).toFixed(1)}" style="fill:${color[name]}" rx="1.5"><title>${esc(dayLabel(d.date, { weekday: "short", day: "numeric", month: "short" }))}: ${esc(name)} ${dur(v)}</title></rect>`;
        acc += v;
      }
      const every = days.length <= 10 ? 1 : 5;
      if (i % every === 0 || i === days.length - 1) {
        const label = days.length <= 10 ? dayLabel(d.date, { weekday: "short" }) : String(parseYmd(d.date).getDate());
        svg += `<text x="${(x + w / 2).toFixed(1)}" y="${H - 8}" text-anchor="middle">${esc(label)}</text>`;
      }
    });
    return `<svg class="chart" viewBox="0 0 ${W} ${H}" role="img" aria-label="Screen time per day by category">${svg}</svg>`;
  }

  function heatmap(days, weekStart) {
    const max = Math.max(1, ...days.map((d) => d.totals.screen));
    const first = parseYmd(days[0].date);
    const startDay = weekStart === "sunday" ? 0 : 1; // getDay(): 0 is Sunday
    const lead = (first.getDay() - startDay + 7) % 7;
    const cells = [];
    for (let i = 0; i < lead; i++) cells.push('<i style="visibility:hidden"></i>');
    for (const d of days) {
      const pct = Math.round((d.totals.screen / max) * 100);
      const bg = d.totals.screen ? `color-mix(in srgb, var(--heat, #5fb4e0) ${Math.max(12, pct)}%, transparent)` : "";
      cells.push(`<i style="${bg ? `background:${bg}` : ""}" title="${esc(dayLabel(d.date, { weekday: "short", day: "numeric", month: "short" }))}: ${dur(d.totals.screen)}"></i>`);
    }
    return `<div class="heat-wrap"><div class="heat" role="img" aria-label="Screen time per day for the last year, one column per week starting ${weekStart === "sunday" ? "Sunday" : "Monday"}">${cells.join("")}</div></div>`;
  }

  async function pageTrends(n, gen) {
    const ranges = RANGES.filter(([v]) => v !== "1");
    paint(loading("Trends", n, ranges));
    bindRange("trends");
    let r;
    try {
      r = await loadRange(n);
    } catch (e) {
      if (!stale(gen)) paint(errorHtml(e));
      return;
    }
    if (stale(gen)) return;
    const tracked = r.days.filter((d) => d.totals.screen > 0);
    const avg = tracked.length ? r.totals.screen / tracked.length : 0;
    const busiest = tracked.reduce((a, d) => (!a || d.totals.screen > a.totals.screen ? d : a), null);
    const watchShare = r.totals.screen ? Math.round((r.totals.passive / r.totals.screen) * 100) : 0;
    const coding = r.days.reduce((a, d) => a + (d.coding || 0), 0);
    paint(`${head("Trends", "", rangeBar(n, ranges))}
      <div class="figures">
        <div><span>Average day</span><b>${dur(avg)}</b></div>
        <div><span>Busiest day</span><b>${busiest ? dur(busiest.totals.screen) : "–"}</b><span>${busiest ? esc(dayLabel(busiest.date, { weekday: "short", day: "numeric", month: "short" })) : ""}</span></div>
        <div><span>Coding</span><b>${dur(coding)}</b></div>
        <div><span>Spent watching</span><b>${watchShare}%</b></div>
        <div><span>Agents worked</span><b>${dur(r.totals.agent_busy)}</b></div>
      </div>
      <section class="panel w12"><header><h2>${n === "365" ? "The year, day by day" : "Screen time per day"}</h2></header>${n === "365" ? heatmap(r.days, r.week_start) : stackedChart(r.days, r.categories)}</section>
      <div class="grid">
        ${panel("Top apps", rowsHtml(r.apps, "tapp", { max: 10, empty: "No apps in this period." }), { w: "w6" })}
        ${panel("Categories", catsHtml(r.categories, { limits: false }), { w: "w6" })}
        ${panel("Top sites", rowsHtml(r.sites, "tsite", { max: 10, empty: "No browsing in this period." }), { w: "w6" })}
        ${panel("Projects", projectsHtml(r.projects, { max: 8, empty: "No coding in this period." }), { w: "w6", href: `#/projects/${n}`, aside: "All projects" })}
      </div>`);
    bindRange("trends");
  }

  // ---------- week ----------

  // A week against the one before (while it runs, against the same days of the week before).
  function compareHtml(list, empty, cats) {
    list = (list || []).filter((c) => c.cur + c.prev > 0);
    if (!list.length) return '<p class="empty">' + esc(empty) + "</p>";
    const top = Math.max(...list.map((c) => Math.max(c.cur, c.prev)), 1);
    const w = (x) => ((x / top) * 100).toFixed(2) + "%";
    return (
      '<ul class="plain costs compare">' +
      list
        .map((c) => {
          const d = c.cur - c.prev;
          const delta = !c.prev ? "new" : !c.cur ? "none this week" : Math.abs(d) < 60 ? "about the same" : (d > 0 ? "+" : "−") + dur(Math.abs(d));
          const col = cats ? safeColor(c.color, c.name) : "var(--text)";
          return (
            "<li><span>" + (cats ? '<i class="sw" style="--c:' + col + '"></i>' : "") + esc(c.name) + ' <span class="d">' + esc(delta) + "</span></span><span>" + dur(c.cur) + "</span>" +
            '<span class="rb" aria-hidden="true"><i style="--w:' + w(c.cur) + ";--c:" + col + '"></i></span><span class="rb y" aria-hidden="true"><i style="--w:' + w(c.prev) + '"></i></span></li>'
          );
        })
        .join("") +
      "</ul>"
    );
  }

  async function pageWeek(date, gen) {
    paint(head("Week") + '<p class="empty">Loading…</p>');
    let w;
    try {
      w = await get("/api/week?date=" + date);
    } catch (e) {
      if (!stale(gen)) paint(errorHtml(e));
      return;
    }
    if (stale(gen)) return;
    const short = (d) => dayLabel(d, { day: "numeric", month: "short" });
    const before = w.partial ? "the same days the week before" : "the week before";
    const change = (cur, prev) => {
      if (!prev) return "";
      const p = Math.round(((cur - prev) / prev) * 100);
      return p === 0 ? "about the same as " + before : (p > 0 ? p + "% more" : -p + "% less") + " than " + before;
    };
    const tracked = w.this.days.filter((x) => x > 0).length;
    const busiest = w.this.days.reduce((a, x, i) => (x > (a ? a.v : 0) ? { v: x, i } : a), null);
    const prevStart = addDays(w.start, -7);
    const nextStart = addDays(w.start, 7);
    const nav =
      '<button class="btn" type="button" data-week="' + prevStart + '">Previous</button>' +
      '<button class="btn" type="button" data-week="' + nextStart + '"' + (nextStart > today() ? " disabled" : "") + ">Next</button>";
    const labels = [...Array(7).keys()].map((i) => dayLabel(addDays(w.start, i), { weekday: "short" }));
    const max = Math.max(...w.this.days, ...w.prev.days, 0);
    const h = (v) => (v ? Math.max(2, (v / max) * 100).toFixed(1) : 0);
    const bars = max
      ? '<div class="dbars" aria-hidden="true">' +
        labels
          .map((l, i) => {
            const cur = w.this.days[i];
            const prev = w.prev.days[i];
            return '<span title="' + esc(l) + ": " + (cur == null ? "to come" : dur(cur)) + ", the week before " + dur(prev || 0) + '"><i class="wk" style="--h:' + h(cur || 0) + '%"></i><i class="y" style="--h:' + h(prev || 0) + '%"></i></span>';
          })
          .join("") +
        '</div><div class="cbars-x"><span>' + esc(labels[0]) + "</span><span>top " + dur(max) + "</span><span>" + esc(labels[6]) + '</span></div><div class="legend dlegend"><span><i class="key wk"></i>This week</span><span><i class="key y"></i>The week before</span></div>'
      : '<p class="empty">Nothing recorded this week.</p>';
    paint(
      head("Week of " + esc(short(w.start)) + " to " + esc(short(w.end)), w.partial ? "So far" : "", nav) +
        '<div class="figures">' +
        "<div><span>On screen</span><b>" + dur(w.this.screen) + "</b><em>" + esc(change(w.this.screen, w.prev.screen)) + "</em></div>" +
        "<div><span>A day, on average</span><b>" + dur(tracked ? w.this.screen / tracked : 0) + "</b><em>" + plural(tracked, "day") + " with screen time</em></div>" +
        (busiest ? "<div><span>Busiest day</span><b>" + dur(busiest.v) + "</b><em>" + esc(dayLabel(addDays(w.start, busiest.i), { weekday: "long" })) + "</em></div>" : "") +
        "<div><span>Agents worked</span><b>" + dur(w.this.agent_busy) + "</b><em>" + esc(change(w.this.agent_busy, w.prev.agent_busy)) + "</em></div>" +
        (w.this.cost >= 0.01 || w.prev.cost >= 0.01 ? "<div><span>At API prices</span><b>" + money(w.this.cost) + "</b><em>" + money(w.prev.cost) + " the week before</em></div>" : "") +
        "</div>" +
        panel("Day by day", bars, { w: "w12" }) +
        '<div class="grid">' +
        panel("Categories", compareHtml(w.categories, "No screen time this week.", true), { w: "w6" }) +
        panel("Top apps", compareHtml(w.apps, "No apps this week."), { w: "w6" }) +
        panel("Top sites", compareHtml(w.sites, "No browsing this week."), { w: "w6" }) +
        panel("Agents", compareHtml(w.agents, "No agent work this week."), { w: "w6", sub: "The time each worked; the lower bar is the week before." }) +
        "</div>",
    );
    view.querySelectorAll("[data-week]").forEach((b) => b.addEventListener("click", () => (location.hash = "#/week/" + b.dataset.week)));
  }

  // ---------- settings ----------

  const lines = (a) => (a || []).join("\n");
  const unlines = (s) =>
    s
      .split(/[\n,]/)
      .map((x) => x.trim())
      .filter(Boolean);

  // A labelled row; the label points at the first form control and the hint describes it.
  function field(label, hint, control) {
    const m = control.match(/<(?:input|select|textarea)\b[^>]*\bid="([^"]+)"/);
    if (!m) {
      return `<div class="field"><span class="flabel">${esc(label)}${hint ? `<span class="hint">${esc(hint)}</span>` : ""}</span><div>${control}</div></div>`;
    }
    const id = m[1];
    const described = hint ? control.replace(`id="${id}"`, `id="${id}" aria-describedby="${id}-hint"`) : control;
    return `<div class="field"><label for="${id}">${esc(label)}${hint ? `<span class="hint" id="${id}-hint">${esc(hint)}</span>` : ""}</label><div>${described}</div></div>`;
  }
  const num = (id, v, unit, min, max, step = 1) =>
    `<div class="inline"><input type="number" id="${id}" value="${esc(v)}" min="${min}" max="${max}" step="${step}" required><span class="unit">${esc(unit)}</span></div>`;
  // A chosen-folders list with its Choose button (Settings → Projects).
  const folderSet = (kind, id, what) =>
    `<div class="folderset"><ul class="folders" id="${id}" aria-label="${esc(cap(what))}"></ul><button type="button" class="btn" data-choose="${kind}" aria-label="Choose ${esc(what)}">Choose…</button></div>`;
  const folderChips = (kind, paths) =>
    paths.length
      ? paths.map((p, i) => `<li class="fchip"><span>${esc(p)}</span><button type="button" data-rm="${kind}:${i}" aria-label="Remove ${esc(p)}">×</button></li>`).join("")
      : '<li class="none">None yet</li>';
  const check = (id, v, text) => `<label class="check"><input type="checkbox" id="${id}" ${v ? "checked" : ""}>${esc(text)}</label>`;
  const select = (id, value, options) =>
    `<select id="${id}">${options.map(([v, l]) => `<option value="${v}" ${v === value ? "selected" : ""}>${esc(l)}</option>`).join("")}</select>`;

  function catRow(c, i) {
    const fixed = c.name === "Browsing" || c.name === "Other";
    return `<input type="color" data-cat="${i}" data-k="color" value="${esc(rawColor(c.color))}" aria-label="Colour">
      <input type="text" data-cat="${i}" data-k="name" value="${esc(c.name)}" aria-label="Name" ${fixed ? "readonly" : ""}>
      <textarea data-cat="${i}" data-k="hosts" aria-label="Sites">${esc(lines(c.hosts))}</textarea>
      <textarea data-cat="${i}" data-k="apps" aria-label="Apps">${esc(lines(c.apps))}</textarea>
      <textarea data-cat="${i}" data-k="programs" aria-label="Programs">${esc(lines(c.programs))}</textarea>
      <input type="number" data-cat="${i}" data-k="goal_mins" value="${c.goal_mins || 0}" min="0" max="1440" step="5" aria-label="Daily limit in minutes, 0 for none">
      <button type="button" class="btn" data-delcat="${i}" ${fixed ? "disabled title='Fallback category'" : ""}>Remove</button>`;
  }
  const CAT_HEAD = '<span class="h"></span><span class="h">Name</span><span class="h">Sites</span><span class="h">Apps</span><span class="h">Programs</span><span class="h">Limit (min/day)</span><span class="h"></span>';

  const SECTIONS = [
    ["look", "Look"],
    ["dashboard", "Dashboard"],
    ["rules", "When time counts"],
    ["goals", "Goals and sessions"],
    ["notify", "Notifications"],
    ["projects", "Projects"],
    ["tracking", "Tracking"],
    ["agents", "AI agents"],
    ["privacy", "Privacy"],
    ["browsers", "Browsers"],
    ["categories", "Categories"],
    ["data", "Data"],
  ];

  async function pageSettings(gen, section) {
    let s;
    try {
      s = await loadSettings();
    } catch (e) {
      if (!stale(gen)) paint(errorHtml(e));
      return;
    }
    if (!browserList.length) await loadBrowsers();
    if (stale(gen)) return;
    const c = s.config;
    const d = c.dashboard;
    const nt = c.notifications || s.defaults.notifications;
    const ov = c.overlay || {};
    let cats = c.categories.map((x) => ({ ...x }));
    // The deep-work checklist is drawn from the categories as loaded: this finds each edited
    // category's row there, so a category renamed in this form keeps its tick.
    const origOf = new Map(cats.map((x, i) => [x, i]));
    const tools = c.agents.tools.map((t) => `${t.id} | ${t.name} | ${t.matches.join(", ")}`).join("\n");
    const t0 = today();
    const sec = (id, title, body, sub = "") => `<fieldset id="s-${id}"><legend>${esc(title)}</legend>${sub ? `<p class="sub">${esc(sub)}</p>` : ""}${body}</fieldset>`;
    paint(`${head("Settings", `Saved to ${esc(s.config_path)}`)}
    <div class="settings-wrap">
      <nav class="toc" aria-label="Settings sections">${SECTIONS.map(([id, t]) => `<a href="#/settings" data-sec="${id}">${esc(t)}</a>`).join("")}</nav>
      <form class="settings" id="sform" novalidate>
      ${sec("look", "Look", `
        ${field("Theme and accent", "Applies right away, like the palette button in the sidebar.", '<div class="look-inline" id="lookset"></div>')}
        ${field("Clock", "", select("tfmt", d.time_format, [["24h", "24-hour (14:05)"], ["12h", "12-hour (2:05 pm)"]]))}
        ${field("Milliseconds", "On the live timers in Now and Today.", check("showms", d.show_ms, "Show milliseconds"))}
        ${field("Density", "", select("density", d.density, [["comfortable", "Comfortable"], ["compact", "Compact"]]))}
        ${field("Motion", "Animations when pages open and menus appear.", select("motion", d.motion, [["system", "Follow the system setting"], ["reduced", "Reduced"], ["full", "Full"]]))}
      `, "Everything in this section applies and saves as you change it.")}
      ${sec("dashboard", "Dashboard", `
        ${field("Open on", "The page the dashboard shows first.", select("startpage", d.start_page, [["today", "Today"], ["now", "Now"], ["timeline", "Timeline"], ["apps", "Apps and sites"], ["projects", "Projects"], ["agents", "AI agents"], ["claude", "Claude Code"], ["trends", "Trends"], ["week", "Week"]]))}
        ${field("Weeks start on", "Used by the year view in Trends.", select("weekstart", c.general.week_start, [["monday", "Monday"], ["sunday", "Sunday"]]))}
        ${field("Port", "The page moves to the new port after saving.", num("port", d.port, "", 1024, 65535))}
        ${field("Tray icon", "Shows today's screen time; click it to open this dashboard.", check("tray", d.tray, "Show the arch-tracker icon in the system tray"))}
        ${field("Custom CSS", "Loaded after the built-in styles. Variables like --bg, --text and --shu are yours to change.", `<textarea id="css" class="code" spellcheck="false">${esc(s.custom_css)}</textarea>`)}
      `)}
      ${sec("rules", "When time counts", `
        ${field("Idle after", "No keyboard or mouse for this long stops the count, back to your last input.", num("idle", c.idle.threshold_secs / 60, "minutes", 0.5, 240, "any"))}
        ${field("Calls allow", "With the microphone open, you can be silent this long before time stops.", num("call", c.idle.call_threshold_secs / 60, "minutes", 0.5, 480, "any"))}
        ${field("Watching", "Video or audio playing in a window you can see.", check("media", c.idle.media_keeps_active, "Keeps counting as watching, with no limit"))}
        ${field("Awake requests", "Apps that keep the screen on without detected media.", check("inhib", c.idle.count_inhibited_as_passive, "Count as watching too"))}
      `, "These rules are applied when you look at the data, so changing them updates every past day too.")}
      ${sec("goals", "Goals and sessions", `
        ${field("Daily goal", "Screen time you aim to stay under; Today shows how close you are. 0 turns it off.", num("goal", (c.insights.daily_goal_mins || 0) / 60, "hours", 0, 24, "any"))}
        ${field("Session break", "A pause shorter than this doesn't end a session. Switching apps never does.", num("sgap", c.insights.session_gap_secs, "seconds", 5, 3600))}
        ${field("Deep work", "A stretch of time in the categories below at least this long counts as deep work.", num("deep", c.insights.deep_work_mins, "minutes", 5, 480))}
        ${field("Counts as deep work", "Time elsewhere shorter than a session break (a glance at chat) doesn't end a stretch, but isn't counted. None ticked: every category counts.", `<div class="checklist">${c.categories.map((k, i) => check("dwc" + i, (c.insights.deep_work_categories || []).includes(k.name), k.name)).join("")}</div>`)}
      `, "Per-category limits are in Categories below.")}
      ${sec("notify", "Notifications", `
        ${field("Notifications", "Off turns every notice below off: nothing is checked or sent.", check("nall", nt.enabled, "Send desktop notifications"))}
        <div class="nsub" id="nsub">
        ${field("Category limits", "When a category reaches its daily limit (set in Categories).", check("nlim", nt.limits, "Tell me when a limit is reached"))}
        ${field("Daily goal", "When today's screen time reaches your daily goal.", check("ngoal", nt.goal, "Tell me when I reach my goal"))}
        ${field("Heads-up", "A notice this long before a limit or the goal. 0 for none.", num("nwarn", nt.warn_mins, "minutes before", 0, 240))}
        ${field("Codex limits", "When Codex's 5-hour or weekly limit passes this share. Codex reports its limits while it works; a notice comes once per limit, and the dashboard shows a banner until it resets.", `${check("nplan", nt.plan_limits !== false, "Tell me when a limit runs low")}${num("n5h", nt.limit_5h_percent ?? 70, "% of the 5-hour limit", 1, 100)}${num("nweek", nt.limit_week_percent ?? 70, "% of the weekly limit", 1, 100)}`)}
        ${field("Agents", "When Claude Code, Codex, opencode or another agent finishes its turn or waits for your answer while you look at something else. Claude Code says so the moment it happens in the status it keeps for each session, Codex and opencode in their own logs; any other agent counts once it has been quiet this long after working. Clicking the notice brings its terminal tab forward.", `${check("nagents", nt.agents !== false, "Tell me when an agent needs me")}${num("nagentq", nt.agent_quiet_secs ?? 20, "seconds quiet", 5, 600)}`)}
        ${field("Weekly summary", "On the first morning of the week: last week's screen time, top apps and sites, and what your agents did and would cost, against the week before.", check("nweekly", nt.weekly !== false, "Send me a summary every week"))}
        ${field("Sound", "A short sound with each notice.", check("nsound", nt.sound !== false, "Play a sound"))}
        ${field("Breaks", `A reminder after a long stretch on screen. Locking the screen, or stepping away for ${plural(Math.ceil(Math.max(c.idle.threshold_secs, c.insights.session_gap_secs) / 60), "minute")}, starts a new one. It waits until a call or a video ends.`, `${check("nbreak", nt.breaks, "Remind me to take a break")}${num("nbreakmins", nt.break_after_mins, "minutes without a break", 5, 480)}`)}
        </div>
        ${field("Try it", "Shows a sample notice now, so you can see that they reach your desktop.", `<div class="inline"><button type="button" class="btn" id="ntest">Send a test notification</button><span class="msg" id="nmsg"></span></div>`)}
      `, "Plasma's Do Not Disturb holds these too. Each notice comes once a day; a Codex limit notice once per limit.")}
      ${sec("projects", "Projects", `
        ${field("Code editors", "Apps whose window titles name the open project. One per line, by app id or name.", `<textarea id="editors">${esc(lines(c.projects.editors))}</textarea>`)}
        ${field("Rename or merge", "One per line as old=new. Old can be a folder (~/code/site) or a name.", `<textarea id="aliases" spellcheck="false">${esc(lines(c.projects.aliases))}</textarea>`)}
        ${field("Parent folders", "Folders that hold your projects, like ~/projects or ~/sandbox. Each folder directly inside counts as a project, git repository or not.", folderSet("folders", "pfolders", "parent folders"))}
        ${field("Project folders", "Folders that are projects themselves, git repository or not.", folderSet("include", "pinclude", "project folders"))}
        ${field("Not projects", "Folders to leave out everywhere, with everything inside them (a git repository too). Home and the folders holding your projects leave out only themselves. Anywhere else, only git repositories count as projects.", `<textarea id="pignore">${esc(lines(c.projects.ignore))}</textarea>`)}
      `, "Terminal time counts for the git repository the shell is in; editor time for the project in the window title.")}
      ${sec("tracking", "Tracking", `
        ${field("Check every", "Running apps, terminals, agents and the microphone.", num("sample", c.general.sample_interval_secs, "seconds", 2, 300))}
        ${field("Save every", "At most this much is lost if the computer crashes.", num("flush", c.general.flush_interval_secs, "seconds", 5, 600))}
        ${field("Running apps", "", check("running", c.general.track_running, "Record apps that are open, even unused"))}
        ${field("Visible windows", "A window beside the focused one counts as visible if this share of it shows.", num("visfrac", +(c.visibility.min_fraction * 100).toFixed(2), "% of the window", 1, 100, "any"))}
      `)}
      ${sec("agents", "AI agents", `
        ${field("Working when CPU is", "", num("acpu", c.agents.busy_cpu_percent, "% of one core or more", 0.1, 400, "any"))}
        ${field("…or its builds use", "Processes the agent started, like tests and compilers.", num("akid", c.agents.busy_child_cpu_percent, "% of one core or more", 0.1, 1600, "any"))}
        ${field("…or it writes", "Output to its terminal per 10 seconds.", num("awrite", c.agents.busy_write_bytes, "bytes or more", 0, 10000000))}
        ${field("Known agents", "One per line: id | name | names to match", `<textarea id="tools" class="code">${esc(tools)}</textarea>`)}
        ${field("Claude Code cost", "Reads token counts from Claude Code's own logs in ~/.claude, read-only, and prices them at Anthropic's API rates on the Claude Code page. Prompts and replies are never kept.", check("ccost", c.agents.claude_cost !== false, "Show what Claude Code would cost"))}
        ${field("Codex cost", "Reads token counts and plan limits from Codex's own logs in ~/.codex, read-only, and prices them at OpenAI's list prices on the Codex page. Prompts and replies are never kept.", check("xcost", c.agents.codex_cost !== false, "Show what Codex would cost"))}
        ${field("Hermes cost", "Reads token counts from Hermes Agent's own database in ~/.hermes, read-only, and prices them at list prices on the Hermes page. Prompts and replies are never kept.", check("hcost", c.agents.hermes_cost !== false, "Show what Hermes would cost"))}
        ${field("opencode cost", "Reads token counts from opencode's own database in ~/.local/share/opencode, read-only, and prices them at list prices on the opencode page; free models show as free. Prompts and replies are never kept.", check("ocost", c.agents.opencode_cost !== false, "Show what opencode would cost"))}
      `)}
      ${sec("privacy", "Privacy", `
        ${field("Never record these apps", "One per line, by name or app id.", `<textarea id="xapps">${esc(lines(c.privacy.exclude_apps))}</textarea>`)}
        ${field("Never record these sites", "One per line. Subdomains are included.", `<textarea id="xhosts">${esc(lines(c.privacy.exclude_hosts))}</textarea>`)}
        ${field("For those", "", select("xmode", c.privacy.exclude_mode, [["hide", "Count the time as Hidden, keep no details"], ["drop", "Record nothing at all"]]))}
      `)}
      ${sec("browsers", "Browsers", browserSettingsHtml(), "The sidebar's Browsers group lists every browser the extension has connected from, and any with history. Names here are for the dashboard only: history keeps the browser's own.")}
      ${sec("categories", "Categories", `
        <div class="cat-edit" id="cats">${CAT_HEAD}${cats.map(catRow).join("")}</div>
        <div style="margin-top:12px"><button type="button" class="btn" id="addcat">Add category</button></div>
      `, "Sites match their subdomains too; the most specific site wins. Programs beat sites, sites beat apps. A limit shows each day's time against it.")}
      ${sec("data", "Data", `
        ${field("Keep history", "Older recorded time, with its titles, is deleted within the hour. 0 keeps everything.", num("keep", c.general.keep_days, "days", 0, 36500))}
        ${field("Recompute history", "Trends keeps a summary of each finished day. Recompute them after changes it can't notice, like a folder that became a git repository.", `<div class="inline"><button type="button" class="btn" id="recompute">Recompute</button><span class="msg" id="rmsg"></span></div>`)}
        ${field("Export", "Every recorded interval, for your own analysis.", `<div class="inline"><input type="date" id="exfrom" value="${addDays(t0, -6)}"><input type="date" id="exto" value="${t0}"><select id="exfmt"><option value="csv">CSV</option><option value="json">JSON</option></select><a class="btn" id="exlink" href="#">Download</a></div>`)}
      `)}
      <div class="savebar"><button type="submit" class="btn primary">Save changes</button><span class="msg" id="smsg"></span></div>
      </form>
    </div>`);

    const $ = (id) => document.getElementById(id);
    const msg = (text, kind) => {
      $("smsg").textContent = text;
      $("smsg").dataset.kind = kind || "";
    };
    view.querySelectorAll("[data-sec]").forEach((a) =>
      a.addEventListener("click", (e) => {
        e.preventDefault();
        const t = $(`s-${a.dataset.sec}`);
        t.scrollIntoView({ behavior: motionOK() ? "smooth" : "auto", block: "start" });
        t.querySelector("input, select, textarea, button")?.focus({ preventScroll: true });
      }),
    );
    const exlink = () => {
      $("exlink").href = `/api/export?from=${$("exfrom").value}&to=${$("exto").value}&format=${$("exfmt").value}`;
    };
    ["exfrom", "exto", "exfmt"].forEach((id) => $(id).addEventListener("change", exlink));
    exlink();
    $("recompute").addEventListener("click", async () => {
      const btn = $("recompute");
      btn.disabled = true;
      try {
        const res = await send("POST", "/api/recompute");
        $("rmsg").textContent = `Recomputed: Trends will rebuild ${res.cleared} ${res.cleared === 1 ? "day" : "days"}.`;
        $("rmsg").dataset.kind = "";
      } catch (err) {
        $("rmsg").textContent = err.message;
        $("rmsg").dataset.kind = "error";
      } finally {
        btn.disabled = false;
      }
    });

    // The master switch greys out everything it turns off.
    const nSync = () => {
      const on = $("nall").checked;
      $("nsub").dataset.off = String(!on);
      $("nsub").querySelectorAll("input").forEach((x) => (x.disabled = !on));
      $("ntest").disabled = !on;
      if (on) $("nbreakmins").disabled = !$("nbreak").checked;
    };
    ["nall", "nbreak"].forEach((id) => $(id).addEventListener("change", nSync));
    nSync();
    $("ntest").addEventListener("click", async () => {
      const btn = $("ntest");
      btn.disabled = true;
      $("nmsg").textContent = "Sending…";
      $("nmsg").dataset.kind = "";
      try {
        await send("POST", "/api/notify-test");
        $("nmsg").textContent = "Sent. It should be on your screen now.";
        $("nmsg").dataset.kind = "";
      } catch (err) {
        $("nmsg").textContent = err.message;
        $("nmsg").dataset.kind = "error";
      } finally {
        btn.disabled = !$("nall").checked;
      }
    });

    // #/settings/<section> opens at it.
    if (section && SECTIONS.some(([id]) => id === section)) $(`s-${section}`)?.scrollIntoView({ block: "start" });

    // Parent folders and project folders are kept here until Save, like every other field.
    const pf = { folders: [...(c.projects.folders || [])], include: [...(c.projects.include || [])] };
    const drawFolders = () => {
      $("pfolders").innerHTML = folderChips("folders", pf.folders);
      $("pinclude").innerHTML = folderChips("include", pf.include);
    };
    drawFolders();
    $("s-projects").addEventListener("click", async (e) => {
      const rm = e.target.closest("[data-rm]");
      if (rm) {
        const [kind, i] = rm.dataset.rm.split(":");
        pf[kind].splice(Number(i), 1);
        drawFolders();
        return;
      }
      const ch = e.target.closest("[data-choose]");
      if (!ch) return;
      const kind = ch.dataset.choose;
      const got = await folderPicker({
        title: kind === "folders" ? "Choose parent folders" : "Choose project folders",
        note: kind === "folders" ? "Every folder directly inside a chosen folder counts as a project." : "Each chosen folder counts as one project.",
        chosen: pf[kind],
        suggest: kind === "include",
      });
      if (got) {
        pf[kind] = got;
        drawFolders();
      }
      ch.focus();
    });

    lookControls($("lookset"));
    // Display options apply and save at once, like the theme.
    const display = async () => {
      const body = { time_format: $("tfmt").value, show_ms: $("showms").checked, density: $("density").value, motion: $("motion").value };
      root.dataset.density = body.density;
      root.dataset.motion = body.motion;
      Object.assign(prefs().dashboard, body);
      try {
        await send("PUT", "/api/appearance", body);
        msg("Saved.");
      } catch (err) {
        msg(err.message, "error");
      }
    };
    ["tfmt", "showms", "density", "motion"].forEach((id) => $(id).addEventListener("change", display));

    const readCats = () => {
      view.querySelectorAll("[data-cat]").forEach((el) => {
        const i = Number(el.dataset.cat);
        const k = el.dataset.k;
        cats[i][k] = k === "goal_mins" ? Math.max(0, Math.round(Number(el.value) || 0)) : k === "color" || k === "name" ? el.value.trim() : unlines(el.value);
      });
    };
    const drawCats = () => {
      $("cats").innerHTML = CAT_HEAD + cats.map(catRow).join("");
    };
    $("addcat").addEventListener("click", () => {
      readCats();
      cats.splice(cats.length - 2, 0, { name: "New category", color: "#8f98b8", hosts: [], apps: [], programs: [], goal_mins: 0 });
      drawCats();
    });
    $("cats").addEventListener("click", (e) => {
      const b = e.target.closest("[data-delcat]");
      if (!b || b.disabled) return;
      readCats();
      cats.splice(Number(b.dataset.delcat), 1);
      drawCats();
    });

    $("sform").addEventListener("submit", async (e) => {
      e.preventDefault();
      readCats();
      // Check every number field in the page first, and say which one is wrong.
      view.querySelectorAll("[aria-invalid]").forEach((x) => x.removeAttribute("aria-invalid"));
      view.querySelectorAll(".ferr").forEach((x) => x.remove());
      const bad = [...view.querySelectorAll('#sform input[type="number"]')].filter((x) => !x.checkValidity());
      for (const x of bad) markInvalid(x, x.validationMessage);
      if (bad.length) {
        msg(`Fix ${bad.length === 1 ? "the highlighted field" : `the ${bad.length} highlighted fields`} first.`, "error");
        bad[0].focus();
        return;
      }
      const n = (id) => Number($(id).value);
      // Start from the config as it is now, so hand edits to settings this form doesn't show
      // (title patterns, minimum pixels…) are kept.
      let fresh = c;
      try {
        fresh = (await get("/api/settings")).config;
      } catch {
        // Keep the copy loaded with the page.
      }
      const next = structuredClone(fresh);
      next.idle.threshold_secs = Math.round(n("idle") * 60);
      next.idle.call_threshold_secs = Math.round(n("call") * 60);
      next.idle.media_keeps_active = $("media").checked;
      next.idle.count_inhibited_as_passive = $("inhib").checked;
      next.general.sample_interval_secs = n("sample");
      next.general.flush_interval_secs = n("flush");
      next.general.track_running = $("running").checked;
      next.general.week_start = $("weekstart").value;
      next.general.keep_days = n("keep");
      next.visibility.min_fraction = n("visfrac") / 100;
      next.agents.busy_cpu_percent = n("acpu");
      next.agents.busy_child_cpu_percent = n("akid");
      next.agents.busy_write_bytes = n("awrite");
      next.agents.claude_cost = $("ccost").checked;
      next.agents.codex_cost = $("xcost").checked;
      next.agents.hermes_cost = $("hcost").checked;
      next.agents.opencode_cost = $("ocost").checked;
      next.agents.tools = $("tools")
        .value.split("\n")
        .map((l) => l.split("|").map((x) => x.trim()))
        .filter((p) => p[0])
        .map((p) => ({ id: p[0], name: p[1] || p[0], matches: unlines(p[2] || p[0]) }));
      next.privacy.exclude_apps = unlines($("xapps").value);
      next.privacy.exclude_hosts = unlines($("xhosts").value);
      next.privacy.exclude_mode = $("xmode").value;
      next.insights = {
        daily_goal_mins: Math.round(n("goal") * 60),
        session_gap_secs: n("sgap"),
        deep_work_mins: n("deep"),
        deep_work_categories: cats.filter((x) => x.name && origOf.has(x) && $("dwc" + origOf.get(x))?.checked).map((x) => x.name),
      };
      next.projects = {
        editors: unlines($("editors").value),
        aliases: $("aliases").value.split("\n").map((x) => x.trim()).filter(Boolean),
        ignore: unlines($("pignore").value),
        folders: pf.folders,
        include: pf.include,
      };
      next.notifications = {
        enabled: $("nall").checked,
        limits: $("nlim").checked,
        goal: $("ngoal").checked,
        warn_mins: n("nwarn"),
        breaks: $("nbreak").checked,
        break_after_mins: n("nbreakmins"),
        plan_limits: $("nplan").checked,
        limit_5h_percent: n("n5h"),
        limit_week_percent: n("nweek"),
        weekly: $("nweekly").checked,
        sound: $("nsound").checked,
        agents: $("nagents").checked,
        agent_quiet_secs: n("nagentq"),
      };
      next.categories = cats.filter((x) => x.name);
      // Browsers not listed here (no longer seen) keep what they had.
      const listed = new Set([...view.querySelectorAll("[data-bname]")].map((x) => x.dataset.bname));
      const was = fresh.browsers || { hidden: [], names: [] };
      next.browsers = {
        hidden: [...was.hidden.filter((h) => !listed.has(h)), ...[...view.querySelectorAll("[data-bshow]")].filter((x) => !x.checked).map((x) => x.dataset.bshow)],
        names: [
          ...was.names.filter((l) => !listed.has(l.split("=")[0].trim())),
          ...[...view.querySelectorAll("[data-bname]")].filter((x) => x.value.trim()).map((x) => `${x.dataset.bname}=${x.value.trim()}`),
        ],
      };
      Object.assign(next.dashboard, look(), {
        port: n("port"),
        tray: $("tray").checked,
        start_page: $("startpage").value,
        time_format: $("tfmt").value,
        show_ms: $("showms").checked,
        density: $("density").value,
        motion: $("motion").value,
      });
      msg("Saving…");
      try {
        const res = await send("PUT", "/api/settings", { config: next, custom_css: $("css").value });
        const link = document.getElementById("custom-css");
        link.href = "/custom.css?" + Date.now();
        await loadSettings().catch(() => {});
        loadBrowsers();
        loadAgents();
        if (res.redirect) {
          msg(`Saved. Moving to port ${next.dashboard.port}…`);
          setTimeout(() => (location.href = res.redirect), 700);
          return;
        }
        msg("Saved.");
      } catch (err) {
        msg(err.message, "error");
        const el = err.field && FIELD_INPUT[err.field] && $(FIELD_INPUT[err.field]);
        if (el) {
          markInvalid(el, err.message);
          el.focus();
        }
      }
    });
  }

  // Server field names (config paths) to the inputs that edit them.
  const FIELD_INPUT = {
    "dashboard.port": "port",
    "idle.threshold_secs": "idle",
    "idle.call_threshold_secs": "call",
    "general.sample_interval_secs": "sample",
    "general.flush_interval_secs": "flush",
    "general.keep_days": "keep",
    "visibility.min_fraction": "visfrac",
    "agents.busy_cpu_percent": "acpu",
    "agents.busy_child_cpu_percent": "akid",
    "agents.busy_write_bytes": "awrite",
    "agents.tools": "tools",
    "insights.session_gap_secs": "sgap",
    "insights.deep_work_mins": "deep",
    "insights.daily_goal_mins": "goal",
    "notifications.warn_mins": "nwarn",
    "notifications.break_after_mins": "nbreakmins",
    "notifications.limit_5h_percent": "n5h",
    "notifications.limit_week_percent": "nweek",
    "notifications.agent_quiet_secs": "nagentq",
    "projects.aliases": "aliases",
    "projects.folders": "pfolders",
    "projects.include": "pinclude",
    custom_css: "css",
  };

  function browserSettingsHtml() {
    if (!browserList.length) return '<p class="empty">No browser yet. Browsers show up here once the extension connects from one.</p>';
    return `<div class="bset">${browserList
      .map((b) => {
        const renamed = b.name !== b.orig_name ? b.name : "";
        return `<div class="brow"><span class="bname">${browserIcon(b.id)}<span>${esc(b.orig_name)}<em>${esc(b.id === UNKNOWN_ID ? "time from older versions" : b.linked ? b.id : `${b.id}, not linked yet`)}</em></span></span>
          <input type="text" data-bname="${esc(b.id)}" value="${esc(renamed)}" placeholder="${esc(b.orig_name)}" maxlength="60" aria-label="Name for ${esc(b.orig_name)}">
          <label class="check"><input type="checkbox" data-bshow="${esc(b.id)}" ${b.hidden ? "" : "checked"}> In the sidebar</label></div>`;
      })
      .join("")}</div>`;
  }

  function markInvalid(el, text) {
    el.setAttribute("aria-invalid", "true");
    const id = `${el.id}-err`;
    const span = document.createElement("span");
    span.className = "ferr";
    span.id = id;
    span.textContent = text;
    (el.closest(".inline") || el).after(span);
    el.setAttribute("aria-describedby", [el.getAttribute("aria-describedby"), id].filter(Boolean).join(" "));
  }

  // ---------- live status ----------

  function onStatus(s) {
    status = s;
    if (s.server_ms) clockOffset = s.server_ms - Date.now();
    renderRail();
    renderNotices();
    renderBrowserNav();
    renderAgentNav();
    if (currentPage === "browser") renderBrowserLive();
    if (currentPage === "agent") renderAgentLive();
    if (currentPage === "now") renderNow();
    renderNowStrip();
    startTicker();
  }

  async function pollStatus() {
    try {
      onStatus(await get("/api/status"));
    } catch {
      railLive.innerHTML = '<span class="state" data-s="locked">The tracker is not answering</span>';
    }
  }

  // Server-sent events: the tracker pushes its status the moment focus changes. The browser
  // reconnects by itself; a check now and then notices a signed-out session.
  let live = null;
  let lastCheck = 0;
  function connectLive() {
    if (!("EventSource" in window)) {
      setInterval(() => !document.hidden && pollStatus(), 3000);
      return pollStatus();
    }
    live = new EventSource("/api/live");
    live.onmessage = (e) => {
      try {
        onStatus(JSON.parse(e.data));
      } catch {
        // A partial message; the next one replaces it.
      }
    };
    live.onerror = () => {
      railLive.innerHTML = '<span class="state" data-s="locked">Reconnecting</span>';
      if (Date.now() - lastCheck > 10000) {
        lastCheck = Date.now();
        get("/api/status").catch(() => {});
      }
    };
  }

  function renderRail() {
    const s = status;
    const [st, label] = stateOf(s);
    const [app] = focusParts(s && s.focus);
    const html = s && s.viewer
      ? `<span class="state" data-s="paused">Read-only view</span><span class="what">Saved data, nothing is being tracked</span>`
      : `<span class="state" data-s="${st}">${esc(label)}</span><span class="what">${esc(app)}</span>${s && s.focus ? `<span class="clock" data-since="${s.app_since_ms}"></span>` : ""}`;
    const key = `${st}|${label}|${app}|${s && s.app_since_ms}`;
    if (railLive.dataset.key !== key) {
      railLive.dataset.key = key;
      railLive.innerHTML = html;
      railLive.title = s && s.focus ? `${label}: ${focusParts(s.focus).flat().filter(Boolean).join(", ")}` : label;
    }
    const pb = document.getElementById("pausebtn");
    pb.dataset.on = String(!!(s && s.paused));
    pb.title = s && s.paused ? "Paused. Click to resume or change." : "Pause tracking";
  }

  function renderNotices() {
    const s = status;
    if (!s || !s.sources) return;
    const out = [];
    const ext = (s.sources.browser_extension || []).some((e) => e.alive);
    const browserSeen =
      !!s.sources.plasma_browser_integration ||
      /brave|chrom|helium|vivaldi|edge|opera|thorium|firefox|zen|librewolf|floorp|waterfox/i.test((s.focus && s.focus.app) || "");
    const hidden = Number(localStorage.getItem("hide-ext-notice") || 0) > Date.now();
    if (!ext && browserSeen && !hidden) {
      out.push(`<div class="notice"><p>Browser tabs are tracked with a fallback, so two tabs with the same title can be mixed up. Connect the arch-tracker extension for exact tabs (run <code>arch-tracker setup</code> for every step):</p>
        <ol><li>Chromium browsers (Brave, Chrome, Helium, Vivaldi…): open <code>chrome://extensions</code> or <code>brave://extensions</code> and switch on Developer mode.</li>
        <li>Choose Load unpacked and pick <code>${esc(s.extension && s.extension.dir)}</code>; its ID must be <code>${esc(s.extension && s.extension.id)}</code>.</li>
        <li>Firefox, Zen and other Firefox-based browsers: install the signed arch-tracker add-on (.xpi).</li></ol>
        <div class="actions"><button type="button" class="btn" id="hideext">Hide for a week</button></div></div>`);
    }
    if (s.config_error) {
      out.push(`<div class="notice"><p>config.toml has an error, so the last settings that loaded are in use: ${esc(s.config_error)}</p></div>`);
    }
    if (s.dashboard_error) {
      out.push(`<div class="notice"><p>${esc(s.dashboard_error)} The dashboard stays where it is; pick another port in Settings.</p></div>`);
    }
    if (s.sources.idle && !s.sources.idle.ok) {
      out.push(`<div class="notice"><p>Idle detection isn't working, so idle time is being counted. ${esc(s.sources.idle.error || "")}</p></div>`);
    }
    if (s.sources.kwin && !s.sources.kwin.ok && !s.sources.kwin.waiting) {
      const k = s.sources.kwin;
      const desk = k.desktop || "KDE Plasma";
      if (k.supported === false) {
        // Xfce, Cinnamon, COSMIC, an X11 session...: no source of windows to wait for.
        out.push(`<div class="notice"><p>Windows can't be read on ${esc(desk)}, so apps and window titles aren't tracked. Idle time, media, terminals and agents still are. arch-tracker reads windows on KDE Plasma, GNOME, Hyprland, Sway and niri.</p></div>`);
      } else {
        const fix = k.error
          ? `arch-tracker ${k.error}.`
          : {
              "KDE Plasma": "The tracker reloads its KWin script automatically; if this stays, restart it with systemctl --user restart arch-tracker (without systemd: stop the daemon, then run arch-tracker daemon).",
              GNOME: "Check that the arch-tracker GNOME Shell extension is on (gnome-extensions enable arch-tracker@archtracker.dev), then log out and back in.",
            }[desk] || "The tracker keeps reconnecting; arch-tracker doctor says what it needs.";
        out.push(`<div class="notice"><p>${esc(desk === "KDE Plasma" ? "KWin" : desk)} hasn't reported windows for a few minutes. ${esc(fix)}</p></div>`);
      }
    }
    for (const w of limitWarnings()) {
      out.push(
        '<div class="notice limit"><p>Codex has used ' + Math.round(w.used_percent) + "% of its " + esc(w.name) + " limit" +
          (w.resets_ms ? ", which resets " + esc(whenLabel(w.resets_ms)) : "") +
          '. <a href="#/agent/codex/1">Open Codex</a></p><div class="actions"><button type="button" class="btn" data-hidelimit="' + esc(w.key) + '">Hide until it resets</button></div></div>',
      );
    }
    const html = out.join("");
    if (noticesEl.innerHTML !== html) noticesEl.innerHTML = html;
  }

  // Codex's plan limits past the level chosen in Settings (/api/limits, every few minutes).
  let limitInfo = null;
  // "Hide until it resets" is remembered per limit window; forget windows long past.
  for (const k of Object.keys(localStorage)) {
    const at = Number(k.startsWith("hide-limit:") ? k.split(":").pop() : NaN);
    if (at && at < Date.now() - 8 * 86400000) localStorage.removeItem(k);
  }
  async function loadLimits() {
    try {
      limitInfo = await get("/api/limits");
    } catch {
      return;
    }
    renderNotices();
  }
  function limitWarnings() {
    const l = limitInfo;
    if (!l || !l.on || !l.limits) return [];
    const now = Date.now();
    return (l.limits.windows || [])
      .map((w) => {
        const level = w.minutes === 10080 ? l.week : l.five;
        const name = w.minutes === 300 ? "5-hour" : w.minutes === 10080 ? "weekly" : dur(w.minutes * 60);
        return { ...w, level, name, key: w.minutes + ":" + (w.resets_ms || l.limits.at_ms) };
      })
      .filter(
        (w) =>
          w.used_percent >= w.level &&
          !(w.resets_ms && w.resets_ms <= now) &&
          now - l.limits.at_ms <= w.minutes * 60000 &&
          !localStorage.getItem("hide-limit:" + w.key),
      );
  }

  // ---------- folder picker ----------

  // Browsers never tell a page where a folder really is, so the tracker lists the folders inside
  // your home folder itself (/api/folders) and the picker chooses from that. Choices survive moving
  // between folders; Done hands back the whole set, Cancel or Escape changes nothing.
  let picker = null;
  function folderPicker({ title, note, chosen, suggest }) {
    if (!picker) {
      picker = document.createElement("dialog");
      picker.className = "pop picker";
      picker.setAttribute("aria-labelledby", "picker-title");
      document.body.append(picker);
    }
    const sel = new Set(chosen);
    let data = null;
    let error = "";
    let result = null;
    const chevron = '<svg class="ico" viewBox="0 0 24 24" aria-hidden="true"><path d="M10 7l5 5-5 5"/></svg>';
    const box = (path) => `<input type="checkbox" data-pick="${esc(path)}" ${sel.has(path) ? "checked" : ""} aria-label="Choose ${esc(path)}">`;
    const tags = (d) => (d.git ? '<span class="tag">git</span>' : "");
    const crumbs = (path) => {
      const parts = path.split("/");
      return parts
        .map((name, i) => {
          const to = parts.slice(0, i + 1).join("/");
          const here = i === parts.length - 1;
          return `<button type="button" class="crumb" data-go="${esc(to)}" ${here ? 'aria-current="location"' : ""}>${esc(name === "~" ? "Home" : name)}</button>`;
        })
        .join('<span class="sep" aria-hidden="true">/</span>');
    };
    const draw = () => {
      const at = data ? data.path : "~";
      const rows = [];
      if (data && at !== "~") rows.push(`<li class="prow here">${box(at)}<span class="plabel">This folder <span class="sub">${esc(at)}</span></span></li>`);
      if (data && suggest && at === "~" && data.suggested && data.suggested.length) {
        rows.push('<li class="psec">Worked in lately, not counted as projects yet</li>');
        for (const s of data.suggested) rows.push(`<li class="prow">${box(s.path)}<span class="plabel">${esc(s.path)} <span class="sub">${esc(dur(s.secs))}</span></span></li>`);
        rows.push('<li class="psec">Folders in your home folder</li>');
      }
      if (data) {
        for (const d of data.dirs) rows.push(`<li class="prow">${box(d.path)}<button type="button" class="enter" data-go="${esc(d.path)}" aria-label="Open ${esc(d.name)}"><span>${esc(d.name)}</span>${tags(d)}${chevron}</button></li>`);
        if (!data.dirs.length) rows.push('<li class="pempty">No folders inside.</li>');
        if (data.truncated) rows.push('<li class="pempty">Only the first 1000 folders are shown.</li>');
      } else rows.push(`<li class="pempty">${error ? esc(error) : "Loading…"}</li>`);
      picker.innerHTML = `<header>
          <h2 id="picker-title">${esc(title)}</h2>
          <p class="sub">${esc(note)}</p>
          <nav class="crumbs" aria-label="Folder">${crumbs(at)}</nav>
        </header>
        <ul class="plist">${rows.join("")}</ul>
        <footer><span class="sub" role="status">${sel.size} chosen</span>
          <div class="actions"><button type="button" class="btn" data-cancel>Cancel</button><button type="button" class="btn primary" data-done>Done</button></div>
        </footer>`;
    };
    const load = async (path) => {
      try {
        data = await get(`/api/folders?path=${encodeURIComponent(path)}${suggest ? "&suggest=true" : ""}`);
        error = "";
      } catch (e) {
        error = e.message;
      }
      draw();
      picker.querySelector(".plist").scrollTop = 0;
    };
    return new Promise((resolve) => {
      picker.onclick = (e) => {
        const go = e.target.closest("[data-go]");
        if (go) {
          // Keyboard users land on the folder they are in now.
          load(go.dataset.go).then(() => picker.querySelector(".crumb[aria-current]")?.focus());
          return;
        }
        if (e.target.closest("[data-done]")) {
          result = [...sel];
          picker.close();
        } else if (e.target.closest("[data-cancel]")) picker.close();
      };
      picker.onchange = (e) => {
        const p = e.target.dataset && e.target.dataset.pick;
        if (!p) return;
        if (e.target.checked) sel.add(p);
        else sel.delete(p);
        const n = picker.querySelector("footer [role=status]");
        if (n) n.textContent = `${sel.size} chosen`;
      };
      picker.onclose = () => resolve(result);
      draw();
      picker.showModal();
      popIn(picker);
      load("~");
    });
  }

  // ---------- popovers: pause menu and theme ----------

  // Places a popover next to its trigger: above it in the sidebar, below it in the top bar.
  function place(pop, btn) {
    const r = btn.getBoundingClientRect();
    pop.style.left = "0px";
    pop.style.top = "0px";
    const w = pop.offsetWidth;
    const h = pop.offsetHeight;
    const above = r.top - h - 10 > 8;
    const left = Math.max(8, Math.min(r.left, innerWidth - w - 8));
    pop.style.left = `${left}px`;
    pop.style.top = `${above ? r.top - h - 10 : r.bottom + 10}px`;
    pop.style.setProperty("--origin", `${r.left + r.width / 2 - left}px ${above ? "100%" : "0%"}`);
  }
  const pops = [];
  function popover(btn, pop, fill, onOpen) {
    const open = async (show) => {
      if (show) {
        await fill();
        pops.forEach((p) => p !== pop && closeOf(p)(false));
      }
      pop.hidden = !show;
      btn.setAttribute("aria-expanded", String(show));
      if (show) {
        place(pop, btn);
        popIn(pop);
        onOpen && onOpen();
      }
    };
    pop._open = open;
    pops.push(pop);
    btn.addEventListener("click", () => open(pop.hidden));
    return open;
  }
  const closeOf = (pop) => pop._open;
  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape") return;
    for (const p of pops) {
      if (!p.hidden) {
        p._open(false);
        document.querySelector(`[aria-controls="${p.id}"]`)?.focus();
      }
    }
  });
  document.addEventListener("click", (e) => {
    // A redraw inside a popover detaches the clicked element: that click was inside.
    if (!e.target.isConnected) return;
    for (const p of pops) {
      const btn = document.querySelector(`[aria-controls="${p.id}"]`);
      if (!p.hidden && !p.contains(e.target) && !btn?.contains(e.target)) p._open(false);
    }
  });

  const pauseMenu = document.getElementById("pausemenu");
  const pauseOpen = popover(
    document.getElementById("pausebtn"),
    pauseMenu,
    async () => {
      const s = status || {};
      pauseMenu.innerHTML = s.paused
        ? `<button type="button" role="menuitem" data-resume>Resume tracking<span>${s.paused_until_ms ? `paused until ${esc(hm(s.paused_until_ms))}` : "paused"}</span></button>`
        : [
            [30, "Pause for 30 minutes"],
            [60, "Pause for 1 hour"],
            [120, "Pause for 2 hours"],
            ["", "Pause until I resume"],
          ]
            .map(([m, l]) => `<button type="button" role="menuitem" data-pause="${m}">${l}<span>${m ? `until ${esc(hm(Date.now() + m * 60000))}` : ""}</span></button>`)
            .join("");
    },
    () => pauseMenu.querySelector("button")?.focus(),
  );
  pauseMenu.addEventListener("click", async (e) => {
    const b = e.target.closest("button");
    if (!b) return;
    try {
      if (b.matches("[data-resume]")) await send("POST", "/api/resume");
      else await send("POST", "/api/pause", { minutes: b.dataset.pause ? Number(b.dataset.pause) : null });
    } catch (err) {
      pauseMenu.innerHTML = `<p class="sub" style="margin:8px">${esc(err.message)}</p>`;
      return;
    }
    pauseOpen(false);
    document.getElementById("pausebtn").focus();
    pollStatus();
  });
  pauseMenu.addEventListener("keydown", (e) => {
    const items = [...pauseMenu.querySelectorAll("button")];
    const i = items.indexOf(document.activeElement);
    const to = { ArrowDown: i + 1, ArrowUp: i - 1, Home: 0, End: items.length - 1 }[e.key];
    if (to === undefined || !items.length) return;
    e.preventDefault();
    items[(to + items.length) % items.length].focus();
  });

  // ---------- one-click rules: the ⋯ menu on rows and projects ----------

  // One menu for every row. It moves to the row's ⋯ button when it opens.
  const ruleMenu = document.createElement("div");
  ruleMenu.className = "pop menu";
  ruleMenu.id = "rulemenu";
  ruleMenu.setAttribute("role", "menu");
  ruleMenu.setAttribute("aria-label", "Rules");
  ruleMenu.hidden = true;
  document.body.append(ruleMenu);
  let ruleBtn = null; // the ⋯ button the open menu belongs to
  // Escape and outside clicks close it through pops, like the other menus.
  ruleMenu._open = (show) => {
    if (!show) ruleClose();
  };
  pops.push(ruleMenu);

  function ruleClose() {
    if (ruleMenu.hidden) return;
    ruleMenu.hidden = true;
    if (ruleBtn) ruleBtn.setAttribute("aria-expanded", "false");
  }

  // Shown above the menu's items, so the form or list stays as it was.
  function ruleError(msg) {
    let p = ruleMenu.querySelector(".rule-err");
    if (!p) {
      p = document.createElement("p");
      p.className = "sub rule-err";
      ruleMenu.prepend(p);
    }
    p.textContent = msg;
  }

  function ruleCategoryHtml(btn) {
    const cur = btn.dataset.cat;
    const items = (prefs().categories || [])
      .map((c) => `<button type="button" role="menuitemradio" aria-checked="${c.name === cur}" data-set-cat="${esc(c.name)}"><span class="mi"><i class="sw" style="--c:${safeColor(c.color, c.name)}"></i>${esc(c.name)}</span></button>`)
      .join("");
    const leave = btn.dataset.rule === "app" ? "Don't record this app" : btn.dataset.rule === "site" ? "Don't record this site" : "";
    return `<div class="psec">Category</div>${items}${leave ? `<hr><button type="button" role="menuitem" data-exclude>${leave}</button>` : ""}`;
  }

  function ruleProjectHtml(btn) {
    const key = btn.dataset.key;
    const folder = key.startsWith("/") || key.startsWith("~");
    return `<button type="button" role="menuitem" data-rename>Rename or merge…</button>${folder ? `<button type="button" role="menuitem" data-not-project>Not a project</button>` : ""}`;
  }

  function ruleRenameHtml(btn) {
    return `<form class="rule-form"><label for="rulename">New name</label><input id="rulename" type="text" value="${esc(btn.dataset.name)}" spellcheck="false" autocomplete="off"><p class="sub">Give it another project's name to merge the two.</p><div class="rule-actions"><button type="button" class="btn ghost" data-cancel>Cancel</button><button type="submit" class="btn primary">Save</button></div></form>`;
  }

  function ruleOpen(btn) {
    if (!ruleMenu.hidden && ruleBtn === btn) return ruleClose();
    document.querySelectorAll('[aria-controls="rulemenu"]').forEach((b) => {
      b.removeAttribute("aria-controls");
      b.setAttribute("aria-expanded", "false");
    });
    pops.forEach((p) => p !== ruleMenu && closeOf(p)(false));
    ruleBtn = btn;
    btn.setAttribute("aria-controls", "rulemenu");
    btn.setAttribute("aria-expanded", "true");
    ruleMenu.innerHTML = btn.dataset.rule === "project" ? ruleProjectHtml(btn) : ruleCategoryHtml(btn);
    ruleMenu.hidden = false;
    place(ruleMenu, btn);
    popIn(ruleMenu);
    (ruleMenu.querySelector('[aria-checked="true"]') || ruleMenu.querySelector("button"))?.focus();
  }

  // Saves a rule. On success the menu closes and the page is drawn again with the new settings.
  async function ruleSave(body) {
    try {
      await send("POST", "/api/rule", body);
    } catch (err) {
      ruleError(err.message);
      return;
    }
    ruleClose();
    await loadSettings().catch(() => null);
    route(true);
  }

  view.addEventListener("click", (e) => {
    const b = e.target.closest(".rowmenu");
    if (b && view.contains(b)) ruleOpen(b);
  });
  ruleMenu.addEventListener("click", (e) => {
    const b = e.target.closest("button");
    if (!b || !ruleBtn) return;
    const target = RULE_TARGET[ruleBtn.dataset.rule];
    const key = ruleBtn.dataset.key;
    const name = ruleBtn.dataset.name;
    if (b.hasAttribute("data-rename")) {
      ruleMenu.innerHTML = ruleRenameHtml(ruleBtn);
      const input = ruleMenu.querySelector("input");
      input.focus();
      input.select();
    } else if (b.hasAttribute("data-cancel")) {
      ruleMenu.innerHTML = ruleProjectHtml(ruleBtn);
      ruleMenu.querySelector("button")?.focus();
    } else if (b.hasAttribute("data-not-project")) {
      ruleSave({ kind: "not_project", project: key });
    } else if (b.hasAttribute("data-exclude")) {
      ruleSave({ kind: "exclude", target, value: key, name });
    } else if (b.dataset.setCat !== undefined) {
      ruleSave({ kind: "category", target, value: key, name, category: b.dataset.setCat });
    }
  });
  ruleMenu.addEventListener("submit", (e) => {
    e.preventDefault();
    if (!ruleBtn) return;
    const to = ruleMenu.querySelector("#rulename").value.trim();
    ruleSave({ kind: "rename", project: ruleBtn.dataset.key, to });
  });
  ruleMenu.addEventListener("keydown", (e) => {
    if (e.target.matches("input")) return;
    const items = [...ruleMenu.querySelectorAll("button")];
    const i = items.indexOf(document.activeElement);
    const to = { ArrowDown: i + 1, ArrowUp: i - 1, Home: 0, End: items.length - 1 }[e.key];
    if (to === undefined || !items.length) return;
    e.preventDefault();
    items[(to + items.length) % items.length].focus();
  });

  let palettesCache = null;
  async function palettes() {
    if (!palettesCache) palettesCache = (settings || (await loadSettings())).palettes;
    return palettesCache;
  }

  let lookSaveTimer = null;
  function saveLook() {
    clearTimeout(lookSaveTimer);
    lookSaveTimer = setTimeout(async () => {
      try {
        const r = await send("PUT", "/api/appearance", look());
        applyLook(r.dashboard);
        lookMsg("");
      } catch (err) {
        // A read-only view (403) or a network error stays quiet: the look still applies to this page.
        // A config.toml that does not parse refuses the change (409), so say why it did not stick.
        if (err.status === 409) lookMsg(err.message);
      }
    }, 250);
  }

  // Shows a note in every theme popover (the one in the top bar and the one in Settings).
  function lookMsg(text) {
    document.querySelectorAll(".look-msg").forEach((m) => (m.textContent = text));
  }

  // Category colours are inline styles, so pages redraw when they switch (not Settings: unsaved edits).
  function redrawForLook() {
    if (currentPage !== "settings") route(true);
  }

  async function lookControls(el) {
    if (!el) return;
    let pals;
    try {
      pals = await palettes();
    } catch (e) {
      el.textContent = e.message;
      return;
    }
    const draw = () => {
      const l = look();
      const p = pals.find((x) => x.id === l.palette) || pals[0];
      const seg = (key, label, values, names) =>
        `<div class="look-row"><span class="look-k" id="lk-${key}-${el.id}">${label}</span><div class="seg" role="radiogroup" aria-labelledby="lk-${key}-${el.id}">${values
          .map((v, i) => `<button type="button" role="radio" data-look="${key}" data-v="${esc(v)}" aria-checked="${l[key] === v}">${esc(names[i])}</button>`)
          .join("")}</div></div>`;
      el.innerHTML = `
        ${seg("palette", "Theme", pals.map((x) => x.id), pals.map((x) => x.name))}
        ${seg("theme", "Mode", ["system", "dark", "light"], ["System", "Dark", "Light"])}
        ${p.dark.length > 1 ? seg("dark_flavor", "Dark flavour", p.dark, p.dark.map((f) => FLAVOR[f] || cap(f))) : ""}
        <div class="look-row"><span class="look-k" id="lk-accent-${el.id}">Accent</span><div class="swatches" role="radiogroup" aria-labelledby="lk-accent-${el.id}">${p.accents
          .map((a) => `<button type="button" role="radio" class="swatch" data-look="accent" data-v="${a}" aria-checked="${l.accent === a}" title="${cap(a)}" aria-label="${cap(a)}" style="--sw:var(--p-${a})"></button>`)
          .join("")}</div></div>
        <label class="check"><input type="checkbox" data-look="theme_categories" ${l.theme_categories ? "checked" : ""}>Category colours follow the theme</label>
        <p class="look-note">Light mode uses ${esc(FLAVOR[p.light] || cap(p.light))}.${p.id === "aizome" ? " Aizome keeps the category colours from Settings." : ""}</p>
        <div class="look-msg" role="status"></div>`;
    };
    draw();
    el.addEventListener("click", (e) => {
      const b = e.target.closest("button[data-look]");
      if (!b) return;
      const l = look();
      const k = b.dataset.look;
      const v = b.dataset.v;
      if (k === "palette" && v !== l.palette) {
        const p = pals.find((x) => x.id === v);
        Object.assign(l, { palette: v, dark_flavor: p.dark[0], accent: p.accents[0] });
      } else l[k] = v;
      applyLook(l);
      draw();
      el.querySelector(`[data-look="${k}"][data-v="${v}"]`)?.focus();
      saveLook();
      if (k === "palette") redrawForLook();
    });
    el.addEventListener("change", (e) => {
      if (!e.target.matches('input[data-look="theme_categories"]')) return;
      applyLook({ ...look(), theme_categories: e.target.checked });
      saveLook();
      redrawForLook();
    });
  }

  const lookPop = document.getElementById("lookpop");
  let lookReady = false;
  popover(
    document.getElementById("lookbtn"),
    lookPop,
    async () => {
      if (!lookReady) {
        lookReady = true;
        await lookControls(lookPop);
      }
    },
    () => lookPop.querySelector('[aria-checked="true"]')?.focus(),
  );

  // ---------- sidebar ----------

  const collapseBtn = document.getElementById("collapse");
  function setCollapsed(on) {
    shell.dataset.collapsed = String(on);
    collapseBtn.setAttribute("aria-pressed", String(on));
    collapseBtn.title = on ? "Expand the sidebar" : "Collapse the sidebar";
    localStorage.setItem("rail-collapsed", on ? "1" : "");
    requestAnimationFrame(moveGlide);
  }
  collapseBtn.addEventListener("click", () => setCollapsed(shell.dataset.collapsed !== "true"));

  // The highlight behind the current page slides there (it appears in place the first time).
  const glide = document.querySelector(".glide");
  function moveGlide() {
    const a = document.querySelector('.nav a[aria-current="page"]');
    // A browser in the folded Browsers group has no place to slide to.
    if (!a || !a.offsetParent) {
      glide.style.setProperty("--glide-o", "0");
      return;
    }
    glide.style.setProperty("--glide-y", `${a.offsetTop}px`);
    glide.style.setProperty("--glide-h", `${a.offsetHeight}px`);
    glide.style.setProperty("--glide-o", "1");
    if (!glide.classList.contains("ready")) requestAnimationFrame(() => requestAnimationFrame(() => glide.classList.add("ready")));
  }
  addEventListener("resize", moveGlide);

  // The skip link moves focus without changing the hash (which would re-route).
  document.getElementById("skip")?.addEventListener("click", (e) => {
    e.preventDefault();
    view.focus();
  });

  // ---------- router ----------

  const PAGES = ["now", "today", "timeline", "apps", "projects", "trends", "week", "settings"];
  let navCurrent = "";
  function markNav() {
    document.querySelectorAll(".nav a").forEach((a) => {
      if (a.dataset.route === navCurrent) a.setAttribute("aria-current", "page");
      else a.removeAttribute("aria-current");
    });
  }
  const safeDecode = (s) => {
    try {
      return decodeURIComponent(s);
    } catch {
      return s;
    }
  };
  function route(sameView) {
    ruleClose();
    clearInterval(refreshTimer);
    refreshTimer = null;
    currentDay = null;
    const gen = ++renderGen;
    const start = prefs().dashboard.start_page || "today";
    const h = location.hash.replace(/^#\/?/, "") || start;
    const parts = h.split("/");
    const [page, arg] = parts;
    // The Agents and Claude Code pages moved under AI agents.
    if (page === "agents" || page === "claude") {
      history.replaceState(null, "", agentHash(page === "claude" ? "claude" : AGENT_ALL, arg || (page === "claude" ? "30" : "7")));
      return route(sameView);
    }
    const key = page === "day" ? "today" : page === "browser" || page === "agent" ? page : PAGES.includes(page) ? page : "today";
    if (key !== currentPage && !sameView) enterNext = true;
    currentPage = key;
    const bid = page === "browser" ? safeDecode(parts[1] || "") || ALL_ID : "";
    const aid = page === "agent" ? safeDecode(parts[1] || "") || AGENT_ALL : "";
    navCurrent = page === "browser" ? `browser:${bid}` : page === "agent" ? `agent:${aid}` : key;
    if (page !== "browser") bState = null;
    if (page !== "agent") aState = null;
    markNav();
    moveGlide();
    // One title for every page: the tracker records this tab too, and a title that changed with the
    // page would show up as a new window each time you moved around.
    document.title = "arch-tracker";
    const date = /^\d{4}-\d{2}-\d{2}$/.test(arg || "") ? arg : today();
    const valid = (r, list) => (list.some(([v]) => v === r) ? r : null);
    switch (page) {
      case "now":
        return pageNow(gen);
      case "day":
        return pageDay(date, false, gen);
      case "timeline":
        return pageTimeline(date, false, gen);
      case "apps":
        return pageApps(valid(arg, RANGES) || "1", gen);
      case "projects":
        return pageProjects(valid(arg, RANGES) || "7", gen);
      case "trends":
        return pageTrends(valid(arg, RANGES.slice(1)) || "30", gen);
      case "week":
        return pageWeek(date, gen);
      case "settings":
        // Clawd's settings moved to the Claude Code page.
        if (arg === "overlay") {
          history.replaceState(null, "", "#/agent/claude/clawd");
          return route(sameView);
        }
        return pageSettings(gen, arg);
      case "agent": {
        if (aid === "claude" && parts[2] === "clawd") return pageClawd(gen);
        if (aid === "codex" && parts[2] === "pet") return pageCodexPet(gen);
        const n = valid(parts[2], AGENT_RANGES) || "1";
        let d = /^\d{4}-\d{2}-\d{2}$/.test(parts[3] || "") ? parts[3] : today();
        if (d > today()) d = today();
        return pageAgent(aid, n, d, gen);
      }
      case "browser": {
        const n = valid(parts[2], RANGES) || "1";
        let d = /^\d{4}-\d{2}-\d{2}$/.test(parts[3] || "") ? parts[3] : today();
        if (d > today()) d = today();
        return pageBrowser(bid, n, d, gen);
      }
      default:
        return pageDay(today(), false, gen);
    }
  }

  // Keys: 1-9 open the pages in sidebar order; on day pages, arrows move a day and t goes to today.
  document.addEventListener("keydown", (e) => {
    if (e.target.closest("input, textarea, select, [contenteditable], #ribbon, .pop") || e.altKey || e.ctrlKey || e.metaKey) return;
    const i = "123456789".indexOf(e.key);
    if (i >= 0) {
      location.hash = `#/${PAGES[i]}`;
      return;
    }
    if (currentPage === "agent" && aState) {
      const { id, n, date } = aState;
      if (e.key === "ArrowLeft") location.hash = agentHash(id, n, addDays(date, -1));
      else if (e.key === "ArrowRight" && date < today()) location.hash = agentHash(id, n, addDays(date, 1));
      else if (e.key === "t") location.hash = agentHash(id, n);
      return;
    }
    if (currentPage === "browser" && bState) {
      const { id, n, date } = bState;
      if (e.key === "ArrowLeft") location.hash = browserHash(id, n, addDays(date, -1));
      else if (e.key === "ArrowRight" && date < today()) location.hash = browserHash(id, n, addDays(date, 1));
      else if (e.key === "t") location.hash = browserHash(id, n);
      return;
    }
    const daily = currentPage === "today" || currentPage === "timeline";
    if (!daily || !currentDay) return;
    const base = currentPage === "today" ? "day" : "timeline";
    const home = currentPage === "today" ? "#/today" : "#/timeline";
    if (e.key === "ArrowLeft") location.hash = `#/${base}/${addDays(currentDay, -1)}`;
    else if (e.key === "ArrowRight" && currentDay < today()) {
      const next = addDays(currentDay, 1);
      location.hash = next === today() ? home : `#/${base}/${next}`;
    } else if (e.key === "t") location.hash = home;
  });

  bindRows(view);
  addEventListener("hashchange", () => route());
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) return;
    startTicker();
    if (refreshTimer) refreshToday();
  });
  setCollapsed(localStorage.getItem("rail-collapsed") === "1");
  loadSettings()
    .catch(() => null)
    .then(() => {
      route();
      connectLive();
      loadBrowsers();
      loadAgents();
      loadLimits();
      // Today's time per browser and agent in the sidebar, and Codex's limits.
      setInterval(() => {
        if (document.hidden) return;
        loadBrowsers();
        loadAgents();
        loadLimits();
      }, 60000);
    });
})();
