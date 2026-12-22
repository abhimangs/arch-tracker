//! kitty remote control, spoken directly over its socket (never by running the kitty binary,
//! which the user's shell aliases to --single-instance).

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// A field kitty may send as null (a process it can't read, say a helper that has just started
/// or ended: `"cwd": null`) reads as empty, so one such process doesn't spoil the whole answer.
fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Deserialize, Clone)]
pub struct OsWindow {
    #[serde(default, deserialize_with = "null_default")]
    pub is_focused: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub is_active: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub tabs: Vec<Tab>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Tab {
    #[serde(default, deserialize_with = "null_default")]
    pub is_active: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub windows: Vec<KWindow>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct KWindow {
    #[serde(default, deserialize_with = "null_default")]
    pub id: u64,
    #[serde(default, deserialize_with = "null_default")]
    pub is_active: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub title: String,
    #[serde(default, deserialize_with = "null_default")]
    pub foreground_processes: Vec<Fg>,
    /// The process kitty started in it.
    #[serde(default, deserialize_with = "null_default")]
    pub pid: u32,
    // NOTE: kitty also sends "env"; it is deliberately not deserialized.
}

impl KWindow {
    /// Whether one of these processes (an agent and what it runs in) is this pane's. What runs in
    /// front can be missing from kitty's answer (a tmux client's often is): then the process it
    /// started there tells.
    pub fn holds(&self, chain: &[u32]) -> bool {
        self.foreground_processes
            .iter()
            .any(|f| chain.contains(&f.pid))
            || (self.pid != 0 && chain.contains(&self.pid))
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Fg {
    pub pid: u32,
    #[serde(default, deserialize_with = "null_default")]
    pub cmdline: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub cwd: String,
}

/// The remote-control socket of the kitty instance with this pid. Remembered: /tmp can hold
/// thousands of files, and this is asked every few seconds.
pub fn socket_for(pid: i64) -> Option<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    type Known = std::collections::HashMap<i64, (Option<PathBuf>, std::time::Instant)>;
    static KNOWN: std::sync::Mutex<Option<Known>> = std::sync::Mutex::new(None);
    const NONE_FOR: Duration = Duration::from_secs(60);
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let known = known.get_or_insert_default();
    let there = |p: &PathBuf| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_socket());
    match known.get(&pid) {
        Some((Some(p), _)) if there(p) => return Some(p.clone()),
        Some((None, at)) if at.elapsed() < NONE_FOR => return None,
        _ => {}
    }
    let found = find_socket(pid);
    // (Those of kittys long gone aren't kept.)
    known.retain(|_, (p, at)| p.as_ref().is_some_and(there) || at.elapsed() < NONE_FOR);
    // (Its window shows before it listens: "none" says nothing of a kitty just started.)
    let young = std::fs::metadata(format!("/proc/{pid}"))
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|e| e < NONE_FOR / 2));
    if found.is_some() || !young {
        known.insert(pid, (found.clone(), std::time::Instant::now()));
    }
    found
}

fn find_socket(pid: i64) -> Option<PathBuf> {
    let mut dirs = vec![PathBuf::from("/tmp")];
    if let Some(r) = std::env::var_os("XDG_RUNTIME_DIR") {
        dirs.push(PathBuf::from(r));
    }
    let suffix = format!("-{pid}");
    let mut any = vec![];
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("kitty") {
                continue;
            }
            let is_sock = e.file_type().map(|t| {
                use std::os::unix::fs::FileTypeExt;
                t.is_socket()
            });
            if !matches!(is_sock, Ok(true)) {
                continue;
            }
            if name.ends_with(&suffix) {
                return Some(e.path());
            }
            // A socket named for another pid belongs to another kitty instance.
            if !has_pid_suffix(&name) {
                any.push(e.path());
            }
        }
    }
    (any.len() == 1).then(|| any.remove(0))
}

/// Whether a socket name ends in "-<pid>", as kitty names the sockets it opens by default.
fn has_pid_suffix(name: &str) -> bool {
    let digits = name.trim_end_matches(|c: char| c.is_ascii_digit());
    digits.len() < name.len() && digits.ends_with('-')
}

/// "kitty @ ls" over the socket.
pub async fn ls(sock: &Path) -> Result<Vec<OsWindow>> {
    let data = command(sock, "ls", serde_json::json!({})).await?;
    Ok(serde_json::from_str(data.as_deref().unwrap_or("[]"))?)
}

/// The same of only the tab in front in each OS window: all that shows, at a fraction of the work
/// (an answer about dozens of tabs is long, and this is asked every few seconds).
pub async fn ls_front(sock: &Path) -> Result<Vec<OsWindow>> {
    let front = serde_json::json!({"match_tab": "state:active"});
    let osws: Vec<OsWindow> = match command(sock, "ls", front).await {
        Ok(data) => serde_json::from_str(data.as_deref().unwrap_or("[]"))?,
        // (An old kitty, say. One that doesn't answer won't the second time.)
        Err(e) if e.to_string().starts_with("kitty refused") => vec![],
        Err(e) => return Err(e),
    };
    if osws.is_empty() {
        return ls(sock).await;
    }
    Ok(osws)
}

