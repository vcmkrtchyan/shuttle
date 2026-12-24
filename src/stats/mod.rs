//! Live server stats: one long-lived channel runs a small shell loop that
//! prints parts of `/proc` and `df` every 2 seconds; this parses them.

pub mod health;

use std::time::Duration;

use russh::ChannelMsg;
use tokio::sync::mpsc;

use crate::ssh::Remote;

/// The remote loop. Run with `sh -c` so it works whatever the login shell
/// is; it holds no single quotes or backslashes for that reason.
const LOOP: &str = r#"[ -r /proc/stat ] || { echo @@NOPROC; exit 0; }
echo "@@CPUS $(grep -c "^cpu[0-9]" /proc/stat)"
while :; do
echo @@BEGIN
head -n 1 /proc/stat
grep -E "^(MemTotal|MemAvailable|MemFree):" /proc/meminfo
echo "@@LOAD $(cat /proc/loadavg)"
echo "@@UP $(cat /proc/uptime)"
echo @@NET
tail -n +3 /proc/net/dev 2>/dev/null
echo @@DF
df -P -k / 2>/dev/null | tail -n 1
echo @@END
sleep 2
done"#;

pub fn command() -> String {
    format!("exec sh -c '{LOOP}'")
}

/// One reading, as printed.
#[derive(Clone, Debug, Default, PartialEq)]
struct Raw {
    cpu_total: u64,
    cpu_idle: u64,
    mem_total_kb: u64,
    mem_avail_kb: Option<u64>,
    mem_free_kb: u64,
    load: [f32; 3],
    uptime: f64,
    net: Option<(u64, u64)>,
    disk: Option<(u64, u64)>,
}

/// What the bar shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    /// Percent busy since the previous reading; `None` for the first.
    pub cpu: Option<f32>,
    pub cpus: u32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub disk_used: u64,
    pub disk_total: u64,
    /// Bytes per second down and up, all interfaces but loopback.
    pub net: Option<(f64, f64)>,
    pub load: [f32; 3],
    pub uptime_secs: u64,
}

#[derive(Default)]
enum Section {
    #[default]
    Head,
    Net,
    Df,
}

/// Turns the loop's output, line by line, into readings.
#[derive(Default)]
pub struct Parser {
    cpus: u32,
    cur: Option<Raw>,
    section: Section,
    prev: Option<(Raw, f64)>,
    pub no_proc: bool,
}

impl Parser {
    /// Feeds one line. `now` is seconds on any steady clock. Returns a
    /// reading when one is complete.
    pub fn line(&mut self, line: &str, now: f64) -> Option<Stats> {
        let line = line.trim_end_matches('\r');
        if line == "@@NOPROC" {
            self.no_proc = true;
            return None;
        }
        if let Some(n) = line.strip_prefix("@@CPUS ") {
            self.cpus = n.trim().parse().unwrap_or(0);
            return None;
        }
        if line == "@@BEGIN" {
            self.cur = Some(Raw::default());
            self.section = Section::Head;
            return None;
        }
        if line == "@@END" {
            let raw = self.cur.take()?;
            return Some(self.finish(raw, now));
        }
        let cur = self.cur.as_mut()?;
        if line == "@@NET" {
            self.section = Section::Net;
            return None;
        }
        if line == "@@DF" {
            self.section = Section::Df;
            return None;
        }
        if let Some(rest) = line.strip_prefix("@@LOAD ") {
            for (i, v) in rest.split_whitespace().take(3).enumerate() {
                cur.load[i] = v.parse().unwrap_or(0.0);
            }
            return None;
        }
        if let Some(rest) = line.strip_prefix("@@UP ") {
            cur.uptime = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
            return None;
        }
        match self.section {
            Section::Head => {
                if let Some(rest) = line.strip_prefix("cpu ") {
                    let v: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
                    // user nice system idle iowait irq softirq steal (guest
                    // time is already inside user and nice).
                    cur.cpu_total = v.iter().take(8).sum();
                    cur.cpu_idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
                } else if let Some((k, v)) = line.split_once(':') {
                    let kb = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                    match k {
                        "MemTotal" => cur.mem_total_kb = kb,
                        "MemAvailable" => cur.mem_avail_kb = Some(kb),
                        "MemFree" => cur.mem_free_kb = kb,
                        _ => {}
                    }
                }
            }
            Section::Net => {
                if let Some((iface, rest)) = line.split_once(':') {
                    if iface.trim() != "lo" {
                        let v: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
                        if v.len() >= 9 {
                            let (rx, tx) = cur.net.unwrap_or((0, 0));
                            cur.net = Some((rx + v[0], tx + v[8]));
                        }
                    }
                }
            }
            Section::Df => {
                let v: Vec<&str> = line.split_whitespace().collect();
                // Filesystem 1024-blocks Used Available Capacity Mounted-on;
                // the filesystem name may hold spaces, so count from the end.
                if v.len() >= 6 {
                    let n = v.len();
                    let used = v[n - 4].parse::<u64>().ok();
                    let avail = v[n - 3].parse::<u64>().ok();
                    if let (Some(u), Some(a)) = (used, avail) {
                        cur.disk = Some((u * 1024, (u + a) * 1024));
                    }
                }
            }
        }
        None
    }

