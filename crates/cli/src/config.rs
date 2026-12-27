//! Runtime configuration (addresses, MAC, API URL) plus `atlas migrate`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::OnceLock;

use crate::{DIM, GREEN, RED, RESET};

/// Placeholder MAC — set ATLAS_WOL_MAC to your server's real MAC for `boot`.
const DEFAULT_WOL_MAC: &str = "aa:bb:cc:dd:ee:ff";
/// Placeholder tailnet address — set ATLAS_TAILNET_ADDR to the real
/// `<host>.<tailnet>.ts.net:22`. Without it the tailnet ssh route is skipped
/// and `atlas dev` has no host to publish its URL on.
const DEFAULT_TAILNET_ADDR: &str = "atlas.your-tailnet.ts.net:22";

/// Runtime configuration. Every value resolves from, in order: a real
/// environment variable, the optional file `~/.config/atlas/env` (plain
/// KEY=VALUE lines, '#' comments), then a generic built-in default.
pub(crate) struct Config {
    pub(crate) ssh_host: String, // ATLAS_SSH_HOST — ssh/rsync host (~/.ssh/config alias)
    pub(crate) wol_mac: [u8; 6], // ATLAS_WOL_MAC — server NIC MAC for Wake-on-LAN
    pub(crate) wol_mac_is_default: bool,
    pub(crate) wol_broadcast: String, // ATLAS_WOL_BROADCAST — WoL broadcast addr:port
    pub(crate) lan_addr: String,      // ATLAS_LAN_ADDR — LAN ssh route host:port ("" = skip)
    pub(crate) tailnet_addr: String, // ATLAS_TAILNET_ADDR — tailnet ssh route host:port ("" = skip)
    pub(crate) server_url: String,   // ATLAS_SERVER_URL — atlas-server host:port
    pub(crate) dev_domain: String, // ATLAS_DEV_DOMAIN — public dev-subdomain zone ("" = public dev off)
}

pub(crate) fn config() -> &'static Config {
    static CFG: OnceLock<Config> = OnceLock::new();
    CFG.get_or_init(Config::load)
}

/// The ssh/rsync host (ATLAS_SSH_HOST, default "atlas").
pub(crate) fn ssh_host() -> &'static str {
    &config().ssh_host
}

/// The host part of ATLAS_TAILNET_ADDR ("<host>.<tailnet>.ts.net:22" → the
/// name without the ssh port), or None when the route is switched off or the
/// value is still the shipped placeholder. `atlas dev` builds its URL from
/// this, so a machine that never configured the tailnet gets the tunnel.
pub(crate) fn tailnet_host() -> Option<&'static str> {
    let host = host_of(&config().tailnet_addr);
    if host.is_empty() || host == host_of(DEFAULT_TAILNET_ADDR) {
        None
    } else {
        Some(host)
    }
}

/// "host:port" → "host" (a bare "host" is returned unchanged).
pub(crate) fn host_of(addr: &str) -> &str {
    addr.rsplit_once(':').map_or(addr, |(h, _)| h)
}

impl Config {
    fn load() -> Config {
        let file = env_file_vars();
        // real env vars win over the config file, the file over the default
        let get = |key: &str, default: &str| -> String {
            env::var(key)
                .ok()
                .or_else(|| file.get(key).cloned())
                .unwrap_or_else(|| default.into())
        };
        let mac_str = get("ATLAS_WOL_MAC", DEFAULT_WOL_MAC);
        let Some(wol_mac) = parse_mac(&mac_str) else {
            eprintln!("{RED}ATLAS_WOL_MAC invalid:{RESET} {mac_str} (format: aa:bb:cc:dd:ee:ff)");
            exit(1);
        };
        let tailnet_addr = get("ATLAS_TAILNET_ADDR", DEFAULT_TAILNET_ADDR);
        // The Cloudflare-managed zone public dev subdomains live under
        // (`<name>.<domain>`). Optional: without it, `atlas dev` is
        // tailnet-only and `--public` explains what to set.
        let dev_domain = get("ATLAS_DEV_DOMAIN", "")
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if !dev_domain.is_empty()
            && !(dev_domain.contains('.')
                && dev_domain
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-'))
        {
            eprintln!(
                "{RED}ATLAS_DEV_DOMAIN invalid:{RESET} {dev_domain} (a registrable domain like example.com)"
            );
            exit(1);
        }
        // ATLAS_SERVER_URL defaults to the tailnet host with the server's port 8787
        let tailnet_host = host_of(&tailnet_addr);
        let server_default = if tailnet_host.is_empty() {
            String::new()
        } else {
            format!("{tailnet_host}:8787")
        };
        let raw_ssh_host = get("ATLAS_SSH_HOST", "atlas");
        let ssh_host = match validate_ssh_host(&raw_ssh_host) {
            Ok(h) => h,
            Err(reason) => {
                eprintln!("{RED}ATLAS_SSH_HOST invalid:{RESET} {raw_ssh_host} ({reason})");
                exit(1);
            }
        };
        Config {
            ssh_host,
            wol_mac,
            wol_mac_is_default: mac_str == DEFAULT_WOL_MAC,
            wol_broadcast: get("ATLAS_WOL_BROADCAST", "192.168.1.255:9"),
            lan_addr: get("ATLAS_LAN_ADDR", "192.168.1.100:22"),
            server_url: get("ATLAS_SERVER_URL", &server_default),
            tailnet_addr,
            dev_domain,
        }
    }
}

/// The domain public dev subdomains live under (ATLAS_DEV_DOMAIN) — a zone on
/// the user's own Cloudflare account, wired up once by `scripts/proxy/setup.sh`.
/// None until configured; tailnet dev works without it.
pub(crate) fn dev_domain() -> Option<&'static str> {
    let d = config().dev_domain.as_str();
    if d.is_empty() { None } else { Some(d) }
}

