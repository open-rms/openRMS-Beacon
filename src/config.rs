//! Config file (TOML) and the API key. The key never lives in the TOML: it comes from
//! `ORMK_KEY` or from `key_file` (relative to the config dir, 0600 on Unix).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "beacon.toml";
pub const KEY_PREFIX: &str = "ormk_";

/// Variants Atlas accepts per modem (openRMS-Spec atlas/modes.md); an empty list takes any text.
pub fn variants(modem: &str) -> &'static [&'static str] {
    match modem {
        "packet" => &["1200", "2400", "4800", "9600", "19200", "38400"],
        "pactor" => &[
            "1", "1,2", "1,2,3", "2", "2,3", "3", "1,2,3,4", "2,3,4", "3,4", "4",
        ],
        "ardop" => &["200", "500", "1000", "2000", "2000 FM"],
        "vara-hf" | "mercury" => &["500", "2300", "2750"],
        "vara-fm" | "vardefm" => &["NARROW", "WIDE"],
        "xara" => &["500", "2300", "2750", "FM NARROW", "FM WIDE"],
        "data2g" => &["500", "1200", "2400"],
        "aether-hf" => &["500", "2300"],
        "modem73" => &["2400"],
        _ => &[],
    }
}

/// "The service code names the modem" (modes.md): these modems are listed under their own code,
/// and their codes mean those modems.
pub const MODEM_CODES: [(&str, &str); 7] = [
    ("mercury", "MERCURY"),
    ("xara", "XARA"),
    ("data2g", "DATA2G"),
    ("aether-hf", "AETHER"),
    ("modem73", "MODEM73"),
    ("ion-hf", "IONHF"),
    ("vardefm", "VARDEFM"),
];

/// The code a channel is listed under when none is given.
pub fn default_code(modem: &str) -> &'static str {
    MODEM_CODES
        .iter()
        .find(|(m, _)| *m == modem)
        .map_or("PUBLIC", |(_, c)| c)
}

/// `14.110`, `14.110MHz`, `14110kHz`, `14110000`, `14110000Hz` to Hz. A bare number with a dot or
/// under 1000 is MHz, a bare integer from 100000 is Hz; anything between is ambiguous.
pub fn parse_frequency(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase().replace([' ', '_'], "");
    let bad = || format!("frequency {s:?}: use 14.110 (MHz), 14110kHz or 14110000 (Hz)");
    let (num, mult) = if let Some(n) = t.strip_suffix("mhz") {
        (n, 1e6)
    } else if let Some(n) = t.strip_suffix("khz") {
        (n, 1e3)
    } else if let Some(n) = t.strip_suffix("hz") {
        (n, 1.0)
    } else {
        let v: f64 = t.parse().map_err(|_| bad())?;
        if t.contains('.') || v < 1000.0 {
            (t.as_str(), 1e6)
        } else if v >= 100_000.0 {
            (t.as_str(), 1.0)
        } else {
            return Err(bad());
        }
    };
    let v: f64 = num.parse().map_err(|_| bad())?;
    let hz = (v * mult).round();
    if !(100_000.0..=1_300_000_000.0).contains(&hz) {
        return Err(format!("frequency {s:?} is outside 100 kHz to 1.3 GHz"));
    }
    Ok(hz as u64)
}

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

#[derive(Debug, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct Config {
    pub atlas: Atlas,
    pub rig: Rig,
    pub beacon: Beacon,
    pub detect: Detect,
    pub node: Vec<Node>,
}

#[derive(Debug, Deserialize, Serialize)]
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

#[derive(Debug, Deserialize, Serialize)]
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

#[derive(Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Beacon {
    pub heartbeat_s: u64,
    pub report_frequency: bool,
    pub report_busy: bool,
    /// Send `detected` (needs `[detect] enabled`).
    pub report_detected: bool,
    pub sync_channels: Sync,
    /// Hours between channel syncs with Atlas (when sync_channels is pull or push).
    pub sync_every_h: u64,
}

