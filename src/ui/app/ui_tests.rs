//! Headless UI tests: real key presses and clicks in an off-screen window.
//! Run with `cargo test --release`.

use super::*;
// `super::*` brings in gpui_kit::test, which would shadow the built-in #[test].
use core::prelude::v1::test;
use crate::ui::terminal_view::TerminalView;
use gpui_kit::TestAppContext;
use std::io::Write as _;
use gpui_kit::base::Root;
use gpui_kit::test::TestWindowExt;

/// A fresh folder standing in for ~/.ssh, so tests never touch the real one.
fn temp_ssh_dir() -> PathBuf {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("shuttle-ui-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Servers listed by (name, host, port, user). Hosts are 127.0.0.1 on closed
/// ports and users are empty, so no test connects anywhere.
fn open_app(cx: &mut TestAppContext, servers: &[(&str, &str, u16, &str)]) -> (WindowHandle<Root>, Entity<AppView>) {
    let mut text = String::new();
    for (name, host, port, user) in servers {
        text = sshconfig::add_host(&text, name, host, *port, user);
    }
    open_app_with_config(cx, &text)
}

fn open_app_with_config(cx: &mut TestAppContext, config: &str) -> (WindowHandle<Root>, Entity<AppView>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::init(cx);
    });
    let dir = temp_ssh_dir();
    std::fs::write(dir.join("config"), config).unwrap();
    let mut view = None;
    let window = cx.open_window(size(px(1200.), px(800.)), |window, cx| {
        let v = cx.new(|cx| AppView::new(dir.join("data.db"), dir.clone(), window, cx));
        view = Some(v.clone());
        Root::new(v, window, cx)
    });
    (window, view.unwrap())
}

fn config(app: &Entity<AppView>, cx: &mut TestAppContext) -> String {
    app.read_with(cx, |a, _| sshconfig::read(&a.ssh_dir))
}

const WEB: (&str, &str, u16, &str) = ("web", "127.0.0.1", 1, "");

fn focused(w: &mut Window, id: &'static str) -> bool {
    w.find(id).focused() == Some(true)
}

#[gpui_kit::test]
fn the_app_opens_on_a_home_tab_with_the_search_focused(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[WEB]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(focused(w, "search"));
        assert!(w.try_find(("server", 1u64)).is_some(), "Home lists the saved servers");
    })
    .unwrap();
    app.read_with(cx, |app, _| {
        assert_eq!(app.slots.len(), 1);
        assert!(app.home_active());
    });
}

#[gpui_kit::test]
fn ctrl_shift_p_goes_home_from_a_session(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[WEB]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(("server", 1u64), cx);
        // No user in the config: the prompt asks for it first.
        assert!(focused(w, "login-user"));
        w.press("ctrl-shift-p", cx);
        assert!(focused(w, "search"));
    })
    .unwrap();
    app.read_with(cx, |app, _| {
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.slots.len(), 2, "Home stays, the session is below it");
        assert_eq!(app.active, 0, "Home is the top entry");
    });
}

#[gpui_kit::test]
fn ctrl_shift_n_connects_without_saving(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.press("ctrl-shift-n", cx);
        assert!(focused(w, "form-host"), "Ctrl+Shift+N should open the new connection form at the host");
        w.input("10.0.0.5", cx);
        w.press("enter", cx);
    })
    .unwrap();
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        // A tab opens and asks for the user first.
        assert!(focused(w, "login-user"));
    })
    .unwrap();
    app.read_with(cx, |app, _| {
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.slots.len(), 2, "Home, then the session");
        assert!(app.tabs[0].server.id < 0, "it is not saved");
        assert!(app.servers.is_empty());
    });
    assert_eq!(config(&app, cx), "", "nothing was written to the SSH config");
    // Closing the last tab shows Home; Home itself does not close.
    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-shift-w", cx);
        w.press("ctrl-shift-w", cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| {
        assert!(app.tabs.is_empty());
        assert_eq!(app.slots.len(), 1);
        assert!(app.home_active());
    });
}

#[gpui_kit::test]
fn typing_user_at_host_in_search_connects(cx: &mut TestAppContext) {
    // The user is given, so it connects at once (to a closed local port).
    cx.executor().allow_parking();
    let (win, app) = open_app(cx, &[WEB]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.press("ctrl-shift-p", cx);
        w.input("deploy@127.0.0.1:9", cx);
        w.press("enter", cx);
    })
    .unwrap();
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| {
        let s = &app.tabs[0].server;
        assert_eq!((s.host.as_str(), s.port, s.user.as_str()), ("127.0.0.1", 9, "deploy"));
        assert!(s.id < 0);
        assert!(!matches!(app.tabs[0].stage, Stage::Login { .. }), "a known user signs in with keys, no prompt");
    });
    assert_eq!(sshconfig::entries(&config(&app, cx)).len(), 1, "nothing new was saved");
}

#[gpui_kit::test]
fn pinning_saves_and_removing_keeps_the_open_tab(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.press("ctrl-shift-n", cx);
        w.input("pinned.example", cx);
        w.press("enter", cx);
    })
    .unwrap();
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        let tab = app.read(cx).tabs[0].id;
        w.hover(("tab", tab), cx);
        w.click(("pin", tab), cx);
    })
    .unwrap();
    assert_eq!(config(&app, cx), "Host pinned.example\n", "pinning writes a Host block");
    let saved_id = app.read_with(cx, |app, _| {
        assert_eq!(app.servers.len(), 1);
        assert!(app.servers[0].id > 0);
        assert_eq!(app.tabs[0].server.id, app.servers[0].id, "the tab now belongs to the saved server");
        app.servers[0].id
    });
    // Remove it on a Home tab while its session is open: the session stays.
    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-shift-t", cx);
        w.render_frame(cx);
        w.hover(("server", saved_id as u64), cx);
        w.click(("delete", saved_id as u64), cx);
    })
    .unwrap();
    assert_eq!(config(&app, cx), "", "removing deletes the Host block");
    app.read_with(cx, |app, _| {
        assert_eq!(app.tabs.len(), 1);
        assert!(app.servers.is_empty());
        assert!(app.tabs[0].server.id < 0, "the open session is now unsaved");
    });
}

#[gpui_kit::test]
fn closing_a_saved_servers_tab_keeps_it_listed(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[WEB]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(("server", 1u64), cx);
        w.press("ctrl-shift-w", cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| {
        assert!(app.tabs.is_empty());
        assert_eq!(app.servers.len(), 1);
    });
}

#[gpui_kit::test]
fn escape_closes_the_form(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.press("ctrl-shift-n", cx);
        assert!(focused(w, "form-host"));
        w.press("escape", cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| assert!(app.form.is_none()));
}

