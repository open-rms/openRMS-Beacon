//! Localhost fakes shared by the in-crate tests and tests/cli.rs: a rigctld that answers `+f`,
//! and a minimal HTTP/1.1 Atlas that records every request.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

pub struct FakeRig {
    pub addr: String,
    /// None: answer `RPRT -1` (rig not responding).
    pub freq: Arc<Mutex<Option<u64>>>,
    /// Every byte any client wrote.
    pub received: Arc<Mutex<Vec<u8>>>,
}

impl FakeRig {
    pub fn start(freq: u64) -> FakeRig {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let f = Arc::new(Mutex::new(Some(freq)));
        let received = Arc::new(Mutex::new(Vec::new()));
        let (f2, r2) = (f.clone(), received.clone());
        thread::spawn(move || {
            for s in l.incoming().flatten() {
                let mut s = s;
                let mut line = String::new();
                if BufReader::new(&s).read_line(&mut line).is_err() {
                    continue;
                }
                r2.lock().unwrap().extend_from_slice(line.as_bytes());
                let reply = match (line.as_str(), *f2.lock().unwrap()) {
                    ("+f\n", Some(hz)) => format!("get_freq:\nFrequency: {hz}\nRPRT 0\n"),
                    _ => "RPRT -1\n".to_string(),
                };
                let _ = s.write_all(reply.as_bytes());
            }
        });
        FakeRig {
            addr,
            freq: f,
            received,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub auth: String,
    pub body: String,
}

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

pub struct MockAtlas {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Req>>>,
    /// Replies for heartbeats, used in order; when empty, 200 with no warnings.
    pub beat_replies: Arc<Mutex<VecDeque<Reply>>>,
    /// Replies for PUT/DELETE .../state, used in order; when empty, the normal answer.
    pub state_replies: Arc<Mutex<VecDeque<Reply>>>,
    /// What GET /me/gateways returns; PUT .../channels changes it like Atlas does.
    pub gateways: Arc<Mutex<serde_json::Value>>,
}

/// PUT .../channels as Atlas does it (channelsync.ts): merge on (frequency, modem, variant),
/// keep matching ids, delete what the body leaves out; 409 on a Winlink listing.
fn put_channels(gws: &mut serde_json::Value, path: &str, body: &str) -> Reply {
    use serde_json::{Value, json};
    let id = path
        .trim_start_matches("/api/v1/me/gateways/")
        .trim_end_matches("/channels");
    let Some(g) = gws["gateways"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|g| g["id"] == id)
    else {
        return reply(404, r#"{"error":"not_found"}"#);
    };
    if g["source"] == "winlink" {
        return reply(
            409,
            r#"{"error":"This is a Winlink listing: its channels come from Winlink's own list"}"#,
        );
    }
    let b: Value = serde_json::from_str(body).unwrap_or_default();
    let rows = b["channels"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() || rows.len() > 64 {
        return reply(400, r#"{"error":"invalid channels"}"#);
    }
    let key = |c: &Value| {
        (
            c["frequencyHz"].as_u64(),
            c["modem"].as_str().map(String::from),
            c["variant"].as_str().unwrap_or("").to_string(),
        )
    };
    let old = g["channels"].as_array().cloned().unwrap_or_default();
    let (mut added, mut updated, mut unchanged) = (0, 0, 0);
    let mut out = Vec::new();
    for (n, r) in rows.iter().enumerate() {
        if rows[..n].iter().any(|o| key(o) == key(r)) {
            return reply(400, r#"{"error":"channel is listed twice"}"#);
        }
        let mut row = r.clone();
        row["serviceCode"] = json!(r["serviceCode"].as_str().unwrap_or("PUBLIC"));
        match old.iter().find(|o| key(o) == key(r)) {
            Some(o) => {
                row["id"] = o["id"].clone();
                let same = ["serviceCode", "notes", "extraServiceCodes", "antenna"]
                    .iter()
                    .all(|k| o[k] == row[k]);
                if same { unchanged += 1 } else { updated += 1 }
            }
            None => {
                row["id"] = json!(format!("ch-{n}-{}", r["frequencyHz"]));
                added += 1;
            }
        }
        out.push(row);
    }
    let removed = old
        .iter()
        .filter(|o| !rows.iter().any(|r| key(r) == key(o)))
        .count();
    g["channels"] = json!(out);
    reply(200, &json!({"added": added, "updated": updated, "removed": removed, "unchanged": unchanged, "channels": out}).to_string())
}

pub fn reply(status: u16, body: &str) -> Reply {
    Reply {
        status,
        headers: vec![],
        body: body.into(),
    }
}

/// A minimal HTTP/1.1 server on localhost: one request per connection, every request recorded.
pub fn serve(handler: impl Fn(&Req) -> Reply + Send + 'static) -> (String, Arc<Mutex<Vec<Req>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let reqs = requests.clone();
    thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(s);
            let mut first = String::new();
            if r.read_line(&mut first).is_err() {
                continue;
            }
            let mut parts = first.split_whitespace();
            let (method, path) = (
                parts.next().unwrap_or("").to_string(),
                parts.next().unwrap_or("").to_string(),
            );
            let (mut len, mut auth) = (0usize, String::new());
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                    break;
                }
                let (k, v) = h.split_once(':').unwrap_or((&h, ""));
                match k.to_ascii_lowercase().as_str() {
                    "content-length" => len = v.trim().parse().unwrap_or(0),
                    "authorization" => auth = v.trim().to_string(),
                    _ => {}
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let req = Req {
                method,
                path,
                auth,
                body: String::from_utf8_lossy(&body).to_string(),
            };
            let reply = handler(&req);
            reqs.lock().unwrap().push(req);
            let mut out = format!(
                "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                reply.status,
                reply.body.len()
            );
            for (k, v) in &reply.headers {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            out.push_str(&reply.body);
            let _ = r.get_mut().write_all(out.as_bytes());
        }
    });
    (url, requests)
}

impl MockAtlas {
    pub fn start(gateways_json: &str) -> MockAtlas {
        let beat_replies = Arc::new(Mutex::new(VecDeque::new()));
        let state_replies = Arc::new(Mutex::new(VecDeque::<Reply>::new()));
        let gateways = Arc::new(Mutex::new(
            serde_json::from_str::<serde_json::Value>(gateways_json).unwrap(),
        ));
        let (replies, gws, sr) = (
            beat_replies.clone(),
            gateways.clone(),
            state_replies.clone(),
        );
        let (url, requests) = serve(move |r| {
            if r.method == "GET" && r.path == "/api/v1/me/gateways" {
                reply(200, &gws.lock().unwrap().to_string())
            } else if r.method == "PUT" && r.path.ends_with("/channels") {
                put_channels(&mut gws.lock().unwrap(), &r.path, &r.body)
            } else if let Some(x) = r
                .path
                .ends_with("/state")
                .then(|| sr.lock().unwrap().pop_front())
                .flatten()
            {
                x
            } else if r.path.ends_with("/state") && r.method == "PUT" {
                let b: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                let declared = serde_json::json!({"state": b["state"], "note": b["note"].as_str().unwrap_or(""),
                    "until": b["until"].as_str().unwrap_or("2026-12-12T00:00:00Z"), "at": "2026-12-09T00:00:00Z", "by": "owner"});
                reply(
                    200,
                    &serde_json::json!({ "declared": declared }).to_string(),
                )
            } else if r.path.ends_with("/state") && r.method == "DELETE" {
                reply(200, r#"{"declared":null}"#)
            } else if r.method == "POST" && r.path.ends_with("/heartbeat") {
                replies.lock().unwrap().pop_front().unwrap_or(reply(
                    200,
                    r#"{"ok":true,"at":"2026-12-09T00:00:00Z","warnings":[]}"#,
                ))
            } else {
                reply(404, r#"{"error":"not_found"}"#)
            }
        });
        MockAtlas {
            url,
            requests,
            beat_replies,
            state_replies,
            gateways,
        }
    }

    pub fn beats(&self) -> Vec<Req> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "POST")
            .cloned()
            .collect()
    }
}

pub const GW_ID: &str = "0b9b3c8e-1f0a-4d6e-9a43-5c1b2d3e4f50";

pub fn gateways_json() -> String {
    format!(
        r#"{{"gateways":[{{"id":"{GW_ID}","source":"openrms","callsign":"N0CALL-10","channelsReadOnly":false,"status":"online","declared":null,
          "channels":[{{"id":"c1","frequencyHz":7101500,"band":"40m","modem":"vara-hf","modemLabel":"VARA HF","variant":null,"serviceCode":"PUBLIC","extraServiceCodes":[],"notes":"set on the website","antenna":"dipole","operatingHours":"00-23","baud":"0"}},
                      {{"id":"c2","frequencyHz":14105000,"band":"20m","modem":"vara-hf","variant":"2300","serviceCode":"EMCOMM","extraServiceCodes":[],"notes":"","operatingHours":"00-23","baud":"0"}}]}},
        {{"id":"11111111-2222-3333-4444-555555555555","source":"winlink","callsign":"N0CALL-11","channelsReadOnly":true,
          "channels":[{{"id":"w1","frequencyHz":3585000,"modem":"ardop","variant":"500","serviceCode":"PUBLIC"}}]}}]}}"#
    )
}

