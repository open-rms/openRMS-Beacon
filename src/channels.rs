//! Channels between the config and Atlas. A channel's identity is (frequency, modem, variant),
//! as on Atlas (PUT /me/gateways/{id}/channels merges on it). The rule (docs/channels.md):
//!
//! - **pull** (Atlas -> config): Atlas wins for the channels it has (its service code replaces
//!   ours; our `host` stays). Atlas channels we lack are added. Config rows Atlas doesn't have are
//!   kept and shown as "local only"; pull never removes a local row.
//! - **push** (config -> Atlas): our service code wins on channels both sides have; config rows
//!   Atlas lacks are added. Atlas's PUT replaces the whole list, so every Atlas channel is sent
//!   back with all its fields: push never deletes or blanks anything on Atlas (delete there on
//!   the website). Rows without a frequency are never pushed. A claimed Winlink listing
//!   (`channelsReadOnly`) is never pushed: its channels come from Winlink.

use crate::config::Channel;
use serde_json::{Value, json};

pub const MAX_CHANNELS: usize = 64; // Atlas takes 1-64 per PUT

/// An Atlas channel (as GET /me/gateways returns it) as a config row.
pub fn from_atlas(a: &Value) -> Option<Channel> {
    Some(Channel {
        modem: a["modem"].as_str()?.to_string(),
        variant: a["variant"]
            .as_str()
            .filter(|v| !v.is_empty())
            .map(String::from),
        frequency_hz: Some(a["frequencyHz"].as_u64()?),
        service_code: a["serviceCode"].as_str().map(String::from),
        host: None,
    })
}

fn same_key(c: &Channel, k: &Option<(u64, String, String)>) -> bool {
    k.is_some() && c.key() == *k
}

/// How a config row matches the Atlas list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pair {
    /// Same frequency, modem and variant.
    Exact(usize),
    /// The row has no variant, and Atlas has exactly one channel on that frequency and modem
    /// (with a variant): the same channel (configs written before variants existed).
    Wild(usize),
    /// No variant, and several Atlas channels (or another config row) could be it: don't guess.
    Ambiguous,
    None,
}

/// Match each config row to at most one Atlas row; an Atlas row is matched at most once.
pub fn pair(local: &[Channel], atlas: &[Channel]) -> Vec<Pair> {
    let mut taken = vec![false; atlas.len()];
    let mut out = vec![Pair::None; local.len()];
    for (i, c) in local.iter().enumerate() {
        if let Some(j) = atlas.iter().position(|a| same_key(a, &c.key())) {
            if !taken[j] {
                taken[j] = true;
                out[i] = Pair::Exact(j);
            }
        }
    }
    for (i, c) in local.iter().enumerate() {
        let no_variant = c.variant.as_deref().unwrap_or("").is_empty();
        if out[i] != Pair::None || c.frequency_hz.is_none() || !no_variant {
            continue;
        }
        let cands: Vec<usize> = (0..atlas.len())
            .filter(|&j| {
                atlas[j].frequency_hz == c.frequency_hz
                    && atlas[j].modem == c.modem
                    && atlas[j].variant.is_some()
            })
            .collect();
        out[i] = match cands[..] {
            [] => Pair::None,
            [j] if !taken[j] => {
                taken[j] = true;
                Pair::Wild(j)
            }
            _ => Pair::Ambiguous,
        };
    }
    out
}

fn matched(p: Pair) -> Option<usize> {
    match p {
        Pair::Exact(j) | Pair::Wild(j) => Some(j),
        _ => None,
    }
}

const AMBIGUOUS: &str = "no variant, and Atlas has several channels on this frequency and modem: \
                         set the variant (channels edit N --variant ...)";

/// The editable fields of a channel as text: modem, variant, frequency (MHz), service code, host.
pub fn fields(c: &Channel) -> [String; 5] {
    [
        c.modem.clone(),
        c.variant.clone().unwrap_or_default(),
        c.frequency_hz
            .map(|f| format!("{}.{:06}", f / 1_000_000, f % 1_000_000))
            .unwrap_or_default(),
        c.service_code.clone().unwrap_or_default(),
        c.host.clone().unwrap_or_default(),
    ]
}

