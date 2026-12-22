//! What runs inside terminal windows: program + project, and AI agent activity.

pub mod agents;
pub mod kitty;
pub mod procfs;
pub mod tools;

use crate::config::Tool;
use serde::Serialize;
use std::path::PathBuf;
use tools::Projects;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TermInfo {
    pub program: String,
    pub project: String,
    /// "kitty" (exact) or "proc" (best guess).
    pub source: &'static str,
    /// The program's process: which agent session is in front of you. Live only, never stored.
    #[serde(skip)]
    pub pid: u32,
}

/// Picks the main process among a pane's foreground processes: an AI tool if present, else the
/// first process whose parent is not itself in the foreground group (helpers are skipped).
fn primary(fg: &[(u32, Vec<String>, String)], tools: &[Tool]) -> Option<usize> {
    if let Some(i) = fg
        .iter()
        .position(|(_, cmd, _)| tools::match_tool(cmd, tools).is_some())
    {
        return Some(i);
    }
    let pids: Vec<u32> = fg.iter().map(|(p, _, _)| *p).collect();
    fg.iter()
        .position(|(p, _, _)| {
            procfs::stat(*p)
                .map(|s| !pids.contains(&s.ppid))
                .unwrap_or(true)
        })
        .or(if fg.is_empty() { None } else { Some(0) })
}

fn describe(
    pid: u32,
    cmd: Vec<String>,
    cwd: String,
    tools: &[Tool],
    projects: &mut Projects,
) -> (String, String, u32) {
    let program = if cmd
        .first()
        .is_some_and(|a| a.chars().any(char::is_whitespace))
    {
        let comm = procfs::stat(pid).map(|s| s.comm);
        let exe = procfs::exe(pid);
        tools::program_name_ex(&cmd, comm.as_deref(), exe.as_deref(), tools)
    } else {
        tools::program_name(&cmd, tools)
    };
    let dir = if cwd.is_empty() {
        procfs::cwd(pid)
    } else {
        Some(PathBuf::from(cwd))
    };
    let project = dir.map(|d| projects.of(&d)).unwrap_or_default();
    (program, project, pid)
}

/// Runs tmux, giving up (and killing it) after a second so a stuck server cannot stall us.
pub(crate) async fn tmux(args: &[&str]) -> Option<std::process::Output> {
    let out = tokio::process::Command::new("tmux")
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(std::time::Duration::from_secs(1), out)
        .await
        .ok()?
        .ok()
}

/// Which tmux server a client's command line names (-L name, -S path): to ask the same one.
fn server_args(cmdline: &[String]) -> Vec<&str> {
    let mut args = cmdline.iter().skip(1).map(String::as_str);
    while let Some(o) = args.next().and_then(|a| a.strip_prefix('-')) {
        // Several letters may share a dash; the one with a value ends them, the value after it or
        // next.
        let Some(i) = o.find(['L', 'S', 'c', 'f', 'T']) else {
            continue;
        };
        let value = Some(&o[i + 1..])
            .filter(|v| !v.is_empty())
            .or_else(|| args.next());
        match (&o[i..=i], value) {
            ("L", Some(v)) => return vec!["-L", v],
            ("S", Some(v)) => return vec!["-S", v],
            _ => {}
        }
    }
    vec![]
}

/// If the program is a tmux client, look through to the active pane of its session.
async fn through_tmux(
    program: &str,
    pid: u32,
    tools: &[Tool],
    projects: &mut Projects,
) -> Option<(String, String, u32)> {
    if program != "tmux" {
        return None;
    }
    let own = procfs::cmdline(pid);
    let server = server_args(&own);
    let tmux = async |args: &[&str]| tmux(&[&server, args].concat()).await;
    // (A client's pane: the active one of its session.)
    let clients = tmux(&["list-clients", "-F", "#{client_pid} #{pane_pid}"]).await?;
    let text = String::from_utf8_lossy(&clients.stdout);
    let shell: u32 = text.lines().find_map(|l| {
        let (client, pane) = l.split_once(' ')?;
        let ours = client.parse::<u32>().ok() == Some(pid);
        ours.then(|| pane.trim().parse().ok())?
    })?;
    let fg = procfs::stat(shell)
        .map(|s| if s.tpgid > 0 { s.tpgid as u32 } else { shell })
        .unwrap_or(shell);
    Some(describe(
        fg,
        procfs::cmdline(fg),
        String::new(),
        tools,
        projects,
    ))
}

