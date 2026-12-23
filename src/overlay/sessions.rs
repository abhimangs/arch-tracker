//! The state of each open Claude Code session, from the status Claude Code itself keeps for it in
//! ~/.claude/sessions/<pid>.json: "busy", "waiting" (with what for), or "idle"; the file goes
//! away when the session ends. Pure: the runtime feeds it those records and what it observes
//! (the tab in front of you, a process that ended) and reads back what to show.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A turn that ends and goes straight on within this long is one turn (a background agent's
/// report comes in: Claude Code is idle for a few milliseconds in between).
const RESUME_MS: i64 = 1000;

/// What a session is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Open, between turns (Clawd sleeps).
    Idle,
    /// Its turn ran into the usage limit: it waits for the limit to reset.
    Limit,
    /// Finished its turn and you haven't looked yet (Clawd celebrates).
    Done,
    /// Working on your prompt (Clawd builds).
    Working,
    /// Waiting for you: a permission, an answer, a dialog (the beacon).
    Waiting,
}

impl State {
    /// How much a session in this state wants you, for the one Clawd to show and the order of
    /// the list on hover: needs you, then done, then working, then waiting for the usage
    /// limit, then asleep.
    pub fn urgency(self) -> u8 {
        match self {
            State::Idle => 0,
            State::Limit => 1,
            State::Working => 2,
            State::Done => 3,
            State::Waiting => 4,
        }
    }
}

/// Why a session waits for you.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Need {
    /// A tool's permission (also a sandboxed command's network access).
    Permission,
    /// An answer: a question Claude asked, an MCP form, a plan or goal to approve.
    Answer,
    /// A dialog is open in the session.
    Dialog,
}

impl Need {
    /// Claude Code's own words for what it waits for.
    fn from_waiting_for(w: Option<&str>) -> Need {
        match w.unwrap_or("") {
            "permission prompt" | "sandbox request" | "worker request" => Need::Permission,
            "dialog open" => Need::Dialog,
            _ => Need::Answer,
        }
    }
}

/// One session file, as Claude Code writes it (only the fields used here).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Record {
    pub pid: u32,
    pub session_id: String,
    pub cwd: String,
    /// "interactive" for a session in a terminal (or the Claude app's Code tab), "bg" for one
    /// that runs in the background (`claude --bg`, or sent out from `claude agents`).
    pub kind: Option<String>,
    /// The name `claude attach` takes for a background session.
    pub job_id: Option<String>,
    /// Where it runs: "cli", or "claude-desktop" for the Claude app.
    pub entrypoint: Option<String>,
    pub status: Option<String>,
    pub waiting_for: Option<String>,
    /// A background process kept ready for a session to come: nobody's yet.
    pub spare: bool,
    /// A background session that no terminal shows right now.
    pub unwatched: bool,
    /// What Claude Code calls it: the title of a terminal that shows it. Only looked at.
    pub name: Option<String>,
    /// When Claude Code last wrote the file (ms).
    pub updated_at: Option<i64>,
    /// When Claude Code wrote the status (ms).
    pub status_updated_at: Option<i64>,
    /// The process's start time (clock ticks since boot), to tell a reused pid apart.
    pub proc_start: Option<String>,
    /// When the process started (ms).
    pub started_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Session {
    pub pid: u32,
    /// The folder Claude runs in (for the label). Sent out only as "folder", home-abbreviated.
    #[serde(rename = "folder", serialize_with = "home_folder")]
    pub cwd: String,
    pub state: State,
    pub need: Option<Need>,
    /// When the current state began (ms).
    pub since: i64,
    /// When the current turn began (ms): "working 4m".
    pub turn_since: Option<i64>,
    /// Its state comes from Claude Code's own status (else it is only known to run).
    pub live: bool,
    /// Its subagents at work (filled in when the sessions are sent out).
    pub agents: usize,
    /// It runs in the Claude app, not in a terminal.
    pub desktop: bool,
    /// A Codex session (its terminal's process), not Claude Code's.
    pub codex: bool,
    /// It runs without a terminal: a click opens it in one.
    pub background: bool,
    /// One that a terminal shows right now (Claude Code's agents view, or `claude attach`).
    #[serde(skip)]
    pub watched: bool,
    /// The agents view that shows it, once known.
    #[serde(skip)]
    pub view: Option<u32>,
    /// What opens a background session: Claude Code's job, or Codex's conversation.
    #[serde(skip)]
    pub job: String,
    /// Its last turn stopped on an error (Codex says so).
    pub failed: bool,
    /// Its last turn ended with a question (Codex): it waits for your answer until you have seen
    /// it, for nothing tells that a question was skipped.
    #[serde(skip)]
    asked: bool,
    /// ... on a card the ChatGPT app keeps until you answer.
    #[serde(skip)]
    card: bool,
    /// It works since its wait for you ended.
    #[serde(skip)]
    after_wait: bool,
    /// Claude Code's id for the conversation (a new one after /clear).
    #[serde(skip)]
    pub session_id: String,
    /// When Claude Code last changed its status (ms).
    #[serde(skip)]
    pub status_at: Option<i64>,
    /// The turn a "done" ended, while it could still go on (see RESUME_MS).
    #[serde(skip)]
    resumable: Option<(i64, Option<i64>)>,
    /// A turn runs (also while it waits for you).
    #[serde(skip)]
    in_turn: bool,
    /// When the usage limit it waits for resets (ms).
    pub limit_until: Option<i64>,
}

/// A session's folder as the status shows it: "~/code/x", never the full home path.
fn home_folder<S: serde::Serializer>(cwd: &str, s: S) -> Result<S::Ok, S::Error> {
    if cwd.is_empty() {
        return s.serialize_str("");
    }
    s.serialize_str(&crate::util::abbreviate_home(std::path::Path::new(cwd)))
}