/// A channel from typed fields (CLI, TUI, GUI): empty means unset; the frequency takes MHz, kHz
/// or Hz; fixed variants and service codes are capitalised; then the strict check.
pub fn from_fields(f: &[String; 5]) -> Result<Channel, String> {
    let opt = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let modem = f[0].trim().to_ascii_lowercase();
    let variant = opt(&f[1]).map(|v| {
        let up = v.to_ascii_uppercase();
        if crate::config::variants(&modem).contains(&up.as_str()) {
            up
        } else {
            v
        }
    });
    let c = Channel {
        frequency_hz: opt(&f[2])
            .map(|x| crate::config::parse_frequency(&x))
            .transpose()?,
        service_code: opt(&f[3]).map(|c| c.to_ascii_uppercase()),
        host: opt(&f[4]),
        modem,
        variant,
    };
    c.check()?;
    Ok(c)
}

pub fn describe(c: &Channel) -> String {
    format!(
        "{} {}{} ({})",
        c.frequency_hz
            .map(|f| format!("{}.{:06} MHz", f / 1_000_000, f % 1_000_000))
            .unwrap_or_else(|| "no frequency".into()),
        c.modem,
        c.variant
            .as_deref()
            .map(|v| format!(" {v}"))
            .unwrap_or_default(),
        c.code()
    )
}

#[derive(Debug, PartialEq)]
pub struct Plan {
    /// One line per channel: `+` added, `~` changed, `=` unchanged, `local` kept local only.
    pub diff: Vec<String>,
    /// Anything to write?
    pub changed: bool,
}

/// Atlas -> config: the new channel list and what changes.
pub fn plan_pull(local: &[Channel], atlas: &[Value]) -> (Vec<Channel>, Plan) {
    let mut out: Vec<Channel> = local.to_vec();
    let (mut diff, mut changed) = (Vec::new(), false);
    let atlas: Vec<Channel> = atlas.iter().filter_map(from_atlas).collect();
    let pairs = pair(local, &atlas);
    for (i, p) in pairs.iter().enumerate() {
        let c = &mut out[i];
        match *p {
            Pair::Wild(j) => {
                // Converge: the row takes Atlas's variant (and code), so it matches exactly next time.
                c.variant = atlas[j].variant.clone();
                c.service_code = atlas[j].service_code.clone();
                diff.push(format!("~ {}  (variant from Atlas)", describe(c)));
                changed = true;
            }
            Pair::Exact(j) if c.code() != atlas[j].code() => {
                diff.push(format!(
                    "~ {}  (Atlas lists it under {})",
                    describe(c),
                    atlas[j].code()
                ));
                c.service_code = atlas[j].service_code.clone();
                changed = true;
            }
            Pair::Exact(_) => diff.push(format!("= {}", describe(c))),
            Pair::Ambiguous => diff.push(format!("? {}  ({AMBIGUOUS})", describe(c))),
            Pair::None => diff.push(format!("local {}  (not on Atlas; kept)", describe(c))),
        }
    }
    for (j, a) in atlas.iter().enumerate() {
        if !pairs.iter().any(|p| matched(*p) == Some(j)) {
            diff.push(format!("+ {}  (from Atlas)", describe(a)));
            out.push(a.clone());
            changed = true;
        }
    }
    (out, Plan { diff, changed })
}

/// An Atlas channel as a PUT body row: every field it has, so nothing is blanked.
fn atlas_input(a: &Value) -> Value {
    let mut o = json!({});
    for k in [
        "frequencyHz",
        "modem",
        "variant",
        "modemVersion",
        "serviceCode",
        "extraServiceCodes",
        "operatingHours",
        "antenna",
        "radioRange",
        "gridsquare",
        "baud",
        "notes",
        "compatSupportedModes",
    ] {
        // Atlas takes null as unset, and would refuse an empty gridsquare (not a locator).
        if !a[k].is_null() && !(k == "gridsquare" && a[k] == "") {
            o[k] = a[k].clone();
        }
    }
    o
}

