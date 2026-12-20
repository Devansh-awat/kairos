//! A terminal window here that runs `kairos ssh` or `kairos mosh` shows a session on another machine (see
//! `kairos_core::remote`). Its local process tree ends at ssh or mosh-client, so while it is in front the machine is asked,
//! over one shared ssh connection, which programs the session runs: the login's own, or the tmux pane its tmux client
//! shows. The answer is classed like a local terminal's processes, with folders in the mounted home.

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

/// The processes a remote session shows, with folders inside the mounted home turned into folders here.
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
    // Its own shared connection, so a look costs one round trip and doesn't depend on the person's ssh config. Socket
    // paths are capped near 104 bytes and macOS's temp folder is long, so it's in /tmp, apart for each local user (%i).
    let control = "ControlPath=/tmp/kairos-%i-%C";
    let mut child = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "-o", "ControlMaster=auto", "-o", control])
        .args(["-o", "ControlPersist=600", "--", &r.ssh, "sh", "-s", "--", link])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let _ = child.stdin.take()?.write_all(PROBE.as_bytes());
    let mut out = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let _ = out.read_to_string(&mut text);
        let _ = tx.send(text);
    });
    let deadline = Instant::now() + TIMEOUT;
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

/// Claude Code and Codex as they keep their logs in each machine's mounted home, read only while it is mounted.
pub fn readers() -> Vec<Box<dyn Source>> {
    let mut out: Vec<Box<dyn Source>> = Vec::new();
    for r in remote::load() {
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
