//! The file pane on the right of a session: a tree of the server's files
//! over SFTP on the shell's own connection. Transfers, edit in place, save
//! with sudo, following the shell's folder, and a menu on right-click.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, IconName, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use russh_sftp::client::SftpSession;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::files::{self, Entry, FileError, Progress};
use crate::ssh::{Input as SshInput, Remote};
use crate::ui::{button, Dismiss};
use crate::ui::tokens::{self as t, c};

pub const PANE_W: f32 = 300.;
const ROW_H: f32 = 24.;

pub enum FilesEvent {
    /// Follow this file in a new tab.
    FollowLog(String),
    /// Show or hide hidden files, in every session's pane.
    ShowHidden(bool),
}

impl EventEmitter<FilesEvent> for FilePane {}

#[derive(Clone)]
struct Row {
    path: String,
    depth: usize,
    entry: Entry,
    open: bool,
}

enum Status {
    Idle,
    Starting,
    Ready,
    Failed(String),
}

#[derive(PartialEq)]
enum TransferState {
    Running,
    Done,
    Failed(String),
}

struct Transfer {
    id: u64,
    label: String,
    upload: bool,
    progress: Arc<Progress>,
    state: TransferState,
}

/// The largest file opened in the local editor.
const MAX_EDIT: u64 = 50 * 1024 * 1024;

/// How the local copy compares with the server when a file is opened again.
enum Reopened {
    /// The local copy is up to date, or was just replaced by the server's
    /// version. Holds the server's entry and the content's hash.
    Current(Entry, u64),
    /// Only the local copy has changes.
    Mine,
    /// Both have changes.
    Both,
}

/// Brings an unchanged local copy up to date with the server. Local changes
/// are only replaced with `theirs`. Contents are compared, not times: a
/// change within the same second and of the same size counts too.
async fn reopen(sftp: &SftpSession, remote: &str, local: &Path, sent: u64, theirs: bool) -> files::Result<Reopened> {
    let (st, data) = fetch(sftp, remote).await?;
    let server = hash(&data);
    let mine = hash(&tokio::fs::read(local).await?);
    if mine != server {
        if mine != sent && !theirs {
            return Ok(if server == sent { Reopened::Mine } else { Reopened::Both });
        }
        tokio::fs::write(local, &data).await?;
    }
    Ok(Reopened::Current(st, server))
}

async fn fetch(sftp: &SftpSession, remote: &str) -> files::Result<(Entry, Vec<u8>)> {
    let st = files::stat(sftp, remote).await?;
    if st.size > MAX_EDIT {
        return Err(FileError::Other("It is over 50 MB; download it instead.".into()));
    }
    let data = sftp.read(remote).await.map_err(FileError::from)?;
    Ok((st, data))
}

/// A remote file open in the local editor.
struct Edit {
    id: u64,
    remote: String,
    local: PathBuf,
    /// Remote size and modified time when last read or written.
    size: u64,
    mtime: u32,
    /// Hash of the content last uploaded or downloaded, to skip saves that
    /// changed nothing.
    sent: u64,
    busy: bool,
    /// The local copy was saved while busy: look at it again afterwards.
    again: bool,
    _watcher: Option<notify::RecommendedWatcher>,
}

enum Ask {
    Rename(String),
    NewFile(String),
    NewFolder(String),
    Chmod(String),
}

enum Dialog {
    Input { ask: Ask, input: Entity<InputState>, error: Option<String> },
    Delete { path: String, is_dir: bool },
    /// The file changed on the server since it was opened.
    Changed { edit: u64 },
    /// Opened again, but both the local copy and the server's have changes.
    Stale { edit: u64 },
    /// A plain save was refused: offer sudo.
    Sudo { edit: u64, input: Entity<InputState>, error: Option<String>, busy: bool },
}

struct Menu {
    at: Point<Pixels>,
    /// None: the empty area (the current folder).
    row: Option<Row>,
}

/// Dragging a row inside the tree moves it.
#[derive(Clone)]
pub struct DraggedEntry {
    path: String,
    name: String,
}

struct DragGhost(String);

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(t::SP_2)
            .py(t::SP_1)
            .rounded(t::RADIUS_SM)
            .bg(c(t::BG_ELEVATED))
            .text_size(t::TEXT_SM)
            .text_color(c(t::TEXT))
            .child(self.0.clone())
    }
}

pub struct FilePane {
    remote: Remote,
    shell: mpsc::UnboundedSender<SshInput>,
    sftp: Option<Arc<SftpSession>>,
    status: Status,
    root: String,
    /// The user's home folder, once SFTP is open.
    home: Option<String>,
    children: HashMap<String, Vec<Entry>>,
    expanded: HashSet<String>,
    loading: HashSet<String>,
    rows: Vec<Row>,
    selected: Option<String>,
    /// List names that start with a dot.
    show_hidden: bool,
    /// The pane goes where the shell goes (OSC 7).
    follow: bool,
    /// The last folder the shell reported.
    shell_dir: Option<String>,
    set_up_reports: bool,
    transfers: Vec<Transfer>,
    edits: Vec<Edit>,
    /// Remote files being downloaded for the first time.
    opening: HashSet<String>,
    dialog: Option<Dialog>,
    menu: Option<Menu>,
    /// One line under the tree: the last error or result.
    note: Option<(String, bool)>,
    next_id: u64,
    scroll: UniformListScrollHandle,
    pub focus: FocusHandle,
    ticking: bool,
    pending_sudo: Option<u64>,
    _subs: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
}

/// Runs a future on the Tokio runtime and hands its result back to the pane.
fn on_tokio<T: Send + 'static>(
    cx: &mut Context<FilePane>,
    fut: impl std::future::Future<Output = T> + Send + 'static,
    done: impl FnOnce(&mut FilePane, T, &mut Context<FilePane>) + 'static,
) {
    let job = crate::runtime().spawn(fut);
    cx.spawn(async move |this, cx| {
        if let Ok(v) = job.await {
            let _ = this.update(cx, |p, cx| {
                done(p, v, cx);
                cx.notify();
            });
        }
    })
    .detach();
}

/// Hidden, as Linux and macOS servers see it.
fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
}

