//! Brings an AI agent's terminal forward (a click on its notice or on the Claude overlay): the
//! tmux pane it runs in, the kitty tab and pane or the Ghostty tab, and the desktop window that
//! shows them (through KWin, Hyprland, Sway, niri or the GNOME extension).

use crate::sources::terminal::{kitty, procfs, tmux};
use anyhow::{Result, bail};
use zbus::Connection;

/// How many tmux inside one another are looked through.
const TMUX_DEEP: usize = 4;

/// The session opened last, and when. One at a time: a double click must not open two terminals
/// (nothing says yet that the first is on its way).
static LAST: tokio::sync::Mutex<Option<(String, std::time::Instant)>> =
    tokio::sync::Mutex::const_new(None);
const AGAIN: std::time::Duration = std::time::Duration::from_millis(1500);

fn just_opened(last: &Option<(String, std::time::Instant)>, what: &str) -> bool {
    last.as_ref()
        .is_some_and(|(w, at)| w == what && at.elapsed() < AGAIN)
}

/// Brings the terminal an agent runs in forward.
pub async fn agent(conn: &Connection, pid: u32) -> Result<()> {
    let mut last = LAST.lock().await;
    let what = pid.to_string();
    if just_opened(&last, &what) {
        return Ok(());
    }
    let done = agent_now(conn, pid).await;
    if done.is_ok() {
        *last = Some((what, std::time::Instant::now()));
    }
    done
}

