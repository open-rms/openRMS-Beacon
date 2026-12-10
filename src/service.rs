//! `openrms-beacon service ...`: a headless, idempotent installer for remote deployment (ssh,
//! Ansible). Linux systemd only for now (system service, or `--user`). A planner turns the
//! options and what's on disk into a list of steps; one executor runs them, or only prints them
//! (`--dry-run`), as text or `--json`. `--root <dir>` puts every file under a fake root and runs
//! no command and no chown (tests). Never prompts; never prints the key.

use crate::config::{self, Config, KEY_PREFIX};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNIT: &str = "openrms-beacon.service";
pub const AUTOSTART: &str = "openrms-beacon-tray.desktop";

/// The XDG autostart entry that starts the tray at desktop login. `hidden`: a per-user entry
/// that turns a system-wide one off (the XDG autostart spec's override).
pub fn autostart_entry(bin: &Path, hidden: bool) -> String {
    // Desktop Entry Exec quoting: inside "...", escape " ` $ and \ with a backslash.
    let mut q = String::new();
    for c in bin.display().to_string().chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            q.push('\\');
        }
        q.push(c);
    }
    format!(
        "[Desktop Entry]\nType=Application\nName=openRMS Beacon tray\n\
         Comment=openRMS Beacon status in the system tray\nExec=\"{q}\" tray --autostart\n\
         Icon=network-wireless\nTerminal=false\nCategories=Network;HamRadio;\n\
         X-GNOME-Autostart-enabled={}\n{}",
        !hidden,
        if hidden { "Hidden=true\n" } else { "" }
    )
}

/// Installed, enabled at boot, running: the unit as systemd sees it (None: couldn't ask).
#[cfg(feature = "gui")]
pub fn unit_state(user: bool) -> (bool, Option<bool>, Option<bool>) {
    match Layout::new(user, None) {
        Ok(l) => (
            l.unit.exists(),
            probe(&l, "is-enabled"),
            probe(&l, "is-active"),
        ),
        Err(_) => (false, None, None),
    }
}

/// Whether this user installed the service as a user unit (`service install --user`).
#[cfg(feature = "gui")]
pub fn has_user_unit() -> bool {
    Layout::new(true, None).is_ok_and(|l| l.unit.exists())
}
const USER: &str = "openrms-beacon";
const SYSTEM_UNIT: &str = include_str!("../packaging/systemd/openrms-beacon.service");

/// Exit codes (docs/PLAN.md): done, failed, refused, installed but not running.
pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_REFUSED: i32 = 2;
pub const EXIT_NOT_RUNNING: i32 = 3;

#[derive(Debug, Default, Clone)]
pub struct Opts {
    pub yes: bool,
    pub user: bool,
    pub config: Option<PathBuf>,
    pub callsign: Option<String>,
    pub atlas_url: Option<String>,
    pub rigctld: Option<String>,
    pub key_file: Option<PathBuf>,
    pub key_from_env: Option<String>,
    pub no_start: bool,
    pub no_enable: bool,
    pub no_gui_autostart: bool,
    pub dry_run: bool,
    pub json: bool,
    pub root: Option<PathBuf>,
    pub purge: bool,
}

/// Where things go. Paths are the real ones; `at()` puts them under the fake root.
pub struct Layout {
    root: Option<PathBuf>,
    user: bool,
    pub bin: PathBuf,
    pub cfg_dir: PathBuf,
    pub cfg: PathBuf,
    pub state_dir: Option<PathBuf>,
    pub unit: PathBuf,
    pub polkit: Option<PathBuf>,
    /// XDG autostart entry for the tray (gui builds): every desktop user, or just you.
    pub autostart: PathBuf,
}

