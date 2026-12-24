//! The user's `~/.ssh/config`: the saved server list.
//!
//! Reading follows OpenSSH: for each option the first value that applies
//! wins, wildcard blocks (`Host *`) fill in what the specific block leaves
//! out, and `IdentityFile` values add up. `Match` blocks are skipped.
//!
//! Editing touches only the one `Host` block it changes. Comments, other
//! blocks, indentation and line endings are kept. A backup (`config.bak`)
//! is written before every change.

use std::path::{Path, PathBuf};

/// The folder holding `config`, `known_hosts` and the default keys.
pub fn ssh_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SHUTTLE_SSH_DIR") {
        return PathBuf::from(dir);
    }
    home().join(".ssh")
}

pub fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

/// A server as the app shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    /// Stable for the life of the app. Saved servers are positive, open
    /// connections that are not saved are negative.
    pub id: i64,
    /// The `Host` name in the config, or the host for unsaved connections.
    pub name: String,
    pub host: String,
    pub port: u16,
    /// Empty when neither the config nor the user gave one.
    pub user: String,
    /// Keys to try, in order.
    pub identities: Vec<PathBuf>,
}

/// One `Host` name from the config, with every option that applies to it resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_files: Vec<String>,
}

impl Entry {
    pub fn to_server(&self, id: i64, ssh_dir: &Path) -> Server {
        let identities = if self.identity_files.is_empty() {
            default_identities(ssh_dir)
        } else {
            self.identity_files.iter().map(|f| expand(f, ssh_dir)).collect()
        };
        Server {
            id,
            name: self.alias.clone(),
            host: self.hostname.clone().unwrap_or_else(|| self.alias.clone()),
            port: self.port.unwrap_or(22),
            user: self.user.clone().unwrap_or_default(),
            identities,
        }
    }
}

/// The keys ssh tries when the config names none.
pub fn default_identities(ssh_dir: &Path) -> Vec<PathBuf> {
    ["id_ed25519", "id_ecdsa", "id_rsa"].iter().map(|n| ssh_dir.join(n)).collect()
}

/// `~/` means the home folder. Keys are referenced by path, never copied.
fn expand(path: &str, ssh_dir: &Path) -> PathBuf {
    let path = path.trim_matches('"');
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        // The home folder is the parent of the .ssh folder.
        return ssh_dir.parent().map(Path::to_path_buf).unwrap_or_else(home).join(rest);
    }
    PathBuf::from(path)
}

struct Line<'a> {
    key: String,
    value: &'a str,
}

fn parse_line(line: &str) -> Option<Line<'_>> {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return None;
    }
    let split = t.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = t[..split].to_ascii_lowercase();
    let value = t[split..].trim_start_matches(|c: char| c.is_whitespace() || c == '=').trim();
    Some(Line { key, value })
}

/// A `Host` or `Match` block, as line numbers into the file.
struct Block {
    patterns: Vec<String>,
    is_match: bool,
    /// The `Host` line.
    start: usize,
    /// One past the last line of the block.
    end: usize,
}

fn blocks(lines: &[&str]) -> Vec<Block> {
    let mut out: Vec<Block> = vec![];
    for (i, line) in lines.iter().enumerate() {
        if let Some(l) = parse_line(line) {
            if l.key == "host" || l.key == "match" {
                if let Some(last) = out.last_mut() {
                    last.end = i;
                }
                out.push(Block {
                    patterns: l.value.split_whitespace().map(|p| p.trim_matches('"').to_string()).collect(),
                    is_match: l.key == "match",
                    start: i,
                    end: lines.len(),
                });
            }
        }
    }
    // A block ends after its last option, so blank lines and comments that
    // come before the next block stay with that one.
    for b in &mut out {
        while b.end > b.start + 1 && parse_line(lines[b.end - 1]).is_none() {
            b.end -= 1;
        }
    }
    out
}