/// A Codex turn that ends this soon after its wait for you was turned down (one allowed goes on:
/// the command runs, and Codex says something about it).
const DENIED_MS: i64 = 1_500;

impl Session {
    fn new(pid: u32, now: i64) -> Session {
        Session {
            pid,
            cwd: String::new(),
            state: State::Idle,
            need: None,
            since: now,
            turn_since: None,
            live: false,
            agents: 0,
            desktop: false,
            codex: false,
            background: false,
            watched: false,
            view: None,
            job: String::new(),
            failed: false,
            asked: false,
            card: false,
            after_wait: false,
            session_id: String::new(),
            status_at: None,
            resumable: None,
            in_turn: false,
            limit_until: None,
        }
    }

    /// Its turn is over, and you may not have seen that yet: done, or it ended with a question.
    fn ended(&self) -> bool {
        self.state == State::Done || self.state == State::Waiting && self.asked
    }

    /// ... and having it in front is seeing it. (The ChatGPT app in front may show another of its
    /// conversations: a question still open in one stays until you answer it, or come to it by a
    /// click.)
    pub fn over(&self) -> bool {
        self.ended() && !(self.card && self.open_question() && (self.desktop || self.background))
    }

    /// Its turn ends now on what it waited for: you said no.
    fn turned_down(&self, now: i64) -> bool {
        match self.state {
            State::Waiting => !self.asked,
            State::Working => self.after_wait && now - self.since <= DENIED_MS,
            _ => false,
        }
    }

    /// It waits for an answer after its turn: as long as its app keeps the question.
    pub fn open_question(&self) -> bool {
        self.state == State::Waiting && self.asked
    }

    fn set(&mut self, state: State, need: Option<Need>, now: i64) -> bool {
        if state == self.state && need == self.need {
            return false;
        }
        if state != self.state {
            self.since = now;
            self.resumable = None;
            if state != State::Limit {
                self.limit_until = None;
            }
        }
        if state == State::Idle {
            self.turn_since = None;
        }
        self.state = state;
        self.need = need;
        true
    }
}

/// What applying a record changed, for the runtime.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Applied {
    pub changed: bool,
    /// A session appeared (watch its process).
    pub created: bool,
}

#[derive(Debug, Default)]
pub struct Table {
    pub sessions: BTreeMap<u32, Session>,
    /// The session in front of you (its terminal tab), as last told.
    pub focus: Option<u32>,
    /// The Claude app is in front of you (its sessions are), as last told.
    pub desktop_front: bool,
}

/// What a session showed when the overlay last ran, kept across restarts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Remembered {
    /// Its process: one conversation can be open in two tabs.
    #[serde(default)]
    pub pid: u32,
    pub session: String,
    pub state: State,
    pub since: i64,
    /// Claude Code's status time then (ms).
    pub status_at: i64,
}

impl Table {
    /// Applies a session file. Only sessions you talk to are shown: in a terminal ("interactive")
    /// or in the background ("bg"), not `claude -p` runs.
    #[cfg(test)]
    pub fn apply(&mut self, r: &Record, now: i64) -> Applied {
        self.apply_with(r, now, |_| true)
    }

    /// Applies a session file; `answered(was)` says whether Claude answered since `was` (a status
    /// stamp, ms), asked only when the status's stamp moved on while it stayed idle: a turn that
    /// went by between two reads, or a quick command of yours (`!`, a slash command) that
    /// asked Claude nothing.
    pub fn apply_with(
        &mut self,
        r: &Record,
        now: i64,
        answered: impl FnOnce(i64) -> bool,
    ) -> Applied {
        let mut a = Applied::default();
        if r.spare {
            a.changed = self.sessions.remove(&r.pid).is_some();
            return a;
        }
        let background = matches!(r.kind.as_deref(), Some("bg" | "background"));
        if r.pid <= 1 || !background && r.kind.as_deref().is_some_and(|k| k != "interactive") {
            return a;
        }
        let desktop = r
            .entrypoint
            .as_deref()
            .is_some_and(super::desktop::is_desktop);
        // In front of you: its terminal tab, or the Claude app for one of its sessions.
        let focused = self.focus == Some(r.pid) || (desktop && self.desktop_front);
        let s = self.sessions.entry(r.pid).or_insert_with(|| {
            a.created = true;
            Session::new(r.pid, now)
        });
        a.changed |= a.created || !s.live;
        s.live = true;
        s.desktop = desktop;
        s.background = background;
        s.watched = background && !r.unwatched;
        if !s.watched {
            s.view = None;
        }
        if background {
            // The first part of its session's id, as Claude Code names its jobs.
            s.job = r
                .job_id
                .clone()
                .unwrap_or_else(|| r.session_id.split('-').next().unwrap_or("").to_string());
        }
        if !r.cwd.is_empty() && s.cwd != r.cwd {
            s.cwd = r.cwd.clone();
            a.changed = true;
        }
        // Another conversation in the same process (/clear) writes its status again: that is not
        // a turn.
        let other_talk =
            !r.session_id.is_empty() && !s.session_id.is_empty() && s.session_id != r.session_id;
        if !r.session_id.is_empty() && s.session_id != r.session_id {
            s.session_id = r.session_id.clone();
        }
        // Claude Code stamps the status each time it changes it: a later stamp on an idle status
        // seen idle before means a whole turn went by between two reads of the file (a short
        // one: both writes landed before the first was read).
        let moved_from = match (s.status_at, r.status_updated_at) {
            (Some(was), Some(at)) if at > was && !a.created && !other_talk => Some(was),
            _ => None,
        };
        if r.status_updated_at.is_some() {
            s.status_at = r.status_updated_at;
        }
        let turn_ran = match r.status.as_deref() {
            Some("busy" | "shell") => std::mem::replace(&mut s.in_turn, true),
            Some("idle") => std::mem::take(&mut s.in_turn),
            _ => s.in_turn,
        };
        let changed = match r.status.as_deref() {
            // "shell": a command of yours (or one being stopped) runs.
            Some("busy" | "shell") => match s.resumable.take() {
                // Done a moment ago and at it again: the same turn goes on, as if never done.
                Some((since, turn)) if s.state == State::Done && now - s.since <= RESUME_MS => {
                    s.state = State::Working;
                    s.need = None;
                    s.since = since;
                    s.turn_since = turn;
                    true
                }
                _ => {
                    if s.state != State::Working && s.state != State::Waiting {
                        s.turn_since = Some(now);
                    }
                    s.set(State::Working, None, now)
                }
            },
            Some("waiting") => s.set(
                State::Waiting,
                Some(Need::from_waiting_for(r.waiting_for.as_deref())),
                now,
            ),
            // A turn that ends is done until you look at it. One that ends from a wait while
            // you look at it was turned down or stopped there (Esc): nothing left to see.
            // Another conversation (/clear, /resume): what the last one ended on isn't its.
            Some("idle") if other_talk => s.set(State::Idle, None, now),
            Some("idle") => match s.state {
                State::Waiting if focused => s.set(State::Idle, None, now),
                // A dialog you opened and closed (/cost, /config) between turns: nothing is done.
                State::Waiting if s.need == Some(Need::Dialog) && !turn_ran => {
                    s.set(State::Idle, None, now)
                }
                State::Working | State::Waiting => {
                    let turn = (s.state == State::Working).then_some((s.since, s.turn_since));
                    let changed = s.set(State::Done, None, now);
                    s.resumable = turn;
                    changed
                }
                State::Idle if moved_from.is_some_and(answered) => {
                    s.turn_since = None;
                    s.set(State::Done, None, now)
                }
                _ => false,
            },
            _ => false,
        };
        a.changed |= changed;
        a
    }

