//! `openrms-beacon gui`: the window (egui, glow). The same screens as the TUI, on the same
//! view-model (`tui::App`), so both say the same things: a pure client of the control socket.
//! Started by the tray as a child; closing it exits only the window.

use crate::tui::{self, App, AtlasView, FORM_HINTS, FORM_LABELS, KEYS, STATES};
use eframe::egui::{self, Color32, RichText};
use ratatui::style::Color;
use ratatui::text::Line;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Status,
    Channels,
    Log,
    Declare,
    Config,
    Login,
}
const TABS: [(Tab, &str); 6] = [
    (Tab::Status, "Status"),
    (Tab::Channels, "Channels"),
    (Tab::Log, "Log"),
    (Tab::Declare, "Declare state"),
    (Tab::Config, "Config"),
    (Tab::Login, "Sign in"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Plain,
    Warn,
    Bad,
    Good,
}

/// A TUI line as (text, tone): the GUI draws the same words, coloured the same way.
pub fn line_view(l: &Line) -> (String, Tone) {
    let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
    let fg = l
        .style
        .fg
        .or_else(|| l.spans.iter().find_map(|s| s.style.fg));
    let tone = match fg {
        Some(Color::Red) => Tone::Bad,
        Some(Color::Yellow) => Tone::Warn,
        Some(Color::Green) => Tone::Good,
        _ => Tone::Plain,
    };
    (text, tone)
}

fn color(t: Tone, ui: &egui::Ui) -> Color32 {
    match t {
        Tone::Plain => ui.visuals().text_color(),
        Tone::Warn => ui.visuals().warn_fg_color,
        Tone::Bad => ui.visuals().error_fg_color,
        Tone::Good => Color32::from_rgb(0x2e, 0x9e, 0x44),
    }
}

fn lines(ui: &mut egui::Ui, ls: &[Line]) {
    for l in ls {
        let (t, tone) = line_view(l);
        ui.label(RichText::new(t).color(color(tone, ui)));
    }
}

/// `login --no-browser` as a child; its output (address and code, never the key) as it comes.
struct LoginRun {
    out: Arc<Mutex<Vec<String>>>,
    child: std::process::Child,
    done: Option<bool>,
}

/// The sign-in address to open: the complete one if login printed it, else the first.
pub fn login_url(out: &[String]) -> Option<String> {
    let urls: Vec<&str> = out
        .iter()
        .flat_map(|l| l.split_whitespace())
        .map(|w| w.trim_matches(|c| c == '(' || c == ')'))
        .filter(|w| w.starts_with("https://") || w.starts_with("http://"))
        .collect();
    urls.last().map(|u| u.to_string())
}

struct Gui {
    app: App,
    tab: Tab,
    cli: Option<PathBuf>,
    last: Option<Instant>,
    worker: Option<Receiver<AtlasView>>,
    /// Config: one edit box per key, and the whole file.
    values: Vec<String>,
    full: String,
    loaded: String,
    login: Option<LoginRun>,
}

fn req(m: &str, p: serde_json::Value) -> Result<serde_json::Value, crate::ipc::CallError> {
    crate::ipc::request(m, p)
}

impl Gui {
    fn new(cli: Option<PathBuf>) -> Gui {
        let mut app = App::new();
        app.atlas_async = true;
        Gui {
            app,
            tab: Tab::Status,
            cli,
            last: None,
            worker: None,
            values: vec![String::new(); KEYS.len()],
            full: String::new(),
            loaded: String::new(),
            login: None,
        }
    }

    fn refresh(&mut self, atlas: bool) {
        self.app.refresh(&mut req, crate::unix_now(), atlas);
        self.last = Some(Instant::now());
        // Fresh file text replaces the edit boxes unless you are editing them.
        if self.app.cfg_toml != self.loaded {
            if self.full == self.loaded {
                self.full = self.app.cfg_toml.clone();
            }
            for (i, (k, _)) in KEYS.iter().enumerate() {
                if self.values[i] == self.old_value(k) {
                    self.values[i] = self.app.value(k).unwrap_or_default();
                }
            }
            self.loaded = self.app.cfg_toml.clone();
        }
    }

    fn old_value(&self, key: &str) -> String {
        let mut a = App::new();
        a.cfg_toml = self.loaded.clone();
        a.value(key).unwrap_or_default()
    }

    fn header(&self, ui: &mut egui::Ui) {
        let (lvl, why) = crate::tray::level(self.app.snap.as_ref(), None, self.app.now);
        let tone = match lvl {
            crate::tray::Level::Ok => Tone::Good,
            crate::tray::Level::Warning => Tone::Warn,
            _ => Tone::Bad,
        };
        ui.label(
            RichText::new(format!("Beacon: {}: {}", lvl.label(), why.join("; ")))
                .strong()
                .color(color(tone, ui)),
        );
    }

    fn status(&mut self, ui: &mut egui::Ui) {
        if let Some(why) = &self.app.down {
            ui.label(RichText::new("The beacon daemon is not answering.").strong());
            ui.label(why);
            ui.label(
                "Trying again every 2 s. If it can't start because it has no key, use Sign in.",
            );
            return;
        }
        lines(ui, &self.app.status_lines());
        if ui.button("Ask Atlas now").clicked() {
            self.refresh(true);
        }
    }

    fn channels(&mut self, ui: &mut egui::Ui) {
        let now = crate::unix_now();
        lines(ui, &self.app.channels_view());
        ui.add_space(8.0);
        let rows = self.app.channel_rows();
        let busy = self.app.form.is_some() || self.app.preview.is_some();
        let (mut edit, mut delete) = (None, None);
        egui::Grid::new("channels").striped(true).show(ui, |ui| {
            for h in ["", "#", "modem", "frequency", "code", "host", "from", ""] {
                ui.label(RichText::new(h).strong());
            }
            ui.end_row();
            for r in &rows {
                // Words, not only highlight: "on the dial".
                ui.label(if r.current { "on the dial" } else { "" });
                ui.label(r.index.map(|i| (i + 1).to_string()).unwrap_or_default());
                for c in &r.cells {
                    let t = RichText::new(c);
                    ui.label(if r.current { t.strong() } else { t });
                }
                ui.horizontal(|ui| match r.index {
                    Some(i) if !busy => {
                        if ui.button("Edit").clicked() {
                            edit = Some(i);
                        }
                        if ui.button("Delete").clicked() {
                            delete = Some(i);
                        }
                    }
                    Some(_) => {}
                    None => {
                        ui.label("change it on Atlas, or pull it");
                    }
                });
                ui.end_row();
            }
        });
        if let Some(i) = edit {
            self.app.form_open(Some(i));
        }
        if delete.is_some() {
            self.app.chan_delete = delete;
        }
        if let Some(i) = self.app.chan_delete {
            let what = self
                .app
                .config_channels()
                .get(i)
                .map(crate::channels::describe)
                .unwrap_or_default();
            ui.horizontal(|ui| {
                ui.label(format!(
                    "Delete {what} from the config? (Atlas keeps its own list.)"
                ));
                if ui.button("Delete").clicked() {
                    self.app.chan_delete = None;
                    self.app.chan_remove(i, &mut req, now);
                }
                if ui.button("Keep").clicked() {
                    self.app.chan_delete = None;
                }
            });
        }
        ui.add_space(8.0);
        if let Some(f) = &mut self.app.form {
            ui.label(
                RichText::new(if f.index.is_some() {
                    "Edit channel"
                } else {
                    "New channel"
                })
                .strong(),
            );
            egui::Grid::new("chanform").show(ui, |ui| {
                for (i, l) in FORM_LABELS.iter().enumerate() {
                    let name = ui.label(format!("{l}:"));
                    // Screen readers name the box by its label.
                    ui.add(
                        egui::TextEdit::singleline(&mut f.fields[i])
                            .hint_text(FORM_HINTS[i])
                            .desired_width(320.0),
                    )
                    .labelled_by(name.id);
                    ui.end_row();
                }
            });
            if let Some(e) = &f.error {
                ui.colored_label(ui.visuals().error_fg_color, format!("Not saved: {e}"));
            }
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    self.app.form_save(&mut req, now);
                }
                if ui.button("Cancel").clicked() {
                    self.app.form = None;
                }
            });
        } else if let Some((m, diff)) = self.app.preview.clone() {
            ui.label(
                RichText::new(if m == "channels.pull" {
                    "Pull from Atlas into the config:"
                } else {
                    "Push the config's channels to Atlas:"
                })
                .strong(),
            );
            for l in diff.as_array().into_iter().flatten() {
                ui.monospace(l.as_str().unwrap_or_default());
            }
            ui.horizontal(|ui| {
                if ui.button("Apply").clicked() {
                    self.app.preview_apply(&mut req, now);
                }
                if ui.button("Cancel").clicked() {
                    self.app.preview = None;
                }
            });
        } else {
            ui.horizontal(|ui| {
                if ui.button("Add channel").clicked() {
                    self.app.form_open(None);
                }
                if ui
                    .button("Pull from Atlas...")
                    .on_hover_text("shows what would change first")
                    .clicked()
                {
                    self.app.preview_ask("channels.pull", &mut req);
                }
                if ui
                    .button("Push to Atlas...")
                    .on_hover_text("shows what would change first")
                    .clicked()
                {
                    self.app.preview_ask("channels.push", &mut req);
                }
            });
        }
    }

    fn log(&self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink(false)
            .show(ui, |ui| {
                for l in &self.app.logs {
                    ui.monospace(l);
                }
            });
    }

    fn declare(&mut self, ui: &mut egui::Ui) {
        ui.label("Mark this gateway down on Atlas, through the beacon.");
        ui.horizontal(|ui| {
            ui.label("State:");
            for (i, (s, l)) in STATES
                .iter()
                .zip(["down (maintenance)", "offline", "ok (clear the mark)"])
                .enumerate()
            {
                let _ = s;
                ui.radio_value(&mut self.app.state, i, l);
            }
        });
        egui::Grid::new("declare").show(ui, |ui| {
            ui.label("Note:");
            ui.add(
                egui::TextEdit::singleline(&mut self.app.note)
                    .hint_text("one line, 200 characters at most"),
            );
            ui.end_row();
            ui.label("Until:");
            ui.add(
                egui::TextEdit::singleline(&mut self.app.until)
                    .hint_text("6h, 3d, 2026-12-12, 2026-12-12T18:00"),
            );
            ui.end_row();
        });
        self.app.now = crate::unix_now();
        match self.app.until_preview() {
            Ok(t) => ui.label(t),
            Err(e) => ui.colored_label(ui.visuals().error_fg_color, e),
        };
        ui.horizontal(|ui| {
            let now = crate::unix_now();
            if ui.button("Send").clicked() {
                self.app.submit(STATES[self.app.state], &mut req, now);
            }
            if ui.button("Clear the mark (back on the air)").clicked() {
                self.app.submit("ok", &mut req, now);
            }
        });
        if let Some(l) = self.app.declared_now() {
            lines(ui, &[l]);
        }
        ui.add_space(8.0);
        ui.label(tui::DECLARE_HELP);
    }

    fn config(&mut self, ui: &mut egui::Ui) {
        ui.label(format!("file {}", self.app.cfg_path));
        egui::Grid::new("config").striped(true).show(ui, |ui| {
            for (i, (key, help)) in KEYS.iter().enumerate() {
                ui.label(*key);
                ui.text_edit_singleline(&mut self.values[i]);
                if ui.button("Save").on_hover_text(*help).clicked()
                    && !self.values[i].trim().is_empty()
                {
                    let v = self.values[i].clone();
                    self.app.set_value(key, v, &mut req, crate::unix_now());
                }
                ui.label(*help);
                ui.end_row();
            }
        });
        ui.label(
            "The beacon checks each change, saves the file atomically (old copy in .bak) and \
             reloads. atlas.url, atlas.issuer and atlas.key_file change only in the file itself.",
        );
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("Save the whole file").clicked() {
                let t = self.full.clone();
                self.app.save_toml(t, &mut req, crate::unix_now());
            }
            if ui.button("Undo my edits").clicked() {
                self.full = self.app.cfg_toml.clone();
            }
            if ui.button("Open in the system editor").clicked() && !self.app.cfg_path.is_empty() {
                crate::tray::open_path(&self.app.cfg_path);
            }
        });
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add(
                egui::TextEdit::multiline(&mut self.full)
                    .code_editor()
                    .desired_width(f32::INFINITY)
                    .desired_rows(16),
            );
        });
    }

    fn sign_in(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Link this beacon to your openRMS account: this runs `openrms-beacon login`, which \
             shows an address and a code to enter there, then saves a new key to key_file. \
             The key is never shown.",
        );
        if let Some(r) = &mut self.login {
            if r.done.is_none() {
                if let Ok(Some(st)) = r.child.try_wait() {
                    r.done = Some(st.success());
                }
            }
            let out = r.out.lock().map(|o| o.clone()).unwrap_or_default();
            for l in &out {
                ui.monospace(l);
            }
            if let Some(u) = login_url(&out) {
                if ui.button("Open the sign-in page").clicked() {
                    crate::tray::open_path(&u);
                }
            }
            match r.done {
                Some(true) => {
                    ui.label("Signed in. Restart the service (tray menu) to use the new key.");
                }
                Some(false) => {
                    ui.colored_label(ui.visuals().error_fg_color, "Sign-in failed (see above).");
                }
                None => {
                    ui.label("Waiting for approval...");
                }
            }
        }
        let running = self.login.as_ref().is_some_and(|r| r.done.is_none());
        if !running && ui.button("Sign in with openRMS Accounts").clicked() {
            self.login = start_login(self.cli.as_ref())
                .map_err(|e| eprintln!("login: {e}"))
                .ok();
        }
    }
}

