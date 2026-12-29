//! PTY management: one fish process per pane, one poller thread for all of
//! them. fish is exec'd attached to its own controlling terminal (setsid +
//! TIOCSCTTY) with no `-c` command, so it starts in interactive mode.

use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex};

use crate::term::Term;

pub struct Pty {
    pub fd: RawFd,
    pub pid: libc::pid_t,
}

impl Drop for Pty {
    fn drop(&mut self) {
        // HUP makes fish exit; closing the master releases the slave.
        unsafe {
            libc::kill(self.pid, libc::SIGHUP);
            libc::kill(self.pid, libc::SIGCONT);
            libc::close(self.fd);
        }
        let pid = self.pid;
        let _ = std::thread::Builder::new().stack_size(64 * 1024).spawn(move || reap(pid));
    }
}

/// Collect the exit status (no zombies), killing a shell that ignores the hangup.
fn reap(pid: libc::pid_t) {
    for _ in 0..100 {
        if unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } != 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
}

/// State shared between the UI thread and the poller thread.
pub struct Shared {
    pub terms: Mutex<HashMap<u32, Arc<Mutex<Term>>>>,
    pub set: Mutex<Vec<(u32, RawFd)>>,
    pub dead: Mutex<Vec<u32>>,
    /// eventfd the poller listens on (main writes to it after changing `set`)
    pub wake: RawFd,
    /// eventfd main listens on (poller writes it when data arrived)
    pub notify_main: RawFd,
}

pub fn notify(fd: RawFd) {
    let v = 1u64;
    unsafe {
        libc::write(fd, (&raw const v).cast(), 8);
    }
}

pub fn drain(fd: RawFd) {
    let mut v: u64 = 0;
    unsafe {
        libc::read(fd, (&raw mut v).cast(), 8);
    }
}

pub fn write_all(fd: RawFd, mut b: &[u8]) {
    while !b.is_empty() {
        let n = unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
        if n < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return;
        }
        b = &b[n as usize..];
    }
}

/// Spawn fish (or a fallback shell) as an interactive shell on a fresh PTY.
pub fn spawn(cols: usize, rows: usize) -> io::Result<Pty> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // without CLOEXEC every new shell would hold the other panes' PTYs open
    unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    resize(master, cols, rows);

    // Everything the child needs is prepared before fork: the child must not
    // touch Rust allocators between fork and exec.
    let fish = CString::new("fish").unwrap();
    let shell = std::env::var("SHELL").ok().and_then(|s| CString::new(s).ok());
    let sh = CString::new("/bin/sh").unwrap();
    let fish_argv = [fish.as_ptr(), std::ptr::null()];
    let shell_argv = shell.as_ref().map(|c| [c.as_ptr(), std::ptr::null()]);
    let sh_argv = [sh.as_ptr(), std::ptr::null()];

    match unsafe { libc::fork() } {
        -1 => {
            let e = io::Error::last_os_error();
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            Err(e)
        }
        0 => unsafe {
            libc::close(master);
            libc::setsid();
            // the shell must not inherit ignored or blocked signals
            for sig in 1..32 {
                libc::signal(sig, libc::SIG_DFL);
            }
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigprocmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
            libc::ioctl(slave, libc::TIOCSCTTY, 0);
            libc::dup2(slave, 0);
            libc::dup2(slave, 1);
            libc::dup2(slave, 2);
            if slave > 2 {
                libc::close(slave);
            }
            // fish detects the controlling tty itself -> interactive. No argv
            // command, no `-c`: it is launched exactly like from a terminal.
            libc::execvp(fish.as_ptr(), fish_argv.as_ptr());
            if let (Some(c), Some(argv)) = (shell.as_ref(), shell_argv.as_ref()) {
                libc::execvp(c.as_ptr(), argv.as_ptr());
            }
            libc::execvp(sh.as_ptr(), sh_argv.as_ptr());
            libc::_exit(127);
        },
        pid => {
            unsafe {
                libc::close(slave);
            }
            Ok(Pty { fd: master, pid })
        }
    }
}

