//! The running beacon: rig polling, detection, key renewal and heartbeats, with state per node,
//! plus the snapshot and the methods the control socket hands to the main loop.

use crate::atlas::{self, Client, Fail, Limiter, Outcome};
use crate::config::{self, Config, Node};
use crate::{detect, keys, rig, unix_now, utc, utc_now};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A good rigctld read stays "known" this long while later polls fail; then beats go without it.
pub const FREQ_KEEP: Duration = Duration::from_secs(300);
/// A listed channel within this of the dial names the current modem (Atlas's own tolerance).
const CHANNEL_TOLERANCE_HZ: u64 = 3000;

/// What the beacon keeps per `[[node]]`.
pub struct NodeState {
    pub id: String,
    limiter: Limiter,
    /// Frequency carried by the last accepted heartbeat (change detection).
    sent_freq: Option<u64>,
    /// The last heartbeat attempt, for `status`.
    last: Value,
    /// Atlas said `declared_state_active` on the last heartbeat.
    declared_active: bool,
}

impl NodeState {
    fn new(id: String, heartbeat_s: u64) -> NodeState {
        NodeState {
            id,
            limiter: Limiter::new(Duration::from_secs(heartbeat_s)),
            sent_freq: None,
            last: Value::Null,
            declared_active: false,
        }
    }
}

pub struct Beacon {
    pub cfg: Config,
    pub client: Client,
    /// One per `cfg.node`, same order.
    pub nodes: Vec<NodeState>,
    last_poll: Option<Instant>,
    /// Last good read and when.
    freq: Option<(u64, Instant)>,
    rig_error: Option<String>,
    last_detect: Option<Instant>,
    /// The last detection's log lines (logged again only when they change).
    detect_lines: Vec<String>,
    /// `detected` for heartbeats; None when not reported.
    detected: Option<Vec<Value>>,
    pub renewer: Option<keys::Renewer>,
    /// The config file (for reload); None in tests that build the config in memory.
    pub cfg_path: Option<PathBuf>,
    /// The key file; None when the key came from ORMK_KEY.
    pub key_file: Option<PathBuf>,
    /// What `status` returns; refreshed after every tick.
    pub snapshot: Arc<Mutex<Value>>,
    started: String,
}

impl Beacon {
    pub fn new(cfg: Config, client: Client, ids: Vec<String>) -> Beacon {
        let nodes = ids
            .into_iter()
            .map(|id| NodeState::new(id, cfg.beacon.heartbeat_s))
            .collect();
        Beacon {
            cfg,
            client,
            nodes,
            last_poll: None,
            freq: None,
            rig_error: None,
            last_detect: None,
            detect_lines: Vec::new(),
            detected: None,
            renewer: None,
            cfg_path: None,
            key_file: None,
            snapshot: Arc::new(Mutex::new(Value::Null)),
            started: utc_now(),
        }
    }

