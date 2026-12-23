//! The Claude overlay: Clawd, always on top, showing what each Claude Code session is doing, and
//! the session state the agent notices use.
//!
//! Claude Code keeps the status of every session it runs in ~/.claude/sessions/<pid>.json:
//! "busy", "waiting" (with what for: a permission prompt, an answer, a dialog) or "idle", and it
//! removes the file when the session ends. The overlay watches that folder (inotify: nothing to
//! install, no cost while nothing changes) and reads only that status, the folder and the kind
//! of session; never anything a session says.
//!
//! The subagents a session sends out show as small Clawds below its own (agents.rs: the files
//! Claude Code keeps for each agent, watched the same way).
//!
//! One thread runs everything with a single poll(): the folder watches, the daemon's commands (an
//! eventfd wakes it), a pidfd per session (it ended) and the Wayland connection. Its only timers
//! are the next animation frame while Clawd is on screen, and an agent leaving it.

pub mod agents;
pub mod anim;
pub mod codex;
pub mod codex_log;
pub mod desktop;
pub mod draw;
pub mod ends;
pub mod font;
mod limit;
pub mod pairs;
pub mod pets;
pub mod pictures;
mod reel;
pub mod sessions;
pub mod window;

use crate::sources::terminal::procfs;
use draw::{Art, Cell, Composer, Geometry, Labels, Part};
use serde::{Deserialize, Serialize};
use sessions::{Record, Remembered, Session, State, Table};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use window::{Place, UiEvent, Window};

/// A turn that ends while its tab is in front celebrates this long, then sleeps if the tab is
/// still in front. Long enough to be noticed: a tab in front is not always the one you watch (a
/// second screen, another window beside it), and 2.5 s went by before anyone saw him.
const SEEN_DONE: Duration = Duration::from_secs(10);
/// How long without keyboard or mouse before the compositor says you paused (and, at the next
/// input, that you are back): it tells whether you used the computer after a turn finished. Once
/// per pause, never per key. Shorter than SEEN_DONE, so input during the celebration is always
/// known by its end.
pub const INPUT_PAUSE_MS: u32 = 5_000;
const _: () = assert!((INPUT_PAUSE_MS as u128) < SEEN_DONE.as_millis());
/// The longest the compositor's events wait for the next frame while the pointer is elsewhere
/// (how late a pointer coming onto Clawd can be noticed).
const BATCH_MAX: Duration = Duration::from_millis(350);
/// The list of sessions stays this long after the pointer leaves it (a move across a gap).
const LIST_LINGER: Duration = Duration::from_millis(350);
/// While the pointer is on the overlay, its events are read at most this often: a burst of
/// motion costs one wake-up, not one per event.
const POINTER_BATCH: Duration = Duration::from_millis(30);
/// What the whole app may use, as a share of one core: what the rest of the process uses plus
/// the overlay's thread aim at this, and beyond it frames are drawn further apart. It is
/// 0.01 % of the machine's processors together, less a fifth for what a window can overshoot;
/// never so little on a small machine that he can't move, nor more than 0.15 % of one core.
fn app_budget() -> f64 {
    static CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let n = *CORES.get_or_init(|| std::thread::available_parallelism().map_or(8, |n| n.get()));
    budget_for(n)
}

fn budget_for(cores: usize) -> f64 {
    (cores as f64 * 0.0001 * 0.8).clamp(0.0008, 0.0015)
}
/// The most the overlay's thread takes of that, however quiet the rest is.
const BUDGET: f64 = 0.0012;
/// What it keeps while the rest is busy (a report being made, say), so Clawd never stops.
const BUDGET_LEAST: f64 = 0.0002;
/// What went over the budget is saved again over this long.
const OWED_OVER: Duration = Duration::from_secs(20);
/// How far back the rest's use is averaged (its work comes in bursts).
const OTHERS_OVER: Duration = Duration::from_secs(30);
/// The slowest a picture's animation runs (or the frame rate in the settings, if that is lower).
pub const MIN_FPS: u32 = 10;
/// The fewest frames drawn a second while Clawd moves: below it he would look stopped, and it
/// would cost more, not less (further apart than BATCH_MAX, the compositor's answer to each
/// frame wakes the thread on its own).
const FLOOR_FPS: f64 = 3.0;
/// With so many of them moving that even those frames cost a sixth more than the budget, he
/// moves this seldom at the least.
const LEAST_FPS: f64 = 0.5;
const _: () = assert!(1000.0 / FLOOR_FPS < BATCH_MAX.as_millis() as f64);
/// Starting costs about half of what a minute may: for this long after it, he keeps to this much,
/// so that the first minute stays within the budget too.
const START_SAVES: Duration = Duration::from_secs(75);
/// How often the governor looks at what the thread used.
const BUDGET_WINDOW: Duration = Duration::from_secs(2);
const SLOW_WINDOW: Duration = Duration::from_secs(12);
/// A turn's end is looked at again this long after, for the usage limit's note.
const LIMIT_RECHECK: Duration = Duration::from_millis(600);
/// Clawd's height limits and the change per wheel notch, in pixels.
pub const SIZE_MIN: u32 = 24;
pub const SIZE_MAX: u32 = 256;
const SIZE_STEP: i32 = 4;
/// Codex opened a conversation: its terminal is looked for this long after (it may still be
/// starting), once for a burst.
const CODEX_SETTLE: Duration = Duration::from_millis(200);
/// How long a terminal opened for a Codex conversation takes to show it.
const CODEX_OPENS: Duration = Duration::from_millis(2500);
/// Codex's own words send the overlay looking for new terminals at most this often.
const CODEX_SCAN_EVERY: Duration = Duration::from_secs(2);
/// A Clawd who fell asleep, or finished, moves for this long; then he lies still.
const REST_IDLE_MS: i64 = 20_000;
const REST_DONE_MS: i64 = 90_000;
/// How often a label beside a still Clawd is brought up to date ("done 5m").
const REST_LABEL: Duration = Duration::from_secs(20);
/// How long a session whose file went away is not brought back from the process list (the
/// process takes a moment to exit).
const ENDED_GRACE: Duration = Duration::from_secs(10);
/// A session file larger than this is not Claude Code's.
const RECORD_MAX: u64 = 64 << 10;

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub stacked: bool,
    pub size: u32,
    pub labels: Labels,
    pub fps: u32,
    pub pictures: crate::config::Pictures,
    /// The Codex pet played for Codex sessions (its folder; empty: Clawd with Codex's mark).
    pub codex_pet: String,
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
            pictures: c.pictures.clone(),
            codex_pet: c.codex_pet.clone(),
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
    /// What the tracker knows of you and the screen: Clawd holds still while the screen is
    /// locked or you are away (`freeze`), and hides while a fullscreen window is in front.
    Quiet {
        freeze: bool,
        hide: bool,
    },
    /// Which desktop app is the window in front (and you are there): the Claude app, the ChatGPT
    /// app. Its finished sessions have been seen.
    AppsFront {
        claude: bool,
        chatgpt: bool,
    },
    /// Codex processes the tracker sees: (pid, busy).
    Codex(Vec<(u32, bool)>),
    /// Keyboard and mouse, from the idle source (None: it has nothing to say).
    Input(Option<Input>),
}

/// Keyboard and mouse as the compositor tells them: `active` false once INPUT_PAUSE_MS went by
/// without any (`at`: when it said so, ms), true again at the next input (`at`: that input).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Input {
    pub active: bool,
    pub at: i64,
}

impl Input {
    /// The latest moment you are known to have used the keyboard or mouse, as of `now` (ms).
    fn last(&self, now: i64) -> i64 {
        let pause = INPUT_PAUSE_MS as i64;
        if self.active {
            self.at.max(now - pause)
        } else {
            self.at - pause
        }
    }
}

/// What the idle source last said, and the overlay to tell (once it runs).
static INPUT: std::sync::Mutex<(Option<Input>, Option<Handle>)> =
    std::sync::Mutex::new((None, None));

/// The idle source's word on keyboard and mouse: straight to the overlay's thread, nothing in
/// between (it fires once per pause and once at the input after it).
pub fn input(i: Option<Input>) {
    let Ok(mut g) = INPUT.lock() else { return };
    g.0 = i;
    if let Some(h) = &g.1 {
        h.send(Cmd::Input(i));
    }
}

/// What the overlay tells the daemon.
#[derive(Debug)]
pub enum Out {
    /// Bring this session's tab forward.
    Jump(u32),
    /// Open this session (Claude Code's id for it) in the Claude app.
    OpenDesktop(String),
    /// Open this Codex conversation (its id) in the ChatGPT app.
    OpenCodex(String),
    /// Open a session that runs in the background in a terminal: Codex's conversation or Claude
    /// Code's job, and its folder.
    OpenBackground {
        codex: bool,
        id: String,
        cwd: String,
        /// The agents view that shows it, if known.
        view: Option<u32>,
    },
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
    /// The folders of Claude Code's session status being watched.
    pub watching: Vec<String>,
    /// Status changes read since the daemon started, when the last came, and how long it took
    /// from Claude Code writing it to the overlay reading it (ms).
    pub updates: u64,
    pub last_update_ms: i64,
    pub delay_ms: i64,
    /// Subagents at work across the sessions.
    pub agents: usize,
}

#[derive(Clone)]
pub struct Handle {
    tx: mpsc::Sender<Cmd>,
    /// None when no eventfd could be made: the thread then looks for commands 4 times a second.
    wake: Option<Arc<OwnedFd>>,
}

impl Handle {
    pub fn send(&self, cmd: Cmd) {
        if self.tx.send(cmd).is_ok()
            && let Some(wake) = &self.wake
        {
            let one: u64 = 1;
            // SAFETY: writes 8 bytes to an eventfd it owns.
            unsafe {
                libc::write(
                    wake.as_raw_fd(),
                    &one as *const u64 as *const libc::c_void,
                    8,
                )
            };
        }
    }
}

/// What is remembered across restarts: hidden with ×, where it was dragged, and what each session
/// showed (a "done" you haven't looked at stays done after a restart).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub place: Place,
    #[serde(default)]
    pub sessions: Vec<Remembered>,
}

pub fn saved_path() -> PathBuf {
    #[cfg(test)]
    if let Some(d) = scratch() {
        return d.join("overlay.json");
    }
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

#[cfg(test)]
thread_local! {
    /// A test's own folder, in place of the real data and Claude folders (set per test thread).
    static SCRATCH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn scratch() -> Option<PathBuf> {
    SCRATCH.with(|s| s.borrow().clone())
}

/// Where Claude Code keeps its sessions' status: $CLAUDE_CONFIG_DIR/sessions, ~/.claude/sessions
/// and $XDG_CONFIG_HOME/claude/sessions (those that exist).
pub fn session_dirs() -> Vec<PathBuf> {
    #[cfg(test)]
    if let Some(d) = scratch() {
        return vec![d.join("sessions")];
    }
    let mut dirs = vec![];
    if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(d).join("sessions"));
    }
    dirs.push(crate::util::home().join(".claude/sessions"));
    dirs.push(crate::util::xdg("XDG_CONFIG_HOME", ".config").join("claude/sessions"));
    dirs.dedup();
    dirs
}

/// Codex's folder (a test's own in tests).
fn codex_home() -> PathBuf {
    #[cfg(test)]
    if let Some(d) = scratch() {
        return d.join("codex");
    }
    codex::home()
}

/// What starting up needed is given back this long after.
const SETTLED: Duration = Duration::from_secs(25);

/// How often memory is given back while the list is open.
const LIST_TRIM: Duration = Duration::from_secs(4);
/// ... when more than this is in use.
const ROOM_FROM: u64 = 17 << 20;
/// The most that may be in use with the list drawn: room for it is made before.
const LIST_ROOM: u64 = 19 << 20;
/// What the list left is given back when more than this is in use.
const ROOM_AFTER: u64 = 31 << 19;

/// While frames are drawn: how often the memory in use is looked at, and from how much on some
/// is given back.
const RSS_LOOK: Duration = Duration::from_secs(3);

/// More than this is never kept in use while frames are drawn: looked at with each, given back at
/// once, though not more often than every CEILING_EVERY.
const CEILING: u64 = 32 << 19;
const CEILING_EVERY: Duration = Duration::from_millis(500);

/// How long the overlay waits before starting over after its n-th fault in ten minutes: 2 s, then
/// 10 s, 1 min, and 5 min from the fourth on.
fn restart_wait(n: usize) -> Duration {
    Duration::from_secs(match n {
        0 | 1 => 2,
        2 => 10,
        3 => 60,
        _ => 300,
    })
}

pub fn spawn(settings: Settings, out: UnboundedSender<Out>) -> Handle {
    let (tx, rx) = mpsc::channel();
    // SAFETY: eventfd returns a new descriptor or -1.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    let wake = if fd < 0 {
        tracing::error!(
            "overlay: no eventfd ({}); commands are looked for 4 times a second",
            std::io::Error::last_os_error()
        );
        None
    } else {
        // SAFETY: fd is a new descriptor of our own.
        Some(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }))
    };
    let h = Handle {
        tx,
        wake: wake.clone(),
    };
    // The idle source tells this overlay from now on (and what it said before it ran).
    if let Ok(mut g) = INPUT.lock() {
        g.1 = Some(h.clone());
        if g.0.is_some() {
            h.send(Cmd::Input(g.0));
        }
    }
    let _ = std::thread::Builder::new()
        .name("claude-overlay".into())
        .spawn(move || {
            let mut rt = Runtime::new(settings, out.clone());
            // A fault in drawing must not leave Clawd gone until the daemon restarts: he starts
            // over with the settings and what the tracker last said, waiting longer each time
            // it happens again soon (so a fault that repeats can't keep a core busy), but never
            // giving up.
            let mut faults: Vec<Instant> = Vec::new();
            loop {
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rt.run(&rx, wake.as_ref().map_or(-1, |w| w.as_raw_fd()))
                }));
                if run.is_ok() {
                    break;
                }
                let now = Instant::now();
                faults.retain(|t| now.duration_since(*t) < Duration::from_secs(600));
                faults.push(now);
                let wait = restart_wait(faults.len());
                tracing::error!(
                    "the overlay failed ({} time(s) in 10 minutes); it starts over in {} s",
                    faults.len(),
                    wait.as_secs()
                );
                std::thread::sleep(wait);
                rt = rt.restarted(out.clone());
            }
        });
    h
}

struct Runtime {
    settings: Settings,
    saved: Saved,
    /// What the sessions showed when the overlay last ran, until each is read again.
    was: HashMap<(u32, String), Remembered>,
    table: Table,
    agents: agents::Watcher,
    order: Vec<u32>,
    ends: ends::Ends,
    inotify: Option<OwnedFd>,
    /// Watched folders of session files: watch descriptor -> folder.
    dirs: HashMap<i32, PathBuf>,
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
    /// The process in front as the tracker said it (it may only be attached to that session).
    looking_at: Option<u32>,
    /// The Claude processes the tracker last listed (see Cmd::Running).
    running: Vec<(u32, bool, String)>,
    seen_at: HashMap<u32, Instant>,
    /// Keyboard and mouse, as the idle source last said (None: unknown, you count as there).
    input: Option<Input>,
    ended: HashMap<u32, Instant>,
    next_frame: Option<Instant>,
    /// Where the surface was last told to hang (the saved place kept on screen, or where a
    /// drag has Clawd now).
    shown_place: Option<Place>,
    /// Sessions whose transcript is looked at again for the usage limit, and when.
    limit_checks: HashMap<u32, Instant>,
    /// The list of sessions on hover (one Clawd for several sessions), and when it goes once
    /// the pointer has left.
    rows: Vec<Cell>,
    list_close_at: Option<Instant>,
    /// The order of the open list: it doesn't change under the pointer. And its first row on
    /// screen (the wheel scrolls it), its rows in all and how many of them want you.
    list_order: Vec<u32>,
    /// Sessions that ended while it is open, as they were.
    list_gone: HashMap<u32, Cell>,
    list_top: usize,
    list_size: (usize, usize),
    /// The frame on screen, redrawn only where pictures move.
    comp: Composer,
    /// His motion drawn ahead, while nothing else is on screen.
    /// (The last one is what plays, or played last; the others are kept to be played again.)
    reels: Vec<reel::Reel>,
    reel_ids: u32,
    /// Held still (locked, away) or hidden (a fullscreen window in front).
    frozen: bool,
    quiet_hide: bool,
    /// The Claude app is in front (its sessions count as looked at).
    desktop_front: bool,
    /// The ChatGPT app is in front (its Codex conversations count as looked at).
    chatgpt_front: bool,
    /// Codex's server (what its conversations do) and its terminal processes.
    codex: codex::Server,
    codex_procs: Vec<(u32, bool)>,
    /// The Codex conversation each terminal shows.
    pairs: pairs::Pairs,
    /// Codex's lock folder, and the logs of terminals that run their conversation themselves.
    logs: codex_log::Logs,
    /// The subagents of Codex sessions.
    codex_crews: HashMap<u32, agents::Crew>,
    /// Servers the ChatGPT app runs for itself, and the conversations in them.
    codex_apps: Vec<u32>,
    app_threads: HashMap<String, codex::Thread>,
    /// When to look for a new Codex terminal, and when that was last done.
    codex_look: Option<Instant>,
    /// Codex's server went away: until when its sessions wait for it.
    codex_left: Option<Instant>,
    codex_scanned: Option<Instant>,
    /// When memory no longer needed is given back.
    trim_at: Option<Instant>,
    /// It is the list that went.
    after_list: bool,
    /// When the memory in use was last looked at.
    rss_looked: Instant,
    /// When the ceiling last had memory given back.
    held: Instant,
    /// Nothing on screen moves.
    resting: bool,
    /// The screen's scale, as of the last frame.
    scale: f32,
    gov: Governor,
    /// What the button went down on, and its session: what a click opens.
    pressed: Option<(Part, Option<u32>)>,
    /// When pointer events were last handled (the next burst waits POINTER_BATCH).
    pointer_seen: Option<Instant>,
    out: UnboundedSender<Out>,
    /// The sessions as last sent out.
    sent: Option<Vec<Session>>,
    dirty: bool,
}

