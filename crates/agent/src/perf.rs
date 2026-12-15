//! Timing runs for kairosd's hot paths on made-up logs and events. Ignored unless asked for; run on the build box:
//!   kbox cargo test --release -p kairos-agent perf_ -- --ignored --nocapture --test-threads=1
//! Prints markdown rows. HOME, the data folder and the socket all point into a temp folder, so nothing of a real install is read
//! or written. kairosd's own lines go to stderr, so send that to a file or /dev/null (`2>/dev/null`).

#![allow(dead_code)]

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::event::{Event, GENESIS};
use kairos_core::exclude::Exclusions;
use kairos_core::sources::{self, Found, Source};

use crate::log::Log;
use crate::logs::{event_of, Lookups};
use crate::platform::Backends;
use crate::recorder::Recorder;
use crate::status;
use crate::watch::Watch;
use crate::Msg;

#[path = "../../core/benches/synth.rs"]
pub(crate) mod synth;

pub(crate) fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

pub(crate) fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

/// A folder under the temp dir that HOME and the XDG folders point into, so default roots land there.
pub(crate) fn sandbox(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kairos-perf-agent-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    std::env::set_var("HOME", &dir);
    std::env::set_var("XDG_CONFIG_HOME", dir.join(".config"));
    std::env::set_var("XDG_DATA_HOME", dir.join(".local/share"));
    std::env::set_var("KAIROS_DIR", dir.join("kairos-data"));
    std::env::set_var("KAIROS_SOCK", dir.join("kairos.sock"));
    dir
}

fn proc_kb(field: &str) -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with(field)).and_then(|l| l.split_whitespace().nth(1).and_then(|n| n.parse().ok())))
        .unwrap_or(0)
}

pub(crate) fn rss_mb() -> f64 {
    proc_kb("VmRSS:") as f64 / 1024.0
}

pub(crate) fn peak_rss_mb() -> f64 {
    proc_kb("VmHWM:") as f64 / 1024.0
}

pub(crate) fn cpu_secs() -> f64 {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: a plain getrusage call on a zeroed struct this function owns.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(u.ru_utime) + tv(u.ru_stime)
}

fn today_file(dir: &Path) -> PathBuf {
    dir.join(format!("events-{}.jsonl", chrono::Local::now().format("%Y-%m-%d")))
}

/// A sealed log for today of `n` events, as an earlier run of kairosd left it.
fn write_today(dir: &Path, n: usize) -> usize {
    fs::create_dir_all(dir).unwrap();
    let mut events = synth::synth(n, 5, 5);
    let mut prev = GENESIS.to_string();
    let mut w = BufWriter::new(File::create(today_file(dir)).unwrap());
    let mut bytes = 0;
    for e in &mut events {
        e.seal(&prev);
        prev = e.hash.clone();
        let line = serde_json::to_string(e).unwrap();
        bytes += line.len() + 1;
        writeln!(w, "{line}").unwrap();
    }
    bytes
}

