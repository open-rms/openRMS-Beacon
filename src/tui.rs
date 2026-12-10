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
            _ => {}
        }
        Action::None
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
        let tab = match self.tab {
            Tab::Log => "Up/Down PgUp/PgDn scroll  Home top  End/f follow",
            Tab::Declare => "Up/Down field  Left/Right state  Enter edit  s send  c clear",
            Tab::Config => "Up/Down key  Enter edit  e $EDITOR",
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
    pub fn channels_view(&self) -> (Vec<Line<'static>>, Vec<(bool, [String; 4])>) {
        let Some(s) = &self.snap else {
            return Default::default();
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
        let mut rows = Vec::new();
        for n in self.nodes() {
            let unlisted = strings(&n["lastHeartbeat"]["warnings"])
                .iter()
                .any(|w| w == "frequency_unlisted");
            if unlisted {
                head.push(Line::styled(
                    format!(
                        "{}: Atlas says frequency_unlisted: the dial is not on a channel Atlas \
                         lists for this gateway. Add the channel on Atlas, or retune.",
                        text(&n["callsign"])
                    ),
                    Style::new().fg(Color::Yellow),
                ));
            }
            for c in n["channels"].as_array().into_iter().flatten() {
                rows.push((
                    c["current"] == true,
                    [
                        text(&n["callsign"]),
                        text(&c["modem"]),
                        c["frequencyHz"].as_u64().map(mhz).unwrap_or("-".into()),
                        c["host"].as_str().unwrap_or("(default port)").to_string(),
                    ],
                ));
            }
        }
        (head, rows)
    }

    fn draw_channels(&self, f: &mut Frame, area: Rect) {
        let (head, rows) = self.channels_view();
        let rows: Vec<Row> = rows
            .into_iter()
            .map(|(cur, [a, b, c, d])| {
                let row = Row::new(vec![if cur { ">" } else { "" }.to_string(), a, b, c, d]);
                if cur {
                    row.style(Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD))
                } else {
                    row
                }
            })
            .collect();
        let hl = (head.len() as u16 + 1).min(area.height);
        let [top, table] =
            Layout::vertical([Constraint::Length(hl), Constraint::Min(0)]).areas(area);
        f.render_widget(Paragraph::new(head).wrap(Wrap { trim: false }), top);
        if rows.is_empty() {
            f.render_widget(Paragraph::new("no [[node.channel]] configured"), table);
            return;
        }
        let t = Table::new(
            rows,
            [
                Constraint::Length(1),
                Constraint::Length(12),
                Constraint::Length(10),
                Constraint::Length(14),
                Constraint::Min(10),
            ],
        )
        .header(
            Row::new(vec!["", "node", "modem", "frequency", "host"])
                .style(Style::new().add_modifier(Modifier::UNDERLINED)),
        );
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
                    {"modem": "ardop", "frequencyHz": 7_101_500, "host": null, "current": true},
                    {"modem": "vara", "frequencyHz": 14_105_000, "host": "127.0.0.1:8300", "current": false},
                ],
            }],
        })
    }

    const TOML: &str = "[atlas]\nurl = \"https://atlas.example\"\n[beacon]\nheartbeat_s = 120\nreport_frequency = true\n\
                        [rig]\nrigctld = \"127.0.0.1:4532\"\n[[node]]\ncallsign = \"N0CALL-10\"\n";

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
        let (a, _) = app(false);
        snapshot("daemon_down", &a);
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