fn hash(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

impl FilePane {
    pub fn new(remote: Remote, shell: mpsc::UnboundedSender<SshInput>, show_hidden: bool, cx: &mut Context<Self>) -> Self {
        Self {
            remote,
            shell,
            sftp: None,
            status: Status::Idle,
            root: String::new(),
            home: None,
            children: HashMap::new(),
            expanded: HashSet::new(),
            loading: HashSet::new(),
            rows: vec![],
            selected: None,
            show_hidden,
            follow: false,
            shell_dir: None,
            set_up_reports: false,
            transfers: vec![],
            edits: vec![],
            opening: HashSet::new(),
            dialog: None,
            menu: None,
            note: None,
            next_id: 1,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            ticking: false,
            pending_sudo: None,
            _subs: vec![],
            _tasks: vec![],
        }
    }

    /// Opens SFTP the first time the pane is shown, so a session that never
    /// shows files never opens the channel.
    pub fn ensure_started(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, Status::Idle) {
            return;
        }
        self.status = Status::Starting;
        let remote = self.remote.clone();
        on_tokio(
            cx,
            async move {
                let sftp = remote.sftp().await?;
                let home = files::home(&sftp).await.map_err(|e| e.to_string())?;
                Ok::<_, String>((Arc::new(sftp), home))
            },
            |p, r, cx| match r {
                Ok((sftp, home)) => {
                    p.sftp = Some(sftp);
                    p.status = Status::Ready;
                    p.home = Some(home.clone());
                    let start = p.shell_dir.clone().filter(|_| p.follow).unwrap_or(home);
                    p.set_root(start, cx);
                }
                Err(e) => p.status = Status::Failed(format!("Files are unavailable: {e}")),
            },
        );
    }

    fn note(&mut self, text: impl Into<String>, bad: bool) {
        self.note = Some((text.into(), bad));
    }

    // ---- Tree ----

    fn set_root(&mut self, dir: String, cx: &mut Context<Self>) {
        self.root = dir.clone();
        self.expanded.clear();
        self.children.retain(|k, _| k == &dir);
        self.selected = None;
        self.rebuild();
        self.load(dir, cx);
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    fn load(&mut self, dir: String, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        if !self.loading.insert(dir.clone()) {
            return;
        }
        let d = dir.clone();
        on_tokio(cx, async move { files::list(&sftp, &d).await }, move |p, r, _| {
            p.loading.remove(&dir);
            match r {
                Ok(list) => {
                    p.children.insert(dir, list);
                }
                Err(e) => {
                    p.expanded.remove(&dir);
                    p.note(format!("{}: {e}", files::file_name(&dir)), true);
                }
            }
            p.rebuild();
        });
    }

    /// Reloads the root and every open folder.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let mut dirs: Vec<String> = self.expanded.iter().cloned().collect();
        dirs.push(self.root.clone());
        for d in dirs {
            self.load(d, cx);
        }
    }

    fn rebuild(&mut self) {
        let mut rows = vec![];
        fn walk(p: &FilePane, dir: &str, depth: usize, rows: &mut Vec<Row>) {
            let Some(list) = p.children.get(dir) else { return };
            for e in list.iter().filter(|e| p.show_hidden || !is_hidden(&e.name)) {
                let path = files::join(dir, &e.name);
                let open = e.is_dir && p.expanded.contains(&path);
                rows.push(Row { path: path.clone(), depth, entry: e.clone(), open });
                if open {
                    walk(p, &path, depth + 1, rows);
                }
            }
        }
        walk(self, &self.root, 0, &mut rows);
        self.rows = rows;
    }

    pub fn set_show_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_hidden = show;
        self.rebuild();
        // Keys must not act on a row that is out of sight.
        if self.selected.as_ref().is_some_and(|s| !self.rows.iter().any(|r| r.path == *s)) {
            self.selected = None;
        }
        cx.notify();
    }

    fn toggle(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_string());
            if !self.children.contains_key(path) {
                self.load(path.to_string(), cx);
            }
        }
        self.rebuild();
    }

    fn click_row(&mut self, ix: usize, ev: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix).cloned() else { return };
        self.menu = None;
        self.selected = Some(row.path.clone());
        self.focus.focus(window, cx);
        if ev.click_count() >= 2 {
            if row.entry.is_dir {
                self.set_root(row.path, cx);
            } else {
                self.edit(row.path, cx);
            }
        } else if row.entry.is_dir {
            self.toggle(&row.path, cx);
        }
        cx.notify();
    }

    fn up(&mut self, cx: &mut Context<Self>) {
        if self.root != "/" {
            self.follow = false;
            let parent = files::parent(&self.root);
            self.set_root(parent, cx);
            cx.notify();
        }
    }

    fn go_home(&mut self, cx: &mut Context<Self>) {
        if let Some(home) = self.home.clone() {
            self.follow = false;
            self.set_root(home, cx);
            cx.notify();
        }
    }

    // ---- Following the shell ----

    /// Goes to the folder the terminal is in now, once.
    fn go_to_terminal(&mut self, cx: &mut Context<Self>) {
        if self.sftp.is_none() {
            return;
        }
        let remote = self.remote.clone();
        on_tokio(cx, async move { files::shell_dir::find(&remote).await }, |p, dir, cx| {
            // Servers without /proc: the shell's own last report, if any.
            match dir.or_else(|| p.shell_dir.clone()) {
                Some(dir) => p.set_root(dir, cx),
                None => p.note("Could not tell which folder the terminal is in. The eye button makes the shell report it.", true),
            }
        });
    }

    /// The shell reported its folder.
    pub fn shell_moved(&mut self, dir: String, cx: &mut Context<Self>) {
        self.shell_dir = Some(dir.clone());
        if self.follow && matches!(self.status, Status::Ready) && dir != self.root {
            self.set_root(dir, cx);
            cx.notify();
        }
    }

    fn toggle_follow(&mut self, cx: &mut Context<Self>) {
        self.follow = !self.follow;
        if self.follow {
            match self.shell_dir.clone() {
                Some(dir) => self.set_root(dir, cx),
                None if !self.set_up_reports => {
                    // The shell does not report its folder yet: ask it to,
                    // for this session only. Nothing on the server changes.
                    self.set_up_reports = true;
                    let _ = self.shell.send(SshInput::Bytes(files::osc7::SETUP.as_bytes().to_vec()));
                    self.note("Following the terminal from its next prompt.", false);
                }
                None => {}
            }
        }
        cx.notify();
    }

    fn cd(&mut self, dir: &str) {
        let _ = self.shell.send(SshInput::Bytes(format!(" cd -- {}\r", files::sh_quote(dir)).into_bytes()));
    }

    // ---- Changes ----

    fn ask(&mut self, ask: Ask, window: &mut Window, cx: &mut Context<Self>) {
        let (placeholder, value) = match &ask {
            Ask::Rename(p) => ("New name", files::file_name(p).to_string()),
            Ask::NewFile(_) => ("File name", String::new()),
            Ask::NewFolder(_) => ("Folder name", String::new()),
            Ask::Chmod(p) => {
                let mode = self.find(p).map(|e| e.mode).unwrap_or(0o644);
                ("Mode, like 644", format!("{mode:o}"))
            }
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value));
        let sub = cx.subscribe_in(&input, window, |p, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                p.submit(window, cx);
            }
        });
        self._subs = vec![sub];
        input.update(cx, |s, cx| s.focus(window, cx));
        self.menu = None;
        self.dialog = Some(Dialog::Input { ask, input, error: None });
        cx.notify();
    }

    fn find(&self, path: &str) -> Option<&Entry> {
        let dir = files::parent(path);
        self.children.get(&dir)?.iter().find(|e| e.name == files::file_name(path))
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        match &mut self.dialog {
            Some(Dialog::Input { ask, input, error }) => {
                let value = input.read(cx).value().trim().to_string();
                let bad_name = value.is_empty() || value.contains('/') || value == "." || value == "..";
                let job: Result<(String, Box<dyn FnOnce() -> _ + Send>), String> = match ask {
                    Ask::Chmod(path) => match u32::from_str_radix(&value, 8) {
                        Ok(m) if m <= 0o7777 => {
                            let path = path.clone();
                            Ok((files::parent(&path), Box::new(move || Op::Chmod(path, m))))
                        }
                        _ => Err("Type octal digits, like 644 or 755.".into()),
                    },
                    _ if bad_name => Err("Type a name without slashes.".into()),
                    Ask::Rename(path) => {
                        let to = files::join(&files::parent(path), &value);
                        let from = path.clone();
                        Ok((files::parent(&from), Box::new(move || Op::Rename(from, to))))
                    }
                    Ask::NewFile(dir) => {
                        let p = files::join(dir, &value);
                        Ok((dir.clone(), Box::new(move || Op::Touch(p))))
                    }
                    Ask::NewFolder(dir) => {
                        let p = files::join(dir, &value);
                        Ok((dir.clone(), Box::new(move || Op::Mkdir(p))))
                    }
                };
                match job {
                    Err(e) => {
                        *error = Some(e);
                        cx.notify();
                    }
                    Ok((dir, op)) => {
                        self.dialog = None;
                        self.run(sftp, op(), dir, cx);
                        self.focus.focus(window, cx);
                    }
                }
            }
            Some(Dialog::Delete { path, .. }) => {
                let path = path.clone();
                self.dialog = None;
                self.run(sftp, Op::Remove(path.clone()), files::parent(&path), cx);
                self.focus.focus(window, cx);
            }
            Some(Dialog::Changed { edit }) => {
                let id = *edit;
                self.dialog = None;
                self.upload_edit(id, true, cx);
            }
            Some(Dialog::Stale { edit }) => {
                let id = *edit;
                self.dialog = None;
                self.edit_again(id, true, cx);
            }
            Some(Dialog::Sudo { edit, input, error, busy }) => {
                if *busy {
                    return;
                }
                let pw = Zeroizing::new(input.read(cx).value().to_string());
                if pw.is_empty() {
                    *error = Some("Type the sudo password.".into());
                    cx.notify();
                    return;
                }
                input.update(cx, |s, cx| s.set_value("", window, cx));
                *busy = true;
                *error = None;
                let id = *edit;
                self.sudo_save(id, pw, cx);
            }
            None => {}
        }
    }

    fn run(&mut self, sftp: Arc<SftpSession>, op: Op, refresh: String, cx: &mut Context<Self>) {
        let mut what = op.describe();
        if !self.show_hidden && op.result_is_hidden() {
            what.push_str(" (hidden)");
        }
        on_tokio(cx, async move { op.apply(&sftp).await }, move |p, r, cx| {
            match r {
                Ok(()) => p.note(what, false),
                Err(e) => p.note(format!("Could not {}: {e}", what.to_lowercase()), true),
            }
            p.load(refresh, cx);
        });
    }

    fn dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        self.close_overlay(window, cx);
    }

    pub fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.dialog = None;
        self._subs.clear();
        self.focus.focus(window, cx);
        cx.notify();
    }

    // ---- Transfers ----

    fn start_transfer(&mut self, label: String, upload: bool) -> (u64, Arc<Progress>) {
        let id = self.next_id;
        self.next_id += 1;
        let progress = Arc::new(Progress::default());
        self.transfers.push(Transfer { id, label, upload, progress: progress.clone(), state: TransferState::Running });
        (id, progress)
    }

    /// Redraws while transfers run, so progress moves.
    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.ticking {
            return;
        }
        self.ticking = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(150)).await;
                let more = this
                    .update(cx, |p, cx| {
                        cx.notify();
                        let running = p.transfers.iter().any(|t| t.state == TransferState::Running);
                        if !running {
                            p.ticking = false;
                        }
                        running
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        })
        .detach();
    }

    fn finish_transfer(&mut self, id: u64, r: files::Result<()>, refresh: Option<String>, cx: &mut Context<Self>) {
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            t.state = match r {
                Ok(()) => TransferState::Done,
                Err(FileError::Cancelled) => {
                    // A cancelled one simply goes away.
                    self.transfers.retain(|t| t.id != id);
                    return;
                }
                Err(e) => TransferState::Failed(e.to_string()),
            };
        }
        if let Some(dir) = refresh {
            self.load(dir, cx);
        }
        // Finished rows clear themselves after a few seconds.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(6)).await;
            let _ = this.update(cx, |p, cx| {
                p.transfers.retain(|t| t.id != id || t.state == TransferState::Running);
                cx.notify();
            });
        })
        .detach();
    }

    /// Uploads local files or folders into a remote folder.
    pub fn upload(&mut self, paths: Vec<PathBuf>, dir: String, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        for local in paths {
            let Some(name) = local.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            let remote = files::join(&dir, &name);
            let (id, progress) = self.start_transfer(name, true);
            let sftp = sftp.clone();
            let d = dir.clone();
            on_tokio(cx, async move { files::upload(&sftp, &local, &remote, &progress).await }, move |p, r, cx| {
                p.finish_transfer(id, r, Some(d), cx)
            });
        }
        self.tick(cx);
        cx.notify();
    }

    /// Asks for files, or for folders. Windows has no dialog that picks both:
    /// asked for both, it shows only the folders.
    fn pick_upload(&mut self, dir: String, folders: bool, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some("Upload".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |p, cx| p.upload(paths, dir, cx));
            }
        })
        .detach();
    }

    fn pick_download(&mut self, path: String, cx: &mut Context<Self>) {
        let downloads = dirs_downloads();
        let name = files::clean_name(files::file_name(&path));
        let rx = cx.prompt_for_new_path(&downloads, Some(&name));
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(local))) = rx.await {
                let _ = this.update(cx, |p, cx| p.download(path, local, cx));
            }
        })
        .detach();
    }

    pub fn download(&mut self, path: String, local: PathBuf, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        let (id, progress) = self.start_transfer(files::file_name(&path).to_string(), false);
        on_tokio(cx, async move { files::download(&sftp, &path, &local, &progress).await }, move |p, r, cx| {
            p.finish_transfer(id, r, None, cx)
        });
        self.tick(cx);
        cx.notify();
    }

    fn move_into(&mut self, from: String, dir: String, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        if from == dir || dir.starts_with(&format!("{from}/")) || files::parent(&from) == dir {
            return;
        }
        let to = files::join(&dir, files::file_name(&from));
        let old_parent = files::parent(&from);
        self.run(sftp, Op::Rename(from, to), dir, cx);
        self.load(old_parent, cx);
    }

    // ---- Edit in place ----

    fn edit(&mut self, path: String, cx: &mut Context<Self>) {
        if self.opening.contains(&path) {
            return;
        }
        // Opened before: the server's version may be newer by now.
        if let Some(e) = self.edits.iter().find(|e| e.remote == path) {
            let id = e.id;
            if e.local.exists() {
                return self.edit_again(id, false, cx);
            }
            // The local copy is gone: start over with a new one.
            self.edits.retain(|e| e.id != id);
        }
        let Some(sftp) = self.sftp.clone() else { return };
        let id = self.next_id;
        self.next_id += 1;
        let remote = path.clone();
        self.opening.insert(path.clone());
        self.note(format!("Opening {}…", files::file_name(&path)), false);
        on_tokio(
            cx,
            async move {
                let (st, data) = fetch(&sftp, &remote).await?;
                let local = files::new_edit_folder()?.join(files::clean_name(files::file_name(&remote)));
                tokio::fs::write(&local, &data).await?;
                Ok::<_, FileError>((st, hash(&data), local))
            },
            move |p, r, cx| {
                p.opening.remove(&path);
                match r {
                    Ok((st, sent, local)) => {
                        let watcher = p.watch(id, &local, cx);
                        p.edits.push(Edit {
                            id,
                            remote: path,
                            local,
                            size: st.size,
                            mtime: st.mtime,
                            sent,
                            busy: false,
                            again: false,
                            _watcher: watcher,
                        });
                        p.open_copy(id, cx);
                    }
                    Err(e) => p.note(format!("Could not open {}: {e}", files::file_name(&path)), true),
                }
            },
        );
    }

    /// Opens a file that already has a local copy, after checking it against
    /// the server. `theirs` drops local changes for the server's version.
    fn edit_again(&mut self, id: u64, theirs: bool, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        let Some(e) = self.edits.iter_mut().find(|e| e.id == id) else { return };
        // A save is on its way to the server: the local copy is the newest.
        if e.busy {
            return self.open_copy(id, cx);
        }
        e.busy = true;
        let (remote, local, sent) = (e.remote.clone(), e.local.clone(), e.sent);
        let name = files::file_name(&remote).to_string();
        self.note(format!("Opening {name}…"), false);
        on_tokio(cx, async move { reopen(&sftp, &remote, &local, sent, theirs).await }, move |p, r, cx| {
            let Some(e) = p.edits.iter_mut().find(|e| e.id == id) else { return };
            e.busy = false;
            match r {
                Ok(Reopened::Current(st, sent)) => {
                    (e.size, e.mtime, e.sent) = (st.size, st.mtime, sent);
                    p.open_copy(id, cx);
                }
                Ok(Reopened::Mine) => p.open_copy(id, cx),
                Ok(Reopened::Both) => {
                    e.again = false;
                    p.dialog = Some(Dialog::Stale { edit: id });
                }
                Err(err) => p.note(format!("Could not open {name}: {err}"), true),
            }
            p.catch_up(id, cx);
        });
    }

    /// Opens the local copy in the editor, or says why it cannot.
    fn open_copy(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(e) = self.edits.iter().find(|e| e.id == id) else { return };
        let (name, local) = (files::file_name(&e.remote).to_string(), e.local.clone());
        if local.exists() {
            self.note(format!("Editing {name}: saves upload to the server."), false);
            open_local(&local, cx);
        } else {
            self.note(format!("Could not open {name}: its local copy is gone. Open it again to download it."), true);
        }
        cx.notify();
    }

    /// Handles a save that came in while the edit was busy.
    fn catch_up(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(e) = self.edits.iter_mut().find(|e| e.id == id && e.again) {
            e.again = false;
            self.upload_edit(id, false, cx);
        }
    }

    /// Watches the local copy's folder: editors often save by writing a new
    /// file and renaming it over the old one.
    fn watch(&mut self, id: u64, local: &Path, cx: &mut Context<Self>) -> Option<notify::RecommendedWatcher> {
        use notify::Watcher as _;
        let (tx, mut rx) = mpsc::unbounded_channel::<()>();
        let name = local.file_name()?.to_os_string();
        let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                let ours = ev.paths.iter().any(|p| p.file_name() == Some(name.as_os_str()));
                if ours && (ev.kind.is_modify() || ev.kind.is_create()) {
                    let _ = tx.send(());
                }
            }
        })
        .ok()?;
        w.watch(local.parent()?, notify::RecursiveMode::NonRecursive).ok()?;
        let task = cx.spawn(async move |this, cx| {
            while rx.recv().await.is_some() {
                // Let the editor finish writing, and fold bursts of events.
                cx.background_executor().timer(Duration::from_millis(300)).await;
                while rx.try_recv().is_ok() {}
                if this.update(cx, |p, cx| p.upload_edit(id, false, cx)).is_err() {
                    break;
                }
            }
        });
        self._tasks.push(task);
        Some(w)
    }

    /// The local copy was saved: upload it, unless the server's copy changed
    /// since it was opened (then ask), or nothing changed.
    fn upload_edit(&mut self, id: u64, force: bool, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        let Some(e) = self.edits.iter_mut().find(|e| e.id == id) else { return };
        if e.busy {
            e.again = true;
            return;
        }
        let data = match std::fs::read(&e.local) {
            Ok(d) => d,
            Err(_) => return,
        };
        if !force && hash(&data) == e.sent {
            return;
        }
        e.busy = true;
        let (remote, size, mtime) = (e.remote.clone(), e.size, e.mtime);
        let name = files::file_name(&remote).to_string();
        on_tokio(
            cx,
            async move {
                if !force {
                    let st = files::stat(&sftp, &remote).await?;
                    if st.size != size || st.mtime != mtime {
                        return Ok(None);
                    }
                }
                files::write(&sftp, &remote, &data).await?;
                let st = files::stat(&sftp, &remote).await?;
                Ok(Some((st, hash(&data))))
            },
            move |p, r: files::Result<Option<(Entry, u64)>>, cx| {
                let Some(e) = p.edits.iter_mut().find(|e| e.id == id) else { return };
                e.busy = false;
                match r {
                    Ok(Some((st, sent))) => {
                        (e.size, e.mtime, e.sent) = (st.size, st.mtime, sent);
                        p.note(format!("Saved {name} to the server."), false);
                        let dir = files::parent(&p.edits.iter().find(|e| e.id == id).unwrap().remote);
                        p.load(dir, cx);
                        p.catch_up(id, cx);
                    }
                    // The answer to either question reads the local copy
                    // again, so a save made meanwhile is not lost.
                    Ok(None) => {
                        e.again = false;
                        p.dialog = Some(Dialog::Changed { edit: id });
                    }
                    Err(FileError::PermissionDenied) => {
                        e.again = false;
                        p.ask_sudo(id, cx);
                    }
                    Err(err) => {
                        p.note(format!("Could not save {name}: {err}"), true);
                        p.catch_up(id, cx);
                    }
                }
            },
        );
    }

    /// The sudo prompt needs the window for its input, so it is made at the
    /// next render.
    fn ask_sudo(&mut self, id: u64, cx: &mut Context<Self>) {
        self.pending_sudo = Some(id);
        cx.notify();
    }

    fn sudo_save(&mut self, id: u64, password: Zeroizing<String>, cx: &mut Context<Self>) {
        let Some(sftp) = self.sftp.clone() else { return };
        let Some(e) = self.edits.iter().find(|e| e.id == id) else { return };
        let Ok(data) = std::fs::read(&e.local) else { return };
        let (remote_path, remote) = (e.remote.clone(), self.remote.clone());
        let name = files::file_name(&remote_path).to_string();
        on_tokio(
            cx,
            async move {
                files::sudo_save(&remote, &sftp, &remote_path, &data, password).await?;
                let st = files::stat(&sftp, &remote_path).await?;
                Ok::<_, FileError>((st, hash(&data)))
            },
            move |p, r, cx| match r {
                Ok((st, sent)) => {
                    if let Some(e) = p.edits.iter_mut().find(|e| e.id == id) {
                        (e.size, e.mtime, e.sent) = (st.size, st.mtime, sent);
                    }
                    p.dialog = None;
                    p._subs.clear();
                    p.note(format!("Saved {name} with sudo. Owner and permissions are unchanged."), false);
                    let dir = files::parent(&p.edits.iter().find(|e| e.id == id).map(|e| e.remote.clone()).unwrap_or_default());
                    p.load(dir, cx);
                }
                Err(err) => {
                    if let Some(Dialog::Sudo { error, busy, .. }) = &mut p.dialog {
                        *busy = false;
                        *error = Some(err.to_string());
                    }
                }
            },
        );
    }

    fn open_menu(&mut self, at: Point<Pixels>, row: Option<Row>, cx: &mut Context<Self>) {
        if let Some(r) = &row {
            self.selected = Some(r.path.clone());
        }
        self.menu = Some(Menu { at, row });
        cx.notify();
    }

    fn menu_action(&mut self, action: MenuItem, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else { return };
        let dir = match &menu.row {
            Some(r) if r.entry.is_dir => r.path.clone(),
            Some(r) => files::parent(&r.path),
            None => self.root.clone(),
        };
        let path = menu.row.as_ref().map(|r| r.path.clone()).unwrap_or_else(|| self.root.clone());
        match action {
            MenuItem::OpenHere => {
                self.follow = false;
                self.set_root(path, cx);
            }
            MenuItem::Cd => self.cd(&dir),
            MenuItem::Edit => self.edit(path, cx),
            MenuItem::Follow => cx.emit(FilesEvent::FollowLog(path)),
            MenuItem::Upload => self.pick_upload(dir, false, cx),
            MenuItem::UploadFolder => self.pick_upload(dir, true, cx),
            MenuItem::Download => self.pick_download(path, cx),
            MenuItem::NewFile => return self.ask(Ask::NewFile(dir), window, cx),
            MenuItem::NewFolder => return self.ask(Ask::NewFolder(dir), window, cx),
            MenuItem::Rename => return self.ask(Ask::Rename(path), window, cx),
            MenuItem::Chmod => return self.ask(Ask::Chmod(path), window, cx),
            MenuItem::Delete => {
                let is_dir = menu.row.as_ref().is_some_and(|r| r.entry.is_dir);
                self.dialog = Some(Dialog::Delete { path, is_dir });
            }
            MenuItem::CopyPath => {
                cx.write_to_clipboard(ClipboardItem::new_string(path));
                self.note("Path copied.", false);
            }
            MenuItem::Refresh => self.refresh(cx),
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else { return };
        let Some(row) = self.rows.iter().find(|r| r.path == path).cloned() else { return };
        match ev.keystroke.key.as_str() {
            "f2" => self.ask(Ask::Rename(path), window, cx),
            "delete" => {
                self.dialog = Some(Dialog::Delete { path, is_dir: row.entry.is_dir });
                cx.notify();
            }
            "enter" if row.entry.is_dir => {
                self.toggle(&path, cx);
                cx.notify();
            }
            "enter" => self.edit(path, cx),
            "up" | "down" => {
                let i = self.rows.iter().position(|r| r.path == path).unwrap_or(0);
                let j = if ev.keystroke.key == "up" { i.saturating_sub(1) } else { (i + 1).min(self.rows.len() - 1) };
                self.selected = Some(self.rows[j].path.clone());
                self.scroll.scroll_to_item(j, ScrollStrategy::Center);
                cx.notify();
            }
            _ => return,
        }
        cx.stop_propagation();
    }
}

