//! The state of each open Claude Code session, from the status Claude Code itself keeps for it in
//! ~/.claude/sessions/<pid>.json: "busy", "waiting" (with what for), or "idle"; the file goes
//! away when the session ends. Pure: the runtime feeds it those records and what it observes
//! (the tab in front of you, a process that ended) and reads back what to show.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What a session is doing. Ordered by urgency: in one-logo mode the most urgent one shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Open, between turns (Clawd sleeps).
    Idle,
    /// Finished its turn and you haven't looked yet (Clawd celebrates).
    Done,
    /// Working on your prompt (Clawd builds).
    Working,
    /// Waiting for you: a permission, an answer, a dialog (the beacon).
    Waiting,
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
    /// "interactive" for a session in a terminal.
    pub kind: Option<String>,
    pub status: Option<String>,
    pub waiting_for: Option<String>,
    /// When Claude Code last wrote the file (ms).
    pub updated_at: Option<i64>,
    /// When Claude Code wrote the status (ms).
    pub status_updated_at: Option<i64>,
    /// The process's start time (clock ticks since boot), to tell a reused pid apart.
    pub proc_start: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub pid: u32,
    /// The folder Claude runs in (for the label).
    pub cwd: String,
    pub state: State,
    pub need: Option<Need>,
    /// When the current state began (ms).
    pub since: i64,
    /// When the current turn began (ms): "working 4m".
    pub turn_since: Option<i64>,
    /// Its state comes from Claude Code's own status (else it is only known to run).
    pub live: bool,
}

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
        }
    }

    fn set(&mut self, state: State, need: Option<Need>, now: i64) -> bool {
        if state == self.state && need == self.need {
            return false;
        }
        if state != self.state {
            self.since = now;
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
}

impl Table {
    /// Applies a session file. Only sessions in a terminal ("interactive") are shown.
    pub fn apply(&mut self, r: &Record, now: i64) -> Applied {
        let mut a = Applied::default();
        if r.pid <= 1 || r.kind.as_deref().is_some_and(|k| k != "interactive") {
            return a;
        }
        let s = self.sessions.entry(r.pid).or_insert_with(|| {
            a.created = true;
            Session::new(r.pid, now)
        });
        a.changed |= a.created || !s.live;
        s.live = true;
        if !r.cwd.is_empty() && s.cwd != r.cwd {
            s.cwd = r.cwd.clone();
            a.changed = true;
        }
        let changed = match r.status.as_deref() {
            // "shell": a command of yours (or one being stopped) runs.
            Some("busy" | "shell") => {
                if s.state != State::Working && s.state != State::Waiting {
                    s.turn_since = Some(now);
                }
                s.set(State::Working, None, now)
            }
            Some("waiting") => s.set(
                State::Waiting,
                Some(Need::from_waiting_for(r.waiting_for.as_deref())),
                now,
            ),
            // A turn that ends from work is done; one that ends from a wait was turned down or
            // stopped (Esc), which you saw happen.
            Some("idle") => match s.state {
                State::Working => s.set(State::Done, None, now),
                State::Waiting => s.set(State::Idle, None, now),
                _ => false,
            },
            _ => false,
        };
        a.changed |= changed;
        a
    }

    /// The session ended: its file went away, or its process did.
    pub fn ended(&mut self, pid: u32) -> bool {
        self.sessions.remove(&pid).is_some()
    }

    /// You are looking at this session (its tab is in front): a finished turn has been seen.
    pub fn looking_at(&mut self, pid: u32, now: i64) -> bool {
        match self.sessions.get_mut(&pid) {
            Some(s) if s.state == State::Done => s.set(State::Idle, None, now),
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

    /// The session to show in one-logo mode: the most urgent, the longest in that state first.
    pub fn top(&self) -> Option<&Session> {
        self.sessions
            .values()
            .max_by(|a, b| a.state.cmp(&b.state).then(b.since.cmp(&a.since)))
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
        // Esc on a permission prompt: straight back to idle, nothing to celebrate.
        t.apply(&rec(7, "busy", None), 60);
        t.apply(&rec(7, "waiting", Some("permission prompt")), 61);
        t.apply(&rec(7, "idle", None), 62);
        assert_eq!(state(&t, 7), (State::Idle, None));
        // /exit: the file goes.
        assert!(t.ended(7));
        assert!(t.sessions.is_empty());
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
    fn only_terminal_sessions_and_nothing_guessed() {
        let mut t = Table::default();
        let mut bg = rec(8, "busy", None);
        bg.kind = Some("background".into());
        assert!(!t.apply(&bg, 0).changed);
        assert!(t.sessions.is_empty());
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