    fn finish(&mut self, raw: Raw, now: f64) -> Stats {
        let avail = raw.mem_avail_kb.unwrap_or(raw.mem_free_kb);
        let mut s = Stats {
            cpu: None,
            cpus: self.cpus,
            mem_used: raw.mem_total_kb.saturating_sub(avail) * 1024,
            mem_total: raw.mem_total_kb * 1024,
            disk_used: raw.disk.map(|d| d.0).unwrap_or(0),
            disk_total: raw.disk.map(|d| d.1).unwrap_or(0),
            net: None,
            load: raw.load,
            uptime_secs: raw.uptime as u64,
        };
        if let Some((p, t)) = &self.prev {
            let total = raw.cpu_total.saturating_sub(p.cpu_total);
            let idle = raw.cpu_idle.saturating_sub(p.cpu_idle);
            if total > 0 {
                s.cpu = Some(100.0 * (total.saturating_sub(idle)) as f32 / total as f32);
            }
            let dt = now - t;
            if let (Some(a), Some(b)) = (raw.net, p.net) {
                if dt > 0.0 {
                    s.net = Some((a.0.saturating_sub(b.0) as f64 / dt, a.1.saturating_sub(b.1) as f64 / dt));
                }
            }
        }
        self.prev = Some((raw, now));
        s
    }
}

pub enum StatsEvent {
    Reading(Stats),
    /// The server has no `/proc`, or the loop could not start: hide the bar.
    Unavailable,
}

/// Runs the loop until the receiver is dropped (the tab closed) or the
/// channel ends. Dropping the channel closes it, which ends the remote loop.
pub async fn run(remote: Remote, tx: mpsc::UnboundedSender<StatsEvent>) {
    let mut ch = match remote.spawn(&command()).await {
        Ok(c) => c,
        Err(_) => {
            let _ = tx.send(StatsEvent::Unavailable);
            return;
        }
    };
    let started = std::time::Instant::now();
    let mut parser = Parser::default();
    let mut buf: Vec<u8> = vec![];
    loop {
        let msg = tokio::select! {
            m = ch.wait() => m,
            _ = tx.closed() => break,
        };
        match msg {
            Some(ChannelMsg::Data { data }) => {
                buf.extend_from_slice(&data);
                while let Some(i) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=i).collect();
                    let line = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();
                    if let Some(s) = parser.line(&line, started.elapsed().as_secs_f64()) {
                        if tx.send(StatsEvent::Reading(s)).is_err() {
                            break;
                        }
                    }
                    if parser.no_proc {
                        let _ = tx.send(StatsEvent::Unavailable);
                        let _ = ch.close().await;
                        return;
                    }
                }
                // A line never grows this long; drop garbage.
                if buf.len() > 1 << 20 {
                    buf.clear();
                }
            }
            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
            Some(_) => {}
        }
    }
    let _ = ch.close().await;
    let _ = tx.send(StatsEvent::Unavailable);
    // Give the close a moment to go out before the channel is dropped.
    tokio::time::sleep(Duration::from_millis(10)).await;
}

pub fn rate(bps: f64) -> String {
    if bps < 1024.0 {
        format!("{bps:.0} B/s")
    } else if bps < 1024.0 * 1024.0 {
        format!("{:.0} KB/s", bps / 1024.0)
    } else {
        format!("{:.1} MB/s", bps / 1024.0 / 1024.0)
    }
}

