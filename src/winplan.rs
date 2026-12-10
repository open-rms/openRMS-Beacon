//! `service install|uninstall` for Windows: a pure planner (folders and probed facts in, steps
//! out) and a portable executor, so the exact commands, ACLs and SDDL are unit-tested on Linux
//! and `--root` works anywhere. What only Windows can do (asking the service manager, the admin
//! check) is in winsvc.rs and arrives here as `Probe`.
//!
//! Layout: the program in %ProgramFiles%\openrms-beacon, config and logs in
//! %ProgramData%\openrms-beacon (Users may read: the `ctl` file lets the tray in without UAC),
//! the key in its own `private` subfolder that Users can't read (renewal writes a new file
//! there, which inherits that folder's ACL). The service runs as LocalService.

use crate::config::{self, Config, KEY_PREFIX};
use crate::svcplan::{
    EXIT_FAILED, EXIT_NOT_RUNNING, EXIT_OK, EXIT_REFUSED, Opts, Refused, config_text,
    key_from_flags,
};
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

pub const NAME: &str = "openrms-beacon";
pub const DISPLAY: &str = "openRMS Beacon";
const DESCRIPTION: &str = "Heartbeats this RMS gateway's state to openRMS Atlas (openrms-beacon).";

// Well-known SIDs, so nothing depends on the system's language.
const SYSTEM: &str = "*S-1-5-18";
const ADMINS: &str = "*S-1-5-32-544";
const LOCAL_SERVICE: &str = "*S-1-5-19";
const USERS: &str = "*S-1-5-32-545";

/// Who may do what to the service. The default service DACL, with interactive users (IU)
/// also allowed to start (RP), stop (WP) and pause (DT) it, so the tray works without UAC.
/// Not change-config (DC): that would let them point the service at any program.
pub const SDDL: &str = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)\
(A;;CCLCSWRPWPDTLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)\
S:(AU;FA;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;WD)";

/// The folders' DACLs as `Get-Acl` writes them (protected; owner Administrators), for the probe.
/// Data: SYSTEM and Administrators full, LocalService modify, Users read.
pub const DATA_SDDL: &str =
    "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;LS)(A;OICI;0x1200a9;;;BU)";
/// Private (the key): the same without Users.
pub const PRIVATE_SDDL: &str = "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;LS)";

/// Where things go. Paths are the real ones; `at()` puts them under the fake root.
pub struct Layout {
    root: Option<PathBuf>,
    pub bin_dir: PathBuf,
    pub bin: PathBuf,
    pub data: PathBuf,
    pub cfg: PathBuf,
    pub private: PathBuf,
    pub key: PathBuf,
    pub logs: PathBuf,
}

impl Layout {
    /// `program_files` and `program_data`: %ProgramFiles% and %ProgramData%.
    pub fn new(root: Option<PathBuf>, program_files: &Path, program_data: &Path) -> Layout {
        let bin_dir = program_files.join(NAME);
        let data = program_data.join(NAME);
        Layout {
            root,
            bin: bin_dir.join("openrms-beacon.exe"),
            bin_dir,
            cfg: data.join(config::FILE_NAME),
            private: data.join("private"),
            key: data.join("private").join("key"),
            logs: data.join("logs"),
            data,
        }
    }

    /// Under a fake root: `C:\ProgramData\x` becomes `<root>/ProgramData/x` (the drive and root
    /// dropped, so a fake root can never reach the real folders).
    pub fn at(&self, p: &Path) -> PathBuf {
        match &self.root {
            Some(r) => p
                .components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .fold(r.clone(), |acc, c| acc.join(c)),
            None => p.to_path_buf(),
        }
    }

    pub fn real(&self) -> bool {
        self.root.is_none()
    }

    /// The service's command line: the exe path quoted (it has a space), the config given.
    pub fn bin_path(&self) -> String {
        format!(
            "\"{}\" --config \"{}\" run --service",
            self.bin.display(),
            self.cfg.display()
        )
    }

    pub fn tray_cmd(&self) -> String {
        format!("\"{}\" tray --autostart", self.bin.display())
    }
}

/// What winsvc.rs found out on the real system (all defaults under a fake root).
#[derive(Debug, Default, Clone)]
pub struct Probe {
    pub installed: bool,
    pub running: bool,
    pub auto_start: Option<bool>,
    /// The installed service's command line.
    pub bin_path: Option<String>,
    /// `Get-Acl` SDDL of the data and private folders (None: not there, or a fake root).
    pub data_sddl: Option<String>,
    pub private_sddl: Option<String>,
    /// HKLM Run value for the tray.
    pub tray_run: Option<String>,
    /// The program folder is on the machine PATH (install.ps1 puts it there).
    pub on_path: bool,
    /// This program runs from the installed folder (it can't delete itself there).
    pub running_from_bin_dir: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Mkdir(PathBuf),
    Write {
        path: PathBuf,
        content: Vec<u8>,
        /// The key: shown as a path only, never its content.
        secret: bool,
    },
    RemoveDir(PathBuf),
    Run(Vec<String>),
    /// Wait (up to 30 s) until the service has stopped.
    WaitStopped,
    /// Start a command and don't wait (removing the folder this program runs from).
    Later(Vec<String>),
}

