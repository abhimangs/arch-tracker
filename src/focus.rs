//! Brings an AI agent's terminal forward (a click on its notice or on the Claude overlay): the
//! tmux pane it runs in, the kitty tab and pane or the Ghostty tab, and the desktop window that
//! shows them (through KWin, Hyprland, Sway, niri or the GNOME extension).

use crate::sources::terminal::{kitty, procfs, tmux};
use anyhow::{Result, bail};
use zbus::Connection;

pub async fn agent(conn: &Connection, pid: u32) -> Result<()> {
    let table = procfs::ProcTable::read();
    let mut chain = ancestors(&table, pid);
    if chain.is_empty() {
        bail!("process {pid} has ended");
    }
    // In tmux: show its pane, then go on from the terminal attached to that session.
    let in_tmux = chain
        .iter()
        .any(|p| table.get(*p).is_some_and(|s| s.comm.starts_with("tmux")));
    if in_tmux && let Some((client, pane)) = tmux_select(&chain).await {
        let Some(client) = client else {
            // Detached: no terminal shows it. One that attaches to this very pane.
            let Some(tmux) = on_path("tmux") else {
                bail!("tmux was not found");
            };
            let args = [tmux, "attach-session".into(), "-t".into(), pane];
            return open(conn, &table, &args, &crate::util::home().to_string_lossy()).await;
        };
        chain = ancestors(&table, client);
    }
    // One terminal started from another: the session is in the nearest.
    chain = to_terminal(&table, chain);
    let mut caption = None;
    for p in &chain {
        if table.get(*p).is_none_or(|s| s.comm != "kitty") {
            continue;
        }
        if let Some(sock) = kitty::socket_for(*p as i64)
            && let Ok(osws) = kitty::ls(&sock).await
            && let Some(w) = osws
                .iter()
                .flat_map(|o| &o.tabs)
                .flat_map(|t| &t.windows)
                .find(|w| w.holds(&chain))
        {
            // The tab and pane; the window is raised below even if kitty refuses.
            if kitty::focus_window(&sock, w.id).await.is_ok() {
                caption = Some(w.title.clone());
            }
        }
        break;
    }
    // Ghostty: its own action switches to the exact tab (and split).
    if caption.is_none() {
        for p in &chain {
            if ghostty_present(conn, *p, &chain, &table).await.is_some() {
                break;
            }
        }
    }
    raise(conn, &chain, caption.as_deref()).await
}

/// Raises the window of one of these processes, the one with this title if it has several.
async fn raise(conn: &Connection, chain: &[u32], caption: Option<&str>) -> Result<()> {
    use crate::sources::wm::Wm;
    match crate::sources::wm::detect() {
        Wm::Kwin => crate::sources::kwin::activate(conn, chain, caption).await,
        Wm::Hyprland(dir) => crate::sources::hyprland::focus(&dir, chain, caption).await,
        Wm::Sway(sock) => crate::sources::sway::focus(&sock, chain, caption).await,
        Wm::Niri(sock) => crate::sources::niri::focus(&sock, chain, caption).await,
        Wm::Gnome => crate::sources::gnome::activate(conn, chain, caption).await,
        Wm::Unsupported(name) => anyhow::bail!("windows can't be brought forward on {name}"),
    }
}

/// Opens a conversation of the ChatGPT app in it. The app switches to it; its window is raised
/// from here (Wayland lets no app do that by itself).
pub async fn chatgpt(conn: &Connection, thread: &str) -> Result<()> {
    let Some(link) = crate::overlay::desktop::codex_link(thread) else {
        bail!("not a conversation's id");
    };
    let windows: Vec<u32> = procfs::ProcTable::read()
        .iter()
        .filter(|s| s.comm.eq_ignore_ascii_case("chatgpt") && here(s.pid))
        .map(|s| s.pid)
        .collect();
    // Not waited for: when the app isn't running, this starts it and returns when it quits.
    let mut child = tokio::process::Command::new("xdg-open")
        .arg(&link)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    if !windows.is_empty() {
        raise(conn, &windows, None).await?;
    }
    Ok(())
}

