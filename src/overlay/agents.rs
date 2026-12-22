//! The subagents a Claude Code session sends out, from the files Claude Code keeps for each one:
//! <config>/projects/<project>/<session id>/subagents/agent-<id>.meta.json appears when an agent
//! starts (its type, its task, how deep it runs) and is written again with "finished": true when
//! it is done, or "stoppedByUser": true when you stop it. An agent stopped another way (by the
//! session's own TaskStop) gets no such line: its transcript beside the file then ends with an
//! "[Request interrupted by user]" line, so the end of that transcript is looked at too (its last
//! few KB, only while the agent is on screen and working). Nested agents (an agent's own agents)
//! land in the same folder. Nothing else of what an agent says is read.
//!
//! Watched like the session status: inotify on the folders on the way there (the projects
//! folder until the project's appears, the project's until the session's, the session's until
//! its subagents folder), so nothing is polled and a new agent shows the moment its file lands.

use super::sessions::Record;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

/// A file larger than this is not Claude Code's.
const META_MAX: u64 = 64 << 10;
/// How much of the end of an agent's transcript is read to see whether it was stopped.
const TAIL_MAX: u64 = 8 << 10;
/// The line Claude Code ends a stopped agent's transcript with.
const INTERRUPTED: &str = "[Request interrupted by user";
/// A workflow run's journal, beside its agents' files.
const JOURNAL: &str = "journal.jsonl";
/// A workflow journal is read this much at a time.
const JOURNAL_CHUNK: u64 = 4 << 20;
/// What a workflow's agents are called when their file has no task.
const WORKFLOW_LABEL: &str = "Workflow step";
/// Folders inside subagents/ (workflow runs) are followed this deep.
const DEPTH_MAX: usize = 6;
/// A finished agent celebrates this long, then fades out in FADE_MS (a stopped one only fades).
pub const CELEBRATE_MS: i64 = 1600;
pub const FADE_MS: i64 = 350;

/// One agent's file, as Claude Code writes it (only the fields used here).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Meta {
    pub agent_type: Option<String>,
    pub description: Option<String>,
    pub finished: Option<bool>,
    pub stopped_by_user: Option<bool>,
    pub swept_by_stop: Option<bool>,
    pub spawn_depth: Option<u32>,
}

