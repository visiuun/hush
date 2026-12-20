//! First-run setup, also behind Settings → Hardware → "Set up hardware…", and the Overview note
//! about hardware that is new since the last start. Every switch applies right away.
//! Idea and first version by DejikoRU (issue #5).

use super::widgets::*;
use eframe::egui::{self, RichText, Ui};
use hushcore::config::{Config, Theme};
use hushcore::engine::{Shared, Snapshot};
use std::collections::BTreeSet;
use std::time::Duration;

/// Marks that this user went through the page (or had Hush before it existed).
const SEEN: &str = "setup";

#[derive(Default)]
pub struct Welcome {
    checked: bool,
    open: bool,
    first: bool,
    /// New since the last start, for the note on the Overview.
    pub news: Vec<String>,
}

pub enum Action {
    Import,
}

/// Keys of everything worth telling the user about when it first turns up.
fn inventory(s: &Snapshot) -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = s.sensors.iter().map(|t| format!("sensor/{}", t.id)).collect();
    keys.extend(s.chip.iter().map(|c| format!("board/{c}")));
    if !s.nv_key.is_empty() {
        keys.insert(s.nv_key.clone());
    }
    keys
}

fn news(s: &Snapshot, cfg: &Config) -> Vec<String> {
    let seen = &cfg.settings.discovered;
    let known = |kind: &str| seen.iter().any(|k| k.starts_with(kind));
    let mut v = Vec::new();
    if let Some(c) = s.chip.as_ref().filter(|c| known("board/") && !seen.contains(&format!("board/{c}"))) {
        v.push(format!("fan controller {c}"));
    }
    // Motherboard and CPU sensors come with the board; a new drive, module or card is news.
    for t in s.sensors.iter().filter(|t| matches!(t.group.as_str(), "Storage" | "Memory" | "GPU")) {
        if known("sensor/") && !seen.contains(&format!("sensor/{}", t.id)) {
            v.push(t.name.clone());
        }
    }
    if !s.nv_key.is_empty() && !seen.contains(&s.nv_key) && !cfg.settings.nvfan_enabled(&s.nv_key) {
        v.push(format!("Hush can now control the {} fans", s.sensor("gpu").map_or("NVIDIA", |g| &g.name)));
    }
    v
}

impl Welcome {
    pub fn open(&mut self) {
        (self.open, self.first) = (true, false);
        self.news.clear();
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Once per start, after the slower sensors had a moment to answer.
    pub fn check(&mut self, ctx: &egui::Context, sh: &Shared, cfg: &Config, s: &Snapshot) {
        if self.checked {
            return;
        }
        self.first = !cfg.settings.discovered.contains(SEEN);
        self.open |= self.first;
        let looking = s.backends.iter().any(|(_, _, m)| m.starts_with("looking"));
        if s.seq < 2 || (looking && sh.started.elapsed() < Duration::from_secs(6)) {
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        }
        self.checked = true;
        if !self.first {
            self.news = news(s, cfg);
            remember(sh, cfg, s);
        }
    }

    /// Draws the page instead of the app while it is open.
    pub fn show(&mut self, ui: &mut Ui, sh: &Shared, cfg: &Config, s: &Snapshot) -> Option<Action> {
        let mut action = None;
        let title = if self.first { "Welcome to Hush" } else { "Set up hardware" };
        page(ui, title, "Changes apply right away. Everything here is also in Settings.", |ui| {
            card(ui, "Look", |ui| theme_row(ui, sh, cfg.settings.theme));
            card(ui, "Hardware", |ui| {
                let (text, color) = match &s.chip {
                    _ if !self.checked => ("Looking for sensors and fan controllers…".into(), MUTED()),
                    Some(c) => {
                        let fans: Vec<&str> = s.fans.iter().filter(|f| !f.hidden && f.gpu_limits.is_none()).map(|f| f.name.as_str()).collect();
                        (format!("{c} · {}", if fans.is_empty() { "no fans found".into() } else { fans.join(", ") }), TEXT())
                    }
                    None => ("No motherboard fan controller found. Settings → Hardware has the details.".into(), AMBER()),
                };
                ui.add(egui::Label::new(RichText::new(text).font(reg(12.5)).color(color)).wrap());
                switches(ui, sh, cfg, s);
            });
            card(ui, "Temperatures shown", |ui| {
                ui.horizontal_wrapped(|ui| {
                    for t in &s.sensors {
                        let kind = if t.hidden { Kind::Ghost } else { Kind::Primary };
                        if button(ui, "", &format!("{} · {:.0} °C", t.name, t.value), kind, None, 28.0).clicked() {
                            sh.edit_config(|c| {
                                c.hidden_sensors.retain(|h| *h != t.id);
                                if !t.hidden {
                                    c.hidden_sensors.push(t.id.clone());
                                }
                            });
                        }
                    }
                });
                ui.label(RichText::new("Click one to hide or show it. Hidden sensors still work in curves.").font(reg(11.5)).color(FAINT()));
            });
            card(ui, "Coming from Fan Control?", |ui| {
                row(ui, "Import a profile", "Shows what can be taken over before anything changes", 110.0, |ui| {
                    if button(ui, "", "Import…", Kind::Secondary, None, 30.0).clicked() {
                        action = Some(Action::Import);
                    }
                });
            });
            ui.add_space(4.0);
            if button(ui, "", "Done", Kind::Primary, Some(120.0), 34.0).clicked() {
                self.open = false;
                remember(sh, cfg, s);
            }
        });
        action
    }
}

fn remember(sh: &Shared, cfg: &Config, s: &Snapshot) {
    let mut keys = inventory(s);
    keys.insert(SEEN.into());
    if !keys.is_subset(&cfg.settings.discovered) {
        sh.edit_config(|c| c.settings.discovered.extend(keys));
    }
}

/// A full-window page outside the normal navigation.
pub fn page(ui: &mut Ui, title: &str, hint: &str, add: impl FnOnce(&mut Ui)) {
    let frame = egui::Frame::new().fill(BG()).inner_margin(egui::Margin { left: 24, right: 16, top: 18, bottom: 0 });
    egui::CentralPanel::default().frame(frame).show(ui, |ui| {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let side = ((ui.available_width() - 780.0) / 2.0).clamp(0.0, 120.0);
            egui::Frame::new().inner_margin(egui::Margin::symmetric(side as i8, 0)).show(ui, |ui| {
                ui.set_width(ui.available_width() - 8.0);
                ui.spacing_mut().item_spacing.y = 12.0;
                ui.label(RichText::new(title).font(semi(22.0)).color(TEXT()));
                ui.label(RichText::new(hint).font(reg(12.5)).color(MUTED()));
                add(ui);
                ui.add_space(16.0);
            });
        });
    });
}

