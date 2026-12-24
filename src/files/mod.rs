//! Remote files over SFTP, on the terminal's own connection: listing,
//! transfers with progress and cancel, edits, and saving with sudo.
//!
//! Remote paths are always `/`-separated strings. Server output is
//! untrusted: names are cleaned before any local file is created from them.

pub mod osc7;
pub mod shell_dir;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

use crate::ssh::Remote;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    /// Seconds since 1970.
    pub mtime: u32,
    /// Permission bits only, e.g. 0o644.
    pub mode: u32,
}

#[derive(Debug, PartialEq)]
pub enum FileError {
    PermissionDenied,
    NotFound,
    Cancelled,
    Other(String),
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileError::PermissionDenied => write!(f, "Permission denied."),
            FileError::NotFound => write!(f, "It no longer exists."),
            FileError::Cancelled => write!(f, "Cancelled."),
            FileError::Other(s) => write!(f, "{s}"),
        }
    }
}

impl From<SftpError> for FileError {
    fn from(e: SftpError) -> Self {
        match e {
            SftpError::Status(s) if s.status_code == StatusCode::PermissionDenied => FileError::PermissionDenied,
            SftpError::Status(s) if s.status_code == StatusCode::NoSuchFile => FileError::NotFound,
            SftpError::Status(s) => FileError::Other(if s.error_message.is_empty() {
                s.status_code.to_string()
            } else {
                s.error_message
            }),
            SftpError::Timeout => FileError::Other("The server did not answer in time.".into()),
            other => FileError::Other(other.to_string()),
        }
    }
}

impl From<std::io::Error> for FileError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::PermissionDenied => FileError::PermissionDenied,
            std::io::ErrorKind::NotFound => FileError::NotFound,
            _ => FileError::Other(e.to_string()),
        }
    }
}

pub type Result<T> = std::result::Result<T, FileError>;

/// Shared between a transfer and the pane that shows it.
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

impl Progress {
    fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(FileError::Cancelled) } else { Ok(()) }
    }
}

const CHUNK: usize = 64 * 1024;

pub fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

pub fn parent(path: &str) -> String {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) | None => "/".into(),
        Some((p, _)) => p.into(),
    }
}

pub fn file_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

fn entry(name: String, a: &FileAttributes) -> Entry {
    Entry {
        name,
        is_dir: a.is_dir(),
        is_link: a.is_symlink(),
        size: a.size.unwrap_or(0),
        mtime: a.mtime.unwrap_or(0),
        mode: a.permissions.unwrap_or(0) & 0o7777,
    }
}

/// The home folder, where the pane starts.
pub async fn home(sftp: &SftpSession) -> Result<String> {
    Ok(sftp.canonicalize(".").await?)
}

/// A folder's entries, folders first, then by name. Links to folders count
/// as folders, so they can be opened.
pub async fn list(sftp: &SftpSession, path: &str) -> Result<Vec<Entry>> {
    let mut out = vec![];
    let mut links = vec![];
    for e in sftp.read_dir(path).await? {
        let name = e.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let md = e.metadata();
        if md.is_symlink() {
            links.push(out.len());
        }
        out.push(entry(name, &md));
    }
    // Resolve links only when there are few, so huge folders stay fast.
    if links.len() <= 200 {
        for i in links {
            if let Ok(md) = sftp.metadata(join(path, &out[i].name)).await {
                out[i].is_dir = md.is_dir();
            }
        }
    }
    sort(&mut out);
    Ok(out)
}

pub fn sort(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then_with(|| a.name.cmp(&b.name))
    });
}

pub async fn stat(sftp: &SftpSession, path: &str) -> Result<Entry> {
    let md = sftp.metadata(path).await?;
    Ok(entry(file_name(path).to_string(), &md))
}

pub async fn rename(sftp: &SftpSession, from: &str, to: &str) -> Result<()> {
    if sftp.try_exists(to).await.unwrap_or(false) {
        return Err(FileError::Other(format!("{} already exists.", file_name(to))));
    }
    Ok(sftp.rename(from, to).await?)
}

pub async fn chmod(sftp: &SftpSession, path: &str, mode: u32) -> Result<()> {
    let attrs = FileAttributes { permissions: Some(mode & 0o7777), ..FileAttributes::empty() };
    Ok(sftp.set_metadata(path, attrs).await?)
}

