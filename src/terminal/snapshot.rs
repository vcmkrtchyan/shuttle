//! A cheap copy of the visible screen, taken under the terminal lock once per
//! frame, with colours already resolved. Rendering works only from this copy.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use alacritty_terminal::Term;
use std::sync::OnceLock;

use crate::ui::tokens;

pub const F_BOLD: u8 = 1;
pub const F_ITALIC: u8 = 2;
pub const F_UNDERLINE: u8 = 4;
pub const F_STRIKE: u8 = 8;
pub const F_WIDE: u8 = 16;
pub const F_SPACER: u8 = 32;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cell {
    pub c: char,
    pub fg: u32,
    pub bg: u32,
    pub flags: u8,
}

impl Default for Cell {
    fn default() -> Self {
        Self { c: ' ', fg: tokens::TERM_FG, bg: tokens::TERM_BG, flags: 0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CursorStyle {
    Block,
    Beam,
    Underline,
}

#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    pub col: usize,
    pub row: usize,
    pub style: CursorStyle,
}

pub struct Frame {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
    pub cursor: Option<Cursor>,
    pub display_offset: usize,
    #[allow(dead_code)]
    pub mode: TermMode,
}

impl Frame {
    pub fn row(&self, r: usize) -> &[Cell] {
        &self.cells[r * self.cols..(r + 1) * self.cols]
    }

    /// Underlines the visible cells from `start` to `end`, both included.
    pub fn underline(&mut self, start: Point, end: Point) {
        let index = |p: Point| (p.line.0 as i64 + self.display_offset as i64) * self.cols as i64 + p.column.0 as i64;
        let from = index(start).max(0) as usize;
        let to = (index(end) + 1).clamp(0, self.cells.len() as i64) as usize;
        for cell in self.cells.get_mut(from..to).unwrap_or_default() {
            cell.flags |= F_UNDERLINE;
        }
    }
}

fn table() -> &'static [u32; 256] {
    static T: OnceLock<[u32; 256]> = OnceLock::new();
    T.get_or_init(tokens::xterm_256)
}

/// RGB for an xterm colour index or a named colour index (256+).
pub fn palette_rgb(index: usize) -> u32 {
    match index {
        0..=255 => table()[index],
        256 => tokens::TERM_FG,
        257 => tokens::TERM_BG,
        258 => tokens::TERM_CURSOR,
        _ => tokens::TERM_FG,
    }
}

fn dim(rgb: u32) -> u32 {
    let r = ((rgb >> 16) & 0xff) * 2 / 3;
    let g = ((rgb >> 8) & 0xff) * 2 / 3;
    let b = (rgb & 0xff) * 2 / 3;
    (r << 16) | (g << 8) | b
}

fn resolve(color: Color, colors: &Colors, flags: Flags) -> u32 {
    let lookup = |i: usize| -> u32 {
        colors[i].map(|c| ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32).unwrap_or_else(|| palette_rgb(i))
    };
    match color {
        Color::Spec(c) => ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32,
        Color::Indexed(i) => {
            let i = i as usize;
            if flags.contains(Flags::BOLD) && i < 8 { lookup(i + 8) } else { lookup(i) }
        }
        Color::Named(n) => {
            let i = n as usize;
            match n {
                NamedColor::Foreground => lookup(256),
                NamedColor::Background => lookup(257),
                NamedColor::Cursor => lookup(258),
                NamedColor::BrightForeground => table()[15],
                NamedColor::DimForeground => dim(lookup(256)),
                _ if i < 8 && flags.contains(Flags::BOLD) => lookup(i + 8),
                _ if i < 16 => lookup(i),
                // Dim variants of the 8 base colours.
                _ if (259..267).contains(&i) => dim(lookup(i - 259)),
                _ => lookup(256),
            }
        }
    }
}

pub fn take<T: alacritty_terminal::event::EventListener>(term: &Term<T>) -> Frame {
    let cols = term.columns();
    let rows = term.screen_lines();
    let mut cells = vec![Cell::default(); cols * rows];
    let content = term.renderable_content();
    let offset = content.display_offset;
    let colors = content.colors;
    let selection = content.selection;

    for indexed in content.display_iter {
        let row = indexed.point.line.0 + offset as i32;
        if row < 0 || row as usize >= rows {
            continue;
        }
        let col = indexed.point.column.0;
        if col >= cols {
            continue;
        }
        let cell = indexed.cell;
        let f = cell.flags;
        let mut fg = resolve(cell.fg, colors, f);
        let mut bg = resolve(cell.bg, colors, Flags::empty());
        if f.contains(Flags::DIM) && !matches!(cell.fg, Color::Named(_)) {
            fg = dim(fg);
        } else if f.contains(Flags::DIM) {
            if let Color::Named(n) = cell.fg {
                if (n as usize) < 8 || n == NamedColor::Foreground {
                    fg = dim(fg);
                }
            }
        }
        if f.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        if let Some(sel) = &selection {
            if sel.contains(Point::new(indexed.point.line, indexed.point.column)) {
                bg = tokens::TERM_SELECTION;
            }
        }
        if f.contains(Flags::HIDDEN) {
            fg = bg;
        }
        let mut flags = 0u8;
        if f.contains(Flags::BOLD) { flags |= F_BOLD; }
        if f.contains(Flags::ITALIC) { flags |= F_ITALIC; }
        if f.intersects(Flags::ALL_UNDERLINES) { flags |= F_UNDERLINE; }
        if f.contains(Flags::STRIKEOUT) { flags |= F_STRIKE; }
        if f.contains(Flags::WIDE_CHAR) { flags |= F_WIDE; }
        if f.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) { flags |= F_SPACER; }
        let c = if cell.c == '\t' || cell.c == '\0' { ' ' } else { cell.c };
        cells[row as usize * cols + col] = Cell { c, fg, bg, flags };
    }

