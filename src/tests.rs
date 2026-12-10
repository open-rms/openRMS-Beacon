//! The beacon loop against a fake rigctld and a mock Atlas on localhost, with a synthetic clock.

use super::*;
use crate::daemon::*;
use mock::{FakeRig, GW_ID, MockAtlas, Reply};
use serde_json::json;

const KEY: &str = "ormk_test.key.value";

fn beacon(rig: &FakeRig, atlas: &MockAtlas, report_frequency: bool, channels: &str) -> Beacon {
    let toml = format!(
        "[atlas]\nurl = \"{}\"\n[rig]\nrigctld = \"{}\"\n[beacon]\nreport_frequency = {report_frequency}\nreport_busy = true\n\
         [[node]]\ncallsign = \"N0CALL-10\"\nid = \"{GW_ID}\"\n{channels}",
        atlas.url, rig.addr
    );
    let cfg = Config::parse(&toml).unwrap();
    let client = Client::new(cfg.atlas_url(), KEY.into());
    Beacon::new(cfg, client, vec![GW_ID.into()])
}

const ONE_CHANNEL: &str = "[[node.channel]]\nmodem = \"vara-hf\"\nfrequency_hz = 7101500\n";
const TWO_MODEMS: &str = "[[node.channel]]\nmodem = \"vara-hf\"\nfrequency_hz = 7101500\n\
                          [[node.channel]]\nmodem = \"ardop\"\nfrequency_hz = 10145000\n";

fn body(r: &mock::Req) -> Value {
    serde_json::from_str(&r.body).unwrap()
}

fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[test]
fn opt_in_off_sends_no_frequency_and_never_asks_rigctld() {
    let (rig, atlas) = (FakeRig::start(7_101_500), MockAtlas::start("{}"));
    let mut b = beacon(&rig, &atlas, false, ONE_CHANNEL);
    b.tick(Instant::now());
    let beats = atlas.beats();
    assert_eq!(beats.len(), 1);
    assert_eq!(beats[0].path, format!("/api/v1/gateways/{GW_ID}/heartbeat"));
    assert_eq!(beats[0].auth, format!("Bearer {KEY}"));
    assert_eq!(
        body(&beats[0]),
        json!({"currentModem": "vara-hf", "software": atlas::SOFTWARE})
    );
    assert!(
        rig.received.lock().unwrap().is_empty(),
        "rigctld must not be polled"
    );
}

#[test]
fn opt_in_off_with_several_modems_sends_no_modem() {
    let (rig, atlas) = (FakeRig::start(10_145_000), MockAtlas::start("{}"));
    let mut b = beacon(&rig, &atlas, false, TWO_MODEMS);
    b.tick(Instant::now());
    assert_eq!(
        body(&atlas.beats()[0]),
        json!({"software": atlas::SOFTWARE})
    );
}

#[test]
fn opt_in_on_reports_frequency_and_changes() {
    let (rig, atlas) = (FakeRig::start(10_145_000), MockAtlas::start("{}"));
    let mut b = beacon(&rig, &atlas, true, TWO_MODEMS);
    let t0 = Instant::now();
    b.tick(t0);
    assert_eq!(
        body(&atlas.beats()[0]),
        json!({"currentFrequencyHz": 10_145_000, "currentModem": "ardop", "software": atlas::SOFTWARE})
    );
    // The rig moves: no beat inside 20 s, one at 20 s, then quiet until the periodic one.
    *rig.freq.lock().unwrap() = Some(7_102_000);
    b.tick(t0 + s(5));
    b.tick(t0 + s(15));
    assert_eq!(atlas.beats().len(), 1);
    b.tick(t0 + s(20));
    assert_eq!(
        body(&atlas.beats()[1]),
        json!({"currentFrequencyHz": 7_102_000, "currentModem": "vara-hf", "software": atlas::SOFTWARE})
    );
    b.tick(t0 + s(25));
    b.tick(t0 + s(139));
    assert_eq!(atlas.beats().len(), 2);
    b.tick(t0 + s(140));
    assert_eq!(atlas.beats().len(), 3);
    // Only ever `+f`.
    let sent = String::from_utf8(rig.received.lock().unwrap().clone()).unwrap();
    assert!(sent.split_inclusive('\n').all(|l| l == "+f\n"), "{sent:?}");
}

#[test]
fn known_frequency_survives_a_failed_poll_then_expires() {
    let (rig, atlas) = (FakeRig::start(7_101_500), MockAtlas::start("{}"));
    let mut b = beacon(&rig, &atlas, true, ONE_CHANNEL);
    let t0 = Instant::now();
    b.tick(t0);
    *rig.freq.lock().unwrap() = None; // rigctld now answers RPRT -1
    b.tick(t0 + s(120));
    assert_eq!(
        body(&atlas.beats()[1])["currentFrequencyHz"],
        7_101_500,
        "a known frequency is never dropped"
    );
    b.tick(t0 + s(360));
    let last = body(&atlas.beats()[2]);
    assert!(
        last.get("currentFrequencyHz").is_none(),
        "stale after {FREQ_KEEP:?}: {last}"
    );
}

