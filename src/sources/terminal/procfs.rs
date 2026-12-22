//! Minimal /proc readers (own-user processes only).

use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Default)]
pub struct Stat {
    pub pid: u32,
    pub comm: String,
    pub ppid: u32,
    pub tty_nr: i32,
    pub tpgid: i32,
    pub utime: u64,
    pub stime: u64,
    pub cutime: u64,
    pub cstime: u64,
    /// Memory pages it took: one that starts another mostly takes some, however little time it uses.
    pub minflt: u64,
    /// Start time in clock ticks after boot.
    pub start: u64,
}

pub fn stat(pid: u32) -> Option<Stat> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat(pid, &s)
}

fn parse_stat(pid: u32, s: &str) -> Option<Stat> {
    // comm may contain spaces and parens: it ends at the last ')'.
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    let comm = s.get(open + 1..close)?.to_string();
    let f: Vec<&str> = s.get(close + 2..)?.split(' ').collect();
    // f[0] = state (field 3), so field N is f[N - 3].
    let g = |n: usize| f.get(n - 3).copied().unwrap_or("0");
    Some(Stat {
        pid,
        comm,
        ppid: g(4).parse().ok()?,
        tty_nr: g(7).parse().ok()?,
        tpgid: g(8).parse().ok()?,
        utime: g(14).parse().ok()?,
        stime: g(15).parse().ok()?,
        cutime: g(16).parse().ok()?,
        cstime: g(17).parse().ok()?,
        minflt: g(10).parse().unwrap_or(0),
        start: g(22).parse().unwrap_or(0),
    })
}

/// Seconds since boot.
pub fn uptime_secs() -> Option<f64> {
    std::fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

pub fn cmdline(pid: u32) -> Vec<String> {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| {
            b.split(|c| *c == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Target of /proc/<pid>/exe (the executable actually running).
pub fn exe(pid: u32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

pub fn cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// Bytes written by the process (terminal output, files, sockets).
pub fn wchar(pid: u32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix("wchar:"))
        .and_then(|v| v.trim().parse().ok())
}

/// All processes owned by the current user.
pub fn own_processes() -> Vec<Stat> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::getuid() };
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return vec![];
    };
    let mut out = vec![];
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        match e.metadata() {
            Ok(m) if m.uid() == uid => {}
            _ => continue,
        }
        if let Some(s) = stat(pid) {
            out.push(s);
        }
    }
    out
}

/// When a process started (ms), as of `now`.
pub fn start_ms(pid: u32, now: i64) -> Option<i64> {
    // SAFETY: reads a system constant.
    let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let age = uptime_secs()? - stat(pid)?.start as f64 / tck;
    Some(now - (age * 1000.0) as i64)
}

/// What a process started that still runs (the kernel keeps it per thread).
pub fn started(pid: u32) -> Vec<u32> {
    let threads = std::fs::read_dir(format!("/proc/{pid}/task"));
    let mut out = vec![];
    for t in threads.into_iter().flatten().flatten() {
        let kids = std::fs::read_to_string(t.path().join("children")).unwrap_or_default();
        out.extend(
            kids.split_whitespace()
                .filter_map(|p| p.parse::<u32>().ok()),
        );
    }
    out
}

fn ours(pid: u32) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid can't fail.
    let uid = unsafe { libc::getuid() };
    let m = std::fs::metadata(format!("/proc/{pid}")).ok()?;
    Some(m.uid() == uid)
}

/// How often /proc is listed for processes that are new.
const LIST_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// How often every process is read again, whatever is known of it.
const FULL_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
/// A process is read this many times after it appears before it counts as settled (a new one
/// may still run the program it was made for).
const SETTLED: u8 = 3;

/// Reads /proc for the daemon's regular looks at a fraction of the cost: other users' processes
/// and those that don't matter between looks (no terminal, no agent's work, there for a while)
/// are taken as they were, and all is read afresh once a minute.
#[derive(Default)]
pub struct ProcCache {
    seen: HashMap<u32, (Stat, u8)>,
    foreign: std::collections::HashSet<u32>,
    /// Looked for in the last list and not there (a job whose first process ended).
    lost: std::collections::HashSet<u32>,
    listed_at: Option<std::time::Instant>,
    full_at: Option<std::time::Instant>,
}

impl ProcCache {
    /// `agents`: processes whose own work, and that of what they started, is measured.
    pub fn read(&mut self, agents: &[u32]) -> ProcTable {
        let due = |at: Option<std::time::Instant>, every| at.is_none_or(|t| t.elapsed() >= every);
        let list = due(self.listed_at, LIST_EVERY) || due(self.full_at, FULL_EVERY);
        // Between lists, a terminal's job that isn't known, or a hot process that went (what it
        // made is somebody else's now), means there is something new to list.
        if list || !self.again(agents) {
            self.list(agents);
            self.lost = self.unknown(agents).collect();
        }
        ProcTable::from_procs(self.seen.values().map(|(s, _)| s.clone()).collect())
    }

