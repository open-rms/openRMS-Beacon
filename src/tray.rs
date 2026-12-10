//! `openrms-beacon tray`: the persistent desktop process. A tray icon whose shape, colour and
//! tooltip follow the beacon's `status`, and a menu to open the window, the config and to
//! control the service. A pure client of the control socket (no key access); the window is a
//! separate `gui` child, so closing it never exits the tray, and exiting the tray never stops
//! the daemon.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Ok,
    Warning,
    Error,
    /// No beacon answered (service stopped or not installed).
    Stopped,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Level::Ok => "OK",
            Level::Warning => "Warning",
            Level::Error => "Error",
            Level::Stopped => "Not running",
        }
    }
}

/// The overall state of a `status` snapshot (None: no beacon answered), with the reasons in
/// words, so nothing depends on colour alone. `active`: what systemd says about the service.
pub fn level(snap: Option<&Value>, active: Option<bool>, now: u64) -> (Level, Vec<String>) {
    let Some(s) = snap else {
        if active == Some(true) {
            return (
                Level::Warning,
                vec![
                    "the service runs, but its control socket didn't answer: join the \
                     openrms-beacon group and log in again"
                        .into(),
                ],
            );
        }
        return (Level::Stopped, vec!["the beacon is not running".into()]);
    };
    let (mut err, mut warn) = (Vec::new(), Vec::new());
    if let Some(t) = s["key"]["expires"].as_str().and_then(crate::when::at) {
        if t <= now as i64 {
            err.push("the key has expired: sign in again".to_string());
        } else if t - (now as i64) < 7 * 86400 && s["key"]["renewable"] == false {
            warn.push("the key expires within 7 days and does not renew".to_string());
        }
    }
    if let Some(e) = s["rig"]["error"].as_str() {
        warn.push(format!("rigctld: {e}"));
    }
    for n in s["nodes"].as_array().into_iter().flatten() {
        let cs = n["callsign"].as_str().unwrap_or("?");
        let last = &n["lastHeartbeat"];
        if last["ok"] == false {
            err.push(format!(
                "{cs}: heartbeat failed: {}",
                last["error"].as_str().unwrap_or("?")
            ));
        }
        for w in last["warnings"].as_array().into_iter().flatten() {
            match w.as_str() {
                Some("frequency_unlisted") => {
                    warn.push(format!("{cs}: the dial frequency is not a listed channel"))
                }
                Some("declared_state_active") => {}
                Some(w) => warn.push(format!("{cs}: Atlas warns {w}")),
                None => {}
            }
        }
        if n["declaredActive"] == true {
            warn.push(format!("{cs}: marked down on Atlas"));
        }
    }
    match (err.is_empty(), warn.is_empty()) {
        (false, _) => {
            err.extend(warn);
            (Level::Error, err)
        }
        (true, false) => (Level::Warning, warn),
        (true, true) => (Level::Ok, vec!["heartbeats ok".into()]),
    }
}

/// What the tray knows about this machine, for the menu.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Host {
    /// The service unit exists (Linux systemd, system or --user).
    pub installed: bool,
    pub active: Option<bool>,
    pub enabled: Option<bool>,
    /// The tray starts at desktop login.
    pub login: bool,
    /// The config file and whether this user may write it.
    pub config: Option<(PathBuf, bool)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: &'static str,
    pub label: String,
    pub enabled: bool,
    /// Some for the two checkboxes.
    pub checked: Option<bool>,
}

/// The menu, exactly: Open GUI, Open config, Start/Stop/Restart service, Start on boot,
/// Start tray at login, Exit tray. The first label carries the state in words.
pub fn menu(h: &Host, lvl: Level) -> Vec<Item> {
    let item = |id, label: &str, enabled, checked| Item {
        id,
        label: label.to_string(),
        enabled,
        checked,
    };
    let running = h.active == Some(true);
    vec![
        item(
            "gui",
            &format!("Open GUI (beacon: {})", lvl.label()),
            true,
            None,
        ),
        item(
            "config",
            match &h.config {
                Some((_, false)) => "Open config (read-only for you)",
                _ => "Open config",
            },
            h.config.is_some(),
            None,
        ),
        item("start", "Start service", h.installed && !running, None),
        item("stop", "Stop service", h.installed && running, None),
        item("restart", "Restart service", h.installed && running, None),
        item(
            "boot",
            "Start on boot",
            h.installed,
            Some(h.enabled == Some(true)),
        ),
        item("login", "Start tray at login", true, Some(h.login)),
        item("exit", "Exit tray", true, None),
    ]
}