/// What the TUI's Status and Channels screens read: the matched channel and the limiter.
#[test]
fn snapshot_has_channels_and_limiter() {
    let (rig, atlas) = (FakeRig::start(7_102_000), MockAtlas::start("{}"));
    let two =
        format!("{ONE_CHANNEL}[[node.channel]]\nmodem = \"ardop\"\nfrequency_hz = 14105000\n");
    let mut b = beacon(&rig, &atlas, true, &two);
    b.tick(Instant::now());
    let n = &b.status()["nodes"][0];
    let cur: Vec<_> = n["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["current"].clone())
        .collect();
    assert_eq!(cur, [true, false], "7.102000 is within 3 kHz of 7.101500");
    assert_eq!(n["limiter"]["sentLastHour"], 1);
    assert_eq!(n["limiter"]["failures"], 0);
    assert!(n["limiter"]["nextBeat"].as_str().unwrap().ends_with('Z'));
    assert!(n["limiter"]["holdUntil"].is_null());
}

#[test]
fn honours_429_retry_after_without_retrying() {
    let (rig, atlas) = (FakeRig::start(7_101_500), MockAtlas::start("{}"));
    atlas.beat_replies.lock().unwrap().push_back(Reply {
        status: 429,
        headers: vec![("Retry-After".into(), "600".into())],
        body: r#"{"error":"rate_limited"}"#.into(),
    });
    let mut b = beacon(&rig, &atlas, true, ONE_CHANNEL);
    let t0 = Instant::now();
    b.tick(t0);
    *rig.freq.lock().unwrap() = Some(7_103_000); // a change would normally beat at 20 s
    for t in [1, 20, 120, 300, 599] {
        b.tick(t0 + s(t));
    }
    assert_eq!(atlas.beats().len(), 1, "nothing before Retry-After");
    b.tick(t0 + s(600));
    assert_eq!(atlas.beats().len(), 2);
    assert_eq!(body(&atlas.beats()[1])["currentFrequencyHz"], 7_103_000);
}

#[test]
fn backs_off_after_errors() {
    let (rig, atlas) = (FakeRig::start(7_101_500), MockAtlas::start("{}"));
    atlas.beat_replies.lock().unwrap().push_back(Reply {
        status: 503,
        headers: vec![],
        body: "down".into(),
    });
    let mut b = beacon(&rig, &atlas, false, ONE_CHANNEL);
    let t0 = Instant::now();
    b.tick(t0);
    b.tick(t0 + s(120));
    assert_eq!(atlas.beats().len(), 1, "doubled wait after a failure");
    b.tick(t0 + s(240));
    assert_eq!(atlas.beats().len(), 2);
}

#[test]
fn warnings_and_lookup() {
    let atlas = MockAtlas::start(&mock::gateways_json());
    atlas.beat_replies.lock().unwrap().push_back(Reply {
        status: 200,
        headers: vec![],
        body: r#"{"ok":true,"at":"x","warnings":["frequency_unlisted"]}"#.into(),
    });
    let c = Client::new(&atlas.url, KEY.into());
    assert_eq!(
        c.heartbeat(GW_ID, &json!({})).unwrap(),
        vec!["frequency_unlisted"]
    );
    let gws = c.my_gateways().unwrap();
    assert_eq!(atlas::find_node(&gws, "N0CALL-10").unwrap().id, GW_ID);
    let wl = atlas::find_node(&gws, "N0CALL-11").unwrap();
    assert!(wl.channels_read_only && wl.source == "winlink");
}

#[test]
fn utc_format() {
    assert_eq!(utc(0), "1970-01-01T00:00:00Z");
    assert_eq!(utc(1_700_000_000), "2023-11-14T22:13:20Z");
    assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
}

/// Detection with a real listener on this machine: `detected` rides every heartbeat when opted
/// in, is absent otherwise, and never causes an extra beat.
#[cfg(target_os = "linux")]
#[test]
fn detected_rides_heartbeats_only_when_opted_in() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let channels = format!(
        "[[node.channel]]\nmodem = \"vara-hf\"\nhost = \"127.0.0.1:{port}\"\n\
         [[node.channel]]\nmodem = \"ardop\"\nhost = \"127.0.0.1:1\"\n\
         [[node.channel]]\nmodem = \"modem73\"\nhost = \"192.0.2.1:8001\"\n"
    );
    for report in [true, false] {
        let atlas = MockAtlas::start("{}");
        let toml = format!(
            "[atlas]\nurl = \"{}\"\n[beacon]\nreport_detected = {report}\n[detect]\nenabled = true\ninterval_s = 10\n\
             [[node]]\ncallsign = \"N0CALL-10\"\nid = \"{GW_ID}\"\n{channels}",
            atlas.url
        );
        let cfg = Config::parse(&toml).unwrap();
        let mut b = Beacon::new(cfg, Client::new(&atlas.url, KEY.into()), vec![GW_ID.into()]);
        let t0 = Instant::now();
        b.tick(t0);
        b.tick(t0 + s(10)); // a new detection, same result: no beat
        b.tick(t0 + s(120));
        let beats = atlas.beats();
        assert_eq!(beats.len(), 2);
        let want = json!([{"modem": "vara-hf", "confirmed": true}, {"modem": "ardop", "confirmed": false}]);
        for beat in &beats {
            assert_eq!(body(beat).get("detected"), report.then_some(&want));
        }
    }
    l.set_nonblocking(true).unwrap();
    assert!(l.accept().is_err(), "nothing connected to the modem port");
}

// ------------------------------------------------------------------ login and renewal

fn endpoints(acc: &mock::MockAccounts) -> keys::Endpoints {
    keys::discover(&keys::agent(), &acc.url).unwrap()
}

#[test]
fn device_flow_polls_with_interval_and_slow_down() {
    let acc = mock::MockAccounts::start(2);
    for e in [
        "authorization_pending",
        "slow_down",
        "authorization_pending",
    ] {
        acc.token_replies
            .lock()
            .unwrap()
            .push_back(mock::MockAccounts::error(400, e));
    }
    let (agent, ep) = (keys::agent(), endpoints(&acc));
    let dc = keys::device_code(&agent, &ep).unwrap();
    assert_eq!((dc.user_code.as_str(), dc.interval), (mock::USER_CODE, 2));
    let mut slept = Vec::new();
    let token = keys::poll(&agent, &ep, &dc, &mut |d| slept.push(d.as_secs())).unwrap();
    assert_eq!(token, mock::ACCESS_TOKEN);
    assert_eq!(
        slept,
        [2, 2, 7, 7],
        "waits the interval, +5 s after slow_down"
    );
    let reqs = acc.requests.lock().unwrap().clone();
    let code_req = reqs
        .iter()
        .find(|r| r.path == "/api/auth/device/code")
        .unwrap();
    assert!(
        code_req.body.contains("client_id=openrms-beacon"),
        "{}",
        code_req.body
    );
    assert!(
        code_req.body.contains("scope=openid+keys"),
        "{}",
        code_req.body
    );
    let polls: Vec<_> = reqs
        .iter()
        .filter(|r| r.path == "/api/auth/oauth2/token")
        .collect();
    assert_eq!(polls.len(), 4);
    assert!(
        polls[0]
            .body
            .contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code")
    );
    assert!(
        polls[0]
            .body
            .contains(&format!("device_code={}", mock::DEVICE_CODE))
    );
}

