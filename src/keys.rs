//! openRMS API keys from Accounts (Spec accounts/identity.md §3 device flow, §5 keys): `login`
//! (device flow, then mint an Atlas key) and renewal while `run` is active. Ported from
//! openRMS-Watch `src/keys.rs` and `src/web.rs`. Tokens and keys are never logged.

use crate::atlas::{self, Fail};
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Public device-flow client (identity.md §8).
pub const CLIENT_ID: &str = "openrms-beacon";
/// Only what's needed to mint a key: an access token for Accounts itself with scope `keys`.
/// No offline_access, so there is no refresh token to keep or revoke.
const SCOPE: &str = "openid keys";
pub const KEY_SCOPES: [&str; 3] = ["heartbeat", "gateways:read", "gateways:write"];
pub const KEY_DAYS: u32 = 90;
const DAY: i64 = 86400;
const RETRY_WINDOW: Duration = Duration::from_secs(600);

#[derive(Debug, Deserialize, Default, Clone)]
pub struct Claims {
    #[serde(default)]
    pub iss: String,
    #[serde(default)]
    pub iat: i64,
    #[serde(default)]
    pub exp: i64,
    #[serde(default)]
    pub renewable: bool,
}

/// The claims of an `ormk_` key, unverified (Atlas verifies; we only need the expiry).
pub fn claims(key: &str) -> Option<Claims> {
    let jwt = key.trim().strip_prefix(crate::config::KEY_PREFIX)?;
    let payload = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Renew within 30 days of expiry, but never with more than a third of the lifetime left, so a
/// short key isn't renewed on every check (Watch's rule; a 90-day key renews at 60 days).
pub fn renew_due(c: &Claims, now_s: i64) -> bool {
    if !c.renewable || c.exp <= 0 {
        return false;
    }
    let ahead = ((c.exp - c.iat).max(0) / 3).min(30 * DAY);
    now_s >= c.exp - ahead
}

fn trim(u: &str) -> &str {
    u.trim().trim_end_matches('/')
}

/// Renewal goes only to the Accounts that issued the key.
pub fn issued_by(c: &Claims, issuer: &str) -> bool {
    trim(&c.iss) == trim(issuer)
}

/// A key file being replaced: a private temp file next to it, renamed over it on commit. The old
/// file stays untouched until the new one is fully on disk.
pub struct PendingKey {
    path: PathBuf,
    tmp: PathBuf,
    file: Option<File>,
}

/// Create the temp file first, so a key is only bought when it can be saved.
pub fn prepare(path: &Path) -> std::io::Result<PendingKey> {
    let name = path
        .file_name()
        .map_or("key".into(), |n| n.to_string_lossy());
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    let _ = std::fs::remove_file(&tmp); // a leftover from a crash
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600); // private from the first byte, not chmod-ed after
    }
    // Windows: the file inherits the directory's ACL; %APPDATA% is private to the user.
    let file = o.open(&tmp)?;
    Ok(PendingKey {
        path: path.to_path_buf(),
        tmp,
        file: Some(file),
    })
}

impl PendingKey {
    pub fn commit(mut self, key: &str) -> std::io::Result<()> {
        let mut f = self.file.take().expect("committed once");
        f.write_all(format!("{key}\n").as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&self.tmp, &self.path)
    }
}

impl Drop for PendingKey {
    fn drop(&mut self) {
        self.file.take();
        let _ = std::fs::remove_file(&self.tmp);
    }
}

pub fn write_key(path: &Path, key: &str) -> std::io::Result<()> {
    prepare(path)?.commit(key)
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .user_agent(atlas::SOFTWARE)
        .build()
}

fn json_or_fail(r: Result<ureq::Response, ureq::Error>) -> Result<Value, Fail> {
    r.map_err(atlas::fail)?
        .into_json()
        .map_err(|e| Fail::Transport(format!("bad reply: {e}")))
}

// ------------------------------------------------------------------ device flow

pub struct Endpoints {
    /// The issuer as Accounts names itself: the `resource` the access token is for.
    pub issuer: String,
    pub device: String,
    pub token: String,
}