pub async fn mkdir(sftp: &SftpSession, path: &str) -> Result<()> {
    Ok(sftp.create_dir(path).await?)
}

/// Creates an empty file. Fails if something by that name exists.
pub async fn touch(sftp: &SftpSession, path: &str) -> Result<()> {
    let f = sftp.open_with_flags(path, OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE).await?;
    drop(f);
    Ok(())
}

/// Deletes a file, or a folder with everything in it. Links are removed,
/// never followed.
pub async fn remove(sftp: &SftpSession, path: &str) -> Result<()> {
    let md = sftp.symlink_metadata(path).await?;
    if !md.is_dir() {
        return Ok(sftp.remove_file(path).await?);
    }
    let mut dirs = vec![path.to_string()];
    let mut order = vec![];
    while let Some(dir) = dirs.pop() {
        for e in sftp.read_dir(&dir).await? {
            let name = e.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let child = join(&dir, &name);
            if e.metadata().is_dir() && !e.metadata().is_symlink() {
                dirs.push(child);
            } else {
                sftp.remove_file(child).await?;
            }
        }
        order.push(dir);
    }
    for dir in order.iter().rev() {
        sftp.remove_dir(dir).await?;
    }
    Ok(())
}

/// Makes a remote name safe as a Windows file name. Server output is
/// untrusted: no separators, no reserved names, no trailing dots.
pub fn clean_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 32 || c == '\u{7f}' => '_',
            c => c,
        })
        .collect();
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        s.insert(0, '_');
    }
    if s.is_empty() {
        s.push('_');
    }
    s.chars().take(200).collect()
}

/// Adds up the size of what a download will fetch.
async fn remote_size(sftp: &SftpSession, path: &str) -> Result<u64> {
    let md = sftp.metadata(path).await?;
    if !md.is_dir() {
        return Ok(md.size.unwrap_or(0));
    }
    let mut total = 0;
    let mut dirs = vec![path.to_string()];
    while let Some(dir) = dirs.pop() {
        for e in sftp.read_dir(&dir).await? {
            let name = e.file_name();
            let md = e.metadata();
            if name == "." || name == ".." || md.is_symlink() {
                continue;
            }
            if md.is_dir() {
                dirs.push(join(&dir, &name));
            } else {
                total += md.size.unwrap_or(0);
            }
        }
    }
    Ok(total)
}

async fn download_file(sftp: &SftpSession, remote: &str, local: &Path, p: &Progress) -> Result<()> {
    let mut src = sftp.open(remote).await?;
    let part = local.with_extension(format!(
        "{}part",
        local.extension().map(|e| format!("{}.", e.to_string_lossy())).unwrap_or_default()
    ));
    let mut dst = tokio::fs::File::create(&part).await?;
    let mut buf = vec![0u8; CHUNK];
    let res: Result<()> = async {
        loop {
            p.check()?;
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await?;
            p.done.fetch_add(n as u64, Ordering::Relaxed);
        }
        dst.flush().await?;
        Ok(())
    }
    .await;
    drop(dst);
    match res {
        Ok(()) => {
            let _ = tokio::fs::remove_file(local).await;
            tokio::fs::rename(&part, local).await?;
            Ok(())
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            Err(e)
        }
    }
}

/// Downloads a file or a folder into `local` (the full local path to create).
/// Names inside folders are cleaned. A cancelled download leaves no partial
/// file behind.
pub async fn download(sftp: &SftpSession, remote: &str, local: &Path, p: &Progress) -> Result<()> {
    p.total.store(remote_size(sftp, remote).await?, Ordering::Relaxed);
    let md = sftp.metadata(remote).await?;
    if !md.is_dir() {
        return download_file(sftp, remote, local, p).await;
    }
    let mut dirs = vec![(remote.to_string(), local.to_path_buf())];
    while let Some((rdir, ldir)) = dirs.pop() {
        p.check()?;
        tokio::fs::create_dir_all(&ldir).await?;
        for e in sftp.read_dir(&rdir).await? {
            let name = e.file_name();
            let md = e.metadata();
            if name == "." || name == ".." || md.is_symlink() {
                continue;
            }
            let r = join(&rdir, &name);
            let l = ldir.join(clean_name(&name));
            if md.is_dir() {
                dirs.push((r, l));
            } else {
                download_file(sftp, &r, &l, p).await?;
            }
        }
    }
    Ok(())
}