#[gpui_kit::test]
fn the_form_is_a_dialog_that_closes_on_an_outside_click(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.press("ctrl-shift-n", cx);
        w.render_frame(cx);
        // Clicks inside the dialog keep it open.
        w.click("form-host", cx);
        w.render_frame(cx);
        assert!(focused(w, "form-host"));
    })
    .unwrap();
    app.read_with(cx, |app, _| assert!(app.form.is_some()));
    cx.update_window(win.into(), |_, w, cx| {
        // The top-left corner of the backdrop is outside the dialog.
        w.click_at("form-backdrop", point(px(20.), px(20.)), cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| assert!(app.form.is_none()));
}

#[gpui_kit::test]
fn ctrl_shift_r_renames_the_current_server(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[WEB]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(("server", 1u64), cx);
        w.press("ctrl-shift-r", cx);
        assert!(focused(w, "form-name"));
        assert_eq!(w.find("form-name").value(), Some("web"));
        w.press("ctrl-a", cx);
        w.input("Prod web", cx);
        w.press("enter", cx);
    })
    .unwrap();
    // A Host name cannot contain spaces: the form says so and stays open.
    app.read_with(cx, |app, _| {
        assert!(app.form.as_ref().and_then(|f| f.error.as_deref()).is_some_and(|e| e.contains("spaces")));
    });
    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-a", cx);
        w.input("Prod-web", cx);
        w.press("enter", cx);
    })
    .unwrap();
    assert_eq!(config(&app, cx), "Host Prod-web\n  HostName 127.0.0.1\n  Port 1\n");
    app.read_with(cx, |a, _| {
        let bak = std::fs::read_to_string(a.ssh_dir.join("config.bak")).unwrap();
        assert!(bak.starts_with("Host web\n"), "the previous config is kept as config.bak");
    });
    app.read_with(cx, |app, _| {
        assert!(app.form.is_none());
        assert_eq!(app.servers[0].name, "Prod-web");
        assert_eq!(app.servers[0].host, "127.0.0.1");
        // The open tab shows the new name.
        assert_eq!(app.tabs[0].server.name, "Prod-web");
    });
}

#[gpui_kit::test]
fn the_same_server_opens_in_several_tabs(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[("a", "127.0.0.1", 1, ""), ("b", "127.0.0.1", 2, "")]);
    let ids: Vec<i64> = app.read_with(cx, |app, _| app.servers.iter().map(|s| s.id).collect());
    let open = |cx: &mut TestAppContext, id: i64| {
        cx.update_window(win.into(), |_, w, cx| {
            w.press("ctrl-shift-t", cx);
            w.render_frame(cx);
            w.click(("server", id as u64), cx);
        })
        .unwrap();
    };
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(("server", ids[0] as u64), cx);
    })
    .unwrap();
    open(cx, ids[1]);
    open(cx, ids[0]);
    app.read_with(cx, |app, _| {
        assert_eq!(app.tabs.len(), 3, "opening a server again opens another tab");
        assert_eq!(app.slots.len(), 4, "Home, then the three sessions");
        assert!(matches!(app.slots[0], Slot::Home(_)));
        assert_eq!(app.tabs.iter().filter(|t| t.server.id == ids[0]).count(), 2);
        assert_eq!(app.active, 3, "the new tab is shown");
    });
    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-tab", cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| assert_eq!(app.active, 0, "Ctrl+Tab wraps round to Home"));
    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-shift-tab", cx);
        w.press("ctrl-shift-w", cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| {
        assert_eq!(app.slots.len(), 3);
        assert_eq!(app.active, 2, "closing the last tab shows the one before it");
    });
    cx.update_window(win.into(), |_, w, cx| {
        let first = app.read(cx).slots[1].id();
        w.render_frame(cx);
        w.click(("tab", first), cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| assert_eq!(app.active, 1));
}

#[gpui_kit::test]
fn login_asks_for_a_missing_user(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[WEB]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(("server", 1u64), cx);
        w.press("enter", cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| match &app.tabs[0].stage {
        Stage::Login { error, .. } => assert_eq!(error.as_deref(), Some("Type the user to sign in as.")),
        _ => panic!("should still ask for the user"),
    });
}

#[gpui_kit::test]
fn a_rejected_key_asks_for_the_password(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[WEB]);
    let tab = cx
        .update_window(win.into(), |_, w, cx| {
            w.render_frame(cx);
            w.click(("server", 1u64), cx);
            let tab = app.read(cx).tabs[0].id;
            app.update(cx, |a, cx| a.on_event(tab, SessionEvent::NeedSecret(SecretKind::Password { keys_tried: true }), w, cx));
            tab
        })
        .unwrap();
    app.read_with(cx, |app, _| match &app.tabs[0].stage {
        Stage::Login { error, kind, .. } => {
            assert_eq!(*kind, SecretKind::Password { keys_tried: true });
            assert!(error.as_deref().unwrap().contains("did not accept your key"));
        }
        _ => panic!("should ask for the password"),
    });
    // Now the password is required: Enter with it empty is refused.
    cx.update_window(win.into(), |_, w, cx| {
        w.click("login-user", cx);
        w.input("me", cx);
        w.press("enter", cx);
    })
    .unwrap();
    app.read_with(cx, |app, _| match &app.tabs[0].stage {
        Stage::Login { error, .. } => assert_eq!(error.as_deref(), Some("Type the password, then press Enter.")),
        _ => panic!("should still ask"),
    });
    cx.update_window(win.into(), |_, w, cx| {
        app.update(cx, |a, cx| {
            a.on_event(tab, SessionEvent::NeedSecret(SecretKind::Passphrase { key: "id_ed25519".into(), wrong: true }), w, cx)
        });
    })
    .unwrap();
    app.read_with(cx, |app, _| match &app.tabs[0].stage {
        Stage::Login { error, user, .. } => {
            assert_eq!(error.as_deref(), Some("That passphrase did not open id_ed25519."));
            let _ = user;
        }
        _ => panic!("should ask for the passphrase"),
    });
}

#[gpui_kit::test]
fn the_ssh_config_is_the_list(cx: &mut TestAppContext) {
    let cfg = "# mine\nHost alpha\n  HostName 10.9.9.1\n  User ann\n\nHost beta gamma\n  Port 2200\n\nHost *\n  User fallback\n";
    let (_win, app) = open_app_with_config(cx, cfg);
    app.read_with(cx, |app, _| {
        let got: Vec<(&str, &str, u16, &str)> =
            app.servers.iter().map(|s| (s.name.as_str(), s.host.as_str(), s.port, s.user.as_str())).collect();
        assert_eq!(
            got,
            [("alpha", "10.9.9.1", 22, "ann"), ("beta", "beta", 2200, "fallback"), ("gamma", "gamma", 2200, "fallback")]
        );
    });
}

#[gpui_kit::test]
fn buttons_visibly_change_on_hover(cx: &mut TestAppContext) {
    use crate::ui::tokens as t;
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::apply_theme(cx);
        let k = gpui_kit::component::Theme::global(cx).tokens;
        for surface in [t::BG_APP, t::BG_SIDEBAR, t::BG_TERMINAL, t::BG_ELEVATED] {
            let on = |c: Hsla| t::hsla(surface).blend(c);
            for (kind, idle, hover) in [
                ("ghost", gpui_kit::transparent_black(), k.accent.color.opacity(0.5)),
                ("default", k.button.color, k.button_hover.color),
                ("primary", k.button_primary.color, k.button_primary_hover.color),
                ("danger", k.button_danger.color, k.button_danger_hover.color),
            ] {
                let step = (on(idle).l - on(hover).l).abs();
                println!("{kind} on {surface:06x}: {step:.3}");
                assert!((0.02..0.2).contains(&step), "{kind} on {surface:06x}: lightness changes by {step}");
            }
        }
    });
}

