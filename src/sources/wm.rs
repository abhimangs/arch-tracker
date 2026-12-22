//! Which desktop runs this session, and so where windows come from: KWin (a script it runs), GNOME
//! (an extension), Hyprland, Sway or niri (their IPC sockets). All of them produce the same snapshots.

use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum Wm {
    Kwin,
    Gnome,
    /// The Hyprland instance's socket folder.
    Hyprland(PathBuf),
    /// Sway's IPC socket.
    Sway(PathBuf),
    /// niri's IPC socket.
    Niri(PathBuf),
    /// A desktop whose windows can't be read (its name, as the session gives it): idle time,
    /// media, terminals and agents still work, windows and focus don't.
    Unsupported(String),
}

impl Wm {
    pub fn name(&self) -> &str {
        match self {
            Wm::Kwin => "KDE Plasma",
            Wm::Gnome => "GNOME",
            Wm::Hyprland(_) => "Hyprland",
            Wm::Sway(_) => "Sway",
            Wm::Niri(_) => "niri",
            Wm::Unsupported(name) => name,
        }
    }

    pub fn supported(&self) -> bool {
        !matches!(self, Wm::Unsupported(_))
    }
}

/// What the daemon says about a desktop it can't read windows from.
pub const SUPPORTED: &str = "KDE Plasma, GNOME, Hyprland, Sway and niri";

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub(crate) fn runtime_dir() -> PathBuf {
    var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })))
}

/// From what the compositor exported (its socket variables, then XDG_CURRENT_DESKTOP), else from
/// the sockets it left in the runtime folder. A desktop it names that none of those is, or an X11
/// session, is unsupported; KDE Plasma when nothing says anything (a service started before the
/// session handed over its variables).
pub fn detect() -> Wm {
    detect_from(var, &runtime_dir())
}

fn detect_from(var: impl Fn(&str) -> Option<String>, run: &Path) -> Wm {
    let run = run.to_path_buf();
    if let Some(sig) = var("HYPRLAND_INSTANCE_SIGNATURE")
        && let Some(d) = [
            run.join("hypr").join(&sig),
            PathBuf::from("/tmp/hypr").join(&sig),
        ]
        .into_iter()
        .find(|d| d.join(".socket.sock").exists())
    {
        return Wm::Hyprland(d);
    }
    if let Some(s) = var("SWAYSOCK").map(PathBuf::from)
        && s.exists()
    {
        return Wm::Sway(s);
    }
    if let Some(s) = var("NIRI_SOCKET").map(PathBuf::from)
        && s.exists()
    {
        return Wm::Niri(s);
    }
    let desktop = var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();
    if desktop.split(':').any(|d| d == "kde") {
        return Wm::Kwin;
    }
    // Budgie and GNOME Flashback name GNOME too, but run no gnome-shell: no extension can load.
    let no_shell = desktop
        .split(':')
        .any(|d| d == "budgie" || d.starts_with("gnome-flashback"));
    if desktop.split(':').any(|d| d == "gnome") && !no_shell {
        return Wm::Gnome;
    }
    if desktop.split(':').any(|d| d == "niri") {
        // Without a socket niri can't be reached yet: the source keeps retrying, as the others do.
        return Wm::Niri(niri_socket(&run).unwrap_or_default());
    }
    if let Some(d) = hyprland_instance(&run.join("hypr")) {
        return Wm::Hyprland(d);
    }
    if let Some(s) = sway_socket(&run) {
        return Wm::Sway(s);
    }
    if let Some(s) = niri_socket(&run) {
        return Wm::Niri(s);
    }
    // A compositor the session names whose socket isn't there (yet) is still that compositor: its
    // source keeps trying and `doctor` says what to export, instead of calling it unsupported.
    if desktop.split(':').any(|d| d == "hyprland") {
        let dir = var("HYPRLAND_INSTANCE_SIGNATURE").map(|sig| run.join("hypr").join(sig));
        return Wm::Hyprland(dir.unwrap_or_default());
    }
    if desktop.split(':').any(|d| d == "sway") {
        return Wm::Sway(var("SWAYSOCK").map(PathBuf::from).unwrap_or_default());
    }
    let named = var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    // "X-Cinnamon", "labwc:wlroots": the first name is the desktop's own.
    let first = named.split(':').next().unwrap_or("").trim();
    let first = first.strip_prefix("X-").unwrap_or(first);
    if !first.is_empty() {
        return Wm::Unsupported(first.chars().take(40).collect());
    }
    if x11_from(&var) {
        return Wm::Unsupported("an X11 session".into());
    }
    Wm::Kwin
}