#[derive(Clone, Copy)]
enum MenuItem {
    OpenHere,
    Cd,
    Edit,
    Follow,
    Upload,
    UploadFolder,
    Download,
    NewFile,
    NewFolder,
    Rename,
    Chmod,
    Delete,
    CopyPath,
    Refresh,
}

/// One change to the server's files.
enum Op {
    Rename(String, String),
    Touch(String),
    Mkdir(String),
    Chmod(String, u32),
    Remove(String),
}

impl Op {
    fn describe(&self) -> String {
        match self {
            Op::Rename(_, to) => format!("Renamed to {}", files::file_name(to)),
            Op::Touch(p) => format!("Created {}", files::file_name(p)),
            Op::Mkdir(p) => format!("Created folder {}", files::file_name(p)),
            Op::Chmod(p, m) => format!("Set {} to {m:o}", files::file_name(p)),
            Op::Remove(p) => format!("Deleted {}", files::file_name(p)),
        }
    }

    /// The change leaves a name that is not listed while hidden files are off.
    fn result_is_hidden(&self) -> bool {
        match self {
            Op::Rename(_, p) | Op::Touch(p) | Op::Mkdir(p) => is_hidden(files::file_name(p)),
            Op::Chmod(..) | Op::Remove(_) => false,
        }
    }

