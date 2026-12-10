//! `openrms-beacon tui`: a keyboard-driven terminal client of the control socket. It only calls
//! the socket's methods (it never reads the key, and never touches the rig), so it shows what the
//! daemon shows and changes what `config set` / `status down` change.
//!
//! `App` holds the state; `draw` renders it and `on_key` handles a key. The transport and the
//! clock are passed in, so tests drive it with a TestBackend and a real socket.

use crate::ipc::CallError;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Row, Table, Tabs, Wrap};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// The socket: a method and its params to the result, as `ipc::request`.
pub type Req<'a> = dyn FnMut(&str, Value) -> Result<Value, CallError> + 'a;

const REFRESH: Duration = Duration::from_secs(2);
/// `state.get` asks Atlas, so it is not polled with the rest.
const ATLAS_EVERY_S: u64 = 60;
const LOG_LINES: u64 = 1000;
pub const MIN_W: u16 = 60;
pub const MIN_H: u16 = 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Status,
    Channels,
    Log,
    Declare,
    Config,
}
const TABS: [Tab; 5] = [
    Tab::Status,
    Tab::Channels,
    Tab::Log,
    Tab::Declare,
    Tab::Config,
];

impl Tab {
    fn title(self) -> &'static str {
        match self {
            Tab::Status => "Status",
            Tab::Channels => "Channels",
            Tab::Log => "Log",
            Tab::Declare => "Declare state",
            Tab::Config => "Config",
        }
    }
    fn index(self) -> usize {
        TABS.iter().position(|t| *t == self).unwrap_or(0)
    }
}

#[derive(PartialEq, Eq, Debug)]
pub enum Action {
    None,
    Quit,
    /// Open $EDITOR on the full config (the caller leaves the terminal first).
    Edit,
}

pub const STATES: [&str; 3] = ["down", "offline", "ok"];

/// What a declared state does to the listings (TUI and GUI).
pub const DECLARE_HELP: &str = "While marked, an openRMS listing leaves the Winlink feed (Pat's \
    list); a claimed Winlink listing leaves it only if your callsign is verified, else the mark \
    shows on the openRMS site only. Send again to renew. Needs gateways:write; 30 changes an \
    hour per key.";

/// The scalars the Config screen edits, with a short explanation.
pub const KEYS: [(&str, &str); 8] = [
    ("beacon.heartbeat_s", "seconds between periodic heartbeats"),
    (
        "beacon.report_frequency",
        "send the dial frequency (polls rigctld)",
    ),
    ("beacon.report_busy", "send busy when a modem session is up"),
    ("beacon.report_detected", "send what detection found"),
    ("detect.enabled", "look for listening modem ports"),
    ("detect.interval_s", "seconds between detection runs"),
    ("rig.rigctld", "rigctld host:port (read-only use)"),
    ("rig.poll_s", "seconds between rigctld reads"),
];

pub struct App {
    pub tab: Tab,
    /// Unix seconds of the last refresh: the clock for ages and the until preview.
    pub now: u64,
    pub snap: Option<Value>,
    /// Why the daemon did not answer, when it didn't.
    pub down: Option<String>,
    /// Per node callsign: Atlas's view (`state.get`) or why it failed.
    pub atlas: Vec<(String, Result<Value, String>)>,
    atlas_at: Option<u64>,
    /// Leave `state.get` to the caller (a worker thread): refresh only names the callsigns due
    /// in `atlas_due`, so a slow Atlas never stalls the screen.
    pub atlas_async: bool,
    pub atlas_due: Option<Vec<String>>,
    pub logs: Vec<String>,
    /// Log lines scrolled back from the end; 0 follows.
    pub back: usize,
    /// The last outcome: (ok, text).
    pub msg: Option<(bool, String)>,
    /// Declare form: index into STATES, note, until, and the selected field (0..3).
    pub state: usize,
    pub note: String,
    pub until: String,
    pub field: usize,
    /// Config screen: file path, its text, the selected key, and an edited text the beacon
    /// refused (reopened by the next `e`).
    pub cfg_path: String,
    pub cfg_toml: String,
    pub sel: usize,
    pub rejected: Option<String>,
    /// Text being typed into the selected field; keys go here while it is Some.
    pub edit: Option<String>,
    /// Channels screen: the selected row, the open add/edit form, a pending delete, and a
    /// pull/push preview waiting for `y`.
    pub chan_sel: usize,
    pub form: Option<ChanForm>,
    pub chan_delete: Option<usize>,
    pub preview: Option<(&'static str, Value)>,
    /// The config's channels when the form opened or delete was asked: what the change is
    /// made to, and the `base` the beacon checks (so a change made meanwhile is refused).
    pub chan_base: Vec<crate::config::Channel>,
}

/// The channel add/edit form. `index`: the config row being edited, None for a new one.
#[derive(Clone, Debug, Default)]
pub struct ChanForm {
    pub index: Option<usize>,
    pub fields: [String; 5],
    pub field: usize,
    /// Why the beacon refused it (shown under the form; the form stays open).
    pub error: Option<String>,
}

pub const FORM_LABELS: [&str; 5] = ["modem", "variant", "frequency", "service code", "host"];
pub const FORM_HINTS: [&str; 5] = [
    "vara-hf, vara-fm, ardop, packet, pactor, mercury, ...",
    "e.g. 2300 (VARA HF), NARROW (VARA FM); empty: Atlas's default",
    "14.110 (MHz), 14110kHz or 14110000 (Hz)",
    "empty: PUBLIC; MERCURY, XARA... only for those modems",
    "the modem's local host:port, for detection; may be empty",
];

/// One row of the Channels table. `index`: the config row (None: on Atlas only, not editable).
#[derive(Clone, Debug, PartialEq)]
pub struct ChanRow {
    pub index: Option<usize>,
    pub current: bool,
    /// modem (+variant), frequency, service code, host, where it comes from.
    pub cells: [String; 5],
}

impl App {
    pub fn new() -> App {
        App {
            tab: Tab::Status,
            now: 0,
            snap: None,
            down: None,
            atlas: Vec::new(),
            atlas_at: None,
            atlas_async: false,
            atlas_due: None,
            logs: Vec::new(),
            back: 0,
            msg: None,
            state: 0,
            note: String::new(),
            until: String::new(),
            field: 0,
            cfg_path: String::new(),
            cfg_toml: String::new(),
            sel: 0,
            rejected: None,
            edit: None,
            chan_sel: 0,
            form: None,
            chan_delete: None,
            preview: None,
            chan_base: Vec::new(),
        }
    }

    /// Ask the daemon for everything shown. `atlas`: also ask Atlas now, not just once a minute.
    pub fn refresh(&mut self, req: &mut Req, now: u64, atlas: bool) {
        self.now = now;
        match req("status", Value::Null) {
            Ok(v) => {
                self.snap = Some(v);
                self.down = None;
            }
            Err(e) => {
                self.snap = None;
                self.down = Some(match e {
                    CallError::NoDaemon(p) => crate::no_daemon_hint(&p),
                    CallError::Failed(e) => e,
                });
                return;
            }
        }
        if let Ok(v) = req("logs.tail", json!({"n": LOG_LINES})) {
            self.logs = strings(&v["lines"]);
        }
        if let Ok(v) = req("config.get", Value::Null) {
            self.cfg_path = v["path"].as_str().unwrap_or_default().into();
            self.cfg_toml = v["toml"].as_str().unwrap_or_default().into();
        }
        let stale = self.atlas_at.is_none_or(|t| now >= t + ATLAS_EVERY_S);
        // A daemon that just started has no nodes in its snapshot until its first tick.
        if atlas || stale || self.atlas.len() != self.nodes().len() {
            self.atlas_at = Some(now);
            let cs: Vec<String> = self
                .nodes()
                .iter()
                .map(|n| n["callsign"].as_str().unwrap_or_default().to_string())
                .collect();
            if self.atlas_async {
                if self.atlas.len() != cs.len() {
                    // Placeholders until the worker answers, so this isn't asked again at once.
                    self.atlas = cs
                        .iter()
                        .map(|c| (c.clone(), Err("asking Atlas...".into())))
                        .collect();
                }
                self.atlas_due = Some(cs);
            } else {
                self.atlas = fetch_atlas(req, &cs);
            }
        }
    }

    fn nodes(&self) -> Vec<Value> {
        self.snap
            .as_ref()
            .and_then(|s| s["nodes"].as_array().cloned())
            .unwrap_or_default()
    }

