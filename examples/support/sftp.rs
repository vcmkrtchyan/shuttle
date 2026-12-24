//! SFTP for the test server, over the real disk.
//!
//! Remote paths are MSYS paths (`/c/Users/...`), the same ones Git's bash
//! uses, so files written over SFTP are the files `exec` commands see.
//! Windows has no Unix modes, so modes set with chmod are kept in memory.
//! Files whose name starts with `root-owned` refuse writes, to test saving
//! with sudo.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status, StatusCode, Version,
};

pub type Modes = Arc<Mutex<HashMap<String, u32>>>;

pub struct Fs {
    pub home: String,
    pub modes: Modes,
    next: u64,
    files: HashMap<String, (std::fs::File, String)>,
    dirs: HashMap<String, Option<Vec<File>>>,
}

impl Fs {
    pub fn new(home: String, modes: Modes) -> Self {
        Self { home, modes, next: 0, files: HashMap::new(), dirs: HashMap::new() }
    }

    fn handle(&mut self) -> String {
        self.next += 1;
        format!("h{}", self.next)
    }
}

/// `/c/a/b` → `C:/a/b`.
pub fn local(path: &str) -> Option<PathBuf> {
    let p = path.strip_prefix('/')?;
    let (drive, rest) = p.split_once('/').unwrap_or((p, ""));
    if drive.len() != 1 {
        return None;
    }
    Some(PathBuf::from(format!("{}:/{}", drive.to_uppercase(), rest)))
}

/// `C:\a\b` → `/c/a/b`.
pub fn msys(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    match s.split_once(":/") {
        Some((d, rest)) => format!("/{}/{}", d.to_lowercase(), rest).trim_end_matches('/').to_string(),
        None => s,
    }
}