pub fn theme_row(ui: &mut Ui, sh: &Shared, mut t: Theme) {
    row(ui, "Theme", "System follows Windows' light / dark app mode", 240.0, |ui| {
        if segmented(ui, "theme", &mut t, &[(Theme::System, "System"), (Theme::Dark, "Dark"), (Theme::Light, "Light")], 230.0) {
            sh.edit_config(|c| c.settings.theme = t);
        }
    });
}

/// The optional hardware features, shared with Settings → Hardware.
pub fn switches(ui: &mut Ui, sh: &Shared, cfg: &Config, s: &Snapshot) {
    let st = &cfg.settings;
    if let Some([count, lo, hi]) = s.nv_layout {
        let gpu = s.sensor("gpu").map_or("NVIDIA", |g| &g.name);
        let hint = format!("Experimental · {gpu}, {count} fan{}, 0 or {lo}–{hi} %. Close MSI Afterburner and similar tools first", if count == 1 { "" } else { "s" });
        row(ui, "NVIDIA fan control", &hint, 44.0, |ui| {
            let mut on = st.nvfan_enabled(&s.nv_key);
            if toggle(ui, &mut on).changed() {
                sh.edit_config(|c| {
                    c.settings.nvidia_fans = on;
                    c.settings.nvidia_device = if on { s.nv_key.clone() } else { String::new() };
                });
            }
        });
    }
    row(ui, "SSD temperatures", "NVMe and SATA SSDs. Hard disks are left alone so they can spin down", 44.0, |ui| {
        let mut on = st.drive_temps;
        if toggle(ui, &mut on).changed() {
            sh.edit_config(|c| c.settings.drive_temps = on);
        }
    });
    row(ui, "DDR5 temperatures", "Reads the sensors on DDR5 modules over the SMBus. AMD boards only, and tested on one so far", 44.0, |ui| {
        let mut on = st.ddr5_temps;
        if toggle(ui, &mut on).changed() {
            sh.edit_config(|c| c.settings.ddr5_temps = on);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use hushcore::engine::SensorView;

    #[test]
    fn only_new_items_are_announced() {
        let mut c = Config::default();
        let ssd = |id: &str| SensorView { id: id.into(), name: id.into(), group: "Storage".into(), ..Default::default() };
        let mut s = Snapshot { sensors: vec![ssd("ssd.a")], ..Default::default() };
        // First start after an update: what was already there isn't news, a new ability is.
        assert!(news(&s, &c).is_empty());
        s.nv_key = "nvml/x/3/30/100".into();
        assert_eq!(news(&s, &c).len(), 1);
        c.settings.discovered = inventory(&s);
        assert!(news(&s, &c).is_empty());
        s.sensors.push(ssd("ssd.b"));
        assert_eq!(news(&s, &c), ["ssd.b"]);
    }
}