    pub fn on_key(&mut self, k: KeyEvent, req: &mut Req, now: u64) -> Action {
        // Windows also reports releases.
        if k.kind != KeyEventKind::Press {
            return Action::None;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        if self.form.is_some() && self.tab == Tab::Channels {
            self.form_key(k, req, now);
            return Action::None;
        }
        if let Some(buf) = &mut self.edit {
            match k.code {
                KeyCode::Esc => self.edit = None,
                KeyCode::Enter => {
                    let text = self.edit.take().unwrap_or_default();
                    self.commit(text, req, now);
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => buf.push(c),
                _ => {}
            }
            return Action::None;
        }
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
            KeyCode::Tab => self.tab = TABS[(self.tab.index() + 1) % TABS.len()],
            KeyCode::BackTab => self.tab = TABS[(self.tab.index() + TABS.len() - 1) % TABS.len()],
            KeyCode::Char(c @ '1'..='5') => self.tab = TABS[c as usize - '1' as usize],
            KeyCode::Char('r') => {
                self.refresh(req, now, true);
                self.msg = Some((true, "refreshed".into()));
            }
            code => return self.tab_key(code, req, now),
        }
        Action::None
    }

    fn tab_key(&mut self, code: KeyCode, req: &mut Req, now: u64) -> Action {
        match (self.tab, code) {
            (Tab::Log, KeyCode::Up | KeyCode::Char('k')) => self.scroll(1),
            (Tab::Log, KeyCode::Down | KeyCode::Char('j')) => self.scroll(-1),
            (Tab::Log, KeyCode::PageUp) => self.scroll(10),
            (Tab::Log, KeyCode::PageDown) => self.scroll(-10),
            (Tab::Log, KeyCode::Home) => self.back = self.logs.len(),
            (Tab::Log, KeyCode::End | KeyCode::Char('f')) => self.back = 0,
            (Tab::Declare, KeyCode::Up) => self.field = self.field.saturating_sub(1),
            (Tab::Declare, KeyCode::Down) => self.field = (self.field + 1).min(2),
            (Tab::Declare, KeyCode::Left) if self.field == 0 => {
                self.state = (self.state + STATES.len() - 1) % STATES.len()
            }
            (Tab::Declare, KeyCode::Right | KeyCode::Enter) if self.field == 0 => {
                self.state = (self.state + 1) % STATES.len()
            }
            (Tab::Declare, KeyCode::Enter) => {
                self.edit = Some(
                    if self.field == 1 {
                        &self.note
                    } else {
                        &self.until
                    }
                    .clone(),
                )
            }
            (Tab::Declare, KeyCode::Char('s')) => self.submit(STATES[self.state], req, now),
            (Tab::Declare, KeyCode::Char('c')) => self.submit("ok", req, now),
            (Tab::Config, KeyCode::Up) => self.sel = self.sel.saturating_sub(1),
            (Tab::Config, KeyCode::Down) => self.sel = (self.sel + 1).min(KEYS.len() - 1),
            (Tab::Config, KeyCode::Enter) => {
                self.edit = Some(self.value(KEYS[self.sel].0).unwrap_or_default())
            }
            (Tab::Config, KeyCode::Char('e')) => return Action::Edit,
            (Tab::Channels, code) => self.channels_key(code, req, now),
            _ => {}
        }
        Action::None
    }

    fn channels_key(&mut self, code: KeyCode, req: &mut Req, now: u64) {
        let n = self.channel_rows().len();
        let confirm = matches!(code, KeyCode::Char('y'));
        if let (Some(i), true) = (self.chan_delete.take(), confirm) {
            return self.chan_remove(i, req, now);
        }
        if self.preview.is_some() {
            if confirm {
                self.preview_apply(req, now);
            } else {
                self.preview = None;
                self.msg = Some((true, "nothing changed".into()));
            }
            return;
        }
        let sel = self.channel_rows().get(self.chan_sel).and_then(|r| r.index);
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.chan_sel = self.chan_sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.chan_sel = (self.chan_sel + 1).min(n.saturating_sub(1))
            }
            KeyCode::Char('a') => self.form_open(None),
            KeyCode::Enter | KeyCode::Char('e') if sel.is_some() => self.form_open(sel),
            KeyCode::Char('d') if sel.is_some() => {
                self.delete_ask(sel);
                self.msg = Some((
                    true,
                    "delete this channel from the config? y deletes, any other key keeps it".into(),
                ));
            }
            KeyCode::Enter | KeyCode::Char('e' | 'd') => self.msg = Some((
                false,
                "that row is on Atlas only: change it on the website, or pull it into the config"
                    .into(),
            )),
            KeyCode::Char('p') => self.preview_ask("channels.pull", req),
            KeyCode::Char('u') => self.preview_ask("channels.push", req),
            _ => {}
        }
    }