/// Resolves `.`, `..` and relative paths against home.
fn normalize(home: &str, path: &str) -> String {
    let full = if path.starts_with('/') { path.to_string() } else { format!("{home}/{path}") };
    let mut parts: Vec<&str> = vec![];
    for seg in full.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

fn status(id: u32, code: StatusCode) -> Status {
    Status { id, status_code: code, error_message: code.to_string(), language_tag: "en-US".into() }
}

fn io_code(e: &std::io::Error) -> StatusCode {
    match e.kind() {
        std::io::ErrorKind::AlreadyExists => StatusCode::Failure,
        std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}

fn attrs_of(modes: &Modes, path: &str, md: &std::fs::Metadata) -> FileAttributes {
    let default = if md.is_dir() { 0o40755 } else if md.permissions().readonly() { 0o100444 } else { 0o100644 };
    let kind = if md.is_dir() { 0o40000 } else { 0o100000 };
    let mode = modes.lock().unwrap().get(path).map(|m| kind | (m & 0o7777)).unwrap_or(default);
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as u32);
    FileAttributes {
        size: Some(md.len()),
        uid: Some(1000),
        user: None,
        gid: Some(1000),
        group: None,
        permissions: Some(mode),
        atime: mtime,
        mtime,
    }
}

fn read_only_name(path: &str) -> bool {
    path.rsplit('/').next().is_some_and(|n| n.starts_with("root-owned"))
}

impl russh_sftp::server::Handler for Fs {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _v: u32, _e: HashMap<String, String>) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let p = normalize(&self.home, &path);
        Ok(Name { id, files: vec![File::dummy(p)] })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let p = normalize(&self.home, &path);
        let l = local(&p).ok_or(StatusCode::NoSuchFile)?;
        let md = std::fs::metadata(&l).map_err(|e| io_code(&e))?;
        Ok(Attrs { id, attrs: attrs_of(&self.modes, &p, &md) })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        self.stat(id, path).await
    }

    async fn setstat(&mut self, id: u32, path: SftpString, attrs: FileAttributes) -> Result<Status, Self::Error> {
        let p = normalize(&self.home, &path);
        local(&p).filter(|l| l.exists()).ok_or(StatusCode::NoSuchFile)?;
        if let Some(m) = attrs.permissions {
            self.modes.lock().unwrap().insert(p, m & 0o7777);
        }
        Ok(status(id, StatusCode::Ok))
    }

    async fn fsetstat(&mut self, id: u32, handle: SftpHandle, attrs: FileAttributes) -> Result<Status, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let p = self.files.get(&key).map(|f| f.1.clone()).ok_or(StatusCode::Failure)?;
        if let Some(m) = attrs.permissions {
            self.modes.lock().unwrap().insert(p, m & 0o7777);
        }
        Ok(status(id, StatusCode::Ok))
    }

    async fn open(&mut self, id: u32, filename: SftpString, flags: OpenFlags, attrs: FileAttributes) -> Result<Handle, Self::Error> {
        let p = normalize(&self.home, &filename);
        let l = local(&p).ok_or(StatusCode::NoSuchFile)?;
        let write = flags.contains(OpenFlags::WRITE) || flags.contains(OpenFlags::APPEND);
        if write && read_only_name(&p) {
            return Err(StatusCode::PermissionDenied);
        }
        let f = std::fs::OpenOptions::new()
            .read(flags.contains(OpenFlags::READ) || !write)
            .write(write)
            .append(flags.contains(OpenFlags::APPEND))
            .create(flags.contains(OpenFlags::CREATE) && !flags.contains(OpenFlags::EXCLUDE))
            .create_new(flags.contains(OpenFlags::CREATE) && flags.contains(OpenFlags::EXCLUDE))
            .truncate(flags.contains(OpenFlags::TRUNCATE))
            .open(&l)
            .map_err(|e| io_code(&e))?;
        if let Some(m) = attrs.permissions {
            self.modes.lock().unwrap().insert(p.clone(), m & 0o7777);
        }
        let h = self.handle();
        self.files.insert(h.clone(), (f, p));
        Ok(Handle { id, handle: h.into() })
    }

    async fn read(&mut self, id: u32, handle: SftpHandle, offset: u64, len: u32) -> Result<Data, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let (f, _) = self.files.get_mut(&key).ok_or(StatusCode::Failure)?;
        f.seek(SeekFrom::Start(offset)).map_err(|_| StatusCode::Failure)?;
        let mut buf = vec![0u8; len as usize];
        let n = f.read(&mut buf).map_err(|_| StatusCode::Failure)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(&mut self, id: u32, handle: SftpHandle, offset: u64, data: Vec<u8>) -> Result<Status, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let (f, _) = self.files.get_mut(&key).ok_or(StatusCode::Failure)?;
        f.seek(SeekFrom::Start(offset)).map_err(|_| StatusCode::Failure)?;
        f.write_all(&data).map_err(|_| StatusCode::Failure)?;
        Ok(status(id, StatusCode::Ok))
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let (f, p) = self.files.get(&key).ok_or(StatusCode::Failure)?;
        let md = f.metadata().map_err(|_| StatusCode::Failure)?;
        Ok(Attrs { id, attrs: attrs_of(&self.modes, p, &md) })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        self.files.remove(&key);
        self.dirs.remove(&key);
        Ok(status(id, StatusCode::Ok))
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let p = normalize(&self.home, &path);
        let l = local(&p).ok_or(StatusCode::NoSuchFile)?;
        let mut list = vec![];
        for e in std::fs::read_dir(&l).map_err(|e| io_code(&e))?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Ok(md) = e.metadata() {
                let child = if p == "/" { format!("/{name}") } else { format!("{p}/{name}") };
                list.push(File::new(name, attrs_of(&self.modes, &child, &md)));
            }
        }
        let h = self.handle();
        self.dirs.insert(h.clone(), Some(list));
        Ok(Handle { id, handle: h.into() })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let slot = self.dirs.get_mut(&key).ok_or(StatusCode::Failure)?;
        // Send the listing in pages, as real servers do.
        match slot {
            Some(list) if !list.is_empty() => {
                let n = list.len().min(1000);
                let files: Vec<File> = list.drain(..n).collect();
                Ok(Name { id, files })
            }
            _ => {
                *slot = None;
                Err(StatusCode::Eof)
            }
        }
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        let p = normalize(&self.home, &filename);
        let l = local(&p).ok_or(StatusCode::NoSuchFile)?;
        std::fs::remove_file(l).map_err(|e| io_code(&e))?;
        Ok(status(id, StatusCode::Ok))
    }

    async fn mkdir(&mut self, id: u32, path: SftpString, _attrs: FileAttributes) -> Result<Status, Self::Error> {
        let p = normalize(&self.home, &path);
        let l = local(&p).ok_or(StatusCode::NoSuchFile)?;
        std::fs::create_dir(l).map_err(|e| io_code(&e))?;
        Ok(status(id, StatusCode::Ok))
    }

    async fn rmdir(&mut self, id: u32, path: SftpString) -> Result<Status, Self::Error> {
        let p = normalize(&self.home, &path);
        let l = local(&p).ok_or(StatusCode::NoSuchFile)?;
        std::fs::remove_dir(l).map_err(|e| io_code(&e))?;
        Ok(status(id, StatusCode::Ok))
    }

    async fn rename(&mut self, id: u32, old: SftpString, new: SftpString) -> Result<Status, Self::Error> {
        let o = local(&normalize(&self.home, &old)).ok_or(StatusCode::NoSuchFile)?;
        let n = local(&normalize(&self.home, &new)).ok_or(StatusCode::NoSuchFile)?;
        if n.exists() {
            return Err(StatusCode::Failure);
        }
        std::fs::rename(o, n).map_err(|e| io_code(&e))?;
        Ok(status(id, StatusCode::Ok))
    }
}
