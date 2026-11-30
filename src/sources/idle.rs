//! Wayland ext-idle-notify-v1. Version 2's input-idle notification ignores inhibitors, so we get
//! raw "no input" gaps; the classic notification respects inhibitors (video, calls), so the
//! difference tells us when something is keeping the session awake. On GNOME, Mutter's idle
//! monitor over D-Bus instead.

use crate::daemon::Event;
use crate::util::now_ms;
use anyhow::{Context, Result};
use tokio::sync::mpsc::UnboundedSender;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};

/// Raw input gaps shorter than this are never recorded; any idle threshold >= this works.
pub const GAP_MS: u32 = 30_000;

#[derive(Clone, Copy, Debug)]
enum Which {
    /// Ignores inhibitors (v2): pure keyboard/mouse inactivity.
    Input,
    /// Respects inhibitors.
    Inhibitable,
}

struct State {
    tx: UnboundedSender<Event>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotifierV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtIdleNotifierV1,
        _: <ExtIdleNotifierV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotificationV1, Which> for State {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        which: &Which,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let idle = match event {
            ext_idle_notification_v1::Event::Idled => true,
            ext_idle_notification_v1::Event::Resumed => false,
            _ => return,
        };
        let input = matches!(which, Which::Input);
        let _ = state.tx.send(Event::Idle {
            input,
            idle,
            at: now_ms(),
        });
    }
}

/// Where idle time comes from.
#[derive(Debug, PartialEq)]
pub enum Backend {
    /// Mutter's idle monitor over D-Bus (GNOME, Wayland or X11).
    Mutter,
    /// ext-idle-notify on the Wayland socket.
    Wayland,
    /// An X11 session without Mutter: there is no idle source for it.
    X11,
}

pub fn backend(gnome: bool, x11: bool) -> Backend {
    if gnome {
        Backend::Mutter
    } else if x11 {
        Backend::X11
    } else {
        Backend::Wayland
    }
}

/// What the status says when the session is X11: said once, nothing retries.
pub const X11_IDLE: &str = "X11 is not supported for idle time (it needs a Wayland session)";

/// Starts the idle source for this session.
pub fn start(backend: Backend, conn: &zbus::Connection, tx: UnboundedSender<Event>) {
    match backend {
        Backend::Mutter => spawn_mutter(conn.clone(), tx),
        Backend::Wayland => spawn(tx),
        Backend::X11 => {
            tracing::warn!("idle detection unavailable: {X11_IDLE}");
            let _ = tx.send(Event::IdleUnavailable(X11_IDLE.into()));
        }
    }
}

/// Runs the Wayland connection on its own thread (blocking dispatch, no polling). After an
/// error it reports IdleUnavailable and reconnects, waiting longer after each failure.
pub fn spawn(tx: UnboundedSender<Event>) {
    let _ = std::thread::Builder::new()
        .name("wayland-idle".into())
        .spawn(move || {
            let mut delay = RETRY_MIN;
            let mut last_err = String::new();
            loop {
                let started = std::time::Instant::now();
                let Err(e) = run(tx.clone());
                let msg = format!("{e:#}");
                if msg != last_err {
                    tracing::warn!("idle detection unavailable: {msg}");
                    last_err = msg.clone();
                }
                if tx.send(Event::IdleUnavailable(msg)).is_err() {
                    return; // daemon stopping
                }
                // A connection that worked for a while starts the backoff over.
                if started.elapsed() > RETRY_MAX {
                    delay = RETRY_MIN;
                }
                std::thread::sleep(delay);
                delay = (delay * 2).min(RETRY_MAX);
            }
        });
}

