//! Which Codex conversation each Codex terminal shows. Codex runs its terminals' conversations in
//! one shared server, which says what each conversation does but not in which terminal it is. Two
//! facts tell: a conversation begins right after its terminal's process did (its id carries the
//! time), and one that opens (/new, /resume) or starts a turn does so in the terminal you typed
//! into last. Pure: the runtime feeds it both and what the server says.

use std::collections::HashMap;

/// How long before a conversation opens its process may have started (the server starts first
/// when it isn't running yet).
const START_MS: i64 = 20_000;
/// A conversation this soon after a process started is most likely its own.
const NEAR_MS: i64 = 8_000;
/// The clocks compared (a process's start, a conversation's id) agree to within this.
const SLACK_MS: i64 = 2_000;
/// What opens a conversation or starts a turn was typed at most this long before (the kernel
/// notes a terminal's last input to within 8 seconds).
const TYPED_MS: i64 = 20_000;
/// Two terminals' last inputs closer than this can't be told apart.
const TIE_MS: i64 = 8_000;

/// One Codex terminal.
#[derive(Debug, Clone, PartialEq)]
pub struct Tui {
    pub pid: u32,
    pub cwd: String,
    /// When its process started (ms).
    pub start: i64,
    /// When something was last typed into its terminal (ms).
    pub input: i64,
    /// It was started to go on with an earlier conversation: this one, when it was named.
    pub resumes: bool,
    pub wants: Option<String>,
    pub busy: bool,
}

/// One conversation of the server's that a terminal could show.
#[derive(Debug, Clone, PartialEq)]
pub struct Talk {
    pub id: String,
    pub cwd: String,
    pub at_work: bool,
    /// When it last changed (ms).
    pub recent: i64,
}

/// What the server just said of a conversation, and when (ms).
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// It is open now.
    Opened(String, i64),
    /// It started a turn.
    Began(String, i64),
}

#[derive(Debug, Default)]
pub struct Pairs {
    of: HashMap<u32, String>,
}

/// When a conversation began (ms), from its id (a UUIDv7 starts with the time).
pub fn born(id: &str) -> Option<i64> {
    let hex: String = id.chars().filter(|c| *c != '-').take(13).collect();
    if hex.len() < 13 || !hex.is_ascii() || !hex.ends_with('7') {
        return None;
    }
    i64::from_str_radix(&hex[..12], 16).ok()
}

/// How far apart a process's start and a conversation's are, when the one could have begun the
/// other.
fn started_it(t: &Tui, id: &str) -> Option<i64> {
    let after = born(id)? - t.start;
    (-SLACK_MS..=START_MS)
        .contains(&after)
        .then_some(after.abs())
}

impl Pairs {
    pub fn get(&self, pid: u32) -> Option<&String> {
        self.of.get(&pid)
    }

    /// The terminal showing a conversation.
    pub fn holder(&self, id: &str) -> Option<u32> {
        self.of.iter().find(|(_, t)| *t == id).map(|(p, _)| *p)
    }

    pub fn forget(&mut self, pid: u32) {
        self.of.remove(&pid);
    }

    pub fn give(&mut self, pid: u32, id: &str) {
        self.of.retain(|_, t| t != id);
        self.of.insert(pid, id.to_string());
    }

