//! `arch-tracker hook`: what Claude Code runs on each event it is set up for (see claude_hooks).
//! Reads the event from stdin, keeps only what the overlay needs (never the prompt, a tool's
//! input or output, or a message), sends one datagram to the daemon and exits. It never
//! blocks or fails Claude: with no daemon listening it simply exits.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::Read;
use std::path::PathBuf;

/// The daemon's socket for hook events, in the runtime folder (mode 0700).
pub fn socket_path() -> PathBuf {
    crate::util::runtime_dir().join("hook.sock")
}

/// One event, as sent to the daemon.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Msg {
    pub v: u8,
    /// CLOCK_MONOTONIC in microseconds when the hook started: shows how fast events arrive.
    pub t: u64,
    /// Claude Code's process.
    pub pid: u32,
    pub ev: String,
    #[serde(default)]
    pub sid: String,
    /// The session's transcript (watched only for an Esc that stops a turn).
    #[serde(default)]
    pub tp: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub tool: String,
    /// A hash of the tool and its input, so an ask and its answer pair up; 0 when none.
    #[serde(default)]
    pub key: u64,
    /// The event's sub-type: notification type, compaction trigger, end reason, start
    /// source or error type.
    #[serde(default)]
    pub kind: String,
}

/// The fields read from Claude Code's input; everything else is skipped unread.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Input<'a> {
    #[serde(borrow)]
    hook_event_name: Cow<'a, str>,
    #[serde(borrow)]
    session_id: Cow<'a, str>,
    #[serde(borrow)]
    transcript_path: Cow<'a, str>,
    #[serde(borrow)]
    cwd: Cow<'a, str>,
    #[serde(borrow)]
    tool_name: Cow<'a, str>,
    tool_input: Option<serde_json::Value>,
    #[serde(borrow)]
    notification_type: Cow<'a, str>,
    #[serde(borrow)]
    trigger: Cow<'a, str>,
    #[serde(borrow)]
    reason: Cow<'a, str>,
    #[serde(borrow)]
    source: Cow<'a, str>,
    #[serde(borrow)]
    error: Cow<'a, str>,
    #[serde(borrow)]
    mcp_server_name: Cow<'a, str>,
}

const MAX_FIELD: usize = 4096;

fn cap(s: &str) -> String {
    if s.len() <= MAX_FIELD {
        return s.to_string();
    }
    let mut end = MAX_FIELD;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// FNV-1a: a stable 64-bit hash with no dependencies.
pub fn fnv(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in *p {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h.max(1)
}

/// The message for an event's JSON input; None for input that isn't a hook event.
pub fn message(input: &[u8], pid: u32, t: u64) -> Option<Msg> {
    let inp: Input = serde_json::from_slice(input).ok()?;
    if inp.hook_event_name.is_empty() {
        return None;
    }
    let ev = inp.hook_event_name.as_ref();
    let kind = match ev {
        "Notification" => &inp.notification_type,
        "PreCompact" | "PostCompact" => &inp.trigger,
        "SessionEnd" => &inp.reason,
        "SessionStart" => &inp.source,
        "StopFailure" => &inp.error,
        _ => "",
    };
    let key = match (ev, &inp.tool_input) {
        // serde_json's map is ordered by key, so the same input always hashes the same.
        (_, Some(ti)) if !inp.tool_name.is_empty() => {
            fnv(&[inp.tool_name.as_bytes(), ti.to_string().as_bytes()])
        }
        ("Elicitation" | "ElicitationResult", _) => fnv(&[inp.mcp_server_name.as_bytes()]),
        _ => 0,
    };
    Some(Msg {
        v: 1,
        t,
        pid,
        ev: cap(ev),
        sid: cap(&inp.session_id),
        tp: cap(&inp.transcript_path),
        cwd: cap(&inp.cwd),
        tool: cap(&inp.tool_name),
        key,
        kind: cap(kind),
    })
}

pub fn monotonic_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime only writes the timespec it is given.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}

/// (parent pid, command name) of a process, from /proc/<pid>/stat.
fn parent_and_comm(pid: u32) -> Option<(u32, String)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    let comm = s[open + 1..close].to_string();
    let ppid = s[close + 1..].split_whitespace().nth(1)?.parse().ok()?;
    Some((ppid, comm))
}

