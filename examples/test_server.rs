//! Disposable local SSH server for testing the client. Never use it for
//! anything real: it accepts one fixed test password.
//!
//!   cargo run --release --example test_server -- [--port 2222] [--new-key]
//!
//! Any user with password `test` gets PowerShell in a Windows pseudo-console.
//! User `flood` instead gets 500 MB of log lines (or `--flood-mb N`), which
//! stop when Ctrl+C arrives, to test that input works during heavy output.
//! The host key is kept in target/test_server_key; `--new-key` replaces it, to
//! test the "host key changed" path. Public keys listed in
//! target/test_authorized_keys are accepted too.
//!
//! SFTP and commands (`exec`) work on target/test_home, through Git for
//! Windows' bash, so `/proc`, `df` and `sha256sum` exist. A fake `sudo`
//! accepts the password `test`. Files named `root-owned*` cannot be written
//! over SFTP, as if owned by root, to test saving with sudo.

#[path = "support/sftp.rs"]
mod sftp;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId, Pty};

const PASSWORD: &str = "test";
const GIT_BASH: &str = r"C:\Program Files\Git\usr\bin\bash.exe";

/// The fake sudo: reads one line, checks it, then runs the command. Like
/// the real one with `-S`, it reads the password from its input.
const FAKE_SUDO: &str = r#"#!/bin/sh
while [ $# -gt 0 ]; do case "$1" in -S|-k) shift;; -p) shift 2;; --) shift; break;; *) break;; esac; done
IFS= read -r pw || pw=
if [ "$pw" != "test" ]; then echo "Sorry, try again." >&2; echo "sudo: 1 incorrect password attempt" >&2; exit 1; fi
exec "$@"
"#;

/// Absolute paths the server uses, made at start.
struct Paths {
    home: std::path::PathBuf,
    bin: std::path::PathBuf,
}

fn paths() -> Paths {
    let root = std::env::current_dir().unwrap().join("target");
    let home = root.join("test_home");
    let bin = root.join("test_bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("sudo"), FAKE_SUDO).unwrap();
    Paths { home, bin }
}

/// Windows' command line mangles quotes on the way into bash, so each
/// command is written to a script file and bash runs that.
fn script(command: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::current_dir().unwrap().join("target").join("test_cmds");
    std::fs::create_dir_all(&dir).unwrap();
    let n = N.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("cmd-{}-{n}.sh", std::process::id()));
    std::fs::write(&path, command).unwrap();
    path
}

/// Runs `command` with Git's bash in the test home, with the fake sudo first
/// on the PATH.
fn bash(command: &str) -> tokio::process::Command {
    let p = paths();
    let git = std::path::Path::new(GIT_BASH).parent().unwrap().to_path_buf();
    let path = format!(
        "{};{};{}",
        p.bin.display(),
        git.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut c = tokio::process::Command::new(GIT_BASH);
    c.arg(script(command)).current_dir(&p.home).env("PATH", path).env("HOME", &p.home);
    c.env("MSYS", "noglob").env("CHERE_INVOKING", "1");
    c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    c.kill_on_drop(true);
    c
}

struct Arg {
    port: u16,
    new_key: bool,
    flood_mb: u64,
    keep_open: bool,
}

fn args() -> Arg {
    let mut a = Arg { port: 2222, new_key: false, flood_mb: 500, keep_open: false };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "--port" => a.port = it.next().and_then(|v| v.parse().ok()).unwrap_or(2222),
            "--new-key" => a.new_key = true,
            // After the flood, keep the session open (for memory tests).
            "--keep-open" => a.keep_open = true,
            "--flood-mb" => a.flood_mb = it.next().and_then(|v| v.parse().ok()).unwrap_or(500),
            _ => {}
        }
    }
    a
}

#[tokio::main]
async fn main() {
    let a = args();
    let key_path = std::path::Path::new("target/test_server_key");
    let key = match (a.new_key, PrivateKey::read_openssh_file(key_path)) {
        (false, Ok(k)) => k,
        _ => {
            let k = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            let _ = std::fs::create_dir_all("target");
            k.write_openssh_file(key_path, LineEnding::LF).unwrap();
            k
        }
    };
    println!(
        "test server on 127.0.0.1:{}  host key {}",
        a.port,
        key.public_key().fingerprint(russh::keys::HashAlg::Sha256)
    );
    let config = Arc::new(russh::server::Config {
        keys: vec![key],
        auth_rejection_time: std::time::Duration::from_millis(300),
        auth_rejection_time_initial: Some(std::time::Duration::ZERO),
        inactivity_timeout: None,
        ..Default::default()
    });
    let p = paths();
    println!("files in {}", p.home.display());
    let mut server = Server { flood_mb: a.flood_mb, keep_open: a.keep_open, modes: Default::default() };
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", a.port)).await.unwrap();
    server.run_on_socket(config, &socket).await.unwrap();
}

#[derive(Clone)]
struct Server {
    flood_mb: u64,
    keep_open: bool,
    /// Modes set with chmod, shared by all connections.
    modes: sftp::Modes,
}

