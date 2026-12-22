//! The daemon: one Tokio current-thread runtime, one tracker actor fed by event sources.

pub mod control;
pub mod tracker;

use crate::config::Config;
use crate::ipc::Request;
use crate::sources::wm::Wm;
use crate::sources::{browser, idle, kwin, media, session};
use crate::store::Store;
use crate::util;
use anyhow::{Context, Result};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot};
use tracker::Tracker;

/// Everything that can wake the tracker.
pub enum Event {
    Control(Request, oneshot::Sender<serde_json::Value>),
    ConfigChanged(Box<Config>),
    /// config.toml could not be loaded (the previous settings stay in effect).
    ConfigError(String),
    Kwin(Box<kwin::Snapshot>),
    /// input: true = pure input-idle notification; false = inhibitor-respecting one.
    Idle {
        input: bool,
        idle: bool,
        at: i64,
    },
    IdleReady {
        version: u32,
    },
    IdleUnavailable(String),
    Locked(bool),
    /// A lock screen that tells nobody else (hyprlock, swaylock…) ended: see sources::locker.
    LockerGone(u32),
    /// A lock screen program was just run: look for it now.
    LockerStarted,
    Sleep {
        going: bool,
        done: Option<oneshot::Sender<()>>,
    },
    Media(Vec<media::Player>),
    BrowserExt {
        conn: u64,
        msg: browser::ExtMsg,
    },
    BrowserGone(u64),
    /// Terminal windows looked into beside the loop (Tracker::refresh_terminals) that answered
    /// late: when the look started, and (window id, normalized caption, what runs inside).
    Terminals {
        at: i64,
        results: Vec<(String, String, crate::sources::terminal::TermInfo)>,
    },
    /// A late Plasma Browser Integration answer: when the query started, the pid of the browser
    /// window it was for, and the answer (None: none came).
    Pbi {
        at: i64,
        pid: i64,
        res: Option<(u32, Vec<browser::pbi::PbiTab>)>,
    },
    /// A late running-apps scan (None: it timed out).
    Running(Option<Vec<(String, String)>>),
}

/// State shared with the web server.
pub struct Shared {
    pub status: serde_json::Value,
    pub config: Config,
    /// Bumped whenever the status is republished: the dashboard's live stream waits on it.
    pub live: tokio::sync::watch::Sender<u64>,
    /// Reaches the notifier (Settings' test notification); None without a daemon.
    pub alerts: Option<mpsc::UnboundedSender<crate::alerts::Cmd>>,
    /// How far Claude Code's transcripts have been read; None until the first pass ends.
    pub claude_scan: Option<crate::sources::claude::Progress>,
    /// Today's screen time as the notifier last counted it: (when, date, seconds). The tray's
    /// tooltip reuses it instead of building the same day report again.
    pub today_screen: Option<(i64, String, i64)>,
    /// The Claude overlay's thread (None without a daemon).
    pub overlay: Option<crate::overlay::Handle>,
    pub overlay_status: crate::overlay::Status,
    /// Claude Code sessions as their hooks (or activity) last said.
    pub claude_sessions: Vec<crate::overlay::sessions::Session>,
    /// Bumped whenever claude_sessions changes: the notices wait on it.
    pub claude_live: tokio::sync::watch::Sender<u64>,
}

impl Default for Shared {
    fn default() -> Self {
        Shared {
            status: serde_json::Value::Null,
            config: Config::default(),
            live: tokio::sync::watch::channel(0).0,
            alerts: None,
            claude_scan: None,
            today_screen: None,
            overlay: None,
            overlay_status: Default::default(),
            claude_sessions: vec![],
            claude_live: tokio::sync::watch::channel(0).0,
        }
    }
}

pub type SharedRef = Arc<Mutex<Shared>>;

pub fn run() -> Result<()> {
    limit_malloc_arenas();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_async())
}