    /// The session's last turn ran into the usage limit, which resets at `until` (ms): it
    /// waits for that, unless it is at work again.
    pub fn limited(&mut self, pid: u32, until: i64, now: i64) -> bool {
        match self.sessions.get_mut(&pid) {
            Some(s)
                if matches!(s.state, State::Done | State::Idle | State::Limit) && until > now =>
            {
                let changed = s.set(State::Limit, None, now) || s.limit_until != Some(until);
                s.limit_until = Some(until);
                s.resumable = None;
                changed
            }
            _ => false,
        }
    }

    /// Sessions whose usage limit has reset go back to sleep.
    pub fn limits_over(&mut self, now: i64) -> bool {
        let mut changed = false;
        for s in self.sessions.values_mut() {
            if s.state == State::Limit && s.limit_until.is_none_or(|u| u <= now) {
                changed |= s.set(State::Idle, None, now);
            }
        }
        changed
    }

    /// When the next usage limit resets (ms).
    pub fn next_limit_end(&self) -> Option<i64> {
        self.sessions
            .values()
            .filter(|s| s.state == State::Limit)
            .filter_map(|s| s.limit_until)
            .min()
    }

    /// A Codex session (`pid`: its terminal's process), from what Codex's server says of its
    /// conversation, else (no server) from whether the process works. Like Claude's: a turn that
    /// ends is done until you look at it.
    pub fn codex(
        &mut self,
        pid: u32,
        cwd: &str,
        status: Option<super::codex::Status>,
        busy: bool,
        now: i64,
    ) -> Applied {
        use super::codex::Status as S;
        let focused = self.focus == Some(pid);
        let mut a = Applied::default();
        let s = self.sessions.entry(pid).or_insert_with(|| {
            a.created = true;
            Session::new(pid, now)
        });
        a.changed |= a.created || !s.live || !s.codex;
        s.live = true;
        s.codex = true;
        if s.cwd != cwd {
            s.cwd = cwd.to_string();
            a.changed = true;
        }
        let (target, need) = match status {
            Some(S::Working) => (Some(State::Working), None),
            Some(S::Approval) => (Some(State::Waiting), Some(Need::Permission)),
            Some(S::Answer) => (Some(State::Waiting), Some(Need::Answer)),
            Some(S::Idle | S::Error | S::Asked | S::Card) => (None, None),
            None if busy => (Some(State::Working), None),
            None => (None, None),
        };
        let failed = status == Some(S::Error);
        let asks = matches!(status, Some(S::Asked | S::Card));
        s.card = status == Some(S::Card);
        a.changed |= match target {
            Some(st) => {
                if st == State::Working && s.state != State::Working && s.state != State::Waiting {
                    s.turn_since = Some(now);
                }
                if st != State::Working || s.state != State::Working {
                    s.after_wait = st == State::Working && s.state == State::Waiting && !s.asked;
                }
                s.failed = false;
                s.asked = false;
                s.set(st, need, now)
            }
            // Its turn ended, with a question: until you have seen that.
            None if s.asked && asks => false,
            None if asks && matches!(s.state, State::Working | State::Waiting | State::Done) => {
                s.failed = false;
                s.asked = true;
                if s.need != Some(Need::Answer) {
                    s.state = State::Working; // (a new wait, not the one for a permission)
                    s.set(State::Waiting, Some(Need::Answer), now);
                }
                true
            }
            // Turned down while you look at it (Esc): nothing left to see, as with Claude's. (Codex
            // works for a moment more then.)
            None if focused && !failed && s.turned_down(now) => {
                s.failed = false;
                s.set(State::Idle, None, now)
            }
            // Its turn ended: done until looked at (an error said so).
            None if matches!(s.state, State::Working | State::Waiting) => {
                s.failed = failed;
                s.asked = false;
                s.set(State::Done, None, now)
            }
            None => false,
        };
        a
    }