/// Config -> Atlas: the PUT body (all of Atlas's channels plus ours) and what changes. Err when
/// the listing's channels are read-only or the body wouldn't be valid.
pub fn plan_push(
    local: &[Channel],
    atlas: &[Value],
    read_only: bool,
) -> Result<(Vec<Value>, Plan), String> {
    if read_only {
        return Err(
            "this is a claimed Winlink listing: its channels come from Winlink and \
                    can't be pushed (change them in Winlink; pull works)"
                .into(),
        );
    }
    let mut parsed = Vec::new();
    for a in atlas {
        // A row we can't read would be left out of the PUT, and Atlas deletes what's left out.
        parsed.push(from_atlas(a).ok_or_else(|| {
            format!("Atlas sent a channel this version can't read ({a}); not pushing")
        })?);
    }
    let pairs = pair(local, &parsed);
    if let Some(i) = pairs.iter().position(|p| *p == Pair::Ambiguous) {
        return Err(format!("{}: {AMBIGUOUS}", describe(&local[i])));
    }
    let (mut body, mut diff, mut changed) = (Vec::new(), Vec::new(), false);
    for (j, (a, ac)) in atlas.iter().zip(&parsed).enumerate() {
        let mut row = atlas_input(a);
        match pairs
            .iter()
            .position(|p| matched(*p) == Some(j))
            .map(|i| &local[i])
        {
            Some(c) if c.service_code.is_some() && c.code() != ac.code() => {
                c.check().map_err(|e| format!("{}: {e}", describe(c)))?;
                diff.push(format!("~ {}  (was under {})", describe(ac), ac.code()));
                row["serviceCode"] = json!(c.code());
                // Atlas drops an extra code equal to the main one; keep the list honest.
                if let Some(x) = row["extraServiceCodes"].as_array_mut() {
                    x.retain(|v| v.as_str() != Some(&c.code()));
                }
                changed = true;
            }
            Some(_) => diff.push(format!("= {}", describe(ac))),
            None => diff.push(format!(
                "atlas {}  (not in the config; kept on Atlas)",
                describe(ac)
            )),
        }
        body.push(row);
    }
    for (c, p) in local.iter().zip(&pairs) {
        if c.frequency_hz.is_none() {
            diff.push(format!("skip {}  (no frequency: local only)", describe(c)));
        } else if *p == Pair::None {
            // Only rows the push adds or changes are checked: Atlas's own rows go back as they are.
            c.check().map_err(|e| format!("{}: {e}", describe(c)))?;
            diff.push(format!("+ {}", describe(c)));
            let mut row =
                json!({"frequencyHz": c.frequency_hz, "modem": c.modem, "serviceCode": c.code()});
            if let Some(v) = c.variant.as_ref().filter(|v| !v.is_empty()) {
                row["variant"] = json!(v);
            }
            body.push(row);
            changed = true;
        }
    }
    if body.is_empty() {
        return Err("no channels with a frequency to push".into());
    }
    if body.len() > MAX_CHANNELS {
        return Err(format!(
            "{} channels: Atlas takes at most {MAX_CHANNELS}",
            body.len()
        ));
    }
    Ok((body, Plan { diff, changed }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// In the config only (sync off, or not on Atlas).
    Local,
    Atlas,
    Both,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Local => "local",
            Origin::Atlas => "atlas",
            Origin::Both => "both",
        }
    }
}

