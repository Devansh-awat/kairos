//! A terminal window here whose ssh or mosh-client is connected to a machine in remotes.json shows a session there
//! (see `kairos_core::remote`). Its local process tree ends at ssh or mosh-client, so while it is in front the machine is
//! asked, over one shared ssh connection and away from the focus thread, which programs the session runs: the login's
//! own, or the tmux pane its tmux client shows. The answer is classed like a local terminal's processes, with folders in
//! the copy of the home kept here (`sync`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::remote::{self, Remote};
use kairos_core::sources::wsl::{Copied, Wsl};
use kairos_core::sources::{antigravity, claude, codex, opencode, Source};

use crate::classify::{normalize, Procs, Tree};

/// The window the session's processes hang under.
pub const ROOT: u32 = 0;
// The focus tracker looks again every few seconds while a terminal is in front: each look asks the machine at most once.
const FRESH: Duration = Duration::from_secs(2);
// A machine that didn't answer (down, or a session still logging in) is asked again after this long.
const FAILED: Duration = Duration::from_secs(10);
// A window not looked at for this long is forgotten.
const FORGET: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(8);

/// A login on a machine in remotes.json, as a terminal here shows it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Session {
    pub remote: String,
    pub select: Select,
}

/// How the machine finds the login.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Select {
    /// The ssh login whose SSH_CONNECTION has this client port.
    Tcp(u16),
    /// The mosh-server on this UDP port.
    Udp(u16),
    /// The login whose terminal took keys last: ssh through a mux (ControlMaster) has no connection of its own, and a
    /// router or jump host changes the port the machine sees.
    Typed,
}

impl Select {
    fn arg(self) -> String {
        match self {
            Select::Tcp(p) => format!("tcp:{p}"),
            Select::Udp(p) => format!("udp:{p}"),
            Select::Typed => "typed".into(),
        }
    }
}

/// The session the process `name` (ssh or mosh-client) with `args` (program first) and local TCP `port` shows, when it's
/// connected to a machine in remotes.json. ssh's config says where a host name goes, so both are asked for theirs.
pub fn session(name: &str, args: &[String], port: Option<u16>) -> Option<Session> {
    let (dest, select) = match name {
        "ssh" => (args.get(1..)?.to_vec(), port.map_or(Select::Typed, Select::Tcp)),
        // mosh starts mosh-client as `mosh-client "-# <mosh's arguments> |" IP PORT`.
        "mosh-client" => match args {
            [_, hash, _, udp] => (mosh_host(hash)?, Select::Udp(udp.parse().ok()?)),
            _ => return None,
        },
        _ => return None,
    };
    let to = endpoint(&dest)?;
    let r = remote::load().into_iter().find(|r| endpoint(std::slice::from_ref(&r.ssh)).as_ref() == Some(&to))?;
    Some(Session { remote: r.name, select })
}

/// The host mosh was given, from the arguments it passes mosh-client.
fn mosh_host(hash: &str) -> Option<Vec<String>> {
    const TAKES_VALUE: &[&str] = &["-p", "--port", "--ssh", "--server", "--client", "--predict", "--family", "--bind-server", "--experimental-remote-ip"];
    let words: Vec<&str> = hash.strip_prefix("-# ")?.strip_suffix(" |")?.split_whitespace().collect();
    let mut i = 0;
    while let Some(w) = words.get(i) {
        if *w == "--" {
            return words.get(i + 1).map(|h| vec![h.to_string()]);
        }
        if w.starts_with('-') {
            i += if TAKES_VALUE.contains(w) { 2 } else { 1 };
            continue;
        }
        return Some(vec![w.to_string()]);
    }
    None
}

type Endpoint = (String, String, String);
static ENDPOINTS: Mutex<Vec<(Vec<String>, Option<Endpoint>)>> = Mutex::new(Vec::new());