fn argv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn sc(a: &[&str]) -> Step {
    let mut v = vec!["sc.exe".to_string()];
    v.extend(a.iter().map(|s| s.to_string()));
    Step::Run(v)
}

/// The tray at login for every user (each may turn it off for themselves in the tray).
pub const RUN_KEY: &str = r"HKLM\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "openrms-beacon-tray";

/// The ACL steps: the private folder first (protected, no Users, so nothing below can make
/// the key readable even for a moment), then the data folder itself, owner Administrators,
/// explicit entries reset, inheritance cut, our grants. Files in them inherit; folders only
/// (no /T): folder grants with (OI)(CI) pushed onto a file cost the service its key (CI run
/// 48494505319). The key gets `key_acl_steps`.
pub fn acl_steps(l: &Layout) -> Vec<Step> {
    let d = l.data.display().to_string();
    let p = l.private.display().to_string();
    let full = |sid: &str| format!("{sid}:(OI)(CI)F");
    let service = format!("{LOCAL_SERVICE}:(OI)(CI)M");
    vec![
        Step::Run(argv(&[
            "icacls",
            &p,
            "/inheritance:r",
            "/grant:r",
            &full(SYSTEM),
            &full(ADMINS),
            &service,
            "/remove:g",
            USERS,
            "/C",
            "/Q",
        ])),
        Step::Run(argv(&["icacls", &d, "/setowner", ADMINS, "/T", "/C", "/Q"])),
        Step::Run(argv(&["icacls", &d, "/reset", "/C", "/Q"])),
        Step::Run(argv(&[
            "icacls",
            &d,
            "/inheritance:r",
            "/grant:r",
            &full(SYSTEM),
            &full(ADMINS),
            &service,
            &format!("{USERS}:(OI)(CI)RX"),
            "/C",
            "/Q",
        ])),
    ]
}

/// The key file: inherit the private folder's entries again, plus LocalService explicitly
/// (it reads and renews it; the installer's account created it).
pub fn key_acl_steps(key: &Path) -> Vec<Step> {
    let k = key.display().to_string();
    vec![
        Step::Run(argv(&["icacls", &k, "/reset", "/C", "/Q"])),
        Step::Run(argv(&[
            "icacls",
            &k,
            "/grant",
            &format!("{LOCAL_SERVICE}:M"),
            "/C",
            "/Q",
        ])),
    ]
}

/// The owner in an SDDL string (`O:BA...`), as an alias or a SID.
fn sddl_owner(s: &str) -> Option<&str> {
    let r = s.strip_prefix("O:")?;
    let end = r
        .find(['G', 'D'])
        .filter(|&i| r[i..].get(1..2) == Some(":"));
    Some(&r[..end.unwrap_or(r.len())])
}

/// The same owner, a protected DACL, and the same entries in any order (the group and the
/// DACL's other flags don't matter).
pub fn same_sddl(have: Option<&str>, want: &str) -> bool {
    let norm = |s: &str| {
        let owner = sddl_owner(s).unwrap_or("").to_string();
        let (head, aces) = s.split_once('(').unwrap_or((s, ""));
        let protected = head.rsplit("D:").next().is_some_and(|f| f.contains('P'));
        let mut v: Vec<String> = aces
            .split(['(', ')'])
            .filter(|x| !x.is_empty())
            .map(String::from)
            .collect();
        v.sort();
        (owner, protected, v)
    };
    have.is_some_and(|h| norm(h) == norm(want))
}

fn read(p: &Path) -> Option<Vec<u8>> {
    std::fs::read(p).ok()
}

pub struct Facts {
    pub key: &'static str,
    pub will_start: bool,
    pub notes: Vec<String>,
}