/// The channel list the beacon matches the dial against. Without an Atlas list (sync off, or no
/// successful pull yet): the config's. With one (pull): Atlas's channels (keeping our `host` for
/// detection), then config rows Atlas doesn't have, flagged local.
pub fn merged(local: &[Channel], atlas: Option<&[Channel]>) -> Vec<(Channel, Origin)> {
    let Some(atlas) = atlas else {
        return local.iter().map(|c| (c.clone(), Origin::Local)).collect();
    };
    let pairs = pair(local, atlas);
    let mut out: Vec<(Channel, Origin)> = atlas
        .iter()
        .enumerate()
        .map(|(j, a)| {
            match pairs
                .iter()
                .position(|p| matched(*p) == Some(j))
                .map(|i| &local[i])
            {
                Some(c) => (
                    Channel {
                        host: c.host.clone(),
                        ..a.clone()
                    },
                    Origin::Both,
                ),
                None => (a.clone(), Origin::Atlas),
            }
        })
        .collect();
    for (c, p) in local.iter().zip(&pairs) {
        if matched(*p).is_none() {
            out.push((c.clone(), Origin::Local));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(f: u64, modem: &str, variant: Option<&str>, code: Option<&str>) -> Channel {
        Channel {
            modem: modem.into(),
            variant: variant.map(String::from),
            frequency_hz: Some(f),
            service_code: code.map(String::from),
            host: None,
        }
    }

    fn atlas(f: u64, modem: &str, variant: Option<&str>, code: &str) -> Value {
        json!({"id": "x", "frequencyHz": f, "modem": modem, "variant": variant, "serviceCode": code,
               "extraServiceCodes": ["EMCOMM"], "notes": "on the hill", "antenna": "dipole", "operatingHours": "00-23",
               "baud": "0", "radioRange": "", "gridsquare": "DN17", "band": "20m", "modemLabel": "VARA HF"})
    }

    #[test]
    fn pull_adds_updates_and_keeps_local_rows() {
        let mut keep = ch(7_101_500, "vara-hf", None, None);
        keep.host = Some("127.0.0.1:8300".into());
        let local = vec![
            keep.clone(),
            ch(3_585_000, "ardop", Some("500"), None),
            Channel {
                frequency_hz: None,
                ..ch(1, "packet", None, None)
            },
        ];
        let a = vec![
            atlas(7_101_500, "vara-hf", None, "EMCOMM"),
            atlas(14_105_000, "vara-hf", Some("2300"), "PUBLIC"),
        ];
        let (out, plan) = plan_pull(&local, &a);
        assert!(plan.changed);
        assert_eq!(out.len(), 4, "nothing removed, one added: {out:?}");
        assert_eq!(out[0].service_code.as_deref(), Some("EMCOMM"), "Atlas wins");
        assert_eq!(
            out[0].host.as_deref(),
            Some("127.0.0.1:8300"),
            "our host stays"
        );
        assert_eq!(
            out[3],
            ch(14_105_000, "vara-hf", Some("2300"), Some("PUBLIC"))
        );
        assert!(
            plan.diff
                .iter()
                .any(|l| l.starts_with("local 3.585000 MHz ardop 500"))
        );
        assert!(
            plan.diff
                .iter()
                .any(|l| l.starts_with("local no frequency packet"))
        );
        // Again: nothing to do.
        let (again, plan2) = plan_pull(&out, &a);
        assert_eq!(again, out);
        assert!(!plan2.changed);
    }

    #[test]
    fn push_never_drops_or_blanks_atlas_rows() {
        let local = vec![
            ch(7_101_500, "vara-hf", None, Some("EMCOMM")),
            ch(3_585_000, "ardop", Some("500"), None),
            Channel {
                host: Some("127.0.0.1:8515".into()),
                ..ch(10_145_000, "ardop", Some("2000"), None)
            },
        ];
        let a = vec![
            atlas(7_101_500, "vara-hf", None, "PUBLIC"),
            atlas(14_105_000, "vara-hf", Some("2300"), "PUBLIC"),
        ];
        let (body, plan) = plan_push(&local, &a, false).unwrap();
        assert!(plan.changed);
        assert_eq!(body.len(), 4);
        // The Atlas-only channel goes back whole.
        let only = body
            .iter()
            .find(|r| r["frequencyHz"] == 14_105_000)
            .unwrap();
        assert_eq!(only["notes"], "on the hill");
        assert_eq!(only["extraServiceCodes"], json!(["EMCOMM"]));
        assert!(
            only.get("id").is_none() && only.get("band").is_none(),
            "only input fields"
        );
        // Ours wins on the shared one; its EMCOMM extra code doesn't repeat the main code.
        let shared = &body[0];
        assert_eq!(shared["serviceCode"], "EMCOMM");
        assert_eq!(shared["extraServiceCodes"], json!([]));
        assert_eq!(shared["antenna"], "dipole");
        // New rows: no host, ever.
        assert!(body.iter().all(|r| r.get("host").is_none()));
        assert!(body.iter().any(|r| r["frequencyHz"] == 3_585_000
            && r["variant"] == "500"
            && r["serviceCode"] == "PUBLIC"));
        // Nothing local to add and no code given: unchanged.
        let (_, p) = plan_push(&[ch(7_101_500, "vara-hf", None, None)], &a, false).unwrap();
        assert!(!p.changed, "{:?}", p.diff);
    }

    #[test]
    fn push_round_trips_what_atlas_sends() {
        let mut a = atlas(7_101_500, "mercury", None, "PUBLIC");
        a["gridsquare"] = json!("");
        a["compatSupportedModes"] = json!(null);
        // A Mercury row Atlas holds under PUBLIC goes back as it is (not checked, not changed).
        let (body, plan) = plan_push(
            &[ch(14_000_000, "vara-hf", None, None)],
            &[a.clone()],
            false,
        )
        .unwrap();
        assert!(plan.changed);
        assert_eq!(body[0]["serviceCode"], "PUBLIC");
        assert!(
            body[0].get("gridsquare").is_none() && body[0].get("compatSupportedModes").is_none()
        );
        let weird = json!({"id": "x", "frequencyKhz": 7101.5, "modem": "vara-hf"});
        assert!(
            plan_push(&[], &[a, weird], false)
                .unwrap_err()
                .contains("can't read")
        );
    }

    /// Configs written before variants (no `variant`) against Atlas rows that have one.
    #[test]
    fn variantless_rows_match_and_converge() {
        let freqs = [3_585_000, 7_101_500, 10_145_000, 14_105_000];
        let local: Vec<Channel> = freqs
            .iter()
            .map(|&f| ch(f, "vara-hf", None, None))
            .collect();
        let atlas_rows: Vec<Value> = freqs
            .iter()
            .map(|&f| atlas(f, "vara-hf", Some("2300"), "PUBLIC"))
            .collect();
        // Push of the unchanged config adds nothing (no duplicates on Atlas).
        let (body, p) = plan_push(&local, &atlas_rows, false).unwrap();
        assert!(!p.changed, "{:?}", p.diff);
        assert_eq!(body.len(), 4);
        // Pull fills in the variant; pulling again changes nothing; then push changes nothing.
        let (once, p1) = plan_pull(&local, &atlas_rows);
        assert!(
            p1.changed && p1.diff.iter().all(|l| l.starts_with("~ ")),
            "{:?}",
            p1.diff
        );
        assert_eq!(once.len(), 4, "no '+' copies: {once:?}");
        assert!(once.iter().all(|c| c.variant.as_deref() == Some("2300")));
        let (twice, p2) = plan_pull(&once, &atlas_rows);
        assert!(!p2.changed, "{:?}", p2.diff);
        assert_eq!(twice, once);
        assert!(!plan_push(&once, &atlas_rows, false).unwrap().1.changed);
        // The merged list uses Atlas's rows, not a local copy next to them.
        let a: Vec<Channel> = atlas_rows.iter().filter_map(from_atlas).collect();
        assert!(
            merged(&local, Some(&a))
                .iter()
                .all(|(_, o)| *o == Origin::Both)
        );
    }

    #[test]
    fn variantless_row_with_several_candidates_is_not_guessed() {
        let local = vec![ch(14_105_000, "vara-hf", None, None)];
        let a = vec![
            atlas(14_105_000, "vara-hf", Some("500"), "PUBLIC"),
            atlas(14_105_000, "vara-hf", Some("2300"), "PUBLIC"),
        ];
        assert!(
            plan_push(&local, &a, false)
                .unwrap_err()
                .contains("set the variant")
        );
        let (out, p) = plan_pull(&local, &a);
        assert!(
            p.diff[0].starts_with("? ") && p.diff[0].contains("set the variant"),
            "{:?}",
            p.diff
        );
        assert_eq!(out[0].variant, None, "not guessed");
        // Two variant-less rows can't both be the one Atlas row.
        let two = vec![
            ch(7_101_500, "vara-hf", None, None),
            ch(7_101_500, "vara-hf", None, Some("EMCOMM")),
        ];
        let one = vec![atlas(7_101_500, "vara-hf", Some("2300"), "PUBLIC")];
        assert!(plan_push(&two, &one, false).is_err());
    }

    #[test]
    fn push_refusals() {
        let a = vec![atlas(7_101_500, "vara-hf", None, "PUBLIC")];
        assert!(plan_push(&[], &a, true).unwrap_err().contains("Winlink"));
        assert!(
            plan_push(&[], &[], false)
                .unwrap_err()
                .contains("no channels")
        );
        let bad = ch(7_000_000, "vara-hf", Some("500"), Some("MERCURY"));
        assert!(
            plan_push(&[bad], &a, false)
                .unwrap_err()
                .contains("names the modem")
        );
        let many: Vec<_> = (0..65)
            .map(|i| ch(7_000_000 + i * 10_000, "vara-hf", None, None))
            .collect();
        assert!(
            plan_push(&many, &[], false)
                .unwrap_err()
                .contains("at most 64")
        );
    }

    #[test]
    fn merged_list() {
        let mut l = ch(7_101_500, "vara-hf", None, None);
        l.host = Some("127.0.0.1:8300".into());
        let local = vec![l, ch(3_585_000, "ardop", None, None)];
        assert!(
            merged(&local, None)
                .iter()
                .all(|(_, o)| *o == Origin::Local)
        );
        let a = vec![
            ch(7_101_500, "vara-hf", None, Some("PUBLIC")),
            ch(14_105_000, "vara-hf", Some("2300"), None),
        ];
        let m = merged(&local, Some(&a));
        let o: Vec<_> = m
            .iter()
            .map(|(c, o)| (c.frequency_hz.unwrap(), *o))
            .collect();
        assert_eq!(
            o,
            [
                (7_101_500, Origin::Both),
                (14_105_000, Origin::Atlas),
                (3_585_000, Origin::Local)
            ]
        );
        assert_eq!(m[0].0.host.as_deref(), Some("127.0.0.1:8300"));
        // A variant of None and "" are the same channel.
        let empty = ch(7_101_500, "vara-hf", Some(""), None);
        assert_eq!(empty.key().unwrap().2, "");
    }
}