/// "kitty @ focus-window --match id:<id>": shows that pane, its tab and its OS window.
pub async fn focus_window(sock: &Path, id: u64) -> Result<()> {
    command(
        sock,
        "focus-window",
        serde_json::json!({"match": format!("id:{id}")}),
    )
    .await
    .map(|_| ())
}

/// "kitty @ launch --type=tab": runs a program in a new tab of the window used last; the new
/// pane's id.
pub async fn launch_tab(sock: &Path, args: &[String], cwd: &str) -> Result<u64> {
    let data = command(
        sock,
        "launch",
        serde_json::json!({"args": args, "type": "tab", "cwd": cwd, "location": "default"}),
    )
    .await?;
    data.as_deref()
        .unwrap_or("")
        .trim()
        .parse()
        .context("kitty named no window")
}

/// One remote-control command; its answer's data.
async fn command(sock: &Path, cmd: &str, payload: serde_json::Value) -> Result<Option<String>> {
    let fut = async {
        let mut s = UnixStream::connect(sock).await?;
        let cmd = serde_json::json!({"cmd": cmd, "version": [0, 26, 0], "no_response": false, "payload": payload});
        s.write_all(format!("\x1bP@kitty-cmd{cmd}\x1b\\").as_bytes())
            .await?;
        let mut buf = Vec::with_capacity(16 * 1024);
        let mut chunk = [0u8; 8192];
        loop {
            let n = s.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.ends_with(b"\x1b\\") {
                break;
            }
            if buf.len() > 8 * 1024 * 1024 {
                bail!("kitty response too large");
            }
        }
        anyhow::Ok(buf)
    };
    let buf = tokio::time::timeout(Duration::from_millis(800), fut)
        .await
        .context("kitty did not answer")??;
    let text = String::from_utf8_lossy(&buf);
    let body = text
        .trim_start_matches("\x1bP@kitty-cmd")
        .trim_end_matches("\x1b\\");
    #[derive(Deserialize)]
    struct Resp {
        ok: bool,
        #[serde(default)]
        data: Option<String>,
        #[serde(default)]
        error: Option<String>,
    }
    let r: Resp = serde_json::from_str(body).context("parsing kitty response")?;
    if !r.ok {
        bail!("kitty refused: {}", r.error.unwrap_or_default());
    }
    Ok(r.data)
}

/// The kitty window (pane) a KWin window shows: the focused OS window if focused, otherwise the
/// OS window whose active pane title matches the KWin caption.
pub fn pick(osws: &[OsWindow], focused: bool, caption: &str) -> Option<KWindow> {
    let active_pane = |o: &OsWindow| -> Option<KWindow> {
        let tab = o.tabs.iter().find(|t| t.is_active).or(o.tabs.first())?;
        tab.windows
            .iter()
            .find(|w| w.is_active)
            .or(tab.windows.first())
            .cloned()
    };
    if osws.len() == 1 {
        return active_pane(&osws[0]);
    }
    if focused && let Some(o) = osws.iter().find(|o| o.is_focused) {
        return active_pane(o);
    }
    osws.iter()
        .filter_map(active_pane)
        .find(|w| w.title == caption)
        .or_else(|| osws.iter().find(|o| o.is_active).and_then(active_pane))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_names_with_a_pid_are_not_borrowed() {
        assert!(has_pid_suffix("kitty.sock-1234"));
        assert!(!has_pid_suffix("kitty.sock"));
        assert!(!has_pid_suffix("kitty-main"));
        assert!(!has_pid_suffix("kitty-"));
    }

    #[test]
    fn a_process_kitty_cant_read_does_not_spoil_the_answer() {
        // Codex starts helpers mid-turn; kitty lists one it can't read with a null cwd.
        let json = r#"[{"is_focused":true,"tabs":[{"is_active":true,"windows":[{"id":13,
            "title":"demo","foreground_processes":[
              {"pid":10,"cmdline":["codex"],"cwd":"/p/demo"},
              {"pid":11,"cmdline":[],"cwd":null},
              {"pid":12,"cmdline":null,"cwd":null}]}]}]}]"#;
        let w: Vec<OsWindow> = serde_json::from_str(json).unwrap();
        let fg = &w[0].tabs[0].windows[0].foreground_processes;
        assert_eq!(fg.len(), 3);
        assert_eq!(fg[0].cwd, "/p/demo");
        assert_eq!(fg[1].cwd, "");
        assert!(fg[2].cmdline.is_empty());
    }

    #[test]
    fn a_pane_whose_front_process_is_missing_is_known_by_its_own() {
        let json = r#"[{"tabs":[{"windows":[
            {"id":1,"pid":20,"foreground_processes":[{"pid":21,"cmdline":["codex"],"cwd":"/"}]},
            {"id":2,"pid":30,"foreground_processes":[]},
            {"id":3,"foreground_processes":[]}]}]}]"#;
        let w: Vec<OsWindow> = serde_json::from_str(json).unwrap();
        let w = &w[0].tabs[0].windows;
        assert!(w[0].holds(&[21, 5]) && w[0].holds(&[99, 20, 5]));
        assert!(w[1].holds(&[30, 5]) && !w[1].holds(&[21, 20, 5]));
        assert!(!w[2].holds(&[0, 5]));
    }
}
