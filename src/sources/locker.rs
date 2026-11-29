//! Lock screens that tell nobody: hyprlock, swaylock and the like lock the screen through the
//! compositor (ext-session-lock) without logind's LockedHint or the ScreenSaver signal. On the
//! desktops that use them a running one is the lock: it is looked for in the process table the
//! tracker reads anyway, and its end is told by a pidfd, the moment you unlock.

use crate::daemon::Event;
use crate::sources::terminal::procfs::ProcTable;
use anyhow::{Context, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc::UnboundedSender;

/// Lock screens by process name (as /proc shows it, at most 15 characters).
const LOCKERS: [&str; 5] = ["hyprlock", "swaylock", "gtklock", "waylock", "nwg-lock"];

pub fn is_locker(comm: &str) -> bool {
    LOCKERS.contains(&comm)
}

/// A running lock screen among your processes: its pid and name.
pub fn find(procs: &ProcTable) -> Option<(u32, String)> {
    procs
        .procs
        .iter()
        .find(|s| is_locker(&s.comm))
        .map(|s| (s.pid, s.comm.clone()))
}

/// Sends LockerGone(pid) once the process ends (an error: it is gone already, or can't be
/// watched).
pub fn watch(pid: u32, tx: UnboundedSender<Event>) -> Result<()> {
    // SAFETY: pidfd_open returns a new descriptor or -1.
    let fd =
        unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, libc::O_NONBLOCK) } as i32;
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("pidfd_open");
    }
    // SAFETY: fd is the new descriptor; taken over here so every return below closes it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // Already ended (a lock screen that exited but isn't reaped yet still shows in /proc): not a
    // lock, or the screen would flicker locked for a moment.
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: polls one valid descriptor without waiting.
    if unsafe { libc::poll(&mut p, 1, 0) } != 0 {
        anyhow::bail!("it has ended already");
    }
    // SAFETY: the OwnedFd lives inside the AsyncFd and is neither replaced nor closed while
    // registered.
    let fd = unsafe { AsyncFd::register(fd) }.context("watching the lock screen")?;
    tokio::spawn(async move {
        // A pidfd turns readable when its process ends; an error means the same for us.
        let _ = fd.readable().await;
        let _ = tx.send(Event::LockerGone(pid));
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::terminal::procfs::Stat;

    fn stat(pid: u32, comm: &str) -> Stat {
        Stat {
            pid,
            comm: comm.into(),
            ppid: 1,
            tty_nr: 0,
            tpgid: -1,
            utime: 0,
            stime: 0,
            cutime: 0,
            cstime: 0,
            start: 0,
        }
    }

    #[test]
    fn finds_a_lock_screen_by_name() {
        let t = ProcTable::from_procs(vec![
            stat(10, "zsh"),
            stat(11, "swaylock"),
            stat(12, "foot"),
        ]);
        assert_eq!(find(&t), Some((11, "swaylock".into())));
        let t = ProcTable::from_procs(vec![stat(10, "hyprlockd"), stat(12, "hyprland")]);
        assert_eq!(find(&t), None, "only exact names");
        assert!(is_locker("hyprlock") && is_locker("gtklock") && !is_locker("Hyprland"));
    }

    #[tokio::test]
    async fn tells_when_the_lock_screen_ends() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        watch(child.id(), tx).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("told in time");
        assert!(matches!(ev, Some(Event::LockerGone(p)) if p == child.id()));
        // A process that is gone can't be watched.
        assert!(watch(child.id(), tokio::sync::mpsc::unbounded_channel().0).is_err());
    }

    #[tokio::test]
    async fn a_lock_screen_that_ended_but_is_not_reaped_is_not_a_lock() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        child.kill().unwrap();
        // Not waited for yet: a zombie, still in /proc.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(std::path::Path::new(&format!("/proc/{}", child.id())).exists());
        assert!(watch(child.id(), tokio::sync::mpsc::unbounded_channel().0).is_err());
        child.wait().unwrap();
    }
}
