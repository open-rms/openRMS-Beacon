//! openrms-beacon: tells openRMS Atlas what an RMS gateway is doing (heartbeats), reading the
//! dial frequency from rigctld read-only. Design: docs/PLAN.md.

// shortcut: the control socket (and what only it uses) is Unix-only until the Windows control phase;
// Linux clippy still catches real dead code. Drop this when Windows gets its socket.
#![cfg_attr(not(unix), allow(dead_code))]

macro_rules! log {
    ($($t:tt)*) => { crate::log_line(format!("{} {}", crate::utc_now(), format_args!($($t)*))) };
}

mod atlas;
mod channels;
mod config;
mod daemon;
mod detect;
#[cfg(feature = "gui")]
mod gui;
mod ipc;
mod keys;
mod rig;
#[cfg(target_os = "linux")]
mod service;
#[cfg(any(target_os = "linux", windows, test))]
mod svcplan;
#[cfg(feature = "gui")]
mod tray;
#[cfg(feature = "tui")]
mod tui;
mod when;
#[cfg(any(windows, test))]
mod winplan;
#[cfg(windows)]
mod winsvc;

use anyhow::{Result, bail};
use atlas::{Client, Fail};
use clap::{Parser, Subcommand};
use config::Config;
use daemon::Beacon;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The last log lines, for `logs` (logs.tail).
static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
const LOG_KEEP: usize = 1000;

/// Also append the log here (the Windows service, which has no stderr).
static LOG_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Log to stderr and keep the line for `logs`. Callers never pass a key or token.
fn log_line(line: String) {
    eprintln!("{line}");
    if let Some(p) = LOG_FILE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        append_log(p, &line);
    }
    let mut l = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if l.len() >= LOG_KEEP {
        l.pop_front();
    }
    l.push_back(line);
}

/// One line to the log file, which is kept under 1 MiB (the previous one stays as `.1`).
fn append_log(p: &Path, line: &str) {
    use std::io::Write;
    if std::fs::metadata(p).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::rename(p, p.with_extension("log.1"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
    {
        let _ = writeln!(f, "{line}");
    }
}

fn log_tail(n: usize) -> Vec<String> {
    let l = LOG.lock().unwrap_or_else(|e| e.into_inner());
    l.iter().skip(l.len().saturating_sub(n)).cloned().collect()
}

/// Exit code when no beacon daemon answers on the control socket.
const EXIT_NO_DAEMON: i32 = 3;

#[derive(Parser)]
#[command(
    version,
    about = "Heartbeats an RMS gateway's live state to openRMS Atlas"
)]
struct Cli {
    /// Config file (default: OPENRMS_BEACON_CONFIG, then the per-OS location)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run in the foreground, logging to stderr
    Run {
        /// Started by the Windows service manager (installed by `service install`)
        #[arg(long, hide = true)]
        service: bool,
    },
    /// Check config, key, rigctld and Atlas without sending a heartbeat
    Check,
    /// Sign in with openRMS Accounts (device code) and save a new Atlas key to key_file
    Login {
        /// Only print the address and code (the default; no browser is ever opened)
        #[arg(long)]
        no_browser: bool,
    },
    /// The running beacon's state; or declare the gateway down/offline, or back ok
    #[command(
        long_about = "Without an argument: the running beacon's state and, per node, how \
Atlas lists it (online/listed/stale/offline, and any declared state).

`status down` (maintenance) or `status offline` marks the gateway down on Atlas until --until \
(default 72 hours, at most 30 days; send it again to renew). `status ok` clears it. An openRMS \
listing leaves the Winlink-compatible feed (Pat's list) while marked. A claimed Winlink listing \
leaves that feed only if your callsign is verified; otherwise the mark shows on the openRMS site \
only. Needs a key with gateways:write (`openrms-beacon login` makes one). At most 30 changes per \
hour per key."
    )]
    Status {
        /// down (maintenance), offline, or ok (clear); none: show the state
        #[arg(value_parser = ["down", "offline", "ok"])]
        declare: Option<String>,
        /// One line of plain text shown on Atlas, at most 200 characters
        #[arg(long)]
        note: Option<String>,
        /// When it ends: 2026-12-12 (end of that local day), 2026-12-12T18:00 (local),
        /// 2026-12-12T18:00:00Z / +02:00, or 6h, 3d. Default: 72 h. At most 30 days.
        #[arg(long)]
        until: Option<String>,
        /// The node's callsign (default: the first [[node]])
        #[arg(long)]
        node: Option<String>,
        /// Print the raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Full-screen terminal view of the running beacon (status, channels, log, declare, config)
    #[cfg(feature = "tui")]
    #[command(
        long_about = "A keyboard-driven terminal view of the running beacon, over its control \
socket (like status, logs and config; it never reads the key). Screens: Status, Channels, Log, \
Declare state, Config. Works over SSH. When stdout is not a terminal it prints `status` instead."
    )]
    Tui,
    /// The tray icon: status at a glance, the window, the config and the service (desktop)
    #[cfg(feature = "gui")]
    Tray {
        /// Started at desktop login: without a system tray, exit quietly instead of opening
        /// the window
        #[arg(long)]
        autostart: bool,
    },
    /// The window: status, channels, log, declare state, config, sign in (desktop)
    #[cfg(feature = "gui")]
    Gui,
    /// The running beacon's recent log lines
    Logs {
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: u64,
    },
    /// Make the running beacon re-read its config and key
    Reload,
    /// Show or change the running beacon's config (validated, saved atomically, reloaded)
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// List, add, edit or remove channels, or sync them with Atlas (pull / push)
    #[command(
        long_about = "Channels without editing the TOML: the change goes through the \
running beacon (validated, saved atomically with the old file kept as .bak, reloaded), or straight \
to the config file when no beacon runs. Comments in the file are not kept.