async fn run_async() -> Result<()> {
    let rdir = util::runtime_dir();
    std::fs::create_dir_all(&rdir)?;
    set_mode_700(&rdir);
    let _lock = acquire_lock(&rdir.join("daemon.lock"))?;

    // A broken config.toml must not keep the daemon down (systemd would restart it forever):
    // start with defaults and show the error in the status until the file is fixed.
    let (cfg, cfg_error) = match Config::load_or_create() {
        Ok(c) => (c, None),
        Err(e) => {
            tracing::warn!("config.toml has an error, using defaults: {e:#}");
            (Config::default(), Some(format!("{e:#}")))
        }
    };
    let store = Store::open(&util::db_path())?;
    let shared: SharedRef = Arc::new(Mutex::new(Shared {
        config: cfg.clone(),
        ..Default::default()
    }));
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();

    control::spawn(tx.clone())?;
    browser::spawn_ingest(tx.clone())?;
    match crate::setup::register_native_host() {
        Ok(paths) => tracing::info!(
            "native messaging host registered in {} browser profile dir(s)",
            paths.len()
        ),
        Err(e) => tracing::warn!("could not register the native messaging host: {e:#}"),
    }

    // Windows: the KWin script and the GNOME Shell extension push snapshots to this D-Bus
    // service; Hyprland, Sway and niri are read over their own sockets.
    let wm = crate::sources::wm::detect();
    tracing::info!("windows from {}", wm.name());
    let conn = zbus::connection::Builder::session()
        .method_timeout(util::DBUS_TIMEOUT)
        .name(kwin::BUS_NAME)
        .serve_at(kwin::OBJECT_PATH, kwin::KwinIface { tx: tx.clone() })
        .build()
        .await
        .context("connecting to the session bus")?;
    match &wm {
        Wm::Kwin => {
            if let Err(e) = kwin::load_script(&conn).await {
                tracing::warn!("could not load the KWin script: {e:#}");
            }
        }
        Wm::Hyprland(dir) => crate::sources::hyprland::spawn(dir.clone(), tx.clone()),
        Wm::Sway(sock) => crate::sources::sway::spawn(sock.clone(), tx.clone()),
        Wm::Niri(sock) => crate::sources::niri::spawn(sock.clone(), tx.clone()),
        Wm::Gnome => {}
        Wm::Unsupported(name) => tracing::warn!(
            "windows can't be read on {name}: arch-tracker reads them on {}; idle time, media, \
             terminals and agents still work",
            crate::sources::wm::SUPPORTED
        ),
    }

    // Plasma and GNOME say themselves when they lock; elsewhere a lock screen is seen as it starts.
    if !matches!(wm, Wm::Kwin | Wm::Gnome) {
        match crate::sources::locker::watch_starts(tx.clone()) {
            Ok(n) => tracing::debug!("watching {n} lock screen programs"),
            Err(e) => tracing::warn!("lock screens are seen at the next look only: {e:#}"),
        }
    }

    idle::start(
        idle::backend(wm == Wm::Gnome, crate::sources::wm::x11()),
        &conn,
        tx.clone(),
    );
    session::spawn(conn.clone(), tx.clone()).await;
    media::spawn(conn.clone(), tx.clone()).await;

    let web = crate::web::Web::new(shared.clone(), tx.clone(), util::db_path(), false)?;
    serve_dashboard(&web, cfg.dashboard.port).await;
    let tray = crate::tray::Tray::new(
        conn.clone(),
        shared.clone(),
        tx.clone(),
        web.clone(),
        util::db_path(),
    );
    tray.set_enabled(cfg.dashboard.tray).await;
    spawn_overlay(
        conn.clone(),
        shared.clone(),
        tray.clone(),
        web.clone(),
        &cfg,
    );
    let alerts = crate::alerts::spawn(conn.clone(), shared.clone(), web.clone(), util::db_path());
    if let Ok(mut s) = shared.lock() {
        s.alerts = Some(alerts);
    }
    crate::sources::claude::spawn(shared.clone(), util::db_path());
    crate::sources::codex::spawn(shared.clone(), util::db_path());
    crate::sources::hermes::spawn(shared.clone(), util::db_path());
    crate::sources::opencode::spawn(shared.clone(), util::db_path());
    let _watcher = match watch_config(tx.clone()) {
        Ok(w) => Some(w),
        Err(e) => {
            tracing::warn!("config.toml changes will not be picked up live: {e:#}");
            None
        }
    };

    let mut tracker = Tracker::new(store, cfg.clone(), shared.clone(), conn.clone());
    tracker.set_wm(wm.clone());
    tracker.set_events(tx.clone());
    tracker.set_config_error(cfg_error);
    tracker.start();

    let mut tick = tokio::time::interval(Duration::from_secs(cfg.general.sample_interval_secs));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    // Without systemd nothing stops a daemon that the session's autostart or the compositor
    // started: it ends with its session instead (a signal still ends it everywhere).
    // A unit systemd started is stopped with the session already: no guess about its end there.
    let gone = session_gone(
        conn.clone(),
        wayland_socket(),
        std::env::var_os("INVOCATION_ID").is_some(),
    );
    tokio::pin!(gone);

    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    tracing::info!("arch-tracker daemon started");

    let mut interval_secs = cfg.general.sample_interval_secs;
    loop {
        let want = tracker.sample_interval_secs();
        if want != interval_secs {
            interval_secs = want;
            tick = tokio::time::interval(Duration::from_secs(want));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.reset();
        }
        tokio::select! {
            Some(ev) = rx.recv() => {
                tracing::trace!("woken by an event: {:?}", std::mem::discriminant(&ev));
                let dash = match &ev {
                    Event::ConfigChanged(c) => Some((c.dashboard.port, c.dashboard.tray, c.overlay.clone())),
                    _ => None,
                };
                tracker.handle(ev).await;
                // The port, the tray and the overlay apply however the config changed
                // (dashboard or file).
                if let Some((port, show_tray, overlay)) = dash {
                    serve_dashboard(&web, port).await;
                    tray.set_enabled(show_tray).await;
                    overlay_settings(&shared, &overlay);
                    tray.refresh_menu();
                }
            }
            _ = tick.tick() => {
                tracing::trace!("woken by the tick");
                tracker.tick().await
            }
            _ = sleep_until_opt(tracker.deadline()) => {
                tracing::trace!("woken by a deadline");
                tracker.on_deadline().await
            }
            _ = hup.recv() => {
                match Config::load() {
                    Ok(c) => {
                        let (port, show_tray, overlay) = (c.dashboard.port, c.dashboard.tray, c.overlay.clone());
                        tracker.handle(Event::ConfigChanged(Box::new(c))).await;
                        serve_dashboard(&web, port).await;
                        tray.set_enabled(show_tray).await;
                        overlay_settings(&shared, &overlay);
                        tray.refresh_menu();
                    }
                    Err(e) => {
                        tracing::warn!("config reload failed: {e:#}");
                        tracker.handle(Event::ConfigError(format!("{e:#}"))).await;
                    }
                }
            }
            _ = term.recv() => break,
            _ = int.recv() => break,
            why = &mut gone => {
                tracing::info!("the session ended ({why}): stopping");
                break;
            }
        }
    }
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);
    tracker.shutdown();
    if wm == Wm::Kwin {
        kwin::unload_script(&conn).await;
    }
    tracing::info!("arch-tracker daemon stopped");
    Ok(())
}

