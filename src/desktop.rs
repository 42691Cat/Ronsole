//! Desktop integration for the portable binary. The executable carries its
//! whole installation with it: on first run it writes its own launcher, icon
//! and an uninstall script into the user's XDG directories, so dropping the
//! binary anywhere on any Linux Wayland distro is enough to make it show up
//! in the applications menu. Everything lives under $XDG_DATA_HOME (default
//! ~/.local/share): no root, no package manager, no extra dependencies.
//!
//! The check is not "does the entry exist" but "does the entry launch *this*
//! file": a portable binary that was moved rewrites the launcher (and the
//! uninstaller, which embeds the old path) on its next start, while a normal
//! run finds everything in place and touches nothing — menus dislike files
//! whose mtime changes for no reason.

use std::{
    env, fs, io,
    ffi::CString,
    io::Read as _,
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::PermissionsExt},
    },
    path::{Path, PathBuf},
};

const DESKTOP_FILE: &str = "ronsole.desktop";
const ICON_FILE: &str = "ronsole.svg";

/// Run at startup, before anything that could fail: a missing HOME or an
/// unwritable data dir only means "no menu entry", never "no terminal".
pub fn integrate() {
    if let Err(e) = try_integrate() {
        eprintln!("[ronsole] desktop integration skipped: {e}");
    }
}

/// Returns Ok(true) when the integration was (re)written, Ok(false) when it
/// was already in place for this exact binary.
fn try_integrate() -> io::Result<bool> {
    // /proc/self/exe: the real file even when started through a symlink or a
    // PATH lookup, which is what the menu entry must point at
    let exe = env::current_exe()?;
    let Some(exe) = exe.to_str().map(str::to_owned) else {
        return Ok(false); // a non-UTF-8 path cannot go into a desktop file
    };
    let home = env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("no HOME"))?;
    let data = env::var_os("XDG_DATA_HOME")
        .filter(|d| Path::new(&d).is_absolute()) // the spec: relative ones are ignored
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let apps = data.join("applications");
    let icon = data.join("icons/hicolor/scalable/apps").join(ICON_FILE);
    let uninstall = documents_dir(&home).join(UNINSTALL_FILE);

    if is_integrated(&apps, &icon, &uninstall, &exe) {
        return Ok(false);
    }
    fs::create_dir_all(&apps)?;
    fs::create_dir_all(icon.parent().unwrap_or(Path::new(".")))?;
    if !icon.exists() {
        fs::write(&icon, ICON_SVG)?;
    }
    fs::write(apps.join(DESKTOP_FILE), desktop_entry(&exe))?;
    fs::write(&uninstall, uninstall_script(&exe))?;
    // executable, so "run in terminal" and double clicks both work
    fs::set_permissions(&uninstall, fs::Permissions::from_mode(0o755))?;
    refresh_menus(&apps); // best effort, in the background
    Ok(true)
}

/// The integration is current when the launcher launches this exact file, the
/// icon is there and the uninstaller still exists. Anything else (no entry,
/// an entry for an older location of the binary, a deleted uninstaller)
/// means it is rewritten.
fn is_integrated(apps: &Path, icon: &Path, uninstall: &Path, exe: &str) -> bool {
    icon.exists()
        && uninstall.is_file()
        && fs::read_to_string(apps.join(DESKTOP_FILE))
            .is_ok_and(|d| d.contains(&format!("Exec={}\n", exec_escape(exe))))
}

/// Escape a path for the Exec key. The Desktop Entry Spec reserves $ ` \ ",
/// and quoting keeps spaces (a binary dropped into "~/My Tools/") intact.
fn exec_escape(p: &str) -> String {
    let mut s = String::with_capacity(p.len() + 2);
    s.push('"');
    for c in p.chars() {
        if matches!(c, '$' | '`' | '\\' | '"') {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('"');
    s
}

/// Single-quote a string for the uninstall script's shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn desktop_entry(exe: &str) -> String {
    let q = exec_escape(exe);
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Ronsole\n\
         GenericName=Terminal\n\
         Comment=Lightweight Wayland terminal emulator\n\
         Exec={q}\n\
         TryExec={exe}\n\
         Icon=ronsole\n\
         Terminal=false\n\
         Categories=System;TerminalEmulator;\n\
         Keywords=terminal;console;shell;wayland;\n\
         StartupWMClass=ronsole\n\
         StartupNotify=true\n"
    )
}

