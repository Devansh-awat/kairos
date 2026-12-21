//! A terminal window here that runs `kairos ssh` or `kairos mosh` shows a session on another machine (see
//! `kairos_core::remote`). Its local process tree ends at ssh or mosh-client, so while it is in front the machine is asked,
//! over one shared ssh connection, which programs the session runs: the login's own, or the tmux pane its tmux client
//! shows. The answer is classed like a local terminal's processes, with folders in the copy of the home kept here (`sync`).

// Remote sessions are unix-only: on Windows nothing calls in here.
#![cfg_attr(windows, allow(dead_code))]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::remote::{self, is_link, Remote};
use kairos_core::sources::wsl::Wsl;
use kairos_core::sources::{claude, codex, Source};

use crate::classify::{normalize, Procs, Tree};

/// The window the session's processes hang under.
pub const ROOT: u32 = 0;
// The focus tracker looks again every few seconds while a terminal is in front: each look asks the machine once.
const FRESH: Duration = Duration::from_secs(2);
// A machine that didn't answer (down, or a session still logging in) is asked again after this long.
const FAILED: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(8);

// Runs on the machine with the link as $1. Finds the login the link names: the topmost process with it below sshd or
// mosh-server (which some packages run as mosh-server.real). A tmux server started from the login has it too, but hangs
// under init, so its panes don't count. Then prints the processes the login shows, top first.
// ponytail: only tmux's default socket is asked; a client started with -L or -S shows its login's processes instead.
const PROBE: &str = r#"
L=$1 R=
H=" $(grep -lzx "KAIROS_LINK=$L" /proc/[0-9]*/environ 2>/dev/null | tr -dc '0-9\n' | tr '\n' ' ') "
for p in $H; do
  q=$p
  while q=$(sed 's/.*) [A-Z] \([0-9]*\).*/\1/' /proc/$q/stat 2>/dev/null) && [ "${q:-0}" -gt 1 ]; do
    case $(cat /proc/$q/comm) in sshd*|mosh-server*) R=$p; break 2;; esac
    case " $H " in *" $q "*) continue 2;; esac
  done
done
[ -n "$R" ] || exit 0
T=$(ps -e -o pid=,ppid=)
under() { printf '%s\n' "$T" | awk -v r="$1" '{k[$2]=k[$2]" "$1} END{q=r; o=r; while(q!=""){n=split(q,a," "); q=""; for(i=1;i<=n;i++){m=split(k[a[i]],c," "); for(j=1;j<=m;j++){o=o" "c[j]; q=q" "c[j]}}} print o}'; }
S=$(under "$R")
C=$(tmux list-clients -F '#{client_pid} #{pane_pid}' 2>/dev/null)
for c in $(printf '%s\n' "$C" | awk '{print $1":"$2}'); do
  case " $S " in *" ${c%:*} "*) S=$(under "${c#*:}"); break;; esac
done
for p in $S; do
  set -- $(sed 's/.*) //' /proc/$p/stat 2>/dev/null) || continue
  [ -n "$2" ] || continue
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$p" "$2" "$(cat /proc/$p/comm)" "$(readlink /proc/$p/exe)" "$(readlink /proc/$p/cwd)" "$(tr '\0' '\037' </proc/$p/cmdline)"
done
"#;

/// The processes a remote session shows, with folders inside the home turned into folders in the copy here.
#[derive(Clone, Default)]
pub struct Shown {
    tree: Tree,
    procs: HashMap<u32, Proc>,
}

#[derive(Clone)]
struct Proc {
    comm: String,
    exe: Option<PathBuf>,
    cwd: Option<PathBuf>,
    args: Vec<String>,
}

impl Shown {
    /// What `PROBE` printed, or None when it found no session.
    fn parse(r: &Remote, text: &str) -> Option<Shown> {
        let mut s = Shown::default();
        for (i, line) in text.lines().enumerate() {
            let f: Vec<&str> = line.split('\t').collect();
            let [pid, ppid, comm, exe, cwd, args] = f[..] else { continue };
            let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else { continue };
            let there = |p: &str| (!p.is_empty()).then(|| r.local(p)).flatten();
            s.tree.insert(pid, if i == 0 { ROOT } else { ppid });
            let args = args.split('\x1f').filter(|a| !a.is_empty()).map(String::from).collect();
            let exe = there(exe).or_else(|| (!exe.is_empty()).then(|| PathBuf::from(exe)));
            s.procs.insert(pid, Proc { comm: comm.to_string(), exe, cwd: there(cwd), args });
        }
        (!s.procs.is_empty()).then_some(s)
    }
}