/// GNOME: Mutter's idle monitor on D-Bus instead (an idle watch, then a watch for the input that
/// ends it). Its idle time counts keyboard and mouse only, like ext-idle-notify v2's input idle.
pub fn spawn_mutter(conn: zbus::Connection, tx: UnboundedSender<Event>) {
    tokio::spawn(async move {
        let mut delay = RETRY_MIN;
        loop {
            let started = std::time::Instant::now();
            let e = match mutter(&conn, &tx).await {
                Ok(()) => return,
                Err(e) => format!("{e:#}"),
            };
            tracing::warn!("idle detection unavailable: {e}");
            if tx.send(Event::IdleUnavailable(e)).is_err() {
                return;
            }
            if started.elapsed() > RETRY_MAX {
                delay = RETRY_MIN;
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(RETRY_MAX);
        }
    });
}

async fn mutter(conn: &zbus::Connection, tx: &UnboundedSender<Event>) -> Result<()> {
    use futures_util::StreamExt;
    let proxy = zbus::Proxy::new(
        conn,
        "org.gnome.Mutter.IdleMonitor",
        "/org/gnome/Mutter/IdleMonitor/Core",
        "org.gnome.Mutter.IdleMonitor",
    )
    .await?;
    let mut fired = proxy.receive_signal("WatchFired").await?;
    let idle_watch: u32 = proxy
        .call("AddIdleWatch", &(GAP_MS as u64,))
        .await
        .context("Mutter's idle monitor (org.gnome.Mutter.IdleMonitor)")?;
    let mut active_watch = 0u32;
    let _ = tx.send(Event::IdleReady { version: 1 });
    tracing::info!("idle from Mutter's idle monitor");
    while let Some(msg) = fired.next().await {
        let (id,): (u32,) = msg.body().deserialize()?;
        let idle = if id == idle_watch {
            // The watch for input fires once: set it again for each idle stretch.
            active_watch = proxy.call("AddUserActiveWatch", &()).await?;
            true
        } else if id == active_watch && id != 0 {
            false
        } else {
            continue;
        };
        if tx
            .send(Event::Idle {
                input: true,
                idle,
                at: now_ms(),
            })
            .is_err()
        {
            return Ok(());
        }
    }
    anyhow::bail!("Mutter's idle monitor went away")
}

const RETRY_MIN: std::time::Duration = std::time::Duration::from_secs(5);
const RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(300);

/// WAYLAND_DISPLAY when the daemon has it, else the compositor's socket in the runtime folder (a
/// unit started before the session exported its variables).
fn connect() -> Result<Connection> {
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty())
        && let Some(path) = wayland_socket(&super::wm::runtime_dir())
        && let Ok(stream) = std::os::unix::net::UnixStream::connect(&path)
    {
        return Ok(Connection::from_socket(stream)?);
    }
    Ok(Connection::connect_to_env()?)
}

/// The Wayland socket ("wayland-<n>", not its ".lock") in `run`: the only one, else the newest.
fn wayland_socket(run: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    std::fs::read_dir(run)
        .ok()?
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.strip_prefix("wayland-")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                && e.file_type().is_ok_and(|t| t.is_socket())
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max()
        .map(|(_, p)| p)
}

fn run(tx: UnboundedSender<Event>) -> Result<std::convert::Infallible> {
    let conn = connect().context("connecting to Wayland (WAYLAND_DISPLAY)")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=9, ()).context("no wl_seat")?;
    let notifier: ExtIdleNotifierV1 = globals
        .bind(&qh, 1..=2, ())
        .context("compositor lacks ext_idle_notifier_v1")?;
    let v = notifier.version();
    if v >= 2 {
        notifier.get_input_idle_notification(GAP_MS, &seat, &qh, Which::Input);
        notifier.get_idle_notification(GAP_MS, &seat, &qh, Which::Inhibitable);
    } else {
        // v1 only: the single notification respects inhibitors; treat it as input idle.
        notifier.get_idle_notification(GAP_MS, &seat, &qh, Which::Input);
    }
    let _ = tx.send(Event::IdleReady { version: v });
    tracing::info!("idle notifier bound (v{v})");
    let mut state = State { tx };
    loop {
        queue.blocking_dispatch(&mut state)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_has_no_idle_source_to_retry_but_gnome_has_mutter() {
        assert_eq!(backend(false, false), Backend::Wayland);
        assert_eq!(backend(false, true), Backend::X11);
        assert_eq!(backend(true, true), Backend::Mutter);
        assert_eq!(backend(true, false), Backend::Mutter);
    }

    #[test]
    fn the_wayland_socket_is_found_without_wayland_display() {
        let d = std::env::temp_dir().join(format!("at-idle-wl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(wayland_socket(&d), None);
        // A lock file and a plain file named like a socket are not sockets.
        std::fs::write(d.join("wayland-0.lock"), "").unwrap();
        std::fs::write(d.join("wayland-1"), "").unwrap();
        assert_eq!(wayland_socket(&d), None);
        let _first = std::os::unix::net::UnixListener::bind(d.join("wayland-0")).unwrap();
        assert_eq!(wayland_socket(&d), Some(d.join("wayland-0")));
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _second = std::os::unix::net::UnixListener::bind(d.join("wayland-2")).unwrap();
        assert_eq!(wayland_socket(&d), Some(d.join("wayland-2")));
        let _ = std::fs::remove_dir_all(&d);
    }
}