    async fn apply(self, sftp: &SftpSession) -> files::Result<()> {
        match self {
            Op::Rename(a, b) => files::rename(sftp, &a, &b).await,
            Op::Touch(p) => files::touch(sftp, &p).await,
            Op::Mkdir(p) => files::mkdir(sftp, &p).await,
            Op::Chmod(p, m) => files::chmod(sftp, &p, m).await,
            Op::Remove(p) => files::remove(sftp, &p).await,
        }
    }
}

/// Keeps the end of a long path, where the current folder is:
/// `/home/me/projects/app/src` → `…/app/src`.
fn short_path(path: &str, max: usize) -> String {
    if path.chars().count() <= max {
        return path.to_string();
    }
    let mut out = String::new();
    for part in path.rsplit('/').filter(|p| !p.is_empty()) {
        let next = if out.is_empty() { part.to_string() } else { format!("{part}/{out}") };
        if next.chars().count() + 2 > max && !out.is_empty() {
            break;
        }
        out = next;
    }
    format!("…/{out}")
}

/// Opens a local copy in the user's editor (the program the system uses for
/// that kind of file). Tests never launch one.
fn open_local(path: &Path, cx: &mut App) {
    if !cfg!(test) {
        cx.open_with_system(path);
    }
}

fn dirs_downloads() -> PathBuf {
    Some(crate::sshconfig::home().join("Downloads"))
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

// ---- Rendering ----

fn icon_button(id: impl Into<ElementId>, icon: impl Into<Icon>, tip: &'static str) -> Button {
    button(id).icon(icon.into()).ghost().xsmall().tooltip(tip)
}

impl FilePane {
    fn render_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let row = self.rows[ix].clone();
        let e = &row.entry;
        let selected = self.selected.as_deref() == Some(row.path.as_str());
        let icon = match (e.is_dir, row.open) {
            (true, true) => IconName::FolderOpen,
            (true, false) => IconName::Folder,
            _ => IconName::File,
        };
        let chevron = if row.open { IconName::ChevronDown } else { IconName::ChevronRight };
        let loading = self.loading.contains(&row.path);
        let menu_row = row.clone();
        let mut el = div()
            .id(("file", ix))
            .test_support()
            .h(px(ROW_H))
            .flex()
            .items_center()
            .gap(t::SP_1)
            .pl(px(8. + row.depth as f32 * 14.))
            .pr(t::SP_2)
            .text_size(t::TEXT_SM)
            .text_color(c(if selected { t::TEXT } else { t::TEXT_MUTED }))
            .when(selected, |el| el.bg(c(t::BG_ACTIVE)))
            .when(!selected, |el| el.hover(|s| s.bg(c(t::BG_HOVER))))
            .child(
                div().w(px(12.)).flex_none().when(e.is_dir, |el| {
                    el.child(Icon::new(chevron).size(px(12.)).text_color(c(t::TEXT_FAINT)))
                }),
            )
            .child(Icon::new(icon).size(px(14.)).flex_none().text_color(c(t::TEXT_FAINT)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(if e.is_link { format!("{} →", e.name) } else { e.name.clone() }),
            )
            .when(loading, |el| el.child(div().text_size(t::TEXT_XS).text_color(c(t::TEXT_FAINT)).child("…")))
            .when(!e.is_dir, |el| {
                el.child(div().flex_none().text_size(t::TEXT_XS).text_color(c(t::TEXT_FAINT)).child(files::human_size(e.size)))
            })
            .on_click(cx.listener(move |p, ev: &ClickEvent, window, cx| p.click_row(ix, ev, window, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |p, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    p.open_menu(ev.position, Some(menu_row.clone()), cx);
                }),
            )
            .on_drag(DraggedEntry { path: row.path.clone(), name: e.name.clone() }, |d, _, _, cx| {
                cx.new(|_| DragGhost(d.name.clone()))
            });
        if e.is_dir {
            let (a, b) = (row.path.clone(), row.path.clone());
            el = el
                .drag_over::<DraggedEntry>(|s, _, _, _| s.bg(c(t::BG_ACTIVE)))
                .drag_over::<ExternalPaths>(|s, _, _, _| s.bg(c(t::BG_ACTIVE)))
                .on_drop(cx.listener(move |p, d: &DraggedEntry, _, cx| p.move_into(d.path.clone(), a.clone(), cx)))
                .on_drop(cx.listener(move |p, paths: &ExternalPaths, _, cx| p.upload(paths.paths().to_vec(), b.clone(), cx)));
        }
        el.into_any_element()
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = if self.root.is_empty() { "Files".to_string() } else { short_path(&self.root, 13) };
        let full = self.root.clone();
        div()
            .flex()
            .items_center()
            .gap(t::SP_1)
            .h(px(36.))
            .px(t::SP_2)
            .child(
                div()
                    .id("files-path")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(t::TEXT_SM)
                    .text_color(c(t::TEXT))
                    .font_family(t::MONO_FONT)
                    .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(full.clone()).build(window, cx))
                    .child(shown),
            )
            .child(
                icon_button("files-home", gpui_kit::assets::IconName::House, "Home folder")
                    .on_click(cx.listener(|p, _, _, cx| p.go_home(cx))),
            )
            .child(
                icon_button("files-terminal", IconName::SquareTerminal, "Go to the terminal's folder")
                    .on_click(cx.listener(|p, _, _, cx| p.go_to_terminal(cx))),
            )
            .child(icon_button("files-up", IconName::ArrowUp, "Parent folder").on_click(cx.listener(|p, _, _, cx| p.up(cx))))
            .child(icon_button("files-refresh", IconName::RefreshCw, "Refresh").on_click(cx.listener(|p, _, _, cx| p.refresh(cx))))
            .child(
                button("files-hidden")
                    .label(".*")
                    .ghost()
                    .xsmall()
                    .tooltip(if self.show_hidden { "Hide hidden files" } else { "Show hidden files" })
                    .when(self.show_hidden, |b| b.selected(true))
                    .on_click(cx.listener(|p, _, _, cx| cx.emit(FilesEvent::ShowHidden(!p.show_hidden)))),
            )
            .child(
                icon_button("files-follow", if self.follow { IconName::Eye } else { IconName::EyeOff }, "Follow the terminal's folder")
                    .when(self.follow, |b| b.selected(true))
                    .on_click(cx.listener(|p, _, _, cx| p.toggle_follow(cx))),
            )
            .child(icon_button("files-upload", IconName::Plus, "Upload files here").on_click(cx.listener(|p, _, _, cx| {
                let dir = p.root.clone();
                p.pick_upload(dir, false, cx)
            })))
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let quiet = |s: String| {
            div()
                .p(t::SP_4)
                .text_size(t::TEXT_SM)
                .text_color(c(t::TEXT_MUTED))
                .child(s)
                .into_any_element()
        };
        match &self.status {
            Status::Idle | Status::Starting => quiet("Opening files…".into()),
            Status::Failed(e) => quiet(e.clone()),
            Status::Ready if !self.children.contains_key(&self.root) => quiet("Loading…".into()),
            Status::Ready if self.rows.is_empty() && !self.children[&self.root].is_empty() => {
                quiet("Everything in this folder is hidden. The .* button shows it.".into())
            }
            Status::Ready if self.rows.is_empty() => quiet("This folder is empty. Drop files here to upload them.".into()),
            Status::Ready => uniform_list(
                "file-list",
                self.rows.len(),
                cx.processor(|p, range: std::ops::Range<usize>, _, cx| range.map(|ix| p.render_row(ix, cx)).collect::<Vec<_>>()),
            )
            .track_scroll(&self.scroll)
            .flex_1()
            .into_any_element(),
        }
    }

    fn render_transfers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div().flex().flex_col().children(self.transfers.iter().map(|tr| {
            let done = tr.progress.done.load(Ordering::Relaxed);
            let total = tr.progress.total.load(Ordering::Relaxed).max(1);
            let frac = (done as f32 / total as f32).clamp(0.0, 1.0);
            let (status, color) = match &tr.state {
                TransferState::Running => (format!("{}%", (frac * 100.0) as u32), t::ACCENT),
                TransferState::Done => ("Done".to_string(), t::OK),
                TransferState::Failed(e) => (e.clone(), t::BAD),
            };
            let id = tr.id;
            let progress = tr.progress.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .px(t::SP_3)
                .py(t::SP_1)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(t::SP_2)
                        .text_size(t::TEXT_XS)
                        .child(div().text_color(c(t::TEXT_FAINT)).child(if tr.upload { "↑" } else { "↓" }))
                        .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(tr.label.clone()))
                        .child(div().text_color(c(t::TEXT_MUTED)).child(status))
                        .when(tr.state == TransferState::Running, |el| {
                            el.child(
                                div()
                                    .id(("cancel-transfer", id))
                                    .px(t::SP_1)
                                    .rounded(t::RADIUS_SM)
                                    .text_color(c(t::TEXT_MUTED))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c(t::BG_ACTIVE)).text_color(c(t::TEXT)))
                                    .child("×")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        progress.cancel.store(true, Ordering::Relaxed);
                                        cx.notify();
                                    })),
                            )
                        }),
                )
                .child(
                    div()
                        .h(px(2.))
                        .w_full()
                        .rounded_full()
                        .bg(c(t::BG_HOVER))
                        .child(div().h_full().rounded_full().bg(c(color)).w(relative(frac))),
                )
        }))
    }
}

