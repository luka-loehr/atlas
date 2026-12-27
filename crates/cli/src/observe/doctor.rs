//! `atlas doctor`.

use std::collections::HashMap;
use std::process::exit;

use crate::config::{dev_domain, tailnet_host};
use crate::ssh::{probe, shq, ssh_capture};
use crate::{DIM, GREEN, RED, RESET};

#[derive(PartialEq)]
enum St {
    Pass,
    Warn,
    Fail,
}

// Only public dev servers require a configured Cloudflare tunnel and Caddy.
fn public_dev_status(available: bool, configured: bool) -> St {
    match (available, configured) {
        (true, _) => St::Pass,
        (false, true) => St::Fail,
        (false, false) => St::Warn,
    }
}

/// Runs all remote host preflight checks in a single SSH round trip instead of
/// 11+ sequential SSH subprocesses.
fn run_single_shot_remote_probe(domain: Option<&str>) -> Option<HashMap<String, String>> {
    let dns_snippet = match domain {
        Some(d) => {
            let host = format!("atlas-doctor.{d}");
            format!(
                "if dig +short +time=1 +tries=1 {} 2>/dev/null | grep -q .; then echo dns=1; else echo dns=0; fi",
                shq(&host)
            )
        }
        None => "echo dns=skip".to_string(),
    };

    let script = format!(
        "echo ssh=1\n\
         if docker version >/dev/null 2>&1; then echo docker=1; else echo docker=0; fi\n\
         used=$(df -P \"$HOME\" 2>/dev/null | awk 'NR==2{{gsub(/%/,\"\",$5); print $5}}')\n\
         echo \"disk=${{used:-unknown}}\"\n\
         if docker image inspect atlas-universal-builder atlas-universal-dev >/dev/null 2>&1; then echo builder=1; else echo builder=0; fi\n\
         if docker image inspect atlas-universal-mobile >/dev/null 2>&1; then echo mobile=1; else echo mobile=0; fi\n\
         if tailscale status >/dev/null 2>&1; then echo tailscale=1; else echo tailscale=0; fi\n\
         if systemctl is-active --quiet cloudflared 2>/dev/null; then echo tunnel=1; else echo tunnel=0; fi\n\
         if curl -sf --max-time 2 http://localhost:2019/config/ >/dev/null 2>&1; then echo caddy=1; else echo caddy=0; fi\n\
         if test -f \"$HOME/atlas-secrets/cloudflare.env\"; then echo cfenv=1; else echo cfenv=0; fi\n\
         {dns_snippet}\n\
         if sudo -n true >/dev/null 2>&1; then echo sudo=1; else echo sudo=0; fi"
    );

    let out = ssh_capture(&script);
    if out.trim().is_empty() {
        return None;
    }
    let mut map = HashMap::new();
    for line in out.lines() {
        if let Some((k, v)) = line.trim().split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    (map.get("ssh").map(String::as_str) == Some("1")).then_some(map)
}

pub(crate) fn doctor() {
    let mut checks: Vec<(St, String, String)> = Vec::new();
    let mut add = |s: St, name: &str, detail: String| checks.push((s, name.to_string(), detail));

    let domain = dev_domain();
    let direct_route = probe();
    let remote = run_single_shot_remote_probe(domain);
    let ssh = remote.is_some();

    let reachable_route = direct_route.or(if ssh { Some("ssh") } else { None });
    add(
        if reachable_route.is_some() {
            St::Pass
        } else {
            St::Fail
        },
        "atlas reachable",
        reachable_route
            .map(|r| format!("via {r}"))
            .unwrap_or_else(|| "down".into()),
    );

    add(
        if ssh { St::Pass } else { St::Fail },
        "ssh works",
        if ssh {
            "ok".into()
        } else {
            "cannot ssh".into()
        },
    );

    let flag = |key: &str| -> bool {
        remote
            .as_ref()
            .and_then(|m| m.get(key))
            .is_some_and(|v| v == "1")
    };

    let docker = flag("docker");
    add(
        if docker { St::Pass } else { St::Fail },
        "docker",
        if docker {
            "ok".into()
        } else {
            "not available".into()
        },
    );

    let usage = remote
        .as_ref()
        .and_then(|m| m.get("disk"))
        .and_then(|s| s.parse::<u32>().ok());
    add(
        match usage {
            None | Some(85..) => St::Fail,
            Some(75..) => St::Warn,
            Some(_) => St::Pass,
        },
        "disk free",
        usage.map_or_else(
            || "disk usage unavailable".to_string(),
            |used| format!("{used}% used (guard at 85%)"),
        ),
    );

    let builder = flag("builder");
    add(
        if builder { St::Pass } else { St::Warn },
        "builder images",
        if builder {
            "present".into()
        } else {
            "missing (built lazily)".into()
        },
    );

    let mobile = flag("mobile");
    add(
        if mobile { St::Pass } else { St::Warn },
        "mobile image",
        if mobile {
            "present".into()
        } else {
            "missing (built lazily)".into()
        },
    );

    let ts = flag("tailscale") && tailnet_host().is_some();
    add(
        if ts { St::Pass } else { St::Warn },
        "tailscale",
        if ts {
            "up".into()
        } else {
            "off or no tailnet host (tailnet dev unavailable)".into()
        },
    );

    let tun = flag("tunnel");
    add(
        public_dev_status(tun, domain.is_some()),
        "cloudflared tunnel",
        if tun {
            "active".into()
        } else {
            "inactive (public dev unavailable)".into()
        },
    );

    let caddy = flag("caddy");
    add(
        public_dev_status(caddy, domain.is_some()),
        "Caddy admin",
        if caddy {
            "reachable".into()
        } else {
            "unreachable".into()
        },
    );

    let cfenv = flag("cfenv");
    add(
        if cfenv { St::Pass } else { St::Warn },
        "cloudflare.env",
        if cfenv {
            "present".into()
        } else {
            "absent (only needed for bootstrap)".into()
        },
    );

    match domain {
        Some(d) => {
            let dns = flag("dns");
            add(
                if dns { St::Pass } else { St::Warn },
                "wildcard DNS",
                if dns {
                    format!("*.{d} resolves")
                } else {
                    format!("*.{d} unresolved")
                },
            );
        }
        None => add(
            St::Warn,
            "wildcard DNS",
            "ATLAS_DEV_DOMAIN unset (public dev not configured)".into(),
        ),
    }

    let sudo = flag("sudo");
    add(
        if sudo { St::Pass } else { St::Fail },
        "passwordless sudo",
        if sudo {
            "ok".into()
        } else {
            "needed for chown/serve".into()
        },
    );

    let (mut pass, mut warn, mut fail) = (0u32, 0u32, 0u32);
    for (s, _, _) in &checks {
        match s {
            St::Pass => pass += 1,
            St::Warn => warn += 1,
            St::Fail => fail += 1,
        }
    }
    println!("atlas doctor — {pass} pass, {warn} warn, {fail} fail");
    for (s, name, detail) in &checks {
        let tag = match s {
            St::Pass => format!("{GREEN}PASS{RESET}"),
            St::Warn => format!("{DIM}WARN{RESET}"),
            St::Fail => format!("{RED}FAIL{RESET}"),
        };
        println!("  {tag}  {name:<20}  {DIM}{detail}{RESET}");
    }
    if fail > 0 {
        exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_proxy_checks_are_required_only_for_public_dev() {
        assert!(public_dev_status(false, false) == St::Warn);
        assert!(public_dev_status(false, true) == St::Fail);
        assert!(public_dev_status(true, true) == St::Pass);
        assert!(public_dev_status(true, false) == St::Pass);
    }
}
