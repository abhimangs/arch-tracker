//! Codex terminals that run their conversation themselves instead of in Codex's shared server (a
//! `-c` option, or the server switched off): the server says nothing of them. Each holds a lock
//! named for its conversation (~/.codex/thread-writer-locks/<id>.lock) and writes that
//! conversation's log (sessions/<date>/rollout-<time>-<id>.jsonl), where a turn's start and end
//! are lines of their own. Those lines are watched for (inotify), and of the others only what
//! kind they are is looked at, and whether a command asks to run outside the sandbox: never
//! what is said.
//!
//! The ChatGPT app is one of these too: it runs a server of its own, which holds the lock and
//! writes the log of every conversation open in it.
//!
//! The lock folder also tells that a Codex terminal has just started, whichever way it runs.

use super::codex::{Status, Thread};
use super::pairs::born;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How much of a log's end is read when it is first followed.
const TAIL: u64 = 1 << 20;
/// A log is read this much at a time.
const CHUNK: usize = 256 << 10;
/// How much of a log's end is read to see whether its last turn asked you something.
const ASKED_TAIL: u64 = 128 << 10;
/// A command that may wait for your approval is looked at this long after it was asked for, then
/// this often (the log says nothing until it has run).
const ASK_FIRST: Duration = Duration::from_millis(700);
const ASK_AGAIN: Duration = Duration::from_secs(2);

/// A tool call without its result yet.
#[derive(Debug, Clone, PartialEq)]
struct Call {
    id: String,
    /// When it was made (ms).
    at: i64,
    /// It may be held for your approval: it asks to run outside the sandbox, or changes files
    /// (which takes no time once allowed).
    escalates: bool,
    /// It asks you for more permissions, and does nothing else.
    begs: bool,
    /// It asks you something.
    asks: bool,
}

/// What a log says its conversation does. Pure: fed its lines.
#[derive(Debug, Clone, Default, PartialEq)]
struct Told {
    /// Its first line was read: whose it is.
    named: bool,
    working: bool,
    /// It said a turn started or ended.
    turns: bool,
    failed: bool,
    /// The error was the plan's usage limit; when that resets (ms), from the last count of
    /// tokens that said it is used up.
    limited: bool,
    resets: Option<i64>,
    /// Where it runs, and the program that started it.
    cwd: String,
    originator: String,
    /// Codex never asks for approval in this turn.
    never_asks: bool,
    call: Option<Call>,
    /// It asked you something in this turn without waiting for the answer there: the ChatGPT app
    /// shows the question once the turn is over.
    asked: bool,
    /// ... on a card, which stays there until it is answered.
    card: bool,
    /// It began to sleep until the answer comes: it waits for that, also between two sleeps.
    slept: bool,
    /// The conversation that sent it out, for a subagent's.
    parent: Option<String>,
    nickname: String,
}

