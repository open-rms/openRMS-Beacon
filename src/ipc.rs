//! Control socket: newline-delimited JSON, one request per line, one response per line.
//!
//!   request:  {"id": 1, "method": "status", "params": {...}}       (id and params optional)
//!   response: {"id": 1, "ok": true, "result": ...} | {"id": 1, "ok": false, "error": "..."}
//!
//! Unix socket: `$RUNTIME_DIRECTORY/ctl.sock` under systemd (`/run/openrms-beacon/ctl.sock`,
//! group openrms-beacon, 0660), else `$XDG_RUNTIME_DIR/openrms-beacon/ctl.sock`;
//! `OPENRMS_BEACON_SOCKET` overrides both. Windows: loopback TCP on an ephemeral port; the first
//! line of each connection is a 256-bit token from the `ctl` file (see `ctl_paths`), which the
//! folder's ACL lets only those who may control the beacon read. `OPENRMS_BEACON_CTL` selects
//! that channel on any OS.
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

/// The loopback TCP control channel's file (`port\ntoken`): `OPENRMS_BEACON_CTL` on any OS (tests,
/// or to pick it on Linux), else the Windows locations: the service's under %ProgramData%, a
/// foreground `run`'s under %LOCALAPPDATA%. Empty on Linux without the override.
pub fn ctl_paths() -> Vec<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = env("OPENRMS_BEACON_CTL") {
        return vec![p];
    }
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut v = Vec::new();
    v.extend(env("ProgramData").map(|d| d.join("openrms-beacon").join("ctl")));
    v.extend(env("LOCALAPPDATA").map(|d| d.join("openrms-beacon").join("ctl")));
    v
}

/// Where the daemon listens, first first; the CLI tries them all (Unix sockets).
pub fn socket_paths() -> Vec<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = env("OPENRMS_BEACON_SOCKET") {
        return vec![p];
    }
    if !cfg!(unix) {
        return Vec::new();
    }
    let mut v = Vec::new();
    v.extend(env("RUNTIME_DIRECTORY").map(|d| d.join("ctl.sock")));
    v.extend(env("XDG_RUNTIME_DIR").map(|d| d.join("openrms-beacon").join("ctl.sock")));
    v.push("/run/openrms-beacon/ctl.sock".into());
    v
}

/// Start the control channel for `run`: loopback TCP + token on Windows (or with
/// `OPENRMS_BEACON_CTL`), else the Unix socket. `service`: the Windows service's file location.
/// Returns where it is, for the log and for `unlisten`.
pub fn listen(ctl: Ctl, service: bool) -> std::io::Result<PathBuf> {
    let tcp = ctl_paths();
    if !tcp.is_empty() {
        // The override, else the service's (first) or a foreground run's (second) location.
        let path = match tcp.len() {
            1 => tcp[0].clone(),
            _ if service => tcp[0].clone(),
            _ => tcp[1].clone(),
        };
        serve_tcp(&path, ctl)?;
        return Ok(path);
    }
    let path = socket_paths()
        .into_iter()
        .next()
        .ok_or_else(|| std::io::Error::other("no place for a control socket"))?;
    serve(&path, ctl)?;
    Ok(path)
}

/// One connection: request lines in, response lines out, 1 MiB at most.
fn serve_conn(ctl: &Ctl, r: impl std::io::Read, mut w: impl std::io::Write) {
    use std::io::{BufRead, BufReader};
    for line in BufReader::new(r.take(1 << 20)).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if writeln!(w, "{}", ctl.handle_line(&line)).is_err() {
            break;
        }
    }
}

/// Listen on `path` in the background.
#[cfg(unix)]
pub fn serve(path: &Path, ctl: Ctl) -> std::io::Result<()> {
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
                if let Ok(r) = s.try_clone() {
                    serve_conn(&ctl, r, s);
                }
            });
        }
    });
    Ok(())
}

#[cfg(not(unix))]
pub fn serve(_path: &Path, _ctl: Ctl) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no Unix sockets here; the control channel is loopback TCP (OPENRMS_BEACON_CTL)",
    ))
}

/// 256 random bits as hex.
fn new_token() -> std::io::Result<String> {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| std::io::Error::other("no system randomness"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Compare without leaking where the first difference is.
fn same_token(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The TCP channel's handshake: the first line is the token; the answer is one line,
/// `{"ok":true}` or an error (then the connection closes).
fn handshake(token: &str, s: &mut (impl std::io::Read + std::io::Write)) -> bool {
    use std::io::{BufRead, BufReader, Read};
    let mut line = Vec::new();
    // At most a token's length plus a newline is read here, so nothing after it is lost.
    let ok = BufReader::with_capacity(1, (&mut *s).take(token.len() as u64 + 2))
        .read_until(b'\n', &mut line)
        .is_ok()
        && same_token(line.trim_ascii(), token.as_bytes());
    let reply = if ok {
        r#"{"ok":true}"#
    } else {
        r#"{"ok":false,"error":"bad token"}"#
    };
    let _ = writeln!(s, "{reply}");
    ok
}

/// Loopback TCP on an ephemeral port; `port\ntoken` written to `path` (readable by whoever may
/// control the beacon: the folder's ACL decides). Refuses if a live beacon answers there.
pub fn serve_tcp(path: &Path, ctl: Ctl) -> std::io::Result<()> {
    use std::net::{Ipv4Addr, TcpListener};
    if connect_tcp(path).is_some() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "another beacon is already listening there",
        ));
    }
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let token = new_token()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, format!("{}\n{token}\n", l.local_addr()?.port()))?;
    std::fs::rename(&tmp, path)?;
    let ctl = Arc::new(ctl);
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            if !s.peer_addr().is_ok_and(|a| a.ip().is_loopback()) {
                continue; // bound to 127.0.0.1, so never; but never serve anyone else
            }
            let (ctl, token) = (ctl.clone(), token.clone());
            std::thread::spawn(move || {
                let mut s = s;
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                if !handshake(&token, &mut s) {
                    return;
                }
                let _ = s.set_read_timeout(None);
                if let Ok(r) = s.try_clone() {
                    serve_conn(&ctl, r, s);
                }
            });
        }
    });
    Ok(())
}

