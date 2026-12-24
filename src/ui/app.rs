//! The main window: title bar, Home and the open tabs on the left, the
//! current one in the middle, a thin status line at the bottom. Home lists
//! the saved servers; picking one opens a new tab.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Sizable as _, TitleBar};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;
use tokio::sync::{mpsc, oneshot};
use zeroize::Zeroizing;

use crate::ssh::{self, Input as SshInput, SecretKind, SessionEvent, Target};
use crate::stats::health::{self, Health};
use crate::stats::{self, Stats, StatsEvent};
use crate::sshconfig::{self, Server};
use crate::terminal::{Size, Terminal};
use crate::ui::files_pane::{FilePane, FilesEvent};
use crate::ui::terminal_view::{TerminalEvent, TerminalView};
use crate::ui::tokens::{self as t, c};
use crate::ui::{button, CloseTab, Dismiss, EditServer, FindServer, NewServer, NewTab, NextTab, PrevTab, RenameTab, ToggleFiles};

enum Stage {
    /// Asks for the user, and a password or key passphrase when keys alone
    /// are not enough.
    Login { user: Entity<InputState>, secret: Entity<InputState>, kind: SecretKind, error: Option<String> },
    Connecting(&'static str),
    HostKey { key_type: String, fingerprint: String, reply: Option<oneshot::Sender<bool>> },
    Failed { title: String, detail: String },
    Live,
    Closed(String),
}

/// One tab: one SSH session. Tabs keep running when another one is shown.
struct Tab {
    id: u64,
    server: Server,
    /// The user this tab signs in as (set when connecting).
    user: String,
    stage: Stage,
    input: Option<mpsc::UnboundedSender<SshInput>>,
    view: Option<Entity<TerminalView>>,
    /// The signed-in connection, once live.
    remote: Option<ssh::Remote>,
    /// The file pane, made when the session goes live.
    files: Option<Entity<FilePane>>,
    /// The latest stats reading; `None` hides the bar.
    stats: Option<Stats>,
    /// A followed log rather than a shell: its label in the left pane.
    title: Option<String>,
    /// The user's name for this tab. It is kept nowhere else and goes with
    /// the tab.
    name: Option<String>,
    _stats_task: Option<Task<()>>,
    _tasks: Vec<Task<()>>,
    _subs: Vec<Subscription>,
}

impl Drop for Tab {
    fn drop(&mut self) {
        if let Some(tx) = &self.input {
            let _ = tx.send(SshInput::Close);
        }
    }
}

/// An entry in the left pane, in its order. Home is always the first entry
/// and the only Home. Session tabs keep their state in `AppView::tabs`.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Slot {
    Home(u64),
    Session(u64),
}

impl Slot {
    fn id(self) -> u64 {
        match self {
            Slot::Home(id) | Slot::Session(id) => id,
        }
    }
}

/// The name of a tab being typed in the left pane.
struct Renaming {
    tab: u64,
    input: Entity<InputState>,
    _sub: Subscription,
}

/// The form for a new server, or for editing one (`editing` holds its id).
struct ServerForm {
    editing: Option<i64>,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

pub struct AppView {
    db_path: PathBuf,
    /// Holds `config` (the saved servers), `known_hosts` and the default keys.
    ssh_dir: PathBuf,
    /// Saved servers keep their id while the app runs, keyed by Host name.
    alias_ids: HashMap<String, i64>,
    next_saved: i64,
    /// A problem writing the SSH config, shown under the list.
    notice: Option<String>,
    /// Servers from the SSH config.
    servers: Vec<Server>,
    /// Connections opened without saving get negative ids. They live only
    /// in their tabs.
    next_unsaved: i64,
    /// The Home search box.
    search: Entity<InputState>,
    form: Option<ServerForm>,
    renaming: Option<Renaming>,
    /// The left pane, in order: Home, then the session tabs.
    slots: Vec<Slot>,
    /// The session tabs' state.
    tabs: Vec<Tab>,
    /// Index into `slots`.
    active: usize,
    next_tab: u64,
    grid: (usize, usize),
    focus: FocusHandle,
    /// The file pane shows on the right of sessions (Ctrl+Shift+E).
    files_open: bool,
    /// File panes list hidden files.
    show_hidden: bool,
    /// Saved servers with health checks switched on, by Host name.
    health_on: HashSet<String>,
    health: HashMap<String, Health>,
    schedule: health::Schedule,
    _subs: Vec<Subscription>,
    _watcher: Option<notify::RecommendedWatcher>,
}

/// Case-insensitive subsequence match, used for the server search.
pub fn fuzzy(needle: &str, hay: &str) -> bool {
    let mut it = hay.chars().flat_map(char::to_lowercase);
    needle
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|c| !c.is_whitespace())
        .all(|n| it.any(|h| h == n))
}

/// Parses `[user@]host[:port]` typed into the search box. IPv6 goes in brackets.
pub fn parse_target(s: &str) -> Option<(String, String, u16)> {
    let s = s.trim();
    if s.is_empty() || s.contains(char::is_whitespace) {
        return None;
    }
    let (user, rest) = match s.rsplit_once('@') {
        Some((u, r)) => (u.to_string(), r),
        None => (String::new(), s),
    };
    let (host, port) = if let Some(r) = rest.strip_prefix('[') {
        let (h, after) = r.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if after.is_empty() => 22,
            None => return None,
        };
        (h.to_string(), port)
    } else if rest.matches(':').count() == 1 {
        let (h, p) = rest.split_once(':')?;
        (h.to_string(), p.parse().ok()?)
    } else {
        (rest.to_string(), 22)
    };
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((user, host, port))
}

/// A name that can stand alone on a `Host` line.
fn valid_alias(name: &str) -> bool {
    !name.is_empty() && !name.contains(|c: char| c.is_whitespace() || "*?!#\"".contains(c))
}

fn server_address(s: &Server) -> String {
    let host = if s.port == 22 { s.host.clone() } else { format!("{}:{}", s.host, s.port) };
    if s.user.is_empty() { host } else { format!("{}@{}", s.user, host) }
}

