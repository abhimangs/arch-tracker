//! Codex sessions for the overlay. Codex runs every terminal session inside its own background
//! server (`codex app-server`, which its terminal UI starts), and that server says, as it
//! happens, what each conversation is doing: idle, working, waiting for your approval or your
//! answer, or stopped on an error. The overlay listens on the server's local socket
//! ($CODEX_HOME/app-server-control/app-server-control.sock: a WebSocket over a Unix socket, with
//! JSON-RPC messages) and only asks which conversations are open and, for each, its folder, state
//! and which app runs it. It never starts, resumes or answers one, and reads nothing any of them
//! says. The ChatGPT app (Codex's desktop app) uses the same server, so its conversations come
//! along: they have no terminal process, and are told apart by the app's name for itself.

use super::pairs::Event;
use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A frame bigger than this is not read (the overlay asks only for short answers).
const FRAME_MAX: usize = 4 << 20;
/// How long to wait before trying the server again: it isn't running, or went away.
/// A server lost for less than this may just be restarting: its sessions stay as they were.
pub const LEFT: Duration = Duration::from_secs(40);
const RETRY_MIN: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(300);
/// How long the server may take to answer the HTTP upgrade before the overlay gives up on it.
const UPGRADE_MAX: Duration = Duration::from_secs(5);
/// A message sent in pieces larger than this is dropped (the overlay reads only short answers).
const PARTIAL_MAX: usize = 16 << 20;

/// What a conversation is doing, as the server says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Idle,
    Working,
    /// Waiting for you to approve a command or a change.
    Approval,
    /// Waiting for your answer to a question.
    Answer,
    /// Its turn ended with a question to you (the ChatGPT app's cards): the server calls it idle,
    /// its log says so.
    Asked,
    /// ... on a card the ChatGPT app keeps until it is answered.
    Card,
    /// Stopped on an error.
    Error,
}

impl Status {
    /// In a turn (working, or waiting for you in one).
    pub fn at_work(self) -> bool {
        matches!(self, Status::Working | Status::Approval | Status::Answer)
    }
}

/// An open conversation: of a terminal session, or of the ChatGPT app.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Thread {
    pub cwd: String,
    /// It runs in the ChatGPT app (Codex's desktop app), not in a terminal.
    pub app: bool,
    pub status: Status,
    /// Its last turn ran into the usage limit, which resets then (ms); None: unknown.
    pub limit: Option<Option<i64>>,
    /// The conversation that sent it out: a subagent's.
    pub parent: Option<String>,
    /// What a subagent is called.
    pub name: String,
    /// When it last changed (ms).
    pub recent: i64,
    /// Idle when first heard of (or after the server came back): how its last turn ended is not
    /// known, only its log tells.
    pub fresh: bool,
    /// Its log, whose end says whether a turn ended with a question.
    pub log: PathBuf,
}

/// What a conversation does now that was doing `was`, by the server's word `st`: a turn that has
/// just ended may have ended with a question, and that stays until the next one.
fn ended_asking(was: Status, st: Status, asked: impl FnOnce() -> Option<Status>) -> Status {
    match (was, st) {
        (Status::Asked | Status::Card, Status::Idle) => was,
        (w, Status::Idle) if w.at_work() => asked().unwrap_or(st),
        _ => st,
    }
}