    /// Takes in what the server said, in order.
    pub fn heard(&mut self, events: &[Event], tuis: &[Tui], talks: &[Talk]) {
        for e in events {
            let (id, at) = match e {
                Event::Opened(id, at) | Event::Began(id, at) => (id, *at),
            };
            let Some(talk) = talks.iter().find(|t| t.id == *id) else {
                continue;
            };
            let holder = self.holder(id);
            if matches!(e, Event::Opened(..)) {
                if holder.is_some() {
                    continue;
                }
                // Its process has just started.
                let new = tuis
                    .iter()
                    .filter(|t| !self.of.contains_key(&t.pid) && !t.resumes)
                    .filter_map(|t| {
                        started_it(t, id).map(|d| (t.cwd != talk.cwd, d > NEAR_MS, t.start, t.pid))
                    })
                    .min()
                    .map(|(.., pid)| pid);
                // Or it was started to open this one.
                let named = (tuis.iter())
                    .find(|t| !self.of.contains_key(&t.pid) && t.wants.as_ref() == Some(id))
                    .map(|t| t.pid);
                if let Some(pid) = named.or(new) {
                    self.give(pid, id);
                    continue;
                }
            }
            // Typed into last, and not at work on another conversation.
            let at_work = |p: u32| {
                self.of
                    .get(&p)
                    .and_then(|o| talks.iter().find(|t| t.id == *o))
                    .is_some_and(|t| t.at_work && t.id != *id)
            };
            let last = tuis
                .iter()
                .filter(|t| t.cwd == talk.cwd && !at_work(t.pid))
                .max_by_key(|t| (t.input, t.pid));
            let Some(last) = last.filter(|t| t.input >= at - TYPED_MS) else {
                continue;
            };
            // Open in several terminals, this one too.
            if self.of.get(&last.pid) == Some(id) {
                continue;
            }
            let held = holder.and_then(|h| tuis.iter().find(|t| t.pid == h));
            // A queued message begins a turn long after it was typed: the one that began the
            // conversation keeps it, whatever is typed elsewhere meanwhile.
            if matches!(e, Event::Began(..))
                && held.is_some_and(|h| started_it(h, id).is_some_and(|d| d <= NEAR_MS))
            {
                continue;
            }
            if held.is_none_or(|h| h.input + TIE_MS < last.input) {
                self.give(last.pid, id);
            }
        }
    }

