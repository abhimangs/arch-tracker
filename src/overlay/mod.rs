//! The Claude overlay: Clawd, always on top, showing what each Claude Code session is doing
//! (from its hooks), and the session state the agent notices use.
//!
//! One thread runs everything with a single poll(): the hook socket, the daemon's commands
//! (an eventfd wakes it), inotify on the transcripts of busy sessions (for an Esc), a pidfd
//! per session (it ended) and the Wayland connection. Timers only run while there is
//! something to animate, or while a permission prompt waits (its approval is watched).

pub mod anim;
pub mod draw;
pub mod font;
pub mod hook;
pub mod sessions;
pub mod window;

use draw::{Art, Cell, Geometry, Labels};
use serde::{Deserialize, Serialize};
use sessions::{Session, State, Table};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use window::{Place, UiEvent, Window};

/// How often an open permission prompt checks whether you approved it.
const ASK_EVERY: Duration = Duration::from_millis(250);
/// A new shell under Claude counts as the approved command once it has lived this long
/// (hooks and status lines are shorter-lived, and run under sh).
const ASK_SHELL_MS: u128 = 400;
/// A turn that ends while you are looking at its tab celebrates this long, then sleeps.
const SEEN_DONE: Duration = Duration::from_millis(2500);
const READ_MAX: u64 = 4 << 20;
/// Clawd's height limits and the change per wheel notch, in pixels.
pub const SIZE_MIN: u32 = 24;
pub const SIZE_MAX: u32 = 256;
const SIZE_STEP: i32 = 4;
/// How long a session that said it ended is not brought back from the process list.
const ENDED_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub stacked: bool,
    pub size: u32,
    pub labels: Labels,
    pub fps: u32,
}

impl Settings {
    pub fn from_config(c: &crate::config::Overlay) -> Settings {
        Settings {
            enabled: c.enabled,
            stacked: c.layout == "stack",
            size: c.size,
            labels: match c.labels.as_str() {
                "always" => Labels::Always,
                "never" => Labels::Never,
                _ => Labels::Hover,
            },
            fps: c.fps,
        }
    }
}

/// What the daemon tells the overlay.
#[derive(Debug)]
pub enum Cmd {
    Settings(Settings),
    Show,
    Hide,
    ResetPlace,
    /// The program in front of you in a terminal (its pid), if any.
    Looking(Option<u32>),
    /// Claude processes the tracker sees: (pid, busy, folder).
    Running(Vec<(u32, bool, String)>),
    /// Clawd's height, set from Settings' slider (saved by the daemon).
    Size(u32),
}

/// What the overlay tells the daemon.
#[derive(Debug)]
pub enum Out {
    /// Bring this session's tab forward.
    Jump(u32),
    Sessions(Vec<Session>),
    Status(Status),
    /// Clawd's new height (scrolled or slid): the daemon saves it as overlay.size.
    Size(u32),
    /// Open the overlay's settings in the dashboard (a right click on Clawd).
    OpenSettings,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    pub enabled: bool,
    /// Hidden with × (until shown again from the tray).
    pub hidden: bool,
    /// On screen now.
    pub shown: bool,
    /// Why the overlay can't show (no Wayland, no layer shell).
    pub error: Option<String>,
    /// Why hook events can't be received.
    pub hook_error: Option<String>,
    /// Hook events received since the daemon started, and when the last one came.
    pub events: u64,
    pub last_event_ms: i64,
    /// How long the last event took from Claude to the overlay, in µs.
    pub latency_us: u64,
}

#[derive(Clone)]
pub struct Handle {
    tx: mpsc::Sender<Cmd>,
    wake: Arc<OwnedFd>,
}

impl Handle {
    pub fn send(&self, cmd: Cmd) {
        if self.tx.send(cmd).is_ok() {
            let one: u64 = 1;
            // SAFETY: writes 8 bytes to an eventfd it owns.
            unsafe {
                libc::write(
                    self.wake.as_raw_fd(),
                    &one as *const u64 as *const libc::c_void,
                    8,
                )
            };
        }
    }
}

/// What is remembered across restarts: hidden with ×, and where it was dragged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub place: Place,
}

pub fn saved_path() -> PathBuf {
    crate::util::data_dir().join("overlay.json")
}