/// The menu icon: the app's own look — the accent tab bar over a dark
/// terminal and a cyan prompt — as SVG, so it scales and no icon theme
/// machinery is needed beyond the standard hicolor dir.
const ICON_SVG: &str = concat!(
    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"48\" height=\"48\" viewBox=\"0 0 48 48\">\n",
    "  <rect width=\"48\" height=\"48\" rx=\"9\" fill=\"#26262e\"/>\n",
    "  <path d=\"M0 9a9 9 0 0 1 9-9h30a9 9 0 0 1 9 9v3H0Z\" fill=\"#1e697d\"/>\n",
    "  <path d=\"M12 20l8 7-8 7\" fill=\"none\" stroke=\"#f0f0f5\" stroke-width=\"3\"",
    " stroke-linecap=\"round\" stroke-linejoin=\"round\"/>\n",
    "  <path d=\"M25 34h9\" stroke=\"#55ffff\" stroke-width=\"3\" stroke-linecap=\"round\"/>\n",
    "</svg>\n"
);

const UNINSTALL_FILE: &str = "ronsole-uninstall.sh";

/// The user's documents directory: `xdg-user-dir` when it is installed (it
/// knows the localized name — "Dokumente", "Documentos", ...), else
/// ~/Documents, else the home directory itself. Never fails: the uninstaller
/// just lands somewhere else.
fn documents_dir(home: &Path) -> PathBuf {
    if let Some(d) = xdg_user_dir("DOCUMENTS").filter(|d| d.is_dir()) {
        return d;
    }
    let docs = home.join("Documents");
    if docs.is_dir() { docs } else { home.to_path_buf() }
}

/// Run `xdg-user-dir <what>` and capture its one-line answer. fork + pipe +
/// execvp, the same raw-libc pattern as pty::spawn: everything the child
/// needs is prepared before the fork, and between fork and exec only
/// async-signal-safe calls run. None when the tool is missing or fails.
fn xdg_user_dir(what: &str) -> Option<PathBuf> {
    let cmd = CString::new("xdg-user-dir").ok()?;
    let arg = CString::new(what).ok()?;
    let argv = [cmd.as_ptr(), arg.as_ptr(), std::ptr::null()];
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => {
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            None
        }
        0 => unsafe {
            libc::close(fds[0]);
            libc::dup2(fds[1], 1);
            if fds[1] > 2 {
                libc::close(fds[1]);
            }
            libc::execvp(cmd.as_ptr(), argv.as_ptr());
            libc::_exit(127); // no xdg-user-dir: not an error, just a fallback
        }
        _ => {
            unsafe {
                libc::close(fds[1]);
            }
            let mut out = Vec::new();
            let ok;
            {
                // the fd is closed however read() ends
                let mut f = unsafe { fs::File::from(OwnedFd::from_raw_fd(fds[0])) };
                let mut buf = [0u8; 512];
                loop {
                    match f.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            out.extend_from_slice(&buf[..n]);
                            if out.len() > 4096 {
                                break; // a path cannot be this long
                            }
                        }
                    }
                }
                let mut st: libc::c_int = 0;
                ok = out.len() < 4096 && unsafe { libc::waitpid(pid, (&raw mut st).cast(), 0) == pid };
            }
            let s = String::from_utf8(out).ok()?;
            (ok && !s.trim().is_empty()).then(|| PathBuf::from(s.trim()))
        }
    }
}