pub fn plan_install(
    o: &Opts,
    l: &Layout,
    p: &Probe,
    me: &[u8],
) -> Result<(Vec<Step>, Facts), Refused> {
    if o.user {
        return Err(Refused(
            "--user is Linux only. On Windows the beacon is a system service (run this as an \
             administrator), or run `openrms-beacon run` yourself at log on (Task Scheduler)"
                .into(),
        ));
    }
    let mut steps = Vec::new();
    let mut f = Facts {
        key: "missing",
        will_start: false,
        notes: Vec::new(),
    };
    let bin_changed = read(&l.at(&l.bin)).as_deref() != Some(me);
    if bin_changed {
        if p.running {
            steps.push(sc(&["stop", NAME]));
            steps.push(Step::WaitStopped);
        }
        steps.push(Step::Mkdir(l.bin_dir.clone()));
        steps.push(Step::Write {
            path: l.bin.clone(),
            content: me.to_vec(),
            secret: false,
        });
    }
    // %ProgramData% lets any user make a folder: one we didn't make (not owned by
    // Administrators or SYSTEM) may hide links or files planted for the service. Refuse.
    if let Some(owner) = p.data_sddl.as_deref().and_then(sddl_owner) {
        if owner != "BA" && owner != "SY" {
            return Err(Refused(format!(
                "{} exists and is owned by {owner}, not Administrators: someone else made it. \
                 Check it, remove it, and install again",
                l.data.display()
            )));
        }
    }
    for d in [&l.data, &l.private, &l.logs] {
        steps.push(Step::Mkdir(d.clone()));
    }
    // ACLs before the config and the key are written, so they inherit them. A folder someone
    // else made first (Users may create folders in %ProgramData%) gets ours too.
    let acl_ok = same_sddl(p.data_sddl.as_deref(), DATA_SDDL)
        && same_sddl(p.private_sddl.as_deref(), PRIVATE_SDDL);
    if !acl_ok {
        steps.extend(acl_steps(l));
    }

    let existing = read(&l.at(&l.cfg)).map(|b| String::from_utf8_lossy(&b).into_owned());
    if existing.is_some() && o.config.is_none() {
        f.notes.push(format!(
            "kept the existing {} (it says where the key is sent; check it if you didn't write it)",
            l.cfg.display()
        ));
    }
    let text = config_text(o, existing.as_deref(), &l.key.display().to_string())?;
    let cfg = Config::parse(&text).map_err(|e| Refused(format!("config: {e:#}")))?;
    let key_path = config::key_path(&l.cfg, &cfg.atlas.key_file);
    if !key_path.starts_with(&l.private) {
        return Err(Refused(format!(
            "key_file {} is outside {}: only that folder is private to the service",
            key_path.display(),
            l.private.display()
        )));
    }
    let cfg_changed = existing.as_deref() != Some(text.as_str());
    if cfg_changed {
        steps.push(Step::Write {
            path: l.cfg.clone(),
            content: text.into_bytes(),
            secret: false,
        });
    }
    let mut key_changed = false;
    if let Some(k) = key_from_flags(o)? {
        let k = config::check_key(&k).map_err(|e| Refused(format!("{e:#}")))?;
        let have = read(&l.at(&key_path)).map(|b| String::from_utf8_lossy(&b).trim().to_string());
        if have.as_deref() != Some(k.as_str()) {
            key_changed = true;
            steps.push(Step::Write {
                path: key_path.clone(),
                content: format!("{k}\n").into_bytes(),
                secret: true,
            });
        }
        f.key = "present";
    } else if read(&l.at(&key_path)).is_some_and(|b| {
        String::from_utf8_lossy(&b)
            .trim_start()
            .starts_with(KEY_PREFIX)
    }) {
        f.key = "present";
    } else {
        f.notes.push(format!(
            "no key yet: re-run with --key-file / --key-from-env, or in an administrator \
             terminal: openrms-beacon --config \"{}\" login",
            l.cfg.display()
        ));
    }

    if key_changed || (!acl_ok && f.key == "present") {
        steps.extend(key_acl_steps(&key_path));
    }

    let start = if o.no_enable { "demand" } else { "auto" };
    let bin_path = l.bin_path();
    if !p.installed {
        steps.push(sc(&[
            "create",
            NAME,
            "binPath=",
            &bin_path,
            "start=",
            start,
            "obj=",
            r"NT AUTHORITY\LocalService",
            "DisplayName=",
            DISPLAY,
        ]));
        steps.push(sc(&["description", NAME, DESCRIPTION]));
        // Restart after a crash: 5 s, 5 s, then every minute; the count resets after a day.
        steps.push(sc(&[
            "failure",
            NAME,
            "reset=",
            "86400",
            "actions=",
            "restart/5000/restart/5000/restart/60000",
        ]));
        steps.push(sc(&["sdset", NAME, SDDL]));
    } else {
        if p.bin_path.as_deref() != Some(bin_path.as_str()) {
            steps.push(sc(&["config", NAME, "binPath=", &bin_path]));
        }
        if p.auto_start != Some(!o.no_enable) {
            steps.push(sc(&["config", NAME, "start=", start]));
        }
    }
    if !cfg!(feature = "gui") {
        if o.no_gui_autostart {
            f.notes
                .push("--no-gui-autostart: this build has no tray; nothing to do".into());
        }
    } else if o.no_gui_autostart {
        f.notes
            .push("--no-gui-autostart: the tray does not start at login".into());
    } else if p.tray_run.as_deref() != Some(l.tray_cmd().as_str()) {
        // Machine-wide: the installing (elevated) account may not be the desktop user.
        steps.push(Step::Run(argv(&[
            "reg",
            "add",
            RUN_KEY,
            "/v",
            RUN_VALUE,
            "/t",
            "REG_SZ",
            "/d",
            &l.tray_cmd(),
            "/f",
        ])));
    }
    // Stopped above to replace the program: it runs again whatever else was asked.
    let restore = bin_changed && p.running;
    if (!o.no_start && f.key == "present") || restore {
        let changed = cfg_changed || key_changed || bin_changed || !p.installed;
        if p.running && changed && !bin_changed {
            steps.push(sc(&["stop", NAME]));
            steps.push(Step::WaitStopped);
            steps.push(sc(&["start", NAME]));
        } else if !p.running || bin_changed {
            steps.push(sc(&["start", NAME]));
        }
        f.will_start = true;
    }
    f.notes.push(
        "local users may start, stop and query the service, read its config and control it \
         through the tray (the API key stays readable only by the service and administrators)"
            .into(),
    );
    Ok((steps, f))
}

