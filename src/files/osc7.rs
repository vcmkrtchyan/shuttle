//! Picks OSC 7 directory reports (`ESC ] 7 ; file://host/path BEL`) out of
//! the terminal output, so the file pane can follow the shell. The emulator
//! still sees every byte; this only watches.

/// The shell line that makes bash or zsh report its folder at each prompt.
/// It changes the running shell only, never a file on the server. The
/// leading space keeps it out of bash history where `ignorespace` is set.
pub const SETUP: &str = concat!(
    " __sc_osc7(){ printf '\\033]7;file://%s%s\\033\\\\' \"${HOSTNAME:-}\" \"$PWD\"; };",
    " if [ -n \"$ZSH_VERSION\" ]; then precmd_functions+=(__sc_osc7);",
    " else PROMPT_COMMAND=\"__sc_osc7${PROMPT_COMMAND:+;$PROMPT_COMMAND}\"; fi\r"
);

const PREFIX: &[u8] = b"\x1b]7;";
const MAX: usize = 4096;

#[derive(Default)]
pub struct Scanner {
    /// How much of PREFIX has matched so far.
    matched: usize,
    /// Inside a report: its bytes so far.
    body: Option<Vec<u8>>,
    /// The previous byte was ESC inside a report (looking for `ESC \`).
    esc: bool,
}

impl Scanner {
    /// Feeds output; returns the last folder reported in it, if any.
    pub fn feed(&mut self, bytes: &[u8]) -> Option<String> {
        let mut found = None;
        for &b in bytes {
            if let Some(body) = &mut self.body {
                if b == 0x07 || (self.esc && b == b'\\') {
                    if let Some(p) = parse(body) {
                        found = Some(p);
                    }
                    self.body = None;
                    self.esc = false;
                    continue;
                }
                if self.esc {
                    // Another escape sequence began: this report was cut off.
                    self.body = None;
                    self.esc = false;
                } else if b == 0x1b {
                    self.esc = true;
                    continue;
                } else if body.len() < MAX {
                    body.push(b);
                    continue;
                } else {
                    self.body = None;
                    continue;
                }
            }
            if b == PREFIX[self.matched] {
                self.matched += 1;
                if self.matched == PREFIX.len() {
                    self.body = Some(vec![]);
                    self.matched = 0;
                }
            } else {
                self.matched = usize::from(b == PREFIX[0]);
            }
        }
        found
    }
}

/// `file://host/some%20path` → `/some path`.
fn parse(body: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(body).ok()?;
    let rest = s.strip_prefix("file://")?;
    let path = &rest[rest.find('/')?..];
    let decoded = percent_decode(path)?;
    if decoded.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(decoded)
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_reports_with_either_ending() {
        let mut s = Scanner::default();
        assert_eq!(s.feed(b"hi\x1b]7;file://box/home/me\x07$ "), Some("/home/me".into()));
        assert_eq!(s.feed(b"\x1b]7;file://box/var/log\x1b\\"), Some("/var/log".into()));
        assert_eq!(s.feed(b"plain output"), None);
    }

    #[test]
    fn reports_split_across_reads() {
        let mut s = Scanner::default();
        assert_eq!(s.feed(b"\x1b]"), None);
        assert_eq!(s.feed(b"7;file://h/tmp/a"), None);
        assert_eq!(s.feed(b"%20b\x07"), Some("/tmp/a b".into()));
    }

    #[test]
    fn ignores_other_sequences_and_junk() {
        let mut s = Scanner::default();
        assert_eq!(s.feed(b"\x1b]0;title\x07\x1b[31mred"), None);
        assert_eq!(s.feed(b"\x1b]7;http://x/y\x07"), None);
        assert_eq!(s.feed(b"\x1b]7;file://h/a%0ab\x07"), None);
        // A cut-off report does not swallow what follows.
        assert_eq!(s.feed(b"\x1b]7;file://h/x\x1b[0m\x1b]7;file://h/ok\x07"), Some("/ok".into()));
    }
}