/// Secrets the mock hands out; tests assert none of them is ever printed.
pub const DEVICE_CODE: &str = "dc-secret-device-code";
pub const ACCESS_TOKEN: &str = "at-secret-access-token";
pub const USER_CODE: &str = "WDJB-MJHT";

/// An `ormk_` key with these claims (unsigned: the beacon never verifies, Atlas does).
pub fn fake_key(claims: &str) -> String {
    use base64::Engine;
    let enc = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
    format!(
        "ormk_{}.{}.c2ln",
        enc(r#"{"typ":"openrms-key+jwt","alg":"EdDSA"}"#),
        enc(claims)
    )
}

/// openRMS Accounts: discovery, device code, token (scripted), key minting and renewal (scripted).
pub struct MockAccounts {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Req>>>,
    /// Token-endpoint replies in order; when empty, the access token.
    pub token_replies: Arc<Mutex<VecDeque<Reply>>>,
    /// Renewal replies in order; when empty, `renewed`.
    pub renew_replies: Arc<Mutex<VecDeque<Reply>>>,
    /// What POST /api/v1/keys returns.
    pub minted: String,
    pub renewed: String,
}

impl MockAccounts {
    pub fn start(interval: u64) -> MockAccounts {
        let token_replies = Arc::new(Mutex::new(VecDeque::new()));
        let renew_replies = Arc::new(Mutex::new(VecDeque::new()));
        let url_cell = Arc::new(Mutex::new(String::new()));
        let (tr, rr, u) = (
            token_replies.clone(),
            renew_replies.clone(),
            url_cell.clone(),
        );
        let keys = Arc::new(Mutex::new((String::new(), String::new())));
        let k2 = keys.clone();
        let (url, requests) = serve(move |r| {
            let url = u.lock().unwrap().clone();
            let json = |v: serde_json::Value| reply(200, &v.to_string());
            match (r.method.as_str(), r.path.as_str()) {
                ("GET", "/.well-known/openid-configuration") => json(serde_json::json!({
                    "issuer": url,
                    "device_authorization_endpoint": format!("{url}/api/auth/device/code"),
                    "token_endpoint": format!("{url}/api/auth/oauth2/token"),
                })),
                ("POST", "/api/auth/device/code") => json(serde_json::json!({
                    "device_code": DEVICE_CODE, "user_code": USER_CODE,
                    "verification_uri": format!("{url}/device"),
                    "verification_uri_complete": format!("{url}/device?user_code={USER_CODE}"),
                    "interval": interval, "expires_in": 600,
                })),
                ("POST", "/api/auth/oauth2/token") => tr.lock().unwrap().pop_front().unwrap_or_else(|| {
                    json(serde_json::json!({"access_token": ACCESS_TOKEN, "token_type": "Bearer", "expires_in": 900}))
                }),
                ("POST", "/api/v1/keys") if r.auth == format!("Bearer {ACCESS_TOKEN}") => {
                    json(serde_json::json!({"key": k2.lock().unwrap().0}))
                }
                ("POST", "/api/v1/keys/renew") => rr
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| json(serde_json::json!({"key": k2.lock().unwrap().1}))),
                ("POST", _) => reply(401, r#"{"error":"unauthorized"}"#),
                _ => reply(404, r#"{"error":"not_found"}"#),
            }
        });
        *url_cell.lock().unwrap() = url.clone();
        let far = 4_000_000_000i64;
        let minted = fake_key(&format!(
            r#"{{"iss":"{url}","jti":"minted","iat":{},"exp":{far},"renewable":true}}"#,
            far - 90 * 86400
        ));
        let renewed = fake_key(&format!(
            r#"{{"iss":"{url}","jti":"renewed","iat":{},"exp":{far},"renewable":true,"replaces":"old"}}"#,
            far - 90 * 86400
        ));
        *keys.lock().unwrap() = (minted.clone(), renewed.clone());
        MockAccounts {
            url,
            requests,
            token_replies,
            renew_replies,
            minted,
            renewed,
        }
    }

    pub fn error(status: u16, error: &str) -> Reply {
        reply(status, &format!(r#"{{"error":"{error}"}}"#))
    }
}