// ---- Terminal view ----

struct TermWin {
    view: Entity<TerminalView>,
}

impl Render for TermWin {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.view.clone())
    }
}

/// A terminal view fed with `text`, and the channel the shell would receive keys on.
fn open_terminal(
    cx: &mut TestAppContext,
    text: &str,
) -> (WindowHandle<Root>, Terminal, mpsc::UnboundedReceiver<SshInput>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::init(cx);
    });
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let terminal = Terminal::new(Size { cols: 80, rows: 24, cell_w: 8, cell_h: 18 }, in_tx.clone());
    let (out_tx, out_rx) = mpsc::channel(16);
    let parser = terminal.spawn_parser(out_rx);
    out_tx.blocking_send(text.as_bytes().to_vec()).unwrap();
    drop(out_tx);
    parser.join().unwrap();
    let t2 = terminal.clone();
    let window = cx.open_window(size(px(900.), px(600.)), move |window, cx| {
        let view = cx.new(|cx| TerminalView::new(t2, in_tx, cx));
        let root = cx.new(|_| TermWin { view });
        Root::new(root, window, cx)
    });
    (window, terminal, in_rx)
}

fn sent(rx: &mut mpsc::UnboundedReceiver<SshInput>) -> Vec<u8> {
    let mut out = vec![];
    while let Ok(m) = rx.try_recv() {
        if let SshInput::Bytes(b) = m {
            out.extend(b);
        }
    }
    out
}

#[gpui_kit::test]
fn tab_and_ctrl_c_go_to_the_shell(cx: &mut TestAppContext) {
    let (win, _, mut rx) = open_terminal(cx, "$ ");
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("terminal", cx);
        assert!(focused(w, "terminal"));
        sent(&mut rx);
        w.press("tab", cx);
        w.press("ctrl-c", cx);
        w.input("ls", cx);
        w.press("enter", cx);
        assert!(focused(w, "terminal"), "Tab must not move focus out of the terminal");
    })
    .unwrap();
    assert_eq!(sent(&mut rx), b"\t\x03ls\r".to_vec());
}

#[gpui_kit::test]
fn ctrl_shift_f_searches_the_scrollback(cx: &mut TestAppContext) {
    // 200 lines; "needle" on lines 10, 100 and 190, so two are in the scrollback.
    let mut text = String::new();
    for i in 0..200 {
        if i % 90 == 10 {
            text.push_str(&format!("line {i} has a Needle in it\r\n"));
        } else {
            text.push_str(&format!("line {i}\r\n"));
        }
    }
    let (win, terminal, mut rx) = open_terminal(cx, &text);
    let selected = |t: &Terminal| {
        let term = t.term.lock();
        let line = term.selection.as_ref().and_then(|s| s.to_range(&*term)).map(|r| r.start.line.0);
        (term.selection_to_string(), line, term.grid().display_offset())
    };
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("terminal", cx);
        w.press("ctrl-shift-f", cx);
        assert!(focused(w, "term-search"));
        w.input("needle", cx);
    })
    .unwrap();
    let (text1, line1, offset1) = selected(&terminal);
    assert_eq!(text1.as_deref(), Some("Needle"), "lower-case search matches any case");
    cx.update_window(win.into(), |_, w, cx| w.press("enter", cx)).unwrap();
    let (_, line2, offset2) = selected(&terminal);
    assert!(line2 < line1, "Enter goes to an older match ({line2:?} vs {line1:?})");
    assert!(offset2 > offset1, "the view scrolls back to show it");
    cx.update_window(win.into(), |_, w, cx| w.press("shift-enter", cx)).unwrap();
    assert_eq!(selected(&terminal).1, line1, "Shift+Enter goes back to the newer match");
    cx.update_window(win.into(), |_, w, cx| {
        w.press("escape", cx);
        assert!(focused(w, "terminal"), "Esc closes the bar and returns to the terminal");
        assert!(w.try_find("term-search").is_none());
    })
    .unwrap();
    // Typing in the search bar sent nothing to the shell.
    assert!(sent(&mut rx).iter().all(|b| *b != b'n'));
}

#[gpui_kit::test]
fn search_reports_no_matches(cx: &mut TestAppContext) {
    let (win, terminal, _rx) = open_terminal(cx, "hello\r\n");
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("terminal", cx);
        w.press("ctrl-shift-f", cx);
        w.input("zzz", cx);
    })
    .unwrap();
    assert!(terminal.term.lock().selection.is_none());
}

#[gpui_kit::test]
fn ctrl_c_copies_a_selection_first(cx: &mut TestAppContext) {
    let (win, terminal, mut rx) = open_terminal(cx, "hello world\r\n");
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("terminal", cx);
    })
    .unwrap();
    let mut press = |cx: &mut TestAppContext| {
        cx.update_window(win.into(), |_, w, cx| w.press("ctrl-c", cx)).unwrap();
        sent(&mut rx)
    };
    let clipboard = |cx: &mut TestAppContext| cx.read_from_clipboard().and_then(|c| c.text());
    // Nothing selected: interrupt, and leave the clipboard alone.
    cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
    assert_eq!(press(cx), b"\x03");
    assert_eq!(clipboard(cx).as_deref(), Some("before"));
    {
        use alacritty_terminal::index::{Column, Line, Point, Side};
        use alacritty_terminal::selection::{Selection, SelectionType};
        let mut sel = Selection::new(SelectionType::Simple, Point::new(Line(0), Column(0)), Side::Left);
        sel.update(Point::new(Line(0), Column(4)), Side::Right);
        terminal.term.lock().selection = Some(sel);
    }
    // Selected: copy, send nothing, clear. The next one interrupts.
    assert_eq!(press(cx), b"");
    assert_eq!(clipboard(cx).as_deref(), Some("hello"));
    assert!(terminal.term.lock().selection.is_none());
    assert_eq!(press(cx), b"\x03");
}

#[gpui_kit::test]
fn ctrl_v_pastes(cx: &mut TestAppContext) {
    let (win, _terminal, mut rx) = open_terminal(cx, "hello\r\n");
    let mut press = |cx: &mut TestAppContext, keys: &str| {
        cx.update_window(win.into(), |_, w, cx| {
            w.render_frame(cx);
            w.click("terminal", cx);
            w.press(keys, cx);
        })
        .unwrap();
        sent(&mut rx)
    };
    // With nothing to paste, the shell gets the key itself.
    assert_eq!(press(cx, "ctrl-v"), b"\x16");
    cx.write_to_clipboard(ClipboardItem::new_string("pasted".into()));
    assert_eq!(press(cx, "ctrl-v"), b"pasted");
    assert_eq!(press(cx, "ctrl-shift-v"), b"pasted");
    // Several lines still ask first.
    cx.write_to_clipboard(ClipboardItem::new_string("one\ntwo".into()));
    assert_eq!(press(cx, "ctrl-v"), b"");
    assert_eq!(press(cx, "enter"), b"one\rtwo");
}