/// What the recorder thread does: `Log::append` alone, then the whole recorder behind its channel, with a day's log already
/// there so `Today` and the hash lookup have something to read at start.
#[test]
#[ignore]
fn perf_recorder() {
    println!("\n### kairosd recorder (release build)\n");
    println!("| events | step | time ms | µs/event | notes |");
    println!("|---|---|---|---|---|");
    for n in [10_000usize, 100_000] {
        let dir = sandbox(&format!("log-{n}"));
        let events = synth::synth(n, 5, 3);
        let mut log = Log::open(&dir.join("direct")).unwrap();
        let t = Instant::now();
        for e in events.iter().cloned() {
            log.append(e).unwrap();
        }
        let took = t.elapsed();
        println!("| {} | Log::append (seal, serialize, write; no fsync) | {:.0} | {:.2} | |", events.len(), ms(took), took.as_secs_f64() * 1e6 / events.len() as f64);
        drop(log);
        let _ = fs::remove_dir_all(&dir);
    }
    for (preload, feed) in [(0usize, 20_000usize), (10_000, 20_000), (100_000, 20_000), (300_000, 20_000)] {
        let dir = sandbox(&format!("rec-{preload}"));
        let data = dir.join("kairos-data");
        let bytes = if preload > 0 { write_today(&data, preload) } else { 0 };
        let t = Instant::now();
        let recorder = Recorder::open(&data, status::shared(), false).unwrap();
        let open = t.elapsed();
        println!("| {preload} preloaded ({:.1} MB) | Recorder::open (Today::load + last hash) | {:.1} | | RSS {:.0} MB after |", bytes as f64 / 1e6, ms(open), rss_mb());
        let events = synth::synth(feed, 5, 9);
        let (tx, rx) = mpsc::channel::<Msg>();
        let cpu = cpu_secs();
        let handle = thread::spawn(move || recorder.run(Backends::NONE, rx));
        let t = Instant::now();
        for e in events.iter().cloned() {
            tx.send(Msg::Event(e)).unwrap();
        }
        drop(tx);
        handle.join().unwrap().unwrap();
        let took = t.elapsed();
        println!(
            "| {preload} preloaded + {} fed | Recorder::run over the channel | {:.0} | {:.2} | CPU {:.2}s, peak RSS {:.0} MB |",
            events.len(),
            ms(took),
            took.as_secs_f64() * 1e6 / events.len() as f64,
            cpu_secs() - cpu,
            peak_rss_mb()
        );
        let _ = fs::remove_dir_all(&dir);
    }
    let dir = sandbox("diag");
    for lines in [10_000usize] {
        let took = crate::diag::write_for_perf(dir.join("kairosd.log"), lines);
        println!("| {lines} lines | diag rotating file write (the Windows path, one write per line) | {:.1} | {:.2} | |", ms(took), took.as_secs_f64() * 1e6 / lines as f64);
    }
    let _ = fs::remove_dir_all(&dir);
}

