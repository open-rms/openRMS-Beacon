//! The running beacon: rig polling, detection, key renewal and heartbeats, with state per node,
//! plus the snapshot and the methods the control socket hands to the main loop.

use crate::atlas::{self, Client, Fail, Limiter, Outcome};
use crate::config::{self, Channel, Config, Sync};
use crate::{channels, detect, keys, rig, unix_now, utc, utc_now};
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
    /// Atlas's channels from the last good pull (sync_channels = "pull").
    atlas_channels: Option<Vec<Channel>>,
    read_only: bool,
    next_sync: Option<Instant>,
    /// Why syncing stopped until the next reload (403, 409, read-only, Atlas removed rows).
    sync_stopped: Option<String>,
}

impl NodeState {
    fn new(id: String, heartbeat_s: u64) -> NodeState {
        NodeState {
            id,
            limiter: Limiter::new(Duration::from_secs(heartbeat_s)),
            sent_freq: None,
            last: Value::Null,
            declared_active: false,
            atlas_channels: None,
            read_only: false,
            next_sync: None,
            sync_stopped: None,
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
                let chans: Vec<Channel> = channels::merged(
                    &self.cfg.node[0].channel,
                    self.nodes.first().and_then(|s| s.atlas_channels.as_deref()),
                )
                .into_iter()
                .map(|(c, _)| c)
                .collect();
                let r = detect::assess(&chans, &ports);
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
        self.sync(now);
        for (node, st) in self.cfg.node.iter().zip(self.nodes.iter_mut()) {
            let changed = freq.is_some() && freq != st.sent_freq;
            if !st.limiter.due(now, changed) {
                continue;
            }
            let chans: Vec<Channel> = channels::merged(&node.channel, st.atlas_channels.as_deref())
                .into_iter()
                .map(|(c, _)| c)
                .collect();
            let body = heartbeat_body(&chans, report, freq, self.detected.as_deref());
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
            "sync": {"channels": self.cfg.beacon.sync_channels, "everyH": self.cfg.beacon.sync_every_h},
            "nodes": self.cfg.node.iter().zip(&self.nodes).map(|(n, s)| {
                let list = channels::merged(&n.channel, s.atlas_channels.as_deref());
                let flat: Vec<Channel> = list.iter().map(|(c, _)| c.clone()).collect();
                let near = nearest_channel(&flat, freq);
                json!({
                    "callsign": n.callsign, "id": s.id, "lastHeartbeat": s.last, "declaredActive": s.declared_active,
                    "limiter": s.limiter.summary(now),
                    "channelsReadOnly": s.read_only,
                    "syncStopped": s.sync_stopped,
                    "channels": list.iter().enumerate().map(|(i, (c, o))| json!({
                        "modem": c.modem, "variant": c.variant, "frequencyHz": c.frequency_hz,
                        "serviceCode": c.code(), "host": c.host, "current": near == Some(i),
                        "origin": o.as_str(),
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
                        // New settings or channels: sync again at once.
                        s.next_sync = None;
                        s.sync_stopped = None;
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
            "channels.atlas" => {
                let i = self.node(params)?;
                let g = self
                    .client
                    .get_state(&self.nodes[i].id)
                    .map_err(state_error)?;
                Ok(json!({"node": self.cfg.node[i].callsign, "id": g.id,
                          "readOnly": g.channels_read_only, "channels": g.channels}))
            }
            "channels.push" => {
                let i = self.node(params)?;
                let want = params["diff"].as_array().cloned();
                self.push(i, params["apply"] == true, want.as_deref())
                    .map_err(|e| match e {
                        Push::Refused(m) => m,
                        Push::Atlas(Fail::Status(409, msg, _)) => format!("Atlas refused: {msg}"),
                        Push::Atlas(f) => state_error(f),
                    })
            }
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
impl Beacon {
    /// sync_channels = pull or push, per node, when due: at start, after a reload, and every
    /// sync_every_h. A failed fetch keeps the last good list; a refusal stops until reload.
    fn sync(&mut self, now: Instant) {
        let mode = self.cfg.beacon.sync_channels;
        if mode != Sync::Pull {
            // Left pull mode (reload keeps node state): the config's list is the list again.
            for st in &mut self.nodes {
                st.atlas_channels = None;
            }
        }
        if mode == Sync::Off {
            return;
        }
        for i in 0..self.nodes.len() {
            let st = &self.nodes[i];
            if st.sync_stopped.is_some() || st.next_sync.is_some_and(|t| now < t) {
                continue;
            }
            let every = Duration::from_secs(self.cfg.beacon.sync_every_h * 3600);
            let cs = self.cfg.node[i].callsign.clone();
            let r = if mode == Sync::Pull {
                self.client.get_state(&self.nodes[i].id).map(|g| {
                    let list: Vec<Channel> =
                        g.channels.iter().filter_map(channels::from_atlas).collect();
                    let st = &mut self.nodes[i];
                    if st.atlas_channels.as_ref() != Some(&list) {
                        log!("{cs}: {} channel(s) from Atlas", list.len());
                    }
                    st.read_only = g.channels_read_only;
                    st.atlas_channels = Some(list);
                })
            } else {
                match self.push(i, true, None) {
                    Ok(_) => Ok(()),
                    Err(Push::Atlas(f)) => Err(f),
                    Err(Push::Refused(e)) => {
                        log!("{cs}: channel push stopped until the next reload: {e}");
                        self.nodes[i].sync_stopped = Some(e);
                        Ok(())
                    }
                }
            };
            let st = &mut self.nodes[i];
            match r {
                Ok(()) => st.next_sync = Some(now + every),
                Err(Fail::Status(code @ (400 | 401 | 403 | 404 | 409), msg, _)) => {
                    log!("{cs}: channel sync stopped until the next reload: Atlas {code}: {msg}");
                    st.sync_stopped = Some(format!("Atlas {code}: {msg}"));
                }
                Err(e) => {
                    log!("{cs}: channel sync: {e}; trying again in 10 minutes");
                    st.next_sync = Some(now + Duration::from_secs(600));
                }
            }
        }
    }

    /// Config -> Atlas for node `i` (see channels.rs for the rule). `apply` false: only the
    /// plan. `want`: the diff the caller was shown; if Atlas changed since, nothing is written.
    fn push(&mut self, i: usize, apply: bool, want: Option<&[Value]>) -> Result<Value, Push> {
        let id = self.nodes[i].id.clone();
        let g = self.client.get_state(&id).map_err(Push::Atlas)?;
        self.nodes[i].read_only = g.channels_read_only;
        let (body, plan) =
            channels::plan_push(&self.cfg.node[i].channel, &g.channels, g.channels_read_only)
                .map_err(Push::Refused)?;
        let diff: Vec<Value> = plan.diff.iter().map(|l| json!(l)).collect();
        if want.is_some_and(|w| w != diff.as_slice()) {
            return Err(Push::Refused(
                "Atlas's channels changed since that preview; look again".into(),
            ));
        }
        let mut out =
            json!({"node": self.cfg.node[i].callsign, "diff": diff, "changed": plan.changed});
        if apply && plan.changed {
            let r = self.client.put_channels(&id, &body).map_err(Push::Atlas)?;
            if r["removed"].as_u64().unwrap_or(0) != 0 {
                return Err(Push::Refused(format!(
                    "Atlas removed {} channel(s) it should have kept; stopping",
                    r["removed"]
                )));
            }
            log!(
                "{}: pushed channels to Atlas: {} added, {} updated",
                self.cfg.node[i].callsign,
                r["added"],
                r["updated"]
            );
            out["result"] = r;
        }
        Ok(out)
    }
}

/// Why a push didn't happen: Atlas's answer (retried or not by status), or a local refusal.
enum Push {
    Atlas(Fail),
    Refused(String),
}

fn state_error(e: Fail) -> String {
    match e {
        Fail::Status(403, msg, _) => format!(
            "Atlas refused ({msg}): the key lacks the gateways:write scope; run `openrms-beacon login` for a new key"
        ),
        Fail::Status(404, _, _) => {
            "Atlas: gateway not found: not one of yours, or an unclaimed Winlink listing".into()
        }
        Fail::Status(429, _, retry) => format!(
            "Atlas: too many requests for this key; try again in {} s",
            retry.unwrap_or(300)
        ),
        Fail::Status(400, msg, _) => format!("Atlas refused the request: {msg}"),
        e => format!("atlas: {e}"),
    }
}

/// The one place a heartbeat body is built. Fields that are off are left out, never sent empty.
pub fn heartbeat_body(
    channels: &[Channel],
    report_frequency: bool,
    freq: Option<u64>,
    detected: Option<&[Value]>,
) -> Value {
    let freq = freq.filter(|_| report_frequency);
    let mut m = Map::new();
    if let Some(f) = freq {
        m.insert("currentFrequencyHz".into(), json!(f));
    }
    if let Some(modem) = current_modem(channels, freq) {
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
fn nearest_channel(channels: &[Channel], freq: Option<u64>) -> Option<usize> {
    let f = freq?;
    channels
        .iter()
        .enumerate()
        .filter_map(|(i, c)| Some((c.frequency_hz?.abs_diff(f), i)))
        .filter(|(d, _)| *d <= CHANNEL_TOLERANCE_HZ)
        .min_by_key(|(d, _)| *d)
        .map(|(_, i)| i)
}

/// The modem of the channel nearest the dial (within tolerance); without a match, the modem
/// only if every channel shares it, so the modem can't give away which channel is in use.
fn current_modem(channels: &[Channel], freq: Option<u64>) -> Option<&str> {
    if let Some(i) = nearest_channel(channels, freq) {
        return Some(&channels[i].modem);
    }
    let first = channels.first()?;
    channels
        .iter()
        .all(|c| c.modem == first.modem)
        .then_some(first.modem.as_str())
}