pub fn discover(agent: &ureq::Agent, issuer: &str) -> Result<Endpoints> {
    let url = format!("{}/.well-known/openid-configuration", trim(issuer));
    let d = json_or_fail(agent.get(&url).call())
        .map_err(|e| anyhow::anyhow!("openRMS Accounts at {issuer}: {e}"))?;
    let s = |k: &str| d[k].as_str().map(|v| trim(v).to_string());
    Ok(Endpoints {
        issuer: s("issuer").unwrap_or_else(|| trim(issuer).into()),
        device: s("device_authorization_endpoint").context("Accounts offers no device login")?,
        token: s("token_endpoint").context("Accounts has no token endpoint")?,
    })
}

#[derive(Debug, Deserialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    #[serde(default = "five")]
    pub interval: u64,
    #[serde(default = "fifteen_min")]
    pub expires_in: u64,
}

fn five() -> u64 {
    5
}

fn fifteen_min() -> u64 {
    900
}

pub fn device_code(agent: &ureq::Agent, ep: &Endpoints) -> Result<DeviceCode> {
    let v = json_or_fail(agent.post(&ep.device).send_form(&[
        ("client_id", CLIENT_ID),
        ("scope", SCOPE),
        ("resource", ep.issuer.as_str()),
    ]))
    .map_err(|e| anyhow::anyhow!("device login: {e}"))?;
    serde_json::from_value(v).context("unexpected device-code answer from Accounts")
}

#[derive(Debug, PartialEq)]
pub enum Poll {
    Token(String),
    /// Poll again after this many seconds.
    Wait(u64),
    Fail(String),
}

/// One token-endpoint answer (RFC 8628 §3.5): the token, or how long to wait, or the end.
pub fn classify(v: &Value, wait: u64) -> Poll {
    if let Some(t) = v["access_token"].as_str() {
        return Poll::Token(t.to_string());
    }
    match v["error"].as_str() {
        Some("authorization_pending") | None => Poll::Wait(wait),
        Some("slow_down") => Poll::Wait(wait + 5),
        Some("access_denied") => Poll::Fail("the request was declined".into()),
        Some("expired_token") => Poll::Fail("the code expired; run login again".into()),
        Some(other) => Poll::Fail(format!("openRMS Accounts said: {other}")),
    }
}

/// Poll until approved. OAuth errors come back as 400 with a JSON `error`; a network blip just
/// means polling on until the code expires.
pub fn poll(
    agent: &ureq::Agent,
    ep: &Endpoints,
    dc: &DeviceCode,
    sleep: &mut dyn FnMut(Duration),
) -> Result<String> {
    let mut wait = dc.interval.max(1);
    let mut waited = 0;
    loop {
        sleep(Duration::from_secs(wait));
        waited += wait;
        if waited > dc.expires_in {
            bail!("the code expired before it was approved; run login again");
        }
        let r = agent.post(&ep.token).send_form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", dc.device_code.as_str()),
            ("client_id", CLIENT_ID),
            ("resource", ep.issuer.as_str()),
        ]);
        let v = match r {
            Ok(r) => r.into_json::<Value>(),
            Err(ureq::Error::Status(_, r)) => r.into_json::<Value>(),
            Err(_) => continue,
        };
        let Ok(v) = v else { continue };
        match classify(&v, wait) {
            Poll::Token(t) => return Ok(t),
            Poll::Wait(w) => wait = w,
            Poll::Fail(m) => bail!(m),
        }
    }
}

/// Mint the beacon's Atlas key with the device-flow access token (identity.md §5.3).
pub fn mint(
    agent: &ureq::Agent,
    issuer: &str,
    access_token: &str,
    atlas: &str,
    name: &str,
) -> Result<String> {
    let v = json_or_fail(
        agent
            .post(&format!("{}/api/v1/keys", trim(issuer)))
            .set("Authorization", &format!("Bearer {access_token}"))
            .send_json(
                json!({"aud": trim(atlas), "scopes": KEY_SCOPES, "name": name,
                              "expires_in_days": KEY_DAYS}),
            ),
    )
    .map_err(|e| anyhow::anyhow!("minting the key: {e}"))?;
    key_in(&v).context("no key in Accounts' answer")
}

fn key_in(v: &Value) -> Option<String> {
    v["key"]
        .as_str()
        .and_then(|k| crate::config::check_key(k).ok())
}

/// The key buys its replacement; Accounts then revokes it (identity.md §5.4).
pub fn renew(agent: &ureq::Agent, issuer: &str, key: &str) -> Result<String, Fail> {
    let v = json_or_fail(
        agent
            .post(&format!("{}/api/v1/keys/renew", trim(issuer)))
            .set("Authorization", &format!("Bearer {key}"))
            .call(),
    )?;
    key_in(&v).ok_or_else(|| Fail::Transport("no key in Accounts' answer".into()))
}

