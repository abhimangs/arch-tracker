//! Lock screens that tell nobody: hyprlock, swaylock and the like lock the screen through the
//! compositor (ext-session-lock) without logind's LockedHint or the ScreenSaver signal. On the
//! desktops that use them a running one is the lock: it is looked for in the process table the
//! tracker reads anyway, and its end is told by a pidfd, the moment you unlock. Its start is told
//! by inotify on the lock screens' own programs: running one opens its file (IN_OPEN, which an
//! exec reports too), so the process table is looked at right then instead of at the next tick.

use crate::daemon::Event;
use crate::sources::terminal::procfs::ProcTable;
use anyhow::{Context, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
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

/// The lock screens' programs found in the usual places and on PATH.
fn programs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = vec!["/usr/bin".into(), "/usr/local/bin".into()];
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            if d.is_absolute() && !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    let mut found: Vec<PathBuf> = Vec::new();
    for d in &dirs {
        for name in LOCKERS {
            // The real file, so a link in two places is watched once.
            if let Ok(p) = std::fs::canonicalize(d.join(name))
                && p.is_file()
                && !found.contains(&p)
            {
                found.push(p);
            }
        }
    }
    found
}

/// Sends LockerStarted shortly after any lock screen program is run (or opened): the tracker then
/// looks for it at once. Nothing runs while none starts. The number of programs watched.
pub fn watch_starts(tx: UnboundedSender<Event>) -> Result<usize> {
    watch_programs(&programs(), tx)
}

fn watch_programs(paths: &[PathBuf], tx: UnboundedSender<Event>) -> Result<usize> {
    if paths.is_empty() {
        return Ok(0);
    }
    // SAFETY: inotify_init1 returns a new descriptor or -1.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("inotify_init1");
    }
    // SAFETY: fd is the new descriptor, owned from here on.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut watched = 0;
    for p in paths {
        if add_watch(&fd, p) {
            watched += 1;
        }
    }
    if watched == 0 {
        return Ok(0);
    }
    // SAFETY: the OwnedFd lives inside the AsyncFd and is neither replaced nor closed while
    // registered.
    let afd = unsafe { AsyncFd::register(fd) }.context("watching the lock screens")?;
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            let Ok(mut ready) = afd.readable().await else {
                return;
            };
            // Drain what is there (one start can report several opens).
            loop {
                // SAFETY: reads into our own buffer from our own descriptor.
                let n = unsafe {
                    libc::read(
                        afd.get_ref().as_raw_fd(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                    )
                };
                if n <= 0 {
                    break;
                }
            }
            ready.clear_ready();
            // The open comes early in exec, before the process takes the program's name: wait a
            // moment so the process table shows it.
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            if tx.send(Event::LockerStarted).is_err() {
                return;
            }
        }
    });
    Ok(watched)
}

fn add_watch(fd: &OwnedFd, p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: adds a watch on a file to our own inotify instance.
    unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), libc::IN_OPEN) >= 0 }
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
            minflt: 0,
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
    async fn running_a_lock_screen_program_is_told_at_once() {
        // A copy of sleep stands in for a lock screen program in a folder of our own.
        let dir = std::env::temp_dir().join(format!("at-locker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let prog = dir.join("swaylock");
        // From PATH: a build sandbox (Nix) has no /usr/bin.
        let sleep = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|d| d.join("sleep"))
            .find(|p| p.is_file())
            .expect("sleep on PATH");
        std::fs::copy(&sleep, &prog).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(watch_programs(std::slice::from_ref(&prog), tx).unwrap(), 1);
        // Tests run in parallel: a process another test forks in the moment the copy is open for
        // writing keeps it open, and running it fails with ETXTBSY until that process execs.
        let mut child = (0..100)
            .find_map(
                |_| match std::process::Command::new(&prog).arg("5").spawn() {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        None
                    }
                    r => Some(r.unwrap()),
                },
            )
            .expect("the copy can be run");
        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("told in time");
        assert!(matches!(ev, Some(Event::LockerStarted)));
        // By then the process has the program's name, so the table finds it.
        let comm = std::fs::read_to_string(format!("/proc/{}/comm", child.id())).unwrap();
        assert_eq!(comm.trim(), "swaylock");
        child.kill().unwrap();
        child.wait().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        // Nothing to watch: nothing runs.
        assert_eq!(
            watch_programs(&[], tokio::sync::mpsc::unbounded_channel().0).unwrap(),
            0
        );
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