pub fn plan_uninstall(o: &Opts, l: &Layout, p: &Probe) -> Vec<Step> {
    let mut steps = Vec::new();
    if p.installed {
        if p.running {
            steps.push(sc(&["stop", NAME]));
            steps.push(Step::WaitStopped);
        }
        steps.push(sc(&["delete", NAME]));
    }
    if p.tray_run.is_some() {
        steps.push(Step::Run(argv(&[
            "reg", "delete", RUN_KEY, "/v", RUN_VALUE, "/f",
        ])));
    }
    if o.purge {
        if l.at(&l.data).exists() {
            steps.push(Step::RemoveDir(l.data.clone()));
        }
        if p.on_path {
            // install.ps1 added it; take it off the machine PATH again.
            // Unexpanded (it holds %SystemRoot%...) and written back as REG_EXPAND_SZ.
            let script = format!(
                "$k=[Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment',$true); \
                 $p=$k.GetValue('Path','',[Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames) -split ';' | Where-Object {{ $_ -and $_.TrimEnd('\\') -ne '{}' }}; \
                 $k.SetValue('Path',($p -join ';'),[Microsoft.Win32.RegistryValueKind]::ExpandString)",
                l.bin_dir.display().to_string().replace('\'', "''")
            );
            steps.push(Step::Run(argv(&[
                "powershell",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &script,
            ])));
        }
        if p.running_from_bin_dir || l.at(&l.bin_dir).exists() {
            if p.running_from_bin_dir {
                // A running program can't delete itself: the folder goes a few seconds after exit.
                steps.push(Step::Later(argv(&[
                    "cmd",
                    "/c",
                    &format!(
                        "ping -n 4 127.0.0.1 >nul & rmdir /s /q \"{}\"",
                        l.bin_dir.display()
                    ),
                ])));
            } else {
                steps.push(Step::RemoveDir(l.bin_dir.clone()));
            }
        }
    }
    steps
}

fn describe(s: &Step) -> (String, Value) {
    match s {
        Step::Mkdir(p) => (
            format!("mkdir {}", p.display()),
            json!({"action": "mkdir", "path": p}),
        ),
        Step::Write { path, secret, .. } => (
            format!(
                "write {}{}",
                path.display(),
                if *secret { " [the key; not shown]" } else { "" }
            ),
            json!({"action": "write", "path": path, "secret": secret}),
        ),
        Step::RemoveDir(p) => (
            format!("remove -r {}", p.display()),
            json!({"action": "remove-dir", "path": p}),
        ),
        Step::Run(a) => (
            format!("run {}", a.join(" ")),
            json!({"action": "run", "command": a}),
        ),
        Step::WaitStopped => (
            format!("wait for {NAME} to stop"),
            json!({"action": "wait-stopped"}),
        ),
        Step::Later(a) => (
            format!("after exit: {}", a.join(" ")),
            json!({"action": "later", "command": a}),
        ),
    }
}

fn needed(s: &Step, l: &Layout) -> bool {
    match s {
        Step::Mkdir(p) => !l.at(p).is_dir(),
        Step::Write { path, content, .. } => read(&l.at(path)).as_deref() != Some(&content[..]),
        Step::RemoveDir(p) => l.at(p).exists(),
        Step::Run(_) | Step::WaitStopped | Step::Later(_) => true,
    }
}

/// Write via a temp file and rename. A running program can't be overwritten but can be
/// renamed: then the old file moves aside to `.old` first (removed on the next install).
fn write_file(p: &Path, content: &[u8]) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", p.display());
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(err)?;
    }
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, content).map_err(err)?;
    if std::fs::rename(&tmp, p).is_ok() {
        return Ok(());
    }
    let old = p.with_extension("old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(p, &old).map_err(err)?;
    std::fs::rename(&tmp, p).map_err(err)
}

