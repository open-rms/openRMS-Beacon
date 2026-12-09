//! Which modems are really running, learned WITHOUT connecting to their ports (PLAN.md,
//! Detection): VARA's host port takes one client, so a probe could knock the sysop's own gateway
//! off it. We only ask the OS which local TCP ports are listening: Linux `/proc/net/tcp{,6}`,
//! Windows `netstat -an`. Other OSes: unsupported. Detection never changes the listing.

use crate::config::{Channel, host_port};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::time::Duration;

/// Modems that share the VARA host interface (8300 control, 8301 data): a listening 8300 means
/// one of them, not which.
pub const VARA_FAMILY: &[&str] = &[
    "vara-hf",
    "vara-fm",
    "mercury",
    "xara",
    "data2g",
    "aether-hf",
    "ion-hf",
    "vardefm",
];

/// The usual local ports of a modem, checked when its channel sets no `host`.
pub fn default_ports(modem: &str) -> &'static [u16] {
    match modem {
        "xara" | "aether-hf" => &[8300, 8100], // VARA host or their KISS port
        m if VARA_FAMILY.contains(&m) => &[8300],
        "modem73" => &[8001],
        "ardop" => &[8515], // unverified: confirm against ardopcf
        _ => &[],
    }
}

/// What a listening well-known port suggests, for "running but not configured".
fn port_family(port: u16) -> Option<&'static str> {
    match port {
        8300 | 8301 => Some(
            "a VARA-family modem (vara-hf, vara-fm, mercury, xara, data2g, aether-hf, ion-hf or vardefm)",
        ),
        8001 => Some("modem73 (KISS)"),
        8100 => Some("XARA or Aether (KISS)"),
        8515 => Some("ARDOP (default port, unverified)"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Something listens on the channel's port.
    Confirmed(u16),
    /// Configured, but nothing listens on any of these ports.
    ConfigOnly(Vec<u16>),
    /// Not checked, and why.
    Unchecked(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// One per configured channel, in config order.
    pub channels: Vec<(String, State)>,
    /// Well-known ports listening that no channel accounts for.
    pub unconfigured: Vec<u16>,
}

fn is_local(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// Match the configured channels against the set of listening local ports.
pub fn assess(channels: &[Channel], listening: &BTreeSet<u16>) -> Report {
    let mut claimed = BTreeSet::new();
    let mut out = Vec::new();
    for c in channels {
        let ports: Vec<u16> = match c.host.as_deref().and_then(host_port) {
            Some((h, _)) if !is_local(h) => {
                out.push((c.modem.clone(), State::Unchecked("remote host")));
                continue;
            }
            Some((_, p)) => vec![p],
            None => default_ports(&c.modem).to_vec(),
        };
        for &p in &ports {
            claimed.insert(p);
            if VARA_FAMILY.contains(&c.modem.as_str()) {
                claimed.insert(p.saturating_add(1)); // its data port
            }
        }
        let state = match ports.iter().find(|p| listening.contains(p)) {
            Some(&p) => State::Confirmed(p),
            None if ports.is_empty() => State::Unchecked("no known port"),
            None => State::ConfigOnly(ports),
        };
        out.push((c.modem.clone(), state));
    }
    let unconfigured = listening
        .iter()
        .copied()
        .filter(|p| port_family(*p).is_some() && !claimed.contains(p))
        .collect();
    Report {
        channels: out,
        unconfigured,
    }
}

/// Log lines for a report; the caller logs them when they change.
pub fn describe(r: &Report) -> Vec<String> {
    let mut lines: Vec<String> = r
        .channels
        .iter()
        .map(|(m, s)| match s {
            State::Confirmed(p) if VARA_FAMILY.contains(&m.as_str()) => format!(
                "detect: {m} confirmed: port {p} is listening (some VARA-family modem; which one can't be told)"
            ),
            State::Confirmed(p) => format!("detect: {m} confirmed: port {p} is listening"),
            State::ConfigOnly(ps) => {
                let ps: Vec<String> = ps.iter().map(u16::to_string).collect();
                format!(
                    "detect: warning: {m} is configured but nothing listens on port {}",
                    ps.join(" or ")
                )
            }
            State::Unchecked(why) => format!("detect: {m} not checked ({why})"),
        })
        .collect();
    for p in &r.unconfigured {
        lines.push(format!(
            "detect: info: port {p} is listening, likely {}, but no channel is configured for it",
            port_family(*p).unwrap_or("?")
        ));
    }
    lines
}

/// The heartbeat's `detected`: each configured modem that was checked, once, confirmed when any
/// of its channels' own port is listening. Unchecked modems are left out (nothing was learned).
pub fn detected(r: &Report) -> Vec<Value> {
    let mut seen: Vec<(&str, bool)> = Vec::new();
    for (m, s) in &r.channels {
        let ok = match s {
            State::Confirmed(_) => true,
            State::ConfigOnly(_) => false,
            State::Unchecked(_) => continue,
        };
        match seen.iter_mut().find(|(x, _)| x == m) {
            Some(e) => e.1 |= ok,
            None => seen.push((m, ok)),
        }
    }
    seen.into_iter()
        .take(16) // Atlas maxItems
        .map(|(m, ok)| json!({"modem": m, "confirmed": ok}))
        .collect()
}

/// Local TCP ports in LISTEN state. Opens no connection to any of them.
pub fn listening_ports() -> Result<BTreeSet<u16>, String> {
    #[cfg(target_os = "linux")]
    {
        let mut ports = BTreeSet::new();
        for f in ["/proc/net/tcp", "/proc/net/tcp6"] {
            match std::fs::read_to_string(f) {
                Ok(t) => ports.extend(parse_proc_net_tcp(&t)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // no IPv6
                Err(e) => return Err(format!("{f}: {e}")),
            }
        }
        Ok(ports)
    }
    #[cfg(windows)]
    {
        run_with_timeout("netstat", &["-an"], Duration::from_secs(10)).map(|t| parse_netstat(&t))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Err("unsupported on this OS".into())
    }
}

/// `/proc/net/tcp` or `tcp6`: local address `ADDR:PORT` (hex) in column 2, state in column 4
/// (`0A` = LISTEN).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_proc_net_tcp(text: &str) -> BTreeSet<u16> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.get(3) != Some(&"0A") {
                return None;
            }
            u16::from_str_radix(f.get(1)?.rsplit_once(':')?.1, 16).ok()
        })
        .collect()
}