#[gpui_kit::test]
fn ctrl_c_after_a_paste_removes_the_shells_highlight(cx: &mut TestAppContext) {
    use alacritty_terminal::term::cell::Flags;
    // The screen as bash leaves it after a paste.
    let (win, terminal, mut rx) = open_terminal(cx, "\x1b[?2004h$ \x1b[7mecho hi\x1b[27m");
    let highlighted =
        |t: &Terminal| t.term.lock().grid().display_iter().filter(|c| c.flags.contains(Flags::INVERSE)).count();
    cx.write_to_clipboard(ClipboardItem::new_string("echo hi".into()));
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("terminal", cx);
        w.press("ctrl-v", cx);
    })
    .unwrap();
    assert_eq!(sent(&mut rx), b"\x1b[200~echo hi\x1b[201~");
    assert_eq!(highlighted(&terminal), 7);
    cx.update_window(win.into(), |_, w, cx| w.press("ctrl-c", cx)).unwrap();
    assert_eq!(sent(&mut rx), b"\x03");
    assert_eq!(highlighted(&terminal), 0);
}

/// A click with Ctrl held on a cell of the terminal.
fn ctrl_click(cx: &mut TestAppContext, win: WindowHandle<Root>, col: usize, row: usize) {
    let mut cx = gpui_kit::VisualTestContext::from_window(win.into(), cx);
    let at = cx.update(|w, cx| {
        w.render_frame(cx);
        let ts = w.text_system();
        let font = ts.resolve_font(&font(crate::ui::tokens::MONO_FONT));
        let cw = ts.advance(font, crate::ui::tokens::TERM_FONT_SIZE, 'm').unwrap().width;
        let ch = (crate::ui::tokens::TERM_FONT_SIZE * crate::ui::tokens::TERM_LINE_HEIGHT).round();
        let pad = crate::ui::tokens::TERM_PADDING;
        point(pad + cw * (col as f32 + 0.5), pad + ch * (row as f32 + 0.5))
    });
    cx.simulate_mouse_move(at, None, Modifiers::control());
    cx.simulate_click(at, Modifiers::control());
}

#[gpui_kit::test]
fn ctrl_click_opens_a_link(cx: &mut TestAppContext) {
    // The program on the server has asked for mouse clicks.
    let (win, terminal, mut rx) = open_terminal(cx, "\x1b[?1000h\x1b[?1006hsee https://a.io/x here\r\n");
    ctrl_click(cx, win, 1, 0);
    assert_eq!(cx.opened_url(), None, "not on the link");
    assert!(!sent(&mut rx).is_empty(), "an ordinary Ctrl+click still goes to the program");
    ctrl_click(cx, win, 8, 0);
    assert_eq!(cx.opened_url().as_deref(), Some("https://a.io/x"));
    assert!(sent(&mut rx).is_empty(), "the program does not see the click on the link");
    assert!(terminal.term.lock().selection.is_none());
}

#[gpui_kit::test]
fn a_plain_click_does_not_open_a_link(cx: &mut TestAppContext) {
    let (win, _, _rx) = open_terminal(cx, &"https://a.io/x ".repeat(300));
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("terminal", cx);
    })
    .unwrap();
    assert_eq!(cx.opened_url(), None);
}

#[gpui_kit::test]
fn a_link_that_hides_its_address_asks_first(cx: &mut TestAppContext) {
    let (win, _, mut rx) = open_terminal(cx, "\x1b]8;;https://evil.io/\x07https://a.io/\x1b]8;;\x07\r\n");
    ctrl_click(cx, win, 3, 0);
    assert_eq!(cx.opened_url(), None);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.press("escape", cx);
        w.render_frame(cx);
        assert!(w.try_find("link-open").is_none());
    })
    .unwrap();
    assert_eq!(cx.opened_url(), None, "Esc does not open it");
    ctrl_click(cx, win, 3, 0);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("link-open", cx);
    })
    .unwrap();
    assert_eq!(cx.opened_url().as_deref(), Some("https://evil.io/"));
    assert!(sent(&mut rx).is_empty(), "nothing went to the shell");
}

// ---- Against the disposable local server (examples/test_server.rs) ----
//
//   cargo run --release --example test_server
//   cargo test --release -- --ignored e2e_tabs

fn wait_until(cx: &mut TestAppContext, what: &str, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    let start = std::time::Instant::now();
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(30), "timed out waiting for {what}");
        std::thread::sleep(std::time::Duration::from_millis(20));
        // The test executor's timers only move when told to: keep them in
        // step with real time.
        cx.executor().advance_clock(std::time::Duration::from_millis(20));
    }
}

fn stage_name(app: &AppView, i: usize) -> &'static str {
    match app.tabs[i].stage {
        Stage::Login { .. } => "login",
        Stage::Connecting(_) => "connecting",
        Stage::HostKey { .. } => "hostkey",
        Stage::Failed { .. } => "failed",
        Stage::Live => "live",
        Stage::Closed(_) => "closed",
    }
}

/// Signs in on the active tab with the test password and waits until its
/// shell is live. The test folder has no keys, so the app asks for it.
fn sign_in(cx: &mut TestAppContext, win: WindowHandle<Root>, app: &Entity<AppView>) {
    // The session shown now, as an index into `tabs`.
    let i = app.read_with(cx, |a, _| {
        let id = a.slots[a.active].id();
        a.tabs.iter().position(|t| t.id == id).expect("a session tab is shown")
    });
    // First connection: trust the host key, then the password is asked for.
    wait_until(cx, "the password prompt", |cx| {
        let st = app.read_with(cx, |a, _| stage_name(a, i));
        if st == "hostkey" {
            cx.update_window(win.into(), |_, w, cx| {
                w.render_frame(cx);
                w.click("hk-yes", cx);
            })
            .unwrap();
        }
        st == "login"
    });
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("login-password", cx);
        w.input("test", cx);
        w.press("enter", cx);
    })
    .unwrap();
    wait_until(cx, "the shell", |cx| {
        let st = app.read_with(cx, |a, _| stage_name(a, i));
        if st == "hostkey" {
            cx.update_window(win.into(), |_, w, cx| {
                w.render_frame(cx);
                w.click("hk-yes", cx);
            })
            .unwrap();
        }
        assert_ne!(st, "failed");
        st == "live"
    });
}

fn run_in_tab(cx: &mut TestAppContext, win: WindowHandle<Root>, app: &Entity<AppView>, i: usize, cmd: &str, expect: &str) {
    cx.update_window(win.into(), |_, w, cx| {
        let id = app.read(cx).tabs[i].id;
        w.render_frame(cx);
        w.click(("tab", id), cx);
        w.render_frame(cx);
        w.click("terminal", cx);
        w.input(cmd, cx);
        w.press("enter", cx);
    })
    .unwrap();
    wait_until(cx, expect, |cx| {
        app.read_with(cx, |a, cx| a.tabs[i].view.as_ref().unwrap().read(cx).screen_text().contains(expect))
    });
}

