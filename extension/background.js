// arch-tracker companion: reports which tab is active in each window, as host + title only,
// to the local arch-tracker daemon through native messaging. Nothing leaves this machine.
// Paths and queries are never sent, not even as the URL a loading tab shows as its title.
// Private (incognito) windows only report that time was spent: no host, title or audio.
//
// One script for both builds: Chromium-family browsers run it as an MV3 service worker
// (manifest.json), Firefox-family browsers as a persistent MV2 background page
// (manifest.firefox.json). Firefox's chrome.* is callback-only there; browser.* returns promises.

const api = globalThis.browser ?? globalThis.chrome;

const HOST = "dev.archtracker.native";
// A missing or crashing host is only reported later, through onDisconnect. So the backoff is
// reset only once a port has stayed up this long; otherwise the browser would respawn a broken
// host every second, forever.
const STABLE_MS = 5000;
let port = null;
let retryMs = 1000;
let retryTimer = null;
let timer = null;

function hostOf(url) {
  if (!url) return "";
  try {
    const u = new URL(url);
    if (u.protocol === "http:" || u.protocol === "https:") return u.host.toLowerCase();
    if (u.protocol === "file:") return "file://";
    if (u.protocol === "about:") {
      // Firefox reader view wraps the page: count it as that site.
      if (u.pathname === "reader") return hostOf(u.searchParams.get("url"));
      return "about:" + u.pathname; // about:newtab, about:preferences (no query)
    }
    return u.protocol + "//" + u.hostname; // brave://newtab, chrome-extension://<id>, moz-extension://<uuid>
  } catch {
    return "";
  }
}

const bare = (s) =>
  s
    .trim()
    .toLowerCase()
    .replace(/^[a-z][a-z0-9+.-]*:\/\//, "")
    .replace(/^www\./, "");

function decoded(s) {
  try {
    return decodeURI(s);
  } catch {
    return s;
  }
}

// Untitled and loading tabs show their URL as the title ("example.com/search?q=..."), which
// would leak the path and query.
function urlLikeTitle(title, url, host) {
  const t = bare(title);
  if (!t) return false;
  if (/^(https?|file):\/\//i.test(title.trim())) return true;
  const h = bare(host);
  if (h && t.startsWith(h) && /^[/?#]/.test(t.slice(h.length))) return true;
  // The browser writes a loading tab's host as you read it ("bücher.de/..."), the URL holds it
  // encoded ("xn--bcher-kva.de"): compared once encoded the same way.
  const lead = /^([^\s/?#]+)[/?#]/.exec(t);
  if (h && lead) {
    try {
      if (bare(new URL("http://" + lead[1]).host) === h) return true;
    } catch {
      // Not a host.
    }
  }
  for (const u of new Set([url, decoded(url)])) {
    const b = bare(u);
    if (b && (t.startsWith(b) || (b.startsWith(t) && t.length > h.length))) return true;
  }
  return false;
}

function tabInfo(t, priv) {
  if (priv) {
    // Time only: the daemon counts it as private browsing.
    return { id: t.id, active: !!t.active, audible: false, muted: false, host: "", title: "", split: null };
  }
  const url = t.url || t.pendingUrl || "";
  const host = hostOf(url);
  const title = t.title || "";
  return {
    id: t.id,
    active: !!t.active,
    audible: !!t.audible,
    muted: !!(t.mutedInfo && t.mutedInfo.muted),
    host,
    title: urlLikeTitle(title, url, host) ? "" : title,
    split: typeof t.splitViewId === "number" && t.splitViewId >= 0 ? t.splitViewId : null,
  };
}

// The last snapshot the daemon heard, as JSON. Favicon and loading updates repeat it exactly,
// so those are skipped until the heartbeat interval has passed.
let lastJson = null;
let lastSentAt = 0;
const REPEAT_GAP_MS = 15000;

async function sendSnapshot() {
  timer = null;
  if (!port) return;
  let wins;
  try {
    wins = await api.windows.getAll({ populate: true, windowTypes: ["normal", "popup", "app"] });
  } catch {
    return;
  }
  const windows = wins.map((w) => ({
    id: w.id,
    focused: !!w.focused,
    incognito: !!w.incognito,
    type: w.type || "normal",
    tabs: (w.tabs || []).map((t) => tabInfo(t, !!w.incognito)),
  }));
  const json = JSON.stringify(windows);
  if (json === lastJson && Date.now() - lastSentAt < REPEAT_GAP_MS) return;
  try {
    port.postMessage({ type: "snapshot", windows });
    lastJson = json;
    lastSentAt = Date.now();
  } catch {
    // Port died between checks; onDisconnect reconnects.
  }
}

function schedule() {
  if (!timer) timer = setTimeout(sendSnapshot, 120);
}

function connect() {
  retryTimer = null;
  let p;
  try {
    p = api.runtime.connectNative(HOST);
  } catch {
    port = null;
    return reconnectLater();
  }
  port = p;
  lastJson = null; // a new port always gets a full snapshot first
  const stable = setTimeout(() => {
    if (port === p) retryMs = 1000;
  }, STABLE_MS);
  p.onDisconnect.addListener(() => {
    clearTimeout(stable);
    void api.runtime.lastError; // read it, or Chromium logs "Unchecked runtime.lastError"
    if (port === p) port = null;
    reconnectLater();
  });
  schedule();
}

function reconnectLater() {
  if (retryTimer) return;
  retryTimer = setTimeout(connect, retryMs);
  retryMs = Math.min(retryMs * 2, 60000);
}

for (const ev of [
  api.tabs.onActivated,
  api.tabs.onUpdated,
  api.tabs.onRemoved,
  api.tabs.onCreated,
  api.tabs.onReplaced, // not in Firefox
  api.tabs.onAttached,
  api.tabs.onDetached,
  api.tabs.onMoved,
  api.windows.onFocusChanged,
  api.windows.onCreated,
  api.windows.onRemoved,
]) {
  if (ev) ev.addListener(schedule);
}

// Heartbeat: lets the daemon know the extension is alive (and keeps the worker awake).
setInterval(() => {
  if (port) schedule();
}, 20000);

api.runtime.onStartup.addListener(() => {
  if (!port && !retryTimer) connect();
});
connect();