    fn form_key(&mut self, k: KeyEvent, req: &mut Req, now: u64) {
        let Some(f) = &mut self.form else { return };
        match k.code {
            KeyCode::Esc => self.form = None,
            KeyCode::Enter => self.form_save(req, now),
            KeyCode::Up | KeyCode::BackTab => f.field = f.field.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => f.field = (f.field + 1).min(4),
            KeyCode::Backspace => {
                f.fields[f.field].pop();
            }
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                f.fields[f.field].push(c)
            }
            _ => {}
        }
    }

    /// The config's channels as the file has them now.
    pub fn config_channels(&self) -> Vec<crate::config::Channel> {
        crate::config::Config::parse(&self.cfg_toml)
            .ok()
            .and_then(|c| c.node.into_iter().next())
            .map(|n| n.channel)
            .unwrap_or_default()
    }

    /// The config's channels (numbered, editable), then Atlas's others (sync pull), with where
    /// each comes from and which one the dial is on.
    pub fn channel_rows(&self) -> Vec<ChanRow> {
        let snap: Vec<Value> = self
            .nodes()
            .first()
            .and_then(|n| n["channels"].as_array().cloned())
            .unwrap_or_default();
        let sync = self
            .snap
            .as_ref()
            .is_some_and(|s| s["sync"]["channels"].as_str().is_some_and(|m| m != "off"));
        let cells =
            |modem: &str, variant: &str, f: Option<u64>, code: String, host: &str, origin: &str| {
                [
                    format!("{modem} {variant}").trim().to_string(),
                    f.map(mhz).unwrap_or("-".into()),
                    code,
                    if host.is_empty() {
                        "(default port)".into()
                    } else {
                        host.into()
                    },
                    origin.into(),
                ]
            };
        let config = self.config_channels();
        // Matched as sync matches them (a row without a variant finds its one Atlas row).
        let snap_ch: Vec<crate::config::Channel> = snap
            .iter()
            .map(|x| crate::channels::from_atlas(x).unwrap_or_default())
            .collect();
        let pairs = crate::channels::pair(&config, &snap_ch);
        let mut rows: Vec<ChanRow> = config
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let s = match pairs[i] {
                    crate::channels::Pair::Exact(j) | crate::channels::Pair::Wild(j) => snap.get(j),
                    _ => None,
                };
                let origin = match s.map(|x| x["origin"].as_str().unwrap_or("")) {
                    Some("both") => "config + Atlas",
                    _ if sync => "local only",
                    _ => "config",
                };
                ChanRow {
                    index: Some(i),
                    current: s.is_some_and(|x| x["current"] == true),
                    cells: cells(
                        &c.modem,
                        c.variant.as_deref().unwrap_or(""),
                        c.frequency_hz,
                        c.code(),
                        c.host.as_deref().unwrap_or(""),
                        origin,
                    ),
                }
            })
            .collect();
        for x in snap.iter().filter(|x| x["origin"] == "atlas") {
            rows.push(ChanRow {
                index: None,
                current: x["current"] == true,
                cells: cells(
                    &text(&x["modem"]),
                    x["variant"].as_str().unwrap_or(""),
                    x["frequencyHz"].as_u64(),
                    text(&x["serviceCode"]),
                    "",
                    "Atlas only",
                ),
            });
        }
        rows
    }

    /// Ask before deleting config row `index` (the list is taken now).
    pub fn delete_ask(&mut self, index: Option<usize>) {
        self.chan_base = self.config_channels();
        self.chan_delete = index;
    }

    /// Open the form on config row `index`, or empty for a new channel.
    pub fn form_open(&mut self, index: Option<usize>) {
        self.chan_base = self.config_channels();
        let fields = index
            .and_then(|i| self.chan_base.get(i).map(crate::channels::fields))
            .unwrap_or_default();
        self.form = Some(ChanForm {
            index,
            fields,
            field: 0,
            error: None,
        });
    }

    /// Check the form and save the list through `channels.set`; a refusal stays in the form.
    pub fn form_save(&mut self, req: &mut Req, now: u64) {
        let Some(f) = self.form.clone() else { return };
        let mut fields = f.fields.clone();
        if f.index.is_none() && fields[1].trim().is_empty() {
            // A new row gets Atlas's default variant, so it can't miss the channel on Atlas.
            let m = fields[0].trim().to_ascii_lowercase();
            fields[1] = crate::config::default_variant(&m).unwrap_or("").into();
        }
        let c = match crate::channels::from_fields(&fields) {
            Ok(c) => c,
            Err(e) => {
                self.form.as_mut().unwrap().error = Some(e);
                return;
            }
        };
        let base = self.chan_base.clone();
        let mut list = base.clone();
        match f.index {
            Some(i) if i < list.len() => list[i] = c,
            _ => list.push(c),
        }
        match self.save_channels(list, base, req, now) {
            Ok(m) => {
                self.form = None;
                self.msg = Some((true, m));
            }
            Err(e) => self.form.as_mut().unwrap().error = Some(e),
        }
    }

    pub fn chan_remove(&mut self, i: usize, req: &mut Req, now: u64) {
        let base = self.chan_base.clone();
        let mut list = base.clone();
        if i >= list.len() {
            return;
        }
        let gone = list.remove(i);
        self.msg = Some(match self.save_channels(list, base, req, now) {
            Ok(_) => (
                true,
                format!(
                    "removed {} from the config (old copy kept as .bak)",
                    crate::channels::describe(&gone)
                ),
            ),
            Err(e) => (false, format!("not removed: {e}")),
        });
        self.chan_sel = self
            .chan_sel
            .min(self.channel_rows().len().saturating_sub(1));
    }

    fn save_channels(
        &mut self,
        list: Vec<crate::config::Channel>,
        base: Vec<crate::config::Channel>,
        req: &mut Req,
        now: u64,
    ) -> Result<String, String> {
        let r = req("channels.set", json!({"channels": list, "base": base})).map_err(err_text)?;
        self.refresh(req, now, false);
        Ok(match r["reload"]["error"].as_str() {
            Some(e) => format!("saved, but the reload failed: {e}"),
            None => "saved and reloaded".into(),
        })
    }

    /// `p` / `u`: ask the beacon what a pull or push would change; `y` then applies it.
    pub fn preview_ask(&mut self, method: &'static str, req: &mut Req) {
        self.msg = Some(match req(method, json!({})) {
            Ok(r) if r["changed"] == true => {
                self.preview = Some((method, r["diff"].clone()));
                (
                    true,
                    format!(
                        "{}: y applies, any other key cancels",
                        if method == "channels.pull" {
                            "pull into the config"
                        } else {
                            "push to Atlas"
                        }
                    ),
                )
            }
            Ok(_) => (true, "nothing to change: the config and Atlas agree".into()),
            Err(e) => (false, err_text(e)),
        });
    }

    pub fn preview_apply(&mut self, req: &mut Req, now: u64) {
        let Some((method, diff)) = self.preview.take() else {
            return;
        };
        self.msg = Some(match req(method, json!({"apply": true, "diff": diff})) {
            Ok(r) if method == "channels.push" => (
                true,
                format!(
                    "Atlas: {} added, {} updated, nothing removed",
                    r["result"]["added"], r["result"]["updated"]
                ),
            ),
            Ok(_) => (
                true,
                "pulled into the config (old copy kept as .bak)".into(),
            ),
            Err(e) => (false, err_text(e)),
        });
        self.refresh(req, now, false);
    }

    fn scroll(&mut self, by: isize) {
        self.back = self.back.saturating_add_signed(by).min(self.logs.len());
    }

    /// Finish typing into the selected field.
    fn commit(&mut self, text: String, req: &mut Req, now: u64) {
        match self.tab {
            Tab::Declare if self.field == 1 => self.note = text,
            Tab::Declare => self.until = text,
            // Empty: nothing to send (a value can't be unset from here).
            Tab::Config if text.trim().is_empty() => {}
            Tab::Config => self.set_value(KEYS[self.sel].0, text, req, now),
            _ => {}
        }
    }

    /// One config value through `config.set`, as `config set` takes it: JSON if it parses
    /// (numbers, true/false), else a string.
    pub fn set_value(&mut self, key: &str, text: String, req: &mut Req, now: u64) {
        let v = serde_json::from_str(&text).unwrap_or(Value::String(text));
        self.msg = Some(match req("config.set", json!({"set": {key: v}})) {
            Ok(r) => match r["reload"]["error"].as_str() {
                Some(e) => (false, format!("saved {key}, but the reload failed: {e}")),
                None => (true, format!("saved {key} and reloaded")),
            },
            Err(e) => (false, err_text(e)),
        });
        self.refresh(req, now, false);
    }

    /// Declare `down|offline` (with note and until) or clear (`ok`), through the daemon.
    pub fn submit(&mut self, state: &str, req: &mut Req, now: u64) {
        let until = match self.until.trim() {
            "" => None,
            _ if state == "ok" => None,
            u => match crate::when::until(u, now) {
                Ok(u) => Some(u),
                Err(e) => {
                    self.msg = Some((false, e));
                    return;
                }
            },
        };
        let note = Some(self.note.trim().to_string()).filter(|n| !n.is_empty());
        let (method, params) = crate::declare_call(state, note, until);
        self.msg = Some(match req(method, params) {
            Ok(r) => (true, declared_text(&r)),
            Err(e) => (false, err_text(e)),
        });
        self.refresh(req, now, true);
    }

    /// A config value as TOML text, from the file the daemon reads.
    pub fn value(&self, key: &str) -> Option<String> {
        let doc: toml::Table = self.cfg_toml.parse().ok()?;
        let (sect, name) = key.split_once('.')?;
        Some(match doc.get(sect)?.get(name)? {
            toml::Value::String(s) => s.clone(),
            v => v.to_string(),
        })
    }

    /// `e`: the whole file (or the text the beacon last refused) in `editor`, then `config.set`.
    /// Run with the terminal restored.
    pub fn edit_toml(&mut self, req: &mut Req, editor: &str, now: u64) {
        let start = self
            .rejected
            .take()
            .unwrap_or_else(|| self.cfg_toml.clone());
        self.msg = Some(match edit_text(editor, &start) {
            Err(e) => {
                self.rejected = Some(start);
                (false, format!("editor: {e}"))
            }
            Ok(t) if t == self.cfg_toml => (true, "no change".into()),
            Ok(t) => {
                self.save_toml(t, req, now);
                return;
            }
        });
        self.refresh(req, now, false);
    }

    /// The whole file through `config.set`; refused text is kept in `rejected`.
    pub fn save_toml(&mut self, t: String, req: &mut Req, now: u64) {
        self.msg = Some(match req("config.set", json!({"toml": t})) {
            Ok(r) => match r["reload"]["error"].as_str() {
                Some(e) => (false, format!("saved, but the reload failed: {e}")),
                None => (true, "saved and reloaded".into()),
            },
            Err(e) => {
                self.rejected = Some(t);
                (
                    false,
                    format!("not saved: {} (e reopens your text)", err_text(e)),
                )
            }
        });
        self.refresh(req, now, false);
    }

    pub fn draw(&self, f: &mut Frame) {
        let area = f.area();
        if area.width < MIN_W || area.height < MIN_H {
            let p = Paragraph::new(format!(
                "Terminal too small ({}x{}); openrms-beacon tui needs {MIN_W}x{MIN_H}. q quits.",
                area.width, area.height
            ))
            .wrap(Wrap { trim: true });
            f.render_widget(p, area);
            return;
        }
        let [top, body, msg, hints] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(2),
        ])
        .areas(area);
        let titles = TABS
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{} {}", i + 1, t.title()));
        f.render_widget(
            Tabs::new(titles)
                .select(self.tab.index())
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
            top,
        );
        let block = Block::new()
            .borders(Borders::TOP)
            .title(format!(" openrms-beacon: {} ", self.tab.title()));
        let inner = block.inner(body);
        f.render_widget(block, body);
        if let Some(why) = &self.down {
            let mut l = vec![
                Line::styled(
                    "The beacon daemon is not answering.",
                    Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Line::raw(""),
            ];
            l.extend(why.lines().map(|w| Line::raw(w.to_string())));
            l.extend([Line::raw(""), Line::raw("Trying again every 2 s.")]);
            let p = Paragraph::new(l).wrap(Wrap { trim: false });
            f.render_widget(p, inner);
        } else {
            match self.tab {
                Tab::Status => self.draw_status(f, inner),
                Tab::Channels => self.draw_channels(f, inner),
                Tab::Log => self.draw_log(f, inner),
                Tab::Declare => self.draw_declare(f, inner),
                Tab::Config => self.draw_config(f, inner),
            }
        }
        if let Some((ok, m)) = &self.msg {
            let color = if *ok { Color::Green } else { Color::Red };
            f.render_widget(Paragraph::new(m.clone()).style(Style::new().fg(color)), msg);
        }
        f.render_widget(
            Paragraph::new(self.hints()).style(Style::new().add_modifier(Modifier::DIM)),
            hints,
        );
    }

    /// Two lines, each under 60 columns: this screen's keys, then the global ones.
    fn hints(&self) -> Vec<Line<'static>> {
        if self.edit.is_some() {
            return vec![Line::raw("typing: Enter keeps  Esc cancels  Ctrl-C quits")];
        }
        if self.form.is_some() && self.tab == Tab::Channels {
            return vec![
                Line::raw("Up/Down field  type to change  Backspace"),
                Line::raw("Enter saves  Esc cancels  Ctrl-C quits"),
            ];
        }
        let tab = match self.tab {
            Tab::Log => "Up/Down PgUp/PgDn scroll  Home top  End/f follow",
            Tab::Declare => "Up/Down field  Left/Right state  Enter edit  s send  c clear",
            Tab::Config => "Up/Down key  Enter edit  e $EDITOR",
            Tab::Channels => "Up/Down  a add  Enter edit  d delete  p pull  u push",
            _ => "",
        };
        vec![
            Line::raw(tab),
            Line::raw("Tab/1-5 screens  r refresh  q quit"),
        ]
    }

    fn draw_status(&self, f: &mut Frame, area: Rect) {
        f.render_widget(
            Paragraph::new(self.status_lines()).wrap(Wrap { trim: false }),
            area,
        );
    }

    /// The Status screen as lines (TUI and GUI); red/yellow mark errors/warnings, and the words
    /// say the same.
    pub fn status_lines(&self) -> Vec<Line<'static>> {
        let Some(s) = &self.snap else {
            return Vec::new();
        };
        let mut l = vec![
            Line::raw(format!(
                "{}  up since {}",
                text(&s["software"]),
                text(&s["started"])
            )),
            Line::raw(format!("config {}", text(&s["config"]))),
            Line::raw(format!("atlas  {}", text(&s["atlas"]))),
            Line::raw(format!(
                "key    from {}, expires {}{}{}",
                text(&s["key"]["from"]),
                text(&s["key"]["expires"]),
                s["key"]["expires"]
                    .as_str()
                    .and_then(|e| self.until_text(e))
                    .map(|d| format!(" (in {d})"))
                    .unwrap_or_default(),
                match s["key"]["renewable"].as_bool() {
                    Some(true) => ", renews itself",
                    Some(false) => ", not renewable: run login before it expires",
                    None => "",
                }
            )),
            Line::raw(format!(
                "report frequency {}, detected {}",
                on(&s["reporting"]["frequency"]),
                on(&s["reporting"]["detected"])
            )),
        ];
        if let Some(e) = s["rig"]["error"].as_str() {
            l.push(red(format!("rigctld: {e}")));
        }
        for n in self.nodes() {
            let cs = text(&n["callsign"]);
            l.push(Line::raw(""));
            l.push(Line::styled(
                format!("node {cs} ({})", text(&n["id"])),
                Style::new().add_modifier(Modifier::BOLD),
            ));
            let last = &n["lastHeartbeat"];
            let age = last["at"]
                .as_str()
                .and_then(|a| self.ago(a))
                .unwrap_or_else(|| "?".into());
            l.push(match last["ok"].as_bool() {
                Some(true) => Line::raw(format!("  last heartbeat ok, {age} ago")),
                Some(false) => red(format!(
                    "  last heartbeat FAILED {age} ago: {}",
                    text(&last["error"])
                )),
                None => Line::raw("  no heartbeat yet"),
            });
            let warnings = strings(&last["warnings"]);
            if !warnings.is_empty() {
                l.push(Line::styled(
                    format!("  Atlas warnings: {}", warnings.join(", ")),
                    Style::new().fg(Color::Yellow),
                ));
            }
            let lim = &n["limiter"];
            l.push(Line::raw(format!(
                "  rate limit: {}/{} beats this hour{}{}{}",
                text(&lim["sentLastHour"]),
                text(&lim["hourlyCap"]),
                lim["nextBeat"]
                    .as_str()
                    .map(|t| match self.until_text(t) {
                        Some(d) => format!(", next in {d}"),
                        None => ", next now".into(),
                    })
                    .unwrap_or_default(),
                match lim["failures"].as_u64() {
                    Some(0) | None => String::new(),
                    Some(n) => format!(", {n} failures in a row (backing off)"),
                },
                lim["holdUntil"]
                    .as_str()
                    .map(|t| format!(", Atlas asked to wait until {t}"))
                    .unwrap_or_default(),
            )));
            match self.atlas.iter().find(|(c, _)| *c == cs).map(|(_, r)| r) {
                Some(Ok(g)) => {
                    l.push(Line::raw(format!(
                        "  Atlas listing: {} {}",
                        text(&g["source"]),
                        text(&g["status"])
                    )));
                    l.push(declared_line(&g["declared"]));
                }
                Some(Err(e)) => l.push(red(format!("  Atlas: {e}"))),
                None => l.push(Line::raw("  Atlas: not asked yet (r asks now)")),
            }
            if n["declaredActive"] == true {
                l.push(Line::styled(
                    "  declared state is active: heartbeats don't put it back on the air",
                    Style::new().fg(Color::Yellow),
                ));
            }
        }
        l
    }

    /// The Channels screen: lines above the table, then rows (current?, node, modem,
    /// frequency, host).
    #[allow(clippy::type_complexity)]
    /// The Channels screen's lines above the table: dial, detection, sync, warnings.
    pub fn channels_view(&self) -> Vec<Line<'static>> {
        let Some(s) = &self.snap else {
            return Vec::new();
        };
        let mut head = vec![match (
            s["reporting"]["frequency"].as_bool(),
            s["rig"]["frequencyHz"].as_u64(),
        ) {
            (Some(false), _) => Line::raw(
                "frequency reporting is off (beacon.report_frequency), so rigctld is not read",
            ),
            (_, Some(hz)) => Line::raw(format!("dial {}", mhz(hz))),
            _ => red(format!(
                "dial unknown: {}",
                s["rig"]["error"].as_str().unwrap_or("no rigctld read yet")
            )),
        }];
        let detect = if s["detect"]["enabled"] == true {
            let lines = strings(&s["detect"]["lines"]);
            if lines.is_empty() {
                "detection: on, nothing found yet".into()
            } else {
                format!("detection: {}", lines.join("; "))
            }
        } else {
            "detection: off (detect.enabled)".to_string()
        };
        head.push(Line::raw(detect));
        head.push(Line::raw(match s["sync"]["channels"].as_str() {
            Some("pull") => format!(
                "sync: pull: Atlas's channels are used, refreshed every {} h",
                text(&s["sync"]["everyH"])
            ),
            Some("push") => format!(
                "sync: push: the config's channels go to Atlas every {} h",
                text(&s["sync"]["everyH"])
            ),
            _ => "sync: off (beacon.sync_channels); pull and push on request".into(),
        }));
        for n in self.nodes() {
            let unlisted = strings(&n["lastHeartbeat"]["warnings"])
                .iter()
                .any(|w| w == "frequency_unlisted");
            if unlisted {
                head.push(Line::styled(
                    format!(
                        "{}: Atlas says frequency_unlisted: the dial is not on a channel Atlas \
                         lists for this gateway. Add the channel and push it to Atlas, or retune.",
                        text(&n["callsign"])
                    ),
                    Style::new().fg(Color::Yellow),
                ));
            }
        }
        if let Some(n) = self.nodes().first() {
            if let Some(why) = n["syncStopped"].as_str() {
                head.push(red(format!(
                    "channel sync stopped until the next reload: {why}"
                )));
            }
        }
        head
    }

    fn draw_channels(&self, f: &mut Frame, area: Rect) {
        let mut head = self.channels_view();
        let rows = self.channel_rows();
        // Below the table: the form, or a pull/push preview.
        let mut below: Vec<Line> = Vec::new();
        if let Some(fm) = &self.form {
            below.push(
                Line::raw(if fm.index.is_some() {
                    "Edit channel"
                } else {
                    "New channel"
                })
                .style(Style::new().add_modifier(Modifier::BOLD)),
            );
            for (i, l) in FORM_LABELS.iter().enumerate() {
                let sel = i == fm.field;
                let val = format!("{:>13}: {}{}", l, fm.fields[i], if sel { "_" } else { "" });
                below.push(if sel {
                    Line::from(vec![
                        Span::styled(val, Style::new().add_modifier(Modifier::REVERSED)),
                        Span::raw(format!("  {}", FORM_HINTS[i]))
                            .style(Style::new().add_modifier(Modifier::DIM)),
                    ])
                } else {
                    Line::raw(val)
                });
            }
            if let Some(e) = &fm.error {
                below.push(red(format!("not saved: {e}")));
            }
        } else if let Some((m, diff)) = &self.preview {
            below.push(
                Line::raw(if *m == "channels.pull" {
                    "Pull from Atlas into the config:"
                } else {
                    "Push the config's channels to Atlas:"
                })
                .style(Style::new().add_modifier(Modifier::BOLD)),
            );
            below.extend(strings(diff).into_iter().map(Line::raw));
        }
        if rows.is_empty() {
            head.push(Line::raw("no channels yet: a adds one, p pulls Atlas's"));
        }
        let hl = (head.len() as u16 + 1).min(area.height);
        let bl = (below.len() as u16 + 1).min(area.height.saturating_sub(hl + 2));
        let [top, table, bottom] = Layout::vertical([
            Constraint::Length(hl),
            Constraint::Min(0),
            Constraint::Length(bl),
        ])
        .areas(area);
        f.render_widget(Paragraph::new(head).wrap(Wrap { trim: false }), top);
        f.render_widget(Paragraph::new(below).wrap(Wrap { trim: false }), bottom);
        if rows.is_empty() {
            return;
        }
        // Narrow terminals drop the host column first.
        let wide = area.width >= 90;
        let rows: Vec<Row> = rows
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                let n = r.index.map(|i| (i + 1).to_string()).unwrap_or("-".into());
                let mut cells = vec![if r.current { ">" } else { "" }.to_string(), n];
                let [m, f, c, h, o] = r.cells;
                cells.extend([m, f, c]);
                if wide {
                    cells.push(h);
                }
                cells.push(o);
                let mut st = Style::new();
                if r.current {
                    st = st.add_modifier(Modifier::BOLD);
                }
                if i == self.chan_sel && self.form.is_none() {
                    st = st.add_modifier(Modifier::REVERSED);
                }
                Row::new(cells).style(st)
            })
            .collect();
        let mut widths = vec![
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Length(13),
            Constraint::Length(14),
            Constraint::Length(7),
        ];
        let mut names = vec!["", "#", "modem", "frequency", "code"];
        if wide {
            widths.push(Constraint::Length(16));
            names.push("host");
        }
        widths.push(Constraint::Min(10));
        names.push("from");
        let t = Table::new(rows, widths)
            .header(Row::new(names).style(Style::new().add_modifier(Modifier::UNDERLINED)));
        f.render_widget(t, table);
    }

    fn draw_log(&self, f: &mut Frame, area: Rect) {
        let h = area.height as usize;
        let end = self.logs.len().saturating_sub(self.back);
        let start = end.saturating_sub(h);
        let lines: Vec<Line> = self.logs[start..end]
            .iter()
            .map(|l| Line::raw(l.clone()))
            .collect();
        f.render_widget(Paragraph::new(lines), area);
        if self.back > 0 {
            let tag = format!(" scrolled back {} (End follows) ", self.back);
            let w = (tag.len() as u16).min(area.width);
            let r = Rect::new(area.right().saturating_sub(w), area.y, w, 1);
            f.render_widget(
                Paragraph::new(tag).style(Style::new().add_modifier(Modifier::REVERSED)),
                r,
            );
        }
    }

    fn draw_declare(&self, f: &mut Frame, area: Rect) {
        let field = |i: usize, label: &str, val: &str| {
            let sel = self.field == i;
            let editing = sel && self.edit.is_some();
            let shown = if editing {
                format!("{}_", self.edit.as_deref().unwrap_or_default())
            } else {
                val.to_string()
            };
            let style = if sel {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            Line::from(vec![
                Span::styled(format!("{} {label:<6}", if sel { ">" } else { " " }), style),
                Span::styled(
                    shown,
                    if editing {
                        style.add_modifier(Modifier::UNDERLINED)
                    } else {
                        style
                    },
                ),
            ])
        };
        let state = match STATES[self.state] {
            "down" => "< down (maintenance) >",
            "offline" => "< offline >",
            _ => "< ok (clear the mark) >",
        };
        let preview = match self.until_preview() {
            Ok(t) => Line::raw(format!("        {t}")),
            Err(e) => red(format!("        {e}")),
        };
        let mut l = vec![
            Line::raw("Mark this gateway down on Atlas, through the beacon."),
            field(0, "State", state),
            field(1, "Note", &self.note),
            field(2, "Until", &self.until),
            preview,
            Line::raw("        6h, 3d, 2026-12-12, 2026-12-12T18:00 (local), ...Z"),
        ];
        l.extend(self.declared_now());
        l.extend([Line::raw(""), Line::raw(DECLARE_HELP)]);
        f.render_widget(Paragraph::new(l).wrap(Wrap { trim: false }), area);
    }

    /// What `until` means right now, or why it won't do.
    pub fn until_preview(&self) -> Result<String, String> {
        if STATES[self.state] == "ok" {
            Ok("ok clears the mark; note and until are not used".into())
        } else if self.until.trim().is_empty() {
            Ok("empty: Atlas's default, 72 hours".into())
        } else {
            crate::when::until(&self.until, self.now).map(|u| format!("= {u}"))
        }
    }

    /// Atlas's current declared state for the (first) node, if known.
    pub fn declared_now(&self) -> Option<Line<'static>> {
        match self.atlas.first().map(|(_, r)| r) {
            Some(Ok(g)) => Some(declared_line(&g["declared"])),
            Some(Err(e)) => Some(red(format!("  Atlas: {e}"))),
            None => None,
        }
    }

    fn draw_config(&self, f: &mut Frame, area: Rect) {
        let mut rows = vec![Line::raw(format!("file {}", self.cfg_path)), Line::raw("")];
        for (i, (key, help)) in KEYS.iter().enumerate() {
            let sel = self.sel == i;
            let val = match (&self.edit, sel) {
                (Some(buf), true) => format!("{buf}_"),
                _ => self.value(key).unwrap_or_else(|| "(default)".into()),
            };
            let style = if sel {
                Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::new()
            };
            rows.push(Line::from(vec![
                Span::styled(format!("{key:<24} {val:<16}"), style),
                Span::styled(format!(" {help}"), Style::new().add_modifier(Modifier::DIM)),
            ]));
        }
        let mut l = vec![Line::raw(
            "Enter edits a value: the beacon checks it, saves the file atomically (old copy in \
             .bak) and reloads. e opens $EDITOR on the whole file. atlas.url, atlas.issuer and \
             atlas.key_file change only in the file itself.",
        )];
        if self.rejected.is_some() {
            l.push(red("Your last edit was refused; e reopens it.".into()));
        }
        // Rows are cut at the edge, not wrapped, so the list keeps its shape.
        let n = (rows.len() as u16 + 1).min(area.height);
        let [list, help] =
            Layout::vertical([Constraint::Length(n), Constraint::Min(0)]).areas(area);
        f.render_widget(Paragraph::new(rows), list);
        f.render_widget(Paragraph::new(l).wrap(Wrap { trim: false }), help);
    }

    fn ago(&self, at: &str) -> Option<String> {
        let t = crate::when::at(at)?;
        Some(span((self.now as i64).saturating_sub(t)))
    }

    /// How long until `at`, or None when it has passed.
    fn until_text(&self, at: &str) -> Option<String> {
        let d = crate::when::at(at)?.saturating_sub(self.now as i64);
        (d > 0).then(|| span(d))
    }
}