impl Procs for Shown {
    const TITLE_HINTS: bool = false;

    fn tree(&self) -> &Tree {
        &self.tree
    }

    fn name(&self, pid: u32) -> String {
        let p = self.procs.get(&pid);
        p.and_then(|p| p.exe.as_deref()?.file_name().map(|n| normalize(&n.to_string_lossy()))).unwrap_or_default()
    }

    fn comm(&self, pid: u32) -> String {
        self.procs.get(&pid).map(|p| normalize(&p.comm)).unwrap_or_default()
    }

    fn exe(&self, pid: u32) -> Option<PathBuf> {
        self.procs.get(&pid)?.exe.clone()
    }

    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        self.procs.get(&pid)?.cwd.clone()
    }

    fn cmdline(&self, pid: u32) -> Vec<String> {
        self.procs.get(&pid).map(|p| p.args.clone()).unwrap_or_default()
    }
}

type Seen = Vec<(String, Instant, Option<Shown>)>;
static SEEN: Mutex<Seen> = Mutex::new(Vec::new());

/// What the session `link` shows, asking the machines in remotes.json in turn.
pub fn shown(link: &str) -> Option<Shown> {
    if !is_link(link) {
        return None;
    }
    {
        let mut seen = SEEN.lock().ok()?;
        seen.retain(|(_, at, _)| at.elapsed() < FAILED);
        if let Some((_, at, s)) = seen.iter().find(|(l, ..)| l == link) {
            if s.is_none() || at.elapsed() < FRESH {
                return s.clone();
            }
        }
    }
    let got = remote::load().iter().find_map(|r| ask(r, link).and_then(|text| Shown::parse(r, &text)));
    let mut seen = SEEN.lock().ok()?;
    seen.retain(|(l, ..)| l != link);
    seen.push((link.to_string(), Instant::now(), got.clone()));
    got
}