enum Conn {
    /// Not connected: tried again then.
    Down(Instant),
    /// Waiting for the HTTP upgrade's answer, since when.
    Upgrading(UnixStream, Instant),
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
    /// The id of the initialize request: its reply starts the session.
    init_id: Option<u64>,
    /// The conversations named by the list being read (it comes in pages).
    listing: Vec<String>,
    /// The ids of that list's requests: pages of an older list (asked again since) are ignored.
    list_ids: Vec<u64>,
    /// Which conversation a thread/read was for, and whether it is news (not from the list).
    reading: HashMap<u64, (String, bool)>,
    /// Conversations that are nobody's session (Codex's own, to name one).
    ignored: HashSet<String>,
    /// What was said of conversations since last taken (see take_events).
    events: Vec<Event>,
    /// The request for the usage limits a stopped turn asked for.
    limits_id: Option<u64>,
    pub threads: HashMap<String, Thread>,
    /// When the plan's usage limits reset (ms), from the server's last report.
    resets: Option<i64>,
    /// The server has answered the overlay's hello: questions can go out.
    ready: bool,
    /// The whole list of open conversations was read since.
    listed: bool,
    /// When it was lost, with conversations open.
    left: Option<Instant>,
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

/// Adds a piece of a message that arrives in pieces; false when that would pass PARTIAL_MAX.
fn add_partial(partial: &mut Vec<u8>, piece: &[u8]) -> bool {
    if partial.len() + piece.len() > PARTIAL_MAX {
        return false;
    }
    partial.extend_from_slice(piece);
    true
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
pub fn from_app(originator: &str) -> bool {
    originator.to_ascii_lowercase().contains("desktop")
}

/// A reset time in ms, whether the server gave seconds or ms.
pub fn ms(v: &serde_json::Value) -> Option<i64> {
    let n = v.as_i64()?;
    // Saturating: the server's word for a time is not trusted to be sane.
    Some(if n < 100_000_000_000 {
        n.saturating_mul(1000)
    } else {
        n
    })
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
            init_id: None,
            listing: vec![],
            list_ids: vec![],
            reading: HashMap::new(),
            ignored: HashSet::new(),
            events: vec![],
            limits_id: None,
            threads: HashMap::new(),
            resets: None,
            ready: false,
            listed: false,
            left: None,
        }
    }

    /// The descriptor to poll (-1: none), and whether it should be polled for writing too.
    pub fn fd(&self) -> (RawFd, bool) {
        match &self.conn {
            Conn::Down(_) => (-1, false),
            Conn::Upgrading(s, _) | Conn::Open(s) => (s.as_raw_fd(), !self.outbuf.is_empty()),
        }
    }

    /// When to try connecting again (None: connected).
    pub fn retry_at(&self) -> Option<Instant> {
        match self.conn {
            Conn::Down(at) => Some(at),
            // Give up on a server that doesn't answer the upgrade.
            Conn::Upgrading(_, since) => Some(since + UPGRADE_MAX),
            Conn::Open(_) => None,
        }
    }

    /// The server is there and has said which conversations are open and what each is.
    pub fn settled(&self) -> bool {
        self.ready && self.listed && self.reading.values().all(|(_, news)| *news)
    }

    pub fn connected(&self) -> bool {
        matches!(self.conn, Conn::Open(_))
    }

    /// It went away a moment ago (an update restarts it) and may be back soon.
    pub fn just_left(&self) -> bool {
        self.left.is_some_and(|t| t.elapsed() < LEFT)
    }

    /// The conversations that opened or began a turn since last asked, in order.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// Asks what a conversation is; `news`: it was just heard of.
    fn ask(&mut self, thread: &str, news: bool) {
        if self
            .reading
            .values()
            .any(|(t, n)| t == thread && *n == news)
        {
            return;
        }
        let id = self.request("thread/read", serde_json::json!({"threadId": thread}));
        self.reading.insert(id, (thread.to_string(), news));
    }

    /// Tries the server now rather than at the next retry: a Codex process has just started.
    pub fn soon(&mut self) {
        if let Conn::Down(_) = self.conn {
            self.conn = Conn::Down(Instant::now());
            self.backoff = RETRY_MIN;
        }
    }

    /// Says hello on a new connection; the server's reply starts the session.
    fn start(&mut self) {
        let id = self.request(
            "initialize",
            serde_json::json!({"clientInfo": {"name": "overlay", "title": null, "version": "1"}, "capabilities": {}}),
        );
        self.init_id = Some(id);
    }

    /// Asks which conversations are open, from the first page of the list.
    fn ask_open(&mut self) {
        self.listing.clear();
        let id = self.request("thread/loaded/list", serde_json::json!({}));
        self.list_ids = vec![id];
    }

    /// A conversation the server just said is open: a list on its way, asked for before, may
    /// not name it, and must not drop it.
    fn heard_of(&mut self, id: &str) {
        if !self.listing.iter().any(|l| l == id) {
            self.listing.push(id.to_string());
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
            self.ask_open();
        }
    }