`pull` copies Atlas's channel list into the config and `push` sends the config's to Atlas; both \
show the change first and do nothing without --yes. Pull never removes a config row and push \
never removes an Atlas channel. A claimed Winlink listing's channels can be pulled, not pushed. \
See docs/channels.md."
    )]
    Channels {
        #[command(subcommand)]
        cmd: ChannelsCmd,
    },
    /// Install, remove or control the background service (Linux systemd; never prompts)
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Install or update the service: user, dirs, config, key, unit, polkit rule; then start it.
    /// Idempotent. Exit codes: 0 done, 1 failed, 2 refused, 3 installed but not running.
    /// The global --config <file> is the config to install.
    Install(InstallArgs),
    /// Stop and remove the service (--purge: also config, key, binary and the system user)
    Uninstall {
        #[arg(long)]
        yes: bool,
        /// The systemd user service instead of the system one
        #[arg(long)]
        user: bool,
        #[arg(long)]
        purge: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        /// Act on files under this directory, run no commands (testing)
        #[arg(long)]
        root: Option<PathBuf>,
    },
    Start(Unit),
    Stop(Unit),
    Restart(Unit),
    Enable(Unit),
    Disable(Unit),
    /// Installed, enabled, running? (exit 3 when not running)
    Status {
        #[arg(long)]
        user: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Args)]
struct Unit {
    /// The systemd user service instead of the system one
    #[arg(long)]
    user: bool,
}

#[derive(clap::Args)]
struct InstallArgs {
    /// Make changes (without it only --dry-run works; nothing ever prompts)
    #[arg(long)]
    yes: bool,
    /// A systemd user service in ~/.config instead of the system service (no root needed)
    #[arg(long)]
    user: bool,
    /// The node's callsign with SSID, e.g. N0CALL-10 (needed for a new config)
    #[arg(long)]
    callsign: Option<String>,
    #[arg(long)]
    atlas_url: Option<String>,
    /// rigctld host:port
    #[arg(long)]
    rigctld: Option<String>,
    /// Install this pre-minted ormk_ key (copied 0600, owned by the service user)
    #[arg(long, conflicts_with = "key_from_env")]
    key_file: Option<PathBuf>,
    /// Read the key from this environment variable (never pass a key as an argument)
    #[arg(long, value_name = "VAR")]
    key_from_env: Option<String>,
    /// Don't start or restart the service
    #[arg(long)]
    no_start: bool,
    /// Enable at boot (the default)
    #[arg(long, overrides_with = "no_enable")]
    enable: bool,
    #[arg(long)]
    no_enable: bool,
    /// Don't start the tray at desktop login (gui builds; the headless build never does)
    #[arg(long)]
    no_gui_autostart: bool,
    /// Print every action, change nothing
    #[arg(long)]
    dry_run: bool,
    /// One JSON object on stdout (never contains the key)
    #[arg(long)]
    json: bool,
    /// Install under this directory and run no commands (testing)
    #[arg(long)]
    root: Option<PathBuf>,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the config file
    Get,
    /// Set one value, e.g. `config set beacon.report_frequency true`
    Set {
        /// Dotted key: beacon.report_frequency, detect.enabled, node.0.channel.0.host
        key: String,
        /// A JSON value (true, 60, "text"); anything else is taken as a string
        value: String,
    },
}

#[derive(Subcommand)]
enum ChannelsCmd {
    /// The config's channels, numbered (and, with sync_channels = pull, Atlas's others)
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add a channel, e.g. `channels add --modem vara-hf --variant 2300 --frequency 14.110`
    Add(ChanArgs),
    /// Change channel N (from `channels list`); give only what changes, `-` clears a field
    Edit {
        n: usize,
        #[command(flatten)]
        args: ChanArgs,
    },
    /// Remove channel N (from `channels list`) from the config (never from Atlas)
    Remove { n: usize },
    /// Atlas's channels into the config: shows the change; --yes writes it
    Pull {
        #[arg(long)]
        yes: bool,
    },
    /// The config's channels to Atlas: shows the change; --yes sends it
    Push {
        #[arg(long)]
        yes: bool,
    },
}