struct Pass {
    total: Duration,
    per_source: Vec<(&'static str, Duration, usize)>,
    found: Vec<(Found, &'static str)>,
}

/// One turn of kairosd's source loop (logs::spawn), without the sleep.
fn pass(srcs: &mut [Box<dyn Source>]) -> Pass {
    let t = Instant::now();
    let mut per_source = Vec::new();
    let mut all = Vec::new();
    for s in srcs.iter_mut() {
        let p = Instant::now();
        let found = s.poll();
        per_source.push((s.name(), p.elapsed(), found.len()));
        let harness = s.harness();
        all.extend(found.into_iter().map(|f| (f, harness)));
        let _ = s.health();
    }
    Pass { total: t.elapsed(), per_source, found: all }
}

fn root_of(harness: &str) -> PathBuf {
    match harness {
        "claude-code" => sources::claude::default_roots().remove(0),
        "codex" => sources::codex::default_roots().remove(0),
        "qwen-code" => sources::qwen::default_roots().remove(0),
        "pi" => sources::pi::default_roots().remove(0),
        "copilot-cli" => sources::copilot_cli::default_roots().remove(0),
        other => panic!("no root for {other}"),
    }
}

fn fake_repos(dir: &Path, n: usize) -> PathBuf {
    let base = dir.join("repos");
    for f in 0..n {
        let git = base.join(format!("p{f}")).join(".git");
        fs::create_dir_all(&git).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(git.join("config"), format!("[remote \"origin\"]\n\turl = https://github.com/hackclub/project-{f}.git\n")).unwrap();
    }
    base
}

/// The real source list with the watcher on (as kairosd runs it), roots filled for five harnesses; every other reader polls a
/// root that isn't there, which is what most installs have.
#[test]
#[ignore]
fn perf_source_pass() {
    println!("\n### kairosd source pass: sources::all() polled as logs::spawn does (watcher on)\n");
    println!("| files x turns | MB | cold pass ms | events | event_of ms (project lookups) | µs/event | idle pass ms (median of 20) | tail pass (+1 turn in 1% of files) ms | RSS MB | peak RSS MB | CPU s total |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for (files, turns) in [(20usize, 50usize), (200, 50), (2_000, 20)] {
        let dir = sandbox(&format!("pass-{files}x{turns}"));
        let repos = fake_repos(&dir, files);
        synth::set_cwd_base(&repos.to_string_lossy());
        sources::watch_changes();
        let mut srcs = sources::all();
        let cpu0 = cpu_secs();
        let _ = pass(&mut srcs);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let base = now + 1.0;
        let hs = synth::harnesses();
        for h in &hs {
            let root = root_of(h.name);
            for f in 0..files {
                let mut lines = (h.head)(f);
                for i in 0..turns {
                    lines.extend((h.turn)(f, i, base + i as f64 * 120.0));
                }
                synth::append(&(h.file)(&root, f), &lines);
            }
        }
        let bytes: u64 = hs.iter().map(|h| synth::dir_bytes(&root_of(h.name))).sum();
        thread::sleep(Duration::from_millis(300));
        let cold = pass(&mut srcs);
        let (wtx, wrx) = mpsc::channel::<Watch>();
        let ex = Exclusions::default();
        let mut lookups = Lookups::new();
        let t = Instant::now();
        let n = cold.found.len();
        let mut kept = 0;
        for (f, harness) in cold.found {
            if event_of(f, harness, &ex, &mut lookups, &wtx).is_some() {
                kept += 1;
            }
        }
        let conv = t.elapsed();
        while wrx.try_recv().is_ok() {}
        let mut idle = Vec::new();
        for _ in 0..20 {
            idle.push(pass(&mut srcs).total);
        }
        let hot = (files / 100).max(1);
        for h in &hs {
            for f in 0..hot {
                synth::append(&(h.file)(&root_of(h.name), f), &(h.turn)(f, turns, base + turns as f64 * 120.0));
            }
        }
        thread::sleep(Duration::from_millis(300));
        let tail = pass(&mut srcs);
        println!(
            "| {files}x{turns} x5 harnesses | {:.1} | {:.0} | {n} ({kept} kept) | {:.0} | {:.2} | {:.2} | {:.2} | {:.0} | {:.0} | {:.2} |",
            bytes as f64 / 1e6,
            ms(cold.total),
            ms(conv),
            conv.as_secs_f64() * 1e6 / n.max(1) as f64,
            ms(median(idle)),
            ms(tail.total),
            rss_mb(),
            peak_rss_mb(),
            cpu_secs() - cpu0
        );
        if files == 200 {
            let mut top = cold_sorted(&tail);
            top.truncate(4);
            println!("\n(tail pass, slowest readers: {})\n", top.iter().map(|(n, d, c)| format!("{n} {:.2} ms/{c} events", ms(*d))).collect::<Vec<_>>().join(", "));
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

fn cold_sorted(p: &Pass) -> Vec<(&'static str, Duration, usize)> {
    let mut v = p.per_source.clone();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v
}

/// The cost of one reader reading nothing: how an install with every harness installed but idle pays on each 3 s turn.
#[test]
#[ignore]
fn perf_idle_readers() {
    println!("\n### idle readers (every reader on an empty HOME)\n");
    let dir = sandbox("idle");
    sources::watch_changes();
    let mut srcs = sources::all();
    let _ = pass(&mut srcs);
    let mut runs: Vec<Pass> = (0..50).map(|_| pass(&mut srcs)).collect();
    runs.sort_by_key(|p| p.total);
    let mid = &runs[runs.len() / 2];
    println!("median whole idle pass over {} readers: {:.3} ms", srcs.len(), ms(mid.total));
    for (name, d, _) in cold_sorted(mid).into_iter().take(5) {
        println!("- {name}: {:.3} ms", ms(d));
    }
    let _ = fs::remove_dir_all(&dir);
}

/// The sealed-log batch check the uploader runs on each batch.
#[test]
#[ignore]
fn perf_upload_batch_checks() {
    println!("\n### uploader: checks over a 5000-event batch\n");
    let mut events = synth::synth(5_000, 5, 17);
    let mut prev = GENESIS.to_string();
    let lines: Vec<String> = events
        .iter_mut()
        .map(|e| {
            e.seal(&prev);
            prev = e.hash.clone();
            serde_json::to_string(e).unwrap()
        })
        .collect();
    let t = Instant::now();
    let only = crate::upload::only_receipts(&lines);
    println!("only_receipts over {} lines ({} MB): {:.2} ms (all receipts: {only})", lines.len(), lines.iter().map(|l| l.len()).sum::<usize>() as f64 / 1e6, ms(t.elapsed()));
    let _: Vec<Event> = Vec::new();
}
