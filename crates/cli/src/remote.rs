//! `kairos ssh` and `kairos mosh`: a session on a machine in remotes.json, named by a link both machines can see
//! (kairos_core::remote).

use anyhow::{bail, Context, Result};
use kairos_core::remote::{new_link, LINK};

/// Starts ssh or mosh with a new link in this end's environment and in the far end's login.
#[cfg(unix)]
pub fn run(cmd: &str, args: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let link = new_link();
    let mut c = std::process::Command::new(cmd);
    c.env(LINK, &link);
    if cmd == "ssh" {
        c.args(ssh_args(args, &link, has_remote_command));
    } else {
        c.arg(format!("--server=env {LINK}={link} mosh-server")).args(args);
    }
    let err = c.exec();
    bail!("couldn't start {cmd}: {err}");
}

/// sshd passes on only the variables its config accepts, and most accept none, so the link goes in as the start of the
/// command the login runs: the person's command after it is read by their shell as it would have been.
fn ssh_args(args: &[String], link: &str, remote_command: impl Fn(&[String]) -> bool) -> Vec<String> {
    const TAKES_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";
    const NO_SHELL: &str = "NWOGVQT";
    let mut host = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            host = (i + 1 < args.len()).then_some(i + 1);
            break;
        }
        if let Some(flags) = a.strip_prefix('-').filter(|f| !f.is_empty()) {
            for (j, f) in flags.char_indices() {
                if NO_SHELL.contains(f) {
                    // A forward, a control command, a config dump or no terminal: nobody types in it.
                    return args.to_vec();
                }
                if TAKES_VALUE.contains(f) {
                    if j + 1 == flags.len() {
                        i += 1;
                    }
                    break;
                }
            }
            i += 1;
            continue;
        }
        host = Some(i);
        break;
    }
    let Some(h) = host else { return args.to_vec() };
    if remote_command(&args[..=h]) {
        return args.to_vec();
    }
    let set = format!("export {LINK}={link};");
    let mut out = args.to_vec();
    if h + 1 == args.len() {
        // What sshd runs when there's no command, with a terminal as it would have given one.
        out.insert(h, "-t".into());
        out.push(format!("{set} exec \"$SHELL\" -l"));
    } else {
        out.insert(h + 1, set);
    }
    out
}

/// Whether the ssh config already gives the host a command to run, which ssh won't combine with one on the command line.
fn has_remote_command(args: &[String]) -> bool {
    let Ok(out) = std::process::Command::new("ssh").arg("-G").args(args).output() else { return false };
    String::from_utf8_lossy(&out.stdout).lines().any(|l| l.starts_with("remotecommand "))
}

/// The line that makes plain `ssh` and `mosh` in this shell start linked sessions (true: fish).
fn alias_line(fish: bool) -> String {
    if fish { "alias ssh 'kairos ssh'; alias mosh 'kairos mosh' # kairos remote".into() } else { "alias ssh='kairos ssh' mosh='kairos mosh' # kairos remote".into() }
}

/// The hosts named in ~/.ssh/config, patterns left out.
fn config_hosts() -> Vec<String> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    hosts_in(&std::fs::read_to_string(home.join(".ssh/config")).unwrap_or_default())
}

/// A host name that's safe in file names, service names and ssh's command line.
fn plain_host(h: &str) -> bool {
    !h.is_empty() && !h.starts_with('-') && h.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
}

fn hosts_in(text: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("host")) {
            continue;
        }
        for h in words.take_while(|w| !w.starts_with('#')) {
            if plain_host(h) && !hosts.iter().any(|o| o == h) {
                hosts.push(h.to_string());
            }
        }
    }
    hosts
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

/// During install, with someone at the terminal: offers to set up the servers in ~/.ssh/config.
#[cfg(unix)]
pub fn offer() {
    let hosts = config_hosts();
    if hosts.is_empty() {
        return;
    }
    println!("\nKairos can count agents you run on a server over ssh or mosh (in tmux too). Your ssh config has: {}", hosts.join(", "));
    let picked = ask("Which do you run agents on? Type their names, or press Enter for none:");
    if !picked.is_empty() {
        let names: Vec<String> = picked.split([' ', ',']).filter(|n| !n.is_empty()).map(String::from).collect();
        if let Err(e) = add(&names, false) {
            println!("Servers weren't set up ({e:#}). Run kairos remote add HOST to try again.");
        }
    }
}