pub fn gb(bytes: u64) -> String {
    let g = bytes as f64 / 1024.0 / 1024.0 / 1024.0;
    if g < 10.0 { format!("{g:.1}") } else { format!("{g:.0}") }
}

pub fn uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two readings as a Linux server prints them.
    const SAMPLE: &str = "@@CPUS 4
@@BEGIN
cpu  1000 0 500 8000 100 0 0 0 0 0
MemTotal:        8000000 kB
MemFree:         1000000 kB
MemAvailable:    6000000 kB
@@LOAD 0.52 0.40 0.31 2/301 12345
@@UP 93784.12 300000.00
@@NET
    lo: 999999 10 0 0 0 0 0 0 999999 10 0 0 0 0 0 0
  eth0: 1000000 900 0 0 0 0 0 0 500000 400 0 0 0 0 0 0
@@DF
/dev/sda1 41152736 20576368 20576368 50% /
@@END
@@BEGIN
cpu  1300 0 600 8500 100 0 0 0 0 0
MemTotal:        8000000 kB
MemFree:         1000000 kB
MemAvailable:    5000000 kB
@@LOAD 0.60 0.42 0.31 1/301 12346
@@UP 93786.12 300007.00
@@NET
    lo: 1999999 10 0 0 0 0 0 0 1999999 10 0 0 0 0 0 0
  eth0: 1200000 900 0 0 0 0 0 0 504000 400 0 0 0 0 0 0
@@DF
/dev/sda1 41152736 20576368 20576368 50% /
@@END
";

    fn feed(p: &mut Parser, text: &str, t: f64) -> Vec<Stats> {
        text.lines().filter_map(|l| p.line(l, t)).collect()
    }

    #[test]
    fn readings_from_proc() {
        let mut p = Parser::default();
        let (a, b) = SAMPLE.split_at(SAMPLE.find("@@END").unwrap() + 6);
        let first = feed(&mut p, a, 0.0);
        let second = feed(&mut p, b, 2.0);
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        let s1 = &first[0];
        assert_eq!(s1.cpu, None);
        assert_eq!(s1.cpus, 4);
        assert_eq!(s1.mem_used, 2_000_000 * 1024);
        assert_eq!(s1.uptime_secs, 93784);
        assert_eq!(s1.disk_total, 41152736 * 1024);
        let s2 = &second[0];
        // 900 ticks passed, 500 of them idle.
        assert!((s2.cpu.unwrap() - 44.44).abs() < 0.1, "{:?}", s2.cpu);
        assert_eq!(s2.mem_used, 3_000_000 * 1024);
        // Loopback is left out: 200,000 B down and 4,000 B up in 2 s.
        assert_eq!(s2.net, Some((100_000.0, 2_000.0)));
        assert_eq!(s2.load, [0.60, 0.42, 0.31]);
    }

    #[test]
    fn a_server_without_proc() {
        let mut p = Parser::default();
        assert!(feed(&mut p, "@@NOPROC\n", 0.0).is_empty());
        assert!(p.no_proc);
    }

    #[test]
    fn short_cpu_lines_and_no_net() {
        // Older kernels and Cygwin print fewer cpu fields and no net/dev.
        let mut p = Parser::default();
        let text = "@@BEGIN\ncpu 100 0 50 850\nMemTotal: 1000 kB\nMemFree: 400 kB\n@@NET\n@@DF\nC:/Program Files/Git 100 60 40 60% /\n@@END\n";
        let s = feed(&mut p, text, 0.0);
        assert_eq!(s[0].mem_used, 600 * 1024);
        assert_eq!(s[0].disk_used, 60 * 1024);
        assert_eq!(s[0].net, None);
    }

    #[test]
    fn the_loop_survives_any_login_shell() {
        assert!(!LOOP.contains('\''), "single quotes would end the sh -c argument");
        assert!(!LOOP.contains('\\'), "fish treats backslashes in quotes differently");
    }

    #[test]
    fn labels() {
        assert_eq!(rate(500.0), "500 B/s");
        assert_eq!(rate(2048.0), "2 KB/s");
        assert_eq!(uptime(93784), "1d 2h");
        assert_eq!(uptime(3700), "1h 1m");
        assert_eq!(gb(8 * 1024 * 1024 * 1024), "8.0");
    }
}