pub fn tooltip(lvl: Level, reasons: &[String]) -> String {
    let t = format!("openRMS Beacon: {}\n{}", lvl.label(), reasons.join("\n"));
    // Windows cuts tooltips at 127 characters.
    t.chars().take(120).collect()
}

/// A 32x32 RGBA icon whose shape alone tells the state: filled circle (ok), triangle
/// (warning), circle with a cross (error), hollow ring (not running).
pub fn icon_rgba(lvl: Level) -> Vec<u8> {
    const N: i32 = 32;
    let (r, g, b) = match lvl {
        Level::Ok => (0x2e, 0x9e, 0x44),
        Level::Warning => (0xe0, 0xa0, 0x00),
        Level::Error => (0xd0, 0x30, 0x30),
        Level::Stopped => (0x80, 0x80, 0x80),
    };
    let mut px = vec![0u8; (N * N * 4) as usize];
    for y in 0..N {
        for x in 0..N {
            let (dx, dy) = (x * 2 - N + 1, y * 2 - N + 1); // doubled offsets from the centre
            let d2 = dx * dx + dy * dy;
            let paint = match lvl {
                Level::Ok => d2 <= 28 * 28,
                Level::Stopped => (20 * 20..=28 * 28).contains(&d2),
                Level::Error => {
                    let cross = (dx - dy).abs() <= 5 || (dx + dy).abs() <= 5;
                    d2 <= 28 * 28 && !(cross && d2 <= 20 * 20)
                }
                // Apex at the top, base at the bottom.
                Level::Warning => (3..=28).contains(&y) && (x * 2 - N + 1).abs() <= (y - 3) * 2,
            };
            if paint {
                let i = ((y * N + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&[r, g, b, 0xff]);
            }
        }
    }
    px
}

// ------------------------------------------------------------------ start at login

/// Linux: whether the tray starts at login, from the per-user entry (which wins, per the XDG
/// autostart spec) or else the system-wide one `service install` writes.
pub fn login_enabled(user_entry: Option<&str>, system_entry: bool) -> bool {
    match user_entry {
        Some(t) => !t.lines().any(|l| l.trim() == "Hidden=true"),
        None => system_entry,
    }
}

/// Linux: the per-user entry for `want` (None: remove it).
pub fn login_entry(want: bool, system_entry: bool, bin: &Path) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        match (want, system_entry) {
            (true, _) => Some(crate::service::autostart_entry(bin, false)),
            (false, true) => Some(crate::service::autostart_entry(bin, true)),
            (false, false) => None,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (want, system_entry, bin);
        None
    }
}

#[cfg(target_os = "linux")]
fn autostart_paths() -> (PathBuf, PathBuf) {
    let conf = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_default();
    let name = crate::service::AUTOSTART;
    (
        conf.join("autostart").join(name),
        Path::new("/etc/xdg/autostart").join(name),
    )
}

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "openrms-beacon-tray";
/// `service install` starts the tray for every user (HKLM Run); a user turns that off for
/// themselves with this value (0), like Linux's Hidden=true.
#[cfg(windows)]
const OPT_KEY: &str = r"HKCU\Software\openrms-beacon";
#[cfg(windows)]
const OPT_VALUE: &str = "TrayAtLogin";