/// `kairos remote add HOST...` and `kairos remote remove NAME...`.
#[cfg(unix)]
pub fn command(args: &[String]) -> Result<()> {
    match args.split_first() {
        Some((verb, names)) if verb == "add" && !names.is_empty() => add(names, true),
        Some((verb, names)) if verb == "remove" && !names.is_empty() => {
            for n in names {
                unmount(n);
                let mut all = kairos_core::remote::load();
                all.retain(|r| &r.name != n);
                std::fs::write(kairos_core::paths::data_dir().join("remotes.json"), serde_json::to_string_pretty(&all)? + "\n")?;
            }
            if kairos_core::remote::load().is_empty() {
                crate::install::remove_line(&alias_line)?;
            }
            restart_daemon();
            Ok(())
        }
        _ => bail!("usage: kairos remote add HOST... | kairos remote remove NAME..."),
    }
}

#[cfg(unix)]
fn add(hosts: &[String], restart: bool) -> Result<()> {
    if which("rclone").is_none() {
        bail!("rclone is needed to read the agents' logs on the server; install it (brew install rclone, or your package manager)");
    }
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
        if lines.next() == Some("kairosd") {
            if yes(&format!("  Kairos also runs on {host} and would count the same agent time again. Stop it there?")) {
                let stopped = std::process::Command::new("ssh").args([host, "systemctl --user disable --now kairosd"]).status().is_ok_and(|s| s.success());
                if !stopped {
                    println!("  Couldn't stop it; stop kairosd on {host} yourself.");
                }
            }
        }
        let mount = kairos_core::paths::data_dir().join("mounts").join(host);
        std::fs::create_dir_all(&mount)?;
        self::mount(host, home, &mount)?;
        kairos_core::remote::save(kairos_core::remote::Remote { name: host.clone(), ssh: host.clone(), home: home.into(), mount })?;
        println!("  {host} is set up.");
        done += 1;
    }
    if done == 0 {
        return Ok(());
    }
    if yes("Make plain ssh and mosh count, by having them start through kairos (adds aliases to your shell)?") {
        let files = crate::install::add_line(&alias_line)?;
        if !files.is_empty() {
            println!("Added the aliases. Open a new terminal to use them.");
        }
    } else {
        println!("Use kairos ssh and kairos mosh to start sessions that count.");
    }
    if restart {
        restart_daemon();
    }
    Ok(())
}

fn which(program: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(program)).find(|p| p.is_file())
}

#[cfg(unix)]
fn restart_daemon() {
    if let (Some(pid), Ok(dir)) = (crate::install::daemon_pid(), crate::install::install_dir()) {
        let _ = crate::install::restart(&dir.join("kairosd"), pid);
    }
}

