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
        .env_remove("OPENRMS_BEACON_CONFIG")
        // Never the real runtime dir: each test's own socket next to its config.
        .env("OPENRMS_BEACON_SOCKET", cfg.with_file_name("ctl.sock"));
    if cfg!(windows) {
        // Windows' channel is loopback TCP; never the real %ProgramData% or %LOCALAPPDATA% file.
        c.env("OPENRMS_BEACON_CTL", cfg.with_file_name("ctl"));
    }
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
    assert!(String::from_utf8_lossy(&out.stdout).contains("chmod 600"));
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

/// Unix socket on Unix; loopback TCP + token on Windows.
#[test]
fn control_commands_against_a_running_beacon() {
    control_commands("ctl", false);
}

/// The Windows channel (loopback TCP + token), selected on Unix too by OPENRMS_BEACON_CTL.
#[cfg(unix)]
#[test]
fn control_commands_over_the_tcp_channel() {
    control_commands("ctl-tcp", true);
}

fn control_commands(name: &str, tcp: bool) {
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    let cfg = setup(name, &atlas, &rig, "");
    let beacon = |cfg: &PathBuf, cmd: &str| {
        let mut c = beacon(cfg, cmd);
        if tcp {
            c.env("OPENRMS_BEACON_CTL", cfg.with_file_name("ctl"));
        }
        c
    };
    // No daemon yet: a clear hint, exit code 3, and `status down` goes straight to Atlas.
    let out = beacon(&cfg, "status").output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("openrms-beacon run"));
    assert!(String::from_utf8_lossy(&out.stdout).contains("atlas: openrms listing online"));
    if cfg!(feature = "tui") {
        // Not a terminal (captured stdout): `tui` prints `status`, same hint and exit code.
        let tui = beacon(&cfg, "tui").output().unwrap();
        assert_eq!(tui.status.code(), Some(3));
        assert_eq!(tui.stdout, out.stdout);
    }
    // A bare date two days ahead (local) goes out as a full UTC timestamp.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 2 * 86400;
    let date = Command::new("date")
        .arg("-d")
        .arg(format!("@{secs}"))
        .arg("+%Y-%m-%d")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|d| d.len() == 10);
    let until = date.unwrap_or_else(|| "2d".into());
    let out = beacon(&cfg, "status")
        .args(["down", "--note", "PA", "--until", &until])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("maintenance"));
    let put = atlas
        .requests
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.method == "PUT")
        .cloned()
        .unwrap();
    let sent: serde_json::Value = serde_json::from_str(&put.body).unwrap();
    let u = sent["until"].as_str().unwrap();
    assert!(u.ends_with('Z') && u.len() == 20, "{until} sent as {u}");

    let log = cfg.with_file_name("run.log");
    let mut child = beacon(&cfg, "run")
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    while atlas.beats().is_empty() && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let run = |args: &[&str]| {
        let out = beacon(&cfg, args[0]).args(&args[1..]).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{args:?}: {text}");
        assert!(!text.contains("secret"), "key leaked: {text}");
        text
    };
    let status = run(&["status", "--json"]);
    let token = (tcp || cfg!(windows)).then(|| {
        assert!(!cfg.with_file_name("ctl.sock").exists());
        let ctl = std::fs::read_to_string(cfg.with_file_name("ctl")).unwrap();
        ctl.lines().nth(1).unwrap().to_string()
    });
    let v: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert_eq!(v["nodes"][0]["id"], mock::GW_ID);
    let human = run(&["status"]);
    assert!(
        human.contains("last heartbeat ok") && human.contains("atlas: openrms listing online"),
        "{human}"
    );
    if cfg!(feature = "tui") {
        assert!(run(&["tui"]).contains("last heartbeat ok"));
    }
    assert!(run(&["logs", "-n", "100"]).contains("heartbeat ok"));
    assert!(run(&["config", "get"]).contains("N0CALL-10"));
    assert!(run(&["config", "set", "beacon.report_busy", "true"]).contains("reloaded"));
    assert!(run(&["reload"]).contains("ok"));
    assert!(run(&["status", "offline"]).contains("offline"));
    assert!(run(&["status", "ok"]).contains("on the air"));
    let bad = beacon(&cfg, "config")
        .args(["set", "atlas.url", "https://evil.example"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    child.kill().unwrap();
    let _ = child.wait();
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(logged.contains("control channel"), "{logged}");
    if let Some(t) = token {
        assert_eq!(t.len(), 64);
        assert!(!logged.contains(&t), "token logged");
    }
    assert!(!logged.contains("secret"), "key logged");
    assert_eq!(
        atlas.beats().len(),
        1,
        "no extra heartbeats from control commands"
    );
}

// ------------------------------------------------------------------ service install (fake root only)

#[cfg(target_os = "linux")]
fn svc(root: &std::path::Path, args: &[&str]) -> (i32, String, String) {
    // The target's own paths; --root maps them under the fake root.
    let out = Command::new(env!("CARGO_BIN_EXE_openrms-beacon"))
        .args(args)
        .arg("--root")
        .arg(root)
        .env("HOME", "/home/sysop")
        .env("XDG_CONFIG_HOME", "/home/sysop/.config")
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("BEACON_TEST_KEY", "ormk_hdr.cli-secret-key.sig")
        .env_remove("ORMK_KEY")
        .env_remove("OPENRMS_BEACON_CONFIG")
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[cfg(target_os = "linux")]
fn fake_root(name: &str) -> PathBuf {
    let r = std::env::temp_dir().join(format!("beacon-cli-svc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&r);
    std::fs::create_dir_all(r.join("etc")).unwrap();
    r
}

#[cfg(target_os = "linux")]
#[test]
fn service_install_is_headless_idempotent_and_never_shows_the_key() {
    let r = fake_root("sys");
    let install = [
        "service",
        "install",
        "--yes",
        "--callsign",
        "N0CALL-10",
        "--key-from-env",
        "BEACON_TEST_KEY",
        "--json",
    ];
    let mut all = String::new();
    // Dry run: exact actions, nothing written.
    let (code, out, err) = svc(
        &r,
        &[
            "service",
            "install",
            "--dry-run",
            "--callsign",
            "N0CALL-10",
            "--key-from-env",
            "BEACON_TEST_KEY",
        ],
    );
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        out.contains(
            "would   write /var/lib/openrms-beacon/key (600 openrms-beacon) [the key; not shown]"
        ),
        "{out}"
    );
    assert!(out.contains("run useradd --system"), "{out}");
    assert_eq!(std::fs::read_dir(&r).unwrap().count(), 1);
    all += &(out + &err);
    // Install, as JSON.
    let (code, out, err) = svc(&r, &install);
    assert_eq!(code, 0, "{out}{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (v["ok"].clone(), v["changed"].clone(), v["key"].clone()),
        (true.into(), true.into(), "present".into())
    );
    assert!(
        v["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["action"] == "run" && s["skipped"].is_string())
    );
    all += &(out + &err);
    // Re-run: nothing changes.
    let (code, out, err) = svc(&r, &install);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["changed"], false, "{out}");
    all += &(out + &err);
    // Uninstall needs --yes; then purges.
    assert_eq!(svc(&r, &["service", "uninstall", "--purge"]).0, 2);
    let (code, out, err) = svc(&r, &["service", "uninstall", "--yes", "--purge"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!r.join("etc/openrms-beacon").exists() && !r.join("var/lib/openrms-beacon").exists());
    all += &(out + &err);
    assert!(!all.contains("cli-secret-key"), "key leaked: {all}");
    std::fs::remove_dir_all(&r).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn service_install_refuses_without_yes_or_required_flags() {
    let r = fake_root("refuse");
    let (code, out, _) = svc(&r, &["service", "install", "--callsign", "N0CALL-10"]);
    assert_eq!(code, 2, "no --yes: refused, never a prompt: {out}");
    let (code, out, _) = svc(&r, &["service", "install", "--yes", "--json"]);
    assert_eq!(code, 2);
    assert!(out.contains("--callsign"), "{out}");
    let (code, _, _) = svc(
        &r,
        &[
            "service",
            "install",
            "--yes",
            "--callsign",
            "X",
            "--key-from-env",
            "NOT_SET_ANYWHERE",
        ],
    );
    assert_eq!(code, 2);
    assert_eq!(
        std::fs::read_dir(&r).unwrap().count(),
        1,
        "refusals write nothing"
    );
    std::fs::remove_dir_all(&r).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn service_install_user_mode() {
    let r = fake_root("user");
    let (code, out, err) = svc(
        &r,
        &[
            "service",
            "install",
            "--yes",
            "--user",
            "--callsign",
            "N0CALL-10",
            "--key-from-env",
            "BEACON_TEST_KEY",
        ],
    );
    assert_eq!(code, 0, "{out}{err}");
    let conf = r.join("home/sysop/.config");
    let unit = std::fs::read_to_string(conf.join("systemd/user/openrms-beacon.service")).unwrap();
    assert!(
        unit.contains("WantedBy=default.target")
            && unit.contains("/home/sysop/.config/openrms-beacon/beacon.toml run"),
        "{unit}"
    );
    assert!(!unit.contains("User="));
    let key = conf.join("openrms-beacon/key");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(out.contains("systemctl --user"), "{out}");
    assert!(
        !r.join("etc/polkit-1").exists() && !r.join("usr").exists(),
        "no system files in user mode"
    );
    assert!(!out.contains("cli-secret-key") && !err.contains("cli-secret-key"));
    std::fs::remove_dir_all(&r).unwrap();
}

/// Without --root and without root privileges the system install refuses before doing anything.
#[cfg(target_os = "linux")]
#[test]
fn real_system_install_needs_root() {
    let uid = Command::new("id").arg("-u").output().unwrap();
    if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
        return; // never risk a real install when the tests run as root
    }
    let out = Command::new(env!("CARGO_BIN_EXE_openrms-beacon"))
        .args([
            "service",
            "install",
            "--yes",
            "--callsign",
            "N0CALL-10",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stdout).contains("needs root"));
}

// ------------------------------------------------------------------ install.sh against a local fake release

#[cfg(target_os = "linux")]
fn have(tool: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {tool}"))
        .output()
        .is_ok_and(|o| o.status.success())
}

#[cfg(target_os = "linux")]
fn install_sh(args: &[&str], root: &std::path::Path) -> std::process::Output {
    Command::new("sh")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh"))
        .args(args)
        .env("BEACON_TEST_KEY", "ormk_hdr.sh-secret-key.sig")
        .env("HOME", root.join("home"))
        .env_remove("ORMK_KEY")
        .output()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn install_sh_verifies_the_checksum_then_installs() {
    if !(have("curl") && have("tar") && (have("sha256sum") || have("shasum"))) {
        return; // the script's own tools are missing here
    }
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        _ => return,
    };
    let base = fake_root("sh");
    // A release laid out as release.yml makes it: v<ver>/<asset>.tar.gz + v<ver>/sha256sums.txt.
    let (ver, name) = ("9.9.9", format!("openrms-beacon-9.9.9-linux-{arch}"));
    let rel = base.join("rel/v9.9.9");
    std::fs::create_dir_all(rel.join(&name)).unwrap();
    std::fs::copy(
        env!("CARGO_BIN_EXE_openrms-beacon"),
        rel.join(&name).join("openrms-beacon"),
    )
    .unwrap();
    let tar = Command::new("tar")
        .current_dir(&rel)
        .args(["czf", &format!("{name}.tar.gz"), &name])
        .status()
        .unwrap();
    assert!(tar.success());
    std::fs::remove_dir_all(rel.join(&name)).unwrap();
    let sums = Command::new("sh")
        .current_dir(&rel)
        .arg("-c")
        .arg("sha256sum *.tar.gz > sha256sums.txt")
        .status()
        .unwrap();
    assert!(sums.success());

    let fake = base.join("root");
    std::fs::create_dir_all(fake.join("etc")).unwrap();
    let bin = base.join("bin");
    let url = format!("file://{}", base.join("rel").display());
    let args = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = ["--version", ver, "--base-url", &url, "--bin-dir"]
            .map(String::from)
            .to_vec();
        v.push(bin.display().to_string());
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let pass = [
        "--root",
        fake.to_str().unwrap(),
        "--callsign",
        "N0CALL-10",
        "--key-from-env",
        "BEACON_TEST_KEY",
        "--json",
    ];
    let a = args(&pass);
    let out = install_sh(&a.iter().map(String::as_str).collect::<Vec<_>>(), &base);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "{stdout}{stderr}");
    assert!(stdout.contains("checksum ok"), "{stdout}");
    assert!(bin.join("openrms-beacon").exists());
    assert!(
        fake.join("etc/openrms-beacon/beacon.toml").exists(),
        "service install ran with the passed flags"
    );
    assert!(!stdout.contains("sh-secret-key") && !stderr.contains("sh-secret-key"));

    // No --version: releases/latest 404s while there are only pre-releases (here: no such
    // file), so the newest release of any kind ("releases?per_page=1") is used.
    let api = base.join("api");
    std::fs::create_dir_all(&api).unwrap();
    std::fs::write(
        api.join("releases"),
        format!("[\n  {{\n    \"tag_name\": \"v{ver}\",\n    \"prerelease\": true\n  }}\n]\n"),
    )
    .unwrap();
    let latest = |api_url: String| {
        Command::new("sh")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh"))
            .args([
                "--base-url",
                &url,
                "--bin-dir",
                bin.to_str().unwrap(),
                "--no-service",
            ])
            .env("OPENRMS_BEACON_API", api_url)
            .output()
            .unwrap()
    };
    let out = latest(format!("file://{}", api.display()));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains(&format!("downloading openrms-beacon-{ver}-linux")),
        "{text}"
    );
    let out = latest(format!("file://{}", base.join("no-api").display()));
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("couldn't look up the latest release"));

    // A tampered archive: refused, the installed binary untouched, nothing new installed.
    std::fs::remove_file(bin.join("openrms-beacon")).unwrap();
    let asset = rel.join(format!("{name}.tar.gz"));
    let mut bytes = std::fs::read(&asset).unwrap();
    let n = bytes.len();
    bytes[n / 2] ^= 0xff;
    std::fs::write(&asset, bytes).unwrap();
    let a = args(&["--no-service"]);
    let out = install_sh(&a.iter().map(String::as_str).collect::<Vec<_>>(), &base);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !bin.join("openrms-beacon").exists(),
        "nothing installed from a bad download"
    );

    // Offline: --from-file, no download at all.
    let out = install_sh(
        &[
            "--from-file",
            env!("CARGO_BIN_EXE_openrms-beacon"),
            "--bin-dir",
            bin.to_str().unwrap(),
            "--no-service",
        ],
        &base,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(bin.join("openrms-beacon").exists());
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn channels_without_a_running_beacon() {
    let (atlas, rig) = (
        MockAtlas::start(&mock::gateways_json()),
        FakeRig::start(7_101_500),
    );
    let cfg = setup("channels", &atlas, &rig, "");
    let run = |args: &[&str]| {
        let out = beacon(&cfg, "channels").args(args).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    };
    let (ok, out) = run(&[
        "add",
        "--modem",
        "vara-fm",
        "--variant",
        "narrow",
        "--frequency",
        "145.05",
    ]);
    assert!(ok, "{out}");
    let (ok, out) = run(&[
        "add",
        "--modem",
        "vara-hf",
        "--frequency",
        "14.1",
        "--service-code",
        "mercury",
    ]);
    assert!(!ok && out.contains("the mercury modem"), "{out}");
    let (_, out) = run(&["list"]);
    assert!(
        out.contains("  2  145.050000 MHz vara-fm NARROW (PUBLIC)"),
        "{out}"
    );
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(text.contains("variant = \"NARROW\""), "{text}");
    // Pull with the key, no beacon: a diff only, nothing written, no PUT.
    let (ok, out) = run(&["pull"]);
    assert!(
        ok && out.contains("+ 14.105000 MHz vara-hf 2300 (EMCOMM)") && out.contains("--yes"),
        "{out}"
    );
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), text);
    let (ok, out) = run(&["push"]);
    assert!(
        ok && out.contains("+ 145.050000 MHz vara-fm NARROW"),
        "{out}"
    );
    assert!(
        atlas
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.method == "GET")
    );
    let (ok, out) = run(&["add", "--modem", "ardop", "--frequency", "7.05"]);
    assert!(
        ok && out.contains("variant 2000 (Atlas's default for ardop"),
        "{out}"
    );
    let (ok, out) = run(&["remove", "9"]);
    assert!(!ok && out.contains("no channel 9"), "{out}");
    let (ok, out) = run(&["remove", "2"]);
    assert!(ok, "{out}");
    std::fs::remove_dir_all(cfg.parent().unwrap()).unwrap();
}