impl AppView {
    pub fn new(db_path: PathBuf, ssh_dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search or user@host"));
        let subs = vec![cx.subscribe_in(&search, window, |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => {
                if let Some(s) = this.filtered(cx).first().cloned() {
                    this.open(s, window, cx);
                } else if let Some((user, host, port)) = parse_target(&this.search.read(cx).value()) {
                    // Nothing saved matches: connect there without saving.
                    this.connect_new(user, host, port, window, cx);
                }
            }
            _ => {}
        })];
        let focus = cx.focus_handle();
        // Something must hold focus for the window shortcuts to arrive. The
        // app opens on a Home tab, so that is its search box.
        search.update(cx, |s, cx| s.focus(window, cx));
        let mut this = Self {
            db_path,
            ssh_dir,
            alias_ids: HashMap::new(),
            next_saved: 1,
            notice: None,
            servers: vec![],
            next_unsaved: -1,
            search,
            form: None,
            renaming: None,
            slots: vec![Slot::Home(1)],
            tabs: vec![],
            active: 0,
            next_tab: 2,
            grid: (0, 0),
            focus,
            files_open: false,
            show_hidden: true,
            health_on: HashSet::new(),
            health: HashMap::new(),
            schedule: health::Schedule::default(),
            _subs: subs,
            _watcher: None,
        };
        this.reload();
        if let Ok(store) = crate::store::Store::open(this.db_path.clone()) {
            this.show_hidden = store.setting("files.hidden").as_deref() != Some("0");
            this.files_open = store.setting("files.open").as_deref() == Some("1");
            for s in &this.servers {
                if store.setting(&format!("health.{}", s.name)).as_deref() == Some("1") {
                    this.health_on.insert(s.name.clone());
                }
            }
        }
        this
    }

    // ---- Health in the server list ----

    /// Runs health checks in the background for the servers that have them
    /// switched on. Off by default.
    pub fn start_health(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            loop {
                if this.update(cx, |app, cx| app.health_tick(cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_secs(5)).await;
            }
        })
        .detach();
    }

    fn health_tick(&mut self, cx: &mut Context<Self>) {
        let enabled: Vec<String> =
            self.servers.iter().filter(|s| self.health_on.contains(&s.name)).map(|s| s.name.clone()).collect();
        let now = std::time::Instant::now();
        for name in self.schedule.due(&enabled, now) {
            let Some(s) = self.servers.iter().find(|s| s.name == name) else { continue };
            let target = Target { host: s.host.clone(), port: s.port, user: s.user.clone() };
            let job = crate::runtime().spawn(health::check(
                target,
                s.identities.clone(),
                Some(self.ssh_dir.join("known_hosts")),
                self.db_path.clone(),
            ));
            cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                let h = job.await.unwrap_or(Health::Down("The check stopped.".into()));
                let _ = this.update(cx, |app, cx| {
                    app.schedule.done(&name, !matches!(h, Health::Down(_)), std::time::Instant::now());
                    if app.health_on.contains(&name) {
                        app.health.insert(name, h);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn toggle_health(&mut self, name: String, cx: &mut Context<Self>) {
        let on = !self.health_on.contains(&name);
        if on {
            self.health_on.insert(name.clone());
            self.schedule.forget(&name);
        } else {
            self.health_on.remove(&name);
            self.health.remove(&name);
        }
        if let Ok(store) = crate::store::Store::open(self.db_path.clone()) {
            let _ = store.set_setting(&format!("health.{name}"), on.then_some("1"));
        }
        cx.notify();
    }

    // ---- Files ----

    fn toggle_files(&mut self, _: &ToggleFiles, window: &mut Window, cx: &mut Context<Self>) {
        self.files_open = !self.files_open;
        if let Ok(store) = crate::store::Store::open(self.db_path.clone()) {
            let _ = store.set_setting("files.open", Some(if self.files_open { "1" } else { "0" }));
        }
        match self.active_tab().and_then(|t| t.files.clone()) {
            Some(pane) if self.files_open => {
                pane.update(cx, |p, cx| p.ensure_started(cx));
                let f = pane.read(cx).focus.clone();
                f.focus(window, cx);
            }
            _ => self.focus_active(window, cx),
        }
        cx.notify();
    }

    /// Shows or hides hidden files in every session, and remembers it.
    fn set_show_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_hidden = show;
        if let Ok(store) = crate::store::Store::open(self.db_path.clone()) {
            let _ = store.set_setting("files.hidden", Some(if show { "1" } else { "0" }));
        }
        for pane in self.tabs.iter().filter_map(|t| t.files.clone()) {
            pane.update(cx, |p, cx| p.set_show_hidden(show, cx));
        }
    }

    /// Follows a remote file in a new tab, on the same connection.
    fn follow_log(&mut self, from: u64, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(src) = self.tabs.iter().find(|t| t.id == from) else { return };
        let Some(remote) = src.remote.clone() else { return };
        let (server, user) = (src.server.clone(), src.user.clone());
        let id = self.next_tab;
        self.next_tab += 1;
        let (cols, rows) = if self.grid.0 > 0 { self.grid } else { (120, 34) };
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(16);
        let terminal = Terminal::new(Size { cols, rows, cell_w: 8, cell_h: 18 }, in_tx.clone());
        terminal.spawn_parser(out_rx);
        let cmd = format!("tail -n 500 -F -- {}", crate::files::sh_quote(&path));
        let job = crate::runtime().spawn(async move { remote.terminal(cmd, cols as u32, rows as u32, in_rx, out_tx).await });
        let view = cx.new(|cx| TerminalView::new(terminal, in_tx.clone(), cx));
        let sub = cx.subscribe(&view, |this, _, ev: &TerminalEvent, _| {
            if let TerminalEvent::Resized(c, r) = ev {
                this.grid = (*c, *r);
            }
        });
        let ended = cx.spawn_in(window, async move |this, cx| {
            let reason = job.await.unwrap_or_default();
            let _ = this.update_in(cx, |app, _, cx| {
                if let Some(tab) = app.tab_mut(id) {
                    tab.stage = Stage::Closed(if reason == "Disconnected." { "Stopped following.".into() } else { reason });
                    if let Some(v) = &tab.view {
                        v.update(cx, |v, cx| {
                            v.live = false;
                            cx.notify();
                        });
                    }
                }
                cx.notify();
            });
        });
        self.tabs.push(Tab {
            id,
            server,
            user,
            stage: Stage::Live,
            input: Some(in_tx),
            view: Some(view),
            remote: None,
            files: None,
            stats: None,
            title: Some(format!("tail {}", crate::files::file_name(&path))),
            name: None,
            _stats_task: None,
            _tasks: vec![ended],
            _subs: vec![sub],
        });
        self.slots.push(Slot::Session(id));
        self.activate(self.slots.len() - 1, window, cx);
    }

    /// The session is live: make its file pane and start its stats loop.
    fn session_live(&mut self, tab_id: u64, remote: ssh::Remote, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return };
        let Some(input) = tab.input.clone() else { return };
        let show_hidden = self.show_hidden;
        let pane = cx.new(|cx| FilePane::new(remote.clone(), input, show_hidden, cx));
        let sub = cx.subscribe_in(&pane, window, move |this, _, ev: &FilesEvent, window, cx| match ev {
            FilesEvent::FollowLog(path) => this.follow_log(tab_id, path.clone(), window, cx),
            FilesEvent::ShowHidden(show) => this.set_show_hidden(*show, cx),
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        crate::runtime().spawn(stats::run(remote.clone(), tx));
        let stats_task = cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            while let Some(ev) = rx.recv().await {
                let r = this.update(cx, |app, cx| {
                    if let Some(tab) = app.tab_mut(tab_id) {
                        tab.stats = match ev {
                            StatsEvent::Reading(s) => Some(s),
                            StatsEvent::Unavailable => None,
                        };
                    }
                    cx.notify();
                });
                if r.is_err() {
                    break;
                }
            }
        });
        let Some(tab) = self.tab_mut(tab_id) else { return };
        tab.remote = Some(remote);
        tab.files = Some(pane.clone());
        tab._stats_task = Some(stats_task);
        tab._subs.push(sub);
        if self.files_open && self.active_tab().is_some_and(|t| t.id == tab_id) {
            pane.update(cx, |p, cx| p.ensure_started(cx));
        }
    }

    /// Reloads the list when the SSH config changes on disk, for example
    /// after editing it by hand.
    pub fn watch_config(&mut self, cx: &mut Context<Self>) {
        use notify::Watcher as _;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok_and(|e| e.paths.iter().any(|p| p.file_name().is_some_and(|n| n == "config"))) {
                let _ = tx.send(());
            }
        });
        let Ok(mut watcher) = watcher else { return };
        if watcher.watch(&self.ssh_dir, notify::RecursiveMode::NonRecursive).is_err() {
            return;
        }
        self._watcher = Some(watcher);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            while rx.recv().await.is_some() {
                while rx.try_recv().is_ok() {}
                if this.update(cx, |this, cx| {
                    this.reload();
                    cx.notify();
                })
                .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn filtered(&self, cx: &App) -> Vec<Server> {
        let q = self.search.read(cx).value().to_string();
        if q.trim().is_empty() {
            return self.servers.clone();
        }
        self.servers
            .iter()
            .filter(|s| fuzzy(&q, &format!("{} {} {}", s.name, s.host, s.user)))
            .cloned()
            .collect()
    }

    /// Reloads the server list and refreshes the copies the tabs hold.
    fn reload(&mut self) {
        let text = sshconfig::read(&self.ssh_dir);
        self.servers = sshconfig::entries(&text)
            .iter()
            .map(|e| {
                let id = *self.alias_ids.entry(e.alias.clone()).or_insert_with(|| {
                    self.next_saved += 1;
                    self.next_saved - 1
                });
                e.to_server(id, &self.ssh_dir)
            })
            .collect();
        for tab in &mut self.tabs {
            if let Some(s) = self.servers.iter().find(|s| s.id == tab.server.id) {
                tab.server = s.clone();
            }
        }
    }

    fn active_slot(&self) -> Option<Slot> {
        self.slots.get(self.active).copied()
    }

    /// The session shown now, if the current tab is one.
    fn active_tab(&self) -> Option<&Tab> {
        match self.active_slot()? {
            Slot::Session(id) => self.tabs.iter().find(|t| t.id == id),
            Slot::Home(_) => None,
        }
    }

    fn home_active(&self) -> bool {
        matches!(self.active_slot(), Some(Slot::Home(_)))
    }

    /// Shows Home with an empty search.
    fn show_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.home_active() {
            self.search.update(cx, |s, cx| s.set_value("", window, cx));
        }
        self.activate(0, window, cx);
    }

    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    // ---- Shortcuts ----

    fn find_server(&mut self, _: &FindServer, window: &mut Window, cx: &mut Context<Self>) {
        self.show_home(window, cx);
    }

    fn new_server(&mut self, _: &NewServer, window: &mut Window, cx: &mut Context<Self>) {
        self.show_form(None, window, cx);
    }

    fn edit_server(&mut self, _: &EditServer, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = self.active_tab().map(|t| t.server.clone()) {
            self.show_form(Some(s), window, cx);
        }
    }

    fn new_tab_action(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        self.show_home(window, cx);
    }

    fn rename_tab_action(&mut self, _: &RenameTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.active_tab().map(|t| t.id) {
            self.start_rename(id, window, cx);
        }
    }

    // ---- Naming tabs ----

    fn start_rename(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_rename(true, cx);
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else { return };
        let now = self.tab_title(tab);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(tab.server.name.clone()).default_value(now));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::PressEnter { .. } => {
                this.finish_rename(true, cx);
                this.focus_active(window, cx);
            }
            InputEvent::Blur => this.finish_rename(true, cx),
            _ => {}
        });
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            // Typing replaces the old name.
            s.select_all(window, cx);
        });
        self.renaming = Some(Renaming { tab: id, input, _sub: sub });
        cx.notify();
    }

    /// Ends naming a tab. An empty name goes back to the server's.
    fn finish_rename(&mut self, keep: bool, cx: &mut Context<Self>) {
        let Some(r) = self.renaming.take() else { return };
        let typed = r.input.read(cx).value().trim().to_string();
        let shown = self.tabs.iter().find(|t| t.id == r.tab).map(|t| self.tab_title(t));
        if keep && shown.is_some_and(|s| s != typed) {
            if let Some(tab) = self.tab_mut(r.tab) {
                tab.name = (!typed.is_empty()).then_some(typed);
            }
        }
        cx.notify();
    }

    fn cancel_rename(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_rename(false, cx);
        self.focus_active(window, cx);
    }

    /// What the left pane calls a tab: the user's name, the followed log, or
    /// the server. Several unnamed tabs to one server are numbered.
    fn tab_title(&self, tab: &Tab) -> String {
        if let Some(t) = tab.name.as_ref().or(tab.title.as_ref()) {
            return t.clone();
        }
        let same: Vec<u64> = self
            .slots
            .iter()
            .filter_map(|s| self.tabs.iter().find(|t| *s == Slot::Session(t.id)))
            .filter(|t| t.server.id == tab.server.id && t.title.is_none() && t.name.is_none())
            .map(|t| t.id)
            .collect();
        match same.iter().position(|x| *x == tab.id) {
            Some(n) if same.len() > 1 => format!("{} ({})", tab.server.name, n + 1),
            _ => tab.server.name.clone(),
        }
    }

    fn close_tab_action(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(slot) = self.active_slot() {
            self.close_tab(slot.id(), window, cx);
        }
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.slots.len();
        if n > 0 {
            self.activate((self.active + 1) % n, window, cx);
        }
    }

    fn prev_tab(&mut self, _: &PrevTab, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.slots.len();
        if n > 0 {
            self.activate((self.active + n - 1) % n, window, cx);
        }
    }

    fn dismiss_form(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        self.form = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    // ---- Adding and editing servers ----

    fn show_form(&mut self, editing: Option<Server>, window: &mut Window, cx: &mut Context<Self>) {
        let mk = |ph: &str, value: String, window: &mut Window, cx: &mut Context<Self>| {
            let ph = ph.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(ph).default_value(value))
        };
        let e = editing.as_ref();
        let name = mk("Name", e.map(|s| s.name.clone()).unwrap_or_default(), window, cx);
        let host = mk("Host or IP", e.map(|s| s.host.clone()).unwrap_or_default(), window, cx);
        let port = mk("Port", e.map(|s| s.port.to_string()).unwrap_or_else(|| "22".into()), window, cx);
        let user = mk("User (optional)", e.map(|s| s.user.clone()).unwrap_or_default(), window, cx);
        let mut subs = vec![];
        for st in [&name, &host, &port, &user] {
            subs.push(cx.subscribe_in(st, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.save_form(window, cx);
                }
            }));
        }
        let first = if editing.is_some() { &name } else { &host };
        first.update(cx, |s, cx| s.focus(window, cx));
        self.form = Some(ServerForm { editing: editing.map(|s| s.id), name, host, port, user, error: None, _subs: subs });
        cx.notify();
    }

    fn save_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.form.as_mut() else { return };
        let host = form.host.read(cx).value().trim().to_string();
        let user = form.user.read(cx).value().trim().to_string();
        let name = form.name.read(cx).value().trim().to_string();
        let port_s = form.port.read(cx).value().trim().to_string();
        let port: Option<u16> = if port_s.is_empty() { Some(22) } else { port_s.parse().ok().filter(|p| *p > 0) };
        let error = if host.is_empty() {
            Some("Enter a host or IP address.")
        } else if host.contains(char::is_whitespace) {
            Some("The host cannot contain spaces.")
        } else if user.contains(char::is_whitespace) {
            Some("The user cannot contain spaces.")
        } else if port.is_none() {
            Some("The port must be a number from 1 to 65535.")
        } else {
            None
        };
        if let Some(e) = error {
            form.error = Some(e.into());
            cx.notify();
            return;
        }
        let name = if name.is_empty() { host.clone() } else { name };
        let port = port.unwrap();
        let editing = form.editing;
        if editing.is_some_and(|id| id > 0) {
            let old = self.servers.iter().find(|s| Some(s.id) == editing).map(|s| s.name.clone()).unwrap_or_default();
            let problem = if !valid_alias(&name) {
                Some("The name is the Host name in your SSH config, so it cannot contain spaces or * ? ! characters.".to_string())
            } else if name != old && self.alias_ids.contains_key(&name) && self.servers.iter().any(|s| s.name == name) {
                Some(format!("{name} is already in your SSH config."))
            } else {
                None
            };
            if let Some(p) = problem {
                if let Some(f) = self.form.as_mut() {
                    f.error = Some(p);
                }
                cx.notify();
                return;
            }
        }
        let Some(form) = self.form.as_mut() else { return };
        let result = match form.editing {
            // A new connection is not saved; pin it to keep it.
            None => {
                self.form = None;
                self.connect_new(user, host, port, window, cx);
                return;
            }
            Some(id) if id < 0 => {
                for tab in self.tabs.iter_mut().filter(|t| t.server.id == id) {
                    tab.server.name = name.clone();
                    tab.server.host = host.clone();
                    tab.server.port = port;
                    tab.server.user = user.clone();
                }
                Ok(())
            }
            Some(id) => {
                let old = self.servers.iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_default();
                let text = sshconfig::read(&self.ssh_dir);
                sshconfig::update_host(&text, &old, &name, &host, port, &user)
                    .and_then(|t| sshconfig::write(&self.ssh_dir, &t).map_err(|e| format!("Could not write the SSH config: {e}")))
                    .map(|_| {
                        self.alias_ids.remove(&old);
                        self.alias_ids.insert(name.clone(), id);
                    })
            }
        };
        match result {
            Ok(()) => {
                self.form = None;
                self.reload();
                self.focus_active(window, cx);
            }
            Err(e) => {
                if let Some(f) = self.form.as_mut() {
                    f.error = Some(e);
                }
            }
        }
        cx.notify();
    }

    /// Opens a tab to a server that is not saved. Pin the tab to save it.
    fn connect_new(&mut self, user: String, host: String, port: u16, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_unsaved;
        self.next_unsaved -= 1;
        let identities = sshconfig::default_identities(&self.ssh_dir);
        let server = Server { id, name: host.clone(), host, port, user, identities };
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
        self.form = None;
        self.new_tab(server, window, cx);
    }

    /// Saves an open connection to the SSH config.
    fn pin(&mut self, id: i64, cx: &mut Context<Self>) {
        if id > 0 {
            return;
        }
        let Some(s) = self.tabs.iter().find(|t| t.server.id == id).map(|t| t.server.clone()) else { return };
        // The name becomes a Host line, so it must be one word and unique.
        let base: String = s.name.chars().map(|c| if c.is_whitespace() || "*?!".contains(c) { '-' } else { c }).collect();
        let taken = |a: &str| self.servers.iter().any(|x| x.id > 0 && x.name == a);
        let mut alias = base.clone();
        let mut n = 2;
        while taken(&alias) {
            alias = format!("{base}-{n}");
            n += 1;
        }
        let text = sshconfig::read(&self.ssh_dir);
        let new = sshconfig::add_host(&text, &alias, &s.host, s.port, &s.user);
        if let Err(e) = sshconfig::write(&self.ssh_dir, &new) {
            self.notice = Some(format!("Could not write the SSH config: {e}"));
            cx.notify();
            return;
        }
        self.notice = None;
        let new_id = self.next_saved;
        self.next_saved += 1;
        self.alias_ids.insert(alias, new_id);
        self.retarget(id, new_id);
        self.reload();
        cx.notify();
    }

    /// The × on a saved server: it leaves the SSH config. Its open tabs stay,
    /// as connections that are not saved.
    fn remove_server(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.as_ref().is_some_and(|f| f.editing == Some(id)) {
            self.form = None;
        }
        if id < 0 {
            let open: Vec<u64> = self.tabs.iter().filter(|t| t.server.id == id).map(|t| t.id).collect();
            for tab in open {
                self.close_tab(tab, window, cx);
            }
        } else {
            let name = self.servers.iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_default();
            let text = sshconfig::read(&self.ssh_dir);
            let result = sshconfig::remove_host(&text, &name)
                .and_then(|t| sshconfig::write(&self.ssh_dir, &t).map_err(|e| format!("Could not write the SSH config: {e}")));
            if let Err(e) = result {
                self.notice = Some(e);
                cx.notify();
                return;
            }
            self.notice = None;
            self.alias_ids.remove(&name);
            if self.tabs.iter().any(|t| t.server.id == id) {
                let new_id = self.next_unsaved;
                self.next_unsaved -= 1;
                self.retarget(id, new_id);
            }
        }
        self.reload();
        cx.notify();
    }

    fn retarget(&mut self, from: i64, to: i64) {
        for tab in &mut self.tabs {
            if tab.server.id == from {
                tab.server.id = to;
            }
        }
        if let Some(f) = self.form.as_mut() {
            if f.editing == Some(from) {
                f.editing = Some(to);
            }
        }
    }

    // ---- Tabs ----

    /// Opens saved servers by name at start, for repeatable performance
    /// runs (`SHUTTLE_OPEN=web,web,db`). Unknown names are skipped.
    pub fn open_named(&mut self, names: &str, window: &mut Window, cx: &mut Context<Self>) {
        for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if let Some(s) = self.servers.iter().find(|s| s.name == name).cloned() {
                self.new_tab(s, window, cx);
            }
        }
    }

    /// Opens a session to the server. Opening one again gives another tab.
    fn open(&mut self, server: Server, window: &mut Window, cx: &mut Context<Self>) {
        self.form = None;
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
        self.new_tab(server, window, cx);
    }

    fn new_tab(&mut self, server: Server, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_tab;
        self.next_tab += 1;
        let known_user = !server.user.is_empty();
        let (stage, subs) = if known_user {
            (Stage::Connecting("Connecting"), vec![])
        } else {
            self.login_stage(id, &server, "", SecretKind::Password { keys_tried: false }, None, window, cx)
        };
        self.tabs.push(Tab {
            id,
            user: server.user.clone(),
            server,
            stage,
            input: None,
            view: None,
            remote: None,
            files: None,
            stats: None,
            title: None,
            name: None,
            _stats_task: None,
            _tasks: vec![],
            _subs: subs,
        });
        // New tabs go at the end of the list.
        self.slots.push(Slot::Session(id));
        self.activate(self.slots.len() - 1, window, cx);
        if known_user {
            // The user is known: sign in with the keys straight away.
            self.start_session(id, None, None, window, cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn login_stage(
        &mut self,
        tab: u64,
        server: &Server,
        user: &str,
        kind: SecretKind,
        error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Stage, Vec<Subscription>) {
        let has_key = server.identities.iter().any(|p| p.is_file());
        let placeholder = match &kind {
            SecretKind::Password { keys_tried: false } if has_key => "Password (empty: use your key)".to_string(),
            SecretKind::Password { .. } => "Password".to_string(),
            SecretKind::Passphrase { key, .. } => format!("Passphrase for {key}"),
        };
        let user = if user.is_empty() { server.user.clone() } else { user.to_string() };
        let user_in = cx.new(|cx| InputState::new(window, cx).placeholder("User").default_value(user));
        let secret = cx.new(|cx| InputState::new(window, cx).masked(!cfg!(feature = "gui-test")).placeholder(placeholder));
        let secret_for_user = secret.clone();
        let subs = vec![
            cx.subscribe_in(&user_in, window, move |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.connect(tab, window, cx);
                }
                let _ = &secret_for_user;
            }),
            cx.subscribe_in(&secret, window, move |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.connect(tab, window, cx);
                }
            }),
        ];
        (Stage::Login { user: user_in, secret, kind, error }, subs)
    }

    fn activate(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_rename(true, cx);
        if i < self.slots.len() {
            self.active = i;
        }
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Puts focus where typing makes sense for the current tab.
    fn focus_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.home_active() {
            self.search.update(cx, |s, cx| s.focus(window, cx));
            return;
        }
        match self.active_tab().map(|t| (&t.stage, &t.view)) {
            Some((Stage::Login { user, secret, .. }, _)) => {
                let target = if user.read(cx).value().trim().is_empty() { user.clone() } else { secret.clone() };
                target.update(cx, |s, cx| s.focus(window, cx));
            }
            Some((Stage::Live | Stage::Closed(_), Some(view))) => {
                let f = view.read(cx).focus.clone();
                f.focus(window, cx);
            }
            _ => self.focus.focus(window, cx),
        }
    }

    /// Closes a session tab and shows the next one, or the one before it;
    /// Home once none is left. Home itself does not close.
    fn close_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.slots.iter().position(|s| *s == Slot::Session(id)) else { return };
        self.slots.remove(i);
        self.tabs.retain(|t| t.id != id);
        if i < self.active {
            self.active -= 1;
        } else if i == self.active {
            self.active = i.min(self.slots.len() - 1);
        }
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Enter on the sign-in form.
    fn connect(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tab_mut(tab_id) else { return };
        let Stage::Login { user, secret, kind, error } = &mut tab.stage else { return };
        let user_name = user.read(cx).value().trim().to_string();
        let value = Zeroizing::new(secret.read(cx).value().to_string());
        let secret_needed = !matches!(kind, SecretKind::Password { keys_tried: false });
        let problem = if user_name.is_empty() {
            Some(("Type the user to sign in as.", user.clone()))
        } else if user_name.contains(char::is_whitespace) {
            Some(("The user cannot contain spaces.", user.clone()))
        } else if secret_needed && value.is_empty() {
            let msg = match kind {
                SecretKind::Passphrase { .. } => "Type the passphrase, then press Enter.",
                _ => "Type the password, then press Enter.",
            };
            Some((msg, secret.clone()))
        } else {
            None
        };
        if let Some((msg, field)) = problem {
            *error = Some(msg.into());
            field.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
            return;
        }
        let is_passphrase = matches!(kind, SecretKind::Passphrase { .. });
        secret.update(cx, |s, cx| s.set_value("", window, cx));
        tab.user = user_name;
        let (password, passphrase) = match (value.is_empty(), is_passphrase) {
            (true, _) => (None, None),
            (false, true) => (None, Some(value)),
            (false, false) => (Some(value), None),
        };
        self.start_session(tab_id, password, passphrase, window, cx);
    }

    fn start_session(
        &mut self,
        tab_id: u64,
        password: Option<Zeroizing<String>>,
        passphrase: Option<Zeroizing<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let grid = if self.grid.0 > 0 { self.grid } else { (120, 34) };
        let db_path = self.db_path.clone();
        let known_hosts = Some(self.ssh_dir.join("known_hosts"));
        let Some(tab) = self.tab_mut(tab_id) else { return };
        let server = tab.server.clone();
        let user = tab.user.clone();

        let (cols, rows) = grid;
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(16);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let terminal = Terminal::new(Size { cols, rows, cell_w: 8, cell_h: 18 }, in_tx.clone());
        terminal.spawn_parser(out_rx);

        let params = ssh::Params {
            target: Target { host: server.host.clone(), port: server.port, user },
            password,
            passphrase,
            identities: server.identities.clone(),
            known_hosts,
            db_path,
            cols: cols as u32,
            rows: rows as u32,
        };
        crate::runtime().spawn(ssh::run(params, ev_tx, in_rx, out_tx));

        let view = cx.new(|cx| TerminalView::new(terminal, in_tx.clone(), cx));
        let sub = cx.subscribe(&view, move |this, _, ev: &TerminalEvent, cx| match ev {
            TerminalEvent::Resized(c, r) => this.grid = (*c, *r),
            TerminalEvent::Cwd(dir) => {
                if let Some(pane) = this.tabs.iter().find(|t| t.id == tab_id).and_then(|t| t.files.clone()) {
                    pane.update(cx, |p, cx| p.shell_moved(dir.clone(), cx));
                }
            }
        });
        let events = cx.spawn_in(window, async move |this, cx| {
            while let Some(ev) = ev_rx.recv().await {
                if this.update_in(cx, |app, window, cx| app.on_event(tab_id, ev, window, cx)).is_err() {
                    break;
                }
            }
        });

        let Some(tab) = self.tab_mut(tab_id) else { return };
        tab.stage = Stage::Connecting("Connecting");
        tab.input = Some(in_tx);
        tab.view = Some(view);
        tab._tasks = vec![events];
        tab._subs = vec![sub];
        self.focus_active(window, cx);
        cx.notify();
    }

    fn on_event(&mut self, tab_id: u64, ev: SessionEvent, window: &mut Window, cx: &mut Context<Self>) {
        let is_active = self.active_tab().is_some_and(|t| t.id == tab_id);
        if let SessionEvent::NeedSecret(kind) = ev {
            self.ask_secret(tab_id, kind, window, cx);
            return;
        }
        let Some(tab) = self.tab_mut(tab_id) else { return };
        let mut remember = None;
        let mut live = None;
        match ev {
            SessionEvent::NeedSecret(_) => {}
            SessionEvent::Stage(s) => tab.stage = Stage::Connecting(s),
            SessionEvent::HostKeyPrompt { key_type, fingerprint, reply } => {
                tab.stage = Stage::HostKey { key_type, fingerprint, reply: Some(reply) };
            }
            SessionEvent::Connected(remote) => {
                live = Some(remote);
                tab.stage = Stage::Live;
                if tab.user != tab.server.user {
                    remember = Some((tab.server.id, tab.user.clone()));
                }
            }
            SessionEvent::Failed { title, detail } => {
                tab.stage = Stage::Failed { title, detail };
                tab.view = None;
                tab.input = None;
            }
            SessionEvent::Closed { reason } => {
                tab.stage = Stage::Closed(reason);
                tab.stats = None;
                tab._stats_task = None;
                if let Some(v) = &tab.view {
                    v.update(cx, |v, cx| {
                        v.live = false;
                        cx.notify();
                    });
                }
            }
        }
        // An unsaved connection remembers the user it signed in as, so
        // pinning it saves the user too.
        if let Some((id, user)) = remember {
            if id < 0 {
                for t in self.tabs.iter_mut().filter(|t| t.server.id == id) {
                    t.server.user = user.clone();
                }
            }
        }
        if let Some(remote) = live {
            self.session_live(tab_id, remote, window, cx);
        }
        if is_active {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn answer_host_key(&mut self, trust: bool, cx: &mut Context<Self>) {
        let Some(Slot::Session(active)) = self.active_slot() else { return };
        if let Some(tab) = self.tab_mut(active) {
            if let Stage::HostKey { reply, .. } = &mut tab.stage {
                if let Some(r) = reply.take() {
                    let _ = r.send(trust);
                }
                tab.stage = Stage::Connecting(if trust { "Connecting" } else { "Cancelling" });
            }
        }
        cx.notify();
    }

    /// After a failed sign-in: back to the login prompt in the same tab.
    /// Keys were not enough: ask for a password or passphrase in the same tab.
    fn ask_secret(&mut self, tab_id: u64, kind: SecretKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else { return };
        let (server, user) = (tab.server.clone(), tab.user.clone());
        let error = match &kind {
            SecretKind::Password { keys_tried: true } => Some("The server did not accept your key. Type the password.".to_string()),
            SecretKind::Password { keys_tried: false } => Some("No key to sign in with. Type the password.".to_string()),
            SecretKind::Passphrase { key, wrong: false } => Some(format!("Your key {key} is protected. Type its passphrase.")),
            SecretKind::Passphrase { key, wrong: true } => Some(format!("That passphrase did not open {key}.")),
        };
        let (stage, subs) = self.login_stage(tab_id, &server, &user, kind, error, window, cx);
        if let Some(tab) = self.tab_mut(tab_id) {
            tab.input = None;
            tab.view = None;
            tab.stage = stage;
            tab._subs = subs;
        }
        if self.active_tab().is_some_and(|t| t.id == tab_id) {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    /// "Try again" after a failure: sign in again with the keys if the user
    /// is known, otherwise ask.
    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else { return };
        let (id, user, server) = (tab.id, tab.user.clone(), tab.server.clone());
        if !user.is_empty() {
            self.start_session(id, None, None, window, cx);
            return;
        }
        let (stage, subs) = self.login_stage(id, &server, &user, SecretKind::Password { keys_tried: false }, None, window, cx);
        if let Some(tab) = self.tab_mut(id) {
            tab.input = None;
            tab.view = None;
            tab._tasks.clear();
            tab.stage = stage;
            tab._subs = subs;
        }
        self.focus_active(window, cx);
        cx.notify();
    }

    fn on_root_mouse_down(&mut self, _: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if window.focused(cx).is_none() {
            self.focus.focus(window, cx);
        }
    }

    // ---- Rendering ----

    fn render_title_bar(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        TitleBar::new().bg(c(t::BG_APP)).border_color(c(t::BG_APP)).child(
            div()
                .flex()
                .items_center()
                .gap(t::SP_2)
                .h_full()
                .child(svg().path(crate::ui::LOGO).size(px(16.)).text_color(c(t::TEXT)))
                .child(div().text_size(t::TEXT_SM).text_color(c(t::TEXT_MUTED)).child("Shuttle")),
        )
    }

    /// The left pane: Home, then the open tabs in order.
    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut items = div().flex().flex_col().gap(px(2.)).px(t::SP_2).pt(t::SP_2);
        for (i, slot) in self.slots.iter().copied().enumerate() {
            // A thin line between Home and the open tabs.
            if i == 1 {
                items = items.child(div().mx(t::SP_3).my(t::SP_1).h(px(1.)).bg(c(t::HAIRLINE)));
            }
            let is_active = i == self.active;
            let id = slot.id();
            let session = match slot {
                Slot::Session(sid) => self.tabs.iter().find(|t| t.id == sid),
                Slot::Home(_) => None,
            };
            let (title, sub, dot, server_id) = match session {
                Some(tab) => {
                    let title = self.tab_title(tab);
                    let mut addr = tab.server.clone();
                    addr.user = tab.user.clone();
                    (title, Some(server_address(&addr)), Some(dot_color(&tab.stage)), Some(tab.server.id))
                }
                None => ("Home".to_string(), None, None, None),
            };
            let unsaved = server_id.is_some_and(|s| s < 0);
            let naming = self.renaming.as_ref().filter(|r| r.tab == id && session.is_some()).map(|r| r.input.clone());
            let is_naming = naming.is_some();
            let row_button = |key: &'static str, label: &'static str, tip: &'static str| {
                div()
                    .id((key, id))
                    .test_support()
                    .size(px(20.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .text_size(t::TEXT_SM)
                    .text_color(c(t::TEXT_FAINT))
                    .hover(|el| el.bg(c(t::BG_ACTIVE)).text_color(c(t::TEXT)))
                    .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip).build(window, cx))
                    .child(label)
            };
            items = items.child(
                div()
                    .id(("tab", id))
                    .test_support()
                    .group("row")
                    .relative()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .px(t::SP_3)
                    .py(px(7.))
                    .rounded(t::RADIUS_SM)
                    .cursor_pointer()
                    .when(is_active, |el| el.bg(t::accent_soft()))
                    .when(!is_active, |el| el.hover(|el| el.bg(c(t::BG_HOVER))))
                    .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                        if let Some(i) = this.slots.iter().position(|s| s.id() == id) {
                            this.activate(i, window, cx);
                        }
                        if ev.click_count() == 2 {
                            this.start_rename(id, window, cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| this.close_tab(id, window, cx)),
                    )
                    .when(is_active, |el| {
                        el.child(
                            div().absolute().left(px(0.)).top(px(9.)).bottom(px(9.)).w(px(2.)).rounded_full().bg(c(t::ACCENT)),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(t::SP_2)
                            .pr(px(if is_naming { 0. } else if unsaved { 48. } else { 26. }))
                            .child(match dot {
                                Some(d) => div().flex_none().size(px(7.)).rounded_full().bg(c(d)),
                                None => div().flex_none().text_size(t::TEXT_SM).text_color(c(t::TEXT_MUTED)).child("⌂"),
                            })
                            .child(match naming {
                                Some(input) => div()
                                    .flex_1()
                                    .min_w_0()
                                    .key_context("TabName")
                                    .on_action(cx.listener(Self::cancel_rename))
                                    // Clicks here place the cursor; they do not pick the tab.
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .child(Input::new(&input).id("tab-name").xsmall())
                                    .into_any_element(),
                                None => div()
                                    .id(("tab-title", id))
                                    .text_size(t::TEXT_MD)
                                    .text_color(c(if session.is_some() { t::TEXT } else { t::TEXT_MUTED }))
                                    .truncate()
                                    .when(session.is_some(), |el| {
                                        el.tooltip(|window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new("Double-click to name this tab")
                                                .build(window, cx)
                                        })
                                    })
                                    .child(title)
                                    .into_any_element(),
                            }),
                    )
                    .when_some(sub, |el, sub| {
                        el.child(div().pl(px(15.)).text_size(t::TEXT_XS).text_color(c(t::TEXT_MUTED)).truncate().child(sub))
                    })
                    .child(
                        div()
                            .absolute()
                            .right(t::SP_2)
                            .top(px(8.))
                            .flex()
                            .gap(px(2.))
                            .when(!is_active, |el| el.invisible().group_hover("row", |el| el.visible()))
                            .when(session.is_none() || is_naming, |el| el.hidden())
                            .when(unsaved, |el| {
                                let sid = server_id.unwrap_or_default();
                                el.child(row_button("pin", "★", "Save to your SSH config").on_click(cx.listener(
                                    move |this, _: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.pin(sid, cx);
                                    },
                                )))
                            })
                            .child(row_button("close-tab", "×", "Close tab").on_click(cx.listener(
                                move |this, _: &ClickEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.close_tab(id, window, cx);
                                },
                            ))),
                    ),
            );
        }

        div()
            .w(t::SIDEBAR_W)
            .h_full()
            .flex()
            .flex_col()
            .bg(c(t::BG_SIDEBAR))
            .child(div().id("tab-list").flex_1().min_h_0().overflow_y_scroll().pb(t::SP_2).child(items))
    }

    /// Home: the saved servers, a search that also takes `user@host`, and a
    /// way to connect somewhere new.
    fn render_home(&self, cx: &mut Context<Self>) -> AnyElement {
        let list = self.filtered(cx);
        let total = self.servers.len();
        let mut rows = div().flex().flex_col().gap(px(2.));
        for (i, s) in list.iter().cloned().enumerate() {
            let id = s.id;
            let open_server = s.clone();
            let edit_server = s.clone();
            let row_button = |key: &'static str, label: &'static str, tip: &'static str| {
                div()
                    .id((key, id as u64))
                    .test_support()
                    .size(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .text_size(t::TEXT_SM)
                    .text_color(c(t::TEXT_FAINT))
                    .hover(|el| el.bg(c(t::BG_ACTIVE)).text_color(c(t::TEXT)))
                    .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip).build(window, cx))
                    .child(label)
            };
            let open_tabs = self.tabs.iter().filter(|t| t.server.id == id && t.title.is_none()).count();
            let health_on = self.health_on.contains(&s.name);
            let health = self.health.get(&s.name).cloned();
            let health_name = s.name.clone();
            rows = rows.child(
                div()
                    .id(("server", id as u64))
                    .test_support()
                    .group("srv")
                    .flex()
                    .items_center()
                    .gap(t::SP_3)
                    .px(t::SP_3)
                    .py(t::SP_2)
                    .rounded(t::RADIUS_SM)
                    .cursor_pointer()
                    // Enter opens the first match, so it is marked while searching.
                    .when(i == 0 && !self.search.read(cx).value().trim().is_empty(), |el| el.bg(c(t::BG_HOVER)))
                    .hover(|el| el.bg(c(t::BG_HOVER)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.open(open_server.clone(), window, cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(t::SP_2)
                                    .when(health_on, |el| {
                                        let color = match &health {
                                            Some(Health::Good(_)) => t::OK,
                                            Some(Health::Strained(_)) => t::WARN,
                                            Some(Health::Down(_)) => t::BAD,
                                            None => t::TEXT_FAINT,
                                        };
                                        el.child(div().id(("health-dot", id as u64)).test_support().flex_none().size(px(7.)).rounded_full().bg(c(color)))
                                    })
                                    .child(div().text_size(t::TEXT_MD).text_color(c(t::TEXT)).truncate().child(s.name.clone())),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(t::SP_2)
                                    .text_size(t::TEXT_XS)
                                    .child(div().text_color(c(t::TEXT_MUTED)).truncate().child(server_address(&s)))
                                    .when(health_on, |el| {
                                        let text = health.as_ref().map(|h| h.summary().to_string()).unwrap_or("checking…".into());
                                        el.child(div().text_color(c(t::TEXT_FAINT)).truncate().child(text))
                                    }),
                            ),
                    )
                    .when(open_tabs > 0, |el| {
                        el.child(div().flex_none().text_size(t::TEXT_XS).text_color(c(t::TEXT_FAINT)).child(if open_tabs == 1 {
                            "open".to_string()
                        } else {
                            format!("{open_tabs} open")
                        }))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .gap(px(2.))
                            .invisible()
                            .group_hover("srv", |el| el.visible())
                            .child(
                                row_button("health", if health_on { "♥" } else { "♡" }, if health_on { "Stop health checks" } else { "Check health every minute" })
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_health(health_name.clone(), cx);
                                    })),
                            )
                            .child(row_button("edit", "✎", "Rename or edit").on_click(cx.listener(
                                move |this, _: &ClickEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.show_form(Some(edit_server.clone()), window, cx);
                                },
                            )))
                            .child(row_button("delete", "×", "Remove from your SSH config").on_click(cx.listener(
                                move |this, _: &ClickEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.remove_server(id, window, cx);
                                },
                            ))),
                    ),
            );
        }

        let hint = if total == 0 {
            Some("No servers in your SSH config yet. Connect somewhere new, then ★ its tab to save it.")
        } else if list.is_empty() {
            Some(if parse_target(&self.search.read(cx).value()).is_some() {
                "Not saved. Press Enter to connect."
            } else {
                "No match."
            })
        } else {
            None
        };

        div()
            .id("home")
            .size_full()
            .bg(c(t::BG_TERMINAL))
            .overflow_y_scroll()
            .flex()
            .justify_center()
            .child(
                div()
                    .w(px(560.))
                    .pt(px(72.))
                    .pb(t::SP_6)
                    .flex()
                    .flex_col()
                    .gap(t::SP_3)
                    .child(Input::new(&self.search).id("search").cleanable(true))
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .pt(t::SP_2)
                            .px(t::SP_1)
                            .text_size(t::TEXT_XS)
                            .text_color(c(t::TEXT_FAINT))
                            .child(format!("Saved servers  {total}"))
                            .child(
                                button("add-server")
                                    .ghost()
                                    .small()
                                    .child(
                                        div()
                                            .flex()
                                            .gap(t::SP_2)
                                            .child("+  New connection")
                                            .child(div().text_color(c(t::TEXT_FAINT)).child("Ctrl+Shift+N")),
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| this.show_form(None, window, cx))),
                            ),
                    )
                    .child(rows)
                    .when_some(hint, |el, h| {
                        el.child(div().px(t::SP_3).text_size(t::TEXT_SM).text_color(c(t::TEXT_FAINT)).child(h))
                    })
                    .when_some(self.notice.clone(), |el, n| {
                        el.child(div().px(t::SP_3).text_size(t::TEXT_XS).text_color(c(t::BAD)).child(n))
                    }),
            )
            .into_any_element()
    }

    /// The new connection / edit form, as a dialog centred in the window.
    /// Clicking outside it or pressing Escape closes it.
    fn render_form_overlay(&self, f: &ServerForm, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("form-backdrop")
            .test_support()
            .absolute()
            .inset_0()
            .bg(rgba(0x0000_0066))
            .flex()
            .justify_center()
            .items_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.dismiss_form(&Dismiss, window, cx)))
            .child(
                div()
                    .w(px(440.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(self.render_form(f, cx)),
            )
    }

    fn render_form(&self, f: &ServerForm, cx: &mut Context<Self>) -> impl IntoElement {
        let label = |s: &'static str| div().text_size(t::TEXT_XS).text_color(c(t::TEXT_MUTED)).child(s);
        div()
            .key_context("ServerForm")
            .on_action(cx.listener(Self::dismiss_form))
            .p(t::SP_4)
            .rounded(t::RADIUS)
            .bg(c(t::BG_ELEVATED))
            .border_1()
            .border_color(c(t::HAIRLINE))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(t::SP_2)
            .child(
                div()
                    .text_size(t::TEXT_MD)
                    .text_color(c(t::TEXT))
                    .child(if f.editing.is_some() { "Edit server" } else { "New connection" }),
            )
            .when(f.editing.is_some(), |el| el.child(label("Name")).child(Input::new(&f.name).id("form-name").small()))
            .child(label("Host and port"))
            .child(
                div()
                    .flex()
                    .gap(t::SP_2)
                    .child(div().flex_1().child(Input::new(&f.host).id("form-host").small()))
                    .child(div().w(px(64.)).child(Input::new(&f.port).id("form-port").small())),
            )
            .child(label("User"))
            .child(Input::new(&f.user).id("form-user").small())
            .when_some(f.error.clone(), |el, e| el.child(div().text_size(t::TEXT_XS).text_color(c(t::BAD)).child(e)))
            .child(
                div()
                    .flex()
                    .gap(t::SP_2)
                    .justify_end()
                    .child(
                        button("cancel-form")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.dismiss_form(&Dismiss, window, cx))),
                    )
                    .child(
                        button("save-form")
                            .primary()
                            .small()
                            .label(if f.editing.is_some() { "Save" } else { "Connect" })
                            .on_click(cx.listener(|this, _, window, cx| this.save_form(window, cx))),
                    ),
            )
    }

    fn render_tab_content(&self, tab: &Tab, cx: &mut Context<Self>) -> AnyElement {
        let s = &tab.server;
        let host = if s.port == 22 { s.host.clone() } else { format!("{}:{}", s.host, s.port) };
        let target = format!("{}@{}", tab.user, host);
        match &tab.stage {
            Stage::Login { user, secret, error, .. } => centered(
                card()
                    .w(px(360.))
                    .child(heading(&s.name))
                    .child(div().text_size(t::TEXT_SM).text_color(c(t::TEXT_MUTED)).child(host))
                    .child(div().pt(t::SP_2).child(Input::new(user).id("login-user")))
                    .child(Input::new(secret).id("login-password"))
                    .when_some(error.clone(), |el, e| el.child(div().text_size(t::TEXT_XS).text_color(c(t::BAD)).child(e)))
                    .child(
                        div()
                            .text_size(t::TEXT_XS)
                            .text_color(c(t::TEXT_FAINT))
                            .child("Press Enter to connect. Passwords and passphrases are not saved."),
                    ),
            )
            .into_any_element(),
            Stage::Connecting(stage) => centered(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(t::SP_3)
                    .child(gpui_kit::component::spinner::Spinner::new().color(c(t::ACCENT).into()))
                    .child(div().text_size(t::TEXT_LG).text_color(c(t::TEXT)).child(format!("{stage}…")))
                    .child(div().text_size(t::TEXT_SM).text_color(c(t::TEXT_MUTED)).child(target)),
            )
            .into_any_element(),
            Stage::HostKey { key_type, fingerprint, .. } => centered(
                card()
                    .w(px(480.))
                    .child(heading("First connection to this server"))
                    .child(div().text_size(t::TEXT_SM).text_color(c(t::TEXT_MUTED)).child(format!(
                        "{host} has not been seen before. Check that its fingerprint matches before trusting it."
                    )))
                    .child(
                        div()
                            .mt(t::SP_2)
                            .p(t::SP_3)
                            .rounded(t::RADIUS_SM)
                            .bg(c(t::BG_APP))
                            .flex()
                            .flex_col()
                            .gap(t::SP_1)
                            .child(div().text_size(t::TEXT_XS).text_color(c(t::TEXT_FAINT)).child(key_type.to_uppercase()))
                            .child(
                                div()
                                    .font_family(t::MONO_FONT)
                                    .text_size(t::TEXT_SM)
                                    .text_color(c(t::TEXT))
                                    .child(fingerprint.clone()),
                            ),
                    )
                    .child(
                        div()
                            .pt(t::SP_2)
                            .flex()
                            .gap(t::SP_2)
                            .justify_end()
                            .child(
                                button("hk-no")
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| this.answer_host_key(false, cx))),
                            )
                            .child(
                                button("hk-yes")
                                    .primary()
                                    .label("Trust and connect")
                                    .on_click(cx.listener(|this, _, _, cx| this.answer_host_key(true, cx))),
                            ),
                    ),
            )
            .into_any_element(),
            Stage::Failed { title, detail } => centered(
                card()
                    .w(px(460.))
                    .child(heading(title))
                    .child(div().text_size(t::TEXT_SM).text_color(c(t::TEXT_MUTED)).child(detail.clone()))
                    .child(
                        div()
                            .pt(t::SP_2)
                            .flex()
                            .gap(t::SP_2)
                            .justify_end()
                            .child(
                                button("f-close")
                                    .ghost()
                                    .label("Close tab")
                                    .on_click(cx.listener(|this, _, window, cx| this.close_tab_action(&CloseTab, window, cx))),
                            )
                            .child(
                                button("f-retry")
                                    .primary()
                                    .label("Try again")
                                    .on_click(cx.listener(|this, _, window, cx| this.retry(window, cx))),
                            ),
                    ),
            )
            .into_any_element(),
            Stage::Live | Stage::Closed(_) => {
                let view = tab.view.clone().expect("view");
                let closed = match &tab.stage {
                    Stage::Closed(r) => Some(r.clone()),
                    _ => None,
                };
                div()
                    .size_full()
                    .relative()
                    .child(view)
                    .when_some(closed, |el, reason| {
                        el.child(
                            div().absolute().top(t::SP_4).left_0().right_0().flex().justify_center().child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(t::SP_3)
                                    .px(t::SP_4)
                                    .py(t::SP_2)
                                    .rounded(t::RADIUS)
                                    .bg(c(t::BG_ELEVATED))
                                    .text_size(t::TEXT_SM)
                                    .child(div().size(px(7.)).rounded_full().bg(c(t::BAD)))
                                    .child(div().text_color(c(t::TEXT)).child(reason))
                                    .child(div().text_color(c(t::TEXT_MUTED)).child("Ctrl+Shift+T opens a new tab")),
                            ),
                        )
                    })
                    .into_any_element()
            }
        }
    }

    fn render_main(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.active_tab() {
            Some(tab) => {
                let pane = tab.files.clone().filter(|_| self.files_open);
                if let Some(p) = &pane {
                    p.update(cx, |p, cx| p.ensure_started(cx));
                }
                div()
                    .size_full()
                    .flex()
                    .child(div().flex_1().min_w_0().h_full().child(self.render_tab_content(tab, cx)))
                    .when_some(pane, |el, p| el.child(p))
                    .into_any_element()
            }
            None => self.render_home(cx),
        }
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (left, dot) = match self.active_tab() {
            None => ("Not connected".to_string(), None),
            Some(tab) => {
                let who = if tab.user.is_empty() {
                    tab.server.host.clone()
                } else {
                    format!("{}@{}", tab.user, tab.server.host)
                };
                let text = match &tab.stage {
                    Stage::Login { .. } => format!("{who} · waiting for password"),
                    Stage::Connecting(st) => format!("{who} · {}", st.to_lowercase()),
                    Stage::HostKey { .. } => format!("{who} · confirm host key"),
                    Stage::Failed { title, .. } => format!("{who} · {}", title.to_lowercase()),
                    Stage::Live => format!("{who} · connected"),
                    Stage::Closed(_) => format!("{who} · disconnected"),
                };
                (text, Some(dot_color(&tab.stage)))
            }
        };
        let live = self.tabs.iter().filter(|t| matches!(t.stage, Stage::Live) && t.title.is_none()).count();
        let mut right = String::new();
        if live > 1 {
            right.push_str(&format!("{live} sessions   "));
        }
        if matches!(self.active_tab().map(|t| &t.stage), Some(Stage::Live)) && self.grid.0 > 0 {
            right.push_str(&format!("{} × {}", self.grid.0, self.grid.1));
        }
        let stats = self.active_tab().and_then(|t| t.stats.clone());
        let has_files = self.active_tab().is_some_and(|t| t.files.is_some());
        div()
            .h(t::STATUS_H)
            .flex()
            .items_center()
            .justify_between()
            .px(t::SP_3)
            .bg(c(t::BG_APP))
            .text_size(t::TEXT_XS)
            .text_color(c(t::TEXT_MUTED))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(t::SP_2)
                    .when_some(dot, |el, d| el.child(div().size(px(6.)).rounded_full().bg(c(d))))
                    .child(left),
            )
            .when_some(stats, |el, s| el.child(render_stats(&s)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(t::SP_3)
                    .child(div().font_family(t::MONO_FONT).child(right))
                    .when(has_files, |el| {
                        el.child(
                            div()
                                .id("files-toggle")
                                .test_support()
                                .px(t::SP_2)
                                .rounded(t::RADIUS_SM)
                                .cursor_pointer()
                                .text_color(c(if self.files_open { t::TEXT } else { t::TEXT_MUTED }))
                                .hover(|el| el.bg(c(t::BG_HOVER)))
                                .child("Files  Ctrl+Shift+E")
                                .on_click(cx.listener(|this, _, window, cx| this.toggle_files(&ToggleFiles, window, cx))),
                        )
                    }),
            )
    }
}

