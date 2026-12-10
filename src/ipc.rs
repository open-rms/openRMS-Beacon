//! Control socket: newline-delimited JSON, one request per line, one response per line.
//!
//!   request:  {"id": 1, "method": "status", "params": {...}}       (id and params optional)
//!   response: {"id": 1, "ok": true, "result": ...} | {"id": 1, "ok": false, "error": "..."}
//!
//! Unix socket: `$RUNTIME_DIRECTORY/ctl.sock` under systemd (`/run/openrms-beacon/ctl.sock`,
//! group openrms-beacon, 0660), else `$XDG_RUNTIME_DIR/openrms-beacon/ctl.sock`;
//! `OPENRMS_BEACON_SOCKET` overrides both. Windows (loopback TCP plus a token file) is a stub.
//! No answer ever contains the API key; config.set can't change where the key is sent.

use crate::config::{self, Config};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Every method, for `help` and errors.
pub const METHODS: &[&str] = &[
    "status",
    "config.get",
    "config.set",
    "reload",
    "logs.tail",
    "check",
    "state.get",
    "state.set",
    "state.clear",
    "channels.set",
    "channels.pull",
    "channels.push",
];

/// A method the main loop must run (it owns the key and the gateway ids).
pub struct Call {
    pub method: String,
    pub params: Value,
    pub reply: Sender<Result<Value, String>>,
}

pub struct Ctl {
    pub snapshot: Arc<Mutex<Value>>,
    pub tx: Sender<Call>,
    pub cfg_path: PathBuf,
}

impl Ctl {
    /// One request line in, one response line out (without the newline).
    pub fn handle_line(&self, line: &str) -> String {
        let (id, r) = match serde_json::from_str::<Value>(line) {
            Ok(req) => {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or_default();
                (id, self.dispatch(method, &req["params"]))
            }
            Err(e) => (Value::Null, Err(format!("bad request: {e}"))),
        };
        match r {
            Ok(result) => json!({"id": id, "ok": true, "result": result}),
            Err(e) => json!({"id": id, "ok": false, "error": e}),
        }
        .to_string()
    }

    pub fn dispatch(&self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "status" => Ok(self
                .snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()),
            "config.get" => Ok(json!({
                "path": self.cfg_path.display().to_string(),
                "toml": self.read_config()?,
            })),
            "config.set" => self.config_set(params),
            "logs.tail" => {
                let n = params["n"].as_u64().unwrap_or(100) as usize;
                Ok(json!({"lines": crate::log_tail(n)}))
            }
            "check" => {
                let (ok, lines) = crate::check_lines(&self.cfg_path);
                Ok(json!({"ok": ok, "lines": lines}))
            }
            "channels.set" => self.channels_set(params),
            "channels.pull" => self.channels_pull(params),
            "reload" | "state.get" | "state.set" | "state.clear" | "channels.push" => {
                self.call(method, params)
            }
            _ => Err(format!(
                "unknown method {method:?}; known: {}",
                METHODS.join(", ")
            )),
        }
    }

    fn read_config(&self) -> Result<String, String> {
        std::fs::read_to_string(&self.cfg_path)
            .map_err(|e| format!("reading {}: {e}", self.cfg_path.display()))
    }

    /// `{"set": {"beacon.report_frequency": true}}` or `{"toml": "<whole file>"}`: validated,
    /// written atomically (old file kept as .bak), then reloaded.
    fn config_set(&self, params: &Value) -> Result<Value, String> {
        let old = self.read_config()?;
        let new = if let Some(set) = params["set"].as_object() {
            config::set_keys(&old, set).map_err(|e| format!("{e:#}"))?
        } else if let Some(text) = params["toml"].as_str() {
            config::check_replacement(&old, text).map_err(|e| format!("{e:#}"))?;
            text.to_string()
        } else {
            return Err("config.set needs params.set (dotted keys) or params.toml".into());
        };
        self.write_reload(&new)
    }

    /// Validate, write atomically (.bak kept) and reload; the config.set tail.
    fn write_reload(&self, new: &str) -> Result<Value, String> {
        Config::parse(new).map_err(|e| format!("{e:#}"))?;
        config::write_atomic(&self.cfg_path, new).map_err(|e| format!("{e:#}"))?;
        let reload = self.call("reload", &Value::Null);
        Ok(json!({
            "written": self.cfg_path.display().to_string(),
            "backup": self.cfg_path.with_extension("toml.bak").display().to_string(),
            "reload": match reload { Ok(v) => v, Err(e) => json!({"error": e}) },
        }))
    }

    /// The first node's channels in the file now, and the file.
    fn local_channels(&self) -> Result<(String, Vec<config::Channel>), String> {
        let old = self.read_config()?;
        let cfg = Config::parse(&old).map_err(|e| format!("{e:#}"))?;
        let list = cfg
            .node
            .into_iter()
            .next()
            .map(|n| n.channel)
            .unwrap_or_default();
        Ok((old, list))
    }

    /// `{"channels": [...], "base": [...]}`: the node's whole channel list. With `base` (the list
    /// the caller started from), refuses if the file changed meanwhile.
    fn channels_set(&self, params: &Value) -> Result<Value, String> {
        let (old, now) = self.local_channels()?;
        let parse = |v: &Value| -> Result<Vec<config::Channel>, String> {
            serde_json::from_value(v.clone()).map_err(|e| format!("bad channel list: {e}"))
        };
        if !params["base"].is_null() && parse(&params["base"])? != now {
            return Err("the channels changed since you loaded them; look again".into());
        }
        let new = config::set_channels(&old, 0, &parse(&params["channels"])?)
            .map_err(|e| format!("{e:#}"))?;
        self.write_reload(&new)
    }

    /// Atlas -> config: `{"apply": false}` shows the diff, `{"apply": true}` writes it.
    fn channels_pull(&self, params: &Value) -> Result<Value, String> {
        let a = self.call("channels.atlas", params)?;
        let (old, local) = self.local_channels()?;
        let atlas = a["channels"].as_array().cloned().unwrap_or_default();
        let (list, plan) = crate::channels::plan_pull(&local, &atlas);
        let mut out = json!({"node": a["node"], "readOnly": a["readOnly"], "diff": plan.diff, "changed": plan.changed});
        if params["apply"] == true && plan.changed {
            // Rows Atlas holds are taken as they are (Atlas checked them), so no strict check.
            let new = config::write_channels(&old, 0, &list).map_err(|e| format!("{e:#}"))?;
            out["result"] = self.write_reload(&new)?;
        }
        Ok(out)
    }

    fn call(&self, method: &str, params: &Value) -> Result<Value, String> {
        let (reply, rx) = channel();
        self.tx
            .send(Call {
                method: method.into(),
                params: params.clone(),
                reply,
            })
            .map_err(|_| "the beacon is shutting down")?;
        rx.recv_timeout(Duration::from_secs(90))
            .map_err(|_| "the beacon did not answer in time".to_string())?
    }
}

