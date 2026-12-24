//! Keyboard and mouse encoding for an xterm-compatible remote.

use alacritty_terminal::term::TermMode;

#[derive(Clone, Copy, Default, Debug)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Mods {
    /// xterm modifier parameter: 1 + shift + 2*alt + 4*ctrl.
    fn param(self) -> u8 {
        1 + self.shift as u8 + 2 * self.alt as u8 + 4 * self.ctrl as u8
    }
    fn any(self) -> bool {
        self.ctrl || self.alt || self.shift
    }
}

/// Encode one key press. `key` is GPUI's key name, `key_char` the produced text.
pub fn encode(key: &str, key_char: Option<&str>, m: Mods, mode: TermMode) -> Option<Vec<u8>> {
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let csi_mod = |final_: char, m: Mods| -> Vec<u8> {
        if m.any() {
            format!("\x1b[1;{}{}", m.param(), final_).into_bytes()
        } else if app_cursor {
            format!("\x1bO{final_}").into_bytes()
        } else {
            format!("\x1b[{final_}").into_bytes()
        }
    };
    let tilde = |n: u8, m: Mods| -> Vec<u8> {
        if m.any() {
            format!("\x1b[{n};{}~", m.param()).into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };
    let alt_prefix = |mut b: Vec<u8>| -> Vec<u8> {
        if m.alt {
            b.insert(0, 0x1b);
        }
        b
    };

    let bytes = match key {
        "enter" => alt_prefix(vec![b'\r']),
        "backspace" => {
            if m.ctrl {
                alt_prefix(vec![0x08])
            } else {
                alt_prefix(vec![0x7f])
            }
        }
        "tab" => {
            if m.shift {
                b"\x1b[Z".to_vec()
            } else {
                alt_prefix(vec![b'\t'])
            }
        }
        "escape" => alt_prefix(vec![0x1b]),
        "up" => csi_mod('A', m),
        "down" => csi_mod('B', m),
        "right" => csi_mod('C', m),
        "left" => csi_mod('D', m),
        "home" => csi_mod('H', m),
        "end" => csi_mod('F', m),
        "insert" => tilde(2, m),
        "delete" => tilde(3, m),
        "pageup" => tilde(5, m),
        "pagedown" => tilde(6, m),
        "f1" | "f2" | "f3" | "f4" => {
            let f = (b'P' + (key.as_bytes()[1] - b'1')) as char;
            if m.any() {
                format!("\x1b[1;{}{f}", m.param()).into_bytes()
            } else {
                format!("\x1bO{f}").into_bytes()
            }
        }
        "f5" => tilde(15, m),
        "f6" => tilde(17, m),
        "f7" => tilde(18, m),
        "f8" => tilde(19, m),
        "f9" => tilde(20, m),
        "f10" => tilde(21, m),
        "f11" => tilde(23, m),
        "f12" => tilde(24, m),
        _ => {
            if m.ctrl {
                // Ctrl+letter and the classic control punctuation.
                let k = key.chars().next()?;
                if key.chars().count() != 1 {
                    return None;
                }
                let b = match k.to_ascii_lowercase() {
                    c @ 'a'..='z' => (c as u8) - b'a' + 1,
                    '@' | '2' | ' ' => 0,
                    '[' | '3' => 0x1b,
                    '\\' | '4' => 0x1c,
                    ']' | '5' => 0x1d,
                    '^' | '6' => 0x1e,
                    '_' | '-' | '7' => 0x1f,
                    '/' => 0x1f,
                    '8' => 0x7f,
                    _ => return None,
                };
                alt_prefix(vec![b])
            } else if key == "space" {
                alt_prefix(vec![b' '])
            } else {
                let text = key_char?;
                if text.is_empty() {
                    return None;
                }
                alt_prefix(text.as_bytes().to_vec())
            }
        }
    };
    Some(bytes)
}

/// Text for a paste, wrapped when the remote enabled bracketed paste. Line
/// endings become carriage returns, as a typed Enter would send.
pub fn paste(text: &str, mode: TermMode) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        // Strip any embedded end marker so pasted text cannot break out.
        let clean = normalized.replace("\x1b[201~", "");
        format!("\x1b[200~{clean}\x1b[201~").into_bytes()
    } else {
        normalized.into_bytes()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

/// SGR (1006) or legacy X10 mouse report. `col`/`row` are 0-based.
pub fn mouse_report(button: MouseButton, pressed: bool, motion: bool, col: usize, row: usize, m: Mods, mode: TermMode) -> Option<Vec<u8>> {
    let mut code: u32 = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
    };
    if motion {
        code += 32;
    }
    if m.shift { code += 4; }
    if m.alt { code += 8; }
    if m.ctrl { code += 16; }
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if pressed { 'M' } else { 'm' };
        Some(format!("\x1b[<{code};{};{}{end}", col + 1, row + 1).into_bytes())
    } else {
        let code = if pressed { code } else { 3 };
        let (x, y) = (col + 1 + 32, row + 1 + 32);
        if x > 255 || y > 255 {
            return None;
        }
        Some(vec![0x1b, b'[', b'M', (code + 32) as u8, x as u8, y as u8])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basics() {
        let n = TermMode::empty();
        let none = Mods::default();
        let ctrl = Mods { ctrl: true, ..Default::default() };
        assert_eq!(encode("a", Some("a"), none, n).unwrap(), b"a");
        assert_eq!(encode("c", Some("c"), ctrl, n).unwrap(), vec![3]);
        assert_eq!(encode("enter", None, none, n).unwrap(), b"\r");
        assert_eq!(encode("backspace", None, none, n).unwrap(), vec![0x7f]);
        assert_eq!(encode("up", None, none, n).unwrap(), b"\x1b[A");
        assert_eq!(encode("up", None, none, TermMode::APP_CURSOR).unwrap(), b"\x1bOA");
        assert_eq!(encode("right", None, ctrl, n).unwrap(), b"\x1b[1;5C");
        assert_eq!(encode("f5", None, none, n).unwrap(), b"\x1b[15~");
        assert_eq!(encode("f1", None, none, n).unwrap(), b"\x1bOP");
        let alt = Mods { alt: true, ..Default::default() };
        assert_eq!(encode("b", Some("b"), alt, n).unwrap(), b"\x1bb");
    }

    #[test]
    fn bracketed_paste_is_wrapped_and_sanitised() {
        let p = paste("a\nb\x1b[201~", TermMode::BRACKETED_PASTE);
        assert_eq!(p, b"\x1b[200~a\rb\x1b[201~");
        assert_eq!(paste("x\r\ny", TermMode::empty()), b"x\ry");
    }

    #[test]
    fn sgr_mouse() {
        let r = mouse_report(MouseButton::Left, true, false, 4, 9, Mods::default(), TermMode::SGR_MOUSE).unwrap();
        assert_eq!(r, b"\x1b[<0;5;10M");
    }
}