#[derive(clap::Args)]
struct ChanArgs {
    /// Atlas modem id: vara-hf, vara-fm, ardop, packet, pactor, mercury, ... (modes.md)
    #[arg(long)]
    modem: Option<String>,
    /// The modem's variant, e.g. 500, 2300, 2750 for VARA HF; NARROW or WIDE for VARA FM
    #[arg(long)]
    variant: Option<String>,
    /// Dial frequency: 14.110 (MHz), 14110kHz, or 14110000 (Hz)
    #[arg(long)]
    frequency: Option<String>,
    /// Service code (default PUBLIC); MERCURY, XARA, ... only for those modems
    #[arg(long)]
    service_code: Option<String>,
    /// The modem's local TCP host:port, for detection (never sent to Atlas)
    #[arg(long)]
    host: Option<String>,
}

fn main() {
    let cli = Cli::parse();
    let r = match cli.cmd {
        Cmd::Run { service: false } => run(cli.config, &NEVER, false),
        #[cfg(windows)]
        Cmd::Run { service: true } => winsvc::dispatch(cli.config),
        #[cfg(not(windows))]
        Cmd::Run { service: true } => Err(anyhow::anyhow!("--service is for the Windows service")),
        Cmd::Check => check(cli.config),
        Cmd::Login { no_browser: _ } => login(cli.config),
        Cmd::Status {
            declare,
            note,
            until,
            node,
            json,
        } => status(cli.config, declare, note, until, node, json),
        #[cfg(feature = "tui")]
        Cmd::Tui => {
            use std::io::IsTerminal;
            if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                tui::run()
            } else {
                status(cli.config, None, None, None, None, false)
            }
        }
        #[cfg(feature = "gui")]
        Cmd::Tray { autostart } => tray::run(cli.config, autostart),
        #[cfg(feature = "gui")]
        Cmd::Gui => gui::run(cli.config),
        Cmd::Logs { lines } => {
            ctl("logs.tail", json!({"n": lines})).map(|v| print_lines(&v["lines"]))
        }
        Cmd::Reload => ctl("reload", Value::Null).map(|v| println!("ok    {}", v["reloaded"])),
        Cmd::Config {
            cmd: ConfigCmd::Get,
        } => ctl("config.get", Value::Null).map(|v| print!("{}", v["toml"].as_str().unwrap_or(""))),
        Cmd::Service { cmd } => std::process::exit(service_cmd(cli.config, cmd)),
        Cmd::Channels { cmd } => channels_cmd(cli.config, cmd),
        Cmd::Config {
            cmd: ConfigCmd::Set { key, value },
        } => {
            let v = serde_json::from_str(&value).unwrap_or(Value::String(value));
            ctl("config.set", json!({"set": {key: v}})).map(|r| {
                println!("ok    saved {} (old copy: {})", r["written"], r["backup"]);
                match r["reload"]["error"].as_str() {
                    Some(e) => println!("FAIL  reload: {e}"),
                    None => println!("ok    reloaded"),
                }
            })
        }
    };
    if let Err(e) = r {
        log!("error: {e:#}");
        std::process::exit(1);
    }
}

/// Config, Atlas client, a description for logs, and the key file (None: ORMK_KEY).
fn load(cli: Option<PathBuf>) -> Result<(Config, Client, String, Option<PathBuf>)> {
    load_from(&config::find(cli)?)
}

fn load_from(path: &Path) -> Result<(Config, Client, String, Option<PathBuf>)> {
    let cfg = Config::load(path)?;
    let (key, key_file) = config::read_key(path, &cfg.atlas.key_file)?;
    let from = key_file
        .as_ref()
        .map_or("ORMK_KEY".into(), |p| p.display().to_string());
    let client = Client::new(cfg.atlas_url(), key);
    Ok((
        cfg,
        client,
        format!("config {}, key from {from}", path.display()),
        key_file,
    ))
}