    /// The session ended: its file went away, or its process did.
    pub fn ended(&mut self, pid: u32) -> bool {
        self.sessions.remove(&pid).is_some()
    }

    /// You are looking at this session (its tab is in front): a finished turn has been seen.
    pub fn looking_at(&mut self, pid: u32, now: i64) -> bool {
        match self.sessions.get_mut(&pid) {
            Some(s) if s.ended() => s.set(State::Idle, None, now),
            _ => false,
        }
    }

    /// A Claude process found running without a status of its own (an older Claude Code):
    /// shown asleep, nothing guessed.
    pub fn seen_running(&mut self, pid: u32, cwd: &str, now: i64) -> Applied {
        let mut a = Applied::default();
        let s = self.sessions.entry(pid).or_insert_with(|| {
            a.created = true;
            Session::new(pid, now)
        });
        a.changed = a.created;
        if s.cwd.is_empty() && !cwd.is_empty() {
            s.cwd = cwd.to_string();
            a.changed = true;
        }
        a
    }

    /// After a restart: a session idle now that had finished unseen, or that worked (or waited)
    /// while the overlay was away, is done; it sleeps only once you have looked.
    pub fn resume(&mut self, pid: u32, was: &Remembered) -> bool {
        let Some(s) = self.sessions.get_mut(&pid) else {
            return false;
        };
        // The same prompt, or turn, as then: begun when it began (and told of already).
        if s.session_id == was.session
            && s.state == was.state
            && matches!(s.state, State::Waiting | State::Working)
            && s.status_at == Some(was.status_at)
        {
            s.since = was.since;
            s.turn_since = s.turn_since.map(|t| t.min(was.since));
            return true;
        }
        if s.state != State::Idle || s.session_id != was.session {
            return false;
        }
        let at = s.status_at.unwrap_or(0);
        let moved = at > was.status_at;
        s.since = match was.state {
            // A limit still on shows again from the transcript (see Table::limited).
            State::Idle | State::Limit if !moved => return false,
            State::Done if !moved => was.since,
            _ => at.max(was.since),
        };
        s.state = State::Done;
        s.need = None;
        true
    }

    /// What to remember of each session with Claude Code's own status.
    pub fn remembered(&self) -> Vec<Remembered> {
        self.sessions
            .values()
            .filter(|s| s.live && !s.session_id.is_empty())
            .map(|s| Remembered {
                pid: s.pid,
                session: s.session_id.clone(),
                state: s.state,
                since: s.since,
                status_at: s.status_at.unwrap_or(0),
            })
            .collect()
    }

    /// Every session, the one that wants you most first (the longest in its state first).
    pub fn ranked(&self) -> Vec<&Session> {
        let mut v: Vec<&Session> = self.sessions.values().collect();
        // (By pid at last: the same order each time the list opens.)
        v.sort_by(|a, b| {
            (b.state.urgency().cmp(&a.state.urgency()))
                .then(a.since.cmp(&b.since))
                .then(a.pid.cmp(&b.pid))
        });
        v
    }

