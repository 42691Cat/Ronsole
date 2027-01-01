//! terminal emulator: cell grid, bounded scrollback of 1000 lines, UTF-8, CSI/OSC handling, selection.
//! The screen is a VecDeque of exactly `rows` rows; anything scrolled off the
//! top moves into `hist`. Scrollback rows are run-length encoded into one
//! growable slab (`Vec<Run>`) instead of one `Vec<Cell>` allocation per row:
//! a row costs its number of runs (8 bytes each), and since the scrollback is
//! capped the slab is bounded. Rows evicted from the scrollback leave garbage
//! runs behind, which `compact` reclaims once they dominate. Decoding into a
//! per-Term scratch buffer happens only in `line()`, when a scrolled-back band
//! is drawn or the selection is read.
//!
//! Rendering decides "did this band change" through per-row content versions
//! instead of hashing every cell: any write to a row bumps its version from a
//! global counter, so `Band::key` is O(1). Rows keep their version when they
//! move (scrolling), so a band whose row was replaced always re-keys.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::font::{self, Canvas, Rect};

pub const HISTORY: usize = 1000;
pub const MAX_COLS: usize = 500;
pub const MAX_ROWS: usize = 300;
const MAX_OSC: usize = 512 * 1024; // longest OSC (52 clipboard); longer ones are ignored
const OSC_KEEP: usize = 512; // parser buffer kept between sequences; titles fit in this
// compaction kicks in when the evicted runs are a large share of the slab
const COMPACT_MIN: u32 = 1024;
// top bit of a row version: every cell of the row equals its first cell
const V_UNIFORM: u32 = 1 << 31;

// attribute bits
pub const A_BOLD: u8 = 1;
pub const A_UNDER: u8 = 2;
pub const A_REV: u8 = 4;
pub const A_WIDE: u8 = 8;
pub const A_CONT: u8 = 16;
pub const A_BLINK: u8 = 32;
pub const A_DIM: u8 = 64;
pub const A_HIDDEN: u8 = 128;

// line sizes (DECSWL / DECDWL / DECDHL)
const L_SINGLE: u8 = 0;
const L_WIDE: u8 = 1;
const L_TOP: u8 = 2;
const L_BOTTOM: u8 = 3;

// colors 253/254 mean "terminal default"
pub const DEF_FG: u8 = 253;
pub const DEF_BG: u8 = 254;