#[gpui_kit::test]
#[ignore]
fn e2e_tabs_stay_connected_when_switching(cx: &mut TestAppContext) {
    // Real network and the parser thread wake the UI from other threads.
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::init(cx);
    });
    let dir = temp_ssh_dir();
    let mut text = sshconfig::add_host("", "first", "127.0.0.1", 2222, "me");
    text = sshconfig::add_host(&text, "second", "127.0.0.1", 2222, "me");
    std::fs::write(dir.join("config"), text).unwrap();
    let db = dir.join("data.db");
    let mut view = None;
    let win = cx.open_window(size(px(1200.), px(800.)), |window, cx| {
        let v = cx.new(|cx| AppView::new(db.clone(), dir.clone(), window, cx));
        view = Some(v.clone());
        Root::new(v, window, cx)
    });
    let app = view.unwrap();
    let ids: Vec<i64> = app.read_with(cx, |a, _| a.servers.iter().map(|s| s.id).collect());

    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(("server", ids[0] as u64), cx);
    })
    .unwrap();
    sign_in(cx, win, &app);
    run_in_tab(cx, win, &app, 0, "echo (1200+34)", "1234");

    // Open the other server from a new Home tab: the first session must keep running.
    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-shift-t", cx);
        w.render_frame(cx);
        w.click(("server", ids[1] as u64), cx);
    })
    .unwrap();
    sign_in(cx, win, &app);
    app.read_with(cx, |a, _| {
        assert_eq!(a.tabs.len(), 2);
        assert_eq!(stage_name(a, 0), "live", "the first tab is still connected");
    });
    run_in_tab(cx, win, &app, 1, "echo (4000+321)", "4321");
    run_in_tab(cx, win, &app, 0, "echo (5000+678)", "5678");

    // A program that handles the mouse itself copies with OSC 52: the text
    // reaches the local clipboard.
    run_in_tab(
        cx,
        win,
        &app,
        0,
        "Write-Host -NoNewline \"$([char]27)]52;c;Y29waWVkIGZyb20gdGhlIHNlcnZlcg==$([char]7)\"; echo copy-sent",
        "copy-sent",
    );
    wait_until(cx, "the copied text", |cx| {
        cx.update(|cx| cx.read_from_clipboard().and_then(|c| c.text())).as_deref() == Some("copied from the server")
    });

    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-shift-w", cx);
        w.press("ctrl-shift-w", cx);
    })
    .unwrap();
    app.read_with(cx, |a, _| assert!(a.tabs.is_empty()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn health_is_off_by_default_and_switched_on_per_server(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[WEB, ("db", "127.0.0.1", 1, "")]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("health-dot", 1u64)).is_none(), "off by default");
        w.hover(("server", 1u64), cx);
        w.render_frame(cx);
        w.click(("health", 1u64), cx);
        w.render_frame(cx);
        assert!(w.try_find(("health-dot", 1u64)).is_some(), "switched on for web");
        assert!(w.try_find(("health-dot", 2u64)).is_none(), "db stays off");
    })
    .unwrap();
    // The choice is remembered.
    let (db_path, dir) = app.read_with(cx, |a, _| (a.db_path.clone(), a.ssh_dir.clone()));
    let store = crate::store::Store::open(db_path.clone()).unwrap();
    assert_eq!(store.setting("health.web").as_deref(), Some("1"));
    let mut reopened = None;
    cx.open_window(size(px(1200.), px(800.)), |window, cx| {
        let v = cx.new(|cx| AppView::new(db_path.clone(), dir.clone(), window, cx));
        reopened = Some(v.clone());
        Root::new(v, window, cx)
    });
    reopened.unwrap().read_with(cx, |a, _| assert!(a.health_on.contains("web") && !a.health_on.contains("db")));
    // And switched off again.
    cx.update_window(win.into(), |_, w, cx| {
        w.hover(("server", 1u64), cx);
        w.render_frame(cx);
        w.click(("health", 1u64), cx);
        w.render_frame(cx);
        assert!(w.try_find(("health-dot", 1u64)).is_none());
    })
    .unwrap();
    assert_eq!(store.setting("health.web"), None);
}

#[gpui_kit::test]
fn ctrl_shift_e_is_remembered_and_home_has_no_file_pane(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[WEB]);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.press("ctrl-shift-e", cx);
        w.render_frame(cx);
        assert!(w.try_find("files").is_none(), "Home shows no file pane");
    })
    .unwrap();
    app.read_with(cx, |a, _| assert!(a.files_open));
    let db = app.read_with(cx, |a, _| a.db_path.clone());
    assert_eq!(crate::store::Store::open(db).unwrap().setting("files.open").as_deref(), Some("1"));
}

// ---- The file pane and stats, live against examples/test_server.rs ----

fn pane(app: &Entity<AppView>, cx: &mut TestAppContext) -> Entity<crate::ui::files_pane::FilePane> {
    app.read_with(cx, |a, _| a.tabs[0].files.clone().expect("a file pane"))
}

fn rows(app: &Entity<AppView>, cx: &mut TestAppContext) -> Vec<String> {
    let p = pane(app, cx);
    p.read_with(cx, |p, _| p.test_rows())
}

/// Right-clicks a row and picks a menu entry by its position.
fn menu_on(cx: &mut TestAppContext, win: WindowHandle<Root>, app: &Entity<AppView>, name: &str, item: usize) {
    let p = pane(app, cx);
    let ix = p.read_with(cx, |p, _| p.test_row(name));
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.right_click(("file", ix), cx);
        w.render_frame(cx);
        w.click(("file-menu", item), cx);
        w.render_frame(cx);
    })
    .unwrap();
}

fn answer(cx: &mut TestAppContext, win: WindowHandle<Root>, field: &'static str, text: &str) {
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(field, cx);
        w.press("ctrl-a", cx);
        w.input(text, cx);
    })
    .unwrap();
    cx.update_window(win.into(), |_, w, cx| w.press("enter", cx)).unwrap();
}

