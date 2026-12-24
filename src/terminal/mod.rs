//! Terminal emulator state. Parsing happens on a dedicated worker thread; the UI
//! only takes a short snapshot of the visible rows, at most once per frame.

pub mod keys;
pub mod links;
pub mod pasted;
pub mod snapshot;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::term::ClipboardType;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Osc52, Term};
use alacritty_terminal::vte::ansi::Processor;
use tokio::sync::{Notify, mpsc};

use crate::ssh::Input;

pub const SCROLLBACK: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub cols: usize,
    pub rows: usize,
    pub cell_w: u16,
    pub cell_h: u16,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Receives events the emulator raises while parsing.
#[derive(Clone)]
pub struct EventProxy {
    input: mpsc::UnboundedSender<Input>,
    shared: Arc<Shared>,
}

#[derive(Default)]
pub struct Shared {
    pub title: Mutex<Option<String>>,
    pub size: Mutex<Option<Size>>,
    pub bell: AtomicBool,
    /// The shell's folder, from its last OSC 7 report.
    pub cwd: Mutex<Option<String>>,
    pub cwd_changed: AtomicBool,
    /// Text a program asked to put on the clipboard (OSC 52), not yet copied.
    pub copy: Mutex<Option<String>>,
}

/// The largest OSC 52 copy accepted, in bytes of text.
pub const MAX_COPY: usize = 8 * 1024 * 1024;

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        match event {
            // Replies the server asked for (cursor position, device attributes).
            Event::PtyWrite(s) => {
                let _ = self.input.send(Input::Bytes(s.into_bytes()));
            }
            Event::Title(t) => *self.shared.title.lock().unwrap() = Some(t),
            Event::ResetTitle => *self.shared.title.lock().unwrap() = None,
            Event::TextAreaSizeRequest(fmt) => {
                if let Some(s) = *self.shared.size.lock().unwrap() {
                    let ws = WindowSize {
                        num_lines: s.rows as u16,
                        num_cols: s.cols as u16,
                        cell_width: s.cell_w,
                        cell_height: s.cell_h,
                    };
                    let _ = self.input.send(Input::Bytes(fmt(ws).into_bytes()));
                }
            }
            Event::ColorRequest(index, fmt) => {
                let rgb = snapshot::palette_rgb(index);
                let c = alacritty_terminal::vte::ansi::Rgb {
                    r: (rgb >> 16) as u8,
                    g: (rgb >> 8) as u8,
                    b: rgb as u8,
                };
                let _ = self.input.send(Input::Bytes(fmt(c).into_bytes()));
            }
            Event::Bell => self.shared.bell.store(true, Ordering::Relaxed),
            // Programs that handle the mouse themselves (vim, tmux) copy by sending the text with OSC 52. Writing is allowed;
            // server output is untrusted, so it can never read the clipboard.
            Event::ClipboardStore(ClipboardType::Clipboard, text) if text.len() <= MAX_COPY => {
                *self.shared.copy.lock().unwrap() = Some(text);
            }
            Event::ClipboardLoad(..) | Event::ClipboardStore(..) => {}
            _ => {}
        }
    }
}

pub type SharedTerm = Arc<FairMutex<Term<EventProxy>>>;

/// Everything the UI needs to show one terminal.
#[derive(Clone)]
pub struct Terminal {
    pub term: SharedTerm,
    pub shared: Arc<Shared>,
    /// Set by the parser when the screen changed since the last frame.
    pub dirty: Arc<AtomicBool>,
    /// Woken by the parser after a batch of output.
    pub wake: Arc<Notify>,
}

impl Terminal {
    pub fn new(size: Size, input: mpsc::UnboundedSender<Input>) -> Self {
        let shared = Arc::new(Shared::default());
        *shared.size.lock().unwrap() = Some(size);
        let config = Config {
            scrolling_history: SCROLLBACK,
            osc52: Osc52::OnlyCopy,
            ..Config::default()
        };
        let proxy = EventProxy { input, shared: shared.clone() };
        let term = Term::new(config, &size, proxy);
        Self {
            term: Arc::new(FairMutex::new(term)),
            shared,
            dirty: Arc::new(AtomicBool::new(true)),
            wake: Arc::new(Notify::new()),
        }
    }

    pub fn resize(&self, size: Size) {
        *self.shared.size.lock().unwrap() = Some(size);
        self.term.lock().resize(size);
        self.dirty.store(true, Ordering::Release);
    }

    /// Start the parser thread. It ends when the sender side is dropped.
    pub fn spawn_parser(&self, mut rx: mpsc::Receiver<Vec<u8>>) -> std::thread::JoinHandle<()> {
        let term = self.term.clone();
        let dirty = self.dirty.clone();
        let wake = self.wake.clone();
        let shared = self.shared.clone();
        std::thread::Builder::new()
            .name("term-parser".into())
            .spawn(move || {
                let mut parser: Processor = Processor::new();
                let mut osc7 = crate::files::osc7::Scanner::default();
                let mut watch = |bytes: &[u8]| {
                    if let Some(dir) = osc7.feed(bytes) {
                        *shared.cwd.lock().unwrap() = Some(dir);
                        shared.cwd_changed.store(true, Ordering::Release);
                    }
                };
                while let Some(first) = rx.blocking_recv() {
                    let started = Instant::now();
                    let mut chunk = Some(first);
                    // Parse whatever is queued, but wake the UI at least every 8 ms
                    // so a flood of output still shows progress.
                    while let Some(bytes) = chunk.take() {
                        watch(&bytes);
                        // Lock per chunk so the UI's snapshot never waits long.
                        {
                            let mut t = term.lock();
                            for piece in bytes.chunks(16 * 1024) {
                                parser.advance(&mut *t, piece);
                            }
                        }
                        if started.elapsed() > Duration::from_millis(8) {
                            break;
                        }
                        chunk = rx.try_recv().ok();
                    }
                    if let Some(rest) = chunk {
                        watch(&rest);
                        let mut t = term.lock();
                        parser.advance(&mut *t, &rest);
                    }
                    dirty.store(true, Ordering::Release);
                    wake.notify_one();
                }
                dirty.store(true, Ordering::Release);
                wake.notify_one();
            })
            .expect("spawn parser thread")
    }
}

#[cfg(test)]
mod osc52_tests {
    use super::*;

    fn feed(bytes: &[u8]) -> Arc<Shared> {
        let (tx, _rx) = mpsc::unbounded_channel();
        let t = Terminal::new(Size { cols: 80, rows: 24, cell_w: 8, cell_h: 16 }, tx);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut *t.term.lock(), bytes);
        t.shared
    }

    #[test]
    fn a_program_can_copy() {
        // "hello wörld" in base64, ended by BEL and by ST.
        let s = feed(b"\x1b]52;c;aGVsbG8gd8O2cmxk\x07");
        assert_eq!(s.copy.lock().unwrap().as_deref(), Some("hello w\u{f6}rld"));
        let s = feed(b"\x1b]52;c;aGk=\x1b\\");
        assert_eq!(s.copy.lock().unwrap().as_deref(), Some("hi"));
    }

    #[test]
    fn a_program_cannot_read_the_clipboard() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let t = Terminal::new(Size { cols: 80, rows: 24, cell_w: 8, cell_h: 16 }, tx);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut *t.term.lock(), b"\x1b]52;c;?\x07");
        assert!(rx.try_recv().is_err(), "nothing may be sent back");
        assert!(t.shared.copy.lock().unwrap().is_none());
    }
}
