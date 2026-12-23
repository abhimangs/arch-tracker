//! The tracker actor: owns the live picture of the desktop and turns it into spans.

use super::{Event, SharedRef};
use crate::config::Config;
use crate::desktop::DesktopIndex;
use crate::ipc::Request;
use crate::model::{Kind, Subject};
use crate::sources::browser::{self, ExtMsg, ExtTab, ExtWindow, pbi::PbiTab, snss};
use crate::sources::kwin::{self, Win};
use crate::sources::media::{self, Player};
use crate::sources::terminal::{self, TermInfo, agents, procfs::ProcTable, tools::Projects};
use crate::sources::{idle, session};
use crate::store::Store;
use crate::store::ledger::Ledger;
use crate::util::{self, now_ms};
use serde_json::json;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

/// What the Claude overlay is told: (the pid in front of you, Claude processes: pid, busy, folder).
/// What the overlay was last told: the session in front, the Claude processes, whether Clawd
/// holds still (locked, away) or hides (a fullscreen window in front), whether the Claude app or
/// the ChatGPT app is in front, and Codex's terminal processes.
type OverlayFeed = (
    Option<u32>,
    Vec<(u32, bool, String)>,
    bool,
    bool,
    (bool, bool),
    Vec<(u32, bool)>,
);

/// What kind of app a window belongs to decides how it is enriched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppKind {
    Browser,
    WebApp,
    Terminal,
    Other,
}

pub fn app_kind(app: &str, cls: &str) -> AppKind {
    let a = app.to_lowercase();
    let c = cls.to_lowercase();
    if c.starts_with("crx_") || (a.starts_with("brave-") && a.ends_with("-default") && a.len() > 40)
    {
        return AppKind::WebApp;
    }
    const BROWSERS: [&str; 22] = [
        "brave",
        "chrom",
        "vivaldi",
        "microsoft-edge",
        "opera",
        "firefox",
        "librewolf",
        "helium",
        "thorium",
        "floorp",
        "waterfox",
        "zen-browser",
        "qutebrowser",
        "falkon",
        "epiphany",
        "torbrowser",
        "tor-browser",
        "mullvad-browser",
        "midori",
        "palemoon",
        "seamonkey",
        "ladybird",
    ];
    // Short names that would match too much as substrings ("zen" in "zenity") must be whole words.
    const WORDS: [&str; 2] = ["zen", "app.zen_browser.zen"];
    let word = |s: &str| {
        WORDS
            .iter()
            .any(|w| s == *w || s.split(['-', '_', '.']).next() == Some(*w))
    };
    if BROWSERS.iter().any(|b| a.contains(b) || c.contains(b)) || word(&a) || word(&c) {
        return AppKind::Browser;
    }
    const TERMS: [&str; 20] = [
        "kitty",
        "ghostty",
        "alacritty",
        "foot",
        "konsole",
        "wezterm",
        "xterm",
        "terminator",
        "tilix",
        "gnome-terminal",
        "yakuake",
        "qterminal",
        "xfce4-terminal",
        "ptyxis",
        "org.gnome.console",
        "lxterminal",
        "mate-terminal",
        "terminology",
        "cool-retro-term",
        "contour",
    ];
    if TERMS.iter().any(|t| a.contains(t) || c.contains(t)) {
        return AppKind::Terminal;
    }
    AppKind::Other
}

/// "Instagram - Brave Origin" -> "Instagram" (also " - Work" profile suffixes).
pub fn strip_browser_suffix(caption: &str) -> String {
    const NAMES: [&str; 16] = [
        " - Brave Origin",
        " - Brave",
        " - Google Chrome",
        " - Chromium",
        " - Helium",
        " - Vivaldi",
        " - Microsoft Edge",
        " - Opera",
        " - Thorium",
        " — Mozilla Firefox",
        " - Mozilla Firefox",
        " — Zen Browser",
        " — Zen",
        " — LibreWolf",
        " — Floorp",
        " — Waterfox",
    ];
    // The last browser name is the suffix: one earlier is part of the page's own title
    // ("La Traviata - Opera - Google Chrome").
    let mut best: Option<usize> = None;
    for n in NAMES {
        if let Some(i) = caption.rfind(n) {
            best = Some(best.map_or(i, |b| b.max(i)));
        }
    }
    match best {
        Some(i) => caption[..i].trim().to_string(),
        None => caption.trim().to_string(),
    }
}

/// One connected browser instance (through our extension).
struct ExtConn {
    pid: u32,
    /// The browser (app key, name), once one of its windows or its executable told.
    app: Option<(String, String)>,
    /// Its executable was looked up already (once per connection).
    exe_tried: bool,
    last: i64,
    /// When the last window snapshot arrived.
    snap_at: i64,
    windows: Vec<ExtWindow>,
}

struct PbiState {
    pid: u32,
    at: i64,
    tabs: Vec<PbiTab>,
}

/// What we know about the tab a browser window shows.
#[derive(Clone, Debug, Default)]
struct TabPick {
    host: String,
    title: String,
    private: bool,
    audible: bool,
    conn: Option<u64>,
    tab_id: Option<i64>,
    /// Other tabs shown in the same window (Chromium split view).
    split: Vec<(String, String)>,
}

/// How often logind is asked whether the screen is locked.
const HINT_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// Meta key holding an active pause: "indefinite" or the end in ms.
const PAUSE_KEY: &str = "paused_until";

/// Reads a persisted pause (dropping one that has already ended).
fn stored_pause(store: &Store, now: i64) -> Option<Option<i64>> {
    match store.meta(PAUSE_KEY)?.as_str() {
        "indefinite" => Some(None),
        v => v.parse::<i64>().ok().filter(|t| *t > now).map(Some),
    }
}

/// The KWin script re-sends every 60 s: a snapshot older than this is stale, and focus and
/// visibility are not recorded from it.
/// Clawd holds still once there was no input for this long (looked at with each tick).
const OVERLAY_AWAY_MS: i64 = 300_000;
const KWIN_STALE_MS: i64 = 150_000;
const KWIN_RETRY_MIN_MS: i64 = 30_000;
const KWIN_RETRY_MAX_MS: i64 = 600_000;

/// Upper bounds for one Plasma Browser Integration query and one running-apps scan.
const PBI_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1_500);
const RUNNING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// How long the loop waits for a look that asks another program (kitty, tmux, Plasma Browser
/// Integration, systemd and the tray watcher): a quick answer is used at once, as when it was
/// awaited inline; a program that is slow to answer finishes beside the loop and its answer
/// comes back as an event, so control requests, ticks and the overlay are not held up.
const BESIDE_WAIT: std::time::Duration = std::time::Duration::from_millis(150);
/// Running apps are rescanned this often (not every tick).
const RUNNING_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The status JSON is rebuilt at most this often.
const STATUS_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// A terminal window whose title keeps changing is inspected at most this often.
const TERM_MIN_GAP_MS: i64 = 2_000;

/// How long the extension may lag behind a KWin focus or caption change.
const FOCUS_GRACE_MS: i64 = 2_000;

/// The tab a browser window shows, from the windows the extension reports. focused: KWin
/// focuses this window; settled: the extension has reported since the focus or caption last
/// changed (or the grace period is over), so its focused window can be trusted.
fn pick_ext(
    wins: &[(u64, &ExtWindow)],
    focused: bool,
    settled: bool,
    kwin_same: usize,
    caption: &str,
    norm: &dyn Fn(&str) -> String,
) -> Option<TabPick> {
    let fits = |t: &ExtTab| {
        let n = norm(&t.title);
        caption.is_empty() || n == caption || util::titles_match(&n, caption)
    };
    let make = |cid: u64, x: &ExtWindow, t: &ExtTab| TabPick {
        host: t.host.clone(),
        title: norm(&t.title),
        private: x.incognito,
        audible: t.audible && !t.muted,
        conn: Some(cid),
        tab_id: Some(t.id),
        split: match t.split {
            Some(sid) => x
                .tabs
                .iter()
                .filter(|o| o.id != t.id && o.split == Some(sid))
                .map(|o| (o.host.clone(), norm(&o.title)))
                .collect(),
            None => vec![],
        },
    };
    let private = || TabPick {
        private: true,
        ..Default::default()
    };
    let devtools = || {
        caption.starts_with("DevTools").then(|| TabPick {
            host: "devtools".into(),
            title: caption.into(),
            ..Default::default()
        })
    };
    if focused {
        if let Some((cid, x)) = wins.iter().find(|(_, x)| x.focused) {
            if x.incognito {
                return Some(private());
            }
            if let Some(t) = x.active_tab()
                && fits(t)
            {
                return Some(make(*cid, x, t));
            }
        }
        if settled {
            // KWin focuses a window of this browser that the extension does not report as
            // focused with this title: one it cannot see, i.e. incognito. Matching the caption
            // against normal tabs would record a private window as a normal tab.
            return Some(devtools().unwrap_or_else(private));
        }
    }
    // Every KWin window showing this caption must be accounted for by a normal tab; otherwise
    // one of them is a window the extension cannot see (private), and the title proves nothing.
    let candidates: Vec<(u64, &ExtWindow, &ExtTab)> = wins
        .iter()
        .filter(|(_, x)| !x.incognito)
        .filter_map(|(cid, x)| x.active_tab().filter(|t| fits(t)).map(|t| (*cid, *x, t)))
        .collect();
    if candidates.len() >= kwin_same
        && let Some((cid, x, t)) = candidates.first()
    {
        return Some(make(*cid, x, t));
    }
    if let Some(d) = devtools() {
        return Some(d);
    }
    // Focused, and no window the extension can see shows this: incognito.
    focused.then(private)
}

/// An extension connection is alive while it keeps sending (heartbeat every 20 s).
const EXT_ALIVE_MS: i64 = 60_000;

pub struct Tracker {
    store: Store,
    ledger: Ledger,
    cfg: Config,
    title_res: Vec<regex_lite::Regex>,
    shared: SharedRef,
    /// Session bus (None in tests).
    conn: Option<zbus::Connection>,
    desktop: Arc<DesktopIndex>,
    desktop_loaded: Instant,
    started_ms: i64,
    /// Why config.toml failed to load (defaults or the last good settings are in effect).
    config_error: Option<String>,
    /// Some(None) = paused until resumed; Some(Some(t)) = paused until t.
    paused: Option<Option<i64>>,
    kwin: Option<kwin::Snapshot>,
    /// Indices of the snapshot's visible windows (see visible_wins).
    kwin_vis: Vec<usize>,
    kwin_last: i64,
    /// A window snapshot has arrived since the start (until then kwin_last is only a grace period:
    /// an extension that is off, or a script that never runs, must not look healthy).
    kwin_seen: bool,
    /// Next KWin script reload attempt while snapshots are missing, and the delay after it.
    kwin_retry_at: i64,
    kwin_backoff_ms: i64,
    /// The desktop the windows come from (the KWin script is reloaded only on Plasma).
    wm: crate::sources::wm::Wm,
    /// Where the tracker's own events go (a lock screen's end is told through it).
    events: Option<tokio::sync::mpsc::UnboundedSender<Event>>,
    /// A running lock screen that tells nobody else (hyprlock, swaylock…): its pid.
    locker: Option<u32>,
    /// KWin's focused window and its caption, and when either last changed.
    focus_key: Option<(String, String)>,
    focus_changed_at: i64,
    /// Reconcile again when the focus grace period ends.
    regrace: bool,
    /// The published status is out of date; when it was last published.
    status_dirty: bool,
    status_at: Option<Instant>,
    focus: Option<Subject>,
    /// When the focused subject, and the focused app, last changed (for the live timer).
    focus_since: i64,
    /// The focused KWin window and browser tab: "On this window" restarts only when it changes,
    /// not when a title does.
    shown_key: Option<(String, Option<i64>)>,
    app_since: i64,
    /// The daemon's own memory and CPU, measured every tick.
    usage: SelfUsage,
    /// When the current no-input gap started.
    idle_since: Option<i64>,
    /// Next time old history may be pruned (general.keep_days).
    prune_at: i64,
    visible: Vec<Subject>,
    media_visible: Vec<Subject>,
    bg_audio: Vec<Subject>,
    /// No keyboard/mouse input (inhibitors ignored).
    input_idle: bool,
    /// Idle as the compositor sees it (inhibitors respected).
    session_idle: bool,
    idle_version: u32,
    idle_error: Option<String>,
    screensaver_locked: bool,
    logind_locked: bool,
    suspended: bool,
    players: Vec<Player>,
    mic: bool,
    mics: media::Mic,
    sys_conn: Option<zbus::Connection>,
    locked_hint: session::LockedHint,
    hint_at: Option<Instant>,
    /// Per KWin window: (normalized caption when inspected, when, what runs inside).
    term_cache: HashMap<String, (String, i64, TermInfo)>,
    /// Terminal windows being looked into beside the loop: not asked again until they answer.
    term_busy: HashSet<String>,
    projects: Projects,
    agent_scanner: agents::Scanner,
    procs: terminal::procfs::ProcCache,
    agents: Vec<agents::AgentState>,
    /// What the Claude overlay was last told: (pid in front of you, Claude processes).
    overlay_fed: Option<OverlayFeed>,
    /// A terminal's new title came too soon after the last look inside it: look again then
    /// (ms), so the tab in front is never stale for long.
    term_retry_at: Option<i64>,
    running: Vec<Subject>,
    /// When running apps were last scanned (they change slowly; see RUNNING_EVERY).
    running_at: Option<Instant>,
    ext: HashMap<u64, ExtConn>,
    /// Installed web app -> the browser that runs it (as stored).
    web_apps: HashMap<String, String>,
    /// Web apps whose browser could not be found this run (not looked up again).
    web_apps_tried: HashSet<String>,
    pbi: Option<PbiState>,
    pbi_caption: String,
    /// A Plasma Browser Integration query is running beside the loop.
    pbi_busy: bool,
    snss: snss::Cache,
    snss_selected: std::collections::HashSet<i64>,
    last_flush: Instant,
    last_wall: i64,
    last_mono: Instant,
}