async fn upload_file(sftp: &SftpSession, local: &Path, remote: &str, p: &Progress) -> Result<()> {
    let mut src = tokio::fs::File::open(local).await?;
    let mut dst = sftp
        .open_with_flags(remote, OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE)
        .await?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        p.check()?;
        let n = src.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n]).await?;
        p.done.fetch_add(n as u64, Ordering::Relaxed);
    }
    dst.flush().await?;
    dst.shutdown().await?;
    Ok(())
}

fn local_size(path: &Path) -> u64 {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.is_dir() => std::fs::read_dir(path)
            .map(|rd| rd.flatten().map(|e| local_size(&e.path())).sum())
            .unwrap_or(0),
        Ok(md) => md.len(),
        Err(_) => 0,
    }
}

/// Uploads a local file or folder to `remote` (the full remote path).
pub async fn upload(sftp: &SftpSession, local: &Path, remote: &str, p: &Progress) -> Result<()> {
    let l = local.to_path_buf();
    p.total.store(tokio::task::spawn_blocking(move || local_size(&l)).await.unwrap_or(0), Ordering::Relaxed);
    if !local.is_dir() {
        return upload_file(sftp, local, remote, p).await;
    }
    let mut dirs = vec![(local.to_path_buf(), remote.to_string())];
    while let Some((ldir, rdir)) = dirs.pop() {
        p.check()?;
        if !sftp.try_exists(&rdir).await.unwrap_or(false) {
            sftp.create_dir(&rdir).await?;
        }
        let mut rd = tokio::fs::read_dir(&ldir).await?;
        while let Some(e) = rd.next_entry().await? {
            let name = e.file_name().to_string_lossy().into_owned();
            let ft = e.file_type().await?;
            let r = join(&rdir, &name);
            if ft.is_dir() {
                dirs.push((e.path(), r));
            } else if ft.is_file() {
                upload_file(sftp, &e.path(), &r, p).await?;
            }
        }
    }
    Ok(())
}

/// Single-quotes a string for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn random_suffix() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}{:x}", n, std::process::id())
}

/// The script that sudo runs. Arguments: target, backup, temporary file.
/// The backup keeps owner and mode (`cp -p`); writing with `cat >` keeps the
/// target's own inode, so its owner and permissions stay the same.
const SUDO_SCRIPT: &str = r#"t="$1"; b="$2"; n="$3"
cp -p -- "$t" "$b" || { echo "backup failed" >&2; exit 10; }
if cat -- "$n" > "$t"; then
  a=$(sha256sum < "$t" | cut -d' ' -f1); e=$(sha256sum < "$n" | cut -d' ' -f1)
  if [ -n "$a" ] && [ "$a" = "$e" ]; then rm -f -- "$b"; exit 0; fi
fi
cat -- "$b" > "$t" && rm -f -- "$b" && { echo "write failed; original restored" >&2; exit 11; }
echo "write failed and the restore failed too; the original is at $b" >&2; exit 12"#;

/// Saves `data` over a file the user cannot write, through sudo:
/// upload to a private temporary file in home, back the original up beside
/// it, write the contents in with `sudo -S`, compare checksums, then delete
/// the temporary file. Only the password goes to sudo's input. A wrong
/// password changes nothing.
pub async fn sudo_save(remote: &Remote, sftp: &SftpSession, target: &str, data: &[u8], password: Zeroizing<String>) -> Result<()> {
    let home = home(sftp).await?;
    let tmp = join(&home, &format!(".shuttle-save-{}", random_suffix()));
    let attrs = FileAttributes { permissions: Some(0o600), ..FileAttributes::empty() };
    {
        let mut f = sftp
            .open_with_flags_and_attributes(&tmp, OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE, attrs)
            .await?;
        f.write_all(data).await?;
        f.flush().await?;
        f.shutdown().await?;
    }
    let backup = format!("{target}.shuttle-backup");
    let cmd = format!(
        "sudo -S -p '' -- sh -c {} sh {} {} {}",
        sh_quote(SUDO_SCRIPT),
        sh_quote(target),
        sh_quote(&backup),
        sh_quote(&tmp)
    );
    let mut stdin = Zeroizing::new(password.as_bytes().to_vec());
    stdin.push(b'\n');
    drop(password);
    let out = remote.exec(&cmd, Some(&stdin)).await;
    drop(stdin);
    let _ = sftp.remove_file(&tmp).await;
    let out = out.map_err(FileError::Other)?;
    match out.status {
        Some(0) => Ok(()),
        _ => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let msg = if err.contains("incorrect password") || err.contains("Sorry, try again") {
                "sudo did not accept the password. Nothing was changed.".to_string()
            } else if err.contains("not in the sudoers") || err.contains("may not run sudo") {
                "This user may not use sudo. Nothing was changed.".to_string()
            } else if err.is_empty() {
                "sudo failed. Nothing was changed.".to_string()
            } else {
                format!("sudo failed: {}", err.lines().last().unwrap_or(&err))
            };
            Err(FileError::Other(msg))
        }
    }
}