/// Mounts the server's home read-only, from now on and at every login. ssh gets its own connection (a shared one from the
/// person's config can go stale and hang the mount), and a dead one fails in about 30 s instead of rclone's 5 minutes.
#[cfg(target_os = "macos")]
fn mount(host: &str, home: &str, at: &std::path::Path) -> Result<()> {
    let rclone = which("rclone").expect("checked");
    let label = format!("dev.obayy.kairos.mount.{host}");
    let file = dirs::home_dir().context("no home folder")?.join(format!("Library/LaunchAgents/{label}.plist"));
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;");
    let args = [rclone.display().to_string(), "nfsmount".into(), format!(":sftp:{home}"), at.display().to_string(), "--sftp-ssh".into(), format!("ssh -o ControlPath=none -o ServerAliveInterval=10 -o ServerAliveCountMax=3 {host}"), "--dir-cache-time".into(), "3s".into(), "--timeout".into(), "30s".into(), "--contimeout".into(), "15s".into(), "--read-only".into()];
    let args: String = args.iter().map(|a| format!("<string>{}</string>", esc(a))).collect();
    std::fs::write(&file, format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Label</key><string>{label}</string><key>ProgramArguments</key><array>{args}</array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>30</integer><key>ProcessType</key><string>Background</string></dict></plist>
"#))?;
    let domain = format!("gui/{}", crate::install::output("id", &["-u"]).unwrap_or_default());
    let _ = std::process::Command::new("launchctl").args(["bootout", &format!("{domain}/{label}")]).stderr(std::process::Stdio::null()).status();
    if !std::process::Command::new("launchctl").args(["bootstrap", &domain, &file.display().to_string()]).status()?.success() {
        bail!("launchctl couldn't start the mount");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn unmount(host: &str) {
    let label = format!("dev.obayy.kairos.mount.{host}");
    let domain = format!("gui/{}", crate::install::output("id", &["-u"]).unwrap_or_default());
    let _ = std::process::Command::new("launchctl").args(["bootout", &format!("{domain}/{label}")]).stderr(std::process::Stdio::null()).status();
    if let Some(h) = dirs::home_dir() {
        let _ = std::fs::remove_file(h.join(format!("Library/LaunchAgents/{label}.plist")));
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn mount(host: &str, home: &str, at: &std::path::Path) -> Result<()> {
    let rclone = which("rclone").expect("checked");
    let unit = format!("kairos-mount-{host}.service");
    let dir = dirs::config_dir().context("no config folder")?.join("systemd/user");
    std::fs::create_dir_all(&dir)?;
    let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    std::fs::write(dir.join(&unit), format!("[Unit]\nDescription=Kairos: {host}'s home, for its agents' logs\n\n[Service]\nExecStart={} mount :sftp:{} {} --sftp-ssh {} --dir-cache-time 3s --timeout 30s --contimeout 15s --read-only\nRestart=always\nRestartSec=30\n\n[Install]\nWantedBy=default.target\n",
        q(&rclone.display().to_string()), q(home), q(&at.display().to_string()), q(&format!("ssh -o ControlPath=none -o ServerAliveInterval=10 -o ServerAliveCountMax=3 {host}"))))?;
    if !std::process::Command::new("systemctl").args(["--user", "enable", "--now", &unit]).status()?.success() {
        bail!("systemd couldn't start the mount");
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn unmount(host: &str) {
    let unit = format!("kairos-mount-{host}.service");
    let _ = std::process::Command::new("systemctl").args(["--user", "disable", "--now", &unit]).status();
    if let Some(d) = dirs::config_dir() {
        let _ = std::fs::remove_file(d.join("systemd/user").join(unit));
    }
}

/// For uninstall: takes away every mount and the aliases.
#[cfg(unix)]
pub fn remove_all() {
    for r in kairos_core::remote::load() {
        unmount(&r.name);
    }
    let _ = crate::install::remove_line(&alias_line);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Vec<String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        ssh_args(&args, "ab12", |_| false)
    }

    #[test]
    fn the_link_starts_the_command_or_a_login_shell_when_there_is_none() {
        assert_eq!(run(&["box"]), ["-t", "box", "export KAIROS_LINK=ab12; exec \"$SHELL\" -l"]);
        assert_eq!(run(&["-p", "22", "-A", "box", "tmux", "a"]), ["-p", "22", "-A", "box", "export KAIROS_LINK=ab12;", "tmux", "a"]);
        assert_eq!(run(&["-p22", "-tt", "box", "cd x && claude"]), ["-p22", "-tt", "box", "export KAIROS_LINK=ab12;", "cd x && claude"]);
        assert_eq!(run(&["-4o", "User=ada", "box"]), ["-4o", "User=ada", "-t", "box", "export KAIROS_LINK=ab12; exec \"$SHELL\" -l"]);
    }

    #[test]
    fn hosts_come_from_the_config_without_patterns() {
        let config = "Host oracle pi5\n  HostName 1.2.3.4\nhost *.lan !x box # a box\nMatch host y\nHost oracle\n";
        assert_eq!(hosts_in(config), ["oracle", "pi5", "box"]);
        assert!(!plain_host("-oProxyCommand=x") && !plain_host("a b") && plain_host("ada@box.lan"));
    }

    #[test]
    fn sessions_nobody_types_in_are_left_alone() {
        for args in [&["-N", "-L", "80:x:80", "box"][..], &["-O", "exit", "box"], &["-T", "box", "ls"], &["-G", "box"], &["-V"]] {
            assert_eq!(run(args), args);
        }
        let args = vec!["box".to_string()];
        assert_eq!(ssh_args(&args, "ab12", |_| true), args, "the config's own command wins");
    }
}