/// Brings a session that runs in the background forward: the terminal it is already open in, else
/// a new tab (or window) of a terminal that opens it. `id`: Codex's conversation, or Claude
/// Code's job.
pub async fn background(conn: &Connection, codex: bool, id: &str, cwd: &str) -> Result<()> {
    // It becomes an argument of a program: only what such ids are made of.
    if id.len() < 6
        || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        || id.starts_with('-')
    {
        bail!("not a session's id");
    }
    let table = procfs::ProcTable::read();
    let tool = if codex { "codex" } else { "claude" };
    if let Some(p) = table.iter().find(|s| {
        s.tty_nr != 0 && s.comm.starts_with(tool) && {
            let args = procfs::cmdline(s.pid);
            opens(&args, codex, id) && !args.iter().any(|a| a == "--")
        }
    }) {
        return agent(conn, p.pid).await;
    }
    let Some(program) = program(&table, tool) else {
        bail!("{tool} was not found");
    };
    let verb = if codex { "resume" } else { "attach" };
    let args = [program, verb.to_string(), id.to_string()];
    let dir = if std::path::Path::new(cwd).is_dir() {
        cwd.to_string()
    } else {
        crate::util::home().to_string_lossy().into_owned()
    };
    open(conn, &table, &args, &dir).await
}

/// Runs a program in a new tab (or window) of a terminal that is open here, else in a new one.
async fn open(
    conn: &Connection,
    table: &procfs::ProcTable,
    args: &[String],
    dir: &str,
) -> Result<()> {
    // A kitty that takes commands: a tab in it, the one used last if there are several.
    let mut kitties = vec![];
    for k in table.iter().filter(|s| s.comm == "kitty" && here(s.pid)) {
        if let Some(sock) = kitty::socket_for(k.pid as i64)
            && let Ok(osws) = kitty::ls(&sock).await
        {
            kitties.push((!osws.iter().any(|o| o.is_focused), k, sock));
        }
    }
    kitties.sort_by_key(|(behind, k, _)| (*behind, k.pid));
    for (_, k, sock) in kitties {
        if let Ok(w) = kitty::launch_tab(&sock, args, dir).await {
            let _ = kitty::focus_window(&sock, w).await;
            // Its window's title, once it has one.
            let caption = kitty::ls(&sock).await.ok().and_then(|o| {
                o.iter()
                    .flat_map(|o| &o.tabs)
                    .flat_map(|t| &t.windows)
                    .find(|x| x.id == w)
                    .map(|x| x.title.clone())
            });
            return raise(conn, &[k.pid], caption.as_deref()).await;
        }
    }
    for g in table
        .iter()
        .filter(|s| s.comm.starts_with("ghostty") && here(s.pid))
    {
        let mut a = vec![format!("--working-directory={dir}"), "-e".to_string()];
        a.extend(args.iter().cloned());
        if ghostty_action(
            conn,
            g.pid,
            "new-window-command",
            zbus::wire::Variant::from(a),
        )
        .await
        .is_some()
        {
            return Ok(());
        }
    }
    // No terminal is open: start one, on its own (it outlives this daemon).
    let terminals: [(&str, &[&str]); 7] = [
        ("kitty", &[]),
        ("ghostty", &["-e"]),
        ("konsole", &["-e"]),
        ("foot", &[]),
        ("alacritty", &["-e"]),
        ("wezterm", &["start", "--"]),
        ("xdg-terminal-exec", &[]),
    ];
    for (t, pre) in terminals {
        let Some(t) = on_path(t) else { continue };
        let ok = tokio::process::Command::new("systemd-run")
            .args(["--user", "--collect", "--quiet"])
            .arg(format!("--working-directory={dir}"))
            .arg("--")
            .arg(t)
            .args(pre)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
        if ok.is_ok_and(|s| s.success()) {
            return Ok(());
        }
    }
    bail!("no terminal to open it in")
}

/// Whether a program shows its windows on this desktop (another may run beside it). Its
/// environment is looked at, never kept.
fn here(pid: u32) -> bool {
    let name = |v: String| v.rsplit('/').next().unwrap_or("").to_string();
    let ours = std::env::var("WAYLAND_DISPLAY").ok().map(name);
    let its = crate::overlay::env_of(pid, "WAYLAND_DISPLAY").map(name);
    ours.is_none() || its.is_none() || ours == its
}