impl Default for App {
    fn default() -> App {
        App::new()
    }
}

/// Atlas's view of each node, through the daemon (`state.get`).
pub fn fetch_atlas(req: &mut Req, callsigns: &[String]) -> Vec<(String, Result<Value, String>)> {
    callsigns
        .iter()
        .map(|cs| {
            let r = req("state.get", json!({"node": cs})).map_err(|e| match e {
                CallError::Failed(e) => e,
                CallError::NoDaemon(_) => "the beacon stopped answering".into(),
            });
            (cs.clone(), r)
        })
        .collect()
}

pub type AtlasView = Vec<(String, Result<Value, String>)>;

/// `fetch_atlas` on a thread of its own; the answer arrives on the returned channel.
pub fn atlas_worker(
    callsigns: Vec<String>,
    mut req: impl FnMut(&str, Value) -> Result<Value, CallError> + Send + 'static,
) -> std::sync::mpsc::Receiver<AtlasView> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(fetch_atlas(&mut req, &callsigns));
    });
    rx
}

/// Take the worker's answer if it came, and start one for callsigns that are due.
pub fn pump_atlas(app: &mut App, worker: &mut Option<std::sync::mpsc::Receiver<AtlasView>>) {
    if let Some(v) = worker.as_ref().and_then(|w| w.try_recv().ok()) {
        app.atlas = v;
        *worker = None;
    }
    if worker.is_none() {
        if let Some(cs) = app.atlas_due.take() {
            *worker = Some(atlas_worker(cs, crate::ipc::request));
        }
    }
}

