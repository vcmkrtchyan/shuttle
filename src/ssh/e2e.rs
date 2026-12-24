//! End-to-end tests against the disposable local server in
//! examples/test_server.rs. They are ignored by default; run with:
//!
//!   cargo run --release --example test_server &
//!   cargo test --release -- --ignored --test-threads 1 --nocapture

use std::io::Write as _;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use zeroize::Zeroizing;

use std::path::PathBuf;

use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, PrivateKey};

use super::{Input, Params, SecretKind, SessionEvent, Target};
use crate::terminal::{Size, Terminal, snapshot};

const PORT: u16 = 2222;

struct Live {
    terminal: Terminal,
    input: mpsc::UnboundedSender<Input>,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    remote: Option<super::Remote>,
    rt: tokio::runtime::Runtime,
    _db: tempdir::Dir,
}

mod tempdir {
    pub struct Dir(pub std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    pub fn new(tag: &str) -> Dir {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("shuttle-test-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::create_dir_all(&p);
        Dir(p)
    }
}

fn screen_text(t: &Terminal) -> String {
    let term = t.term.lock();
    let f = snapshot::take(&*term);
    (0..f.rows)
        .map(|r| f.row(r).iter().map(|c| c.c).collect::<String>().trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn connect(user: &str, password: &str, db: Option<tempdir::Dir>) -> (Live, Result<(), String>) {
    connect_with(user, Auth { password: Some(password), ..Default::default() }, db)
}

#[derive(Default)]
struct Auth<'a> {
    password: Option<&'a str>,
    passphrase: Option<&'a str>,
    identities: Vec<PathBuf>,
    known_hosts: Option<PathBuf>,
    /// Fail instead of trusting an unknown host key.
    no_prompt: bool,
}

fn connect_with(user: &str, auth: Auth, db: Option<tempdir::Dir>) -> (Live, Result<(), String>) {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let db = db.unwrap_or_else(|| tempdir::new(user));
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (out_tx, out_rx) = mpsc::channel(16);
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let size = Size { cols: 120, rows: 40, cell_w: 8, cell_h: 18 };
    let terminal = Terminal::new(size, in_tx.clone());
    terminal.spawn_parser(out_rx);
    let params = Params {
        target: Target { host: "127.0.0.1".into(), port: PORT, user: user.into() },
        password: auth.password.map(|p| Zeroizing::new(p.to_string())),
        passphrase: auth.passphrase.map(|p| Zeroizing::new(p.to_string())),
        identities: auth.identities,
        known_hosts: auth.known_hosts,
        db_path: db.0.join("data.db"),
        cols: 120,
        rows: 40,
    };
    rt.spawn(super::run(params, ev_tx, in_rx, out_tx));
    let mut remote = None;
    let result = rt.block_on(async {
        loop {
            match tokio::time::timeout(Duration::from_secs(20), ev_rx.recv()).await {
                Err(_) => return Err("timed out".to_string()),
                Ok(None) => return Err("events closed".to_string()),
                Ok(Some(SessionEvent::HostKeyPrompt { reply, .. })) => {
                    if auth.no_prompt {
                        let _ = reply.send(false);
                        return Err("asked about the host key".to_string());
                    }
                    let _ = reply.send(true);
                }
                Ok(Some(SessionEvent::NeedSecret(kind))) => return Err(format!("need {kind:?}")),
                Ok(Some(SessionEvent::Connected(r))) => {
                    remote = Some(r);
                    return Ok(());
                }
                Ok(Some(SessionEvent::Failed { title, detail })) => return Err(format!("{title}: {detail}")),
                Ok(Some(_)) => {}
            }
        }
    });
    (Live { terminal, input: in_tx, events: ev_rx, remote, rt, _db: db }, result)
}

fn wait_for(live: &Live, text: &str, timeout: Duration) -> Option<Duration> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if screen_text(&live.terminal).contains(text) {
            return Some(start.elapsed());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

#[test]
#[ignore]
fn e2e_shell_roundtrip() {
    let (live, r) = connect("tester", "test", None);
    r.expect("connect");
    assert!(wait_for(&live, "PS ", Duration::from_secs(20)).is_some(), "no prompt:\n{}", screen_text(&live.terminal));
    let _ = live.input.send(Input::Bytes(b"echo ('round' + 'trip-ok')\r".to_vec()));
    let t = wait_for(&live, "roundtrip-ok", Duration::from_secs(10));
    assert!(t.is_some(), "no echo:\n{}", screen_text(&live.terminal));
    println!("shell roundtrip: {:?}", t.unwrap());
}

#[test]
#[ignore]
fn e2e_wrong_password_is_reported() {
    let (_live, r) = connect("tester", "nope", None);
    let err = r.expect_err("must fail");
    assert!(err.contains("Sign-in failed"), "{err}");
    assert!(!err.contains("nope"), "error must not contain the password");
}

#[test]
#[ignore]
fn e2e_known_host_key_is_not_asked_again() {
    let db = tempdir::new("known");
    let path = db.0.clone();
    let (live, r) = connect("tester", "test", Some(db));
    r.expect("first connect");
    drop(live.input);
    drop(live.rt);
    // Second connection with the same database: no prompt expected.
    let (mut live2, r2) = connect("tester", "test", Some(tempdir::Dir(path)));
    r2.expect("second connect");
    while let Ok(ev) = live2.events.try_recv() {
        assert!(!matches!(ev, SessionEvent::HostKeyPrompt { .. }), "asked again for a known key");
    }
}

/// The 500 MB log test, plus the UI-stall proxy: while output floods in, take
/// a snapshot every few milliseconds the way the UI does each frame, and
/// record the longest one.
#[test]
#[ignore]
fn e2e_flood_500mb() {
    let (live, r) = connect("flood", "test", None);
    r.expect("connect");
    let start = Instant::now();
    let mut worst = Duration::ZERO;
    let mut frames = 0u32;
    let mut done = false;
    while start.elapsed() < Duration::from_secs(300) {
        let t0 = Instant::now();
        let text = {
            let term = live.terminal.term.lock();
            let f = snapshot::take(&*term);
            // Join visible rows, as the renderer reads them.
            (0..f.rows).map(|r| f.row(r).iter().map(|c| c.c).collect::<String>()).collect::<String>()
        };
        live.terminal.dirty.store(false, Ordering::Release);
        worst = worst.max(t0.elapsed());
        frames += 1;
        if text.contains("flood done") {
            done = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    let secs = start.elapsed().as_secs_f64();
    println!("500 MB flood: done={done} in {secs:.1}s ({:.0} MB/s), {frames} snapshots, longest {:?}", 500.0 / secs, worst);
    assert!(done, "flood did not finish:\n{}", screen_text(&live.terminal));
    assert!(worst < Duration::from_millis(16), "a snapshot took {worst:?}");
}

/// Ctrl+C must get through while output floods in.
#[test]
#[ignore]
fn e2e_ctrl_c_during_flood() {
    let (live, r) = connect("flood", "test", None);
    r.expect("connect");
    std::thread::sleep(Duration::from_secs(2));
    let sent = Instant::now();
    let _ = live.input.send(Input::Bytes(vec![3]));
    let t = wait_for(&live, "^C received", Duration::from_secs(10));
    println!("Ctrl+C during flood: stopped after {:?}", sent.elapsed());
    assert!(t.is_some(), "Ctrl+C did not stop the flood:\n{}", screen_text(&live.terminal));
    assert!(t.unwrap() < Duration::from_millis(500), "Ctrl+C took {:?}", t.unwrap());
}

// ---- Keys and known_hosts ----

/// The test server accepts keys listed in this file (see examples/test_server.rs).
const AUTHORIZED: &str = "target/test_authorized_keys";

fn new_key(dir: &tempdir::Dir, name: &str, passphrase: Option<&str>) -> (PathBuf, String) {
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let public = key.public_key().to_openssh().unwrap();
    let key = match passphrase {
        Some(p) => key.encrypt(&mut rand::rng(), p).unwrap(),
        None => key,
    };
    let path = dir.0.join(name);
    key.write_openssh_file(&path, LineEnding::LF).unwrap();
    (path, public)
}

fn authorize(public: &[&str]) {
    std::fs::write(AUTHORIZED, public.join("\n")).unwrap();
}

#[test]
#[ignore]
fn e2e_key_signs_in_without_a_password() {
    let db = tempdir::new("key");
    let (other, _) = new_key(&db, "other", None);
    let (key, public) = new_key(&db, "id_ed25519", None);
    authorize(&[&public]);
    // A key the server does not know is skipped; the next one works.
    let (live, r) = connect_with("tester", Auth { identities: vec![other, key], ..Default::default() }, Some(db));
    r.expect("key sign-in");
    assert!(wait_for(&live, "PS ", Duration::from_secs(20)).is_some());
}

#[test]
#[ignore]
fn e2e_rejected_key_asks_for_a_password() {
    let db = tempdir::new("rejected");
    let (key, _) = new_key(&db, "id_ed25519", None);
    authorize(&[]);
    let (_live, r) = connect_with("tester", Auth { identities: vec![key.clone()], ..Default::default() }, Some(db));
    assert_eq!(r.unwrap_err(), format!("need {:?}", SecretKind::Password { keys_tried: true }));
    // With the password as well, it signs in.
    let db = tempdir::new("rejected2");
    let (_live, r) =
        connect_with("tester", Auth { identities: vec![key], password: Some("test"), ..Default::default() }, Some(db));
    r.expect("password after a rejected key");
}

#[test]
#[ignore]
fn e2e_protected_key_asks_for_its_passphrase() {
    let db = tempdir::new("locked");
    let (key, public) = new_key(&db, "id_locked", Some("open sesame"));
    authorize(&[&public]);
    let (_l, r) = connect_with("tester", Auth { identities: vec![key.clone()], ..Default::default() }, None);
    assert_eq!(r.unwrap_err(), format!("need {:?}", SecretKind::Passphrase { key: "id_locked".into(), wrong: false }));
    let (_l, r) =
        connect_with("tester", Auth { identities: vec![key.clone()], passphrase: Some("nope"), ..Default::default() }, None);
    assert_eq!(r.unwrap_err(), format!("need {:?}", SecretKind::Passphrase { key: "id_locked".into(), wrong: true }));
    let (_l, r) = connect_with(
        "tester",
        Auth { identities: vec![key], passphrase: Some("open sesame"), ..Default::default() },
        Some(db),
    );
    r.expect("the right passphrase opens the key");
}

fn server_public_key() -> String {
    let key = PrivateKey::read_openssh_file(std::path::Path::new("target/test_server_key")).unwrap();
    key.public_key().to_openssh().unwrap()
}

#[test]
#[ignore]
fn e2e_known_hosts_from_openssh_are_trusted() {
    let db = tempdir::new("kh");
    let kh = db.0.join("known_hosts");
    std::fs::write(&kh, format!("[127.0.0.1]:{PORT} {}\n", server_public_key())).unwrap();
    let (_l, r) = connect_with(
        "tester",
        Auth { password: Some("test"), known_hosts: Some(kh), no_prompt: true, ..Default::default() },
        Some(db),
    );
    r.expect("a host in known_hosts is not asked about");
}

#[test]
#[ignore]
fn e2e_changed_key_in_known_hosts_is_blocked() {
    let db = tempdir::new("kh-changed");
    let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let kh = db.0.join("known_hosts");
    std::fs::write(&kh, format!("[127.0.0.1]:{PORT} {}\n", other.public_key().to_openssh().unwrap())).unwrap();
    let (_l, r) =
        connect_with("tester", Auth { password: Some("test"), known_hosts: Some(kh), ..Default::default() }, Some(db));
    let err = r.unwrap_err();
    assert!(err.starts_with("Host key changed"), "{err}");
}

#[test]
#[ignore]
fn e2e_rsa_key_signs_in() {
    // A user's key may be RSA: it must sign with rsa-sha2, not the old ssh-rsa.
    let db = tempdir::new("rsa");
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Rsa { hash: None }).unwrap();
    let path = db.0.join("id_rsa");
    key.write_openssh_file(&path, LineEnding::LF).unwrap();
    authorize(&[&key.public_key().to_openssh().unwrap()]);
    let (live, r) = connect_with("tester", Auth { identities: vec![path], ..Default::default() }, Some(db));
    r.expect("RSA key sign-in");
    assert!(wait_for(&live, "PS ", Duration::from_secs(20)).is_some());
}


// ---- Files and stats, on the same connection as the shell ----

use crate::files::{self, Progress};

/// The test server's files live here (its SFTP home).
fn test_home() -> PathBuf {
    std::env::current_dir().unwrap().join("target").join("test_home")
}

fn fresh_dir(name: &str) -> (PathBuf, String) {
    let local = test_home().join(name);
    let _ = std::fs::remove_dir_all(&local);
    std::fs::create_dir_all(&local).unwrap();
    (local, name.to_string())
}

#[test]
#[ignore]
fn e2e_files_over_the_shells_connection() {
    let (live, r) = connect("tester", "test", None);
    r.expect("connect");
    let remote = live.remote.clone().unwrap();
    live.rt.block_on(async {
        let sftp = remote.sftp().await.expect("sftp on the same connection");
        let home = files::home(&sftp).await.unwrap();
        assert!(home.ends_with("/target/test_home"), "{home}");
        let (local, name) = fresh_dir("e2e-files");
        let dir = files::join(&home, &name);

        // Create, list, rename, chmod.
        files::mkdir(&sftp, &files::join(&dir, "sub")).await.unwrap();
        files::touch(&sftp, &files::join(&dir, "a.txt")).await.unwrap();
        assert!(files::touch(&sftp, &files::join(&dir, "a.txt")).await.is_err(), "touch never overwrites");
        files::write(&sftp, &files::join(&dir, "a.txt"), b"hello").await.unwrap();
        let list = files::list(&sftp, &dir).await.unwrap();
        let names: Vec<_> = list.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
        assert_eq!(names, [("sub", true), ("a.txt", false)]);
        assert_eq!(list[1].size, 5);
        files::rename(&sftp, &files::join(&dir, "a.txt"), &files::join(&dir, "b.txt")).await.unwrap();
        assert!(local.join("b.txt").exists());
        files::chmod(&sftp, &files::join(&dir, "b.txt"), 0o600).await.unwrap();
        assert_eq!(files::stat(&sftp, &files::join(&dir, "b.txt")).await.unwrap().mode, 0o600);

        // Upload and download a folder, with progress.
        let src = test_home().join("e2e-upload-src");
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(src.join("inner")).unwrap();
        std::fs::write(src.join("one.bin"), vec![7u8; 300_000]).unwrap();
        std::fs::write(src.join("inner").join("two.txt"), b"two").unwrap();
        let p = Progress::default();
        files::upload(&sftp, &src, &files::join(&dir, "up"), &p).await.unwrap();
        assert_eq!(p.done.load(Ordering::Relaxed), 300_003);
        assert_eq!(p.total.load(Ordering::Relaxed), 300_003);
        assert_eq!(std::fs::read(local.join("up").join("inner").join("two.txt")).unwrap(), b"two");
        let down = std::env::temp_dir().join(format!("shuttle-down-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&down);
        let p = Progress::default();
        files::download(&sftp, &files::join(&dir, "up"), &down, &p).await.unwrap();
        assert_eq!(std::fs::read(down.join("one.bin")).unwrap().len(), 300_000);
        assert_eq!(p.done.load(Ordering::Relaxed), 300_003);

        // A cancelled download leaves nothing behind.
        let p = Progress::default();
        p.cancel.store(true, Ordering::Relaxed);
        let partial = down.join("cancelled.bin");
        let r = files::download(&sftp, &files::join(&dir, "up/one.bin"), &partial, &p).await;
        assert_eq!(r, Err(files::FileError::Cancelled));
        assert!(std::fs::read_dir(&down).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with("cancelled")));
        let _ = std::fs::remove_dir_all(&down);
        let _ = std::fs::remove_dir_all(&src);

        // Delete a folder with everything in it.
        files::remove(&sftp, &files::join(&dir, "up")).await.unwrap();
        assert!(!local.join("up").exists());

        // The shell still works while files are in use.
        let _ = live.input.send(Input::Bytes(b"echo ('still' + '-here')\r".to_vec()));
    });
    assert!(wait_for(&live, "still-here", Duration::from_secs(20)).is_some(), "{}", screen_text(&live.terminal));
}

#[test]
#[ignore]
fn e2e_a_folder_of_50000_files() {
    let (local, name) = fresh_dir("e2e-50k");
    // Make the files directly on disk: this tests listing, not uploading.
    for i in 0..50_000 {
        std::fs::File::create(local.join(format!("file-{i:05}.log"))).unwrap();
    }
    let (live, r) = connect("tester", "test", None);
    r.expect("connect");
    let remote = live.remote.clone().unwrap();
    let took = live.rt.block_on(async {
        let sftp = remote.sftp().await.unwrap();
        let home = files::home(&sftp).await.unwrap();
        let start = Instant::now();
        let list = files::list(&sftp, &files::join(&home, &name)).await.unwrap();
        let took = start.elapsed();
        assert_eq!(list.len(), 50_000);
        assert_eq!(list[0].name, "file-00000.log");
        took
    });
    println!("listed 50,000 files in {} ms", took.as_millis());
    // Ctrl+C and typing still reach the shell straight after.
    let _ = live.input.send(Input::Bytes(b"echo ('after' + '-50k')\r".to_vec()));
    assert!(wait_for(&live, "after-50k", Duration::from_secs(20)).is_some());
    let _ = std::fs::remove_dir_all(&local);
}

#[test]
#[ignore]
fn e2e_sudo_save_keeps_owner_and_mode() {
    let (live, r) = connect("tester", "test", None);
    r.expect("connect");
    let remote = live.remote.clone().unwrap();
    let (local, name) = fresh_dir("e2e-sudo");
    std::fs::write(local.join("root-owned.conf"), b"listen 80\n").unwrap();
    live.rt.block_on(async {
        let sftp = remote.sftp().await.unwrap();
        let home = files::home(&sftp).await.unwrap();
        let target = files::join(&files::join(&home, &name), "root-owned.conf");
        files::chmod(&sftp, &target, 0o640).await.unwrap();
        let before = files::stat(&sftp, &target).await.unwrap();

        // A plain save is refused, as for a root-owned file.
        let plain = files::write(&sftp, &target, b"listen 8080\n").await;
        assert_eq!(plain, Err(files::FileError::PermissionDenied));

        // A wrong password changes nothing.
        let wrong = files::sudo_save(&remote, &sftp, &target, b"listen 8080\n", Zeroizing::new("nope".into())).await;
        assert!(matches!(&wrong, Err(files::FileError::Other(m)) if m.contains("did not accept")), "{wrong:?}");
        assert_eq!(std::fs::read(local.join("root-owned.conf")).unwrap(), b"listen 80\n");

        // The right one writes it, keeping mode, and leaves no temp or backup.
        files::sudo_save(&remote, &sftp, &target, b"listen 8080\n", Zeroizing::new("test".into())).await.unwrap();
        assert_eq!(std::fs::read(local.join("root-owned.conf")).unwrap(), b"listen 8080\n");
        let after = files::stat(&sftp, &target).await.unwrap();
        assert_eq!(after.mode, before.mode);
        let left: Vec<_> = std::fs::read_dir(&local).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left.len(), 1, "{left:?}");
        let temps = std::fs::read_dir(test_home()).unwrap().filter(|e| {
            e.as_ref().unwrap().file_name().to_string_lossy().starts_with(".shuttle-save-")
        });
        assert_eq!(temps.count(), 0, "the temporary file is deleted");
    });
    let _ = std::fs::remove_dir_all(&local);
}

#[test]
#[ignore]
fn e2e_stats_loop_reads_proc() {
    let (live, r) = connect("tester", "test", None);
    r.expect("connect");
    let remote = live.remote.clone().unwrap();
    let readings = live.rt.block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(crate::stats::run(remote, tx));
        let mut got = vec![];
        let deadline = Instant::now() + Duration::from_secs(20);
        while got.len() < 2 && Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
                Ok(Some(crate::stats::StatsEvent::Reading(s))) => got.push(s),
                Ok(Some(crate::stats::StatsEvent::Unavailable)) => panic!("stats unavailable"),
                _ => break,
            }
        }
        // Dropping the receiver ends the loop and closes its channel.
        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), task).await.expect("the loop stops").unwrap();
        got
    });
    assert_eq!(readings.len(), 2, "two readings about 2 s apart");
    let s = &readings[1];
    assert!(s.cpu.is_some());
    assert!(s.mem_total > 0 && s.mem_used <= s.mem_total);
    assert!(s.disk_total > 0);
    println!("{s:?}");
}