impl russh::server::Server for Server {
    type Handler = Conn;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Conn {
        Conn { user: String::new(), flood_mb: self.flood_mb, keep_open: self.keep_open, chans: HashMap::new(), modes: self.modes.clone() }
    }
}

struct Chan {
    /// Held until a subsystem or command takes it.
    channel: Option<Channel<Msg>>,
    pty: bool,
    size: (u16, u16),
    master: Option<Arc<Mutex<Box<dyn MasterPty + Send>>>>,
    writer: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
    stop: Arc<AtomicBool>,
    /// A command's input, without a terminal.
    stdin: Option<tokio::process::ChildStdin>,
    kill: Option<tokio::sync::oneshot::Sender<()>>,
}

struct Conn {
    user: String,
    flood_mb: u64,
    keep_open: bool,
    chans: HashMap<ChannelId, Chan>,
    modes: sftp::Modes,
}

impl russh::server::Handler for Conn {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if password == PASSWORD {
            self.user = user.to_string();
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    /// Keys listed in target/test_authorized_keys are accepted.
    async fn auth_publickey(
        &mut self,
        user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let offered = key.public_key.to_openssh().unwrap_or_default();
        let listed = std::fs::read_to_string("target/test_authorized_keys").unwrap_or_default();
        let blob = |l: &str| l.split_whitespace().nth(1).map(str::to_string);
        if listed.lines().any(|l| blob(l).is_some() && blob(l) == blob(&offered)) {
            self.user = user.to_string();
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        let id = channel.id();
        self.chans.insert(
            id,
            Chan {
                channel: Some(channel),
                pty: false,
                size: (80, 24),
                master: None,
                writer: None,
                stop: Arc::new(AtomicBool::new(false)),
                stdin: None,
                kill: None,
            },
        );
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        cols: u32,
        rows: u32,
        _pw: u32,
        _ph: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(c) = self.chans.get_mut(&channel) {
            c.size = (cols as u16, rows as u16);
            c.pty = true;
        }
        session.channel_success(channel)?;
        Ok(())
    }

    async fn subsystem_request(&mut self, channel: ChannelId, name: &str, session: &mut Session) -> Result<(), Self::Error> {
        let taken = self.chans.get_mut(&channel).and_then(|c| c.channel.take());
        match (name, taken) {
            ("sftp", Some(ch)) => {
                session.channel_success(channel)?;
                let home = sftp::msys(&paths().home);
                let fs = sftp::Fs::new(home, self.modes.clone());
                tokio::spawn(russh_sftp::server::run(ch.into_stream(), fs));
            }
            _ => session.channel_failure(channel)?,
        }
        Ok(())
    }

    async fn exec_request(&mut self, channel: ChannelId, data: &[u8], session: &mut Session) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        let handle = session.handle();
        let Some(chan) = self.chans.get_mut(&channel) else { return Ok(()) };
        chan.channel = None;
        if chan.pty {
            // A command in a terminal (a followed log): bash in a pseudo-console.
            session.channel_success(channel)?;
            let (cols, rows) = chan.size;
            let pair = native_pty_system()
                .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
                .map_err(|_| russh::Error::RequestDenied)?;
            let p = paths();
            let mut cmd = CommandBuilder::new(GIT_BASH);
            cmd.arg(script(&command));
            cmd.cwd(&p.home);
            cmd.env("TERM", "xterm-256color");
            let git = std::path::Path::new(GIT_BASH).parent().unwrap().display().to_string();
            cmd.env("PATH", format!("{};{git};{}", p.bin.display(), std::env::var("PATH").unwrap_or_default()));
            let mut child = pair.slave.spawn_command(cmd).map_err(|_| russh::Error::RequestDenied)?;
            drop(pair.slave);
            let mut reader = pair.master.try_clone_reader().map_err(|_| russh::Error::RequestDenied)?;
            let writer = pair.master.take_writer().map_err(|_| russh::Error::RequestDenied)?;
            chan.writer = Some(Arc::new(Mutex::new(writer)));
            chan.master = Some(Arc::new(Mutex::new(pair.master)));
            let rt = tokio::runtime::Handle::current();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 32 * 1024];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 || rt.block_on(handle.data(channel, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                let code = child.wait().map(|s| s.exit_code()).unwrap_or(1);
                rt.block_on(async {
                    let _ = handle.exit_status_request(channel, code).await;
                    let _ = handle.eof(channel).await;
                    let _ = handle.close(channel).await;
                });
            });
            return Ok(());
        }
        let mut child = match bash(&command).spawn() {
            Ok(c) => c,
            Err(_) => {
                session.channel_failure(channel)?;
                return Ok(());
            }
        };
        session.channel_success(channel)?;
        chan.stdin = child.stdin.take();
        let (kill_tx, kill_rx) = tokio::sync::oneshot::channel();
        chan.kill = Some(kill_tx);
        let mut out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let h2 = handle.clone();
            let pipe_out = async move {
                let mut buf = vec![0u8; 32 * 1024];
                while let Ok(n) = out.read(&mut buf).await {
                    if n == 0 || handle.data(channel, buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
                handle
            };
            let pipe_err = async move {
                let mut buf = vec![0u8; 32 * 1024];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 || h2.extended_data(channel, 1, buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            };
            let status = async {
                tokio::select! {
                    s = child.wait() => s.ok().and_then(|s| s.code()).unwrap_or(1) as u32,
                    _ = kill_rx => { let _ = child.kill().await; 255 }
                }
            };
            let (handle, _, code) = tokio::join!(pipe_out, pipe_err, status);
            let _ = handle.exit_status_request(channel, code).await;
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });
        Ok(())
    }