pub fn load_saved() -> Saved {
    std::fs::read_to_string(saved_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn store_saved(s: &Saved) {
    let path = saved_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(text) = serde_json::to_string(s)
        && std::fs::write(&tmp, text).is_ok()
    {
        let _ = std::fs::rename(&tmp, &path);
    }
}

pub fn spawn(settings: Settings, out: UnboundedSender<Out>) -> Handle {
    let (tx, rx) = mpsc::channel();
    // SAFETY: eventfd returns a new descriptor or -1.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
    let h = Handle {
        tx,
        wake: wake.clone(),
    };
    let _ = std::thread::Builder::new()
        .name("claude-overlay".into())
        .spawn(move || {
            let mut rt = Runtime::new(settings, out);
            rt.run(rx, wake.as_raw_fd());
        });
    h
}

/// Per session: what watches it.
#[derive(Default)]
struct Watch {
    pidfd: Option<OwnedFd>,
    wd: Option<i32>,
    path: Option<PathBuf>,
    offset: u64,
    /// When a permission prompt opened: the process's children then, and new shells seen
    /// since (with when).
    ask: Option<(Vec<u32>, HashMap<u32, Instant>)>,
    /// Your login shell, the one Claude runs commands in.
    shell: Option<String>,
}

struct Runtime {
    settings: Settings,
    saved: Saved,
    table: Table,
    order: Vec<u32>,
    watches: HashMap<u32, Watch>,
    inotify: Option<OwnedFd>,
    wds: HashMap<i32, u32>,
    hook: Option<UnixDatagram>,
    status: Status,
    sent_status: Option<Status>,
    win: Option<Window>,
    retry_at: Option<Instant>,
    backoff: Duration,
    art: Option<Art>,
    geo: Option<Geometry>,
    cells: Vec<Cell>,
    hover: Option<(f64, f64)>,
    drag: Option<(f64, f64)>,
    looking: Option<u32>,
    seen_at: HashMap<u32, Instant>,
    /// Sessions that just ended: the tracker's process list may still show them for a moment.
    ended: HashMap<u32, Instant>,
    next_frame: Option<Instant>,
    next_ask: Option<Instant>,
    out: UnboundedSender<Out>,
    dirty: bool,
}

fn now_ms() -> i64 {
    crate::util::now_ms()
}

/// A Claude process run interactively in a terminal (not `claude -p` or an SDK host).
fn interactive_claude(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(close) = stat.rfind(')') else {
        return false;
    };
    let tty: i64 = stat[close + 1..]
        .split_whitespace()
        .nth(4)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if tty == 0 {
        return false;
    }
    // The arguments are only looked at, never kept.
    let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    !args
        .split(|b| *b == 0)
        .any(|a| a == b"-p" || a == b"--print")
}

/// One variable from a process's environment, read and forgotten.
pub fn env_of(pid: u32, name: &str) -> Option<String> {
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let want = format!("{name}=");
    env.split(|b| *b == 0)
        .find(|kv| kv.starts_with(want.as_bytes()))
        .map(|kv| String::from_utf8_lossy(&kv[want.len()..]).into_owned())
}

/// The children of a process (all its threads').
fn children(pid: u32) -> Vec<u32> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        for t in rd.flatten() {
            if let Ok(s) = std::fs::read_to_string(t.path().join("children")) {
                out.extend(s.split_whitespace().filter_map(|c| c.parse::<u32>().ok()));
            }
        }
    }
    out
}

fn comm(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
}

fn project_name(cwd: &str) -> String {
    let p = cwd.trim_end_matches('/');
    if p.is_empty() {
        return String::new();
    }
    if Path::new(p) == crate::util::home() {
        return "~".into();
    }
    p.rsplit('/').next().unwrap_or("").to_string()
}

impl Runtime {
    fn new(settings: Settings, out: UnboundedSender<Out>) -> Runtime {
        // SAFETY: inotify_init1 returns a new descriptor or -1.
        let ino = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        let mut rt = Runtime {
            status: Status {
                enabled: settings.enabled,
                ..Default::default()
            },
            settings,
            saved: load_saved(),
            table: Table::default(),
            order: vec![],
            watches: HashMap::new(),
            inotify: (ino >= 0).then(|| unsafe { OwnedFd::from_raw_fd(ino) }),
            wds: HashMap::new(),
            hook: None,
            sent_status: None,
            win: None,
            retry_at: None,
            backoff: Duration::from_secs(2),
            art: None,
            geo: None,
            cells: vec![],
            hover: None,
            drag: None,
            looking: None,
            seen_at: HashMap::new(),
            ended: HashMap::new(),
            next_frame: None,
            next_ask: None,
            out,
            dirty: true,
        };
        rt.status.hidden = rt.saved.hidden;
        rt.bind_hook();
        rt
    }

