//! Ronsole a lightweight Wayland terminal emulator with tabs focused on efficiency
//! raw libc + wayland-client, shm frame buffers, software-rendered
//! bitmap font, bounded scrollback, tabs, resizable splits, right-click menu.
//! One thread (main): the Wayland event loop, the pty reads, the key repeat
//! timer and SIGCHLD reaping all live on one epoll (see pty.rs / term.rs).

mod desktop;
mod font;
mod pty;
mod term;

use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fs::File,
    hash::{DefaultHasher, Hash as _, Hasher as _},
    io::{self, Read as _, Write as _},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use wayland_client::{
    backend::WaylandError,
    delegate_noop, event_created_child,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
        wl_callback, wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
    zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1},
    zwp_primary_selection_offer_v1::{self, ZwpPrimarySelectionOfferV1},
    zwp_primary_selection_source_v1::{self, ZwpPrimarySelectionSourceV1},
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{self, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface as xs, xdg_toplevel as xt, xdg_wm_base as wm};

use font::{Canvas, Rect};

// ui constants ----------------------------------------------------------

const TAB_H: i32 = 28;
const GAP: i32 = 4;
/// The client-side window border, one pixel like the tab/terminal separator.
const BORDER: i32 = 1;
/// How close to the window edge a click still means "resize" (no server frame).
const RESIZE: i32 = 6;
/// Bitmap labels of the window buttons: minimize, maximize, close.
const WIN_LABELS: [&str; 3] = ["\u{E001}", "\u{25A1}", "\u{E000}"];
const MAX_EPOLL_EVENTS: usize = 16;
const DEFAULT_W: i32 = 1600;
const DEFAULT_H: i32 = 800;
const BLINK: Duration = Duration::from_millis(530);
const SYNC_LIMIT: Duration = Duration::from_millis(150);

const MAX_PASTE: usize = 1 << 20; // largest clipboard text accepted from others
const POOL_STEP: usize = 1 << 20; // frame memory grows/shrinks in steps of this size
const TAB_STEP: i32 = 60; // pixels per wheel notch over the tab bar
const KILL_GRACE: Duration = Duration::from_secs(1); // a HUP'd shell gets this long
const FLASH: Duration = Duration::from_millis(800); // how long the size bubble stays
const READ_BUF: usize = 1 << 16; // pty read batch: fewer wakeups per MB of output

const ACCENT: u32 = font::rgb(30, 105, 125); // the selected tab and focus highlights
const TAB_BG: u32 = font::BG_TERM; // same as the terminal: one continuous surface
const SEP: u32 = font::rgb(38, 38, 46);
const HOVER: u32 = font::rgb(52, 52, 62); // a tab or button under the pointer
const WHITE: u32 = font::rgb(240, 240, 245);
const DIM: u32 = font::rgb(190, 190, 200);
const MUT: u32 = font::rgb(125, 125, 138);
const GAP_COL: u32 = font::rgb(26, 26, 32);

const BTN_LEFT: u32 = 272;
const BTN_RIGHT: u32 = 273;
const BTN_MIDDLE: u32 = 274;

// text formats we offer and accept, best first
const TEXT_MIMES: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT", "STRING"];

