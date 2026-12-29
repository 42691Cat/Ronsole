//! terminal emulator: cell grid, bounded scrollback of 1000 lines, UTF-8, CSI/OSC handling, selection.
//! The screen is a VecDeque of exactly `rows` rows; anything scrolled off the
//! top moves into `hist`, which is capped at HISTORY rows oldest rows are
//! dropped, so output volume doesnt costs RAM or redraw time

use std::collections::VecDeque;

use crate::font::{self, Canvas, Rect};

pub const HISTORY: usize = 1000;
pub const MAX_COLS: usize = 500;
pub const MAX_ROWS: usize = 300;
const MAX_OSC: usize = 512 * 1024; // longest OSC (52 clipboard); longer ones are ignored
const OSC_KEEP: usize = 4096; // parser buffer kept between sequences

// attribute bits
pub const A_BOLD: u8 = 1;
pub const A_UNDER: u8 = 2;
pub const A_REV: u8 = 4;
pub const A_WIDE: u8 = 8;
pub const A_CONT: u8 = 16;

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

    #[inline]
    fn bits(self) -> u64 {
        u64::from_le_bytes([self.ch[0], self.ch[1], self.ch[2], self.fg, self.bg, self.at, 0, 0])
    }
}

pub struct Row {
    pub c: Vec<Cell>,
    pub wrapped: bool, // autowrap continued this line onto the next row
}