/// The user, host and port ssh would connect to with `args`, from its own reading of its config (`ssh -G`, which
/// connects to nothing). Asked once for each command line.
fn endpoint(args: &[String]) -> Option<Endpoint> {
    if let Some((_, e)) = ENDPOINTS.lock().ok()?.iter().find(|(a, _)| a == args) {
        return e.clone();
    }
    let out = ssh().arg("-G").args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok();
    let text = out.filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let value = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(' ').map(str::to_lowercase));
    let e = (|| Some((value("user")?, value("hostname")?, value("port")?)))();
    let mut all = ENDPOINTS.lock().ok()?;
    if all.len() > 256 {
        all.clear();
    }
    all.push((args.to_vec(), e.clone()));
    e
}

// Runs on the machine with $1: tcp:PORT, udp:PORT or typed. Finds the login: the process an sshd or mosh-server (which
// some packages run as mosh-server.real) started, for tcp the ssh login whose SSH_CONNECTION has that client port, for udp
// the one under the mosh-server on that port, and otherwise (or when none matches) the one whose terminal was read last.
// Then prints the processes the login shows, top first: its own, or a tmux client's pane.
// ponytail: only tmux's default socket is asked; a client started with -L or -S shows its login's processes instead.
const PROBE: &str = r#"
S=$1 R=
T=$(ps -e -o pid=,ppid=,comm=)
L=$(printf '%s\n' "$T" | awk '{c[$1]=$3; p[$1]=$2} END{for (i in p) if (c[p[i]] ~ /^(sshd|mosh-server)/) print i, p[i], c[p[i]]}')
case $S in
tcp:*)
  for l in $(printf '%s\n' "$L" | awk '$3 ~ /^sshd/ {print $1}'); do
    { tr '\0' '\n' </proc/$l/environ; } 2>/dev/null | grep -q "^SSH_CONNECTION=[^ ]* ${S#tcp:} " && { R=$l; break; }
  done;;
