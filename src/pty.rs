//! PTY management: one fish process per pane. The pane master fds live in the
//! UI thread's epoll (see main.rs): output is read and fed to the terminal
//! parser inline, with no poller thread and no eventfd round-trips on the
//! input -> echo path. fish is exec'd attached to its own controlling terminal
//! (setsid + TIOCSCTTY) with no `-c` command, so it starts in interactive
//! mode. Exited shells are reaped through SIGCHLD (signalfd in main).

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;

pub struct Pty {
    pub fd: RawFd,
    pub pid: libc::pid_t,
}

impl Drop for Pty {
    fn drop(&mut self) {
        // HUP makes fish exit; closing the master releases the slave. The exit
        // itself is reaped by the main loop (signalfd, or the kill list for a
        // shell that ignores the hangup), so no reaper thread is needed here.
        unsafe {
            libc::kill(self.pid, libc::SIGHUP);
            libc::kill(self.pid, libc::SIGCONT);
            libc::close(self.fd);
        }
    }
}

pub fn write_all(fd: RawFd, mut b: &[u8]) {
    while !b.is_empty() {
        let n = unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
        if n < 0 {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                // the pty buffer is full (a large paste can outfill it): wait
                // for room instead of dropping the rest of the input
                Some(libc::EAGAIN) => {
                    let mut pf = [libc::pollfd { fd, events: libc::POLLOUT, revents: 0 }];
                    unsafe { libc::poll(pf.as_mut_ptr(), 1, -1) };
                }
                _ => return,
            }
        } else {
            b = &b[n as usize..];
        }
    }
}

/// Spawn fish (or a fallback shell) as an interactive shell on a fresh PTY.
pub fn spawn(cols: usize, rows: usize) -> io::Result<Pty> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // without CLOEXEC every new shell would hold the other panes' PTYs open
    unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
        // the UI thread drains the master with read-until-EAGAIN
        libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK);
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
            // the shell must not inherit ignored or blocked signals (this
            // also clears the SIGCHLD mask of the signalfd setup in main)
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

/// Open a URL with the desktop's handler (xdg-open), fully detached: the
/// child gets its own session, /dev/null for stdio and default signals, and
/// its exit is reaped by the main loop like a pane shell. The caller only
/// passes http/https/ftp links, so no other scheme's handler can run.
pub fn open_url(url: &str) {
    let Ok(url) = CString::new(url) else { return };
    let open = CString::new("xdg-open").unwrap();
    let null = CString::new("/dev/null").unwrap();
    let argv = [open.as_ptr(), url.as_ptr(), std::ptr::null()];
    unsafe {
        match libc::fork() {
            0 => {
                libc::setsid();
                for sig in 1..32 {
                    libc::signal(sig, libc::SIG_DFL);
                }
                let mut mask: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut mask);
                libc::sigprocmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
                let fd = libc::open(null.as_ptr(), libc::O_WRONLY);
                if fd >= 0 {
                    libc::dup2(fd, 0);
                    libc::dup2(fd, 1);
                    libc::dup2(fd, 2);
                    if fd > 2 {
                        libc::close(fd);
                    }
                }
                libc::execvp(open.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
            -1 => {} // fork failed: the link just does not open
            _ => {}   // the exit is reaped through the signalfd, like a shell
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// Poll and read once; Some(n) is a read result (n <= 0 included).
    fn poll_read(fd: RawFd, ms: i32) -> Option<i32> {
        let mut pf = [libc::pollfd { fd, events: libc::POLLIN, revents: 0 }];
        if unsafe { libc::poll(pf.as_mut_ptr(), 1, ms) } <= 0 {
            return None;
        }
        let mut buf = [0u8; 256];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        Some(n as i32)
    }

    /// Data keeps draining until EOF: 0, or EIO on the pty master once the
    /// slave side is gone (Linux reports EIO rather than a clean 0).
    fn eof_within(fd: RawFd, ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            if let Some(n) = poll_read(fd, 100) {
                if n > 0 {
                    continue;
                }
                let eagain = n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN);
                if !eagain {
                    return true; // 0 = EOF, other errors = the slave side is gone
                }
            }
        }
        false
    }

    #[test]
    fn spawn_shell_interactive() {
        // The child must be predictable: execvp("fish") picks up whatever
        // fish is installed on the host, and not every local fish exits on
        // input that was written before the shell started reading (a fish
        // built without its /usr/share/fish assets, for one, repaints its
        // prompt forever). Hide fish from the PATH search so the fallback
        // chain ends at /bin/sh, whose exit behaviour is guaranteed.
        let hidden = std::env::temp_dir().join(format!("ronsole-empty-path-{}", std::process::id()));
        std::fs::create_dir_all(&hidden).expect("temp dir");
        let (old_path, old_shell) = (
            std::env::var("PATH").unwrap_or_default(),
            std::env::var("SHELL").unwrap_or_default(),
        );
        unsafe {
            std::env::set_var("SHELL", "/bin/sh");
            std::env::set_var("PATH", &hidden);
        }
        let pty = spawn(20, 5).expect("openpty/fork");
        unsafe {
            // the child took its own copy of the environment at fork
            std::env::set_var("PATH", old_path);
            std::env::set_var("SHELL", old_shell);
        }
        std::fs::remove_dir_all(&hidden).ok();

        assert!(pty.pid > 0);
        // child must still be alive
        assert_eq!(unsafe { libc::kill(pty.pid, 0) }, 0, "shell died immediately");
        // write `exit\n` and expect EOF once the shell quits
        write_all(pty.fd, b"\nexit\n");
        assert!(eof_within(pty.fd, 5000), "shell did not exit after `exit`");
        // the app reaps through the signalfd; tests reap synchronously
        let pid = pty.pid;
        drop(pty);
        unsafe {
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
    }

    /// When a real fish is on PATH it becomes the child, as in production.
    /// This does not depend on fish reading piped input: only on it starting
    /// (output arrives) and dying when HUPed, which is exactly how the app
    /// reaps a pane whose shell exits.
    #[test]
    fn fish_start_and_hangup_when_present() {
        let found = Command::new("sh")
            .arg("-c")
            .arg("command -v fish >/dev/null 2>&1")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !found {
            return; // nothing to exercise without a fish
        }
        let pty = spawn(20, 5).expect("openpty/fork");
        assert!(pty.pid > 0);
        // a prompt or a greeting within a second: the shell started
        assert!(poll_read(pty.fd, 1000).is_some_and(|n| n > 0), "fish produced no output");
        // keep reading the master past Pty::drop (which SIGHUPs and closes)
        let dup = unsafe { libc::dup(pty.fd) };
        let pid = pty.pid;
        drop(pty);
        assert!(eof_within(dup, 3000), "fish ignored SIGHUP");
        unsafe {
            libc::close(dup);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
    }
}