#[gpui_kit::test]
#[ignore]
fn e2e_file_pane_and_stats(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::init(cx);
    });
    // Files the test server serves from target/test_home.
    let base = std::env::current_dir().unwrap().join("target").join("test_home").join("ui-files");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("logs")).unwrap();
    std::fs::write(base.join("notes.txt"), "v1\n").unwrap();
    std::fs::write(base.join("root-owned.conf"), "a=1\n").unwrap();
    std::fs::write(base.join("logs").join("app.log"), "line one\n").unwrap();

    let dir = temp_ssh_dir();
    std::fs::write(dir.join("config"), sshconfig::add_host("", "files", "127.0.0.1", 2222, "me")).unwrap();
    let db = dir.join("data.db");
    let mut view = None;
    let win = cx.open_window(size(px(1200.), px(800.)), |window, cx| {
        let v = cx.new(|cx| AppView::new(db.clone(), dir.clone(), window, cx));
        view = Some(v.clone());
        Root::new(v, window, cx)
    });
    let app = view.unwrap();
    let id = app.read_with(cx, |a, _| a.servers[0].id);
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(("server", id as u64), cx);
    })
    .unwrap();
    sign_in(cx, win, &app);

    // Stats: the bar fills in from the loop on its own channel.
    wait_until(cx, "stats", |cx| app.read_with(cx, |a, _| a.tabs[0].stats.as_ref().is_some_and(|s| s.cpu.is_some())));
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stats").is_some());
        assert!(w.try_find("files").is_none(), "files start hidden");
        w.press("ctrl-shift-e", cx);
        w.render_frame(cx);
        assert!(w.try_find("files").is_some());
    })
    .unwrap();

    // The pane opens in the home folder; double-click a folder to go in.
    wait_until(cx, "the home listing", |cx| rows(&app, cx).iter().any(|r| r == "ui-files"));
    let p = pane(&app, cx);
    let ix = p.read_with(cx, |p, _| p.test_row("ui-files"));
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.double_click(("file", ix), cx);
    })
    .unwrap();
    wait_until(cx, "the folder", |cx| rows(&app, cx) == ["logs", "notes.txt", "root-owned.conf"]);
    assert!(p.read_with(cx, |p, _| p.test_root()).ends_with("/ui-files"));

    // The .* button hides and shows hidden files, and the choice is saved.
    std::fs::create_dir_all(base.join(".cache")).unwrap();
    std::fs::write(base.join(".env"), "x\n").unwrap();
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(win.into(), |_, w, cx| {
            w.render_frame(cx);
            w.click(id, cx);
            w.render_frame(cx);
        })
        .unwrap();
    };
    let saved = || crate::store::Store::open(dir.join("data.db")).unwrap().setting("files.hidden");
    click(cx, "files-refresh");
    wait_until(cx, "hidden files", |cx| rows(&app, cx) == [".cache", "logs", ".env", "notes.txt", "root-owned.conf"]);
    cx.update_window(win.into(), |_, w, _| {
        let pane = w.find("files").bounds();
        let first = w.find("files-home").bounds();
        let last = w.find("files-upload").bounds();
        println!("header: pane {pane:?} first {first:?} last {last:?}");
        assert!(last.right() <= pane.right() && first.left() - pane.left() > px(95.), "the buttons fit beside the path");
    })
    .unwrap();
    click(cx, "files-hidden");
    assert_eq!(rows(&app, cx), ["logs", "notes.txt", "root-owned.conf"]);
    assert_eq!(saved().as_deref(), Some("0"));
    click(cx, "files-hidden");
    assert_eq!(rows(&app, cx).len(), 5);
    assert_eq!(saved().as_deref(), Some("1"));
    std::fs::remove_dir(base.join(".cache")).unwrap();
    std::fs::remove_file(base.join(".env")).unwrap();
    click(cx, "files-refresh");
    wait_until(cx, "the folder again", |cx| rows(&app, cx).len() == 3);

    // New folder, from the menu on the empty area.
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.right_click("files-body", cx);
        w.render_frame(cx);
        w.click(("file-menu", 1usize), cx);
    })
    .unwrap();
    assert_eq!(p.read_with(cx, |p, _| p.test_dialog()), "input");
    answer(cx, win, "file-input", "made");
    wait_until(cx, "the new folder", |cx| rows(&app, cx).contains(&"made".to_string()));
    assert!(base.join("made").is_dir());

    // Rename (file menu: Edit, Follow, Download, Rename, Permissions, Copy, Delete).
    menu_on(cx, win, &app, "notes.txt", 3);
    answer(cx, win, "file-input", "renamed.txt");
    wait_until(cx, "the rename", |cx| rows(&app, cx).contains(&"renamed.txt".to_string()));
    assert!(base.join("renamed.txt").exists() && !base.join("notes.txt").exists());

    // Permissions.
    menu_on(cx, win, &app, "renamed.txt", 4);
    answer(cx, win, "file-input", "600");
    wait_until(cx, "the new mode", |cx| pane(&app, cx).read_with(cx, |p, _| p.test_mode("renamed.txt")) == 0o600);

    // Delete a folder: it asks first (folder menu: Delete is last).
    // Files and folders are picked in separate dialogs: Windows has none for both.
    for (item, folders) in [(2, false), (3, true)] {
        menu_on(cx, win, &app, "made", item);
        cx.simulate_path_prompt_response(|o| {
            assert_eq!((o.files, o.directories, o.multiple), (!folders, folders, true));
            None
        });
    }
    menu_on(cx, win, &app, "made", 10);
    assert_eq!(p.read_with(cx, |p, _| p.test_dialog()), "delete");
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("file-ok", cx);
    })
    .unwrap();
    wait_until(cx, "the delete", |cx| !rows(&app, cx).contains(&"made".to_string()));
    assert!(!base.join("made").exists());

    // Edit in place: a save uploads.
    menu_on(cx, win, &app, "renamed.txt", 0);
    wait_until(cx, "the local copy", |cx| pane(&app, cx).read_with(cx, |p, _| p.test_edit("renamed.txt")).is_some());
    let local = p.read_with(cx, |p, _| p.test_edit("renamed.txt")).unwrap();
    assert_eq!(std::fs::read_to_string(&local).unwrap(), "v1\n");
    std::fs::write(&local, "v2\n").unwrap();
    wait_until(cx, "the upload on save", |_| std::fs::read_to_string(base.join("renamed.txt")).unwrap() == "v2\n");

    // Changed on the server since: it asks before replacing.
    std::fs::write(base.join("renamed.txt"), "theirs\n").unwrap();
    std::fs::write(&local, "v3\n").unwrap();
    wait_until(cx, "the changed-on-server question", |cx| pane(&app, cx).read_with(cx, |p, _| p.test_dialog()) == "changed");
    assert_eq!(std::fs::read_to_string(base.join("renamed.txt")).unwrap(), "theirs\n", "nothing replaced yet");
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("file-ok", cx);
    })
    .unwrap();
    wait_until(cx, "the confirmed upload", |_| std::fs::read_to_string(base.join("renamed.txt")).unwrap() == "v3\n");

    // A file the user may not write: save with sudo.
    menu_on(cx, win, &app, "root-owned.conf", 0);
    wait_until(cx, "the local copy", |cx| pane(&app, cx).read_with(cx, |p, _| p.test_edit("root-owned.conf")).is_some());
    let conf = p.read_with(cx, |p, _| p.test_edit("root-owned.conf")).unwrap();
    std::fs::write(&conf, "a=2\n").unwrap();
    wait_until(cx, "the sudo question", |cx| {
        cx.update_window(win.into(), |_, w, cx| w.render_frame(cx)).unwrap();
        pane(&app, cx).read_with(cx, |p, _| p.test_dialog()) == "sudo"
    });
    answer(cx, win, "sudo-password", "wrong");
    wait_until(cx, "the refusal", |cx| {
        pane(&app, cx).read_with(cx, |p, _| p.test_dialog_error()).is_some_and(|e| e.contains("did not accept"))
    });
    assert_eq!(std::fs::read_to_string(base.join("root-owned.conf")).unwrap(), "a=1\n", "a wrong password changes nothing");
    answer(cx, win, "sudo-password", "test");
    wait_until(cx, "the sudo save", |_| std::fs::read_to_string(base.join("root-owned.conf")).unwrap() == "a=2\n");
    wait_until(cx, "the dialog to close", |cx| pane(&app, cx).read_with(cx, |p, _| p.test_dialog()).is_empty());

    // Upload and download with progress.
    let src = std::env::temp_dir().join(format!("shuttle-up-{}.bin", std::process::id()));
    std::fs::write(&src, vec![1u8; 2_000_000]).unwrap();
    let root = p.read_with(cx, |p, _| p.test_root());
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("files-upload", cx);
    })
    .unwrap();
    cx.simulate_path_prompt_response(|o| {
        assert!(o.files && !o.directories, "the dialog must show files");
        Some(vec![src.clone()])
    });
    let up_name = src.file_name().unwrap().to_string_lossy().into_owned();
    wait_until(cx, "the upload", |cx| rows(&app, cx).contains(&up_name));
    assert_eq!(std::fs::read(base.join(&up_name)).unwrap().len(), 2_000_000);
    assert!(p.read_with(cx, |p, _| p.test_transfers()).iter().any(|t| t.ends_with("done")));
    let down = std::env::temp_dir().join(format!("shuttle-down-{}.txt", std::process::id()));
    p.update(cx, |p, cx| p.download(files_join(&root, "renamed.txt"), down.clone(), cx));
    wait_until(cx, "the download", |_| std::fs::read_to_string(&down).map(|s| s == "v3\n").unwrap_or(false));
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&down);

    // Drag a file onto a folder: it moves there.
    cx.update_window(win.into(), |_, w, cx| w.render_frame(cx)).unwrap();
    let (from, to) = p.read_with(cx, |p, _| (p.test_row("renamed.txt"), p.test_row("logs")));
    cx.update_window(win.into(), |_, w, cx| {
        w.drag_to(("file", from), ("file", to), cx);
    })
    .unwrap();
    wait_until(cx, "the move", |_| base.join("logs").join("renamed.txt").exists());

    // Follow a log in a new tab, on the same connection.
    let ix = p.read_with(cx, |p, _| p.test_row("logs"));
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click(("file", ix), cx);
    })
    .unwrap();
    wait_until(cx, "the open folder", |cx| rows(&app, cx).contains(&"  app.log".to_string()));
    menu_on(cx, win, &app, "app.log", 1);
    wait_until(cx, "the followed log", |cx| {
        app.read_with(cx, |a, cx| {
            a.tabs.len() == 2
                && a.tabs[1].title.as_deref() == Some("tail app.log")
                && a.tabs[1].view.as_ref().unwrap().read(cx).screen_text().contains("line one")
        })
    });
    std::fs::OpenOptions::new()
        .append(true)
        .open(base.join("logs").join("app.log"))
        .unwrap()
        .write_all(b"line two\n")
        .unwrap();
    wait_until(cx, "the new line", |cx| {
        app.read_with(cx, |a, cx| a.tabs[1].view.as_ref().unwrap().read(cx).screen_text().contains("line two"))
    });
    app.read_with(cx, |a, _| assert!(a.tabs[1].files.is_none() && a.tabs[1].stats.is_none()));

    // Following the terminal: the shell reports its folder with OSC 7.
    run_in_tab(cx, win, &app, 0, "Write-Host -NoNewline \"$([char]27)]7;file://box/c/Users$([char]7)\"; echo (6000+54)", "6054");
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("files-follow", cx);
        w.render_frame(cx);
    })
    .unwrap();
    wait_until(cx, "the pane to follow", |cx| pane(&app, cx).read_with(cx, |p, _| p.test_root()) == "/c/Users");
    assert!(p.read_with(cx, |p, _| p.test_following()));

    // Closing the tab stops its stats loop and file channel with it.
    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-shift-w", cx);
        w.press("ctrl-shift-w", cx);
    })
    .unwrap();
    app.read_with(cx, |a, _| assert!(a.tabs.is_empty()));
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&dir);
}

