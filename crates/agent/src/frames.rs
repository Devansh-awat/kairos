//! Frames, experimental and opt-in. Every 30 seconds while a making app (Blender, Krita, KiCad, ...) or the person's own
//! program is the window in front and there was input, kairosd keeps a small picture of that window's own content in
//! the frames folder on this computer. Only the picture's blake3 and how much the window changed go into the log. Never
//! credited.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use chrono::{Local, NaiveDate, TimeZone};
use kairos_core::account::{self, Account};
use kairos_core::event::{Class, Event, Kind};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use crate::classify::{is_browser, is_one_of, is_terminal, normalize, titles_matter};
use crate::diag::diag;
use crate::http::{self, Fresh};
use crate::status::Shared;
use crate::{now, platform, Msg};

const EVERY: f64 = 30.0;
const INPUT_WITHIN: f64 = 30.0;
const POLL_FIRST: Duration = Duration::from_secs(20);
const POLL_EVERY: Duration = Duration::from_secs(5 * 60);
const KEEP_DAYS: i64 = 30;
const SETTINGS_FILE: &str = "frames.json";
pub const DIR: &str = "frames";
pub const MAX_W: u32 = 960;
const QUALITY: u8 = 70;
// A channel has to move this much for a pixel to count as changed, so dithering and video noise don't.
const PIXEL_STEP: u8 = 16;
const REMEMBER: usize = 8;
const MAX_EXTRA: usize = 50;

// Lowercase executable names and window classes, matched like the other app lists (`gimp` also takes `gimp-2.10`).
const APPS: &[&str] = &[
    "blender", "krita", "org.kde.krita", "aseprite", "libresprite", "pixelorama", "inkscape", "org.inkscape.inkscape",
    "gimp", "org.gimp.gimp", "mypaint", "kicad", "eeschema", "pcbnew", "freecad", "org.freecad.freecad", "openscad",
    "librecad", "fusion360", "photoshop", "illustrator", "clipstudiopaint", "magicavoxel", "prusa-slicer", "orca-slicer",
    "bambu-studio",
];

/// A picture of a window, RGB, at most `MAX_W` wide.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub rgb: Vec<u8>,
}

/// Box-filters 4-byte pixels (BGRx when `bgr`, else RGBx) down to at most `MAX_W` wide.
pub fn shrink(px: &[u8], w: u32, h: u32, stride: usize, bgr: bool) -> Image {
    let f = w.div_ceil(MAX_W).max(1);
    let (tw, th) = (w / f, h / f);
    let mut rgb = Vec::with_capacity((tw * th * 3) as usize);
    let n = f * f;
    for ty in 0..th {
        for tx in 0..tw {
            let mut sum = [0u32; 3];
            for y in ty * f..ty * f + f {
                let row = y as usize * stride;
                for x in tx * f..tx * f + f {
                    let i = row + x as usize * 4;
                    for (c, s) in sum.iter_mut().enumerate() {
                        *s += u32::from(px[i + c]);
                    }
                }
            }
            let [a, b, c] = sum.map(|s| (s / n) as u8);
            rgb.extend(if bgr { [c, b, a] } else { [a, b, c] });
        }
    }
    Image { w: tw, h: th, rgb }
}

/// The share of pixels that differ, to 4 places. None when the sizes differ.
pub fn change(a: &Image, b: &Image) -> Option<f64> {
    if (a.w, a.h) != (b.w, b.h) || a.rgb.is_empty() {
        return None;
    }
    let moved = a.rgb.chunks_exact(3).zip(b.rgb.chunks_exact(3)).filter(|(p, q)| p.iter().zip(q.iter()).any(|(x, y)| x.abs_diff(*y) >= PIXEL_STEP)).count();
    Some((moved as f64 / (a.rgb.len() / 3) as f64 * 10_000.0).round() / 10_000.0)
}

/// The window in front as the focus thread last classified it.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub window: u64,
    pub pid: u32,
    pub name: String,
    pub wclass: String,
    pub class: Class,
    pub project: Option<String>,
}

static TARGET: Mutex<Option<Target>> = Mutex::new(None);
static INPUT: AtomicU64 = AtomicU64::new(0);
static APPS_ON: Mutex<Option<Vec<String>>> = Mutex::new(None);

