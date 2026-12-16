mod common;

use common::TestApp;
use kairos_server::signals::{self, LoadOptions, PRESENT_EVERY};

const D: f64 = 1_773_100_800.0;
const START: f64 = D + 2000.0;
const END: f64 = START + 3600.0;
const HI: f64 = END + PRESENT_EVERY;
const GAP: f64 = 90.0;
const MAX_ROWS: i64 = 50_000;

// The query main used before the runs were cut in Rust: presents and idles ordered together by (ts, seq).
const PRESENCE_RUNS: &str = "
    SELECT device_id, min(ts), max(ts) FROM (
        SELECT device_id, ts, kind, sum(brk) OVER (PARTITION BY device_id ORDER BY ts, seq) AS run FROM (
            SELECT device_id, seq, ts, kind,
                   CASE WHEN kind = 'present' AND lag(kind) OVER w = 'present' AND ts - lag(ts) OVER w <= $4 THEN 0 ELSE 1 END AS brk
            FROM events WHERE device_id = ANY($1) AND kind IN ('present', 'idle') AND ts >= $2 AND ts < $3
            WINDOW w AS (PARTITION BY device_id ORDER BY ts, seq)
        ) a
    ) b WHERE kind = 'present' GROUP BY device_id, run ORDER BY 2 LIMIT $5";

#[derive(Clone, Debug)]
struct Ev {
    dev: usize,
    seq: i64,
    ts: f64,
    kind: &'static str,
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len())]
    }
}

async fn devices(app: &TestApp, n: usize) -> (i64, Vec<i64>) {
    let c = app.st.pool.get().await.unwrap();
    let uid: i64 = c.query_one("INSERT INTO users (hca_sub, username, is_public) VALUES ('pat', 'pat', true) RETURNING id", &[]).await.unwrap().get(0);
    let mut ids = Vec::new();
    for i in 0..n {
        let id: i64 = c
            .query_one("INSERT INTO devices (user_id, token_hash, name, os) VALUES ($1, $2, 'laptop', 'linux') RETURNING id", &[&uid, &format!("{uid}-{i}")])
            .await
            .unwrap()
            .get(0);
        ids.push(id);
    }
    (uid, ids)
}

type Run = (i64, f64, f64);

fn normal(mut runs: Vec<Run>) -> Vec<Run> {
    runs.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)).then(a.2.total_cmp(&b.2)));
    runs
}

fn show(runs: &[Run]) -> String {
    runs.iter().map(|r| format!("({}, {}, {})", r.0, r.1 - START, r.2 - START)).collect::<Vec<_>>().join(", ")
}

/// Loads `events` into the devices and returns what main's SQL and the new code (from the database and from preloaded presents) say.
async fn check(app: &TestApp, uid: i64, devs: &[i64], events: &[Ev]) -> Result<(), String> {
    let c = app.st.pool.get().await.unwrap();
    c.execute("DELETE FROM events", &[]).await.unwrap();
    let ids: Vec<i64> = events.iter().map(|e| devs[e.dev]).collect();
    let seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
    let tss: Vec<f64> = events.iter().map(|e| e.ts).collect();
    let kinds: Vec<&str> = events.iter().map(|e| e.kind).collect();
    c.execute(
        "INSERT INTO events (device_id, seq, ts, kind, body) SELECT d, s, t, k, '{}'::jsonb FROM unnest($1::int8[], $2::int8[], $3::float8[], $4::text[]) AS x(d, s, t, k)",
        &[&ids, &seqs, &tss, &kinds],
    )
    .await
    .unwrap();
    let old = c.query(PRESENCE_RUNS, &[&devs, &START, &HI, &GAP, &MAX_ROWS]).await.unwrap();
    drop(c);
    let old = normal(old.iter().map(|r| (r.get(0), r.get::<_, f64>(1) - PRESENT_EVERY, r.get(2))).collect());

    let from_db = signals::load(&app.st, uid, devs, (START, END)).await.unwrap().presence;
    let from_db = normal(from_db.iter().map(|p| (p.device_id, p.start, p.end)).collect());

    let mut presents: Vec<(i64, Vec<f64>)> = Vec::new();
    for (i, &dev) in devs.iter().enumerate() {
        let mut ts: Vec<f64> = events.iter().filter(|e| e.dev == i && e.kind == "present" && e.ts >= START && e.ts < HI).map(|e| e.ts).collect();
        ts.sort_by(|a, b| a.total_cmp(b));
        if !ts.is_empty() {
            presents.push((dev, ts));
        }
    }
    let opts = LoadOptions { presents: Some(&presents), ..LoadOptions::default() };
    let preloaded = signals::load_with(&app.st, uid, devs, (START, END), opts).await.unwrap().presence;
    let preloaded = normal(preloaded.iter().map(|p| (p.device_id, p.start, p.end)).collect());

    let mut bad = String::new();
    if from_db != old {
        bad += &format!("\n  from the database: {}\n  old sql:           {}", show(&from_db), show(&old));
    }
    if preloaded != old {
        bad += &format!("\n  preloaded presents: {}\n  old sql:            {}", show(&preloaded), show(&old));
    }
    if bad.is_empty() {
        Ok(())
    } else {
        let list: Vec<String> = events.iter().map(|e| format!("d{} seq{} {} {}", e.dev, e.seq, e.kind, e.ts - START)).collect();
        Err(format!("{bad}\n  events: {}", list.join("; ")))
    }
}

