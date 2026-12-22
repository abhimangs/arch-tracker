//! Hyprland window source: its request socket lists the windows and monitors, and its event socket
//! says when something changed. Each change (debounced) becomes the same snapshot the KWin script
//! sends, with the windows on the monitors' current workspaces as the ones you can see.

use super::kwin::{Screen, Snapshot, Win};
use crate::daemon::Event;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc::UnboundedSender;

/// Changes closer together than this make one snapshot.
const SETTLE: Duration = Duration::from_millis(150);
/// A snapshot at least this often, so the tracker never thinks the source is gone.
const KEEPALIVE: Duration = Duration::from_secs(60);

#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default)]
pub struct WsRef {
    pub id: i64,
    pub name: String,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default)]
pub struct Client {
    pub address: String,
    #[serde(default = "yes")]
    pub mapped: bool,
    pub hidden: bool,
    pub at: [i64; 2],
    pub size: [i64; 2],
    pub workspace: WsRef,
    pub floating: bool,
    pub pinned: bool,
    pub monitor: i64,
    pub class: String,
    pub title: String,
    pub pid: i64,
    /// Mode bits (1 maximized, 2 fullscreen) in newer versions, a bool in older ones.
    pub fullscreen: serde_json::Value,
    /// Older versions only, beside the bool: 0 fullscreen, 1 maximized.
    #[serde(rename = "fullscreenMode")]
    pub fullscreen_mode: Option<i64>,
    #[serde(rename = "focusHistoryID")]
    pub focus_history_id: i64,
}

#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default)]
pub struct Monitor {
    pub id: i64,
    pub name: String,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub scale: f64,
    pub transform: i64,
    #[serde(rename = "activeWorkspace")]
    pub active_workspace: WsRef,
    #[serde(rename = "specialWorkspace")]
    pub special_workspace: WsRef,
    pub disabled: bool,
}

/// Watches Hyprland for as long as the daemon runs, reconnecting when it restarts.
pub fn spawn(dir: PathBuf, tx: UnboundedSender<Event>) {
    tokio::spawn(async move {
        let mut wait = Duration::from_secs(1);
        loop {
            let started = tokio::time::Instant::now();
            let now = super::wm::hyprland_now(&dir, &super::wm::runtime_dir());
            match run(&now, &tx).await {
                Ok(()) => return,
                Err(e) => tracing::warn!("Hyprland window tracking: {e:#}"),
            }
            wait = super::wm::retry_wait(wait, started.elapsed());
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(30));
        }
    });
}

async fn run(dir: &Path, tx: &UnboundedSender<Event>) -> Result<()> {
    let events = UnixStream::connect(dir.join(".socket2.sock"))
        .await
        .context("connecting to Hyprland's event socket")?;
    let mut lines = BufReader::new(events).lines();
    send(dir, tx).await?;
    tracing::info!("Hyprland window tracking started");
    let mut due: Option<tokio::time::Instant> = None;
    let mut keepalive = tokio::time::interval(KEEPALIVE);
    keepalive.tick().await;
    loop {
        let settle = async {
            match due {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { bail!("Hyprland closed its event socket") };
                if relevant(&line) && due.is_none() {
                    due = Some(tokio::time::Instant::now() + SETTLE);
                }
            }
            _ = settle => {
                due = None;
                send(dir, tx).await?;
            }
            _ = keepalive.tick() => send(dir, tx).await?,
        }
        if tx.is_closed() {
            return Ok(());
        }
    }
}

/// Events that change which windows there are, where, or which one has focus.
fn relevant(line: &str) -> bool {
    let event = line.split(">>").next().unwrap_or("");
    matches!(
        event,
        "activewindowv2"
            | "openwindow"
            | "closewindow"
            | "movewindowv2"
            | "windowtitlev2"
            | "workspacev2"
            | "focusedmonv2"
            | "activespecialv2"
            | "fullscreen"
            | "changefloatingmode"
            | "moveworkspacev2"
            | "monitoraddedv2"
            | "monitorremovedv2"
            | "minimized"
            | "pin"
    ) || event == "activewindow"
        || event == "workspace"
}

