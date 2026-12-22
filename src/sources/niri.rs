//! niri window source, over its IPC socket. After "EventStream" niri sends the whole state (the
//! workspaces and the windows, with the focus) and then one JSON line per change. The state is
//! kept here, and each settled change becomes the same snapshot the KWin script sends. Where the
//! outputs are on the desk comes from a request made for each snapshot.

use super::kwin::{Screen, Snapshot, Win};
use crate::daemon::Event;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc::UnboundedSender;

/// Changes closer together than this make one snapshot.
const SETTLE: Duration = Duration::from_millis(150);
/// A snapshot at least this often, so the tracker never thinks the source is gone.
const KEEPALIVE: Duration = Duration::from_secs(60);

/// A window, as niri's IPC describes it.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Window {
    pub id: u64,
    pub title: Option<String>,
    pub app_id: Option<String>,
    pub pid: Option<i64>,
    pub workspace_id: Option<u64>,
    pub is_focused: bool,
    pub is_urgent: bool,
    pub is_floating: bool,
    pub layout: Layout,
    pub focus_timestamp: Option<Stamp>,
}

/// Where a window's tile is, in logical pixels, within its output's view of the workspace.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Layout {
    /// None when niri does not place the window (it then counts as not shown).
    pub tile_pos_in_workspace_view: Option<(f64, f64)>,
    pub tile_size: (f64, f64),
}

/// When a window last had focus; later stamps are later in time.
#[derive(Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp {
    pub secs: u64,
    pub nanos: u32,
}

/// A workspace. Each output shows one of its workspaces, the active one.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Workspace {
    pub id: u64,
    pub output: Option<String>,
    pub is_active: bool,
}

/// An output, from the Outputs request. None for an output that is off.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Output {
    pub logical: Option<Logical>,
}

/// An output's place and size in logical pixels.
#[derive(Deserialize, Default, Clone, Copy, Debug)]
#[serde(default)]
pub struct Logical {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

/// The windows and workspaces as the event stream has left them.
#[derive(Default, Debug)]
pub struct State {
    windows: Vec<Window>,
    workspaces: Vec<Workspace>,
}

fn parse<T: DeserializeOwned>(v: &Value) -> Option<T> {
    serde_json::from_value(v.clone()).ok()
}

impl State {
    /// Applies one line of the event stream. True when it changed the windows, the workspaces or
    /// the focus; other events and lines that don't parse change nothing.
    pub fn apply(&mut self, line: &str) -> bool {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        let Some((name, body)) = v.as_object().and_then(|o| o.iter().next()) else {
            return false;
        };
        self.change(name, body).is_some()
    }