    /// Reads again the known processes that matter. False: there are some not known yet.
    fn again(&mut self, agents: &[u32]) -> bool {
        // The terminals too (what the processes on a tty were started by): a new tab is theirs.
        let mut hot = self.hot(agents);
        // A terminal's shells are on another tty than itself (it has one when a shell started it).
        let on_tty = self.seen.values().filter(|(s, _)| s.tty_nr != 0);
        let terminals: Vec<u32> = on_tty
            .filter_map(|(s, _)| self.seen.get(&s.ppid).filter(|(p, _)| p.tty_nr != s.tty_nr))
            .map(|(p, _)| p.pid)
            .collect();
        hot.extend(terminals);
        // Those that did something since the last look may have started others.
        let mut look = vec![];
        self.seen.retain(|pid, (s, n)| {
            if *n >= SETTLED && s.tty_nr == 0 && !hot.contains(pid) {
                return true;
            }
            match stat(*pid) {
                Some(new) => {
                    if hot.contains(pid)
                        && (new.utime, new.stime, new.minflt) != (s.utime, s.stime, s.minflt)
                    {
                        look.push(*pid);
                    }
                    *s = new;
                    *n = n.saturating_add(1);
                    true
                }
                None => false,
            }
        });
        // Several of them (each has dozens of threads, asked one by one): all of /proc is less.
        if look.len() > 5 {
            for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
                let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                if !self.seen.contains_key(&pid) && !self.foreign.contains(&pid) {
                    match ours(pid) {
                        Some(true) => {
                            if let Some(s) = stat(pid) {
                                self.seen.insert(pid, (s, 1));
                            }
                        }
                        Some(false) => {
                            self.foreign.insert(pid);
                        }
                        None => {}
                    }
                }
            }
            look.clear();
        }
        while let Some(p) = look.pop() {
            for kid in started(p) {
                if self.seen.contains_key(&kid) || self.foreign.contains(&kid) {
                    continue;
                }
                match ours(kid) {
                    Some(true) => {
                        if let Some(s) = stat(kid) {
                            self.seen.insert(kid, (s, 1));
                            look.push(kid);
                        }
                    }
                    Some(false) => {
                        self.foreign.insert(kid);
                    }
                    // It ended meanwhile.
                    None => {}
                }
            }
        }
        self.unknown(agents).all(|p| self.lost.contains(&p))
    }

    /// Agents, and the jobs terminals run, that aren't among the known processes.
    fn unknown(&self, agents: &[u32]) -> impl Iterator<Item = u32> {
        let jobs = self.seen.values().map(|(s, _)| s.tpgid.max(0) as u32);
        let jobs = jobs.filter(|p| *p != 0 && !self.foreign.contains(p));
        agents
            .iter()
            .copied()
            .chain(jobs)
            .filter(|p| !self.seen.contains_key(p))
    }

    /// The agents and the work they started.
    fn hot(&self, agents: &[u32]) -> std::collections::HashSet<u32> {
        let kids = children_map_of(self.seen.values().map(|(s, _)| (s.pid, s.ppid)));
        // What runs under an agent for long is a helper of its (a language server, an MCP
        // server), not its work: neither it nor what it starts is measured.
        // SAFETY: sysconf only reads a constant.
        let clk = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
        let up = uptime_secs().unwrap_or(0.0);
        let mut hot: std::collections::HashSet<u32> = agents.iter().copied().collect();
        let mut look = agents.to_vec();
        while let Some(p) = look.pop() {
            for k in kids.get(&p).into_iter().flatten() {
                let helper = self.seen.get(k).is_some_and(|(s, _)| {
                    up - s.start as f64 / clk > super::agents::BACKGROUND_SECS
                });
                if !helper && hot.insert(*k) {
                    look.push(*k);
                }
            }
        }
        hot
    }

    /// Lists /proc: what is new is read, what is gone goes, the rest as in `again`.
    fn list(&mut self, agents: &[u32]) {
        self.listed_at = Some(std::time::Instant::now());
        use std::os::unix::fs::MetadataExt;
        let full = self.full_at.is_none_or(|t| t.elapsed() >= FULL_EVERY);
        if full {
            self.full_at = Some(std::time::Instant::now());
            self.foreign.clear();
        }
        // SAFETY: getuid can't fail.
        let uid = unsafe { libc::getuid() };
        let hot = self.hot(agents);
        let mut now = HashMap::with_capacity(self.seen.len() + 8);
        let mut foreign = std::collections::HashSet::with_capacity(self.foreign.len());
        for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if self.foreign.contains(&pid) {
                foreign.insert(pid);
                continue;
            }
            let known = self.seen.remove(&pid);
            if let Some((s, n)) = &known
                && !full
                && *n >= SETTLED
                && s.tty_nr == 0
                && !hot.contains(&pid)
            {
                now.extend(known.map(|k| (pid, k)));
                continue;
            }
            if (known.is_none() || full) && !e.metadata().is_ok_and(|m| m.uid() == uid) {
                foreign.insert(pid);
                continue;
            }
            if let Some(s) = stat(pid) {
                let looks = known.map_or(0, |(_, n)| n).saturating_add(1);
                now.insert(pid, (s, looks));
            }
        }
        self.seen = now;
        self.foreign = foreign;
    }
}