// ------------------------------------------------------------------ renewal in `run`

/// Checks the key hourly; renews it when due, or warns before expiry when it can't.
pub struct Renewer {
    agent: ureq::Agent,
    issuer: String,
    /// The key file; None when the key came from ORMK_KEY.
    path: Option<PathBuf>,
    next: Option<Instant>,
    /// First failed attempt of the current try: the same old key may retry for 10 minutes.
    retry_since: Option<Instant>,
    /// Accounts refused (401/403): don't ask again.
    refused: bool,
    /// Expiry warnings given: 1 at 14 days, 2 at 3 days, 3 expired.
    warned: u8,
    /// A renewed key that couldn't be saved yet (in use already; never renewed again).
    unsaved: Option<String>,
}

impl Renewer {
    pub fn new(issuer: &str, path: Option<PathBuf>) -> Renewer {
        Renewer {
            agent: agent(),
            issuer: trim(issuer).into(),
            path,
            next: None,
            retry_since: None,
            refused: false,
            warned: 0,
            unsaved: None,
        }
    }

    /// Returns a new key to use from now on.
    pub fn tick(&mut self, now: Instant, now_s: i64, key: &str) -> Option<String> {
        if self.next.is_some_and(|t| now < t) {
            return None;
        }
        let first = self.next.is_none();
        self.next = Some(now + Duration::from_secs(3600));
        if let (Some(k), Some(p)) = (&self.unsaved, &self.path) {
            match write_key(p, k) {
                Ok(()) => {
                    log!("key: the renewed key is now saved to {}", p.display());
                    self.unsaved = None;
                }
                Err(e) => {
                    log!(
                        "key: still can't save the renewed key to {}: {e}",
                        p.display()
                    );
                    self.next = Some(now + Duration::from_secs(60));
                }
            }
            return None;
        }
        let c = claims(key)?;
        let why_not = if !c.renewable {
            Some(
                "it is not renewable (keys from the keys page aren't); run `openrms-beacon login` for one that is",
            )
        } else if self.path.is_none() {
            Some(
                "it comes from ORMK_KEY, which would still hold the old, revoked key; use key_file",
            )
        } else if !issued_by(&c, &self.issuer) {
            Some("it was issued by another Accounts than [atlas] issuer")
        } else if self.refused {
            Some("Accounts refused to renew it; run `openrms-beacon login`")
        } else {
            None
        };
        if first {
            let how = match why_not {
                None => "renews itself before expiry".to_string(),
                Some(w) => format!("not renewed: {w}"),
            };
            log!("key: expires {}; {how}", crate::utc(c.exp.max(0) as u64));
        }
        if let Some(w) = why_not {
            self.warn_expiry(&c, now_s, w);
            return None;
        }
        if !renew_due(&c, now_s) {
            return None;
        }
        let path = self.path.clone()?;
        let pending = match prepare(&path) {
            Ok(p) => p,
            Err(e) => {
                log!("key: can't write {} ({e}); not renewing", path.display());
                self.warn_expiry(&c, now_s, "the key file can't be written");
                return None;
            }
        };
        match renew(&self.agent, &self.issuer, key) {
            Ok(new) => {
                self.retry_since = None;
                self.warned = 0;
                let exp = claims(&new).map_or(0, |c| c.exp.max(0) as u64);
                match pending.commit(&new) {
                    Ok(()) => log!(
                        "key: renewed; saved to {}, expires {}",
                        path.display(),
                        crate::utc(exp)
                    ),
                    Err(e) => {
                        log!(
                            "key: renewed, but saving to {} failed: {e}; using it and retrying the save",
                            path.display()
                        );
                        self.unsaved = Some(new.clone());
                        self.next = Some(now + Duration::from_secs(60));
                    }
                }
                Some(new)
            }
            Err(e @ (Fail::Transport(_) | Fail::Status(429 | 500.., _, _))) => {
                let since = *self.retry_since.get_or_insert(now);
                if now.duration_since(since) < RETRY_WINDOW {
                    self.next = Some(now + Duration::from_secs(30));
                    log!("key: renewal failed ({e}); retrying in 30 s");
                } else {
                    self.retry_since = None;
                    log!("key: renewal failed ({e}); trying again in an hour");
                }
                None
            }
            Err(e) => {
                log!("key: Accounts refused to renew the key ({e}); run `openrms-beacon login`");
                self.refused = true;
                None
            }
        }
    }

