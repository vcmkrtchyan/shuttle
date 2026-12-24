//! Finds the web address under a terminal cell, for Ctrl+click.
//!
//! Two kinds: an address written out on the screen, and an OSC 8 link, where
//! the program names the address separately from the text it shows. Server
//! output is untrusted, so only http and https addresses count, and a link
//! whose text is not its address is marked `hidden` so the user can be asked.

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;

/// Rows followed up and down from the pointer when a line is wrapped.
const MAX_ROWS: i32 = 50;
const MAX_URL: usize = 8 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub url: String,
    /// First and last cell, both included.
    pub start: Point,
    pub end: Point,
    /// The text on the screen does not show where the link goes.
    pub hidden: bool,
}

pub fn at<T: EventListener>(term: &Term<T>, point: Point) -> Option<Link> {
    let grid = term.grid();
    if point.line < term.topmost_line() || point.line > term.bottommost_line() || point.column >= term.columns() {
        return None;
    }
    if let Some(target) = grid[point].hyperlink() {
        let url = clean(target.uri())?;
        let cells = cells_around(term, point, |_| true);
        let same = |p: &Point| grid[*p].hyperlink().as_ref() == Some(&target);
        let i = cells.iter().position(|(_, p)| *p == point || is_spacer_of(term, point, *p))?;
        let first = cells[..i].iter().rposition(|(_, p)| !same(p)).map_or(0, |n| n + 1);
        let last = cells[i..].iter().position(|(_, p)| !same(p)).map_or(cells.len(), |n| i + n) - 1;
        let text: String = cells[first..=last].iter().map(|(c, _)| *c).collect();
        return Some(Link { hidden: !shows(&text, &url), url, start: cells[first].1, end: cells[last].1 });
    }

    let cells = cells_around(term, point, is_url_char);
    let i = cells.iter().position(|(_, p)| *p == point)?;
    let text: Vec<char> = cells.iter().map(|(c, _)| *c).collect();
    let (from, to) = find(&text, i)?;
    let url = clean(&text[from..to].iter().collect::<String>())?;
    Some(Link { url, start: cells[from].1, end: cells[to - 1].1, hidden: false })
}

fn is_spacer_of<T>(term: &Term<T>, point: Point, wide: Point) -> bool {
    term.grid()[point].flags.contains(Flags::WIDE_CHAR_SPACER)
        && wide.line == point.line
        && wide.column + 1 == point.column
}

/// The cells of the wrapped line around `point`, without the blanks that pad
/// wide characters. Rows are followed only while the text at their edge
/// passes `keep`.
fn cells_around<T: EventListener>(term: &Term<T>, point: Point, keep: impl Fn(char) -> bool) -> Vec<(char, Point)> {
    let grid = term.grid();
    let last = term.last_column();
    let wraps = |line: Line| {
        let cell = &grid[Point::new(line, last)];
        cell.flags.contains(Flags::WRAPLINE) && keep(cell.c)
    };
    let (mut top, mut bottom) = (point.line, point.line);
    while top > term.topmost_line() && point.line.0 - top.0 < MAX_ROWS && wraps(top - 1) {
        top -= 1;
    }
    while bottom < term.bottommost_line() && bottom.0 - point.line.0 < MAX_ROWS && wraps(bottom) {
        bottom += 1;
    }
    let mut out = Vec::new();
    for line in top.0..=bottom.0 {
        for col in 0..=last.0 {
            let p = Point::new(Line(line), Column(col));
            let cell = &grid[p];
            if !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                out.push((cell.c, p));
            }
        }
    }
    out
}

fn is_url_char(c: char) -> bool {
    c.is_ascii_graphic() && !"\"<>`{}|\\^".contains(c)
}

/// The address in `text` that covers index `i`, as a half-open range.
fn find(text: &[char], i: usize) -> Option<(usize, usize)> {
    if !is_url_char(text[i]) {
        return None;
    }
    let from = text[..i].iter().rposition(|c| !is_url_char(*c)).map_or(0, |n| n + 1);
    let to = text[i..].iter().position(|c| !is_url_char(*c)).map_or(text.len(), |n| i + n);
    // The first address in the run: one may contain another, as in
    // `https://a/?u=https://b`.
    let start = (from..=i.min(to)).find(|&s| scheme_len(&text[s..to]).is_some())?;
    let end = trim_end(text, start, to);
    (i < end).then_some((start, end))
}

fn scheme_len(text: &[char]) -> Option<usize> {
    ["https://", "http://"]
        .into_iter()
        .find(|s| text.len() >= s.len() && s.chars().zip(text).all(|(a, b)| a == b.to_ascii_lowercase()))
        .map(str::len)
}

/// Leaves out punctuation that belongs to the sentence: `(see https://a/b).`
fn trim_end(text: &[char], start: usize, mut end: usize) -> usize {
    while end > start {
        let count = |c: char| text[start..end].iter().filter(|x| **x == c).count();
        let drop = match text[end - 1] {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' => true,
            ')' => count(')') > count('('),
            ']' => count(']') > count('['),
            _ => false,
        };
        if !drop {
            break;
        }
        end -= 1;
    }
    end
}

