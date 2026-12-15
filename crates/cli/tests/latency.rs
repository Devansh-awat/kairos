//! How long each `kairos` command takes to start and finish, on made-up data. Ignored unless asked for; run on the build box:
//!   kbox cargo test --release -p kairos-cli --test latency -- --ignored --nocapture
//! Every run gets its own HOME, data folder and socket in a temp dir, and the server address points at a closed port, so a
//! real install is never read and nothing goes out. "cold" is the first run in a fresh sandbox (no config, no state), "warm" the
//! median of the runs after it; the binary's own file is in the page cache for both.

#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kairos_core::event::GENESIS;

#[path = "../../core/benches/synth.rs"]
#[allow(dead_code)]
mod synth;

const BIN: &str = env!("CARGO_BIN_EXE_kairos");

struct Sandbox {
    home: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        let home = std::env::temp_dir().join(format!("kairos-perf-cli-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join("data")).unwrap();
        fs::create_dir_all(home.join("run")).unwrap();
        Sandbox { home }
    }

    fn data(&self) -> PathBuf {
        self.home.join("data")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_DATA_HOME", self.home.join("share"))
            .env("XDG_RUNTIME_DIR", self.home.join("run"))
            .env("KAIROS_DIR", self.data())
            .env("KAIROS_SOCK", self.home.join("run/none.sock"))
            .env("KAIROS_SERVER", "http://127.0.0.1:9")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    fn run(&self, args: &[&str], stdin: Option<&str>) -> Duration {
        let mut c = self.command(args);
        c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        let t = Instant::now();
        let mut child = c.spawn().unwrap();
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let _ = pipe.write_all(text.as_bytes());
        }
        child.wait().unwrap();
        t.elapsed()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn row(label: &str, cold: Duration, mut warm: Vec<Duration>) {
    warm.sort();
    let p = |q: f64| warm[((warm.len() as f64 * q) as usize).min(warm.len() - 1)];
    println!("| {label} | {:.1} | {:.1} | {:.1} | {:.1} |", ms(cold), ms(p(0.5)), ms(p(0.95)), ms(*warm.last().unwrap()));
}

fn measure(b: &Sandbox, label: &str, args: &[&str], stdin: Option<&str>, warm: usize) {
    let cold = b.run(args, stdin);
    row(label, cold, (0..warm).map(|_| b.run(args, stdin)).collect());
}

fn write_today(dir: &Path, n: usize) -> usize {
    let mut events = synth::synth(n, 5, 5);
    let mut prev = GENESIS.to_string();
    let path = dir.join(format!("events-{}.jsonl", chrono::Local::now().format("%Y-%m-%d")));
    let mut w = BufWriter::new(File::create(path).unwrap());
    for e in &mut events {
        e.seal(&prev);
        prev = e.hash.clone();
        writeln!(w, "{}", serde_json::to_string(e).unwrap()).unwrap();
    }
    events.len()
}

fn header(title: &str) {
    println!("\n### {title}\n");
    println!("| command | cold ms | warm median ms | warm p95 ms | warm max ms |");
    println!("|---|---|---|---|---|");
}

#[test]
#[ignore]
fn latency_startup_and_light_commands() {
    println!("\n## kairos CLI latency (release build, {} cores)", std::thread::available_parallelism().map_or(0, |n| n.get()));
    header("startup and commands on an empty install");
    let b = Sandbox::new("empty");
    measure(&b, "kairos --version", &["--version"], None, 30);
    measure(&b, "kairos wakatime (reads the WakaTime config)", &["wakatime"], None, 30);
    measure(&b, "kairos status", &["status"], None, 30);
    measure(&b, "kairos doctor", &["doctor"], None, 15);
    measure(&b, "kairos report", &["report"], None, 15);
    measure(&b, "kairos verify", &["verify"], None, 15);
    measure(&b, "kairos hooks print", &["hooks", "print"], None, 30);
}

#[test]
#[ignore]
fn latency_commands_over_a_big_day() {
    header("commands over a day's log of N events (sealed chain, nothing uploaded yet)");
    for n in [1_000usize, 10_000, 100_000] {
        let b = Sandbox::new(&format!("day-{n}"));
        let events = write_today(&b.data(), n);
        let warm = if n >= 100_000 { 5 } else { 10 };
        measure(&b, &format!("kairos status, {events} events"), &["status"], None, warm);
        measure(&b, &format!("kairos report, {events} events"), &["report"], None, warm);
        measure(&b, &format!("kairos report --json --spans, {events} events"), &["report", "--json", "--spans"], None, warm);
        measure(&b, &format!("kairos verify, {events} events"), &["verify"], None, warm);
        measure(&b, &format!("kairos doctor, {events} events"), &["doctor"], None, warm);
    }
}

fn claude_transcript(path: &Path, turns: usize) -> u64 {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut w = BufWriter::new(File::create(path).unwrap());
    for i in 0..turns {
        for line in synth::claude_turn(0, i, 1_760_000_000.0 + i as f64 * 120.0) {
            writeln!(w, "{line}").unwrap();
        }
    }
    drop(w);
    fs::metadata(path).unwrap().len()
}

/// Claude Code runs `kairos hook` for every prompt, every tool call and every stop, and waits for it (5 s limit).
#[test]
#[ignore]
fn latency_hook() {
    header("kairos hook, as Claude Code runs it (no kairosd listening, so each event goes to the spool file)");
    let b = Sandbox::new("hook");
    let repo = b.home.join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::write(repo.join(".git/config"), "[remote \"origin\"]\n\turl = https://github.com/hackclub/project.git\n").unwrap();
    let cwd = repo.to_string_lossy().replace('\\', "/");
    let prompt = "please fix the failing parser test and then run the whole suite again ".repeat(10);
    let user = format!(r#"{{"hook_event_name":"UserPromptSubmit","session_id":"s1","cwd":"{cwd}","prompt":"{prompt}"}}"#);
    let tool = format!(r#"{{"hook_event_name":"PreToolUse","session_id":"s1","cwd":"{cwd}","tool_name":"Edit"}}"#);
    measure(&b, "UserPromptSubmit (a 120-word prompt)", &["hook"], Some(&user), 30);
    row("PreToolUse (armed by the prompt, once per turn)", b.run(&["hook"], Some(&tool)), (0..30).map(|_| {
        b.run(&["hook"], Some(&user));
        b.run(&["hook"], Some(&tool))
    }).collect());
    row("PreToolUse (not armed, the usual case for a 2nd tool call)", b.run(&["hook"], Some(&tool)), (0..30).map(|_| b.run(&["hook"], Some(&tool))).collect());
    for turns in [400usize, 4_000, 20_000] {
        let path = b.home.join(format!("transcript-{turns}.jsonl"));
        let size = claude_transcript(&path, turns);
        let stop = format!(r#"{{"hook_event_name":"Stop","session_id":"s1","cwd":"{cwd}","transcript_path":"{}"}}"#, path.display());
        measure(&b, &format!("Stop with a {:.1} MB transcript ({turns} turns)", size as f64 / 1e6), &["hook"], Some(&stop), 10);
    }
}