// mode bits
const M_WRAP: u32 = 1;
const M_CURSOR: u32 = 2;
const M_ALT: u32 = 4;
const M_BRACKET: u32 = 8;
const M_APPCUR: u32 = 16;
const M_ORIGIN: u32 = 32;
const M_MOUSE_BTN: u32 = 64;
const M_MOUSE_DRAG: u32 = 128;
const M_MOUSE_ANY: u32 = 256;
const M_MOUSE_SGR: u32 = 512;
const M_SYNC: u32 = 1024;
const M_INSERT: u32 = 2048;
const M_NEWLINE: u32 = 4096;
const M_REVSCR: u32 = 8192;
const M_VT52: u32 = 16384;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_heaps() {
    unsafe { libc::malloc_trim(0) };
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim_heaps() {}

/// One screen cell, 6 bytes. The code point needs 21 bits, so it is stored in
/// three bytes; with only byte fields there is no alignment padding.
#[derive(Clone, Copy, PartialEq)]
pub struct Cell {
    ch: [u8; 3],
    pub fg: u8,
    pub bg: u8,
    pub at: u8,
}

const _: () = assert!(std::mem::size_of::<Cell>() == 6);

impl Cell {
    pub const fn new(ch: u32, fg: u8, bg: u8, at: u8) -> Self {
        let [a, b, c, _] = ch.to_le_bytes();
        Self { ch: [a, b, c], fg, bg, at }
    }

    pub const fn blank(fg: u8, bg: u8) -> Self {
        Self::new(b' ' as u32, fg, bg, 0)
    }

    #[inline]
    pub const fn ch(self) -> u32 {
        u32::from_le_bytes([self.ch[0], self.ch[1], self.ch[2], 0])
    }
}

/// A run of `count` identical cells: one entry of the scrollback slab.
#[derive(Clone, Copy)]
struct Run {
    count: u16,
    cell: Cell,
}

/// A scrollback row: a range of runs in the slab plus its flags. 16 bytes
/// instead of a `Vec` header plus a separate allocation per row.
#[derive(Clone, Copy)]
struct HistRow {
    first: u32,
    runs: u32,
    wrapped: bool,
    size: u8,
    ver: u32,  // content version, copied from the screen row
    blink: bool,
}

pub struct Row {
    pub c: Vec<Cell>,
    pub wrapped: bool, // autowrap continued this line onto the next row
    size: u8,          // L_*
    ver: u32,          // content version; bumped by every write
    blink: bool,       // some cell has A_BLINK (sticky: keys the blink phase in)
    wide: bool,        // some cell is wide/continuation (sticky: disables the parser fast path)
}

impl Row {
    fn new(cols: usize, fg: u8, bg: u8) -> Row {
        Row { c: vec![Cell::blank(fg, bg); cols], wrapped: false, size: L_SINGLE, ver: 0, blink: false, wide: false }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum St {
    Ground,
    Esc,
    Esc2,
    EscHash,
    EscSkip, // other ESC + intermediate: swallow up to the final byte
    Vt52Row,
    Vt52Col,
    Csi,
    Osc,
    OscEsc,
    Str,
    StrEsc,
}

/// What DECSC (ESC 7) remembers.
#[derive(Clone, Copy)]
struct Saved {
    x: usize,
    y: usize,
    fg: u8,
    bg: u8,
    at: u8,
    origin: bool,
    wrap_next: bool,
    g0gfx: bool,
    g1gfx: bool,
    g1on: bool,
}

const SAVED_DEFAULT: Saved = Saved {
    x: 0,
    y: 0,
    fg: DEF_FG,
    bg: DEF_BG,
    at: 0,
    origin: false,
    wrap_next: false,
    g0gfx: false,
    g1gfx: false,
    g1on: false,
};

pub struct Term {
    pub cols: usize,
    pub rows: usize,
    lines: VecDeque<Row>,
    hist: VecDeque<HistRow>,
    slab: Vec<Run>,       // runs of every scrollback row, oldest first
    dead: u32,            // runs at the front of the slab belonging to evicted rows
    ctr: u32,             // source of fresh row content versions
    scratch: Vec<Cell>,   // one decoded scrollback row, reused per read
    pub x: usize,
    pub y: usize,
    saved: Saved,
    fg: u8,
    bg: u8,
    at: u8,
    top: usize,
    bot: usize,
    modes: u32,
    tabs: Vec<bool>,
    pub view: usize, // rows scrolled back (0 = live screen)
    /// Full-screen lines scrolled up since the last render. The renderer
    /// blits the pane pixels instead of redrawing every band; consumed by
    /// the draw code, which resets it to 0.
    pub scrolled: i32,
    /// The last column was just written; the cursor stays on it and wraps
    /// only when the next character arrives (VT100 behaviour).
    wrap_next: bool,
    last: u32,   // last printed character, for REP
    vt52_row: u8, // row byte of a pending VT52 ESC Y
    pub sel: Option<((usize, usize), (usize, usize))>, // (anchor, head) as (col, line), lines counted from the oldest scrollback row
    pub title: Option<Arc<str>>, // shared, so hashing a tab title needs no allocation
    pub resp: Vec<u8>, // replies the app must write to the pty
    pub clip: Option<String>, // OSC 52 payload
    pub zoom: u8, // glyph scale: 1 = normal, 2 = ctrl+wheel zoom
    link: Option<(usize, usize, usize)>, // URL under the pointer: line, first col, last col
    // parser
    st: St,
    params: [u32; 16],
    npar: usize,
    subpar: u16, // bit i: params[i] followed a ':' rather than a ';'
    privq: u8,
    inter: u8,
    utf: u32,
    utfn: u8,
    osc: Vec<u8>,
    osc_overflow: bool,
    esc2: u8,
    g0gfx: bool,
    g1gfx: bool,
    g1on: bool,
    alt: Option<(VecDeque<Row>, usize, usize, u8, u8, u8)>,
}

impl Term {
    pub fn new(cols: usize, rows: usize) -> Term {
        let cols = cols.clamp(2, MAX_COLS);
        let rows = rows.clamp(1, MAX_ROWS);
        let lines: VecDeque<Row> = (0..rows).map(|_| Row::new(cols, DEF_FG, DEF_BG)).collect();
        let tabs: Vec<bool> = (0..cols).map(|i| i % 8 == 0).collect();
        Term {
            cols,
            rows,
            lines,
            hist: VecDeque::with_capacity(64),
            slab: Vec::new(),
            dead: 0,
            ctr: 1,
            scratch: Vec::new(),
            x: 0,
            y: 0,
            saved: SAVED_DEFAULT,
            fg: DEF_FG,
            bg: DEF_BG,
            at: 0,
            top: 0,
            bot: rows - 1,
            modes: M_WRAP | M_CURSOR,
            tabs,
            view: 0,
            scrolled: 0,
            wrap_next: false,
            last: 0,
            vt52_row: 0,
            sel: None,
            title: None,
            resp: Vec::new(),
            clip: None,
            zoom: 1,
            link: None,
            st: St::Ground,
            params: [0; 16],
            npar: 0,
            subpar: 0,
            privq: 0,
            inter: 0,
            utf: 0,
            utfn: 0,
            osc: Vec::new(),
            osc_overflow: false,
            esc2: 0,
            g0gfx: false,
            g1gfx: false,
            g1on: false,
            alt: None,
        }
    }

    // input ------------------------------------------------------------

    /// A fresh row-content version: band keys are versions, not cell hashes.
    fn bump(&mut self) -> u32 {
        let v = self.ctr;
        self.ctr = (self.ctr + 1) & !V_UNIFORM;
        v
    }

    pub fn feed(&mut self, b: &[u8]) {
        let mut i = 0;
        while i < b.len() {
            // plain printable runs in the ground state skip the per-byte state
            // machine and the per-character wrap/insert/wide checks
            if self.st == St::Ground && self.utfn == 0 && !self.wrap_next && self.modes & M_INSERT == 0 {
                let mut j = i;
                while j < b.len() && b[j].wrapping_sub(0x20) < 0x5f {
                    j += 1;
                }
                if j - i >= 2 {
                    let n = self.put_run(&b[i..j]);
                    if n > 0 {
                        i += n; // only what fit; the rest wraps via step()
                        continue;
                    }
                }
            }
            self.step(b[i]);
            i += 1;
        }
    }

    /// Bulk-write a run of plain printable bytes; returns how many were
    /// written (0 = the caller falls back to the per-character path). Most
    /// conditions (ground state, no wrap pending, no insert mode) were checked
    /// by the caller; rows that ever held a wide cell or a charset mapping
    /// also fall back. Bytes past the line's end are left to the per-character
    /// path, which wraps properly.
    fn put_run(&mut self, bytes: &[u8]) -> usize {
        let gfx = if self.g1on { self.g1gfx } else { self.g0gfx };
        if gfx || self.lines[self.y].size != L_SINGLE || self.lines[self.y].wide {
            return 0;
        }
        let width = self.cols;
        if self.x >= width {
            return 0; // a stale cursor past the margin is put()'s job to clamp
        }
        let n = bytes.len().min(width - self.x);
        let v = self.bump();
        let (fg, bg, at) = (self.fg, self.bg, self.at);
        let blink = at & A_BLINK != 0;
        let x = self.x;
        {
            let row = &mut self.lines[self.y];
            for (k, &c) in bytes[..n].iter().enumerate() {
                // Cell::new(u32::from(c), ..) without the per-character packing
                row.c[x + k] = Cell { ch: [c, 0, 0], fg, bg, at };
            }
            row.ver = v;
            if blink {
                row.blink = true;
            }
        }
        self.last = u32::from(bytes[n - 1]);
        self.x += n;
        if self.x >= width {
            self.x = width - 1;
            self.wrap_next = self.modes & M_WRAP != 0;
        }
        n
    }

    /// C0 controls. They act immediately, even in the middle of an ESC or CSI
    /// sequence, which then carries on.
    fn control(&mut self, c: u8) {
        match c {
            0x08 => {
                self.x = self.x.saturating_sub(1);
                self.wrap_next = false;
            }
            0x09 => self.tab_fwd(),
            0x0a..=0x0c => {
                if self.modes & M_NEWLINE != 0 {
                    self.x = 0;
                }
                self.linefeed();
            }
            0x0d => {
                self.x = 0;
                self.wrap_next = false;
            }
            0x0e => self.g1on = true,
            0x0f => self.g1on = false,
            _ => {}
        }
    }

    fn step(&mut self, c: u8) {
        let in_sequence = matches!(
            self.st,
            St::Esc | St::Esc2 | St::EscHash | St::EscSkip | St::Vt52Row | St::Vt52Col | St::Csi
        );
        if in_sequence && (c < 0x20 || c == 0x7f) {
            match c {
                0x1b => self.st = St::Esc,
                0x18 | 0x1a => self.st = St::Ground, // CAN / SUB abort the sequence
                _ => self.control(c),
            }
            return;
        }
        match self.st {
            St::Ground => {
                // printable ASCII and UTF-8 bytes first: the common case
                if c >= 0x20 && c != 0x7f {
                    self.print(c);
                    return;
                }
                if c < 0x80 {
                    self.utfn = 0; // an unfinished UTF-8 sequence is dropped
                }
                if c == 0x1b {
                    self.st = St::Esc;
                } else {
                    self.control(c); // c < 0x20 or 0x7f
                }
            }
            St::Esc if self.modes & M_VT52 != 0 => self.vt52(c),
            St::Esc => {
                self.st = St::Ground;
                match c {
                    b'[' => {
                        self.params = [0; 16];
                        self.npar = 0;
                        self.subpar = 0;
                        self.privq = 0;
                        self.inter = 0;
                        self.st = St::Csi;
                    }
                    b']' => {
                        self.osc.clear();
                        self.osc_overflow = false;
                        self.st = St::Osc;
                    }
                    b'P' | b'_' | b'^' | b'X' => self.st = St::Str,
                    b'(' | b')' => {
                        self.esc2 = c;
                        self.st = St::Esc2;
                    }
                    b'#' => self.st = St::EscHash,
                    0x20..=0x2f => self.st = St::EscSkip,
                    b'7' => self.save(),
                    b'8' => self.restore(),
                    b'D' => self.linefeed(),
                    b'E' => {
                        self.x = 0;
                        self.linefeed();
                    }
                    b'M' => self.reverse_linefeed(),
                    b'H' => {
                        if self.x < self.tabs.len() {
                            self.tabs[self.x] = true;
                        }
                    }
                    b'Z' => self.resp.extend_from_slice(b"\x1b[?6c"),
                    b'c' => self.reset(),
                    _ => {}
                }
            }
            St::Esc2 => {
                self.st = St::Ground;
                let gfx = c == b'0';
                if self.esc2 == b'(' {
                    self.g0gfx = gfx;
                } else {
                    self.g1gfx = gfx;
                }
            }
            St::EscHash => {
                self.st = St::Ground;
                match c {
                    b'3' => self.set_line_size(L_TOP),
                    b'4' => self.set_line_size(L_BOTTOM),
                    b'5' => self.set_line_size(L_SINGLE),
                    b'6' => self.set_line_size(L_WIDE),
                    b'8' => self.alignment_test(),
                    _ => {}
                }
            }
            St::EscSkip => {
                if !(0x20..=0x2f).contains(&c) {
                    self.st = St::Ground;
                }
            }
            St::Vt52Row => {
                self.vt52_row = c;
                self.st = St::Vt52Col;
            }
            St::Vt52Col => {
                self.st = St::Ground;
                // an out-of-range row leaves the row unchanged, a column is clamped
                let row = usize::from(self.vt52_row.saturating_sub(32));
                if row < self.rows {
                    self.y = row;
                }
                self.x = usize::from(c.saturating_sub(32)).min(self.line_width() - 1);
                self.wrap_next = false;
            }
            St::Csi => match c {
                b'0'..=b'9' => {
                    let p = self.npar.min(15);
                    self.params[p] = (self.params[p] * 10 + u32::from(c - b'0')).min(65535);
                }
                b';' | b':' => {
                    self.npar = (self.npar + 1).min(15);
                    if c == b':' {
                        self.subpar |= 1 << self.npar;
                    }
                }
                b'?' | b'<' | b'=' | b'>' => self.privq = c,
                0x20..=0x2f => self.inter = c,
                0x40..=0x7e => {
                    self.st = St::Ground;
                    self.csi(c);
                }
                _ => {}
            },
            St::Osc => match c {
                0x07 => {
                    self.st = St::Ground;
                    self.osc_done();
                }
                0x1b => self.st = St::OscEsc,
                0x18 | 0x1a => self.st = St::Ground,
                _ => {
                    if self.osc.len() < MAX_OSC {
                        self.osc.push(c);
                    } else {
                        self.osc_overflow = true; // never act on half a payload
                    }
                }
            },
            St::OscEsc => {
                self.st = St::Ground;
                if c != b'\\' {
                    self.st = St::Esc;
                    self.step(c); // re-dispatch (ESC followed by something else)
                } else {
                    self.osc_done();
                }
            }
            St::Str => {
                if c == 0x1b {
                    self.st = St::StrEsc;
                }
            }
            St::StrEsc => {
                self.st = if c == b'\\' { St::Ground } else { St::Str };
            }
        }
    }

    fn print(&mut self, c: u8) {
        if c < 0x80 {
            self.utfn = 0; // an unfinished UTF-8 sequence is dropped
            self.put(u32::from(c));
            return;
        }
        if self.utfn == 0 {
            let (n, mask) = match c {
                0xC2..=0xDF => (1u8, 0x1Fu32),
                0xE0..=0xEF => (2, 0x0F),
                0xF0..=0xF4 => (3, 0x07),
                _ => return,
            };
            self.utf = u32::from(c) & mask;
            self.utfn = n;
        } else if c & 0xC0 == 0x80 {
            self.utf = (self.utf << 6) | u32::from(c & 0x3F);
            self.utfn -= 1;
            if self.utfn == 0 {
                let ch = self.utf;
                self.utf = 0;
                self.put(ch);
            }
        } else {
            // truncated sequence: this byte may start the next one
            self.utfn = 0;
            self.print(c);
        }
    }

    fn put(&mut self, mut ch: u32) {
        let gfx = if self.g1on { self.g1gfx } else { self.g0gfx };
        if gfx && (0x60..=0x7e).contains(&ch) {
            ch = dec_char(ch as u8);
        }
        self.put_mapped(ch);
    }

    /// Write a character that has already been through the charset mapping.
    fn put_mapped(&mut self, ch: u32) {
        let w = font::char_width(ch);
        if w == 0 {
            return;
        }
        if self.wrap_next {
            self.wrap_next = false;
            self.soft_wrap();
        }
        let mut width = self.line_width();
        self.x = self.x.min(width - 1);
        if self.x + w > width {
            if self.modes & M_WRAP != 0 {
                self.soft_wrap();
                width = self.line_width();
            } else {
                self.x = width.saturating_sub(w);
            }
        }
        let at = self.at | if w == 2 { A_WIDE } else { 0 };
        let v = self.bump();
        {
            let x = self.x;
            let row = &mut self.lines[self.y];
            if self.modes & M_INSERT != 0 && x + w <= width {
                row.c[x..width].rotate_right(w);
            }
            if x + w >= width {
                row.wrapped = false; // set again only if the text really continues
            }
            // overwriting one half of a wide character removes the other half
            if x > 0 && row.c[x].at & A_CONT != 0 {
                row.c[x - 1] = Cell::blank(self.fg, self.bg);
            }
            if row.c.get(x + w).is_some_and(|c| c.at & A_CONT != 0) {
                row.c[x + w] = Cell::blank(self.fg, self.bg);
            }
            row.c[x] = Cell::new(ch, self.fg, self.bg, at);
            if w == 2 && x + 1 < self.cols {
                row.c[x + 1] = Cell::new(b' ' as u32, self.fg, self.bg, at | A_CONT);
            }
            row.ver = v;
            if w == 2 {
                row.wide = true; // no bulk fast path for this row any more
            }
            if at & A_BLINK != 0 {
                row.blink = true;
            }
        }
        self.last = ch;
        self.x += w;
        if self.x >= width {
            self.x = width - 1;
            self.wrap_next = self.modes & M_WRAP != 0;
        }
    }

    /// Usable columns of the cursor line: double-width lines hold half.
    fn line_width(&self) -> usize {
        if self.lines[self.y].size == L_SINGLE { self.cols } else { (self.cols / 2).max(1) }
    }

    /// Whether line `y` (counted like a selection) is drawn double width.
    pub fn is_double(&self, y: usize) -> bool {
        let size = match y.checked_sub(self.hist.len()) {
            Some(screen) => self.lines.get(screen).map(|r| r.size),
            None => self.hist.get(y).map(|r| r.size),
        };
        size.is_some_and(|s| s != L_SINGLE)
    }

    fn set_line_size(&mut self, size: u8) {
        self.lines[self.y].size = size;
        self.x = self.x.min(self.line_width() - 1);
        self.wrap_next = false;
    }

    /// DECALN: fill the screen with 'E' to check its geometry.
    fn alignment_test(&mut self) {
        let v = self.bump();
        for row in &mut self.lines {
            row.c.fill(Cell::new(b'E' as u32, DEF_FG, DEF_BG, 0));
            row.wrapped = false;
            row.size = L_SINGLE;
            row.ver = v;
            row.blink = false;
            row.wide = false;
        }
        self.top = 0;
        self.bot = self.rows - 1;
        self.x = 0;
        self.y = 0;
        self.wrap_next = false;
    }

    fn vt52(&mut self, c: u8) {
        self.st = St::Ground;
        match c {
            b'A' => self.y = self.y.saturating_sub(1),
            b'B' => self.y = (self.y + 1).min(self.rows - 1),
            b'C' => self.x = (self.x + 1).min(self.line_width() - 1),
            b'D' => self.x = self.x.saturating_sub(1),
            b'F' => self.g0gfx = true,
            b'G' => self.g0gfx = false,
            b'H' => (self.x, self.y) = (0, 0),
            b'I' => self.reverse_linefeed(),
            b'J' => {
                self.el(self.x, self.cols);
                self.erase_lines(self.y + 1..self.rows);
            }
            b'K' => self.el(self.x, self.cols),
            b'Y' => self.st = St::Vt52Row,
            b'Z' => self.resp.extend_from_slice(b"\x1b/Z"),
            b'<' => self.modes.set_bit(M_VT52, false),
            _ => {}
        }
        if matches!(c, b'A' | b'B' | b'C' | b'D' | b'H') {
            self.wrap_next = false;
        }
    }

    fn reverse_linefeed(&mut self) {
        self.wrap_next = false;
        if self.y == self.top {
            self.scroll_down(1);
        } else {
            self.y = self.y.saturating_sub(1);
        }
    }

    fn tab_fwd(&mut self) {
        self.wrap_next = false;
        let last = self.line_width() - 1;
        let mut nx = self.x + 1;
        while nx < last && !self.tabs.get(nx).copied().unwrap_or(false) {
            nx += 1;
        }
        self.x = nx.min(last);
    }

    fn tab_back(&mut self, n: usize) {
        for _ in 0..n {
            let mut nx = self.x.saturating_sub(1);
            while nx > 0 && !self.tabs.get(nx).copied().unwrap_or(false) {
                nx -= 1;
            }
            self.x = nx;
        }
        self.wrap_next = false;
    }

    fn soft_wrap(&mut self) {
        self.lines[self.y].wrapped = true;
        self.x = 0;
        self.linefeed();
    }

    fn linefeed(&mut self) {
        self.wrap_next = false;
        if self.y == self.bot {
            self.scroll_up(1);
        } else if self.y + 1 < self.rows {
            self.y += 1;
        }
    }

    /// A scrolled-off row, RLE-encoded into the slab in one pass: identical
    /// cells merge into runs, so the memory cost is the number of runs, not of
    /// cells; an unwrapped row's trailing blank run is dropped outright
    /// (decoding pads with blanks). Once the scrollback is full, the evicted
    /// row's runs stay behind as garbage until `compact` reclaims them.
    fn push_hist(&mut self, r: &Row) {
        let first = self.slab.len() as u32;
        let cells = &r.c;
        let mut i = 0;
        while i < cells.len() {
            let cell = cells[i];
            let mut n = 1;
            while i + n < cells.len() && cells[i + n] == cell && n < u16::MAX as usize {
                n += 1;
            }
            self.slab.push(Run { count: n as u16, cell });
            i += n;
        }
        if !r.wrapped && self.slab.len() > first as usize {
            let last = self.slab.len() - 1;
            if is_blank(&self.slab[last].cell) {
                self.slab.truncate(last); // the row's padding, not content
            }
        }
        if self.hist.len() >= HISTORY
            && let Some(h) = self.hist.pop_front()
        {
            self.dead += h.runs;
            // keep the selection and the link highlight on the same text
            if let Some((a, b)) = &mut self.sel {
                a.1 = a.1.saturating_sub(1);
                b.1 = b.1.saturating_sub(1);
            }
            if let Some(l) = &mut self.link {
                l.0 = l.0.saturating_sub(1);
            }
        }
        self.hist.push_back(HistRow {
            first,
            runs: self.slab.len() as u32 - first,
            wrapped: r.wrapped,
            size: r.size,
            ver: r.ver,   // the content version travels with the row
            blink: r.blink,
        });
        if self.dead > 0 && (self.dead * 2 > self.slab.len() as u32 || self.dead > COMPACT_MIN * 4) {
            self.compact();
        }
    }

    /// Rewrite the slab so it holds exactly the runs the rows reference: the
    /// garbage of evicted rows goes away, and unwrapped rows lose their
    /// trailing blank runs (the compressed form of `used_len` truncation).
    fn compact(&mut self) {
        compact_slab(&mut self.hist, &mut self.slab);
        self.dead = 0;
    }

    fn clear_row(&self, v: u32, r: &mut Row) {
        let blank = Cell::blank(self.fg, self.bg);
        if r.ver & V_UNIFORM == 0 || r.c[0] != blank {
            r.c.fill(blank); // len is already `cols`
        }
        r.wrapped = false;
        r.size = L_SINGLE;
        r.ver = v | V_UNIFORM;
        r.blink = false;
        r.wide = false;
    }

    /// Take the row at `from`, blank it and put it back at `to`.
    fn move_blank_row(&mut self, from: usize, to: usize) {
        let Some(mut r) = self.lines.remove(from) else { return };
        let v = self.bump();
        self.clear_row(v, &mut r);
        self.lines.insert(to.min(self.lines.len()), r);
    }

    fn scroll_up(&mut self, n: usize) {
        let n = n.min(self.bot - self.top + 1);
        let full = self.top == 0 && self.bot + 1 == self.rows;
        if full {
            // whole-screen scroll: the renderer blits the pixels up instead of
            // redrawing every band, so tell it how far the content moved
            self.scrolled = self.scrolled.saturating_add(n as i32).min(i32::MAX / 2);
        }
        for _ in 0..n {
            let removed = if full { self.lines.pop_front() } else { self.lines.remove(self.top) };
            let Some(mut r) = removed else { break };
            if self.top == 0 && self.modes & M_ALT == 0 {
                self.push_hist(&r);
            }
            let v = self.bump();
            self.clear_row(v, &mut r);
            if full {
                self.lines.push_back(r);
            } else {
                self.lines.insert(self.bot.min(self.lines.len()), r);
            }
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let n = n.min(self.bot - self.top + 1);
        for _ in 0..n {
            self.move_blank_row(self.bot, self.top);
        }
    }

    fn save(&mut self) {
        self.saved = Saved {
            x: self.x,
            y: self.y,
            fg: self.fg,
            bg: self.bg,
            at: self.at,
            origin: self.modes & M_ORIGIN != 0,
            wrap_next: self.wrap_next,
            g0gfx: self.g0gfx,
            g1gfx: self.g1gfx,
            g1on: self.g1on,
        };
    }

    fn restore(&mut self) {
        let s = self.saved;
        self.x = s.x.min(self.cols - 1);
        self.y = s.y.min(self.rows - 1);
        (self.fg, self.bg, self.at) = (s.fg, s.bg, s.at);
        (self.g0gfx, self.g1gfx, self.g1on) = (s.g0gfx, s.g1gfx, s.g1on);
        self.modes.set_bit(M_ORIGIN, s.origin);
        self.wrap_next = s.wrap_next && self.x + 1 == self.line_width();
    }

    /// RIS: back to the power-on state (scrollback is kept).
    fn reset(&mut self) {
        if self.modes & M_ALT != 0 {
            self.alt_screen(false);
        }
        for row in &mut self.lines {
            *row = Row::new(self.cols, DEF_FG, DEF_BG);
        }
        self.x = 0;
        self.y = 0;
        self.tabs = (0..self.cols).map(|i| i % 8 == 0).collect();
        self.sel = None;
        self.link = None;
        self.scrolled = 0;
        self.soft_reset();
        self.modes = M_WRAP | M_CURSOR;
    }

    /// DECSTR: reset modes and attributes without touching the screen.
    fn soft_reset(&mut self) {
        self.modes &= !(M_INSERT | M_NEWLINE | M_ORIGIN | M_APPCUR | M_REVSCR | M_VT52);
        self.modes |= M_WRAP | M_CURSOR;
        (self.fg, self.bg, self.at) = (DEF_FG, DEF_BG, 0);
        (self.g0gfx, self.g1gfx, self.g1on) = (false, false, false);
        self.saved = SAVED_DEFAULT;
        self.top = 0;
        self.bot = self.rows - 1;
        self.wrap_next = false;
    }

    // CSI ---------------------------------------------------------------

    fn par(&self, i: usize, def: u32) -> usize {
        let v = if i <= self.npar && i < 16 { self.params[i] } else { 0 };
        (if v == 0 { def } else { v }) as usize
    }

    fn csi(&mut self, f: u8) {
        // `CSI ? u`, `CSI = 5 u` (kitty keyboard) or `CSI > 4;1 m` (xterm) are
        // unrelated to the plain `u` (restore cursor) and `m` (colors): only
        // honour the prefixed forms implemented here and ignore all others.
        let known = match (self.privq, self.inter) {
            (0, 0) => true,
            (b'?', 0) => matches!(f, b'h' | b'l' | b'J' | b'K' | b'n'),
            (b'>', 0) => f == b'c',
            (0, b'!') => f == b'p',
            _ => false,
        };
        if !known {
            return;
        }
        match f {
            b'@' => {
                let width = self.line_width();
                let n = self.par(0, 1).min(width - self.x);
                self.wrap_next = false;
                let v = self.bump();
                let row = &mut self.lines[self.y];
                let tail = &mut row.c[self.x..width];
                if n > 0 {
                    tail.rotate_right(n);
                    tail[..n].fill(Cell::blank(self.fg, self.bg));
                    row.ver = v;
                }
            }
            b'A' => {
                let n = self.par(0, 1);
                self.y = if self.y > self.top {
                    self.y.saturating_sub(n).max(self.top)
                } else {
                    self.y.saturating_sub(n)
                };
                self.wrap_next = false;
            }
            b'B' => {
                let n = self.par(0, 1);
                self.y = if self.y < self.bot {
                    (self.y + n).min(self.bot)
                } else {
                    (self.y + n).min(self.rows - 1)
                };
                self.wrap_next = false;
            }
            b'C' => {
                self.x = (self.x + self.par(0, 1)).min(self.line_width() - 1);
                self.wrap_next = false;
            }
            b'D' => {
                self.x = self.x.saturating_sub(self.par(0, 1));
                self.wrap_next = false;
            }
            b'E' => {
                let last = if self.y <= self.bot { self.bot } else { self.rows - 1 };
                self.y = (self.y + self.par(0, 1)).min(last);
                self.x = 0;
                self.wrap_next = false;
            }
            b'F' => {
                let first = if self.y >= self.top { self.top } else { 0 };
                self.y = self.y.saturating_sub(self.par(0, 1)).max(first);
                self.x = 0;
                self.wrap_next = false;
            }
            b'G' | b'`' => {
                self.x = (self.par(0, 1) - 1).min(self.cols - 1);
                self.wrap_next = false;
            }
            b'H' | b'f' => {
                self.goto_row(self.par(0, 1) - 1);
                self.x = (self.par(1, 1) - 1).min(self.line_width() - 1);
            }
            b'I' => for _ in 0..self.par(0, 1) { self.tab_fwd(); },
            b'Z' => self.tab_back(self.par(0, 1)),
            b'J' => {
                self.wrap_next = false;
                match self.par(0, 0) {
                    0 => {
                        if self.x == 0 {
                            self.erase_line(self.y);
                        } else {
                            self.el(self.x, self.cols);
                        }
                        self.erase_lines(self.y + 1..self.rows);
                    }
                    1 => {
                        self.erase_lines(0..self.y);
                        self.el(0, self.x + 1);
                    }
                    2 => self.erase_lines(0..self.rows),
                    3 => {
                        // scrollback only, as in xterm
                        self.hist.clear();
                        self.slab.clear();
                        self.slab.shrink_to_fit();
                        self.dead = 0;
                        self.view = 0;
                        self.sel = None;
                        self.link = None;
                        trim_heaps();
                    }
                    _ => {}
                }
            }
            b'K' => {
                self.wrap_next = false;
                match self.par(0, 0) {
                    0 => self.el(self.x, self.cols),
                    1 => self.el(0, self.x + 1),
                    _ => self.el(0, self.cols),
                }
            }
            b'L' | b'M' => {
                if self.y >= self.top && self.y <= self.bot {
                    // insert blanks at the cursor line, or delete it
                    let (from, to) = if f == b'L' { (self.bot, self.y) } else { (self.y, self.bot) };
                    for _ in 0..self.par(0, 1).min(self.bot - self.y + 1) {
                        self.move_blank_row(from, to);
                    }
                    self.x = 0;
                    self.wrap_next = false;
                }
            }
            b'P' => {
                let width = self.line_width();
                let n = self.par(0, 1).min(width - self.x);
                self.wrap_next = false;
                let v = self.bump();
                let tail = &mut self.lines[self.y].c[self.x..width];
                tail.rotate_left(n);
                let keep = tail.len() - n;
                tail[keep..].fill(Cell::blank(self.fg, self.bg));
                self.lines[self.y].ver = v;
            }
            b'S' => self.scroll_up(self.par(0, 1)),
            b'T' => self.scroll_down(self.par(0, 1)),
            b'X' => {
                let n = self.par(0, 1).min(self.cols - self.x);
                self.el(self.x, self.x + n);
                self.wrap_next = false;
            }
            b'b' => {
                if self.last != 0 {
                    for _ in 0..self.par(0, 1).min(self.cols * self.rows) {
                        self.put_mapped(self.last);
                    }
                }
            }
            b'g' => match self.par(0, 0) {
                0 => {
                    if let Some(t) = self.tabs.get_mut(self.x) {
                        *t = false;
                    }
                }
                3 => self.tabs.fill(false),
                _ => {}
            },
            b'd' => self.goto_row(self.par(0, 1) - 1),
            b'r' => {
                let t = self.par(0, 1) - 1;
                let b = (self.par(1, self.rows as u32) - 1).min(self.rows - 1);
                if t < b {
                    self.top = t;
                    self.bot = b;
                    self.y = if self.modes & M_ORIGIN != 0 { t } else { 0 };
                    self.x = 0;
                }
            }
            b's' => self.save(),
            b'u' => self.restore(),
            b'm' => self.sgr(),
            b'h' | b'l' => self.sm_rm(f),
            b'n' => match self.par(0, 0) {
                5 if self.privq == 0 => self.resp.extend_from_slice(b"\x1b[0n"),
                6 => {
                    // in origin mode the row is relative to the scroll region
                    let top = if self.modes & M_ORIGIN != 0 { self.top } else { 0 };
                    let q = if self.privq == b'?' { "?" } else { "" };
                    let r = format!("\x1b[{q}{};{}R", self.y.saturating_sub(top) + 1, self.x + 1);
                    self.resp.extend_from_slice(r.as_bytes());
                }
                _ => {}
            },
            b'c' if self.par(0, 0) == 0 => {
                let r: &[u8] = if self.privq == b'>' { b"\x1b[>0;0;0c" } else { b"\x1b[?6c" };
                self.resp.extend_from_slice(r);
            }
            // DECREQTPARM: no parity, 8 bits, 38400 baud
            b'x' => {
                let p = self.par(0, 0);
                if p <= 1 {
                    let r = format!("\x1b[{};1;1;128;128;1;0x", p + 2);
                    self.resp.extend_from_slice(r.as_bytes());
                }
            }
            b'p' if self.inter == b'!' => self.soft_reset(),
            b't' => {
                if self.par(0, 0) == 18 {
                    self.resp.extend_from_slice(
                        format!("\x1b[8;{};{}t", self.rows, self.cols).as_bytes(),
                    );
                }
            }
            _ => {}
        }
    }

    /// Move to screen row `r` (0-based), which is relative to and confined to
    /// the scroll region in origin mode.
    fn goto_row(&mut self, r: usize) {
        self.y = if self.modes & M_ORIGIN != 0 {
            (self.top + r).min(self.bot)
        } else {
            r.min(self.rows - 1)
        };
        self.x = self.x.min(self.line_width() - 1);
        self.wrap_next = false;
    }

    /// Erase a whole line, which also makes it single width again.
    fn erase_line(&mut self, y: usize) {
        self.erase_row(y, 0, self.cols);
        self.lines[y].size = L_SINGLE;
    }

    fn erase_lines(&mut self, ys: std::ops::Range<usize>) {
        for y in ys {
            self.erase_line(y);
        }
    }

    /// Blank cells `x0..x1` of row `y`. A row that is already blank in these
    /// colours is not rewritten, and keeps its version so it is not redrawn.
    fn erase_row(&mut self, y: usize, x0: usize, x1: usize) {
        let blank = Cell::blank(self.fg, self.bg);
        let (x0, x1) = (x0.min(self.cols), x1.min(self.cols));
        let v = self.bump();
        let row = &mut self.lines[y];
        if x1 == self.cols {
            row.wrapped = false;
        }
        if row.ver & V_UNIFORM != 0 && row.c[0] == blank {
            return;
        }
        row.c[x0..x1].fill(blank);
        row.ver = v;
        if x1 - x0 == self.cols {
            row.ver |= V_UNIFORM;
        }
    }

    fn el(&mut self, x0: usize, x1: usize) {
        self.erase_row(self.y, x0, x1);
    }

    fn sm_rm(&mut self, f: u8) {
        let on = f == b'h';
        if self.privq == 0 {
            for i in 0..=self.npar.min(15) {
                match self.params[i] {
                    4 => self.modes.set_bit(M_INSERT, on),
                    20 => self.modes.set_bit(M_NEWLINE, on),
                    _ => {}
                }
            }
            return;
        }
        if self.privq != b'?' {
            return;
        }
        for i in 0..=self.npar.min(15) {
            match self.params[i] {
                1 => self.modes.set_bit(M_APPCUR, on),
                2 if !on => {
                    self.modes.set_bit(M_VT52, true);
                    (self.g0gfx, self.g1gfx, self.g1on) = (false, false, false);
                }
                5 => self.modes.set_bit(M_REVSCR, on),
                6 => {
                    self.modes.set_bit(M_ORIGIN, on);
                    self.y = if on { self.top } else { 0 };
                    self.x = 0;
                    self.wrap_next = false;
                }
                7 => {
                    self.modes.set_bit(M_WRAP, on);
                    self.wrap_next &= on;
                }
                25 => self.modes.set_bit(M_CURSOR, on),
                1048 if on => self.save(),
                1048 => self.restore(),
                47 | 1047 | 1049 => self.alt_screen(on),
                2004 => self.modes.set_bit(M_BRACKET, on),
                1000 => self.set_mouse(M_MOUSE_BTN, on),
                1002 => self.set_mouse(M_MOUSE_DRAG, on),
                1003 => self.set_mouse(M_MOUSE_ANY, on),
                1006 => self.modes.set_bit(M_MOUSE_SGR, on),
                2026 => self.modes.set_bit(M_SYNC, on),
                _ => {}
            }
        }
    }

    fn set_mouse(&mut self, bit: u32, on: bool) {
        self.modes &= !(M_MOUSE_BTN | M_MOUSE_DRAG | M_MOUSE_ANY);
        self.modes.set_bit(bit, on);
    }

    /// 0 = off, 1 = clicks, 2 = clicks and drags, 3 = all motion.
    pub fn mouse_mode(&self) -> u8 {
        if self.modes & M_MOUSE_ANY != 0 {
            3
        } else if self.modes & M_MOUSE_DRAG != 0 {
            2
        } else {
            u8::from(self.modes & M_MOUSE_BTN != 0)
        }
    }

    pub fn mouse_report(&self, button: u8, col: usize, row: usize, release: bool) -> Vec<u8> {
        if self.modes & M_MOUSE_SGR != 0 {
            let end = if release { 'm' } else { 'M' };
            format!("\x1b[<{button};{};{}{end}", col + 1, row + 1).into_bytes()
        } else {
            let b = if release { (button & !3) | 3 } else { button };
            vec![0x1b, b'[', b'M', 32 + b, 33 + col.min(222) as u8, 33 + row.min(222) as u8]
        }
    }

    pub fn synchronized(&self) -> bool {
        self.modes & M_SYNC != 0
    }

    fn alt_screen(&mut self, on: bool) {
        self.sel = None;
        self.link = None;
        self.scrolled = 0; // the swapped-in screen is fresh content
        if on {
            if self.modes & M_ALT == 0 {
                self.alt = Some((
                    std::mem::replace(
                        &mut self.lines,
                        (0..self.rows).map(|_| Row::new(self.cols, self.fg, self.bg)).collect(),
                    ),
                    self.x,
                    self.y,
                    self.fg,
                    self.bg,
                    self.at,
                ));
                self.x = 0;
                self.y = 0;
                self.wrap_next = false;
            }
        } else if let Some((l, x, y, fg, bg, at)) = self.alt.take() {
            self.lines = l;
            self.x = x.min(self.cols - 1);
            self.y = y.min(self.rows - 1);
            self.fg = fg;
            self.bg = bg;
            self.at = at;
            self.wrap_next = false;
        }
        self.modes.set_bit(M_ALT, on);
    }

    fn sgr(&mut self) {
        if self.npar == 0 && self.params[0] == 0 {
            self.fg = DEF_FG;
            self.bg = DEF_BG;
            self.at = 0;
            return;
        }
        let mut i = 0;
        while i <= self.npar && i < 16 {
            let v = self.params[i];
            // ':' sub-parameters belong to this one value
            let mut subs = 0;
            while i + subs < self.npar && i + subs + 1 < 16 && self.subpar & (1 << (i + subs + 1)) != 0 {
                subs += 1;
            }
            if subs > 0 {
                let p = &self.params[i + 1..=i + subs];
                match v {
                    4 if p[0] == 0 => self.at &= !A_UNDER,
                    4 => self.at |= A_UNDER,
                    38 | 48 => {
                        let col = match p {
                            [5, n, ..] => Some((*n).min(255) as u8),
                            // an optional colour space id precedes r:g:b
                            [2, .., r, g, b] => {
                                let q = |v: u32| v.min(255) as u8;
                                Some(font::quantize(q(*r), q(*g), q(*b)))
                            }
                            _ => None,
                        };
                        if let Some(col) = col {
                            self.set_color(v == 38, col);
                        }
                    }
                    _ => {}
                }
                i += subs + 1;
                continue;
            }
            match v {
                0 => {
                    self.fg = DEF_FG;
                    self.bg = DEF_BG;
                    self.at = 0;
                }
                1 => self.at |= A_BOLD,
                2 => self.at |= A_DIM,
                4 | 21 => self.at |= A_UNDER,
                5 | 6 => self.at |= A_BLINK,
                7 => self.at |= A_REV,
                8 => self.at |= A_HIDDEN,
                22 => self.at &= !(A_BOLD | A_DIM),
                24 => self.at &= !A_UNDER,
                25 => self.at &= !A_BLINK,
                27 => self.at &= !A_REV,
                28 => self.at &= !A_HIDDEN,
                30..=37 => self.fg = (v - 30) as u8,
                39 => self.fg = DEF_FG,
                40..=47 => self.bg = (v - 40) as u8,
                49 => self.bg = DEF_BG,
                90..=97 => self.fg = (v - 90 + 8) as u8,
                100..=107 => self.bg = (v - 100 + 8) as u8,
                38 | 48 => {
                    let mut used = 0;
                    let col = if i + 1 <= self.npar && i + 1 < 16 {
                        match self.params[i + 1] {
                            5 if i + 2 <= self.npar && i + 2 < 16 => {
                                used = 2;
                                self.params[i + 2].min(255) as u8
                            }
                            2 if i + 4 <= self.npar && i + 4 < 16 => {
                                used = 4;
                                let q = |v: u32| v.min(255) as u8;
                                font::quantize(
                                    q(self.params[i + 2]),
                                    q(self.params[i + 3]),
                                    q(self.params[i + 4]),
                                )
                            }
                            _ => 0,
                        }
                    } else {
                        0
                    };
                    if used > 0 {
                        i += used;
                        self.set_color(v == 38, col);
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Set a 256-colour index. 253 and 254 double as the "default colour"
    /// markers, so those two greys are swapped for their neighbours.
    fn set_color(&mut self, fg: bool, col: u8) {
        if fg {
            self.fg = if col == DEF_FG { 254 } else { col };
        } else {
            self.bg = if col == DEF_BG { 255 } else { col };
        }
    }

    fn osc_done(&mut self) {
        if !self.osc_overflow {
            self.run_osc();
        }
        // keep a small buffer for the next title (512 B is plenty for those);
        // release a big OSC 52 payload back to the allocator
        if self.osc.capacity() > OSC_KEEP {
            self.osc = Vec::new();
            trim_heaps();
        } else {
            self.osc.clear();
        }
    }

    fn run_osc(&mut self) {
        let s = std::str::from_utf8(&self.osc).unwrap_or("");
        let mut it = s.splitn(2, ';');
        let code: u32 = it.next().unwrap_or("").parse().unwrap_or(u32::MAX);
        let rest = it.next().unwrap_or("");
        match code {
            0 | 2 => {
                let t = rest.trim_end();
                if !t.is_empty() {
                    self.title = Some(Arc::from(t));
                }
            }
            52 => {
                let mut it2 = rest.splitn(2, ';');
                let _sel = it2.next().unwrap_or("c");
                let data = it2.next().unwrap_or("");
                if data != "?" {
                    if let Some(text) = b64_decode(data) {
                        self.clip = Some(text);
                    }
                }
            }
            // only a query ("?") gets an answer, never a request to set a colour
            10 if rest == "?" => self.resp.extend_from_slice(b"\x1b]10;rgb:e8/e8/ee\x07"),
            11 if rest == "?" => self.resp.extend_from_slice(b"\x1b]11;rgb:00/00/00\x07"),
            _ => {}
        }
    }

    // geometry ----------------------------------------------------------

    pub fn resize(&mut self, nc: usize, nr: usize) {
        let nc = nc.clamp(2, MAX_COLS);
        let nr = nr.clamp(1, MAX_ROWS);
        if nc == self.cols && nr == self.rows {
            return;
        }
        let old_len = self.tabs.len();
        self.tabs.resize(nc, false);
        for i in old_len..nc {
            self.tabs[i] = i % 8 == 0;
        }

        if let Some((saved, sx, sy, ..)) = &mut self.alt {
            // Full-screen apps repaint themselves, so the alternate screen is
            // only cropped/padded. The shell screen behind it is re-wrapped.
            let hist = std::mem::take(&mut self.hist);
            let slab = std::mem::take(&mut self.slab);
            let cursor = (*sx, hist.len() + *sy);
            let r = reflow(hist, slab, std::mem::take(saved), cursor, false, nc, nr);
            self.hist = r.hist;
            self.slab = r.slab;
            self.dead = 0;
            *saved = r.lines;
            (*sx, *sy) = (r.x.min(nc - 1), r.y);

            while self.lines.len() > nr && self.y >= nr {
                self.lines.pop_front();
                self.y -= 1;
            }
            self.lines.resize_with(nr, || Row::new(nc, DEF_FG, DEF_BG));
            for row in &mut self.lines {
                row.c.resize(nc, Cell::blank(DEF_FG, DEF_BG));
            }
            self.x = self.x.min(nc - 1);
            self.y = self.y.min(nr - 1);
            self.wrap_next = false;
        } else {
            let hist = std::mem::take(&mut self.hist);
            let slab = std::mem::take(&mut self.slab);
            let cursor = (self.x + usize::from(self.wrap_next), hist.len() + self.y);
            let r = reflow(hist, slab, std::mem::take(&mut self.lines), cursor, self.wrap_next, nc, nr);
            self.hist = r.hist;
            self.slab = r.slab;
            self.dead = 0;
            self.lines = r.lines;
            self.x = r.x.min(nc - 1);
            self.y = r.y;
            self.wrap_next = r.x >= nc;
        }

        // the re-wrapped rows are all new content as far as the keys care
        for i in 0..self.lines.len() {
            self.lines[i].ver = self.bump();
        }
        for i in 0..self.hist.len() {
            self.hist[i].ver = self.bump();
        }

        self.cols = nc;
        self.rows = nr;
        self.top = 0;
        self.bot = nr - 1;
        self.sel = None;
        self.link = None;
        self.view = self.view.min(self.hist.len());
        self.scrolled = 0; // reflowed rows are new content, not a pixel shift
        self.scratch.clear();
    }

    pub fn scroll(&mut self, delta: i32) {
        let v = self.view as i64 + delta as i64;
        self.view = v.clamp(0, self.hist.len() as i64) as usize;
    }

    pub fn to_bottom(&mut self) {
        self.view = 0;
    }

    #[allow(dead_code)] // used by tests
    pub fn hist_len(&self) -> usize {
        self.hist.len()
    }

    pub fn alt(&self) -> bool {
        self.modes & M_ALT != 0
    }

    pub fn bracketed(&self) -> bool {
        self.modes & M_BRACKET != 0
    }

    pub fn app_cursor(&self) -> bool {
        self.modes & M_APPCUR != 0
    }

    pub fn vt52_mode(&self) -> bool {
        self.modes & M_VT52 != 0
    }

    pub fn newline_mode(&self) -> bool {
        self.modes & M_NEWLINE != 0
    }

    pub fn cursor_visible(&self) -> bool {
        self.modes & M_CURSOR != 0
    }

    // selection ---------------------------------------------------------

    /// Line number (scrollback + screen) of the `vis`-th visible row.
    pub fn abs_row(&self, vis: usize) -> usize {
        self.hist.len() - self.view.min(self.hist.len()) + vis.min(self.rows - 1)
    }

    /// One line, decoded on demand. A scrollback row is materialised into the
    /// per-Term scratch buffer (no per-row allocation); a screen row is
    /// borrowed directly. Hold the result only as long as needed: it keeps
    /// the term borrowed.
    fn line(&mut self, y: usize) -> Option<Line<'_>> {
        match y.checked_sub(self.hist.len()) {
            Some(screen) => self
                .lines
                .get(screen)
                .map(|r| Line { cells: &r.c, size: r.size, wrapped: r.wrapped, ver: r.ver, blink: r.blink }),
            None => {
                let h = *self.hist.get(y)?;
                self.scratch.clear();
                decode_runs(&self.slab, &h, &mut self.scratch);
                Some(Line { cells: &self.scratch, size: h.size, wrapped: h.wrapped, ver: h.ver, blink: h.blink })
            }
        }
    }

    fn clamp_pos(&self, x: usize, y: usize) -> (usize, usize) {
        (x.min(self.cols - 1), y.min(self.hist.len() + self.rows - 1))
    }

    /// The last line with content on it and the last used column of that line.
    /// Everything below or right of it is screen padding that no program ever
    /// wrote — not text. In the alternate screen the scrollback behind it does
    /// not count: it belongs to the main screen.
    fn content_end(&mut self) -> Option<(usize, usize)> {
        let first = if self.alt() { self.hist.len() } else { 0 };
        let total = self.hist.len() + self.lines.len();
        for y in (first..total).rev() {
            let used = self.line(y).map_or(0, |l| used_len(l.cells));
            if used > 0 {
                return Some((y, used - 1));
            }
        }
        None
    }

    /// A selection point clamped to actual content: never below the last
    /// non-blank line and never past a line's last used column (a wrapped
    /// line's whole width is content).
    fn clamp_content(&mut self, x: usize, y: usize) -> (usize, usize) {
        let (x, mut y) = self.clamp_pos(x, y);
        let Some((ey, ex)) = self.content_end() else { return (x, y) };
        if y > ey {
            // below everything the programs ever printed: the end of it
            return (ex, ey);
        }
        y = y.min(ey);
        let cols = self.cols;
        let end = self.line(y).map_or(0, |l| {
            if l.wrapped { cols - 1 } else { used_len(l.cells).saturating_sub(1) }
        });
        (x.min(end), y)
    }

    pub fn sel_begin(&mut self, x: usize, y: usize) {
        let p = self.clamp_content(x, y);
        self.sel = Some((p, p));
    }

    pub fn sel_extend(&mut self, x: usize, y: usize) {
        if let Some((a, _)) = self.sel {
            self.sel = Some((a, self.clamp_content(x, y)));
        } else {
            self.sel_begin(x, y);
        }
    }

    pub fn sel_clear(&mut self) {
        self.sel = None;
    }

    /// Double-click: select the word at the cursor.
    pub fn sel_word(&mut self, x: usize, y: usize) {
        let (x, y) = self.clamp_content(x, y);
        let is_word = |c: Cell| !(c.ch() == b' ' as u32 || c.ch() == 0);
        let cols = self.cols;
        let span = self.line(y).map(|l| {
            let word_at = |i: usize| l.cells.get(i).copied().is_some_and(is_word);
            if !word_at(x) {
                (x, x)
            } else {
                let mut x0 = x;
                let mut x1 = x;
                while x0 > 0 && word_at(x0 - 1) {
                    x0 -= 1;
                }
                while x1 + 1 < cols && word_at(x1 + 1) {
                    x1 += 1;
                }
                (x0, x1)
            }
        });
        if let Some((x0, x1)) = span {
            self.sel = Some(((x0, y), (x1, y)));
        }
    }

    fn sel_sorted(&self) -> Option<((usize, usize), (usize, usize))> {
        let ((ax, ay), (bx, by)) = self.sel?;
        if (ay, ax) <= (by, bx) {
            Some(((ax, ay), (bx, by)))
        } else {
            Some(((bx, by), (ax, ay)))
        }
    }

    /// Selected text. Soft-wrapped rows are joined, padding at the end of a
    /// line is dropped and no newline is added after the last line, so pasting
    /// a copied command does not run it.
    pub fn sel_text(&mut self) -> Option<String> {
        let ((ax, ay), (bx, by)) = self.sel_sorted()?;
        let cols = self.cols;
        let mut s = String::new();
        for y in ay..=by {
            let l = self.line(y)?;
            let x0 = if y == ay { ax } else { 0 };
            let width = if l.size == L_SINGLE { cols } else { (cols / 2).max(1) };
            let x1 = (if y == by { bx } else { cols - 1 }).min(width - 1);
            for x in x0..=x1 {
                let cell = l.cells.get(x).copied().unwrap_or(Cell::blank(DEF_FG, DEF_BG));
                if cell.at & A_CONT != 0 {
                    continue;
                }
                if let Some(ch) = char::from_u32(cell.ch()) {
                    s.push(ch);
                }
            }
            if !l.wrapped {
                s.truncate(s.trim_end_matches(' ').len());
                if y != by {
                    s.push('\n');
                }
            }
        }
        if s.chars().all(|c| c == '\n') {
            None
        } else {
            Some(s)
        }
    }

    // links --------------------------------------------------------------

    /// Highlight the URL under the pointer, if any; true when the highlight
    /// changed (the caller redraws then).
    pub fn set_link(&mut self, x: usize, y: usize) -> bool {
        let new = self.url_span(x, y).map(|(a, b, _)| (y, a, b));
        if new == self.link {
            return false;
        }
        self.link = new;
        true
    }

    /// Drop the link highlight; true when there was one.
    pub fn clear_link(&mut self) -> bool {
        self.link.take().is_some()
    }

    /// The URL under a cell, to open on click.
    pub fn url_at(&mut self, x: usize, y: usize) -> Option<String> {
        self.url_span(x, y).map(|(_, _, s)| s)
    }

    /// The URL covering cell (x, y): its first and last column and the text
    /// to open. Only http/https/ftp and bare "www." links are recognised, so
    /// a click can never launch some other scheme's handler. A scheme can sit
    /// inside a longer run ("[see](https://x.com)"): the link starts at the
    /// last scheme before the hovered character.
    fn url_span(&mut self, x: usize, y: usize) -> Option<(usize, usize, String)> {
        let cols = self.cols;
        let l = self.line(y)?;
        let cells = l.cells;
        // the second half of a wide character belongs to the character
        let x = if x > 0 && cells.get(x).is_some_and(|c| c.at & A_CONT != 0) { x - 1 } else { x };
        if !cells.get(x).copied().is_some_and(|c| is_url_char(c.ch())) {
            return None;
        }
        // the maximal run of URL characters around it
        let mut x0 = x;
        while x0 > 0 && cells[x0 - 1].at & A_CONT == 0 && is_url_char(cells[x0 - 1].ch()) {
            x0 -= 1;
        }
        let mut x1 = x;
        while cells.get(x1 + 1).is_some_and(|c| c.at & A_CONT == 0 && is_url_char(c.ch())) {
            x1 += 1;
        }
        // one character per used cell, with its column
        let mut chars: Vec<(usize, char)> = Vec::new();
        for i in x0..=x1 {
            let c = cells[i];
            if c.at & A_CONT == 0 && let Some(ch) = char::from_u32(c.ch()) {
                chars.push((i, ch));
            }
        }
        let v: Vec<char> = chars.iter().map(|&(_, c)| c).collect();
        let col: Vec<usize> = chars.iter().map(|&(i, _)| i).collect();
        let k = col.iter().position(|&c| c == x)?;
        // the last scheme (or www.) start at or before the hovered character
        let mut p = None;
        for i in 0..=k {
            let www = v[i..].starts_with(&['w', 'w', 'w', '.']) && (i == 0 || !v[i - 1].is_alphanumeric());
            if starts_with_scheme(&v[i..]) || www {
                p = Some(i);
            }
        }
        let p = p?;
        // sentence punctuation and unbalanced closing brackets are not part of it
        let mut end = v.len() - 1;
        while end > p {
            let seg = &v[p..=end];
            let last = seg[seg.len() - 1];
            let unbalanced =
                |o: char, c: char| seg.iter().filter(|&&x| x == o).count() < seg.iter().filter(|&&x| x == c).count();
            if ".,;:!?\"'".contains(last) || (last == ')' && unbalanced('(', ')'))
                || (last == ']' && unbalanced('[', ']'))
            {
                end -= 1;
            } else {
                break;
            }
        }
        let mut url: String = v[p..=end].iter().collect();
        if url.starts_with("www.") {
            url.insert_str(0, "https://");
        }
        // a wide character at the end covers the cell after it too
        let mut last_col = col[end];
        if cells[last_col].at & A_WIDE != 0 && last_col + 1 < cols {
            last_col += 1;
        }
        Some((col[p], last_col, url))
    }

    // rendering
    // A pane is drawn as horizontal bands, one per text row (plus the leftover
    // strip below the last one). `band` gathers everything that decides a
    // band's pixels, so the caller can skip bands whose key did not change.

    /// Cell size in pixels at the current zoom (ctrl+wheel).
    pub fn cell_w(&self) -> i32 {
        font::CELL_W * self.zoom as i32
    }

    pub fn cell_h(&self) -> i32 {
        font::CELL_H * self.zoom as i32
    }

    pub fn bands(&self, area: Rect) -> usize {
        (area.h.max(0) as usize).div_ceil(self.cell_h() as usize)
    }

    pub fn band(&mut self, vr: usize, area: Rect, focused: bool, blink_on: bool) -> Band<'_> {
        let scale = self.zoom as i32;
        let cw = font::CELL_W * scale;
        let chh = font::CELL_H * scale;
        // everything read before the row is decoded: the returned Band keeps
        // the term borrowed through its cells slice
        let cols = self.cols;
        let hist_len = self.hist.len();
        let total = hist_len + self.lines.len();
        let view = self.view;
        let abs = hist_len.saturating_sub(self.view) + vr;
        let py = area.y + vr as i32 * chh;
        let ph = chh.min(area.y + area.h - py);
        let vis_rows = (area.h / chh).max(1) as usize;
        let (cx, cy) = (self.x, self.y);
        let cur_vis = self.cursor_visible();
        let rev = self.modes & M_REVSCR != 0;
        let sel_span = self.sel_sorted();
        let link_line = self.link;

        let row = if vr >= vis_rows { None } else { self.line(abs) };
        let cells = row.as_ref().map(|l| l.cells);
        let wrapped = row.as_ref().is_some_and(|l| l.wrapped);
        let size = row.as_ref().map_or(L_SINGLE, |l| l.size);
        let ver = row.as_ref().map_or(0, |l| l.ver);
        let blink_row = row.is_some_and(|l| l.blink);
        let ncol = if size == L_SINGLE {
            ((area.w / cw).max(1) as usize).min(cols)
        } else {
            ((area.w / (2 * cw)).max(1) as usize).min((cols / 2).max(1))
        };

        // the highlight never covers a line's untouched padding: an unwrapped
        // row ends at its last used column, a wrapped one uses its full width
        let sel = match sel_span {
            Some(((ax, ay), (bx, by))) if cells.is_some() && ay <= abs && abs <= by => {
                let used = if wrapped { cells.map_or(0, |c| c.len()) } else { cells.map_or(0, used_len) };
                if used == 0 {
                    None
                } else {
                    let x0 = if abs == ay { ax } else { 0 };
                    let x1 = (if abs == by { bx } else { cols - 1 }).min(used - 1);
                    (x0 <= x1).then_some((x0, x1))
                }
            }
            _ => None,
        };
        let link = link_line.filter(|&(ly, _, _)| ly == abs).map(|(_, a, b)| (a, b));

        let here = view == 0 && cur_vis && vr == cy && vr < vis_rows && cx < ncol;
        let cursor = match (here, focused, blink_on) {
            (false, ..) | (true, true, false) => None,
            (true, f, _) => Some((cx, f)),
        };

        // scrollback position indicator: only the bands it crosses
        let thumb = if view > 0 {
            let th = (((vis_rows as f32 / total.max(1) as f32) * area.h as f32).ceil() as i32).max(8);
            let ty = area.y + ((area.h - th) as f32 * (1.0 - view as f32 / hist_len.max(1) as f32)) as i32;
            let ty = ty.max(area.y);
            (ty < py + ph && ty + th > py).then_some((ty, th))
        } else {
            None
        };

        let rect = Rect::new(area.x, py, area.w, ph);
        Band { rect, ncol, cells, size, scale, ver, blink_row, reverse: rev, blink_on, sel, link, cursor, thumb }
    }
}

/// A decoded screen or scrollback line, as returned by `Term::line`.
struct Line<'a> {
    cells: &'a [Cell],
    size: u8,
    wrapped: bool,
    ver: u32,
    blink: bool,
}

pub struct Band<'a> {
    rect: Rect,
    ncol: usize,
    cells: Option<&'a [Cell]>,
    size: u8,
    scale: i32,     // glyph scale (zoom): cells and strokes are this many pixels
    ver: u32,       // the row's content version
    blink_row: bool, // the row has blinking cells: key the phase in
    reverse: bool,  // DECSCNM
    blink_on: bool,
    sel: Option<(usize, usize)>,
    link: Option<(usize, usize)>, // hovered URL: first and last column
    cursor: Option<(usize, bool)>, // column, focused
    thumb: Option<(i32, i32)>,      // top, height
}

#[inline]
fn hash(h: u64, v: u64) -> u64 {
    let h = (h ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^ (h >> 29)
}

impl Band<'_> {
    /// Fingerprint of the band's pixels: the row's content version instead of
    /// a hash of every cell, so this is O(1). The pane rectangle is not
    /// included: the caller redraws everything when the layout changes.
    pub fn key(&self) -> u64 {
        let mut h = hash(0xCBF2_9CE4_8422_2325, u64::from(self.ver));
        h = hash(h, (self.ncol as u64) << 3 | u64::from(self.size) << 1 | u64::from(self.reverse));
        // the blink phase only matters to lines with blinking text
        if self.blink_row {
            h = hash(h, u64::from(self.blink_on));
        }
        if let Some((a, b)) = self.sel {
            h = hash(h, 1 << 62 | (a as u64) << 16 | b as u64);
        }
        if let Some((a, b)) = self.link {
            h = hash(h, 4 << 62 | (a as u64) << 16 | b as u64);
        }
        if let Some((x, focused)) = self.cursor {
            h = hash(h, 2 << 62 | (x as u64) << 1 | u64::from(focused));
        }
        if let Some((ty, th)) = self.thumb {
            h = hash(h, 3 << 62 | (ty as u64) << 32 | th as u64);
        }
        h
    }

    pub fn rect(&self) -> Rect {
        self.rect
    }

    pub fn draw(&self, c: &mut Canvas) {
        // double-width and double-height lines stretch every cell, and so does
        // the zoom: a double-height glyph at 2x covers 4x4 pixels per pixel
        let sx = if self.size == L_SINGLE { 1 } else { 2 };
        let (cw, chh) = (font::CELL_W * sx * self.scale, font::CELL_H * self.scale);
        let Rect { x, y: py, w, h } = self.rect;
        let pal = font::palette();
        let (def_fg, def_bg) =
            if self.reverse { (font::BG_TERM, font::FG_TERM) } else { (font::FG_TERM, font::BG_TERM) };
        c.rect(x, py, w, h, def_bg);

        let glyph = |c: &mut Canvas, px: i32, cell: Cell, fg: u32, bg: u32| {
            let bold = cell.at & A_BOLD != 0;
            match self.size {
                L_SINGLE if self.scale == 1 => c.glyph(px, py, cell.ch(), fg, bold),
                L_SINGLE => {
                    c.glyph_stretched(px, py, cell.ch(), fg, bg, bold, self.scale, self.scale, self.rect)
                }
                L_WIDE => {
                    c.glyph_stretched(px, py, cell.ch(), fg, bg, bold, 2 * self.scale, self.scale, self.rect)
                }
                _ => c.glyph_stretched(
                    px,
                    py,
                    cell.ch(),
                    fg,
                    bg,
                    bold,
                    2 * self.scale,
                    2 * self.scale,
                    self.rect,
                ),
            }
        };
        let colors = |cell: Cell| {
            let mut fg = if cell.fg == DEF_FG { def_fg } else { pal[cell.fg as usize] };
            let mut bg = if cell.bg == DEF_BG { def_bg } else { pal[cell.bg as usize] };
            if cell.at & A_REV != 0 {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.at & A_DIM != 0 {
                fg = 0xFF00_0000 | (((fg >> 1) & 0x7F7F7F) + ((bg >> 1) & 0x7F7F7F));
            }
            (fg, bg)
        };
        let hidden = |cell: Cell| cell.at & A_HIDDEN != 0 || (cell.at & A_BLINK != 0 && !self.blink_on);

        if let Some(cells) = self.cells {
            for vx in 0..self.ncol {
                let cell = cells.get(vx).copied().unwrap_or(Cell::blank(DEF_FG, DEF_BG));
                let px = x + vx as i32 * cw;
                // the common case: default colours, no attributes, no
                // selection — draw the glyph and move on
                if cell.at == 0
                    && cell.fg == DEF_FG
                    && cell.bg == DEF_BG
                    && !self.sel.is_some_and(|(a, b)| vx >= a && vx <= b)
                {
                    // a space in default colours needs no pixels at all
                    if cell.ch() != u32::from(b' ') {
                        glyph(c, px, cell, def_fg, def_bg);
                    }
                    continue;
                }
                let (fg, bg) = colors(cell);
                if bg != def_bg {
                    c.rect(px, py, cw, chh, bg);
                }
                // the second half of a wide character only has a background
                if cell.at & A_CONT == 0 && !hidden(cell) {
                    glyph(c, px, cell, fg, bg);
                    // the underline belongs to the lower half of a tall line
                    if cell.at & A_UNDER != 0 && self.size != L_TOP {
                        c.rect(px, py + chh - self.scale, cw, self.scale, fg);
                    }
                }
                if self.sel.is_some_and(|(a, b)| vx >= a && vx <= b) {
                    c.blend_rect(px, py, cw, chh, font::SEL, 130);
                }
            }
            // a hovered URL is underlined, like in other terminals
            if let Some((a, b)) = self.link {
                for vx in a..=b.min(self.ncol.saturating_sub(1)) {
                    let cell = cells.get(vx).copied().unwrap_or(Cell::blank(DEF_FG, DEF_BG));
                    let (fg, _) = colors(cell);
                    c.rect(x + vx as i32 * cw, py + chh - self.scale, cw, self.scale, fg);
                }
            }
        }

        if let Some((col, focused)) = self.cursor {
            let cx = x + col as i32 * cw;
            if focused {
                if let Some(cell) = self.cells.and_then(|r| r.get(col)).copied() {
                    c.rect(cx, py, cw, chh, font::CURSOR);
                    if !hidden(cell) {
                        glyph(c, cx, cell, font::BG_TERM, font::CURSOR);
                    }
                }
            } else {
                let t = self.scale;
                c.blend_rect(cx, py, cw, t, font::CURSOR, 150);
                c.blend_rect(cx, py + chh - t, cw, t, font::CURSOR, 150);
                c.blend_rect(cx, py, t, chh, font::CURSOR, 150);
                c.blend_rect(cx + cw - t, py, t, chh, font::CURSOR, 150);
            }
        }

        if let Some((ty, th)) = self.thumb {
            let top = ty.max(py);
            c.blend_rect(x + w - 2, top, 2, (ty + th).min(py + h) - top, font::CURSOR, 180);
        }
    }
}

// scrollback storage helpers ----------------------------------------------

/// Append the cells of `h`'s runs to `out`.
fn decode_runs(slab: &[Run], h: &HistRow, out: &mut Vec<Cell>) {
    let (f, n) = (h.first as usize, h.runs as usize);
    for run in &slab[f..f + n] {
        out.extend(std::iter::repeat_n(run.cell, usize::from(run.count)));
    }
}

/// Whether a stored row holds nothing but blanks (and does not wrap).
fn hist_row_blank(h: &HistRow, slab: &[Run]) -> bool {
    let (f, n) = (h.first as usize, h.runs as usize);
    !h.wrapped && slab[f..f + n].iter().all(|r| is_blank(&r.cell))
}

/// Rewrite the slab so it holds exactly the runs the rows reference: dropped
/// rows' runs go away, and unwrapped rows lose their trailing blank runs (the
/// compressed form of `used_len` truncation).
fn compact_slab(rows: &mut VecDeque<HistRow>, slab: &mut Vec<Run>) {
    let mut w = 0usize;
    for h in rows.iter_mut() {
        let old = h.first as usize;
        let mut n = h.runs as usize;
        if !h.wrapped {
            while n > 0 && is_blank(&slab[old + n - 1].cell) {
                n -= 1;
            }
        }
        if n > 0 && w != old {
            slab.copy_within(old..old + n, w);
        }
        h.first = w as u32;
        h.runs = n as u32;
        w += n;
    }
    slab.truncate(w);
    if slab.capacity() > w * 2 + 4096 {
        slab.shrink_to_fit();
    }
}

struct Reflowed {
    hist: VecDeque<HistRow>,
    slab: Vec<Run>,
    lines: VecDeque<Row>,
    x: usize,
    y: usize,
}

/// One input row of a reflow: a compressed scrollback row, or a live screen
/// row taken by value.
enum InRow {
    Hist(HistRow),
    Live(Row),
}

impl InRow {
    fn size(&self) -> u8 {
        match self {
            InRow::Hist(h) => h.size,
            InRow::Live(r) => r.size,
        }
    }

    fn wrapped(&self) -> bool {
        match self {
            InRow::Hist(h) => h.wrapped,
            InRow::Live(r) => r.wrapped,
        }
    }

    fn first_cell(&self, slab: &[Run]) -> Option<Cell> {
        match self {
            InRow::Hist(h) => slab.get(h.first as usize).map(|r| r.cell),
            InRow::Live(r) => r.c.first().copied(),
        }
    }
}

/// Rows of a reflow being built, RLE-encoded straight into the new slab: no
/// `Vec<Cell>` per output row and no all-rows buffer is materialised.
#[derive(Default)]
struct OutBuilder {
    slab: Vec<Run>,
    rows: VecDeque<HistRow>,
    first: usize,  // slab index where the row being built starts
    len: usize,    // cells already in the row being built
    blink: bool,   // some cell in the row being built has A_BLINK
}

impl OutBuilder {
    fn push_cell(&mut self, cell: Cell) {
        // the last run only merges into the row currently being built
        if self.len > 0
            && self.slab.len() > self.first
            && self.slab.last().is_some_and(|r| r.cell == cell)
        {
            self.slab.last_mut().unwrap().count += 1;
        } else {
            self.slab.push(Run { count: 1, cell });
        }
        if cell.at & A_BLINK != 0 {
            self.blink = true;
        }
        self.len += 1;
    }

    fn push_cells(&mut self, cells: &[Cell]) {
        for &c in cells {
            self.push_cell(c);
        }
    }

    /// Close the row being built, padding it to `nc` cells.
    fn finish(&mut self, nc: usize, wrapped: bool, size: u8) {
        while self.len < nc {
            self.push_cell(Cell::blank(DEF_FG, DEF_BG));
        }
        let runs = self.slab.len() - self.first;
        self.rows.push_back(HistRow {
            first: self.first as u32,
            runs: runs as u32,
            wrapped,
            size,
            ver: 0, // resize() assigns fresh versions to everything
            blink: self.blink,
        });
        self.first = self.slab.len();
        self.len = 0;
        self.blink = false;
    }
}

/// Re-wrap scrollback + screen to `nc` columns, storing the scrollback as
/// runs in a fresh slab. Nothing is cut off: long lines continue on the next
/// row and join up again when the window grows. Output rows are emitted
/// straight into the run stream, so no more than one logical line is
/// materialised at a time; the screen/hist split happens at the end (it
/// depends on where the cursor ends up). `cursor` is (column, row index into
/// the combined stream); `pending_wrap` says the cursor still has to wrap
/// before the next character.
fn reflow(
    hist: VecDeque<HistRow>,
    slab: Vec<Run>,
    lines: VecDeque<Row>,
    cursor: (usize, usize),
    pending_wrap: bool,
    nc: usize,
    nr: usize,
) -> Reflowed {
    let (cur_x, cur_row) = cursor;
    let mut input: VecDeque<InRow> =
        hist.into_iter().map(InRow::Hist).chain(lines.into_iter().map(InRow::Live)).collect();
    let mut ob = OutBuilder::default();
    let (mut x, mut y) = (0usize, 0usize);
    let mut line: Vec<Cell> = Vec::new(); // one logical line
    let mut cur_off: Option<usize> = None;
    let mut tmp: Vec<Cell> = Vec::new();
    let mut i = 0usize;

    while let Some(ir) = input.pop_front() {
        if ir.size() != L_SINGLE && line.is_empty() {
            // double-size lines are drawn art, not flowing text: keep them
            let size = ir.size();
            let y_idx = ob.rows.len();
            match ir {
                InRow::Live(mut row) => {
                    row.c.resize(nc, Cell::blank(DEF_FG, DEF_BG));
                    ob.push_cells(&row.c);
                }
                InRow::Hist(h) => {
                    tmp.clear();
                    decode_runs(&slab, &h, &mut tmp);
                    tmp.resize(nc, Cell::blank(DEF_FG, DEF_BG));
                    ob.push_cells(&tmp);
                }
            }
            ob.finish(nc, false, size);
            if i == cur_row {
                (x, y) = (cur_x.min(nc - 1), y_idx);
            }
            i += 1;
            continue;
        }
        if i == cur_row {
            cur_off = Some(line.len() + cur_x);
        }
        let wrapped = ir.wrapped();
        match ir {
            InRow::Live(row) => line.extend_from_slice(&row.c),
            InRow::Hist(h) => decode_runs(&slab, &h, &mut line),
        }
        i += 1;
        if wrapped && input.front().is_some_and(|n| n.size() == L_SINGLE) {
            // drop the filler left when a wide char did not fit
            if input
                .front()
                .and_then(|n| n.first_cell(&slab))
                .is_some_and(|c| c.at & A_WIDE != 0)
                && line.last().is_some_and(is_blank)
            {
                line.pop();
            }
            continue;
        }

        // flush one logical line as nc-wide rows
        let used = used_len(&line);
        line.resize(used.max(cur_off.unwrap_or(0)), Cell::blank(DEF_FG, DEF_BG));
        let mut k = 0;
        while k < line.len() {
            let cell = line[k];
            let w = if cell.at & A_WIDE != 0 && k + 1 < line.len() { 2 } else { 1 };
            if ob.len + w > nc {
                ob.finish(nc, true, L_SINGLE);
            }
            if let Some(o) = cur_off.filter(|&o| o >= k && o < k + w) {
                x = ob.len + (o - k);
                y = ob.rows.len();
            }
            ob.push_cells(&line[k..k + w]);
            k += w;
        }
        // cursor just past the last character
        if cur_off.is_some_and(|o| o >= line.len()) {
            if ob.len == nc && !pending_wrap {
                ob.finish(nc, true, L_SINGLE);
            }
            x = ob.len;
            y = ob.rows.len();
        }
        ob.finish(nc, false, L_SINGLE);
        line.clear();
        cur_off = None;
    }

    // unused space below the cursor does not push text into the scrollback
    while ob.rows.len() > y + 1 && ob.rows.back().is_some_and(|h| hist_row_blank(h, &ob.slab)) {
        ob.rows.pop_back();
    }

    // the screen is the bottom of the buffer, but always contains the cursor
    let start = ob.rows.len().saturating_sub(nr).min(y);
    let n_screen = ob.rows.len() - start;
    let mut screen: Vec<Row> = Vec::with_capacity(n_screen);
    for _ in 0..n_screen {
        let h = ob.rows.pop_back().unwrap();
        let mut c = Vec::with_capacity(nc);
        decode_runs(&ob.slab, &h, &mut c);
        screen.push(Row { c, wrapped: h.wrapped, size: h.size, ver: 0, blink: h.blink, wide: false });
    }
    screen.reverse();
    let mut lines: VecDeque<Row> = screen.into();
    while lines.len() < nr {
        lines.push_back(Row::new(nc, DEF_FG, DEF_BG));
    }

    // cap the scrollback, then compact the slab in one pass (drops the runs of
    // evicted rows and trailing blank runs of unwrapped rows)
    let excess = ob.rows.len().saturating_sub(HISTORY);
    ob.rows.drain(..excess);
    compact_slab(&mut ob.rows, &mut ob.slab);
    Reflowed { hist: ob.rows, slab: ob.slab, lines, x, y: y - start }
}

fn is_blank(c: &Cell) -> bool {
    c.ch() == b' ' as u32 && c.bg == DEF_BG && c.at & (A_REV | A_UNDER) == 0
}

fn used_len(cells: &[Cell]) -> usize {
    cells.iter().rposition(|c| !is_blank(c)).map_or(0, |p| p + 1)
}

/// Characters a URL can be made of (RFC 3986 unreserved + reserved + %).
fn is_url_char(ch: u32) -> bool {
    match u8::try_from(ch) {
        Ok(c) => c.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&c),
        Err(_) => false,
    }
}

fn starts_with_scheme(v: &[char]) -> bool {
    ["https://", "http://", "ftp://"].iter().any(|s| {
        let s = s.as_bytes();
        v.len() >= s.len() && (0..s.len()).all(|j| v[j].eq_ignore_ascii_case(&(s[j] as char)))
    })
}

trait SetBit {
    fn set_bit(&mut self, bit: u32, on: bool);
}

impl SetBit for u32 {
    fn set_bit(&mut self, bit: u32, on: bool) {
        if on {
            *self |= bit;
        } else {
            *self &= !bit;
        }
    }
}

// DEC special graphics (SCS "0"): ASCII range maps onto line-drawing glyphs.
fn dec_char(c: u8) -> u32 {
    match c {
        b'`' => 0x25C6, // ◆
        b'a' => 0x2592, // ▒
        b'f' => 0x00B0, // °
        b'g' => 0x00B1, // ±
        b'j' => 0x2518, // ┘
        b'k' => 0x2510, // ┐
        b'l' => 0x250C, // ┌
        b'm' => 0x2514, // └
        b'n' => 0x253C, // ┼
        b'o' => 0x23BA, // ⎺
        b'p' => 0x23BB, // ⎻
        b'q' => 0x2500, // ─
        b'r' => 0x23BC, // ⎼
        b's' => 0x23BD, // ⎽
        b't' => 0x251C, // ├
        b'u' => 0x2524, // ┤
        b'v' => 0x2534, // ┴
        b'w' => 0x252C, // ┬
        b'x' => 0x2502, // │
        b'y' => 0x2264, // ≤
        b'z' => 0x2265, // ≥
        b'{' => 0x03C0, // π
        b'|' => 0x2260, // ≠
        b'}' => 0x00A3, // £
        b'~' => 0x00B7, // ·
        _ => u32::from(c),
    }
}

fn b64_decode(s: &str) -> Option<String> {
    let mut acc: u32 = 0;
    let mut bits = 0;
    let mut out = Vec::new();
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term() -> Term {
        Term::new(20, 6)
    }

    fn text_at(t: &Term, x: usize, y: usize) -> char {
        char::from_u32(t.lines[y].c[x].ch()).unwrap()
    }

    fn row_str(t: &Term, y: usize) -> String {
        t.lines[y].c.iter().filter(|c| c.at & A_CONT == 0).map(|c| char::from_u32(c.ch()).unwrap()).collect()
    }

    #[test]
    fn basic_print_and_newline() {
        let mut t = term();
        t.feed(b"hello\r\nworld");
        assert_eq!(row_str(&t, 0).trim_end(), "hello");
        assert!(!t.lines[0].wrapped);
        assert_eq!(row_str(&t, 1).trim_end(), "world");
        assert_eq!((t.x, t.y), (5, 1));
    }

    #[test]
    fn wrapping_and_soft_lines() {
        let mut t = term();
        t.cols = 5;
        for r in &mut t.lines {
            r.c.resize(5, Cell::blank(DEF_FG, DEF_BG));
        }
        t.feed(b"abcdefghij");
        assert_eq!(row_str(&t, 0), "abcde");
        assert_eq!(row_str(&t, 1), "fghij");
        assert!(t.lines[0].wrapped);
        t.sel = Some(((0, 0), (4, 1)));
        let s = t.sel_text().unwrap();
        assert_eq!(s, "abcdefghij");
    }

    #[test]
    fn scrollback_is_bounded() {
        let mut t = term();
        let mut big = Vec::with_capacity(3000);
        for _ in 0..2999 {
            big.extend_from_slice(b"x\n");
        }
        big.extend_from_slice(b"x");
        t.feed(&big);
        assert_eq!(t.hist.len(), HISTORY, "oldest lines dropped, newest kept");
        assert!(row_str(&t, 5).trim_end().ends_with('x'));
        assert!(row_str(&t, 0).trim_end().ends_with('x'));
    }

    #[test]
    fn sgr_colors_and_reverse() {
        let mut t = term();
        t.feed(b"\x1b[1;31;44mA\x1b[0mB");
        let a = t.lines[0].c[0];
        assert_eq!((a.fg, a.bg), (1, 4));
        assert!(a.at & A_BOLD != 0);
        let b = t.lines[0].c[1];
        assert_eq!((b.fg, b.bg, b.at), (DEF_FG, DEF_BG, 0));
        t.feed(b"\x1b[38;5;123mC");
        assert_eq!(t.lines[0].c[2].fg, 123);
        t.feed(b"\x1b[38;2;10;20;30mD");
        assert_eq!(t.lines[0].c[3].fg, font::quantize(10, 20, 30));
    }

    #[test]
    fn cursor_and_erase() {
        let mut t = term();
        t.feed(b"\x1b[2;3HX\x1b[1;1H\x1b[K");
        assert_eq!(text_at(&t, 2, 1), 'X');
        assert_eq!(text_at(&t, 0, 0), ' ');
        t.feed(b"\x1b[2J");
        assert_eq!(text_at(&t, 2, 1), ' ');
    }

    #[test]
    fn erase_below_keeps_text_before_cursor() {
        let mut t = term();
        t.feed(b"$ prompt\x1b[J");
        assert_eq!(row_str(&t, 0).trim_end(), "$ prompt");
    }

    #[test]
    fn scroll_region_and_history() {
        let mut t = Term::new(20, 3);
        t.feed(b"aaa\r\nbbb\r\nccc\r\nddd");
        assert_eq!(t.hist_len(), 1);
        assert_eq!(row_str(&t, 0).trim_end(), "bbb");
        // region that excludes the top row: scroll stays inside, no history
        t.feed(b"\x1b[2;3r\x1b[3;1HX\n");
        assert_eq!(t.hist_len(), 1);
        assert!(row_str(&t, 1).starts_with("X"));
        assert_eq!(row_str(&t, 2).trim_end(), "");
    }

    #[test]
    fn alt_screen_isolated() {
        let mut t = term();
        t.feed(b"main\x1b[?1049h\x1b[2Jalt");
        assert!(t.alt());
        assert_eq!(row_str(&t, 0).trim_end(), "alt");
        t.feed(b"\x1b[?1049l");
        assert!(!t.alt());
        assert_eq!(row_str(&t, 0).trim_end(), "main");
    }

    #[test]
    fn utf8_and_wide() {
        let mut t = Term::new(10, 3);
        t.feed("漢字".as_bytes());
        assert_eq!(t.lines[0].c[0].ch(), 0x6F22);
        assert!(t.lines[0].c[0].at & A_WIDE != 0);
        assert!(t.lines[0].c[1].at & A_CONT != 0);
        assert_eq!(t.x, 4);
    }

    #[test]
    fn osc_title_and_clip() {
        let mut t = term();
        t.feed(b"\x1b]2;my tab\x07");
        assert_eq!(t.title.as_deref(), Some("my tab"));
        t.feed(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(t.clip.as_deref(), Some("hello"));
    }

    #[test]
    fn modes_and_responses() {
        let mut t = term();
        t.feed(b"\x1b[?2004h");
        assert!(t.bracketed());
        t.feed(b"\x1b[6n");
        assert_eq!(t.resp, b"\x1b[1;1R");
        t.feed(b"\x1b[?25l");
        assert!(!t.cursor_visible());
    }

    #[test]
    fn dec_graphics() {
        let mut t = term();
        t.feed(b"\x1b(0qqx");
        assert_eq!(text_at(&t, 0, 0), '\u{2500}');
        assert_eq!(text_at(&t, 1, 0), '\u{2500}');
        assert_eq!(text_at(&t, 2, 0), '\u{2502}');
    }

    #[test]
    fn resize_moves_overflow_to_history() {
        let mut t = term();
        t.feed(b"one\r\ntwo\r\nthree");
        t.resize(20, 2);
        assert_eq!(t.rows, 2);
        assert_eq!(t.hist_len(), 1);
        assert_eq!(row_str(&t, 0).trim_end(), "two");
        assert_eq!(row_str(&t, 1).trim_end(), "three");
        t.resize(20, 6);
        assert_eq!(t.hist_len(), 0, "lines come back when the window grows");
        assert_eq!(row_str(&t, 0).trim_end(), "one");
    }

    #[test]
    fn resize_rewraps_instead_of_cutting() {
        let mut t = term();
        t.feed(b"abcdefghijklmnop\r\nshort\r\n$ ");
        t.resize(5, 10);
        assert_eq!(row_str(&t, 0), "abcde");
        assert_eq!(row_str(&t, 3).trim_end(), "p");
        assert_eq!((t.x, t.y), (2, 5));
        t.resize(20, 6);
        assert_eq!(row_str(&t, 0).trim_end(), "abcdefghijklmnop");
        assert_eq!(row_str(&t, 1).trim_end(), "short");
        assert_eq!((t.x, t.y), (2, 2));
    }

    #[test]
    fn resize_joins_wrapped_scrollback_rows() {
        let mut t = Term::new(5, 2);
        t.feed(b"abcdefghijk\r\nxy");
        assert_eq!(t.hist_len(), 2, "wrapped halves are in the scrollback");
        t.resize(20, 4);
        assert_eq!(row_str(&t, 0).trim_end(), "abcdefghijk");
        assert_eq!(row_str(&t, 1).trim_end(), "xy");
        assert_eq!((t.x, t.y), (2, 1));
    }

    #[test]
    fn resize_shrink_and_grow_is_lossless_with_wide_chars() {
        let mut t = Term::new(12, 4);
        t.feed("漢字abc\r\nplain\r\n$ ".as_bytes());
        let before: Vec<String> = (0..4).map(|y| row_str(&t, y).trim_end().to_string()).collect();
        t.resize(6, 2);
        t.resize(12, 4);
        let after: Vec<String> = (0..4).map(|y| row_str(&t, y).trim_end().to_string()).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn resize_behind_alt_screen_keeps_shell_text() {
        let mut t = term();
        t.feed(b"abcdefghij\x1b[?1049h");
        t.resize(5, 4);
        t.resize(20, 6);
        t.feed(b"\x1b[?1049l");
        assert_eq!(row_str(&t, 0).trim_end(), "abcdefghij");
        assert_eq!((t.x, t.y), (10, 0));
    }

    #[test]
    fn keyboard_protocol_sequences_do_not_move_cursor() {
        let mut t = term();
        t.feed(b"hi\x1b[?u\x1b[=5u\x1b[>5u\x1b[<u\x1b[>4;1m");
        assert_eq!((t.x, t.y, t.at), (2, 0, 0));
    }

    #[test]
    fn mouse_and_sync_modes() {
        let mut t = term();
        t.feed(b"\x1b[?1002h\x1b[?1006h\x1b[?2026h");
        assert_eq!(t.mouse_mode(), 2);
        assert!(t.synchronized());
        assert_eq!(t.mouse_report(0, 4, 1, false), b"\x1b[<0;5;2M");
        assert_eq!(t.mouse_report(0, 4, 1, true), b"\x1b[<0;5;2m");
        t.feed(b"\x1b[?1002l\x1b[?2026l");
        assert_eq!(t.mouse_mode(), 0);
        assert!(!t.synchronized());
    }

    #[test]
    fn scrollback_rows_are_trimmed() {
        let mut t = Term::new(20, 2);
        t.feed(b"ab\r\ncd\r\nef");
        assert_eq!(t.line(0).map(|l| l.cells.len()), Some(2));
        t.sel = Some(((0, 0), (19, 0)));
        assert_eq!(t.sel_text().as_deref(), Some("ab"));
    }

    #[test]
    fn hist_runs_roundtrip_and_compact() {
        let mut t = Term::new(20, 2);
        for i in 0..HISTORY + 10 {
            // digits defeat naive run merging on purpose
            t.feed(format!("a{i:03}b{i:03}\r\n").as_bytes());
        }
        assert_eq!(t.hist.len(), HISTORY);
        t.compact();
        // the slab holds exactly the runs the rows reference
        let runs: u64 = t.hist.iter().map(|h| h.runs as u64).sum();
        assert_eq!(runs, t.slab.len() as u64);
        // spot-check rows: content survives the slab layout. The last 1000
        // pushed rows are kept; pushing started once the screen was full.
        for y in [0usize, HISTORY / 2, HISTORY - 1] {
            let s: String = t
                .line(y)
                .unwrap()
                .cells
                .iter()
                .map(|c| char::from_u32(c.ch()).unwrap())
                .collect();
            assert!(s.trim_end().starts_with('a'), "row {y}: {s:?}");
            assert!(s.trim_end().ends_with(&format!("b{:03}", 9 + y)), "row {y}: {s:?}");
        }
    }

    #[test]
    fn cell_keeps_the_largest_code_point() {
        let c = Cell::new(0x10FFFF, 1, 2, A_WIDE);
        assert_eq!((c.ch(), c.fg, c.bg, c.at), (0x10FFFF, 1, 2, A_WIDE));
    }

    #[test]
    fn oversized_osc_is_ignored_not_truncated() {
        let mut t = term();
        let mut s = b"\x1b]52;c;".to_vec();
        s.resize(MAX_OSC + 100, b'A');
        s.push(0x07);
        t.feed(&s);
        assert!(t.clip.is_none());
        assert!(t.osc.capacity() <= OSC_KEEP);
        t.feed(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(t.clip.as_deref(), Some("hello"));
    }

    #[test]
    fn insert_and_delete_lines_and_chars() {
        let mut t = Term::new(10, 3);
        t.feed(b"aaa\r\nbbb\r\nccc\x1b[1;1H\x1b[999L");
        assert!((0..3).all(|y| row_str(&t, y).trim_end().is_empty()));
        t.feed(b"abcdef\x1b[1;3H\x1b[2@");
        assert_eq!(row_str(&t, 0).trim_end(), "ab  cdef");
        t.feed(b"\x1b[999@");
        assert_eq!(row_str(&t, 0).trim_end(), "ab");
    }

    #[test]
    fn band_keys_change_only_for_the_edited_row() {
        let area = Rect::new(0, 0, 240, 128);
        let mut t = term();
        t.feed(b"one\r\ntwo\r\n");
        let keys = |t: &mut Term| (0..t.bands(area)).map(|v| t.band(v, area, true, true).key()).collect::<Vec<_>>();
        let before = keys(&mut t);
        t.feed(b"\x1b[1;1HONE\x1b[3;1H");
        let after = keys(&mut t);
        assert_ne!(before[0], after[0]);
        assert_eq!(before[1..], after[1..]);
    }

    #[test]
    fn parse_throughput() {
        // smoke benchmark, printed not asserted: `cargo test --release -- --nocapture`
        let mut t = Term::new(177, 50);
        let chunk = b"The quick brown fox jumps over the lazy dog 0123456789\r\n".repeat(128);
        let n = 200 * chunk.len();
        let start = std::time::Instant::now();
        for _ in 0..200 {
            t.feed(&chunk);
        }
        let dt = start.elapsed().as_secs_f64();
        println!("feed: {n} B in {dt:.3}s = {:.0} MB/s", n as f64 / dt / 1e6);
    }

    #[test]
    fn scroll_throughput() {
        // smoke benchmark, printed not asserted: `cargo test --release -- --nocapture`
        let mut t = Term::new(177, 50);
        let line = *b"0123456789 abcdefghijklmnopqrstuvwxyz 0123456789\r\n";
        let n = 100_000;
        let start = std::time::Instant::now();
        for _ in 0..n {
            t.feed(&line);
        }
        let dt = start.elapsed().as_secs_f64();
        println!("scroll: {n} lines in {dt:.3}s = {:.0} Klines/s", n as f64 / dt / 1e3);
    }

    #[test]
    fn text_throughput() {
        // smoke benchmark, printed not asserted: `cargo test --release -- --nocapture`
        let mut t = Term::new(177, 50);
        let line = *b"The quick brown fox jumps over the lazy dog 0123456789\r\n";
        let n = 100_000;
        let start = std::time::Instant::now();
        for _ in 0..n {
            t.feed(&line);
        }
        let dt = start.elapsed().as_secs_f64();
        println!("text: {n} lines in {dt:.3}s = {:.0} Klines/s", n as f64 / dt / 1e3);
    }

    #[test]
    fn scroll_hint_counts_full_screen_scrolls() {
        let mut t = Term::new(20, 4);
        t.feed(b"a\r\nb\r\nc\r\nd\r\ne");
        assert_eq!(t.scrolled, 1);
        t.scrolled = 0;
        // a scroll inside a region does not shift the whole screen
        t.feed(b"\x1b[2;3r\x1b[3;1Hx\r\n");
        assert_eq!(t.scrolled, 0);
        t.resize(20, 5);
        assert_eq!(t.scrolled, 0, "a reflow is fresh content, not a shift");
        t.feed(b"\x1b[2J\x1b[H"); // known cursor position for the last part
        t.feed(b"f\r\ng\r\nh\r\ni\r\nj\r\nk");
        assert_eq!(t.scrolled, 1);
    }

    #[test]
    fn scroll_blit_matches_full_redraw() {
        use crate::font::{Canvas, Rect};
        let (cols, rows) = (30usize, 6usize);
        let (cw, chh) = (font::CELL_W, font::CELL_H);
        let area = Rect::new(0, 0, cols as i32 * cw, rows as i32 * chh);
        let mut t = Term::new(cols, rows);
        t.feed(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix");
        // first frame: draw every band, remember the keys
        let mut keys: Vec<u64> = Vec::new();
        let mut px = vec![font::BG_TERM; (area.w * area.h) as usize];
        {
            let mut c = Canvas::new(area.w, area.h, &mut px);
            for vr in 0..t.bands(area) {
                let band = t.band(vr, area, false, true);
                keys.push(band.key());
                band.draw(&mut c);
            }
        }
        // two more lines scroll the screen up two rows
        t.feed(b"\r\nseven\r\neight");
        let k = t.scrolled as usize;
        t.scrolled = 0;
        let nband = t.bands(area);
        assert_eq!(k, 2);
        // incremental frame: blit + rotate the keys + redraw only mismatches
        {
            let mut c = Canvas::new(area.w, area.h, &mut px);
            c.set_clip(Some(area));
            c.shift_up(area, k as i32 * chh);
            keys.rotate_left(k);
            keys[nband - k..nband].fill(u64::MAX);
            for vr in 0..nband {
                let band = t.band(vr, area, false, true);
                let key = band.key();
                if keys[vr] != key {
                    band.draw(&mut c);
                    keys[vr] = key;
                }
            }
        }
        // the incremental frame must be pixel-identical to a full redraw
        let mut fresh = vec![font::BG_TERM; (area.w * area.h) as usize];
        {
            let mut c = Canvas::new(area.w, area.h, &mut fresh);
            for vr in 0..nband {
                t.band(vr, area, false, true).draw(&mut c);
            }
        }
        assert_eq!(px, fresh);
    }

    #[test]
    fn cursor_up_past_top_is_clamped() {
        let mut t = term();
        t.feed(b"\x1b[2;6r\x1b[4;1H\x1b[99A");
        assert_eq!(t.y, 1);
    }

    #[test]
    fn right_margin_keeps_the_cursor_on_the_last_column() {
        let mut t = term();
        t.feed(b"\x1b[1;20HA\x08 B");
        assert_eq!(row_str(&t, 0).trim_start(), "B");
        t.feed(b"\x1b[2;20HC\x1b[K");
        assert_eq!(row_str(&t, 1).trim_end(), "", "EL erases the last column");
    }

    #[test]
    fn controls_act_inside_escape_sequences() {
        let mut t = term();
        t.feed(b"A\x1b[2\x08CB\x1b[\r3CC");
        assert_eq!(row_str(&t, 0).trim_end(), "A BC");
    }

    #[test]
    fn region_reset_tab_clear_and_origin_mode() {
        let mut t = term();
        t.feed(b"\x1b[2;4r\x1b[r");
        assert_eq!((t.top, t.bot), (0, 5), "CSI r without parameters");
        t.feed(b"\x1b[3g\r\t");
        assert_eq!(t.x, 19);
        t.feed(b"\x1b[3;4r\x1b[?6h\x1b[99;1H\x1b[6n");
        assert_eq!(t.y, 3, "origin mode stays inside the region");
        assert_eq!(t.resp, b"\x1b[2;1R");
    }

    #[test]
    fn alignment_test_and_double_lines() {
        let mut t = term();
        t.feed(b"\x1b#8");
        assert_eq!(row_str(&t, 5), "E".repeat(20));
        t.feed(b"\x1b[2J\x1b[H\x1b#6abcdefghijkl");
        assert_eq!(row_str(&t, 0).trim_end(), "abcdefghij", "half as many columns");
        assert_eq!(row_str(&t, 1).trim_end(), "kl");
        assert!(t.is_double(0) && !t.is_double(1));
    }

    #[test]
    fn vt52_cursor_addressing() {
        let mut t = term();
        t.feed(b"\x1b[?2l\x1bY\"#X\x1b<\x1b[1;1HY");
        assert_eq!((text_at(&t, 3, 2), text_at(&t, 0, 0)), ('X', 'Y'));
    }

    #[test]
    fn insert_mode_repeat_and_reset_from_alt_screen() {
        let mut t = term();
        t.feed(b"ac\x1b[1;2H\x1b[4hb\x1b[4l\x1b[2;1Hz\x1b[3b");
        assert_eq!(row_str(&t, 0).trim_end(), "abc");
        assert_eq!(row_str(&t, 1).trim_end(), "zzzz");
        t.feed(b"\x1b[?1049h\x1bc");
        assert!(!t.alt() && t.alt.is_none());
    }

    #[test]
    fn colon_colors_and_default_markers() {
        let mut t = term();
        t.feed(b"\x1b[38:2::10:20:30;4:3mA");
        assert_eq!(t.lines[0].c[0].fg, font::quantize(10, 20, 30));
        assert_eq!(t.lines[0].c[0].at, A_UNDER);
        t.feed(b"\x1b[0;38;5;253;48;5;254mB");
        let b = t.lines[0].c[1];
        assert!(b.fg != DEF_FG && b.bg != DEF_BG);
    }

    #[test]
    fn only_colour_queries_are_answered() {
        let mut t = term();
        t.feed(b"\x1b]11;#ffffff\x07");
        assert!(t.resp.is_empty());
        t.feed(b"\x1b]11;?\x07");
        assert!(!t.resp.is_empty());
    }

    #[test]
    fn selection_cannot_start_in_empty_space() {
        let mut t = Term::new(20, 6);
        t.feed(b"$ ls\r\nfile1");
        // below the last printed line: snaps to the end of "file1"
        t.sel_begin(10, 4);
        assert_eq!(t.sel, Some(((4, 1), (4, 1))));
        // far right of a short line: snaps to its last character
        t.sel_begin(15, 0);
        assert_eq!(t.sel, Some(((3, 0), (3, 0))));
        // dragging down from the prompt stops at the content and selects it
        t.sel_begin(0, 0);
        t.sel_extend(19, 5);
        assert_eq!(t.sel_text().as_deref(), Some("$ ls\nfile1"));
        // a blank line between content is still selectable (it is a newline)
        let mut t = Term::new(20, 6);
        t.feed(b"a\r\n\r\nb");
        t.sel_begin(0, 0);
        t.sel_extend(19, 3);
        assert_eq!(t.sel_text().as_deref(), Some("a\n\nb"));
    }

    #[test]
    fn urls_are_recognised_and_trimmed() {
        let mut t = Term::new(60, 3);
        t.feed(b"see https://example.com/a). more www.foo.bar/x foo://bar/baz");
        let y = t.hist.len();
        let (x0, x1, url) = t.url_span(8, y).unwrap();
        assert_eq!((x0, x1), (4, 24));
        assert_eq!(url, "https://example.com/a");
        // a bare www link is opened as https
        let (_, _, www) = t.url_span(36, y).unwrap();
        assert_eq!(www, "https://www.foo.bar/x");
        // only http/https/ftp schemes, so a click cannot launch other handlers
        assert!(t.url_span(50, y).is_none(), "unknown scheme must not be a link");
        // plain words are not links
        assert!(t.url_span(1, y).is_none());
        // a scheme inside a longer run: the link starts at the scheme
        let mut t = Term::new(60, 3);
        t.feed(b"[see](https://example.com/z)");
        let y = t.hist.len();
        let (x0, _, url) = t.url_span(20, y).unwrap();
        assert_eq!(x0, 6, "markdown noise before the scheme is not part of it");
        assert_eq!(url, "https://example.com/z");
    }

    #[test]
    fn hovered_link_keys_into_the_band() {
        let area = Rect::new(0, 0, 20 * font::CELL_W, font::CELL_H);
        let mut t = term();
        t.feed(b"https://example.com");
        let y = t.hist.len();
        let k0 = t.band(0, area, false, true).key();
        assert!(t.set_link(3, y));
        assert_ne!(t.band(0, area, false, true).key(), k0);
        assert!(t.clear_link());
        assert_eq!(t.band(0, area, false, true).key(), k0);
        assert!(!t.clear_link());
    }

    #[test]
    fn zoomed_bands_cover_half_the_rows() {
        let area = Rect::new(0, 0, 20 * font::CELL_W, 4 * font::CELL_H);
        let mut t = term();
        t.feed(b"hi");
        assert_eq!(t.bands(area), 4);
        let k1 = t.band(0, area, false, true).key();
        t.zoom = 2;
        assert_eq!(t.bands(area), 2);
        let b = t.band(0, area, false, true);
        assert_eq!(b.rect().h, font::CELL_H * 2, "a band is one zoomed cell tall");
        assert_ne!(b.key(), k1, "the zoom is part of the band's pixels");
    }

    #[test]
    fn random_feeds_and_resizes_keep_the_slab_sound() {
        // a tiny LCG keeps this reproducible
        let mut seed = 0x5EED_1234u64;
        let mut rnd = move |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut t = Term::new(12, 4);
        let pieces: [&str; 10] = [
            "hello", "abc\r\n", "\x1b[31mred\x1b[0m\r\n", "漢字\r\n", "x",
            "\x1b[2J", "\x1b[?1049h", "\x1b[?1049l", "\r\n\r\n", "\x1b#6wide",
        ];
        for step in 0..500 {
            t.feed(pieces[rnd(10) as usize].as_bytes());
            if rnd(4) == 0 {
                t.resize(6 + rnd(20) as usize, 2 + rnd(6) as usize);
            }
            // invariants after every step
            assert!(t.hist.len() <= HISTORY);
            for h in &t.hist {
                let (f, n) = (h.first as usize, h.runs as usize);
                assert!(f + n <= t.slab.len(), "run range out of the slab at step {step}");
            }
            let total = t.hist.len() + t.rows;
            for y in 0..total {
                if let Some(l) = t.line(y) {
                    assert!(l.cells.len() <= t.cols.max(1) * 3, "row {y} decodes too long at step {step}");
                }
            }
        }
    }
}
