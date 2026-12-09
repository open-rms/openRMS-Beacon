//! Read-only Hamlib `rigctld` client. Never keys the radio: every byte written to the socket goes
//! through `send`, which accepts only the exact lines in `ALLOWED`. No serial ports.

use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Extended-form reads only (`+m` joins in v0.4). Exact, case-sensitive: `F`, `T`, `M` set things.
const ALLOWED: &[&str] = &["+f\n"];
const TIMEOUT: Duration = Duration::from_secs(2);

fn send(w: &mut impl Write, line: &str) -> Result<()> {
    if !ALLOWED.contains(&line) {
        bail!("refusing to send {line:?} to rigctld (read-only allowlist)");
    }
    w.write_all(line.as_bytes())?;
    Ok(())
}

/// The dial frequency in Hz. One short connection per read, so a restarted rigctld just works.
pub fn read_freq(addr: &str) -> Result<u64> {
    let sa = addr
        .to_socket_addrs()?
        .next()
        .with_context(|| format!("rigctld address {addr:?}"))?;
    let mut s =
        TcpStream::connect_timeout(&sa, TIMEOUT).with_context(|| format!("rigctld {addr}"))?;
    s.set_read_timeout(Some(TIMEOUT))?;
    s.set_write_timeout(Some(TIMEOUT))?;
    send(&mut s, "+f\n")?;
    // The extended form always ends with `RPRT n`; read at most 4 KiB.
    let mut r = BufReader::new(s.take(4096));
    let mut text = String::new();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).context("reading rigctld")? == 0 {
            break;
        }
        text.push_str(&line);
        if line.starts_with("RPRT") {
            break;
        }
    }
    parse_freq(&text)
}

/// Accepts the extended form (`get_freq:\nFrequency: 14074000\nRPRT 0\n`) and the plain one
/// (`14074000\n`); `RPRT n` with n != 0 is an error.
pub fn parse_freq(resp: &str) -> Result<u64> {
    let mut freq = None;
    for line in resp.lines().map(str::trim) {
        if let Some(code) = line.strip_prefix("RPRT ") {
            if code.trim() != "0" {
                bail!("rigctld error RPRT {}", code.trim());
            }
        } else if let Some(v) = line.strip_prefix("Frequency:") {
            freq = Some(v.trim());
        } else if freq.is_none() && line.parse::<f64>().is_ok() {
            freq = Some(line);
        }
    }
    let v: f64 = freq
        .context("no frequency in rigctld reply")?
        .parse()
        .context("bad frequency")?;
    if !v.is_finite() || v < 1.0 {
        bail!("bad frequency {v}");
    }
    Ok(v.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_rejects_everything_else_before_writing() {
        for bad in [
            "F 14074000\n",
            "+F 14074000\n",
            "T 1\n",
            "+T 1\n",
            "\\set_ptt 1\n",
            "+\\set_freq 7101500\n",
            "M USB 2400\n",
            "+f\nT 1\n",
            "+f",
            "+F\n",
            "f\n",
            "+m\n", // allowed only from v0.4
            "",
        ] {
            let mut sink = Vec::new();
            assert!(send(&mut sink, bad).is_err(), "{bad:?} must be refused");
            assert!(sink.is_empty(), "{bad:?} wrote bytes");
        }
        let mut sink = Vec::new();
        send(&mut sink, "+f\n").unwrap();
        assert_eq!(sink, b"+f\n");
    }

    #[test]
    fn parses_replies() {
        // Hamlib 4.7.2 rigctld -m 1, verified on the wire.
        assert_eq!(
            parse_freq("get_freq:\nFrequency: 145000000\nRPRT 0\n").unwrap(),
            145_000_000
        );
        assert_eq!(parse_freq("14074000\n").unwrap(), 14_074_000);
        assert_eq!(
            parse_freq("Frequency: 7101500.000000\nRPRT 0\n").unwrap(),
            7_101_500
        );
        assert!(
            parse_freq("RPRT -1\n")
                .unwrap_err()
                .to_string()
                .contains("RPRT -1")
        );
        assert!(parse_freq("get_freq:\nFrequency: 7101500\nRPRT -11\n").is_err());
        assert!(parse_freq("get_freq:\n").is_err());
        assert!(parse_freq("Frequency: 0\nRPRT 0\n").is_err());
    }
}