/// Windows `netstat -an`: `TCP  0.0.0.0:8300  0.0.0.0:0  LISTENING`. The state word is
/// localised; we match the English `LISTENING`, and also any TCP row whose remote end is
/// `0.0.0.0:0` / `[::]:0`, which only a listening socket has (so other languages work too).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_netstat(text: &str) -> BTreeSet<u16> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 4 || !f[0].eq_ignore_ascii_case("TCP") {
                return None;
            }
            let listening =
                f[3].eq_ignore_ascii_case("LISTENING") || matches!(f[2], "0.0.0.0:0" | "[::]:0");
            listening.then_some(())?;
            f[1].rsplit_once(':')?.1.parse().ok()
        })
        .collect()
}

/// A child's stdout, killed after `timeout`. stdout is drained on a thread so a full pipe can't
/// stall the child into a false timeout.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn run_with_timeout(prog: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flash under Task Scheduler
    }
    let mut child = cmd.spawn().map_err(|e| format!("{prog}: {e}"))?;
    let mut out = child.stdout.take().ok_or("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{prog} timed out after {}s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("{prog}: {e}")),
        }
    }
    let b = reader.join().map_err(|_| "reader thread panicked")?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

/// Modems whose process is running (build feature `procs`). Log only: names are best effort and
/// never change `confirmed`.
#[cfg(feature = "procs")]
pub fn running_modems() -> BTreeSet<&'static str> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};
    let Ok(mut sys) = System::new() else {
        return BTreeSet::new();
    };
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    sys.processes()
        .values()
        .filter_map(|p| process_modem(&p.name().to_string_lossy()))
        .collect()
}