impl Layout {
    pub fn new(user: bool, root: Option<PathBuf>) -> Result<Layout, String> {
        if root
            .as_ref()
            .is_some_and(|r| !r.is_absolute() || r == Path::new("/"))
        {
            return Err("--root must be an absolute directory other than /".into());
        }
        if !user {
            return Ok(Layout {
                root,
                user,
                bin: "/usr/local/bin/openrms-beacon".into(),
                cfg_dir: "/etc/openrms-beacon".into(),
                cfg: "/etc/openrms-beacon/beacon.toml".into(),
                state_dir: Some("/var/lib/openrms-beacon".into()),
                unit: format!("/etc/systemd/system/{UNIT}").into(),
                polkit: Some("/etc/polkit-1/rules.d/50-openrms-beacon.rules".into()),
                autostart: format!("/etc/xdg/autostart/{AUTOSTART}").into(),
            });
        }
        let env = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let home = env("HOME").ok_or("--user needs HOME")?;
        let conf = env("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let bin = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .map_err(|e| format!("can't find this program's path: {e}"))?;
        Ok(Layout {
            root,
            user,
            bin,
            cfg_dir: conf.join("openrms-beacon"),
            cfg: conf.join("openrms-beacon").join(config::FILE_NAME),
            state_dir: None,
            unit: conf.join("systemd/user").join(UNIT),
            polkit: None,
            autostart: conf.join("autostart").join(AUTOSTART),
        })
    }

    pub fn at(&self, p: &Path) -> PathBuf {
        match &self.root {
            Some(r) => r.join(p.strip_prefix("/").unwrap_or(p)),
            None => p.to_path_buf(),
        }
    }

    fn real(&self) -> bool {
        self.root.is_none()
    }

    fn systemctl(&self, args: &[&str]) -> Vec<String> {
        let mut v = vec!["systemctl".to_string()];
        if self.user {
            v.push("--user".into());
        }
        v.extend(args.iter().map(|a| a.to_string()));
        v
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Owner {
    Root,
    Service,
    /// --user: whoever runs it; no chown.
    Me,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Mkdir {
        path: PathBuf,
        mode: u32,
        owner: Owner,
        /// Ours: mode and owner enforced. Not ours (polkit, systemd): only created if missing.
        strict: bool,
    },
    Write {
        path: PathBuf,
        mode: u32,
        owner: Owner,
        content: Vec<u8>,
        /// The key: shown as a path only, never its content.
        secret: bool,
    },
    Remove {
        path: PathBuf,
    },
    RemoveDir {
        path: PathBuf,
    },
    Run {
        argv: Vec<String>,
    },
}

/// What the plan found out, for the report.
#[derive(Debug, Default)]
pub struct Facts {
    pub key: &'static str,
    pub will_start: bool,
    pub notes: Vec<String>,
}

pub struct Refused(pub String);

fn read(p: &Path) -> Option<Vec<u8>> {
    std::fs::read(p).ok()
}

fn mode_of(p: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .ok()
        .map(|m| m.permissions().mode() & 0o7777)
}

/// uid and gid of `name` from `<root>/etc/passwd`.
fn lookup_user(l: &Layout, name: &str) -> Option<(u32, u32)> {
    let text = std::fs::read_to_string(l.at(Path::new("/etc/passwd"))).ok()?;
    text.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        (f.first() == Some(&name) && f.len() > 3)
            .then(|| Some((f[2].parse().ok()?, f[3].parse().ok()?)))?
    })
}

/// `systemctl is-enabled|is-active` on the real system; None under a fake root (unknown).
fn probe(l: &Layout, what: &str) -> Option<bool> {
    if !l.real() {
        return None;
    }
    let argv = l.systemctl(&[what, "--quiet", UNIT]);
    Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .ok()
        .map(|s| s.success())
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// A fresh config from the flags. Privacy opt-ins stay off.
fn new_config(
    callsign: &str,
    atlas: Option<&str>,
    rigctld: Option<&str>,
    key_file: &str,
) -> String {
    format!(
        "# openrms-beacon config, written by `openrms-beacon service install`.\n\
         # All privacy opt-ins (report_frequency, report_detected, ...) are off; see\n\
         # beacon.example.toml for every setting. Change values with `openrms-beacon config set`.\n\n\
         [atlas]\nurl = {}\nkey_file = {}\n\n[rig]\nrigctld = {}\n\n[[node]]\ncallsign = {}\n",
        toml_str(atlas.unwrap_or("https://atlas.openrms.dev")),
        toml_str(key_file),
        toml_str(rigctld.unwrap_or("127.0.0.1:4532")),
        toml_str(callsign.trim()),
    )
}

pub fn user_unit(bin: &Path, cfg: &Path) -> String {
    let q = |p: &Path| {
        let s = p.display().to_string();
        if s.contains(char::is_whitespace) {
            format!("\"{s}\"")
        } else {
            s
        }
    };
    format!(
        "# openrms-beacon as a systemd user service (written by `openrms-beacon service install --user`).\n\
         # Logs: journalctl --user -u openrms-beacon. To run while logged out: loginctl enable-linger\n\
         [Unit]\nDescription=openRMS Beacon (gateway heartbeats to openRMS Atlas)\n\
         Documentation=https://github.com/open-rms/openRMS-Beacon\n\
         Wants=network-online.target\nAfter=network-online.target\n\n\
         [Service]\nType=simple\nExecStart={} --config {} run\nRestart=on-failure\nRestartSec=60\n\
         NoNewPrivileges=yes\n\n[Install]\nWantedBy=default.target\n",
        q(bin),
        q(cfg)
    )
}

/// Members of the openrms-beacon group may start, stop and restart the service without a
/// password. (enable/disable can't be scoped to one unit in polkit, so they still need root.)
pub const POLKIT_RULE: &str = r#"// openrms-beacon: members of the openrms-beacon group may start, stop and restart the
// beacon service without a password. Written by `openrms-beacon service install`.
polkit.addRule(function(action, subject) {
    if (action.id == "org.freedesktop.systemd1.manage-units" &&
        action.lookup("unit") == "openrms-beacon.service" &&
        subject.isInGroup("openrms-beacon")) {
        var verb = action.lookup("verb");
        if (verb == "start" || verb == "stop" || verb == "restart") {
            return polkit.Result.YES;
        }
    }
});
"#;

/// The install plan. Reads the (fake) root, changes nothing.
pub fn plan_install(o: &Opts, l: &Layout) -> Result<(Vec<Step>, Facts), Refused> {
    let mut steps = Vec::new();
    let mut f = Facts::default();
    let svc = if l.user { Owner::Me } else { Owner::Service };
    if !l.user && lookup_user(l, USER).is_none() {
        steps.push(Step::Run {
            argv: [
                "useradd",
                "--system",
                "--user-group",
                "--home-dir",
                "/var/lib/openrms-beacon",
                "--no-create-home",
                "--shell",
                "/usr/sbin/nologin",
                USER,
            ]
            .map(String::from)
            .to_vec(),
        });
    }
    if !l.user {
        let me =
            std::env::current_exe().map_err(|e| Refused(format!("this program's path: {e}")))?;
        let bytes = read(&me).ok_or_else(|| Refused("can't read this program".into()))?;
        if read(&l.at(&l.bin)).as_deref() != Some(&bytes[..]) {
            steps.push(Step::Write {
                path: l.bin.clone(),
                mode: 0o755,
                owner: Owner::Root,
                content: bytes,
                secret: false,
            });
        }
    }
    steps.push(Step::Mkdir {
        path: l.cfg_dir.clone(),
        mode: 0o750,
        owner: svc,
        strict: true,
    });
    if let Some(d) = &l.state_dir {
        steps.push(Step::Mkdir {
            path: d.clone(),
            mode: 0o700,
            owner: svc,
            strict: true,
        });
    }

    // Config: --config F, else the existing one, else new from the flags; then the flags win.
    let default_key = match &l.state_dir {
        Some(d) => d.join("key").display().to_string(),
        None => "key".into(),
    };
    let existing = read(&l.at(&l.cfg)).map(|b| String::from_utf8_lossy(&b).into_owned());
    let base = match &o.config {
        Some(p) => Some(
            std::fs::read_to_string(p)
                .map_err(|e| Refused(format!("--config {}: {e}", p.display())))?,
        ),
        None => existing.clone(),
    };
    let text = match base {
        Some(t) => {
            let cur = Config::parse(&t).map_err(|e| Refused(format!("config: {e:#}")))?;
            let mut set = serde_json::Map::new();
            if let Some(c) = o
                .callsign
                .as_deref()
                .filter(|c| cur.node[0].callsign != c.trim())
            {
                set.insert("node.0.callsign".into(), json!(c.trim()));
                set.insert("node.0.id".into(), json!("")); // another gateway: look it up again
            }
            if let Some(u) = o.atlas_url.as_deref().filter(|u| cur.atlas.url != *u) {
                set.insert("atlas.url".into(), json!(u));
            }
            if let Some(r) = o.rigctld.as_deref().filter(|r| cur.rig.rigctld != *r) {
                set.insert("rig.rigctld".into(), json!(r));
            }
            if set.is_empty() {
                t
            } else {
                config::set_keys_as(&t, &set, false).map_err(|e| Refused(format!("{e:#}")))?
            }
        }
        None => {
            let c = o.callsign.as_deref().ok_or_else(|| {
                Refused("a new install needs --callsign (or --config <file>)".into())
            })?;
            new_config(
                c,
                o.atlas_url.as_deref(),
                o.rigctld.as_deref(),
                &default_key,
            )
        }
    };
    let cfg = Config::parse(&text).map_err(|e| Refused(format!("config: {e:#}")))?;
    let key_path = config::key_path(&l.cfg, &cfg.atlas.key_file);
    if !l.user
        && !(key_path.starts_with("/var/lib/openrms-beacon") || key_path.starts_with(&l.cfg_dir))
    {
        return Err(Refused(format!(
            "key_file {} is outside /var/lib/openrms-beacon and {}: the service could not renew it",
            key_path.display(),
            l.cfg_dir.display()
        )));
    }
    let cfg_changed = existing.as_deref() != Some(text.as_str());
    if cfg_changed {
        steps.push(Step::Write {
            path: l.cfg.clone(),
            mode: 0o640,
            owner: svc,
            content: text.into_bytes(),
            secret: false,
        });
    }

    // Key: from a file or an env var (never argv), else whatever is already there.
    let key = match (&o.key_file, &o.key_from_env) {
        (Some(_), Some(_)) => {
            return Err(Refused(
                "give --key-file or --key-from-env, not both".into(),
            ));
        }
        (Some(p), None) => Some(
            std::fs::read_to_string(p)
                .map_err(|e| Refused(format!("--key-file {}: {e}", p.display())))?,
        ),
        (None, Some(var)) => Some(
            std::env::var(var)
                .ok()
                .filter(|k| !k.trim().is_empty())
                .ok_or_else(|| Refused(format!("--key-from-env: {var} is not set")))?,
        ),
        (None, None) => None,
    };
    let mut key_changed = false;
    if let Some(k) = key {
        let k = config::check_key(&k).map_err(|e| Refused(format!("{e:#}")))?;
        let have = read(&l.at(&key_path)).map(|b| String::from_utf8_lossy(&b).trim().to_string());
        if have.as_deref() != Some(k.as_str()) || mode_of(&l.at(&key_path)) != Some(0o600) {
            key_changed = true;
            steps.push(Step::Write {
                path: key_path.clone(),
                mode: 0o600,
                owner: svc,
                content: format!("{k}\n").into_bytes(),
                secret: true,
            });
        }
        f.key = "present";
    } else {
        let have = read(&l.at(&key_path)).is_some_and(|b| {
            String::from_utf8_lossy(&b)
                .trim_start()
                .starts_with(KEY_PREFIX)
        });
        f.key = if have { "present" } else { "missing" };
        if !have {
            f.notes.push(format!(
                "no key yet: run `openrms-beacon --config {} login` as {}, or re-run with --key-file / --key-from-env",
                l.cfg.display(),
                if l.user { "yourself" } else { USER }
            ));
        }
    }

    let unit_text = if l.user {
        user_unit(&l.bin, &l.cfg)
    } else {
        SYSTEM_UNIT.to_string()
    };
    let unit_changed = read(&l.at(&l.unit)).as_deref() != Some(unit_text.as_bytes());
    if unit_changed {
        if let Some(d) = l.unit.parent().filter(|_| l.user) {
            steps.push(Step::Mkdir {
                path: d.to_path_buf(),
                mode: 0o755,
                owner: Owner::Me,
                strict: false,
            });
        }
        steps.push(Step::Write {
            path: l.unit.clone(),
            mode: 0o644,
            owner: if l.user { Owner::Me } else { Owner::Root },
            content: unit_text.into_bytes(),
            secret: false,
        });
    }
    if let Some(p) = l
        .polkit
        .as_ref()
        .filter(|p| read(&l.at(p)).as_deref() != Some(POLKIT_RULE.as_bytes()))
    {
        // polkit's own dir: create it if missing, never re-mode or re-own it.
        steps.push(Step::Mkdir {
            path: p.parent().unwrap().to_path_buf(),
            mode: 0o755,
            owner: Owner::Root,
            strict: false,
        });
        steps.push(Step::Write {
            path: p.clone(),
            mode: 0o644,
            owner: Owner::Root,
            content: POLKIT_RULE.as_bytes().to_vec(),
            secret: false,
        });
    }
    if unit_changed {
        steps.push(Step::Run {
            argv: l.systemctl(&["daemon-reload"]),
        });
    }
    if !o.no_enable && probe(l, "is-enabled") != Some(true) {
        steps.push(Step::Run {
            argv: l.systemctl(&["enable", UNIT]),
        });
    }
    // Only a gui build starts a tray; the headless build never writes the entry.
    let entry = autostart_entry(&l.bin, false);
    if !cfg!(feature = "gui") {
        if o.no_gui_autostart {
            f.notes
                .push("--no-gui-autostart: this build has no tray; nothing to do".into());
        }
    } else if o.no_gui_autostart {
        f.notes
            .push("--no-gui-autostart: the tray does not start at login".into());
    } else if read(&l.at(&l.autostart)).as_deref() != Some(entry.as_bytes()) {
        steps.push(Step::Mkdir {
            path: l.autostart.parent().unwrap().to_path_buf(),
            mode: 0o755,
            owner: if l.user { Owner::Me } else { Owner::Root },
            strict: false,
        });
        steps.push(Step::Write {
            path: l.autostart.clone(),
            mode: 0o644,
            owner: if l.user { Owner::Me } else { Owner::Root },
            content: entry.into_bytes(),
            secret: false,
        });
    }
    let can_start = f.key == "present";
    if !o.no_start && can_start {
        let changed = cfg_changed
            || key_changed
            || unit_changed
            || steps
                .iter()
                .any(|s| matches!(s, Step::Write { path, .. } if *path == l.bin));
        match probe(l, "is-active") {
            Some(true) if changed => steps.push(Step::Run {
                argv: l.systemctl(&["restart", UNIT]),
            }),
            Some(true) => {}
            _ => steps.push(Step::Run {
                argv: l.systemctl(&["start", UNIT]),
            }),
        }
        f.will_start = true;
    }
    if !l.user {
        f.notes.push(format!(
            "to control it without sudo (status, logs, config, start/stop): usermod -aG {USER} <your user>, then log in again"
        ));
    } else {
        f.notes
            .push("to keep it running while you are logged out: loginctl enable-linger".into());
    }
    // Owners need the user to exist before chown: useradd is first; Mkdir before files in it.
    Ok((steps, f))
}

/// The uninstall plan: stop and remove the unit (and polkit rule); --purge also config, key,
/// binary and the system user. Only fixed paths, under the (fake) root.
pub fn plan_uninstall(o: &Opts, l: &Layout) -> Vec<Step> {
    let mut steps = Vec::new();
    let unit_there = l.at(&l.unit).exists();
    if unit_there {
        steps.push(Step::Run {
            argv: l.systemctl(&["disable", "--now", UNIT]),
        });
        steps.push(Step::Remove {
            path: l.unit.clone(),
        });
    }
    if let Some(p) = l.polkit.as_ref().filter(|p| l.at(p).exists()) {
        steps.push(Step::Remove { path: p.clone() });
    }
    if l.at(&l.autostart).exists() {
        steps.push(Step::Remove {
            path: l.autostart.clone(),
        });
    }
    if unit_there {
        steps.push(Step::Run {
            argv: l.systemctl(&["daemon-reload"]),
        });
    }
    if o.purge {
        for d in std::iter::once(&l.cfg_dir).chain(l.state_dir.iter()) {
            if l.at(d).exists() {
                steps.push(Step::RemoveDir { path: d.clone() });
            }
        }
        if !l.user {
            if l.at(&l.bin).exists() {
                steps.push(Step::Remove {
                    path: l.bin.clone(),
                });
            }
            if lookup_user(l, USER).is_some() {
                steps.push(Step::Run {
                    argv: vec!["userdel".into(), USER.into()],
                });
            }
        }
    }
    steps
}

fn describe(s: &Step) -> (String, Value) {
    let own = |o: &Owner| match o {
        Owner::Root => "root",
        Owner::Service => USER,
        Owner::Me => "you",
    };
    match s {
        Step::Mkdir {
            path, mode, owner, ..
        } => (
            format!("mkdir {} ({mode:o} {})", path.display(), own(owner)),
            json!({"action": "mkdir", "path": path, "mode": format!("{mode:o}"), "owner": own(owner)}),
        ),
        Step::Write {
            path,
            mode,
            owner,
            secret,
            ..
        } => (
            format!(
                "write {} ({mode:o} {}){}",
                path.display(),
                own(owner),
                if *secret { " [the key; not shown]" } else { "" }
            ),
            json!({"action": "write", "path": path, "mode": format!("{mode:o}"), "owner": own(owner), "secret": secret}),
        ),
        Step::Remove { path } => (
            format!("remove {}", path.display()),
            json!({"action": "remove", "path": path}),
        ),
        Step::RemoveDir { path } => (
            format!("remove -r {}", path.display()),
            json!({"action": "remove-dir", "path": path}),
        ),
        Step::Run { argv } => (
            format!("run {}", argv.join(" ")),
            json!({"action": "run", "command": argv}),
        ),
    }
}

/// Whether a step would change anything right now (a fresh look at the fake root).
fn needed(s: &Step, l: &Layout) -> bool {
    match s {
        Step::Mkdir {
            path,
            strict: false,
            ..
        } => !l.at(path).exists(),
        Step::Mkdir {
            path, mode, owner, ..
        } => mode_of(&l.at(path)) != Some(*mode) || !owner_ok(l, &l.at(path), *owner),
        Step::Write {
            path,
            content,
            mode,
            owner,
            ..
        } => {
            read(&l.at(path)).as_deref() != Some(&content[..])
                || mode_of(&l.at(path)) != Some(*mode)
                || !owner_ok(l, &l.at(path), *owner)
        }
        Step::Remove { path } | Step::RemoveDir { path } => l.at(path).exists(),
        Step::Run { .. } => true,
    }
}

/// The file's owner is right (always true under a fake root, where nothing is chowned).
fn owner_ok(l: &Layout, p: &Path, owner: Owner) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !l.real() || owner == Owner::Me {
        return true;
    }
    let want = match owner {
        Owner::Root => Some(0),
        _ => lookup_user(l, USER).map(|(u, _)| u),
    };
    std::fs::metadata(p).is_ok_and(|m| Some(m.uid()) == want)
}

fn chown(l: &Layout, p: &Path, owner: Owner) -> Result<(), String> {
    if !l.real() || owner == Owner::Me {
        return Ok(()); // a fake root never chowns
    }
    let (uid, gid) = match owner {
        Owner::Root => (0, 0),
        _ => lookup_user(l, USER).ok_or(format!("user {USER} does not exist"))?,
    };
    std::os::unix::fs::chown(p, Some(uid), Some(gid))
        .map_err(|e| format!("chown {}: {e}", p.display()))
}

/// Write via a temp file and rename: replacing a running binary must not hit "text file busy",
/// and the key is private from its first byte.
fn write_file(
    l: &Layout,
    path: &Path,
    content: &[u8],
    mode: u32,
    owner: Owner,
) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let p = l.at(path);
    if let Some(d) = p.parent().filter(|d| !d.exists()) {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let tmp = p.with_file_name(format!(
        ".{}.tmp",
        p.file_name().unwrap_or_default().to_string_lossy()
    ));
    let _ = std::fs::remove_file(&tmp);
    let err = |e: std::io::Error| format!("{}: {e}", p.display());
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(err)?;
    f.write_all(content).map_err(err)?;
    f.sync_all().map_err(err)?;
    drop(f);
    chown(l, &tmp, owner)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)).map_err(err)?;
    std::fs::rename(&tmp, &p).map_err(err)
}

