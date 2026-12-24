//! The terminal view: draws a snapshot of the emulator each frame and turns
//! keyboard and mouse input into bytes for the remote shell.

use std::cell::Cell as StdCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use alacritty_terminal::grid::{Dimensions as _, Scroll};
use alacritty_terminal::index::{Boundary, Direction, Line, Point as TPoint, Side};
use alacritty_terminal::term::search::{Match, RegexSearch};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input as TextInput, InputEvent, InputState};
use gpui_kit::*;
use tokio::sync::mpsc;

use crate::ssh::Input;
use crate::terminal::keys::{self, Mods};
use crate::terminal::links::{self, Link};
use crate::terminal::snapshot::{self, CursorStyle as CurStyle, F_BOLD, F_ITALIC, F_STRIKE, F_UNDERLINE, Frame};
use crate::terminal::{Size, Terminal, pasted};
use crate::ui::tokens::{self as t, hsla};
use crate::ui::{button, Dismiss, FindInTerminal};

#[derive(Clone, Copy, Default)]
struct Layout {
    origin: Point<Pixels>,
    cell_w: Pixels,
    cell_h: Pixels,
    cols: usize,
    rows: usize,
    display_offset: usize,
}

pub struct TerminalView {
    terminal: Terminal,
    input: mpsc::UnboundedSender<Input>,
    pub focus: FocusHandle,
    layout: Rc<StdCell<Layout>>,
    selecting: bool,
    mouse_reporting: bool,
    scroll_accum: f32,
    pending_paste: Option<String>,
    /// The text just pasted, until the next key: the shell may be showing it
    /// highlighted.
    last_paste: Option<String>,
    /// The pointer, while it is over the terminal, and whether Ctrl is held:
    /// together they pick the link to underline.
    mouse: Option<Point<Pixels>>,
    ctrl: bool,
    /// The link Ctrl was pressed on; it opens when the button is let go there.
    pressed_link: Option<Link>,
    /// A link whose text hides its address, waiting for a yes.
    pending_link: Option<String>,
    /// False once the session has ended; input is then ignored.
    pub live: bool,
    search: Option<SearchBar>,
    _wakeups: Task<()>,
}

/// The scrollback search bar. The current match is shown as the selection,
/// so Ctrl+Shift+C copies it.
struct SearchBar {
    input: Entity<InputState>,
    regex: Option<RegexSearch>,
    current: Option<Match>,
    no_match: bool,
    _sub: Subscription,
}