async fn send(dir: &Path, tx: &UnboundedSender<Event>) -> Result<()> {
    let snap = snapshot(dir).await?;
    let _ = tx.send(Event::Kwin(Box::new(snap)));
    Ok(())
}

/// One request on Hyprland's request socket ("j/clients"); its whole answer.
pub async fn request(dir: &Path, what: &str) -> Result<Vec<u8>> {
    let fut = async {
        let mut s = UnixStream::connect(dir.join(".socket.sock")).await?;
        s.write_all(what.as_bytes()).await?;
        let mut buf = vec![];
        s.read_to_end(&mut buf).await?;
        anyhow::Ok(buf)
    };
    tokio::time::timeout(Duration::from_secs(2), fut)
        .await
        .with_context(|| format!("Hyprland did not answer {what}"))?
}

pub async fn snapshot(dir: &Path) -> Result<Snapshot> {
    let clients: Vec<Client> = serde_json::from_slice(&request(dir, "j/clients").await?)
        .context("reading Hyprland's window list")?;
    let monitors: Vec<Monitor> = serde_json::from_slice(&request(dir, "j/monitors").await?)
        .context("reading Hyprland's monitors")?;
    let active: Client =
        serde_json::from_slice(&request(dir, "j/activewindow").await?).unwrap_or_default();
    Ok(build(&clients, &monitors, &active.address))
}

/// Fullscreen or maximized: either way it covers its workspace (where it stacks).
fn fullscreen(v: &serde_json::Value) -> bool {
    v.as_bool().unwrap_or(false) || v.as_i64().is_some_and(|n| n > 0)
}

/// Really fullscreen (a film, a game), not just maximized: what hides the overlay.
fn really_fullscreen(c: &Client) -> bool {
    match &c.fullscreen {
        serde_json::Value::Bool(b) => *b && c.fullscreen_mode != Some(1),
        v => v.as_i64().is_some_and(|n| n & 2 != 0),
    }
}

/// The snapshot for Hyprland's windows and monitors: stacked tiled, then floating, then
/// fullscreen, then the special workspace's, each least recently focused first.
pub fn build(clients: &[Client], monitors: &[Monitor], active: &str) -> Snapshot {
    let monitors: Vec<&Monitor> = monitors.iter().filter(|m| !m.disabled).collect();
    let shown: Vec<i64> = monitors
        .iter()
        .flat_map(|m| [m.active_workspace.id, m.special_workspace.id])
        .filter(|id| *id != 0)
        .collect();
    let special = |c: &Client| c.workspace.id < 0;
    let mut order: Vec<&Client> = clients.iter().filter(|c| c.mapped).collect();
    order.sort_by_key(|c| {
        (
            special(c),
            fullscreen(&c.fullscreen),
            c.floating || c.pinned,
            std::cmp::Reverse(c.focus_history_id),
        )
    });
    let windows = order
        .into_iter()
        .map(|c| {
            let on = shown.contains(&c.workspace.id) || c.pinned;
            Win {
                id: c.address.clone(),
                pid: c.pid,
                cls: c.class.clone(),
                df: c.class.clone(),
                cap: c.title.clone(),
                hidden: c.hidden,
                x: c.at[0],
                y: c.at[1],
                w: c.size[0],
                h: c.size[1],
                desks: vec![format!("ws:{}", c.workspace.id)],
                all_desks: on,
                out: monitors
                    .iter()
                    .find(|m| m.id == c.monitor)
                    .map(|m| m.name.clone())
                    .unwrap_or_default(),
                fs: really_fullscreen(c),
                normal: true,
                ..Default::default()
            }
        })
        .collect::<Vec<_>>();
    let screens = monitors
        .iter()
        .map(|m| {
            let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
            let (w, h) = (
                (m.width as f64 / scale).round() as i64,
                (m.height as f64 / scale).round() as i64,
            );
            let (w, h) = if m.transform % 2 == 1 { (h, w) } else { (w, h) };
            Screen {
                x: m.x,
                y: m.y,
                w,
                h,
            }
        })
        .collect();
    Snapshot {
        active: windows
            .iter()
            .any(|w| w.id == active && !active.is_empty())
            .then(|| active.to_string()),
        desktop: "current".into(),
        activity: String::new(),
        screens,
        windows,
    }
}