/// Whether a command line is one that shows this session (`claude attach <id>`, `codex resume
/// <id>`).
fn opens(args: &[String], codex: bool, id: &str) -> bool {
    let verb = if codex { "resume" } else { "attach" };
    args.iter().any(|a| a == verb) && args.iter().any(|a| a == id)
}

/// Where Claude Code or Codex is installed: PATH, the user's own programs (a service's PATH may
/// lack them), else the file a running one was started from.
fn program(table: &procfs::ProcTable, tool: &str) -> Option<String> {
    on_path(tool).or_else(|| {
        table
            .iter()
            .filter(|s| s.comm == tool)
            .find_map(|s| procfs::exe(s.pid))
    })
}

fn on_path(program: &str) -> Option<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
        .chain([
            crate::util::home().join(".local/bin"),
            "/usr/local/bin".into(),
            "/usr/bin".into(),
        ])
        .map(|d| d.join(program))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

const GHOSTTY: &str = "com.mitchellh.ghostty";

/// Ghostty's id for the surface (tab or split) `pid` runs in, from its environment: read and
/// forgotten, never stored.
fn ghostty_surface(pid: u32) -> Option<u64> {
    let v = crate::overlay::env_of(pid, "GHOSTTY_SURFACE_ID")?;
    let id = u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()?;
    (id != 0).then_some(id)
}

/// Asks the Ghostty `pid` runs in to show its surface (its "present-surface" action, the one
/// its own notifications use). Never starts Ghostty.
async fn ghostty_present(
    conn: &Connection,
    pid: u32,
    chain: &[u32],
    table: &procfs::ProcTable,
) -> Option<()> {
    let id = ghostty_surface(pid)?;
    let own = chain.iter().find(|p| {
        table
            .get(**p)
            .is_some_and(|s| s.comm.starts_with("ghostty"))
    })?;
    ghostty_action(conn, *own, "present-surface", zbus::wire::Variant::from(id)).await
}

/// One of a Ghostty process's own actions. One started by a command (or with its own class, or
/// beside another) doesn't own the well-known name: its connection is found by its pid.
async fn ghostty_action(
    conn: &Connection,
    pid: u32,
    action: &str,
    arg: zbus::wire::Variant<'_>,
) -> Option<()> {
    let platform: std::collections::HashMap<&str, zbus::wire::Variant> =
        std::collections::HashMap::new();
    let body = (action, vec![arg], platform);
    for name in connections_of(conn, pid).await {
        let done = conn
            .call_method(
                Some(name.as_str()),
                "/com/mitchellh/ghostty",
                Some("org.gtk.Actions"),
                "Activate",
                &body,
            )
            .await;
        if done.is_ok() {
            return Some(());
        }
    }
    None
}

/// The names a process has on the session bus: Ghostty's own first, then its connections.
async fn connections_of(conn: &Connection, pid: u32) -> Vec<String> {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else {
        return vec![];
    };
    let Ok(names) = dbus.list_names().await else {
        return vec![];
    };
    let mut names: Vec<String> = names
        .into_iter()
        .map(|n| n.to_string())
        .filter(|n| n.starts_with(':') || n == GHOSTTY)
        .collect();
    names.sort_by_key(|n| n.starts_with(':'));
    let mut found = vec![];
    for n in names {
        let Ok(name) = zbus::names::BusName::try_from(n.clone()) else {
            continue;
        };
        if dbus.get_connection_unix_process_id(name).await.ok() == Some(pid) {
            let known = n == GHOSTTY;
            found.push(n);
            if known {
                break;
            }
        }
    }
    found
}

/// A process and its parents, nearest first.
fn ancestors(table: &procfs::ProcTable, pid: u32) -> Vec<u32> {
    let mut out = vec![];
    let mut cur = pid;
    while cur > 1 && out.len() < 64 {
        let Some(s) = table.get(cur) else { break };
        out.push(cur);
        cur = s.ppid;
    }
    out
}