udp:*)
  P=$(printf ':%04X' "${S#udp:}")
  I=$(awk -v p="$P" 'substr($2, length($2) - 4) == p {print $10}' /proc/net/udp /proc/net/udp6 2>/dev/null)
  for x in $(printf '%s\n' "$L" | awk '$3 ~ /^mosh-server/ {print $1 ":" $2}'); do
    for i in $I; do
      ls -l /proc/${x#*:}/fd 2>/dev/null | grep -q "socket:\[$i\]" && { R=${x%:*}; break 2; }
    done
  done;;
esac
if [ -z "$R" ]; then
  B=0
  for l in $(printf '%s\n' "$L" | awk '{print $1}'); do
    t=$(readlink /proc/$l/fd/0 2>/dev/null)
    case $t in /dev/pts/*) ;; *) continue;; esac
    a=$(stat -c %X "$t" 2>/dev/null) || continue
    [ "$a" -gt "$B" ] && { B=$a; R=$l; }
  done
fi
[ -n "$R" ] || exit 0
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

    // ssh from the machine to a third one is that machine's business.
    fn session(&self, _pid: u32) -> Option<Session> {
        None
    }
}

struct Asked {
    at: Option<Instant>,
    looked: Instant,
    shown: Option<Shown>,
    asking: bool,
}

static ASKED: Mutex<Vec<(Session, Asked)>> = Mutex::new(Vec::new());

/// What the session shows, as last heard. The machine is asked on a thread of its own, so a slow or unreachable machine
/// never holds up the focus tracker: until it first answers, the window shows nothing.
pub fn shown(s: &Session) -> Option<Shown> {
    let mut asked = ASKED.lock().ok()?;
    asked.retain(|(_, a)| a.asking || a.looked.elapsed() < FORGET);
    let i = match asked.iter().position(|(k, _)| k == s) {
        Some(i) => i,
        None => {
            asked.push((s.clone(), Asked { at: None, looked: Instant::now(), shown: None, asking: false }));
            asked.len() - 1
        }
    };
    let a = &mut asked[i].1;
    a.looked = Instant::now();
    let wait = if a.shown.is_some() { FRESH } else { FAILED };
    if !a.asking && a.at.is_none_or(|t| t.elapsed() >= wait) {
        a.asking = true;
        let s = s.clone();
        thread::spawn(move || {
            let r = remote::load().into_iter().find(|r| r.name == s.remote);
            let got = r.and_then(|r| ask(&r, s.select).and_then(|text| Shown::parse(&r, &text)));
            if let Ok(mut asked) = ASKED.lock() {
                if let Some((_, a)) = asked.iter_mut().find(|(k, _)| *k == s) {
                    *a = Asked { at: Some(Instant::now()), looked: a.looked, shown: got, asking: false };
                }
            }
        });
    }
    a.shown.clone()
}

fn ask(r: &Remote, select: Select) -> Option<String> {
    run(r, PROBE.as_bytes(), &[&select.arg()], TIMEOUT).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// ssh, with no console window on Windows.
fn ssh() -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new("ssh");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    cmd
}

/// Runs `script` with sh on the machine with `args`, and returns what it printed if it finished in time.
fn run(r: &Remote, script: &[u8], args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let mut cmd = ssh();
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "-o", "ServerAliveInterval=5"]);
    // Its own shared connection, so a look costs one round trip and doesn't depend on the person's ssh config. Socket
    // paths are capped near 104 bytes and macOS's temp folder is long, so it's in /tmp, apart for each local user (%i).
    // Windows' ssh can't share one, so each look there signs in again.
    #[cfg(unix)]
    cmd.args(["-o", "ControlMaster=auto", "-o", "ControlPath=/tmp/kairos-%i-%C", "-o", "ControlPersist=600"]);
    let mut child = cmd
        .args(["--", &r.ssh, "sh", "-s", "--"])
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
  find .gemini/antigravity .gemini/antigravity-cli .gemini/antigravity-ide -type f -path '*/brain/*/.system_generated/logs/transcript.jsonl' -mtime -2 -printf '%s\t%T@\t%p\n' 2>/dev/null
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
C=$1
for f in $DBS; do
  [ -f "$f" ] || continue
  s=$(stat -c %s "$f") m=$(stat -c %Y "$f")
  h=$(printf '%s\n' "$B" | awk -F'\t' -v f="$f" '$1 == f {print $2}')
  [ -n "$h" ] && [ "${h%% *}" = "$s" ] && [ "$m" -lt "$C" ] && continue
  i=0
  while [ $((i * 1048576)) -lt "$s" ]; do
    c=$(dd if="$f" bs=1048576 skip=$i count=1 2>/dev/null | cksum | cut -d' ' -f1)
    if [ "$c" != "$(printf '%s\n' "$h" | awk -v i=$((i + 2)) '{print $i}')" ]; then
      o=$((i * 1048576)) k=$((s - i * 1048576))
      [ "$k" -gt 1048576 ] && k=1048576
      printf 'W\t%s\t%s\t%s\n' "$o" "$k" "$f"
      { dd if="$f" bs=1048576 skip=$i count=1 2>/dev/null; head -c "$k" /dev/zero; } | head -c "$k"
    fi
    i=$((i + 1))
  done
  printf 'Z\t%s\t0\t%s\n' "$s" "$f"
done
"#;

// SQLite databases (OpenCode's and Kilo's) are written in place, not added to, so they come over in blocks of this size:
// with B holding the size and each block's cksum of the copy's, the machine sends "W<tab>at<tab>count<tab>path" and the
// blocks that differ, then "Z<tab>size<tab>0<tab>path". It looks only at a database or log that changed since $1.
const BLOCK: usize = 1 << 20;
const DBS: [&str; 4] = [
    ".local/share/opencode/opencode.db",
    ".local/share/opencode/opencode.db-wal",
    ".local/share/kilo/kilo.db",
    ".local/share/kilo/kilo.db-wal",
];

/// POSIX cksum: what `cksum` prints first.
fn cksum(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        std::array::from_fn(|i| (0..8).fold((i as u32) << 24, |c, _| if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 }))
    });
    let step = |c: u32, b: u8| (c << 8) ^ table[((c >> 24) as u8 ^ b) as usize];
    let mut crc = data.iter().fold(0, |c, &b| step(c, b));
    let mut len = data.len();
    while len > 0 {
        crc = step(crc, len as u8);
        len >>= 8;
    }
    !crc
}

type Sums = Vec<(PathBuf, u64, std::time::SystemTime, String)>;
static SUMS: Mutex<Sums> = Mutex::new(Vec::new());

/// "path<tab>size cksum cksum..." for each database in the copy, worked out again only when the copy changed it.
fn block_sums(root: &std::path::Path) -> String {
    let mut out = String::new();
    let Ok(mut sums) = SUMS.lock() else { return out };
    for rel in DBS {
        let path = root.join(rel);
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        let (len, at) = (meta.len(), meta.modified().unwrap_or(std::time::UNIX_EPOCH));
        let known = sums.iter().find(|(p, l, t, _)| *p == path && *l == len && *t == at).map(|s| s.3.clone());
        let line = match known {
            Some(line) => line,
            None => {
                let Ok(bytes) = std::fs::read(&path) else { continue };
                let line = std::iter::once(len.to_string()).chain(bytes.chunks(BLOCK).map(|b| cksum(b).to_string())).collect::<Vec<_>>().join(" ");
                sums.retain(|(p, ..)| *p != path);
                sums.push((path, len, at, line.clone()));
                line
            }
        };
        out.push_str(&format!("{rel}\t{line}\n"));
    }
    out
}

/// Brings the copy of the machine's agent logs and repo configs at `r.mount` up to date, and says whether it could.
/// A copy, not a network mount: a mount that stops answering hangs whatever reads it, and macOS puts up a dialog.
fn sync(r: &Remote) -> bool {
    let _ = std::fs::create_dir_all(&r.mount);
    let stamp = r.mount.join(".kairos-copied");
    let since = std::fs::metadata(&stamp).and_then(|m| m.modified()).unwrap_or_else(|_| std::time::SystemTime::now());
    let since = since.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    prune(&r.mount, &r.mount);
    let input = sync_script(&r.mount);
    let Some(out) = run(r, &input, &[&since.to_string()], SYNC_TIMEOUT) else { return false };
    let started = std::time::SystemTime::now();
    if apply(&r.mount, &out).is_err() {
        return false;
    }
    let _ = std::fs::File::create(&stamp).and_then(|f| f.set_modified(started));
    true
}

/// `SYNC` after what the copy at `root` has. In the script itself: some shells read stdin ahead, so nothing may follow
/// the script there.
fn sync_script(root: &std::path::Path) -> Vec<u8> {
    let mut have = Vec::new();
    list(root, root, &mut have);
    let mut input = b"K=$(cat <<'KAIROS_LIST'\n".to_vec();
    for (rel, size) in &have {
        input.extend_from_slice(format!("{size}\t{rel}\n").as_bytes());
    }
    input.extend_from_slice(b"KAIROS_LIST\n)\n");
    input.extend_from_slice(format!("DBS='{}'\nB=$(cat <<'KAIROS_SUMS'\n{}KAIROS_SUMS\n)\n", DBS.join(" "), block_sums(root)).as_bytes());
    input.extend_from_slice(SYNC.as_bytes());
    input
}

const SYNC_TIMEOUT: Duration = Duration::from_secs(60);
const SYNC_EVERY: Duration = Duration::from_secs(3);

// A log the copy hasn't written for this long is emptied, and no longer listed once that too is this old: the machine
// lists only logs written in the last two days, and one written again comes whole and is read on from where it was.
const KEEP: Duration = Duration::from_secs(3 * 86400);

/// Files the machine sends whole or in blocks whenever they change, kept however old.
fn is_config(path: &std::path::Path) -> bool {
    path.ends_with(".git/config") || DBS.iter().any(|d| path.ends_with(d))
}

fn older_than_keep(t: std::io::Result<std::time::SystemTime>) -> bool {
    t.is_ok_and(|t| t.elapsed().is_ok_and(|e| e > KEEP))
}

/// Puts a log the copy hasn't written for `KEEP` in place of one of its size with nothing in it, which takes no room on
/// most disks: the log readers keep their place in it, so it isn't read again.
fn prune(root: &std::path::Path, dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let (path, Ok(meta)) = (e.path(), e.metadata()) else { continue };
        if meta.is_dir() {
            prune(root, &path);
        } else if e.file_name() != ".kairos-copied" && !is_config(&path) && !emptied(&meta) && older_than_keep(meta.modified()) {
            let _ = put(&path, |f| f.set_len(meta.len()), true);
        }
    }
}

/// When the copy last wrote the file or set its time, which an emptied file's own time doesn't say: the inode's change
/// time (setting the time moves macOS's creation time back too), or on Windows its creation, as it's always written whole
/// there.
fn last_touched(meta: &std::fs::Metadata) -> std::io::Result<std::time::SystemTime> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let secs = u64::try_from(meta.ctime()).map_err(|_| std::io::Error::other("ctime before 1970"))?;
        Ok(std::time::UNIX_EPOCH + Duration::from_secs(secs))
    }
    #[cfg(windows)]
    meta.created()
}

fn emptied(meta: &std::fs::Metadata) -> bool {
    meta.modified().is_ok_and(|t| t < std::time::UNIX_EPOCH + Duration::from_secs(10))
}

/// Writes `path` whole through a file beside it, so a reader never sees it shorter than it was. `old` marks it as
/// written long ago, which the log readers take as read to its end.
fn put(path: &std::path::Path, fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>, old: bool) -> std::io::Result<()> {
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let mut file = std::fs::File::create(&part)?;
    fill(&mut file)?;
    if old {
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))?;
    }
    drop(file);
    std::fs::rename(&part, path)
}

/// Every file under `dir` the machine may still have news of, as its path from `root` and its size.
fn list(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let (path, Ok(meta)) = (e.path(), e.metadata()) else { continue };
        if meta.is_dir() {
            list(root, &path, out);
            continue;
        }
        let quiet = older_than_keep(meta.modified()) && older_than_keep(last_touched(&meta));
        if quiet && !is_config(&path) {
            continue;
        }
        if let (Ok(rel), true) = (path.strip_prefix(root), e.file_name() != ".kairos-copied") {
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
                let size = size.parse().map_err(|_| bad())?;
                put(&path, |f| f.set_len(size), true)?;
            }
            ["D", from, count, _] => {
                let (from, count): (u64, usize) = (from.parse().map_err(|_| bad())?, count.parse().map_err(|_| bad())?);
                let bytes = out.get(..count).ok_or_else(bad)?;
                out = &out[count..];
                if from == 0 && path.exists() {
                    put(&path, |f| f.write_all(bytes), false)?;
                    continue;
                }
                let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path)?;
                file.set_len(from)?;
                file.seek(SeekFrom::Start(from))?;
                file.write_all(bytes)?;
            }
            ["W", at, count, _] => {
                let (at, count): (u64, usize) = (at.parse().map_err(|_| bad())?, count.parse().map_err(|_| bad())?);
                let bytes = out.get(..count).ok_or_else(bad)?;
                out = &out[count..];
                let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path)?;
                file.seek(SeekFrom::Start(at))?;
                file.write_all(bytes)?;
            }
            ["Z", size, _, _] => std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path)?.set_len(size.parse().map_err(|_| bad())?)?,
            _ => return Err(bad()),
        }
    }
    Ok(())
}

/// Claude Code, Codex and Antigravity as they keep their logs on each machine, read from the copy kept here (see `sync`).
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
        let gemini = at(&[".gemini"]);
        let agy = ["antigravity", "antigravity-cli", "antigravity-ide"].iter().map(|d| gemini.join(d)).collect();
        out.push(Box::new(Wsl::remote(&r, gemini, Box::new(antigravity::Antigravity::new(agy)))));
        // The copy is written while it's read, so the databases are read from a copy of it made once it sits still.
        let read = r.mount.with_file_name(format!("{}.read", r.name));
        let db = |rel: &str, inner: Box<dyn Source>| -> Box<dyn Source> {
            Box::new(Wsl::remote(&r, r.mount.join(".local/share"), Box::new(Copied::new(r.mount.join(rel), read.join(file_name(rel)), inner))))
        };
        out.push(db(DBS[0], Box::new(opencode::OpenCode::new(read.join("opencode.db")))));
        out.push(db(DBS[2], Box::new(opencode::OpenCode::named("kilo_cli", "kilo", read.join("kilo.db")))));
    }
    out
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

        let stale = std::time::SystemTime::now() - KEEP - Duration::from_secs(60);
        std::fs::File::options().write(true).open(root.join(log)).unwrap().set_modified(stale).unwrap();
        prune(&root, &root);
        assert_eq!(std::fs::read(root.join(log)).unwrap(), [0; 6], "emptied, its size kept");
        assert!(emptied(&std::fs::metadata(root.join(log)).unwrap()));
        apply(&root, format!("D\t0\t7\t{log}\nab\nxy\nz").as_bytes()).unwrap();
        assert_eq!(std::fs::read(root.join(log)).unwrap(), b"ab\nxy\nz", "written again, it comes whole");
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
        let agy = ".gemini/antigravity-cli/brain/c1/.system_generated/logs/transcript.jsonl";
        std::fs::create_dir_all(home.join(agy).parent().unwrap()).unwrap();
        let sync = |since: u64| {
            let script = sync_script(&copy);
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
        std::fs::write(home.join(agy), "{}\n").unwrap();
        sync(0);
        assert_eq!(std::fs::read(copy.join(agy)).unwrap(), b"{}\n", "Antigravity's transcripts come too");

        let db = DBS[0];
        std::fs::create_dir_all(home.join(db).parent().unwrap()).unwrap();
        let mut bytes: Vec<u8> = (0..BLOCK * 5 / 2).map(|i| (i % 251) as u8).collect();
        std::fs::write(home.join(db), &bytes).unwrap();
        sync(0);
        assert_eq!(std::fs::read(copy.join(db)).unwrap(), bytes, "a database comes whole the first time");
        bytes[BLOCK + 7] ^= 1;
        bytes.truncate(BLOCK * 2 + 10);
        std::fs::write(home.join(db), &bytes).unwrap();
        let sent = sync(0);
        assert_eq!(std::fs::read(copy.join(db)).unwrap(), bytes, "then the blocks that changed, and its new size");
        assert!(sent.len() < BLOCK + 1000, "one block, not the whole of it: {}", sent.len());
        assert!(sync(later).is_empty(), "unchanged since the last copy, not looked at");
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
    fn cksum_is_posix_cksum() {
        assert_eq!(cksum(b"hello"), 3287646509);
        assert_eq!(cksum(b""), 4294967295);
    }

    #[test]
    fn mosh_client_names_the_host_mosh_was_given() {
        assert_eq!(mosh_host("-# oracle |"), Some(vec!["oracle".into()]));
        assert_eq!(mosh_host("-# --ssh=ssh -p 2222 -p 60001 ada@box --no-init |"), Some(vec!["ada@box".into()]));
        assert_eq!(mosh_host("-# --predict always -- box tmux a |"), Some(vec!["box".into()]));
        assert_eq!(mosh_host("oracle"), None);
    }

    #[test]
    fn only_ssh_and_mosh_client_show_a_session() {
        assert_eq!(session("bash", &["bash".into()], Some(22)), None);
        assert_eq!(session("mosh-client", &["mosh-client".into(), "x".into()], None), None);
    }

    // Logins on this machine stand in for the server's: the probe looks for one that sshd started.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_probe_answers_nothing_for_a_port_no_login_has() {
        let mut sh = Command::new("sh");
        sh.args(["-s", "--", "udp:1"]).stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = sh.spawn().unwrap();
        child.stdin.take().unwrap().write_all(PROBE.replace("if [ -z \"$R\" ]; then", "if false; then").as_bytes()).unwrap();
        assert!(child.wait_with_output().unwrap().stdout.is_empty());
    }
}