impl Render for FilePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(id) = self.pending_sudo.take() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).masked(!cfg!(feature = "gui-test")).placeholder("Your password for sudo")
            });
            let sub = cx.subscribe_in(&input, window, |p, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    p.submit(window, cx);
                }
            });
            self._subs = vec![sub];
            input.update(cx, |s, cx| s.focus(window, cx));
            self.dialog = Some(Dialog::Sudo { edit: id, input, error: None, busy: false });
        }
        div()
            .id("files")
            .test_support()
            .key_context("FilePane")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .w(px(PANE_W))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(c(t::BG_SIDEBAR))
            .child(self.render_header(cx))
            .child(
                div()
                    .id("files-body")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .drag_over::<ExternalPaths>(|s, _, _, _| s.bg(c(t::BG_HOVER)))
                    .on_drop(cx.listener(|p, paths: &ExternalPaths, _, cx| {
                        let dir = p.root.clone();
                        p.upload(paths.paths().to_vec(), dir, cx)
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|p, ev: &MouseDownEvent, _, cx| {
                            if matches!(p.status, Status::Ready) {
                                p.open_menu(ev.position, None, cx)
                            }
                        }),
                    )
                    .child(self.render_body(cx)),
            )
            .child(self.render_transfers(cx))
            .when_some(self.note.clone(), |el, (text, bad)| {
                el.child(
                    div()
                        .id("files-note")
                        .px(t::SP_3)
                        .py(t::SP_2)
                        .text_size(t::TEXT_XS)
                        .text_color(c(if bad { t::BAD } else { t::TEXT_MUTED }))
                        .child(text),
                )
            })
    }
}

