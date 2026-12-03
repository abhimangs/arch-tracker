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
    if in_tmux && let Some(client) = tmux_select(&chain).await {
        chain = ancestors(&table, client);
    }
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
                .find(|w| {
                    w.foreground_processes
                        .iter()
                        .any(|f| chain.contains(&f.pid))
                })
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
            if ghostty_present(conn, *p).await.is_some() {
                break;
            }
        }
    }
    use crate::sources::wm::Wm;
    match crate::sources::wm::detect() {
        Wm::Kwin => crate::sources::kwin::activate(conn, &chain, caption.as_deref()).await,
        Wm::Hyprland(dir) => {
            crate::sources::hyprland::focus(&dir, &chain, caption.as_deref()).await
        }
        Wm::Sway(sock) => crate::sources::sway::focus(&sock, &chain, caption.as_deref()).await,
        Wm::Niri(sock) => crate::sources::niri::focus(&sock, &chain, caption.as_deref()).await,
        Wm::Gnome => crate::sources::gnome::activate(conn, &chain, caption.as_deref()).await,
        Wm::Unsupported(name) => anyhow::bail!("windows can't be brought forward on {name}"),
    }
}

const GHOSTTY: &str = "com.mitchellh.ghostty";

/// Ghostty's id for the surface (tab or split) `pid` runs in, from its environment: read and
/// forgotten, never stored.
fn ghostty_surface(pid: u32) -> Option<u64> {
    let v = crate::overlay::env_of(pid, "GHOSTTY_SURFACE_ID")?;
    let id = u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()?;
    (id != 0).then_some(id)
}

/// Asks a running Ghostty to show the surface `pid` runs in (its "present-surface" action,
/// the one its own notifications use). Never starts Ghostty.
async fn ghostty_present(conn: &Connection, pid: u32) -> Option<()> {
    let id = ghostty_surface(pid)?;
    let dbus = zbus::fdo::DBusProxy::new(conn).await.ok()?;
    let name = zbus::names::BusName::try_from(GHOSTTY).ok()?;
    if !dbus.name_has_owner(name).await.ok()? {
        return None;
    }
    let platform: std::collections::HashMap<&str, zbus::wire::Variant> =
        std::collections::HashMap::new();
    conn.call_method(
        Some(GHOSTTY),
        "/com/mitchellh/ghostty",
        Some("org.gtk.Actions"),
        "Activate",
        &(
            "present-surface",
            vec![zbus::wire::Variant::from(id)],
            platform,
        ),
    )
    .await
    .ok()?;
    Some(())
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

/// Selects the tmux pane one of `chain` runs in; the pid of a client showing its session.
async fn tmux_select(chain: &[u32]) -> Option<u32> {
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
    client_of(&String::from_utf8_lossy(&out.stdout), &session)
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
}
