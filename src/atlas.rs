//! Atlas client (heartbeat, GET /me/gateways) and the heartbeat rate limiter.

use serde::Deserialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const SOFTWARE: &str = concat!("openrms-beacon ", env!("CARGO_PKG_VERSION"));

#[derive(Debug)]
pub enum Fail {
    /// HTTP status, Atlas's `error` text (or the body), Retry-After seconds on a 429.
    Status(u16, String, Option<u64>),
    Transport(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Fail::Status(code, msg, _) => write!(f, "HTTP {code}: {msg}"),
            Fail::Transport(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Gateway {
    pub id: String,
    #[serde(default)]
    pub callsign: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub channels_read_only: bool,
    /// The sysop-declared state (maintenance/offline), null when none.
    #[serde(default)]
    pub declared: Value,
    /// online, listed, stale or offline (Atlas's view).
    #[serde(default)]
    pub status: String,
    /// The listing's channels, every field (they go back whole on a push).
    #[serde(default)]
    pub channels: Vec<Value>,
}

pub struct Client {
    agent: ureq::Agent,
    base: String,
    key: String,
}

impl Client {
    pub fn new(base: &str, key: String) -> Client {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent(SOFTWARE)
            .build();
        Client {
            agent,
            base: base.trim_end_matches('/').to_string(),
            key,
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// After a renewal: every later request uses the new key.
    pub fn set_key(&mut self, key: String) {
        self.key = key;
    }

    fn auth(&self, r: ureq::Request) -> ureq::Request {
        r.set("Authorization", &format!("Bearer {}", self.key))
    }

    pub fn my_gateways(&self) -> Result<Vec<Gateway>, Fail> {
        #[derive(Deserialize)]
        struct Resp {
            gateways: Vec<Gateway>,
        }
        let r = self
            .auth(self.agent.get(&format!("{}/api/v1/me/gateways", self.base)))
            .call()
            .map_err(fail)?;
        let body: Resp = r
            .into_json()
            .map_err(|e| Fail::Transport(format!("bad /me/gateways reply: {e}")))?;
        Ok(body.gateways)
    }

    /// Declare the gateway down (`maintenance` or `offline`), with an optional note and end time
    /// (RFC 3339; Atlas defaults to 72 h). Returns Atlas's `declared`.
    pub fn set_state(
        &self,
        id: &str,
        state: &str,
        note: Option<&str>,
        until: Option<&str>,
    ) -> Result<Value, Fail> {
        let mut body = serde_json::json!({ "state": state });
        if let Some(n) = note {
            body["note"] = n.into();
        }
        if let Some(u) = until {
            body["until"] = u.into();
        }
        let r = self
            .auth(self.agent.put(&self.state_url(id)))
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
            .map_err(fail)?;
        declared(r)
    }

    /// PUT /me/gateways/{id}/channels: the whole list (Atlas merges on frequency, modem and
    /// variant, and deletes what's missing). Returns {added, updated, removed, unchanged, channels}.
    pub fn put_channels(&self, id: &str, channels: &[Value]) -> Result<Value, Fail> {
        let r = self
            .auth(
                self.agent
                    .put(&format!("{}/api/v1/me/gateways/{id}/channels", self.base)),
            )
            .set("Content-Type", "application/json")
            .send_string(&serde_json::json!({ "channels": channels }).to_string())
            .map_err(fail)?;
        r.into_json()
            .map_err(|e| Fail::Transport(format!("bad channels reply: {e}")))
    }

    /// Back on the air. Succeeds when nothing is declared too.
    pub fn clear_state(&self, id: &str) -> Result<Value, Fail> {
        declared(
            self.auth(self.agent.delete(&self.state_url(id)))
                .call()
                .map_err(fail)?,
        )
    }

    /// The gateway as Atlas lists it, with `declared` (there is no GET on /state).
    pub fn get_state(&self, id: &str) -> Result<Gateway, Fail> {
        self.my_gateways()?
            .into_iter()
            .find(|g| g.id == id)
            .ok_or_else(|| Fail::Status(404, format!("gateway {id} is not among yours"), None))
    }

    fn state_url(&self, id: &str) -> String {
        format!("{}/api/v1/me/gateways/{id}/state", self.base)
    }

    /// POST the heartbeat; Ok holds the response `warnings`.
    pub fn heartbeat(&self, id: &str, body: &Value) -> Result<Vec<String>, Fail> {
        let url = format!("{}/api/v1/gateways/{id}/heartbeat", self.base);
        let r = self
            .auth(self.agent.post(&url))
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
            .map_err(fail)?;
        let v: Value = r.into_json().unwrap_or(Value::Null);
        Ok(v["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str().map(String::from))
            .collect())
    }
}

pub fn fail(e: ureq::Error) -> Fail {
    match e {
        ureq::Error::Status(code, r) => {
            let retry = (code == 429).then(|| retry_after(r.header("Retry-After")));
            let body = r.into_string().unwrap_or_default();
            let msg = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["error"].as_str().map(String::from))
                .unwrap_or_else(|| body.chars().take(200).collect());
            Fail::Status(code, msg, retry)
        }
        e => Fail::Transport(e.to_string()),
    }
}

fn declared(r: ureq::Response) -> Result<Value, Fail> {
    let v: Value = r
        .into_json()
        .map_err(|e| Fail::Transport(format!("bad state reply: {e}")))?;
    Ok(v["declared"].clone())
}

/// Seconds to wait after a 429: the header when it is a sane integer, else 5 minutes.
pub fn retry_after(h: Option<&str>) -> u64 {
    h.and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(300, |s| s.clamp(1, 3600))
}

/// The gateway whose callsign matches exactly (ignoring case). Two matches (an openRMS listing
/// and a claimed Winlink one) is an error: the sysop sets `id` to pick one.
pub fn find_node(gws: &[Gateway], callsign: &str) -> Result<Gateway, String> {
    let hits: Vec<&Gateway> = gws
        .iter()
        .filter(|g| g.callsign.eq_ignore_ascii_case(callsign.trim()))
        .collect();
    match hits.as_slice() {
        [g] => Ok((*g).clone()),
        [] => Err(format!(
            "no gateway with callsign {callsign} among the {} this key manages",
            gws.len()
        )),
        many => {
            let list: Vec<String> = many
                .iter()
                .map(|g| format!("{} ({})", g.id, g.source))
                .collect();
            Err(format!(
                "{} gateways match {callsign}: {}; set id in [[node]] to pick one",
                many.len(),
                list.join(", ")
            ))
        }
    }
}

pub const MIN_GAP: Duration = Duration::from_secs(20);
pub const HOURLY_CAP: usize = 90;
/// Change-triggered beats per hour, at most (coordinator 2026-12-09).
pub const CHANGE_CAP: usize = 60;
const HOUR: Duration = Duration::from_secs(3600);
const MAX_BACKOFF: Duration = Duration::from_secs(1800);

pub enum Outcome {
    Ok,
    RetryAfter(u64),
    Failed,
}

/// When to send a heartbeat: every `every`, plus on a change (at least MIN_GAP apart), never more
/// than HOURLY_CAP per hour, nothing before a 429's Retry-After, and doubling waits after errors.
/// Change beats get at most `change_cap()` of the hour, so periodic beats always get through
/// (a scanning rig can't starve them). Every attempt counts, failed or not.
pub struct Limiter {
    every: Duration,
    /// Attempts in the last hour; true for change-triggered ones.
    sent: VecDeque<(Instant, bool)>,
    last: Option<Instant>,
    not_before: Option<Instant>,
    failures: u32,
    /// What the last `due` that returned true was for, so `record` can count it.
    due_for_change: bool,
}

impl Limiter {
    pub fn new(every: Duration) -> Limiter {
        Limiter {
            every,
            sent: VecDeque::new(),
            last: None,
            not_before: None,
            failures: 0,
            due_for_change: false,
        }
    }

    /// Periodic beats are at least `every` apart, so at most 3600/every an hour; the rest of
    /// HOURLY_CAP (and never more than 60) may go to change beats.
    fn change_cap(&self) -> usize {
        let periodic = (HOUR.as_secs() / self.every.as_secs().max(1)) as usize;
        CHANGE_CAP.min(HOURLY_CAP.saturating_sub(periodic))
    }

    /// After a reload: the new period applies from the next beat; history and backoff stay.
    pub fn set_every(&mut self, every: Duration) {
        self.every = every;
    }

    pub fn due(&mut self, now: Instant, changed: bool) -> bool {
        while self
            .sent
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) >= HOUR)
        {
            self.sent.pop_front();
        }
        if self.sent.len() >= HOURLY_CAP || self.not_before.is_some_and(|t| now < t) {
            return false;
        }
        let Some(last) = self.last else {
            self.due_for_change = false;
            return true;
        };
        let since = now.duration_since(last);
        let wait = (self.every * 2u32.pow(self.failures)).min(MAX_BACKOFF.max(self.every));
        if since >= wait {
            self.due_for_change = false;
            return true;
        }
        let changes = self.sent.iter().filter(|(_, c)| *c).count();
        self.due_for_change =
            changed && self.failures == 0 && since >= MIN_GAP && changes < self.change_cap();
        self.due_for_change
    }

    /// For the snapshot: attempts this hour against the cap, the error streak, and (as UTC times)
    /// when the next periodic beat is due and any 429 hold.
    pub fn summary(&self, now: Instant) -> Value {
        let at =
            |t: Instant| crate::utc(crate::unix_now() + t.saturating_duration_since(now).as_secs());
        let wait = (self.every * 2u32.pow(self.failures)).min(MAX_BACKOFF.max(self.every));
        serde_json::json!({
            "sentLastHour": self.sent.iter().filter(|(t, _)| now.duration_since(*t) < HOUR).count(),
            "hourlyCap": HOURLY_CAP,
            "failures": self.failures,
            "nextBeat": self.last.map(|l| at(l + wait)),
            "holdUntil": self.not_before.filter(|t| *t > now).map(at),
        })
    }

    pub fn record(&mut self, now: Instant, outcome: Outcome) {
        self.sent.push_back((now, self.due_for_change));
        self.due_for_change = false;
        self.last = Some(now);
        match outcome {
            Outcome::Ok => self.failures = 0,
            Outcome::RetryAfter(s) => self.not_before = Some(now + Duration::from_secs(s)),
            Outcome::Failed => self.failures = (self.failures + 1).min(10),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn periodic_and_change() {
        let t0 = Instant::now();
        let mut l = Limiter::new(s(120));
        assert!(l.due(t0, false), "first beat goes at once");
        l.record(t0, Outcome::Ok);
        assert!(!l.due(t0 + s(19), true), "change beats are 20 s apart");
        assert!(l.due(t0 + s(20), true));
        assert!(!l.due(t0 + s(119), false));
        assert!(l.due(t0 + s(120), false));
    }

    /// A rig whose frequency changes on every 5 s poll, for two hours: change beats stay within
    /// their share, the hourly total within the cap, and periodic beats never stop.
    #[test]
    fn scanning_rig_cannot_starve_periodic_beats() {
        for every in [60, 120, 300] {
            let t0 = Instant::now();
            let mut l = Limiter::new(s(every));
            let cap = l.change_cap();
            let mut beats: Vec<(u64, bool)> = Vec::new();
            for i in 0..7200 / 5 {
                let t = i * 5;
                if l.due(t0 + s(t), true) {
                    beats.push((t, l.due_for_change));
                    l.record(t0 + s(t), Outcome::Ok);
                }
            }
            for start in (0..3600).step_by(60) {
                let hour: Vec<_> = beats
                    .iter()
                    .filter(|(t, _)| (start..start + 3600).contains(t))
                    .collect();
                assert!(
                    hour.len() <= HOURLY_CAP,
                    "every {every}: {} in an hour",
                    hour.len()
                );
                assert!(hour.iter().filter(|(_, c)| *c).count() <= cap.min(CHANGE_CAP));
            }
            let first_hour = beats.iter().filter(|(t, c)| *c && *t < 3600).count();
            assert_eq!(
                first_hour, cap,
                "every {every}: the scan uses its whole change share"
            );
            assert!(
                beats.windows(2).all(|w| w[1].0 - w[0].0 <= every),
                "every {every}: a periodic beat was skipped"
            );
        }
        assert_eq!(Limiter::new(s(120)).change_cap(), 60);
        assert_eq!(Limiter::new(s(60)).change_cap(), 30);
    }

    #[test]
    fn retry_after_blocks_everything() {
        let t0 = Instant::now();
        let mut l = Limiter::new(s(120));
        l.record(t0, Outcome::RetryAfter(600));
        assert!(!l.due(t0 + s(120), false));
        assert!(!l.due(t0 + s(599), true));
        assert!(l.due(t0 + s(600), false));
        assert_eq!(retry_after(Some("42")), 42);
        assert_eq!(retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT")), 300);
        assert_eq!(retry_after(None), 300);
        assert_eq!(retry_after(Some("0")), 1);
    }

    #[test]
    fn backoff_doubles_and_resets() {
        let t0 = Instant::now();
        let mut l = Limiter::new(s(120));
        l.record(t0, Outcome::Failed);
        assert!(!l.due(t0 + s(239), true), "no change beats while failing");
        assert!(l.due(t0 + s(240), false));
        let t1 = t0 + s(240);
        l.record(t1, Outcome::Failed);
        assert!(!l.due(t1 + s(479), false));
        assert!(l.due(t1 + s(480), false));
        for _ in 0..10 {
            l.record(t1, Outcome::Failed);
        }
        assert!(l.due(t1 + MAX_BACKOFF, false), "capped");
        l.record(t1, Outcome::Ok);
        assert!(l.due(t1 + s(120), false));
    }

    #[test]
    fn node_lookup() {
        let g = |id: &str, call: &str, source: &str| Gateway {
            id: id.into(),
            callsign: call.into(),
            source: source.into(),
            channels_read_only: source == "winlink",
            declared: Value::Null,
            status: String::new(),
            channels: Vec::new(),
        };
        let gws = vec![
            g("a", "N0CALL-10", "openrms"),
            g("b", "N0CALL-11", "winlink"),
            g("c", "N0CALL-11", "openrms"),
        ];
        assert_eq!(find_node(&gws, "n0call-10").unwrap().id, "a");
        assert!(find_node(&gws, "N0CALL").is_err(), "SSID must match");
        let e = find_node(&gws, "N0CALL-11").unwrap_err();
        assert!(
            e.contains("b (winlink)") && e.contains("c (openrms)"),
            "{e}"
        );
    }
}
