//! `atlas deploy`: build + install the Atlas services on the server, and
//! manage their systemd units. `atlas connect`: the link that sets up the app.

use std::os::unix::process::CommandExt;
use std::process::{Command, exit};

use clap::{Parser, Subcommand};

use crate::config::{config, ssh_host};
use crate::ssh::{ensure_up, run_inherit};
use crate::{DIM, GREEN, RED, RESET};

const UNITS: &str = "atlas-server atlas-ml";

#[derive(Parser)]
#[command(
    name = "atlas deploy",
    about = "Manage atlas-server and atlas-ml over SSH. With no arguments, update the server checkout to origin/main and install both services."
)]
struct Deploy {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
enum Action {
    /// Update the server checkout to origin/main, build and install both services
    Install,
    /// Follow both services' logs
    Logs,
    /// Show systemd status
    Status,
    /// Stop both services
    Stop,
    /// Restart both services
    Restart,
}

fn parse_action(sub: &[String]) -> Result<Action, clap::Error> {
    if sub.is_empty() {
        return Ok(Action::Install);
    }
    Deploy::try_parse_from(crate::cmd::argv_with_name("deploy", sub)).map(|d| d.action)
}

pub(crate) fn deploy(sub: &[String]) {
    match parse_action(sub).unwrap_or_else(|err| err.exit()) {
        Action::Logs => {
            let err = Command::new("ssh")
                .args([
                    "-t",
                    "--",
                    ssh_host(),
                    "journalctl -u atlas-server -u atlas-ml -f -n 60",
                ])
                .exec();
            eprintln!("ssh: {err}");
            exit(1);
        }
        // `systemctl status` exits non-zero for an inactive unit, which is an
        // answer, not a failure.
        Action::Status => {
            run_inherit(Command::new("ssh").args([
                "--",
                ssh_host(),
                &format!("systemctl status {UNITS} --no-pager --lines=0"),
            ]));
        }
        Action::Stop => systemctl("stop", "Atlas services stopped"),
        Action::Restart => systemctl("restart", "Atlas services restarted"),
        Action::Install => install(),
    }
}

/// `sudo systemctl <verb>` on both units, reporting what actually happened.
fn systemctl(verb: &str, done: &str) {
    let ok = run_inherit(Command::new("ssh").args([
        "--",
        ssh_host(),
        &format!("sudo systemctl {verb} {UNITS}"),
    ]));
    if !ok {
        eprintln!("{RED}systemctl {verb} {UNITS} failed{RESET}");
        exit(1);
    }
    println!("{GREEN}{done}{RESET}");
}

// A deployment is only allowed to fast-forward a clean checkout. Preserve
// local edits, untracked work and any unpublished commits on the host.
const INSTALL: &str = r#"set -eu
cd "$HOME/atlas"
[ "$(git symbolic-ref --short HEAD)" = main ] || { echo "Atlas checkout is not on main" >&2; exit 1; }
changes=$(git status --porcelain)
[ -z "$changes" ] || { echo "Atlas checkout has local changes" >&2; exit 1; }
git fetch --quiet origin main
wanted=$(git rev-parse --verify FETCH_HEAD)
git merge-base --is-ancestor HEAD "$wanted" || { echo "Atlas checkout has local commits" >&2; exit 1; }
git merge --ff-only --quiet "$wanted"
scripts/atlas/install.sh"#;

fn install() {
    ensure_up();
    println!("{DIM}building + installing atlas-server and atlas-ml on atlas ...{RESET}");
    if !run_inherit(Command::new("ssh").args(["--", ssh_host(), INSTALL])) {
        eprintln!("{RED}deploy failed{RESET}");
        exit(1);
    }
    let host = config().server_url.as_str();
    println!("{GREEN}✓ Atlas is running{RESET}  {DIM}(systemd, autostart on){RESET}");
    if !host.is_empty() {
        println!("  {DIM}server address for the app:{RESET} http://{host}");
    }
}

/// Print the link that connects the iOS app: the server address and the
/// token it needs, in one URL the app opens. The token is read from the
/// server's env file over ssh and never stored on this machine.
pub(crate) fn connect() {
    ensure_up();
    let host = config().server_url.as_str();
    if host.is_empty() {
        eprintln!(
            "{RED}no server address:{RESET} set ATLAS_SERVER_URL (or ATLAS_TAILNET_ADDR) in ~/.config/atlas/env"
        );
        exit(1);
    }
    let out = Command::new("ssh")
        .args([
            "--",
            ssh_host(),
            "sudo sed -n 's/^ATLAS_TOKEN=//p' /etc/atlas/atlas.env",
        ])
        .output();
    let token = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => String::new(),
    };
    if token.is_empty() {
        eprintln!("{RED}no ATLAS_TOKEN in /etc/atlas/atlas.env on the server{RESET}");
        exit(1);
    }
    // the address is a URL inside a URL: escape what would end the parameter
    let address = format!("http://{host}")
        .replace(':', "%3A")
        .replace('/', "%2F");
    println!("atlas://connect?url={address}&token={token}");
    eprintln!(
        "{DIM}open this link on the iPhone (AirDrop, Notes, Messages) with Atlas installed{RESET}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn deploy_parses_locally_before_contacting_the_host() {
        let parse = |args: &[&str]| {
            let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
            parse_action(&args).map_err(|error| error.kind())
        };
        assert_eq!(parse(&[]), Ok(Action::Install));
        assert_eq!(parse(&["install"]), Ok(Action::Install));
        assert_eq!(parse(&["status"]), Ok(Action::Status));
        assert_eq!(parse(&["logs"]), Ok(Action::Logs));
        assert_eq!(parse(&["restart"]), Ok(Action::Restart));
        assert_eq!(parse(&["stop"]), Ok(Action::Stop));
        assert_eq!(parse(&["--help"]), Err(ErrorKind::DisplayHelp));
        assert_eq!(parse(&["sttaus"]), Err(ErrorKind::InvalidSubcommand));
        assert!(parse(&["install", "extra"]).is_err());
        assert!(parse(&["--unknown"]).is_err());
        assert!(parse(&["--"]).is_err());
    }
}