/// Keeps the overlay's thread under BUDGET of one core: what a frame costs is measured every
/// window, and frames are drawn no more often than the budget affords, evenly spaced. The
/// animation keeps its own time, so a slower rate shows fewer of its frames, not slower motion.
/// The full rate comes back as soon as it is cheap again. (Only of frames drawn as they come: the
/// list, subagents coming and going. Frames that are kept, see reel.rs, always come at the full
/// rate.)
struct Governor {
    /// What the whole app may use (app_budget).
    app: f64,
    since: Instant,
    cpu: Duration,
    /// The whole process's CPU time at `since`.
    process: Duration,
    /// The share of a core the rest of the process has been using.
    others: f64,
    /// CPU seconds the app is over its budget.
    over: f64,
    /// Frames drawn since `since`.
    frames: u32,
    /// The most frames a second the budget affords.
    rate: f64,
    /// Until when what starting cost is saved again.
    saves_until: Option<Instant>,
}

impl Governor {
    fn new() -> Governor {
        Governor {
            app: app_budget(),
            since: Instant::now(),
            cpu: crate::util::thread_cpu(),
            process: crate::util::process_cpu(),
            others: 0.0,
            over: 0.0,
            frames: 0,
            rate: f64::MAX,
            saves_until: None,
        }
    }

    /// For an overlay that has just started.
    fn starting() -> Governor {
        Governor {
            rate: 1.0,
            saves_until: Some(Instant::now() + START_SAVES),
            ..Governor::new()
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let wall = now.saturating_duration_since(self.since);
        // (Few frames a second: a longer window, for enough of them to tell.)
        if wall < BUDGET_WINDOW || (self.frames < 4 && self.rate < FLOOR_FPS && wall < SLOW_WINDOW)
        {
            return;
        }
        let (cpu, process) = (crate::util::thread_cpu(), crate::util::process_cpu());
        let used = cpu.saturating_sub(self.cpu);
        let rest = process.saturating_sub(self.process).saturating_sub(used);
        self.rest(rest, wall);
        self.owe(used + rest, wall);
        if wall > OWED_OVER && self.frames < 4 {
            // After a rest: not at the pace of whatever was before it.
            self.rate = self.rate.max(FLOOR_FPS);
        }
        self.judge(used);
        self.since = now;
        self.cpu = cpu;
        self.process = process;
    }

    /// Takes in what the rest of the process used over the last `wall`.
    fn rest(&mut self, used: Duration, wall: Duration) {
        let share = used.as_secs_f64() / wall.as_secs_f64().max(1e-3);
        let weight = (wall.as_secs_f64() / OTHERS_OVER.as_secs_f64()).min(1.0);
        self.others += (share - self.others) * weight;
    }

    /// Keeps what the whole app used beyond its budget, to be saved again over OWED_OVER.
    fn owe(&mut self, used: Duration, wall: Duration) {
        let over = used.as_secs_f64() - self.app * wall.as_secs_f64();
        self.over = (self.over + over).clamp(0.0, self.app * OWED_OVER.as_secs_f64());
    }

    /// The share of a core this thread may use now.
    fn budget(&self) -> f64 {
        if self.saves_until.is_some_and(|t| Instant::now() < t) {
            return BUDGET_LEAST;
        }
        let owed = self.over / OWED_OVER.as_secs_f64();
        (self.app - self.others - owed).clamp(BUDGET_LEAST, BUDGET)
    }

    /// Sets the rate from what the last window cost (`used` of CPU).
    fn judge(&mut self, used: Duration) {
        // A window with few frames says nothing about what one costs (it was mostly something
        // else): the rate stays.
        if self.frames >= 4 {
            let per_frame = used.as_secs_f64() / self.frames as f64;
            let affords = self.budget() / per_frame.max(1e-9);
            let affords = if affords >= FLOOR_FPS * 0.85 {
                affords.max(FLOOR_FPS)
            } else {
                affords.max(LEAST_FPS)
            };
            // Slower at once; faster only when clearly cheaper, so the rate does not wander.
            if affords < self.rate || affords > self.rate * 1.15 {
                self.rate = affords;
            }
        }
        self.frames = 0;
    }

    /// How long to wait for the next frame of an animation of `want` frames a second.
    fn wait(&self, want: u32) -> Duration {
        Duration::from_secs_f64(1.0 / self.rate.min(want.max(1) as f64))
    }
}

/// How long a Clawd moves for what he shows, before he lies still (None: for as long as it lasts).
fn moves_for(state: State) -> Option<i64> {
    match state {
        State::Idle => Some(REST_IDLE_MS),
        State::Done => Some(REST_DONE_MS),
        _ => None,
    }
}

/// Whether nothing of a cell moves any more.
fn rests(c: &Cell, now: i64) -> bool {
    c.minis.is_empty() && moves_for(c.state).is_some_and(|ms| now - c.since >= ms)
}

/// A stack is drawn in no more pixels than this: each takes 12 bytes (the frame, and the two
/// copies the compositor reads in turn).
const STACK_PX: f32 = 480_000.0;

/// Leaves of a stack what a screen `height` high, and STACK_PX, have room for (the least wanted
/// go first: the last in `ranked`). How many it left out.
fn fit_stack(cells: &mut Vec<Cell>, ranked: &[u32], size: u32, height: i32, scale: f32) -> usize {
    let all = cells.len();
    let fits = |cells: &[Cell]| {
        let minis: Vec<usize> = cells.iter().map(|c| c.minis.len()).collect();
        let (w, h) = Geometry::new(size, &minis, Labels::Never, false, false).size();
        let px = w as f32 * h as f32 * scale * scale;
        h as f32 <= height as f32 * 0.92 && px <= STACK_PX
    };
    for pid in ranked.iter().rev() {
        if cells.len() <= 1 || fits(cells) {
            break;
        }
        cells.retain(|c| c.pid != *pid);
    }
    all - cells.len()
}

fn now_ms() -> i64 {
    crate::util::now_ms()
}

/// Fields of /proc/<pid>/stat after the command name.
fn stat_fields(pid: u32) -> Option<Vec<String>> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = s.rfind(')')?;
    Some(
        s[close + 1..]
            .split_whitespace()
            .map(str::to_string)
            .collect(),
    )
}

/// A Claude process run in a terminal (has a tty; not `claude -p`): for processes without a
/// status file. The arguments are only looked at, never kept.
fn interactive_claude(pid: u32) -> bool {
    let tty: i64 = stat_fields(pid)
        .and_then(|f| f.get(4)?.parse().ok())
        .unwrap_or(0);
    if tty == 0 {
        return false;
    }
    let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    // Claude Code's own helpers, and its views of sessions that run elsewhere.
    let not_one = args.split(|b| *b == 0).nth(1).is_some_and(|a| {
        matches!(
            a,
            b"agents" | b"attach" | b"logs" | b"daemon" | b"bg-spare" | b"bg-pty-host"
        )
    });
    !not_one
        && !args
            .split(|b| *b == 0)
            .any(|a| a == b"-p" || a == b"--print")
}

/// The key of a ChatGPT app conversation among the sessions: from its id, above any pid (Linux's
/// largest is 2^22), so it never meets a process.
fn app_key(thread: &str) -> u32 {
    let mut h: u32 = 0x811c9dc5;
    for b in thread.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x01000193);
    }
    0x8000_0000 | (h & 0x7fff_ffff)
}

/// Whether an agent's process only shows sessions that run elsewhere ("codex agents", "claude
/// attach"): it has no turns of its own to tell about.
pub fn only_shows(pid: u32) -> bool {
    let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    shows_others(&args)
}

/// Claude Code's background job a terminal shows ("claude attach <id>"): only its id is taken.
pub fn attached_job(pid: u32) -> Option<String> {
    let args = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut args = args.split(|b| *b == 0);
    let program = args.next()?.rsplit(|b| *b == b'/').next()?;
    (program == b"claude" && args.next()? == b"attach").then_some(())?;
    let id = args.find(|a| !a.starts_with(b"-"))?;
    Some(String::from_utf8_lossy(id).into_owned())
}

/// Whether Claude Code's agents view (what `claude` opens as, if so set) shows one of its sessions
/// now: it then has a second connection to Claude Code's own server.
pub fn view_shows_one(pid: u32) -> bool {
    let mut own: Vec<u64> = vec![];
    for f in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Ok(to) = std::fs::read_link(f.path())
            && let Some(n) =
                (to.to_str()).and_then(|t| t.strip_prefix("socket:[")?.strip_suffix(']'))
            && let Ok(n) = n.parse()
        {
            own.push(n);
        }
    }
    own.len() > 1
        && std::fs::read_to_string("/proc/net/unix").is_ok_and(|t| connected(&t, &own) > 1)
}

fn is_claude(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.starts_with("claude"))
}

/// How many of these sockets are connected, by /proc/net/unix (state 03, then the inode).
fn connected(table: &str, own: &[u64]) -> usize {
    (table.lines())
        .filter(|l| {
            let mut f = l.split_ascii_whitespace().skip(5);
            f.next() == Some("03")
                && f.next()
                    .and_then(|i| i.parse().ok())
                    .is_some_and(|i| own.contains(&i))
        })
        .count()
}

/// The name of a background session of Claude Code's that some terminal shows now.
pub fn watched_name(job: &str) -> Option<String> {
    session_dirs()
        .iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| file_pid(n).is_some())
        })
        .filter_map(|e| read_record(&e.path()))
        .find(|r| r.job_id.as_deref() == Some(job) && record_alive(r))
        .filter(|r| !r.unwatched)?
        .name
        .filter(|n| !n.is_empty())
}

/// Whether a Claude process is a session with a status of its own.
pub fn has_record(pid: u32) -> bool {
    session_dirs()
        .iter()
        .any(|d| d.join(format!("{pid}.json")).exists())
}

fn shows_others(args: &[u8]) -> bool {
    let mut args = args.split(|b| *b == 0);
    let program = args.next().unwrap_or_default();
    let program = program.rsplit(|b| *b == b'/').next().unwrap_or_default();
    match program {
        b"claude" => args
            .next()
            .is_some_and(|a| matches!(a, b"agents" | b"attach" | b"logs")),
        b"codex" => args.any(|a| a == b"agents"),
        _ => false,
    }
}

/// A Codex process in a terminal: its interface, not its server or a one-off run. The arguments
/// are only looked at, never kept.
fn interactive_codex(pid: u32) -> bool {
    let tty: i64 = stat_fields(pid)
        .and_then(|f| f.get(4)?.parse().ok())
        .unwrap_or(0);
    if tty == 0 {
        return false;
    }
    let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    !args.split(|b| *b == 0).any(|a| {
        matches!(
            a,
            b"app-server"
                | b"exec"
                | b"e"
                | b"mcp-server"
                | b"login"
                | b"logout"
                | b"proto"
                | b"agents"
                | b"review"
                | b"update"
                | b"cloud"
                | b"mcp"
        )
    })
}

/// Codex's terminals: the outermost process of each.
fn codex_terminals(procs: &[procfs::Stat]) -> Vec<u32> {
    let is = |s: &procfs::Stat| s.comm.starts_with("codex") && s.tty_nr != 0;
    procs
        .iter()
        .filter(|s| is(s) && !procs.iter().any(|p| p.pid == s.ppid && is(p)))
        .map(|s| s.pid)
        .filter(|p| interactive_codex(*p))
        .collect()
}

/// The Codex a process runs: itself, or the program it started (npm's Codex is a node that
/// starts it, and the locks and logs are the program's).
pub fn codex_itself(pid: u32) -> u32 {
    let codex = |p: u32| procfs::stat(p).is_some_and(|s| s.comm.starts_with("codex"));
    if procfs::stat(pid).is_none_or(|s| !matches!(s.comm.as_str(), "node" | "MainThread" | "bun")) {
        return pid;
    }
    (procfs::started(pid).into_iter().find(|p| codex(*p))).unwrap_or(pid)
}

/// The Codex servers programs run for themselves (the ChatGPT app), not the shared one: they
/// listen to nobody else. Arguments are only looked at.
fn codex_private_servers(procs: &[procfs::Stat]) -> Vec<u32> {
    procs
        .iter()
        .filter(|s| s.comm.starts_with("codex") && s.tty_nr == 0)
        .filter(|s| {
            let args = procfs::cmdline(s.pid);
            args.iter().any(|a| a == "app-server")
                && !args
                    .iter()
                    .any(|a| a == "daemon" || a == "proxy" || a.starts_with("--listen"))
        })
        .map(|s| s.pid)
        .collect()
}

/// What tells which conversation a Codex terminal shows: where and when it started, when you last
/// typed into it, and whether it goes on with an earlier one (its arguments are only looked at).
fn codex_tui(pid: u32, busy: bool, now: i64) -> Option<pairs::Tui> {
    let s = procfs::stat(pid)?;
    let input = procfs::pts_path(s.tty_nr)
        .and_then(|p| std::fs::metadata(p).ok()?.accessed().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64);
    let args = procfs::cmdline(pid);
    Some(pairs::Tui {
        pid,
        cwd: procfs::cwd(pid)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        start: procfs::start_ms(pid, now)?,
        input,
        // (A fork begins a conversation of its own.)
        resumes: args.iter().any(|a| a == "resume"),
        wants: args
            .iter()
            .skip_while(|a| *a != "resume")
            .find(|a| pairs::born(a).is_some())
            .cloned(),
        busy,
    })
}

/// Whether the process the record names is alive and is the one that wrote it (a pid can be
/// reused after a crash left the file behind).
fn record_alive(r: &Record) -> bool {
    let Some(f) = stat_fields(r.pid) else {
        return false;
    };
    match &r.proc_start {
        Some(start) => f.get(19).map(String::as_str) == Some(start.as_str()),
        None => true,
    }
}

/// One variable from a process's environment, read and forgotten.
pub fn env_of(pid: u32, name: &str) -> Option<String> {
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let want = format!("{name}=");
    env.split(|b| *b == 0)
        .find(|kv| kv.starts_with(want.as_bytes()))
        .map(|kv| String::from_utf8_lossy(&kv[want.len()..]).into_owned())
}

/// The watched folders as the status names them: the usual ones home-abbreviated, those only a
/// session's own CLAUDE_CONFIG_DIR named counted, not spelled out (the status carries nothing
/// read from another process's environment).
fn watching_list<'a>(dirs: impl Iterator<Item = &'a PathBuf>) -> Vec<String> {
    let usual = session_dirs();
    let (mut named, mut others) = (vec![], 0);
    for d in dirs {
        if usual.contains(d) {
            named.push(crate::util::abbreviate_home(d));
        } else {
            others += 1;
        }
    }
    named.sort();
    match others {
        0 => {}
        1 => named.push("1 folder a session's CLAUDE_CONFIG_DIR names".into()),
        n => named.push(format!("{n} folders sessions' CLAUDE_CONFIG_DIR name")),
    }
    named
}

/// The pid a session file is named for ("1234.json").
fn file_pid(name: &str) -> Option<u32> {
    let pid = name.strip_suffix(".json")?;
    (!pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())).then(|| pid.parse().ok())?
}

/// Reads a session file; None when it isn't one (yet: a file being written reads again when
/// the write ends).
fn read_record(path: &Path) -> Option<Record> {
    let f = crate::sources::claude::open_read_only(path).ok()?;
    if f.metadata().ok()?.len() > RECORD_MAX {
        return None;
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::Read::take(f, RECORD_MAX), &mut text).ok()?;
    let r: Record = serde_json::from_str(&text).ok()?;
    let named = path.file_name().and_then(|n| n.to_str()).and_then(file_pid);
    (named == Some(r.pid)).then_some(r)
}