/// Writes a whole file over SFTP, keeping the remote file (and so its owner
/// and mode).
pub async fn write(sftp: &SftpSession, path: &str, data: &[u8]) -> Result<()> {
    let mut f = sftp
        .open_with_flags(path, OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE)
        .await?;
    f.write_all(data).await?;
    f.flush().await?;
    f.shutdown().await?;
    Ok(())
}

/// Local copies of files being edited in place, one folder per edit so
/// names never clash.
pub fn edit_dir() -> PathBuf {
    let dir = crate::store::data_dir().join("edit");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// A new, empty folder for one edit. No two edits ever share one, whichever
/// tab or running copy of the app they belong to.
pub fn new_edit_folder() -> std::io::Result<PathBuf> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = edit_dir().join(format!("{}-{n}", std::process::id()));
        match std::fs::create_dir(&dir) {
            // Left by an earlier run that had the same process id.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            r => return r.map(|_| dir),
        }
    }
}

pub fn mode_string(is_dir: bool, mode: u32) -> String {
    let mut s = String::with_capacity(10);
    s.push(if is_dir { 'd' } else { '-' });
    for shift in [6, 3, 0] {
        let b = (mode >> shift) & 7;
        s.push(if b & 4 != 0 { 'r' } else { '-' });
        s.push(if b & 2 != 0 { 'w' } else { '-' });
        s.push(if b & 1 != 0 { 'x' } else { '-' });
    }
    s
}

pub fn human_size(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else if v < 10.0 { format!("{v:.1} {}", U[i]) } else { format!("{v:.0} {}", U[i]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned_for_windows() {
        assert_eq!(clean_name("report.txt"), "report.txt");
        assert_eq!(clean_name("a/b\\c:d"), "a_b_c_d");
        assert_eq!(clean_name("..."), "_");
        assert_eq!(clean_name(".."), "_");
        assert_eq!(clean_name("CON"), "_CON");
        assert_eq!(clean_name("con.txt"), "_con.txt");
        assert_eq!(clean_name("com1"), "_com1");
        assert_eq!(clean_name("comma"), "comma");
        assert_eq!(clean_name("name. "), "name");
        assert_eq!(clean_name("bell\x07\x1b[31m"), "bell__[31m");
        assert_eq!(clean_name(""), "_");
    }

    #[test]
    fn paths() {
        assert_eq!(join("/", "etc"), "/etc");
        assert_eq!(join("/etc", "hosts"), "/etc/hosts");
        assert_eq!(parent("/etc/hosts"), "/etc");
        assert_eq!(parent("/etc"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(file_name("/etc/hosts"), "hosts");
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn modes_and_sizes() {
        assert_eq!(mode_string(false, 0o644), "-rw-r--r--");
        assert_eq!(mode_string(true, 0o755), "drwxr-xr-x");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(50 * 1024 * 1024), "50 MB");
    }

    #[test]
    fn folders_sort_first() {
        let e = |n: &str, d| Entry { name: n.into(), is_dir: d, is_link: false, size: 0, mtime: 0, mode: 0 };
        let mut v = vec![e("b", false), e("Z", true), e("a", false), e("c", true)];
        sort(&mut v);
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["c", "Z", "a", "b"]);
    }
}
