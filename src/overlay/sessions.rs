//! The state of each open Claude Code session, from its hook events. Pure: the runtime feeds it
//! events and what it observes (an Esc in the transcript, a command you approved starting, a
//! process that ended, the tab you are looking at) and reads back what to show.

use super::hook::Msg;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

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
    /// Needs you: a permission, a question, a plan, an MCP form, or an error (the beacon).
    Waiting,
}

/// Why a session waits for you.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Need {
    Permission,
    Question,
    Plan,
    Input,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
struct Ask {
    /// The tool call's key (0: any tool call ends it).
    key: u64,
    need: Need,
}

#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub pid: u32,
    #[serde(skip)]
    pub sid: String,
    #[serde(skip)]
    pub transcript: Option<PathBuf>,
    /// The folder Claude runs in (for the label).
    pub cwd: String,
    pub state: State,
    pub need: Option<Need>,
    /// When the current state began (ms).
    pub since: i64,
    /// When the current turn began (ms): "working 4m".
    pub turn_since: Option<i64>,
    /// Its hooks have been heard (otherwise its state is a guess from its activity).
    pub hooked: bool,
    /// How long the last event took to arrive, in microseconds.
    pub latency_us: u64,
    #[serde(skip)]
    asks: Vec<Ask>,
    #[serde(skip)]
    compacting: bool,
}

impl Session {
    fn new(pid: u32, now: i64) -> Session {
        Session {
            pid,
            sid: String::new(),
            transcript: None,
            cwd: String::new(),
            state: State::Idle,
            need: None,
            since: now,
            turn_since: None,
            hooked: false,
            latency_us: 0,
            asks: vec![],
            compacting: false,
        }
    }

    fn set(&mut self, state: State, now: i64) -> bool {
        let need = if state == State::Waiting {
            self.asks.last().map(|a| a.need)
        } else {
            None
        };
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

    /// Whether a permission prompt is open (its approval is watched for).
    pub fn asking_permission(&self) -> bool {
        self.asks.iter().any(|a| a.need == Need::Permission)
    }

    /// Back to work once nothing is asked any more.
    fn settle(&mut self, now: i64) -> bool {
        if self.asks.is_empty() {
            self.set(State::Working, now)
        } else {
            self.set(State::Waiting, now)
        }
    }

    fn ask(&mut self, key: u64, need: Need, now: i64) -> bool {
        if !self.asks.iter().any(|a| a.key == key && a.need == need) {
            self.asks.push(Ask { key, need });
        }
        self.set(State::Waiting, now)
    }

    /// Ends the asks a tool call's result answers: its own (same key), and catch-all ones.
    fn answered(&mut self, key: u64) {
        self.asks.retain(|a| a.key != key && a.key != 0);
    }
}

/// What applying an event changed, for the runtime.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Applied {
    pub changed: bool,
    /// A session appeared (watch its process and transcript).
    pub created: bool,
    /// A session ended.
    pub removed: bool,
    /// A permission prompt opened (note the process's children to see the approval).
    pub asked: bool,
}

#[derive(Debug, Default)]
pub struct Table {
    pub sessions: BTreeMap<u32, Session>,
}