fn files_join(dir: &str, name: &str) -> String {
    crate::files::join(dir, name)
}

/// Opens `n` tabs to the test server with the file pane shown and its home
/// folder listed in each.
fn file_tabs(cx: &mut TestAppContext, n: usize) -> (WindowHandle<Root>, Entity<AppView>, std::path::PathBuf) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::ui::init(cx);
    });
    let dir = temp_ssh_dir();
    std::fs::write(dir.join("config"), sshconfig::add_host("", "files", "127.0.0.1", 2222, "me")).unwrap();
    let db = dir.join("data.db");
    let mut view = None;
    let win = cx.open_window(size(px(1200.), px(800.)), |window, cx| {
        let v = cx.new(|cx| AppView::new(db.clone(), dir.clone(), window, cx));
        view = Some(v.clone());
        Root::new(v, window, cx)
    });
    let app = view.unwrap();
    let id = app.read_with(cx, |a, _| a.servers[0].id);
    for i in 0..n {
        cx.update_window(win.into(), |_, w, cx| {
            w.press("ctrl-shift-t", cx);
            w.render_frame(cx);
            w.click(("server", id as u64), cx);
        })
        .unwrap();
        sign_in(cx, win, &app);
        cx.update_window(win.into(), |_, w, cx| {
            if i == 0 {
                w.press("ctrl-shift-e", cx);
            }
            w.render_frame(cx);
        })
        .unwrap();
        wait_until(cx, "the home listing", |cx| {
            app.read_with(cx, |a, cx| !a.tabs[i].files.as_ref().unwrap().read(cx).test_rows().is_empty())
        });
    }
    (win, app, dir)
}

/// Lets the watcher and any upload it might start run for a while.
fn settle(cx: &mut TestAppContext) {
    let start = std::time::Instant::now();
    wait_until(cx, "things to settle", |_| start.elapsed() > std::time::Duration::from_millis(1500));
}