    fn change(&mut self, name: &str, body: &Value) -> Option<()> {
        match name {
            "WorkspacesChanged" => self.workspaces = parse(&body["workspaces"])?,
            "WorkspaceActivated" => {
                // The activated workspace is shown on its output; the one shown there before is not.
                let id = body["id"].as_u64()?;
                let out = self.workspaces.iter().find(|w| w.id == id)?.output.clone();
                for ws in &mut self.workspaces {
                    if ws.id == id {
                        ws.is_active = true;
                    } else if ws.output == out {
                        ws.is_active = false;
                    }
                }
            }
            "WindowsChanged" => self.windows = parse(&body["windows"])?,
            "WindowOpenedOrChanged" => {
                let w: Window = parse(&body["window"])?;
                if w.is_focused {
                    // Only one window has focus: the new one takes it from the others.
                    for x in &mut self.windows {
                        x.is_focused = false;
                    }
                }
                match self.windows.iter_mut().find(|x| x.id == w.id) {
                    Some(x) => *x = w,
                    None => self.windows.push(w),
                }
            }
            "WindowClosed" => {
                let id = body["id"].as_u64()?;
                self.windows.retain(|w| w.id != id);
            }
            "WindowFocusChanged" => {
                // A null id: no window has focus.
                let id = body["id"].as_u64();
                for w in &mut self.windows {
                    w.is_focused = Some(w.id) == id;
                }
            }
            "WindowLayoutsChanged" => {
                let changes: Vec<(u64, Layout)> = parse(&body["changes"])?;
                for (id, layout) in changes {
                    if let Some(w) = self.windows.iter_mut().find(|w| w.id == id) {
                        w.layout = layout;
                    }
                }
            }
            "WindowFocusTimestampChanged" => {
                let id = body["id"].as_u64()?;
                let w = self.windows.iter_mut().find(|w| w.id == id)?;
                w.focus_timestamp = parse::<Option<Stamp>>(&body["focus_timestamp"])?;
            }
            _ => return None,
        }
        Some(())
    }
}

/// The snapshot for niri's windows: a window is shown when its workspace is the active one of
/// its output. Tiled windows stack below floating ones, each least recently focused first.
/// Outputs give the place of each output; a window's tile is placed from its output's origin.
pub fn build(state: &State, outputs: &HashMap<String, Output>) -> Snapshot {
    let mut order: Vec<&Window> = state.windows.iter().collect();
    order.sort_by_key(|w| (w.is_floating, w.focus_timestamp));
    let windows = order
        .into_iter()
        .map(|w| {
            let ws = w
                .workspace_id
                .and_then(|id| state.workspaces.iter().find(|ws| ws.id == id));
            let out = ws.and_then(|ws| ws.output.clone()).unwrap_or_default();
            let (ox, oy) = outputs
                .get(&out)
                .and_then(|o| o.logical)
                .map_or((0, 0), |l| (l.x, l.y));
            let (x, y, w_, h) = match w.layout.tile_pos_in_workspace_view {
                Some((px, py)) => (
                    ox + px.round() as i64,
                    oy + py.round() as i64,
                    w.layout.tile_size.0.round() as i64,
                    w.layout.tile_size.1.round() as i64,
                ),
                None => (0, 0, 0, 0),
            };
            let cls = w.app_id.clone().unwrap_or_default();
            Win {
                id: w.id.to_string(),
                pid: w.pid.unwrap_or(0),
                df: cls.clone(),
                cls,
                cap: w.title.clone().unwrap_or_default(),
                x,
                y,
                w: w_,
                h,
                desks: vec![format!("ws:{}", w.workspace_id.unwrap_or(0))],
                all_desks: ws.is_some_and(|ws| ws.is_active),
                out,
                normal: true,
                ..Default::default()
            }
        })
        .collect();
    let mut screens: Vec<Screen> = outputs
        .values()
        .filter_map(|o| o.logical)
        .map(|l| Screen {
            x: l.x,
            y: l.y,
            w: l.width,
            h: l.height,
        })
        .collect();
    screens.sort_by_key(|s| (s.x, s.y));
    Snapshot {
        active: state
            .windows
            .iter()
            .find(|w| w.is_focused)
            .map(|w| w.id.to_string()),
        desktop: "current".into(),
        activity: String::new(),
        screens,
        windows,
    }
}

/// Watches niri for as long as the daemon runs, reconnecting when it restarts.
pub fn spawn(sock: PathBuf, tx: UnboundedSender<Event>) {
    tokio::spawn(async move {
        let mut wait = Duration::from_secs(1);
        loop {
            let started = tokio::time::Instant::now();
            let now = socket_now(&sock, &super::wm::runtime_dir());
            match run(&now, &tx).await {
                Ok(()) => return,
                Err(e) => tracing::warn!("niri window tracking: {e:#}"),
            }
            wait = super::wm::retry_wait(wait, started.elapsed());
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(30));
        }
    });
}