/// Refresh the applications database in the background, exactly like
/// pty::open_url: fork, own session, stdio to /dev/null, exit reaped by the
/// main loop's SIGCHLD handling. A distro without update-desktop-database
/// (GNOME and KDE watch the directory with inotify anyway) only gets a child
/// that exits 127, unnoticed.
fn refresh_menus(apps: &Path) {
    let Ok(dir) = CString::new(apps.as_os_str().as_bytes()) else { return };
    let Ok(cmd) = CString::new("update-desktop-database") else { return };
    let Ok(null) = CString::new("/dev/null") else { return };
    let argv = [cmd.as_ptr(), dir.as_ptr(), std::ptr::null()];
    unsafe {
        match libc::fork() {
            0 => {
                libc::setsid();
                let fd = libc::open(null.as_ptr(), libc::O_WRONLY);
                if fd >= 0 {
                    libc::dup2(fd, 0);
                    libc::dup2(fd, 1);
                    libc::dup2(fd, 2);
                    if fd > 2 {
                        libc::close(fd);
                    }
                }
                libc::execvp(cmd.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
            -1 => {} // fork failed: the menu updates on next login at worst
            _ => {}
        }
    }
}

fn uninstall_script(exe: &str) -> String {
    let qexe = shell_quote(exe);
    format!(
        "#!/bin/sh\n\
         # Ronsole uninstaller, written by the program itself when it integrated\n\
         # into the desktop. Removes the menu entry, the icon and, on request,\n\
         # the program. Safe to re-run.\n\
         \n\
         DATA=\"${{XDG_DATA_HOME:-$HOME/.local/share}}\"\n\
         rm -f \"$DATA/applications/{DESKTOP_FILE}\"\n\
         rm -f \"$DATA/icons/hicolor/scalable/apps/{ICON_FILE}\"\n\
         # the icon dirs are ours alone when they are empty now\n\
         rmdir \"$DATA/icons/hicolor/scalable/apps\" \\\n\
               \"$DATA/icons/hicolor/scalable\" \\\n\
               \"$DATA/icons/hicolor\" \\\n\
               \"$DATA/icons\" 2>/dev/null\n\
         command -v update-desktop-database >/dev/null 2>&1 \\\n\
             && update-desktop-database \"$DATA/applications\"\n\
         \n\
         EXE={qexe}\n\
         if [ -f \"$EXE\" ]; then\n\
             if [ -t 0 ]; then\n\
                 printf 'Also remove the program itself (%s)? [y/N] ' \"$EXE\"\n\
                 read -r answer\n\
                 case \"$answer\" in\n\
                     y|Y) rm -f \"$EXE\" && echo \"removed $EXE\" ;;\n\
                     *)   echo \"kept $EXE\" ;;\n\
                 esac\n\
             else\n\
                 echo \"Run me in a terminal to also remove the program itself:\"\n\
                 echo \"  sh \"$0\n\
             fi\n\
         fi\n\
         echo \"Ronsole removed from the desktop.\"\n\
         rm -f -- \"$0\" 2>/dev/null\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_paths_survive_spaces_and_reserved_characters() {
        assert_eq!(exec_escape("/usr/bin/ronsole"), "\"/usr/bin/ronsole\"");
        // the four reserved characters are backslashed, spaces are not
        assert_eq!(exec_escape("/opt/my apps/ron`$ole\"x"), "\"/opt/my apps/ron\\`\\$ole\\\"x\"");
    }

    #[test]
    fn shell_quoting_is_safe_for_any_path() {
        assert_eq!(shell_quote("/opt/ronsole"), "'/opt/ronsole'");
        assert_eq!(shell_quote("/it's ronsole"), "'/it'\\''s ronsole'");
    }

    #[test]
    fn desktop_entry_has_the_essentials() {
        let d = desktop_entry("/usr/local/bin/ronsole");
        assert!(d.starts_with("[Desktop Entry]\n"));
        assert!(d.contains("Type=Application\n"));
        assert!(d.contains("Exec=\"/usr/local/bin/ronsole\"\n"));
        assert!(d.contains("TryExec=/usr/local/bin/ronsole\n"));
        assert!(d.contains("Icon=ronsole\n"));
        assert!(d.contains("Terminal=false\n"));
        assert!(d.contains("Categories=System;TerminalEmulator;\n"));
        assert!(d.contains("StartupWMClass=ronsole\n"));
    }

    #[test]
    fn uninstall_script_quotes_the_binary_and_cleans_everything() {
        let s = uninstall_script("/opt/ron sole");
        assert!(s.starts_with("#!/bin/sh\n"));
        assert!(s.contains("rm -f \"$DATA/applications/ronsole.desktop\""));
        assert!(s.contains("rm -f \"$DATA/icons/hicolor/scalable/apps/ronsole.svg\""));
        assert!(s.contains("EXE='/opt/ron sole'\n"));
        // never a bare unquoted binary path
        assert!(!s.contains("EXE=/opt/ron sole"));
    }

    #[test]
    fn integration_installs_once_and_follows_a_moved_binary() {
        // a throwaway home; xdg-user-dir is absent under cargo test, so the
        // uninstaller lands in the home itself (no Documents dir there)
        let tmp = env::temp_dir().join(format!("ronsole-desktop-{}", std::process::id()));
        fs::create_dir_all(&tmp).expect("temp dir");
        unsafe {
            env::set_var("XDG_DATA_HOME", &tmp);
            env::set_var("HOME", &tmp);
        }
        let (apps, icon) = (tmp.join("applications"), tmp.join("icons/hicolor/scalable/apps/ronsole.svg"));
        let uninstall = tmp.join(UNINSTALL_FILE); // no Documents dir in the fake home
        assert!(!is_integrated(&apps, &icon, &uninstall, "/nowhere/ronsole"));
        assert!(try_integrate().expect("first run installs"));
        // the launcher points at the running (test) binary and the icon exists
        let exe = env::current_exe().expect("exe");
        assert!(is_integrated(&apps, &icon, &uninstall, exe.to_str().expect("utf-8")));
        assert!(uninstall.is_file());
        // the second run is a no-op, a moved binary is repaired
        assert!(!try_integrate().expect("second run is a no-op"));
        assert!(!is_integrated(&apps, &icon, &uninstall, "/somewhere/else/ronsole"));
        // a deleted uninstaller is rewritten on the next start
        fs::remove_file(&uninstall).expect("delete uninstaller");
        assert!(try_integrate().expect("third run heals the uninstaller"));
        assert!(uninstall.is_file());
        fs::remove_dir_all(&tmp).ok();
    }
}