impl Tracker {
    pub fn new(store: Store, cfg: Config, shared: SharedRef, conn: zbus::Connection) -> Self {
        Self::build(store, cfg, shared, Some(conn))
    }

    /// The desktop the windows come from.
    pub fn set_wm(&mut self, wm: crate::sources::wm::Wm) {
        self.wm = wm;
    }

    /// Where the tracker's own events go.
    pub fn set_events(&mut self, tx: tokio::sync::mpsc::UnboundedSender<Event>) {
        self.events = Some(tx);
    }

    fn build(store: Store, cfg: Config, shared: SharedRef, conn: Option<zbus::Connection>) -> Self {
        let now = now_ms();
        let paused = stored_pause(&store, now);
        let web_apps = crate::store::web_apps(&store.conn).unwrap_or_default();
        if paused.is_some() {
            tracing::info!("still paused (until {:?})", paused.flatten());
        }
        Tracker {
            store,
            ledger: Ledger::default(),
            title_res: cfg.title_regexes(),
            cfg,
            shared,
            conn,
            desktop: Arc::new(DesktopIndex::load()),
            desktop_loaded: Instant::now(),
            started_ms: now,
            config_error: None,
            paused,
            kwin: None,
            kwin_vis: vec![],
            // Grace period: the first snapshot arrives right after the script loads.
            kwin_last: now,
            kwin_seen: false,
            kwin_retry_at: 0,
            kwin_backoff_ms: KWIN_RETRY_MIN_MS,
            wm: crate::sources::wm::Wm::Kwin,
            events: None,
            locker: None,
            focus_key: None,
            focus_changed_at: 0,
            regrace: false,
            status_dirty: false,
            status_at: None,
            focus: None,
            focus_since: now,
            shown_key: None,
            app_since: now,
            usage: SelfUsage::default(),
            idle_since: None,
            prune_at: now + 60_000,
            visible: vec![],
            media_visible: vec![],
            bg_audio: vec![],
            input_idle: false,
            session_idle: false,
            idle_version: 0,
            idle_error: None,
            screensaver_locked: false,
            logind_locked: false,
            suspended: false,
            players: vec![],
            mic: false,
            mics: Default::default(),
            sys_conn: None,
            locked_hint: Default::default(),
            hint_at: None,
            term_cache: HashMap::new(),
            term_busy: HashSet::new(),
            projects: Projects::default(),
            agent_scanner: agents::Scanner::default(),
            procs: Default::default(),
            agents: vec![],
            overlay_fed: None,
            term_retry_at: None,
            running: vec![],
            running_at: None,
            ext: HashMap::new(),
            web_apps,
            web_apps_tried: HashSet::new(),
            pbi: None,
            pbi_caption: String::new(),
            pbi_busy: false,
            snss: snss::Cache::default(),
            snss_selected: Default::default(),
            last_flush: Instant::now(),
            last_wall: now,
            last_mono: Instant::now(),
        }
    }

    pub fn start(&mut self) {
        self.reconcile(now_ms());
    }

    pub async fn handle(&mut self, ev: Event) {
        self.handle_event(ev).await;
        // The overlay hears at once which tab is in front (and whether you are there).
        self.feed_overlay();
    }

    async fn handle_event(&mut self, ev: Event) {
        let now = now_ms();
        match ev {
            Event::Control(req, reply) => {
                let resp = self.control(req, now);
                let _ = reply.send(resp);
            }
            Event::ConfigChanged(cfg) => {
                self.config_error = None;
                // A save is seen more than once (the dashboard's own notice, then the file
                // watcher): only a real change is a reload.
                if self.set_config(*cfg) {
                    tracing::info!("config reloaded");
                }
            }
            Event::ConfigError(e) => self.config_error = Some(e),
            Event::Kwin(snap) => {
                if self.same_as_last(&snap, now) {
                    self.kwin = Some(*snap);
                    self.kwin_last = now;
                    return;
                }
                let key = snap.focused().map(|w| (w.id.clone(), self.norm(&w.cap)));
                if key != self.focus_key {
                    self.focus_key = key;
                    self.focus_changed_at = now;
                    self.regrace = true;
                }
                self.kwin = Some(*snap);
                self.update_visible();
                self.kwin_last = now;
                self.kwin_seen = true;
                self.kwin_retry_at = 0;
                self.kwin_backoff_ms = KWIN_RETRY_MIN_MS;
                self.refresh_terminals(now, false, None).await;
                self.refresh_pbi(now, false).await;
                self.resolve_browsers(now);
            }
            Event::Idle {
                input,
                idle: is_idle,
                at,
            } => {
                if input {
                    self.input_idle = is_idle;
                    // The notification fires GAP_MS after the last input: start the gap there.
                    let start = if is_idle {
                        at - idle::GAP_MS as i64
                    } else {
                        at
                    };
                    self.ledger.set_flag(Kind::InputIdle, is_idle, start);
                    self.idle_since = is_idle.then_some(start);
                } else {
                    self.session_idle = is_idle;
                }
            }
            Event::IdleReady { version } => {
                self.idle_version = version;
                self.idle_error = None;
            }
            Event::IdleUnavailable(e) => {
                // The notifications are gone: whatever they said last is no longer known.
                self.idle_error = Some(e);
                self.idle_version = 0;
                self.input_idle = false;
                self.session_idle = false;
                self.ledger.set_flag(Kind::InputIdle, false, now);
            }
            Event::Locked(l) => {
                // KDE signals a lock on two object paths, and the first query at start repeats
                // what is already known: only a change is news.
                let was = self.locked();
                self.screensaver_locked = l;
                if !l {
                    self.logind_locked = false;
                }
                if self.locked() != was {
                    tracing::info!("screen {}", if l { "locked" } else { "unlocked" });
                }
            }
            Event::LockerStarted => {
                if self.locker.is_none() && self.paused.is_none() && !self.suspended {
                    self.look_for_locker(Some(&ProcTable::read()));
                }
            }
            Event::LockerGone(pid) => {
                let procs = (self.locker == Some(pid) && self.paused.is_none() && !self.suspended)
                    .then(ProcTable::read);
                self.locker_gone(pid, procs.as_ref());
            }
            Event::Sleep { going, done } => {
                tracing::info!("{}", if going { "going to sleep" } else { "woke up" });
                self.suspended = going;
                if !going {
                    // Restart the clock-jump baseline so the sleep gap is not seen as a jump.
                    self.last_wall = now;
                    self.last_mono = Instant::now();
                }
                self.reconcile(now);
                if going {
                    self.flush(now);
                }
                if let Some(d) = done {
                    let _ = d.send(());
                }
                return;
            }
            Event::Media(players) => self.players = players,
            Event::BrowserExt { conn, msg } => {
                let c = self.ext.entry(conn).or_insert(ExtConn {
                    pid: 0,
                    app: None,
                    exe_tried: false,
                    last: now,
                    snap_at: 0,
                    windows: vec![],
                });
                c.last = now;
                match msg {
                    // The ingest socket reports the browser first; the host's own hello repeats it.
                    ExtMsg::Hello { browser_pid } if browser_pid != 0 && browser_pid != c.pid => {
                        tracing::info!("browser extension connected (browser pid {browser_pid})");
                        c.pid = browser_pid;
                        c.app = None;
                        c.exe_tried = false;
                        self.resolve_browsers(now);
                    }
                    ExtMsg::Hello { .. } => {}
                    ExtMsg::Snapshot { windows } => {
                        c.windows = windows;
                        c.snap_at = now;
                    }
                }
            }
            Event::Terminals { at, results } => {
                self.apply_terminals(at, results);
                // A caption that changed while its window was being looked into: look again.
                self.refresh_terminals(now, false, None).await;
            }
            Event::Pbi { at, pid, res } => self.apply_pbi(at, pid, res),
            Event::Running(apps) => self.apply_running(apps),
            Event::BrowserGone(conn) => {
                if let Some(c) = self.ext.remove(&conn) {
                    tracing::info!("browser extension disconnected");
                    if let Some((app, name)) = &c.app {
                        self.note_browser(app, name, now);
                    }
                }
            }
        }
        self.reconcile(now);
    }

    fn locked(&self) -> bool {
        self.screensaver_locked || self.logind_locked || self.locker.is_some()
    }

    /// On desktops whose lock screens tell nobody (all but Plasma and GNOME), a running one is
    /// the lock, from this tick until it ends (told at once by its pidfd).
    fn look_for_locker(&mut self, procs: Option<&ProcTable>) {
        use crate::sources::{locker, wm::Wm};
        if self.locker.is_some() || matches!(self.wm, Wm::Kwin | Wm::Gnome) {
            return;
        }
        let (Some(procs), Some(tx)) = (procs, &self.events) else {
            return;
        };
        let Some((pid, name)) = locker::find(procs) else {
            return;
        };
        match locker::watch(pid, tx.clone()) {
            Ok(()) => {
                let was = self.locked();
                self.locker = Some(pid);
                if !was {
                    tracing::info!("screen locked ({name})");
                }
            }
            Err(e) => tracing::debug!("lock screen {pid} not watched: {e:#}"),
        }
    }

    /// The lock screen ended. Another one still running (two lock screens, or a new one already
    /// started) keeps the screen locked: looked for at once, not on the next tick.
    fn locker_gone(&mut self, pid: u32, procs: Option<&ProcTable>) {
        if self.locker != Some(pid) {
            return;
        }
        self.locker = None;
        self.look_for_locker(procs);
        if !self.locked() {
            tracing::info!("screen unlocked");
        }
    }