const MENU_ITEMS: [&str; 5] = ["COPY", "PASTE", "SPLIT RIGHT", "SPLIT DOWN", "CLOSE PANE"];

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim() {
    unsafe { libc::malloc_trim(0) };
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim() {}

// layout tree -----------------------------------------------------------

enum Node {
    Leaf(u32),
    Split { vert: bool, ratio: i32, a: Box<Node>, b: Box<Node> },
}

impl Node {
    fn has_leaf(&self, id: u32) -> bool {
        match self {
            Node::Leaf(x) => *x == id,
            Node::Split { a, b, .. } => a.has_leaf(id) || b.has_leaf(id),
        }
    }

    fn first_leaf(&self) -> u32 {
        match self {
            Node::Leaf(x) => *x,
            Node::Split { a, .. } => a.first_leaf(),
        }
    }

    fn leaf_ids(&self, out: &mut Vec<u32>) {
        match self {
            Node::Leaf(x) => out.push(*x),
            Node::Split { a, b, .. } => {
                a.leaf_ids(out);
                b.leaf_ids(out);
            }
        }
    }

    /// Remove a leaf; the sibling subtree is promoted into its place.
    fn remove(&mut self, id: u32) -> bool {
        let Node::Split { a, b, .. } = self else { return false };
        let in_a = matches!(**a, Node::Leaf(x) if x == id) || a.remove(id);
        if in_a {
            let b = std::mem::replace(b, Box::new(Node::Leaf(0)));
            *self = *b;
            true
        } else {
            let in_b = matches!(**b, Node::Leaf(x) if x == id) || b.remove(id);
            if in_b {
                let a = std::mem::replace(a, Box::new(Node::Leaf(0)));
                *self = *a;
                true
            } else {
                false
            }
        }
    }

    /// Turn Leaf(id) into a split of id and new_id.
    fn replace_leaf(&mut self, id: u32, new_id: u32, vert: bool) -> bool {
        match self {
            Node::Leaf(x) if *x == id => {
                *self = Node::Split {
                    vert,
                    ratio: 500,
                    a: Box::new(Node::Leaf(id)),
                    b: Box::new(Node::Leaf(new_id)),
                };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.replace_leaf(id, new_id, vert) || b.replace_leaf(id, new_id, vert),
        }
    }

    fn node_ref(&self, path: &[u8]) -> Option<&Node> {
        let mut n = self;
        for &p in path {
            match n {
                Node::Split { a, b, .. } => n = if p == 0 { a } else { b },
                Node::Leaf(_) => return None,
            }
        }
        Some(n)
    }

    fn node_at(&mut self, path: &[u8]) -> Option<&mut Node> {
        let mut n = self;
        for &p in path {
            match n {
                Node::Split { a, b, .. } => n = if p == 0 { a } else { b },
                Node::Leaf(_) => return None,
            }
        }
        Some(n)
    }
}

fn layout_node(
    node: &Node,
    r: Rect,
    out: &mut Vec<(u32, Rect)>,
    hs: &mut Vec<(Rect, bool, Vec<u8>, i32)>,
    path: &mut Vec<u8>,
) {
    match node {
        Node::Leaf(id) => out.push((*id, r)),
        Node::Split { vert, ratio, a, b } => {
            let ratio = (*ratio).clamp(100, 900);
            if *vert {
                let ah = (r.h - GAP) * ratio / 1000;
                hs.push((Rect::new(r.x, r.y + ah, r.w, GAP), true, path.clone(), r.h));
                path.push(0);
                layout_node(a, Rect::new(r.x, r.y, r.w, ah), out, hs, path);
                path.pop();
                path.push(1);
                layout_node(b, Rect::new(r.x, r.y + ah + GAP, r.w, (r.h - ah - GAP).max(1)), out, hs, path);
                path.pop();
            } else {
                let aw = (r.w - GAP) * ratio / 1000;
                hs.push((Rect::new(r.x + aw, r.y, GAP, r.h), false, path.clone(), r.w));
                path.push(0);
                layout_node(a, Rect::new(r.x, r.y, aw, r.h), out, hs, path);
                path.pop();
                path.push(1);
                layout_node(b, Rect::new(r.x + aw + GAP, r.y, (r.w - aw - GAP).max(1), r.h), out, hs, path);
                path.pop();
            }
        }
    }
}

/// "Some very long name" -> "Some v...g name"
fn elide_middle(s: &str, max: usize) -> String {
    let len = s.chars().count();
    if len <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(3);
    let head: String = s.chars().take(keep.div_ceil(2)).collect();
    let tail: String = s.chars().skip(len - keep / 2).collect();
    format!("{head}...{tail}")
}

/// Turn clipboard text into what gets typed into the shell, handed to `sink` in
/// small chunks so that no second copy of the text is built. Control characters
/// are removed so pasted text cannot end bracketed paste or send escape codes.
fn paste_chunks(text: &str, bracketed: bool, mut sink: impl FnMut(&[u8])) {
    let mut buf = [0u8; 4096];
    let mut n = 0;
    if bracketed {
        sink(b"\x1b[200~");
    }
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let c = match c {
            '\r' if chars.peek() == Some(&'\n') => continue, // CRLF: keep the LF
            '\n' => '\r',
            '\r' | '\t' => c,
            _ if c.is_control() => continue,
            _ => c,
        };
        if n + 4 > buf.len() {
            sink(&buf[..n]);
            n = 0;
        }
        n += c.encode_utf8(&mut buf[n..]).len();
    }
    if n > 0 {
        sink(&buf[..n]);
    }
    if bracketed {
        sink(b"\x1b[201~");
    }
}

/// Read what another program puts into the pipe handed to `request` into `out`,
/// whose allocation is reused from one paste to the next. Text over `MAX_PASTE`
/// is refused rather than cut, so half a command is never pasted.
fn receive_into(conn: &Connection, request: impl FnOnce(BorrowedFd<'_>), out: &mut Vec<u8>) -> io::Result<()> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    // only our end is non-blocking; the sender expects a normal pipe
    unsafe {
        libc::fcntl(r.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
    }
    request(w.as_fd());
    conn.flush().map_err(|e| io::Error::other(e.to_string()))?;
    drop(w); // so we see EOF once the sender closes its copy

    let mut rf = File::from(r);
    out.clear();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut chunk = [0u8; 4096];
    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        let mut pf = [libc::pollfd { fd: rf.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        if unsafe { libc::poll(pf.as_mut_ptr(), 1, 50) } <= 0 {
            continue;
        }
        match rf.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) if out.len() + n > MAX_PASTE => {
                return Err(io::Error::other("clipboard text is larger than 1 MiB"));
            }
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
}

/// Write a selection to the program asking for it, without stalling the UI.
/// The thread shares the text instead of copying it.
fn send_text(fd: OwnedFd, text: Arc<String>) {
    std::thread::spawn(move || {
        let _ = File::from(fd).write_all(text.as_bytes());
    });
}

fn text_mime(offered: &[String]) -> Option<&'static str> {
    TEXT_MIMES.into_iter().find(|m| offered.iter().any(|x| x == m))
}

// app -------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Hit {
    Tab(usize),
    TabX(usize),
    NewTab,
    ScrollTabs(i32),
    Win(usize),
}

/// Where the parts of the tab bar are, recomputed by `update_tab_bar`.
#[derive(Default)]
struct TabBar {
    strip: Rect,             // visible part of the scrolling tab list
    tabs: Vec<Rect>,         // one per tab, may lie outside the strip
    plus: Rect,
    plus_hover: bool,        // the + button under the pointer
    arrows: Option<[Rect; 2]>, // only when the tabs do not fit
    arrows_hover: [bool; 2], // the < > buttons under the pointer
    win: [Rect; 3],         // minimize / maximize / close, rightmost in the bar
    win_hover: [bool; 3],   // the window buttons under the pointer
    scroll: i32,
    max_scroll: i32,
    hover: Option<usize>,    // the tab under the pointer, if it is not active
}

fn tab_close_rect(r: Rect) -> Rect {
    Rect::new(r.x + r.w - 16, r.y + 6, 14, r.h - 12)
}

/// A rectangle with rounded top corners and square bottom ones: the tab
/// shape, connected to the bar's separator line.
fn top_round(c: &mut Canvas, r: Rect, col: u32) {
    let k = 5.min(r.w / 2).min(r.h / 2);
    c.round_rect(r, k, col);
    c.rect(r.x, r.y + k, r.w, r.h - k, col); // square off the bottom
}

/// What the one frame buffer — and therefore the screen — currently shows, as
/// fingerprints. With a single buffer the drawn and the committed pixels are
/// the same, so one Frame drives both "draw this band" and "damage this band".
#[derive(Default)]
struct Frame {
    valid: bool,
    layout: u64,
    tabs: u64,
    rows: Vec<u64>, // one per band of every visible pane, in layout order
}

/// Store `key` in slot `i`; true if that changes what was there.
fn update_key(keys: &mut Vec<u64>, i: usize, key: u64) -> bool {
    match keys.get_mut(i) {
        Some(k) if *k == key => false,
        Some(k) => {
            *k = key;
            true
        }
        None => {
            keys.resize(i, 0);
            keys.push(key);
            true
        }
    }
}

struct Drag {
    path: Vec<u8>,
    vert: bool,
    start: i32,
    start_ratio: i32,
    plen: i32,
}

#[derive(Clone, Copy, Default)]
struct Mods {
    shift: bool,
    ctrl: bool,
    alt: bool,
    caps: bool,
}

struct Pane {
    term: Arc<Mutex<term::Term>>,
    pty: pty::Pty,
}

struct Tab {
    root: Node,
    focus: u32,
}

/// One shared-memory frame buffer — the only one. The memory is allocated once,
/// grows only when the window outgrows it and shrinks back once the window
/// stays much smaller, so a maximise/un-maximise cycle does not pin the peak
/// size. Redraws are paced by the frame callback of the previous commit: by
/// the time it fires the compositor has built a frame from this buffer.
/// wl_buffer.release cannot pace a single buffer — a compositor keeps the
/// buffer referenced for as long as it stays attached, and only releases it
/// when a *different* buffer replaces it, so waiting for release here would
/// deadlock the frame loop after the very first frame (weston and wlroots
/// both behave this way).
struct Buf {
    fd: OwnedFd,
    pool: wl_shm_pool::WlShmPool,
    wl: Option<wl_buffer::WlBuffer>, // view of the pool at the current size
    ptr: *mut u32,
    cap: usize, // bytes mapped
    w: i32,
    h: i32,
}

impl Buf {
    fn new(shm: &wl_shm::WlShm, qh: &QueueHandle<App>, size: usize) -> io::Result<Buf> {
        let cap = size.next_multiple_of(POOL_STEP);
        unsafe {
            let fd = libc::memfd_create(c"ronsole".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if libc::ftruncate(fd.as_raw_fd(), cap as libc::off_t) != 0 {
                return Err(io::Error::last_os_error());
            }
            let p = libc::mmap(
                std::ptr::null_mut(),
                cap,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            );
            if p == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            let pool = shm.create_pool(fd.as_fd(), cap as i32, qh, ());
            Ok(Buf { fd, pool, wl: None, ptr: p.cast(), cap, w: 0, h: 0 })
        }
    }

    /// Make the (idle) buffer `w` x `h`, growing or shrinking its memory only
    /// when the size change is worth a reallocation. A pool can only be made
    /// bigger (per the wl_shm_pool spec), so shrinking trades it for a fresh,
    /// smaller pool.
    fn fit(&mut self, shm: &wl_shm::WlShm, qh: &QueueHandle<App>, w: i32, h: i32) -> io::Result<()> {
        if self.wl.is_some() && (self.w, self.h) == (w, h) {
            return Ok(());
        }
        let size = w as usize * h as usize * 4;
        if size > self.cap {
            let cap = size.next_multiple_of(POOL_STEP);
            unsafe {
                if libc::ftruncate(self.fd.as_raw_fd(), cap as libc::off_t) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let p = libc::mremap(self.ptr.cast(), self.cap, cap, libc::MREMAP_MAYMOVE);
                if p == libc::MAP_FAILED {
                    return Err(io::Error::last_os_error());
                }
                self.ptr = p.cast();
            }
            self.cap = cap;
            self.pool.resize(cap as i32);
        } else if self.cap > size + POOL_STEP {
            // the window shrank a lot: give the memory back. The old buffer
            // view is destroyed first (the buffer is idle here), because
            // nothing may reference the pool past its new size.
            if let Some(old) = self.wl.take() {
                old.destroy();
            }
            let cap = size.next_multiple_of(POOL_STEP);
            unsafe {
                let p = libc::mremap(self.ptr.cast(), self.cap, cap, libc::MREMAP_MAYMOVE);
                if p != libc::MAP_FAILED {
                    self.ptr = p.cast();
                    self.cap = cap;
                    if libc::ftruncate(self.fd.as_raw_fd(), cap as libc::off_t) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    self.pool.destroy();
                    self.pool = shm.create_pool(self.fd.as_fd(), cap as i32, qh, ());
                }
            }
        }
        if let Some(old) = self.wl.take() {
            old.destroy();
        }
        self.wl = Some(self.pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, ()));
        (self.w, self.h) = (w, h);
        Ok(())
    }
}

impl Drop for Buf {
    fn drop(&mut self) {
        if let Some(wl) = &self.wl {
            wl.destroy();
        }
        self.pool.destroy();
        unsafe {
            libc::munmap(self.ptr.cast(), self.cap);
        }
    }
}

// fallback cursors -------------------------------------------------------
// Without cursor-shape-v1 (older compositors) the pointer image is ours to
// draw: five 24x24 ARGB surfaces in one shm pool — an arrow and the four
// resize directions — white with a black outline, like the classic X11
// cursors, so they read on the dark terminal as well as on light UI.

const CUR_SZ: i32 = 24;
const CUR_N: usize = 5;
const CUR_HOT: [(i32, i32); CUR_N] = [(2, 2), (12, 12), (12, 12), (12, 12), (12, 12)];

/// The plain arrow's silhouette, 11x16, placed at (2, 2).
#[rustfmt::skip]
const ARROW: [&str; 16] = [
    "X",
    "XX",
    "XXX",
    "XXXX",
    "XXXXX",
    "XXXXXX",
    "XXXXXXX",
    "XXXXXXXX",
    "XXXXXXXXX",
    "XXXXXXXXXX",
    "XXXXX",
    "..XXXX",
    "..XXXX",
    "..XXXX",
    "..XXXX",
    "..XXXX",
];

struct FbCursors {
    pool: wl_shm_pool::WlShmPool,
    buf: [wl_buffer::WlBuffer; CUR_N],
    surface: [wl_surface::WlSurface; CUR_N],
    ptr: *mut u32,
    cap: usize,
}

impl FbCursors {
    fn new(
        shm: &wl_shm::WlShm,
        compositor: &wl_compositor::WlCompositor,
        qh: &QueueHandle<App>,
    ) -> io::Result<FbCursors> {
        let cap = CUR_SZ as usize * CUR_SZ as usize * 4 * CUR_N;
        unsafe {
            let fd = libc::memfd_create(c"ronsole-cursor".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if libc::ftruncate(fd.as_raw_fd(), cap as libc::off_t) != 0 {
                return Err(io::Error::last_os_error());
            }
            let p = libc::mmap(
                std::ptr::null_mut(),
                cap,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            );
            if p == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            draw_cursors(std::slice::from_raw_parts_mut(p.cast::<u32>(), cap / 4));
            let pool = shm.create_pool(fd.as_fd(), cap as i32, qh, ());
            let region = CUR_SZ as usize * CUR_SZ as usize * 4;
            let buf: [_; CUR_N] = std::array::from_fn(|i| {
                pool.create_buffer(
                    (i * region) as i32,
                    CUR_SZ,
                    CUR_SZ,
                    CUR_SZ * 4,
                    wl_shm::Format::Argb8888,
                    qh,
                    (),
                )
            });
            let surface: [_; CUR_N] = std::array::from_fn(|i| {
                let s = compositor.create_surface(qh, ());
                s.attach(Some(&buf[i]), 0, 0);
                s.commit();
                s
            });
            // the fd can go: the pool and the mapping keep the memfd alive
            drop(fd);
            Ok(FbCursors { pool, buf, surface, ptr: p.cast(), cap })
        }
    }
}

impl Drop for FbCursors {
    fn drop(&mut self) {
        for b in &self.buf {
            b.destroy();
        }
        for s in &self.surface {
            s.destroy();
        }
        self.pool.destroy();
        unsafe {
            libc::munmap(self.ptr.cast(), self.cap);
        }
    }
}

/// The silhouette of cursor `i`: 0 arrow, 1 ↕, 2 ↔, 3 ↖↘, 4 ↗↙.
fn cursor_mask(i: usize) -> [[bool; 24]; 24] {
    let mut m = [[false; 24]; 24];
    match i {
        0 => {
            for (y, row) in ARROW.iter().enumerate() {
                for (x, c) in row.bytes().enumerate() {
                    m[y + 2][x + 2] = c == b'X';
                }
            }
        }
        // a double-headed arrow: heads of 7 rows, a 3 px stem between
        1 => {
            for k in 0..=6 {
                for x in 12 - k..=12 + k {
                    m[k as usize][x as usize] = true;
                    m[(23 - k) as usize][x as usize] = true;
                }
            }
            for row in &mut m[7..=16] {
                row[11..=13].fill(true);
            }
        }
        2 => {
            for k in 0..=6 {
                for y in 12 - k..=12 + k {
                    m[y as usize][k as usize] = true;
                    m[y as usize][(23 - k) as usize] = true;
                }
            }
            for row in &mut m[11..=13] {
                row[7..=16].fill(true);
            }
        }
        // diagonal: a triangular head at each end whose width grows with the
        // distance from the tip (along the diagonal), plus a narrow stem
        3 => {
            // tips at (2,2) and (21,21): s = x+y runs along, d = |x-y| across
            for (y, row) in m.iter_mut().enumerate() {
                for (x, v) in row.iter_mut().enumerate() {
                    let (s, d) = ((x + y) as i32, (x as i32 - y as i32).abs());
                    *v = (4..=14).contains(&s) && 12 * d <= 5 * (s - 4)
                        || (30..=42).contains(&s) && 12 * d <= 5 * (42 - s)
                        || (10..=36).contains(&s) && d <= 1;
                }
            }
        }
        _ => {
            // tips at (21,2) and (2,21): a = x-y runs along, p = x+y-23 across
            for (y, row) in m.iter_mut().enumerate() {
                for (x, v) in row.iter_mut().enumerate() {
                    let (a, p) = (x as i32 - y as i32, x as i32 + y as i32 - 23);
                    *v = (9..=19).contains(&a) && 12 * p.abs() <= 5 * (19 - a)
                        || (-19..=-9).contains(&a) && 12 * p.abs() <= 5 * (19 + a)
                        || p.abs() <= 1 && a.abs() <= 11;
                }
            }
        }
    }
    m
}

/// Paint every cursor: white shape, black outline around it, rest transparent.
fn draw_cursors(px: &mut [u32]) {
    let s = CUR_SZ as usize;
    for i in 0..CUR_N {
        let m = cursor_mask(i);
        let base = i * s * s;
        for y in 0..s {
            for x in 0..s {
                let at = |x: usize, y: usize| m.get(y).is_some_and(|r| r.get(x).copied().unwrap_or(false));
                let lit = at(x, y);
                let outline = !lit
                    && (at(x.wrapping_sub(1), y) || at(x + 1, y) || at(x, y.wrapping_sub(1)) || at(x, y + 1));
                px[base + y * s + x] = match (lit, outline) {
                    (true, _) => 0xFFFF_FFFF,
                    (false, true) => 0xFF00_0000,
                    _ => 0, // transparent: the memfd starts zeroed
                };
            }
        }
    }
}

struct App {
    conn: Connection,
    qh: QueueHandle<Self>,
    surface: wl_surface::WlSurface,
    top: xt::XdgToplevel, // CSD: our titlebar buttons live in the tab bar
    seat: wl_seat::WlSeat, // for the interactive move / resize requests
    maximized: bool,       // toggles the maximize button's action
    shm: wl_shm::WlShm, // for re-creating the pool when the window shrinks
    buf: Buf,
    frame: Frame, // what the buffer / the screen shows
    frame_pending: bool,
    sync_since: Option<Instant>,
    focused: bool,
    blink_on: bool,
    blink_at: Instant,
    w: i32,
    h: i32,
    configured: bool,
    pending: Option<(i32, i32)>,

    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    // pointer image: cursor-shape-v1 when the compositor has it, else the
    // bitmap cursors above
    cursor_mgr: Option<WpCursorShapeManagerV1>,
    cursor_dev: Option<WpCursorShapeDeviceV1>,
    cursors: Option<FbCursors>,
    enter_serial: u32, // serial of the last pointer enter, for set_cursor
    cur_shape: u8,     // the shape currently set (255 = none yet)
    // system clipboard (copy / paste)
    data_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    data_dev: Option<wl_data_device::WlDataDevice>,
    clip_source: Option<wl_data_source::WlDataSource>,
    clip_offer: Option<(wl_data_offer::WlDataOffer, Vec<String>)>,
    clip_pending: Option<(wl_data_offer::WlDataOffer, Vec<String>)>,
    clip_text: Arc<String>,
    paste_buf: Vec<u8>, // reused for incoming clipboard data
    // primary selection (mouse select / middle click)
    prim_manager: Option<ZwpPrimarySelectionDeviceManagerV1>,
    prim_dev: Option<ZwpPrimarySelectionDeviceV1>,
    prim_source: Option<ZwpPrimarySelectionSourceV1>,
    prim_offer: Option<(ZwpPrimarySelectionOfferV1, Vec<String>)>,
    pending_offer: Option<(ZwpPrimarySelectionOfferV1, Vec<String>)>,

    epfd: RawFd, // the epoll: wayland, timer, signalfd, every pane master fd
    sigfd: RawFd, // SIGCHLD, for reaping pane shells
    kill_list: Vec<(libc::pid_t, Instant)>, // HUP'd shells to reap or SIGKILL
    read_buf: Vec<u8>, // reused per pty read, so reading does not allocate
    flash: Option<(usize, usize, Instant)>, // cells x cells, shown while resizing
    panes: HashMap<u32, Pane>,
    tabs: Vec<Tab>,
    active: usize,
    next_id: u32,

    mods: Mods,
    pressed: HashSet<u16>,
    repeat: Option<u16>,
    rep_rate: u32,
    rep_delay: u32,
    timer_fd: RawFd,

    ppx: i32,
    ppy: i32,
    btn1: bool,
    axis_acc: f64,
    axis_px: f64,
    axis_120: i32,
    acc_120: i32,
    mouse_held: Option<(u32, u8)>,
    mouse_cell: (usize, usize),
    drag: Option<Drag>,
    sel_pane: Option<u32>,
    last_click: Option<(Instant, u32)>,
    menu: Option<(i32, i32)>,
    serial: u32, // latest input serial, required to set a selection
    primary_text: Arc<String>,
    click_only: bool, // button went down and the mouse has not left that cell

    layout: Vec<(u32, Rect)>,
    handles: Vec<(Rect, bool, Vec<u8>, i32)>,
    tab_bar: TabBar,
    follow_tab: bool, // keep the active tab visible until the user scrolls away
    dirty: bool,
    quit: bool,
}

impl App {
    fn tab_title(&self, i: usize) -> Arc<str> {
        static FISH: OnceLock<Arc<str>> = OnceLock::new();
        self.tabs
            .get(i)
            .and_then(|t| self.panes.get(&t.focus))
            .and_then(|p| p.term.lock().ok())
            .and_then(|t| t.title.clone())
            .unwrap_or_else(|| FISH.get_or_init(|| Arc::from("fish")).clone())
    }

    fn focused_pane(&self) -> Option<&Pane> {
        self.tabs.get(self.active).and_then(|t| self.panes.get(&t.focus))
    }

    // panes / tabs ------------------------------------------------------

    fn spawn_pane(&mut self, cols: usize, rows: usize) -> io::Result<u32> {
        let term = Arc::new(Mutex::new(term::Term::new(cols, rows)));
        let p = pty::spawn(cols, rows)?;
        if !self.epoll_add(p.fd) {
            return Err(io::Error::other("epoll_ctl failed"));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.panes.insert(id, Pane { term, pty: p });
        Ok(id)
    }

    fn new_tab(&mut self) {
        let area = self.panes_area();
        let cols = (area.w / font::CELL_W).max(2) as usize;
        let rows = (area.h / font::CELL_H).max(1) as usize;
        // The new shell starts in the same directory and sets the same title
        // as the current one: borrow that title now, so the tab is born at
        // its final width. Otherwise it would appear as a narrow "fish"
        // placeholder and visibly reflow when the real title arrives a moment
        // later — a second frame of movement after the click.
        let seed = self
            .tabs
            .get(self.active)
            .and_then(|t| self.panes.get(&t.focus))
            .and_then(|p| p.term.lock().ok())
            .and_then(|t| t.title.clone());
        match self.spawn_pane(cols, rows) {
            Ok(id) => {
                self.seed_title(id, seed);
                self.tabs.push(Tab { root: Node::Leaf(id), focus: id });
                self.active = self.tabs.len() - 1;
                self.follow_tab = true;
                self.relayout();
                self.dirty = true;
            }
            Err(e) => eprintln!("[ronsole] failed to start shell: {e}"),
        }
    }

    /// Give a freshly spawned pane its expected title (see `new_tab`).
    fn seed_title(&mut self, id: u32, title: Option<Arc<str>>) {
        if let Some(title) = title
            && let Some(p) = self.panes.get(&id)
            && let Ok(mut t) = p.term.lock()
            && t.title.is_none()
        {
            t.title = Some(title);
        }
    }

    fn remove_pane(&mut self, id: u32) {
        if let Some(p) = self.panes.remove(&id) {
            self.epoll_del(p.pty.fd);
            let pid = p.pty.pid;
            drop(p); // Pty::drop: SIGHUP + SIGCONT + master close
            // the exit is reaped when SIGCHLD arrives; a shell that ignores
            // the hangup is killed once the grace period runs out
            self.kill_list.push((pid, Instant::now() + KILL_GRACE));
        }
        trim();
    }

    fn close_tab(&mut self, ti: usize) {
        let Some(tab) = self.tabs.get(ti) else { return };
        let mut ids = Vec::new();
        tab.root.leaf_ids(&mut ids);
        for id in ids {
            self.remove_pane(id);
        }
        self.tabs.remove(ti);
        if self.tabs.is_empty() {
            self.quit = true;
            return;
        }
        if ti < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.follow_tab = true;
        self.relayout();
        self.dirty = true;
    }

    fn close_pane(&mut self, id: u32) {
        let Some(ti) = self.tabs.iter().position(|t| t.root.has_leaf(id)) else { return };
        if matches!(self.tabs[ti].root, Node::Leaf(_)) {
            self.close_tab(ti);
            return;
        }
        self.tabs[ti].root.remove(id);
        if self.tabs[ti].focus == id {
            self.tabs[ti].focus = self.tabs[ti].root.first_leaf();
        }
        self.remove_pane(id);
        if ti == self.active {
            self.relayout();
        }
        self.dirty = true;
    }

    /// vert = true: new pane below; vert = false: new pane to the right.
    fn split(&mut self, vert: bool) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let fid = tab.focus;
        let Some((_, r)) = self.layout.iter().find(|(i, _)| *i == fid).copied() else { return };
        // the new pane inherits the zoom and expected title of the pane it splits off
        let (zoom, seed) = self
            .panes
            .get(&fid)
            .and_then(|p| p.term.lock().ok())
            .map_or((1, None), |t| (t.zoom, t.title.clone()));
        let cw = font::CELL_W * zoom as i32;
        let chh = font::CELL_H * zoom as i32;
        let cols = (r.w / cw).max(2) as usize;
        let rows = ((r.h / chh) / 2).max(1) as usize;
        let Ok(nid) = self.spawn_pane(cols, rows) else { return };
        {
            let Some(p) = self.panes.get(&nid) else { return };
            let Ok(mut t) = p.term.lock() else { return };
            t.zoom = zoom;
            if t.title.is_none() {
                t.title = seed;
            }
        }
        let tab = &mut self.tabs[self.active];
        tab.root.replace_leaf(fid, nid, vert);
        tab.focus = fid;
        self.relayout();
        self.dirty = true;
    }

    // geometry ----------------------------------------------------------

    /// The panes' rectangle: inside the window border, under the tab bar
    /// and its separator line.
    fn panes_area(&self) -> Rect {
        Rect::new(
            BORDER,
            BORDER + TAB_H + 1,
            (self.w - 2 * BORDER).max(1),
            (self.h - 2 * BORDER - TAB_H - 1).max(1),
        )
    }

    fn compute_layout(&mut self) {
        self.layout.clear();
        self.handles.clear();
        if let Some(tab) = self.tabs.get(self.active) {
            layout_node(&tab.root, self.panes_area(), &mut self.layout, &mut self.handles, &mut Vec::new());
        }
    }

    /// Recompute layout and resize every pane of the active tab. Each pane's
    /// terminal is sized with its own zoom level: 2x glyphs mean half the
    /// columns and rows fit.
    fn relayout(&mut self) {
        self.compute_layout();
        for &(id, r) in &self.layout {
            let Some(p) = self.panes.get(&id) else { continue };
            let mut new_size = None;
            {
                let mut t = p.term.lock().unwrap();
                let cols = (r.w / t.cell_w()).max(2) as usize;
                let rows = (r.h / t.cell_h()).max(1) as usize;
                if t.cols != cols || t.rows != rows {
                    t.resize(cols, rows);
                    new_size = Some((cols, rows));
                }
            }
            if let Some((cols, rows)) = new_size {
                pty::resize(p.pty.fd, cols, rows);
            }
        }
    }

    fn apply_size(&mut self, nw: i32, nh: i32) {
        if nw < 1 || nh < 1 {
            return;
        }
        let shrunk = nw * nh <= self.w * self.h / 2;
        (self.w, self.h) = (nw, nh);
        self.follow_tab = true;
        self.relayout();
        self.frame.valid = false; // a configure must be answered with a commit
        self.frame_pending = false;
        self.dirty = true;
        if shrunk {
            trim(); // relayout released scrollback memory
        }
        // the "cells x cells" bubble while the window is being resized
        let dims = self.focused_pane().and_then(|p| p.term.lock().ok()).map(|t| (t.cols, t.rows));
        if let Some(d) = dims {
            self.flash = Some((d.0, d.1, Instant::now()));
        }
    }

    /// True while a visible program is in the middle of a synchronized update.
    fn sync_hold(&mut self) -> bool {
        let syncing = self.layout.iter().any(|(id, _)| {
            self.panes.get(id).is_some_and(|p| p.term.lock().is_ok_and(|t| t.synchronized()))
        });
        if !syncing {
            self.sync_since = None;
            return false;
        }
        self.sync_since.get_or_insert_with(Instant::now).elapsed() < SYNC_LIMIT
    }

    // drawing -----------------------------------------------------------

    /// Fingerprint of everything outside the panes' text and the tab bar.
    fn layout_key(&self) -> u64 {
        let mut h = DefaultHasher::new();
        let rect = |r: &Rect| (r.x, r.y, r.w, r.h);
        (self.w, self.h).hash(&mut h);
        self.tabs.get(self.active).map(|t| t.focus).hash(&mut h);
        for (id, r) in &self.layout {
            (id, rect(r)).hash(&mut h);
        }
        for (r, ..) in &self.handles {
            rect(r).hash(&mut h);
        }
        self.menu.is_some().hash(&mut h);
        // the size bubble: its presence and dimensions; expiry flips it to None
        self.flash.map(|(c, r, _)| (c, r)).hash(&mut h);
        h.finish()
    }

    /// Render the parts that changed and submit a frame. False means "not now,
    /// try again later" (no configure yet, or the previous frame's callback has
    /// not fired). With one buffer the drawn and the committed pixels are the
    /// same thing, so one Frame drives both which bands are drawn and which
    /// are damaged.
    fn draw(&mut self) -> bool {
        if !self.configured || self.frame_pending {
            return false;
        }
        if self.sync_hold() {
            return false;
        }
        if self.buf.fit(&self.shm, &self.qh, self.w, self.h).is_err() {
            eprintln!("[ronsole] frame buffer resize failed");
            return false;
        }
        let (w, h) = (self.w, self.h);
        let tab_key = self.update_tab_bar();
        let layout_key = self.layout_key();
        let mut frame = std::mem::take(&mut self.frame);
        // the menu floats over the panes: while it is open, redraw everything
        let menu = self.menu.is_some();
        let full = menu || !frame.valid || frame.layout != layout_key;

        let px = unsafe { std::slice::from_raw_parts_mut(self.buf.ptr, (w * h) as usize) };
        let mut c = Canvas::new(w, h, px);

        if full {
            c.rect(0, 0, w, h, font::BG_TERM);
            // the accent border that replaces the server-side frame
            c.rect(0, 0, w, BORDER, ACCENT);
            c.rect(0, h - BORDER, w, BORDER, ACCENT);
            c.rect(0, 0, BORDER, h, ACCENT);
            c.rect(w - BORDER, 0, BORDER, h, ACCENT);
        }
        if full || frame.tabs != tab_key {
            self.draw_tab_bar(&mut c);
        }
        let mut damaged = full;
        if full {
            self.surface.damage(0, 0, w, h);
        } else if frame.tabs != tab_key {
            self.surface.damage(0, 0, w, TAB_H + BORDER + 1);
            damaged = true;
        }

        let focus = self.tabs.get(self.active).map(|t| t.focus);
        let mut slot = 0;
        for &(id, r) in &self.layout {
            // one lock for both the key and the pixels, so they always agree
            let Some(Ok(mut t)) = self.panes.get(&id).map(|p| p.term.lock()) else { continue };
            let cursor_here = Some(id) == focus && self.focused;
            c.set_clip(Some(r));
            let nband = t.bands(r);
            let vis_rows = (r.h / t.cell_h()).max(1) as usize;
            // A plain scroll needs no per-band redraw: the pixels are moved up
            // wholesale and only the new bottom rows are drawn.
            if !full && t.view == 0 && t.scrolled > 0 {
                let k = t.scrolled as usize;
                if k < vis_rows {
                    c.shift_up(r, k as i32 * t.cell_h());
                    self.surface.damage(r.x, r.y, r.w, r.h);
                    damaged = true;
                    let end = slot + nband;
                    if end <= frame.rows.len() {
                        // the stored keys travel with the content they describe
                        frame.rows[slot..end].rotate_left(k);
                        frame.rows[end - k..end].fill(u64::MAX); // the new bottom rows
                    }
                }
            }
            t.scrolled = 0;
            for vr in 0..nband {
                let band = t.band(vr, r, cursor_here, self.blink_on);
                let key = band.key();
                if update_key(&mut frame.rows, slot, key) || full {
                    band.draw(&mut c);
                    if !full {
                        let b = band.rect();
                        self.surface.damage(b.x, b.y, b.w, b.h);
                        damaged = true;
                    }
                }
                slot += 1;
            }
            if Some(id) == focus && r.w > 1 {
                c.rect(r.x, r.y, r.w, 1, ACCENT);
            }
            c.set_clip(None);
        }
        if full {
            for (r, ..) in &self.handles {
                c.rect(r.x, r.y, r.w, r.h, GAP_COL);
            }
        }
        if menu {
            self.draw_menu(&mut c);
        }
        if let Some((cols, rows, at)) = self.flash
            && Instant::now() < at + FLASH
        {
            self.draw_size_flash(&mut c, cols, rows);
        }

        (frame.valid, frame.layout, frame.tabs) = (true, layout_key, tab_key);
        self.frame = frame;

        if damaged {
            self.surface.attach(self.buf.wl.as_ref(), 0, 0);
            self.surface.frame(&self.qh, ());
            self.surface.commit();
            self.frame_pending = true;
        }
        true
    }

    // timers ------------------------------------------------------------

    fn timeout_ms(&self) -> i32 {
        let now = Instant::now();
        let blink = self.focused.then_some(self.blink_at);
        let sync = self.sync_since.map(|t| t + SYNC_LIMIT).filter(|&t| t > now);
        let kill = self.kill_list.iter().map(|&(_, at)| at).min();
        let flash = self.flash.map(|(_, _, at)| at + FLASH);
        [blink, sync, kill, flash]
            .into_iter()
            .flatten()
            .min()
            .map_or(-1, |t| t.saturating_duration_since(now).as_millis() as i32 + 1)
    }

    fn on_timers(&mut self) {
        let now = Instant::now();
        if self.focused && now >= self.blink_at {
            self.blink_on = !self.blink_on;
            self.blink_at = now + BLINK;
            self.dirty = true;
        }
        if self.flash.is_some_and(|(_, _, at)| now >= at + FLASH) {
            self.flash = None;
            self.dirty = true;
        }
        self.check_kill_list();
    }

    fn reset_blink(&mut self) {
        self.blink_on = true;
        self.blink_at = Instant::now() + BLINK;
    }

    // tab bar -----------------------------------------------------------

    /// Compact tab width: padding, the title, and room for the close X.
    fn tab_width(&self, title_chars: usize) -> i32 {
        let close = if self.tabs.len() > 1 { 16 } else { 0 };
        (16 + title_chars.min(100) as i32 * font::CELL_W + close).clamp(52, 240)
    }

    /// Lay out the tab bar and return a fingerprint of how it looks. Titles are
    /// hashed in place: the shell shares them as `Arc<str>`, so no `String`
    /// per tab per frame is allocated.
    fn update_tab_bar(&mut self) -> u64 {
        let mut hasher = DefaultHasher::new();
        let mut rects = std::mem::take(&mut self.tab_bar.tabs);
        rects.clear();
        let mut x = 0; // position in the unscrolled list
        for (i, tab) in self.tabs.iter().enumerate() {
            let term = self.panes.get(&tab.focus).and_then(|p| p.term.lock().ok());
            let title = term.as_ref().and_then(|t| t.title.as_deref()).unwrap_or("fish");
            title.hash(&mut hasher);
            let tw = self.tab_width(title.chars().count());
            // tabs sit flush on the separator line; the active one grows one
            // pixel into it, so bar, tab and line read as one connected shape
            let th = if i == self.active { TAB_H + 1 } else { TAB_H };
            rects.push(Rect::new(x, BORDER, tw, th));
            x += tw + 4;
        }
        let total = x;

        // window buttons (minimize, maximize, close) hug the right border
        let (bw, bh) = (26, TAB_H - 10);
        let close_x = self.w - BORDER - 5 - bw;
        let max_x = close_x - bw - 4;
        let min_x = max_x - bw - 4;
        let fits = 8 + total + 2 + bw + 8 <= min_x;
        let plus_x = if fits { 8 + total + 2 } else { min_x - bw - 4 };
        let strip = if fits {
            Rect::new(8, BORDER, total, TAB_H + 1)
        } else {
            // room for <, + and the window buttons
            Rect::new(31, BORDER, (plus_x - 61).max(1), TAB_H + 1)
        };

        let (px, py) = (self.ppx, self.ppy);
        let bar = &mut self.tab_bar;
        bar.win = [
            Rect::new(min_x, BORDER + 5, bw, bh),
            Rect::new(max_x, BORDER + 5, bw, bh),
            Rect::new(close_x, BORDER + 5, bw, bh),
        ];
        bar.win_hover = bar.win.map(|r| r.hit(px, py));
        bar.strip = strip;
        bar.plus = Rect::new(plus_x, BORDER + 5, bw, bh);
        bar.arrows = (!fits).then(|| {
            [
                Rect::new(BORDER + 4, BORDER + 5, 22, bh),
                Rect::new(plus_x - 26, BORDER + 5, 22, bh),
            ]
        });
        bar.plus_hover = bar.plus.hit(px, py);
        bar.arrows_hover = match bar.arrows {
            Some([l, r]) => [l.hit(px, py), r.hit(px, py)],
            None => [false, false],
        };
        bar.max_scroll = (total - 4 - strip.w).max(0);
        if self.follow_tab {
            if let Some(r) = rects.get(self.active) {
                // the left edge wins if the tab is wider than the strip
                bar.scroll = bar.scroll.max(r.x + r.w - strip.w).min(r.x);
            }
        }
        bar.scroll = bar.scroll.clamp(0, bar.max_scroll);
        for r in &mut rects {
            r.x += strip.x - bar.scroll;
        }
        bar.tabs = rects;
        // the tab under the pointer (if visible) gets a hover tint; the active
        // one is excluded, its look does not change with the pointer
        bar.hover = bar
            .tabs
            .iter()
            .position(|r| {
                r.hit(self.ppx, self.ppy) && r.x + r.w > bar.strip.x && r.x < bar.strip.x + bar.strip.w
            })
            .filter(|&i| i != self.active);

        (self.w, self.active, bar.hover, bar.scroll, bar.max_scroll, self.tabs.len(), bar.plus_hover, bar.arrows_hover, bar.win_hover)
            .hash(&mut hasher);
        hasher.finish()
    }

    fn tab_hit(&self, x: i32, y: i32) -> Option<Hit> {
        let bar = &self.tab_bar;
        if let Some(i) = bar.win.iter().position(|r| r.hit(x, y)) {
            return Some(Hit::Win(i));
        }
        if bar.plus.hit(x, y) {
            return Some(Hit::NewTab);
        }
        if let Some([left, right]) = bar.arrows {
            if left.hit(x, y) {
                return Some(Hit::ScrollTabs(-TAB_STEP * 2));
            }
            if right.hit(x, y) {
                return Some(Hit::ScrollTabs(TAB_STEP * 2));
            }
        }
        if !bar.strip.hit(x, y) {
            return None;
        }
        let i = bar.tabs.iter().position(|r| r.hit(x, y))?;
        if self.tabs.len() > 1 && tab_close_rect(bar.tabs[i]).hit(x, y) {
            Some(Hit::TabX(i))
        } else {
            Some(Hit::Tab(i))
        }
    }

    fn scroll_tabs(&mut self, pixels: i32) {
        self.update_tab_bar();
        self.follow_tab = false;
        self.tab_bar.scroll = (self.tab_bar.scroll + pixels).clamp(0, self.tab_bar.max_scroll);
        self.dirty = true;
    }

    fn draw_tab_bar(&self, c: &mut Canvas) {
        c.rect(BORDER, BORDER, self.w - 2 * BORDER, TAB_H, TAB_BG);
        // the separator first: the active tab is drawn over it and connects
        c.rect(BORDER, BORDER + TAB_H, self.w - 2 * BORDER, 1, SEP);
        let bar = &self.tab_bar;
        let ty = BORDER + (TAB_H - font::GH) / 2; // the text row, the same in every tab

        c.set_clip(Some(bar.strip));
        for (i, &r) in bar.tabs.iter().enumerate() {
            if r.x + r.w <= bar.strip.x || r.x >= bar.strip.x + bar.strip.w {
                continue; // scrolled out of view
            }
            let active = i == self.active;
            let hovered = bar.hover == Some(i);
            // the selected tab wears the accent fill; a hovered one just a tint
            let (fill, txt) = if active {
                (ACCENT, WHITE)
            } else if hovered {
                (HOVER, WHITE)
            } else {
                (0, DIM)
            };
            if active || hovered {
                top_round(c, r, fill);
            }
            // room left for text after the padding and the close button
            let room = r.w - 14 - if self.tabs.len() > 1 { 17 } else { 0 };
            let title = self.tab_title(i); // an Arc bump, no allocation
            let maxc = (room / font::CELL_W) as usize;
            // elide (and allocate) only when the title does not fit
            let elided = (title.chars().count() > maxc).then(|| elide_middle(&title, maxc));
            let shown: &str = elided.as_deref().unwrap_or(&title);
            c.text(r.x + 7, ty, shown, txt);
            if self.tabs.len() > 1 {
                let xr = tab_close_rect(r);
                let xc = if active || hovered { txt } else { MUT };
                // the bitmap X icon, not the letter
                c.glyph(xr.x + (xr.w - font::GW) / 2, xr.y + (xr.h - font::GH) / 2, 0xE000, xc, false);
            }
        }
        c.set_clip(None);

        if let Some([left, right]) = bar.arrows {
            let hov = bar.arrows_hover;
            for (r, label, on, h) in [
                (left, "<", bar.scroll > 0, hov[0]),
                (right, ">", bar.scroll < bar.max_scroll, hov[1]),
            ] {
                c.round_rect(r, 6, if h { HOVER } else { font::BG_TERM });
                c.text_center(r, label, if on { WHITE } else { MUT });
            }
        }
        c.round_rect(bar.plus, 6, if bar.plus_hover { HOVER } else { font::BG_TERM });
        c.text_center(bar.plus, "+", WHITE);
        // minimize / maximize / close: the same look as the + button
        for (i, &r) in bar.win.iter().enumerate() {
            c.round_rect(r, 6, if bar.win_hover[i] { HOVER } else { font::BG_TERM });
            c.text_center(r, WIN_LABELS[i], WHITE);
        }
    }

    /// The "cols×rows" bubble shown while the window is being resized.
    fn draw_size_flash(&self, c: &mut Canvas, cols: usize, rows: usize) {
        let s = format!("{cols}×{rows}");
        let tw = s.chars().count() as i32 * font::CELL_W - 1;
        let r = Rect::new((self.w - tw - 24) / 2, (self.h - font::GH - 16) / 2, tw + 24, font::GH + 16);
        c.round_rect(Rect::new(r.x - 2, r.y - 2, r.w + 4, r.h + 4), 6, font::CURSOR);
        c.round_rect(r, 5, font::BG_TERM);
        c.text_center(r, &s, WHITE);
    }

    // menu --------------------------------------------------------------

    fn menu_rect(&self) -> Option<Rect> {
        let (mx, my) = self.menu?;
        let (iw, mh) = (180i32, MENU_ITEMS.len() as i32 * 22 + 8);
        Some(Rect::new(mx.min(self.w - iw - 2).max(0), my.min(self.h - mh - 2).max(0), iw, mh))
    }

    fn menu_item_rect(m: Rect, i: usize) -> Rect {
        Rect::new(m.x + 2, m.y + 4 + i as i32 * 22, m.w - 4, 22)
    }

    fn menu_item_at(&self, x: i32, y: i32) -> Option<usize> {
        let m = self.menu_rect()?;
        (0..MENU_ITEMS.len()).find(|&i| Self::menu_item_rect(m, i).hit(x, y))
    }

    fn draw_menu(&self, c: &mut Canvas) {
        let Some(m) = self.menu_rect() else { return };
        c.round_rect(Rect::new(m.x - 1, m.y - 1, m.w + 2, m.h + 2), 6, font::CURSOR);
        c.round_rect(m, 5, font::BG_TERM);
        for (i, item) in MENU_ITEMS.iter().enumerate() {
            let r = Self::menu_item_rect(m, i);
            let hov = r.hit(self.ppx, self.ppy);
            if hov {
                c.round_rect(Rect::new(r.x, r.y + 1, r.w, r.h - 2), 4, ACCENT);
            }
            c.text(r.x + 10, r.y + (r.h - font::GH) / 2, item, if hov { WHITE } else { DIM });
        }
    }

    // pointer -----------------------------------------------------------

    fn pane_at(&self, x: i32, y: i32) -> Option<u32> {
        self.layout.iter().find(|(_, r)| r.hit(x, y)).map(|(id, _)| *id)
    }

    fn sel_row_at(&self, x: i32, y: i32, pane: Rect, t: &term::Term) -> (usize, usize) {
        let col = (((x - pane.x) / t.cell_w()).max(0)) as usize;
        let vis = (((y - pane.y) / t.cell_h()).max(0)) as usize;
        let row = t.abs_row(vis);
        (if t.is_double(row) { col / 2 } else { col }, row)
    }

    fn on_left_down(&mut self, x: i32, y: i32) {
        if self.menu.is_some() {
            match self.menu_item_at(x, y) {
                Some(i) => self.menu_action(i),
                None => self.menu = None,
            }
            self.dirty = true;
            return;
        }
        // a click near the window edge resizes: there is no server frame
        if let Some(edge) = self.resize_edge(x, y) {
            self.top.resize(&self.seat, self.serial, edge);
            return;
        }
        if y <= BORDER + TAB_H {
            // the tab bar is the titlebar
            self.update_tab_bar();
            match self.tab_hit(x, y) {
                Some(Hit::Tab(i)) => {
                    self.active = i.min(self.tabs.len().saturating_sub(1));
                    self.follow_tab = true;
                    self.relayout();
                }
                Some(Hit::TabX(i)) => self.close_tab(i),
                Some(Hit::NewTab) => self.new_tab(),
                Some(Hit::ScrollTabs(dx)) => self.scroll_tabs(dx),
                Some(Hit::Win(i)) => self.win_action(i),
                // empty bar space: hand the drag to the compositor
                None => self.top._move(&self.seat, self.serial),
            }
            self.dirty = true;
            return;
        }
        if let Some(id) = self.pane_at(x, y) {
            if let Some(tab) = self.tabs.get_mut(self.active) {
                tab.focus = id;
            }
            self.start_selection(id, x, y);
        } else if let Some((_, vert, path, plen)) =
            self.handles.iter().find(|(r, _, _, _)| r.hit(x, y)).cloned()
        {
            let start = if vert { y } else { x };
            let start_ratio = self
                .tabs
                .get(self.active)
                .and_then(|t| t.root.node_ref(&path))
                .and_then(|n| match n {
                    Node::Split { ratio, .. } => Some(*ratio),
                    _ => None,
                })
                .unwrap_or(500);
            self.drag = Some(Drag { path, vert, start, start_ratio, plen });
        }
        self.dirty = true;
    }

    /// The window buttons at the tab bar's right edge: 0 = minimize,
    /// 1 = maximize, 2 = close.
    fn win_action(&mut self, i: usize) {
        match i {
            0 => self.top.set_minimized(),
            1 if self.maximized => self.top.unset_maximized(),
            1 => self.top.set_maximized(),
            _ => self.quit = true,
        }
    }

    /// Which resize edge a click is on, if any (client-side decorations).
    fn resize_edge(&self, x: i32, y: i32) -> Option<xt::ResizeEdge> {
        let (l, r, t, b) = (
            x < BORDER + RESIZE,
            x >= self.w - BORDER - RESIZE,
            y < BORDER + RESIZE,
            y >= self.h - BORDER - RESIZE,
        );
        if !(l || r || t || b) {
            return None;
        }
        Some(match (t, b, l, r) {
            (true, _, true, _) => xt::ResizeEdge::TopLeft,
            (true, _, _, true) => xt::ResizeEdge::TopRight,
            (_, true, true, _) => xt::ResizeEdge::BottomLeft,
            (_, true, _, true) => xt::ResizeEdge::BottomRight,
            (true, _, _, _) => xt::ResizeEdge::Top,
            (_, true, _, _) => xt::ResizeEdge::Bottom,
            (_, _, true, _) => xt::ResizeEdge::Left,
            (_, _, _, true) => xt::ResizeEdge::Right,
            (false, false, false, false) => return None,
        })
    }

    /// The pointer's shape for a position: a resize arrow at the window
    /// edges, the plain arrow everywhere else.
    fn cursor_at(&self, x: i32, y: i32) -> u8 {
        match self.resize_edge(x, y) {
            Some(xt::ResizeEdge::Top | xt::ResizeEdge::Bottom) => 1,
            Some(xt::ResizeEdge::Left | xt::ResizeEdge::Right) => 2,
            Some(xt::ResizeEdge::TopLeft | xt::ResizeEdge::BottomRight) => 3,
            Some(xt::ResizeEdge::TopRight | xt::ResizeEdge::BottomLeft) => 4,
            _ => 0,
        }
    }

    /// Show cursor `shape` (see `cursor_at`) if it is not already shown.
    fn update_cursor(&mut self, shape: u8) {
        if shape == self.cur_shape {
            return;
        }
        self.cur_shape = shape;
        if let Some(dev) = &self.cursor_dev {
            use wp_cursor_shape_device_v1::Shape;
            let s = match shape {
                1 => Shape::NResize,
                2 => Shape::EResize,
                3 => Shape::NwResize,
                4 => Shape::NeResize,
                _ => Shape::Default,
            };
            dev.set_shape(self.enter_serial, s);
            return;
        }
        if let (Some(p), Some(fb)) = (self.pointer.as_ref(), self.cursors.as_ref()) {
            let i = shape as usize % CUR_N;
            let (hx, hy) = CUR_HOT[i];
            p.set_cursor(self.enter_serial, Some(&fb.surface[i]), hx, hy);
        }
    }

    fn start_selection(&mut self, id: u32, x: i32, y: i32) {
        let Some((_, pane_rect)) = self.layout.iter().find(|(i, _)| *i == id).copied() else { return };
        let Some(p) = self.panes.get(&id) else { return };
        let now = Instant::now();
        let dbl = self
            .last_click
            .is_some_and(|(t, pid)| pid == id && now.duration_since(t) < Duration::from_millis(350));
        self.last_click = Some((now, id));
        let mut t = p.term.lock().unwrap();
        let (col, row) = self.sel_row_at(x, y, pane_rect, &t);
        if dbl {
            t.sel_word(col, row);
        } else {
            t.sel_begin(col, row);
        }
        self.click_only = !dbl;
        self.sel_pane = Some(id);
    }

    fn on_left_up(&mut self) {
        if self.drag.take().is_some() {
            self.relayout(); // the panes' terminals follow the new split
            self.dirty = true;
            return;
        }
        if let Some(id) = self.sel_pane.take() {
            let pane_rect = self.layout.iter().find(|(i, _)| *i == id).map(|(_, r)| *r);
            if let Some(p) = self.panes.get(&id) {
                let mut text = None;
                {
                    let Ok(mut t) = p.term.lock() else { return };
                    if self.click_only {
                        // a plain click selects nothing — but it opens a URL
                        if let Some(url) = pane_rect.and_then(|r| {
                            let (col, row) = self.sel_row_at(self.ppx, self.ppy, r, &t);
                            t.url_at(col, row)
                        }) {
                            pty::open_url(&url);
                        }
                        t.sel_clear();
                    } else {
                        text = t.sel_text();
                    }
                }
                if let Some(s) = text {
                    self.set_primary(s);
                }
                self.dirty = true;
            }
        }
    }

    /// Underline the URL under the pointer (if any) in the pane it is over.
    fn update_links(&mut self, x: i32, y: i32) {
        let mut changed = false;
        for &(id, r) in &self.layout {
            let Some(p) = self.panes.get(&id) else { continue };
            let Ok(mut t) = p.term.lock() else { continue };
            if r.hit(x, y) {
                let (col, row) = self.sel_row_at(x, y, r, &t);
                changed |= t.set_link(col, row);
            } else {
                changed |= t.clear_link();
            }
        }
        if changed {
            self.dirty = true;
        }
    }

    fn on_motion(&mut self, x: i32, y: i32) {
        self.update_cursor(self.cursor_at(x, y));
        let was_on_tabs = self.ppy <= BORDER + TAB_H;
        self.ppx = x;
        self.ppy = y;
        if y <= BORDER + TAB_H || was_on_tabs {
            // the tab hover tint: recompute, but redraw only when the hovered
            // thing actually changed. A redraw per motion event would keep a
            // frame permanently in flight, and the next real change — a new
            // tab appearing, say — would wait on the compositor's callback
            // and show up late.
            let before = {
                let b = &self.tab_bar;
                (b.hover, b.plus_hover, b.arrows_hover, b.win_hover)
            };
            self.update_tab_bar();
            let after = {
                let b = &self.tab_bar;
                (b.hover, b.plus_hover, b.arrows_hover, b.win_hover)
            };
            if before != after {
                self.dirty = true;
            }
        }
        self.update_links(x, y);
        if self.drag.is_none() && self.sel_pane.is_none() {
            self.forward_motion();
        }
        if let Some(d) = &mut self.drag {
            let pos = if d.vert { y } else { x };
            let delta = pos - d.start;
            let ratio = (d.start_ratio + delta * 1000 / d.plen.max(1)).clamp(80, 920);
            if let Some(node) = self.tabs.get_mut(self.active).and_then(|t| t.root.node_at(&d.path)) {
                if let Node::Split { ratio: r, .. } = node {
                    *r = ratio;
                }
            }
            self.compute_layout(); // preview; the terminals follow on release
            self.dirty = true;
            return;
        }
        if self.btn1 {
            if let Some(id) = self.sel_pane {
                if let (Some((_, pr)), Some(p)) = (
                    self.layout.iter().find(|(i, _)| *i == id).copied(),
                    self.panes.get(&id),
                ) {
                    let mut t = p.term.lock().unwrap();
                    let (col, row) = self.sel_row_at(x, y, pr, &t);
                    if t.sel.is_some_and(|(a, _)| a != (col, row)) {
                        self.click_only = false;
                    }
                    t.sel_extend(col, row);
                    self.dirty = true;
                }
            }
        } else if self.menu.is_some() {
            self.dirty = true; // hover highlight
        }
    }

    fn cell_in(&self, id: u32, x: i32, y: i32) -> Option<(usize, usize)> {
        let (_, r) = self.layout.iter().find(|(i, _)| *i == id)?;
        let zoom = self.panes.get(&id).and_then(|p| p.term.lock().ok()).map_or(1, |t| t.zoom) as i32;
        let (cw, chh) = (font::CELL_W * zoom, font::CELL_H * zoom);
        let col = ((x - r.x) / cw).clamp(0, (r.w / cw - 1).max(0));
        let row = ((y - r.y) / chh).clamp(0, (r.h / chh - 1).max(0));
        Some((col as usize, row as usize))
    }

    fn mouse_mode(&self, id: u32) -> u8 {
        self.panes.get(&id).and_then(|p| p.term.lock().ok()).map_or(0, |t| t.mouse_mode())
    }

    fn send_mouse(&mut self, id: u32, button: u8, release: bool) {
        let Some((col, row)) = self.cell_in(id, self.ppx, self.ppy) else { return };
        let mods = 8 * u8::from(self.mods.alt) + 16 * u8::from(self.mods.ctrl);
        let Some(p) = self.panes.get_mut(&id) else { return };
        let Ok(t) = p.term.lock() else { return };
        let report = t.mouse_report(button + mods, col, row, release);
        drop(t);
        pty::write_all(p.pty.fd, &report);
        self.mouse_cell = (col, row);
    }

    /// Pass a button event to a program that asked for the mouse (shift bypasses).
    fn forward_button(&mut self, button: u8, pressed: bool) -> bool {
        if !pressed {
            let Some((id, held)) = self.mouse_held else { return false };
            if held != button {
                return false;
            }
            self.mouse_held = None;
            self.send_mouse(id, button, true);
            return true;
        }
        if self.menu.is_some() || self.mods.shift {
            return false;
        }
        let Some(id) = self.pane_at(self.ppx, self.ppy) else { return false };
        if self.mouse_mode(id) == 0 {
            return false;
        }
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.focus = id;
        }
        self.mouse_held = Some((id, button));
        self.send_mouse(id, button, false);
        self.dirty = true;
        true
    }

    fn forward_motion(&mut self) {
        let target = match self.mouse_held {
            Some((id, b)) if self.mouse_mode(id) >= 2 => Some((id, 32 + b)),
            Some(_) => None,
            None if self.menu.is_none() && !self.mods.shift => self
                .pane_at(self.ppx, self.ppy)
                .filter(|&id| self.mouse_mode(id) == 3)
                .map(|id| (id, 35)),
            None => None,
        };
        let Some((id, button)) = target else { return };
        if self.cell_in(id, self.ppx, self.ppy) != Some(self.mouse_cell) {
            self.send_mouse(id, button, false);
        }
    }

    /// Apply the scroll events of one pointer frame exactly once.
    fn flush_scroll(&mut self) {
        let px = std::mem::take(&mut self.axis_px);
        let v120 = std::mem::take(&mut self.axis_120);
        let notches = if v120 != 0 {
            self.acc_120 += v120;
            let n = self.acc_120 / 120;
            self.acc_120 -= n * 120;
            n
        } else {
            self.axis_acc += px;
            let n = (self.axis_acc / 10.0) as i32;
            self.axis_acc -= n as f64 * 10.0;
            n
        };
        self.wheel(notches);
    }

    /// Set a pane's zoom level (1 = normal, 2 = double) and follow through:
    /// terminal grid, pty size, a clean frame and the size bubble.
    fn set_zoom(&mut self, id: u32, zoom: u8) {
        let changed = self
            .panes
            .get(&id)
            .and_then(|p| p.term.lock().ok())
            .is_some_and(|mut t| std::mem::replace(&mut t.zoom, zoom) != zoom);
        if !changed {
            return;
        }
        self.relayout();
        self.frame.valid = false; // band rects change size: redraw everything
        let dims = self.panes.get(&id).and_then(|p| p.term.lock().ok()).map(|t| (t.cols, t.rows));
        if let Some(d) = dims {
            self.flash = Some((d.0, d.1, Instant::now()));
        }
        self.dirty = true;
    }

    /// Positive notches scroll down, towards the newest output.
    fn wheel(&mut self, notches: i32) {
        if notches == 0 {
            return;
        }
        if self.ppy <= BORDER + TAB_H {
            self.scroll_tabs(notches * TAB_STEP);
            return;
        }
        let id = self
            .pane_at(self.ppx, self.ppy)
            .or_else(|| self.tabs.get(self.active).map(|t| t.focus));
        let Some(id) = id else { return };
        // ctrl+wheel switches between 1x and 2x glyphs, like other terminals:
        // scrolling up enlarges, scrolling down shrinks back
        if self.mods.ctrl {
            self.set_zoom(id, if notches < 0 { 2 } else { 1 });
            return;
        }
        if self.mouse_mode(id) != 0 && !self.mods.shift {
            for _ in 0..notches.unsigned_abs() {
                self.send_mouse(id, if notches > 0 { 65 } else { 64 }, false);
            }
            return;
        }
        let Some(p) = self.panes.get_mut(&id) else { return };
        let Ok(mut t) = p.term.lock() else { return };
        if t.alt() {
            let seq: &[u8] = match (notches > 0, t.app_cursor()) {
                (true, false) => b"\x1b[B",
                (true, true) => b"\x1bOB",
                (false, false) => b"\x1b[A",
                (false, true) => b"\x1bOA",
            };
            drop(t);
            pty::write_all(p.pty.fd, &seq.repeat(3 * notches.unsigned_abs() as usize));
        } else {
            t.scroll(-3 * notches);
        }
        self.dirty = true;
    }

    // clipboard ---------------------------------------------------------

    fn set_clipboard(&mut self, text: String) {
        self.clip_text = Arc::new(text);
        let (Some(mgr), Some(dev)) = (&self.data_manager, &self.data_dev) else { return };
        let src = mgr.create_data_source(&self.qh, ());
        for mime in TEXT_MIMES {
            src.offer(mime.into());
        }
        dev.set_selection(Some(&src), self.serial);
        if let Some(old) = self.clip_source.replace(src) {
            old.destroy();
        }
    }

    fn set_primary(&mut self, text: String) {
        self.primary_text = Arc::new(text);
        let (Some(mgr), Some(dev)) = (&self.prim_manager, &self.prim_dev) else { return };
        let src = mgr.create_source(&self.qh, ());
        for mime in TEXT_MIMES {
            src.offer(mime.into());
        }
        dev.set_selection(Some(&src), self.serial);
        if let Some(old) = self.prim_source.replace(src) {
            old.destroy();
        }
    }

    fn copy_selection(&mut self) -> bool {
        let Some(p) = self.focused_pane() else { return false };
        let text = p.term.lock().ok().and_then(|mut t| t.sel_text());
        match text {
            Some(s) if !s.is_empty() => {
                self.set_clipboard(s);
                true
            }
            _ => false,
        }
    }

    /// Read another program's clipboard (or primary selection) into `out`.
    fn fetch_selection(&self, primary: bool, out: &mut Vec<u8>) -> bool {
        let read = if primary {
            let Some((off, mimes)) = self.prim_offer.as_ref() else { return false };
            let Some(mime) = text_mime(mimes) else { return false };
            receive_into(&self.conn, |fd| off.receive(mime.into(), fd), out)
        } else {
            let Some((off, mimes)) = self.clip_offer.as_ref() else { return false };
            let Some(mime) = text_mime(mimes) else { return false };
            receive_into(&self.conn, |fd| off.receive(mime.into(), fd), out)
        };
        read.map_err(|e| eprintln!("[ronsole] paste failed: {e}")).is_ok()
    }

    fn paste(&mut self, primary: bool) {
        // When we own the selection, use our copy: asking the compositor would
        // wait on an event that this same thread has to answer.
        let ours = if primary {
            self.prim_source.is_some() || self.prim_dev.is_none()
        } else {
            self.clip_source.is_some() || self.data_dev.is_none()
        };
        if ours {
            let text = Arc::clone(if primary { &self.primary_text } else { &self.clip_text });
            self.type_text(&text);
        } else {
            let mut buf = std::mem::take(&mut self.paste_buf);
            if self.fetch_selection(primary, &mut buf) {
                // borrows the bytes unless they are not valid UTF-8
                self.type_text(&String::from_utf8_lossy(&buf));
            }
            self.paste_buf = buf;
        }
    }

    fn type_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(p) = self.focused_pane() else { return };
        let bracketed = p.term.lock().map(|t| t.bracketed()).unwrap_or(false);
        let fd = p.pty.fd;
        paste_chunks(text, bracketed, |chunk| pty::write_all(fd, chunk));
        if let Ok(mut t) = p.term.lock() {
            t.to_bottom();
            t.sel_clear();
        }
        self.dirty = true;
    }

    fn menu_action(&mut self, i: usize) {
        self.menu = None;
        match i {
            0 => {
                self.copy_selection();
            }
            1 => self.paste(false),
            2 => self.split(false),
            3 => self.split(true),
            4 => {
                if let Some(id) = self.tabs.get(self.active).map(|t| t.focus) {
                    self.close_pane(id);
                }
            }
            _ => {}
        }
        self.dirty = true;
    }

    // keyboard ----------------------------------------------------------

    fn send_to_focus(&mut self, b: &[u8]) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let Some(p) = self.panes.get(&tab.focus) else { return };
        pty::write_all(p.pty.fd, b);
        if let Ok(mut t) = p.term.lock() {
            t.to_bottom();
            t.sel_clear();
        }
    }

    fn on_key(&mut self, code: u16, pressed: bool) {
        if pressed {
            self.pressed.insert(code);
            self.reset_blink();
            if self.menu.is_some() {
                if code == 1 {
                    self.menu = None;
                    self.dirty = true;
                }
                return;
            }
            if self.try_shortcut(code) {
                self.repeat = None;
                self.arm_timer(0);
                self.dirty = true;
                return;
            }
            if let Some(b) = self.key_bytes(code) {
                self.send_to_focus(&b);
                if self.rep_rate > 0 {
                    self.repeat = Some(code);
                    let delay = (self.rep_delay.max(1) as u64) * 1_000_000;
                    self.arm_timer(delay);
                }
            }
            self.dirty = true;
        } else {
            self.pressed.remove(&code);
            if self.repeat == Some(code) {
                self.repeat = None;
                self.arm_timer(0);
            }
        }
    }

    fn try_shortcut(&mut self, code: u16) -> bool {
        let (ctrl, shift) = (self.mods.ctrl, self.mods.shift);
        if ctrl && code == 15 {
            // ctrl+tab / ctrl+shift+tab
            let n = self.tabs.len();
            if n > 1 {
                self.active = if shift {
                    (self.active + n - 1) % n
                } else {
                    (self.active + 1) % n
                };
                self.follow_tab = true;
                self.relayout();
            }
            return true;
        }
        if ctrl && !shift && code == 11 {
            // ctrl+0: back to 1x glyphs
            if let Some(id) = self.tabs.get(self.active).map(|t| t.focus) {
                self.set_zoom(id, 1);
            }
            return true;
        }
        if !ctrl || !shift {
            return false;
        }
        match code {
            20 => {
                self.new_tab(); // ctrl+shift+t
                true
            }
            17 => {
                // ctrl+shift+w: close pane (or tab when it is the only pane)
                if let Some(id) = self.tabs.get(self.active).map(|t| t.focus) {
                    self.close_pane(id);
                }
                true
            }
            46 => self.copy_selection(), // ctrl+shift+c: copy, else ^C passes on
            47 => {
                self.paste(false); // ctrl+shift+v
                true
            }
            18 => {
                self.split(false); // ctrl+shift+e: split right
                true
            }
            24 => {
                self.split(true); // ctrl+shift+o: split down
                true
            }
            _ => false,
        }
    }

    /// Map an evdev key code to terminal bytes (US layout, no xkb dep).
    fn key_bytes(&self, code: u16) -> Option<Vec<u8>> {
        let (shift, ctrl, alt) = (self.mods.shift, self.mods.ctrl, self.mods.alt);
        let m = 1 + shift as u32 + 2 * alt as u32 + 4 * ctrl as u32;
        let (app, vt52, newline) = self
            .focused_pane()
            .and_then(|p| p.term.lock().ok())
            .map(|t| (t.app_cursor(), t.vt52_mode(), t.newline_mode()))
            .unwrap_or_default();

        let seq: Option<Vec<u8>> = match code {
            1 => Some(vec![0x1b]),
            15 => Some(if shift && !ctrl && !alt { b"\x1b[Z".to_vec() } else { vec![b'\t'] }),
            14 => Some(vec![0x7f]),
            28 | 96 => Some(if newline { b"\r\n".to_vec() } else { vec![b'\r'] }),
            // VT52 mode: up, left, right, down have their own short form
            103 | 105 | 106 | 108 if vt52 => {
                let fin = match code {
                    103 => b'A',
                    105 => b'D',
                    106 => b'C',
                    _ => b'B',
                };
                Some(vec![0x1b, fin])
            }
            // F1-F4 are SS3 P..S in xterm (and in its terminfo entry)
            59..=62 => {
                let fin = char::from(b'P' + (code - 59) as u8);
                Some(if m > 1 { format!("\x1b[1;{m}{fin}") } else { format!("\x1bO{fin}") }.into_bytes())
            }
            57 => Some(vec![if ctrl { 0x00 } else { b' ' }]),
            102..=111 => {
                let (fin, tilde) = match code {
                    102 => (b'H', false),
                    103 => (b'A', false),
                    104 => (b'5', true),
                    105 => (b'D', false),
                    106 => (b'C', false),
                    107 => (b'F', false),
                    108 => (b'B', false),
                    109 => (b'6', true),
                    110 => (b'2', true),
                    111 => (b'3', true),
                    _ => return None,
                };
                let v = if tilde {
                    if m > 1 {
                        format!("\x1b[{};{}~", fin as char, m)
                    } else {
                        format!("\x1b[{}~", fin as char)
                    }
                } else if m > 1 {
                    format!("\x1b[1;{}{}", m, fin as char)
                } else if app {
                    format!("\x1bO{}", fin as char)
                } else {
                    format!("\x1b[{}", fin as char)
                };
                Some(v.into_bytes())
            }
            63..=68 | 87 | 88 => {
                let n = match code {
                    63 => 15,
                    64 => 17,
                    65 => 18,
                    66 => 19,
                    67 => 20,
                    68 => 21,
                    87 => 23,
                    88 => 24,
                    _ => return None,
                };
                Some(
                    if m > 1 {
                        format!("\x1b[{};{}~", n, m)
                    } else {
                        format!("\x1b[{}~", n)
                    }
                    .into_bytes(),
                )
            }
            _ => {
                let (base, shifted): (u8, u8) = match code {
                    2..=11 => (b"1234567890"[(code - 2) as usize], b"!@#$%^&*()"[(code - 2) as usize]),
                    12 => (b'-', b'_'),
                    13 => (b'=', b'+'),
                    // letters follow the physical QWERTY rows
                    16..=25 => (b"qwertyuiop"[(code - 16) as usize], 0),
                    26 => (b'[', b'{'),
                    27 => (b']', b'}'),
                    30..=38 => (b"asdfghjkl"[(code - 30) as usize], 0),
                    39 => (b';', b':'),
                    40 => (b'\'', b'"'),
                    41 => (b'`', b'~'),
                    43 => (b'\\', b'|'),
                    44..=50 => (b"zxcvbnm"[(code - 44) as usize], 0),
                    51 => (b',', b'<'),
                    52 => (b'.', b'>'),
                    53 => (b'/', b'?'),
                    55 => (b'*', b'*'),
                    71 => (b'7', b'7'),
                    72 => (b'8', b'8'),
                    73 => (b'9', b'9'),
                    74 => (b'-', b'-'),
                    75 => (b'4', b'4'),
                    76 => (b'5', b'5'),
                    77 => (b'6', b'6'),
                    78 => (b'+', b'+'),
                    79 => (b'1', b'1'),
                    80 => (b'2', b'2'),
                    81 => (b'3', b'3'),
                    82 => (b'0', b'0'),
                    83 => (b'.', b'.'),
                    86 => (b'<', b'>'),
                    98 => (b'/', b'/'),
                    _ => return None,
                };
                let letter = (16..=25).contains(&code)
                    || (30..=38).contains(&code)
                    || (44..=50).contains(&code);
                let ch = if letter {
                    if shift != self.mods.caps {
                        base.to_ascii_uppercase()
                    } else {
                        base
                    }
                } else if shift {
                    shifted
                } else {
                    base
                };
                if ctrl {
                    if ch.is_ascii_alphabetic()
                        || ch == b' '
                        || ch == b'@'
                        || ch == b'['
                        || ch == b'\\'
                        || ch == b']'
                        || ch == b'^'
                        || ch == b'_'
                    {
                        Some(vec![ch & 0x1f])
                    } else {
                        None
                    }
                } else {
                    Some(vec![ch])
                }
            }
        };
        seq.map(|mut v| {
            if alt && !v.starts_with(&[0x1b]) {
                v.insert(0, 0x1b);
            }
            v
        })
    }

    fn arm_timer(&self, ns: u64) {
        let ts = libc::itimerspec {
            it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
            it_value: libc::timespec {
                tv_sec: (ns / 1_000_000_000) as i64,
                tv_nsec: (ns % 1_000_000_000) as i64,
            },
        };
        unsafe {
            libc::timerfd_settime(self.timer_fd, 0, &ts, std::ptr::null_mut());
        }
    }

    fn on_repeat_fire(&mut self) {
        let Some(code) = self.repeat else { return };
        if !self.pressed.contains(&code) {
            self.repeat = None;
            return;
        }
        if self.menu.is_none() {
            if let Some(b) = self.key_bytes(code) {
                self.send_to_focus(&b);
            }
        }
        if self.rep_rate > 0 {
            self.arm_timer(1_000_000_000 / self.rep_rate.max(1) as u64);
        }
    }

    // epoll / pty output / dead shells -----------------------------------

    fn epoll_add(&self, fd: RawFd) -> bool {
        let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: fd as u64 };
        unsafe { libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_ADD, fd, &mut ev) == 0 }
    }

    fn epoll_del(&self, fd: RawFd) -> bool {
        unsafe { libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut()) == 0 }
    }

    /// Read shell output into its terminal until the pty is drained (the
    /// master is non-blocking). Returns true when data arrived (the caller
    /// marks the frame dirty). EOF or EIO on the master means the shell is
    /// gone and the pane closes.
    fn on_pty_ready(&mut self, fd: RawFd) -> bool {
        let Some(id) = self.panes.iter().find(|(_, p)| p.pty.fd == fd).map(|(i, _)| *i) else {
            return false; // a pane closed earlier in this batch
        };
        let Some(term) = self.panes.get(&id).map(|p| p.term.clone()) else { return false };
        let mut fed = false;
        // Drain in place instead of one read per wakeup: the epoll fires once
        // for the whole batch, so each loop round handles up to ~512 KiB.
        for _ in 0..8 {
            let n = unsafe { libc::read(fd, self.read_buf.as_mut_ptr().cast(), self.read_buf.len()) };
            if n <= 0 {
                let e = io::Error::last_os_error();
                if n < 0 && e.kind() == io::ErrorKind::WouldBlock {
                    break; // drained
                }
                self.remove_pane(id);
                self.close_pane(id);
                self.dirty = true;
                return fed;
            }
            fed = true;
            let resp = {
                let Ok(mut t) = term.lock() else { return fed };
                t.feed(&self.read_buf[..n as usize]);
                std::mem::take(&mut t.resp)
            };
            if !resp.is_empty() {
                pty::write_all(fd, &resp);
            }
            // OSC 52 clipboard from the focused pane
            if self.tabs.get(self.active).is_some_and(|t| t.focus == id) {
                if let Some(s) = term.lock().ok().and_then(|mut t| t.clip.take()) {
                    if !s.is_empty() && s != *self.clip_text {
                        self.set_clipboard(s);
                    }
                }
            }
        }
        fed
    }

    /// Drain pending SIGCHLD notifications and reap every exited shell.
    fn reap_children(&mut self) {
        let size = std::mem::size_of::<libc::signalfd_siginfo>();
        let mut info = unsafe { std::mem::zeroed::<libc::signalfd_siginfo>() };
        loop {
            let n = unsafe { libc::read(self.sigfd, (&raw mut info).cast(), size) };
            if n != size as isize {
                break; // drained (or coalesced: the waitpid loop catches the rest)
            }
        }
        let mut st: libc::c_int = 0;
        let mut reaped: Vec<libc::pid_t> = Vec::new();
        loop {
            let pid = unsafe { libc::waitpid(-1, (&raw mut st).cast(), libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            reaped.push(pid);
        }
        if !reaped.is_empty() {
            self.kill_list.retain(|&(p, _)| !reaped.contains(&p));
        }
    }

    /// Pane shells that were SIGHUP'd: reap them once they exit, and SIGKILL
    /// the rare one that ignores the hangup once the grace period runs out.
    fn check_kill_list(&mut self) {
        let now = Instant::now();
        self.kill_list.retain(|&(pid, at)| {
            if now < at {
                return true;
            }
            unsafe {
                if libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) == 0 {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, std::ptr::null_mut(), 0);
                }
            }
            false
        });
    }
}