/// The windows, for wm::pick.
pub async fn windows(dir: &Path) -> Result<Vec<super::wm::Win>> {
    let clients: Vec<Client> = serde_json::from_slice(&request(dir, "j/clients").await?)?;
    let win = |c: Client| super::wm::Win {
        id: c.address,
        pid: c.pid,
        title: c.title,
        // (It says so only as it happens.)
        urgent: false,
        focused: c.focus_history_id == 0,
    };
    Ok(clients.into_iter().map(win).collect())
}

/// Brings forward the window of the nearest of `pids` (see wm::pick).
pub async fn focus(
    dir: &Path,
    pids: &[u32],
    caption: Option<&str>,
    before: &[super::wm::Win],
) -> Result<()> {
    let Some(address) = super::wm::pick(&windows(dir).await?, before, pids, caption) else {
        bail!("no Hyprland window for the agent");
    };
    if !is_address(&address) {
        bail!("Hyprland gave a window address that is not hex");
    }
    let mut first = None;
    for what in focus_requests(&address) {
        let r = request(dir, &what).await?;
        if dispatch_ok(&r) {
            return Ok(());
        }
        first.get_or_insert_with(|| String::from_utf8_lossy(&r).trim().to_string());
    }
    bail!("Hyprland said: {}", first.unwrap_or_default());
}

/// The dispatch requests that focus a window: Hyprland 0.57 and later read a Lua config, where
/// this is the one that works; the versions before it only know the hyprlang one after it.
fn focus_requests(address: &str) -> [String; 2] {
    [
        format!("dispatch hl.dsp.focus({{ window = \"address:{address}\" }})"),
        format!("dispatch focuswindow address:{address}"),
    ]
}

/// Whether a dispatch reply means it worked: "ok", or nothing at all (the Lua form may answer
/// with an empty reply on success). Anything else is an error text.
fn dispatch_ok(reply: &[u8]) -> bool {
    let r = reply.trim_ascii();
    r.is_empty() || r == b"ok"
}