    /// When the tracker wants to be woken without an event (see on_deadline).
    pub fn deadline(&self) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        // Re-decide a focused browser window once the extension's grace period is over.
        let grace = self.regrace.then(|| {
            let left = (self.focus_changed_at + FOCUS_GRACE_MS - now_ms()).clamp(0, FOCUS_GRACE_MS);
            now + std::time::Duration::from_millis(left as u64 + 50)
        });
        // Publish a status change that was held back by the once-a-second limit.
        let status = self.status_dirty.then(|| match self.status_at {
            Some(t) => tokio::time::Instant::from_std(t + STATUS_EVERY),
            None => now,
        });
        let term = self.term_retry_at.map(|at| {
            now + std::time::Duration::from_millis((at - now_ms()).clamp(0, TERM_MIN_GAP_MS) as u64)
        });
        [grace, status, term].into_iter().flatten().min()
    }

    pub async fn on_deadline(&mut self) {
        let now = now_ms();
        if self
            .term_retry_at
            .is_some_and(|at| at <= now || at > now + TERM_MIN_GAP_MS)
        {
            self.term_retry_at = None;
            self.refresh_terminals(now, false, None).await;
            // A quick answer is in term_cache now: the focused tab's program and project are
            // recorded from here on, not from the next tick. (A late one comes as an event.)
            self.reconcile(now);
            self.feed_overlay();
        }
        let grace_over =
            now >= self.focus_changed_at + FOCUS_GRACE_MS || now < self.focus_changed_at;
        if self.regrace && grace_over {
            self.regrace = false;
            self.reconcile(now);
        }
        if self.status_dirty && self.status_due() {
            self.publish_status(now);
        }
    }

    /// Why config.toml could not be loaded, shown in the status until it loads again.
    pub fn set_config_error(&mut self, e: Option<String>) {
        self.config_error = e;
    }

    /// How often tick() runs: as configured while you are at the computer; once a minute while
    /// the screen is locked or you are away (nothing on screen changes then; a call keeps the
    /// configured pace, so its end is noticed in time).
    pub fn sample_interval_secs(&self) -> u64 {
        let base = self.cfg.general.sample_interval_secs;
        if (self.locked() || self.input_idle || self.suspended) && !self.mic {
            base.max(60)
        } else {
            base
        }
    }

    /// Applies new settings; false when nothing changed.
    fn set_config(&mut self, cfg: Config) -> bool {
        if cfg == self.cfg {
            return false;
        }
        self.title_res = cfg.title_regexes();
        let vis_changed = cfg.visibility != self.cfg.visibility;
        self.cfg = cfg;
        if vis_changed {
            self.update_visible();
        }
        if let Ok(mut s) = self.shared.lock() {
            s.config = self.cfg.clone();
        }
        true
    }

    /// Periodic work: pause expiry, clock jumps, sampling, flushing (the ledger splits spans at
    /// local midnight itself).
    pub async fn tick(&mut self) {
        let now = now_ms();
        let mono_elapsed = self.last_mono.elapsed().as_millis() as i64;
        let expected = self.last_wall + mono_elapsed;
        if (now - expected).abs() > 5_000 && !self.suspended {
            // Wall clock jumped (a suspend we missed, NTP, manual change): don't let open spans
            // stretch across the jump.
            tracing::info!("clock jump of {} s detected", (now - expected) / 1000);
            self.ledger.close_all(expected.min(now));
        }
        self.last_wall = now;
        self.last_mono = Instant::now();

        if let Some(Some(until)) = self.paused
            && now >= until
        {
            tracing::info!("pause expired");
            self.set_paused(None);
        }
        self.mic = self.mics.active();
        if self.sys_conn.is_none() {
            self.sys_conn = util::system_bus().await.ok();
        }
        // (A backup for the signals, which come at once.)
        if self.hint_at.is_none_or(|t| t.elapsed() >= HINT_EVERY)
            && let Some(sys) = &self.sys_conn
            && let Some(hint) = self.locked_hint.get(sys).await
        {
            self.hint_at = Some(Instant::now());
            self.logind_locked = hint;
        }
        if now >= self.prune_at {
            self.prune_at = now + 3_600_000;
            self.note_live_browsers(now);
            let days = self.cfg.general.keep_days;
            if days > 0 {
                // Saturating: a corrupt value must not wrap the cutoff into the future.
                let cutoff = now.saturating_sub((days as i64).saturating_mul(86_400_000));
                match self.store.prune(cutoff, &self.ledger.subjects_in_use()) {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("deleted {n} intervals older than {days} days"),
                    Err(e) => tracing::warn!("could not delete old history: {e:#}"),
                }
            }
        }
        self.usage.measure();
        util::keep_small();
        if self.desktop_loaded.elapsed().as_secs() > 600 {
            self.desktop = Arc::new(DesktopIndex::load());
            self.desktop_loaded = Instant::now();
            self.web_apps_tried.clear();
            // The old index (every desktop entry) was just freed: give the pages back.
            util::trim_heap();
        }
        util::make_room(util::JOB_ROOM);
        // One read of /proc per tick, shared by terminal inspection and the agent scan.
        let procs = (self.paused.is_none() && !self.suspended).then(|| {
            let agents = self.agent_scanner.tool_pids();
            Arc::new(self.procs.read(&agents))
        });
        self.look_for_locker(procs.as_deref());
        // Locked or away, what the windows show doesn't change anything: they aren't looked into.
        if !(self.locked() || self.input_idle) {
            self.refresh_terminals(now, true, procs.clone()).await;
            self.refresh_pbi(now, true).await;
        }
        self.forget_silent_tabs(now);
        self.resolve_browsers(now);
        self.agent_scanner.interval_secs = self.cfg.general.sample_interval_secs;
        self.agents = match &procs {
            Some(p) => self
                .agent_scanner
                .scan(&self.cfg.agents, &mut self.projects, p),
            None => vec![],
        };
        let scan_due = self.running_at.is_none_or(|t| t.elapsed() >= RUNNING_EVERY);
        let tracking = self.cfg.general.track_running && self.paused.is_none() && !self.suspended;
        if !tracking {
            self.running.clear();
            self.running_at = None;
        } else if let Some(conn) = self.conn.clone()
            && scan_due
            && self.kwin.is_some()
        {
            self.running_at = Some(Instant::now());
            let kwin = (now - self.kwin_last <= KWIN_STALE_MS)
                .then(|| self.kwin.clone())
                .flatten();
            let desktop = self.desktop.clone();
            let scan = async move {
                let scan = crate::sources::running::scan(&conn, &desktop, kwin.as_ref());
                tokio::time::timeout(RUNNING_TIMEOUT, scan).await.ok()
            };
            if let Some(apps) = self.beside(scan, |r| Event::Running(r.flatten())).await {
                self.apply_running(apps.flatten());
            }
        }
        // The KWin script re-sends every 60 s; silence means KWin restarted or dropped it.
        // Reload it, retrying with a growing delay until a snapshot arrives again.
        if now - self.kwin_last > KWIN_STALE_MS
            && now >= self.kwin_retry_at
            && self.wm == crate::sources::wm::Wm::Kwin
            && let Some(conn) = self.conn.clone()
        {
            self.kwin_retry_at = now + self.kwin_backoff_ms;
            self.kwin_backoff_ms = (self.kwin_backoff_ms * 2).min(KWIN_RETRY_MAX_MS);
            tokio::spawn(async move {
                if let Err(e) = kwin::load_script(&conn).await {
                    tracing::warn!("KWin script reload failed: {e:#}");
                }
                kwin::probe_version(&conn).await;
            });
        }
        self.reconcile(now);
        // (Away for long enough by now, though nothing said so.)
        self.feed_overlay();
        if self.last_flush.elapsed().as_secs() >= self.cfg.general.flush_interval_secs {
            util::make_room(util::JOB_ROOM);
            self.flush(now);
        }
    }

    pub fn shutdown(&mut self) {
        let now = now_ms();
        self.ledger.close_all(now);
        self.flush(now);
        self.note_live_browsers(now);
    }

    /// A connection that went silent (its browser, or the machine, asleep) keeps the browser it
    /// belongs to until its socket closes; only its stale tab list goes.
    fn forget_silent_tabs(&mut self, now: i64) {
        for c in self.ext.values_mut() {
            if now - c.last >= EXT_ALIVE_MS * 5 && !c.windows.is_empty() {
                c.windows = Vec::new();
            }
        }
    }

    fn note_browser(&self, app: &str, name: &str, now: i64) {
        if let Err(e) = self.store.note_browser(app, name, now) {
            tracing::warn!("could not record the browser link: {e:#}");
        }
    }

    /// Records that the browsers whose extension is connected are still linked.
    fn note_live_browsers(&self, now: i64) {
        for c in self.ext.values().filter(|c| now - c.last < EXT_ALIVE_MS) {
            if let Some((app, name)) = &c.app {
                self.note_browser(app, name, now);
            }
        }
    }

    /// Ties each extension connection, and each installed web app on screen, to its browser
    /// (from the browser's windows, else its executable) and remembers both.
    fn resolve_browsers(&mut self, now: i64) {
        let mut found = vec![];
        for (id, c) in &self.ext {
            if c.app.is_some() || c.pid == 0 {
                continue;
            }
            match self.browser_window_app(c.pid) {
                Some(app) => found.push((*id, Some(app), false)),
                None if !c.exe_tried => found.push((*id, self.browser_exe_app(c.pid), true)),
                None => {}
            }
        }
        for (id, app, from_exe) in found {
            if let Some((key, name)) = &app {
                tracing::info!("browser extension linked to {name}");
                self.note_browser(key, name, now);
            }
            if let Some(c) = self.ext.get_mut(&id) {
                c.exe_tried |= from_exe;
                c.app = app;
            }
        }
        let mut apps = vec![];
        for w in self.kwin.iter().flat_map(|k| k.windows.iter()) {
            let (app, _) = self.desktop.identify(&w.df, &w.cls, w.pid);
            if self.kind_of(&app, &w.cls) != AppKind::WebApp
                || self.web_apps.contains_key(&app)
                || self.web_apps_tried.contains(&app)
                || apps.iter().any(|(a, _)| *a == app)
            {
                continue;
            }
            let browser = self.browser_of_pid(w.pid as u32).map(|b| b.0);
            apps.push((app, browser));
        }
        for (app, browser) in apps {
            match browser {
                Some(b) => {
                    if let Err(e) = self.store.note_web_app(&app, &b) {
                        tracing::warn!("could not record the web app's browser: {e:#}");
                    }
                    self.web_apps.insert(app, b);
                }
                None => {
                    self.web_apps_tried.insert(app);
                }
            }
        }
    }

    /// The browser app of one of a browser process's own windows (not its web app windows).
    fn browser_window_app(&self, pid: u32) -> Option<(String, String)> {
        let k = self.kwin.as_ref()?;
        k.windows
            .iter()
            .filter(|w| {
                w.pid as u32 == pid && pid != 0 && !w.cls.to_lowercase().starts_with("crx_")
            })
            .map(|w| self.desktop.identify(&w.df, &w.cls, w.pid))
            .find(|(app, _)| self.kind_of(app, "") == AppKind::Browser)
    }

    /// The browser app a process's executable belongs to (no window needed).
    fn browser_exe_app(&self, pid: u32) -> Option<(String, String)> {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        // A browser updated while it runs still points at its old, deleted binary.
        let exe = std::path::PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"));
        let e = self.desktop.by_exe(&exe)?;
        (e.browser || app_kind(&e.id, &e.wm_class) == AppKind::Browser)
            .then(|| (e.id.clone(), e.name.clone()))
    }

    /// The browser a process is: from its extension connection, a window, or its executable.
    fn browser_of_pid(&self, pid: u32) -> Option<(String, String)> {
        if pid == 0 {
            return None;
        }
        self.ext
            .values()
            .find(|c| c.pid == pid && c.app.is_some())
            .and_then(|c| c.app.clone())
            .or_else(|| self.browser_window_app(pid))
            .or_else(|| self.browser_exe_app(pid))
    }

    fn flush(&mut self, now: i64) {
        if let Err(e) = self.store.flush(&mut self.ledger, now) {
            tracing::error!("database write failed: {e:#}");
        }
        self.last_flush = Instant::now();
    }

    /// Changes the pause state and persists it, so "pause until resumed" survives restarts.
    fn set_paused(&mut self, p: Option<Option<i64>>) {
        if self.paused.is_some() && p.is_none() {
            // The pause goes to the database at once: the agents' records are read by it, and what
            // was written during the pause is left out.
            let now = now_ms();
            self.ledger.set_flag(Kind::Paused, false, now);
            self.flush(now);
        }
        self.paused = p;
        let v = p.map(|u| u.map_or("indefinite".to_string(), |t| t.to_string()));
        if let Err(e) = self.store.set_meta(PAUSE_KEY, v.as_deref()) {
            tracing::warn!("could not save the pause state: {e:#}");
        }
    }

    fn control(&mut self, req: Request, now: i64) -> serde_json::Value {
        match req {
            Request::Status => self.publish_status(now),
            Request::Pause { until_ms } => {
                self.set_paused(Some(until_ms));
                tracing::info!("paused until {:?}", until_ms);
                json!({"ok": true, "paused_until": until_ms})
            }
            Request::Resume => {
                self.set_paused(None);
                tracing::info!("resumed");
                json!({"ok": true})
            }
            Request::Overlay { action, size } => {
                let (handle, mut status, sessions) = self
                    .shared
                    .lock()
                    .map(|s| {
                        (
                            s.overlay.clone(),
                            s.overlay_status.clone(),
                            s.claude_sessions.clone(),
                        )
                    })
                    .unwrap_or_default();
                let Some(h) = handle else {
                    return json!({"error": "the overlay doesn't run in this daemon"});
                };
                use crate::overlay::Cmd;
                match action.as_str() {
                    "show" => {
                        h.send(Cmd::Show);
                        status.hidden = false;
                    }
                    "hide" => {
                        h.send(Cmd::Hide);
                        status.hidden = true;
                    }
                    "reset" => h.send(Cmd::ResetPlace),
                    "size" => match size {
                        Some(px)
                            if (crate::overlay::SIZE_MIN..=crate::overlay::SIZE_MAX)
                                .contains(&px) =>
                        {
                            h.send(Cmd::Size(px))
                        }
                        _ => return json!({"error": "a size between 24 and 256 pixels"}),
                    },
                    "status" => {}
                    other => return json!({"error": format!("unknown overlay action {other:?}")}),
                }
                json!({"ok": true, "overlay": status, "sessions": sessions})
            }
            Request::Reload => match crate::config::Config::load() {
                Ok(c) => {
                    self.config_error = None;
                    if self.set_config(c) {
                        tracing::info!("config reloaded");
                    }
                    json!({"ok": true})
                }
                Err(e) => {
                    self.config_error = Some(format!("{e:#}"));
                    json!({"error": format!("{e:#}")})
                }
            },
        }
    }

    /// Runs work that waits on another program beside the loop: its result if it comes within
    /// BESIDE_WAIT (None inside: the work panicked); otherwise None, and late(result) arrives as
    /// an event when it is done. Without an event channel (tests) it is simply awaited.
    async fn beside<T: Send + 'static>(
        &self,
        work: impl std::future::Future<Output = T> + Send + 'static,
        late: impl FnOnce(Option<T>) -> Event + Send + 'static,
    ) -> Option<Option<T>> {
        let mut job = tokio::spawn(work);
        let Some(tx) = self.events.clone() else {
            return Some(job.await.ok());
        };
        match tokio::time::timeout(BESIDE_WAIT, &mut job).await {
            Ok(r) => Some(r.ok()),
            Err(_) => {
                tokio::spawn(async move {
                    let _ = tx.send(late(job.await.ok()));
                });
                None
            }
        }
    }

    /// Looks inside focused/visible terminal windows. Cached per window; refreshed when the
    /// normalized caption changes (agents animate spinner glyphs in their titles several times
    /// a second), at most once per TERM_MIN_GAP_MS, and on the periodic tick for windows on
    /// screen. procs: this tick's /proc snapshot, if one was taken. The windows are looked into
    /// all at once beside the loop (a kitty or tmux that doesn't answer costs its timeout once,
    /// and the loop waits for it at most BESIDE_WAIT); a late answer comes as Event::Terminals.
    async fn refresh_terminals(&mut self, now: i64, periodic: bool, procs: Option<Arc<ProcTable>>) {
        // Nothing is recorded while paused or asleep: skip the /proc reads and PBI queries.
        // The next tick after resume refreshes as usual.
        if self.paused.is_some() || self.suspended {
            return;
        }
        if now - self.kwin_last > KWIN_STALE_MS {
            return;
        }
        let Some(snap) = &self.kwin else { return };
        let focused_id = snap.focused().map(|w| w.id.clone());
        let mut targets: Vec<(String, String, i64, bool, String, String)> = vec![];
        let interval = self.cfg.general.sample_interval_secs as i64 * 1000;
        let mut retry: Option<i64> = None;
        for w in snap.focused().into_iter().chain(self.visible_wins()) {
            let (app, _) = self.desktop.identify(&w.df, &w.cls, w.pid);
            if self.kind_of(&app, &w.cls) != AppKind::Terminal {
                continue;
            }
            let key = self.norm(&w.cap);
            let stale = match self.term_cache.get(&w.id) {
                None => true,
                Some((cap, at, _)) => {
                    let age = now - at;
                    if *cap != key && (0..TERM_MIN_GAP_MS).contains(&age) {
                        let due = at + TERM_MIN_GAP_MS;
                        retry = Some(retry.map_or(due, |t: i64| t.min(due)));
                    }
                    // (A negative age: the clock was set back since.)
                    age < 0
                        || (*cap != key && age >= TERM_MIN_GAP_MS)
                        || (periodic && age >= interval - 500)
                }
            };
            if stale {
                let focused = focused_id.as_deref() == Some(w.id.as_str());
                targets.push((
                    w.id.clone(),
                    w.cls.clone(),
                    w.pid,
                    focused,
                    w.cap.clone(),
                    key,
                ));
            }
        }
        if let Some(due) = retry {
            self.term_retry_at = Some(self.term_retry_at.map_or(due, |t| t.min(due)));
        }
        let alive: std::collections::HashSet<String> =
            snap.windows.iter().map(|w| w.id.clone()).collect();
        self.term_cache.retain(|id, _| alive.contains(id));
        // A window still being looked into is not asked again before it answers.
        targets.retain(|t| !self.term_busy.contains(&t.0));
        if targets.is_empty() {
            return;
        }
        let ids: Vec<(String, String)> =
            targets.iter().map(|t| (t.0.clone(), t.5.clone())).collect();
        self.term_busy.extend(ids.iter().map(|(id, _)| id.clone()));
        let tools: Arc<[crate::config::Tool]> = self.cfg.agents.tools.clone().into();
        let projects = self.projects.clone();
        let work = async move {
            let jobs: Vec<_> = targets
                .into_iter()
                .map(|(id, cls, pid, focused, cap, key)| {
                    let (tools, mut projects, procs) =
                        (tools.clone(), projects.clone(), procs.clone());
                    let job = tokio::spawn(async move {
                        let procs = procs.as_deref();
                        terminal::inspect(&cls, pid, focused, &cap, &tools, &mut projects, procs)
                            .await
                            .unwrap_or_default()
                    });
                    (id, key, job)
                })
                .collect();
            let mut out = Vec::with_capacity(jobs.len());
            for (id, key, job) in jobs {
                out.push((id, key, job.await.unwrap_or_default()));
            }
            out
        };
        // Nothing learned (the work panicked): the windows count as looked into, as before when
        // a look found nothing, so they are not stuck as busy.
        let blank = |ids: Vec<(String, String)>| -> Vec<(String, String, TermInfo)> {
            ids.into_iter()
                .map(|(id, key)| (id, key, TermInfo::default()))
                .collect()
        };
        let late_ids = ids.clone();
        let late = move |r: Option<_>| Event::Terminals {
            at: now,
            results: r.unwrap_or_else(|| blank(late_ids)),
        };
        if let Some(r) = self.beside(work, late).await {
            self.apply_terminals(now, r.unwrap_or_else(|| blank(ids)));
        }
    }

    /// Stores what terminal windows showed when they were looked into at `at` (windows closed
    /// since are left out).
    fn apply_terminals(&mut self, at: i64, results: Vec<(String, String, TermInfo)>) {
        for (id, key, info) in results {
            self.term_busy.remove(&id);
            let open = self
                .kwin
                .as_ref()
                .is_some_and(|k| k.windows.iter().any(|w| w.id == id));
            if open {
                self.term_cache.insert(id, (key, at, info));
            }
        }
    }

    /// Running apps from a scan (None: it timed out; the last list stays).
    fn apply_running(&mut self, apps: Option<Vec<(String, String)>>) {
        // Tracking was turned off (or paused) while a late scan ran: its answer is not used.
        if self.running_at.is_none() {
            return;
        }
        if let Some(apps) = apps {
            self.running = apps
                .into_iter()
                .filter_map(|(k, n)| self.apply_privacy(Subject::app(&k, &n)))
                .collect();
        }
    }

    /// app_kind, plus the desktop entry's categories for apps the built-in lists do not name.
    fn kind_of(&self, app: &str, cls: &str) -> AppKind {
        match app_kind(app, cls) {
            AppKind::Other => match self
                .desktop
                .kind_hint(app)
                .or_else(|| self.desktop.kind_hint(cls))
            {
                Some((true, _)) => AppKind::Terminal,
                Some((_, true)) => AppKind::Browser,
                _ => AppKind::Other,
            },
            k => k,
        }
    }

    /// Visible (not focused) windows of the current snapshot, computed once per snapshot.
    fn visible_wins(&self) -> Vec<&Win> {
        let Some(k) = &self.kwin else { return vec![] };
        self.kwin_vis
            .iter()
            .filter_map(|i| k.windows.get(*i))
            .collect()
    }

    /// Whether a window snapshot differs from the last one only in what titles lose when they
    /// are stored (spinners, unread counts): agents turn theirs several times a second.
    fn same_as_last(&self, snap: &kwin::Snapshot, now: i64) -> bool {
        let Some(last) = &self.kwin else {
            return false;
        };
        self.kwin_seen
            && (0..=KWIN_STALE_MS).contains(&(now - self.kwin_last))
            && last.same_but_titles(snap, |a, b| a == b || self.norm(a) == self.norm(b))
    }

    fn update_visible(&mut self) {
        let v = &self.cfg.visibility;
        self.kwin_vis = self
            .kwin
            .as_ref()
            .map(|k| k.visible_indices(v.min_fraction, v.min_pixels))
            .unwrap_or_default();
    }

    fn norm(&self, t: &str) -> String {
        util::normalize_title(t, &self.title_res, self.cfg.titles.max_len)
    }

    fn ext_conns(&self, pid: i64, now: i64) -> Vec<(u64, &ExtConn)> {
        self.ext
            .iter()
            .filter(|(_, c)| now - c.last < EXT_ALIVE_MS && (c.pid == 0 || c.pid as i64 == pid))
            .map(|(id, c)| (*id, c))
            .collect()
    }

    /// The tab a browser window shows. Exact with the extension; PBI + session file otherwise.
    fn browser_pick(&self, w: &Win, focused: bool, caption: &str, now: i64) -> Option<TabPick> {
        let want_app = w.cls.to_lowercase().starts_with("crx_");
        let conns = self.ext_conns(w.pid, now);
        if !conns.is_empty() {
            let wins: Vec<(u64, &ExtWindow)> = conns
                .iter()
                .flat_map(|(id, c)| c.windows.iter().map(move |x| (*id, x)))
                .filter(|(_, x)| (x.kind == "app") == want_app)
                .collect();
            // Right after KWin's focus or caption changed, the extension's report may lag.
            let settled = now - self.focus_changed_at >= FOCUS_GRACE_MS
                || conns
                    .iter()
                    .any(|(_, c)| c.snap_at >= self.focus_changed_at);
            // KWin windows of this browser (same kind) that show this caption, this one included.
            let kwin_same = self.kwin.as_ref().map_or(0, |k| {
                k.windows
                    .iter()
                    .filter(|o| {
                        o.pid == w.pid && o.cls.to_lowercase().starts_with("crx_") == want_app
                    })
                    .filter(|o| {
                        let n = self.norm(&strip_browser_suffix(&o.cap));
                        n == caption || util::titles_match(&n, caption)
                    })
                    .count()
            });
            return pick_ext(&wins, focused, settled, kwin_same.max(1), caption, &|t| {
                self.norm(t)
            });
        }
        let p = self.pbi.as_ref()?;
        if (p.pid != 0 && p.pid as i64 != w.pid) || now - p.at > 30_000 {
            return None;
        }
        let exact: Vec<&PbiTab> = p
            .tabs
            .iter()
            .filter(|t| self.norm(&t.title) == caption)
            .collect();
        let t = match exact.len() {
            0 => p
                .tabs
                .iter()
                .find(|t| util::titles_match(&self.norm(&t.title), caption))?,
            1 => exact[0],
            _ => exact
                .iter()
                .find(|t| self.snss_selected.contains(&t.id))
                .copied()
                .or_else(|| {
                    exact
                        .iter()
                        .all(|t| t.host == exact[0].host)
                        .then(|| exact[0])
                })?,
        };
        Some(TabPick {
            host: t.host.clone(),
            title: caption.to_string(),
            audible: t.audible,
            tab_id: Some(t.id),
            ..Default::default()
        })
    }

    /// Re-queries Plasma Browser Integration when a browser window on screen has no extension.
    /// The query runs beside the loop (see BESIDE_WAIT); a late answer comes as Event::Pbi.
    async fn refresh_pbi(&mut self, now: i64, periodic: bool) {
        // Nothing is recorded while paused or asleep: skip the /proc reads and PBI queries.
        // The next tick after resume refreshes as usual.
        if self.paused.is_some() || self.suspended {
            return;
        }
        if now - self.kwin_last > KWIN_STALE_MS {
            return;
        }
        let Some(snap) = &self.kwin else { return };
        let mut need = None;
        for w in snap.focused().into_iter().chain(self.visible_wins()) {
            let (app, _) = self.desktop.identify(&w.df, &w.cls, w.pid);
            if self.kind_of(&app, &w.cls) == AppKind::Browser
                && self.ext_conns(w.pid, now).is_empty()
            {
                need = Some((w.pid, w.cap.clone()));
                break;
            }
        }
        let Some((pid, cap)) = need else { return };
        // The last query has not answered yet: it is not repeated meanwhile.
        if self.pbi_busy {
            return;
        }
        let age = self.pbi.as_ref().map(|p| now - p.at).unwrap_or(i64::MAX);
        let changed = cap != self.pbi_caption;
        if !(changed || periodic || age > 10_000) || age < 1_000 {
            return;
        }
        self.pbi_caption = cap;
        let Some(conn) = self.conn.clone() else {
            return;
        };
        self.pbi_busy = true;
        // Bounded: a busy plasmashell must not hold up recording.
        let query = async move {
            tokio::time::timeout(PBI_TIMEOUT, browser::pbi::query(&conn))
                .await
                .ok()
                .flatten()
        };
        let late = move |r: Option<Option<_>>| Event::Pbi {
            at: now,
            pid,
            res: r.flatten(),
        };
        if let Some(res) = self.beside(query, late).await {
            self.apply_pbi(now, pid, res.flatten());
        }
    }

    /// Plasma Browser Integration's answer to a query made at `at` for the browser window of
    /// pid (None: no answer).
    fn apply_pbi(&mut self, at: i64, pid: i64, res: Option<(u32, Vec<PbiTab>)>) {
        self.pbi_busy = false;
        match res {
            Some((bpid, tabs)) => {
                let mut seen = std::collections::HashSet::new();
                let dupes = tabs.iter().any(|t| !seen.insert(self.norm(&t.title)));
                if dupes
                    && let Some(path) =
                        snss::open_session_file(if bpid != 0 { bpid } else { pid as u32 })
                {
                    self.snss_selected = self
                        .snss
                        .get(&path)
                        .map(|s| s.selected.clone())
                        .unwrap_or_default();
                }
                self.pbi = Some(PbiState {
                    pid: bpid,
                    at,
                    tabs,
                });
            }
            None => self.pbi = None,
        }
    }

    /// Subject for a window: app identity + normalized title (+ browser/terminal details),
    /// after privacy rules. Also returns the browser tab it shows, if any.
    fn window_subject_ex(
        &self,
        w: &Win,
        focused: bool,
        now: i64,
    ) -> Option<(Subject, Option<TabPick>)> {
        let (app, app_name) = self.desktop.identify(&w.df, &w.cls, w.pid);
        let kind = self.kind_of(&app, &w.cls);
        let raw = match kind {
            AppKind::Browser => strip_browser_suffix(&w.cap),
            _ => w.cap.clone(),
        };
        let mut s = Subject {
            app,
            app_name,
            title: self.norm(&raw),
            ..Default::default()
        };
        let mut pick = None;
        match kind {
            AppKind::Browser | AppKind::WebApp => {
                let p = self.browser_pick(w, focused, &s.title, now);
                match &p {
                    Some(p) if p.private => {
                        s.private = true;
                        s.title.clear();
                    }
                    Some(p) => {
                        s.host = p.host.clone();
                        if !p.title.is_empty() {
                            s.title = p.title.clone();
                        }
                    }
                    // A tab we cannot attribute might be incognito: keep no title.
                    None if kind == AppKind::Browser => s.title.clear(),
                    None => {}
                }
                pick = p;
            }
            AppKind::Terminal => {
                // Shells and terminals put the running command line (with its arguments) in the
                // window title: terminal data is program + project only, never the caption.
                s.title.clear();
                if let Some((_, _, info)) = self.term_cache.get(&w.id) {
                    s.program = info.program.clone();
                    s.project = info.project.clone();
                }
            }
            AppKind::Other => {}
        }
        self.apply_privacy(s).map(|s| (s, pick))
    }

    /// Whether a live window survives the privacy rules (an excluded window is not listed).
    fn window_shown(&self, id: &str, now: i64) -> bool {
        self.kwin
            .as_ref()
            .and_then(|k| k.windows.iter().find(|w| w.id == id))
            .and_then(|w| self.window_subject_ex(w, false, now))
            .is_some_and(|(s, _)| s.app != "hidden")
    }

    /// The browser app identity for a browser process (for tabs that are not on screen).
    fn browser_app(&self, pid: u32) -> (String, String) {
        self.ext
            .values()
            .find(|c| c.pid == pid && pid != 0 && c.app.is_some())
            .and_then(|c| c.app.clone())
            .or_else(|| self.browser_window_app(pid))
            .or_else(|| {
                // A browser with no window open yet still has a main window class to go by.
                self.kwin.as_ref().and_then(|k| {
                    k.windows
                        .iter()
                        .find(|w| w.pid as u32 == pid && pid != 0 && !w.cls.starts_with("crx_"))
                        .map(|w| self.desktop.identify(&w.df, &w.cls, w.pid))
                })
            })
            .unwrap_or_else(|| ("browser".into(), "Browser".into()))
    }

    /// Exclude list: "hide" keeps the time as "Hidden" with no details, "drop" records nothing.
    fn apply_privacy(&self, s: Subject) -> Option<Subject> {
        let p = &self.cfg.privacy;
        let app_hit = p.exclude_apps.iter().any(|x| {
            let x = x.to_lowercase();
            x == s.app.to_lowercase() || x == s.app_name.to_lowercase()
        });
        let host = s.host.to_lowercase();
        let host_hit = !host.is_empty()
            && p.exclude_hosts.iter().any(|h| {
                let h = h.trim().trim_start_matches("*.").to_lowercase();
                !h.is_empty() && (host == h || host.ends_with(&format!(".{h}")))
            });
        if !(app_hit || host_hit) {
            return Some(s);
        }
        match p.exclude_mode.as_str() {
            "drop" => None,
            _ => Some(Subject::app("hidden", "Hidden")),
        }
    }

    fn ids(&mut self, subjects: &[Subject]) -> HashSet<i64> {
        let mut out = HashSet::new();
        for s in subjects {
            match self.store.subject_id(s) {
                Ok(id) => {
                    out.insert(id);
                }
                Err(e) => tracing::error!("subject insert failed: {e:#}"),
            }
        }
        out
    }

    /// Subject for media that plays without being on screen.
    fn player_subject(&self, p: &Player, now: i64) -> Option<Subject> {
        let win = self.kwin.as_ref().and_then(|k| {
            k.windows
                .iter()
                .find(|w| w.pid as u32 == p.pid && p.pid != 0)
        });
        // The Plasma Browser Integration bridge runs in its own process: its browser is the one
        // PBI last answered for.
        let bridge_browser = (win.is_none() && p.is_browser_bridge())
            .then(|| self.pbi.as_ref().and_then(|x| self.browser_of_pid(x.pid)))
            .flatten();
        let (app, app_name) = match win {
            Some(w) => self.desktop.identify(&w.df, &w.cls, w.pid),
            None if bridge_browser.is_some() => bridge_browser.unwrap_or_default(),
            None if !p.identity.is_empty() => (
                p.bus
                    .trim_start_matches("org.mpris.MediaPlayer2.")
                    .to_string(),
                p.identity.clone(),
            ),
            None => (p.bus.clone(), p.bus.clone()),
        };
        let browser = self.browser_player(p) || self.kind_of(&app, "") == AppKind::Browser;
        // A browser's own MPRIS player also plays media of private windows, and nothing tells
        // which: keep its details only when Plasma Browser Integration (which never sees
        // private windows) knows the title. The PBI bridge itself only reports normal windows.
        let known = !browser || p.is_browser_bridge() || self.pbi_knows(&p.title, now);
        let s = Subject {
            host: if browser && known {
                media::url_host(&p.url)
            } else {
                String::new()
            },
            title: if known {
                self.norm(&p.title)
            } else {
                String::new()
            },
            app,
            app_name,
            ..Default::default()
        };
        self.apply_privacy(s)
    }

    /// A player run by a browser: the PBI bridge or the browser's own MPRIS service
    /// ("org.mpris.MediaPlayer2.brave.instance1234").
    fn browser_player(&self, p: &Player) -> bool {
        if p.is_browser_bridge() {
            return true;
        }
        let name = p.bus.trim_start_matches("org.mpris.MediaPlayer2.");
        if app_kind(name, "") == AppKind::Browser || app_kind(&p.identity, "") == AppKind::Browser {
            return true;
        }
        p.pid != 0
            && self.kwin.as_ref().is_some_and(|k| {
                k.windows.iter().any(|w| {
                    w.pid as u32 == p.pid
                        && matches!(
                            self.kind_of(&self.desktop.identify(&w.df, &w.cls, w.pid).0, &w.cls),
                            AppKind::Browser | AppKind::WebApp
                        )
                })
            })
    }

    /// True if a fresh Plasma Browser Integration tab list has a tab with this title.
    fn pbi_knows(&self, title: &str, now: i64) -> bool {
        let t = self.norm(title);
        self.pbi.as_ref().is_some_and(|p| {
            now - p.at <= 30_000
                && p.tabs
                    .iter()
                    .any(|x| util::titles_match(&self.norm(&x.title), &t))
        })
    }

    /// Splits playing media into "in a window you can see" and "background".
    fn split_media(
        &self,
        shown: &[(&Win, Subject, Option<TabPick>)],
        now: i64,
    ) -> (Vec<Subject>, Vec<Subject>) {
        let mut vis = vec![];
        let mut bg = vec![];
        // Audible tabs the extension reports.
        for (_, s, p) in shown {
            if p.as_ref().map(|p| p.audible).unwrap_or(false) {
                vis.push(s.clone());
            }
        }
        let shown_tabs: Vec<(u64, i64)> = shown
            .iter()
            .filter_map(|(_, _, p)| p.as_ref().and_then(|p| Some((p.conn?, p.tab_id?))))
            .collect();
        for (cid, c) in self.ext.iter().filter(|(_, c)| now - c.last < EXT_ALIVE_MS) {
            let (app, app_name) = c.app.clone().unwrap_or_else(|| self.browser_app(c.pid));
            // Private windows count as time only: their audio is not recorded at all.
            for x in c.windows.iter().filter(|x| !x.incognito) {
                for t in x.tabs.iter().filter(|t| t.audible && !t.muted) {
                    if shown_tabs.contains(&(*cid, t.id)) {
                        continue;
                    }
                    let s = Subject {
                        app: app.clone(),
                        app_name: app_name.clone(),
                        host: t.host.clone(),
                        title: self.norm(&t.title),
                        ..Default::default()
                    };
                    bg.extend(self.apply_privacy(s));
                }
            }
        }
        // MPRIS players (non-browser apps, and browsers without the extension).
        for p in self.players.iter().filter(|p| p.playing) {
            // The extension already reported this browser's audible tabs (shown or not); its
            // own MPRIS player and the PBI bridge would count the same audio a second time.
            if self.browser_player(p) && !self.ext_conns(p.pid as i64, now).is_empty() {
                continue;
            }
            let hit = shown.iter().find(|(w, s, _)| {
                if w.pid as u32 != p.pid || p.pid == 0 {
                    return false;
                }
                if p.is_browser_bridge() {
                    // The bridge reports the playing tab; only a window's active tab counts.
                    let t = self.norm(&p.title);
                    return util::titles_match(&t, &s.title)
                        || (!s.host.is_empty() && media::url_host(&p.url) == s.host);
                }
                true
            });
            match hit {
                Some((_, s, _)) => vis.push(s.clone()),
                None => bg.extend(self.player_subject(p, now)),
            }
        }
        vis.dedup();
        bg.dedup();
        (vis, bg)
    }

    /// Input is idle but the compositor's idle clock is not: an inhibitor (a video, a call) is
    /// holding the screen awake. Only protocol v2 reports the two clocks apart; with v1 the one
    /// notification respects inhibitors, so an input gap would look inhibited.
    fn inhibited(&self) -> bool {
        self.idle_version >= 2 && self.input_idle && !self.session_idle
    }

    /// Recomputes which spans should be open right now.
    fn reconcile(&mut self, now: i64) {
        let paused = self.paused.is_some();
        let locked = self.locked();
        let suspended = self.suspended;
        let blocked = paused || locked || suspended;
        self.ledger.set_flag(Kind::Paused, paused, now);
        self.ledger
            .set_flag(Kind::Locked, locked && !suspended, now);
        self.ledger.set_flag(Kind::Suspended, suspended, now);
        // Normally opened (back-dated) by the idle notification itself; this reopens a gap that a
        // clock jump closed, so the rest of it is not counted as screen time.
        self.ledger.set_flag(Kind::InputIdle, self.input_idle, now);
        self.ledger
            .set_flag(Kind::Inhibited, self.inhibited() && !suspended, now);
        self.ledger
            .set_flag(Kind::Mic, self.mic && !suspended && !paused, now);

        let mut shown: Vec<(&Win, Subject, Option<TabPick>)> = vec![];
        let mut focus = None;
        let mut shown_key = None;
        // A stale snapshot no longer says what is on screen: record no focus rather than piling
        // time onto the last known window.
        let kwin_fresh = now - self.kwin_last <= KWIN_STALE_MS;
        if let (Some(snap), false, true) = (&self.kwin, blocked, kwin_fresh) {
            if let Some(w) = snap.focused()
                && let Some((s, p)) = self.window_subject_ex(w, true, now)
            {
                focus = Some(s.clone());
                shown_key = Some((w.id.clone(), p.as_ref().and_then(|p| p.tab_id)));
                shown.push((w, s, p));
            }
            for w in self.visible_wins() {
                if let Some((s, p)) = self.window_subject_ex(w, false, now) {
                    shown.push((w, s, p));
                }
            }
        }
        let mut visible: Vec<Subject> = shown
            .iter()
            .skip(usize::from(focus.is_some()))
            .map(|(_, s, _)| s.clone())
            .collect();
        // Split view: the other tab(s) of a shown window are visible too.
        for (_, s, p) in &shown {
            for (host, title) in p.iter().flat_map(|p| p.split.iter()) {
                let mut o = s.clone();
                o.host = host.clone();
                o.title = title.clone();
                visible.extend(self.apply_privacy(o));
            }
        }
        visible.retain(|v| Some(v) != focus.as_ref());
        visible.dedup();
        let (media_visible, bg_audio) = if paused || suspended {
            (vec![], vec![])
        } else {
            self.split_media(&shown, now)
        };

        let focus_ids = self.ids(focus.as_slice());
        let visible_ids = self.ids(&visible);
        let media_ids = self.ids(&media_visible);
        let bg_ids = self.ids(&bg_audio);
        self.ledger.reconcile(Kind::Focus, &focus_ids, now);
        self.ledger.reconcile(Kind::Visible, &visible_ids, now);
        self.ledger.reconcile(Kind::MediaVisible, &media_ids, now);
        self.ledger.reconcile(Kind::BgAudio, &bg_ids, now);
        // Nothing works or runs while the machine sleeps, and a pause stops all recording.
        let busy: Vec<Subject> = if paused || suspended {
            vec![]
        } else {
            self.agents
                .iter()
                .filter(|a| a.busy)
                .filter_map(|a| self.apply_privacy(a.subject.clone()))
                .collect()
        };
        let busy_ids = self.ids(&busy);
        self.ledger.reconcile(Kind::AgentBusy, &busy_ids, now);
        let running = if paused || suspended {
            vec![]
        } else {
            self.running.clone()
        };
        let running_ids = self.ids(&running);
        self.ledger.reconcile(Kind::Running, &running_ids, now);
        let focus_changed = self.focus != focus;
        if focus_changed {
            let app_changed = self.focus.as_ref().map(|f| &f.app) != focus.as_ref().map(|f| &f.app);
            if app_changed {
                self.app_since = now;
            }
            // A new title in the same window or tab (a counter, another file) keeps the clock.
            if app_changed || self.shown_key != shown_key || focus.is_none() {
                self.focus_since = now;
            }
        }
        self.shown_key = shown_key;
        self.focus = focus;
        self.visible = visible;
        self.media_visible = media_visible;
        self.bg_audio = bg_audio;

        // The status is for people (dashboard, CLI): rebuilt at most once a second; a change
        // in between is published by on_deadline.
        self.status_dirty = true;
        // A focus change is shown at once (the dashboard's live view); the rest at most 1/s.
        if focus_changed || self.status_due() {
            self.publish_status(now);
        }
    }

    fn status_due(&self) -> bool {
        self.status_at.is_none_or(|t| t.elapsed() >= STATUS_EVERY)
    }

    /// The process of the program in the focused terminal tab (pane), if one is in front.
    fn focused_pid(&self) -> Option<u32> {
        let id = self.kwin.as_ref()?.active.as_ref()?;
        self.term_cache
            .get(id)
            .map(|(_, _, i)| i.pid)
            .filter(|p| *p > 0)
    }

    /// The session you are looking at: the one in the focused terminal tab, while you are
    /// there (not locked, asleep, or away from the keyboard and mouse).
    fn looking_pid(&self) -> Option<u32> {
        if self.locked() || self.suspended || self.input_idle {
            return None;
        }
        self.focused_pid()
    }

    /// Whether the Claude app is in front, and whether the ChatGPT app is.
    fn apps_front(&self) -> (bool, bool) {
        let Some(w) = self.kwin.as_ref().and_then(|k| k.focused()) else {
            return (false, false);
        };
        (
            w.df.eq_ignore_ascii_case("com.anthropic.Claude")
                || w.cls.eq_ignore_ascii_case("claude"),
            crate::overlay::desktop::is_chatgpt(&w.df, &w.cls),
        )
    }

    /// Tells the Claude overlay which session is in front of you and which Claude processes
    /// run, when that changed.
    fn feed_overlay(&mut self) {
        let looking = self.looking_pid();
        let running: Vec<(u32, bool, String)> = self
            .agents
            .iter()
            .filter(|a| a.subject.program == "claude")
            .map(|a| (a.pid, a.busy, a.subject.project.clone()))
            .collect();
        // Nobody sees him move while the screen is locked or you are away; a fullscreen window
        // in front (a film, a game) hides him.
        // (Reading along while an agent works is not away.)
        let away = self.input_idle
            && (self.idle_since).is_none_or(|t| crate::util::now_ms() - t >= OVERLAY_AWAY_MS);
        let freeze = self.locked() || self.suspended || away;
        let front = self.kwin.as_ref().and_then(|k| k.focused());
        let hide = !freeze && front.is_some_and(|w| w.fs);
        // The Claude app in front: its Code sessions count as looked at; the ChatGPT app: its
        // Codex conversations.
        let (desktop, chatgpt) = self.apps_front();
        let (desktop, chatgpt) = (desktop && !freeze, chatgpt && !freeze);
        // Codex's terminal processes: the overlay asks Codex's server what each one does.
        let codex: Vec<(u32, bool)> = self
            .agents
            .iter()
            .filter(|a| a.subject.program == "codex")
            .map(|a| (a.pid, a.busy))
            .collect();
        let fed = (
            looking,
            running.clone(),
            freeze,
            hide,
            (desktop, chatgpt),
            codex.clone(),
        );
        if self.overlay_fed.as_ref() == Some(&fed) {
            return;
        }
        let handle = self.shared.lock().ok().and_then(|s| s.overlay.clone());
        if let Some(h) = handle {
            h.send(crate::overlay::Cmd::Looking(looking));
            h.send(crate::overlay::Cmd::Running(running));
            h.send(crate::overlay::Cmd::Quiet { freeze, hide });
            h.send(crate::overlay::Cmd::AppsFront {
                claude: desktop,
                chatgpt,
            });
            h.send(crate::overlay::Cmd::Codex(codex));
        }
        self.overlay_fed = Some(fed);
    }

    /// Rebuilds the status for the dashboard; returns it.
    fn publish_status(&mut self, now: i64) -> serde_json::Value {
        let status = self.status_json(now);
        if let Ok(mut s) = self.shared.lock() {
            s.status = status.clone();
            s.live.send_modify(|v| *v = v.wrapping_add(1));
        }
        self.feed_overlay();
        self.status_at = Some(Instant::now());
        self.status_dirty = false;
        status
    }

    fn status_json(&self, now: i64) -> serde_json::Value {
        let mut v = self.status_json_all(now);
        // A folder left out of projects isn't named in the live view either.
        let left_out = |p: &serde_json::Value| {
            p.as_str()
                .is_some_and(|p| crate::report::left_out(&self.cfg.projects, p))
        };
        let scrub = |v: Option<&mut serde_json::Value>, key: &str| {
            if let Some(f) = v.and_then(|v| v.get_mut(key))
                && left_out(f)
            {
                *f = serde_json::Value::String(String::new());
            }
        };
        scrub(v.get_mut("focus"), "project");
        for list in ["agents", "terminals", "claude_sessions"] {
            if let Some(items) = v.get_mut(list).and_then(|l| l.as_array_mut()) {
                for it in items {
                    scrub(it.get_mut("subject"), "project");
                    scrub(Some(it), "project");
                    scrub(Some(it), "folder");
                }
            }
        }
        v
    }

    fn status_json_all(&self, now: i64) -> serde_json::Value {
        let (overlay, claude_sessions) = self
            .shared
            .lock()
            .map(|s| {
                (
                    serde_json::to_value(&s.overlay_status).unwrap_or_default(),
                    serde_json::to_value(&s.claude_sessions).unwrap_or_default(),
                )
            })
            .unwrap_or_default();
        json!({
            "overlay": overlay,
            "claude_sessions": claude_sessions,
            "version": env!("CARGO_PKG_VERSION"),
            "now_ms": now,
            "started_ms": self.started_ms,
            "usage": {"rss_bytes": self.usage.rss_bytes, "cpu_percent": self.usage.cpu_percent},
            "config_error": self.config_error,
            "paused": self.paused.is_some(),
            "paused_until_ms": self.paused.flatten(),
            "focus": self.focus,
            "focus_pid": self.focused_pid(),
            "apps_front": self.apps_front(),
            "focus_since_ms": self.focus_since,
            "app_since_ms": self.app_since,
            "idle_since_ms": self.idle_since,
            "visible": self.visible,
            "media_visible": self.media_visible,
            "background_audio": self.bg_audio,
            "idle": {"input_idle": self.input_idle, "session_idle": self.session_idle,
                     "inhibited": self.inhibited()},
            "locked": self.locked(),
            "suspended": self.suspended,
            "mic": self.mic,
            "agents": self.agents.iter()
                .filter(|a| self.apply_privacy(a.subject.clone()).is_some_and(|s| s.app != "hidden"))
                .collect::<Vec<_>>(),
            "running": self.running.iter().map(|s| &s.app_name).collect::<Vec<_>>(),
            "terminals": self.term_cache.iter()
                .filter(|(id, _)| self.window_shown(id, now))
                .map(|(_, (_, _, i))| i)
                .collect::<Vec<_>>(),
            // Private-window titles are dropped by player_subject. An excluded player is listed
            // as "Hidden", without its identity.
            "players": self.players.iter().filter_map(|p| {
                let s = self.player_subject(p, now)?;
                let name = if s.app == "hidden" {
                    "Hidden"
                } else if p.identity.is_empty() {
                    p.bus.as_str()
                } else {
                    p.identity.as_str()
                };
                Some(json!({"name": name,
                    "playing": p.playing, "pid": p.pid, "host": s.host, "title": s.title}))
            }).collect::<Vec<_>>(),
            "open_spans": self.ledger.open_count(),
            "sources": {
                "kwin": {"ok": self.kwin_seen && now - self.kwin_last <= KWIN_STALE_MS,
                         "waiting": !self.kwin_seen && now - self.kwin_last <= KWIN_STALE_MS,
                         "last_ms": self.kwin_last,
                         "windows": self.kwin.as_ref().map(|k| k.windows.len()).unwrap_or(0),
                         "desktop": self.wm.name(), "supported": self.wm.supported(),
                         "x11": crate::sources::wm::x11(), "error": kwin::version_problem()},
                "idle": {"ok": self.idle_version > 0, "protocol_version": self.idle_version, "error": self.idle_error},
                "logind": {"ok": self.sys_conn.is_some()},
                "browser_extension": self.ext.values().map(|c| json!({"browser_pid": c.pid,
                    "app": c.app.as_ref().map(|a| &a.0),
                    "name": match (&c.app, c.pid) {
                        (Some(a), _) => a.1.clone(),
                        (None, 0) => "Browser".to_string(),
                        (None, pid) => self.browser_app(pid).1,
                    },
                    "alive": now - c.last < EXT_ALIVE_MS, "last_ms": c.last, "windows": c.windows.len(),
                    "tabs": c.windows.iter().map(|w| w.tabs.len()).sum::<usize>()})).collect::<Vec<_>>(),
                "plasma_browser_integration": self.pbi.as_ref().map(|p| json!({"browser_pid": p.pid, "tabs": p.tabs.len(), "at_ms": p.at})),
            },
        })
    }
}

