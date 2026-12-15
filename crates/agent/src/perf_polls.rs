//! Timing runs for what kairosd polls on Linux: the process list, terminal sessions, port owners, git and window classification.
//! Ignored unless asked for; see perf.rs. These read the machine they run on, so the numbers say as much about it (how many
//! processes and open files it has) as about kairosd. Declared inside platform::linux to reach its private parts.

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kairos_core::exclude::Exclusions;

use super::procs::{tty_atime, ProcFs};
use crate::perf::{median, ms, sandbox};
use crate::platform::Foreground;

fn times<T>(n: usize, mut f: impl FnMut() -> T) -> Duration {
    median((0..n).map(|_| {
        let t = Instant::now();
        let _ = f();
        t.elapsed()
    }).collect())
}

fn process_count() -> usize {
    fs::read_dir("/proc").into_iter().flatten().flatten().filter(|e| e.file_name().to_str().is_some_and(|n| n.parse::<u32>().is_ok())).count()
}

#[test]
#[ignore]
fn perf_linux_polls() {
    let dir = sandbox("polls");
    println!("\n### kairosd Linux polls (this machine has {} processes)\n", process_count());
    println!("| poll | median ms | how often kairosd does it |");
    println!("|---|---|---|");
    let scan = times(20, ProcFs::scan);
    println!("| ProcFs::scan (reads /proc/<pid>/stat of every process) | {:.2} | every focus change, every 15 s recheck (3 s in a remote session), every 5th terminal poll |", ms(scan));
    let me = std::process::id();
    let fg = Foreground { pid: me, wclass: "kitty".into(), title: "~/project".into(), sessions: Vec::new(), window: 1 };
    let ex = Exclusions::default();
    println!("| platform::classify (scan + classify one window) | {:.2} | every focus report |", ms(times(20, || crate::platform::classify(&fg, &ex))));
    let p = ProcFs::scan();
    println!("| ttys::sessions under this process | {:.3} | terminal in front, each 5th 1 s poll |", ms(times(50, || crate::platform::ttys::sessions(&p, me))));
    println!("| ttys::sessions under pid 1 (every process on the machine is a descendant) | {:.2} | worst case of the above |", ms(times(20, || crate::platform::ttys::sessions(&p, 1))));
    println!("| tty_atime (one /dev/pts lookup) | {:.3} | every 1 s poll per terminal session |", ms(times(100, || tty_atime(0x8800))));
    let listeners: Vec<TcpListener> = (0..12).map(|_| TcpListener::bind("127.0.0.1:0").unwrap()).collect();
    let mut ports = listeners.iter().map(|l| l.local_addr().unwrap().port());
    let owner = times(10, || crate::ports::listener_pid(ports.next().unwrap()));
    println!("| ports::listener_pid (uncached: /proc/net/tcp, then every /proc/<pid>/fd) | {:.2} | each new port an editor or agent heartbeat names, then cached 5 s |", ms(owner));

    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let ok = Command::new("git").current_dir(&repo).args(args).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"]);
    for d in 0..40 {
        fs::create_dir_all(repo.join(format!("d{d}"))).unwrap();
        for f in 0..50 {
            fs::write(repo.join(format!("d{d}/f{f}.txt")), format!("file {d} {f}\n")).unwrap();
        }
    }
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "init"]);
    fs::write(repo.join("d0/f0.txt"), "changed\n").unwrap();
    let args = ["status", "--porcelain=v1", "-z"];
    let direct = times(30, || Command::new("git").current_dir(&repo).args(["--no-pager", "--no-optional-locks", "-c", "core.fsmonitor=false"]).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().unwrap());
    let wrapped = times(30, || crate::git::run_for_perf(&repo, &args));
    println!("| git status in a 2,000-file repo, std::process directly | {direct_ms:.2} | |", direct_ms = ms(direct));
    println!("| the same through kairosd's git runner (10 ms try_wait loop, reader thread) | {:.2} | each git command kairosd runs (commit checks, diff every 5 min per active repo) |", ms(wrapped));
    let head = times(30, || crate::git::run_for_perf(&repo, &["rev-parse", "HEAD"]));
    let head_direct = times(30, || Command::new("git").current_dir(&repo).args(["rev-parse", "HEAD"]).stdin(Stdio::null()).output().unwrap());
    println!("| git rev-parse HEAD: runner / direct | {:.2} / {:.2} | |", ms(head), ms(head_direct));
    let _: Option<PathBuf> = None;
    let _ = fs::remove_dir_all(&dir);
}