#[test]
#[ignore]
fn e2e_a_command_in_its_own_terminal() {
    let (live, r) = connect("tester", "test", None);
    r.expect("connect");
    let remote = live.remote.clone().unwrap();
    let (local, _) = fresh_dir("e2e-follow");
    std::fs::write(local.join("app.log"), "first line\n").unwrap();
    let size = Size { cols: 100, rows: 30, cell_w: 8, cell_h: 18 };
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (out_tx, out_rx) = mpsc::channel(16);
    let term = Terminal::new(size, in_tx.clone());
    term.spawn_parser(out_rx);
    let cmd = format!("tail -n 200 -F -- {}", files::sh_quote("e2e-follow/app.log"));
    let job = live.rt.spawn(async move { remote.terminal(cmd, 100, 30, in_rx, out_tx).await });
    let shows = |text: &str| {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(15) {
            if screen_text(&term).contains(text) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    };
    assert!(shows("first line"), "{}", screen_text(&term));
    std::fs::OpenOptions::new().append(true).open(local.join("app.log")).unwrap().write_all(b"appended later\n").unwrap();
    assert!(shows("appended later"), "{}", screen_text(&term));
    // Closing the tab ends it, and the shell tab is unaffected. (Ctrl+C
    // through Windows' pseudo-console does not reach Git's tail, so the test
    // server cannot show that; on Linux the pty delivers it.)
    let _ = in_tx.send(Input::Close);
    let reason = live.rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), job).await });
    assert!(reason.is_ok(), "closing ends the followed log");
    let _ = live.input.send(Input::Bytes(b"echo ('shell' + '-fine')\r".to_vec()));
    assert!(wait_for(&live, "shell-fine", Duration::from_secs(20)).is_some());
    let _ = std::fs::remove_dir_all(&local);
}