    let cursor = {
        let cur = content.cursor;
        let row = cur.point.line.0 + offset as i32;
        let style = match cur.shape {
            CursorShape::Hidden => None,
            CursorShape::Beam => Some(CursorStyle::Beam),
            CursorShape::Underline => Some(CursorStyle::Underline),
            _ => Some(CursorStyle::Block),
        };
        match style {
            Some(style) if row >= 0 && (row as usize) < rows && cur.point.column.0 < cols => {
                Some(Cursor { col: cur.point.column.0, row: row as usize, style })
            }
            _ => None,
        }
    };

    Frame { cols, rows, cells, cursor, display_offset: offset, mode: content.mode }
}

/// Grid point under a viewport cell, for selection.
pub fn grid_point(display_offset: usize, col: usize, row: usize) -> Point {
    Point::new(Line(row as i32 - display_offset as i32), Column(col))
}

// ---- Row layout: background runs and text segments ----

#[derive(Debug, PartialEq)]
pub struct BgRun {
    pub col: usize,
    pub len: usize,
    pub color: u32,
}

#[derive(Debug, PartialEq)]
pub struct Segment {
    pub col: usize,
    pub text: String,
    pub fg: u32,
    pub flags: u8,
    /// Grid cells covered. Wide characters get their own segment of 2 cells.
    pub cells: usize,
}

pub fn layout_row(cells: &[Cell]) -> (Vec<BgRun>, Vec<Segment>) {
    let mut bgs: Vec<BgRun> = Vec::new();
    let mut segs: Vec<Segment> = Vec::new();
    for (col, cell) in cells.iter().enumerate() {
        if cell.bg != tokens::TERM_BG {
            match bgs.last_mut() {
                Some(run) if run.color == cell.bg && run.col + run.len == col => run.len += 1,
                _ => bgs.push(BgRun { col, len: 1, color: cell.bg }),
            }
        }
        if cell.flags & F_SPACER != 0 {
            continue;
        }
        let style = cell.flags & (F_BOLD | F_ITALIC | F_UNDERLINE | F_STRIKE);
        let wide = cell.flags & F_WIDE != 0;
        let visible = cell.c != ' ' || style & (F_UNDERLINE | F_STRIKE) != 0;
        if wide {
            segs.push(Segment { col, text: cell.c.to_string(), fg: cell.fg, flags: style, cells: 2 });
            continue;
        }
        match segs.last_mut() {
            Some(s) if s.cells != 2 && s.col + s.cells == col && s.fg == cell.fg && s.flags == style
                && (visible || cell.c == ' ') =>
            {
                s.text.push(cell.c);
                s.cells += 1;
            }
            _ if visible => segs.push(Segment { col, text: cell.c.to_string(), fg: cell.fg, flags: style, cells: 1 }),
            _ => {}
        }
    }
    // Drop trailing spaces; they draw nothing.
    for s in &mut segs {
        if s.flags & (F_UNDERLINE | F_STRIKE) == 0 {
            let trimmed = s.text.trim_end_matches(' ').len();
            let removed = s.text.len() - trimmed;
            s.text.truncate(trimmed);
            s.cells -= removed;
        }
    }
    segs.retain(|s| !s.text.is_empty());
    (bgs, segs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(c: char) -> Cell {
        Cell { c, ..Cell::default() }
    }

    #[test]
    fn groups_runs_and_trims() {
        let mut row: Vec<Cell> = "ab  cd   ".chars().map(cell).collect();
        row[4].fg = 0xff0000;
        row[5].fg = 0xff0000;
        let (bgs, segs) = layout_row(&row);
        assert!(bgs.is_empty());
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].text, "ab");
        assert_eq!((segs[1].col, segs[1].text.as_str()), (4, "cd"));
    }

    #[test]
    fn wide_chars_get_own_segment() {
        let mut row = vec![cell('a'), cell('界'), cell(' '), cell('b')];
        row[1].flags = F_WIDE;
        row[2].flags = F_SPACER;
        let (_, segs) = layout_row(&row);
        assert_eq!(segs.len(), 3);
        assert_eq!((segs[1].col, segs[1].cells), (1, 2));
        assert_eq!(segs[2].col, 3);
    }

    #[test]
    fn underlines_only_the_visible_part_of_a_link() {
        // Scrolled back by 5: the top row is grid line -5.
        let mut f =
            Frame { cols: 4, rows: 2, cells: vec![cell('a'); 8], cursor: None, display_offset: 5, mode: TermMode::NONE };
        let lined = |f: &Frame| f.cells.iter().map(|c| c.flags & F_UNDERLINE != 0).collect::<Vec<_>>();
        f.underline(Point::new(Line(-9), Column(0)), Point::new(Line(-7), Column(0)));
        assert!(!lined(&f).contains(&true), "wholly above the screen");
        f.underline(Point::new(Line(-6), Column(2)), Point::new(Line(-5), Column(1)));
        assert_eq!(lined(&f), [true, true, false, false, false, false, false, false]);
        f.underline(Point::new(Line(-4), Column(3)), Point::new(Line(0), Column(1)));
        assert!(lined(&f)[7] && !lined(&f)[6]);
    }

    #[test]
    fn background_runs_merge() {
        let mut row: Vec<Cell> = "    ".chars().map(cell).collect();
        row[1].bg = 0x112233;
        row[2].bg = 0x112233;
        let (bgs, _) = layout_row(&row);
        assert_eq!(bgs, vec![BgRun { col: 1, len: 2, color: 0x112233 }]);
    }
}