#[gpui_kit::test]
#[ignore]
fn e2e_opening_a_file_again_shows_the_servers_version(cx: &mut TestAppContext) {
    let base = std::env::current_dir().unwrap().join("target").join("test_home").join("reopen");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let remote = base.join("plan.md");
    let on_server = || std::fs::read_to_string(&remote).unwrap();
    std::fs::write(&remote, "one\n").unwrap();
    let (win, app, dir) = file_tabs(cx, 1);
    let p = pane(&app, cx);
    let open = |cx: &mut TestAppContext| p.update(cx, |p, cx| p.test_open("reopen/plan.md", cx));
    let local = |cx: &mut TestAppContext| p.read_with(cx, |p, _| p.test_edit("plan.md"));
    let shown = |cx: &mut TestAppContext| local(cx).and_then(|l| std::fs::read_to_string(l).ok());
    let dialog = |cx: &mut TestAppContext| p.read_with(cx, |p, _| p.test_dialog());

    open(cx);
    wait_until(cx, "the local copy", |cx| shown(cx).as_deref() == Some("one\n"));

    // Changed on the server, with the same size and within the same second:
    // opening again shows it, and nothing is uploaded or asked.
    std::fs::write(&remote, "two\n").unwrap();
    open(cx);
    wait_until(cx, "the server's version", |cx| shown(cx).as_deref() == Some("two\n"));
    settle(cx);
    assert_eq!((on_server().as_str(), dialog(cx)), ("two\n", ""));

    // The local copy was deleted: it is downloaded again, and saves upload.
    std::fs::remove_file(local(cx).unwrap()).unwrap();
    open(cx);
    wait_until(cx, "a new local copy", |cx| shown(cx).as_deref() == Some("two\n"));
    std::fs::write(local(cx).unwrap(), "mine\n").unwrap();
    wait_until(cx, "the upload on save", |_| on_server() == "mine\n");
    settle(cx);

    // Both changed: a save asks; cancelled, opening asks which one to open.
    std::fs::write(&remote, "theirs\n").unwrap();
    std::fs::write(local(cx).unwrap(), "mine again\n").unwrap();
    wait_until(cx, "the question on save", |cx| dialog(cx) == "changed");
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("file-cancel", cx);
    })
    .unwrap();
    open(cx);
    wait_until(cx, "the question on open", |cx| dialog(cx) == "stale");
    assert_eq!(shown(cx).as_deref(), Some("mine again\n"), "nothing replaced yet");
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("file-mine", cx);
    })
    .unwrap();
    settle(cx);
    assert_eq!((shown(cx).as_deref(), on_server().as_str()), (Some("mine again\n"), "theirs\n"), "mine is kept");
    open(cx);
    wait_until(cx, "the question on open", |cx| dialog(cx) == "stale");
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        w.click("file-ok", cx);
    })
    .unwrap();
    wait_until(cx, "the server's version", |cx| shown(cx).as_deref() == Some("theirs\n"));
    settle(cx);
    assert_eq!((on_server().as_str(), dialog(cx)), ("theirs\n", ""));
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
#[ignore]
fn e2e_same_named_files_in_two_tabs_stay_apart(cx: &mut TestAppContext) {
    let base = std::env::current_dir().unwrap().join("target").join("test_home").join("twins");
    let _ = std::fs::remove_dir_all(&base);
    for d in ["a", "b"] {
        std::fs::create_dir_all(base.join(d)).unwrap();
        std::fs::write(base.join(d).join("same.conf"), format!("from {d}\n")).unwrap();
    }
    let (_win, app, dir) = file_tabs(cx, 2);
    let mut locals = vec![];
    for (i, d) in ["a", "b"].into_iter().enumerate() {
        let p = app.read_with(cx, |a, _| a.tabs[i].files.clone().unwrap());
        p.update(cx, |p, cx| p.test_open(&format!("twins/{d}/same.conf"), cx));
        wait_until(cx, "the local copy", |cx| p.read_with(cx, |p, _| p.test_edit("same.conf")).is_some());
        locals.push(p.read_with(cx, |p, _| p.test_edit("same.conf")).unwrap());
    }
    settle(cx);
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).unwrap();
    assert_eq!(read(base.join("a").join("same.conf")), "from a\n", "the other tab's file was uploaded here");
    assert_eq!(read(base.join("b").join("same.conf")), "from b\n");
    assert_ne!(locals[0], locals[1], "each tab has its own copy");
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn a_tab_can_be_named_without_touching_the_config(cx: &mut TestAppContext) {
    let (win, app) = open_app(cx, &[WEB]);
    for _ in 0..3 {
        cx.update_window(win.into(), |_, w, cx| {
            w.press("ctrl-shift-t", cx);
            w.render_frame(cx);
            w.click(("server", 1u64), cx);
        })
        .unwrap();
    }
    let config = |cx: &mut TestAppContext| {
        let dir = app.read_with(cx, |a, _| a.ssh_dir.clone());
        std::fs::read_to_string(dir.join("config")).unwrap()
    };
    let before = config(cx);
    let titles = |cx: &mut TestAppContext| app.read_with(cx, |a, _| a.tabs.iter().map(|t| a.tab_title(t)).collect::<Vec<_>>());
    assert_eq!(titles(cx), ["web (1)", "web (2)", "web (3)"]);
    let ids: Vec<u64> = app.read_with(cx, |a, _| a.tabs.iter().map(|t| t.id).collect());
    let name = |cx: &mut TestAppContext, i: usize, text: &str, key: &str| {
        cx.update_window(win.into(), |_, w, cx| {
            w.render_frame(cx);
            w.double_click(("tab", ids[i]), cx);
            w.render_frame(cx);
            assert!(focused(w, "tab-name"));
            // The old name is selected: typing replaces it.
            w.input(text, cx);
            w.press(key, cx);
        })
        .unwrap();
        cx.update_window(win.into(), |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("tab-name").is_none(), "the field closes");
            assert!(focused(w, "login-user"), "the tab has the keyboard again");
        })
        .unwrap();
    };
    name(cx, 0, "logs of prod", "enter");
    assert_eq!(titles(cx), ["logs of prod", "web (1)", "web (2)"]);
    // Escape keeps the old name, and so does an unchanged one.
    name(cx, 0, "nope", "escape");
    name(cx, 1, "web (1)", "enter");
    app.read_with(cx, |a, _| assert!(a.tabs[1].name.is_none(), "a number is not a name"));
    // Ctrl+Shift+L names the tab shown; clicking elsewhere keeps the name.
    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-shift-l", cx);
        w.render_frame(cx);
        w.input("notes", cx);
        w.click(("tab", ids[2]), cx);
    })
    .unwrap();
    cx.update_window(win.into(), |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("tab-name").is_none());
    })
    .unwrap();
    assert_eq!(titles(cx), ["logs of prod", "notes", "web"]);
    // An empty name goes back to the server's.
    cx.update_window(win.into(), |_, w, cx| {
        w.double_click(("tab", ids[0]), cx);
        w.render_frame(cx);
        w.press("backspace", cx);
        w.press("enter", cx);
    })
    .unwrap();
    assert_eq!(titles(cx), ["web (1)", "notes", "web (2)"]);
    // Home has no name to change.
    cx.update_window(win.into(), |_, w, cx| {
        w.press("ctrl-shift-t", cx);
        w.press("ctrl-shift-l", cx);
        w.render_frame(cx);
        assert!(w.try_find("tab-name").is_none());
    })
    .unwrap();
    assert_eq!(config(cx), before, "the SSH config is untouched");
}

#[gpui_kit::test]
#[ignore]
fn e2e_home_and_terminal_folder_buttons(cx: &mut TestAppContext) {
    let (win, app, dir) = file_tabs(cx, 1);
    let p = pane(&app, cx);
    let root = |cx: &mut TestAppContext| p.read_with(cx, |p, _| p.test_root());
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(win.into(), |_, w, cx| {
            w.render_frame(cx);
            w.click(id, cx);
        })
        .unwrap()
    };
    let home = root(cx);
    click(cx, "files-up");
    assert_ne!(root(cx), home);
    click(cx, "files-home");
    assert_eq!(root(cx), home);

    // Nothing to go by: it says so and stays.
    click(cx, "files-terminal");
    wait_until(cx, "the note", |cx| p.read_with(cx, |p, _| p.test_note()).starts_with("Could not tell"));
    assert_eq!(root(cx), home);

    // The test server has no Linux /proc, so this goes by the shell's report.
    run_in_tab(cx, win, &app, 0, "Write-Host -NoNewline \"$([char]27)]7;file://box/c/Users$([char]7)\"; echo (6000+54)", "6054");
    assert_eq!(root(cx), home, "it moves only when asked");
    click(cx, "files-terminal");
    wait_until(cx, "the terminal's folder", |cx| root(cx) == "/c/Users");
    assert!(!p.read_with(cx, |p, _| p.test_following()));
    let _ = std::fs::remove_dir_all(&dir);
}