impl Row {
    fn new(cols: usize, fg: u8, bg: u8) -> Row {
        Row { c: vec![Cell::blank(fg, bg); cols], wrapped: false }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum St {
    Ground,
    Esc,
    Esc2,
    Csi,
    Osc,
    OscEsc,
    Str,
    StrEsc,
}

pub struct Term {
    pub cols: usize,
    pub rows: usize,
    lines: VecDeque<Row>,
    hist: VecDeque<Row>,
    pub x: usize,
    pub y: usize,
    saved: (usize, usize, u8, u8, u8),
    fg: u8,
    bg: u8,
    at: u8,
    top: usize,
    bot: usize,
    modes: u32,
    tabs: Vec<bool>,
    pub view: usize, // rows scrolled back (0 = live screen)
    wrap_next: bool,
    pub sel: Option<((usize, usize), (usize, usize))>, // (anchor, head) as (col, line), lines counted from the oldest scrollback row
    pub title: Option<String>,
    pub resp: Vec<u8>, // replies the app must write to the pty
    pub clip: Option<String>, // OSC 52 payload
    // parser
    st: St,
    params: [u32; 16],
    npar: usize,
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
            x: 0,
            y: 0,
            saved: (0, 0, DEF_FG, DEF_BG, 0),
            fg: DEF_FG,
            bg: DEF_BG,
            at: 0,
            top: 0,
            bot: rows - 1,
            modes: M_WRAP | M_CURSOR,
            tabs,
            view: 0,
            wrap_next: false,
            sel: None,
            title: None,
            resp: Vec::new(),
            clip: None,
            st: St::Ground,
            params: [0; 16],
            npar: 0,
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

    pub fn feed(&mut self, b: &[u8]) {
        for &c in b {
            self.step(c);
        }
    }

    fn step(&mut self, c: u8) {
        match self.st {
            St::Ground => match c {
                0x1b => self.st = St::Esc,
                0x08 => {
                    self.x = self.x.saturating_sub(1);
                    self.wrap_next = false;
                }
                0x09 => self.tab_fwd(),
                0x0a | 0x0b | 0x0c => self.linefeed(),
                0x0d => {
                    self.x = 0;
                    self.wrap_next = false;
                }
                0x0e => self.g1on = true,
                0x0f => self.g1on = false,
                _ if c < 0x20 || c == 0x7f => {}
                _ => self.print(c),
            },
            St::Esc => {
                self.st = St::Ground;
                match c {
                    b'[' => {
                        self.params = [0; 16];
                        self.npar = 0;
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
                    b'7' => self.saved = (self.x, self.y, self.fg, self.bg, self.at),
                    b'8' => self.restore(),
                    b'D' => self.linefeed(),
                    b'E' => {
                        self.x = 0;
                        self.linefeed();
                    }
                    b'M' => {
                        if self.y == self.top {
                            self.scroll_down(1);
                        } else {
                            self.y = self.y.saturating_sub(1);
                        }
                    }
                    b'H' => {
                        if self.x < self.tabs.len() {
                            self.tabs[self.x] = true;
                        }
                    }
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
            St::Csi => match c {
                b'0'..=b'9' => {
                    let p = self.npar.min(15);
                    self.params[p] = (self.params[p] * 10 + u32::from(c - b'0')).min(65535);
                }
                b';' | b':' => self.npar = (self.npar + 1).min(15),
                b'?' | b'<' | b'=' | b'>' => self.privq = c,
                0x20..=0x2f => self.inter = c,
                0x40..=0x7e => {
                    self.st = St::Ground;
                    self.csi(c);
                }
                0x1b => self.st = St::Esc,
                _ => {}
            },
            St::Osc => match c {
                0x07 => {
                    self.st = St::Ground;
                    self.osc_done();
                }
                0x1b => self.st = St::OscEsc,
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
            self.utfn = 0;
        }
    }

    fn put(&mut self, mut ch: u32) {
        let gfx = if self.g1on { self.g1gfx } else { self.g0gfx };
        if gfx && (0x60..=0x7e).contains(&ch) {
            ch = dec_char(ch as u8);
        }
        let w = font::char_width(ch);
        if w == 0 {
            return;
        }
        if self.wrap_next {
            self.wrap_next = false;
            self.soft_wrap();
        } else if self.x >= self.cols {
            if self.modes & M_WRAP != 0 {
                self.soft_wrap();
            } else {
                self.x = self.cols - 1;
            }
        }
        if self.x + w > self.cols {
            if self.modes & M_WRAP != 0 {
                self.soft_wrap();
            } else {
                self.x = self.cols - w;
            }
        }
        let at = self.at | if w == 2 { A_WIDE } else { 0 };
        {
            let row = &mut self.lines[self.y];
            if self.x + w >= self.cols {
                row.wrapped = false; // set again only if the text really continues
            }
            row.c[self.x] = Cell::new(ch, self.fg, self.bg, at);
            if w == 2 && self.x + 1 < self.cols {
                row.c[self.x + 1] = Cell::new(b' ' as u32, self.fg, self.bg, at | A_CONT);
            }
        }
        self.x += w;
        if self.x >= self.cols {
            if self.modes & M_WRAP != 0 {
                self.wrap_next = true;
                self.x = self.cols;
            } else {
                self.x = self.cols - 1;
            }
        }
    }

    fn tab_fwd(&mut self) {
        self.wrap_next = false;
        let mut nx = self.x + 1;
        while nx < self.cols - 1 && !self.tabs.get(nx).copied().unwrap_or(false) {
            nx += 1;
        }
        self.x = nx.min(self.cols - 1);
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

    /// Scrollback rows are stored without trailing blanks to save memory. Once
    /// the scrollback is full, the dropped row's allocation holds the new one.
    fn push_hist(&mut self, r: &Row) {
        let used = if r.wrapped { r.c.len() } else { used_len(&r.c) };
        let mut cells = Vec::new();
        if self.hist.len() >= HISTORY {
            if let Some(old) = self.hist.pop_front() {
                cells = old.c;
            }
            // keep the selection on the same text
            if let Some((a, b)) = &mut self.sel {
                a.1 = a.1.saturating_sub(1);
                b.1 = b.1.saturating_sub(1);
            }
        }
        // reuse only a reasonable fit, so short lines do not pin wide buffers
        if cells.capacity() < used || cells.capacity() > used * 2 + 16 {
            cells = Vec::with_capacity(used);
        }
        cells.clear();
        cells.extend_from_slice(&r.c[..used]);
        self.hist.push_back(Row { c: cells, wrapped: r.wrapped });
    }

    fn clear_row(&self, r: &mut Row) {
        r.c.clear();
        r.c.resize(self.cols, Cell::blank(self.fg, self.bg));
        r.wrapped = false;
    }

    /// Take the row at `from`, blank it and put it back at `to`.
    fn move_blank_row(&mut self, from: usize, to: usize) {
        let Some(mut r) = self.lines.remove(from) else { return };
        self.clear_row(&mut r);
        self.lines.insert(to.min(self.lines.len()), r);
    }

    fn scroll_up(&mut self, n: usize) {
        let n = n.min(self.bot - self.top + 1);
        let full = self.top == 0 && self.bot + 1 == self.rows;
        for _ in 0..n {
            let removed = if full { self.lines.pop_front() } else { self.lines.remove(self.top) };
            let Some(mut r) = removed else { break };
            if self.top == 0 && self.modes & M_ALT == 0 {
                self.push_hist(&r);
            }
            self.clear_row(&mut r);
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

    fn restore(&mut self) {
        let (x, y, fg, bg, at) = self.saved;
        self.x = x.min(self.cols - 1);
        self.y = y.min(self.rows - 1);
        self.fg = fg;
        self.bg = bg;
        self.at = at;
        self.wrap_next = false;
    }

    fn reset(&mut self) {
        for row in &mut self.lines {
            *row = Row::new(self.cols, DEF_FG, DEF_BG);
        }
        self.x = 0;
        self.y = 0;
        self.fg = DEF_FG;
        self.bg = DEF_BG;
        self.at = 0;
        self.saved = (0, 0, DEF_FG, DEF_BG, 0);
        self.top = 0;
        self.bot = self.rows - 1;
        self.modes = M_WRAP | M_CURSOR;
        self.tabs = (0..self.cols).map(|i| i % 8 == 0).collect();
        self.wrap_next = false;
        self.sel = None;
        self.g0gfx = false;
        self.g1gfx = false;
        self.g1on = false;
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
            (b'?', 0) => matches!(f, b'h' | b'l' | b'J' | b'K'),
            (b'>', 0) => f == b'c',
            _ => false,
        };
        if !known {
            return;
        }
        match f {
            b'@' => {
                let n = self.par(0, 1).min(self.cols - self.x);
                let row = &mut self.lines[self.y];
                let tail = &mut row.c[self.x..];
                if n > 0 {
                    tail.rotate_right(n);
                    tail[..n].fill(Cell::blank(self.fg, self.bg));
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
                self.x = (self.x + self.par(0, 1)).min(self.cols - 1);
                self.wrap_next = false;
            }
            b'D' => {
                self.x = self.x.saturating_sub(self.par(0, 1));
                self.wrap_next = false;
            }
            b'E' => {
                self.y = (self.y + self.par(0, 1)).min(self.rows - 1);
                self.x = 0;
            }
            b'F' => {
                self.y = self.y.saturating_sub(self.par(0, 1));
                self.x = 0;
            }
            b'G' | b'`' => {
                self.x = (self.par(0, 1) - 1).min(self.cols - 1);
                self.wrap_next = false;
            }
            b'H' | b'f' => {
                let mut r = self.par(0, 1) - 1;
                let c = self.par(1, 1) - 1;
                if self.modes & M_ORIGIN != 0 {
                    r += self.top;
                }
                self.y = r.min(self.rows - 1);
                self.x = c.min(self.cols - 1);
                self.wrap_next = false;
            }
            b'I' => for _ in 0..self.par(0, 1) { self.tab_fwd(); },
            b'Z' => self.tab_back(self.par(0, 1)),
            b'J' => {
                let m = self.par(0, 0);
                match m {
                    0 => {
                        self.el(self.x, self.cols);
                        for y in self.y + 1..self.rows {
                            self.erase_row(y, 0, self.cols);
                        }
                    }
                    1 => {
                        for y in 0..self.y {
                            self.erase_row(y, 0, self.cols);
                        }
                        self.el(0, self.x + 1);
                    }
                    _ => {
                        if m == 3 {
                            self.hist.clear();
                            self.hist.shrink_to_fit();
                            self.view = 0;
                            self.sel = None;
                        }
                        for y in 0..self.rows {
                            self.erase_row(y, 0, self.cols);
                        }
                    }
                }
            }
            b'K' => {
                let m = self.par(0, 0);
                match m {
                    0 => self.el(self.x, self.cols),
                    1 => self.el(0, self.x + 1),
                    _ => self.el(0, self.cols),
                }
            }
            b'L' => {
                if self.y >= self.top && self.y <= self.bot {
                    for _ in 0..self.par(0, 1).min(self.bot - self.y + 1) {
                        self.move_blank_row(self.bot, self.y);
                    }
                }
            }
            b'M' => {
                if self.y >= self.top && self.y <= self.bot {
                    for _ in 0..self.par(0, 1).min(self.bot - self.y + 1) {
                        self.move_blank_row(self.y, self.bot);
                    }
                }
            }
            b'P' => {
                let n = self.par(0, 1).min(self.cols - self.x);
                let row = &mut self.lines[self.y];
                row.c.drain(self.x..self.x + n);
                while row.c.len() < self.cols {
                    row.c.push(Cell::blank(self.fg, self.bg));
                }
            }
            b'S' => self.scroll_up(self.par(0, 1)),
            b'T' => self.scroll_down(self.par(0, 1)),
            b'X' => {
                let n = self.par(0, 1).min(self.cols - self.x);
                self.el(self.x, self.x + n);
            }
            b'd' => {
                let mut r = self.par(0, 1) - 1;
                if self.modes & M_ORIGIN != 0 {
                    r += self.top;
                }
                self.y = r.min(self.rows - 1);
                self.wrap_next = false;
            }
            b'r' => {
                let t = self.par(0, 1) - 1;
                let b = self.par(1, 0).saturating_sub(1).min(self.rows - 1);
                if t < b {
                    self.top = t;
                    self.bot = b;
                    self.y = if self.modes & M_ORIGIN != 0 { t } else { 0 };
                    self.x = 0;
                }
            }
            b's' => self.saved = (self.x, self.y, self.fg, self.bg, self.at),
            b'u' => self.restore(),
            b'm' => self.sgr(),
            b'h' | b'l' => self.sm_rm(f),
            b'n' => match self.par(0, 0) {
                5 => self.resp.extend_from_slice(b"\x1b[0n"),
                6 => self
                    .resp
                    .extend_from_slice(format!("\x1b[{};{}R", self.y + 1, self.x + 1).as_bytes()),
                _ => {}
            },
            b'c' => {
                if self.privq == b'>' {
                    self.resp.extend_from_slice(b"\x1b[>0;0;0c");
                } else {
                    self.resp.extend_from_slice(b"\x1b[?6c");
                }
            }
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

    fn erase_row(&mut self, y: usize, x0: usize, x1: usize) {
        let row = &mut self.lines[y];
        if x1 >= self.cols {
            row.wrapped = false;
        }
        for cell in &mut row.c[x0.min(self.cols)..x1.min(self.cols)] {
            *cell = Cell::blank(self.fg, self.bg);
        }
    }

    fn el(&mut self, x0: usize, x1: usize) {
        let y = self.y;
        self.erase_row(y, x0, x1);
    }

    fn sm_rm(&mut self, f: u8) {
        if self.privq != b'?' {
            return;
        }
        let on = f == b'h';
        for i in 0..=self.npar.min(15) {
            match self.params[i] {
                1 => self.modes.set_bit(M_APPCUR, on),
                6 => {
                    self.modes.set_bit(M_ORIGIN, on);
                    self.y = if on { self.top } else { 0 };
                    self.x = 0;
                }
                7 => self.modes.set_bit(M_WRAP, on),
                25 => self.modes.set_bit(M_CURSOR, on),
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
            }
        } else if let Some((l, x, y, fg, bg, at)) = self.alt.take() {
            self.lines = l;
            self.x = x.min(self.cols - 1);
            self.y = y.min(self.rows - 1);
            self.fg = fg;
            self.bg = bg;
            self.at = at;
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
            match v {
                0 => {
                    self.fg = DEF_FG;
                    self.bg = DEF_BG;
                    self.at = 0;
                }
                1 => self.at |= A_BOLD,
                4 => self.at |= A_UNDER,
                7 => self.at |= A_REV,
                22 => self.at &= !A_BOLD,
                24 => self.at &= !A_UNDER,
                27 => self.at &= !A_REV,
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
                        if v == 38 {
                            self.fg = col;
                        } else {
                            self.bg = col;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn osc_done(&mut self) {
        if !self.osc_overflow {
            self.run_osc();
        }
        // keep a small buffer for the next title; release a large payload
        if self.osc.capacity() > OSC_KEEP {
            self.osc = Vec::new();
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
                    self.title = Some(t.to_string());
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
            10 => self.resp.extend_from_slice(b"\x1b]10;rgb:e8/e8/ee\x07"),
            11 => self.resp.extend_from_slice(b"\x1b]11;rgb:00/00/00\x07"),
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
            let mut rows: Vec<Row> = self.hist.drain(..).collect();
            let cursor = (*sx, rows.len() + *sy);
            rows.extend(saved.drain(..));
            let r = reflow(rows, cursor, false, nc, nr);
            self.hist = r.hist;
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
            let mut rows: Vec<Row> = self.hist.drain(..).collect();
            let cursor = (self.x, rows.len() + self.y);
            rows.extend(self.lines.drain(..));
            let r = reflow(rows, cursor, self.wrap_next, nc, nr);
            self.hist = r.hist;
            self.lines = r.lines;
            self.x = r.x;
            self.y = r.y;
            self.wrap_next = r.x == nc;
        }

        self.cols = nc;
        self.rows = nr;
        self.top = 0;
        self.bot = nr - 1;
        self.sel = None;
        self.view = self.view.min(self.hist.len());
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

    pub fn cursor_visible(&self) -> bool {
        self.modes & M_CURSOR != 0
    }

    // selection ---------------------------------------------------------

    /// Line number (scrollback + screen) of the `vis`-th visible row.
    pub fn abs_row(&self, vis: usize) -> usize {
        self.hist.len() - self.view.min(self.hist.len()) + vis.min(self.rows - 1)
    }

    fn line(&self, y: usize) -> Option<&Row> {
        match y.checked_sub(self.hist.len()) {
            Some(screen) => self.lines.get(screen),
            None => self.hist.get(y),
        }
    }

    fn clamp_pos(&self, x: usize, y: usize) -> (usize, usize) {
        (x.min(self.cols - 1), y.min(self.hist.len() + self.rows - 1))
    }

    pub fn sel_begin(&mut self, x: usize, y: usize) {
        let p = self.clamp_pos(x, y);
        self.sel = Some((p, p));
    }

    pub fn sel_extend(&mut self, x: usize, y: usize) {
        if let Some((a, _)) = self.sel {
            self.sel = Some((a, self.clamp_pos(x, y)));
        } else {
            self.sel_begin(x, y);
        }
    }

    pub fn sel_clear(&mut self) {
        self.sel = None;
    }

    /// Double-click: select the word at the cursor.
    pub fn sel_word(&mut self, x: usize, y: usize) {
        let (x, y) = self.clamp_pos(x, y);
        let is_word = |c: Cell| !(c.ch() == b' ' as u32 || c.ch() == 0);
        let Some(row) = self.line(y) else { return };
        let word_at = |i: usize| row.c.get(i).copied().is_some_and(is_word);
        if !word_at(x) {
            self.sel_begin(x, y);
            return;
        }
        let mut x0 = x;
        let mut x1 = x;
        while x0 > 0 && word_at(x0 - 1) {
            x0 -= 1;
        }
        while x1 + 1 < self.cols && word_at(x1 + 1) {
            x1 += 1;
        }
        self.sel = Some(((x0, y), (x1, y)));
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
    pub fn sel_text(&self) -> Option<String> {
        let ((ax, ay), (bx, by)) = self.sel_sorted()?;
        let mut s = String::new();
        for y in ay..=by {
            let row = self.line(y)?;
            let x0 = if y == ay { ax } else { 0 };
            let x1 = (if y == by { bx } else { self.cols - 1 }).min(self.cols - 1);
            for x in x0..=x1 {
                let cell = row.c.get(x).copied().unwrap_or(Cell::blank(DEF_FG, DEF_BG));
                if cell.at & A_CONT != 0 {
                    continue;
                }
                if let Some(ch) = char::from_u32(cell.ch()) {
                    s.push(ch);
                }
            }
            if !row.wrapped {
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

    // rendering
    // A pane is drawn as horizontal bands, one per text row (plus the leftover
    // strip below the last one). `band` gathers everything that decides a
    // band's pixels, so the caller can skip bands whose key did not change.

    pub fn bands(area: Rect, k: i32) -> usize {
        (area.h.max(0) as usize).div_ceil((10 * k) as usize)
    }

    pub fn band<'a>(&'a self, vr: usize, area: Rect, k: i32, focused: bool, blink_on: bool) -> Band<'a> {
        let cw = 6 * k;
        let chh = 10 * k;
        let vis_rows = (area.h / chh).max(1) as usize;
        let ncol = ((area.w / cw).max(1) as usize).min(self.cols);
        let hist_len = self.hist.len();
        let total = hist_len + self.lines.len();
        let abs = hist_len.saturating_sub(self.view) + vr;
        let py = area.y + vr as i32 * chh;
        let ph = chh.min(area.y + area.h - py);

        let cells: Option<&[Cell]> = if vr >= vis_rows || abs >= total {
            None
        } else if abs < hist_len {
            Some(&self.hist[abs].c)
        } else {
            Some(&self.lines[abs - hist_len].c)
        };

        let sel = match self.sel_sorted() {
            Some(((ax, ay), (bx, by))) if cells.is_some() && ay <= abs && abs <= by => Some((
                if abs == ay { ax } else { 0 },
                if abs == by { bx } else { self.cols - 1 },
            )),
            _ => None,
        };

        let here = self.view == 0 && self.cursor_visible() && vr == self.y && vr < vis_rows && self.x < ncol;
        let cursor = match (here, focused, blink_on) {
            (false, ..) | (true, true, false) => None,
            (true, f, _) => Some((self.x, f)),
        };

        // scrollback position indicator: only the bands it crosses
        let thumb = if self.view > 0 {
            let th = (((vis_rows as f32 / total.max(1) as f32) * area.h as f32).ceil() as i32).max(8);
            let ty = area.y + ((area.h - th) as f32 * (1.0 - self.view as f32 / hist_len.max(1) as f32)) as i32;
            let ty = ty.max(area.y);
            (ty < py + ph && ty + th > py).then_some((ty, th))
        } else {
            None
        };

        Band { rect: Rect::new(area.x, py, area.w, ph), ncol, cells, sel, cursor, thumb, k }
    }
}

pub struct Band<'a> {
    rect: Rect,
    ncol: usize,
    cells: Option<&'a [Cell]>,
    sel: Option<(usize, usize)>,
    cursor: Option<(usize, bool)>, // column, focused
    thumb: Option<(i32, i32)>,     // top, height
    k: i32,
}

#[inline]
fn hash(h: u64, v: u64) -> u64 {
    let h = (h ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^ (h >> 29)
}

impl Band<'_> {
    /// Fingerprint of the band's pixels. The pane rectangle is not included:
    /// the caller redraws everything when the layout changes.
    pub fn key(&self) -> u64 {
        let mut h = hash(0xCBF2_9CE4_8422_2325, self.ncol as u64);
        if let Some(cells) = self.cells {
            for i in 0..self.ncol {
                let cell = cells.get(i).copied().unwrap_or(Cell::blank(DEF_FG, DEF_BG));
                h = hash(h, cell.bits());
            }
        }
        if let Some((a, b)) = self.sel {
            h = hash(h, 1 << 62 | (a as u64) << 16 | b as u64);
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
        let k = self.k;
        let (cw, chh) = (6 * k, 10 * k);
        let Rect { x, y: py, w, h } = self.rect;
        let pal = font::palette();
        c.rect(x, py, w, h, font::BG_TERM);

        if let Some(cells) = self.cells {
            for vx in 0..self.ncol {
                let cell = cells.get(vx).copied().unwrap_or(Cell::blank(DEF_FG, DEF_BG));
                let mut fg = if cell.fg == DEF_FG { font::FG_TERM } else { pal[cell.fg as usize] };
                let mut bg = if cell.bg == DEF_BG { font::BG_TERM } else { pal[cell.bg as usize] };
                if cell.at & A_REV != 0 {
                    std::mem::swap(&mut fg, &mut bg);
                }
                let px = x + vx as i32 * cw;
                if bg != font::BG_TERM {
                    c.rect(px, py, cw, chh, bg);
                }
                // the second half of a wide character only has a background
                if cell.at & A_CONT == 0 {
                    c.glyph(px, py, cell.ch(), k, fg, cell.at & A_BOLD != 0);
                    if cell.at & A_UNDER != 0 {
                        c.rect(px, py + 8 * k, cw, k, fg);
                    }
                }
                if self.sel.is_some_and(|(a, b)| vx >= a && vx <= b) {
                    c.blend_rect(px, py, cw, chh, font::SEL, 130);
                }
            }
        }

        if let Some((col, focused)) = self.cursor {
            let cx = x + col as i32 * cw;
            if focused {
                if let Some(cell) = self.cells.and_then(|r| r.get(col)) {
                    c.rect(cx, py, cw, chh, font::CURSOR);
                    c.glyph(cx, py, cell.ch(), k, font::BG_TERM, cell.at & A_BOLD != 0);
                }
            } else {
                c.blend_rect(cx, py, cw, 1, font::CURSOR, 150);
                c.blend_rect(cx, py + chh - 1, cw, 1, font::CURSOR, 150);
                c.blend_rect(cx, py, 1, chh, font::CURSOR, 150);
                c.blend_rect(cx + cw - 1, py, 1, chh, font::CURSOR, 150);
            }
        }

        if let Some((ty, th)) = self.thumb {
            let top = ty.max(py);
            c.blend_rect(x + w - 2, top, 2, (ty + th).min(py + h) - top, font::CURSOR, 180);
        }
    }
}

struct Reflowed {
    hist: VecDeque<Row>,
    lines: VecDeque<Row>,
    x: usize,
    y: usize,
}

fn is_blank(c: &Cell) -> bool {
    c.ch() == b' ' as u32 && c.bg == DEF_BG && c.at & (A_REV | A_UNDER) == 0
}

fn used_len(cells: &[Cell]) -> usize {
    cells.iter().rposition(|c| !is_blank(c)).map_or(0, |p| p + 1)
}

/// Re-wrap scrollback + screen to `nc` columns. Nothing is cut off: long lines
/// continue on the next row and join up again when the window grows.
/// `cursor` is (column, row index into `rows`).
/// `pending_wrap` says the cursor still has to wrap before the next character.
fn reflow(rows: Vec<Row>, cursor: (usize, usize), pending_wrap: bool, nc: usize, nr: usize) -> Reflowed {
    let (cur_x, cur_row) = cursor;
    let mut out: Vec<Row> = Vec::with_capacity(rows.len());
    let (mut x, mut y) = (0, 0);
    let mut line: Vec<Cell> = Vec::new(); // one logical line
    let mut cur_off = None;
    let mut rows = rows.into_iter().enumerate().peekable();

    while let Some((i, row)) = rows.next() {
        if i == cur_row {
            cur_off = Some(line.len() + cur_x);
        }
        line.extend_from_slice(&row.c);
        if row.wrapped {
            if let Some((_, next)) = rows.peek() {
                // drop the filler left when a wide char did not fit
                if next.c.first().is_some_and(|c| c.at & A_WIDE != 0) && line.last().is_some_and(is_blank) {
                    line.pop();
                }
                continue;
            }
        }

        let used = used_len(&line);
        line.resize(used.max(cur_off.unwrap_or(0)), Cell::blank(DEF_FG, DEF_BG));

        let mut cur = Row { c: Vec::with_capacity(nc), wrapped: false };
        let mut k = 0;
        while k < line.len() {
            let cell = line[k];
            let w = if cell.at & A_WIDE != 0 && k + 1 < line.len() { 2 } else { 1 };
            if cur.c.len() + w > nc {
                cur.c.resize(nc, Cell::blank(DEF_FG, DEF_BG));
                cur.wrapped = true;
                out.push(std::mem::replace(&mut cur, Row { c: Vec::with_capacity(nc), wrapped: false }));
            }
            if cur_off.is_some_and(|o| o >= k && o < k + w) {
                (x, y) = (cur.c.len() + (cur_off.unwrap_or(0) - k), out.len());
            }
            cur.c.extend_from_slice(&line[k..k + w]);
            k += w;
        }
        // cursor just past the last character
        if cur_off.is_some_and(|o| o >= line.len()) {
            if cur.c.len() == nc && !pending_wrap {
                cur.wrapped = true;
                out.push(std::mem::replace(&mut cur, Row { c: Vec::with_capacity(nc), wrapped: false }));
            }
            (x, y) = (cur.c.len(), out.len());
        }
        cur.c.resize(nc, Cell::blank(DEF_FG, DEF_BG));
        out.push(cur);
        line.clear();
        cur_off = None;
    }

    // unused space below the cursor does not push text into the scrollback
    while out.len() > y + 1 && out.last().is_some_and(|r| !r.wrapped && r.c.iter().all(is_blank)) {
        out.pop();
    }

    // the screen is the bottom of the buffer, but always contains the cursor
    let start = out.len().saturating_sub(nr).min(y);
    let mut lines: VecDeque<Row> = out.split_off(start).into();
    lines.resize_with(nr, || Row::new(nc, DEF_FG, DEF_BG));
    let mut hist: VecDeque<Row> = out.into();
    let excess = hist.len().saturating_sub(HISTORY);
    hist.drain(..excess);
    for row in &mut hist {
        if !row.wrapped {
            row.c.truncate(used_len(&row.c));
            row.c.shrink_to_fit();
        }
    }
    hist.shrink_to_fit();
    Reflowed { hist, lines, x, y: y - start }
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
        assert_eq!(t.hist[0].c.len(), 2);
        t.sel = Some(((0, 0), (19, 0)));
        assert_eq!(t.sel_text().as_deref(), Some("ab"));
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
        let area = Rect::new(0, 0, 240, 120);
        let mut t = term();
        t.feed(b"one\r\ntwo\r\n");
        let keys = |t: &Term| (0..Term::bands(area, 2)).map(|v| t.band(v, area, 2, true, true).key()).collect::<Vec<_>>();
        let before = keys(&t);
        t.feed(b"\x1b[1;1HONE\x1b[3;1H");
        let after = keys(&t);
        assert_ne!(before[0], after[0]);
        assert_eq!(before[1..], after[1..]);
    }

    #[test]
    fn cursor_up_past_top_is_clamped() {
        let mut t = term();
        t.feed(b"\x1b[2;6r\x1b[4;1H\x1b[99A");
        assert_eq!(t.y, 1);
    }
}