pub struct Report {
    pub ok: bool,
    pub changed: bool,
    pub steps: Vec<Value>,
    pub lines: Vec<String>,
    pub errors: Vec<String>,
}

/// Run (or with `dry_run` only describe) the steps, in order; stop at the first failure.
pub fn execute(steps: &[Step], l: &Layout, dry_run: bool) -> Report {
    use std::os::unix::fs::PermissionsExt;
    let mut r = Report {
        ok: true,
        changed: false,
        steps: Vec::new(),
        lines: Vec::new(),
        errors: Vec::new(),
    };
    for s in steps {
        let (text, mut v) = describe(s);
        let need = needed(s, l);
        let skipped = matches!(s, Step::Run { .. }) && !l.real();
        let tag = match (need, skipped, dry_run) {
            (false, _, _) => "ok     ",
            (true, true, _) => "skipped",
            (true, false, true) => "would  ",
            (true, false, false) => "done   ",
        };
        v["changed"] = json!(need && !skipped);
        if skipped {
            v["skipped"] = json!("fake root: no commands");
        }
        r.lines.push(format!("{tag} {text}"));
        if !need || skipped || dry_run {
            r.changed |= need && !skipped && !dry_run;
            r.steps.push(v);
            continue;
        }
        let res: Result<(), String> = match s {
            Step::Mkdir {
                path, mode, owner, ..
            } => {
                let p = l.at(path);
                std::fs::create_dir_all(&p)
                    .and_then(|_| {
                        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(*mode))
                    })
                    .map_err(|e| format!("{}: {e}", p.display()))
                    .and_then(|_| chown(l, &p, *owner))
            }
            Step::Write {
                path,
                mode,
                owner,
                content,
                ..
            } => write_file(l, path, content, *mode, *owner),
            Step::Remove { path } => {
                std::fs::remove_file(l.at(path)).map_err(|e| format!("{}: {e}", path.display()))
            }
            Step::RemoveDir { path } => {
                std::fs::remove_dir_all(l.at(path)).map_err(|e| format!("{}: {e}", path.display()))
            }
            Step::Run { argv } => match Command::new(&argv[0]).args(&argv[1..]).status() {
                Ok(st) if st.success() => Ok(()),
                Ok(st) => Err(format!("`{}` failed ({st})", argv.join(" "))),
                Err(e) => Err(format!("`{}`: {e}", argv.join(" "))),
            },
        };
        r.changed = true;
        if let Err(e) = res {
            v["error"] = json!(e);
            r.steps.push(v);
            r.errors.push(e);
            r.ok = false;
            break;
        }
        r.steps.push(v);
    }
    r
}

