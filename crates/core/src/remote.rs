//! Machines the person works on over ssh or mosh, from a terminal here. Kairos can't see the processes there, so while a
//! terminal window shows such a session it asks the machine over ssh which programs the session runs (see the agent's
//! `remote`), and it reads the agents' logs through the machine's home mounted here (sshfs, `rclone nfsmount`), the way
//! WSL homes are read through `\\wsl$`. Everything else (the window in front, presence) is this device's own.
//!
//! Each machine is a line of `remotes.json` in the data folder:
//! `[{"name": "box", "ssh": "box", "home": "/home/ada", "mount": "/Users/ada/mnt/box"}]`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The variable `kairos ssh` and `kairos mosh` give a session, which names it on both machines.
pub const LINK: &str = "KAIROS_LINK";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Remote {
    pub name: String,
    /// What `ssh` is given to reach the machine: a host from ~/.ssh/config or user@host.
    pub ssh: String,
    /// The home folder there, where the agents keep their logs.
    pub home: String,
    /// Where that home is mounted here.
    pub mount: PathBuf,
}

pub fn load() -> Vec<Remote> {
    load_from(&crate::paths::data_dir().join("remotes.json"))
}

/// Puts `r` in remotes.json in place of one with its name.
pub fn save(r: Remote) -> anyhow::Result<()> {
    let file = crate::paths::data_dir().join("remotes.json");
    let mut all = load_from(&file);
    all.retain(|o| o.name != r.name);
    all.push(r);
    std::fs::write(&file, serde_json::to_string_pretty(&all)? + "\n")?;
    Ok(())
}

fn load_from(file: &Path) -> Vec<Remote> {
    std::fs::read_to_string(file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

impl Remote {
    /// The folder here for the absolute path `there` on the machine, when it's inside the mounted home.
    pub fn local(&self, there: &str) -> Option<PathBuf> {
        let rest = Path::new(there).strip_prefix(self.home.trim_end_matches('/')).ok()?;
        Some(self.mount.join(rest))
    }
}

/// A new session's link: random, so nobody can guess another's.
pub fn new_link() -> String {
    let mut b = [0u8; 12];
    getrandom::fill(&mut b).expect("random bytes");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A link as `new_link` makes them, so a value read off a process can go into a command safely.
pub fn is_link(s: &str) -> bool {
    s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_in_the_home_map_into_the_mount() {
        let r = Remote { name: "box".into(), ssh: "box".into(), home: "/home/ada/".into(), mount: PathBuf::from("/m/box") };
        assert_eq!(r.local("/home/ada/code/app"), Some(PathBuf::from("/m/box/code/app")));
        assert_eq!(r.local("/home/ada"), Some(PathBuf::from("/m/box")));
        assert_eq!(r.local("/home/adam/x"), None, "whole names only");
        assert_eq!(r.local("/srv/x"), None);
    }

    #[test]
    fn links_are_24_lowercase_hex() {
        let l = new_link();
        assert!(is_link(&l), "{l}");
        assert_ne!(l, new_link());
        assert!(!is_link("abc; rm -rf ~"));
        assert!(!is_link(&l.to_uppercase()));
    }

    #[test]
    fn a_missing_or_broken_file_is_no_remotes() {
        let dir = std::env::temp_dir().join(format!("kairos-remotes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("remotes.json");
        assert!(load_from(&f).is_empty());
        std::fs::write(&f, "not json").unwrap();
        assert!(load_from(&f).is_empty());
        std::fs::write(&f, r#"[{"name":"b","ssh":"u@b","home":"/home/u","mount":"/m"}]"#).unwrap();
        assert_eq!(load_from(&f)[0].ssh, "u@b");
    }
}
