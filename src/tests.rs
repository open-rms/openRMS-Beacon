//! The beacon loop against a fake rigctld and a mock Atlas on localhost, with a synthetic clock.

use super::*;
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
    Beacon::new(cfg, client, GW_ID.into())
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
        json!({"currentModem": "vara-hf", "software": "openrms-beacon 0.1.0"})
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
        json!({"software": "openrms-beacon 0.1.0"})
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
        json!({"currentFrequencyHz": 10_145_000, "currentModem": "ardop", "software": "openrms-beacon 0.1.0"})
    );
    // The rig moves: no beat inside 20 s, one at 20 s, then quiet until the periodic one.
    *rig.freq.lock().unwrap() = Some(7_102_000);
    b.tick(t0 + s(5));
    b.tick(t0 + s(15));
    assert_eq!(atlas.beats().len(), 1);
    b.tick(t0 + s(20));
    assert_eq!(
        body(&atlas.beats()[1]),
        json!({"currentFrequencyHz": 7_102_000, "currentModem": "vara-hf", "software": "openrms-beacon 0.1.0"})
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
        let mut b = Beacon::new(cfg, Client::new(&atlas.url, KEY.into()), GW_ID.into());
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

fn temp_dir(name: &str) -> PathBuf {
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
        GW_ID.into(),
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