/// Events of one device in seq order, ts as offsets from the window start.
fn one(events: &[(&'static str, f64)]) -> Vec<Ev> {
    events.iter().enumerate().map(|(i, &(kind, off))| Ev { dev: 0, seq: i as i64 + 1, ts: START + off, kind }).collect()
}

#[tokio::test]
async fn presence_runs_match_the_old_sql_on_named_cases() {
    const P: &str = "present";
    const I: &str = "idle";
    const LAST: f64 = 3600.0 + PRESENT_EVERY;
    let cases: Vec<(&str, Vec<(&'static str, f64)>)> = vec![
        ("idle after a present at the same ts, last of a run", vec![(P, 0.0), (P, 60.0), (I, 60.0)]),
        ("idle before a present at the same ts", vec![(P, 0.0), (I, 60.0), (P, 60.0)]),
        ("idle between two presents at one ts", vec![(P, 0.0), (P, 60.0), (I, 60.0), (P, 60.0), (P, 120.0)]),
        ("idle before both presents at one ts", vec![(P, 0.0), (I, 60.0), (P, 60.0), (P, 60.0), (P, 120.0)]),
        ("idle after both presents at one ts", vec![(P, 0.0), (P, 60.0), (P, 60.0), (I, 60.0), (P, 120.0)]),
        ("idles around presents at one ts", vec![(I, 60.0), (P, 60.0), (I, 60.0), (P, 60.0), (I, 60.0), (P, 60.0), (I, 60.0), (P, 90.0)]),
        ("idle tied with the first present", vec![(P, 0.0), (I, 0.0), (P, 30.0)]),
        ("idle first, then the present at the same ts", vec![(I, 0.0), (P, 0.0), (P, 30.0)]),
        ("idle tied with the last present, nothing after", vec![(P, 0.0), (P, 30.0), (I, 30.0)]),
        ("two presents at one ts", vec![(P, 0.0), (P, 0.0), (P, 60.0)]),
        ("gap of exactly the limit", vec![(P, 0.0), (P, 90.0), (P, 180.0)]),
        ("gap a hair over the limit", vec![(P, 0.0), (P, 90.0625), (P, 180.0)]),
        ("gap a hair under the limit", vec![(P, 0.0), (P, 89.9375)]),
        ("idle in the middle of a gap", vec![(P, 0.0), (I, 45.0), (P, 60.0)]),
        ("several idles in a row", vec![(P, 0.0), (I, 10.0), (I, 20.0), (I, 20.0), (I, 30.0), (P, 40.0)]),
        ("idles with no presents", vec![(I, 5.0), (I, 5.0), (I, 700.0)]),
        ("idle then presents then idle", vec![(I, 5.0), (P, 10.0), (P, 40.0), (I, 400.0)]),
        ("presents at the window start", vec![(P, -0.0625), (P, 0.0), (P, 0.0625), (P, 60.0)]),
        ("idle at the window start", vec![(P, -30.0), (I, -0.0625), (P, 0.0), (I, 0.0), (P, 0.0625)]),
        ("presents at the far edge", vec![(P, LAST - 90.0), (P, LAST - 0.0625), (P, LAST), (P, LAST + 0.0625)]),
        ("idles at the far edge", vec![(P, LAST - 90.0), (I, LAST - 0.0625), (P, LAST - 0.0625), (I, LAST), (P, LAST)]),
        ("idle at the far edge cuts nothing", vec![(P, LAST - 60.0), (I, LAST), (P, LAST - 0.0625)]),
        ("presents at the window end", vec![(P, 3600.0 - 60.0), (P, 3600.0), (I, 3600.0), (P, 3600.0)]),
        ("one present", vec![(P, 100.0)]),
    ];
    let app = TestApp::new().await;
    let (uid, devs) = devices(&app, 1).await;
    let mut failed = Vec::new();
    for (name, events) in cases {
        if let Err(e) = check(&app, uid, &devs, &one(&events)).await {
            failed.push(format!("{name}:{e}"));
        }
    }
    app.finish().await;
    assert!(failed.is_empty(), "{} cases differ\n{}", failed.len(), failed.join("\n"));
}

fn random_events(rng: &mut Rng) -> (usize, Vec<Ev>) {
    let ndev = 2 + rng.below(2);
    let steps = [0.0, 0.0, 0.0, 15.0, 30.0, 60.0, 89.9375, 90.0, 90.0, 90.0625, 120.0, 300.0];
    let edges = [-0.0625, 0.0, 0.0625, 3600.0, 3600.0 + PRESENT_EVERY - 0.0625, 3600.0 + PRESENT_EVERY, 3600.0 + PRESENT_EVERY + 0.0625];
    let mut all = Vec::new();
    for dev in 0..ndev {
        let mut list: Vec<(&'static str, f64)> = Vec::new();
        if rng.below(8) != 0 {
            for from in [-150.0 + 0.0625 * rng.below(3000) as f64, 3600.0 + PRESENT_EVERY - 300.0 + 0.0625 * rng.below(6000) as f64] {
                let mut t = from;
                for _ in 0..rng.below(30) {
                    t += rng.pick(&steps);
                    let kind = if rng.below(100) < [65, 30, 90][dev % 3] { "present" } else { "idle" };
                    list.push((kind, t));
                }
            }
            for _ in 0..rng.below(5) {
                list.push((if rng.below(2) == 0 { "present" } else { "idle" }, rng.pick(&edges)));
            }
        }
        let mut seqs: Vec<i64> = (1..=list.len() as i64).collect();
        for i in (1..seqs.len()).rev() {
            seqs.swap(i, rng.below(i + 1));
        }
        all.extend(list.into_iter().zip(seqs).map(|((kind, off), seq)| Ev { dev, seq, ts: START + off, kind }));
    }
    (ndev, all)
}

#[tokio::test]
async fn presence_runs_match_the_old_sql_on_random_streams() {
    let app = TestApp::new().await;
    let (uid, devs) = devices(&app, 3).await;
    let mut failed = Vec::new();
    for seed in 0..600u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03);
        let (ndev, events) = random_events(&mut rng);
        if let Err(e) = check(&app, uid, &devs[..ndev], &events).await {
            failed.push(format!("seed {seed}:{e}"));
            if failed.len() == 3 {
                break;
            }
        }
    }
    app.finish().await;
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test]
async fn backend_errors_are_read_back_and_cut_to_length() {
    let app = TestApp::new().await;
    let (uid, devs) = devices(&app, 2).await;
    let before = serde_json::json!({ "kind": "backends", "focus": "none", "idle": "mutter", "focus_error": "gnome-shell: the extension is off" });
    let inside = serde_json::json!({ "kind": "backends", "focus": "none", "idle": "none", "idle_error": "x".repeat(400) });
    let c = app.st.pool.get().await.unwrap();
    c.execute(
        "INSERT INTO events (device_id, seq, ts, kind, body) VALUES ($1, 1, $2, 'backends', $3), ($4, 1, $5, 'backends', $6)",
        &[&devs[0], &(START - 600.0), &before, &devs[1], &(START + 60.0), &inside],
    )
    .await
    .unwrap();
    drop(c);
    let mut got = signals::load(&app.st, uid, &devs, (START, END)).await.unwrap().backends;
    got.sort_by_key(|b| b.device_id);
    assert_eq!((got[0].focus_error.as_deref(), got[0].idle_error.as_deref()), (Some("gnome-shell: the extension is off"), None));
    assert_eq!((got[1].focus_error.as_deref(), got[1].idle_error.as_deref().map(str::len)), (None, Some(300)));
}