pub struct Report {
    pub ok: bool,
    pub changed: bool,
    pub steps: Vec<Value>,
    pub lines: Vec<String>,
    pub errors: Vec<String>,
}

/// Run (or with `dry_run` only describe) the steps, in order; stop at the first failure.
/// `system`: runs commands and waits (winsvc.rs on Windows); never called under a fake root.
pub fn execute(
    steps: &[Step],
    l: &Layout,
    dry_run: bool,
    system: &dyn Fn(&Step) -> Result<(), String>,
) -> Report {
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
        let command = matches!(s, Step::Run(_) | Step::WaitStopped | Step::Later(_));
        let skipped = command && !l.real();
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
        let res = match s {
            Step::Mkdir(p) => {
                std::fs::create_dir_all(l.at(p)).map_err(|e| format!("{}: {e}", p.display()))
            }
            Step::Write { path, content, .. } => write_file(&l.at(path), content),
            Step::RemoveDir(p) => {
                std::fs::remove_dir_all(l.at(p)).map_err(|e| format!("{}: {e}", p.display()))
            }
            _ => system(s),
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

pub fn refuse(o: &Opts, msg: &str) -> i32 {
    print(
        o,
        json!({"ok": false, "changed": false, "steps": [], "errors": [msg]}),
        &[],
    );
    EXIT_REFUSED
}

/// The real system, as winsvc.rs sees it: probe, admin check, commands, final state.
pub trait System {
    fn probe(&self, l: &Layout) -> Probe;
    fn is_admin(&self) -> bool;
    fn run(&self, s: &Step) -> Result<(), String>;
    /// Running after a start (waits a little).
    fn running_now(&self) -> Option<bool>;
}

/// Everything before the steps: --yes, admin, and the layout (bases from the environment).
fn layout_for(o: &Opts, sys: &dyn System) -> Result<Layout, i32> {
    if !o.yes && !o.dry_run {
        return Err(refuse(
            o,
            "add --yes to make changes (or --dry-run to see them); this never prompts",
        ));
    }
    if o.root
        .as_ref()
        .is_some_and(|r| !r.is_absolute() || r.parent().is_none())
    {
        return Err(refuse(
            o,
            "--root must be an absolute folder other than a drive root",
        ));
    }
    let base = |k: &str, d: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(d))
    };
    let l = Layout::new(
        o.root.clone(),
        &base("ProgramFiles", r"C:\Program Files"),
        &base("ProgramData", r"C:\ProgramData"),
    );
    if l.real() && !o.dry_run && !sys.is_admin() {
        return Err(refuse(
            o,
            "the service needs an administrator: run this from an elevated terminal (Run as \
             administrator), or use install.ps1, which asks for it",
        ));
    }
    Ok(l)
}

pub fn install(o: &Opts, sys: &dyn System) -> i32 {
    let l = match layout_for(o, sys) {
        Ok(l) => l,
        Err(c) => return c,
    };
    let probe = if l.real() {
        sys.probe(&l)
    } else {
        Probe::default()
    };
    let me = match std::env::current_exe().and_then(std::fs::read) {
        Ok(b) => b,
        Err(e) => return refuse(o, &format!("can't read this program: {e}")),
    };
    let (steps, facts) = match plan_install(o, &l, &probe, &me) {
        Ok(x) => x,
        Err(Refused(m)) => return refuse(o, &m),
    };
    let r = execute(&steps, &l, o.dry_run, &|s| sys.run(s));
    let running = (r.ok && l.real() && !o.dry_run && facts.will_start)
        .then(|| sys.running_now())
        .flatten();
    let (code, why) = if !r.ok {
        (EXIT_FAILED, None)
    } else if o.dry_run || !l.real() || o.no_start {
        (EXIT_OK, o.no_start.then_some("not started: --no-start"))
    } else if facts.key == "missing" {
        (EXIT_NOT_RUNNING, Some("not started: no key yet"))
    } else if running == Some(true) {
        (EXIT_OK, None)
    } else {
        (
            EXIT_NOT_RUNNING,
            Some("the service did not start; see %ProgramData%\\openrms-beacon\\logs\\beacon.log"),
        )
    };
    let mut notes = facts.notes;
    notes.extend(why.map(String::from));
    let out = json!({
        "ok": r.ok, "changed": r.changed, "dryRun": o.dry_run, "root": o.root, "mode": "system",
        "steps": r.steps, "key": facts.key,
        "service": {"name": NAME, "config": l.at(&l.cfg), "running": running},
        "probe": {"dataAcl": probe.data_sddl, "privateAcl": probe.private_sddl, "binPath": probe.bin_path},
        "notes": notes, "errors": r.errors,
    });
    let mut lines = r.lines;
    if !r.changed && r.ok && !o.dry_run {
        lines.push("nothing to change".into());
    }
    print(o, out, &lines);
    code
}