fn start_login(cli: Option<&PathBuf>) -> std::io::Result<LoginRun> {
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(std::env::current_exe()?);
    if let Some(c) = cli {
        cmd.arg("--config").arg(c);
    }
    let mut child = cmd
        .args(["login", "--no-browser"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out = Arc::new(Mutex::new(Vec::new()));
    for pipe in [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let out = out.clone();
        std::thread::spawn(move || {
            for l in std::io::BufReader::new(pipe).lines().map_while(Result::ok) {
                if let Ok(mut o) = out.lock() {
                    o.push(l);
                }
            }
        });
    }
    Ok(LoginRun {
        out,
        child,
        done: None,
    })
}

impl eframe::App for Gui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self
            .last
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            self.refresh(false);
        }
        tui::pump_atlas(&mut self.app, &mut self.worker);
        // Ctrl+1..6 switch screens; Tab moves between controls (egui's own).
        let keys = [
            egui::Key::Num1,
            egui::Key::Num2,
            egui::Key::Num3,
            egui::Key::Num4,
            egui::Key::Num5,
            egui::Key::Num6,
        ];
        ctx.input(|i| {
            for (k, (t, _)) in keys.iter().zip(TABS) {
                if i.modifiers.command && i.key_pressed(*k) {
                    self.tab = t;
                }
            }
        });
        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.horizontal(|ui| {
                for (i, (t, name)) in TABS.iter().enumerate() {
                    ui.selectable_value(&mut self.tab, *t, *name)
                        .on_hover_text(format!("Ctrl+{}", i + 1));
                }
            });
            self.header(ui);
        });
        egui::TopBottomPanel::bottom("msg").show(ctx, |ui| match &self.app.msg {
            Some((ok, m)) => {
                let c = if *ok {
                    color(Tone::Good, ui)
                } else {
                    color(Tone::Bad, ui)
                };
                ui.colored_label(c, format!("{}: {m}", if *ok { "Done" } else { "Failed" }));
            }
            None => {
                ui.label("");
            }
        });
        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Log => self.log(ui),
            t => {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| match t {
                        Tab::Status => self.status(ui),
                        Tab::Channels if self.app.down.is_none() => self.channels(ui),
                        Tab::Declare if self.app.down.is_none() => self.declare(ui),
                        Tab::Config if self.app.down.is_none() => self.config(ui),
                        Tab::Login => self.sign_in(ui),
                        _ => self.status(ui),
                    });
            }
        });
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