// ---- The menu and dialogs, drawn over the whole window ----

impl FilePane {
    pub fn render_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some(menu) = &self.menu {
            return Some(self.render_menu(menu.at, menu.row.clone(), window, cx));
        }
        let dialog = self.dialog.as_ref()?;
        let card = self.render_dialog(dialog, cx);
        Some(
            div()
                .id("file-dialog-backdrop")
                .test_support()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x00000066))
                .on_mouse_down(MouseButton::Left, cx.listener(|p, _, window, cx| p.close_overlay(window, cx)))
                .child(
                    div()
                        .key_context("FileDialog")
                        .on_action(cx.listener(Self::dismiss))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(card),
                )
                .into_any_element(),
        )
    }

    fn render_menu(&self, at: Point<Pixels>, row: Option<Row>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let items: Vec<(MenuItem, &str)> = match &row {
            Some(r) if r.entry.is_dir => vec![
                (MenuItem::OpenHere, "Open here"),
                (MenuItem::Cd, "cd here in the terminal"),
                (MenuItem::Upload, "Upload files here…"),
                (MenuItem::UploadFolder, "Upload folder here…"),
                (MenuItem::Download, "Download…"),
                (MenuItem::NewFile, "New file…"),
                (MenuItem::NewFolder, "New folder…"),
                (MenuItem::Rename, "Rename…"),
                (MenuItem::Chmod, "Permissions…"),
                (MenuItem::CopyPath, "Copy path"),
                (MenuItem::Delete, "Delete…"),
            ],
            Some(_) => vec![
                (MenuItem::Edit, "Edit in local editor"),
                (MenuItem::Follow, "Follow in a new tab"),
                (MenuItem::Download, "Download…"),
                (MenuItem::Rename, "Rename…"),
                (MenuItem::Chmod, "Permissions…"),
                (MenuItem::CopyPath, "Copy path"),
                (MenuItem::Delete, "Delete…"),
            ],
            None => vec![
                (MenuItem::NewFile, "New file…"),
                (MenuItem::NewFolder, "New folder…"),
                (MenuItem::Upload, "Upload files here…"),
                (MenuItem::UploadFolder, "Upload folder here…"),
                (MenuItem::Cd, "cd here in the terminal"),
                (MenuItem::Refresh, "Refresh"),
            ],
        };
        // Keep the menu inside the window.
        let h = items.len() as f32 * 28. + 8.;
        let win = window.viewport_size();
        let x = at.x.min(win.width - px(220.));
        let y = at.y.min(win.height - px(h));
        div()
            .id("file-menu-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(MouseButton::Left, cx.listener(|p, _, window, cx| p.close_overlay(window, cx)))
            .on_mouse_down(MouseButton::Right, cx.listener(|p, _, window, cx| p.close_overlay(window, cx)))
            .child(
                div()
                    .absolute()
                    .left(x)
                    .top(y)
                    .w(px(210.))
                    .py(t::SP_1)
                    .rounded(t::RADIUS)
                    .bg(c(t::BG_ELEVATED))
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .children(items.into_iter().enumerate().map(|(i, (item, label))| {
                        let danger = matches!(item, MenuItem::Delete);
                        div()
                            .id(("file-menu", i))
                            .test_support()
                            .h(px(28.))
                            .px(t::SP_3)
                            .flex()
                            .items_center()
                            .text_size(t::TEXT_SM)
                            .text_color(c(if danger { t::BAD } else { t::TEXT }))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(t::BG_ACTIVE)))
                            .child(label)
                            .on_click(cx.listener(move |p, _, window, cx| p.menu_action(item, window, cx)))
                    })),
            )
            .into_any_element()
    }

    fn render_dialog(&self, d: &Dialog, cx: &mut Context<Self>) -> AnyElement {
        let card = div().w(px(400.)).flex().flex_col().gap(t::SP_2).p(t::SP_6).rounded(t::RADIUS).bg(c(t::BG_ELEVATED));
        let title = |s: String| div().text_size(t::TEXT_LG).text_color(c(t::TEXT)).child(s);
        let text = |s: String| div().text_size(t::TEXT_SM).text_color(c(t::TEXT_MUTED)).child(s);
        let err = |e: &Option<String>| e.clone().map(|e| div().text_size(t::TEXT_XS).text_color(c(t::BAD)).child(e));
        let buttons = |ok: &'static str, danger: bool, busy: bool| {
            div()
                .pt(t::SP_2)
                .flex()
                .gap(t::SP_2)
                .justify_end()
                .child(
                    button("file-cancel")
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|p, _, window, cx| p.close_overlay(window, cx))),
                )
                .child(
                    button("file-ok")
                        .when(danger, |b| b.danger())
                        .when(!danger, |b| b.primary())
                        .label(ok)
                        .loading(busy)
                        .when(busy, |b| b.cursor_default())
                        .on_click(cx.listener(|p, _, window, cx| p.submit(window, cx))),
                )
        };
        match d {
            Dialog::Input { ask, input, error } => {
                let (head, ok) = match ask {
                    Ask::Rename(p) => (format!("Rename {}", files::file_name(p)), "Rename"),
                    Ask::NewFile(dir) => (format!("New file in {}", files::file_name(dir)), "Create"),
                    Ask::NewFolder(dir) => (format!("New folder in {}", files::file_name(dir)), "Create"),
                    Ask::Chmod(p) => {
                        let now = self.find(p).map(|e| format!(" ({})", files::mode_string(e.is_dir, e.mode))).unwrap_or_default();
                        (format!("Permissions of {}{now}", files::file_name(p)), "Apply")
                    }
                };
                card.child(title(head))
                    .child(Input::new(input).id("file-input"))
                    .when_some(err(error), |el, e| el.child(e))
                    .child(buttons(ok, false, false))
                    .into_any_element()
            }
            Dialog::Delete { path, is_dir } => card
                .child(title(format!("Delete {}?", files::file_name(path))))
                .child(text(if *is_dir {
                    "The folder and everything in it will be deleted from the server. This cannot be undone.".into()
                } else {
                    "The file will be deleted from the server. This cannot be undone.".into()
                }))
                .child(buttons("Delete", true, false))
                .into_any_element(),
            Dialog::Changed { edit } => {
                let name = self.edits.iter().find(|e| e.id == *edit).map(|e| files::file_name(&e.remote).to_string()).unwrap_or_default();
                card.child(title(format!("{name} changed on the server")))
                    .child(text(
                        "Someone changed it since you opened it. Uploading your copy replaces their changes.".into(),
                    ))
                    .child(buttons("Upload mine", true, false))
                    .into_any_element()
            }
            Dialog::Stale { edit } => {
                let id = *edit;
                let name = self.edits.iter().find(|e| e.id == id).map(|e| files::file_name(&e.remote).to_string()).unwrap_or_default();
                card.child(title(format!("Which {name}?")))
                    .child(text(
                        "It changed on the server, and your local copy has changes that were not uploaded. \
                         Opening the server's version drops yours."
                            .into(),
                    ))
                    .child(
                        div()
                            .pt(t::SP_2)
                            .flex()
                            .gap(t::SP_2)
                            .justify_end()
                            .child(
                                button("file-cancel")
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|p, _, window, cx| p.close_overlay(window, cx))),
                            )
                            .child(button("file-mine").label("Open mine").on_click(cx.listener(
                                move |p, _, window, cx| {
                                    p.close_overlay(window, cx);
                                    p.open_copy(id, cx);
                                },
                            )))
                            .child(
                                button("file-ok")
                                    .danger()
                                    .label("Open the server's")
                                    .on_click(cx.listener(|p, _, window, cx| p.submit(window, cx))),
                            ),
                    )
                    .into_any_element()
            }
            Dialog::Sudo { edit, input, error, busy } => {
                let name = self.edits.iter().find(|e| e.id == *edit).map(|e| e.remote.clone()).unwrap_or_default();
                card.child(title("Save with sudo?".into()))
                    .child(text(format!(
                        "You may not write {name}. With sudo, a backup is kept until the new contents are checked, \
                         and the file keeps its owner and permissions. The password is not saved."
                    )))
                    .child(Input::new(input).id("sudo-password"))
                    .when_some(err(error), |el, e| el.child(e))
                    .child(buttons("Save with sudo", false, *busy))
                    .into_any_element()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn long_paths_keep_their_end() {
        assert_eq!(super::short_path("/etc", 24), "/etc");
        assert_eq!(super::short_path("/c/Users/someone/Desktop/Projects", 24), "…/Desktop/Projects");
        assert_eq!(super::short_path("/a/averyveryverylongfoldername-here", 10), "…/averyveryverylongfoldername-here");
    }
}