    /// Pairs the terminals left without a conversation (after a start of the daemon, say), and
    /// parts those whose conversation or process is gone.
    pub fn settle(&mut self, tuis: &[Tui], talks: &[Talk], now: i64) {
        self.of.retain(|pid, id| {
            tuis.iter().any(|t| t.pid == *pid) && talks.iter().any(|t| t.id == *id)
        });
        let mut left: Vec<&Tui> = tuis
            .iter()
            .filter(|t| !self.of.contains_key(&t.pid))
            .collect();
        left.sort_by_key(|t| (t.start, t.pid));
        // Begun by that very process: in its own folder first, soon after it started first.
        for (other, far) in [(false, false), (false, true), (true, false), (true, true)] {
            left.retain(|t| {
                if t.resumes {
                    return true;
                }
                let near = talks
                    .iter()
                    .filter(|k| (k.cwd != t.cwd) == other && self.holder(&k.id).is_none())
                    .filter_map(|k| Some((started_it(t, &k.id)?, &k.id)))
                    .filter(|(d, _)| (*d > NEAR_MS) == far)
                    .min();
                let Some((_, id)) = near else { return true };
                self.of.insert(t.pid, id.clone());
                false
            });
        }
        // The one it was told to open.
        left.retain(|t| match &t.wants {
            Some(id) if talks.iter().any(|k| k.id == *id) => {
                self.of.insert(t.pid, id.clone());
                false
            }
            _ => true,
        });
        // An older one, in the same folder: at work if the process is, else the latest. A process
        // that has just started waits for its own.
        for t in left {
            if !t.resumes && now - t.start < START_MS {
                continue;
            }
            let here = || talks.iter().filter(|k| !k.cwd.is_empty() && k.cwd == t.cwd);
            let best = |v: &mut dyn Iterator<Item = &Talk>| {
                v.max_by_key(|k| (k.at_work == t.busy, k.recent, k.id.clone()))
                    .map(|k| k.id.clone())
            };
            let free = best(&mut here().filter(|k| self.holder(&k.id).is_none()));
            // One conversation can be open in two terminals.
            let id = match free {
                None if t.resumes => best(&mut here()),
                free => free,
            };
            if let Some(id) = id {
                self.of.insert(t.pid, id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An id made at `ms`.
    fn id(ms: i64, n: u32) -> String {
        let h = format!("{ms:012x}");
        format!("{}-{}-7000-8000-{n:012x}", &h[..8], &h[8..])
    }
    fn tui(pid: u32, start: i64, input: i64) -> Tui {
        Tui {
            pid,
            cwd: "/p/demo".into(),
            start,
            input,
            resumes: false,
            wants: None,
            busy: false,
        }
    }
    fn talk(id: &str, at_work: bool) -> Talk {
        Talk {
            id: id.into(),
            cwd: "/p/demo".into(),
            at_work,
            recent: born(id).unwrap_or(0),
        }
    }
    const T: i64 = 1_797_918_000_000;

    #[test]
    fn an_id_says_when_its_conversation_began() {
        assert_eq!(
            born("01a29c4a-80a4-7931-95a8-40fc0b3e490c"),
            Some(0x01a29c4a80a4)
        );
        assert_eq!(born(&id(T, 1)), Some(T));
        assert_eq!(born("c0ffee00-0000-4000-8000-000000000001"), None);
        assert_eq!(born("t1"), None);
    }

    #[test]
    fn terminals_of_one_folder_get_the_conversations_they_began() {
        let (a, b) = (id(T + 1500, 1), id(T + 60_300, 2));
        let tuis = [tui(10, T, T), tui(20, T + 60_000, T + 60_000)];
        // Whatever order they are named in, and whoever is busy.
        let mut p = Pairs::default();
        p.settle(&tuis, &[talk(&b, true), talk(&a, false)], T + 900_000);
        assert_eq!(p.get(10), Some(&a));
        assert_eq!(p.get(20), Some(&b));
    }

    #[test]
    fn new_moves_the_terminal_you_typed_in_to_its_new_conversation() {
        let (a, b) = (id(T + 300, 1), id(T + 60_300, 2));
        let mut tuis = [tui(10, T, T), tui(20, T + 60_000, T + 60_000)];
        let mut p = Pairs::default();
        p.settle(&tuis, &[talk(&a, false), talk(&b, false)], T + 100_000);
        // /new in the first terminal; the server keeps its old conversation open.
        let c = id(T + 200_000, 3);
        tuis[0].input = T + 199_000;
        let talks = [talk(&a, false), talk(&b, false), talk(&c, false)];
        p.heard(&[Event::Opened(c.clone(), T + 200_000)], &tuis, &talks);
        p.settle(&tuis, &talks, T + 200_000);
        assert_eq!(p.get(10), Some(&c));
        assert_eq!(p.get(20), Some(&b));
        assert_eq!(p.holder(&a), None);
    }

    #[test]
    fn a_turn_begins_in_the_terminal_typed_into_last() {
        let (a, b) = (id(T - 900_000, 1), id(T - 800_000, 2));
        let mut tuis = [tui(10, T, T), tui(20, T, T)];
        tuis[0].resumes = true;
        tuis[1].resumes = true;
        let mut p = Pairs::default();
        p.give(10, &a);
        p.give(20, &b);
        // Paired the wrong way round: the first turn tells.
        tuis[1].input = T + 100_000;
        let talks = [talk(&a, true), talk(&b, false)];
        p.heard(&[Event::Began(a.clone(), T + 101_000)], &tuis, &talks);
        p.settle(&tuis, &talks, T + 101_000);
        assert_eq!(p.get(20), Some(&a));
        assert_eq!(p.get(10), Some(&b));
        // Typed at about the same time: it stays where it was.
        tuis[0].input = T + 104_000;
        p.heard(&[Event::Began(a.clone(), T + 104_500)], &tuis, &talks);
        assert_eq!(p.get(20), Some(&a));
        // Nobody typed lately (a goal going on by itself): nothing moves.
        p.heard(&[Event::Began(b.clone(), T + 900_000)], &tuis, &talks);
        assert_eq!(p.get(10), Some(&b));
    }

    #[test]
    fn a_conversation_no_terminal_shows_stays_without_one() {
        let a = id(T + 300, 1);
        let mut p = Pairs::default();
        let tuis = [tui(10, T, T)];
        p.settle(&tuis, &[talk(&a, false)], T + 100_000);
        let d = id(T + 500_000, 4);
        let talks = [talk(&a, false), talk(&d, true)];
        p.heard(
            &[
                Event::Opened(d.clone(), T + 500_000),
                Event::Began(d.clone(), T + 500_100),
            ],
            &tuis,
            &talks,
        );
        p.settle(&tuis, &talks, T + 500_200);
        assert_eq!(p.get(10), Some(&a));
        assert_eq!(p.holder(&d), None);
    }

    #[test]
    fn a_resumed_conversation_goes_to_the_process_that_resumed_it() {
        let old = id(T - 9_000_000, 1);
        let mut t = tui(10, T, T);
        // Just started: it waits for its own conversation, unless it resumes one.
        let mut p = Pairs::default();
        p.settle(&[t.clone()], &[talk(&old, false)], T + 3000);
        assert_eq!(p.get(10), None);
        t.resumes = true;
        p.settle(&[t.clone()], &[talk(&old, false)], T + 3000);
        assert_eq!(p.get(10), Some(&old));
        // Named: that one, wherever it was begun.
        let far = Talk {
            cwd: "/p/other".into(),
            ..talk(&id(T - 5_000_000, 7), false)
        };
        let mut named = tui(30, T, T);
        named.resumes = true;
        named.wants = Some(far.id.clone());
        let mut q = Pairs::default();
        q.settle(&[named], &[talk(&old, false), far.clone()], T + 3000);
        assert_eq!(q.get(30), Some(&far.id));
        // Open in another terminal already: both show it.
        let mut u = tui(20, T + 50_000, T + 50_000);
        u.resumes = true;
        p.settle(&[t, u], &[talk(&old, false)], T + 53_000);
        assert_eq!(p.get(20), Some(&old));
    }

    #[test]
    fn an_ended_process_or_conversation_parts_the_pair() {
        let a = id(T + 300, 1);
        let mut p = Pairs::default();
        p.settle(&[tui(10, T, T)], &[talk(&a, false)], T + 1000);
        assert!(p.get(10).is_some());
        p.settle(&[tui(10, T, T)], &[], T + 2000);
        assert_eq!(p.get(10), None);
        p.settle(&[tui(10, T, T)], &[talk(&a, false)], T + 3000);
        p.settle(&[], &[talk(&a, false)], T + 4000);
        assert_eq!(p.holder(&a), None);
    }

    fn at(mut t: Tui, d: &str) -> Tui {
        t.cwd = d.into();
        t
    }
    fn tk(mut t: Talk, d: &str) -> Talk {
        t.cwd = d.into();
        t
    }
    #[test]
    fn terminals_started_together_in_two_folders_keep_their_own() {
        let (p, q) = (id(T + 5000, 1), id(T + 5500, 2));
        let tuis = [
            at(tui(10, T, T), "/a"),
            at(tui(20, T + 3000, T + 3000), "/b"),
        ];
        let talks = [tk(talk(&p, false), "/a"), tk(talk(&q, false), "/b")];
        let mut s = Pairs::default();
        s.heard(
            &[
                Event::Opened(p.clone(), T + 5010),
                Event::Opened(q.clone(), T + 5510),
            ],
            &tuis,
            &talks,
        );
        s.settle(&tuis, &talks, T + 6000);
        assert_eq!((s.get(10), s.get(20)), (Some(&p), Some(&q)));
    }
    #[test]
    fn of_two_started_together_the_first_gets_the_first() {
        let (p, q) = (id(T + 5000, 1), id(T + 5500, 2));
        let tuis = [tui(10, T, T), tui(20, T + 3000, T + 3000)];
        let talks = [talk(&p, false), talk(&q, false)];
        let mut s = Pairs::default();
        s.heard(
            &[
                Event::Opened(p.clone(), T + 5010),
                Event::Opened(q.clone(), T + 5510),
            ],
            &tuis,
            &talks,
        );
        assert_eq!((s.get(10), s.get(20)), (Some(&p), Some(&q)));
    }
    #[test]
    fn typing_in_one_terminal_takes_nothing_from_another_on_the_same_conversation() {
        let x = id(T + 300, 1);
        let old = id(T - 9_000_000, 9);
        let a = tui(10, T, T);
        let mut b = tui(20, T + 100_000, T + 100_000);
        b.resumes = true;
        b.wants = Some(x.clone());
        let mut talks = vec![talk(&x, false), talk(&old, false)];
        let mut s = Pairs::default();
        s.settle(std::slice::from_ref(&a), &talks, T + 1000);
        s.settle(&[a.clone(), b.clone()], &talks, T + 101_000);
        assert_eq!((s.get(10), s.get(20)), (Some(&x), Some(&x)));
        b.input = T + 200_000;
        talks[0].at_work = true;
        {
            s.heard(
                &[Event::Began(x.clone(), T + 201_000)],
                &[a.clone(), b.clone()],
                &talks,
            );
        }
        s.settle(&[a.clone(), b.clone()], &talks, T + 201_000);
        assert_eq!((s.get(10), s.get(20)), (Some(&x), Some(&x)));
    }
    #[test]
    fn a_queued_message_moves_no_conversation_to_the_terminal_typed_in_since() {
        let (x, y) = (id(T + 300, 1), id(T + 50_300, 2));
        let a = tui(10, T, T + 100_000);
        let b = tui(20, T + 50_000, T + 200_000);
        let talks = vec![talk(&x, false), talk(&y, false)];
        let mut s = Pairs::default();
        s.settle(&[a.clone(), b.clone()], &talks, T + 60_000);
        s.heard(&[Event::Began(x.clone(), T + 201_000)], &[a, b], &talks);
        assert_eq!((s.get(10), s.get(20)), (Some(&x), Some(&y)));
    }
    #[test]
    fn a_resumed_conversation_goes_to_the_terminal_that_named_it() {
        let a = id(T + 300, 1);
        let x = id(T - 9_000_000, 9);
        let mut ta = at(tui(10, T, T), "/a");
        let mut b = at(tui(20, T + 100_000, T + 100_000), "/b");
        b.resumes = true;
        b.wants = Some(x.clone());
        let mut s = Pairs::default();
        s.settle(&[ta.clone()], &[tk(talk(&a, false), "/a")], T + 1000);
        ta.input = T + 90_000;
        let talks = [tk(talk(&a, false), "/a"), tk(talk(&x, false), "/a")];
        s.heard(
            &[Event::Opened(x.clone(), T + 101_000)],
            &[ta.clone(), b.clone()],
            &talks,
        );
        s.settle(&[ta, b], &talks, T + 101_000);
        assert_eq!((s.get(10), s.get(20)), (Some(&a), Some(&x)));
    }
    #[test]
    fn a_terminal_without_a_conversation_yet_takes_nobody_elses() {
        // One waits at a prompt; the next one starts and begins at once.
        let q = id(T + 10_500, 2);
        let tuis = [tui(10, T, T), tui(20, T + 10_000, T + 10_000)];
        let mut p = Pairs::default();
        p.heard(
            &[Event::Opened(q.clone(), T + 10_510)],
            &tuis,
            &[talk(&q, false)],
        );
        assert_eq!((p.get(10), p.get(20)), (None, Some(&q)));
        // After a restart of the daemon, with the first gone on to a conversation begun later.
        let n = id(T + 900_000, 3);
        let tuis = [
            at(tui(10, T, T), "/a"),
            at(tui(20, T + 10_000, T + 10_000), "/b"),
        ];
        let talks = [tk(talk(&q, false), "/b"), tk(talk(&n, false), "/a")];
        let mut p = Pairs::default();
        p.settle(&tuis, &talks, T + 1_000_000);
        assert_eq!((p.get(10), p.get(20)), (Some(&n), Some(&q)));
    }

    #[test]
    fn a_fork_is_its_terminals_own() {
        let old = id(T - 9_000_000, 9);
        let f = id(T + 60_500, 2);
        let mut a = tui(10, T, T);
        a.resumes = true;
        let mut b = tui(20, T + 60_000, T + 60_000);
        b.resumes = false;
        let talks = [talk(&old, false), talk(&f, false)];
        let mut s = Pairs::default();
        s.settle(&[a, b], &talks, T + 900_000);
        assert_eq!((s.get(10), s.get(20)), (Some(&old), Some(&f)));
    }
}