/// Escapes regex syntax so the search matches the typed text literally.
pub fn escape_regex(q: &str) -> String {
    let mut out = String::with_capacity(q.len());
    for ch in q.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub enum TerminalEvent {
    /// Size in cells changed (already applied to the emulator).
    Resized(usize, usize),
    /// The shell reported a new folder (OSC 7).
    Cwd(String),
}

impl EventEmitter<TerminalEvent> for TerminalView {}

fn term_font(weight: FontWeight, style: FontStyle) -> Font {
    Font {
        family: t::MONO_FONT.into(),
        features: FontFeatures::default(),
        fallbacks: Some(FontFallbacks::from_fonts(vec![
            "Segoe UI Emoji".into(),
            "Segoe UI Symbol".into(),
            "Consolas".into(),
        ])),
        weight,
        style,
    }
}

impl TerminalView {
    pub fn new(terminal: Terminal, input: mpsc::UnboundedSender<Input>, cx: &mut Context<Self>) -> Self {
        let wake = terminal.wake.clone();
        // Redraw when the parser reports new output, at most about once per frame.
        let wakeups = cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            loop {
                wake.notified().await;
                let r = this.update(cx, |v, cx| {
                    if v.terminal.shared.cwd_changed.swap(false, std::sync::atomic::Ordering::AcqRel) {
                        if let Some(dir) = v.terminal.shared.cwd.lock().unwrap().clone() {
                            cx.emit(TerminalEvent::Cwd(dir));
                        }
                    }
                    if let Some(text) = v.terminal.shared.copy.lock().unwrap().take() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    cx.notify()
                });
                if r.is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(7)).await;
            }
        });
        Self {
            terminal,
            input,
            focus: cx.focus_handle(),
            layout: Rc::new(StdCell::new(Layout::default())),
            selecting: false,
            mouse_reporting: false,
            scroll_accum: 0.,
            pending_paste: None,
            last_paste: None,
            mouse: None,
            ctrl: false,
            pressed_link: None,
            pending_link: None,
            live: true,
            search: None,
            _wakeups: wakeups,
        }
    }

    /// The visible screen as text, for tests.
    #[cfg(test)]
    pub fn screen_text(&self) -> String {
        let term = self.terminal.term.lock();
        let end = TPoint::new(Line(term.screen_lines() as i32 - 1), term.last_column());
        term.bounds_to_string(TPoint::new(Line(0), alacritty_terminal::index::Column(0)), end)
    }

    fn mode(&self) -> TermMode {
        *self.terminal.term.lock().mode()
    }

    fn send(&self, bytes: Vec<u8>) {
        if self.live {
            let _ = self.input.send(Input::Bytes(bytes));
        }
    }

    fn scroll_to_bottom(&self) {
        let mut term = self.terminal.term.lock();
        if term.grid().display_offset() != 0 {
            term.scroll_display(Scroll::Bottom);
            self.terminal.dirty.store(true, Ordering::Release);
        }
    }

    /// Copies the selected text. False when nothing is selected.
    fn copy(&self, cx: &mut Context<Self>) -> bool {
        let text = self.terminal.term.lock().selection_to_string();
        let Some(text) = text.filter(|s| !s.is_empty()) else { return false };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    /// Pastes the clipboard's text. False when it holds none.
    fn paste(&mut self, cx: &mut Context<Self>) -> bool {
        let text = cx.read_from_clipboard().and_then(|c| c.text());
        let Some(text) = text.filter(|t| !t.is_empty()) else { return false };
        let mode = self.mode();
        let multiline = text.trim_end_matches(['\r', '\n']).contains('\n');
        if multiline && !mode.contains(TermMode::BRACKETED_PASTE) {
            // Each line would run as a command: ask first.
            self.pending_paste = Some(text);
            cx.notify();
            return true;
        }
        self.scroll_to_bottom();
        self.send(keys::paste(&text, mode));
        self.last_paste = Some(text);
        true
    }

    // ---- Links ----

    fn link_at(&self, pos: Point<Pixels>) -> Option<Link> {
        let (col, row, _) = self.cell_at(pos)?;
        let term = self.terminal.term.lock();
        links::at(&*term, snapshot::grid_point(term.grid().display_offset(), col, row))
    }

    /// Notes where the pointer is and whether Ctrl is held.
    fn track_link(&mut self, mouse: Option<Point<Pixels>>, ctrl: bool, cx: &mut Context<Self>) {
        let cell = |v: &Self, p: Option<Point<Pixels>>| p.and_then(|p| v.cell_at(p)).map(|(c, r, _)| (c, r));
        let changed = ctrl != self.ctrl || (ctrl && cell(self, mouse) != cell(self, self.mouse));
        self.mouse = mouse;
        self.ctrl = ctrl;
        if changed {
            cx.notify();
        }
    }

    /// Opens an address the screen shows; asks first when it was hidden.
    fn open_link(&mut self, link: Link, cx: &mut Context<Self>) {
        if link.hidden {
            self.pending_link = Some(link.url);
            cx.notify();
        } else {
            cx.open_url(&link.url);
        }
    }

    fn answer_link(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(url) = self.pending_link.take().filter(|_| open) {
            cx.open_url(&url);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    // ---- Scrollback search ----

    fn open_search(&mut self, _: &FindInTerminal, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bar) = &self.search {
            bar.input.update(cx, |s, cx| s.focus(window, cx));
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search scrollback"));
        let sub = cx.subscribe_in(&input, window, |this, st, ev: &InputEvent, _, cx| match ev {
            InputEvent::Change => {
                let q = st.read(cx).value().to_string();
                this.set_query(&q, cx);
            }
            InputEvent::PressEnter { shift, .. } => {
                this.step(if *shift { Direction::Right } else { Direction::Left }, cx);
            }
            _ => {}
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        self.search = Some(SearchBar { input, regex: None, current: None, no_match: false, _sub: sub });
        cx.notify();
    }

    fn close_search(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// New query text: search again from the bottom, towards older lines.
    fn set_query(&mut self, q: &str, cx: &mut Context<Self>) {
        let Some(bar) = self.search.as_mut() else { return };
        bar.current = None;
        bar.regex = if q.is_empty() { None } else { RegexSearch::new(&escape_regex(q)).ok() };
        if bar.regex.is_none() {
            bar.no_match = false;
            self.terminal.term.lock().selection = None;
            self.terminal.dirty.store(true, Ordering::Release);
            cx.notify();
            return;
        }
        let origin = {
            let term = self.terminal.term.lock();
            TPoint::new(Line(term.screen_lines() as i32 - 1), term.last_column())
        };
        self.find_from(origin, Direction::Left, cx);
    }

    /// Enter goes to the next older match, Shift+Enter to the next newer one.
    fn step(&mut self, dir: Direction, cx: &mut Context<Self>) {
        let Some(cur) = self.search.as_ref().and_then(|b| b.current.clone()) else { return };
        let origin = {
            let term = self.terminal.term.lock();
            match dir {
                Direction::Left => cur.start().sub(&*term, Boundary::None, 1),
                Direction::Right => cur.end().add(&*term, Boundary::None, 1),
            }
        };
        self.find_from(origin, dir, cx);
    }

    fn find_from(&mut self, origin: TPoint, dir: Direction, cx: &mut Context<Self>) {
        let Self { search, terminal, .. } = self;
        let Some(bar) = search.as_mut() else { return };
        let Some(regex) = bar.regex.as_mut() else { return };
        let side = if dir == Direction::Left { Side::Left } else { Side::Right };
        let mut term = terminal.term.lock();
        let found = term.search_next(regex, origin, dir, side, None);
        match &found {
            Some(m) => {
                let mut sel = Selection::new(SelectionType::Simple, *m.start(), Side::Left);
                sel.update(*m.end(), Side::Right);
                term.selection = Some(sel);
                term.scroll_to_point(*m.start());
            }
            None => term.selection = None,
        }
        drop(term);
        terminal.dirty.store(true, Ordering::Release);
        bar.no_match = found.is_none();
        bar.current = found;
        cx.notify();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keys typed into the search bar (a child of this view) are not for the shell.
        if !self.focus.is_focused(window) {
            return;
        }
        let ks = &ev.keystroke;
        let m = ks.modifiers;

        if let Some(text) = self.pending_paste.take() {
            match ks.key.as_str() {
                "enter" => {
                    let mode = self.mode();
                    self.send(keys::paste(&text, mode));
                    self.last_paste = Some(text);
                }
                "escape" => {}
                _ => self.pending_paste = Some(text),
            }
            cx.notify();
            cx.stop_propagation();
            return;
        }

        if self.pending_link.is_some() {
            match ks.key.as_str() {
                "enter" => self.answer_link(true, window, cx),
                "escape" => self.answer_link(false, window, cx),
                _ => {}
            }
            cx.stop_propagation();
            return;
        }

        // Cmd+C and Cmd+V on a Mac.
        if cfg!(target_os = "macos") && m.platform && !m.control && !m.alt && !m.shift {
            match ks.key.as_str() {
                "c" => _ = self.copy(cx),
                "v" => _ = self.paste(cx),
                _ => return,
            }
            cx.stop_propagation();
            return;
        }

        // App shortcuts use Ctrl+Shift; plain Ctrl goes to the shell, except
        // Ctrl+C with a selection and Ctrl+V with text to paste.
        if m.control && !m.shift && !m.alt && ks.key == "c" && self.copy(cx) {
            // Clear the selection, so the next Ctrl+C interrupts.
            self.terminal.term.lock().selection = None;
            self.terminal.dirty.store(true, Ordering::Release);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if m.control && !m.shift && !m.alt && ks.key == "v" && self.paste(cx) {
            cx.stop_propagation();
            return;
        }
        if m.control && m.shift && !m.alt {
            match ks.key.as_str() {
                "c" => {
                    self.copy(cx);
                    cx.stop_propagation();
                    return;
                }
                "v" => {
                    self.paste(cx);
                    cx.stop_propagation();
                    return;
                }
                // Other Ctrl+Shift shortcuts belong to the window.
                "p" | "n" | "r" | "t" | "w" | "e" | "f" | "tab" => return,
                _ => {}
            }
        }
        if m.shift && !m.control && !m.alt {
            let mut term = self.terminal.term.lock();
            let page = (term.screen_lines() as i32 - 1).max(1);
            let scroll = match ks.key.as_str() {
                "pageup" => Some(Scroll::Delta(page)),
                "pagedown" => Some(Scroll::Delta(-page)),
                _ => None,
            };
            if let Some(s) = scroll {
                if !term.mode().contains(TermMode::ALT_SCREEN) {
                    term.scroll_display(s);
                    drop(term);
                    self.terminal.dirty.store(true, Ordering::Release);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
            }
        }
        if m.platform {
            return;
        }

        let mods = Mods { ctrl: m.control, alt: m.alt, shift: m.shift };
        let mode = self.mode();
        if let Some(bytes) = keys::encode(&ks.key, ks.key_char.as_deref(), mods, mode) {
            self.scroll_to_bottom();
            {
                // Typing clears a selection, as in most terminals.
                let mut term = self.terminal.term.lock();
                if term.selection.is_some() {
                    term.selection = None;
                    self.terminal.dirty.store(true, Ordering::Release);
                }
                // Ctrl+C: the shell leaves the paste highlighted, so undo that.
                if let Some(text) = self.last_paste.take()
                    && bytes == [0x03]
                    && pasted::unhighlight(&mut term, &text)
                {
                    self.terminal.dirty.store(true, Ordering::Release);
                    cx.notify();
                }
            }
            self.send(bytes);
            cx.stop_propagation();
        }
    }

    fn cell_at(&self, pos: Point<Pixels>) -> Option<(usize, usize, Side)> {
        let l = self.layout.get();
        if l.cols == 0 || l.cell_w <= px(0.) {
            return None;
        }
        let x = (pos.x - l.origin.x).as_f32().max(0.);
        let y = (pos.y - l.origin.y).as_f32().max(0.);
        let cw = l.cell_w.as_f32();
        let col = ((x / cw) as usize).min(l.cols - 1);
        let row = ((y / l.cell_h.as_f32()) as usize).min(l.rows.saturating_sub(1));
        let side = if x - col as f32 * cw > cw / 2. { Side::Right } else { Side::Left };
        Some((col, row, side))
    }

    fn mods(m: &Modifiers) -> Mods {
        Mods { ctrl: m.control, alt: m.alt, shift: m.shift }
    }

    fn mouse_mode(&self, shift: bool) -> Option<TermMode> {
        let mode = self.mode();
        (mode.intersects(TermMode::MOUSE_MODE) && !shift).then_some(mode)
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        let Some((col, row, side)) = self.cell_at(ev.position) else { return };
        let button = match ev.button {
            MouseButton::Left => keys::MouseButton::Left,
            MouseButton::Middle => keys::MouseButton::Middle,
            MouseButton::Right => keys::MouseButton::Right,
            _ => return,
        };
        // Ctrl+click on a link is for the browser, even when a program on the
        // server handles the mouse.
        self.pressed_link = None;
        if button == keys::MouseButton::Left && ev.modifiers.control {
            self.pressed_link = self.link_at(ev.position);
            if self.pressed_link.is_some() {
                return;
            }
        }
        if let Some(mode) = self.mouse_mode(ev.modifiers.shift) {
            if let Some(b) = keys::mouse_report(button, true, false, col, row, Self::mods(&ev.modifiers), mode) {
                self.mouse_reporting = true;
                self.send(b);
            }
            return;
        }
        if button == keys::MouseButton::Left {
            let offset = self.layout.get().display_offset;
            let point = snapshot::grid_point(offset, col, row);
            let ty = if ev.click_count >= 3 {
                SelectionType::Lines
            } else if ev.click_count == 2 {
                SelectionType::Semantic
            } else {
                SelectionType::Simple
            };
            self.terminal.term.lock().selection = Some(Selection::new(ty, point, side));
            self.selecting = true;
            self.terminal.dirty.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.track_link(Some(ev.position), ev.modifiers.control, cx);
        if self.pressed_link.is_some() {
            return;
        }
        let Some((col, row, side)) = self.cell_at(ev.position) else { return };
        if self.mouse_reporting {
            let mode = self.mode();
            if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) && ev.pressed_button.is_some() {
                let button = match ev.pressed_button {
                    Some(MouseButton::Middle) => keys::MouseButton::Middle,
                    Some(MouseButton::Right) => keys::MouseButton::Right,
                    _ => keys::MouseButton::Left,
                };
                if let Some(b) = keys::mouse_report(button, true, true, col, row, Self::mods(&ev.modifiers), mode) {
                    self.send(b);
                }
            }
            return;
        }
        if self.selecting && ev.pressed_button == Some(MouseButton::Left) {
            let offset = self.layout.get().display_offset;
            let point = snapshot::grid_point(offset, col, row);
            if let Some(sel) = self.terminal.term.lock().selection.as_mut() {
                sel.update(point, side);
            }
            self.terminal.dirty.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if ev.button == MouseButton::Left {
            if let Some(link) = self.pressed_link.take() {
                if self.link_at(ev.position).is_some_and(|l| l.url == link.url) {
                    self.open_link(link, cx);
                }
                return;
            }
        }
        if self.mouse_reporting {
            self.mouse_reporting = false;
            if let Some((col, row, _)) = self.cell_at(ev.position) {
                let mode = self.mode();
                let button = match ev.button {
                    MouseButton::Middle => keys::MouseButton::Middle,
                    MouseButton::Right => keys::MouseButton::Right,
                    _ => keys::MouseButton::Left,
                };
                if let Some(b) = keys::mouse_report(button, false, false, col, row, Self::mods(&ev.modifiers), mode) {
                    self.send(b);
                }
            }
            return;
        }
        if self.selecting {
            self.selecting = false;
            // A click without a drag leaves an empty selection: clear it.
            let mut term = self.terminal.term.lock();
            if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
                term.selection = None;
            }
            drop(term);
            self.terminal.dirty.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let l = self.layout.get();
        let lines = match ev.delta {
            ScrollDelta::Lines(p) => p.y * 3.,
            ScrollDelta::Pixels(p) => p.y.as_f32() / l.cell_h.as_f32().max(1.),
        };
        self.scroll_accum += lines;
        let whole = self.scroll_accum.trunc() as i32;
        if whole == 0 {
            return;
        }
        self.scroll_accum -= whole as f32;
        let mode = self.mode();
        let up = whole > 0;
        let n = whole.unsigned_abs() as usize;

        if mode.intersects(TermMode::MOUSE_MODE) && !ev.modifiers.shift {
            if let Some((col, row, _)) = self.cell_at(ev.position) {
                let b = if up { keys::MouseButton::WheelUp } else { keys::MouseButton::WheelDown };
                for _ in 0..n {
                    if let Some(bytes) = keys::mouse_report(b, true, false, col, row, Self::mods(&ev.modifiers), mode) {
                        self.send(bytes);
                    }
                }
            }
        } else if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            // Full-screen apps without mouse support (less, man): send arrows.
            let arrow: &[u8] = match (up, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            self.send(arrow.repeat(n));
        } else {
            self.terminal.term.lock().scroll_display(Scroll::Delta(whole));
            self.terminal.dirty.store(true, Ordering::Release);
            cx.notify();
        }
    }
}

struct Prepared {
    frame: Frame,
    cell_w: Pixels,
    cell_h: Pixels,
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let terminal = self.terminal.clone();
        let input = self.input.clone();
        let layout = self.layout.clone();
        let focused = self.focus.is_focused(window);
        let live = self.live;
        let entity = cx.entity().downgrade();
        let link = self.mouse.filter(|_| self.ctrl).and_then(|p| self.link_at(p));
        let over_link = link.is_some();

        let surface = canvas(
            move |bounds, window, cx| {
                let font = term_font(FontWeight::NORMAL, FontStyle::Normal);
                let ts = window.text_system();
                let font_id = ts.resolve_font(&font);
                let cell_w = ts
                    .advance(font_id, t::TERM_FONT_SIZE, 'm')
                    .map(|s| s.width)
                    .unwrap_or(px(8.));
                let cell_h = (t::TERM_FONT_SIZE * t::TERM_LINE_HEIGHT).round();
                let cols = ((bounds.size.width / cell_w).floor() as usize).max(2);
                let rows = ((bounds.size.height / cell_h).floor() as usize).max(2);

                let prev = layout.get();
                if prev.cols != cols || prev.rows != rows {
                    let size = Size {
                        cols,
                        rows,
                        cell_w: cell_w.as_f32() as u16,
                        cell_h: cell_h.as_f32() as u16,
                    };
                    terminal.resize(size);
                    let _ = input.send(Input::Resize {
                        cols: cols as u32,
                        rows: rows as u32,
                        px_w: (cols as f32 * cell_w.as_f32()) as u32,
                        px_h: (rows as f32 * cell_h.as_f32()) as u32,
                    });
                    if let Some(e) = entity.upgrade() {
                        cx.defer(move |cx| e.update(cx, |_, cx| cx.emit(TerminalEvent::Resized(cols, rows))));
                    }
                }
                let mut frame = {
                    let term = terminal.term.lock();
                    snapshot::take(&*term)
                };
                if let Some(link) = &link {
                    frame.underline(link.start, link.end);
                }
                terminal.dirty.store(false, Ordering::Release);
                layout.set(Layout {
                    origin: bounds.origin,
                    cell_w,
                    cell_h,
                    cols,
                    rows,
                    display_offset: frame.display_offset,
                });
                Prepared { frame, cell_w, cell_h }
            },
            move |bounds, p, window, cx| {
                paint_frame(bounds, &p, focused && live, window, cx);
            },
        )
        .size_full();

        let mut root = div()
            .id("terminal")
            .test_support()
            .track_focus(&self.focus)
            .key_context("Terminal")
            .size_full()
            .relative()
            .bg(t::c(t::TERM_BG))
            .p(t::TERM_PADDING)
            .cursor(if over_link { CursorStyle::PointingHand } else { CursorStyle::IBeam })
            .on_modifiers_changed(cx.listener(|v, ev: &ModifiersChangedEvent, _, cx| {
                v.track_link(v.mouse, ev.modifiers.control, cx);
            }))
            .on_hover(cx.listener(|v, over: &bool, _, cx| {
                if !over {
                    v.track_link(None, false, cx);
                }
            }))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(Self::open_search))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(surface);

        if let Some(bar) = &self.search {
            let status = if bar.no_match { "No matches" } else { "" };
            root = root.child(
                div()
                    .id("term-search-bar")
                    .key_context("TerminalSearch")
                    .on_action(cx.listener(Self::close_search))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .cursor(CursorStyle::Arrow)
                    .absolute()
                    .top(t::SP_3)
                    .right(t::SP_4)
                    .flex()
                    .items_center()
                    .gap(t::SP_3)
                    .p(t::SP_2)
                    .rounded(t::RADIUS)
                    .bg(t::c(t::BG_ELEVATED))
                    .text_size(t::TEXT_XS)
                    .child(div().w(px(240.)).child(TextInput::new(&bar.input).id("term-search").small()))
                    .child(div().w(px(70.)).text_color(t::c(t::BAD)).child(status))
                    .child(div().text_color(t::c(t::TEXT_FAINT)).child("Enter older · Shift+Enter newer · Esc")),
            );
        }

        if let Some(text) = &self.pending_paste {
            let lines = text.trim_end_matches(['\r', '\n']).lines().count();
            root = root.child(
                div()
                    .absolute()
                    .bottom(t::SP_4)
                    .left(t::SP_4)
                    .right(t::SP_4)
                    .flex()
                    .justify_between()
                    .items_center()
                    .px(t::SP_4)
                    .py(t::SP_3)
                    .rounded(t::RADIUS)
                    .bg(t::c(t::BG_ELEVATED))
                    .text_size(t::TEXT_SM)
                    .text_color(t::c(t::TEXT))
                    .child(format!("Paste {lines} lines? Each line will run as a command."))
                    .child(
                        div()
                            .text_color(t::c(t::TEXT_MUTED))
                            .child("Enter to paste · Esc to cancel"),
                    ),
            );
        }

        if let Some(url) = &self.pending_link {
            root = root.child(
                div()
                    .id("link-bar")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .cursor(CursorStyle::Arrow)
                    .absolute()
                    .bottom(t::SP_4)
                    .left(t::SP_4)
                    .right(t::SP_4)
                    .flex()
                    .justify_between()
                    .items_center()
                    .gap(t::SP_4)
                    .px(t::SP_4)
                    .py(t::SP_3)
                    .rounded(t::RADIUS)
                    .bg(t::c(t::BG_ELEVATED))
                    .text_size(t::TEXT_SM)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_color(t::c(t::TEXT_MUTED)).child("This link goes to:"))
                            .child(div().truncate().text_color(t::c(t::TEXT)).child(url.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .gap(t::SP_2)
                            .child(
                                button("link-cancel")
                                    .ghost()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|v, _, window, cx| v.answer_link(false, window, cx))),
                            )
                            .child(
                                button("link-open")
                                    .primary()
                                    .small()
                                    .label("Open")
                                    .on_click(cx.listener(|v, _, window, cx| v.answer_link(true, window, cx))),
                            ),
                    ),
            );
        }
        root
    }
}

fn paint_frame(bounds: Bounds<Pixels>, p: &Prepared, focused: bool, window: &mut Window, cx: &mut App) {
    let Prepared { frame, cell_w, cell_h } = p;
    let (cw, ch) = (*cell_w, *cell_h);
    let origin = bounds.origin;
    let font_size = t::TERM_FONT_SIZE;

    let cell_bounds = |col: usize, row: usize, cols: usize| -> Bounds<Pixels> {
        Bounds::new(
            point(origin.x + cw * col as f32, origin.y + ch * row as f32),
            size(cw * cols as f32, ch),
        )
    };

    // Backgrounds first, then the cursor block, then text on top.
    let mut rows = Vec::with_capacity(frame.rows);
    for r in 0..frame.rows {
        let (bgs, segs) = snapshot::layout_row(frame.row(r));
        for bg in &bgs {
            window.paint_quad(fill(cell_bounds(bg.col, r, bg.len), hsla(bg.color)));
        }
        rows.push(segs);
    }

    let cursor = frame.cursor;
    if let Some(c) = cursor {
        let color = hsla(t::TERM_CURSOR);
        let cell = frame.row(c.row)[c.col];
        let wide = if cell.flags & snapshot::F_WIDE != 0 { 2 } else { 1 };
        let b = cell_bounds(c.col, c.row, wide);
        match (c.style, focused) {
            (CurStyle::Block, true) => window.paint_quad(fill(b, color)),
            (CurStyle::Beam, _) => window.paint_quad(fill(Bounds::new(b.origin, size(px(2.), ch)), color)),
            (CurStyle::Underline, _) => window.paint_quad(fill(
                Bounds::new(point(b.origin.x, b.origin.y + ch - px(2.)), size(b.size.width, px(2.))),
                color,
            )),
            (CurStyle::Block, false) => window.paint_quad(outline(b, color, BorderStyle::Solid)),
        }
    }

    for (r, segs) in rows.iter().enumerate() {
        for seg in segs {
            let fg = seg.fg;
            // Text under a focused block cursor is drawn in the background colour.
            let under_cursor = cursor.is_some_and(|c| {
                focused && c.style == CurStyle::Block && c.row == r && c.col >= seg.col && c.col < seg.col + seg.cells
            });
            let weight = if seg.flags & F_BOLD != 0 { FontWeight::BOLD } else { FontWeight::NORMAL };
            let style = if seg.flags & F_ITALIC != 0 { FontStyle::Italic } else { FontStyle::Normal };
            let font = term_font(weight, style);
            let underline = (seg.flags & F_UNDERLINE != 0).then(|| UnderlineStyle {
                thickness: px(1.),
                color: Some(hsla(fg)),
                wavy: false,
            });
            let strikethrough = (seg.flags & F_STRIKE != 0).then(|| StrikethroughStyle {
                thickness: px(1.),
                color: Some(hsla(fg)),
            });
            let force = if seg.cells == 2 && seg.text.chars().count() == 1 { None } else { Some(cw) };
            let run = |len: usize, color: u32| TextRun {
                len,
                font: font.clone(),
                color: hsla(color),
                background_color: None,
                underline: underline.clone(),
                strikethrough: strikethrough.clone(),
            };
            let runs: Vec<TextRun> = match cursor {
                Some(c) if under_cursor => {
                    // Split the run so only the cursor cell changes colour.
                    let idx = if seg.cells == 2 { 0 } else { c.col - seg.col };
                    let mut v: Vec<TextRun> = Vec::with_capacity(3);
                    for (i, chr) in seg.text.chars().enumerate() {
                        let color = if i == idx { t::TERM_BG } else { fg };
                        match v.last_mut() {
                            Some(last) if last.color == hsla(color) => last.len += chr.len_utf8(),
                            _ => v.push(run(chr.len_utf8(), color)),
                        }
                    }
                    v
                }
                _ => vec![run(seg.text.len(), fg)],
            };
            let line = window
                .text_system()
                .shape_line(seg.text.clone().into(), font_size, &runs, force);
            let o = point(origin.x + cw * seg.col as f32, origin.y + ch * r as f32);
            let _ = line.paint(o, ch, TextAlign::Left, None, window, cx);
        }
    }
}