    fn down(&mut self) -> bool {
        let changed = !self.threads.is_empty();
        self.ready = false;
        self.listed = false;
        if changed {
            self.left = Some(Instant::now());
        }
        // Ids start again on the next connection.
        self.next_id = 1;
        self.init_id = None;
        self.threads.clear();
        self.reading.clear();
        self.ignored.clear();
        self.events.clear();
        self.limits_id = None;
        self.listing.clear();
        self.list_ids.clear();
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
                    self.conn = Conn::Upgrading(s, now);
                }
                Err(_) => {
                    return self.down();
                }
            }
        }
        if let Conn::Upgrading(_, since) = self.conn
            && now >= since + UPGRADE_MAX
        {
            return self.down();
        }
        let mut changed = false;
        if self.flush().is_err() {
            return self.down();
        }
        let mut buf = [0u8; 16 << 10];
        loop {
            let read = match &mut self.conn {
                Conn::Upgrading(s, _) | Conn::Open(s) => s.read(&mut buf),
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
        if matches!(self.conn, Conn::Upgrading(..)) {
            let Some(end) = self.inbuf.windows(4).position(|w| w == b"\r\n\r\n") else {
                return changed;
            };
            let head = String::from_utf8_lossy(&self.inbuf[..end]).to_string();
            self.inbuf.drain(..end + 4);
            if !head.starts_with("HTTP/1.1 101") {
                return self.down() || changed;
            }
            let Conn::Upgrading(s, _) = std::mem::replace(&mut self.conn, Conn::Down(now)) else {
                unreachable!()
            };
            self.conn = Conn::Open(s);
            self.backoff = RETRY_MIN;
            self.start();
        }
        while let Some(f) = unframe(&self.inbuf) {
            let Ok((fin, op, payload, used)) = f else {
                return self.down() || changed;
            };
            self.inbuf.drain(..used);
            match op {
                0x1 | 0x0 => {
                    if !add_partial(&mut self.partial, &payload) {
                        return self.down() || changed;
                    }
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
            Conn::Upgrading(s, _) | Conn::Open(s) => s,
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
            if self.init_id == Some(id) {
                // Initialized: then the conversations already open.
                self.init_id = None;
                self.ready = true;
                self.send(serde_json::json!({"method": "initialized"}));
                self.ask_open();
                self.request("account/rateLimits/read", serde_json::json!(null));
                return false;
            }
            if let Some(ids) = result["data"].as_array() {
                // A page of a list asked again since: the newer list says what is open (pruning
                // by the older one would drop what only the newer one's pages name yet).
                if !self.list_ids.contains(&id) {
                    return false;
                }
                // One page of the list. Earlier pages name conversations too, so pruning waits
                // for the last page.
                let page: Vec<String> = ids
                    .iter()
                    .filter_map(|t| t.as_str())
                    .map(String::from)
                    .collect();
                self.listing.extend(page.iter().cloned());
                // Known but in no page: it was closed unseen.
                let gone = result["nextCursor"].is_null()
                    && self.threads.keys().any(|k| !self.listing.contains(k));
                if gone {
                    let listing = &self.listing;
                    self.threads.retain(|k, _| listing.contains(k));
                }
                for t in page
                    .iter()
                    .filter(|t| !self.ignored.contains(*t))
                    .cloned()
                    .collect::<Vec<_>>()
                {
                    self.ask(&t, false);
                }
                if let Some(c) = result["nextCursor"].as_str() {
                    let id = self.request("thread/loaded/list", serde_json::json!({"cursor": c}));
                    self.list_ids.push(id);
                    return gone;
                }
                let first = !std::mem::replace(&mut self.listed, true);
                return gone || first && self.settled();
            }
            if let Some((t, news)) = self.reading.remove(&id) {
                // The last answer awaited: what is open is known as a whole.
                let changed = self.thread(&result["thread"]) | self.settled();
                if news && let Some(k) = self.threads.get(&t) {
                    let at = super::now_ms();
                    self.events.push(Event::Opened(t.clone(), at));
                    if k.status.at_work() {
                        self.events.push(Event::Began(t, at));
                    }
                }
                return changed;
            }
            let full = self.rate_limits(&result["rateLimits"]);
            // A turn stopped on an error, and the plan is used up: that was the error.
            if self.limits_id == Some(id) {
                self.limits_id = None;
                if let Some(at) = full {
                    let mut changed = false;
                    for t in self.threads.values_mut() {
                        // (One told by the numbers of before this answer is set right; one over stays so.)
                        let now = super::now_ms();
                        let open = t.limit.is_none_or(|l| l.is_none_or(|u| u > now));
                        if t.status == Status::Error && t.limit != Some(Some(at)) && open {
                            t.limit = Some(Some(at));
                            changed = true;
                        }
                    }
                    return changed;
                }
            }
            return false;
        }
        let p = &v["params"];
        match v["method"].as_str().unwrap_or("") {
            "thread/started" => {
                // Started while a list is on its way: its pages may not name it, and it is open.
                let id = p["thread"]["id"].as_str().unwrap_or("").to_string();
                if !id.is_empty() {
                    self.heard_of(&id);
                }
                let known = self.threads.contains_key(&id);
                let changed = self.thread(&p["thread"]);
                if !known && self.threads.contains_key(&id) {
                    self.events.push(Event::Opened(id, super::now_ms()));
                }
                changed
            }
            "thread/status/changed" => {
                let Some(id) = p["threadId"].as_str() else {
                    return false;
                };
                if self.ignored.contains(id) {
                    return false;
                }
                if status_of(&p["status"]).is_some() {
                    self.heard_of(id);
                }
                match (status_of(&p["status"]), self.threads.get_mut(id)) {
                    (Some(st), Some(t)) => {
                        let was = t.status;
                        let st = ended_asking(was, st, || {
                            (t.parent.is_none())
                                .then(|| super::codex_log::asked(&t.log))
                                .flatten()
                        });
                        t.status = st;
                        t.fresh &= st == Status::Idle;
                        t.recent = super::now_ms();
                        if st.at_work() && !was.at_work() {
                            self.events.push(Event::Began(id.to_string(), t.recent));
                        }
                        // At work again: whatever limit it had is over.
                        if st == Status::Working {
                            t.limit = None;
                        }
                        if st == Status::Error && was != st && self.limits_id.is_none() {
                            let id =
                                self.request("account/rateLimits/read", serde_json::json!(null));
                            self.limits_id = Some(id);
                        }
                        was != st
                    }
                    (None, Some(_)) => self.threads.remove(id).is_some(),
                    (Some(_), None) => {
                        // A conversation not seen start (opened before): its folder first.
                        self.ask(id, true);
                        false
                    }
                    (None, None) => false,
                }
            }
            "thread/closed" | "thread/deleted" | "thread/archived" => {
                p["threadId"].as_str().is_some_and(|id| {
                    self.ignored.remove(id);
                    self.threads.remove(id).is_some()
                })
            }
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

    /// When the plan's limits reset: the last window that is used up, else the soonest.
    /// Returns that of a used up one.
    fn rate_limits(&mut self, r: &serde_json::Value) -> Option<i64> {
        let windows: Vec<&serde_json::Value> = ["primary", "secondary"]
            .iter()
            .map(|k| &r[*k])
            .filter(|w| w.is_object())
            .collect();
        let full = windows
            .iter()
            .filter(|w| w["usedPercent"].as_f64().is_some_and(|p| p >= 100.0))
            .filter_map(|w| ms(&w["resetsAt"]))
            .max();
        let any = windows.iter().filter_map(|w| ms(&w["resetsAt"])).min();
        if let Some(at) = full.or(any) {
            self.resets = Some(at);
        }
        full
    }

    /// Adds or updates a conversation from the server's description of it. Throwaway ones (Codex's
    /// own, to name a conversation) aren't kept.
    fn thread(&mut self, t: &serde_json::Value) -> bool {
        let Some(id) = t["id"].as_str() else {
            return false;
        };
        if t["ephemeral"].as_bool() == Some(true) {
            self.ignored.insert(id.to_string());
            return false;
        }
        let Some(status) = status_of(&t["status"]) else {
            return self.threads.remove(id).is_some();
        };
        let old = self.threads.get(id);
        let parent = t["parentThreadId"].as_str().map(String::from);
        let log = match t["path"].as_str() {
            Some(p) => PathBuf::from(p),
            None => old.map(|o| o.log.clone()).unwrap_or_default(),
        };
        let status = ended_asking(old.map_or(status, |o| o.status), status, || {
            (parent.is_none())
                .then(|| super::codex_log::asked(&log))
                .flatten()
        });
        let new = Thread {
            cwd: t["cwd"].as_str().unwrap_or("").to_string(),
            app: from_app(t["originator"].as_str().unwrap_or("")),
            status,
            limit: old.and_then(|o| o.limit),
            parent,
            name: ["agentNickname", "agentRole"]
                .iter()
                .find_map(|k| t[*k].as_str())
                .unwrap_or("")
                .to_string(),
            recent: ms(&t["recencyAt"])
                .or_else(|| ms(&t["updatedAt"]))
                .unwrap_or(0),
            fresh: old.map_or(status == Status::Idle, |o| o.fresh),
            log,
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
    fn a_question_at_a_turns_end_stays_until_the_next_turn() {
        use Status::*;
        assert_eq!(ended_asking(Working, Idle, || Some(Asked)), Asked);
        assert_eq!(ended_asking(Working, Idle, || None), Idle);
        assert_eq!(ended_asking(Asked, Idle, || None), Asked);
        assert_eq!(ended_asking(Asked, Working, || Some(Asked)), Working);
        // One idle since before anyone looked: nothing to tell of.
        assert_eq!(ended_asking(Idle, Idle, || Some(Asked)), Idle);
        assert_eq!(ended_asking(Working, Error, || Some(Asked)), Error);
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
        // A subagent says whose it is; a throwaway conversation is nobody's.
        assert!(s.message(&msg(r#"{"method":"thread/started","params":{"thread":{"id":"t2","cwd":"/x","parentThreadId":"t1","agentNickname":"Boyle","status":{"type":"idle"}}}}"#), now));
        assert_eq!(s.threads["t2"].parent.as_deref(), Some("t1"));
        assert_eq!(s.threads["t2"].name, "Boyle");
        assert!(!s.message(&msg(r#"{"method":"thread/started","params":{"thread":{"id":"t3","cwd":"/x","ephemeral":true,"status":{"type":"idle"}}}}"#), now));
        s.outbuf.clear();
        assert!(!s.message(&msg(r#"{"method":"thread/status/changed","params":{"threadId":"t3","status":{"type":"active","activeFlags":[]}}}"#), now));
        assert!(s.outbuf.is_empty() && !s.threads.contains_key("t3"));
        // What opened and what began a turn, in order, once.
        let ev = s.take_events();
        let names: Vec<(&str, bool)> = ev
            .iter()
            .map(|e| match e {
                Event::Opened(id, _) => (id.as_str(), false),
                Event::Began(id, _) => (id.as_str(), true),
            })
            .collect();
        assert_eq!(names, [("t1", false), ("t1", true), ("t2", false)]);
        assert!(s.take_events().is_empty());
        // It closes.
        assert!(s.message(
            &msg(r#"{"method":"thread/closed","params":{"threadId":"t1"}}"#),
            now
        ));
        assert!(!s.threads.contains_key("t1"));
    }

    #[test]
    fn an_error_on_a_used_up_plan_is_its_limit() {
        let mut s = server();
        let now = Instant::now();
        let msg = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        s.message(&msg(r#"{"method":"thread/started","params":{"thread":{"id":"t1","cwd":"/p","status":{"type":"active","activeFlags":[]}}}}"#), now);
        s.message(&msg(r#"{"method":"thread/status/changed","params":{"threadId":"t1","status":{"type":"systemError"}}}"#), now);
        assert!(sent(&s).contains("account/rateLimits/read"));
        let id = s.limits_id.unwrap();
        assert!(s.message(&msg(&format!(r#"{{"id":{id},"result":{{"rateLimits":{{"primary":{{"usedPercent":100,"resetsAt":1795960000}}}}}}}}"#)), now));
        assert_eq!(s.threads["t1"].limit, Some(Some(1_795_960_000_000)));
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
        s.start();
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
                ..Default::default()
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

    /// What the overlay sent, one line per frame (the frames are masked, so unmask them).
    fn sent(s: &Server) -> String {
        let mut out = String::new();
        let mut buf = s.outbuf.as_slice();
        while let Some(Ok((_, _, payload, used))) = unframe(buf) {
            out.push_str(&String::from_utf8_lossy(&payload));
            out.push('\n');
            buf = &buf[used..];
        }
        out
    }

    #[test]
    fn greets_again_after_a_reconnect() {
        let mut s = server();
        let now = Instant::now();
        let msg = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        s.start();
        s.message(&msg(r#"{"id":1,"result":{}}"#), now);
        assert!(s.ready);
        // The connection drops, then comes back: the ids start again from 1.
        s.down();
        assert!(!s.ready);
        s.outbuf.clear();
        s.start();
        assert_eq!(s.init_id, Some(1));
        s.message(&msg(r#"{"id":1,"result":{}}"#), now);
        assert!(s.ready);
        assert!(sent(&s).contains("thread/loaded/list"));
    }

    #[test]
    fn prunes_only_after_the_last_page() {
        let mut s = server();
        let now = Instant::now();
        let msg = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        s.start();
        s.message(&msg(r#"{"id":1,"result":{}}"#), now);
        // Known from before: one still open (on page 1), one closed.
        for id in ["a", "gone"] {
            s.threads.insert(
                id.into(),
                Thread {
                    cwd: "/x".into(),
                    app: false,
                    status: Status::Idle,
                    limit: None,
                    ..Default::default()
                },
            );
        }
        // Page 1 (the list asked, id 2) names "a" and has a cursor: nothing is pruned yet.
        assert!(!s.message(
            &msg(r#"{"id":2,"result":{"data":["a"],"nextCursor":"c1"}}"#),
            now
        ));
        assert!(s.threads.contains_key("gone"));
        // Page 2 (the request with the cursor, id 5) is the last: "gone" is pruned, "a" is kept.
        assert!(s.message(
            &msg(r#"{"id":5,"result":{"data":["b"],"nextCursor":null}}"#),
            now
        ));
        assert!(s.threads.contains_key("a"));
        assert!(!s.threads.contains_key("gone"));
    }

    #[test]
    fn an_older_list_asked_again_prunes_nothing() {
        let mut s = server();
        let now = Instant::now();
        let msg = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        s.start();
        s.message(&msg(r#"{"id":1,"result":{}}"#), now);
        s.threads.insert(
            "a".into(),
            Thread {
                cwd: "/x".into(),
                app: false,
                status: Status::Working,
                limit: None,
                ..Default::default()
            },
        );
        // Page 1 of the first list (id 2) has a cursor: "b" is read (id 4), page 2 asked (id 5).
        s.message(
            &msg(r#"{"id":2,"result":{"data":["b"],"nextCursor":"c1"}}"#),
            now,
        );
        // A Codex process started: the list is asked again before page 2 came.
        s.relook();
        // The old list's last page doesn't name "a": it is ignored, "a" stays.
        assert!(!s.message(
            &msg(r#"{"id":5,"result":{"data":[],"nextCursor":null}}"#),
            now
        ));
        assert!(s.threads.contains_key("a"));
        // The new list's answer counts.
        let id = s.next_id - 1;
        assert!(s.message(
            &msg(&format!(
                r#"{{"id":{id},"result":{{"data":[],"nextCursor":null}}}}"#
            )),
            now
        ));
        assert!(!s.threads.contains_key("a"));
    }

    #[test]
    fn soon_retries_a_missing_server_now() {
        let mut s = server();
        let now = Instant::now();
        // The socket is missing: the next try is minutes away.
        s.backoff = RETRY_MAX;
        s.poll(now);
        assert!(s.retry_at().unwrap() > now + Duration::from_secs(60));
        s.soon();
        assert!(s.retry_at().unwrap() <= Instant::now());
        assert_eq!(s.backoff, RETRY_MIN);
        // Connected already: nothing to do.
        let (a, _b) = UnixStream::pair().unwrap();
        s.conn = Conn::Open(a);
        s.soon();
        assert!(matches!(s.conn, Conn::Open(_)));
    }

    #[test]
    fn gives_up_on_an_upgrade_that_never_answers() {
        let mut s = server();
        let (a, _b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        let since = Instant::now();
        s.conn = Conn::Upgrading(a, since);
        assert_eq!(s.retry_at(), Some(since + UPGRADE_MAX));
        assert!(s.fd().0 >= 0);
        // Within the deadline: still waiting.
        s.poll(since + Duration::from_secs(1));
        assert!(matches!(s.conn, Conn::Upgrading(..)));
        // Past it: down, to try again later.
        s.poll(since + UPGRADE_MAX + Duration::from_millis(1));
        assert!(matches!(s.conn, Conn::Down(_)));
    }

    #[test]
    fn a_message_in_pieces_has_a_size_cap() {
        let mut partial = vec![];
        let piece = vec![0u8; FRAME_MAX];
        for _ in 0..PARTIAL_MAX / FRAME_MAX {
            assert!(add_partial(&mut partial, &piece));
        }
        assert_eq!(partial.len(), PARTIAL_MAX);
        assert!(!add_partial(&mut partial, &piece));
        assert_eq!(partial.len(), PARTIAL_MAX);
    }

    #[test]
    fn asks_for_what_is_already_open() {
        let mut s = server();
        let now = Instant::now();
        let msg = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        s.start();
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
            .find(|(_, t)| t.0 == "b")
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
                ..Default::default()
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
