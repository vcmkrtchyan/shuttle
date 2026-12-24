//! SSH connection: connect, host key check, key or password sign-in, one shell.
//!
//! Runs entirely on the Tokio runtime. The UI talks to it through channels:
//! `Input` goes in (keys, resize, close) and `SessionEvent` comes out.
//! Keyboard input has its own task, so it is never queued behind output.
//! Once signed in, `Remote` opens more channels on the same connection, for
//! files, stats and followed logs.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{ChannelMsg, Disconnect, client};
use tokio::sync::{mpsc, oneshot};
use zeroize::Zeroizing;

use crate::store::{HostKeyCheck, Store};

#[cfg(test)]
mod e2e;

#[derive(Clone, Debug)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
}

pub enum Input {
    Bytes(Vec<u8>),
    Resize { cols: u32, rows: u32, px_w: u32, px_h: u32 },
    Close,
}

pub enum SessionEvent {
    Stage(&'static str),
    /// First connection to this host: show the fingerprint and ask.
    HostKeyPrompt { key_type: String, fingerprint: String, reply: oneshot::Sender<bool> },
    /// Signed in and the shell is open. `Remote` opens more channels on
    /// this connection.
    Connected(Remote),
    /// No key worked: ask for a secret and connect again. The session has ended.
    NeedSecret(SecretKind),
    /// The connection did not come up. The message never contains secrets.
    Failed { title: String, detail: String },
    /// An established session ended.
    Closed { reason: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum SecretKind {
    /// `keys_tried`: a key was offered and the server refused it.
    Password { keys_tried: bool },
    /// The key file is protected. `wrong`: the passphrase given did not open it.
    Passphrase { key: String, wrong: bool },
}

pub struct Handler {
    target: Target,
    db_path: PathBuf,
    known_hosts: Option<PathBuf>,
    events: mpsc::UnboundedSender<SessionEvent>,
    /// Set when the host key check itself decided the outcome, so the caller can
    /// report that instead of a generic error.
    verdict: Arc<std::sync::Mutex<Option<(String, String)>>>,
}

fn key_parts(key: &PublicKey) -> (String, String, String) {
    let key_type = key.algorithm().as_str().to_string();
    let openssh = key.to_openssh().unwrap_or_default();
    let blob = openssh.split_whitespace().nth(1).unwrap_or_default().to_string();
    let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
    (key_type, blob, fingerprint)
}

impl client::Handler for Handler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, server_key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let key = match server_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(cert) => cert.public_key().clone().into(),
        };
        let (key_type, blob, fingerprint) = key_parts(&key);
        // Keys already trusted by OpenSSH count as trusted here too.
        if let Some(path) = &self.known_hosts {
            match russh::keys::check_known_hosts_path(&self.target.host, self.target.port, &key, path) {
                Ok(true) => return Ok(true),
                Err(russh::keys::Error::KeyChanged { line }) => {
                    *self.verdict.lock().unwrap() = Some((
                        "Host key changed: connection blocked".into(),
                        format!(
                            "{}:{} now presents a {} key ({}) that differs from line {} of {}. \
                             This happens when a server is reinstalled, but it is also what a \
                             man-in-the-middle attack looks like. Confirm the new fingerprint with whoever \
                             runs the server, then remove the old line from that file.",
                            self.target.host, self.target.port, key_type, fingerprint, line, path.display()
                        ),
                    ));
                    return Ok(false);
                }
                // Not listed, or no file: fall back to the app's own list.
                _ => {}
            }
        }
        let store = match Store::open(self.db_path.clone()) {
            Ok(s) => s,
            Err(e) => {
                *self.verdict.lock().unwrap() =
                    Some(("Could not open the local database".into(), e.to_string()));
                return Ok(false);
            }
        };
        let check = store
            .check_host_key(&self.target.host, self.target.port, &key_type, &blob)
            .unwrap_or(HostKeyCheck::Unknown);
        match check {
            HostKeyCheck::Known => Ok(true),
            HostKeyCheck::Changed { stored_type } => {
                *self.verdict.lock().unwrap() = Some((
                    "Host key changed: connection blocked".into(),
                    format!(
                        "{}:{} now presents a different {} key ({}) than the {} key saved on first connection. \
                         This happens when a server is reinstalled, but it is also what a \
                         man-in-the-middle attack looks like. Confirm the new fingerprint with whoever \
                         runs the server before trusting it.",
                        self.target.host, self.target.port, key_type, fingerprint, stored_type
                    ),
                ));
                Ok(false)
            }
            HostKeyCheck::Unknown => {
                let (tx, rx) = oneshot::channel();
                let _ = self.events.send(SessionEvent::HostKeyPrompt {
                    key_type: key_type.clone(),
                    fingerprint,
                    reply: tx,
                });
                let accepted = rx.await.unwrap_or(false);
                if accepted {
                    let _ = store.trust_host_key(&self.target.host, self.target.port, &key_type, &blob);
                } else {
                    *self.verdict.lock().unwrap() =
                        Some(("Connection cancelled".into(), "The host key was not trusted.".into()));
                }
                Ok(accepted)
            }
        }
    }
}

