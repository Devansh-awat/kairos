//! `kairos remote add HOST` and `kairos remote remove NAME`: the machines in remotes.json (kairos_core::remote), whose
//! ssh and mosh logins a terminal here is classed by.

use anyhow::{bail, Result};

/// A host name that's safe in file names, service names and ssh's command line.
fn plain_host(h: &str) -> bool {
    !h.is_empty() && !h.starts_with('-') && h.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
}

fn ask(question: &str) -> String {
    use std::io::{BufRead, Write};
    print!("{question} ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

fn yes(question: &str) -> bool {
    !ask(&format!("{question} [Y/n]")).to_ascii_lowercase().starts_with('n')
}

/// `kairos remote add HOST...` and `kairos remote remove NAME...`.
pub fn command(args: &[String]) -> Result<()> {
    match args.split_first() {
        Some((verb, names)) if verb == "add" && !names.is_empty() => add(names),
        Some((verb, names)) if verb == "remove" && !names.is_empty() => {
            for n in names {
                let mut all = kairos_core::remote::load();
                if let Some(r) = all.iter().find(|r| &r.name == n) {
                    let _ = std::fs::remove_dir_all(&r.mount);
                }
                all.retain(|r| &r.name != n);
                std::fs::write(kairos_core::paths::data_dir().join("remotes.json"), serde_json::to_string_pretty(&all)? + "\n")?;
            }
            restart_daemon();
            Ok(())
        }
        _ => bail!("usage: kairos remote add HOST... | kairos remote remove NAME..."),
    }
}

fn add(hosts: &[String]) -> Result<()> {
    let mut done = 0;
    for host in hosts {
        if !plain_host(host) {
            println!("Skipped {host:?}: give a host name from your ssh config, or user@host.");
            continue;
        }
        println!("Setting up {host}...");
        let out = std::process::Command::new("ssh")
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host, "uname -s; printf '%s\\n' \"$HOME\"; pgrep -x kairosd >/dev/null && echo kairosd"])
            .output()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = text.lines();
        let (Some(os), Some(home)) = (lines.next(), lines.next()) else {
            println!("  Couldn't sign in to {host} without a password prompt, so it was skipped.");
            continue;
        };
        if os != "Linux" {
            println!("  {host} runs {os}; only Linux servers can be counted for now.");
            continue;
        }
        if lines.next() == Some("kairosd") && yes(&format!("  Kairos also runs on {host} and would count the same agent time again. Stop it there?")) {
            let stopped = std::process::Command::new("ssh").args([host, "systemctl --user disable --now kairosd"]).status().is_ok_and(|s| s.success());
            if !stopped {
                println!("  Couldn't stop it; stop kairosd on {host} yourself.");
            }
        }
        // kairosd keeps a copy of the agents' logs there here (see the agent's `remote::sync`).
        let mount = kairos_core::paths::data_dir().join("remotes").join(host);
        kairos_core::remote::save(kairos_core::remote::Remote { name: host.clone(), ssh: host.clone(), home: home.into(), mount })?;
        println!("  {host} is set up: ssh and mosh sessions to it count from now on.");
        done += 1;
    }
    if done > 0 {
        restart_daemon();
    }
    Ok(())
}

fn restart_daemon() {
    if let (Some(pid), Ok(dir)) = (crate::install::daemon_pid(), crate::install::install_dir()) {
        let _ = crate::install::restart(&dir.join(crate::install::exe("kairosd")), pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_host_names_reach_ssh() {
        assert!(!plain_host("-oProxyCommand=x") && !plain_host("a b") && plain_host("ada@box.lan"));
    }
}