    /// The session to show in one-logo mode: the most urgent, the longest in that state first.
    pub fn top(&self) -> Option<&Session> {
        self.sessions.values().max_by(|a, b| {
            (a.state.urgency().cmp(&b.state.urgency()))
                .then(b.since.cmp(&a.since))
                .then(b.pid.cmp(&a.pid))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(pid: u32, status: &str, waiting_for: Option<&str>) -> Record {
        Record {
            pid,
            session_id: "s".into(),
            cwd: "/p/demo".into(),
            kind: Some("interactive".into()),
            status: Some(status.into()).filter(|s: &String| !s.is_empty()),
            waiting_for: waiting_for.map(str::to_string),
            ..Default::default()
        }
    }
    fn state(t: &Table, pid: u32) -> (State, Option<Need>) {
        let s = &t.sessions[&pid];
        (s.state, s.need)
    }

    #[test]
    fn a_process_kept_ready_is_no_session_until_it_gets_one() {
        let mut t = Table::default();
        let mut r = Record {
            kind: Some("bg".into()),
            spare: true,
            ..rec(7, "idle", None)
        };
        assert!(!t.apply(&r, 0).changed && t.sessions.is_empty());
        r.spare = false;
        assert!(t.apply(&r, 1).created);
        r.spare = true;
        assert!(t.apply(&r, 2).changed && t.sessions.is_empty());
    }

    #[test]
    fn the_status_names_a_sessions_folder_from_home_only() {
        let mut t = Table::default();
        let cwd = crate::util::home().join("code/demo");
        t.apply(
            &Record {
                cwd: cwd.to_string_lossy().into_owned(),
                ..rec(7, "idle", None)
            },
            0,
        );
        let v = serde_json::to_value(&t.sessions[&7]).unwrap();
        assert_eq!(v["folder"], "~/code/demo");
        assert!(v.get("cwd").is_none());
        assert_eq!(
            t.sessions[&7].cwd,
            cwd.to_string_lossy(),
            "kept whole inside"
        );
    }

    #[test]
    fn a_turn_that_went_by_between_two_reads_is_done_all_the_same() {
        let at = |status: &str, stamp: i64| Record {
            status_updated_at: Some(stamp),
            ..rec(7, status, None)
        };
        let mut t = Table::default();
        t.apply(&at("idle", 100), 0);
        assert_eq!(state(&t, 7).0, State::Idle, "a new session at rest");
        // The same stamp again (the file written for another reason): nothing happened.
        assert!(!t.apply(&at("idle", 100), 10).changed);
        assert_eq!(state(&t, 7).0, State::Idle);
        // busy and idle both written before the file was read: only the later stamp shows it.
        assert!(t.apply(&at("idle", 200), 20).changed);
        assert_eq!(state(&t, 7).0, State::Done);
        assert_eq!(t.sessions[&7].turn_since, None);
        // Once seen, it rests; a stamp that doesn't move changes nothing.
        t.looking_at(7, 30);
        assert!(!t.apply(&at("idle", 200), 40).changed);
        assert_eq!(state(&t, 7).0, State::Idle);
        // /clear: another conversation id writes its status again, which is not a turn.
        let cleared = Record {
            session_id: "s2".into(),
            ..at("idle", 300)
        };
        t.apply(&cleared, 50);
        assert_eq!(state(&t, 7).0, State::Idle);
        // A quick command of yours (`!`, a slash command) stamps it too, but Claude answered
        // nothing since the last stamp: not a turn.
        let at = |status: &str, stamp: i64| Record {
            session_id: "s2".into(),
            ..at(status, stamp)
        };
        let mut asked = None;
        let a = t.apply_with(&at("idle", 400), 60, |was| {
            asked = Some(was);
            false
        });
        assert_eq!(asked, Some(300));
        assert!(!a.changed);
        assert_eq!(state(&t, 7).0, State::Idle);
        // Busy, then idle: never asked (it was seen at work).
        t.apply(&at("busy", 500), 70);
        t.apply_with(&at("idle", 600), 80, |_| panic!("not asked"));
        assert_eq!(state(&t, 7).0, State::Done);
        // A file without stamps (an older Claude Code) is left as before.
        let mut u = Table::default();
        u.apply(&rec(8, "idle", None), 0);
        u.apply(&rec(8, "idle", None), 10);
        assert_eq!(state(&u, 8).0, State::Idle);
    }

    #[test]
    fn the_most_urgent_session_shows_the_longest_waiting_first() {
        let mut t = Table::default();
        t.apply(&rec(1, "idle", None), 0);
        t.apply(&rec(2, "busy", None), 0);
        t.apply(&rec(3, "busy", None), 0);
        t.apply(&rec(3, "idle", None), 10);
        // Done beats working, working beats asleep.
        assert_eq!(t.top().unwrap().pid, 3);
        t.apply(&rec(4, "busy", None), 0);
        t.apply(&rec(4, "waiting", Some("permission prompt")), 20);
        assert_eq!(t.top().unwrap().pid, 4);
        t.apply(&rec(5, "busy", None), 0);
        t.apply(&rec(5, "waiting", Some("permission prompt")), 15);
        // Both need you: the one waiting longest.
        assert_eq!(t.top().unwrap().pid, 5);
        assert!(State::Limit.urgency() > State::Idle.urgency());
        assert!(State::Limit.urgency() < State::Working.urgency());
    }

    #[test]
    fn the_list_runs_from_the_session_that_wants_you_most() {
        let mut t = Table::default();
        t.apply(&rec(11, "idle", None), 0);
        t.apply(&rec(2, "busy", None), 5);
        t.apply(&rec(3, "busy", None), 0);
        t.apply(&rec(3, "idle", None), 10);
        t.apply(&rec(4, "busy", None), 0);
        t.apply(&rec(4, "waiting", Some("permission prompt")), 20);
        let order: Vec<u32> = t.ranked().iter().map(|s| s.pid).collect();
        assert_eq!(order, vec![4, 3, 2, 11]);
        assert_eq!(t.top().map(|s| s.pid), Some(4));
    }

    #[test]
    fn a_turn_that_runs_into_the_usage_limit_waits_for_it() {
        let mut t = Table::default();
        t.apply(&rec(5, "busy", None), 0);
        t.apply(&rec(5, "idle", None), 1000);
        assert_eq!(state(&t, 5).0, State::Done);
        assert!(t.limited(5, 60_000, 1001));
        assert_eq!(state(&t, 5).0, State::Limit);
        assert_eq!(t.next_limit_end(), Some(60_000));
        // Looking at it doesn't end the wait; the reset does.
        assert!(!t.looking_at(5, 2000));
        assert!(!t.limits_over(59_999));
        assert!(t.limits_over(60_000));
        assert_eq!(state(&t, 5).0, State::Idle);
        // At work again (it went on after the reset): working, the limit forgotten.
        t.limited(5, 90_000, 61_000);
        t.apply(&rec(5, "busy", None), 62_000);
        assert_eq!(state(&t, 5).0, State::Working);
        assert_eq!(t.sessions[&5].limit_until, None);
        assert!(!t.limited(5, 90_000, 63_000));
        // A reset time already past is no wait.
        t.apply(&rec(5, "idle", None), 64_000);
        assert!(!t.limited(5, 63_000, 64_001));
    }

    /// The sequences recorded from a real Claude Code 2.1.332 session.
    #[test]
    fn a_session_as_claude_code_writes_it() {
        let mut t = Table::default();
        // Started (the file appears without a status, then idle).
        assert!(t.apply(&rec(7, "", None), 0).created);
        t.apply(&rec(7, "idle", None), 1);
        assert_eq!(state(&t, 7), (State::Idle, None));
        assert!(t.sessions[&7].live);
        // A prompt, then its reply.
        t.apply(&rec(7, "busy", None), 10);
        assert_eq!(state(&t, 7), (State::Working, None));
        assert_eq!(t.sessions[&7].turn_since, Some(10));
        t.apply(&rec(7, "idle", None), 20);
        assert_eq!(state(&t, 7), (State::Done, None));
        // You look at it.
        assert!(t.looking_at(7, 25));
        assert_eq!(state(&t, 7), (State::Idle, None));
        // A permission prompt, approved; the command runs; done.
        t.apply(&rec(7, "busy", None), 30);
        t.apply(&rec(7, "waiting", Some("permission prompt")), 31);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Permission)));
        t.apply(&rec(7, "busy", None), 34);
        assert_eq!(state(&t, 7), (State::Working, None));
        assert_eq!(t.sessions[&7].turn_since, Some(30), "the same turn goes on");
        t.apply(&rec(7, "idle", None), 38);
        assert_eq!(state(&t, 7), (State::Done, None));
        // A question (AskUserQuestion), answered.
        t.apply(&rec(7, "busy", None), 40);
        t.apply(&rec(7, "waiting", Some("input needed")), 41);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Answer)));
        t.apply(&rec(7, "busy", None), 43);
        t.apply(&rec(7, "idle", None), 44);
        assert_eq!(state(&t, 7), (State::Done, None));
        // Esc while a command runs: busy, a moment of "shell", idle: done (you were there).
        t.apply(&rec(7, "busy", None), 50);
        t.apply(&rec(7, "shell", None), 53);
        assert_eq!(state(&t, 7), (State::Working, None));
        t.apply(&rec(7, "idle", None), 53);
        assert_eq!(state(&t, 7), (State::Done, None));
        // Esc on a permission prompt, in front of you: straight back to idle.
        t.focus = Some(7);
        t.apply(&rec(7, "busy", None), 60);
        t.apply(&rec(7, "waiting", Some("permission prompt")), 61);
        t.apply(&rec(7, "idle", None), 62);
        assert_eq!(state(&t, 7), (State::Idle, None));
        // A dialog opened and closed between turns, looked at or not: nothing is done.
        t.focus = Some(99);
        t.apply(&rec(7, "waiting", Some("dialog open")), 63);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Dialog)));
        t.apply(&rec(7, "idle", None), 64);
        assert_eq!(state(&t, 7), (State::Idle, None));
        // One opened while a turn ran, which ended behind it: done.
        t.apply(&rec(7, "busy", None), 65);
        t.apply(&rec(7, "waiting", Some("dialog open")), 66);
        t.apply(&rec(7, "idle", None), 67);
        assert_eq!(state(&t, 7), (State::Done, None));
        // The same wait ended while you were elsewhere: done until you look.
        t.focus = Some(99);
        t.apply(&rec(7, "busy", None), 70);
        t.apply(&rec(7, "waiting", Some("permission prompt")), 71);
        t.apply(&rec(7, "idle", None), 72);
        assert_eq!(state(&t, 7), (State::Done, None));
        assert!(t.looking_at(7, 80));
        assert_eq!(state(&t, 7), (State::Idle, None));
        // /exit: the file goes.
        assert!(t.ended(7));
        assert!(t.sessions.is_empty());
    }

    #[test]
    fn a_wait_turned_down_in_the_claude_app_in_front_is_not_done() {
        let app = |status: &str, waiting_for: Option<&str>| Record {
            entrypoint: Some("claude-desktop".into()),
            ..rec(7, status, waiting_for)
        };
        // No terminal tab is in front, the Claude app is: you turned it down there.
        let mut t = Table {
            desktop_front: true,
            ..Table::default()
        };
        t.apply(&app("busy", None), 10);
        t.apply(&app("waiting", Some("permission prompt")), 11);
        t.apply(&app("idle", None), 12);
        assert_eq!(state(&t, 7), (State::Idle, None));
        // The app elsewhere: the wait ended without you, done until you look.
        t.desktop_front = false;
        t.apply(&app("busy", None), 20);
        t.apply(&app("waiting", Some("permission prompt")), 21);
        t.apply(&app("idle", None), 22);
        assert_eq!(state(&t, 7), (State::Done, None));
        // The app in front says nothing of a terminal's session.
        t.desktop_front = true;
        t.apply(&rec(8, "busy", None), 30);
        t.apply(&rec(8, "waiting", Some("permission prompt")), 31);
        t.apply(&rec(8, "idle", None), 32);
        assert_eq!(state(&t, 8), (State::Done, None));
    }

    /// A background agent reports back: idle for 10 ms, then busy again. One turn, never done.
    #[test]
    fn a_turn_that_goes_straight_on_stays_one_turn() {
        let mut t = Table::default();
        t.apply(&rec(7, "busy", None), 1_000);
        t.apply(&rec(7, "idle", None), 9_000);
        assert_eq!(state(&t, 7), (State::Done, None));
        t.apply(&rec(7, "busy", None), 9_010);
        assert_eq!(state(&t, 7), (State::Working, None));
        let s = &t.sessions[&7];
        assert_eq!(
            (s.since, s.turn_since),
            (1_000, Some(1_000)),
            "the animation and the clock go on"
        );
        // A real end, then a new prompt later: a new turn.
        t.apply(&rec(7, "idle", None), 20_000);
        t.apply(&rec(7, "busy", None), 25_000);
        assert_eq!(t.sessions[&7].turn_since, Some(25_000));
        // Seen in between: also a new turn.
        t.apply(&rec(7, "idle", None), 30_000);
        assert!(t.looking_at(7, 30_001));
        t.apply(&rec(7, "busy", None), 30_002);
        assert_eq!(t.sessions[&7].turn_since, Some(30_002));
    }

    /// After a restart, "done" is remembered until you look.
    #[test]
    fn done_survives_a_restart() {
        let at = |sid: &str, status: &str, status_at: i64| Record {
            status_updated_at: Some(status_at),
            session_id: sid.into(),
            ..rec(7, status, None)
        };
        let was = |state: State, status_at: i64| Remembered {
            pid: 0,
            session: "s1".into(),
            state,
            since: 500,
            status_at,
        };
        let fresh = |r: &Record| {
            let mut t = Table::default();
            t.apply(r, 10_000);
            t
        };
        // Done and unseen, nothing since: still done, since then.
        let mut t = fresh(&at("s1", "idle", 400));
        assert!(t.resume(7, &was(State::Done, 400)));
        assert_eq!((state(&t, 7).0, t.sessions[&7].since), (State::Done, 500));
        // Working when the overlay went away, idle now: finished meanwhile.
        let mut t = fresh(&at("s1", "idle", 900));
        assert!(t.resume(7, &was(State::Working, 400)));
        assert_eq!((state(&t, 7).0, t.sessions[&7].since), (State::Done, 900));
        // A prompt open then and now began when it began; another one is new.
        let mut t = fresh(&at("s1", "waiting", 400));
        assert!(t.resume(7, &was(State::Waiting, 400)));
        assert_eq!(
            (state(&t, 7).0, t.sessions[&7].since),
            (State::Waiting, 500)
        );
        let mut t = fresh(&at("s1", "waiting", 900));
        assert!(!t.resume(7, &was(State::Waiting, 400)));
        // Idle and seen, then a turn while away: done.
        let mut t = fresh(&at("s1", "idle", 900));
        assert!(t.resume(7, &was(State::Idle, 400)));
        // Idle and seen, nothing since: asleep.
        let mut t = fresh(&at("s1", "idle", 400));
        assert!(!t.resume(7, &was(State::Idle, 400)));
        assert_eq!(state(&t, 7).0, State::Idle);
        // Another conversation now (/clear), or busy again: its own status says.
        let mut t = fresh(&at("s2", "idle", 900));
        assert!(!t.resume(7, &was(State::Done, 400)));
        let mut t = fresh(&at("s1", "busy", 900));
        assert!(!t.resume(7, &was(State::Done, 400)));
        assert_eq!(state(&t, 7).0, State::Working);
        // What is kept: sessions with their own status.
        let t = fresh(&at("s1", "idle", 400));
        assert_eq!(t.remembered().len(), 1);
        assert_eq!(t.remembered()[0].session, "s1");
    }

    #[test]
    fn what_it_waits_for() {
        let mut t = Table::default();
        for (w, need) in [
            ("permission prompt", Need::Permission),
            ("sandbox request", Need::Permission),
            ("input needed", Need::Answer),
            ("goal proposal", Need::Answer),
            ("dialog open", Need::Dialog),
            ("something new", Need::Answer),
        ] {
            t.apply(&rec(7, "waiting", Some(w)), 0);
            assert_eq!(state(&t, 7), (State::Waiting, Some(need)), "{w}");
        }
    }

    #[test]
    fn sessions_you_talk_to_and_nothing_guessed() {
        let mut t = Table::default();
        // `claude -p` runs aren't.
        let mut once = rec(8, "busy", None);
        once.kind = Some("print".into());
        assert!(!t.apply(&once, 0).changed);
        assert!(t.sessions.is_empty());
        // One in the background is: a click opens it by its job's name.
        let mut bg = rec(7, "waiting", Some("input needed"));
        bg.kind = Some("bg".into());
        bg.session_id = "ab12cd34-1111-4111-8111-111111111111".into();
        assert!(t.apply(&bg, 0).created);
        assert!(t.sessions[&7].background);
        assert_eq!(t.sessions[&7].job, "ab12cd34");
        bg.job_id = Some("ffee0011".into());
        t.apply(&bg, 1);
        assert_eq!(t.sessions[&7].job, "ffee0011");
        // No kind (an older file): shown.
        let mut old = rec(9, "busy", None);
        old.kind = None;
        assert!(t.apply(&old, 0).created);
        // An unknown status changes nothing.
        t.apply(&rec(9, "pondering", None), 5);
        assert_eq!(state(&t, 9), (State::Working, None));
        // A process without a status file sleeps, and stays asleep.
        assert!(t.seen_running(10, "/p", 0).created);
        assert!(!t.seen_running(10, "/p", 1).changed);
        assert_eq!(state(&t, 10), (State::Idle, None));
        assert!(!t.sessions[&10].live);
    }

    #[test]
    fn codex_sessions_follow_their_conversation() {
        use crate::overlay::codex::Status as C;
        let mut t = Table::default();
        let st = |t: &Table| (t.sessions[&40].state, t.sessions[&40].need);
        assert!(t.codex(40, "/p/site", Some(C::Idle), false, 1).created);
        assert_eq!(st(&t), (State::Idle, None));
        t.codex(40, "/p/site", Some(C::Working), false, 2);
        assert_eq!(st(&t), (State::Working, None));
        t.codex(40, "/p/site", Some(C::Approval), false, 3);
        assert_eq!(st(&t), (State::Waiting, Some(Need::Permission)));
        t.codex(40, "/p/site", Some(C::Answer), false, 4);
        assert_eq!(st(&t), (State::Waiting, Some(Need::Answer)));
        // The turn ends: done until looked at, then asleep.
        t.codex(40, "/p/site", Some(C::Idle), false, 5);
        assert_eq!(st(&t), (State::Done, None));
        assert!(t.looking_at(40, 6));
        assert_eq!(st(&t), (State::Idle, None));
        // An error ends a turn too, and says so.
        t.codex(40, "/p/site", Some(C::Working), false, 7);
        t.codex(40, "/p/site", Some(C::Error), false, 8);
        assert_eq!(st(&t), (State::Done, None));
        assert!(t.sessions[&40].failed && t.sessions[&40].codex);
        // One that ends with a question waits for your answer, until you have seen it.
        t.codex(40, "/p/site", Some(C::Working), false, 9);
        assert!(!t.sessions[&40].over());
        t.codex(40, "/p/site", Some(C::Asked), false, 10);
        assert_eq!(st(&t), (State::Waiting, Some(Need::Answer)));
        assert!(t.sessions[&40].over());
        assert!(!t.codex(40, "/p/site", Some(C::Asked), false, 11).changed);
        assert!(t.looking_at(40, 12));
        assert!(!t.codex(40, "/p/site", Some(C::Asked), false, 13).changed);
        assert_eq!(st(&t), (State::Idle, None));
        // A card of the ChatGPT app stays while the app is in front; a click on it is seeing it.
        t.codex(42, "/p/chat", Some(C::Working), false, 13);
        t.codex(42, "/p/chat", Some(C::Card), false, 14);
        assert!(t.sessions[&42].over(), "in a terminal, its tab shows it");
        t.sessions.get_mut(&42).unwrap().desktop = true;
        assert!(!t.sessions[&42].over());
        assert!(!t.codex(42, "/p/chat", Some(C::Card), false, 15).changed);
        assert!(t.looking_at(42, 16));
        t.codex(42, "/p/chat", Some(C::Working), false, 17);
        t.codex(42, "/p/chat", Some(C::Idle), false, 18);
        assert!(t.sessions[&42].over(), "answered, and done");
        // An approval is no such question: looking at it doesn't answer it.
        t.codex(40, "/p/site", Some(C::Approval), false, 14);
        assert!(!t.looking_at(40, 15));
        // The next turn, answered: done as ever.
        t.codex(40, "/p/site", Some(C::Asked), false, 16);
        t.codex(40, "/p/site", Some(C::Working), false, 17);
        t.codex(40, "/p/site", Some(C::Idle), false, 18);
        assert_eq!(st(&t), (State::Done, None));
        // An approval turned down in front of you: straight to sleep; elsewhere: done.
        t.focus = Some(40);
        t.codex(40, "/p/site", Some(C::Approval), false, 19);
        t.codex(40, "/p/site", Some(C::Idle), false, 20);
        assert_eq!(st(&t), (State::Idle, None));
        // Codex works for a moment after a no; after a yes, for longer.
        for (ends, then) in [(100, State::Idle), (9_000, State::Done)] {
            t.codex(40, "/p/site", Some(C::Working), false, 20);
            t.codex(40, "/p/site", Some(C::Approval), false, 20);
            t.codex(40, "/p/site", Some(C::Working), false, 21);
            t.codex(40, "/p/site", Some(C::Idle), false, 21 + ends);
            assert_eq!(st(&t), (then, None));
            t.looking_at(40, 21);
        }
        // A quick turn that never asked is done.
        t.codex(40, "/p/site", Some(C::Working), false, 20);
        t.codex(40, "/p/site", Some(C::Idle), false, 21);
        assert_eq!(st(&t), (State::Done, None));
        t.focus = None;
        t.codex(40, "/p/site", Some(C::Approval), false, 21);
        t.codex(40, "/p/site", Some(C::Idle), false, 22);
        assert_eq!(st(&t), (State::Done, None));
        // Without Codex's server: busy is working, quiet after it is done.
        t.codex(41, "/p/api", None, true, 9);
        assert_eq!(t.sessions[&41].state, State::Working);
        t.codex(41, "/p/api", None, false, 10);
        assert_eq!(t.sessions[&41].state, State::Done);
    }

    #[test]
    fn the_most_urgent_session_is_on_top() {
        let mut t = Table::default();
        t.apply(&rec(1, "busy", None), 0);
        t.apply(&rec(1, "idle", None), 1); // done
        t.apply(&rec(2, "busy", None), 2); // working
        t.apply(&rec(3, "idle", None), 3); // idle
        assert_eq!(t.top().unwrap().pid, 2);
        t.apply(&rec(3, "waiting", Some("permission prompt")), 4);
        assert_eq!(t.top().unwrap().pid, 3);
        t.apply(&rec(4, "busy", None), 5);
        t.apply(&rec(3, "busy", None), 6);
        // Two working: the one working longer.
        assert_eq!(t.top().unwrap().pid, 2);
        assert!(Table::default().top().is_none());
    }

    #[test]
    fn reads_claude_codes_file() {
        let text = r#"{"pid":1647581,"sessionId":"61371d46","cwd":"/home/u/p","startedAt":1,
            "procStart":"8578167","version":"2.1.332","kind":"interactive","entrypoint":"cli",
            "status":"waiting","waitingFor":"permission prompt","updatedAt":5,"statusUpdatedAt":5,
            "name":"x","peerFeatures":["notify_idle"]}"#;
        let r: Record = serde_json::from_str(text).unwrap();
        assert_eq!(r.pid, 1647581);
        assert_eq!(r.status.as_deref(), Some("waiting"));
        assert_eq!(r.waiting_for.as_deref(), Some("permission prompt"));
        assert_eq!(r.proc_start.as_deref(), Some("8578167"));
        assert_eq!(r.status_updated_at, Some(5));
        let bare: Record = serde_json::from_str(r#"{"pid":3}"#).unwrap();
        assert_eq!((bare.pid, bare.status), (3, None));
    }
}