impl Table {
    /// Applies one hook event. `now`: wall-clock ms; `mono`: CLOCK_MONOTONIC µs on arrival.
    pub fn hook(&mut self, m: &Msg, now: i64, mono: u64) -> Applied {
        let mut a = Applied::default();
        if m.pid <= 1 {
            return a;
        }
        if m.ev == "SessionEnd" && !matches!(m.kind.as_str(), "clear" | "resume") {
            a.removed = self.sessions.remove(&m.pid).is_some();
            a.changed = a.removed;
            return a;
        }
        let s = self.sessions.entry(m.pid).or_insert_with(|| {
            a.created = true;
            Session::new(m.pid, now)
        });
        a.changed |= a.created || !s.hooked;
        s.hooked = true;
        s.latency_us = mono.saturating_sub(m.t);
        if !m.sid.is_empty() {
            s.sid = m.sid.clone();
        }
        if !m.tp.is_empty() && s.transcript.as_deref() != Some(std::path::Path::new(&m.tp)) {
            s.transcript = Some(PathBuf::from(&m.tp));
            a.created = true; // watch the new transcript
        }
        if !m.cwd.is_empty() && s.cwd != m.cwd {
            s.cwd = m.cwd.clone();
            a.changed = true;
        }
        let changed = match m.ev.as_str() {
            "SessionStart" => match m.kind.as_str() {
                // After a compaction the turn (if any) goes on.
                "compact" => false,
                _ => {
                    s.asks.clear();
                    s.set(State::Idle, now)
                }
            },
            "UserPromptSubmit" => {
                s.asks.clear();
                s.compacting = false;
                if s.state != State::Working {
                    s.turn_since = Some(now);
                }
                s.set(State::Working, now)
            }
            "PreToolUse" => match m.tool.as_str() {
                "AskUserQuestion" => s.ask(m.key, Need::Question, now),
                "ExitPlanMode" => s.ask(m.key, Need::Plan, now),
                _ => s.settle(now),
            },
            "PermissionRequest" => {
                a.asked = true;
                s.ask(m.key, Need::Permission, now)
            }
            "PermissionDenied" | "PostToolUse" | "PostToolUseFailure" => {
                s.answered(m.key);
                if s.state != State::Working && s.turn_since.is_none() {
                    s.turn_since = Some(now);
                }
                s.settle(now)
            }
            "Notification" => match m.kind.as_str() {
                "permission_prompt"
                | "elicitation_dialog"
                | "elicitation_url_dialog"
                | "agent_needs_input"
                    if s.asks.is_empty() =>
                {
                    s.ask(0, Need::Input, now)
                }
                _ => false,
            },
            "Elicitation" => s.ask(m.key, Need::Input, now),
            "ElicitationResult" => {
                s.asks.retain(|x| x.key != m.key && x.key != 0);
                s.settle(now)
            }
            "Stop" => {
                s.asks.clear();
                s.compacting = false;
                s.set(State::Done, now)
            }
            "StopFailure" => {
                s.asks.clear();
                s.ask(0, Need::Error, now)
            }
            "PreCompact" => {
                if m.kind == "manual" {
                    s.compacting = true;
                    if s.state != State::Working {
                        s.turn_since = Some(now);
                    }
                    s.set(State::Working, now)
                } else {
                    false
                }
            }
            "PostCompact" => {
                if s.compacting && m.kind == "manual" {
                    s.compacting = false;
                    s.set(State::Idle, now)
                } else {
                    false
                }
            }
            "SessionEnd" => {
                // /clear or /resume: the same process goes on with another conversation.
                s.asks.clear();
                s.set(State::Idle, now)
            }
            _ => false,
        };
        a.changed |= changed;
        a
    }

    /// You stopped the turn (Esc), or turned a permission down: the transcript says so.
    pub fn interrupted(&mut self, pid: u32, now: i64) -> bool {
        let Some(s) = self.sessions.get_mut(&pid) else {
            return false;
        };
        if !matches!(s.state, State::Working | State::Waiting) {
            return false;
        }
        s.asks.clear();
        s.compacting = false;
        s.set(State::Idle, now)
    }

    /// Claude went on after a permission prompt (you approved it and the command started, or
    /// answered it with a message): the prompt is over.
    pub fn permission_answered(&mut self, pid: u32, now: i64) -> bool {
        let Some(s) = self.sessions.get_mut(&pid) else {
            return false;
        };
        if !s.asking_permission() {
            return false;
        }
        s.asks.retain(|a| a.need != Need::Permission);
        s.settle(now)
    }

    /// You are looking at this session (its tab is in front): a finished turn has been seen.
    pub fn looking_at(&mut self, pid: u32, now: i64) -> bool {
        match self.sessions.get_mut(&pid) {
            Some(s) if s.state == State::Done => s.set(State::Idle, now),
            _ => false,
        }
    }

    /// The process ended.
    pub fn exited(&mut self, pid: u32) -> bool {
        self.sessions.remove(&pid).is_some()
    }