pub fn set_target(t: Option<Target>) {
    *TARGET.lock().unwrap_or_else(|e| e.into_inner()) = t;
}

fn target() -> Option<Target> {
    TARGET.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The recorder calls this for every input it keeps (none while paused).
pub fn saw_input(t: f64) {
    INPUT.fetch_max(t.to_bits(), Ordering::Relaxed);
}

fn last_input() -> f64 {
    f64::from_bits(INPUT.load(Ordering::Relaxed))
}

/// The list entry a window matches, or the program's own name for a window of the person's project. Never a browser,
/// terminal, editor or agent app (code and prompts stay private), whatever the person added.
pub fn pick(t: &Target, extra: &[String]) -> Option<String> {
    let wclass = t.wclass.to_lowercase();
    let name = t.name.as_str();
    if name.is_empty() || is_browser(name, &wclass) || is_terminal(name, &wclass) || titles_matter(name, &wclass) {
        return None;
    }
    if !matches!(t.class, Class::Other | Class::Testing) {
        return None;
    }
    let listed = |set: &[&str]| [name, wclass.as_str()].into_iter().find_map(|n| set.iter().find(|a| is_one_of(&[**a], n)).map(|a| a.to_string()));
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    listed(APPS).or_else(|| listed(&extra)).or_else(|| (t.class == Class::Testing && t.project.is_some()).then(|| name.to_string()))
}

#[derive(Serialize, Deserialize, Default)]
struct Settings {
    apps: Vec<String>,
}

fn settings_file(dir: &Path) -> PathBuf {
    dir.join(SETTINGS_FILE)
}

/// What the person added, cleaned the way the lists are written. None while frames are off.
fn apps_on() -> Option<Vec<String>> {
    APPS_ON.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn clean(apps: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out: Vec<String> = apps.iter().map(|a| normalize(a.trim())).filter(|a| !a.is_empty() && a.len() <= 100 && seen.insert(a.clone())).collect();
    out.truncate(MAX_EXTRA);
    out
}

fn set(dir: &Path, apps: Option<Vec<String>>) {
    let apps = apps.map(clean);
    let file = settings_file(dir);
    let stored = match &apps {
        Some(a) => serde_json::to_string(&Settings { apps: a.clone() }).map_err(std::io::Error::from).and_then(|s| fs::write(&file, s)),
        None => fs::remove_file(&file).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }),
    };
    if let Err(e) = stored {
        diag!("kairosd: could not save {SETTINGS_FILE}: {e}");
    }
    *APPS_ON.lock().unwrap_or_else(|e| e.into_inner()) = apps;
}

/// Picks up whether frames were on when kairosd last ran.
pub fn init(dir: &Path) {
    let apps = fs::read_to_string(settings_file(dir)).ok().and_then(|s| serde_json::from_str::<Settings>(&s).ok()).map(|s| clean(s.apps));
    *APPS_ON.lock().unwrap_or_else(|e| e.into_inner()) = apps;
}

#[derive(Deserialize)]
struct Answer {
    on: bool,
    #[serde(default)]
    apps: Vec<String>,
}

enum Fail {
    Retry(String),
    Rejected,
}

fn ask(acct: &Account, client: &reqwest::blocking::Client) -> Result<Option<Vec<String>>, Fail> {
    let url = format!("{}/api/v1/frames", acct.server.trim_end_matches('/'));
    let res = client.get(&url).bearer_auth(&acct.token).send().map_err(|e| Fail::Retry(e.to_string()))?;
    match res.status() {
        StatusCode::OK => {
            let a: Answer = res.json().map_err(|e| Fail::Retry(format!("unreadable answer: {e}")))?;
            Ok(a.on.then_some(a.apps))
        }
        StatusCode::UNAUTHORIZED => Err(Fail::Rejected),
        // A server from before frames: they stay off.
        StatusCode::NOT_FOUND => Ok(None),
        s => Err(Fail::Retry(format!("server answered {s}"))),
    }
}

