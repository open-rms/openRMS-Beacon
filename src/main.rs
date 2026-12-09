//! openrms-beacon: tells openRMS Atlas what an RMS gateway is doing (heartbeats), reading the
//! dial frequency from rigctld read-only. Design: docs/PLAN.md.

macro_rules! log {
    ($($t:tt)*) => { eprintln!("{} {}", crate::utc_now(), format_args!($($t)*)) };
}

mod atlas;
mod config;
mod rig;

use anyhow::{Result, bail};
use atlas::{Client, Fail, Limiter, Outcome};
use clap::{Parser, Subcommand};
use config::{Config, Node};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A good rigctld read stays "known" this long while later polls fail; then beats go without it.
const FREQ_KEEP: Duration = Duration::from_secs(300);
/// A listed channel within this of the dial names the current modem (Atlas's own tolerance).
const CHANNEL_TOLERANCE_HZ: u64 = 3000;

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
    Run,
    /// Check config, key, rigctld and Atlas without sending a heartbeat
    Check,
}

fn main() {
    let cli = Cli::parse();
    let r = match cli.cmd {
        Cmd::Run => run(cli.config),
        Cmd::Check => check(cli.config),
    };
    if let Err(e) = r {
        log!("error: {e:#}");
        std::process::exit(1);
    }
}

struct Beacon {
    cfg: Config,
    client: Client,
    id: String,
    limiter: Limiter,
    last_poll: Option<Instant>,
    /// Last good read and when.
    freq: Option<(u64, Instant)>,
    rig_error: Option<String>,
    /// Frequency carried by the last accepted heartbeat (change detection).
    sent_freq: Option<u64>,
}

impl Beacon {
    fn new(cfg: Config, client: Client, id: String) -> Beacon {
        let limiter = Limiter::new(Duration::from_secs(cfg.beacon.heartbeat_s));
        Beacon {
            cfg,
            client,
            id,
            limiter,
            last_poll: None,
            freq: None,
            rig_error: None,
            sent_freq: None,
        }
    }

    fn tick(&mut self, now: Instant) {
        let report = self.cfg.beacon.report_frequency;
        let poll_every = Duration::from_secs(self.cfg.rig.poll_s);
        // With report_frequency off nothing needs the frequency, so rigctld is never asked.
        if report
            && self
                .last_poll
                .is_none_or(|t| now.duration_since(t) >= poll_every)
        {
            self.last_poll = Some(now);
            match rig::read_freq(&self.cfg.rig.rigctld) {
                Ok(f) => {
                    if self.rig_error.take().is_some() {
                        log!("rigctld ok again");
                    }
                    self.freq = Some((f, now));
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if self.rig_error.as_deref() != Some(&msg) {
                        log!("rigctld: {msg}");
                    }
                    self.rig_error = Some(msg);
                }
            }
        }
        let freq = self
            .freq
            .filter(|(_, at)| now.duration_since(*at) < FREQ_KEEP)
            .map(|(f, _)| f);
        if report && freq.is_none() && self.freq.take().is_some() {
            log!(
                "no good rigctld read for {}s; heartbeats go without frequency",
                FREQ_KEEP.as_secs()
            );
        }
        let changed = freq.is_some() && freq != self.sent_freq;
        if !self.limiter.due(now, changed) {
            return;
        }
        let body = heartbeat_body(&self.cfg.node[0], report, freq);
        let outcome = match self.client.heartbeat(&self.id, &body) {
            Ok(warnings) => {
                self.sent_freq = freq;
                log!("heartbeat ok {body}");
                if !warnings.is_empty() {
                    log!("atlas warnings: {}", warnings.join(", "));
                }
                Outcome::Ok
            }
            Err(Fail::Status(429, msg, retry)) => {
                let s = retry.unwrap_or(300);
                log!("heartbeat rate-limited (429 {msg}); next attempt in {s}s or later");
                Outcome::RetryAfter(s)
            }
            Err(e) => {
                log!("heartbeat failed: {e}");
                Outcome::Failed
            }
        };
        self.limiter.record(now, outcome);
    }
}