// wayland dispatch -------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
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

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_buffer::WlBuffer); // release is never sent for a re-attached buffer
delegate_noop!(App: ignore ZwpPrimarySelectionDeviceManagerV1);
delegate_noop!(App: ignore WpCursorShapeManagerV1);
delegate_noop!(App: ignore WpCursorShapeDeviceV1);
delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);

impl Dispatch<wl_callback::WlCallback, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_callback::WlCallback,
        e: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = e {
            app.frame_pending = false;
        }
    }
}

impl Dispatch<wm::XdgWmBase, ()> for App {
    fn event(
        _: &mut Self,
        p: &wm::XdgWmBase,
        e: wm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wm::Event::Ping { serial } = e {
            p.pong(serial);
        }
    }
}

impl Dispatch<xs::XdgSurface, ()> for App {
    fn event(
        app: &mut Self,
        p: &xs::XdgSurface,
        e: xs::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xs::Event::Configure { serial } = e {
            p.ack_configure(serial);
            app.configured = true;
            let (nw, nh) = app
                .pending
                .map_or((app.w, app.h), |(w, h)| {
                    (if w > 0 { w } else { app.w }, if h > 0 { h } else { app.h })
                });
            app.pending = None;
            if (nw, nh) == (app.w, app.h) && app.frame.valid {
                // Compositors also send a configure whenever focus changes (the
                // toplevel's activate state). The size did not change, so no
                // resize work — and no size bubble — just answer with a commit.
                app.surface.commit();
            } else {
                app.apply_size(nw, nh);
            }
        }
    }
}