pub struct Params {
    pub target: Target,
    /// Tried after the keys. Never saved.
    pub password: Option<Zeroizing<String>>,
    /// Opens protected key files. Never saved.
    pub passphrase: Option<Zeroizing<String>>,
    /// Key files to try, in order. Missing files are skipped.
    pub identities: Vec<PathBuf>,
    /// OpenSSH's known_hosts, read only.
    pub known_hosts: Option<PathBuf>,
    pub db_path: PathBuf,
    pub cols: u32,
    pub rows: u32,
}

/// Bytes from the server, handed to the terminal parser. Bounded: if the parser
/// falls behind, the reader waits here.
pub type Output = mpsc::Sender<Vec<u8>>;

pub async fn run(
    p: Params,
    events: mpsc::UnboundedSender<SessionEvent>,
    input: mpsc::UnboundedReceiver<Input>,
    output: Output,
) {
    let verdict = Arc::new(std::sync::Mutex::new(None));
    let fail = |title: String, detail: String| {
        let _ = events.send(SessionEvent::Failed { title, detail });
    };

    let config = Arc::new(client::Config {
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(15)),
        keepalive_max: 3,
        nodelay: true,
        ..Default::default()
    });
    let handler = Handler {
        target: p.target.clone(),
        db_path: p.db_path.clone(),
        known_hosts: p.known_hosts.clone(),
        events: events.clone(),
        verdict: verdict.clone(),
    };

    let _ = events.send(SessionEvent::Stage("Connecting"));
    let addr = (p.target.host.as_str(), p.target.port);
    let connect = tokio::time::timeout(Duration::from_secs(60), client::connect(config, addr, handler));
    let mut session = match connect.await {
        Err(_) => return fail("Connection timed out".into(), format!("No answer from {}:{}.", p.target.host, p.target.port)),
        Ok(Err(e)) => {
            if let Some((t, d)) = verdict.lock().unwrap().take() {
                return fail(t, d);
            }
            return fail("Could not connect".into(), describe(&e));
        }
        Ok(Ok(s)) => s,
    };

    let _ = events.send(SessionEvent::Stage("Signing in"));
    let user = p.target.user.clone();
    let mut signed_in = false;
    let mut keys_tried = false;
    let mut locked: Option<(PathBuf, bool)> = None;
    for path in p.identities.iter().filter(|p| p.is_file()) {
        let key = match russh::keys::load_secret_key(path, p.passphrase.as_deref().map(|s| s.as_str())) {
            Ok(k) => k,
            Err(russh::keys::Error::KeyIsEncrypted) => {
                locked.get_or_insert((path.clone(), false));
                continue;
            }
            Err(_) if p.passphrase.is_some() && is_protected(path) => {
                locked.get_or_insert((path.clone(), true));
                continue;
            }
            // Unreadable or of a kind this app cannot use: try the next one.
            Err(_) => continue,
        };
        keys_tried = true;
        let hash = if key.algorithm().is_rsa() {
            session.best_supported_rsa_hash().await.ok().flatten().flatten()
        } else {
            None
        };
        match session.authenticate_publickey(user.clone(), PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await {
            Ok(r) if r.success() => {
                signed_in = true;
                break;
            }
            Ok(_) => {}
            Err(e) => return fail("Sign-in failed".into(), describe(&e)),
        }
    }
    if !signed_in {
        if let Some(password) = p.password {
            let auth = session.authenticate_password(user.clone(), password.as_str()).await;
            drop(password);
            match auth {
                Ok(r) if r.success() => signed_in = true,
                Ok(_) => return fail("Sign-in failed".into(), format!("The server rejected the password for {user}.")),
                Err(e) => return fail("Sign-in failed".into(), describe(&e)),
            }
        }
    }
    if !signed_in {
        let _ = session.disconnect(Disconnect::ByApplication, "", "en").await;
        let kind = match locked {
            Some((path, wrong)) if !keys_tried || wrong => SecretKind::Passphrase {
                key: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                wrong,
            },
            _ => SecretKind::Password { keys_tried },
        };
        let _ = events.send(SessionEvent::NeedSecret(kind));
        return;
    }

    let session = Arc::new(session);
    let _ = events.send(SessionEvent::Stage("Opening shell"));
    let channel = match session.channel_open_session().await {
        Ok(c) => c,
        Err(e) => return fail("Could not open a shell".into(), describe(&e)),
    };
    use russh::Pty;
    let modes = [(Pty::VERASE, 0x7f), (Pty::IUTF8, 1), (Pty::ECHO, 1)];
    if let Err(e) = channel.request_pty(true, "xterm-256color", p.cols, p.rows, 0, 0, &modes).await {
        return fail("Could not open a terminal".into(), describe(&e));
    }
    if let Err(e) = channel.request_shell(true).await {
        return fail("Could not start the shell".into(), describe(&e));
    }
    let _ = events.send(SessionEvent::Connected(Remote(session.clone())));

    let reason = pump(channel, input, output).await;
    let reason = if session.is_closed() && reason.starts_with("The server closed") {
        "The connection was lost.".to_string()
    } else {
        reason
    };
    let _ = session.disconnect(Disconnect::ByApplication, "", "en").await;
    let _ = events.send(SessionEvent::Closed { reason });
}

