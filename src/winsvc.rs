//! The Windows service: `run --service`, started by the service manager (installed by
//! `service install`). Everything Windows-only about running as a service is here; the beacon
//! itself is `crate::run`, the same as a foreground `run`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

use crate::winplan::NAME;

static CONFIG: OnceLock<Option<PathBuf>> = OnceLock::new();
static STOP: AtomicBool = AtomicBool::new(false);

/// Hand this process to the service manager; returns when the service has stopped.
pub fn dispatch(config: Option<PathBuf>) -> anyhow::Result<()> {
    let _ = CONFIG.set(config);
    service_dispatcher::start(NAME, ffi_service_main).map_err(|e| {
        anyhow::anyhow!("not started by the Windows service manager ({e}); use `run` instead")
    })
}

define_windows_service!(ffi_service_main, service_main);

fn status(state: ServiceState, exit: u32) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        // A service-specific code: a config or key problem the service manager must not loop
        // on (recovery restarts only a process that dies without reporting STOPPED).
        exit_code: if exit == 0 {
            ServiceExitCode::Win32(0)
        } else {
            ServiceExitCode::ServiceSpecific(exit)
        },
        checkpoint: 0,
        wait_hint: Duration::from_secs(if state == ServiceState::StopPending {
            10
        } else {
            0
        }),
        process_id: None,
    }
}

fn service_main(_args: Vec<OsString>) {
    let handler = |c| match c {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            STOP.store(true, Ordering::Relaxed);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(h) = service_control_handler::register(NAME, handler) else {
        return;
    };
    // RUNNING before anything that can wait on the network.
    let _ = h.set_service_status(status(ServiceState::Running, 0));
    if let Some(dir) = std::env::var_os("ProgramData").map(PathBuf::from) {
        let logs = dir.join("openrms-beacon").join("logs");
        if std::fs::create_dir_all(&logs).is_ok() {
            *crate::LOG_FILE.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(logs.join("beacon.log"));
        }
    }
    let cfg = CONFIG.get().cloned().flatten();
    let r = crate::run(cfg, &STOP, true);
    let _ = h.set_service_status(status(ServiceState::StopPending, 0));
    let exit = match r {
        Ok(()) => 0,
        Err(e) => {
            crate::log_line(format!("{} error: {e:#}", crate::utc_now()));
            1
        }
    };
    let _ = h.set_service_status(status(ServiceState::Stopped, exit));
}

// ------------------------------------------------------------------ install and control

use crate::svcplan::{EXIT_FAILED, EXIT_NOT_RUNNING, EXIT_OK, EXIT_REFUSED};
use crate::winplan::{Layout, Probe, Step};
use std::process::Command;
use std::time::Instant;
use windows_service::service::{ServiceAccess, ServiceStartType};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

/// Installed, start at boot, running: the service as the service manager sees it.
pub fn state() -> (bool, Option<bool>, Option<bool>) {
    let (installed, auto, st) = raw_state();
    (installed, auto, st.map(|s| s == ServiceState::Running))
}

fn raw_state() -> (bool, Option<bool>, Option<ServiceState>) {
    let Ok(m) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) else {
        return (false, None, None);
    };
    let Ok(s) = m.open_service(
        NAME,
        ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG,
    ) else {
        return (false, None, None);
    };
    let auto = s
        .query_config()
        .ok()
        .map(|c| c.start_type == ServiceStartType::AutoStart);
    let st = s.query_status().ok().map(|st| st.current_state);
    (true, auto, st)
}

fn bin_path() -> Option<String> {
    let m = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
    let s = m.open_service(NAME, ServiceAccess::QUERY_CONFIG).ok()?;
    Some(s.query_config().ok()?.executable_path.display().to_string())
}

