//! Lock screen (org.freedesktop.ScreenSaver + logind LockedHint) and suspend (logind
//! PrepareForSleep, with a delay inhibitor so data is flushed before the machine sleeps).

use crate::daemon::Event;
use anyhow::Result;
use futures_util::StreamExt;
use tokio::sync::{mpsc::UnboundedSender, oneshot};
use zbus::{Connection, MatchRule, MessageStream, OwnedFd, OwnedObjectPath, OwnedVariant};

pub async fn spawn(session: Connection, tx: UnboundedSender<Event>) {
    // Screen saver / lock (session bus): KDE and others speak org.freedesktop.ScreenSaver,
    // gnome-shell org.gnome.ScreenSaver.
    for saver in SAVERS {
        let conn = session.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            if let Err(e) = watch_screensaver(conn, tx, saver).await {
                tracing::warn!("lock-screen signal unavailable: {e:#}");
            }
        });
    }
    // Suspend (system bus).
    tokio::spawn(async move {
        if let Err(e) = watch_sleep(tx).await {
            tracing::warn!("suspend detection unavailable: {e:#}");
        }
    });
}

/// A screen saver service: its bus name (also its interface) and object path.
#[derive(Clone, Copy)]
struct Saver {
    name: &'static str,
    path: &'static str,
}

const SAVERS: [Saver; 2] = [
    Saver {
        name: "org.freedesktop.ScreenSaver",
        path: "/ScreenSaver",
    },
    Saver {
        name: "org.gnome.ScreenSaver",
        path: "/org/gnome/ScreenSaver",
    },
];

fn saver_rule(saver: Saver) -> Result<MatchRule<'static>> {
    Ok(MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(saver.name)
        .member("ActiveChanged")
        .build()?)
}

/// Whether anything owns `name` now. GetActive is only asked of an owner, so that asking never
/// starts a service over D-Bus activation.
async fn has_owner(conn: &Connection, name: &'static str) -> bool {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    match zbus::names::BusName::try_from(name) {
        Ok(n) => dbus.name_has_owner(n).await.unwrap_or(false),
        Err(_) => false,
    }
}

async fn watch_screensaver(
    conn: Connection,
    tx: UnboundedSender<Event>,
    saver: Saver,
) -> Result<()> {
    let mut stream = MessageStream::for_match_rule(saver_rule(saver)?, &conn, None).await?;
    if has_owner(&conn, saver.name).await
        && let Ok(reply) = conn
            .call_method(
                Some(saver.name),
                saver.path,
                Some(saver.name),
                "GetActive",
                &(),
            )
            .await
        && let Ok(active) = reply.body().deserialize::<bool>()
    {
        let _ = tx.send(Event::Locked(active));
    }
    while let Some(msg) = stream.next().await {
        let Ok(msg) = msg else { continue };
        if let Ok(active) = msg.body().deserialize::<bool>() {
            let _ = tx.send(Event::Locked(active));
        }
    }
    Ok(())
}

async fn inhibit(sys: &Connection) -> Option<OwnedFd> {
    let reply = sys
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("sleep", "arch-tracker", "Saving screen-time data", "delay"),
        )
        .await
        .ok()?;
    reply.body().deserialize::<OwnedFd>().ok()
}

async fn watch_sleep(tx: UnboundedSender<Event>) -> Result<()> {
    let sys = crate::util::system_bus().await?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.login1.Manager")
        .member("PrepareForSleep")
        .build()?;
    let mut stream = MessageStream::for_match_rule(rule, &sys, None).await?;
    let mut lock = inhibit(&sys).await;
    while let Some(msg) = stream.next().await {
        let Ok(msg) = msg else { continue };
        let Ok(going) = msg.body().deserialize::<bool>() else {
            continue;
        };
        if going {
            let (done_tx, done_rx) = oneshot::channel();
            let _ = tx.send(Event::Sleep {
                going: true,
                done: Some(done_tx),
            });
            // Give the tracker up to 2 s to flush, then let the system sleep.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), done_rx).await;
            lock = None;
        } else {
            let _ = tx.send(Event::Sleep {
                going: false,
                done: None,
            });
            if lock.is_none() {
                lock = inhibit(&sys).await;
            }
        }
    }
    drop(lock);
    Ok(())
}

/// logind's LockedHint for this user's graphical session (backup for the ScreenSaver signal).
/// The session's object path is looked up once and cached: one round trip per call after that.
#[derive(Default)]
pub struct LockedHint {
    session: Option<OwnedObjectPath>,
}

impl LockedHint {
    pub async fn get(&mut self, sys: &Connection) -> Option<bool> {
        if self.session.is_none() {
            self.session = session_path(sys).await;
        }
        let path = self.session.as_ref()?;
        let hint = sys
            .call_method(
                Some("org.freedesktop.login1"),
                path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.login1.Session", "LockedHint"),
            )
            .await;
        let hint = match hint {
            Ok(h) => h,
            Err(_) => {
                // The session may be gone (new login): look it up again next time.
                self.session = None;
                return None;
            }
        };
        let v: OwnedVariant = hint.body().deserialize().ok()?;
        bool::try_from(v).ok()
    }
}

/// Object path of this user's graphical (display) session.
async fn session_path(sys: &Connection) -> Option<OwnedObjectPath> {
    let uid = unsafe { libc::getuid() };
    let user = sys
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "GetUser",
            &(uid,),
        )
        .await
        .ok()?;
    let user_path: OwnedObjectPath = user.body().deserialize().ok()?;
    let display = sys
        .call_method(
            Some("org.freedesktop.login1"),
            user_path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.User", "Display"),
        )
        .await
        .ok()?;
    let v: OwnedVariant = display.body().deserialize().ok()?;
    let (_, session_path): (String, OwnedObjectPath) = v.try_into().ok()?;
    (session_path.as_str() != "/").then_some(session_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_screen_savers_are_listened_to_with_their_own_interface() {
        let names: Vec<&str> = SAVERS.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            ["org.freedesktop.ScreenSaver", "org.gnome.ScreenSaver"]
        );
        let gnome = SAVERS.iter().find(|s| s.name == "org.gnome.ScreenSaver");
        assert_eq!(gnome.map(|s| s.path), Some("/org/gnome/ScreenSaver"));
        let rule = saver_rule(SAVERS[1]).unwrap().to_string();
        assert!(rule.contains("interface='org.gnome.ScreenSaver'"), "{rule}");
        assert!(rule.contains("member='ActiveChanged'"), "{rule}");
    }
}