pub fn run(cli: Option<PathBuf>) -> anyhow::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("openRMS Beacon")
            .with_app_id("openrms-beacon")
            .with_inner_size([900.0, 640.0]),
        ..Default::default()
    };
    eframe::run_native(
        "openRMS Beacon",
        opts,
        Box::new(move |cc| {
            // The tray writes "focus" to our stdin when asked to open a second window.
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                use std::io::BufRead;
                for l in std::io::stdin().lock().lines().map_while(Result::ok) {
                    if l.trim() == "focus" {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        ctx.request_repaint();
                    }
                }
            });
            Ok(Box::new(Gui::new(cli)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("window: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    #[test]
    fn lines_keep_words_and_tone() {
        assert_eq!(line_view(&Line::raw("ok")), ("ok".into(), Tone::Plain));
        let red = Line::styled("FAILED", Style::new().fg(Color::Red));
        assert_eq!(line_view(&red), ("FAILED".into(), Tone::Bad));
        let warn = Line::from(vec![
            ratatui::text::Span::raw("a "),
            ratatui::text::Span::styled("b", Style::new().fg(Color::Yellow)),
        ]);
        assert_eq!(line_view(&warn), ("a b".into(), Tone::Warn));
    }

    #[test]
    fn sign_in_address() {
        let out: Vec<String> = [
            "To link this beacon to your openRMS account, open:",
            "",
            "    https://accounts.example/device",
            "",
            "and enter the code  ABCD-EFGH",
            "(or open https://accounts.example/device?user_code=ABCD-EFGH)",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            login_url(&out).as_deref(),
            Some("https://accounts.example/device?user_code=ABCD-EFGH")
        );
        assert_eq!(
            login_url(&out[..3]).as_deref(),
            Some("https://accounts.example/device")
        );
        assert_eq!(login_url(&[]), None);
    }

    /// The window's screens come from the same view-model as the TUI.
    #[test]
    fn view_model_from_a_snapshot() {
        let mut a = App::new();
        a.snap = Some(serde_json::json!({
            "reporting": {"frequency": true}, "rig": {"frequencyHz": 7_101_500},
            "detect": {"enabled": false},
            "nodes": [{"callsign": "N0CALL-10", "lastHeartbeat": {"ok": false, "error": "timeout", "warnings": []},
                        "channels": [{"modem": "ardop", "frequencyHz": 7_101_500, "current": true, "origin": "atlas"}]}],
        }));
        let st: Vec<_> = a.status_lines().iter().map(line_view).collect();
        assert!(
            st.iter()
                .any(|(t, tone)| t.contains("FAILED") && *tone == Tone::Bad),
            "{st:?}"
        );
        let head = a.channels_view();
        assert_eq!(line_view(&head[0]).0, "dial 7.101500 MHz");
        let rows = a.channel_rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].current && rows[0].index.is_none(), "{rows:?}");
        assert_eq!(
            rows[0].cells[..2],
            ["ardop".to_string(), "7.101500 MHz".into()]
        );
    }
}