/// The socket to connect to: the one found at start, or, when there was none (niri came up after
/// the service) or nothing listens on it any more (niri ended or crashed and left the file), the
/// one a niri that runs has left in `run` since.
fn socket_now(sock: &Path, run: &Path) -> PathBuf {
    if super::wm::listening(sock) {
        return sock.to_path_buf();
    }
    super::wm::niri_socket(run).unwrap_or_else(|| sock.to_path_buf())
}

/// One request on its own connection: the "Ok" answer, or the error niri gave.
async fn request(sock: &Path, req: &Value) -> Result<Value> {
    let fut = async {
        let mut s = BufReader::new(UnixStream::connect(sock).await?);
        let mut line = req.to_string();
        line.push('\n');
        s.get_mut().write_all(line.as_bytes()).await?;
        let mut reply = String::new();
        s.read_line(&mut reply).await?;
        anyhow::Ok(serde_json::from_str::<Value>(&reply).context("reading niri's answer")?)
    };
    let reply = tokio::time::timeout(Duration::from_secs(2), fut)
        .await
        .context("niri did not answer")??;
    if let Some(e) = reply.get("Err") {
        bail!("niri said: {e}");
    }
    reply.get("Ok").cloned().context("niri's answer has no Ok")
}

async fn run(sock: &Path, tx: &UnboundedSender<Event>) -> Result<()> {
    let stream = UnixStream::connect(sock)
        .await
        .context("connecting to niri's socket")?;
    // The write half is kept until run() returns: niri takes that as the client leaving.
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"\"EventStream\"\n").await?;
    let reply = lines.next_line().await?.context("niri closed its socket")?;
    let reply: Value = serde_json::from_str(&reply).context("reading niri's reply")?;
    if reply.get("Ok") != Some(&json!("Handled")) {
        bail!("niri refused the event stream: {reply}");
    }
    tracing::info!("niri window tracking started");
    let mut state = State::default();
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
                let Some(line) = line? else { bail!("niri closed its event socket") };
                if state.apply(&line) && due.is_none() {
                    due = Some(tokio::time::Instant::now() + SETTLE);
                }
            }
            _ = settle => {
                due = None;
                send(sock, &state, tx).await?;
            }
            _ = keepalive.tick() => send(sock, &state, tx).await?,
        }
        if tx.is_closed() {
            return Ok(());
        }
    }
}

async fn send(sock: &Path, state: &State, tx: &UnboundedSender<Event>) -> Result<()> {
    let reply = request(sock, &json!("Outputs")).await?;
    let outputs = reply.get("Outputs").cloned().unwrap_or_default();
    let outputs: HashMap<String, Output> =
        serde_json::from_value(outputs).context("reading niri's outputs")?;
    let _ = tx.send(Event::Kwin(Box::new(build(state, &outputs))));
    Ok(())
}

/// The windows, for wm::pick.
pub async fn windows(sock: &Path) -> Result<Vec<super::wm::Win>> {
    let reply = request(sock, &json!("Windows")).await?;
    let windows: Vec<Window> =
        serde_json::from_value(reply.get("Windows").cloned().unwrap_or_default())
            .context("reading niri's windows")?;
    let win = |w: Window| super::wm::Win {
        id: w.id.to_string(),
        pid: w.pid.unwrap_or(0),
        title: w.title.unwrap_or_default(),
        urgent: w.is_urgent,
        focused: w.is_focused,
    };
    Ok(windows.into_iter().map(win).collect())
}

