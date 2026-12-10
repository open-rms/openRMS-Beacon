//! `--until` for a declared state: Atlas wants an RFC 3339 date-time WITH an offset, in the
//! future, at most 30 days ahead (a bare date or a missing offset is a 400). We accept friendlier
//! forms and always send UTC `...Z`:
//!   `6h`, `3d`                      from now
//!   `2026-12-12`                    the end of that local day (23:59:59)
//!   `2026-12-12T18:00[:00]`         that local time
//!   `2026-12-12T18:00:00+02:00`/`Z` as given

use crate::utc;

pub const MAX_AHEAD_S: u64 = 30 * 86400;

/// Normalise and check `s` against `now` (Unix seconds).
pub fn until(s: &str, now: u64) -> Result<String, String> {
    until_capped(s, now).map(|(u, _)| u)
}

/// `until`, and whether a bare date was capped: the 30th day's end is past Atlas's 30-day
/// maximum, so a date whose day starts within it ends at now + 30 days instead (true).
pub fn until_capped(s: &str, now: u64) -> Result<(String, bool), String> {
    let t = parse(s.trim(), now).ok_or_else(|| {
        format!(
            "--until {s:?}: use a date (2026-12-12), a date-time (2026-12-12T18:00, local, or \
             with Z / +02:00), or a span like 6h, 3d"
        )
    })?;
    if t <= now as i64 {
        return Err(format!("--until {s:?} is in the past"));
    }
    let max = (now + MAX_AHEAD_S) as i64;
    if t > max && s.trim().len() == 10 && t - 86399 <= max {
        return Ok((utc(max as u64), true));
    }
    if t > max {
        return Err(format!("--until {s:?} is more than 30 days ahead"));
    }
    Ok((utc(t as u64), false))
}

/// Unix seconds of one of our own UTC timestamps (`...Z`).
#[cfg(feature = "tui")]
pub fn at(s: &str) -> Option<i64> {
    parse(s.trim(), 0)
}

fn parse(s: &str, now: u64) -> Option<i64> {
    for (unit, secs) in [('h', 3600), ('d', 86400)] {
        if let Some(n) = s.strip_suffix(unit).and_then(|n| n.parse::<i64>().ok()) {
            return Some(now as i64 + n * secs);
        }
    }
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let sep = |i: usize, c: u8| s.as_bytes().get(i) == Some(&c);
    if !(sep(4, b'-') && sep(7, b'-')) {
        return None;
    }
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    if s.len() == 10 {
        return local(y, mo, d, 23, 59, 59);
    }
    if !(sep(10, b'T') || sep(10, b' ')) || !sep(13, b':') {
        return None;
    }
    let (h, mi) = (num(11, 13)?, num(14, 16)?);
    let (sec, rest) = if sep(16, b':') {
        (num(17, 19)?, s.get(19..)?)
    } else {
        (0, s.get(16..)?)
    };
    let rest = match rest.find(|c: char| c != '.' && !c.is_ascii_digit()) {
        Some(i) if rest.starts_with('.') => &rest[i..], // fractional seconds: dropped
        None if rest.starts_with('.') => "",
        _ => rest,
    };
    if h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let off = match rest {
        "" => return local(y, mo, d, h, mi, sec),
        "Z" | "z" => 0,
        o if o.len() == 6 && (o.starts_with('+') || o.starts_with('-')) && &o[3..4] == ":" => {
            let v = o[1..3].parse::<i64>().ok()? * 3600 + o[4..6].parse::<i64>().ok()? * 60;
            if o.starts_with('-') { -v } else { v }
        }
        _ => return None,
    };
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec - off)
}

/// Days since 1970-01-01 (H. Hinnant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A local wall-clock time to Unix seconds (the system time zone, DST included).
#[cfg(unix)]
fn local(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    // SAFETY: tm is plain data, zeroed then filled; mktime only reads and normalises it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = (y - 1900) as i32;
    tm.tm_mon = (mo - 1) as i32;
    tm.tm_mday = d as i32;
    tm.tm_hour = h as i32;
    tm.tm_min = mi as i32;
    tm.tm_sec = s as i32;
    tm.tm_isdst = -1; // let the zone rules decide
    let t = unsafe { libc::mktime(&mut tm) };
    (t != -1).then_some(t as i64)
}

/// shortcut: without a zone lookup here, local times are taken as UTC; add the Windows zone API with
/// the Windows Service phase.
#[cfg(not(unix))]
fn local(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_765_238_400; // 2025-12-09T00:00:00Z

    #[test]
    fn spans_and_explicit_offsets() {
        assert_eq!(until("6h", NOW).unwrap(), "2025-12-09T06:00:00Z");
        assert_eq!(until("3d", NOW).unwrap(), "2025-12-12T00:00:00Z");
        assert_eq!(
            until("2025-12-12T18:00:00Z", NOW).unwrap(),
            "2025-12-12T18:00:00Z"
        );
        assert_eq!(
            until("2025-12-12T18:00:00+02:00", NOW).unwrap(),
            "2025-12-12T16:00:00Z"
        );
        assert_eq!(
            until("2025-12-12T18:00:00.250-05:30", NOW).unwrap(),
            "2025-12-12T23:30:00Z"
        );
        assert_eq!(
            until("2028-02-29T00:00:00Z", 1_835_308_800).unwrap(),
            "2028-02-29T00:00:00Z"
        );
    }

    #[test]
    fn local_dates_become_full_utc_timestamps() {
        let t = until("2025-12-12", NOW).unwrap();
        assert!(t.ends_with('Z') && t.len() == 20, "{t}");
        // End of the local day: 23:59:59 in some zone between UTC-12 and UTC+14.
        let end_utc = days_from_civil(2025, 12, 12) * 86400 + 86399;
        let got = parse("2025-12-12", NOW).unwrap();
        assert!(
            (end_utc - 14 * 3600..=end_utc + 12 * 3600).contains(&got),
            "{t}"
        );
        assert_eq!(
            parse("2025-12-12T18:00", NOW),
            parse("2025-12-12T18:00:00", NOW)
        );
    }

    #[test]
    fn a_date_on_the_30th_day_is_capped() {
        // NOW + 30 d is 2026-01-08T00:00Z, which falls on the 7th or the 8th local day
        // depending on the zone: that day ends at the maximum instead of a 400 from Atlas.
        let capped: Vec<String> = ["2026-01-07", "2026-01-08"]
            .iter()
            .filter_map(|d| {
                until_capped(d, NOW)
                    .ok()
                    .filter(|(_, c)| *c)
                    .map(|(u, _)| u)
            })
            .collect();
        assert_eq!(capped, ["2026-01-08T00:00:00Z"]);
        assert!(!until_capped("2025-12-20", NOW).unwrap().1);
        assert!(
            until_capped("2026-01-10", NOW).is_err(),
            "a later day is still refused"
        );
        assert!(
            until_capped("2026-01-08T12:00:00Z", NOW).is_err(),
            "explicit times aren't capped"
        );
    }

    #[test]
    fn refuses_past_far_and_garbage() {
        for bad in [
            "2025-12-08T00:00:00Z", // past
            "40d",
            "2026-02-01T00:00:00Z", // > 30 days
            "tomorrow",
            "2025-13-01",
            "2025-12-12T25:00:00Z",
            "2025-12-12T18:00:00+2",
            "12/12/2025",
            "",
        ] {
            assert!(until(bad, NOW).is_err(), "{bad}");
        }
    }
}