pub fn uninstall(o: &Opts, sys: &dyn System) -> i32 {
    let l = match layout_for(o, sys) {
        Ok(l) => l,
        Err(c) => return c,
    };
    let probe = if l.real() {
        sys.probe(&l)
    } else {
        Probe::default()
    };
    let steps = plan_uninstall(o, &l, &probe);
    let r = execute(&steps, &l, o.dry_run, &|s| sys.run(s));
    let out = json!({"ok": r.ok, "changed": r.changed, "dryRun": o.dry_run, "purge": o.purge,
                     "steps": r.steps, "errors": r.errors, "notes": []});
    let mut lines = r.lines;
    if steps.is_empty() {
        lines.push("nothing installed".into());
    }
    print(o, out, &lines);
    if r.ok { EXIT_OK } else { EXIT_FAILED }
}

/// start, stop, restart, enable (start at boot), disable (on demand; a running service keeps
/// running): the steps for each.
pub fn control_steps(verb: &str) -> Option<Vec<Step>> {
    Some(match verb {
        "start" => vec![sc(&["start", NAME])],
        "stop" => vec![sc(&["stop", NAME]), Step::WaitStopped],
        "restart" => vec![sc(&["stop", NAME]), Step::WaitStopped, sc(&["start", NAME])],
        "enable" => vec![sc(&["config", NAME, "start=", "auto"])],
        "disable" => vec![sc(&["config", NAME, "start=", "demand"])],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(root: Option<PathBuf>) -> Layout {
        Layout::new(
            root,
            Path::new("/C/Program Files"),
            Path::new("/C/ProgramData"),
        )
    }

    fn opts() -> Opts {
        Opts {
            yes: true,
            callsign: Some("N0CALL-10".into()),
            ..Default::default()
        }
    }

    fn runs(steps: &[Step]) -> Vec<String> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Run(a) => Some(a.join(" ")),
                Step::WaitStopped => Some("WAIT".into()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn fake_root_drops_drive_and_root() {
        let l = Layout::new(
            Some("/tmp/fr".into()),
            Path::new(r"C:\Program Files"),
            Path::new("/ProgramData"),
        );
        // On Linux `C:\Program Files` is one name; either way it lands under the root.
        assert!(l.at(&l.bin).starts_with("/tmp/fr"));
        assert_eq!(
            l.at(&l.cfg),
            Path::new("/tmp/fr/ProgramData/openrms-beacon/beacon.toml")
        );
        assert_eq!(layout(None).at(Path::new("/x")), Path::new("/x"));
    }

    #[test]
    fn sddl_keeps_admins_and_system_and_never_gives_users_config() {
        assert!(SDDL.contains("(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)"));
        assert!(SDDL.contains("(A;;CCLCSWRPWPDTLOCRRC;;;SY)"));
        let iu = SDDL.split(')').find(|a| a.ends_with(";;;IU")).unwrap();
        assert!(iu.contains("RP") && iu.contains("WP"), "start and stop");
        assert!(
            !iu.contains("DC") && !iu.contains("WD") && !iu.contains("WO"),
            "{iu}"
        );
        assert!(
            !PRIVATE_SDDL.contains(";BU)"),
            "Users never see the key's folder"
        );
        assert!(same_sddl(
            Some(
                "O:BAD:PAI(A;OICI;0x1200a9;;;BU)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;LS)"
            ),
            DATA_SDDL
        ));
        assert!(!same_sddl(
            Some("O:S-1-5-21-1D:PAI(A;OICI;FA;;;SY)"),
            DATA_SDDL
        ));
        // Get-Acl adds the group; Windows may write the flags as P or PAI.
        let got = "O:BAG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;LS)";
        assert!(same_sddl(Some(got), PRIVATE_SDDL));
        assert!(
            !same_sddl(
                Some("O:BAG:SYD:AI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;LS)"),
                PRIVATE_SDDL
            ),
            "inherits"
        );
    }

    #[test]
    fn fresh_install_plan() {
        let l = layout(None);
        let (steps, f) = plan_install(&opts(), &l, &Probe::default(), b"exe").unwrap();
        let r = runs(&steps);
        // The exe path is quoted inside binPath; the service runs as LocalService.
        let create = r.iter().find(|c| c.starts_with("sc.exe create")).unwrap();
        assert!(create.contains(&format!(
            "binPath= \"{}\" --config \"{}\" run --service",
            l.bin.display(),
            l.cfg.display()
        )));
        assert!(
            create.contains(r"obj= NT AUTHORITY\LocalService") && create.contains("start= auto")
        );
        assert!(
            r.iter()
                .any(|c| c == &format!("sc.exe sdset {NAME} {SDDL}"))
        );
        assert!(
            r.iter()
                .any(|c| c.contains("failure") && c.contains("restart/5000"))
        );
        // Folders and ACLs before the config is written; Users never on the private folder.
        let pos = |want: &dyn Fn(&Step) -> bool| steps.iter().position(want).unwrap();
        let acl = pos(&|s| matches!(s, Step::Run(a) if a[0] == "icacls"));
        let cfgw = pos(&|s| matches!(s, Step::Write { path, .. } if *path == l.cfg));
        assert!(acl < cfgw);
        let private = r
            .iter()
            .find(|c| c.contains("private") && c.contains("/grant:r"))
            .unwrap();
        assert!(!private.contains("S-1-5-32-545:"), "{private}");
        assert!(private.contains("/remove:g *S-1-5-32-545"));
        assert!(
            r.iter()
                .filter(|c| c.contains("/grant"))
                .all(|c| !c.contains("/T")),
            "folder grants never recurse onto files"
        );
        assert_eq!(f.key, "missing");
        assert!(
            !r.iter().any(|c| c.contains("sc.exe start")),
            "no key: not started"
        );
        // The config's key lives in the private folder.
        let text = steps
            .iter()
            .find_map(|s| match s {
                Step::Write { path, content, .. } if *path == l.cfg => Some(content.clone()),
                _ => None,
            })
            .unwrap();
        let c = Config::parse(&String::from_utf8(text).unwrap()).unwrap();
        assert_eq!(Path::new(&c.atlas.key_file), l.key);
    }

    #[test]
    fn reinstall_only_does_what_changed() {
        let l = layout(None);
        let p = Probe {
            installed: true,
            running: true,
            auto_start: Some(true),
            bin_path: Some(l.bin_path()),
            data_sddl: Some(DATA_SDDL.into()),
            private_sddl: Some(PRIVATE_SDDL.into()),
            tray_run: Some(l.tray_cmd()),
            ..Default::default()
        };
        let mut o = opts();
        o.no_start = true;
        let (steps, _) = plan_install(&o, &l, &p, b"exe").unwrap();
        // The program changed while running: stopped, replaced, started again despite
        // --no-start; no create, no icacls.
        assert_eq!(
            runs(&steps),
            [
                format!("sc.exe stop {NAME}"),
                "WAIT".into(),
                format!("sc.exe start {NAME}")
            ]
        );
        // --no-enable on an auto service: just the start type; a running one is not stopped.
        o.no_enable = true;
        let (steps, _) = plan_install(&o, &l, &p, b"exe").unwrap();
        assert!(runs(&steps).contains(&format!("sc.exe config {NAME} start= demand")));
        // ACLs that drifted on our own folder are set again, explicit entries reset first.
        let p2 = Probe {
            data_sddl: Some("O:BAG:SYD:AI(A;OICI;FA;;;WD)".into()),
            ..p.clone()
        };
        let (steps, _) = plan_install(&opts(), &l, &p2, b"exe").unwrap();
        let r = runs(&steps);
        let reset = r.iter().position(|c| c.contains("/reset")).unwrap();
        assert!(
            r[reset - 1].contains("/setowner *S-1-5-32-544")
                && r[reset + 1].contains("/inheritance:r")
        );
        // A folder someone else made: refused.
        let p3 = Probe {
            data_sddl: Some("O:S-1-5-21-1-2-3-1001G:S-1-5-21-1-2-3-513D:(A;OICI;FA;;;WD)".into()),
            ..p.clone()
        };
        assert!(plan_install(&opts(), &l, &p3, b"exe").is_err());
        assert_eq!(sddl_owner("O:BAG:SYD:P"), Some("BA"));
        assert_eq!(sddl_owner("O:S-1-5-21-9D:P"), Some("S-1-5-21-9"));
    }

    #[test]
    fn refusals_and_control() {
        let l = layout(None);
        let mut o = opts();
        o.user = true;
        assert!(plan_install(&o, &l, &Probe::default(), b"x").is_err());
        let o = Opts {
            callsign: None,
            ..opts()
        };
        assert!(plan_install(&o, &l, &Probe::default(), b"x").is_err());
        assert_eq!(
            runs(&control_steps("restart").unwrap()),
            [
                format!("sc.exe stop {NAME}"),
                "WAIT".into(),
                format!("sc.exe start {NAME}")
            ]
        );
        assert_eq!(
            runs(&control_steps("disable").unwrap()),
            [format!("sc.exe config {NAME} start= demand")]
        );
        assert!(control_steps("delete").is_none());
    }

    #[test]
    fn uninstall_plan() {
        let l = layout(None);
        let p = Probe {
            installed: true,
            running: true,
            tray_run: Some("x".into()),
            on_path: true,
            running_from_bin_dir: true,
            ..Default::default()
        };
        let o = Opts {
            purge: true,
            ..opts()
        };
        let steps = plan_uninstall(&o, &l, &p);
        let r = runs(&steps);
        assert_eq!(
            r[..3],
            [
                format!("sc.exe stop {NAME}"),
                "WAIT".into(),
                format!("sc.exe delete {NAME}")
            ]
        );
        assert!(r.iter().any(|c| c.starts_with("reg delete")));
        assert!(
            r.iter()
                .any(|c| c.starts_with("powershell") && c.contains("Session Manager"))
        );
        assert!(
            !steps
                .iter()
                .any(|s| matches!(s, Step::RemoveDir(d) if *d == l.bin_dir)),
            "not while running from it"
        );
        assert!(steps.iter().any(|s| matches!(s, Step::Later(_))));
        assert!(plan_uninstall(&Opts::default(), &l, &Probe::default()).is_empty());
    }

    struct Fake;
    impl System for Fake {
        fn probe(&self, _: &Layout) -> Probe {
            panic!("never probed under a fake root")
        }
        fn is_admin(&self) -> bool {
            false
        }
        fn run(&self, _: &Step) -> Result<(), String> {
            panic!("no commands")
        }
        fn running_now(&self) -> Option<bool> {
            None
        }
    }

    #[test]
    fn install_entry_points() {
        if !cfg!(windows) {
            // Linux has no C:\; absolute stand-ins. SAFETY: no other test reads these.
            unsafe {
                std::env::set_var("ProgramFiles", "/C/Program Files");
                std::env::set_var("ProgramData", "/C/ProgramData");
            }
        }
        // Not an administrator, real folders: refused before anything (exit 2).
        assert_eq!(install(&opts(), &Fake), EXIT_REFUSED);
        assert_eq!(
            install(
                &Opts {
                    yes: false,
                    ..opts()
                },
                &Fake
            ),
            EXIT_REFUSED
        );
        let root = std::env::temp_dir().join(format!("beacon-winentry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let o = Opts {
            root: Some(root.clone()),
            json: true,
            ..opts()
        };
        assert_eq!(install(&o, &Fake), EXIT_OK);
        assert_eq!(install(&o, &Fake), EXIT_OK);
        assert_eq!(uninstall(&Opts { purge: true, ..o }, &Fake), EXIT_OK);
        let o = Opts {
            root: Some(root.clone()),
            ..opts()
        };
        let l = layout_for(&o, &Fake).unwrap();
        assert!(
            !l.at(&l.data).exists() && !l.at(&l.bin_dir).exists(),
            "purge removes both"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The executor under a fake root: files land under it, commands are skipped, a second run
    /// changes nothing, and the key never shows.
    #[test]
    fn fake_root_install_is_idempotent() {
        let root = std::env::temp_dir().join(format!("beacon-winplan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let l = layout(Some(root.clone()));
        // SAFETY: test-only; no other test reads this variable.
        unsafe { std::env::set_var("BEACON_WIN_TEST_KEY", "ormk_hdr.win-secret-key.sig") };
        let o = Opts {
            key_from_env: Some("BEACON_WIN_TEST_KEY".into()),
            ..opts()
        };
        let never = |_: &Step| -> Result<(), String> { panic!("no commands under a fake root") };
        let (steps, f) = plan_install(&o, &l, &Probe::default(), b"exe").unwrap();
        assert_eq!(f.key, "present");
        // The key's own ACL after it is written: inherit, plus LocalService explicitly.
        let kw = steps
            .iter()
            .position(|s| matches!(s, Step::Write { secret: true, .. }))
            .unwrap();
        let after = runs(&steps[kw..]);
        assert_eq!(after[0], format!("icacls {} /reset /C /Q", l.key.display()));
        assert_eq!(
            after[1],
            format!("icacls {} /grant *S-1-5-19:M /C /Q", l.key.display())
        );
        let r = execute(&steps, &l, false, &never);
        assert!(r.ok && r.changed, "{:?}", r.errors);
        assert_eq!(
            std::fs::read_to_string(l.at(&l.key)).unwrap().trim(),
            "ormk_hdr.win-secret-key.sig"
        );
        assert!(l.at(&l.logs).is_dir() && l.at(&l.bin).exists());
        assert!(r.lines.iter().all(|x| !x.contains("win-secret-key")));
        assert!(
            r.lines
                .iter()
                .any(|x| x.starts_with("skipped run sc.exe create"))
        );
        let (steps, _) = plan_install(&o, &l, &Probe::default(), b"exe").unwrap();
        let again = execute(&steps, &l, false, &never);
        assert!(again.ok && !again.changed, "{:?}", again.lines);
        let o = Opts {
            purge: true,
            ..opts()
        };
        let r = execute(
            &plan_uninstall(&o, &l, &Probe::default()),
            &l,
            false,
            &never,
        );
        assert!(r.ok && !l.at(&l.data).exists() && !l.at(&l.bin_dir).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