fn ask(r: &Remote, link: &str) -> Option<String> {
    run(r, PROBE.as_bytes(), &[link], TIMEOUT).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Runs `script` with sh on the machine with `args`, and returns what it printed if it finished in time.
fn run(r: &Remote, script: &[u8], args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    // Its own shared connection, so a look costs one round trip and doesn't depend on the person's ssh config. Socket
    // paths are capped near 104 bytes and macOS's temp folder is long, so it's in /tmp, apart for each local user (%i).
    let control = "ControlPath=/tmp/kairos-%i-%C";
    let mut child = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "-o", "ServerAliveInterval=5", "-o", "ControlMaster=auto", "-o", control])
        .args(["-o", "ControlPersist=600", "--", &r.ssh, "sh", "-s", "--"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let script = script.to_vec();
    thread::spawn(move || stdin.write_all(&script));
    let mut out = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()
}

// Runs on the machine with $1, the time of the last copy, after "K=" and the size and path of each file the copy here has,
// one a line. Prints, for each agent log written in the last two days and each repo's .git/config near the home, what the
// copy is missing: "D<tab>from<tab>count<tab>path" and that many bytes from that offset, or, for a log the copy hasn't
// seen that last changed before $1, "P<tab>size<tab>0<tab>path" and no bytes: what it had then was already counted (by
// this computer, or by Kairos on the machine). A .git/config is small and written over, not added to: it comes whole
// whenever the copy lacks it or it changed.
const SYNC: &str = r#"
cd || exit 1
{ find .claude/projects .codex/sessions -type f -name '*.jsonl' -mtime -2 -printf '%s\t%T@\t%p\n' 2>/dev/null
  find . -maxdepth 4 \( -name node_modules -o \( -name '.?*' ! -name .git \) \) -prune -o -path '*/.git/*' ! -name config -prune -o -path '*/.git/config' -type f -printf '%s\t%T@\t%P\n' 2>/dev/null
} | awk -F'\t' -v C="$1" -v K="$K" '
BEGIN { n = split(K, L, "\n"); for (i = 1; i <= n; i++) { t = index(L[i], "\t"); if (t) h[substr(L[i], t + 1)] = substr(L[i], 1, t - 1) + 0 } }
{ f = $3; s = $1 + 0
  if (f ~ /(^|\/)\.git\/config$/) { if (!(f in h) || h[f] != s || $2 + 0 >= C) print "D\t0\t" s "\t" f; next }
  if (!(f in h)) { if ($2 + 0 < C) { print "P\t" s "\t0\t" f; next }; o = 0 } else o = h[f]
  if (o > s) o = 0
  if (o == s) next
  m = s - o; if (m > 4194304) m = 4194304
  print "D\t" o "\t" m "\t" f }' |
while IFS='	' read -r t a b f; do
  printf '%s\t%s\t%s\t%s\n' "$t" "$a" "$b" "$f"
  if [ "$t" = D ]; then tail -c +$((a + 1)) "$f" | head -c "$b"; fi
done
"#;

/// Brings the copy of the machine's agent logs and repo configs at `r.mount` up to date, and says whether it could.
/// A copy, not a network mount: a mount that stops answering hangs whatever reads it, and macOS puts up a dialog.
fn sync(r: &Remote) -> bool {
    let _ = std::fs::create_dir_all(&r.mount);
    let stamp = r.mount.join(".kairos-copied");
    let since = std::fs::metadata(&stamp).and_then(|m| m.modified()).unwrap_or_else(|_| std::time::SystemTime::now());
    let since = since.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut have = Vec::new();
    list(&r.mount, &r.mount, &mut have);
    // In the script itself: some shells read stdin ahead, so nothing may follow the script there.
    let mut input = b"K=$(cat <<'KAIROS_LIST'\n".to_vec();
    for (rel, size) in &have {
        input.extend_from_slice(format!("{size}\t{rel}\n").as_bytes());
    }
    input.extend_from_slice(b"KAIROS_LIST\n)\n");
    input.extend_from_slice(SYNC.as_bytes());
    let Some(out) = run(r, &input, &[&since.to_string()], SYNC_TIMEOUT) else { return false };
    let started = std::time::SystemTime::now();
    if apply(&r.mount, &out).is_err() {
        return false;
    }
    let _ = std::fs::File::create(&stamp).and_then(|f| f.set_modified(started));
    true
}

const SYNC_TIMEOUT: Duration = Duration::from_secs(60);
const SYNC_EVERY: Duration = Duration::from_secs(3);

/// Every file under `dir`, as its path from `root` and its size.
fn list(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let (path, Ok(meta)) = (e.path(), e.metadata()) else { continue };
        if meta.is_dir() {
            list(root, &path, out);
        } else if let (Ok(rel), true) = (path.strip_prefix(root), e.file_name() != ".kairos-copied") {
            // The server's paths: `/` between parts, whatever this machine uses.
            let rel: Vec<_> = rel.iter().map(|c| c.to_string_lossy()).collect();
            out.push((rel.join("/"), meta.len()));
        }
    }
}

/// Writes what `SYNC` printed into the copy at `root`.
fn apply(root: &std::path::Path, mut out: &[u8]) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind, Seek, SeekFrom};
    let bad = || Error::new(ErrorKind::InvalidData, "bad copy");
    while !out.is_empty() {
        let end = out.iter().position(|&b| b == b'\n').ok_or_else(bad)?;
        let line = std::str::from_utf8(&out[..end]).map_err(|_| bad())?;
        out = &out[end + 1..];
        let f: Vec<&str> = line.splitn(4, '\t').collect();
        let rel = f.last().copied().unwrap_or_default();
        // Paths come from find in the home; nothing may lead out of the copy, read the way this machine reads paths
        // (`..\` and drive letters on Windows too).
        if rel.is_empty() || !std::path::Path::new(rel).components().all(|c| matches!(c, std::path::Component::Normal(_))) {
            return Err(bad());
        }
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().ok_or_else(bad)?)?;
        match f[..] {
            ["P", size, _, _] => {
                let file = std::fs::File::create(&path)?;
                file.set_len(size.parse().map_err(|_| bad())?)?;
                // Old, so the log readers take it as read up to its end.
                file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))?;
            }
            ["D", from, count, _] => {
                let (from, count): (u64, usize) = (from.parse().map_err(|_| bad())?, count.parse().map_err(|_| bad())?);
                let bytes = out.get(..count).ok_or_else(bad)?;
                out = &out[count..];
                let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path)?;
                file.set_len(from)?;
                file.seek(SeekFrom::Start(from))?;
                file.write_all(bytes)?;
            }
            _ => return Err(bad()),
        }
    }
    Ok(())
}