/// Whether the session runs on X11 (XDG_SESSION_TYPE). Windows can still come from KWin's script or
/// the GNOME extension there, but ext-idle-notify (and so the overlay) needs Wayland.
pub fn x11() -> bool {
    is_x11(var("XDG_SESSION_TYPE").as_deref())
}

fn is_x11(session_type: Option<&str>) -> bool {
    session_type.is_some_and(|t| t.eq_ignore_ascii_case("x11"))
}

fn x11_from(var: &impl Fn(&str) -> Option<String>) -> bool {
    is_x11(var("XDG_SESSION_TYPE").as_deref())
}

/// The newest Hyprland instance with a socket, of a Hyprland that still runs.
fn hyprland_instance(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(".socket.sock").exists() && p.join(".socket2.sock").exists())
        .filter(|p| hyprland_alive(p))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .max()
        .map(|(_, p)| p)
}

/// Whether the Hyprland of an instance folder still runs: its hyprland.lock names its pid. A
/// folder without one (or one that can't be read) is given the benefit of the doubt.
fn hyprland_alive(inst: &Path) -> bool {
    let Ok(lock) = std::fs::read_to_string(inst.join("hyprland.lock")) else {
        return true;
    };
    match lock.lines().next().map(str::trim).map(str::parse::<u32>) {
        Some(Ok(pid)) => Path::new("/proc").join(pid.to_string()).exists(),
        _ => true,
    }
}

/// Whether a compositor listens on this socket. One that crashed leaves the file behind, so
/// that it exists says nothing; a connection that is taken (and closed at once) does.
pub(super) fn listening(sock: &Path) -> bool {
    !sock.as_os_str().is_empty() && std::os::unix::net::UnixStream::connect(sock).is_ok()
}

/// Sway's socket, "sway-ipc.<uid>.<pid>.sock", of a sway that still runs.
fn sway_socket(run: &Path) -> Option<PathBuf> {
    std::fs::read_dir(run).ok()?.flatten().find_map(|e| {
        let name = e.file_name().to_string_lossy().to_string();
        let pid = name
            .strip_prefix("sway-ipc.")?
            .strip_suffix(".sock")?
            .rsplit('.')
            .next()?;
        Path::new("/proc").join(pid).exists().then(|| e.path())
    })
}

/// niri's socket, "niri.<wayland display>.<pid>.sock", of a niri that still runs.
pub(super) fn niri_socket(run: &Path) -> Option<PathBuf> {
    std::fs::read_dir(run).ok()?.flatten().find_map(|e| {
        let name = e.file_name().to_string_lossy().to_string();
        let pid = name
            .strip_prefix("niri.")?
            .strip_suffix(".sock")?
            .rsplit('.')
            .next()?;
        let alive = pid.parse::<u32>().is_ok() && Path::new("/proc").join(pid).exists();
        alive.then(|| e.path())
    })
}

/// The Hyprland folder to connect to: the one found at start, or, when there was none (Hyprland
/// came up after the service) or nothing listens there any more (it ended or crashed), the newest
/// one a running Hyprland has left in `run`.
pub(super) fn hyprland_now(dir: &Path, run: &Path) -> PathBuf {
    if !dir.as_os_str().is_empty() && listening(&dir.join(".socket2.sock")) {
        return dir.to_path_buf();
    }
    hyprland_instance(&run.join("hypr")).unwrap_or_else(|| dir.to_path_buf())
}

/// Sway's socket to connect to: as for `hyprland_now`.
pub(super) fn sway_now(sock: &Path, run: &Path) -> PathBuf {
    if listening(sock) {
        return sock.to_path_buf();
    }
    sway_socket(run).unwrap_or_else(|| sock.to_path_buf())
}

/// How long a window source waits before connecting again after its connection failed: it backs
/// off from one second to half a minute, and starts over at one second once a connection held for
/// `held_for` (a long healthy one that then drops is not a source that keeps failing).
pub fn retry_wait(wait: Duration, held_for: Duration) -> Duration {
    const MIN: Duration = Duration::from_secs(1);
    if held_for >= Duration::from_secs(60) {
        MIN
    } else {
        wait.max(MIN)
    }
}