/// Reads what an inotify descriptor has: (watch, mask, name) for each event.
pub(crate) fn read_inotify(fd: RawFd) -> Vec<(i32, u32, String)> {
    let mut out = vec![];
    let mut buf = [0u8; 8192];
    loop {
        // SAFETY: reads inotify events into a buffer we own.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
        let mut i = 0usize;
        while i + 16 <= n as usize {
            let wd = i32::from_ne_bytes(buf[i..i + 4].try_into().unwrap_or_default());
            let mask = u32::from_ne_bytes(buf[i + 4..i + 8].try_into().unwrap_or_default());
            let len =
                u32::from_ne_bytes(buf[i + 12..i + 16].try_into().unwrap_or_default()) as usize;
            let end = (i + 16 + len).min(n as usize);
            let name = std::str::from_utf8(&buf[i + 16..end])
                .unwrap_or("")
                .trim_end_matches('\0')
                .to_string();
            out.push((wd, mask, name));
            i += 16 + len;
        }
    }
    out
}

/// The projects folder of the Claude config a session file belongs to (<config>/sessions/x.json).
fn projects_of(session_file: &Path) -> Option<PathBuf> {
    Some(session_file.parent()?.parent()?.join("projects"))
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
    /// A new start after a fault, keeping the settings and what the tracker last said (it only
    /// says again when something changes).
    fn restarted(self, out: UnboundedSender<Out>) -> Runtime {
        let settings = self.settings.clone();
        let kept = (
            self.frozen,
            self.quiet_hide,
            self.desktop_front,
            self.chatgpt_front,
        );
        let (looking, running, codex, input) = (
            self.looking_at,
            self.running.clone(),
            self.codex_procs.clone(),
            self.input,
        );
        drop(self);
        let mut rt = Runtime::new(settings, out);
        (rt.frozen, rt.quiet_hide, rt.desktop_front, rt.chatgpt_front) = kept;
        rt.table.desktop_front = rt.desktop_front;
        rt.input = input;
        // The lists are taken in again as commands: the sessions they show are made from them.
        rt.command(Cmd::Looking(looking));
        rt.command(Cmd::Running(running));
        rt.command(Cmd::Codex(codex));
        rt
    }

    fn new(settings: Settings, out: UnboundedSender<Out>) -> Runtime {
        // SAFETY: inotify_init1 returns a new descriptor or -1.
        let ino = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        let mut rt = Runtime {
            status: Status {
                enabled: settings.enabled,
                ..Default::default()
            },
            settings,
            saved: Saved::default(),
            was: HashMap::new(),
            table: Table::default(),
            agents: agents::Watcher::new(),
            order: vec![],
            ends: ends::Ends::new(),
            inotify: (ino >= 0).then(|| unsafe { OwnedFd::from_raw_fd(ino) }),
            dirs: HashMap::new(),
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
            looking_at: None,
            running: vec![],
            seen_at: HashMap::new(),
            input: None,
            ended: HashMap::new(),
            next_frame: None,
            shown_place: None,
            limit_checks: HashMap::new(),
            rows: vec![],
            list_close_at: None,
            list_order: vec![],
            list_gone: HashMap::new(),
            pressed: None,
            list_top: 0,
            list_size: (0, 0),
            comp: Composer::default(),
            reels: vec![],
            reel_ids: 0,
            frozen: false,
            quiet_hide: false,
            desktop_front: false,
            chatgpt_front: false,
            codex: codex::Server::new(),
            codex_procs: vec![],
            pairs: pairs::Pairs::default(),
            logs: codex_log::Logs::new(codex_home()),
            codex_crews: HashMap::new(),
            codex_apps: vec![],
            app_threads: HashMap::new(),
            codex_look: Some(Instant::now()),
            codex_left: None,
            codex_scanned: None,
            after_list: false,
            trim_at: Some(Instant::now() + SETTLED),
            rss_looked: Instant::now(),
            held: Instant::now(),
            resting: false,
            scale: 1.0,
            gov: Governor::starting(),
            pointer_seen: None,
            out,
            sent: None,
            dirty: true,
        };
        rt.saved = load_saved();
        rt.was = rt
            .saved
            .sessions
            .iter()
            .map(|r| ((r.pid, r.session.clone()), r.clone()))
            .collect();
        rt.status.hidden = rt.saved.hidden;
        for d in session_dirs() {
            rt.watch_dir(d);
        }
        rt
    }

    fn run(&mut self, rx: &mpsc::Receiver<Cmd>, wake: RawFd) {
        loop {
            self.ensure_window();
            if let Some(w) = &mut self.win
                && let Err(e) = w.flush()
            {
                self.window_failed(format!("{e:#}"));
            }
            // While Clawd moves, what the compositor says about a frame (its buffer is free, it
            // was shown) is read with the next frame instead of each waking the thread, and a
            // burst of pointer motion is read at once (see read_after). A frame that is due
            // while the last one isn't shown yet (a locked screen) waits for the compositor
            // alone, with no timer at all.
            let batch = self.read_after(Instant::now()).is_some();
            let mut fds: Vec<libc::pollfd> = vec![pollfd(wake)];
            fds.push(pollfd(self.inotify.as_ref().map_or(-1, |f| f.as_raw_fd())));
            fds.push(pollfd(match &self.win {
                Some(w) if !batch => w.fd(),
                _ => -1,
            }));
            fds.push(pollfd(self.agents.fd()));
            let (cfd, cwrite) = self.codex.fd();
            let mut cpoll = pollfd(cfd);
            if cwrite {
                cpoll.events |= libc::POLLOUT;
            }
            fds.push(cpoll);
            fds.push(pollfd(self.logs.fd()));
            fds.push(pollfd(self.ends.fd()));
            let timeout = match self.timeout() {
                t if wake >= 0 => t,
                t if t < 0 => 250,
                t => t.min(250),
            };
            let timeout = if wake >= 0 {
                self.glide(&mut fds, timeout)
            } else {
                timeout
            };
            // SAFETY: fds is a valid array of pollfd for its length.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                std::thread::sleep(Duration::from_millis(100));
            }
            let ready =
                |i: usize| fds[i].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0;
            if ready(0) || wake < 0 {
                let mut buf = [0u8; 8];
                if wake >= 0 {
                    // SAFETY: reads the eventfd counter into an 8-byte buffer.
                    unsafe { libc::read(wake, buf.as_mut_ptr() as *mut libc::c_void, 8) };
                }
                loop {
                    match rx.try_recv() {
                        Ok(cmd) => self.command(cmd),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => return,
                    }
                }
            }
            if ready(1) {
                self.dir_events();
            }
            if ready(3) && self.agents.events(now_ms()) {
                self.dirty = true;
            }
            // Codex's server: what it said, or the next try to reach it.
            let codex_due = self.codex.retry_at().is_some_and(|t| Instant::now() >= t);
            let mut codex_news = (ready(4) || fds[4].revents & libc::POLLOUT != 0 || codex_due)
                && self.codex.poll(Instant::now());
            if codex_news && self.codex.just_left() && !self.codex.connected() {
                // Its sessions wait a moment for it to come back.
                self.codex_left = Some(Instant::now() + codex::LEFT);
            }
            // Codex's lock folder and its terminals' own logs.
            if ready(5) {
                let heard = self.logs.events(now_ms());
                if heard.opened && self.codex_look.is_none() {
                    self.codex_look = Some(Instant::now() + CODEX_SETTLE);
                }
                codex_news |= heard.changed;
            }
            if self.logs.look_at().is_some_and(|t| t <= Instant::now()) {
                codex_news |= self.logs.due();
            }
            if self.codex_left.is_some_and(|t| t <= Instant::now()) {
                self.codex_left = None;
                self.codex_look = Some(Instant::now());
            }
            if self.codex_look.is_some_and(|t| t <= Instant::now()) {
                self.codex_look = None;
                self.find_codex();
                self.look_into_codex(now_ms());
                self.codex.soon();
                codex_news = true;
            }
            if codex_news {
                self.sync_codex();
            }
            if self.trim_at.is_some_and(|t| t <= Instant::now()) {
                if self.resting
                    && let (Some(w), Some(a)) = (&mut self.win, &mut self.art)
                {
                    // He lies still: neither the next buffers nor the loops played are needed.
                    w.drop_free_buffers();
                    for r in self.reels.drain(..) {
                        w.drop_sheet(r.id);
                    }
                    a.trim();
                }
                if self.rows.is_empty() {
                    // (After the list, only if there is much: see layout.)
                    let much = crate::util::process_rss().is_none_or(|b| b > ROOM_AFTER);
                    if !std::mem::take(&mut self.after_list) || much {
                        self.trim();
                    }
                } else {
                    crate::util::make_room(ROOM_FROM);
                }
                // Again now and then while the list is open: it is when the most is in use.
                self.trim_at =
                    (!self.rows.is_empty() && !self.frozen).then(|| Instant::now() + LIST_TRIM);
            }
            if ready(6) {
                for p in self.ends.ended() {
                    self.end(p);
                }
            }
            if self.agents.prune(now_ms()) {
                self.dirty = true;
            }
            for c in self.codex_crews.values_mut() {
                self.dirty |= c.prune(now_ms());
            }
            self.limits();
            if self.list_close_at.is_some_and(|t| Instant::now() >= t) {
                self.list_close_at = None;
                self.dirty = true;
            }
            if (ready(2) || batch)
                && let Some(w) = &mut self.win
                && let Err(e) = w.read()
            {
                self.window_failed(format!("{e:#}"));
            }
            self.ui_events();
            self.check_seen();
            self.gov.tick();
            if self.dirty {
                self.dirty = false;
                let sessions: Vec<Session> = self
                    .table
                    .sessions
                    .values()
                    .map(|s| {
                        let mut s = s.clone();
                        s.agents = self.crew(s.pid).map_or(0, |c| c.working());
                        s
                    })
                    .collect();
                if self.sent.as_ref() != Some(&sessions) {
                    self.sent = Some(sessions.clone());
                    let _ = self.out.send(Out::Sessions(sessions));
                }
                self.status.agents = self.agents.working()
                    + self
                        .codex_crews
                        .values()
                        .map(|c| c.working())
                        .sum::<usize>();
                self.remember();
                self.ensure_window();
                self.layout();
            }
            self.frame();
            self.publish_status();
        }
    }

    fn timeout(&self) -> i32 {
        // Changes not yet shown (the first scan, say): handle them before waiting.
        if self.dirty {
            return 0;
        }
        let now = Instant::now();
        // Rounded up: a deadline less than a millisecond away must not make poll() return at
        // once (it would spin until the deadline passes).
        self.deadline(true).map_or(-1, |d| {
            d.saturating_duration_since(now)
                .as_micros()
                .div_ceil(1000)
                .min(60_000) as i32
        })
    }

    /// While frames drawn ahead are all there is to do, they are shown from here: looking after
    /// everything else at each of them would cost several times what the frame does. Returns
    /// once anything else happens or is due, with how long to wait for it (0: look now).
    fn glide(&mut self, fds: &mut [libc::pollfd], timeout: i32) -> i32 {
        let due = |r: &reel::Reel, at: Option<Instant>| at.is_some() && r.due == at;
        if self.dirty || !self.reels.last().is_some_and(|r| due(r, self.next_frame)) {
            return timeout;
        }
        let other = self.deadline(false);
        let (Some(w), Some(r)) = (&mut self.win, self.reels.last_mut()) else {
            return timeout;
        };
        if !w.ready() || !w.shows_sheet(r.id) {
            return timeout;
        }
        // (The compositor has nothing to say about these frames: anything it says is news.)
        fds[2].fd = w.fd();
        while let Some(at) = self.next_frame {
            let now = Instant::now();
            if other.is_some_and(|d| now >= d) {
                return 0;
            }
            let wait = other
                .map_or(at, |d| at.min(d))
                .saturating_duration_since(now);
            let ms = wait.as_micros().div_ceil(1000) as i32;
            // SAFETY: fds is a valid array of pollfd for its length.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
            if n != 0 || Instant::now() < at {
                return 0;
            }
            let now = now_ms();
            let (turn, wait) = r.turn(now);
            let mut sent = true;
            if let Some(t) = turn {
                if !w.turn_cell(r.id, t.cell, t.dirty) {
                    w.show_cell(r.id, t.cell, t.dirty);
                    sent = w.flush().is_ok();
                }
                self.gov.frames += 1;
            }
            self.next_frame = Some(Instant::now() + Duration::from_millis(wait));
            r.due = self.next_frame;
            if !sent {
                return 0;
            }
            if self.rss_looked.elapsed() > RSS_LOOK {
                self.rss_looked = Instant::now();
                crate::util::keep_small();
            }
        }
        0
    }

    /// When something is due (the next frame too, or only the rest).
    fn deadline(&self, frames: bool) -> Option<Instant> {
        let now = Instant::now();
        let mut t: Option<Instant> = None;
        // A frame that is due waits for the compositor to show the last one (its event wakes
        // the loop), not for a timer.
        // Nothing shown (no window, or hidden): no frame is due, whatever next_frame says.
        let frame = self
            .next_frame
            .filter(|_| frames && self.status.shown && !self.stalled(now));
        let gone = self
            .agents
            .next_gone()
            .into_iter()
            .chain(self.codex_crews.values().filter_map(|c| c.next_gone()))
            .min()
            .map(|at| now + Duration::from_millis((at - now_ms()).clamp(0, 60_000) as u64));
        let limit_end = self
            .table
            .next_limit_end()
            .map(|at| now + Duration::from_millis((at - now_ms()).clamp(0, 3_600_000) as u64));
        for d in [
            frame,
            // (Without frames the compositor is listened to all along: see glide.)
            self.read_after(now).filter(|_| frames),
            self.codex.retry_at(),
            self.codex_look,
            self.codex_left,
            self.trim_at,
            self.logs.look_at(),
            self.list_close_at,
            limit_end,
            self.limit_checks.values().min().copied(),
            // A window to try again only matters while Clawd should show (else it would spin).
            self.retry_at.filter(|_| self.want_shown()),
            self.seen_at.values().min().copied(),
            gone,
        ]
        .into_iter()
        .flatten()
        {
            t = Some(t.map_or(d, |x: Instant| x.min(d)));
        }
        t
    }

    /// Due looks at transcripts for the usage limit, and limits that have reset.
    fn limits(&mut self) {
        let now = now_ms();
        let due: Vec<u32> = self
            .limit_checks
            .iter()
            .filter(|(_, at)| **at <= Instant::now())
            .map(|(p, _)| *p)
            .collect();
        for pid in due {
            self.limit_checks.remove(&pid);
            if self
                .table
                .sessions
                .get(&pid)
                .is_some_and(|s| matches!(s.state, State::Done | State::Idle))
                && self.check_limit(pid, now)
            {
                self.dirty = true;
            }
        }
        if self.table.limits_over(now) {
            self.dirty = true;
            // Conversations without a terminal aren't shown asleep.
            let all: Vec<u32> = self.table.sessions.keys().copied().collect();
            for pid in all {
                self.drop_seen_app(pid);
            }
        }
    }

    /// A frame is due but the compositor hasn't shown the last one (or configured the surface).
    fn stalled(&self, now: Instant) -> bool {
        self.next_frame.is_some_and(|t| t <= now) && self.win.as_ref().is_some_and(|w| !w.ready())
    }

    /// Until when the compositor's events may wait unread (see run): for the next frame while
    /// Clawd moves and the pointer is elsewhere; after a burst of pointer events, POINTER_BATCH.
    fn read_after(&self, now: Instant) -> Option<Instant> {
        self.win.as_ref()?;
        if !self.status.shown || self.stalled(now) {
            return None;
        }
        if self.hover.is_some() || self.drag.is_some() {
            return self
                .pointer_seen
                .map(|t| t + POINTER_BATCH)
                .filter(|t| *t > now);
        }
        self.next_frame.filter(|t| *t <= now + BATCH_MAX)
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
                    if let Some(a) = &mut self.art {
                        a.set_pictures(&s.pictures);
                        a.set_pet(&s.codex_pet);
                    }
                    self.settings = s;
                    self.status.enabled = self.settings.enabled;
                    if !self.settings.enabled {
                        self.win = None;
                        self.art = None;
                        self.status.shown = false;
                        self.next_frame = None;
                        self.hover = None;
                        self.drag = None;
                        self.comp.clear();
                        self.no_list();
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
                self.looking_at = pid;
                self.look();
            }
            Cmd::Quiet { freeze, hide } => {
                if freeze != self.frozen {
                    self.frozen = freeze;
                    if !freeze && !self.rows.is_empty() {
                        self.trim_at = Some(Instant::now() + LIST_TRIM);
                    }
                    // Moving again: from now on, if Clawd is shown to move.
                    if !freeze && self.status.shown {
                        self.next_frame = Some(Instant::now());
                    }
                }
                if hide != self.quiet_hide {
                    self.quiet_hide = hide;
                    self.dirty = true;
                }
            }
            Cmd::AppsFront { claude, chatgpt } => {
                // An app coming to the front: its finished sessions, a moment to see them, then
                // they sleep (a ChatGPT app conversation then leaves Clawd).
                let came = |was: bool, is: bool| is && !was;
                let (claude_came, chatgpt_came) = (
                    came(self.desktop_front, claude),
                    came(self.chatgpt_front, chatgpt),
                );
                self.desktop_front = claude;
                self.table.desktop_front = claude;
                self.chatgpt_front = chatgpt;
                let due = Instant::now() + SEEN_DONE;
                for s in self.table.sessions.values() {
                    let came = if s.codex { chatgpt_came } else { claude_came };
                    if s.desktop && came && s.over() {
                        self.seen_at.insert(s.pid, due);
                    }
                }
            }
            Cmd::Input(i) => {
                // From no word at all (the idle source starting again after a compositor restart)
                // counts as coming back too.
                let back = i.is_some_and(|i| i.active) && self.input.is_none_or(|w| !w.active);
                self.input = i;
                // Back at the keyboard or mouse after a pause: finished turns in front of you
                // show from now (you may not have seen them yet), then sleep.
                if back {
                    let due = Instant::now() + SEEN_DONE;
                    let front: Vec<u32> = self
                        .table
                        .sessions
                        .values()
                        .filter(|s| s.over() && self.in_front(s))
                        .map(|s| s.pid)
                        .collect();
                    for pid in front {
                        self.seen_at.insert(pid, due);
                    }
                }
            }
            Cmd::Codex(list) => {
                // One it hasn't seen yet (its looks are seconds apart) stays while it runs.
                let mut list = list;
                for l in &mut list {
                    l.0 = codex_itself(l.0);
                }
                for (pid, busy) in &self.codex_procs {
                    if !list.iter().any(|(p, _)| p == pid)
                        && codex_itself(*pid) == *pid
                        && interactive_codex(*pid)
                    {
                        list.push((*pid, *busy));
                    }
                }
                list.sort_unstable();
                list.dedup_by_key(|l| l.0);
                let same = list
                    .iter()
                    .map(|l| l.0)
                    .eq(self.codex_procs.iter().map(|l| l.0));
                if same && self.logs.has_locks() && self.codex.settled() {
                    // Only busier or quieter, and Codex itself says what each does.
                    self.codex_procs = list;
                } else if list != self.codex_procs {
                    self.codex_procs = list;
                    // A process started, stopped or began or ended work: what its conversation
                    // does is asked again (answers come in as they arrive).
                    // A Codex process may have just started its server: tried now, not in minutes.
                    self.codex.soon();
                    self.codex.relook();
                    self.look_into_codex(now_ms());
                    self.sync_codex();
                }
            }
            Cmd::Running(list) => {
                self.running = list.clone();
                // Folders that didn't exist at start, and a session's own CLAUDE_CONFIG_DIR.
                let mut dirs = session_dirs();
                for (pid, _, _) in &list {
                    // A session already followed was found by its own file: its folder is watched.
                    if !self.table.sessions.contains_key(pid)
                        && let Some(d) = env_of(*pid, "CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty())
                    {
                        dirs.push(PathBuf::from(d).join("sessions"));
                    }
                }
                for d in dirs {
                    self.watch_dir(d);
                }
                // Claude processes without a status file: shown asleep.
                let now = now_ms();
                self.ended.retain(|_, t| t.elapsed() < ENDED_GRACE);
                for (pid, _busy, cwd) in list {
                    if self.ended.contains_key(&pid)
                        || self.table.sessions.contains_key(&pid)
                        || !interactive_claude(pid)
                    {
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

    /// Watches a folder of session files (once) and reads what is in it.
    fn watch_dir(&mut self, dir: PathBuf) {
        if self.dirs.values().any(|d| *d == dir) || !dir.is_dir() {
            return;
        }
        let Some(ino) = &self.inotify else { return };
        let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
            return;
        };
        let mask = libc::IN_CLOSE_WRITE
            | libc::IN_MOVED_TO
            | libc::IN_CREATE
            | libc::IN_MODIFY
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM;
        // SAFETY: adds a watch on a folder to our own inotify instance.
        let wd = unsafe { libc::inotify_add_watch(ino.as_raw_fd(), c.as_ptr(), mask) };
        if wd < 0 {
            return;
        }
        self.dirs.insert(wd, dir.clone());
        self.status.watching = watching_list(self.dirs.values());
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if let Some(name) = e.file_name().to_str()
                    && file_pid(name).is_some()
                {
                    self.read_file(&e.path(), false);
                }
            }
        }
    }

    fn dir_events(&mut self) {
        let Some(ino) = &self.inotify else { return };
        let mut changed: Vec<(PathBuf, bool)> = vec![];
        let mut lost = false;
        for (wd, mask, name) in read_inotify(ino.as_raw_fd()) {
            if mask & libc::IN_Q_OVERFLOW != 0 {
                // Events were lost: every session file is read again (one that went is ended
                // by its process's pidfd, or read as gone below).
                lost = true;
            } else if mask & libc::IN_IGNORED != 0 {
                // The folder itself went away: watch it again if it comes back (and the status
                // no longer names it).
                self.dirs.remove(&wd);
                self.status.watching = watching_list(self.dirs.values());
            } else if let Some(dir) = self.dirs.get(&wd)
                && file_pid(&name).is_some()
            {
                let gone = mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0;
                let p = dir.join(&name);
                changed.retain(|(q, _)| *q != p);
                changed.push((p, gone));
            }
        }
        if lost {
            let dirs: Vec<PathBuf> = self.dirs.values().cloned().collect();
            for dir in dirs {
                for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let p = e.path();
                    if e.file_name()
                        .to_str()
                        .is_some_and(|n| file_pid(n).is_some())
                        && !changed.iter().any(|(q, _)| *q == p)
                    {
                        changed.push((p, false));
                    }
                }
            }
        }
        for (path, gone) in changed {
            if gone {
                if let Some(pid) = path.file_name().and_then(|n| n.to_str()).and_then(file_pid)
                    && self.table.sessions.get(&pid).is_some_and(|s| s.live)
                {
                    self.end(pid);
                }
            } else {
                self.read_file(&path, true);
            }
        }
    }

    /// Reads one session file and applies its status. `live`: Claude Code just wrote it (not the
    /// first look at the folder), so how long it took to arrive means something.
    fn read_file(&mut self, path: &Path, live: bool) {
        let Some(r) = read_record(path) else { return };
        if !record_alive(&r) {
            return;
        }
        let now = now_ms();
        // The stamp moved on while idle: a turn only if Claude answered since (else a quick
        // command of yours). A transcript that can't be read says nothing against it.
        let was_watched = (self.table.sessions.get(&r.pid)).is_some_and(|s| s.watched);
        let agents = &self.agents;
        let mut a = self.table.apply_with(&r, now, |was| {
            agents
                .transcript(r.pid)
                .and_then(|t| limit::answered_since(&t, was))
                .unwrap_or(true)
        });
        // The first look after a restart: what it showed then (a "done" stays done).
        // (Not of an earlier process: a conversation resumed later begins idle.)
        // (Older versions didn't keep the process.)
        let was = (self.was.remove(&(r.pid, r.session_id.clone())))
            .or_else(|| self.was.remove(&(0, r.session_id.clone())));
        if let Some(was) = was
            && a.created
            && r.started_at.is_none_or(|t| t <= was.since)
        {
            a.changed |= self.table.resume(r.pid, &was);
        }
        if self.table.sessions.contains_key(&r.pid)
            && let Some(root) = projects_of(path)
        {
            a.changed |= self.agents.track(&r, root, live, now);
        }
        // A turn that ended on the usage limit waits for it to reset. Looked at again shortly,
        // in case the transcript's note comes after the status.
        if r.status.as_deref() == Some("idle") {
            a.changed |= self.check_limit(r.pid, now);
            self.limit_checks
                .insert(r.pid, Instant::now() + LIMIT_RECHECK);
        }
        self.status.updates += 1;
        self.status.last_update_ms = now;
        // (Opening or closing its view writes the file with the old time.)
        if live
            && was_watched == self.table.sessions.get(&r.pid).is_some_and(|s| s.watched)
            && let Some(at) = r.updated_at.or(r.status_updated_at)
        {
            self.status.delay_ms = (now - at).max(0);
        }
        if a.created {
            self.ended.remove(&r.pid);
            self.track(r.pid);
            // The terminal in front may be attached to it.
            if let Some(p) = self.looking_at
                && self.shown_by(p) == r.pid
            {
                self.looking = Some(r.pid);
                self.table.focus = self.looking;
            }
        }
        // The agents view in front may have opened it, or gone back to its list.
        if let Some((background, watched)) =
            (self.table.sessions.get(&r.pid)).map(|s| (s.background, s.watched))
            && background
        {
            if live && watched && !was_watched {
                self.opened_in_view(r.pid);
            }
            self.look();
            a.changed |= watched != was_watched;
        }
        if a.changed {
            self.dirty = true;
            self.finished(r.pid);
        }
    }

    /// Which session you look at, by the terminal's program in front.
    fn look(&mut self) {
        let front = self.looking_at.map(codex_itself);
        let pid = front.map(|p| self.shown_by(p));
        // (Kept: when a second one is open somewhere, it can't be told any more.)
        if let Some(s) = pid
            .filter(|p| Some(*p) != front)
            .and_then(|p| self.table.sessions.get_mut(&p))
            && s.background
            && s.view.is_none()
        {
            s.view = front;
            self.dirty = true;
        }
        self.table.focus = pid;
        if pid == self.looking {
            return;
        }
        self.looking = pid;
        // A finished turn you come to (its tab comes to the front, or you are back at the
        // keyboard) shows as long as one that finishes in front of you, then sleeps if you are
        // still there. Not at once: coming back is when you look.
        if let Some(p) = pid
            && (self.table.sessions.get(&p)).is_some_and(|s| s.over())
        {
            self.seen_at.insert(p, Instant::now() + SEEN_DONE);
        }
    }

    /// A session that just changed: if it finished while you look at it, a celebration, then
    /// sleep (see check_seen).
    fn finished(&mut self, pid: u32) {
        if let Some(s) = self.table.sessions.get(&pid)
            && s.over()
            && self.in_front(s)
        {
            self.seen_at.insert(pid, Instant::now() + SEEN_DONE);
        }
    }

    /// Whether you used the keyboard or mouse at or after `t` (ms). Without word from the
    /// compositor (no idle source), you count as there.
    fn used_since(&self, t: i64) -> bool {
        self.input.is_none_or(|i| i.last(now_ms()) >= t)
    }

    /// Whether the session's last turn ran into the usage limit (from its transcript's end).
    fn check_limit(&mut self, pid: u32, now: i64) -> bool {
        match self.agents.transcript(pid) {
            Some(t) => match limit::resets_at(&t, now) {
                Some(until) => self.table.limited(pid, until, now),
                None => false,
            },
            None => false,
        }
    }

    /// Watches a session's process: when it exits the session ends, even if its file stays.
    fn track(&mut self, pid: u32) {
        if !self.order.contains(&pid) {
            self.order.push(pid);
        }
        self.watch_end(pid);
    }

    /// Hears of a process's end the moment it comes.
    fn watch_end(&mut self, pid: u32) {
        if !self.ends.watch(pid) {
            self.end(pid);
        }
    }

    /// The session is over (its file went away, or its process did).
    fn end(&mut self, pid: u32) {
        // A Codex terminal: what its conversation still does goes on in Codex's server, and shows
        // on its own from now on.
        let look = Instant::now() + CODEX_SETTLE;
        if self
            .table
            .sessions
            .get(&pid)
            .is_some_and(|s| s.codex && !s.desktop && !s.background)
            && self.codex_look.is_none_or(|t| t > look)
        {
            self.codex_look = Some(look);
        }
        self.table.ended(pid);
        self.agents.forget(pid);
        self.order.retain(|p| *p != pid);
        self.seen_at.remove(&pid);
        self.limit_checks.remove(&pid);
        self.pairs.forget(pid);
        self.logs.forget(pid);
        self.codex_crews.remove(&pid);
        self.ends.forget(pid);
        if self.codex_apps.contains(&pid) {
            // The app was closed: its conversations go with it.
            self.codex_apps.retain(|p| *p != pid);
            self.codex_look = Some(Instant::now());
        }
        self.ended.insert(pid, Instant::now());
        self.dirty = true;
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
            // The clock was set back: it finished now, then.
            let t = now_ms();
            if let Some(s) = self.table.sessions.get_mut(&pid)
                && s.since > t
            {
                s.since = t;
                self.dirty = true;
                self.seen_at.insert(pid, now + SEEN_DONE);
                continue;
            }
            // Seen: its tab (or app) still in front, and you used the computer after it finished
            // (a tab in front is no proof: you may have turned away just before). If you didn't,
            // it stays done until you are back with it in front (see Cmd::Input).
            let seen = self
                .table
                .sessions
                .get(&pid)
                .is_some_and(|s| s.over() && self.in_front(s) && self.used_since(s.since));
            if seen && self.table.looking_at(pid, now_ms()) {
                self.dirty = true;
                self.drop_seen_app(pid);
            }
        }
    }

    /// A ChatGPT app conversation you have seen finish leaves Clawd (the app keeps many
    /// conversations open; they would all sleep on him).
    fn drop_seen_app(&mut self, pid: u32) {
        if self
            .table
            .sessions
            .get(&pid)
            .is_some_and(|s| s.codex && (s.desktop || s.background) && s.state == State::Idle)
        {
            self.end(pid);
        }
    }

    /// Looks for Codex's terminals now (one has just opened a conversation) rather than at the
    /// tracker's next look at the processes.
    fn find_codex(&mut self) {
        self.codex_scanned = Some(Instant::now());
        let procs = procfs::own_processes();
        let found = codex_terminals(&procs);
        self.codex_procs.retain(|(p, _)| found.contains(p));
        for p in found {
            if !self.codex_procs.iter().any(|(q, _)| *q == p) {
                self.codex_procs.push((p, false));
            }
        }
        self.codex_procs.sort_unstable();
        self.codex_apps = codex_private_servers(&procs);
        for pid in self.codex_apps.clone() {
            self.watch_end(pid);
        }
    }

    /// Codex sessions: each Codex terminal, with what its conversation does (from Codex's server,
    /// or from its own log when it runs the conversation itself); each conversation of the
    /// ChatGPT app, and each that runs on the server without a terminal, from when it works until
    /// you have seen it finish.
    fn sync_codex(&mut self) {
        let now = now_ms();
        // While it is still being read which conversations are open, the pairs stay as they are.
        let whole = self.codex.settled();
        let events = if whole {
            self.codex.take_events()
        } else {
            vec![]
        };
        // News of a conversation no known terminal shows: its terminal may be a new one.
        if self
            .codex_scanned
            .is_none_or(|t| t.elapsed() > CODEX_SCAN_EVERY)
            && events.iter().any(|e| {
                let (pairs::Event::Opened(id, _) | pairs::Event::Began(id, _)) = e;
                self.pairs.holder(id).is_none()
                    && self
                        .codex
                        .threads
                        .get(id)
                        .is_some_and(|t| !t.app && t.parent.is_none())
            })
        {
            self.find_codex();
        }
        let procs: Vec<(u32, bool)> = self
            .codex_procs
            .iter()
            .copied()
            .filter(|(pid, _)| interactive_codex(*pid))
            .collect();
        let gone: Vec<u32> = self
            .table
            .sessions
            .values()
            .filter(|s| {
                s.codex && !s.desktop && !s.background && !procs.iter().any(|(p, _)| *p == s.pid)
            })
            .map(|s| s.pid)
            .collect();
        for pid in gone {
            self.end(pid);
        }
        let tuis: Vec<pairs::Tui> = procs
            .iter()
            .filter(|(pid, _)| !self.logs.follows(*pid))
            .filter_map(|(pid, busy)| codex_tui(*pid, *busy, now))
            .collect();
        let talks: Vec<pairs::Talk> = self
            .codex
            .threads
            .iter()
            .filter(|(_, t)| t.parent.is_none())
            // (One of the app's too, when a terminal was told to go on with it.)
            .filter(|(id, t)| !t.app || tuis.iter().any(|x| x.wants.as_ref() == Some(*id)))
            .map(|(id, t)| pairs::Talk {
                id: id.clone(),
                cwd: t.cwd.clone(),
                at_work: t.status.at_work(),
                recent: t.recent,
            })
            .collect();
        if whole {
            self.pairs.heard(&events, &tuis, &talks);
            self.pairs.settle(&tuis, &talks, now);
        }
        self.app_threads = self
            .codex_apps
            .iter()
            .flat_map(|p| self.logs.threads(*p))
            .filter(|(_, t)| t.app || t.parent.is_some())
            .collect();
        self.still_asked();
        for (pid, busy) in procs {
            self.codex_proc(pid, busy, now);
        }
        self.sync_codex_loose(now);
    }

    /// Conversations the server names for the first time (or again, after it was away) as idle: the
    /// log of one that was last seen at work, or with a question open, tells whether it still
    /// asks. The others' logs aren't read.
    fn still_asked(&mut self) {
        use State::{Done, Waiting, Working};
        for (id, t) in self.codex.threads.iter_mut().filter(|(_, t)| t.fresh) {
            let key = self.pairs.holder(id).unwrap_or_else(|| app_key(id));
            let shown = self.table.sessions.get(&key).map(|s| s.state);
            let was = self.was.get(&(key, id.clone())).map(|w| w.state);
            let open = matches!(shown, Some(Working | Waiting))
                || matches!(shown, None | Some(State::Idle))
                    && matches!(was, Some(Working | Waiting | Done));
            if !open {
                // (Its terminal may not be known yet: looked at again then.)
                continue;
            }
            t.fresh = false;
            if t.status == codex::Status::Idle
                && t.parent.is_none()
                && let Some(q) = codex_log::asked(&t.log)
            {
                t.status = q;
            }
        }
    }

    /// Looks into Codex's terminals the server says nothing of: they may run their conversation
    /// themselves.
    fn look_into_codex(&mut self, now: i64) {
        self.logs.watch_locks();
        let pids: Vec<u32> = self
            .codex_procs
            .iter()
            .map(|(p, _)| *p)
            .filter(|p| self.pairs.get(*p).is_none())
            .chain(self.codex_apps.iter().copied())
            .collect();
        for pid in pids {
            self.logs.look(pid, now);
        }
    }

    /// The conversations a conversation sent out (and theirs).
    fn codex_subs(&self, id: &str) -> Vec<(&String, &codex::Thread)> {
        let mut v: Vec<(&String, &codex::Thread)> = vec![];
        let mut of = vec![id];
        while let Some(up) = of.pop() {
            for (k, t) in self.codex.threads.iter().chain(&self.app_threads) {
                if t.parent.as_deref() == Some(up) && !v.iter().any(|(x, _)| *x == k) {
                    v.push((k, t));
                    of.push(k);
                }
            }
        }
        v
    }

    /// What a conversation does, its subagents' questions included (they are asked in it).
    fn codex_status(&self, id: &str, t: &codex::Thread) -> codex::Status {
        if t.status != codex::Status::Working {
            return t.status;
        }
        self.codex_subs(id)
            .into_iter()
            .map(|(_, s)| s.status)
            .find(|s| matches!(s, codex::Status::Approval | codex::Status::Answer))
            .unwrap_or(t.status)
    }

    /// Takes in which subagents a Codex session has: (id, name, at work).
    fn codex_crew(&mut self, key: u32, subs: Vec<(String, String, bool)>, now: i64) {
        if subs.is_empty() && !self.codex_crews.contains_key(&key) {
            return;
        }
        let crew = self.codex_crews.entry(key).or_default();
        for (id, a) in crew.agents.iter_mut() {
            if a.end.is_none() && !subs.iter().any(|(k, _, w)| k == id && *w) {
                a.end = Some((agents::End::Finished, now));
                self.dirty = true;
            }
        }
        for (id, name, _) in subs.into_iter().filter(|(_, _, w)| *w) {
            if crew.agents.get(&id).is_some_and(|a| a.end.is_none()) {
                continue;
            }
            crew.agents.insert(
                id.clone(),
                agents::Agent {
                    id,
                    kind: "subagent".into(),
                    what: name,
                    depth: 1,
                    since: now,
                    end: None,
                },
            );
            self.dirty = true;
        }
    }

    /// The subagents of a session, Claude Code's or Codex's.
    fn crew(&self, pid: u32) -> Option<&agents::Crew> {
        self.agents.crew(pid).or_else(|| self.codex_crews.get(&pid))
    }

    /// One Codex terminal: what its conversation does.
    fn codex_proc(&mut self, pid: u32, busy: bool, now: i64) {
        let id = self.pairs.get(pid).cloned();
        let thread = id
            .as_ref()
            .and_then(|id| self.codex.threads.get(id).cloned());
        let own = self.logs.status(pid);
        let status = match (&id, &thread, own) {
            (_, _, Some(st)) => Some(st),
            (Some(id), Some(t), _) => Some(self.codex_status(id, t)),
            // An older Codex, which says nothing: whether its process is busy.
            _ if !self.logs.has_locks() => None,
            // The server went away for a moment (an update): as it was.
            _ if self.table.sessions.contains_key(&pid)
                && (self.codex.just_left() || self.codex.connected() && !self.codex.settled()) =>
            {
                return;
            }
            _ => Some(codex::Status::Idle),
        };
        let cwd = match &thread {
            Some(t) if !t.cwd.is_empty() => t.cwd.clone(),
            _ => std::fs::read_link(format!("/proc/{pid}/cwd"))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        let a = self.table.codex(pid, &cwd, status, busy, now);
        if a.created {
            self.track(pid);
        }
        if let Some(talk) = id.clone().or_else(|| self.logs.talk(pid)) {
            if let Some(s) = self.table.sessions.get_mut(&pid) {
                s.session_id = talk.clone();
            }
            // The first look at it after a restart.
            if let Some(was) = self.was.remove(&(pid, talk))
                && let Some(st) = status.filter(|s| !s.at_work())
                && matches!(was.state, State::Done | State::Working | State::Waiting)
            {
                self.codex_was(pid, &cwd, st, &was, now);
            }
        }
        self.dirty |= a.changed;
        let limit = thread
            .and_then(|t| t.limit)
            .or_else(|| self.logs.limit(pid));
        if let Some(Some(until)) = limit {
            self.dirty |= self.table.limited(pid, until, now);
        }
        // Finished in the tab in front of you: like Claude's, a celebration, then sleep.
        if a.changed {
            self.finished(pid);
        }
        let subs = match &id {
            Some(id) => self
                .codex_subs(id)
                .into_iter()
                .map(|(k, t)| (k.clone(), t.name.clone(), t.status.at_work()))
                .collect(),
            None => self
                .logs
                .subs(pid)
                .into_iter()
                .map(|s| (s.id, s.name, s.working))
                .collect(),
        };
        self.codex_crew(pid, subs, now);
    }

    /// Conversations without a terminal of their own: the ChatGPT app's, and those Codex's server
    /// runs in the background (sent out from `codex agents`, or whose terminal was closed). Each
    /// is its own session, keyed by a number no process has (above the kernel's largest pid). One
    /// shows once it works (the app keeps idle ones open by the dozen), and leaves when it closes
    /// or once you have seen it finish.
    fn sync_codex_loose(&mut self, now: i64) {
        let open: Vec<(u32, String, codex::Thread)> = self
            .codex
            .threads
            .iter()
            .chain(&self.app_threads)
            .filter(|(id, t)| t.parent.is_none() && self.pairs.holder(id).is_none())
            .map(|(id, t)| (app_key(id), id.clone(), t.clone()))
            .collect();
        let gone: Vec<u32> = self
            .table
            .sessions
            .values()
            .filter(|s| {
                s.codex && (s.desktop || s.background) && !open.iter().any(|(k, _, _)| *k == s.pid)
            })
            // The server went away for a moment (an update): its sessions wait for it.
            .filter(|_| !self.codex.just_left() || self.codex.settled())
            .map(|s| s.pid)
            .collect();
        for key in gone {
            // The app was closed on a question: it is there again when the app is.
            if (self.table.sessions.get(&key)).is_some_and(|s| s.desktop && s.open_question()) {
                let w = self.table.remembered().into_iter().find(|w| w.pid == key);
                self.was.extend(w.map(|w| ((key, w.session.clone()), w)));
            }
            self.end(key);
        }
        for (key, id, t) in open {
            let shown = self.table.sessions.contains_key(&key);
            // One that finished unseen before a restart, or during it, is still to be seen.
            let was = (self.was.remove(&(key, id.clone()))).filter(|w| {
                !shown
                    && !t.status.at_work()
                    && matches!(w.state, State::Done | State::Working | State::Waiting)
            });
            if !shown && !t.status.at_work() && was.is_none() {
                continue;
            }
            let status = self.codex_status(&id, &t);
            let a = self.table.codex(key, &t.cwd, Some(status), false, now);
            if let Some(s) = self.table.sessions.get_mut(&key) {
                s.desktop = t.app;
                s.background = !t.app;
                s.job = id.clone();
                s.session_id = id.clone();
            }
            if let Some(was) = &was {
                self.codex_was(key, &t.cwd, status, was, now);
            }
            if a.created {
                self.ended.remove(&key);
                if !self.order.contains(&key) {
                    self.order.push(key);
                }
            }
            self.dirty |= a.changed;
            if let Some(Some(until)) = t.limit {
                self.dirty |= self.table.limited(key, until, now);
            }
            // Finished while the app is in front: a short celebration, then it leaves.
            if a.changed {
                self.finished(key);
            }
            let subs = self
                .codex_subs(&id)
                .into_iter()
                .map(|(k, t)| (k.clone(), t.name.clone(), t.status.at_work()))
                .collect();
            self.codex_crew(key, subs, now);
            if self
                .table
                .sessions
                .get(&key)
                .is_some_and(|s| s.state == State::Idle)
            {
                self.end(key);
            }
        }
    }

    /// A Codex session as it was before a restart: finished unseen, or with its question still open.
    fn codex_was(
        &mut self,
        key: u32,
        cwd: &str,
        status: codex::Status,
        was: &Remembered,
        now: i64,
    ) {
        if !self.table.resume(key, was) {
            return;
        }
        self.dirty = true;
        self.table.codex(key, cwd, Some(status), false, now);
        if was.state != State::Working
            && let Some(s) = self.table.sessions.get_mut(&key)
        {
            // Since then, and told of already.
            s.since = was.since;
        }
    }

    /// The session a terminal's program shows: its own, or the background one it is attached to.
    fn shown_by(&self, pid: u32) -> u32 {
        let Some(job) = attached_job(pid).filter(|j| !j.is_empty()) else {
            return self.viewed_in(pid).unwrap_or(pid);
        };
        (self.table.sessions.values())
            .find(|s| s.background && (s.job == job || s.session_id == job))
            .map_or(pid, |s| s.pid)
    }

    /// The session that Claude Code's agents view shows: the one it was seen to open, else the only
    /// one it can be.
    fn viewed_in(&self, pid: u32) -> Option<u32> {
        let open = || (self.table.sessions.values()).filter(|s| s.watched && !s.codex);
        open().next()?;
        let own = self.table.sessions.get(&pid);
        if own.is_some_and(|s| s.live || s.codex) || !is_claude(pid) || !view_shows_one(pid) {
            return None;
        }
        if let Some(s) = open().find(|s| s.view == Some(pid)) {
            return Some(s.pid);
        }
        let mut free = open().filter(|s| s.view.is_none());
        match (free.next(), free.next()) {
            (Some(s), None) => Some(s.pid),
            _ => None,
        }
    }

    /// The agents view in front has just opened this session.
    fn opened_in_view(&mut self, pid: u32) {
        let Some(view) = self.looking_at else { return };
        if self.table.sessions.get(&view).is_some_and(|s| s.live)
            || !is_claude(view)
            || attached_job(view).is_some()
            || !view_shows_one(view)
        {
            return;
        }
        for s in self.table.sessions.values_mut() {
            if s.pid == pid {
                s.view = Some(view);
            } else if s.view == Some(view) {
                s.view = None;
            }
        }
    }

    /// Whether you are looking at a session: its terminal tab is in front, or (a session of an
    /// app) the Claude app or the ChatGPT app is.
    fn in_front(&self, s: &Session) -> bool {
        self.looking == Some(s.pid)
            || (s.desktop && s.codex && self.chatgpt_front)
            || (s.desktop && !s.codex && self.desktop_front)
    }

    /// Brings a session forward (its tab, or the Claude app at that session): it has been seen.
    fn open(&mut self, pid: u32) {
        let out = match self.table.sessions.get(&pid) {
            Some(s) if s.desktop && s.codex => Out::OpenCodex(s.session_id.clone()),
            Some(s) if s.background => Out::OpenBackground {
                codex: s.codex,
                id: s.job.clone(),
                cwd: s.cwd.clone(),
                view: s.view,
            },
            Some(s) if s.desktop && !s.session_id.is_empty() => {
                Out::OpenDesktop(s.session_id.clone())
            }
            _ => Out::Jump(pid),
        };
        if matches!(out, Out::OpenBackground { codex: true, .. }) {
            // The terminal that opens it takes its place.
            self.codex_look = Some(Instant::now() + CODEX_OPENS);
        }
        let _ = self.out.send(out);
        if self.table.looking_at(pid, now_ms()) {
            self.dirty = true;
            self.drop_seen_app(pid);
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
        self.settings.enabled
            && !self.saved.hidden
            && !self.quiet_hide
            && !self.table.sessions.is_empty()
    }

    fn ensure_window(&mut self) {
        if !self.want_shown() {
            // Also when the surface went already (disabled, or the compositor closed it).
            self.status.shown = false;
            if let Some(w) = &mut self.win
                && w.shown()
            {
                w.show(None);
                self.status.shown = false;
                self.next_frame = None;
                self.hover = None;
                self.drag = None;
                self.comp.clear();
                self.no_list();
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

    /// The list went with the surface: what it took is given back.
    fn no_list(&mut self) {
        if !self.rows.is_empty() {
            self.rows.clear();
            self.list_close_at = None;
            self.trim_at = Some(Instant::now() + Duration::from_millis(400));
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
        self.hover = None;
        self.drag = None;
        self.comp.clear();
        self.no_list();
        self.retry_at = Some(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(Duration::from_secs(60));
    }

    /// Keeps what each session shows for the next start (written only when it changed).
    fn remember(&mut self) {
        let mut now = self.table.remembered();
        // Those of an app that isn't back yet since the last start wait for it (a week at most).
        let old = now_ms() - 7 * 86_400_000;
        let waits = |w: &&sessions::Remembered| w.pid >= 1 << 31 && w.since > old;
        now.extend(self.was.values().filter(waits).cloned());
        now.sort_by(|a, b| a.session.cmp(&b.session));
        if now != self.saved.sessions {
            self.saved.sessions = now;
            store_saved(&self.saved);
        }
    }

    /// The cells to show now.
    fn cells(&self, height: i32) -> Vec<Cell> {
        if self.settings.stacked {
            let mut v: Vec<Cell> = self
                .order
                .iter()
                .filter_map(|p| self.table.sessions.get(p))
                .map(|s| self.cell(s, 1, 0))
                .collect();
            // More than the screen has room for: those that want you least stay out, and the
            // last one shown says how many there are.
            let ranked: Vec<u32> = self.table.ranked().iter().map(|s| s.pid).collect();
            let hidden = fit_stack(&mut v, &ranked, self.settings.size, height, self.scale);
            if let Some(last) = v.last_mut() {
                last.count += hidden;
            }
            v
        } else {
            let wanting = self
                .table
                .sessions
                .values()
                .filter(|s| matches!(s.state, State::Waiting | State::Done))
                .count();
            self.table
                .top()
                .map(|s| self.cell(s, self.table.sessions.len(), wanting))
                .into_iter()
                .collect()
        }
    }

    fn cell(&self, s: &Session, count: usize, wanting: usize) -> Cell {
        Cell {
            pid: s.pid,
            state: s.state,
            need: s.need,
            since: s.since,
            turn_since: s.turn_since,
            project: project_name(&s.cwd),
            count,
            wanting,
            minis: self.crew(s.pid).map(|c| c.shown()).unwrap_or_default(),
            limit_until: s.limit_until,
            codex: s.codex,
            app: s.desktop,
            background: s.background,
            failed: s.failed,
            gone: false,
        }
    }

    /// The list of sessions on hover: with one Clawd for several sessions, while the pointer is
    /// on him or the list (and a moment after it leaves), every session, most wanted first as of
    /// when it opened (no row moves away from under a click). The part of it
    /// that fits on a screen `height` high.
    fn list_rows(&mut self, height: i32) -> Vec<Cell> {
        let open = self.drag.is_none()
            && (self.hover.is_some() || self.list_close_at.is_some_and(|t| Instant::now() < t));
        if !open || !self.lists() || !self.on_opener() {
            self.list_order.clear();
            self.list_gone.clear();
            self.list_top = 0;
            self.list_size = (0, 0);
            return vec![];
        }
        let fits = draw::list_fits(height, self.saved.place.y);
        // No row moves while it is open: one that ended stays, as ended...
        for k in (0..self.list_order.len()).rev() {
            let p = self.list_order[k];
            if self.table.sessions.contains_key(&p) {
                self.list_gone.remove(&p);
            } else if self.list_gone.contains_key(&p) {
            } else if let Some(c) = self.rows.iter().find(|c| c.pid == p) {
                let gone = Cell {
                    state: State::Idle,
                    need: None,
                    gone: true,
                    ..c.clone()
                };
                self.list_gone.insert(p, gone);
            } else {
                self.list_order.remove(k);
                if k < self.list_top {
                    self.list_top -= 1;
                }
            }
        }
        // ...and new ones come at the end that grows (away from Clawd's corner).
        let up = !self.list_order.is_empty() && self.saved.place.corner.bottom();
        let ranked: Vec<u32> = self.table.ranked().iter().map(|s| s.pid).collect();
        for p in ranked {
            if self.list_order.contains(&p) {
                continue;
            }
            if up {
                if self.list_order.len() >= fits {
                    self.list_top += 1;
                }
                self.list_order.insert(0, p);
            } else {
                self.list_order.push(p);
            }
        }
        let wanting = self
            .table
            .sessions
            .values()
            .filter(|s| matches!(s.state, State::Waiting | State::Done))
            .count();
        self.list_size = (self.table.sessions.len(), wanting);
        self.list_top = self
            .list_top
            .min(self.list_order.len().saturating_sub(fits));
        self.list_order
            .iter()
            .skip(self.list_top)
            .take(fits)
            .filter_map(|p| match self.table.sessions.get(p) {
                Some(s) => Some(self.cell(s, 1, 0)),
                None => self.list_gone.get(p).cloned(),
            })
            .collect()
    }

    /// Whether hovering opens the list: with one Clawd for several sessions, or (on the one in
    /// the corner) a stack that has no room for them all, or for their labels.
    fn lists(&self) -> bool {
        let n = self.table.sessions.len();
        // (Once open, until the pointer leaves it.)
        !self.rows.is_empty()
            || n > 1
                && (!self.settings.stacked
                    || self.cells.len() < n
                    || (self.settings.labels != Labels::Never && !self.label_room()))
    }

    /// Whether the labels fit beside a stack (see STACK_PX).
    fn label_room(&self) -> bool {
        let minis: Vec<usize> = self.cells.iter().map(|c| c.minis.len()).collect();
        let geo = Geometry::new(self.settings.size, &minis, Labels::Always, false, false);
        let (w, h) = geo.size();
        minis.len() < 2 || w as f32 * h as f32 * self.scale * self.scale <= STACK_PX
    }

    /// Whether the pointer is where the list opens (once open: anywhere on it or on Clawd).
    fn on_opener(&self) -> bool {
        let at = self.hover.and_then(|(x, y)| self.geo.as_ref()?.hit(x, y));
        !self.settings.stacked || !self.rows.is_empty() || at.is_some_and(|(i, _)| i == 0)
    }

    /// The layout of the current cells hung from `corner`: no label area while Clawd is
    /// dragged, nor (labels on hover) while the pointer is elsewhere.
    fn geometry(&self, corner: window::Corner) -> Geometry {
        let hovering = self.hover.is_some() && self.drag.is_none();
        let labels = match self.settings.labels {
            _ if self.drag.is_some() => Labels::Never,
            Labels::Hover if !hovering => Labels::Never,
            l if l != Labels::Never && !self.label_room() => Labels::Never,
            l => l,
        };
        let minis: Vec<usize> = self.cells.iter().map(|c| c.minis.len()).collect();
        Geometry::new(
            self.settings.size,
            &minis,
            labels,
            corner.right(),
            corner.bottom(),
        )
    }

    /// Sizes and places the surface for the current cells.
    fn layout(&mut self) {
        let height = self.win.as_ref().map_or(1080, |w| w.output_size().1);
        let plays = |c: &[Cell]| c.first().map(|c| (c.state, c.codex));
        let played = plays(&self.cells);
        self.cells = self.cells(height);
        if plays(&self.cells) != played && self.trim_at.is_none() {
            // Another picture: the frames of the one before are let go once this one settled.
            self.trim_at = Some(Instant::now() + SETTLED);
        }
        if !self.want_shown() || self.cells.is_empty() || self.win.is_none() {
            return;
        }
        let corner = self.saved.place.corner;
        let listed = !self.rows.is_empty();
        self.rows = self.list_rows(height);
        // (Where he hangs is as the whole stack does: he doesn't move when it goes.)
        let whole = if self.settings.stacked {
            self.geometry(corner).size().1 as i32
        } else {
            0
        };
        if self.settings.stacked && !self.rows.is_empty() {
            // The list takes the stack's place: the first, in the corner, stays for all of them.
            self.cells.truncate(1);
            (self.cells[0].count, self.cells[0].wanting) = self.list_size;
        }
        if listed == self.rows.is_empty() {
            // What the list left is given back after it, at once only if it is much.
            let after = if listed {
                Duration::from_millis(400)
            } else {
                LIST_TRIM
            };
            self.trim_at = Some(Instant::now() + after);
            self.after_list = listed;
        }
        let geo = self
            .geometry(corner)
            .with_list(self.rows.len(), self.list_size, self.list_top);
        if !listed && !self.rows.is_empty() {
            // It takes a few megabytes to draw (the frame, and what is sent to the compositor):
            // room is made before if it needs it. (Not always: what is dropped and needed again
            // is most of what opening it costs.)
            let (w, h) = geo.size();
            let frame = (w as f32 * h as f32 * self.scale * self.scale * 4.0) as u64;
            let room = LIST_ROOM.saturating_sub(3 * frame).min(ROOM_FROM);
            if crate::util::process_rss().is_none_or(|b| b > room) {
                self.trim();
            }
        }
        let (nx, ny, _, _) = geo.cell_rect(0);
        // Clawd stays put on screen when the label area (or a wider row of agents) comes or
        // goes around him: the pointer's place on the surface moves instead.
        let shift = self.geo.as_ref().map(|old| {
            let (ox, oy, _, _) = old.cell_rect(0);
            ((nx - ox) as f64, (ny - oy) as f64)
        });
        let Some(w) = &mut self.win else { return };
        if let Some((dx, dy)) = shift.filter(|d| *d != (0.0, 0.0)) {
            if let Some((x, y)) = self.hover {
                self.hover = Some((x + dx, y + dy));
            }
            w.shift_pointer(dx, dy);
        }
        let (sw, sh) = geo.size();
        let size = (sw as i32, sh as i32);
        let out = w.output_size();
        let place = match self.drag {
            // Dragged: Clawd stays under the pointer, whatever the layout does around him.
            Some((x, y)) => Place::keeping(
                (x.round() as i32, y.round() as i32),
                (nx, ny),
                corner,
                out,
                size,
            ),
            None => {
                // Stay on screen when the screen got smaller or the overlay bigger.
                let mut p = self.saved.place;
                p.x = p.x.clamp(0, (out.0 - size.0).max(0));
                p.y = p.y.clamp(0, (out.1 - size.1.max(whole)).max(0));
                p
            }
        };
        w.show(Some(((sw, sh), place)));
        self.shown_place = Some(place);
        w.set_input(&geo.input_rects());
        self.geo = Some(geo);
        self.status.shown = true;
        self.next_frame = Some(Instant::now());
    }

    fn ui_events(&mut self) {
        let Some(w) = &mut self.win else { return };
        let mut events = w.events();
        if events.is_empty() {
            return;
        }
        // A burst of motion counts once: only the last place the pointer reached, and the drag's
        // moves added up (one placing, not one per event).
        let last_hover = events
            .iter()
            .rposition(|e| matches!(e, UiEvent::Hover(Some(_))));
        let mut k = 0;
        events.retain(|e| {
            k += 1;
            !matches!(e, UiEvent::Hover(Some(_))) || Some(k - 1) == last_hover
        });
        let mut merged: Vec<UiEvent> = Vec::with_capacity(events.len());
        for ev in events {
            match (merged.last_mut(), ev) {
                (Some(UiEvent::DragBy(x, y)), UiEvent::DragBy(dx, dy)) => {
                    *x += dx;
                    *y += dy;
                }
                (_, ev) => merged.push(ev),
            }
        }
        self.pointer_seen = Some(Instant::now());
        for ev in merged {
            match ev {
                UiEvent::Hover(at) => {
                    let was = self.hover.is_some();
                    let hit = |p: Option<(f64, f64)>| {
                        let g = self.geo.as_ref()?;
                        p.and_then(|(x, y)| g.hit(x, y))
                    };
                    let (before, after) = (hit(self.hover), hit(at));
                    self.hover = at;
                    // The list goes a moment after the pointer leaves (it may be crossing a gap).
                    if at.is_some() {
                        self.list_close_at = None;
                    } else if was && !self.rows.is_empty() {
                        self.list_close_at = Some(Instant::now() + LIST_LINGER);
                    }
                    let listed = self.lists();
                    // (An open list stays as it is until it closes.)
                    if was != at.is_some()
                        && self.rows.is_empty()
                        && (self.settings.labels == Labels::Hover || listed)
                    {
                        self.dirty = true; // the label area (or the list) comes or goes
                    }
                    // Of a stack, the list opens on the one in the corner.
                    let on = |h: Option<(usize, Part)>| h.is_some_and(|h| h.0 == 0);
                    if listed
                        && self.settings.stacked
                        && self.rows.is_empty()
                        && on(before) != on(after)
                    {
                        self.dirty = true;
                    }
                    // Only a new part under the pointer (a row lit, the ×) draws a frame.
                    if before != after {
                        self.next_frame = Some(Instant::now());
                    }
                }
                UiEvent::Press(x, y) => {
                    let hit = self.geo.as_ref().and_then(|g| g.hit(x, y));
                    self.pressed = hit.map(|(i, part)| {
                        let cell = match part {
                            Part::Row(k) => self.rows.get(k).filter(|c| !c.gone),
                            _ => self.cells.get(i),
                        };
                        (part, cell.map(|c| c.pid))
                    });
                }
                // What was there when the button went down, whatever came since.
                UiEvent::Click(..) => match self.pressed.take() {
                    None | Some((Part::List, _)) => {}
                    Some((Part::Close, _)) => {
                        self.saved.hidden = true;
                        self.status.hidden = true;
                        store_saved(&self.saved);
                        self.dirty = true;
                    }
                    // Clawd, one of his agents or a row of the list: the session comes forward.
                    Some((_, pid)) => {
                        if let Some(pid) = pid {
                            self.open(pid);
                        }
                    }
                },
                UiEvent::DragStart => {
                    let (Some(w), Some(geo), Some(place)) =
                        (&self.win, &self.geo, self.shown_place)
                    else {
                        continue;
                    };
                    let out = w.output_size();
                    let (sw, sh) = geo.size();
                    let (sx, sy) = place.top_left(out, (sw as i32, sh as i32));
                    let (cx, cy, _, _) = geo.cell_rect(0);
                    // Clawd's own top-left on screen: he follows the pointer from there.
                    self.drag = Some(((sx + cx) as f64, (sy + cy) as f64));
                    w.set_cursor(true);
                    // His label area goes while he moves.
                    self.dirty = true;
                }
                UiEvent::DragBy(dx, dy) => {
                    let (Some(w), Some(geo), Some((x, y))) = (&mut self.win, &self.geo, self.drag)
                    else {
                        continue;
                    };
                    let out = w.output_size();
                    let (cx, cy, cw, ch) = geo.cell_rect(0);
                    // Clawd himself stays on screen, and can go right up to its edges.
                    let nx = (x + dx).clamp(0.0, (out.0 - cw).max(0) as f64);
                    let ny = (y + dy).clamp(0.0, (out.1 - ch).max(0) as f64);
                    self.drag = Some((nx, ny));
                    let (sw, sh) = geo.size();
                    let place = Place::keeping(
                        (nx.round() as i32, ny.round() as i32),
                        (cx, cy),
                        self.saved.place.corner,
                        out,
                        (sw as i32, sh as i32),
                    );
                    self.shown_place = Some(place);
                    w.place(place);
                }
                UiEvent::DragEnd => {
                    if let (Some(w), Some((x, y))) = (&self.win, self.drag.take()) {
                        let out = w.output_size();
                        w.set_cursor(false);
                        let at = (x.round() as i32, y.round() as i32);
                        if let Some((_, _, cw, ch)) = self.geo.as_ref().map(|g| g.cell_rect(0)) {
                            // He hangs from the corner nearest to him, exactly where he was
                            // left, with his label area on the side toward the screen's middle.
                            let corner = window::Corner::nearest((at.0, at.1, cw, ch), out);
                            let geo = self.geometry(corner);
                            let (cx, cy, _, _) = geo.cell_rect(0);
                            let (sw, sh) = geo.size();
                            self.saved.place =
                                Place::keeping(at, (cx, cy), corner, out, (sw as i32, sh as i32));
                            store_saved(&self.saved);
                        }
                    }
                    self.dirty = true;
                }
                UiEvent::Screen => self.dirty = true,
                UiEvent::Closed => {
                    self.geo = None;
                    self.hover = None;
                    self.drag = None;
                    self.comp.clear();
                    self.status.shown = false;
                    self.dirty = true;
                }
                UiEvent::Scroll(notches)
                    if self
                        .hover
                        .and_then(|(x, y)| self.geo.as_ref()?.hit(x, y))
                        .is_some_and(|(_, p)| matches!(p, Part::List | Part::Row(_))) =>
                {
                    // Over the list: its rows, when they don't all fit.
                    let last = self.list_order.len().saturating_sub(self.rows.len());
                    let top = self
                        .list_top
                        .saturating_add_signed(notches as isize)
                        .min(last);
                    if top != self.list_top {
                        self.list_top = top;
                        self.dirty = true;
                    }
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

    /// Gives back the memory of what isn't on screen.
    fn trim(&mut self) {
        if let Some(a) = &mut self.art {
            // (What was drawn for the last few sheets makes the next ones cheap.)
            a.let_go_after(80);
        }
        crate::util::trim_memory();
        self.rss_looked = Instant::now();
    }

    fn frame(&mut self) {
        let Some(at) = self.next_frame else { return };
        // Nothing to draw into: no frame is due until Clawd shows again (ensure_window asks).
        if !self.want_shown() {
            self.next_frame = None;
            return;
        }
        if Instant::now() < at {
            return;
        }
        let (Some(w), Some(geo)) = (&mut self.win, &self.geo) else {
            return;
        };
        // The compositor hasn't shown the last frame (or the surface isn't configured): drawn
        // as soon as it has (see stalled).
        let Some((bw, bh, scale)) = w.canvas() else {
            return;
        };
        if scale != self.scale {
            // How many Clawds are shown depends on it.
            self.scale = scale;
            self.dirty |= self.settings.stacked;
        }
        let pictures = &self.settings.pictures;
        let pet = &self.settings.codex_pet;
        let art = self.art.get_or_insert_with(|| {
            let mut a = Art::new(pictures);
            a.set_pet(pet);
            a
        });
        art.beside((bw * bh * 4) as usize);
        if self.held.elapsed() > CEILING_EVERY
            && crate::util::process_rss().is_some_and(|b| b > CEILING)
        {
            self.held = Instant::now();
            art.let_go();
            crate::util::trim_memory();
        }
        let hover = if self.drag.is_some() {
            None
        } else {
            self.hover.and_then(|(x, y)| geo.hit(x, y))
        };
        let labels = self.settings.labels;
        let fps = self.settings.fps;
        let now = now_ms();
        let cells = &self.cells;
        let rows: &[Cell] = if geo.list > 0 { &self.rows } else { &[] };
        // Only he is on screen, and moves: his frames are drawn ahead.
        let alone = rows.is_empty()
            && self.hover.is_none()
            && self.drag.is_none()
            && !self.frozen
            && w.sheet_fits()
            && !cells.iter().all(|c| rests(c, now));
        if alone {
            // (A frame due at any other time than it asked for: something happened.)
            let told = |r: &reel::Reel| r.due == Some(at) && w.has_sheet(r.id);
            let mut plays = self.reels.last().is_some_and(told);
            if !plays {
                self.reels.retain(|r| w.has_sheet(r.id));
                let size = (bw, bh);
                if let Some(beat) = art.beat(scale, geo, cells, fps, reel::room(size), now) {
                    if let Some(k) = self.reels.iter().position(|r| r.plays(&beat, size)) {
                        let r = self.reels.remove(k);
                        self.reels.push(r);
                    } else {
                        // The ones played longest ago make room.
                        let mut all = (bw * bh * 4) as usize * beat.frames;
                        let keep = (self.reels.iter().rev())
                            .take_while(|r| {
                                all += r.bytes();
                                all <= reel::ALL_BYTES
                            })
                            .count();
                        self.reels.drain(..self.reels.len() - keep);
                        w.keep_sheets(|id| self.reels.iter().any(|r| r.id == id));
                        self.reel_ids = self.reel_ids.wrapping_add(1);
                        let id = self.reel_ids;
                        if let Err(e) = w.new_sheet(id, size, beat.frames) {
                            self.window_failed(format!("{e:#}"));
                            return;
                        }
                        let scene = reel::Scene {
                            scale,
                            geo,
                            cells,
                            labels,
                            fps,
                        };
                        let mut wrote = Ok(());
                        let mut put = |c: usize, b: &[u8]| {
                            if wrote.is_ok() {
                                wrote = w.put_cell(id, c, b);
                            }
                        };
                        (self.reels).push(reel::Reel::draw(id, beat, size, art, &scene, &mut put));
                        w.drop_free_buffers();
                        if let Err(e) = wrote {
                            self.window_failed(format!("{e:#}"));
                            return;
                        }
                    }
                    plays = true;
                }
            }
            if plays && let Some(r) = self.reels.last_mut() {
                if !w.shows_sheet(r.id) {
                    r.begin(now);
                }
                let (turn, wait) = r.turn(now);
                if let Some(t) = turn {
                    w.show_cell(r.id, t.cell, t.dirty);
                }
                self.next_frame = Some(Instant::now() + Duration::from_millis(wait));
                r.due = self.next_frame;
                self.resting = false;
                if self.rss_looked.elapsed() > RSS_LOOK {
                    self.rss_looked = Instant::now();
                    crate::util::keep_small();
                }
                return;
            }
        }
        let dirty = art.compose(
            &mut self.comp,
            (bw, bh),
            scale,
            geo,
            cells,
            rows,
            hover,
            labels,
            fps,
            now,
        );
        // (After the sheet, all of the frame is new on screen.)
        let all = w.on_sheet().then_some((0, 0, bw as i32, bh as i32));
        let shown = match dirty.or(all).or_else(|| w.owed()) {
            Some(d) => w.present(self.comp.bytes(), (bw, bh), d),
            None => {
                w.commit_place();
                Ok(false)
            }
        };
        if let Err(e) = shown {
            self.window_failed(format!("{e:#}"));
            return;
        }
        let owed = w.owed().is_some();
        if self.rss_looked.elapsed() > RSS_LOOK {
            self.rss_looked = Instant::now();
            crate::util::keep_small();
        }
        if owed {
            // The compositor still held every buffer: again in a moment.
            self.next_frame = Some(Instant::now() + Duration::from_millis(100));
            return;
        }
        // Held still (screen locked, you away) or carried: no more frames until that ends.
        if self.frozen || self.drag.is_some() {
            self.next_frame = None;
            return;
        }
        // His pet is being unpacked: looked for again soon.
        if self.art.as_ref().is_some_and(Art::unpacking) {
            self.next_frame = Some(Instant::now() + Duration::from_millis(100));
            return;
        }
        // Asleep, or long done: he lies still, and costs nothing, until something happens. Only
        // what his label says of the time goes on.
        if self.cells.iter().all(|c| rests(c, now)) {
            if !self.resting {
                self.resting = true;
                self.trim_at = Some(Instant::now() + Duration::from_millis(400));
            }
            let says_time = labels == Labels::Always || self.hover.is_some();
            self.next_frame = says_time.then(|| Instant::now() + REST_LABEL);
            return;
        }
        self.resting = false;
        // Agents (coming, building, celebrating, going) move at the full rate.
        let fastest = self
            .cells
            .iter()
            .filter(|c| !rests(c, now))
            .map(|c| {
                if c.minis.is_empty() {
                    Art::fps(c.state, fps)
                } else {
                    Art::fps(State::Working, fps)
                }
            })
            .max()
            .unwrap_or(fps);
        self.gov.frames += 1;
        // The governor draws them further apart when the thread would use more than its share.
        self.next_frame = Some(Instant::now() + self.gov.wait(fastest));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_of_other_sessions_is_told_from_a_session() {
        let args = |a: &str| a.replace(' ', "\0").into_bytes();
        for a in [
            "codex agents",
            "/usr/bin/codex -c a=1 agents",
            "claude attach ab12",
            "claude logs x",
        ] {
            assert!(shows_others(&args(a)), "{a}");
        }
        for a in [
            "codex",
            "codex resume 01-ab",
            "claude",
            "claude --model haiku",
            "vim agents",
            "",
        ] {
            assert!(!shows_others(&args(a)), "{a}");
        }
    }

    #[test]
    fn only_connected_sockets_of_the_process_count() {
        let t = "Num RefCount Protocol Flags Type St Inode Path
0: 00000003 00000000 00000000 0001 03 11
0: 00000003 00000000 00000000 0001 03 12 /run/x
0: 00000002 00000000 00010000 0001 01 13 /run/y
0: 00000003 00000000 00000000 0001 03 14";
        assert_eq!(connected(t, &[11, 12, 13]), 2);
        assert_eq!(connected(t, &[13, 99]), 0);
    }

    /// A window of `frames` frames that used `cpu_us` of CPU.
    fn window(g: &mut Governor, frames: u32, cpu_us: u64) {
        g.frames = frames;
        g.judge(Duration::from_micros(cpu_us));
    }

    /// The share of a core that frames of `frame_us` use at the rate the governor draws them.
    fn share(g: &Governor, want: u32, frame_us: u64) -> f64 {
        frame_us as f64 / 1e6 / g.wait(want).as_secs_f64()
    }

    #[test]
    fn the_governor_keeps_the_thread_under_its_budget() {
        for want in [5, 10, 15, 30, 60] {
            for frame_us in [50, 150, 300, 400] {
                let mut g = Governor::new();
                window(&mut g, 20, 20 * frame_us);
                assert!(
                    share(&g, want, frame_us) <= BUDGET * 1.001,
                    "{want} {frame_us}"
                );
                assert!(g.wait(want) >= Duration::from_secs_f64(1.0 / want as f64));
            }
        }
    }

    #[test]
    fn the_governor_never_stops_him_and_recovers_at_once() {
        let mut g = Governor::new();
        // Far more than the budget: every frame costs 100 ms.
        window(&mut g, 20, 2_000_000);
        assert_eq!(g.wait(15), Duration::from_secs_f64(1.0 / LEAST_FPS));
        // Few frames in a window say nothing about what one costs.
        window(&mut g, 2, 0);
        assert_eq!(g.wait(15), Duration::from_secs_f64(1.0 / LEAST_FPS));
        // Dear, but not that dear: the floor holds.
        window(&mut g, 20, 20 * 450);
        assert_eq!(g.wait(15), Duration::from_secs_f64(1.0 / FLOOR_FPS));
        // Cheap again: back to the setting at once.
        window(&mut g, 20, 20 * 40);
        assert_eq!(g.wait(15), Duration::from_secs_f64(1.0 / 15.0));
    }

    #[test]
    fn the_budget_is_a_ten_thousandth_of_the_machine() {
        for cores in [8, 12, 16] {
            assert!(budget_for(cores) < cores as f64 * 0.0001 * 1.01, "{cores}");
        }
        // Never so little that he can't move, never more than 0.15 % of a core.
        assert_eq!(budget_for(1), 0.0008);
        assert_eq!(budget_for(128), 0.0015);
    }

    #[test]
    fn what_went_over_the_budget_is_saved_again() {
        let mut g = Governor::new();
        g.app = 0.0013;
        let free = g.budget();
        // A burst of 30 ms, then nothing for a while.
        g.owe(Duration::from_millis(30), BUDGET_WINDOW);
        assert!(g.budget() < free);
        for _ in 0..30 {
            g.owe(Duration::ZERO, BUDGET_WINDOW);
        }
        assert_eq!(g.budget(), free);
        // However much it was, no more than so long's worth is owed.
        g.owe(Duration::from_secs(60), BUDGET_WINDOW);
        assert_eq!(g.budget(), BUDGET_LEAST);
        for _ in 0..20 {
            g.owe(Duration::ZERO, BUDGET_WINDOW);
        }
        assert_eq!(g.budget(), free);
    }

    #[test]
    fn what_starting_cost_is_saved_in_the_first_minute() {
        let mut g = Governor::starting();
        g.app = 0.0015;
        assert_eq!(g.wait(15), Duration::from_secs(1));
        window(&mut g, 20, 20 * 300);
        assert!(share(&g, 15, 300) <= BUDGET_LEAST * 1.001);
        // Then as ever.
        g.saves_until = Some(Instant::now());
        window(&mut g, 20, 20 * 60);
        assert_eq!(g.budget(), BUDGET);
        assert_eq!(g.wait(15), Duration::from_secs_f64(1.0 / 15.0));
    }

    #[test]
    fn a_codex_that_npm_started_is_its_own_program() {
        let me = std::process::id();
        assert_eq!(codex_itself(me), me, "not a node: itself");
        assert_eq!(codex_itself(u32::MAX - 1), u32::MAX - 1, "gone: as it was");
    }

    #[test]
    fn a_busy_daemon_leaves_the_overlay_less() {
        let mut g = Governor::new();
        g.app = 0.0015;
        assert_eq!(g.budget(), BUDGET);
        // The rest at 0.08 % for a while: the two together stay at the app's budget.
        for _ in 0..200 {
            g.rest(Duration::from_micros(1600), BUDGET_WINDOW);
        }
        assert!((g.budget() + g.others - g.app).abs() < 1e-6);
        // Very busy: he keeps a little.
        for _ in 0..200 {
            g.rest(Duration::from_millis(200), BUDGET_WINDOW);
        }
        assert_eq!(g.budget(), BUDGET_LEAST);
        // One short burst moves the average only a little.
        let mut g = Governor::new();
        g.app = 0.0015;
        g.rest(Duration::from_millis(10), BUDGET_WINDOW);
        assert!(g.budget() > 0.0011);
    }

    #[test]
    fn the_governors_rate_does_not_wander() {
        let mut g = Governor::new();
        window(&mut g, 20, 20 * 175);
        let held = g.wait(15);
        // A little cheaper: the same rate; a little dearer: slower at once.
        window(&mut g, 20, 20 * 165);
        assert_eq!(g.wait(15), held);
        window(&mut g, 20, 20 * 185);
        assert!(g.wait(15) > held);
    }

    #[test]
    fn a_restarted_overlay_is_told_again_what_the_tracker_said_once() {
        // Never the real data and Claude folders: a folder of its own.
        let dir = std::env::temp_dir().join(format!("at-overlay-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        SCRATCH.with(|s| *s.borrow_mut() = Some(dir.clone()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let settings = Settings::from_config(&crate::config::Config::default().overlay);
        let mut rt = Runtime::new(settings, tx.clone());
        let running = vec![(4_000_001, true, "demo".to_string())];
        let codex = vec![(4_000_002, false)];
        rt.command(Cmd::Looking(Some(4_000_001)));
        rt.command(Cmd::Running(running.clone()));
        rt.command(Cmd::Codex(codex.clone()));
        rt.command(Cmd::Quiet {
            freeze: true,
            hide: false,
        });
        let rt = rt.restarted(tx);
        assert_eq!(rt.looking, Some(4_000_001));
        assert_eq!(rt.table.focus, Some(4_000_001));
        assert_eq!(rt.running, running);
        assert_eq!(rt.codex_procs, codex);
        assert!(rt.frozen);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_status_names_no_folder_a_sessions_environment_gave() {
        let dir = std::env::temp_dir().join(format!("at-overlay-watching-{}", std::process::id()));
        SCRATCH.with(|s| *s.borrow_mut() = Some(dir.clone()));
        let own = [
            PathBuf::from("/srv/a/sessions"),
            PathBuf::from("/srv/b/sessions"),
        ];
        let usual = dir.join("sessions");
        assert_eq!(
            watching_list([&usual, &own[0], &own[1]].into_iter()),
            vec![
                crate::util::abbreviate_home(&usual),
                "2 folders sessions' CLAUDE_CONFIG_DIR name".to_string()
            ]
        );
        assert_eq!(
            watching_list([&own[0]].into_iter()),
            vec!["1 folder a session's CLAUDE_CONFIG_DIR names".to_string()]
        );
    }

    #[test]
    fn no_window_means_no_frame_to_wait_for() {
        // Never the real data folders: a scratch one.
        let dir = std::env::temp_dir().join(format!("at-overlay-nowin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        SCRATCH.with(|s| *s.borrow_mut() = Some(dir.clone()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let settings = Settings::from_config(&crate::config::Config::default().overlay);
        let mut rt = Runtime::new(settings, tx);
        rt.dirty = false;
        // Codex's server is tried at once when first asked (no socket here, so it waits again):
        // not this test's business.
        rt.codex = codex::Server::at(dir.join("codex.sock"));
        let _ = rt.codex.poll(Instant::now());
        rt.codex_look = None;
        rt.trim_at = None;
        // Held still and moving again with no window (no session since start): no frame is due,
        // so the loop may sleep (a 0 wait here spun the thread at 100 %).
        rt.command(Cmd::Quiet {
            freeze: true,
            hide: false,
        });
        rt.command(Cmd::Quiet {
            freeze: false,
            hide: false,
        });
        assert!(rt.win.is_none());
        assert_eq!(rt.next_frame, None);
        assert_ne!(rt.timeout(), 0);
        // A frame left due by some other path must not make the loop spin either.
        rt.next_frame = Some(Instant::now() - Duration::from_millis(1));
        assert_ne!(rt.timeout(), 0);
        rt.frame();
        assert_eq!(rt.next_frame, None);
        // A window that failed to open, tried again later: not while nothing should show.
        rt.retry_at = Some(Instant::now() - Duration::from_millis(1));
        assert_ne!(rt.timeout(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_codex_terminals_in_one_folder_get_two_conversations() {
        let dir = std::env::temp_dir().join(format!("at-overlay-codex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        SCRATCH.with(|s| *s.borrow_mut() = Some(dir.clone()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let settings = Settings::from_config(&crate::config::Config::default().overlay);
        let mut rt = Runtime::new(settings, tx);
        // Codex says which conversation is whose (its lock folder): what a terminal's process
        // does never makes one up.
        std::fs::create_dir_all(dir.join("codex/thread-writer-locks")).unwrap();
        rt.logs = codex_log::Logs::new(codex_home());
        let thread = |status, recent| codex::Thread {
            cwd: "/p/demo".into(),
            status,
            recent,
            ..Default::default()
        };
        let mut kids: Vec<std::process::Child> = (0..2)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .unwrap()
            })
            .collect();
        let (a, b) = (kids[0].id(), kids[1].id());
        rt.codex_proc(a, true, 5);
        assert_eq!(rt.table.sessions[&a].state, State::Idle);
        // Each shows its own conversation's work.
        for (id, st) in [("t1", codex::Status::Idle), ("t2", codex::Status::Working)] {
            rt.codex.threads.insert(id.into(), thread(st, 1));
        }
        let tui = |pid, busy| pairs::Tui {
            pid,
            cwd: "/p/demo".into(),
            start: 0,
            input: 0,
            resumes: true,
            wants: None,
            busy,
        };
        let talks: Vec<pairs::Talk> = rt
            .codex
            .threads
            .iter()
            .map(|(id, t)| pairs::Talk {
                id: id.clone(),
                cwd: t.cwd.clone(),
                at_work: t.status.at_work(),
                recent: t.recent,
            })
            .collect();
        rt.pairs.settle(&[tui(a, true), tui(b, false)], &talks, 10);
        rt.codex_proc(a, false, 10);
        rt.codex_proc(b, true, 10);
        assert_eq!(rt.table.sessions[&a].state, State::Working);
        assert_eq!(rt.table.sessions[&b].state, State::Idle);
        // A subagent's question is the session's; the subagent shows beside it.
        rt.codex.threads.insert(
            "s1".into(),
            codex::Thread {
                parent: Some("t2".into()),
                name: "Boyle".into(),
                status: codex::Status::Approval,
                ..Default::default()
            },
        );
        rt.codex_proc(a, false, 20);
        assert_eq!(rt.table.sessions[&a].state, State::Waiting);
        assert_eq!(rt.crew(a).unwrap().working(), 1);
        rt.codex.threads.get_mut("s1").unwrap().status = codex::Status::Idle;
        rt.codex_proc(a, false, 30);
        assert_eq!(rt.crew(a).unwrap().working(), 0);
        assert_eq!(rt.table.sessions[&a].state, State::Working);
        // A process that ends frees its conversation, which then goes on in the background.
        rt.end(a);
        assert_eq!(rt.pairs.holder("t2"), None);
        rt.sync_codex_loose(40);
        let bg = &rt.table.sessions[&app_key("t2")];
        assert!(bg.background && bg.codex && !bg.desktop);
        assert_eq!((bg.state, bg.job.as_str()), (State::Working, "t2"));
        // Finished and seen, it leaves; an idle one never shows.
        rt.codex.threads.get_mut("t2").unwrap().status = codex::Status::Idle;
        rt.sync_codex_loose(50);
        assert_eq!(rt.table.sessions[&app_key("t2")].state, State::Done);
        rt.codex.threads.remove("t2");
        rt.sync_codex_loose(60);
        assert!(!rt.table.sessions.contains_key(&app_key("t2")));
        assert!(!rt.table.sessions.contains_key(&app_key("s1")));
        for k in &mut kids {
            let _ = k.kill();
            let _ = k.wait();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Writes a session's status file the way Claude Code does, and reads it.
    fn write_status(rt: &mut Runtime, dir: &Path, pid: u32, status: &str) {
        let path = dir.join("sessions").join(format!("{pid}.json"));
        let now = now_ms();
        let text = format!(
            r#"{{"pid":{pid},"kind":"interactive","status":"{status}","cwd":"/p/demo","sessionId":"s{pid}","statusUpdatedAt":{now},"updatedAt":{now}}}"#
        );
        std::fs::write(&path, text).unwrap();
        rt.read_file(&path, true);
    }

    #[test]
    fn no_row_of_the_open_list_moves_from_under_the_pointer() {
        let dir = std::env::temp_dir().join(format!("at-overlay-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        SCRATCH.with(|s| *s.borrow_mut() = Some(dir.clone()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let settings = Settings::from_config(&crate::config::Config::default().overlay);
        let mut rt = Runtime::new(settings, tx);
        let mut kids: Vec<std::process::Child> = (0..6)
            .map(|_| std::process::Command::new("sleep").arg("60").spawn())
            .map(Result::unwrap)
            .collect();
        let ids: Vec<u32> = kids.iter().map(|k| k.id()).collect();
        let pids = |rt: &Runtime| rt.rows.iter().map(|c| c.pid).collect::<Vec<_>>();
        let show = |rt: &mut Runtime| rt.rows = rt.list_rows(1000);
        for corner in [window::Corner::TopRight, window::Corner::BottomRight] {
            rt.saved.place = Place {
                corner,
                ..Place::default()
            };
            for p in &ids[..4] {
                write_status(&mut rt, &dir, *p, "busy");
            }
            rt.hover = Some((1.0, 1.0));
            show(&mut rt);
            let first = pids(&rt);
            assert_eq!(first.len(), 4);
            // One starts and one ends: the others are where they were, counted from the corner.
            write_status(&mut rt, &dir, ids[4], "busy");
            rt.end(first[1]);
            show(&mut rt);
            let now = pids(&rt);
            assert_eq!(now.len(), 5);
            if corner.bottom() {
                assert_eq!((now[0], &now[1..]), (ids[4], &first[..]));
            } else {
                assert_eq!((now[4], &now[..4]), (ids[4], &first[..]));
            }
            let gone: Vec<u32> = (rt.rows.iter()).filter(|c| c.gone).map(|c| c.pid).collect();
            assert_eq!(gone, [first[1]], "it says it ended");
            assert_eq!(rt.list_size.0, 4, "and isn't counted");
            // Few fit: scrolled, one that starts still moves none on screen.
            let few = |rt: &mut Runtime| rt.rows = rt.list_rows(150);
            rt.list_top = 1;
            few(&mut rt);
            let seen = pids(&rt);
            write_status(&mut rt, &dir, ids[5], "busy");
            few(&mut rt);
            assert_eq!(pids(&rt), seen);
            // Closed and opened again: only what there is.
            rt.hover = None;
            show(&mut rt);
            assert!(rt.rows.is_empty());
            rt.hover = Some((1.0, 1.0));
            show(&mut rt);
            assert_eq!(rt.rows.len(), 5);
            assert!(rt.rows.iter().all(|c| !c.gone));
            rt.hover = None;
            show(&mut rt);
            for p in &ids {
                rt.end(*p);
            }
        }
        for k in &mut kids {
            let _ = k.kill();
            let _ = k.wait();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_finished_turn_shows_whatever_the_screen_and_the_tabs_do() {
        let dir = std::env::temp_dir().join(format!("at-overlay-done-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        SCRATCH.with(|s| *s.borrow_mut() = Some(dir.clone()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let settings = Settings::from_config(&crate::config::Config::default().overlay);
        let mut rt = Runtime::new(settings, tx);
        let mut kids: Vec<std::process::Child> = (0..2)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .unwrap()
            })
            .collect();
        let (a, b) = (kids[0].id(), kids[1].id());
        let state = |rt: &Runtime, p: u32| rt.table.sessions.get(&p).map(|s| s.state);

        // In front: done, a moment of celebration, then asleep.
        rt.command(Cmd::Looking(Some(a)));
        write_status(&mut rt, &dir, a, "busy");
        write_status(&mut rt, &dir, a, "idle");
        assert_eq!(state(&rt, a), Some(State::Done));
        // Long enough to be seen (a tab in front isn't always watched): still done a few seconds on.
        let due = rt.seen_at[&a];
        assert!(
            due >= Instant::now() + Duration::from_secs(9),
            "done shows ~10 s, not a blink"
        );
        rt.check_seen();
        assert_eq!(state(&rt, a), Some(State::Done));
        rt.seen_at.insert(a, Instant::now());
        rt.check_seen();
        assert_eq!(state(&rt, a), Some(State::Idle));

        // Away (locked): nobody saw it; it stays done, however long, and is seen on return.
        rt.command(Cmd::Quiet {
            freeze: true,
            hide: false,
        });
        rt.command(Cmd::Looking(None));
        write_status(&mut rt, &dir, a, "busy");
        write_status(&mut rt, &dir, a, "idle");
        assert_eq!(state(&rt, a), Some(State::Done));
        assert!(!rt.seen_at.contains_key(&a));
        rt.check_seen();
        assert_eq!(state(&rt, a), Some(State::Done));
        rt.command(Cmd::Quiet {
            freeze: false,
            hide: false,
        });
        assert_eq!(state(&rt, a), Some(State::Done));
        // Nothing is shown here (no window): no frame to schedule.
        assert_eq!(rt.next_frame, None);
        // Back at the keyboard with its tab in front: done still shows ~10 s, not a blink.
        rt.command(Cmd::Looking(Some(a)));
        assert_eq!(
            state(&rt, a),
            Some(State::Done),
            "coming back doesn't hide it"
        );
        assert!(rt.seen_at[&a] >= Instant::now() + Duration::from_secs(9));
        // Away and back in the middle: the 10 s start again from the return.
        rt.command(Cmd::Looking(None));
        rt.seen_at.insert(a, Instant::now());
        rt.check_seen();
        assert_eq!(
            state(&rt, a),
            Some(State::Done),
            "not in front when due: stays"
        );
        rt.command(Cmd::Looking(Some(a)));
        assert!(rt.seen_at[&a] >= Instant::now() + Duration::from_secs(9));
        rt.check_seen();
        assert_eq!(state(&rt, a), Some(State::Done));
        rt.seen_at.insert(a, Instant::now());
        rt.check_seen();
        assert_eq!(state(&rt, a), Some(State::Idle), "seen 10 s: asleep");
        // Done again, unseen, before the next part.
        rt.command(Cmd::Looking(None));
        write_status(&mut rt, &dir, a, "busy");
        write_status(&mut rt, &dir, a, "idle");
        assert_eq!(state(&rt, a), Some(State::Done));

        // Another tab in front: the finished one stays done.
        rt.command(Cmd::Looking(Some(b)));
        write_status(&mut rt, &dir, b, "busy");
        write_status(&mut rt, &dir, a, "busy");
        write_status(&mut rt, &dir, a, "idle");
        assert_eq!(state(&rt, a), Some(State::Done));
        rt.seen_at.insert(a, Instant::now());
        rt.check_seen();
        assert_eq!(state(&rt, a), Some(State::Done));
        assert_eq!(state(&rt, b), Some(State::Working));

        // It ends: it goes, the other stays.
        let path = dir.join("sessions").join(format!("{a}.json"));
        std::fs::remove_file(&path).unwrap();
        rt.end(a);
        assert_eq!(state(&rt, a), None);
        assert_eq!(state(&rt, b), Some(State::Working));
        for k in &mut kids {
            let _ = k.kill();
            let _ = k.wait();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_finished_turn_sleeps_only_once_you_used_the_computer_after_it() {
        let dir = std::env::temp_dir().join(format!("at-overlay-input-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        SCRATCH.with(|s| *s.borrow_mut() = Some(dir.clone()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let settings = Settings::from_config(&crate::config::Config::default().overlay);
        let mut rt = Runtime::new(settings, tx);
        let mut kid = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let a = kid.id();
        let state = |rt: &Runtime| rt.table.sessions.get(&a).map(|s| s.state);
        let input = |active: bool, ago: i64| {
            Cmd::Input(Some(Input {
                active,
                at: now_ms() - ago,
            }))
        };
        // A turn that finished `ago` ms before now, with its tab in front (time runs faster here).
        let finish = |rt: &mut Runtime, ago: i64| {
            write_status(rt, &dir, a, "busy");
            write_status(rt, &dir, a, "idle");
            assert_eq!(state(rt), Some(State::Done));
            assert!(rt.seen_at.contains_key(&a), "its celebration began");
            rt.table.sessions.get_mut(&a).unwrap().since -= ago;
            rt.seen_at.insert(a, Instant::now());
        };
        rt.command(Cmd::Looking(Some(a)));

        // You kept typing in its tab: seen once the celebration ends.
        rt.command(input(true, 0));
        finish(&mut rt, 12_000);
        rt.check_seen();
        assert_eq!(state(&rt), Some(State::Idle));

        // You turned away 3 s before it finished (the tab stays in front, and you count as there
        // for another ~20 s): it stays done.
        finish(&mut rt, 12_000);
        rt.command(input(false, 10_000));
        rt.check_seen();
        assert_eq!(state(&rt), Some(State::Done), "nobody saw it");
        assert!(!rt.seen_at.contains_key(&a));
        // Back with its tab in front: done shows from now, then sleeps.
        rt.command(input(true, 0));
        assert!(rt.seen_at[&a] >= Instant::now() + Duration::from_secs(9));
        assert_eq!(state(&rt), Some(State::Done));
        rt.seen_at.insert(a, Instant::now());
        rt.check_seen();
        assert_eq!(state(&rt), Some(State::Idle));

        // You used it after it finished, then paused before the celebration ended: seen.
        finish(&mut rt, 12_000);
        rt.command(input(false, 2_000));
        rt.check_seen();
        assert_eq!(state(&rt), Some(State::Idle));

        // Back after a pause while it already celebrates: the celebration starts over.
        finish(&mut rt, 1_000);
        rt.seen_at
            .insert(a, Instant::now() + Duration::from_secs(3));
        rt.command(input(true, 0));
        assert!(rt.seen_at[&a] >= Instant::now() + Duration::from_secs(9));

        // A click on Clawd is seen at once, whatever the keyboard said.
        rt.command(input(false, 60_000));
        rt.open(a);
        assert_eq!(state(&rt), Some(State::Idle));

        // Nothing known of the keyboard (no idle source): the tab in front is enough.
        finish(&mut rt, 0);
        rt.command(Cmd::Input(None));
        rt.check_seen();
        assert_eq!(state(&rt), Some(State::Idle));
        let _ = kid.kill();
        let _ = kid.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_codex_turn_that_finishes_in_front_celebrates_then_sleeps() {
        // Its own folder: another test's (removed when it ends) would pull it from under the process.
        let dir =
            std::env::temp_dir().join(format!("at-overlay-codex-front-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        SCRATCH.with(|s| *s.borrow_mut() = Some(dir.clone()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let settings = Settings::from_config(&crate::config::Config::default().overlay);
        let mut rt = Runtime::new(settings, tx);
        let mut kid = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(&dir)
            .spawn()
            .unwrap();
        let p = kid.id();
        let thread = |status| codex::Thread {
            cwd: dir.to_string_lossy().into_owned(),
            app: false,
            status,
            ..Default::default()
        };
        rt.pairs.give(p, "t");
        rt.command(Cmd::Looking(Some(p)));
        rt.codex
            .threads
            .insert("t".into(), thread(codex::Status::Working));
        rt.codex_proc(p, true, now_ms());
        assert_eq!(rt.table.sessions[&p].state, State::Working);
        rt.codex
            .threads
            .insert("t".into(), thread(codex::Status::Idle));
        rt.codex_proc(p, false, now_ms());
        assert_eq!(rt.table.sessions[&p].state, State::Done);
        assert!(
            rt.seen_at[&p] >= Instant::now() + Duration::from_secs(9),
            "finished in front: a celebration, then sleep"
        );
        rt.seen_at.insert(p, Instant::now());
        rt.check_seen();
        assert_eq!(rt.table.sessions[&p].state, State::Idle);
        let _ = kid.kill();
        let _ = kid.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_question_left_open_outlives_the_servers_and_our_own_restart() {
        let dir = std::env::temp_dir().join(format!("at-open-q-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("rollout-x.jsonl");
        let line = |kind: &str, what: &str| {
            format!(r#"{{"timestamp":"t","type":"{kind}","payload":{{"type":{what}}}}}"#) + "\n"
        };
        let asks = line("event_msg", r#""task_started""#)
            + &line(
                "response_item",
                r#""function_call","name":"request_user_input_async""#,
            )
            + &line("event_msg", r#""task_complete""#);
        std::fs::write(&log, asks).unwrap();
        let settings = Settings::from_config(&crate::config::Config::default().overlay);
        let runtime = || {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            Runtime::new(settings.clone(), tx)
        };
        // As the server first tells of it: idle.
        let told = |status, fresh| codex::Thread {
            cwd: "/p/demo".into(),
            status,
            fresh,
            log: log.clone(),
            ..Default::default()
        };
        let key = app_key("q");
        let sync = |rt: &mut Runtime, t: codex::Thread, now| {
            rt.codex.threads.insert("q".into(), t);
            rt.still_asked();
            rt.sync_codex_loose(now);
        };
        let st = |rt: &Runtime| rt.table.sessions.get(&key).map(|s| (s.state, s.since));
        let mut rt = runtime();
        sync(&mut rt, told(codex::Status::Working, false), 10);
        sync(&mut rt, told(codex::Status::Asked, false), 20);
        assert_eq!(st(&rt), Some((State::Waiting, 20)));
        // The server restarts: the same question, as old as it was.
        sync(&mut rt, told(codex::Status::Idle, true), 30);
        assert_eq!(st(&rt), Some((State::Waiting, 20)));
        // We do.
        let mut was = rt.table.remembered();
        let was = was.remove(was.iter().position(|w| w.pid == key).unwrap());
        let mut rt = runtime();
        rt.was.insert((key, "q".into()), was);
        sync(&mut rt, told(codex::Status::Idle, true), 40);
        assert_eq!(st(&rt), Some((State::Waiting, 20)));
        // The same in a terminal, whose conversation is known only a moment later.
        let mut rt = runtime();
        let me = std::process::id();
        rt.was.insert(
            (me, "q".into()),
            Remembered {
                pid: me,
                session: "q".into(),
                state: State::Waiting,
                since: 20,
                status_at: 0,
            },
        );
        rt.codex
            .threads
            .insert("q".into(), told(codex::Status::Idle, true));
        rt.still_asked();
        rt.pairs.give(me, "q");
        rt.still_asked();
        rt.codex_proc(me, false, 40);
        let s = &rt.table.sessions[&me];
        assert_eq!((s.state, s.since), (State::Waiting, 20));
        // The ChatGPT app is closed on its question and opened again: still open, as old as it was.
        let mut rt = runtime();
        let app = |status| codex::Thread {
            app: true,
            ..told(status, false)
        };
        let then = |rt: &mut Runtime, t: Option<codex::Thread>, now| {
            rt.app_threads = t.map(|t| ("q".to_string(), t)).into_iter().collect();
            rt.sync_codex_loose(now);
        };
        then(&mut rt, Some(app(codex::Status::Working)), 10);
        then(&mut rt, Some(app(codex::Status::Card)), 20);
        assert_eq!(st(&rt), Some((State::Waiting, 20)));
        then(&mut rt, None, 30);
        assert_eq!(st(&rt), None);
        then(&mut rt, Some(app(codex::Status::Card)), 40);
        assert_eq!(st(&rt), Some((State::Waiting, 20)));
        // Seen by a click: not there again.
        rt.table.looking_at(key, 50);
        rt.drop_seen_app(key);
        then(&mut rt, None, 60);
        then(&mut rt, Some(app(codex::Status::Card)), 70);
        assert_eq!(st(&rt), None);
        // One nobody saw at work isn't told of, whatever its log says.
        let mut rt = runtime();
        sync(&mut rt, told(codex::Status::Idle, true), 50);
        assert_eq!(st(&rt), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failing_overlay_comes_back_later_each_time_but_always() {
        let waits: Vec<u64> = (1..=6).map(|n| restart_wait(n).as_secs()).collect();
        assert_eq!(waits, [2, 10, 60, 300, 300, 300]);
    }

    #[test]
    fn session_files_are_named_for_their_pid() {
        assert_eq!(file_pid("1647581.json"), Some(1647581));
        assert_eq!(file_pid("1647581.44dfed.key"), None);
        assert_eq!(file_pid(".json"), None);
        assert_eq!(file_pid("12a.json"), None);
        assert_eq!(file_pid("x.json.tmp"), None);
    }

    #[test]
    fn reads_only_real_session_files() {
        let dir = std::env::temp_dir().join(format!("at-sessions-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        let good = dir.join(format!("{me}.json"));
        std::fs::write(
            &good,
            format!(r#"{{"pid":{me},"kind":"interactive","status":"busy"}}"#),
        )
        .unwrap();
        let r = read_record(&good).unwrap();
        assert_eq!((r.pid, r.status.as_deref()), (me, Some("busy")));
        // This process is alive; without procStart that is enough.
        assert!(record_alive(&r));
        // The wrong start time: a reused pid, not the session that wrote the file.
        assert!(!record_alive(&Record {
            proc_start: Some("1".into()),
            ..r.clone()
        }));
        // The right one.
        let start = stat_fields(me).unwrap()[19].clone();
        assert!(record_alive(&Record {
            proc_start: Some(start),
            ..r.clone()
        }));
        // Named for another pid, half written, or too big: not read.
        let other = dir.join("12345.json");
        std::fs::write(&other, format!(r#"{{"pid":{me}}}"#)).unwrap();
        assert!(read_record(&other).is_none());
        std::fs::write(&good, r#"{"pid":1, "sta"#).unwrap();
        assert!(read_record(&good).is_none());
        std::fs::write(&good, "x".repeat(RECORD_MAX as usize + 10)).unwrap();
        assert!(read_record(&good).is_none());
        let _ = std::fs::remove_dir_all(&dir);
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