/// `dev_domain()`, or exit 1 with the remediation — for the paths that cannot
/// proceed without it (`atlas dev --public`).
pub(crate) fn require_dev_domain() -> &'static str {
    dev_domain().unwrap_or_else(|| {
        eprintln!("{RED}--public needs ATLAS_DEV_DOMAIN{RESET}");
        eprintln!(
            "{DIM}  set it in ~/.config/atlas/env to the Cloudflare-managed domain your dev\n  subdomains live under (e.g. ATLAS_DEV_DOMAIN=example.com), then bring up the\n  proxy once with scripts/proxy/setup.sh — see scripts/proxy/README.md{RESET}"
        );
        exit(1);
    })
}

/// Standalone clients can read a single network setting without initializing
/// or validating the SSH, Wake-on-LAN and public hosting configuration.
pub(crate) fn tailscale_proxy() -> Option<String> {
    const KEY: &str = "ATLAS_TAILSCALE_PROXY";
    env::var(KEY).ok().or_else(|| env_file_vars().remove(KEY))
}

/// Optional config file `~/.config/atlas/env`: plain KEY=VALUE lines, lines
/// starting with '#' are comments, surrounding quotes around values are
/// stripped. Keeps personal addresses out of shell profiles and the repo.
fn env_file_vars() -> HashMap<String, String> {
    let mut vars = HashMap::new();
    let Ok(home) = env::var("HOME") else {
        return vars;
    };
    let path = Path::new(&home).join(".config/atlas/env");
    #[cfg(unix)]
    if let Ok(meta) = fs::metadata(&path) {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o077) != 0 {
            eprintln!(
                "{DIM}warning: {} is group/world-accessible; run `chmod 600 {}`{RESET}",
                path.display(),
                path.display()
            );
        }
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return vars;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(v);
        vars.insert(k.trim().to_string(), v.to_string());
    }
    vars
}

/// Parse a colon-separated MAC like "aa:bb:cc:dd:ee:ff".
pub(crate) fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut n = 0;
    for part in s.split(':') {
        if n == 6 {
            return None;
        }
        mac[n] = u8::from_str_radix(part, 16).ok()?;
        n += 1;
    }
    (n == 6).then_some(mac)
}

/// `atlas migrate [--force]` — convert a `.atlas-build.toml` config file to
/// `atlas.toml` for the current project (walk-up), then remove the source
/// file. The conversion preserves every key and value and prepends one
/// provenance comment. The CLI only ever reads
/// `atlas.toml`, so this is the only way a stray `.atlas-build.toml` becomes
/// usable.
pub(crate) fn migrate(argv: &[String]) {
    let force = argv.iter().any(|a| a == "--force");
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    // Walk up: the first dir that has either config file wins.
    let mut dir = cwd.clone();
    let found = loop {
        if dir.join("atlas.toml").is_file() || dir.join(".atlas-build.toml").is_file() {
            break dir.clone();
        }
        if !dir.pop() {
            eprintln!(
                "{RED}no atlas.toml or .atlas-build.toml found{RESET} (here or in a parent directory)"
            );
            exit(1);
        }
    };

    let atlas = found.join("atlas.toml");
    let legacy = found.join(".atlas-build.toml");

    if atlas.is_file() && !force {
        println!("atlas.toml already present");
        return;
    }
    if !legacy.is_file() {
        eprintln!(
            "{RED}no .atlas-build.toml to migrate{RESET} (in {})",
            found.display()
        );
        exit(1);
    }
    let content = match fs::read_to_string(&legacy) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{RED}cannot read {}{RESET}: {e}", legacy.display());
            exit(1);
        }
    };
    let out = format!("# migrated from .atlas-build.toml by 'atlas migrate'\n{content}");

    if atlas.is_file() && force {
        let existing = fs::read_to_string(&atlas).unwrap_or_default();
        if existing != out {
            eprintln!(
                "{DIM}note: overwriting existing atlas.toml from .atlas-build.toml (--force){RESET}"
            );
        }
    }
    if let Err(e) = fs::write(&atlas, &out) {
        eprintln!("{RED}cannot write {}{RESET}: {e}", atlas.display());
        exit(1);
    }
    // The CLI never reads .atlas-build.toml — remove it so it cannot go
    // silently stale next to the atlas.toml.
    let removed = fs::remove_file(&legacy).is_ok();
    if removed {
        println!("{GREEN}✓{RESET} wrote atlas.toml, removed .atlas-build.toml");
    } else {
        println!(
            "{GREEN}✓{RESET} wrote atlas.toml (could not remove .atlas-build.toml — delete it manually)"
        );
    }
}

/// Validates an SSH host alias or `user@host` target, rejecting option-injection
/// strings starting with `-`, empty strings, whitespace, or control characters.
pub(crate) fn validate_ssh_host(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("must not be empty");
    }
    if trimmed.starts_with('-') {
        return Err("must not start with '-'");
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("must not contain whitespace or control characters");
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_option_injection_in_ssh_host() {
        assert_eq!(validate_ssh_host("atlas").unwrap(), "atlas");
        assert_eq!(
            validate_ssh_host("user@atlas.example.ts.net").unwrap(),
            "user@atlas.example.ts.net"
        );
        assert!(validate_ssh_host("").is_err());
        assert!(validate_ssh_host("   ").is_err());
        assert!(validate_ssh_host("-oProxyCommand=evil").is_err());
        assert!(validate_ssh_host("--version").is_err());
        assert!(validate_ssh_host("atlas -oFoo=bar").is_err());
        assert!(validate_ssh_host("atlas\nnext").is_err());
    }
}