#[test]
fn device_flow_stops_on_denied_and_expiry() {
    let acc = mock::MockAccounts::start(1);
    acc.token_replies
        .lock()
        .unwrap()
        .push_back(mock::MockAccounts::error(400, "access_denied"));
    let (agent, ep) = (keys::agent(), endpoints(&acc));
    let dc = keys::device_code(&agent, &ep).unwrap();
    let e = keys::poll(&agent, &ep, &dc, &mut |_| {}).unwrap_err();
    assert!(e.to_string().contains("declined"), "{e}");
    acc.token_replies
        .lock()
        .unwrap()
        .push_back(mock::MockAccounts::error(400, "expired_token"));
    let e = keys::poll(&agent, &ep, &dc, &mut |_| {}).unwrap_err();
    assert!(e.to_string().contains("expired"), "{e}");
    // Never approved: stops once the code's lifetime has been waited out.
    for _ in 0..700 {
        acc.token_replies
            .lock()
            .unwrap()
            .push_back(mock::MockAccounts::error(400, "authorization_pending"));
    }
    let mut polls = 0;
    let e = keys::poll(&agent, &ep, &dc, &mut |_| polls += 1).unwrap_err();
    assert!(e.to_string().contains("expired"), "{e}");
    assert_eq!(polls, 601, "expires_in 600 at interval 1");
}

#[test]
fn mint_asks_for_the_beacon_key() {
    let acc = mock::MockAccounts::start(1);
    let k = keys::mint(
        &keys::agent(),
        &acc.url,
        mock::ACCESS_TOKEN,
        "https://atlas.openrms.dev/",
        "openRMS Beacon N0CALL-10",
    )
    .unwrap();
    assert_eq!(k, acc.minted);
    let reqs = acc.requests.lock().unwrap().clone();
    assert_eq!(reqs[0].auth, format!("Bearer {}", mock::ACCESS_TOKEN));
    assert_eq!(
        body(&reqs[0]),
        json!({"aud": "https://atlas.openrms.dev", "scopes": ["heartbeat", "gateways:read", "gateways:write"],
               "name": "openRMS Beacon N0CALL-10", "expires_in_days": 90})
    );
    assert!(keys::mint(&keys::agent(), &acc.url, "wrong", "https://a", "n").is_err());
}