#[cfg(feature = "procs")]
fn process_modem(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    Some(match n.strip_suffix(".exe").unwrap_or(&n) {
        "vara" | "varahf" => "vara-hf",
        "varafm" => "vara-fm",
        "mercury" => "mercury",
        "ardopcf" | "ardopc" | "ardop_win" => "ardop",
        "modem73" => "modem73",
        "freedata" | "freedata-server" => "freedata",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // 127.0.0.1:8300 LISTEN, 0.0.0.0:8001 LISTEN, an established 127.0.0.1:8515 (state 01).
    const PROC_TCP: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:206C 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41234 1 0000000000000000 100 0 0 10 0
   1: 00000000:1F41 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1234 1 0000000000000000 100 0 0 10 0
   2: 0100007F:2143 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1000        0 5678 1 0000000000000000 20 4 30 10 -1
";
    // [::]:8100 LISTEN, [::1]:8301 TIME_WAIT (06).
    const PROC_TCP6: &str = "\
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:1FA4 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 9999 1 0000000000000000 100 0 0 10 0
   1: 00000000000000000000000001000000:206D 00000000000000000000000001000000:D431 06 00000000:00000000 03:00000F3D 00000000     0        0 0 3 0000000000000000
";

    const NETSTAT_EN: &str = "
Active Connections

  Proto  Local Address          Foreign Address        State
  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING
  TCP    127.0.0.1:8300         0.0.0.0:0              LISTENING
  TCP    127.0.0.1:8300         127.0.0.1:50123        ESTABLISHED
  TCP    127.0.0.1:8515         127.0.0.1:50200        TIME_WAIT
  TCP    [::]:8100              [::]:0                 LISTENING
  UDP    0.0.0.0:8001           *:*
";
    const NETSTAT_DE: &str = "
Aktive Verbindungen

  Proto  Lokale Adresse         Remoteadresse          Status
  TCP    0.0.0.0:8301           0.0.0.0:0              ABHÖREN
  TCP    127.0.0.1:8301         127.0.0.1:50999        HERGESTELLT
";

    fn ports(p: &[u16]) -> BTreeSet<u16> {
        p.iter().copied().collect()
    }

    fn ch(modem: &str, host: Option<&str>) -> Channel {
        Channel {
            modem: modem.into(),
            frequency_hz: None,
            host: host.map(String::from),
        }
    }

    #[test]
    fn parses_proc_net_tcp_and_tcp6() {
        assert_eq!(parse_proc_net_tcp(PROC_TCP), ports(&[8001, 8300]));
        assert_eq!(parse_proc_net_tcp(PROC_TCP6), ports(&[8100]));
        assert!(parse_proc_net_tcp("").is_empty());
        assert!(parse_proc_net_tcp("header\n garbage line\n").is_empty());
    }

    #[test]
    fn parses_netstat() {
        assert_eq!(parse_netstat(NETSTAT_EN), ports(&[135, 8100, 8300]));
        // German state word: caught by the 0.0.0.0:0 remote end.
        assert_eq!(parse_netstat(NETSTAT_DE), ports(&[8301]));
        assert!(parse_netstat("").is_empty());
    }

    #[test]
    fn maps_ports_to_modems() {
        let chans = [
            ch("vara-hf", None),
            ch("vara-fm", Some("127.0.0.1:8302")),
            ch("ardop", None),
            ch("xara", None),
            ch("packet", None),
            ch("modem73", Some("radio-pc:8001")),
        ];
        let r = assess(&chans, &ports(&[8001, 8100, 8300, 8301, 8515, 9999]));
        assert_eq!(
            r.channels,
            vec![
                ("vara-hf".into(), State::Confirmed(8300)),
                ("vara-fm".into(), State::ConfigOnly(vec![8302])),
                ("ardop".into(), State::Confirmed(8515)),
                ("xara".into(), State::Confirmed(8300)),
                ("packet".into(), State::Unchecked("no known port")),
                ("modem73".into(), State::Unchecked("remote host")),
            ]
        );
        // 8301 is vara-hf's data port; 8001 belongs to a remote modem73, not this machine;
        // 9999 is no modem's.
        assert_eq!(r.unconfigured, vec![8001]);
        let lines = describe(&r);
        assert!(lines[0].contains("VARA-family"), "{lines:?}");
        assert!(lines[1].contains("warning") && lines[1].contains("8302"));
        assert!(lines.last().unwrap().contains("modem73 (KISS)"));
    }

    #[test]
    fn unconfigured_ports_are_reported() {
        let r = assess(&[], &ports(&[8300, 8515]));
        assert_eq!(r.unconfigured, vec![8300, 8515]);
        assert!(detected(&r).is_empty());
    }

    #[test]
    fn detected_payload_shape() {
        let chans = [
            ch("vara-hf", None),
            ch("vara-fm", Some("[::1]:8302")),
            ch("vara-hf", Some("localhost:8400")),
            ch("whale", None),
            ch("ardop", None),
        ];
        let r = assess(&chans, &ports(&[8300]));
        assert_eq!(
            Value::Array(detected(&r)),
            json!([
                {"modem": "vara-hf", "confirmed": true},
                {"modem": "vara-fm", "confirmed": false},
                {"modem": "ardop", "confirmed": false},
            ])
        );
    }

    #[cfg(unix)]
    #[test]
    fn child_output_and_timeout() {
        let out = run_with_timeout("echo", &["hi"], Duration::from_secs(5)).unwrap();
        assert_eq!(out.trim(), "hi");
        let t0 = std::time::Instant::now();
        let e = run_with_timeout("sleep", &["10"], Duration::from_millis(300)).unwrap_err();
        assert!(e.contains("timed out") && t0.elapsed() < Duration::from_secs(5));
        assert!(run_with_timeout("no-such-program-xyz", &[], Duration::from_secs(1)).is_err());
    }

    /// The real check on this machine: a port we listen on shows up, and nobody connected to it.
    #[cfg(target_os = "linux")]
    #[test]
    fn real_listener_is_seen_without_a_connection() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let host = format!("127.0.0.1:{port}");
        let r = assess(&[ch("vara-hf", Some(&host))], &listening_ports().unwrap());
        assert_eq!(r.channels[0].1, State::Confirmed(port));
        l.set_nonblocking(true).unwrap();
        assert_eq!(
            l.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "detection must not connect"
        );
    }

    #[cfg(feature = "procs")]
    #[test]
    fn process_names() {
        assert_eq!(process_modem("VARA.exe"), Some("vara-hf"));
        assert_eq!(process_modem("VARAFM.EXE"), Some("vara-fm"));
        assert_eq!(process_modem("ardopcf"), Some("ardop"));
        assert_eq!(process_modem("bash"), None);
        let _ = running_modems();
    }
}