impl Meta {
    fn end(&self) -> Option<End> {
        if self.finished == Some(true) {
            Some(End::Finished)
        } else if self.stopped_by_user == Some(true) || self.swept_by_stop == Some(true) {
            Some(End::Stopped)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Finished,
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Agent {
    pub id: String,
    /// Its type ("general-purpose", "Explore", ...).
    pub kind: String,
    /// The task it was given, in a few words.
    pub what: String,
    /// 1 for the session's own agents, 2 for theirs, ...
    pub depth: u32,
    /// When it started (ms).
    pub since: i64,
    /// How and when it ended (ms); it stays on screen a moment after.
    pub end: Option<(End, i64)>,
}

impl Agent {
    /// When it leaves the screen (ms), once it ended.
    pub fn gone_at(&self) -> Option<i64> {
        self.end.map(|(e, at)| match e {
            End::Finished => at + CELEBRATE_MS + FADE_MS,
            End::Stopped => at + FADE_MS,
        })
    }
}

/// The agents of one session. Pure: fed the files as they are read.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Crew {
    pub agents: BTreeMap<String, Agent>,
}

impl Crew {
    /// Applies an agent's file. mtime: when it was last written (ms); started: when the
    /// session's process started (an unfinished file from before is left over from an earlier
    /// run). live: it was just written (not the first look at the folder), so a new agent
    /// arrives now, and one that already ended still shows itself ending.
    pub fn apply(
        &mut self,
        id: &str,
        m: &Meta,
        mtime: i64,
        started: i64,
        now: i64,
        live: bool,
    ) -> bool {
        let end = m.end();
        match self.agents.get_mut(id) {
            Some(a) => {
                if a.end.is_none()
                    && let Some(e) = end
                {
                    a.end = Some((e, now));
                    return true;
                }
                false
            }
            None => {
                if (end.is_some() && !live) || mtime < started - 1000 {
                    return false;
                }
                let since = if live { now } else { mtime.min(now) };
                self.agents.insert(
                    id.to_string(),
                    Agent {
                        id: id.to_string(),
                        kind: m.agent_type.clone().unwrap_or_default(),
                        what: match m.description.as_deref().map(str::trim) {
                            Some(d) if !d.is_empty() => d.to_string(),
                            _ if m.agent_type.as_deref() == Some("workflow-subagent") => {
                                WORKFLOW_LABEL.to_string()
                            }
                            _ => String::new(),
                        },
                        depth: m.spawn_depth.unwrap_or(1),
                        since,
                        end: end.map(|e| (e, now)),
                    },
                );
                true
            }
        }
    }

    /// The agent's file went away: it is over.
    pub fn removed(&mut self, id: &str, now: i64) -> bool {
        match self.agents.get_mut(id) {
            Some(a) if a.end.is_none() => {
                a.end = Some((End::Stopped, now));
                true
            }
            _ => false,
        }
    }

    /// Drops agents that have left the screen.
    pub fn prune(&mut self, now: i64) -> bool {
        let before = self.agents.len();
        self.agents
            // (One that ended later than now did before the clock was set back.)
            .retain(|_, a| {
                a.end.is_none_or(|(_, at)| at <= now) && a.gone_at().is_none_or(|t| t > now)
            });
        self.agents.len() != before
    }

    /// When the next agent leaves the screen.
    pub fn next_gone(&self) -> Option<i64> {
        self.agents.values().filter_map(Agent::gone_at).min()
    }

    /// Working (not ended) agents.
    pub fn working(&self) -> usize {
        self.agents.values().filter(|a| a.end.is_none()).count()
    }

    /// On screen, in the order they started.
    pub fn shown(&self) -> Vec<Agent> {
        let mut v: Vec<Agent> = self.agents.values().cloned().collect();
        v.sort_by(|a, b| a.since.cmp(&b.since).then(a.id.cmp(&b.id)));
        v
    }
}

/// "agent-a5c70b4a7b22d1fea.meta.json" -> "a5c70b4a7b22d1fea"
pub fn meta_id(name: &str) -> Option<&str> {
    let id = name.strip_prefix("agent-")?.strip_suffix(".meta.json")?;
    (!id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(id)
}

/// Claude Code's folder name for a project: each character but a-z, A-Z and 0-9 becomes "-"
/// (one per UTF-16 unit, as Claude Code counts them). A very long path is cut and given a hash
/// instead: such a folder is found by looking for the session's transcript.
pub fn project_key(cwd: &str) -> String {
    let mut k = String::with_capacity(cwd.len());
    for c in cwd.chars() {
        if c.is_ascii_alphanumeric() {
            k.push(c);
        } else {
            for _ in 0..c.len_utf16() {
                k.push('-');
            }
        }
    }
    k
}

/// "agent-a5c70b4a7b22d1fea.jsonl" -> "a5c70b4a7b22d1fea" (the agent's transcript)
pub fn transcript_id(name: &str) -> Option<&str> {
    let id = name.strip_prefix("agent-")?.strip_suffix(".jsonl")?;
    meta_id(&format!("agent-{id}.meta.json"))
        .is_some()
        .then_some(id)
}

/// The transcript's last line says the agent was interrupted: it was stopped. Only the last few
/// KB are read, and only that line's type and text are looked at.
fn interrupted(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = crate::sources::claude::open_read_only(path) else {
        return false;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    if f.seek(SeekFrom::Start(len.saturating_sub(TAIL_MAX)))
        .is_err()
    {
        return false;
    }
    let mut buf = Vec::new();
    if f.take(TAIL_MAX).read_to_end(&mut buf).is_err() {
        return false;
    }
    ends_interrupted(&buf)
}

/// The last turn of a transcript's tail is a user turn "[Request interrupted by user...]". Lines
/// of Claude Code's bookkeeping after it (any type but "user" and "assistant") are passed over.
fn ends_interrupted(tail: &[u8]) -> bool {
    let text = String::from_utf8_lossy(tail);
    if !text.contains(INTERRUPTED) {
        return false;
    }
    for line in text.trim_end().rsplit('\n') {
        if line.trim().is_empty() {
            continue;
        }
        // A half-written line: the agent is still writing.
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        match v.get("type").and_then(|t| t.as_str()) {
            Some("user") => return user_interrupted(&v),
            Some("assistant") => return false,
            _ => {}
        }
    }
    false
}

/// A user turn whose text starts with "[Request interrupted by user".
fn user_interrupted(v: &serde_json::Value) -> bool {
    let content = v.pointer("/message/content");
    let texts: Vec<&str> = match content {
        Some(serde_json::Value::String(s)) => vec![s.as_str()],
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect(),
        _ => Vec::new(),
    };
    texts.iter().any(|t| t.starts_with(INTERRUPTED))
}

/// One line of a workflow run's journal.jsonl (only the fields used here).
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct JournalLine {
    r#type: String,
    agent_id: String,
}

/// What a journal's lines say: an agent's "result" ended it (finished), its "failed" stopped it.
fn parse_journal(buf: &[u8]) -> Vec<(String, End)> {
    buf.split(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice::<JournalLine>(l).ok())
        .filter(|j| !j.agent_id.is_empty())
        .filter_map(|j| match j.r#type.as_str() {
            "result" => Some((j.agent_id, End::Finished)),
            "failed" => Some((j.agent_id, End::Stopped)),
            _ => None,
        })
        .collect()
}

/// The ends a workflow journal gained since *offset (which then moves past the complete lines
/// read). A journal shorter than the offset was replaced: it is read from the start.
fn read_journal(path: &Path, offset: &mut u64) -> Vec<(String, End)> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = crate::sources::claude::open_read_only(path) else {
        return Vec::new();
    };
    let Ok(md) = f.metadata() else {
        return Vec::new();
    };
    if !md.is_file() {
        return Vec::new();
    }
    if *offset > md.len() {
        *offset = 0;
    }
    let mut out = Vec::new();
    loop {
        if f.seek(SeekFrom::Start(*offset)).is_err() {
            break;
        }
        let mut buf = Vec::new();
        if (&mut f).take(JOURNAL_CHUNK).read_to_end(&mut buf).is_err() {
            break;
        }
        let full = buf.len() as u64 >= JOURNAL_CHUNK;
        // Only whole lines count; a line longer than a chunk is skipped.
        let used = match buf.iter().rposition(|b| *b == b'\n') {
            Some(i) => i + 1,
            None if full => buf.len(),
            None => 0,
        };
        out.extend(parse_journal(&buf[..used]));
        *offset += used as u64;
        if !full || used == 0 {
            break;
        }
    }
    out
}

/// Reads one agent file: None when it isn't one (or is being replaced). Also its mtime (ms).
fn read_meta(path: &Path) -> Option<(Meta, i64)> {
    let f = crate::sources::claude::open_read_only(path).ok()?;
    let md = f.metadata().ok()?;
    if !md.is_file() || md.len() > META_MAX {
        return None;
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::Read::take(f, META_MAX), &mut text).ok()?;
    let m: Meta = serde_json::from_str(&text).ok()?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64);
    Some((m, mtime))
}

/// What a watched folder is to us.
#[derive(Debug, Clone, PartialEq)]
enum Role {
    /// <config>/projects: waiting for a project's folder to appear.
    Projects,
    /// <config>/projects/<project>: waiting for a session's transcript or folder.
    Project,
    /// <project>/<session id>: waiting for its subagents folder.
    Session(u32),
    /// subagents/ (or a folder inside it): the agents' files.
    Agents(u32, usize),
}

#[derive(Debug)]
struct Tracked {
    sid: String,
    /// <config>/projects
    root: PathBuf,
    /// The project folder's usual name.
    key: String,
    /// The project folder the session's transcript is in, once found.
    project: Option<PathBuf>,
    /// When the session's process started (ms).
    started: i64,
    crew: Crew,
    /// How far each workflow journal has been read.
    journals: HashMap<PathBuf, u64>,
    /// Workflow agents their journal says ended (before or after their file is read).
    ended: HashMap<String, End>,
}

/// Follows the agents of every session.
pub struct Watcher {
    ino: Option<OwnedFd>,
    watches: HashMap<i32, (PathBuf, Role)>,
    sessions: HashMap<u32, Tracked>,
}

impl Default for Watcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Watcher {
    pub fn new() -> Watcher {
        // SAFETY: inotify_init1 returns a new descriptor or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        Watcher {
            ino: (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) }),
            watches: HashMap::new(),
            sessions: HashMap::new(),
        }
    }

    pub fn fd(&self) -> RawFd {
        self.ino.as_ref().map_or(-1, |f| f.as_raw_fd())
    }

    /// The agents of a session, if any are on screen.
    /// The session's transcript: in its project folder once found, else where it usually is.
    pub fn transcript(&self, pid: u32) -> Option<PathBuf> {
        let t = self.sessions.get(&pid)?;
        let dir = t.project.clone().unwrap_or_else(|| t.root.join(&t.key));
        Some(dir.join(format!("{}.jsonl", t.sid)))
    }

    pub fn crew(&self, pid: u32) -> Option<&Crew> {
        self.sessions.get(&pid).map(|t| &t.crew)
    }

    /// Follows a session (again after /clear gave it a new id). root: the projects folder of
    /// the Claude config it runs under. live: its status was just written.
    pub fn track(&mut self, r: &Record, root: PathBuf, live: bool, now: i64) -> bool {
        let (pid, sid, cwd) = (r.pid, r.session_id.as_str(), r.cwd.as_str());
        let started = r.started_at.unwrap_or(0);
        if sid.is_empty() || cwd.is_empty() {
            return false;
        }
        let mut changed = false;
        let mut live = live;
        match self.sessions.get(&pid) {
            Some(t) if t.sid == sid => {
                if t.project.is_some() {
                    return false;
                }
            }
            Some(_) => {
                changed = self.forget(pid);
                // Another conversation of the same process (/clear, or /resume of an earlier
                // one): the agents already in its folder are its past, not news (agents that
                // ended there don't celebrate again).
                live = false;
            }
            None => {}
        }
        self.sessions.entry(pid).or_insert_with(|| Tracked {
            sid: sid.to_string(),
            root,
            key: project_key(cwd),
            project: None,
            started,
            crew: Crew::default(),
            journals: HashMap::new(),
            ended: HashMap::new(),
        });
        self.find_project(pid, live, now) || changed
    }

    /// The session ended: its agents go with it.
    pub fn forget(&mut self, pid: u32) -> bool {
        let Some(t) = self.sessions.remove(&pid) else {
            return false;
        };
        let mine: Vec<i32> = self
            .watches
            .iter()
            .filter(|(_, (_, r))| matches!(r, Role::Session(p) | Role::Agents(p, _) if *p == pid))
            .map(|(wd, _)| *wd)
            .collect();
        for wd in mine {
            self.unwatch(wd);
        }
        self.drop_unused();
        // The same conversation in another tab: its folder is still watched, for that one.
        let other = (self.sessions.iter())
            .find(|(_, o)| o.sid == t.sid && o.project == t.project)
            .map(|(p, _)| *p);
        if let (Some(other), Some(project)) = (other, &t.project) {
            self.enter_session(other, &project.join(&t.sid), false, crate::util::now_ms());
        }
        !t.crew.agents.is_empty()
    }

    /// Projects and project folders no session waits on any more.
    fn drop_unused(&mut self) {
        let unused: Vec<i32> = self
            .watches
            .iter()
            .filter(|(_, (path, role))| match role {
                Role::Projects => !self
                    .sessions
                    .values()
                    .any(|t| t.project.is_none() && t.root == *path),
                Role::Project => !self.sessions.values().any(|t| {
                    t.project.as_deref() == Some(path.as_path())
                        || (t.project.is_none() && t.root.join(&t.key) == *path)
                }),
                _ => false,
            })
            .map(|(wd, _)| *wd)
            .collect();
        for wd in unused {
            self.unwatch(wd);
        }
    }

    fn unwatch(&mut self, wd: i32) {
        if self.watches.remove(&wd).is_some()
            && let Some(ino) = &self.ino
        {
            // SAFETY: removes a watch from our own inotify instance.
            unsafe { libc::inotify_rm_watch(ino.as_raw_fd(), wd) };
        }
    }

    fn watch(&mut self, dir: &Path, role: Role) -> bool {
        if self.watches.values().any(|(p, r)| p == dir && *r == role) {
            return true;
        }
        let Some(ino) = &self.ino else { return false };
        let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
            return false;
        };
        let mask = match role {
            Role::Agents(..) => {
                libc::IN_CREATE
                    | libc::IN_MOVED_TO
                    | libc::IN_CLOSE_WRITE
                    | libc::IN_DELETE
                    | libc::IN_MOVED_FROM
            }
            _ => libc::IN_CREATE | libc::IN_MOVED_TO,
        } | libc::IN_ONLYDIR;
        // SAFETY: adds a watch on a folder to our own inotify instance.
        let wd = unsafe { libc::inotify_add_watch(ino.as_raw_fd(), c.as_ptr(), mask) };
        if wd < 0 {
            return false;
        }
        // The same folder watched for another role (two sessions of one project) shares the
        // descriptor: the more specific role is kept.
        match self.watches.get(&wd) {
            Some((_, Role::Session(_) | Role::Agents(..))) => {}
            _ => {
                self.watches.insert(wd, (dir.to_path_buf(), role));
            }
        }
        true
    }

    /// Finds the folder of the session's transcript and follows it down to its agents.
    fn find_project(&mut self, pid: u32, live: bool, now: i64) -> bool {
        let Some(t) = self.sessions.get(&pid) else {
            return false;
        };
        if t.project.is_some() {
            return false;
        }
        let (root, sid) = (t.root.clone(), t.sid.clone());
        let usual = root.join(&t.key);
        let has =
            |dir: &Path| dir.join(format!("{sid}.jsonl")).is_file() || dir.join(&sid).is_dir();
        let found = if has(&usual) {
            Some(usual.clone())
        } else {
            // Elsewhere: a long path's folder has a hash in its name.
            std::fs::read_dir(&root).ok().and_then(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .find(|p| p.is_dir() && has(p))
            })
        };
        match found {
            Some(project) => {
                if let Some(t) = self.sessions.get_mut(&pid) {
                    t.project = Some(project.clone());
                }
                self.drop_unused();
                self.watch(&project, Role::Project);
                self.enter_session(pid, &project.join(&sid), live, now)
            }
            None => {
                // Not written yet (no prompt yet): wait for it to appear.
                if usual.is_dir() {
                    self.watch(&usual, Role::Project);
                } else if root.is_dir() {
                    self.watch(&root, Role::Projects);
                }
                false
            }
        }
    }

    /// The session's own folder: follows it to subagents/ once that exists.
    fn enter_session(&mut self, pid: u32, dir: &Path, live: bool, now: i64) -> bool {
        if !dir.is_dir() || !self.watch(dir, Role::Session(pid)) {
            return false;
        }
        let agents = dir.join("subagents");
        if agents.is_dir() {
            self.enter_agents(pid, &agents, 0, live, now)
        } else {
            false
        }
    }

    /// A folder of agent files: watched, then read (what landed before the watch began).
    fn enter_agents(&mut self, pid: u32, dir: &Path, depth: usize, live: bool, now: i64) -> bool {
        if depth > DEPTH_MAX || !self.watch(dir, Role::Agents(pid, depth)) {
            return false;
        }
        let mut changed = false;
        let Ok(rd) = std::fs::read_dir(dir) else {
            return false;
        };
        // First, so the agents' files read below already know which ended.
        changed |= self.read_journal_of(pid, &dir.join(JOURNAL), now);
        for e in rd.flatten() {
            let path = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                changed |= self.enter_agents(pid, &path, depth + 1, live, now);
            } else if let Some(id) = e.file_name().to_str().and_then(meta_id) {
                changed |= self.read_agent(pid, &path, id, live, now);
            }
        }
        changed
    }

    fn read_agent(&mut self, pid: u32, path: &Path, id: &str, live: bool, now: i64) -> bool {
        let Some((mut m, mtime)) = read_meta(path) else {
            return false;
        };
        if m.end().is_none()
            && let Some(dir) = path.parent()
            && interrupted(&dir.join(format!("agent-{id}.jsonl")))
        {
            m.stopped_by_user = Some(true);
        }
        let Some(t) = self.sessions.get_mut(&pid) else {
            return false;
        };
        match t.ended.get(id) {
            Some(End::Finished) if m.end().is_none() => m.finished = Some(true),
            Some(End::Stopped) if m.end().is_none() => m.stopped_by_user = Some(true),
            _ => {}
        }
        t.crew.apply(id, &m, mtime, t.started, now, live)
    }

    /// A workflow's journal: what is new in it ends agents (those already known now, the others
    /// when their file is read). Journals only grow, so only the new bytes are read.
    fn read_journal_of(&mut self, pid: u32, path: &Path, now: i64) -> bool {
        let Some(t) = self.sessions.get_mut(&pid) else {
            return false;
        };
        let offset = t.journals.entry(path.to_path_buf()).or_insert(0);
        let mut changed = false;
        for (id, end) in read_journal(path, offset) {
            let end = *t.ended.entry(id.clone()).or_insert(end);
            if t.crew.agents.contains_key(&id) {
                let mut m = Meta::default();
                match end {
                    End::Finished => m.finished = Some(true),
                    End::Stopped => m.stopped_by_user = Some(true),
                }
                changed |= t.crew.apply(&id, &m, now, t.started, now, true);
            }
        }
        changed
    }

    /// Handles what inotify reported; true when an agent came, ended or went.
    pub fn events(&mut self, now: i64) -> bool {
        let Some(ino) = &self.ino else { return false };
        let events = super::read_inotify(ino.as_raw_fd());
        let mut changed = false;
        for (wd, mask, name) in events {
            if mask & libc::IN_Q_OVERFLOW != 0 {
                changed |= self.rescan(now);
                continue;
            }
            if mask & libc::IN_IGNORED != 0 {
                self.watches.remove(&wd);
                continue;
            }
            let Some((dir, role)) = self.watches.get(&wd).cloned() else {
                continue;
            };
            let is_dir = mask & libc::IN_ISDIR != 0;
            let gone = mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0;
            match role {
                Role::Projects | Role::Project => {
                    if gone {
                        continue;
                    }
                    let waiting: Vec<u32> = self
                        .sessions
                        .iter()
                        .filter(|(_, t)| match role {
                            Role::Projects => t.project.is_none() && is_dir && name == t.key,
                            _ => {
                                (t.project.is_none() || t.project.as_deref() == Some(dir.as_path()))
                                    && (name == t.sid || name == format!("{}.jsonl", t.sid))
                            }
                        })
                        .map(|(p, _)| *p)
                        .collect();
                    for pid in waiting {
                        if self.sessions.get(&pid).is_some_and(|t| t.project.is_none()) {
                            changed |= self.find_project(pid, true, now);
                        } else if is_dir {
                            changed |= self.enter_session(pid, &dir.join(&name), true, now);
                        }
                    }
                }
                Role::Session(of) => {
                    for pid in self.sharing(of) {
                        if !gone && is_dir && name == "subagents" {
                            changed |= self.enter_agents(pid, &dir.join(&name), 0, true, now);
                        }
                    }
                }
                Role::Agents(of, depth) => {
                    for pid in self.sharing(of) {
                        if is_dir {
                            if !gone {
                                changed |=
                                    self.enter_agents(pid, &dir.join(&name), depth + 1, true, now);
                            }
                        } else if name == JOURNAL {
                            if !gone {
                                changed |= self.read_journal_of(pid, &dir.join(&name), now);
                            } else if let Some(t) = self.sessions.get_mut(&pid) {
                                t.journals.remove(&dir.join(&name));
                            }
                        } else if let Some(id) = meta_id(&name) {
                            // Deleted or moved away: it is over, unless a file is there again by now
                            // (put back, or replaced: Claude Code's own rewrites rename a temporary
                            // file onto the name, which reports MOVED_TO, not MOVED_FROM).
                            let path = dir.join(&name);
                            if gone && !path.is_file() {
                                if let Some(t) = self.sessions.get_mut(&pid) {
                                    changed |= t.crew.removed(id, now);
                                }
                            } else {
                                changed |= self.read_agent(pid, &path, id, true, now);
                            }
                        } else if let Some(id) = transcript_id(&name)
                            && !gone
                            && self.sessions.get(&pid).is_some_and(|t| {
                                t.crew.agents.get(id).is_some_and(|a| a.end.is_none())
                            })
                            && interrupted(&dir.join(&name))
                            && let Some(t) = self.sessions.get_mut(&pid)
                        {
                            // A working agent's transcript was written: stopped without a word in
                            // its file (see the top of this file).
                            let stop = Meta {
                                stopped_by_user: Some(true),
                                ..Meta::default()
                            };
                            changed |= t.crew.apply(id, &stop, now, t.started, now, true);
                        }
                    }
                }
            }
        }
        changed
    }

    /// The sessions that share a session's folder, itself too: one conversation open in several
    /// tabs has one folder, and its files don't say whose an agent is.
    fn sharing(&self, pid: u32) -> Vec<u32> {
        let Some(of) = self.sessions.get(&pid) else {
            return vec![];
        };
        (self.sessions.iter())
            .filter(|(p, t)| **p == pid || (t.sid == of.sid && t.project == of.project))
            .map(|(p, _)| *p)
            .collect()
    }

    /// Events were lost (the queue overflowed): reads every agents folder again. Not as news: an
    /// agent that ended and left the screen before stays gone (one still on screen ends as
    /// usual).
    fn rescan(&mut self, now: i64) -> bool {
        let mut changed = false;
        // Folders made meanwhile are watched from now on.
        let all: Vec<(u32, PathBuf)> = (self.sessions.iter())
            .filter_map(|(p, t)| Some((*p, t.project.as_ref()?.join(&t.sid))))
            .collect();
        for (pid, dir) in all {
            changed |= self.enter_session(pid, &dir, false, now);
        }
        let dirs: Vec<(PathBuf, u32)> = self
            .watches
            .values()
            .filter_map(|(p, r)| match r {
                Role::Agents(pid, _) => Some((p, *pid)),
                _ => None,
            })
            .flat_map(|(p, of)| self.sharing(of).into_iter().map(|pid| (p.clone(), pid)))
            .collect();
        // Agents are read only from watched folders: one whose file is in none of its session's
        // (all read whole) went while the events were lost.
        let mut seen: HashMap<u32, Option<HashSet<String>>> = HashMap::new();
        for (dir, pid) in dirs {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                seen.insert(pid, None);
                continue;
            };
            changed |= self.read_journal_of(pid, &dir.join(JOURNAL), now);
            for e in rd.flatten() {
                if let Some(id) = e.file_name().to_str().and_then(meta_id) {
                    if let Some(ids) = seen.entry(pid).or_insert_with(|| Some(HashSet::new())) {
                        ids.insert(id.to_string());
                    }
                    changed |= self.read_agent(pid, &e.path(), id, false, now);
                }
            }
            seen.entry(pid).or_insert_with(|| Some(HashSet::new()));
        }
        for (pid, ids) in seen {
            let (Some(ids), Some(t)) = (ids, self.sessions.get_mut(&pid)) else {
                continue;
            };
            let went: Vec<String> = t
                .crew
                .agents
                .values()
                .filter(|a| a.end.is_none() && !ids.contains(&a.id))
                .map(|a| a.id.clone())
                .collect();
            for id in went {
                changed |= t.crew.removed(&id, now);
            }
        }
        changed
    }

    /// Drops agents that left the screen; true when one did.
    pub fn prune(&mut self, now: i64) -> bool {
        let mut changed = false;
        for t in self.sessions.values_mut() {
            changed |= t.crew.prune(now);
        }
        changed
    }

    /// When the next agent leaves the screen (ms).
    pub fn next_gone(&self) -> Option<i64> {
        self.sessions
            .values()
            .filter_map(|t| t.crew.next_gone())
            .min()
    }

    /// Working agents across all sessions.
    pub fn working(&self) -> usize {
        self.sessions.values().map(|t| t.crew.working()).sum()
    }

    #[cfg(test)]
    fn watched(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .watches
            .values()
            .map(|(p, r)| format!("{r:?} {}", p.display()))
            .collect();
        v.sort();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(json: &str) -> Meta {
        serde_json::from_str(json).unwrap()
    }

    fn rec(pid: u32, sid: &str, cwd: &str) -> Record {
        Record {
            pid,
            session_id: sid.into(),
            cwd: cwd.into(),
            started_at: Some(0),
            ..Default::default()
        }
    }

    #[test]
    fn reads_claude_codes_agent_files() {
        // As Claude Code 2.1.332 writes them: at the start, then when done or stopped.
        let start = meta(
            r#"{"agentType":"general-purpose","isBuiltIn":true,"description":"Count to ten",
            "toolUseId":"toolu_1","spawnDepth":1,"requestShape":"background","model":"m"}"#,
        );
        assert_eq!(start.end(), None);
        assert_eq!(start.agent_type.as_deref(), Some("general-purpose"));
        let done = meta(
            r#"{"agentType":"general-purpose","spawnDepth":2,"parentAgentId":"a1","finished":true}"#,
        );
        assert_eq!(done.end(), Some(End::Finished));
        assert_eq!(done.spawn_depth, Some(2));
        let stopped = meta(r#"{"agentType":"x","stoppedByUser":true}"#);
        assert_eq!(stopped.end(), Some(End::Stopped));
        let swept = meta(r#"{"agentType":"x","sweptByStop":true,"finished":null}"#);
        assert_eq!(swept.end(), Some(End::Stopped));
        assert_eq!(
            meta_id("agent-a5c70b4a7b22d1fea.meta.json"),
            Some("a5c70b4a7b22d1fea")
        );
        assert_eq!(meta_id("agent-a5c7.meta.json.tmp.54069297"), None);
        assert_eq!(meta_id("agent-a5c7.jsonl"), None);
        assert_eq!(meta_id("agent-.meta.json"), None);
        assert_eq!(meta_id("agent-../x.meta.json"), None);
    }

    #[test]
    fn project_folders_are_named_like_claude_codes() {
        assert_eq!(
            project_key("/home/u/projects/arch-tracker"),
            "-home-u-projects-arch-tracker"
        );
        assert_eq!(project_key("/tmp/a b/c.d_e"), "-tmp-a-b-c-d-e");
        // A character outside the BMP counts twice, as in JavaScript.
        assert_eq!(project_key("/x/\u{1F600}"), "-x---");
        assert_eq!(project_key("/x/\u{e9}"), "-x--");
    }

    #[test]
    fn an_agent_stopped_without_a_word_in_its_file_is_seen_in_its_transcript() {
        assert_eq!(
            transcript_id("agent-a5c70b4a7b22d1fea.jsonl"),
            Some("a5c70b4a7b22d1fea")
        );
        assert_eq!(transcript_id("agent-a5c7.meta.json"), None);
        assert_eq!(transcript_id("agent-.jsonl"), None);
        assert_eq!(transcript_id("agent-../x.jsonl"), None);

        let stop = br#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"working"}]}}
{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}
"#;
        assert!(ends_interrupted(stop));
        let tool = br#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}"#;
        assert!(ends_interrupted(tool));
        assert!(ends_interrupted(
            br#"{"type":"user","message":{"role":"user","content":"[Request interrupted by user]"}}"#
        ));
        // Still working: the interruption is not the last line, or it is only quoted.
        let resumed = br#"{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"again"}]}}"#;
        assert!(!ends_interrupted(resumed));
        assert!(!ends_interrupted(
            br#"{"type":"assistant","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#
        ));
        assert!(!ends_interrupted(
            br#"{"type":"user","message":{"content":[{"type":"text","text":"say [Request interrupted by user]"}]}}"#
        ));
        // A half-written last line, garbage, nothing.
        assert!(!ends_interrupted(
            br#"{"type":"user","message":{"content":[{"ty"#
        ));
        assert!(!ends_interrupted(b"\xff\xfe not json"));
        assert!(!ends_interrupted(b""));
        assert!(!interrupted(Path::new("/nonexistent/agent-a1.jsonl")));
    }

    #[test]
    fn bookkeeping_lines_after_an_interruption_do_not_hide_it() {
        let stop = r#"{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#;
        let tail = format!(
            "{stop}\n{{\"type\":\"api-request\"}}\n{{\"type\":\"system\",\"x\":1}}\n\n{{\"type\":\"last-prompt\"}}\n"
        );
        assert!(ends_interrupted(tail.as_bytes()));
        // Bookkeeping only, no interruption before it; or a real turn follows the interruption.
        assert!(!ends_interrupted(b"{\"type\":\"api-request\"}\n"));
        let resumed = format!(
            "{stop}\n{{\"type\":\"assistant\",\"message\":{{\"content\":[]}}}}\n{{\"type\":\"system\"}}\n"
        );
        assert!(!ends_interrupted(resumed.as_bytes()));
        // A half-written line after the bookkeeping: still writing.
        let half = format!("{stop}\n{{\"type\":\"api-req");
        assert!(!ends_interrupted(half.as_bytes()));
    }

    #[test]
    fn a_workflows_journal_ends_its_agents() {
        let j = b"{\"type\":\"started\",\"key\":\"k\",\"agentId\":\"a1\"}\n\
{\"type\":\"result\",\"key\":\"k\",\"agentId\":\"a1\",\"result\":\"ok\"}\n\
{\"type\":\"failed\",\"key\":\"k2\",\"agentId\":\"a2\"}\nnot json\n{\"type\":\"result\"}\n";
        assert_eq!(
            parse_journal(j),
            vec![
                ("a1".to_string(), End::Finished),
                ("a2".to_string(), End::Stopped)
            ]
        );

        let path = std::env::temp_dir().join(format!("at-journal-{}", std::process::id()));
        let line = |t: &str, id: &str| format!("{{\"type\":\"{t}\",\"agentId\":\"{id}\"}}\n");
        std::fs::write(
            &path,
            format!("{}{}", line("started", "a1"), line("result", "a1")),
        )
        .unwrap();
        let mut off = 0;
        assert_eq!(
            read_journal(&path, &mut off),
            vec![("a1".to_string(), End::Finished)]
        );
        let first = off;
        assert_eq!(
            read_journal(&path, &mut off),
            vec![],
            "nothing new, nothing read"
        );
        // Only the new bytes count; a half-written last line waits for its end.
        let mut s = std::fs::read_to_string(&path).unwrap();
        s.push_str(&line("failed", "a2"));
        s.push_str("{\"type\":\"result\",\"agentId\":\"a3");
        std::fs::write(&path, &s).unwrap();
        assert_eq!(
            read_journal(&path, &mut off),
            vec![("a2".to_string(), End::Stopped)]
        );
        assert!(off > first);
        s.push_str("\"}\n");
        std::fs::write(&path, &s).unwrap();
        assert_eq!(
            read_journal(&path, &mut off),
            vec![("a3".to_string(), End::Finished)]
        );
        // Replaced by a shorter journal: read from the start.
        std::fs::write(&path, line("result", "b1")).unwrap();
        assert_eq!(
            read_journal(&path, &mut off),
            vec![("b1".to_string(), End::Finished)]
        );
        let _ = std::fs::remove_file(&path);
        assert!(read_journal(Path::new("/nonexistent/journal.jsonl"), &mut 0).is_empty());
    }

    #[test]
    fn workflow_agents_end_by_their_journal_and_are_named() {
        let base = std::env::temp_dir().join(format!("at-agents-wf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("projects");
        let cwd = "/work/wf";
        let project = root.join(project_key(cwd));
        let sid = "5e5e5e5e-aaaa";
        let wf = project.join(sid).join("subagents/workflows/wf_1");
        std::fs::create_dir_all(&wf).unwrap();
        std::fs::write(project.join(format!("{sid}.jsonl")), "{}\n").unwrap();
        let wfmeta = r#"{"agentType":"workflow-subagent","spawnDepth":1}"#;
        for id in ["a1", "a2", "a3"] {
            std::fs::write(wf.join(format!("agent-{id}.meta.json")), wfmeta).unwrap();
        }
        // Written before the watcher looks, in whatever order the folder lists.
        std::fs::write(
            wf.join("journal.jsonl"),
            "{\"type\":\"started\",\"agentId\":\"a1\"}\n{\"type\":\"result\",\"agentId\":\"a1\"}\n",
        )
        .unwrap();
        let mut w = Watcher::new();
        // First look: a1 already ended (not shown), a2 and a3 work, with a name.
        assert!(w.track(&rec(3, sid, cwd), root.clone(), false, 10));
        let crew = w.crew(3).unwrap();
        assert!(!crew.agents.contains_key("a1"));
        assert_eq!(crew.working(), 2);
        assert_eq!(crew.agents["a2"].what, WORKFLOW_LABEL);
        // The journal grows: one finishes, one fails.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(wf.join("journal.jsonl"))
                .unwrap();
            writeln!(f, r#"{{"type":"result","agentId":"a2"}}"#).unwrap();
            writeln!(f, r#"{{"type":"failed","agentId":"a3"}}"#).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(w.events(20));
        let crew = w.crew(3).unwrap();
        assert_eq!(crew.agents["a2"].end, Some((End::Finished, 20)));
        assert_eq!(crew.agents["a3"].end, Some((End::Stopped, 20)));
        assert_eq!(w.working(), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn agents_come_end_and_go() {
        let mut c = Crew::default();
        let start = meta(r#"{"agentType":"general-purpose","description":"Count"}"#);
        let done = meta(r#"{"agentType":"general-purpose","description":"Count","finished":true}"#);
        let stop = meta(r#"{"agentType":"general-purpose","stoppedByUser":true}"#);
        // Started (live): it arrives now.
        assert!(c.apply("a1", &start, 990, 0, 1000, true));
        assert!(
            !c.apply("a1", &start, 990, 0, 1001, true),
            "the same file again changes nothing"
        );
        assert_eq!(c.working(), 1);
        assert_eq!(c.agents["a1"].since, 1000);
        // A second one, then the first finishes: it celebrates, then goes.
        assert!(c.apply("a2", &start, 1100, 0, 1100, true));
        assert!(c.apply("a1", &done, 2000, 0, 2000, true));
        assert_eq!(c.agents["a1"].end, Some((End::Finished, 2000)));
        assert_eq!(c.working(), 1);
        assert_eq!(c.next_gone(), Some(2000 + CELEBRATE_MS + FADE_MS));
        assert!(!c.prune(2000 + CELEBRATE_MS));
        assert!(c.prune(2000 + CELEBRATE_MS + FADE_MS));
        assert!(!c.agents.contains_key("a1"));
        // Stopped: it only fades.
        assert!(c.apply("a2", &stop, 3000, 0, 3000, true));
        assert_eq!(c.next_gone(), Some(3000 + FADE_MS));
        assert!(c.prune(3000 + FADE_MS));
        assert!(c.agents.is_empty());
        // Too quick to catch running: it still pops out and celebrates.
        assert!(c.apply("a3", &done, 4000, 0, 4000, true));
        assert_eq!(c.agents["a3"].end, Some((End::Finished, 4000)));
        // Its file deleted while it ran: over.
        assert!(c.apply("a4", &start, 4000, 0, 4000, true));
        assert!(c.removed("a4", 4100));
        assert!(!c.removed("a4", 4200));
        assert_eq!(c.agents["a4"].end, Some((End::Stopped, 4100)));
    }

    #[test]
    fn a_first_look_shows_only_agents_still_working_in_this_run() {
        let mut c = Crew::default();
        let start = meta(r#"{"agentType":"Explore","description":"Find it"}"#);
        let done = meta(r#"{"agentType":"Explore","finished":true}"#);
        // Started at 5000, seen at 9000: shown since it started.
        assert!(c.apply("a1", &start, 5000, 4000, 9000, false));
        assert_eq!(c.agents["a1"].since, 5000);
        // Finished before we looked: nothing to show.
        assert!(!c.apply("a2", &done, 5000, 4000, 9000, false));
        // Unfinished, but from before this process started (it crashed, was resumed): left over.
        assert!(!c.apply("a3", &start, 1000, 4000, 9000, false));
        assert!(!c.apply("a3", &start, 1000, 4000, 9000, true));
        assert_eq!(c.shown().len(), 1);
    }

    #[test]
    fn follows_a_session_down_to_its_agents() {
        let base = std::env::temp_dir().join(format!("at-agents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("projects");
        std::fs::create_dir_all(&root).unwrap();
        let cwd = "/work/demo";
        let project = root.join(project_key(cwd));
        let sid = "4d01f106-3114-4b6f-95e1-36b729d821d0";
        let settle = || std::thread::sleep(std::time::Duration::from_millis(30));
        let mut w = Watcher::new();
        // A new session, no prompt yet: only the projects folder is watched.
        assert!(!w.track(&rec(7, sid, cwd), root.clone(), true, 1));
        assert_eq!(w.watched(), vec![format!("Projects {}", root.display())]);
        // The first prompt writes its transcript; the first agent makes the folders at once.
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join(format!("{sid}.jsonl")), "{}\n").unwrap();
        settle();
        assert!(!w.events(2));
        assert!(w.watched().iter().any(|s| s.starts_with("Project ")));
        assert!(
            !w.watched().iter().any(|s| s.starts_with("Projects ")),
            "{:?}",
            w.watched()
        );
        let agents = project.join(sid).join("subagents");
        std::fs::create_dir_all(&agents).unwrap();
        // Written as Claude Code does: a temporary file, then renamed.
        let put = |id: &str, json: &str| {
            let tmp = agents.join(format!("agent-{id}.meta.json.tmp.1234"));
            std::fs::write(&tmp, json).unwrap();
            std::fs::rename(&tmp, agents.join(format!("agent-{id}.meta.json"))).unwrap();
        };
        put(
            "a1",
            r#"{"agentType":"general-purpose","description":"One"}"#,
        );
        settle();
        assert!(w.events(3));
        assert_eq!(w.crew(7).unwrap().working(), 1);
        // A second, then a nested one, then the first finishes.
        put(
            "a2",
            r#"{"agentType":"general-purpose","description":"Two"}"#,
        );
        put(
            "a3",
            r#"{"agentType":"general-purpose","spawnDepth":2,"parentAgentId":"a2"}"#,
        );
        put("a1", r#"{"agentType":"general-purpose","finished":true}"#);
        settle();
        assert!(w.events(4));
        let crew = w.crew(7).unwrap();
        assert_eq!(crew.working(), 2);
        assert_eq!(crew.agents["a1"].end, Some((End::Finished, 4)));
        assert_eq!(crew.agents["a3"].depth, 2);
        assert_eq!(w.working(), 2);
        // Another program's session in the same project is not ours.
        std::fs::create_dir_all(project.join("other-session/subagents")).unwrap();
        settle();
        assert!(!w.events(5));
        // a2 is stopped by the session itself (TaskStop): only its transcript's end tells.
        let log = agents.join("agent-a2.jsonl");
        std::fs::write(
            &log,
            "{\"type\":\"assistant\",\"message\":{\"content\":[]}}\n",
        )
        .unwrap();
        settle();
        assert!(!w.events(6));
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            writeln!(
                f,
                r#"{{"type":"user","message":{{"content":[{{"type":"text","text":"[Request interrupted by user]"}}]}}}}"#
            )
            .unwrap();
        }
        settle();
        assert!(w.events(7));
        assert_eq!(w.crew(7).unwrap().agents["a2"].end, Some((End::Stopped, 7)));
        assert_eq!(w.working(), 1);
        // A second watcher started later sees the agent still working, and not the stopped one
        // (a daemon restart).
        let mut w2 = Watcher::new();
        assert!(w2.track(&rec(7, sid, cwd), root.clone(), false, 10));
        assert_eq!(w2.crew(7).unwrap().working(), 1);
        // a3's file is renamed away and another put in its place at once: it still works.
        let a3 = agents.join("agent-a3.meta.json");
        std::fs::rename(&a3, agents.join("agent-a3.meta.json.bak")).unwrap();
        put("a3", r#"{"agentType":"general-purpose","spawnDepth":2}"#);
        settle();
        w.events(8);
        assert_eq!(w.working(), 1);
        // Then its file is moved out of the folder for good: it is over.
        std::fs::rename(&a3, base.join("agent-a3.meta.json")).unwrap();
        settle();
        assert!(w.events(9));
        assert_eq!(w.crew(7).unwrap().agents["a3"].end, Some((End::Stopped, 9)));
        assert_eq!(w.working(), 0);
        // The session ends: its folders are no longer watched.
        assert!(w.forget(7));
        assert!(w.watched().is_empty(), "{:?}", w.watched());

        // One conversation open in two tabs: both show its agents, and the one that stays goes
        // on when the other is closed.
        w.track(&rec(7, sid, cwd), root.clone(), false, 20);
        w.track(&rec(8, sid, cwd), root.clone(), false, 20);
        put("b1", r#"{"agentType":"general-purpose"}"#);
        settle();
        assert!(w.events(21));
        for p in [7, 8] {
            assert!(w.crew(p).unwrap().agents["b1"].end.is_none());
        }
        w.forget(7);
        put("b1", r#"{"agentType":"general-purpose","finished":true}"#);
        settle();
        assert!(w.events(22));
        let b1 = &w.crew(8).unwrap().agents["b1"];
        assert_eq!(b1.end, Some((End::Finished, 22)));
        w.forget(8);
        assert!(w.watched().is_empty(), "{:?}", w.watched());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_cleared_session_starts_a_new_crew() {
        let base = std::env::temp_dir().join(format!("at-agents-clear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("projects");
        let cwd = "/work/clear";
        let project = root.join(project_key(cwd));
        let (old, new) = ("11111111-aaaa", "22222222-bbbb");
        std::fs::create_dir_all(project.join(old).join("subagents")).unwrap();
        std::fs::write(project.join(format!("{old}.jsonl")), "{}\n").unwrap();
        std::fs::write(
            project.join(old).join("subagents/agent-a1.meta.json"),
            r#"{"agentType":"x"}"#,
        )
        .unwrap();
        let mut w = Watcher::new();
        assert!(w.track(&rec(9, old, cwd), root.clone(), false, 10));
        assert_eq!(w.crew(9).unwrap().working(), 1);
        // /clear: a new session id, nothing written for it yet.
        assert!(w.track(&rec(9, new, cwd), root.clone(), true, 20));
        assert_eq!(w.crew(9).unwrap().working(), 0);
        assert!(
            w.watched().iter().all(|s| !s.contains(old)),
            "{:?}",
            w.watched()
        );
        // Found elsewhere (a long path's folder): by its transcript.
        let odd = root.join("-work-clear-1a2b3c");
        std::fs::create_dir_all(odd.join(new).join("subagents")).unwrap();
        std::fs::write(odd.join(format!("{new}.jsonl")), "{}\n").unwrap();
        std::fs::write(
            odd.join(new).join("subagents/agent-b1.meta.json"),
            r#"{"agentType":"x"}"#,
        )
        .unwrap();
        let mut w2 = Watcher::new();
        assert!(w2.track(&rec(9, new, cwd), root.clone(), false, 30));
        assert_eq!(w2.crew(9).unwrap().working(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_agent_whose_file_went_while_events_were_lost_ends() {
        let base = std::env::temp_dir().join(format!("at-agents-lost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("projects");
        let cwd = "/work/lost";
        let project = root.join(project_key(cwd));
        let sid = "55555555-eeee";
        let agents = project.join(sid).join("subagents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(project.join(format!("{sid}.jsonl")), "{}\n").unwrap();
        for id in ["a1", "a2"] {
            std::fs::write(
                agents.join(format!("agent-{id}.meta.json")),
                r#"{"agentType":"x"}"#,
            )
            .unwrap();
        }
        let mut w = Watcher::new();
        assert!(w.track(&rec(6, sid, cwd), root.clone(), false, 10));
        assert_eq!(w.crew(6).unwrap().working(), 2);
        // a2's file goes, and the queue overflowed: the folder is read again.
        std::fs::remove_file(agents.join("agent-a2.meta.json")).unwrap();
        assert!(w.rescan(50));
        let crew = w.crew(6).unwrap();
        assert_eq!(crew.working(), 1);
        assert!(crew.agents["a2"].end.is_some());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn agents_that_ended_before_do_not_celebrate_again() {
        let base = std::env::temp_dir().join(format!("at-agents-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("projects");
        let cwd = "/work/again";
        let project = root.join(project_key(cwd));
        let (first, second) = ("33333333-cccc", "44444444-dddd");
        for (sid, json) in [
            (first, r#"{"agentType":"x"}"#),
            (second, r#"{"agentType":"x","finished":true}"#),
        ] {
            std::fs::create_dir_all(project.join(sid).join("subagents")).unwrap();
            std::fs::write(project.join(format!("{sid}.jsonl")), "{}\n").unwrap();
            std::fs::write(project.join(sid).join("subagents/agent-a1.meta.json"), json).unwrap();
        }
        let mut w = Watcher::new();
        assert!(w.track(&rec(5, first, cwd), root.clone(), false, 10));
        assert_eq!(w.crew(5).unwrap().working(), 1);
        // It finishes, celebrates and leaves the screen.
        let file = project.join(first).join("subagents/agent-a1.meta.json");
        std::fs::write(&file, r#"{"agentType":"x","finished":true}"#).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(w.events(20));
        assert!(w.prune(20 + CELEBRATE_MS + FADE_MS));
        assert!(w.crew(5).unwrap().agents.is_empty());
        // Events were lost: the folder is read again, and the finished agent stays gone.
        assert!(!w.rescan(10_000));
        assert!(w.crew(5).unwrap().agents.is_empty());
        // /resume of an earlier conversation in the same process (written as it happens): its
        // finished agents are its past.
        w.track(&rec(5, second, cwd), root.clone(), true, 20_000);
        assert!(w.crew(5).unwrap().agents.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}
