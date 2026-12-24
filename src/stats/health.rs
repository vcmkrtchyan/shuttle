//! Health in the server list: off by default, switched on per server.
//! Each check signs in with keys only (it never asks for anything), reads
//! load, memory and disk once, and disconnects. The schedule runs every
//! 60 seconds with jitter, at most 5 checks at once, and backs off after
//! failures.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::ssh::{self, Target};

pub const INTERVAL: Duration = Duration::from_secs(60);
pub const MAX_AT_ONCE: usize = 5;

const ONCE: &str = r#"exec sh -c '[ -r /proc/loadavg ] || { echo @@NOPROC; exit 0; }
echo "@@CPUS $(grep -c "^cpu[0-9]" /proc/stat)"
echo "@@LOAD $(cat /proc/loadavg)"
grep -E "^(MemTotal|MemAvailable|MemFree):" /proc/meminfo
echo @@DF
df -P -k / 2>/dev/null | tail -n 1'"#;

#[derive(Clone, Debug, PartialEq)]
pub enum Health {
    /// Reachable and not under pressure.
    Good(String),
    /// Reachable, but load, memory or disk is high.
    Strained(String),
    /// Could not connect or sign in.
    Down(String),
}

impl Health {
    pub fn summary(&self) -> &str {
        match self {
            Health::Good(s) | Health::Strained(s) | Health::Down(s) => s,
        }
    }
}

/// Reads the one-shot output into a verdict.
pub fn judge(out: &str) -> Health {
    if out.contains("@@NOPROC") {
        return Health::Good("Reachable".into());
    }
    let mut cpus = 1.0f32;
    let mut load = 0.0f32;
    let (mut total, mut avail, mut free) = (0u64, None, 0u64);
    let mut disk = None;
    let mut in_df = false;
    for line in out.lines() {
        if let Some(n) = line.strip_prefix("@@CPUS ") {
            cpus = n.trim().parse::<f32>().unwrap_or(1.0).max(1.0);
        } else if let Some(l) = line.strip_prefix("@@LOAD ") {
            load = l.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        } else if line == "@@DF" {
            in_df = true;
        } else if in_df {
            let v: Vec<&str> = line.split_whitespace().collect();
            if v.len() >= 6 {
                disk = v[v.len() - 2].trim_end_matches('%').parse::<u32>().ok();
            }
        } else if let Some((k, v)) = line.split_once(':') {
            let kb = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
            match k {
                "MemTotal" => total = kb,
                "MemAvailable" => avail = Some(kb),
                "MemFree" => free = kb,
                _ => {}
            }
        }
    }
    let mem = if total > 0 { Some(100u32.saturating_sub((avail.unwrap_or(free) * 100 / total) as u32)) } else { None };
    let per_cpu = load / cpus;
    let mut parts = vec![format!("load {load:.2}")];
    if let Some(m) = mem {
        parts.push(format!("memory {m}%"));
    }
    if let Some(d) = disk {
        parts.push(format!("disk {d}%"));
    }
    let text = parts.join(" · ");
    if per_cpu >= 1.0 || mem.is_some_and(|m| m >= 90) || disk.is_some_and(|d| d >= 90) {
        Health::Strained(text)
    } else {
        Health::Good(text)
    }
}

pub async fn check(target: Target, identities: Vec<std::path::PathBuf>, known_hosts: Option<std::path::PathBuf>, db_path: std::path::PathBuf) -> Health {
    let remote = match ssh::probe(target, identities, known_hosts, db_path).await {
        Ok(r) => r,
        Err(e) => return Health::Down(e),
    };
    let out = tokio::time::timeout(Duration::from_secs(15), remote.exec(ONCE, None)).await;
    remote.disconnect().await;
    match out {
        Ok(Ok(o)) => judge(&String::from_utf8_lossy(&o.stdout)),
        Ok(Err(e)) => Health::Down(e),
        Err(_) => Health::Down("The check did not finish in time.".into()),
    }
}

/// Per-server schedule.
#[derive(Default)]
pub struct Schedule {
    state: HashMap<String, Slot>,
    seed: u64,
}

struct Slot {
    due: Instant,
    failures: u32,
    running: bool,
}