/// Starts the Claude overlay's thread and the task that carries its messages: a click brings
/// the session's tab forward, session changes reach the status and the notices, and hiding or
/// showing it updates the tray menu.
fn spawn_overlay(
    conn: zbus::Connection,
    shared: SharedRef,
    tray: std::sync::Arc<crate::tray::Tray>,
    web: std::sync::Arc<crate::web::Web>,
    cfg: &Config,
) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = crate::overlay::spawn(crate::overlay::Settings::from_config(&cfg.overlay), tx);
    if let Ok(mut s) = shared.lock() {
        s.overlay = Some(handle);
    }
    tokio::spawn(async move {
        use crate::overlay::Out;
        // A scroll is a burst of sizes: save the last one once the wheel rests.
        let mut size: Option<(u32, tokio::time::Instant)> = None;
        loop {
            let save_at = size.map(|(_, at)| at);
            let msg = tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => m,
                    None => return,
                },
                _ = sleep_until_opt(save_at) => {
                    if let Some((px, _)) = size.take() {
                        save_overlay_size(px).await;
                    }
                    continue;
                }
            };
            tracing::trace!("overlay: message");
            match msg {
                Out::Jump(pid) => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        if let Err(e) = crate::focus::agent(&conn, pid).await {
                            tracing::debug!("could not bring Claude's tab forward: {e:#}");
                        }
                    });
                }
                Out::OpenDesktop(session) => {
                    // The app's own note names its id for the session (a file read on a click).
                    tokio::spawn(async move {
                        let link = tokio::task::spawn_blocking(move || {
                            crate::overlay::desktop::link(&session)
                        })
                        .await;
                        if let Ok(link) = link
                            && let Err(e) = tokio::process::Command::new("xdg-open")
                                .arg(&link)
                                .stdin(std::process::Stdio::null())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .status()
                                .await
                        {
                            tracing::debug!("could not open the Claude app: {e:#}");
                        }
                    });
                }
                Out::OpenCodex(thread) => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        if let Err(e) = crate::focus::chatgpt(&conn, &thread).await {
                            tracing::warn!("could not open the ChatGPT app: {e:#}");
                        }
                    });
                }
                Out::OpenBackground {
                    codex,
                    id,
                    cwd,
                    view,
                } => {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        if let Err(e) =
                            crate::focus::background(&conn, codex, &id, &cwd, view).await
                        {
                            tracing::warn!("could not open the background session: {e:#}");
                        }
                    });
                }
                Out::OpenSettings => {
                    crate::tray::open_dashboard(&conn, &web, "agent/claude/clawd", None).await;
                }
                Out::Size(px) => {
                    size = Some((px, tokio::time::Instant::now() + Duration::from_millis(700)));
                }
                Out::Sessions(list) => {
                    if let Ok(mut s) = shared.lock() {
                        s.claude_sessions = list;
                        s.claude_live.send_modify(|v| *v = v.wrapping_add(1));
                        s.live.send_modify(|v| *v = v.wrapping_add(1));
                    }
                }
                Out::Status(st) => {
                    let hidden_changed = shared
                        .lock()
                        .map(|mut s| {
                            let changed = s.overlay_status.hidden != st.hidden
                                || s.overlay_status.enabled != st.enabled;
                            s.overlay_status = st;
                            changed
                        })
                        .unwrap_or(false);
                    if hidden_changed {
                        tray.refresh_menu();
                    }
                }
            }
        }
    });
}