/// Claude Code and Codex as they keep their logs on each machine, read from the copy kept here (see `sync`).
pub fn readers() -> Vec<Box<dyn Source>> {
    let mut out: Vec<Box<dyn Source>> = Vec::new();
    for r in remote::load() {
        let copy = r.clone();
        thread::spawn(move || loop {
            sync(&copy);
            thread::sleep(SYNC_EVERY);
        });
        let at = |p: &[&str]| p.iter().fold(r.mount.clone(), |d, c| d.join(c));
        let (claude, codex) = (at(&[".claude"]), at(&[".codex"]));
        let projects = claude.join("projects");
        out.push(Box::new(Wsl::remote(&r, claude.clone(), Box::new(claude::Claude::without_t3(vec![projects])))));
        out.push(Box::new(Wsl::remote(&r, codex.clone(), Box::new(codex::Codex::new(vec![codex.join("sessions")])))));
    }
    out
}

/// The link of a process started by `kairos ssh` or `kairos mosh`, read from its environment.
pub fn link_in_env(env: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Option<String> {
    let key = format!("{}=", remote::LINK);
    env.into_iter().find_map(|e| {
        let v = e.as_ref().strip_prefix(key.as_bytes())?;
        std::str::from_utf8(v).ok().filter(|v| is_link(v)).map(String::from)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_takes_new_bytes_old_sizes_and_nothing_outside_it() {
        let root = std::env::temp_dir().join(format!("kairos-remote-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let log = ".claude/projects/p/s.jsonl";
        apply(&root, format!("D\t0\t4\t{log}\nab\n\nP\t100\t0\told.jsonl\n").as_bytes()).unwrap();
        assert_eq!(std::fs::read(root.join(log)).unwrap(), b"ab\n\n");
        let old = std::fs::metadata(root.join("old.jsonl")).unwrap();
        assert_eq!(old.len(), 100);
        assert!(old.modified().unwrap() < std::time::UNIX_EPOCH + Duration::from_secs(10), "taken as already read");
        apply(&root, format!("D\t3\t3\t{log}\nxy\n").as_bytes()).unwrap();
        assert_eq!(std::fs::read(root.join(log)).unwrap(), b"ab\nxy\n", "written from the offset it was sent from");
        let mut have = Vec::new();
        list(&root, &root, &mut have);
        have.sort();
        assert_eq!(have, [(log.to_string(), 6), ("old.jsonl".to_string(), 100)]);
        assert!(apply(&root, b"D\t0\t1\t../x\nz").is_err());
        assert!(apply(&root, b"D\t0\t1\t/x\nz").is_err());
        assert!(apply(&root, b"D\t0\t1\ta/./../../x\nz").is_err());
        assert!(apply(&root, b"D\t0\t9\ta\nshort").is_err(), "a cut-off answer isn't taken");
        let _ = std::fs::remove_dir_all(&root);
    }
    // The script needs GNU find, as on the Linux machines it runs on.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_first_copy_skips_old_logs_but_brings_repo_configs_whole() {
        let base = std::env::temp_dir().join(format!("kairos-remote-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (home, copy) = (base.join("home"), base.join("copy"));
        let config = "[remote \"origin\"]\n\turl = https://github.com/o/app\n";
        std::fs::create_dir_all(home.join("app/.git")).unwrap();
        std::fs::write(home.join("app/.git/config"), config).unwrap();
        std::fs::create_dir_all(home.join(".claude/projects/p")).unwrap();
        std::fs::write(home.join(".claude/projects/p/s.jsonl"), "old\n").unwrap();
        let sync = |since: u64| {
            let mut have = Vec::new();
            list(&copy, &copy, &mut have);
            let mut script = b"K=$(cat <<'KAIROS_LIST'\n".to_vec();
            have.iter().for_each(|(rel, size)| script.extend_from_slice(format!("{size}\t{rel}\n").as_bytes()));
            script.extend_from_slice(b"KAIROS_LIST\n)\n");
            script.extend_from_slice(SYNC.as_bytes());
            let mut sh = Command::new("sh");
            sh.args(["-s", "--", &since.to_string()]).env("HOME", &home);
            let mut child = sh.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            child.stdin.take().unwrap().write_all(&script).unwrap();
            let out = child.wait_with_output().unwrap().stdout;
            apply(&copy, &out).unwrap();
            out
        };
        let later = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 60;
        sync(later);
        assert_eq!(std::fs::read_to_string(copy.join("app/.git/config")).unwrap(), config, "a project name on the first copy");
        assert_eq!(std::fs::read(copy.join(".claude/projects/p/s.jsonl")).unwrap(), b"\0\0\0\0", "an old log is only its size");
        assert!(sync(later).is_empty(), "nothing new, nothing sent");
        let renamed = config.replace("o/app", "o/new");
        std::fs::write(home.join("app/.git/config"), &renamed).unwrap();
        sync(0);
        assert_eq!(std::fs::read_to_string(copy.join("app/.git/config")).unwrap(), renamed, "written over, sent whole");
        let _ = std::fs::remove_dir_all(&base);
    }

    use crate::classify::classify_terminal_for_test;
    use kairos_core::event::Class;

    fn oracle() -> Remote {
        Remote { name: "box".into(), ssh: "box".into(), home: "/home/opc".into(), mount: PathBuf::from("/m/box") }
    }

    // What PROBE prints for a tmux pane running Claude Code in a repo under home.
    const PANE: &str = "2887779\t65879\tbash\t/usr/bin/bash\t/home/opc/app\tbash\n\
                        2887800\t2887779\tclaude\t/home/opc/.local/share/claude/versions/2.1.353\t/home/opc/app\tclaude\x1f--resume\n";

    #[test]
    fn the_answer_hangs_under_the_window_with_folders_in_the_mount() {
        let s = Shown::parse(&oracle(), PANE).unwrap();
        assert_eq!(s.tree.descendants(ROOT), vec![(2887779, 1), (2887800, 2)]);
        assert_eq!(s.comm(2887800), "claude");
        assert_eq!(s.name(2887800), "2.1.353", "the name comes from the executable, as on Linux");
        assert_eq!(s.cwd(2887800), Some(PathBuf::from("/m/box/app")));
        assert_eq!(s.cmdline(2887800), vec!["claude", "--resume"]);
        assert_eq!(s.exe(2887779), Some(PathBuf::from("/usr/bin/bash")), "outside home stays as it is");
        assert!(Shown::parse(&oracle(), "").is_none(), "no session with that link");
    }

    #[test]
    fn a_pane_running_claude_is_an_agent_terminal_and_a_bare_shell_is_not() {
        let s = Shown::parse(&oracle(), PANE).unwrap();
        assert_eq!(classify_terminal_for_test(&s, ROOT).0, Class::AgentTerminal);
        let shell = Shown::parse(&oracle(), "5\t4\tbash\t/usr/bin/bash\t/srv\tbash\n").unwrap();
        assert_eq!(classify_terminal_for_test(&shell, ROOT).0, Class::Other);
    }

    #[test]
    fn links_come_from_the_environment_and_must_look_like_one() {
        let good = "0123456789abcdef01234567";
        assert_eq!(link_in_env([format!("KAIROS_LINK={good}"), "HOME=/x".into()]), Some(good.into()));
        assert_eq!(link_in_env(["KAIROS_LINK=$(reboot)"]), None);
        assert_eq!(link_in_env(["HOME=/x"]), None);
    }
}