fn glob(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|i| go(&p[1..], &t[i..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some(c) => t.first().is_some_and(|x| x.eq_ignore_ascii_case(c)) && go(&p[1..], &t[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    go(&p, &t)
}

fn block_matches(patterns: &[String], name: &str) -> bool {
    let mut hit = false;
    for p in patterns {
        if let Some(neg) = p.strip_prefix('!') {
            if glob(neg, name) {
                return false;
            }
        } else if glob(p, name) {
            hit = true;
        }
    }
    hit
}

fn is_plain(pattern: &str) -> bool {
    !pattern.contains(['*', '?', '!'])
}

/// Every concrete `Host` name in the file, in file order, resolved.
pub fn entries(text: &str) -> Vec<Entry> {
    let lines: Vec<&str> = text.lines().collect();
    let bs = blocks(&lines);
    let mut out = vec![];
    for b in bs.iter().filter(|b| !b.is_match) {
        for alias in b.patterns.iter().filter(|p| is_plain(p)) {
            if out.iter().any(|e: &Entry| e.alias == *alias) {
                continue;
            }
            out.push(resolve(&lines, &bs, alias));
        }
    }
    out
}

fn resolve(lines: &[&str], bs: &[Block], alias: &str) -> Entry {
    let mut e = Entry { alias: alias.to_string(), hostname: None, user: None, port: None, identity_files: vec![] };
    let mut apply = |range: std::ops::Range<usize>| {
        for line in &lines[range] {
            let Some(l) = parse_line(line) else { continue };
            let v = l.value.trim_matches('"').to_string();
            match l.key.as_str() {
                "hostname" if e.hostname.is_none() => e.hostname = Some(v.replace("%h", alias)),
                "user" if e.user.is_none() => e.user = Some(v),
                "port" if e.port.is_none() => e.port = v.parse().ok(),
                "identityfile" => e.identity_files.push(v),
                _ => {}
            }
        }
    };
    // Options before the first block apply to every host.
    apply(0..bs.first().map_or(lines.len(), |b| b.start));
    for b in bs.iter().filter(|b| !b.is_match && block_matches(&b.patterns, alias)) {
        apply(b.start + 1..b.end);
    }
    e
}

fn newline(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// The block that is exactly `Host <alias>`. Blocks that list several names
/// are not edited here, since a change would affect the others too.
fn own_block<'a>(bs: &'a [Block], alias: &str) -> Result<&'a Block, String> {
    let any = bs.iter().find(|b| !b.is_match && b.patterns.iter().any(|p| p == alias));
    match any {
        None => Err(format!("{alias} is not in the SSH config any more.")),
        Some(b) if b.patterns.len() == 1 => Ok(b),
        Some(_) => Err(format!("{alias} shares its Host line with other names. Edit it in the SSH config file.")),
    }
}

/// The text of a new block.
fn block_text(alias: &str, host: &str, port: u16, user: &str, nl: &str) -> String {
    let mut s = format!("Host {alias}{nl}");
    if host != alias {
        s.push_str(&format!("  HostName {host}{nl}"));
    }
    if !user.is_empty() {
        s.push_str(&format!("  User {user}{nl}"));
    }
    if port != 22 {
        s.push_str(&format!("  Port {port}{nl}"));
    }
    s
}

pub fn add_host(text: &str, alias: &str, host: &str, port: u16, user: &str) -> String {
    let nl = newline(text);
    let mut out = text.to_string();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push_str(nl);
        }
        if !out.ends_with(&format!("{nl}{nl}")) && !out.trim().is_empty() {
            out.push_str(nl);
        }
    }
    out.push_str(&block_text(alias, host, port, user, nl));
    out
}

/// Changes the name, host, port and user of `Host <old>`, keeping its other lines.
pub fn update_host(text: &str, old: &str, alias: &str, host: &str, port: u16, user: &str) -> Result<String, String> {
    let nl = newline(text);
    let lines: Vec<&str> = text.lines().collect();
    let bs = blocks(&lines);
    let b = own_block(&bs, old)?;
    let indent = lines[b.start + 1..b.end]
        .iter()
        .find(|l| parse_line(l).is_some())
        .map(|l| l[..l.len() - l.trim_start().len()].to_string())
        .unwrap_or_else(|| "  ".into());

    let wanted: [(&str, &str, Option<String>); 3] = [
        ("hostname", "HostName", (host != alias).then(|| host.to_string())),
        ("user", "User", (!user.is_empty()).then(|| user.to_string())),
        ("port", "Port", (port != 22).then(|| port.to_string())),
    ];
    let host_line = lines[b.start];
    let lead = &host_line[..host_line.len() - host_line.trim_start().len()];
    let mut body: Vec<String> = vec![format!("{lead}Host {alias}")];
    let mut done = [false; 3];
    for line in &lines[b.start + 1..b.end] {
        let slot = parse_line(line).and_then(|l| wanted.iter().position(|w| w.0 == l.key));
        match slot {
            Some(i) if !done[i] => {
                done[i] = true;
                if let Some(v) = &wanted[i].2 {
                    let pad = &line[..line.len() - line.trim_start().len()];
                    body.push(format!("{pad}{} {v}", wanted[i].1));
                }
            }
            // A repeated option would be ignored by ssh anyway: drop it.
            Some(_) => {}
            None => body.push(line.to_string()),
        }
    }
    for (i, w) in wanted.iter().enumerate() {
        if !done[i] {
            if let Some(v) = &w.2 {
                body.push(format!("{indent}{} {v}", w.1));
            }
        }
    }
    let mut out: Vec<String> = lines[..b.start].iter().map(|s| s.to_string()).collect();
    out.extend(body);
    out.extend(lines[b.end..].iter().map(|s| s.to_string()));
    let mut s = out.join(nl);
    if text.ends_with('\n') {
        s.push_str(nl);
    }
    Ok(s)
}

/// Removes `Host <alias>` and its lines.
pub fn remove_host(text: &str, alias: &str) -> Result<String, String> {
    let nl = newline(text);
    let lines: Vec<&str> = text.lines().collect();
    let bs = blocks(&lines);
    let b = own_block(&bs, alias)?;
    let mut end = b.end;
    // Take one blank line after it, so blocks do not pile up gaps.
    if end < lines.len() && lines[end].trim().is_empty() {
        end += 1;
    }
    let mut out: Vec<&str> = lines[..b.start].to_vec();
    out.extend(&lines[end..]);
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    let mut s = out.join(nl);
    if !s.is_empty() && text.ends_with('\n') {
        s.push_str(nl);
    }
    Ok(s)
}

/// Writes the config, keeping the previous version as `config.bak`.
pub fn write(ssh_dir: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(ssh_dir)?;
    // The config may be a link into a dotfiles folder: write what it points to.
    let path = ssh_dir.join("config");
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let tmp = path.with_file_name("config.shuttle-tmp");
    std::fs::write(&tmp, text)?;
    if path.exists() {
        std::fs::copy(&path, ssh_dir.join("config.bak"))?;
        std::fs::set_permissions(&tmp, std::fs::metadata(&path)?.permissions())?;
    }
    std::fs::rename(&tmp, &path)
}

pub fn read(ssh_dir: &Path) -> String {
    std::fs::read_to_string(ssh_dir.join("config")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: &str = "# my servers\nUser fallback\n\nHost web\n  HostName 10.0.0.1\n  User root\n\n# the db\nHost db db-alias\n    HostName 10.0.0.2\n    Port 2200\n\nHost *.lan\n  User lanuser\n  IdentityFile ~/.ssh/lan_key\n\nHost box.lan\n  Port 2022\n\nMatch host foo\n  User nobody\n\nHost *\n  IdentityFile ~/.ssh/id_rsa\n";

    #[test]
    fn reads_like_openssh() {
        let e = entries(CFG);
        let names: Vec<&str> = e.iter().map(|e| e.alias.as_str()).collect();
        assert_eq!(names, ["web", "db", "db-alias", "box.lan"]);
        assert_eq!(e[0].hostname.as_deref(), Some("10.0.0.1"));
        // The top-level User comes first in the file, so it wins (as in ssh).
        assert_eq!(e[0].user.as_deref(), Some("fallback"));
        assert_eq!(e[1].port, Some(2200));
        assert_eq!(e[2].hostname.as_deref(), Some("10.0.0.2"));
        assert_eq!(e[3].port, Some(2022));
        assert_eq!(e[3].hostname, None);
        assert_eq!(e[3].identity_files, ["~/.ssh/lan_key", "~/.ssh/id_rsa"]);
    }

    #[test]
    fn specific_block_beats_wildcard() {
        let e = entries("Host a\n User alice\nHost *\n User bob\n Port 2\n");
        assert_eq!(e[0].user.as_deref(), Some("alice"));
        assert_eq!(e[0].port, Some(2));
    }

    #[test]
    fn server_defaults() {
        let dir = Path::new("C:/u/.ssh");
        let s = entries("Host a\n")[0].to_server(1, dir);
        assert_eq!((s.host.as_str(), s.port, s.user.as_str()), ("a", 22, ""));
        assert_eq!(s.identities, default_identities(dir));
        let s = entries("Host a\n IdentityFile ~/.ssh/k\n")[0].to_server(1, dir);
        assert_eq!(s.identities, [Path::new("C:/u").join(".ssh/k")]);
    }

    #[test]
    fn add_keeps_the_rest() {
        let out = add_host(CFG, "new", "1.2.3.4", 2222, "me");
        assert!(out.starts_with(CFG));
        assert!(out.ends_with("\n\nHost new\n  HostName 1.2.3.4\n  User me\n  Port 2222\n"));
        assert_eq!(add_host("", "a", "a", 22, ""), "Host a\n");
        assert_eq!(add_host("Host x", "a", "h", 22, ""), "Host x\n\nHost a\n  HostName h\n");
    }

    #[test]
    fn update_changes_only_its_block() {
        let out = update_host(CFG, "web", "web-prod", "10.0.0.9", 2201, "").unwrap();
        assert!(out.contains("Host web-prod\n  HostName 10.0.0.9\n  Port 2201\n\n# the db\n"), "{out}");
        assert!(!out.contains("User root"));
        assert_eq!(out.replace("Host web-prod\n  HostName 10.0.0.9\n  Port 2201\n", ""), CFG.replace("Host web\n  HostName 10.0.0.1\n  User root\n", ""));
    }

    #[test]
    fn update_keeps_other_options_and_indent() {
        let cfg = "Host a\n    HostName old\n    ForwardAgent yes\n";
        let out = update_host(cfg, "a", "a", "new", 22, "u").unwrap();
        assert_eq!(out, "Host a\n    HostName new\n    ForwardAgent yes\n    User u\n");
    }

    #[test]
    fn shared_host_lines_are_not_edited() {
        assert!(update_host(CFG, "db", "x", "h", 22, "").is_err());
        assert!(remove_host(CFG, "db-alias").is_err());
        assert!(remove_host(CFG, "missing").is_err());
    }

    #[test]
    fn remove_keeps_comments_of_the_next_block() {
        let out = remove_host(CFG, "web").unwrap();
        assert!(out.contains("User fallback\n\n# the db\nHost db db-alias\n"), "{out}");
        assert!(!out.contains("10.0.0.1"));
        assert_eq!(remove_host("Host a\n", "a").unwrap(), "");
    }

    #[test]
    fn windows_line_endings_survive() {
        let cfg = CFG.replace('\n', "\r\n");
        let out = update_host(&cfg, "web", "web", "h", 22, "root").unwrap();
        assert!(!out.replace("\r\n", "").contains('\n'));
        let out = add_host(&cfg, "n", "h", 22, "");
        assert!(out.ends_with("\r\n\r\nHost n\r\n  HostName h\r\n"));
    }

    #[test]
    fn write_keeps_a_backup() {
        let dir = std::env::temp_dir().join(format!("shuttle-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write(&dir, "Host a\n").unwrap();
        assert!(!dir.join("config.bak").exists());
        write(&dir, "Host b\n").unwrap();
        assert_eq!(read(&dir), "Host b\n");
        assert_eq!(std::fs::read_to_string(dir.join("config.bak")).unwrap(), "Host a\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod real_config {
    /// Reads the real ~/.ssh/config (never writes it). Run by hand:
    /// cargo test --release -- --ignored real_config --nocapture
    #[test]
    #[ignore]
    fn real_config_parses() {
        let dir = super::ssh_dir();
        for e in super::entries(&super::read(&dir)) {
            let s = e.to_server(0, &dir);
            let keys: Vec<String> = s.identities.iter().filter(|p| p.is_file()).map(|p| p.display().to_string()).collect();
            println!("{} user={} port={} host_set={} keys={:?}", s.name, s.user, s.port, e.hostname.is_some(), keys);
        }
    }
}