    /// Ask the OS which local ports listen (no connection to any), log changes, and keep
    /// `detected` for the next heartbeats. Never triggers a heartbeat itself.
    fn detect(&mut self, now: Instant) {
        let d = &self.cfg.detect;
        if !d.enabled
            || self
                .last_detect
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(d.interval_s))
        {
            return;
        }
        self.last_detect = Some(now);
        // shortcut: detection looks at the first node's channels (one node per config for now).
        let mut lines = match detect::listening_ports() {
            Ok(ports) => {
                let r = detect::assess(&self.cfg.node[0].channel, &ports);
                self.detected = self
                    .cfg
                    .beacon
                    .report_detected
                    .then(|| detect::detected(&r));
                detect::describe(&r)
            }
            Err(e) => {
                self.detected = None;
                vec![format!("detect: can't list listening ports: {e}")]
            }
        };
        #[cfg(feature = "procs")]
        if d.processes {
            let mut seen: Vec<&str> = detect::running_modems().into_iter().collect();
            seen.sort_unstable();
            lines.push(format!(
                "detect: modem processes seen: {}",
                if seen.is_empty() {
                    "none".into()
                } else {
                    seen.join(", ")
                }
            ));
        }
        if lines != self.detect_lines {
            for l in &lines {
                log!("{l}");
            }
            self.detect_lines = std::mem::take(&mut lines);
        }
    }

    pub fn tick(&mut self, now: Instant) {
        let renewed =
            (self.renewer.as_mut()).and_then(|r| r.tick(now, unix_now() as i64, self.client.key()));
        if let Some(k) = renewed {
            self.client.set_key(k);
        }
        self.detect(now);
        let report = self.cfg.beacon.report_frequency;
        let poll_every = Duration::from_secs(self.cfg.rig.poll_s);
        // With report_frequency off nothing needs the frequency, so rigctld is never asked.
        if report
            && self
                .last_poll
                .is_none_or(|t| now.duration_since(t) >= poll_every)
        {
            self.last_poll = Some(now);
            match rig::read_freq(&self.cfg.rig.rigctld) {
                Ok(f) => {
                    if self.rig_error.take().is_some() {
                        log!("rigctld ok again");
                    }
                    self.freq = Some((f, now));
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if self.rig_error.as_deref() != Some(&msg) {
                        log!("rigctld: {msg}");
                    }
                    self.rig_error = Some(msg);
                }
            }
        }
        let freq = self
            .freq
            .filter(|(_, at)| now.duration_since(*at) < FREQ_KEEP)
            .map(|(f, _)| f);
        if report && freq.is_none() && self.freq.take().is_some() {
            log!(
                "no good rigctld read for {}s; heartbeats go without frequency",
                FREQ_KEEP.as_secs()
            );
        }
        for (node, st) in self.cfg.node.iter().zip(self.nodes.iter_mut()) {
            let changed = freq.is_some() && freq != st.sent_freq;
            if !st.limiter.due(now, changed) {
                continue;
            }
            let body = heartbeat_body(node, report, freq, self.detected.as_deref());
            let outcome = match self.client.heartbeat(&st.id, &body) {
                Ok(warnings) => {
                    st.sent_freq = freq;
                    log!("heartbeat ok {body}");
                    if !warnings.is_empty() {
                        log!("atlas warnings: {}", warnings.join(", "));
                    }
                    let active = warnings.iter().any(|w| w == "declared_state_active");
                    if active && !st.declared_active {
                        log!(
                            "{}: the station is still marked down on Atlas; `openrms-beacon status ok` when it is back",
                            node.callsign
                        );
                    }
                    st.declared_active = active;
                    st.last =
                        json!({"at": utc_now(), "ok": true, "sent": body, "warnings": warnings});
                    Outcome::Ok
                }
                Err(e) => {
                    st.last = json!({"at": utc_now(), "ok": false, "error": e.to_string()});
                    match e {
                        Fail::Status(429, msg, retry) => {
                            let s = retry.unwrap_or(300);
                            log!(
                                "heartbeat rate-limited (429 {msg}); next attempt in {s}s or later"
                            );
                            Outcome::RetryAfter(s)
                        }
                        e => {
                            log!("heartbeat failed: {e}");
                            Outcome::Failed
                        }
                    }
                }
            };
            st.limiter.record(now, outcome);
        }
        let snap = self.status();
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = snap;
    }

    /// The `status` answer. Names where the key comes from, never the key.
    pub fn status(&self) -> Value {
        let now = Instant::now();
        let c = keys::claims(self.client.key());
        let freq = self
            .freq
            .filter(|_| self.cfg.beacon.report_frequency)
            .map(|(f, _)| f);
        json!({
            "software": atlas::SOFTWARE,
            "started": self.started,
            "config": self.cfg_path.as_ref().map(|p| p.display().to_string()),
            "atlas": self.cfg.atlas_url(),
            "key": {
                "from": self.key_file.as_ref().map_or("ORMK_KEY".into(), |p| p.display().to_string()),
                "expires": c.as_ref().map(|c| utc(c.exp.max(0) as u64)),
                "renewable": c.as_ref().map(|c| c.renewable),
            },
            "reporting": {
                "frequency": self.cfg.beacon.report_frequency,
                "detected": self.cfg.beacon.report_detected && self.cfg.detect.enabled,
            },
            "rig": {"frequencyHz": freq, "error": self.rig_error},
            "detect": {"enabled": self.cfg.detect.enabled, "lines": self.detect_lines},
            "nodes": self.cfg.node.iter().zip(&self.nodes).map(|(n, s)| {
                let near = nearest_channel(n, freq);
                json!({
                    "callsign": n.callsign, "id": s.id, "lastHeartbeat": s.last, "declaredActive": s.declared_active,
                    "limiter": s.limiter.summary(now),
                    "channels": n.channel.iter().enumerate().map(|(i, c)| json!({
                        "modem": c.modem, "frequencyHz": c.frequency_hz, "host": c.host, "current": near == Some(i),
                    })).collect::<Vec<_>>(),
                })
            }).collect::<Vec<_>>(),
        })
    }

    /// Re-read the config file and the key. Heartbeat history (the rate limiter) of a node whose
    /// gateway is unchanged is kept, so a reload never causes a burst. On error nothing changes.
    pub fn reload(&mut self) -> Result<Value, String> {
        let path = self.cfg_path.clone().ok_or("no config file to reload")?;
        let cfg = Config::load(&path).map_err(|e| format!("{e:#}"))?;
        let (key, key_file) =
            config::read_key(&path, &cfg.atlas.key_file).map_err(|e| format!("{e:#}"))?;
        let client = Client::new(cfg.atlas_url(), key);
        let mut ids = Vec::new();
        for (i, n) in cfg.node.iter().enumerate() {
            let same = self.cfg.node.get(i).is_some_and(|o| {
                o.callsign == n.callsign && (n.id.is_empty() || n.id == self.nodes[i].id)
            });
            ids.push(if same {
                self.nodes[i].id.clone()
            } else if !n.id.is_empty() {
                n.id.clone()
            } else {
                let gws = client
                    .my_gateways()
                    .map_err(|e| format!("gateway lookup: {e}"))?;
                atlas::find_node(&gws, &n.callsign)?.id
            });
        }
        let mut old: Vec<Option<NodeState>> = std::mem::take(&mut self.nodes)
            .into_iter()
            .map(Some)
            .collect();
        let every = Duration::from_secs(cfg.beacon.heartbeat_s);
        self.nodes = ids
            .into_iter()
            .enumerate()
            .map(
                |(i, id)| match old.get_mut(i).and_then(|s| s.take_if(|s| s.id == id)) {
                    Some(mut s) => {
                        s.limiter.set_every(every);
                        s
                    }
                    None => NodeState::new(id, cfg.beacon.heartbeat_s),
                },
            )
            .collect();
        if self.renewer.is_some()
            && (key_file != self.key_file || cfg.issuer() != self.cfg.issuer())
        {
            self.renewer = Some(keys::Renewer::new(cfg.issuer(), key_file.clone()));
        }
        self.key_file = key_file;
        self.cfg = cfg;
        self.client = client;
        self.last_detect = None;
        log!("config reloaded from {}", path.display());
        let snap = self.status();
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = snap.clone();
        Ok(json!({"reloaded": path.display().to_string(), "nodes": snap["nodes"]}))
    }

    /// The node a request names (callsign, or index), default the first.
    fn node(&self, params: &Value) -> Result<usize, String> {
        match &params["node"] {
            Value::Null => Ok(0),
            Value::Number(n) => n
                .as_u64()
                .map(|i| i as usize)
                .filter(|i| *i < self.nodes.len())
                .ok_or_else(|| format!("no node {n}")),
            Value::String(c) => self
                .cfg
                .node
                .iter()
                .position(|n| n.callsign.eq_ignore_ascii_case(c.trim()))
                .ok_or_else(|| format!("no node with callsign {c}")),
            _ => Err("node must be a callsign or an index".into()),
        }
    }

    /// Methods that need the daemon's own state (key, gateway ids); the rest the control socket
    /// answers itself.
    pub fn call(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "reload" => self.reload(),
            "state.get" => {
                let i = self.node(params)?;
                let g = self
                    .client
                    .get_state(&self.nodes[i].id)
                    .map_err(state_error)?;
                Ok(
                    json!({"node": self.cfg.node[i].callsign, "declared": g.declared,
                          "status": g.status, "source": g.source,
                          "channelsReadOnly": g.channels_read_only}),
                )
            }
            "state.set" | "state.clear" => {
                let i = self.node(params)?;
                let id = self.nodes[i].id.clone();
                let r = if method == "state.clear" {
                    self.client.clear_state(&id)
                } else {
                    let state = params["state"].as_str().unwrap_or_default();
                    if !["maintenance", "offline"].contains(&state) {
                        return Err("state must be maintenance or offline".into());
                    }
                    let note = params["note"].as_str().map(check_note).transpose()?;
                    let until = params["until"]
                        .as_str()
                        .map(|u| crate::when::until(u, unix_now()))
                        .transpose()?;
                    self.client.set_state(&id, state, note, until.as_deref())
                };
                let declared = r.map_err(state_error)?;
                log!(
                    "declared state of {}: {declared}",
                    self.cfg.node[i].callsign
                );
                // Atlas has answered: status reflects it now, not at the next heartbeat.
                self.nodes[i].declared_active = !declared.is_null();
                let snap = self.status();
                *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = snap;
                Ok(json!({"node": self.cfg.node[i].callsign, "declared": declared}))
            }
            _ => Err(format!("unknown method {method}")),
        }
    }
}

