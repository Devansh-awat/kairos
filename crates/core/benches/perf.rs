//! Timing runs for the credit rule, the event chain and the log readers, on made-up data. Run on the build box:
//!   kbox cargo bench -p kairos-core --bench perf -- [credit|rules|event|upload|sources] [--quick] [--watch]
//! Prints markdown rows. Everything is written under a temp dir, and HOME points there so no reader finds a real install.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kairos_core::credit::{credit_v1, credit_v10, credit_v11, credit_v12, credit_v3, credit_v4, credit_v5, credit_v6, credit_v7, credit_v8, credit_v9, agent_runtime, agent_turns, credit_v13, filled_projects, total_credit_secs, unattributed_ai_secs, unsettled_labels};
use kairos_core::event::{load_events, verify_chain, GENESIS};
use kairos_core::sources::{self, Source};

use kairos_core::upload::{self, State};

mod synth;
use synth::*;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Runs `f` `iters` times and returns the median and the worst time.
fn timed<T>(iters: usize, mut f: impl FnMut() -> T) -> (Duration, Duration, T) {
    let mut times = Vec::new();
    let mut last = None;
    for _ in 0..iters {
        let t = Instant::now();
        let out = f();
        times.push(t.elapsed());
        last = Some(out);
    }
    times.sort();
    (times[times.len() / 2], *times.last().unwrap(), last.unwrap())
}

fn scales(quick: bool) -> Vec<usize> {
    if quick {
        vec![1_000, 10_000]
    } else {
        vec![1_000, 10_000, 100_000]
    }
}

fn iters_for(n: usize) -> usize {
    match n {
        0..=1_000 => 40,
        1_001..=10_000 => 8,
        _ => 3,
    }
}