async fn agent_now(conn: &Connection, pid: u32) -> Result<()> {
    // (Every process is read only where tmux is between: its clients are elsewhere.)
    let mut table = procfs::ProcTable::line_of(pid);
    if table.iter().any(|s| s.comm.starts_with("tmux: server")) {
        table = procfs::ProcTable::read();
    }
    // One terminal started from another (or from a tmux pane): the session is in the nearest.
    let mut chain = to_terminal(&table, ancestors(&table, pid));
    if chain.is_empty() {
        bail!("process {pid} has ended");
    }
    // In tmux: show its pane, then go on from the terminal attached to that session (or from the
    // pane of another tmux it is attached in).
    for _ in 0..TMUX_DEEP {
        // (Its server: a client is only what a terminal shows.)
        let is = |p: &u32| (table.get(*p)).is_some_and(|s| s.comm.starts_with("tmux: server"));
        if !chain.iter().any(is) {
            break;
        }
        // (The server it runs in may not be the usual one: tmux -L or -S.)
        let sock = chain.iter().find_map(|p| {
            crate::overlay::env_of(*p, "TMUX")
                .and_then(|v| v.split(',').next().map(str::to_string))
                .filter(|s| s.starts_with('/'))
        });
        let Some((client, pane)) = tmux_select(&table, sock.as_deref(), &chain).await else {
            break;
        };
        let Some(client) = client else {
            // Detached: no terminal here shows it. One that attaches to this very pane.
            let Some(tmux) = on_path("tmux") else {
                bail!("tmux was not found");
            };
            let mut args = vec![tmux];
            args.extend(sock.into_iter().flat_map(|s| ["-S".to_string(), s]));
            args.extend(["attach-session".into(), "-t".into(), pane]);
            return open(conn, &table, &args, &crate::util::home().to_string_lossy()).await;
        };
        chain = to_terminal(&table, ancestors(&table, client));
    }
    let (mut pane, mut behind) = (None, false);
    for p in &chain {
        if table.get(*p).is_none_or(|s| s.comm != "kitty") {
            continue;
        }
        // Its panes are told where it listens; else a socket named as usual.
        let named = (chain.iter().filter(|q| *q != p))
            .find_map(|q| crate::overlay::env_of(*q, "KITTY_LISTEN_ON"))
            .and_then(|v| v.strip_prefix("unix:").map(std::path::PathBuf::from))
            .filter(|s| s.is_absolute() && s.exists());
        if let Some(sock) = named.or_else(|| kitty::socket_for(*p as i64))
            && let Ok(osws) = kitty::ls(&sock).await
            && let Some((front, w)) = osws.iter().find_map(|o| {
                let mut panes = o.tabs.iter().flat_map(|t| &t.windows);
                panes.find(|w| w.holds(&chain)).map(|w| (o.is_focused, w))
            })
        {
            // Its window already is in front: the tab and pane are all there is to do (looking for
            // the window could only find another).
            if front && kitty::focus_window(&sock, w.id).await.is_ok() {
                return Ok(());
            }
            behind = !front;
            pane = Some((sock, w.id, w.title.clone()));
        }
        break;
    }
    // An older wish for attention (a bell) of another of its windows would pass for this one's.
    let wm = crate::sources::wm::detect();
    if let crate::sources::wm::Wm::Kwin = wm {
        crate::sources::kwin::calm(conn, &chain).await;
    }
    let before = crate::sources::wm::windows(&wm).await;
    let mut caption = None;
    // The tab and pane; the window is raised below even if kitty refuses.
    if let Some((sock, id, title)) = pane
        && kitty::focus_window(&sock, id).await.is_ok()
    {
        caption = Some(title);
    }
    // Ghostty: its own action switches to the exact tab (and split).
    let mut asked = !before.is_empty();
    if caption.is_none() {
        for p in &chain {
            if ghostty_present(conn, *p, &chain, &table).await.is_some() {
                asked = true;
                break;
            }
        }
    }
    if asked {
        // What its window says of the switch takes a moment.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    }
    raise(conn, &chain, caption.as_deref(), &before, behind).await
}

/// Raises the window of one of these processes, the one with this title if it has several.
/// (`before`: the windows as they were before its terminal was asked to switch tabs; `behind`: its
/// terminal said that it isn't the window in front.)
async fn raise(
    conn: &Connection,
    chain: &[u32],
    caption: Option<&str>,
    before: &[crate::sources::wm::Win],
    behind: bool,
) -> Result<()> {
    use crate::sources::wm::Wm;
    match crate::sources::wm::detect() {
        Wm::Kwin => crate::sources::kwin::activate(conn, chain, caption, behind).await,
        Wm::Hyprland(dir) => crate::sources::hyprland::focus(&dir, chain, caption, before).await,
        Wm::Sway(sock) => crate::sources::sway::focus(&sock, chain, caption, before).await,
        Wm::Niri(sock) => crate::sources::niri::focus(&sock, chain, caption, before).await,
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
        raise(conn, &windows, None, &[], false).await?;
    }
    Ok(())
}

/// Brings a session that runs in the background forward: the terminal it is already open in, else
/// a new tab (or window) of a terminal that opens it. `id`: Codex's conversation, or Claude
/// Code's job.
/// `view`: the agents view that was seen to open it.
pub async fn background(
    conn: &Connection,
    codex: bool,
    id: &str,
    cwd: &str,
    view: Option<u32>,
) -> Result<()> {
    let mut last = LAST.lock().await;
    if just_opened(&last, id) {
        return Ok(());
    }
    let done = background_now(conn, codex, id, cwd, view).await;
    if done.is_ok() {
        *last = Some((id.to_string(), std::time::Instant::now()));
    }
    done
}

async fn background_now(
    conn: &Connection,
    codex: bool,
    id: &str,
    cwd: &str,
    view: Option<u32>,
) -> Result<()> {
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
        s.tty_nr != 0
            && s.comm.starts_with(tool)
            && {
                let args = procfs::cmdline(s.pid);
                opens(&args, codex, id) && !args.iter().any(|a| a == "--")
            }
            && !remote(&table, s.pid)
    }) {
        return agent_now(conn, p.pid).await;
    }
    // Opened inside Claude Code's agents view.
    if !codex
        && let Some(name) = crate::overlay::watched_name(id)
        && let Some(p) = view_of(&table, &name, view).await
    {
        return agent_now(conn, p).await;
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

/// The agents view of Claude Code that shows the session of this name: by its tab's or pane's
/// title, which is that name; else the only one whose title nobody tells (Ghostty).
async fn view_of(table: &procfs::ProcTable, name: &str, seen: Option<u32>) -> Option<u32> {
    let views: Vec<(u32, Vec<u32>)> = table
        .iter()
        .filter(|s| s.tty_nr != 0 && s.comm.starts_with("claude"))
        .filter(|s| !crate::overlay::has_record(s.pid) && crate::overlay::view_shows_one(s.pid))
        .filter(|s| crate::overlay::attached_job(s.pid).is_none() && !remote(table, s.pid))
        .map(|s| (s.pid, to_terminal(table, ancestors(table, s.pid))))
        .collect();
    if views.is_empty() {
        return None;
    }
    let mut titles: Vec<(u32, String)> = vec![];
    for k in table.iter().filter(|s| s.comm == "kitty" && here(s.pid)) {
        let Some(sock) = kitty::socket_for(k.pid as i64) else {
            continue;
        };
        for o in kitty::ls(&sock).await.unwrap_or_default() {
            for w in o.tabs.iter().flat_map(|t| &t.windows) {
                let shown = views.iter().filter(|(_, chain)| w.holds(chain));
                titles.extend(shown.map(|(p, _)| (*p, w.title.clone())));
            }
        }
    }
    let mut servers: Vec<Option<String>> = views
        .iter()
        .filter_map(|(p, _)| crate::overlay::env_of(*p, "TMUX"))
        .map(|v| v.split(',').next().map(str::to_string))
        .filter(|s| s.as_ref().is_some_and(|s| s.starts_with('/')))
        .collect();
    servers.sort();
    servers.dedup();
    for sock in servers.iter().flatten() {
        let ask = [
            "-S",
            sock,
            "list-panes",
            "-a",
            "-F",
            "#{pane_pid}\t#{pane_id}",
        ];
        let Some(out) = tmux(&ask).await else {
            continue;
        };
        for l in String::from_utf8_lossy(&out.stdout).lines() {
            let Some((pid, pane)) = l.split_once('\t') else {
                continue;
            };
            let Some((view, _)) =
                (views.iter()).find(|(_, chain)| pid.parse().is_ok_and(|p| chain.contains(&p)))
            else {
                continue;
            };
            // Claude Code names no tab in tmux, but its prompt's frame says the session's name.
            let screen = tmux(&["-S", sock, "capture-pane", "-p", "-t", pane]).await;
            let shows = screen.is_some_and(|s| framed(&String::from_utf8_lossy(&s.stdout), name));
            titles.push((*view, if shows { name } else { "" }.to_string()));
        }
    }
    let pids: Vec<u32> = views.iter().map(|(p, _)| *p).collect();
    titled(&pids, &titles, name, seen)
}

/// Whether Claude Code's prompt on this screen has the name in its frame ("───── name ─").
fn framed(screen: &str, name: &str) -> bool {
    screen.lines().any(|l| {
        l.starts_with('─') && l.trim_matches(|c: char| c == '─' || c.is_whitespace()) == name
    })
}

/// The view with this title (a mark may come before the name), else the only one without any.
fn titled(views: &[u32], titles: &[(u32, String)], name: &str, seen: Option<u32>) -> Option<u32> {
    let is = |t: &str| {
        t.strip_suffix(name)
            .is_some_and(|mark| !mark.contains(char::is_alphanumeric))
    };
    if let Some((p, _)) = titles.iter().find(|(_, t)| is(t)) {
        return Some(*p);
    }
    let mut untold = (views.iter()).filter(|v| !titles.iter().any(|(p, _)| p == *v));
    if let Some(p) = seen.filter(|p| untold.clone().any(|v| v == p)) {
        return Some(p);
    }
    match (untold.next(), untold.next()) {
        (Some(p), None) => Some(*p),
        _ => None,
    }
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
        // (An older wish for attention of another of its windows would pass for this one's.)
        if let crate::sources::wm::Wm::Kwin = crate::sources::wm::detect() {
            crate::sources::kwin::calm(conn, &[k.pid]).await;
        }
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
            return raise(conn, &[k.pid], caption.as_deref(), &[], false).await;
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
        if !std::path::Path::new("/run/systemd/system").exists() {
            let started = tokio::process::Command::new(t)
                .args(pre)
                .args(args)
                .current_dir(dir)
                .process_group(0)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            if let Ok(mut child) = started {
                tokio::spawn(async move {
                    let _ = child.wait().await;
                });
                return Ok(());
            }
            continue;
        }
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

/// Whether a process was started from another computer (its terminal is there).
fn remote(table: &procfs::ProcTable, pid: u32) -> bool {
    let far = |s: &procfs::Stat| s.comm.starts_with("sshd") || s.comm.starts_with("mosh-server");
    (ancestors(table, pid).iter()).any(|p| table.get(*p).is_some_and(far))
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

/// Terminal programs, by the start of their name.
const TERMINALS: [&str; 26] = [
    "kitty",
    "ghostty",
    "foot",
    "konsole",
    "yakuake",
    "alacritty",
    "wezterm-gui",
    "xterm",
    "urxvt",
    "rio",
    "tilix",
    "gnome-terminal-",
    "ptyxis",
    "kgx",
    "terminator",
    "xfce4-terminal",
    "cosmic-term",
    "qterminal",
    "lxterminal",
    "mate-terminal",
    "guake",
    "tilda",
    "terminology",
    "contour",
    "blackbox",
    "warp-terminal",
];

/// The chain up to its nearest terminal, when it has one.
fn to_terminal(table: &procfs::ProcTable, mut chain: Vec<u32>) -> Vec<u32> {
    let is = |p: &u32| {
        table
            .get(*p)
            // (Ptyxis runs its shells under a helper, which has no window.)
            .is_some_and(|s| {
                let known = TERMINALS.iter().any(|t| s.comm.starts_with(t)) || s.comm == "st";
                known && s.comm != "ptyxis-agent"
            })
    };
    if let Some(i) = chain.iter().position(is) {
        chain.truncate(i + 1);
    }
    chain
}

/// Selects the tmux pane one of `chain` runs in: the pid of a client showing its session (none
/// while it is detached), and the pane's id.
async fn tmux_select(
    table: &procfs::ProcTable,
    sock: Option<&str>,
    chain: &[u32],
) -> Option<(Option<u32>, String)> {
    let server: Vec<&str> = sock.into_iter().flat_map(|s| ["-S", s]).collect();
    let tmux = async |args: &[&str]| tmux(&[&server, args].concat()).await;
    let out = tmux(&[
        "list-panes",
        "-a",
        "-F",
        "#{pane_pid}\t#{session_id}\t#{window_id}\t#{pane_id}",
    ])
    .await?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    // A window can be in several sessions (tmux new -t): one line each.
    let mut found = text.lines().filter_map(|l| {
        let mut f = l.split('\t');
        let pid: u32 = f.next()?.parse().ok()?;
        chain.contains(&pid).then_some(())?;
        Some((f.next()?, f.next()?, f.next()?))
    });
    let first = found.next();
    // Attached from several terminals: the one that shows it, else the one used last.
    let out = tmux(&[
        "list-clients",
        "-F",
        "#{client_pid}\t#{session_id}\t#{client_activity}\t#{window_id}",
    ])
    .await?;
    // (Not one attached from afar: its terminal is on another computer.)
    let text = String::from_utf8_lossy(&out.stdout);
    let pid_of = |l: &str| l.split('\t').next().and_then(|p| p.parse::<u32>().ok());
    let here: Vec<&str> = (text.lines())
        .filter(|l| pid_of(l).is_some_and(|p| !remote(table, p) && !chain.contains(&p)))
        .collect();
    let here = here.join("\n");
    let Some(first) = first else {
        // In a popup: no pane, but on the terminal used last.
        let all: Vec<&str> = here.lines().filter_map(|l| l.split('\t').nth(1)).collect();
        let (pid, _) = client_of(&here, &all, "")?;
        return Some((Some(pid), String::new()));
    };
    let (window, pane) = (first.1, first.2);
    let sessions: Vec<&str> = std::iter::once(first.0)
        .chain(found.filter(|f| f.2 == pane).map(|f| f.0))
        .collect();
    let client = client_of(&here, &sessions, window);
    let session = client.as_ref().map_or(first.0, |(_, s)| s.as_str());
    tmux(&["select-window", "-t", &format!("{session}:{window}")]).await?;
    tmux(&["select-pane", "-t", pane]).await?;
    Some((client.map(|(pid, _)| pid), pane.to_string()))
}

/// The client of one of these sessions, and its session, from list-clients lines (pid, session,
/// activity, window): one that shows this window already (another may be typed in), else the one
/// used last.
fn client_of(text: &str, sessions: &[&str], window: &str) -> Option<(u32, String)> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let pid: u32 = f.next()?.parse().ok()?;
            let session = f.next().filter(|s| sessions.contains(s))?;
            let activity: u64 = f.next().and_then(|a| a.parse().ok()).unwrap_or(0);
            let shows = f.next() == Some(window);
            Some((shows, activity, pid, session.to_string()))
        })
        .max()
        .map(|(_, _, pid, session)| (pid, session))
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
    fn a_session_in_the_agents_view_is_found_by_the_title() {
        let t = |p, s: &str| (p, s.to_string());
        let titles = [t(1, "1 awaiting input · claude agents"), t(2, "✳ fix-it")];
        assert_eq!(titled(&[1, 2, 3], &titles, "fix-it", None), Some(2));
        assert_eq!(
            titled(&[1, 2, 3], &titles, "it", None),
            Some(3),
            "Ghostty's"
        );
        assert_eq!(titled(&[1, 2], &titles, "other", None), None);
        assert_eq!(
            titled(&[1, 2, 3, 4], &titles, "other", None),
            None,
            "either"
        );
        let four = titled(&[1, 2, 3, 4], &titles, "other", Some(4));
        assert_eq!(four, Some(4), "seen to open it");
        let screen = "● fix-it\n──────── fix-it ─\n❯ \n─────────";
        assert!(framed(screen, "fix-it"));
        assert!(!framed(screen, "it") && !framed("fix-it\n─────", "fix-it"));
    }

    #[test]
    fn the_tmux_client_used_last_is_raised() {
        let text = "100\t$1\t1700000000\n200\t$1\t1700000500\n300\t$2\t1800000000\n";
        assert_eq!(client_of(text, &["$1"], "@1"), Some((200, "$1".into())));
        assert_eq!(client_of(text, &["$2"], "@1"), Some((300, "$2".into())));
        assert_eq!(client_of(text, &["$3"], "@1"), None);
        // One that already shows it: not the one you type in.
        let text = "12\t$1\t100\t@1\n13\t$2\t200\t@2\n";
        assert_eq!(
            client_of(text, &["$1", "$2"], "@1"),
            Some((12, "$1".into()))
        );
        let text = "100\t$1\t1700000000\n200\t$1\t1700000500\n300\t$2\t1800000000\n";
        // The same window in two sessions, one of them shown nowhere.
        assert_eq!(
            client_of(text, &["$3", "$1"], "@1"),
            Some((200, "$1".into()))
        );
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
        // Another terminal started from a kitty tab: not that tab.
        let t = procfs::ProcTable::from_procs(vec![
            stat(3, 1, "kitty"),
            stat(4, 3, "zsh"),
            stat(5, 4, "foot"),
            stat(6, 5, "codex"),
        ]);
        assert_eq!(to_terminal(&t, ancestors(&t, 6)), vec![6, 5]);
        // One not known: its whole chain, its window is found by pid.
        let t = procfs::ProcTable::from_procs(vec![stat(5, 1, "newterm"), stat(6, 5, "codex")]);
        assert_eq!(to_terminal(&t, ancestors(&t, 6)), vec![6, 5]);
    }
}
