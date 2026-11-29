//! Codex sessions for the overlay. Codex runs every terminal session inside its own background
//! server (`codex app-server`, which its terminal UI starts), and that server says, as it
//! happens, what each conversation is doing: idle, working, waiting for your approval or your
//! answer, or stopped on an error. The overlay listens on the server's local socket
//! ($CODEX_HOME/app-server-control/app-server-control.sock: a WebSocket over a Unix socket, with
//! JSON-RPC messages) and only asks which conversations are open and, for each, its folder, state
//! and which app runs it. It never starts, resumes or answers one, and reads nothing any of them
//! says. The ChatGPT app (Codex's desktop app) uses the same server, so its conversations come
//! along: they have no terminal process, and are told apart by the app's name for itself.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A frame bigger than this is not read (the overlay asks only for short answers).
const FRAME_MAX: usize = 4 << 20;
/// How long to wait before trying the server again: it isn't running, or went away.
const RETRY_MIN: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(300);

/// What a conversation is doing, as the server says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Idle,
    Working,
    /// Waiting for you to approve a command or a change.
    Approval,
    /// Waiting for your answer to a question.
    Answer,
    /// Stopped on an error.
    Error,
}

/// An open conversation: of a terminal session, or of the ChatGPT app.
#[derive(Debug, Clone, PartialEq)]
pub struct Thread {
    pub cwd: String,
    /// It runs in the ChatGPT app (Codex's desktop app), not in a terminal.
    pub app: bool,
    pub status: Status,
    /// Its last turn ran into the usage limit, which resets then (ms); None: unknown.
    pub limit: Option<Option<i64>>,
}

enum Conn {
    /// Not connected: tried again then.
    Down(Instant),
    /// Waiting for the HTTP upgrade's answer.
    Upgrading(UnixStream),
    Open(UnixStream),
}

/// The overlay's connection to Codex's server and what it knows from it.
pub struct Server {
    socket: PathBuf,
    conn: Conn,
    backoff: Duration,
    inbuf: Vec<u8>,
    outbuf: Vec<u8>,
    /// A message arriving in pieces.
    partial: Vec<u8>,
    next_id: u64,
    /// Which conversation a thread/read was for.
    reading: HashMap<u64, String>,
    pub threads: HashMap<String, Thread>,
    /// When the plan's usage limits reset (ms), from the server's last report.
    resets: Option<i64>,
    /// The server has answered the overlay's hello: questions can go out.
    ready: bool,
}

/// Codex's home: $CODEX_HOME, else ~/.codex.
pub fn home() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::util::home().join(".codex"))
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    // SAFETY: fills the buffer it is given; on failure the bytes stay zero (still a valid key).
    unsafe { libc::getrandom(b.as_mut_ptr() as *mut libc::c_void, N, 0) };
    b
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// A frame read: whether it is the last of its message, its opcode, its payload, and the bytes
/// it took.
type Frame = (bool, u8, Vec<u8>, usize);