    /// A Claude process found running (one that started before the daemon, or whose hooks
    /// aren't set up): its state is a guess from its activity until its first hook event.
    pub fn seen_running(&mut self, pid: u32, cwd: &str, busy: bool, now: i64) -> Applied {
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
        if !s.hooked {
            let want = if busy {
                State::Working
            } else if s.state == State::Working {
                State::Done
            } else {
                s.state
            };
            if want == State::Working && s.turn_since.is_none() {
                s.turn_since = Some(now);
            }
            a.changed |= s.set(want, now);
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

    fn ev(pid: u32, ev: &str) -> Msg {
        Msg {
            v: 1,
            pid,
            ev: ev.into(),
            sid: "s".into(),
            tp: "/t.jsonl".into(),
            cwd: "/p".into(),
            ..Default::default()
        }
    }
    fn tool(pid: u32, e: &str, tool: &str, key: u64) -> Msg {
        Msg {
            tool: tool.into(),
            key,
            ..ev(pid, e)
        }
    }
    fn kind(pid: u32, e: &str, k: &str) -> Msg {
        Msg {
            kind: k.into(),
            ..ev(pid, e)
        }
    }
    fn state(t: &Table, pid: u32) -> (State, Option<Need>) {
        let s = &t.sessions[&pid];
        (s.state, s.need)
    }

    #[test]
    fn a_turn_from_prompt_to_done() {
        let mut t = Table::default();
        let a = t.hook(&kind(7, "SessionStart", "startup"), 0, 0);
        assert!(a.created && a.changed);
        assert_eq!(state(&t, 7), (State::Idle, None));
        t.hook(&ev(7, "UserPromptSubmit"), 1000, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
        assert_eq!(t.sessions[&7].turn_since, Some(1000));
        t.hook(&tool(7, "PostToolUse", "Read", 5), 2000, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
        assert_eq!(t.sessions[&7].since, 1000, "still the same stretch of work");
        t.hook(&ev(7, "Stop"), 3000, 0);
        assert_eq!(state(&t, 7), (State::Done, None));
        assert!(t.looking_at(7, 4000));
        assert_eq!(state(&t, 7), (State::Idle, None));
        assert!(!t.looking_at(7, 5000));
    }

    #[test]
    fn a_permission_prompt_lasts_until_its_own_tool_call_ends() {
        let mut t = Table::default();
        t.hook(&ev(7, "UserPromptSubmit"), 0, 0);
        // Read and Bash in parallel; only Bash asks.
        let a = t.hook(&tool(7, "PermissionRequest", "Bash", 11), 10, 0);
        assert!(a.asked);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Permission)));
        // The Read finishing (another key) doesn't end the prompt.
        t.hook(&tool(7, "PostToolUse", "Read", 22), 20, 0);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Permission)));
        // Neither does the 6-second reminder.
        t.hook(&kind(7, "Notification", "permission_prompt"), 30, 0);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Permission)));
        t.hook(&tool(7, "PostToolUse", "Bash", 11), 40, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
        // A long command you approved: its start ends the prompt before its result.
        t.hook(&tool(7, "PermissionRequest", "Bash", 33), 50, 0);
        assert!(t.permission_answered(7, 60));
        assert_eq!(state(&t, 7), (State::Working, None));
        assert!(!t.permission_answered(7, 70));
    }

    #[test]
    fn questions_plans_forms_and_errors_need_you() {
        let mut t = Table::default();
        t.hook(&ev(7, "UserPromptSubmit"), 0, 0);
        t.hook(&tool(7, "PreToolUse", "AskUserQuestion", 1), 1, 0);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Question)));
        t.hook(&tool(7, "PostToolUse", "AskUserQuestion", 1), 2, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
        t.hook(&tool(7, "PreToolUse", "ExitPlanMode", 2), 3, 0);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Plan)));
        t.hook(&tool(7, "PostToolUseFailure", "ExitPlanMode", 2), 4, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
        t.hook(
            &Msg {
                key: 9,
                ..ev(7, "Elicitation")
            },
            5,
            0,
        );
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Input)));
        t.hook(
            &Msg {
                key: 9,
                ..ev(7, "ElicitationResult")
            },
            6,
            0,
        );
        assert_eq!(state(&t, 7), (State::Working, None));
        // A sandbox network prompt only shows up as the reminder; any tool result ends it.
        t.hook(&kind(7, "Notification", "permission_prompt"), 7, 0);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Input)));
        t.hook(&tool(7, "PostToolUse", "Bash", 3), 8, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
        // The idle reminder is not a question.
        t.hook(&ev(7, "Stop"), 9, 0);
        t.hook(&kind(7, "Notification", "idle_prompt"), 10, 0);
        assert_eq!(state(&t, 7), (State::Done, None));
        t.hook(&kind(7, "StopFailure", "rate_limit"), 11, 0);
        assert_eq!(state(&t, 7), (State::Waiting, Some(Need::Error)));
        t.hook(&ev(7, "UserPromptSubmit"), 12, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
    }

    #[test]
    fn escape_clear_compact_and_exit() {
        let mut t = Table::default();
        t.hook(&ev(7, "UserPromptSubmit"), 0, 0);
        assert!(t.interrupted(7, 1));
        assert_eq!(state(&t, 7), (State::Idle, None));
        assert!(!t.interrupted(7, 2), "nothing to stop");
        t.hook(&tool(7, "PermissionRequest", "Bash", 4), 3, 0);
        assert!(
            t.interrupted(7, 4),
            "turning a permission down stops the turn too"
        );
        assert_eq!(state(&t, 7), (State::Idle, None));
        // /compact by hand: working, then back to idle; an automatic one changes nothing.
        t.hook(&kind(7, "PreCompact", "manual"), 5, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
        t.hook(&kind(7, "SessionStart", "compact"), 6, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
        t.hook(&kind(7, "PostCompact", "manual"), 7, 0);
        assert_eq!(state(&t, 7), (State::Idle, None));
        t.hook(&ev(7, "UserPromptSubmit"), 8, 0);
        t.hook(&kind(7, "PreCompact", "auto"), 9, 0);
        t.hook(&kind(7, "PostCompact", "auto"), 10, 0);
        assert_eq!(state(&t, 7), (State::Working, None));
        // /clear keeps the session (same process), the real end removes it.
        t.hook(&kind(7, "SessionEnd", "clear"), 11, 0);
        assert_eq!(state(&t, 7), (State::Idle, None));
        let a = t.hook(&kind(7, "SessionEnd", "prompt_input_exit"), 12, 0);
        assert!(a.removed && t.sessions.is_empty());
        // Or the process just ends.
        t.hook(&ev(8, "UserPromptSubmit"), 13, 0);
        assert!(t.exited(8));
        assert!(!t.exited(8));
    }

    #[test]
    fn sessions_without_hooks_follow_their_activity_until_a_hook_arrives() {
        let mut t = Table::default();
        assert!(t.seen_running(9, "/p", false, 0).created);
        assert_eq!(state(&t, 9), (State::Idle, None));
        t.seen_running(9, "/p", true, 1);
        assert_eq!(state(&t, 9), (State::Working, None));
        t.seen_running(9, "/p", false, 2);
        assert_eq!(state(&t, 9), (State::Done, None));
        // The first hook takes over; activity no longer decides.
        t.hook(&ev(9, "UserPromptSubmit"), 3, 0);
        t.seen_running(9, "/p", false, 4);
        assert_eq!(state(&t, 9), (State::Working, None));
    }

    #[test]
    fn the_most_urgent_session_is_on_top() {
        let mut t = Table::default();
        t.hook(&ev(1, "Stop"), 0, 0);
        t.hook(&ev(2, "UserPromptSubmit"), 1, 0);
        t.hook(&kind(3, "SessionStart", "startup"), 2, 0);
        assert_eq!(t.top().unwrap().pid, 2);
        t.hook(&tool(3, "PermissionRequest", "Edit", 5), 3, 0);
        assert_eq!(t.top().unwrap().pid, 3);
        t.hook(&tool(3, "PostToolUse", "Edit", 5), 4, 0);
        // Two working: the one working longer.
        assert_eq!(t.top().unwrap().pid, 2);
        assert!(Table::default().top().is_none());
    }

    #[test]
    fn latency_and_bad_messages() {
        let mut t = Table::default();
        let m = Msg {
            t: 1_000,
            ..ev(7, "UserPromptSubmit")
        };
        t.hook(&m, 0, 3_500);
        assert_eq!(t.sessions[&7].latency_us, 2_500);
        assert!(!t.hook(&ev(0, "Stop"), 0, 0).changed);
        assert!(!t.hook(&ev(1, "Stop"), 0, 0).changed);
        // Unknown events still register the session but change nothing else.
        let a = t.hook(&ev(5, "SomethingNew"), 0, 0);
        assert!(a.created);
        assert_eq!(state(&t, 5), (State::Idle, None));
    }
}