pub(crate) fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("beacon-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A renewable key 20 days from expiry, issued by the mock.
fn due_key(acc: &mock::MockAccounts) -> String {
    let now = unix_now() as i64;
    mock::fake_key(&format!(
        r#"{{"iss":"{}","iat":{},"exp":{},"renewable":true}}"#,
        acc.url,
        now - 70 * 86400,
        now + 20 * 86400
    ))
}

#[test]
fn renewal_swaps_and_saves_the_key_then_beats_with_it() {
    let (acc, atlas) = (mock::MockAccounts::start(1), MockAtlas::start("{}"));
    let dir = temp_dir("renew");
    let path = dir.join("key");
    let old = due_key(&acc);
    std::fs::write(&path, format!("{old}\n")).unwrap();
    let toml = format!(
        "[atlas]\nurl = \"{}\"\nissuer = \"{}\"\n[[node]]\ncallsign = \"N0CALL-10\"\nid = \"{GW_ID}\"\n",
        atlas.url, acc.url
    );
    let mut b = Beacon::new(
        Config::parse(&toml).unwrap(),
        Client::new(&atlas.url, old.clone()),
        vec![GW_ID.into()],
    );
    b.renewer = Some(keys::Renewer::new(&acc.url, Some(path.clone())));
    let t0 = Instant::now();
    b.tick(t0);
    assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), acc.renewed);
    let renew = acc.requests.lock().unwrap()[0].clone();
    assert_eq!(
        (renew.path.as_str(), renew.auth.clone()),
        ("/api/v1/keys/renew", format!("Bearer {old}"))
    );
    assert_eq!(atlas.beats()[0].auth, format!("Bearer {}", acc.renewed));
    b.tick(t0 + s(7200));
    assert_eq!(
        acc.requests.lock().unwrap().len(),
        1,
        "the new key is not due"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn renewal_retries_for_ten_minutes_and_keeps_the_old_key() {
    let acc = mock::MockAccounts::start(1);
    let dir = temp_dir("renew-retry");
    let path = dir.join("key");
    let old = due_key(&acc);
    std::fs::write(&path, format!("{old}\n")).unwrap();
    for _ in 0..30 {
        acc.renew_replies
            .lock()
            .unwrap()
            .push_back(mock::MockAccounts::error(503, "unavailable"));
    }
    let mut r = keys::Renewer::new(&acc.url, Some(path.clone()));
    let (t0, now_s) = (Instant::now(), unix_now() as i64);
    let n = || acc.requests.lock().unwrap().len();
    assert_eq!(r.tick(t0, now_s, &old), None);
    assert_eq!(r.tick(t0 + s(29), now_s, &old), None);
    assert_eq!(n(), 1, "next try 30 s later");
    for i in 1..=19 {
        r.tick(t0 + s(30 * i), now_s, &old);
    }
    assert_eq!(n(), 20, "every 30 s within the 10-minute window");
    r.tick(t0 + s(600), now_s, &old);
    assert_eq!(n(), 21);
    r.tick(t0 + s(630), now_s, &old);
    r.tick(t0 + s(4199), now_s, &old);
    assert_eq!(n(), 21, "then hourly");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().trim(),
        old,
        "old key kept"
    );
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "no temp file left"
    );
    // A refusal stops renewal for good.
    acc.renew_replies.lock().unwrap().clear();
    acc.renew_replies
        .lock()
        .unwrap()
        .push_back(mock::MockAccounts::error(401, "key_revoked"));
    assert_eq!(r.tick(t0 + s(4200), now_s, &old), None);
    r.tick(t0 + s(20000), now_s, &old);
    assert_eq!(n(), 22);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn env_or_foreign_keys_are_never_sent_for_renewal() {
    let acc = mock::MockAccounts::start(1);
    let key = due_key(&acc);
    let now_s = unix_now() as i64;
    let mut env = keys::Renewer::new(&acc.url, None);
    assert_eq!(env.tick(Instant::now(), now_s, &key), None);
    let dir = temp_dir("renew-foreign");
    let mut foreign = keys::Renewer::new("https://other.example", Some(dir.join("key")));
    assert_eq!(foreign.tick(Instant::now(), now_s, &key), None);
    assert!(acc.requests.lock().unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

// ------------------------------------------------------------------ control socket

#[test]
fn proto_round_trips() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let ctl = ipc::Ctl {
        snapshot: std::sync::Arc::new(std::sync::Mutex::new(json!({"software": "x"}))),
        tx,
        cfg_path: "/nonexistent/beacon.toml".into(),
    };
    let r = |l: &str| serde_json::from_str::<Value>(&ctl.handle_line(l)).unwrap();
    assert_eq!(
        r(r#"{"id": 7, "method": "status"}"#),
        json!({"id": 7, "ok": true, "result": {"software": "x"}})
    );
    assert_eq!(r(r#"{"id": "a", "method": "nope"}"#)["ok"], false);
    assert!(
        r(r#"{"method": "nope"}"#)["error"]
            .as_str()
            .unwrap()
            .contains("config.set")
    );
    let bad = r("not json");
    assert_eq!(
        (bad["id"].clone(), bad["ok"].clone()),
        (Value::Null, json!(false))
    );
    assert_eq!(
        r(r#"{"method": "config.get"}"#)["ok"],
        false,
        "missing file is an error, not a panic"
    );
    // The main loop is gone: daemon methods fail cleanly.
    drop(_rx);
    assert_eq!(r(r#"{"method": "reload"}"#)["ok"], false);
}

#[cfg(unix)]
struct Daemon {
    dir: PathBuf,
    sock: PathBuf,
}

#[cfg(unix)]
impl Daemon {
    /// A beacon with its config and key files, its control socket, and a main loop thread, as
    /// `run` wires them.
    fn start(name: &str, atlas: &MockAtlas, rig: &FakeRig) -> Daemon {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir(name);
        let cfg_path = dir.join("beacon.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "[atlas]\nurl = \"{}\"\n[rig]\nrigctld = \"{}\"\n[[node]]\ncallsign = \"N0CALL-10\"\nid = \"{GW_ID}\"\n{ONE_CHANNEL}",
                atlas.url, rig.addr
            ),
        )
        .unwrap();
        std::fs::write(dir.join("key"), format!("{KEY}\n")).unwrap();
        std::fs::set_permissions(dir.join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let (cfg, client, _, key_file) = load_from(&cfg_path).unwrap();
        let mut b = Beacon::new(cfg, client, vec![GW_ID.into()]);
        b.cfg_path = Some(cfg_path.clone());
        b.key_file = key_file;
        let (tx, rx) = std::sync::mpsc::channel::<ipc::Call>();
        let sock = dir.join("ctl.sock");
        let ctl = ipc::Ctl {
            snapshot: b.snapshot.clone(),
            tx,
            cfg_path,
        };
        ipc::serve(&sock, ctl).unwrap();
        std::thread::spawn(move || {
            loop {
                b.tick(Instant::now());
                if let Ok(c) = rx.recv_timeout(Duration::from_millis(50)) {
                    let _ = c.reply.send(b.call(&c.method, &c.params));
                }
            }
        });
        Daemon { dir, sock }
    }

    /// The raw response line, so tests can scan exactly what goes over the socket.
    fn raw(&self, method: &str, params: Value) -> String {
        use std::io::{BufRead, BufReader, Write};
        let mut s = std::os::unix::net::UnixStream::connect(&self.sock).unwrap();
        writeln!(
            s,
            "{}",
            json!({"id": 1, "method": method, "params": params})
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).unwrap();
        line
    }

    fn ok(&self, method: &str, params: Value) -> Value {
        let s = std::os::unix::net::UnixStream::connect(&self.sock).unwrap();
        match ipc::request_on(s, method, params) {
            Ok(v) => v,
            Err(ipc::CallError::Failed(e)) => panic!("{method}: {e}"),
            Err(ipc::CallError::NoDaemon(_)) => unreachable!(),
        }
    }
}

#[cfg(unix)]
#[test]
fn control_socket_end_to_end() {
    use std::os::unix::fs::PermissionsExt;
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    let d = Daemon::start("ipc", &atlas, &rig);
    let mode = std::fs::metadata(&d.sock).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o660, "owner and group only");
    let t0 = Instant::now();
    let status = loop {
        let st = d.ok("status", Value::Null);
        if st["nodes"][0]["lastHeartbeat"]["ok"] == true || t0.elapsed() > s(5) {
            break st;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status["nodes"][0]["id"], GW_ID);
    assert_eq!(status["nodes"][0]["callsign"], "N0CALL-10");
    assert_eq!(status["software"], atlas::SOFTWARE);
    let beats = atlas.beats().len();
    assert_eq!(beats, 1);

    assert!(
        d.ok("config.get", Value::Null)["toml"]
            .as_str()
            .unwrap()
            .contains("N0CALL-10")
    );
    let r = d.ok("config.set", json!({"set": {"beacon.report_busy": true}}));
    assert!(r["reload"]["reloaded"].is_string(), "{r}");
    let cfg_text = std::fs::read_to_string(d.dir.join("beacon.toml")).unwrap();
    assert!(Config::parse(&cfg_text).unwrap().beacon.report_busy);
    assert!(d.dir.join("beacon.toml.bak").exists());
    d.ok("reload", Value::Null);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        atlas.beats().len(),
        beats,
        "reloads never cause a heartbeat burst"
    );

    let err = |m: &str, p: Value| -> String {
        let v: Value = serde_json::from_str(&d.raw(m, p)).unwrap();
        assert_eq!(v["ok"], false, "{m} should fail: {v}");
        v["error"].as_str().unwrap().to_string()
    };
    assert!(
        err(
            "config.set",
            json!({"set": {"atlas.url": "https://evil.example"}})
        )
        .contains("control socket")
    );
    assert!(err("config.set", json!({"set": {"beacon.heartbeat_s": 5}})).contains("heartbeat_s"));
    assert!(err("config.set", json!({})).contains("params"));
    assert_eq!(
        std::fs::read_to_string(d.dir.join("beacon.toml")).unwrap(),
        cfg_text,
        "a refused set writes nothing"
    );

    let logs = d.ok("logs.tail", json!({"n": 1000}));
    assert!(
        logs["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l.as_str().unwrap().contains("config reloaded"))
    );
    let check = d.ok("check", Value::Null);
    assert_eq!(check["ok"], true, "{check}");

    let set = d.ok(
        "state.set",
        json!({"state": "maintenance", "note": "PA replacement", "until": "2026-12-12T18:00:00Z"}),
    );
    assert_eq!(set["declared"]["state"], "maintenance");
    let put = atlas
        .requests
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|r| r.method == "PUT")
        .cloned()
        .unwrap();
    assert_eq!(put.path, format!("/api/v1/me/gateways/{GW_ID}/state"));
    assert_eq!(
        body(&put),
        json!({"state": "maintenance", "note": "PA replacement", "until": "2026-12-12T18:00:00Z"})
    );
    assert_eq!(
        d.ok("state.clear", json!({"node": "n0call-10"}))["declared"],
        Value::Null
    );
    assert_eq!(
        d.ok("state.get", json!({"node": 0}))["declared"],
        Value::Null
    );
    assert!(err("state.set", json!({"state": "gone"})).contains("maintenance"));
    assert!(err("state.get", json!({"node": "N0CALL-99"})).contains("no node"));
    assert!(err("bogus", Value::Null).contains("unknown method"));

    // The key never appears in any answer, whatever is asked.
    let secret = KEY.trim_start_matches("ormk_");
    for m in ipc::METHODS {
        let line = d.raw(m, json!({"n": 1000, "node": 0, "state": "offline"}));
        assert!(!line.contains(secret), "{m} leaked the key: {line}");
    }
    std::fs::remove_dir_all(&d.dir).unwrap();
}

// ------------------------------------------------------------------ declared state (final contract)

fn state_beacon(atlas: &MockAtlas) -> Beacon {
    let toml = format!(
        "[atlas]\nurl = \"{}\"\n[[node]]\ncallsign = \"N0CALL-10\"\nid = \"{GW_ID}\"\n",
        atlas.url
    );
    Beacon::new(
        Config::parse(&toml).unwrap(),
        Client::new(&atlas.url, KEY.into()),
        vec![GW_ID.into()],
    )
}

fn state_puts(atlas: &MockAtlas) -> Vec<mock::Req> {
    atlas
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path.ends_with("/state"))
        .cloned()
        .collect()
}

#[test]
fn declared_state_requests_follow_the_contract() {
    let atlas = MockAtlas::start(&mock::gateways_json());
    let mut b = state_beacon(&atlas);
    let r = b
        .call(
            "state.set",
            &json!({"state": "maintenance", "note": "PA replacement", "until": "6h"}),
        )
        .unwrap();
    assert_eq!(r["declared"]["state"], "maintenance");
    let put = &state_puts(&atlas)[0];
    assert_eq!(
        (put.method.as_str(), put.auth.clone()),
        ("PUT", format!("Bearer {KEY}"))
    );
    let sent = body(put);
    let until = sent["until"].as_str().unwrap();
    assert!(
        until.ends_with('Z') && until.len() == 20,
        "full UTC timestamp: {until}"
    );
    assert_eq!(
        sent.as_object().unwrap().len(),
        3,
        "no unknown fields: {sent}"
    );
    // Omitted note and until stay omitted (Atlas defaults to 72 h).
    b.call("state.set", &json!({"state": "offline"})).unwrap();
    assert_eq!(body(&state_puts(&atlas)[1]), json!({"state": "offline"}));
    // Clear is a DELETE, idempotent.
    for _ in 0..2 {
        assert_eq!(
            b.call("state.clear", &json!({})).unwrap()["declared"].clone(),
            Value::Null
        );
    }
    assert_eq!(state_puts(&atlas)[3].method, "DELETE");
    // Read: from GET /me/gateways.
    let g = b.call("state.get", &Value::Null).unwrap();
    assert_eq!(
        (
            g["status"].clone(),
            g["source"].clone(),
            g["declared"].clone()
        ),
        (json!("online"), json!("openrms"), Value::Null)
    );
}

#[test]
fn declared_state_is_checked_locally_before_sending() {
    let atlas = MockAtlas::start(&mock::gateways_json());
    let mut b = state_beacon(&atlas);
    let long = "x".repeat(201);
    for (params, want) in [
        (json!({"state": "down"}), "maintenance or offline"),
        (
            json!({"state": "offline", "note": "two\nlines"}),
            "one line",
        ),
        (json!({"state": "offline", "note": long}), "200"),
        (json!({"state": "offline", "until": "2020-01-01"}), "past"),
        (json!({"state": "offline", "until": "31d"}), "30 days"),
        (json!({"state": "offline", "until": "next week"}), "--until"),
    ] {
        let e = b.call("state.set", &params).unwrap_err();
        assert!(e.contains(want), "{params}: {e}");
    }
    assert!(
        state_puts(&atlas).is_empty(),
        "nothing invalid reaches Atlas"
    );
    assert!(
        b.call(
            "state.set",
            &json!({"state": "offline", "note": "x".repeat(200)})
        )
        .is_ok()
    );
}

#[test]
fn declared_state_errors_are_explained() {
    let atlas = MockAtlas::start(&mock::gateways_json());
    let mut b = state_beacon(&atlas);
    let err = |status: u16, error: &str, retry: Option<&str>| mock::Reply {
        status,
        headers: retry
            .map(|r| vec![("Retry-After".to_string(), r.to_string())])
            .unwrap_or_default(),
        body: format!(r#"{{"error":"{error}"}}"#),
    };
    for (reply, want) in [
        (err(403, "insufficient_scope", None), "gateways:write"),
        (err(404, "not_found", None), "not one of yours"),
        (err(429, "rate_limited", Some("120")), "try again in 120 s"),
        (err(400, "until_too_far", None), "until_too_far"),
    ] {
        atlas.state_replies.lock().unwrap().push_back(reply);
        let e = b
            .call("state.set", &json!({"state": "offline"}))
            .unwrap_err();
        assert!(e.contains(want), "{e}");
    }
    atlas
        .state_replies
        .lock()
        .unwrap()
        .push_back(err(403, "insufficient_scope", None));
    assert!(
        b.call("state.clear", &json!({}))
            .unwrap_err()
            .contains("login")
    );
}

#[test]
fn declared_state_active_warning_is_shown() {
    let atlas = MockAtlas::start("{}");
    atlas.beat_replies.lock().unwrap().push_back(Reply {
        status: 200,
        headers: vec![],
        body: r#"{"ok":true,"at":"x","warnings":["declared_state_active"]}"#.into(),
    });
    let mut b = state_beacon(&atlas);
    let t0 = Instant::now();
    b.tick(t0);
    let snap = b.snapshot.lock().unwrap().clone();
    assert_eq!(snap["nodes"][0]["declaredActive"], true);
    assert!(
        log_tail(1000)
            .iter()
            .any(|l| l.contains("still marked down"))
    );
    b.tick(t0 + s(120));
    assert_eq!(
        b.snapshot.lock().unwrap()["nodes"][0]["declaredActive"],
        false
    );
}

#[test]
fn set_and_clear_update_status_at_once() {
    let atlas = MockAtlas::start("{}");
    atlas.beat_replies.lock().unwrap().push_back(Reply {
        status: 200,
        headers: vec![],
        body: r#"{"ok":true,"at":"x","warnings":["declared_state_active"]}"#.into(),
    });
    let mut b = state_beacon(&atlas);
    let active = |b: &Beacon| b.snapshot.lock().unwrap()["nodes"][0]["declaredActive"].clone();
    b.tick(Instant::now());
    assert_eq!(active(&b), true);
    b.call("state.clear", &json!({})).unwrap();
    assert_eq!(active(&b), false, "cleared without waiting for a heartbeat");
    b.call("state.set", &json!({"state": "offline"})).unwrap();
    assert_eq!(active(&b), true, "set without waiting for a heartbeat");
    atlas
        .state_replies
        .lock()
        .unwrap()
        .push_back(mock::reply(429, r#"{"error":"rate_limited"}"#));
    assert!(b.call("state.clear", &json!({})).is_err());
    assert_eq!(active(&b), true, "a failed clear changes nothing");
}

/// The TUI's declare form against a real control socket, a real main loop and the mock Atlas:
/// keys in, the PUT/DELETE out, and the answer on screen (with no key anywhere on it).
#[cfg(all(unix, feature = "tui"))]
#[test]
fn tui_declare_form_end_to_end() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent};
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    let d = Daemon::start("tui_declare", &atlas, &rig);
    let sock = d.sock.clone();
    let mut req = move |m: &str, p: Value| {
        ipc::request_on(
            std::os::unix::net::UnixStream::connect(&sock).unwrap(),
            m,
            p,
        )
    };
    let now = unix_now();
    let mut app = tui::App::new();
    // Until the main loop's first tick the snapshot is empty; the TUI's 2 s refresh covers that.
    for _ in 0..100 {
        app.refresh(&mut req, now, false);
        if !app.atlas.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(app.down.is_none(), "{:?}", app.down);
    assert!(matches!(&app.atlas[0].1, Ok(g) if g["status"] == "online"));
    let mut press = |app: &mut tui::App, code: KeyCode| {
        app.on_key(KeyEvent::from(code), &mut req, now);
    };
    press(&mut app, KeyCode::Char('4'));
    press(&mut app, KeyCode::Right); // offline
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    for c in "mast down".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    for c in "3d".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Char('s'));
    let msg = app.msg.clone().unwrap();
    assert!(msg.0, "{msg:?}");
    assert!(msg.1.contains("offline until"), "{msg:?}");
    let put = {
        let reqs = atlas.requests.lock().unwrap();
        let r = reqs.iter().rfind(|r| r.method == "PUT").expect("a PUT");
        assert_eq!(r.path, format!("/api/v1/me/gateways/{GW_ID}/state"));
        serde_json::from_str::<Value>(&r.body).unwrap()
    };
    assert_eq!(
        put,
        json!({"state": "offline", "note": "mast down", "until": utc(now + 3 * 86400)})
    );
    assert_eq!(
        d.ok("status", Value::Null)["nodes"][0]["declaredActive"],
        true
    );

    let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    t.draw(|f| app.draw(f)).unwrap();
    let screen: String = t
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(screen.contains("offline until"), "{screen}");
    assert!(!screen.contains(KEY));

    press(&mut app, KeyCode::Char('c'));
    assert!(app.msg.clone().unwrap().1.contains("on the air"));
    assert!(
        atlas
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.method == "DELETE")
    );
    assert_eq!(
        d.ok("status", Value::Null)["nodes"][0]["declaredActive"],
        false
    );
}

// ------------------------------------------------------------------ channels and Atlas sync

fn atlas_channels(atlas: &MockAtlas, i: usize) -> Vec<Value> {
    atlas.gateways.lock().unwrap()["gateways"][i]["channels"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn channel_puts(atlas: &MockAtlas) -> Vec<mock::Req> {
    atlas
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path.ends_with("/channels"))
        .cloned()
        .collect()
}

#[cfg(unix)]
#[test]
fn channels_edit_pull_and_push_over_the_socket() {
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    let d = Daemon::start("chan", &atlas, &rig);
    let file =
        || Config::parse(&std::fs::read_to_string(d.dir.join("beacon.toml")).unwrap()).unwrap();
    let base = serde_json::to_value(&file().node[0].channel).unwrap();
    let ardop = json!({"modem": "ardop", "variant": "500", "frequency_hz": 3_585_000, "host": "127.0.0.1:8515"});
    let mut list = base.as_array().unwrap().clone();
    list.push(ardop.clone());
    let r = d.ok("channels.set", json!({"channels": list, "base": base}));
    assert!(r["reload"]["reloaded"].is_string(), "{r}");
    assert_eq!(file().node[0].channel.len(), 2);
    // A stale base, a bad row: refused, nothing written.
    let refuse = |m: &str, p: Value| {
        let line = d.raw(m, p);
        assert!(line.contains("\"ok\":false"), "{line}");
        line
    };
    assert!(
        refuse("channels.set", json!({"channels": [], "base": base})).contains("changed since")
    );
    assert!(refuse("channels.set", json!({"channels": [{"modem": "vara-hf", "frequency_hz": 7_000_000, "service_code": "XARA"}]})).contains("names the modem"));
    assert_eq!(file().node[0].channel.len(), 2);

    // Pull: preview changes nothing; apply adds Atlas's row and keeps ours.
    let p = d.ok("channels.pull", json!({}));
    assert_eq!(p["changed"], true);
    let diff: Vec<&str> = p["diff"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect();
    assert!(
        diff.contains(&"= 7.101500 MHz vara-hf (PUBLIC)"),
        "{diff:?}"
    );
    assert!(
        diff.contains(&"+ 14.105000 MHz vara-hf 2300 (EMCOMM)  (from Atlas)"),
        "{diff:?}"
    );
    assert!(
        diff.contains(&"local 3.585000 MHz ardop 500 (PUBLIC)  (not on Atlas; kept)"),
        "{diff:?}"
    );
    assert_eq!(file().node[0].channel.len(), 2);
    d.ok("channels.pull", json!({"apply": true}));
    let after = file().node[0].channel.clone();
    assert_eq!(after.len(), 3);
    assert_eq!(
        after[1].host.as_deref(),
        Some("127.0.0.1:8515"),
        "local row kept whole"
    );
    assert_eq!(d.ok("channels.pull", json!({}))["changed"], false);

    // Push: Atlas gets our local row; its own rows come back whole; nothing removed.
    let pre = d.ok("channels.push", json!({}));
    assert_eq!(pre["changed"], true, "{pre}");
    assert!(channel_puts(&atlas).is_empty(), "a preview sends nothing");
    // Atlas changed after the preview: refused.
    atlas.gateways.lock().unwrap()["gateways"][0]["channels"][0]["serviceCode"] = json!("EMCOMM");
    assert!(
        refuse("channels.push", json!({"apply": true, "diff": pre["diff"]}))
            .contains("changed since")
    );
    atlas.gateways.lock().unwrap()["gateways"][0]["channels"][0]["serviceCode"] = json!("PUBLIC");
    let r = d.ok("channels.push", json!({"apply": true, "diff": pre["diff"]}));
    assert_eq!(r["result"]["added"], 1, "{r}");
    assert_eq!(r["result"]["removed"], 0);
    let put = channel_puts(&atlas).pop().unwrap();
    assert_eq!(put.method, "PUT");
    assert!(
        !put.body.contains("host") && !put.body.contains("8515"),
        "host never leaves: {}",
        put.body
    );
    let now = atlas_channels(&atlas, 0);
    assert_eq!(now.len(), 3);
    assert_eq!(now[0]["id"], "c1", "ids kept");
    assert_eq!(now[0]["notes"], "set on the website", "fields kept");
    // Round trip: nothing more to send, and nothing is sent.
    let again = d.ok("channels.push", json!({"apply": true}));
    assert_eq!(again["changed"], false, "{again}");
    assert_eq!(channel_puts(&atlas).len(), 1);
    std::fs::remove_dir_all(&d.dir).unwrap();
}

fn winlink_beacon(atlas: &MockAtlas, sync: &str) -> Beacon {
    let id = "11111111-2222-3333-4444-555555555555";
    let toml = format!(
        "[atlas]\nurl = \"{}\"\n[beacon]\nsync_channels = \"{sync}\"\n[[node]]\ncallsign = \"N0CALL-11\"\nid = \"{id}\"\n\
         [[node.channel]]\nmodem = \"vara-hf\"\nfrequency_hz = 7101500\n",
        atlas.url
    );
    Beacon::new(
        Config::parse(&toml).unwrap(),
        Client::new(&atlas.url, KEY.into()),
        vec![id.into()],
    )
}

#[test]
fn winlink_listings_are_pulled_never_pushed() {
    let atlas = MockAtlas::start(&mock::gateways_json());
    let mut b = winlink_beacon(&atlas, "off");
    let e = b
        .call("channels.push", &json!({"apply": true}))
        .unwrap_err();
    assert!(e.contains("claimed Winlink listing"), "{e}");
    assert!(channel_puts(&atlas).is_empty(), "refused before sending");
    // If Atlas says read-only only on the PUT (409), that is explained too.
    atlas.gateways.lock().unwrap()["gateways"][1]["channelsReadOnly"] = json!(false);
    let e = b
        .call("channels.push", &json!({"apply": true}))
        .unwrap_err();
    assert!(e.contains("Winlink listing"), "{e}");
    assert_eq!(channel_puts(&atlas).len(), 1);
    assert_eq!(atlas_channels(&atlas, 1).len(), 1, "unchanged");
    // sync push on it stops (and says why) without retrying.
    atlas.gateways.lock().unwrap()["gateways"][1]["channelsReadOnly"] = json!(true);
    let mut b = winlink_beacon(&atlas, "push");
    let t = Instant::now();
    b.tick(t);
    b.tick(t + s(7 * 3600));
    assert_eq!(channel_puts(&atlas).len(), 1, "no PUT");
    let st = b.status();
    assert!(
        st["nodes"][0]["syncStopped"]
            .as_str()
            .unwrap()
            .contains("Winlink"),
        "{st}"
    );
    // sync pull: Winlink's channels are used for matching.
    let mut b = winlink_beacon(&atlas, "pull");
    b.tick(t);
    let ch = &b.status()["nodes"][0]["channels"];
    assert_eq!(ch[0]["frequencyHz"], 3_585_000);
    assert_eq!(ch[0]["origin"], "atlas");
    assert_eq!(ch[1]["origin"], "local");
    assert_eq!(b.status()["nodes"][0]["channelsReadOnly"], true);
}

#[test]
fn sync_pull_feeds_matching_and_survives_a_failed_fetch() {
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(14_106_000),
    );
    let local = "[[node.channel]]\nmodem = \"vara-hf\"\nfrequency_hz = 7101500\nhost = \"127.0.0.1:8300\"\n\
                 [[node.channel]]\nmodem = \"ardop\"\nfrequency_hz = 3585000\n";
    let mut b = beacon(&rig, &atlas, true, local);
    // Without sync the 14.106 MHz dial matches nothing.
    let t = Instant::now();
    b.tick(t);
    assert!(body(&atlas.beats()[0]).get("currentModem").is_none());
    b.cfg.beacon.sync_channels = crate::config::Sync::Pull;
    b.tick(t + s(200));
    let beat = body(atlas.beats().last().unwrap());
    assert_eq!(beat["currentModem"], "vara-hf", "{beat}");
    let st = b.status();
    let ch = st["nodes"][0]["channels"].as_array().unwrap().clone();
    let o: Vec<_> = ch
        .iter()
        .map(|c| {
            (
                c["frequencyHz"].as_u64().unwrap(),
                c["origin"].as_str().unwrap(),
                c["current"] == true,
            )
        })
        .collect();
    assert_eq!(
        o,
        [
            (7_101_500, "both", false),
            (14_105_000, "atlas", true),
            (3_585_000, "local", false)
        ]
    );
    assert_eq!(ch[0]["host"], "127.0.0.1:8300");
    let gets = |a: &MockAtlas| {
        a.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "GET")
            .count()
    };
    let n = gets(&atlas);
    b.tick(t + s(400));
    assert_eq!(gets(&atlas), n, "not again before sync_every_h");
    // Atlas answers garbage at the next sync: the last good list stays.
    *atlas.gateways.lock().unwrap() = json!(null);
    b.tick(t + s(7 * 3600));
    assert_eq!(gets(&atlas), n + 1);
    assert_eq!(
        b.status()["nodes"][0]["channels"].as_array().unwrap().len(),
        3
    );
    // Back to off: the config's list again.
    b.cfg.beacon.sync_channels = crate::config::Sync::Off;
    b.tick(t + s(7 * 3600 + 200));
    let o: Vec<_> = b.status()["nodes"][0]["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["origin"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(o, ["local", "local"]);
}

/// The bug seen against the live test listing: config rows without `variant`, Atlas rows with
/// one. Pull converges (a second pull changes nothing) and push never adds copies.
#[cfg(unix)]
#[test]
fn variantless_config_converges_with_atlas() {
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    atlas.gateways.lock().unwrap()["gateways"][0]["channels"][0]["variant"] = json!("2300");
    let d = Daemon::start("variantless", &atlas, &rig);
    let pre = d.ok("channels.push", json!({}));
    assert!(
        !pre["diff"].to_string().contains("\"+ "),
        "push would add a copy: {pre}"
    );
    let p = d.ok("channels.pull", json!({"apply": true}));
    assert!(
        p["diff"][0]
            .as_str()
            .unwrap()
            .contains("variant from Atlas"),
        "{p}"
    );
    let cfg = Config::parse(&std::fs::read_to_string(d.dir.join("beacon.toml")).unwrap()).unwrap();
    assert_eq!(cfg.node[0].channel.len(), 2, "{:?}", cfg.node[0].channel);
    assert_eq!(cfg.node[0].channel[0].variant.as_deref(), Some("2300"));
    assert_eq!(d.ok("channels.pull", json!({}))["changed"], false);
    assert_eq!(
        d.ok("channels.push", json!({"apply": true}))["changed"],
        false
    );
    assert!(channel_puts(&atlas).is_empty());
    std::fs::remove_dir_all(&d.dir).unwrap();
}