/// Tell the shell the pane was resized (kernel delivers SIGWINCH).
pub fn resize(fd: RawFd, cols: usize, rows: usize) {
    let ws = libc::winsize {
        ws_row: rows.clamp(1, u16::MAX as usize) as u16,
        ws_col: cols.clamp(1, u16::MAX as usize) as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
    }
}

/// Single background thread: poll()s every pane fd, feeds the terminal
/// parsers, writes parser replies back to the pty and wakes the UI thread.
pub fn start(shared: Arc<Shared>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .name("pty-poller".into())
        .spawn(move || poll_loop(shared))
        .expect("spawn poller")
}

fn poll_loop(shared: Arc<Shared>) {
    let mut buf = [0u8; 16384];
    // reused on every wakeup so that polling does not allocate
    let mut ids: Vec<u32> = Vec::new();
    let mut pfds: Vec<libc::pollfd> = Vec::new();
    let mut dead: Vec<u32> = Vec::new();
    loop {
        ids.clear();
        pfds.clear();
        for &(id, fd) in shared.set.lock().unwrap().iter() {
            ids.push(id);
            pfds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        }
        pfds.push(libc::pollfd { fd: shared.wake, events: libc::POLLIN, revents: 0 });

        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if n <= 0 {
            continue; // EINTR or no fds yet
        }

        if pfds.last().is_some_and(|p| p.revents & libc::POLLIN != 0) {
            drain(shared.wake);
        }

        let mut fed = false;
        for i in 0..ids.len() {
            let (id, fd) = (ids[i], pfds[i].fd);
            let rev = pfds[i].revents;
            if rev == 0 {
                continue;
            }
            if rev & libc::POLLNVAL != 0 {
                dead.push(id);
                continue;
            }
            if rev & libc::POLLIN != 0 {
                // a pane closed during poll() may have had its fd number reused
                if !shared.set.lock().unwrap().iter().any(|p| p.0 == id) {
                    continue;
                }
                let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    dead.push(id);
                    continue;
                }
                let term = shared.terms.lock().unwrap().get(&id).cloned();
                if let Some(t) = term {
                    let resp = {
                        let mut t = t.lock().unwrap();
                        t.feed(&buf[..n as usize]);
                        std::mem::take(&mut t.resp)
                    };
                    if !resp.is_empty() {
                        write_all(fd, &resp);
                    }
                    fed = true;
                }
            } else if rev & (libc::POLLHUP | libc::POLLERR) != 0 {
                dead.push(id);
            }
        }
        if !dead.is_empty() {
            shared.set.lock().unwrap().retain(|(i, _)| !dead.contains(i));
            shared.dead.lock().unwrap().append(&mut dead);
            fed = true;
        }
        if fed {
            notify(shared.notify_main);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_shell_interactive() {
        // deterministic test env: sandboxes have no fish, so use /bin/sh if sandbox.
        // in production fish is found first via execvp("fish") on PATH.
        unsafe { std::env::set_var("SHELL", "/bin/sh") };
        let mut pty = spawn(20, 5).expect("openpty/fork");
        assert!(pty.pid > 0);
        // child must still be alive
        assert_eq!(unsafe { libc::kill(pty.pid, 0) }, 0, "shell died immediately");
        // write `exit\n` and expect EOF once fish quits
        write_all(pty.fd, b"\nexit\n");
        let mut pfds = [libc::pollfd { fd: pty.fd, events: libc::POLLIN, revents: 0 }];
        let mut buf = [0u8; 256];
        let mut got_eof = false;
        for _ in 0..40 {
            let n = unsafe { libc::poll(pfds.as_mut_ptr(), 1, 500) };
            if n <= 0 {
                continue;
            }
            let n = unsafe { libc::read(pty.fd, buf.as_mut_ptr().cast(), buf.len()) };
            // Linux gives EIO (not 0) on the master once the slave side is gone
            if n == 0 || (n < 0 && pfds[0].revents & libc::POLLHUP != 0) {
                got_eof = true;
                break;
            }
        }
        assert!(got_eof, "shell did not exit after `exit`");
        drop(pty);
    }
}