/// Atlas's rules for the note, checked before sending: one line, no control characters, 200 at most.
fn check_note(n: &str) -> Result<&str, String> {
    if n.chars().any(char::is_control) {
        return Err("the note must be one line of plain text (no control characters)".into());
    }
    if n.chars().count() > 200 {
        return Err("the note may be at most 200 characters".into());
    }
    Ok(n)
}

/// Atlas's state errors in words a sysop can act on.
fn state_error(e: Fail) -> String {
    match e {
        Fail::Status(403, msg, _) => format!(
            "Atlas refused ({msg}): the key lacks the gateways:write scope; run `openrms-beacon login` for a new key"
        ),
        Fail::Status(404, _, _) => {
            "Atlas: gateway not found: not one of yours, or an unclaimed Winlink listing".into()
        }
        Fail::Status(429, _, retry) => format!(
            "Atlas: too many state changes (30 per hour per key); try again in {} s",
            retry.unwrap_or(300)
        ),
        Fail::Status(400, msg, _) => format!("Atlas refused the request: {msg}"),
        e => format!("atlas: {e}"),
    }
}

/// The one place a heartbeat body is built. Fields that are off are left out, never sent empty.
pub fn heartbeat_body(
    node: &Node,
    report_frequency: bool,
    freq: Option<u64>,
    detected: Option<&[Value]>,
) -> Value {
    let freq = freq.filter(|_| report_frequency);
    let mut m = Map::new();
    if let Some(f) = freq {
        m.insert("currentFrequencyHz".into(), json!(f));
    }
    if let Some(modem) = current_modem(node, freq) {
        m.insert("currentModem".into(), json!(modem));
    }
    // busy: there is no way to observe it yet, so it is never sent.
    if let Some(d) = detected {
        m.insert("detected".into(), json!(d));
    }
    m.insert("software".into(), json!(atlas::SOFTWARE));
    Value::Object(m)
}

/// The index of the channel nearest the dial, within tolerance.
fn nearest_channel(node: &Node, freq: Option<u64>) -> Option<usize> {
    let f = freq?;
    node.channel
        .iter()
        .enumerate()
        .filter_map(|(i, c)| Some((c.frequency_hz?.abs_diff(f), i)))
        .filter(|(d, _)| *d <= CHANNEL_TOLERANCE_HZ)
        .min_by_key(|(d, _)| *d)
        .map(|(_, i)| i)
}

/// The modem of the channel nearest the dial (within tolerance); without a match, the modem
/// only if every channel shares it, so the modem can't give away which channel is in use.
fn current_modem(node: &Node, freq: Option<u64>) -> Option<&str> {
    if let Some(i) = nearest_channel(node, freq) {
        return Some(&node.channel[i].modem);
    }
    let first = node.channel.first()?;
    node.channel
        .iter()
        .all(|c| c.modem == first.modem)
        .then_some(first.modem.as_str())
}