/// An address safe to hand to Windows: http or https with a host, no spaces or
/// control characters, anything outside ASCII percent-encoded.
fn clean(url: &str) -> Option<String> {
    let head: Vec<char> = url.chars().take(9).collect();
    let host = scheme_len(&head).and_then(|n| url.chars().nth(n))?;
    if url.len() > MAX_URL || !(host.is_alphanumeric() || host == '[') {
        return None;
    }
    let mut out = String::with_capacity(url.len());
    for b in url.bytes() {
        match b {
            b'"' | b'<' | b'>' | b'\\' | b'`' => return None,
            0x21..=0x7e => out.push(b as char),
            0x80.. => out.push_str(&format!("%{b:02X}")),
            _ => return None,
        }
    }
    Some(out)
}

/// True when the text on the screen is the address, or its beginning with the
/// whole host visible (a long address cut at the edge of the screen).
fn shows(text: &str, url: &str) -> bool {
    let text = text.trim();
    if text == url || url.strip_suffix('/') == Some(text) {
        return true;
    }
    let host_shown = text.split_once("://").is_some_and(|(_, rest)| rest.contains('/'));
    host_shown && url.starts_with(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{Size, Terminal};
    use alacritty_terminal::vte::ansi::Processor;

    /// The link at a cell of a 40-column terminal fed with `text`.
    fn link(text: &str, col: usize, row: i32) -> Option<Link> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let t = Terminal::new(Size { cols: 40, rows: 10, cell_w: 8, cell_h: 16 }, tx);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut *t.term.lock(), text.as_bytes());
        let term = t.term.lock();
        at(&*term, Point::new(Line(row), Column(col)))
    }

    fn url(text: &str, col: usize) -> Option<String> {
        link(text, col, 0).map(|l| l.url)
    }

    #[test]
    fn finds_a_written_address_only_under_the_pointer() {
        let s = "go to https://a.io/x?y=1#z now";
        assert_eq!(url(s, 6).as_deref(), Some("https://a.io/x?y=1#z"));
        assert_eq!(url(s, 25).as_deref(), Some("https://a.io/x?y=1#z"));
        assert_eq!(url(s, 5), None);
        assert_eq!(url(s, 26), None);
        assert_eq!(url(s, 39), None);
        let l = link(s, 10, 0).unwrap();
        assert_eq!((l.start.column.0, l.end.column.0, l.hidden), (6, 25, false));
    }

    #[test]
    fn leaves_out_the_sentences_punctuation() {
        assert_eq!(url("(see https://a.io/b).", 8).as_deref(), Some("https://a.io/b"));
        assert_eq!(url("https://a.io/b_(c),", 3).as_deref(), Some("https://a.io/b_(c)"));
        assert_eq!(url("[x](http://a.io)", 6).as_deref(), Some("http://a.io"));
        assert_eq!(url("\"http://localhost:3000/\"", 6).as_deref(), Some("http://localhost:3000/"));
        assert_eq!(url("│https://a.io│", 4).as_deref(), Some("https://a.io"));
        assert_eq!(url("https://a.io.", 12), None, "the full stop is not part of the link");
    }

    #[test]
    fn only_web_addresses_count() {
        for s in ["file:///c:/windows/notepad.exe", "ms-settings:about", "javascript:alert(1)", "https://", "http://)"] {
            assert_eq!(url(s, 3), None, "{s}");
            assert_eq!(url(&format!("\x1b]8;;{s}\x07click\x1b]8;;\x07"), 1), None, "{s}");
        }
    }

    #[test]
    fn follows_an_address_over_wrapped_rows() {
        let long = format!("https://a.io/{}", "abcdefghi/".repeat(9));
        let text = format!("see {long} end");
        for (col, row) in [(6, 0), (0, 1), (39, 1), (3, 2)] {
            assert_eq!(link(&text, col, row).map(|l| l.url).as_deref(), Some(long.as_str()), "{col},{row}");
        }
        // A real line break ends it.
        assert_eq!(link("https://a.io/b\r\nnext", 1, 1), None);
    }

    #[test]
    fn a_link_with_other_text_is_marked_hidden() {
        let osc = |u: &str, t: &str| format!("ab \x1b]8;;{u}\x1b\\{t}\x1b]8;;\x1b\\ cd");
        let l = link(&osc("https://a.io/pull/1", "PR #1"), 4, 0).unwrap();
        assert_eq!((l.url.as_str(), l.hidden), ("https://a.io/pull/1", true));
        assert_eq!((l.start.column.0, l.end.column.0), (3, 7));
        assert_eq!(link(&osc("https://a.io/pull/1", "PR #1"), 9, 0), None);
        let hidden = |u: &str, t: &str| link(&osc(u, t), 4, 0).unwrap().hidden;
        assert!(!hidden("https://a.io/", "https://a.io"));
        assert!(!hidden("https://a.io/long/path", "https://a.io/long"));
        assert!(hidden("https://evil.io/", "https://a.io/"));
        assert!(hidden("https://a.io.evil.io/", "https://a.io"), "a look-alike host");
        // Wide characters: both halves are the link.
        assert!(link(&osc("https://a.io/", "界界"), 4, 0).unwrap().hidden);
    }

    #[test]
    fn unsafe_characters_never_reach_windows() {
        assert_eq!(clean("https://a.io/a b"), None);
        assert_eq!(clean("https://a.io/\" --flag"), None);
        assert_eq!(clean("https://a.io/\u{202e}x").as_deref(), Some("https://a.io/%E2%80%AEx"));
        assert_eq!(clean("HTTPS://a.io").as_deref(), Some("HTTPS://a.io"));
    }
}