/// Where the daemon listens, first first; the CLI tries them all.
pub fn socket_paths() -> Vec<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = env("OPENRMS_BEACON_SOCKET") {
        return vec![p];
    }
    let mut v = Vec::new();
    v.extend(env("RUNTIME_DIRECTORY").map(|d| d.join("ctl.sock")));
    v.extend(env("XDG_RUNTIME_DIR").map(|d| d.join("openrms-beacon").join("ctl.sock")));
    v.push("/run/openrms-beacon/ctl.sock".into());
    v
}

/// Listen on `path` in the background.
#[cfg(unix)]
pub fn serve(path: &Path, ctl: Ctl) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    if let Some(dir) = path.parent().filter(|d| !d.exists()) {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "another beacon is already listening there",
            ));
        }
        std::fs::remove_file(path)?; // stale, from a crash
    }
    let l = UnixListener::bind(path)?;
    // Group members (the sysop, under systemd) may connect; nobody else.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    let ctl = Arc::new(ctl);
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let ctl = ctl.clone();
            std::thread::spawn(move || {
                let Ok(r) = s.try_clone() else { return };
                let mut w = s;
                // 1 MiB per connection is plenty for any request.
                for line in BufReader::new(r.take(1 << 20)).lines() {
                    let Ok(line) = line else { break };
                    if line.trim().is_empty() {
                        continue;
                    }
                    if writeln!(w, "{}", ctl.handle_line(&line)).is_err() {
                        break;
                    }
                }
            });
        }
    });
    Ok(())
}

#[cfg(not(unix))]
pub fn serve(_path: &Path, _ctl: Ctl) -> std::io::Result<()> {
    // shortcut: Windows control (loopback TCP plus a token file) comes with the Windows Service phase.
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the control socket is not available on Windows yet",
    ))
}

pub enum CallError {
    /// No daemon answered at any of these paths.
    NoDaemon(Vec<PathBuf>),
    Failed(String),
}

/// Send one request to the running daemon and return its `result`.
#[cfg(unix)]
pub fn request(method: &str, params: Value) -> Result<Value, CallError> {
    use std::os::unix::net::UnixStream;
    let paths = socket_paths();
    let Some(s) = paths.iter().find_map(|p| UnixStream::connect(p).ok()) else {
        return Err(CallError::NoDaemon(paths));
    };
    request_on(s, method, params)
}

#[cfg(unix)]
pub fn request_on(
    mut s: std::os::unix::net::UnixStream,
    method: &str,
    params: Value,
) -> Result<Value, CallError> {
    use std::io::{BufRead, BufReader, Write};
    let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
    let req = json!({"id": 1, "method": method, "params": params});
    writeln!(s, "{req}").map_err(|e| CallError::Failed(e.to_string()))?;
    let mut line = String::new();
    BufReader::new(&s)
        .read_line(&mut line)
        .map_err(|e| CallError::Failed(e.to_string()))?;
    let v: Value = serde_json::from_str(&line)
        .map_err(|e| CallError::Failed(format!("bad answer from the beacon: {e}")))?;
    if v["ok"] == true {
        Ok(v["result"].clone())
    } else {
        Err(CallError::Failed(
            v["error"].as_str().unwrap_or("failed").into(),
        ))
    }
}

#[cfg(not(unix))]
pub fn request(_method: &str, _params: Value) -> Result<Value, CallError> {
    Err(CallError::NoDaemon(Vec::new()))
}