/// Never set: a foreground `run` stops by being killed.
static NEVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The beacon until `stop` is set. `service`: under the Windows service manager (Atlas lookups
/// are retried rather than fatal: at boot the network may not be up yet).
fn run(cli: Option<PathBuf>, stop: &std::sync::atomic::AtomicBool, service: bool) -> Result<()> {
    use std::sync::atomic::Ordering;
    let path = config::find(cli)?;
    let (cfg, client, what, key_file) = load_from(&path)?;
    log!(
        "{} starting: {what}, atlas {}",
        atlas::SOFTWARE,
        cfg.atlas_url()
    );
    if cfg.beacon.report_busy {
        log!("report_busy is set, but this version cannot observe busy; it is not sent");
    }
    if cfg.beacon.report_detected && !cfg.detect.enabled {
        log!("report_detected is set, but [detect] enabled is off; nothing is detected or sent");
    }
    if cfg.detect.processes && !cfg!(feature = "procs") {
        log!("[detect] processes needs a build with --features procs; ignored");
    }
    log!(
        "reporting: frequency {}, detected modems {}",
        if cfg.beacon.report_frequency {
            format!("on (rigctld {})", cfg.rig.rigctld)
        } else {
            "off".into()
        },
        if cfg.beacon.report_detected && cfg.detect.enabled {
            "on"
        } else {
            "off"
        }
    );
    let ids = loop {
        match cfg
            .node
            .iter()
            .map(|n| resolve_id(n, &client))
            .collect::<Result<Vec<_>>>()
        {
            Ok(ids) => break ids,
            Err(e) if service => {
                log!("{e:#}; trying again in 60 s");
                for _ in 0..60 {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            Err(e) => return Err(e),
        }
    };
    let renewer = keys::Renewer::new(cfg.issuer(), key_file.clone());
    let mut b = Beacon::new(cfg, client, ids);
    b.renewer = Some(renewer);
    b.cfg_path = Some(path.clone());
    b.key_file = key_file;
    let (tx, rx) = std::sync::mpsc::channel::<ipc::Call>();
    let ctl = ipc::Ctl {
        snapshot: b.snapshot.clone(),
        tx,
        cfg_path: path,
    };
    let listening = match ipc::listen(ctl, service) {
        Ok(p) => {
            log!("control channel {}", p.display());
            Some(p)
        }
        Err(e) => {
            log!("no control channel ({e}); status/config/reload unavailable");
            None
        }
    };
    while !stop.load(Ordering::Relaxed) {
        b.tick(Instant::now());
        // Wait for the next tick, answering control requests meanwhile.
        if let Ok(c) = rx.recv_timeout(Duration::from_secs(1)) {
            let _ = c.reply.send(b.call(&c.method, &c.params));
        }
    }
    log!("stopping");
    if let Some(p) = listening {
        ipc::unlisten(&p);
    }
    Ok(())
}

/// A configured id is used as is; otherwise look it up by callsign, waiting out network trouble.
fn resolve_id(node: &config::Node, client: &Client) -> Result<String> {
    if !node.id.is_empty() {
        return Ok(node.id.clone());
    }
    let mut wait = Duration::from_secs(30);
    loop {
        match client.my_gateways() {
            Ok(gws) => {
                let g = atlas::find_node(&gws, &node.callsign).map_err(anyhow::Error::msg)?;
                log!(
                    "node {} is gateway {} (source {})",
                    node.callsign,
                    g.id,
                    g.source
                );
                return Ok(g.id);
            }
            Err(e @ (Fail::Transport(_) | Fail::Status(429 | 500.., _, _))) => {
                let wait_s = match &e {
                    Fail::Status(_, _, Some(s)) => Duration::from_secs(*s).max(wait),
                    _ => wait,
                };
                log!(
                    "gateway lookup failed: {e}; retrying in {}s",
                    wait_s.as_secs()
                );
                std::thread::sleep(wait_s);
                wait = (wait * 2).min(Duration::from_secs(900));
            }
            Err(e) => bail!("gateway lookup: {e} (the key needs scope gateways:read)"),
        }
    }
}

fn check(cli: Option<PathBuf>) -> Result<()> {
    let (ok, lines) = check_lines(&config::find(cli)?);
    for l in lines {
        println!("{l}");
    }
    if !ok {
        bail!("check failed");
    }
    Ok(())
}

/// Config, key, rigctld, Atlas and the gateway ids, without sending a heartbeat. Lines start with
/// ok / FAIL / skip / note. Shared by `check` and the control socket.
fn check_lines(path: &Path) -> (bool, Vec<String>) {
    let (cfg, client, what, _) = match load_from(path) {
        Ok(x) => x,
        Err(e) => return (false, vec![format!("FAIL  {e:#}")]),
    };
    let mut out = vec![format!("ok    {what}")];
    let mut failed = false;
    let report = cfg.beacon.report_frequency;
    match rig::read_freq(&cfg.rig.rigctld) {
        Ok(f) => out.push(format!("ok    rigctld {}: {f} Hz", cfg.rig.rigctld)),
        Err(e) if report => {
            out.push(format!("FAIL  rigctld: {e:#}"));
            failed = true;
        }
        Err(e) => out.push(format!(
            "skip  rigctld: {e:#} (not needed: report_frequency is off)"
        )),
    }
    match client.my_gateways() {
        Ok(gws) => {
            out.push(format!(
                "ok    atlas {}: key accepted, {} gateway(s) managed",
                cfg.atlas_url(),
                gws.len()
            ));
            for node in &cfg.node {
                let found = if node.id.is_empty() {
                    atlas::find_node(&gws, &node.callsign)
                } else {
                    gws.iter()
                        .find(|g| g.id == node.id)
                        .cloned()
                        .ok_or(format!("id {} is not among them", node.id))
                };
                match found {
                    Ok(g) => {
                        let ro = if g.channels_read_only {
                            ", channels read-only (claimed Winlink listing)"
                        } else {
                            ""
                        };
                        out.push(format!(
                            "ok    node {} = gateway {} (source {}{ro})",
                            node.callsign, g.id, g.source
                        ));
                    }
                    Err(e) => {
                        out.push(format!("FAIL  node: {e}"));
                        failed = true;
                    }
                }
            }
        }
        Err(e) => {
            out.push(format!("FAIL  atlas {}: {e}", cfg.atlas_url()));
            failed = true;
        }
    }
    if cfg.beacon.report_busy {
        out.push(
            "note  report_busy is set, but this version cannot observe busy; it is not sent".into(),
        );
    }
    if !failed {
        out.push("ok    no heartbeat sent".into());
    }
    (!failed, out)
}

#[cfg(target_os = "linux")]
fn service_cmd(config: Option<PathBuf>, cmd: ServiceCmd) -> i32 {
    match cmd {
        ServiceCmd::Install(a) => service::install(&service::Opts {
            yes: a.yes,
            user: a.user,
            config,
            callsign: a.callsign,
            atlas_url: a.atlas_url,
            rigctld: a.rigctld,
            key_file: a.key_file,
            key_from_env: a.key_from_env,
            no_start: a.no_start,
            no_enable: a.no_enable && !a.enable,
            no_gui_autostart: a.no_gui_autostart,
            dry_run: a.dry_run,
            json: a.json,
            root: a.root,
            purge: false,
        }),
        ServiceCmd::Uninstall {
            yes,
            user,
            purge,
            dry_run,
            json,
            root,
        } => service::uninstall(&service::Opts {
            yes,
            user,
            purge,
            dry_run,
            json,
            root,
            ..Default::default()
        }),
        ServiceCmd::Start(u) => service::control("start", u.user, false),
        ServiceCmd::Stop(u) => service::control("stop", u.user, false),
        ServiceCmd::Restart(u) => service::control("restart", u.user, false),
        ServiceCmd::Enable(u) => service::control("enable", u.user, false),
        ServiceCmd::Disable(u) => service::control("disable", u.user, false),
        ServiceCmd::Status { user, json } => service::control("status", user, json),
    }
}

#[cfg(windows)]
fn service_cmd(config: Option<PathBuf>, cmd: ServiceCmd) -> i32 {
    use svcplan::Opts;
    let sys = winsvc::Windows;
    match cmd {
        ServiceCmd::Install(a) => winplan::install(
            &Opts {
                yes: a.yes,
                user: a.user,
                config,
                callsign: a.callsign,
                atlas_url: a.atlas_url,
                rigctld: a.rigctld,
                key_file: a.key_file,
                key_from_env: a.key_from_env,
                no_start: a.no_start,
                no_enable: a.no_enable && !a.enable,
                no_gui_autostart: a.no_gui_autostart,
                dry_run: a.dry_run,
                json: a.json,
                root: a.root,
                purge: false,
            },
            &sys,
        ),
        ServiceCmd::Uninstall {
            yes,
            user,
            purge,
            dry_run,
            json,
            root,
        } => {
            let o = Opts {
                yes,
                user,
                purge,
                dry_run,
                json,
                root,
                ..Default::default()
            };
            if user {
                return winplan::refuse(&o, "--user is Linux only");
            }
            winplan::uninstall(&o, &sys)
        }
        ServiceCmd::Start(_) => winsvc::control("start", false),
        ServiceCmd::Stop(_) => winsvc::control("stop", false),
        ServiceCmd::Restart(_) => winsvc::control("restart", false),
        ServiceCmd::Enable(_) => winsvc::control("enable", false),
        ServiceCmd::Disable(_) => winsvc::control("disable", false),
        ServiceCmd::Status { json, .. } => winsvc::control("status", json),
    }
}

/// shortcut: macOS is not a target.
#[cfg(not(any(target_os = "linux", windows)))]
fn service_cmd(_config: Option<PathBuf>, _cmd: ServiceCmd) -> i32 {
    eprintln!("`service` is not implemented yet on this OS (Linux systemd only)");
    EXIT_NO_DAEMON
}

/// Talk to the running beacon; without one, say how to start it (exit code 3).
fn ctl(method: &str, params: Value) -> Result<Value> {
    match ipc::request(method, params) {
        Ok(v) => Ok(v),
        Err(ipc::CallError::Failed(e)) => bail!("{e}"),
        Err(ipc::CallError::NoDaemon(paths)) => {
            eprintln!("{}", no_daemon_hint(&paths));
            std::process::exit(EXIT_NO_DAEMON);
        }
    }
}

fn no_daemon_hint(paths: &[PathBuf]) -> String {
    let list: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    format!(
        "no running beacon answered (looked for {}).\n\
         {}",
        if list.is_empty() {
            "a control socket: not available on this OS yet".into()
        } else {
            list.join(", ")
        },
        if cfg!(windows) {
            "Start it with `openrms-beacon run`, or `openrms-beacon service start` for the service."
        } else {
            "Start it with `openrms-beacon run`, or `sudo systemctl start openrms-beacon` for the \
             service; to use the service's socket your user must be in the openrms-beacon group."
        }
    )
}

fn print_lines(v: &Value) {
    for l in v.as_array().into_iter().flatten() {
        println!("{}", l.as_str().unwrap_or_default());
    }
}

/// `status`: show the daemon's state; `status down|offline|ok`: declare it at Atlas, through the
/// daemon, or directly with the key when no daemon runs here.
fn status(
    cli: Option<PathBuf>,
    declare: Option<String>,
    note: Option<String>,
    until: Option<String>,
    node: Option<String>,
    raw: bool,
) -> Result<()> {
    let Some(d) = declare else {
        let v = match ipc::request("status", Value::Null) {
            Ok(v) => v,
            Err(ipc::CallError::Failed(e)) => bail!("{e}"),
            Err(ipc::CallError::NoDaemon(_)) => {
                // Atlas's side still helps: show it with the key if this user can read it.
                if let Ok(r) = state_direct(cli, "state.get", &Value::Null) {
                    print_atlas(&r);
                }
                ctl("status", Value::Null)?; // prints the hint and exits 3
                return Ok(());
            }
        };
        if raw {
            println!("{}", serde_json::to_string_pretty(&v)?);
            return Ok(());
        }
        println!(
            "{}  since {}",
            v["software"].as_str().unwrap_or("?"),
            v["started"].as_str().unwrap_or("?")
        );
        println!(
            "atlas {}  key from {} (expires {})",
            v["atlas"], v["key"]["from"], v["key"]["expires"]
        );
        println!(
            "reporting: frequency {}, detected {}",
            v["reporting"]["frequency"], v["reporting"]["detected"]
        );
        if let Some(e) = v["rig"]["error"].as_str() {
            println!("rigctld: {e}");
        }
        for n in v["nodes"].as_array().into_iter().flatten() {
            let last = &n["lastHeartbeat"];
            let what = match last["ok"].as_bool() {
                Some(true) => format!("ok at {}", last["at"].as_str().unwrap_or("?")),
                Some(false) => format!(
                    "FAILED at {}: {}",
                    last["at"].as_str().unwrap_or("?"),
                    last["error"].as_str().unwrap_or("?")
                ),
                None => "none yet".into(),
            };
            println!(
                "node {} ({}): last heartbeat {what}",
                n["callsign"].as_str().unwrap_or("?"),
                n["id"].as_str().unwrap_or("?")
            );
            if n["declaredActive"] == true {
                println!("      the station is still marked down on Atlas");
            }
            match ipc::request("state.get", json!({"node": n["callsign"]})) {
                Ok(r) => print_atlas(&r),
                Err(ipc::CallError::Failed(e)) => println!("      atlas: {e}"),
                Err(ipc::CallError::NoDaemon(_)) => {}
            }
        }
        print_lines(&v["detect"]["lines"]);
        return Ok(());
    };
    let until = until
        .map(|u| when::until_capped(&u, unix_now()))
        .transpose()
        .map_err(anyhow::Error::msg)?
        .map(|(u, capped)| {
            if capped {
                println!("note  --until capped to {u}: Atlas allows at most 30 days ahead");
            }
            u
        });
    let (method, mut params) = declare_call(&d, note, until);
    if let Some(n) = node {
        params["node"] = n.into();
    }
    let r = match ipc::request(method, params.clone()) {
        Ok(v) => v,
        Err(ipc::CallError::Failed(e)) => bail!("{e}"),
        // No daemon here: do it directly with the key (if this user can read it).
        Err(ipc::CallError::NoDaemon(_)) => state_direct(cli, method, &params)?,
    };
    match &r["declared"] {
        Value::Null => println!(
            "ok    {}: no declared state (on the air)",
            r["node"].as_str().unwrap_or("")
        ),
        d => println!(
            "ok    {}: {} until {}{}",
            r["node"].as_str().unwrap_or(""),
            d["state"].as_str().unwrap_or("?"),
            d["until"].as_str().unwrap_or("?"),
            d["note"]
                .as_str()
                .filter(|n| !n.is_empty())
                .map(|n| format!(" ({n})"))
                .unwrap_or_default()
        ),
    }
    Ok(())
}

/// `down|offline|ok`, a note and a normalised until, as a control-socket call (CLI and TUI).
fn declare_call(state: &str, note: Option<String>, until: Option<String>) -> (&'static str, Value) {
    if state == "ok" {
        return ("state.clear", json!({}));
    }
    let mut params = json!({"state": if state == "down" { "maintenance" } else { "offline" }});
    if let Some(n) = note {
        params["note"] = n.into();
    }
    if let Some(u) = until {
        params["until"] = u.into();
    }
    ("state.set", params)
}

/// Atlas's view of a node: listing status and the declared state.
fn print_atlas(r: &Value) {
    let d = &r["declared"];
    let declared = if d.is_null() {
        "not marked down".to_string()
    } else {
        format!(
            "marked {} until {}{}",
            d["state"].as_str().unwrap_or("?"),
            d["until"].as_str().unwrap_or("?"),
            d["note"]
                .as_str()
                .filter(|n| !n.is_empty())
                .map(|n| format!(" ({n})"))
                .unwrap_or_default()
        )
    };
    println!(
        "      atlas: {} listing {}, {declared}",
        r["source"].as_str().unwrap_or("?"),
        r["status"].as_str().unwrap_or("?")
    );
}

fn state_direct(cli: Option<PathBuf>, method: &str, params: &Value) -> Result<Value> {
    direct_beacon(cli)?
        .call(method, params)
        .map_err(anyhow::Error::msg)
}

/// A Beacon for one command, without the daemon (looks the gateway id up when the config has none).
fn direct_beacon(cli: Option<PathBuf>) -> Result<Beacon> {
    let (cfg, client, _, _) = load(cli)?;
    let mut ids = Vec::new();
    for n in &cfg.node {
        ids.push(if n.id.is_empty() {
            let gws = client
                .my_gateways()
                .map_err(|e| anyhow::anyhow!("gateway lookup: {e}"))?;
            atlas::find_node(&gws, &n.callsign)
                .map_err(anyhow::Error::msg)?
                .id
        } else {
            n.id.clone()
        });
    }
    Ok(Beacon::new(cfg, client, ids))
}

/// A control-socket method, from the running beacon or, without one, done here on the config
/// file (Atlas calls then use the key, if this user can read it).
fn chan_call(cli: &Option<PathBuf>, method: &str, params: Value) -> Result<Value> {
    match ipc::request(method, params.clone()) {
        Ok(v) => Ok(v),
        Err(ipc::CallError::Failed(e)) => bail!("{e}"),
        Err(ipc::CallError::NoDaemon(_)) => {
            let path = config::find(cli.clone())?;
            let (tx, rx) = std::sync::mpsc::channel::<ipc::Call>();
            let p = path.clone();
            std::thread::spawn(move || {
                let mut b: Option<Result<Beacon, String>> = None;
                for c in rx {
                    let r = if c.method == "reload" {
                        Ok(json!("no beacon running; the file is saved"))
                    } else {
                        let b = b.get_or_insert_with(|| {
                            direct_beacon(Some(p.clone())).map_err(|e| format!("{e:#}"))
                        });
                        match b {
                            Ok(b) => b.call(&c.method, &c.params),
                            Err(e) => Err(e.clone()),
                        }
                    };
                    let _ = c.reply.send(r);
                }
            });
            let ctl = ipc::Ctl {
                snapshot: Default::default(),
                tx,
                cfg_path: path,
            };
            ctl.dispatch(method, &params).map_err(anyhow::Error::msg)
        }
    }
}

fn channels_cmd(cli: Option<PathBuf>, cmd: ChannelsCmd) -> Result<()> {
    let text = chan_call(&cli, "config.get", Value::Null)?;
    let cfg = Config::parse(text["toml"].as_str().unwrap_or_default())?;
    let rows = cfg
        .node
        .first()
        .map(|n| n.channel.clone())
        .unwrap_or_default();
    let save = |list: Vec<config::Channel>| -> Result<()> {
        let r = chan_call(
            &cli,
            "channels.set",
            json!({"channels": list, "base": rows}),
        )?;
        println!("ok    saved {} (old copy: {})", r["written"], r["backup"]);
        match &r["reload"] {
            Value::String(s) => println!("ok    {s}"),
            v => match v["error"].as_str() {
                Some(e) => println!("FAIL  reload: {e}"),
                None => println!("ok    reloaded"),
            },
        }
        Ok(())
    };
    let pick = |n: usize| -> Result<usize> {
        if n == 0 || n > rows.len() {
            bail!(
                "no channel {n}: `channels list` numbers them 1 to {}",
                rows.len()
            );
        }
        Ok(n - 1)
    };
    match cmd {
        ChannelsCmd::List { json } => {
            // The running beacon's merged list says which rows came from Atlas.
            let atlas: Vec<Value> = ipc::request("status", Value::Null)
                .ok()
                .and_then(|s| s["nodes"][0]["channels"].as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .filter(|c| c["origin"] == "atlas")
                .collect();
            if json {
                println!("{}", json!({"config": rows, "atlasOnly": atlas}));
                return Ok(());
            }
            if rows.is_empty() && atlas.is_empty() {
                println!(
                    "no channels (add one: openrms-beacon channels add --modem vara-hf --frequency 14.110)"
                );
            }
            for (i, c) in rows.iter().enumerate() {
                let host = c
                    .host
                    .as_deref()
                    .map(|h| format!("  host {h}"))
                    .unwrap_or_default();
                println!("{:>3}  {}{host}", i + 1, channels::describe(c));
            }
            for a in &atlas {
                if let Ok(c) = serde_json::from_value::<config::Channel>(json!({
                    "modem": a["modem"], "variant": a["variant"], "frequency_hz": a["frequencyHz"],
                    "service_code": a["serviceCode"]}))
                {
                    println!(
                        "  -  {}  (from Atlas, not in the config)",
                        channels::describe(&c)
                    );
                }
            }
            Ok(())
        }
        ChannelsCmd::Add(a) => {
            let mut c = config::Channel {
                modem: a
                    .modem
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("--modem is required"))?,
                ..Default::default()
            };
            let given = a.variant.is_some();
            apply_args(&mut c, a)?;
            if !given {
                if let Some(v) = config::default_variant(&c.modem) {
                    println!(
                        "      variant {v} (Atlas's default for {}; --variant changes it)",
                        c.modem
                    );
                    c.variant = Some(v.into());
                }
            }
            let mut list = rows.clone();
            list.push(c);
            save(list)
        }
        ChannelsCmd::Edit { n, args } => {
            let i = pick(n)?;
            let mut list = rows.clone();
            apply_args(&mut list[i], args)?;
            save(list)
        }
        ChannelsCmd::Remove { n } => {
            let i = pick(n)?;
            let mut list = rows.clone();
            let gone = list.remove(i);
            println!(
                "      removing {} from the config",
                channels::describe(&gone)
            );
            save(list)
        }
        ChannelsCmd::Pull { yes } | ChannelsCmd::Push { yes } => {
            let pull = matches!(cmd, ChannelsCmd::Pull { .. });
            let method = if pull {
                "channels.pull"
            } else {
                "channels.push"
            };
            let r = chan_call(&cli, method, json!({"apply": yes}))?;
            print_lines(&r["diff"]);
            match (r["changed"] == true, yes) {
                (false, _) => println!("ok    nothing to change"),
                (true, false) => println!(
                    "      nothing written: run `openrms-beacon channels {}` --yes to {}",
                    if pull { "pull" } else { "push" },
                    if pull {
                        "save this to the config"
                    } else {
                        "send this to Atlas"
                    }
                ),
                (true, true) if pull => println!(
                    "ok    saved to the config (old copy: {})",
                    r["result"]["backup"]
                ),
                (true, true) => println!(
                    "ok    Atlas: {} added, {} updated, {} unchanged",
                    r["result"]["added"], r["result"]["updated"], r["result"]["unchanged"]
                ),
            }
            Ok(())
        }
    }
}

/// Fill a channel from the add/edit flags (`-` clears an optional field), then check it.
fn apply_args(c: &mut config::Channel, a: ChanArgs) -> Result<()> {
    let mut f = channels::fields(c);
    for (slot, v) in f
        .iter_mut()
        .zip([a.modem, a.variant, a.frequency, a.service_code, a.host])
    {
        if let Some(v) = v {
            *slot = if v == "-" { String::new() } else { v };
        }
    }
    *c = channels::from_fields(&f).map_err(anyhow::Error::msg)?;
    Ok(())
}

/// Device flow with openRMS Accounts, then mint a renewable Atlas key and save it (0600,
/// atomically). Prints the code to enter; never the token or the key.
fn login(cli: Option<PathBuf>) -> Result<()> {
    let path = config::find(cli)?;
    let cfg = Config::load(&path)?;
    let key_path = config::key_path(&path, &cfg.atlas.key_file);
    // Before asking anyone to approve anything: can the key be saved?
    let pending = keys::prepare(&key_path)
        .map_err(|e| anyhow::anyhow!("can't write the key file {}: {e}", key_path.display()))?;
    let agent = keys::agent();
    let ep = keys::discover(&agent, cfg.issuer())?;
    let dc = keys::device_code(&agent, &ep)?;
    println!("To link this beacon to your openRMS account, open:\n");
    println!("    {}\n", dc.verification_uri);
    println!("and enter the code  {}", dc.user_code);
    if let Some(u) = &dc.verification_uri_complete {
        println!("(or open {u})");
    }
    println!(
        "\nWaiting for approval (the code is valid for {} min)...",
        dc.expires_in / 60
    );
    let token = keys::poll(&agent, &ep, &dc, &mut std::thread::sleep)?;
    let name = format!("openRMS Beacon {}", cfg.node[0].callsign.trim());
    let key = keys::mint(&agent, cfg.issuer(), &token, cfg.atlas_url(), &name)?;
    pending
        .commit(&key)
        .map_err(|e| anyhow::anyhow!("saving the key to {}: {e}", key_path.display()))?;
    let c = keys::claims(&key).unwrap_or_default();
    println!(
        "ok    key \"{name}\" saved to {} (expires {}{})",
        key_path.display(),
        utc(c.exp.max(0) as u64),
        if c.renewable {
            "; `run` renews it before then"
        } else {
            "; NOT renewable: run login again before then"
        }
    );
    if std::env::var("ORMK_KEY").is_ok_and(|k| !k.trim().is_empty()) {
        println!("note  ORMK_KEY is set and wins over the key file; unset it to use the new key");
    }
    println!("next  openrms-beacon check");
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// RFC 3339 UTC, seconds (std has no date formatting; civil-from-days, H. Hinnant).
fn utc_now() -> String {
    utc(unix_now())
}

fn utc(secs: u64) -> String {
    let (days, t) = ((secs / 86400) as i64, secs % 86400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        t / 3600,
        t % 3600 / 60,
        t % 60
    )
}

#[cfg(test)]
#[path = "../tests/mock/mod.rs"]
mod mock;

#[cfg(test)]
mod tests;