fn span(s: i64) -> String {
    let s = s.max(0);
    match s {
        0..120 => format!("{s} s"),
        120..7200 => format!("{} min", s / 60),
        7200..172800 => format!("{} h", s / 3600),
        _ => format!("{} days", s / 86400),
    }
}

fn mhz(hz: u64) -> String {
    format!("{}.{:06} MHz", hz / 1_000_000, hz % 1_000_000)
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "-".into(),
        v => v.to_string(),
    }
}

fn on(v: &Value) -> &'static str {
    if v == true { "on" } else { "off" }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l.as_str().map(String::from))
        .collect()
}

fn red(s: String) -> Line<'static> {
    Line::styled(s, Style::new().fg(Color::Red))
}

fn err_text(e: CallError) -> String {
    match e {
        CallError::Failed(e) => e,
        CallError::NoDaemon(_) => "the beacon is not answering".into(),
    }
}

fn declared_line(d: &Value) -> Line<'static> {
    if d.is_null() {
        return Line::raw("  declared: none (on the air)");
    }
    Line::styled(
        format!(
            "  declared: {} until {}{}",
            text(&d["state"]),
            text(&d["until"]),
            d["note"]
                .as_str()
                .filter(|n| !n.is_empty())
                .map(|n| format!(" ({n})"))
                .unwrap_or_default()
        ),
        Style::new().fg(Color::Yellow),
    )
}

/// The answer of state.set/state.clear, as one line.
fn declared_text(r: &Value) -> String {
    let d = &r["declared"];
    if d.is_null() {
        format!("{}: no declared state (on the air)", text(&r["node"]))
    } else {
        format!(
            "{}: {} until {}",
            text(&r["node"]),
            text(&d["state"]),
            text(&d["until"])
        )
    }
}

/// $VISUAL, $EDITOR, else vi (notepad on Windows).
pub fn editor() -> String {
    ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| if cfg!(windows) { "notepad" } else { "vi" }.into())
}

