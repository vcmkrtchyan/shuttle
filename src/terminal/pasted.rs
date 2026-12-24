//! Removes the highlight a shell leaves on pasted text after Ctrl+C.
//!
//! Bash and zsh show a paste in reverse video and redraw it plainly on the
//! next key. Ctrl+C makes them start a new prompt without that redraw, so the
//! abandoned line would stay highlighted for good.

use alacritty_terminal::Term;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Point};
use alacritty_terminal::term::cell::Flags;

/// Clears the reverse video from `text` where it ends at the cursor. Does
/// nothing unless all of it is there and highlighted, so whatever else a
/// program draws in reverse is left alone. True when something changed.
pub fn unhighlight<T>(term: &mut Term<T>, text: &str) -> bool {
    let mut left: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    let cursor = &term.grid().cursor;
    let mut at = cursor.point;
    // After filling the last column the cursor still sits on that character.
    let mut inclusive = cursor.input_needs_wrap;
    let mut cells = vec![];
    loop {
        if !inclusive {
            if at.column > Column(0) {
                at.column -= 1;
            } else if at.line > term.topmost_line() {
                at = Point::new(at.line - 1, term.last_column());
            } else {
                break;
            }
        }
        inclusive = false;
        let cell = &term.grid()[at];
        let inverse = cell.flags.contains(Flags::INVERSE);
        if cell.c.is_whitespace() {
            // Blanks past the end of a line are not highlighted.
            if !inverse && left.is_empty() {
                break;
            }
        } else {
            if left.is_empty() {
                break;
            }
            let marks = cell.zerowidth().unwrap_or_default().iter().rev();
            if !inverse || !marks.chain([&cell.c]).all(|c| left.pop() == Some(*c)) {
                return false;
            }
        }
        if inverse {
            cells.push(at);
        }
    }
    if !left.is_empty() {
        return false;
    }
    for p in &cells {
        term.grid_mut()[*p].flags.remove(Flags::INVERSE);
    }
    !cells.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::{Config, test::TermSize};
    use alacritty_terminal::vte::ansi::Processor;

    /// Feeds `bytes` to a 40-column terminal, then reports whether anything
    /// was cleared and the text still highlighted.
    fn run(bytes: &str, pasted: &str) -> (bool, String) {
        let mut term = Term::new(Config::default(), &TermSize::new(40, 6), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, bytes.as_bytes());
        let changed = unhighlight(&mut term, pasted);
        let grid = term.grid();
        let mut rest = String::new();
        for line in term.topmost_line().0..=term.bottommost_line().0 {
            for col in 0..40 {
                let cell = &grid[Point::new(alacritty_terminal::index::Line(line), Column(col))];
                if cell.flags.contains(Flags::INVERSE) {
                    rest.push(cell.c);
                }
            }
        }
        (changed, rest)
    }

    // The byte sequences are what bash 5.3 sends for these pastes.
    #[test]
    fn clears_what_bash_highlights() {
        for (bytes, pasted) in [
            ("$ \x1b[7mecho hi\x1b[27m", "echo hi"),
            ("$ \x1b[7m  end sp  \x1b[27m", "  end sp  "),
            ("$ \x1b[7mone two\x1b[27m\r\n\r\x1b[7mthree  four\x1b[27m", "one two\r\nthree  four"),
            (
                "$ \x1b[7ma long line that must wrap around the \x1b[27m\x1b[7me\x1b[27m\r\x1b[7medge of forty columns\x1b[27m",
                "a long line that must wrap around the edge of forty columns",
            ),
            ("$ \x1b[7mw\u{4f60}xe\u{301}\x1b[27m", "w\u{4f60}xe\u{301}"),
        ] {
            assert_eq!(run(bytes, pasted), (true, String::new()), "{pasted:?}");
        }
    }

    #[test]
    fn follows_a_paste_into_the_scrollback_and_the_last_column() {
        let lines: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
        let shown: Vec<String> = lines.iter().map(|l| format!("\x1b[7m{l}\x1b[27m")).collect();
        assert_eq!(run(&shown.join("\r\n"), &lines.join("\n")), (true, String::new()));
        let full = "x".repeat(40);
        assert_eq!(run(&format!("\x1b[7m{full}\x1b[27m"), &full), (true, String::new()));
    }

    #[test]
    fn leaves_other_reverse_video_alone() {
        // Something else highlighted, before the paste or instead of it.
        assert_eq!(run("\x1b[7m%\x1b[27m \x1b[7mls\x1b[27m", "ls"), (true, "%".into()));
        assert_eq!(run("\x1b[7mstatus\x1b[27m", "ls"), (false, "status".into()));
        assert_eq!(run("\x1b[7mxls\x1b[27m", "yls"), (false, "xls".into()));
        // The shell already redrew the line.
        assert_eq!(run("\x1b[7mbar\x1b[27m\r\n$ ls", "ls"), (false, "bar".into()));
    }
}