impl Dispatch<xt::XdgToplevel, ()> for App {
    fn event(
        app: &mut Self,
        _: &xt::XdgToplevel,
        e: xt::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            xt::Event::Close => app.quit = true,
            xt::Event::Configure { width, height, states } => {
                app.pending = Some((width, height));
                // the state bytes decide what the maximize button does next
                let maximized = u32::from(WEnum::Value(xt::State::Maximized)) as u8;
                app.maximized = states.contains(&maximized);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for App {
    fn event(
        app: &mut Self,
        seat: &wl_seat::WlSeat,
        e: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = e
        {
            if caps.contains(wl_seat::Capability::Pointer) && app.pointer.is_none() {
                let ptr = seat.get_pointer(qh, ());
                if let Some(mgr) = &app.cursor_mgr {
                    app.cursor_dev = Some(mgr.get_pointer(&ptr, qh, ()));
                }
                app.pointer = Some(ptr);
            }
            if caps.contains(wl_seat::Capability::Keyboard) && app.keyboard.is_none() {
                app.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        app: &mut Self,
        ptr: &wl_pointer::WlPointer,
        e: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            wl_pointer::Event::Enter { serial, surface_x, surface_y, .. } => {
                app.enter_serial = serial;
                app.ppx = surface_x as i32;
                app.ppy = surface_y as i32;
                app.update_cursor(app.cursor_at(app.ppx, app.ppy));
                app.dirty = true; // hover highlights follow the pointer in
            }
            wl_pointer::Event::Leave { .. } => {
                // no link highlight or hover tint sticks once the pointer left
                app.ppx = -1;
                app.ppy = -1;
                app.cur_shape = u8::MAX; // the next enter must set it again
                let mut changed = false;
                for &(id, _) in &app.layout {
                    if let Some(p) = app.panes.get(&id) {
                        if let Ok(mut t) = p.term.lock() {
                            changed |= t.clear_link();
                        }
                    }
                }
                if changed
                    || app.tab_bar.hover.is_some()
                    || app.tab_bar.plus_hover
                    || app.tab_bar.win_hover != [false; 3]
                {
                    app.dirty = true; // drop the hover tint too, if there was one
                }
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                app.on_motion(surface_x as i32, surface_y as i32);
            }
            wl_pointer::Event::Button { serial, button, state, .. } => {
                app.serial = serial;
                let pressed = state == WEnum::Value(wl_pointer::ButtonState::Pressed);
                let code = match button {
                    BTN_LEFT => Some(0),
                    BTN_MIDDLE => Some(1),
                    BTN_RIGHT => Some(2),
                    _ => None,
                };
                if code.is_some_and(|b| app.forward_button(b, pressed)) {
                    return;
                }
                match (button, pressed) {
                    (BTN_LEFT, true) => {
                        app.btn1 = true;
                        app.on_left_down(app.ppx, app.ppy);
                    }
                    (BTN_LEFT, false) => {
                        app.btn1 = false;
                        app.on_left_up();
                    }
                    (BTN_MIDDLE, true) => {
                        if let Some(id) = app.pane_at(app.ppx, app.ppy) {
                            if let Some(tab) = app.tabs.get_mut(app.active) {
                                tab.focus = id;
                            }
                            app.paste(true);
                        }
                    }
                    (BTN_RIGHT, true) => {
                        app.menu = Some((app.ppx, app.ppy));
                        app.dirty = true;
                    }
                    _ => {}
                }
            }
            // sideways scrolling only means something over the tab bar
            wl_pointer::Event::Axis { axis: WEnum::Value(axis), value, .. }
                if axis == wl_pointer::Axis::VerticalScroll || app.ppy <= BORDER + TAB_H =>
            {
                app.axis_px += value;
                if ptr.version() < 5 {
                    app.flush_scroll(); // no frame events on old seats
                }
            }
            wl_pointer::Event::AxisValue120 { axis: WEnum::Value(axis), value120 }
                if axis == wl_pointer::Axis::VerticalScroll || app.ppy <= BORDER + TAB_H =>
            {
                app.axis_120 += value120;
            }
            wl_pointer::Event::Frame => app.flush_scroll(),
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        e: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            wl_keyboard::Event::Keymap { fd, .. } => {
                // we use our own built-in US layout; drop the keymap
                drop(fd);
            }
            wl_keyboard::Event::Enter { serial, .. } => {
                app.serial = serial;
                app.focused = true;
                app.reset_blink();
                app.dirty = true;
            }
            // the release of a held key goes to whoever has focus now
            wl_keyboard::Event::Leave { .. } => {
                app.focused = false;
                app.blink_on = true; // the timer stops: do not leave blinking text hidden
                app.pressed.clear();
                app.repeat = None;
                app.arm_timer(0);
                app.mods = Mods::default();
                app.dirty = true;
            }
            wl_keyboard::Event::Key { serial, key, state, .. } => {
                app.serial = serial;
                app.on_key(key as u16, state == WEnum::Value(wl_keyboard::KeyState::Pressed));
            }
            wl_keyboard::Event::Modifiers { serial, mods_depressed, mods_locked, .. } => {
                app.serial = serial;
                app.mods.shift = mods_depressed & 0x1 != 0;
                app.mods.caps = mods_locked & 0x2 != 0;
                app.mods.ctrl = mods_depressed & 0x4 != 0;
                app.mods.alt = mods_depressed & 0x8 != 0;
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                app.rep_rate = rate.max(0) as u32;
                app.rep_delay = delay.max(0) as u32;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpPrimarySelectionDeviceV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &ZwpPrimarySelectionDeviceV1,
        e: zwp_primary_selection_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            zwp_primary_selection_device_v1::Event::DataOffer { offer } => {
                app.pending_offer = Some((offer, Vec::new()));
            }
            zwp_primary_selection_device_v1::Event::Selection { id } => {
                let new = id.map(|o| {
                    let mimes = app
                        .pending_offer
                        .take()
                        .and_then(|(po, m)| (po == o).then_some(m))
                        .unwrap_or_default();
                    (o, mimes)
                });
                if let Some((old, _)) = std::mem::replace(&mut app.prim_offer, new) {
                    old.destroy();
                }
            }
            _ => {}
        }
    }

    // without this wayland-client panics on the first DataOffer event
    event_created_child!(App, ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (ZwpPrimarySelectionOfferV1, ()),
    ]);
}

impl Dispatch<ZwpPrimarySelectionOfferV1, ()> for App {
    fn event(
        app: &mut Self,
        p: &ZwpPrimarySelectionOfferV1,
        e: zwp_primary_selection_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = e {
            if let Some((po, m)) = &mut app.pending_offer {
                if *po == *p {
                    m.push(mime_type);
                }
            }
        }
    }
}

impl Dispatch<ZwpPrimarySelectionSourceV1, ()> for App {
    fn event(
        app: &mut Self,
        src: &ZwpPrimarySelectionSourceV1,
        e: zwp_primary_selection_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            zwp_primary_selection_source_v1::Event::Send { fd, .. } => {
                send_text(fd, app.primary_text.clone());
            }
            zwp_primary_selection_source_v1::Event::Cancelled => {
                if let Some(s) = app.prim_source.take_if(|s| s.id() == src.id()) {
                    s.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_data_device::WlDataDevice,
        e: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            wl_data_device::Event::DataOffer { id } => app.clip_pending = Some((id, Vec::new())),
            wl_data_device::Event::Selection { id } => {
                let new = id.map(|o| {
                    let mimes = app
                        .clip_pending
                        .take()
                        .and_then(|(po, m)| (po == o).then_some(m))
                        .unwrap_or_default();
                    (o, mimes)
                });
                if let Some((old, _)) = std::mem::replace(&mut app.clip_offer, new) {
                    old.destroy();
                }
            }
            // drag and drop is not supported: release its offer
            wl_data_device::Event::Enter { id: Some(o), .. } => {
                app.clip_pending = None;
                o.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for App {
    fn event(
        app: &mut Self,
        p: &wl_data_offer::WlDataOffer,
        e: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = e {
            if let Some((po, m)) = &mut app.clip_pending {
                if *po == *p {
                    m.push(mime_type);
                }
            }
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for App {
    fn event(
        app: &mut Self,
        src: &wl_data_source::WlDataSource,
        e: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            wl_data_source::Event::Send { fd, .. } => send_text(fd, app.clip_text.clone()),
            wl_data_source::Event::Cancelled => {
                if let Some(s) = app.clip_source.take_if(|s| s.id() == src.id()) {
                    s.destroy();
                }
            }
            _ => {}
        }
    }
}

// main -------------------------------------------------------------------

fn main() -> Result<(), Box<dyn Error>> {
    // set before any thread starts; every shell inherits these
    unsafe {
        std::env::set_var("TERM", "xterm-256color");
        std::env::set_var("COLORTERM", "truecolor");
    }

    // only short-lived helper threads exist and they barely allocate: one
    // arena avoids glibc reserving a second 64 MiB heap
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }

    // a portable binary: on the first run (or after it moved) the menu entry,
    // the icon and the uninstaller in ~/Documents are written — before the
    // connection, so a double-clicked binary is integrated even if this
    // launch later fails for other reasons
    desktop::integrate();

    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();
    let qh2 = qh.clone();

    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=5, ())?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=2, ())?;
    let base: wm::XdgWmBase = globals.bind(&qh, 1..=2, ())?;
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=8, ())?;
    let psm: Option<ZwpPrimarySelectionDeviceManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let ddm: Option<wl_data_device_manager::WlDataDeviceManager> = globals.bind(&qh, 1..=3, ()).ok();
    // pointer shapes: the compositor's theme when it serves cursor-shape-v1,
    // our own bitmaps otherwise
    let cursor_mgr: Option<WpCursorShapeManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let cursors = match (&cursor_mgr, FbCursors::new(&shm, &compositor, &qh)) {
        (Some(_), _) => None, // the protocol is there: it needs no bitmaps
        (None, Ok(fb)) => Some(fb),
        (None, Err(e)) => {
            eprintln!("[ronsole] no cursor-shape and no fallback cursors: {e}");
            None
        }
    };
    // no xdg-decoration request: the window is decorated by us (see App)

    let surface = compositor.create_surface(&qh, ());
    let top = base.get_xdg_surface(&surface, &qh, ()).get_toplevel(&qh, ());
    top.set_app_id("ronsole".into());
    top.set_title("Ronsole".into());
    top.set_min_size(360, 240);

    let timer_fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
    if timer_fd < 0 {
        return Err("timerfd_create failed".into());
    }

    // SIGCHLD becomes an fd, so exited shells are reaped from the main loop
    // with no reaper threads. It must be blocked before the first pane forks;
    // the fork child resets its own mask (see pty.rs).
    let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
    let sigfd = unsafe {
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGCHLD);
        libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
        libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC)
    };
    if sigfd < 0 {
        return Err("signalfd failed".into());
    }
    let sigfd_f = unsafe { OwnedFd::from_raw_fd(sigfd) };

    let ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if ep < 0 {
        return Err("epoll_create1 failed".into());
    }
    let ep = unsafe { OwnedFd::from_raw_fd(ep) };
    let epfd = ep.as_raw_fd();

    let buf = Buf::new(&shm, &qh, DEFAULT_W as usize * DEFAULT_H as usize * 4)?;
    let mut app = App {
        conn: conn.clone(),
        qh,
        surface,
        top,
        seat: seat.clone(),
        maximized: false,
        shm,
        buf,
        frame: Frame::default(),
        frame_pending: false,
        sync_since: None,
        focused: false,
        blink_on: true,
        blink_at: Instant::now(),
        w: DEFAULT_W,
        h: DEFAULT_H,
        configured: false,
        pending: None,
        pointer: None,
        keyboard: None,
        cursor_mgr,
        cursor_dev: None,
        cursors,
        enter_serial: 0,
        cur_shape: u8::MAX,
        data_manager: ddm,
        data_dev: None,
        clip_source: None,
        clip_offer: None,
        clip_pending: None,
        clip_text: Arc::default(),
        paste_buf: Vec::new(),
        prim_manager: psm,
        prim_dev: None,
        prim_source: None,
        prim_offer: None,
        pending_offer: None,
        epfd,
        sigfd,
        kill_list: Vec::new(),
        read_buf: vec![0; READ_BUF],
        flash: None,
        panes: HashMap::new(),
        tabs: Vec::new(),
        active: 0,
        next_id: 1,
        mods: Mods::default(),
        pressed: HashSet::new(),
        repeat: None,
        rep_rate: 25,
        rep_delay: 400,
        timer_fd,
        ppx: 0,
        ppy: 0,
        btn1: false,
        axis_acc: 0.0,
        axis_px: 0.0,
        axis_120: 0,
        acc_120: 0,
        mouse_held: None,
        mouse_cell: (0, 0),
        drag: None,
        sel_pane: None,
        last_click: None,
        menu: None,
        serial: 0,
        primary_text: Arc::default(),
        click_only: false,
        layout: Vec::new(),
        handles: Vec::new(),
        tab_bar: TabBar::default(),
        follow_tab: true,
        dirty: false,
        quit: false,
    };

    if let Some(mgr) = &app.prim_manager {
        app.prim_dev = Some(mgr.get_device(&seat, &qh2, ()));
    }
    match &app.data_manager {
        Some(mgr) => app.data_dev = Some(mgr.get_data_device(&seat, &qh2, ())),
        None => eprintln!("[ronsole] compositor has no clipboard support"),
    }

    let wl_fd = conn.backend().poll_fd().as_raw_fd();
    if !app.epoll_add(wl_fd) || !app.epoll_add(app.sigfd) || !app.epoll_add(timer_fd) {
        return Err("epoll_ctl failed".into());
    }

    app.surface.commit();
    app.new_tab();

    while !app.quit {
        queue.dispatch_pending(&mut app)?;
        if app.dirty && !app.quit && app.draw() {
            app.dirty = false;
        }
        conn.flush()?;

        if app.quit {
            break;
        }

        let Some(guard) = queue.prepare_read() else {
            continue;
        };

        let mut evs = [libc::epoll_event { events: 0, u64: 0 }; MAX_EPOLL_EVENTS];
        let n = unsafe { libc::epoll_wait(epfd, evs.as_mut_ptr(), MAX_EPOLL_EVENTS as i32, app.timeout_ms()) };

        if n < 0 {
            drop(guard);
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("epoll_wait failed: {err}").into());
        }

        let ready = &evs[..n as usize];
        let has = |fd: RawFd| ready.iter().any(|e| e.u64 == fd as u64);

        // shell output, shell exits and the key repeat timer, without the
        // wayland fd, are handled first
        let mut fed = false;
        for &e in ready {
            let fd = e.u64 as RawFd;
            if fd == wl_fd {
                continue;
            }
            if fd == app.sigfd {
                app.reap_children();
            } else if fd == timer_fd {
                let mut v: u64 = 0;
                unsafe {
                    let _ = libc::read(timer_fd, (&raw mut v).cast(), 8);
                }
                if v > 0 {
                    app.on_repeat_fire();
                }
            } else {
                fed |= app.on_pty_ready(fd);
            }
        }

        if has(wl_fd) {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            drop(guard);
        }
        // handle focus loss and key releases before the repeat timer
        queue.dispatch_pending(&mut app)?;
        app.on_timers();

        if fed {
            app.dirty = true; // shell output arrived
        }
    }

    // SIGHUP all panes so fish exits cleanly
    let ids: Vec<u32> = app.panes.keys().copied().collect();
    for id in ids {
        app.remove_pane(id);
    }
    drop(app);
    drop(sigfd_f);
    drop(ep);
    unsafe {
        libc::close(timer_fd);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_titles_elide_in_the_middle() {
        assert_eq!(elide_middle("short", 17), "short");
        assert_eq!(elide_middle("Some very long tab name", 17), "Some ve...ab name");
    }

    #[test]
    fn pasted_text_cannot_inject_escapes() {
        assert_eq!(pasted("a\r\nb\x1b[201~", true), b"\x1b[200~a\rb[201~\x1b[201~");
        assert_eq!(pasted("x\ry\nz\t\u{9b}", false), b"x\ry\rz\t");
    }

    fn pasted(text: &str, bracketed: bool) -> Vec<u8> {
        let mut out = Vec::new();
        paste_chunks(text, bracketed, |c| out.extend_from_slice(c));
        out
    }

    #[test]
    fn long_pastes_are_chunked_without_loss() {
        let text = "ab€".repeat(5000);
        assert_eq!(pasted(&text, false), text.as_bytes());
    }

    #[test]
    fn fallback_cursor_masks() {
        let arrow = cursor_mask(0);
        assert!(arrow[2][2]); // the tip is at the hotspot
        assert!(!arrow[0][0]);
        for i in 1..CUR_N {
            let m = cursor_mask(i);
            assert!(m[12][12], "cursor {i} is not centred");
        }
        let ns = cursor_mask(1);
        assert!(ns[0][12] && ns[23][12] && !ns[0][11]);
        let ew = cursor_mask(2);
        assert!(ew[12][0] && ew[12][23] && !ew[11][0]);
        let nwse = cursor_mask(3);
        assert!(nwse[2][2] && nwse[21][21] && !nwse[2][21] && !nwse[21][2]);
        let nesw = cursor_mask(4);
        assert!(nesw[2][21] && nesw[21][2] && !nesw[2][2] && !nesw[21][21]);
    }

    #[test]
    fn fallback_cursor_pixels() {
        let s = CUR_SZ as usize;
        let mut px = vec![0u32; s * s * CUR_N];
        draw_cursors(&mut px);
        for i in 0..CUR_N {
            let region = &px[i * s * s..(i + 1) * s * s];
            assert!(region.contains(&0xFFFF_FFFF), "cursor {i} has no white");
            assert!(region.contains(&0xFF00_0000), "cursor {i} has no outline");
            assert!(region.contains(&0), "cursor {i} has no transparency");
        }
    }


}