/// The one place a heartbeat body is built. Fields that are off are left out, never sent empty.
fn heartbeat_body(node: &Node, report_frequency: bool, freq: Option<u64>) -> Value {
    let freq = freq.filter(|_| report_frequency);
    let mut m = Map::new();
    if let Some(f) = freq {
        m.insert("currentFrequencyHz".into(), json!(f));
    }
    if let Some(modem) = current_modem(node, freq) {
        m.insert("currentModem".into(), json!(modem));
    }
    // busy: v0.1 has no way to observe it (detection is v0.2), so it is never sent.
    m.insert("software".into(), json!(atlas::SOFTWARE));
    Value::Object(m)
}

/// The modem of the channel nearest the dial (within tolerance); without a match, the modem
/// only if every channel shares it, so the modem can't give away which channel is in use.
fn current_modem(node: &Node, freq: Option<u64>) -> Option<&str> {
    let near = freq.and_then(|f| {
        node.channel
            .iter()
            .filter_map(|c| Some((c.frequency_hz?.abs_diff(f), c)))
            .filter(|(d, _)| *d <= CHANNEL_TOLERANCE_HZ)
            .min_by_key(|(d, _)| *d)
    });
    if let Some((_, c)) = near {
        return Some(&c.modem);
    }
    let first = node.channel.first()?;
    node.channel
        .iter()
        .all(|c| c.modem == first.modem)
        .then_some(first.modem.as_str())
}

fn load(cli: Option<PathBuf>) -> Result<(Config, Client, String)> {
    let path = config::find(cli)?;
    let cfg = Config::load(&path)?;
    let (key, from) = config::read_key(&path, &cfg.atlas.key_file)?;
    let client = Client::new(cfg.atlas_url(), key);
    Ok((
        cfg,
        client,
        format!("config {}, key from {from}", path.display()),
    ))
}

fn run(cli: Option<PathBuf>) -> Result<()> {
    let (cfg, client, what) = load(cli)?;
    log!(
        "{} starting: {what}, atlas {}",
        atlas::SOFTWARE,
        cfg.atlas_url()
    );
    if cfg.beacon.report_busy {
        log!("report_busy is set, but this version cannot observe busy; it is not sent");
    }
    log!(
        "reporting: frequency {}",
        if cfg.beacon.report_frequency {
            format!("on (rigctld {})", cfg.rig.rigctld)
        } else {
            "off".into()
        }
    );
    let id = resolve_id(&cfg, &client)?;
    let mut b = Beacon::new(cfg, client, id);
    loop {
        b.tick(Instant::now());
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// A configured id is used as is; otherwise look it up by callsign, waiting out network trouble.
fn resolve_id(cfg: &Config, client: &Client) -> Result<String> {
    let node = &cfg.node[0];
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
    let (cfg, client, what) = load(cli)?;
    println!("ok    {what}");
    let mut failed = false;
    let report = cfg.beacon.report_frequency;
    match rig::read_freq(&cfg.rig.rigctld) {
        Ok(f) => println!("ok    rigctld {}: {f} Hz", cfg.rig.rigctld),
        Err(e) if report => {
            println!("FAIL  rigctld: {e:#}");
            failed = true;
        }
        Err(e) => println!("skip  rigctld: {e:#} (not needed: report_frequency is off)"),
    }
    match client.my_gateways() {
        Ok(gws) => {
            println!(
                "ok    atlas {}: key accepted, {} gateway(s) managed",
                cfg.atlas_url(),
                gws.len()
            );
            let node = &cfg.node[0];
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
                    println!(
                        "ok    node {} = gateway {} (source {}{ro})",
                        node.callsign, g.id, g.source
                    );
                }
                Err(e) => {
                    println!("FAIL  node: {e}");
                    failed = true;
                }
            }
        }
        Err(e) => {
            println!("FAIL  atlas {}: {e}", cfg.atlas_url());
            failed = true;
        }
    }
    if cfg.beacon.report_busy {
        println!("note  report_busy is set, but this version cannot observe busy; it is not sent");
    }
    if failed {
        bail!("check failed");
    }
    println!("ok    no heartbeat sent");
    Ok(())
}

/// RFC 3339 UTC, seconds (std has no date formatting; civil-from-days, H. Hinnant).
fn utc_now() -> String {
    utc(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()))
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
