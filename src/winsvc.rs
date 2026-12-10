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

pub const NAME: &str = "openrms-beacon";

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