/// A window address as Hyprland prints it ("0x" and hex digits). It goes into a Lua string, so
/// anything else is refused.
fn is_address(s: &str) -> bool {
    s.strip_prefix("0x")
        .is_some_and(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const CLIENTS: &str = r#"[
      {"address":"0xa1","mapped":true,"hidden":false,"at":[0,0],"size":[1280,1440],
       "workspace":{"id":1,"name":"1"},"floating":false,"pseudo":false,"monitor":0,
       "class":"kitty","title":"claude","initialClass":"kitty","initialTitle":"kitty","pid":900,
       "xwayland":false,"pinned":false,"fullscreen":0,"fullscreenClient":0,"grouped":[],
       "tags":[],"swallowing":"0x0","focusHistoryID":0,"inhibitingIdle":false},
      {"address":"0xa2","mapped":true,"hidden":false,"at":[1280,0],"size":[1280,1440],
       "workspace":{"id":1,"name":"1"},"floating":false,"monitor":0,"class":"brave-browser",
       "title":"Docs","pid":910,"pinned":false,"fullscreen":0,"focusHistoryID":1},
      {"address":"0xa3","mapped":true,"hidden":false,"at":[200,200],"size":[600,400],
       "workspace":{"id":1,"name":"1"},"floating":true,"monitor":0,"class":"qalculate",
       "title":"Calc","pid":920,"pinned":false,"fullscreen":false,"focusHistoryID":2},
      {"address":"0xa4","mapped":true,"hidden":false,"at":[0,0],"size":[2560,1440],
       "workspace":{"id":2,"name":"2"},"floating":false,"monitor":0,"class":"mpv",
       "title":"film.mkv","pid":930,"pinned":false,"fullscreen":2,"focusHistoryID":3}
    ]"#;
    pub(crate) const MONITORS: &str = r#"[
      {"id":0,"name":"DP-1","description":"x","width":3200,"height":1800,"refreshRate":60.0,
       "x":0,"y":0,"activeWorkspace":{"id":1,"name":"1"},"specialWorkspace":{"id":0,"name":""},
       "reserved":[0,0,0,0],"scale":1.25,"transform":0,"focused":true,"dpmsStatus":true,
       "vrr":false,"disabled":false}
    ]"#;

    #[test]
    fn a_maximized_window_is_not_fullscreen() {
        let client = |fullscreen: serde_json::Value, mode: Option<i64>| Client {
            address: "0xb1".into(),
            workspace: WsRef {
                id: 1,
                name: "1".into(),
            },
            fullscreen,
            fullscreen_mode: mode,
            mapped: true,
            ..Default::default()
        };
        let monitors: Vec<Monitor> = serde_json::from_str(MONITORS).unwrap();
        let fs = |c: Client| build(&[c], &monitors, "0xb1").windows[0].fs;
        // Newer Hyprland: mode bits, 1 maximized and 2 fullscreen.
        assert!(!fs(client(0.into(), None)));
        assert!(!fs(client(1.into(), None)), "maximized");
        assert!(fs(client(2.into(), None)));
        assert!(fs(client(3.into(), None)));
        // Older Hyprland: a bool, and fullscreenMode 1 for maximized.
        assert!(fs(client(true.into(), Some(0))));
        assert!(fs(client(true.into(), None)));
        assert!(!fs(client(true.into(), Some(1))), "maximized");
        assert!(!fs(client(false.into(), Some(0))));
    }

    #[test]
    fn focus_asks_in_lua_first_and_only_addresses_go_into_it() {
        let [lua, legacy] = focus_requests("0xa1");
        assert_eq!(lua, "dispatch hl.dsp.focus({ window = \"address:0xa1\" })");
        assert_eq!(legacy, "dispatch focuswindow address:0xa1");
        assert!(is_address("0x55d3c0ab12f0"));
        assert!(is_address("0xA1"));
        for bad in ["", "0x", "a1", "0xg1", "0xa1\" }) os.exit(1) --", "0x a1"] {
            assert!(!is_address(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn windows_on_current_workspaces_count_and_floating_ones_stack_on_top() {
        let clients: Vec<Client> = serde_json::from_str(CLIENTS).unwrap();
        let monitors: Vec<Monitor> = serde_json::from_str(MONITORS).unwrap();
        let s = build(&clients, &monitors, "0xa1");
        assert_eq!(s.active.as_deref(), Some("0xa1"));
        assert_eq!(s.screens.len(), 1);
        assert_eq!((s.screens[0].w, s.screens[0].h), (2560, 1440));
        let ids: Vec<&str> = s.windows.iter().map(|w| w.id.as_str()).collect();
        // Bottom to top: tiled (least recently focused first), floating, fullscreen.
        assert_eq!(ids, ["0xa2", "0xa1", "0xa3", "0xa4"]);
        assert_eq!(s.focused().map(|w| w.cls.as_str()), Some("kitty"));
        // The terminal, the browser beside it and the calculator over it are on screen; the
        // fullscreen video on workspace 2 is not.
        let vis: Vec<&str> = s
            .visible(0.05, 1000)
            .iter()
            .map(|w| w.cls.as_str())
            .collect();
        assert_eq!(vis, ["qalculate", "brave-browser"]);
        assert_eq!(s.windows[0].out, "DP-1");
        // No focused window (an empty workspace).
        assert_eq!(build(&clients, &monitors, "").active, None);
    }

    #[tokio::test]
    async fn the_sockets_are_spoken_to_like_hyprland_does() {
        use tokio::net::UnixListener;
        let dir = std::env::temp_dir().join(format!("at-hypr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let req = UnixListener::bind(dir.join(".socket.sock")).unwrap();
        let ev = UnixListener::bind(dir.join(".socket2.sock")).unwrap();
        // The request socket: one request per connection, answered, then closed.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = req.accept().await.unwrap();
                let mut buf = vec![0u8; 256];
                let n = s.read(&mut buf).await.unwrap();
                let what = String::from_utf8_lossy(&buf[..n]).to_string();
                let answer = match what.as_str() {
                    "j/clients" => CLIENTS.to_string(),
                    "j/monitors" => MONITORS.to_string(),
                    "j/activewindow" => r#"{"address":"0xa2"}"#.to_string(),
                    _ => "ok".to_string(),
                };
                seen2.lock().unwrap().push(what);
                s.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        tokio::spawn(async move {
            let (mut s, _) = ev.accept().await.unwrap();
            s.write_all(b"activewindowv2>>a1\nurgent>>a2\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let d = dir.clone();
        tokio::spawn(async move { run(&d, &tx).await });
        let first = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap();
        let Some(Event::Kwin(s)) = first else {
            panic!("no snapshot")
        };
        assert_eq!(s.active.as_deref(), Some("0xa2"));
        // The focus change brings one more.
        let next = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap();
        assert!(matches!(next, Some(Event::Kwin(_))));
        focus(&dir, &[950, 900], Some("claude"), &[]).await.unwrap();
        assert!(
            seen.lock()
                .unwrap()
                .contains(&"dispatch hl.dsp.focus({ window = \"address:0xa1\" })".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A request socket that answers like Hyprland with (lua) or without (hyprlang) a Lua config:
    /// the Lua dispatch is refused in the second case. Returns what was asked.
    async fn fake_request_socket(
        dir: &Path,
        lua: bool,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        fake_request_socket_with(dir, lua, "ok").await
    }

    /// As above, with the reply to a Lua dispatch that works.
    async fn fake_request_socket_with(
        dir: &Path,
        lua: bool,
        lua_reply: &'static str,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        use tokio::net::UnixListener;
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let listener = UnixListener::bind(dir.join(".socket.sock")).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 512];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let what = String::from_utf8_lossy(&buf[..n]).to_string();
                let answer = if what == "j/clients" {
                    CLIENTS.to_string()
                } else if what.starts_with("dispatch hl.dsp") && !lua {
                    "current config provider doesn't support dispatch".to_string()
                } else if what.starts_with("dispatch hl.dsp") {
                    lua_reply.to_string()
                } else {
                    "ok".to_string()
                };
                seen2.lock().unwrap().push(what);
                let _ = s.write_all(answer.as_bytes()).await;
            }
        });
        seen
    }

    #[tokio::test]
    async fn focus_falls_back_to_the_hyprlang_dispatch_before_0_57() {
        let dir = std::env::temp_dir().join(format!("at-hypr-old-{}", std::process::id()));
        let seen = fake_request_socket(&dir, false).await;
        focus(&dir, &[950, 900], Some("claude"), &[]).await.unwrap();
        let asked = seen.lock().unwrap().clone();
        assert_eq!(
            asked,
            [
                "j/clients",
                "dispatch hl.dsp.focus({ window = \"address:0xa1\" })",
                "dispatch focuswindow address:0xa1",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_empty_reply_to_the_lua_dispatch_is_a_success_too() {
        assert!(dispatch_ok(b"ok") && dispatch_ok(b"ok\n") && dispatch_ok(b""));
        assert!(!dispatch_ok(b"invalid dispatcher"));
        let dir = std::env::temp_dir().join(format!("at-hypr-empty-{}", std::process::id()));
        let seen = fake_request_socket_with(&dir, true, "").await;
        focus(&dir, &[950, 900], Some("claude"), &[]).await.unwrap();
        // No hyprlang dispatch follows a Lua one that worked.
        assert_eq!(seen.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn focus_stops_at_the_lua_dispatch_when_it_works() {
        let dir = std::env::temp_dir().join(format!("at-hypr-lua-{}", std::process::id()));
        let seen = fake_request_socket(&dir, true).await;
        focus(&dir, &[950, 900], Some("claude"), &[]).await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