/// The live stats, in one quiet line.
fn render_stats(s: &Stats) -> impl IntoElement {
    let item = |label: &'static str, value: String| {
        div()
            .flex()
            .gap(px(5.))
            .child(div().text_color(c(t::TEXT_FAINT)).child(label))
            .child(div().text_color(c(t::TEXT_MUTED)).child(value))
    };
    let pct = |a: u64, b: u64| if b > 0 { a * 100 / b } else { 0 };
    div()
        .id("stats")
        .test_support()
        .flex()
        .items_center()
        .gap(t::SP_4)
        .font_family(t::MONO_FONT)
        .child(item("CPU", s.cpu.map(|v| format!("{v:.0}%")).unwrap_or("…".into())))
        .when(s.mem_total > 0, |el| {
            el.child(item("MEM", format!("{}/{} GB", stats::gb(s.mem_used), stats::gb(s.mem_total))))
        })
        .when(s.disk_total > 0, |el| el.child(item("DISK", format!("{}%", pct(s.disk_used, s.disk_total)))))
        .when_some(s.net, |el, (down, up)| el.child(item("NET", format!("↓{} ↑{}", stats::rate(down), stats::rate(up)))))
        .child(item("LOAD", format!("{:.2}", s.load[0])))
        .child(item("UP", stats::uptime(s.uptime_secs)))
}