    fn warn_expiry(&mut self, c: &Claims, now_s: i64, why: &str) {
        if c.exp <= 0 {
            return;
        }
        let left = c.exp - now_s;
        let level = match left {
            ..=0 => 3,
            l if l <= 3 * DAY => 2,
            l if l <= 14 * DAY => 1,
            _ => 0,
        };
        if level > self.warned {
            self.warned = level;
            if level == 3 {
                log!("key: warning: the key has EXPIRED; Atlas will refuse heartbeats ({why})");
            } else {
                log!(
                    "key: warning: the key expires in {} day(s), {} ({why})",
                    (left + DAY - 1) / DAY,
                    crate::utc(c.exp as u64)
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::mock::fake_key as key;

    #[test]
    fn reads_claims_and_schedules_renewal() {
        let k = key(&format!(
            r#"{{"iss":"https://auth.openrms.dev","iat":0,"exp":{},"renewable":true}}"#,
            90 * DAY
        ));
        let c = claims(&k).unwrap();
        assert!(issued_by(&c, "https://auth.openrms.dev/"));
        assert!(!issued_by(&c, "http://localhost:8789"));
        assert!(!renew_due(&c, 60 * DAY - 1));
        assert!(renew_due(&c, 60 * DAY), "30 days ahead");
        let year = claims(&key(&format!(
            r#"{{"iat":0,"exp":{},"renewable":true}}"#,
            365 * DAY
        )))
        .unwrap();
        assert!(!renew_due(&year, 335 * DAY - 1) && renew_due(&year, 335 * DAY));
        let short = claims(&key(&format!(
            r#"{{"iat":0,"exp":{},"renewable":true}}"#,
            30 * DAY
        )))
        .unwrap();
        assert!(
            !renew_due(&short, 19 * DAY) && renew_due(&short, 20 * DAY),
            "a third of the lifetime, not the whole of it"
        );
        let fixed = claims(&key(&format!(r#"{{"iat":0,"exp":{}}}"#, 90 * DAY))).unwrap();
        assert!(!renew_due(&fixed, 89 * DAY));
        assert!(claims("ormk_nope").is_none() && claims("ormsw_a.b.c").is_none());
    }

    #[test]
    fn device_flow_poll_states() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(
            classify(&v(r#"{"error":"authorization_pending"}"#), 5),
            Poll::Wait(5)
        );
        assert_eq!(classify(&v(r#"{"error":"slow_down"}"#), 5), Poll::Wait(10));
        assert!(
            matches!(classify(&v(r#"{"error":"access_denied"}"#), 5), Poll::Fail(m) if m.contains("declined"))
        );
        assert!(
            matches!(classify(&v(r#"{"error":"expired_token"}"#), 5), Poll::Fail(m) if m.contains("expired"))
        );
        assert!(matches!(
            classify(&v(r#"{"error":"invalid_client"}"#), 5),
            Poll::Fail(_)
        ));
        assert_eq!(
            classify(&v(r#"{"access_token":"t","token_type":"Bearer"}"#), 5),
            Poll::Token("t".into())
        );
    }

    #[test]
    fn atomic_private_write_keeps_the_old_key_until_commit() {
        let dir = std::env::temp_dir().join(format!("beacon-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key");
        std::fs::write(&path, "ormk_old\n").unwrap();
        let p = prepare(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ormk_old\n");
        drop(p); // abandoned (renewal failed): old key intact, no temp left
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ormk_old\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        write_key(&path, "ormk_new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ormk_new\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(prepare(&dir.join("missing-dir").join("key")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn non_renewable_key_warns_at_14_and_3_days_only() {
        let k = key(&format!(r#"{{"iat":0,"exp":{}}}"#, 90 * DAY));
        let mut r = Renewer::new("http://127.0.0.1:9", None);
        let t0 = Instant::now();
        let h = Duration::from_secs(3600);
        let mut levels = Vec::new();
        for (i, day) in [10, 76, 76, 77, 87, 88, 91].iter().enumerate() {
            assert_eq!(r.tick(t0 + h * (i as u32 + 1) * 2, day * DAY, &k), None);
            levels.push(r.warned);
        }
        assert_eq!(levels, [0, 1, 1, 1, 2, 2, 3]);
    }
}