/// `text` in a private temp file, opened in `editor` (words split on spaces, file last).
fn edit_text(editor: &str, text: &str) -> std::io::Result<String> {
    use std::io::Write;
    let path = std::env::temp_dir().join(format!(
        "openrms-beacon-{}-{}.toml",
        std::process::id(),
        crate::unix_now()
    ));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(&path)?.write_all(text.as_bytes())?;
    let mut words = editor.split_whitespace();
    let r = (|| {
        let prog = words.next().unwrap_or("vi");
        let st = std::process::Command::new(prog)
            .args(words)
            .arg(&path)
            .status()?;
        if !st.success() {
            return Err(std::io::Error::other(format!("{prog} exited with {st}")));
        }
        std::fs::read_to_string(&path)
    })();
    let _ = std::fs::remove_file(&path);
    r
}

/// The terminal loop. The caller has checked stdout is a terminal.
pub fn run() -> anyhow::Result<()> {
    let mut req = |m: &str, p: Value| crate::ipc::request(m, p);
    let mut app = App::new();
    app.atlas_async = true;
    app.refresh(&mut req, crate::unix_now(), true);
    let mut worker: Option<std::sync::mpsc::Receiver<AtlasView>> = None;
    // try_init enters raw mode and the alternate screen, and restores both on a panic.
    let mut term = ratatui::try_init()?;
    let r = (|| -> std::io::Result<()> {
        let mut last = Instant::now();
        loop {
            term.draw(|f| app.draw(f))?;
            if event::poll(Duration::from_millis(250))? {
                if let Event::Key(k) = event::read()? {
                    match app.on_key(k, &mut req, crate::unix_now()) {
                        Action::Quit => return Ok(()),
                        Action::Edit => {
                            ratatui::try_restore()?;
                            app.edit_toml(&mut req, &editor(), crate::unix_now());
                            term = ratatui::try_init()?;
                            term.clear()?;
                        }
                        Action::None => {}
                    }
                }
            }
            if last.elapsed() >= REFRESH {
                app.refresh(&mut req, crate::unix_now(), false);
                last = Instant::now();
            }
            pump_atlas(&mut app, &mut worker);
        }
    })();
    ratatui::restore();
    Ok(r?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::cell::RefCell;
    use std::rc::Rc;

    type Calls = Rc<RefCell<Vec<(String, Value)>>>;

    fn now() -> u64 {
        crate::when::at("2026-12-09T12:00:00Z").unwrap() as u64
    }

    fn snap() -> Value {
        json!({
            "software": "openrms-beacon/0.2.0",
            "started": "2026-12-09T10:00:00Z",
            "config": "/etc/openrms-beacon/beacon.toml",
            "atlas": "https://atlas.example",
            "key": {"from": "/etc/openrms-beacon/key", "expires": "2027-01-08T12:00:00Z", "renewable": true},
            "reporting": {"frequency": true, "detected": false},
            "rig": {"frequencyHz": 7_101_500, "error": null},
            "detect": {"enabled": true, "lines": ["ardop: listening on 127.0.0.1:8515"]},
            "nodes": [{
                "callsign": "N0CALL-10", "id": "gw_1", "declaredActive": false,
                "lastHeartbeat": {"at": "2026-12-09T11:59:18Z", "ok": true, "sent": {}, "warnings": ["frequency_unlisted"]},
                "limiter": {"sentLastHour": 3, "hourlyCap": 90, "failures": 0, "nextBeat": "2026-12-09T12:01:18Z", "holdUntil": null},
                "channels": [
                    {"modem": "ardop", "variant": "500", "frequencyHz": 7_101_500, "host": null, "current": true, "origin": "both", "serviceCode": "PUBLIC"},
                    {"modem": "vara-hf", "variant": "2300", "frequencyHz": 14_105_000, "host": null, "current": false, "origin": "atlas", "serviceCode": "EMCOMM"},
                    {"modem": "packet", "frequencyHz": 145_010_000, "host": "127.0.0.1:8001", "current": false, "origin": "local", "serviceCode": "PUBLIC"},
                ],
            }],
            "sync": {"channels": "pull", "everyH": 6},
        })
    }

    const TOML: &str = "[atlas]\nurl = \"https://atlas.example\"\n[beacon]\nheartbeat_s = 120\nreport_frequency = true\n\
                        sync_channels = \"pull\"\n[rig]\nrigctld = \"127.0.0.1:4532\"\n[[node]]\ncallsign = \"N0CALL-10\"\n\
                        [[node.channel]]\nmodem = \"ardop\"\nvariant = \"500\"\nfrequency_hz = 7101500\n\
                        [[node.channel]]\nmodem = \"packet\"\nfrequency_hz = 145010000\nhost = \"127.0.0.1:8001\"\n";

    /// A daemon stand-in that records every call; `up: false` answers like no socket at all.
    fn fake(calls: &Calls, up: bool) -> impl FnMut(&str, Value) -> Result<Value, CallError> {
        let calls = calls.clone();
        move |m: &str, p: Value| {
            calls.borrow_mut().push((m.to_string(), p.clone()));
            if !up {
                return Err(CallError::NoDaemon(vec![
                    "/run/openrms-beacon/ctl.sock".into(),
                ]));
            }
            Ok(match m {
                "status" => snap(),
                "logs.tail" => {
                    json!({"lines": (1..=40).map(|i| format!("2026-12-09T11:{i:02}:00Z line {i}")).collect::<Vec<_>>()})
                }
                "config.get" => json!({"path": "/etc/openrms-beacon/beacon.toml", "toml": TOML}),
                "state.get" => {
                    json!({"id": "gw_1", "callsign": "N0CALL-10", "source": "openrms", "status": "online", "declared": null})
                }
                "state.set" => {
                    json!({"node": "N0CALL-10", "declared": {"state": p["state"], "until": p["until"], "note": p["note"]}})
                }
                "state.clear" => json!({"node": "N0CALL-10", "declared": null}),
                "config.set" if p["set"]["beacon.heartbeat_s"] == 5 => {
                    return Err(CallError::Failed("beacon.heartbeat_s: at least 60".into()));
                }
                "config.set" => {
                    json!({"written": "x", "backup": "x.bak", "reload": {"reloaded": true}})
                }
                "channels.set" if p["channels"].to_string().contains("28120000") => {
                    return Err(CallError::Failed(
                        "the channels changed since you loaded them; look again".into(),
                    ));
                }
                "channels.set" => {
                    json!({"written": "x", "backup": "x.bak", "reload": {"reloaded": true}})
                }
                "channels.pull" | "channels.push" => {
                    json!({"changed": true, "diff": ["= 7.101500 MHz ardop 500 (PUBLIC)", "+ 14.105000 MHz vara-hf 2300 (EMCOMM)  (from Atlas)"],
                           "result": {"added": 1, "updated": 0}})
                }
                _ => return Err(CallError::Failed(format!("unknown method {m}"))),
            })
        }
    }

    fn app(up: bool) -> (App, Calls) {
        let calls = Calls::default();
        let mut a = App::new();
        a.refresh(&mut fake(&calls, up), now(), true);
        calls.borrow_mut().clear();
        (a, calls)
    }

    fn key(a: &mut App, calls: &Calls, code: KeyCode) -> Action {
        a.on_key(KeyEvent::from(code), &mut fake(calls, true), now())
    }

    fn typing(a: &mut App, calls: &Calls, s: &str) {
        for c in s.chars() {
            key(a, calls, KeyCode::Char(c));
        }
    }

    fn render(a: &App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        let b = t.backend().buffer();
        (0..h)
            .map(|y| {
                let l: String = (0..w).map(|x| b[(x, y)].symbol()).collect();
                format!("{}\n", l.trim_end())
            })
            .collect()
    }

    /// Compare with src/tui_snapshots/<name>.txt; UPDATE_SNAPSHOTS=1 rewrites it.
    fn snapshot(name: &str, a: &App) {
        let got = render(a, 100, 30);
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/tui_snapshots")
            .join(format!("{name}.txt"));
        if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &got).unwrap();
        }
        let want = std::fs::read_to_string(&path)
            .unwrap_or_else(|_| panic!("no {path:?}; run with UPDATE_SNAPSHOTS=1"))
            .replace('\r', ""); // a Windows checkout may turn \n into \r\n
        assert_eq!(
            got, want,
            "{name} differs from {path:?}; UPDATE_SNAPSHOTS=1 rewrites it"
        );
    }

    #[test]
    fn snapshots() {
        let (mut a, c) = app(true);
        snapshot("status", &a);
        key(&mut a, &c, KeyCode::Char('2'));
        snapshot("channels", &a);
        key(&mut a, &c, KeyCode::Char('3'));
        snapshot("log", &a);
        key(&mut a, &c, KeyCode::PageUp);
        snapshot("log_scrolled", &a);
        key(&mut a, &c, KeyCode::Char('4'));
        key(&mut a, &c, KeyCode::Down);
        key(&mut a, &c, KeyCode::Enter);
        typing(&mut a, &c, "antenna work");
        key(&mut a, &c, KeyCode::Enter);
        key(&mut a, &c, KeyCode::Down);
        key(&mut a, &c, KeyCode::Enter);
        typing(&mut a, &c, "6h");
        key(&mut a, &c, KeyCode::Enter);
        snapshot("declare", &a);
        key(&mut a, &c, KeyCode::Enter);
        typing(&mut a, &c, "x");
        snapshot("declare_typing", &a);
        key(&mut a, &c, KeyCode::Esc);
        key(&mut a, &c, KeyCode::Char('5'));
        snapshot("config", &a);
        key(&mut a, &c, KeyCode::Char('2'));
        key(&mut a, &c, KeyCode::Char('a'));
        typing(&mut a, &c, "vara");
        key(&mut a, &c, KeyCode::Enter);
        snapshot("channels_form", &a);
        key(&mut a, &c, KeyCode::Esc);
        key(&mut a, &c, KeyCode::Char('p'));
        snapshot("channels_preview", &a);
        let (a, _) = app(false);
        if cfg!(windows) {
            // The hint names this OS's paths and service tool; the snapshot is the Linux one.
            let got = render(&a, 100, 30);
            assert!(
                got.contains("service start") && !got.contains("systemctl"),
                "{got}"
            );
        } else {
            snapshot("daemon_down", &a);
        }
    }

    #[test]
    fn channel_editor() {
        let (mut a, c) = app(true);
        key(&mut a, &c, KeyCode::Char('2'));
        let rows = a.channel_rows();
        assert_eq!(
            rows.iter()
                .map(|r| (r.index, r.cells[4].as_str(), r.current))
                .collect::<Vec<_>>(),
            [
                (Some(0), "config + Atlas", true),
                (Some(1), "local only", false),
                (None, "Atlas only", false)
            ]
        );
        // Add: typed fields, checked here, the whole list sent with the base it started from.
        key(&mut a, &c, KeyCode::Char('a'));
        typing(&mut a, &c, "vara-fm");
        key(&mut a, &c, KeyCode::Down);
        typing(&mut a, &c, "narrow");
        key(&mut a, &c, KeyCode::Down);
        typing(&mut a, &c, "145.05");
        key(&mut a, &c, KeyCode::Enter);
        assert!(a.form.is_none(), "{:?}", a.form);
        let (m, p) = c
            .borrow()
            .iter()
            .find(|(m, _)| m == "channels.set")
            .cloned()
            .unwrap();
        assert_eq!(m, "channels.set");
        assert_eq!(p["base"].as_array().unwrap().len(), 2);
        assert_eq!(
            p["channels"][2],
            json!({"modem": "vara-fm", "variant": "NARROW", "frequency_hz": 145_050_000})
        );
        // A bad row never leaves; a refusal keeps the form open with the reason.
        c.borrow_mut().clear();
        key(&mut a, &c, KeyCode::Char('a'));
        typing(&mut a, &c, "vara-hf");
        key(&mut a, &c, KeyCode::Down);
        key(&mut a, &c, KeyCode::Down);
        typing(&mut a, &c, "14.1");
        key(&mut a, &c, KeyCode::Down);
        typing(&mut a, &c, "mercury");
        key(&mut a, &c, KeyCode::Enter);
        assert!(
            a.form
                .as_ref()
                .unwrap()
                .error
                .as_ref()
                .unwrap()
                .contains("MERCURY")
        );
        assert!(c.borrow().is_empty());
        key(&mut a, &c, KeyCode::Esc);
        key(&mut a, &c, KeyCode::Char('a'));
        typing(&mut a, &c, "vara-hf");
        key(&mut a, &c, KeyCode::Down);
        key(&mut a, &c, KeyCode::Down);
        typing(&mut a, &c, "28.120");
        key(&mut a, &c, KeyCode::Enter);
        assert!(
            a.form
                .as_ref()
                .unwrap()
                .error
                .as_ref()
                .unwrap()
                .contains("changed since")
        );
        key(&mut a, &c, KeyCode::Esc);
        // Edit row 1: prefilled.
        key(&mut a, &c, KeyCode::Enter);
        assert_eq!(
            a.form.as_ref().unwrap().fields[..3],
            ["ardop".to_string(), "500".into(), "7.101500".into()]
        );
        key(&mut a, &c, KeyCode::Esc);
        // Delete asks first; an Atlas-only row can't be deleted here.
        key(&mut a, &c, KeyCode::Down);
        c.borrow_mut().clear();
        key(&mut a, &c, KeyCode::Char('d'));
        assert!(c.borrow().is_empty());
        key(&mut a, &c, KeyCode::Char('y'));
        let (_, p) = c
            .borrow()
            .iter()
            .find(|(m, _)| m == "channels.set")
            .cloned()
            .unwrap();
        assert_eq!(p["channels"].as_array().unwrap().len(), 1);
        key(&mut a, &c, KeyCode::Down);
        key(&mut a, &c, KeyCode::Char('d'));
        assert!(a.msg.as_ref().unwrap().1.contains("Atlas only"));
        // Push: preview, then y sends the diff it showed.
        c.borrow_mut().clear();
        key(&mut a, &c, KeyCode::Char('u'));
        assert!(a.preview.is_some());
        key(&mut a, &c, KeyCode::Char('y'));
        let calls = c.borrow();
        let push: Vec<_> = calls.iter().filter(|(m, _)| m == "channels.push").collect();
        assert_eq!(push[0].1, json!({}));
        assert_eq!(push[1].1["apply"], true);
        assert_eq!(
            push[1].1["diff"][1],
            "+ 14.105000 MHz vara-hf 2300 (EMCOMM)  (from Atlas)"
        );
        assert!(a.msg.as_ref().unwrap().1.contains("1 added"));
        drop(calls);
        // The form edits the list as it was when it opened, and says so (base), so a change
        // made meanwhile is refused by the beacon instead of overwritten.
        key(&mut a, &c, KeyCode::Up);
        key(&mut a, &c, KeyCode::Up);
        key(&mut a, &c, KeyCode::Enter);
        a.cfg_toml = TOML.split("[[node.channel]]").next().unwrap().to_string();
        for _ in 0..3 {
            key(&mut a, &c, KeyCode::Down);
        }
        typing(&mut a, &c, "EMCOMM");
        key(&mut a, &c, KeyCode::Enter);
        let (_, p) = c
            .borrow()
            .iter()
            .rev()
            .find(|(m, _)| m == "channels.set")
            .cloned()
            .unwrap();
        assert_eq!(p["base"].as_array().unwrap().len(), 2, "{p}");
        // At the minimum size the form's refusal is still on screen.
        key(&mut a, &c, KeyCode::Char('a'));
        typing(&mut a, &c, "nope");
        key(&mut a, &c, KeyCode::Enter);
        let small = render(&a, MIN_W, MIN_H);
        assert!(small.contains("not saved"), "{small}");
    }

    /// At the minimum size each screen's essentials are still on it, keys included.
    #[test]
    fn essentials_fit_the_minimum_size() {
        let (mut a, c) = app(true);
        for (tab, want) in [
            ('1', "declared: none"),
            ('2', "14.105000 MHz"),
            ('3', "line 40"),
            ('4', "per key."),
            ('5', "rig.poll_s"),
        ] {
            key(&mut a, &c, KeyCode::Char(tab));
            for (w, h) in [(MIN_W, MIN_H), (80, 24)] {
                let s = render(&a, w, h);
                assert!(s.contains(want), "{tab} {w}x{h}: no {want:?} in\n{s}");
                assert!(s.contains("q quit"), "{tab} {w}x{h}:\n{s}");
            }
        }
    }

    #[test]
    fn never_panics_at_any_size() {
        for up in [true, false] {
            let (mut a, c) = app(up);
            for tab in ['1', '2', '3', '4', '5'] {
                key(&mut a, &c, KeyCode::Char(tab));
                key(&mut a, &c, KeyCode::Home);
                for w in [0, 1, 2, 10, 59, 60, 61, 80, 250] {
                    for h in [0, 1, 2, 5, 19, 20, 21, 24, 80] {
                        let s = render(&a, w, h);
                        if (w < MIN_W || h < MIN_H) && w >= 20 && h >= 5 {
                            assert!(s.contains("Terminal too small"), "{w}x{h}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tabs_and_quit() {
        let (mut a, c) = app(true);
        key(&mut a, &c, KeyCode::Tab);
        assert_eq!(a.tab, Tab::Channels);
        key(&mut a, &c, KeyCode::BackTab);
        key(&mut a, &c, KeyCode::BackTab);
        assert_eq!(a.tab, Tab::Config);
        key(&mut a, &c, KeyCode::Char('3'));
        assert_eq!(a.tab, Tab::Log);
        // Windows sends releases too: only presses count.
        let mut release = KeyEvent::from(KeyCode::Char('q'));
        release.kind = KeyEventKind::Release;
        assert_eq!(a.on_key(release, &mut fake(&c, true), now()), Action::None);
        assert_eq!(key(&mut a, &c, KeyCode::Char('q')), Action::Quit);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(a.on_key(ctrl_c, &mut fake(&c, true), now()), Action::Quit);
        assert!(c.borrow().is_empty(), "no calls for navigation");
    }

    #[test]
    fn typing_swallows_global_keys() {
        let (mut a, c) = app(true);
        key(&mut a, &c, KeyCode::Char('4'));
        key(&mut a, &c, KeyCode::Down);
        key(&mut a, &c, KeyCode::Enter);
        typing(&mut a, &c, "q1 r5\tx");
        key(&mut a, &c, KeyCode::Tab);
        key(&mut a, &c, KeyCode::Backspace);
        assert_eq!(a.tab, Tab::Declare);
        assert_eq!(key(&mut a, &c, KeyCode::Enter), Action::None);
        assert_eq!(a.note, "q1 r5\t");
        // Esc drops what was typed.
        key(&mut a, &c, KeyCode::Enter);
        typing(&mut a, &c, "zzz");
        key(&mut a, &c, KeyCode::Esc);
        assert_eq!(a.note, "q1 r5\t");
        assert!(a.edit.is_none());
        // Ctrl-C still quits while typing.
        key(&mut a, &c, KeyCode::Enter);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(a.on_key(ctrl_c, &mut fake(&c, true), now()), Action::Quit);
        assert!(c.borrow().is_empty());
    }

    #[test]
    fn declare_submit_and_clear() {
        let (mut a, c) = app(true);
        key(&mut a, &c, KeyCode::Char('4'));
        key(&mut a, &c, KeyCode::Right); // offline
        key(&mut a, &c, KeyCode::Left); // down
        key(&mut a, &c, KeyCode::Down);
        key(&mut a, &c, KeyCode::Enter);
        typing(&mut a, &c, " antenna work ");
        key(&mut a, &c, KeyCode::Enter);
        key(&mut a, &c, KeyCode::Down);
        key(&mut a, &c, KeyCode::Enter);
        typing(&mut a, &c, "6h");
        key(&mut a, &c, KeyCode::Enter);
        key(&mut a, &c, KeyCode::Char('s'));
        let set = c.borrow().iter().find(|(m, _)| m == "state.set").cloned();
        assert_eq!(
            set.unwrap().1,
            json!({"state": "maintenance", "note": "antenna work", "until": crate::utc(now() + 6 * 3600)})
        );
        assert!(a.msg.as_ref().unwrap().0);
        assert!(a.msg.as_ref().unwrap().1.contains("maintenance until"));
        assert!(
            c.borrow().iter().any(|(m, _)| m == "state.get"),
            "Atlas re-read"
        );

        c.borrow_mut().clear();
        key(&mut a, &c, KeyCode::Char('c'));
        assert_eq!(c.borrow()[0], ("state.clear".to_string(), json!({})));
        assert!(a.msg.as_ref().unwrap().1.contains("on the air"));
    }

    #[test]
    fn declare_rejects_a_bad_until_locally() {
        let (mut a, c) = app(true);
        a.tab = Tab::Declare;
        for bad in ["yesterday", "2020-01-01", "40d"] {
            a.until = bad.into();
            key(&mut a, &c, KeyCode::Char('s'));
            assert!(c.borrow().is_empty(), "{bad} reached the daemon");
            assert!(!a.msg.as_ref().unwrap().0, "{bad}");
        }
        // ok ignores until.
        key(&mut a, &c, KeyCode::Char('c'));
        assert_eq!(c.borrow()[0].0, "state.clear");
    }

    #[test]
    fn config_set_shows_errors() {
        let (mut a, c) = app(true);
        key(&mut a, &c, KeyCode::Char('5'));
        key(&mut a, &c, KeyCode::Enter);
        assert_eq!(
            a.edit.as_deref(),
            Some("120"),
            "starts from the current value"
        );
        a.edit = Some(String::new());
        typing(&mut a, &c, "5");
        key(&mut a, &c, KeyCode::Enter);
        assert_eq!(
            c.borrow()[0],
            (
                "config.set".to_string(),
                json!({"set": {"beacon.heartbeat_s": 5}})
            )
        );
        assert_eq!(
            a.msg,
            Some((false, "beacon.heartbeat_s: at least 60".into()))
        );
        c.borrow_mut().clear();
        key(&mut a, &c, KeyCode::Down);
        key(&mut a, &c, KeyCode::Enter);
        assert_eq!(a.edit.as_deref(), Some("true"));
        a.edit = Some("false".into());
        key(&mut a, &c, KeyCode::Enter);
        assert_eq!(
            c.borrow()[0].1,
            json!({"set": {"beacon.report_frequency": false}})
        );
        assert!(a.msg.as_ref().unwrap().0);
        // Empty sends nothing (a value can't be unset from here).
        c.borrow_mut().clear();
        a.edit = Some(" ".into());
        key(&mut a, &c, KeyCode::Enter);
        assert!(c.borrow().is_empty());
        // A string stays a string.
        a.sel = 6;
        key(&mut a, &c, KeyCode::Enter);
        assert_eq!(a.edit.as_deref(), Some("127.0.0.1:4532"));
        assert_eq!(key(&mut a, &c, KeyCode::Esc), Action::None);
        assert_eq!(key(&mut a, &c, KeyCode::Char('e')), Action::Edit);
    }

    #[test]
    fn log_scroll_and_follow() {
        let (mut a, c) = app(true);
        a.tab = Tab::Log;
        key(&mut a, &c, KeyCode::Up);
        key(&mut a, &c, KeyCode::PageUp);
        assert_eq!(a.back, 11);
        key(&mut a, &c, KeyCode::Down);
        assert_eq!(a.back, 10);
        key(&mut a, &c, KeyCode::Home);
        key(&mut a, &c, KeyCode::PageUp);
        assert_eq!(a.back, 40, "clamped to the log");
        key(&mut a, &c, KeyCode::End);
        assert_eq!(a.back, 0);
        key(&mut a, &c, KeyCode::PageDown);
        assert_eq!(a.back, 0);
    }

    #[test]
    fn daemon_down_then_back() {
        let (mut a, c) = app(false);
        assert!(
            a.down
                .as_deref()
                .unwrap()
                .contains("no running beacon answered")
        );
        assert!(a.snap.is_none());
        a.refresh(&mut fake(&c, true), now() + 2, false);
        assert!(a.down.is_none());
        assert!(a.snap.is_some());
    }

    /// Atlas is asked on start, on r, after a declare, and otherwise once a minute.
    #[test]
    fn atlas_is_not_polled_every_refresh() {
        let (mut a, c) = app(true);
        let gets = |c: &Calls| c.borrow().iter().filter(|(m, _)| m == "state.get").count();
        a.refresh(&mut fake(&c, true), now() + 2, false);
        a.refresh(&mut fake(&c, true), now() + 30, false);
        assert_eq!(gets(&c), 0);
        a.refresh(&mut fake(&c, true), now() + 60, false);
        assert_eq!(gets(&c), 1);
        key(&mut a, &c, KeyCode::Char('r'));
        assert_eq!(gets(&c), 2);
    }

    /// The terminal loop's mode: refresh never calls state.get itself, and the worker answers
    /// on its own thread while the caller carries on.
    #[test]
    fn atlas_off_the_ui_thread() {
        let calls = Calls::default();
        let mut a = App::new();
        a.atlas_async = true;
        a.refresh(&mut fake(&calls, true), now(), true);
        assert!(calls.borrow().iter().all(|(m, _)| m != "state.get"));
        let due = a.atlas_due.take().expect("callsigns due");
        assert_eq!(due, ["N0CALL-10"]);
        assert!(a.atlas[0].1.is_err(), "placeholder until the answer");
        let slow = |m: &str, _p: Value| {
            std::thread::sleep(Duration::from_millis(300));
            Ok(json!({"method": m, "status": "online"}))
        };
        let t0 = Instant::now();
        let rx = atlas_worker(due, slow);
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "the caller isn't held up"
        );
        assert!(rx.try_recv().is_err());
        // Keys still work while Atlas is slow.
        assert_eq!(key(&mut a, &calls, KeyCode::Char('q')), Action::Quit);
        let v = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(v[0].1.as_ref().unwrap()["status"], "online");
    }

    #[cfg(unix)]
    #[test]
    fn edit_toml_round_trip() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::tests::temp_dir("tui_editor");
        let script = dir.join("ed.sh");
        // Records the file mode, then raises heartbeat_s to 300.
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nstat -c %a \"$1\" > {0}/mode\nsed -i 's/heartbeat_s = 120/heartbeat_s = 300/' \"$1\"\n",
                dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (mut a, c) = app(true);
        a.edit_toml(&mut fake(&c, true), script.to_str().unwrap(), now());
        let set = c.borrow()[0].clone();
        assert_eq!(set.0, "config.set");
        assert!(
            set.1["toml"]
                .as_str()
                .unwrap()
                .contains("heartbeat_s = 300")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("mode")).unwrap().trim(),
            "600"
        );
        assert_eq!(a.msg, Some((true, "saved and reloaded".into())));

        // An editor that changes nothing sends nothing; one that fails keeps the text.
        c.borrow_mut().clear();
        a.edit_toml(&mut fake(&c, true), "true", now());
        assert!(c.borrow().iter().all(|(m, _)| m != "config.set"));
        a.edit_toml(&mut fake(&c, true), "false", now());
        assert!(!a.msg.as_ref().unwrap().0);
        assert_eq!(a.rejected.as_deref(), Some(TOML));
    }
}