fn has(line: &[u8], needle: &str) -> bool {
    line.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// Whether an answer holds a question the ChatGPT app shows as a card, at the start of a line of
/// it (one that only speaks of such cards doesn't count).
fn has_card(line: &[u8]) -> bool {
    has(line, "\":::question_for_user{") || has(line, "\\n:::question_for_user{")
}

/// Whether a conversation's last turn asked you something it didn't wait for, from the end of its
/// log.
pub fn asked(log: &Path) -> Option<Status> {
    let Ok(mut f) = crate::sources::claude::open_read_only(log) else {
        return None;
    };
    let len = f.metadata().map_or(0, |m| m.len());
    let mut end = vec![];
    for tail in [ASKED_TAIL, TAIL] {
        end.clear();
        if f.seek(SeekFrom::Start(len.saturating_sub(tail))).is_err()
            || (&mut f).take(tail).read_to_end(&mut end).is_err()
        {
            return None;
        }
        // Rarely a turn wrote more than that (pictures, long outputs): further back, once.
        if len <= tail || has(&end, "\"type\":\"task_started\"") {
            break;
        }
    }
    let mut told = Told {
        named: true,
        ..Default::default()
    };
    // (What is left of a line cut in two has no kind, and counts for nothing.)
    for l in end.split(|b| *b == b'\n') {
        told.line(l, 0);
    }
    told.question()
}

/// The string after `"key":"` in a line.
fn field(line: &[u8], key: &str) -> Option<String> {
    let k = format!("\"{key}\":\"");
    let at = line.windows(k.len()).position(|w| w == k.as_bytes())? + k.len();
    let end = line[at..].iter().position(|b| *b == b'"')? + at;
    String::from_utf8(line[at..end].to_vec()).ok()
}

/// When the used-up limit of a token count's line resets (ms), if one is.
fn used_up(line: &[u8]) -> Option<i64> {
    if !has(line, "\"used_percent\":100") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(line).ok()?;
    let l = &v["payload"]["rate_limits"];
    ["primary", "secondary"]
        .iter()
        .map(|k| &l[*k])
        .filter(|w| w["used_percent"].as_f64().is_some_and(|p| p >= 100.0))
        .filter_map(|w| super::codex::ms(&w["resets_at"]))
        .max()
}

impl Told {
    /// The question it left you with, if any.
    fn question(&self) -> Option<Status> {
        let q = if self.card {
            Status::Card
        } else {
            Status::Asked
        };
        self.asked.then_some(q)
    }

    fn line(&mut self, line: &[u8], now: i64) {
        // The kinds come first in a line, before anything said.
        let head = &line[..line.len().min(220)];
        if has(head, "\"type\":\"event_msg\"") {
            if has(head, "\"type\":\"task_started\"") || has(head, "\"type\":\"turn_started\"") {
                self.working = true;
                self.turns = true;
                self.failed = false;
                self.limited = false;
                self.asked = false;
                self.card = false;
                self.slept = false;
                self.call = None;
            } else if has(head, "\"type\":\"task_complete\"")
                || has(head, "\"type\":\"turn_complete\"")
                || has(head, "\"type\":\"turn_aborted\"")
            {
                self.working = false;
                self.turns = true;
                self.call = None;
                self.card |= has_card(line);
                self.asked |= self.card;
                // Stopped by you: nothing is asked any more.
                self.asked &= !has(head, "\"type\":\"turn_aborted\"");
            } else if has(head, "\"type\":\"error\"") {
                self.failed = true;
                self.limited = has(line, "usage_limit");
            } else if has(head, "\"type\":\"token_count\"") {
                self.resets = used_up(line);
            }
        } else if has(head, "\"type\":\"response_item\"") {
            if has(head, "call_output\"") {
                let id = field(line, "call_id");
                if self
                    .call
                    .as_ref()
                    .is_some_and(|c| Some(&c.id) == id.as_ref())
                {
                    self.call = None;
                }
            } else if has(head, "\"role\":\"assistant\"") {
                self.card |= has_card(line);
                self.asked |= self.card;
            } else if has(head, "\"role\":\"user\"") {
                // Your answer, or something else you say instead.
                self.asked = false;
                self.card = false;
                self.slept = false;
            } else if has(head, "_call\"") {
                self.asked |= has(line, "\"name\":\"request_user_input_async\"")
                    || has(line, "tools.request_user_input_async(")
                    || has(line, "tools.message_user__request_user_input_async(");
                // (Anything else it does then: it went on without your answer.)
                self.slept = self.asked && has(line, "\"name\":\"sleep\"");
                self.call = Some(Call {
                    id: field(line, "call_id").unwrap_or_default(),
                    at: now,
                    escalates: has(line, "require_escalated")
                        || has(line, "apply_patch") && !has(line, "exec_command"),
                    begs: has(line, "request_permissions"),
                    asks: has(line, "\"name\":\"request_user_input\"")
                        || has(line, "tools.request_user_input(")
                        || has(line, "tools.message_user__request_user_input("),
                });
            }
        } else if has(head, "\"type\":\"turn_context\"") {
            self.never_asks = has(line, "\"approval_policy\":\"never\"");
        } else if !self.named
            && has(head, "\"type\":\"session_meta\"")
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(line)
        {
            // A subagent's log goes on with a copy of its parent's: only the first says whose
            // it is.
            self.named = true;
            let p = &v["payload"];
            self.parent = p["parent_thread_id"].as_str().map(String::from);
            let text = |k: &str| p[k].as_str().unwrap_or("").to_string();
            self.nickname = text("agent_nickname");
            self.cwd = text("cwd");
            self.originator = text("originator");
        }
    }

    /// The call may be waiting for your approval.
    fn may_wait(&self) -> bool {
        self.working && !self.never_asks && self.call.as_ref().is_some_and(|c| c.escalates)
    }
}

struct Log {
    id: String,
    path: Option<PathBuf>,
    wd: i32,
    offset: u64,
    /// The start of a line still being written.
    rest: Vec<u8>,
    told: Told,
    /// When it last grew (ms).
    grew: i64,
    /// Its command waits for you (it asked, and nothing runs), as last looked; when to look next.
    waits: bool,
    look_at: Option<Instant>,
}

/// A subagent at work in an embedded session.
#[derive(Debug, Clone, PartialEq)]
pub struct Sub {
    pub id: String,
    pub name: String,
    pub working: bool,
}

#[derive(Default)]
struct Own {
    logs: Vec<Log>,
}

/// What the watched folders and logs said.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Heard {
    /// A Codex conversation was opened by some process: look for new terminals.
    pub opened: bool,
    /// What a followed session does may have changed.
    pub changed: bool,
}