/// The daemon's own resident memory and CPU share, from /proc/self (one small read per tick).
#[derive(Default)]
struct SelfUsage {
    rss_bytes: u64,
    /// Share of one core since the previous measurement.
    cpu_percent: f64,
    last: Option<(Instant, std::time::Duration)>,
}

impl SelfUsage {
    fn measure(&mut self) {
        if let Some(rss) = util::process_rss() {
            self.rss_bytes = rss;
        }
        let (now, used) = (Instant::now(), util::process_cpu());
        if let Some((at, before)) = self.last {
            let secs = now.duration_since(at).as_secs_f64();
            if secs > 0.0 {
                self.cpu_percent = used.saturating_sub(before).as_secs_f64() / secs * 100.0;
            }
        }
        self.last = Some((now, used));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::kwin::{Screen, Snapshot};

    /// A tracker without D-Bus, on a scratch database.
    fn test_tracker() -> Tracker {
        static NTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "at-tracker-{}-{}-{}",
            std::process::id(),
            now_ms(),
            NTH.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let store = Store::open(&dir.join("t.db")).unwrap();
        Tracker::build(store, Config::default(), Default::default(), None)
    }

    fn one_window(cls: &str, cap: &str) -> Snapshot {
        Snapshot {
            active: Some("w1".into()),
            screens: vec![Screen {
                x: 0,
                y: 0,
                w: 1920,
                h: 1200,
            }],
            windows: vec![Win {
                id: "w1".into(),
                cls: cls.into(),
                cap: cap.into(),
                w: 1920,
                h: 1200,
                normal: true,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn kinds_in_db(t: &Tracker, kind: Kind) -> Vec<(i64, i64)> {
        crate::store::spans_in(&t.store.conn, 0, i64::MAX)
            .unwrap()
            .into_iter()
            .filter(|s| s.kind == kind)
            .map(|s| (s.start, s.end))
            .collect()
    }

    /// The overlay hears which session you look at only while you are there: a "done" stays
    /// done while you are away, even with its tab in front.
    #[test]
    fn looking_needs_you_there() {
        let mut t = test_tracker();
        t.kwin = Some(one_window("kitty", "claude"));
        let info = TermInfo {
            pid: 4242,
            ..Default::default()
        };
        t.term_cache.insert("w1".into(), ("claude".into(), 0, info));
        assert_eq!(t.looking_pid(), Some(4242));
        t.input_idle = true;
        assert_eq!(t.looking_pid(), None, "away from the keyboard and mouse");
        assert_eq!(t.focused_pid(), Some(4242), "still the tab in front");
        t.input_idle = false;
        t.logind_locked = true;
        assert_eq!(t.looking_pid(), None, "locked");
        t.logind_locked = false;
        t.suspended = true;
        assert_eq!(t.looking_pid(), None, "asleep");
    }

    #[test]
    fn sleep_and_pause_end_agent_and_running_spans() {
        let mut t = test_tracker();
        t.agents = vec![agents::AgentState {
            subject: Subject::app("agent:test", "Test agent"),
            pid: 1,
            busy: true,
            cpu_percent: 50.0,
        }];
        t.running = vec![Subject::app("editor", "Editor")];
        t.reconcile(1_000);
        t.suspended = true;
        t.reconcile(10_000);
        t.suspended = false;
        t.reconcile(20_000);
        t.paused = Some(None);
        t.reconcile(30_000);
        t.flush(40_000);
        let want = vec![(1_000, 10_000), (20_000, 30_000)];
        assert_eq!(kinds_in_db(&t, Kind::AgentBusy), want);
        assert_eq!(kinds_in_db(&t, Kind::Running), want);
    }

    #[test]
    fn window_clock_follows_the_window_not_its_title() {
        let mut t = test_tracker();
        let now = t.kwin_last;
        t.kwin = Some(one_window("test-editor", "a.rs - demo"));
        t.reconcile(now);
        assert_eq!(t.focus_since, now);
        // Another file in the same window: a new title, the same clock.
        t.kwin = Some(one_window("test-editor", "b.rs - demo"));
        t.reconcile(now + 4_000);
        assert_eq!(
            t.focus.as_ref().map(|f| f.title.as_str()),
            Some("b.rs - demo")
        );
        assert_eq!(t.focus_since, now);
        // Another window of the same app starts it over.
        let mut snap = one_window("test-editor", "c.rs - demo");
        snap.windows[0].id = "w2".into();
        snap.active = Some("w2".into());
        t.kwin = Some(snap);
        t.reconcile(now + 8_000);
        assert_eq!(t.focus_since, now + 8_000);
        assert_eq!(t.app_since, now, "still the same app");
    }

    /// A terminal looked into again when its retry is due is recorded at once, not at the next
    /// tick.
    #[tokio::test(flavor = "current_thread")]
    async fn a_terminal_looked_into_on_its_retry_is_recorded_at_once() {
        let mut t = test_tracker();
        let now = now_ms();
        t.kwin = Some(one_window("foot", "new caption"));
        t.kwin_last = now;
        let old = TermInfo {
            program: "vim".into(),
            ..Default::default()
        };
        t.term_cache
            .insert("w1".into(), ("old caption".into(), now - 5_000, old));
        t.reconcile(now);
        assert_eq!(t.focus.as_ref().map(|f| f.program.as_str()), Some("vim"));
        // The caption changed: the look is due again (nothing runs in this window: pid 0).
        t.term_retry_at = Some(now - 1);
        t.on_deadline().await;
        assert_eq!(t.term_retry_at, None);
        assert_eq!(t.focus.as_ref().map(|f| f.program.as_str()), Some(""));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn idle_errors_reset_idle_state() {
        let mut t = test_tracker();
        let at = now_ms();
        for input in [true, false] {
            t.handle(Event::Idle {
                input,
                idle: true,
                at,
            })
            .await;
        }
        assert!(t.input_idle && t.session_idle);
        t.handle(Event::IdleUnavailable("gone".into())).await;
        assert!(!t.input_idle && !t.session_idle);
        t.flush(now_ms() + 1_000);
        let idle = kinds_in_db(&t, Kind::InputIdle);
        // One span (two when it crosses local midnight, where spans are cut).
        assert!(!idle.is_empty() && idle.len() <= 2, "{idle:?}");
        assert!(idle.windows(2).all(|w| w[0].1 == w[1].0), "{idle:?}");
        assert!(
            idle[idle.len() - 1].1 <= now_ms(),
            "the idle span was closed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_clock_jump_keeps_an_idle_gap_open() {
        let mut t = test_tracker();
        let at = now_ms();
        t.handle(Event::Idle {
            input: true,
            idle: true,
            at,
        })
        .await;
        // What tick() does when the wall clock jumps: every open span ends there.
        t.ledger.close_all(at + 1_000);
        t.reconcile(at + 1_000);
        t.flush(at + 60_000);
        let idle = kinds_in_db(&t, Kind::InputIdle);
        // Spans are cut at local midnight too, so the run of spans is checked, not their count.
        assert!(idle.windows(2).all(|w| w[0].1 == w[1].0), "{idle:?}");
        assert!(
            idle.iter().any(|s| s.0 == at + 1_000),
            "began again: {idle:?}"
        );
        assert!(
            idle.iter().any(|s| s.1 == at + 1_000),
            "ended at the jump: {idle:?}"
        );
        assert_eq!(
            idle.last().map(|s| s.1),
            Some(at + 60_000),
            "the gap goes on after the jump"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_lock_screen_process_locks_until_it_ends() {
        use crate::sources::terminal::procfs::Stat;
        let mut t = test_tracker();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        t.set_events(tx);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let procs = ProcTable::from_procs(vec![Stat {
            pid: child.id(),
            comm: "swaylock".into(),
            ppid: 1,
            tty_nr: 0,
            tpgid: -1,
            utime: 0,
            stime: 0,
            cutime: 0,
            cstime: 0,
            minflt: 0,
            start: 0,
        }]);
        // Plasma says so itself: a lock screen process isn't looked for there.
        t.look_for_locker(Some(&procs));
        assert!(!t.locked());
        t.set_wm(crate::sources::wm::Wm::Sway(std::path::PathBuf::from(
            "/nonexistent",
        )));
        t.look_for_locker(Some(&procs));
        assert!(t.locked());
        // Another process ending changes nothing.
        t.handle(Event::LockerGone(child.id() + 1)).await;
        assert!(t.locked());
        child.kill().unwrap();
        child.wait().unwrap();
        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("told in time")
            .unwrap();
        t.handle(ev).await;
        assert!(!t.locked(), "unlocked the moment it ended");
    }

    #[tokio::test]
    async fn a_second_lock_screen_keeps_the_screen_locked_when_the_first_ends() {
        use crate::sources::terminal::procfs::Stat;
        let stat = |pid: u32| Stat {
            pid,
            comm: "hyprlock".into(),
            ppid: 1,
            tty_nr: 0,
            tpgid: -1,
            utime: 0,
            stime: 0,
            cutime: 0,
            cstime: 0,
            minflt: 0,
            start: 0,
        };
        let mut t = test_tracker();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        t.set_events(tx);
        t.set_wm(crate::sources::wm::Wm::Hyprland(std::path::PathBuf::from(
            "/nonexistent",
        )));
        let spawn = || {
            std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap()
        };
        let (mut a, mut b) = (spawn(), spawn());
        t.look_for_locker(Some(&ProcTable::from_procs(vec![stat(a.id())])));
        assert!(t.locked());
        a.kill().unwrap();
        a.wait().unwrap();
        // The first ends while the second still runs: still locked, now on the second.
        t.locker_gone(a.id(), Some(&ProcTable::from_procs(vec![stat(b.id())])));
        assert!(t.locked());
        b.kill().unwrap();
        b.wait().unwrap();
        t.locker_gone(b.id(), Some(&ProcTable::from_procs(vec![])));
        assert!(!t.locked());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn repeated_lock_signals_change_nothing() {
        let mut t = test_tracker();
        t.handle(Event::Locked(true)).await;
        t.handle(Event::Locked(true)).await;
        assert!(t.locked());
        t.logind_locked = true;
        t.handle(Event::Locked(false)).await;
        assert!(!t.locked(), "an unlock clears logind's hint too");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn v1_idle_gaps_are_not_inhibited() {
        let mut t = test_tracker();
        t.idle_version = 1;
        let at = now_ms();
        t.handle(Event::Idle {
            input: true,
            idle: true,
            at,
        })
        .await;
        t.flush(now_ms() + 1_000);
        assert_eq!(kinds_in_db(&t, Kind::InputIdle).len(), 1);
        assert!(kinds_in_db(&t, Kind::Inhibited).is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_kwin_snapshot_records_no_focus() {
        let mut t = test_tracker();
        t.handle(Event::Kwin(Box::new(one_window(
            "org.example.Editor",
            "Notes",
        ))))
        .await;
        assert!(t.focus.is_some());
        let later = t.kwin_last + KWIN_STALE_MS + 1;
        t.reconcile(later);
        assert!(t.focus.is_none());
        assert!(t.visible.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_inspection_ignores_spinners_and_is_rate_limited() {
        let mut t = test_tracker();
        // As in the daemon: a quick look is used at once, not sent back as an event.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        t.set_events(tx);
        let now = t.kwin_last;
        let at = |t: &Tracker| t.term_cache["w1"].1;
        t.kwin = Some(one_window("foot", "⠂ Working"));
        t.refresh_terminals(now, false, None).await;
        assert_eq!(at(&t), now);
        t.kwin = Some(one_window("foot", "⠐ Working"));
        t.refresh_terminals(now + 3_000, false, None).await;
        assert_eq!(at(&t), now, "only the spinner changed");
        t.kwin = Some(one_window("foot", "Other"));
        t.refresh_terminals(now + 3_500, false, None).await;
        assert_eq!(at(&t), now + 3_500);
        t.kwin = Some(one_window("foot", "Third"));
        t.refresh_terminals(now + 4_000, false, None).await;
        assert_eq!(at(&t), now + 3_500, "at most once per 2 s");
        t.refresh_terminals(now + 5_600, false, None).await;
        assert_eq!(at(&t), now + 5_600, "the pending change is picked up later");
    }

    /// A kitty that never answers (a socket nobody reads) holds the loop up for at most
    /// BESIDE_WAIT; its windows are asked at once, and what was found comes back as an event.
    #[tokio::test(flavor = "current_thread")]
    async fn a_terminal_that_does_not_answer_does_not_hold_up_the_loop() {
        use std::time::Duration;
        // Never a real pid (pid_max is at most 2^22): no real kitty or process is involved.
        let pid = 3_000_000_000 + std::process::id() as i64;
        let sock = std::path::PathBuf::from(format!("/tmp/kitty-at-test-{pid}"));
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let mut t = test_tracker();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        t.set_events(tx);
        let now = t.kwin_last;
        let mut snap = one_window("kitty", "one");
        snap.windows[0].pid = pid;
        snap.windows[0].w = 960;
        let mut second = snap.windows[0].clone();
        second.id = "w2".into();
        second.cap = "two".into();
        second.x = 960;
        snap.windows.push(second);
        t.kwin = Some(snap);
        t.update_visible();

        let start = std::time::Instant::now();
        t.refresh_terminals(now, false, None).await;
        assert!(
            start.elapsed() < Duration::from_millis(600),
            "the loop went on"
        );
        assert!(t.term_cache.is_empty());
        assert_eq!(t.term_busy.len(), 2, "both windows are being looked into");
        t.refresh_terminals(now + 3_000, true, None).await;
        assert_eq!(t.term_busy.len(), 2, "not asked again meanwhile");

        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            start.elapsed() < Duration::from_millis(1_500),
            "asked at once: one timeout, not one per window"
        );
        t.handle(ev).await;
        assert!(t.term_busy.is_empty());
        assert_eq!(t.term_cache["w1"].1, now);
        assert_eq!(t.term_cache["w2"].0, "two");
        assert!(rx.try_recv().is_err(), "one answer for both windows");
        drop(listener);
        let _ = std::fs::remove_file(&sock);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn paused_or_asleep_terminals_are_not_inspected() {
        let mut t = test_tracker();
        let now = t.kwin_last;
        t.kwin = Some(one_window("foot", "Working"));
        t.paused = Some(None);
        t.refresh_terminals(now, true, None).await;
        assert!(t.term_cache.is_empty(), "no inspection while paused");
        t.paused = None;
        t.suspended = true;
        t.refresh_terminals(now, true, None).await;
        assert!(t.term_cache.is_empty(), "no inspection while asleep");
        t.suspended = false;
        t.refresh_terminals(now, true, None).await;
        assert!(
            t.term_cache.contains_key("w1"),
            "refreshed right after resume"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn config_errors_show_in_the_status() {
        let mut t = test_tracker();
        t.set_config_error(Some("parsing config.toml: bad".into()));
        assert_eq!(t.status_json(0)["config_error"], "parsing config.toml: bad");
        t.handle(Event::ConfigChanged(Box::default())).await;
        assert!(t.status_json(0)["config_error"].is_null());
        t.handle(Event::ConfigError("again".into())).await;
        assert_eq!(t.status_json(0)["config_error"], "again");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn windows_are_not_ok_before_the_first_snapshot() {
        let t = test_tracker();
        let s = t.status_json(t.kwin_last);
        assert_eq!(
            s["sources"]["kwin"]["ok"], false,
            "an extension that is off is not healthy"
        );
        assert_eq!(s["sources"]["kwin"]["waiting"], true);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_is_rebuilt_at_most_once_a_second() {
        let mut t = test_tracker();
        let published = |t: &Tracker| t.shared.lock().unwrap().status["now_ms"].as_i64();
        t.reconcile(1_000);
        assert_eq!(published(&t), Some(1_000));
        t.reconcile(2_000);
        assert_eq!(published(&t), Some(1_000), "held back");
        assert!(t.deadline().is_some());
        t.status_at = Instant::now().checked_sub(STATUS_EVERY * 2);
        t.on_deadline().await;
        assert_ne!(published(&t), Some(1_000));
        assert!(t.deadline().is_none());
        // A control request always gets (and publishes) a fresh status.
        let v = t.control(Request::Status, 3_000);
        assert_eq!(v["now_ms"], 3_000);
        assert_eq!(published(&t), Some(3_000));
    }

    #[test]
    fn excluded_players_are_listed_as_hidden() {
        let mut t = test_tracker();
        t.cfg.privacy.exclude_apps = vec!["spotify".into()];
        t.players = vec![Player {
            bus: "org.mpris.MediaPlayer2.spotify".into(),
            identity: "Spotify".into(),
            pid: 0,
            playing: true,
            url: String::new(),
            title: "Song".into(),
        }];
        let status = t.status_json(now_ms()).to_string();
        assert!(!status.contains("Spotify"), "{status}");
        assert_eq!(t.status_json(now_ms())["players"][0]["name"], "Hidden");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_titles_are_never_stored() {
        let mut t = test_tracker();
        let cap = "sudo sed -i s/old/new/ /etc/example.conf";
        t.handle(Event::Kwin(Box::new(one_window("foot", cap))))
            .await;
        let focus = t.focus.clone().expect("terminal focused");
        assert_eq!(focus.app, "foot");
        assert!(focus.title.is_empty());
        let status = t.status_json(now_ms()).to_string();
        assert!(!status.contains("sed -i"), "{status}");
        t.shutdown();
        let n: i64 = t
            .store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM subjects WHERE title LIKE '%sed%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn midnight_is_in_the_future_and_within_a_day() {
        let now = now_ms();
        let m = util::next_local_midnight(now);
        assert!(m > now);
        assert!(m - now <= 25 * 3_600_000);
    }

    #[test]
    fn a_pause_is_in_the_database_as_soon_as_it_ends() {
        let mut t = test_tracker();
        let now = now_ms();
        t.control(Request::Pause { until_ms: None }, now - 9_000);
        t.reconcile(now - 9_000);
        t.control(Request::Resume, now);
        let (from, to): (i64, i64) = t
            .store
            .conn
            .query_row(
                "SELECT start_ms, end_ms FROM spans WHERE kind = ?1",
                [Kind::Paused as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(from, now - 9_000);
        assert!(to >= now, "to its end, not to the last write");
    }

    #[test]
    fn pause_survives_restart() {
        let dir =
            std::env::temp_dir().join(format!("at-pause-{}-{}", std::process::id(), now_ms()));
        let st = Store::open(&dir.join("t.db")).unwrap();
        assert_eq!(stored_pause(&st, 1_000), None);
        st.set_meta(PAUSE_KEY, Some("indefinite")).unwrap();
        assert_eq!(stored_pause(&st, 1_000), Some(None));
        st.set_meta(PAUSE_KEY, Some("5000")).unwrap();
        assert_eq!(stored_pause(&st, 1_000), Some(Some(5_000)));
        assert_eq!(stored_pause(&st, 6_000), None, "an ended pause is dropped");
        st.set_meta(PAUSE_KEY, None).unwrap();
        assert_eq!(stored_pause(&st, 1_000), None);
    }

    fn ext_win(id: i64, focused: bool, incognito: bool, host: &str, title: &str) -> ExtWindow {
        ExtWindow {
            id,
            focused,
            incognito,
            kind: "normal".into(),
            tabs: vec![ExtTab {
                id: id * 10,
                active: true,
                host: host.into(),
                title: title.into(),
                ..Default::default()
            }],
        }
    }

    #[test]
    fn unseen_focused_window_is_private() {
        let norm = |t: &str| t.to_string();
        let normal = ext_win(1, false, false, "docs.example.org", "Getting started");
        let wins = vec![(1u64, &normal)];
        // An incognito window (invisible to the extension) shows the same title as a normal
        // window's active tab, and the extension reports no focused window.
        let p = pick_ext(&wins, true, true, 1, "Getting started", &norm).unwrap();
        assert!(p.private && p.host.is_empty() && p.title.is_empty());
        // While the extension may still lag, the caption match is used.
        let p = pick_ext(&wins, true, false, 1, "Getting started", &norm).unwrap();
        assert_eq!(p.host, "docs.example.org");
        // An unfocused visible window is matched by caption.
        let p = pick_ext(&wins, false, true, 1, "Getting started", &norm).unwrap();
        assert_eq!(p.host, "docs.example.org");
        // Nothing matches: private if focused, unknown otherwise.
        assert!(
            pick_ext(&wins, true, false, 1, "Other", &norm)
                .unwrap()
                .private
        );
        assert!(pick_ext(&wins, false, true, 1, "Other", &norm).is_none());
        let dt = pick_ext(&wins, true, true, 1, "DevTools - example", &norm).unwrap();
        assert_eq!(dt.host, "devtools");
    }

    #[test]
    fn focused_window_reported_by_the_extension() {
        let norm = |t: &str| t.to_string();
        let a = ext_win(1, true, false, "a.example.org", "Alpha page");
        let b = ext_win(2, false, false, "b.example.org", "Beta page");
        let wins = vec![(1u64, &a), (1u64, &b)];
        let p = pick_ext(&wins, true, true, 1, "Alpha page", &norm).unwrap();
        assert_eq!((p.host.as_str(), p.private), ("a.example.org", false));
        // The extension says a different window is focused than the one KWin shows.
        assert!(
            pick_ext(&wins, true, true, 1, "Beta page", &norm)
                .unwrap()
                .private
        );
        let a = ext_win(1, false, false, "a.example.org", "Alpha page");
        let inc = ext_win(3, true, true, "", "");
        let wins = vec![(1u64, &a), (1u64, &inc)];
        assert!(
            pick_ext(&wins, true, false, 1, "Alpha page", &norm)
                .unwrap()
                .private
        );
    }

    #[test]
    fn unfocused_window_with_a_private_twin_is_not_attributed() {
        let norm = |t: &str| t.to_string();
        let a = ext_win(1, false, false, "a.example.org", "Alpha page");
        let wins = vec![(1u64, &a)];
        // Two KWin windows show "Alpha page", but the extension sees only one of them: the
        // other is private, so the visible one cannot be matched by its title.
        assert!(pick_ext(&wins, false, true, 2, "Alpha page", &norm).is_none());
        let p = pick_ext(&wins, false, true, 1, "Alpha page", &norm).unwrap();
        assert_eq!((p.host.as_str(), p.private), ("a.example.org", false));
    }

    fn browser_and_app_windows(pid: i64) -> Snapshot {
        let win = |id: &str, cls: &str, cap: &str| Win {
            id: id.into(),
            pid,
            cls: cls.into(),
            cap: cap.into(),
            w: 960,
            h: 1200,
            normal: true,
            ..Default::default()
        };
        Snapshot {
            active: Some("w1".into()),
            screens: vec![Screen {
                x: 0,
                y: 0,
                w: 1920,
                h: 1200,
            }],
            windows: vec![
                win("w1", "brave-origin-beta", "Docs - Brave Origin"),
                win("w2", "crx_abcdefghijklmnopabcdefghijklmnop", "Music"),
            ],
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn extension_links_and_web_apps_are_tied_to_their_browser() {
        let mut t = test_tracker();
        t.handle(Event::Kwin(Box::new(browser_and_app_windows(4242))))
            .await;
        let hello = ExtMsg::Hello { browser_pid: 4242 };
        t.handle(Event::BrowserExt {
            conn: 1,
            msg: hello,
        })
        .await;
        let app = t.ext[&1].app.clone().expect("linked to its browser").0;
        assert_eq!(app, t.desktop.identify("", "brave-origin-beta", 4242).0);
        let links = crate::store::browser_links(&t.store.conn).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].app, app);
        assert_eq!(
            t.status_json(now_ms())["sources"]["browser_extension"][0]["app"],
            app
        );
        // The app window runs in the same process: it belongs to that browser.
        t.handle(Event::Kwin(Box::new(browser_and_app_windows(4242))))
            .await;
        let stored = crate::store::web_apps(&t.store.conn).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored.values().next(), Some(&app));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_silent_connection_keeps_its_browser() {
        let mut t = test_tracker();
        let hello = ExtMsg::Hello { browser_pid: 4242 };
        t.handle(Event::BrowserExt {
            conn: 1,
            msg: hello,
        })
        .await;
        let snap = ExtMsg::Snapshot {
            windows: vec![ext_win(1, true, false, "a.example.org", "Alpha page")],
        };
        t.handle(Event::BrowserExt {
            conn: 1,
            msg: snap.clone(),
        })
        .await;
        // Asleep for an hour: the tabs are stale, the link is not.
        let later = now_ms() + 3_600_000;
        t.forget_silent_tabs(later);
        assert!(t.ext[&1].windows.is_empty());
        assert_eq!(t.ext[&1].pid, 4242);
        t.handle(Event::BrowserExt { conn: 1, msg: snap }).await;
        assert_eq!(
            t.ext[&1].pid, 4242,
            "a snapshot after the silence keeps the pid"
        );
        assert_eq!(t.ext[&1].windows.len(), 1);
        // A repeated hello (the host's own, after the socket's) changes nothing.
        let again = ExtMsg::Hello { browser_pid: 0 };
        t.handle(Event::BrowserExt {
            conn: 1,
            msg: again,
        })
        .await;
        assert_eq!(t.ext[&1].pid, 4242);
        t.handle(Event::BrowserGone(1)).await;
        assert!(t.ext.is_empty());
    }

    #[test]
    fn browser_suffix() {
        assert_eq!(
            strip_browser_suffix("Instagram - Brave Origin"),
            "Instagram"
        );
        assert_eq!(strip_browser_suffix("A - B - Brave Origin - Work"), "A - B");
        assert_eq!(strip_browser_suffix("plain"), "plain");
        assert_eq!(strip_browser_suffix("Docs — Zen Browser"), "Docs");
        assert_eq!(strip_browser_suffix("Docs - Helium"), "Docs");
        // A browser's name inside the page's own title stays.
        assert_eq!(
            strip_browser_suffix("La Traviata - Opera - Google Chrome"),
            "La Traviata - Opera"
        );
        assert_eq!(
            strip_browser_suffix("Firefox vs Brave - Vivaldi - Brave Origin - Work"),
            "Firefox vs Brave - Vivaldi"
        );
    }

    #[test]
    fn kinds() {
        assert_eq!(
            app_kind("brave-origin-beta", "brave-origin-beta"),
            AppKind::Browser
        );
        assert_eq!(
            app_kind(
                "brave-kjgfgldnnfoeklkmfkjfagphfepbbdan-Default",
                "crx_kjgfgldnnfoeklkmfkjfagphfepbbdan"
            ),
            AppKind::WebApp
        );
        assert_eq!(app_kind("kitty", "kitty"), AppKind::Terminal);
        assert_eq!(app_kind("helium-browser", "helium"), AppKind::Browser);
        assert_eq!(app_kind("zen", "zen"), AppKind::Browser);
        assert_eq!(app_kind("app.zen_browser.zen", ""), AppKind::Browser);
        assert_eq!(app_kind("zenity", "zenity"), AppKind::Other);
        assert_eq!(app_kind("yakuake", "yakuake"), AppKind::Terminal);
        assert_eq!(app_kind("org.gnome.Epiphany", ""), AppKind::Browser);
        assert_eq!(
            app_kind("org.qutebrowser.qutebrowser", ""),
            AppKind::Browser
        );
        assert_eq!(app_kind("net.mullvad.vpn", ""), AppKind::Other);
        assert_eq!(
            app_kind("com.mitchellh.ghostty", "com.mitchellh.ghostty"),
            AppKind::Terminal
        );
        assert_eq!(
            app_kind("com.notion.app.desktop.notion", "notion"),
            AppKind::Other
        );
    }
}