/// A text frame from the client (masked, as the protocol wants).
fn frame(text: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut f = vec![0x81u8];
    match text.len() {
        n if n < 126 => f.push(0x80 | n as u8),
        n if n <= 0xffff => {
            f.push(0x80 | 126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            f.push(0x80 | 127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    f.extend_from_slice(&mask);
    f.extend(text.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    f
}

/// One frame off the front of \`buf\`: (fin, opcode, payload, its length in bytes) when whole.
fn unframe(buf: &[u8]) -> Option<Result<Frame, ()>> {
    if buf.len() < 2 {
        return None;
    }
    let (fin, op, masked) = (buf[0] & 0x80 != 0, buf[0] & 0x0f, buf[1] & 0x80 != 0);
    let (len, mut at) = match buf[1] & 0x7f {
        126 => (
            u16::from_be_bytes(buf.get(2..4)?.try_into().ok()?) as usize,
            4,
        ),
        127 => (
            u64::from_be_bytes(buf.get(2..10)?.try_into().ok()?) as usize,
            10,
        ),
        n => (n as usize, 2),
    };
    if len > FRAME_MAX {
        return Some(Err(()));
    }
    let mask = if masked {
        let m: [u8; 4] = buf.get(at..at + 4)?.try_into().ok()?;
        at += 4;
        Some(m)
    } else {
        None
    };
    let body = buf.get(at..at + len)?;
    let payload = match mask {
        Some(m) => body.iter().enumerate().map(|(i, b)| b ^ m[i % 4]).collect(),
        None => body.to_vec(),
    };
    Some(Ok((fin, op, payload, at + len)))
}

/// A conversation's status from the server's words for it (None: not loaded).
fn status_of(v: &serde_json::Value) -> Option<Status> {
    Some(match v["type"].as_str()? {
        "idle" => Status::Idle,
        "systemError" => Status::Error,
        "active" => {
            let flags = v["activeFlags"].as_array();
            let has = |f: &str| flags.is_some_and(|a| a.iter().any(|x| x.as_str() == Some(f)));
            if has("waitingOnApproval") {
                Status::Approval
            } else if has("waitingOnUserInput") {
                Status::Answer
            } else {
                Status::Working
            }
        }
        _ => return None,
    })
}

/// Whether a conversation was started by the ChatGPT app ("Codex Desktop", "codex_work_desktop"),
/// from the name the app gives the server.
fn from_app(originator: &str) -> bool {
    originator.to_ascii_lowercase().contains("desktop")
}

/// A reset time in ms, whether the server gave seconds or ms.
fn ms(v: &serde_json::Value) -> Option<i64> {
    let n = v.as_i64()?;
    Some(if n < 100_000_000_000 { n * 1000 } else { n })
}

impl Server {
    pub fn new() -> Server {
        Server::at(home().join("app-server-control/app-server-control.sock"))
    }

    pub fn at(socket: PathBuf) -> Server {
        Server {
            socket,
            conn: Conn::Down(Instant::now()),
            backoff: RETRY_MIN,
            inbuf: vec![],
            outbuf: vec![],
            partial: vec![],
            next_id: 1,
            reading: HashMap::new(),
            threads: HashMap::new(),
            resets: None,
            ready: false,
        }
    }

    /// The descriptor to poll (-1: none), and whether it should be polled for writing too.
    pub fn fd(&self) -> (RawFd, bool) {
        match &self.conn {
            Conn::Down(_) => (-1, false),
            Conn::Upgrading(s) | Conn::Open(s) => (s.as_raw_fd(), !self.outbuf.is_empty()),
        }
    }

    /// When to try connecting again (None: connected).
    pub fn retry_at(&self) -> Option<Instant> {
        match self.conn {
            Conn::Down(at) => Some(at),
            _ => None,
        }
    }

    fn send(&mut self, v: serde_json::Value) {
        let text = v.to_string();
        self.outbuf.extend(frame(text.as_bytes(), random()));
    }

    fn request(&mut self, method: &str, params: serde_json::Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(serde_json::json!({"method": method, "id": id, "params": params}));
        id
    }

    /// Asks again which conversations are open and what each does (a Codex process started or
    /// stopped working: in case a change wasn't announced to this connection).
    pub fn relook(&mut self) {
        if self.ready {
            self.request("thread/loaded/list", serde_json::json!({}));
        }
    }

    fn down(&mut self) -> bool {
        let changed = !self.threads.is_empty();
        self.ready = false;
        self.threads.clear();
        self.reading.clear();
        self.inbuf.clear();
        self.outbuf.clear();
        self.partial.clear();
        self.conn = Conn::Down(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(RETRY_MAX);
        changed
    }

    /// Connects when due, sends what waits and reads what arrived. Returns whether what is
    /// known of the conversations changed.
    pub fn poll(&mut self, now: Instant) -> bool {
        if let Conn::Down(at) = self.conn {
            if now < at {
                return false;
            }
            // Codex isn't installed, or its server isn't running: nothing to do (a stat call).
            if !self.socket.exists() {
                self.conn = Conn::Down(now + RETRY_MAX);
                return false;
            }
            match UnixStream::connect(&self.socket) {
                Ok(s) => {
                    let _ = s.set_nonblocking(true);
                    let key = base64(&random::<16>());
                    self.outbuf = format!(
                        "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
                    )
                    .into_bytes();
                    self.conn = Conn::Upgrading(s);
                }
                Err(_) => {
                    return self.down();
                }
            }
        }
        let mut changed = false;
        if self.flush().is_err() {
            return self.down();
        }
        let mut buf = [0u8; 16 << 10];
        loop {
            let read = match &mut self.conn {
                Conn::Upgrading(s) | Conn::Open(s) => s.read(&mut buf),
                Conn::Down(_) => return changed,
            };
            match read {
                Ok(0) => return self.down() || changed,
                Ok(n) => self.inbuf.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return self.down() || changed,
            }
            if self.inbuf.len() > FRAME_MAX * 2 {
                return self.down() || changed;
            }
        }
        if matches!(self.conn, Conn::Upgrading(_)) {
            let Some(end) = self.inbuf.windows(4).position(|w| w == b"\r\n\r\n") else {
                return changed;
            };
            let head = String::from_utf8_lossy(&self.inbuf[..end]).to_string();
            self.inbuf.drain(..end + 4);
            if !head.starts_with("HTTP/1.1 101") {
                return self.down() || changed;
            }
            let Conn::Upgrading(s) = std::mem::replace(&mut self.conn, Conn::Down(now)) else {
                unreachable!()
            };
            self.conn = Conn::Open(s);
            self.backoff = RETRY_MIN;
            self.request(
                "initialize",
                serde_json::json!({"clientInfo": {"name": "overlay", "title": null, "version": "1"}, "capabilities": {}}),
            );
        }
        while let Some(f) = unframe(&self.inbuf) {
            let Ok((fin, op, payload, used)) = f else {
                return self.down() || changed;
            };
            self.inbuf.drain(..used);
            match op {
                0x1 | 0x0 => {
                    self.partial.extend_from_slice(&payload);
                    if fin {
                        let text = std::mem::take(&mut self.partial);
                        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&text) {
                            changed |= self.message(&v, now);
                        }
                    }
                }
                0x8 => return self.down() || changed,
                0x9 => {
                    // A ping: answered with its payload.
                    let mut pong = vec![0x8a, 0x80 | payload.len().min(125) as u8];
                    let mask: [u8; 4] = random();
                    pong.extend_from_slice(&mask);
                    pong.extend(
                        payload
                            .iter()
                            .take(125)
                            .enumerate()
                            .map(|(i, b)| b ^ mask[i % 4]),
                    );
                    self.outbuf.extend(pong);
                }
                _ => {}
            }
        }
        if self.flush().is_err() {
            return self.down() || changed;
        }
        changed
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let s = match &mut self.conn {
            Conn::Upgrading(s) | Conn::Open(s) => s,
            Conn::Down(_) => return Ok(()),
        };
        while !self.outbuf.is_empty() {
            match s.write(&self.outbuf) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.outbuf.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Handles one message from the server; returns whether a conversation changed.
    fn message(&mut self, v: &serde_json::Value, _now: Instant) -> bool {
        if let Some(id) = v["id"].as_u64() {
            let result = &v["result"];
            if id == 1 {
                // Initialized: then the conversations already open.
                self.ready = true;
                self.send(serde_json::json!({"method": "initialized"}));
                self.request("thread/loaded/list", serde_json::json!({}));
                self.request("account/rateLimits/read", serde_json::json!(null));
                return false;
            }
            if let Some(ids) = result["data"].as_array() {
                // A first page that doesn't name a conversation we know: it was closed unseen.
                let open: Vec<&str> = ids.iter().filter_map(|t| t.as_str()).collect();
                let gone = result["nextCursor"].is_null()
                    && self.threads.keys().any(|k| !open.contains(&k.as_str()));
                if gone {
                    self.threads.retain(|k, _| open.contains(&k.as_str()));
                }
                for t in ids.iter().filter_map(|t| t.as_str()) {
                    let id = self.request("thread/read", serde_json::json!({"threadId": t}));
                    self.reading.insert(id, t.to_string());
                }
                if let Some(c) = result["nextCursor"].as_str() {
                    self.request("thread/loaded/list", serde_json::json!({"cursor": c}));
                }
                return gone;
            }
            if self.reading.remove(&id).is_some() {
                return self.thread(&result["thread"]);
            }
            self.rate_limits(&result["rateLimits"]);
            return false;
        }
        let p = &v["params"];
        match v["method"].as_str().unwrap_or("") {
            "thread/started" => self.thread(&p["thread"]),
            "thread/status/changed" => {
                let Some(id) = p["threadId"].as_str() else {
                    return false;
                };
                match (status_of(&p["status"]), self.threads.get_mut(id)) {
                    (Some(st), Some(t)) => {
                        let was = t.status;
                        t.status = st;
                        // At work again: whatever limit it had is over.
                        if st == Status::Working {
                            t.limit = None;
                        }
                        was != st
                    }
                    (None, Some(_)) => self.threads.remove(id).is_some(),
                    (Some(_), None) => {
                        // A conversation not seen start (opened before): its folder first.
                        let rid = self.request("thread/read", serde_json::json!({"threadId": id}));
                        self.reading.insert(rid, id.to_string());
                        false
                    }
                    (None, None) => false,
                }
            }
            "thread/closed" | "thread/deleted" | "thread/archived" => p["threadId"]
                .as_str()
                .is_some_and(|id| self.threads.remove(id).is_some()),
            "turn/completed" => {
                let id = p["threadId"].as_str().unwrap_or("");
                let error = p["turn"]["error"].to_string();
                match self.threads.get_mut(id) {
                    Some(t) if error.contains("usageLimitExceeded") => {
                        t.limit = Some(self.resets);
                        true
                    }
                    _ => false,
                }
            }
            "account/rateLimits/updated" => {
                self.rate_limits(&p["rateLimits"]);
                false
            }
            _ => false,
        }
    }

    /// When the plan's limits reset: the soonest window that is used up, else the soonest.
    fn rate_limits(&mut self, r: &serde_json::Value) {
        let windows: Vec<&serde_json::Value> = ["primary", "secondary"]
            .iter()
            .map(|k| &r[*k])
            .filter(|w| w.is_object())
            .collect();
        let full = windows
            .iter()
            .filter(|w| w["usedPercent"].as_f64().is_some_and(|p| p >= 100.0))
            .filter_map(|w| ms(&w["resetsAt"]))
            .min();
        let any = windows.iter().filter_map(|w| ms(&w["resetsAt"])).min();
        if let Some(at) = full.or(any) {
            self.resets = Some(at);
        }
    }

    /// Adds or updates a conversation from the server's description of it. Subagents' and
    /// throwaway conversations aren't sessions of their own.
    fn thread(&mut self, t: &serde_json::Value) -> bool {
        let Some(id) = t["id"].as_str() else {
            return false;
        };
        if t["parentThreadId"].is_string() || t["ephemeral"].as_bool() == Some(true) {
            return false;
        }
        let Some(status) = status_of(&t["status"]) else {
            return self.threads.remove(id).is_some();
        };
        let new = Thread {
            cwd: t["cwd"].as_str().unwrap_or("").to_string(),
            app: from_app(t["originator"].as_str().unwrap_or("")),
            status,
            limit: self.threads.get(id).and_then(|o| o.limit),
        };
        if self.threads.get(id) == Some(&new) {
            return false;
        }
        self.threads.insert(id.to_string(), new);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_go_out_masked_and_come_back() {
        let text = br#"{"method":"initialized"}"#;
        let f = frame(text, [1, 2, 3, 4]);
        assert_eq!(f[0], 0x81);
        assert_eq!(f[1], 0x80 | text.len() as u8);
        let (fin, op, payload, used) = unframe(&f).unwrap().unwrap();
        assert!(fin && op == 1 && used == f.len());
        assert_eq!(payload, text);
        // The server's are unmasked; a long one carries a 16-bit length.
        let long = vec![b'x'; 300];
        let mut s = vec![0x81, 126];
        s.extend_from_slice(&300u16.to_be_bytes());
        s.extend_from_slice(&long);
        let (_, _, p, used) = unframe(&s).unwrap().unwrap();
        assert_eq!((p.len(), used), (300, s.len()));
        // Not all there yet.
        assert!(unframe(&s[..100]).is_none());
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64(&[0u8; 16]).len(), 24);
    }

    fn server() -> Server {
        Server::at(PathBuf::from("/nonexistent"))
    }

    #[test]
    fn follows_conversations_from_the_servers_words() {
        let mut s = server();
        let now = Instant::now();
        let msg = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        // A conversation starts: idle, in its folder.
        assert!(s.message(&msg(r#"{"method":"thread/started","params":{"thread":{"id":"t1","cwd":"/home/u/site","status":{"type":"idle"}}}}"#), now));
        assert_eq!(s.threads["t1"].status, Status::Idle);
        // Working, then waiting for an approval, then for an answer.
        let status = |flags: &str| {
            format!(
                r#"{{"method":"thread/status/changed","params":{{"threadId":"t1","status":{{"type":"active","activeFlags":[{flags}]}}}}}}"#
            )
        };
        assert!(s.message(&msg(&status("")), now));
        assert_eq!(s.threads["t1"].status, Status::Working);
        assert!(s.message(&msg(&status(r#""waitingOnApproval""#)), now));
        assert_eq!(s.threads["t1"].status, Status::Approval);
        assert!(s.message(&msg(&status(r#""waitingOnUserInput""#)), now));
        assert_eq!(s.threads["t1"].status, Status::Answer);
        // The same again changes nothing.
        assert!(!s.message(&msg(&status(r#""waitingOnUserInput""#)), now));
        // The plan's limit: the turn ends on it, and it waits for the reset.
        s.message(&msg(r#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"primary":{"usedPercent":100,"resetsAt":1795960000},"secondary":{"usedPercent":40,"resetsAt":1796300000}}}}"#), now);
        assert!(s.message(&msg(r#"{"method":"turn/completed","params":{"threadId":"t1","turn":{"status":"failed","error":{"message":"limit","codexErrorInfo":"usageLimitExceeded"}}}}"#), now));
        assert_eq!(s.threads["t1"].limit, Some(Some(1_795_960_000_000)));
        // Subagents and throwaway conversations are no sessions of their own.
        assert!(!s.message(&msg(r#"{"method":"thread/started","params":{"thread":{"id":"t2","cwd":"/x","parentThreadId":"t1","status":{"type":"idle"}}}}"#), now));
        assert!(!s.message(&msg(r#"{"method":"thread/started","params":{"thread":{"id":"t3","cwd":"/x","ephemeral":true,"status":{"type":"idle"}}}}"#), now));
        // It closes.
        assert!(s.message(
            &msg(r#"{"method":"thread/closed","params":{"threadId":"t1"}}"#),
            now
        ));
        assert!(s.threads.is_empty());
    }

    #[test]
    fn looks_again_only_once_greeted() {
        let mut s = server();
        s.relook();
        assert!(
            s.outbuf.is_empty(),
            "no question before the hello is answered"
        );
        let msg = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        s.message(&msg(r#"{"id":1,"result":{}}"#), Instant::now());
        s.outbuf.clear();
        s.relook();
        assert!(!s.outbuf.is_empty());
        // A conversation known but no longer listed was closed unseen.
        s.threads.insert(
            "old".into(),
            Thread {
                cwd: "/x".into(),
                app: false,
                status: Status::Idle,
                limit: None,
            },
        );
        let id = s.next_id - 1;
        assert!(s.message(
            &msg(&format!(
                r#"{{"id":{id},"result":{{"data":[],"nextCursor":null}}}}"#
            )),
            Instant::now()
        ));
        assert!(s.threads.is_empty());
    }

    #[test]
    fn asks_for_what_is_already_open() {
        let mut s = server();
        let now = Instant::now();
        let msg = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        s.next_id = 2;
        s.message(&msg(r#"{"id":1,"result":{"userAgent":"x"}}"#), now);
        assert!(String::from_utf8_lossy(&s.outbuf).len() > 10);
        s.outbuf.clear();
        // The list of open conversations: each is read.
        s.message(
            &msg(r#"{"id":2,"result":{"data":["a","b"],"nextCursor":null}}"#),
            now,
        );
        assert_eq!(s.reading.len(), 2);
        let (rid, _) = s
            .reading
            .iter()
            .find(|(_, t)| *t == "b")
            .map(|(k, v)| (*k, v.clone()))
            .unwrap();
        let answer = format!(
            r#"{{"id":{rid},"result":{{"thread":{{"id":"b","cwd":"/home/u/api","status":{{"type":"active","activeFlags":[]}}}}}}}}"#
        );
        assert!(s.message(&msg(&answer), now));
        assert_eq!(
            s.threads["b"],
            Thread {
                cwd: "/home/u/api".into(),
                app: false,
                status: Status::Working,
                limit: None
            }
        );
        // The ChatGPT app's conversations say so.
        assert!(s.message(&msg(r#"{"method":"thread/started","params":{"thread":{"id":"c","cwd":"/home/u/web","originator":"Codex Desktop","status":{"type":"idle"}}}}"#), now));
        assert!(s.threads["c"].app && !s.threads["b"].app);
        assert!(
            from_app("codex_work_desktop") && !from_app("codex-tui") && !from_app("codex_vscode")
        );
    }
}