/// Brings forward the window of the nearest of `pids` (see wm::pick).
pub async fn focus(
    sock: &Path,
    pids: &[u32],
    caption: Option<&str>,
    before: &[super::wm::Win],
) -> Result<()> {
    let Some(id) = super::wm::pick(&windows(sock).await?, before, pids, caption) else {
        bail!("no niri window for the agent");
    };
    let id: u64 = id.parse().context("niri's window id")?;
    let reply = request(sock, &json!({"Action": {"FocusWindow": {"id": id}}})).await?;
    if reply != json!("Handled") {
        bail!("niri said: {reply}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    const OUTPUTS: &str = r#"{"DP-1":{"name":"DP-1","make":"Made","model":"M1","serial":null,
      "physical_size":null,"modes":[],"current_mode":null,"vrr_supported":false,"vrr_enabled":false,
      "logical":{"x":0,"y":0,"width":2560,"height":1440,"scale":1.0,"transform":"Normal"}},
      "HDMI-A-1":{"name":"HDMI-A-1","make":"Made","model":"M2","serial":null,"physical_size":null,
      "modes":[],"current_mode":null,"vrr_supported":false,"vrr_enabled":false,
      "logical":{"x":2560,"y":0,"width":1920,"height":1080,"scale":1.0,"transform":"Normal"}},
      "OFF-1":{"name":"OFF-1","make":"Made","model":"M3","serial":null,"physical_size":null,
      "modes":[],"current_mode":null,"vrr_supported":false,"vrr_enabled":false,"logical":null}}"#;

    const WORKSPACES: &str = r#"[
      {"id":1,"idx":1,"name":null,"output":"DP-1","is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":10},
      {"id":2,"idx":2,"name":null,"output":"DP-1","is_urgent":false,"is_active":false,"is_focused":false,"active_window_id":13},
      {"id":3,"idx":1,"name":null,"output":"HDMI-A-1","is_urgent":false,"is_active":true,"is_focused":false,"active_window_id":14}]"#;

    /// Tile placement in logical pixels within the output's view.
    const WINDOWS: &str = r#"[
      {"id":10,"title":"claude","app_id":"foot","pid":300,"workspace_id":1,"is_focused":true,
       "is_floating":false,"is_urgent":false,"focus_timestamp":{"secs":20,"nanos":0},
       "layout":{"pos_in_scrolling_layout":[1,1],"tile_size":[1280.0,1440.0],"window_size":[1280,1440],
                 "tile_pos_in_workspace_view":[0.0,0.0],"window_offset_in_tile":[0.0,0.0]}},
      {"id":11,"title":"Docs","app_id":"org.example.Browser","pid":301,"workspace_id":1,"is_focused":false,
       "is_floating":false,"is_urgent":false,"focus_timestamp":{"secs":10,"nanos":500},
       "layout":{"pos_in_scrolling_layout":[2,1],"tile_size":[1280.0,1440.0],"window_size":[1280,1440],
                 "tile_pos_in_workspace_view":[1280.0,0.0],"window_offset_in_tile":[0.0,0.0]}},
      {"id":12,"title":"Calc","app_id":"calc","pid":302,"workspace_id":1,"is_focused":false,
       "is_floating":true,"is_urgent":false,"focus_timestamp":{"secs":5,"nanos":0},
       "layout":{"pos_in_scrolling_layout":null,"tile_size":[600.0,400.0],"window_size":[600,400],
                 "tile_pos_in_workspace_view":[200.0,200.0],"window_offset_in_tile":[0.0,0.0]}},
      {"id":13,"title":"film","app_id":"mpv","pid":303,"workspace_id":2,"is_focused":false,
       "is_floating":false,"is_urgent":false,"focus_timestamp":{"secs":1,"nanos":0},
       "layout":{"pos_in_scrolling_layout":[1,1],"tile_size":[2560.0,1440.0],"window_size":[2560,1440],
                 "tile_pos_in_workspace_view":[0.0,0.0],"window_offset_in_tile":[0.0,0.0]}},
      {"id":14,"title":"Player","app_id":"player","pid":304,"workspace_id":3,"is_focused":false,
       "is_floating":false,"is_urgent":false,"focus_timestamp":{"secs":30,"nanos":0},
       "layout":{"pos_in_scrolling_layout":[1,1],"tile_size":[1920.0,1080.0],"window_size":[1920,1080],
                 "tile_pos_in_workspace_view":[0.0,0.0],"window_offset_in_tile":[0.0,0.0]}},
      {"id":15,"title":null,"app_id":null,"pid":null,"workspace_id":null,"is_focused":false,
       "is_floating":false,"is_urgent":false,"focus_timestamp":null,
       "layout":{"pos_in_scrolling_layout":null,"tile_size":[0.0,0.0],"window_size":[0,0],
                 "tile_pos_in_workspace_view":null,"window_offset_in_tile":[0.0,0.0]}}]"#;

    /// The JSON on one line, as niri sends it.
    fn one_line(s: &str) -> String {
        s.replace('\n', " ")
    }

    fn state_from(events: &[&str]) -> State {
        let mut s = State::default();
        for e in events {
            s.apply(e);
        }
        s
    }

    fn full_state() -> State {
        let ws = format!(r#"{{"WorkspacesChanged":{{"workspaces":{WORKSPACES}}}}}"#);
        let win = format!(r#"{{"WindowsChanged":{{"windows":{WINDOWS}}}}}"#);
        state_from(&[&ws, &win, r#"{"WindowFocusChanged":{"id":10}}"#])
    }

    fn outputs() -> HashMap<String, Output> {
        serde_json::from_str(OUTPUTS).unwrap()
    }

    #[test]
    fn the_snapshot_shows_the_windows_on_active_workspaces() {
        let s = build(&full_state(), &outputs());
        assert_eq!(s.active.as_deref(), Some("10"));
        assert_eq!(s.desktop, "current");
        // The second output's screen and the switched-off one (no logical size) is left out.
        let screens: Vec<(i64, i64, i64, i64)> =
            s.screens.iter().map(|r| (r.x, r.y, r.w, r.h)).collect();
        assert_eq!(screens, [(0, 0, 2560, 1440), (2560, 0, 1920, 1080)]);
        // Bottom to top: the window with no workspace, tiled ones least recently focused first,
        // then the floating calculator.
        let ids: Vec<&str> = s.windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, ["15", "13", "11", "10", "14", "12"]);
        let cls: Vec<&str> = s.windows.iter().map(|w| w.cls.as_str()).collect();
        assert_eq!(cls[3], "foot");
        assert_eq!(s.windows[3].cap, "claude");
        assert_eq!(s.windows[3].pid, 300);
        // Windows on the second output are placed from its origin.
        let player = s.windows.iter().find(|w| w.id == "14").unwrap();
        assert_eq!(
            (player.x, player.y, player.w, player.h),
            (2560, 0, 1920, 1080)
        );
        assert_eq!(player.out, "HDMI-A-1");
        // The terminal has focus. Visible, apart from it: the calculator, the browser beside it and
        // the video on the other output; the film on the other workspace of the first is not.
        let vis: Vec<&str> = s
            .visible(0.05, 1000)
            .iter()
            .map(|w| w.cls.as_str())
            .collect();
        assert_eq!(vis, ["calc", "player", "org.example.Browser"]);
    }

    #[test]
    fn a_window_niri_does_not_place_is_never_shown() {
        let s = build(&full_state(), &outputs());
        let calc = s.windows.iter().find(|w| w.id == "12").unwrap();
        assert!(calc.w > 0, "the calculator is placed");
        let mut state = full_state();
        state
            .windows
            .iter_mut()
            .for_each(|w| w.layout.tile_pos_in_workspace_view = None);
        let s = build(&state, &outputs());
        assert!(s.visible(0.05, 1000).is_empty());
    }

    #[test]
    fn no_focus_means_no_active_window() {
        let mut s = full_state();
        assert!(s.apply(r#"{"WindowFocusChanged":{"id":null}}"#));
        assert_eq!(build(&s, &outputs()).active, None);
    }

    #[test]
    fn events_update_the_windows_and_the_workspaces() {
        let mut s = full_state();
        // A window opens on the first output, and then closes again.
        let open = r#"{"WindowOpenedOrChanged":{"window":{"id":20,"title":"new","app_id":"kitty","pid":320,"workspace_id":1,"is_focused":true,"is_floating":false,"is_urgent":false,"focus_timestamp":null,"layout":{"pos_in_scrolling_layout":null,"tile_size":[10.0,10.0],"window_size":[10,10],"tile_pos_in_workspace_view":[5.0,5.0],"window_offset_in_tile":[0.0,0.0]}}}}"#;
        assert!(s.apply(open));
        let snap = build(&s, &outputs());
        assert_eq!(snap.active.as_deref(), Some("20"));
        assert!(s.apply(r#"{"WindowClosed":{"id":20}}"#));
        assert!(!build(&s, &outputs()).windows.iter().any(|w| w.id == "20"));
        // Focus moves to the browser; the terminal is no longer focused.
        assert!(s.apply(r#"{"WindowFocusChanged":{"id":11}}"#));
        assert_eq!(build(&s, &outputs()).active.as_deref(), Some("11"));
        // Workspace 2 becomes the one shown on the first output: the film shows, the others don't.
        assert!(s.apply(r#"{"WorkspaceActivated":{"id":2,"focused":true}}"#));
        let snap = build(&s, &outputs());
        let film = snap.windows.iter().find(|w| w.id == "13").unwrap();
        assert!(film.all_desks);
        let foot = snap.windows.iter().find(|w| w.id == "10").unwrap();
        assert!(!foot.all_desks);
        // A layout change moves the window.
        assert!(s.apply(
            r#"{"WindowLayoutsChanged":{"changes":[[10,{"pos_in_scrolling_layout":[1,1],"tile_size":[100.0,100.0],"window_size":[100,100],"tile_pos_in_workspace_view":[7.0,8.0],"window_offset_in_tile":[0.0,0.0]}]]}}"#
        ));
        let foot = build(&s, &outputs())
            .windows
            .into_iter()
            .find(|w| w.id == "10")
            .unwrap();
        assert_eq!((foot.x, foot.y, foot.w), (7, 8, 100));
        // A focus timestamp reorders the stack.
        assert!(s.apply(
            r#"{"WindowFocusTimestampChanged":{"id":13,"focus_timestamp":{"secs":99,"nanos":0}}}"#
        ));
        let ids: Vec<String> = build(&s, &outputs())
            .windows
            .into_iter()
            .map(|w| w.id)
            .collect();
        assert_eq!(ids.last().map(String::as_str), Some("12"));
        assert_eq!(ids[ids.len() - 2], "13");
    }

    #[test]
    fn other_events_and_broken_lines_change_nothing() {
        let mut s = full_state();
        assert!(!s.apply(r#"{"OverviewOpenedOrClosed":{"is_open":true}}"#));
        assert!(
            !s.apply(
                r#"{"WorkspaceActiveWindowChanged":{"workspace_id":1,"active_window_id":10}}"#
            )
        );
        assert!(!s.apply("not json"));
        assert!(!s.apply("[]"));
        assert!(!s.apply("{}"));
        // Known events with a body that doesn't fit are ignored too.
        assert!(!s.apply(r#"{"WindowsChanged":{"windows":"nope"}}"#));
        assert!(!s.apply(r#"{"WindowClosed":{"id":"x"}}"#));
        assert!(!s.apply(r#"{"WorkspaceActivated":{"id":99,"focused":true}}"#));
        assert_eq!(s.windows.len(), 6);
        assert_eq!(build(&s, &outputs()).active.as_deref(), Some("10"));
    }

    #[test]
    fn the_outputs_may_be_missing_or_off() {
        let s = build(&full_state(), &HashMap::new());
        assert!(s.screens.is_empty());
        assert_eq!(s.windows.len(), 6);
    }

    #[tokio::test]
    async fn the_socket_is_spoken_to_like_niri_does() {
        let dir = std::env::temp_dir().join(format!("at-niri-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("niri.wayland-1.1.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        // niri answers and sends each event on one line.
        let (outputs, windows, workspaces) =
            (one_line(OUTPUTS), one_line(WINDOWS), one_line(WORKSPACES));
        let events = format!(
            "{{\"WorkspacesChanged\":{{\"workspaces\":{workspaces}}}}}\n{{\"WindowsChanged\":{{\"windows\":{windows}}}}}\n{{\"WindowFocusChanged\":{{\"id\":10}}}}\n"
        );
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let seen = seen2.clone();
                let events = events.clone();
                let (outputs, windows) = (outputs.clone(), windows.clone());
                tokio::spawn(async move {
                    let (r, mut w) = s.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let Ok(Some(req)) = lines.next_line().await else {
                        return;
                    };
                    seen.lock().unwrap().push(req.clone());
                    if req == "\"EventStream\"" {
                        w.write_all(b"{\"Ok\":\"Handled\"}\n").await.unwrap();
                        w.write_all(events.as_bytes()).await.unwrap();
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        return;
                    }
                    let answer = match req.as_str() {
                        "\"Outputs\"" => format!(r#"{{"Ok":{{"Outputs":{outputs}}}}}"#),
                        "\"Windows\"" => format!(r#"{{"Ok":{{"Windows":{windows}}}}}"#),
                        r if r.contains("Nope") => r#"{"Err":"no such action"}"#.to_string(),
                        _ => r#"{"Ok":"Handled"}"#.to_string(),
                    };
                    w.write_all(format!("{answer}\n").as_bytes()).await.unwrap();
                });
            }
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let path = sock.clone();
        tokio::spawn(async move { run(&path, &tx).await });
        let first = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap();
        let Some(Event::Kwin(s)) = first else {
            panic!("no snapshot")
        };
        assert_eq!(s.active.as_deref(), Some("10"));
        assert_eq!(s.windows.len(), 6);
        assert_eq!(s.screens.len(), 2);
        // The focus request goes to the terminal, nearest first, and is answered.
        focus(&sock, &[300, 302], Some("claude"), &[])
            .await
            .unwrap();
        let want = json!({"Action": {"FocusWindow": {"id": 10}}}).to_string();
        assert!(seen.lock().unwrap().contains(&want));
        // A request with an error is reported.
        let err = request(&sock, &json!({"Action": {"Nope": {}}})).await;
        assert!(err.unwrap_err().to_string().contains("no such action"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_socket_found_late_replaces_the_one_that_was_not_there() {
        let dir = std::env::temp_dir().join(format!("at-niri-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // No socket at start (an empty path), and none yet in the folder.
        assert_eq!(socket_now(Path::new(""), &dir), PathBuf::new());
        let live = dir.join(format!("niri.wayland-1.{}.sock", std::process::id()));
        std::fs::write(&live, "").unwrap();
        assert_eq!(socket_now(Path::new(""), &dir), live);
        assert_eq!(socket_now(Path::new("/gone/niri.sock"), &dir), live);
        // One that is there is kept.
        assert_eq!(socket_now(&live, &dir), live);
        // One that a crashed niri left (nobody listens on it) is passed over.
        let dead = dir.join("niri.wayland-1.999999999.sock");
        drop(std::os::unix::net::UnixListener::bind(&dead).unwrap());
        assert_eq!(socket_now(&dead, &dir), live);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_focus_with_no_window_of_the_agent_says_so() {
        let dir = std::env::temp_dir().join(format!("at-niri-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let (r, mut w) = s.into_split();
                let mut lines = BufReader::new(r).lines();
                let _ = lines.next_line().await;
                let _ = w
                    .write_all(
                        format!("{{\"Ok\":{{\"Windows\":{}}}}}\n", one_line(WINDOWS)).as_bytes(),
                    )
                    .await;
            }
        });
        assert!(focus(&sock, &[4242], None, &[]).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