pub struct Logs {
    home: PathBuf,
    ino: Option<OwnedFd>,
    locks: Option<i32>,
    /// Folders watched for a log to appear.
    dirs: HashMap<i32, PathBuf>,
    own: HashMap<u32, Own>,
}

impl Logs {
    pub fn new(home: PathBuf) -> Logs {
        // SAFETY: inotify_init1 returns a new descriptor or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        let mut l = Logs {
            home,
            // SAFETY: fd is a new descriptor of our own.
            ino: (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) }),
            locks: None,
            dirs: HashMap::new(),
            own: HashMap::new(),
        };
        l.watch_locks();
        l
    }

    pub fn fd(&self) -> RawFd {
        self.ino.as_ref().map_or(-1, |f| f.as_raw_fd())
    }

    /// Codex says which process has which conversation (its lock folder: Codex 0.170 or so).
    pub fn has_locks(&self) -> bool {
        self.locks.is_some()
    }

    fn add(&self, path: &Path, mask: u32) -> Option<i32> {
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
        // SAFETY: adds a watch to our own inotify instance.
        let wd =
            unsafe { libc::inotify_add_watch(self.ino.as_ref()?.as_raw_fd(), c.as_ptr(), mask) };
        (wd >= 0).then_some(wd)
    }

    fn unwatch(&self, wd: i32) {
        if let Some(ino) = &self.ino {
            // SAFETY: removes a watch from our own inotify instance.
            unsafe { libc::inotify_rm_watch(ino.as_raw_fd(), wd) };
        }
    }

    /// Watches the lock folder, once Codex has made it.
    pub fn watch_locks(&mut self) {
        if self.locks.is_none() {
            self.locks = self.add(
                &self.home.join("thread-writer-locks"),
                libc::IN_CREATE | libc::IN_OPEN | libc::IN_ONLYDIR,
            );
        }
    }

    /// Whether a process runs its conversation itself.
    pub fn follows(&self, pid: u32) -> bool {
        self.own.contains_key(&pid)
    }

    pub fn forget(&mut self, pid: u32) {
        if let Some(o) = self.own.remove(&pid) {
            for l in o.logs {
                if l.wd >= 0 {
                    self.unwatch(l.wd);
                }
            }
        }
        self.drop_dirs();
    }

    /// Looks at which conversations a Codex terminal holds itself, and follows their logs.
    pub fn look(&mut self, pid: u32, now: i64) {
        let (mut locks, mut logs) = (vec![], vec![]);
        for e in std::fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let Ok(to) = std::fs::read_link(e.path()) else {
                continue;
            };
            let Some(name) = to.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(id) = name.strip_suffix(".lock")
                && to
                    .parent()
                    .is_some_and(|d| d.ends_with("thread-writer-locks"))
            {
                locks.push(id.to_string());
            } else if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                logs.push(to);
            }
        }
        if locks.is_empty() {
            self.forget(pid);
            return;
        }
        let own = self.own.entry(pid).or_default();
        let gone: Vec<i32> = own
            .logs
            .extract_if(.., |l| !locks.contains(&l.id))
            .map(|l| l.wd)
            .collect();
        for id in locks {
            if !own.logs.iter().any(|l| l.id == id) {
                own.logs.push(Log {
                    grew: born(&id).unwrap_or(now),
                    id,
                    path: None,
                    wd: -1,
                    offset: 0,
                    rest: vec![],
                    told: Told::default(),
                    waits: false,
                    look_at: None,
                });
            }
        }
        for wd in gone.into_iter().filter(|wd| *wd >= 0) {
            self.unwatch(wd);
        }
        self.find(pid, &logs, now);
        self.drop_dirs();
    }

    /// Finds the logs a process's conversations write (made with the first prompt), and watches
    /// for those not there yet.
    fn find(&mut self, pid: u32, open: &[PathBuf], now: i64) {
        let Some(mut own) = self.own.remove(&pid) else {
            return;
        };
        for l in own.logs.iter_mut().filter(|l| l.path.is_none()) {
            let end = format!("-{}.jsonl", l.id);
            let named = |p: &Path| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(&end))
            };
            let day = self.day_of(&l.id);
            let path = open.iter().find(|p| named(p)).cloned().or_else(|| {
                std::fs::read_dir(day.as_ref()?)
                    .ok()?
                    .flatten()
                    .map(|e| e.path())
                    .find(|p| named(p))
            });
            match path {
                Some(p) => {
                    l.wd = self.add(&p, libc::IN_MODIFY).unwrap_or(-1);
                    l.read(&p, now);
                    // Written before this process started: a turn it was in died with the last.
                    let started = crate::sources::terminal::procfs::start_ms(pid, now);
                    if started.is_some_and(|s| l.grew < s) {
                        l.told.working = false;
                        l.told.call = None;
                    }
                    l.path = Some(p);
                }
                None => {
                    // The deepest folder there is on the way to it.
                    let mut d = day;
                    while let Some(p) = d {
                        if let Some(wd) =
                            self.add(&p, libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_ONLYDIR)
                        {
                            self.dirs.insert(wd, p);
                            break;
                        }
                        if p == self.home {
                            break;
                        }
                        d = p.parent().map(Path::to_path_buf);
                    }
                }
            }
        }
        for l in &mut own.logs {
            l.check();
        }
        self.own.insert(pid, own);
    }

    /// The folder of a conversation's log: by the local date it began.
    fn day_of(&self, id: &str) -> Option<PathBuf> {
        let at = jiff::Timestamp::from_millisecond(born(id)?).ok()?;
        let d = at.to_zoned_datetime(jiff::tz::TimeZone::system()).date();
        Some(self.home.join(format!(
            "sessions/{:04}/{:02}/{:02}",
            d.year(),
            d.month(),
            d.day()
        )))
    }

    /// Folders no log is awaited in any more.
    fn drop_dirs(&mut self) {
        if self.dirs.is_empty()
            || self
                .own
                .values()
                .any(|o| o.logs.iter().any(|l| l.path.is_none()))
        {
            return;
        }
        for wd in std::mem::take(&mut self.dirs).into_keys() {
            self.unwatch(wd);
        }
    }

    /// Reads what the watches say.
    pub fn events(&mut self, now: i64) -> Heard {
        let mut heard = Heard::default();
        let Some(ino) = &self.ino else { return heard };
        let (mut made, mut grew) = (false, vec![]);
        for (wd, mask, _) in super::read_inotify(ino.as_raw_fd()) {
            if mask & libc::IN_Q_OVERFLOW != 0 {
                heard.opened = true;
                made = true;
            } else if Some(wd) == self.locks {
                heard.opened = true;
                if mask & libc::IN_IGNORED != 0 {
                    self.locks = None;
                }
            } else if self.dirs.contains_key(&wd) {
                made = true;
                if mask & libc::IN_IGNORED != 0 {
                    self.dirs.remove(&wd);
                }
            } else if !grew.contains(&wd) {
                grew.push(wd);
            }
        }
        if made {
            let waiting: Vec<u32> = self
                .own
                .iter()
                .filter(|(_, o)| o.logs.iter().any(|l| l.path.is_none()))
                .map(|(p, _)| *p)
                .collect();
            for pid in waiting {
                self.find(pid, &[], now);
                heard.changed = true;
            }
            self.drop_dirs();
        }
        // Told of only what others can see: a tool call that starts or ends is no news.
        let seen = |l: &Log| (l.status(), l.limit(), l.told.working, l.told.named);
        for o in self.own.values_mut() {
            if !o.logs.iter().any(|l| grew.contains(&l.wd)) {
                continue;
            }
            let shown = o.main().map(|l| l.wd);
            for l in o.logs.iter_mut().filter(|l| grew.contains(&l.wd)) {
                let Some(p) = l.path.clone() else { continue };
                let was = (seen(l), l.told.call.clone());
                l.read(&p, now);
                if l.told.call != was.1 || seen(l) != was.0 {
                    l.check();
                }
                heard.changed |= seen(l) != was.0;
            }
            heard.changed |= o.main().map(|l| l.wd) != shown;
        }
        heard
    }

    /// When a command that may wait for you is looked at next.
    pub fn look_at(&self) -> Option<Instant> {
        self.own
            .values()
            .flat_map(|o| &o.logs)
            .filter_map(|l| l.look_at)
            .min()
    }

    /// Looks at the commands that are due; whether one began or stopped waiting for you.
    pub fn due(&mut self) -> bool {
        let t = Instant::now();
        let mut changed = false;
        for (pid, o) in self.own.iter_mut() {
            for l in &mut o.logs {
                if l.look_at.is_some_and(|at| at <= t) {
                    let was = l.waits;
                    l.waits = l.waiting(*pid);
                    l.look_at = Some(t + ASK_AGAIN);
                    l.check();
                    changed |= l.waits != was;
                }
            }
        }
        changed
    }

    /// What a session that runs itself does.
    pub fn status(&self, pid: u32) -> Option<Status> {
        let o = self.own.get(&pid)?;
        let status = o.main().map_or(Status::Idle, Log::status);
        if status != Status::Working {
            return Some(status);
        }
        // Its subagent asks you while it waits for it.
        let asks = (o.logs.iter())
            .filter(|l| l.told.parent.is_some())
            .map(Log::status)
            .find(|s| matches!(s, Status::Approval | Status::Answer));
        Some(asks.unwrap_or(status))
    }

    /// The conversation on screen in a session that runs itself.
    pub fn talk(&self, pid: u32) -> Option<String> {
        self.own.get(&pid)?.main().map(|l| l.id.clone())
    }

    /// When the usage limit a session's turn stopped on resets (Some(None): not known).
    pub fn limit(&self, pid: u32) -> Option<Option<i64>> {
        self.own.get(&pid)?.main()?.limit()
    }

    /// Every conversation a process runs, by its id.
    pub fn threads(&self, pid: u32) -> Vec<(String, Thread)> {
        let Some(o) = self.own.get(&pid) else {
            return vec![];
        };
        o.logs
            .iter()
            .filter(|l| l.path.is_some())
            .map(|l| {
                let t = Thread {
                    cwd: l.told.cwd.clone(),
                    app: super::codex::from_app(&l.told.originator),
                    status: l.status(),
                    limit: l.limit(),
                    parent: l.told.parent.clone(),
                    name: l.told.nickname.clone(),
                    recent: l.grew,
                    fresh: false,
                    log: l.path.clone().unwrap_or_default(),
                };
                (l.id.clone(), t)
            })
            .collect()
    }

    /// The subagents of a session that runs itself.
    pub fn subs(&self, pid: u32) -> Vec<Sub> {
        self.own
            .get(&pid)
            .map(|o| {
                o.logs
                    .iter()
                    .filter(|l| l.told.parent.is_some())
                    .map(|l| Sub {
                        id: l.id.clone(),
                        name: l.told.nickname.clone(),
                        working: l.told.working,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Own {
    /// The conversation on screen: not a subagent's, and the one that last went on.
    fn main(&self) -> Option<&Log> {
        self.logs
            .iter()
            .filter(|l| l.told.parent.is_none())
            .max_by_key(|l| (l.grew, l.path.is_some()))
    }
}

impl Log {
    /// Keeps the start of a line that goes on in the next piece read: what it is comes first, and
    /// a line can hold megabytes (a picture, a long output).
    fn keep(&mut self, part: &[u8]) {
        let room = LINE_MAX.saturating_sub(self.rest.len());
        self.rest.extend_from_slice(&part[..part.len().min(room)]);
    }

    fn status(&self) -> Status {
        match &self.told {
            t if !t.working && t.failed => Status::Error,
            t if !t.working => t.question().unwrap_or(Status::Idle),
            t if t.call.as_ref().is_some_and(|c| c.asks) => Status::Answer,
            // It asked, and sleeps until the answer comes.
            t if t.asked && t.slept => Status::Answer,
            t if self.waits || t.call.as_ref().is_some_and(|c| c.begs) => Status::Approval,
            _ => Status::Working,
        }
    }

    fn limit(&self) -> Option<Option<i64>> {
        (self.told.failed && self.told.limited).then_some(self.told.resets)
    }

    /// A command that asks for more than the sandbox gives waits for you until it runs: looked
    /// at a moment later (see due).
    fn check(&mut self) {
        if self.told.may_wait() {
            if self.look_at.is_none() {
                self.look_at = Some(Instant::now() + ASK_FIRST);
            }
        } else {
            self.look_at = None;
            self.waits = false;
        }
    }

    /// Whether nothing the process started since the call runs: the command waits for you.
    fn waiting(&self, pid: u32) -> bool {
        use crate::sources::terminal::procfs;
        let Some(at) = self.told.call.as_ref().map(|c| c.at) else {
            return false;
        };
        let Some(up) = procfs::uptime_secs() else {
            return false;
        };
        // SAFETY: reads a system constant.
        let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
        let ago = (super::now_ms() - at) as f64 / 1000.0 + 1.0;
        let since = ((up - ago).max(0.0) * tck) as u64;
        !crate::sources::terminal::procfs::started(pid)
            .into_iter()
            .filter_map(procfs::stat)
            .any(|s| s.start >= since && s.comm != "systemd-inhibit")
    }

    /// Reads what the log gained (its end, at first).
    fn read(&mut self, path: &Path, now: i64) {
        let Ok(mut f) = crate::sources::claude::open_read_only(path) else {
            return;
        };
        let Ok(md) = f.metadata() else { return };
        let len = md.len();
        if self.path.is_none() {
            // First its first line (whose it is), then its end.
            let mut first = vec![0u8; CHUNK];
            let n = f.read(&mut first).unwrap_or(0);
            if let Some(e) = first[..n].iter().position(|b| *b == b'\n') {
                self.told.line(&first[..e], now);
            }
            self.offset = len.saturating_sub(TAIL);
            self.grew = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(now, |d| d.as_millis() as i64);
        } else {
            self.grew = now;
        }
        if self.offset > len {
            self.offset = 0;
            self.rest.clear();
        }
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = vec![0u8; CHUNK.min((len - self.offset) as usize + 1)];
        loop {
            let n = match f.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            self.offset += n as u64;
            let mut at = 0;
            while let Some(e) = buf[at..n].iter().position(|b| *b == b'\n') {
                if self.rest.is_empty() {
                    self.told.line(&buf[at..at + e], now);
                } else {
                    self.keep(&buf[at..at + e]);
                    self.told.line(&std::mem::take(&mut self.rest), now);
                }
                at += e + 1;
            }
            self.keep(&buf[at..n]);
        }
        // So long a turn that its start is further back: it is still going.
        if self.path.is_none() && len > TAIL && !self.told.turns {
            self.told.working = true;
        }
    }
}

/// The most of one line that is kept.
const LINE_MAX: usize = 1 << 20;

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01a29c4c-499f-7ab1-94b9-2bd67bb07fa8";

    fn ev(kind: &str) -> String {
        format!(
            r#"{{"timestamp":"t","ordinal":1,"type":"event_msg","payload":{{"type":"{kind}"}}}}"#
        )
    }
    fn item(kind: &str, more: &str) -> String {
        format!(
            r#"{{"timestamp":"t","ordinal":1,"type":"response_item","payload":{{"type":"{kind}","call_id":"c1"{more}}}}}"#
        )
    }

    #[test]
    fn a_log_says_when_a_turn_starts_waits_and_ends() {
        let mut t = Told::default();
        t.line(ev("task_started").as_bytes(), 1);
        assert!(t.working && !t.may_wait());
        // Words in a message are not events, whatever they say.
        t.line(
            item(
                "message",
                r#","content":[{"text":"\"type\":\"task_complete\""}]"#,
            )
            .as_bytes(),
            2,
        );
        assert!(t.working);
        t.line(
            item(
                "custom_tool_call",
                r#","name":"exec","input":"sandbox_permissions:\"require_escalated\"""#,
            )
            .as_bytes(),
            3,
        );
        assert!(t.may_wait());
        t.line(item("custom_tool_call_output", "").as_bytes(), 4);
        assert!(!t.may_wait() && t.working);
        t.line(
            item("function_call", r#","name":"request_user_input""#).as_bytes(),
            5,
        );
        assert!(t.call.as_ref().unwrap().asks);
        t.line(
            item(
                "custom_tool_call",
                r#","name":"exec","input":"await tools.permissions__request_permissions({})""#,
            )
            .as_bytes(),
            5,
        );
        assert!(t.call.as_ref().unwrap().begs && !t.may_wait());
        t.line(ev("turn_aborted").as_bytes(), 6);
        assert!(!t.working && t.call.is_none());
        // Codex told never to ask doesn't.
        t.line(ev("task_started").as_bytes(), 7);
        t.line(
            br#"{"type":"turn_context","payload":{"approval_policy":"never"}}"#,
            8,
        );
        t.line(
            item("custom_tool_call", r#","input":"require_escalated""#).as_bytes(),
            9,
        );
        assert!(!t.may_wait());
    }

    #[test]
    fn a_turn_that_ends_with_a_question_says_so() {
        let dir = std::env::temp_dir().join(format!("at-asked-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("rollout-x.jsonl");
        let says = |t: &str| item("message", &format!(r#","role":"assistant","text":"{t}""#));
        let card = r":::question_for_user{}\n\n### Red or blue?";
        let call = item("function_call", r#","name":"request_user_input_async""#);
        let (start, end) = (ev("task_started"), ev("task_complete"));
        let ends = |lines: &[&str]| {
            std::fs::write(&log, lines.join("\n") + "\n").unwrap();
            asked(&log).is_some()
        };
        assert!(ends(&[&start, &says(card), &end]));
        assert_eq!(asked(&log), Some(Status::Card));
        assert!(ends(&[
            &start,
            &says(&format!("One thing:\\n{card}")),
            &end
        ]));
        assert!(ends(&[&start, &call, &says("Question sent."), &end]));
        assert_eq!(asked(&log), Some(Status::Asked));
        assert!(!ends(&[&start, &says("done"), &end]));
        assert!(!ends(&[
            &start,
            &says("the :::question_for_user{} mark"),
            &end
        ]));
        // Yours, or a tool's output, that holds one: not asked by Codex.
        let yours = item("message", &format!(r#","role":"user","text":"{card}""#));
        assert!(!ends(&[&start, &yours, &end]));
        // Answered while it went on.
        assert!(!ends(&[&start, &call, &yours, &says("Cat."), &end]));
        // The next turn is about something else; one you stopped asks nothing.
        assert!(!ends(&[&start, &says(card), &end, &start, &end]));
        assert!(!ends(&[&start, &call, &ev("turn_aborted")]));
        // Much written since it asked; and one that only looks for the word in some code.
        let long = item(
            "function_call_output",
            &format!(r#","output":"{}""#, "x".repeat(300 << 10)),
        );
        assert!(ends(&[&start, &call, &long, &end]));
        assert!(!ends(&[&start, &call, &end, &start, &long, &end]));
        let greps = item(
            "custom_tool_call",
            r#","input":"rg request_user_input_async(""#,
        );
        assert!(!ends(&[&start, &greps, &end]));
        assert!(asked(&dir.join("none.jsonl")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_says_whose_it_is_and_when_a_used_up_plan_resets() {
        let mut t = Told::default();
        t.line(
            br#"{"type":"session_meta","payload":{"cwd":"/p/demo","originator":"Codex Desktop"}}"#,
            0,
        );
        assert_eq!((t.cwd.as_str(), t.parent.as_ref()), ("/p/demo", None));
        assert!(super::super::codex::from_app(&t.originator));
        let count = |p: f64| {
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":{p:.1},"resets_at":1797936478}},"secondary":{{"used_percent":10.0,"resets_at":1798338508}}}}}}}}"#
            )
        };
        t.line(ev("task_started").as_bytes(), 1);
        t.line(count(99.0).as_bytes(), 2);
        assert_eq!(t.resets, None);
        t.line(count(100.0).as_bytes(), 3);
        assert_eq!(t.resets, Some(1_797_936_478_000));
        t.line(
            br#"{"type":"event_msg","payload":{"type":"error","codex_error_info":"usage_limit_exceeded"}}"#,
            4,
        );
        t.line(ev("task_complete").as_bytes(), 5);
        assert!(t.failed && t.limited && !t.working);
        t.line(ev("task_started").as_bytes(), 6);
        assert!(!t.failed && !t.limited);
    }

    #[test]
    fn a_session_that_runs_itself_is_followed_through_its_lock_and_log() {
        let home = std::env::temp_dir().join(format!("at-codex-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("thread-writer-locks")).unwrap();
        let mut logs = Logs::new(home.clone());
        assert!(logs.has_locks());
        let me = std::process::id();
        // Its lock is held open by this very process.
        let _lock =
            std::fs::File::create(home.join(format!("thread-writer-locks/{ID}.lock"))).unwrap();
        assert!(logs.events(0).opened, "a conversation was opened");
        logs.look(me, 0);
        assert_eq!(logs.status(me), Some(Status::Idle), "no prompt yet");
        // The first prompt makes the day's folder and the log.
        let day = logs.day_of(ID).unwrap();
        std::fs::create_dir_all(&day).unwrap();
        let log = day.join(format!("rollout-2026-12-22T11-19-35-{ID}.jsonl"));
        std::fs::write(&log, ev("task_started") + "\n").unwrap();
        // Folder by folder, as they appear.
        for _ in 0..5 {
            logs.events(1);
        }
        assert_eq!(logs.status(me), Some(Status::Working));
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        use std::io::Write;
        // Half a line says nothing yet.
        let end = ev("task_complete") + "\n";
        f.write_all(&end.as_bytes()[..30]).unwrap();
        logs.events(2);
        assert_eq!(logs.status(me), Some(Status::Working));
        f.write_all(&end.as_bytes()[30..]).unwrap();
        assert!(logs.events(3).changed);
        assert_eq!(logs.status(me), Some(Status::Idle));
        // A subagent's log is not the session's own.
        let sub = "01a29c51-071e-7a83-9867-b85710dd7c7d";
        let _lock2 =
            std::fs::File::create(home.join(format!("thread-writer-locks/{sub}.lock"))).unwrap();
        let day2 = logs.day_of(sub).unwrap();
        std::fs::create_dir_all(&day2).unwrap();
        std::fs::write(
            day2.join(format!("rollout-x-{sub}.jsonl")),
            format!(
                "{}\n{}\n{}\n",
                r#"{"type":"session_meta","payload":{"parent_thread_id":"p","agent_nickname":"Boyle"}}"#,
                r#"{"type":"session_meta","payload":{"id":"p"}}"#,
                ev("task_started")
            ),
        )
        .unwrap();
        logs.look(me, 4);
        assert_eq!(logs.status(me), Some(Status::Idle));
        assert_eq!(
            logs.subs(me),
            vec![Sub {
                id: sub.into(),
                name: "Boyle".into(),
                working: true
            }]
        );
        // Each conversation of a server the ChatGPT app runs, with where it is and whose.
        let t: HashMap<String, Thread> = logs.threads(me).into_iter().collect();
        assert_eq!(t.len(), 2);
        assert_eq!(t[sub].parent.as_deref(), Some("p"));
        assert_eq!(t[sub].status, Status::Working);
        assert!(!t[ID].app && t[ID].status == Status::Idle);
        // Its subagent asks you: so does the session while it waits for it, not once it ended.
        let more = |p: &std::path::Path, l: String| {
            let mut f = std::fs::OpenOptions::new().append(true).open(p).unwrap();
            f.write_all((l + "\n").as_bytes()).unwrap();
        };
        let ask = item("function_call", r#","name":"request_user_input""#);
        let sub_log = day2.join(format!("rollout-x-{sub}.jsonl"));
        more(&sub_log, ask);
        logs.events(5);
        assert_eq!(logs.status(me), Some(Status::Idle));
        more(&log, ev("task_started"));
        logs.events(6);
        assert_eq!(logs.status(me), Some(Status::Answer));
        // A line of megabytes is told by its start, and only that is kept.
        let big = "x".repeat(3 * LINE_MAX);
        more(
            &sub_log,
            item("function_call_output", &format!(r#","output":"{big}""#)),
        );
        logs.events(7);
        assert_eq!(logs.status(me), Some(Status::Working));
        assert!(logs.own[&me].logs.iter().all(|l| l.rest.capacity() == 0));
        // It asks without waiting there, then sleeps until the answer comes; it ends without one.
        let call = |name: &str| item("function_call", &format!(r#","name":"{name}""#));
        let mut then = |l: String| {
            more(&log, l);
            logs.events(8);
            logs.status(me).unwrap()
        };
        assert_eq!(then(call("sleep")), Status::Working);
        assert_eq!(then(call("request_user_input_async")), Status::Working);
        assert_eq!(then(call("sleep")), Status::Answer);
        // (Between two sleeps too: one wait, told of once.)
        let woke = item("function_call_output", r#","output":"""#);
        assert_eq!(then(woke), Status::Answer);
        assert_eq!(then(call("exec_command")), Status::Working, "it went on");
        assert_eq!(then(ev("task_complete")), Status::Asked);
        assert_eq!(then(ev("task_started")), Status::Working);
        then(call("request_user_input_async"));
        assert_eq!(then(call("sleep")), Status::Answer);
        let yours = item("message", r#","role":"user","text":"Cat""#);
        assert_eq!(then(yours), Status::Working);
        assert_eq!(then(ev("task_complete")), Status::Idle);
        logs.forget(me);
        assert_eq!(logs.status(me), None);
        let _ = std::fs::remove_dir_all(&home);
    }
}