impl Schedule {
    fn jitter(&mut self) -> Duration {
        // xorshift: enough to spread checks out, no crate needed.
        if self.seed == 0 {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
            self.seed = t ^ 0x9e37_79b9_7f4a_7c15 ^ std::process::id() as u64;
        }
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        Duration::from_millis(self.seed % 10_000)
    }

    /// Servers to check now, given the ones switched on. Marks them running.
    pub fn due(&mut self, enabled: &[String], now: Instant) -> Vec<String> {
        self.state.retain(|k, _| enabled.contains(k));
        let mut running = self.state.values().filter(|s| s.running).count();
        let mut out = vec![];
        for name in enabled {
            if !self.state.contains_key(name) {
                // First check soon after switching on, spread a little.
                let due = now + self.jitter() / 5;
                self.state.insert(name.clone(), Slot { due, failures: 0, running: false });
            }
            let slot = &self.state[name];
            if running < MAX_AT_ONCE && !slot.running && slot.due <= now {
                self.state.get_mut(name).unwrap().running = true;
                running += 1;
                out.push(name.clone());
            }
        }
        out
    }

    /// Records a result and schedules the next check: every 60 s with
    /// jitter, doubling after each failure up to 16 minutes.
    pub fn done(&mut self, name: &str, ok: bool, now: Instant) {
        let jitter = self.jitter();
        let Some(slot) = self.state.get_mut(name) else { return };
        slot.running = false;
        slot.failures = if ok { 0 } else { slot.failures + 1 };
        let backoff = 1u32 << slot.failures.min(4);
        slot.due = now + INTERVAL * backoff + jitter;
    }

    /// Check this one at the next tick (it was just switched on again).
    pub fn forget(&mut self, name: &str) {
        self.state.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts() {
        let ok = "@@CPUS 4\n@@LOAD 0.50 0.4 0.3 1/2 3\nMemTotal: 1000 kB\nMemAvailable: 600 kB\n@@DF\n/dev/sda1 100 50 50 50% /\n";
        assert_eq!(judge(ok), Health::Good("load 0.50 · memory 40% · disk 50%".into()));
        let busy = ok.replace("@@LOAD 0.50", "@@LOAD 5.00");
        assert!(matches!(judge(&busy), Health::Strained(_)));
        let full = ok.replace("50%", "95%");
        assert!(matches!(judge(&full), Health::Strained(_)));
        let tight = ok.replace("MemAvailable: 600", "MemAvailable: 50");
        assert!(matches!(judge(&tight), Health::Strained(_)));
        assert!(matches!(judge("@@NOPROC\n"), Health::Good(_)));
    }

    #[test]
    fn at_most_five_at_once_and_backoff() {
        let mut s = Schedule::default();
        let t0 = Instant::now();
        let names: Vec<String> = (0..8).map(|i| format!("s{i}")).collect();
        // Nothing is due before the first spread-out delay has passed.
        let later = t0 + Duration::from_secs(3);
        let first = s.due(&names, t0);
        let first_n = first.len() + s.due(&names, later).len();
        assert_eq!(first_n, MAX_AT_ONCE);
        // Nothing more starts while five are running.
        assert!(s.due(&names, later).is_empty());
        let running: Vec<String> = names.iter().filter(|n| s.state[*n].running).cloned().collect();
        for n in &running {
            s.done(n, n != "s0", later);
        }
        let more = s.due(&names, later);
        assert_eq!(more.len(), 3, "the other three start next");
        for n in &more {
            s.done(n, true, later);
        }
        // A success waits about a minute; a failure twice as long.
        if running.contains(&"s0".to_string()) {
            let s0 = s.state["s0"].due - later;
            assert!(s0 >= INTERVAL * 2 && s0 < INTERVAL * 2 + Duration::from_secs(10), "{s0:?}");
        }
        let ok_one = running.iter().find(|n| *n != "s0").unwrap();
        let d = s.state[ok_one].due - later;
        assert!(d >= INTERVAL && d < INTERVAL + Duration::from_secs(10), "{d:?}");
        // Switching a server off drops its schedule.
        s.due(&names[..2].to_vec(), later);
        assert_eq!(s.state.len(), 2);
    }
}