fn print(o: &Opts, out: Value, lines: &[String]) {
    if o.json {
        println!("{out}");
    } else {
        for l in lines {
            println!("{l}");
        }
        for n in out["notes"].as_array().into_iter().flatten() {
            println!("note    {}", n.as_str().unwrap_or_default());
        }
        for e in out["errors"].as_array().into_iter().flatten() {
            println!("FAIL    {}", e.as_str().unwrap_or_default());
        }
    }
}

fn refuse(o: &Opts, msg: &str) -> i32 {
    print(
        o,
        json!({"ok": false, "changed": false, "steps": [], "errors": [msg]}),
        &[],
    );
    EXIT_REFUSED
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// Common checks; Err is the exit code.
fn layout_for(o: &Opts) -> Result<Layout, i32> {
    if !o.yes && !o.dry_run {
        return Err(refuse(
            o,
            "add --yes to make changes (or --dry-run to see them); this never prompts",
        ));
    }
    let l = Layout::new(o.user, o.root.clone()).map_err(|e| refuse(o, &e))?;
    if l.real() && !o.user && !o.dry_run && !is_root() {
        return Err(refuse(
            o,
            "the system service needs root (sudo), or use --user",
        ));
    }
    if l.real() && o.user && !o.dry_run {
        // `systemctl --user` needs the user's bus; over ssh without a login session it has none.
        let ok = Command::new("systemctl")
            .args(["--user", "show-environment"])
            .output()
            .is_ok_and(|x| x.status.success());
        if !ok {
            return Err(refuse(
                o,
                "no systemd user session (is XDG_RUNTIME_DIR set? over ssh, log in once or run `loginctl enable-linger <user>` as root)",
            ));
        }
    }
    Ok(l)
}

pub fn install(o: &Opts) -> i32 {
    let l = match layout_for(o) {
        Ok(l) => l,
        Err(code) => return code,
    };
    let (steps, facts) = match plan_install(o, &l) {
        Ok(x) => x,
        Err(Refused(m)) => return refuse(o, &m),
    };
    let r = execute(&steps, &l, o.dry_run);
    let active = if o.dry_run {
        None
    } else {
        probe(&l, "is-active")
    };
    let (code, why) = if !r.ok {
        (EXIT_FAILED, None)
    } else if o.dry_run || !l.real() || o.no_start {
        (EXIT_OK, o.no_start.then_some("not started: --no-start"))
    } else if facts.key == "missing" {
        (EXIT_NOT_RUNNING, Some("not started: no key yet"))
    } else if active == Some(true) {
        (EXIT_OK, None)
    } else {
        (
            EXIT_NOT_RUNNING,
            Some("the service did not start; see journalctl -u openrms-beacon"),
        )
    };
    let mut notes = facts.notes.clone();
    notes.extend(why.map(String::from));
    let out = json!({
        "ok": r.ok, "changed": r.changed, "dryRun": o.dry_run, "root": o.root, "mode": if o.user { "user" } else { "system" },
        "steps": r.steps, "key": facts.key,
        "service": {"unit": l.at(&l.unit), "config": l.at(&l.cfg), "active": active, "enabled": probe(&l, "is-enabled")},
        "notes": notes, "errors": r.errors,
    });
    let mut lines = r.lines;
    if !r.changed && r.ok && !o.dry_run {
        lines.push("nothing to change".into());
    }
    print(o, out, &lines);
    code
}

pub fn uninstall(o: &Opts) -> i32 {
    let l = match layout_for(o) {
        Ok(l) => l,
        Err(code) => return code,
    };
    let steps = plan_uninstall(o, &l);
    let r = execute(&steps, &l, o.dry_run);
    let out = json!({"ok": r.ok, "changed": r.changed, "dryRun": o.dry_run, "purge": o.purge, "steps": r.steps, "errors": r.errors, "notes": []});
    let mut lines = r.lines;
    if steps.is_empty() {
        lines.push("nothing installed".into());
    }
    print(o, out, &lines);
    if r.ok { EXIT_OK } else { EXIT_FAILED }
}

/// start, stop, restart, enable, disable: systemctl on the unit; status: installed/enabled/active.
pub fn control(verb: &str, user: bool, json_out: bool) -> i32 {
    let l = match Layout::new(user, None) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{e}");
            return EXIT_REFUSED;
        }
    };
    if verb == "status" {
        let (installed, enabled, active) = (
            l.unit.exists(),
            probe(&l, "is-enabled"),
            probe(&l, "is-active"),
        );
        if json_out {
            println!(
                "{}",
                json!({"unit": l.unit, "installed": installed, "enabled": enabled, "active": active})
            );
        } else {
            println!(
                "{}: {}, {}, {}",
                l.unit.display(),
                if installed {
                    "installed"
                } else {
                    "not installed"
                },
                if enabled == Some(true) {
                    "enabled"
                } else {
                    "not enabled"
                },
                if active == Some(true) {
                    "running"
                } else {
                    "not running"
                }
            );
        }
        return if active == Some(true) {
            EXIT_OK
        } else {
            EXIT_NOT_RUNNING
        };
    }
    let argv = l.systemctl(&[verb, UNIT]);
    match Command::new(&argv[0]).args(&argv[1..]).status() {
        Ok(s) if s.success() => EXIT_OK,
        Ok(_) => EXIT_FAILED,
        Err(e) => {
            eprintln!("systemctl: {e}");
            EXIT_FAILED
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("beacon-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("etc")).unwrap();
        d
    }

    const KEY: &str = "ormk_aaa.svc-secret-payload.sig";

    fn opts(r: &Path, key: Option<&Path>) -> Opts {
        Opts {
            yes: true,
            callsign: Some("N0CALL-10".into()),
            key_file: key.map(Path::to_path_buf),
            root: Some(r.to_path_buf()),
            ..Default::default()
        }
    }

    fn mode(p: &Path) -> u32 {
        mode_of(p).unwrap()
    }

    #[test]
    fn autostart_entry_text() {
        let e = autostart_entry(Path::new("/usr/local/bin/openrms-beacon"), false);
        assert!(e.starts_with("[Desktop Entry]\nType=Application\n"));
        assert!(e.contains("\nExec=\"/usr/local/bin/openrms-beacon\" tray --autostart\n"));
        assert!(e.contains("X-GNOME-Autostart-enabled=true\n"));
        assert!(!e.contains("Hidden"));
        let h = autostart_entry(Path::new("/opt/my \"odd\" $dir/openrms-beacon"), true);
        assert!(
            h.contains("Exec=\"/opt/my \\\"odd\\\" \\$dir/openrms-beacon\" tray --autostart"),
            "{h}"
        );
        assert!(h.ends_with("Hidden=true\n"));
    }

    /// A gui build starts the tray at login for every desktop user unless --no-gui-autostart;
    /// the headless build never writes the entry. Uninstall removes it.
    #[test]
    fn tray_autostart_only_in_gui_builds() {
        let r = root("autostart");
        let keyf = r.join("given-key");
        std::fs::write(&keyf, format!("{KEY}\n")).unwrap();
        let mut o = opts(&r, Some(&keyf));
        let l = Layout::new(false, o.root.clone()).unwrap();
        let writes = |o: &Opts| {
            plan_install(o, &l)
                .unwrap_or_else(|e| panic!("{}", e.0))
                .0
                .iter()
                .any(|s| matches!(s, Step::Write { path, .. } if path.ends_with(AUTOSTART)))
        };
        assert_eq!(writes(&o), cfg!(feature = "gui"));
        o.no_gui_autostart = true;
        assert!(!writes(&o));
        std::fs::create_dir_all(r.join("etc/xdg/autostart")).unwrap();
        std::fs::write(r.join("etc/xdg/autostart").join(AUTOSTART), "x").unwrap();
        assert!(plan_uninstall(&o, &l).iter().any(
            |s| matches!(s, Step::Remove { path } if *path == Path::new("/etc/xdg/autostart").join(AUTOSTART))
        ));
    }

    #[test]
    fn fresh_install_then_nothing_to_change() {
        let r = root("fresh");
        let keyf = r.join("given-key");
        std::fs::write(&keyf, format!("{KEY}\n")).unwrap();
        let o = opts(&r, Some(&keyf));
        let l = Layout::new(false, o.root.clone()).unwrap();
        let (steps, facts) = plan_install(&o, &l).unwrap_or_else(|e| panic!("{}", e.0));
        assert_eq!(facts.key, "present");
        let runs: Vec<String> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Run { argv } => Some(argv.join(" ")),
                _ => None,
            })
            .collect();
        assert_eq!(
            runs,
            [
                "useradd --system --user-group --home-dir /var/lib/openrms-beacon --no-create-home --shell /usr/sbin/nologin openrms-beacon",
                "systemctl daemon-reload",
                "systemctl enable openrms-beacon.service",
                "systemctl start openrms-beacon.service",
            ]
        );
        let rep = execute(&steps, &l, false);
        assert!(rep.ok, "{:?}", rep.errors);
        assert!(
            rep.lines.iter().all(|x| !x.contains("svc-secret")),
            "{:?}",
            rep.lines
        );
        let at = |p: &str| r.join(p);
        assert_eq!(mode(&at("etc/openrms-beacon")), 0o750);
        assert_eq!(mode(&at("var/lib/openrms-beacon")), 0o700);
        assert_eq!(mode(&at("var/lib/openrms-beacon/key")), 0o600);
        assert_eq!(
            std::fs::read_to_string(at("var/lib/openrms-beacon/key")).unwrap(),
            format!("{KEY}\n")
        );
        let cfg = Config::load(&at("etc/openrms-beacon/beacon.toml")).unwrap();
        assert_eq!(cfg.node[0].callsign, "N0CALL-10");
        assert_eq!(cfg.atlas.key_file, "/var/lib/openrms-beacon/key");
        assert!(!cfg.beacon.report_frequency, "privacy opt-ins stay off");
        assert_eq!(
            std::fs::read_to_string(at("etc/systemd/system/openrms-beacon.service")).unwrap(),
            SYSTEM_UNIT
        );
        assert_eq!(
            std::fs::read_to_string(at("etc/polkit-1/rules.d/50-openrms-beacon.rules")).unwrap(),
            POLKIT_RULE
        );
        assert_eq!(mode(&at("usr/local/bin/openrms-beacon")), 0o755);
        // Again, same flags: nothing changes (commands are skipped under a fake root).
        let (steps, _) = plan_install(&o, &l).unwrap_or_else(|e| panic!("{}", e.0));
        let again = execute(&steps, &l, false);
        assert!(again.ok && !again.changed, "{:?}", again.lines);
        assert!(
            steps
                .iter()
                .all(|s| matches!(s, Step::Run { .. } | Step::Mkdir { .. })),
            "only probes-unknown commands and dirs: {steps:?}"
        );
        // A changed flag rewrites only the config (with a .bak) and asks for a restart.
        let o2 = Opts {
            rigctld: Some("127.0.0.1:4533".into()),
            key_file: None,
            ..o.clone()
        };
        let (steps, facts) = plan_install(&o2, &l).unwrap_or_else(|e| panic!("{}", e.0));
        assert_eq!(facts.key, "present", "the key already there counts");
        let writes: Vec<&Path> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Write { path, .. } => Some(path.as_path()),
                _ => None,
            })
            .collect();
        assert_eq!(writes, [Path::new("/etc/openrms-beacon/beacon.toml")]);
        assert!(execute(&steps, &l, false).changed);
        assert_eq!(
            Config::load(&at("etc/openrms-beacon/beacon.toml"))
                .unwrap()
                .rig
                .rigctld,
            "127.0.0.1:4533"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn dry_run_changes_nothing_and_shows_everything() {
        let r = root("dry");
        let o = Opts {
            dry_run: true,
            yes: false,
            ..opts(&r, None)
        };
        let l = Layout::new(false, o.root.clone()).unwrap();
        let (steps, facts) = plan_install(&o, &l).unwrap_or_else(|e| panic!("{}", e.0));
        assert_eq!(facts.key, "missing");
        assert!(!facts.will_start, "never started without a key");
        let rep = execute(&steps, &l, true);
        assert!(
            rep.lines
                .iter()
                .any(|x| x.starts_with("would") && x.contains("/etc/openrms-beacon/beacon.toml")),
            "{:?}",
            rep.lines
        );
        assert_eq!(
            std::fs::read_dir(&r).unwrap().count(),
            1,
            "only the etc/ the test made"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn refusals() {
        let r = root("refuse");
        let l = Layout::new(false, Some(r.clone())).unwrap();
        let refused = |o: Opts| plan_install(&o, &l).err().map(|e| e.0).unwrap_or_default();
        assert!(
            refused(Opts {
                callsign: None,
                ..opts(&r, None)
            })
            .contains("--callsign")
        );
        let bad = r.join("bad-key");
        std::fs::write(&bad, "not-a-key svc-secret").unwrap();
        let e = refused(opts(&r, Some(&bad)));
        assert!(e.contains("ormk_") && !e.contains("svc-secret"), "{e}");
        let cfgf = r.join("given.toml");
        std::fs::write(
            &cfgf,
            "[atlas]\nkey_file = \"/home/x/key\"\n[[node]]\ncallsign = \"N0CALL-10\"\n",
        )
        .unwrap();
        assert!(
            refused(Opts {
                config: Some(cfgf),
                ..opts(&r, None)
            })
            .contains("could not renew")
        );
        assert!(Layout::new(false, Some("rel".into())).is_err());
        assert!(Layout::new(false, Some("/".into())).is_err());
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn purge_removes_only_ours() {
        let r = root("purge");
        let keyf = r.join("given-key");
        std::fs::write(&keyf, KEY).unwrap();
        let o = opts(&r, Some(&keyf));
        let l = Layout::new(false, o.root.clone()).unwrap();
        let (steps, _) = plan_install(&o, &l).unwrap_or_else(|e| panic!("{}", e.0));
        assert!(execute(&steps, &l, false).ok);
        std::fs::write(r.join("etc/neighbour.conf"), "keep").unwrap();
        std::fs::create_dir_all(r.join("var/lib/other")).unwrap();
        let rep = execute(
            &plan_uninstall(
                &Opts {
                    purge: true,
                    ..o.clone()
                },
                &l,
            ),
            &l,
            false,
        );
        assert!(rep.ok, "{:?}", rep.errors);
        for gone in [
            "etc/openrms-beacon",
            "var/lib/openrms-beacon",
            "etc/systemd/system/openrms-beacon.service",
            "etc/polkit-1/rules.d/50-openrms-beacon.rules",
            "usr/local/bin/openrms-beacon",
        ] {
            assert!(!r.join(gone).exists(), "{gone}");
        }
        assert!(r.join("etc/neighbour.conf").exists() && r.join("var/lib/other").exists());
        assert!(
            plan_uninstall(&Opts { purge: true, ..o }, &l).is_empty(),
            "a re-run has nothing to do"
        );
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn units_pass_systemd_analyze() {
        let Ok(_) = Command::new("systemd-analyze").arg("--version").output() else {
            return; // not on this machine
        };
        let dir = root("verify");
        let exe = std::env::current_exe().unwrap();
        let system =
            SYSTEM_UNIT.replace("/usr/local/bin/openrms-beacon", &exe.display().to_string());
        for (args, text) in [
            (vec!["verify"], system),
            (
                vec!["--user", "verify"],
                user_unit(&exe, Path::new("/tmp/beacon.toml")),
            ),
        ] {
            let f = dir.join(UNIT);
            std::fs::write(&f, &text).unwrap();
            let out = Command::new("systemd-analyze")
                .args(&args)
                .arg(&f)
                .output()
                .unwrap();
            let all = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let ours: Vec<&str> = all.lines().filter(|l| l.contains(UNIT)).collect();
            // --user verify needs a user manager; without one, skip rather than fail.
            if args[0] == "--user" && all.contains("Failed to") && ours.is_empty() {
                continue;
            }
            // Only lines about our file count: the host's own units may draw warnings too
            // (GitHub runners: xfs_scrub_all.service, walinuxagent.service). A failing exit
            // counts only when our unit is what it complains about.
            assert!(ours.is_empty(), "{args:?}: {ours:?}\n{all}");
        }
        // The filter still catches problems in our own file.
        let f = dir.join(UNIT);
        let broken =
            SYSTEM_UNIT.replace("/usr/local/bin/openrms-beacon", &exe.display().to_string());
        std::fs::write(&f, format!("{broken}BogusKey=1\n")).unwrap();
        let out = Command::new("systemd-analyze")
            .arg("verify")
            .arg(&f)
            .output()
            .unwrap();
        let all = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            all.lines()
                .any(|l| l.contains(UNIT) && l.contains("BogusKey")),
            "{all}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