fn dot_color(stage: &Stage) -> u32 {
    match stage {
        Stage::Live => t::OK,
        Stage::Login { .. } | Stage::Connecting(_) | Stage::HostKey { .. } => t::WARN,
        Stage::Failed { .. } | Stage::Closed(_) => t::BAD,
    }
}

fn centered(child: impl IntoElement) -> Div {
    div().size_full().flex().items_center().justify_center().bg(c(t::BG_TERMINAL)).child(child)
}

fn card() -> Div {
    div().flex().flex_col().gap(t::SP_2).p(t::SP_6).rounded(t::RADIUS).bg(c(t::BG_ELEVATED))
}

fn heading(s: &str) -> Div {
    div().text_size(t::TEXT_LG).text_color(c(t::TEXT)).child(s.to_string())
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The file pane's menu and dialogs cover the whole window.
        let overlay = self
            .active_tab()
            .and_then(|t| t.files.clone())
            .filter(|_| self.files_open)
            .and_then(|p| p.update(cx, |p, cx| p.render_overlay(window, cx)));
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(c(t::BG_APP))
            .text_color(c(t::TEXT))
            .font_family(t::UI_FONT)
            .track_focus(&self.focus)
            .key_context("App")
            .on_action(cx.listener(Self::find_server))
            .on_action(cx.listener(Self::new_server))
            .on_action(cx.listener(Self::edit_server))
            .on_action(cx.listener(Self::new_tab_action))
            .on_action(cx.listener(Self::rename_tab_action))
            .on_action(cx.listener(Self::close_tab_action))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::prev_tab))
            .on_action(cx.listener(Self::toggle_files))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_root_mouse_down))
            .child(self.render_title_bar(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(cx))
                    .child(div().flex_1().min_w_0().h_full().child(self.render_main(cx))),
            )
            .child(self.render_status(cx))
            .when_some(self.form.as_ref(), |el, f| el.child(self.render_form_overlay(f, cx)))
            .when_some(overlay, |el, o| el.child(o))
    }
}

#[cfg(test)]
mod ui_tests;

#[cfg(test)]
mod tests {
    use super::fuzzy;

    #[test]
    fn targets() {
        use super::parse_target as p;
        let t = |u: &str, h: &str, port| Some((u.to_string(), h.to_string(), port));
        assert_eq!(p("host"), t("", "host", 22));
        assert_eq!(p("me@10.0.0.1"), t("me", "10.0.0.1", 22));
        assert_eq!(p("me@box:2200"), t("me", "box", 2200));
        assert_eq!(p("[::1]:2222"), t("", "::1", 2222));
        assert_eq!(p("fe80::1"), t("", "fe80::1", 22));
        assert_eq!(p("a@b@c"), t("a@b", "c", 22));
        assert_eq!(p("box:0"), None);
        assert_eq!(p("box:x"), None);
        assert_eq!(p("two words"), None);
        assert_eq!(p(""), None);
    }

    #[test]
    fn fuzzy_search() {
        assert!(fuzzy("wb1", "web-01 10.0.0.1 root"));
        assert!(fuzzy("ROOT", "web root"));
        assert!(!fuzzy("xyz", "web"));
        assert!(fuzzy("", "anything"));
    }
}