/// Saves Clawd's height as overlay.size (config.toml keeps its comments); the config watcher
/// then reloads it, so Settings shows the new size.
async fn save_overlay_size(px: u32) {
    let r = tokio::task::spawn_blocking(move || -> Result<()> {
        let _one = crate::config::changing();
        let mut c = Config::load()?;
        if c.overlay.size != px {
            c.overlay.size = px;
            c.save()?;
        }
        Ok(())
    })
    .await;
    if let Ok(Err(e)) = r {
        tracing::warn!("could not save the overlay's size: {e:#}");
    }
}

fn overlay_settings(shared: &SharedRef, o: &crate::config::Overlay) {
    let handle = shared.lock().ok().and_then(|s| s.overlay.clone());
    if let Some(h) = handle {
        h.send(crate::overlay::Cmd::Settings(
            crate::overlay::Settings::from_config(o),
        ));
    }
}

/// Serves the dashboard on port (a no-op if it already does); a busy port is reported in the
/// status the dashboard and `doctor` show, and the old port keeps serving.
async fn serve_dashboard(web: &std::sync::Arc<crate::web::Web>, port: u16) {
    if web.port() == Some(port) {
        return;
    }
    match web.listen(port).await {
        Ok(()) => web.set_error(None),
        Err(e) => {
            tracing::warn!("dashboard could not start on port {port}: {e:#}");
            web.set_error(Some(format!("Port {port} is not available ({e}).")));
        }
    }
}