fn poll(dir: PathBuf) {
    let mut client = match Fresh::new(http::client) {
        Ok(c) => c,
        Err(e) => return diag!("kairosd: frames disabled: {e}"),
    };
    let mut halted: Option<Account> = None;
    let mut told: Option<String> = None;
    let mut wait = POLL_FIRST;
    loop {
        thread::sleep(wait);
        wait = POLL_EVERY;
        let Some(acct) = account::load(&dir) else {
            set(&dir, None);
            continue;
        };
        if halted.as_ref() == Some(&acct) {
            continue;
        }
        match ask(&acct, client.get()) {
            Ok(apps) => {
                set(&dir, apps);
                told = None;
            }
            Err(Fail::Retry(e)) => {
                if told.as_ref() != Some(&e) {
                    diag!("kairosd: frames settings failed: {e}, trying again in {}s", POLL_EVERY.as_secs());
                }
                client.mark();
                told = Some(e);
            }
            Err(Fail::Rejected) => {
                set(&dir, None);
                halted = Some(acct);
            }
        }
    }
}

fn day_dir(dir: &Path, ts: f64) -> PathBuf {
    let day = Local.timestamp_opt(ts as i64, 0).single().map_or_else(|| "unknown".into(), |t| t.format("%Y-%m-%d").to_string());
    dir.join(DIR).join(day)
}

/// Writes the picture as a JPEG named by its blake3, which is what goes into the log.
fn keep(dir: &Path, ts: f64, img: &Image) -> Result<String> {
    let mut jpg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpg, QUALITY).encode(&img.rgb, img.w as u16, img.h as u16, jpeg_encoder::ColorType::Rgb)?;
    let hash = blake3::hash(&jpg).to_hex().to_string();
    let day = day_dir(dir, ts);
    fs::create_dir_all(&day)?;
    let file = day.join(format!("{hash}.jpg"));
    let tmp = file.with_extension("tmp");
    fs::write(&tmp, &jpg)?;
    fs::rename(&tmp, &file)?;
    Ok(hash)
}

/// Days older than `KEEP_DAYS` go.
fn prune(dir: &Path, today: NaiveDate) {
    let Ok(days) = fs::read_dir(dir.join(DIR)) else { return };
    for d in days.flatten() {
        let name = d.file_name().to_string_lossy().into_owned();
        let old = NaiveDate::parse_from_str(&name, "%Y-%m-%d").map_or(name == "unknown", |day| (today - day).num_days() > KEEP_DAYS);
        if old {
            let _ = fs::remove_dir_all(d.path());
        }
    }
}

type Capture = fn(&str, u64, u32) -> Result<Option<Image>>;

struct Taker {
    dir: PathBuf,
    capture: Capture,
    seen: VecDeque<(u64, Image)>,
    told: Option<String>,
    pruned: f64,
}

impl Taker {
    fn tick(&mut self, status: &Shared, tx: &Sender<Msg>, ts: f64) -> bool {
        let Some(extra) = apps_on() else {
            self.seen.clear();
            return true;
        };
        if ts - self.pruned > 3600.0 {
            prune(&self.dir, Local::now().date_naive());
            self.pruned = ts;
        }
        let (paused, backend) = status.read().map(|s| (s.paused_until.is_some_and(|u| u > ts), s.focus)).unwrap_or((true, "none"));
        if paused || ts - last_input() > INPUT_WITHIN {
            return true;
        }
        let Some(t) = target() else { return true };
        let Some(app) = pick(&t, &extra) else { return true };
        let img = match (self.capture)(backend, t.window, t.pid) {
            Ok(Some(img)) => img,
            Ok(None) => return true,
            Err(e) => {
                let e = format!("{e:#}");
                if self.told.as_ref() != Some(&e) {
                    diag!("kairosd: could not take a frame: {e}");
                }
                self.told = Some(e);
                return true;
            }
        };
        self.told = None;
        let change = self.seen.iter().find(|(w, _)| *w == t.window).and_then(|(_, before)| change(before, &img));
        let hash = if change == Some(0.0) {
            None
        } else {
            match keep(&self.dir, ts, &img) {
                Ok(h) => Some(h),
                Err(e) => {
                    diag!("kairosd: could not keep a frame: {e:#}");
                    return true;
                }
            }
        };
        self.seen.retain(|(w, _)| *w != t.window);
        self.seen.push_front((t.window, img));
        self.seen.truncate(REMEMBER);
        tx.send(Msg::Event(Event::new(ts, t.project, Kind::Frame { app, change, hash }))).is_ok()
    }
}