/// One read of /proc (own processes), shared by everything that looks at processes in a tick.
pub struct ProcTable {
    pub procs: Vec<Stat>,
    pub children: HashMap<u32, Vec<u32>>,
    index: HashMap<u32, usize>,
}

impl ProcTable {
    pub fn read() -> Self {
        Self::from_procs(own_processes())
    }

    /// Only a process and those that started it.
    pub fn line_of(pid: u32) -> Self {
        let mut procs: Vec<Stat> = vec![];
        let mut cur = pid;
        while cur > 1
            && procs.len() < 64
            && let Some(s) = stat(cur)
        {
            cur = s.ppid;
            procs.push(s);
        }
        Self::from_procs(procs)
    }

    pub fn from_procs(procs: Vec<Stat>) -> Self {
        let children = children_map(&procs);
        let index = procs.iter().enumerate().map(|(i, s)| (s.pid, i)).collect();
        ProcTable {
            procs,
            children,
            index,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Stat> {
        self.procs.iter()
    }

    pub fn get(&self, pid: u32) -> Option<&Stat> {
        self.index.get(&pid).map(|i| &self.procs[*i])
    }

    pub fn children_of(&self, pid: u32) -> &[u32] {
        self.children
            .get(&pid)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

fn children_map_of(procs: impl Iterator<Item = (u32, u32)>) -> HashMap<u32, Vec<u32>> {
    let mut m: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, ppid) in procs {
        m.entry(ppid).or_default().push(pid);
    }
    m
}

pub fn children_map(procs: &[Stat]) -> HashMap<u32, Vec<u32>> {
    children_map_of(procs.iter().map(|p| (p.pid, p.ppid)))
}

pub fn descendants(root: u32, children: &HashMap<u32, Vec<u32>>) -> Vec<u32> {
    let mut out = vec![];
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        if let Some(c) = children.get(&p) {
            for k in c {
                if out.len() > 4096 {
                    return out;
                }
                out.push(*k);
                stack.push(*k);
            }
        }
    }
    out
}

/// /dev/pts/N for a tty_nr, if it is a pseudo-terminal.
pub fn pts_path(tty_nr: i32) -> Option<PathBuf> {
    let t = tty_nr as u32;
    let major = (t >> 8) & 0xfff;
    let minor = (t & 0xff) | ((t >> 12) & 0xfff00);
    if !(136..=143).contains(&major) {
        return None;
    }
    Some(PathBuf::from(format!(
        "/dev/pts/{}",
        (major - 136) * 256 + minor
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stat_with_spaces_in_comm() {
        let line = "1234 (tmux: client) S 1000 1234 1234 34817 1234 4194560 100 0 0 0 7 3 1 2 20 0 1 0 12345 0 0";
        let s = parse_stat(1234, line).unwrap();
        assert_eq!(s.comm, "tmux: client");
        assert_eq!(s.ppid, 1000);
        assert_eq!(s.tty_nr, 34817);
        assert_eq!(s.tpgid, 1234);
        assert_eq!((s.utime, s.stime, s.cutime, s.cstime), (7, 3, 1, 2));
        assert_eq!(s.start, 12345);
    }

    #[test]
    fn pts_numbers() {
        // major 136, minor 1 -> /dev/pts/1
        assert_eq!(pts_path((136 << 8) | 1), Some(PathBuf::from("/dev/pts/1")));
        assert_eq!(pts_path(1025), None);
    }

    #[test]
    fn a_look_that_remembers_sees_what_a_whole_one_does() {
        let mut c = ProcCache::default();
        let mut kid = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let me = std::process::id();
        for _ in 0..5 {
            let t = c.read(&[me]);
            assert_eq!(t.get(kid.id()).map(|s| s.ppid), Some(me));
            assert!(t.children_of(me).contains(&kid.id()));
        }
        // An agent's work that ended is gone at once.
        let _ = kid.kill();
        let _ = kid.wait();
        assert!(c.read(&[me]).get(kid.id()).is_none());
        // What an agent that worked started since is there at once, not at the next list.
        for (s, _) in c.seen.values_mut() {
            s.utime = s.utime.wrapping_sub(1);
        }
        let mut kid = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        assert!(c.read(&[me]).get(kid.id()).is_some());
        let _ = kid.kill();
        let _ = kid.wait();
        // An agent not known yet is looked for at once.
        let mut kid = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        assert!(c.read(&[kid.id()]).get(kid.id()).is_some());
        let _ = kid.kill();
        let _ = kid.wait();
        // Everything of ours, nothing of anybody else's.
        let all = own_processes().len() as i64;
        let known = c.read(&[]).iter().count() as i64;
        assert!((all - known).abs() <= 20, "{all} {known}");
    }

    #[test]
    fn reads_self() {
        let me = std::process::id();
        assert!(stat(me).is_some());
        assert!(!cmdline(me).is_empty());
    }
}