impl Default for Beacon {
    fn default() -> Self {
        Beacon {
            heartbeat_s: 120,
            report_frequency: false,
            report_busy: false,
            report_detected: false,
            sync_channels: Sync::Off,
            sync_every_h: 6,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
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

#[derive(Debug, Deserialize, Serialize, Default)]
pub struct Node {
    pub callsign: String,
    /// Empty: look the id up by callsign via GET /api/v1/me/gateways.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub channel: Vec<Channel>,
}

/// A channel. (frequency_hz, modem, variant) is its identity on Atlas; `host` is local only.
#[derive(Debug, Deserialize, Serialize, Default, Clone, PartialEq)]
pub struct Channel {
    pub modem: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_hz: Option<u64>,
    /// Atlas service code (default PUBLIC, or the modem's own code: see MODEM_CODES).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_code: Option<String>,
    /// The modem's TCP host:port, for detection (default: the modem's usual port on this machine).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

impl Channel {
    /// The Atlas identity, or None without a frequency (such a row is local only).
    pub fn key(&self) -> Option<(u64, String, String)> {
        Some((
            self.frequency_hz?,
            self.modem.clone(),
            self.variant.clone().unwrap_or_default(),
        ))
    }

    pub fn code(&self) -> String {
        self.service_code
            .clone()
            .unwrap_or_else(|| default_code(&self.modem).into())
    }

    /// The strict check for rows being added, edited or pushed (Atlas's rules plus the Spec's
    /// "the service code names the modem"). Loading a config stays lenient so an upgrade never
    /// stops a working install; `check` reports what this finds.
    pub fn check(&self) -> Result<(), String> {
        if !MODEMS.contains(&self.modem.as_str()) {
            return Err(format!(
                "modem {:?} is not an Atlas modem id ({})",
                self.modem,
                MODEMS.join(", ")
            ));
        }
        if let Some(v) = &self.variant {
            let ok = variants(&self.modem);
            if v.trim().is_empty() || v.len() > 32 || (!ok.is_empty() && !ok.contains(&v.as_str()))
            {
                return Err(format!(
                    "variant {v:?} is not valid for {} ({})",
                    self.modem,
                    if ok.is_empty() {
                        "free text, 1-32 characters".into()
                    } else {
                        ok.join(", ")
                    }
                ));
            }
        }
        // No frequency is allowed: such a row only names the modem (local only, never pushed).
        if let Some(f) = self
            .frequency_hz
            .filter(|f| !(100_000..=1_300_000_000).contains(f))
        {
            return Err(format!("frequency {f} Hz is outside 100 kHz to 1.3 GHz"));
        }
        if let Some(c) = &self.service_code {
            if c.is_empty()
                || c.len() > 16
                || !c
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err(format!(
                    "service code {c:?}: 1-16 capital letters or digits"
                ));
            }
            let own = MODEM_CODES
                .iter()
                .find(|(m, _)| *m == self.modem)
                .map(|(_, c)| *c);
            let named = MODEM_CODES.iter().find(|(_, mc)| *mc == c).map(|(m, _)| *m);
            if let Some(own) = own.filter(|o| o != c) {
                return Err(format!(
                    "{} channels are listed under {own} (the service code names the modem)",
                    self.modem
                ));
            }
            if let Some(m) = named.filter(|m| *m != self.modem) {
                return Err(format!(
                    "service code {c} means the {m} modem (the service code names the modem)"
                ));
            }
        }
        if let Some(h) = self.host.as_ref().filter(|h| host_port(h).is_none()) {
            return Err(format!("host {h:?} must be host:port"));
        }
        Ok(())
    }
}

/// `[beacon] sync_channels`: whether Atlas's channel list feeds the beacon (pull) or the
/// config's list goes to Atlas (push). See docs/channels.md for the rule.
#[derive(Debug, Deserialize, Serialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Sync {
    #[default]
    Off,
    Pull,
    Push,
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
            if let Some(h) = c.host.as_ref().filter(|h| host_port(h).is_none()) {
                bail!("channel host {h:?} must be host:port");
            }
        }
        if !(10..=3600).contains(&self.detect.interval_s) {
            bail!("[detect] interval_s must be 10 to 3600");
        }
        if !(1..=168).contains(&self.beacon.sync_every_h) {
            bail!("[beacon] sync_every_h must be 1 to 168");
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

/// Replace node `i`'s channel list in a config text (the rest of the file stays as parsed;
/// comments are not kept), checking new or changed rows strictly, then validate the result.
pub fn set_channels(text: &str, i: usize, channels: &[Channel]) -> Result<String> {
    let old = Config::parse(text)?
        .node
        .into_iter()
        .nth(i)
        .map(|n| n.channel)
        .unwrap_or_default();
    for (n, c) in channels.iter().enumerate() {
        if !old.contains(c) {
            c.check()
                .map_err(|e| anyhow::anyhow!("channel {}: {e}", n + 1))?;
        }
    }
    let keys: Vec<_> = channels.iter().filter_map(Channel::key).collect();
    if let Some(k) = keys
        .iter()
        .enumerate()
        .find(|(n, k)| keys[..*n].contains(k))
        .map(|(_, k)| k)
    {
        bail!("{} Hz {} {} is listed twice", k.0, k.1, k.2.trim());
    }
    write_channels(text, i, channels)
}

/// `set_channels` without the strict row check (for rows taken from Atlas or kept as they were).
pub fn write_channels(text: &str, i: usize, channels: &[Channel]) -> Result<String> {
    let mut doc: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| anyhow::anyhow!("current config: {}", e.message()))?;
    let node = doc
        .get_mut("node")
        .and_then(|n| n.as_array_mut())
        .and_then(|a| a.get_mut(i))
        .and_then(|n| n.as_table_mut())
        .with_context(|| format!("no [[node]] number {}", i + 1))?;
    if channels.is_empty() {
        node.remove("channel");
    } else {
        node.insert("channel".into(), toml::Value::try_from(channels)?);
    }
    let out = toml::to_string(&doc)?;
    Config::parse(&out)?;
    Ok(out)
}

/// Where the key goes and who mints it: never changed over the control socket, so a member of the
/// beacon's group can't point the key at another server (edit the file as its owner instead).
const PROTECTED: [&str; 3] = ["atlas.url", "atlas.issuer", "atlas.key_file"];

/// Set dotted keys (`beacon.report_frequency`, `node.0.channel.1.host`) in a config text, then
/// validate the result. Comments are not kept (the caller keeps a `.bak`).
pub fn set_keys(text: &str, set: &serde_json::Map<String, serde_json::Value>) -> Result<String> {
    set_keys_as(text, set, true)
}

/// `set_keys` for the installer, which runs as the config's owner and may set the protected keys.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn set_keys_as(
    text: &str,
    set: &serde_json::Map<String, serde_json::Value>,
    protect: bool,
) -> Result<String> {
    let mut doc: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| anyhow::anyhow!("current config: {}", e.message()))?;
    for (k, v) in set {
        if protect && PROTECTED.contains(&k.as_str()) {
            bail!("{k} can't be changed over the control socket; edit the file");
        }
        let v = toml::Value::try_from(v).map_err(|e| anyhow::anyhow!("{k}: {e}"))?;
        let parts: Vec<&str> = k.split('.').collect();
        set_path(&mut doc, &parts, v).with_context(|| format!("setting {k}"))?;
    }
    let out = toml::to_string(&doc)?;
    Config::parse(&out)?;
    Ok(out)
}

