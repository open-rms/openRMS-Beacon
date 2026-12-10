//! What the Linux and Windows installers share: the options, exit codes, and how a config and
//! a key come from the flags. Never prints the key.

use crate::config::{self, Config};
use serde_json::json;
use std::path::PathBuf;

/// Exit codes (docs/PLAN.md): done, failed, refused, installed but not running.
pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_REFUSED: i32 = 2;
pub const EXIT_NOT_RUNNING: i32 = 3;

#[derive(Debug, Default, Clone)]
pub struct Opts {
    pub yes: bool,
    pub user: bool,
    pub config: Option<PathBuf>,
    pub callsign: Option<String>,
    pub atlas_url: Option<String>,
    pub rigctld: Option<String>,
    pub key_file: Option<PathBuf>,
    pub key_from_env: Option<String>,
    pub no_start: bool,
    pub no_enable: bool,
    pub no_gui_autostart: bool,
    pub dry_run: bool,
    pub json: bool,
    pub root: Option<PathBuf>,
    pub purge: bool,
}

#[derive(Debug)]
pub struct Refused(pub String);

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// A fresh config from the flags. Privacy opt-ins stay off.
pub fn new_config(
    callsign: &str,
    atlas: Option<&str>,
    rigctld: Option<&str>,
    key_file: &str,
) -> String {
    format!(
        "# openrms-beacon config, written by `openrms-beacon service install`.\n\
         # All privacy opt-ins (report_frequency, report_detected, ...) are off; see\n\
         # beacon.example.toml for every setting. Change values with `openrms-beacon config set`.\n\n\
         [atlas]\nurl = {}\nkey_file = {}\n\n[rig]\nrigctld = {}\n\n[[node]]\ncallsign = {}\n",
        toml_str(atlas.unwrap_or("https://atlas.openrms.dev")),
        toml_str(key_file),
        toml_str(rigctld.unwrap_or("127.0.0.1:4532")),
        toml_str(callsign.trim()),
    )
}

/// The config to install: --config F, else the existing one, else new from the flags; then the
/// flags win. `default_key`: key_file for a new config.
pub fn config_text(o: &Opts, existing: Option<&str>, default_key: &str) -> Result<String, Refused> {
    let base = match &o.config {
        Some(p) => Some(
            std::fs::read_to_string(p)
                .map_err(|e| Refused(format!("--config {}: {e}", p.display())))?,
        ),
        None => existing.map(String::from),
    };
    let text = match base {
        Some(t) => {
            let cur = Config::parse(&t).map_err(|e| Refused(format!("config: {e:#}")))?;
            let mut set = serde_json::Map::new();
            if let Some(c) = o
                .callsign
                .as_deref()
                .filter(|c| cur.node[0].callsign != c.trim())
            {
                set.insert("node.0.callsign".into(), json!(c.trim()));
                set.insert("node.0.id".into(), json!("")); // another gateway: look it up again
            }
            if let Some(u) = o.atlas_url.as_deref().filter(|u| cur.atlas.url != *u) {
                set.insert("atlas.url".into(), json!(u));
            }
            if let Some(r) = o.rigctld.as_deref().filter(|r| cur.rig.rigctld != *r) {
                set.insert("rig.rigctld".into(), json!(r));
            }
            if set.is_empty() {
                t
            } else {
                config::set_keys_as(&t, &set, false).map_err(|e| Refused(format!("{e:#}")))?
            }
        }
        None => {
            let c = o.callsign.as_deref().ok_or_else(|| {
                Refused("a new install needs --callsign (or --config <file>)".into())
            })?;
            new_config(c, o.atlas_url.as_deref(), o.rigctld.as_deref(), default_key)
        }
    };
    Ok(text)
}

/// The key from --key-file or --key-from-env (never argv), or None.
pub fn key_from_flags(o: &Opts) -> Result<Option<String>, Refused> {
    let key = match (&o.key_file, &o.key_from_env) {
        (Some(_), Some(_)) => {
            return Err(Refused(
                "give --key-file or --key-from-env, not both".into(),
            ));
        }
        (Some(p), None) => Some(
            std::fs::read_to_string(p)
                .map_err(|e| Refused(format!("--key-file {}: {e}", p.display())))?,
        ),
        (None, Some(var)) => Some(
            std::env::var(var)
                .ok()
                .filter(|k| !k.trim().is_empty())
                .ok_or_else(|| Refused(format!("--key-from-env: {var} is not set")))?,
        ),
        (None, None) => None,
    };
    Ok(key)
}