/// Resolves once the session the daemon started in has ended: its session bus connection closed,
/// or the Wayland display it started on went away. A copy left running after a logout would hold
/// the daemon lock (the next login's copy exits ALREADY_RUNNING_EXIT) with a bus that is gone.
/// Under systemd the unit is stopped with the session first; the exit status is 0, which
/// Restart=on-failure does not restart.
async fn session_gone(
    conn: zbus::Connection,
    wayland: Option<std::path::PathBuf>,
    under_systemd: bool,
) -> &'static str {
    if under_systemd {
        return std::future::pending().await;
    }
    tokio::select! {
        _ = conn.closed() => "the session bus closed",
        _ = wayland_gone(wayland) => "its Wayland display went away",
    }
}

/// The socket of the Wayland display this process was started on: WAYLAND_DISPLAY, a name in
/// XDG_RUNTIME_DIR or a path. None in an X11 session or before the session exported it.
fn wayland_socket() -> Option<std::path::PathBuf> {
    let name = std::env::var_os("WAYLAND_DISPLAY").filter(|v| !v.is_empty())?;
    let p = std::path::PathBuf::from(name);
    Some(if p.is_absolute() {
        p
    } else {
        crate::sources::wm::runtime_dir().join(p)
    })
}

/// How long to wait before trying the display again after it closed the connection.
const WAYLAND_RECONNECT: Duration = Duration::from_millis(500);
/// How many times in a row the display must be gone before the session counts as ended.
const WAYLAND_GONE_TRIES: u32 = 3;

/// Resolves when the Wayland display at `sock` has gone: a client connection that asks for
/// nothing (so the compositor sends nothing) is read until it ends, which costs no wakeups while
/// the compositor runs. A display that still takes a connection then is the same session (KWin's
/// wrapper keeps the socket while KWin restarts after a crash), and is watched again. Never
/// resolves without a display to watch.
async fn wayland_gone(sock: Option<std::path::PathBuf>) {
    use tokio::io::AsyncReadExt;
    let Some(sock) = sock else {
        return std::future::pending().await;
    };
    let Ok(mut conn) = tokio::net::UnixStream::connect(&sock).await else {
        tracing::debug!("no Wayland display at {} to end with", sock.display());
        return std::future::pending().await;
    };
    let mut buf = [0u8; 256];
    loop {
        if matches!(conn.read(&mut buf).await, Ok(n) if n > 0) {
            continue;
        }
        // Gone only when the socket is gone or nobody listens on it, a few times over: a full
        // backlog while a compositor restarts (EAGAIN) or out of descriptors is not an end.
        let mut tries = 0;
        conn = loop {
            tokio::time::sleep(WAYLAND_RECONNECT).await;
            match tokio::net::UnixStream::connect(&sock).await {
                Ok(c) => {
                    tracing::info!("the Wayland display closed its connection but is still there");
                    break c;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    tries += 1;
                    if tries >= WAYLAND_GONE_TRIES {
                        return;
                    }
                }
                Err(e) => tracing::debug!("the Wayland display can't be reached now: {e}"),
            }
        };
    }
}

async fn sleep_until_opt(t: Option<tokio::time::Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

/// A save shows up as a burst of file events (an editor's truncate and write, our own rename):
/// the file is read once the burst has been quiet this long.
const CONFIG_SETTLE: Duration = Duration::from_millis(300);

/// Reloads config.toml when it changes on disk (hand edits and dashboard saves).
fn watch_config(tx: mpsc::UnboundedSender<Event>) -> Result<notify::RecommendedWatcher> {
    use notify::Watcher;
    let path = crate::config::config_path();
    let dir = path
        .parent()
        .context("config path has no directory")?
        .to_path_buf();
    let (ping, mut pings) = mpsc::unbounded_channel::<()>();
    let mut w = crate::util::change_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else { return };
        if !ev.paths.iter().any(|p| p.file_name() == path.file_name()) {
            return;
        }
        if ev.kind.is_modify() || ev.kind.is_create() {
            let _ = ping.send(());
        }
    })?;
    w.watch(&dir, notify::RecursiveMode::NonRecursive)?;
    tokio::spawn(async move {
        while pings.recv().await.is_some() {
            // Wait for the burst to end, so a half-written file is never read.
            loop {
                tokio::time::sleep(CONFIG_SETTLE).await;
                let mut more = false;
                while pings.try_recv().is_ok() {
                    more = true;
                }
                if !more {
                    break;
                }
            }
            match Config::load() {
                Ok(c) => {
                    let _ = tx.send(Event::ConfigChanged(Box::new(c)));
                }
                Err(e) => {
                    tracing::warn!(
                        "config.toml has an error, keeping the previous settings: {e:#}"
                    );
                    let _ = tx.send(Event::ConfigError(format!("{e:#}")));
                }
            }
        }
    });
    Ok(w)
}