#[cfg(windows)]
fn reg_ok(args: &[&str]) -> bool {
    no_window(&mut Command::new("reg"))
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// (this user's Run entry, the machine's, this user opted out of the machine's).
#[cfg(windows)]
fn win_login_state() -> (bool, bool, bool) {
    (
        reg_ok(&["query", RUN_KEY, "/v", RUN_VALUE]),
        reg_ok(&["query", crate::winplan::RUN_KEY, "/v", RUN_VALUE]),
        reg_ok(&["query", OPT_KEY, "/v", OPT_VALUE]),
    )
}

/// Started by the machine-wide entry for a user who turned it off: don't stay.
#[cfg(windows)]
fn opted_out() -> bool {
    let (user, machine, opt_out) = win_login_state();
    machine && opt_out && !user
}

fn login_get() -> bool {
    #[cfg(target_os = "linux")]
    {
        let (user, system) = autostart_paths();
        login_enabled(
            std::fs::read_to_string(user).ok().as_deref(),
            system.exists(),
        )
    }
    #[cfg(windows)]
    {
        let (user, machine, opt_out) = win_login_state();
        user || (machine && !opt_out)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    false
}

fn login_set(want: bool) -> std::io::Result<()> {
    let bin = std::env::current_exe()?;
    #[cfg(target_os = "linux")]
    {
        let (user, system) = autostart_paths();
        match login_entry(want, system.exists(), &bin) {
            Some(t) => {
                std::fs::create_dir_all(user.parent().unwrap_or(Path::new(".")))?;
                std::fs::write(&user, t)
            }
            None => match std::fs::remove_file(&user) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }
    #[cfg(windows)]
    {
        let cmd = format!("\"{}\" tray --autostart", bin.display());
        let (_, machine, _) = win_login_state();
        // shortcut: a user entry from before a machine-wide install still starts a second
        // tray; turning it off here removes it.
        let ok = match (want, machine) {
            (true, true) => {
                reg_ok(&["delete", OPT_KEY, "/v", OPT_VALUE, "/f"]);
                true
            }
            (true, false) => reg_ok(&[
                "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &cmd, "/f",
            ]),
            (false, m) => {
                reg_ok(&["delete", RUN_KEY, "/v", RUN_VALUE, "/f"]);
                !m || reg_ok(&[
                    "add",
                    OPT_KEY,
                    "/v",
                    OPT_VALUE,
                    "/t",
                    "REG_DWORD",
                    "/d",
                    "0",
                    "/f",
                ])
            }
        };
        if ok {
            Ok(())
        } else {
            Err(std::io::Error::other("reg failed"))
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (want, bin);
        Ok(())
    }
}

// ------------------------------------------------------------------ the machine

/// Windows: start a child without a console window of its own.
fn no_window(c: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// Open a file or address with the desktop's handler.
pub fn open_path(p: &str) {
    let r = if cfg!(windows) {
        Command::new("explorer").arg(p).spawn()
    } else {
        Command::new("xdg-open").arg(p).spawn()
    };
    if let Err(e) = r {
        eprintln!("can't open {p}: {e}");
    }
}

fn writable(p: &Path) -> bool {
    // Opening for write without truncating changes nothing.
    std::fs::OpenOptions::new().write(true).open(p).is_ok()
}

fn probe_host(snap: Option<&Value>, cli: Option<&PathBuf>, login: bool) -> Host {
    let config = snap
        .and_then(|s| s["config"].as_str().map(PathBuf::from))
        .or_else(|| crate::config::find(cli.cloned()).ok())
        .filter(|p| p.exists())
        .map(|p| {
            let w = writable(&p);
            (p, w)
        });
    #[cfg(target_os = "linux")]
    let (installed, enabled, active) = crate::service::unit_state(crate::service::has_user_unit());
    #[cfg(windows)]
    let (installed, enabled, active) = crate::winsvc::state();
    #[cfg(not(any(target_os = "linux", windows)))]
    let (installed, enabled, active) = (false, None, None);
    Host {
        installed,
        active,
        enabled,
        login,
        config,
    }
}

/// systemctl on a thread: it may wait on a polkit prompt.
fn service(verb: &'static str) {
    #[cfg(target_os = "linux")]
    std::thread::spawn(move || {
        let user = crate::service::has_user_unit();
        if crate::service::control(verb, user, false) != 0 {
            eprintln!("systemctl {verb} failed");
        }
    });
    // Start/stop: any local user (the service's SDDL); start at boot: UAC.
    #[cfg(windows)]
    std::thread::spawn(move || match verb {
        "enable" | "disable" => crate::winsvc::control_elevated(verb),
        _ => {
            if crate::winsvc::control(verb, false) != 0 {
                eprintln!("service {verb} failed");
            }
        }
    });
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = verb;
}

/// The `gui` child: one at a time; asking again focuses the open window (over its stdin).
#[derive(Default)]
struct GuiChild(Option<Child>);

impl GuiChild {
    fn open(&mut self, cli: Option<&PathBuf>) {
        use std::io::Write;
        if let Some(c) = &mut self.0 {
            if matches!(c.try_wait(), Ok(None)) {
                if let Some(i) = c.stdin.as_mut() {
                    let _ = writeln!(i, "focus");
                }
                return;
            }
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let mut cmd = Command::new(exe);
        if let Some(c) = cli {
            cmd.arg("--config").arg(c);
        }
        no_window(&mut cmd);
        match cmd.arg("gui").stdin(Stdio::piped()).spawn() {
            Ok(c) => self.0 = Some(c),
            Err(e) => eprintln!("can't start the window: {e}"),
        }
    }
}

// ------------------------------------------------------------------ the loop

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

enum Entry {
    Plain(MenuItem),
    Check(CheckMenuItem),
}

struct Tray {
    cli: Option<PathBuf>,
    icon: TrayIcon,
    entries: Vec<(&'static str, Entry)>,
    gui: GuiChild,
    host: Host,
    shown: Option<(Level, String)>,
    last: Option<Instant>,
    login: Option<bool>,
}

fn icon(lvl: Level) -> Option<Icon> {
    Icon::from_rgba(icon_rgba(lvl), 32, 32).ok()
}

impl Tray {
    fn new(cli: Option<PathBuf>) -> anyhow::Result<Tray> {
        let root = Menu::new();
        let mut entries = Vec::new();
        for it in menu(&Host::default(), Level::Stopped) {
            let e = match it.checked {
                Some(c) => {
                    let m = CheckMenuItem::with_id(it.id, &it.label, it.enabled, c, None);
                    root.append(&m)?;
                    Entry::Check(m)
                }
                None => {
                    let m = MenuItem::with_id(it.id, &it.label, it.enabled, None);
                    root.append(&m)?;
                    Entry::Plain(m)
                }
            };
            entries.push((it.id, e));
        }
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(root))
            .with_tooltip("openRMS Beacon")
            .with_icon(icon(Level::Stopped).ok_or_else(|| anyhow::anyhow!("icon"))?)
            .build()?;
        Ok(Tray {
            cli,
            icon,
            entries,
            gui: GuiChild::default(),
            host: Host::default(),
            shown: None,
            last: None,
            login: None,
        })
    }

    /// Menu clicks, and every few seconds the status. False: exit.
    fn tick(&mut self) -> bool {
        while let Ok(e) = MenuEvent::receiver().try_recv() {
            match e.id.0.as_str() {
                "gui" => self.gui.open(self.cli.as_ref()),
                "config" => {
                    if let Some((p, _)) = &self.host.config {
                        open_path(&p.display().to_string());
                    }
                }
                "start" => service("start"),
                "stop" => service("stop"),
                "restart" => service("restart"),
                // Disabling only stops the start at boot; a running service keeps running.
                "boot" if self.host.enabled == Some(true) => service("disable"),
                "boot" => service("enable"),
                "login" => {
                    if let Err(e) = login_set(!self.host.login) {
                        eprintln!("start tray at login: {e}");
                    }
                    self.login = None; // ask again (Windows: one `reg query`, not every poll)
                }
                "exit" => return false,
                _ => {}
            }
            self.last = None; // show the effect soon
        }
        if self.last.is_some_and(|t| t.elapsed() < POLL) {
            return true;
        }
        self.last = Some(Instant::now());
        let snap = crate::ipc::request("status", Value::Null).ok();
        let login = *self.login.get_or_insert_with(login_get);
        self.host = probe_host(snap.as_ref(), self.cli.as_ref(), login);
        let (lvl, why) = level(snap.as_ref(), self.host.active, crate::unix_now());
        for it in menu(&self.host, lvl) {
            match self
                .entries
                .iter()
                .find(|(id, _)| *id == it.id)
                .map(|(_, e)| e)
            {
                Some(Entry::Plain(m)) => {
                    m.set_text(&it.label);
                    m.set_enabled(it.enabled);
                }
                Some(Entry::Check(m)) => {
                    m.set_text(&it.label);
                    m.set_enabled(it.enabled);
                    m.set_checked(it.checked == Some(true));
                }
                None => {}
            }
        }
        let tip = tooltip(lvl, &why);
        if self.shown.as_ref() != Some(&(lvl, tip.clone())) {
            let _ = self.icon.set_icon(icon(lvl));
            let _ = self.icon.set_tooltip(Some(&tip));
            self.shown = Some((lvl, tip));
        }
        true
    }
}

/// Linux: is anything showing StatusNotifier icons (KDE, waybar, quickshell, the GNOME
/// AppIndicator extension...)?
#[cfg(target_os = "linux")]
pub fn watcher_present() -> bool {
    use gtk::gio;
    use gtk::glib::{ToVariant, VariantTy};
    let Ok(c) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
        return false;
    };
    c.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameHasOwner",
        Some(&("org.kde.StatusNotifierWatcher",).to_variant()),
        Some(VariantTy::new("(b)").unwrap()),
        gio::DBusCallFlags::NONE,
        2000,
        gio::Cancellable::NONE,
    )
    .ok()
    .and_then(|v| v.get::<(bool,)>())
    .is_some_and(|(b,)| b)
}

/// `autostart`: started at login (the autostart entry passes --autostart). Then a desktop
/// without a tray gets nothing at all, rather than a window at every login.
pub fn run(cli: Option<PathBuf>, autostart: bool) -> anyhow::Result<()> {
    #[cfg(windows)]
    if autostart && opted_out() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        // At login the panel may register its watcher a little after we start.
        let t0 = Instant::now();
        while !watcher_present() {
            if !autostart || t0.elapsed() > Duration::from_secs(15) {
                eprintln!(
                    "no system tray here (no StatusNotifier watcher). On GNOME, install the \
                     \"AppIndicator and KStatusNotifierItem Support\" extension.{}",
                    if autostart {
                        ""
                    } else {
                        " Opening the window instead."
                    }
                );
                return if autostart {
                    Ok(())
                } else {
                    crate::gui::run(cli)
                };
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        gtk::init()?;
        // libappindicator-sys panics when it can't load the library: catch that, quietly.
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let made = std::panic::catch_unwind(|| Tray::new(cli.clone()));
        std::panic::set_hook(hook);
        let tray = match made {
            Ok(t) => t?,
            Err(_) => {
                eprintln!(
                    "the tray icon needs libayatana-appindicator3 (Debian/Ubuntu: apt install \
                     libayatana-appindicator3-1; Arch: pacman -S libayatana-appindicator).{}",
                    if autostart {
                        ""
                    } else {
                        " Opening the window instead."
                    }
                );
                return if autostart {
                    Ok(())
                } else {
                    crate::gui::run(cli)
                };
            }
        };
        let tray = std::rc::Rc::new(std::cell::RefCell::new(tray));
        gtk::glib::timeout_add_local(Duration::from_millis(100), move || {
            if tray.borrow_mut().tick() {
                gtk::glib::ControlFlow::Continue
            } else {
                gtk::main_quit();
                gtk::glib::ControlFlow::Break
            }
        });
        gtk::main();
        Ok(())
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
        };
        let _ = autostart;
        // A console program: started from the Run key it gets a console window; drop it.
        unsafe { windows_sys::Win32::System::Console::FreeConsole() };
        let mut tray = Tray::new(cli)?;
        loop {
            // The tray icon's window lives on this thread: pump its messages.
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if !tray.tick() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (cli, autostart);
        anyhow::bail!("the tray runs on Linux and Windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snap() -> Value {
        json!({
            "key": {"expires": "2027-01-08T12:00:00Z", "renewable": true},
            "rig": {"error": null},
            "nodes": [{"callsign": "N0CALL-10", "declaredActive": false,
                       "lastHeartbeat": {"ok": true, "warnings": []}}],
        })
    }
    fn now() -> u64 {
        crate::when::at("2026-12-09T12:00:00Z").unwrap() as u64
    }

    #[test]
    fn levels_with_reasons() {
        assert_eq!(level(None, None, now()).0, Level::Stopped);
        assert_eq!(level(None, Some(false), now()).0, Level::Stopped);
        let (l, why) = level(None, Some(true), now());
        assert_eq!(l, Level::Warning);
        assert!(why[0].contains("join the openrms-beacon group"), "{why:?}");
        assert_eq!(
            level(Some(&snap()), Some(true), now()),
            (Level::Ok, vec!["heartbeats ok".into()])
        );
        let mut s = snap();
        s["nodes"][0]["lastHeartbeat"]["warnings"] = json!(["frequency_unlisted"]);
        s["nodes"][0]["declaredActive"] = json!(true);
        s["rig"]["error"] = json!("connection refused");
        let (l, why) = level(Some(&s), None, now());
        assert_eq!(l, Level::Warning);
        assert_eq!(why.len(), 3, "{why:?}");
        assert!(why.iter().any(|w| w.contains("not a listed channel")));
        assert!(why.iter().any(|w| w.contains("marked down")));
        s["nodes"][0]["lastHeartbeat"]["ok"] = json!(false);
        s["nodes"][0]["lastHeartbeat"]["error"] = json!("timeout");
        let (l, why) = level(Some(&s), None, now());
        assert_eq!(l, Level::Error);
        assert!(why[0].contains("heartbeat failed: timeout"), "errors first");
        let mut s = snap();
        s["key"]["expires"] = json!("2026-12-01T00:00:00Z");
        assert_eq!(level(Some(&s), None, now()).0, Level::Error);
        let tip = tooltip(Level::Warning, &["a".repeat(200)]);
        assert!(tip.starts_with("openRMS Beacon: Warning\n") && tip.chars().count() <= 120);
    }

    #[test]
    fn menu_follows_the_host() {
        let ids: Vec<_> = menu(&Host::default(), Level::Ok)
            .iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(
            ids,
            [
                "gui", "config", "start", "stop", "restart", "boot", "login", "exit"
            ]
        );
        let get = |h: &Host, id: &str| menu(h, Level::Ok).into_iter().find(|i| i.id == id).unwrap();
        // Not installed: no service controls; the rest works.
        let none = Host::default();
        for id in ["start", "stop", "restart", "boot", "config"] {
            assert!(!get(&none, id).enabled, "{id}");
        }
        assert!(get(&none, "gui").enabled && get(&none, "exit").enabled);
        // Installed and stopped: only Start; enabled at boot shows checked.
        let stopped = Host {
            installed: true,
            active: Some(false),
            enabled: Some(true),
            login: true,
            config: Some(("/etc/openrms-beacon/beacon.toml".into(), false)),
        };
        assert!(get(&stopped, "start").enabled);
        assert!(!get(&stopped, "stop").enabled && !get(&stopped, "restart").enabled);
        assert_eq!(get(&stopped, "boot").checked, Some(true));
        assert_eq!(get(&stopped, "login").checked, Some(true));
        assert_eq!(
            get(&stopped, "config").label,
            "Open config (read-only for you)"
        );
        let running = Host {
            active: Some(true),
            enabled: Some(false),
            config: Some(("/x".into(), true)),
            ..stopped
        };
        assert!(!get(&running, "start").enabled);
        assert!(get(&running, "stop").enabled && get(&running, "restart").enabled);
        assert_eq!(get(&running, "boot").checked, Some(false));
        assert_eq!(get(&running, "config").label, "Open config");
        assert_eq!(
            menu(&running, Level::Warning)[0].label,
            "Open GUI (beacon: Warning)"
        );
    }

    #[test]
    fn icons_differ_by_shape() {
        let all = [Level::Ok, Level::Warning, Level::Error, Level::Stopped];
        let masks: Vec<Vec<bool>> = all
            .iter()
            .map(|l| icon_rgba(*l).chunks(4).map(|p| p[3] != 0).collect())
            .collect();
        for (i, m) in masks.iter().enumerate() {
            assert_eq!(m.len(), 32 * 32);
            assert!(
                m.iter().filter(|b| **b).count() > 100,
                "{:?} visible",
                all[i]
            );
            for (j, n) in masks.iter().enumerate().skip(i + 1) {
                assert_ne!(m, n, "{:?} and {:?} share a shape", all[i], all[j]);
            }
        }
    }

    #[test]
    fn start_at_login_entries() {
        let bin = Path::new("/usr/local/bin/openrms-beacon");
        assert!(!login_enabled(None, false));
        assert!(
            login_enabled(None, true),
            "the system-wide entry from service install"
        );
        let hidden = "[Desktop Entry]\nHidden=true\n";
        assert!(
            !login_enabled(Some(hidden), true),
            "the user's own entry wins"
        );
        assert!(login_enabled(Some("[Desktop Entry]\n"), false));
        if cfg!(target_os = "linux") {
            let on = login_entry(true, false, bin).unwrap();
            assert!(
                on.contains("Exec=\"/usr/local/bin/openrms-beacon\" tray")
                    && login_enabled(Some(&on), false)
            );
            let off = login_entry(false, true, bin).unwrap();
            assert!(
                !login_enabled(Some(&off), true),
                "turning off a system entry hides it"
            );
            assert_eq!(
                login_entry(false, false, bin),
                None,
                "else just remove ours"
            );
        }
    }
}
