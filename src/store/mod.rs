//! Local storage: known host keys and settings, in a SQLite database.
//! Servers are not here: they live in `~/.ssh/config`.

use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};

pub fn data_dir() -> PathBuf {
    // Override for testing, so test runs never touch the real server list.
    if let Some(dir) = std::env::var_os("SHUTTLE_DATA_DIR") {
        let dir = PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        return dir;
    }
    let dir = data_home().unwrap_or_else(std::env::temp_dir).join(if cfg!(target_os = "linux") { "shuttle" } else { "Shuttle" });
    let _ = std::fs::create_dir_all(&dir);
    // Files opened from servers are kept here too: for this user only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

/// Where this system keeps applications' data.
fn data_home() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    if cfg!(windows) {
        var("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        Some(var("HOME")?.join("Library/Application Support"))
    } else {
        var("XDG_DATA_HOME").or_else(|| Some(var("HOME")?.join(".local/share")))
    }
}

/// Copies the database the app kept under its earlier name, once. The copy is
/// complete even while the earlier version is running.
pub fn import_earlier_data(to: &Path) {
    if let Some(from) = data_home().map(|d| d.join("ssh-client").join("data.db"))
        && std::env::var_os("SHUTTLE_DATA_DIR").is_none()
    {
        copy_database(&from, to);
    }
}

fn copy_database(from: &Path, to: &Path) {
    if to.exists() || !from.exists() {
        return;
    }
    let copy = || -> rusqlite::Result<()> {
        let old = Connection::open(from)?;
        old.busy_timeout(std::time::Duration::from_secs(5))?;
        old.execute("VACUUM INTO ?1", params![to.to_string_lossy()])?;
        Ok(())
    };
    if let Err(e) = copy() {
        eprintln!("could not copy the earlier database: {e}");
    }
}

pub enum HostKeyCheck {
    Known,
    Unknown,
    /// A different key is stored for this host. Holds the stored key type.
    Changed { stored_type: String },
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: PathBuf) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        // Several connections share the file (the UI and each session); wait
        // for a lock instead of failing.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let s = Self { conn };
        s.migrate()?;
        Ok(s)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let s = Self { conn: Connection::open_in_memory()? };
        s.migrate()?;
        Ok(s)
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             -- Servers live in ~/.ssh/config. The app's own server list, and
             -- the folders and credentials that belonged to it, are gone.
             DROP TABLE IF EXISTS servers;
             DROP TABLE IF EXISTS credentials;
             DROP TABLE IF EXISTS folders;
             CREATE TABLE IF NOT EXISTS known_hosts (
                 host TEXT NOT NULL,
                 port INTEGER NOT NULL,
                 key_type TEXT NOT NULL,
                 public_key TEXT NOT NULL,
                 first_seen INTEGER NOT NULL,
                 PRIMARY KEY (host, port)
             );
             CREATE TABLE IF NOT EXISTS settings (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )
    }

    pub fn check_host_key(&self, host: &str, port: u16, key_type: &str, key: &str) -> rusqlite::Result<HostKeyCheck> {
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT key_type, public_key FROM known_hosts WHERE host = ?1 AND port = ?2",
                params![host, port as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(match row {
            None => HostKeyCheck::Unknown,
            Some((t, k)) if t == key_type && k == key => HostKeyCheck::Known,
            Some((t, _)) => HostKeyCheck::Changed { stored_type: t },
        })
    }

    /// Store a host key the user accepted. Never replaces a different stored key:
    /// a changed key blocks the connection and must be resolved deliberately.
    pub fn trust_host_key(&self, host: &str, port: u16, key_type: &str, key: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO known_hosts (host, port, key_type, public_key, first_seen)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![host, port as i64, key_type, key, now()],
        )?;
        Ok(())
    }

    pub fn setting(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_setting(&self, key: &str, value: Option<&str>) -> rusqlite::Result<()> {
        match value {
            Some(v) => self.conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
                params![key, v],
            )?,
            None => self.conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?,
        };
        Ok(())
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_data_is_copied_once() {
        let dir = std::env::temp_dir().join(format!("shuttle-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("old.db"), dir.join("new.db"));
        // Still open, with its changes not yet in the main file.
        let old = Store::open(from.clone()).unwrap();
        old.set_setting("files.open", Some("1")).unwrap();
        copy_database(&from, &to);
        assert_eq!(Store::open(to.clone()).unwrap().setting("files.open").as_deref(), Some("1"));
        old.set_setting("files.open", Some("0")).unwrap();
        copy_database(&from, &to);
        assert_eq!(Store::open(to).unwrap().setting("files.open").as_deref(), Some("1"));
        drop(old);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn host_keys() {
        let s = Store::open_in_memory().unwrap();
        assert!(matches!(s.check_host_key("10.0.0.1", 22, "ed25519", "AAA").unwrap(), HostKeyCheck::Unknown));
        s.trust_host_key("10.0.0.1", 22, "ed25519", "AAA").unwrap();
        assert!(matches!(s.check_host_key("10.0.0.1", 22, "ed25519", "AAA").unwrap(), HostKeyCheck::Known));
        assert!(matches!(s.check_host_key("10.0.0.1", 22, "ed25519", "BBB").unwrap(), HostKeyCheck::Changed { .. }));
        // A changed key is never silently overwritten.
        s.trust_host_key("10.0.0.1", 22, "ed25519", "BBB").unwrap();
        assert!(matches!(s.check_host_key("10.0.0.1", 22, "ed25519", "BBB").unwrap(), HostKeyCheck::Changed { .. }));
    }

    #[test]
    fn settings() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.setting("health.web"), None);
        s.set_setting("health.web", Some("1")).unwrap();
        s.set_setting("health.web", Some("2")).unwrap();
        assert_eq!(s.setting("health.web").as_deref(), Some("2"));
        s.set_setting("health.web", None).unwrap();
        assert_eq!(s.setting("health.web"), None);
    }
}