/// glibc gives every thread that allocates (the blocking pool's report and transcript jobs) a
/// malloc arena of its own, and each keeps its high-water mark: four or five of them held ~35 MB
/// between jobs. One shared heap is trimmed back after each job (util::trim_heap).
fn limit_malloc_arenas() {
    #[cfg(target_env = "gnu")]
    // SAFETY: mallopt only changes allocator tuning; called before any other thread exists.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
        // Pictures and reports come and go in big blocks: each in pages of its own, given back
        // the moment it is freed (glibc otherwise raises this after the first).
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10);
    }
}

fn set_mode_700(p: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
}

/// The daemon lock is held by another copy. The process exits with ALREADY_RUNNING_EXIT, which the
/// systemd unit does not restart (an autostart entry and the unit can both start the daemon).
#[derive(Debug)]
pub struct AlreadyRunning;

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another arch-tracker daemon is already running")
    }
}

impl std::error::Error for AlreadyRunning {}

/// EX_TEMPFAIL; packaging/arch-tracker.service has it in RestartPreventExitStatus.
pub const ALREADY_RUNNING_EXIT: i32 = 75;

/// One daemon per user: an flock held for the daemon's lifetime.
fn acquire_lock(path: &std::path::Path) -> Result<std::fs::File> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(AlreadyRunning.into());
    }
    Ok(f)
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn the_daemon_ends_with_its_wayland_display() {
        use std::time::Duration;
        use tokio::net::UnixListener;
        let dir = std::env::temp_dir().join(format!("at-wl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("wayland-9");
        const SOON: Duration = Duration::from_secs(3);
        use tokio::time::timeout;
        // Nothing to watch (an X11 session, no display yet): never ends.
        let none = tokio::spawn(wayland_gone(None));
        let missing = tokio::spawn(wayland_gone(Some(sock.clone())));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let display = UnixListener::bind(&sock).unwrap();
        let watch = tokio::spawn(wayland_gone(Some(sock.clone())));
        let (first, _) = timeout(SOON, display.accept()).await.unwrap().unwrap();
        // The compositor restarts behind the same socket (KWin's wrapper): watched again.
        drop(first);
        let (second, _) = timeout(SOON, display.accept()).await.unwrap().unwrap();
        assert!(!watch.is_finished());
        // The session ends: the display goes and its socket file with it.
        drop(display);
        std::fs::remove_file(&sock).unwrap();
        drop(second);
        timeout(SOON, watch)
            .await
            .expect("ends once the display has gone")
            .unwrap();
        // A crashed compositor leaves its socket file behind: nobody listens on it.
        let display = UnixListener::bind(&sock).unwrap();
        let watch = tokio::spawn(wayland_gone(Some(sock.clone())));
        let (conn, _) = timeout(SOON, display.accept()).await.unwrap().unwrap();
        drop(display);
        drop(conn);
        timeout(SOON, watch)
            .await
            .expect("a socket file nobody listens on is gone")
            .unwrap();
        assert!(!none.is_finished() && !missing.is_finished());
        none.abort();
        missing.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_daemon_gets_the_already_running_error() {
        let p = std::env::temp_dir().join(format!("at-lock-{}.lock", std::process::id()));
        let first = acquire_lock(&p).unwrap();
        let second = acquire_lock(&p).unwrap_err();
        assert!(second.downcast_ref::<AlreadyRunning>().is_some());
        drop(first);
        assert!(acquire_lock(&p).is_ok());
        let _ = std::fs::remove_file(&p);
    }
}