pub fn spawn(dir: PathBuf, status: Shared, tx: Sender<Msg>) {
    let polled = dir.clone();
    thread::spawn(move || poll(polled));
    thread::spawn(move || {
        let mut taker = Taker { dir, capture: platform::capture, seen: VecDeque::new(), told: None, pruned: 0.0 };
        loop {
            let t = now();
            thread::sleep(Duration::from_secs_f64(EVERY - t.rem_euclid(EVERY)));
            if !taker.tick(&status, &tx, now()) {
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str, wclass: &str, class: Class, project: Option<&str>) -> Target {
        Target { window: 1, pid: 2, name: name.into(), wclass: wclass.into(), class, project: project.map(Into::into) }
    }

    #[test]
    fn listed_apps_added_apps_and_project_programs_are_picked() {
        assert_eq!(pick(&t("blender", "Blender", Class::Other, None), &[]), Some("blender".into()));
        assert_eq!(pick(&t("gimp-2.10", "Gimp-2.10", Class::Other, None), &[]), Some("gimp".into()));
        assert_eq!(pick(&t("inkscape", "org.inkscape.Inkscape", Class::Testing, Some("art")), &[]), Some("inkscape".into()));
        assert_eq!(pick(&t("solvespace", "SolveSpace", Class::Other, None), &["solvespace".into()]), Some("solvespace".into()));
        assert_eq!(pick(&t("python3", "pygame", Class::Testing, Some("game")), &[]), Some("python3".into()));
        assert_eq!(pick(&t("solvespace", "SolveSpace", Class::Other, None), &[]), None);
        assert_eq!(pick(&t("python3", "pygame", Class::Testing, None), &[]), None);
    }

    #[test]
    fn browsers_terminals_editors_and_agent_apps_never_are_even_when_added() {
        let added: Vec<String> = ["firefox", "kitty", "code", "codex", "godot", "google-chrome"].map(String::from).to_vec();
        for (name, wclass) in [("firefox", "firefox"), ("kitty", "kitty"), ("code", "Code"), ("codex", "Codex"), ("godot", "Godot"), ("chrome", "google-chrome")] {
            for class in [Class::Other, Class::Testing] {
                assert_eq!(pick(&t(name, wclass, class, Some("p")), &added), None, "{name}");
            }
        }
        assert_eq!(pick(&t("blender", "Blender", Class::Editor, None), &[]), None);
        assert_eq!(pick(&t("blender", "Blender", Class::Docs, None), &[]), None);
    }

    #[test]
    fn shrinking_averages_and_swaps_bgr() {
        let w = MAX_W * 2;
        let mut px = vec![0u8; (w * 2 * 4) as usize];
        for (i, p) in px.chunks_exact_mut(4).enumerate() {
            let v = if i % 2 == 0 { 10 } else { 30 };
            p.copy_from_slice(&[v, 100, 200, 255]);
        }
        let img = shrink(&px, w, 2, (w * 4) as usize, true);
        assert_eq!((img.w, img.h), (MAX_W, 1));
        assert_eq!(&img.rgb[..3], &[200, 100, 20]);
        let small = shrink(&px[..16], 2, 2, 8, false);
        assert_eq!((small.w, small.h, &small.rgb[..6]), (2, 2, &[10, 100, 200, 30, 100, 200][..]));
    }

    #[test]
    fn change_counts_pixels_that_really_moved() {
        let a = Image { w: 4, h: 1, rgb: vec![0; 12] };
        let mut b = a.clone();
        b.rgb[0] = PIXEL_STEP - 1;
        assert_eq!(change(&a, &b), Some(0.0));
        b.rgb[4] = PIXEL_STEP;
        assert_eq!(change(&a, &b), Some(0.25));
        assert_eq!(change(&a, &Image { w: 2, h: 2, rgb: vec![0; 12] }), None);
    }

    #[test]
    fn pictures_are_named_by_their_hash_and_old_days_go() {
        let dir = std::env::temp_dir().join(format!("kairos-frames-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let img = Image { w: 8, h: 8, rgb: vec![128; 192] };
        let ts = 1_800_000_000.0;
        let hash = keep(&dir, ts, &img).unwrap();
        let file = day_dir(&dir, ts).join(format!("{hash}.jpg"));
        assert_eq!(blake3::hash(&fs::read(&file).unwrap()).to_hex().to_string(), hash);
        let day = Local.timestamp_opt(ts as i64, 0).unwrap().date_naive();
        prune(&dir, day + chrono::Days::new(KEEP_DAYS as u64));
        assert!(file.exists());
        prune(&dir, day + chrono::Days::new(KEEP_DAYS as u64 + 1));
        assert!(!file.exists());
    }

    // The settings, the window in front and the last input are process-wide.
    static SHARED: Mutex<()> = Mutex::new(());

    fn picture(v: u8) -> Image {
        Image { w: 4, h: 4, rgb: vec![v; 48] }
    }

    static SHOWN: Mutex<u8> = Mutex::new(0);

    fn fake(_: &str, _: u64, _: u32) -> Result<Option<Image>> {
        Ok(Some(picture(*SHOWN.lock().unwrap())))
    }

    #[test]
    fn frames_are_taken_only_while_on_with_input_and_a_listed_app_in_front() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("kairos-frames-tick-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let status = crate::status::shared();
        status.write().unwrap().focus = "hyprland";
        let (tx, rx) = std::sync::mpsc::channel();
        let mut taker = Taker { dir: dir.clone(), capture: fake, seen: VecDeque::new(), told: None, pruned: 0.0 };
        let ts = 1_800_000_000.0;
        let mut take = |at: f64| {
            assert!(taker.tick(&status, &tx, at));
            rx.try_recv().ok().map(|m| match m {
                Msg::Event(Event { kind: Kind::Frame { app, change, hash }, project, .. }) => (app, change, hash, project),
                _ => panic!("not a frame"),
            })
        };
        set_target(Some(t("blender", "Blender", Class::Testing, Some("cube"))));
        saw_input(ts);
        set(&dir, None);
        assert_eq!(take(ts), None, "off");
        set(&dir, Some(vec![]));
        let (app, change, hash, project) = take(ts + 1.0).unwrap();
        assert_eq!((app.as_str(), change, project.as_deref()), ("blender", None, Some("cube")));
        assert!(day_dir(&dir, ts).join(format!("{}.jpg", hash.unwrap())).exists());
        let (_, change, hash, _) = take(ts + 2.0).unwrap();
        assert_eq!((change, hash), (Some(0.0), None), "nothing changed, nothing kept");
        *SHOWN.lock().unwrap() = 200;
        let (_, change, hash, _) = take(ts + 3.0).unwrap();
        assert_eq!(change, Some(1.0));
        assert!(hash.is_some());
        assert_eq!(take(ts + INPUT_WITHIN + 1.0), None, "no input for a while");
        status.write().unwrap().paused_until = Some(ts + 100.0);
        assert_eq!(take(ts + 5.0), None, "paused");
        status.write().unwrap().paused_until = None;
        set_target(Some(t("kitty", "kitty", Class::Other, None)));
        assert_eq!(take(ts + 6.0), None, "a terminal");
        set_target(None);
        assert_eq!(take(ts + 7.0), None, "nothing in front");
        set(&dir, None);
    }

    #[test]
    fn added_apps_are_cleaned_and_capped() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("kairos-frames-set-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut many: Vec<String> = vec![" SolveSpace.exe ".into(), "".into(), "Clip Studio".into()];
        many.extend((0..60).map(|i| format!("app{i}")));
        set(&dir, Some(many));
        let apps = apps_on().unwrap();
        assert_eq!(&apps[..2], &["solvespace", "clip-studio"]);
        assert_eq!(apps.len(), MAX_EXTRA);
        *APPS_ON.lock().unwrap() = None;
        init(&dir);
        assert_eq!(apps_on().unwrap().len(), MAX_EXTRA);
        set(&dir, None);
        assert!(apps_on().is_none() && !settings_file(&dir).exists());
    }
}