/// Moves bytes between a terminal and a channel until either side ends.
/// Returns why it ended.
async fn pump(channel: russh::Channel<client::Msg>, mut input: mpsc::UnboundedReceiver<Input>, output: Output) -> String {
    let (mut read_half, write_half) = channel.split();

    // Writer: keyboard input and resizes. Separate from the reader so input is
    // never queued behind a flood of output.
    let writer = async move {
        while let Some(msg) = input.recv().await {
            match msg {
                Input::Bytes(b) => {
                    if write_half.data(&b[..]).await.is_err() {
                        break;
                    }
                }
                Input::Resize { cols, rows, px_w, px_h } => {
                    let _ = write_half.window_change(cols, rows, px_w, px_h).await;
                }
                Input::Close => break,
            }
        }
    };

    // Reader: server output into the parser.
    let reader = async move {
        let mut reason = String::from("The server closed the connection.");
        loop {
            match read_half.wait().await {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    if output.send(data.to_vec()).await.is_err() {
                        break;
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    reason = format!("The shell exited with status {exit_status}.");
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            }
        }
        reason
    };

    tokio::select! {
        r = reader => r,
        _ = writer => "Disconnected.".to_string(),
    }
}

/// A signed-in connection. Each use opens its own channel, so files, stats
/// and followed logs never wait behind the shell.
#[derive(Clone)]
pub struct Remote(Arc<client::Handle<Handler>>);

/// What a command printed, and how it ended.
pub struct ExecOutput {
    pub status: Option<u32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Remote {
    async fn channel(&self) -> Result<russh::Channel<client::Msg>, String> {
        self.0.channel_open_session().await.map_err(|e| match e {
            russh::Error::ChannelOpenFailure(_) => "The server refused another channel on this connection.".into(),
            e => describe(&e),
        })
    }

    /// An SFTP session on a new channel.
    pub async fn sftp(&self) -> Result<russh_sftp::client::SftpSession, String> {
        let ch = self.channel().await?;
        ch.request_subsystem(true, "sftp").await.map_err(|e| describe(&e))?;
        russh_sftp::client::SftpSession::new(ch.into_stream())
            .await
            .map_err(|e| format!("The server's SFTP did not start: {e}"))
    }

    /// Runs a command to the end. `stdin` is sent, then closed; nothing else
    /// is ever written to the command's input.
    pub async fn exec(&self, command: &str, stdin: Option<&[u8]>) -> Result<ExecOutput, String> {
        let mut ch = self.channel().await?;
        ch.exec(true, command).await.map_err(|e| describe(&e))?;
        if let Some(bytes) = stdin {
            ch.data(bytes).await.map_err(|e| describe(&e))?;
        }
        ch.eof().await.map_err(|e| describe(&e))?;
        let mut out = ExecOutput { status: None, stdout: vec![], stderr: vec![] };
        while let Some(msg) = ch.wait().await {
            match msg {
                ChannelMsg::Data { data } => out.stdout.extend_from_slice(&data),
                ChannelMsg::ExtendedData { data, .. } => out.stderr.extend_from_slice(&data),
                ChannelMsg::ExitStatus { exit_status } => out.status = Some(exit_status),
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok(out)
    }

    /// Starts a long-running command and hands back its channel, for a
    /// reader that keeps it open (the stats loop).
    pub async fn spawn(&self, command: &str) -> Result<russh::Channel<client::Msg>, String> {
        let ch = self.channel().await?;
        ch.exec(true, command).await.map_err(|e| describe(&e))?;
        Ok(ch)
    }

    /// Runs a command in a terminal of its own, like a second shell tab on
    /// the same connection. Returns why it ended.
    pub async fn terminal(
        &self,
        command: String,
        cols: u32,
        rows: u32,
        input: mpsc::UnboundedReceiver<Input>,
        output: Output,
    ) -> String {
        let ch = match self.channel().await {
            Ok(c) => c,
            Err(e) => return e,
        };
        use russh::Pty;
        let modes = [(Pty::VERASE, 0x7f), (Pty::IUTF8, 1), (Pty::ECHO, 1)];
        if let Err(e) = ch.request_pty(true, "xterm-256color", cols, rows, 0, 0, &modes).await {
            return describe(&e);
        }
        if let Err(e) = ch.exec(true, command).await {
            return describe(&e);
        }
        pump(ch, input, output).await
    }
}

/// Signs in with keys only and asks nothing: for background checks. Fails
/// on an unknown or changed host key, a protected key or a refused key.
pub async fn probe(target: Target, identities: Vec<PathBuf>, known_hosts: Option<PathBuf>, db_path: PathBuf) -> Result<Remote, String> {
    if target.user.is_empty() {
        return Err("No user is set for this server.".into());
    }
    // Nobody listens: a host key prompt is answered "no" at once.
    let (events, _) = mpsc::unbounded_channel();
    let verdict = Arc::new(std::sync::Mutex::new(None));
    let handler = Handler { target: target.clone(), db_path, known_hosts, events, verdict: verdict.clone() };
    let config = Arc::new(client::Config { inactivity_timeout: Some(Duration::from_secs(30)), ..Default::default() });
    let addr = (target.host.as_str(), target.port);
    let mut session = match tokio::time::timeout(Duration::from_secs(15), client::connect(config, addr, handler)).await {
        Err(_) => return Err("No answer.".into()),
        Ok(Err(e)) => {
            return Err(match verdict.lock().unwrap().take() {
                Some((t, _)) if t.starts_with("Connection cancelled") => "Host key not trusted yet: open it once first.".into(),
                Some((t, _)) => t,
                None => describe(&e),
            });
        }
        Ok(Ok(s)) => s,
    };
    for path in identities.iter().filter(|p| p.is_file()) {
        let Ok(key) = russh::keys::load_secret_key(path, None) else { continue };
        let hash = if key.algorithm().is_rsa() {
            session.best_supported_rsa_hash().await.ok().flatten().flatten()
        } else {
            None
        };
        match session.authenticate_publickey(target.user.clone(), PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await {
            Ok(r) if r.success() => return Ok(Remote(Arc::new(session))),
            Ok(_) => {}
            Err(e) => return Err(describe(&e)),
        }
    }
    let _ = session.disconnect(Disconnect::ByApplication, "", "en").await;
    Err("No key was accepted.".into())
}

impl Remote {
    pub async fn disconnect(&self) {
        let _ = self.0.disconnect(Disconnect::ByApplication, "", "en").await;
    }
}

/// Whether a key file is passphrase-protected, from its header only.
fn is_protected(path: &std::path::Path) -> bool {
    matches!(russh::keys::load_secret_key(path, None), Err(russh::keys::Error::KeyIsEncrypted))
}

fn describe(e: &russh::Error) -> String {
    use std::io::ErrorKind;
    match e {
        russh::Error::IO(io) => match io.kind() {
            ErrorKind::ConnectionRefused => "The server refused the connection. Check the host and port.".into(),
            ErrorKind::TimedOut => "The connection timed out.".into(),
            ErrorKind::NotFound => "The host name could not be found.".into(),
            _ => format!("Network error: {io}"),
        },
        russh::Error::Disconnect => "The server closed the connection.".into(),
        russh::Error::NoCommonAlgo { .. } => {
            "The server and this app have no encryption method in common.".into()
        }
        other => other.to_string(),
    }
}
