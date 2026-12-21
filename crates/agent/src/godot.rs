use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::godot::{self, Outcome, Removed};

use crate::diag::diag;

const READY_RETRY: Duration = Duration::from_secs(30);
/// How often to look again at a project Godot still has open.
const TICK: Duration = Duration::from_secs(20);
const FAILED_RETRY: Duration = Duration::from_secs(600);

enum Cmd {
    Saw(PathBuf),
    SetEnabled(bool),
    #[cfg(test)]
    Sync(Sender<()>),
}

#[derive(Clone)]
pub struct Handle {
    tx: Sender<Cmd>,
}

impl Handle {
    pub fn saw(&self, dir: PathBuf) {
        let _ = self.tx.send(Cmd::Saw(dir));
    }

    pub fn set_enabled(&self, on: bool) {
        let _ = self.tx.send(Cmd::SetEnabled(on));
    }

    /// Waits for the commands sent so far, then for one look at the projects waiting on Godot.
    #[cfg(test)]
    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Cmd::Sync(tx)).is_ok() {
            let _ = rx.recv();
        }
    }
}

type Check = Box<dyn Fn(&Path) -> bool + Send>;

pub fn spawn(data: PathBuf) -> Handle {
    spawn_with(data, Box::new(godot::ready), Box::new(crate::platform::godot_holds), TICK)
}

fn spawn_with(data: PathBuf, ready_check: Check, busy: Check, every: Duration) -> Handle {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new().name("godot-addon".into()).spawn(move || run(data, rx, ready_check, busy, every));
    Handle { tx }
}

/// Godot keeps the project settings it loaded and saves them back over project.godot (it does once right after it
/// opens a project), so a project seen in Godot waits until no Godot has it open before Kairos changes it.
struct Worker {
    data: PathBuf,
    on: bool,
    handled: HashSet<PathBuf>,
    waiting: Vec<PathBuf>,
    failed: HashMap<PathBuf, Instant>,
    removing: bool,
    not_ready_at: Option<Instant>,
    ready_check: Check,
    busy: Check,
}

impl Worker {
    fn new(data: PathBuf, ready_check: Check, busy: Check) -> Self {
        let on = godot::enabled(&data);
        let removing = !on && !godot::load(&data).is_empty();
        Self { data, on, handled: HashSet::new(), waiting: Vec::new(), failed: HashMap::new(), removing, not_ready_at: None, ready_check, busy }
    }

    fn pending(&self) -> bool {
        self.removing || (self.on && !self.waiting.is_empty())
    }

    fn saw(&mut self, dir: PathBuf) {
        if !self.on || self.handled.contains(&dir) || self.waiting.contains(&dir) {
            return;
        }
        if self.failed.get(&dir).is_some_and(|at| at.elapsed() < FAILED_RETRY) {
            return;
        }
        if self.not_ready_at.is_some_and(|at| at.elapsed() < READY_RETRY) {
            return;
        }
        if !(self.ready_check)(&self.data) {
            self.not_ready_at = Some(Instant::now());
            return;
        }
        self.not_ready_at = None;
        self.waiting.push(dir);
    }

    fn tick(&mut self) {
        if self.removing {
            self.remove();
        }
        if !self.on {
            return;
        }
        for dir in std::mem::take(&mut self.waiting) {
            if (self.busy)(&dir) {
                self.waiting.push(dir);
            } else if (self.ready_check)(&self.data) {
                self.add(dir);
            }
        }
    }

    fn add(&mut self, dir: PathBuf) {
        match godot::ensure_addon(&self.data, &dir) {
            Ok(Outcome::Added) => {
                diag!("kairosd: added Godot Super-Wakatime to {} (starts next time Godot opens it)", dir.display());
                self.handled.insert(dir);
            }
            Ok(Outcome::AlreadyThere | Outcome::AlreadyRecorded) => {
                self.handled.insert(dir);
            }
            Ok(Outcome::Unparseable) => {
                diag!("kairosd: skipped {} (project.godot is not a Godot 4 config Kairos can edit safely)", dir.display());
                self.handled.insert(dir);
            }
            Ok(Outcome::OldGodot) => {
                diag!("kairosd: skipped {} (Godot Super-Wakatime needs Godot 4.3 or newer)", dir.display());
                self.handled.insert(dir);
            }
            Ok(Outcome::Skipped) => {}
            Err(e) => {
                diag!("kairosd: could not add Godot Super-Wakatime to {}: {e:#}", dir.display());
                self.failed.insert(dir, Instant::now());
            }
        }
    }