/// The chain up to its nearest terminal, when it has one that is asked for its tabs.
fn to_terminal(table: &procfs::ProcTable, mut chain: Vec<u32>) -> Vec<u32> {
    let is = |p: &u32| {
        table
            .get(*p)
            .is_some_and(|s| s.comm == "kitty" || s.comm.starts_with("ghostty"))
    };
    if let Some(i) = chain.iter().position(is) {
        chain.truncate(i + 1);
    }
    chain
}

/// Selects the tmux pane one of `chain` runs in: the pid of a client showing its session (none
/// while it is detached), and the pane's id.
async fn tmux_select(chain: &[u32]) -> Option<(Option<u32>, String)> {
    let out = tmux(&[
        "list-panes",
        "-a",
        "-F",
        "#{pane_pid}\t#{session_id}\t#{window_id}\t#{pane_id}",
    ])
    .await?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let (session, window, pane) = text.lines().find_map(|l| {
        let mut f = l.split('\t');
        let pid: u32 = f.next()?.parse().ok()?;
        chain.contains(&pid).then(|| {
            Some((
                f.next()?.to_string(),
                f.next()?.to_string(),
                f.next()?.to_string(),
            ))
        })?
    })?;
    tmux(&["select-window", "-t", &window]).await?;
    tmux(&["select-pane", "-t", &pane]).await?;
    // Attached from several terminals: the one used last.
    let out = tmux(&[
        "list-clients",
        "-F",
        "#{client_pid}\t#{session_id}\t#{client_activity}",
    ])
    .await?;
    let client = client_of(&String::from_utf8_lossy(&out.stdout), &session);
    Some((client, pane))
}

/// The pid of the client of `session` used last, from list-clients lines (pid, session, activity).
fn client_of(text: &str, session: &str) -> Option<u32> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let pid: u32 = f.next()?.parse().ok()?;
            (f.next()? == session).then_some(())?;
            let activity: u64 = f.next().and_then(|a| a.parse().ok()).unwrap_or(0);
            Some((activity, pid))
        })
        .max()
        .map(|(_, pid)| pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(pid: u32, ppid: u32, comm: &str) -> procfs::Stat {
        procfs::Stat {
            pid,
            ppid,
            comm: comm.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_tmux_client_used_last_is_raised() {
        let text = "100\t$1\t1700000000\n200\t$1\t1700000500\n300\t$2\t1800000000\n";
        assert_eq!(client_of(text, "$1"), Some(200));
        assert_eq!(client_of(text, "$2"), Some(300));
        assert_eq!(client_of(text, "$3"), None);
    }

    #[test]
    fn a_terminal_already_showing_a_background_session_is_told() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert!(opens(&v("claude attach ab12cd34"), false, "ab12cd34"));
        assert!(!opens(&v("claude attach ffffffff"), false, "ab12cd34"));
        assert!(!opens(&v("claude --resume ab12cd34"), false, "ab12cd34"));
        assert!(opens(&v("codex -m x resume 01a2-7"), true, "01a2-7"));
    }

    #[test]
    fn ancestors_run_from_the_process_up_to_init() {
        let t = procfs::ProcTable::from_procs(vec![
            stat(1, 0, "systemd"),
            stat(900, 1, "kitty"),
            stat(901, 900, "zsh"),
            stat(950, 901, "claude"),
        ]);
        assert_eq!(ancestors(&t, 950), vec![950, 901, 900]);
        assert!(ancestors(&t, 4242).is_empty());
    }

    #[test]
    fn a_terminal_started_from_another_is_the_one_brought_forward() {
        let t = procfs::ProcTable::from_procs(vec![
            stat(900, 1, "kitty"),
            stat(901, 900, "zsh"),
            stat(902, 901, "ghostty"),
            stat(903, 902, "zsh"),
            stat(950, 903, "claude"),
        ]);
        assert_eq!(to_terminal(&t, ancestors(&t, 950)), vec![950, 903, 902]);
        // Another terminal: its whole chain, its window is found by pid.
        let t = procfs::ProcTable::from_procs(vec![stat(5, 1, "foot"), stat(6, 5, "codex")]);
        assert_eq!(to_terminal(&t, ancestors(&t, 6)), vec![6, 5]);
    }
}
