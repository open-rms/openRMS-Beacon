//! The real binary against a fake rigctld and a mock Atlas on localhost.

mod mock;

use mock::{FakeRig, MockAtlas};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const KEY: &str = "ormk_header.payload-secret.sig";

fn setup(name: &str, atlas: &MockAtlas, rig: &FakeRig, extra: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("beacon-cli-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("beacon.toml");
    std::fs::write(
        &cfg,
        format!(
            "[atlas]\nurl = \"{}\"\n[rig]\nrigctld = \"{}\"\npoll_s = 1\n{extra}\n[[node]]\ncallsign = \"N0CALL-10\"\n\
             [[node.channel]]\nmodem = \"vara-hf\"\nfrequency_hz = 7101500\n",
            atlas.url, rig.addr
        ),
    )
    .unwrap();
    std::fs::write(dir.join("key"), format!("{KEY}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    cfg
}

fn beacon(cfg: &PathBuf, cmd: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_openrms-beacon"));
    c.arg("--config")
        .arg(cfg)
        .arg(cmd)
        .env_remove("ORMK_KEY")
        .env_remove("OPENRMS_BEACON_CONFIG");
    c
}

#[test]
fn check_sends_no_heartbeat() {
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    let cfg = setup("check", &atlas, &rig, "");
    let out = beacon(&cfg, "check").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains(mock::GW_ID), "{stdout}");
    let reqs = atlas.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(
        (reqs[0].method.as_str(), reqs[0].path.as_str()),
        ("GET", "/api/v1/me/gateways")
    );
    assert_eq!(reqs[0].auth, format!("Bearer {KEY}"));
    assert!(!stdout.contains("secret") && !String::from_utf8_lossy(&out.stderr).contains("secret"));
}

#[test]
fn check_fails_on_unknown_callsign() {
    let (atlas, rig) = (
        MockAtlas::start(r#"{"gateways":[]}"#),
        FakeRig::start(7_101_500),
    );
    let cfg = setup("nocall", &atlas, &rig, "");
    let out = beacon(&cfg, "check").output().unwrap();
    assert!(!out.status.success());
    assert!(atlas.beats().is_empty());
}

#[cfg(unix)]
#[test]
fn refuses_a_world_readable_key() {
    use std::os::unix::fs::PermissionsExt;
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    let cfg = setup("perm", &atlas, &rig, "");
    std::fs::set_permissions(
        cfg.with_file_name("key"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let out = beacon(&cfg, "check").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("chmod 600"));
    assert!(atlas.requests.lock().unwrap().is_empty());
}

#[test]
fn run_looks_up_the_id_and_beats_without_leaking_the_key() {
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    let cfg = setup("run", &atlas, &rig, "[beacon]\nreport_frequency = true\n");
    let mut child = beacon(&cfg, "run").stderr(Stdio::piped()).spawn().unwrap();
    let t0 = Instant::now();
    while atlas.beats().is_empty() && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(1500)); // a few more polls; no second beat expected
    child.kill().unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let beats = atlas.beats();
    assert_eq!(beats.len(), 1, "{stderr}");
    assert_eq!(
        beats[0].path,
        format!("/api/v1/gateways/{}/heartbeat", mock::GW_ID)
    );
    let body: serde_json::Value = serde_json::from_str(&beats[0].body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"currentFrequencyHz": 7_101_500, "currentModem": "vara-hf",
                           "software": concat!("openrms-beacon ", env!("CARGO_PKG_VERSION"))})
    );
    assert!(stderr.contains("heartbeat ok"), "{stderr}");
    assert!(!stderr.contains("secret"), "key leaked: {stderr}");
    assert!(
        String::from_utf8_lossy(&rig.received.lock().unwrap())
            .split_inclusive('\n')
            .all(|l| l == "+f\n")
    );
}

#[test]
fn login_saves_a_private_key_and_prints_no_secrets() {
    let (acc, atlas, rig) = (
        mock::MockAccounts::start(1),
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    acc.token_replies
        .lock()
        .unwrap()
        .push_back(mock::MockAccounts::error(400, "authorization_pending"));
    let dir = std::env::temp_dir().join(format!("beacon-cli-login-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("beacon.toml");
    std::fs::write(
        &cfg,
        format!(
            "[atlas]\nurl = \"{}\"\nissuer = \"{}\"\n[rig]\nrigctld = \"{}\"\n[[node]]\ncallsign = \"N0CALL-10\"\n",
            atlas.url, acc.url, rig.addr
        ),
    )
    .unwrap();
    let out = beacon(&cfg, "login").output().unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "{stdout}{stderr}");
    assert!(
        stdout.contains(mock::USER_CODE) && stdout.contains("/device"),
        "{stdout}"
    );
    let all = format!("{stdout}{stderr}");
    let key_body = acc.minted.trim_start_matches("ormk_");
    for secret in [mock::DEVICE_CODE, mock::ACCESS_TOKEN, key_body] {
        assert!(!all.contains(secret), "leaked {secret}: {all}");
    }
    let key = dir.join("key");
    assert_eq!(std::fs::read_to_string(&key).unwrap().trim(), acc.minted);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let reqs = acc.requests.lock().unwrap().clone();
    let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/.well-known/openid-configuration",
            "/api/auth/device/code",
            "/api/auth/oauth2/token",
            "/api/auth/oauth2/token",
            "/api/v1/keys"
        ]
    );
    assert!(
        reqs[4].body.contains(&format!("\"aud\":\"{}\"", atlas.url)),
        "{}",
        reqs[4].body
    );
    // Then `check` uses the new key with the (mock) Atlas.
    let out = beacon(&cfg, "check").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        atlas.requests.lock().unwrap()[0].auth,
        format!("Bearer {}", acc.minted)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