    fn remove(&mut self) {
        let before = godot::load(&self.data).len();
        let busy = &self.busy;
        match godot::remove_all(&self.data, |p| busy(p)) {
            Removed::All => {
                self.removing = false;
                if godot::load(&self.data).len() < before {
                    diag!("kairosd: removed Godot Super-Wakatime from projects Kairos added it to (setting turned off)");
                }
            }
            Removed::Busy => self.removing = true,
            Removed::Failed => {
                self.removing = false;
                diag!("kairosd: could not remove Godot Super-Wakatime from every project Kairos added it to");
            }
        }
    }

    fn set_enabled(&mut self, on: bool) {
        godot::set_enabled(&self.data, on);
        if !on {
            self.on = false;
            self.handled.clear();
            self.waiting.clear();
            self.failed.clear();
            self.not_ready_at = None;
            if !godot::load(&self.data).is_empty() {
                self.remove();
            }
        } else if !self.on {
            self.on = true;
            self.removing = false;
            self.handled.clear();
            self.failed.clear();
            self.not_ready_at = None;
        }
    }
}

fn run(data: PathBuf, rx: Receiver<Cmd>, ready_check: Check, busy: Check, every: Duration) {
    let mut worker = Worker::new(data, ready_check, busy);
    worker.tick();
    let mut last_tick = Instant::now();
    loop {
        let cmd = if worker.pending() {
            match rx.recv_timeout(every.saturating_sub(last_tick.elapsed())) {
                Ok(cmd) => Some(cmd),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => return,
            }
        };
        match cmd {
            Some(Cmd::Saw(dir)) => worker.saw(dir),
            Some(Cmd::SetEnabled(on)) => worker.set_enabled(on),
            #[cfg(test)]
            Some(Cmd::Sync(done)) => {
                worker.tick();
                last_tick = Instant::now();
                let _ = done.send(());
            }
            None => {}
        }
        // Godot in front sends a sighting every few seconds, so the look can't wait for a quiet channel.
        if worker.pending() && last_tick.elapsed() >= every {
            worker.tick();
            last_tick = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use super::*;

    const PROJECT: &str = "config_version=5\n\n[application]\n\nconfig/name=\"Game\"\nconfig/features=PackedStringArray(\"4.5\")\n";

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let dir = std::env::temp_dir().join(format!("kairos-agent-godot-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn off_removes_only_kairos_added_addons_and_on_adds_again() {
        let t = Temp::new("toggle");
        let data = t.0.join("data");
        let managed = t.0.join("managed");
        let manual = t.0.join("manual");
        let unseen = t.0.join("unseen");
        for dir in [&managed, &manual, &unseen] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("project.godot"), PROJECT).unwrap();
        }
        fs::create_dir_all(manual.join("addons").join(godot::ADDON_DIR)).unwrap();
        fs::write(manual.join("addons").join(godot::ADDON_DIR).join("plugin.cfg"), "mine").unwrap();

        let h = spawn_with(data.clone(), Box::new(|_| true), Box::new(|_| false), TICK);
        assert!(godot::enabled(&data), "default is on");

        h.saw(managed.clone());
        h.saw(manual.clone());
        h.flush();
        assert!(managed.join("addons").join(godot::ADDON_DIR).is_dir());
        assert!(fs::read_to_string(managed.join("project.godot")).unwrap().contains(godot::PLUGIN_CFG));
        assert_eq!(fs::read_to_string(manual.join("addons").join(godot::ADDON_DIR).join("plugin.cfg")).unwrap(), "mine");

        // Turn off: removes Kairos-added addon, leaves manual addon untouched, ignores new projects.
        h.set_enabled(false);
        h.saw(unseen.clone());
        h.flush();
        assert!(!godot::enabled(&data));
        assert!(!managed.join("addons").exists());
        assert_eq!(fs::read_to_string(managed.join("project.godot")).unwrap(), PROJECT);
        assert!(godot::load(&data).is_empty());
        assert_eq!(fs::read_to_string(manual.join("addons").join(godot::ADDON_DIR).join("plugin.cfg")).unwrap(), "mine");
        assert!(!unseen.join("addons").exists());

        // Turn back on: next time Godot is seen on managed, it adds the addon again.
        h.set_enabled(true);
        h.saw(managed.clone());
        h.flush();
        assert!(godot::enabled(&data));
        assert!(managed.join("addons").join(godot::ADDON_DIR).is_dir());
        assert!(fs::read_to_string(managed.join("project.godot")).unwrap().contains(godot::PLUGIN_CFG));
    }

    #[test]
    fn a_project_godot_has_open_waits_until_godot_lets_it_go() {
        let t = Temp::new("open");
        let data = t.0.join("data");
        let game = t.0.join("game");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("project.godot"), PROJECT).unwrap();
        let open = Arc::new(AtomicBool::new(true));
        let held = open.clone();
        let h = spawn_with(data.clone(), Box::new(|_| true), Box::new(move |_| held.load(Ordering::SeqCst)), TICK);

        h.saw(game.clone());
        h.flush();
        assert!(!game.join("addons").exists());
        assert_eq!(fs::read_to_string(game.join("project.godot")).unwrap(), PROJECT);

        open.store(false, Ordering::SeqCst);
        h.flush();
        assert!(game.join("addons").join(godot::ADDON_DIR).is_dir());
        assert!(fs::read_to_string(game.join("project.godot")).unwrap().contains(godot::PLUGIN_CFG));

        // Turned off while Godot has it open again: the addon stays until Godot closes it.
        open.store(true, Ordering::SeqCst);
        h.set_enabled(false);
        h.flush();
        assert!(game.join("addons").join(godot::ADDON_DIR).is_dir());
        assert_eq!(godot::load(&data).len(), 1);

        open.store(false, Ordering::SeqCst);
        h.flush();
        assert!(!game.join("addons").exists());
        assert_eq!(fs::read_to_string(game.join("project.godot")).unwrap(), PROJECT);
        assert!(godot::load(&data).is_empty());
    }

    #[test]
    fn the_timer_looks_again_while_sightings_keep_coming_and_when_none_do() {
        let t = Temp::new("timer");
        let data = t.0.join("data");
        let (busy_game, quiet_game) = (t.0.join("busy"), t.0.join("quiet"));
        for dir in [&busy_game, &quiet_game] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("project.godot"), PROJECT).unwrap();
        }
        let open = Arc::new(AtomicBool::new(true));
        let held = open.clone();
        let h = spawn_with(data.clone(), Box::new(|_| true), Box::new(move |_| held.load(Ordering::SeqCst)), Duration::from_millis(50));
        let added = |dir: &Path| dir.join("addons").join(godot::ADDON_DIR).is_dir();
        let until = |done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() && start.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(10));
            }
            done()
        };

        // Godot in front sends a sighting every few seconds; the look still happens on time.
        for _ in 0..20 {
            h.saw(busy_game.clone());
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!added(&busy_game));
        open.store(false, Ordering::SeqCst);
        let start = Instant::now();
        while !added(&busy_game) && start.elapsed() < Duration::from_secs(5) {
            h.saw(busy_game.clone());
            thread::sleep(Duration::from_millis(10));
        }
        assert!(added(&busy_game));

        // Nothing comes in after one sighting.
        open.store(true, Ordering::SeqCst);
        h.saw(quiet_game.clone());
        thread::sleep(Duration::from_millis(120));
        assert!(!added(&quiet_game));
        open.store(false, Ordering::SeqCst);
        assert!(until(&|| added(&quiet_game)));
    }

    #[test]
    fn readiness_counts_when_godot_lets_go_not_when_it_was_seen() {
        let t = Temp::new("ready-late");
        let data = t.0.join("data");
        let game = t.0.join("game");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("project.godot"), PROJECT).unwrap();
        let ready = Arc::new(AtomicBool::new(true));
        let open = Arc::new(AtomicBool::new(true));
        let (r, o) = (ready.clone(), open.clone());
        let h = spawn_with(data.clone(), Box::new(move |_| r.load(Ordering::SeqCst)), Box::new(move |_| o.load(Ordering::SeqCst)), TICK);

        h.saw(game.clone());
        h.flush();
        // `kairos wakatime off` while Godot is open: the addon would ask for a key, so it doesn't go in.
        ready.store(false, Ordering::SeqCst);
        open.store(false, Ordering::SeqCst);
        h.flush();
        assert!(!game.join("addons").exists());

        ready.store(true, Ordering::SeqCst);
        h.saw(game.clone());
        h.flush();
        assert!(game.join("addons").join(godot::ADDON_DIR).is_dir());
    }
}
