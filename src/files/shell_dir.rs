//! Asks the server which folder the terminal is in, on a channel of its own.
//! Nothing is typed into the shell, so it works while a program is running.

use crate::ssh::Remote;

/// The shell and this command are children of the same sshd process; the
/// shell is the oldest one with a terminal. In order, this prints the folder
/// of the active tmux pane, of the program in the foreground (which may be a
/// shell inside the shell), or of the shell. It prints nothing if it cannot
/// tell. No single quotes or backslashes, so any login shell can pass it on.
const SCRIPT: &str = r##"
[ "$PPID" -gt 1 ] || exit 0
best= start= fg=
for d in /proc/[0-9]*; do
  line=
  { read -r line < "$d/stat"; } 2>/dev/null || continue
  set -- ${line##*") "}
  [ "$2" = "$PPID" ] && [ "$5" != 0 ] || continue
  if [ -z "$start" ] || [ "${20}" -lt "$start" ]; then
    best=${d##*/} start=${20} fg=$6
  fi
done
[ -n "$best" ] || exit 0
dir=
if command -v tmux >/dev/null 2>&1; then
  tty=$(readlink "/proc/$best/fd/0" 2>/dev/null)
  dir=$(tmux list-clients -F "#{client_tty} #{pane_current_path}" 2>/dev/null |
    while read -r t p; do
      if [ "$t" = "$tty" ]; then printf "%s" "$p"; break; fi
    done)
fi
[ -n "$dir" ] || dir=$(readlink "/proc/$fg/cwd" 2>/dev/null)
[ -n "$dir" ] || dir=$(readlink "/proc/$best/cwd" 2>/dev/null)
printf "%s" "$dir"
"##;

pub async fn find(remote: &Remote) -> Option<String> {
    let command = format!("exec sh -c '{SCRIPT}'");
    let run = remote.exec(&command, None);
    let out = tokio::time::timeout(std::time::Duration::from_secs(8), run).await.ok()?.ok()?;
    parse(&out.stdout)
}

/// Server output is untrusted: only a plain absolute path counts.
fn parse(out: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(out).ok()?;
    (s.starts_with('/') && s.len() <= 4096 && !s.contains(char::is_control)).then(|| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_absolute_paths_count() {
        assert_eq!(parse(b"/srv/my app").as_deref(), Some("/srv/my app"));
        assert_eq!(parse(b""), None);
        assert_eq!(parse(b"tmp"), None);
        assert_eq!(parse(b"/tmp\n/etc"), None);
        assert_eq!(parse(b"/\x1b[2J"), None);
        assert!(!SCRIPT.contains('\'') && !SCRIPT.contains('\\'));
    }

    /// Runs the script in Git Bash against a made-up /proc.
    #[test]
    #[ignore]
    fn e2e_script_finds_the_shell() {
        let base = std::env::current_dir().unwrap().join("target").join(format!("fake_proc_{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let run = |setup: &str| {
            let script = format!(
                "export MSYS=winsymlinks:sys\nP=$PWD\nproc() {{ mkdir -p $P/proc/$1/fd; \
                 echo \"$1 ($2) S $3 $1 $1 $4 $5 0 0 0 0 0 0 0 0 0 0 0 0 0 $6 0\" > $P/proc/$1/stat; \
                 [ -z \"$7\" ] || ln -s \"$7\" $P/proc/$1/cwd; ln -s /dev/pts/$1 $P/proc/$1/fd/0; }}\n\
                 tmux() {{ return 1; }}\nrm -rf $P/proc\n{setup}\n{}",
                SCRIPT.replace("$PPID", "50").replace("/proc/", "$P/proc/")
            );
            std::fs::write(base.join("run.sh"), script).unwrap();
            let out = std::process::Command::new(r"C:\Program Files\Git\usr\bin\bash.exe")
                .args(["--posix", "run.sh"])
                .env("PATH", r"C:\Program Files\Git\usr\bin")
                .current_dir(&base)
                .output()
                .unwrap();
            (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
        };
        // pid, name, parent, terminal, foreground, start time, folder.
        let shell = "proc 60 bash 50 34816 60 900 /srv/app";
        // Not ours: another connection's shell, our stats loop, a followed log.
        let others = "proc 40 bash 39 34817 40 100 /other\nproc 55 sh 50 0 -1 800 /stats\nproc 70 tail 50 34818 70 950 /log";
        let is = |setup: String, want: &str| {
            let (out, err) = run(&setup);
            assert_eq!(out, want, "{setup}\n{err}");
        };
        is(format!("{others}\n{shell}"), "/srv/app");
        // Odd names do not shift the fields.
        is(format!("{others}\nproc 60 \"a) b (c\" 50 34816 60 900 \"/srv/my app\""), "/srv/my app");
        // A shell inside the shell is in another folder.
        is(format!("proc 60 bash 50 34816 80 900 /srv/app\nproc 80 bash 60 34816 80 990 /deeper"), "/deeper");
        // Running as someone else, so its folder cannot be read.
        is(format!("proc 60 bash 50 34816 80 900 /srv/app\nproc 80 sudo 60 34816 80 990"), "/srv/app");
        // tmux: the pane's folder, for this terminal's client.
        is(
            format!("{shell}\ntmux() {{ echo \"/dev/pts/9 /nope\"; echo \"/dev/pts/60 /in/tmux pane\"; }}"),
            "/in/tmux pane",
        );
        is(others.replace("proc 70 tail 50", "proc 70 tail 51"), "");
        let _ = std::fs::remove_dir_all(&base);
    }
}
