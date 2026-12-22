//! Tells when processes end: a pidfd for each, all behind one epoll descriptor, so that waiting
//! costs the same for twenty sessions as for one.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub struct Ends {
    epoll: Option<OwnedFd>,
    fds: HashMap<u32, OwnedFd>,
}

impl Ends {
    pub fn new() -> Ends {
        // SAFETY: epoll_create1 returns a new descriptor or -1.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        Ends {
            // SAFETY: a new descriptor nobody else owns.
            epoll: (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) }),
            fds: HashMap::new(),
        }
    }

    /// Readable while a process that ended hasn't been forgotten (-1: nothing to wait for).
    pub fn fd(&self) -> RawFd {
        self.epoll.as_ref().map_or(-1, |e| e.as_raw_fd())
    }

    /// Hears of `pid`'s end from now on. False: it is over already.
    pub fn watch(&mut self, pid: u32) -> bool {
        let Some(epoll) = &self.epoll else {
            return true;
        };
        if self.fds.contains_key(&pid) {
            return true;
        }
        // SAFETY: pidfd_open returns a new descriptor (closed on exec) or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0) } as i32;
        if fd < 0 {
            return std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
        }
        // SAFETY: a new descriptor nobody else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: pid as u64,
        };
        // SAFETY: both descriptors are open and `ev` lives through the call.
        unsafe {
            libc::epoll_ctl(
                epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                fd.as_raw_fd(),
                &mut ev,
            )
        };
        self.fds.insert(pid, fd);
        true
    }

    /// The processes that ended (again each time, until forgotten).
    pub fn ended(&self) -> Vec<u32> {
        let Some(epoll) = &self.epoll else {
            return vec![];
        };
        let mut evs = [libc::epoll_event { events: 0, u64: 0 }; 16];
        // SAFETY: `evs` has room for as many events as it is said to.
        let n = unsafe {
            libc::epoll_wait(
                epoll.as_raw_fd(),
                evs.as_mut_ptr(),
                evs.len() as libc::c_int,
                0,
            )
        };
        evs[..n.max(0) as usize]
            .iter()
            .map(|e| e.u64 as u32)
            .collect()
    }

    pub fn forget(&mut self, pid: u32) {
        if let (Some(fd), Some(epoll)) = (self.fds.remove(&pid), &self.epoll) {
            // SAFETY: both descriptors are open (a null event is allowed when removing).
            unsafe {
                libc::epoll_ctl(
                    epoll.as_raw_fd(),
                    libc::EPOLL_CTL_DEL,
                    fd.as_raw_fd(),
                    std::ptr::null_mut(),
                )
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(e: &Ends, ms: i32) -> bool {
        let mut p = libc::pollfd {
            fd: e.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut p, 1, ms) == 1 }
    }

    #[test]
    fn hears_of_each_end_until_it_is_forgotten() {
        let mut ends = Ends::new();
        let mut kids: Vec<_> = (0..20)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .unwrap()
            })
            .collect();
        for k in &kids {
            assert!(ends.watch(k.id()));
            assert!(ends.watch(k.id()));
        }
        assert!(!wait(&ends, 0));
        let (a, b) = (kids[3].id(), kids[17].id());
        for k in [3, 17] {
            kids[k].kill().unwrap();
            kids[k].wait().unwrap();
        }
        assert!(wait(&ends, 5000));
        let mut over = ends.ended();
        over.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(over, want);
        ends.forget(a);
        assert_eq!(ends.ended(), [b]);
        ends.forget(b);
        assert!(!wait(&ends, 0));
        // Over before it was watched.
        assert!(!ends.watch(a));
        for mut k in kids {
            let _ = k.kill();
            let _ = k.wait();
        }
        // More than one round's worth at once: the rest come with the next.
        assert_eq!(ends.ended().len(), 16);
    }
}