/// Inspects a terminal window. kitty is exact; other terminals use /proc and pick the pty
/// that most recently received input.
pub async fn inspect(
    cls: &str,
    pid: i64,
    focused: bool,
    caption: &str,
    tools: &[Tool],
    projects: &mut Projects,
    procs: Option<&procfs::ProcTable>,
) -> Option<TermInfo> {
    if cls.to_lowercase().contains("kitty")
        && let Some(sock) = kitty::socket_for(pid)
    {
        match kitty::ls_front(&sock).await {
            Ok(osws) => {
                let pane = kitty::pick(&osws, focused, caption)?;
                let mut fg: Vec<(u32, Vec<String>, String)> = pane
                    .foreground_processes
                    .into_iter()
                    .map(|f| (f.pid, f.cmdline, f.cwd))
                    .collect();
                if fg.is_empty() && pane.pid != 0 {
                    let cwd = procfs::cwd(pane.pid).unwrap_or_default();
                    let cwd = cwd.to_string_lossy().into_owned();
                    fg.push((pane.pid, procfs::cmdline(pane.pid), cwd));
                }
                let i = primary(&fg, tools)?;
                let (p, cmd, cwd) = fg[i].clone();
                let (mut program, mut project, mut pid) = describe(p, cmd, cwd, tools, projects);
                if let Some((tp, tj, tpid)) = through_tmux(&program, pid, tools, projects).await {
                    program = tp;
                    project = tj;
                    pid = tpid;
                }
                return Some(TermInfo {
                    program,
                    project,
                    source: "kitty",
                    pid,
                });
            }
            Err(e) => tracing::debug!("kitty remote control failed: {e:#}"),
        }
    }
    inspect_proc(pid, tools, projects, procs).await
}

/// The program in front in the shell of a terminal used last.
fn in_front(table: &procfs::ProcTable, term: u32) -> Option<u32> {
    // Shells: direct children of the terminal that own a pty.
    let mut best: Option<(std::time::SystemTime, u32)> = None;
    for &child in table.children_of(term) {
        let Some(s) = table.get(child) else {
            continue;
        };
        let Some(pts) = procfs::pts_path(s.tty_nr) else {
            continue;
        };
        let fg = if s.tpgid > 0 { s.tpgid as u32 } else { s.pid };
        let atime = std::fs::metadata(&pts)
            .and_then(|m| m.accessed())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.map(|(t, _)| atime > t).unwrap_or(true) {
            best = Some((atime, fg));
        }
    }
    best.map(|(_, fg)| fg)
}

async fn inspect_proc(
    term_pid: i64,
    tools: &[Tool],
    projects: &mut Projects,
    procs: Option<&procfs::ProcTable>,
) -> Option<TermInfo> {
    if term_pid <= 0 {
        return None;
    }
    // (What is kept of the last look doesn't have a terminal that has just started.)
    let fg = (procs.and_then(|t| in_front(t, term_pid as u32)))
        .or_else(|| in_front(&procfs::ProcTable::read(), term_pid as u32))?;
    let (mut program, mut project, mut pid) =
        describe(fg, procfs::cmdline(fg), String::new(), tools, projects);
    if let Some((tp, tj, tpid)) = through_tmux(&program, pid, tools, projects).await {
        program = tp;
        project = tj;
        pid = tpid;
    }
    Some(TermInfo {
        program,
        project,
        source: "proc",
        pid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tmux_clients_server_is_read_from_its_command() {
        let of = |s: &str| {
            let v: Vec<String> = s.split(' ').map(String::from).collect();
            server_args(&v).join(" ")
        };
        assert_eq!(of("tmux attach"), "");
        assert_eq!(of("tmux -L work new"), "-L work");
        assert_eq!(of("tmux -2 -f x -S /run/s attach -t a"), "-S /run/s");
        assert_eq!(of("tmux -Lwork"), "-L work");
        assert_eq!(of("tmux -LTOOLS attach"), "-L TOOLS");
        assert_eq!(of("tmux -f/x/TOOLS attach"), "");
        assert_eq!(of("tmux -2L work attach"), "-L work");
        assert_eq!(of("tmux attach -L no"), "");
    }

    /// Run with: KITTY_PID=<pid> cargo test live_kitty -- --ignored --nocapture
    #[tokio::test(flavor = "current_thread")]
    #[ignore]
    async fn live_kitty() {
        let pid: i64 = std::env::var("KITTY_PID").unwrap().parse().unwrap();
        let tools = crate::config::Agents::default().tools;
        let mut projects = Projects::default();
        let exact = inspect("kitty", pid, true, "", &tools, &mut projects, None).await;
        let guess = inspect_proc(pid, &tools, &mut projects, None).await;
        println!(
            "kitty: {exact:?}
proc: {guess:?}"
        );
        assert!(exact.is_some());
    }
}