fn credit(quick: bool) {
    println!("\n### credit (credit_v13 and its helpers, release build)\n");
    println!("| events | projects | credit_v13 median ms | worst ms | µs/event | credits | credited h | agent_runtime ms | agent_turns ms | filled_projects ms | unattributed_ai ms | unsettled_labels(tail) ms |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    let mut cases: Vec<(usize, usize)> = scales(quick).into_iter().map(|n| (n, 1)).collect();
    cases.extend(scales(quick).into_iter().map(|n| (n, 25)));
    for (n, p) in cases {
        let events = synth(n, p, 7);
        let (med, worst, credits) = timed(iters_for(n), || credit_v13(&events));
        let (art, _, _) = timed(iters_for(n), || agent_runtime(&events));
        let (att, _, _) = timed(iters_for(n), || agent_turns(&events));
        let (fp, _, _) = timed(iters_for(n), || filled_projects(&events));
        let (ua, _, _) = timed(iters_for(n), || unattributed_ai_secs(&events));
        let from = events[events.len() - events.len() / 10].ts;
        let (ul, _, _) = timed(iters_for(n), || unsettled_labels(&events, from));
        println!(
            "| {} | {} | {:.2} | {:.2} | {:.2} | {} | {:.1} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} |",
            events.len(),
            p,
            ms(med),
            ms(worst),
            med.as_secs_f64() * 1e6 / events.len() as f64,
            credits.len(),
            total_credit_secs(&credits) / 3600.0,
            ms(art),
            ms(att),
            ms(fp),
            ms(ua),
            ms(ul),
        );
    }
}

/// Each rule on its own, to see where the time starts to grow faster than the events.
fn rules(quick: bool) {
    println!("\n### each credit rule on one project's events (median ms)\n");
    let sizes: Vec<usize> = if quick { vec![10_000, 30_000] } else { vec![10_000, 30_000, 100_000] };
    println!("| rule | {} |", sizes.iter().map(|n| format!("{n} events")).collect::<Vec<_>>().join(" | "));
    println!("|---|{}", "---|".repeat(sizes.len()));
    type Rule = fn(&[kairos_core::event::Event]) -> Vec<kairos_core::credit::Credit>;
    let all: Vec<(&str, Rule)> = vec![
        ("v1", credit_v1), ("v3", credit_v3), ("v4", credit_v4), ("v5", credit_v5), ("v6", credit_v6), ("v7", credit_v7), ("v8", credit_v8),
        ("v9", credit_v9), ("v10", credit_v10), ("v11", credit_v11), ("v12", credit_v12), ("v13", credit_v13),
    ];
    let sets: Vec<_> = sizes.iter().map(|&n| synth(n, 1, 7)).collect();
    for (name, f) in all {
        let cells: Vec<String> = sets.iter().map(|ev| format!("{:.1}", ms(timed(if ev.len() > 50_000 { 1 } else { 3 }, || f(ev)).0))).collect();
        println!("| {name} | {} |", cells.join(" | "));
    }
}

fn event(quick: bool, tmp: &Path) {
    println!("\n### event chain (seal, serialize, verify, load)\n");
    println!("| events | seal ms | seal µs/event | to_string ms | MB of lines | verify_chain ms | verify µs/event | write file ms | load_events ms | load µs/event |");
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for n in scales(quick) {
        let mut events = synth(n, 5, 11);
        let t = Instant::now();
        let mut prev = GENESIS.to_string();
        for e in &mut events {
            e.seal(&prev);
            prev = e.hash.clone();
        }
        let seal = t.elapsed();
        let t = Instant::now();
        let lines: Vec<String> = events.iter().map(|e| serde_json::to_string(e).unwrap()).collect();
        let ser = t.elapsed();
        let bytes: usize = lines.iter().map(|l| l.len() + 1).sum();
        let t = Instant::now();
        let v = verify_chain(lines.iter().map(String::as_str), None).expect("chain verifies");
        let verify = t.elapsed();
        assert_eq!(v.events, events.len());
        let path = tmp.join(format!("events-{n}.jsonl"));
        let t = Instant::now();
        {
            let mut w = BufWriter::new(File::create(&path).unwrap());
            for l in &lines {
                writeln!(w, "{l}").unwrap();
            }
        }
        let write = t.elapsed();
        let t = Instant::now();
        let loaded = load_events(&path).unwrap();
        let load = t.elapsed();
        assert_eq!(loaded.len(), events.len());
        let n = events.len() as f64;
        println!(
            "| {} | {:.1} | {:.2} | {:.1} | {:.1} | {:.1} | {:.2} | {:.1} | {:.1} | {:.2} |",
            events.len(),
            ms(seal),
            seal.as_secs_f64() * 1e6 / n,
            ms(ser),
            bytes as f64 / 1e6,
            ms(verify),
            verify.as_secs_f64() * 1e6 / n,
            ms(write),
            ms(load),
            load.as_secs_f64() * 1e6 / n,
        );
        let _ = fs::remove_file(path);
    }
}

/// Each harness: `files` logs already there at start (the first poll lists them), idle polls, a cold read of `files` new logs (read
/// from the start), a poll after one new turn in 1% of the old logs, and idle polls again while the new ones are still hot.
fn jsonl_sources(quick: bool, tmp: &Path) {
    println!("\n### log readers: start, idle, cold read and incremental tail (JSONL harnesses)\n");
    println!("| harness | files x turns | MB (cold set) | start poll ms (files already there) | steady idle poll ms | cold poll ms | cold MB/s | events | state JSON KB | tail poll (+1 turn in 1% of old files) ms | events | idle poll while new files are hot ms |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    let shapes: Vec<(usize, usize)> = if quick { vec![(20, 50), (200, 50)] } else { vec![(20, 50), (200, 50), (50, 2_000), (2_000, 20)] };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    for h in harnesses() {
        for &(files, turns) in &shapes {
            let root = tmp.join(format!("{}-{files}x{turns}", h.name)).join("root");
            fs::create_dir_all(&root).unwrap();
            let old = now - 30.0 * 86400.0;
            for f in 0..files {
                let mut lines = (h.head)(f);
                for i in 0..turns {
                    lines.extend((h.turn)(f, i, old + i as f64 * 120.0));
                }
                append(&(h.file)(&root, f), &lines);
            }
            let mut src = (h.make)(vec![root.clone()]);
            let t = Instant::now();
            let _ = src.poll();
            let start = t.elapsed();
            let steady = median((0..5).map(|_| {
                let t = Instant::now();
                let _ = src.poll();
                t.elapsed()
            }).collect());
            let base = now + 1.0;
            let before = dir_bytes(&root);
            for f in files..2 * files {
                let mut lines = (h.head)(f);
                for i in 0..turns {
                    lines.extend((h.turn)(f, i, base + i as f64 * 120.0));
                }
                append(&(h.file)(&root, f), &lines);
            }
            let bytes = dir_bytes(&root) - before;
            std::thread::sleep(Duration::from_millis(150));
            let t = Instant::now();
            let found = src.poll();
            let cold = t.elapsed();
            let state = serde_json::to_string(&src.state()).unwrap().len();
            let hot = (files / 100).max(1);
            for f in 0..hot {
                append(&(h.file)(&root, f), &(h.turn)(f, turns, base + turns as f64 * 120.0));
            }
            std::thread::sleep(Duration::from_millis(150));
            let t = Instant::now();
            let tail = src.poll();
            let tail_t = t.elapsed();
            let hot_idle = median((0..5).map(|_| {
                let t = Instant::now();
                let _ = src.poll();
                t.elapsed()
            }).collect());
            println!(
                "| {} | {}x{} | {:.1} | {:.2} | {:.2} | {:.1} | {:.1} | {} | {:.1} | {:.2} | {} | {:.2} |",
                h.name,
                files,
                turns,
                bytes as f64 / 1e6,
                ms(start),
                ms(steady),
                ms(cold),
                bytes as f64 / 1e6 / cold.as_secs_f64(),
                found.len(),
                state as f64 / 1024.0,
                ms(tail_t),
                tail.len(),
                ms(hot_idle),
            );
            let _ = fs::remove_dir_all(root.parent().unwrap());
        }
    }
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

/// Gemini rewrites one JSON document and reads it all again each time it changes.
fn gemini(quick: bool, tmp: &Path) {
    println!("\n### log readers: Gemini CLI (whole-document JSON, re-read when the file changes)\n");
    println!("| messages in session | MB | cold poll ms | events | poll after +2 messages (rewrite) ms | events |");
    println!("|---|---|---|---|---|---|");
    let sizes: Vec<usize> = if quick { vec![200, 2_000] } else { vec![200, 2_000, 20_000] };
    for n in sizes {
        let root = tmp.join(format!("gemini-{n}"));
        let chats = root.join("tmp").join("slug1").join("chats");
        fs::create_dir_all(&chats).unwrap();
        fs::write(root.join("projects.json"), r#"{"projects":{"/w/p":"slug1"}}"#).unwrap();
        let mut src = sources::gemini::Gemini::new(root.clone());
        let _ = src.poll();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let path = chats.join("session-1.json");
        let doc = gemini_doc(n, now + 1.0);
        fs::write(&path, &doc).unwrap();
        let t = Instant::now();
        let found = src.poll();
        let cold = t.elapsed();
        let doc2 = gemini_doc(n + 2, now + 1.0);
        fs::write(&path, &doc2).unwrap();
        let t = Instant::now();
        let again = src.poll();
        let again_t = t.elapsed();
        println!("| {} | {:.2} | {:.1} | {} | {:.1} | {} |", n, doc2.len() as f64 / 1e6, ms(cold), found.len(), ms(again_t), again.len());
        let _ = fs::remove_dir_all(&root);
    }
}

fn opencode(quick: bool, tmp: &Path) {
    use rusqlite::{params, Connection};
    println!("\n### log readers: OpenCode (SQLite)\n");
    println!("| sessions x turns | DB MB | cold scan ms | events | incremental scan (+1 turn in 1 session) ms | events | idle poll ms |");
    println!("|---|---|---|---|---|---|---|");
    let shapes: Vec<(usize, usize)> = if quick { vec![(10, 50)] } else { vec![(10, 50), (200, 50), (20, 1_000)] };
    for (sessions, turns) in shapes {
        let dir = tmp.join(format!("opencode-{sessions}x{turns}"));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE INDEX message_session_time_created_id_idx ON message (session_id, time_created, id);
             CREATE INDEX part_message_id_id_idx ON part (message_id, id);
             CREATE INDEX part_session_idx ON part (session_id);
             INSERT INTO session VALUES ('seed', NULL, '/w/seed');
             INSERT INTO message VALUES ('seedm', 'seed', 1000, 1000, '{\"role\":\"user\"}');",
        )
        .unwrap();
        let mut src = sources::opencode::OpenCode::new(db.clone());
        let _ = src.poll();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        let base = now - (turns as i64 + 2) * 120_000;
        let add = |c: &Connection, s: usize, i: usize, at: i64| {
            let (sid, mid, aid) = (format!("s{s}"), format!("u{s}-{i}"), format!("a{s}-{i}"));
            c.execute("INSERT OR IGNORE INTO session VALUES (?1, NULL, ?2)", params![sid, format!("/w/p{s}")]).unwrap();
            c.execute("INSERT INTO message VALUES (?1, ?2, ?3, ?3, ?4)", params![mid, sid, at, format!(r#"{{"role":"user","time":{{"created":{at}}}}}"#)]).unwrap();
            c.execute("INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?4, ?5)", params![format!("{mid}-t"), mid, sid, at, format!(r#"{{"type":"text","text":"please fix the failing parser test number {i} now"}}"#)]).unwrap();
            let data = format!(r#"{{"role":"assistant","modelID":"m-1","time":{{"created":{},"completed":{}}},"finish":"stop"}}"#, at + 1_000, at + 60_000);
            c.execute("INSERT INTO message VALUES (?1, ?2, ?3, ?3, ?4)", params![aid, sid, at + 1_000, data]).unwrap();
            c.execute("INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?4, ?5)", params![format!("{aid}-t"), aid, sid, at + 2_000, r#"{"type":"text","text":"Fixed it in a.rs and ran the tests."}"#]).unwrap();
            let tool = format!(r#"{{"type":"tool","tool":"edit","state":{{"status":"completed","input":{{"filePath":"/w/p{s}/a.rs"}},"time":{{"start":{},"end":{}}}}}}}"#, at + 3_000, at + 4_000);
            c.execute("INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?4, ?5)", params![format!("{aid}-x"), aid, sid, at + 3_000, tool]).unwrap();
        };
        c.execute_batch("BEGIN").unwrap();
        for s in 0..sessions {
            for i in 0..turns {
                add(&c, s, i, base + i as i64 * 120_000);
            }
        }
        c.execute_batch("COMMIT").unwrap();
        let mb = (fs::metadata(&db).unwrap().len() + fs::metadata(dir.join("opencode.db-wal")).map_or(0, |m| m.len())) as f64 / 1e6;
        let t = Instant::now();
        let found = src.poll();
        let cold = t.elapsed();
        add(&c, 0, turns, now - 90_000);
        let t = Instant::now();
        let tail = src.poll();
        let tail_t = t.elapsed();
        let t = Instant::now();
        let _ = src.poll();
        let idle = t.elapsed();
        println!("| {}x{} | {:.1} | {:.1} | {} | {:.2} | {} | {:.2} |", sessions, turns, mb, ms(cold), found.len(), ms(tail_t), tail.len(), ms(idle));
        drop(c);
        let _ = fs::remove_dir_all(&dir);
    }
}

/// What kairosd does every minute with a day's log: `next_batch` skips the lines already sent, and `kairos status`/`doctor`
/// count what's left with `pending`.
fn uploads(quick: bool, tmp: &Path) {
    println!("\n### upload prep (core::upload over a sealed log, one file per day)\n");
    println!("| log lines | backlog | next_batch(500) ms | next_batch(5000) ms | body() 5000 ms | body MB | flush ms | pending ms | end ms | locate(last hash) ms | locate_next ms |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    let sizes: Vec<usize> = if quick { vec![10_000] } else { vec![10_000, 100_000, 500_000] };
    for n in sizes {
        let dir = tmp.join(format!("upload-{n}"));
        fs::create_dir_all(&dir).unwrap();
        let mut events = synth(n, 5, 23);
        let mut prev = GENESIS.to_string();
        let mut lines = Vec::with_capacity(events.len());
        for e in &mut events {
            e.seal(&prev);
            prev = e.hash.clone();
            lines.push(serde_json::to_string(e).unwrap());
        }
        {
            let mut w = BufWriter::new(File::create(dir.join("events-2026-12-01.jsonl")).unwrap());
            for l in &lines {
                writeln!(w, "{l}").unwrap();
            }
        }
        let backlog = 5_000.min(lines.len() / 2);
        let sent = State { last_hash: None, file: Some("events-2026-12-01.jsonl".into()), line: lines.len() - backlog, failing: None };
        let (b500, _, _) = timed(5, || upload::next_batch(&dir, &sent, 500).unwrap());
        let (b5k, _, batch) = timed(5, || upload::next_batch(&dir, &sent, 5000).unwrap());
        let (body, _, text) = timed(5, || batch.body());
        let (flush, _, _) = timed(5, || upload::flush(&dir));
        let (pending, _, p) = timed(3, || upload::pending(&dir, &sent));
        assert_eq!(p, backlog);
        let (end, _, _) = timed(3, || upload::end(&dir));
        let last = events.last().unwrap().hash.clone();
        let (loc, _, _) = timed(3, || upload::locate(&dir, &last));
        let (locn, _, _) = timed(3, || upload::locate_next(&dir, &last));
        println!(
            "| {} | {} | {:.1} | {:.1} | {:.2} | {:.2} | {:.2} | {:.1} | {:.1} | {:.1} | {:.1} |",
            n,
            backlog,
            ms(b500),
            ms(b5k),
            ms(body),
            text.len() as f64 / 1e6,
            ms(flush),
            ms(pending),
            ms(end),
            ms(loc),
            ms(locn)
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

fn readers(quick: bool, tmp: &Path) {
    jsonl_sources(quick, tmp);
    gemini(quick, tmp);
    opencode(quick, tmp);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).filter(|a| a != "--bench").collect();
    let quick = args.iter().any(|a| a == "--quick");
    let pick = |name: &str| args.iter().all(|a| a.starts_with("--")) || args.iter().any(|a| a == name);
    let tmp: PathBuf = std::env::temp_dir().join(format!("kairos-bench-core-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    // No reader may find the real install, and a stray default root must stay empty.
    std::env::set_var("HOME", &tmp);
    std::env::set_var("XDG_CONFIG_HOME", tmp.join("config"));
    std::env::set_var("XDG_DATA_HOME", tmp.join("data"));
    if args.iter().any(|a| a == "--watch") {
        sources::watch_changes();
    }
    println!("## kairos-core perf ({} build, watcher {})", if cfg!(debug_assertions) { "DEBUG" } else { "release" }, if args.iter().any(|a| a == "--watch") { "on" } else { "off" });
    if pick("credit") {
        credit(quick);
    }
    if pick("rules") {
        rules(quick);
    }
    if pick("event") {
        event(quick, &tmp);
    }
    if pick("upload") {
        uploads(quick, &tmp);
    }
    if pick("sources") {
        readers(quick, &tmp);
    }
    let _ = fs::remove_dir_all(&tmp);
}