/// A window, as far as choosing one to bring forward goes.
#[derive(Debug, Clone, Default)]
pub struct Win {
    pub id: String,
    pub pid: i64,
    pub title: String,
    /// It asks for attention.
    pub urgent: bool,
    /// It has the keyboard.
    pub focused: bool,
}

/// The windows there are, on the desktops where the choice is made here (Sway, niri, Hyprland).
pub async fn windows(wm: &Wm) -> Vec<Win> {
    let got = match wm {
        Wm::Hyprland(dir) => super::hyprland::windows(dir).await,
        Wm::Sway(sock) => super::sway::windows(sock).await,
        Wm::Niri(sock) => super::niri::windows(sock).await,
        _ => return vec![],
    };
    got.unwrap_or_default()
}

/// A title without the marks before it.
fn bare(title: &str) -> &str {
    title.trim_start_matches(|c: char| !c.is_alphanumeric())
}

/// The window to bring forward for a process: one of the nearest of `pids` (a process, then its
/// parents) that has a window, titled `caption` if one is. Of several, the one whose terminal has
/// just switched tabs in it (it asks for attention, or has another title, since `before`); else
/// the one in front.
pub fn pick(wins: &[Win], before: &[Win], pids: &[u32], caption: Option<&str>) -> Option<String> {
    let rank = |w: &Win| {
        let i = pids.iter().position(|p| *p as i64 == w.pid)?;
        let other = caption.is_some_and(|c| c != w.title);
        let was = before.iter().find(|b| b.id == w.id);
        let call = match was {
            Some(b) if w.urgent && !b.urgent => 0,
            // (Not only the turning mark of an agent at work, in another of its windows.)
            Some(b) if bare(&w.title) != bare(&b.title) => 1,
            // Asking since before: a session that wants you, already in its window's front tab.
            Some(_) if w.urgent => 2,
            _ if w.focused => 3,
            _ => 4,
        };
        Some((i, other, call))
    };
    (wins.iter())
        .filter_map(|w| Some((rank(w)?, w)))
        .min_by_key(|(r, _)| *r)
        .map(|(_, w)| w.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_it_cant_read_is_named_not_taken_for_plasma() {
        let empty = std::env::temp_dir().join(format!("at-wm-none-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let with = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let d = |pairs| detect_from(with(pairs), &empty);
        assert_eq!(d(&[("XDG_CURRENT_DESKTOP", "KDE")]), Wm::Kwin);
        assert_eq!(d(&[("XDG_CURRENT_DESKTOP", "ubuntu:GNOME")]), Wm::Gnome);
        assert_eq!(
            d(&[("XDG_CURRENT_DESKTOP", "X-Cinnamon")]),
            Wm::Unsupported("Cinnamon".into())
        );
        assert_eq!(
            d(&[("XDG_CURRENT_DESKTOP", "labwc:wlroots")]),
            Wm::Unsupported("labwc".into())
        );
        // Budgie and GNOME Flashback say GNOME but have no gnome-shell to load an extension.
        assert_eq!(
            d(&[("XDG_CURRENT_DESKTOP", "Budgie:GNOME")]),
            Wm::Unsupported("Budgie".into())
        );
        assert_eq!(
            d(&[("XDG_CURRENT_DESKTOP", "GNOME-Flashback:GNOME")]),
            Wm::Unsupported("GNOME-Flashback".into())
        );
        assert_eq!(
            d(&[("XDG_CURRENT_DESKTOP", "GNOME-Classic:GNOME")]),
            Wm::Gnome
        );
        assert!(is_x11(Some("X11")) && !is_x11(Some("wayland")) && !is_x11(None));
        assert_eq!(
            d(&[("XDG_SESSION_TYPE", "x11")]),
            Wm::Unsupported("an X11 session".into())
        );
        // A compositor named whose socket is not there yet stays that compositor.
        assert_eq!(
            d(&[("XDG_CURRENT_DESKTOP", "Hyprland")]),
            Wm::Hyprland(PathBuf::new())
        );
        assert_eq!(
            d(&[
                ("XDG_CURRENT_DESKTOP", "sway"),
                ("SWAYSOCK", "/gone/sway.sock")
            ]),
            Wm::Sway(PathBuf::from("/gone/sway.sock"))
        );
        // Nothing said at all (the service started before the session's variables): Plasma.
        assert_eq!(d(&[]), Wm::Kwin);
        assert!(!Wm::Unsupported("COSMIC".into()).supported() && Wm::Kwin.supported());
        assert_eq!(Wm::Unsupported("COSMIC".into()).name(), "COSMIC");
        std::fs::remove_dir_all(&empty).ok();
    }

    #[test]
    fn a_live_compositor_socket_beats_a_stale_plasma_name() {
        let d = std::env::temp_dir().join(format!("at-wm-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let inst = d.join("hypr/sig1");
        std::fs::create_dir_all(&inst).unwrap();
        std::fs::write(inst.join(".socket.sock"), "").unwrap();
        let sway = d.join("sway.sock");
        let niri = d.join("niri.sock");
        std::fs::write(&sway, "").unwrap();
        std::fs::write(&niri, "").unwrap();
        let (sway_s, niri_s) = (
            sway.to_string_lossy().to_string(),
            niri.to_string_lossy().to_string(),
        );
        let env = |pairs: Vec<(&'static str, String)>| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone())
        };
        for stale in ["KDE", "GNOME", "KDE:GNOME"] {
            let kde = |extra: (&'static str, String)| {
                detect_from(env(vec![("XDG_CURRENT_DESKTOP", stale.into()), extra]), &d)
            };
            assert_eq!(
                kde(("HYPRLAND_INSTANCE_SIGNATURE", "sig1".into())),
                Wm::Hyprland(inst.clone())
            );
            assert_eq!(kde(("SWAYSOCK", sway_s.clone())), Wm::Sway(sway.clone()));
            assert_eq!(kde(("NIRI_SOCKET", niri_s.clone())), Wm::Niri(niri.clone()));
        }
        // A variable whose socket is gone does not override the session's own name.
        let gone = detect_from(
            env(vec![
                ("XDG_CURRENT_DESKTOP", "KDE".into()),
                ("SWAYSOCK", "/gone/sway.sock".into()),
            ]),
            &d,
        );
        assert_eq!(gone, Wm::Kwin);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_nearest_process_with_a_window_wins_and_the_title_breaks_ties() {
        let win = |id: &str, pid, title: &str| Win {
            id: id.into(),
            pid,
            title: title.into(),
            ..Win::default()
        };
        let mut wins = vec![
            win("a", 900, "zsh"),
            win("b", 900, "claude"),
            win("c", 1, "desktop"),
        ];
        let chain = [950, 901, 900];
        let best = |wins: &[Win], before: &[Win], caption| pick(wins, before, &chain, caption);
        assert_eq!(best(&wins, &[], Some("claude")).as_deref(), Some("b"));
        assert_eq!(best(&wins, &[], None).as_deref(), Some("a"));
        assert_eq!(pick(&wins, &[], &[42], None), None);
        // Nothing changed: the one that asked before (a bell), else the one in front.
        wins[1].focused = true;
        let before = wins.clone();
        assert_eq!(best(&wins, &before, None).as_deref(), Some("b"));
        wins[0].urgent = true;
        let before = wins.clone();
        assert_eq!(best(&wins, &before, None).as_deref(), Some("a"));
        // Its terminal switched tabs in the one behind: it asks, or says so in its title.
        wins[0].urgent = false;
        wins[1].urgent = true;
        wins[1].focused = false;
        wins[0].focused = true;
        let before = vec![wins[0].clone(), win("b", 900, "claude"), wins[2].clone()];
        assert_eq!(best(&wins, &before, None).as_deref(), Some("b"));
        wins[1].urgent = false;
        wins[1].title = "codex".into();
        assert_eq!(best(&wins, &before, None).as_deref(), Some("b"));
    }

    #[test]
    fn sockets_left_in_the_runtime_folder_name_the_desktop() {
        let d = std::env::temp_dir().join(format!("at-wm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let inst = d.join("hypr/abc_123");
        std::fs::create_dir_all(&inst).unwrap();
        assert_eq!(hyprland_instance(&d.join("hypr")), None);
        std::fs::write(inst.join(".socket.sock"), "").unwrap();
        std::fs::write(inst.join(".socket2.sock"), "").unwrap();
        assert_eq!(hyprland_instance(&d.join("hypr")), Some(inst));
        let me = std::process::id();
        std::fs::write(d.join(format!("sway-ipc.1000.{me}.sock")), "").unwrap();
        assert_eq!(
            sway_socket(&d),
            Some(d.join(format!("sway-ipc.1000.{me}.sock")))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_compositor_that_came_up_late_is_found_by_its_source() {
        let d = std::env::temp_dir().join(format!("at-wm-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (none_h, none_s) = (PathBuf::new(), PathBuf::new());
        assert_eq!(hyprland_now(&none_h, &d), none_h);
        assert_eq!(sway_now(&none_s, &d), none_s);
        let inst = d.join("hypr/abc_1");
        std::fs::create_dir_all(&inst).unwrap();
        std::fs::write(inst.join(".socket.sock"), "").unwrap();
        std::fs::write(inst.join(".socket2.sock"), "").unwrap();
        let sway = d.join(format!("sway-ipc.1000.{}.sock", std::process::id()));
        std::fs::write(&sway, "").unwrap();
        assert_eq!(hyprland_now(&none_h, &d), inst);
        assert_eq!(hyprland_now(Path::new("/gone/hypr/x"), &d), inst);
        assert_eq!(hyprland_now(&inst, &d), inst);
        assert_eq!(sway_now(&none_s, &d), sway);
        assert_eq!(sway_now(Path::new("/gone/sway.sock"), &d), sway);
        assert_eq!(sway_now(&sway, &d), sway);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_socket_a_crashed_compositor_left_is_passed_over() {
        use std::os::unix::net::UnixListener;
        let d = std::env::temp_dir().join(format!("at-wm-dead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // A socket file that nobody listens on any more, as a crash leaves it.
        let dead = |p: &Path| drop(UnixListener::bind(p).unwrap());
        let me = std::process::id();
        let old = d.join("hypr/old");
        std::fs::create_dir_all(&old).unwrap();
        dead(&old.join(".socket.sock"));
        dead(&old.join(".socket2.sock"));
        std::fs::write(old.join("hyprland.lock"), "999999999\nwayland-1\n").unwrap();
        let new = d.join("hypr/new");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join(".socket.sock"), "").unwrap();
        std::fs::write(new.join(".socket2.sock"), "").unwrap();
        std::fs::write(new.join("hyprland.lock"), format!("{me}\nwayland-1\n")).unwrap();
        assert_eq!(hyprland_instance(&d.join("hypr")), Some(new.clone()));
        assert_eq!(hyprland_now(&old, &d), new);
        let old_sway = d.join("sway-ipc.1000.999999999.sock");
        dead(&old_sway);
        let new_sway = d.join(format!("sway-ipc.1000.{me}.sock"));
        std::fs::write(&new_sway, "").unwrap();
        assert!(old_sway.exists() && !listening(&old_sway));
        assert_eq!(sway_now(&old_sway, &d), new_sway);
        // One that a compositor listens on is kept.
        let live = d.join("live.sock");
        let _l = UnixListener::bind(&live).unwrap();
        assert!(listening(&live));
        assert_eq!(sway_now(&live, &d), live);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_connection_that_held_a_while_starts_the_backoff_over() {
        let s = Duration::from_secs;
        assert_eq!(retry_wait(s(30), s(2)), s(30));
        assert_eq!(retry_wait(s(30), s(59)), s(30));
        assert_eq!(retry_wait(s(30), s(3600)), s(1));
        assert_eq!(retry_wait(s(0), s(0)), s(1));
    }

    #[test]
    fn niri_s_socket_is_the_one_of_a_niri_that_still_runs() {
        let d = std::env::temp_dir().join(format!("at-niri-wm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // A socket left by a niri that has ended, and names that are not niri's sockets.
        std::fs::write(d.join("niri.wayland-1.999999999.sock"), "").unwrap();
        std::fs::write(d.join("niri.wayland-1.abc.sock"), "").unwrap();
        std::fs::write(d.join("niri.wayland-1..sock"), "").unwrap();
        std::fs::write(d.join("sway-ipc.1000.1.sock"), "").unwrap();
        assert_eq!(niri_socket(&d), None);
        let me = std::process::id();
        let live = d.join(format!("niri.wayland-2.{me}.sock"));
        std::fs::write(&live, "").unwrap();
        assert_eq!(niri_socket(&d), Some(live));
        let _ = std::fs::remove_dir_all(&d);
    }
}
