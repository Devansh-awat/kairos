//! `kairos ssh` and `kairos mosh`: a session on a machine in remotes.json, named by a link both machines can see
//! (kairos_core::remote).

use anyhow::{bail, Result};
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
    fn sessions_nobody_types_in_are_left_alone() {
        for args in [&["-N", "-L", "80:x:80", "box"][..], &["-O", "exit", "box"], &["-T", "box", "ls"], &["-G", "box"], &["-V"]] {
            assert_eq!(run(args), args);
        }
        let args = vec!["box".to_string()];
        assert_eq!(ssh_args(&args, "ab12", |_| true), args, "the config's own command wins");
    }
}
