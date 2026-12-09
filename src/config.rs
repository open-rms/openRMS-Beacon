//! Config file (TOML) and the API key. The key never lives in the TOML: it comes from
//! `ORMK_KEY` or from `key_file` (relative to the config dir, 0600 on Unix).

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "beacon.toml";
pub const KEY_PREFIX: &str = "ormk_";

/// Atlas modem ids (openRMS-Spec atlas/modes.md, `ModemId`).
pub const MODEMS: &[&str] = &[
    "packet",
    "robust-packet",
    "pactor",
    "ardop",
    "vara-hf",
    "vara-fm",
    "mercury",
    "xara",
    "data2g",
    "aether-hf",
    "whale",
    "vardefm",
    "modem73",
    "ion-hf",
    "freedata",
    "other",
];

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub atlas: Atlas,
    pub rig: Rig,
    pub beacon: Beacon,
    pub detect: Detect,
    pub node: Vec<Node>,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Atlas {
    pub url: String,
    pub key_file: String,
    /// openRMS Accounts: `login` and key renewal (identity.md §1: configuration, never a constant).
    pub issuer: String,
}

impl Default for Atlas {
    fn default() -> Self {
        Atlas {
            url: "https://atlas.openrms.dev".into(),
            key_file: "key".into(),
            issuer: "https://auth.openrms.dev".into(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Rig {
    pub rigctld: String,
    pub poll_s: u64,
}

impl Default for Rig {
    fn default() -> Self {
        Rig {
            rigctld: "127.0.0.1:4532".into(),
            poll_s: 5,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Beacon {
    pub heartbeat_s: u64,
    pub report_frequency: bool,
    pub report_busy: bool,
    /// Send `detected` (needs `[detect] enabled`).
    pub report_detected: bool,
}

impl Default for Beacon {
    fn default() -> Self {
        Beacon {
            heartbeat_s: 120,
            report_frequency: false,
            report_busy: false,
            report_detected: false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Detect {
    pub enabled: bool,
    pub interval_s: u64,
    /// Process-name check (build feature `procs`); log only.
    pub processes: bool,
}

impl Default for Detect {
    fn default() -> Self {
        Detect {
            enabled: false,
            interval_s: 60,
            processes: false,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct Node {
    pub callsign: String,
    /// Empty: look the id up by callsign via GET /api/v1/me/gateways.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub channel: Vec<Channel>,
}

/// Only the fields the beacon uses; the rest (variant, service_code) are accepted and ignored.
#[derive(Debug, Deserialize, Default)]
pub struct Channel {
    pub modem: String,
    pub frequency_hz: Option<u64>,
    /// The modem's TCP host:port, for detection (default: the modem's usual port on this machine).
    pub host: Option<String>,
}

impl Config {
    pub fn parse(text: &str) -> Result<Config> {
        // Refuse before parsing so no error message can echo the key back.
        if text.contains(KEY_PREFIX) {
            bail!("the config must not contain an API key; put it in key_file or ORMK_KEY");
        }
        let cfg: Config = toml::from_str(text).map_err(|e| {
            // Message only: toml's Display quotes the source line.
            let line = e.span().map(|s| text[..s.start].lines().count().max(1));
            anyhow::anyhow!("invalid TOML (line {}): {}", line.unwrap_or(0), e.message())
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Config> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Config::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    fn validate(&self) -> Result<()> {
        // shortcut: one node per config (one rigctld, one rate budget); add more when someone runs two.
        if self.node.len() != 1 {
            bail!(
                "exactly one [[node]] is supported, found {}",
                self.node.len()
            );
        }
        let n = &self.node[0];
        if n.callsign.trim().is_empty() {
            bail!("[[node]] callsign is required");
        }
        if !n.id.is_empty() && !is_uuid(&n.id) {
            bail!(
                "[[node]] id {:?} is not a UUID (leave it empty to look it up by callsign)",
                n.id
            );
        }
        for c in &n.channel {
            if !MODEMS.contains(&c.modem.as_str()) {
                bail!(
                    "channel modem {:?} is not an Atlas modem id ({})",
                    c.modem,
                    MODEMS.join(", ")
                );
            }
            if let Some(h) = &c.host
                && host_port(h).is_none()
            {
                bail!("channel host {h:?} must be host:port");
            }
        }
        if !(10..=3600).contains(&self.detect.interval_s) {
            bail!("[detect] interval_s must be 10 to 3600");
        }
        if self.beacon.heartbeat_s < 60 {
            bail!("heartbeat_s must be at least 60 (Atlas allows 120 heartbeats/hour per key)");
        }
        // A read stays known for 5 minutes; a slower poll would drop a frequency that is known.
        if !(1..=60).contains(&self.rig.poll_s) {
            bail!("poll_s must be 1 to 60");
        }
        check_url("atlas url", &self.atlas.url)?;
        check_url("atlas issuer", &self.atlas.issuer)
    }

    pub fn atlas_url(&self) -> &str {
        self.atlas.url.trim_end_matches('/')
    }

    pub fn issuer(&self) -> &str {
        self.atlas.issuer.trim_end_matches('/')
    }
}

/// `host:port` (IPv6 as `[::1]:8300`) split into host and port.
pub fn host_port(s: &str) -> Option<(&str, u16)> {
    let (h, p) = s.trim().rsplit_once(':')?;
    let h = h.trim_start_matches('[').trim_end_matches(']');
    (!h.is_empty()).then_some(())?;
    Some((h, p.parse().ok()?))
}

/// https, or http only to this machine (tests, local dev): the key must not cross a network in clear.
fn check_url(what: &str, url: &str) -> Result<()> {
    if url.starts_with("https://") {
        return Ok(());
    }
    if let Some(rest) = url.strip_prefix("http://") {
        let host = rest.split('/').next().unwrap_or("");
        let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
        if ["127.0.0.1", "localhost", "[::1]"].contains(&host) {
            return Ok(());
        }
    }
    bail!("{what} must be https:// (http:// only to localhost), got {url:?}")
}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && parts
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `--config`, then `OPENRMS_BEACON_CONFIG`, then the first per-OS default that exists.
pub fn find(cli: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = cli {
        return Ok(p);
    }
    if let Some(p) = std::env::var_os("OPENRMS_BEACON_CONFIG").filter(|p| !p.is_empty()) {
        return Ok(p.into());
    }
    let candidates = default_paths();
    candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .with_context(|| {
            let list: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
            format!(
                "no config found; looked in: {} (or pass --config)",
                list.join(", ")
            )
        })
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn default_paths() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(windows) {
        dirs.extend(env_dir("APPDATA"));
        dirs.extend(env_dir("ProgramData"));
    } else if cfg!(target_os = "macos") {
        dirs.extend(env_dir("HOME").map(|h| h.join("Library/Application Support")));
    } else {
        dirs.extend(
            env_dir("XDG_CONFIG_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".config"))),
        );
        dirs.push("/etc".into());
    }
    dirs.into_iter()
        .map(|d| d.join("openrms-beacon").join(FILE_NAME))
        .collect()
}

/// The key file's path: `key_file` relative to the config file's directory.
pub fn key_path(config_path: &Path, key_file: &str) -> PathBuf {
    config_path
        .parent()
        .unwrap_or(Path::new("."))
        .join(key_file)
}

/// `ORMK_KEY` wins over `key_file`. Returns the key and the file it came from (None: the env var).
pub fn read_key(config_path: &Path, key_file: &str) -> Result<(String, Option<PathBuf>)> {
    if let Some(k) = std::env::var("ORMK_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
    {
        return Ok((check_key(&k)?, None));
    }
    let path = key_path(config_path, key_file);
    check_private(&path)?;
    let k = std::fs::read_to_string(&path)
        .with_context(|| format!("reading key file {}", path.display()))?;
    Ok((
        check_key(&k).with_context(|| format!("in {}", path.display()))?,
        Some(path),
    ))
}

pub fn check_key(k: &str) -> Result<String> {
    let k = k.trim();
    if !k.starts_with(KEY_PREFIX) || k.contains(char::is_whitespace) {
        bail!("not an openRMS API key (expected one line starting with {KEY_PREFIX})");
    }
    Ok(k.to_string())
}

#[cfg(unix)]
pub fn check_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .with_context(|| format!("key file {}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        bail!(
            "key file {} is readable by others (mode {:o}); run: chmod 600 {}",
            path.display(),
            mode & 0o777,
            path.display()
        );
    }
    Ok(())
}

/// Windows: the per-user %APPDATA% dir is private; %ProgramData% needs icacls (see README).
#[cfg(not(unix))]
pub fn check_private(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: &str = "[[node]]\ncallsign = \"N0CALL-10\"\n";

    #[test]
    fn defaults() {
        let c = Config::parse(MIN).unwrap();
        assert_eq!(c.atlas_url(), "https://atlas.openrms.dev");
        assert_eq!(c.atlas.key_file, "key");
        assert_eq!(c.rig.rigctld, "127.0.0.1:4532");
        assert_eq!(c.rig.poll_s, 5);
        assert_eq!(c.beacon.heartbeat_s, 120);
        assert!(!c.beacon.report_frequency && !c.beacon.report_busy && !c.beacon.report_detected);
        assert!(!c.detect.enabled && !c.detect.processes);
        assert_eq!(c.detect.interval_s, 60);
        assert_eq!(c.issuer(), "https://auth.openrms.dev");
        assert_eq!(c.node[0].id, "");
    }

    #[test]
    fn host_ports() {
        assert_eq!(host_port("127.0.0.1:8300"), Some(("127.0.0.1", 8300)));
        assert_eq!(host_port("[::1]:8515"), Some(("::1", 8515)));
        assert_eq!(host_port("radio-pc:8100"), Some(("radio-pc", 8100)));
        for bad in ["8300", ":8300", "host:", "host:99999", "host:x"] {
            assert_eq!(host_port(bad), None, "{bad}");
        }
    }

    #[test]
    fn example_parses() {
        let c = Config::parse(include_str!("../beacon.example.toml")).unwrap();
        assert!(
            !c.beacon.report_frequency && !c.beacon.report_detected && !c.detect.enabled,
            "the example must keep privacy opt-ins off"
        );
        assert_eq!(c.node[0].channel[0].modem, "vara-hf");
    }

    #[test]
    fn rejects_bad_values() {
        let bad = [
            "",                                                         // no node
            "[[node]]\ncallsign = \"A\"\n[[node]]\ncallsign = \"B\"\n", // two nodes
            "[[node]]\ncallsign = \"\"\n",
            "[[node]]\ncallsign = \"A\"\nid = \"../x\"\n",
            "[beacon]\nheartbeat_s = 30\n[[node]]\ncallsign = \"A\"\n",
            "[rig]\npoll_s = 0\n[[node]]\ncallsign = \"A\"\n",
            "[rig]\npoll_s = 61\n[[node]]\ncallsign = \"A\"\n",
            "[atlas]\nurl = \"http://atlas.example\"\n[[node]]\ncallsign = \"A\"\n",
            "[[node]]\ncallsign = \"A\"\n[[node.channel]]\nmodem = \"vara\"\n",
            "[[node]]\ncallsign = \"A\"\n[[node.channel]]\nmodem = \"vara-hf\"\nhost = \"8300\"\n",
            "[detect]\ninterval_s = 1\n[[node]]\ncallsign = \"A\"\n",
            "[atlas]\nissuer = \"http://auth.example\"\n[[node]]\ncallsign = \"A\"\n",
        ];
        for b in bad {
            assert!(Config::parse(b).is_err(), "should reject: {b:?}");
        }
        let ok = "[atlas]\nurl = \"http://127.0.0.1:8787/\"\n[[node]]\ncallsign = \"A\"\nid = \"0b9b3c8e-1f0a-4d6e-9a43-5c1b2d3e4f50\"\n";
        assert_eq!(
            Config::parse(ok).unwrap().atlas_url(),
            "http://127.0.0.1:8787"
        );
    }

    #[test]
    fn key_in_toml_refused_without_echo() {
        let e = format!(
            "{:#}",
            Config::parse("[atlas]\nkey = \"ormk_secret\"\n").unwrap_err()
        );
        assert!(!e.contains("secret"), "{e}");
        let e = format!(
            "{:#}",
            Config::parse("[atlas]\nurl = = \"x\"\n").unwrap_err()
        );
        assert!(e.contains("line 2"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn key_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("beacon-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("key");
        std::fs::write(&key, "ormk_abc.def.ghi\n").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            check_private(&key)
                .unwrap_err()
                .to_string()
                .contains("chmod 600")
        );
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_private(&key).is_ok());
        assert_eq!(check_key("ormk_abc.def.ghi\n").unwrap(), "ormk_abc.def.ghi");
        assert!(check_key("orms_old").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