#[cfg(test)]
impl FilePane {
    pub fn test_root(&self) -> String {
        self.root.clone()
    }
    /// Names in the tree, indented two spaces per level.
    pub fn test_rows(&self) -> Vec<String> {
        self.rows.iter().map(|r| format!("{}{}", "  ".repeat(r.depth), r.entry.name)).collect()
    }
    pub fn test_row(&self, name: &str) -> usize {
        self.rows.iter().position(|r| r.entry.name == name).unwrap_or_else(|| panic!("no row {name}: {:?}", self.test_rows()))
    }
    pub fn test_mode(&self, name: &str) -> u32 {
        self.rows[self.test_row(name)].entry.mode
    }
    pub fn test_dialog(&self) -> &'static str {
        match (&self.dialog, self.pending_sudo) {
            (_, Some(_)) | (Some(Dialog::Sudo { .. }), _) => "sudo",
            (Some(Dialog::Input { .. }), _) => "input",
            (Some(Dialog::Delete { .. }), _) => "delete",
            (Some(Dialog::Changed { .. }), _) => "changed",
            (Some(Dialog::Stale { .. }), _) => "stale",
            (None, _) if self.menu.is_some() => "menu",
            (None, _) => "",
        }
    }
    pub fn test_edit(&self, name: &str) -> Option<PathBuf> {
        self.edits.iter().find(|e| files::file_name(&e.remote) == name).map(|e| e.local.clone())
    }
    /// Opens a file in the local editor, by its path under the pane's folder.
    pub fn test_open(&mut self, name: &str, cx: &mut Context<Self>) {
        self.edit(files::join(&self.root, name), cx);
    }
    pub fn test_dialog_error(&self) -> Option<String> {
        match &self.dialog {
            Some(Dialog::Sudo { error, .. }) | Some(Dialog::Input { error, .. }) => error.clone(),
            _ => None,
        }
    }
    pub fn test_note(&self) -> String {
        self.note.as_ref().map(|n| n.0.clone()).unwrap_or_default()
    }
    pub fn test_following(&self) -> bool {
        self.follow
    }
    pub fn test_transfers(&self) -> Vec<String> {
        self.transfers
            .iter()
            .map(|t| match &t.state {
                TransferState::Running => format!("{} running", t.label),
                TransferState::Done => format!("{} done", t.label),
                TransferState::Failed(e) => format!("{} failed: {e}", t.label),
            })
            .collect()
    }
}