/// Claude Code's process: our parent, or its parent when a shell ran us (a hook set up in
/// shell form by hand).
fn claude_pid() -> u32 {
    // SAFETY: getppid has no preconditions.
    let mut pid = unsafe { libc::getppid() } as u32;
    for _ in 0..3 {
        match parent_and_comm(pid) {
            Some((pp, comm))
                if matches!(comm.as_str(), "sh" | "bash" | "dash" | "zsh" | "fish") && pp > 1 =>
            {
                pid = pp
            }
            _ => break,
        }
    }
    pid
}

/// The `hook` subcommand. Always exits 0: a hook error must never reach Claude.
pub fn run() {
    let t = monotonic_us();
    // SAFETY: isatty only inspects the descriptor.
    if unsafe { libc::isatty(0) } == 1 {
        println!(
            "arch-tracker hook is run by Claude Code (see \"arch-tracker hooks\"); it reads an event on stdin."
        );
        return;
    }
    let mut input = Vec::with_capacity(16 << 10);
    // Read everything Claude Code writes, so it never sees a broken pipe; the cap only guards
    // against a runaway writer.
    let _ = std::io::stdin()
        .lock()
        .take(256 << 20)
        .read_to_end(&mut input);
    let Some(msg) = message(&input, claude_pid(), t) else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec(&msg) else {
        return;
    };
    if let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() {
        let _ = sock.set_nonblocking(true);
        let _ = sock.send_to(&bytes, socket_path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_what_the_overlay_needs() {
        let input = br#"{"session_id":"s1","transcript_path":"/x/t.jsonl","cwd":"/p",
            "permission_mode":"default","hook_event_name":"PermissionRequest","tool_name":"Bash",
            "tool_input":{"command":"rm -rf build","description":"clean"},
            "permission_suggestions":[{"type":"addRules"}]}"#;
        let m = message(input, 42, 7).unwrap();
        assert_eq!(
            (m.pid, m.t, m.ev.as_str(), m.tool.as_str()),
            (42, 7, "PermissionRequest", "Bash")
        );
        assert_eq!(
            (m.sid.as_str(), m.tp.as_str(), m.cwd.as_str()),
            ("s1", "/x/t.jsonl", "/p")
        );
        assert_ne!(m.key, 0);
        // The command itself is not in the message.
        let wire = serde_json::to_string(&m).unwrap();
        assert!(
            !wire.contains("rm -rf") && !wire.contains("clean"),
            "{wire}"
        );
        // The same call later (its result) pairs with it, whatever the key order.
        let post = br#"{"hook_event_name":"PostToolUse","tool_name":"Bash","session_id":"s1",
            "tool_input":{"description":"clean","command":"rm -rf build"},"tool_response":{"stdout":"x"}}"#;
        assert_eq!(message(post, 42, 8).unwrap().key, m.key);
        let other = br#"{"hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"ls"}}"#;
        assert_ne!(message(other, 42, 9).unwrap().key, m.key);
    }

    #[test]
    fn sub_types_and_odd_input() {
        let n = br#"{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"secret"}"#;
        let m = message(n, 1, 1).unwrap();
        assert_eq!(m.kind, "permission_prompt");
        assert!(!serde_json::to_string(&m).unwrap().contains("secret"));
        let e = br#"{"hook_event_name":"SessionEnd","reason":"clear"}"#;
        assert_eq!(message(e, 1, 1).unwrap().kind, "clear");
        let f = br#"{"hook_event_name":"StopFailure","error":"rate_limit","last_assistant_message":"API Error"}"#;
        assert_eq!(message(f, 1, 1).unwrap().kind, "rate_limit");
        let s = br#"{"hook_event_name":"Stop","last_assistant_message":"done!","stop_hook_active":false}"#;
        let m = message(s, 1, 1).unwrap();
        assert_eq!((m.ev.as_str(), m.key), ("Stop", 0));
        assert!(message(b"", 1, 1).is_none());
        assert!(message(b"not json", 1, 1).is_none());
        assert!(message(br#"{"session_id":"x"}"#, 1, 1).is_none());
        let long = format!(
            r#"{{"hook_event_name":"Stop","cwd":"{}"}}"#,
            "é".repeat(5000)
        );
        assert!(message(long.as_bytes(), 1, 1).unwrap().cwd.len() <= MAX_FIELD);
    }
}