/// Poll until the service is STOPPED (`want` false; STOP_PENDING is not stopped) or RUNNING
/// and still running 2 s later (`want` true: RUNNING is reported before the config is read, and
/// a config or key error stops it right after), or the time is up.
fn wait_for(want: bool, secs: u64) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    let mut running_since: Option<Instant> = None;
    loop {
        let (installed, _, st) = raw_state();
        if !want && (!installed || st == Some(ServiceState::Stopped)) {
            return true;
        }
        if want && st == Some(ServiceState::Running) {
            let t = *running_since.get_or_insert_with(Instant::now);
            if t.elapsed() >= Duration::from_secs(2) {
                return true;
            }
        } else {
            running_since = None;
        }
        if Instant::now() > until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// stdout of a command that succeeded.
fn output(cmd: &str, args: &[&str]) -> Option<String> {
    // Started from PowerShell 7, Windows PowerShell inherits a PSModulePath it can't load
    // Get-Acl from (the ACL probe came back empty in CI): let it use its own.
    let o = Command::new(cmd)
        .args(args)
        .env_remove("PSModulePath")
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn sddl_of(p: &std::path::Path) -> Option<String> {
    if !p.is_dir() {
        return None;
    }
    let lit = p.display().to_string().replace('\'', "''");
    output(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("(Get-Acl -LiteralPath '{lit}').Sddl"),
        ],
    )
    .map(|s| s.trim().to_string())
}

/// A REG_SZ value from `reg query`.
fn reg_value(key: &str, value: &str) -> Option<String> {
    let out = output("reg", &["query", key, "/v", value])?;
    out.lines().find_map(|l| {
        let mut it = l.trim().splitn(3, "    ");
        (it.next()? == value).then_some(())?;
        it.next()?;
        Some(it.next()?.trim().to_string())
    })
}

pub struct Windows;

impl crate::winplan::System for Windows {
    fn probe(&self, l: &Layout) -> Probe {
        let (installed, auto_start, running) = state();
        let path = reg_value(
            r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            "Path",
        )
        .unwrap_or_default();
        let bin_dir = l.bin_dir.display().to_string();
        Probe {
            installed,
            running: running == Some(true),
            auto_start,
            bin_path: bin_path(),
            data_sddl: sddl_of(&l.data),
            private_sddl: sddl_of(&l.private),
            tray_run: reg_value(crate::winplan::RUN_KEY, "openrms-beacon-tray"),
            on_path: path
                .split(';')
                .any(|p| p.trim_end_matches('\\').eq_ignore_ascii_case(&bin_dir)),
            running_from_bin_dir: std::env::current_exe().is_ok_and(|e| e.starts_with(&l.bin_dir)),
        }
    }

    fn is_admin(&self) -> bool {
        is_admin()
    }

    fn run(&self, s: &Step) -> Result<(), String> {
        match s {
            Step::Run(a) => {
                let start = a.get(1).is_some_and(|v| v == "start");
                let mut tries = 0;
                let o = loop {
                    let o = Command::new(&a[0])
                        .args(&a[1..])
                        .output()
                        .map_err(|e| format!("{}: {e}", a[0]))?;
                    // sc start right after a stop can still see the old process: try again.
                    tries += 1;
                    if o.status.success() || !start || tries >= 5 {
                        break o;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                };
                if o.status.success() {
                    return Ok(());
                }
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                let last = text.lines().map(str::trim).rfind(|l| !l.is_empty());
                Err(format!(
                    "{} {}: {} {}",
                    a[0],
                    a.get(1).map(String::as_str).unwrap_or(""),
                    o.status,
                    last.unwrap_or("")
                ))
            }
            Step::WaitStopped => wait_for(false, 30)
                .then_some(())
                .ok_or_else(|| format!("{NAME} did not stop within 30 s")),
            Step::Later(a) => {
                use std::os::windows::process::CommandExt;
                // cmd.exe doesn't understand Rust's \" escaping: hand it the line as written.
                Command::new(&a[0])
                    .raw_arg(a[1..].join(" "))
                    .creation_flags(0x0000_0008 | 0x0800_0000) // DETACHED_PROCESS | CREATE_NO_WINDOW
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| format!("{}: {e}", a[0]))
            }
            _ => Ok(()),
        }
    }

    fn running_now(&self) -> Option<bool> {
        Some(wait_for(true, 15))
    }
}

/// Whether we may create services: exactly what install needs (an elevated administrator).
pub fn is_admin() -> bool {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CREATE_SERVICE).is_ok()
}

/// start, stop, restart (any interactive user: the service's SDDL), enable, disable
/// (administrators: start type auto or demand; disable doesn't stop it); status.
pub fn control(verb: &str, json_out: bool) -> i32 {
    use crate::winplan::System;
    let (installed, auto, running) = state();
    if verb == "status" {
        if json_out {
            println!(
                "{}",
                serde_json::json!({"service": NAME, "installed": installed, "enabled": auto, "active": running})
            );
        } else {
            println!(
                "{NAME}: {}, {}, {}",
                if installed {
                    "installed"
                } else {
                    "not installed"
                },
                if auto == Some(true) {
                    "starts at boot"
                } else {
                    "starts on demand"
                },
                if running == Some(true) {
                    "running"
                } else {
                    "not running"
                }
            );
        }
        return if running == Some(true) {
            EXIT_OK
        } else {
            EXIT_NOT_RUNNING
        };
    }
    if !installed {
        eprintln!(
            "{NAME} is not installed: run `openrms-beacon service install` as an administrator"
        );
        return EXIT_NOT_RUNNING;
    }
    if matches!(verb, "enable" | "disable") && !is_admin() {
        eprintln!(
            "`service {verb}` changes how Windows starts the service: run it as an administrator"
        );
        return EXIT_REFUSED;
    }
    // Already where asked: nothing to do (sc.exe would fail with 1056 / 1062).
    let steps = match (verb, running == Some(true)) {
        ("start", true) => return EXIT_OK,
        ("stop", false) => return EXIT_OK,
        ("restart", false) => crate::winplan::control_steps("start"),
        _ => crate::winplan::control_steps(verb),
    };
    let Some(steps) = steps else {
        eprintln!("unknown verb {verb}");
        return EXIT_REFUSED;
    };
    for s in &steps {
        if let Err(e) = Windows.run(s) {
            eprintln!("{e}");
            return EXIT_FAILED;
        }
    }
    if matches!(verb, "start" | "restart") && !wait_for(true, 15) {
        eprintln!("{NAME} did not start; see %ProgramData%\\openrms-beacon\\logs\\beacon.log");
        return EXIT_NOT_RUNNING;
    }
    EXIT_OK
}

/// The tray's "Start on boot": the start type needs an administrator, so ask Windows (UAC)
/// to run our own `service enable|disable` elevated.
pub fn control_elevated(verb: &str) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let lit = exe.display().to_string().replace('\'', "''");
    let r = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &format!(
                "Start-Process -Verb RunAs -WindowStyle Hidden -Wait -FilePath '{lit}' -ArgumentList 'service','{verb}'"
            ),
        ])
        .status();
    if let Err(e) = r {
        eprintln!("can't ask for an administrator: {e}");
    }
}