    async fn channel_eof(&mut self, channel: ChannelId, _: &mut Session) -> Result<(), Self::Error> {
        // The command's input ends.
        if let Some(c) = self.chans.get_mut(&channel) {
            c.stdin = None;
        }
        Ok(())
    }

    async fn channel_close(&mut self, channel: ChannelId, _: &mut Session) -> Result<(), Self::Error> {
        if let Some(mut c) = self.chans.remove(&channel) {
            if let Some(k) = c.kill.take() {
                let _ = k.send(());
            }
        }
        Ok(())
    }

    async fn shell_request(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        let handle = session.handle();
        let Some(chan) = self.chans.get_mut(&channel) else { return Ok(()) };
        // Nobody reads this channel's own queue for a shell: let it go, or
        // it fills up and stalls the connection.
        chan.channel = None;

        if self.user == "flood" {
            let stop = chan.stop.clone();
            let total = self.flood_mb * 1024 * 1024;
            let keep_open = self.keep_open;
            tokio::spawn(async move {
                let started = Instant::now();
                let mut sent: u64 = 0;
                let mut n: u64 = 0;
                while sent < total && !stop.load(Ordering::Relaxed) {
                    let mut block = String::with_capacity(64 * 1024);
                    while block.len() < 60 * 1024 {
                        n += 1;
                        block.push_str(&format!(
                            "2026-12-21T04:{:02}:{:02}.{:03}Z \x1b[32mINFO\x1b[0m worker-{} request id={n:010} path=/api/v1/items status=200 bytes={} took={}ms\r\n",
                            (n / 60000) % 60,
                            (n / 1000) % 60,
                            n % 1000,
                            n % 8,
                            (n * 37) % 9000,
                            n % 97
                        ));
                    }
                    sent += block.len() as u64;
                    if handle.data(channel, block.into_bytes()).await.is_err() {
                        return;
                    }
                }
                let secs = started.elapsed().as_secs_f64();
                let msg = if stop.load(Ordering::Relaxed) {
                    format!("\r\n\x1b[1;33m^C received: flood stopped after {} MB in {secs:.1}s\x1b[0m\r\n", sent / 1024 / 1024)
                } else {
                    format!("\r\n\x1b[1;32mflood done: {} MB in {secs:.1}s\x1b[0m\r\n", sent / 1024 / 1024)
                };
                let _ = handle.data(channel, msg.into_bytes()).await;
                if keep_open {
                    return;
                }
                let _ = handle.exit_status_request(channel, 0).await;
                let _ = handle.eof(channel).await;
                let _ = handle.close(channel).await;
            });
            return Ok(());
        }

        let (cols, rows) = chan.size;
        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|_| russh::Error::RequestDenied)?;
        let mut cmd = CommandBuilder::new("powershell.exe");
        cmd.arg("-NoLogo");
        cmd.env("TERM", "xterm-256color");
        let mut child = pair.slave.spawn_command(cmd).map_err(|_| russh::Error::RequestDenied)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(|_| russh::Error::RequestDenied)?;
        let writer = pair.master.take_writer().map_err(|_| russh::Error::RequestDenied)?;
        chan.writer = Some(Arc::new(Mutex::new(writer)));
        chan.master = Some(Arc::new(Mutex::new(pair.master)));

        let rt = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let data = buf[..n].to_vec();
                        if rt.block_on(handle.data(channel, data)).is_err() {
                            break;
                        }
                    }
                }
            }
            let code = child.wait().map(|s| s.exit_code()).unwrap_or(1);
            rt.block_on(async {
                let _ = handle.exit_status_request(channel, code).await;
                let _ = handle.eof(channel).await;
                let _ = handle.close(channel).await;
            });
        });
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        cols: u32,
        rows: u32,
        _pw: u32,
        _ph: u32,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(c) = self.chans.get_mut(&channel) {
            c.size = (cols as u16, rows as u16);
            if let Some(m) = &c.master {
                let _ = m.lock().unwrap().resize(PtySize { rows: rows as u16, cols: cols as u16, pixel_width: 0, pixel_height: 0 });
            }
        }
        Ok(())
    }

    async fn data(&mut self, channel: ChannelId, data: &[u8], _: &mut Session) -> Result<(), Self::Error> {
        if let Some(c) = self.chans.get_mut(&channel) {
            if let Some(stdin) = &mut c.stdin {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(data).await;
                return Ok(());
            }
            if data.contains(&3) {
                c.stop.store(true, Ordering::Relaxed);
            }
            if let Some(w) = &c.writer {
                let mut w = w.lock().unwrap();
                let _ = w.write_all(data);
                let _ = w.flush();
            }
        }
        Ok(())
    }
}