#[test]
#[ignore]
fn e2e_health_check_with_a_key() {
    // Uses a throwaway key listed for the test server, like the key tests.
    let dir = tempdir::new("health");
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let key_path = dir.0.join("id_ed25519");
    key.write_openssh_file(&key_path, LineEnding::LF).unwrap();
    let line = key.public_key().to_openssh().unwrap();
    let list = std::path::Path::new("target/test_authorized_keys");
    let old = std::fs::read_to_string(list).unwrap_or_default();
    std::fs::write(list, format!("{}\n{line}\n", old.trim_end())).unwrap();
    // Trust the host key first, as opening the server once would.
    let (first, r) = connect("tester", "test", Some(tempdir::Dir(dir.0.clone())));
    r.expect("connect");
    std::mem::forget(first._db);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let target = Target { host: "127.0.0.1".into(), port: PORT, user: "tester".into() };
    let h = rt.block_on(crate::stats::health::check(target.clone(), vec![key_path.clone()], None, dir.0.join("data.db")));
    assert!(matches!(h, crate::stats::health::Health::Good(_) | crate::stats::health::Health::Strained(_)), "{h:?}");
    println!("{h:?}");
    // An unknown host is never trusted silently.
    let other = tempdir::new("health-unknown");
    let h = rt.block_on(crate::stats::health::check(target, vec![key_path], None, other.0.join("data.db")));
    assert!(matches!(&h, crate::stats::health::Health::Down(m) if m.contains("not trusted")), "{h:?}");
    std::fs::write(list, old).unwrap();
}