fn set_path(t: &mut toml::Table, parts: &[&str], v: toml::Value) -> Result<()> {
    let (first, rest) = parts.split_first().context("empty key")?;
    if rest.is_empty() {
        t.insert(first.to_string(), v);
        return Ok(());
    }
    let next = t
        .entry(first.to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    set_value(next, rest, v)
}

fn set_value(cur: &mut toml::Value, parts: &[&str], v: toml::Value) -> Result<()> {
    match cur {
        toml::Value::Table(t) => set_path(t, parts, v),
        toml::Value::Array(a) => {
            let i: usize = parts[0].parse().context("expected an index")?;
            let item = a.get_mut(i).with_context(|| format!("no item {i}"))?;
            if parts.len() == 1 {
                *item = v;
                Ok(())
            } else {
                set_value(item, &parts[1..], v)
            }
        }
        _ => bail!("{} is not a table", parts[0]),
    }
}

/// A full replacement text for `old`: valid, and the protected fields unchanged.
pub fn check_replacement(old: &str, new: &str) -> Result<()> {
    let (a, b) = (Config::parse(old)?, Config::parse(new)?);
    if (&a.atlas.url, &a.atlas.issuer, &a.atlas.key_file)
        != (&b.atlas.url, &b.atlas.issuer, &b.atlas.key_file)
    {
        bail!(
            "{} can't be changed over the control socket; edit the file",
            PROTECTED.join(", ")
        );
    }
    Ok(())
}

/// Replace the config file atomically: temp file with the old file's permissions, the old text
/// kept as `<file>.bak`, then rename.
pub fn write_atomic(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("toml.tmp");
    let perms = std::fs::metadata(path).map(|m| m.permissions()).ok();
    let mut f =
        std::fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
    if let Some(p) = perms {
        std::fs::set_permissions(&tmp, p)?;
    }
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    if path.exists() {
        std::fs::copy(path, path.with_extension("toml.bak"))
            .with_context(|| format!("backing up {}", path.display()))?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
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

    /// docs/configuration.md names every key the config takes (and no key it doesn't).
    #[test]
    fn config_reference_matches_the_structs() {
        let mut cfg = Config::default();
        cfg.node.push(Node {
            callsign: "A".into(),
            channel: vec![Channel {
                variant: Some("x".into()),
                frequency_hz: Some(1),
                service_code: Some("x".into()),
                host: Some("x".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let doc: toml::Table = toml::to_string(&cfg).unwrap().parse().unwrap();
        let mut keys = Vec::new();
        for (sect, v) in &doc {
            let t = match v {
                toml::Value::Array(a) => a[0].as_table().unwrap(),
                v => v.as_table().unwrap(),
            };
            for (k, v) in t {
                match v {
                    toml::Value::Array(a) => {
                        for k2 in a[0].as_table().unwrap().keys() {
                            keys.push(format!("{sect}.{k}.{k2}"));
                        }
                    }
                    _ => keys.push(format!("{sect}.{k}")),
                }
            }
        }
        let md = include_str!("../docs/configuration.md");
        for k in &keys {
            assert!(
                md.contains(&format!("`{k}`")),
                "docs/configuration.md lacks `{k}`"
            );
        }
        let documented = md.lines().filter(|l| l.starts_with("| `")).count();
        assert_eq!(documented, keys.len(), "one table row per key: {keys:?}");
    }

    #[test]
    fn frequencies() {
        for (s, hz) in [
            ("14.110", 14_110_000),
            ("14.110 MHz", 14_110_000),
            ("14110kHz", 14_110_000),
            ("14110000", 14_110_000),
            ("14110000Hz", 14_110_000),
            ("145.05", 145_050_000),
            ("7", 7_000_000),
            ("3.5875", 3_587_500),
        ] {
            assert_eq!(parse_frequency(s), Ok(hz), "{s}");
        }
        for s in ["14110", "abc", "", "2000MHz", "50kHz"] {
            assert!(parse_frequency(s).is_err(), "{s}");
        }
    }

    #[test]
    fn channel_rules() {
        let c = |m: &str, v: Option<&str>, code: Option<&str>| Channel {
            modem: m.into(),
            variant: v.map(String::from),
            frequency_hz: Some(14_105_000),
            service_code: code.map(String::from),
            host: None,
        };
        assert!(c("vara-hf", Some("2300"), None).check().is_ok());
        assert!(
            c("vara-hf", Some("2400"), None)
                .check()
                .unwrap_err()
                .contains("500, 2300, 2750")
        );
        assert!(
            c("whale", Some("anything"), None).check().is_ok(),
            "no list: free text"
        );
        assert!(
            c("vara", None, None)
                .check()
                .unwrap_err()
                .contains("not an Atlas modem")
        );
        assert!(c("vara-hf", None, Some("EMCOMM")).check().is_ok());
        assert!(c("vara-hf", None, Some("emcomm")).check().is_err());
        assert!(
            c("mercury", None, Some("PUBLIC"))
                .check()
                .unwrap_err()
                .contains("MERCURY")
        );
        assert!(c("mercury", None, Some("MERCURY")).check().is_ok());
        assert!(
            c("vara-hf", None, Some("XARA"))
                .check()
                .unwrap_err()
                .contains("xara modem")
        );
        assert_eq!(c("aether-hf", None, None).code(), "AETHER");
        assert_eq!(c("ardop", None, None).code(), "PUBLIC");
        let none = Channel {
            frequency_hz: None,
            ..c("vara-hf", None, None)
        };
        assert!(none.check().is_ok() && none.key().is_none());
    }

    #[test]
    fn set_channels_keeps_the_rest_and_checks_new_rows() {
        let text = "[beacon]\nheartbeat_s = 300\n[[node]]\ncallsign = \"A\"\n[[node.channel]]\nmodem = \"whale\"\nvariant = \"\"\n";
        let old = Config::parse(text).unwrap().node[0].channel.clone();
        // The old row would fail the strict check (empty variant) but is kept as it was.
        let mut list = old.clone();
        list.push(Channel {
            modem: "vara-hf".into(),
            frequency_hz: Some(7_101_500),
            ..Default::default()
        });
        let out = set_channels(text, 0, &list).unwrap();
        let cfg = Config::parse(&out).unwrap();
        assert_eq!(cfg.beacon.heartbeat_s, 300);
        assert_eq!(cfg.node[0].channel, list);
        list.push(Channel {
            modem: "vara-hf".into(),
            frequency_hz: Some(7_101_500),
            ..Default::default()
        });
        assert!(
            set_channels(text, 0, &list)
                .unwrap_err()
                .to_string()
                .contains("twice")
        );
        list.pop();
        list.push(Channel {
            modem: "nope".into(),
            ..Default::default()
        });
        assert!(set_channels(text, 0, &list).is_err());
        assert!(
            Config::parse(&set_channels(text, 0, &[]).unwrap())
                .unwrap()
                .node[0]
                .channel
                .is_empty()
        );
        assert!(
            Config::parse("[beacon]\nsync_channels = \"pull\"\n[[node]]\ncallsign = \"A\"\n")
                .unwrap()
                .beacon
                .sync_channels
                == Sync::Pull
        );
        assert!(
            Config::parse("[beacon]\nsync_channels = \"both\"\n[[node]]\ncallsign = \"A\"\n")
                .is_err()
        );
    }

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

    #[test]
    fn set_keys_validates_and_protects() {
        let set = |k: &str, v: serde_json::Value| {
            let mut m = serde_json::Map::new();
            m.insert(k.into(), v);
            set_keys(MIN, &m)
        };
        let out = set("beacon.report_frequency", serde_json::json!(true)).unwrap();
        assert!(Config::parse(&out).unwrap().beacon.report_frequency);
        let out = set(
            "node.0.id",
            serde_json::json!("0b9b3c8e-1f0a-4d6e-9a43-5c1b2d3e4f50"),
        )
        .unwrap();
        assert_eq!(Config::parse(&out).unwrap().node[0].id.len(), 36);
        assert!(
            set("beacon.heartbeat_s", serde_json::json!(5)).is_err(),
            "validated"
        );
        assert!(set("node.3.id", serde_json::json!("x")).is_err());
        for k in PROTECTED {
            let e = set(k, serde_json::json!("https://evil.example")).unwrap_err();
            assert!(e.to_string().contains("control socket"), "{e}");
        }
        assert!(
            set("atlas.secret", serde_json::json!("ormk_x")).is_err(),
            "a key never lands in the config"
        );
        assert!(check_replacement(MIN, &format!("[beacon]\nreport_busy = true\n{MIN}")).is_ok());
        assert!(
            check_replacement(
                MIN,
                &format!("[atlas]\nurl = \"https://evil.example\"\n{MIN}")
            )
            .is_err()
        );
    }

    #[test]
    fn atomic_config_write_keeps_a_backup() {
        let dir = std::env::temp_dir().join(format!("beacon-cfgw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(FILE_NAME);
        std::fs::write(&p, MIN).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        write_atomic(&p, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(dir.join("beacon.toml.bak")).unwrap(),
            MIN
        );
        assert!(!dir.join("beacon.toml.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(m & 0o777, 0o640, "permissions kept");
        }
        std::fs::remove_dir_all(&dir).unwrap();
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