    fn bind_hook(&mut self) {
        let path = hook::socket_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::remove_file(&path);
        match UnixDatagram::bind(&path) {
            Ok(s) => {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                let _ = s.set_nonblocking(true);
                self.hook = Some(s);
                self.status.hook_error = None;
            }
            Err(e) => {
                tracing::warn!("claude hooks: can't listen on {}: {e}", path.display());
                self.status.hook_error = Some(format!("can't listen on {}: {e}", path.display()));
            }
        }
    }

    fn run(&mut self, rx: mpsc::Receiver<Cmd>, wake: RawFd) {
        loop {
            self.ensure_window();
            if let Some(w) = &mut self.win
                && let Err(e) = w.flush()
            {
                self.window_failed(format!("{e:#}"));
            }
            let mut fds: Vec<libc::pollfd> = vec![pollfd(wake)];
            let ino = self.inotify.as_ref().map(|f| f.as_raw_fd());
            fds.push(pollfd(ino.unwrap_or(-1)));
            fds.push(pollfd(self.hook.as_ref().map_or(-1, |h| h.as_raw_fd())));
            fds.push(pollfd(self.win.as_ref().map_or(-1, |w| w.fd())));
            let pids: Vec<u32> = self
                .watches
                .iter()
                .filter(|(_, w)| w.pidfd.is_some())
                .map(|(p, _)| *p)
                .collect();
            for p in &pids {
                fds.push(pollfd(
                    self.watches[p].pidfd.as_ref().map_or(-1, |f| f.as_raw_fd()),
                ));
            }
            let timeout = self.timeout();
            // SAFETY: fds is a valid array of pollfd for its length.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                std::thread::sleep(Duration::from_millis(100));
            }
            let ready =
                |i: usize| fds[i].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0;
            if ready(0) {
                let mut buf = [0u8; 8];
                // SAFETY: reads the eventfd counter into an 8-byte buffer.
                unsafe { libc::read(wake, buf.as_mut_ptr() as *mut libc::c_void, 8) };
                loop {
                    match rx.try_recv() {
                        Ok(cmd) => self.command(cmd),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => return,
                    }
                }
            }
            if ready(2) {
                self.hook_messages();
            }
            if ready(1) {
                self.inotify_events();
            }
            for (i, p) in pids.iter().enumerate() {
                if ready(4 + i) && self.table.exited(*p) {
                    self.forget(*p);
                    self.dirty = true;
                }
            }
            if ready(3)
                && let Some(w) = &mut self.win
                && let Err(e) = w.read()
            {
                self.window_failed(format!("{e:#}"));
            }
            self.ui_events();
            self.check_asks();
            self.check_seen();
            if self.dirty {
                self.dirty = false;
                let _ = self.out.send(Out::Sessions(
                    self.table.sessions.values().cloned().collect(),
                ));
                self.ensure_window();
                self.layout();
            }
            self.frame();
            self.publish_status();
        }
    }

    fn timeout(&self) -> i32 {
        let now = Instant::now();
        let mut t: Option<Instant> = None;
        for d in [
            self.next_frame,
            self.next_ask,
            self.retry_at,
            self.seen_at.values().min().copied(),
        ]
        .into_iter()
        .flatten()
        {
            t = Some(t.map_or(d, |x: Instant| x.min(d)));
        }
        match t {
            None => -1,
            // Rounded up: a deadline less than a millisecond away must not make poll() return
            // at once (it would spin until the deadline passes).
            Some(d) => d
                .saturating_duration_since(now)
                .as_micros()
                .div_ceil(1000)
                .min(60_000) as i32,
        }
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Settings(s) => {
                if s != self.settings {
                    if s.size != self.settings.size
                        && let Some(a) = &mut self.art
                    {
                        a.trim();
                    }
                    self.settings = s;
                    self.status.enabled = self.settings.enabled;
                    if !self.settings.enabled {
                        self.win = None;
                        self.art = None;
                    }
                    self.dirty = true;
                }
            }
            Cmd::Show | Cmd::Hide => {
                let hidden = matches!(cmd, Cmd::Hide);
                if self.saved.hidden != hidden {
                    self.saved.hidden = hidden;
                    self.status.hidden = hidden;
                    store_saved(&self.saved);
                    self.dirty = true;
                }
            }
            Cmd::Size(px) => {
                self.resize(px);
                let _ = self.out.send(Out::Size(self.settings.size));
            }
            Cmd::ResetPlace => {
                self.saved.place = Place::default();
                store_saved(&self.saved);
                self.dirty = true;
            }
            Cmd::Looking(pid) => {
                if pid != self.looking {
                    self.looking = pid;
                    if let Some(p) = pid
                        && self.table.looking_at(p, now_ms())
                    {
                        self.dirty = true;
                    }
                }
            }
            Cmd::Running(list) => {
                let now = now_ms();
                self.ended.retain(|_, t| t.elapsed() < ENDED_GRACE);
                for (pid, _busy, cwd) in list {
                    if self.ended.contains_key(&pid) {
                        continue;
                    }
                    if !self.table.sessions.contains_key(&pid) && !interactive_claude(pid) {
                        continue;
                    }
                    let a = self.table.seen_running(pid, &cwd, now);
                    if a.created {
                        self.track(pid);
                    }
                    self.dirty |= a.changed;
                }
            }
        }
    }

    fn hook_messages(&mut self) {
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let Some(sock) = &self.hook else { return };
            let n = match sock.recv(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(_) => return,
            };
            let Ok(m) = serde_json::from_slice::<hook::Msg>(&buf[..n]) else {
                continue;
            };
            if m.v != 1 {
                continue;
            }
            let known = self.table.sessions.contains_key(&m.pid);
            if !known && !interactive_claude(m.pid) {
                continue;
            }
            if m.ev != "SessionEnd" {
                self.ended.remove(&m.pid);
            }
            let mono = hook::monotonic_us();
            let a = self.table.hook(&m, now_ms(), mono);
            self.status.events += 1;
            self.status.last_event_ms = now_ms();
            self.status.latency_us = mono.saturating_sub(m.t);
            if a.created {
                self.track(m.pid);
            }
            if a.removed {
                self.forget(m.pid);
                self.ended.insert(m.pid, Instant::now());
            }
            if a.asked
                && let Some(w) = self.watches.get_mut(&m.pid)
            {
                w.ask = Some((children(m.pid), HashMap::new()));
                self.next_ask = Some(Instant::now() + ASK_EVERY);
            }
            if a.changed {
                self.dirty = true;
                // Finished while you look at it: a short celebration, then sleep.
                if let Some(s) = self.table.sessions.get(&m.pid)
                    && s.state == State::Done
                    && self.looking == Some(m.pid)
                {
                    self.seen_at.insert(m.pid, Instant::now() + SEEN_DONE);
                }
            }
            self.sync_watch(m.pid);
        }
    }

    /// Starts watching a session's process (and keeps its transcript watch in step).
    fn track(&mut self, pid: u32) {
        if !self.order.contains(&pid) {
            self.order.push(pid);
        }
        let w = self.watches.entry(pid).or_default();
        if w.pidfd.is_none() {
            // SAFETY: pidfd_open returns a new descriptor or -1.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0) } as i32;
            if fd >= 0 {
                w.pidfd = Some(unsafe { OwnedFd::from_raw_fd(fd) });
            } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                // Already gone.
                self.table.exited(pid);
                self.forget(pid);
                return;
            }
        }
        self.sync_watch(pid);
    }

    fn forget(&mut self, pid: u32) {
        self.order.retain(|p| *p != pid);
        self.seen_at.remove(&pid);
        if let Some(w) = self.watches.remove(&pid)
            && let Some(wd) = w.wd
        {
            self.unwatch(wd);
        }
    }

    fn unwatch(&mut self, wd: i32) {
        self.wds.remove(&wd);
        if let Some(ino) = &self.inotify {
            // SAFETY: removes a watch from our own inotify instance.
            unsafe { libc::inotify_rm_watch(ino.as_raw_fd(), wd) };
        }
    }

    /// Watches the transcript while the session works or waits (for an Esc), not otherwise.
    fn sync_watch(&mut self, pid: u32) {
        let Some(s) = self.table.sessions.get(&pid) else {
            return;
        };
        let busy = matches!(s.state, State::Working | State::Waiting);
        let want = s.transcript.clone().filter(|p| busy && valid_transcript(p));
        let Some(w) = self.watches.get_mut(&pid) else {
            return;
        };
        if w.path == want && (want.is_none() || w.wd.is_some()) {
            return;
        }
        let old = w.wd.take();
        w.path = want.clone();
        if let Some(wd) = old {
            self.unwatch(wd);
        }
        let (Some(path), Some(ino)) = (want, &self.inotify) else {
            return;
        };
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
            return;
        };
        // SAFETY: adds a watch on a path to our own inotify instance.
        let wd = unsafe { libc::inotify_add_watch(ino.as_raw_fd(), c.as_ptr(), libc::IN_MODIFY) };
        if wd < 0 {
            return;
        }
        let w = self.watches.get_mut(&pid).expect("found above");
        w.wd = Some(wd);
        w.offset = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        self.wds.insert(wd, pid);
    }

    fn inotify_events(&mut self) {
        let Some(ino) = &self.inotify else { return };
        let mut buf = [0u8; 8192];
        let mut changed: Vec<u32> = vec![];
        loop {
            // SAFETY: reads inotify events into a buffer we own.
            let n = unsafe {
                libc::read(
                    ino.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
            let mut i = 0usize;
            while i + 16 <= n as usize {
                let wd = i32::from_ne_bytes(buf[i..i + 4].try_into().unwrap_or_default());
                let len =
                    u32::from_ne_bytes(buf[i + 12..i + 16].try_into().unwrap_or_default()) as usize;
                if let Some(pid) = self.wds.get(&wd)
                    && !changed.contains(pid)
                {
                    changed.push(*pid);
                }
                i += 16 + len;
            }
        }
        for pid in changed {
            self.read_transcript(pid);
        }
    }

    /// Reads what was appended to a busy session's transcript: an Esc (or a permission turned
    /// down) stops the turn; Claude answering after a permission prompt means it is over.
    fn read_transcript(&mut self, pid: u32) {
        let Some(w) = self.watches.get_mut(&pid) else {
            return;
        };
        let Some(path) = w.path.clone() else { return };
        let Ok(mut f) = crate::sources::claude::open_read_only(&path) else {
            return;
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len < w.offset {
            w.offset = 0; // rewritten
        }
        let from = w.offset.max(len.saturating_sub(READ_MAX));
        if f.seek(SeekFrom::Start(from)).is_err() {
            return;
        }
        let mut text = Vec::with_capacity((len - from) as usize);
        let _ = f.by_ref().take(READ_MAX).read_to_end(&mut text);
        // Only whole lines; the rest is read next time.
        let end = text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        w.offset = from + end as u64;
        let now = now_ms();
        for line in text[..end].split(|b| *b == b'\n') {
            match transcript_line(line) {
                Some(Seen::Interrupt) => self.dirty |= self.table.interrupted(pid, now),
                Some(Seen::Reply) => self.dirty |= self.table.permission_answered(pid, now),
                None => {}
            }
        }
        self.sync_watch(pid);
    }

    /// While a permission prompt is open: a new login shell under Claude that lasts is the
    /// command you approved, running.
    fn check_asks(&mut self) {
        let Some(at) = self.next_ask else { return };
        if Instant::now() < at {
            return;
        }
        self.next_ask = None;
        let asking: Vec<u32> = self
            .table
            .sessions
            .values()
            .filter(|s| s.asking_permission())
            .map(|s| s.pid)
            .collect();
        let now = Instant::now();
        for pid in asking {
            let Some(w) = self.watches.get_mut(&pid) else {
                continue;
            };
            let shell = w.shell.get_or_insert_with(|| {
                env_of(pid, "SHELL")
                    .and_then(|s| s.rsplit('/').next().map(str::to_string))
                    .unwrap_or_default()
            });
            let Some((before, seen)) = &mut w.ask else {
                w.ask = Some((children(pid), HashMap::new()));
                continue;
            };
            let mut approved = false;
            for c in children(pid) {
                if before.contains(&c) {
                    continue;
                }
                let name = comm(c).unwrap_or_default();
                let is_shell = name != "sh"
                    && (name == *shell
                        || (shell.is_empty() && matches!(name.as_str(), "bash" | "zsh" | "fish")));
                if !is_shell {
                    continue;
                }
                let first = *seen.entry(c).or_insert(now);
                if now.duration_since(first).as_millis() >= ASK_SHELL_MS {
                    approved = true;
                }
            }
            if approved {
                w.ask = None;
                if self.table.permission_answered(pid, now_ms()) {
                    self.dirty = true;
                }
                self.sync_watch(pid);
            }
        }
        for w in self.watches.values_mut() {
            if w.ask.is_some() && !self.table.sessions.values().any(|s| s.asking_permission()) {
                w.ask = None;
            }
        }
        if self.table.sessions.values().any(|s| s.asking_permission()) {
            self.next_ask = Some(Instant::now() + ASK_EVERY);
        }
    }

    fn check_seen(&mut self) {
        let now = Instant::now();
        let due: Vec<u32> = self
            .seen_at
            .iter()
            .filter(|(_, t)| **t <= now)
            .map(|(p, _)| *p)
            .collect();
        for pid in due {
            self.seen_at.remove(&pid);
            if self.looking == Some(pid) && self.table.looking_at(pid, now_ms()) {
                self.dirty = true;
            }
        }
    }

    /// Changes Clawd's height at once (the daemon saves it).
    fn resize(&mut self, px: u32) {
        let px = px.clamp(SIZE_MIN, SIZE_MAX);
        if px == self.settings.size {
            return;
        }
        self.settings.size = px;
        if let Some(a) = &mut self.art {
            a.trim();
        }
        self.dirty = true;
    }

    fn want_shown(&self) -> bool {
        self.settings.enabled && !self.saved.hidden && !self.table.sessions.is_empty()
    }

    fn ensure_window(&mut self) {
        if !self.want_shown() {
            if let Some(w) = &mut self.win
                && w.shown()
            {
                w.show(None);
                self.status.shown = false;
                self.next_frame = None;
                self.hover = None;
                if let Some(a) = &mut self.art {
                    a.trim();
                }
            }
            return;
        }
        if self.win.is_some() {
            return;
        }
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        match Window::connect() {
            Ok(w) => {
                self.win = Some(w);
                self.retry_at = None;
                self.backoff = Duration::from_secs(2);
                self.status.error = None;
                self.geo = None;
                self.dirty = true;
            }
            Err(e) => self.window_failed(format!("{e:#}")),
        }
    }

    fn window_failed(&mut self, e: String) {
        if self.status.error.as_deref() != Some(e.as_str()) {
            tracing::warn!("claude overlay: {e}");
        }
        self.status.error = Some(e);
        self.status.shown = false;
        self.win = None;
        self.geo = None;
        self.next_frame = None;
        self.retry_at = Some(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(Duration::from_secs(60));
    }

    /// The cells to show now.
    fn cells(&self) -> Vec<Cell> {
        let cell = |s: &Session, count: usize| Cell {
            pid: s.pid,
            state: s.state,
            need: s.need,
            since: s.since,
            turn_since: s.turn_since,
            project: project_name(&s.cwd),
            count,
        };
        if self.settings.stacked {
            self.order
                .iter()
                .filter_map(|p| self.table.sessions.get(p))
                .map(|s| cell(s, 1))
                .collect()
        } else {
            self.table
                .top()
                .map(|s| cell(s, self.table.sessions.len()))
                .into_iter()
                .collect()
        }
    }

    /// Sizes and places the surface for the current cells.
    fn layout(&mut self) {
        self.cells = self.cells();
        if !self.want_shown() || self.cells.is_empty() {
            return;
        }
        let Some(w) = &mut self.win else { return };
        let place = self.saved.place;
        let hovering = self.hover.is_some() && self.drag.is_none();
        let labels = match self.settings.labels {
            Labels::Hover if !hovering => Labels::Never,
            l if self.drag.is_some() => {
                if l == Labels::Never {
                    l
                } else {
                    Labels::Never
                }
            }
            l => l,
        };
        let geo = Geometry::new(
            self.settings.size,
            self.cells.len(),
            labels,
            place.corner.right(),
            place.corner.bottom(),
        );
        // Keep the pointer on the same cell when the label area appears or goes.
        if let (Some(old), Some((x, y))) = (self.geo, self.hover) {
            let shift = geo.cell_rect(0).0 - old.cell_rect(0).0;
            self.hover = Some((x + shift as f64, y));
        }
        let (sw, sh) = geo.size();
        let out = w.output_size();
        // Stay on screen when the screen got smaller or the overlay bigger.
        let mut place = place;
        place.x = place.x.clamp(0, (out.0 - sw as i32).max(0));
        place.y = place.y.clamp(0, (out.1 - sh as i32).max(0));
        if self.drag.is_none() {
            w.show(Some(((sw, sh), place)));
        }
        let rects: Vec<(i32, i32, i32, i32)> = (0..geo.n).map(|i| geo.cell_rect(i)).collect();
        w.set_input(&rects);
        self.geo = Some(geo);
        self.status.shown = true;
        self.next_frame = Some(Instant::now());
    }

    fn ui_events(&mut self) {
        let Some(w) = &mut self.win else { return };
        let events = w.events();
        if events.is_empty() {
            return;
        }
        for ev in events {
            match ev {
                UiEvent::Hover(at) => {
                    let was = self.hover.is_some();
                    self.hover = at;
                    if was != at.is_some() && self.settings.labels == Labels::Hover {
                        self.dirty = true; // the label area comes or goes
                    }
                    self.next_frame = Some(Instant::now());
                }
                UiEvent::Click(x, y) => {
                    let Some((i, close)) = self.geo.and_then(|g| g.hit(x, y)) else {
                        continue;
                    };
                    if close {
                        self.saved.hidden = true;
                        self.status.hidden = true;
                        store_saved(&self.saved);
                        self.dirty = true;
                    } else if let Some(c) = self.cells.get(i) {
                        let _ = self.out.send(Out::Jump(c.pid));
                        if self.table.looking_at(c.pid, now_ms()) {
                            self.dirty = true;
                        }
                    }
                }
                UiEvent::DragStart => {
                    let Some(w) = &self.win else { continue };
                    let Some(geo) = self.geo else { continue };
                    let out = w.output_size();
                    let (sw, sh) = geo.size();
                    let (x, y) = self.saved.place.top_left(out, (sw as i32, sh as i32));
                    self.drag = Some((x as f64, y as f64));
                    w.set_cursor(true);
                }
                UiEvent::DragBy(dx, dy) => {
                    let (Some(w), Some(geo), Some((x, y))) = (&mut self.win, self.geo, self.drag)
                    else {
                        continue;
                    };
                    let out = w.output_size();
                    let (sw, sh) = geo.size();
                    let nx = (x + dx).clamp(0.0, (out.0 - sw as i32).max(0) as f64);
                    let ny = (y + dy).clamp(0.0, (out.1 - sh as i32).max(0) as f64);
                    self.drag = Some((nx, ny));
                    w.place(Place {
                        corner: window::Corner::TopLeft,
                        x: nx.round() as i32,
                        y: ny.round() as i32,
                    });
                }
                UiEvent::DragEnd => {
                    if let (Some(w), Some(geo), Some((x, y))) =
                        (&self.win, self.geo, self.drag.take())
                    {
                        let out = w.output_size();
                        let (sw, sh) = geo.size();
                        self.saved.place = Place::from_top_left(
                            (x.round() as i32, y.round() as i32),
                            out,
                            (sw as i32, sh as i32),
                        );
                        store_saved(&self.saved);
                        w.set_cursor(false);
                    }
                    self.dirty = true;
                }
                UiEvent::Closed => {
                    self.geo = None;
                    self.dirty = true;
                }
                UiEvent::Scroll(notches) => {
                    // Up makes him bigger, a few pixels a notch.
                    let px = self.settings.size as i32 - notches * SIZE_STEP;
                    self.resize(px.clamp(SIZE_MIN as i32, SIZE_MAX as i32) as u32);
                    let _ = self.out.send(Out::Size(self.settings.size));
                }
                UiEvent::RightClick => {
                    let _ = self.out.send(Out::OpenSettings);
                }
            }
        }
    }

    fn frame(&mut self) {
        let Some(at) = self.next_frame else { return };
        if Instant::now() < at || !self.want_shown() {
            return;
        }
        let (Some(w), Some(geo)) = (&mut self.win, self.geo) else {
            return;
        };
        if !w.ready() {
            // The compositor hasn't shown the last frame (or the surface isn't configured):
            // try again shortly, without drawing.
            self.next_frame = Some(Instant::now() + Duration::from_millis(16));
            return;
        }
        let art = self.art.get_or_insert_with(Art::new);
        let hover = if self.drag.is_some() {
            None
        } else {
            self.hover.and_then(|(x, y)| geo.hit(x, y))
        };
        let labels = self.settings.labels;
        let fps = self.settings.fps;
        let now = now_ms();
        let cells = &self.cells;
        let drawn = w.draw(|pm, scale| art.paint(pm, scale, &geo, cells, hover, labels, fps, now));
        if let Err(e) = drawn {
            self.window_failed(format!("{e:#}"));
            return;
        }
        let fastest = self
            .cells
            .iter()
            .map(|c| Art::fps(c.state, fps))
            .max()
            .unwrap_or(fps)
            .max(1);
        self.next_frame = Some(Instant::now() + Duration::from_micros(1_000_000 / fastest as u64));
    }

    fn publish_status(&mut self) {
        if self.sent_status.as_ref() != Some(&self.status) {
            self.sent_status = Some(self.status.clone());
            let _ = self.out.send(Out::Status(self.status.clone()));
        }
    }
}

fn pollfd(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

/// A transcript arch-tracker may read: a .jsonl file in one of Claude Code's folders.
fn valid_transcript(p: &Path) -> bool {
    p.is_absolute()
        && p.extension().is_some_and(|e| e == "jsonl")
        && !p
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        && (crate::sources::claude::roots()
            .iter()
            .any(|r| p.starts_with(r))
            || std::env::var_os("CLAUDE_CONFIG_DIR").is_some_and(|d| p.starts_with(d)))
}

#[derive(Debug, PartialEq)]
enum Seen {
    /// You stopped the turn, or turned a permission down.
    Interrupt,
    /// Claude wrote a reply.
    Reply,
}

/// What a transcript line says, looking only at its kind (never its text beyond the marker
/// Claude Code writes for a stopped turn).
fn transcript_line(line: &[u8]) -> Option<Seen> {
    let s = std::str::from_utf8(line).ok()?;
    let interrupt =
        s.contains("\"interruptedMessageId\"") || s.contains("[Request interrupted by user");
    let reply = s.contains("\"type\":\"assistant\"");
    if !interrupt && !reply {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(s).ok()?;
    if v["isSidechain"] == true {
        return None;
    }
    match v["type"].as_str()? {
        "user" if interrupt => Some(Seen::Interrupt),
        "assistant" => Some(Seen::Reply),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_lines_tell_an_escape_from_a_reply() {
        let esc = br#"{"type":"user","isSidechain":false,"interruptedMessageId":"m1","message":{"content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}"#;
        assert_eq!(transcript_line(esc), Some(Seen::Interrupt));
        let old = br#"{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#;
        assert_eq!(transcript_line(old), Some(Seen::Interrupt));
        let reply = br#"{"type":"assistant","message":{"content":[{"type":"text","text":"ok"}]}}"#;
        assert_eq!(transcript_line(reply), Some(Seen::Reply));
        let side = br#"{"type":"assistant","isSidechain":true,"message":{}}"#;
        assert_eq!(transcript_line(side), None);
        let quoted =
            br#"{"type":"user","message":{"content":"tell me about \"type\":\"assistant\""}}"#;
        assert_eq!(transcript_line(quoted), None);
        assert_eq!(transcript_line(b"{\"type\":\"permission-mode\"}"), None);
        assert_eq!(transcript_line(b"garbage"), None);
    }

    #[test]
    fn only_claude_transcripts_are_read() {
        let home = crate::util::home();
        assert!(valid_transcript(
            &home.join(".claude/projects/-x/abc.jsonl")
        ));
        assert!(!valid_transcript(
            &home.join(".claude/projects/../secret.jsonl")
        ));
        assert!(!valid_transcript(Path::new("/etc/passwd")));
        assert!(!valid_transcript(Path::new("relative/x.jsonl")));
    }

    #[test]
    fn project_names_for_labels() {
        assert_eq!(
            project_name("/home/u/projects/arch-tracker/"),
            "arch-tracker"
        );
        assert_eq!(project_name(""), "");
        assert_eq!(project_name(&crate::util::home().to_string_lossy()), "~");
    }
}