/// Remove the TCP channel's file on a clean stop (only if it is still ours to remove).
pub fn unlisten(path: &Path) {
    if ctl_paths().iter().any(|p| p == path) {
        let _ = std::fs::remove_file(path);
    }
}

/// Connect to the TCP channel described by `path` and pass the handshake; None if nothing (or
/// not a beacon holding that token) answers there.
fn connect_tcp(path: &Path) -> Option<std::net::TcpStream> {
    use std::io::{BufRead, BufReader, Write};
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let token = lines.next()?.trim();
    let mut s = std::net::TcpStream::connect_timeout(
        &(std::net::Ipv4Addr::LOCALHOST, port).into(),
        Duration::from_secs(2),
    )
    .ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    writeln!(s, "{token}").ok()?;
    let mut ack = String::new();
    BufReader::with_capacity(1, &mut s)
        .read_line(&mut ack)
        .ok()?;
    let v: Value = serde_json::from_str(&ack).ok()?;
    (v["ok"] == true).then_some(s)
}

pub enum CallError {
    /// No daemon answered at any of these paths.
    NoDaemon(Vec<PathBuf>),
    Failed(String),
}

/// Send one request to the running daemon and return its `result`: over the TCP channel when
/// one is configured (Windows, or `OPENRMS_BEACON_CTL`), else the Unix socket.
pub fn request(method: &str, params: Value) -> Result<Value, CallError> {
    let tcp = ctl_paths();
    if !tcp.is_empty() {
        let Some(s) = tcp.iter().find_map(|p| connect_tcp(p)) else {
            return Err(CallError::NoDaemon(tcp));
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
        return request_on(s, method, params);
    }
    request_unix(method, params)
}

#[cfg(unix)]
fn request_unix(method: &str, params: Value) -> Result<Value, CallError> {
    use std::os::unix::net::UnixStream;
    let paths = socket_paths();
    let Some(s) = paths.iter().find_map(|p| UnixStream::connect(p).ok()) else {
        return Err(CallError::NoDaemon(paths));
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(120)));
    request_on(s, method, params)
}

#[cfg(not(unix))]
fn request_unix(_method: &str, _params: Value) -> Result<Value, CallError> {
    Err(CallError::NoDaemon(Vec::new()))
}

/// One request on an open connection (handshake already done for TCP).
pub fn request_on(
    mut s: impl std::io::Read + std::io::Write,
    method: &str,
    params: Value,
) -> Result<Value, CallError> {
    use std::io::{BufRead, BufReader};
    let req = json!({"id": 1, "method": method, "params": params});
    writeln!(s, "{req}").map_err(|e| CallError::Failed(e.to_string()))?;
    let mut line = String::new();
    BufReader::new(&mut s)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    fn ctl(dir: &Path) -> Ctl {
        let (tx, _rx) = channel();
        std::mem::forget(_rx); // keep the channel open; these tests only ask for `status`
        Ctl {
            snapshot: Arc::new(Mutex::new(json!({"software": "test"}))),
            tx,
            cfg_path: dir.join("beacon.toml"),
        }
    }

    #[test]
    fn token_compare() {
        assert!(same_token(b"abc", b"abc"));
        assert!(!same_token(b"abc", b"abd"));
        assert!(!same_token(b"abc", b"abcd"));
        assert!(!same_token(b"", b"a"));
        let t = new_token().unwrap();
        assert_eq!(t.len(), 64);
        assert!(t.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(t, new_token().unwrap());
    }

    /// The Windows control channel, run here: loopback TCP, token first, then the same protocol.
    #[test]
    fn tcp_channel_with_token() {
        let dir = std::env::temp_dir().join(format!("beacon-tcp-{}", std::process::id()));
        let file = dir.join("ctl");
        serve_tcp(&file, ctl(&dir)).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let (port, token) = text.split_once('\n').unwrap();
        let (port, token) = (port.parse::<u16>().unwrap(), token.trim());
        assert_eq!(token.len(), 64);

        let s = connect_tcp(&file).expect("handshake");
        let r = request_on(s, "status", Value::Null).ok().unwrap();
        assert_eq!(r["software"], "test");
        // The token never comes back in an answer.
        let s = connect_tcp(&file).unwrap();
        let mut w = s.try_clone().unwrap();
        writeln!(w, "{}", json!({"method": "status"})).unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        assert!(!line.contains(token), "{line}");

        // A wrong token, or a request without one: refused, and the connection closes.
        for first in [
            "0".repeat(64),
            r#"{"method":"status"}"#.to_string(),
            String::new(),
        ] {
            let mut raw = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            writeln!(raw, "{first}").unwrap();
            let mut all = String::new();
            let _ = std::io::Read::read_to_string(&mut raw, &mut all);
            assert_eq!(
                all.trim(),
                r#"{"ok":false,"error":"bad token"}"#,
                "{first:?}"
            );
        }
        // A file naming a stale port or token: no beacon there.
        std::fs::write(dir.join("stale"), format!("{port}\n{}\n", "f".repeat(64))).unwrap();
        assert!(connect_tcp(&dir.join("stale")).is_none());
        // A second beacon on the same file is refused.
        let e = serve_tcp(&file, ctl(&dir)).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
